//! Port of `apps/web/src/state/store.ts` as a state machine without I/O.
//!
//! The host application feeds it connection frames and user actions, and after each batch drains
//! [`Store::take`]: requests to send to a core and effects only it can carry out. Every change is
//! applied before the next frame, which keeps the ordering the protocol relies on.

mod actions;
mod compose;
mod hosts;
mod lists;
mod new_thread;
pub use new_thread::AgentGone;
mod open;
mod panes;
pub use panes::Pane;
#[cfg(test)]
mod tests;
mod updates;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use verre_proto::{
    rpc::{
        AppInfo, ErrorCode, GitStatusResult, NotificationSettings, NotificationSound, RemoteStatus,
        RpcResponse, SavedHost, ServerEvent, Settings, SettingsProblem, StorageStatus, VoiceStatus,
        WorktreesResult,
    },
    AgentInfo, ConfigOption, Item, ItemKind, Project, QueuedMessage, RequestResolution, SideAnswer,
    SlashCommand, ThreadEvent, ThreadSummary, ThreadUsage,
};

pub use actions::SideQuestion;
pub use compose::{
    new_draft_key as compose_key, AttachmentSource, DraftNotice, Outgoing, SendKind, Stage,
    UploadError, Uploaded,
};
pub use lists::{compare_active, is_active_root};
pub use new_thread::NewThread;
pub use open::Paged;
pub use updates::Machine;

use crate::{
    drafts::Draft,
    i18n,
    notify::{self, Badge},
    prefs::{self, Filters, Prefs},
    thread_state::{self, NotificationKind},
    transport::{Conn, Frame, HostKey, RequestError},
    updates::{Progress, Updates},
};

/// Methods the serving core answers even when the window shows another host.
const DEVICE_METHODS: [&str; 6] = [
    "voice.",
    "prefs.",
    "push.",
    "remote.",
    "hosts.",
    "app.notify",
];
const DEVICE_APP_METHODS: [&str; 3] = ["app.setBadge", "app.checkUpdate", "app.installUpdate"];

fn is_device_method(method: &str) -> bool {
    DEVICE_APP_METHODS.contains(&method)
        || DEVICE_METHODS
            .iter()
            .any(|prefix| method.starts_with(prefix))
}

pub type Callback = Box<dyn FnOnce(&mut Store, Result<Value, RequestError>)>;

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub conn: Conn,
    pub id: u64,
    pub method: &'static str,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Chime(NotificationKind, NotificationSound),
    /// Store this as the desktop recovery file.
    WriteRecovery(Value),
    Upload {
        attachment: u64,
        source: AttachmentSource,
    },
    RemoveAttachment(String),
    /// Read a restored image back for its preview.
    ReadAttachment {
        attachment: u64,
        reference: String,
    },
    /// Put text on the clipboard.
    Copy(String),
    /// Put the caret at the end of the composer for this draft.
    FocusComposer(String),
    SwitchHost {
        host: Option<String>,
        thread: Option<String>,
    },
    /// Keep a connection to a saved host the window does not show, as `Conn::Watch`.
    ConnectHost(HostKey),
    DisconnectHost(HostKey),
    /// The badge of this computer changed.
    Badge(Badge),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Connecting,
    Open,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    General,
    Threads,
    Appearance,
    Notifications,
    Keyboard,
    Agents,
    Voice,
    Remote,
    Storage,
    About,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 10] = [
        SettingsSection::General,
        SettingsSection::Threads,
        SettingsSection::Appearance,
        SettingsSection::Notifications,
        SettingsSection::Keyboard,
        SettingsSection::Agents,
        SettingsSection::Voice,
        SettingsSection::Remote,
        SettingsSection::Storage,
        SettingsSection::About,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Threads => "threads",
            Self::Appearance => "appearance",
            Self::Notifications => "notifications",
            Self::Keyboard => "keyboard",
            Self::Agents => "agents",
            Self::Voice => "voice",
            Self::Remote => "remote",
            Self::Storage => "storage",
            Self::About => "about",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Route {
    #[default]
    Empty,
    Thread(String),
    New {
        project: Option<String>,
        agent: Option<String>,
    },
    Settings(SettingsSection),
}

impl Route {
    pub fn thread(&self) -> Option<&str> {
        match self {
            Route::Thread(id) => Some(id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RightDrawer {
    Raw,
    Changes,
    Children {
        parent: String,
    },
    Child {
        thread: String,
        from_parent: Option<String>,
    },
    Preview {
        cwd: String,
        path: String,
        line: Option<u32>,
        /// The thread whose text names the file, for the core to find it by.
        thread: Option<String>,
        /// The document whose link opened this one.
        from: Option<Box<RightDrawer>>,
    },
    Side,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Find {
    pub thread_id: String,
    pub query: String,
    /// Message to land on first, from a search result.
    pub target: Option<String>,
    /// Bumped by each open so an already open bar refocuses and selects its query.
    pub focus: u64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryPage {
    pub items: Vec<Item>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenThread {
    pub summary: ThreadSummary,
    pub items: Vec<Item>,
    pub has_more: bool,
    pub seq: u64,
    pub options: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
    pub usage: ThreadUsage,
    pub queue: Vec<QueuedMessage>,
    /// Taken by the agent into the running turn and not read yet.
    pub steering: Vec<QueuedMessage>,
    pub side_answers: Vec<SideAnswer>,
    pub scroll_signal: u64,
    pub loading_older: bool,
    pub loading_newer: bool,
    /// A window over older history, detached from the live tail.
    pub history: Option<HistoryPage>,
    /// Bumped whenever the items or anything else shown changes.
    pub revision: u64,
    options_revision: u64,
}

impl OpenThread {
    /// What the thread view shows: the history window when there is one, else the live tail.
    pub fn timeline(&self) -> (&[Item], bool) {
        match &self.history {
            Some(history) => (&history.items, history.has_more),
            None => (&self.items, self.has_more),
        }
    }

    /// Whether another older page fits without giving up the latest messages, or they are not
    /// among what is shown.
    pub fn older_keeps_latest(&self) -> bool {
        self.history.is_some() || self.items.len() + open::HISTORY_PAGE as usize <= open::MAX_LOADED
    }

    fn last_user_ordinal(&self) -> Option<u64> {
        self.items
            .iter()
            .rev()
            .find(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
            .map(|item| item.ordinal)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Error,
    Info,
    Success,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub text: String,
    pub undo: Option<Undo>,
}

/// What a toast's button takes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undo {
    /// Unarchives a thread; `unread` brings back the mark archiving cleared.
    Archive { thread_id: String, unread: bool },
    /// Unarchives what a project's archive took.
    Archived(Vec<String>),
    /// Archives again the threads of a project that could not be.
    RetryArchive { path: String, ids: Vec<String> },
    /// Opens a branch that was made while the user was busy elsewhere.
    OpenBranch(String),
    /// Copies text; the message for its button comes with it.
    Copy { text: String, label: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceProgress {
    pub stage: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub done: bool,
    pub error: Option<String>,
}

/// How long after leaving the window a request seen there but not answered is brought up again.
const REMIND_AFTER_MS: i64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Timer {
    Toast(u64),
    Delivered {
        key: String,
        id: String,
    },
    Prefs,
    Recovery,
    Updates(Machine),
    /// A start has taken long enough for its hint.
    SlowStart,
    Stuck(String),
    /// The window has been left for long enough to bring its open request up again.
    Remind,
}

/// What the app knows when it starts.
#[derive(Debug, Clone, Default)]
pub struct Init {
    /// The saved host this window shows; `None` for this computer.
    pub host: Option<String>,
    /// `desktop-recovery.json`, as the core read it.
    pub recovery: Option<Value>,
    pub visible: bool,
    /// This computer's preferences as the window last had them, shown until the core's arrive.
    pub prefs: Prefs,
    /// The system's UI languages, most preferred first.
    pub system_locales: Vec<String>,
    pub now: i64,
}

/// What an option change does once the core has answered.
pub(crate) type OptionThen = Box<dyn FnOnce(&mut Store, bool)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Asked,
    /// The agent takes long to answer; stopping again offers to end its process.
    Stuck,
}

/// How long an agent may take to stop before the user is offered to end its process.
const STOP_PATIENCE: i64 = 8_000;

/// Something that ends an agent's work, and so asks first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachPrompt {
    pub thread_id: String,
    pub reason: DetachReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetachReason {
    /// Background processes made the core refuse; it says how many.
    Background(String),
    /// The agent cannot resume the conversation, so it ends.
    Final,
    /// The agent did not answer when asked to stop.
    Stuck,
    /// An option and value wait to be applied by reloading the session.
    Reload(String, String),
    /// A settings change stops conversations; the message says how many.
    Settings { patch: Value, message: String },
}

#[derive(Default)]
pub struct Store {
    pub host: Option<String>,
    pub connection: Status,
    device_status: Status,
    host_status: Status,
    opened_before: bool,
    /// The host this window shows.
    pub app: Option<AppInfo>,
    /// The core of this computer: `app`, unless the window shows another host.
    pub device: Option<AppInfo>,
    pub agents: Vec<AgentInfo>,
    pub agents_loading: bool,
    /// Bumped when the core finds an agent now offers other options than it returned from cache.
    pub options_revision: HashMap<String, u64>,
    pub projects: Vec<Project>,
    pub settings: Option<Settings>,
    /// Settings of this computer, for what it does whichever host is shown.
    pub device_settings: Option<Settings>,
    pub threads: HashMap<String, ThreadSummary>,
    pub threads_loaded: bool,
    pub attaching: HashSet<String>,
    pub open: HashMap<String, OpenThread>,
    pub remote: Option<RemoteStatus>,
    pub storage: Option<StorageStatus>,
    /// Why the latest storage read failed; storage keeps the one before it.
    pub storage_error: Option<String>,
    pub updates: Updates,
    /// The updates of the host the window shows.
    pub host_updates: Updates,
    pub hosts: Vec<SavedHost>,
    hosting: hosts::Hosting,
    pub route: Route,
    panes: panes::Panes,
    history: Vec<Route>,
    history_index: usize,
    pub right_drawer: Option<RightDrawer>,
    /// Goes up whenever a file is asked to be previewed, also the one already shown.
    pub preview_asks: u64,
    pub find: Option<Find>,
    pub drafts: HashMap<String, Draft>,
    pub outgoing: HashMap<String, Outgoing>,
    /// Answers on their way to the agent, by request.
    pub answering: HashMap<String, RequestResolution>,
    /// Threads whose stop is on its way.
    /// Threads being branched, by the turn the branch starts after or `None` for all of it.
    pub forking: HashMap<String, Option<String>>,
    /// Threads asked to stop, until they do.
    pub stopping: HashMap<String, Stop>,
    host_clock: i64,
    pub unconfirmed_drafts: HashSet<String>,
    pub draft_notices: HashMap<String, DraftNotice>,
    /// Why the drafts are not on disk, while they are not.
    pub drafts_unsaved: Option<String>,
    /// Threads whose last send asked for a sign-in.
    pub sign_in_required: HashSet<String>,
    /// Why the latest open of each thread failed, until it is opened again.
    pub open_errors: HashMap<String, RequestError>,
    pub side_questions: HashMap<String, Vec<SideQuestion>>,
    /// Unsent text in each thread's side question box.
    pub side_drafts: HashMap<String, String>,
    pub threads_cursor: Option<String>,
    /// Per project: absent = not paged yet, `None` = all of it loaded.
    pub project_cursors: HashMap<String, Option<String>>,
    pub loading_more: bool,
    /// Threads that finished while the user was looking elsewhere.
    pub unread: BTreeMap<String, bool>,
    pub git_status: HashMap<String, GitStatusResult>,
    /// Why the latest read of a folder's Git status failed; `git_status` keeps the one before it.
    pub git_status_errors: HashMap<String, String>,
    /// Goes up with every read of a Git status, so diffs read before it count as old.
    pub git_reads: u64,
    pub worktrees: HashMap<String, WorktreesResult>,
    pub voice: Option<VoiceStatus>,
    pub voice_progress: Option<VoiceProgress>,
    pub detach_prompt: Option<DetachPrompt>,
    detach_then: Option<OptionThen>,
    pub toasts: Vec<Toast>,
    pub prefs: Prefs,
    pub ui: prefs::Ui,
    pub filters: Filters,
    pub visible: bool,
    /// The window has the keyboard. One behind another window, or beside the one being worked in,
    /// is not being looked at: its agent would wait there unnoticed.
    focused: bool,
    /// Threads whose request made no alert because the user was looking at it.
    pub(crate) quiet_requests: HashSet<String>,
    /// The desktop badge, as last computed.
    pub badge: Badge,
    /// Bumped on every change the UI might show.
    pub revision: u64,
    /// Bumped when lists, projects, settings, preferences or the route change, but not for a
    /// streaming answer.
    pub lists_revision: u64,

    system_locales: Vec<String>,
    now: i64,
    next_request: u64,
    callbacks: HashMap<(Conn, u64), Callback>,
    outbox: Vec<Request>,
    effects: Vec<Effect>,
    timers: Vec<(i64, Timer)>,
    lists: lists::Lists,
    opening: open::Opening,
    compose: compose::Compose,
    actions: actions::Inflight,
    pub new_thread: new_thread::NewThread,
}

impl Default for Badge {
    fn default() -> Self {
        Badge::NONE
    }
}

impl Default for prefs::Ui {
    fn default() -> Self {
        prefs::Ui::parse(&Prefs::new())
    }
}

impl Store {
    pub fn new(init: Init) -> Self {
        let mut store = Store {
            hosting: hosts::Hosting::showing(init.host.as_deref()),
            host: init.host,
            agents_loading: true,
            visible: init.visible,
            focused: init.visible,
            quiet_requests: HashSet::new(),
            system_locales: init.system_locales,
            now: init.now,
            ..Store::default()
        };
        store.ui = prefs::Ui::parse(&init.prefs);
        store.prefs = init.prefs;
        store.restore_recovery(init.recovery);
        store.history = vec![store.route.clone()];
        store
    }

    /// Whether the window itself is a paired device. A shown host reports this computer as one
    /// too, which says nothing about what this computer may set.
    pub fn remote_device(&self) -> bool {
        self.device.as_ref().is_some_and(|app| app.remote_client)
    }

    pub fn now(&self) -> i64 {
        self.now
    }

    pub fn language(&self) -> &'static str {
        prefs::resolved_language(&self.ui.language, &self.system_locales)
    }

    pub fn tr(&self, key: &str) -> &'static str {
        i18n::lookup(self.language(), key)
    }

    pub fn trv(&self, key: &str, vars: &[(&str, &str)]) -> String {
        i18n::translate(self.language(), key, vars)
    }

    /// Requests to send and effects to carry out since the last call.
    pub fn take(&mut self) -> (Vec<Request>, Vec<Effect>) {
        self.settle();
        (
            std::mem::take(&mut self.outbox),
            std::mem::take(&mut self.effects),
        )
    }

    /// Work that follows from whatever the last actions changed.
    fn settle(&mut self) {
        self.close_released();
        self.release_attachments();
        self.sync_badge();
    }

    pub(crate) fn touch(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn touch_lists(&mut self) {
        self.lists_revision += 1;
        self.touch();
    }

    // --- requests -------------------------------------------------------------------------------

    fn conn_for(&self, method: &str) -> Conn {
        if self.host.is_none() || is_device_method(method) {
            Conn::Device
        } else {
            Conn::Host
        }
    }

    /// On this computer the shown core is the device's own.
    fn shown(&self, conn: Conn) -> Conn {
        match conn {
            Conn::Host if self.host.is_none() => Conn::Device,
            conn => conn,
        }
    }

    pub(crate) fn request_on(
        &mut self,
        conn: Conn,
        method: &'static str,
        params: impl Serialize,
        then: Callback,
    ) {
        self.next_request += 1;
        let id = self.next_request;
        let conn = self.shown(conn);
        self.callbacks.insert((conn, id), then);
        self.outbox.push(Request {
            conn,
            id,
            method,
            params: serde_json::to_value(params).unwrap_or_default(),
        });
    }

    pub(crate) fn call_on<T: DeserializeOwned + 'static>(
        &mut self,
        conn: Conn,
        method: &'static str,
        params: impl Serialize,
        then: impl FnOnce(&mut Store, Result<T, RequestError>) + 'static,
    ) {
        self.request_on(
            conn,
            method,
            params,
            Box::new(move |store, result| {
                let result = result.map_err(|error| store.worded(error));
                let result = result.and_then(|value| {
                    serde_json::from_value(value).map_err(|error| {
                        RequestError::new(
                            ErrorCode::Internal,
                            format!("Unexpected answer to {method}: {error}"),
                        )
                    })
                });
                then(store, result);
                store.touch();
            }),
        );
    }

    /// A failure in the words shown, as the web words it: the core counts background processes
    /// and the client names them, and the protocol's framing around an agent's message goes.
    fn worded(&self, mut error: RequestError) -> RequestError {
        let named = match error.code {
            Some(ErrorCode::PermissionsWidened) => Some("error.permissionsWidened"),
            Some(ErrorCode::FolderMissing) => Some("error.folderMissing"),
            Some(ErrorCode::NotAFolder) => Some("error.notAFolder"),
            Some(ErrorCode::FileMissing) => Some("error.fileMissing"),
            Some(ErrorCode::AccessDenied) => Some("error.accessDenied"),
            Some(ErrorCode::SaveFailed) => Some("error.saveFailed"),
            Some(ErrorCode::DiskFull) => Some("error.diskFull"),
            Some(ErrorCode::NoOpener) => Some("error.noOpener"),
            Some(ErrorCode::NoEditor) => Some("error.noEditor"),
            Some(ErrorCode::NoTerminal) => Some("error.noTerminal"),
            _ => None,
        };
        error.message = if let Some(key) = named {
            self.tr(key).to_owned()
        } else if error.is(ErrorCode::BackgroundWork) {
            let count = error
                .message
                .split_once(" background process")
                .map(|(count, _)| count)
                .filter(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()));
            match count {
                Some(count) => self.trv("error.backgroundWork", &[("count", count)]),
                None => match error.message.split_once(" active conversation") {
                    Some((count, _)) => self.trv("error.activeConversations", &[("count", count)]),
                    None => self.tr("error.backgroundRestart").to_owned(),
                },
            }
        } else if error.is(ErrorCode::Busy) && error.message == "Thread input queue is full" {
            self.tr("error.queueFull").to_owned()
        } else if error.is(ErrorCode::AuthRequired) && !error.message.starts_with("JSON-RPC") {
            // What an agent says about signing in is its own; without that, the card says more.
            self.tr("composer.needsSignIn").to_owned()
        } else {
            unframed(&error.message)
        };
        error
    }

    /// A notice Verre wrote itself is worded in the user's language; an agent's stays as it is.
    pub fn notice_text(&self, text: &str, detail: Option<&Value>) -> String {
        let key = detail
            .and_then(|detail| detail["verreNotice"].as_str())
            .map(|code| format!("notice.{code}"))
            .filter(|key| i18n::known(key));
        let Some((key, detail)) = key.zip(detail) else {
            return text.to_owned();
        };
        let params = detail["params"].as_object();
        let vars: Vec<(&str, &str)> = params
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
            .collect();
        self.trv(&key, &vars)
    }

    /// The shown host's clock, which its deadlines are set by.
    pub fn host_now(&self, now: i64) -> i64 {
        now + self.host_clock
    }

    pub fn call<T: DeserializeOwned + 'static>(
        &mut self,
        method: &'static str,
        params: impl Serialize,
        then: impl FnOnce(&mut Store, Result<T, RequestError>) + 'static,
    ) {
        let conn = self.conn_for(method);
        self.call_on(conn, method, params, then);
    }

    /// A request whose answer changes nothing.
    pub(crate) fn send_quietly(&mut self, method: &'static str, params: impl Serialize) {
        self.call::<Value>(method, params, |_, _| {});
    }

    // --- frames ---------------------------------------------------------------------------------

    pub fn set_now(&mut self, now: i64) {
        self.now = self.now.max(now);
        loop {
            let due = self
                .timers
                .iter()
                .position(|(deadline, _)| *deadline <= self.now);
            let Some(at) = due else { break };
            let (_, timer) = self.timers.remove(at);
            self.fire(timer);
            self.touch();
        }
    }

    pub fn next_deadline(&self) -> Option<i64> {
        self.timers.iter().map(|(deadline, _)| *deadline).min()
    }

    fn schedule(&mut self, delay: i64, timer: Timer) {
        if matches!(
            timer,
            Timer::Prefs | Timer::Recovery | Timer::Updates(_) | Timer::Remind
        ) {
            self.timers.retain(|(_, existing)| *existing != timer);
        }
        self.timers.push((self.now + delay, timer));
    }

    fn fire(&mut self, timer: Timer) {
        match timer {
            Timer::Toast(id) => self.dismiss_toast(id),
            Timer::Delivered { key, id } => self.drop_outgoing(&key, &id),
            Timer::Prefs => self.flush_prefs(),
            Timer::Recovery => self.write_recovery_now(),
            Timer::Updates(machine) => self.scheduled_update_check(machine),
            Timer::SlowStart => self.touch(),
            Timer::Stuck(thread_id) => self.stop_ignored(&thread_id),
            Timer::Remind => self.remind_of_requests(),
        }
    }

    pub fn handle(&mut self, conn: Conn, frame: Frame) {
        let conn = self.shown(conn);
        // With another host shown, this computer is watched over its own connection.
        match frame {
            Frame::Response(response) => self.respond_to(conn, response),
            Frame::Event(event) => match conn {
                Conn::Watch(key) => self.watch_event(key.as_str(), &event),
                conn => {
                    if conn == Conn::Device {
                        self.watch_event(hosts::THIS_COMPUTER, &event);
                    }
                    self.event(conn, &event);
                }
            },
            Frame::Open { info, reconnected } => match conn {
                Conn::Watch(key) => self.watch_opened(key.as_str()),
                conn => {
                    self.opened(conn, info.map(|i| *i), reconnected);
                    if conn == Conn::Device {
                        self.watch_opened(hosts::THIS_COMPUTER);
                    }
                }
            },
            Frame::Closed { lost } => {
                match conn {
                    Conn::Watch(key) => self.watch_closed(key.as_str()),
                    conn => {
                        if conn == Conn::Device {
                            self.watch_closed(hosts::THIS_COMPUTER);
                        }
                        self.closed(conn);
                    }
                }
                for id in lost {
                    if let Some(then) = self.callbacks.remove(&(conn, id)) {
                        then(self, Err(RequestError::disconnected()));
                    }
                }
            }
        }
        self.touch();
    }

    fn respond_to(&mut self, conn: Conn, response: RpcResponse) {
        let Some(then) = self.callbacks.remove(&(conn, response.id)) else {
            return;
        };
        let result = match response.error {
            Some(error) => Err(RequestError::new(error.code, error.message)),
            None => Ok(response.result.unwrap_or_else(|| json!({}))),
        };
        then(self, result);
    }

    fn composite_status(&self) -> Status {
        if self.host.is_none() {
            return self.device_status;
        }
        match (self.device_status, self.host_status) {
            (Status::Open, Status::Open) => Status::Open,
            (Status::Closed, _) | (_, Status::Closed) => Status::Closed,
            _ => Status::Connecting,
        }
    }

    fn opened(&mut self, conn: Conn, info: Option<AppInfo>, reconnected: bool) {
        match conn {
            Conn::Device => {
                self.device_status = Status::Open;
                if let Some(info) = info.clone() {
                    self.device_ready(info);
                }
            }
            Conn::Host => {
                self.host_status = Status::Open;
                if let Some(info) = &info {
                    self.machine_ready(Machine::Host, info.clone());
                }
            }
            Conn::Watch(_) => return,
        }
        let shown = self.host.is_none() || conn == Conn::Host;
        self.touch_lists();
        let status = self.composite_status();
        // A device resync is swallowed when another host is shown.
        if !shown && self.connection == Status::Open {
            return;
        }
        let info = info.filter(|_| shown);
        if let Some(info) = info.clone() {
            let first = self.app.is_none();
            self.host_clock = match info.host_time {
                0 => 0,
                time => time - self.now,
            };
            self.app = Some(info);
            if first {
                self.restore_drafts();
            }
        }
        self.connection = status;
        if status != Status::Open {
            return;
        }
        self.shown_host_answers();
        let reconnected = reconnected || self.opened_before;
        self.opened_before = true;
        self.report_presence();
        self.load_lists();
        if self.lists.prefs_loaded {
            self.startup_problems();
        }
        if !reconnected {
            return;
        }
        self.refresh_storage();
        let open: Vec<String> = self.open.keys().cloned().collect();
        for id in open {
            self.open_thread(&id, true);
        }
    }

    /// Says once what the core could not read at its start, when the language to say it in is known.
    fn startup_problems(&mut self) {
        let Some(app) = &self.app else { return };
        let (index_failed, problem) = (app.index_error.is_some(), app.settings_problem.clone());
        if index_failed && !std::mem::replace(&mut self.lists.index_error_shown, true) {
            self.toast_error(self.tr("storage.indexUnavailable").to_owned());
        }
        let Some(problem) = problem else { return };
        if std::mem::replace(&mut self.lists.settings_problem_shown, true) {
            return;
        }
        let (text, label) = (self.settings_problem_text(&problem), "common.copy");
        match problem.backup {
            Some(file) => {
                let copy = Undo::Copy { text: file, label };
                self.toast_action(ToastKind::Error, text, copy);
            }
            None => self.toast_error(text),
        }
    }

    pub fn settings_problem_text(&self, problem: &SettingsProblem) -> String {
        let file = problem.backup.as_deref().unwrap_or("config.json");
        let fields = problem.fields.join(", ");
        if fields.is_empty() {
            self.trv("settings.problemAll", &[("file", file)])
        } else {
            self.trv(
                "settings.problemSome",
                &[("fields", &fields), ("file", file)],
            )
        }
    }

    fn closed(&mut self, conn: Conn) {
        match conn {
            Conn::Device => self.device_status = Status::Closed,
            Conn::Host => self.host_status = Status::Closed,
            Conn::Watch(_) => return,
        }
        self.connection = self.composite_status();
        self.check_shown_host();
    }

    fn device_ready(&mut self, info: AppInfo) {
        self.device = Some(info.clone());
        self.call::<verre_proto::rpc::HostsResult>("hosts.list", json!({}), |store, result| {
            if let Ok(result) = result {
                store.apply_hosts(result.hosts);
            }
        });
        if self.host.is_some() {
            self.call_on::<Settings>(Conn::Device, "settings.get", json!({}), |store, result| {
                if let Ok(settings) = result {
                    store.device_settings = Some(settings);
                }
            });
        }
        self.badge = Badge::NONE;
        self.machine_ready(Machine::Device, info);
    }

    pub fn apply_hosts(&mut self, hosts: Vec<SavedHost>) {
        self.hosts = hosts;
        self.prune_recovery_hosts();
        self.sync_watches();
        if let Some(host) = &self.host {
            if !self.hosts.iter().any(|saved| saved.id == *host) {
                self.switch_host(None, None);
            }
        }
    }

    pub fn switch_host(&mut self, host: Option<String>, thread: Option<String>) {
        if host == self.host && thread.is_none() {
            return;
        }
        self.load_host(host, thread);
    }

    /// Starts the window over on the shown host, as after pairing with it again.
    pub fn reload_host(&mut self) {
        self.load_host(self.host.clone(), None);
    }

    fn load_host(&mut self, host: Option<String>, thread: Option<String>) {
        self.flush_prefs();
        self.write_recovery_now();
        self.effects.push(Effect::SwitchHost { host, thread });
    }

    // --- events ---------------------------------------------------------------------------------

    fn event(&mut self, conn: Conn, event: &ServerEvent) {
        if self.host.is_some() {
            // The shown host's update reports on its connection, unlike this computer's.
            if conn == Conn::Host {
                if let ServerEvent::UpdateProgress { .. } = event {
                    return self.update_event(Machine::Host, event);
                }
            }
            let device_event = matches!(
                event,
                ServerEvent::VoiceProgress { .. }
                    | ServerEvent::UpdateProgress { .. }
                    | ServerEvent::RemoteUpdated { .. }
                    | ServerEvent::HostsUpdated { .. }
                    | ServerEvent::AppNavigate { .. }
            );
            if device_event != (conn == Conn::Device) {
                return;
            }
        }
        match event {
            ServerEvent::Thread {
                thread_id,
                seq,
                event,
            } => self.thread_event(thread_id, *seq, event),
            ServerEvent::ThreadsUpserted { threads } => self.merge_summaries(threads.clone()),
            ServerEvent::ThreadCompleted { thread } => self.notice_completion(thread),
            ServerEvent::ThreadsRemoved { thread_ids } => self.remove_threads(thread_ids),
            ServerEvent::AgentsUpdated { agents } => {
                self.agents = agents.clone();
                self.agents_loading = false;
                self.touch_lists();
            }
            ServerEvent::AgentOptionsChanged { agent_id } => {
                *self.options_revision.entry(agent_id.clone()).or_default() += 1;
            }
            ServerEvent::AgentChanged { agent } => {
                match self.agents.iter_mut().find(|known| known.id == agent.id) {
                    Some(known) => *known = agent.clone(),
                    None => self.agents.push(agent.clone()),
                }
            }
            ServerEvent::SettingsChanged {} => self.fetch_settings(),
            ServerEvent::ProjectsUpdated { projects } => {
                self.projects = projects.clone();
                self.touch_lists();
            }
            ServerEvent::RemoteUpdated { status } => self.remote = Some(status.clone()),
            ServerEvent::StorageUpdated { status } => self.set_storage(status.clone()),
            ServerEvent::AppNavigate { thread_id, host_id } => {
                if *host_id != self.host {
                    self.switch_host(host_id.clone(), Some(thread_id.clone()));
                } else {
                    self.navigate(Route::Thread(thread_id.clone()), false);
                }
            }
            ServerEvent::HostsUpdated { hosts } => self.apply_hosts(hosts.clone()),
            ServerEvent::VoiceProgress {
                stage,
                downloaded_bytes,
                total_bytes,
                done,
                error,
            } => {
                self.voice_progress = Some(VoiceProgress {
                    stage: stage.clone(),
                    downloaded_bytes: *downloaded_bytes,
                    total_bytes: *total_bytes,
                    done: *done,
                    error: error.clone(),
                });
                if *done {
                    self.refresh_voice();
                }
            }
            ServerEvent::UpdateProgress { .. } => self.update_event(Machine::Device, event),
            ServerEvent::IndexProgress { .. } => {}
            ServerEvent::AppResync {} => {
                // A reload of lists and open threads, as after a reconnection.
                self.load_lists();
                self.refresh_storage();
                self.report_presence();
                let open: Vec<String> = self.open.keys().cloned().collect();
                for id in open {
                    self.open_thread(&id, true);
                }
            }
        }
    }

    fn update_event(&mut self, machine: Machine, event: &ServerEvent) {
        let ServerEvent::UpdateProgress {
            stage,
            downloaded_bytes,
            total_bytes,
            done,
            error,
        } = event
        else {
            return;
        };
        let progress = Progress {
            stage: stage.clone(),
            downloaded_bytes: *downloaded_bytes,
            total_bytes: *total_bytes,
            error: error.clone(),
        };
        self.update_progressed(machine, progress, *done);
    }

    fn thread_event(&mut self, thread_id: &str, seq: u64, event: &ThreadEvent) {
        let Some(thread) = self.open.get_mut(thread_id) else {
            return;
        };
        if seq <= thread.seq {
            return;
        }
        if seq != thread.seq + 1 {
            // The core replays what followed its snapshot, so an open under way already covers
            // this event. Another one would discard that answer, again for every later event.
            if !self.opening.is_opening(thread_id) {
                self.open_thread(thread_id, true);
            }
            return;
        }
        thread.seq = seq;
        thread.revision += 1;
        match event {
            ThreadEvent::ItemAdded { item } | ThreadEvent::ItemUpdated { item } => {
                let arrived = self.arrived(thread_id, item);
                if let Some(thread) = self.open.get_mut(thread_id) {
                    upsert(&mut thread.items, arrived);
                }
                match &item.kind {
                    ItemKind::Request(request) if request.resolution.is_some() => {
                        let request = request.request_id.clone();
                        self.forget_question_progress(thread_id, &request);
                    }
                    ItemKind::ToolCall(call) if !call.child_thread_ids.is_empty() => {
                        let items = [item.clone()];
                        self.sync_missing_children(thread_id, &items, None, None);
                    }
                    _ => {}
                }
            }
            ThreadEvent::TextDelta { item_id, delta } => {
                if let Some(item) = thread
                    .items
                    .iter_mut()
                    .rev()
                    .find(|item| item.id == *item_id)
                {
                    if let ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } =
                        &mut item.kind
                    {
                        text.push_str(delta);
                    }
                }
            }
            ThreadEvent::Summary { thread: summary } => {
                let previous = thread.summary.child_count;
                let grown = summary.child_count > previous;
                let count = summary.child_count;
                self.merge_summaries(vec![summary.clone()]);
                if grown {
                    self.sync_missing_children(thread_id, &[], Some(count), Some(previous));
                }
            }
            ThreadEvent::Options { options } => {
                thread.options = options.clone();
                thread.options_revision += 1;
            }
            ThreadEvent::Commands { commands } => thread.commands = commands.clone(),
            ThreadEvent::Usage { usage } => thread.usage = usage.clone(),
            ThreadEvent::Queue { messages, steering } => {
                thread.queue = messages.clone();
                thread.steering = steering.clone();
            }
            ThreadEvent::SideAnswers { answers } => thread.side_answers = answers.clone(),
        }
    }

    fn remove_threads(&mut self, ids: &[String]) {
        let version = self.lists.next_version();
        let mut unread_changed = false;
        for id in ids {
            self.threads.remove(id);
            self.side_drafts.remove(id);
            self.side_questions.remove(id);
            self.open.remove(id);
            self.drafts.remove(id);
            self.outgoing.remove(id);
            self.draft_notices.remove(id);
            self.unconfirmed_drafts.remove(id);
            self.sign_in_required.remove(id);
            self.open_errors.remove(id);
            self.compose.forget_attempt(id);
            self.lists.removed(id, version);
            unread_changed |= self.unread.remove(id).is_some();
        }
        if let Some(first) = ids.first() {
            self.persist_removed(first, ids);
        }
        for id in ids {
            self.forget_beside(id);
        }
        if self
            .route
            .thread()
            .is_some_and(|current| ids.iter().any(|id| id == current))
        {
            self.navigate(Route::Empty, true);
        }
        if unread_changed {
            self.save_unread();
        }
        self.touch_lists();
    }

    // --- alerts ---------------------------------------------------------------------------------

    pub(crate) fn thread_visible(&self, thread_id: &str) -> bool {
        self.visible && self.focused && self.on_screen(thread_id)
    }

    pub fn notification_settings(&self) -> NotificationSettings {
        notify::settings(self.device_settings.as_ref())
    }

    /// `host` names another host the thread lives on; `None` is the shown one.
    pub fn alert(
        &mut self,
        thread: &ThreadSummary,
        kind: NotificationKind,
        host: Option<&str>,
        visible: bool,
    ) {
        let settings = self.notification_settings();
        let (key, wanted) = match kind {
            NotificationKind::Complete => ("notify.finished", settings.on_complete),
            NotificationKind::Input => ("notify.needsInput", settings.on_input),
            NotificationKind::Error => ("notify.failed", settings.on_error),
        };
        if !wanted || (settings.background_only && visible) {
            return;
        }
        if notify::has_sound(settings.mode) {
            self.effects.push(Effect::Chime(kind, settings.sound));
        }
        let local = self
            .device
            .as_ref()
            .is_some_and(|device| !device.remote_client);
        if !local || !notify::has_popup(settings.mode) {
            return;
        }
        let text = self.tr(key);
        let host_name = host.map(|id| {
            self.hosts
                .iter()
                .find(|saved| saved.id == id)
                .map_or_else(|| id.to_owned(), |saved| saved.name.clone())
        });
        let body = match &host_name {
            Some(name) => format!("{text} · {name}"),
            None => text.to_owned(),
        };
        let mut params = json!({"title": thread.label(), "body": body, "threadId": thread.id});
        if let Some(host) = host {
            params["hostId"] = host.into();
        }
        self.send_quietly("app.notify", params);
    }

    fn notice_completion(&mut self, thread: &ThreadSummary) {
        if !self.threads_loaded || !thread_state::completion_counts(thread) {
            return;
        }
        let archived = self
            .threads
            .get(&thread.id)
            .or_else(|| self.open.get(&thread.id).map(|open| &open.summary))
            .is_some_and(|current| current.archived);
        if archived {
            return;
        }
        let visible = self.thread_visible(&thread.id);
        if !visible && !self.unread.contains_key(&thread.id) {
            self.set_unread(&thread.id);
        }
        let host = self.host.clone();
        self.alert(thread, NotificationKind::Complete, host.as_deref(), visible);
    }

    // --- window ---------------------------------------------------------------------------------

    /// Whether the window is on screen (not hidden in the tray or minimised).
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.report_presence();
        if visible {
            self.seen();
            self.resume_deferred();
        }
        self.touch();
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.timers.retain(|(_, timer)| *timer != Timer::Remind);
        if focused {
            self.seen();
        } else if !self.quiet_requests.is_empty() {
            self.schedule(REMIND_AFTER_MS, Timer::Remind);
        }
    }

    /// A request that arrived on screen made no alert; leaving without answering it makes one.
    fn remind_of_requests(&mut self) {
        let host = self.host.clone();
        for id in std::mem::take(&mut self.quiet_requests) {
            let thread = self
                .threads
                .get(&id)
                .or_else(|| self.open.get(&id).map(|open| &open.summary))
                .filter(|thread| thread.status == verre_proto::ThreadStatus::AwaitingInput)
                .cloned();
            if let Some(thread) = thread {
                self.alert(&thread, NotificationKind::Input, host.as_deref(), false);
            }
        }
    }

    /// The window was focused or came back: the open thread has been read.
    pub fn seen(&mut self) {
        if !self.visible {
            return;
        }
        if notify::clears_on_focus(&self.notification_settings()) {
            self.lists.badge_cleared_on_focus = true;
        }
        self.read_on_screen();
        self.touch();
    }

    /// What is on screen has been read, but for the thread marked unread there.
    fn read_on_screen(&mut self) {
        for id in self.threads_on_screen() {
            if self.lists.kept_unread.as_deref() != Some(id.as_str()) {
                self.clear_unread(&id);
            }
        }
    }

    fn report_presence(&mut self) {
        if self.connection != Status::Open {
            return;
        }
        let visible = self.visible;
        self.send_quietly("app.presence", json!({ "visible": visible }));
    }

    // --- toasts ---------------------------------------------------------------------------------

    fn push_toast(&mut self, kind: ToastKind, text: String) {
        if kind == ToastKind::Error
            && self
                .toasts
                .iter()
                .any(|toast| toast.kind == kind && toast.text == text)
        {
            return;
        }
        self.next_request += 1;
        let id = self.next_request;
        if self.toasts.len() >= 4 {
            self.toasts.remove(0);
        }
        let undo = None;
        self.toasts.push(Toast {
            id,
            kind,
            text,
            undo,
        });
        let delay = if kind == ToastKind::Error { 6000 } else { 3000 };
        self.schedule(delay, Timer::Toast(id));
        self.touch();
    }

    pub fn toast_error(&mut self, text: impl Into<String>) {
        self.push_toast(ToastKind::Error, text.into());
    }

    pub fn toast_info(&mut self, text: impl Into<String>) {
        self.push_toast(ToastKind::Info, text.into());
    }

    pub fn toast_success(&mut self, text: impl Into<String>) {
        self.push_toast(ToastKind::Success, text.into());
    }

    /// A success message offering to unarchive the thread.
    pub fn toast_undo(&mut self, text: impl Into<String>, thread_id: String, unread: bool) {
        let undo = Undo::Archive { thread_id, unread };
        self.toast_action(ToastKind::Success, text.into(), undo);
    }

    /// A message with a button.
    pub fn toast_action(&mut self, kind: ToastKind, text: String, undo: Undo) {
        self.next_request += 1;
        let id = self.next_request;
        if self.toasts.len() >= 4 {
            self.toasts.remove(0);
        }
        self.toasts.push(Toast {
            id,
            kind,
            text,
            undo: Some(undo),
        });
        self.schedule(5500, Timer::Toast(id));
        self.touch();
    }

    pub fn undo(&mut self, toast: u64) {
        let Some(undo) = self
            .toasts
            .iter()
            .find(|t| t.id == toast)
            .and_then(|t| t.undo.clone())
        else {
            return;
        };
        self.dismiss_toast(toast);
        match undo {
            Undo::Archive { thread_id, unread } => {
                let id = thread_id.clone();
                self.update_thread(
                    &thread_id,
                    json!({ "archived": false }),
                    move |store, ok| {
                        if ok && unread {
                            store.restore_unread(&id);
                        }
                    },
                );
            }
            Undo::Archived(ids) => self.set_threads_archived(ids, false, |store, failed, error| {
                if let Some(error) = error.filter(|_| !failed.is_empty()) {
                    store.toast_error(error);
                }
            }),
            Undo::RetryArchive { path, ids } => self.archive_project(&path, Some(ids)),
            Undo::OpenBranch(id) => self.navigate(Route::Thread(id), false),
            Undo::Copy { text, .. } => self.effects.push(Effect::Copy(text)),
        }
    }

    pub fn dismiss_toast(&mut self, id: u64) {
        self.toasts.retain(|toast| toast.id != id);
        self.touch();
    }
}

/// `message` without any `JSON-RPC error -32603: ` in it.
fn unframed(message: &str) -> String {
    const FRAME: &str = "JSON-RPC error ";
    let mut out = String::new();
    let mut rest = message;
    while let Some(at) = rest.find(FRAME) {
        let tail = &rest[at + FRAME.len()..];
        let digits = tail.strip_prefix('-').unwrap_or(tail);
        let after = digits.trim_start_matches(|c: char| c.is_ascii_digit());
        match after.strip_prefix(": ") {
            Some(next) if after.len() < digits.len() => {
                out.push_str(&rest[..at]);
                rest = next;
            }
            _ => {
                out.push_str(&rest[..at + FRAME.len()]);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}
/// Replaces the item with this id in place, or appends it in ordinal order.
fn upsert(items: &mut Vec<Item>, item: Item) {
    match items.iter().rposition(|existing| existing.id == item.id) {
        Some(at) => items[at] = item,
        None => {
            let at = items.partition_point(|existing| existing.ordinal <= item.ordinal);
            items.insert(at, item);
        }
    }
}

fn sort_items(items: &mut [Item]) {
    items.sort_by_key(|item| item.ordinal);
}

/// Shared by the image upload paths.
pub(crate) type Bytes = Arc<[u8]>;
pub(crate) type FilePath = PathBuf;
