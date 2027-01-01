//! The core inside this process, and the tasks that carry frames and effects between it and the
//! UI thread. Saved hosts are reached through the core's relay, so their sessions stay in it.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, anyhow};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinSet,
    time::{Instant, sleep_until},
};
use verre_agent_api::AgentError;
use verre_client::{
    Conn, Frame,
    store::{AttachmentSource, Request, UploadError, Uploaded},
    transport::HostKey,
};
use verre_core::{
    Core,
    home::Home,
    registry::Registry,
    server::{AttachError, LocalConnection, LocalFrame, LocalServer, Server},
};
use verre_proto::{
    PROTOCOL_VERSION,
    rpc::{AppInfo, ErrorCode, RpcRequest, RpcResponse},
};

// The limits the web client's socket keeps.
const MAX_BACKOFF: Duration = Duration::from_secs(15);
/// How long a host that is only watched waits between attempts to reach it.
const WATCH_BACKOFF: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const HEARTBEAT_EVERY: Duration = Duration::from_secs(25);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(8);
const STABLE_CONNECTION: Duration = Duration::from_secs(15);
/// Heartbeats count down from here, out of the way of the store's request ids.
const HEARTBEAT_IDS: u64 = u64::MAX;
/// How long a connection being let go, or a quitting app, waits for requests to be taken.
const SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Longer than the server gives its agents to shut down.
const STOP_TIMEOUT: Duration = Duration::from_secs(8);
const IMAGE_LIMIT: u64 = 20 * 1024 * 1024;

/// What arrives on the UI thread.
pub enum Incoming {
    Frame(Conn, Frame),
    Uploaded(u64, Result<Uploaded, UploadError>),
    Attachment(u64, Result<Arc<[u8]>, UploadError>),
    /// Why the drafts could not be written, or that they were after all.
    Drafts(Option<String>),
}

/// Stamps what holds for whichever window state is up.
pub const ANY_WINDOW: u64 = u64::MAX;
const DRAFT_RETRY: Duration = Duration::from_secs(3);

/// Where one connection's frames go, stamped so a window that started over ignores them.
#[derive(Clone)]
struct Feed {
    incoming: mpsc::UnboundedSender<(u64, Incoming)>,
    generation: u64,
}

impl Feed {
    fn send(&self, incoming: Incoming) -> bool {
        self.incoming.send((self.generation, incoming)).is_ok()
    }
}

pub struct Backend {
    pub core: Arc<Core>,
    pub local: LocalServer,
    runtime: tokio::runtime::Runtime,
    incoming: mpsc::UnboundedSender<(u64, Incoming)>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<(u64, Incoming)>>>,
    generation: AtomicU64,
    links: Mutex<HashMap<Conn, mpsc::UnboundedSender<Request>>>,
    /// The saved host the window shows, which its images go to.
    shown: Mutex<Option<String>>,
    /// Asks connections waiting to retry to do it now.
    wake: Arc<Notify>,
    /// Gone once the app is quitting, which ends the writer.
    recovery: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    /// The tasks holding what the window still has to hand over: connections and the writer.
    carrying: Mutex<JoinSet<()>>,
    /// The newest drafts, which may still be on their way to the file.
    drafts: Mutex<Option<Value>>,
    shutdown: Mutex<Option<(oneshot::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

impl Backend {
    pub fn start() -> anyhow::Result<Arc<Self>> {
        let runtime = verre_core::runtime().context("Could not start the async runtime")?;
        let home = Home::discover().map_err(|error| anyhow!("{error}"))?;
        let registry =
            Registry::from_settings(&home.settings()).map_err(|error| anyhow!("{error}"))?;
        let core = Core::new(home, registry);
        let server = runtime
            .block_on(Server::bind(core.clone(), None))
            .map_err(|error| anyhow!("{error}"))?;
        let upgraded = core.clone();
        runtime.spawn_blocking(move || upgraded.home.remove_webview_profiles());
        let local = {
            let _context = runtime.enter();
            server.local()
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let (done_tx, done) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            if let Err(error) = server
                .serve(async move {
                    let _ = stopped.await;
                })
                .await
            {
                eprintln!("verre core stopped: {error}");
            }
            let _ = done_tx.send(());
        });
        let (incoming, receiver) = mpsc::unbounded_channel();
        let (recovery, mut writes) = mpsc::unbounded_channel::<Value>();
        let writer = core.clone();
        let mut carrying = JoinSet::new();
        let reports = incoming.clone();
        let write = async move {
            // One writer, so a later snapshot never lands before an earlier one.
            let mut unsaved: Option<Value> = None;
            let mut open = true;
            while open {
                let next = if unsaved.is_some() {
                    tokio::select! {
                        next = writes.recv() => next,
                        () = tokio::time::sleep(DRAFT_RETRY) => unsaved.clone(),
                    }
                } else {
                    writes.recv().await
                };
                open = next.is_some();
                let Some(mut value) = next.or_else(|| unsaved.clone()) else {
                    break;
                };
                while let Ok(newer) = writes.try_recv() {
                    value = newer;
                }
                let core = writer.clone();
                let attempt = value.clone();
                let written = tokio::task::spawn_blocking(move || {
                    core.home.desktop_recovery(Some(attempt)).map(|_| ())
                })
                .await;
                let failed = match written {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error.message),
                    Err(error) => Some(error.to_string()),
                };
                if failed.is_some() || unsaved.is_some() {
                    if let (Some(error), None) = (&failed, &unsaved) {
                        eprintln!("Could not store drafts: {error}");
                    }
                    let _ = reports.send((ANY_WINDOW, Incoming::Drafts(failed.clone())));
                }
                unsaved = failed.map(|_| value);
            }
        };
        carrying.spawn_on(write, runtime.handle());
        let backend = Self {
            core,
            local,
            runtime,
            incoming,
            receiver: Mutex::new(Some(receiver)),
            generation: AtomicU64::new(0),
            links: Mutex::default(),
            shown: Mutex::default(),
            wake: Arc::default(),
            recovery: Mutex::new(Some(recovery)),
            carrying: Mutex::new(carrying),
            drafts: Mutex::default(),
            shutdown: Mutex::new(Some((stop, done))),
        };
        backend.restart(None);
        Ok(Arc::new(backend))
    }

    /// The frames for the UI thread; taken once.
    pub fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<(u64, Incoming)>> {
        self.receiver.lock().unwrap().take()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Drops every connection and connects again for a window showing `host`.
    pub fn restart(&self, host: Option<String>) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.links.lock().unwrap().clear();
        *self.shown.lock().unwrap() = host.clone();
        let (device, forward) = connect_local(&self.runtime, &self.local, self.feed());
        self.carry(forward);
        self.links.lock().unwrap().insert(Conn::Device, device);
        if let Some(host) = host {
            self.connect_host(Conn::Host, host, MAX_BACKOFF);
        }
    }

    pub fn watch(&self, host: HostKey) {
        let id = host.as_str().to_owned();
        self.connect_host(Conn::Watch(host), id, WATCH_BACKOFF);
    }

    pub fn unwatch(&self, host: HostKey) {
        self.links.lock().unwrap().remove(&Conn::Watch(host));
    }

    /// The user is back: connections waiting to retry do it now.
    pub fn wake(&self) {
        self.wake.notify_waiters();
    }

    fn feed(&self) -> Feed {
        Feed {
            incoming: self.incoming.clone(),
            generation: self.generation(),
        }
    }

    fn carry(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.carrying
            .lock()
            .unwrap()
            .spawn_on(task, self.runtime.handle());
    }

    fn connect_host(&self, conn: Conn, id: String, max_backoff: Duration) {
        let (requests, outgoing) = mpsc::unbounded_channel();
        let link = HostLink {
            local: self.local.clone(),
            id,
            conn,
            feed: self.feed(),
            outgoing,
            queue: Vec::new(),
            wake: self.wake.clone(),
        };
        self.carry(link.run(max_backoff));
        self.links.lock().unwrap().insert(conn, requests);
    }

    pub fn recovery_snapshot(&self) -> Option<Value> {
        let newest = self.drafts.lock().unwrap().clone();
        newest.or_else(|| self.core.home.desktop_recovery(None).ok().flatten())
    }

    pub fn send(&self, request: Request) {
        if let Some(link) = self.links.lock().unwrap().get(&request.conn) {
            let _ = link.send(request);
        }
    }

    pub fn write_recovery(&self, value: Value) {
        *self.drafts.lock().unwrap() = Some(value.clone());
        if let Some(writer) = self.recovery.lock().unwrap().as_ref() {
            let _ = writer.send(value);
        }
    }

    pub fn upload(&self, attachment: u64, source: AttachmentSource) {
        let local = self.local.clone();
        let feed = self.feed();
        let host = self.shown.lock().unwrap().clone();
        self.runtime.spawn(async move {
            let stored = match (host, source) {
                (None, AttachmentSource::Bytes(bytes)) => local.add_image(bytes.to_vec()).await,
                (None, AttachmentSource::Path(path)) => local.add_image_file(path).await,
                (Some(host), AttachmentSource::Bytes(bytes)) => {
                    local.add_host_image(&host, bytes.to_vec()).await
                }
                // A file of this computer is read here and sent to the host.
                (Some(host), AttachmentSource::Path(path)) => match read_image_file(path).await {
                    Ok(bytes) => local.add_host_image(&host, bytes).await,
                    Err(error) => Err(error),
                },
            };
            let result = stored
                .map(|stored| Uploaded {
                    reference: stored.id,
                    mime_type: stored.mime_type,
                    size: stored.size_bytes,
                })
                .map_err(|error| match error {
                    AttachError::TooLarge => UploadError::TooLarge,
                    AttachError::NotAnImage => UploadError::NotImage,
                    AttachError::Failed(error) => UploadError::Failed(error.to_string()),
                });
            feed.send(Incoming::Uploaded(attachment, result));
        });
    }

    pub fn read_attachment(&self, attachment: u64, reference: String) {
        let local = self.local.clone();
        let feed = self.feed();
        let host = self.shown.lock().unwrap().clone();
        self.runtime.spawn(async move {
            let bytes = match host {
                Some(host) => local.host_attachment(&host, &reference).await,
                None => local.attachment(reference).await.map(|(_, bytes)| bytes),
            };
            let result = bytes.map(Arc::<[u8]>::from).map_err(|error| {
                if error.code == ErrorCode::NotFound {
                    UploadError::Gone
                } else {
                    UploadError::Failed(error.to_string())
                }
            });
            feed.send(Incoming::Attachment(attachment, result));
        });
    }

    pub fn remove_attachment(&self, reference: &str) {
        let Some(host) = self.shown.lock().unwrap().clone() else {
            if let Err(error) = self.local.remove_attachment(reference) {
                eprintln!("Could not remove an attachment: {error}");
            }
            return;
        };
        let (local, reference) = (self.local.clone(), reference.to_owned());
        self.runtime.spawn(async move {
            if let Err(error) = local.remove_host_attachment(&host, &reference).await {
                eprintln!("Could not remove an attachment: {error}");
            }
        });
    }

    /// Hands over what the window still had to write, then stops agents and the server, waiting at
    /// most a few seconds for each.
    pub fn shutdown(&self) {
        let Some((stop, done)) = self.shutdown.lock().unwrap().take() else {
            return;
        };
        // Letting go of the senders ends each task once it has passed on what was queued.
        self.links.lock().unwrap().clear();
        self.recovery.lock().unwrap().take();
        let mut carrying = std::mem::take(&mut *self.carrying.lock().unwrap());
        self.runtime.block_on(async {
            let handed_over = async { while carrying.join_next().await.is_some() {} };
            if tokio::time::timeout(SETTLE_TIMEOUT * 2, handed_over)
                .await
                .is_err()
            {
                eprintln!("Quit before everything was written");
            }
        });
        let _ = stop.send(());
        let _ = done.recv_timeout(STOP_TIMEOUT);
    }
}

async fn read_image_file(path: PathBuf) -> Result<Vec<u8>, AttachError> {
    let failed = |error: std::io::Error| {
        AttachError::Failed(AgentError::new(ErrorCode::Internal, error.to_string()))
    };
    // More than the limit is refused by the upload itself.
    let size = tokio::fs::metadata(&path).await.map_err(failed)?.len();
    if size > IMAGE_LIMIT {
        return Err(AttachError::TooLarge);
    }
    tokio::fs::read(&path).await.map_err(failed)
}

fn connect_local(
    runtime: &tokio::runtime::Runtime,
    local: &LocalServer,
    feed: Feed,
) -> (
    mpsc::UnboundedSender<Request>,
    impl Future<Output = ()> + Send + 'static,
) {
    let (requests, mut outgoing) = mpsc::unbounded_channel::<Request>();
    let _context = runtime.enter();
    let mut connection = local.connect();
    let forward = async move {
        let info = match hello(&mut connection).await {
            Ok(info) => info,
            Err(error) => {
                eprintln!("Could not connect to the core: {error}");
                let closed = Frame::Closed { lost: vec![] };
                feed.send(Incoming::Frame(Conn::Device, closed));
                return;
            }
        };
        let open = Frame::Open {
            info: Some(Box::new(info)),
            reconnected: false,
        };
        feed.send(Incoming::Frame(Conn::Device, open));
        loop {
            tokio::select! {
                request = outgoing.recv() => {
                    let Some(request) = request else {
                        return settle(&mut connection, HEARTBEAT_IDS).await;
                    };
                    if connection.requests.send(wire(request)).await.is_err() {
                        break;
                    }
                }
                frame = connection.frames.recv() => {
                    let frame = match frame {
                        Some(LocalFrame::Response(response)) => Frame::Response(response),
                        Some(LocalFrame::Event(event)) => Frame::Event(event),
                        None => break,
                    };
                    if !feed.send(Incoming::Frame(Conn::Device, frame)) {
                        return;
                    }
                }
            }
        }
        feed.send(Incoming::Frame(
            Conn::Device,
            Frame::Closed { lost: vec![] },
        ));
    };
    (requests, forward)
}

/// Waits until the core has taken everything sent on `connection`, such as the last preferences:
/// it answers a ping only after it has handled the writes before it.
async fn settle(connection: &mut LocalConnection, id: u64) {
    let ping = RpcRequest {
        id,
        method: "app.ping".into(),
        params: json!({}),
    };
    let answered = async {
        if connection.requests.send(ping).await.is_err() {
            return;
        }
        while let Some(frame) = connection.frames.recv().await {
            if matches!(&frame, LocalFrame::Response(response) if response.id == id) {
                return;
            }
        }
    };
    let _ = tokio::time::timeout(SETTLE_TIMEOUT, answered).await;
}

fn wire(request: Request) -> RpcRequest {
    RpcRequest {
        id: request.id,
        method: request.method.into(),
        params: request.params,
    }
}

/// Signs in as the first frame of a connection, and says who answered.
async fn hello(connection: &mut LocalConnection) -> Result<AppInfo, String> {
    let hello = RpcRequest {
        id: 0,
        method: "app.hello".into(),
        params: json!({
            "clientName": "verre-native",
            "protocolVersion": PROTOCOL_VERSION,
            "bodiesOnDemand": true,
        }),
    };
    if connection.requests.send(hello).await.is_err() {
        return Err("The connection closed".into());
    }
    match connection.frames.recv().await {
        Some(LocalFrame::Response(RpcResponse {
            result: Some(result),
            ..
        })) => serde_json::from_value(result).map_err(|error| error.to_string()),
        Some(LocalFrame::Response(RpcResponse {
            error: Some(error), ..
        })) => Err(error.message),
        other => Err(format!("unexpected answer: {other:?}")),
    }
}

/// The connection to one saved host, made again for as long as the window wants it.
struct HostLink {
    local: LocalServer,
    id: String,
    conn: Conn,
    feed: Feed,
    outgoing: mpsc::UnboundedReceiver<Request>,
    /// Requests waiting for the next connection.
    queue: Vec<Request>,
    wake: Arc<Notify>,
}

impl HostLink {
    async fn run(mut self, max_backoff: Duration) {
        let mut attempts = 0u32;
        let mut reconnected = false;
        loop {
            let mut connection = self.local.connect_host(&self.id);
            let Some(info) = self
                .queue_while(tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    hello(&mut connection),
                ))
                .await
            else {
                return;
            };
            let mut lost = Vec::new();
            if let Ok(Ok(info)) = info {
                let opened = Instant::now();
                let open = Frame::Open {
                    info: Some(Box::new(info)),
                    reconnected,
                };
                reconnected = true;
                if !self.feed.send(Incoming::Frame(self.conn, open)) {
                    return;
                }
                let Some(unanswered) = self.pump(connection).await else {
                    return;
                };
                lost = unanswered;
                if opened.elapsed() >= STABLE_CONNECTION {
                    attempts = 0;
                }
            }
            if !self
                .feed
                .send(Incoming::Frame(self.conn, Frame::Closed { lost }))
            {
                return;
            }
            let delay = backoff(attempts, max_backoff);
            attempts = attempts.saturating_add(1);
            let wake = self.wake.clone();
            let waited = async {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = wake.notified() => {}
                }
            };
            if self.queue_while(waited).await.is_none() {
                return;
            }
        }
    }

    /// Runs `work`, holding on to requests made meanwhile; `None` once the window let go.
    async fn queue_while<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                done = &mut work => return Some(done),
                request = self.outgoing.recv() => self.queue.push(request?),
            }
        }
    }

    /// Carries frames until the connection drops, then returns the requests left unanswered;
    /// `None` once the window let go.
    async fn pump(&mut self, mut connection: LocalConnection) -> Option<Vec<u64>> {
        let mut unanswered = HashSet::new();
        let mut queued = std::mem::take(&mut self.queue).into_iter();
        for request in queued.by_ref() {
            unanswered.insert(request.id);
            if connection.requests.send(wire(request)).await.is_err() {
                return Some(unanswered.into_iter().collect());
            }
        }
        let mut beat = Instant::now() + HEARTBEAT_EVERY;
        let mut deadline = None;
        let mut beats = HEARTBEAT_IDS;
        loop {
            tokio::select! {
                request = self.outgoing.recv() => {
                    let Some(request) = request else {
                        settle(&mut connection, beats).await;
                        return None;
                    };
                    unanswered.insert(request.id);
                    if connection.requests.send(wire(request)).await.is_err() {
                        break;
                    }
                }
                frame = connection.frames.recv() => {
                    deadline = None;
                    let frame = match frame {
                        Some(LocalFrame::Response(response)) if response.id > beats => continue,
                        Some(LocalFrame::Response(response)) => {
                            unanswered.remove(&response.id);
                            Frame::Response(response)
                        }
                        Some(LocalFrame::Event(event)) => Frame::Event(event),
                        None => break,
                    };
                    if !self.feed.send(Incoming::Frame(self.conn, frame)) {
                        return None;
                    }
                }
                () = sleep_until(beat) => {
                    let ping = RpcRequest { id: beats, method: "app.ping".into(), params: json!({}) };
                    beats -= 1;
                    // From now, so waking from sleep does not send the missed ones at once.
                    beat = Instant::now() + HEARTBEAT_EVERY;
                    deadline.get_or_insert(Instant::now() + HEARTBEAT_TIMEOUT);
                    if connection.requests.try_send(ping).is_err() {
                        break;
                    }
                }
                () = sleep_until(deadline.unwrap_or(beat)), if deadline.is_some() => break,
            }
        }
        Some(unanswered.into_iter().collect())
    }
}

/// 500ms doubling up to `max`, spread by a quarter either way.
fn backoff(attempts: u32, max: Duration) -> Duration {
    let base = Duration::from_millis(500 << attempts.min(8)).min(max);
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos() % 500);
    base.mul_f64(0.75 + f64::from(jitter) / 1000.)
}
