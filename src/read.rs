use crate::{
    Diagnostic, Entry, Envelope, Error, Kind, ReadMode, ReadOptions, ReadPage, Result, Session,
    dto::format_timestamp,
};
use std::ops::RangeInclusive;

pub(crate) fn run(
    options: &ReadOptions,
    visit: impl FnOnce(
        Option<&RangeInclusive<u64>>,
        &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>>,
) -> Result<Envelope<ReadPage>> {
    let mut text = String::new();
    let mut total_chars = 0;
    let mut returned_chars = 0;
    let window_bounds = options.window.map(|window| {
        window.index.saturating_sub(window.context)..=window.index.saturating_add(window.context)
    });
    let mut anchor_visible = None;
    let mut anchor_rendered = false;
    let mut rendering_error = None;
    let mut envelope = visit(window_bounds.as_ref(), &mut |entry| {
        let hidden = entry.kind == Kind::Tool && options.mode != ReadMode::Log
            || entry.kind == Kind::Meta && options.mode == ReadMode::Lite;
        let anchor = options
            .window
            .is_some_and(|window| entry.index == window.index);
        if anchor {
            anchor_visible = Some(!hidden);
        }
        if hidden {
            return Ok(());
        }
        let timestamp = match entry.timestamp_raw.as_deref().filter(|s| !s.is_empty()) {
            Some(raw) => Some(raw.to_string()),
            None => match entry.timestamp.map(format_timestamp).transpose() {
                Ok(timestamp) => timestamp,
                Err(error) if options.window.is_some() => {
                    rendering_error.get_or_insert(error);
                    return Ok(());
                }
                Err(error) => return Err(error),
            },
        };
        let heading = format!(
            "{}{}[{}/{}]\n",
            options
                .window
                .map(|_| format!("[entry {}] ", entry.index))
                .unwrap_or_default(),
            timestamp.map(|s| format!("{s} ")).unwrap_or_default(),
            entry.role,
            entry.kind.as_str()
        );
        anchor_rendered |= anchor;
        for part in [
            heading.as_str(),
            entry.text.trim_end_matches(python_whitespace),
            "\n\n",
        ] {
            let count = part.chars().count();
            let start = options.offset.saturating_sub(total_chars);
            let take = options.max_chars - returned_chars;
            if start < count && take > 0 {
                let appended = (count - start).min(take);
                text.extend(part.chars().skip(start).take(appended));
                returned_chars += appended;
            }
            total_chars += count;
        }
        Ok(())
    })?;
    if let Some(window) = options.window {
        validate_anchor(&mut envelope, window.index, anchor_visible)?;
    }
    if let Some(error) = rendering_error
        && envelope.data.is_some()
    {
        if !envelope.incomplete {
            return Err(error);
        }
        envelope.diagnostics.push(Diagnostic {
            agent: envelope.data.as_ref().map(|session| session.key.agent),
            source: envelope.data.as_ref().map(|session| session.source.clone()),
            code: "read_render_failed".into(),
            message: "Could not render entries in window: invalid timestamp".into(),
        });
        if !anchor_rendered {
            envelope.data = None;
        }
    }
    let end = options.offset.saturating_add(returned_chars);
    let truncated = end < total_chars;
    Ok(Envelope {
        version: envelope.version,
        incomplete: envelope.incomplete,
        diagnostics: envelope.diagnostics,
        data: envelope.data.map(|session| ReadPage {
            session,
            mode: options.mode,
            text,
            offset: options.offset,
            next_offset: truncated.then_some(end),
            total_chars,
            returned_chars,
            truncated,
        }),
    })
}

fn validate_anchor(
    envelope: &mut Envelope<Session>,
    index: u64,
    anchor_visible: Option<bool>,
) -> Result<()> {
    if anchor_visible == Some(true) {
        return Ok(());
    }
    let hidden = anchor_visible == Some(false);
    let message = if hidden {
        format!("Entry {index} is hidden in this mode; use --mode log")
    } else {
        format!("Entry {index} not found; re-search for its current location")
    };
    if !envelope.incomplete {
        return Err(Error::InvalidArgument(message));
    }
    if hidden {
        envelope.diagnostics.push(Diagnostic {
            agent: envelope.data.as_ref().map(|session| session.key.agent),
            source: envelope.data.as_ref().map(|session| session.source.clone()),
            code: "entry_hidden".into(),
            message,
        });
    }
    envelope.data = None;
    Ok(())
}

pub(crate) fn python_whitespace(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EntryWindow, Searchable};

    #[test]
    fn window_render_errors_wait_for_anchor_and_final_source_diagnostics() {
        let session = Session {
            key: "codex:sample".parse().unwrap(),
            title: None,
            title_origin: None,
            source_updated_at: None,
            cwd: None,
            branch: None,
            started_at: None,
            updated_at: None,
            parent: None,
            source: "synthetic".into(),
            archived: false,
        };
        let entry = Entry {
            session: session.key.clone(),
            index: 0,
            source_id: "0".into(),
            timestamp: Some(i64::MAX),
            timestamp_raw: None,
            role: "user".into(),
            kind: Kind::Message,
            subtype: None,
            tool_name: None,
            automated: false,
            origin: slugline::EntryOrigin::Unknown,
            text: "private synthetic marker".into(),
            searchable: Searchable::Text,
        };
        for incomplete in [false, true] {
            for anchor in [0, 1, 2] {
                let mut finished = false;
                let result = run(
                    &ReadOptions {
                        mode: ReadMode::Lite,
                        offset: 0,
                        max_chars: 1000,
                        window: Some(EntryWindow {
                            index: anchor,
                            context: 2,
                        }),
                    },
                    |_, visitor| {
                        visitor(entry.clone())?;
                        visitor(Entry {
                            index: 1,
                            kind: Kind::Tool,
                            ..entry.clone()
                        })?;
                        finished = true;
                        Ok(Envelope {
                            version: 1,
                            incomplete,
                            diagnostics: if incomplete {
                                vec![Diagnostic {
                                    agent: Some(session.key.agent),
                                    source: Some(session.source.clone()),
                                    code: "malformed_records".into(),
                                    message: "synthetic source diagnostic".into(),
                                }]
                            } else {
                                vec![]
                            },
                            data: Some(session.clone()),
                        })
                    },
                );
                assert!(finished);
                if incomplete {
                    let envelope = result.unwrap();
                    assert!(envelope.incomplete);
                    assert!(envelope.data.is_none());
                    let codes: Vec<_> = envelope
                        .diagnostics
                        .iter()
                        .map(|d| d.code.as_str())
                        .collect();
                    assert_eq!(
                        codes,
                        match anchor {
                            0 => vec!["malformed_records", "read_render_failed"],
                            1 => vec!["malformed_records", "entry_hidden"],
                            _ => vec!["malformed_records"],
                        }
                    );
                    assert!(
                        !format!("{:?}", envelope.diagnostics).contains("private synthetic marker")
                    );
                } else {
                    let message = result.unwrap_err().to_string();
                    assert!(message.contains(match anchor {
                        0 => "invalid timestamp",
                        1 => "use --mode log",
                        _ => "re-search",
                    }));
                }
            }
        }
    }
}
