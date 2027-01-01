use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod subtasks;

use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use verre_agent_api::{
    async_trait,
    jsonrpc::{Error, Id, RemoteError},
    process::SpawnSpec,
    AgentError, AgentOptions, EventSink, ItemDraft, Result, Session, SessionEvent, Transcript,
    WireLog,
};
use verre_proto::{
    rpc::ErrorCode, ConfigCategory, ConfigOption, ContentBlock, InteractionRequest, ItemKind,
    NoticeLevel, PermissionOptionKind, PlanEntry, PlanStatus, QueuedMessage, RequestBody,
    RequestResolution, SlashCommand, StopReason, ThreadStatus, ThreadUsage, TokenUsage, ToolKind,
    ToolStatus, TurnRun,
};

use crate::{
    interaction::{cancelled, describe, Interaction},
    mapping::{self, array, string},
    wire::{agent_error, Connection, Reply},
    ForkPointProtocol,
};
use subtasks::Subtask;

/// Counts on from the time, so an answer meant for a request of an earlier run of Verre, sent again
/// after a lost connection, never matches one of this run.
static NEXT_LIVE_INSTANCE: LazyLock<AtomicU64> = LazyLock::new(|| {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    AtomicU64::new(now.map_or(1, |now| now.as_millis() as u64))
});
const AUTONOMOUS_REPLY_CLOSED_DELAY: Duration = Duration::from_millis(2500);
const AUTONOMOUS_MESSAGE_QUIET_DELAY: Duration = Duration::from_secs(15);
const AUTONOMOUS_TOOL_QUIET_DELAY: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
struct SettleTimings {
    reply_closed: Duration,
    message_quiet: Duration,
    tool_quiet: Duration,
}

impl Default for SettleTimings {
    fn default() -> Self {
        Self {
            reply_closed: AUTONOMOUS_REPLY_CLOSED_DELAY,
            message_quiet: AUTONOMOUS_MESSAGE_QUIET_DELAY,
            tool_quiet: AUTONOMOUS_TOOL_QUIET_DELAY,
        }
    }
}

pub(crate) struct AcpSession {
    pub connection: Arc<Connection>,
    pub id: String,
    pub cwd: PathBuf,
    image: bool,
    steering: bool,
    kiro_steering: bool,
    pub can_close: bool,
    resumable: bool,
    /// The agent's own quota command, read again after each turn.
    quota: Option<(Arc<crate::quota::QuotaReader>, SpawnSpec)>,
    outbound: AsyncMutex<()>,
    responses: AsyncMutex<()>,
    state: Mutex<State>,
    initial_options: OnceLock<AgentOptions>,
    log: Arc<WireLog>,
}

#[derive(Default)]
struct State {
    sink: Option<EventSink>,
    replay: Option<Replay>,
    closed: bool,
    detaching: bool,
    awaiting_first_prompt: bool,
    instance: u64,
    counter: u64,
    replay_turn: u64,
    config: mapping::Config,
    antigravity: bool,
    turbo: bool,
    fork_point: Option<ForkPointProtocol>,
    permission_preset: Option<ConfigOption>,
    commands: Vec<SlashCommand>,
    title: Option<String>,
    open: Option<Message>,
    ended_messages: HashMap<String, ItemDraft>,
    tools: HashMap<String, ItemDraft>,
    subtasks: HashMap<String, Subtask>,
    /// The card of a subagent's call, by its native call id.
    subtask_calls: HashMap<String, String>,
    /// Kiro closes a steered reply with a receipt that its own UI hides.
    hide_steering_receipts: bool,
    interactions: HashMap<String, PendingInteraction>,
    turn: Option<Turn>,
    timings: SettleTimings,
    usage: ThreadUsage,
}

struct Turn {
    id: String,
    since: Instant,
    last_update: Instant,
    pending: HashSet<String>,
    autonomous: bool,
    reply_closed: bool,
    settle_gen: u64,
    /// Prompts the user asked to stop, which an agent may ignore.
    stopped: HashSet<String>,
    active_tools: HashSet<String>,
    user: Option<Vec<ContentBlock>>,
    user_item_id: Option<String>,
    fork_point: Option<String>,
    usage: Option<TokenUsage>,
    steering: Steering,
}

#[derive(Default)]
struct Steering {
    /// Oldest first.
    queued: Vec<(String, Vec<ContentBlock>)>,
    early: Option<HashMap<String, bool>>,
}

#[derive(Default)]
struct Replay {
    transcript: Transcript,
    index: HashMap<String, usize>,
    current_user_id: Option<String>,
    fork_points: HashMap<String, String>,
}

struct PendingInteraction {
    wire_id: Id,
    protocol: Interaction,
    draft: ItemDraft,
}

struct Message {
    role: Role,
    native_id: Option<String>,
    draft: ItemDraft,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Agent,
    Thought,
}

impl Role {
    fn message_id(self, native_id: &str) -> String {
        let role = match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::Thought => "thought",
        };
        format!("message:{role}:{native_id}")
    }
}

impl AcpSession {
    pub fn new(
        connection: Arc<Connection>,
        id: String,
        cwd: PathBuf,
        capabilities: &crate::Capabilities,
        sink: Option<EventSink>,
        capture_replay: bool,
    ) -> Arc<Self> {
        let log = if capture_replay {
            Arc::new(WireLog::default())
        } else {
            connection.log().session(&id)
        };
        let antigravity = connection.agent_id == "antigravity";
        Arc::new(Self {
            connection,
            id,
            cwd,
            image: capabilities.image,
            steering: capabilities.steering,
            kiro_steering: capabilities.kiro_steering,
            can_close: capabilities.close,
            resumable: capabilities.attachable(),
            quota: capabilities.quota.clone(),
            outbound: AsyncMutex::new(()),
            responses: AsyncMutex::new(()),
            initial_options: OnceLock::new(),
            log,
            state: Mutex::new(State {
                sink,
                replay: capture_replay.then(Replay::default),
                antigravity,
                hide_steering_receipts: capabilities.kiro_steering,
                fork_point: capabilities.fork_point,
                instance: if capture_replay {
                    0
                } else {
                    NEXT_LIVE_INSTANCE.fetch_add(1, Ordering::Relaxed)
                },
                ..State::default()
            }),
        })
    }

    pub fn initialize(&self, value: &Value) {
        let mut state = self.state.lock().unwrap();
        if state.config.update(value) {
            state.sync_turbo();
            state.emit_options();
        }
        if value["availableCommands"].is_array() {
            state.set_commands(&value["availableCommands"]);
        }
    }

    pub fn options(&self) -> AgentOptions {
        let state = self.state.lock().unwrap();
        AgentOptions {
            options: state.options(),
            commands: state.commands.clone(),
        }
    }

    pub fn set_permission_preset(&self, permission_preset: Option<ConfigOption>) {
        self.state.lock().unwrap().permission_preset = permission_preset;
    }

    pub fn set_awaiting_first_prompt(&self, awaiting: bool) {
        self.state.lock().unwrap().awaiting_first_prompt = awaiting;
    }

    pub fn capture_initial_options(&self) {
        self.initial_options.get_or_init(|| {
            let mut options = self.options();
            if let Some(preset) = options
                .options
                .iter_mut()
                .find(|option| option.id == crate::KIRO_PERMISSIONS)
            {
                preset.current_value = crate::KIRO_DEFAULT_PERMISSIONS.into();
            }
            options
        });
    }

    /// Reports what the session offered at its start, for a caller that will not get the session.
    pub fn report_initial_options(&self) {
        if let Some(initial) = self.initial_options.get() {
            self.state
                .lock()
                .unwrap()
                .emit(SessionEvent::Options(initial.options.clone()));
        }
    }

    async fn submit_prompt(
        self: &Arc<Self>,
        params: Value,
        prompt_id: String,
        retry: bool,
    ) -> Result<()> {
        let session = Arc::downgrade(self);
        let retry_params = retry.then(|| params.clone());
        self.connection.begin_user_work();
        self.connection
            .submit("session/prompt", params, move |reply| {
                let Some(session) = session.upgrade() else {
                    return;
                };
                if let (Some(params), Err(Error::Remote(error))) = (retry_params, &reply) {
                    if error.code == -32000 {
                        session.connection.observe_auth("session/prompt", &reply);
                        tokio::spawn(async move {
                            if session.awaits_prompt(&prompt_id)
                                && matches!(session.connection.recover_auth(None).await, Ok(true))
                                && session.awaits_prompt(&prompt_id)
                                && session
                                    .submit_prompt_once(params, prompt_id.clone())
                                    .await
                                    .is_ok()
                            {
                                return;
                            }
                            session.complete_prompt(&prompt_id, reply);
                        });
                        return;
                    }
                }
                session.complete_prompt(&prompt_id, reply);
            })
            .await
    }

    async fn submit_prompt_once(self: &Arc<Self>, params: Value, prompt_id: String) -> Result<()> {
        let session = Arc::downgrade(self);
        self.connection
            .submit("session/prompt", params, move |reply| {
                if let Some(session) = session.upgrade() {
                    session.complete_prompt(&prompt_id, reply);
                }
            })
            .await
    }

    pub fn activate(&self, value: &Value, sink: EventSink) {
        self.initialize(value);
        let mut state = self.state.lock().unwrap();
        state.end_message();
        state.ended_messages.clear();
        if state.closed {
            return;
        }
        state.sink = Some(sink);
        state.emit_options();
        if let Some(title) = &state.title {
            state.emit(SessionEvent::Title(title.clone()));
        }
        state.emit(SessionEvent::Commands(state.commands.clone()));
    }

    pub fn take_replay(&self) -> Transcript {
        let mut state = self.state.lock().unwrap();
        state.end_message();
        state.finish_subtasks();
        let require_native = state.fork_point.is_some();
        state
            .replay
            .take()
            .map(|mut replay| {
                replay.transcript.items =
                    replay_turns(replay.transcript.items, &replay.fork_points, require_native);
                replay.transcript
            })
            .unwrap_or_default()
    }

    pub fn closed(&self, error: Option<String>) {
        let mut state = self.state.lock().unwrap();
        if !state.closed {
            state.flush_user();
            state.end_message();
            state.finish_subtasks();
            state.interactions.clear();
            state.clear_steering();
            state.turn.take();
            state.closed = true;
            state.emit(SessionEvent::Closed { error });
            state.sink = None;
        }
    }

    pub fn update(self: &Arc<Self>, value: &Value) {
        let schedule = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return;
            }
            let update = value["sessionUpdate"].as_str();
            if state.awaiting_first_prompt
                && state.turn.is_none()
                && state.replay.is_none()
                && matches!(update, Some("agent_message_chunk" | "agent_thought_chunk"))
            {
                return;
            }
            if !state.awaiting_first_prompt
                && state.turn.is_none()
                && state.replay.is_none()
                && matches!(
                    update,
                    Some(
                        "agent_message_chunk"
                            | "agent_thought_chunk"
                            | "tool_call"
                            | "tool_call_update"
                            | "plan"
                    )
                )
                && !(update == Some("tool_call_update")
                    && state.is_late_terminal_tool_update(value))
            {
                state.start_autonomous_turn();
            }
            match update {
                _ if state.subtask_step(value, &self.connection.agent_id) => {}
                Some("user_message_chunk") => {
                    state.message(Role::User, value, &self.connection.agent_id)
                }
                Some("agent_message_chunk") => {
                    state.message(Role::Agent, value, &self.connection.agent_id)
                }
                Some("agent_thought_chunk") => {
                    state.message(Role::Thought, value, &self.connection.agent_id)
                }
                Some("tool_call" | "tool_call_update") => {
                    state.flush_user();
                    state.link_subtask(value);
                    state.tool(
                        value,
                        update == Some("tool_call"),
                        &self.connection.agent_id,
                    );
                }
                Some("plan") => {
                    state.flush_user();
                    state.plan(value);
                }
                Some("available_commands_update") => {
                    state.set_commands(&value["availableCommands"])
                }
                Some("current_mode_update") => {
                    if let Some(mode) = value["currentModeId"].as_str() {
                        if state.config.set_mode(mode) {
                            state.sync_turbo();
                            state.emit_options();
                        }
                    }
                }
                Some("config_option_update") => {
                    if state.config.update(value) {
                        state.sync_turbo();
                        state.emit_options();
                    }
                }
                Some("session_info_update") => {
                    let update = &value["_meta"]["kiro"];
                    match update["kind"].as_str() {
                        Some("steering_injected") if self.kiro_steering => {
                            if let Some(id) = update["messageId"].as_str() {
                                state.steering_receipt(id, true);
                            }
                        }
                        Some("context_usage") => {
                            if let Some(percent) =
                                update["contextUsage"]["usagePercentage"].as_f64()
                            {
                                state.record_usage(TokenUsage {
                                    context_percent: Some(percent.clamp(0.0, 100.0).round() as u8),
                                    ..TokenUsage::default()
                                });
                            }
                        }
                        Some("steering_cleared") if self.kiro_steering => {
                            for id in array(&update["messageIds"]).filter_map(Value::as_str) {
                                state.steering_receipt(id, false);
                            }
                        }
                        Some("turn_end") if state.fork_point == Some(ForkPointProtocol::Kiro) => {
                            if let Some(id) = update["messageId"]
                                .as_str()
                                .filter(|id| !id.trim().is_empty())
                            {
                                state.record_fork_point(id.to_owned());
                            }
                        }
                        _ => {}
                    }
                    if let Some(title) = string(value, "title") {
                        state.emit(SessionEvent::Title(title.clone()));
                        state.title = Some(title);
                    }
                }
                Some("usage_update") => state.update_usage(value),
                _ => verre_agent_api::drift::report(
                    &self.connection.agent_id,
                    "ACP sessionUpdate",
                    update,
                ),
            }
            state.schedule_autonomous_settle(update)
        };
        if let Some((turn_id, gen, delay)) = schedule {
            Self::spawn_autonomous_settle(self, turn_id, gen, delay);
        }
    }

    pub fn interaction(
        self: &Arc<Self>,
        wire_id: Id,
        method: &str,
        params: &Value,
    ) -> std::result::Result<Option<Value>, RemoteError> {
        let mut state = self.state.lock().unwrap();
        if state.sink.is_none() || state.closed || state.detaching {
            return Ok(Some(cancelled(method)));
        }
        let id = state.id("request");
        let (protocol, mut request) = Interaction::parse(
            method,
            params,
            id.clone(),
            self.connection.agent_id == "kiro",
        )?;
        if matches!(&request.body, verre_proto::RequestBody::Permission { options } if options.is_empty())
        {
            return Ok(Some(cancelled(method)));
        }
        if state.turbo && method == "session/request_permission" {
            if let Some(option_id) = auto_approve_permission_option(&request) {
                if let Ok(reply) =
                    protocol.reply(&request.body, &RequestResolution::Selected { option_id })
                {
                    return Ok(Some(reply));
                }
            }
        }
        if state.turn.is_none() && state.replay.is_none() {
            state.start_autonomous_turn();
        }
        if let Some(turn) = state.turn.as_mut().filter(|turn| turn.autonomous) {
            turn.reply_closed = false;
            turn.settle_gen += 1;
        }
        state.flush_user();
        if method == "session/request_permission" {
            state.describe_request(&mut request, &params["toolCall"], &self.connection.agent_id);
        }
        state.end_message();
        let draft = state.draft(id.clone(), ItemKind::Request(request));
        state.upsert(draft.clone());
        state.interactions.insert(
            id,
            PendingInteraction {
                wire_id,
                protocol,
                draft,
            },
        );
        state.emit(SessionEvent::Status(ThreadStatus::AwaitingInput));
        Ok(None)
    }

    fn spawn_autonomous_settle(
        session: &Arc<Self>,
        turn_id: String,
        expected_gen: u64,
        delay: Duration,
    ) {
        let weak = Arc::downgrade(session);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(session) = weak.upgrade() else {
                return;
            };
            let mut state = session.state.lock().unwrap();
            if !state.closed
                && state.interactions.is_empty()
                && state.turn.as_ref().is_some_and(|turn| {
                    turn.id == turn_id
                        && turn.autonomous
                        && turn.pending.is_empty()
                        && turn.settle_gen == expected_gen
                        && turn.active_tools.is_empty()
                })
            {
                Self::finish_prompt(&mut state, StopReason::EndTurn);
                drop(state);
                session.refresh_quota();
            }
        });
    }

    fn awaits_prompt(&self, prompt_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .turn
            .as_ref()
            .is_some_and(|turn| turn.pending.contains(prompt_id))
    }

    fn complete_prompt(&self, prompt_id: &str, reply: Reply) {
        self.connection.observe_auth("session/prompt", &reply);
        let mut state = self.state.lock().unwrap();
        let Some(turn) = state
            .turn
            .as_mut()
            .filter(|turn| turn.pending.contains(prompt_id))
        else {
            return;
        };
        turn.pending.remove(prompt_id);
        // An agent that answers a later prompt is done with the ones it was told to stop.
        if !turn.stopped.contains(prompt_id) {
            turn.pending.retain(|prompt| !turn.stopped.contains(prompt));
        }
        if matches!(&reply, Err(Error::Remote(error)) if error.code == -32000) {
            state.emit(SessionEvent::AuthRequired);
        }
        let reason = match &reply {
            Ok(value) => match value["stopReason"].as_str() {
                Some("cancelled" | "canceled") => StopReason::Cancelled,
                Some("max_tokens" | "max_turn_requests") => StopReason::MaxTokens,
                Some("refusal") => StopReason::Refusal,
                Some("error") => StopReason::Error,
                _ => StopReason::EndTurn,
            },
            Err(Error::Remote(error)) if error.code == -32800 => StopReason::Cancelled,
            Err(_) => StopReason::Error,
        };
        if let Err(error) = &reply {
            if reason == StopReason::Error {
                let detail = match error {
                    Error::Remote(error) if error.code == -32000 => Some(json!({
                        "verreNotice": "signedOut",
                        "params": { "error": error.message },
                    })),
                    _ => None,
                };
                let id = state.id("notice");
                let draft = state.draft(
                    id,
                    ItemKind::Notice {
                        level: NoticeLevel::Error,
                        text: error.to_string(),
                        detail,
                    },
                );
                state.upsert(draft);
            }
        }
        if state
            .turn
            .as_ref()
            .is_none_or(|turn| !turn.pending.is_empty())
        {
            return;
        }
        let confirmed = reply
            .as_ref()
            .ok()
            .and_then(|value| value["stopReason"].as_str())
            .is_some_and(|reason| {
                matches!(
                    reason,
                    "end_turn" | "max_tokens" | "max_turn_requests" | "refusal"
                )
            });
        let expired = state.expire_interactions();
        let end_item_id = Self::finish_prompt(&mut state, reason);
        if confirmed {
            state.emit(SessionEvent::TurnConfirmed { end_item_id });
        }
        drop(state);
        self.answer_expired(expired);
        self.refresh_quota();
    }

    /// Reads the agent's quota again after a turn and reports it as this thread's usage.
    fn refresh_quota(&self) {
        let Some((reader, spec)) = self.quota.clone() else {
            return;
        };
        let Some(session) = self.connection.session(&self.id) else {
            return;
        };
        let session = Arc::downgrade(&session);
        tokio::spawn(async move {
            let open = || {
                session
                    .upgrade()
                    .filter(|session| !session.state.lock().unwrap().closed)
            };
            if open().is_none() {
                return;
            }
            let Some((limits, _)) = reader.read(&spec, crate::QUOTA_MAX_AGE).await else {
                return;
            };
            let Some(session) = open() else {
                return;
            };
            let mut state = session.state.lock().unwrap();
            if state.usage.rate_limits != limits {
                state.usage.rate_limits = limits;
                let usage = state.usage.clone();
                state.emit(SessionEvent::Usage(usage));
            }
        });
    }

    fn finish_prompt(state: &mut State, reason: StopReason) -> String {
        state.flush_user();
        state.end_message();
        state.finish_subtasks();
        state.clear_steering();
        let turn = state.turn.as_ref().unwrap();
        // Nothing says when work of the agent's own is over, only that no more of it came.
        let elapsed = if turn.autonomous && turn.pending.is_empty() {
            turn.last_update.duration_since(turn.since)
        } else {
            turn.since.elapsed()
        };
        let duration_ms = u64::try_from(elapsed.as_millis()).ok();
        let usage = turn.usage.clone();
        let native_fork = (!matches!(reason, StopReason::Cancelled | StopReason::Error))
            .then_some(turn.fork_point.as_deref())
            .flatten();
        let draft = match (state.fork_point, native_fork) {
            (Some(_), Some(id)) => ItemDraft::turn_end(id, reason, None, duration_ms, usage),
            (Some(_), None) => ItemDraft {
                id: format!("{}:end", turn.id),
                ts: None,
                turn_id: None,
                kind: ItemKind::TurnEnd {
                    stop_reason: reason,
                    duration_ms,
                    usage,
                    run: TurnRun::default(),
                },
            },
            (None, _) => ItemDraft::turn_end(&turn.id, reason, None, duration_ms, usage),
        };
        let end_item_id = draft.id.clone();
        state.upsert(draft);
        state.turn = None;
        state.ended_messages.clear();
        state.status_after_input(reason == StopReason::Error);
        end_item_id
    }

    async fn steer(self: &Arc<Self>, turn_id: String, message: String) -> Result<()> {
        let session = Arc::downgrade(self);
        let reply = self
            .connection
            .call_ordered(
                "_session/steer",
                json!({ "sessionId": self.id, "message": message }),
                move |reply| {
                    let Some(session) = session.upgrade() else {
                        return;
                    };
                    let mut state = session.state.lock().unwrap();
                    let queued_id = reply.as_ref().ok().and_then(steering_id);
                    let content = vec![ContentBlock::Text { text: message }];
                    let Some(turn) = state.turn.as_mut().filter(|turn| turn.id == turn_id) else {
                        if queued_id.is_some() && !state.closed {
                            state.undelivered_steering(content);
                        }
                        return;
                    };
                    let early = turn.steering.early.take().unwrap_or_default();
                    if let Some(id) = queued_id {
                        turn.steering.queued.push((id.to_owned(), content));
                        match early.get(id) {
                            Some(injected) => state.steering_receipt(id, *injected),
                            None => state.emit_steering(),
                        }
                    }
                },
            )
            .await
            .map_err(agent_error)?;
        if steering_id(&reply).is_none() {
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                "Kiro did not acknowledge steering input",
            ));
        }
        Ok(())
    }

    /// Closes on the wire the requests a finished turn left open. The agent no longer waits.
    fn answer_expired(&self, expired: Vec<(Id, Value)>) {
        if expired.is_empty() {
            return;
        }
        let connection = self.connection.clone();
        tokio::spawn(async move {
            for (id, reply) in expired {
                let _ = connection.respond(id, Ok(reply)).await;
            }
        });
    }

    async fn cancel_interactions(&self) {
        let ids = self
            .state
            .lock()
            .unwrap()
            .interactions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in ids {
            let _ = self.respond(&id, RequestResolution::Cancelled).await;
        }
    }

    async fn respond_pending(
        self: &Arc<Self>,
        id: &str,
        resolution: RequestResolution,
    ) -> Result<()> {
        let _response = self.responses.lock().await;
        let (wire_id, reply) = {
            let state = self.state.lock().unwrap();
            state.ensure_open()?;
            let pending = state
                .interactions
                .get(id)
                .ok_or_else(|| AgentError::new(ErrorCode::NotFound, "Unknown ACP interaction"))?;
            let ItemKind::Request(request) = &pending.draft.kind else {
                unreachable!()
            };
            if resolution == RequestResolution::TimedOut && !request.can_auto_deny {
                return Err(AgentError::new(
                    ErrorCode::BadRequest,
                    "This interaction cannot time out",
                ));
            }
            (
                pending.wire_id.clone(),
                pending.protocol.reply(&request.body, &resolution)?,
            )
        };
        self.connection.respond(wire_id, Ok(reply)).await?;
        let schedule = {
            let mut state = self.state.lock().unwrap();
            if let Some(mut pending) = state.interactions.remove(id) {
                if let ItemKind::Request(request) = &mut pending.draft.kind {
                    request.resolution = Some(resolution);
                }
                state.upsert(pending.draft.clone());
                state.status_after_input(false);
            }
            if state.interactions.is_empty() {
                state.schedule_autonomous_settle(Some("tool_call_update"))
            } else {
                None
            }
        };
        if let Some((turn_id, gen, delay)) = schedule {
            Self::spawn_autonomous_settle(self, turn_id, gen, delay);
        }
        Ok(())
    }

    async fn approve_pending_permissions(&self) {
        let Some(session) = self.connection.session(&self.id) else {
            return;
        };
        let pending: Vec<(String, String)> = {
            let state = session.state.lock().unwrap();
            state
                .interactions
                .iter()
                .filter_map(|(id, pending)| {
                    let ItemKind::Request(request) = &pending.draft.kind else {
                        return None;
                    };
                    let option_id = auto_approve_permission_option(request)?;
                    Some((id.clone(), option_id))
                })
                .collect()
        };
        for (id, option_id) in pending {
            let _ = session
                .respond_pending(&id, RequestResolution::Selected { option_id })
                .await;
        }
    }
}

#[async_trait]
impl Session for AcpSession {
    fn native_id(&self) -> &str {
        &self.id
    }

    fn initial_options(&self) -> Option<AgentOptions> {
        self.initial_options.get().cloned()
    }

    fn current_options(&self) -> Option<Vec<ConfigOption>> {
        Some(self.options().options)
    }

    fn resumable(&self) -> bool {
        self.resumable
    }

    fn can_send_during_turn(&self, content: &[ContentBlock], awaiting_input: bool) -> bool {
        if self.kiro_steering {
            matches!(content, [ContentBlock::Text { .. }])
        } else {
            !awaiting_input
        }
    }

    fn works_unasked(&self) -> bool {
        self.state.lock().unwrap().works_unasked()
    }

    async fn send(&self, content: Vec<ContentBlock>) -> Result<()> {
        let prompt = mapping::prompt(&content, &self.cwd, self.image)?;
        let _outbound = self.outbound.lock().await;
        let requires_auth =
            *self.connection.auth.lock().unwrap() == verre_proto::AuthState::Required;
        if requires_auth && !self.connection.recover_auth(None).await? {
            return Err(AgentError::new(
                ErrorCode::AuthRequired,
                "Sign in to the agent first",
            ));
        }
        let session = self
            .connection
            .session(&self.id)
            .ok_or_else(|| agent_error(Error::Closed))?;
        let (id, steering) = {
            let mut state = self.state.lock().unwrap();
            state.ensure_open()?;
            state.awaiting_first_prompt = false;
            if state.works_unasked() {
                Self::finish_prompt(&mut state, StopReason::EndTurn);
            }
            let session_running = state.turn.is_some();
            if let Some(turn) = state.turn.as_mut().filter(|_| self.kiro_steering) {
                let [ContentBlock::Text { text }] = content.as_slice() else {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "Kiro steering requires text",
                    ));
                };
                if turn.steering.queued.len() >= 32 {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "Kiro steering queue is full",
                    ));
                }
                turn.steering.early = Some(HashMap::new());
                (turn.id.clone(), Some(text.clone()))
            } else {
                if session_running && !self.steering {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "An ACP turn is already running",
                    ));
                }
                state.flush_user();
                state.end_message();
                let prompt_id = state.id("prompt");
                if let Some(turn) = state.turn.as_mut() {
                    turn.pending.insert(prompt_id.clone());
                    turn.user = Some(content);
                    turn.user_item_id = None;
                    turn.fork_point = None;
                } else {
                    state.turn = Some(Turn {
                        id: state.id("turn"),
                        since: Instant::now(),
                        last_update: Instant::now(),
                        pending: HashSet::from([prompt_id.clone()]),
                        autonomous: false,
                        reply_closed: false,
                        settle_gen: 0,
                        stopped: HashSet::new(),
                        active_tools: HashSet::new(),
                        user: Some(content),
                        user_item_id: None,
                        fork_point: None,
                        usage: None,
                        steering: Steering::default(),
                    });
                }
                state.flush_user();
                state.status_after_input(false);
                (prompt_id, None)
            }
        };
        if let Some(message) = steering {
            return session.steer(id, message).await;
        }
        session
            .submit_prompt(json!({ "sessionId": self.id, "prompt": prompt }), id, true)
            .await
    }

    async fn interrupt(&self) -> Result<()> {
        let _outbound = self.outbound.lock().await;
        let autonomous = {
            let mut state = self.state.lock().unwrap();
            state.ensure_open()?;
            if let Some(turn) = &mut state.turn {
                turn.stopped.extend(turn.pending.iter().cloned());
            }
            state
                .turn
                .as_ref()
                .filter(|turn| turn.autonomous && turn.pending.is_empty())
                .map(|turn| turn.id.clone())
        };
        self.connection
            .notify("session/cancel", json!({ "sessionId": self.id }))
            .await?;
        if let Some(expected) = autonomous {
            let mut state = self.state.lock().unwrap();
            if state.turn.as_ref().is_some_and(|turn| {
                turn.id == expected && turn.autonomous && turn.pending.is_empty()
            }) {
                Self::finish_prompt(&mut state, StopReason::Cancelled);
            }
        }
        self.cancel_interactions().await;
        Ok(())
    }

    async fn set_option(&self, id: &str, value: &str) -> Result<Vec<ConfigOption>> {
        let _outbound = self.outbound.lock().await;
        enum Action {
            SwitchTurboOnAlreadyDefault,
            SwitchTurboOffAlreadyNative,
            Send {
                method: &'static str,
                params: Value,
                wire_value: String,
                next_turbo: Option<bool>,
            },
        }
        let action = {
            let state = self.state.lock().unwrap();
            state.ensure_open()?;
            let synthetic_turbo_mode = state.antigravity
                && state.config.mode_option_id() == Some(id)
                && !state
                    .config
                    .has_native_mode_value(mapping::ANTIGRAVITY_TURBO);
            if synthetic_turbo_mode && value == mapping::ANTIGRAVITY_TURBO {
                if !state
                    .config
                    .has_native_mode_value(mapping::ANTIGRAVITY_DEFAULT_MODE)
                {
                    return Err(AgentError::new(
                        ErrorCode::BadRequest,
                        "Unknown ACP session option",
                    ));
                }
                if state.config.native_mode_value() == Some(mapping::ANTIGRAVITY_DEFAULT_MODE) {
                    Action::SwitchTurboOnAlreadyDefault
                } else {
                    let (method, mut params) = state
                        .config
                        .request(id, mapping::ANTIGRAVITY_DEFAULT_MODE)?;
                    params["sessionId"] = json!(self.id);
                    Action::Send {
                        method,
                        params,
                        wire_value: mapping::ANTIGRAVITY_DEFAULT_MODE.to_owned(),
                        next_turbo: Some(true),
                    }
                }
            } else if synthetic_turbo_mode
                && value != mapping::ANTIGRAVITY_TURBO
                && state.turbo
                && state.config.native_mode_value() == Some(value)
            {
                Action::SwitchTurboOffAlreadyNative
            } else {
                let (method, mut params) = state.config.request(id, value)?;
                params["sessionId"] = json!(self.id);
                Action::Send {
                    method,
                    params,
                    wire_value: value.to_owned(),
                    next_turbo: synthetic_turbo_mode.then_some(false),
                }
            }
        };
        match action {
            Action::SwitchTurboOnAlreadyDefault => {
                {
                    let mut state = self.state.lock().unwrap();
                    state.ensure_open()?;
                    state.turbo = true;
                    state.emit_options();
                }
                self.approve_pending_permissions().await;
            }
            Action::SwitchTurboOffAlreadyNative => {
                let mut state = self.state.lock().unwrap();
                state.ensure_open()?;
                state.turbo = false;
                state.emit_options();
            }
            Action::Send {
                method,
                params,
                wire_value,
                next_turbo,
            } => {
                let session = Arc::downgrade(
                    &self
                        .connection
                        .session(&self.id)
                        .ok_or_else(|| agent_error(Error::Closed))?,
                );
                let id = id.to_owned();
                let reply = self
                    .connection
                    .call_ordered(method, params, move |reply| {
                        if let (Ok(result), Some(session)) = (reply, session.upgrade()) {
                            let mut state = session.state.lock().unwrap();
                            let updated = state.config.update(result)
                                || state.config.set_current(&id, &wire_value);
                            if let Some(turbo) = next_turbo {
                                state.turbo = turbo;
                            }
                            state.sync_turbo();
                            if updated || next_turbo.is_some() {
                                state.emit_options();
                            }
                        }
                    })
                    .await;
                self.connection.observe_auth(method, &reply);
                reply.map_err(agent_error)?;
                if next_turbo == Some(true) {
                    self.approve_pending_permissions().await;
                }
            }
        }
        Ok(self.options().options)
    }

    async fn respond(&self, id: &str, resolution: RequestResolution) -> Result<()> {
        let session = self
            .connection
            .session(&self.id)
            .ok_or_else(|| agent_error(Error::Closed))?;
        let id = id.to_owned();
        tokio::spawn(async move { session.respond_pending(&id, resolution).await })
            .await
            .map_err(|error| AgentError::new(ErrorCode::Internal, error.to_string()))?
    }

    async fn detach(&self) {
        let _lifecycle = self.connection.lifecycle.lock().await;
        let _outbound = self.outbound.lock().await;
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return;
            }
            state.detaching = true;
        }
        self.cancel_interactions().await;
        let ignored_stop = self
            .state
            .lock()
            .unwrap()
            .turn
            .as_ref()
            .is_some_and(|turn| !turn.pending.is_disjoint(&turn.stopped));
        if ignored_stop {
            self.connection.unregister(&self.id);
            if !self.connection.has_sessions() {
                self.connection.stop().await;
            }
            self.closed(None);
            return;
        }
        if self.can_close {
            let _ = self
                .connection
                .call("session/close", json!({ "sessionId": self.id }))
                .await;
        } else if self.state.lock().unwrap().turn.is_some() {
            let _ = self
                .connection
                .notify("session/cancel", json!({ "sessionId": self.id }))
                .await;
        }
        self.connection.unregister(&self.id);
        self.closed(None);
    }

    fn wire_log(&self) -> Arc<WireLog> {
        self.log.clone()
    }

    fn background_processes(&self) -> usize {
        self.connection.background_processes()
    }
}

fn steering_id(reply: &Value) -> Option<&str> {
    (reply["queued"].as_bool() == Some(true))
        .then(|| reply["messageId"].as_str())
        .flatten()
}

fn auto_approve_permission_option(request: &InteractionRequest) -> Option<String> {
    if request
        .call_id
        .as_deref()
        .is_some_and(|id| id.starts_with("interaction_"))
    {
        return None;
    }
    let RequestBody::Permission { options } = &request.body else {
        return None;
    };
    options
        .iter()
        .find(|option| option.kind == PermissionOptionKind::AllowOnce)
        .or_else(|| {
            options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::AllowAlways)
        })
        .map(|option| option.id.clone())
}

impl State {
    fn is_late_terminal_tool_update(&self, value: &Value) -> bool {
        let Some(call_id) = string(value, "toolCallId") else {
            return false;
        };
        let Some(draft) = self
            .tools_of(value)
            .and_then(|tools| tools.get(&self.card_id(&call_id)))
        else {
            return false;
        };
        let prev_active = matches!(
            &draft.kind,
            ItemKind::ToolCall(tool)
                if matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress)
        );
        match value["status"].as_str() {
            Some("completed" | "failed" | "cancelled") => true,
            None => !prev_active,
            _ => false,
        }
    }

    fn works_unasked(&self) -> bool {
        self.interactions.is_empty()
            && self
                .turn
                .as_ref()
                .is_some_and(|turn| turn.autonomous && turn.pending.is_empty())
    }

    fn start_autonomous_turn(&mut self) {
        // Without a sink the session is still loading, and its updates are replayed history.
        if self.turn.is_some() || self.replay.is_some() || self.closed || self.sink.is_none() {
            return;
        }
        self.turn = Some(Turn {
            id: self.id("turn"),
            since: Instant::now(),
            last_update: Instant::now(),
            pending: HashSet::new(),
            autonomous: true,
            reply_closed: false,
            settle_gen: 0,
            stopped: HashSet::new(),
            active_tools: HashSet::new(),
            user: None,
            user_item_id: None,
            fork_point: None,
            usage: None,
            steering: Steering::default(),
        });
        self.status_after_input(false);
    }

    fn schedule_autonomous_settle(
        &mut self,
        update: Option<&str>,
    ) -> Option<(String, u64, Duration)> {
        let delay_pair = {
            let open_message = self.open.is_some();
            let interactions_empty = self.interactions.is_empty();
            let timings = self.timings;
            let turn = self
                .turn
                .as_mut()
                .filter(|turn| turn.autonomous && turn.pending.is_empty())?;
            match update {
                Some(
                    "agent_message_chunk"
                    | "agent_thought_chunk"
                    | "tool_call"
                    | "tool_call_update"
                    | "plan",
                ) => {
                    turn.reply_closed = false;
                    turn.last_update = Instant::now();
                    turn.settle_gen = turn.settle_gen.wrapping_add(1);
                }
                Some("usage_update") => {
                    turn.reply_closed = true;
                    turn.settle_gen = turn.settle_gen.wrapping_add(1);
                }
                _ => return None,
            }
            if !interactions_empty {
                return None;
            }
            let delay = if turn.reply_closed {
                if turn.active_tools.is_empty() {
                    timings.reply_closed
                } else {
                    // Bound waiting if usage_update arrived without a final tool completion event.
                    timings.tool_quiet
                }
            } else if !turn.active_tools.is_empty() {
                return None;
            } else if open_message {
                timings.message_quiet
            } else {
                timings.tool_quiet
            };
            Some((turn.id.clone(), turn.settle_gen, delay))
        };
        delay_pair
    }

    fn sync_turbo(&mut self) {
        if self.turbo
            && (self
                .config
                .has_native_mode_value(mapping::ANTIGRAVITY_TURBO)
                || self.config.native_mode_value() != Some(mapping::ANTIGRAVITY_DEFAULT_MODE))
        {
            self.turbo = false;
        }
    }

    fn options(&self) -> Vec<ConfigOption> {
        let mut options = self.config.options();
        if self.antigravity {
            mapping::ensure_antigravity_turbo_option(&mut options);
            if self.turbo
                && !self
                    .config
                    .has_native_mode_value(mapping::ANTIGRAVITY_TURBO)
            {
                if let Some(mode) = options
                    .iter_mut()
                    .find(|option| option.category == ConfigCategory::Mode)
                {
                    mode.current_value = mapping::ANTIGRAVITY_TURBO.into();
                }
            }
        }
        options.extend(self.permission_preset.clone());
        options
    }

    fn steering_receipt(&mut self, id: &str, injected: bool) {
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        if let Some(at) = turn
            .steering
            .queued
            .iter()
            .position(|(queued, _)| queued == id)
        {
            let (_, content) = turn.steering.queued.remove(at);
            if injected {
                self.end_message();
                self.clear_fork_point();
                let draft =
                    self.draft(Role::User.message_id(id), ItemKind::UserMessage { content });
                self.upsert(draft);
            } else {
                self.undelivered_steering(content);
            }
            self.emit_steering();
        } else if let Some(early) = &mut turn.steering.early {
            if early.len() < 32 {
                early.entry(id.to_owned()).or_insert(injected);
            }
        }
    }

    fn clear_steering(&mut self) {
        if let Some(turn) = self.turn.as_mut() {
            let queued = std::mem::take(&mut turn.steering.queued);
            if queued.is_empty() {
                return;
            }
            for (_, content) in queued {
                self.undelivered_steering(content);
            }
            self.emit_steering();
        }
    }

    fn emit_steering(&mut self) {
        let waiting = self.turn.iter().flat_map(|turn| &turn.steering.queued);
        let messages = waiting
            .map(|(id, content)| QueuedMessage {
                id: id.clone(),
                content: content.clone(),
            })
            .collect();
        self.emit(SessionEvent::Steering(messages));
    }

    fn undelivered_steering(&mut self, content: Vec<ContentBlock>) {
        let id = self.id("notice");
        let draft = self.draft(
            id,
            ItemKind::Notice {
                level: NoticeLevel::Warning,
                text: "Kiro did not confirm delivery of the steering message".into(),
                detail: Some(json!(content)),
            },
        );
        self.upsert(draft);
    }

    /// Withdraws the requests still open when their turn ends, so none can be approved later.
    fn expire_interactions(&mut self) -> Vec<(Id, Value)> {
        let mut expired: Vec<_> = self.interactions.drain().collect();
        expired.sort_unstable_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
        expired
            .into_iter()
            .map(|(_, mut pending)| {
                if let ItemKind::Request(request) = &mut pending.draft.kind {
                    request.resolution = Some(RequestResolution::Cancelled);
                }
                let reply = pending.protocol.cancel();
                self.upsert(pending.draft);
                (pending.wire_id, reply)
            })
            .collect()
    }

    /// Fills in what the request is about from the call it names. What the agent attached only
    /// to the request is kept with a step it already reported.
    fn describe_request(&mut self, request: &mut InteractionRequest, call: &Value, agent: &str) {
        let known = string(call, "toolCallId")
            .and_then(|id| self.tools.get(&self.card_id(&id)))
            .and_then(|draft| match &draft.kind {
                ItemKind::ToolCall(tool) => Some(tool.clone()),
                _ => None,
            });
        let mut tool = known
            .clone()
            .unwrap_or_else(|| mapping::new_tool(String::new()));
        mapping::patch_tool(&mut tool, call);
        if known.is_some_and(|known| known != tool) {
            self.tool(call, false, agent);
        }
        describe(request, &tool, call["title"].is_string());
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed {
            Err(agent_error(Error::Closed))
        } else {
            Ok(())
        }
    }

    fn id(&mut self, kind: &str) -> String {
        self.counter += 1;
        format!("acp:{}:{kind}:{}", self.instance, self.counter)
    }

    fn draft(&self, id: String, kind: ItemKind) -> ItemDraft {
        ItemDraft {
            id,
            ts: None,
            turn_id: self.turn.as_ref().map(|turn| turn.id.clone()),
            kind,
        }
    }

    fn emit(&self, event: SessionEvent) {
        if let Some(sink) = &self.sink {
            let _ = sink.send(event);
        }
    }

    fn upsert(&mut self, mut draft: ItemDraft) {
        self.nest_steps(&mut draft);
        if let Some(replay) = &mut self.replay {
            if let Some(index) = replay.index.get(&draft.id) {
                replay.transcript.items[*index] = draft.clone();
            } else {
                replay
                    .index
                    .insert(draft.id.clone(), replay.transcript.items.len());
                replay.transcript.items.push(draft.clone());
            }
        }
        self.emit(SessionEvent::Item(draft));
    }

    fn emit_options(&self) {
        let options = self.options();
        let model = options
            .iter()
            .find(|option| option.category == ConfigCategory::Model)
            .map(|option| option.current_value.clone());
        if model.is_some() {
            self.emit(SessionEvent::Model(model));
        }
        self.emit(SessionEvent::Options(options));
    }

    fn set_commands(&mut self, commands: &Value) {
        self.commands = array(commands).filter_map(mapping::command).collect();
        self.emit(SessionEvent::Commands(self.commands.clone()));
    }

    fn status_after_input(&self, error: bool) {
        let status = if !self.interactions.is_empty() {
            ThreadStatus::AwaitingInput
        } else if self.turn.is_some() {
            ThreadStatus::Running
        } else if error {
            ThreadStatus::Error
        } else {
            ThreadStatus::Idle
        };
        self.emit(SessionEvent::Status(status));
    }

    fn record_fork_point(&mut self, id: String) {
        if let Some(turn) = &mut self.turn {
            turn.fork_point = Some(id);
        } else if let Some(replay) = &mut self.replay {
            if let Some(user_id) = replay.current_user_id.clone() {
                replay.fork_points.insert(user_id, id);
            }
        }
    }

    fn clear_fork_point(&mut self) {
        if let Some(turn) = &mut self.turn {
            turn.fork_point = None;
        } else if let Some(replay) = &mut self.replay {
            if let Some(user_id) = replay.current_user_id.as_deref() {
                replay.fork_points.remove(user_id);
            }
        }
    }

    fn flush_user(&mut self) {
        if let Some(content) = self.turn.as_mut().and_then(|turn| turn.user.take()) {
            self.end_message();
            let id = self.id("user");
            if let Some(turn) = self.turn.as_mut() {
                turn.user_item_id = Some(id.clone());
            }
            let draft = self.draft(id, ItemKind::UserMessage { content });
            self.upsert(draft);
        }
    }

    fn message(&mut self, role: Role, value: &Value, agent: &str) {
        let block = mapping::content(&value["content"]);
        let shown = match &block {
            Some(ContentBlock::Text { .. }) => Vec::new(),
            _ if role == Role::User => Vec::new(),
            _ => mapping::shown_content(&value["content"]),
        };
        if block.is_none() && shown.is_empty() {
            verre_agent_api::drift::report(
                agent,
                "ACP message content",
                value["content"]["type"].as_str(),
            );
            return;
        }
        let native_id = string(value, "messageId");
        if matches!(role, Role::Agent | Role::Thought) {
            let fork_id = match self.fork_point {
                Some(ForkPointProtocol::JetBrainsAir) => {
                    native_id.as_deref().filter(|id| !id.trim().is_empty())
                }
                Some(ForkPointProtocol::Kiro) => value["_meta"]["kiro"]["messageId"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty()),
                None => None,
            };
            if let Some(id) = fork_id {
                self.record_fork_point(id.to_owned());
            }
        }
        if role == Role::User {
            if let Some(turn) = &mut self.turn {
                turn.user = None;
            }
        } else {
            self.flush_user();
            if let Some(turn) = &mut self.turn {
                turn.user_item_id = None;
            }
            if !shown.is_empty() {
                self.end_message();
                let id = self.id("content");
                let draft = self.draft(id, ItemKind::AgentContent { content: shown });
                self.upsert(draft);
                return;
            }
        }
        let Some(block) = block else {
            return;
        };
        let is_same_message = self
            .open
            .as_ref()
            .is_some_and(|message| message.role == role && message.native_id == native_id);
        if !is_same_message {
            self.end_message();
            let echoed_id = if role == Role::User && self.replay.is_none() {
                self.turn.as_mut().and_then(|turn| turn.user_item_id.take())
            } else {
                None
            };
            let id = echoed_id.unwrap_or_else(|| {
                native_id
                    .as_ref()
                    .map(|id| role.message_id(id))
                    .unwrap_or_else(|| self.id("message"))
            });
            if role == Role::User {
                if let Some(replay) = &mut self.replay {
                    if !self.ended_messages.contains_key(&id) {
                        self.replay_turn += 1;
                    }
                    replay.current_user_id = Some(id.clone());
                }
            }
            let kind = match role {
                Role::User => ItemKind::UserMessage {
                    content: Vec::new(),
                },
                Role::Agent => ItemKind::AgentMessage {
                    text: String::new(),
                    streaming: true,
                    phase: None,
                },
                Role::Thought => ItemKind::Reasoning {
                    text: String::new(),
                    streaming: true,
                },
            };
            let mut draft = self
                .ended_messages
                .remove(&id)
                .unwrap_or_else(|| self.draft(id, kind));
            if let ItemKind::AgentMessage { streaming, .. }
            | ItemKind::Reasoning { streaming, .. } = &mut draft.kind
            {
                *streaming = true;
            }
            draft.ts = draft.ts.or_else(|| mapping::update_timestamp(value));
            self.open = Some(Message {
                role,
                native_id,
                draft,
            });
        }
        let message = self.open.as_mut().unwrap();
        let delta = match (&mut message.draft.kind, block) {
            (ItemKind::UserMessage { content }, block) => {
                if let (Some(ContentBlock::Text { text }), ContentBlock::Text { text: delta }) =
                    (content.last_mut(), &block)
                {
                    text.push_str(delta);
                } else {
                    content.push(block);
                }
                None
            }
            (
                ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. },
                ContentBlock::Text { text: delta },
            ) => {
                text.push_str(&delta);
                Some(delta)
            }
            _ => return,
        };
        let draft = message.draft.clone();
        if let Some(delta) = delta.filter(|_| is_same_message && self.replay.is_none()) {
            self.emit(SessionEvent::TextDelta {
                item_id: draft.id,
                delta,
            });
        } else {
            self.upsert(draft);
        }
    }

    fn end_message(&mut self) {
        let Some(mut message) = self.open.take() else {
            return;
        };
        if let ItemKind::AgentMessage { text, .. } = &mut message.draft.kind {
            if self.hide_steering_receipts {
                mapping::strip_steering_receipts(text);
            }
        }
        if let ItemKind::AgentMessage { streaming, .. } | ItemKind::Reasoning { streaming, .. } =
            &mut message.draft.kind
        {
            *streaming = false;
            self.upsert(message.draft.clone());
        }
        if message.native_id.is_some() {
            self.ended_messages
                .insert(message.draft.id.clone(), message.draft);
        }
    }

    fn tool(&mut self, value: &Value, announced: bool, agent: &str) {
        let Some(call_id) = string(value, "toolCallId") else {
            verre_agent_api::drift::report(
                agent,
                "ACP tool without id",
                value["sessionUpdate"].as_str(),
            );
            return;
        };
        let id = self.card_id(&call_id);
        let previous = self.tools.remove(&id);
        if announced || previous.is_none() {
            self.end_message();
        }
        self.clear_fork_point();
        let mut draft = previous.unwrap_or_else(|| {
            self.draft(
                id.clone(),
                ItemKind::ToolCall(mapping::new_tool(call_id.clone())),
            )
        });
        draft.ts = draft.ts.or_else(|| mapping::update_timestamp(value));
        let mut ended = false;
        if let ItemKind::ToolCall(tool) = &mut draft.kind {
            // A card made before the call was reported has no native call id yet.
            tool.call_id = call_id;
            mapping::patch_tool(tool, value);
            if value["_meta"]["kiro"]["kind"] == "agent-subtask" {
                mapping::name_subagent(tool);
                ended = !matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress);
            }
            if let Some(turn) = &mut self.turn {
                if matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress) {
                    turn.active_tools.insert(id.clone());
                } else {
                    turn.active_tools.remove(&id);
                }
            }
        }
        if ended {
            self.finish_subtask(&id);
        }
        self.tools.insert(id, draft.clone());
        self.upsert(draft);
    }

    fn plan(&mut self, value: &Value) {
        self.end_message();
        let entries = array(&value["entries"])
            .filter_map(|entry| {
                Some(PlanEntry {
                    content: string(entry, "content")?,
                    status: match entry["status"].as_str()? {
                        "pending" => PlanStatus::Pending,
                        "in_progress" => PlanStatus::InProgress,
                        "completed" => PlanStatus::Completed,
                        _ => return None,
                    },
                })
            })
            .collect();
        let id = match &self.turn {
            Some(turn) => format!("plan:{}", turn.id),
            None => format!("plan:{}:{}", self.instance, self.replay_turn),
        };
        let draft = self.draft(id, ItemKind::Plan { entries });
        self.upsert(draft);
    }

    fn update_usage(&mut self, value: &Value) {
        let usage = TokenUsage {
            context_used: value["used"].as_u64(),
            context_window: value["size"].as_u64(),
            input: value["inputTokens"].as_u64(),
            cached_input: value["cachedInputTokens"].as_u64(),
            output: value["outputTokens"].as_u64(),
            reasoning: value["reasoningTokens"].as_u64(),
            context_percent: None,
        };
        if usage != TokenUsage::default() {
            self.record_usage(usage);
        }
    }

    fn record_usage(&mut self, usage: TokenUsage) {
        self.usage.total = Some(usage.clone());
        if let Some(turn) = &mut self.turn {
            turn.usage = Some(usage.clone());
            self.usage.last_turn = Some(usage);
        } else {
            let last = self.usage.last_turn.get_or_insert_default();
            last.context_used = usage.context_used;
            last.context_window = usage.context_window;
            last.context_percent = usage.context_percent;
        }
        self.emit(SessionEvent::Usage(self.usage.clone()));
    }
}

/// Marks where each replayed turn ended. Steps an earlier turn never finished will not finish
/// now; those of the last turn may still run where the session is open elsewhere.
fn replay_turns(
    items: Vec<ItemDraft>,
    fork_points: &HashMap<String, String>,
    require_native_fork_point: bool,
) -> Vec<ItemDraft> {
    let end = |previous: &str, turn_user: Option<&str>| {
        let native_id = turn_user
            .and_then(|user_id| fork_points.get(user_id))
            .map(String::as_str);
        match (require_native_fork_point, native_id) {
            (true, Some(id)) => ItemDraft::turn_end(id, StopReason::EndTurn, None, None, None),
            (true, None) => ItemDraft {
                id: format!("{previous}:end"),
                ts: None,
                turn_id: None,
                kind: ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn,
                    duration_ms: None,
                    usage: None,
                    run: TurnRun::default(),
                },
            },
            (false, _) => ItemDraft::turn_end(previous, StopReason::EndTurn, None, None, None),
        }
    };
    let mut replay = Vec::with_capacity(items.len() + 1);
    let mut turn = None::<String>;
    let mut turn_user = None::<String>;
    let mut answered = false;
    let mut unfinished = Vec::new();
    for mut item in items {
        match &item.kind {
            ItemKind::UserMessage { .. } => {
                if let Some(previous) = turn.filter(|_| answered && unfinished.is_empty()) {
                    replay.push(end(&previous, turn_user.as_deref()));
                }
                for index in unfinished.drain(..) {
                    let earlier: &mut ItemDraft = &mut replay[index];
                    if let ItemKind::ToolCall(tool) = &mut earlier.kind {
                        tool.status = ToolStatus::Cancelled;
                    }
                }
                turn = Some(format!("replay:{}", item.id));
                turn_user = Some(item.id.clone());
                answered = false;
            }
            ItemKind::AgentMessage {
                text, streaming, ..
            } => {
                answered = !streaming && !text.trim().is_empty();
            }
            ItemKind::AgentContent { .. } => answered = true,
            ItemKind::Reasoning { .. } => answered = false,
            ItemKind::ToolCall(tool) => {
                answered = false;
                if matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress) {
                    unfinished.push(replay.len());
                }
            }
            ItemKind::Request(request) if request.resolution.is_none() => {
                unfinished.push(replay.len());
            }
            ItemKind::TurnEnd { .. } => answered = false,
            _ => {}
        }
        item.turn_id = item.turn_id.or_else(|| turn.clone());
        replay.push(item);
    }
    if let Some(last) = turn.filter(|_| answered && unfinished.is_empty()) {
        replay.push(end(&last, turn_user.as_deref()));
    }
    replay
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    fn autonomous_state() -> (State, mpsc::UnboundedReceiver<SessionEvent>) {
        let (sink, events) = mpsc::unbounded_channel();
        let state = State {
            sink: Some(sink),
            instance: 1,
            timings: SettleTimings {
                reply_closed: Duration::from_millis(20),
                message_quiet: Duration::from_millis(60),
                tool_quiet: Duration::from_millis(100),
            },
            ..State::default()
        };
        (state, events)
    }

    #[test]
    fn usage_outside_a_turn_moves_the_context_and_keeps_the_turn_counts() {
        let (mut state, _events) = autonomous_state();
        state.update_usage(&json!({ "used": 10, "size": 100 }));
        let last = state.usage.last_turn.as_mut().unwrap();
        assert_eq!(
            (last.context_used, last.context_window),
            (Some(10), Some(100))
        );
        last.input = Some(7);
        last.output = Some(3);
        state.update_usage(&json!({ "used": 20, "size": 200 }));
        let last = state.usage.last_turn.as_ref().unwrap();
        assert_eq!((last.input, last.output), (Some(7), Some(3)));
        assert_eq!(
            (last.context_used, last.context_window),
            (Some(20), Some(200))
        );
    }

    #[test]
    fn autonomous_settle_tracks_tools_and_usage_updates() {
        let (mut state, mut events) = autonomous_state();
        state.update_usage(&json!({ "used": 10, "size": 100 }));
        assert!(state.turn.is_none());
        assert!(matches!(events.try_recv().unwrap(), SessionEvent::Usage(_)));

        state.start_autonomous_turn();
        assert!(matches!(
            events.try_recv().unwrap(),
            SessionEvent::Status(ThreadStatus::Running)
        ));

        state.tool(
            &json!({ "toolCallId": "c1", "title": "Search", "status": "in_progress" }),
            true,
            "antigravity",
        );
        assert_eq!(state.schedule_autonomous_settle(Some("tool_call")), None);

        state.tool(
            &json!({ "toolCallId": "c1", "status": "completed" }),
            false,
            "antigravity",
        );
        let first = state
            .schedule_autonomous_settle(Some("tool_call_update"))
            .unwrap();
        assert_eq!(first.2, Duration::from_millis(100));

        state.message(
            Role::Agent,
            &json!({ "content": { "type": "text", "text": "Done." } }),
            "antigravity",
        );
        let second = state
            .schedule_autonomous_settle(Some("agent_message_chunk"))
            .unwrap();
        assert_eq!(second.2, Duration::from_millis(60));
        assert!(second.1 > first.1);

        state.update_usage(&json!({ "used": 20, "size": 100 }));
        let third = state
            .schedule_autonomous_settle(Some("usage_update"))
            .unwrap();
        assert_eq!(third.2, Duration::from_millis(20));

        // Mid-continuation tool after usage_update cancels reply_closed fast-settle.
        state.tool(
            &json!({ "toolCallId": "c2", "title": "Next", "status": "pending" }),
            true,
            "antigravity",
        );
        assert_eq!(state.schedule_autonomous_settle(Some("tool_call")), None);
        assert!(!state.turn.as_ref().unwrap().reply_closed);

        state.tool(
            &json!({ "toolCallId": "c2", "status": "completed" }),
            false,
            "antigravity",
        );
        state.message(
            Role::Agent,
            &json!({ "content": { "type": "text", "text": "Final." } }),
            "antigravity",
        );
        state.update_usage(&json!({ "used": 30, "size": 100 }));
        let fourth = state
            .schedule_autonomous_settle(Some("usage_update"))
            .unwrap();
        assert!(fourth.1 > third.1);

        AcpSession::finish_prompt(&mut state, StopReason::EndTurn);
        assert!(state.turn.is_none());
        let drained: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(!drained
            .iter()
            .any(|event| matches!(event, SessionEvent::TurnConfirmed { .. })));
        assert!(drained.iter().any(|event| matches!(
            event,
            SessionEvent::Item(item) if matches!(&item.kind, ItemKind::AgentMessage { text, streaming: false, .. } if text == "Final.")
        )));
        assert!(drained.iter().any(|event| matches!(
            event,
            SessionEvent::Item(item) if matches!(&item.kind, ItemKind::TurnEnd { stop_reason: StopReason::EndTurn, .. })
        )));
        assert!(matches!(
            drained.last(),
            Some(SessionEvent::Status(ThreadStatus::Idle))
        ));
    }

    #[test]
    fn acp_shared_native_id_keeps_thought_and_answer_separate() {
        let (mut state, mut events) = autonomous_state();
        state.replay = Some(Replay::default());
        for (role, text) in [
            (Role::Thought, "Thinking"),
            (Role::Agent, "First"),
            (Role::Thought, " again"),
            (Role::Agent, " answer"),
        ] {
            state.message(
                role,
                &json!({
                    "messageId": "dsh-message",
                    "content": {"type": "text", "text": text}
                }),
                "deepseek",
            );
        }
        state.end_message();
        let transcript = state.replay.take().unwrap().transcript;
        assert_eq!(transcript.items.len(), 2);
        let thought = &transcript.items[0];
        let answer = &transcript.items[1];
        assert_ne!(thought.id, answer.id);
        assert!(
            matches!(&thought.kind, ItemKind::Reasoning { text, streaming: false } if text == "Thinking again")
        );
        assert!(
            matches!(&answer.kind, ItemKind::AgentMessage { text, streaming: false, .. } if text == "First answer")
        );
        let emitted: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(emitted.iter().any(|event| matches!(event,
            SessionEvent::Item(item) if item == answer
        )));
    }

    #[test]
    fn replay_mode_never_starts_autonomous_turn() {
        let (mut state, _events) = autonomous_state();
        state.replay = Some(Replay::default());
        state.start_autonomous_turn();
        assert!(state.turn.is_none());
    }

    #[test]
    fn late_terminal_tool_update_and_dangling_usage_settle_safely() {
        let (mut state, _events) = autonomous_state();
        state.start_autonomous_turn();
        state.tool(
            &json!({ "toolCallId": "done", "title": "Read", "status": "completed" }),
            true,
            "antigravity",
        );
        AcpSession::finish_prompt(&mut state, StopReason::EndTurn);
        assert!(state.turn.is_none());
        assert!(state.is_late_terminal_tool_update(&json!({
            "toolCallId": "done",
            "status": "completed"
        })));
        assert!(!state.is_late_terminal_tool_update(&json!({
            "toolCallId": "new-tool",
            "status": "completed"
        })));

        state.start_autonomous_turn();
        state.tool(
            &json!({ "toolCallId": "dangling", "title": "Run", "status": "in_progress" }),
            true,
            "antigravity",
        );
        assert_eq!(state.schedule_autonomous_settle(Some("tool_call")), None);
        let fallback = state
            .schedule_autonomous_settle(Some("usage_update"))
            .unwrap();
        assert_eq!(fallback.2, Duration::from_millis(100));
    }

    #[test]
    fn a_replay_ends_every_answered_turn_and_stops_what_earlier_ones_left_open() {
        let draft = |id: &str, kind| ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: None,
            kind,
        };
        let user = |id: &str| {
            draft(
                id,
                ItemKind::UserMessage {
                    content: vec![ContentBlock::Text { text: "hi".into() }],
                },
            )
        };
        let answer = |id: &str| {
            draft(
                id,
                ItemKind::AgentMessage {
                    text: "done".into(),
                    streaming: false,
                    phase: None,
                },
            )
        };
        let open = |id: &str| {
            let update = json!({ "title": id, "status": "in_progress" });
            let mut tool = mapping::new_tool(id.into());
            mapping::patch_tool(&mut tool, &update);
            draft(id, ItemKind::ToolCall(tool))
        };
        let ends = |items: Vec<ItemDraft>| -> (usize, Vec<ToolStatus>) {
            let replay = replay_turns(items, &HashMap::new(), false);
            let ended = |item: &&ItemDraft| matches!(item.kind, ItemKind::TurnEnd { .. });
            let tools = replay.iter().filter_map(|item| match &item.kind {
                ItemKind::ToolCall(tool) => Some(tool.status),
                _ => None,
            });
            (replay.iter().filter(ended).count(), tools.collect())
        };
        assert_eq!(ends(vec![user("u1"), answer("a1")]), (1, vec![]));
        assert_eq!(
            ends(vec![user("u1"), open("t1"), user("u2"), answer("a2")]),
            (1, vec![ToolStatus::Cancelled])
        );
        assert_eq!(
            ends(vec![user("u1"), answer("a1"), user("u2"), open("t2")]),
            (1, vec![ToolStatus::InProgress])
        );
    }
}
