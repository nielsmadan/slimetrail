use super::{IndexSession, lock, refresh, store};
use crate::{
    Diagnostic, DiscoveryCache, Entry, Envelope, Error, RawSession, Result, Session, SessionKey,
    index::cache::Resume,
    sources::{Inventory, PrefixCheck, Source},
};
use std::{
    fs::File,
    io::{BufReader, BufWriter, Seek},
    ops::RangeInclusive,
    thread,
    time::Duration,
};

pub(super) const RETRY_DELAYS: [Duration; 6] = [
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(120),
    Duration::from_millis(160),
];

struct Staged {
    session: Session,
    diagnostics: Vec<Diagnostic>,
    prefix: u64,
    entries: File,
}

enum StageOutcome {
    Staged(Box<Staged>),
    Inconsistent,
    Excluded,
}

struct LiveRead<'a> {
    raw: RawSession,
    diagnostics: Vec<Diagnostic>,
    resume: Option<&'a Resume>,
    retries: &'a [Duration],
}

pub(super) struct ExactSource {
    pub(super) raw: Option<RawSession>,
    indexed: Option<Session>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) excluded: bool,
    pub(super) enumeration_failed: bool,
}

impl IndexSession {
    pub(crate) fn exact_entries(
        &mut self,
        key: &SessionKey,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>> {
        crate::exclude::check(&self.context.exclusions, key)?;
        self.pin()?;
        let reader = super::multi::source(
            &self.context,
            &self.resolved,
            key.agent,
            Some(&self.staging.path),
        )?;
        let cached = store::cache(&self.connection, self, key.agent)?;
        let previous = &cached.discovery;
        self.mark_stale(key.agent);
        let mut found = self.discover(reader.as_ref(), key, Some(previous), self.session(key)?);
        let mut retries_used = 0;
        while found.enumeration_failed && retries_used < RETRY_DELAYS.len() {
            thread::sleep(RETRY_DELAYS[retries_used]);
            retries_used += 1;
            let retry = self.discover_target(reader.as_ref(), key, found.indexed.clone());
            if !retry.enumeration_failed {
                found = retry;
                break;
            }
        }
        let ExactSource {
            raw,
            indexed,
            mut diagnostics,
            ..
        } = found;
        if let Some(session) = indexed.as_ref()
            && raw
                .as_ref()
                .is_none_or(|raw| refresh::reusable(raw, previous))
        {
            refresh::extend_diagnostics(
                &mut diagnostics,
                cached
                    .diagnostics
                    .get(&session.source)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            self.visit_entries_in(key, bounds, emit)?;
            return self.exact(indexed, diagnostics);
        }
        let Some(raw) = raw else {
            return self.exact(None, diagnostics);
        };
        let resume = if indexed.is_some() {
            let rechecked = store::rechecked(&self.connection, self, key.agent)?;
            refresh::resume_state(&raw, previous, &rechecked).map(|state| Resume {
                state,
                check: PrefixCheck::Whole,
            })
        } else {
            None
        };
        self.visit_live_exact(
            reader.as_ref(),
            LiveRead {
                raw,
                diagnostics,
                resume: resume.as_ref(),
                retries: &RETRY_DELAYS[retries_used..],
            },
            bounds,
            emit,
        )
    }

    fn visit_live_exact(
        &self,
        reader: &dyn Source,
        live: LiveRead<'_>,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>> {
        let LiveRead {
            mut raw,
            diagnostics: initial_diagnostics,
            resume,
            retries,
        } = live;
        let mut diagnostics = initial_diagnostics.clone();
        let mut staged = match self.stage_exact(reader, &raw, resume, bounds)? {
            StageOutcome::Staged(staged) => Some(staged),
            StageOutcome::Excluded => {
                self.note_excluded(true);
                return self.exact(None, Vec::new());
            }
            StageOutcome::Inconsistent => None,
        };
        if staged.is_none() {
            for &delay in retries {
                thread::sleep(delay);
                let found = self.discover_target(reader, &raw.key, None);
                diagnostics.clone_from(&initial_diagnostics);
                refresh::extend_diagnostics(&mut diagnostics, found.diagnostics);
                if found.enumeration_failed {
                    continue;
                }
                let Some(fresh) = found.raw else {
                    if found.excluded {
                        return self.exact(None, diagnostics);
                    }
                    break;
                };
                raw = fresh;
                match self.stage_exact(reader, &raw, None, bounds)? {
                    StageOutcome::Staged(done) => {
                        staged = Some(done);
                        break;
                    }
                    StageOutcome::Excluded => {
                        self.note_excluded(true);
                        return self.exact(None, Vec::new());
                    }
                    StageOutcome::Inconsistent => {}
                }
            }
        }
        let Some(staged) = staged else {
            diagnostics.push(refresh::diagnostic(
                raw.key.agent,
                Some(raw.source),
                "source_unavailable",
                "Source could not be parsed consistently; previous entries are excluded",
            ));
            return self.exact(None, diagnostics);
        };
        if staged.prefix != 0 {
            if let Some(bounds) = bounds {
                let prefix_bounds = *bounds.start()..=(*bounds.end()).min(staged.prefix - 1);
                self.visit_entries_in(&raw.key, Some(&prefix_bounds), emit)?;
            } else {
                self.visit_entries(&raw.key, &mut |entry| {
                    if entry.index < staged.prefix {
                        emit(entry)?;
                    }
                    Ok(())
                })?;
            }
        }
        let staged_entries = serde_json::Deserializer::from_reader(BufReader::new(staged.entries));
        for entry in staged_entries.into_iter::<Entry>() {
            emit(entry?)?;
        }
        refresh::extend_diagnostics(&mut diagnostics, staged.diagnostics);
        self.exact(Some(staged.session), diagnostics)
    }

    fn exact(
        &self,
        session: Option<Session>,
        diagnostics: Vec<Diagnostic>,
    ) -> Result<Envelope<Session>> {
        match session {
            Some(session) => Ok(self.noting_unmatched(found(session, diagnostics))),
            None => {
                missing(diagnostics, self.left_out()).map(|found| self.noting_exclusions(found))
            }
        }
    }

    fn discover(
        &self,
        reader: &dyn Source,
        key: &SessionKey,
        previous: Option<&DiscoveryCache>,
        indexed: Option<Session>,
    ) -> ExactSource {
        let found = super::inventory(
            reader,
            &self.context,
            &self.matcher_roots,
            previous.map(|p| p as &dyn crate::sources::DiscoveryLookup),
            None,
        );
        if let Ok(discovery) = &found {
            self.note_discovery(key.agent, discovery);
        }
        let mut selected = select(found, key, indexed);
        if self.checks_ancestry(key.agent) && selected.raw.is_none() {
            selected.indexed = None;
        }
        selected
    }

    fn discover_target(
        &self,
        reader: &dyn Source,
        key: &SessionKey,
        indexed: Option<Session>,
    ) -> ExactSource {
        let found = super::inventory(reader, &self.context, &self.matcher_roots, None, Some(key));
        if let Ok(discovery) = &found {
            self.note_target_discovery(discovery);
        }
        let mut selected = select(found, key, indexed);
        if self.checks_ancestry(key.agent) && selected.raw.is_none() {
            selected.indexed = None;
        }
        selected
    }

    fn stage_exact(
        &self,
        reader: &dyn Source,
        raw: &RawSession,
        resume: Option<&Resume>,
        bounds: Option<&RangeInclusive<u64>>,
    ) -> Result<StageOutcome> {
        // Keep entries private until parsing and the stability check both succeed.
        let file = tempfile::tempfile_in(&self.staging.path)
            .map_err(|error| lock::io(&self.staging.path, error))?;
        let mut writer = BufWriter::new(file);
        let prefix = resume.map_or(0, |r| r.state.entries);
        let refresh::Verified { parsed, .. } =
            match refresh::parse_checked(reader, raw, resume, false, &mut |entry| {
                if bounds.is_some_and(|bounds| !bounds.contains(&entry.index)) {
                    return Ok(());
                }
                serde_json::to_writer(&mut writer, &entry).map_err(Error::from)
            })? {
                refresh::ParseCheck::Verified(verified) => *verified,
                refresh::ParseCheck::Inconsistent => return Ok(StageOutcome::Inconsistent),
                refresh::ParseCheck::Excluded => return Ok(StageOutcome::Excluded),
            };
        let mut entries = writer
            .into_inner()
            .map_err(|error| lock::io(&self.staging.path, error.into_error()))?;
        entries
            .rewind()
            .map_err(|error| lock::io(&self.staging.path, error))?;
        Ok(StageOutcome::Staged(Box::new(Staged {
            session: parsed.session,
            diagnostics: parsed.diagnostics,
            prefix,
            entries,
        })))
    }
}

pub(super) fn select(
    found: slugline::Result<Inventory>,
    key: &SessionKey,
    indexed: Option<Session>,
) -> ExactSource {
    let Ok(discovery) = found else {
        return ExactSource {
            raw: None,
            indexed,
            diagnostics: vec![refresh::diagnostic(
                key.agent,
                None,
                "source_unavailable",
                "Selected source could not be enumerated",
            )],
            excluded: false,
            enumeration_failed: true,
        };
    };
    let excluded = discovery.matches.left_out;
    let mut discovery = discovery.discovery;
    let mut diagnostics = Vec::new();
    let complete = refresh::note_inventory(key.agent, &mut discovery, &mut diagnostics);
    let indexed = indexed.filter(|session| {
        discovery
            .sessions
            .iter()
            .find(|raw| raw.source == session.source)
            .map_or(!complete, |raw| raw.key == *key)
    });
    let mut matches = discovery.sessions.into_iter().filter(|raw| raw.key == *key);
    let raw = matches.next();
    diagnostics.extend(matches.map(|duplicate| {
        refresh::diagnostic(
            key.agent,
            Some(duplicate.source),
            "duplicate_identity",
            "Source inventory contains an invalid or duplicate identity",
        )
    }));
    let indexed =
        indexed.filter(|session| raw.as_ref().is_none_or(|raw| raw.source == session.source));
    let enumeration_failed = raw.is_none() && !excluded && !complete;
    ExactSource {
        raw,
        indexed,
        diagnostics,
        excluded,
        enumeration_failed,
    }
}

pub(crate) fn not_found(excluded: bool) -> Error {
    let reason = if excluded {
        "session not found, or left out by the exclusion list"
    } else {
        "session not found"
    };
    Error::InvalidArgument(reason.into())
}

pub(super) const fn found<T>(data: T, diagnostics: Vec<Diagnostic>) -> Envelope<T> {
    Envelope {
        version: 1,
        incomplete: !diagnostics.is_empty(),
        diagnostics,
        data: Some(data),
    }
}

pub(super) fn missing<T>(diagnostics: Vec<Diagnostic>, excluded: bool) -> Result<Envelope<T>> {
    if diagnostics.is_empty() {
        return Err(not_found(excluded));
    }
    Ok(Envelope {
        version: 1,
        incomplete: true,
        diagnostics,
        data: None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        Agent,
        sources::{Discovery, ParsedSession, source_for},
        testing::context,
    };
    use rusqlite::Connection;
    use std::{
        collections::BTreeSet,
        fs,
        path::{Path, PathBuf},
        sync::Mutex,
    };

    pub(in crate::index) struct AntigravityRetryHook {
        pub(in crate::index) reader: Box<dyn Source>,
        pub(in crate::index) summaries: PathBuf,
        pub(in crate::index) enum_faults_left: Mutex<usize>,
        pub(in crate::index) faults_left: Mutex<usize>,
        pub(in crate::index) link_parent: Option<&'static str>,
        pub(in crate::index) targets: Mutex<Vec<Option<SessionKey>>>,
    }

    impl Source for AntigravityRetryHook {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn inventory(
            &self,
            ctx: &slugline::DiscoveryContext,
            lookup: Option<&dyn slugline::sources::DiscoveryLookup>,
            key: Option<&SessionKey>,
        ) -> slugline::Result<Inventory> {
            self.targets.lock().unwrap().push(key.cloned());
            let mut enum_left = self.enum_faults_left.lock().unwrap();
            if *enum_left > 0 {
                *enum_left -= 1;
                drop(enum_left);
                return Err(slugline::Error::InvalidArgument(
                    "Antigravity source changed after discovery".into(),
                ));
            }
            drop(enum_left);
            self.reader.inventory(ctx, lookup, key)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            let mut left = self.faults_left.lock().unwrap();
            let fail = *left > 0;
            *left = left.saturating_sub(1);
            drop(left);
            if fail {
                if let Some(parent) = self.link_parent {
                    Connection::open(&self.summaries)
                        .unwrap()
                        .execute(
                            "UPDATE conversation_summaries SET parent_conversation_id=?1 WHERE conversation_id='child'",
                            [parent],
                        )
                        .unwrap();
                }
                return Err(slugline::Error::InvalidArgument(
                    "Antigravity source changed after discovery".into(),
                ));
            }
            self.reader.parse(raw, options, observer, emit)
        }
    }

    pub(in crate::index) fn antigravity_store(dir: &Path) -> (crate::Context, PathBuf) {
        let top = SessionKey {
            agent: Agent::Antigravity,
            id: "top".into(),
        };
        let ctx = context(dir)
            .with_exclusions(crate::Exclusions::new(BTreeSet::from([top]), []).unwrap());
        let root = &ctx.roots.antigravity_data;
        fs::create_dir_all(root.join("conversations")).unwrap();
        let summaries = root.join("conversation_summaries.db");
        Connection::open(&summaries)
            .unwrap()
            .execute_batch(
                "CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, step_count INTEGER, workspace_uris TEXT, last_modified_time TEXT, parent_conversation_id TEXT);
                 INSERT INTO conversation_summaries VALUES('child','Child',1,'','2026-08-10 10:00:00+00:00',NULL);",
            )
            .unwrap();
        Connection::open(root.join("conversations/child.db"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE steps(idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, metadata BLOB, error_details BLOB, step_payload BLOB, step_format INTEGER);
                 INSERT INTO steps VALUES(0,14,3,NULL,NULL,X'080e20032a080a0608a0c2e6d3069a010f120d6e61746976652070726f6d7074',0);",
            )
            .unwrap();
        (ctx, summaries)
    }

    #[test]
    fn live_staging_keeps_only_window_payloads_and_collects_later_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        fs::create_dir_all(&ctx.roots.claude_projects).unwrap();
        fs::write(
            ctx.roots.claude_projects.join("fixture.jsonl"),
            concat!(
                "{\"type\":\"user\",\"sessionId\":\"fixture\",\"message\":\"before\"}\n",
                "{\"type\":\"assistant\",\"message\":\"selected\"}\n",
                "{\"type\":\"user\",\"message\":\"after\"}\n",
                "malformed\n",
            ),
        )
        .unwrap();
        let reader = source_for(&ctx.discovery(), Agent::Claude).unwrap();
        let found = reader
            .discover_with(&ctx.discovery(), Some(&DiscoveryCache::default()))
            .unwrap();
        let raw = &found.sessions[0];
        let index = IndexSession::open(&ctx).unwrap();
        let StageOutcome::Staged(staged) = index
            .stage_exact(reader.as_ref(), raw, None, Some(&(1..=1)))
            .unwrap()
        else {
            panic!("expected staged live read");
        };
        assert_eq!(staged.diagnostics[0].code, "malformed_records");
        let staged_entries = serde_json::Deserializer::from_reader(BufReader::new(staged.entries));
        let entries = staged_entries
            .into_iter::<Entry>()
            .collect::<serde_json::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].index, entries[0].text.as_str()),
            (1, "selected")
        );
    }

    #[test]
    fn targeted_retry_recovers_after_transient_inconsistency_and_keeps_initial_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = antigravity_store(dir.path());
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "child".into(),
        };
        let index = IndexSession::open(&ctx).unwrap();
        let hook = AntigravityRetryHook {
            reader: source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
            summaries,
            enum_faults_left: Mutex::new(0),
            faults_left: Mutex::new(2),
            link_parent: None,
            targets: Mutex::new(Vec::new()),
        };
        let first = index.discover(&hook, &key, None, None);
        let raw = first.raw.unwrap();
        let mut initial_diags = first.diagnostics;
        initial_diags.push(refresh::diagnostic(
            Agent::Antigravity,
            None,
            "duplicate_identity",
            "Existing full-inventory diagnostic",
        ));
        let mut emitted = Vec::new();
        let envelope = index
            .visit_live_exact(
                &hook,
                LiveRead {
                    raw,
                    diagnostics: initial_diags,
                    resume: None,
                    retries: &RETRY_DELAYS,
                },
                None,
                &mut |entry| {
                    emitted.push(entry.text);
                    Ok(())
                },
            )
            .unwrap();
        assert!(envelope.incomplete);
        assert_eq!(envelope.data.as_ref().unwrap().key, key);
        assert_eq!(envelope.diagnostics[0].code, "duplicate_identity");
        assert_eq!(emitted, ["native prompt"]);
        let targets = hook.targets.lock().unwrap().clone();
        assert_eq!(targets, vec![None, Some(key.clone()), Some(key)]);
    }

    #[test]
    fn targeted_retry_with_a_listed_ancestor_still_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = antigravity_store(dir.path());
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "child".into(),
        };
        let index = IndexSession::open(&ctx).unwrap();
        let hook = AntigravityRetryHook {
            reader: source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
            summaries,
            enum_faults_left: Mutex::new(0),
            faults_left: Mutex::new(1),
            link_parent: Some("top"),
            targets: Mutex::new(Vec::new()),
        };
        let first = index.discover(&hook, &key, None, None);
        let raw = first.raw.unwrap();
        let error = index
            .visit_live_exact(
                &hook,
                LiveRead {
                    raw,
                    diagnostics: first.diagnostics,
                    resume: None,
                    retries: &RETRY_DELAYS,
                },
                None,
                &mut |_| panic!("emitted excluded descendant"),
            )
            .unwrap_err();
        assert!(
            matches!(error, Error::InvalidArgument(ref msg) if msg.contains("exclusion list")),
            "{error}"
        );
        let targets = hook.targets.lock().unwrap().clone();
        assert_eq!(targets, vec![None, Some(key)]);
    }

    #[test]
    fn incomplete_inventory_missing_target_is_marked_retryable() {
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "active".into(),
        };
        let mut discovery = Discovery::default();
        discovery.diagnostics.push(refresh::diagnostic(
            Agent::Antigravity,
            None,
            "source_unavailable",
            "Session metadata could not be read",
        ));
        let selected = select(
            Ok(Inventory {
                discovery,
                matches: slugline::ExclusionMatches::default(),
            }),
            &key,
            None,
        );
        assert!(selected.enumeration_failed);
        assert!(selected.raw.is_none());
    }
}
