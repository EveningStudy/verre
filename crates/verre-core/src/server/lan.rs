use std::{
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    time::Duration,
};

use axum::{http::uri::Authority, Router};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use verre_agent_api::Result;

use crate::{bad_request, internal};

/// Marks requests that arrived on the LAN listener, so they are never treated as local.
#[derive(Clone, Copy)]
pub(super) struct LanListener;

pub(super) struct LanServer {
    pub(super) authority: Authority,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl LanServer {
    /// Listens on the local network address, which must be `expected` when that is given.
    pub(super) async fn start(
        router: Router,
        port: u16,
        expected: Option<Ipv4Addr>,
    ) -> Result<Self> {
        let ip = address().ok_or_else(|| {
            bad_request(
                "No local network address found. Connect this computer to Wi-Fi or Ethernet; a VPN that carries all traffic also hides it.",
            )
        })?;
        if expected.is_some_and(|expected| expected != ip) {
            return Err(bad_request(
                "This computer is on a different network than when local network access was turned on",
            ));
        }
        let listener = match TcpListener::bind((ip, port)).await {
            Ok(listener) => listener,
            Err(_) => TcpListener::bind((ip, 0)).await.map_err(internal)?,
        };
        let address = listener.local_addr().map_err(internal)?;
        let authority = address.to_string().parse().map_err(internal)?;
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
        });
        Ok(Self {
            authority,
            stop,
            task,
        })
    }

    pub(super) async fn stop(self) {
        let _ = self.stop.send(());
        let mut task = self.task;
        if tokio::time::timeout(Duration::from_secs(2), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

/// The private IPv4 address of the interface that carries the default route.
fn address() -> Option<Ipv4Addr> {
    let ip = match env::var("VERRE_TEST_LAN_ADDRESS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        Some(ip) => ip,
        None => {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
            // Connecting a UDP socket only picks a route; nothing is sent to this documentation address.
            socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
            match socket.local_addr().ok()?.ip() {
                IpAddr::V4(ip) => ip,
                IpAddr::V6(_) => return None,
            }
        }
    };
    (ip.is_private() || ip.is_loopback()).then_some(ip)
}
