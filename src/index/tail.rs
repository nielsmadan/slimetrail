use super::{
    exact::{found, missing, parse_verified, select},
    lock, refresh, scrub,
};
use crate::{
    Context, Diagnostic, Entry, Envelope, Error, RawSession, RefreshOptions, Result, SessionKey,
    TailOptions, TailResult, exclude,
    sources::{Source, reads_databases, source_at},
};
use std::collections::VecDeque;

pub(crate) fn tail(
    ctx: &Context,
    key: &SessionKey,
    options: &TailOptions,
) -> Result<Envelope<TailResult>> {
    scrub::ensure_existing(ctx, RefreshOptions::QUERY.wait)?;
    ctx.exclusions.check(key)?;
    let staging = reads_databases(key.agent)
        .then(|| snapshot_staging(ctx))
        .transpose()?;
    let reader = source_at(
        ctx,
        staging.as_ref().map(|staging| staging.path.as_path()),
        key.agent,
    )
    .ok_or_else(|| Error::InvalidArgument("unknown session agent".into()))?;
    read(reader.as_ref(), ctx, key, options)
}

fn snapshot_staging(ctx: &Context) -> Result<lock::Staging> {
    let root = ctx.scratch_dir.as_ref().ok_or_else(|| {
        Error::InvalidArgument(
            "a scratch directory is needed to read sessions stored in a database".into(),
        )
    })?;
    let root = lock::validate_destination(ctx, root, "scratch")?;
    let staging = lock::Staging::create(&root)?;
    lock::sweep(&root, &staging.path)?;
    Ok(staging)
}

fn read(
    reader: &dyn Source,
    ctx: &Context,
    key: &SessionKey,
    options: &TailOptions,
) -> Result<Envelope<TailResult>> {
    let first = select(reader.locate(ctx, key), key, None);
    let Some(raw) = first.raw else {
        return none(first.diagnostics, first.excluded);
    };
    if let Some(read) = last_entries(reader, &raw, options) {
        return Ok(finish(read, first.diagnostics));
    }
    let retry = select(reader.locate(ctx, key), key, None);
    let mut diagnostics = retry.diagnostics;
    let source = match retry.raw {
        Some(raw) => match last_entries(reader, &raw, options) {
            Some(read) => return Ok(finish(read, diagnostics)),
            None => raw.source,
        },
        None => raw.source,
    };
    diagnostics.push(refresh::diagnostic(
        key.agent,
        Some(source),
        "source_unavailable",
        "Source could not be parsed consistently",
    ));
    none(diagnostics, first.excluded || retry.excluded)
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

fn finish(read: LastEntries, mut diagnostics: Vec<Diagnostic>) -> Envelope<TailResult> {
    refresh::extend_diagnostics(&mut diagnostics, read.diagnostics);
    found(read.result, diagnostics)
}

fn last_entries(
    reader: &dyn Source,
    raw: &RawSession,
    options: &TailOptions,
) -> Option<LastEntries> {
    let mut kept = VecDeque::new();
    let parsed = parse_verified(reader, raw, 0, &mut |entry| {
        keep(&mut kept, entry, options);
        Ok(())
    })
    .ok()
    .flatten()?;
    Some(LastEntries {
        result: TailResult {
            session: parsed.session,
            entries: kept.into(),
        },
        diagnostics: parsed.diagnostics,
    })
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
        Agent, DiscoveryCache, Kind,
        sources::{Discovery, ParsedSession, source_for},
        testing::context,
    };
    use std::{cell::Cell, collections::BTreeSet, fs, path::Path};

    enum Fault {
        WrongKey,
        Gap,
        Partial,
        Replace,
        Vanish,
    }

    struct Faulty {
        reader: Box<dyn Source>,
        faults_left: Cell<usize>,
        fault: Fault,
    }

    impl Source for Faulty {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover(&self, ctx: &Context, previous: &DiscoveryCache) -> Result<Discovery> {
            self.reader.discover(ctx, previous)
        }
        fn locate(&self, ctx: &Context, key: &SessionKey) -> Result<Discovery> {
            self.reader.locate(ctx, key)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn parse(
            &self,
            raw: &RawSession,
            emit: &mut dyn FnMut(Entry) -> Result<()>,
        ) -> Result<ParsedSession> {
            let faulty = self.faults_left.get() > 0;
            self.faults_left
                .set(self.faults_left.get().saturating_sub(1));
            let gap = faulty && matches!(self.fault, Fault::Gap);
            let mut parsed = self.reader.parse(raw, &mut |mut entry| {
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
            reader: source_for(ctx, Agent::Claude).unwrap(),
            faults_left: Cell::new(faults),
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
    fn one_inconsistent_parse_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::WrongKey, 1);
        let result = read(&reader, &ctx, &key, &options(10)).unwrap();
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
        let reader = faulty(&ctx, Fault::Replace, 2);
        let result = read(&reader, &ctx, &key, &options(2)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.diagnostics[0].code, "source_unavailable");
    }

    #[test]
    fn a_session_that_vanishes_while_read_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::Vanish, 1);
        let result = read(&reader, &ctx, &key, &options(2)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.data, None);
        assert_eq!(result.diagnostics[0].code, "source_unavailable");
    }

    #[test]
    fn two_inconsistent_parses_make_the_source_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::WrongKey, 2);
        let result = read(&reader, &ctx, &key, &options(2)).unwrap();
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
        let reader = faulty(&ctx, Fault::Gap, 2);
        let result = read(&reader, &ctx, &key, &options(2)).unwrap();
        assert_eq!(result.diagnostics[0].code, "source_unavailable");
    }

    #[test]
    fn a_partial_parse_keeps_its_entries_and_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = faulty(&ctx, Fault::Partial, 1);
        let result = read(&reader, &ctx, &key, &options(1)).unwrap();
        assert!(result.incomplete);
        assert_eq!(result.diagnostics[0].code, "partial_source");
        assert_eq!(texts(result.data.as_ref().unwrap()), ["third"]);
    }

    fn window(options: &TailOptions) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, key) = fixture(dir.path());
        let reader = source_for(&ctx, Agent::Claude).unwrap();
        let raw = reader.locate(&ctx, &key).unwrap().sessions.remove(0);
        let mut kept = VecDeque::new();
        reader
            .parse(&raw, &mut |entry| {
                keep(&mut kept, entry, options);
                Ok(())
            })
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
