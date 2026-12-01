use crate::{
    Entry, Envelope, Kind, ReadMode, ReadOptions, ReadPage, Result, Session, dto::format_timestamp,
};

pub(crate) fn run(
    options: &ReadOptions,
    visit: impl FnOnce(&mut dyn FnMut(Entry) -> Result<()>) -> Result<Envelope<Session>>,
) -> Result<Envelope<ReadPage>> {
    let mut text = String::new();
    let mut total_chars = 0;
    let mut returned_chars = 0;
    let envelope = visit(&mut |entry| {
        if entry.kind == Kind::Tool && options.mode != ReadMode::Log
            || entry.kind == Kind::Meta && options.mode == ReadMode::Lite
        {
            return Ok(());
        }
        let timestamp = match entry.timestamp_raw.as_deref().filter(|s| !s.is_empty()) {
            Some(raw) => Some(raw.to_string()),
            None => entry.timestamp.map(format_timestamp).transpose()?,
        };
        let heading = format!(
            "{}[{}/{}]\n",
            timestamp.map(|s| format!("{s} ")).unwrap_or_default(),
            entry.role,
            entry.kind.as_str()
        );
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

pub(crate) fn python_whitespace(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}
