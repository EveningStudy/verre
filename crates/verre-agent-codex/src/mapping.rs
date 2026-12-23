use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
};

use serde_json::{json, Value};
use verre_agent_api::{codex_internal_source, ItemDraft, Result, SessionRecord, Transcript};
use verre_proto::{
    ContentBlock, ItemKind, MentionKind, MentionTarget, NoticeLevel, PlanEntry, PlanStatus,
    RateLimit, StopReason, ThreadSource, TokenUsage, ToolCall, ToolContent, ToolKind, ToolLocation,
    ToolStatus, TurnRun,
};

use crate::bad_request;

pub(crate) fn string(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(str::to_owned)
}

pub(crate) fn display_path(path: &str) -> String {
    let decoded = decode_file_uri(path);
    let path = decoded.as_deref().unwrap_or(path);
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    }
}

fn decode_file_uri(raw: &str) -> Option<String> {
    let rest = raw
        .strip_prefix("file:")
        .or_else(|| raw.strip_prefix("FILE:"))?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let mut path = if let Some(after) = rest.strip_prefix("//") {
        let slash = after.find(['/', '\\'])?;
        let host = &after[..slash];
        let tail = &after[slash..];
        if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
            tail.to_owned()
        } else {
            format!("//{host}{tail}")
        }
    } else {
        rest.to_owned()
    };
    path = percent_decode(&path);
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && matches!(bytes[0], b'/' | b'\\')
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        path.remove(0);
    }
    if cfg!(windows) && (path.starts_with("//") || path.as_bytes().get(1) == Some(&b':')) {
        path = path.replace('/', "\\");
    }
    (!path.is_empty()).then_some(path)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn command_value(raw: &Value) -> Option<String> {
    if let Some(command) = raw.as_str() {
        return (!command.is_empty()).then(|| command_text(command));
    }
    let parts: Vec<&str> = raw.as_array()?.iter().filter_map(Value::as_str).collect();
    if parts.is_empty() {
        return None;
    }
    let joined = parts
        .iter()
        .map(|part| quote_command_part(part))
        .collect::<Vec<_>>()
        .join(" ");
    Some(command_text(&joined))
}

fn quote_command_part(part: &str) -> String {
    if !part.is_empty()
        && !part
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '|' | ';' | '&' | '<' | '>'))
    {
        return part.to_owned();
    }
    if !part.contains('"') {
        format!("\"{part}\"")
    } else if !part.contains('\'') {
        format!("'{part}'")
    } else {
        let escaped = part.replace('"', r#"\""#);
        format!("\"{escaped}\"")
    }
}

pub(crate) fn command_text(command: &str) -> String {
    let Some((program, args)) = command
        .strip_prefix('"')
        .and_then(|text| text.split_once('"'))
    else {
        return command.to_owned();
    };
    if program.as_bytes().get(1) == Some(&b':')
        || program.starts_with(r"\\\\")
        || program.starts_with(r"\\?\")
    {
        let program = if program.starts_with(r"\\?\") {
            program.to_owned()
        } else {
            program.replace(r"\\", r"\")
        };
        return format!("\"{}\"{args}", display_path(&program));
    }
    command.to_owned()
}

pub(crate) fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub(crate) fn millis(value: &Value) -> Option<i64> {
    value.as_i64().and_then(|seconds| seconds.checked_mul(1000))
}

/// Codex has no structured file mention. Its `mention` input selects skills, plugins and apps, and
/// a path ending in `SKILL.md` selects that skill. As in the Codex TUI, a mentioned file reaches the
/// agent as the path in the text.
pub(crate) fn without_file_hints(mut content: Vec<ContentBlock>) -> Vec<ContentBlock> {
    content.retain(|block| !matches!(block, ContentBlock::File { .. }));
    content
}

pub(crate) fn input(content: Vec<ContentBlock>) -> Result<Value> {
    let items: Result<Vec<_>> = content
        .into_iter()
        .filter_map(|block| {
            Some(Ok(match block {
                ContentBlock::Text { text } => {
                    json!({"type": "text", "text": text, "text_elements": []})
                }
                ContentBlock::Image {
                    data: Some(data),
                    mime_type,
                    ..
                } => {
                    json!({"type": "image", "url": format!("data:{mime_type};base64,{data}")})
                }
                ContentBlock::Image { uri: Some(url), .. } => {
                    json!({"type": "image", "url": url})
                }
                ContentBlock::Image { .. } => {
                    return Some(Err(bad_request("Codex image requires data or a URI")))
                }
                ContentBlock::File { .. } => return None,
            }))
        })
        .collect();
    Ok(json!(items?))
}

fn user_content(input: &Value) -> Option<ContentBlock> {
    Some(match input["type"].as_str()? {
        "text" => ContentBlock::Text {
            text: string(input, "text")?,
        },
        "image" => {
            let url = string(input, "url")
                .or_else(|| string(input, "image_url"))
                .or_else(|| string(input, "fileId"))?;
            if let Some((mime, data)) = url
                .strip_prefix("data:")
                .and_then(|value| value.split_once(";base64,"))
            {
                ContentBlock::Image {
                    mime_type: mime.into(),
                    data: Some(data.into()),
                    uri: None,
                }
            } else {
                ContentBlock::Image {
                    mime_type: String::new(),
                    data: None,
                    uri: Some(url),
                }
            }
        }
        "localImage" | "local_image" => ContentBlock::Image {
            mime_type: String::new(),
            data: None,
            uri: string(input, "path").map(|path| display_path(&path)),
        },
        "mention" | "skill" => ContentBlock::File {
            path: display_path(input["path"].as_str()?),
            name: string(input, "name"),
        },
        _ => return None,
    })
}

pub(crate) fn record(thread: &Value) -> Option<SessionRecord> {
    let source = &thread["source"];
    if verre_agent_api::codex_web_source(source) {
        return None;
    }
    let originator = string(thread, "originator");
    let origin_key = originator
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let source_kind = match (origin_key.as_str(), source.as_str()) {
        // Threads started before the rename keep the old client name in Codex's store.
        ("verre" | "vetro", _) => ThreadSource::Verre,
        ("codex desktop" | "codex_desktop" | "codex_app" | "codex app", _) => ThreadSource::Desktop,
        (_, Some("exec")) | ("codex_exec", _) => ThreadSource::Exec,
        (_, Some("cli")) | ("codex_cli_rs", _) => ThreadSource::Cli,
        (_, Some("vscode")) | ("codex_vscode", _) => ThreadSource::Ide,
        _ => ThreadSource::Unknown,
    };
    let origin = originator.or_else(|| {
        source
            .as_str()
            .map(str::to_owned)
            .or_else(|| string(source, "custom"))
            .or_else(|| source.as_object().map(|_| source.to_string()))
    });
    let preview = string(thread, "preview").filter(|value| !value.is_empty());
    let record = SessionRecord {
        native_id: string(thread, "id")?,
        title: string(thread, "name")
            .filter(|value| !value.is_empty())
            .or_else(|| preview.as_deref().map(verre_agent_api::prompt_title))
            .unwrap_or_else(|| "Codex thread".into()),
        preview,
        cwd: thread["cwd"].as_str().map(display_path).map(PathBuf::from),
        created_at: millis(&thread["createdAt"]),
        updated_at: millis(&thread["updatedAt"]).unwrap_or_default(),
        source: source_kind,
        origin,
        model: string(thread, "model"),
        resumable: thread["ephemeral"] != true,
        parent_native_id: string(thread, "parentThreadId")
            .or_else(|| string(&source["subagent"]["thread_spawn"], "parent_thread_id")),
        internal: codex_internal_source(source),
    };
    Some(record.classify("codex"))
}

pub(crate) fn transcript(thread: &Value) -> Transcript {
    let mut items = Vec::new();
    for turn in array(&thread["turns"]) {
        let Some(id) = turn["id"].as_str() else {
            continue;
        };
        for raw in array(&turn["items"]) {
            if let Some(item) = item(raw, Some(id), false) {
                items.push(item);
            }
        }
        if let Some(end) = turn_end(turn, None) {
            items.push(end);
        }
    }
    Transcript {
        items,
        ..Transcript::default()
    }
}

pub fn thread_item(raw: &Value, turn_id: Option<&str>, ts: Option<i64>) -> Option<ItemDraft> {
    let mut mapped = item(raw, turn_id, false)?;
    mapped.ts = ts.or(mapped.ts);
    Some(mapped)
}

pub(crate) fn item(raw: &Value, turn_id: Option<&str>, streaming: bool) -> Option<ItemDraft> {
    let item_type = raw["type"].as_str()?;
    let Some(id) = raw["id"].as_str() else {
        verre_agent_api::drift::report("codex", "item without id", Some(item_type));
        return None;
    };
    let kind = match item_type {
        "userMessage" => ItemKind::UserMessage {
            content: array(&raw["content"])
                .iter()
                .filter_map(user_content)
                .collect(),
        },
        "agentMessage" => ItemKind::AgentMessage {
            text: string(raw, "text").filter(|text| !text.is_empty())?,
            streaming,
        },
        "reasoning" => ItemKind::Reasoning {
            text: reasoning_text(raw),
            streaming,
        },
        "plan" => ItemKind::Plan {
            entries: plan_text(raw["text"].as_str().unwrap_or_default()),
        },
        "hookPrompt" => notice(NoticeLevel::Info, "Codex hook prompt", raw),
        "contextCompaction" => notice(NoticeLevel::Info, "Codex compacted the context", raw),
        "enteredReviewMode" | "exitedReviewMode" => notice(NoticeLevel::Info, "Codex review", raw),
        item_type => match tool(item_type, id, raw, streaming) {
            Some(tool) => ItemKind::ToolCall(tool),
            None => {
                verre_agent_api::drift::report("codex", "app-server item", Some(item_type));
                return None;
            }
        },
    };
    Some(ItemDraft {
        id: id.into(),
        ts: raw["startedAtMs"]
            .as_i64()
            .or_else(|| raw["completedAtMs"].as_i64()),
        turn_id: turn_id.map(str::to_owned),
        kind,
    })
}

pub(crate) fn reasoning_text(raw: &Value) -> String {
    array(&raw["summary"])
        .iter()
        .chain(array(&raw["content"]))
        .filter_map(Value::as_str)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(crate) fn plan_text(text: &str) -> Vec<PlanEntry> {
    (!text.is_empty())
        .then(|| PlanEntry {
            content: text.into(),
            status: PlanStatus::Pending,
        })
        .into_iter()
        .collect()
}

pub(crate) fn plan_steps(raw: &Value) -> Vec<PlanEntry> {
    array(raw)
        .iter()
        .filter_map(|entry| {
            Some(PlanEntry {
                content: string(entry, "step")?,
                status: match entry["status"].as_str() {
                    Some("completed") => PlanStatus::Completed,
                    Some("inProgress") => PlanStatus::InProgress,
                    _ => PlanStatus::Pending,
                },
            })
        })
        .collect()
}

fn tool(item_type: &str, id: &str, raw: &Value, streaming: bool) -> Option<ToolCall> {
    let mut tool = ToolCall {
        call_id: id.into(),
        kind: ToolKind::Other,
        name: string(raw, "tool"),
        title: item_type.into(),
        status: match raw["status"].as_str() {
            Some("inProgress" | "in_progress") => ToolStatus::InProgress,
            Some("failed" | "declined" | "interrupted") => ToolStatus::Failed,
            Some("completed") => ToolStatus::Completed,
            _ if streaming => ToolStatus::InProgress,
            _ => ToolStatus::Completed,
        },
        input: non_null(&raw["arguments"]),
        output: non_null(&raw["result"]).or_else(|| non_null(&raw["error"])),
        content: Vec::new(),
        locations: Vec::new(),
        child_thread_ids: Vec::new(),
    };
    match item_type {
        "commandExecution" => {
            tool.kind = ToolKind::Execute;
            let command = command_value(&raw["command"]);
            let cwd = raw["cwd"].as_str().map(display_path);
            tool.title = command.clone().unwrap_or_else(|| "Run command".into());
            tool.input = Some(match raw["completedAtMs"].as_i64() {
                Some(completed) => {
                    json!({"command": command, "cwd": cwd, "completedAtMs": completed})
                }
                None => json!({"command": command, "cwd": cwd}),
            });
            tool.content.push(ToolContent::Terminal {
                command,
                cwd,
                output: string(raw, "aggregatedOutput").unwrap_or_default(),
                exit_code: raw["exitCode"]
                    .as_i64()
                    .and_then(|code| i32::try_from(code).ok()),
            });
        }
        "fileChange" => {
            tool.kind = ToolKind::Edit;
            tool.title = "Edit files".into();
            tool.content = diffs(&raw["changes"]);
            tool.locations = locations(&raw["changes"]);
        }
        "mcpToolCall" => {
            tool.kind = ToolKind::Mcp;
            let server = raw["server"].as_str().unwrap_or("MCP");
            let name = raw["tool"].as_str().unwrap_or("tool");
            tool.title = format!("{server}: {name}");
            tool.content = array(&raw["result"]["content"])
                .iter()
                .filter_map(mcp_content)
                .collect();
        }
        "dynamicToolCall" => {
            tool.title = string(raw, "tool").unwrap_or_else(|| "Tool call".into());
            tool.output = non_null(&raw["contentItems"]);
        }
        "functionCallOutput" => {
            let name = string(raw, "name");
            tool.name.clone_from(&name);
            tool.title = match (string(raw, "namespace"), name) {
                (Some(namespace), Some(name)) => format!("{namespace}: {name}"),
                (_, Some(name)) => name,
                _ => "Tool output".into(),
            };
            tool.output = non_null(&raw["output"]);
        }
        "webSearch" => {
            tool.kind = ToolKind::Search;
            tool.title = string(raw, "query")
                .filter(|query| !query.is_empty())
                .or_else(|| string(&raw["action"], "url").filter(|value| !value.is_empty()))
                .or_else(|| string(&raw["action"], "query").filter(|value| !value.is_empty()))
                .or_else(|| {
                    array(&raw["action"]["queries"])
                        .first()
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "Web search".into());
            tool.input = Some(json!({"query": raw["query"], "action": raw["action"]}));
            tool.output = (!array(&raw["results"]).is_empty()).then(|| raw["results"].clone());
        }
        "collabAgentToolCall" => {
            tool.kind = ToolKind::Agent;
            tool.title = string(raw, "tool").unwrap_or_else(|| "Collaborate with agent".into());
            tool.input = match raw["completedAtMs"].as_i64() {
                Some(completed) => {
                    Some(json!({"prompt": raw["prompt"], "completedAtMs": completed}))
                }
                None => non_null(&raw["prompt"]),
            };
            tool.output = non_null(&raw["agentsStates"]).or_else(|| {
                (!array(&raw["receiverThreadIds"]).is_empty())
                    .then(|| json!({"receiverThreadIds": raw["receiverThreadIds"]}))
            });
            if raw["tool"] == "spawnAgent" {
                tool.child_thread_ids = array(&raw["receiverThreadIds"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|id| format!("codex:{id}"))
                    .collect();
            }
        }
        "subAgentActivity" => {
            tool.kind = ToolKind::Agent;
            tool.title = string(raw, "kind").unwrap_or_else(|| "Sub-agent activity".into());
            tool.output = Some(raw.clone());
            if let Some(id) = raw["agentThreadId"].as_str() {
                tool.child_thread_ids = vec![format!("codex:{id}")];
            }
        }
        "imageView" => {
            tool.kind = ToolKind::Read;
            tool.title = "View image".into();
            tool.locations = locations(&json!([raw]));
            tool.input = string(raw, "path").map(|path| json!({"path": display_path(&path)}));
        }
        "sleep" => {
            let duration_ms = raw["durationMs"].as_u64();
            tool.name = Some("sleep".into());
            tool.title = match duration_ms {
                Some(ms) if ms >= 1000 && ms % 1000 == 0 => format!("Wait {}s", ms / 1000),
                Some(ms) if ms >= 1000 => format!("Wait {:.1}s", ms as f64 / 1000.0),
                Some(ms) => format!("Wait {ms}ms"),
                None => "Wait".into(),
            };
            tool.input = duration_ms.map(|ms| json!({"durationMs": ms}));
            tool.output = None;
        }
        "imageGeneration" => {
            tool.name = Some("imageGeneration".into());
            tool.title = "Generate image".into();
            tool.input =
                non_null(&raw["revisedPrompt"]).map(|prompt| json!({"revisedPrompt": prompt}));
            // Keep multi-megabyte base64 PNGs in `result` out of timeline JSON payloads.
            tool.output = non_null(&raw["failure"]);
            tool.locations = string(raw, "savedPath")
                .map(|path| {
                    vec![ToolLocation {
                        path: display_path(&path),
                        line: None,
                    }]
                })
                .unwrap_or_default();
        }
        _ => return None,
    }
    Some(tool)
}

fn mcp_content(raw: &Value) -> Option<ToolContent> {
    match raw["type"].as_str()? {
        "text" => Some(ToolContent::Text {
            text: string(raw, "text")?,
        }),
        "image" => Some(ToolContent::Image {
            mime_type: string(raw, "mimeType")?,
            data: string(raw, "data")?,
        }),
        _ => None,
    }
}

fn non_null(raw: &Value) -> Option<Value> {
    (!raw.is_null()).then(|| raw.clone())
}

pub(crate) fn diffs(raw: &Value) -> Vec<ToolContent> {
    array(raw)
        .iter()
        .filter_map(|change| {
            let diff = string(change, "diff");
            let (old_text, new_text, unified) =
                match change["kind"]["type"].as_str().or(change["kind"].as_str()) {
                    Some("add") => (None, diff, None),
                    Some("delete") => (diff, None, None),
                    _ if change["oldText"].is_string() || change["newText"].is_string() => {
                        (string(change, "oldText"), string(change, "newText"), None)
                    }
                    _ if diff
                        .as_ref()
                        .is_some_and(|text| text.lines().any(|line| line.starts_with("@@ "))) =>
                    {
                        (None, None, diff)
                    }
                    _ => {
                        let (mut previous, mut next) = (String::new(), String::new());
                        for line in diff.as_deref().unwrap_or_default().split_inclusive('\n') {
                            if let Some(removed) = line.strip_prefix('-') {
                                previous.push_str(removed);
                            } else if let Some(added) = line.strip_prefix('+') {
                                next.push_str(added);
                            } else {
                                previous.push_str(line);
                                next.push_str(line);
                            }
                        }
                        (Some(previous), Some(next), None)
                    }
                };
            Some(ToolContent::Diff {
                path: display_path(change["path"].as_str()?),
                old_text,
                new_text,
                unified,
            })
        })
        .collect()
}

pub(crate) fn locations(raw: &Value) -> Vec<ToolLocation> {
    array(raw)
        .iter()
        .filter_map(|change| {
            Some(ToolLocation {
                path: display_path(change["path"].as_str()?),
                line: None,
            })
        })
        .collect()
}

pub(crate) fn notice(level: NoticeLevel, text: impl Into<String>, detail: &Value) -> ItemKind {
    ItemKind::Notice {
        level,
        text: text.into(),
        detail: non_null(detail),
    }
}

pub(crate) fn global_notice(method: &str) -> bool {
    matches!(
        method,
        "warning"
            | "configWarning"
            | "deprecationNotice"
            | "guardianWarning"
            | "windows/worldWritableWarning"
    )
}

fn startup_config_notice(method: &str, text: &str) -> bool {
    if matches!(method, "configWarning" | "deprecationNotice") {
        return true;
    }
    method == "warning"
        && (text.contains("unrecognized configuration setting")
            || text.contains("Under-development features enabled:")
            || text.contains("suppress_unstable_features_warning"))
}

pub(crate) fn notification_notice(method: &str, params: &Value) -> Option<ItemKind> {
    let (level, text) = match method {
        "error" => (
            NoticeLevel::Error,
            params["error"]["message"]
                .as_str()
                .unwrap_or("Codex error")
                .into(),
        ),
        "hook/started" | "hook/completed" => {
            let run = &params["run"];
            let name = run["eventName"].as_str().unwrap_or("hook");
            let status = run["status"]
                .as_str()
                .unwrap_or(if method == "hook/started" {
                    "started"
                } else {
                    "completed"
                });
            (NoticeLevel::Info, format!("Codex hook {name}: {status}"))
        }
        "model/rerouted" => {
            let from = params["fromModel"].as_str().unwrap_or("unknown");
            let to = params["toModel"].as_str().unwrap_or("unknown");
            (
                NoticeLevel::Warning,
                format!("Codex switched models from {from} to {to}"),
            )
        }
        _ if global_notice(method) => {
            let text = string(params, "message")
                .or_else(|| string(params, "summary"))
                .unwrap_or_else(|| "Codex warning".into());
            let level = if startup_config_notice(method, &text) {
                NoticeLevel::Info
            } else {
                NoticeLevel::Warning
            };
            (level, text)
        }
        _ => return None,
    };
    Some(notice(level, text, params))
}

pub(crate) fn turn_end(turn: &Value, usage: Option<TokenUsage>) -> Option<ItemDraft> {
    let id = turn["id"].as_str()?;
    let stop_reason = match turn["status"].as_str()? {
        "completed" => StopReason::EndTurn,
        "interrupted" => StopReason::Cancelled,
        "failed" => StopReason::Error,
        _ => return None,
    };
    Some(ItemDraft {
        id: format!("{id}:end"),
        ts: millis(&turn["completedAt"]),
        turn_id: Some(id.into()),
        kind: ItemKind::TurnEnd {
            stop_reason,
            usage,
            duration_ms: turn["durationMs"].as_u64(),
            run: TurnRun::default(),
        },
    })
}

pub(crate) fn thread_usage(raw: &Value) -> (Option<TokenUsage>, Option<TokenUsage>) {
    let window = raw["modelContextWindow"]
        .as_u64()
        .filter(|window| *window > 0);
    let tokens = |raw: &Value, active_context: bool| {
        raw.as_object()?;
        let input = raw["inputTokens"].as_u64();
        let output = raw["outputTokens"].as_u64();
        Some(TokenUsage {
            input,
            cached_input: raw["cachedInputTokens"].as_u64(),
            output,
            reasoning: raw["reasoningOutputTokens"].as_u64(),
            context_used: active_context
                .then(|| {
                    raw["totalTokens"]
                        .as_u64()
                        .or_else(|| Some(input?.saturating_add(output?)))
                })
                .flatten(),
            context_window: window,
            context_percent: None,
        })
    };
    (tokens(&raw["last"], true), tokens(&raw["total"], false))
}

pub(crate) fn limit_id(raw: &Value) -> String {
    string(raw, "limitId").unwrap_or_else(|| "codex".into())
}

pub(crate) fn rate_limits(buckets: &BTreeMap<String, Value>) -> Vec<RateLimit> {
    buckets
        .iter()
        .flat_map(|(id, bucket)| {
            let label = bucket["limitName"].as_str().unwrap_or(id);
            ["primary", "secondary"].into_iter().filter_map(move |key| {
                let window = &bucket[key];
                let Some(used_percent) = window["usedPercent"].as_f64() else {
                    if !window.is_null() {
                        verre_agent_api::drift::report("codex", "rate limit window", Some(key));
                    }
                    return None;
                };
                let duration = match window["windowDurationMins"].as_u64() {
                    Some(mins) if mins % 1440 == 0 => format!("{}d", mins / 1440),
                    Some(mins) if mins % 60 == 0 => format!("{}h", mins / 60),
                    Some(mins) => format!("{mins}m"),
                    None => key.into(),
                };
                Some(RateLimit {
                    label: format!("{label} ({duration})"),
                    used_percent: used_percent.clamp(0.0, 100.0),
                    resets_at: millis(&window["resetsAt"]),
                    detail: None,
                })
            })
        })
        .collect()
}

pub(crate) fn integration_mentions(plugins: &Value, apps: &Value) -> Vec<MentionTarget> {
    let mut targets = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let installed = plugins["marketplaces"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|market| market["plugins"].as_array().into_iter().flatten())
        .filter(|p| p["installed"] == true && p["enabled"] == true)
        .map(|p| ("plugin", MentionKind::Plugin, p, p["name"].as_str()));
    let connected = apps["apps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["enabled"] == true && a["callable"] == true)
        .map(|a| ("app", MentionKind::App, a, a["runtimeName"].as_str()));
    for (scheme, kind, entry, label) in installed.chain(connected) {
        let Some(id) = entry["id"].as_str() else {
            continue;
        };
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
            || !seen.insert((scheme, id))
        {
            continue;
        }
        let name = label
            .filter(|s| {
                !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "-_. ".contains(c))
            })
            .unwrap_or(id);
        let description = entry["interface"]["shortDescription"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| (name != id).then(|| id.to_owned()));
        targets.push(MentionTarget {
            kind,
            name: name.into(),
            description,
            insert: format!("[${name}]({scheme}://{id})"),
        });
    }
    targets
}

#[test]
fn mentions_only_installed_and_callable_integrations() {
    let targets = integration_mentions(
        &serde_json::json!({"marketplaces":[{"plugins":[
            {"installed":true,"enabled":true,"name":"notes","id":"notes@local"},
            {"installed":false,"enabled":true,"id":"other@local"}
        ]}]}),
        &serde_json::json!({"apps":[
            {"enabled":true,"callable":true,"runtimeName":"Mail","id":"abc"},
            {"enabled":true,"callable":false,"id":"xyz"}
        ]}),
    );
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].insert, "[$notes](plugin://notes@local)");
    assert_eq!(targets[1].insert, "[$Mail](app://abc)");
}

/// Enabled skills from `skills/list`, inserted as `$name`, which Codex resolves itself. A name
/// shared by several skills is inserted as `[$name](path)` so Codex selects the exact one, and its
/// scope and folder tell the entries apart. Such a skill whose path contains `)` cannot be written
/// that way and is left out.
pub(crate) fn skill_mentions(result: &Value) -> Vec<MentionTarget> {
    let mut seen = HashSet::new();
    let skills: Vec<_> = array(&result["data"])
        .iter()
        .flat_map(|entry| array(&entry["skills"]))
        .filter(|skill| skill["enabled"].as_bool() != Some(false))
        .filter_map(|skill| {
            let name = skill["name"].as_str()?;
            let path = skill["path"].as_str()?;
            (mentionable(name) && seen.insert((name, path))).then_some((name, path, skill))
        })
        .collect();
    let mut counts = HashMap::<&str, usize>::new();
    for (name, _, _) in &skills {
        *counts.entry(name).or_default() += 1;
    }
    skills
        .iter()
        .filter(|(name, path, _)| counts[name] == 1 || !path.contains(')'))
        .map(|&(name, path, skill)| {
            let description = [
                &skill["interface"]["shortDescription"],
                &skill["shortDescription"],
                &skill["description"],
            ]
            .into_iter()
            .filter_map(Value::as_str)
            .filter_map(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
            .next();
            if counts[name] == 1 {
                return MentionTarget {
                    kind: MentionKind::Skill,
                    name: name.to_owned(),
                    description: description.map(str::to_owned),
                    insert: format!("${name}"),
                };
            }
            let folder = path
                .rsplit_once(['/', '\\'])
                .map_or(path, |(folder, _)| folder);
            MentionTarget {
                kind: MentionKind::Skill,
                name: name.to_owned(),
                description: Some(
                    skill["scope"]
                        .as_str()
                        .map_or_else(|| folder.to_owned(), |scope| format!("{scope} · {folder}")),
                ),
                insert: format!("[${name}]({path})"),
            }
        })
        .collect()
}

/// Codex's own `$name` grammar, minus the environment variable names it never treats as tools.
fn mentionable(name: &str) -> bool {
    const ENV: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "SHELL",
        "PWD",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
        "TERM",
        "XDG_CONFIG_HOME",
    ];
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':'))
        && !ENV.iter().any(|env| env.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn live_context_counts_the_whole_last_request_and_not_the_thread_total() {
        let usage = |last: Value| {
            thread_usage(&json!({
                "last": last,
                "total": {"totalTokens": 900, "inputTokens": 800, "outputTokens": 100},
                "modelContextWindow": 1000
            }))
        };
        let (last, total) = usage(json!({"totalTokens": 50, "inputTokens": 42, "outputTokens": 8}));
        assert_eq!(last.unwrap().context_used, Some(50));
        let total = total.unwrap();
        assert_eq!(total.input, Some(800));
        assert_eq!(total.context_used, None);
        assert_eq!(total.context_window, Some(1000));
        let (last, _) = usage(json!({"totalTokens": 30, "inputTokens": 0, "outputTokens": 0}));
        assert_eq!(last.unwrap().context_used, Some(30));
        let (last, _) = usage(json!({"inputTokens": 42, "outputTokens": 8}));
        assert_eq!(last.unwrap().context_used, Some(50));
        let (last, total) =
            thread_usage(&json!({"last": {"inputTokens": 1}, "modelContextWindow": 0}));
        assert_eq!(last.unwrap().context_window, None);
        assert_eq!(total, None);
    }

    #[test]
    fn enabled_skills_insert_codex_mentions() {
        let result = json!({ "data": [{ "cwd": "/repo", "errors": [], "skills": [
            { "name": "pdf:pdf", "path": "/a/pdf/SKILL.md", "enabled": true,
              "description": "Long text", "interface": { "shortDescription": "Read PDFs\nmore" } },
            { "name": "review", "path": "/repo/.agents/skills/review/SKILL.md", "enabled": true, "scope": "repo",
              "description": "Review code" },
            { "name": "review", "path": "/home/.codex/skills/review/SKILL.md", "enabled": true,
              "description": "" },
            { "name": "off", "path": "/a/off/SKILL.md", "enabled": false, "description": "x" },
            { "name": "has space", "path": "/a/s/SKILL.md", "enabled": true, "description": "x" },
            { "name": "Path", "path": "/a/p/SKILL.md", "enabled": true, "description": "x" },
            { "name": "pdf:pdf", "path": "/a/pdf/SKILL.md", "enabled": true, "description": "dup" },
            { "name": "review", "path": "/odd (x)/SKILL.md", "enabled": true, "description": "x" },
            { "name": "paren", "path": "/a (b)/SKILL.md", "enabled": true, "description": "x" },
        ]}]});
        let targets = skill_mentions(&result);
        let inserts: Vec<_> = targets
            .iter()
            .map(|target| target.insert.as_str())
            .collect();
        assert_eq!(
            inserts,
            [
                "$pdf:pdf",
                "[$review](/repo/.agents/skills/review/SKILL.md)",
                "[$review](/home/.codex/skills/review/SKILL.md)",
                "$paren",
            ]
        );
        assert_eq!(targets[0].description.as_deref(), Some("Read PDFs"));
        assert_eq!(
            targets[1].description.as_deref(),
            Some("repo · /repo/.agents/skills/review")
        );
        assert_eq!(
            targets[2].description.as_deref(),
            Some("/home/.codex/skills/review")
        );
        assert!(targets
            .iter()
            .all(|target| target.kind == MentionKind::Skill));
    }

    #[test]
    fn file_hints_stay_in_the_text() {
        let input = input(vec![
            ContentBlock::Text {
                text: "Read @skills/x/SKILL.md".into(),
            },
            ContentBlock::File {
                path: "skills/x/SKILL.md".into(),
                name: None,
            },
        ])
        .unwrap();
        assert_eq!(
            input,
            json!([{ "type": "text", "text": "Read @skills/x/SKILL.md", "text_elements": [] }])
        );
    }
    #[test]
    fn downgrades_startup_config_notices_to_info_only() {
        let level = |method: &str, text: &str| match notification_notice(
            method,
            &json!({ "message": text }),
        ) {
            Some(ItemKind::Notice { level, .. }) => level,
            other => panic!("unexpected notice for {method}: {other:?}"),
        };

        assert_eq!(
            level(
                "warning",
                "Codex is ignoring 1 unrecognized configuration setting."
            ),
            NoticeLevel::Info
        );
        assert_eq!(
            level(
                "warning",
                "Under-development features enabled: async_compaction."
            ),
            NoticeLevel::Info
        );
        assert_eq!(
            level("configWarning", "Deprecated setting"),
            NoticeLevel::Info
        );
        assert_eq!(level("deprecationNotice", "Old flag"), NoticeLevel::Info);
        assert_eq!(
            level(
                "warning",
                "Codex compacted the conversation to stay within the context window."
            ),
            NoticeLevel::Warning
        );
        assert_eq!(
            level("guardianWarning", "Blocked shell action"),
            NoticeLevel::Warning
        );
    }

    #[test]
    fn maps_modern_thread_items_array_commands_and_file_uris() {
        let cmd = thread_item(
            &json!({
                "id": "cmd-1",
                "type": "commandExecution",
                "command": ["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "-Command", "git status"],
                "cwd": "file:///D:/Dev/Projects/verre",
                "aggregatedOutput": "clean",
                "exitCode": 0,
                "status": "completed",
                "completedAtMs": 2000
            }),
            Some("turn-1"),
            Some(1000),
        )
        .unwrap();
        assert_eq!(cmd.ts, Some(1000));
        let ItemKind::ToolCall(tool) = cmd.kind else {
            panic!("expected commandExecution tool call");
        };
        assert_eq!(tool.kind, ToolKind::Execute);
        assert_eq!(
            tool.title,
            "\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -Command \"git status\""
        );
        assert_eq!(tool.input.as_ref().unwrap()["completedAtMs"], json!(2000));
        assert!(matches!(
            tool.content.first(),
            Some(ToolContent::Terminal { cwd: Some(cwd), .. })
                if cwd == if cfg!(windows) { r"D:\Dev\Projects\verre" } else { "D:/Dev/Projects/verre" }
        ));

        let user = thread_item(
            &json!({
                "id": "user-1",
                "type": "userMessage",
                "content": [
                    {"type": "text", "text": "Look"},
                    {"type": "image", "image_url": "data:image/png;base64,AAAA"},
                    {"type": "local_image", "path": "file:///C:/tmp/a%20b.png"}
                ]
            }),
            Some("turn-1"),
            None,
        )
        .unwrap();
        let ItemKind::UserMessage { content } = user.kind else {
            panic!("expected user message");
        };
        assert_eq!(content.len(), 3);
        assert!(matches!(
            &content[1],
            ContentBlock::Image {
                mime_type,
                data: Some(data),
                uri: None,
            } if mime_type == "image/png" && data == "AAAA"
        ));
        assert!(matches!(
            &content[2],
            ContentBlock::Image {
                uri: Some(uri),
                ..
            } if uri == if cfg!(windows) { r"C:\tmp\a b.png" } else { "C:/tmp/a b.png" }
        ));

        let sleep = thread_item(
            &json!({"id": "sleep-1", "type": "sleep", "durationMs": 45000}),
            None,
            None,
        )
        .unwrap();
        assert!(matches!(
            sleep.kind,
            ItemKind::ToolCall(ToolCall { title, .. }) if title == "Wait 45s"
        ));

        let image_gen = thread_item(
            &json!({
                "id": "img-1",
                "type": "imageGeneration",
                "status": "completed",
                "revisedPrompt": "Diagram",
                "result": "HUGE_BASE64_PAYLOAD",
                "savedPath": "file:///C:/tmp/out.png",
                "failure": null
            }),
            None,
            None,
        )
        .unwrap();
        let ItemKind::ToolCall(tool) = image_gen.kind else {
            panic!("expected imageGeneration tool call");
        };
        assert_eq!(tool.title, "Generate image");
        assert_eq!(tool.output, None);
        assert_eq!(tool.locations.len(), 1);
        assert_eq!(
            tool.locations[0].path,
            if cfg!(windows) {
                r"C:\tmp\out.png"
            } else {
                "C:/tmp/out.png"
            }
        );

        let search = thread_item(
            &json!({
                "id": "ws-1",
                "type": "webSearch",
                "query": "",
                "action": {"type": "openPage", "url": "https://example.test/docs"},
                "results": [{"title": "Docs"}]
            }),
            None,
            None,
        )
        .unwrap();
        let ItemKind::ToolCall(tool) = search.kind else {
            panic!("expected webSearch tool call");
        };
        assert_eq!(tool.kind, ToolKind::Search);
        assert_eq!(tool.title, "https://example.test/docs");
        assert!(tool.output.is_some());

        let func = thread_item(
            &json!({
                "id": "fn-1",
                "type": "functionCallOutput",
                "namespace": "custom",
                "name": "lookup",
                "output": "ok"
            }),
            None,
            None,
        )
        .unwrap();
        let ItemKind::ToolCall(tool) = func.kind else {
            panic!("expected functionCallOutput tool call");
        };
        assert_eq!(tool.title, "custom: lookup");
        assert_eq!(tool.output, Some(json!("ok")));
    }
}
