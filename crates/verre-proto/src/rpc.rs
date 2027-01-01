//! Envelopes, methods and events of the UI protocol.
//!
//! Transport: one WebSocket at `/api/ws`, JSON text frames (or gzip-compressed binary frames
//! for large server-to-client payloads when negotiated in `app.hello`).
//! - client -> server: [`RpcRequest`]
//! - server -> client: [`RpcResponse`] (has `id`) or [`ServerEvent`] (has `event`)
//!
//! The method catalogue lives in `docs/API.md`; parameter and result types are below.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::*;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RpcRequest {
    #[ts(type = "number")]
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ErrorCode {
    BadRequest,
    Unauthorized,
    NotFound,
    /// The agent binary is missing or failed to start.
    AgentUnavailable,
    /// The agent needs the user to sign in first.
    AuthRequired,
    /// The thread is read-only history that the agent cannot continue.
    NotResumable,
    Busy,
    /// Processes started by the thread are still running; retry with `force` to end them.
    BackgroundWork,
    DeliveryUnknown,
    /// The agent came back with looser permissions than the thread showed, so nothing was sent.
    PermissionsWidened,
    /// The user took the message back before it reached the agent.
    Cancelled,
    FolderMissing,
    NotAFolder,
    FileMissing,
    /// The system does not let Verre read this file or folder.
    AccessDenied,
    /// Verre may not write to its own data folder.
    SaveFailed,
    DiskFull,
    /// The system has nothing that could open this, or what it started failed at once.
    NoOpener,
    /// There is no editor to open this file with, and the system would run it instead.
    NoEditor,
    /// No terminal program was found on this machine.
    NoTerminal,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
}

/// Exactly one of `result` and `error` is present.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct RpcResponse {
    #[ts(type = "number")]
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "event", content = "data", rename_all_fields = "camelCase")]
#[ts(export)]
#[allow(clippy::large_enum_variant)]
pub enum ServerEvent {
    #[serde(rename = "app.resync")]
    AppResync {},
    /// Sent only for threads this connection opened. `seq` increases by one per thread.
    #[serde(rename = "thread.event")]
    Thread {
        thread_id: String,
        #[ts(type = "number")]
        seq: u64,
        event: ThreadEvent,
    },
    #[serde(rename = "thread.completed")]
    ThreadCompleted { thread: ThreadSummary },
    #[serde(rename = "threads.upserted")]
    ThreadsUpserted { threads: Vec<ThreadSummary> },
    #[serde(rename = "threads.removed")]
    ThreadsRemoved { thread_ids: Vec<String> },
    #[serde(rename = "agents.updated")]
    AgentsUpdated { agents: Vec<AgentInfo> },
    #[serde(rename = "agents.changed")]
    AgentChanged { agent: AgentInfo },
    /// A background read found that the agent now offers other options than those cached and
    /// already returned by `agents.options`; clients showing that agent's options ask again.
    #[serde(rename = "agents.optionsChanged")]
    AgentOptionsChanged { agent_id: String },
    /// Another window or device changed the settings. Carries nothing, as they may hold secrets;
    /// clients read them again.
    #[serde(rename = "settings.changed")]
    SettingsChanged {},
    #[serde(rename = "projects.updated")]
    ProjectsUpdated { projects: Vec<Project> },
    /// Background history indexing progress for one agent.
    #[serde(rename = "index.progress")]
    IndexProgress {
        agent_id: String,
        scanned: u32,
        total: u32,
        done: bool,
    },
    #[serde(rename = "remote.updated")]
    RemoteUpdated { status: RemoteStatus },
    /// Settings → Storage changed where quick chats or voice models are kept.
    #[serde(rename = "storage.updated")]
    StorageUpdated { status: StorageStatus },
    /// Local desktop shell request to focus a specific thread (e.g. notification click). Only
    /// local clients receive it; paired devices stay where they are.
    #[serde(rename = "app.navigate")]
    AppNavigate {
        thread_id: String,
        /// The saved host the thread lives on; missing for a thread of this machine.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        host_id: Option<String>,
    },
    /// The saved hosts changed. Only local clients receive it.
    #[serde(rename = "hosts.updated")]
    HostsUpdated { hosts: Vec<SavedHost> },
    /// Download and install progress for the on-demand local voice engine.
    #[serde(rename = "voice.progress")]
    VoiceProgress {
        stage: String,
        #[ts(type = "number")]
        downloaded_bytes: u64,
        #[ts(type = "number")]
        total_bytes: u64,
        done: bool,
        error: Option<String>,
    },
    /// Download and install progress for in-app desktop updates.
    #[serde(rename = "update.progress")]
    UpdateProgress {
        stage: String,
        #[ts(type = "number")]
        downloaded_bytes: u64,
        #[ts(type = "number | null")]
        total_bytes: Option<u64>,
        done: bool,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Empty {}

// --- app ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct HelloParams {
    pub client_name: String,
    pub protocol_version: u32,
    /// The session string from `POST /api/auth/local` or `/api/auth/pair`. A connection can call nothing
    /// else until a hello with a valid session succeeded.
    pub session: Option<String>,
    /// Outbound frame encodings this client can decode (currently `"gzip"`). When negotiated, the
    /// server may send large JSON payloads as compressed binary WebSocket frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<Vec<String>>,
    /// The client reads the body of a tool call with `threads.item` when the user opens it, also
    /// while the call runs. `collapsed` pages then leave out the bodies of running calls too, and
    /// `threads.rollback` and `thread.event`s carry every call over 1 KiB with `omitted` content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bodies_on_demand: Option<bool>,
}

/// Body of a successful `POST /api/auth/local` or `POST /api/auth/pair`. The client keeps `session` in
/// origin-scoped storage and presents it in `app.hello` and as `Authorization: Bearer` on HTTP calls.
/// Verre sets no cookies.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AuthSession {
    pub session: String,
    pub remote_client: bool,
}

/// UI preferences of the calling device (theme, language, layout). Opaque to the core.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Prefs {
    pub prefs: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AppInfo {
    pub version: String,
    pub protocol_version: u32,
    /// `windows`, `macos` or `linux`: the machine the core runs on.
    pub platform: String,
    pub hostname: String,
    pub home_dir: String,
    /// Verre's data folder. Quick chats and voice models may be kept elsewhere (`storage.status`).
    pub data_dir: String,
    /// Every folder whose subfolders are Verre quick chats: the one new chats go to first, then
    /// the folders earlier ones still run in.
    pub quick_chat_dirs: Vec<String>,
    #[serde(default)]
    pub builtin_agent_ids: Vec<String>,
    #[serde(default)]
    pub manage_host: bool,
    /// This connection comes from another device.
    pub remote_client: bool,
    /// Why the search index on disk could not open. Verre then keeps it in memory, so search
    /// and the session list are rebuilt on every launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub index_error: Option<String>,
    /// Part of `config.json` could not be used, so defaults stand in for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub settings_problem: Option<SettingsProblem>,
    /// This copy of Verre can replace itself with a newer signed release, so `autoUpdate` works.
    #[serde(default)]
    pub self_update: bool,
    /// The desktop app runs this core and shows `app.notify` as a system notification. Without it
    /// a page shows its own.
    #[serde(default)]
    pub popups: bool,
    /// The machine's own clock, unix ms, so a device whose clock is off still counts down right.
    #[serde(default)]
    #[ts(type = "number")]
    pub host_time: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SettingsProblem {
    /// The settings left out, such as `customAcpAgents.1`. Empty when the whole file was unreadable.
    pub fields: Vec<String>,
    /// A copy of the file as it was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub backup: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub available: bool,
    pub can_auto_install: bool,
    pub release_url: Option<String>,
    pub notes: Option<String>,
    pub published_at: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct UpdateInstallParams {
    #[serde(default)]
    #[ts(optional)]
    pub force: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct UpdateInstallResult {
    pub restarting: bool,
    pub opened_external: bool,
}

// --- agents ------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentsResult {
    pub agents: Vec<AgentInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AuthenticateParams {
    pub agent_id: String,
    pub method_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct AgentOptionsParams {
    pub agent_id: String,
    pub cwd: Option<String>,
    /// Choices already made in the new-thread form (option id to value). Dependent options, such as the
    /// thinking levels of the chosen model, are returned for these choices.
    pub selected: Option<BTreeMap<String, String>>,
    /// The user explicitly asked to load options from the agent. Only then may an agent that reports its
    /// options per session create one; that session is used for the thread the user starts next.
    pub prepare: Option<bool>,
}

/// What the user needs to finish a sign-in that continues outside Verre (device-code flows).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AuthenticateResult {
    pub message: Option<String>,
    pub url: Option<String>,
    pub code: Option<String>,
}

/// What a new thread of this agent would start with. Comes from the agent, possibly cached.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentOptionsResult {
    pub options: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
    /// Nothing is cached yet and this agent only reports options from a session. The UI offers an explicit
    /// "load options" action (`prepare`) and otherwise starts the thread with the agent's defaults.
    #[serde(default)]
    pub needs_session: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentMentionsParams {
    pub agent_id: String,
    pub cwd: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentMentionsResult {
    pub targets: Vec<MentionTarget>,
}

// --- projects ----------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProjectsResult {
    pub projects: Vec<Project>,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProjectArchiveResult {
    pub archived_count: u32,
    #[serde(default)]
    pub archived_thread_ids: Vec<String>,
    #[serde(default)]
    pub failures: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ProjectArchiveParams {
    pub path: String,
    // A retry is restricted to the failed threads that still qualify.
    pub thread_ids: Option<std::collections::BTreeSet<String>>,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProjectAddParams {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ProjectUpdateParams {
    pub path: String,
    pub name: Option<String>,
    pub pinned: Option<bool>,
    pub hidden: Option<bool>,
}

// --- threads -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadsListParams {
    pub project_path: Option<String>,
    pub agent_ids: Option<Vec<String>>,
    pub sources: Option<Vec<ThreadSource>>,
    /// Only the sessions started by this thread.
    pub parent_id: Option<String>,
    /// Include sessions that have a parent in a flat listing. Default false: they are reached through the parent.
    pub include_children: Option<bool>,
    /// Include automated or internal background sessions (`ThreadSummary.internal`). Default false.
    pub include_internal: Option<bool>,
    pub include_archived: Option<bool>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadsListResult {
    /// Newest first.
    pub threads: Vec<ThreadSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadOpenParams {
    pub thread_id: String,
    /// How many of the newest items to return. Default 200.
    pub limit: Option<u32>,
    /// Leave out the bodies of finished tool calls (`ToolContent::Omitted`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
}

/// Opening a thread also subscribes the connection to its `thread.event`s after `seq`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadOpenResult {
    pub thread: ThreadSummary,
    /// Oldest first.
    pub items: Vec<Item>,
    pub has_more: bool,
    #[ts(type = "number")]
    pub seq: u64,
    pub options: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
    pub usage: ThreadUsage,
    #[serde(default)]
    pub queue: Vec<QueuedMessage>,
    #[serde(default)]
    pub steering: Vec<QueuedMessage>,
    /// Oldest first.
    #[serde(default)]
    pub side_answers: Vec<SideAnswer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadIdParams {
    pub thread_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadDetachParams {
    pub thread_id: String,
    /// Detach even when processes started during the latest turn are still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadItemsParams {
    pub thread_id: String,
    /// Return items with an ordinal below this one.
    #[ts(type = "number")]
    pub before: u64,
    /// With this cursor, read forward (exclusive) up to the before boundary.
    #[ts(optional, type = "number")]
    pub after: Option<u64>,
    pub limit: Option<u32>,
    /// Leave out the bodies of finished tool calls (`ToolContent::Omitted`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadItemsResult {
    pub items: Vec<Item>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadItemParams {
    pub thread_id: String,
    pub item_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadItemResult {
    pub item: Item,
}

/// Find within one thread, including history the client has not loaded.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadFindParams {
    pub thread_id: String,
    /// Literal, case-insensitive text. User and agent messages are searched, and of a tool call
    /// its title, command and the files it changed.
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadFindMatch {
    pub item_id: String,
    #[ts(type = "number")]
    pub ordinal: u64,
    /// Non-overlapping occurrences in the message text; a tool call counts once.
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadFindResult {
    /// Oldest first.
    pub matches: Vec<ThreadFindMatch>,
}

/// One user turn of a thread, for navigating long conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadTurn {
    /// The user message that starts the turn.
    pub item_id: String,
    #[ts(type = "number")]
    pub ordinal: u64,
    /// The start of the user's text.
    pub prompt: String,
    /// The start of the turn's last agent message.
    pub reply: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadTurnsResult {
    /// Oldest first, including history the client has not loaded yet.
    pub turns: Vec<ThreadTurn>,
}

/// Create a native session and send the first message. `content` goes to the agent unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadStartParams {
    pub agent_id: String,
    pub cwd: String,
    pub content: Vec<ContentBlock>,
    /// Option id to value, for options the user changed from the agent's defaults.
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recover_only: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadResult {
    pub thread: ThreadSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSendParams {
    pub thread_id: String,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub client_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub recover_only: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadCancelSendParams {
    /// The `clientMessageId` of a `threads.start` or `threads.send` still waiting for its answer.
    pub client_message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadCancelSendResult {
    /// False when the message already went to the agent or no such request is waiting.
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadQueueCancelParams {
    pub thread_id: String,
    pub queue_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadQueueCancelResult {
    pub cancelled: Option<QueuedMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadForkParams {
    pub thread_id: String,
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRollbackParams {
    pub thread_id: String,
    pub before_turn_id: String,
    pub last_seen_user_message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub allow_background_release: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSideQuestionParams {
    pub thread_id: String,
    pub question: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSideQuestionResult {
    pub answer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRewindFilesParams {
    pub thread_id: String,
    pub user_message_id: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RewindFilesResult {
    pub can_rewind: bool,
    pub dry_run: bool,
    pub error: Option<String>,
    pub files_changed: Vec<String>,
    #[ts(type = "number | null")]
    pub insertions: Option<u64>,
    #[ts(type = "number | null")]
    pub deletions: Option<u64>,
    /// How many files the agent left alone because a link made restoring them unsafe.
    /// Only a real rewind reports it; a preview always says 0.
    #[ts(type = "number")]
    pub skipped_links: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSetOptionParams {
    pub thread_id: String,
    pub option_id: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub allow_background_release: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct OptionsResult {
    pub options: Vec<ConfigOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRespondParams {
    pub thread_id: String,
    pub request_id: String,
    pub resolution: RequestResolution,
}

/// Verre-local metadata only; never written into the agent's own store.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadUpdateParams {
    pub thread_id: String,
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub pinned: Option<bool>,
    pub auto_deny: Option<bool>,
    pub auto_allow: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadDeleteParams {
    pub thread_id: String,
    #[serde(default)]
    pub child_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadAcknowledgeFailureParams {
    pub thread_id: String,
    pub failure_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadRawParams {
    pub thread_id: String,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRawResult {
    /// Oldest first. Empty for history that was never attached in Verre.
    pub entries: Vec<RawEntry>,
}

// --- search ------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct SearchParams {
    pub query: String,
    pub limit: Option<u32>,
    /// Also return threads of hidden projects. Default false.
    pub include_hidden: Option<bool>,
    /// Include automated or internal background sessions (`ThreadSummary.internal`). Default false.
    pub include_internal: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SearchHit {
    pub thread: ThreadSummary,
    /// The best-matching message, when the hit is not only the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub item_id: Option<String>,
    /// Matching text with the match wrapped in `<mark>`...`</mark>`; everything else is plain text.
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SearchResult {
    /// Best first. Archived threads are included but rank lower; `thread.archived` marks them.
    pub hits: Vec<SearchHit>,
    /// Matching threads left out because their project is hidden. Zero with `includeHidden`.
    #[serde(default)]
    pub hidden: u32,
}

// --- fs (for the folder picker and @-mentions; read-only) --------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct FsListParams {
    /// Absolute directory. Omitted: the home directory.
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FsListResult {
    pub path: String,
    pub parent: Option<String>,
    /// Directories first, then files, each sorted by name. Drive roots on Windows when `path` is empty.
    pub entries: Vec<FsEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct FsFindParams {
    pub cwd: String,
    /// Fuzzy file-name query. Honors `.gitignore`.
    pub query: String,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FsFindResult {
    /// Paths relative to `cwd`, with forward slashes.
    pub paths: Vec<String>,
}

// --- workspace (read-only Git inspection & desktop external open) ------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorkspacePathParams {
    pub cwd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorkspaceFileParams {
    pub cwd: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_only: Option<bool>,
    /// The line wanted. A text too large to send whole is then read around it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub line: Option<u32>,
    /// The thread whose text names the file. Its agent may have worked in another folder, so a
    /// relative path is looked for among the files it touched as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[ts(export)]
pub enum FilePreviewContent {
    Text {
        text: String,
        language: Option<String>,
        /// Only a part of the file was read.
        truncated: bool,
        /// The number of the first line of `text` when it does not start the file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        first_line: Option<u32>,
        /// What the text was decoded from, when that is not UTF-8.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        encoding: Option<String>,
    },
    Image {
        mime_type: String,
        base64: String,
    },
    /// A valid PDF within the preview size cap; clients fetch the bytes over `/api/workspace/file`.
    Pdf {},
    Unsupported {
        reason: String,
        /// `reason` in a form clients can translate.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        problem: Option<PreviewProblem>,
    },
    /// The path names a folder; clients open it in the file manager instead.
    Directory {},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum PreviewProblem {
    Binary,
    /// Text in an encoding Verre does not recognise.
    Encoding,
    ImageTooLarge,
    PdfTooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorkspaceFileResult {
    pub path: String,
    pub resolved_path: String,
    #[ts(type = "number")]
    pub size_bytes: u64,
    pub content: FilePreviewContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub is_main: bool,
    pub is_current: bool,
    pub detached: bool,
    // False when the folder is gone while Git still has it registered.
    pub exists: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreesResult {
    pub is_repo: bool,
    pub main_root: Option<String>,
    pub worktrees: Vec<WorktreeInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitFileChange {
    /// Path relative to the repository root, using forward slashes. A folder of untracked files
    /// that is listed as one entry ends with a slash.
    pub path: String,
    /// `modified`, `added`, `deleted`, `renamed`, `untracked`, `conflicted`, `submodule`, or
    /// `other`.
    pub status: String,
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
    /// Where a renamed file was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub old_path: Option<String>,
    /// How many files a folder entry stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub files: Option<u32>,
    /// The Git filter, such as `lfs`, that translates this file. Verre does not run filters, so
    /// it cannot tell what changed in it, or whether anything did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitStatusResult {
    pub is_repo: bool,
    pub root: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
    pub files: Vec<GitFileChange>,
    /// How many files changed, when `files` leaves some out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub total: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitDiffParams {
    pub cwd: String,
    /// File path relative to the repository root (or `cwd`).
    pub path: String,
    /// `GitFileChange.oldPath`, to compare a renamed file with what it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub old_path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitDiffResult {
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    /// Unified diff text when available (capped for large files).
    pub diff: Option<String>,
    pub binary: bool,
    pub truncated: bool,
    /// The file mode before and after, such as `100644` and `100755`, when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mode: Option<(String, String)>,
    /// What the text was decoded from, when that is not UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub encoding: Option<String>,
    /// See `GitFileChange.filter`; no text is sent for such a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub filter: Option<String>,
    /// The commits a submodule moved between; one that was added or removed has only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub commits: Option<(Option<String>, Option<String>)>,
    /// What is inside a folder of untracked files, or what changed inside a submodule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub inside: Option<GitInside>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitInside {
    pub files: Vec<GitFileChange>,
    pub total: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum OpenTarget {
    Folder,
    Terminal,
    Editor,
    /// The program the system opens a file of this kind with. Never one that would run the file.
    Default,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct OpenExternalParams {
    pub cwd: String,
    pub target: OpenTarget,
    /// Optional file path, absolute with an empty `cwd` or else inside `cwd`.
    pub path: Option<String>,
    pub line: Option<u32>,
    /// As in `WorkspaceFileParams`.
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct NotifyParams {
    pub title: String,
    pub body: String,
    pub thread_id: Option<String>,
    /// The saved host `thread_id` lives on; missing for a thread of this machine.
    pub host_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum BadgeTone {
    /// Completed or informational attention.
    #[default]
    Attention,
    /// At least one thread is waiting for user approval or answers.
    Input,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct BadgeParams {
    pub count: u32,
    #[serde(default)]
    pub tone: BadgeTone,
}

/// Whether this connection's page is on screen.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PresenceParams {
    pub visible: bool,
}

/// Web Push for the calling device. Available to paired devices on an HTTPS connection; the desktop
/// window uses native notifications instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PushStatus {
    pub available: bool,
    /// The host's application server key (uncompressed P-256 point, base64url) for
    /// `PushManager.subscribe`.
    pub public_key: Option<String>,
    pub subscribed: bool,
}

/// A browser push subscription. Only the push services of major browsers are accepted.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PushSubscribeParams {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub labels: PushLabels,
}

/// Notification text in the device's language; the host has no translations of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct PushLabels {
    pub finished: String,
    pub needs_input: String,
    pub failed: String,
    /// Sent once after subscribing, to confirm delivery.
    pub enabled: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum NotificationMode {
    Off,
    #[default]
    Notifications,
    Sound,
    NotificationsAndSound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum NotificationSound {
    #[default]
    Glass,
    Classic,
    Marimba,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum BadgeScope {
    #[default]
    Attention,
    NeedsInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum BadgeClearMode {
    #[default]
    OnThreadOpen,
    OnWindowFocus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct NotificationSettings {
    pub mode: NotificationMode,
    pub sound: NotificationSound,
    pub on_complete: bool,
    pub on_input: bool,
    pub on_error: bool,
    pub background_only: bool,
    pub badge_enabled: bool,
    pub badge_scope: BadgeScope,
    pub badge_clear: BadgeClearMode,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            mode: NotificationMode::Notifications,
            sound: NotificationSound::Glass,
            on_complete: true,
            on_input: true,
            on_error: true,
            background_only: true,
            badge_enabled: true,
            badge_scope: BadgeScope::Attention,
            badge_clear: BadgeClearMode::OnThreadOpen,
        }
    }
}

// --- settings ----------------------------------------------------------------------------------

/// Per-agent launch settings. Verre passes nothing to an agent beyond what is listed here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct AgentSettings {
    pub enabled: bool,
    /// Use this binary instead of the one found on the machine.
    pub binary_path: Option<String>,
    /// Extra command-line arguments appended as given.
    pub extra_args: Vec<String>,
    /// Extra environment variables for the agent process.
    pub env: BTreeMap<String, String>,
}

/// A user-defined ACP agent: any command that speaks ACP on stdio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CustomAcpAgent {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Voice dictation configuration. No API keys or credentials are ever stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct VoiceSettings {
    pub model_id: Option<String>,
    /// Recognition language (`zh`, `en`, `ja`, `ko`, `yue`). None detects it.
    pub language: Option<String>,
    /// One entry per line: a word the model should favour, or `spoken = written` to replace
    /// `spoken` after recognition.
    pub terms: Vec<String>,
    /// Favour common developer terms when the model supports hotwords.
    pub developer_terms: bool,
    /// Drop standalone hesitation sounds such as "um" and "uh".
    pub remove_fillers: bool,
    /// Optional local OpenAI-compatible `/v1/audio/transcriptions` URL.
    pub endpoint_url: Option<String>,
    /// Optional model name sent to `endpoint_url`.
    pub endpoint_model: Option<String>,
    /// Optional transcript polishing mode (`off`, `clean`, `polish`). None keeps legacy behaviour
    /// (`clean` when `cleanup_url` is set, otherwise `off`).
    pub cleanup_mode: Option<String>,
    /// Transcript polishing backend (`local` built-in GGUF model, or `endpoint`). None defaults to
    /// `endpoint` when `cleanup_url` is set, otherwise `local`.
    pub cleanup_provider: Option<String>,
    /// Optional local OpenAI-compatible `/v1/chat/completions` URL that tidies transcripts.
    pub cleanup_url: Option<String>,
    /// Model name sent to `cleanup_url`.
    pub cleanup_model: Option<String>,
    /// Extra instructions appended to the built-in cleanup instructions.
    pub cleanup_instructions: Option<String>,
    /// Spoken -> written map from older versions, folded into `terms` when loaded.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub replacements: BTreeMap<String, String>,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            model_id: None,
            language: None,
            terms: Vec::new(),
            developer_terms: true,
            remove_fillers: false,
            endpoint_url: None,
            endpoint_model: None,
            cleanup_mode: None,
            cleanup_provider: None,
            cleanup_url: None,
            cleanup_model: None,
            cleanup_instructions: None,
            replacements: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    #[ts(type = "number")]
    pub download_bytes: u64,
    pub installed: bool,
    #[ts(type = "number")]
    pub installed_bytes: u64,
    pub active: bool,
    pub native_punctuation: bool,
    /// Uses native GPU acceleration (CUDA, Metal, or Vulkan) when available.
    pub gpu_accelerated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceStatus {
    pub supported: bool,
    pub installed: bool,
    pub installing: bool,
    pub ready: bool,
    /// `local`, `endpoint`, or `uninstalled`.
    pub mode: String,
    pub model_name: String,
    #[ts(type = "number")]
    pub download_bytes: u64,
    #[ts(type = "number")]
    pub installed_bytes: u64,
    pub error: Option<String>,
    pub active_model_id: String,
    pub models: Vec<VoiceModelInfo>,
    /// The active engine accepts `VoiceSettings.language`; otherwise it always detects the language.
    pub language_hint: bool,
    /// Transcripts go through `voice.cleanup` after dictation completes.
    pub cleanup: bool,
    /// Detected or active hardware accelerator (`cuda`, `metal`, `vulkan`, `cpu`).
    pub accelerator: String,
    /// Human-readable hardware acceleration label (e.g. `NVIDIA CUDA`, `Apple Metal`, `Vulkan`, `CPU`).
    pub accelerator_label: String,
    /// True once a GPU-capable engine has loaded and confirmed its actual runtime backend.
    #[serde(default)]
    pub accelerator_verified: bool,
    /// Present when GPU initialization or VAD failed and fell back.
    pub accelerator_warning: Option<String>,
    /// Whether the active local engine's Silero VAD filter model is installed.
    #[serde(default)]
    pub vad_installed: bool,
    /// Effective transcript polishing mode (`off`, `clean`, `polish`).
    pub cleanup_mode: String,
    /// Effective transcript polishing provider (`local`, `endpoint`).
    pub cleanup_provider: String,
    /// Whether the built-in offline polishing model is supported on this platform.
    pub cleanup_supported: bool,
    /// Whether the built-in offline polishing model and runtime are installed.
    pub cleanup_installed: bool,
    #[ts(type = "number")]
    pub cleanup_download_bytes: u64,
    #[ts(type = "number")]
    pub cleanup_installed_bytes: u64,
    pub cleanup_model_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct VoiceModelParams {
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export, optional_fields)]
pub struct VoiceWarmupParams {
    /// Optional visible context terms matching the subsequent `voice.transcribe` call so cached
    /// hotword-backed models stay warm without reloading.
    pub context_terms: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct VoiceTranscribeParams {
    /// Base64-encoded 16 kHz mono 16-bit PCM WAV audio.
    pub audio_base64: String,
    /// Optional language hint (`auto`, `zh`, `en`, `ja`, `ko`, `yue`).
    pub language: Option<String>,
    /// Optional visible context terms (such as current project and agent name) to bias recognition.
    #[serde(default)]
    pub context_terms: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceTranscribeResult {
    pub text: String,
    #[ts(type = "number")]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct VoiceCleanupParams {
    pub text: String,
    /// Optional visible context terms (such as current project and agent name).
    #[serde(default)]
    pub context_terms: Option<Vec<String>>,
    /// Optional mode override (`clean` or `polish`).
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceCleanupResult {
    pub text: String,
    /// True when polishing produced a safety-verified edit different from the input.
    #[serde(default)]
    pub changed: bool,
    /// Present when safety checks kept the original transcript instead of an unsafe rewrite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub fallback_reason: Option<String>,
}

// --- attachments -------------------------------------------------------------------------------

/// An image kept for a draft of the device that added it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Attachment {
    /// Sent as the `uri` of an image block, `verre-attachment:<id>`.
    pub id: String,
    pub mime_type: String,
    #[ts(type = "number")]
    pub size_bytes: u64,
}

// --- storage -----------------------------------------------------------------------------------

/// A folder Verre writes to on the machine running the core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StorageFolder {
    pub path: String,
    /// Size of the files in it. Links are not followed.
    #[ts(type = "number")]
    pub bytes: u64,
    /// Chosen by the user instead of the default.
    pub custom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StorageStatus {
    /// The data folder, without the quick chat and voice folders listed below.
    pub data: StorageFolder,
    /// Where new quick chats get their folders.
    pub quick_chats: StorageFolder,
    /// Every other folder in `AppInfo.quick_chat_dirs`, newest first: quick chats from before
    /// the location changed keep running there. A folder may since be empty or gone.
    pub earlier_quick_chats: Vec<StorageFolder>,
    pub voice: StorageFolder,
    /// What `data` is made of, largest first.
    pub data_parts: Vec<StoragePart>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum StoragePartKind {
    /// The search index of every agent's sessions. Rebuilt from the agents' own records.
    Index,
    /// Recent wire logs and Verre's own log, kept for a week within a size limit.
    Diagnostics,
    /// Images attached to drafts that have not been sent.
    Attachments,
    /// The desktop window's web storage and cache.
    Browser,
    /// Settings, pairings and the rest.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StoragePart {
    pub kind: StoragePartKind,
    #[ts(type = "number")]
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum StorageKind {
    QuickChats,
    Voice,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct StorageSetParams {
    pub kind: StorageKind,
    /// An absolute path to an empty or missing folder. Omitted returns to the default.
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct Settings {
    /// Keyed by agent id. Missing entries mean defaults (enabled, auto-detected binary).
    pub agents: BTreeMap<String, AgentSettings>,
    pub custom_acp_agents: Vec<CustomAcpAgent>,
    /// Stop an idle agent process after this many minutes; the session is resumed on demand. 0 disables.
    pub idle_release_minutes: u32,
    /// How long a tool approval waits before a thread's `autoDeny` declines it.
    pub auto_deny_seconds: u32,
    /// Keep running in the tray when the window is closed.
    pub close_to_tray: bool,
    /// Fixed port for the local server. 0 picks a free port.
    pub port: u16,
    /// Turn remote access back on at launch when it was on as Verre last quit.
    pub remote_resume: bool,
    /// Preferred external editor: `auto` / None, `cursor`, `code`, `zed`, `system`, or a command
    /// where `{file}` and `{line}` stand for what to open.
    pub external_editor: Option<String>,
    /// Show native desktop notifications when background threads need input or finish.
    pub notifications_enabled: bool,
    pub notifications: NotificationSettings,
    pub voice: VoiceSettings,
    /// When a new session starts with no name, ask agents that can (`SessionManagement.autoTitle`)
    /// for a short title in an isolated side request and save it as the session's own name.
    /// Each title is one extra model request on the user's account, so it is off by default.
    pub auto_title: bool,
    /// Installs new releases of Verre by itself while nobody is using it. Works only where
    /// `AppInfo.selfUpdate` is true.
    pub auto_update: bool,
    /// Include published beta versions when checking for updates on this machine.
    pub beta_updates: bool,
}

#[test]
fn automatic_updates_default_off() {
    assert!(!serde_json::from_str::<Settings>("{}").unwrap().beta_updates);
    let beta = serde_json::from_str::<Settings>(r#"{"betaUpdates":true}"#).unwrap();
    assert!(beta.beta_updates && !beta.auto_update);
    assert!(!serde_json::from_str::<Settings>("{}").unwrap().auto_update);
}

#[test]
fn automatic_titles_default_off_and_respect_an_explicit_opt_in() {
    assert!(!serde_json::from_str::<Settings>("{}").unwrap().auto_title);
    assert!(
        serde_json::from_str::<Settings>(r#"{"autoTitle":true}"#)
            .unwrap()
            .auto_title
    );
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            agents: BTreeMap::new(),
            custom_acp_agents: Vec::new(),
            idle_release_minutes: 60,
            auto_deny_seconds: 120,
            close_to_tray: false,
            port: 0,
            remote_resume: false,
            external_editor: None,
            notifications_enabled: true,
            notifications: NotificationSettings::default(),
            voice: VoiceSettings::default(),
            auto_title: false,
            auto_update: false,
            beta_updates: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SettingsUpdateParams {
    /// JSON merge patch (RFC 7386) applied to [`Settings`].
    pub patch: Value,
    /// Stop conversations that are working with an agent the change restarts, which is otherwise
    /// refused with `background_work`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stop_active: Option<bool>,
}

// --- remote access -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TailscaleStatus {
    pub installed: bool,
    pub running: bool,
    /// This machine's MagicDNS name, e.g. `host.tailnet.ts.net`.
    pub dns_name: Option<String>,
    /// The tailnet has MagicDNS and HTTPS certificates turned on, which Serve needs.
    pub https_ready: bool,
    /// The `https://` address when `tailscale serve` is forwarding to Verre.
    pub serve_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteDevice {
    #[serde(default)]
    pub manage_host: bool,
    pub id: String,
    pub name: String,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number | null")]
    pub last_seen_at: Option<i64>,
    /// The device making this request.
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct LanInterface {
    /// Human-readable interface name (e.g. `Wi-Fi`, `Tailscale`, `ZeroTier`, `en0`).
    pub name: String,
    /// Private or recognized VPN IPv4 address bound on this interface.
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteStatus {
    /// Paired devices may connect. The server listens on loopback, plus a selected
    /// private/VPN IPv4 address while direct HTTP access is on.
    pub enabled: bool,
    /// Remote access is wanted but not up yet; Verre keeps trying until the user stops it.
    #[serde(default)]
    pub restoring: bool,
    pub port: u16,
    pub tailscale: TailscaleStatus,
    #[serde(default)]
    pub external_url: Option<String>,
    /// Plain-HTTP address on the selected private/VPN network while LAN access is on.
    #[serde(default)]
    pub lan_url: Option<String>,
    /// Available private/VPN IPv4 interfaces on this computer (local clients only).
    #[serde(default)]
    pub lan_interfaces: Vec<LanInterface>,
    /// Why the last attempt to bring remote access back failed.
    #[serde(default)]
    pub resume_error: Option<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub pairing_expires_at: Option<i64>,
    pub devices: Vec<RemoteDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteSetParams {
    pub enabled: bool,
    /// Also start or stop `tailscale serve` for Verre's port.
    #[serde(default)]
    pub tailscale_serve: bool,
    #[serde(default)]
    #[ts(optional)]
    pub external_url: Option<String>,
    /// Listen on a private/VPN IPv4 address over plain HTTP.
    #[serde(default)]
    pub lan: bool,
    /// Specific private/VPN IPv4 address to listen on when `lan` is true.
    /// Omitted selects the preferred available interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lan_address: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PairingParams {
    #[serde(default)]
    #[ts(optional)]
    pub manage_host: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Pairing {
    #[serde(default)]
    pub manage_host: bool,
    /// Short one-time code the user types on the new device.
    pub code: String,
    /// Link that opens Verre on the new device with the code filled in, when a remote URL is known.
    pub url: Option<String>,
    #[ts(type = "number")]
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteRevokeParams {
    pub device_id: String,
}

// --- other hosts -------------------------------------------------------------------------------

/// Another machine running Verre that this one is paired with. Local clients reach it through
/// `/api/hosts/{id}/...`; its session never leaves the core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SavedHost {
    pub id: String,
    pub name: String,
    /// HTTPS origin, e.g. `https://host.tailnet.ts.net:8443`.
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HostsResult {
    pub hosts: Vec<SavedHost>,
}

/// Pairs with a host using a code it issued. Pairing again with the address of a saved host
/// replaces its session and keeps its id and name.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HostAddParams {
    pub address: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HostRenameParams {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HostIdParams {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HostRemoveResult {
    /// The host confirmed that this pairing is gone. Otherwise it still lists this machine and
    /// the pairing has to be revoked there.
    pub revoked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum HostState {
    Ready,
    /// The host no longer accepts this pairing.
    Unpaired,
    Offline,
    /// The host runs a Verre version this one cannot control.
    Incompatible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HostCheck {
    pub state: HostState,
    pub version: Option<String>,
    /// Why the host could not be reached.
    pub message: Option<String>,
}
