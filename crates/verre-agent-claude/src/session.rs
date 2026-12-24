use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};
use tokio::sync::{oneshot, watch, Mutex as AsyncMutex};
use verre_agent_api::{
    async_trait,
    process::{Process, SpawnSpec, Stdout},
    AgentError, AgentOptions, EventSink, ItemDraft, Result, Session, SessionEvent, WireLog,
};
use verre_proto::{
    rpc::{ErrorCode, RewindFilesResult},
    ConfigCategory, ConfigChoice, ConfigOption, ContentBlock, InteractionRequest, ItemKind,
    NoticeLevel, PermissionOption, PermissionOptionKind, Question, QuestionChoice, RateLimit,
    RequestBody, RequestResolution, SideAnswer, SlashCommand, StopReason, ThreadStatus,
    ThreadUsage, TokenUsage,
};

use crate::{
    bad_request,
    context::{Context, Windows},
    events::Timeline,
    history, io_error, string, uuid,
};

const DISABLE_CHECKPOINTING: &str = "CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING";
const ENABLE_CHECKPOINTING: &str = "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING";
const DISABLE_DANGEROUS_RM_TIMEOUT: &str = "CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT";

/// Mirrors Claude Code CLI's two-minute countdown for critical-path `rm` safety prompts in
/// `bypassPermissions` mode so unattended sessions do not stall indefinitely.
pub(crate) const DANGEROUS_RM_TIMEOUT: Duration = Duration::from_secs(120);
const DANGEROUS_RM_MAX_TIMEOUTS: u8 = 3;

const NEW_CONVERSATION: &str = "clear";

/// How long Claude Code may start without a sign of progress.
const STARTUP_QUIET: Duration = Duration::from_secs(60);
/// The user's startup hooks may take longer. Claude Code ends each one at its own timeout, 10
/// minutes by default.
const STARTUP_LIMIT: Duration = Duration::from_secs(15 * 60);

pub(crate) struct ClaudeSession {
    id: String,
    process: Process,
    sink: EventSink,
    state: Mutex<State>,
    writes: AsyncMutex<()>,
}

#[derive(Default)]
struct State {
    timeline: Timeline,
    /// A turn started by Claude (e.g. a peer message) has no local prompt ID.
    prompts: VecDeque<Option<String>>,
    interrupted: bool,
    closed: bool,
    close_error: Option<String>,
    controls: HashMap<String, oneshot::Sender<Result<Value>>>,
    permissions: HashMap<String, Permission>,
    initialize: Value,
    model: String,
    mode: String,
    effort: String,
    /// The level Claude resolved from its settings, model and environment.
    applied_effort: Option<String>,
    speed: String,
    /// User-level `settings.json` allows native fast-mode opt-in (before `get_settings` check).
    native_fast_mode_candidate: bool,
    /// Resolved native fast-mode eligibility after consulting Claude's merged `get_settings`.
    native_fast_enabled: bool,
    commands: Vec<SlashCommand>,
    usage: ThreadUsage,
    context: Context,
    context_refresh: Option<watch::Sender<bool>>,
    has_native_title: bool,
    startup: Option<Startup>,
    dangerous_rm_timeout: Option<Duration>,
    unanswered_rm_timeouts: u8,
}

/// Claude Code answers `initialize` only after the user's `SessionStart` hooks finish.
struct Startup {
    /// Names of the hooks running now, by their ID.
    hooks: BTreeMap<String, String>,
    progress: Instant,
}

impl Startup {
    fn new() -> Self {
        Self {
            hooks: BTreeMap::new(),
            progress: Instant::now(),
        }
    }

    fn observe(&mut self, row: &Value) {
        let Some(id) = string(row, "hook_id") else {
            return;
        };
        match string(row, "subtype") {
            Some("hook_started") => {
                let name = string(row, "hook_name").unwrap_or("hook");
                self.hooks.insert(id.into(), name.into());
            }
            Some("hook_response") => {
                self.hooks.remove(id);
            }
            Some("hook_progress") => {}
            _ => return,
        }
        self.progress = Instant::now();
    }

    fn stalled(&self, now: Instant) -> bool {
        self.hooks.is_empty() && now.duration_since(self.progress) >= STARTUP_QUIET
    }

    fn timed_out(&self) -> String {
        match self.hooks.values().next() {
            Some(name) => format!(
                "Claude Code did not start because its {name} hook did not finish. Check the hooks in your Claude Code settings"
            ),
            None => "Claude Code did not finish starting in time".into(),
        }
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct Permission {
    /// Asked by a subagent, which can outlive the turn that started it.
    from_subagent: bool,
    request: InteractionRequest,
    input: Value,
    suggestions: Vec<Value>,
    decision_reason: Option<String>,
    draft: ItemDraft,
    timer: Option<AbortOnDrop>,
}

impl Permission {
    fn disarm_timer(&mut self) {
        if let Some(timer) = &mut self.timer {
            timer.disarm();
        }
    }
}

enum PermissionAction {
    Pending,
    AutoDenyAfter { id: String, timeout: Duration },
    AutoDenyNow { id: String, response: Value },
}

pub(crate) enum LaunchMode {
    New,
    Resume,
    Fork {
        source_id: String,
        at_message_id: Option<String>,
    },
}

pub(crate) struct LaunchConfig<'a> {
    pub(crate) projects: &'a Path,
    pub(crate) id: String,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) mode: LaunchMode,
    pub(crate) choices: BTreeMap<String, String>,
    pub(crate) dangerous_rm_timeout: Duration,
}

impl ClaudeSession {
    pub fn launch(
        mut spec: SpawnSpec,
        config: LaunchConfig<'_>,
        sink: EventSink,
    ) -> Result<Arc<Self>> {
        let LaunchConfig {
            projects,
            id,
            cwd,
            mode,
            choices,
            dangerous_rm_timeout,
        } = config;
        spec.cwd = cwd.or(spec.cwd);
        let resume = matches!(mode, LaunchMode::Resume | LaunchMode::Fork { .. });
        let native = crate::process_env::prepare_spawn_env(&mut spec, projects, resume);
        let dangerous_rm_timeout =
            (!disable_dangerous_rm_timeout(&spec)).then_some(dangerous_rm_timeout);
        let checkpointing_configured =
            crate::process_env::has_env_key(&spec.env, DISABLE_CHECKPOINTING)
                || crate::process_env::has_env_key(&spec.env, ENABLE_CHECKPOINTING)
                || crate::process_env::get_settings_env(&native.env, DISABLE_CHECKPOINTING)
                    .is_some()
                || crate::process_env::get_settings_env(&native.env, ENABLE_CHECKPOINTING)
                    .is_some();
        if !checkpointing_configured
            && std::env::var_os(DISABLE_CHECKPOINTING).is_none()
            && std::env::var_os(ENABLE_CHECKPOINTING).is_none()
        {
            spec.env.insert(ENABLE_CHECKPOINTING.into(), "true".into());
        }
        let native_fast_mode_candidate =
            native.fast_mode == Some(true) && native.fast_mode_per_session_opt_in != Some(true);
        let windows = native.context_windows(&spec);
        let settings_warning = native.warning;
        let extra_args = std::mem::take(&mut spec.args);
        spec.args.extend(
            [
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
            ]
            .into_iter()
            .map(Into::into),
        );
        match mode {
            LaunchMode::New => {
                spec.args.push("--session-id".into());
                spec.args.push((&id).into());
            }
            LaunchMode::Resume => {
                spec.args.push("--resume".into());
                spec.args.push((&id).into());
            }
            LaunchMode::Fork {
                source_id,
                at_message_id,
            } => {
                spec.args.push("--resume".into());
                spec.args.push(source_id.into());
                spec.args.push("--fork-session".into());
                if let Some(message_id) = at_message_id {
                    spec.args.push("--resume-session-at".into());
                    spec.args.push(message_id.into());
                }
                spec.args.push("--session-id".into());
                spec.args.push((&id).into());
            }
        }
        for (key, value) in &choices {
            if value.is_empty() || value.starts_with('-') {
                return Err(bad_request(format!(
                    "Invalid Claude option value for {key}"
                )));
            }
            let (flag, value) = match key.as_str() {
                "model" => ("--model", value.clone()),
                "mode" => ("--permission-mode", value.clone()),
                "effort" => ("--effort", value.clone()),
                "speed" => {
                    fast(value)?;
                    continue;
                }
                _ => return Err(bad_request(format!("Unknown Claude option: {key}"))),
            };
            spec.args.push(flag.into());
            spec.args.push(value.into());
        }
        spec.args.extend(extra_args);
        let wire_log = Arc::new(WireLog::default());
        if let Some(warning) = settings_warning {
            wire_log.record(verre_proto::RawDirection::Stderr, warning);
        }
        let (process, stdout) = Process::spawn(spec, wire_log)
            .map_err(|error| AgentError::new(ErrorCode::AgentUnavailable, error.to_string()))?;
        let mut state = State {
            model: choices
                .get("model")
                .cloned()
                .unwrap_or_else(|| "default".into()),
            mode: choices.get("mode").cloned().unwrap_or_default(),
            effort: choices.get("effort").cloned().unwrap_or_default(),
            applied_effort: None,
            speed: choices.get("speed").cloned().unwrap_or_default(),
            native_fast_mode_candidate,
            startup: Some(Startup::new()),
            dangerous_rm_timeout,
            ..State::default()
        };
        state.context.windows = windows;
        let session = Arc::new(Self {
            id,
            process,
            sink,
            state: Mutex::new(state),
            writes: AsyncMutex::new(()),
        });
        tokio::spawn(Self::receive(Arc::downgrade(&session), stdout));
        Ok(session)
    }

    pub(crate) fn context_windows(&self) -> Windows {
        self.state.lock().unwrap().context.windows.clone()
    }

    pub(crate) fn track_context(self: &Arc<Self>) {
        let mut state = self.state.lock().unwrap();
        if !supports_context_summary(&state.initialize) {
            self.process.wire_log().record(
                verre_proto::RawDirection::Stderr,
                "Claude context summaries unavailable for this version. Using message usage."
                    .into(),
            );
            return;
        }
        let (tx, mut rx) = watch::channel(true);
        state.context_refresh = Some(tx);
        rx.mark_changed();
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut warned = false;
            while rx.changed().await.is_ok() {
                if !*rx.borrow_and_update() {
                    continue;
                }
                let Some(session) = weak.upgrade() else { break };
                let reply = session
                    .control(
                        json!({"subtype":"get_context_usage","detail":"summary"}),
                        Duration::from_secs(15),
                    )
                    .await;
                let mut state = session.state.lock().unwrap();
                if state.closed {
                    break;
                }
                if reply
                    .as_ref()
                    .is_err_and(|err| err.message.starts_with("Unsupported control request"))
                {
                    state.context_refresh = None;
                    session.process.wire_log().record(
                        verre_proto::RawDirection::Stderr,
                        "Claude does not support get_context_usage. Using message usage.".into(),
                    );
                    break;
                }
                if rx.has_changed().unwrap_or(true) {
                    continue;
                }
                let last = state.usage.last_turn.clone().unwrap_or_default();
                if let Some(usage) = reply
                    .as_ref()
                    .ok()
                    .and_then(|r| state.context.summary(r, last))
                {
                    session.emit(state.update_usage(usage));
                } else if !warned {
                    warned = true;
                    session.process.wire_log().record(verre_proto::RawDirection::Stderr,
                        "Claude get_context_usage failed or returned invalid data. Using message usage.".into());
                }
            }
        });
    }

    pub async fn initialize(&self) -> Result<()> {
        self.initialize_inner(true).await
    }

    pub async fn initialize_probe(&self) -> Result<()> {
        self.initialize_inner(false).await
    }

    async fn settings(&self) -> Result<Value> {
        self.control(json!({"subtype":"get_settings"}), Duration::from_secs(15))
            .await
    }

    async fn wait_for_startup(&self, limit: Duration) -> Result<Value> {
        let started = Instant::now();
        let stalled = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let state = self.state.lock().unwrap();
                let Some(startup) = &state.startup else {
                    continue;
                };
                let now = Instant::now();
                if startup.stalled(now) || now.duration_since(started) >= limit {
                    return startup.timed_out();
                }
            }
        };
        let reply = tokio::select! {
            reply = self.control(json!({"subtype":"initialize"}), limit + STARTUP_QUIET) => reply,
            message = stalled => Err(AgentError::new(ErrorCode::AgentUnavailable, message)),
        };
        self.state.lock().unwrap().startup = None;
        reply
    }

    async fn initialize_inner(&self, apply_native_fast: bool) -> Result<()> {
        let limit = if apply_native_fast {
            STARTUP_LIMIT
        } else {
            STARTUP_QUIET
        };
        let reply = self.wait_for_startup(limit).await?;
        let (explicit_speed, check_native_fast) = {
            let mut state = self.state.lock().unwrap();
            if let Some(mode) = string(&reply, "current_permission_mode") {
                state.mode = mode.into();
            }
            state.commands = slash_commands(&reply["commands"]);
            state.initialize = reply;
            let explicit = (!state.speed.is_empty()).then(|| state.speed.clone());
            // Fast mode may be enabled by user or managed settings, so it is read from Claude's merged
            // settings, where project/local `fastMode: false` and `fastModePerSessionOptIn: true` count.
            let check_native = explicit.is_none()
                && state.initialize["fast_mode_state"] != "on"
                && state.initialize["fast_mode_disabled_reason"] == "sdk_opt_in_required";
            (explicit, check_native)
        };
        if check_native_fast || apply_native_fast {
            let candidate = self.state.lock().unwrap().native_fast_mode_candidate;
            let settings = self.settings().await;
            let effort = settings.as_ref().ok().and_then(applied_effort);
            self.state.lock().unwrap().applied_effort = effort;
            let enabled = match settings {
                _ if !check_native_fast => false,
                Ok(settings) => native_fast_mode_enabled_from_settings(&settings),
                Err(error) if error.message.starts_with("Unsupported control request") => candidate,
                Err(error) => {
                    self.process.wire_log().record(
                        verre_proto::RawDirection::Stderr,
                        format!(
                            "get_settings failed while checking fastMode: {}",
                            error.message
                        ),
                    );
                    false
                }
            };
            self.state.lock().unwrap().native_fast_enabled = enabled;
        }
        // Claude has no launch flag for fast mode other than `--settings`, which Verre never passes.
        if let Some(speed) = explicit_speed {
            let applied = self
                .control(
                    json!({"subtype":"apply_flag_settings","settings":{"fastMode":fast(&speed)?}}),
                    Duration::from_secs(15),
                )
                .await;
            if let Err(error) = applied {
                if !error.message.starts_with("Unsupported control request") {
                    return Err(error);
                }
            }
        } else if apply_native_fast {
            let should_opt_in = {
                let state = self.state.lock().unwrap();
                state.initialize["fast_mode_state"] != "on"
                    && state.effective_speed(&state.model, &BTreeMap::new()) == "fast"
            };
            if should_opt_in {
                match self
                    .control(
                        json!({"subtype":"apply_flag_settings","settings":{"fastMode":true}}),
                        Duration::from_secs(15),
                    )
                    .await
                {
                    Ok(_) => {
                        let mut state = self.state.lock().unwrap();
                        state.initialize["fast_mode_state"] = json!("on");
                        state.initialize["fast_mode_disabled_reason"] = Value::Null;
                    }
                    Err(error) => {
                        self.process.wire_log().record(
                            verre_proto::RawDirection::Stderr,
                            format!(
                                "apply_flag_settings fastMode opt-in failed: {}",
                                error.message
                            ),
                        );
                        self.state.lock().unwrap().native_fast_enabled = false;
                    }
                }
            }
        }
        let state = self.state.lock().unwrap();
        self.emit(SessionEvent::Options(state.options()));
        self.emit(SessionEvent::Commands(state.commands.clone()));
        Ok(())
    }

    /// Removes `target` and everything after it from the conversation. Claude refuses the request
    /// unless it names the newest user row.
    pub async fn rewind_conversation(&self, target: &str, newest: &[String]) -> Result<()> {
        let _writes = self.writes.lock().await;
        let mut refusal = "the message is not in the conversation".to_owned();
        for seen in newest {
            let reply = self
                .control(
                    json!({
                        "subtype":"rewind_conversation",
                        "target_message_uuid":target,
                        "last_seen_user_message_uuid":seen,
                    }),
                    Duration::from_secs(30),
                )
                .await
                .map_err(|error| {
                    if error.message.starts_with("Unsupported control request") {
                        bad_request(
                            "This Claude Code version cannot edit earlier messages. Update Claude Code and try again.",
                        )
                    } else {
                        error
                    }
                })?;
            if reply["rewound"] == true {
                return Ok(());
            }
            if let Some(error) = string(&reply, "error") {
                error.clone_into(&mut refusal);
            }
            if !matches!(
                string(&reply, "reason"),
                Some("stale_target" | "unseen_later_turn")
            ) {
                break;
            }
        }
        Err(bad_request(format!(
            "Claude Code could not go back to this message: {refusal}"
        )))
    }

    /// Lets Claude exit on its own so that it saves pending records first.
    pub async fn finish(&self) {
        self.process.close_stdin();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.process.wait()).await;
        let _ = self.process.stop().await;
    }

    pub fn has_native_title(&self) -> bool {
        self.state.lock().unwrap().has_native_title
    }

    /// Picks a fast Haiku model reported by this session's `initialize` response, if any.
    pub fn title_model(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        state.initialize["models"]
            .as_array()?
            .iter()
            .filter_map(|entry| string(entry, "value"))
            .find(|value| {
                let lower = value.to_ascii_lowercase();
                lower != "default" && lower.contains("haiku")
            })
            .map(str::to_owned)
    }

    pub async fn rename(&self, title: &str) -> Result<()> {
        self.control(
            json!({"subtype": "rename_session", "title": title, "source": "host"}),
            Duration::from_secs(15),
        )
        .await?;
        self.state.lock().unwrap().has_native_title = true;
        Ok(())
    }

    pub fn metadata(&self, selected: &BTreeMap<String, String>) -> (Value, AgentOptions) {
        let state = self.state.lock().unwrap();
        (
            json!({
                "claude_code_version": state.initialize["claude_code_version"],
                "account": {
                    "subscriptionType": state.initialize["account"]["subscriptionType"],
                    "apiProvider": state.initialize["account"]["apiProvider"],
                    "tokenSource": state.initialize["account"]["tokenSource"],
                    "apiKeySource": state.initialize["account"]["apiKeySource"],
                },
            }),
            AgentOptions {
                options: state.options_for(selected),
                commands: state.commands.clone(),
            },
        )
    }

    async fn write(&self, value: Value) -> Result<()> {
        self.process
            .send_line(value.to_string())
            .await
            .map_err(io_error)
    }

    async fn control(&self, request: Value, deadline: Duration) -> Result<Value> {
        let id = uuid()?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                let message = state
                    .close_error
                    .clone()
                    .unwrap_or_else(|| "Claude process closed".into());
                return Err(AgentError::new(ErrorCode::AgentUnavailable, message));
            }
            state.controls.insert(id.clone(), sender);
        }
        let pending = ControlWait { session: self, id };
        let operation = async {
            let request =
                json!({"type":"control_request","request_id":pending.id,"request":request});
            if let Err(error) = self.write(request).await {
                // The process exited before it read the request. Why it exited arrives once its
                // output ends, as the answer to every pending request.
                return match tokio::time::timeout(Duration::from_secs(5), receiver).await {
                    Ok(Ok(Err(closed))) => Err(closed),
                    _ => Err(error),
                };
            }
            receiver.await.map_err(|_| {
                let detail = self
                    .state
                    .lock()
                    .unwrap()
                    .close_error
                    .clone()
                    .unwrap_or_else(|| "Claude process closed".into());
                AgentError::new(ErrorCode::AgentUnavailable, detail)
            })?
        };
        tokio::time::timeout(deadline, operation)
            .await
            .map_err(|_| {
                AgentError::new(
                    ErrorCode::AgentUnavailable,
                    format!("Claude did not answer {}", request["subtype"]),
                )
            })?
    }

    async fn receive(weak: Weak<Self>, mut stdout: Stdout) {
        let mut failure = None;
        while let Some(line) = stdout.recv().await {
            let Some(session) = weak.upgrade() else {
                return;
            };
            match line {
                Ok(line) => {
                    if let Ok(row) = serde_json::from_str(&line) {
                        session.accept(&row).await;
                    }
                }
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            }
        }
        if let Some(session) = weak.upgrade() {
            if failure.is_none() {
                let detail = session.process.exit_detail().await;
                if !detail.is_empty() {
                    failure = Some(format!("Claude process closed{detail}"));
                } else {
                    failure = match session.process.stop().await {
                        Ok(status) if status.success() => None,
                        Ok(status) => Some(format!("Claude Code exited with {status}")),
                        Err(error) => Some(error.to_string()),
                    };
                }
            }
            let pending_controls = {
                let mut state = session.state.lock().unwrap();
                state.closed = true;
                state.close_error.clone_from(&failure);
                std::mem::take(&mut state.controls)
            };
            let close_message = failure
                .clone()
                .unwrap_or_else(|| "Claude process closed".into());
            for (_, sender) in pending_controls {
                let _ = sender.send(Err(AgentError::new(
                    ErrorCode::AgentUnavailable,
                    close_message.clone(),
                )));
            }
            let mut state = session.state.lock().unwrap();
            let mut events = Vec::new();
            state.timeline.finish_streams(&mut events);
            state.cancel_permissions(&mut events, |_| true);
            drop(state);
            for event in events {
                session.emit(event);
            }
            session.emit(SessionEvent::Closed { error: failure });
        }
    }

    async fn accept(self: &Arc<Self>, row: &Value) {
        let mut events = Vec::new();
        let mut unsupported = None;
        let mut auto_deny = None;
        {
            let mut state = self.state.lock().unwrap();
            if let Some(startup) = &mut state.startup {
                startup.observe(row);
            }
            match string(row, "type") {
                Some("control_response") => {
                    let response = &row["response"];
                    if let Some(sender) =
                        string(response, "request_id").and_then(|id| state.controls.remove(id))
                    {
                        let result = if response["subtype"] == "success" {
                            Ok(response["response"].clone())
                        } else {
                            Err(control_error(response))
                        };
                        let _ = sender.send(result);
                    }
                }
                Some("control_request") => {
                    let request = &row["request"];
                    if let Some(id) = string(row, "request_id") {
                        if request["subtype"] == "can_use_tool" {
                            match state.permission(id, request, &mut events) {
                                PermissionAction::Pending => {}
                                PermissionAction::AutoDenyAfter { id, timeout } => {
                                    let handle = tokio::spawn(Self::auto_deny_after(
                                        Arc::downgrade(self),
                                        id.clone(),
                                        timeout,
                                    ));
                                    if let Some(permission) = state.permissions.get_mut(&id) {
                                        permission.timer = Some(AbortOnDrop::new(handle));
                                    }
                                }
                                PermissionAction::AutoDenyNow { id, response } => {
                                    auto_deny = Some((id, response));
                                }
                            }
                        } else {
                            unsupported = Some(id);
                        }
                    }
                }
                Some("control_cancel_request") => {
                    if let Some(permission) =
                        string(row, "request_id").and_then(|id| state.permissions.remove(id))
                    {
                        events.push(resolved(permission, RequestResolution::Cancelled));
                        events.push(SessionEvent::Status(state.status()));
                    }
                }
                Some("assistant" | "user") => state.message(row, &mut events),
                Some("stream_event") => {
                    state.match_prompt(row);
                    if main_message(row) {
                        if let Some(usage) = state.context.stream(&row["event"]) {
                            events.push(state.update_usage(usage));
                            // Invalidate older replies now, but let the final result trigger its own query.
                            state.refresh_context(
                                row["event"]["delta"]["stop_reason"] != "end_turn",
                            );
                        }
                    }
                    state.timeline.stream(row, &mut events);
                }
                Some("result") if main_message(row) => {
                    state.result(row, &mut events);
                    state.refresh_context(true);
                }
                Some("result") => {}
                Some("system") => match string(row, "subtype") {
                    Some("status") if row["status"] == "requesting" && main_message(row) => {
                        if state.prompts.is_empty() {
                            self.process.begin_user_work();
                            state.prompts.push_back(None);
                            events.push(SessionEvent::Status(state.status()));
                        }
                    }
                    Some("init") => {
                        if let Some(model) = string(row, "model") {
                            if state.model == "default" {
                                state.model = model.into();
                            }
                            events.push(SessionEvent::Model(Some(model.into())));
                        }
                        if let Some(mode) = string(row, "permissionMode") {
                            state.mode = mode.into();
                        }
                        if row["slash_commands"].is_array() {
                            let mut commands = slash_commands(&row["slash_commands"])
                                .into_iter()
                                .map(|command| {
                                    state
                                        .commands
                                        .iter()
                                        .find(|known| known.name == command.name)
                                        .cloned()
                                        .unwrap_or(command)
                                })
                                .collect::<Vec<_>>();
                            // This list has no aliases, which Claude runs all the same.
                            for known in &state.commands {
                                if known.leaves_thread.is_some() && !commands.contains(known) {
                                    commands.push(known.clone());
                                }
                            }
                            if commands != state.commands {
                                state.commands = commands;
                                events.push(SessionEvent::Commands(state.commands.clone()));
                            }
                        }
                        events.push(SessionEvent::Options(state.options()));
                    }
                    Some("commands_changed") => {
                        state.commands = slash_commands(&row["commands"]);
                        events.push(SessionEvent::Commands(state.commands.clone()));
                    }
                    Some("session_title_changed") => {
                        if let Some(title) = string(row, "title").filter(|title| !title.is_empty())
                        {
                            state.has_native_title = true;
                            events.push(SessionEvent::Title(title.into()));
                        }
                    }
                    kind => {
                        if matches!(kind, Some("compact_boundary" | "microcompact_boundary"))
                            && main_message(row)
                        {
                            if let (Some(used), Some(mut last)) =
                                (state.context.compacted(row), state.usage.last_turn.clone())
                            {
                                last.context_used = Some(used);
                                events.push(state.update_usage(last));
                            }
                            state.refresh_context(true);
                        }
                        state
                            .timeline
                            .notice(row, string(row, "parent_tool_use_id"), &mut events);
                    }
                },
                Some("rate_limit_event") => state.rate_limit(row, &mut events),
                Some("auth_status") if row["error"].is_string() => {
                    events.push(SessionEvent::Status(ThreadStatus::Error));
                    let ids: Vec<_> = state.controls.drain().map(|(_, sender)| sender).collect();
                    for reply in ids {
                        let _ = reply.send(Err(AgentError::new(
                            ErrorCode::AuthRequired,
                            "Claude Code requires authentication",
                        )));
                    }
                }
                Some("auth_status" | "keep_alive") => {}
                kind => verre_agent_api::drift::report("claude", "stream row", kind),
            }
            for event in events {
                self.emit(event);
            }
        }
        if let Some((id, response)) = auto_deny {
            let _ = self
                .write(json!({"type":"control_response","response":{
                    "subtype":"success","request_id":id,"response":response
                }}))
                .await;
        }
        if let Some(id) = unsupported {
            let _ = self
                .write(json!({"type":"control_response","response":{
                    "subtype":"error","request_id":id,"error":"Unsupported host control request"
                }}))
                .await;
        }
    }

    async fn auto_deny_after(weak: Weak<Self>, request_id: String, timeout: Duration) {
        tokio::time::sleep(timeout).await;
        let Some(session) = weak.upgrade() else {
            return;
        };
        let (permission, answer) = {
            let mut state = session.state.lock().unwrap();
            if state.closed {
                return;
            }
            let Some(mut permission) = state.permissions.remove(&request_id) else {
                return;
            };
            // Avoid aborting this running task when `permission` drops.
            permission.disarm_timer();
            let answer = auto_deny_response(
                permission.request.call_id.as_deref(),
                permission.decision_reason.as_deref(),
                false,
            );
            (permission, answer)
        };
        let sent = session
            .write(json!({"type":"control_response","response":{
                "subtype":"success","request_id":request_id,"response":answer
            }}))
            .await;
        let mut state = session.state.lock().unwrap();
        if sent.is_ok() {
            state.unanswered_rm_timeouts = state.unanswered_rm_timeouts.saturating_add(1);
            let status = state.status();
            drop(state);
            session.emit(resolved(permission, RequestResolution::TimedOut));
            session.emit(SessionEvent::Status(status));
        } else if !state.closed && !state.prompts.is_empty() {
            state.permissions.insert(request_id, permission);
        }
    }

    fn emit(&self, event: SessionEvent) {
        let _ = self.sink.send(event);
    }
}

struct ControlWait<'session> {
    session: &'session ClaudeSession,
    id: String,
}

impl Drop for ControlWait<'_> {
    fn drop(&mut self) {
        self.session.state.lock().unwrap().controls.remove(&self.id);
    }
}

#[async_trait]
impl Session for ClaudeSession {
    fn native_id(&self) -> &str {
        &self.id
    }

    fn current_options(&self) -> Option<Vec<ConfigOption>> {
        Some(self.state.lock().unwrap().options())
    }

    async fn send(&self, content: Vec<ContentBlock>) -> Result<()> {
        let blocks = prompt_blocks(&content)?;
        if let Some(command) = self.state.lock().unwrap().thread_leaving_command(&content) {
            return Err(bad_request(format!(
                "/{command} starts another Claude Code conversation, which this thread cannot follow. Start a new thread instead"
            )));
        }
        let id = uuid()?;
        let _writes = self.writes.lock().await;
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return Err(AgentError::new(
                    ErrorCode::AgentUnavailable,
                    "Claude process closed",
                ));
            }
            let active = state.timeline.turn.clone();
            state.unanswered_rm_timeouts = 0;
            state.prompts.push_back(Some(id.clone()));
            let mut events = Vec::new();
            state.timeline.user(&id, content, &mut events);
            state.timeline.turn = state.current_prompt().cloned().or(active);
            for event in events {
                self.emit(event);
            }
            self.emit(SessionEvent::Status(state.status()));
        }
        self.process.begin_user_work();
        let sent = self
            .write(json!({
                "type":"user","uuid":id,"session_id":self.id,"parent_tool_use_id":null,
                "message":{"role":"user","content":blocks}
            }))
            .await;
        if sent.is_err() {
            let mut state = self.state.lock().unwrap();
            state.prompts.retain(|prompt| prompt.as_ref() != Some(&id));
            state.timeline.turn = state.current_prompt().cloned();
            self.emit(SessionEvent::Status(ThreadStatus::Error));
        }
        sent
    }

    async fn interrupt(&self) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            state.interrupted = !state.prompts.is_empty();
        }
        if let Err(error) = self
            .control(json!({"subtype":"interrupt"}), Duration::from_secs(15))
            .await
        {
            self.state.lock().unwrap().interrupted = false;
            return Err(error);
        }
        Ok(())
    }

    async fn set_option(&self, option_id: &str, value: &str) -> Result<Vec<ConfigOption>> {
        if value.is_empty() {
            return Err(bad_request("Claude option value cannot be empty"));
        }
        let _writes = self.writes.lock().await;
        let request = match option_id {
            "model" => json!({"subtype":"set_model","model":value}),
            "mode" => json!({"subtype":"set_permission_mode","mode":value}),
            "effort" => {
                let state = self.state.lock().unwrap();
                if state.status() != ThreadStatus::Idle {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "Wait for the current turn to finish before changing effort",
                    ));
                }
                if !state.options().iter().any(|option| {
                    option.id == "effort"
                        && option.choices.iter().any(|choice| choice.value == value)
                }) {
                    return Err(bad_request(
                        "Effort level is unavailable for the current model",
                    ));
                }
                json!({"subtype":"apply_flag_settings","settings":{"effortLevel":value}})
            }
            "speed" => {
                let state = self.state.lock().unwrap();
                if state.status() != ThreadStatus::Idle {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "Wait for the current turn to finish before changing speed",
                    ));
                }
                if !state.options().iter().any(|option| option.id == "speed") {
                    return Err(bad_request(
                        "Fast mode is unavailable for the current model",
                    ));
                }
                json!({"subtype":"apply_flag_settings","settings":{"fastMode":fast(value)?}})
            }
            _ => return Err(bad_request(format!("Unknown Claude option: {option_id}"))),
        };
        self.control(request, Duration::from_secs(15)).await?;
        let effort = match option_id {
            // Each model has its own default level.
            "model" => Some(self.settings().await.ok().as_ref().and_then(applied_effort)),
            "effort" => Some(Some(value.to_owned())),
            _ => None,
        };
        let mut state = self.state.lock().unwrap();
        if let Some(effort) = effort {
            state.applied_effort = effort;
        }
        match option_id {
            "model" => {
                value.clone_into(&mut state.model);
                self.emit(SessionEvent::Model(Some(value.to_owned())));
                state.refresh_context(true);
            }
            "mode" => {
                value.clone_into(&mut state.mode);
                state.unanswered_rm_timeouts = 0;
            }
            "effort" => value.clone_into(&mut state.effort),
            "speed" => value.clone_into(&mut state.speed),
            _ => unreachable!(),
        }
        let options = state.options();
        self.emit(SessionEvent::Options(options.clone()));
        Ok(options)
    }

    async fn respond(&self, request_id: &str, resolution: RequestResolution) -> Result<()> {
        let _writes = self.writes.lock().await;
        let (permission, answer) = {
            let mut state = self.state.lock().unwrap();
            let permission = state.permissions.get(request_id).ok_or_else(|| {
                AgentError::new(
                    ErrorCode::NotFound,
                    "Claude permission request is no longer pending",
                )
            })?;
            let answer = permission.answer(&resolution)?;
            (state.permissions.remove(request_id).unwrap(), answer)
        };
        let sent = self
            .write(json!({"type":"control_response","response":{
                "subtype":"success","request_id":request_id,"response":answer
            }}))
            .await;
        let mut state = self.state.lock().unwrap();
        if sent.is_ok() {
            state.unanswered_rm_timeouts = 0;
            self.emit(resolved(permission, resolution));
            self.emit(SessionEvent::Status(state.status()));
        } else if !state.closed && !state.prompts.is_empty() {
            state.permissions.insert(request_id.into(), permission);
        }
        sent
    }

    async fn rewind_files(
        &self,
        user_message_id: &str,
        dry_run: bool,
    ) -> Result<RewindFilesResult> {
        history::validate_id(user_message_id)
            .map_err(|_| bad_request("Invalid Claude user-message UUID"))?;
        let _writes = self.writes.lock().await;
        if self.state.lock().unwrap().status() != ThreadStatus::Idle {
            return Err(AgentError::new(
                ErrorCode::Busy,
                "Wait for the current turn to finish before rewinding files",
            ));
        }
        let reply = self
            .control(
                json!({"subtype":"rewind_files","user_message_id":user_message_id,"dry_run":dry_run}),
                Duration::from_secs(30),
            )
            .await?;
        // A real rewind has already changed the files when Claude answers, so only `canRewind`
        // decides the outcome and a detail field Verre cannot read is dropped, not reported.
        let can_rewind = reply
            .get("canRewind")
            .and_then(Value::as_bool)
            .ok_or_else(|| AgentError::new(ErrorCode::Internal, "Invalid Claude rewind result"))?;
        let files_changed = reply
            .get("filesChanged")
            .and_then(Value::as_array)
            .map(|files| {
                files
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(RewindFilesResult {
            can_rewind,
            dry_run,
            error: string(&reply, "error").map(str::to_owned),
            files_changed,
            insertions: reply.get("insertions").and_then(Value::as_u64),
            deletions: reply.get("deletions").and_then(Value::as_u64),
            skipped_links: reply
                .get("skippedLinks")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        })
    }

    async fn side_question(&self, question: &str, earlier: &[SideAnswer]) -> Result<String> {
        let mut request = json!({"subtype":"side_question","question":question});
        if !earlier.is_empty() {
            request["history"] = earlier
                .iter()
                .map(|side| json!({"question":side.question,"response":side.answer}))
                .collect();
        }
        let reply = self.control(request, Duration::from_secs(12 * 60)).await?;
        string(&reply, "response")
            .map(str::to_owned)
            .ok_or_else(|| AgentError::new(ErrorCode::Internal, "Claude Code gave no answer"))
    }

    async fn detach(&self) {
        let _ = self.process.stop().await;
    }

    fn wire_log(&self) -> Arc<WireLog> {
        self.process.wire_log()
    }

    fn background_processes(&self) -> usize {
        self.process.background_processes()
    }
}

fn main_message(row: &Value) -> bool {
    row["parent_tool_use_id"].is_null() && row["isSidechain"] != true
}

impl State {
    fn refresh_context(&self, query: bool) {
        if let Some(refresh) = &self.context_refresh {
            let _ = refresh.send(query);
        }
    }

    /// Claude moves its process to another session ID on this command. The thread would go on under
    /// the old one, and lose everything after the command once the process is released.
    fn thread_leaving_command<'a>(&self, content: &'a [ContentBlock]) -> Option<&'a str> {
        let typed = content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => {
                text.strip_prefix('/')?.split(char::is_whitespace).next()
            }
            _ => None,
        })?;
        self.commands
            .iter()
            .any(|command| command.leaves_thread == Some(true) && command.name == typed)
            .then_some(typed)
    }

    fn current_prompt(&self) -> Option<&String> {
        self.prompts.front().and_then(Option::as_ref)
    }

    fn status(&self) -> ThreadStatus {
        if !self.permissions.is_empty() {
            ThreadStatus::AwaitingInput
        } else if !self.prompts.is_empty() {
            ThreadStatus::Running
        } else {
            ThreadStatus::Idle
        }
    }

    fn message(&mut self, row: &Value, events: &mut Vec<SessionEvent>) {
        self.match_prompt(row);
        if row["type"] == "assistant" && main_message(row) {
            if let Some(usage) = self.context.assistant(row, true) {
                if !self.context.streaming() {
                    events.push(self.update_usage(usage));
                    self.refresh_context(true);
                }
            }
        }
        self.timeline
            .message(row, string(row, "parent_tool_use_id"), events);
        if row["error"] == "authentication_failed" {
            events.push(SessionEvent::AuthRequired);
        }
    }

    fn match_prompt(&mut self, row: &Value) {
        if !main_message(row) {
            return;
        }
        let id = if row["type"] == "user" && row["isReplay"] == true {
            string(row, "uuid")
        } else {
            string(row, "user_message_uuid")
        };
        if let Some(index) = id.and_then(|id| {
            self.prompts
                .iter()
                .position(|prompt| prompt.as_deref() == Some(id))
        }) {
            self.prompts.drain(1..index + 1);
        }
    }

    fn options(&self) -> Vec<ConfigOption> {
        self.options_for(&BTreeMap::new())
    }

    /// Claude says why fast mode cannot serve. Choosing Fast supplies the SDK opt-in, and a pending
    /// check may still pass; any other reason blocks it.
    fn fast_mode_possible(&self) -> bool {
        self.fast_mode_block().is_none()
    }

    fn find_model<'a>(&'a self, name: &str) -> Option<&'a Value> {
        let models = self.initialize["models"].as_array()?;
        models
            .iter()
            .find(|model| model["value"] == name)
            .or_else(|| models.iter().find(|model| model["resolvedModel"] == name))
    }

    fn model_supports_fast_mode(&self, name: &str) -> bool {
        self.find_model(name)
            .is_some_and(|model| model["supportsFastMode"] == true)
    }

    fn effective_speed<'a>(
        &'a self,
        model_name: &str,
        selected: &'a BTreeMap<String, String>,
    ) -> &'a str {
        if let Some(explicit) = selected
            .get("speed")
            .or(Some(&self.speed).filter(|speed| !speed.is_empty()))
        {
            return explicit.as_str();
        }
        if self.initialize["fast_mode_state"] == "on" {
            return "fast";
        }
        if self.native_fast_enabled
            && self.initialize["fast_mode_disabled_reason"] == "sdk_opt_in_required"
            && self.model_supports_fast_mode(model_name)
        {
            return "fast";
        }
        "standard"
    }

    fn fast_mode_block(&self) -> Option<&str> {
        self.initialize["fast_mode_disabled_reason"]
            .as_str()
            .filter(|reason| !matches!(*reason, "sdk_opt_in_required" | "pending"))
    }

    fn fast_mode_report(&self) -> (Value, Value) {
        (
            self.initialize["fast_mode_state"].clone(),
            self.initialize["fast_mode_disabled_reason"].clone(),
        )
    }

    fn options_for(&self, selected: &BTreeMap<String, String>) -> Vec<ConfigOption> {
        let current_model = selected.get("model").unwrap_or(&self.model);
        let mode = selected.get("mode").unwrap_or(&self.mode);
        let mut options = Vec::new();
        let models = self.initialize["models"].as_array();
        if let Some(models) = models {
            let choices = models
                .iter()
                .filter_map(|model| {
                    let value = string(model, "value")?;
                    Some(ConfigChoice {
                        value: value.into(),
                        name: string(model, "displayName").unwrap_or(value).into(),
                        description: string(model, "description").map(str::to_owned),
                        group: None,
                        danger: false,
                    })
                })
                .collect();
            options.push(option(
                "model",
                "Model",
                ConfigCategory::Model,
                current_model,
                choices,
            ));
            let model = self.find_model(current_model);
            let levels = model.and_then(|model| model["supportedEffortLevels"].as_array());
            if let Some(levels) = levels.filter(|levels| !levels.is_empty()) {
                let current = selected.get("effort").unwrap_or(&self.effort);
                let default = model.and_then(|model| model["defaultEffortLevel"].as_str());
                let effort_value = levels
                    .iter()
                    .find(|level| level.as_str() == Some(current))
                    .and_then(Value::as_str)
                    .or(default)
                    .unwrap_or("default");
                let mut choices: Vec<_> = levels
                    .iter()
                    .filter_map(Value::as_str)
                    .map(choice)
                    .collect();
                if !choices.iter().any(|choice| choice.value == effort_value) {
                    choices.insert(0, choice(effort_value));
                }
                options.push(option(
                    "effort",
                    "Effort",
                    ConfigCategory::ThoughtLevel,
                    effort_value,
                    choices,
                ));
            }
            let current = self.effective_speed(current_model, selected);
            if model.is_some_and(|model| model["supportsFastMode"] == true)
                && (current == "fast" || self.fast_mode_possible())
            {
                options.push(option(
                    "speed",
                    "Speed",
                    ConfigCategory::Other,
                    current,
                    vec![
                        named("standard", "Standard"),
                        ConfigChoice {
                            description: self.fast_mode_block().map(|reason| {
                                format!("Claude Code reports fast mode is unavailable ({reason})")
                            }),
                            ..named("fast", "Fast")
                        },
                    ],
                ));
            }
        }
        if !mode.is_empty() {
            let modes = [
                "default",
                "manual",
                "acceptEdits",
                "plan",
                "dontAsk",
                "auto",
                "bypassPermissions",
            ];
            let mut choices: Vec<_> = modes.into_iter().map(choice).collect();
            if !modes.contains(&mode.as_str()) {
                choices.push(choice(mode));
            }
            options.push(option(
                "mode",
                "Permission mode",
                ConfigCategory::Mode,
                mode,
                choices,
            ));
        }
        verre_agent_api::normalize_option_danger(&mut options);
        options
    }

    fn permission(
        &mut self,
        id: &str,
        source: &Value,
        events: &mut Vec<SessionEvent>,
    ) -> PermissionAction {
        let tool = string(source, "tool_name").unwrap_or("Tool");
        let input = source.get("input").cloned().unwrap_or_else(|| json!({}));
        let decision_reason = string(source, "decision_reason").map(str::to_owned);
        let suggestions = source["permission_suggestions"]
            .as_array()
            .filter(|suggestions| {
                !suggestions.is_empty() && source["suppress_always_allow_rule"] != true
            })
            .cloned()
            .unwrap_or_default();
        let is_question = tool == "AskUserQuestion";
        let is_plan = matches!(tool, "ExitPlanMode" | "EnterPlanMode");
        let title = match tool {
            "AskUserQuestion" => "Claude needs an answer".to_owned(),
            "ExitPlanMode" => "Approve Claude's plan".to_owned(),
            "EnterPlanMode" => "Allow Claude to enter plan mode".to_owned(),
            _ => format!("Allow {tool}?"),
        };
        let detail = if is_question {
            decision_reason.clone()
        } else {
            let payload = ["plan", "command", "file_path"]
                .into_iter()
                .find_map(|key| string(&input, key))
                .map(str::to_owned)
                .unwrap_or_else(|| input.to_string());
            Some(
                match decision_reason
                    .as_deref()
                    .or_else(|| string(source, "blocked_path"))
                {
                    Some(reason) => format!("{reason}\n\n{payload}"),
                    None => payload,
                },
            )
        };
        let body = if is_question {
            let questions = input["questions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|question| {
                    let text = string(question, "question")?;
                    Some(Question {
                        id: text.into(),
                        header: string(question, "header").map(str::to_owned),
                        text: text.into(),
                        choices: question["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|option| {
                                Some(QuestionChoice {
                                    label: string(option, "label")?.into(),
                                    description: string(option, "description").map(str::to_owned),
                                })
                            })
                            .collect(),
                        multi_select: question["multiSelect"] == true,
                        allow_free_text: true,
                        required: true,
                    })
                })
                .collect();
            RequestBody::Questions { questions }
        } else {
            let mut options = vec![permission_option(
                "allow",
                if is_plan { "Approve" } else { "Allow once" },
                PermissionOptionKind::AllowOnce,
            )];
            if !suggestions.is_empty() {
                options.push(permission_option(
                    "always",
                    "Always allow (Claude's suggested rules)",
                    PermissionOptionKind::AllowAlways,
                ));
            }
            options.push(permission_option(
                "deny",
                "Deny",
                PermissionOptionKind::RejectOnce,
            ));
            RequestBody::Permission { options }
        };
        let call_id = string(source, "tool_use_id").map(str::to_owned);
        let timed_removal = self
            .dangerous_rm_timeout
            .filter(|_| is_bypass_dangerous_removal(&self.mode, source));
        if timed_removal.is_some() && self.unanswered_rm_timeouts >= DANGEROUS_RM_MAX_TIMEOUTS {
            let request = InteractionRequest {
                request_id: id.into(),
                call_id: call_id.clone(),
                title,
                detail,
                body,
                blocking: true,
                expires_at: None,
                resolution: Some(RequestResolution::TimedOut),
            };
            let draft =
                self.timeline
                    .draft(format!("request:{id}"), None, ItemKind::Request(request));
            events.push(SessionEvent::Item(draft));
            return PermissionAction::AutoDenyNow {
                id: id.into(),
                response: auto_deny_response(call_id.as_deref(), decision_reason.as_deref(), true),
            };
        }
        let expires_at = timed_removal.map(|timeout| {
            now_ms().saturating_add(timeout.as_millis().min(i64::MAX as u128) as i64)
        });
        let request = InteractionRequest {
            request_id: id.into(),
            call_id,
            title,
            detail,
            body,
            blocking: true,
            expires_at,
            resolution: None,
        };
        let draft = self.timeline.draft(
            format!("request:{id}"),
            None,
            ItemKind::Request(request.clone()),
        );
        self.permissions.insert(
            id.into(),
            Permission {
                from_subagent: string(source, "agent_id").is_some(),
                request,
                input,
                suggestions,
                decision_reason,
                draft: draft.clone(),
                timer: None,
            },
        );
        events.push(SessionEvent::Item(draft));
        events.push(SessionEvent::Status(ThreadStatus::AwaitingInput));
        match timed_removal {
            Some(timeout) => PermissionAction::AutoDenyAfter {
                id: id.into(),
                timeout,
            },
            None => PermissionAction::Pending,
        }
    }

    fn cancel_permissions(
        &mut self,
        events: &mut Vec<SessionEvent>,
        ended: impl Fn(&Permission) -> bool,
    ) {
        for (_, permission) in self
            .permissions
            .extract_if(|_, permission| ended(permission))
        {
            events.push(resolved(permission, RequestResolution::Cancelled));
        }
    }

    fn update_usage(&mut self, last: TokenUsage) -> SessionEvent {
        if let Some(total) = &mut self.usage.total {
            total.context_window = last.context_window;
        }
        self.usage.last_turn = Some(last);
        SessionEvent::Usage(self.usage.clone())
    }

    fn result(&mut self, row: &Value, events: &mut Vec<SessionEvent>) {
        if let Some(state) = row.get("fast_mode_state").filter(|state| state.is_string()) {
            let fast_before = self.fast_mode_report();
            self.initialize["fast_mode_state"] = state.clone();
            self.initialize["fast_mode_disabled_reason"] = row["fast_mode_disabled_reason"].clone();
            if self.fast_mode_report() != fast_before {
                events.push(SessionEvent::Options(self.options()));
            }
        }
        self.timeline.finish_streams(events);
        // Claude withdraws a subagent's request itself with `control_cancel_request`.
        self.cancel_permissions(events, |permission| !permission.from_subagent);
        let error = row["is_error"] == true
            || string(row, "subtype").is_some_and(|kind| kind.starts_with("error"));
        let shown_error = self.timeline.take_api_error();
        let interrupted = self.timeline.take_interrupted();
        let cancelled = std::mem::take(&mut self.interrupted)
            || interrupted
            || row["stop_reason"] == "cancelled";
        let reason = if cancelled {
            StopReason::Cancelled
        } else {
            match string(row, "stop_reason") {
                Some("max_tokens" | "model_context_window_exceeded") => StopReason::MaxTokens,
                Some("refusal") => StopReason::Refusal,
                _ if error => StopReason::Error,
                _ => StopReason::EndTurn,
            }
        };
        let confirmed = self.current_prompt().is_some()
            && row["subtype"] == "success"
            && !matches!(reason, StopReason::Error | StopReason::Cancelled);
        self.context.result(row);
        let mut usage_this_turn = row["usage"].as_object().map(|_| token_usage(&row["usage"]));
        let total = row["modelUsage"]
            .as_object()
            .filter(|models| !models.is_empty())
            .map(|models| {
                models.values().fold(TokenUsage::default(), |total, model| {
                    let cached = model["cacheReadInputTokens"].as_u64();
                    let created = model["cacheCreationInputTokens"].as_u64();
                    accumulate_usage(
                        &total,
                        &TokenUsage {
                            input: add_tokens(
                                add_tokens(model["inputTokens"].as_u64(), cached),
                                created,
                            ),
                            cached_input: cached,
                            output: model["outputTokens"].as_u64(),
                            reasoning: model["thinkingTokens"].as_u64(),
                            ..TokenUsage::default()
                        },
                    )
                })
            });
        if total.is_some() || usage_this_turn.is_some() {
            self.usage.total = total.or_else(|| {
                let turn = usage_this_turn.as_ref()?;
                Some(accumulate_usage(
                    self.usage.total.as_ref().unwrap_or(&TokenUsage::default()),
                    turn,
                ))
            });
        }
        if let Some(request) = self.context.last.take() {
            let turn = usage_this_turn.get_or_insert_with(TokenUsage::default);
            turn.context_used = request.context_used;
            turn.context_window = request.context_window;
        } else if let (Some(turn), Some(previous)) = (&mut usage_this_turn, &self.usage.last_turn) {
            turn.context_used = previous.context_used;
            turn.context_window = previous.context_window;
        }
        if let Some(last) = &usage_this_turn {
            events.push(self.update_usage(last.clone()));
        } else if self.usage.total.is_some() {
            events.push(SessionEvent::Usage(self.usage.clone()));
        }
        let mut run = self.timeline.take_run();
        if run.model.is_some() && run.effort.is_none() {
            run.effort.clone_from(&self.applied_effort);
        }
        let assistant_uuid = self.timeline.take_last_assistant_uuid();
        let id = string(row, "uuid")
            .or(self.timeline.turn.as_deref())
            .unwrap_or("claude");
        if error && !cancelled {
            let errors = row["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            let text = if errors.is_empty() {
                string(row, "result")
                    .unwrap_or("Claude Code turn failed")
                    .into()
            } else {
                errors.join("\n")
            };
            if shown_error.as_deref().map(str::trim) != Some(text.trim()) {
                events.push(SessionEvent::Item(self.timeline.draft(
                    format!("error:{id}"),
                    None,
                    ItemKind::Notice {
                        level: NoticeLevel::Error,
                        text,
                        detail: None,
                    },
                )));
            }
        }
        let turn = assistant_uuid
            .as_deref()
            .or_else(|| self.timeline.turn.as_deref().filter(|_| cancelled))
            .unwrap_or(id);
        let mut turn_end = self.timeline.draft(
            format!("turn:{turn}"),
            None,
            ItemKind::TurnEnd {
                stop_reason: reason,
                usage: usage_this_turn,
                duration_ms: row["duration_ms"].as_u64(),
                run,
            },
        );
        turn_end.turn_id = assistant_uuid.or_else(|| self.timeline.turn.clone());
        let end_item_id = turn_end.id.clone();
        events.push(SessionEvent::Item(turn_end));
        if confirmed {
            events.push(SessionEvent::TurnConfirmed { end_item_id });
        }
        self.prompts.pop_front();
        self.timeline.turn = self.current_prompt().cloned();
        events.push(SessionEvent::Status(
            if error && !cancelled && self.prompts.is_empty() {
                ThreadStatus::Error
            } else {
                self.status()
            },
        ));
    }

    fn rate_limit(&mut self, row: &Value, events: &mut Vec<SessionEvent>) {
        let rate = &row["rate_limit_info"];
        let windows: Vec<(&str, &Value)> = match rate["unifiedWindows"].as_object() {
            Some(windows) => windows
                .iter()
                .map(|(label, window)| (label.as_str(), window))
                .collect(),
            None => string(rate, "rateLimitType")
                .map(|label| vec![(label, rate)])
                .unwrap_or_default(),
        };
        let mut changed = false;
        for (label, window) in windows {
            let Some(used_percent) = window["utilization"]
                .as_f64()
                .map(|fraction| fraction.clamp(0.0, 1.0) * 100.0)
                .or_else(|| (window["status"] == "rejected").then_some(100.0))
            else {
                continue;
            };
            self.usage.rate_limits.retain(|entry| entry.label != label);
            self.usage.rate_limits.push(RateLimit {
                label: label.into(),
                used_percent,
                resets_at: window["resetsAt"]
                    .as_i64()
                    .map(|seconds| seconds.saturating_mul(1000)),
                detail: None,
            });
            changed = true;
        }
        if changed {
            events.push(SessionEvent::Usage(self.usage.clone()));
        } else {
            let shape = match rate.get("unifiedWindows") {
                Some(windows) if windows.is_object() => "unifiedWindows",
                Some(_) => "invalid-unifiedWindows",
                None if rate.is_object() => "legacy",
                None => "missing-rate-limit-info",
            };
            verre_agent_api::drift::report("claude", "rate_limit_event", Some(shape));
        }
    }
}

impl Permission {
    fn answer(&self, resolution: &RequestResolution) -> Result<Value> {
        let tool_id = &self.request.call_id;
        if matches!(resolution, RequestResolution::Cancelled) {
            return Ok(
                json!({"behavior":"deny","message":"Cancelled by user","toolUseID":tool_id}),
            );
        }
        match (&self.request.body, resolution) {
            (RequestBody::Permission { options }, RequestResolution::Selected { option_id }) => {
                let selected = options
                    .iter()
                    .find(|option| &option.id == option_id)
                    .ok_or_else(|| bad_request("Unknown Claude permission option"))?;
                match selected.kind {
                    PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways => {
                        let mut response = json!({"behavior":"allow","updatedInput":self.input,"toolUseID":tool_id});
                        if selected.kind == PermissionOptionKind::AllowAlways {
                            response["updatedPermissions"] = json!(self.suggestions);
                        }
                        Ok(response)
                    }
                    _ => Ok(
                        json!({"behavior":"deny","message":"Denied by user","toolUseID":tool_id}),
                    ),
                }
            }
            (RequestBody::Questions { questions }, RequestResolution::Answered { answers }) => {
                let mut input = self.input.as_object().cloned().unwrap_or_default();
                let mut output = serde_json::Map::new();
                for question in questions {
                    let values = answers
                        .get(&question.id)
                        .filter(|values| {
                            !values.is_empty() && (question.multi_select || values.len() == 1)
                        })
                        .ok_or_else(|| {
                            bad_request(format!("Missing or invalid answer for {}", question.text))
                        })?;
                    output.insert(question.text.clone(), json!(values.join(", ")));
                }
                input.insert("answers".into(), Value::Object(output));
                Ok(json!({"behavior":"allow","updatedInput":input,"toolUseID":tool_id}))
            }
            _ => Err(bad_request(
                "Resolution does not match Claude permission request",
            )),
        }
    }
}

fn resolved(mut permission: Permission, resolution: RequestResolution) -> SessionEvent {
    permission.request.expires_at = None;
    permission.request.resolution = Some(resolution);
    permission.draft.kind = ItemKind::Request(permission.request);
    SessionEvent::Item(permission.draft)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn disable_dangerous_rm_timeout(spec: &SpawnSpec) -> bool {
    let env_value = crate::process_env::get_env_value(&spec.env, DISABLE_DANGEROUS_RM_TIMEOUT)
        .map(std::ffi::OsStr::to_os_string)
        .or_else(|| std::env::var_os(DISABLE_DANGEROUS_RM_TIMEOUT));
    env_value
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn is_bypass_dangerous_removal(mode: &str, source: &Value) -> bool {
    if mode != "bypassPermissions" {
        return false;
    }
    if string(source, "decision_reason_code") == Some("wide_removal") {
        return true;
    }
    if !matches!(string(source, "tool_name"), Some("Bash" | "Monitor")) {
        return false;
    }
    if !matches!(
        string(source, "decision_reason_type"),
        Some("safetyCheck" | "subcommandResults")
    ) {
        return false;
    }
    if source.get("classifier_approvable").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if string(source, "decision_reason_code").is_some() {
        return false;
    }
    string(source, "decision_reason").is_some_and(|reason| {
        let lower = reason.to_ascii_lowercase();
        lower.contains("dangerous rm")
            || lower.contains("dangerous removal")
            || lower.contains("catastrophic removal")
            || lower.contains("would remove")
            || lower.contains("could remove")
            || lower.contains("may remove files")
            || lower.contains("removal target")
            || lower.contains("runs rm")
            || lower.contains("relative glob target")
    })
}

fn auto_deny_response(
    tool_use_id: Option<&str>,
    reason: Option<&str>,
    unattended_streak: bool,
) -> Value {
    let prefix = if unattended_streak {
        "Auto-denied because earlier dangerous-removal prompts went unanswered in this unattended session."
    } else {
        "Auto-denied after waiting 2 minutes with no user response."
    };
    let message = match reason.map(str::trim).filter(|text| !text.is_empty()) {
        Some(reason) => format!("{prefix} {reason}"),
        None => prefix.to_owned(),
    };
    json!({
        "behavior": "deny",
        "message": message,
        "interrupt": false,
        "toolUseID": tool_use_id,
    })
}

fn permission_option(id: &str, label: &str, kind: PermissionOptionKind) -> PermissionOption {
    PermissionOption {
        id: id.into(),
        label: label.into(),
        kind,
    }
}

fn control_error(response: &Value) -> AgentError {
    let text = string(response, "error").unwrap_or("Claude rejected the control request");
    let lower = text.to_ascii_lowercase();
    let code = if lower.contains("not logged in") || lower.contains("authentication required") {
        ErrorCode::AuthRequired
    } else {
        ErrorCode::BadRequest
    };
    AgentError::new(code, text)
}

fn prompt_blocks(content: &[ContentBlock]) -> Result<Vec<Value>> {
    if content.is_empty() {
        return Err(bad_request("Claude prompt has no content"));
    }
    content
        .iter()
        .filter(|block| !matches!(block, ContentBlock::File { .. }))
        .map(|block| match block {
            ContentBlock::Text { text } => Ok(json!({"type":"text","text":text})),
            ContentBlock::Image {
                mime_type,
                data: Some(data),
                ..
            } => Ok(json!({
                "type":"image","source":{"type":"base64","media_type":mime_type,"data":data}
            })),
            ContentBlock::Image { uri: Some(uri), .. }
                if uri.starts_with("https://") || uri.starts_with("http://") =>
            {
                Ok(json!({
                    "type":"image","source":{"type":"url","url":uri}
                }))
            }
            ContentBlock::Image { .. } => Err(bad_request(
                "Claude images require base64 data or an HTTP URL",
            )),
            ContentBlock::File { .. } => unreachable!(),
        })
        .collect()
}

fn slash_commands(value: &Value) -> Vec<SlashCommand> {
    let mut commands = Vec::new();
    for command in value.as_array().into_iter().flatten() {
        let Some(name) = string(command, "name").or_else(|| command.as_str()) else {
            continue;
        };
        let name = name.trim_start_matches('/');
        let mut names = vec![name];
        let leaves_thread = (name == NEW_CONVERSATION).then_some(true);
        if leaves_thread.is_some() {
            let aliases = command["aliases"].as_array().into_iter().flatten();
            names.extend(aliases.filter_map(Value::as_str));
        }
        commands.extend(names.into_iter().map(|name| SlashCommand {
            native: None,
            leaves_thread,
            name: name.into(),
            description: string(command, "description").map(str::to_owned),
            input_hint: string(command, "argumentHint").map(str::to_owned),
        }));
    }
    commands
}

/// The `fastMode` setting for a speed choice.
fn fast(speed: &str) -> Result<bool> {
    match speed {
        "fast" => Ok(true),
        "standard" => Ok(false),
        _ => Err(bad_request("Unknown Claude speed")),
    }
}

// Agent SDK 0.3.257 (Claude Code 2.1.257) added summary detail without token-count requests.
fn supports_context_summary(initialize: &Value) -> bool {
    let Some(version) = string(initialize, "claude_code_version") else {
        return false;
    };
    let mut parts = version.split('.').map(str::parse::<u32>);
    matches!((parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) if (major, minor, patch) >= (2, 1, 257))
}

/// Native fast-mode opt-in is enabled only when Claude's merged `effective` settings have
/// `fastMode: true`, `fastModePerSessionOptIn` is not `true`, and `userSettings` or
/// `policySettings` explicitly enabled `fastMode: true` (so an untrusted repo cannot opt in,
/// while any project/local/managed `fastMode: false` still disables it).
fn applied_effort(settings: &Value) -> Option<String> {
    string(&settings["applied"], "effort").map(str::to_owned)
}

fn native_fast_mode_enabled_from_settings(settings: &Value) -> bool {
    let Some(effective) = settings.get("effective").and_then(Value::as_object) else {
        return false;
    };
    if effective.get("fastMode").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if effective
        .get("fastModePerSessionOptIn")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return false;
    }
    settings
        .get("sources")
        .and_then(Value::as_array)
        .is_some_and(|sources| {
            sources.iter().any(|entry| {
                matches!(
                    entry.get("source").and_then(Value::as_str),
                    Some("userSettings" | "policySettings")
                ) && entry
                    .get("settings")
                    .and_then(|s| s.get("fastMode"))
                    .and_then(Value::as_bool)
                    == Some(true)
            })
        })
}

fn named(value: &str, name: &str) -> ConfigChoice {
    ConfigChoice {
        name: name.into(),
        ..choice(value)
    }
}

fn choice(value: &str) -> ConfigChoice {
    ConfigChoice {
        value: value.into(),
        name: value.into(),
        description: None,
        group: None,
        danger: false,
    }
}

fn option(
    id: &str,
    name: &str,
    category: ConfigCategory,
    current: &str,
    choices: Vec<ConfigChoice>,
) -> ConfigOption {
    ConfigOption {
        id: id.into(),
        name: name.into(),
        description: None,
        category,
        current_value: current.into(),
        choices,
    }
}

pub(crate) fn token_usage(value: &Value) -> TokenUsage {
    let input = value["input_tokens"].as_u64();
    let created = value["cache_creation_input_tokens"].as_u64();
    let cached = value["cache_read_input_tokens"].as_u64();
    TokenUsage {
        input: add_tokens(add_tokens(input, created), cached),
        cached_input: cached,
        output: value["output_tokens"].as_u64(),
        ..TokenUsage::default()
    }
}

pub(crate) fn accumulate_usage(total: &TokenUsage, additional: &TokenUsage) -> TokenUsage {
    TokenUsage {
        input: add_tokens(total.input, additional.input),
        cached_input: add_tokens(total.cached_input, additional.cached_input),
        output: add_tokens(total.output, additional.output),
        reasoning: add_tokens(total.reasoning, additional.reasoning),
        ..TokenUsage::default()
    }
}

pub(crate) fn add_tokens(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        _ => left.or(right),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_claude_runs_as_a_new_conversation_are_refused() {
        let text = |text: &str| vec![ContentBlock::Text { text: text.into() }];
        let mut state = State::default();
        assert_eq!(state.thread_leaving_command(&text("/clear")), None);
        state.commands = slash_commands(&json!([
            {"name":"compact","aliases":["shrink"]}, {"name":"clear","aliases":["reset","new"]}]));
        assert_eq!(state.commands.len(), 4);
        for (typed, command) in [
            ("/clear", Some("clear")),
            ("/reset", Some("reset")),
            ("/new topic", Some("new")),
            // Claude reads these as ordinary text or another command.
            (" /clear", None),
            ("/ clear", None),
            ("/Clear", None),
            ("/newer", None),
            ("/compact", None),
            ("clear", None),
        ] {
            assert_eq!(
                state.thread_leaving_command(&text(typed)),
                command,
                "{typed}"
            );
        }
    }

    #[test]
    fn native_turns_keep_permissions_and_queued_local_prompts_separate() {
        let mut state = State::default();
        let mut events = Vec::new();
        state.prompts.push_back(None);
        state.permission("request", &json!({"tool_name":"Read"}), &mut events);
        assert_eq!(state.status(), ThreadStatus::AwaitingInput);
        state.cancel_permissions(&mut events, |_| true);
        assert_eq!(state.status(), ThreadStatus::Running);
        state.prompts.push_back(Some("next".into()));
        state.match_prompt(&json!({"isSidechain":true, "user_message_uuid":"next"}));
        let result = json!({"type":"result", "subtype":"success", "origin":{"kind":"peer"}});
        state.result(&result, &mut events);
        assert_eq!(state.timeline.turn.as_deref(), Some("next"));
        assert_eq!(state.status(), ThreadStatus::Running);
        assert!(!events
            .iter()
            .any(|e| matches!(e, SessionEvent::TurnConfirmed { .. })));
        state.result(&json!({"type":"result", "subtype":"success"}), &mut events);
        assert_eq!(state.status(), ThreadStatus::Idle);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, SessionEvent::TurnConfirmed { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn native_turns_consume_folded_input_and_surface_errors() {
        let mut state = State::default();
        state.prompts.extend([None, Some("folded".into())]);
        state.match_prompt(&json!({"type":"user", "isReplay":true, "uuid":"folded"}));
        assert_eq!(state.prompts.len(), 1);
        assert!(state.current_prompt().is_none());
        let mut events = Vec::new();
        state.result(&json!({"type":"result", "is_error":true}), &mut events);
        assert_eq!(
            events.last(),
            Some(&SessionEvent::Status(ThreadStatus::Error))
        );
        assert!(state.prompts.is_empty());
    }

    #[test]
    fn only_query_versions_with_local_context_summaries() {
        for (version, expected) in [
            ("2.1.256", false),
            ("2.1.257", true),
            ("2.1.354", true),
            ("2.2.0", true),
            ("2.1.257-beta", false),
            ("2.1", false),
            ("unknown", false),
        ] {
            assert_eq!(
                supports_context_summary(&json!({"claude_code_version":version})),
                expected
            );
        }
        assert!(!supports_context_summary(&Value::Null));
    }

    #[test]
    fn summary_supersedes_config_and_result_but_only_for_its_model() {
        let mut context = Context::default();
        context.windows = Windows::new(Some(1_000_000), [("custom".into(), 150_000)].into());
        let summary = json!({"model":"custom", "totalTokens":49000, "maxTokens":250000, "autoCompactThreshold":220000});
        let last = context.summary(&summary, TokenUsage::default()).unwrap();
        assert_eq!(
            (last.context_used, last.context_window),
            (Some(49_000), Some(250_000))
        );
        for bad in [
            json!({"totalTokens":12,"maxTokens":0,"model":"custom"}),
            json!({"model":"custom","maxTokens":123456}),
            json!({"model":"","maxTokens":123456,"totalTokens":12}),
        ] {
            assert!(context.summary(&bad, last.clone()).is_none());
        }
        let start = json!({"type":"message_start","message":{"model":"custom","usage":{"input_tokens":100,"cache_read_input_tokens":40}}});
        let delta = json!({"type":"message_delta","usage":{"output_tokens":5}});
        assert!(context.stream(&delta).is_none());
        context.stream(&start);
        assert!(context
            .stream(&json!({"type":"message_delta","usage":{}}))
            .is_none());
        let usage = context.stream(&delta).unwrap();
        assert_eq!(usage.context_used, Some(145));
        assert_eq!(usage.context_window, Some(250_000));
        context.result(&json!({"modelUsage":{"custom":{"contextWindow":1000000}}}));
        assert_eq!(context.last.as_ref().unwrap().context_window, Some(250_000));
        assert!(context.stream(&delta).is_none());
        let other = context
            .assistant(
                &json!({"message":{"model":"other","usage":{"input_tokens":100}}}),
                true,
            )
            .unwrap();
        assert_eq!(other.context_window, Some(1_000_000));
    }

    #[test]
    fn context_tracks_the_main_request_not_cumulative_usage() {
        let mut state = State::default();
        let mut events = Vec::new();
        let main = json!({"type":"assistant","message":{"model":"provider/custom",
            "usage":{"input_tokens":12,"cache_read_input_tokens":40,"output_tokens":3}}});
        state.message(&main, &mut events);
        state.message(
            &json!({"type":"assistant","parent_tool_use_id":"task",
            "message":{"model":"other","usage":{"input_tokens":700}}}),
            &mut events,
        );
        state.result(
            &json!({"type":"result","usage":{"input_tokens":900},
            "modelUsage":{"other":{"contextWindow":1000,"inputTokens":700},
                          "provider/custom":{"contextWindow":250000,"inputTokens":200}}}),
            &mut events,
        );
        let last = state.usage.last_turn.as_ref().unwrap();
        assert_eq!(last.context_used, Some(55));
        assert_eq!(last.context_window, Some(250_000));
        assert_eq!(last.input, Some(900));
        assert_eq!(state.usage.total.as_ref().unwrap().input, Some(900));
        assert!(events
            .iter()
            .any(|event| matches!(event, SessionEvent::Item(item)
            if matches!(&item.kind, ItemKind::TurnEnd {usage: Some(u), ..} if u == last))));
        state.message(&main, &mut events);
        assert_eq!(
            state.usage.last_turn.as_ref().unwrap().context_window,
            Some(250_000)
        );
        state.result(
            &json!({"modelUsage":{"provider/custom":{"contextWindow":1000000}}}),
            &mut events,
        );
        assert_eq!(
            state.usage.last_turn.as_ref().unwrap().context_window,
            Some(1_000_000)
        );
        state.message(
            &json!({"type":"assistant","message":{"model":"new",
            "usage":{"input_tokens":25}}}),
            &mut events,
        );
        assert_eq!(state.usage.last_turn.as_ref().unwrap().context_window, None);
        assert_eq!(state.usage.total.as_ref().unwrap().context_window, None);
    }

    #[test]
    fn result_without_a_main_request_keeps_the_compacted_context() {
        let mut state = State::default();
        let mut events = Vec::new();
        state.message(
            &json!({"type":"assistant","message":{"model":"claude-opus-5","usage":{"input_tokens":230000}}}),
            &mut events,
        );
        state.result(
            &json!({"type":"result","usage":{"input_tokens":230000}}),
            &mut events,
        );
        let mut last = state.usage.last_turn.clone().unwrap();
        last.context_used = state
            .context
            .compacted(&json!({"compact_metadata":{"post_tokens":20000}}));
        state.update_usage(last);
        state.result(
            &json!({"type":"result","usage":{"input_tokens":0,"output_tokens":900}}),
            &mut events,
        );
        let last = state.usage.last_turn.as_ref().unwrap();
        assert_eq!(last.output, Some(900));
        assert_eq!(last.context_used, Some(20_000));
        assert_eq!(last.context_window, Some(1_000_000));
        assert_eq!(
            state.usage.total.as_ref().unwrap().context_window,
            Some(1_000_000)
        );
    }

    #[test]
    fn rate_limit_reads_every_unified_window() {
        let row = serde_json::from_str(include_str!("../tests/fixtures/rate_limit.json")).unwrap();
        let mut state = State::default();
        let mut events = Vec::new();
        state.rate_limit(&row, &mut events);
        assert_eq!(events.len(), 1);
        let limits: Vec<_> = state
            .usage
            .rate_limits
            .iter()
            .map(|limit| {
                (
                    limit.label.as_str(),
                    limit.used_percent.round() as i64,
                    limit.resets_at,
                )
            })
            .collect();
        assert_eq!(
            limits,
            [
                ("five_hour", 18, Some(1_800_000_000_000)),
                ("seven_day", 74, Some(1_800_604_800_000))
            ]
        );
    }

    #[test]
    fn speed_follows_the_model_and_claudes_fast_mode_report() {
        let speed = |state: &State, selected: &[(&str, &str)]| {
            let selected = selected
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect();
            state
                .options_for(&selected)
                .into_iter()
                .find(|option| option.id == "speed")
                .map(|option| {
                    let names: Vec<_> = option.choices.iter().map(|c| c.name.clone()).collect();
                    (option.current_value, names)
                })
        };
        let mut state = State {
            model: "default".into(),
            initialize: serde_json::json!({
                "models": [
                    {"value": "default", "supportsFastMode": true},
                    {"value": "haiku"},
                ],
                "fast_mode_state": "off",
                "fast_mode_disabled_reason": "sdk_opt_in_required",
            }),
            ..State::default()
        };
        assert_eq!(
            speed(&state, &[]),
            Some(("standard".into(), vec!["Standard".into(), "Fast".into()]))
        );
        assert_eq!(speed(&state, &[("speed", "fast")]).unwrap().0, "fast");
        assert_eq!(speed(&state, &[("model", "haiku")]), None);
        state.initialize["fast_mode_disabled_reason"] = "extra_usage_disabled".into();
        assert_eq!(speed(&state, &[]), None);
        state.speed = "fast".into();
        assert_eq!(
            speed(&state, &[]).unwrap().0,
            "fast",
            "a chosen Fast can be turned off"
        );
        let fast_choice = state
            .options()
            .into_iter()
            .find(|option| option.id == "speed")
            .unwrap()
            .choices
            .remove(1);
        assert_eq!(
            fast_choice.description.as_deref(),
            Some("Claude Code reports fast mode is unavailable (extra_usage_disabled)")
        );
        let mut events = Vec::new();
        state.result(
            &serde_json::json!({"type": "result", "subtype": "success", "fast_mode_state": "on"}),
            &mut events,
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, SessionEvent::Options(options)
            if options.iter().any(|option| option.id == "speed"
                && option.choices[1].description.is_none()))));
        state.speed.clear();
        state.initialize["fast_mode_disabled_reason"] = serde_json::Value::Null;
        state.initialize["fast_mode_state"] = "on".into();
        assert_eq!(speed(&state, &[]).unwrap().0, "fast");
        assert!(fast("fast").unwrap());
        assert!(!fast("standard").unwrap());
        assert!(fast("max").is_err());
    }
    #[test]
    fn a_failed_sign_in_asks_for_sign_in_and_shows_its_error_once() {
        let failure = "Failed to authenticate: this login reached its time limit.";
        let mut state = State::default();
        state.prompts.push_back(Some("prompt".into()));
        state.timeline.turn = Some("prompt".into());
        let mut events = Vec::new();
        state.message(
            &serde_json::json!({
                "type": "assistant", "uuid": "synthetic", "parent_tool_use_id": null,
                "error": "authentication_failed", "is_api_error_message": true,
                "api_error_params": {"login_expired": true},
                "message": {"id": "message", "model": "<synthetic>",
                    "content": [{"type": "text", "text": failure}]}
            }),
            &mut events,
        );
        state.result(
            &serde_json::json!({"type": "result", "subtype": "success", "is_error": true,
                "stop_reason": "stop_sequence", "result": failure, "uuid": "result"}),
            &mut events,
        );
        assert!(events.contains(&SessionEvent::AuthRequired));
        let kinds: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Item(item) => Some(&item.kind),
                _ => None,
            })
            .collect();
        assert!(matches!(
            kinds.as_slice(),
            [
                ItemKind::Notice { level: NoticeLevel::Error, text, .. },
                ItemKind::TurnEnd { stop_reason: StopReason::Error, .. },
            ] if text == failure
        ));
        assert!(!events
            .iter()
            .any(|event| matches!(event, SessionEvent::TurnConfirmed { .. })));
    }

    #[test]
    fn a_failed_turn_without_an_api_error_message_still_shows_its_error() {
        let mut state = State::default();
        state.prompts.push_back(Some("prompt".into()));
        let mut events = Vec::new();
        state.result(
            &serde_json::json!({"type": "result", "subtype": "error_during_execution",
                "is_error": true, "errors": ["Tool crashed"], "uuid": "result"}),
            &mut events,
        );
        assert!(events.iter().any(|event| matches!(event,
            SessionEvent::Item(ItemDraft { kind: ItemKind::Notice { text, .. }, .. })
            if text == "Tool crashed")));
        assert!(!events.contains(&SessionEvent::AuthRequired));
    }

    #[test]
    fn bypass_dangerous_removal_matches_only_safety_removal_checks() {
        let wide_removal = json!({
            "tool_name": "Bash",
            "decision_reason": "Dangerous rm operation on critical path: /d/ad-up",
            "decision_reason_type": "safetyCheck",
            "decision_reason_code": "wide_removal",
            "classifier_approvable": false,
            "suppress_always_allow_rule": true,
        });
        assert!(is_bypass_dangerous_removal(
            "bypassPermissions",
            &wide_removal
        ));
        assert!(!is_bypass_dangerous_removal("default", &wide_removal));
        assert!(!is_bypass_dangerous_removal("auto", &wide_removal));

        // Older / codeless dangerous rm safety checks (for example cd + relative glob or unparsed Bash).
        let codeless_rm = json!({
            "tool_name": "Bash",
            "decision_reason": "Dangerous rm operation not ruled out — the shell may read this command differently than it was parsed",
            "decision_reason_type": "subcommandResults",
            "classifier_approvable": false,
            "suppress_always_allow_rule": true,
        });
        assert!(is_bypass_dangerous_removal(
            "bypassPermissions",
            &codeless_rm
        ));

        // Non-removal prompts must never auto-deny in bypassPermissions.
        for non_removal in [
            json!({
                "tool_name": "AskUserQuestion",
                "decision_reason": "User input required",
            }),
            json!({
                "tool_name": "Bash",
                "decision_reason": "Matched ask rule",
                "decision_reason_type": "rule",
            }),
            json!({
                "tool_name": "Bash",
                "decision_reason": "Reads outside working directories are blocked",
                "decision_reason_type": "safetyCheck",
                "decision_reason_code": "outside_reads_blocked",
                "classifier_approvable": false,
            }),
            json!({
                "tool_name": "Bash",
                "decision_reason": "Hook asked user",
                "decision_reason_type": "hook",
            }),
            json!({
                "tool_name": "Bash",
                "decision_reason": "Protected sensitive file",
                "decision_reason_type": "safetyCheck",
                "classifier_approvable": true,
            }),
            json!({
                "tool_name": "PowerShell",
                "decision_reason": "could not fully check your permission rules",
                "decision_reason_type": "safetyCheck",
                "classifier_approvable": false,
            }),
        ] {
            assert!(
                !is_bypass_dangerous_removal("bypassPermissions", &non_removal),
                "unexpectedly matched {non_removal}"
            );
        }
    }

    #[test]
    fn dangerous_rm_timeout_respects_disable_env_and_three_strike_streak() {
        let mut spec = SpawnSpec::new("claude");
        assert!(!disable_dangerous_rm_timeout(&spec));
        spec.env
            .insert(DISABLE_DANGEROUS_RM_TIMEOUT.into(), "1".into());
        assert!(disable_dangerous_rm_timeout(&spec));
        spec.env
            .insert(DISABLE_DANGEROUS_RM_TIMEOUT.into(), "true".into());
        assert!(disable_dangerous_rm_timeout(&spec));
        spec.env
            .insert(DISABLE_DANGEROUS_RM_TIMEOUT.into(), "0".into());
        assert!(!disable_dangerous_rm_timeout(&spec));

        let mut state = State {
            mode: "bypassPermissions".into(),
            dangerous_rm_timeout: Some(Duration::from_secs(120)),
            ..State::default()
        };
        let req = json!({
            "tool_name": "Bash",
            "tool_use_id": "call-1",
            "input": {"command": "rm -rf /d/ad-up"},
            "decision_reason": "Dangerous rm operation on critical path: /d/ad-up",
            "decision_reason_type": "safetyCheck",
            "decision_reason_code": "wide_removal",
            "classifier_approvable": false,
            "suppress_always_allow_rule": true,
        });
        let mut events = Vec::new();
        let action = state.permission("r1", &req, &mut events);
        assert!(matches!(action, PermissionAction::AutoDenyAfter { .. }));
        assert!(matches!(
            &events[0],
            SessionEvent::Item(ItemDraft {
                kind: ItemKind::Request(InteractionRequest {
                    expires_at: Some(_),
                    resolution: None,
                    ..
                }),
                ..
            })
        ));
        state.permissions.clear();
        state.unanswered_rm_timeouts = DANGEROUS_RM_MAX_TIMEOUTS;
        events.clear();
        let action = state.permission("r4", &req, &mut events);
        match action {
            PermissionAction::AutoDenyNow { id, response } => {
                assert_eq!(id, "r4");
                assert_eq!(response["behavior"], "deny");
                assert_eq!(response["interrupt"], false);
                assert_eq!(response["toolUseID"], "call-1");
                assert!(response["message"]
                    .as_str()
                    .unwrap()
                    .contains("unattended session"));
            }
            _ => panic!("expected immediate auto-deny after three timeouts"),
        }
        assert!(state.permissions.is_empty());
        assert!(matches!(
            events.as_slice(),
            [SessionEvent::Item(ItemDraft {
                kind: ItemKind::Request(InteractionRequest {
                    expires_at: None,
                    resolution: Some(RequestResolution::TimedOut),
                    ..
                }),
                ..
            })]
        ));
    }

    #[test]
    fn unusable_rate_reports_each_window_shape_once() {
        let mut state = State::default();
        let mut events = Vec::new();
        for _ in 0..2 {
            for info in [
                serde_json::json!({"unifiedWindows":{"five_hour":{"utilization":"0.3"}}}),
                serde_json::json!({"unifiedWindows":[]}),
            ] {
                state.rate_limit(&serde_json::json!({"rate_limit_info":info}), &mut events);
            }
        }
        assert!(events.is_empty());
        let diagnostics = verre_agent_api::drift::drain();
        for shape in ["unifiedWindows", "invalid-unifiedWindows"] {
            let expected = format!("Native format drift: claude rate_limit_event ({shape})");
            assert_eq!(
                diagnostics
                    .iter()
                    .filter(|entry| **entry == expected)
                    .count(),
                1
            );
        }
    }
}

#[test]
fn startup_waits_for_hooks_but_not_for_silence() {
    let mut startup = Startup::new();
    let later = Instant::now() + STARTUP_QUIET + Duration::from_secs(1);
    assert!(!startup.stalled(Instant::now()));
    assert!(startup.stalled(later));
    startup.observe(&json!({"type":"system","subtype":"hook_started","hook_id":"h1","hook_name":"SessionStart:startup"}));
    assert!(!startup.stalled(later));
    assert!(startup.timed_out().contains("SessionStart:startup"));
    startup.observe(&json!({"type":"system","subtype":"hook_response","hook_id":"h1"}));
    assert!(startup.stalled(Instant::now() + STARTUP_QUIET));
}
