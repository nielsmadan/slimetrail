use crate::{
    Agent, Diagnostic, Entry, Error, Kind, Result, Searchable, SessionKey, Timestamp,
    sources::{
        jsonl::{open_regular, positioned_records},
        value::diagnostic,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy)]
pub(super) struct Spec {
    code: u64,
    pub name: &'static str,
    pub field: u32,
    pub source: &'static str,
    tool: Option<&'static str>,
}

const fn step_spec(
    code: u64,
    name: &'static str,
    field: u32,
    source: &'static str,
    tool: Option<&'static str>,
) -> Spec {
    Spec {
        code,
        name,
        field,
        source,
        tool,
    }
}

const SPECS: &[Spec] = &[
    step_spec(5, "CODE_ACTION", 10, "MODEL", None),
    step_spec(7, "GREP_SEARCH", 13, "MODEL", Some("grep_search")),
    step_spec(8, "VIEW_FILE", 14, "MODEL", Some("view_file")),
    step_spec(9, "LIST_DIRECTORY", 15, "MODEL", Some("list_dir")),
    step_spec(14, "USER_INPUT", 19, "USER_EXPLICIT", None),
    step_spec(15, "PLANNER_RESPONSE", 20, "MODEL", None),
    step_spec(17, "ERROR_MESSAGE", 24, "SYSTEM", None),
    step_spec(21, "RUN_COMMAND", 28, "MODEL", Some("run_command")),
    step_spec(23, "CHECKPOINT", 30, "SYSTEM", None),
    step_spec(28, "TOOL_ERROR", 37, "MODEL", None),
    step_spec(33, "SEARCH_WEB", 42, "MODEL", Some("search_web")),
    step_spec(90, "EPHEMERAL_MESSAGE", 103, "SYSTEM", None),
    step_spec(98, "CONVERSATION_HISTORY", 111, "SYSTEM", None),
    step_spec(101, "SYSTEM_MESSAGE", 114, "SYSTEM", None),
    step_spec(132, "GENERIC", 140, "MODEL", None),
    step_spec(138, "ASK_QUESTION", 154, "MODEL", Some("ask_question")),
];

pub(super) fn spec(code: u64) -> Option<Spec> {
    SPECS.iter().find(|spec| spec.code == code).copied()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct Call {
    pub name: String,
    #[serde(default)]
    pub args: Value,
}

impl Call {
    pub(super) fn new(name: String, args: Value) -> Self {
        let args = match args {
            Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
            other => other,
        };
        Self { name, args }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct Step {
    #[serde(rename = "step_index")]
    pub index: u64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub status: String,
    pub created_at: Option<String>,
    pub content: Option<String>,
    pub thinking: Option<String>,
    pub tool_calls: Option<Vec<Call>>,
    pub error: Option<String>,
    pub truncated_fields: Option<Vec<String>>,
    #[serde(skip)]
    pub tool_name: Option<String>,
    #[serde(skip)]
    pub mixed_tool: bool,
    #[serde(skip)]
    pub user_context: Option<String>,
}

impl Step {
    pub(super) fn time(&self) -> Option<jiff::Timestamp> {
        self.created_at.as_deref()?.parse().ok()
    }

    pub(super) fn truncated(&self) -> bool {
        self.truncated_fields
            .as_ref()
            .is_some_and(|fields| !fields.is_empty())
    }

    pub(super) fn calls(&self) -> &[Call] {
        self.tool_calls.as_deref().unwrap_or_default()
    }

    pub(super) fn text(&self) -> &str {
        self.content.as_deref().unwrap_or_default()
    }

    pub(super) fn reasoning(&self) -> &str {
        self.thinking.as_deref().unwrap_or_default()
    }

    pub(super) fn context_for(&self, native: &str) -> Option<String> {
        if self.text().trim() == native.trim() {
            return Some(String::new());
        }
        let wrapper = format!("<USER_REQUEST>{}</USER_REQUEST>", native.trim());
        if let Some((before, after)) = self.text().split_once(&wrapper) {
            return Some(
                [before.trim(), after.trim()]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            );
        }
        let (request, context) = user_parts(self.text());
        (request.trim() == native.trim()).then_some(context)
    }

    fn truncates(&self, field: &str) -> bool {
        self.truncated_fields
            .as_ref()
            .is_some_and(|fields| fields.iter().any(|name| name == field))
    }

    fn compatible_text(&self, other: &Self, field: &str, a: &str, b: &str) -> bool {
        match (self.truncates(field), other.truncates(field)) {
            (true, false) => clipped_matches(b, a),
            (false, true) => clipped_matches(a, b),
            _ => a == b,
        }
    }

    pub(super) fn same_version(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.source == other.source
            && self.status == other.status
            && self.time() == other.time()
            && self.compatible_text(other, "content", self.text(), other.text())
            && self.compatible_text(other, "thinking", self.reasoning(), other.reasoning())
            && self.compatible_text(
                other,
                "error",
                self.error.as_deref().unwrap_or_default(),
                other.error.as_deref().unwrap_or_default(),
            )
            && self.compatible_calls(other)
            && self.user_context == other.user_context
    }

    fn compatible_calls(&self, other: &Self) -> bool {
        let (full, clipped) = match (self.truncates("tool_calls"), other.truncates("tool_calls")) {
            (true, false) => (other.calls(), self.calls()),
            (false, true) => (self.calls(), other.calls()),
            _ => return self.calls() == other.calls(),
        };
        full.len() == clipped.len()
            && full
                .iter()
                .zip(clipped)
                .all(|(a, b)| a.name == b.name && compatible_value(&a.args, &b.args))
    }

    pub(super) fn entries(&self, session: &SessionKey, first: u64) -> Vec<Entry> {
        let timestamp = self.time().map(jiff::Timestamp::as_millisecond);
        self.parts()
            .into_iter()
            .filter(|part| !part.text.trim().is_empty())
            .enumerate()
            .map(|(ordinal, part)| Entry {
                session: session.clone(),
                index: first + ordinal as u64,
                source_id: format!("step:{}:{ordinal}", self.index),
                timestamp,
                timestamp_raw: self.created_at.clone(),
                role: part.role.into(),
                kind: part.kind,
                subtype: part.subtype,
                tool_name: part.tool_name,
                automated: part.automated,
                searchable: part.searchable,
                text: part.text,
            })
            .collect()
    }

    fn parts(&self) -> Vec<Part> {
        match self.kind.as_str() {
            "USER_INPUT" => {
                let (request, context) = self.user_context.as_ref().map_or_else(
                    || user_parts(self.text()),
                    |context| (self.text().into(), context.clone()),
                );
                vec![
                    Part {
                        automated: self.source != "USER_EXPLICIT",
                        ..Part::new("user", Kind::Message, None, request)
                    },
                    Part::meta("user_context", context),
                    Part::meta("error", self.failure_text()),
                ]
            }
            "PLANNER_RESPONSE" => [
                Part::new(
                    "assistant",
                    Kind::Meta,
                    Some("reasoning"),
                    self.reasoning().into(),
                ),
                Part::new("assistant", Kind::Message, None, self.text().into()),
            ]
            .into_iter()
            .chain(self.calls().iter().map(Part::call))
            .chain(std::iter::once(Part::meta("error", self.failure_text())))
            .collect(),
            "CHECKPOINT" => vec![
                Part {
                    role: "meta",
                    ..Part::meta("compaction", self.text().into())
                },
                Part::meta("error", self.failure_text()),
            ],
            "ERROR_MESSAGE" => vec![Part::meta("error", self.result_text())],
            "SYSTEM_MESSAGE" | "EPHEMERAL_MESSAGE" | "CONVERSATION_HISTORY" => {
                vec![
                    Part::meta(&self.kind.to_ascii_lowercase(), self.text().into()),
                    Part::meta("error", self.failure_text()),
                ]
            }
            _ if self.source == "MODEL" && (self.tool_name.is_some() || tool_kind(&self.kind)) => {
                vec![Part {
                    tool_name: self.tool_name.clone().or_else(|| {
                        SPECS
                            .iter()
                            .find(|spec| spec.name == self.kind)
                            .and_then(|spec| spec.tool)
                            .map(str::to_owned)
                    }),
                    searchable: if self.mixed_tool {
                        Searchable::Text
                    } else {
                        Searchable::ToolResult
                    },
                    ..Part::new("tool", Kind::Tool, Some("tool_result"), self.result_text())
                }]
            }
            _ => [
                Part::meta(&self.kind.to_ascii_lowercase(), self.result_text()),
                Part::new(
                    "assistant",
                    Kind::Meta,
                    Some("reasoning"),
                    self.reasoning().into(),
                ),
            ]
            .into_iter()
            .chain(self.calls().iter().map(Part::call))
            .collect(),
        }
    }

    fn result_text(&self) -> String {
        let failure = self.failure_text();
        [self.text(), failure.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn failure_text(&self) -> String {
        self.error
            .as_deref()
            .filter(|error| !error.is_empty() && !self.text().contains(error))
            .map_or_else(
                || {
                    if self.text().is_empty()
                        && matches!(self.status.as_str(), "ERROR" | "CANCELED")
                    {
                        self.status.clone()
                    } else {
                        String::new()
                    }
                },
                str::to_owned,
            )
    }
}

fn tool_kind(kind: &str) -> bool {
    kind != "PLANNER_RESPONSE"
        && SPECS
            .iter()
            .any(|spec| spec.name == kind && spec.source == "MODEL")
}

fn clipped_matches(full: &str, clipped: &str) -> bool {
    if full == clipped {
        return true;
    }
    let prefix = full
        .bytes()
        .zip(clipped.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = full
        .bytes()
        .rev()
        .zip(clipped.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    clipped
        .match_indices("\n<truncated ")
        .any(|(start, marker)| {
            let rest = &clipped[start + marker.len()..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).take(21).count();
            let Some(after) = rest[digits..].strip_prefix(" bytes>\n") else {
                return false;
            };
            let before = &clipped[..start];
            rest[..digits].parse::<usize>().is_ok_and(|omitted| {
                before
                    .len()
                    .checked_add(after.len())
                    .and_then(|length| length.checked_add(omitted))
                    == Some(full.len())
            }) && before.len() <= prefix
                && after.len() <= suffix
        })
}

fn compatible_value(full: &Value, clipped: &Value) -> bool {
    let mut pending = vec![(full, clipped)];
    while let Some((full, clipped)) = pending.pop() {
        match (full, clipped) {
            (Value::String(full), Value::String(clipped)) if clipped_matches(full, clipped) => {}
            (Value::Array(full), Value::Array(clipped)) if full.len() == clipped.len() => {
                pending.extend(full.iter().zip(clipped));
            }
            (Value::Object(full), Value::Object(clipped)) if full.len() == clipped.len() => {
                for (key, value) in full {
                    let Some(other) = clipped.get(key) else {
                        return false;
                    };
                    pending.push((value, other));
                }
            }
            _ if full == clipped => {}
            _ => return false,
        }
    }
    true
}

struct Part {
    role: &'static str,
    kind: Kind,
    subtype: Option<String>,
    tool_name: Option<String>,
    searchable: Searchable,
    automated: bool,
    text: String,
}

impl Part {
    fn new(role: &'static str, kind: Kind, subtype: Option<&str>, text: String) -> Self {
        Self {
            role,
            kind,
            subtype: subtype.map(str::to_owned),
            tool_name: None,
            searchable: Searchable::Text,
            automated: false,
            text,
        }
    }

    fn meta(subtype: &str, text: String) -> Self {
        Self {
            automated: true,
            ..Self::new("system", Kind::Meta, Some(subtype), text)
        }
    }

    fn call(call: &Call) -> Self {
        Self {
            tool_name: Some(call.name.clone()),
            ..Self::new(
                "assistant",
                Kind::Tool,
                Some("tool_call"),
                crate::sources::value::flatten(&json!({"name": call.name, "arguments": call.args})),
            )
        }
    }
}

fn user_parts(content: &str) -> (String, String) {
    let mut remaining = content;
    let mut requests = Vec::new();
    let mut injected = Vec::new();
    while let Some((before, after)) = remaining.split_once("<USER_REQUEST>") {
        let Some((request, tail)) = after.split_once("</USER_REQUEST>") else {
            break;
        };
        requests.push(request.trim());
        if !before.trim().is_empty() {
            injected.push(before.trim());
        }
        remaining = tail;
    }
    if requests.is_empty() {
        return (content.into(), String::new());
    }
    if !remaining.trim().is_empty() {
        injected.push(remaining.trim());
    }
    (requests.join("\n\n"), injected.join("\n\n"))
}

fn normalize(mut step: Step) -> Option<Step> {
    if step.kind.is_empty() || step.calls().iter().any(|call| call.name.is_empty()) {
        return None;
    }
    step.mixed_tool = step.kind == "RUN_COMMAND";
    step.tool_calls = step.tool_calls.map(|calls| {
        calls
            .into_iter()
            .map(|call| Call::new(call.name, call.args))
            .collect()
    });
    Some(step)
}

struct Transcript {
    path: PathBuf,
    reader: Option<BufReader<File>>,
    offsets: BTreeMap<u64, Vec<u64>>,
    malformed: u64,
    recheck: bool,
    unavailable: bool,
}

impl Transcript {
    fn empty(path: &Path) -> Self {
        Self {
            path: path.into(),
            reader: None,
            offsets: BTreeMap::new(),
            malformed: 0,
            recheck: false,
            unavailable: false,
        }
    }

    fn read(path: &Path, now_ms: Timestamp) -> Self {
        let mut transcript = Self::empty(path);
        if fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return transcript;
        }
        let Ok(file) = open_regular(path) else {
            transcript.unavailable = true;
            return transcript;
        };
        let tally = positioned_records(path, &file, now_ms, &mut |offset, value| {
            if let Some(step) = Step::deserialize(value).ok().and_then(normalize) {
                if step.created_at.is_some() && step.time().is_none() {
                    transcript.malformed += 1;
                }
                transcript
                    .offsets
                    .entry(step.index)
                    .or_default()
                    .push(offset);
            } else {
                transcript.malformed += 1;
            }
            Ok(true)
        });
        match tally {
            Ok(tally) => {
                transcript.malformed += tally.malformed;
                transcript.recheck = tally.recheck;
            }
            Err(_) => transcript.unavailable = true,
        }
        transcript.reader = Some(BufReader::new(file));
        transcript
    }

    fn latest(&mut self, index: u64) -> Result<Option<Step>> {
        let Some(offset) = self
            .offsets
            .get(&index)
            .and_then(|offsets| offsets.last())
            .copied()
        else {
            return Ok(None);
        };
        let reader = self.reader.as_mut().ok_or_else(changed)?;
        read_step(reader, &self.path, index, offset).map(Some)
    }

    fn visit(&mut self, index: u64, visit: &mut dyn FnMut(Step) -> Result<()>) -> Result<()> {
        if let Some(offsets) = self.offsets.get(&index) {
            let reader = self.reader.as_mut().ok_or_else(changed)?;
            for offset in offsets.iter().rev() {
                visit(read_step(reader, &self.path, index, *offset)?)?;
            }
        }
        Ok(())
    }

    fn diagnostics(&self) -> impl Iterator<Item = Diagnostic> + '_ {
        [
            (
                self.malformed > 0,
                "malformed_records",
                "Antigravity transcript contains malformed records",
            ),
            (
                self.unavailable,
                "source_unavailable",
                "Antigravity transcript could not be read",
            ),
        ]
        .into_iter()
        .filter(|(failed, _, _)| *failed)
        .map(|(_, code, message)| diagnostic(Agent::Antigravity, &self.path, code, message))
    }
}

fn changed() -> Error {
    Error::InvalidArgument("Antigravity transcript changed during parsing".into())
}

fn read_step(reader: &mut BufReader<File>, path: &Path, index: u64, offset: u64) -> Result<Step> {
    let mut bytes = Vec::new();
    reader
        .seek(SeekFrom::Start(offset))
        .and_then(|_| reader.read_until(b'\n', &mut bytes))
        .map_err(|source| Error::Io {
            path: path.into(),
            source,
        })?;
    let step = serde_json::from_slice::<Step>(&bytes)
        .ok()
        .and_then(normalize)
        .filter(|step| step.index == index)
        .ok_or_else(changed)?;
    Ok(step)
}

pub(super) struct Logs {
    full: Transcript,
    compact: Transcript,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LogKind {
    Full,
    Compact,
}

impl Logs {
    pub(super) fn empty(full: &Path, compact: &Path) -> Self {
        Self {
            full: Transcript::empty(full),
            compact: Transcript::empty(compact),
        }
    }

    pub(super) fn read(full: &Path, compact: &Path, now_ms: Timestamp) -> Self {
        Self {
            full: Transcript::read(full, now_ms),
            compact: Transcript::read(compact, now_ms),
        }
    }

    pub(super) fn visit_candidates(
        &mut self,
        index: u64,
        visit: &mut dyn FnMut(Step, LogKind) -> Result<()>,
    ) -> Result<()> {
        self.full
            .visit(index, &mut |step| visit(step, LogKind::Full))?;
        self.compact
            .visit(index, &mut |step| visit(step, LogKind::Compact))
    }

    pub(super) fn diagnostics(&self) -> impl Iterator<Item = Diagnostic> + '_ {
        self.full.diagnostics().chain(self.compact.diagnostics())
    }

    pub(super) const fn recheck(&self) -> bool {
        self.full.recheck
            || self.compact.recheck
            || self.full.unavailable
            || self.compact.unavailable
    }

    pub(super) fn legacy(
        &mut self,
        expected: Option<u64>,
        visit: &mut dyn FnMut(Step) -> Result<()>,
    ) -> Result<bool> {
        let indices: BTreeSet<_> = self
            .full
            .offsets
            .keys()
            .chain(self.compact.offsets.keys())
            .copied()
            .collect();
        let mut complete = expected.is_some_and(|count| count == indices.len() as u64)
            && self
                .full
                .offsets
                .values()
                .chain(self.compact.offsets.values())
                .all(|versions| versions.len() == 1);
        for index in indices {
            if expected.is_some_and(|count| index >= count) {
                complete = false;
                continue;
            }
            let full = self.full.latest(index)?;
            let compact = self.compact.latest(index)?;
            let selected = match (full, compact) {
                (Some(full), Some(compact)) => {
                    let agrees = full.same_version(&compact);
                    complete &= agrees;
                    if full.truncated() && !compact.truncated() && agrees {
                        compact
                    } else {
                        full
                    }
                }
                (Some(full), None) => full,
                (None, Some(compact)) => compact,
                (None, None) => {
                    complete = false;
                    continue;
                }
            };
            complete &= !selected.truncated();
            visit(selected)?;
        }
        Ok(complete)
    }
}
