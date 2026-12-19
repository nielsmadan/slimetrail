use super::{
    metadata::workspace_path,
    proto::{Malformed, Message},
    steps::{Call, LogKind, Logs, Step, spec},
};
use crate::{Error, Result, sources::sqlite};
use rusqlite::{Connection, OptionalExtension, Row};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Clone, Copy)]
enum DecodeError {
    Malformed,
    Unsupported,
}

impl From<Malformed> for DecodeError {
    fn from(_: Malformed) -> Self {
        Self::Malformed
    }
}

type DecodeResult<T> = std::result::Result<T, DecodeError>;

const fn status(code: u64) -> Option<&'static str> {
    match code {
        2 => Some("RUNNING"),
        3 => Some("DONE"),
        6 => Some("CANCELED"),
        7 => Some("ERROR"),
        _ => None,
    }
}

const fn unsupported() -> DecodeError {
    DecodeError::Unsupported
}

fn time(metadata: &Message<'_>) -> DecodeResult<Option<jiff::Timestamp>> {
    let Some(stamp) = metadata.message(1)? else {
        return Ok(None);
    };
    let seconds = i64::from_ne_bytes(stamp.integer(1)?.unwrap_or_default().to_ne_bytes());
    let nanos = i32::try_from(stamp.integer(2)?.unwrap_or_default()).map_err(|_| unsupported())?;
    jiff::Timestamp::new(seconds, nanos)
        .map(Some)
        .map_err(|_| unsupported())
}

fn text_fields(message: &Message<'_>, fields: &[u32]) -> DecodeResult<Vec<String>> {
    fields
        .iter()
        .map(|field| message.texts(*field))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map(|texts| {
            texts
                .into_iter()
                .flatten()
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
                .collect()
        })
        .map_err(DecodeError::from)
}

fn nested_text(message: &Message<'_>, field: u32, parts: &[u32]) -> DecodeResult<Vec<String>> {
    let mut texts = Vec::new();
    for nested in message.messages(field)? {
        texts.extend(text_fields(&nested, parts)?);
    }
    Ok(texts)
}

fn joined(texts: &[String]) -> Option<String> {
    let mut unique = Vec::new();
    for text in texts {
        if !unique.contains(&text.as_str()) {
            unique.push(text.as_str());
        }
    }
    (!unique.is_empty()).then(|| unique.join("\n"))
}

struct NativeRow {
    index: u64,
    kind: u64,
    status: u64,
    metadata: Option<Vec<u8>>,
    error: Option<Vec<u8>>,
    payload: Option<Vec<u8>>,
    format: Option<u64>,
}

impl NativeRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            index: row.get(0)?,
            kind: row.get(1)?,
            status: row.get(2)?,
            metadata: row.get(3)?,
            error: row.get(4)?,
            payload: row.get(5)?,
            format: row.get(6)?,
        })
    }

    fn stub(&self) -> DecodeResult<Step> {
        let kind = spec(self.kind);
        let mut step = Step {
            index: self.index,
            kind: kind.map_or_else(String::new, |spec| spec.name.into()),
            source: kind.map_or_else(String::new, |spec| spec.source.into()),
            status: status(self.status).unwrap_or_default().into(),
            ..Step::default()
        };
        if let Some(metadata) = self.metadata.as_deref() {
            fill_metadata(&mut step, &Message::parse(metadata)?)?;
        }
        Ok(step)
    }
}

struct Decoded {
    step: Step,
    witness: Vec<String>,
    complete: bool,
}

fn fill_metadata(step: &mut Step, metadata: &Message<'_>) -> DecodeResult<()> {
    if step.created_at.is_none() {
        step.created_at = time(metadata)?.map(|stamp| stamp.to_string());
    }
    if step.tool_name.is_none() {
        step.tool_name = metadata
            .message(4)?
            .map(|tool| tool.text(2))
            .transpose()?
            .flatten()
            .map(str::to_owned);
    }
    Ok(())
}

fn planner(body: &Message<'_>, mut step: Step) -> DecodeResult<Step> {
    step.content = body.text(1)?.or(body.text(8)?).map(str::to_owned);
    step.thinking = body.text(3)?.map(str::to_owned);
    step.tool_calls = Some(
        body.messages(7)?
            .into_iter()
            .map(|call| {
                let name = call
                    .text(2)?
                    .or(call.text(9)?)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(unsupported)?;
                let args = call
                    .text(3)?
                    .map_or(Value::Null, |args| Value::String(args.into()));
                Ok(Call::new(name.into(), args))
            })
            .collect::<DecodeResult<Vec<_>>>()?,
    );
    Ok(step)
}

fn error_text(message: &Message<'_>) -> DecodeResult<Option<String>> {
    Ok(joined(&text_fields(message, &[2, 3])?))
}

fn tool_content(kind: &str, body: &Message<'_>) -> DecodeResult<(Vec<String>, bool)> {
    let mut texts = match kind {
        "GENERIC" => nested_text(body, 2, &[1])?,
        "RUN_COMMAND" => {
            let mut output = text_fields(body, &[2])?;
            output.extend(nested_text(body, 21, &[1])?);
            output
        }
        "VIEW_FILE" => text_fields(body, &[1, 4])?,
        "LIST_DIRECTORY" => nested_text(body, 3, &[1])?,
        "GREP_SEARCH" => nested_text(body, 4, &[1, 3, 4])?,
        "SEARCH_WEB" => text_fields(body, &[5])?,
        "CODE_ACTION" => {
            let mut output = Vec::new();
            for action in body.messages(1)? {
                for change in action.messages(1)? {
                    for location in change.messages(4)? {
                        output.extend(nested_text(&location, 6, &[2])?);
                    }
                }
            }
            if output.is_empty() {
                for result in body.messages(2)? {
                    output.extend(nested_text(&result, 1, &[8])?);
                }
            }
            output
        }
        "ASK_QUESTION" => {
            let mut output = Vec::new();
            for question in body.messages(1)? {
                output.extend(text_fields(&question, &[1, 4])?);
                output.extend(nested_text(&question, 2, &[1, 2])?);
            }
            output
        }
        "TOOL_ERROR" => Vec::new(),
        _ => return Err(unsupported()),
    };
    let complete = !matches!(kind, "CODE_ACTION")
        && (!texts.is_empty() || matches!(kind, "LIST_DIRECTORY" | "GREP_SEARCH" | "TOOL_ERROR"));
    if kind == "LIST_DIRECTORY" {
        texts.splice(0..0, text_fields(body, &[1])?);
    }
    Ok((texts, complete))
}

impl Decoded {
    fn decode(row: &NativeRow) -> DecodeResult<Self> {
        if row.format.is_some_and(|format| format != 0) {
            return Err(unsupported());
        }
        let spec = spec(row.kind).ok_or_else(unsupported)?;
        let payload = Message::parse(row.payload.as_deref().ok_or_else(unsupported)?)?;
        if payload.integer(1)? != Some(row.kind) || payload.integer(4)? != Some(row.status) {
            return Err(DecodeError::Malformed);
        }
        let mut step = row.stub()?;
        if let Some(meta) = payload.message(5)? {
            fill_metadata(&mut step, &meta)?;
        }
        let body = payload.message(spec.field)?.ok_or_else(unsupported)?;
        let mut complete = status(row.status).is_some();
        let witness = match spec.name {
            "USER_INPUT" => {
                let prompt = body.text(2)?.ok_or(DecodeError::Malformed)?;
                step.content = Some(prompt.to_owned());
                step.user_context = Some(String::new());
                Vec::new()
            }
            "PLANNER_RESPONSE" => {
                step = planner(&body, step)?;
                Vec::new()
            }
            "CHECKPOINT" => text_fields(&body, &[4, 5])?,
            "EPHEMERAL_MESSAGE" => text_fields(&body, &[1])?,
            "SYSTEM_MESSAGE" => {
                let mut text = text_fields(&body, &[1])?;
                text.extend(nested_text(&body, 2, &[2])?);
                text.extend(nested_text(&body, 4, &[2, 3, 4])?);
                text
            }
            "ERROR_MESSAGE" => nested_text(&body, 3, &[9, 2])?,
            "CONVERSATION_HISTORY" => Vec::new(),
            _ => {
                let (text, recovered) = tool_content(spec.name, &body)?;
                complete &=
                    recovered || matches!(step.status.as_str(), "RUNNING" | "CANCELED" | "ERROR");
                step.mixed_tool = spec.name == "RUN_COMMAND" && body.text(2)?.is_some();
                text
            }
        };
        if !matches!(spec.name, "PLANNER_RESPONSE" | "USER_INPUT") {
            step.content = joined(&witness);
        }
        if matches!(step.status.as_str(), "ERROR" | "CANCELED") {
            let error = row
                .error
                .as_deref()
                .map(Message::parse)
                .transpose()?
                .or(payload.message(31)?);
            if let Some(error) = error {
                step.error = error_text(&error)?;
            }
        }
        Ok(Self {
            step,
            witness,
            complete,
        })
    }

    fn matches_content(&self, candidate: &Step) -> bool {
        if self.step.error.as_ref().is_some_and(|native| {
            candidate
                .error
                .as_ref()
                .is_some_and(|export| native != export)
        }) {
            return false;
        }
        match self.step.kind.as_str() {
            "USER_INPUT" => candidate.context_for(self.step.text()).is_some(),
            "PLANNER_RESPONSE" => {
                candidate.text() == self.step.text()
                    && candidate.reasoning() == self.step.reasoning()
                    && candidate.calls() == self.step.calls()
            }
            "GENERIC" => candidate.text().trim() == self.step.text().trim(),
            _ => {
                !self.witness.is_empty()
                    && self
                        .witness
                        .iter()
                        .all(|text| contains_text(candidate.text(), text))
            }
        }
    }

    fn reconcile(mut self, logs: &mut Logs) -> Result<(Step, bool)> {
        if self.complete && self.step.kind != "USER_INPUT" {
            return Ok((self.step, true));
        }
        let selection = select_export(logs, &self.step, |candidate| {
            self.matches_content(candidate)
        })?;
        if selection.ambiguous {
            return Ok((self.step, false));
        }
        let Some(export) = selection.step else {
            return Ok((self.step, self.complete));
        };
        if self.step.kind == "USER_INPUT" {
            let context = export.context_for(self.step.text()).unwrap_or_default();
            if context.is_empty() {
                return Ok((self.step, self.complete));
            }
            if selection.corroborated {
                self.step.user_context = Some(context);
                return Ok((self.step, self.complete));
            }
            return Ok((self.step, false));
        }
        if selection.corroborated && !self.step.status.is_empty() {
            return Ok((enrich(export, &self.step), true));
        }
        Ok((self.step, false))
    }
}

fn contains_text(content: &str, witness: &str) -> bool {
    if content.contains(witness) {
        return true;
    }
    let mut remaining = content;
    for line in witness.lines().filter(|line| !line.trim().is_empty()) {
        let Some((_, rest)) = remaining.split_once(line.trim_end()) else {
            return false;
        };
        remaining = rest;
    }
    true
}

fn same_identity(native: &Step, export: &Step) -> bool {
    (native.kind.is_empty() || native.kind == export.kind)
        && (native.source.is_empty() || native.source == export.source)
        && (native.status.is_empty() || native.status == export.status)
        && matching_time(native, export)
}

fn matching_time(native: &Step, export: &Step) -> bool {
    let (Some(native), Some(timestamp)) = (native.time(), export.time()) else {
        return false;
    };
    if native.as_second() != timestamp.as_second() {
        return false;
    }
    let digits = export
        .created_at
        .as_deref()
        .and_then(|time| time.split_once('.'))
        .map_or(0, |(_, fraction)| {
            fraction
                .bytes()
                .take_while(u8::is_ascii_digit)
                .take(9)
                .count()
        });
    let precision = 10i32.pow(9 - u32::try_from(digits).unwrap_or_default());
    native.subsec_nanosecond() / precision == timestamp.subsec_nanosecond() / precision
}

#[derive(Default)]
struct ExportSelection {
    step: Option<Step>,
    ambiguous: bool,
    corroborated: bool,
}

fn select_export(
    logs: &mut Logs,
    native: &Step,
    matches: impl Fn(&Step) -> bool,
) -> Result<ExportSelection> {
    let mut selection = ExportSelection::default();
    let mut origin = LogKind::Full;
    logs.visit_candidates(native.index, &mut |candidate, kind| {
        if !candidate.truncated() && same_identity(native, &candidate) && matches(&candidate) {
            if let Some(previous) = selection.step.as_ref() {
                selection.ambiguous |= !previous.same_version(&candidate);
            } else {
                selection.step = Some(candidate);
                origin = kind;
            }
        }
        Ok(())
    })?;
    if let Some(selected) = selection.step.as_ref().filter(|_| !selection.ambiguous) {
        selection.corroborated = native.time() == selected.time();
        if !selection.corroborated {
            logs.visit_candidates(native.index, &mut |candidate, kind| {
                if kind != origin
                    && same_identity(native, &candidate)
                    && selected.same_version(&candidate)
                {
                    selection.corroborated = true;
                }
                Ok(())
            })?;
        }
    }
    Ok(selection)
}

fn enrich(export: Step, native: &Step) -> Step {
    Step {
        created_at: native.created_at.clone().or(export.created_at),
        tool_name: native.tool_name.clone(),
        mixed_tool: native.mixed_tool,
        error: native.error.clone().or(export.error),
        ..export
    }
}

pub(super) struct Read {
    pub missing: u64,
    pub malformed: u64,
    pub count: u64,
    pub gaps: bool,
}

pub(super) fn read(
    connection: &Connection,
    logs: &mut Logs,
    visit: &mut dyn FnMut(Step) -> Result<()>,
) -> Result<Read> {
    if !sqlite::table_exists(connection, "steps")? {
        return Err(Error::InvalidArgument(
            "Antigravity steps table is unavailable".into(),
        ));
    }
    let columns = sqlite::columns(connection, "steps")?;
    sqlite::require(
        &columns,
        &["idx", "step_type", "status", "step_payload"],
        "Antigravity steps",
    )?;
    let sql = format!(
        "SELECT idx, step_type, status, {}, {}, step_payload, {} FROM steps ORDER BY idx",
        sqlite::optional(&columns, "metadata"),
        sqlite::optional(&columns, "error_details"),
        sqlite::optional(&columns, "step_format")
    );
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut result = Read {
        missing: 0,
        malformed: 0,
        count: 0,
        gaps: false,
    };
    while let Some(row) = rows.next()? {
        let expected = result.count;
        result.count += 1;
        let Ok(row) = NativeRow::read(row) else {
            result.malformed += 1;
            continue;
        };
        result.gaps |= row.index != expected;
        match Decoded::decode(&row) {
            Ok(decoded) => {
                let (step, complete) = decoded.reconcile(logs)?;
                result.missing += u64::from(!complete);
                visit(step)?;
            }
            Err(DecodeError::Malformed) => result.malformed += 1,
            Err(DecodeError::Unsupported) => {
                result.missing += 1;
                if let Ok(stub) = row.stub() {
                    let selection =
                        select_export(logs, &stub, |candidate| stub.time() == candidate.time())?;
                    if let Some(step) = selection.step.filter(|_| !selection.ambiguous) {
                        visit(enrich(step, &stub))?;
                    }
                }
            }
        }
    }
    Ok(result)
}

pub(super) fn workspace(connection: &Connection) -> Result<Option<PathBuf>> {
    if !sqlite::table_exists(connection, "trajectory_metadata_blob")? {
        return Ok(None);
    }
    let data: Option<Vec<u8>> = connection
        .query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE id='main'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(data) = data else {
        return Ok(None);
    };
    let metadata = Message::parse(&data)?;
    for workspace in metadata.messages(1)? {
        if let Some(uri) = workspace.text(1)?
            && let Some(path) = workspace_path(uri)?
        {
            return Ok(Some(path));
        }
    }
    metadata
        .text(7)?
        .map(workspace_path)
        .transpose()
        .map(Option::flatten)
}
