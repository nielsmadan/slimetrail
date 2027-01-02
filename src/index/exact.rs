use super::{IndexSession, lock, refresh, store};
use crate::{
    Diagnostic, Entry, Envelope, Error, RawSession, Result, Session, SessionKey,
    index::cache::Resume,
    sources::{DiscoveryLookup, Inventory, PrefixCheck, Source},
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
    stored: Option<store::StoredResult>,
}

pub(super) struct ExactSource {
    pub(super) raw: Option<RawSession>,
    indexed: Option<Session>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) excluded: bool,
    pub(super) enumeration_failed: bool,
    complete: bool,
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
        self.exact_entries_with(reader.as_ref(), key, bounds, emit)
    }

    fn exact_entries_with(
        &mut self,
        reader: &dyn Source,
        key: &SessionKey,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>> {
        self.mark_stale(key.agent);
        let matcher = self.unpinned_matcher();
        let cached = store::cache_with(&self.connection, self, key.agent, matcher.as_ref())?;
        let lookup = cached.lookup();
        let (indexed_session, same_policy) = match self.session_with(key, matcher.as_ref())? {
            Some((session, same)) => (Some(session), same),
            None => (None, false),
        };
        let indexed_session = indexed_session.filter(|session| {
            !self.clearing || super::scrub::is_visible(&self.context.cwd, &session.source)
        });
        let mut found = self.discover(
            reader,
            key,
            matcher.as_ref(),
            Some(&lookup),
            indexed_session,
        );
        let initial_complete = found.complete;
        let mut retries_used = 0;
        while found.enumeration_failed && retries_used < RETRY_DELAYS.len() {
            self.clear_match_cache();
            thread::sleep(RETRY_DELAYS[retries_used]);
            retries_used += 1;
            let retry = self.discover_target(reader, key, found.indexed.clone());
            if !retry.enumeration_failed {
                found = retry;
                break;
            }
        }
        let ExactSource {
            raw,
            mut indexed,
            mut diagnostics,
            complete,
            excluded,
            ..
        } = found;
        let fresh_matcher = (retries_used > 0)
            .then(|| self.unpinned_matcher())
            .flatten();
        let active_matcher = if retries_used > 0 {
            if excluded {
                indexed = None;
            } else if indexed.is_some() {
                indexed = self
                    .session_with(key, fresh_matcher.as_ref())?
                    .map(|(session, _)| session);
            }
            fresh_matcher.as_ref()
        } else {
            matcher.as_ref()
        };
        let allow_cross_policy = initial_complete && complete && retries_used == 0;
        if let Some(session) = indexed.as_ref()
            && raw.as_ref().map_or_else(
                || same_policy || cached.serves_unseen(&session.source, allow_cross_policy),
                |raw| cached.reusable(raw, allow_cross_policy),
            )
        {
            refresh::extend_diagnostics(&mut diagnostics, cached.diagnostics_of(&session.source));
            self.visit_entries_with(key, bounds, active_matcher, emit)?;
            return self.exact(indexed, diagnostics);
        }
        let Some(raw) = raw else {
            return self.exact(None, diagnostics);
        };
        let resume = if indexed.is_some() {
            let rechecked = store::rechecked(&self.connection, self, key.agent)?;
            cached
                .resume_state(&raw, &rechecked, allow_cross_policy)
                .map(|state| Resume {
                    state,
                    check: PrefixCheck::Whole,
                })
        } else {
            None
        };
        let stored =
            indexed.and_then(|session| cached.stored_result(&raw, session, allow_cross_policy));
        self.visit_live_exact(
            reader,
            LiveRead {
                raw,
                diagnostics,
                resume: resume.as_ref(),
                retries: &RETRY_DELAYS[retries_used..],
                stored,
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
            stored,
        } = live;
        let unchecked = refresh::keeps_unchecked(self);
        let mut stored = stored.filter(|_| unchecked || !retries.is_empty());
        let mut diagnostics = initial_diagnostics.clone();
        let found_first = RawSession {
            snapshot: None,
            ..raw.clone()
        };
        let mut staged = match self.stage_exact(reader, &raw, resume, bounds, stored.is_some())? {
            StageOutcome::Staged(staged) => Some(staged),
            StageOutcome::Excluded => {
                self.note_excluded(true);
                return self.exact(None, Vec::new());
            }
            StageOutcome::Inconsistent => None,
        };
        if staged.is_none() && !(stored.is_some() && unchecked) {
            for &delay in retries {
                self.clear_match_cache();
                thread::sleep(delay);
                let found = self.discover_target(reader, &raw.key, None);
                stored = stored.filter(|_| refresh::keeps_stored(&found_first, found.raw.as_ref()));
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
                match self.stage_exact(reader, &raw, None, bounds, stored.is_some())? {
                    StageOutcome::Staged(done) => {
                        staged = Some(done);
                        break;
                    }
                    StageOutcome::Excluded => {
                        self.note_excluded(true);
                        return self.exact(None, Vec::new());
                    }
                    StageOutcome::Inconsistent if stored.is_some() => break,
                    StageOutcome::Inconsistent => {}
                }
            }
        }
        let Some(staged) = staged else {
            if let Some(mut stored) = stored {
                stored.diagnostics.push(refresh::earlier_result_used(&raw));
                refresh::extend_diagnostics(&mut diagnostics, stored.diagnostics);
                self.visit_entries_in(&raw.key, bounds, emit)?;
                return self.exact(Some(stored.session), diagnostics);
            }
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
        matcher: Option<&crate::exclude::MultiMatcher<'_>>,
        lookup: Option<&dyn DiscoveryLookup>,
        indexed: Option<Session>,
    ) -> ExactSource {
        let found = super::inventory(
            reader,
            &self.context,
            &self.matcher_roots,
            matcher,
            lookup,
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
        let found = super::inventory(
            reader,
            &self.context,
            &self.matcher_roots,
            None,
            None,
            Some(key),
        );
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
        hold: bool,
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
            })?
            .holding(hold)
            {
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
            complete: false,
        };
    };
    let excluded = discovery.matches.left_out;
    let mut discovery = discovery.discovery;
    let mut diagnostics = Vec::new();
    let mut complete = refresh::note_inventory(key.agent, &mut discovery, &mut diagnostics);
    let indexed = indexed.filter(|session| {
        discovery
            .sessions
            .iter()
            .find(|raw| raw.source == session.source)
            .map_or(!complete, |raw| raw.key == *key)
    });
    let mut matches = discovery.sessions.into_iter().filter(|raw| raw.key == *key);
    let raw = matches.next();
    for duplicate in matches {
        complete = false;
        diagnostics.push(refresh::diagnostic(
            key.agent,
            Some(duplicate.source),
            "duplicate_identity",
            "Source inventory contains an invalid or duplicate identity",
        ));
    }
    let indexed =
        indexed.filter(|session| raw.as_ref().is_none_or(|raw| raw.source == session.source));
    let enumeration_failed = raw.is_none() && !excluded && !complete;
    ExactSource {
        raw,
        indexed,
        diagnostics,
        excluded,
        enumeration_failed,
        complete,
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
        testing::{FAULTY_READS, antigravity_store, context, tells_of_kept_result},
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

    #[test]
    fn an_exact_read_takes_an_outdated_result_if_its_session_cannot_be_read() {
        for case in FAULTY_READS {
            let (name, kept) = (case.name, case.kept);
            let dir = tempfile::tempdir().unwrap();
            let key: SessionKey = "antigravity:child".parse().unwrap();
            let (mut index, reader) = case.prepare(dir.path());
            index.pin().unwrap();
            let mut texts = Vec::new();
            let found = index.exact_entries_with(&reader, &key, None, &mut |entry| {
                texts.push(entry.text);
                Ok(())
            });

            if kept {
                let found = found.unwrap();
                assert!(found.incomplete, "{name}");
                assert_eq!(found.data.unwrap().key, key, "{name}");
                assert!(tells_of_kept_result(&found.diagnostics), "{name}");
                assert_eq!(texts, ["native prompt"], "{name}");
            } else {
                assert!(found.is_err() || found.unwrap().data.is_none(), "{name}");
                assert_eq!(texts, [] as [&str; 0], "{name}");
            }
        }
    }

    #[test]
    fn only_a_new_result_is_taken_if_no_retry_is_left_to_check_the_outdated_one() {
        for (name, read) in [
            ("fails, folder listed", false),
            ("recheck, folder listed", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let case = FAULTY_READS.iter().find(|case| case.name == name).unwrap();
            let (mut index, reader) = case.prepare(dir.path());
            index.pin().unwrap();
            let hook = AntigravityRetryHook {
                reader: Box::new(reader),
                summaries: PathBuf::new(),
                enum_faults_left: Mutex::new(RETRY_DELAYS.len()),
                faults_left: Mutex::new(0),
                link_parent: None,
                targets: Mutex::new(Vec::new()),
            };
            let key = "antigravity:child".parse().unwrap();
            let mut texts = Vec::new();

            let found = index
                .exact_entries_with(&hook, &key, None, &mut |entry| {
                    texts.push(entry.text);
                    Ok(())
                })
                .unwrap();

            assert_eq!(found.data.is_some(), read, "{name}");
            assert_eq!(texts, [] as [&str; 0], "{name}");
        }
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
            .discover_with(&ctx.discovery(), Some(&crate::DiscoveryCache::default()))
            .unwrap();
        let raw = &found.sessions[0];
        let index = IndexSession::open(&ctx).unwrap();
        let StageOutcome::Staged(staged) = index
            .stage_exact(reader.as_ref(), raw, None, Some(&(1..=1)), false)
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
        let first = index.discover(&hook, &key, None, None, None);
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
                    stored: None,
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
        let first = index.discover(&hook, &key, None, None, None);
        let raw = first.raw.unwrap();
        let error = index
            .visit_live_exact(
                &hook,
                LiveRead {
                    raw,
                    diagnostics: first.diagnostics,
                    resume: None,
                    retries: &RETRY_DELAYS,
                    stored: None,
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

    #[test]
    fn targeted_retry_does_not_reuse_cross_policy_antigravity_row() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx_with_id, summaries) = antigravity_store(dir.path());
        let plain = ctx_with_id.with_exclusions(crate::Exclusions::default());
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "child".into(),
        };
        let mut initial = IndexSession::open(&plain).unwrap();
        assert!(
            !initial
                .refresh(
                    &BTreeSet::from([Agent::Antigravity]),
                    &crate::RefreshOptions::FULL,
                )
                .unwrap()
                .incomplete
        );
        drop(initial);

        Connection::open(plain.index_dir.join(super::super::DATABASE))
            .unwrap()
            .execute(
                "UPDATE entries SET text='stale cached text' WHERE id='child'",
                [],
            )
            .unwrap();

        let other_path = dir.path().join("other-excluded");
        let path_list =
            plain.with_exclusions(crate::Exclusions::new(BTreeSet::new(), [other_path]).unwrap());

        let mut retry_session = IndexSession::open(&path_list).unwrap();
        retry_session.pin().unwrap();
        let retry_hook = AntigravityRetryHook {
            reader: source_for(&path_list.discovery(), Agent::Antigravity).unwrap(),
            summaries: summaries.clone(),
            enum_faults_left: Mutex::new(1),
            faults_left: Mutex::new(0),
            link_parent: None,
            targets: Mutex::new(Vec::new()),
        };
        let mut retried_emitted = Vec::new();
        let retried = retry_session
            .exact_entries_with(&retry_hook, &key, None, &mut |entry| {
                retried_emitted.push(entry.text);
                Ok(())
            })
            .unwrap();
        assert!(!retried.incomplete, "{:?}", retried.diagnostics);
        assert_eq!(retried_emitted, ["native prompt"]);
        assert_eq!(
            *retry_hook.targets.lock().unwrap(),
            vec![None, Some(key.clone())]
        );
        drop(retry_session);

        let mut clean_session = IndexSession::open(&path_list).unwrap();
        clean_session.pin().unwrap();
        let clean_hook = AntigravityRetryHook {
            reader: source_for(&path_list.discovery(), Agent::Antigravity).unwrap(),
            summaries,
            enum_faults_left: Mutex::new(0),
            faults_left: Mutex::new(0),
            link_parent: None,
            targets: Mutex::new(Vec::new()),
        };
        let mut clean_emitted = Vec::new();
        let clean = clean_session
            .exact_entries_with(&clean_hook, &key, None, &mut |entry| {
                clean_emitted.push(entry.text);
                Ok(())
            })
            .unwrap();
        assert!(!clean.incomplete, "{:?}", clean.diagnostics);
        assert_eq!(clean_emitted, ["stale cached text"]);
        assert_eq!(*clean_hook.targets.lock().unwrap(), vec![None]);
    }

    #[test]
    fn exhausted_enumeration_retries_do_not_serve_an_antigravity_row_of_another_list() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx_with_id, summaries) = antigravity_store(dir.path());
        let plain = ctx_with_id.with_exclusions(crate::Exclusions::default());
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "child".into(),
        };
        let mut initial = IndexSession::open(&plain).unwrap();
        assert!(
            !initial
                .refresh(
                    &BTreeSet::from([Agent::Antigravity]),
                    &crate::RefreshOptions::FULL,
                )
                .unwrap()
                .incomplete
        );
        drop(initial);

        let other_path = dir.path().join("other-excluded");
        let path_list =
            plain.with_exclusions(crate::Exclusions::new(BTreeSet::new(), [other_path]).unwrap());

        let mut session = IndexSession::open(&path_list).unwrap();
        session.pin().unwrap();
        let hook = AntigravityRetryHook {
            reader: source_for(&path_list.discovery(), Agent::Antigravity).unwrap(),
            summaries,
            enum_faults_left: Mutex::new(RETRY_DELAYS.len() + 1),
            faults_left: Mutex::new(0),
            link_parent: None,
            targets: Mutex::new(Vec::new()),
        };
        let mut emitted = Vec::new();
        let exhausted = session
            .exact_entries_with(&hook, &key, None, &mut |entry| {
                emitted.push(entry.text);
                Ok(())
            })
            .unwrap();
        assert!(exhausted.incomplete);
        assert!(exhausted.data.is_none());
        assert_eq!(emitted, Vec::<String>::new());
    }

    #[test]
    fn a_source_that_is_not_found_is_served_only_if_its_earlier_list_is_covered() {
        let entry = |id: &str| format!("claude:{id}").parse::<SessionKey>().unwrap();
        let list = |ids: &[&str]| {
            crate::Exclusions::new(ids.iter().map(|id| entry(id)).collect(), []).unwrap()
        };
        for (earlier, current, served) in [
            (list(&["held-1"]), list(&["held-1", "held-2"]), true),
            (list(&["held-1"]), list(&["held-2"]), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            let file = ctx.roots.claude_projects.join("app/open.jsonl");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let line = r#"{"type":"user","sessionId":"open","uuid":"u1","message":{"role":"user","content":"words"}}"#;
            fs::write(&file, format!("{line}\n")).unwrap();
            let before = ctx.clone().with_exclusions(earlier);
            IndexSession::open(&before)
                .unwrap()
                .refresh(
                    &BTreeSet::from([Agent::Claude]),
                    &crate::RefreshOptions::FULL,
                )
                .unwrap();

            let ctx = ctx.with_exclusions(current);
            let mut session = IndexSession::open(&ctx).unwrap();
            session.pin().unwrap();
            let hook = AntigravityRetryHook {
                reader: source_for(&ctx.discovery(), Agent::Claude).unwrap(),
                summaries: PathBuf::new(),
                enum_faults_left: Mutex::new(RETRY_DELAYS.len() + 1),
                faults_left: Mutex::new(0),
                link_parent: None,
                targets: Mutex::new(Vec::new()),
            };
            let mut emitted = Vec::new();
            let found = session
                .exact_entries_with(&hook, &entry("open"), None, &mut |entry| {
                    emitted.push(entry.text);
                    Ok(())
                })
                .unwrap();

            assert!(found.incomplete);
            let expected: &[&str] = if served { &["words"] } else { &[] };
            assert_eq!(emitted, expected, "{:?}", ctx.exclusions.entries());
        }
    }
}
