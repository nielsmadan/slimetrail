use super::{lock, refresh};
use crate::{
    Agent, Context, Diagnostic, Discovery, Entry, Error, ParsedSession, RawSession, Result, Roots,
    SessionKey,
    exclude::MultiMatcher,
    roots::{
        ExplicitStore, ResolvedStores, extra_codex_archived_roots, overflow_roots,
        roots_own_archive, roots_own_live,
    },
    sources::{
        DiscoveryLookup, Inventory, ParseObserver, ParseOptions, Source, source_for, source_for_in,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

struct InnerSource {
    roots: Roots,
    reader: Box<dyn Source>,
    synthetic_exclusion: Option<crate::Exclusions>,
}

impl InnerSource {
    fn open(
        ctx: &Context,
        roots: Roots,
        agent: Agent,
        staging: Option<&Path>,
        synthetic_exclusion: Option<crate::Exclusions>,
    ) -> Result<Self> {
        let mut discovery = ctx.discovery_for(roots.clone());
        if let Some(extra) = &synthetic_exclusion {
            discovery = discovery.with_exclusions(ctx.exclusions.clone().union(extra.clone()));
        }
        let reader = build_reader(&discovery, agent, staging)?;
        Ok(Self {
            roots,
            reader,
            synthetic_exclusion,
        })
    }
}

struct MultiSource {
    agent: Agent,
    inner: Vec<InnerSource>,
    explicit_stores: Vec<ExplicitStore>,
    explicit_archives: Vec<ExplicitStore>,
    archived_prefixes: Vec<PathBuf>,
    antigravity_archive_quorum: usize,
    cwd: PathBuf,
    _overflow_empty: Option<tempfile::TempDir>,
}

fn build_reader(
    ctx: &slugline::DiscoveryContext,
    agent: Agent,
    staging: Option<&Path>,
) -> Result<Box<dyn Source>> {
    staging
        .map_or_else(
            || source_for(ctx, agent),
            |staging| source_for_in(ctx, agent, staging),
        )
        .ok_or_else(|| Error::InvalidArgument("unknown session agent".into()))
}

fn empty_dir(staging: Option<&Path>) -> Result<tempfile::TempDir> {
    let dir = staging.ok_or_else(|| {
        Error::InvalidArgument(
            "a staging directory is required for overflow archive readers".into(),
        )
    })?;
    tempfile::Builder::new()
        .prefix("slimetrail-empty-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dir)
        .map_err(|source| lock::io(dir, source))
}

pub(super) fn registry(
    ctx: &Context,
    resolved: &ResolvedStores,
    agents: &BTreeSet<Agent>,
    staging: &Path,
) -> Result<Vec<Box<dyn Source>>> {
    let selected = |agent: Agent| agents.is_empty() || agents.contains(&agent);
    if ctx.stores.is_empty() {
        let discovery = ctx.discovery();
        return Ok(crate::sources::registry_in(&discovery, staging)
            .into_iter()
            .filter(|reader| selected(reader.agent()))
            .collect());
    }
    Agent::ALL
        .into_iter()
        .filter(|agent| selected(*agent))
        .map(|agent| source(ctx, resolved, agent, Some(staging)))
        .collect()
}

pub(super) fn source(
    ctx: &Context,
    resolved: &ResolvedStores,
    agent: Agent,
    staging: Option<&Path>,
) -> Result<Box<dyn Source>> {
    let Some(agent_stores) = resolved.agent(agent) else {
        let discovery = ctx.discovery();
        return build_reader(&discovery, agent, staging);
    };
    let agy_hint = resolved.single_antigravity_root(ctx);
    let codex_title_index = (agent == Agent::Codex)
        .then(|| agent_stores.codex_title_index().map(Path::to_path_buf))
        .flatten();
    let all_antigravity_archives: Vec<PathBuf> = if agent == Agent::Antigravity {
        agent_stores
            .reader_roots
            .iter()
            .filter_map(|roots| roots.archive.clone())
            .chain(agent_stores.overflow_archives.iter().cloned())
            .collect()
    } else {
        Vec::new()
    };
    let antigravity_live_archives = agent == Agent::Antigravity
        && !ctx.exclusions.is_empty()
        && !agent_stores.reader_roots.is_empty()
        && !all_antigravity_archives.is_empty();
    let needs_empty = !agent_stores.extra_codex_archived.is_empty()
        || (!agent_stores.overflow_archives.is_empty() && !antigravity_live_archives);
    let overflow_empty = needs_empty.then(|| empty_dir(staging)).transpose()?;

    let antigravity_overflow_exclusion = (agent == Agent::Antigravity
        && !antigravity_live_archives)
        .then(|| {
            overflow_empty.as_ref().map(|empty| {
                crate::Exclusions::new(
                    BTreeSet::new(),
                    [empty.path().join("conversation_summaries.db")],
                )
            })
        })
        .flatten()
        .transpose()?;

    let mut specs = Vec::new();
    if antigravity_live_archives {
        for live in &agent_stores.reader_roots {
            for archive in &all_antigravity_archives {
                let mut roots = live.clone();
                roots.archive = Some(archive.clone());
                specs.push((roots, None));
            }
        }
    } else {
        for mut roots in agent_stores.reader_roots.iter().cloned() {
            if agent != Agent::Antigravity
                && roots.archive.is_some()
                && let Some(agy) = &agy_hint
            {
                roots.antigravity_data.clone_from(agy);
            }
            specs.push((roots, None));
        }
        if let Some(empty) = &overflow_empty {
            for (archived, title_index) in &agent_stores.extra_codex_archived {
                specs.push((
                    extra_codex_archived_roots(
                        empty.path(),
                        archived.clone(),
                        title_index.as_deref(),
                    ),
                    None,
                ));
            }
            for archive in &agent_stores.overflow_archives {
                specs.push((
                    overflow_roots(
                        agent,
                        empty.path(),
                        archive.clone(),
                        agy_hint.as_deref(),
                        codex_title_index.as_deref(),
                    ),
                    antigravity_overflow_exclusion.clone(),
                ));
            }
        }
    }

    let inner = specs
        .into_iter()
        .map(|(roots, synthetic)| InnerSource::open(ctx, roots, agent, staging, synthetic))
        .collect::<Result<Vec<_>>>()?;

    Ok(Box::new(MultiSource {
        agent,
        inner,
        explicit_stores: agent_stores.explicit_stores.clone(),
        explicit_archives: agent_stores.explicit_archives.clone(),
        archived_prefixes: agent_stores.archived_prefixes.clone(),
        antigravity_archive_quorum: if antigravity_live_archives {
            agent_stores.reader_roots.len()
        } else {
            1
        },
        cwd: ctx.cwd.clone(),
        _overflow_empty: overflow_empty,
    }))
}

impl MultiSource {
    fn is_archived(&self, source: &str) -> bool {
        let path = Path::new(source);
        self.archived_prefixes
            .iter()
            .any(|archive| !archive.as_os_str().is_empty() && path.starts_with(archive))
    }

    fn owner_index(&self, raw: &RawSession) -> usize {
        let path = Path::new(&raw.source);
        self.inner
            .iter()
            .position(|inner| roots_own_archive(&inner.roots, path, &raw.dependencies))
            .or_else(|| {
                self.inner.iter().position(|inner| {
                    roots_own_live(&inner.roots, self.agent, path, &raw.dependencies)
                })
            })
            .unwrap_or(0)
    }

    fn owner(&self, raw: &RawSession) -> &InnerSource {
        &self.inner[self.owner_index(raw)]
    }

    fn check_explicit_paths(
        &self,
        exclusions: &crate::Exclusions,
        matches: &mut slugline::ExclusionMatches,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> bool {
        if self.explicit_stores.is_empty() && self.explicit_archives.is_empty() {
            return true;
        }
        let inner_diag_count = diagnostics.len();
        let all_roots: Vec<Roots> = self.inner.iter().map(|inner| inner.roots.clone()).collect();
        let guard =
            (!exclusions.is_empty()).then(|| MultiMatcher::new(exclusions, &all_roots, &self.cwd));
        let mut all_present = true;
        let groups = [
            (&self.explicit_stores, "Store folder could not be read"),
            (&self.explicit_archives, "Archive could not be enumerated"),
        ];
        for (entries, message) in groups {
            for entry in entries {
                if let Some(guard) = &guard {
                    let hit = guard.matching_path(&entry.read);
                    if !hit.is_empty() {
                        matches.left_out = true;
                        matches.folders |= entry.read.is_dir();
                        matches.entries = std::mem::take(&mut matches.entries).union(hit);
                        continue;
                    }
                    if !entry.subroots.is_empty() {
                        let sub_hits: Vec<_> = entry
                            .subroots
                            .iter()
                            .map(|sub| guard.matching_path(sub))
                            .collect();
                        if sub_hits.iter().all(|h| !h.is_empty()) {
                            matches.left_out = true;
                            matches.folders |= entry.subroots.iter().any(|sub| sub.is_dir());
                            for h in sub_hits {
                                matches.entries = std::mem::take(&mut matches.entries).union(h);
                            }
                            continue;
                        }
                    }
                }
                if fs::read_dir(&entry.read).is_err() {
                    all_present = false;
                    let already_reported = diagnostics[..inner_diag_count].iter().any(|diag| {
                        diag.code == "source_unavailable"
                            && diag.source.as_deref().is_some_and(|src| {
                                let src = Path::new(src);
                                src == entry.read
                                    || src == entry.id
                                    || entry.subroots.iter().any(|sub| src == sub)
                            })
                    });
                    if !already_reported {
                        refresh::extend_diagnostics(
                            diagnostics,
                            [refresh::diagnostic(
                                self.agent,
                                Some(entry.read.to_string_lossy().into_owned()),
                                "source_unavailable",
                                message,
                            )],
                        );
                    }
                }
            }
        }
        all_present
    }

    fn dedup_archived(&self, sessions: &mut Vec<RawSession>) {
        if self.archived_prefixes.is_empty() {
            return;
        }
        let archived_flags: Vec<bool> = sessions
            .iter()
            .map(|raw| self.is_archived(&raw.source))
            .collect();
        if !archived_flags.iter().any(|&flag| flag) {
            return;
        }
        let mut live_keys = BTreeSet::new();
        for (raw, &archived) in sessions.iter().zip(&archived_flags) {
            if !archived {
                live_keys.insert(&raw.key);
            }
        }
        let mut best_archived: BTreeMap<&SessionKey, (usize, Option<Option<SystemTime>>)> =
            BTreeMap::new();
        for (idx, (raw, &archived)) in sessions.iter().zip(&archived_flags).enumerate() {
            if !archived || live_keys.contains(&raw.key) {
                continue;
            }
            if let Some((best_idx, best_mod)) = best_archived.get_mut(&raw.key) {
                let incumbent_mod = *best_mod.get_or_insert_with(|| {
                    fs::metadata(&sessions[*best_idx].source)
                        .and_then(|meta| meta.modified())
                        .ok()
                });
                let candidate_mod = fs::metadata(&raw.source)
                    .and_then(|meta| meta.modified())
                    .ok();
                let beats = match candidate_mod.cmp(&incumbent_mod) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Equal => raw.source < sessions[*best_idx].source,
                    std::cmp::Ordering::Less => false,
                };
                if beats {
                    *best_idx = idx;
                    *best_mod = Some(candidate_mod);
                }
            } else {
                best_archived.insert(&raw.key, (idx, None));
            }
        }
        let mut keep = vec![false; sessions.len()];
        for (idx, &archived) in archived_flags.iter().enumerate() {
            if !archived {
                keep[idx] = true;
            }
        }
        for (best_idx, _) in best_archived.into_values() {
            keep[best_idx] = true;
        }
        let mut idx = 0;
        sessions.retain(|_| {
            let kept = keep[idx];
            idx += 1;
            kept
        });
    }
}

impl Source for MultiSource {
    fn agent(&self) -> Agent {
        self.agent
    }

    fn discover_with(
        &self,
        ctx: &slugline::DiscoveryContext,
        lookup: Option<&dyn DiscoveryLookup>,
    ) -> slugline::Result<Discovery> {
        Ok(self
            .inventory(ctx, lookup, None)?
            .into_discovery(self.agent))
    }

    fn inventory(
        &self,
        ctx: &slugline::DiscoveryContext,
        lookup: Option<&dyn DiscoveryLookup>,
        key: Option<&SessionKey>,
    ) -> slugline::Result<Inventory> {
        let mut sessions = Vec::new();
        let mut diagnostics = Vec::new();
        let mut advisories = Vec::new();
        let mut matches = slugline::ExclusionMatches::default();
        let mut all_complete = true;
        let mut seen_sources = BTreeSet::new();
        let mut archived_votes: BTreeMap<String, usize> = BTreeMap::new();

        for inner in &self.inner {
            let exclusions = inner.synthetic_exclusion.as_ref().map_or_else(
                || ctx.exclusions().clone(),
                |extra| ctx.exclusions().clone().union(extra.clone()),
            );
            let discovery = slugline::DiscoveryContext::new(inner.roots.clone(), ctx.now_ms)
                .with_indexing()
                .with_exclusions(exclusions);
            let inv = inner.reader.inventory(&discovery, lookup, key)?;
            let entries = inner.synthetic_exclusion.as_ref().map_or_else(
                || inv.matches.entries.clone(),
                |extra| inv.matches.entries.without(extra),
            );
            matches.left_out |= if inner.synthetic_exclusion.is_some() {
                !entries.is_empty()
            } else {
                inv.matches.left_out
            };
            matches.folders |= inv.matches.folders;
            matches.entries = std::mem::take(&mut matches.entries).union(entries);
            all_complete &= inv.discovery.complete_agents.contains(&self.agent)
                && inv.discovery.diagnostics.is_empty();
            refresh::extend_diagnostics(&mut diagnostics, inv.discovery.diagnostics);
            refresh::extend_diagnostics(&mut advisories, inv.discovery.advisories);
            for raw in inv.discovery.sessions {
                if self.antigravity_archive_quorum > 1 && self.is_archived(&raw.source) {
                    *archived_votes.entry(raw.source.clone()).or_default() += 1;
                }
                if seen_sources.insert(raw.source.clone()) {
                    sessions.push(raw);
                }
            }
        }

        if self.antigravity_archive_quorum > 1 {
            sessions.retain(|raw| {
                !self.is_archived(&raw.source)
                    || archived_votes.get(&raw.source).copied().unwrap_or(0)
                        >= self.antigravity_archive_quorum
            });
        }

        all_complete &= self.check_explicit_paths(ctx.exclusions(), &mut matches, &mut diagnostics);
        self.dedup_archived(&mut sessions);

        let complete_agents = if all_complete && diagnostics.is_empty() {
            BTreeSet::from([self.agent])
        } else {
            BTreeSet::new()
        };
        Ok(Inventory {
            discovery: Discovery {
                sessions,
                diagnostics,
                advisories,
                complete_agents,
            },
            matches,
        })
    }

    fn parse(
        &self,
        raw: &RawSession,
        options: &ParseOptions,
        observer: Option<&mut dyn ParseObserver>,
        emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
    ) -> slugline::Result<ParsedSession> {
        self.owner(raw).reader.parse(raw, options, observer, emit)
    }

    fn content_hashes(
        &self,
        sessions: &[&RawSession],
    ) -> slugline::Result<BTreeMap<String, String>> {
        let mut by_owner: BTreeMap<usize, Vec<&RawSession>> = BTreeMap::new();
        for &raw in sessions {
            by_owner.entry(self.owner_index(raw)).or_default().push(raw);
        }
        let mut hashes = BTreeMap::new();
        for (idx, group) in by_owner {
            hashes.extend(self.inner[idx].reader.content_hashes(&group)?);
        }
        Ok(hashes)
    }

    fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
        self.owner(raw).reader.transcript(raw)
    }

    fn drifted(&self, raw: &RawSession) -> bool {
        self.owner(raw).reader.drifted(raw)
    }
}
