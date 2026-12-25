use super::{IndexSession, lock, refresh, store};
use crate::{
    Context, Diagnostic, Discovery, DiscoveryCache, Entry, Envelope, Error, RawSession, Result,
    Session, SessionKey, exclude,
    sources::{ParsedSession, PrefixCheck, Resume, Source},
};
use std::{
    fs::File,
    io::{BufReader, BufWriter, Seek},
    ops::RangeInclusive,
};

struct Staged {
    session: Session,
    diagnostics: Vec<Diagnostic>,
    prefix: u64,
    entries: File,
}

pub(super) struct ExactSource {
    pub(super) raw: Option<RawSession>,
    indexed: Option<Session>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) excluded: bool,
}

impl IndexSession {
    pub(crate) fn exact_entries(
        &mut self,
        key: &SessionKey,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>> {
        self.context.exclusions.check(key)?;
        self.pin()?;
        let reader = crate::sources::source_at(&self.context, Some(&self.staging.path), key.agent)
            .ok_or_else(|| Error::InvalidArgument("unknown session agent".into()))?;
        let cached = store::cache(&self.connection, &self.namespace, key.agent)?;
        let previous = &cached.discovery;
        self.mark_stale(key.agent);
        let ExactSource {
            raw,
            indexed,
            mut diagnostics,
            excluded,
        } = discover(
            reader.as_ref(),
            &self.context,
            key,
            previous,
            self.session(key)?,
        );
        self.note_excluded(excluded);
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
        let Some(mut raw) = raw else {
            return self.exact(None, diagnostics);
        };
        if indexed.is_some() {
            let rechecked = store::rechecked(&self.connection, &self.namespace, key.agent)?;
            raw.resume = refresh::resume_state(&raw, previous, &rechecked).map(|state| Resume {
                state,
                check: PrefixCheck::Whole,
            });
        }
        self.visit_live_exact(reader.as_ref(), previous, raw, diagnostics, bounds, emit)
    }

    fn visit_live_exact(
        &self,
        reader: &dyn Source,
        previous: &DiscoveryCache,
        mut raw: RawSession,
        mut diagnostics: Vec<Diagnostic>,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>> {
        let mut staged = self.stage_exact(reader, &raw, bounds)?;
        if staged.is_none() {
            let found = discover(reader, &self.context, &raw.key, previous, None);
            self.note_excluded(found.excluded);
            diagnostics = found.diagnostics;
            if let Some(fresh) = found.raw {
                raw = fresh;
                staged = self.stage_exact(reader, &raw, bounds)?;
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
            Some(session) => Ok(found(session, diagnostics)),
            None => missing(diagnostics, self.left_out()),
        }
    }

    fn stage_exact(
        &self,
        reader: &dyn Source,
        raw: &RawSession,
        bounds: Option<&RangeInclusive<u64>>,
    ) -> Result<Option<Staged>> {
        // Keep entries private until parsing and the stability check both succeed.
        let file = tempfile::tempfile_in(&self.staging.path)
            .map_err(|error| lock::io(&self.staging.path, error))?;
        let mut writer = BufWriter::new(file);
        let prefix = raw.resume.as_ref().map_or(0, |resume| resume.state.entries);
        let mut stage_failed = false;
        let parsed = parse_verified(reader, raw, prefix, &mut |entry| {
            if bounds.is_some_and(|bounds| !bounds.contains(&entry.index)) {
                return Ok(());
            }
            let write = serde_json::to_writer(&mut writer, &entry);
            stage_failed |= write.is_err();
            write.map_err(Error::from)
        });
        if stage_failed {
            return Err(parsed.err().unwrap_or_else(|| {
                Error::InvalidArgument("source swallowed an entry staging failure".into())
            }));
        }
        let Ok(Some(parsed)) = parsed else {
            return Ok(None);
        };
        let mut entries = writer
            .into_inner()
            .map_err(|error| lock::io(&self.staging.path, error.into_error()))?;
        entries
            .rewind()
            .map_err(|error| lock::io(&self.staging.path, error))?;
        Ok(Some(Staged {
            session: parsed.session,
            diagnostics: parsed.diagnostics,
            prefix,
            entries,
        }))
    }
}

pub(super) fn parse_verified(
    reader: &dyn Source,
    raw: &RawSession,
    first: u64,
    visit: &mut dyn FnMut(Entry) -> Result<()>,
) -> Result<Option<ParsedSession>> {
    let transcript = reader.transcript(raw);
    let before = transcript.and_then(refresh::stat);
    if transcript.is_some() && before.is_none() {
        return Ok(None);
    }
    let mut expected = first;
    let parsed = reader.parse(raw, &mut |entry| {
        refresh::advance_entry(&mut expected, entry.index)?;
        visit(entry)
    });
    let mut parsed = parsed?;
    if parsed.session.key != raw.key
        || parsed.session.source != raw.source
        || transcript
            .zip(before)
            .is_some_and(|(path, before)| !refresh::stable(&before, refresh::stat(path).as_ref()))
    {
        return Ok(None);
    }
    if !parsed.complete && parsed.diagnostics.is_empty() {
        parsed.diagnostics.push(partial(raw));
    }
    Ok(Some(parsed))
}

fn discover(
    reader: &dyn Source,
    context: &Context,
    key: &SessionKey,
    previous: &DiscoveryCache,
    indexed: Option<Session>,
) -> ExactSource {
    select(reader.discover(context, previous), key, indexed)
}

pub(super) fn select(
    found: Result<Discovery>,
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
        };
    };
    let excluded = discovery.excluded;
    let complete =
        discovery.complete_agents.contains(&key.agent) && discovery.diagnostics.is_empty();
    let mut diagnostics = discovery.diagnostics;
    if diagnostics.is_empty() && !complete {
        diagnostics.push(refresh::diagnostic(
            key.agent,
            None,
            "incomplete_inventory",
            "Selected source inventory is incomplete",
        ));
    }
    let indexed = indexed.filter(|session| {
        discovery
            .sessions
            .iter()
            .find(|raw| raw.source == session.source)
            .map_or(!complete, |raw| raw.key == *key)
    });
    refresh::extend_diagnostics(&mut diagnostics, discovery.advisories);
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
    ExactSource {
        raw,
        indexed,
        diagnostics,
        excluded,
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

pub(super) fn missing<T>(mut diagnostics: Vec<Diagnostic>, excluded: bool) -> Result<Envelope<T>> {
    if diagnostics.is_empty() {
        return Err(not_found(excluded));
    }
    diagnostics.extend(excluded.then(exclude::note));
    Ok(Envelope {
        version: 1,
        incomplete: true,
        diagnostics,
        data: None,
    })
}

fn partial(raw: &RawSession) -> Diagnostic {
    refresh::diagnostic(
        raw.key.agent,
        Some(raw.source.clone()),
        "partial_source",
        "Source parsing was incomplete",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agent, sources::source_for, testing::context};
    use std::fs;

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
        let reader = source_for(&ctx, Agent::Claude).unwrap();
        let found = reader.discover(&ctx, &DiscoveryCache::default()).unwrap();
        let raw = &found.sessions[0];
        let index = IndexSession::open(&ctx).unwrap();
        let staged = index
            .stage_exact(reader.as_ref(), raw, Some(&(1..=1)))
            .unwrap()
            .unwrap();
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
}
