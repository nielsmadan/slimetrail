use super::{
    exact::{RETRY_DELAYS, found, missing, select},
    lock, refresh, scrub,
};
use crate::{
    Context, Diagnostic, Entry, Envelope, Error, RawSession, Result, SessionKey, TailOptions,
    TailResult, exclude, sources::Source,
};
use std::{collections::VecDeque, thread};

pub(crate) fn tail(
    ctx: &Context,
    key: &SessionKey,
    options: &TailOptions,
    observer: Option<&dyn crate::Observer>,
) -> Result<Envelope<TailResult>> {
    let resolved = crate::roots::ResolvedStores::resolve(ctx)?;
    let limits = scrub::Limits::query(lock::default_wait());
    let drops = observer.map_or(scrub::Drops::Clear, scrub::Drops::HandOver);
    let clearing = scrub::ensure_existing(ctx, &resolved, limits, drops)?;
    crate::exclude::check(&ctx.exclusions, key)?;
    let needs_db_staging = matches!(
        key.agent,
        crate::Agent::Antigravity
            | crate::Agent::Cursor
            | crate::Agent::Devin
            | crate::Agent::Opencode
    );
    let staging = (needs_db_staging || resolved.needs_staging(key.agent))
        .then(|| snapshot_staging(ctx, &resolved, needs_db_staging))
        .transpose()?;
    let reader = super::multi::source(
        ctx,
        &resolved,
        key.agent,
        staging.as_ref().map(|staging| staging.path.as_path()),
    )?;
    let matcher_roots = resolved.matcher_roots(ctx);
    let mut found = read(reader.as_ref(), ctx, &matcher_roots, key, options)?;
    let clearing = clearing.then(super::clearing_in_background);
    found.diagnostics.extend(clearing);
    Ok(found)
}

fn snapshot_staging(
    ctx: &Context,
    resolved: &crate::roots::ResolvedStores,
    needs_db_staging: bool,
) -> Result<lock::Staging> {
    let root = ctx.scratch_dir.as_ref().ok_or_else(|| {
        let message = if needs_db_staging {
            "a scratch directory is needed to read sessions stored in a database"
        } else {
            "a scratch directory is needed to stage overflow archive readers"
        };
        Error::InvalidArgument(message.into())
    })?;
    let root = lock::validate_destination(ctx, resolved, root, "scratch")?;
    let staging = lock::Staging::create(&root)?;
    lock::sweep(&root, &staging.path)?;
    Ok(staging)
}

fn read(
    reader: &dyn Source,
    ctx: &Context,
    matcher_roots: &[crate::Roots],
    key: &SessionKey,
    options: &TailOptions,
) -> Result<Envelope<TailResult>> {
    let lookup = || {
        select(
            super::inventory(reader, ctx, matcher_roots, None, Some(key)),
            key,
            None,
        )
    };
    let mut attempt = lookup();
    let mut excluded = attempt.excluded;
    let mut retries_used = 0;
    while attempt.enumeration_failed && retries_used < RETRY_DELAYS.len() {
        thread::sleep(RETRY_DELAYS[retries_used]);
        retries_used += 1;
        attempt = lookup();
        excluded |= attempt.excluded;
    }
    let Some(raw) = attempt.raw else {
        return none(attempt.diagnostics, excluded);
    };
    match last_entries(reader, &raw, options) {
        TailOutcome::Entries(read) => return Ok(finish(*read, attempt.diagnostics)),
        TailOutcome::Excluded => return none(Vec::new(), true),
        TailOutcome::Inconsistent => {}
    }
    let mut source = raw.source;
    let mut diagnostics = attempt.diagnostics;
    for &delay in &RETRY_DELAYS[retries_used..] {
        thread::sleep(delay);
        let retry = lookup();
        excluded |= retry.excluded;
        diagnostics = retry.diagnostics;
        if retry.enumeration_failed {
            continue;
        }
        let Some(fresh) = retry.raw else {
            if retry.excluded {
                return none(diagnostics, true);
            }
            break;
        };
        source.clone_from(&fresh.source);
        match last_entries(reader, &fresh, options) {
            TailOutcome::Entries(read) => return Ok(finish(*read, diagnostics)),
            TailOutcome::Excluded => return none(Vec::new(), true),
            TailOutcome::Inconsistent => {}
        }
    }
    diagnostics.push(refresh::diagnostic(
        key.agent,
        Some(source),
        "source_unavailable",
        "Source could not be parsed consistently",
    ));
    none(diagnostics, excluded)
}

fn none(diagnostics: Vec<Diagnostic>, excluded: bool) -> Result<Envelope<TailResult>> {
    let mut envelope = missing(diagnostics, excluded)?;
    let note = excluded.then(|| exclude::note(exclude::LEFT_OUT.into()));
    envelope.diagnostics.extend(note);
    Ok(envelope)
}

struct LastEntries {
    result: TailResult,
    diagnostics: Vec<Diagnostic>,
}

enum TailOutcome {
    Entries(Box<LastEntries>),
    Inconsistent,
    Excluded,
}

fn finish(read: LastEntries, mut diagnostics: Vec<Diagnostic>) -> Envelope<TailResult> {
    refresh::extend_diagnostics(&mut diagnostics, read.diagnostics);
    found(read.result, diagnostics)
}

fn last_entries(reader: &dyn Source, raw: &RawSession, options: &TailOptions) -> TailOutcome {
    let mut kept = VecDeque::new();
    match refresh::parse_checked(reader, raw, None, false, &mut |entry| {
        keep(&mut kept, entry, options);
        Ok(())
    }) {
        Ok(refresh::ParseCheck::Verified(verified)) => {
            let refresh::Verified { parsed, .. } = *verified;
            TailOutcome::Entries(Box::new(LastEntries {
                result: TailResult {
                    session: parsed.session,
                    entries: kept.into(),
                },
                diagnostics: parsed.diagnostics,
            }))
        }
        Ok(refresh::ParseCheck::Excluded) => TailOutcome::Excluded,
        Ok(refresh::ParseCheck::Inconsistent) | Err(_) => TailOutcome::Inconsistent,
    }
}

fn keep(kept: &mut VecDeque<Entry>, entry: Entry, options: &TailOptions) {
    let wanted = options.kinds.is_empty() || options.kinds.contains(&entry.kind);
    if options.max_entries == 0 || !wanted {
        return;
    }
    if kept.len() == options.max_entries {
        kept.pop_front();
    }
    kept.push_back(entry);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Agent, Kind,
        sources::{Discovery, ParsedSession, source_for},
        testing::context,
    };
    use std::{collections::BTreeSet, fs, path::Path, sync::Mutex};

    enum Fault {
        WrongKey,
        Gap,
        Partial,
        Replace,
        Vanish,
    }

    struct Faulty {
        reader: Box<dyn Source>,
        faults_left: Mutex<usize>,
        fault: Fault,
    }

    impl Source for Faulty {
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
        ) -> slugline::Result<slugline::Inventory> {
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
            let faulty = *left > 0;
            *left = left.saturating_sub(1);
            drop(left);
            let gap = faulty && matches!(self.fault, Fault::Gap);
            let mut parsed = self
                .reader
                .parse(raw, options, observer, &mut |mut entry| {
                    if gap {
                        entry.index += 1;
                    }
                    emit(entry)
                })?;
            if faulty && matches!(self.fault, Fault::WrongKey) {
                parsed.session.key.id = "other".into();
            }
            if faulty && matches!(self.fault, Fault::Partial) {
                parsed.complete = false;
                parsed.diagnostics.clear();
            }
            if faulty && matches!(self.fault, Fault::Replace) {
                let copy = format!("{}.copy", raw.source);
                fs::copy(&raw.source, &copy).unwrap();
                fs::rename(&copy, &raw.source).unwrap();
            }
            if faulty && matches!(self.fault, Fault::Vanish) {
                fs::remove_file(&raw.source).unwrap();
            }
            Ok(parsed)
        }
    }

    fn fixture(dir: &Path) -> (Context, SessionKey) {
        let ctx = context(dir);
        fs::create_dir_all(&ctx.roots.claude_projects).unwrap();
        fs::write(
            ctx.roots.claude_projects.join("fixture.jsonl"),
            concat!(
                "{\"type\":\"user\",\"sessionId\":\"fixture\",\"message\":\"first\"}\n",
                "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{}}]}}\n",
                "{\"type\":\"assistant\",\"message\":\"second\"}\n",
                "{\"type\":\"user\",\"message\":\"third\"}\n",
            ),
        )
        .unwrap();
        let key = SessionKey {
            agent: Agent::Claude,
            id: "fixture".into(),
        };
        (ctx, key)
    }

    fn faulty(ctx: &Context, fault: Fault, faults: usize) -> Faulty {
        Faulty {
            reader: source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            faults_left: Mutex::new(faults),
            fault,
        }
    }

    fn options(max_entries: usize) -> TailOptions {
        TailOptions {
            max_entries,
            kinds: BTreeSet::new(),
        }
    }

    fn texts(result: &TailResult) -> Vec<&str> {
        result.entries.iter().map(|e| e.text.as_str()).collect()
    }

    #[test]
    fn tail_resolves_relative_store_roots_against_the_context_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, key) = fixture(dir.path());
        let root = &ctx.roots.claude_projects;
        ctx.roots.claude_projects = root.strip_prefix(&ctx.cwd).unwrap().into();
        let result = tail(&ctx, &key, &options(1), None).unwrap();
        assert!(!result.incomplete, "{:?}", result.diagnostics);
        assert_eq!(texts(&result.data.unwrap()), ["third"]);
    }

    fn read_default(
        reader: &dyn Source,
        ctx: &Context,
        key: &SessionKey,
        options: &TailOptions,
    ) -> Result<Envelope<TailResult>> {
        read(reader, ctx, &[ctx.reader_roots()], key, options)
    }

    #[test]
    fn one_inconsistent_parse_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::WrongKey, 1);
        let result = read_default(&reader, &ctx, &key, &options(10)).unwrap();
        assert!(!result.incomplete);
        assert_eq!(
            texts(result.data.as_ref().unwrap()),
            ["first", "Bash\n{}", "second", "third"]
        );
    }

    #[test]
    fn a_transcript_that_keeps_being_replaced_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::Replace, RETRY_DELAYS.len() + 1);
        let result = read_default(&reader, &ctx, &key, &options(2)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.data, None);
        assert_eq!(result.diagnostics[0].code, "source_unavailable");
    }

    #[test]
    fn a_session_that_vanishes_while_read_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::Vanish, 1);
        let result = read_default(&reader, &ctx, &key, &options(2)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.data, None);
        assert_eq!(result.diagnostics[0].code, "source_unavailable");
    }

    #[test]
    fn repeated_inconsistent_parses_recover_within_the_retry_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::WrongKey, RETRY_DELAYS.len());
        let result = read_default(&reader, &ctx, &key, &options(10)).unwrap();
        assert!(!result.incomplete);
        assert_eq!(
            texts(result.data.as_ref().unwrap()),
            ["first", "Bash\n{}", "second", "third"]
        );
    }

    #[test]
    fn transient_enumeration_failures_recover_within_shared_retry_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = super::super::exact::tests::antigravity_store(dir.path());
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "child".into(),
        };
        let reader = super::super::exact::tests::AntigravityRetryHook {
            reader: source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
            summaries,
            enum_faults_left: Mutex::new(2),
            faults_left: Mutex::new(1),
            link_parent: None,
            targets: Mutex::new(Vec::new()),
        };
        let result = read_default(&reader, &ctx, &key, &options(5)).unwrap();
        assert!(!result.incomplete, "{:?}", result.diagnostics);
        assert_eq!(texts(result.data.as_ref().unwrap()), ["native prompt"]);
        assert_eq!(reader.targets.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_retry_that_discovers_a_listed_antigravity_ancestor_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = super::super::exact::tests::antigravity_store(dir.path());
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "child".into(),
        };
        let reader = super::super::exact::tests::AntigravityRetryHook {
            reader: source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
            summaries,
            enum_faults_left: Mutex::new(0),
            faults_left: Mutex::new(1),
            link_parent: Some("top"),
            targets: Mutex::new(Vec::new()),
        };
        let error = read_default(&reader, &ctx, &key, &options(5)).unwrap_err();
        assert!(
            matches!(error, Error::InvalidArgument(ref msg) if msg.contains("exclusion list")),
            "{error}"
        );
        assert_eq!(reader.targets.lock().unwrap().len(), 2);
    }

    #[test]
    fn exhausted_inconsistent_parses_make_the_source_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::WrongKey, RETRY_DELAYS.len() + 1);
        let result = read_default(&reader, &ctx, &key, &options(2)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.data, None);
        assert_eq!(result.diagnostics[0].code, "source_unavailable");
        assert_eq!(
            result.diagnostics[0].source.as_deref(),
            Some(
                ctx.roots
                    .claude_projects
                    .join("fixture.jsonl")
                    .to_str()
                    .unwrap()
            )
        );
    }

    #[test]
    fn entries_out_of_sequence_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::Gap, RETRY_DELAYS.len() + 1);
        let result = read_default(&reader, &ctx, &key, &options(2)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.data, None);
        assert_eq!(result.diagnostics[0].code, "source_unavailable");
    }

    #[test]
    fn a_partial_parse_keeps_its_entries_and_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::Partial, 1);
        let result = read_default(&reader, &ctx, &key, &options(1)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.diagnostics[0].code, "partial_source");
        assert_eq!(texts(result.data.as_ref().unwrap()), ["third"]);
    }

    fn window(options: &TailOptions) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = source_for(&ctx.discovery(), Agent::Claude).unwrap();
        let raw = reader
            .locate(&ctx.discovery(), &key)
            .unwrap()
            .sessions
            .remove(0);
        let mut kept = VecDeque::new();
        reader
            .parse(
                &raw,
                &slugline::sources::ParseOptions::default(),
                None,
                &mut |entry| {
                    keep(&mut kept, entry, options);
                    Ok(())
                },
            )
            .unwrap();
        kept.into_iter().map(|e| e.text).collect()
    }

    #[test]
    fn keep_holds_the_last_entries_in_order() {
        assert_eq!(window(&options(2)), ["second", "third"]);
        assert_eq!(window(&options(0)), Vec::<String>::new());
    }

    #[test]
    fn keep_counts_only_the_wanted_kinds() {
        let messages = TailOptions {
            max_entries: 3,
            kinds: BTreeSet::from([Kind::Message]),
        };
        assert_eq!(window(&messages), ["first", "second", "third"]);
    }
}
