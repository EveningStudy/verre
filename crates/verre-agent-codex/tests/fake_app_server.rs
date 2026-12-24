use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use serde_json::{json, Value};
use tokio::sync::mpsc;
use verre_agent_api::{process::SpawnSpec, Agent, SessionEvent, StartRequest};
use verre_agent_codex::CodexAgent;
use verre_proto::{
    rpc::ErrorCode, AuthState, ContentBlock, ItemKind, RateLimit, RequestBody, RequestResolution,
    StopReason, ThreadSource, ThreadStatus, ToolContent, ToolKind, ToolStatus,
};

fn main() {
    match env::args().nth(1).as_deref() {
        Some("app-server") => app_server(),
        Some("exec") => fake_exec(),
        _ if !env::args().any(|arg| arg == "--ignored") => {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test_adapter());
        }
        _ => {}
    }
}

fn fake_exec() {
    let args: Vec<String> = env::args().skip(2).collect();
    assert!(args.iter().any(|arg| arg == "--ephemeral"), "{args:?}");
    assert!(
        args.iter().any(|arg| arg == "--skip-git-repo-check"),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "-s" && pair[1] == "read-only"),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "-c" && pair[1] == "features.hooks=false"),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "-c" && pair[1] == "features.plugins=false"),
        "{args:?}"
    );
    assert_eq!(args.last().map(String::as_str), Some("-"));
    let out = args
        .windows(2)
        .find_map(|pair| (pair[0] == "-o").then(|| pair[1].clone()))
        .expect("-o output file");
    let mut stdin = String::new();
    io::Read::read_to_string(&mut io::stdin().lock(), &mut stdin).unwrap();
    assert!(stdin.contains("Audio folder transcription"), "{stdin}");
    std::fs::write(out, "\"Batch Audio Transcription.\"\n").unwrap();
}

fn app_server() {
    let scenario = env::args().nth(2);
    let mut output = io::stdout().lock();
    let mut send = |message: Value| {
        writeln!(output, "{message}").unwrap();
        output.flush().unwrap();
    };
    let mut started = 0;
    let mut limit_reads = 0;
    let mut login_pending = false;
    let mut initialized = false;
    let mut cwd = Value::Null;
    for line in io::stdin().lock().lines() {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        assert!(message.get("jsonrpc").is_none());
        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];
        if method == "initialized" {
            initialized = true;
            continue;
        }
        if message["id"] == "server-command" {
            assert_eq!(message["result"], json!({"decision": "accept"}));
            send(event(
                "serverRequest/resolved",
                json!({"threadId": "thread-1", "requestId": "server-command"}),
            ));
            send(event(
                "item/commandExecution/outputDelta",
                json!({
                    "threadId": "thread-1", "turnId": "turn-1", "itemId": "command", "delta": "approved\n",
                }),
            ));
            send(event(
                "item/completed",
                json!({"threadId": "thread-1", "turnId": "turn-1", "item":
                    json!({"type": "commandExecution", "id": "command", "command": "echo approved", "cwd": cwd,
                        "status": "completed", "exitCode": 0, "aggregatedOutput": "approved\n"}),
                }),
            ));
            continue;
        }
        assert!(initialized || method == "initialize");
        let result = match method {
            "initialize" => {
                assert_eq!(params["clientInfo"]["name"], "verre");
                assert_eq!(params["capabilities"]["experimentalApi"], true);
                json!({"userAgent": "verre/0.169.0 (Test) fake"})
            }
            "account/read" => {
                assert_eq!(params, &json!({"refreshToken": false}));
                if std::mem::take(&mut login_pending) {
                    for id in ["replaced-login", "fake-login"] {
                        send(event(
                            "account/login/completed",
                            json!({"loginId": id, "success": true, "error": null}),
                        ));
                    }
                }
                json!({"account": {"type": "chatgpt", "planType": "pro"}, "requiresOpenaiAuth": true})
            }
            "account/login/start" => {
                assert_eq!(params, &json!({"type": "chatgptDeviceCode"}));
                login_pending = true;
                json!({"type": "chatgptDeviceCode", "loginId": "fake-login", "userCode": "fake-code",
                    "verificationUrl": "https://example.test/device"})
            }
            "account/rateLimits/read" => {
                limit_reads += 1;
                match scenario.as_deref() {
                    Some("rate-limits-error") if limit_reads > 1 => {
                        send(json!({"id": message["id"], "error": {
                            "code": -32601, "message": "Rate limits unavailable"
                        }}));
                        continue;
                    }
                    Some("rate-limits-empty") if limit_reads > 1 => {
                        send(json!({"id": message["id"], "result": {
                            "rateLimits": {}, "rateLimitsByLimitId": {}
                        }}));
                        continue;
                    }
                    Some("rate-limits-refresh") if limit_reads > 1 => {
                        send(
                            json!({"id": message["id"], "result": {"rateLimitsByLimitId": {
                                "main": {
                                    "primary": {"usedPercent": -3, "windowDurationMins": 300},
                                    "secondary": {"usedPercent": 102, "windowDurationMins": 10080}
                                }
                            }}}),
                        );
                        continue;
                    }
                    _ => {}
                }
                json!({"rateLimits": {"limitId": "main", "limitName": "Main",
                "primary": {"usedPercent": 7, "windowDurationMins": 300, "resetsAt": 60}}})
            }
            "configRequirements/read" => {
                json!({"requirements": {"allowedLoginMethods": ["chatgpt"]}})
            }
            "model/list" if params["cursor"] == "next-model" => {
                let mut model = fake_model("alternative", false, "high");
                model["supportedReasoningEfforts"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"reasoningEffort": "xhigh"}));
                model["serviceTiers"] =
                    json!([{"id": "priority", "name": "Fast", "description": "2x speed"}]);
                json!({"data": [model]})
            }
            "model/list" => {
                json!({"data": [fake_model("fixture", true, "low")], "nextCursor": "next-model"})
            }
            "collaborationMode/list" => {
                json!({"data": [{"mode": "plan", "name": "Plan", "model": "preset", "reasoning_effort": "low"}, {"mode": "default", "name": "Default"}]})
            }
            "config/read" if params["cwd"] == "configured" => json!({"config": {
                "model": "alternative", "model_reasoning_effort": "xhigh"
            }}),
            "config/read" => json!({"config": {
                "sandbox_mode": "read-only",
                "approval_policy": "on-request",
                "model_provider": "magpie",
                "model_providers": {"magpie": {"base_url": "http://127.0.0.1:3425/v1"}}
            }}),
            "permissionProfile/list" => json!({"data": [
                {"id": ":read-only", "allowed": true},
                {"id": ":danger-full-access", "allowed": true},
                {"id": ":blocked", "allowed": false},
            ]}),
            "thread/start" => {
                started += 1;
                cwd = params["cwd"].clone();
                if started < 3 || started == 4 {
                    assert_eq!(params, &json!({"cwd": cwd}));
                } else {
                    assert_eq!(
                        params,
                        &json!({"cwd": cwd, "model": "alternative", "serviceTier": "priority",
                            "permissions": ":danger-full-access", "approvalPolicy": "never"})
                    );
                }
                json!({"thread": {"id": format!("thread-{started}"), "status": {"type": "idle"}}, "model": "fixture"})
            }
            "turn/start" if params["threadId"] == "thread-1" => {
                assert_eq!(
                    params,
                    &json!({"threadId": "thread-1", "input": [
                        {"type": "text", "text": " user text\r\n第二行  ", "text_elements": []},
                        {"type": "image", "url": "https://example.invalid/test.png"},
                        {"type": "image", "url": "data:image/png;base64,AA=="},
                    ]})
                );
                send(event(
                    "turn/started",
                    json!({"threadId": "thread-1", "turn": {"id": "turn-1"}}),
                ));
                send(event(
                    "item/started",
                    json!({"threadId": "thread-1", "turnId": "turn-1", "item":
                    {"type": "userMessage", "id": "user", "content": params["input"]}}),
                ));
                send(event(
                    "item/agentMessage/delta",
                    json!({"threadId": "thread-1", "turnId": "turn-1", "itemId": "answer", "delta": "stream"}),
                ));
                send(event(
                    "item/completed",
                    json!({"threadId": "thread-1", "turnId": "turn-1", "item":
                    {"type": "agentMessage", "id": "answer", "text": "streamed"}}),
                ));
                for (channel, payload) in [
                    (
                        "summaryTextDelta",
                        json!({"summaryIndex": 0, "delta": "summary"}),
                    ),
                    (
                        "textDelta",
                        json!({"contentIndex": 0, "delta": "reasoning"}),
                    ),
                ] {
                    let mut payload = payload;
                    payload["threadId"] = json!("thread-1");
                    payload["turnId"] = json!("turn-1");
                    payload["itemId"] = json!("thinking");
                    send(event(&format!("item/reasoning/{channel}"), payload));
                }
                send(event(
                    "item/completed",
                    json!({"threadId": "thread-1", "turnId": "turn-1", "item":
                    {"type": "reasoning", "id": "thinking", "summary": ["summary"], "content": ["reasoning"]}}),
                ));
                send(event(
                    "item/started",
                    json!({"threadId": "thread-1", "turnId": "turn-1", "item":
                    {"type": "commandExecution", "id": "command", "command": "echo approved", "cwd": cwd, "status": "inProgress"}}),
                ));
                send(
                    json!({"id": "server-command", "method": "item/commandExecution/requestApproval", "params":
                    {"threadId": "thread-1", "turnId": "turn-1", "itemId": "command", "availableDecisions": ["accept", "decline"]}}),
                );
                json!({"turn": {"id": "turn-1", "status": "inProgress"}})
            }
            "turn/start" if params["threadId"] == "thread-2" => {
                send(event(
                    "turn/completed",
                    json!({
                        "threadId": "thread-2", "turn": {"id": "prior", "status": "completed"}
                    }),
                ));
                send(json!({"id": message["id"], "result": {
                    "turn": {"id": "turn-other", "status": "inProgress"}
                }}));
                send(event(
                    "turn/completed",
                    json!({
                        "threadId": "thread-2", "turn": {"id": "turn-other", "status": "completed"}
                    }),
                ));
                continue;
            }
            "turn/start" => {
                if params["threadId"] == "thread-3" {
                    assert_eq!(
                        params,
                        &json!({"threadId": "thread-3", "effort": "high", "input": [
                            {"type": "text", "text": "third", "text_elements": []},
                        ]})
                    );
                }
                json!({"turn": {"id": "turn-other", "status": "inProgress"}})
            }
            "turn/steer" => {
                assert_eq!(
                    params,
                    &json!({"threadId": "thread-1", "expectedTurnId": "turn-1", "input": [
                        {"type": "text", "text": "steer exactly", "text_elements": []},
                    ]})
                );
                send(event(
                    "item/completed",
                    json!({"threadId": "thread-1", "turnId": "turn-1", "item":
                    {"type": "agentMessage", "id": "ask", "text": "Which branch?\n- main\n- dev",
                        "delivery": "async",
                        "questions": [{"title": "Which branch?", "options": ["main", "dev"]}, {"title": "Why?", "options": null}]}}),
                ));
                json!({"turnId": "turn-1"})
            }
            "turn/interrupt" => {
                assert_eq!(params, &json!({"threadId": "thread-1", "turnId": "turn-1"}));
                send(event(
                    "thread/tokenUsage/updated",
                    json!({"threadId": "thread-1", "turnId": "turn-1",
                    "tokenUsage": {"last": {"inputTokens": 10}, "total": {"inputTokens": 20}, "modelContextWindow": 100}}),
                ));
                send(event(
                    "account/rateLimits/updated",
                    json!({"rateLimits": {"limitId": "main",
                    "secondary": {"usedPercent": 32, "windowDurationMins": 10080}}}),
                ));
                send(event(
                    "turn/completed",
                    json!({"threadId": "thread-1", "turn": {"id": "turn-1", "status": "interrupted"}}),
                ));
                json!({})
            }
            "thread/list" => {
                assert_eq!(params["sourceKinds"].as_array().unwrap().len(), 10);
                assert_eq!(params["modelProviders"], json!([]));
                assert_eq!(params["useStateDbOnly"], true);
                if params["cursor"] == "next-page" {
                    json!({"data": [{"id": "child", "source": {"subagent": {"thread_spawn": {"parent_thread_id": "saved"}}}}]})
                } else {
                    json!({"data": [
                        {"id": "saved", "source": "vscode", "originator": "Codex Desktop",
                         "createdAt": 10, "updatedAt": 20, "preview": "Saved thread"},
                        {"id": "web", "source": "chatgpt"},
                        {"id": "cloud", "source": {"custom": "cloud"}}
                    ], "nextCursor": "next-page"})
                }
            }
            "thread/turns/list" => {
                assert_eq!(params["itemsView"], "notLoaded");
                if params["threadId"] == "saved-fork" {
                    assert_eq!(params["sortDirection"], "desc");
                    assert_eq!(params["limit"], 1);
                }
                if params["threadId"] == "empty-thread" {
                    send(event(
                        "warning",
                        json!({"threadId": "empty-thread", "message": "Careful"}),
                    ));
                    send(
                        json!({"id": 0, "method": "mcpServer/elicitation/request", "params":
                        {"threadId": "empty-thread", "turnId": null, "serverName": "docs",
                            "mode": "url", "url": "https://example.test", "message": "Sign in"}}),
                    );
                    json!({"data": []})
                } else {
                    json!({"data": [{"id": "history-turn", "status": "completed"}]})
                }
            }
            "thread/items/list" => {
                assert_eq!(params["turnId"], "history-turn");
                assert_eq!(params["sortDirection"], "asc");
                if params["cursor"] == "items-next" {
                    json!({"data": [
                        {"item": {"type": "fileChange", "id": "history-edit", "status": "completed",
                            "changes": [{"path": "foo.rs", "kind": {"type": "add"}, "diff": "added"}]}},
                        {"item": {"type": "collabAgentToolCall", "id": "history-agent", "status": "completed",
                            "tool": "spawnAgent", "receiverThreadIds": ["child"]}},
                    ]})
                } else {
                    json!({"data": [
                        {"item": {"type": "userMessage", "id": "history-user", "content": [{"type": "text", "text": "saved"}]}},
                        {"item": {"type": "agentMessage", "id": "empty", "text": ""}}
                    ], "nextCursor": "items-next"})
                }
            }
            "thread/resume" => {
                assert_eq!(params["excludeTurns"], true);
                assert_eq!(params["initialTurnsPage"]["limit"], 1);
                if params["threadId"] == "empty-thread" {
                    json!({
                        "thread": {"id": "empty-thread", "status": {"type": "idle"}},
                        "initialTurnsPage": {"data": []}
                    })
                } else {
                    assert_eq!(params["threadId"], "saved");
                    json!({
                        "thread": {"id": "saved", "name": "Renamed", "status": {"type": "idle"}},
                        "initialTurnsPage": {"data": [{"id": "history-turn", "status": "completed"}]}
                    })
                }
            }
            "thread/sample" => match params["prompt"].as_str() {
                Some("What is running?") => {
                    assert_eq!(params["threadId"], "thread-1");
                    assert_eq!(params["expectedTurnId"], "turn-1");
                    assert_eq!(params["allowInProgressTurn"], true);
                    json!({"responseId": "resp-1", "sourceTurnId": "turn-1", "text": "Waiting for approval."})
                }
                Some("After stop?") => {
                    assert_eq!(params["threadId"], "thread-1");
                    assert_eq!(params["expectedTurnId"], "turn-1");
                    assert!(params.get("allowInProgressTurn").is_none());
                    json!({"responseId": "resp-2", "sourceTurnId": "turn-1", "text": "The turn was interrupted."})
                }
                Some("From fork?") => {
                    assert_eq!(params["threadId"], "saved-fork");
                    assert_eq!(params["expectedTurnId"], "history-turn");
                    assert!(params.get("allowInProgressTurn").is_none());
                    json!({"responseId": "resp-3", "sourceTurnId": "history-turn", "text": "Branched cleanly."})
                }
                Some("From resume?") => {
                    assert_eq!(params["threadId"], "saved");
                    assert_eq!(params["expectedTurnId"], "history-turn");
                    assert!(params.get("allowInProgressTurn").is_none());
                    json!({"responseId": "resp-4", "sourceTurnId": "history-turn", "text": "Resumed cleanly."})
                }
                Some("Tool attempt?") => {
                    json!({"responseId": "resp-5", "sourceTurnId": "history-turn", "text": null})
                }
                Some("Blank answer?") => {
                    json!({"responseId": "resp-6", "sourceTurnId": "history-turn", "text": "   \n "})
                }
                Some("Unsupported method?") => {
                    send(
                        json!({"id": message["id"], "error": {"code": -32601, "message": "Method not found"}}),
                    );
                    continue;
                }
                other => panic!("unexpected thread/sample prompt: {other:?}"),
            },
            "thread/fork" => {
                assert_eq!(params["threadId"], "saved");
                assert_eq!(params["lastTurnId"], "history-turn");
                assert_eq!(params["excludeTurns"], true);
                json!({
                    "thread": {"id": "saved-fork", "name": "Forked", "status": {"type": "idle"}},
                    "model": "fixture",
                    "activePermissionProfile": {"id": ":read-only"},
                    "approvalPolicy": "never"
                })
            }
            "thread/settings/update" if params.get("approvalPolicy").is_some() => {
                assert_eq!(
                    params,
                    &json!({"threadId": "thread-1", "approvalPolicy": "never"})
                );
                send(event(
                    "thread/settings/updated",
                    json!({
                        "threadId": "thread-1", "threadSettings": {
                            "approvalPolicy": "never",
                            "activePermissionProfile": {"id": ":read-only"},
                            "sandboxPolicy": {"type": "readOnly"}
                        }
                    }),
                ));
                json!({})
            }
            "thread/settings/update" if params.get("collaborationMode").is_some() => {
                assert_eq!(
                    params,
                    &json!({
                        "threadId": "thread-1", "collaborationMode": {
                            "mode": "plan", "settings": {"model": "alternative"}
                        }
                    })
                );
                send(event(
                    "thread/settings/updated",
                    json!({
                        "threadId": "thread-1", "threadSettings": {
                            "model": "alternative", "effort": "high", "collaborationMode": {"mode": "plan"}
                        }
                    }),
                ));
                json!({})
            }
            "thread/settings/update" if params.get("serviceTier").is_some() => {
                assert_eq!(
                    params,
                    &json!({"threadId": "thread-1", "serviceTier": "priority"})
                );
                json!({})
            }
            "thread/settings/update" => {
                assert_eq!(
                    params,
                    &json!({"threadId": "thread-1", "model": "alternative"})
                );
                json!({})
            }
            "review/start" => {
                assert_eq!(
                    params,
                    &json!({"threadId": "thread-4", "delivery": "inline",
                        "target": {"type": "custom", "instructions": "check auth"}})
                );
                send(json!({"id": message["id"], "result": {
                    "turn": {"id": "review-turn", "status": "inProgress"}
                }}));
                send(event(
                    "turn/started",
                    json!({"threadId": "thread-4", "turn": {"id": "reviewer-turn"}}),
                ));
                send(event(
                    "turn/completed",
                    json!({"threadId": "thread-4", "turn": {"id": "review-turn", "status": "completed"}}),
                ));
                continue;
            }
            "thread/unsubscribe" if params["threadId"] == "saved" => break,
            "thread/unsubscribe" => json!({"status": "unsubscribed"}),
            _ => panic!("unexpected request: {message}"),
        };
        send(json!({"id": message["id"], "result": result}));
    }
}

fn event(method: &str, params: Value) -> Value {
    json!({"method": method, "params": params})
}

fn fake_model(model: &str, default: bool, effort: &str) -> Value {
    json!({"id": model, "model": model, "isDefault": default, "defaultReasoningEffort": effort,
        "supportedReasoningEfforts": [{"reasoningEffort": effort}]})
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text { text: text.into() }
}

async fn test_adapter() {
    test_info_rate_limits().await;
    let agent = CodexAgent::new(Some(env::current_exe().unwrap()));
    let info = agent.info().await;
    assert_eq!(info.version.as_deref(), Some("0.169.0"));
    assert!(info.capabilities.side_question);
    assert_eq!(info.auth.state, AuthState::Ok);
    assert_eq!(info.auth.account.as_deref(), Some("ChatGPT Pro"));
    assert_eq!(info.auth.provider.as_deref(), Some("magpie"));
    assert_eq!(info.auth.endpoint.as_deref(), Some("http://127.0.0.1:3425"));
    assert_eq!(info.auth.methods[0].id, "chatgpt");
    assert!(!agent.signing_in());
    let auth = agent.authenticate("chatgptDeviceCode").await.unwrap();
    assert!(agent.signing_in());
    agent.info().await;
    assert!(!agent.signing_in());
    assert_eq!(auth.code.as_deref(), Some("fake-code"));
    assert_eq!(auth.url.as_deref(), Some("https://example.test/device"));
    let options = agent.options(None, &BTreeMap::new()).await.unwrap().options;
    let project = PathBuf::from("configured");
    let configured = agent
        .options(Some(&project), &BTreeMap::new())
        .await
        .unwrap();
    assert!(configured
        .options
        .iter()
        .any(|o| o.id == "model" && o.current_value == "alternative"));
    assert!(configured
        .options
        .iter()
        .any(|o| o.id == "effort" && o.current_value == "xhigh"));
    let choices = BTreeMap::from([("model".into(), "alternative".into())]);
    let preview = agent.options(None, &choices).await.unwrap();
    let effort = preview
        .options
        .iter()
        .find(|option| option.id == "effort")
        .unwrap();
    assert_eq!(effort.choices[0].value, "high");
    let speed = preview
        .options
        .iter()
        .find(|option| option.id == "serviceTier")
        .unwrap();
    assert_eq!(speed.current_value, "default");
    assert_eq!(
        speed
            .choices
            .iter()
            .map(|choice| (choice.value.as_str(), choice.name.as_str()))
            .collect::<Vec<_>>(),
        [("default", "Standard"), ("priority", "Fast")]
    );
    assert_eq!(speed.choices[1].description.as_deref(), Some("2x speed"));
    assert!(options
        .iter()
        .any(|option| option.id == "model" && option.choices.len() == 2));
    assert!(
        options.iter().all(|option| option.id != "serviceTier"),
        "a model without service tiers offers no speed choice"
    );
    assert!(options.iter().any(|option| option.id == "permissions"
        && option.current_value == ":read-only"
        && option.choices.len() == 2
        && option.choices[0].name == "Read only"));
    assert!(options.iter().any(|option| option.id == "approvalPolicy"
        && option.current_value == "on-request"
        && option
            .choices
            .iter()
            .any(|choice| choice.value == "never" && choice.danger)));
    assert!(options
        .iter()
        .any(|option| option.id == "mode" && option.current_value == "default"));
    let cwd = PathBuf::from("scratch");
    let (sink, mut events) = mpsc::unbounded_channel();
    let first = agent
        .start(
            StartRequest {
                cwd: cwd.clone(),
                options: BTreeMap::new(),
                content: vec![
                    text(" user text\r\n第二行  "),
                    ContentBlock::Image {
                        mime_type: "image/png".into(),
                        data: None,
                        uri: Some("https://example.invalid/test.png".into()),
                    },
                    ContentBlock::Image {
                        mime_type: "image/png".into(),
                        data: Some("AA==".into()),
                        uri: None,
                    },
                ],
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    let (sink, mut other_events) = mpsc::unbounded_channel();
    let second = agent
        .start(
            StartRequest {
                cwd: cwd.clone(),
                options: BTreeMap::new(),
                content: vec![text("other")],
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    let mut order = Vec::new();
    loop {
        match recv(&mut other_events).await {
            SessionEvent::Item(item) if matches!(item.kind, ItemKind::TurnEnd { .. }) => {
                order.push("complete");
                if order.iter().filter(|entry| **entry == "complete").count() == 2 {
                    break;
                }
            }
            SessionEvent::Status(ThreadStatus::Running) => order.push("running"),
            _ => {}
        }
    }
    assert_eq!(order, ["complete", "running", "complete"]);
    assert!(!Arc::ptr_eq(&first.wire_log(), &second.wire_log()));
    let raw = first.wire_log().snapshot();
    assert_eq!(raw[0].direction, verre_proto::RawDirection::Spawn);
    for method in ["initialize", "thread/start", "turn/start"] {
        assert!(raw
            .iter()
            .any(|entry| entry.text.contains(&format!("\"method\":\"{method}\""))));
    }
    assert!(raw
        .iter()
        .all(|entry| !entry.text.contains("thread-2") && !entry.text.contains("model/list")));
    assert!(first.wire_log().snapshot().iter().all(|entry| {
        !entry.text.contains("fake-code") && !entry.text.contains("https://example.test/device")
    }));
    let (sink, _) = mpsc::unbounded_channel();
    let third = agent
        .start(
            StartRequest {
                cwd,
                options: [
                    ("model".into(), "alternative".into()),
                    ("permissions".into(), ":danger-full-access".into()),
                    ("approvalPolicy".into(), "never".into()),
                    ("effort".into(), "high".into()),
                    ("serviceTier".into(), "priority".into()),
                ]
                .into(),
                content: vec![text("third")],
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    third.detach().await;
    let (sink, mut review_events) = mpsc::unbounded_channel();
    let review = agent
        .start(
            StartRequest {
                cwd: PathBuf::from("scratch"),
                options: BTreeMap::new(),
                content: vec![text("/review check auth")],
                gate: Default::default(),
            },
            sink,
        )
        .await
        .unwrap();
    loop {
        match recv(&mut review_events).await {
            SessionEvent::TurnConfirmed { .. } => break,
            SessionEvent::Item(item) => assert!(
                !matches!(item.kind, ItemKind::UserMessage { .. }),
                "a command is not sent as a message"
            ),
            _ => {}
        }
    }
    review.detach().await;
    let mut deltas = Vec::new();
    let request = loop {
        match recv(&mut events).await {
            SessionEvent::TextDelta { delta, .. } => deltas.push(delta),
            SessionEvent::Item(item) => {
                if let ItemKind::AgentMessage {
                    text,
                    streaming: true,
                } = &item.kind
                {
                    assert!(!text.is_empty());
                    deltas.push(text.clone());
                }
                if let ItemKind::Request(request) = item.kind {
                    break request;
                }
            }
            _ => {}
        }
    };
    assert_eq!(deltas, ["stream", "summary", "\n\nreasoning"]);
    assert_eq!(request.detail.as_deref(), Some("echo approved"));
    assert!(
        matches!(request.body, RequestBody::Permission { options } if options.len() == 2 && options[0].id == "accept")
    );
    assert!(first
        .respond(
            &request.request_id,
            RequestResolution::Selected {
                option_id: "acceptForSession".into()
            }
        )
        .await
        .is_err());
    first
        .respond(
            &request.request_id,
            RequestResolution::Selected {
                option_id: "accept".into(),
            },
        )
        .await
        .unwrap();
    let mut running_output = false;
    loop {
        if let SessionEvent::Item(item) = recv(&mut events).await {
            if let ItemKind::ToolCall(tool) = item.kind {
                if tool.kind == ToolKind::Execute
                    && matches!(&tool.content[0], ToolContent::Terminal { output, .. } if output == "approved\n")
                {
                    if tool.status == ToolStatus::Completed {
                        break;
                    }
                    running_output = true;
                }
            }
        }
    }
    assert!(running_output);
    let options = first.set_option("approvalPolicy", "never").await.unwrap();
    assert!(options
        .iter()
        .any(|option| option.id == "approvalPolicy" && option.current_value == "never"));
    assert!(options
        .iter()
        .any(|option| option.id == "permissions" && option.current_value == ":read-only"));
    assert!(first.set_option("serviceTier", "priority").await.is_err());
    let options = first.set_option("model", "alternative").await.unwrap();
    assert!(options
        .iter()
        .any(|option| option.id == "effort" && option.current_value == "high"));
    let options = first.set_option("serviceTier", "priority").await.unwrap();
    assert!(options
        .iter()
        .any(|option| option.id == "serviceTier" && option.current_value == "priority"));
    let options = first.set_option("mode", "plan").await.unwrap();
    assert!(options
        .iter()
        .any(|option| option.id == "mode" && option.current_value == "plan"));
    assert!(options
        .iter()
        .any(|option| option.id == "effort" && option.current_value == "high"));
    assert_eq!(
        first.side_question("What is running?", &[]).await.unwrap(),
        "Waiting for approval."
    );
    first.send(vec![text("steer exactly")]).await.unwrap();
    let mut asked = false;
    let question = loop {
        match recv(&mut events).await {
            SessionEvent::Item(item) => match item.kind {
                ItemKind::AgentMessage { text, .. } => asked |= text.starts_with("Which branch?"),
                ItemKind::Request(request) if request.resolution.is_none() => break request,
                _ => {}
            },
            SessionEvent::Status(status) => assert_ne!(status, ThreadStatus::AwaitingInput),
            _ => {}
        }
    };
    assert!(asked, "the question also stays readable as a message");
    assert!(!question.blocking);
    let RequestBody::Questions { questions } = question.body else {
        panic!("expected questions");
    };
    assert_eq!(questions[0].text, "Which branch?");
    assert_eq!(questions[0].choices[1].label, "dev");
    assert!(questions[0].allow_free_text);
    assert!(questions[1].choices.is_empty());
    first.interrupt().await.unwrap();
    let mut merged_usage = false;
    loop {
        match recv(&mut events).await {
            SessionEvent::Usage(usage) if usage.rate_limits.len() == 2 => {
                assert_eq!(usage.last_turn.unwrap().input, Some(10));
                assert_eq!(usage.rate_limits[0].used_percent, 7.0);
                assert_eq!(usage.rate_limits[1].used_percent, 32.0);
                merged_usage = true;
            }
            SessionEvent::Item(item) => {
                if matches!(
                    item.kind,
                    ItemKind::TurnEnd {
                        stop_reason: StopReason::Cancelled,
                        ..
                    }
                ) {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(merged_usage);
    assert_eq!(
        first.side_question("After stop?", &[]).await.unwrap(),
        "The turn was interrupted."
    );
    let first_page = agent.list(None).await.unwrap();
    assert_eq!(first_page.sessions.len(), 1);
    assert_eq!(first_page.sessions[0].source, ThreadSource::Desktop);
    assert_eq!(first_page.sessions[0].created_at, Some(10_000));
    let second_page = agent.list(first_page.next_cursor).await.unwrap();
    assert_eq!(
        second_page.sessions[0].parent_native_id.as_deref(),
        Some("saved")
    );
    let history = agent.read("saved", None).await.unwrap();
    assert_eq!(history.items[0].id, "history-user");
    assert!(
        matches!(&history.items[1].kind, ItemKind::ToolCall(tool) if tool.kind == ToolKind::Edit
            && matches!(&tool.content[0], ToolContent::Diff { new_text: Some(text), unified: None, .. } if text == "added"))
    );
    assert!(
        matches!(&history.items[2].kind, ItemKind::ToolCall(tool) if tool.child_thread_ids == ["codex:child"])
    );
    let (sink, mut forked_events) = mpsc::unbounded_channel();
    let forked = agent
        .fork("saved", None, Some("history-turn"), sink)
        .await
        .unwrap();
    assert_eq!(forked.native_id(), "saved-fork");
    let options = forked.current_options().unwrap();
    assert!(options
        .iter()
        .any(|option| option.id == "permissions" && option.current_value == ":read-only"));
    assert!(options
        .iter()
        .any(|option| option.id == "approvalPolicy" && option.current_value == "never"));
    while recv(&mut forked_events).await != SessionEvent::Title("Forked".into()) {}
    assert_eq!(
        forked.side_question("From fork?", &[]).await.unwrap(),
        "Branched cleanly."
    );
    forked.detach().await;
    assert_eq!(
        forked.side_question("Closed?", &[]).await.unwrap_err().code,
        ErrorCode::AgentUnavailable
    );
    // The thread keeps showing the items of an earlier attachment, so a later one must not reuse
    // their IDs even when Codex counts its requests from the start again.
    let mut shown = Vec::new();
    for _ in 0..2 {
        let (sink, mut empty_events) = mpsc::unbounded_channel();
        let empty_thread = agent.attach("empty-thread", None, sink).await.unwrap();
        assert_eq!(
            empty_thread
                .side_question("No turns yet?", &[])
                .await
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        empty_thread.detach().await;
        loop {
            match recv(&mut empty_events).await {
                SessionEvent::Item(item) => match &item.kind {
                    ItemKind::Notice { .. } => shown.push(item.id),
                    ItemKind::Request(request) if request.resolution.is_none() => {
                        assert_eq!(request.request_id, "n:0");
                        shown.push(item.id);
                    }
                    ItemKind::Request(request) => {
                        assert_eq!(request.resolution, Some(RequestResolution::Cancelled));
                        assert_eq!(shown.last(), Some(&item.id));
                    }
                    _ => {}
                },
                SessionEvent::Closed { .. } => break,
                _ => {}
            }
        }
    }
    assert_eq!(shown.len(), 4);
    assert_eq!(shown.iter().collect::<BTreeSet<_>>().len(), 4, "{shown:?}");
    let (sink, mut resumed_events) = mpsc::unbounded_channel();
    let resumed = agent.attach("saved", None, sink).await.unwrap();
    assert_eq!(resumed.native_id(), "saved");
    while recv(&mut resumed_events).await != SessionEvent::Title("Renamed".into()) {}
    assert_eq!(
        resumed.side_question("From resume?", &[]).await.unwrap(),
        "Resumed cleanly."
    );
    assert_eq!(
        resumed
            .side_question("Tool attempt?", &[])
            .await
            .unwrap_err()
            .code,
        ErrorCode::Internal
    );
    assert_eq!(
        resumed
            .side_question("Blank answer?", &[])
            .await
            .unwrap_err()
            .code,
        ErrorCode::Internal
    );
    assert_eq!(
        resumed
            .side_question("Unsupported method?", &[])
            .await
            .unwrap_err()
            .code,
        ErrorCode::BadRequest
    );
    resumed.detach().await;
    loop {
        if let SessionEvent::Closed { error } = recv(&mut other_events).await {
            assert!(error.is_some());
            break;
        }
    }
    assert!(agent.info().await.error.is_none());
    let suggested = agent
        .suggest_title("saved", "G:\\folder\\path\nAudio folder transcription")
        .await
        .unwrap();
    assert_eq!(suggested, "Batch Audio Transcription");
    agent.shutdown().await;
    println!("Codex app-server fixture passed");
}

async fn test_info_rate_limits() {
    for scenario in [
        "rate-limits-error",
        "rate-limits-empty",
        "rate-limits-refresh",
    ] {
        let mut spec = SpawnSpec::new(env::current_exe().unwrap());
        spec.args.push(scenario.into());
        let agent = CodexAgent::from_spec(Some(spec));
        let first = agent.info().await;
        assert_eq!(
            first.rate_limits,
            [RateLimit {
                label: "Main (5h)".into(),
                used_percent: 7.0,
                resets_at: Some(60_000),
                detail: None,
            }]
        );
        assert!(first.rate_limits_updated_at.is_some_and(|ts| ts > 0));

        let refreshed = agent.info().await;
        assert_eq!(refreshed.auth.state, AuthState::Ok);
        assert_eq!(refreshed.error, None);
        if scenario == "rate-limits-refresh" {
            assert_eq!(
                refreshed
                    .rate_limits
                    .iter()
                    .map(|limit| limit.used_percent)
                    .collect::<Vec<_>>(),
                [0.0, 100.0]
            );
            assert!(refreshed.rate_limits_updated_at >= first.rate_limits_updated_at);
        } else {
            assert!(refreshed.rate_limits.is_empty());
            assert_eq!(refreshed.rate_limits_updated_at, None);
        }
        agent.shutdown().await;
    }
}

async fn recv(events: &mut mpsc::UnboundedReceiver<SessionEvent>) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap()
        .unwrap()
}
