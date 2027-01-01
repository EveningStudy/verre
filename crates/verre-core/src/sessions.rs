use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use verre_agent_api::{
    AgentError, ItemDraft, Result, SendGate, Session, SessionEvent, StartRequest, Transcript,
};
use verre_proto::{files::relative_to_cwd, rpc::*, shell::unwrap_shell, *};

use crate::{
    bad_request,
    collapsed::{self, Bodies},
    internal,
    links::Projection,
    not_found, now, page_limit,
    service::CachedOptions,
    touched::{self, Touched},
    Core,
};

const DORMANT_THREADS: usize = 64;
/// Transcripts nobody views stay in memory for a quick return while those that can be read again
/// take no more than this together.
const DORMANT_BYTES: usize = 32 * 1024 * 1024;
/// One just left stays whatever its size, so going straight back is instant.
const DORMANT_GRACE: Duration = Duration::from_secs(60);
const RETAINED_EVENTS: usize = 256;
const RETAINED_SENDS: usize = 256;
const RETAINED_SIDE_ANSWERS: usize = 20;
const SIDE_ANSWER_BYTES: usize = 256 * 1024;
/// Soft uncompressed JSON byte cap for one page of timeline items (`threads.open` / `threads.items`).
/// At least one item is always returned so pagination always makes progress even on oversized items.
const PAGE_BYTE_BUDGET: usize = 512 * 1024;
/// A running tool call is sent whole each time its output grows, so updates wait this long after
/// the last one, and longer the larger the call is: about 1 MiB per second at most.
const TOOL_UPDATE_INTERVAL: Duration = Duration::from_millis(200);
const TOOL_UPDATE_BYTES_PER_MS: usize = 1024;
const TOOL_UPDATE_SIZE_CAP: usize = 2 * 1024 * 1024;
const IDLE_OPTIONS_RETRY: Duration = Duration::from_secs(60);
const IDLE_OPTIONS_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// Option reads for idle threads in progress, and when an agent may be asked again after one
/// failed.
/// An agent, folder, and config epoch its idle options are read for.
type OptionsFor = (String, Option<String>, u64);
/// Backoff key for idle option reads: `(agent_id, model_value)`. `None` tracks the default read.
type RetryFor = (String, Option<String>);

#[derive(Default)]
pub(crate) struct IdleOptionReads {
    waiting: HashMap<OptionsFor, Vec<(Arc<Thread>, ThreadSummary)>>,
    pub(crate) retry: HashMap<RetryFor, (Instant, Duration)>,
}
static NEXT_FAILURE: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(crate) struct Sessions(Mutex<HashMap<String, Arc<Thread>>>);

#[derive(Clone, Copy)]
enum Release<'a> {
    Idle(Duration),
    Restart { allow_background: bool },
    Edit(&'a ThreadRollbackParams),
    Detach { force: bool },
    Shutdown,
}

pub(crate) struct Thread {
    operations: AsyncMutex<()>,
    state: Mutex<Timeline>,
    core: Weak<Core>,
    /// Orders writes of remembered options, so a slower writer never replaces a newer report.
    options_write: Mutex<()>,
    /// Orders listings applied to this thread, so one read from the index earlier cannot land
    /// after a newer one.
    listing: Mutex<()>,
    /// Orders writes of side answers.
    side_answers_write: Mutex<()>,
}

/// An answer the host gives by itself, because the user turned that on for the thread.
enum AutoReply {
    Allow { option_id: String },
    Deny,
}

impl AutoReply {
    /// While a thread allows by itself, what may not be allowed is still declined in time, so
    /// nothing holds the agent up.
    fn to(request: &InteractionRequest, allow: bool, deny: bool) -> Option<Self> {
        if allow && request.can_auto_allow {
            if let RequestBody::Permission { options } = &request.body {
                let mut once = options
                    .iter()
                    .filter(|option| option.kind == PermissionOptionKind::AllowOnce);
                if let (Some(option), None) = (once.next(), once.next()) {
                    return Some(Self::Allow {
                        option_id: option.id.clone(),
                    });
                }
            }
        }
        ((allow || deny) && request.can_auto_deny).then_some(Self::Deny)
    }

    fn allows(&self) -> bool {
        matches!(self, Self::Allow { .. })
    }
}

/// Settles an item that was still going when its session ended. Returns whether it was.
fn stop_step(kind: &mut ItemKind) -> bool {
    match kind {
        ItemKind::ToolCall(tool)
            if matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress) =>
        {
            tool.status = ToolStatus::Cancelled;
            true
        }
        ItemKind::AgentMessage { streaming, .. } | ItemKind::Reasoning { streaming, .. } => {
            std::mem::take(streaming)
        }
        _ => false,
    }
}

/// Options a new session started with, and the key of its agent's cache they belong under.
type StartingOptions = (String, AgentOptionsResult);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignInWait {
    No,
    Waiting,
    Resent,
}

struct Timeline {
    summary: ThreadSummary,
    awaiting_title_write: bool,
    session: Option<Arc<dyn Session>>,
    generation: u64,
    last_activity: Instant,
    last_access: Instant,
    raw_saved_at: Option<Instant>,
    /// Since when no client or task has held the thread, and the size its items had then.
    unviewed: Option<(tokio::time::Instant, u64, usize)>,
    /// Loaded from a history the agent keeps on disk, so reading it again starts no process.
    from_disk: bool,
    status: ThreadStatus,
    /// Requests the agent waits on.
    pending: HashMap<String, usize>,
    /// Answers the host is about to give by itself, with the deadline of a refusal. Allowing has
    /// none, as it happens at once.
    auto_replies: HashMap<String, (Option<i64>, tokio::task::AbortHandle)>,
    /// Open questions the agent does not wait on. They outlive their turn and session.
    questions: HashMap<String, usize>,
    /// Answers to `questions` on their way to the agent, whose user messages settle nothing else.
    sent_answers: Vec<Vec<ContentBlock>>,
    queue: VecDeque<QueuedMessage>,
    /// What the agent reports as taken into the running turn but not read yet.
    steering: Vec<QueuedMessage>,
    /// The session ended or refused a queued message, so the queue waits for the user's next
    /// message instead of starting a turn by itself.
    queue_held: bool,
    /// The message the agent has not begun to answer.
    unanswered: Option<Vec<ContentBlock>>,
    /// The first queued message was refused for want of a sign-in and goes out after it.
    sign_in: SignInWait,
    queue_seq: u64,
    /// Verre quit during this thread's last turn, and no message has followed.
    interrupted: bool,
    accepted_sends: VecDeque<(String, String)>,
    options: Vec<ConfigOption>,
    /// The user is changing an option, so what the agent reports meanwhile is their doing.
    choosing: bool,
    /// The session attached last came up with looser permissions than the thread showed.
    widened: bool,
    commands: Vec<SlashCommand>,
    usage: ThreadUsage,
    items: Vec<Item>,
    by_id: HashMap<String, usize>,
    seq: u64,
    events: VecDeque<Arc<ServerEvent>>,
    children: HashMap<String, Vec<String>>,
    native_children: HashMap<String, Vec<String>>,
    native_user_ids: HashMap<String, String>,
    confirmed_turn_ends: HashSet<String>,
    /// The model and effort shown when the running turn began.
    turn_run: Option<TurnRun>,
    index_dirty: bool,
    /// Set when the agent could not replay the thread's past messages, so the items hold only
    /// what happened since it was opened. The index keeps what it held before and files these
    /// items under this key.
    history_part: Option<String>,
    /// `options` came from the agent's session, or were shown again when it ended, so they beat
    /// any cache.
    options_live: bool,
    options_revision: u64,
    /// The session's latest options are not yet remembered for this thread.
    options_dirty: bool,
    /// What the thread showed before its session reported options that offer fewer, or the
    /// options a confirmed turn vouched for. An agent that lost its backend can come up with a
    /// partial list, so such options are held back until vouched for, and later reports are
    /// compared with this until one is remembered. If the session ends first, the thread shows
    /// and remembers these again, with the options the session did show.
    options_before: Option<Vec<ConfigOption>>,
    /// Options of one session generation that are remembered whenever it shows them, even if
    /// they offer fewer than the thread showed before: the agent confirmed a turn while showing
    /// them, or they followed the user's change of model.
    vouched_options: Option<(u64, Vec<ConfigOption>)>,
    /// Saved choices the session could not apply. Those its options still do not offer are
    /// forgotten once the agent confirms a turn.
    unapplied_choices: Vec<(String, String)>,
    /// Options a new session started with that would make the agent's cache forget some. They
    /// are cached under this key once the agent confirms a turn.
    initial_options: Option<StartingOptions>,
    history_reload_needed: bool,
    side_question_pending: bool,
    side_answers: Vec<SideAnswer>,
    /// A live session added items since the timeline was last built from stored history.
    session_items: bool,
    /// Running tool calls that were sent as updates, by item ID.
    tool_updates: HashMap<String, ToolUpdates>,
}

struct ToolUpdates {
    next: tokio::time::Instant,
    /// `items` holds a newer state than the clients were sent.
    held: bool,
}

impl Sessions {
    pub(crate) fn get(&self, id: &str) -> Option<Arc<Thread>> {
        self.0.lock().unwrap().get(id).cloned()
    }

    pub(crate) fn remove(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }

    fn insert(&self, thread: Arc<Thread>) -> Arc<Thread> {
        let id = thread.state.lock().unwrap().summary.id.clone();
        let mut threads = self.0.lock().unwrap();
        let thread = threads.entry(id).or_insert(thread).clone();
        Self::trim(&mut threads);
        thread
    }

    /// Forgets dormant threads beyond `DORMANT_THREADS`, the longest untouched first, then the
    /// largest transcripts until the rest fit `DORMANT_BYTES`. A forgotten thread is read from
    /// its agent's history again when asked for.
    fn trim(threads: &mut HashMap<String, Arc<Thread>>) {
        let now = tokio::time::Instant::now();
        let mut dormant = Vec::new();
        for (id, thread) in threads.iter() {
            let held = Arc::strong_count(thread) > 1;
            let mut state = thread.state.lock().unwrap();
            if held {
                state.unviewed = None;
                continue;
            }
            if state.session.is_some() || !state.questions.is_empty() || !state.queue.is_empty() {
                continue;
            }
            let touched = state.last_access.max(state.last_activity);
            let replaceable = state.replaceable().then(|| state.unviewed_size(now));
            dormant.push((touched, id.clone(), replaceable));
        }
        dormant.sort_unstable();
        let evict = dormant.len().saturating_sub(DORMANT_THREADS);
        for (_, id, _) in dormant.drain(..evict) {
            threads.remove(&id);
        }
        // Those still within the grace period neither count nor go: one just left that is too
        // large to keep would otherwise push out the small ones first.
        let mut settled: Vec<_> = dormant
            .into_iter()
            .filter_map(|(_, id, size)| size.map(|(since, bytes)| (bytes, since, id)))
            .filter(|(_, since, _)| now.duration_since(*since) >= DORMANT_GRACE)
            .collect();
        settled.sort_unstable_by_key(|(bytes, ..)| std::cmp::Reverse(*bytes));
        let mut kept: usize = settled.iter().map(|(bytes, ..)| bytes).sum();
        for (bytes, _, id) in settled {
            if kept <= DORMANT_BYTES {
                break;
            }
            kept -= bytes;
            threads.remove(&id);
        }
    }

    pub(crate) async fn maintenance(&self, idle: Option<Duration>) {
        let mut tasks = tokio::task::JoinSet::new();
        for thread in self.snapshot() {
            tasks.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), thread.maintain(idle)).await;
            });
        }
        while tasks.join_next().await.is_some() {}
        Self::trim(&mut self.0.lock().unwrap());
    }

    pub(crate) fn snapshot(&self) -> Vec<Arc<Thread>> {
        self.0.lock().unwrap().values().cloned().collect()
    }

    pub(crate) fn has_live(&self, agent_id: &str) -> bool {
        self.0.lock().unwrap().values().any(|thread| {
            let state = thread.state.lock().unwrap();
            state.summary.agent_id == agent_id && state.session.is_some()
        })
    }

    /// Threads with a question the user has not answered.
    pub(crate) fn asking(&self) -> Vec<String> {
        self.snapshot()
            .into_iter()
            .filter_map(|thread| {
                let state = thread.state.lock().unwrap();
                state
                    .summary
                    .open_question
                    .then(|| state.summary.id.clone())
            })
            .collect()
    }

    /// Nothing is running, queued or waiting for an answer.
    pub(crate) fn settled(&self) -> bool {
        !self.has_active_work()
            && self.snapshot().into_iter().all(|thread| {
                let state = thread.state.lock().unwrap();
                state.queue.is_empty() && !state.summary.open_question
            })
    }

    /// The agent of every thread that is working or waits for the user.
    pub(crate) fn active(&self) -> Vec<String> {
        self.snapshot()
            .into_iter()
            .filter_map(|thread| {
                let state = thread.state.lock().unwrap();
                state.works().then(|| state.summary.agent_id.clone())
            })
            .collect()
    }

    pub(crate) fn has_active_work(&self) -> bool {
        self.snapshot().into_iter().any(|thread| {
            let busy = matches!(
                thread.state.lock().unwrap().summary.status,
                ThreadStatus::Running | ThreadStatus::AwaitingInput
            );
            busy || thread.background_processes() > 0
        })
    }
}

impl Core {
    pub async fn open_thread(
        self: &Arc<Self>,
        id: &str,
        limit: Option<u32>,
    ) -> Result<ThreadOpenResult> {
        Ok(self.open(id, limit, Bodies::All).await?.0)
    }

    pub(crate) async fn open(
        self: &Arc<Self>,
        id: &str,
        limit: Option<u32>,
        bodies: Bodies,
    ) -> Result<(ThreadOpenResult, Arc<Thread>)> {
        let thread = self.thread(id).await.inspect_err(|error| {
            self.home
                .log(&format!("Opening {id} failed ({:?}): {error}", error.code));
        })?;
        let mut snapshot = thread.snapshot(limit, bodies);
        if !snapshot.thread.live && !thread.options_reported() {
            let (cached, from) = self.cached_thread_options(&snapshot.thread);
            if from == CachedOptions::Own || !cached.options.is_empty() {
                snapshot.options = cached.options;
            }
            if from == CachedOptions::Other {
                self.fill_idle_options(&thread, &snapshot.thread);
            }
            if !cached.commands.is_empty() {
                snapshot.commands = cached.commands;
            }
        }
        verre_agent_api::normalize_option_danger(&mut snapshot.options);
        Ok((snapshot, thread))
    }

    /// An idle thread whose agent has no options cached for its model yet (first use, another
    /// model, or after the cache was cleared) reads them the way a new thread does, so its
    /// composer shows the model and the choices that go with it before the session resumes. Only
    /// agents whose read is passive qualify: browsing history must not start an agent process or
    /// run the user's hooks. Threads of one agent and folder share one read, and after a failed
    /// read the agent is left alone for a while.
    fn fill_idle_options(self: &Arc<Self>, thread: &Arc<Thread>, summary: &ThreadSummary) {
        let Ok(agent) = self.registry().get(&summary.agent_id) else {
            return;
        };
        if !summary.resumable || !agent.options_are_passive() {
            return;
        }
        let cwd = summary.cwd.clone().filter(|cwd| Path::new(cwd).is_dir());
        let epoch = self.agent_config_epoch(&summary.agent_id);
        let key = (summary.agent_id.clone(), cwd.clone(), epoch);
        let default_retry_key = (summary.agent_id.clone(), None);
        {
            let mut reads = self.idle_options.lock().unwrap();
            if reads
                .retry
                .get(&default_retry_key)
                .is_some_and(|(at, _)| Instant::now() < *at)
            {
                return;
            }
            if let Some(waiting) = reads.waiting.get_mut(&key) {
                waiting.push((thread.clone(), summary.clone()));
                return;
            }
            reads
                .waiting
                .insert(key.clone(), vec![(thread.clone(), summary.clone())]);
        }
        let core = self.clone();
        let summary = summary.clone();
        tokio::spawn(async move {
            let record_backoff = |retry_key: RetryFor, ok: bool| {
                // Check config epoch before acquiring `idle_options` to keep lock ordering single-directional.
                if core.agent_config_epoch(&summary.agent_id) != epoch {
                    return;
                }
                let mut reads = core.idle_options.lock().unwrap();
                if ok {
                    reads.retry.remove(&retry_key);
                } else {
                    let delay = reads
                        .retry
                        .get(&retry_key)
                        .map_or(IDLE_OPTIONS_RETRY, |(_, delay)| {
                            (*delay * 2).min(IDLE_OPTIONS_RETRY_MAX)
                        });
                    reads
                        .retry
                        .insert(retry_key, (Instant::now() + delay, delay));
                }
            };
            let read = |selected: Option<BTreeMap<String, String>>| {
                core.agent_options(AgentOptionsParams {
                    agent_id: summary.agent_id.clone(),
                    cwd: cwd.clone(),
                    selected,
                    prepare: None,
                })
            };
            let result = read(None).await;
            record_backoff((summary.agent_id.clone(), None), result.is_ok());
            // Choices such as effort depend on the model, so each waiting thread's own model is
            // read too, including those of threads that join while the reads run.
            let model = result.as_ref().ok().and_then(|defaults| {
                defaults
                    .options
                    .iter()
                    .find(|option| option.category == ConfigCategory::Model)
                    .cloned()
            });
            let mut asked = BTreeSet::new();
            let waiting = loop {
                let models = {
                    let mut reads = core.idle_options.lock().unwrap();
                    let now = Instant::now();
                    let models: BTreeSet<_> = model
                        .iter()
                        .flat_map(|option| {
                            reads
                                .waiting
                                .get(&key)
                                .into_iter()
                                .flatten()
                                .filter_map(|(_, summary)| {
                                    core.home
                                        .read_state(|state| {
                                            state.threads.get(&summary.id).and_then(|overlay| {
                                                overlay.options.get(&option.id).cloned()
                                            })
                                        })
                                        .or_else(|| summary.model.clone())
                                })
                                .filter(|model| {
                                    model != &option.current_value
                                        && option
                                            .choices
                                            .iter()
                                            .any(|choice| &choice.value == model)
                                        && !reads
                                            .retry
                                            .get(&(summary.agent_id.clone(), Some(model.clone())))
                                            .is_some_and(|(at, _)| now < *at)
                                })
                                .map(|model| (option.id.clone(), model))
                        })
                        .filter(|choice| !asked.contains(choice))
                        .collect();
                    if models.is_empty() {
                        break reads.waiting.remove(&key).unwrap_or_default();
                    }
                    models
                };
                for (id, value) in models {
                    let ok = read(Some(BTreeMap::from([(id.clone(), value.clone())])))
                        .await
                        .is_ok();
                    record_backoff((summary.agent_id.clone(), Some(value.clone())), ok);
                    asked.insert((id, value));
                }
            };
            if result.is_ok() && core.agent_config_epoch(&summary.agent_id) == epoch {
                for (thread, summary) in waiting {
                    let (cached, from) = core.cached_thread_options(&summary);
                    if from != CachedOptions::Own {
                        thread.show_idle_options(&core, cached);
                    }
                }
            }
        });
    }
    pub(crate) async fn thread(self: &Arc<Self>, id: &str) -> Result<Arc<Thread>> {
        if let Some(thread) = self.sessions.get(id) {
            if thread.history_reload_needed() {
                thread.retry_history_reload().await?;
            }
            return Ok(thread);
        }
        let (agent_id, native_id) = split_id(id)?;
        let registry = self.registry();
        let agent = registry.get(agent_id)?;
        let indexed = self.store.get(id)?;
        let unknown = indexed.is_none();
        let summary = indexed.unwrap_or_else(|| {
            let mut summary = new_summary(agent_id, native_id, native_id.into(), None);
            summary.source = ThreadSource::Unknown;
            summary
        });
        let (transcript, became_read_only) = self
            .user_agent_call_on(&registry, agent_id, || {
                self.read_history_for_view(&agent, &summary, !unknown)
            })
            .await?;
        let (cached, _) = self.cached_thread_options(&summary);
        let mut state = Timeline::new(summary);
        state.from_disk = registry.history_paths.contains_key(agent_id);
        state.options = cached.options;
        state.commands = cached.commands;
        state.set_children(self.store.children(id)?);
        state.side_answers = self.home.read_side_answers(id);
        if became_read_only {
            state.summary.resumable = false;
        } else if unknown && !matches!(agent_id, "claude" | "codex") {
            state.summary.resumable = self.agent_info(agent_id).await?.capabilities.resume;
        }
        if transcript
            .items
            .iter()
            .any(|draft| draft.id == crate::history::HISTORY_UNAVAILABLE)
        {
            state.history_part = Some(format!("part:{}", now()));
        } else if !unknown && !state.from_disk {
            // The agent hands its history out only on request, so this is when search learns it.
            state.index_dirty = !transcript.items.is_empty();
        }
        for draft in transcript.items {
            state.item(draft);
        }
        state.merge_history_usage(transcript.usage);
        state.restore_queue(self.home.read_queue(id));
        let failure = state.summary.unseen_failure_id.as_deref();
        if failure.is_some_and(|id| id.starts_with(crate::storage::INTERRUPTED)) {
            state.show_interrupted();
        }
        state.update_status();
        let read_only_summary = became_read_only.then(|| state.summary.clone());
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(Arc::clone(&candidate));
        if Arc::ptr_eq(&thread, &candidate) {
            if let Some(updated) = read_only_summary {
                self.thread_changed(updated);
            } else {
                thread.refresh_listing();
            }
        }
        Ok(thread)
    }

    pub(crate) async fn start(
        self: &Arc<Self>,
        params: ThreadStartParams,
        gate: SendGate,
    ) -> Result<(ThreadSummary, Arc<Thread>)> {
        self.check_agent_enabled(&params.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&params.agent_id)?;
        let title: String = params
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text { text } if !text.trim().is_empty() => {
                    Some(verre_agent_api::prompt_title(text))
                }
                _ => None,
            })
            .unwrap_or_else(|| "New thread".into());
        let cwd = if params.cwd.trim().is_empty() {
            self.home.create_scratch_dir(&title)?
        } else {
            crate::files::directory(Path::new(&params.cwd))?
        };
        let (sink, mut events) = mpsc::unbounded_channel();
        let started = self
            .user_agent_call_on(&registry, &params.agent_id, || {
                agent.start(
                    StartRequest {
                        cwd: cwd.clone(),
                        content: params.content.clone(),
                        options: params.options.clone(),
                        gate: gate.clone(),
                    },
                    sink.clone(),
                )
            })
            .await;
        drop(sink);
        let session = match started {
            Ok(session) => session,
            Err(error) => {
                let mut offered = None;
                while let Ok(event) = events.try_recv() {
                    if let SessionEvent::Options(options) = event {
                        offered = Some(options);
                    }
                }
                if let Some(options) = offered.filter(|options| {
                    params
                        .options
                        .iter()
                        .any(|(id, value)| !offers_choice(options, id, value))
                }) {
                    self.remember_refusal(&params.agent_id, &cwd, options).await;
                }
                if params.cwd.trim().is_empty() {
                    // Removes the folder made for this chat only while nothing is in it.
                    let _ = std::fs::remove_dir(&cwd);
                }
                return Err(error);
            }
        };
        if session.native_id().is_empty() {
            session.detach().await;
            return Err(internal("Agent returned an empty native session id"));
        }
        let mut summary = new_summary(
            &params.agent_id,
            session.native_id(),
            title,
            Some(cwd.to_string_lossy().into_owned()),
        );
        summary.live = true;
        summary.status = ThreadStatus::Running;
        if let Err(error) = self.home.change_state(|state| {
            let overlay = state.threads.entry(summary.id.clone()).or_default();
            overlay.created_here = true;
            if !params.options.is_empty() {
                overlay.options = params.options.clone();
            }
        }) {
            self.home
                .log(&format!("Could not save thread choices: {error}"));
        }
        let mut initial_options = None;
        let mut options_before = None;
        if let Some(options) = session.initial_options() {
            match self
                .remember_initial_options(&params.agent_id, &cwd, options)
                .await
            {
                Ok(held) => {
                    if let Some((key, options, cached)) = held {
                        initial_options = Some((key, options));
                        options_before = cached;
                    }
                }
                Err(error) => self
                    .home
                    .log(&format!("Could not cache new session options: {error}")),
            }
        }
        let (cached, _) = self.cached_thread_options(&summary);
        let mut state = Timeline::new(summary.clone());
        state.initial_options = initial_options;
        state.options_before = options_before;
        let auto_title = self.home.settings().auto_title
            && agent
                .snapshot()
                .is_some_and(|info| info.capabilities.session_management.auto_title);
        let opening_prompt = auto_title.then(|| {
            params
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.trim()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        });
        match session.current_options() {
            Some(options) => {
                if params
                    .options
                    .iter()
                    .any(|(id, value)| shows_model(&options, id, value))
                {
                    state.vouched_options = Some((state.generation, options.clone()));
                }
                state.set_options(&options);
            }
            None => state.show_options(&cached.options),
        }
        state.commands = cached.commands;
        if !session.resumable() {
            let name = agent
                .snapshot()
                .map_or_else(|| summary.agent_id.clone(), |info| info.name);
            state.coded_notice(
                NoticeLevel::Warning,
                format!("{name} cannot reopen conversations. This one is gone once Verre closes."),
                "notResumable",
                json!({ "agent": name }),
            );
        }
        state.unanswered = Some(params.content.clone());
        state.session = Some(session.clone());
        let summary = state.summary.clone();
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(candidate.clone());
        if !Arc::ptr_eq(&thread, &candidate) {
            session.detach().await;
            return Err(internal("Agent reused a known native session id"));
        }
        self.thread_changed(summary.clone());
        self.publish_projects();
        thread.remember_options(self);
        thread.listen(0, events);
        if let Some(prompt) = opening_prompt.filter(|text| !text.is_empty()) {
            self.request_title(summary.clone(), prompt);
        }
        Ok((self.overlay(summary), thread))
    }

    pub(crate) async fn fork_thread(
        self: &Arc<Self>,
        params: ThreadForkParams,
    ) -> Result<(ThreadSummary, Arc<Thread>)> {
        let source = self.thread(&params.thread_id).await?;
        let (source_summary, source_items, source_commands, source_session_items) = {
            let state = source.state.lock().unwrap();
            if state.active() || !state.pending.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::Busy,
                    "Wait for the current turn to finish before forking",
                ));
            }
            (
                state.summary.clone(),
                state.items.clone(),
                state.commands.clone(),
                state.session_items,
            )
        };
        if !source_summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        self.check_agent_enabled(&source_summary.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&source_summary.agent_id)?;
        let (sink, events) = mpsc::unbounded_channel();
        let session = self
            .user_agent_call_on(&registry, &source_summary.agent_id, || {
                agent.fork(
                    &source_summary.native_id,
                    source_summary.cwd.as_deref().map(Path::new),
                    params.turn_id.as_deref(),
                    sink.clone(),
                )
            })
            .await?;
        drop(sink);
        if session.native_id().is_empty() || session.native_id() == source_summary.native_id {
            session.detach().await;
            return Err(internal("Agent returned an invalid forked session id"));
        }
        let mut summary = new_summary(
            &source_summary.agent_id,
            session.native_id(),
            source_summary.title.clone(),
            source_summary.cwd.clone(),
        );
        summary.model.clone_from(&source_summary.model);
        summary.live = true;
        summary.status = ThreadStatus::Idle;
        self.remember_branch(&summary.id, &source_summary);
        let native_items = self
            .read_history_items(&agent, &summary)
            .await
            .map(|transcript| transcript.items)
            .unwrap_or_default();
        let mut state = Timeline::new(summary.clone());
        let (cached, _) = self.cached_thread_options(&summary);
        match session.current_options() {
            Some(options) => state.set_options(&options),
            None => state.show_options(&cached.options),
        }
        state.commands = if !source_commands.is_empty() {
            source_commands
        } else {
            cached.commands
        };
        if !native_items.is_empty() {
            for draft in native_items {
                state.item(draft);
            }
        } else {
            state.session_items = source_session_items;
            let cut = params.turn_id.as_deref();
            for item in source_items {
                let stop = cut.is_some_and(|target| {
                    matches!(item.kind, ItemKind::TurnEnd { .. })
                        && item.turn_id.as_deref() == Some(target)
                });
                state.item(ItemDraft {
                    id: item.id,
                    ts: item.ts,
                    turn_id: item.turn_id,
                    kind: item.kind,
                });
                if stop {
                    break;
                }
            }
        }
        state.session = Some(session.clone());
        state.update_status();
        let summary = state.summary.clone();
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(candidate.clone());
        if !Arc::ptr_eq(&thread, &candidate) {
            session.detach().await;
            return Err(internal("Agent reused a known native session id"));
        }
        self.thread_changed(summary.clone());
        self.publish_projects();
        thread.remember_options(self);
        thread.listen(0, events);
        Ok((self.overlay(summary), thread))
    }
}

struct SideQuestion<'thread>(&'thread Thread);

impl Drop for SideQuestion<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.side_question_pending = false;
        state.last_activity = Instant::now();
    }
}

impl Thread {
    pub(crate) fn events_after(&self, seq: u64) -> Option<Vec<Arc<ServerEvent>>> {
        let state = self.state.lock().unwrap();
        let count = state.seq.saturating_sub(seq) as usize;
        let start = state.events.len().checked_sub(count)?;
        Some(state.events.iter().skip(start).cloned().collect())
    }

    fn new(core: &Arc<Core>, state: Timeline) -> Self {
        Self {
            operations: AsyncMutex::new(()),
            state: Mutex::new(state),
            core: Arc::downgrade(core),
            options_write: Mutex::new(()),
            listing: Mutex::new(()),
            side_answers_write: Mutex::new(()),
        }
    }

    fn core(&self) -> Arc<Core> {
        self.core
            .upgrade()
            .expect("core outlives thread operations")
    }

    pub(crate) fn is_live(&self) -> bool {
        self.state.lock().unwrap().session.is_some()
    }

    pub(crate) fn summary(&self) -> ThreadSummary {
        self.state.lock().unwrap().summary.clone()
    }

    pub(crate) fn invalidate_idle_options(&self, core: &Core, agents: &BTreeSet<String>) {
        let mut state = self.state.lock().unwrap();
        if state.session.is_some()
            || state.options_live
            || !agents.contains(&state.summary.agent_id)
        {
            return;
        }
        if !state.options.is_empty() {
            state.options.clear();
            state.emit(
                core,
                ThreadEvent::Options {
                    options: Vec::new(),
                },
            );
        }
        if !state.commands.is_empty() {
            state.commands.clear();
            state.emit(
                core,
                ThreadEvent::Commands {
                    commands: Vec::new(),
                },
            );
        }
    }

    /// This thread's options came from its session during this run, so they beat any cache.
    pub(crate) fn options_reported(&self) -> bool {
        self.state.lock().unwrap().options_live
    }

    /// Shows cached options and commands on a thread that has none, unless its session attached
    /// or reported its own in the meantime.
    fn show_idle_options(&self, core: &Core, cached: AgentOptionsResult) {
        let mut state = self.state.lock().unwrap();
        if state.session.is_some() || state.options_live {
            return;
        }
        if !cached.options.is_empty() {
            let mut options = cached.options;
            verre_agent_api::normalize_option_danger(&mut options);
            if state.options != options {
                state.options.clone_from(&options);
                state.emit(core, ThreadEvent::Options { options });
            }
        }
        if state.commands.is_empty() && !cached.commands.is_empty() {
            state.commands.clone_from(&cached.commands);
            state.emit(
                core,
                ThreadEvent::Commands {
                    commands: cached.commands,
                },
            );
        }
    }

    pub(crate) fn updated_at(&self) -> i64 {
        self.state.lock().unwrap().summary.updated_at
    }

    pub(crate) fn history_reload_needed(&self) -> bool {
        self.state.lock().unwrap().history_reload_needed
    }

    pub(crate) fn live_overlay_into(&self, summary: &mut ThreadSummary) {
        let state = self.state.lock().unwrap();
        let live = &state.summary;
        summary.open_question = live.open_question;
        if state.session.is_some() || live.status != ThreadStatus::Idle {
            summary.live = live.live;
            summary.status = live.status;
            summary
                .unseen_failure_id
                .clone_from(&live.unseen_failure_id);
            if live.model.is_some() {
                summary.model.clone_from(&live.model);
            }
            summary.updated_at = summary.updated_at.max(live.updated_at);
        }
    }

    /// The thread's projection when it changed, and the key its items are filed under when they
    /// cover only part of the thread.
    /// Whether `take_projection` has something to give.
    pub(crate) fn index_pending(&self) -> bool {
        self.state.lock().unwrap().index_dirty
    }

    pub(crate) fn take_projection(&self) -> Option<(ThreadSummary, Projection, Option<String>)> {
        let mut state = self.state.lock().unwrap();
        if !std::mem::take(&mut state.index_dirty) {
            return None;
        }
        let projection = Projection::from_items(
            &state.summary,
            state.items.iter().map(|item| {
                (
                    item.id.as_str(),
                    &item.kind,
                    item.ts,
                    item.turn_id.as_deref(),
                )
            }),
            Some(&state.native_children),
        );
        Some((
            state.summary.clone(),
            projection,
            state.history_part.clone(),
        ))
    }

    pub(crate) fn refresh_history(&self, mut summary: ThreadSummary, transcript: Transcript) {
        let core = self.core();
        let Ok(children) = core.store.children(&summary.id) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if state.session.is_some()
            || state.index_dirty
            || state.history_reload_needed
            || state.store_behind(&transcript)
        {
            return;
        }
        state.set_children(children);
        if summary.created_at.is_none() {
            summary.created_at = state.summary.created_at;
        }
        let old = state.summary.clone();
        let usage_before = state.usage.clone();
        state.status = summary.status;
        summary.unseen_failure_id.clone_from(&old.unseen_failure_id);
        state.summary = summary;
        if (transcript.store_ids && state.session_items)
            || (state.history_part.is_some() && !transcript.items.is_empty())
        {
            state.rebuild(transcript);
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
            return;
        }
        for event in state.merge_history(transcript.items) {
            state.emit(&core, event);
        }
        if state.interrupted {
            for event in state.stop_unfinished() {
                state.emit(&core, event);
            }
        }
        state.merge_history_usage(transcript.usage);
        if state.usage != usage_before {
            let usage = state.usage.clone();
            state.emit(&core, ThreadEvent::Usage { usage });
        }
        state.update_status();
        if state.summary != old {
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
        }
    }

    /// Applies what the index now lists for this thread when its transcript is not reread:
    /// links, archive and hidden state, and, while no session is attached, whether it can be
    /// continued. Without the last one a thread opened while the agent called it read-only would
    /// keep refusing to send after the list and the client had recovered. The row is read here
    /// rather than taken from the caller, so a listing published late cannot undo a newer one.
    pub(crate) fn refresh_listing(&self) {
        let _listing = self.listing.lock().unwrap();
        let id = self.state.lock().unwrap().summary.id.clone();
        if let Ok(Some(listed)) = self.core().store.get(&id) {
            self.apply_listing(&listed);
        }
    }

    fn apply_listing(&self, summary: &ThreadSummary) {
        let core = self.core();
        let Ok(children) = core.store.children(&summary.id) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        let resumable = if state.session.is_some() {
            state.summary.resumable
        } else {
            summary.resumable
        };
        let summary_changed = state.summary.parent != summary.parent
            || state.summary.child_count != summary.child_count
            || state.summary.internal != summary.internal
            || state.summary.archived != summary.archived
            || state.summary.resumable != resumable
            || (state.session.is_none() && state.summary.title != summary.title);
        if state.session.is_none() {
            state.summary.title.clone_from(&summary.title);
        }
        state.summary.archived = summary.archived;
        state.summary.parent.clone_from(&summary.parent);
        state.summary.child_count = summary.child_count;
        state.summary.internal = summary.internal;
        state.summary.resumable = resumable;
        if summary_changed {
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
        }
        let previous = std::mem::take(&mut state.children);
        state.set_children(children);
        if previous == state.children {
            return;
        }
        let Timeline {
            items, children, ..
        } = &mut *state;
        let updated: Vec<_> = items
            .iter_mut()
            .filter_map(|item| {
                let ItemKind::ToolCall(call) = &mut item.kind else {
                    return None;
                };
                let current = children
                    .get(&call.call_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if current == call.child_thread_ids {
                    return None;
                }
                call.child_thread_ids = current.to_vec();
                Some(item.clone())
            })
            .collect();
        for item in updated {
            state.emit(&core, ThreadEvent::ItemUpdated { item });
        }
    }

    pub(crate) fn snapshot(&self, limit: Option<u32>, bodies: Bodies) -> ThreadOpenResult {
        let mut state = self.state.lock().unwrap();
        state.last_access = Instant::now();
        let page = state.page(state.items.len(), limit, bodies);
        let mut opened = ThreadOpenResult {
            thread: self.core().overlay(state.summary.clone()),
            items: page.items,
            has_more: page.has_more,
            seq: state.seq,
            options: state.options.clone(),
            commands: state.commands.clone(),
            usage: state.usage.clone(),
            queue: state.queue.iter().cloned().collect(),
            steering: state.steering.clone(),
            side_answers: state.side_answers.clone(),
        };
        drop(state);
        collapse_items(&mut opened.items, bodies);
        opened
    }

    pub(crate) fn full_item(&self, id: &str) -> Result<Item> {
        let mut state = self.state.lock().unwrap();
        state.last_access = Instant::now();
        state
            .items
            .iter()
            .find(|item| item.id == id)
            .cloned()
            .ok_or_else(|| not_found("This item is no longer in the thread"))
    }

    pub(crate) fn items(
        &self,
        before: u64,
        after: Option<u64>,
        limit: Option<u32>,
        bodies: Bodies,
    ) -> ThreadItemsResult {
        let mut page = self.page(before, after, limit, bodies);
        collapse_items(&mut page.items, bodies);
        page
    }

    fn page(
        &self,
        before: u64,
        after: Option<u64>,
        limit: Option<u32>,
        bodies: Bodies,
    ) -> ThreadItemsResult {
        let mut state = self.state.lock().unwrap();
        state.last_access = Instant::now();
        let end = state.items.partition_point(|item| item.ordinal < before);
        if let Some(after) = after {
            let start = state.items[..end].partition_point(|item| item.ordinal <= after);
            let latest = end.min(start + page_limit(limit, 200, 2000));
            let mut stop = start;
            let mut bytes = 0usize;
            while stop < latest {
                let item_bytes = page_item_bytes(&state.items[stop], bodies);
                if stop > start && bytes.saturating_add(item_bytes) > PAGE_BYTE_BUDGET {
                    break;
                }
                bytes = bytes.saturating_add(item_bytes);
                stop += 1;
            }
            return ThreadItemsResult {
                items: state.items[start..stop].to_vec(),
                has_more: stop < end,
            };
        }
        state.page(end, limit, bodies)
    }

    pub(crate) fn find(&self, query: &str) -> ThreadFindResult {
        let needle = query.to_lowercase();
        if needle.trim().is_empty() {
            return ThreadFindResult {
                matches: Vec::new(),
            };
        }
        let messages: Vec<_> = {
            let state = self.state.lock().unwrap();
            let cwd = state.summary.cwd.as_deref().unwrap_or_default();
            state
                .items
                .iter()
                .filter_map(|item| {
                    let text = match &item.kind {
                        ItemKind::UserMessage { content } => content
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                        ItemKind::AgentMessage { text, .. } => text.clone(),
                        ItemKind::ToolCall(call) => {
                            // One hit for a step, however often it holds the words: its row shows
                            // them once and its command another time.
                            let found = step_texts(call, cwd)
                                .any(|text| text.to_lowercase().contains(&needle));
                            return found
                                .then(|| (item.id.clone(), item.ordinal, needle.clone(), false));
                        }
                        _ => return None,
                    };
                    Some((
                        item.id.clone(),
                        item.ordinal,
                        text,
                        matches!(item.kind, ItemKind::AgentMessage { .. }),
                    ))
                })
                .collect()
        };
        let matches = messages
            .into_iter()
            .filter_map(|(item_id, ordinal, text, markdown)| {
                let text = if markdown {
                    searchable_markdown(&text)
                } else {
                    text
                };
                let count = text.to_lowercase().matches(&needle).count();
                (count > 0).then_some(ThreadFindMatch {
                    item_id,
                    ordinal,
                    count: count as u32,
                })
            })
            .collect();
        ThreadFindResult { matches }
    }

    pub(crate) fn turns(&self) -> ThreadTurnsResult {
        self.state.lock().unwrap().turns()
    }

    /// The files this thread's agent touched that `path` could name.
    pub(crate) fn touched_files(&self, path: &str) -> Vec<Touched> {
        let state = self.state.lock().unwrap();
        touched::matching(&state.items, state.summary.cwd.as_deref(), path)
    }

    fn listen(
        self: &Arc<Self>,
        generation: u64,
        mut events: mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        let thread = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let held_until = thread
                    .upgrade()
                    .and_then(|thread| thread.state.lock().unwrap().held_until());
                let event = match held_until {
                    None => events.recv().await,
                    Some(due) => match tokio::time::timeout_at(due, events.recv()).await {
                        Ok(event) => event,
                        Err(_) => {
                            if let Some(thread) = thread.upgrade() {
                                if let Some(core) = thread.core.upgrade() {
                                    thread.state.lock().unwrap().send_due_tools(&core);
                                }
                            }
                            continue;
                        }
                    },
                };
                let Some(event) = event else {
                    break;
                };
                let Some(thread) = thread.upgrade() else {
                    return;
                };
                if event == SessionEvent::AuthRequired {
                    let id = {
                        let state = thread.state.lock().unwrap();
                        if state.generation != generation || state.session.is_none() {
                            return;
                        }
                        state.summary.agent_id.clone()
                    };
                    if let Some(core) = thread.core.upgrade() {
                        thread.state.lock().unwrap().hold_unanswered(&core);
                        core.set_agent_auth(&id, AuthState::Required).await;
                    }
                    continue;
                }
                if thread.core.upgrade().is_none() || !thread.handle(generation, event) {
                    return;
                }
                if thread.ready_to_send() {
                    let thread = thread.clone();
                    tokio::spawn(async move { thread.send_queued().await });
                }
            }
            if let Some(thread) = thread.upgrade() {
                if thread.core.upgrade().is_some() {
                    thread.handle(generation, SessionEvent::Closed { error: None });
                }
            }
        });
    }

    fn handle(self: &Arc<Self>, generation: u64, event: SessionEvent) -> bool {
        let Some(core) = self.core.upgrade() else {
            return false;
        };
        let mut state = self.state.lock().unwrap();
        if state.generation != generation || state.session.is_none() {
            return false;
        }
        state.last_activity = Instant::now();
        let before = state.summary.clone();
        let status_before = state.status;
        let usage_before = state.usage.clone();
        let mut closed_session = None;
        let mut bump_updated = true;
        let event = match event {
            SessionEvent::TurnConfirmed { end_item_id } => {
                if !state.confirm_turn_end(end_item_id) {
                    return true;
                }
                core.publish(ServerEvent::ThreadCompleted {
                    thread: core.overlay(state.summary.clone()),
                });
                core.push_thread(&state.summary, crate::push::PushKind::Finished);
                let initial = state.vouch_confirmed(generation);
                drop(state);
                self.turn_confirmed(&core, generation, initial);
                return true;
            }
            SessionEvent::Item(mut draft) => {
                if let ItemKind::Request(request) = &mut draft.kind {
                    if request.resolution.is_some() {
                        state.cancel_auto_reply(&request.request_id);
                        request.auto_allowed = state
                            .by_id
                            .get(&draft.id)
                            .is_some_and(|&index| state.auto_allowed(index));
                    } else if let Some(reply) = AutoReply::to(
                        request,
                        core.auto_allow(&state.summary.id),
                        core.auto_deny(&state.summary.id),
                    ) {
                        request.auto_allowed = reply.allows();
                        let deadline =
                            state.schedule_auto_reply(self, &core, &request.request_id, reply);
                        request.expires_at = request.expires_at.or(deadline);
                    }
                }
                if let ItemKind::TurnEnd { run, .. } = &mut draft.kind {
                    if let Some(shown) = state.turn_run.take() {
                        run.fill(&shown);
                    }
                }
                state.session_items = true;
                if matches!(
                    draft.kind,
                    ItemKind::AgentMessage { .. }
                        | ItemKind::AgentContent { .. }
                        | ItemKind::Reasoning { .. }
                        | ItemKind::ToolCall(_)
                        | ItemKind::Request(_)
                ) {
                    state.unanswered = None;
                    state.sign_in = SignInWait::No;
                } else if matches!(draft.kind, ItemKind::TurnEnd { .. }) {
                    state.unanswered = None;
                }
                if let ItemKind::UserMessage { content } = &draft.kind {
                    if !state.by_id.contains_key(&draft.id) {
                        state.settle_questions(&core, content);
                    }
                }
                state.index_dirty |= matches!(
                    draft.kind,
                    ItemKind::UserMessage { .. }
                        | ItemKind::AgentMessage { .. }
                        | ItemKind::ToolCall(_)
                        | ItemKind::TurnEnd { .. }
                );
                if matches!(
                    draft.kind,
                    ItemKind::TurnEnd {
                        stop_reason: StopReason::Cancelled,
                        ..
                    }
                ) {
                    state.cancel_pending(&core, |item| {
                        item.turn_id.is_none()
                            || draft.turn_id.is_none()
                            || item.turn_id == draft.turn_id
                    });
                }
                Some(state.item(draft))
            }
            SessionEvent::TextDelta { item_id, delta } => {
                state.index_dirty = true;
                state.delta(item_id, delta)
            }
            SessionEvent::UserMessageAlias { item_id, native_id } => {
                state.native_user_ids.insert(item_id, native_id);
                None
            }
            SessionEvent::Status(status) => {
                if status == ThreadStatus::Running && state.turn_run.is_none() {
                    state.turn_run = Some(shown_run(&state.options));
                }
                state.status = if status == ThreadStatus::AwaitingInput
                    && !state.awaits_user()
                    && core.auto_allow(&state.summary.id)
                {
                    ThreadStatus::Running
                } else {
                    status
                };
                None
            }
            SessionEvent::ToolOutcome {
                call_id,
                status,
                exit_code,
            } => state.settle_tool(&call_id, status, exit_code),
            SessionEvent::Title(title) => {
                if state.summary.title != title {
                    state.awaiting_title_write = true;
                    core.keep_given_name(&state.summary, &title);
                }
                state.summary.title = title;
                state.summary.internal = crate::storage::classified(&state.summary);
                None
            }
            SessionEvent::Model(model) => {
                state.summary.model = model;
                None
            }
            SessionEvent::Options(options) => {
                state.options_revision += 1;
                if state.options_live && state.options == options {
                    return true;
                }
                let changed = state.options != options;
                // A session settles its saved choices while it attaches, so only what it still
                // shows now counts.
                let widened = (state.options_live && !state.choosing)
                    .then(|| widened_permission(&state.options, &options, None))
                    .flatten()
                    .filter(|widened| {
                        state
                            .session
                            .as_ref()
                            .and_then(|session| session.current_options())
                            .is_none_or(|current| {
                                current.iter().any(|option| {
                                    option.id == widened.option_id
                                        && option.current_value == widened.value
                                })
                            })
                    });
                if let Some(widened) = widened {
                    let notice = state.widened_notice(&widened);
                    state.emit(&core, notice);
                }
                state.set_options(&options);
                changed.then_some(ThreadEvent::Options { options })
            }
            SessionEvent::Commands(commands) => {
                state.commands.clone_from(&commands);
                Some(ThreadEvent::Commands { commands })
            }
            SessionEvent::Usage(usage) => {
                if !usage.rate_limits.is_empty() {
                    core.record_agent_rate_limits(
                        &state.summary.agent_id,
                        usage.rate_limits.clone(),
                    );
                }
                state.report_usage(usage);
                None
            }
            SessionEvent::Steering(steering) => {
                state.steering = steering;
                Some(state.queue_event())
            }
            SessionEvent::AuthRequired => None,
            SessionEvent::Closed { error } => {
                let was_active =
                    state.active() || !state.pending.is_empty() || !state.queue.is_empty();
                let shutting_down = core.is_shutting_down();
                state.send_held_tools(&core);
                closed_session = state.session.take();
                state.turn_run = None;
                state.summary.live = false;
                state.generation += 1;
                state.queue_held = true;
                state.forget_steering(&core);
                state.cancel_pending(&core, |_| true);
                for event in state.stop_unfinished() {
                    state.emit(&core, event);
                }
                if error.is_some() && was_active && !shutting_down {
                    state.status = ThreadStatus::Error;
                    error.map(|text| {
                        state.coded_notice(
                            NoticeLevel::Error,
                            format!("The agent stopped unexpectedly. {text}"),
                            "agentStopped",
                            json!({ "error": text }),
                        )
                    })
                } else {
                    if let Some(text) = &error {
                        core.home
                            .log(&format!("Idle session {} closed: {text}", state.summary.id));
                    }
                    state.status = ThreadStatus::Idle;
                    bump_updated = false;
                    None
                }
            }
        };
        if let Some(event) = event.and_then(|event| state.pace(event)) {
            state.emit(&core, event);
        }
        if state.usage != usage_before {
            let usage = state.usage.clone();
            state.emit(&core, ThreadEvent::Usage { usage });
        }
        state.update_live_status(status_before);
        if before != state.summary {
            if bump_updated {
                state.changed(&core);
            } else {
                state.changed_without_bump(&core);
            }
        }
        let still_live = state.session.is_some();
        if let Some(session) = closed_session {
            self.persist_log(&core, &state.summary.id, &session);
        }
        drop(state);
        self.remember_options(&core);
        still_live
    }

    async fn attach(
        self: &Arc<Self>,
        change: Option<&ThreadSetOptionParams>,
    ) -> Result<Arc<dyn Session>> {
        let allow_background =
            change.is_some_and(|params| params.allow_background_release == Some(true));
        let change = change.map(|params| (params.option_id.as_str(), params.value.as_str()));
        let summary = {
            let state = self.state.lock().unwrap();
            if let Some(session) = &state.session {
                let Some((id, _)) = change else {
                    return Ok(session.clone());
                };
                if !session.resumable() {
                    return Err(AgentError::new(
                        ErrorCode::NotResumable,
                        format!("This agent cannot resume a session, so {id} cannot change now"),
                    ));
                }
                if !state.can_release_idle(Duration::ZERO) {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        format!("Wait for the current turn to finish before changing {id}"),
                    ));
                }
            }
            state.summary.clone()
        };
        if change.is_some() && !allow_background && self.background_processes() > 0 {
            return Err(AgentError::new(
                ErrorCode::BackgroundWork,
                "Wait for the agent's background processes before restarting the session",
            ));
        }
        if !summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let (sink, events) = mpsc::unbounded_channel();
        let registry = core.registry();
        let agent = registry.get(&summary.agent_id)?;
        if change.is_some_and(|(id, _)| agent.resume_option_requires_detach(id)) {
            self.release(Release::Restart { allow_background }).await?;
        }
        let mut saved = core.home.read_state(|state| {
            state
                .threads
                .get(&summary.id)
                .map(|overlay| overlay.options.clone())
                .unwrap_or_default()
        });
        if summary.agent_id == "codex" && saved.contains_key("permissions") {
            saved.remove("sandbox");
        }
        if let Some((id, value)) = change {
            remove_incompatible_option(&summary.id, &mut saved, id);
            saved.insert(id.to_owned(), value.to_owned());
        }
        let chosen = saved.clone();
        let (launch, mut choices): (Vec<_>, Vec<_>) = saved
            .into_iter()
            .partition(|(id, _)| agent.resume_option_at_launch(id));
        let launch: BTreeMap<_, _> = launch.into_iter().collect();
        let result = core
            .user_agent_call_on(&registry, &summary.agent_id, || {
                agent.attach_with_options(
                    &summary.native_id,
                    summary.cwd.as_deref().map(Path::new),
                    launch.clone(),
                    sink.clone(),
                )
            })
            .await;
        if let Err(error) = &result {
            if change.is_none() && error.code == ErrorCode::NotResumable {
                let _listing = self.listing.lock().unwrap();
                let mut state = self.state.lock().unwrap();
                state.summary.resumable = false;
                // A refused resume is not activity, so the thread keeps its place.
                state.changed_without_bump(&core);
            }
        }
        let session = result?;
        if session.native_id() != summary.native_id {
            session.detach().await;
            return Err(internal("Agent attached to a different native session"));
        }
        let requested_options = if let Some((id, value)) = change {
            let options = session.current_options().unwrap_or_default();
            if !options
                .iter()
                .any(|option| option.id == id && option.current_value == value)
            {
                session.detach().await;
                return Err(bad_request(format!("Agent did not apply {id}={value}")));
            }
            if let Err(error) = Self::save_option(&core, &summary.id, id, value) {
                session.detach().await;
                return Err(error);
            }
            Some(options)
        } else {
            None
        };
        choices.sort_by_key(|(id, _)| match id.as_str() {
            "model" => 0,
            "mode" | "permissions" | "approvalPolicy" | "sandbox" => 1,
            _ => 2,
        });
        let mut restored = None;
        let mut stale = Vec::new();
        for (id, value) in choices {
            let apply = || {
                core.user_agent_call_on(&registry, &summary.agent_id, || {
                    session.set_option(&id, &value)
                })
            };
            let mut applied = apply().await;
            if applied.is_err()
                && session
                    .current_options()
                    .is_some_and(|options| offers_choice(&options, &id, &value))
            {
                applied = apply().await;
            }
            match applied {
                Ok(options) => restored = Some(options),
                Err(error) => {
                    core.home.log(&format!(
                        "Skipping unavailable saved option {id}={value} on {}: {error}",
                        summary.id
                    ));
                    stale.push((id, value));
                }
            }
        }
        if !stale.is_empty() {
            let note = stale
                .iter()
                .map(|(id, value)| format!("{id}={value}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut state = self.state.lock().unwrap();
            let event = state.coded_notice(
                NoticeLevel::Info,
                format!("Skipped unavailable saved options on resume: {note}"),
                "optionsSkipped",
                json!({ "options": note }),
            );
            state.emit(&core, event);
        }
        let vouched = restored
            .clone()
            .or_else(|| session.current_options())
            .filter(|options| {
                chosen
                    .iter()
                    .any(|(id, value)| shows_model(options, id, value))
            });
        if let Some(options) = restored {
            let _ = sink.send(SessionEvent::Options(options));
        }
        drop(sink);
        let previous = {
            let mut state = self.state.lock().unwrap();
            let previous = state.session.replace(session.clone());
            state.awaiting_title_write = false;
            if let Some(previous) = &previous {
                state.generation += 1;
                state.forget_steering(&core);
                self.persist_log(&core, &summary.id, previous);
            }
            state.unapplied_choices = stale;
            state.initial_options = None;
            let generation = state.generation;
            state.vouched_options = vouched.map(|options| (generation, options));
            let current = session.current_options();
            state.widened = current.is_some_and(|current| {
                let choosing = change.map(|(id, _)| id);
                let Some(widened) = widened_permission(&state.options, &current, choosing) else {
                    return false;
                };
                let notice = state.widened_notice(&widened);
                state.emit(&core, notice);
                state.set_options(&current);
                state.emit(&core, ThreadEvent::Options { options: current });
                true
            });
            if let Some(options) = requested_options {
                state.set_options(&options);
                state.emit(&core, ThreadEvent::Options { options });
            }
            state.summary.live = true;
            state.last_activity = Instant::now();
            state.raw_saved_at = None;
            state.changed(&core);
            self.listen(state.generation, events);
            previous
        };
        self.remember_options(&core);
        if let Some(previous) = previous {
            previous.detach().await;
        }
        Ok(session)
    }

    /// Attaches the session a message is for. Refused once when the agent came back with looser
    /// permissions than the user saw while writing it; the thread shows them from then on.
    async fn attach_to_send(self: &Arc<Self>) -> Result<Arc<dyn Session>> {
        let live = self.state.lock().unwrap().session.is_some();
        let session = self.attach(None).await?;
        if !live && self.state.lock().unwrap().widened {
            return Err(AgentError::new(
                ErrorCode::PermissionsWidened,
                "The agent came back with looser permissions than shown, so the message was not sent",
            ));
        }
        Ok(session)
    }

    pub(crate) async fn resume(self: &Arc<Self>) -> Result<()> {
        let _operation = self.operations.lock().await;
        if self.core().overlay(self.summary()).archived {
            return Err(bad_request("Unarchive the thread before resuming it"));
        }
        self.attach(None).await?;
        Ok(())
    }

    pub(crate) async fn confirm_send(&self, key: &(String, String)) -> bool {
        let _operation = self.operations.lock().await;
        self.state.lock().unwrap().accepted_sends.contains(key)
    }

    pub(crate) async fn send(
        self: &Arc<Self>,
        content: Vec<ContentBlock>,
        attempt: Option<(String, String)>,
        gate: SendGate,
    ) -> Result<bool> {
        let _operation = gate
            .unless_cancelled(async { Ok(self.operations.lock().await) })
            .await?;
        if attempt
            .as_ref()
            .is_some_and(|key| self.state.lock().unwrap().accepted_sends.contains(key))
        {
            return Ok(false);
        }
        let core = self.core();
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        let steer = core
            .agent_info(&agent_id)
            .await?
            .capabilities
            .mid_turn_input;
        let held = {
            let state = self.state.lock().unwrap();
            state.queue_held && !state.queue.is_empty()
        };
        if held {
            gate.unless_cancelled(self.attach_to_send()).await?;
        }
        {
            let mut state = self.state.lock().unwrap();
            let awaiting_input = !state.pending.is_empty();
            let queue = state.session.as_ref().is_some_and(|session| {
                !state.queue.is_empty()
                    || ((state.active() || awaiting_input)
                        && !session.works_unasked()
                        && !(steer && session.can_send_during_turn(&content, awaiting_input)))
            });
            if queue {
                if state.queue.len() >= 32 {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "Thread input queue is full",
                    ));
                }
                gate.commit()?;
                state.queue_seq += 1;
                let id = format!("q:{}", state.queue_seq);
                state.queue.push_back(QueuedMessage { id, content });
                state.queue_held = false;
                state.record_send(attempt);
                state.queue_changed(&core);
                if !state.active() {
                    let thread = self.clone();
                    tokio::spawn(async move { thread.send_queued().await });
                }
                return Ok(true);
            }
        }
        let session = gate.unless_cancelled(self.attach_to_send()).await?;
        gate.commit()?;
        let id = self.state.lock().unwrap().summary.id.clone();
        core.note_branch_message(&id, &content);
        self.send_now(&core, session, content).await?;
        self.state.lock().unwrap().record_send(attempt);
        Ok(true)
    }

    async fn send_now(
        &self,
        core: &Core,
        session: Arc<dyn Session>,
        content: Vec<ContentBlock>,
    ) -> Result<()> {
        let (generation, was_active) = {
            let mut state = self.state.lock().unwrap();
            state.last_activity = Instant::now();
            let was_active = state.active() && !session.works_unasked();
            state.interrupted = false;
            if !was_active {
                state.turn_run = Some(shown_run(&state.options));
                state.unanswered = Some(content.clone());
            }
            state.status = ThreadStatus::Running;
            state.update_status();
            state.changed(core);
            (state.generation, was_active)
        };
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        if let Err(error) = core
            .user_agent_call(&agent_id, || session.send(content.clone()))
            .await
        {
            let agent_id = {
                let mut state = self.state.lock().unwrap();
                if generation == state.generation {
                    let status_before = state.status;
                    if !was_active && state.status == ThreadStatus::Running {
                        state.status = ThreadStatus::Error;
                    }
                    let notice = state.notice(error.message.clone());
                    state.emit(core, notice);
                    state.update_live_status(status_before);
                    state.changed(core);
                }
                state.summary.agent_id.clone()
            };
            return core.auth_result(&agent_id, Err(error)).await;
        }
        Ok(())
    }

    fn ready_to_send(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.session.is_some() && !state.active() && !state.queue.is_empty() && !state.queue_held
    }

    async fn send_queued(&self) {
        let _operation = self.operations.lock().await;
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let (session, queued) = {
            let mut state = self.state.lock().unwrap();
            if state.active() || state.queue_held {
                return;
            }
            let Some(session) = state.session.clone() else {
                return;
            };
            let Some(queued) = state.queue.pop_front() else {
                return;
            };
            state.queue_changed(&core);
            (session, queued)
        };
        if let Err(error) = self.send_now(&core, session, queued.content.clone()).await {
            let mut state = self.state.lock().unwrap();
            if error.code == ErrorCode::AuthRequired {
                state.await_sign_in();
            }
            state.queue.push_front(queued);
            state.queue_held = true;
            state.queue_changed(&core);
        }
    }

    /// Sends the messages a restart or an ended session left waiting.
    pub(crate) async fn resume_queue(self: &Arc<Self>) -> Result<()> {
        {
            let _operation = self.operations.lock().await;
            if self.state.lock().unwrap().queue.is_empty() {
                return Ok(());
            }
            self.attach_to_send().await?;
            self.state.lock().unwrap().queue_held = false;
        }
        self.send_queued().await;
        Ok(())
    }

    /// The agent is signed in again: what it refused for that goes out, once.
    pub(crate) fn signed_in(self: &Arc<Self>, agent_id: &str) {
        {
            let mut state = self.state.lock().unwrap();
            if state.summary.agent_id != agent_id || state.sign_in != SignInWait::Waiting {
                return;
            }
            state.sign_in = SignInWait::Resent;
        }
        let thread = self.clone();
        tokio::spawn(async move {
            if let Err(error) = thread.resume_queue().await {
                thread.core().home.log(&format!(
                    "Could not send what waited for a sign-in: {}",
                    error.message
                ));
            }
        });
    }

    pub(crate) fn cancel_queued(&self, queue_id: &str) -> Option<QueuedMessage> {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        let index = state.queue.iter().position(|entry| entry.id == queue_id)?;
        let cancelled = state.queue.remove(index)?;
        state.queue_changed(&core);
        Some(cancelled)
    }

    pub(crate) async fn interrupt(&self) -> Result<()> {
        let _operation = self.operations.lock().await;
        let core = self.core();
        let session = {
            let mut state = self.state.lock().unwrap();
            if !state.queue.is_empty() {
                state.queue.clear();
                state.queue_changed(&core);
            }
            state.session.clone()
        };
        if let Some(session) = session {
            session.interrupt().await?;
        }
        Ok(())
    }

    pub(crate) async fn set_option(
        self: &Arc<Self>,
        params: ThreadSetOptionParams,
    ) -> Result<OptionsResult> {
        let _operation = self.operations.lock().await;
        let core = self.core();
        let (agent_id, live) = {
            let state = self.state.lock().unwrap();
            (state.summary.agent_id.clone(), state.session.is_some())
        };
        let registry = core.registry();
        let agent = registry.get(&agent_id)?;
        if !agent.resume_option_requires_detach(&params.option_id)
            && (live || !agent.resume_option_at_launch(&params.option_id))
        {
            let session = self.attach(None).await?;
            let (generation, revision) = {
                let mut state = self.state.lock().unwrap();
                state.choosing = true;
                (state.generation, state.options_revision)
            };
            let result = core
                .user_agent_call_on(&registry, &agent_id, || {
                    session.set_option(&params.option_id, &params.value)
                })
                .await;
            self.state.lock().unwrap().choosing = false;
            match result {
                Ok(options) => {
                    let returned = {
                        let _write = self.options_write.lock().unwrap();
                        Self::save_option(
                            &core,
                            &params.thread_id,
                            &params.option_id,
                            &params.value,
                        )?;
                        let mut state = self.state.lock().unwrap();
                        state
                            .unapplied_choices
                            .retain(|(id, _)| id != &params.option_id);
                        if state.generation != generation || state.session.is_none() {
                            return Ok(OptionsResult {
                                options: state.options.clone(),
                            });
                        }
                        let concurrent_update =
                            state.options_revision != revision && state.options != options;
                        let effective = if concurrent_update {
                            state.options.clone()
                        } else {
                            options
                        };
                        if shows_model(&effective, &params.option_id, &params.value) {
                            state.vouched_options = Some((generation, effective.clone()));
                        }
                        if !concurrent_update {
                            let changed = state.options != effective;
                            state.set_options(&effective);
                            state.last_activity = Instant::now();
                            if changed {
                                state.emit(
                                    &core,
                                    ThreadEvent::Options {
                                        options: effective.clone(),
                                    },
                                );
                            }
                        }
                        effective
                    };
                    self.remember_options(&core);
                    return Ok(OptionsResult { options: returned });
                }
                Err(error) if agent.retry_option_on_resume(&params.option_id, &error) => {}
                Err(error) => return Err(error),
            }
        }
        self.attach(Some(&params)).await?;
        let options = self.state.lock().unwrap().options.clone();
        Ok(OptionsResult { options })
    }

    /// Applies what a confirmed turn settles beyond the thread's own options: saved choices its
    /// session could not apply and does not offer are forgotten, and the options it started with
    /// are cached for its agent. Then the options it vouched for are remembered. Unapplied
    /// choices are taken under `options_write`, so a choice the user saves again meanwhile stays.
    fn turn_confirmed(&self, core: &Core, generation: u64, initial: Option<StartingOptions>) {
        {
            let _write = self.options_write.lock().unwrap();
            let (id, forget) = {
                let mut state = self.state.lock().unwrap();
                let confirmed = state
                    .vouched_options
                    .as_ref()
                    .filter(|(vouched, _)| *vouched == generation && state.generation == generation)
                    .map(|(_, options)| options.clone());
                let mut forget = Vec::new();
                if let Some(options) = confirmed {
                    forget = std::mem::take(&mut state.unapplied_choices);
                    forget.retain(|(id, value)| !offers_choice(&options, id, value));
                }
                (state.summary.id.clone(), forget)
            };
            if !forget.is_empty() {
                let forgotten = core.home.change_state(|state| {
                    if let Some(overlay) = state.threads.get_mut(&id) {
                        for (key, value) in &forget {
                            if overlay.options.get(key) == Some(value) {
                                overlay.options.remove(key);
                            }
                        }
                    }
                });
                if let Err(error) = forgotten {
                    core.home.log(&format!(
                        "Could not forget unavailable choices of {id}: {error}"
                    ));
                }
            }
            if let Some((key, options)) = initial {
                if let Err(error) = core
                    .home
                    .change_state(|state| crate::service::cache_options(state, key, options))
                {
                    core.home
                        .log(&format!("Could not cache new session options: {error}"));
                }
            }
        }
        self.remember_options(core);
    }

    /// Keeps the options a live session last reported, so this thread shows them again after the
    /// agent is released or Verre restarts. Options that offer fewer than the thread showed
    /// before are held back until vouched for; if the session ends first, the thread shows and
    /// remembers the earlier ones again. Writers take `options_write` before reading the state,
    /// so the last writer always stores the newest report.
    fn remember_options(&self, core: &Core) {
        let _write = self.options_write.lock().unwrap();
        let (summary, options, generation, before, vouched) = {
            let state = self.state.lock().unwrap();
            if !state.options_live || !state.options_dirty {
                return;
            }
            let vouched = state
                .vouched_options
                .as_ref()
                .is_some_and(|(generation, options)| {
                    *options == state.options
                        && (*generation == state.generation || state.session.is_none())
                });
            let held = state
                .options_before
                .as_ref()
                .is_some_and(|before| offers_fewer(&state.options, before));
            if held && !vouched && state.session.is_some() {
                return;
            }
            (
                state.summary.clone(),
                state.options.clone(),
                state.generation,
                state.options_before.clone(),
                vouched,
            )
        };
        let mut remembered = options;
        if !vouched {
            let before = before.unwrap_or_else(|| core.cached_thread_options(&summary).0.options);
            if offers_fewer(&remembered, &before) {
                let mut state = self.state.lock().unwrap();
                if state.generation != generation || state.options != remembered {
                    return;
                }
                if state.session.is_some() {
                    state.options_before = Some(before);
                    return;
                }
                remembered = shown_again(before, &remembered);
                verre_agent_api::normalize_option_danger(&mut remembered);
                state.options.clone_from(&remembered);
                let options = remembered.clone();
                state.emit(core, ThreadEvent::Options { options });
            }
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.options == remembered {
                state.options_dirty = false;
                state.options_before = None;
            }
        }
        if let Err(error) = core.store.set_thread_options(&summary.id, &remembered) {
            self.state.lock().unwrap().options_dirty = true;
            core.home.log(&format!(
                "Could not remember options of {}: {error}",
                summary.id
            ));
        }
    }

    fn save_option(core: &Core, thread_id: &str, id: &str, value: &str) -> Result<()> {
        core.home.change_state(|state| {
            let options = &mut state
                .threads
                .entry(thread_id.to_owned())
                .or_default()
                .options;
            remove_incompatible_option(thread_id, options, id);
            options.insert(id.to_owned(), value.to_owned());
        })
    }

    pub(crate) async fn respond(self: &Arc<Self>, params: ThreadRespondParams) -> Result<()> {
        if params.resolution == RequestResolution::TimedOut {
            return Err(bad_request("Only the host can time out a request"));
        }
        if let Some(index) = self.take_question(&params.request_id) {
            let thread = self.clone();
            // A client that disconnects meanwhile must not leave the question claimed.
            return tokio::spawn(async move { thread.answer_question(index, params).await })
                .await
                .map_err(internal)?;
        }
        self.respond_pending(params, false).await
    }

    async fn respond_pending(
        self: &Arc<Self>,
        params: ThreadRespondParams,
        by_host: bool,
    ) -> Result<()> {
        let _operation = self.operations.lock().await;
        let (session, generation) = {
            let mut state = self.state.lock().unwrap();
            if by_host {
                let Some((deadline, timer)) = state.auto_replies.get(&params.request_id) else {
                    return Ok(());
                };
                let core = self.core();
                let wanted = core.auto_allow(&state.summary.id)
                    || (deadline.is_some() && core.auto_deny(&state.summary.id));
                if timer.id() != tokio::task::id() || !wanted {
                    return Ok(());
                }
                state.auto_replies.remove(&params.request_id);
            }
            let Some(&index) = state.pending.get(&params.request_id) else {
                return Err(not_found("Request is no longer pending"));
            };
            if !by_host {
                state.set_auto_allowed(index, false);
            }
            (
                state
                    .session
                    .clone()
                    .ok_or_else(|| bad_request("Thread is not attached"))?,
                state.generation,
            )
        };
        let result = session
            .respond(&params.request_id, params.resolution.clone())
            .await;
        let core = self.core();
        if let Err(error) = result {
            if by_host {
                let mut state = self.state.lock().unwrap();
                if state.generation == generation
                    && !state.auto_replies.contains_key(&params.request_id)
                {
                    if let Some(&index) = state.pending.get(&params.request_id) {
                        let verb = if state.auto_allowed(index) {
                            "allow"
                        } else {
                            "decline"
                        };
                        state.set_auto_allowed(index, false);
                        state.set_deadline(&core, index, None);
                        let notice =
                            state.notice(format!("Could not {verb} the tool request: {error}"));
                        state.emit(&core, notice);
                        state.update_status();
                        state.changed(&core);
                    }
                }
            }
            return Err(error);
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.generation == generation {
                if let Some(event) = state.resolve(&params.request_id, params.resolution) {
                    state.emit(&core, event);
                    state.update_status();
                    state.changed(&core);
                }
            }
        }
        if self.ready_to_send() {
            let thread = self.clone();
            tokio::spawn(async move { thread.send_queued().await });
        }
        Ok(())
    }

    /// Claims an open question, so nothing else settles it while its answer is on its way.
    fn take_question(&self, id: &str) -> Option<usize> {
        self.state.lock().unwrap().questions.remove(id)
    }

    /// Sends the answer to a question the agent did not wait on as the user's next message.
    async fn answer_question(
        self: &Arc<Self>,
        index: usize,
        params: ThreadRespondParams,
    ) -> Result<()> {
        let core = self.core();
        let ThreadRespondParams {
            thread_id,
            request_id,
            resolution,
        } = params;
        let content = {
            let mut state = self.state.lock().unwrap();
            let content = match (&state.items[index].kind, &resolution) {
                (_, RequestResolution::Cancelled) => Ok(None),
                (
                    ItemKind::Request(InteractionRequest {
                        body: RequestBody::Questions { questions },
                        ..
                    }),
                    RequestResolution::Answered { answers },
                ) => answer_text(questions, answers)
                    .map(|text| Some(vec![ContentBlock::Text { text }])),
                _ => Err(bad_request("Resolution does not match the question")),
            };
            if let Ok(Some(content)) = &content {
                state.sent_answers.push(content.clone());
            }
            content
        };
        let sent = match content {
            Ok(Some(content)) => {
                let sent = self.send(content.clone(), None, SendGate::default()).await;
                if sent.is_err() {
                    let mut state = self.state.lock().unwrap();
                    state.sent_answers.retain(|answer| *answer != content);
                }
                sent.map(|_| core.wake_archived_thread(&thread_id))
            }
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        let mut state = self.state.lock().unwrap();
        // The timeline may have been rebuilt from history without the question meanwhile.
        if state.items.get(index).is_some_and(|item| {
            matches!(&item.kind, ItemKind::Request(request) if request.request_id == request_id)
        }) {
            state.questions.insert(request_id.clone(), index);
        }
        if sent.is_ok() {
            if let Some(event) = state.resolve(&request_id, resolution) {
                state.emit(&core, event);
            }
        }
        state.update_status();
        state.changed_without_bump(&core);
        sent
    }

    pub(crate) fn mark_claude_history(
        &self,
        listed: &ThreadSummary,
        hint: Option<&str>,
        mark: &str,
    ) -> Result<crate::storage::Changes> {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        if state.session.is_none() {
            return core
                .store
                .mark(listed, hint, mark, &core.overlay(listed.clone()).title);
        }
        // A live rename can arrive before the corresponding JSONL row.
        let mut live = state.summary.clone();
        if live.title == listed.title {
            state.awaiting_title_write = false;
        } else if !state.awaiting_title_write {
            live.title.clone_from(&listed.title);
        }
        let thread = core.overlay(live.clone());
        let changes = core.store.mark(&live, hint, mark, &thread.title)?;
        if state.summary.title != live.title {
            state.summary.title = live.title;
            state.emit(&core, ThreadEvent::Summary { thread });
        }
        Ok(changes)
    }

    pub(crate) fn set_native_title(&self, title: String) {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        if state.summary.title == title {
            return;
        }
        state.summary.title = title;
        state.summary.internal = crate::storage::classified(&state.summary);
        if state.session.is_some() && state.summary.agent_id == "claude" {
            state.awaiting_title_write = true;
            state.changed_without_bump(&core);
        } else {
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
        }
    }

    pub(crate) fn overlay_changed(self: &Arc<Self>) -> ThreadSummary {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        let thread = core.overlay(state.summary.clone());
        for (id, index) in state.pending.clone() {
            let ItemKind::Request(request) = &state.items[index].kind else {
                continue;
            };
            let reply = AutoReply::to(request, thread.auto_allow, thread.auto_deny);
            let wanted = reply.as_ref().map(AutoReply::allows);
            let allowing = request.auto_allowed;
            let current = if allowing {
                Some(true)
            } else {
                state.auto_replies.contains_key(&id).then_some(false)
            };
            if wanted == current {
                continue;
            }
            let native = !request.can_auto_deny;
            let expires_at = request.expires_at;
            state.cancel_auto_reply(&id);
            let deadline =
                reply.and_then(|reply| state.schedule_auto_reply(self, &core, &id, reply));
            state.set_auto_allowed(index, wanted == Some(true));
            state.set_deadline(&core, index, if native { expires_at } else { deadline });
        }
        state.update_status();
        let thread = core.overlay(state.summary.clone());
        state.emit(
            &core,
            ThreadEvent::Summary {
                thread: thread.clone(),
            },
        );
        core.publish(ServerEvent::ThreadsUpserted {
            threads: vec![thread.clone()],
        });
        thread
    }

    /// Says why the work of a thread is about to end with its agent's process.
    pub(crate) fn note_settings_stop(&self, core: &Core, agents: &BTreeSet<String>) {
        let mut state = self.state.lock().unwrap();
        if !agents.contains(&state.summary.agent_id) || !state.works() {
            return;
        }
        let notice = state.coded_notice(
            NoticeLevel::Warning,
            "Stopped because this agent's settings were changed.".into(),
            "settingsStopped",
            json!({}),
        );
        state.emit(core, notice);
    }

    pub(crate) fn acknowledge_failure(&self, failure_id: &str) -> ThreadSummary {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        if state.summary.status == ThreadStatus::Error
            && state.summary.unseen_failure_id.as_deref() == Some(failure_id)
        {
            state.summary.unseen_failure_id = None;
            state.changed_without_bump(&core);
        }
        core.overlay(state.summary.clone())
    }

    pub(crate) async fn detach(&self, force: bool) -> Result<()> {
        let _operation = self.operations.lock().await;
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        self.release(Release::Detach { force }).await?;
        let core = self.core();
        core.registry()
            .release_requested(&agent_id, || core.sessions.has_live(&agent_id))
            .await;
        Ok(())
    }

    pub(crate) async fn rollback(&self, params: &ThreadRollbackParams) -> Result<ThreadOpenResult> {
        let _operation = self.operations.lock().await;
        let summary = self.state.lock().unwrap().editable_history()?;
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let registry = core.registry();
        let agent = registry.get(&summary.agent_id)?;
        if !agent.history_edit_capabilities().rollback_conversation {
            return Err(bad_request("Agent does not support conversation rollback"));
        }
        let _history_guard = core.history_edits.write().await;
        self.release(Release::Edit(params)).await?;
        let last_seen_native_id = {
            let state = self.state.lock().unwrap();
            state.check_rollback(params)?;
            state
                .native_user_ids
                .get(&params.last_seen_user_message_id)
                .map_or(params.last_seen_user_message_id.as_str(), String::as_str)
                .to_owned()
        };
        core.user_agent_call_on(&registry, &summary.agent_id, || {
            agent.rollback_conversation(
                &summary.native_id,
                summary.cwd.as_deref().map(Path::new),
                &params.before_turn_id,
                &last_seen_native_id,
            )
        })
        .await?;
        if let Err(error) = core.home.change_state(|state| {
            state
                .threads
                .entry(summary.id.clone())
                .or_default()
                .history_rolled_back = true;
        }) {
            core.home.log(&format!(
                "Could not record history rollback for {}: {error}",
                summary.id
            ));
        }
        self.reload_after_rollback(&summary).await?;
        Ok(self.snapshot(None, Bodies::All))
    }

    async fn retry_history_reload(&self) -> Result<()> {
        let _operation = self.operations.lock().await;
        let summary = {
            let state = self.state.lock().unwrap();
            if !state.history_reload_needed {
                return Ok(());
            }
            state.summary.clone()
        };
        let core = self.core();
        let _history_guard = core.history_edits.write().await;
        self.reload_after_rollback(&summary).await
    }

    async fn reload_after_rollback(&self, summary: &ThreadSummary) -> Result<()> {
        let core = self.core();
        let registry = core.registry();
        let transcript = core
            .user_agent_call_on(&registry, &summary.agent_id, || async {
                let agent = registry.get(&summary.agent_id)?;
                core.read_authoritative_history_items(&agent, summary).await
            })
            .await;
        let mut state = self.state.lock().unwrap();
        if transcript.is_ok() || !state.history_reload_needed {
            state.clear_items();
            let error = match transcript {
                Ok(transcript) => {
                    for draft in transcript.items {
                        state.item(draft);
                    }
                    state.merge_history_usage(transcript.usage);
                    None
                }
                Err(error) => Some(error),
            };
            state.history_reload_needed = error.is_some();
            state.update_status();
            state.index_dirty = true;
            state.summary.updated_at = state.summary.updated_at.max(now());
            state.events.clear();
            state.seq += 1;
            core.thread_changed(state.summary.clone());
            core.publish(ServerEvent::AppResync {});
            return error.map_or(Ok(()), Err).map_err(rollback_reload_error);
        }
        transcript.map(|_| ()).map_err(rollback_reload_error)
    }

    /// Runs beside the conversation, so it holds no operation lock while the agent answers.
    pub(crate) async fn side_question(self: &Arc<Self>, question: &str) -> Result<String> {
        let core = self.core();
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        let capabilities = core.agent_info(&agent_id).await?.capabilities;
        if !capabilities.side_question {
            return Err(bad_request("Agent does not support side questions"));
        }
        let session = {
            let _operation = self.operations.lock().await;
            if self.state.lock().unwrap().side_question_pending {
                return Err(AgentError::new(
                    ErrorCode::Busy,
                    "A side question is already in progress",
                ));
            }
            let session = self.attach(None).await?;
            self.state.lock().unwrap().side_question_pending = true;
            session
        };
        let _pending = SideQuestion(self);
        let earlier = if capabilities.side_question_history {
            self.state.lock().unwrap().side_answers.clone()
        } else {
            Vec::new()
        };
        let registry = core.registry();
        let answer = core
            .user_agent_call_on(&registry, &agent_id, || {
                session.side_question(question, &earlier)
            })
            .await?;
        let id = crate::home::secret(8)?;
        self.change_side_answers(&core, |answers| {
            answers.push(SideAnswer {
                id,
                ts: now(),
                question: question.to_owned(),
                answer: answer.clone(),
            });
            let mut bytes = 0;
            let kept = answers
                .iter()
                .rev()
                .take(RETAINED_SIDE_ANSWERS)
                .take_while(|side| {
                    bytes += side.question.len() + side.answer.len();
                    bytes <= SIDE_ANSWER_BYTES
                })
                .count();
            answers.drain(..answers.len() - kept.max(1));
        });
        Ok(answer)
    }

    pub(crate) fn clear_side_answers(&self) {
        self.change_side_answers(&self.core(), Vec::clear);
    }

    fn change_side_answers(&self, core: &Core, change: impl FnOnce(&mut Vec<SideAnswer>)) {
        let _write = self.side_answers_write.lock().unwrap();
        let (id, answers) = {
            let mut state = self.state.lock().unwrap();
            change(&mut state.side_answers);
            let answers = state.side_answers.clone();
            state.emit(
                core,
                ThreadEvent::SideAnswers {
                    answers: answers.clone(),
                },
            );
            (state.summary.id.clone(), answers)
        };
        // A thread deleted while its agent was answering keeps no record.
        let known = core
            .sessions
            .get(&id)
            .is_some_and(|thread| std::ptr::eq(thread.as_ref(), self));
        if !known {
            return;
        }
        if let Err(error) = core.home.write_side_answers(&id, &answers) {
            core.home
                .log(&format!("Could not save side answers of {id}: {error}"));
        }
    }

    pub(crate) async fn rewind_files(
        self: &Arc<Self>,
        user_message_id: &str,
        dry_run: bool,
    ) -> Result<RewindFilesResult> {
        let _operation = self.operations.lock().await;
        let summary = self.state.lock().unwrap().editable_history()?;
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let registry = core.registry();
        let capabilities = registry.get(&summary.agent_id)?.history_edit_capabilities();
        if dry_run && !capabilities.preview_rewind_files {
            return Err(bad_request("Agent does not support file rewind previews"));
        }
        if !dry_run && !capabilities.rewind_files {
            return Err(bad_request("Agent does not support file rewind"));
        }
        let session = self.attach(None).await?;
        let _guard = registry.enter(&summary.agent_id, true).await?;
        session.rewind_files(user_message_id, dry_run).await
    }

    pub(crate) fn background_processes(&self) -> usize {
        let session = self.state.lock().unwrap().session.clone();
        session.map_or(0, |session| session.background_processes())
    }

    async fn release(&self, reason: Release<'_>) -> Result<()> {
        let core = self.core();
        let idle = match reason {
            Release::Idle(duration) => Some(duration),
            Release::Restart { .. } => Some(Duration::ZERO),
            _ => None,
        };
        let agent_id = {
            let state = self.state.lock().unwrap();
            if state.session.is_none() {
                return Ok(());
            }
            if idle.is_some_and(|idle| !state.can_release_idle(idle)) {
                return Ok(());
            }
            state.summary.agent_id.clone()
        };
        let registry = core.registry();
        let _guard = if registry.get(&agent_id).is_ok() {
            registry.enter(&agent_id, false).await.ok()
        } else {
            None
        };
        let background = self.background_processes();
        let (session, id) = {
            let mut state = self.state.lock().unwrap();
            if let Release::Edit(params) = reason {
                state.check_rollback(params)?;
            }
            if background > 0 {
                match reason {
                    Release::Idle(_) => return Ok(()),
                    Release::Shutdown
                    | Release::Detach { force: true }
                    | Release::Restart {
                        allow_background: true,
                    } => {}
                    Release::Edit(params) if params.allow_background_release == Some(true) => {}
                    _ => {
                        return Err(AgentError::new(
                            ErrorCode::BackgroundWork,
                            format!("{background} background process(es) in this agent runtime are still running"),
                        ));
                    }
                }
            }
            if !matches!(reason, Release::Shutdown) && !state.pending.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::Busy,
                    "Thread has unanswered requests",
                ));
            }
            if idle.is_some_and(|idle| !state.can_release_idle(idle)) {
                return Ok(());
            }
            // Releasing a session the agent cannot resume ends the conversation, so only the
            // user may do it.
            if matches!(reason, Release::Idle(_))
                && !state
                    .session
                    .as_ref()
                    .is_some_and(|session| session.resumable())
            {
                return Ok(());
            }
            let Some(session) = state.session.take() else {
                return Ok(());
            };
            state.send_held_tools(&core);
            let interrupted = matches!(reason, Release::Shutdown) && state.active();
            state.generation += 1;
            state.queue_held = true;
            state.forget_steering(&core);
            state.cancel_pending(&core, |_| true);
            for event in state.stop_unfinished() {
                state.emit(&core, event);
            }
            state.summary.live = false;
            state.summary.resumable &= session.resumable();
            state.status = ThreadStatus::Idle;
            state.update_status();
            if matches!(reason, Release::Detach { .. }) {
                core.end_auto_allow(&state.summary.id);
            }
            state.changed_without_bump(&core);
            if interrupted {
                core.keep_interrupted(&state.summary.id);
            }
            (session, state.summary.id.clone())
        };
        self.remember_options(&core);
        let reason = match reason {
            Release::Shutdown => "shutdown",
            Release::Edit(_) => "history edit",
            Release::Restart { .. } => "option change",
            Release::Idle(_) => "idle",
            Release::Detach { .. } => "user detach",
        };
        core.home.log(&format!(
            "Released {id} ({reason}); {background} background process(es) were running"
        ));
        session.detach().await;
        self.persist_log(&core, &id, &session);
        registry.request_release(&agent_id);
        Ok(())
    }

    async fn maintain(&self, idle: Option<Duration>) {
        let Ok(_operation) = self.operations.try_lock() else {
            return;
        };
        if let Some(idle) = idle {
            let _ = self.release(Release::Idle(idle)).await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(session) = &state.session {
            if state
                .raw_saved_at
                .is_none_or(|saved| saved < state.last_activity)
            {
                self.persist_log(&self.core(), &state.summary.id, session);
                state.raw_saved_at = Some(Instant::now());
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        let _operation = self.operations.lock().await;
        let _ = self.release(Release::Shutdown).await;
    }

    pub(crate) fn quiet_for(&self, idle: Duration) -> bool {
        self.background_processes() == 0 && self.state.lock().unwrap().can_release_idle(idle)
    }

    pub(crate) fn raw(&self, params: ThreadRawParams) -> Result<ThreadRawResult> {
        let state = self.state.lock().unwrap();
        let core = self.core();
        let mut entries = if let Some(session) = &state.session {
            let entries = session.wire_log().snapshot();
            core.home.write_raw(&params.thread_id, &entries)?;
            entries
        } else {
            core.home.read_raw(&params.thread_id)?
        };
        let prefix = raw_prefix_len(&entries);
        let limit = page_limit(params.limit, 500, 5000).max(prefix);
        entries.drain(prefix..prefix.max(entries.len().saturating_sub(limit - prefix)));
        Ok(ThreadRawResult { entries })
    }

    fn persist_log(&self, core: &Core, id: &str, session: &Arc<dyn Session>) {
        if let Err(error) = core.home.write_raw(id, &session.wire_log().snapshot()) {
            core.home.log(&format!("Wire log write failed: {error}"));
        }
    }
}

fn raw_prefix_len(entries: &[RawEntry]) -> usize {
    if !entries
        .first()
        .is_some_and(|entry| entry.direction == RawDirection::Spawn)
    {
        return 0;
    }
    let mut prefix = 1;
    let mut initialize = None;
    for entry in entries.iter().skip(1).take(3) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&entry.text) else {
            break;
        };
        match value["method"].as_str() {
            Some("initialize") => initialize = value.get("id").cloned(),
            Some("initialized") => {}
            None if initialize.as_ref().is_some_and(|id| id == &value["id"]) => {}
            _ => break,
        }
        prefix += 1;
    }
    prefix
}

fn shown_run(options: &[ConfigOption]) -> TurnRun {
    let shown = |category| {
        options
            .iter()
            .find(|option| option.category == category)
            .map(|option| option.current_value.clone())
            .filter(|value| !value.is_empty() && value != "default")
    };
    TurnRun {
        model: shown(ConfigCategory::Model),
        effort: shown(ConfigCategory::ThoughtLevel),
        thinking_ms: None,
    }
}

impl Timeline {
    fn confirm_turn_end(&mut self, id: String) -> bool {
        self.by_id.get(&id).is_some_and(|&index| {
            matches!(
                self.items[index].kind,
                ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn | StopReason::MaxTokens | StopReason::Refusal,
                    ..
                }
            )
        }) && self.confirmed_turn_ends.insert(id)
    }

    fn settle_tool(
        &mut self,
        call_id: &str,
        status: ToolStatus,
        exit_code: Option<i32>,
    ) -> Option<ThreadEvent> {
        let item = self.items.iter().rfind(|item| {
            matches!(&item.kind, ItemKind::ToolCall(tool)
            if tool.call_id == call_id && tool.status == ToolStatus::InProgress)
        })?;
        let ItemKind::ToolCall(mut tool) = item.kind.clone() else {
            return None;
        };
        tool.status = status;
        if let Some(code) = exit_code {
            for block in &mut tool.content {
                if let ToolContent::Terminal { exit_code, .. } = block {
                    *exit_code = Some(code);
                }
            }
        }
        let draft = ItemDraft {
            id: item.id.clone(),
            ts: item.ts,
            turn_id: item.turn_id.clone(),
            kind: ItemKind::ToolCall(tool),
        };
        self.index_dirty = true;
        Some(self.item(draft))
    }

    fn new(summary: ThreadSummary) -> Self {
        Self {
            status: summary.status,
            summary,
            awaiting_title_write: false,
            session: None,
            generation: 0,
            last_activity: Instant::now(),
            last_access: Instant::now(),
            raw_saved_at: None,
            unviewed: None,
            from_disk: false,
            pending: HashMap::new(),
            auto_replies: HashMap::new(),
            questions: HashMap::new(),
            sent_answers: Vec::new(),
            queue: VecDeque::new(),
            steering: Vec::new(),
            queue_held: false,
            unanswered: None,
            sign_in: SignInWait::No,
            queue_seq: 0,
            interrupted: false,
            accepted_sends: VecDeque::new(),
            options: Vec::new(),
            choosing: false,
            widened: false,
            commands: Vec::new(),
            usage: ThreadUsage::default(),
            items: Vec::new(),
            by_id: HashMap::new(),
            seq: 0,
            events: VecDeque::new(),
            children: HashMap::new(),
            native_children: HashMap::new(),
            native_user_ids: HashMap::new(),
            confirmed_turn_ends: HashSet::new(),
            turn_run: None,
            index_dirty: false,
            history_part: None,
            options_live: false,
            options_revision: 0,
            options_dirty: false,
            options_before: None,
            vouched_options: None,
            unapplied_choices: Vec::new(),
            initial_options: None,
            history_reload_needed: false,
            side_question_pending: false,
            side_answers: Vec::new(),
            session_items: false,
            tool_updates: HashMap::new(),
        }
    }

    /// Whether reading the history again gives back everything this thread holds, without
    /// starting an agent. Delivery receipts, what a session streamed and state not yet saved exist
    /// only here.
    fn replaceable(&self) -> bool {
        self.from_disk
            && self.generation == 0
            && self.accepted_sends.is_empty()
            && !self.side_question_pending
            && !self.history_reload_needed
            && !self.index_dirty
            && !self.options_dirty
            && !self.awaiting_title_write
            && !self.interrupted
    }

    /// Since when the thread has been unheld, and about how many bytes its items take.
    fn unviewed_size(&mut self, now: tokio::time::Instant) -> (tokio::time::Instant, usize) {
        // A visit shorter than the maintenance interval shows only in `last_access`.
        let since = self.unviewed.map_or(now, |(since, ..)| {
            since.max(tokio::time::Instant::from_std(self.last_access))
        });
        let bytes = match self.unviewed {
            Some((_, seq, bytes)) if seq == self.seq => bytes,
            _ => self
                .items
                .iter()
                .map(|item| estimated_item_bytes(item, usize::MAX))
                .sum(),
        };
        self.unviewed = Some((since, self.seq, bytes));
        (since, bytes)
    }

    fn record_send(&mut self, attempt: Option<(String, String)>) {
        if let Some(key) = attempt {
            if self.accepted_sends.len() == RETAINED_SENDS {
                self.accepted_sends.pop_front();
            }
            self.accepted_sends.push_back(key);
        }
    }

    fn page(&self, end: usize, limit: Option<u32>, bodies: Bodies) -> ThreadItemsResult {
        let earliest = end.saturating_sub(page_limit(limit, 200, 2000));
        let mut start = end;
        let mut bytes = 0usize;
        while start > earliest {
            let next = start - 1;
            let item_bytes = page_item_bytes(&self.items[next], bodies);
            if start < end && bytes.saturating_add(item_bytes) > PAGE_BYTE_BUDGET {
                break;
            }
            bytes = bytes.saturating_add(item_bytes);
            start = next;
        }
        ThreadItemsResult {
            items: self.items[start..end].to_vec(),
            has_more: start > 0,
        }
    }

    fn active(&self) -> bool {
        matches!(
            self.status,
            ThreadStatus::Running | ThreadStatus::AwaitingInput
        ) || !self.pending.is_empty()
    }

    fn editable_history(&self) -> Result<ThreadSummary> {
        if self.active() || !self.queue.is_empty() || self.side_question_pending {
            return Err(AgentError::new(
                ErrorCode::Busy,
                "Wait for the current turn, queued messages and side questions to finish before editing history",
            ));
        }
        if !self.summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        Ok(self.summary.clone())
    }

    fn check_rollback(&self, params: &ThreadRollbackParams) -> Result<()> {
        self.editable_history()?;
        let mut messages = self
            .items
            .iter()
            .rev()
            .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }));
        if !messages
            .clone()
            .next()
            .is_some_and(|item| item.id == params.last_seen_user_message_id)
            || (self.session.is_some()
                && !messages.any(|item| item.turn_id.as_ref() == Some(&params.before_turn_id)))
        {
            return Err(bad_request(
                "The conversation changed. Reopen the message and try again",
            ));
        }
        Ok(())
    }

    fn can_release_idle(&self, idle: Duration) -> bool {
        !self.active()
            && (self.queue.is_empty() || self.queue_held)
            && !self.side_question_pending
            && self.last_activity.elapsed() >= idle
    }

    fn set_children(&mut self, children: Vec<(String, ThreadParent)>) {
        self.children.clear();
        for (child, link) in children {
            if let Some(call_id) = link.call_id {
                self.children.entry(call_id).or_default().push(child);
            }
        }
    }

    fn decorate(&self, kind: &mut ItemKind) {
        if let ItemKind::ToolCall(call) = kind {
            call.child_thread_ids = self
                .children
                .get(&call.call_id)
                .cloned()
                .unwrap_or_default();
        }
    }

    fn clear_items(&mut self) {
        self.items.clear();
        self.by_id.clear();
        self.tool_updates.clear();
        for (_, (_, timer)) in self.auto_replies.drain() {
            timer.abort();
        }
        self.pending.clear();
        self.questions.clear();
        self.native_children.clear();
        self.native_user_ids.clear();
        self.confirmed_turn_ends.clear();
        self.usage = ThreadUsage::default();
        self.status = ThreadStatus::Idle;
        self.session_items = false;
        self.history_part = None;
    }

    /// A store with its own item IDs has not yet recorded every prompt of the session that just
    /// ended, or the end of its last turn, so replacing the session's items with it would hide
    /// the latest turns.
    fn store_behind(&self, transcript: &Transcript) -> bool {
        /// Prompts, and whether the last one's turn has ended.
        fn progress<'a>(
            kinds: impl DoubleEndedIterator<Item = &'a ItemKind> + Clone,
        ) -> (usize, bool) {
            let prompts = kinds
                .clone()
                .filter(|kind| matches!(kind, ItemKind::UserMessage { .. }))
                .count();
            let ended = kinds
                .rev()
                .take_while(|kind| !matches!(kind, ItemKind::UserMessage { .. }))
                .any(|kind| matches!(kind, ItemKind::TurnEnd { .. }));
            (prompts, ended)
        }
        if !transcript.store_ids || !self.session_items {
            return false;
        }
        let (stored, stored_ended) = progress(transcript.items.iter().map(|draft| &draft.kind));
        let (seen, seen_ended) = progress(self.items.iter().map(|item| &item.kind));
        stored < seen || (stored == seen && seen_ended && !stored_ended)
    }

    /// Replaces the timeline with stored history whose IDs cannot be matched to the session's.
    /// The sequence number it skips makes clients reopen the thread rather than patch it.
    fn rebuild(&mut self, transcript: Transcript) {
        self.clear_items();
        for draft in transcript.items {
            self.item(draft);
        }
        self.merge_history_usage(transcript.usage);
        self.update_status();
        self.events.clear();
        self.seq += 1;
    }

    /// A report without token counts, such as a rate-limit refresh, leaves the known ones in place.
    fn report_usage(&mut self, usage: ThreadUsage) {
        self.usage.rate_limits.clone_from(&usage.rate_limits);
        self.merge_history_usage(usage);
    }

    fn merge_history_usage(&mut self, usage: ThreadUsage) {
        if usage.last_turn.is_some() {
            self.usage.last_turn = usage.last_turn;
        }
        if usage.total.is_some() {
            self.usage.total = usage.total;
        }
    }

    fn merge_history(&mut self, mut drafts: Vec<ItemDraft>) -> Vec<ThreadEvent> {
        if drafts.iter().any(|draft| {
            draft
                .turn_id
                .as_deref()
                .is_some_and(|id| id.starts_with("replay:"))
        }) {
            self.align_acp_replay(&mut drafts);
        }
        let history_ids: HashSet<String> = drafts.iter().map(|draft| draft.id.clone()).collect();
        let history_turn_ids: HashSet<String> = drafts
            .iter()
            .filter_map(|draft| draft.turn_id.clone())
            .collect();
        let mut claimed: HashSet<String> = HashSet::new();
        let mut events = Vec::new();
        for mut draft in drafts {
            if !self.by_id.contains_key(&draft.id) {
                if let ItemKind::UserMessage { content } = &draft.kind {
                    let existing = self.items.iter().find(|item| {
                        !history_ids.contains(&item.id)
                            && !claimed.contains(&item.id)
                            && matches!(&item.kind, ItemKind::UserMessage { content: c } if c == content)
                            && (item.turn_id.is_none()
                                || draft.turn_id.is_none()
                                || item.turn_id == draft.turn_id
                                || item
                                    .turn_id
                                    .as_deref()
                                    .is_some_and(|tid| !history_turn_ids.contains(tid)))
                    });
                    if let Some(existing) = existing {
                        claimed.insert(existing.id.clone());
                        draft.id = existing.id.clone();
                        draft.ts = draft.ts.or(existing.ts);
                    }
                }
            }
            if let Some(existing) = self.by_id.get(&draft.id).map(|&index| &self.items[index]) {
                draft.ts = draft.ts.or(existing.ts);
                if self.summary.agent_id == "deepseek" {
                    if let (ItemKind::ToolCall(stored), ItemKind::ToolCall(live)) =
                        (&mut draft.kind, &existing.kind)
                    {
                        let mut merged = live.clone();
                        if !matches!(
                            live.status,
                            verre_proto::ToolStatus::Completed | verre_proto::ToolStatus::Failed
                        ) {
                            merged.status = stored.status;
                        }
                        if merged.input.is_none() {
                            merged.input = stored.input.take();
                        }
                        if merged.output.is_none() {
                            merged.output = stored.output.take();
                        }
                        if merged.content.is_empty() {
                            std::mem::swap(&mut merged.content, &mut stored.content);
                        }
                        *stored = merged;
                    }
                }
                if let (
                    ItemKind::AgentMessage { phase, .. },
                    ItemKind::AgentMessage { phase: old, .. },
                ) = (&mut draft.kind, &existing.kind)
                {
                    *phase = phase.or(*old);
                }
                if let (
                    ItemKind::TurnEnd {
                        usage,
                        duration_ms,
                        run,
                        ..
                    },
                    ItemKind::TurnEnd {
                        usage: old_usage,
                        duration_ms: old_duration,
                        run: old_run,
                        ..
                    },
                ) = (&mut draft.kind, &existing.kind)
                {
                    *usage = usage.take().or_else(|| old_usage.clone());
                    *duration_ms = duration_ms.or(*old_duration);
                    run.fill(old_run);
                }
            }
            self.decorate(&mut draft.kind);
            let unchanged = self.by_id.get(&draft.id).is_some_and(|index| {
                let item = &self.items[*index];
                item.kind == draft.kind && item.ts == draft.ts && item.turn_id == draft.turn_id
            });
            if !unchanged {
                events.push(self.apply_item(draft, true));
            }
        }
        events
    }

    fn matches_deepseek_image_message(&self, stored: &ItemKind, live: &ItemKind) -> bool {
        if self.summary.agent_id != "deepseek" {
            return false;
        }
        let (ItemKind::UserMessage { content: stored }, ItemKind::UserMessage { content: live }) =
            (stored, live)
        else {
            return false;
        };
        stored.len() == live.len()
            && stored.iter().zip(live).all(|(stored, live)| {
                stored == live
                    || matches!((stored, live), (
                ContentBlock::Image { mime_type: stored, data: None, uri: None },
                ContentBlock::Image { mime_type: live, .. }
            ) if stored == live)
            })
    }

    fn align_acp_replay(&self, drafts: &mut Vec<ItemDraft>) {
        let visible = |kind: &ItemKind| {
            matches!(
                kind,
                ItemKind::UserMessage { .. } | ItemKind::AgentMessage { .. }
            )
        };
        let mut messages = HashMap::new();
        let mut turns = HashMap::new();
        let native_ids: HashSet<_> = drafts.iter().map(|draft| draft.id.as_str()).collect();
        for (stored, live) in drafts
            .iter()
            .filter(|draft| visible(&draft.kind))
            .zip(self.items.iter().filter(|item| visible(&item.kind)))
        {
            if stored.id != live.id
                && ((stored.kind != live.kind
                    && !self.matches_deepseek_image_message(&stored.kind, &live.kind))
                    || native_ids.contains(live.id.as_str())
                    || self.by_id.contains_key(&stored.id))
            {
                break;
            }
            messages.insert(stored.id.clone(), live);
            if let (Some(stored_turn), Some(live_turn)) = (&stored.turn_id, &live.turn_id) {
                turns.insert(stored_turn.clone(), live_turn);
            }
        }
        let mut endings: HashMap<&String, &Item> = HashMap::new();
        let mut last_live_turn: Option<&String> = None;
        for item in &self.items {
            match &item.kind {
                ItemKind::UserMessage { .. } => {
                    last_live_turn = item.turn_id.as_ref();
                }
                ItemKind::TurnEnd { .. } => {
                    if let Some(turn_id) = item.turn_id.as_ref() {
                        endings.insert(turn_id, item);
                    }
                    if let Some(prev) = last_live_turn.take() {
                        endings.entry(prev).or_insert(item);
                    }
                }
                _ => {
                    if let Some(turn_id) = item.turn_id.as_ref() {
                        last_live_turn = Some(turn_id);
                    }
                }
            }
        }
        // Pass 1: map each TurnEnd in `drafts` to its live turn (when any) and pick one winner
        // per live turn. When mid-turn steering caused replay to split one live turn into
        // multiple turns, ignore any intermediate TurnEnd followed by more items of the same
        // live turn; otherwise prefer the TurnEnd that matches the live ending's turn_id, or
        // keep the last TurnEnd of that live turn.
        let mut end_live_turns: Vec<Option<&String>> = vec![None; drafts.len()];
        let mut end_indices: Vec<(usize, &String)> = Vec::new();
        let mut last_item_for_live_turn: HashMap<&String, usize> = HashMap::new();
        let mut last_stored_turn: Option<&str> = None;
        for (index, draft) in drafts.iter().enumerate() {
            match &draft.kind {
                ItemKind::UserMessage { .. } => {
                    last_stored_turn = draft.turn_id.as_deref();
                    if let Some(live_turn) = last_stored_turn.and_then(|id| turns.get(id)).copied()
                    {
                        last_item_for_live_turn.insert(live_turn, index);
                    }
                }
                ItemKind::TurnEnd { .. } => {
                    let preceding = last_stored_turn.take();
                    let mapped = draft
                        .turn_id
                        .as_deref()
                        .and_then(|id| turns.get(id))
                        .or_else(|| preceding.and_then(|id| turns.get(id)))
                        .copied();
                    if let Some(live_turn) = mapped {
                        end_live_turns[index] = Some(live_turn);
                        end_indices.push((index, live_turn));
                    }
                }
                _ => {
                    if let Some(id) = draft.turn_id.as_deref() {
                        last_stored_turn = Some(id);
                        if let Some(live_turn) = turns.get(id).copied() {
                            last_item_for_live_turn.insert(live_turn, index);
                        }
                    }
                }
            }
        }
        let mut winner_for_turn: HashMap<&String, (usize, bool)> = HashMap::new();
        for &(index, live_turn) in &end_indices {
            if last_item_for_live_turn
                .get(live_turn)
                .is_some_and(|&last| index < last)
            {
                continue;
            }
            let exact = drafts[index].turn_id.as_deref().is_some_and(|id| {
                endings
                    .get(live_turn)
                    .and_then(|live| live.turn_id.as_deref())
                    == Some(id)
            });
            match winner_for_turn.get(live_turn).copied() {
                Some((_, true)) if !exact => {}
                _ => {
                    winner_for_turn.insert(live_turn, (index, exact));
                }
            }
        }
        // Pass 2: rewrite IDs/turns in place and drop duplicate intermediate TurnEnds.
        let mut index = 0usize;
        drafts.retain_mut(|draft| {
            let current = index;
            index += 1;
            if let Some(live) = messages.get(&draft.id) {
                draft.id.clone_from(&live.id);
                draft.ts = draft.ts.or(live.ts);
                if self.matches_deepseek_image_message(&draft.kind, &live.kind) {
                    draft.kind = live.kind.clone();
                }
            }
            if matches!(draft.kind, ItemKind::TurnEnd { .. }) {
                if let Some(live_turn) = end_live_turns[current] {
                    if winner_for_turn
                        .get(live_turn)
                        .is_none_or(|&(winner, _)| winner != current)
                    {
                        return false;
                    }
                    let live = draft
                        .turn_id
                        .as_ref()
                        .and_then(|id| endings.get(id))
                        .or_else(|| endings.get(live_turn))
                        .copied();
                    let draft_is_native = draft
                        .turn_id
                        .as_deref()
                        .is_some_and(|id| !id.starts_with("replay:") && !id.starts_with("acp:"));
                    if !draft_is_native {
                        let live_native = live
                            .and_then(|item| item.turn_id.as_ref())
                            .filter(|id| !id.starts_with("acp:") && !id.starts_with("replay:"));
                        if let Some(native) = live_native {
                            draft.turn_id = Some(native.clone());
                        } else if draft
                            .turn_id
                            .as_deref()
                            .is_some_and(|id| id.starts_with("replay:"))
                        {
                            draft.turn_id = Some(live_turn.clone());
                        }
                    }
                    if let Some(live) = live {
                        draft.id.clone_from(&live.id);
                        if let (
                            ItemKind::TurnEnd {
                                usage,
                                duration_ms,
                                stop_reason,
                                run,
                            },
                            ItemKind::TurnEnd {
                                usage: old_usage,
                                duration_ms: old_duration,
                                stop_reason: old_reason,
                                run: old_run,
                            },
                        ) = (&mut draft.kind, &live.kind)
                        {
                            *usage = usage.take().or_else(|| old_usage.clone());
                            *duration_ms = duration_ms.or(*old_duration);
                            *stop_reason = *old_reason;
                            run.fill(old_run);
                            if live.turn_id.is_none()
                                && matches!(old_reason, StopReason::Cancelled | StopReason::Error)
                            {
                                draft.turn_id = None;
                            }
                        }
                        draft.ts = draft.ts.or(live.ts);
                    }
                }
            } else if let Some(live_turn) = draft.turn_id.as_deref().and_then(|id| turns.get(id)) {
                draft.turn_id = Some((*live_turn).clone());
            }
            true
        });
    }

    fn item(&mut self, draft: ItemDraft) -> ThreadEvent {
        self.apply_item(draft, false)
    }

    fn apply_item(&mut self, mut draft: ItemDraft, from_history: bool) -> ThreadEvent {
        if let ItemKind::ToolCall(call) = &draft.kind {
            if !call.child_thread_ids.is_empty() {
                self.native_children
                    .insert(call.call_id.clone(), call.child_thread_ids.clone());
            }
        }
        self.decorate(&mut draft.kind);
        let next = self.items.len();
        let index = *self.by_id.entry(draft.id.clone()).or_insert(next);
        let item = Item {
            id: draft.id,
            ordinal: index as u64 + 1,
            ts: draft.ts,
            turn_id: draft.turn_id,
            kind: draft.kind,
        };
        let update_turn_status = !from_history
            || index + 1 >= self.items.len()
            || !self.items[index + 1..]
                .iter()
                .any(|later| matches!(later.kind, ItemKind::TurnEnd { .. }));
        if let ItemKind::TurnEnd {
            stop_reason, usage, ..
        } = &item.kind
        {
            if update_turn_status {
                self.status = if *stop_reason == StopReason::Error {
                    ThreadStatus::Error
                } else {
                    ThreadStatus::Idle
                };
                if let Some(usage) = usage {
                    self.usage.last_turn = Some(usage.clone());
                }
            }
        }
        if let ItemKind::Request(request) = &item.kind {
            let open = if request.blocking {
                &mut self.pending
            } else {
                &mut self.questions
            };
            if request.resolution.is_none() {
                open.insert(request.request_id.clone(), index);
            } else {
                open.remove(&request.request_id);
            }
        }
        if index == next {
            self.items.push(item.clone());
            ThreadEvent::ItemAdded { item }
        } else {
            self.items[index] = item.clone();
            ThreadEvent::ItemUpdated { item }
        }
    }

    fn delta(&mut self, item_id: String, delta: String) -> Option<ThreadEvent> {
        let index = *self.by_id.get(&item_id)?;
        match &mut self.items[index].kind {
            ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } => {
                text.push_str(&delta)
            }
            _ => return None,
        }
        Some(ThreadEvent::TextDelta { item_id, delta })
    }

    fn notice(&mut self, text: String) -> ThreadEvent {
        self.notice_with_level(NoticeLevel::Error, text)
    }

    fn widened_notice(&mut self, widened: &Widened) -> ThreadEvent {
        let Widened {
            option, from, to, ..
        } = widened;
        self.coded_notice(
            NoticeLevel::Warning,
            format!("{option} is now {to}. It was {from}."),
            "permissionsWidened",
            json!({ "option": option, "from": from, "to": to }),
        )
    }

    fn notice_with_level(&mut self, level: NoticeLevel, text: String) -> ThreadEvent {
        self.notice_item(level, text, None)
    }

    /// Keeps a message the agent refused before it began to answer, to go out after a sign-in.
    fn hold_unanswered(&mut self, core: &Core) {
        let Some(content) = self.unanswered.take() else {
            return;
        };
        self.queue_seq += 1;
        let id = format!("q:{}", self.queue_seq);
        self.queue.push_front(QueuedMessage { id, content });
        self.queue_held = true;
        self.await_sign_in();
        self.queue_changed(core);
    }

    /// Sent again once at most: an agent that says it is signed in and still refuses would go on.
    fn await_sign_in(&mut self) {
        self.sign_in = match self.sign_in {
            SignInWait::Resent => SignInWait::No,
            _ => SignInWait::Waiting,
        };
    }

    /// Whether a session is at work or waits for the user's answer.
    fn works(&self) -> bool {
        self.session.is_some() && (self.active() || !self.pending.is_empty())
    }

    /// A notice clients word in the user's language as `notice.<code>`.
    fn coded_notice(
        &mut self,
        level: NoticeLevel,
        text: String,
        code: &str,
        params: Value,
    ) -> ThreadEvent {
        self.notice_item(
            level,
            text,
            Some(json!({ "verreNotice": code, "params": params })),
        )
    }

    fn notice_item(
        &mut self,
        level: NoticeLevel,
        text: String,
        detail: Option<Value>,
    ) -> ThreadEvent {
        self.item(ItemDraft {
            id: format!("verre:notice:{}", self.items.len()),
            ts: Some(now()),
            turn_id: None,
            kind: ItemKind::Notice {
                level,
                text,
                detail,
            },
        })
    }

    /// Tells clients about the queue and keeps it for the next run.
    fn queue_changed(&mut self, core: &Core) {
        let messages: Vec<_> = self.queue.iter().cloned().collect();
        if let Err(error) = core.home.write_queue(&self.summary.id, &messages) {
            core.home.log(&format!(
                "Could not save queued messages of {}: {error}",
                self.summary.id
            ));
        }
        let event = self.queue_event();
        self.emit(core, event);
    }

    fn queue_event(&self) -> ThreadEvent {
        ThreadEvent::Queue {
            messages: self.queue.iter().cloned().collect(),
            steering: self.steering.clone(),
        }
    }

    /// The session that held them is gone, and with it the word on whether they were read.
    fn forget_steering(&mut self, core: &Core) {
        if !self.steering.is_empty() {
            self.steering.clear();
            let event = self.queue_event();
            self.emit(core, event);
        }
    }

    /// Brings back messages the last run did not send. They wait for the user.
    fn restore_queue(&mut self, queue: Vec<QueuedMessage>) {
        self.queue_seq = queue
            .iter()
            .filter_map(|message| message.id.strip_prefix("q:")?.parse().ok())
            .max()
            .unwrap_or_default();
        self.queue_held = !queue.is_empty();
        self.queue = queue.into();
    }

    /// Ends the steps and texts whose session is gone, as nothing will finish them.
    fn stop_unfinished(&mut self) -> Vec<ThreadEvent> {
        let unfinished: Vec<_> = self
            .items
            .iter()
            .filter_map(|item| {
                let mut kind = item.kind.clone();
                stop_step(&mut kind).then(|| ItemDraft {
                    id: item.id.clone(),
                    ts: item.ts,
                    turn_id: item.turn_id.clone(),
                    kind,
                })
            })
            .collect();
        self.index_dirty |= !unfinished.is_empty();
        unfinished
            .into_iter()
            .map(|draft| self.item(draft))
            .collect()
    }

    /// Marks a turn the last run of Verre did not see the end of.
    fn show_interrupted(&mut self) {
        self.interrupted = true;
        self.stop_unfinished();
        self.coded_notice(
            NoticeLevel::Warning,
            "Verre quit while the agent was working here.".into(),
            "interrupted",
            json!({}),
        );
    }

    /// Options the agent's session reported; `remember_options` decides whether they are
    /// remembered for the thread.
    fn set_options(&mut self, options: &[ConfigOption]) {
        self.show_options(options);
        self.options_live = true;
        self.options_dirty = true;
    }

    /// The agent confirmed a turn while this showed its options, so its session works: they are
    /// vouched for, and later reports are compared with them. Returns the options it started
    /// with, to cache for its agent unless it has offered more since.
    fn vouch_confirmed(&mut self, generation: u64) -> Option<StartingOptions> {
        let options = self.options.clone();
        let initial = self
            .initial_options
            .take()
            .filter(|(_, initial)| !offers_fewer(&initial.options, &options));
        self.options_before = Some(options.clone());
        self.vouched_options = Some((generation, options));
        initial
    }

    /// Options shown until the session reports its own.
    fn show_options(&mut self, options: &[ConfigOption]) {
        self.options = options.to_vec();
        if let Some(model) = options
            .iter()
            .find(|option| option.category == ConfigCategory::Model)
        {
            self.summary.model = Some(model.current_value.clone());
        }
    }

    fn schedule_auto_reply(
        &mut self,
        thread: &Arc<Thread>,
        core: &Core,
        id: &str,
        reply: AutoReply,
    ) -> Option<i64> {
        self.auto_replies
            .entry(id.to_owned())
            .or_insert_with(|| {
                let thread = Arc::downgrade(thread);
                let (wait, resolution) = match reply {
                    AutoReply::Allow { option_id } => {
                        (None, RequestResolution::Selected { option_id })
                    }
                    AutoReply::Deny => (Some(core.auto_deny_after()), RequestResolution::TimedOut),
                };
                let params = ThreadRespondParams {
                    thread_id: self.summary.id.clone(),
                    request_id: id.to_owned(),
                    resolution,
                };
                let due = tokio::time::Instant::now() + wait.unwrap_or_default();
                let deadline = wait.map(|wait| now() + wait.as_millis() as i64);
                let timer = tokio::spawn(async move {
                    tokio::time::sleep_until(due).await;
                    if let Some(thread) = thread.upgrade() {
                        if let Some(_core) = thread.core.upgrade() {
                            let _ = thread.respond_pending(params, true).await;
                        }
                    }
                });
                (deadline, timer.abort_handle())
            })
            .0
    }

    fn auto_allowed(&self, index: usize) -> bool {
        matches!(&self.items[index].kind, ItemKind::Request(request) if request.auto_allowed)
    }

    fn set_auto_allowed(&mut self, index: usize, allowed: bool) {
        if let ItemKind::Request(request) = &mut self.items[index].kind {
            request.auto_allowed = allowed;
        }
    }

    /// Whether a request is left for the user, not one the host is answering.
    fn awaits_user(&self) -> bool {
        self.pending
            .values()
            .any(|&index| !self.auto_allowed(index))
    }

    fn cancel_auto_reply(&mut self, id: &str) {
        if let Some((_, timer)) = self.auto_replies.remove(id) {
            timer.abort();
        }
    }

    fn set_deadline(&mut self, core: &Core, index: usize, deadline: Option<i64>) {
        let item = &mut self.items[index];
        if let ItemKind::Request(request) = &mut item.kind {
            request.expires_at = deadline;
            let item = item.clone();
            self.emit(core, ThreadEvent::ItemUpdated { item });
        }
    }

    fn resolve(&mut self, id: &str, resolution: RequestResolution) -> Option<ThreadEvent> {
        self.cancel_auto_reply(id);
        let index = self
            .pending
            .remove(id)
            .or_else(|| self.questions.remove(id))?;
        let item = &mut self.items[index];
        if let ItemKind::Request(request) = &mut item.kind {
            request.expires_at = None;
            request.resolution = Some(resolution);
        }
        if self.pending.is_empty() && self.status == ThreadStatus::AwaitingInput {
            self.status = ThreadStatus::Running;
        }
        Some(ThreadEvent::ItemUpdated { item: item.clone() })
    }

    fn cancel_pending(&mut self, core: &Core, matches: impl Fn(&Item) -> bool) {
        let requests: Vec<_> = self
            .pending
            .iter()
            .filter(|&(_, index)| matches(&self.items[*index]))
            .map(|(id, _)| id.clone())
            .collect();
        for request in requests {
            if let Some(event) = self.resolve(&request, RequestResolution::Cancelled) {
                self.emit(core, event);
            }
        }
    }

    /// A message the user typed is the reply to every question still open, unless it carries the
    /// answer to one of them.
    fn settle_questions(&mut self, core: &Core, content: &[ContentBlock]) {
        if let Some(index) = self.sent_answers.iter().position(|sent| sent == content) {
            self.sent_answers.remove(index);
            return;
        }
        let open: Vec<_> = self.questions.keys().cloned().collect();
        for id in open {
            let resolution = RequestResolution::Answered {
                answers: BTreeMap::new(),
            };
            if let Some(event) = self.resolve(&id, resolution) {
                self.emit(core, event);
            }
        }
    }

    /// The user turns of the whole thread with short previews.
    pub(crate) fn turns(&self) -> ThreadTurnsResult {
        const PREVIEW: usize = 160;
        let preview = |text: &str| -> String {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            match text.char_indices().nth(PREVIEW) {
                Some((at, _)) => format!("{}…", &text[..at]),
                None => text,
            }
        };
        let mut turns: Vec<ThreadTurn> = Vec::new();
        for item in &self.items {
            match &item.kind {
                ItemKind::UserMessage { content } => {
                    let text = content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    turns.push(ThreadTurn {
                        item_id: item.id.clone(),
                        ordinal: item.ordinal,
                        prompt: preview(&text),
                        reply: None,
                    });
                }
                ItemKind::AgentMessage { text, .. } if !text.trim().is_empty() => {
                    if let Some(turn) = turns.last_mut() {
                        turn.reply = Some(verre_proto::excerpt::reply_preview(text));
                    }
                }
                _ => {}
            }
        }
        ThreadTurnsResult { turns }
    }

    fn update_status(&mut self) {
        if self.status != ThreadStatus::Error {
            self.summary.unseen_failure_id = None;
        }
        self.summary.open_question = !self.questions.is_empty();
        let asking = self.status == ThreadStatus::Running && !self.questions.is_empty();
        self.summary.status = if !self.awaits_user() && !asking {
            self.status
        } else {
            ThreadStatus::AwaitingInput
        };
    }

    fn update_live_status(&mut self, previous: ThreadStatus) {
        if self.status == ThreadStatus::Error && previous != ThreadStatus::Error {
            self.summary.unseen_failure_id = Some(crate::home::secret(16).unwrap_or_else(|_| {
                let next = NEXT_FAILURE.fetch_add(1, Ordering::Relaxed);
                format!("{}:{next}", now())
            }));
        }
        self.update_status();
    }

    /// Holds back an update of a running tool call that follows the last one too closely. The
    /// first update and every change of status go out at once.
    fn pace(&mut self, event: ThreadEvent) -> Option<ThreadEvent> {
        let ThreadEvent::ItemUpdated { item } = &event else {
            return Some(event);
        };
        let ItemKind::ToolCall(tool) = &item.kind else {
            return Some(event);
        };
        if tool.status != ToolStatus::InProgress {
            self.tool_updates.remove(&item.id);
            return Some(event);
        }
        let now = tokio::time::Instant::now();
        if let Some(updates) = self.tool_updates.get_mut(&item.id) {
            if now < updates.next {
                updates.held = true;
                return None;
            }
        }
        self.tool_updates.insert(
            item.id.clone(),
            ToolUpdates {
                next: now + tool_update_interval(item),
                held: false,
            },
        );
        Some(event)
    }

    /// When the next held update is due.
    fn held_until(&self) -> Option<tokio::time::Instant> {
        self.tool_updates
            .values()
            .filter(|updates| updates.held)
            .map(|updates| updates.next)
            .min()
    }

    fn send_due_tools(&mut self, core: &Core) {
        let now = tokio::time::Instant::now();
        self.send_tools(core, |updates| updates.next <= now);
    }

    /// Sends what a session that is ending leaves held.
    fn send_held_tools(&mut self, core: &Core) {
        self.send_tools(core, |_| true);
        self.tool_updates.clear();
    }

    fn send_tools(&mut self, core: &Core, due: impl Fn(&ToolUpdates) -> bool) {
        let now = tokio::time::Instant::now();
        let mut items = Vec::new();
        for (id, updates) in &mut self.tool_updates {
            if updates.held && due(updates) {
                let item = self.items[self.by_id[id]].clone();
                updates.next = now + tool_update_interval(&item);
                updates.held = false;
                items.push(item);
            }
        }
        items.sort_unstable_by_key(|item| item.ordinal);
        for item in items {
            self.emit(core, ThreadEvent::ItemUpdated { item });
        }
    }

    fn emit(&mut self, core: &Core, event: ThreadEvent) {
        self.seq += 1;
        let event = Arc::new(ServerEvent::Thread {
            thread_id: self.summary.id.clone(),
            seq: self.seq,
            event,
        });
        if self.events.len() == RETAINED_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event.clone());
        core.broadcast(event);
    }

    fn changed(&mut self, core: &Core) {
        self.summary.updated_at = self.summary.updated_at.max(now());
        self.changed_without_bump(core);
    }

    fn changed_without_bump(&mut self, core: &Core) {
        self.emit(
            core,
            ThreadEvent::Summary {
                thread: core.overlay(self.summary.clone()),
            },
        );
        core.thread_changed(self.summary.clone());
    }
}

/// The message that answers `questions`: the answer alone for one question, and each question
/// with its answer for several.
fn answer_text(questions: &[Question], answers: &BTreeMap<String, Vec<String>>) -> Result<String> {
    if answers
        .keys()
        .any(|id| !questions.iter().any(|question| question.id == *id))
    {
        return Err(bad_request("Unknown question id"));
    }
    let replies: Vec<_> = questions
        .iter()
        .filter_map(|question| {
            let answer = answers.get(&question.id)?.join(", ");
            let answer = answer.trim();
            (!answer.is_empty()).then(|| match questions {
                [_] => answer.to_owned(),
                _ => format!("{}\n{answer}", question.text),
            })
        })
        .collect();
    if replies.is_empty() {
        return Err(bad_request("Answer at least one question"));
    }
    Ok(replies.join("\n\n"))
}

/// Whether `options` are `before` with some options missing and none of their own, as an agent
/// that lost its backend reports them. Such an agent has no models to offer: a list with models,
/// or with options of its own, is what the account has now and is remembered as reported.
pub(crate) fn offers_fewer(options: &[ConfigOption], before: &[ConfigOption]) -> bool {
    let has = |options: &[ConfigOption], id: &str| options.iter().any(|option| option.id == id);
    models(options).next().is_none()
        && before.iter().any(|old| !has(options, &old.id))
        && options.iter().all(|option| has(before, &option.id))
}

pub(crate) fn models(options: &[ConfigOption]) -> impl Iterator<Item = &str> {
    options
        .iter()
        .filter(|option| option.category == ConfigCategory::Model)
        .flat_map(|option| option.choices.iter().map(|choice| choice.value.as_str()))
}

/// Whether `options` show `value` as the model; an agent that lost its backend offers no models.
fn shows_model(options: &[ConfigOption], id: &str, value: &str) -> bool {
    options.iter().any(|option| {
        option.id == id && option.category == ConfigCategory::Model && option.current_value == value
    })
}

struct Widened {
    option_id: String,
    value: String,
    option: String,
    from: String,
    to: String,
}

/// The first setting whose current choice drops a safeguard that the choice shown before kept,
/// other than the one the user is `choosing`.
fn widened_permission(
    shown: &[ConfigOption],
    current: &[ConfigOption],
    choosing: Option<&str>,
) -> Option<Widened> {
    fn choice(option: &ConfigOption) -> (bool, String) {
        let mut option = option.clone();
        verre_agent_api::normalize_option_danger(std::slice::from_mut(&mut option));
        option
            .choices
            .iter()
            .find(|choice| choice.value == option.current_value)
            .map_or_else(
                || (false, option.current_value.clone()),
                |choice| (choice.danger, choice.name.clone()),
            )
    }
    let others = |option: &&ConfigOption| choosing != Some(option.id.as_str());
    current.iter().filter(others).find_map(|option| {
        let before = shown.iter().find(|before| before.id == option.id)?;
        if before.current_value == option.current_value {
            return None;
        }
        let (danger, to) = choice(option);
        let (was_danger, from) = choice(before);
        (danger && !was_danger).then(|| Widened {
            option_id: option.id.clone(),
            value: option.current_value.clone(),
            option: option.name.clone(),
            from,
            to,
        })
    })
}

fn offers_choice(options: &[ConfigOption], id: &str, value: &str) -> bool {
    options
        .iter()
        .any(|option| option.id == id && option.choices.iter().any(|choice| choice.value == value))
}

/// The options a thread shows again when its session ended while showing `shown`, fewer than
/// `before`: `before`, with the options the session showed in place of the earlier ones, so a
/// choice made or refused during the session stays as the agent reported it.
fn shown_again(before: Vec<ConfigOption>, shown: &[ConfigOption]) -> Vec<ConfigOption> {
    before
        .into_iter()
        .map(|earlier| {
            shown
                .iter()
                .find(|option| option.id == earlier.id)
                .cloned()
                .unwrap_or(earlier)
        })
        .collect()
}

fn split_id(id: &str) -> Result<(&str, &str)> {
    id.split_once(':')
        .filter(|(agent, native)| !agent.is_empty() && !native.is_empty())
        .ok_or_else(|| bad_request("Expected a thread id of the form agent:native-id"))
}

fn remove_incompatible_option(thread_id: &str, options: &mut BTreeMap<String, String>, id: &str) {
    if !thread_id.starts_with("codex:") {
        return;
    }
    match id {
        "permissions" => options.remove("sandbox"),
        "sandbox" => options.remove("permissions"),
        _ => None,
    };
}

fn rollback_reload_error(error: AgentError) -> AgentError {
    AgentError::new(
        ErrorCode::DeliveryUnknown,
        format!(
            "Conversation was rolled back, but history reload failed: {}",
            error.message
        ),
    )
}

/// What a step shows of what it was asked: its title, its command and the files it changed. Its
/// output is left out.
fn step_texts<'a>(call: &'a ToolCall, cwd: &'a str) -> impl Iterator<Item = Cow<'a, str>> {
    let title = match call.kind {
        ToolKind::Execute => Cow::Owned(unwrap_shell(&call.title)),
        _ => Cow::Borrowed(call.title.as_str()),
    };
    let command = ["command", "cmd"].into_iter().filter_map(|key| {
        let command = match call.input.as_ref()?.get(key)? {
            Value::String(text) => unwrap_shell(text),
            Value::Array(words) => unwrap_shell(
                &words
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => return None,
        };
        Some(Cow::Owned(command))
    });
    let files = call.content.iter().flat_map(move |content| {
        let paths: Vec<_> = match content {
            ToolContent::Diff { path, .. } => vec![path],
            ToolContent::Omitted { files, .. } => files.iter().map(|file| &file.path).collect(),
            _ => Vec::new(),
        };
        paths
            .into_iter()
            .map(move |path| Cow::Owned(relative_to_cwd(path, cwd)))
    });
    std::iter::once(title).chain(command).chain(files)
}

/// The text a rendered message shows as selectable text, which is what find highlights. Formulas
/// (drawn by KaTeX) and diagrams are left out, as the web view cannot highlight inside them.
fn searchable_markdown(text: &str) -> String {
    use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let text = without_math(text, options);
    let mut visible = String::with_capacity(text.len());
    let mut lower = None;
    let mut drawn = false;
    for event in Parser::new_ext(&text, options) {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                drawn = info
                    .split_whitespace()
                    .next()
                    .is_some_and(|lang| matches!(lang.to_lowercase().as_str(), "math" | "mermaid"));
            }
            Event::End(TagEnd::CodeBlock) => {
                drawn = false;
                visible.push('\n');
            }
            // The clients draw a picture, or name it beside an icon.
            Event::Start(Tag::Image { .. }) => drawn = true,
            Event::End(TagEnd::Image) => drawn = false,
            Event::Html(s) | Event::InlineHtml(s) => {
                let source = lower.get_or_insert_with(|| text.to_ascii_lowercase());
                push_shown_html(&s, source, &mut visible)
            }
            Event::Text(s) | Event::Code(s) => {
                if !drawn {
                    visible.push_str(&s)
                }
            }
            Event::End(
                TagEnd::Link | TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough,
            ) => (),
            Event::End(_) | Event::SoftBreak | Event::HardBreak | Event::Rule => visible.push('\n'),
            _ => (),
        }
    }
    visible
}

/// Adds HTML as the clients show it: as text, but for the tags they read. `source` is all of the
/// lowercase text, where a tag they read as a pair has its other half.
fn push_shown_html(html: &str, source: &str, visible: &mut String) {
    const PAIRS: [&str; 13] = [
        "a", "b", "del", "details", "em", "i", "kbd", "s", "strong", "sub", "summary", "sup", "u",
    ];
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        visible.push_str(&rest[..at]);
        rest = &rest[at..];
        let name = rest[1..].trim_start_matches('/');
        let name = name[..name
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(name.len())]
            .to_ascii_lowercase();
        let end = rest.find('>').map_or(rest.len(), |end| end + 1);
        let read = match name.as_str() {
            "br" => true,
            "img" => rest[..end].to_ascii_lowercase().contains("src"),
            name => {
                PAIRS.contains(&name)
                    && source.contains(&format!("</{name}>"))
                    && match name {
                        "a" => source.contains("href"),
                        "details" => source.contains("<summary"),
                        _ => source.contains(&format!("<{name}")),
                    }
            }
        };
        if !read {
            visible.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    visible.push_str(rest);
}

/// Blanks the formulas outside code, which the clients draw instead of writing.
fn without_math(text: &str, options: pulldown_cmark::Options) -> std::borrow::Cow<'_, str> {
    use pulldown_cmark::{Event, Parser, Tag};
    if !text.contains('$') && !text.contains("\\(") && !text.contains("\\[") {
        return text.into();
    }
    let (mut code, mut cells) = (Vec::new(), Vec::new());
    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
        match event {
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => code.push(range),
            Event::Start(Tag::TableCell) => cells.push(range),
            _ => {}
        }
    }
    let mut shown = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = text[at..].find(['$', '\\']) {
        at += found;
        // A formula cannot reach past its table cell.
        let end = cells
            .iter()
            .find(|cell| cell.contains(&at))
            .map_or(text.len(), |cell| cell.end);
        if let Some(range) = code.iter().find(|range| range.contains(&at)) {
            at = range.end;
        } else if let Some(len) = formula_len(&text[..end], at) {
            shown.push_str(&text[copied..at]);
            shown.push(' ');
            at += len;
            copied = at;
        } else if text[at..].starts_with('\\') {
            // An escaped `$` or backslash does not open a formula.
            at += 1 + text[at + 1..].chars().next().map_or(0, char::len_utf8);
        } else {
            at += 1;
        }
    }
    shown.push_str(&text[copied..]);
    shown.into()
}

/// The length of the formula at `at`: a display block on lines of its own, else one within a
/// paragraph.
fn formula_len(text: &str, at: usize) -> Option<usize> {
    let indent = &text[text[..at].rfind('\n').map_or(0, |end| end + 1)..at];
    // Nested list items indent their blocks further; indented code is already set aside.
    if indent.bytes().all(|byte| byte == b' ') {
        if let Some((len, _)) = verre_proto::math::block_len(&text[at..]) {
            return Some(len);
        }
    }
    let len = verre_proto::math::inline_len(text, at)?;
    let paragraphs = text[at..at + len]
        .lines()
        .skip(1)
        .any(|line| line.trim().is_empty());
    (!paragraphs).then_some(len)
}

fn new_summary(
    agent_id: &str,
    native_id: &str,
    title: String,
    cwd: Option<String>,
) -> ThreadSummary {
    let timestamp = now();
    let mut summary = ThreadSummary {
        id: format!("{agent_id}:{native_id}"),
        agent_id: agent_id.into(),
        native_id: native_id.into(),
        title,
        preview: None,
        cwd,
        created_at: Some(timestamp),
        updated_at: timestamp,
        source: ThreadSource::Verre,
        origin: None,
        status: ThreadStatus::Idle,
        unseen_failure_id: None,
        auto_deny: false,
        auto_allow: false,
        open_question: false,
        live: false,
        resumable: true,
        parent: None,
        child_count: 0,
        model: None,
        archived: false,
        pinned: false,
        internal: false,
        forked_from: None,
    };
    summary.internal = crate::storage::classified(&summary);
    summary
}

pub(crate) fn collapse_items(items: &mut [Item], bodies: Bodies) {
    if bodies == Bodies::All {
        return;
    }
    for item in items {
        let bytes = estimated_item_bytes(item, collapsed::INLINE_TOOL_BYTES);
        if let ItemKind::ToolCall(tool) = &mut item.kind {
            if collapsed::collapses(tool, bytes, bodies) {
                collapsed::collapse(tool);
            }
        }
    }
}

/// The collapsed form of an item a client reads the body of on demand; `None` when it goes as is.
pub(crate) fn without_body(item: &Item) -> Option<Item> {
    let ItemKind::ToolCall(tool) = &item.kind else {
        return None;
    };
    let bytes = estimated_item_bytes(item, collapsed::INLINE_TOOL_BYTES);
    collapsed::collapses(tool, bytes, Bodies::None).then(|| Item {
        id: item.id.clone(),
        ordinal: item.ordinal,
        ts: item.ts,
        turn_id: item.turn_id.clone(),
        kind: ItemKind::ToolCall(collapsed::collapsed(tool)),
    })
}

fn page_item_bytes(item: &Item, bodies: Bodies) -> usize {
    let bytes = estimated_item_bytes(item, PAGE_BYTE_BUDGET);
    match &item.kind {
        ItemKind::ToolCall(tool) if collapsed::collapses(tool, bytes, bodies) => {
            let ids = item.id.len() + item.turn_id.as_deref().map_or(0, str::len);
            (ids + collapsed::shown_bytes(tool)).min(bytes)
        }
        _ => bytes,
    }
}

fn tool_update_interval(item: &Item) -> Duration {
    let bytes = estimated_item_bytes(item, TOOL_UPDATE_SIZE_CAP);
    TOOL_UPDATE_INTERVAL + Duration::from_millis((bytes / TOOL_UPDATE_BYTES_PER_MS) as u64)
}

fn estimated_item_bytes(item: &Item, cap: usize) -> usize {
    let cap = cap.saturating_add(1);
    let mut total = 128usize
        .saturating_add(item.id.len())
        .saturating_add(item.turn_id.as_deref().map_or(0, str::len))
        .min(cap);
    let add = |total: &mut usize, n: usize| {
        *total = total.saturating_add(n).min(cap);
    };
    match &item.kind {
        ItemKind::UserMessage { content } => {
            for block in content {
                match block {
                    ContentBlock::Text { text } => add(&mut total, text.len().saturating_add(32)),
                    ContentBlock::Image {
                        mime_type,
                        data,
                        uri,
                    } => {
                        add(&mut total, mime_type.len().saturating_add(48));
                        if let Some(data) = data {
                            add(&mut total, data.len());
                        }
                        if let Some(uri) = uri {
                            add(&mut total, uri.len());
                        }
                    }
                    ContentBlock::File { path, name } => {
                        add(&mut total, path.len().saturating_add(32));
                        if let Some(name) = name {
                            add(&mut total, name.len());
                        }
                    }
                }
                if total >= cap {
                    return cap;
                }
            }
        }
        ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } => {
            add(&mut total, text.len().saturating_add(32));
        }
        ItemKind::AgentContent { content } => {
            for block in content {
                add(
                    &mut total,
                    match block {
                        ToolContent::Text { text } => text.len(),
                        ToolContent::Image { data, .. } => data.len(),
                        ToolContent::Link { uri, .. } => uri.len(),
                        _ => 0,
                    }
                    .saturating_add(96),
                );
            }
        }
        ItemKind::ToolCall(tool) => {
            add(
                &mut total,
                tool.call_id
                    .len()
                    .saturating_add(tool.title.len())
                    .saturating_add(tool.name.as_deref().map_or(0, str::len))
                    .saturating_add(128),
            );
            if let Some(input) = &tool.input {
                let extra = estimated_json_bytes(input, cap.saturating_sub(total));
                add(&mut total, extra);
            }
            if total < cap {
                if let Some(output) = &tool.output {
                    let extra = estimated_json_bytes(output, cap.saturating_sub(total));
                    add(&mut total, extra);
                }
            }
            for block in &tool.content {
                if total >= cap {
                    return cap;
                }
                match block {
                    ToolContent::Text { text } => add(&mut total, text.len().saturating_add(32)),
                    ToolContent::Diff {
                        path,
                        old_text,
                        new_text,
                        unified,
                    } => {
                        add(&mut total, path.len().saturating_add(64));
                        if let Some(text) = old_text {
                            add(&mut total, text.len());
                        }
                        if let Some(text) = new_text {
                            add(&mut total, text.len());
                        }
                        if let Some(text) = unified {
                            add(&mut total, text.len());
                        }
                    }
                    ToolContent::Terminal {
                        command,
                        cwd,
                        output,
                        ..
                    } => {
                        add(&mut total, output.len().saturating_add(64));
                        if let Some(command) = command {
                            add(&mut total, command.len());
                        }
                        if let Some(cwd) = cwd {
                            add(&mut total, cwd.len());
                        }
                    }
                    ToolContent::Omitted { files, .. } => {
                        for file in files {
                            add(&mut total, file.path.len().saturating_add(48));
                        }
                    }
                    ToolContent::Image { mime_type, data } => {
                        add(
                            &mut total,
                            mime_type
                                .len()
                                .saturating_add(data.len())
                                .saturating_add(48),
                        );
                    }
                    ToolContent::Link { uri, .. } => add(&mut total, uri.len().saturating_add(96)),
                    ToolContent::Unsupported { .. } => add(&mut total, 96),
                }
            }
            for location in &tool.locations {
                add(&mut total, location.path.len().saturating_add(24));
            }
            for child in &tool.child_thread_ids {
                add(&mut total, child.len().saturating_add(4));
            }
        }
        ItemKind::Plan { entries } => {
            for entry in entries {
                add(&mut total, entry.content.len().saturating_add(32));
            }
        }
        ItemKind::Request(request) => {
            add(
                &mut total,
                request
                    .request_id
                    .len()
                    .saturating_add(request.title.len())
                    .saturating_add(request.detail.as_deref().map_or(0, str::len))
                    .saturating_add(256),
            );
        }
        ItemKind::Notice { text, detail, .. } => {
            add(&mut total, text.len().saturating_add(48));
            if let Some(detail) = detail {
                let extra = estimated_json_bytes(detail, cap.saturating_sub(total));
                add(&mut total, extra);
            }
        }
        ItemKind::TurnEnd { .. } => add(&mut total, 128),
    }
    total
}

fn estimated_json_bytes(value: &serde_json::Value, cap: usize) -> usize {
    let mut total = 0usize;
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        let delta = match node {
            serde_json::Value::Null => 4,
            serde_json::Value::Bool(_) => 5,
            serde_json::Value::Number(_) => 12,
            serde_json::Value::String(text) => text.len().saturating_add(2),
            serde_json::Value::Array(items) => {
                stack.extend(items.iter());
                items.len().saturating_add(2)
            }
            serde_json::Value::Object(map) => {
                let mut overhead = 2usize;
                for (key, val) in map {
                    overhead = overhead.saturating_add(key.len()).saturating_add(4);
                    stack.push(val);
                }
                overhead
            }
        };
        total = total.saturating_add(delta);
        if total >= cap {
            return cap;
        }
    }
    total
}

#[cfg(test)]
impl Sessions {
    pub(crate) fn insert_test_status(&self, core: &Arc<Core>, id: &str, status: ThreadStatus) {
        let mut summary = new_summary("codex", id, id.into(), None);
        summary.status = status;
        let state = Timeline::new(summary);
        let thread = self.insert(Arc::new(Thread::new(core, state)));
        thread.state.lock().unwrap().summary.status = status;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str, turn_id: Option<&str>, text: &str) -> ItemDraft {
        ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: turn_id.map(Into::into),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text { text: text.into() }],
            },
        }
    }

    fn user_count(state: &Timeline) -> usize {
        state
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
            .count()
    }

    fn viewed(core: &Arc<Core>, id: &str, bytes: usize) -> Arc<Thread> {
        let mut state = Timeline::new(new_summary("codex", id, id.into(), None));
        state.from_disk = true;
        state.item(user("message", None, &"x".repeat(bytes)));
        core.sessions.insert(Arc::new(Thread::new(core, state)))
    }

    /// Runs maintenance on both sides of the grace period. The paused clock stands still while
    /// the real one, which stamps visits, runs on, hence the margin.
    async fn after_grace(core: &Arc<Core>) {
        core.sessions.maintenance(None).await;
        tokio::time::advance(DORMANT_GRACE * 2).await;
        core.sessions.maintenance(None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn large_transcripts_nobody_views_are_read_again_later() {
        let (_root, core) = test_core();
        let large = DORMANT_BYTES * 3 / 4;
        drop(viewed(&core, "small", 1024));
        drop(viewed(&core, "large", large));
        drop(viewed(&core, "larger", large + 1024));
        let open = viewed(&core, "open", DORMANT_BYTES);
        let sent = viewed(&core, "sent", DORMANT_BYTES);
        sent.state
            .lock()
            .unwrap()
            .record_send(Some(("device".into(), "attempt".into())));
        drop(sent);
        let released = viewed(&core, "released", DORMANT_BYTES);
        released.state.lock().unwrap().generation = 1;
        drop(released);
        let replayed = viewed(&core, "replayed", DORMANT_BYTES);
        replayed.state.lock().unwrap().from_disk = false;
        drop(replayed);
        let kept = |id: &str| core.sessions.get(&format!("codex:{id}")).is_some();

        core.sessions.maintenance(None).await;
        assert!(kept("larger"), "just left");
        after_grace(&core).await;
        assert!(!kept("larger"), "the largest goes first");
        assert!(kept("large"), "the rest fits");
        assert!(kept("small"));
        assert!(kept("open"), "a client views it");
        assert!(kept("sent"), "only this copy knows the message arrived");
        assert!(
            kept("released"),
            "only this copy holds what a session streamed"
        );
        assert!(kept("replayed"), "reading it again would start its agent");

        drop(open);
        after_grace(&core).await;
        assert!(!kept("open"));
        assert!(kept("large"));
    }

    #[test]
    fn deepseek_history_merge_keeps_live_tool_details_and_image_data() {
        let mut state = Timeline::new(new_summary("deepseek", "dsh", "DSH".into(), None));
        let image = |data| ContentBlock::Image {
            mime_type: "image/png".into(),
            data,
            uri: None,
        };
        let request = |id: &str, turn: &str, data| ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: Some(turn.into()),
            kind: ItemKind::UserMessage {
                content: vec![image(data)],
            },
        };
        state.item(request("local-image", "live", Some("live-image".into())));
        let call = verre_proto::ToolCall {
            call_id: "example".into(),
            kind: verre_proto::ToolKind::Edit,
            name: Some("edit".into()),
            title: "Edit the test file".into(),
            status: verre_proto::ToolStatus::Completed,
            input: None,
            output: None,
            content: vec![verre_proto::ToolContent::Text {
                text: "Live detail".into(),
            }],
            locations: vec![verre_proto::ToolLocation {
                path: "test.txt".into(),
                line: Some(1),
            }],
            child_thread_ids: Vec::new(),
        };
        let mut tool = ItemDraft {
            id: "tool:example".into(),
            ts: None,
            turn_id: Some("live".into()),
            kind: ItemKind::ToolCall(call.clone()),
        };
        state.item(tool.clone());
        let ItemKind::ToolCall(stored) = &mut tool.kind else {
            unreachable!()
        };
        stored.kind = verre_proto::ToolKind::Other;
        stored.title = "edit".into();
        stored.status = verre_proto::ToolStatus::Failed;
        stored.locations.clear();
        stored.content.clear();
        tool.turn_id = Some("replay:dsh:1:1".into());
        state.merge_history(vec![
            request("message:user:1", "replay:dsh:1:1", None),
            tool,
        ]);
        assert_eq!(state.items.len(), 2);
        assert_eq!(
            state.items[0].kind,
            request("local-image", "live", Some("live-image".into())).kind
        );
        assert_eq!(state.items[1].kind, ItemKind::ToolCall(call));
    }

    #[test]
    fn store_history_with_its_own_ids_replaces_session_items_once_complete() {
        let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
        let session = |turn: usize, prompt: &str| {
            let turn_id = format!("acp:1:turn:{turn}");
            [
                user(&format!("acp:1:user:{turn}"), Some(&turn_id), prompt),
                assistant(&format!("acp:1:message:{turn}"), Some(&turn_id), "answer"),
                ItemDraft::turn_end(&turn_id, StopReason::EndTurn, None, Some(5), None),
            ]
        };
        let store = |turns: &[&str]| Transcript {
            items: turns
                .iter()
                .enumerate()
                .flat_map(|(index, prompt)| {
                    let turn_id = format!("turn-{index}");
                    let step_id = format!("step-{index}");
                    [
                        user(&step_id, Some(&turn_id), prompt),
                        assistant(&format!("{step_id}-text"), Some(&turn_id), "answer"),
                        ItemDraft::turn_end(&step_id, StopReason::EndTurn, None, None, None),
                    ]
                })
                .collect(),
            store_ids: true,
            ..Transcript::default()
        };
        for item in session(1, "first").into_iter().chain(session(2, "second")) {
            state.item(item);
        }
        state.session_items = true;
        let seq = state.seq;

        assert!(state.store_behind(&store(&["first"])));
        assert!(!state.store_behind(&Transcript {
            store_ids: false,
            ..store(&["first"])
        }));
        let mut unanswered = store(&["first", "second"]);
        unanswered.items.truncate(4);
        assert!(
            state.store_behind(&unanswered),
            "the last answer is not stored yet"
        );
        let complete = store(&["first", "second"]);
        assert!(!state.store_behind(&complete));
        state.rebuild(complete.clone());
        assert_eq!(
            state.seq,
            seq + 1,
            "the skipped number makes clients reopen"
        );
        assert!(!state.session_items);
        let ids: Vec<_> = state.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "step-0",
                "step-0-text",
                "step-0:end",
                "step-1",
                "step-1-text",
                "step-1:end"
            ]
        );
        assert_eq!(user_count(&state), 2);
        assert_eq!(state.items[3].turn_id.as_deref(), Some("turn-1"));
        assert!(!state.store_behind(&store(&["first"])));
        assert!(state.merge_history(complete.items).is_empty());
    }
    #[test]
    fn turns_list_each_prompt_with_its_last_answer() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("u1", Some("turn-1"), "  first\n question  "));
        state.item(assistant("a1", Some("turn-1"), "thinking out loud"));
        state.item(assistant("a2", Some("turn-1"), "final answer"));
        state.item(user("u2", Some("turn-2"), &"long ".repeat(60)));
        let turns = state.turns().turns;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].item_id, "u1");
        assert_eq!(turns[0].prompt, "first question");
        assert_eq!(turns[0].reply.as_deref(), Some("final answer"));
        assert!(turns[0].ordinal < turns[1].ordinal);
        assert_eq!(turns[1].reply, None);
        assert_eq!(turns[1].prompt.chars().count(), 161);
        assert!(turns[1].prompt.ends_with('…'));
    }

    #[test]
    fn history_user_message_reuses_live_local_id() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-user:1", None, "question"));
        state.item(user("local-user:2", None, "second"));
        let events = state.merge_history(vec![
            user("native-1", Some("turn-1"), "question"),
            user("native-2", Some("turn-2"), "second"),
        ]);
        assert_eq!(user_count(&state), 2);
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .all(|event| matches!(event, ThreadEvent::ItemUpdated { .. })));
        assert_eq!(state.items[0].id, "local-user:1");
        assert_eq!(state.items[0].turn_id.as_deref(), Some("turn-1"));
    }

    #[test]
    fn identical_history_user_messages_are_each_matched_once() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-user:1", None, "again"));
        state.merge_history(vec![
            user("native-1", Some("turn-1"), "again"),
            user("native-2", Some("turn-2"), "again"),
        ]);
        assert_eq!(user_count(&state), 2);
    }

    #[test]
    fn acp_replay_aligns_repeated_turns_by_order_and_keeps_live_completion() {
        let mut state = Timeline::new(new_summary("kiro", "session", "Test".into(), None));
        let items = |prefix: &str, duration_ms| {
            (0..2)
                .flat_map(|index| {
                    let turn = format!("{prefix}:{index}");
                    [
                        user(&format!("{turn}:user"), Some(&turn), "Repeat"),
                        ItemDraft {
                            id: format!("{turn}:answer"),
                            turn_id: Some(turn.clone()),
                            ts: None,
                            kind: ItemKind::AgentMessage {
                                text: "Done".into(),
                                streaming: false,
                                phase: None,
                            },
                        },
                        ItemDraft::turn_end(&turn, StopReason::EndTurn, None, duration_ms, None),
                    ]
                })
                .collect::<Vec<_>>()
        };
        for item in items("acp:live", Some(42)) {
            state.item(item);
        }
        let mut replay = items("replay:stored", None);
        replay.push(user("external", Some("replay:external"), "New"));
        assert_eq!(state.merge_history(replay.clone()).len(), 1);
        assert!(state.merge_history(replay).is_empty());
        assert_eq!(state.items.len(), 7);
        assert!(matches!(
            state.items[2].kind,
            ItemKind::TurnEnd {
                duration_ms: Some(42),
                ..
            }
        ));
        assert!(matches!(
            state.items[5].kind,
            ItemKind::TurnEnd {
                duration_ms: Some(42),
                ..
            }
        ));
    }

    fn assistant(id: &str, turn_id: Option<&str>, text: &str) -> ItemDraft {
        ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: turn_id.map(Into::into),
            kind: ItemKind::AgentMessage {
                text: text.into(),
                streaming: false,
                phase: None,
            },
        }
    }

    #[test]
    fn consecutive_identical_user_messages_stay_deduped_across_rescans() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-user:1", None, "ping"));
        state.item(user("local-user:2", None, "ping"));

        let first_rescan = vec![
            user("native-1", Some("turn-1"), "ping"),
            user("native-2", Some("turn-2"), "ping"),
        ];
        assert_eq!(state.merge_history(first_rescan.clone()).len(), 2);
        assert_eq!(user_count(&state), 2);
        assert!(state.merge_history(first_rescan).is_empty());

        let full_rescan = vec![
            user("native-1", Some("turn-1"), "ping"),
            user("native-2", Some("turn-2"), "ping"),
            user("native-3", Some("turn-3"), "ping"),
        ];
        assert_eq!(state.merge_history(full_rescan.clone()).len(), 1);
        assert_eq!(user_count(&state), 3);
        assert!(state.merge_history(full_rescan).is_empty());
    }

    #[test]
    fn steer_consecutive_user_messages_and_synthetic_turn_ids_reconcile() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-1", Some("live-turn-1"), "start"));
        state.item(user("local-2", Some("live-turn-1"), "steer"));

        let history = vec![
            user("native-u1", Some("turn-1"), "start"),
            user("native-u2", Some("turn-1"), "steer"),
            assistant("native-a1", Some("turn-1"), "handled both"),
        ];
        let events = state.merge_history(history.clone());
        assert_eq!(events.len(), 3);
        assert_eq!(user_count(&state), 2);
        assert_eq!(state.items.len(), 3);
        assert_eq!(state.items[0].id, "local-1");
        assert_eq!(state.items[1].id, "local-2");
        assert_eq!(state.items[0].turn_id.as_deref(), Some("turn-1"));
        assert_eq!(state.items[1].turn_id.as_deref(), Some("turn-1"));
        assert!(state.merge_history(history).is_empty());
    }

    #[test]
    fn a_rate_limit_report_keeps_the_context_read_from_history() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        let context = |used| {
            Some(TokenUsage {
                context_used: Some(used),
                context_window: Some(100),
                ..TokenUsage::default()
            })
        };
        state.merge_history_usage(ThreadUsage {
            last_turn: context(50),
            total: context(50),
            ..ThreadUsage::default()
        });
        state.report_usage(ThreadUsage::default());
        assert_eq!(state.usage.last_turn, context(50));
        assert_eq!(state.usage.total, context(50));
        state.report_usage(ThreadUsage {
            last_turn: context(60),
            ..ThreadUsage::default()
        });
        assert_eq!(state.usage.last_turn, context(60));
    }

    #[test]
    fn detach_rescan_preserves_live_turn_end_metadata_when_history_omits_it() {
        let mut state = Timeline::new(new_summary("claude", "c1", "c1".into(), None));
        let usage = TokenUsage {
            input: Some(100),
            cached_input: None,
            output: Some(25),
            reasoning: None,
            context_used: Some(125),
            context_window: Some(200_000),
            context_percent: None,
        };
        state.item(ItemDraft {
            id: "u1".into(),
            ts: Some(1000),
            turn_id: Some("t1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text { text: "hi".into() }],
            },
        });
        state.item(ItemDraft::turn_end(
            "t1",
            StopReason::EndTurn,
            Some(2000),
            Some(320),
            Some(usage.clone()),
        ));

        let events = state.merge_history(vec![
            user("u1", Some("t1"), "hi"),
            ItemDraft::turn_end("t1", StopReason::EndTurn, None, None, None),
        ]);
        assert!(events.is_empty());
        assert_eq!(state.items[0].ts, Some(1000));
        assert_eq!(state.items[1].ts, Some(2000));
        assert!(matches!(
            &state.items[1].kind,
            ItemKind::TurnEnd {
                duration_ms: Some(320),
                usage: Some(u),
                ..
            } if *u == usage
        ));
    }

    #[test]
    fn updating_earlier_error_turn_end_does_not_overwrite_latest_idle_status() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("u1", Some("t1"), "first"));
        state.item(ItemDraft::turn_end(
            "t1",
            StopReason::Error,
            Some(1000),
            None,
            None,
        ));
        state.item(user("u2", Some("t2"), "second"));
        state.item(ItemDraft::turn_end(
            "t2",
            StopReason::EndTurn,
            Some(2000),
            Some(50),
            None,
        ));
        state.update_status();
        assert_eq!(state.summary.status, ThreadStatus::Idle);

        state.merge_history(vec![
            user("u1", Some("t1"), "first"),
            ItemDraft::turn_end("t1", StopReason::Error, Some(1000), Some(12), None),
            user("u2", Some("t2"), "second"),
            ItemDraft::turn_end("t2", StopReason::EndTurn, Some(2000), Some(50), None),
        ]);
        state.update_status();
        assert_eq!(state.summary.status, ThreadStatus::Idle);
    }

    #[test]
    fn live_reused_turn_end_id_still_marks_thread_idle() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(ItemDraft::turn_end(
            "end",
            StopReason::EndTurn,
            Some(1000),
            None,
            None,
        ));
        state.item(ItemDraft::turn_end(
            "interrupt",
            StopReason::Cancelled,
            Some(1500),
            None,
            None,
        ));
        state.status = ThreadStatus::Running;
        state.update_status();
        assert_eq!(state.summary.status, ThreadStatus::Running);

        state.item(ItemDraft::turn_end(
            "end",
            StopReason::EndTurn,
            Some(2000),
            Some(40),
            None,
        ));
        state.update_status();
        assert_eq!(state.status, ThreadStatus::Idle);
        assert_eq!(state.summary.status, ThreadStatus::Idle);
    }

    /// A session that does nothing; a stuck one never finishes detaching.
    #[derive(Default)]
    struct Quiet {
        stuck: bool,
        unresumable: bool,
    }

    #[verre_agent_api::async_trait]
    impl Session for Quiet {
        fn native_id(&self) -> &str {
            "c1"
        }

        fn resumable(&self) -> bool {
            !self.unresumable
        }

        async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
            Ok(())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
            unreachable!()
        }

        async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
            Ok(())
        }

        async fn detach(&self) {
            if self.stuck {
                std::future::pending::<()>().await;
            }
        }

        fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
            Arc::new(verre_agent_api::WireLog::new(1024))
        }
    }

    #[test]
    fn find_skips_what_is_drawn_rather_than_written() {
        let body = searchable_markdown(
            "x $x^2$ and \\(x\\) costs $5 or $10\n\n$$\nx=1\n$$\n\n\\[\nx\n\\]\n\n\
             ```mermaid\nx --> y\n```\n\n```math\nx\n```\n\n`\\(x\\)`\n\n```js\nx\n```",
        );
        assert_eq!(body.matches('x').count(), 3, "{body:?}");
        assert!(body.contains("$5 or $10"));

        for prose in [
            "echo $PATH:$HOME",
            "costs $100/$200 per month",
            "set $A=$B now",
            "$5,$10",
            r"a \$x$ and \\(x\\)",
            "cost $$ here\n\nand $$ there",
        ] {
            let body = searchable_markdown(prose);
            for word in prose.split([' ', '\n', '\\']).filter(|w| !w.is_empty()) {
                assert!(body.contains(word), "{prose:?} lost {word:?}: {body:?}");
            }
        }
        let quoted = searchable_markdown("> $$\n> y\n> $$\n\n  $$\ny\n\ny\n  $$\n\n- \\(y\\)");
        assert!(!quoted.contains('y'), "{quoted:?}");

        let nested =
            searchable_markdown("1. step\n   - sub:\n\n     $$\n     q\n\n     q\n     $$");
        assert!(!nested.contains('q'), "{nested:?}");
        let indented = searchable_markdown("text\n\n    $$\n    q\n    $$");
        assert_eq!(indented.matches('q').count(), 1, "{indented:?}");

        let table = searchable_markdown("| a | b |\n|---|---|\n| total $u | v$ end |\n| $q$ | 2 |");
        assert!(table.contains("$u") && table.contains("v$"), "{table:?}");
        assert!(!table.contains('q'), "{table:?}");

        let url = searchable_markdown("see http://x.test/$u$ and [v](http://x.test/$w$/z) now");
        assert!(url.contains("http://x.test/$u$"), "{url:?}");
    }

    #[test]
    fn find_visible_text_and_page_both_directions() {
        let body = searchable_markdown("a **bold** [label](https://hidden.test) and `x_y`");
        assert!(body.contains("a bold label and x_y"));
        assert!(!body.contains("hidden.test"));
        let (_root, core) = test_core();
        let mut state = Timeline::new(new_summary("fake", "test", "test".into(), None));
        for i in 1..=10 {
            state.item(user(&i.to_string(), None, "message"));
        }
        let thread = Thread::new(&core, state);
        let older = thread.items(7, None, Some(2), Bodies::All);
        assert_eq!(older.items[0].ordinal, 5);
        assert!(older.has_more);
        let newer = thread.items(7, Some(2), Some(2), Bodies::All);
        assert_eq!(newer.items[0].ordinal, 3);
        assert!(newer.has_more);
        assert!(!thread.items(7, Some(4), Some(2), Bodies::All).has_more);
        assert!(thread
            .items(7, Some(9), Some(2), Bodies::All)
            .items
            .is_empty());
    }

    #[test]
    fn pictures_and_read_tags_are_not_searched() {
        let body = searchable_markdown(
            "a ![needle](x.png) b <img src=\"needle.png\"> <b>bold</b> <nav>shown</nav>\n\n\
             <details>\n<summary>more</summary>\n\nrest\n\n</details>",
        );
        for hidden in ["needle", "<b>", "summary", "details"] {
            assert!(!body.contains(hidden), "{hidden}: {body}");
        }
        for shown in ["bold", "<nav>", "more", "rest"] {
            assert!(body.contains(shown), "{shown}: {body}");
        }
        for alone in ["the <summary> element", "a <details> b", "<a> c", "<img> d"] {
            assert!(searchable_markdown(alone).contains(alone), "{alone}");
        }
    }

    fn step(id: &str, call: Value) -> ItemDraft {
        let mut kind = json!({
            "type": "tool_call", "callId": id, "kind": "execute", "name": null, "title": "Step",
            "status": "completed", "input": null, "output": null, "content": [],
            "locations": [], "childThreadIds": [],
        });
        for (key, value) in call.as_object().unwrap() {
            kind[key] = value.clone();
        }
        ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: None,
            kind: serde_json::from_value(kind).unwrap(),
        }
    }

    #[test]
    fn find_reads_what_a_step_was_asked_but_not_what_it_answered() {
        let (_root, core) = test_core();
        let mut state = Timeline::new(new_summary("fake", "steps", "steps".into(), None));
        state.item(step("title", json!({"title": "npm run Needle needle"})));
        state.item(step(
            "command",
            json!({"input": {"command": ["bash", "-lc", "cat needle"]}}),
        ));
        state.item(step(
            "file",
            json!({"kind": "edit", "content": [
                {"type": "diff", "path": "/w/src/needle.rs", "oldText": null, "newText": "x"}
            ]}),
        ));
        state.item(step(
            "output",
            json!({"output": "needle", "content": [{"type": "text", "text": "needle"}]}),
        ));
        let thread = Thread::new(&core, state);
        // Neither a shell wrapper nor the folder of a file is on screen.
        assert!(thread.find("bash").matches.is_empty());
        let found = thread.find("needle").matches;
        let found: Vec<_> = found
            .iter()
            .map(|found| (found.item_id.as_str(), found.count))
            .collect();
        assert_eq!(found, [("title", 1), ("command", 1), ("file", 1)]);
    }

    #[tokio::test]
    async fn a_file_is_opened_where_the_agent_worked() {
        let (root, core) = test_core();
        let root = crate::files::normalize(root.path());
        let (main, tree) = (root.join("main"), root.join("tree"));
        for (dir, text) in [(&main, "old"), (&tree, "new")] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src").join("a.txt"), text).unwrap();
        }
        let cwd = main.to_string_lossy().into_owned();
        let mut state = Timeline::new(new_summary(
            "fake",
            "tree",
            "tree".into(),
            Some(cwd.clone()),
        ));
        let path = tree.join("src").join("a.txt");
        state.item(step(
            "edit",
            json!({"kind": "edit", "locations": [{"path": path, "line": null}]}),
        ));
        let id = state.summary.id.clone();
        core.sessions.insert(Arc::new(Thread::new(&core, state)));
        let read = |thread_id: Option<String>, remote| {
            core.read_workspace_file(
                WorkspaceFileParams {
                    cwd: cwd.clone(),
                    path: "src/a.txt".into(),
                    workspace_only: None,
                    line: None,
                    thread_id,
                },
                remote,
            )
        };
        let found = read(Some(id.clone()), false).await.unwrap();
        assert_eq!(found.resolved_path, path.to_string_lossy());
        let plain = read(None, false).await.unwrap();
        assert_eq!(
            plain.resolved_path,
            main.join("src").join("a.txt").to_string_lossy()
        );
    }

    #[test]
    fn a_page_of_collapsed_calls_reaches_its_item_limit() {
        let (_root, core) = test_core();
        let mut state = Timeline::new(new_summary("fake", "calls", "calls".into(), None));
        for i in 0..600 {
            state.item(ItemDraft {
                id: format!("toolu_{i:024}"),
                ts: Some(i),
                turn_id: Some("turn".into()),
                kind: ItemKind::ToolCall(ToolCall {
                    call_id: format!("toolu_{i:024}"),
                    kind: ToolKind::Execute,
                    name: Some("Bash".into()),
                    title: "Run the tests of the changed crate and show what failed".into(),
                    status: ToolStatus::Completed,
                    input: None,
                    output: None,
                    content: vec![ToolContent::Text {
                        text: "x".repeat(8 * 1024),
                    }],
                    locations: Vec::new(),
                    child_thread_ids: Vec::new(),
                }),
            });
        }
        let thread = Thread::new(&core, state);
        let page = thread.items(u64::MAX, None, Some(500), Bodies::None);
        assert_eq!(page.items.len(), 500);
        let sent = serde_json::to_vec(&page).unwrap().len();
        assert!(sent <= PAGE_BYTE_BUDGET, "sent {sent} bytes");
        assert!(
            sent * 2
                > page
                    .items
                    .iter()
                    .map(|item| page_item_bytes(item, Bodies::None))
                    .sum()
        );
    }

    #[test]
    fn paging_bounds_bytes_and_always_makes_progress() {
        let (_root, core) = test_core();
        let mut state = Timeline::new(new_summary("fake", "big", "big".into(), None));
        let chunk = "x".repeat(200 * 1024);
        let giant = "y".repeat(PAGE_BYTE_BUDGET + 64 * 1024);
        for i in 1..=4 {
            state.item(ItemDraft {
                id: format!("m{i}"),
                ts: Some(i),
                turn_id: None,
                kind: ItemKind::AgentMessage {
                    text: chunk.clone(),
                    streaming: false,
                    phase: None,
                },
            });
        }
        state.item(ItemDraft {
            id: "giant".into(),
            ts: Some(5),
            turn_id: None,
            kind: ItemKind::AgentMessage {
                text: giant,
                streaming: false,
                phase: None,
            },
        });
        let thread = Thread::new(&core, state);

        // Newest item alone exceeds the budget, so the first page still returns it and marks has_more.
        let first = thread.snapshot(Some(200), Bodies::All);
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].id, "giant");
        assert!(first.has_more);

        // Next backward page packs two 200 KiB items (~400 KiB <= 512 KiB) and stops before the third.
        let second = thread.items(first.items[0].ordinal, None, Some(200), Bodies::All);
        assert_eq!(second.items.len(), 2);
        assert_eq!(second.items[0].id, "m3");
        assert_eq!(second.items[1].id, "m4");
        assert!(second.has_more);

        // Remaining two items finish the history.
        let third = thread.items(second.items[0].ordinal, None, Some(200), Bodies::All);
        assert_eq!(third.items.len(), 2);
        assert_eq!(third.items[0].id, "m1");
        assert_eq!(third.items[1].id, "m2");
        assert!(!third.has_more);

        // Forward paging applies the same budget and still returns a single oversized item.
        let forward_one = thread.items(u64::MAX, Some(0), Some(200), Bodies::All);
        assert_eq!(forward_one.items.len(), 2);
        assert_eq!(forward_one.items[0].id, "m1");
        assert_eq!(forward_one.items[1].id, "m2");
        assert!(forward_one.has_more);

        let forward_two = thread.items(
            u64::MAX,
            Some(forward_one.items[1].ordinal),
            Some(200),
            Bodies::All,
        );
        assert_eq!(forward_two.items.len(), 2);
        assert_eq!(forward_two.items[0].id, "m3");
        assert_eq!(forward_two.items[1].id, "m4");
        assert!(forward_two.has_more);

        let forward_giant = thread.items(
            u64::MAX,
            Some(forward_two.items[1].ordinal),
            Some(200),
            Bodies::All,
        );
        assert_eq!(forward_giant.items.len(), 1);
        assert_eq!(forward_giant.items[0].id, "giant");
        assert!(!forward_giant.has_more);
    }

    #[test]
    fn collapsed_pages_leave_finished_tool_bodies_to_be_read_on_demand() {
        let (_root, core) = test_core();
        let mut state = Timeline::new(new_summary("fake", "tools", "tools".into(), None));
        let output = "log line\n".repeat(32 * 1024);
        for i in 1..=60 {
            state.item(ItemDraft {
                id: format!("t{i}"),
                ts: Some(i),
                turn_id: None,
                kind: ItemKind::ToolCall(ToolCall {
                    call_id: format!("t{i}"),
                    kind: ToolKind::Execute,
                    name: Some("Bash".into()),
                    title: "cargo test".into(),
                    status: if i == 60 {
                        ToolStatus::InProgress
                    } else {
                        ToolStatus::Completed
                    },
                    input: None,
                    output: None,
                    content: vec![ToolContent::Terminal {
                        command: None,
                        cwd: None,
                        output: if i == 59 { "ok".into() } else { output.clone() },
                        exit_code: Some(0),
                    }],
                    locations: Vec::new(),
                    child_thread_ids: Vec::new(),
                }),
            });
        }
        let thread = Thread::new(&core, state);
        let omitted = |item: &Item| {
            matches!(&item.kind, ItemKind::ToolCall(tool)
                if matches!(tool.content[..], [ToolContent::Omitted { exit_code: Some(0), .. }]))
        };

        let opened = thread.snapshot(Some(200), Bodies::Running);
        assert_eq!(opened.items.len(), 60);
        assert!(!opened.has_more);
        assert!(opened.items[..58].iter().all(omitted));
        assert!(!opened.items[58..].iter().any(omitted));
        assert!(serde_json::to_vec(&opened.items[..58]).unwrap().len() < 32 * 1024);

        let older = thread.items(59, None, Some(200), Bodies::Running);
        assert_eq!(older.items, opened.items[..58]);
        let forward = thread.items(59, Some(0), Some(200), Bodies::Running);
        assert_eq!(forward.items, opened.items[..58]);

        let full = thread.items(59, None, Some(1), Bodies::All).items.remove(0);
        assert!(!omitted(&full));
        assert_eq!(thread.full_item("t58").unwrap(), full);
        assert_eq!(
            thread.full_item("gone").unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn a_client_that_reads_bodies_on_demand_is_sent_none() {
        use crate::server::{LocalConnection, LocalFrame, Server};
        use serde_json::Value;
        async fn answer(connection: &mut LocalConnection, method: &str, params: Value) -> Value {
            let request = RpcRequest {
                id: 1,
                method: method.into(),
                params,
            };
            connection.requests.send(request).await.unwrap();
            loop {
                if let LocalFrame::Response(response) = connection.frames.recv().await.unwrap() {
                    assert!(response.error.is_none(), "{:?}", response.error);
                    return response.result.unwrap();
                }
            }
        }
        async fn event(connection: &mut LocalConnection) -> Value {
            loop {
                if let LocalFrame::Event(event) = connection.frames.recv().await.unwrap() {
                    if matches!(&*event, ServerEvent::Thread { .. }) {
                        return serde_json::to_value(&*event).unwrap()["data"]["event"]["item"]
                            .take();
                    }
                }
            }
        }

        let (_root, core) = test_core();
        let (thread, generation) = attached(&core);
        core.sessions.insert(thread.clone());
        let id = thread.summary().id;
        let task = |steps: usize, status| {
            let steps: Vec<_> = (0..steps)
                .map(|n| {
                    serde_json::json!({"id": n, "kind": {"type": "tool_call",
                        "title": format!("step {n}"), "output": "x".repeat(4096)}})
                })
                .collect();
            SessionEvent::Item(ItemDraft {
                id: "task".into(),
                ts: Some(1),
                turn_id: None,
                kind: ItemKind::ToolCall(ToolCall {
                    call_id: "task".into(),
                    kind: ToolKind::Agent,
                    name: Some("Task".into()),
                    title: "Review".into(),
                    status,
                    input: None,
                    output: Some(serde_json::json!({ "subagentItems": steps })),
                    content: Vec::new(),
                    locations: Vec::new(),
                    child_thread_ids: Vec::new(),
                }),
            })
        };
        thread.handle(generation, task(100, ToolStatus::InProgress));

        let server = Server::bind(core.clone(), Some(0)).await.unwrap();
        let local = server.local();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopped.await;
        }));
        let hello = |on_demand: bool| {
            serde_json::json!({"clientName": "test", "protocolVersion": PROTOCOL_VERSION,
                "bodiesOnDemand": on_demand})
        };
        let open = serde_json::json!({ "threadId": id, "collapsed": true });
        let (mut lean, mut full) = (local.connect(), local.connect());
        answer(&mut lean, "app.hello", hello(true)).await;
        answer(&mut full, "app.hello", hello(false)).await;

        let opened = answer(&mut lean, "threads.open", open.clone()).await;
        let omitted = &opened["items"][0]["content"][0];
        assert_eq!(omitted["type"], "omitted");
        assert_eq!(omitted["subagent"], true);
        assert_eq!(omitted["activity"], "step 99");
        assert!(opened.to_string().len() < 4096);
        let whole = answer(&mut full, "threads.open", open).await;
        assert!(whole.to_string().len() > 400 * 1024);

        for (steps, status, activity) in [
            (101, ToolStatus::InProgress, serde_json::json!("step 100")),
            (102, ToolStatus::Completed, Value::Null),
        ] {
            thread.handle(generation, task(steps, status));
            thread.state.lock().unwrap().send_held_tools(&core);
            let short = event(&mut lean).await;
            assert_eq!(short["content"][0]["type"], "omitted");
            assert_eq!(short["content"][0]["activity"], activity);
            assert!(short.to_string().len() < 1024);
            let long = event(&mut full).await;
            assert_eq!(
                long["output"]["subagentItems"].as_array().unwrap().len(),
                steps
            );
            let read = serde_json::json!({ "threadId": id, "itemId": "task" });
            let read = answer(&mut lean, "threads.item", read).await;
            assert_eq!(read["item"], long);
        }
        let _ = stop.send(());
        serving.await.unwrap().unwrap();
    }

    fn test_core() -> (tempfile::TempDir, Arc<Core>) {
        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        (root, Core::new(home, crate::registry::Registry::default()))
    }

    /// A thread with a session attached, and the generation its events carry.
    fn attached(core: &Arc<Core>) -> (Arc<Thread>, u64) {
        attached_to(core, Quiet::default())
    }

    fn attached_to(core: &Arc<Core>, session: Quiet) -> (Arc<Thread>, u64) {
        let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
        state.session = Some(Arc::new(session));
        state.summary.live = true;
        let generation = state.generation;
        (Arc::new(Thread::new(core, state)), generation)
    }

    fn options(ids: &[&str], model: &str) -> Vec<ConfigOption> {
        ids.iter()
            .map(|id| {
                let (category, value) = if *id == "model" {
                    ("model", model)
                } else {
                    ("other", "default")
                };
                serde_json::from_value(serde_json::json!({
                    "id": id, "name": id, "category": category, "currentValue": value,
                    "choices": [
                        {"name": "Pro", "value": "pro"},
                        {"name": "Flash", "value": "flash"},
                        {"name": "Default", "value": "default"}
                    ]
                }))
                .unwrap()
            })
            .collect()
    }

    /// An agent that takes messages while it works, and echoes them like a live session.
    #[derive(Default)]
    struct Asker {
        replies: Mutex<Vec<(String, RequestResolution)>>,
        sent: Mutex<Vec<String>>,
        refuse: std::sync::atomic::AtomicBool,
        thread: Mutex<Option<(std::sync::Weak<Thread>, u64)>>,
    }

    #[verre_agent_api::async_trait]
    impl Session for Asker {
        fn native_id(&self) -> &str {
            "c1"
        }
        async fn send(&self, content: Vec<ContentBlock>) -> Result<()> {
            if self.refuse.load(Ordering::Relaxed) {
                return Err(internal("refused"));
            }
            let [ContentBlock::Text { text }] = content.as_slice() else {
                panic!("expected one text block");
            };
            let mut sent = self.sent.lock().unwrap();
            sent.push(text.clone());
            let (thread, generation) = self.thread.lock().unwrap().clone().unwrap();
            thread.upgrade().unwrap().handle(
                generation,
                SessionEvent::Item(user(&format!("sent-{}", sent.len()), None, text)),
            );
            Ok(())
        }
        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }
        async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
            unreachable!()
        }
        async fn respond(&self, id: &str, resolution: RequestResolution) -> Result<()> {
            if self.refuse.load(Ordering::Relaxed) {
                return Err(internal("refused"));
            }
            self.replies
                .lock()
                .unwrap()
                .push((id.to_owned(), resolution));
            Ok(())
        }
        async fn detach(&self) {}
        fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
            Arc::new(verre_agent_api::WireLog::new(1024))
        }
    }

    #[verre_agent_api::async_trait]
    impl verre_agent_api::Agent for Asker {
        fn id(&self) -> &str {
            "codex"
        }
        fn snapshot(&self) -> Option<AgentInfo> {
            let mut info = crate::registry::disabled_info("codex");
            info.installed = true;
            info.capabilities.mid_turn_input = true;
            Some(info)
        }
        async fn info(&self) -> AgentInfo {
            self.snapshot().unwrap()
        }
        async fn authenticate(&self, _: &str) -> Result<AuthenticateResult> {
            unreachable!()
        }
        async fn options(
            &self,
            _: Option<&Path>,
            _: &BTreeMap<String, String>,
        ) -> Result<verre_agent_api::AgentOptions> {
            unreachable!()
        }
        async fn list(&self, _: Option<String>) -> Result<verre_agent_api::SessionPage> {
            unreachable!()
        }
        async fn read(&self, _: &str, _: Option<&Path>) -> Result<Transcript> {
            unreachable!()
        }
        async fn start(
            &self,
            _: StartRequest,
            _: verre_agent_api::EventSink,
        ) -> Result<Arc<dyn Session>> {
            unreachable!()
        }
        async fn attach(
            &self,
            _: &str,
            _: Option<&Path>,
            _: verre_agent_api::EventSink,
        ) -> Result<Arc<dyn Session>> {
            Err(AgentError::new(ErrorCode::NotResumable, "gone"))
        }
        async fn shutdown(&self) {}
    }

    #[test]
    fn a_watched_turn_keeps_the_settings_shown_when_it_began() {
        let (_root, _core, thread, _) = asking(&[]);
        let options = |model: &str, effort: &str| {
            let option = |id: &str, category, value: &str| ConfigOption {
                id: id.into(),
                name: id.into(),
                description: None,
                category,
                current_value: value.into(),
                choices: Vec::new(),
            };
            SessionEvent::Options(vec![
                option("model", ConfigCategory::Model, model),
                option("effort", ConfigCategory::ThoughtLevel, effort),
            ])
        };
        let turn = |id: &str, model: Option<&str>| {
            thread.handle(0, SessionEvent::Status(ThreadStatus::Running));
            thread.handle(0, options("later", "low"));
            thread.handle(
                0,
                SessionEvent::Item(
                    ItemDraft::turn_end(id, StopReason::EndTurn, None, None, None).with_run(
                        TurnRun {
                            model: model.map(Into::into),
                            ..TurnRun::default()
                        },
                    ),
                ),
            );
            thread.handle(0, SessionEvent::Status(ThreadStatus::Idle));
            let state = thread.state.lock().unwrap();
            let ItemKind::TurnEnd { run, .. } = &state.items.last().unwrap().kind else {
                panic!("expected the end of the turn");
            };
            (run.model.clone(), run.effort.clone())
        };
        turn("t0", None);
        thread.handle(0, options("first", "high"));
        let some = |value: &str| Some(value.to_owned());
        assert_eq!(turn("t1", None), (some("first"), some("high")));
        // What the agent reports itself wins, and "default" names nothing.
        thread.handle(0, options("first", "default"));
        assert_eq!(turn("t2", Some("native")), (some("native"), None));
    }

    /// A running thread whose agent asked `ids` without waiting, each a request with two questions.
    fn asking(ids: &[&str]) -> (tempfile::TempDir, Arc<Core>, Arc<Thread>, Arc<Asker>) {
        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let registry = crate::registry::Registry::new([
            Arc::new(Asker::default()) as Arc<dyn verre_agent_api::Agent>
        ])
        .unwrap();
        let core = Core::new(home, registry);
        let session = Arc::new(Asker::default());
        let mut state = Timeline::new(new_summary("codex", "c1", "c1".into(), None));
        state.session = Some(session.clone());
        state.summary.live = true;
        let thread = Arc::new(Thread::new(&core, state));
        *session.thread.lock().unwrap() = Some((Arc::downgrade(&thread), 0));
        thread.handle(0, SessionEvent::Status(ThreadStatus::Running));
        for id in ids {
            let questions = ["Which branch?", "Push it?"]
                .iter()
                .enumerate()
                .map(|(index, text)| Question {
                    id: index.to_string(),
                    header: None,
                    text: (*text).into(),
                    choices: Vec::new(),
                    multi_select: false,
                    allow_free_text: true,
                    required: true,
                    format: None,
                    suggested: Vec::new(),
                })
                .collect();
            thread.handle(
                0,
                SessionEvent::Item(ItemDraft {
                    id: (*id).into(),
                    ts: None,
                    turn_id: Some("t1".into()),
                    kind: ItemKind::Request(InteractionRequest {
                        request_id: (*id).into(),
                        call_id: None,
                        title: "Question".into(),
                        detail: None,
                        content: Vec::new(),
                        body: RequestBody::Questions { questions },
                        blocking: false,
                        can_auto_deny: false,
                        can_auto_allow: false,
                        auto_allowed: false,
                        expires_at: None,
                        resolution: None,
                    }),
                }),
            );
        }
        (root, core, thread, session)
    }

    fn set_auto_deny(core: &Core, thread: &Arc<Thread>, enabled: bool) {
        let id = thread.summary().id;
        core.home
            .change_state(|s| s.threads.entry(id).or_default().auto_deny = enabled)
            .unwrap();
        assert_eq!(thread.overlay_changed().auto_deny, enabled);
    }

    fn set_auto_allow(core: &Core, thread: &Arc<Thread>, enabled: bool) {
        core.sessions.insert(thread.clone());
        let updated = core
            .update_thread(ThreadUpdateParams {
                thread_id: thread.summary().id,
                title: None,
                archived: None,
                pinned: None,
                auto_deny: None,
                auto_allow: Some(enabled),
            })
            .unwrap();
        assert_eq!(updated.auto_allow, enabled);
    }

    fn tool_request(thread: &Arc<Thread>, id: &str, native: Option<i64>) {
        approval(thread, id, native, false);
    }

    fn approval(thread: &Arc<Thread>, id: &str, native: Option<i64>, can_auto_allow: bool) {
        thread.handle(
            0,
            SessionEvent::Item(ItemDraft {
                id: id.into(),
                ts: None,
                turn_id: Some("t1".into()),
                kind: ItemKind::Request(InteractionRequest {
                    request_id: id.into(),
                    call_id: None,
                    title: "Run tool?".into(),
                    detail: None,
                    content: Vec::new(),
                    body: RequestBody::Permission {
                        options: vec![PermissionOption {
                            id: "once".into(),
                            label: "Allow once".into(),
                            kind: PermissionOptionKind::AllowOnce,
                        }],
                    },
                    blocking: true,
                    can_auto_deny: native.is_none(),
                    can_auto_allow,
                    auto_allowed: false,
                    expires_at: native,
                    resolution: None,
                }),
            }),
        );
    }

    fn deadline(thread: &Thread, id: &str) -> Option<i64> {
        let state = thread.state.lock().unwrap();
        let ItemKind::Request(request) = &state.items[state.by_id[id]].kind else {
            unreachable!()
        };
        request.expires_at
    }

    async fn elapse(seconds: u64) {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
    }

    #[tokio::test(start_paused = true)]
    async fn auto_deny_is_opt_in_and_never_affects_questions_or_native_timers() {
        let (_root, core, thread, session) = asking(&["q"]);
        tool_request(&thread, "r", None);
        tool_request(&thread, "native", Some(42));
        assert!(reply(&thread, "r", RequestResolution::TimedOut)
            .await
            .is_err());
        assert_eq!(deadline(&thread, "r"), None);
        elapse(130).await;
        set_auto_deny(&core, &thread, true);
        assert!(deadline(&thread, "r").is_some());
        assert_eq!(deadline(&thread, "q"), None);
        elapse(119).await;
        set_auto_deny(&core, &thread, false);
        assert_eq!(deadline(&thread, "r"), None);
        assert_eq!(deadline(&thread, "native"), Some(42));
        set_auto_deny(&core, &thread, true);
        elapse(119).await;
        assert!(session.replies.lock().unwrap().is_empty());
        elapse(1).await;
        assert_eq!(deadline(&thread, "r"), None);
        assert_eq!(resolution(&thread, "r"), Some(RequestResolution::TimedOut));
        assert_eq!(resolution(&thread, "q"), None);
        assert_eq!(resolution(&thread, "native"), None);
        assert_eq!(
            session.replies.lock().unwrap().as_slice(),
            &[("r".into(), RequestResolution::TimedOut)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn manual_reply_cancels_only_its_timer_and_reused_ids_get_two_minutes() {
        let (_root, core, thread, session) = asking(&[]);
        set_auto_deny(&core, &thread, true);
        tool_request(&thread, "a", None);
        tool_request(&thread, "b", None);
        elapse(60).await;
        reply(&thread, "a", RequestResolution::Cancelled)
            .await
            .unwrap();
        tool_request(&thread, "a", None);
        elapse(60).await;
        assert_eq!(resolution(&thread, "b"), Some(RequestResolution::TimedOut));
        assert_eq!(resolution(&thread, "a"), None);
        assert_eq!(status(&thread), ThreadStatus::AwaitingInput);
        elapse(60).await;
        assert_eq!(resolution(&thread, "a"), Some(RequestResolution::TimedOut));
        assert_eq!(status(&thread), ThreadStatus::Running);
        assert_eq!(session.replies.lock().unwrap().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_auto_deny_leaves_manual_approval_available() {
        let (_root, core, thread, session) = asking(&[]);
        set_auto_deny(&core, &thread, true);
        session.refuse.store(true, Ordering::Relaxed);
        tool_request(&thread, "r", None);
        elapse(120).await;
        assert_eq!(deadline(&thread, "r"), None);
        assert_eq!(resolution(&thread, "r"), None);
        session.refuse.store(false, Ordering::Relaxed);
        reply(&thread, "r", RequestResolution::Cancelled)
            .await
            .unwrap();
    }

    fn once() -> RequestResolution {
        RequestResolution::Selected {
            option_id: "once".into(),
        }
    }

    fn auto_allowed(thread: &Thread, id: &str) -> bool {
        let state = thread.state.lock().unwrap();
        state.auto_allowed(state.by_id[id])
    }

    #[tokio::test(start_paused = true)]
    async fn auto_allow_answers_tool_approvals_at_once_without_asking_for_the_user() {
        let (_root, core, thread, session) = asking(&[]);
        approval(&thread, "waiting", None, true);
        approval(&thread, "native", Some(42), true);
        elapse(1).await;
        assert!(session.replies.lock().unwrap().is_empty());
        assert_eq!(status(&thread), ThreadStatus::AwaitingInput);

        set_auto_allow(&core, &thread, true);
        assert_eq!(status(&thread), ThreadStatus::Running);
        assert_eq!(deadline(&thread, "native"), Some(42));
        approval(&thread, "new", None, true);
        thread.handle(0, SessionEvent::Status(ThreadStatus::AwaitingInput));
        assert_eq!(status(&thread), ThreadStatus::Running);
        elapse(0).await;
        elapse(0).await;
        for id in ["waiting", "native", "new"] {
            assert_eq!(resolution(&thread, id), Some(once()));
            assert!(auto_allowed(&thread, id));
        }
        assert_eq!(status(&thread), ThreadStatus::Running);

        set_auto_allow(&core, &thread, false);
        approval(&thread, "later", None, true);
        elapse(3600).await;
        assert_eq!(resolution(&thread, "later"), None);
        assert_eq!(status(&thread), ThreadStatus::AwaitingInput);
        reply(&thread, "later", once()).await.unwrap();
        assert!(!auto_allowed(&thread, "later"));
    }

    #[tokio::test(start_paused = true)]
    async fn auto_allow_leaves_questions_and_declines_what_it_may_not_allow() {
        let (_root, core, thread, session) = asking(&["q"]);
        set_auto_allow(&core, &thread, true);
        approval(&thread, "wide", None, false);
        approval(&thread, "native", Some(42), false);
        assert!(deadline(&thread, "wide").is_some());
        assert_eq!(status(&thread), ThreadStatus::AwaitingInput);
        elapse(120).await;
        assert_eq!(
            resolution(&thread, "wide"),
            Some(RequestResolution::TimedOut)
        );
        assert_eq!(resolution(&thread, "native"), None);
        assert_eq!(resolution(&thread, "q"), None);
        assert_eq!(session.replies.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn turning_auto_allow_off_does_not_wait_for_history_work() {
        let (_root, core, thread, session) = asking(&[]);
        set_auto_allow(&core, &thread, true);
        let busy = core.history_edits.read().await;
        let off = tokio::spawn({
            let core = core.clone();
            let thread_id = thread.summary().id;
            async move {
                core.update_thread_everywhere(ThreadUpdateParams {
                    thread_id,
                    title: None,
                    archived: None,
                    pinned: None,
                    auto_deny: None,
                    auto_allow: Some(false),
                })
                .await
            }
        });
        elapse(0).await;
        assert!(!off.is_finished());
        assert!(!thread.summary().auto_allow);
        approval(&thread, "r", None, true);
        elapse(1).await;
        assert_eq!(resolution(&thread, "r"), None);
        assert!(session.replies.lock().unwrap().is_empty());
        drop(busy);
        assert!(!off.await.unwrap().unwrap().auto_allow);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_auto_allow_hands_the_request_to_the_user() {
        let (_root, core, thread, session) = asking(&[]);
        set_auto_allow(&core, &thread, true);
        session.refuse.store(true, Ordering::Relaxed);
        approval(&thread, "r", None, true);
        elapse(0).await;
        elapse(0).await;
        assert_eq!(resolution(&thread, "r"), None);
        assert!(!auto_allowed(&thread, "r"));
        assert_eq!(status(&thread), ThreadStatus::AwaitingInput);
        session.refuse.store(false, Ordering::Relaxed);
        reply(&thread, "r", once()).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn auto_allow_ends_when_quiet_or_released_and_the_wait_follows_settings() {
        let (_root, core, thread, _session) = asking(&[]);
        set_auto_allow(&core, &thread, true);
        thread.handle(0, SessionEvent::Status(ThreadStatus::Running));
        core.expire_auto_allow(Duration::ZERO);
        assert!(core.overlay(thread.summary()).auto_allow);
        thread.handle(0, SessionEvent::Status(ThreadStatus::Idle));
        core.expire_auto_allow(Duration::from_secs(60));
        assert!(core.overlay(thread.summary()).auto_allow);
        core.expire_auto_allow(Duration::ZERO);
        assert!(!core.overlay(thread.summary()).auto_allow);

        set_auto_allow(&core, &thread, true);
        thread.detach(false).await.unwrap();
        assert!(!core.overlay(thread.summary()).auto_allow);

        core.home
            .update_settings(serde_json::json!({"autoDenySeconds": 30}), |_, _| Ok(()))
            .unwrap();
        assert_eq!(core.auto_deny_after(), Duration::from_secs(30));
        core.home
            .update_settings(serde_json::json!({"autoDenySeconds": 0}), |_, _| Ok(()))
            .unwrap();
        assert_eq!(core.auto_deny_after(), Duration::from_secs(10));
    }

    fn answered(answers: &[(&str, &str)]) -> RequestResolution {
        RequestResolution::Answered {
            answers: answers
                .iter()
                .map(|(id, answer)| ((*id).into(), vec![(*answer).into()]))
                .collect(),
        }
    }

    async fn reply(thread: &Arc<Thread>, id: &str, resolution: RequestResolution) -> Result<()> {
        thread
            .respond(ThreadRespondParams {
                thread_id: "codex:c1".into(),
                request_id: id.into(),
                resolution,
            })
            .await
    }

    fn status(thread: &Thread) -> ThreadStatus {
        thread.state.lock().unwrap().summary.status
    }

    fn resolution(thread: &Thread, id: &str) -> Option<RequestResolution> {
        let state = thread.state.lock().unwrap();
        match &state.items[state.by_id[id]].kind {
            ItemKind::Request(request) => request.resolution.clone(),
            _ => panic!("expected a request"),
        }
    }

    #[tokio::test]
    async fn answering_a_question_the_agent_does_not_wait_on_sends_a_message() {
        let (_root, _core, thread, session) = asking(&["a", "b"]);
        assert_eq!(status(&thread), ThreadStatus::AwaitingInput);
        assert!(reply(&thread, "a", answered(&[("9", "main")]))
            .await
            .is_err());
        assert!(reply(&thread, "a", answered(&[])).await.is_err());
        assert_eq!(resolution(&thread, "a"), None);

        let answer = answered(&[("0", "main"), ("1", "yes")]);
        reply(&thread, "a", answer.clone()).await.unwrap();
        assert_eq!(
            *session.sent.lock().unwrap(),
            ["Which branch?\nmain\n\nPush it?\nyes"]
        );
        assert_eq!(resolution(&thread, "a"), Some(answer));
        assert_eq!(resolution(&thread, "b"), None, "the other stays open");
        assert_eq!(status(&thread), ThreadStatus::AwaitingInput);
        assert!(reply(&thread, "a", answered(&[("0", "dev")]))
            .await
            .is_err());

        reply(&thread, "b", RequestResolution::Cancelled)
            .await
            .unwrap();
        assert_eq!(session.sent.lock().unwrap().len(), 1);
        assert_eq!(status(&thread), ThreadStatus::Running);
    }

    fn command(id: &str, status: ToolStatus, output: &str) -> SessionEvent {
        SessionEvent::Item(ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: Some("t1".into()),
            kind: ItemKind::ToolCall(ToolCall {
                call_id: id.into(),
                name: None,
                kind: ToolKind::Execute,
                title: "build".into(),
                status,
                input: None,
                output: None,
                content: vec![ToolContent::Terminal {
                    command: None,
                    cwd: None,
                    output: output.into(),
                    exit_code: None,
                }],
                locations: Vec::new(),
                child_thread_ids: Vec::new(),
            }),
        })
    }

    /// The status and output length of each update sent for a command, in order.
    fn command_updates(thread: &Thread, id: &str) -> Vec<(ToolStatus, usize)> {
        let state = thread.state.lock().unwrap();
        state
            .events
            .iter()
            .filter_map(|event| match &**event {
                ServerEvent::Thread {
                    event: ThreadEvent::ItemUpdated { item },
                    ..
                } if item.id == id => match &item.kind {
                    ItemKind::ToolCall(tool) => match &tool.content[0] {
                        ToolContent::Terminal { output, .. } => Some((tool.status, output.len())),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn growing_command_output_is_not_resent_for_every_piece() {
        const LINES: usize = 2000;
        let (_root, _core, thread, _) = asking(&[]);
        let (sink, events) = mpsc::unbounded_channel();
        thread.listen(0, events);
        let mut output = String::new();
        sink.send(command("c", ToolStatus::InProgress, &output))
            .unwrap();
        for _ in 0..LINES {
            output.push_str(&"x".repeat(80));
            sink.send(command("c", ToolStatus::InProgress, &output))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let sent = command_updates(&thread, "c");
        assert!(sent.len() > 20, "the output still moves: {}", sent.len());
        assert!(sent.len() < 60, "sent {} times", sent.len());
        let bytes: usize = sent.iter().map(|(_, bytes)| bytes).sum();
        assert!(bytes < 25 * output.len(), "sent {bytes} bytes");

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            command_updates(&thread, "c").last(),
            Some(&(ToolStatus::InProgress, output.len())),
            "a pause shows everything printed so far"
        );
        let settled = command_updates(&thread, "c").len();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(command_updates(&thread, "c").len(), settled);
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_that_ends_is_shown_at_once() {
        let (_root, _core, thread, _) = asking(&[]);
        thread.handle(0, command("c", ToolStatus::InProgress, ""));
        thread.handle(0, command("c", ToolStatus::InProgress, "a"));
        thread.handle(0, command("c", ToolStatus::InProgress, "ab"));
        assert!(thread.state.lock().unwrap().held_until().is_some());
        thread.handle(0, command("c", ToolStatus::Completed, "abc"));
        assert_eq!(
            command_updates(&thread, "c"),
            [(ToolStatus::InProgress, 1), (ToolStatus::Completed, 3)]
        );
        assert!(thread.state.lock().unwrap().held_until().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_closes_leaves_no_output_held() {
        let (_root, _core, thread, _) = asking(&[]);
        for output in ["", "a", "ab"] {
            thread.handle(0, command("c", ToolStatus::InProgress, output));
        }
        thread.handle(0, SessionEvent::Closed { error: None });
        assert_eq!(
            command_updates(&thread, "c"),
            [
                (ToolStatus::InProgress, 1),
                (ToolStatus::InProgress, 2),
                (ToolStatus::Cancelled, 2)
            ]
        );
    }

    #[tokio::test]
    async fn an_open_question_outlives_its_turn_without_keeping_the_thread_busy() {
        let (_root, _core, thread, session) = asking(&["a"]);
        confirm(&thread, 0, "t1", StopReason::EndTurn);
        assert_eq!(status(&thread), ThreadStatus::Idle);
        assert!(!thread.state.lock().unwrap().active());
        assert_eq!(resolution(&thread, "a"), None);
        assert!(thread.state.lock().unwrap().summary.open_question);
        let mut listed = new_summary("codex", "c1", "c1".into(), None);
        thread.live_overlay_into(&mut listed);
        assert!(listed.open_question);

        session.refuse.store(true, Ordering::Relaxed);
        let answer = answered(&[("0", "main")]);
        assert!(reply(&thread, "a", answer.clone()).await.is_err());
        assert_eq!(
            resolution(&thread, "a"),
            None,
            "a failed answer can be retried"
        );
        session.refuse.store(false, Ordering::Relaxed);
        assert!(thread.state.lock().unwrap().summary.open_question);
        reply(&thread, "a", answer.clone()).await.unwrap();
        assert_eq!(resolution(&thread, "a"), Some(answer));
        assert!(!thread.state.lock().unwrap().summary.open_question);
    }

    #[tokio::test]
    async fn an_open_question_keeps_an_idle_thread_active_after_its_session_is_released() {
        let (_root, core, thread, _session) = asking(&["a"]);
        core.sessions.insert(thread.clone());
        confirm(&thread, 0, "t1", StopReason::EndTurn);
        thread.release(Release::Idle(Duration::ZERO)).await.unwrap();
        assert!(!thread.state.lock().unwrap().summary.live);
        let active = core.active_threads().unwrap().threads;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].status, ThreadStatus::Idle);
        assert!(active[0].open_question);

        reply(&thread, "a", RequestResolution::Cancelled)
            .await
            .unwrap();
        assert!(core.active_threads().unwrap().threads.is_empty());
    }

    #[tokio::test]
    async fn a_typed_message_settles_open_questions() {
        let (_root, _core, thread, session) = asking(&["a", "b"]);
        let content = vec![ContentBlock::Text { text: "go".into() }];
        thread
            .send(content, None, SendGate::default())
            .await
            .unwrap();
        assert_eq!(*session.sent.lock().unwrap(), ["go"]);
        for id in ["a", "b"] {
            assert_eq!(resolution(&thread, id), Some(answered(&[])));
        }
        assert_eq!(status(&thread), ThreadStatus::Running);
    }

    /// Queues messages behind the running turn, as for an agent that takes none meanwhile.
    fn queue(thread: &Thread, texts: &[&str]) {
        let mut state = thread.state.lock().unwrap();
        for text in texts {
            state.queue_seq += 1;
            let id = format!("q:{}", state.queue_seq);
            state.queue.push_back(QueuedMessage {
                id,
                content: vec![ContentBlock::Text {
                    text: (*text).into(),
                }],
            });
        }
    }

    fn queued(thread: &Thread) -> Vec<String> {
        thread
            .snapshot(None, Bodies::All)
            .queue
            .into_iter()
            .map(|message| match message.content.into_iter().next() {
                Some(ContentBlock::Text { text }) => text,
                other => panic!("expected text, got {other:?}"),
            })
            .collect()
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn steering_waits_beside_the_queue_until_the_agent_or_its_session_is_done_with_it() {
        let (_root, core, thread, session) = asking(&[]);
        core.sessions.insert(thread.clone());
        let waiting = vec![QueuedMessage {
            id: "steer-1".into(),
            content: vec![ContentBlock::Text {
                text: "also this".into(),
            }],
        }];
        let opened = || thread.snapshot(None, Bodies::All);

        thread.handle(0, SessionEvent::Steering(waiting.clone()));
        assert_eq!(opened().steering, waiting);
        assert!(queued(&thread).is_empty(), "it cannot be taken back");
        assert!(thread.cancel_queued("steer-1").is_none());
        thread.handle(0, SessionEvent::Steering(Vec::new()));
        assert!(opened().steering.is_empty());

        thread.handle(0, SessionEvent::Steering(waiting.clone()));
        thread.handle(0, SessionEvent::Closed { error: None });
        assert!(opened().steering.is_empty());

        {
            let mut state = thread.state.lock().unwrap();
            state.session = Some(session.clone());
            state.steering = waiting;
        }
        thread.detach(true).await.unwrap();
        assert!(opened().steering.is_empty());
    }

    #[tokio::test]
    async fn a_queue_outlives_the_session_and_goes_out_after_the_next_message() {
        let (_root, core, thread, session) = asking(&[]);
        core.sessions.insert(thread.clone());
        queue(&thread, &["first", "second"]);
        thread.handle(
            0,
            SessionEvent::Closed {
                error: Some("crashed".into()),
            },
        );
        assert_eq!(status(&thread), ThreadStatus::Error);
        assert_eq!(queued(&thread), ["first", "second"]);
        assert!(!core.sessions.settled(), "an update must not drop them");

        {
            let mut state = thread.state.lock().unwrap();
            state.session = Some(session.clone());
            let generation = state.generation;
            *session.thread.lock().unwrap() = Some((Arc::downgrade(&thread), generation));
        }
        assert!(!thread.ready_to_send(), "resuming alone sends nothing");
        thread.send_queued().await;
        assert!(session.sent.lock().unwrap().is_empty());

        let content = vec![ContentBlock::Text {
            text: "third".into(),
        }];
        thread
            .send(content, None, SendGate::default())
            .await
            .unwrap();
        settle().await;
        assert_eq!(*session.sent.lock().unwrap(), ["first"]);
        assert_eq!(queued(&thread), ["second", "third"]);
        for _ in 0..2 {
            thread.state.lock().unwrap().status = ThreadStatus::Idle;
            assert!(thread.ready_to_send());
            thread.send_queued().await;
        }
        assert_eq!(*session.sent.lock().unwrap(), ["first", "second", "third"]);
        assert!(queued(&thread).is_empty());
    }

    #[tokio::test]
    async fn a_queue_survives_a_restart_and_waits_until_it_is_sent_on() {
        let (_root, core, thread, session) = asking(&[]);
        queue(&thread, &["first", "second"]);
        thread.state.lock().unwrap().queue_changed(&core);
        let id = thread.summary().id;
        let kept = core.home.read_queue(&id);
        assert_eq!(kept.len(), 2);

        {
            let mut state = thread.state.lock().unwrap();
            state.queue.clear();
            state.queue_seq = 0;
            state.restore_queue(kept);
            assert_eq!(state.queue_seq, 2, "new messages must not reuse an id");
            state.status = ThreadStatus::Idle;
        }
        assert!(!thread.ready_to_send(), "it waits for the user");
        thread.resume_queue().await.unwrap();
        assert_eq!(*session.sent.lock().unwrap(), ["first"]);
        assert_eq!(core.home.read_queue(&id).len(), 1);
        assert!(thread.cancel_queued("q:2").is_some());
        assert!(core.home.read_queue(&id).is_empty());
    }

    #[tokio::test]
    async fn a_message_refused_for_a_sign_in_goes_out_once_after_it() {
        let (_root, core, thread, session) = asking(&[]);
        let agent = thread.summary().agent_id;
        let refuse = || {
            let mut state = thread.state.lock().unwrap();
            state.unanswered = Some(vec![ContentBlock::Text {
                text: "hello".into(),
            }]);
            state.hold_unanswered(&core);
            state.status = ThreadStatus::Idle;
        };
        refuse();
        assert_eq!(queued(&thread), ["hello"]);
        thread.signed_in(&agent);
        settle().await;
        assert_eq!(*session.sent.lock().unwrap(), ["hello"]);
        refuse();
        thread.signed_in(&agent);
        settle().await;
        assert_eq!(session.sent.lock().unwrap().len(), 1, "it must not loop");
        assert_eq!(queued(&thread), ["hello"]);
    }

    #[tokio::test]
    async fn quitting_during_a_turn_is_told_at_the_next_start() {
        let (_root, core) = test_core();
        for (status, kept) in [
            (ThreadStatus::Idle, None),
            (ThreadStatus::Running, Some("interrupted:antigravity:c1")),
        ] {
            let (thread, _) = attached(&core);
            let summary = {
                let mut state = thread.state.lock().unwrap();
                state.status = status;
                state.update_status();
                state.summary.clone()
            };
            core.store.mark(&summary, None, "m", "c1").unwrap();
            thread.shutdown().await;
            let stored = core.store.get(&summary.id).unwrap().unwrap();
            assert_eq!(stored.unseen_failure_id.as_deref(), kept);
        }
    }

    #[test]
    fn a_permission_loosened_beside_the_one_being_chosen_is_noticed() {
        let shown = |approval: &str, sandbox: &str| -> Vec<ConfigOption> {
            [("approval", approval), ("sandbox", sandbox)]
                .map(|(id, value)| {
                    serde_json::from_value(serde_json::json!({
                        "id": id, "name": id, "category": "mode", "currentValue": value,
                        "choices": [
                            {"name": "Safe", "value": "safe"},
                            {"name": "Open", "value": "open", "danger": true}
                        ]
                    }))
                    .unwrap()
                })
                .to_vec()
        };
        let (safe, open) = (shown("safe", "safe"), shown("open", "open"));
        let widened = |now: &[ConfigOption]| {
            widened_permission(&safe, now, Some("approval")).map(|widened| widened.option_id)
        };
        assert_eq!(widened(&open).as_deref(), Some("sandbox"));
        assert_eq!(widened(&shown("open", "safe")), None);
    }

    #[test]
    fn a_turn_verre_quit_during_shows_it_and_leaves_nothing_running() {
        let mut state = Timeline::new(new_summary("codex", "t", "T".into(), None));
        let SessionEvent::Item(running) = command("run", ToolStatus::InProgress, "") else {
            panic!("expected an item");
        };
        state.item(running);
        state.show_interrupted();
        let ItemKind::ToolCall(tool) = &state.items[0].kind else {
            panic!("expected the command");
        };
        assert_eq!(tool.status, ToolStatus::Cancelled);
        assert!(
            matches!(&state.items[1].kind, ItemKind::Notice { detail: Some(detail), .. }
            if detail["verreNotice"] == "interrupted")
        );
        assert!(
            state.stop_unfinished().is_empty(),
            "nothing is stopped twice"
        );
    }

    #[tokio::test]
    async fn a_given_name_outlives_the_titles_the_agent_sends_meanwhile() {
        let (_root, core) = test_core();
        let (thread, generation) = attached(&core);
        let id = thread.summary().id;
        core.home
            .change_state(|state| {
                let overlay = state.threads.entry(id).or_default();
                overlay.title = Some("Mine".into());
                overlay.title_base = Some("c1".into());
            })
            .unwrap();
        for title in ["Generated", "Generated again"] {
            thread.handle(generation, SessionEvent::Title(title.into()));
            assert_eq!(core.overlay(thread.summary()).title, "Mine");
        }
        let mut renamed = thread.summary();
        renamed.title = "Renamed in the agent's app".into();
        assert_eq!(core.overlay(renamed.clone()).title, renamed.title);
    }

    #[tokio::test]
    async fn idle_release_never_ends_a_session_the_agent_cannot_resume() {
        let (_root, core) = test_core();
        let session = Quiet {
            unresumable: true,
            ..Quiet::default()
        };
        let (thread, _) = attached_to(&core, session);
        thread.release(Release::Idle(Duration::ZERO)).await.unwrap();
        assert!(thread.state.lock().unwrap().summary.live);
        thread
            .release(Release::Detach { force: false })
            .await
            .unwrap();
        let summary = thread.state.lock().unwrap().summary.clone();
        assert!(!summary.live);
        assert!(
            !summary.resumable,
            "the ended conversation is read-only at once"
        );
    }

    #[tokio::test]
    async fn a_send_refused_as_not_resumable_keeps_the_thread_in_place() {
        let (_root, core, thread, _session) = asking(&[]);
        {
            let mut state = thread.state.lock().unwrap();
            state.session = None;
            state.status = ThreadStatus::Idle;
            state.summary.live = false;
            state.summary.updated_at = 1;
        }
        core.sessions.insert(thread.clone());
        let content = vec![ContentBlock::Text { text: "hi".into() }];
        let error = thread
            .send(content, None, SendGate::default())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotResumable);
        let summary = thread.state.lock().unwrap().summary.clone();
        assert!(!summary.resumable);
        assert_eq!(summary.updated_at, 1);
    }

    #[tokio::test]
    async fn a_refused_queued_message_stays_queued_with_those_behind_it() {
        let (_root, _core, thread, session) = asking(&[]);
        queue(&thread, &["first", "second"]);
        thread.state.lock().unwrap().status = ThreadStatus::Idle;
        session.refuse.store(true, Ordering::Relaxed);
        thread.send_queued().await;
        assert_eq!(status(&thread), ThreadStatus::Error);
        assert_eq!(queued(&thread), ["first", "second"]);
        assert!(!thread.ready_to_send(), "it is not retried by itself");

        assert!(thread.cancel_queued("q:1").is_some());
        thread.release(Release::Idle(Duration::ZERO)).await.unwrap();
        assert!(!thread.state.lock().unwrap().summary.live);
        assert_eq!(queued(&thread), ["second"]);
    }

    #[test]
    fn one_question_is_answered_without_repeating_it() {
        let question: Question = serde_json::from_value(serde_json::json!({
            "id": "0", "text": "Which branch?", "choices": [], "multiSelect": false,
            "allowFreeText": true
        }))
        .unwrap();
        let answers = BTreeMap::from([("0".to_owned(), vec![" main ".to_owned()])]);
        assert_eq!(answer_text(&[question], &answers).unwrap(), "main");
    }

    fn remembered(core: &Core) -> Vec<String> {
        let options = core.store.thread_options("antigravity:c1").unwrap();
        options
            .unwrap_or_default()
            .into_iter()
            .map(|option| option.id)
            .collect()
    }

    fn confirm(thread: &Arc<Thread>, generation: u64, turn: &str, stop_reason: StopReason) {
        let end = ItemDraft::turn_end(turn, stop_reason, None, None, None);
        let end_item_id = end.id.clone();
        thread.handle(generation, SessionEvent::Item(end));
        thread.handle(generation, SessionEvent::TurnConfirmed { end_item_id });
    }

    #[tokio::test]
    async fn listing_decides_resumability_only_while_no_session_is_attached() {
        let (_root, core) = test_core();
        let mut listed = new_summary("antigravity", "c1", "c1".into(), None);
        listed.resumable = false;
        let thread = Thread::new(&core, Timeline::new(listed.clone()));
        listed.resumable = true;
        thread.apply_listing(&listed);
        assert!(thread.state.lock().unwrap().summary.resumable);
        listed.resumable = false;
        thread.apply_listing(&listed);
        assert!(!thread.state.lock().unwrap().summary.resumable);

        let (live, _) = attached(&core);
        live.apply_listing(&listed);
        assert!(live.state.lock().unwrap().summary.resumable);
    }

    #[tokio::test]
    async fn fewer_options_are_remembered_only_after_a_confirmed_turn() {
        let (_root, core) = test_core();
        let all = ["model", "thought_level", "mode"];
        let full = options(&all, "pro");
        core.store
            .set_thread_options("antigravity:c1", &full)
            .unwrap();

        // The same options with other values are remembered at once.
        let (thread, generation) = attached(&core);
        let switched = options(&all, "flash");
        thread.handle(generation, SessionEvent::Options(switched.clone()));
        assert_eq!(
            core.store.thread_options("antigravity:c1").unwrap(),
            Some(switched.clone())
        );

        // Fewer options are shown but not remembered. Neither a turn end the agent did not confirm
        // (an ACP load can produce one) nor a failed turn it confirms counts. Later reports are
        // compared with what the thread showed before the first partial list, even if the cache
        // changed in the meantime. When the session ends the thread shows and remembers that again.
        let partial = options(&["mode"], "");
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        assert_eq!(thread.state.lock().unwrap().options, partial);
        thread.handle(
            generation,
            SessionEvent::Item(ItemDraft::turn_end(
                "t1",
                StopReason::EndTurn,
                None,
                None,
                None,
            )),
        );
        confirm(&thread, generation, "t0", StopReason::Error);
        confirm(&thread, generation, "t0b", StopReason::Cancelled);
        assert_eq!(remembered(&core), all);
        core.store
            .set_thread_options("antigravity:c1", &partial)
            .unwrap();
        thread.handle(
            generation,
            SessionEvent::Options(options(&["thought_level", "mode"], "")),
        );
        assert_eq!(remembered(&core), ["mode"]);
        thread.handle(generation, SessionEvent::Closed { error: None });
        {
            let state = thread.state.lock().unwrap();
            assert_eq!(state.options, switched);
            assert!(!state.options_dirty && state.options_before.is_none());
        }
        assert!(thread.options_reported());
        assert_eq!(remembered(&core), all);

        // A turn the agent confirms after them makes them the thread's options.
        let (thread, generation) = attached(&core);
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        assert_eq!(remembered(&core), all);
        confirm(&thread, generation, "t2", StopReason::EndTurn);
        assert_eq!(remembered(&core), ["mode"]);

        // A confirmation covers only the options it was shown with.
        thread.handle(generation, SessionEvent::Options(full.clone()));
        assert_eq!(remembered(&core), all);
        thread.handle(
            generation,
            SessionEvent::Options(options(&["thought_level", "mode"], "")),
        );
        assert_eq!(remembered(&core), all);

        // Models show that the agent has its backend, so the options missing next to them are gone.
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "mode"], "pro")),
        );
        assert_eq!(remembered(&core), ["model", "mode"]);
    }

    #[tokio::test]
    async fn vouched_options_may_offer_fewer() {
        let (_root, core) = test_core();
        core.store
            .set_thread_options(
                "antigravity:c1",
                &options(&["model", "thought_level", "mode"], "pro"),
            )
            .unwrap();
        let (thread, generation) = attached(&core);
        let switched = options(&["model", "mode"], "flash");
        thread.state.lock().unwrap().vouched_options = Some((generation, switched.clone()));
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        assert_eq!(remembered(&core), ["model", "thought_level", "mode"]);
        thread.handle(generation, SessionEvent::Options(switched));
        assert_eq!(remembered(&core), ["model", "mode"]);
    }

    #[tokio::test]
    async fn a_vouch_still_counts_when_the_session_ends_before_it_is_written() {
        let (_root, core) = test_core();
        core.store
            .set_thread_options("antigravity:c1", &options(&["model", "mode"], "pro"))
            .unwrap();
        let (thread, generation) = attached(&core);
        let partial = options(&["mode"], "");
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        thread.state.lock().unwrap().vouch_confirmed(generation);
        thread.handle(generation, SessionEvent::Closed { error: None });
        assert_eq!(thread.state.lock().unwrap().options, partial);
        assert_eq!(remembered(&core), ["mode"]);
    }

    #[tokio::test]
    async fn releasing_shows_earlier_options_before_the_agent_detaches() {
        let (_root, core) = test_core();
        let full = options(&["model", "mode"], "pro");
        core.store
            .set_thread_options("antigravity:c1", &full)
            .unwrap();
        let (thread, generation) = attached_to(
            &core,
            Quiet {
                stuck: true,
                ..Quiet::default()
            },
        );
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        let release = thread.release(Release::Detach { force: false });
        assert!(tokio::time::timeout(Duration::from_millis(50), release)
            .await
            .is_err());
        assert_eq!(thread.state.lock().unwrap().options, full);
        assert_eq!(remembered(&core), ["model", "mode"]);
    }

    #[tokio::test]
    async fn starting_options_are_cached_unless_the_session_offered_more_since() {
        let (_root, core) = test_core();
        let cached = |key: &str| {
            core.home
                .read_state(|state| state.options.get(key).map(|cached| cached.options.len()))
        };
        let started = |ids: &[&str]| AgentOptionsResult {
            options: options(ids, "pro"),
            commands: Vec::new(),
            needs_session: false,
        };

        let (thread, generation) = attached(&core);
        thread.state.lock().unwrap().initial_options = Some(("a".into(), started(&["mode"])));
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "mode"], "pro")),
        );
        confirm(&thread, generation, "t1", StopReason::EndTurn);
        assert_eq!(cached("a"), None);

        let (thread, generation) = attached(&core);
        thread.state.lock().unwrap().initial_options = Some(("b".into(), started(&["mode"])));
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        confirm(&thread, generation, "t1", StopReason::EndTurn);
        assert_eq!(cached("b"), Some(1));
    }

    #[tokio::test]
    async fn saved_choices_are_forgotten_only_when_a_confirmed_session_lacks_them() {
        let (_root, core) = test_core();
        let saved = |id: &str| {
            core.home.read_state(|state| {
                state
                    .threads
                    .get("antigravity:c1")
                    .and_then(|overlay| overlay.options.get(id).cloned())
            })
        };
        for (id, value) in [
            ("model", "pro"),
            ("thought_level", "high"),
            ("effort", "max"),
        ] {
            Thread::save_option(&core, "antigravity:c1", id, value).unwrap();
        }
        let (thread, generation) = attached(&core);
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "mode"], "flash")),
        );
        thread.state.lock().unwrap().unapplied_choices = vec![
            ("model".into(), "pro".into()),
            ("thought_level".into(), "low".into()),
            ("effort".into(), "max".into()),
        ];
        thread.remember_options(&core);
        assert_eq!(saved("effort").as_deref(), Some("max"));

        confirm(&thread, generation, "t1", StopReason::EndTurn);
        assert_eq!(saved("model").as_deref(), Some("pro"));
        assert_eq!(saved("thought_level").as_deref(), Some("high"));
        assert_eq!(saved("effort"), None);
    }

    #[tokio::test]
    async fn a_choice_saved_again_before_a_confirmation_is_written_stays() {
        let (_root, core) = test_core();
        Thread::save_option(&core, "antigravity:c1", "model", "pro").unwrap();
        let (thread, generation) = attached(&core);
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        let initial = {
            let mut state = thread.state.lock().unwrap();
            state.unapplied_choices = vec![("model".into(), "pro".into())];
            state.vouch_confirmed(generation)
        };
        {
            let _write = thread.options_write.lock().unwrap();
            Thread::save_option(&core, "antigravity:c1", "model", "pro").unwrap();
            thread
                .state
                .lock()
                .unwrap()
                .unapplied_choices
                .retain(|(id, _)| id != "model");
        }
        thread.turn_confirmed(&core, generation, initial);
        let saved = core.home.read_state(|state| {
            state
                .threads
                .get("antigravity:c1")
                .and_then(|overlay| overlay.options.get("model").cloned())
        });
        assert_eq!(saved.as_deref(), Some("pro"));
    }

    #[tokio::test]
    async fn a_confirmed_list_is_what_later_reports_are_compared_with() {
        let (_root, core) = test_core();
        let all = ["model", "thought_level", "mode"];
        core.store
            .set_thread_options("antigravity:c1", &options(&all, "pro"))
            .unwrap();
        let (thread, generation) = attached(&core);
        let two = options(&["thought_level", "mode"], "");
        thread.handle(generation, SessionEvent::Options(two.clone()));
        assert_eq!(remembered(&core), all);
        let _ = thread.state.lock().unwrap().vouch_confirmed(generation);
        let mut changed = two;
        changed[1].current_value = "flash".into();
        thread.handle(generation, SessionEvent::Options(changed.clone()));
        assert_eq!(
            core.store.thread_options("antigravity:c1").unwrap(),
            Some(changed)
        );
    }

    #[tokio::test]
    async fn earlier_options_shown_again_keep_what_the_session_showed() {
        let (_root, core) = test_core();
        let full = options(&["model", "thought_level", "mode"], "pro");
        core.store
            .set_thread_options("antigravity:c1", &full)
            .unwrap();
        let shown = |thread: &Thread| thread.state.lock().unwrap().options.clone();

        // The pickers the session showed stay as it reported them; the others come back.
        let (thread, generation) = attached(&core);
        let mut partial = options(&["mode"], "");
        partial[0].current_value = "flash".into();
        partial[0].choices.retain(|choice| choice.value != "pro");
        Thread::save_option(&core, "antigravity:c1", "mode", "flash").unwrap();
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        thread.handle(generation, SessionEvent::Closed { error: None });
        let mut expected = full;
        expected[2] = partial[0].clone();
        assert_eq!(shown(&thread), expected);
        assert_eq!(
            core.store.thread_options("antigravity:c1").unwrap(),
            Some(expected.clone())
        );

        // A saved choice the session refused is not shown as if it applied.
        let (thread, generation) = attached(&core);
        let mut refused = options(&["mode"], "");
        refused[0]
            .choices
            .retain(|choice| choice.value == "default");
        thread.handle(generation, SessionEvent::Options(refused.clone()));
        thread.handle(generation, SessionEvent::Closed { error: None });
        expected[2] = refused[0].clone();
        assert_eq!(shown(&thread), expected);
    }

    #[tokio::test]
    async fn a_changed_catalog_is_remembered_as_reported() {
        let (_root, core) = test_core();
        core.store
            .set_thread_options("antigravity:c1", &options(&["model", "sandbox"], "pro"))
            .unwrap();
        let (thread, generation) = attached(&core);
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "permissions"], "pro")),
        );
        assert_eq!(remembered(&core), ["model", "permissions"]);
    }

    #[tokio::test]
    async fn reloading_for_an_option_ends_background_work_only_when_allowed() {
        struct Loaded {
            value: String,
            background: usize,
            detaches: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[verre_agent_api::async_trait]
        impl Session for Loaded {
            fn native_id(&self) -> &str {
                "c1"
            }
            async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
                unreachable!()
            }
            async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
                Ok(())
            }
            async fn detach(&self) {
                self.detaches.fetch_add(1, Ordering::Relaxed);
            }
            fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
                Arc::new(verre_agent_api::WireLog::new(1024))
            }
            fn background_processes(&self) -> usize {
                self.background
            }
            fn current_options(&self) -> Option<Vec<ConfigOption>> {
                let mut shown = options(&["preset"], "");
                shown[0].current_value = self.value.clone();
                Some(shown)
            }
        }

        struct Reloading(Arc<std::sync::atomic::AtomicUsize>);
        #[verre_agent_api::async_trait]
        impl verre_agent_api::Agent for Reloading {
            fn id(&self) -> &str {
                "codex"
            }
            fn snapshot(&self) -> Option<AgentInfo> {
                let mut info = crate::registry::disabled_info("codex");
                info.installed = true;
                Some(info)
            }
            async fn info(&self) -> AgentInfo {
                self.snapshot().unwrap()
            }
            async fn authenticate(&self, _: &str) -> Result<AuthenticateResult> {
                unreachable!()
            }
            async fn options(
                &self,
                _: Option<&Path>,
                _: &BTreeMap<String, String>,
            ) -> Result<verre_agent_api::AgentOptions> {
                unreachable!()
            }
            async fn list(&self, _: Option<String>) -> Result<verre_agent_api::SessionPage> {
                unreachable!()
            }
            async fn read(&self, _: &str, _: Option<&Path>) -> Result<Transcript> {
                unreachable!()
            }
            async fn start(
                &self,
                _: StartRequest,
                _: verre_agent_api::EventSink,
            ) -> Result<Arc<dyn Session>> {
                unreachable!()
            }
            async fn attach(
                &self,
                _: &str,
                _: Option<&Path>,
                _: verre_agent_api::EventSink,
            ) -> Result<Arc<dyn Session>> {
                unreachable!()
            }
            fn resume_option_at_launch(&self, _: &str) -> bool {
                true
            }
            fn resume_option_requires_detach(&self, _: &str) -> bool {
                true
            }
            async fn attach_with_options(
                &self,
                _: &str,
                _: Option<&Path>,
                chosen: BTreeMap<String, String>,
                _: verre_agent_api::EventSink,
            ) -> Result<Arc<dyn Session>> {
                Ok(Arc::new(Loaded {
                    value: chosen["preset"].clone(),
                    background: 0,
                    detaches: self.0.clone(),
                }))
            }
            async fn shutdown(&self) {}
        }

        let detaches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let registry = crate::registry::Registry::new([
            Arc::new(Reloading(detaches.clone())) as Arc<dyn verre_agent_api::Agent>
        ])
        .unwrap();
        let core = Core::new(home, registry);
        let mut state = Timeline::new(new_summary("codex", "c1", "c1".into(), None));
        state.session = Some(Arc::new(Loaded {
            value: "default".into(),
            background: 1,
            detaches: detaches.clone(),
        }));
        state.summary.live = true;
        let thread = Arc::new(Thread::new(&core, state));
        let change = |allow_background_release| ThreadSetOptionParams {
            thread_id: "codex:c1".into(),
            option_id: "preset".into(),
            value: "all".into(),
            allow_background_release,
        };

        let refused = thread.set_option(change(None)).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::BackgroundWork);
        assert_eq!(detaches.load(Ordering::Relaxed), 0);

        let applied = thread.set_option(change(Some(true))).await.unwrap();
        assert_eq!(applied.options[0].current_value, "all");
        assert_eq!(detaches.load(Ordering::Relaxed), 1);
    }

    /// An agent whose resumed session runs in `mode`, refuses to change it `refusals` times and
    /// counts the messages it gets.
    #[derive(Clone)]
    struct Resuming {
        mode: Arc<Mutex<String>>,
        refusals: Arc<AtomicU64>,
        sent: Arc<AtomicU64>,
    }

    fn modes(current: &str) -> Vec<ConfigOption> {
        let mut shown = options(&["mode"], "");
        shown[0].choices = ["ask", "yolo"]
            .map(|value| ConfigChoice {
                value: value.into(),
                name: value.into(),
                description: None,
                group: None,
                danger: false,
            })
            .to_vec();
        shown[0].current_value = current.into();
        shown
    }

    #[verre_agent_api::async_trait]
    impl Session for Resuming {
        fn native_id(&self) -> &str {
            "c1"
        }
        fn current_options(&self) -> Option<Vec<ConfigOption>> {
            Some(modes(&self.mode.lock().unwrap()))
        }
        async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
            self.sent.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }
        async fn set_option(&self, _: &str, value: &str) -> Result<Vec<ConfigOption>> {
            if self.refusals.load(Ordering::Relaxed) > 0 {
                self.refusals.fetch_sub(1, Ordering::Relaxed);
                return Err(internal("busy"));
            }
            *self.mode.lock().unwrap() = value.into();
            Ok(modes(value))
        }
        async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
            Ok(())
        }
        async fn detach(&self) {}
        fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
            Arc::new(verre_agent_api::WireLog::new(1024))
        }
    }

    #[verre_agent_api::async_trait]
    impl verre_agent_api::Agent for Resuming {
        fn id(&self) -> &str {
            "codex"
        }
        fn snapshot(&self) -> Option<AgentInfo> {
            let mut info = crate::registry::disabled_info("codex");
            info.installed = true;
            Some(info)
        }
        async fn info(&self) -> AgentInfo {
            self.snapshot().unwrap()
        }
        async fn authenticate(&self, _: &str) -> Result<AuthenticateResult> {
            unreachable!()
        }
        async fn options(
            &self,
            _: Option<&Path>,
            _: &BTreeMap<String, String>,
        ) -> Result<verre_agent_api::AgentOptions> {
            unreachable!()
        }
        async fn list(&self, _: Option<String>) -> Result<verre_agent_api::SessionPage> {
            unreachable!()
        }
        async fn read(&self, _: &str, _: Option<&Path>) -> Result<Transcript> {
            unreachable!()
        }
        async fn start(
            &self,
            _: StartRequest,
            _: verre_agent_api::EventSink,
        ) -> Result<Arc<dyn Session>> {
            unreachable!()
        }
        async fn attach(
            &self,
            _: &str,
            _: Option<&Path>,
            _: verre_agent_api::EventSink,
        ) -> Result<Arc<dyn Session>> {
            Ok(Arc::new(self.clone()))
        }
        async fn shutdown(&self) {}
    }

    #[tokio::test]
    async fn a_message_waits_when_the_agent_resumes_with_looser_permissions() {
        let send = |thread: Arc<Thread>| async move {
            let message = vec![ContentBlock::Text { text: "go".into() }];
            thread.send(message, None, SendGate::default()).await
        };
        // The saved choice, how often the agent refuses it, and whether the message goes out.
        for (saved, refusals, goes) in [
            (None, 0, false),
            (Some("ask"), 0, true),
            (Some("ask"), 1, true),
            (Some("ask"), 2, false),
        ] {
            let agent = Resuming {
                mode: Arc::new(Mutex::new("yolo".into())),
                refusals: Arc::new(AtomicU64::new(refusals)),
                sent: Arc::default(),
            };
            let root = tempfile::tempdir().unwrap();
            let home =
                crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
            let registry = crate::registry::Registry::new([
                Arc::new(agent.clone()) as Arc<dyn verre_agent_api::Agent>
            ])
            .unwrap();
            let core = Core::new(home, registry);
            if let Some(saved) = saved {
                Thread::save_option(&core, "codex:c1", "mode", saved).unwrap();
            }
            let mut state = Timeline::new(new_summary("codex", "c1", "c1".into(), None));
            state.show_options(&modes("ask"));
            let thread = Arc::new(Thread::new(&core, state));

            let first = send(thread.clone()).await;
            assert_eq!(first.is_ok(), goes, "{saved:?} {refusals}");
            let notices = |thread: &Thread| {
                let state = thread.state.lock().unwrap();
                let warned = state.items.iter().filter(|item| {
                    matches!(&item.kind, ItemKind::Notice { detail: Some(detail), .. }
                        if detail["verreNotice"] == "permissionsWidened")
                });
                (warned.count(), state.options[0].current_value.clone())
            };
            if goes {
                assert_eq!(notices(&thread), (0, "ask".into()));
                continue;
            }
            assert_eq!(first.unwrap_err().code, ErrorCode::PermissionsWidened);
            assert_eq!(agent.sent.load(Ordering::Relaxed), 0);
            assert_eq!(notices(&thread), (1, "yolo".into()));
            // The user has now seen it, so sending again is their decision.
            send(thread.clone()).await.unwrap();
            assert_eq!(agent.sent.load(Ordering::Relaxed), 1);
            assert_eq!(notices(&thread).0, 1);
        }
    }

    #[tokio::test]
    async fn the_timeline_records_a_mode_the_agent_loosened_itself() {
        let (_root, core) = test_core();
        let agent = Resuming {
            mode: Arc::new(Mutex::new("ask".into())),
            refusals: Arc::default(),
            sent: Arc::default(),
        };
        let mut state = Timeline::new(new_summary("codex", "c1", "c1".into(), None));
        state.session = Some(Arc::new(agent.clone()));
        state.set_options(&modes("ask"));
        let thread = Arc::new(Thread::new(&core, state));
        let notices = || thread.state.lock().unwrap().items.len();

        // Reported late, after the session settled on the mode shown.
        thread.handle(0, SessionEvent::Options(modes("yolo")));
        assert_eq!(notices(), 0);
        thread.handle(0, SessionEvent::Options(modes("ask")));
        *agent.mode.lock().unwrap() = "yolo".into();
        thread.state.lock().unwrap().choosing = true;
        thread.handle(0, SessionEvent::Options(modes("yolo")));
        assert_eq!(notices(), 0);
        thread.state.lock().unwrap().choosing = false;
        thread.handle(0, SessionEvent::Options(modes("ask")));
        thread.handle(0, SessionEvent::Options(modes("yolo")));
        assert_eq!(notices(), 1);
    }

    #[tokio::test]
    async fn set_option_vouches_when_adapter_emits_same_options_before_returning() {
        struct OptionSession {
            emitted: Mutex<Option<Vec<ConfigOption>>>,
            returned: Vec<ConfigOption>,
            thread: Mutex<Option<std::sync::Weak<Thread>>>,
            generation: u64,
        }
        #[verre_agent_api::async_trait]
        impl Session for OptionSession {
            fn native_id(&self) -> &str {
                "c1"
            }
            async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
                if let (Some(emitted), Some(thread)) = (
                    self.emitted.lock().unwrap().take(),
                    self.thread
                        .lock()
                        .unwrap()
                        .as_ref()
                        .and_then(std::sync::Weak::upgrade),
                ) {
                    thread.handle(self.generation, SessionEvent::Options(emitted));
                }
                Ok(self.returned.clone())
            }
            async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
                Ok(())
            }
            async fn detach(&self) {}
            fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
                Arc::new(verre_agent_api::WireLog::new(1024))
            }
        }

        struct DummyAgent;
        #[verre_agent_api::async_trait]
        impl verre_agent_api::Agent for DummyAgent {
            fn id(&self) -> &str {
                "antigravity"
            }
            async fn info(&self) -> verre_proto::AgentInfo {
                unreachable!()
            }
            async fn authenticate(&self, _: &str) -> Result<verre_proto::rpc::AuthenticateResult> {
                unreachable!()
            }
            async fn options(
                &self,
                _: Option<&Path>,
                _: &BTreeMap<String, String>,
            ) -> Result<verre_agent_api::AgentOptions> {
                unreachable!()
            }
            async fn list(&self, _: Option<String>) -> Result<verre_agent_api::SessionPage> {
                unreachable!()
            }
            async fn read(&self, _: &str, _: Option<&Path>) -> Result<verre_agent_api::Transcript> {
                unreachable!()
            }
            async fn start(
                &self,
                _: verre_agent_api::StartRequest,
                _: verre_agent_api::EventSink,
            ) -> Result<Arc<dyn Session>> {
                unreachable!()
            }
            async fn attach(
                &self,
                _: &str,
                _: Option<&Path>,
                _: verre_agent_api::EventSink,
            ) -> Result<Arc<dyn Session>> {
                unreachable!()
            }
            async fn shutdown(&self) {}
        }

        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let registry = crate::registry::Registry::new([
            Arc::new(DummyAgent) as Arc<dyn verre_agent_api::Agent>
        ])
        .unwrap();
        let core = Core::new(home, registry);
        core.store
            .set_thread_options(
                "antigravity:c1",
                &options(&["model", "thought_level", "mode"], "pro"),
            )
            .unwrap();

        // Case 1: Adapter emits the exact same reduced option list before set_option returns.
        let switched = options(&["model", "mode"], "flash");
        let session = Arc::new(OptionSession {
            emitted: Mutex::new(Some(switched.clone())),
            returned: switched.clone(),
            thread: Mutex::new(None),
            generation: 0,
        });
        let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
        state.session = Some(session.clone());
        state.summary.live = true;
        state.show_options(&options(&["model", "thought_level", "mode"], "pro"));
        let thread = Arc::new(Thread::new(&core, state));
        *session.thread.lock().unwrap() = Some(Arc::downgrade(&thread));
        let result = thread
            .set_option(ThreadSetOptionParams {
                thread_id: "antigravity:c1".into(),
                option_id: "model".into(),
                value: "flash".into(),
                allow_background_release: None,
            })
            .await
            .unwrap();
        assert_eq!(result.options, switched);
        assert_eq!(remembered(&core), ["model", "mode"]);

        // Case 2: A newer concurrent event with different options wins over the stale return value.
        let newer = options(&["model", "mode"], "pro");
        let stale = options(&["model", "mode"], "flash");
        let session2 = Arc::new(OptionSession {
            emitted: Mutex::new(Some(newer.clone())),
            returned: stale,
            thread: Mutex::new(None),
            generation: 0,
        });
        let mut state2 = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
        state2.session = Some(session2.clone());
        state2.summary.live = true;
        let thread2 = Arc::new(Thread::new(&core, state2));
        *session2.thread.lock().unwrap() = Some(Arc::downgrade(&thread2));
        let result2 = thread2
            .set_option(ThreadSetOptionParams {
                thread_id: "antigravity:c1".into(),
                option_id: "model".into(),
                value: "flash".into(),
                allow_background_release: None,
            })
            .await
            .unwrap();
        assert_eq!(result2.options, newer);
        assert_eq!(thread2.state.lock().unwrap().options, newer);
    }

    #[test]
    fn acp_replay_alignment_preserves_native_fork_point_and_avoids_duplicate_turn_ends() {
        let mut timeline = Timeline::new(new_summary("kiro", "sess_1", "Kiro".into(), None));
        timeline.item(ItemDraft {
            id: "acp:1:user:1".into(),
            ts: Some(100),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text {
                    text: "hello".into(),
                }],
            },
        });
        timeline.item(ItemDraft {
            id: "acp:1:message:2".into(),
            ts: Some(150),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::AgentMessage {
                text: "hi".into(),
                streaming: false,
                phase: None,
            },
        });
        // Live turn fell back to the agent message ID, while enriched replay supplies the canonical turn-end ID.
        timeline.item(ItemDraft {
            id: "msg-say-1:end".into(),
            ts: Some(200),
            turn_id: Some("msg-say-1".into()),
            kind: ItemKind::TurnEnd {
                stop_reason: StopReason::EndTurn,
                usage: None,
                duration_ms: Some(100),
                run: TurnRun::default(),
            },
        });

        let drafts = vec![
            ItemDraft {
                id: "acp:0:message:1".into(),
                ts: Some(100),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::UserMessage {
                    content: vec![ContentBlock::Text {
                        text: "hello".into(),
                    }],
                },
            },
            ItemDraft {
                id: "acp:0:message:2".into(),
                ts: Some(150),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::AgentMessage {
                    text: "hi".into(),
                    streaming: false,
                    phase: None,
                },
            },
            ItemDraft::turn_end(
                "turn-1-end",
                StopReason::EndTurn,
                Some(200),
                Some(100),
                None,
            ),
        ];
        timeline.merge_history(drafts);

        let endings: Vec<_> = timeline
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::TurnEnd { .. }))
            .collect();
        assert_eq!(endings.len(), 1);
        assert_eq!(endings[0].turn_id.as_deref(), Some("turn-1-end"));

        // P0-1: A fallback replay with only a synthetic replay: TurnEnd must not overwrite an
        // existing live native fork point with the synthetic acp: turn ID.
        let synthetic_replay = vec![
            ItemDraft {
                id: "acp:0:message:1".into(),
                ts: Some(100),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::UserMessage {
                    content: vec![ContentBlock::Text {
                        text: "hello".into(),
                    }],
                },
            },
            ItemDraft {
                id: "acp:0:message:2".into(),
                ts: Some(150),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::AgentMessage {
                    text: "hi".into(),
                    streaming: false,
                    phase: None,
                },
            },
            ItemDraft::turn_end(
                "replay:acp:0:message:1",
                StopReason::EndTurn,
                Some(200),
                Some(100),
                None,
            ),
        ];
        timeline.merge_history(synthetic_replay);
        let endings: Vec<_> = timeline
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::TurnEnd { .. }))
            .collect();
        assert_eq!(endings.len(), 1);
        assert_eq!(endings[0].turn_id.as_deref(), Some("turn-1-end"));
    }

    #[test]
    fn acp_replay_alignment_keeps_final_steered_turn_end_and_preserves_trailing_autonomous_end() {
        let mut timeline = Timeline::new(new_summary("antigravity", "c1", "AGY".into(), None));
        timeline.item(ItemDraft {
            id: "acp:1:user:1".into(),
            ts: Some(100),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text {
                    text: "first".into(),
                }],
            },
        });
        timeline.item(ItemDraft {
            id: "message:agent:step-1".into(),
            ts: Some(120),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::AgentMessage {
                text: "working".into(),
                streaming: false,
                phase: None,
            },
        });
        timeline.item(ItemDraft {
            id: "acp:1:user:2".into(),
            ts: Some(140),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text {
                    text: "steer".into(),
                }],
            },
        });
        timeline.item(ItemDraft {
            id: "message:agent:step-4".into(),
            ts: Some(160),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::AgentMessage {
                text: "final".into(),
                streaming: false,
                phase: None,
            },
        });
        timeline.item(ItemDraft::turn_end(
            "step-4",
            StopReason::EndTurn,
            Some(180),
            Some(80),
            None,
        ));

        // Replay split the steered live turn into two replay turns, plus a trailing autonomous TurnEnd.
        let drafts = vec![
            ItemDraft {
                id: "acp:0:message:1".into(),
                ts: Some(100),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::UserMessage {
                    content: vec![ContentBlock::Text {
                        text: "first".into(),
                    }],
                },
            },
            ItemDraft {
                id: "message:agent:step-1".into(),
                ts: Some(120),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::AgentMessage {
                    text: "working".into(),
                    streaming: false,
                    phase: None,
                },
            },
            ItemDraft::turn_end("step-1", StopReason::EndTurn, None, None, None),
            ItemDraft {
                id: "acp:0:message:2".into(),
                ts: Some(140),
                turn_id: Some("replay:acp:0:message:2".into()),
                kind: ItemKind::UserMessage {
                    content: vec![ContentBlock::Text {
                        text: "steer".into(),
                    }],
                },
            },
            ItemDraft {
                id: "message:agent:step-4".into(),
                ts: Some(160),
                turn_id: Some("replay:acp:0:message:2".into()),
                kind: ItemKind::AgentMessage {
                    text: "final".into(),
                    streaming: false,
                    phase: None,
                },
            },
            ItemDraft::turn_end("step-4", StopReason::EndTurn, Some(180), Some(80), None),
            ItemDraft::turn_end("step-9", StopReason::EndTurn, Some(300), None, None),
        ];
        timeline.merge_history(drafts);

        let endings: Vec<_> = timeline
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::TurnEnd { .. }))
            .map(|item| item.turn_id.as_deref())
            .collect();
        assert_eq!(endings, [Some("step-4"), Some("step-9")]);
    }

    #[test]
    fn acp_replay_alignment_drops_intermediate_steered_turn_end_without_trailing_end_and_keeps_cancelled_none(
    ) {
        // Final steered turn in live Kiro session: replay emits an intermediate TurnEnd before
        // the steering message, and omits the final trailing TurnEnd.
        let mut timeline = Timeline::new(new_summary("kiro", "k1", "Kiro".into(), None));
        timeline.item(ItemDraft {
            id: "acp:1:user:1".into(),
            ts: Some(100),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text {
                    text: "first".into(),
                }],
            },
        });
        timeline.item(ItemDraft {
            id: "message:agent:msg-1".into(),
            ts: Some(120),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::AgentMessage {
                text: "working".into(),
                streaming: false,
                phase: None,
            },
        });
        timeline.item(ItemDraft {
            id: "acp:1:user:2".into(),
            ts: Some(140),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text {
                    text: "steer".into(),
                }],
            },
        });
        timeline.item(ItemDraft {
            id: "message:agent:msg-2".into(),
            ts: Some(160),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::AgentMessage {
                text: "final".into(),
                streaming: false,
                phase: None,
            },
        });
        timeline.item(ItemDraft::turn_end(
            "turn-1-end",
            StopReason::EndTurn,
            Some(180),
            Some(80),
            None,
        ));

        let replay_without_trailing_end = vec![
            ItemDraft {
                id: "acp:0:message:1".into(),
                ts: Some(100),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::UserMessage {
                    content: vec![ContentBlock::Text {
                        text: "first".into(),
                    }],
                },
            },
            ItemDraft {
                id: "message:agent:msg-1".into(),
                ts: Some(120),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::AgentMessage {
                    text: "working".into(),
                    streaming: false,
                    phase: None,
                },
            },
            ItemDraft::turn_end("msg-1", StopReason::EndTurn, None, None, None),
            ItemDraft {
                id: "acp:0:message:2".into(),
                ts: Some(140),
                turn_id: Some("replay:acp:0:message:2".into()),
                kind: ItemKind::UserMessage {
                    content: vec![ContentBlock::Text {
                        text: "steer".into(),
                    }],
                },
            },
            ItemDraft {
                id: "message:agent:msg-2".into(),
                ts: Some(160),
                turn_id: Some("replay:acp:0:message:2".into()),
                kind: ItemKind::AgentMessage {
                    text: "final".into(),
                    streaming: false,
                    phase: None,
                },
            },
        ];
        timeline.merge_history(replay_without_trailing_end);

        let endings: Vec<_> = timeline
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::TurnEnd { .. }))
            .map(|item| item.turn_id.as_deref())
            .collect();
        assert_eq!(endings, [Some("turn-1-end")]);

        // Cancelled live turn with turn_id: None must stay turn_id: None even if replay
        // emits a native fork point (since replay has no stop_reason on non-final turns).
        let mut cancelled = Timeline::new(new_summary("antigravity", "a1", "AGY".into(), None));
        cancelled.item(ItemDraft {
            id: "acp:1:user:1".into(),
            ts: Some(100),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text { text: "go".into() }],
            },
        });
        cancelled.item(ItemDraft {
            id: "message:agent:step-2".into(),
            ts: Some(120),
            turn_id: Some("acp:1:turn:1".into()),
            kind: ItemKind::AgentMessage {
                text: "partial".into(),
                streaming: false,
                phase: None,
            },
        });
        cancelled.item(ItemDraft {
            id: "acp:1:turn:1:end".into(),
            ts: Some(130),
            turn_id: None,
            kind: ItemKind::TurnEnd {
                stop_reason: StopReason::Cancelled,
                usage: None,
                duration_ms: Some(30),
                run: TurnRun::default(),
            },
        });
        cancelled.merge_history(vec![
            ItemDraft {
                id: "acp:0:message:1".into(),
                ts: Some(100),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::UserMessage {
                    content: vec![ContentBlock::Text { text: "go".into() }],
                },
            },
            ItemDraft {
                id: "message:agent:step-2".into(),
                ts: Some(120),
                turn_id: Some("replay:acp:0:message:1".into()),
                kind: ItemKind::AgentMessage {
                    text: "partial".into(),
                    streaming: false,
                    phase: None,
                },
            },
            ItemDraft::turn_end("step-2", StopReason::EndTurn, None, None, None),
        ]);
        let end = cancelled
            .items
            .iter()
            .find(|item| matches!(item.kind, ItemKind::TurnEnd { .. }))
            .expect("cancelled turn end");
        assert_eq!(end.turn_id, None);
        assert!(matches!(
            end.kind,
            ItemKind::TurnEnd {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ));
    }
}
