use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, BufRead, Write},
    path::Path,
    time::Duration,
};

use serde_json::{json, Value};
use tokio::sync::mpsc::{self, unbounded_channel, UnboundedReceiver};
use verre_agent_api::{process::SpawnSpec, Agent, SendGate, SessionEvent, StartRequest};
use verre_agent_claude::ClaudeAgent;
use verre_proto::{
    rpc::ErrorCode, ContentBlock, ItemKind, NoticeLevel, RawDirection, RequestResolution,
    SideAnswer, StopReason, ThreadSource, ThreadStatus, ToolContent, ToolKind, ToolStatus,
};

const PROMPT: &str = "  Original prompt: \"你好\"\r\n\n  ";
const ID: &str = "00c02626-cafe-4abc-baba-000010000019";
const ASSISTANT_ID: &str = "811be3aa-d4ae-4457-b2f1-304fb4114dbd";
const PROBE_ARGS: &[&str] = &[
    "--no-session-persistence",
    "--settings",
    r#"{"disableAllHooks":true}"#,
];
const PREFIX: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--permission-prompts",
    "host",
    "--permission-prompt-tool=stdio",
    "--allow-dangerously-skip-permissions",
    "--include-hook-events",
    "--replay-user-messages",
    "--forward-subagent-text",
];

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.first().is_some_and(|arg| arg == "-p") {
        fake(&args);
    } else if !args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--ignored" | "--list"))
    {
        env::remove_var("CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test());
    }
}

async fn test() {
    let temp = tempfile::tempdir().unwrap();
    let mut spec = SpawnSpec::new(env::current_exe().unwrap());
    spec.env.insert(
        "ANTHROPIC_BASE_URL".into(),
        "https://user:fake@gateway.example:8443/v1?key=fake".into(),
    );
    let agent = ClaudeAgent::from_spec(Some(spec), temp.path());
    let starter = agent
        .options(Some(temp.path()), &BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(starter.options[0].choices[0].value, "haiku");
    let offered: Vec<_> = starter
        .commands
        .iter()
        .map(|command| (command.name.as_str(), command.leaves_thread.is_some()))
        .collect();
    assert_eq!(
        offered,
        [
            ("help", false),
            ("clear", true),
            ("reset", true),
            ("new", true)
        ]
    );
    let selected = BTreeMap::from([("model".into(), "haiku".into())]);
    let options = agent
        .options(Some(temp.path()), &selected)
        .await
        .unwrap()
        .options;
    assert!(options
        .iter()
        .any(|option| option.id == "effort" && option.current_value == "low"));
    assert!(options.iter().any(|option| option.id == "mode"
        && option.current_value == "default"
        && option
            .choices
            .iter()
            .any(|choice| choice.value == "default")));
    let info = agent.info().await;
    assert_eq!(info.auth.account.as_deref(), Some("Claude Pro"));
    assert_eq!(info.auth.provider.as_deref(), Some("Vertex AI"));
    assert_eq!(
        info.auth.endpoint.as_deref(),
        Some("https://gateway.example:8443")
    );
    assert_eq!(info.version.as_deref(), Some("test-version"));
    assert!(info.capabilities.mid_turn_input);
    assert!(info.capabilities.history_edit.rewind_files);
    assert!(info.capabilities.history_edit.preview_rewind_files);
    assert!(info.capabilities.history_edit.rollback_conversation);
    assert!(info.capabilities.side_question);
    assert!(info.capabilities.session_management.auto_title);
    assert!(info.capabilities.session_management.rename);

    let mut unauthed = SpawnSpec::new(env::current_exe().unwrap());
    unauthed
        .env
        .insert("FAKE_CLAUDE_MODE".into(), "auth_required".into());
    let unauthed_info = ClaudeAgent::from_spec(Some(unauthed), temp.path())
        .info()
        .await;
    assert_eq!(unauthed_info.auth.state, verre_proto::AuthState::Required);
    assert!(unauthed_info.installed);
    assert_eq!(unauthed_info.error, None);

    let mut slow = SpawnSpec::new(env::current_exe().unwrap());
    slow.env
        .insert("FAKE_CLAUDE_MODE".into(), "slow_hook".into());
    let slow = ClaudeAgent::from_spec(Some(slow), temp.path());
    slow.options(Some(temp.path()), &BTreeMap::new())
        .await
        .expect("reading options must not wait for the user's hooks");
    let gate = SendGate::default();
    let (sink, _events) = mpsc::unbounded_channel();
    let request = StartRequest {
        cwd: temp.path().into(),
        content: vec![ContentBlock::Text { text: "Hi".into() }],
        options: BTreeMap::new(),
        gate: gate.clone(),
    };
    let (started, cancelled) = tokio::join!(slow.start(request, sink), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        gate.cancel()
    });
    assert!(cancelled);
    assert_eq!(started.err().unwrap().code, ErrorCode::Cancelled);

    let mut crashing = SpawnSpec::new(env::current_exe().unwrap());
    crashing
        .env
        .insert("FAKE_CLAUDE_MODE".into(), "crash_stderr".into());
    let crashing_info = ClaudeAgent::from_spec(Some(crashing), temp.path())
        .info()
        .await;
    assert!(
        crashing_info
            .error
            .as_deref()
            .is_some_and(|msg| msg.contains("unknown option --bad-flag")),
        "expected stderr in error, got {:?}",
        crashing_info.error
    );

    let (sink, mut receiver) = unbounded_channel();
    let session = agent
        .start(
            StartRequest {
                cwd: temp.path().to_path_buf(),
                content: vec![
                    text(PROMPT),
                    ContentBlock::File {
                        path: "file.rs".into(),
                        name: None,
                    },
                ],
                options: BTreeMap::new(),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    let mut streaming = Vec::new();
    let mut reasoning = Vec::new();
    let mut prompt_id = None;
    let mut final_id = None;
    let mut completed = false;
    let mut notified = false;
    let mut resolved = false;
    let mut shell = Vec::new();
    for step in ["always", "questions", "plan"] {
        loop {
            match next(&mut receiver).await {
                SessionEvent::TextDelta { item_id, delta } => streaming.push((item_id, delta)),
                SessionEvent::Item(item) => match item.kind {
                    ItemKind::UserMessage { content } => {
                        if content.first() == Some(&text(PROMPT)) {
                            prompt_id = Some(item.id);
                        } else {
                            assert_eq!(content, vec![text("fold this turn")]);
                        }
                    }
                    ItemKind::Reasoning { text, streaming } => {
                        reasoning.push((item.id, text, streaming));
                    }
                    ItemKind::AgentMessage {
                        text,
                        streaming: false,
                    } if text == "hello" => final_id = Some(item.id),
                    ItemKind::ToolCall(call)
                        if call.kind == ToolKind::Agent && call.status == ToolStatus::Completed =>
                    {
                        assert_eq!(
                            call.output.unwrap()["subagentItems"][0]["kind"]["text"],
                            "child text"
                        );
                        completed = true;
                    }
                    ItemKind::ToolCall(call) if call.call_id == "foreground" => {
                        assert_ne!(call.status, ToolStatus::Failed);
                    }
                    ItemKind::ToolCall(call) if call.call_id == "shell" => {
                        shell.push((call.status, call.content));
                    }
                    ItemKind::Notice {
                        level: NoticeLevel::Warning,
                        text,
                        ..
                    } => {
                        assert_eq!(item.id, "task:shell-task:failed");
                        assert_eq!(
                            text,
                            "Background task failed: Command failed with exit code 3"
                        );
                    }
                    ItemKind::Notice {
                        level: NoticeLevel::Info,
                        text,
                        ..
                    } if text == "Background task completed: Child finished" => {
                        assert!(prompt_id.is_some());
                        assert_eq!(item.turn_id, prompt_id);
                        notified = true;
                    }
                    ItemKind::Request(request)
                        if request.request_id == step && request.resolution.is_none() =>
                    {
                        break
                    }
                    ItemKind::Request(request) if request.resolution.is_some() => resolved = true,
                    _ => {}
                },
                _ => {}
            }
        }
        let resolution = match step {
            "always" => RequestResolution::Selected {
                option_id: "always".into(),
            },
            "questions" => RequestResolution::Answered {
                answers: BTreeMap::from([("Which?".into(), vec!["A".into(), "B".into()])]),
            },
            _ => RequestResolution::Selected {
                option_id: "deny".into(),
            },
        };
        if step == "always" {
            assert_eq!(
                session.side_question("What now?", &[]).await.unwrap(),
                "Side answer"
            );
            let checkpoint = prompt_id.as_deref().unwrap();
            assert_eq!(
                session
                    .rewind_files(checkpoint, true)
                    .await
                    .unwrap_err()
                    .code,
                ErrorCode::Busy
            );
        }
        if step == "plan" {
            session.send(vec![text("fold this turn")]).await.unwrap();
        }
        session.respond(step, resolution).await.unwrap();
    }
    assert_eq!(
        streaming,
        vec![
            ("message:0".into(), "ing".into()),
            ("message:1".into(), "hello".into())
        ]
    );
    assert_eq!(final_id.as_deref(), Some("message:1"));
    let mut limits = Vec::new();
    loop {
        match next(&mut receiver).await {
            SessionEvent::Item(item) => match item.kind {
                ItemKind::Reasoning { text, streaming } => {
                    reasoning.push((item.id, text, streaming));
                }
                ItemKind::Request(request) if request.resolution.is_some() => resolved = true,
                ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn,
                    duration_ms: Some(123),
                    usage: Some(usage),
                    run,
                } => {
                    assert_eq!(run.model.as_deref(), Some("claude-opus-5-6"));
                    assert_eq!(run.effort.as_deref(), Some("high"));
                    assert_eq!(run.thinking_ms, Some(80));
                    assert_eq!(usage.input, Some(7));
                    assert_eq!(item.turn_id.as_deref(), Some(ASSISTANT_ID));
                    assert_eq!(item.id, format!("turn:{ASSISTANT_ID}"));
                    break;
                }
                _ => {}
            },
            SessionEvent::Usage(usage)
                if usage.last_turn.is_none() && !usage.rate_limits.is_empty() =>
            {
                let limit = &usage.rate_limits[0];
                assert_eq!(limit.label, "five_hour");
                assert_eq!(limit.resets_at, Some(1_795_392_000_000));
                limits.push(limit.used_percent);
            }
            _ => {}
        }
    }
    assert_eq!(
        reasoning,
        [
            ("message:0".into(), "think".into(), true),
            ("message:0".into(), "thinking".into(), false),
        ]
    );
    assert_eq!(limits, [75.0, 0.0, 100.0, 100.0]);
    assert!(completed && notified && resolved);
    let terminal = |exit_code| ToolContent::Terminal {
        command: Some("exit 3".into()),
        cwd: None,
        output: "Command running in background with ID: shell-task.".into(),
        exit_code,
    };
    assert_eq!(
        shell,
        [
            (ToolStatus::InProgress, Vec::new()),
            (ToolStatus::InProgress, vec![terminal(None)]),
            (ToolStatus::Failed, vec![terminal(Some(3))]),
        ]
    );
    assert_eq!(
        next(&mut receiver).await,
        SessionEvent::TurnConfirmed {
            end_item_id: format!("turn:{ASSISTANT_ID}"),
        }
    );
    assert_eq!(
        next(&mut receiver).await,
        SessionEvent::Status(ThreadStatus::Idle)
    );
    assert_eq!(
        session
            .rewind_files("invalid", true)
            .await
            .unwrap_err()
            .code,
        ErrorCode::BadRequest
    );
    let checkpoint = prompt_id.as_deref().unwrap();
    let preview = session.rewind_files(checkpoint, true).await.unwrap();
    assert!(preview.can_rewind && preview.dry_run);
    assert_eq!(preview.files_changed, ["file.rs"]);
    assert_eq!(preview.insertions, Some(2));
    assert_eq!(preview.deletions, Some(1));
    assert!(preview.error.is_none() && preview.skipped_links == 0);
    let applied = session.rewind_files(checkpoint, false).await.unwrap();
    assert!(applied.can_rewind && !applied.dry_run);
    assert!(applied.files_changed.is_empty());
    assert_eq!(applied.skipped_links, 1);
    assert_eq!(applied.insertions, None);
    let unavailable = session.rewind_files(ID, true).await.unwrap();
    assert!(!unavailable.can_rewind && unavailable.dry_run);
    assert_eq!(unavailable.error.as_deref(), Some("No checkpoint"));
    assert!(unavailable.files_changed.is_empty());
    let earlier = SideAnswer {
        id: "side".into(),
        ts: 0,
        question: "What now?".into(),
        answer: "Side answer".into(),
    };
    assert_eq!(
        session
            .side_question("And then?", &[earlier])
            .await
            .unwrap(),
        "Side answer"
    );
    assert_eq!(
        session
            .side_question("no answer", &[])
            .await
            .unwrap_err()
            .code,
        ErrorCode::Internal
    );
    assert!(session
        .set_option("model", "haiku")
        .await
        .unwrap()
        .iter()
        .any(|option| option.current_value == "haiku"));
    session.set_option("mode", "plan").await.unwrap();
    session.send(vec![text("interrupt me")]).await.unwrap();
    session.interrupt().await.unwrap();
    let mut cumulative = None;
    loop {
        match next(&mut receiver).await {
            SessionEvent::Usage(usage) => cumulative = usage.total,
            SessionEvent::Item(item) => {
                if let ItemKind::TurnEnd {
                    stop_reason: StopReason::Cancelled,
                    usage,
                    ..
                } = item.kind
                {
                    assert_eq!(usage.unwrap().input, Some(8));
                    assert!(item.id.starts_with("turn:") && item.turn_id.is_some());
                    break;
                }
            }
            _ => {}
        }
    }
    let cumulative = cumulative.unwrap();
    assert_eq!(cumulative.input, Some(22));
    assert_eq!(cumulative.reasoning, Some(2));
    let log = session.wire_log().snapshot();
    let spawn: Value = serde_json::from_str(
        &log.iter()
            .find(|entry| entry.direction == RawDirection::Spawn)
            .unwrap()
            .text,
    )
    .unwrap();
    let mut expected = PREFIX.to_vec();
    expected.extend(["--session-id", session.native_id()]);
    assert_eq!(spawn["args"], json!(expected));
    assert_eq!(
        spawn["env"],
        json!({
            "ANTHROPIC_BASE_URL": "<redacted>",
            "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING": "<redacted>",
            "CLAUDE_CODE_ENTRYPOINT": "<redacted>"
        })
    );
    let sent: Vec<Value> = log
        .iter()
        .filter(|entry| entry.direction == RawDirection::Sent)
        .map(|entry| serde_json::from_str(&entry.text).unwrap())
        .collect();
    assert_eq!(sent[0]["request"], json!({"subtype":"initialize"}));
    assert_eq!(sent[1]["request"], json!({"subtype":"get_settings"}));
    assert_eq!(
        sent[2]["message"],
        json!({"role":"user","content":[{"type":"text","text":PROMPT}]})
    );
    assert!(!agent.has_native_name(session.native_id()).await.unwrap());
    let suggested = agent
        .suggest_title(
            session.native_id(),
            "G:\\folder\\path\nTranscribe all audio",
        )
        .await
        .unwrap();
    assert_eq!(suggested, "Audio Batch Transcription");
    agent
        .rename(session.native_id(), None, &suggested)
        .await
        .unwrap();
    assert!(agent.has_native_name(session.native_id()).await.unwrap());
    let recorded = session.wire_log().snapshot().len();
    for command in ["/clear", "/new release notes"] {
        let refused = session.send(vec![text(command)]).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::BadRequest);
        assert!(refused.message.contains("Start a new thread"));
    }
    assert_eq!(session.wire_log().snapshot().len(), recorded);
    session.detach().await;
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);

    let project = temp.path().join("encoded-project");
    let original = temp.path().join("original-cwd");
    fs::create_dir_all(&original).unwrap();
    let side = project.join(ID).join("subagents");
    fs::create_dir_all(&side).unwrap();
    let rows = [
        json!({"type":"user","uuid":"history-user","sessionId":ID,"cwd":original,"entrypoint":"sdk-cli","timestamp":"2026-11-23T00:00:00.100Z","message":{"content":"Initial title"}}),
        json!({"type":"summary","summary":"Generated summary"}),
        json!({"type":"custom-title","customTitle":"Own Title"}),
        json!({"type":"assistant","uuid":ASSISTANT_ID,"message":{"id":"history-api","model":"haiku","usage":{"input_tokens":75000},"content":[{"type":"tool_use","id":"call","name":"Agent","input":{}}]}}),
        json!({"type":"user","uuid":"history-result","message":{"content":[{"type":"tool_result","tool_use_id":"call","content":"done"}]},"toolUseResult":{"agentId":"child"}}),
        json!({"type":"assistant","uuid":"history-inline","isSidechain":true,"agentId":"child","message":{"content":[{"type":"text","text":"inline"}]}}),
        json!({"type":"system","subtype":"compact_boundary","uuid":"compact"}),
    ];
    let content = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let log_path = project.join(format!("{ID}.jsonl"));
    fs::write(&log_path, format!("{content}\n{{\"type\":\"user\"")).unwrap();
    fs::write(side.join("agent-child.jsonl"), rows[5].to_string()
        + "\n"
        + &json!({"type":"assistant","uuid":"history-child","isSidechain":true,"message":{"content":[{"type":"thinking","thinking":"child thoughts"}]}}).to_string()).unwrap();
    fs::write(
        side.join("agent-child.meta.json"),
        r#"{"toolUseId":"call"}"#,
    )
    .unwrap();
    let list = agent.list(None).await.unwrap();
    assert_eq!(list.sessions.len(), 1);
    let record = &list.sessions[0];
    assert_eq!(record.title, "Own Title");
    assert!(agent.has_native_name(ID).await.unwrap());
    assert_eq!(record.preview.as_deref(), Some("Initial title"));
    assert_eq!(record.origin.as_deref(), Some("sdk-cli"));
    assert_eq!(record.source, ThreadSource::Exec);
    assert_eq!(record.cwd.as_deref(), Some(original.as_path()));
    assert_eq!(record.created_at, Some(1_795_392_000_100));
    let history = agent.read(ID, None).await.unwrap();
    assert_eq!(history.items.len(), 4);
    let anchor = history.items.last().unwrap();
    assert!(matches!(anchor.kind, ItemKind::TurnEnd { .. }));
    assert_eq!(anchor.turn_id.as_deref(), Some(ASSISTANT_ID));
    let ItemKind::ToolCall(call) = &history.items[1].kind else {
        panic!("missing Agent call")
    };
    assert_eq!(call.status, ToolStatus::Completed);
    let children = call.output.as_ref().unwrap()["subagentItems"]
        .as_array()
        .unwrap();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0]["kind"]["text"], "inline");
    assert_eq!(children[1]["kind"]["text"], "child thoughts");
    assert_eq!(
        fs::read_to_string(log_path).unwrap(),
        format!("{content}\n{{\"type\":\"user\"")
    );
    let (sink, _events) = unbounded_channel();
    assert!(agent.resume_option_at_launch("effort"));
    let resumed = agent
        .attach_with_options(
            ID,
            Some(temp.path()),
            BTreeMap::from([("effort".into(), "low".into())]),
            sink,
        )
        .await
        .unwrap();
    let log = resumed.wire_log().snapshot();
    let spawn: Value = serde_json::from_str(&log[0].text).unwrap();
    let mut expected = PREFIX.to_vec();
    expected.extend(["--resume", ID, "--effort", "low"]);
    assert_eq!(spawn["args"], json!(expected));
    assert_eq!(spawn["cwd"], json!(original));
    assert!(resumed
        .current_options()
        .unwrap()
        .iter()
        .any(|option| option.id == "mode" && option.current_value == "default"));
    assert!(resumed
        .set_option("mode", "bypassPermissions")
        .await
        .unwrap()
        .iter()
        .any(|option| option.id == "mode" && option.current_value == "bypassPermissions"));
    assert!(resumed
        .set_option("effort", "high")
        .await
        .unwrap()
        .iter()
        .any(|option| option.id == "effort" && option.current_value == "high"));
    assert_eq!(resumed.wire_log().snapshot()[0], log[0]);
    assert!(info.capabilities.fork.whole);
    assert!(info.capabilities.fork.at_turn);
    let (sink, _events) = unbounded_channel();
    assert!(agent
        .fork(ID, Some(temp.path()), Some("turn-1"), sink)
        .await
        .is_err());
    for turn_id in [None, anchor.turn_id.as_deref()] {
        let (sink, _events) = unbounded_channel();
        let forked = agent
            .fork(ID, Some(temp.path()), turn_id, sink)
            .await
            .unwrap();
        assert_ne!(forked.native_id(), ID);
        let log = forked.wire_log().snapshot();
        let spawn: Value = serde_json::from_str(&log[0].text).unwrap();
        let mut expected = PREFIX.to_vec();
        expected.extend(["--resume", ID, "--fork-session"]);
        if let Some(turn_id) = turn_id {
            expected.extend(["--resume-session-at", turn_id]);
        }
        expected.extend(["--session-id", forked.native_id()]);
        assert_eq!(spawn["args"], json!(expected));
        assert_eq!(spawn["cwd"], json!(original));
        forked.detach().await;
    }
    context_usage(temp.path()).await;
    incoming_turn(temp.path()).await;
    background_subagent_approval(temp.path()).await;
    rollback(&agent, temp.path(), &project).await;
    verre_entrypoint_history_and_native_fast_mode().await;
    bypass_wide_removal_timeout_and_streak(temp.path()).await;
    agent.shutdown().await;
    println!(
        "fake Claude passed: no injection, streaming, permissions, interrupt, history, resume, fork, rewind, side questions, env & fastMode"
    );
}

async fn bypass_wide_removal_timeout_and_streak(root: &Path) {
    let mut spec = SpawnSpec::new(env::current_exe().unwrap());
    spec.env
        .insert("FAKE_CLAUDE_MODE".into(), "wide_removal".into());
    let agent = ClaudeAgent::from_spec(Some(spec), root)
        .with_dangerous_rm_timeout(Duration::from_millis(120));
    let (sink, mut events) = unbounded_channel();
    let session = agent
        .start(
            StartRequest {
                cwd: root.into(),
                content: vec![text("clean up")],
                options: BTreeMap::from([("mode".into(), "bypassPermissions".into())]),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();

    // First three wide_removal prompts show a countdown and auto-deny on timeout; the fourth is
    // immediately auto-denied without entering AwaitingInput.
    let mut timed_out_ids = Vec::new();
    let mut saw_pending_with_expiry = Vec::new();
    let mut saw_pending_r4 = false;
    loop {
        if let SessionEvent::Item(item) = next(&mut events).await {
            match item.kind {
                ItemKind::Request(req) if req.resolution.is_none() => {
                    if req.request_id == "rm-4" {
                        saw_pending_r4 = true;
                    }
                    assert!(
                        req.expires_at.is_some(),
                        "expected countdown expires_at on {}",
                        req.request_id
                    );
                    saw_pending_with_expiry.push(req.request_id);
                }
                ItemKind::Request(req) if req.resolution == Some(RequestResolution::TimedOut) => {
                    assert_eq!(req.expires_at, None);
                    timed_out_ids.push(req.request_id);
                }
                ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn,
                    ..
                } => break,
                _ => {}
            }
        }
    }
    assert_eq!(saw_pending_with_expiry, ["rm-1", "rm-2", "rm-3"]);
    assert!(
        !saw_pending_r4,
        "4th wide_removal must auto-deny immediately"
    );
    assert_eq!(timed_out_ids, ["rm-1", "rm-2", "rm-3", "rm-4"]);

    // Sending a new user message resets the unattended timeout streak, so rm-5 gets a countdown
    // again and can be manually allowed before it expires.
    session.send(vec![text("try again")]).await.unwrap();
    let mut answered = false;
    loop {
        if let SessionEvent::Item(item) = next(&mut events).await {
            match item.kind {
                ItemKind::Request(req) if req.request_id == "rm-5" && req.resolution.is_none() => {
                    assert!(req.expires_at.is_some());
                    session
                        .respond(
                            "rm-5",
                            RequestResolution::Selected {
                                option_id: "allow".into(),
                            },
                        )
                        .await
                        .unwrap();
                    answered = true;
                }
                ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn,
                    ..
                } => break,
                _ => {}
            }
        }
    }
    assert!(answered);
    session.detach().await;
    agent.shutdown().await;

    // CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT=1 disables the auto-deny countdown.
    let mut disabled_spec = SpawnSpec::new(env::current_exe().unwrap());
    disabled_spec
        .env
        .insert("FAKE_CLAUDE_MODE".into(), "wide_removal".into());
    disabled_spec.env.insert(
        "CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT".into(),
        "1".into(),
    );
    let disabled = ClaudeAgent::from_spec(Some(disabled_spec), root)
        .with_dangerous_rm_timeout(Duration::from_millis(50));
    let (sink, mut events) = unbounded_channel();
    let session = disabled
        .start(
            StartRequest {
                cwd: root.into(),
                content: vec![text("clean up")],
                options: BTreeMap::from([("mode".into(), "bypassPermissions".into())]),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    loop {
        if let SessionEvent::Item(item) = next(&mut events).await {
            if let ItemKind::Request(req) = item.kind {
                assert_eq!(req.request_id, "rm-1");
                assert_eq!(req.expires_at, None);
                tokio::time::sleep(Duration::from_millis(90)).await;
                session
                    .respond(
                        "rm-1",
                        RequestResolution::Selected {
                            option_id: "deny".into(),
                        },
                    )
                    .await
                    .unwrap();
                break;
            }
        }
    }
    session.detach().await;
    disabled.shutdown().await;
}

async fn background_subagent_approval(root: &Path) {
    let mut spec = SpawnSpec::new(env::current_exe().unwrap());
    spec.env
        .insert("FAKE_CLAUDE_MODE".into(), "background_subagent".into());
    let agent = ClaudeAgent::from_spec(Some(spec), root);
    let (sink, mut events) = unbounded_channel();
    let session = agent
        .start(
            StartRequest {
                cwd: root.into(),
                content: vec![text("delegate")],
                options: BTreeMap::new(),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();

    let mut resolutions = BTreeMap::new();
    let mut ended = false;
    loop {
        match next(&mut events).await {
            SessionEvent::Item(item) => match item.kind {
                ItemKind::Request(request) => {
                    resolutions.insert(request.request_id, request.resolution);
                }
                ItemKind::TurnEnd { .. } => ended = true,
                _ => {}
            },
            SessionEvent::Status(status) if ended => {
                assert_eq!(status, ThreadStatus::AwaitingInput);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        resolutions,
        BTreeMap::from([
            ("main".into(), Some(RequestResolution::Cancelled)),
            ("subagent".into(), None),
            ("withdrawn".into(), None),
        ])
    );

    session
        .respond(
            "subagent",
            RequestResolution::Selected {
                option_id: "allow".into(),
            },
        )
        .await
        .unwrap();
    loop {
        match next(&mut events).await {
            SessionEvent::Item(item) => {
                if let ItemKind::Request(request) = item.kind {
                    resolutions.insert(request.request_id, request.resolution);
                }
            }
            SessionEvent::Status(ThreadStatus::Idle) => break,
            _ => {}
        }
    }
    assert_eq!(
        resolutions["withdrawn"],
        Some(RequestResolution::Cancelled),
        "Claude withdraws the request it no longer needs"
    );
    session.detach().await;
    agent.shutdown().await;
}

async fn incoming_turn(root: &Path) {
    let mut spec = SpawnSpec::new(env::current_exe().unwrap());
    spec.env.insert("FAKE_CLAUDE_MODE".into(), "peer".into());
    let agent = ClaudeAgent::from_spec(Some(spec), root);
    let (sink, mut events) = unbounded_channel();
    let session = agent.attach(ID, Some(root), sink).await.unwrap();
    let mut statuses = Vec::new();
    loop {
        match next(&mut events).await {
            SessionEvent::Status(status) => statuses.push(status),
            SessionEvent::Item(item) if matches!(item.kind, ItemKind::UserMessage { .. }) => {
                panic!("A peer replay must not create a local prompt");
            }
            SessionEvent::Model(Some(model)) if model == "before-request" => {
                assert!(statuses.is_empty())
            }
            SessionEvent::Model(Some(model)) if model == "before-reply" => break,
            _ => {}
        }
    }
    assert_eq!(statuses, [ThreadStatus::Running]);
    assert_eq!(
        session.set_option("effort", "low").await.unwrap_err().code,
        ErrorCode::Busy
    );
    session.interrupt().await.unwrap();
    let mut cancelled = false;
    loop {
        match next(&mut events).await {
            SessionEvent::Item(item) => {
                if let ItemKind::TurnEnd { stop_reason, .. } = item.kind {
                    assert_eq!(stop_reason, StopReason::Cancelled);
                    cancelled = true;
                }
            }
            SessionEvent::Status(status) => {
                assert_eq!(status, ThreadStatus::Idle);
                assert!(cancelled);
                break;
            }
            _ => {}
        }
    }
    session.detach().await;
}

async fn context_usage(root: &Path) {
    let mut spec = SpawnSpec::new(env::current_exe().unwrap());
    spec.env.insert("FAKE_CLAUDE_MODE".into(), "context".into());
    let agent = ClaudeAgent::from_spec(Some(spec), root);
    let history = agent.read(ID, None).await.unwrap();
    assert_eq!(history.usage.last_turn.unwrap().context_used, Some(75_000));
    let (sink, mut events) = unbounded_channel();
    let resumed = agent.attach(ID, Some(root), sink).await.unwrap();
    let live = next_context(&mut events, 80_000).await;
    assert_eq!(live.context_window, Some(250_000));
    resumed.set_option("model", "haiku").await.unwrap();
    next_context(&mut events, 19_000).await;
    let switched = next_context(&mut events, 20_000).await;
    assert_eq!(switched.context_window, Some(200_000));
    resumed.detach().await;

    let (sink, mut events) = unbounded_channel();
    let session = agent
        .start(
            StartRequest {
                cwd: root.into(),
                content: vec![text("ping")],
                options: BTreeMap::new(),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    let delta = next_context(&mut events, 55).await;
    assert_eq!(delta.input, Some(52));
    let summary = next_context(&mut events, 80_000).await;
    assert_eq!(summary.context_window, Some(250_000));
    assert_eq!(summary.input, Some(900));
    session.detach().await;

    let (sink, mut events) = unbounded_channel();
    let fork = agent.fork(ID, Some(root), None, sink).await.unwrap();
    let initial = next_context(&mut events, 80_000).await;
    assert_eq!(initial.context_window, Some(250_000));
    fork.detach().await;
}

async fn next_context(
    events: &mut UnboundedReceiver<SessionEvent>,
    used: u64,
) -> verre_proto::TokenUsage {
    loop {
        if let SessionEvent::Usage(usage) = next(events).await {
            if let Some(last) = usage.last_turn {
                assert_ne!(
                    last.context_used,
                    Some(199_999),
                    "stale pre-compaction reply"
                );
                if last.context_used == Some(used) {
                    return last;
                }
            }
        }
    }
}

async fn verre_entrypoint_history_and_native_fast_mode() {
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join(".claude");
    let projects = config_dir.join("projects");
    let project = projects.join("encoded");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        config_dir.join("settings.json"),
        r#"{"fastMode":true,"env":{"CLAUDE_CODE_ENTRYPOINT":"from-settings","ANTHROPIC_BASE_URL":"https://proxy.example/v1"}}"#,
    )
    .unwrap();
    let verre_id = "00c02626-cafe-4abc-baba-000010000040";
    fs::write(
        project.join(format!("{verre_id}.jsonl")),
        format!(
            "{}\n",
            json!({"type":"user","uuid":"u1","sessionId":verre_id,"cwd":temp.path(),"entrypoint":"verre","timestamp":"2026-11-23T00:00:00.100Z","message":{"content":"From Verre"}})
        ),
    )
    .unwrap();

    let make_agent = |fast_case: &str| {
        let mut spec = SpawnSpec::new(env::current_exe().unwrap());
        spec.env
            .insert("FAKE_CLAUDE_MODE".into(), "native_fast_mode".into());
        spec.env
            .insert("FAKE_CLAUDE_FAST_CASE".into(), fast_case.into());
        ClaudeAgent::from_spec(Some(spec), &projects)
    };

    let agent = make_agent("user_enabled");

    // settings.json ANTHROPIC_BASE_URL is recognized by snapshot/info.
    let snap = agent.snapshot().unwrap();
    assert_eq!(snap.auth.endpoint.as_deref(), Some("https://proxy.example"));

    // entrypoint: "verre" maps to ThreadSource::Verre.
    let list = agent.list(None).await.unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].origin.as_deref(), Some("verre"));
    assert_eq!(list.sessions[0].source, ThreadSource::Verre);

    // M1: default model does not support fast mode; probe never sends apply_flag_settings,
    // yet selecting a fast-capable model reports effective speed = "fast".
    let default_probe = agent
        .options(Some(temp.path()), &BTreeMap::new())
        .await
        .unwrap();
    assert!(
        !default_probe.options.iter().any(|opt| opt.id == "speed"),
        "{default_probe:?}"
    );
    let opus_probe = agent
        .options(
            Some(temp.path()),
            &BTreeMap::from([("model".into(), "opus".into())]),
        )
        .await
        .unwrap();
    assert!(
        opus_probe
            .options
            .iter()
            .any(|opt| opt.id == "speed" && opt.current_value == "fast"),
        "{opus_probe:?}"
    );
    let standard_probe = agent
        .options(
            Some(temp.path()),
            &BTreeMap::from([
                ("model".into(), "opus".into()),
                ("speed".into(), "standard".into()),
            ]),
        )
        .await
        .unwrap();
    assert!(
        standard_probe
            .options
            .iter()
            .any(|opt| opt.id == "speed" && opt.current_value == "standard"),
        "{standard_probe:?}"
    );

    // Starting on opus with no explicit speed applies {"fastMode":true} and emits speed = "fast".
    let (sink, mut events) = unbounded_channel();
    let started = agent
        .start(
            StartRequest {
                cwd: temp.path().to_path_buf(),
                content: vec![text("ping")],
                options: BTreeMap::from([("model".into(), "opus".into())]),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    let SessionEvent::Options(started_opts) = next(&mut events).await else {
        panic!("expected options event");
    };
    assert!(
        started_opts
            .iter()
            .any(|opt| opt.id == "speed" && opt.current_value == "fast"),
        "{started_opts:?}"
    );
    assert!(started
        .wire_log()
        .snapshot()
        .iter()
        .any(|entry| entry.direction == RawDirection::Sent
            && entry.text.contains("\"apply_flag_settings\"")
            && entry.text.contains("\"fastMode\":true")));
    started.detach().await;

    // Starting on opus with explicit speed = "standard" applies {"fastMode":false}.
    let (sink, mut events) = unbounded_channel();
    let started_std = agent
        .start(
            StartRequest {
                cwd: temp.path().to_path_buf(),
                content: vec![text("ping")],
                options: BTreeMap::from([
                    ("model".into(), "opus".into()),
                    ("speed".into(), "standard".into()),
                ]),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    let SessionEvent::Options(std_opts) = next(&mut events).await else {
        panic!("expected options event");
    };
    assert!(
        std_opts
            .iter()
            .any(|opt| opt.id == "speed" && opt.current_value == "standard"),
        "{std_opts:?}"
    );
    assert!(started_std
        .wire_log()
        .snapshot()
        .iter()
        .any(|entry| entry.direction == RawDirection::Sent
            && entry.text.contains("\"apply_flag_settings\"")
            && entry.text.contains("\"fastMode\":false")));
    started_std.detach().await;

    // Resuming with saved explicit speed = "standard" preserves standard instead of opting in.
    let (sink, mut events) = unbounded_channel();
    let resumed = agent
        .attach_with_options(
            verre_id,
            Some(temp.path()),
            BTreeMap::from([
                ("model".into(), "opus".into()),
                ("speed".into(), "standard".into()),
            ]),
            sink,
        )
        .await
        .unwrap();
    let SessionEvent::Options(resume_opts) = next(&mut events).await else {
        panic!("expected options event");
    };
    assert!(
        resume_opts
            .iter()
            .any(|opt| opt.id == "speed" && opt.current_value == "standard"),
        "{resume_opts:?}"
    );
    assert!(resumed
        .wire_log()
        .snapshot()
        .iter()
        .any(|entry| entry.direction == RawDirection::Sent
            && entry.text.contains("\"apply_flag_settings\"")
            && entry.text.contains("\"fastMode\":false")));
    resumed.detach().await;
    agent.shutdown().await;

    // M3: project fastMode:false, fastModePerSessionOptIn:true, or project-only fastMode:true
    // must NOT trigger native fast-mode opt-in.
    for fast_case in ["project_disabled", "per_session_opt_in", "project_only"] {
        let blocked = make_agent(fast_case);
        let (sink, mut events) = unbounded_channel();
        let session = blocked
            .start(
                StartRequest {
                    cwd: temp.path().to_path_buf(),
                    content: vec![text("ping")],
                    options: BTreeMap::from([("model".into(), "opus".into())]),
                    gate: Default::default(),
                },
                sink,
            )
            .await
            .unwrap();
        let SessionEvent::Options(opts) = next(&mut events).await else {
            panic!("expected options event for {fast_case}");
        };
        assert!(
            opts.iter()
                .any(|opt| opt.id == "speed" && opt.current_value == "standard"),
            "{fast_case}: {opts:?}"
        );
        assert!(
            !session
                .wire_log()
                .snapshot()
                .iter()
                .any(|entry| entry.direction == RawDirection::Sent
                    && entry.text.contains("\"apply_flag_settings\"")),
            "{fast_case} unexpectedly sent apply_flag_settings"
        );
        session.detach().await;
        blocked.shutdown().await;
    }

    // m1: if apply_flag_settings fails during native opt-in, report standard and log the failure.
    let failing = make_agent("apply_fails");
    let (sink, mut events) = unbounded_channel();
    let session = failing
        .start(
            StartRequest {
                cwd: temp.path().to_path_buf(),
                content: vec![text("ping")],
                options: BTreeMap::from([("model".into(), "opus".into())]),
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    let SessionEvent::Options(opts) = next(&mut events).await else {
        panic!("expected options event");
    };
    assert!(
        opts.iter()
            .any(|opt| opt.id == "speed" && opt.current_value == "standard"),
        "{opts:?}"
    );
    assert!(session.wire_log().snapshot().iter().any(|entry| {
        entry.direction == RawDirection::Stderr && entry.text.contains("fastMode opt-in failed")
    }));
    session.detach().await;
    failing.shutdown().await;
}

const ROLLBACK_ID: &str = "00c02626-cafe-4abc-baba-000010000030";
const FIRST: &str = "00c02626-cafe-4abc-baba-000010000031";
const SECOND: &str = "00c02626-cafe-4abc-baba-000010000032";
const STOPPED: &str = "00c02626-cafe-4abc-baba-000010000033";
const UNSAVED: &str = "00c02626-cafe-4abc-baba-000010000034";

async fn rollback(agent: &ClaudeAgent, cwd: &Path, project: &Path) {
    let log = project.join(format!("{ROLLBACK_ID}.jsonl"));
    let rows = [
        json!({"type":"user","uuid":FIRST,"parentUuid":null,"cwd":cwd,"message":{"content":"First"}}),
        json!({"type":"assistant","uuid":"first-answer","parentUuid":FIRST,"message":{"content":[{"type":"text","text":"Answer"}]}}),
        json!({"type":"user","uuid":SECOND,"parentUuid":"first-answer","message":{"content":"Second"}}),
        json!({"type":"user","uuid":STOPPED,"parentUuid":SECOND,"message":{"content":"[Request interrupted by user]"}}),
        json!({"type":"user","uuid":"tool-result","parentUuid":STOPPED,"message":{"content":[{"type":"tool_result","tool_use_id":"call"}]}}),
    ];
    let content: String = rows.iter().map(|row| format!("{row}\n")).collect();
    fs::write(&log, &content).unwrap();
    for target in ["not-a-uuid", "00c02626-cafe-4abc-baba-00001000003f"] {
        let error = agent
            .rollback_conversation(ROLLBACK_ID, Some(cwd), target, SECOND)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::BadRequest, "{error}");
    }
    let error = agent
        .rollback_conversation(ROLLBACK_ID, Some(cwd), UNSAVED, SECOND)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal, "{error}");
    assert_eq!(fs::read_to_string(&log).unwrap(), content);
    let error = agent
        .rollback_conversation(ROLLBACK_ID, Some(cwd), FIRST, FIRST)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BadRequest, "{error}");
    assert_eq!(fs::read_to_string(&log).unwrap(), content);
    agent
        .rollback_conversation(ROLLBACK_ID, Some(cwd), SECOND, SECOND)
        .await
        .unwrap();
    let transcript = agent.read(ROLLBACK_ID, None).await.unwrap();
    assert_eq!(transcript.items.len(), 3, "{:?}", transcript.items);
    assert_eq!(transcript.items[0].id, FIRST);
}

async fn next(receiver: &mut UnboundedReceiver<SessionEvent>) -> SessionEvent {
    let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!matches!(event, SessionEvent::Closed { .. }), "{event:?}");
    event
}

fn fake_title(args: &[String]) {
    assert_eq!(env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("verre"));
    assert!(env::var_os("CLAUDECODE").is_none());
    assert!(args.iter().any(|arg| arg == "--no-session-persistence"));
    assert!(args.iter().any(|arg| arg == "--disable-slash-commands"));
    assert!(args
        .windows(2)
        .any(|pair| pair[0] == "--tools" && pair[1].is_empty()));
    assert!(args
        .windows(2)
        .any(|pair| pair[0] == "--permission-mode" && pair[1] == "dontAsk"));
    let settings_file = args
        .windows(2)
        .find_map(|pair| (pair[0] == "--settings").then(|| pair[1].clone()))
        .expect("--settings file");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(settings_file).unwrap()).unwrap();
    assert_eq!(settings, json!({"disableAllHooks": true}));
    // The fake agent sets a custom ANTHROPIC_BASE_URL, so --model haiku must be omitted.
    assert!(!args.iter().any(|arg| arg == "--model"), "{args:?}");
    let mut stdin = String::new();
    io::Read::read_to_string(&mut io::stdin().lock(), &mut stdin).unwrap();
    assert!(stdin.contains("Transcribe all audio"), "{stdin}");
    emit(
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "\"Audio Batch Transcription.\""}),
    );
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text { text: text.into() }
}

fn fake(args: &[String]) {
    if args
        .windows(2)
        .any(|pair| pair[0] == "--output-format" && pair[1] == "json")
    {
        fake_title(args);
        return;
    }
    assert_eq!(&args[..PREFIX.len()], PREFIX);
    assert!(matches!(
        args[PREFIX.len()].as_str(),
        "--session-id" | "--resume"
    ));
    let extra = &args[PREFIX.len() + 2..];
    assert!(
        extra.is_empty()
            || extra == ["--effort", "low"]
            || extra == ["--model", "opus"]
            || extra == ["--permission-mode", "bypassPermissions"]
            || extra == PROBE_ARGS
            || matches!(
                extra
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
                ["--fork-session", "--session-id", _]
                    | [
                        "--fork-session",
                        "--resume-session-at",
                        ASSISTANT_ID,
                        "--session-id",
                        _
                    ]
            ),
        "unexpected extra args: {extra:?}"
    );
    let mut first = true;
    let mut folded = None;
    let mut checkpoint = Value::Null;
    let mut marker = None;
    let mut switched = false;
    let mut compacted = false;
    let mode = env::var("FAKE_CLAUDE_MODE").ok();
    assert!(env::var_os("CLAUDECODE").is_none());
    if mode.as_deref() == Some("native_fast_mode") {
        assert_eq!(
            env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(),
            Ok("from-settings")
        );
    } else {
        assert_eq!(env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("verre"));
    }
    if args[PREFIX.len()] == "--resume" && mode.is_none() {
        assert_eq!(env::var("MCP_CONNECTION_NONBLOCKING").as_deref(), Ok("0"));
    }
    match mode.as_deref() {
        Some("crash_stderr") => {
            eprintln!("error: unknown option --bad-flag");
            std::process::exit(1);
        }
        Some("slow_hook") if !args.iter().any(|arg| arg.contains("disableAllHooks")) => {
            emit(
                json!({"type":"system","subtype":"hook_started","hook_id":"h1","hook_name":"SessionStart:startup","hook_event":"SessionStart"}),
            );
            for line in io::stdin().lock().lines() {
                let row: Value = serde_json::from_str(&line.unwrap()).unwrap();
                assert_ne!(row["type"], "user", "a cancelled message reached Claude");
            }
            return;
        }
        Some("auth_required") => {
            let line = io::stdin().lock().lines().next().unwrap().unwrap();
            let row: Value = serde_json::from_str(&line).unwrap();
            emit(json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": row["request_id"],
                    "error": "Not logged in · Please run /login"
                }
            }));
            return;
        }
        _ => {}
    }
    for line in io::stdin().lock().lines() {
        let row: Value = serde_json::from_str(&line.unwrap()).unwrap();
        match row["type"].as_str().unwrap() {
            "control_request" => {
                let req = &row["request"];
                let response = match req["subtype"].as_str().unwrap() {
                    "initialize" if mode.as_deref() == Some("context") => {
                        json!({"claude_code_version":"2.1.354", "commands":[], "models":[]})
                    }
                    "get_context_usage" if mode.as_deref() == Some("context") => {
                        assert_eq!(
                            req,
                            &json!({"subtype":"get_context_usage","detail":"summary"})
                        );
                        if switched && !compacted {
                            compacted = true;
                            emit(
                                json!({"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":19000}}),
                            );
                            json!({"model":"haiku","totalTokens":199999,"maxTokens":200000})
                        } else if switched {
                            json!({"model":"haiku","totalTokens":20000,"maxTokens":200000})
                        } else if first && args[PREFIX.len()] == "--session-id" {
                            json!({"model":"custom","totalTokens":5000,"maxTokens":250000})
                        } else {
                            json!({"model":"custom","totalTokens":80000,"maxTokens":250000,"autoCompactThreshold":220000})
                        }
                    }
                    "initialize" => {
                        assert_eq!(req, &json!({"subtype":"initialize"}));
                        if mode.as_deref() == Some("native_fast_mode") {
                            json!({
                                "models":[
                                    {"value":"default","displayName":"Default","supportsFastMode":false},
                                    {"value":"opus","displayName":"Opus","supportsFastMode":true}
                                ],
                                "commands":[],
                                "claude_code_version":"test-version",
                                "current_permission_mode":"default",
                                "fast_mode_state":"off",
                                "fast_mode_disabled_reason":"sdk_opt_in_required"
                            })
                        } else {
                            let initial_mode =
                                if extra == ["--permission-mode", "bypassPermissions"] {
                                    "bypassPermissions"
                                } else {
                                    "default"
                                };
                            json!({
                                "models":[
                                    {"value":"haiku","displayName":"Haiku","supportedEffortLevels":["low"],"defaultEffortLevel":"low"},
                                    {"value":"default","displayName":"Default","supportedEffortLevels":["low","high"],"defaultEffortLevel":"low"}
                                ],
                                "commands":[
                                    {"name":"help","description":"Help","argumentHint":""},
                                    {"name":"clear","description":"Start a new session","argumentHint":"[name]","aliases":["reset","new"]}
                                ],
                                "claude_code_version":"test-version","current_permission_mode":initial_mode,
                                "account":{"subscriptionType":"pro","apiProvider":"vertex"}
                            })
                        }
                    }
                    "get_settings" => match env::var("FAKE_CLAUDE_FAST_CASE").ok().as_deref() {
                        Some("project_disabled") => json!({
                            "effective":{"fastMode":false},
                            "sources":[
                                {"source":"userSettings","settings":{"fastMode":true}},
                                {"source":"projectSettings","settings":{"fastMode":false}}
                            ]
                        }),
                        Some("per_session_opt_in") => json!({
                            "effective":{"fastMode":true,"fastModePerSessionOptIn":true},
                            "sources":[
                                {"source":"userSettings","settings":{"fastMode":true,"fastModePerSessionOptIn":true}}
                            ]
                        }),
                        Some("project_only") => json!({
                            "effective":{"fastMode":true},
                            "sources":[
                                {"source":"projectSettings","settings":{"fastMode":true}}
                            ]
                        }),
                        _ => json!({
                            "effective":{"fastMode":true},
                            "applied":{"model":"claude-opus-5-6","effort":"high"},
                            "sources":[
                                {"source":"userSettings","settings":{"fastMode":true}}
                            ]
                        }),
                    },
                    "set_model" => {
                        assert_eq!(req["model"], "haiku");
                        switched = true;
                        json!({})
                    }
                    "set_permission_mode" => {
                        assert!(matches!(
                            req["mode"].as_str(),
                            Some("plan" | "bypassPermissions")
                        ));
                        json!({"mode":req["mode"]})
                    }
                    "apply_flag_settings" => {
                        if mode.as_deref() == Some("native_fast_mode") {
                            assert!(
                                !args.iter().any(|arg| arg == "--no-session-persistence"),
                                "probe must not send apply_flag_settings"
                            );
                            if env::var("FAKE_CLAUDE_FAST_CASE").ok().as_deref()
                                == Some("apply_fails")
                            {
                                emit(json!({
                                    "type": "control_response",
                                    "response": {
                                        "subtype": "error",
                                        "request_id": row["request_id"],
                                        "error": "Fast mode unavailable for account"
                                    }
                                }));
                                continue;
                            }
                            assert!(
                                req["settings"] == json!({"fastMode":true})
                                    || req["settings"] == json!({"fastMode":false}),
                                "unexpected fastMode settings: {}",
                                req["settings"]
                            );
                        } else {
                            assert_eq!(req["settings"], json!({"effortLevel":"high"}));
                        }
                        json!({})
                    }
                    "interrupt" => json!({}),
                    "rename_session" => {
                        assert_eq!(req["source"], "host");
                        let title = req["title"].as_str().unwrap().to_owned();
                        emit(
                            json!({"type":"system","subtype":"session_title_changed","title":title}),
                        );
                        json!({})
                    }
                    "side_question" => {
                        let mut expected =
                            json!({"subtype":"side_question","question":req["question"]});
                        if req["question"] == "And then?" {
                            expected["history"] =
                                json!([{"question":"What now?","response":"Side answer"}]);
                        }
                        assert_eq!(req, &expected);
                        if req["question"] == "no answer" {
                            json!({"response":null})
                        } else {
                            json!({"response":"Side answer","synthetic":false})
                        }
                    }
                    "rewind_conversation" => {
                        assert_eq!(args[PREFIX.len() + 1], ROLLBACK_ID);
                        let target = req["target_message_uuid"].as_str().unwrap();
                        let seen = &req["last_seen_user_message_uuid"];
                        if target == UNSAVED {
                            json!({"rewound":true,"prefillText":"Lost"})
                        } else if target != SECOND {
                            json!({"rewound":false,"error":"target not found","reason":"target_not_found"})
                        } else if seen == SECOND {
                            json!({"rewound":false,"error":"unseen later turn","reason":"unseen_later_turn"})
                        } else {
                            assert_eq!(seen, "tool-result");
                            marker = Some(
                                json!({"type":"last-prompt","leafUuid":"first-answer","explicit":true,"rewound":true,"cutUuid":SECOND}),
                            );
                            json!({"rewound":true,"prefillText":"Second"})
                        }
                    }
                    "rewind_files" => {
                        assert_eq!(
                            env::var("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING").as_deref(),
                            Ok("true")
                        );
                        let dry_run = req["dry_run"].as_bool().unwrap();
                        let id = &req["user_message_id"];
                        assert!(*id == checkpoint || *id == ID);
                        assert_eq!(
                            req,
                            &json!({"subtype": "rewind_files", "user_message_id": id, "dry_run": dry_run})
                        );
                        if *id == ID {
                            assert!(dry_run);
                            json!({"canRewind": false, "error": "No checkpoint"})
                        } else if dry_run {
                            json!({"canRewind": true, "filesChanged": ["file.rs"], "insertions": 2, "deletions": 1})
                        } else {
                            json!({"canRewind": true, "skippedLinks": 1})
                        }
                    }
                    _ => panic!("unexpected control request"),
                };
                emit(
                    json!({"type":"control_response","response":{"subtype":"success","request_id":row["request_id"],"response":response}}),
                );
                if mode.as_deref() == Some("peer") && req["subtype"] == "initialize" {
                    emit(
                        json!({"type":"system","subtype":"status","status":"requesting","parent_tool_use_id":"child"}),
                    );
                    emit(
                        json!({"type":"system","subtype":"status","status":"requesting","isSidechain":true}),
                    );
                    emit(json!({"type":"system","subtype":"status","status":"compacting"}));
                    emit(json!({"type":"system","subtype":"init","model":"before-request"}));
                    emit(json!({"type":"system","subtype":"status","status":"requesting"}));
                    emit(json!({"type":"system","subtype":"status","status":"requesting"}));
                    emit(
                        json!({"type":"user","isReplay":true,"origin":{"kind":"peer"},"message":{"role":"user","content":"Incoming"}}),
                    );
                    emit(json!({"type":"result","subtype":"success","parent_tool_use_id":"child"}));
                    emit(json!({"type":"system","subtype":"init","model":"before-reply"}));
                }
                if req["subtype"] == "interrupt" && mode.as_deref() == Some("peer") {
                    emit(json!({"type":"result","is_error":true,"uuid":"interrupted"}));
                } else if req["subtype"] == "interrupt" {
                    emit(
                        json!({"type":"user","uuid":"stop-marker","parent_tool_use_id":null,
                        "message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}),
                    );
                    emit(json!({
                        "type":"result","uuid":"interrupted","is_error":true,
                        "usage":{"input_tokens":8,"output_tokens":2},
                        "modelUsage":{
                            "primary":{"inputTokens":10,"outputTokens":6,"cacheReadInputTokens":4,"cacheCreationInputTokens":1},
                            "child":{"inputTokens":7,"outputTokens":3,"thinkingTokens":2}
                        }
                    }));
                }
            }
            "user" if mode.as_deref() == Some("context") => {
                first = false;
                emit(row);
                stream(
                    json!({"type":"message_start","message":{"id":"msg","model":"custom","usage":{"input_tokens":30}}}),
                );
                emit(
                    json!({"type":"assistant","message":{"id":"msg","model":"custom","usage":{"input_tokens":30}}}),
                );
                stream(
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                    "usage":{"input_tokens":12,"cache_read_input_tokens":40,"output_tokens":3}}),
                );
                stream(json!({"type":"message_stop"}));
                emit(
                    json!({"type":"result","subtype":"success","usage":{"input_tokens":900},
                    "modelUsage":{"custom":{"contextWindow":1000000,"inputTokens":900}}}),
                );
            }
            "user" if mode.as_deref() == Some("background_subagent") => {
                emit(row);
                permission("main", "Write", json!({"file_path":"main.rs"}), json!([]));
                for id in ["subagent", "withdrawn"] {
                    emit(json!({"type":"control_request","request_id":id,"request":{
                        "subtype":"can_use_tool","tool_name":"Write","tool_use_id":format!("{id}-call"),
                        "agent_id":"background-task","input":{"file_path":"child.rs"}
                    }}));
                }
                emit(json!({"type":"result","subtype":"success","uuid":"delegated"}));
            }
            "control_response" if mode.as_deref() == Some("background_subagent") => {
                assert_eq!(row["response"]["request_id"], "subagent");
                assert_eq!(row["response"]["response"]["behavior"], "allow");
                emit(json!({"type":"control_cancel_request","request_id":"withdrawn"}));
            }
            "user" if mode.as_deref() == Some("wide_removal") => {
                emit(row.clone());
                let text = row["message"]["content"][0]["text"].as_str().unwrap();
                if text == "clean up" {
                    wide_removal_permission("rm-1", "/d/ad-up");
                } else if text == "try again" {
                    wide_removal_permission("rm-5", "/d/ad-up-2");
                } else {
                    panic!("unexpected wide_removal prompt: {text}");
                }
            }
            "user" if mode.as_deref() == Some("native_fast_mode") => {
                emit(row);
                emit(json!({"type":"result","uuid":"fast-result","is_error":false}));
            }
            "user" if first => {
                first = false;
                checkpoint = row["uuid"].clone();
                assert_eq!(
                    row["message"],
                    json!({"role":"user","content":[{"type":"text","text":PROMPT}]})
                );
                emit(row);
                stream(json!({"type":"message_start","message":{"id":"message"}}));
                stream(
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
                );
                stream(
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think"}}),
                );
                stream(
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"ing"}}),
                );
                assistant(
                    "thought",
                    None,
                    json!({"type":"thinking","thinking":"  ","signature":"signed"}),
                );
                stream(
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
                );
                stream(
                    json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hello"}}),
                );
                assistant("answer", None, json!({"type":"text","text":"hello"}));
                stream(
                    json!({"type":"content_block_start","index":2,"content_block":{"type":"thinking","thinking":""}}),
                );
                stream(
                    json!({"type":"content_block_delta","index":2,"delta":{"type":"thinking_delta","thinking":""}}),
                );
                stream(
                    json!({"type":"content_block_delta","index":2,"delta":{"type":"signature_delta","signature":"signed"}}),
                );
                assistant(
                    "signature-only",
                    None,
                    json!({"type":"thinking","thinking":"","signature":"signed"}),
                );
                assistant(
                    "agent",
                    None,
                    json!({"type":"tool_use","name":"Agent","id":"call","input":{"description":"Child"}}),
                );
                stream(
                    json!({"type":"content_block_start","index":4,"content_block":{"type":"thinking","thinking":""}}),
                );
                assistant(
                    "child",
                    Some("call"),
                    json!({"type":"text","text":"child text"}),
                );
                emit(
                    json!({"type":"user","uuid":"output","tool_use_result":{"status":"async_launched"},"message":{"content":[{"type":"tool_result","tool_use_id":"call","content":"done"}]}}),
                );
                assistant(
                    "foreground",
                    None,
                    json!({"type":"tool_use","name":"Read","id":"foreground","input":{}}),
                );
                emit(
                    json!({"type":"system","subtype":"task_notification","uuid":"foreground","task_id":"foreground","tool_use_id":"foreground","status":"failed","summary":"Not a background task"}),
                );
                emit(
                    json!({"type":"user","uuid":"foreground-result","message":{"content":[{"type":"tool_result","tool_use_id":"foreground","content":"read"}]}}),
                );
                assistant(
                    "shell",
                    None,
                    json!({"type":"tool_use","name":"Bash","id":"shell","input":{"command":"exit 3"}}),
                );
                emit(
                    json!({"type":"user","uuid":"shell-output","tool_use_result":{"backgroundTaskId":"shell-task"},"message":{"content":[{"type":"tool_result","tool_use_id":"shell","content":"Command running in background with ID: shell-task.","is_error":false}]}}),
                );
                emit(
                    json!({"type":"system","subtype":"task_notification","uuid":"shell-end","task_id":"shell-task","tool_use_id":"shell","status":"failed","output_file":"","summary":"Command failed with exit code 3"}),
                );
                emit(json!({"type":"user","message":{"role":"user","content":
                    "<task-notification><task-id>child</task-id><tool-use-id>call</tool-use-id><status>completed</status><summary>Child finished</summary></task-notification>"
                }}));
                permission(
                    "always",
                    "Bash",
                    json!({"command":"echo answer"}),
                    json!([suggestion()]),
                );
            }
            "user" if row["message"]["content"][0]["text"] == "fold this turn" => {
                folded = Some(row);
            }
            "user" => assert_eq!(row["message"]["content"][0]["text"], "interrupt me"),
            "control_response" if mode.as_deref() == Some("wide_removal") => {
                let response = &row["response"];
                assert_eq!(response["subtype"], "success");
                let answer = &response["response"];
                match response["request_id"].as_str().unwrap() {
                    "rm-1" => {
                        if env::var("CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT").as_deref()
                            == Ok("1")
                        {
                            assert_eq!(answer["behavior"], "deny");
                            assert_eq!(answer["message"], "Denied by user");
                            emit(json!({"type":"result","uuid":"rm-disabled","subtype":"success"}));
                        } else {
                            assert_eq!(answer["behavior"], "deny");
                            assert_eq!(answer["interrupt"], false);
                            assert!(answer["message"].as_str().unwrap().contains("2 minutes"));
                            wide_removal_permission("rm-2", "/d/ad-up");
                        }
                    }
                    "rm-2" => {
                        assert_eq!(answer["behavior"], "deny");
                        assert_eq!(answer["interrupt"], false);
                        wide_removal_permission("rm-3", "/d/ad-up");
                    }
                    "rm-3" => {
                        assert_eq!(answer["behavior"], "deny");
                        assert_eq!(answer["interrupt"], false);
                        wide_removal_permission("rm-4", "/d/ad-up");
                    }
                    "rm-4" => {
                        assert_eq!(answer["behavior"], "deny");
                        assert_eq!(answer["interrupt"], false);
                        assert!(answer["message"]
                            .as_str()
                            .unwrap()
                            .contains("unattended session"));
                        emit(json!({"type":"result","uuid":"rm-turn-1","subtype":"success"}));
                    }
                    "rm-5" => {
                        assert_eq!(answer["behavior"], "allow");
                        emit(json!({"type":"result","uuid":"rm-turn-2","subtype":"success"}));
                    }
                    other => panic!("unexpected wide_removal request_id: {other}"),
                }
            }
            "control_response" => {
                let response = &row["response"];
                assert_eq!(response["subtype"], "success");
                let answer = &response["response"];
                match response["request_id"].as_str().unwrap() {
                    "always" => {
                        assert_eq!(
                            answer,
                            &json!({"behavior":"allow","updatedInput":{"command":"echo answer"},"toolUseID":"always-call","updatedPermissions":[suggestion()]})
                        );
                        permission(
                            "questions",
                            "AskUserQuestion",
                            json!({"questions":[{"question":"Which?","multiSelect":true}]}),
                            json!([]),
                        );
                    }
                    "questions" => {
                        assert_eq!(answer["updatedInput"]["answers"], json!({"Which?":"A, B"}));
                        permission(
                            "plan",
                            "ExitPlanMode",
                            json!({"plan":"Example plan"}),
                            json!([]),
                        );
                    }
                    "plan" => {
                        assert_eq!(answer["behavior"], "deny");
                        let mut replay = folded.take().unwrap();
                        replay["isReplay"] = json!(true);
                        emit(replay);
                        emit(json!({"type":"assistant","uuid":ASSISTANT_ID,
                            "message":{"id":"folded-message","content":[{"type":"text","text":"Folded."}]}}));
                        for (status, utilization) in [
                            ("allowed_warning", Some(0.75)),
                            ("allowed", Some(-0.2)),
                            ("allowed_warning", Some(1.2)),
                            ("rejected", None),
                        ] {
                            emit(json!({"type":"rate_limit_event","rate_limit_info":{
                                "status":status,"rateLimitType":"five_hour","resetsAt":1795392000,
                                "unifiedWindows":{"five_hour":{
                                    "status":status,"utilization":utilization,"resetsAt":1795392000
                                }}
                            }}));
                        }
                        emit(
                            json!({"type":"result","uuid":"result","subtype":"success","duration_ms":123,"usage":{"input_tokens":2,"cache_creation_input_tokens":1,"cache_read_input_tokens":4,"output_tokens":4}}),
                        );
                    }
                    _ => panic!("unexpected permission answer"),
                }
            }
            _ => panic!("unexpected frame"),
        }
    }
    if let Some(marker) = marker {
        // Claude saves the marker while it exits, after it has answered the request.
        std::thread::sleep(Duration::from_millis(700));
        let log = env::current_dir()
            .unwrap()
            .join("encoded-project")
            .join(format!("{ROLLBACK_ID}.jsonl"));
        let mut file = fs::OpenOptions::new().append(true).open(log).unwrap();
        writeln!(file, "{marker}").unwrap();
    }
}

fn suggestion() -> Value {
    json!({"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"echo answer"}],"behavior":"allow","destination":"localSettings"})
}

fn wide_removal_permission(id: &str, path: &str) {
    emit(json!({"type":"control_request","request_id":id,"request":{
        "subtype":"can_use_tool","tool_name":"Bash","tool_use_id":format!("{id}-call"),
        "input":{"command":format!("rm -rf {path}")},
        "permission_suggestions":[],
        "decision_reason":format!("Dangerous rm operation on critical path: {path}"),
        "decision_reason_type":"safetyCheck",
        "decision_reason_code":"wide_removal",
        "classifier_approvable":false,
        "suppress_always_allow_rule":true
    }}));
}

fn permission(id: &str, tool: &str, input: Value, suggestions: Value) {
    emit(json!({"type":"control_request","request_id":id,"request":{
        "subtype":"can_use_tool","tool_name":tool,"tool_use_id":format!("{id}-call"),
        "input":input,"permission_suggestions":suggestions
    }}));
}

fn stream(event: Value) {
    emit(json!({"type":"stream_event","event":event,"parent_tool_use_id":null}));
}

fn assistant(id: &str, parent: Option<&str>, block: Value) {
    let message_id = if parent.is_some() {
        "subagent-message"
    } else {
        "message"
    };
    let thinking = (block["type"] == "thinking").then_some(40);
    emit(
        json!({"type":"assistant","uuid":id,"parent_tool_use_id":parent,"thinking_duration_ms":thinking,
        "message":{"id":message_id,"model":"claude-opus-5-6","content":[block]}}),
    );
}

fn emit(row: Value) {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{row}").unwrap();
    stdout.flush().unwrap();
}
