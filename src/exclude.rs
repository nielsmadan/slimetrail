use crate::{
    Agent, Diagnostic, Error, Result, Roots, SessionKey, paths::source_identity, sources::sqlite,
};
pub use slugline::Exclusions;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

pub(crate) struct MultiMatcher<'a> {
    /// Each with its Antigravity folder.
    matchers: Vec<(PathBuf, slugline::ExclusionMatcher<'a>)>,
}

impl<'a> MultiMatcher<'a> {
    pub(crate) fn new(exclusions: &'a Exclusions, roots: &[Roots], cwd: &Path) -> Self {
        Self {
            matchers: roots
                .iter()
                .map(|root| {
                    let safe = crate::roots::safe_matcher_root(root);
                    (
                        root.antigravity_data.clone(),
                        exclusions.matcher(&safe, cwd),
                    )
                })
                .collect(),
        }
    }

    pub(crate) fn matching(&self, key: &SessionKey, dependencies: &[PathBuf]) -> Exclusions {
        self.matchers
            .iter()
            .fold(Exclusions::default(), |acc, (_, matcher)| {
                acc.union(matcher.matching(key, dependencies))
            })
    }

    /// The innermost Antigravity folder that holds `path`.
    pub(crate) fn antigravity_store(&self, path: &Path) -> Option<&Path> {
        self.matchers
            .iter()
            .map(|(store, _)| store.as_path())
            .filter(|store| !store.as_os_str().is_empty() && path.starts_with(store))
            .max_by_key(|store| store.components().count())
    }

    /// The entries that cover the conversation in the folder that holds `source`. Another folder can
    /// hold a conversation with the same ID. For a file outside every folder, any of them counts.
    pub(crate) fn matching_beside(&self, source: &Path, key: &SessionKey) -> Exclusions {
        self.matching_in(self.antigravity_store(source), key)
    }

    /// `None` stands for all folders.
    pub(crate) fn matching_in(&self, store: Option<&Path>, key: &SessionKey) -> Exclusions {
        self.matchers
            .iter()
            .filter(|(own, _)| store.is_none_or(|store| own == store))
            .fold(Exclusions::default(), |acc, (_, matcher)| {
                acc.union(matcher.matching(key, &[]))
            })
    }

    /// Whether Slugline leaves out the summaries that all conversations of a folder share. It does so
    /// too if the folder for its database copies is listed.
    pub(crate) fn hides_antigravity_summaries(&self, staging: &Path) -> bool {
        self.matchers.iter().any(|(store, matcher)| {
            let mut paths = sqlite::dependencies(&store.join("conversation_summaries.db"));
            paths.push(staging.to_path_buf());
            paths
                .iter()
                .any(|path| !matcher.matching_path(path).is_empty())
        })
    }

    pub(crate) fn matching_path(&self, path: &Path) -> Exclusions {
        self.matchers
            .iter()
            .fold(Exclusions::default(), |acc, (_, matcher)| {
                acc.union(matcher.matching_path(path))
            })
    }
}
pub fn load(path: &Path) -> Result<Exclusions> {
    Exclusions::load(path).map_err(|error| {
        let reason = match error {
            slugline::Error::InvalidArgument(reason) => reason,
            slugline::Error::Io { source, .. } => source.to_string(),
            other => other.to_string(),
        };
        Error::InvalidArgument(format!("invalid exclude file {}: {reason}", path.display()))
    })
}
pub(crate) fn check(list: &Exclusions, key: &SessionKey) -> Result<()> {
    if list.lists(key) {
        return Err(Error::InvalidArgument(format!(
            "session {} is on the exclusion list",
            key.reference()
        )));
    }
    Ok(())
}
const NAMED: usize = 20;

pub(crate) const LEFT_OUT: &str = "Sessions or files on the exclusion list were left out";

pub(crate) fn note(message: String) -> Diagnostic {
    Diagnostic {
        agent: None,
        source: None,
        code: "sessions_excluded".into(),
        message,
    }
}

fn named(entries: &[String]) -> String {
    let more = entries.len().saturating_sub(NAMED);
    let shown = entries[..entries.len() - more].join(", ");
    if more == 0 {
        shown
    } else {
        format!("{shown} and {more} more")
    }
}

/// Tracks matched exclusions, skipped folders and stores checked during one run.
#[derive(Debug, Default)]
pub struct Matches {
    entries: Exclusions,
    folders: bool,
    agents: BTreeSet<Agent>,
}

impl Matches {
    pub(crate) fn add(&mut self, other: &slugline::ExclusionMatches) {
        self.add_entries(&other.entries);
        self.folders |= other.folders;
    }
    pub(crate) fn add_entries(&mut self, entries: &Exclusions) {
        self.entries = std::mem::take(&mut self.entries).union(entries.clone());
    }
    pub(crate) fn add_store(&mut self, agent: Agent) {
        self.agents.insert(agent);
    }

    /// Reports omissions and unmatched exclusions in the stores checked.
    pub(crate) fn describe(
        &self,
        left_out: bool,
        ctx: &crate::Context,
        matcher_roots: &[Roots],
        resolved: &crate::roots::ResolvedStores,
    ) -> Option<String> {
        let rest = ctx.exclusions.without(&self.entries);
        let matched = MultiMatcher::new(&self.entries, matcher_roots, &ctx.cwd);
        let (paths, sessions): (Vec<_>, Vec<_>) = rest
            .entries()
            .into_iter()
            .partition(|s| Path::new(s).is_absolute());
        let sessions: Vec<_> = sessions
            .into_iter()
            .filter(|s| {
                s.parse::<SessionKey>()
                    .is_ok_and(|key| self.agents.contains(&key.agent))
            })
            .collect();
        let skipped_stores: Vec<PathBuf> = if paths.is_empty() || self.agents.is_empty() {
            Vec::new()
        } else {
            Agent::ALL
                .iter()
                .filter(|agent| !self.agents.contains(agent))
                .flat_map(|agent| resolved.store_dirs(ctx, *agent))
                .filter_map(|store| source_identity(&store, &ctx.cwd).ok())
                .collect()
        };
        let paths: Vec<_> = paths
            .into_iter()
            .filter(|s| {
                !self.agents.is_empty()
                    && !skipped_stores
                        .iter()
                        .any(|store| Path::new(s).starts_with(store))
            })
            .filter(|s| {
                matched.matching_path(Path::new(s)).is_empty() || fs::symlink_metadata(s).is_err()
            })
            .collect();
        // A skipped folder may contain a session with an otherwise unmatched ID.
        let (unmatched, unclear) = if self.folders {
            (paths, sessions)
        } else {
            ([sessions, paths].concat(), Vec::new())
        };
        let parts = [
            left_out.then(|| LEFT_OUT.to_owned()),
            (!unmatched.is_empty())
                .then(|| {
                    format!(
                        "List entries that matched nothing in the stores this run looked at: {}",
                        named(&unmatched)
                    )
                }),
            (!unclear.is_empty()).then(|| {
                format!(
                    "List entries that matched nothing in those stores outside the folders left out: {}",
                    named(&unclear)
                )
            }),
        ];
        let message = parts.into_iter().flatten().collect::<Vec<_>>().join(". ");
        (!message.is_empty()).then_some(message)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::context;
    use std::os::unix::fs::symlink;

    fn path_hidden(matcher: &slugline::ExclusionMatcher<'_>, path: &Path) -> bool {
        !matcher.matching_path(path).is_empty()
    }
    fn list(sessions: &[&str], paths: &[&Path]) -> Exclusions {
        let list = serde_json::json!({"version": 1, "sessions": sessions, "paths": paths});
        Exclusions::parse(list.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn a_list_needs_every_key_and_accepts_nothing_else() {
        let valid = r#"{"version": 1, "sessions": ["claude:one"], "paths": ["/fixture/a"]}"#;
        let key = SessionKey {
            agent: Agent::Claude,
            id: "one".into(),
        };
        assert_eq!(
            Exclusions::parse(valid.as_bytes()).unwrap(),
            Exclusions::new([key].into(), ["/fixture/a".into()]).unwrap()
        );
        for (bad, reason) in [
            ("", "not a JSON object"),
            ("[1, [], []]", "not a JSON object"),
            ("{\"version\": 1", "invalid exclusion list"),
            (
                r#"{"version": 1, "sessions": [], "paths": []} x"#,
                "invalid exclusion list",
            ),
            (r#"{"sessions": [], "paths": []}"#, "invalid exclusion list"),
            (r#"{"version": 1, "paths": []}"#, "invalid exclusion list"),
            (
                r#"{"version": 1, "sessions": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "sessions": [], "paths": [], "note": 1}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "version": 1, "sessions": [], "paths": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 2, "sessions": [], "paths": []}"#,
                "unsupported version 2",
            ),
            (
                r#"{"version": "1", "sessions": [], "paths": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "sessions": null, "paths": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "sessions": ["other:one"], "paths": []}"#,
                "invalid session reference",
            ),
            (
                r#"{"version": 1, "sessions": ["claude:"], "paths": []}"#,
                "invalid session",
            ),
            (
                r#"{"version": 1, "sessions": ["one"], "paths": []}"#,
                "invalid session",
            ),
            (
                r#"{"version": 1, "sessions": [], "paths": ["a/b"]}"#,
                "path is not absolute: a/b",
            ),
            (
                r#"{"version": 1, "sessions": [], "paths": [""]}"#,
                "path is not absolute",
            ),
        ] {
            let message = Exclusions::parse(bad.as_bytes()).unwrap_err().to_string();
            assert!(message.contains(reason), "{bad}: {message}");
        }
    }

    #[test]
    fn a_stored_list_is_checked_when_it_is_read_back() {
        let stored = list(&["claude:one"], &[Path::new("/fixture/a")]);
        let text = serde_json::to_string(&stored).unwrap();
        assert_eq!(serde_json::from_str::<Exclusions>(&text).unwrap(), stored);
        for (valid, broken) in [("/fixture/a", "a"), ("one", "")] {
            let error = serde_json::from_str::<Exclusions>(&text.replace(valid, broken));
            assert!(error.is_err(), "{broken:?}");
        }
    }

    #[test]
    fn a_mistyped_session_id_is_refused() {
        let parse = |session: &str| {
            let list = serde_json::json!({"version": 1, "sessions": [session], "paths": []});
            Exclusions::parse(list.to_string().as_bytes())
        };
        for good in ["claude:one-2_B", "devin:one-two", "devin:one/agent-2"] {
            assert!(parse(good).is_ok(), "{good}");
        }
        for bad in [
            "claude:claude:one",
            "claude:{one}",
            "claude:\"one\"",
            "claude:one*",
            "claude:one\u{200B}",
            "claude: one",
            "claude:one\n",
            "claude:one.jsonl",
            "claude:one/two",
            "devin:one/",
            "devin:/two",
            "devin:one/two/three",
        ] {
            let message = parse(bad).unwrap_err().to_string();
            assert!(message.contains("invalid session"), "{bad:?}: {message}");
        }
    }

    #[test]
    fn a_session_hides_every_name_below_a_store_root_that_contains_its_id() {
        let ctx = context(Path::new("/fixture/abc-1/home"));
        let policy = list(&["claude:abc-1"], &[]);
        let guard = policy.matcher(&ctx.roots, &ctx.cwd);
        let archive = ctx.roots.archive.as_ref().unwrap();
        for hidden in [
            ctx.roots.claude_projects.join("app/abc-1.jsonl"),
            ctx.roots
                .claude_projects
                .join("app/abc-1/subagents/agent-2.jsonl"),
            archive.join("label/2026_abc-1.jsonl"),
            ctx.roots.codex_sessions.join("rollout-abc-1.jsonl.zst"),
        ] {
            assert!(path_hidden(&guard, &hidden), "{}", hidden.display());
        }
        for shown in [
            ctx.roots.claude_projects.clone(),
            ctx.roots.claude_projects.join("app/abc-2.jsonl"),
            ctx.roots.devin_sessions_db.clone(),
        ] {
            assert!(!path_hidden(&guard, &shown), "{}", shown.display());
        }
    }

    #[test]
    fn a_path_covers_itself_and_what_is_under_it_through_symlinks_on_either_side() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let alias = dir.path().join("alias");
        fs::create_dir_all(real.join("project")).unwrap();
        symlink(&real, &alias).unwrap();
        let ctx = context(dir.path());
        for (listed, seen) in [(&real, &alias), (&alias, &real)] {
            for spelled in ["project", "project/", "other/../project"] {
                let policy = list(&[], &[&listed.join(spelled)]);
                let guard = policy.matcher(&ctx.roots, &ctx.cwd);
                assert!(path_hidden(&guard, &seen.join("project")));
                assert!(path_hidden(&guard, &seen.join("project/deep/one.jsonl")));
                assert!(!path_hidden(&guard, &seen.join("project-two/one.jsonl")));
                assert!(!path_hidden(&guard, seen));
            }
        }
    }

    #[test]
    fn the_entries_that_match_a_session_are_the_ones_that_hide_it() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let real = ctx.roots.claude_projects.join("app");
        fs::create_dir_all(&real).unwrap();
        let alias = dir.path().join("alias");
        symlink(&real, &alias).unwrap();
        let chat = ctx.roots.cursor_chats.join("hash/chat-1");
        let paths: [&Path; 5] = [
            &alias.join("one.jsonl"),
            &real,
            &chat,
            &ctx.roots.codex_sessions.join("rollout.jsonl.zst"),
            &dir.path().join("elsewhere"),
        ];
        let all = list(
            &["claude:one", "devin:two", "pi:app", "claude:missing"],
            &paths,
        );
        let guard = all.matcher(&ctx.roots, &ctx.cwd);
        let entries: Vec<_> = all
            .entries()
            .into_iter()
            .map(|name| {
                if Path::new(&name).is_absolute() {
                    list(&[], &[Path::new(&name)])
                } else {
                    list(&[&name], &[])
                }
            })
            .collect();
        for (agent, id, dependency, count) in [
            (Agent::Claude, "one", real.join("one.jsonl"), 4),
            (Agent::Claude, "other", real.join("other.jsonl"), 2),
            (Agent::Devin, "two/child", dir.path().join("devin.db"), 1),
            (Agent::Cursor, "chat-1", dir.path().join("t.jsonl"), 1),
            (
                Agent::Codex,
                "x",
                ctx.roots.codex_sessions.join("rollout.jsonl"),
                1,
            ),
            (Agent::Pi, "free", dir.path().join("free.jsonl"), 0),
        ] {
            let key = SessionKey {
                agent,
                id: id.into(),
            };
            let dependencies = [dependency];
            let matching = guard.matching(&key, &dependencies);
            assert_eq!(matching.entries().len(), count, "{id}");
            for entry in &entries {
                assert_eq!(
                    !entry
                        .matching(&ctx.roots, &ctx.cwd, &key, &dependencies)
                        .is_empty(),
                    matching.covers(entry),
                    "{id}: {entry:?}"
                );
            }
        }
    }

    #[test]
    fn a_missing_path_is_kept_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let gone = dir.path().join("gone/one.jsonl");
        let policy = list(&[], &[&gone]);
        let guard = policy.matcher(&ctx.roots, &ctx.cwd);
        assert!(path_hidden(&guard, &gone));
    }

    #[test]
    fn a_rollout_and_its_compressed_copy_are_one_path() {
        let ctx = context(Path::new("/fixture"));
        let plain = ctx.roots.codex_sessions.join("one.jsonl");
        let compressed = ctx.roots.codex_sessions.join("one.jsonl.zst");
        for listed in [&plain, &compressed] {
            let policy = list(&[], &[listed]);
            let guard = policy.matcher(&ctx.roots, &ctx.cwd);
            assert!(path_hidden(&guard, &plain) && path_hidden(&guard, &compressed));
        }
    }

    #[test]
    fn a_devin_session_takes_its_subagents_with_it() {
        let key = |id: &str| SessionKey {
            agent: Agent::Devin,
            id: id.into(),
        };
        let parent = list(&["devin:one"], &[]);
        assert!(parent.lists(&key("one")) && parent.lists(&key("one/child")));
        let child = list(&["devin:one/child"], &[]);
        assert!(child.lists(&key("one/child")) && !child.lists(&key("one")));
    }
}
