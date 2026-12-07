use slimetrail::{SearchTotal, Sort, api::SearchSnippet, dto::SearchHitDtoWithSnippets};
use std::{
    fmt::{self, Write as _},
    io::{self, Write},
};

pub(super) type Hit = SearchHitDtoWithSnippets<SearchSnippet>;

pub(super) fn hit(out: &mut dyn Write, hit: &Hit, first: bool, sort: Sort) -> io::Result<()> {
    if !first {
        writeln!(out)?;
    }
    writeln!(out, "Ref: {}", DisplayText(&hit.session.r#ref))?;
    let ordered_by = match sort {
        Sort::Oldest => Some(("Started", hit.session.first_ts.as_deref())),
        Sort::FirstMatch => Some(("First match", hit.first_match_ts.as_deref())),
        Sort::Score | Sort::Recent | Sort::LeastRecent => None,
    };
    for (label, value) in [
        ("Title", hit.session.title.as_deref()),
        ("Cwd", hit.session.cwd.as_deref()),
        ("Updated", hit.session.last_ts.as_deref()),
    ]
    .into_iter()
    .chain(ordered_by)
    {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            writeln!(out, "{label}: {}", DisplayText(value))?;
        }
    }
    writeln!(out, "Occurrences: {} | Score: {}", hit.matches, hit.score)?;
    hit.snippets
        .iter()
        .enumerate()
        .try_for_each(|(i, snippet)| {
            write!(out, "  ")?;
            if let Some(Some(index)) = hit
                .snippet_locations
                .as_ref()
                .and_then(|locations| locations.get(i))
            {
                write!(out, "[entry {index}] ")?;
            }
            match snippet.match_parts() {
                Some((before, matched, after)) => writeln!(
                    out,
                    "{}\x1b[1;4m{}\x1b[0m{}",
                    DisplayText(before),
                    DisplayText(matched),
                    DisplayText(after),
                ),
                None => writeln!(out, "{}", DisplayText(snippet.text())),
            }
        })
}

pub(super) fn reference(out: &mut dyn Write, hit: &Hit) -> io::Result<()> {
    writeln!(out, "{}", DisplayText(&hit.session.r#ref))
}

pub(super) fn footer(out: &mut dyn Write, count: usize, incomplete: bool) -> io::Result<()> {
    match (count, incomplete) {
        (0, false) => writeln!(out, "No matches."),
        (0, true) => writeln!(out, "No matches in available sources (search incomplete)."),
        (_, false) => writeln!(out, "\nReturned sessions: {count}"),
        (_, true) => writeln!(out, "\nReturned sessions: {count} (search incomplete)"),
    }
}

pub(super) fn totals(out: &mut dyn Write, total: &SearchTotal, incomplete: bool) -> io::Result<()> {
    let status = if incomplete {
        " (search incomplete)"
    } else {
        ""
    };
    writeln!(out, "Matching sessions: {}{status}", total.sessions)?;
    writeln!(out, "Matches: {}", total.matches)
}

pub(super) struct DisplayText<'a>(pub(super) &'a str);

impl fmt::Display for DisplayText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        display_escaped(f, self.0, false)
    }
}

pub(super) struct DisplayLines<'a>(pub(super) &'a str);

impl fmt::Display for DisplayLines<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        display_escaped(f, self.0, true)
    }
}

fn display_escaped(f: &mut fmt::Formatter<'_>, text: &str, preserve_newlines: bool) -> fmt::Result {
    text.chars().try_for_each(|ch| {
        if (ch.is_control() && !(preserve_newlines && ch == '\n'))
            || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            write!(f, "{}", ch.escape_default())
        } else {
            f.write_char(ch)
        }
    })
}
