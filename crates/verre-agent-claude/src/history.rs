use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use memchr::memmem;
use serde::Deserialize;
use serde_json::Value;
use verre_agent_api::{AgentError, ItemDraft, Result, SessionEvent, SessionRecord, Transcript};
use verre_proto::{rpc::ErrorCode, ContentBlock, ThreadSource, ThreadUsage, TokenUsage};

use crate::{
    bad_request,
    context::{Context, Windows},
    events::{injected_user, queued_message, synthetic_user, timestamp, user_content, Timeline},
    io_error,
    session::accumulate_usage,
    string,
};

pub(crate) fn validate_id(id: &str) -> Result<()> {
    let valid = id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    if valid {
        Ok(())
    } else {
        Err(bad_request("Invalid Claude session ID"))
    }
}

pub(crate) fn list(root: &Path) -> Result<Vec<SessionRecord>> {
    let mut records = HashMap::<String, SessionRecord>::new();
    for path in session_files(root, None).map_err(io_error)? {
        let id = path.file_stem().unwrap().to_string_lossy();
        if validate_id(&id).is_err() {
            continue;
        }
        let Some(record) = read_session_record(&path, &id)? else {
            continue;
        };
        if records
            .get(&*id)
            .is_none_or(|existing| existing.updated_at < record.updated_at)
        {
            records.insert(id.into_owned(), record);
        }
    }
    let mut records: Vec<_> = records.into_values().collect();
    records.sort_unstable_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.native_id.cmp(&right.native_id))
    });
    Ok(records)
}

pub(crate) fn original_cwd(root: &Path, id: &str) -> Result<Option<PathBuf>> {
    let Some(path) = locate(root, id)? else {
        return Ok(None);
    };
    let Some(file) = open_optional(&path).map_err(io_error)? else {
        return Ok(None);
    };
    let mut cwd = None;
    scan(file, |line| {
        if has_type(line, |kind| {
            kind == b"relocated" || cwd.is_none() && matches!(kind, b"user" | b"assistant")
        }) {
            if let Ok(row) = serde_json::from_slice::<Value>(line) {
                if let Some(path) = string(&row, "relocatedCwd") {
                    cwd = Some(path.into());
                } else if cwd.is_none() && row["isSidechain"] != true {
                    cwd = string(&row, "cwd").map(PathBuf::from);
                }
            }
        }
    })
    .map_err(io_error)?;
    Ok(cwd)
}

pub(crate) fn has_native_name(root: &Path, id: &str) -> Result<bool> {
    let Some(path) = locate(root, id)? else {
        return Ok(false);
    };
    let Some(file) = open_optional(&path).map_err(io_error)? else {
        return Ok(false);
    };
    let mut named = false;
    scan(file, |line| {
        if named {
            return;
        }
        if has_type(line, |kind| matches!(kind, b"custom-title" | b"ai-title")) {
            if let Ok(row) = serde_json::from_slice::<Value>(line) {
                if row["isSidechain"] == true {
                    return;
                }
                match string(&row, "type") {
                    Some("custom-title") if nonempty(&row, "customTitle").is_some() => {
                        named = true;
                    }
                    Some("ai-title") if nonempty(&row, "aiTitle").is_some() => {
                        named = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .map_err(io_error)?;
    Ok(named)
}

pub(crate) fn read(root: &Path, id: &str, windows: Windows) -> Result<Transcript> {
    let path = locate(root, id)?.ok_or_else(not_found)?;
    let file = open_optional(&path)
        .map_err(io_error)?
        .ok_or_else(not_found)?;
    let mut transcript = HistoryTranscript {
        timeline: Timeline::for_history(),
        rewound: rewound_rows(&path).map_err(io_error)?,
        ..HistoryTranscript::default()
    };
    transcript.usage.context.windows = windows;
    transcript.read(file, None).map_err(io_error)?;
    let sidechains = path.with_extension("").join("subagents");
    let mut agents = Vec::new();
    for sidechain in paths(&sidechains).map_err(io_error)? {
        let Some(name) = sidechain
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| name.starts_with("agent-") && is_jsonl(&sidechain))
        else {
            continue;
        };
        let meta = read_sidechain_meta(&sidechain.with_extension("meta.json")).map_err(io_error)?;
        let parent = string(&meta, "toolUseId")
            .map(str::to_owned)
            .or_else(|| {
                transcript
                    .agent_calls
                    .get(name.trim_start_matches("agent-"))
                    .cloned()
            })
            .unwrap_or_else(|| format!("subagent:{name}"));
        let depth = meta["spawnDepth"].as_u64().unwrap_or(1);
        agents.push((depth, sidechain, parent));
    }
    agents.sort_unstable();
    for (_, sidechain, parent) in agents {
        if transcript.rewound_calls.contains(&parent) {
            continue;
        }
        if let Some(file) = open_optional(&sidechain).map_err(io_error)? {
            transcript.read(file, Some(&parent)).map_err(io_error)?;
        }
    }
    let usage = transcript.usage.finish();
    Ok(Transcript {
        items: transcript.items,
        usage,
        ..Transcript::default()
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RowLink {
    #[serde(rename = "type")]
    kind: String,
    uuid: Option<String>,
    parent_uuid: Option<String>,
    logical_parent_uuid: Option<String>,
    cut_uuid: Option<String>,
    #[serde(default)]
    rewound: bool,
}

/// Rows that a rewind removed from the conversation. Claude keeps them in the file and appends a
/// marker that names the first removed row.
fn rewound_rows(path: &Path) -> io::Result<HashSet<String>> {
    static CUT: std::sync::LazyLock<memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memmem::Finder::new(b"\"cutUuid\""));
    let mut rewound = HashSet::new();
    let mut marked = false;
    if let Some(file) = open_optional(path)? {
        scan(file, |line| marked = marked || CUT.find(line).is_some())?;
    }
    let Some(file) = open_optional(path)?.filter(|_| marked) else {
        return Ok(rewound);
    };
    let mut order = Vec::new();
    let mut parents = HashMap::new();
    scan(file, |line| {
        let Ok(row) = serde_json::from_slice::<RowLink>(line) else {
            return;
        };
        if let Some(cut) = row
            .cut_uuid
            .filter(|_| row.rewound && row.kind == "last-prompt")
        {
            let mut removed = HashSet::from([cut]);
            for id in &order {
                let parent: &Option<String> = &parents[id];
                if parent.as_ref().is_some_and(|id| removed.contains(id)) {
                    removed.insert(String::clone(id));
                }
            }
            rewound.extend(removed);
            return;
        }
        let Some(id) = row.uuid else {
            return;
        };
        let parent = row.parent_uuid.or(row.logical_parent_uuid);
        if matches!(row.kind.as_str(), "user" | "assistant") {
            // A message that builds on a removed row means the conversation went on from there.
            let mut ancestor = parent.clone();
            while let Some(id) = ancestor.filter(|id| rewound.remove(id)) {
                ancestor = parents.get(&id).cloned().flatten();
            }
        }
        if parents.insert(id.clone(), parent).is_none() {
            order.push(id);
        }
    })?;
    Ok(rewound)
}

/// Candidates for the latest user row a rewind request has seen, best first.
pub(crate) fn latest_user_rows(root: &Path, id: &str) -> Result<Vec<String>> {
    let path = locate(root, id)?.ok_or_else(not_found)?;
    let rewound = rewound_rows(&path).map_err(io_error)?;
    let file = open_optional(&path)
        .map_err(io_error)?
        .ok_or_else(not_found)?;
    let mut message = None;
    let mut any = None;
    scan(file, |line| {
        let queued = is_queued_prompt(line);
        if !queued && !has_type(line, |kind| kind == b"user") {
            return;
        }
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if queued {
            let kept = row["isSidechain"] != true
                && !string(&row, "uuid").is_some_and(|id| rewound.contains(id));
            if let Some((id, _)) = queued_message(&row).filter(|_| kept) {
                message = Some(id.to_owned());
                any = Some(id.to_owned());
            }
            return;
        }
        let Some(id) = string(&row, "uuid").filter(|id| {
            row["type"] == "user" && row["isSidechain"] != true && !rewound.contains(*id)
        }) else {
            return;
        };
        any = Some(id.to_owned());
        let content = &row["message"]["content"];
        let result = content
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"));
        if !result && !synthetic_user(&row) {
            let blocks = user_content(content);
            if !blocks.is_empty() && injected_user(content, &blocks).is_none() {
                message = Some(id.to_owned());
            }
        }
    })
    .map_err(io_error)?;
    let mut candidates: Vec<_> = message.into_iter().chain(any).collect();
    candidates.dedup();
    Ok(candidates)
}

pub(crate) fn was_rewound(root: &Path, id: &str, target: &str) -> Result<bool> {
    let Some(path) = locate(root, id)? else {
        return Ok(false);
    };
    let rewound = rewound_rows(&path).map_err(io_error)?;
    let mut removed = rewound.contains(target);
    let Some(file) = open_optional(&path)
        .map_err(io_error)?
        .filter(|_| !removed && !rewound.is_empty())
    else {
        return Ok(removed);
    };
    // A message that joined a running turn is stored in a row with another ID.
    scan(file, |line| {
        if !removed && is_queued_prompt(line) {
            let row = serde_json::from_slice::<Value>(line).unwrap_or_default();
            removed = queued_message(&row).is_some_and(|(id, _)| id == target)
                && string(&row, "uuid").is_some_and(|id| rewound.contains(id));
        }
    })
    .map_err(io_error)?;
    Ok(removed)
}

fn read_sidechain_meta(path: &Path) -> io::Result<Value> {
    let Some(file) = open_optional(path)? else {
        return Ok(Value::Null);
    };
    Ok(serde_json::from_reader(BufReader::new(file)).unwrap_or(Value::Null))
}

#[derive(Default)]
struct HistoryTranscript {
    timeline: Timeline,
    positions: HashMap<String, usize>,
    items: Vec<ItemDraft>,
    agent_calls: HashMap<String, String>,
    sidechain_parents: HashMap<String, String>,
    seen: HashSet<String>,
    rewound: HashSet<String>,
    rewound_calls: HashSet<String>,
    usage: HistoryUsage,
}

impl HistoryTranscript {
    fn read(&mut self, file: File, parent: Option<&str>) -> io::Result<()> {
        let mut events = Vec::new();
        let turn_at_open = self.timeline.turn.clone();
        self.timeline.turn = parent
            .and_then(|parent| self.timeline.tool_turn(parent))
            .or_else(|| {
                if parent.is_none() {
                    turn_at_open.clone()
                } else {
                    None
                }
            });
        scan(file, |line| {
            if !is_queued_prompt(line)
                && !has_type(line, |kind| {
                    matches!(kind, b"assistant" | b"user" | b"system" | b"result")
                })
            {
                if !has_type(line, |kind| {
                    matches!(
                        kind,
                        b"file-history-snapshot"
                            | b"queue-operation"
                            | b"progress"
                            | b"summary"
                            | b"custom-title"
                            | b"ai-title"
                            | b"last-prompt"
                            | b"tools-used"
                            | b"derived-from"
                            | b"relocated"
                            | b"session-instructions"
                            | b"agent-name"
                            | b"agent-color"
                    )
                }) {
                    if let Ok(row) = serde_json::from_slice::<Value>(line) {
                        verre_agent_api::drift::report(
                            "claude",
                            "history row",
                            string(&row, "type"),
                        );
                    }
                }
                return;
            }
            let Ok(row) = serde_json::from_slice::<Value>(line) else {
                return;
            };
            let id = string(&row, "uuid");
            if id.is_some_and(|id| !self.seen.insert(id.into())) {
                return;
            }
            self.index_agent_calls(&row);
            let row_parent = string(&row, "parent_tool_use_id")
                .or_else(|| string(&row, "parentToolUseId"))
                .or_else(|| string(&row, "parentToolUseID"))
                .or(parent)
                .map(str::to_owned)
                .or_else(|| {
                    if row["isSidechain"] != true {
                        return None;
                    }
                    string(&row, "agentId")
                        .and_then(|agent| self.agent_calls.get(agent).cloned())
                        .or_else(|| {
                            string(&row, "parentUuid")
                                .and_then(|uuid| self.sidechain_parents.get(uuid).cloned())
                        })
                        .or_else(|| {
                            string(&row, "agentId")
                                .or(id)
                                .map(|id| format!("subagent:{id}"))
                        })
                });
            if let (Some(id), Some(parent)) = (id, &row_parent) {
                self.sidechain_parents.insert(id.into(), parent.clone());
            }
            let main = row_parent.is_none() && row["isSidechain"] != true;
            if id.is_some_and(|id| self.rewound.contains(id))
                || row_parent
                    .as_ref()
                    .is_some_and(|parent| self.rewound_calls.contains(parent))
            {
                self.skip_rewound(&row);
                return;
            }
            match string(&row, "type") {
                Some("assistant" | "user") => {
                    if row["type"] == "assistant" {
                        self.usage.assistant(&row, main);
                    }
                    self.timeline
                        .message(&row, row_parent.as_deref(), &mut events)
                }
                Some("system") => {
                    if main
                        && matches!(
                            string(&row, "subtype"),
                            Some("compact_boundary" | "microcompact_boundary")
                        )
                    {
                        self.usage.context.compacted(&row);
                    }
                    self.timeline
                        .notice(&row, row_parent.as_deref(), &mut events);
                }
                Some("result") if main => self.usage.context.result(&row),
                Some("attachment") => {
                    self.timeline
                        .queued_prompt(&row, row_parent.as_deref(), &mut events);
                }
                _ => {}
            }
            self.apply(&mut events);
        })?;
        if parent.is_none() {
            self.timeline.finish_history_turn(&mut events);
            self.apply(&mut events);
        } else {
            self.timeline.turn = turn_at_open;
        }
        Ok(())
    }

    /// Removed turns still spent their tokens, and their calls own sub-agent records elsewhere.
    fn skip_rewound(&mut self, row: &Value) {
        if row["type"] != "assistant" {
            return;
        }
        self.usage.assistant(row, false);
        for block in row["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_use" {
                self.rewound_calls
                    .extend(string(block, "id").map(str::to_owned));
            }
        }
    }

    fn apply(&mut self, events: &mut Vec<SessionEvent>) {
        for event in events.drain(..) {
            if let SessionEvent::Item(item) = event {
                if let Some(position) = self.positions.get(&item.id) {
                    self.items[*position] = item;
                } else {
                    self.positions.insert(item.id.clone(), self.items.len());
                    self.items.push(item);
                }
            }
        }
    }

    fn index_agent_calls(&mut self, row: &Value) {
        let native = row
            .get("toolUseResult")
            .or_else(|| row.get("tool_use_result"));
        let Some(agent) = native.and_then(|native| string(native, "agentId")) else {
            return;
        };
        for result in row["message"]["content"].as_array().into_iter().flatten() {
            if result["type"] == "tool_result" {
                if let Some(call) = string(result, "tool_use_id") {
                    self.agent_calls.insert(agent.into(), call.into());
                }
            }
        }
    }
}

#[derive(Default)]
struct HistoryUsage {
    by_message: HashMap<String, TokenUsage>,
    without_id: TokenUsage,
    context: Context,
}

impl HistoryUsage {
    fn assistant(&mut self, row: &Value, main: bool) {
        let Some(usage) = self.context.assistant(row, main) else {
            return;
        };
        if let Some(id) = string(&row["message"], "id") {
            self.by_message.insert(id.into(), usage);
        } else {
            self.without_id = accumulate_usage(&self.without_id, &usage);
        }
    }

    fn finish(self) -> ThreadUsage {
        let mut total = self
            .by_message
            .values()
            .fold(self.without_id, |total, usage| {
                accumulate_usage(&total, usage)
            });
        let total = (total != TokenUsage::default()).then(|| {
            total.context_window = self
                .context
                .last
                .as_ref()
                .and_then(|last| last.context_window);
            total
        });
        ThreadUsage {
            last_turn: self.context.last,
            total,
            ..ThreadUsage::default()
        }
    }
}

/// Read the same catalog metadata for a single changed file as for a full listing.
pub fn read_session_record(path: &Path, id: &str) -> Result<Option<SessionRecord>> {
    let Some(file) = open_optional(path).map_err(io_error)? else {
        return Ok(None);
    };
    let (mut record, has_cut) = session_record(file, id, &HashSet::new()).map_err(io_error)?;
    if has_cut {
        let rewound = rewound_rows(path).map_err(io_error)?;
        if !rewound.is_empty() {
            let Some(file) = open_optional(path).map_err(io_error)? else {
                return Ok(None);
            };
            (record, _) = session_record(file, id, &rewound).map_err(io_error)?;
        }
    }
    Ok(
        (record.cwd.is_some() || record.preview.is_some() || record.created_at.is_some())
            .then_some(record),
    )
}

fn session_record(
    file: File,
    id: &str,
    rewound: &HashSet<String>,
) -> io::Result<(SessionRecord, bool)> {
    let updated_at = file
        .metadata()?
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default();
    let mut record = SessionRecord {
        native_id: id.into(),
        title: String::new(),
        preview: None,
        cwd: None,
        created_at: None,
        updated_at,
        source: ThreadSource::Unknown,
        origin: None,
        model: None,
        resumable: true,
        parent_native_id: None,
        internal: false,
    };
    let mut title = None;
    let mut generated = None;
    let mut summary = None;
    let mut last_prompt = None;
    let mut last_activity = None;
    let mut has_cut = false;
    scan(file, |line| {
        if let Some(latest) = latest_timestamp(line) {
            last_activity = last_activity.max(Some(latest));
        }
        if !has_type(line, |kind| match kind {
            b"custom-title" | b"ai-title" | b"summary" | b"relocated" => true,
            b"last-prompt" => true,
            b"user" | b"assistant" => {
                (kind == b"user" && record.preview.is_none())
                    || (kind == b"assistant" && record.model.is_none())
                    || (record.parent_native_id.is_none()
                        && memmem::find(line, b"\"parentSessionId\"").is_some())
            }
            _ => false,
        }) {
            return;
        }
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if row["isSidechain"] == true {
            return;
        }
        match string(&row, "type") {
            Some("custom-title") => title = nonempty(&row, "customTitle").or(title.take()),
            Some("ai-title") if rewound.is_empty() => {
                generated = nonempty(&row, "aiTitle").or(generated.take())
            }
            Some("summary") if rewound.is_empty() => {
                summary = nonempty(&row, "summary").or(summary.take())
            }
            Some("last-prompt") => {
                has_cut |= row["rewound"] == true && row["cutUuid"].is_string();
                if rewound.is_empty() {
                    last_prompt = nonempty(&row, "lastPrompt").or(last_prompt.take());
                }
            }
            Some("relocated") => {
                if let Some(cwd) = string(&row, "relocatedCwd") {
                    record.cwd = Some(cwd.into());
                }
            }
            Some("user" | "assistant") => {
                record.cwd = record
                    .cwd
                    .take()
                    .or_else(|| string(&row, "cwd").map(PathBuf::from));
                record.created_at = record.created_at.or_else(|| timestamp(&row));
                if record.parent_native_id.is_none() {
                    record.parent_native_id = nonempty(&row, "parentSessionId");
                }
                if record.origin.is_none() {
                    record.origin = nonempty(&row, "entrypoint");
                }
                if string(&row, "uuid").is_some_and(|id| rewound.contains(id)) {
                    return;
                }
                if row["type"] == "assistant" && record.model.is_none() {
                    record.model = string(&row["message"], "model")
                        .filter(|model| !model.starts_with('<'))
                        .map(str::to_owned);
                }
                if record.preview.is_none() && row["type"] == "user" && !synthetic_user(&row) {
                    record.preview = first_prompt(&row["message"]["content"]);
                }
            }
            _ => {}
        }
    })?;
    if let Some(last_activity) = last_activity {
        record.updated_at = last_activity;
    }
    record.source = source(record.origin.as_deref());
    if record.preview.is_none() {
        record.preview.clone_from(&last_prompt);
    }
    record.title = title
        .or(generated)
        .or(summary)
        .or(last_prompt)
        .or_else(|| {
            record.preview.as_ref().map(|preview| {
                preview
                    .lines()
                    .next()
                    .unwrap_or(preview)
                    .chars()
                    .take(100)
                    .collect()
            })
        })
        .unwrap_or_else(|| "Claude session".into());
    record.resumable = record.cwd.is_some();
    Ok((record.classify("claude"), has_cut))
}

/// Metadata rows that Claude rewrites later (titles, tool lists, lineage) carry no
/// timestamp, so file mtime overstates activity. Use the newest recorded event instead.
fn latest_timestamp(line: &[u8]) -> Option<i64> {
    static KEY: std::sync::LazyLock<memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memmem::Finder::new(b"\"timestamp\":\""));
    KEY.find_iter(line)
        .filter_map(|start| {
            let value = &line[start + KEY.needle().len()..];
            let end = memchr::memchr(b'"', &value[..value.len().min(40)])?;
            crate::events::iso_millis(std::str::from_utf8(&value[..end]).ok()?)
        })
        .max()
}

fn first_prompt(content: &Value) -> Option<String> {
    let blocks = user_content(content);
    if injected_user(content, &blocks).is_some() {
        return None;
    }
    blocks.into_iter().find_map(|block| match block {
        ContentBlock::Text { text } if !text.trim().is_empty() => {
            Some(text.trim().chars().take(300).collect())
        }
        _ => None,
    })
}

fn nonempty(row: &Value, key: &str) -> Option<String> {
    string(row, key)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

fn source(label: Option<&str>) -> ThreadSource {
    match label {
        Some("verre") => ThreadSource::Verre,
        Some("cli") => ThreadSource::Cli,
        Some("sdk-cli" | "sdk-ts" | "sdk-py" | "print") => ThreadSource::Exec,
        Some("claude-desktop" | "claude-desktop-3p" | "local-agent" | "cowork") => {
            ThreadSource::Desktop
        }
        Some("claude-vscode" | "claude-jetbrains" | "vscode" | "jetbrains") => ThreadSource::Ide,
        Some("remote" | "remote_baku" | "remote_cowork" | "github-action") => ThreadSource::Cloud,
        _ => ThreadSource::Unknown,
    }
}

fn locate(root: &Path, id: &str) -> Result<Option<PathBuf>> {
    validate_id(id)?;
    let name = format!("{id}.jsonl");
    let files = session_files(root, Some(&name)).map_err(io_error)?;
    Ok(files
        .into_iter()
        .max_by_key(|path| path.metadata().and_then(|meta| meta.modified()).ok()))
}

fn session_files(root: &Path, name: Option<&str>) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for project in paths(root)? {
        if !project.is_dir() {
            continue;
        }
        if let Some(name) = name {
            let path = project.join(name);
            if path.is_file() {
                files.push(path);
            }
        } else {
            files.extend(
                paths(&project)?
                    .into_iter()
                    .filter(|path| is_jsonl(path) && path.is_file()),
            );
        }
    }
    Ok(files)
}

fn paths(dir: &Path) -> io::Result<Vec<PathBuf>> {
    if dir.as_os_str().is_empty() {
        return Ok(Vec::new());
    }
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn open_optional(path: &Path) -> io::Result<Option<File>> {
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn not_found() -> AgentError {
    AgentError::new(ErrorCode::NotFound, "Claude session history not found")
}

fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "jsonl")
}

fn scan(file: File, mut row: impl FnMut(&[u8])) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        row(&line);
    }
}

fn is_queued_prompt(line: &[u8]) -> bool {
    static QUEUED: std::sync::LazyLock<memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memmem::Finder::new(b"\"queued_command\""));
    QUEUED.find(line).is_some() && has_type(line, |kind| kind == b"attachment")
}

fn has_type(mut line: &[u8], matches: impl Fn(&[u8]) -> bool) -> bool {
    let kind = |tail: &[u8]| {
        let Some(value) = trim_start(tail).strip_prefix(b":") else {
            return false;
        };
        let Some(quoted) = trim_start(value).strip_prefix(b"\"") else {
            return false;
        };
        let Some(end) = memchr::memchr(b'"', &quoted[..quoted.len().min(48)]) else {
            return false;
        };
        matches(&quoted[..end])
    };
    if let Some(first) = line.strip_prefix(b"{\"type\"") {
        return kind(first);
    }
    static TYPE: std::sync::LazyLock<memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memmem::Finder::new(b"\"type\""));
    while let Some(index) = TYPE.find(line) {
        line = &line[index + 6..];
        if kind(line) {
            return true;
        }
    }
    false
}

fn trim_start(bytes: &[u8]) -> &[u8] {
    &bytes[bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len())..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use verre_proto::{
        ItemKind, NoticeLevel, StopReason, ToolCall, ToolContent, ToolStatus, TurnRun,
    };

    fn read_fixture(rows: &str) -> Transcript {
        let root = tempfile::tempdir().unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join(format!("{id}.jsonl")), rows).unwrap();
        read(root.path(), id, Windows::default()).unwrap()
    }

    #[test]
    fn injected_records_keep_their_turn_and_history_ends_at_main_assistant_rows() {
        let transcript = read_fixture(
            r#"{"type":"user","uuid":"first","message":{"content":"Start the task"}}
{"type":"assistant","uuid":"opened","message":{"content":[{"type":"tool_use","id":"call","name":"Agent"}]}}
{"type":"user","uuid":"tool-result","toolUseResult":{"status":"async_launched"},"message":{"content":[{"type":"tool_result","tool_use_id":"call","content":"Started"}]}}
{"type":"assistant","uuid":"811be3aa-d4ae-4457-b2f1-304fb4114dbd","timestamp":"2026-11-23T00:00:00.100Z","message":{"content":[{"type":"thinking","thinking":"","signature":"signed"},{"type":"text","text":"Started."}]}}
{"type":"assistant","uuid":"child","parent_tool_use_id":"call","message":{"content":[{"type":"thinking","thinking":"  ","signature":"signed"}]}}
{"type":"user","message":{"content":" \n<task-notification><task-id>task</task-id><tool-use-id>call</tool-use-id><status>killed</status><summary>Stopped</summary><output-file> </output-file></task-notification> "}}
{"type":"user","uuid":"stdout","message":{"content":[{"type":"text","text":"<local-command-stdout>Command output</local-command-stdout>"}]}}
{"type":"user","uuid":"silent","message":{"content":"<system-reminder>Remember</system-reminder>"}}
{"type":"user","uuid":"command","message":{"content":"<local-command-caveat>Caveat</local-command-caveat>\n<command-name>/help</command-name><command-message>help</command-message><command-args></command-args>"}}
{"type":"user","uuid":"second","message":{"content":"Keep <system-reminder>this</system-reminder> in my message."}}
{"type":"assistant","uuid":"eabab8d4-205a-4a12-aca1-3dc3bd982055","timestamp":"2026-11-23T00:00:00.200Z","message":{"content":[{"type":"thinking","thinking":"Some thoughts"}]}}
"#,
        );
        let items = transcript.items;
        let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "first",
                "call",
                "811be3aa-d4ae-4457-b2f1-304fb4114dbd:1",
                "task:task:killed",
                "stdout",
                "turn:811be3aa-d4ae-4457-b2f1-304fb4114dbd",
                "second",
                "eabab8d4-205a-4a12-aca1-3dc3bd982055:0",
                "turn:eabab8d4-205a-4a12-aca1-3dc3bd982055",
            ]
        );
        assert!(matches!(&items[1].kind, ItemKind::ToolCall(call)
            if call.status == ToolStatus::Cancelled
                && call.output == Some(json!({"status":"async_launched"}))));
        assert_eq!(items[3].turn_id.as_deref(), Some("first"));
        assert_eq!(
            items[3].kind,
            ItemKind::Notice {
                level: NoticeLevel::Info,
                text: "Background task stopped: Stopped".into(),
                detail: Some(json!({
                    "task-id":"task", "tool-use-id":"call", "status":"killed", "summary":"Stopped"
                })),
            }
        );
        assert_eq!(items[4].turn_id.as_deref(), Some("first"));
        assert_eq!(
            items[4].kind,
            ItemKind::Notice {
                level: NoticeLevel::Info,
                text: "Command output".into(),
                detail: None,
            }
        );
        assert_eq!(
            items[6].kind,
            ItemKind::UserMessage {
                content: vec![ContentBlock::Text {
                    text: "Keep <system-reminder>this</system-reminder> in my message.".into(),
                }],
            }
        );
        assert!(
            matches!(&items[7].kind, ItemKind::Reasoning { text, streaming: false }
            if text == "Some thoughts")
        );
        for (index, id, ts) in [
            (5, "811be3aa-d4ae-4457-b2f1-304fb4114dbd", 1_795_392_000_100),
            (8, "eabab8d4-205a-4a12-aca1-3dc3bd982055", 1_795_392_000_200),
        ] {
            assert_eq!(items[index].turn_id.as_deref(), Some(id));
            assert_eq!(items[index].ts, Some(ts));
            assert_eq!(
                items[index].kind,
                ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                    duration_ms: None,
                    run: TurnRun::default(),
                }
            );
        }
    }

    #[test]
    fn a_turn_tells_what_it_ran_with() {
        let transcript = read_fixture(
            r#"{"type":"user","uuid":"one","timestamp":"2026-11-23T00:00:00.000Z","message":{"content":"First"}}
{"type":"assistant","uuid":"one-a","timestamp":"2026-11-23T00:00:03.000Z","effort":"high","thinkingDurationMs":1200,"message":{"id":"m1","model":"claude-opus-5-6","content":[{"type":"thinking","thinking":"Hm"}]}}
{"type":"assistant","uuid":"side","isSidechain":true,"effort":"low","thinkingDurationMs":9000,"message":{"id":"m2","model":"claude-haiku-5-5","content":[{"type":"text","text":"Aside"}]}}
{"type":"assistant","uuid":"one-b","timestamp":"2026-11-23T00:00:05.000Z","effort":"high","thinkingDurationMs":300,"message":{"id":"m3","model":"claude-opus-5-6","content":[{"type":"text","text":"Done"}]}}
{"type":"user","uuid":"two","timestamp":"2026-11-23T00:01:00.000Z","message":{"content":"Second"}}
{"type":"assistant","uuid":"two-a","timestamp":"2026-11-23T00:01:02.000Z","message":{"id":"m4","model":"claude-sonnet-5-6","content":[{"type":"text","text":"Started"}]}}
{"type":"user","timestamp":"2026-11-23T01:00:00.000Z","message":{"content":"<task-notification><task-id>t</task-id><status>completed</status><summary>Done</summary></task-notification>"}}
{"type":"assistant","uuid":"two-b","timestamp":"2026-11-23T01:00:04.000Z","message":{"id":"m5","model":"<synthetic>","content":[{"type":"text","text":"Finished"}]}}
"#,
        );
        let ends: Vec<_> = transcript
            .items
            .into_iter()
            .filter_map(|item| match item.kind {
                ItemKind::TurnEnd {
                    duration_ms, run, ..
                } => Some((duration_ms, run)),
                _ => None,
            })
            .collect();
        let run = |model: &str, effort: Option<&str>, thinking_ms| TurnRun {
            model: Some(model.into()),
            effort: effort.map(Into::into),
            thinking_ms,
        };
        assert_eq!(
            ends,
            [
                (Some(5000), run("claude-opus-5-6", Some("high"), Some(1500))),
                // The hour before a background task woke Claude again is not working time.
                (None, run("claude-sonnet-5-6", None, None)),
            ]
        );
    }

    fn user(id: &str, parent: Option<&str>, text: &str) -> Value {
        json!({"type":"user","uuid":id,"parentUuid":parent,"message":{"content":text}})
    }

    fn answer(id: &str, parent: &str, text: &str) -> Value {
        json!({"type":"assistant","uuid":id,"parentUuid":parent,
            "message":{"id":format!("api-{id}"),"model":"claude-opus-5-5",
                "content":[{"type":"text","text":text}],
                "usage":{"input_tokens":10,"output_tokens":1}}})
    }

    fn cut(id: &str) -> Value {
        json!({"type":"last-prompt","leafUuid":null,"explicit":true,"rewound":true,"cutUuid":id})
    }

    fn read_rows(rows: &[Value]) -> Transcript {
        let rows: Vec<_> = rows.iter().map(Value::to_string).collect();
        read_fixture(&rows.join("\n"))
    }

    fn texts(transcript: &Transcript) -> Vec<&str> {
        transcript
            .items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::UserMessage { content } => match &content[0] {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                },
                ItemKind::AgentMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn resume_title_uses_the_latest_value_at_the_highest_priority() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let path = project.join("01a07c95-7d45-7983-a759-ad414c92947e.jsonl");
        let mut rows = String::new();
        for (row, expected) in [
            (user("one", None, "Opening"), "Opening"),
            (
                json!({"type":"last-prompt","lastPrompt":"Earlier"}),
                "Earlier",
            ),
            (
                json!({"type":"last-prompt","lastPrompt":"Latest"}),
                "Latest",
            ),
            (json!({"type":"summary","summary":"Summary"}), "Summary"),
            (
                json!({"type":"ai-title","aiTitle":"Generated"}),
                "Generated",
            ),
            (json!({"type":"summary","summary":"Later"}), "Generated"),
            (json!({"type":"ai-title","aiTitle":"Revised"}), "Revised"),
            (json!({"type":"custom-title","customTitle":"Mine"}), "Mine"),
            (json!({"type":"ai-title","aiTitle":"Late"}), "Mine"),
            (json!({"type":"custom-title","customTitle":" "}), "Mine"),
            (
                json!({"type":"custom-title","customTitle":"Child","isSidechain":true}),
                "Mine",
            ),
        ] {
            rows.push_str(&format!("{row}\n"));
            fs::write(&path, &rows).unwrap();
            let catalog = list(root.path()).unwrap();
            assert_eq!(catalog[0].title, expected);
            assert_eq!(catalog[0].preview.as_deref(), Some("Opening"));
        }
    }

    #[test]
    fn title_metadata_preserves_late_parent_links_and_message_time() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("session.jsonl");
        let rows = [
            user("one", None, "Opening"),
            answer("reply", "one", "Response"),
            json!({"type":"user","parentSessionId":"parent","timestamp":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"ai-title","aiTitle":"Generated"}),
        ];
        fs::write(&path, rows.map(|row| row.to_string()).join("\n")).unwrap();
        let record = read_session_record(&path, "session").unwrap().unwrap();
        assert_eq!(record.parent_native_id.as_deref(), Some("parent"));
        assert_eq!(record.updated_at, 1_767_225_600_000);
        assert_eq!(record.title, "Generated");
    }

    #[test]
    fn rewound_first_prompt_is_removed_from_session_preview() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let path = project.join("01a07c95-7d45-7983-a759-ad414c92947e.jsonl");
        let mut first = user("one", None, "Removed prompt");
        first["cwd"] = json!(project);
        let rows = [
            first,
            json!({"type":"ai-title","aiTitle":"Removed prompt"}),
            cut("one"),
        ];
        let rows: Vec<_> = rows.iter().map(Value::to_string).collect();
        fs::write(path, rows.join("\n")).unwrap();
        let catalog = list(root.path()).unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].preview, None);
        assert_eq!(catalog[0].title, "Claude session");
        assert!(catalog[0].resumable);
    }

    #[test]
    fn rewound_turns_leave_the_transcript_and_keep_their_tokens() {
        let conversation = [
            user("one", None, "First"),
            answer("one-a", "one", "First answer"),
            json!({"type":"attachment","uuid":"between","parentUuid":"one-a"}),
            user("two", Some("between"), "Second"),
            answer("two-a", "two", "Second answer"),
            json!({"type":"system","subtype":"informational","uuid":"two-note","parentUuid":"two-a","content":"Second notice"}),
            user("three", Some("two-note"), "Third"),
            answer("three-a", "three", "Third answer"),
        ];
        let mut rows = conversation.to_vec();
        rows.extend([cut("three"), cut("two")]);
        let transcript = read_rows(&rows);
        assert_eq!(texts(&transcript), ["First", "First answer"]);
        assert!(!transcript
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Notice { .. })));
        assert_eq!(transcript.usage.total.as_ref().unwrap().input, Some(30));
        assert_eq!(transcript.usage.last_turn.unwrap().input, Some(10));

        rows.extend([
            user("again", Some("between"), "Second, edited"),
            answer("again-a", "again", "Edited answer"),
        ]);
        assert_eq!(
            texts(&read_rows(&rows)),
            ["First", "First answer", "Second, edited", "Edited answer"]
        );

        rows.extend([cut("one"), user("fresh", None, "Restarted")]);
        assert_eq!(texts(&read_rows(&rows)), ["Restarted"]);

        let mut untouched = conversation.to_vec();
        untouched.push(cut("not-in-this-file"));
        assert_eq!(texts(&read_rows(&untouched)).len(), 6);
        let mut quoted = conversation.to_vec();
        quoted.push(user("quote", Some("three-a"), &cut("one").to_string()));
        assert_eq!(texts(&read_rows(&quoted)).len(), 7);
        let mut unmarked = conversation.to_vec();
        unmarked.push(json!({"type":"last-prompt","leafUuid":"one-a","cutUuid":"two"}));
        assert_eq!(texts(&read_rows(&unmarked)).len(), 6);
    }

    #[test]
    fn a_message_built_on_a_removed_row_restores_the_branch_below_it() {
        let transcript = read_rows(&[
            user("one", None, "First"),
            answer("one-a", "one", "First answer"),
            user("two", Some("one-a"), "Second"),
            answer("two-a", "two", "Second answer"),
            user("three", Some("two-a"), "Third"),
            cut("two"),
            json!({"type":"attachment","uuid":"late","parentUuid":"three"}),
            user("elsewhere", Some("two-a"), "From another window"),
        ]);
        assert_eq!(
            texts(&transcript),
            [
                "First",
                "First answer",
                "Second",
                "Second answer",
                "From another window"
            ]
        );
    }

    #[test]
    fn a_message_that_joined_a_running_turn_stays_in_the_transcript() {
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        let queued = |id: &str, prompt: Value, extra: Value| {
            let mut attachment =
                json!({"type":"queued_command","prompt":prompt,"commandMode":"prompt"});
            attachment
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"parentUuid":"output","attachment":attachment,"type":"attachment","uuid":id})
        };
        let rows = [
            user("first", None, "First"),
            json!({"type":"assistant","uuid":"call","parentUuid":"first","message":{"content":[
                {"type":"tool_use","id":"wait","name":"Bash","input":{"command":"sleep 5"}}]}}),
            json!({"type":"user","uuid":"output","parentUuid":"call","message":{"content":[
                {"type":"tool_result","tool_use_id":"wait","content":"Done"}]}}),
            queued(
                "peer",
                json!("From a peer"),
                json!({"origin":{"kind":"peer"}}),
            ),
            queued("meta", json!("Not typed"), json!({"isMeta":true})),
            queued(
                "row",
                json!([{"type":"text","text":"Also this"}]),
                json!({"source_uuid":"sent"}),
            ),
            answer("answer", "row", "Both done"),
        ];
        let transcript = read_rows(&rows);
        assert_eq!(texts(&transcript), ["First", "Also this", "Both done"]);
        let kinds: Vec<_> = transcript
            .items
            .iter()
            .map(|item| (item.id.as_str(), item.turn_id.as_deref()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("first", Some("first")),
                ("wait", Some("first")),
                ("sent", Some("first")),
                ("api-answer:0", Some("first")),
                ("turn:answer", Some("answer")),
            ]
        );

        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let write = |rows: &[Value]| {
            let rows: Vec<_> = rows.iter().map(Value::to_string).collect();
            fs::write(project.join(format!("{id}.jsonl")), rows.join("\n")).unwrap();
        };
        write(&rows);
        assert_eq!(latest_user_rows(root.path(), id).unwrap(), ["sent"]);
        assert!(!was_rewound(root.path(), id, "sent").unwrap());
        let mut rows = rows.to_vec();
        rows.push(cut("row"));
        write(&rows);
        assert!(was_rewound(root.path(), id, "sent").unwrap());
        assert!(!was_rewound(root.path(), id, "first").unwrap());
        assert_eq!(
            latest_user_rows(root.path(), id).unwrap(),
            ["first", "output"]
        );
        assert_eq!(texts(&read_rows(&rows)), ["First"]);
    }

    #[test]
    fn a_cut_before_compaction_removes_the_compacted_part_too() {
        let transcript = read_rows(&[
            user("one", None, "First"),
            answer("one-a", "one", "First answer"),
            user("two", Some("one-a"), "Second"),
            answer("two-a", "two", "Second answer"),
            json!({"type":"system","subtype":"compact_boundary","uuid":"compact","parentUuid":null,"logicalParentUuid":"two-a"}),
            user("three", Some("compact"), "Third"),
            cut("two"),
        ]);
        assert_eq!(texts(&transcript), ["First", "First answer"]);
    }

    #[test]
    fn sub_agents_of_rewound_calls_stay_out() {
        let root = tempfile::tempdir().unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        let project = root.path().join("project");
        let side = project.join(id).join("subagents");
        fs::create_dir_all(&side).unwrap();
        let rows = [
            user("one", None, "First"),
            answer("one-a", "one", "First answer"),
            user("two", Some("one-a"), "Second"),
            json!({"type":"assistant","uuid":"two-a","parentUuid":"two","message":{"content":[{"type":"tool_use","id":"call","name":"Agent","input":{}}]}}),
            json!({"type":"user","uuid":"two-r","parentUuid":"two-a","toolUseResult":{"agentId":"child"},"message":{"content":[{"type":"tool_result","tool_use_id":"call","content":"done"}]}}),
            json!({"type":"assistant","uuid":"inline","isSidechain":true,"agentId":"child","message":{"content":[{"type":"text","text":"Inline child"}]}}),
            cut("two"),
        ];
        let rows: Vec<_> = rows.iter().map(Value::to_string).collect();
        fs::write(project.join(format!("{id}.jsonl")), rows.join("\n")).unwrap();
        fs::write(
            side.join("agent-child.jsonl"),
            json!({"type":"assistant","uuid":"side","isSidechain":true,"message":{"content":[{"type":"text","text":"Side child"}]}}).to_string(),
        )
        .unwrap();
        let transcript = read(root.path(), id, Windows::default()).unwrap();
        assert_eq!(texts(&transcript), ["First", "First answer"]);
        assert!(!transcript
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ToolCall(_))));
        assert!(was_rewound(root.path(), id, "two").unwrap());
        assert!(!was_rewound(root.path(), id, "one").unwrap());
        assert_eq!(latest_user_rows(root.path(), id).unwrap(), ["one"]);
    }

    #[test]
    fn latest_user_rows_prefer_messages_over_tool_results() {
        let root = tempfile::tempdir().unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let rows = [
            user("one", None, "First"),
            user("stopped", Some("one"), "[Request interrupted by user]"),
            json!({"type":"user","uuid":"meta","isMeta":true,"message":{"content":"Injected"}}),
            json!({"type":"user","uuid":"result","message":{"content":[{"type":"tool_result","tool_use_id":"call"}]}}),
            json!({"type":"user","uuid":"side","isSidechain":true,"message":{"content":"Child prompt"}}),
        ];
        let rows: Vec<_> = rows.iter().map(Value::to_string).collect();
        fs::write(project.join(format!("{id}.jsonl")), rows.join("\n")).unwrap();
        assert_eq!(
            latest_user_rows(root.path(), id).unwrap(),
            ["one", "result"]
        );
    }

    #[test]
    fn interruptions_end_the_turn_and_are_not_messages() {
        let transcript = read_rows(&[
            user("one", None, "First"),
            answer("one-a", "one", "Partial"),
            user("one-stop", Some("one-a"), "[Request interrupted by user]"),
            user("two", Some("one-stop"), "Second"),
            user(
                "two-stop",
                Some("two"),
                "[Request interrupted by user for tool use]",
            ),
            user("three", Some("two-stop"), "Third"),
            answer("three-a", "three", "Done"),
        ]);
        assert_eq!(
            texts(&transcript),
            ["First", "Partial", "Second", "Third", "Done"]
        );
        let ends: Vec<_> = transcript
            .items
            .iter()
            .filter_map(|item| match item.kind {
                ItemKind::TurnEnd { stop_reason, .. } => Some((item.id.as_str(), stop_reason)),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            [
                ("turn:one-a", StopReason::Cancelled),
                ("turn:two", StopReason::Cancelled),
                ("turn:three-a", StopReason::EndTurn),
            ]
        );
        for text in [
            "[Request interrupted by user] is what I saw",
            "[Request interrupted by user? Explain this]",
        ] {
            assert_eq!(texts(&read_rows(&[user("one", None, text)])), [text]);
        }
        assert_eq!(first_prompt(&json!("[Request interrupted by user]")), None);
    }

    fn call<'a>(transcript: &'a Transcript, id: &str) -> &'a ToolCall {
        transcript
            .items
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::ToolCall(call) if call.call_id == id => Some(call),
                _ => None,
            })
            .unwrap()
    }

    fn exit_code(call: &ToolCall) -> Option<i32> {
        match &call.content[0] {
            ToolContent::Terminal { exit_code, .. } => *exit_code,
            content => panic!("expected terminal output, got {content:?}"),
        }
    }

    #[test]
    fn shell_calls_report_their_outcome_and_exit_code() {
        let launch = |id: &str, command: &str| {
            json!({"type":"assistant","uuid":format!("{id}-use"),"message":{"content":[
                {"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}})
        };
        let result = |id: &str, text: &str, error: bool, native: Value| {
            json!({"type":"user","uuid":format!("{id}-result"),"toolUseResult":native,
                "message":{"content":[{"type":"tool_result","tool_use_id":id,"content":text,"is_error":error}]}})
        };
        let background = |id: &str, task: &str| {
            result(
                id,
                &format!("Command running in background with ID: {task}. Output is being written to: file"),
                false,
                json!({"backgroundTaskId":task}),
            )
        };
        let notice = |id: &str, task: &str, status: &str, summary: &str| {
            user(
                &format!("{id}-notice"),
                None,
                &format!("<task-notification><task-id>{task}</task-id><tool-use-id>{id}</tool-use-id><status>{status}</status><summary>{summary}</summary></task-notification>"),
            )
        };
        let transcript = read_rows(&[
            user("one", None, "Run them"),
            launch("failed", "codex exec a"),
            result("failed", "Exit code 2\nbad flag", true, Value::Null),
            launch("denied", "codex exec b"),
            result("denied", "Permission denied", true, Value::Null),
            launch("ok", "ls"),
            result("ok", "Exit code 9 is only text", false, Value::Null),
            launch("crash", "codex exec c"),
            background("crash", "t1"),
            launch("done", "codex exec d"),
            background("done", "t2"),
            launch("stopped", "codex exec e"),
            background("stopped", "t3"),
            launch("lost", "codex exec f"),
            background("lost", "t4"),
            launch("running", "codex exec g"),
            background("running", "t5"),
            launch("lost-too", "codex exec h"),
            background("lost-too", "t6"),
            notice(
                "crash",
                "t1",
                "failed",
                "Background command \"c\" failed with exit code 3",
            ),
            notice(
                "done",
                "t2",
                "completed",
                "Background command \"d\" completed (exit code 0)",
            ),
            json!({"type":"assistant","uuid":"stop-use","message":{"content":[
                {"type":"tool_use","id":"stop","name":"TaskStop","input":{"task_id":"t3"}}]}}),
            result(
                "stop",
                "Stopped",
                false,
                json!({"task_id":"t3","task_type":"local_bash"}),
            ),
            json!({"type":"attachment","uuid":"queued","attachment":{"type":"queued_command","prompt":
                "<task-notification><task-id>t4</task-id><task-id>t6</task-id><task-id>__orphan_summary__:shell</task-id><status>stopped</status><summary>2 tasks didn't finish before the previous session ended.</summary></task-notification>"}}),
            json!({"type":"attachment","uuid":"typed","attachment":{"type":"queued_command","prompt":"Read <task-notification> aloud"}}),
            json!({"type":"attachment","uuid":"other","attachment":{"type":"note","prompt":
                "<task-notification><task-id>t5</task-id><status>failed</status></task-notification>"}}),
        ]);
        for (id, status, code) in [
            ("failed", ToolStatus::Failed, Some(2)),
            ("denied", ToolStatus::Failed, None),
            ("ok", ToolStatus::Completed, None),
            ("crash", ToolStatus::Failed, Some(3)),
            ("done", ToolStatus::Completed, Some(0)),
            ("stopped", ToolStatus::Cancelled, None),
            ("lost", ToolStatus::Cancelled, None),
            ("lost-too", ToolStatus::Cancelled, None),
            ("running", ToolStatus::InProgress, None),
        ] {
            let call = call(&transcript, id);
            assert_eq!((call.status, exit_code(call)), (status, code), "{id}");
        }
        assert_eq!(
            call(&transcript, "failed").content,
            [ToolContent::Terminal {
                command: Some("codex exec a".into()),
                cwd: None,
                output: "bad flag".into(),
                exit_code: Some(2),
            }]
        );
        let levels: Vec<_> = transcript
            .items
            .iter()
            .filter_map(|item| match item.kind {
                ItemKind::Notice { level, .. } => Some((item.id.as_str(), level)),
                _ => None,
            })
            .collect();
        assert_eq!(
            levels,
            [
                ("task:t1:failed", NoticeLevel::Warning),
                ("task:t2:completed", NoticeLevel::Info),
                ("task:t4:stopped", NoticeLevel::Info),
            ]
        );
    }

    #[test]
    fn reads_latest_assistant_context_and_totals_unique_messages() {
        let transcript = read_fixture(
            r#"{"type":"assistant","uuid":"first","message":{"id":"msg_1","model":"claude-opus-4-6","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":20,"output_tokens":2}}}
{"type":"assistant","uuid":"continued","message":{"id":"msg_1","model":"claude-opus-4-6","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":20,"output_tokens":4}}}
{"type":"assistant","uuid":"latest","message":{"id":"msg_2","model":"claude-opus-4-6","usage":{"input_tokens":2,"cache_creation_input_tokens":2973,"cache_read_input_tokens":312416,"output_tokens":604}}}
{"type":"assistant","uuid":"child","isSidechain":true,"message":{"id":"msg_3","model":"claude-haiku-4-5-20251001","usage":{"input_tokens":3,"output_tokens":1}}}
{"type":"assistant","uuid":"synthetic","message":{"model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}
{"type":"assistant","uuid":"truncated"
"#,
        );
        assert_eq!(
            transcript.usage.last_turn.unwrap(),
            TokenUsage {
                input: Some(315_391),
                cached_input: Some(312_416),
                output: Some(604),
                context_used: Some(315_995),
                context_window: Some(1_000_000),
                ..TokenUsage::default()
            }
        );
        assert_eq!(
            transcript.usage.total.unwrap(),
            TokenUsage {
                input: Some(315_429),
                cached_input: Some(312_436),
                output: Some(609),
                context_window: Some(1_000_000),
                ..TokenUsage::default()
            }
        );
    }

    #[test]
    fn activity_time_ignores_untimestamped_metadata_appended_later() {
        let root = tempfile::tempdir().unwrap();
        let id = "10000000-0000-4000-8000-000000000001";
        let project = root.path().join("fixture");
        fs::create_dir(&project).unwrap();
        let path = project.join(format!("{id}.jsonl"));
        fs::write(
            &path,
            include_str!("../tests/fixtures/desktop_history.jsonl"),
        )
        .unwrap();
        let (record, _) = session_record(File::open(&path).unwrap(), id, &HashSet::new()).unwrap();
        let start = 1_776_070_800_000;
        assert_eq!(record.updated_at, start + 2_500);
        assert_eq!(record.created_at, Some(start));
        assert_eq!(record.source, ThreadSource::Desktop);
        let transcript = read(root.path(), id, Windows::default()).unwrap();
        assert!(!transcript
            .items
            .iter()
            .any(|item| matches!(&item.kind, ItemKind::Reasoning { .. })));
        assert!(transcript.items.iter().any(
            |item| matches!(&item.kind, ItemKind::AgentMessage { text, .. } if text == "Pear.")
        ));
    }

    #[test]
    fn a_recorded_api_error_reads_as_one_failed_turn() {
        let transcript = read_fixture(
            r#"{"type":"user","uuid":"prompt","message":{"content":"Hi"}}
{"type":"assistant","uuid":"synthetic","error":"authentication_failed","isApiErrorMessage":true,"message":{"id":"message","model":"<synthetic>","content":[{"type":"text","text":"Failed to authenticate"}]}}
"#,
        );
        let kinds: Vec<_> = transcript.items.iter().map(|item| &item.kind).collect();
        assert!(matches!(
            kinds.as_slice(),
            [
                ItemKind::UserMessage { .. },
                ItemKind::Notice { level: NoticeLevel::Error, text, .. },
                ItemKind::TurnEnd { stop_reason: StopReason::Error, .. },
            ] if text == "Failed to authenticate"
        ));
    }

    #[tokio::test]
    async fn restored_context_uses_model_settings_and_reported_windows() {
        use verre_agent_api::Agent;
        let root = tempfile::tempdir().unwrap();
        let projects = root.path().join("projects");
        let project = projects.join("project");
        fs::create_dir_all(&project).unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        let path = project.join(format!("{id}.jsonl"));
        let row = r#"{"type":"assistant","message":{"model":"custom","usage":{"cache_read_input_tokens":40,"input_tokens":5,"output_tokens":3}}}"#;
        fs::write(&path, row).unwrap();
        let agent = crate::ClaudeAgent::from_spec(None, projects);
        for (value, expected) in [("0", None), ("bad", None), ("1000000", Some(1_000_000))] {
            fs::write(
                root.path().join("settings.json"),
                json!({"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":value}}).to_string(),
            )
            .unwrap();
            let usage = agent.read(id, None).await.unwrap().usage;
            assert_eq!(usage.last_turn.as_ref().unwrap().context_used, Some(48));
            assert_eq!(usage.last_turn.unwrap().context_window, expected);
            assert_eq!(usage.total.unwrap().context_window, expected);
        }
        let settings = json!({
            "env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"1000000"},
            "modelSettings":{"provider/custom":{"autoCompactWindow":500000},
                             "provider/custom-small":{"autoCompactWindow":250000}}
        });
        fs::write(root.path().join("settings.json"), settings.to_string()).unwrap();
        let row = r#"{"type":"assistant","message":{"model":"provider/custom-small","usage":{"input_tokens":45000}}}"#;
        let result =
            r#"{"type":"result","modelUsage":{"provider/custom-small":{"contextWindow":1000000}}}"#;
        for (rows, expected) in [
            (row.to_owned(), 250_000),
            (
                format!("{row}\n{}", result.replace("1000000", "180000")),
                180_000,
            ),
            (format!("{row}\n{result}"), 250_000),
            (format!("{row}\n{result}\n{row}"), 250_000),
            (
                format!("{row}\n{result}\n{}", row.replace("-small", "")),
                500_000,
            ),
            (row.replace("provider/", "other/"), 1_000_000),
            (
                row.replace("provider/custom-small", "claude-sonnet-4-6"),
                200_000,
            ),
        ] {
            fs::write(&path, rows).unwrap();
            let usage = agent.read(id, None).await.unwrap().usage;
            let last = usage.last_turn.unwrap();
            assert_eq!(last.context_used, Some(45_000));
            assert_eq!(last.context_window, Some(expected));
            assert_eq!(usage.total.unwrap().context_window, Some(expected));
        }
    }

    #[test]
    fn reopening_after_compaction_uses_post_tokens_without_changing_totals() {
        let rows = r#"{"type":"assistant","message":{"model":"custom","usage":{"input_tokens":230000,"contextWindow":250000}}}
{"type":"system","subtype":"compact_boundary","compactMetadata":{"postTokens":20000}}
{"type":"system","subtype":"compact_boundary","isSidechain":true,"compactMetadata":{"postTokens":1}}
{"type":"system","subtype":"microcompact_boundary","compact_metadata":{"pre_tokens":22222}}
"#;
        let usage = read_fixture(rows).usage;
        let last = usage.last_turn.unwrap();
        assert_eq!(last.context_used, Some(20_000));
        assert_eq!(last.context_window, Some(250_000));
        assert_eq!(usage.total.unwrap().input, Some(230_000));
    }

    #[test]
    fn retains_reported_window_only_for_matching_model() {
        let rows = r#"{"type":"assistant","message":{"model":"custom","usage":{"input_tokens":5}}}
{"type":"result","modelUsage":{"custom":{"contextWindow":250000},"aux":{"contextWindow":500}}}
{"type":"assistant","message":{"model":"custom","usage":{"input_tokens":9,"contextWindow":0}}}
"#;
        let usage = read_fixture(rows).usage;
        assert_eq!(usage.last_turn.unwrap().context_used, Some(9));
        assert_eq!(usage.total.unwrap().context_window, Some(250_000));
        let other = read_fixture(&format!(
            "{rows}{}\n",
            r#"{"type":"assistant","message":{"model":"unknown","usage":{"input_tokens":20}}}"#
        ));
        assert_eq!(other.usage.last_turn.unwrap().context_window, None);
    }

    #[test]
    fn uses_recorded_window_and_leaves_unknown_model_capacity_empty() {
        let rows = r#"{"type":"assistant","message":{"model":"provider/custom","usage":{"input_tokens":10,"output_tokens":2}}}
"#;
        let unknown = read_fixture(rows);
        assert_eq!(unknown.usage.last_turn.unwrap().context_window, None);
        assert_eq!(unknown.usage.total.unwrap().context_window, None);

        let recorded = read_fixture(&format!(
            "{rows}{}\n",
            r#"{"type":"result","modelUsage":{"provider/custom":{"contextWindow":123456}}}"#
        ));
        assert_eq!(
            recorded.usage.last_turn.unwrap().context_window,
            Some(123_456)
        );
        assert_eq!(recorded.usage.total.unwrap().context_window, Some(123_456));
    }
}
