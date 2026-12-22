//! Other machines running Verre that this one is paired with. The core keeps their sessions and
//! relays its own local clients to them, so the UI never holds a host's credentials. A paired
//! device of this machine cannot use the relay: it would inherit control of every saved host.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as UrlPath, RawQuery, State,
    },
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::{
    tungstenite::{self, handshake::derive_accept_key, protocol::WebSocketConfig},
    WebSocketStream,
};
use verre_agent_api::{AgentError, Result};
use verre_proto::{
    rpc::{
        AppInfo, AuthSession, ErrorCode, HelloParams, HostCheck, HostState, RpcRequest,
        RpcResponse, SavedHost, ServerEvent,
    },
    PROTOCOL_VERSION,
};

use super::{
    auth::{self, Client, ExternalOrigin},
    HttpState, RequestHost, MAX_WS_MESSAGE, UPLOAD_TIMEOUT,
};
use crate::{
    bad_request,
    home::{secret, Home, Host},
    internal, not_found,
};

const MAX_HOSTS: usize = 16;
const MAX_NAME: usize = 60;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// The first version whose hosts take uploaded images by reference, which this client relies on.
const OLDEST_HOST: [u32; 3] = [0, 7, 13];

type HostSocket = WebSocketStream<reqwest::Upgraded>;

pub(super) struct Hosts {
    http: reqwest::Client,
}

impl Hosts {
    pub(super) fn new() -> Result<Self> {
        Self::build(reqwest::Client::builder())
    }

    fn build(builder: reqwest::ClientBuilder) -> Result<Self> {
        let http = builder
            .user_agent(concat!("verre/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            // A WebSocket upgrade needs HTTP/1.1.
            .http1_only()
            .build()
            .map_err(internal)?;
        Ok(Self { http })
    }

    /// Sends requests for `name` to `address` without DNS.
    #[cfg(test)]
    pub(super) fn resolving(name: &str, address: std::net::SocketAddr) -> Self {
        Self::build(reqwest::Client::builder().resolve(name, address)).unwrap()
    }

    /// The version a reachable host runs, or why it cannot be reached.
    async fn version(&self, address: &str) -> std::result::Result<String, String> {
        let response = self
            .http
            .get(format!("{address}/api/health"))
            .timeout(CONNECT_TIMEOUT)
            .send()
            .await
            .map_err(describe)?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        let health: Value = response.json().await.map_err(describe)?;
        health["version"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "No Verre host answered at this address".into())
    }

    /// Signs in the way a client would, so what this reports is what a client will meet.
    async fn check(&self, host: &Host) -> HostCheck {
        let version = match self.version(&host.address).await {
            Ok(version) => version,
            Err(message) => {
                return HostCheck {
                    state: HostState::Offline,
                    version: None,
                    message: Some(message),
                }
            }
        };
        let (state, message) = if supported(&version) {
            match self.call(host, "app.ping", json!({})).await {
                Ok(_) => (HostState::Ready, None),
                Err(error) => {
                    let state = match error.code {
                        ErrorCode::Unauthorized => HostState::Unpaired,
                        ErrorCode::BadRequest => HostState::Incompatible,
                        _ => HostState::Offline,
                    };
                    (state, Some(error.message))
                }
            }
        } else {
            (HostState::Incompatible, None)
        };
        HostCheck {
            state,
            version: Some(version),
            message,
        }
    }

    /// Exchanges a pairing code for a session. The session is proposed by this side, so asking
    /// again after a lost answer returns the same pairing instead of using the code twice.
    async fn pair(&self, address: &str, code: &str) -> Result<String> {
        let proposed = format!("{}.{}", secret(16)?, secret(32)?);
        let request = || {
            self.http
                .post(format!("{address}/api/auth/pair"))
                .timeout(REQUEST_TIMEOUT)
                .json(&json!({
                    "code": code,
                    "deviceName": crate::hostname().chars().take(100).collect::<String>(),
                    "proposedSession": proposed,
                }))
                .send()
        };
        let response = match request().await {
            Ok(response) => response,
            Err(_) => request().await.map_err(|error| internal(describe(error)))?,
        };
        match response.status() {
            status if status.is_success() => {
                let paired: AuthSession = response.json().await.map_err(internal)?;
                Ok(paired.session)
            }
            StatusCode::UNAUTHORIZED => Err(bad_request("Invalid or expired pairing code")),
            StatusCode::TOO_MANY_REQUESTS => Err(AgentError::new(
                ErrorCode::Busy,
                "Too many attempts. Create a new pairing code on the host.",
            )),
            status => Err(internal(format!("HTTP {}", status.as_u16()))),
        }
    }

    async fn connect(&self, host: &Host) -> Result<HostSocket> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(internal)?;
        let key = BASE64.encode(nonce);
        let connect = async {
            let response = self
                .http
                .get(format!("{}/api/ws", host.address))
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, &key)
                .send()
                .await
                .map_err(|error| internal(describe(error)))?;
            if response.status() != StatusCode::SWITCHING_PROTOCOLS {
                return Err(internal(format!("HTTP {}", response.status().as_u16())));
            }
            let accepted = response
                .headers()
                .get(header::SEC_WEBSOCKET_ACCEPT)
                .is_some_and(|accept| {
                    accept.as_bytes() == derive_accept_key(key.as_bytes()).as_bytes()
                });
            if !accepted {
                return Err(internal("The host did not accept the WebSocket"));
            }
            response.upgrade().await.map_err(internal)
        };
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| internal("The host did not answer in time"))??;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_MESSAGE))
            .max_frame_size(Some(MAX_WS_MESSAGE));
        Ok(WebSocketStream::from_raw_socket(
            stream,
            tungstenite::protocol::Role::Client,
            Some(config),
        )
        .await)
    }

    /// Signs in to a host and makes one request there.
    async fn call(&self, host: &Host, method: &str, params: Value) -> Result<(AppInfo, Value)> {
        let mut socket = self.connect(host).await?;
        let hello = json!({
            "clientName": "verre-core",
            "protocolVersion": PROTOCOL_VERSION,
            "session": host.session,
        });
        let run = async {
            let info = request(&mut socket, 1, "app.hello", hello).await?;
            let info = serde_json::from_value(info).map_err(internal)?;
            Ok((info, request(&mut socket, 2, method, params).await?))
        };
        let result = tokio::time::timeout(REQUEST_TIMEOUT, run)
            .await
            .map_err(|_| internal("The host did not answer in time"))?;
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.close(None)).await;
        result
    }
}

async fn request(socket: &mut HostSocket, id: u64, method: &str, params: Value) -> Result<Value> {
    let frame = json!({"id": id, "method": method, "params": params}).to_string();
    socket
        .send(tungstenite::Message::Text(frame.into()))
        .await
        .map_err(internal)?;
    while let Some(message) = socket.next().await {
        let tungstenite::Message::Text(text) = message.map_err(internal)? else {
            continue;
        };
        let Ok(response) = serde_json::from_str::<RpcResponse>(&text) else {
            continue;
        };
        if response.id != id {
            continue;
        }
        return match response.error {
            Some(error) => Err(AgentError::new(error.code, error.message)),
            None => Ok(response.result.unwrap_or_default()),
        };
    }
    Err(internal("The host closed the connection"))
}

/// The innermost cause, which names the actual problem (DNS, refused, certificate).
fn describe(error: reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = &error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

fn supported(version: &str) -> bool {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let version = [(); 3].map(|()| parts.next().unwrap_or(0));
    version >= OLDEST_HOST
}

fn saved(id: &str, host: &Host) -> SavedHost {
    SavedHost {
        id: id.into(),
        name: host.name.clone(),
        address: host.address.clone(),
    }
}

pub(super) fn list(home: &Home) -> Vec<SavedHost> {
    let mut hosts: Vec<_> = home.read_state(|state| {
        state
            .hosts
            .iter()
            .map(|(id, host)| saved(id, host))
            .collect()
    });
    hosts.sort_by_key(|host| host.name.to_lowercase());
    hosts
}

fn find(home: &Home, id: &str) -> Result<Host> {
    home.read_state(|state| state.hosts.get(id).cloned())
        .ok_or_else(|| not_found("Unknown host"))
}

fn clean_name(name: &str) -> Option<String> {
    let name: String = name.trim().chars().take(MAX_NAME).collect();
    (!name.is_empty()).then_some(name)
}

fn changed(state: &HttpState) {
    state.auth.changed();
    state.core.publish(ServerEvent::HostsUpdated {
        hosts: list(&state.core.home),
    });
}

pub(super) async fn add(state: &HttpState, address: &str, code: &str) -> Result<SavedHost> {
    let address = ExternalOrigin::parse(address)?.url;
    add_origin(state, address, code).await
}

async fn add_origin(state: &HttpState, address: String, code: &str) -> Result<SavedHost> {
    let code = code.trim();
    if code.is_empty() {
        return Err(bad_request("Enter the pairing code the host shows"));
    }
    let home = &state.core.home;
    let (existing, full) = home.read_state(|state| {
        let existing = state
            .hosts
            .iter()
            .find(|(_, host)| host.address == address)
            .map(|(id, host)| (id.clone(), host.name.clone()));
        (existing, state.hosts.len() >= MAX_HOSTS)
    });
    if existing.is_none() && full {
        return Err(bad_request(format!(
            "At most {MAX_HOSTS} hosts can be saved"
        )));
    }
    let version = state
        .hosts
        .version(&address)
        .await
        .map_err(|message| internal(format!("Could not reach the host: {message}")))?;
    if !supported(&version) {
        return Err(bad_request(format!(
            "The host runs Verre {version}. Update it to {} or later.",
            OLDEST_HOST.map(|part| part.to_string()).join(".")
        )));
    }
    let mut host = Host {
        name: String::new(),
        session: state.hosts.pair(&address, code).await?,
        address,
    };
    let (id, name) = match existing {
        Some(existing) => existing,
        None => {
            let reported = state.hosts.call(&host, "app.ping", json!({})).await;
            let name = reported
                .ok()
                .map(|(info, _)| info.hostname)
                .filter(|name| name != "localhost")
                .and_then(|name| clean_name(&name))
                .unwrap_or_else(|| address_label(&host.address));
            (secret(8)?, name)
        }
    };
    host.name = name;
    let entry = saved(&id, &host);
    home.change_state(|state| state.hosts.insert(id, host))?;
    changed(state);
    Ok(entry)
}

fn address_label(address: &str) -> String {
    let authority = address.split_once("://").map_or(address, |(_, rest)| rest);
    super::host_label(authority).unwrap_or_else(|| authority.to_owned())
}

pub(super) fn rename(state: &HttpState, id: &str, name: &str) -> Result<SavedHost> {
    let name = clean_name(name).ok_or_else(|| bad_request("Enter a name"))?;
    find(&state.core.home, id)?;
    let host = state
        .core
        .home
        .change_state(|state| {
            state.hosts.get_mut(id).map(|host| {
                host.name = name;
                saved(id, host)
            })
        })?
        .ok_or_else(|| not_found("Unknown host"))?;
    state.core.publish(ServerEvent::HostsUpdated {
        hosts: list(&state.core.home),
    });
    Ok(host)
}

/// Forgets a host and, when it can be reached, revokes this machine's pairing there.
pub(super) async fn remove(state: &HttpState, id: &str) -> Result<bool> {
    let host = find(&state.core.home, id)?;
    let device = host.session.split('.').next().unwrap_or_default();
    let revoked = match state
        .hosts
        .call(&host, "remote.revokeDevice", json!({"deviceId": device}))
        .await
    {
        Ok(_) => true,
        // An unknown session means the host has already dropped the pairing.
        Err(error) => error.code == ErrorCode::Unauthorized,
    };
    state
        .core
        .home
        .change_state(|state| state.hosts.remove(id))?;
    changed(state);
    Ok(revoked)
}

pub(super) async fn check(state: &HttpState, id: &str) -> Result<HostCheck> {
    let host = find(&state.core.home, id)?;
    Ok(state.hosts.check(&host).await)
}

pub(super) async fn upgrade(
    State(state): State<Arc<HttpState>>,
    axum::Extension(host): axum::Extension<RequestHost>,
    UrlPath(id): UrlPath<String>,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !matches!(host, RequestHost::Local) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade
        .max_message_size(MAX_WS_MESSAGE)
        .max_frame_size(MAX_WS_MESSAGE)
        .on_upgrade(move |socket| async move {
            let mut stopping = state.stopping.clone();
            tokio::select! {
                _ = stopping.wait_for(|stopping| *stopping) => {}
                () = relay(socket, &state, &id) => {}
            }
        })
}

/// The local client signs in with its own session, which is swapped for the host's. After that
/// frames pass through unread in both directions.
async fn relay(mut socket: WebSocket, state: &HttpState, id: &str) {
    let hello = async {
        loop {
            match socket.recv().await?.ok()? {
                Message::Text(text) => return serde_json::from_str::<RpcRequest>(&text).ok(),
                Message::Close(_) => return None,
                _ => continue,
            }
        }
    };
    let Ok(Some(mut hello)) = tokio::time::timeout(Duration::from_secs(4), hello).await else {
        return;
    };
    let client = (hello.method == "app.hello")
        .then(|| serde_json::from_value::<HelloParams>(hello.params.clone()).ok())
        .flatten()
        .and_then(|params| {
            state
                .auth
                .client(state, params.session.as_deref()?, &RequestHost::Local)
        });
    let connected = match &client {
        Some(_) => match find(&state.core.home, id) {
            Ok(host) => state
                .hosts
                .connect(&host)
                .await
                .map(|remote| (host, remote)),
            Err(error) => Err(error),
        },
        None => Err(AgentError::new(
            ErrorCode::Unauthorized,
            "Call app.hello with a valid session",
        )),
    };
    let (Some(client), (host, mut remote)) = (match connected {
        Ok(connected) => (client, connected),
        Err(error) => {
            let response = RpcResponse {
                id: hello.id,
                result: None,
                error: Some(error.into()),
            };
            if let Ok(response) = serde_json::to_string(&response) {
                let _ = socket.send(Message::Text(response.into())).await;
            }
            return;
        }
    }) else {
        return;
    };
    hello.params["session"] = Value::String(host.session.clone());
    let Ok(hello) = serde_json::to_string(&hello) else {
        return;
    };
    if remote
        .send(tungstenite::Message::Text(hello.into()))
        .await
        .is_err()
    {
        return;
    }

    let mut changes = state.auth.changes();
    let revoked = async {
        while client.valid(state)
            && state.core.home.read_state(|state| {
                state
                    .hosts
                    .get(id)
                    .is_some_and(|now| now.session == host.session)
            })
            && changes.changed().await.is_ok()
        {}
    };
    let (mut remote_sink, mut remote_stream) = remote.split();
    let (mut local_sink, mut local_stream) = socket.split();
    let up = async {
        while let Some(Ok(message)) = local_stream.next().await {
            let message = match message {
                Message::Text(text) => tungstenite::Message::Text(text.as_str().into()),
                Message::Binary(data) => tungstenite::Message::Binary(data),
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => continue,
            };
            if remote_sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), remote_sink.close()).await;
    };
    let down = async {
        while let Some(Ok(message)) = remote_stream.next().await {
            let message = match message {
                tungstenite::Message::Text(text) => Message::Text(text.as_str().into()),
                tungstenite::Message::Binary(data) => Message::Binary(data),
                tungstenite::Message::Close(_) => break,
                _ => continue,
            };
            if local_sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), local_sink.close()).await;
    };
    tokio::select! {
        () = revoked => {}
        () = up => {}
        () = down => {}
    }
}

/// The HTTP calls a client makes besides its WebSocket: images and PDF previews.
fn forwardable(method: &Method, path: &str) -> bool {
    match path.split_once('/') {
        None => path == "attachments" && method == Method::POST,
        Some(("attachments", id)) => {
            matches!(*method, Method::GET | Method::DELETE)
                && !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        }
        Some(("workspace", "file")) => method == Method::GET,
        Some(_) => false,
    }
}

pub(super) async fn forward(
    State(state): State<Arc<HttpState>>,
    axum::Extension(host): axum::Extension<RequestHost>,
    UrlPath((id, path)): UrlPath<(String, String)>,
    RawQuery(query): RawQuery,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !matches!(
        auth::bearer_client(&state, &host, &headers),
        Some(Client::Local { .. })
    ) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !forwardable(&method, &path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(host) = find(&state.core.home, &id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let query = query.map(|query| format!("?{query}")).unwrap_or_default();
    let upload = method == Method::POST;
    let mut request = state
        .hosts
        .http
        .request(method, format!("{}/api/{path}{query}", host.address))
        .bearer_auth(&host.session)
        .timeout(UPLOAD_TIMEOUT);
    if upload {
        request = request.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }
    let received = match request.send().await {
        Ok(received) => received,
        Err(error) => return (StatusCode::BAD_GATEWAY, describe(error)).into_response(),
    };
    let status = received.status();
    let passed = [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_DISPOSITION,
    ]
    .map(|name| (name.clone(), received.headers().get(&name).cloned()));
    let mut response = Response::new(Body::from_stream(received.bytes_stream()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    for (name, value) in passed {
        if let Some(value) = value {
            headers.insert(name, value);
        }
    }
    // The bytes come from another machine but are served from this origin.
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_SECURITY_POLICY, "sandbox"),
        (header::CACHE_CONTROL, "private, no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use tokio::{sync::oneshot, task::JoinHandle};
    use tokio_tungstenite::{connect_async, tungstenite::Message as Frame, MaybeTlsStream};

    use super::{super::Server, *};
    use crate::{registry::Registry, Core};

    const NAME: &str = "verre.example.test";

    struct Running {
        state: Arc<HttpState>,
        root: tempfile::TempDir,
        stop: Option<oneshot::Sender<()>>,
        task: JoinHandle<()>,
    }

    impl Running {
        async fn start(relay_to: Option<SocketAddr>) -> Self {
            let root = tempfile::tempdir().unwrap();
            let home = Home::open(root.path().join("verre"), root.path().join("user")).unwrap();
            let core = Core::new(home, Registry::new([]).unwrap());
            let mut server = Server::bind(core, Some(0)).await.unwrap();
            match relay_to {
                Some(address) => {
                    Arc::get_mut(&mut server.state).unwrap().hosts = Hosts::resolving(NAME, address)
                }
                None => server
                    .enable_remote_proxy(&format!("https://{NAME}:{}", server.address().port()))
                    .unwrap(),
            }
            let state = server.state.clone();
            let (stop, stopped) = oneshot::channel();
            let task = tokio::spawn(async move {
                let _ = server
                    .serve(async move {
                        let _ = stopped.await;
                    })
                    .await;
            });
            Self {
                state,
                root,
                stop: Some(stop),
                task,
            }
        }

        async fn stop(mut self) {
            self.stop.take().unwrap().send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), self.task)
                .await
                .unwrap()
                .unwrap();
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.state.address)
        }

        fn origin(&self) -> String {
            format!("http://{NAME}:{}", self.state.address.port())
        }

        async fn code(&self, manage: bool) -> String {
            let (port, token) = Home::running_at(&self.root.path().join("verre")).unwrap();
            assert_eq!(port, self.state.address.port());
            auth::request_pairing(port, &token, manage)
                .await
                .unwrap()
                .code
        }

        async fn session(&self) -> String {
            let token = self.state.core.home.local_token();
            let session: AuthSession = reqwest::Client::new()
                .post(self.url("/api/auth/local"))
                .json(&json!({"token": token}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            session.session
        }

        async fn relay(&self, id: &str) -> Socket {
            let address = format!("ws://{}/api/hosts/{id}/ws", self.state.address);
            connect_async(address).await.unwrap().0
        }
    }

    type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    async fn ask(socket: &mut Socket, id: u64, method: &str, params: Value) -> RpcResponse {
        let frame = json!({"id": id, "method": method, "params": params}).to_string();
        socket.send(Frame::Text(frame.into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let Ok(response) = serde_json::from_slice::<RpcResponse>(&frame.into_data()) else {
                    continue;
                };
                if response.id == id {
                    return response;
                }
            }
        })
        .await
        .unwrap()
    }

    fn hello(session: &str) -> Value {
        json!({"clientName": "test", "protocolVersion": PROTOCOL_VERSION, "session": session})
    }

    async fn closed(socket: &mut Socket) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = socket.next().await {
                if frame.is_close() {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_client_controls_a_paired_host() {
        let remote = Running::start(None).await;
        let local = Running::start(Some(remote.state.address)).await;
        let state = &local.state;

        let wrong = add_origin(state, remote.origin(), "WRONGCODE").await;
        assert_eq!(wrong.unwrap_err().code, ErrorCode::BadRequest);
        let host = add_origin(state, remote.origin(), &remote.code(true).await)
            .await
            .unwrap();
        assert!(!host.name.is_empty());
        let renamed = rename(state, &host.id, "  Server  ").unwrap();
        assert_eq!(renamed.name, "Server");
        let again = add_origin(state, remote.origin(), &remote.code(true).await)
            .await
            .unwrap();
        assert_eq!((again.id, again.name), (host.id.clone(), "Server".into()));
        assert_eq!(list(&state.core.home).len(), 1);
        assert_eq!(
            check(state, &host.id).await.unwrap().state,
            HostState::Ready
        );

        let session = local.session().await;
        let mut socket = local.relay(&host.id).await;
        let info = ask(&mut socket, 1, "app.hello", hello(&session)).await;
        let info: AppInfo = serde_json::from_value(info.result.unwrap()).unwrap();
        assert!(info.remote_client && info.manage_host);
        assert!(ask(&mut socket, 2, "threads.active", json!({}))
            .await
            .error
            .is_none());
        let nested = ask(&mut socket, 3, "hosts.list", json!({})).await;
        assert_eq!(nested.error.unwrap().code, ErrorCode::Unauthorized);

        let mut stranger = local.relay(&host.id).await;
        let refused = ask(&mut stranger, 1, "app.hello", hello("not-a-session")).await;
        assert_eq!(refused.error.unwrap().code, ErrorCode::Unauthorized);
        closed(&mut stranger).await;

        let revoked = remove(state, &host.id).await.unwrap();
        assert!(revoked);
        closed(&mut socket).await;
        assert!(list(&state.core.home).is_empty());
        assert!(check(state, &host.id).await.is_err());
        local.stop().await;
        remote.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_relay_forwards_only_what_the_ui_needs_and_only_for_local_clients() {
        let remote = Running::start(None).await;
        let local = Running::start(Some(remote.state.address)).await;
        let host = add_origin(&local.state, remote.origin(), &remote.code(true).await)
            .await
            .unwrap();
        let session = local.session().await;
        let http = reqwest::Client::builder()
            .resolve(NAME, remote.state.address)
            .build()
            .unwrap();
        let path = |rest: &str| local.url(&format!("/api/hosts/{}/{rest}", host.id));

        let png =
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89"
                .to_vec();
        let upload = || {
            http.post(path("attachments"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(png.clone())
        };
        assert_eq!(upload().send().await.unwrap().status(), 401);
        let stored = upload().bearer_auth(&session).send().await.unwrap();
        assert_eq!(stored.status(), 200, "{}", stored.text().await.unwrap());
        let stored: Value = stored.json().await.unwrap();
        let id = stored["id"].as_str().unwrap();
        let fetched = http
            .get(path(&format!("attachments/{id}")))
            .bearer_auth(&session)
            .send()
            .await
            .unwrap();
        assert_eq!(fetched.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(
            fetched.headers()[header::CONTENT_SECURITY_POLICY],
            "sandbox"
        );
        assert_eq!(fetched.bytes().await.unwrap(), png);
        let removed = http
            .delete(path(&format!("attachments/{id}")))
            .bearer_auth(&session)
            .send()
            .await
            .unwrap();
        assert!(removed.status().is_success());
        for hidden in ["auth/session", "attachments/..%2Fauth%2Fsession", "health"] {
            let response = http
                .get(path(hidden))
                .bearer_auth(&session)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 404, "{hidden}");
        }

        // A device paired with a machine must not reach the hosts that machine controls.
        let device = local
            .state
            .hosts
            .pair(&remote.origin(), &remote.code(true).await)
            .await
            .unwrap();
        let inherited = http
            .get(format!(
                "{}/api/hosts/{}/attachments/1",
                remote.origin(),
                host.id
            ))
            .bearer_auth(&device)
            .send()
            .await
            .unwrap();
        assert_eq!(inherited.status(), 401);
        let target = Host {
            name: String::new(),
            address: remote.origin(),
            session: device,
        };
        let listed = local
            .state
            .hosts
            .call(&target, "hosts.list", json!({}))
            .await;
        assert_eq!(listed.unwrap_err().code, ErrorCode::Unauthorized);

        let paired = remote
            .state
            .core
            .home
            .change_state(|state| std::mem::take(&mut state.devices).len())
            .unwrap();
        assert_eq!(paired, 2);
        let state = check(&local.state, &host.id).await.unwrap().state;
        assert_eq!(state, HostState::Unpaired);
        remote.stop().await;
        let state = check(&local.state, &host.id).await.unwrap().state;
        assert_eq!(state, HostState::Offline);
        assert!(!remove(&local.state, &host.id).await.unwrap());
        local.stop().await;
    }

    #[tokio::test]
    async fn a_pairing_code_needs_a_running_core_and_the_local_token() {
        let root = tempfile::tempdir().unwrap();
        assert!(Home::running_at(root.path()).is_err());
        assert!(!root.path().join("core.lock").exists());
        let core = Running::start(None).await;
        let port = core.state.address.port();
        assert!(auth::request_pairing(port, "guess", false).await.is_err());
        let data = core.root.path().join("verre");
        let token = core.state.core.home.local_token();
        let forwarded = reqwest::Client::new()
            .post(core.url("/api/auth/pairing"))
            .header("x-forwarded-for", "192.0.2.1")
            .json(&json!({"token": token}))
            .send()
            .await
            .unwrap();
        assert_eq!(forwarded.status(), 403);
        assert!(Home::running_at(&data).is_ok());
    }

    #[tokio::test]
    async fn the_installed_app_is_named_after_its_host() {
        for (file, source, expected) in [
            (
                "index.html",
                include_str!("../../../../apps/web/index.html"),
                [
                    r#"<title>Verre · oracle</title>"#,
                    r#"content="Verre · oracle""#,
                ],
            ),
            (
                "manifest.webmanifest",
                include_str!("../../../../apps/web/public/manifest.webmanifest"),
                [
                    r#""name": "Verre · oracle""#,
                    r#""short_name": "Verre · oracle""#,
                ],
            ),
        ] {
            let body =
                super::super::with_app_name(file, Body::from(source), "Verre · oracle").await;
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let named = std::str::from_utf8(&bytes).unwrap();
            for text in expected {
                assert!(named.contains(text), "{file} lacks {text}");
            }
        }
    }

    #[test]
    fn versions_and_labels_are_read_from_what_a_host_reports() {
        for (version, expected) in [
            ("0.7.12", false),
            ("0.7.13", true),
            ("0.8.0-beta.1", true),
            ("1.0.0", true),
            ("", false),
        ] {
            assert_eq!(supported(version), expected, "{version}");
        }
        assert_eq!(address_label("https://oracle.tail.ts.net:8443"), "oracle");
        assert_eq!(
            address_label("https://203.0.113.4:8443"),
            "203.0.113.4:8443"
        );
    }
}
