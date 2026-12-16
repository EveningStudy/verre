use std::{
    collections::HashSet,
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    time::Duration,
};

use axum::{http::uri::Authority, Router};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use verre_agent_api::Result;
use verre_proto::rpc::LanInterface;

use crate::{bad_request, internal};

/// Marks requests that arrived on the LAN listener, so they are never treated as local.
#[derive(Clone, Copy)]
pub(super) struct LanListener;

pub(super) struct LanServer {
    pub(super) ip: Ipv4Addr,
    pub(super) authority: Authority,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl LanServer {
    /// Listens on the chosen private/VPN IPv4 interface, or the preferred available one when omitted.
    pub(super) async fn start(
        router: Router,
        port: u16,
        selected: Option<Ipv4Addr>,
        tailscale_ips: &[Ipv4Addr],
        resuming: bool,
    ) -> Result<Self> {
        let available = enumerate_interfaces(tailscale_ips);
        let ip = match selected {
            Some(requested) => {
                if !available.iter().any(|(_, ip)| *ip == requested) {
                    return Err(bad_request(if resuming {
                        "This computer is on a different network than when local network access was turned on"
                    } else {
                        "The selected network address is not available on this computer"
                    }));
                }
                requested
            }
            None => available.first().map(|(_, ip)| *ip).ok_or_else(|| {
                bad_request(
                    "No private or VPN network address found. Connect to Wi-Fi, Ethernet, Tailscale, or ZeroTier.",
                )
            })?,
        };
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
            ip,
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

/// Lists private and recognized VPN IPv4 interfaces on this host, ordered with the default-route
/// LAN interface first, VPN overlays next, and local virtual bridges last.
pub(super) fn interfaces(tailscale_ips: &[Ipv4Addr]) -> Vec<LanInterface> {
    enumerate_interfaces(tailscale_ips)
        .into_iter()
        .map(|(iface, _)| iface)
        .collect()
}

/// RFC 6598 shared address space (`100.64.0.0/10`), used by Tailscale and some private VPNs,
/// as well as carrier CGNAT on WAN/cellular links.
fn is_shared_cgnat(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

/// Accepts RFC 1918 private addresses, and `100.64.0.0/10` only when confirmed as Tailscale
/// or a recognized VPN overlay adapter (never an unrecognized carrier CGNAT interface).
fn is_allowed_interface(name: &str, ip: Ipv4Addr, tailscale_ips: &[Ipv4Addr]) -> bool {
    if ip.is_private() {
        return true;
    }
    is_shared_cgnat(ip)
        && (tailscale_ips.contains(&ip) || is_vpn_overlay(&name.to_ascii_lowercase()))
}

fn enumerate_interfaces(tailscale_ips: &[Ipv4Addr]) -> Vec<(LanInterface, Ipv4Addr)> {
    if let Ok(raw) = env::var("VERRE_TEST_LAN_ADDRESS") {
        return parse_test_interfaces(&raw, tailscale_ips);
    }
    let default_ip = default_route_ip();
    let mut raw = platform_interfaces();
    // Fallback to the default-route RFC 1918 IP if OS enumeration returned nothing for it.
    if let Some(ip) = default_ip.filter(|ip| ip.is_private()) {
        if !raw.iter().any(|(_, existing)| *existing == ip) {
            raw.push(("LAN".to_owned(), ip));
        }
    }
    rank_interfaces(raw, default_ip, tailscale_ips, false)
}

fn parse_test_interfaces(raw: &str, tailscale_ips: &[Ipv4Addr]) -> Vec<(LanInterface, Ipv4Addr)> {
    let mut parsed = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (name, addr) = match entry.split_once('=') {
            Some((name, addr)) => (name.trim(), addr.trim()),
            None => ("LAN", entry),
        };
        let Ok(ip) = addr.parse::<Ipv4Addr>() else {
            continue;
        };
        let name = if name.is_empty() { "LAN" } else { name };
        parsed.push((name.to_owned(), ip));
    }
    let default_ip = parsed.first().map(|(_, ip)| *ip);
    rank_interfaces(parsed, default_ip, tailscale_ips, true)
}

fn rank_interfaces(
    raw: Vec<(String, Ipv4Addr)>,
    default_ip: Option<Ipv4Addr>,
    tailscale_ips: &[Ipv4Addr],
    allow_loopback: bool,
) -> Vec<(LanInterface, Ipv4Addr)> {
    let mut entries: Vec<(u8, String, Ipv4Addr)> = raw
        .into_iter()
        .filter(|(name, ip)| {
            is_allowed_interface(name, *ip, tailscale_ips) || (allow_loopback && ip.is_loopback())
        })
        .map(|(name, ip)| {
            let is_tailscale = tailscale_ips.contains(&ip);
            let label = display_name(&name, is_tailscale);
            let default_route = default_ip == Some(ip);
            let tier = interface_tier(&label, ip, is_tailscale, default_route);
            (tier, label, ip)
        })
        .collect();
    entries.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| {
                left.1
                    .to_ascii_lowercase()
                    .cmp(&right.1.to_ascii_lowercase())
            })
            .then_with(|| left.2.cmp(&right.2))
    });
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for (_, name, ip) in entries {
        if seen.insert(ip) {
            result.push((
                LanInterface {
                    name,
                    address: ip.to_string(),
                },
                ip,
            ));
        }
    }
    result
}

fn display_name(raw: &str, is_tailscale: bool) -> String {
    let trimmed = raw.trim();
    if is_tailscale {
        if trimmed.is_empty() || !trimmed.to_ascii_lowercase().contains("tailscale") {
            return "Tailscale".to_owned();
        }
        return trimmed.to_owned();
    }
    if trimmed.is_empty() {
        "LAN".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn interface_tier(name: &str, ip: Ipv4Addr, is_tailscale: bool, default_route: bool) -> u8 {
    let lower = name.to_ascii_lowercase();
    if is_tailscale || is_shared_cgnat(ip) || is_vpn_overlay(&lower) {
        return 2;
    }
    if default_route {
        return 0;
    }
    if is_local_virtual_bridge(&lower) {
        return 3;
    }
    1
}

fn is_vpn_overlay(lower: &str) -> bool {
    lower.contains("tailscale")
        || lower.contains("zerotier")
        || lower.contains("wireguard")
        || lower.starts_with("zt")
        || lower.starts_with("wg")
        || lower.starts_with("utun")
        || lower.starts_with("tun")
        || lower.starts_with("tap")
}

fn is_local_virtual_bridge(lower: &str) -> bool {
    lower.contains("vethernet")
        || lower.contains("wsl")
        || lower.contains("hyper-v")
        || lower.contains("default switch")
        || lower.contains("docker")
        || lower.contains("podman")
        || lower.contains("vmware")
        || lower.contains("virtualbox")
        || lower.contains("vbox")
        || lower.contains("vmnet")
        || lower.contains("virbr")
        || lower.starts_with("br-")
        || lower.starts_with("cni")
        || lower.starts_with("flannel")
        || lower.starts_with("kube")
        || lower.starts_with("veth")
        || lower.starts_with("bridge")
}

/// The IPv4 address of the interface that carries the default route.
fn default_route_ip() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // Connecting a UDP socket only picks a route; nothing is sent to this documentation address.
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

#[cfg(windows)]
fn platform_interfaces() -> Vec<(String, Ipv4Addr)> {
    use std::ptr::null_mut;

    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
        NetworkManagement::{
            IpHelper::{
                GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
                GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{AF_INET, SOCKADDR_IN},
    };

    const FLAGS: u32 = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    const MAX_BUFFER_BYTES: u32 = 4 * 1024 * 1024;

    let mut size: u32 = 16 * 1024;
    let mut storage: Vec<u64> = Vec::new();
    let mut ok = false;
    for _ in 0..4 {
        if size > MAX_BUFFER_BYTES {
            return Vec::new();
        }
        let words = (size as usize).div_ceil(std::mem::size_of::<u64>());
        storage.resize(words, 0);
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET),
                FLAGS,
                null_mut(),
                storage.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut size,
            )
        };
        if status == ERROR_SUCCESS {
            ok = true;
            break;
        }
        if status != ERROR_BUFFER_OVERFLOW {
            return Vec::new();
        }
    }
    if !ok || storage.is_empty() {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut current = storage.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !current.is_null() {
        let adapter = unsafe { &*current };
        if adapter.OperStatus == IfOperStatusUp && adapter.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
            let name = unsafe { wide_ptr_to_string(adapter.FriendlyName) }
                .or_else(|| unsafe { wide_ptr_to_string(adapter.Description) })
                .unwrap_or_default();
            let mut unicast = adapter.FirstUnicastAddress;
            while !unicast.is_null() {
                let entry = unsafe { &*unicast };
                let sockaddr = entry.Address.lpSockaddr;
                if !sockaddr.is_null() && unsafe { (*sockaddr).sa_family } == AF_INET {
                    let sin = unsafe { sockaddr.cast::<SOCKADDR_IN>().read_unaligned() };
                    let octets = unsafe { sin.sin_addr.S_un.S_un_b };
                    let ip = Ipv4Addr::new(octets.s_b1, octets.s_b2, octets.s_b3, octets.s_b4);
                    result.push((name.clone(), ip));
                }
                unicast = entry.Next;
            }
        }
        current = adapter.Next;
    }
    result
}

#[cfg(windows)]
unsafe fn wide_ptr_to_string(ptr: *const u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 512 && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    if len == 0 {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = String::from_utf16_lossy(slice);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(unix)]
fn platform_interfaces() -> Vec<(String, Ipv4Addr)> {
    use std::{ffi::CStr, ptr::null_mut};

    let mut head: *mut libc::ifaddrs = null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return Vec::new();
    }
    struct Guard(*mut libc::ifaddrs);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let _guard = Guard(head);

    let mut result = Vec::new();
    let mut current = head;
    while !current.is_null() {
        let entry = unsafe { &*current };
        let flags = entry.ifa_flags;
        let up = (flags & (libc::IFF_UP as u32)) != 0;
        let loopback = (flags & (libc::IFF_LOOPBACK as u32)) != 0;
        if up && !loopback && !entry.ifa_addr.is_null() {
            let family = i32::from(unsafe { (*entry.ifa_addr).sa_family });
            if family == libc::AF_INET {
                let sin = unsafe { entry.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned() };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let name = if entry.ifa_name.is_null() {
                    String::new()
                } else {
                    unsafe { CStr::from_ptr(entry.ifa_name) }
                        .to_string_lossy()
                        .into_owned()
                };
                result.push((name, ip));
            }
        }
        current = entry.ifa_next;
    }
    result
}

#[cfg(not(any(windows, unix)))]
fn platform_interfaces() -> Vec<(String, Ipv4Addr)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_rfc1918_and_recognized_vpn_cgnat_but_rejects_carrier_cgnat_and_public() {
        let tailscale = [Ipv4Addr::new(100, 122, 170, 93)];
        for (name, ip) in [
            ("Wi-Fi", Ipv4Addr::new(10, 0, 0, 1)),
            ("ZeroTier", Ipv4Addr::new(10, 147, 17, 5)),
            ("Ethernet", Ipv4Addr::new(172, 16, 0, 1)),
            ("Ethernet", Ipv4Addr::new(172, 31, 255, 254)),
            ("Wi-Fi", Ipv4Addr::new(192, 168, 1, 23)),
            ("Tailscale", Ipv4Addr::new(100, 64, 0, 1)),
            ("utun4", Ipv4Addr::new(100, 122, 170, 93)),
            ("wg0", Ipv4Addr::new(100, 127, 255, 254)),
        ] {
            assert!(
                is_allowed_interface(name, ip, &tailscale),
                "expected {name} {ip} allowed"
            );
        }
        for (name, ip) in [
            ("Cellular", Ipv4Addr::new(100, 64, 0, 1)),
            ("WWAN", Ipv4Addr::new(100, 100, 1, 2)),
            ("Ethernet", Ipv4Addr::new(100, 127, 255, 254)),
            ("LAN", Ipv4Addr::UNSPECIFIED),
            ("Loopback", Ipv4Addr::LOCALHOST),
            ("APIPA", Ipv4Addr::new(169, 254, 1, 1)),
            ("Tailscale", Ipv4Addr::new(100, 63, 255, 254)),
            ("Tailscale", Ipv4Addr::new(100, 128, 0, 1)),
            ("WAN", Ipv4Addr::new(8, 8, 8, 8)),
            ("WAN", Ipv4Addr::new(1, 1, 1, 1)),
            ("Broadcast", Ipv4Addr::BROADCAST),
        ] {
            assert!(
                !is_allowed_interface(name, ip, &tailscale),
                "expected {name} {ip} rejected"
            );
        }
    }

    #[test]
    fn ranks_default_route_then_lan_then_vpn_then_virtual_bridges_and_labels_tailscale() {
        let raw = vec![
            ("vEthernet (WSL)".into(), Ipv4Addr::new(172, 24, 16, 1)),
            ("utun4".into(), Ipv4Addr::new(100, 122, 170, 93)),
            ("ZeroTier One [abc]".into(), Ipv4Addr::new(10, 147, 17, 5)),
            ("Wi-Fi".into(), Ipv4Addr::new(192, 168, 1, 20)),
            ("Ethernet".into(), Ipv4Addr::new(192, 168, 2, 10)),
            ("Cellular".into(), Ipv4Addr::new(100, 88, 1, 5)),
            ("Public".into(), Ipv4Addr::new(8, 8, 8, 8)),
            ("APIPA".into(), Ipv4Addr::new(169, 254, 10, 2)),
            ("Loopback".into(), Ipv4Addr::LOCALHOST),
        ];
        let ranked = rank_interfaces(
            raw,
            Some(Ipv4Addr::new(192, 168, 1, 20)),
            &[Ipv4Addr::new(100, 122, 170, 93)],
            false,
        );
        let summary: Vec<(&str, &str)> = ranked
            .iter()
            .map(|(iface, _)| (iface.name.as_str(), iface.address.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Wi-Fi", "192.168.1.20"),
                ("Ethernet", "192.168.2.10"),
                ("Tailscale", "100.122.170.93"),
                ("ZeroTier One [abc]", "10.147.17.5"),
                ("vEthernet (WSL)", "172.24.16.1"),
            ]
        );
    }

    #[test]
    fn keeps_external_bridge_default_route_first_and_vpn_default_route_behind_lan() {
        let external_bridge = rank_interfaces(
            vec![
                ("Tailscale".into(), Ipv4Addr::new(100, 122, 170, 93)),
                (
                    "vEthernet (External)".into(),
                    Ipv4Addr::new(192, 168, 1, 50),
                ),
            ],
            Some(Ipv4Addr::new(192, 168, 1, 50)),
            &[Ipv4Addr::new(100, 122, 170, 93)],
            false,
        );
        assert_eq!(external_bridge[0].0.name, "vEthernet (External)");

        let exit_node = rank_interfaces(
            vec![
                ("Tailscale".into(), Ipv4Addr::new(100, 122, 170, 93)),
                ("Wi-Fi".into(), Ipv4Addr::new(192, 168, 1, 20)),
            ],
            Some(Ipv4Addr::new(100, 122, 170, 93)),
            &[Ipv4Addr::new(100, 122, 170, 93)],
            false,
        );
        assert_eq!(exit_node[0].0.name, "Wi-Fi");
        assert_eq!(exit_node[1].0.name, "Tailscale");
    }

    #[test]
    fn parses_multi_interface_test_override() {
        let parsed = parse_test_interfaces(
            "Wi-Fi=127.0.0.1, Tailscale=100.122.170.93, ZeroTier=10.147.17.5",
            &[Ipv4Addr::new(100, 122, 170, 93)],
        );
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].0.name, "Wi-Fi");
        assert_eq!(parsed[0].0.address, "127.0.0.1");
        assert_eq!(parsed[1].0.name, "Tailscale");
        assert_eq!(parsed[1].0.address, "100.122.170.93");
        assert_eq!(parsed[2].0.name, "ZeroTier");
        assert_eq!(parsed[2].0.address, "10.147.17.5");
    }
}
