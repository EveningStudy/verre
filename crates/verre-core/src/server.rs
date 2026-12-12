use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, Request, State,
    },
    http::{header, uri::Authority, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::stream;
use serde::Deserialize;
use serde_json::json;
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    sync::{broadcast, watch, Semaphore},
};
use verre_agent_api::Result;
use verre_proto::rpc::{ErrorCode, HelloParams, RpcRequest, RpcResponse};

use crate::{internal, Core};

mod auth;
mod lan;
mod rpc;
mod tailscale;

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

const PLACEHOLDER: &str = "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
    <title>Verre</title><h1>Verre</h1><p>The web UI has not been built yet.</p></html>";
const DEFAULT_PORT: u16 = 47600;
const HEARTBEAT_TIMEOUT_CLOSE_CODE: u16 = 4000;
const MAX_CONCURRENT_PDF_STREAMS: usize = 4;
const PDF_STREAM_CHUNK: usize = 64 * 1024;

pub struct Server {
    listener: TcpListener,
    state: Arc<HttpState>,
    stop: watch::Sender<bool>,
}

struct HttpState {
    core: Arc<Core>,
    auth: auth::Auth,
    address: SocketAddr,
    web_dir: Option<PathBuf>,
    stopping: watch::Receiver<bool>,
    starts: rpc::StartReceipts,
    pdf_streams: Arc<Semaphore>,
    /// The app as served on the LAN listener while serving. It holds this state, so it is
    /// taken out at shutdown to break the cycle.
    lan_router: Mutex<Option<Router>>,
}

#[derive(Clone)]
enum RequestHost {
    Local,
    /// Through Tailscale Serve or the user's reverse proxy, which reach Verre over loopback.
    Remote(Authority),
    /// Straight from the local network over plain HTTP.
    Lan(Authority),
}

impl Server {
    pub async fn bind(core: Arc<Core>, port: Option<u16>) -> Result<Self> {
        let configured = port.or_else(|| {
            let port = core.home.settings().port;
            (port != 0).then_some(port)
        });
        let listener = bind_loopback(configured).await.map_err(internal)?;
        let address = listener.local_addr().map_err(internal)?;
        let (stop, stopping) = watch::channel(false);
        let state = Arc::new(HttpState {
            core,
            auth: auth::Auth::new(),
            address,
            web_dir: std::env::var_os("VERRE_WEB_DIR").map(PathBuf::from),
            stopping,
            starts: rpc::StartReceipts::default(),
            pdf_streams: Arc::new(Semaphore::new(MAX_CONCURRENT_PDF_STREAMS)),
            lan_router: Mutex::new(None),
        });
        Ok(Self {
            listener,
            state,
            stop,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.state.address
    }

    pub fn local_url(&self) -> String {
        format!(
            "http://{}/#token={}",
            self.address(),
            self.state.core.home.local_token()
        )
    }

    pub fn enable_remote_proxy(&mut self, origin: &str) -> Result<()> {
        self.state.auth.enable_remote_proxy(origin)
    }

    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let core = self.state.core.clone();
        let state = self.state.clone();
        let app = Router::new()
            .route("/api/health", get(health))
            .route("/api/auth/local", post(auth::local))
            .route("/api/auth/pair", post(auth::pair))
            .route("/api/auth/session", get(auth::session))
            .route("/api/workspace/file", get(workspace_file))
            .route("/api/ws", get(upgrade))
            .fallback(static_ui)
            .layer(middleware::from_fn_with_state(state.clone(), check_origin))
            .with_state(self.state);
        *state.lan_router.lock().unwrap() =
            Some(app.clone().layer(axum::Extension(lan::LanListener)));
        let history = tokio::spawn(core.clone().history_worker());
        let sessions = tokio::spawn(core.clone().session_worker());
        let rate_limits = tokio::spawn(core.clone().rate_limits_worker());
        let push = tokio::spawn(core.clone().push_worker());
        let serve_watch = tokio::spawn({
            let state = state.clone();
            async move { state.auth.watch_serve(&state).await }
        });
        let resume = tokio::spawn({
            let state = state.clone();
            async move { state.auth.resume(&state).await }
        });
        let result = axum::serve(
            self.listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown.await;
            self.stop.send_replace(true);
        })
        .await;
        resume.abort();
        let _ = resume.await;
        serve_watch.abort();
        let _ = serve_watch.await;
        state.lan_router.lock().unwrap().take();
        state.auth.stop().await;
        history.abort();
        sessions.abort();
        rate_limits.abort();
        push.abort();
        let _ = history.await;
        let _ = sessions.await;
        let _ = rate_limits.await;
        let _ = push.await;
        if tokio::time::timeout(Duration::from_secs(5), core.shutdown())
            .await
            .is_err()
        {
            core.home.log("Timed out shutting down agents");
        }
        result
    }
}

async fn bind_loopback(port: Option<u16>) -> io::Result<TcpListener> {
    if let Some(port) = port {
        return TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await;
    }
    for port in DEFAULT_PORT..=u16::MAX {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
            {
                continue
            }
            result => return result,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "No free Verre port",
    ))
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}))
}

async fn check_origin(
    State(state): State<Arc<HttpState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let lan = request.extensions().get::<lan::LanListener>().is_some();
    let headers = request.headers();
    let Some(host) = authority(headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let kind = if lan {
        if !state.auth.allows(&host, true) {
            return StatusCode::FORBIDDEN.into_response();
        }
        RequestHost::Lan(host.clone())
    } else if matches!(
        host.host().to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]"
    ) {
        RequestHost::Local
    } else if state.auth.allows(&host, false) {
        RequestHost::Remote(host.clone())
    } else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if let Some(origin) = headers.get(header::ORIGIN) {
        let same_origin = origin
            .to_str()
            .ok()
            .and_then(|value| value.parse::<Uri>().ok())
            .is_some_and(|origin| {
                matches!(
                    (&kind, origin.scheme_str()),
                    (RequestHost::Local, Some("http" | "https"))
                        | (RequestHost::Remote(_), Some("https"))
                        | (RequestHost::Lan(_), Some("http"))
                ) && origin
                    .path_and_query()
                    .is_none_or(|path| path.as_str() == "/")
                    && origin
                        .authority()
                        .is_some_and(|origin| origin.as_str().eq_ignore_ascii_case(host.as_str()))
            });
        if !same_origin || headers.get_all(header::ORIGIN).iter().count() != 1 {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    request.extensions_mut().insert(kind);
    next.run(request).await
}

fn authority(headers: &HeaderMap) -> Option<Authority> {
    if headers.get_all(header::HOST).iter().count() != 1 {
        return None;
    }
    let host: Authority = headers.get(header::HOST)?.to_str().ok()?.parse().ok()?;
    (!host.as_str().contains('@')).then_some(host)
}

async fn upgrade(
    State(state): State<Arc<HttpState>>,
    axum::Extension(host): axum::Extension<RequestHost>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(32 * 1024 * 1024)
        .on_upgrade(move |socket| websocket(socket, state, host))
}

async fn handshake(
    socket: &mut WebSocket,
    state: &HttpState,
    host: RequestHost,
    connection: &mut rpc::Connection,
) -> Option<auth::Client> {
    loop {
        let request = match socket.recv().await?.ok()? {
            Message::Text(text) => serde_json::from_str::<RpcRequest>(&text).ok()?,
            Message::Close(_) => return None,
            _ => continue,
        };
        let client = (request.method == "app.hello")
            .then(|| serde_json::from_value::<HelloParams>(request.params.clone()).ok())
            .flatten()
            .and_then(|params| state.auth.client(state, params.session.as_deref()?, &host));
        let response = if let Some(client) = &client {
            let response = rpc::dispatch(state, client, connection, request).await;
            if connection.hello {
                client.record_connection(state);
            }
            response
        } else {
            RpcResponse {
                id: request.id,
                error: Some(
                    verre_agent_api::AgentError::new(
                        ErrorCode::Unauthorized,
                        "Call app.hello with a valid session",
                    )
                    .into(),
                ),
                result: None,
            }
        };
        socket
            .send(Message::Text(serde_json::to_string(&response).ok()?.into()))
            .await
            .ok()?;
        if connection.hello {
            return client;
        }
    }
}

async fn websocket(mut socket: WebSocket, state: Arc<HttpState>, host: RequestHost) {
    const MAX_REQUESTS: usize = 32;
    const RESYNC: &str = r#"{"event":"app.resync","data":{}}"#;
    let mut connection = rpc::Connection::default();
    let mut stopping = state.stopping.clone();
    if *stopping.borrow() {
        return;
    }
    let client = tokio::select! {
        _ = stopping.changed() => return,
        result = tokio::time::timeout(Duration::from_secs(4), handshake(&mut socket, &state, host, &mut connection)) => {
            let Ok(Some(client)) = result else { return };
            client
        }
    };
    let mut events = state.core.events.subscribe();
    let transport = if client.remote() { "remote" } else { "local" };
    let presence = state.core.presence_join(client.device_key());
    connection.presence = Some(presence.id());
    connection.remote = client.remote();
    let mut requests = tokio::task::JoinSet::new();
    let mut pending_opens = HashMap::new();
    let invalidated = client.invalidated(&state, state.auth.changes());
    tokio::pin!(invalidated);
    if *stopping.borrow() {
        return;
    }
    loop {
        let mut completed = None;
        let mut self_revoked = false;
        let mut subscriptions_changed = false;
        let message = tokio::select! {
            _ = &mut invalidated => break,
            _ = stopping.changed() => break,
            incoming = socket.recv() => {
                let incoming = match incoming {
                    Some(Ok(message)) => message,
                    Some(Err(_)) => {
                        state.core.home.log(&format!("{transport} WebSocket receive failed"));
                        break;
                    }
                    None => break,
                };
                match incoming {
                    Message::Text(text) => {
                        let Ok(request) = serde_json::from_str::<RpcRequest>(&text) else {
                            break;
                        };
                        if !client.valid(&state) {
                            break;
                        }
                        let self_revoke = request.method == "remote.revokeDevice"
                            && request.params["deviceId"] == client.device_key();
                        let thread_id = request.params["threadId"].as_str().map(str::to_owned);
                        if request.method != "app.presence" {
                            state.core.heard_from(presence.id());
                        }
                        subscriptions_changed = request.method == "threads.close";
                        if self_revoke || matches!(request.method.as_str(), "threads.close" | "prefs.set" | "app.presence") {
                            if request.method == "threads.close" {
                                if let Some(id) = thread_id {
                                    pending_opens.remove(&id);
                                }
                            }
                            let response = rpc::dispatch(&state, &client, &mut connection, request).await;
                            self_revoked = self_revoke && response.error.is_none();
                            serde_json::to_string(&response)
                        } else if requests.len() >= MAX_REQUESTS {
                            serde_json::to_string(&json!({
                                "id": request.id,
                                "error": {"code": "busy", "message": "Too many concurrent requests"}
                            }))
                        } else {
                            let opened = if matches!(request.method.as_str(), "threads.open" | "threads.rollback") {
                                thread_id.inspect(|id| {
                                    pending_opens.insert(id.clone(), request.id);
                                })
                            } else {
                                None
                            };
                            let state = state.clone();
                            let client = client.clone();
                            requests.spawn(async move {
                                let mut request_connection = rpc::Connection::default();
                                request_connection.hello = true;
                                let response = rpc::dispatch(&state, &client, &mut request_connection, request).await;
                                (response, request_connection, opened)
                            });
                            continue;
                        }
                    }
                    Message::Close(frame) => {
                        if frame.is_some_and(|frame| frame.code == HEARTBEAT_TIMEOUT_CLOSE_CODE) {
                            state.core.home.log(&format!("{transport} WebSocket client heartbeat timed out"));
                        }
                        break;
                    }
                    _ => continue,
                }
            }
            Some(result) = requests.join_next(), if !requests.is_empty() => {
                let Ok((response, request_connection, opened)) = result else { continue };
                if opened.is_none_or(|id| {
                    if pending_opens.get(&id) != Some(&response.id) {
                        return false;
                    }
                    pending_opens.remove(&id);
                    true
                }) {
                    completed = Some(request_connection);
                }
                serde_json::to_string(&response)
            }
            event = events.recv() => {
                if !client.valid(&state) {
                    break;
                }
                match event {
                    Ok(event) if !connection.accepts(&event) => continue,
                    Ok(event) if matches!(&*event, verre_proto::rpc::ServerEvent::RemoteUpdated { .. }) => {
                        serde_json::to_string(&verre_proto::rpc::ServerEvent::RemoteUpdated {
                        status: auth::status(&state, Some(&client)),
                        })
                    }
                    Ok(event) => serde_json::to_string(&*event),
                    Err(broadcast::error::RecvError::Lagged(_)) if connection.hello => Ok(RESYNC.into()),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };
        let Ok(message) = message else { break };
        if self_revoked {
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                socket.send(Message::Text(message.into())).await?;
                socket.send(Message::Close(None)).await
            })
            .await;
            break;
        }
        let mut outgoing = vec![message];
        if let Some(completed) = completed {
            subscriptions_changed = true;
            match connection.merge(completed) {
                Some(events) => {
                    for event in events {
                        if connection.accepts(&event) {
                            if let Ok(message) = serde_json::to_string(&*event) {
                                outgoing.push(message);
                            }
                        }
                    }
                }
                None => outgoing.push(RESYNC.into()),
            }
        }
        if subscriptions_changed {
            state
                .core
                .presence
                .set_open(presence.id(), connection.open_threads());
        }
        for message in outgoing {
            let sent = tokio::select! {
                _ = &mut invalidated => return,
                _ = stopping.changed() => return,
                sent = tokio::time::timeout(Duration::from_secs(10), socket.send(Message::Text(message.into()))) => sent,
            };
            let failure = match sent {
                Ok(Ok(())) => continue,
                Ok(Err(_)) => "send failed",
                Err(_) => "send timed out",
            };
            state
                .core
                .home
                .log(&format!("{transport} WebSocket {failure}"));
            return;
        }
    }
}

#[derive(Deserialize)]
struct WorkspaceFileQuery {
    #[serde(default)]
    cwd: String,
    path: String,
}

async fn workspace_file(
    State(state): State<Arc<HttpState>>,
    axum::Extension(host): axum::Extension<RequestHost>,
    headers: HeaderMap,
    Query(query): Query<WorkspaceFileQuery>,
) -> Response {
    let Some(client) = auth::bearer_client(&state, &host, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(permit) = Arc::clone(&state.pdf_streams).try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many concurrent PDF previews",
        )
            .into_response();
    };
    let params = verre_proto::rpc::WorkspaceFileParams {
        cwd: query.cwd,
        path: query.path,
        workspace_only: None,
    };
    match state.core.open_workspace_pdf(params, client.remote()).await {
        Ok((file, size, name)) => {
            let safe_name: String = name
                .chars()
                .filter(|ch| ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | ';'))
                .collect();
            let filename = if safe_name.is_empty() {
                "document.pdf"
            } else {
                &safe_name
            };
            let max_bytes = size.min(crate::workspace::PDF_LIMIT as u64);
            let reader = tokio::fs::File::from_std(file).take(max_bytes);
            let body_stream = stream::unfold((reader, permit), |(mut reader, permit)| async move {
                let mut buf = vec![0u8; PDF_STREAM_CHUNK];
                match reader.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some((Ok::<Vec<u8>, io::Error>(buf), (reader, permit)))
                    }
                    Err(error) => Some((Err(error), (reader, permit))),
                }
            });
            let mut response = Response::new(Body::from_stream(body_stream));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/pdf"),
            );
            response.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            if let Ok(len) = HeaderValue::from_str(&max_bytes.to_string()) {
                response.headers_mut().insert(header::CONTENT_LENGTH, len);
            }
            if let Ok(disposition) =
                HeaderValue::from_str(&format!("inline; filename=\"{filename}\""))
            {
                response
                    .headers_mut()
                    .insert(header::CONTENT_DISPOSITION, disposition);
            }
            response
        }
        Err(error) => {
            let status = match error.code {
                ErrorCode::Unauthorized => StatusCode::FORBIDDEN,
                ErrorCode::NotFound => StatusCode::NOT_FOUND,
                ErrorCode::BadRequest => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, error.message).into_response()
        }
    }
}

async fn static_ui(State(state): State<Arc<HttpState>>, request: Request) -> Response {
    let uri = request.uri();
    if uri.path() == "/api" || uri.path().starts_with("/api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let target = uri.path().trim_start_matches('/');
    let target = if target.is_empty() {
        "index.html"
    } else {
        target
    };
    if target.contains(['\\', ':'])
        || Path::new(target)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut asset = None;
    if let Some(root) = &state.web_dir {
        if let Ok(root) = tokio::fs::canonicalize(root).await {
            for name in [target, "index.html"] {
                if let Ok(path) = tokio::fs::canonicalize(root.join(name)).await {
                    if path.starts_with(&root) {
                        if let Ok(bytes) = tokio::fs::read(path).await {
                            asset = Some((name, Body::from(bytes)));
                            break;
                        }
                    }
                }
            }
        }
    } else {
        asset = embedded(target).or_else(|| embedded("index.html"));
    }
    let (name, body) = asset.unwrap_or_else(|| ("index.html", Body::from(PLACEHOLDER)));
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        body
    };
    let mut response = Response::new(body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.as_ref()).unwrap(),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let cache_control = if name.starts_with("assets/") {
        HeaderValue::from_static("public, max-age=31536000, immutable")
    } else {
        HeaderValue::from_static("no-cache")
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, cache_control);
    response
}

fn embedded(name: &str) -> Option<(&str, Body)> {
    let (_, bytes) = EMBEDDED.iter().find(|(path, _)| *path == name)?;
    Some((name, Body::from(*bytes)))
}

#[cfg(test)]
mod port_tests {
    use super::*;

    #[tokio::test]
    async fn chooses_a_stable_default_and_skips_bound_ports() {
        let first = bind_loopback(None).await.unwrap();
        let second = bind_loopback(None).await.unwrap();
        let first_port = first.local_addr().unwrap().port();
        assert!(first_port >= DEFAULT_PORT);
        assert!(second.local_addr().unwrap().port() > first_port);
    }

    #[tokio::test]
    async fn lagging_websocket_requests_resynchronization_without_closing() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite};
        use verre_proto::rpc::ServerEvent;

        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let session = home.new_local_session().unwrap();
        let core = Core::new(home, crate::registry::Registry::default());
        let server = Server::bind(core.clone(), Some(0)).await.unwrap();
        let request = format!("ws://{}/api/ws", server.address());
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopping.await;
        }));
        let (mut socket, _) = connect_async(request).await.unwrap();
        socket.send(tungstenite::Message::Text(json!({
            "id": 1, "method": "app.hello", "params": {"protocolVersion": 1, "clientName": "test", "session": session},
        }).to_string().into())).await.unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap()["id"],
            1
        );
        for _ in 0..2048 {
            core.publish(ServerEvent::ProjectsUpdated {
                projects: Vec::new(),
            });
        }
        let frame = socket.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap()["event"],
            "app.resync"
        );
        socket
            .send(tungstenite::Message::Text(
                json!({
                    "id": 2, "method": "projects.list", "params": {},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let value: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if value["id"] == 2 {
                    assert_eq!(value["result"]["projects"], json!([]));
                    break;
                }
            }
        })
        .await
        .unwrap();
        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
    }
}
