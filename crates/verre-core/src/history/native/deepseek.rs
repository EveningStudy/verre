use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, Metadata},
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use serde_json::Value;
use verre_agent_api::{ItemDraft, Result, SessionRecord, Transcript};
use verre_proto::{
    ContentBlock, ItemKind, NoticeLevel, StopReason, ToolCall, ToolContent, ToolKind, ToolStatus,
};

use super::{blank, insert_file, uuid, Inventory};
use crate::internal;

const MAX_LINE: u64 = 8 * 1024 * 1024;
const MAX_LOG: u64 = 128 * 1024 * 1024;

pub(in crate::history) fn inventory(root: &Path, inventory: &mut Inventory) {
    for (id, path) in session_logs(root, None) {
        insert_file(&mut inventory.files, id, vec![path], String::new(), false);
    }
}

pub(in crate::history) fn archives(root: &Path) -> Option<HashSet<String>> {
    archived_ids(root).unwrap_or_else(|error| {
        verre_agent_api::drift::report("deepseek", "DSH workspace archive", Some(error));
        None
    })
}

pub(in crate::history) fn unavailable() -> Transcript {
    let mut transcript = Transcript::default();
    transcript.items.push(history_notice(
        "DSH history is unavailable. You can still try to continue this chat.",
    ));
    transcript
}

fn history_notice(text: &str) -> ItemDraft {
    ItemDraft {
        id: "dsh:history-notice".into(),
        ts: None,
        turn_id: None,
        kind: ItemKind::Notice {
            level: NoticeLevel::Warning,
            text: text.into(),
            detail: None,
        },
    }
}

fn archived_ids(root: &Path) -> std::result::Result<Option<HashSet<String>>, &'static str> {
    let dir = root.join("storages");
    let path = dir.join("workspace.json");
    if !safe_dir(&dir).map_err(|_| "unavailable")?
        || !safe_metadata(&path)
            .map_err(|_| "unavailable")?
            .is_some_and(|metadata| metadata.is_file())
    {
        return Ok(None);
    }
    let file = File::open(path).map_err(|_| "unavailable")?;
    let mut bytes = Vec::new();
    file.take(MAX_LINE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "unavailable")?;
    if bytes.len() as u64 > MAX_LINE {
        return Err("size limit");
    }
    let data: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid JSON")?;
    let ids = data["global"]["archivedSessionIds"]
        .as_array()
        .ok_or("invalid archive list")?;
    let ids = ids
        .iter()
        .map(|id| id.as_str().map(str::to_owned))
        .collect::<Option<_>>();
    ids.map(Some).ok_or("invalid archive entry")
}

fn session_logs(root: &Path, target: Option<&str>) -> Vec<(String, PathBuf)> {
    let mut logs = Vec::new();
    for project in
        scan("session directory", directories(&root.join("sessions"))).unwrap_or_default()
    {
        let candidates = if let Some(id) = target {
            let path = project.join(id);
            if !scan("session directory", safe_dir(&path)).unwrap_or(false) {
                continue;
            }
            vec![path]
        } else {
            scan("project directory", directories(&project)).unwrap_or_default()
        };
        for session in candidates {
            let Some(id) = session
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|id| session_id(id))
            else {
                continue;
            };
            if let Some(path) = scan("session log", latest_log(&session)).flatten() {
                logs.push((id.into(), path));
            }
        }
    }
    logs
}

fn scan<T>(operation: &'static str, result: io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            verre_agent_api::drift::report("deepseek", "DSH history scan", Some(operation));
            None
        }
    }
}

fn session_id(id: &str) -> bool {
    uuid(id.strip_prefix("session-").unwrap_or(id))
}

fn directories(path: &Path) -> io::Result<Vec<PathBuf>> {
    if !safe_dir(path)? {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && safe_dir(&entry.path())? {
            result.push(entry.path());
        }
    }
    result.sort_unstable();
    Ok(result)
}

fn latest_log(dir: &Path) -> io::Result<Option<PathBuf>> {
    let mut latest = None;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let compressed = name.ends_with(".zstd");
        let name = name.strip_suffix(".zstd").unwrap_or(name);
        let Some(version) = name
            .strip_prefix("session.v")
            .and_then(|name| name.strip_suffix(".jsonl"))
        else {
            continue;
        };
        let Ok(version) = version.parse::<u32>() else {
            continue;
        };
        if safe_metadata(&path)?.is_some_and(|metadata| metadata.is_file())
            && latest
                .as_ref()
                .is_none_or(|(key, _)| (version, compressed) > *key)
        {
            latest = Some(((version, compressed), path));
        }
    }
    match latest {
        Some(((4, _), path)) => Ok(Some(path)),
        Some(_) => {
            verre_agent_api::drift::report(
                "deepseek",
                "DSH history generation",
                Some("unsupported"),
            );
            Ok(None)
        }
        None => Ok(None),
    }
}

fn safe_dir(path: &Path) -> io::Result<bool> {
    safe_metadata(path).map(|metadata| metadata.is_some_and(|metadata| metadata.is_dir()))
}

fn safe_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.is_symlink() {
        return Ok(None);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return Ok(None);
        }
    }
    Ok(Some(metadata))
}

pub(in crate::history) fn read(
    root: &Path,
    id: &str,
    cwd: Option<&Path>,
) -> Result<Option<Transcript>> {
    if !session_id(id) {
        return Ok(None);
    }
    let mut candidates = session_logs(root, Some(id));
    candidates.sort_by_key(|(_, path)| std::cmp::Reverse(super::modified_ms(path)));
    let mut failure = None;
    for (_, path) in candidates {
        let (record, transcript) = match parse(&path, id, true) {
            Ok(parsed) => parsed,
            Err(error) => {
                failure = Some(error);
                continue;
            }
        };
        if cwd.is_none_or(|cwd| {
            record.cwd.as_ref().is_some_and(|candidate| {
                crate::files::normalize(candidate) == crate::files::normalize(cwd)
            })
        }) {
            return Ok(Some(transcript));
        }
    }
    failure.map_or(Ok(None), |error| Err(internal(error)))
}

pub(super) fn record(path: &Path, id: &str) -> Result<SessionRecord> {
    parse(path, id, false)
        .map(|(record, _)| record)
        .map_err(internal)
}

fn parse(path: &Path, id: &str, items: bool) -> io::Result<(SessionRecord, Transcript)> {
    if !safe_metadata(path)?.is_some_and(|metadata| metadata.is_file()) {
        return Err(io::Error::other("DSH session file is unavailable"));
    }
    let file = File::open(path)?.take(MAX_LOG + 1);
    let reader: Box<dyn Read> = if path.extension().is_some_and(|ext| ext == "zstd") {
        let mut decoder = zstd::Decoder::new(file)?;
        decoder.window_log_max(25)?;
        Box::new(decoder)
    } else {
        Box::new(file)
    };
    let mut reader = BufReader::new(reader).take(MAX_LOG + 1);
    let mut line = Vec::new();
    let header = match row(&mut reader, &mut line, 256 * 1024)? {
        Row::Event(header) => header,
        _ => return Err(io::Error::other("Invalid DSH session header")),
    };
    if header["type"] != "session" || header["version"] != 4 || header["id"] != id {
        verre_agent_api::drift::report(
            "deepseek",
            "DSH history header",
            Some("unsupported or mismatched"),
        );
        return Err(io::Error::other(
            "Unsupported or mismatched DSH session header",
        ));
    }
    let mut record = blank(id.into(), path, id);
    record.cwd = header["cwd"]
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    record.created_at = header["createdAt"].as_i64();
    record.internal = matches!(header["origin"].as_str(), Some("subagent" | "job"));
    record.resumable = record.cwd.is_some() && header["origin"] != "subagent";

    let mut timeline = Timeline::default();
    let mut updated = None;
    let mut sequence = 0;
    let mut incomplete = false;
    loop {
        let row = match row(&mut reader, &mut line, MAX_LINE) {
            Ok(Row::Event(row)) => row,
            Ok(Row::End) => break,
            Ok(Row::Skipped) => {
                incomplete = true;
                continue;
            }
            Err(_) => {
                incomplete = true;
                break;
            }
        };
        sequence += 1;
        let data = &row["data"];
        let ts = row["time"].as_i64().or_else(|| row["timestamp"].as_i64());
        updated = updated.max(ts);
        match row["type"].as_str() {
            Some("session/title") => {
                if let Some(title) = data["title"]
                    .as_str()
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                {
                    record.title = title.into();
                }
            }
            Some("user/message") if data["source"]["kind"] == "user" => {
                let content: Vec<_> = data["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|part| match part["type"].as_str()? {
                        "text" => Some(ContentBlock::Text {
                            text: part["text"].as_str()?.into(),
                        }),
                        "image" => {
                            let mime = part["attachment"]["mediaType"].as_str()?;
                            if !matches!(
                                mime,
                                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                            ) {
                                return None;
                            }
                            Some(ContentBlock::Image {
                                mime_type: mime.into(),
                                data: None,
                                uri: None,
                            })
                        }
                        _ => None,
                    })
                    .collect();
                if record.preview.is_none() {
                    record.preview = text_parts(&data["content"], "text")
                        .next()
                        .map(|text| text.trim().chars().take(300).collect());
                }
                if items && !content.is_empty() {
                    timeline.message(
                        data,
                        "user",
                        ts,
                        sequence,
                        ItemKind::UserMessage { content },
                    );
                }
            }
            Some(kind) if items => timeline.event(kind, data, ts, sequence),
            _ => {}
        }
    }
    if items && (incomplete || reader.limit() == 0) {
        timeline
            .transcript
            .items
            .push(history_notice("Some DSH history could not be read."));
    }
    if record.title == id {
        if let Some(preview) = &record.preview {
            record.title = preview
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(80)
                .collect();
            if record.title.is_empty() {
                record.title = id.into();
            }
        }
    }
    if let Some(updated) = updated {
        record.updated_at = updated;
    }
    Ok((record, timeline.transcript))
}

enum Row {
    Event(Value),
    Skipped,
    End,
}

fn row(reader: &mut impl BufRead, line: &mut Vec<u8>, max: u64) -> io::Result<Row> {
    line.clear();
    let len = reader.take(max + 1).read_until(b'\n', line)?;
    if len == 0 {
        return Ok(Row::End);
    }
    if len as u64 > max {
        if line.last() != Some(&b'\n') {
            reader.skip_until(b'\n')?;
        }
        return Ok(Row::Skipped);
    }
    if line.last() != Some(&b'\n') {
        return Ok(Row::Skipped);
    }
    Ok(serde_json::from_slice(line).map_or(Row::Skipped, Row::Event))
}

fn text_parts<'a>(content: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a str> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(move |part| {
            (part["type"] == kind)
                .then(|| part["text"].as_str())
                .flatten()
                .filter(|text| !text.is_empty())
        })
}

#[derive(Default)]
struct Timeline {
    transcript: Transcript,
    turn: Option<(String, Option<i64>)>,
    items: HashMap<String, usize>,
}

impl Timeline {
    fn event(&mut self, kind: &str, data: &Value, ts: Option<i64>, seq: usize) {
        match kind {
            "turn/start" => {
                self.turn = data["turn"]
                    .as_u64()
                    .map(|turn| (format!("replay:dsh:{turn}:{seq}"), ts))
            }
            "assistant/message" => {
                let message = &data["message"];
                let content = &message["content"];
                let thought = text_parts(content, "reasoning").collect::<String>();
                let answer = text_parts(content, "text").collect::<String>();
                if !thought.is_empty() {
                    self.message(
                        message,
                        "thought",
                        ts,
                        seq,
                        ItemKind::Reasoning {
                            text: thought,
                            streaming: false,
                        },
                    );
                }
                if !answer.is_empty() {
                    self.message(
                        message,
                        "agent",
                        ts,
                        seq,
                        ItemKind::AgentMessage {
                            text: answer,
                            streaming: false,
                        },
                    );
                }
            }
            "tool/call" => {
                if let (Some(id), Some(name)) = (data["callId"].as_str(), data["name"].as_str()) {
                    self.push(
                        format!("tool:{id}"),
                        ts,
                        ItemKind::ToolCall(ToolCall {
                            call_id: id.into(),
                            kind: ToolKind::Other,
                            name: Some(name.into()),
                            title: name.into(),
                            status: ToolStatus::Pending,
                            input: data["arguments"]
                                .as_str()
                                .and_then(|args| serde_json::from_str(args).ok()),
                            output: None,
                            content: Vec::new(),
                            locations: Vec::new(),
                            child_thread_ids: Vec::new(),
                        }),
                    );
                }
            }
            "tool/result" => {
                let message = &data["message"];
                if let Some(index) = message["toolCallId"]
                    .as_str()
                    .and_then(|id| self.items.get(&format!("tool:{id}")))
                {
                    if let ItemKind::ToolCall(tool) = &mut self.transcript.items[*index].kind {
                        tool.status = if message["isError"] == true {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Completed
                        };
                        tool.content = text_parts(&message["content"], "text")
                            .map(|text| ToolContent::Text { text: text.into() })
                            .collect();
                    }
                }
            }
            "turn/end" => {
                if let Some((turn, started)) = self.turn.take() {
                    for item in self
                        .transcript
                        .items
                        .iter_mut()
                        .rev()
                        .take_while(|item| item.turn_id.as_deref() == Some(&turn))
                    {
                        if let ItemKind::ToolCall(tool) = &mut item.kind {
                            if matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress) {
                                tool.status = ToolStatus::Failed;
                            }
                        }
                    }
                    let duration = ts
                        .zip(started)
                        .and_then(|(end, start)| end.checked_sub(start)?.try_into().ok());
                    let reason = match data["reason"]["kind"].as_str() {
                        Some("aborted" | "interrupted") => StopReason::Cancelled,
                        Some("error") => StopReason::Error,
                        Some("max-tokens") => StopReason::MaxTokens,
                        Some("blocked") => StopReason::Refusal,
                        _ => StopReason::EndTurn,
                    };
                    self.transcript
                        .items
                        .push(ItemDraft::turn_end(&turn, reason, ts, duration, None));
                }
            }
            _ => {}
        }
    }

    fn message(
        &mut self,
        message: &Value,
        role: &str,
        ts: Option<i64>,
        seq: usize,
        kind: ItemKind,
    ) {
        let id = message["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map_or_else(
                || format!("dsh:{role}:{seq}"),
                |id| format!("message:{role}:{id}"),
            );
        self.push(id, ts, kind);
    }

    fn push(&mut self, id: String, ts: Option<i64>, kind: ItemKind) {
        let item = ItemDraft {
            id: id.clone(),
            ts,
            turn_id: self.turn.as_ref().map(|(turn, _)| turn.clone()),
            kind,
        };
        if let Some(index) = self.items.get(&id) {
            self.transcript.items[*index] = item;
        } else {
            self.items.insert(id, self.transcript.items.len());
            self.transcript.items.push(item);
        }
    }
}
