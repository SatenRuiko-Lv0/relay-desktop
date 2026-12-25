use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use rand::RngCore;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use socket2::{Domain, Protocol, Socket, Type};
use subtle::ConstantTimeEq;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch, Mutex, RwLock};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use core_proto::frame::{MAX_LAN_ADDRS, MAX_LAN_ADDR_LEN};
use core_proto::{
    decode_cleartext_for, encode_cleartext, encode_quic_record, Channel, EnvelopeKind, Frame,
    FramePayload, FrameType, LanCandidates, LanProbe, LanProbeAck, RelayStatus, Role,
    MAX_CONTROL_WIRE_RECORD_LEN, MAX_WIRE_RECORD_LEN, RELAY_REPLY_MAGIC,
};

use crate::error::TransportError;
use crate::quic::{
    send_fec_datagrams_on_conn, spawn_datagram_fec_reader, QuicMediaReceiver, QuicRecvState,
};
use crate::stun::{
    default_stun_servers, discover_stun_parallel, looks_like_rfc5389_binding_response, NatType,
    StunDiscovery, StunTransport, DEFAULT_STUN_DISCOVERY_BUDGET,
};
use crate::tls::{
    build_private_lan_rustls_client_config, build_rustls_client_config, is_local_host_str,
    is_local_ip, is_private_lan_ip, leaf_cert_sha256,
};
use crate::traits::{
    wait_watch_true, ActiveWriteGuard, DirectPathKind, SendMetrics, StallMetrics, StallTracker,
    Transport, TransportConnectConfig, TransportKind, TransportMessage, TransportMode,
    DEFAULT_LAN_PROBE_TIMEOUT_MS, DEFAULT_LAN_RTT_THRESHOLD_MS, RP_QUIC_ALPN,
};

/// Private self-hosted STUN request magic multiplexed on `relay-server`'s QUIC UDP port.
/// First byte `0x00` satisfies RFC 9443 (`bits 7..6 == 00`), strictly disjoint from QUIC packets.
pub const STUN_REQ_MAGIC: [u8; 4] = [0x00, b'R', b'P', b'S'];

/// Private self-hosted STUN response magic returned by `relay-server`.
pub const STUN_RESP_MAGIC: [u8; 4] = [0x01, b'R', b'P', b'S'];

const CERT_PIN_PREFIX: &str = "sha256:";
const META_NAT_PREFIX: &str = "nat:";
const DEFAULT_STUN_TIMEOUT: Duration = DEFAULT_STUN_DISCOVERY_BUDGET;
const LAN_OVER_WAN_TIEBREAK: Duration = Duration::from_millis(80);
const IPV6_OVER_IPV4_TIEBREAK: Duration = Duration::from_millis(50);
const MAX_WAN_P2P_RTT_MS: u64 = 250;
const MIN_LAN_ACCEPT_RTT_MS: u64 = 45;

/// Encodes a 12-byte self-hosted STUN probe (`[0x00, b'R', b'P', b'S'] + txid[8]`).
pub fn encode_stun_request(txid: [u8; 8]) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0..4].copy_from_slice(&STUN_REQ_MAGIC);
    out[4..12].copy_from_slice(&txid);
    out
}

/// Decodes a self-hosted STUN response matching `expected_txid`.
pub fn decode_stun_response(pkt: &[u8], expected_txid: [u8; 8]) -> Option<SocketAddr> {
    if pkt.len() < 19 || pkt[0..4] != STUN_RESP_MAGIC || pkt[4..12] != expected_txid {
        return None;
    }
    let addr = match pkt[12] {
        4 => {
            let ip = Ipv4Addr::new(pkt[13], pkt[14], pkt[15], pkt[16]);
            let port = u16::from_be_bytes([pkt[17], pkt[18]]);
            SocketAddr::new(IpAddr::V4(ip), port)
        }
        6 if pkt.len() >= 31 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&pkt[13..29]);
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([pkt[29], pkt[30]]);
            SocketAddr::new(IpAddr::V6(ip), port)
        }
        _ => return None,
    };
    if addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast() {
        return None;
    }
    Some(addr)
}

/// Encodes a 32-byte TLS leaf certificate SHA-256 fingerprint as a wire-compatible
/// `LanCandidates.addrs` metadata entry (`sha256:<base64url_nopad>`, 50 chars <= 64).
pub fn encode_cert_pin(sha256: &[u8; 32]) -> String {
    format!(
        "{CERT_PIN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha256)
    )
}

/// Extracts an E2EE-authenticated TLS leaf certificate SHA-256 pin from `LanCandidates.addrs`.
pub fn extract_cert_pin(addrs: &[String]) -> Option<[u8; 32]> {
    for raw in addrs {
        if let Some(encoded) = raw.strip_prefix(CERT_PIN_PREFIX) {
            if let Ok(decoded) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded) {
                if decoded.len() == 32 {
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&decoded);
                    return Some(out);
                }
            }
        }
    }
    None
}

fn is_global_unicast_ipv6(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let is_global_2000 = (s[0] & 0xe000) == 0x2000;
            let is_teredo = s[0] == 0x2001 && s[1] == 0x0000;
            let is_6to4 = s[0] == 0x2002;
            is_global_2000 && !is_teredo && !is_6to4
        }
        IpAddr::V4(_) => false,
    }
}

/// Returns `true` for FakeIP (`198.18.0.0/15`, RFC 2544 / Clash / Mihomo / sing-box)
/// virtual proxy ranges that must never be advertised or probed as P2P/LAN candidates.
pub fn is_fakeip_or_tun_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 198 && (o[1] & 0xfe) == 18
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                let o = v4.octets();
                o[0] == 198 && (o[1] & 0xfe) == 18
            } else {
                false
            }
        }
    }
}

fn is_usable_lan_ip(ip: IpAddr, include_loopback: bool) -> bool {
    if ip.is_unspecified() || ip.is_multicast() || is_fakeip_or_tun_ip(ip) {
        return false;
    }
    if ip.is_loopback() && !include_loopback {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            // Exclude APIPA link-local 169.254.0.0/16.
            !(v4.octets()[0] == 169 && v4.octets()[1] == 254)
        }
        IpAddr::V6(v6) => {
            // Exclude fe80::/10 link-local addresses.
            (v6.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

fn probe_outbound_ip(target: &str) -> Option<IpAddr> {
    let sock = std::net::UdpSocket::bind(if target.starts_with('[') {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })
    .ok()?;
    sock.connect(target).ok()?;
    sock.local_addr().ok().map(|a| a.ip())
}

#[cfg(windows)]
fn is_tun_adapter_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "clash",
        "mihomo",
        "sing-box",
        "wintun",
        "wireguard",
        "tap-windows",
        "tailscale",
        "zerotier",
        "utun",
        "vgate",
        "tun",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

#[cfg(windows)]
fn is_virtual_adapter_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_tun_adapter_name(&lower)
        || [
            "vethernet",
            "wsl",
            "hyper-v",
            "vmware",
            "virtualbox",
            "vbox",
            "docker",
            "radmin",
            "hamachi",
            "npcap",
            "loopback",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
}

#[cfg(windows)]
unsafe fn pwstr_to_string(ptr: windows::core::PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    ptr.to_string().unwrap_or_default()
}

#[cfg(windows)]
fn enumerate_os_lan_ips(include_loopback: bool) -> Vec<(u8, IpAddr)> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        IpDadStatePreferred, AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
    };

    // Standard IANA ifType numbers used by Windows IP Helper API:
    const IFTYPE_ETHERNET_CSMACD: u32 = 6;
    const IFTYPE_PROP_VIRTUAL: u32 = 53;
    const IFTYPE_IEEE80211: u32 = 71;
    const IFTYPE_TUNNEL: u32 = 131;

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buf_len: u32 = 16 * 1024;
    let mut buf = vec![0u8; buf_len as usize];

    let status = unsafe {
        let first = GetAdaptersAddresses(
            AF_UNSPEC.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut buf_len,
        );
        if first == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(buf_len as usize, 0);
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut buf_len,
            )
        } else {
            first
        }
    };

    if status != NO_ERROR.0 {
        return Vec::new();
    }

    let mut ranked = Vec::new();
    let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !adapter.is_null() {
        let a = unsafe { &*adapter };
        if a.OperStatus == IfOperStatusUp {
            let if_type = a.IfType;
            let friendly = unsafe { pwstr_to_string(a.FriendlyName) };
            let description = unsafe { pwstr_to_string(a.Description) };
            let is_tun = if_type == IFTYPE_TUNNEL
                || is_tun_adapter_name(&friendly)
                || is_tun_adapter_name(&description);
            if is_tun {
                adapter = a.Next;
                continue;
            }
            let is_virtual_switch =
                is_virtual_adapter_name(&friendly) || is_virtual_adapter_name(&description);
            let is_physical_lan = !is_virtual_switch
                && (if_type == IFTYPE_ETHERNET_CSMACD || if_type == IFTYPE_IEEE80211);
            let is_tunnel_or_virtual = if_type == IFTYPE_TUNNEL || if_type == IFTYPE_PROP_VIRTUAL;

            let mut unicast = a.FirstUnicastAddress;
            while !unicast.is_null() {
                let u = unsafe { &*unicast };
                let sa = u.Address.lpSockaddr;
                if !sa.is_null() {
                    let family = unsafe { (*sa).sa_family };
                    let maybe_ip = if family == AF_INET {
                        let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                        let octets = unsafe { sin.sin_addr.S_un.S_addr.to_ne_bytes() };
                        Some((IpAddr::V4(Ipv4Addr::from(octets)), u.OnLinkPrefixLength >= 32))
                    } else if family == AF_INET6 {
                        if u.DadState != IpDadStatePreferred {
                            unicast = u.Next;
                            continue;
                        }
                        let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
                        let bytes = unsafe { sin6.sin6_addr.u.Byte };
                        let ip = IpAddr::V6(Ipv6Addr::from(bytes));
                        if !is_private_lan_ip(ip) && !is_global_unicast_ipv6(ip) {
                            unicast = u.Next;
                            continue;
                        }
                        Some((ip, u.OnLinkPrefixLength >= 128))
                    } else {
                        None
                    };

                    if let Some((ip, is_host_route)) = maybe_ip {
                        if is_usable_lan_ip(ip, include_loopback) {
                            let tier = if is_tunnel_or_virtual || is_host_route {
                                // Deprioritize VPN/TUN /32 host-route adapters (e.g. vgate0, Clash TUN)
                                6
                            } else if is_virtual_switch {
                                // Deprioritize Hyper-V/WSL/VMware/VirtualBox/Docker virtual switches
                                // behind real Wi-Fi/Ethernet interfaces.
                                5
                            } else if is_physical_lan {
                                match ip {
                                    IpAddr::V4(v4) if v4.octets()[0] == 192 && v4.octets()[1] == 168 => 0,
                                    IpAddr::V4(v4) if v4.is_private() => 1,
                                    IpAddr::V6(_) => 3,
                                    IpAddr::V4(_) => 4,
                                }
                            } else {
                                match ip {
                                    IpAddr::V4(v4) if v4.is_private() => 2,
                                    _ => 5,
                                }
                            };
                            ranked.push((tier, ip));
                        }
                    }
                }
                unicast = u.Next;
            }
        }
        adapter = a.Next;
    }

    ranked
}

#[cfg(unix)]
fn is_unix_virtual_ifname(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "tun", "utun", "wg", "clash", "mihomo", "sing", "tailscale", "docker", "veth", "br-",
        "zerotier",
    ]
    .iter()
    .any(|kw| lower.starts_with(kw) || lower.contains(kw))
}

#[cfg(unix)]
fn enumerate_unix_getifaddrs(include_loopback: bool) -> Vec<(u8, IpAddr)> {
    struct IfaddrsGuard(*mut libc::ifaddrs);
    impl Drop for IfaddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return Vec::new();
    }
    let _guard = IfaddrsGuard(head);

    let mut ranked = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;

        if ifa.ifa_addr.is_null() {
            continue;
        }
        let up = (ifa.ifa_flags & (libc::IFF_UP as libc::c_uint)) != 0;
        if !up {
            continue;
        }
        let is_lo = (ifa.ifa_flags & (libc::IFF_LOOPBACK as libc::c_uint)) != 0;
        if is_lo && !include_loopback {
            continue;
        }
        if !ifa.ifa_name.is_null() {
            let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy();
            if is_unix_virtual_ifname(&name) {
                continue;
            }
        }

        let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
        let ip = if family == libc::AF_INET {
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let octets = sin.sin_addr.s_addr.to_ne_bytes();
            IpAddr::V4(Ipv4Addr::from(octets))
        } else if family == libc::AF_INET6 {
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let v6 = IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr));
            if !is_private_lan_ip(v6) && !is_global_unicast_ipv6(v6) {
                continue;
            }
            v6
        } else {
            continue;
        };

        if !is_usable_lan_ip(ip, include_loopback) {
            continue;
        }
        let tier = match ip {
            IpAddr::V4(v4) if v4.octets()[0] == 192 && v4.octets()[1] == 168 => 0,
            IpAddr::V4(v4) if v4.is_private() => 1,
            IpAddr::V6(_) if is_private_lan_ip(ip) => 2,
            IpAddr::V6(_) => 3,
            IpAddr::V4(_) => 4,
        };
        ranked.push((tier, ip));
    }
    ranked
}

#[cfg(not(windows))]
fn enumerate_os_lan_ips(include_loopback: bool) -> Vec<(u8, IpAddr)> {
    #[cfg(unix)]
    {
        let real = enumerate_unix_getifaddrs(include_loopback);
        if !real.is_empty() {
            return real;
        }
    }

    let probes = [
        ("192.168.1.1:80", 0u8),
        ("10.0.0.1:80", 1u8),
        ("172.16.0.1:80", 2u8),
        ("[2400:3200::1]:80", 3u8),
        ("[2606:4700:4700::1111]:80", 3u8),
    ];
    let mut ranked = Vec::new();
    for (target, tier) in probes {
        if let Some(ip) = probe_outbound_ip(target) {
            if is_usable_lan_ip(ip, include_loopback)
                && (is_private_lan_ip(ip) || is_global_unicast_ipv6(ip))
            {
                ranked.push((tier, ip));
            }
        }
    }
    ranked
}

/// Enumerates local candidate `ip:port` strings suitable for encrypted `LanCandidates` (`0x13`).
///
/// Prioritizes real physical LAN interfaces (Wi-Fi / Ethernet RFC1918 subnets) over VPN/TUN
/// host-route adapters (e.g. `/32` TUN interfaces), while also supporting explicit `extra_ips`.
pub fn enumerate_lan_candidates(
    listen_port: u16,
    extra_ips: &[IpAddr],
    include_loopback: bool,
) -> Vec<String> {
    if listen_port == 0 {
        return Vec::new();
    }

    let mut ranked: Vec<(u8, IpAddr)> = Vec::new();

    // Explicit caller-supplied IPs come first (preserving deterministic test behavior).
    for &ip in extra_ips {
        if is_usable_lan_ip(ip, include_loopback) {
            ranked.push((0, ip));
        }
    }

    ranked.extend(enumerate_os_lan_ips(include_loopback));

    // Fallback default-route probes (placed after real physical LAN adapters so VPN TUNs
    // never shadow Wi-Fi / Ethernet LAN addresses).
    for (target, tier) in [
        ("1.1.1.1:80", 5u8),
        ("[2606:4700:4700::1111]:80", 5u8),
    ] {
        if let Some(ip) = probe_outbound_ip(target) {
            if is_usable_lan_ip(ip, include_loopback) {
                ranked.push((tier, ip));
            }
        }
    }

    let has_real_lan = ranked.iter().any(|(tier, _)| *tier <= 2);
    if has_real_lan {
        // Drop `/32` VPN/TUN adapters when real RFC1918 LAN interfaces are present.
        ranked.retain(|(tier, _)| *tier < 6);
    }

    ranked.sort_by_key(|(tier, ip)| (*tier, ip.is_ipv6()));

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_tier, ip) in ranked {
        if seen.insert(ip) {
            let formatted = SocketAddr::new(ip, listen_port).to_string();
            if formatted.len() <= MAX_LAN_ADDR_LEN {
                out.push(formatted);
                if out.len() >= MAX_LAN_ADDRS {
                    break;
                }
            }
        }
    }

    out
}

/// Returns `true` for per-destination / single-NIC transient UDP probe errors that must not
/// abort probing the remaining candidate addresses.
pub fn is_ignorable_udp_probe_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::AddrNotAvailable
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::WouldBlock
    ) || matches!(err.raw_os_error(), Some(10013 | 10051 | 10054 | 10061 | 10065))
}

/// Filters candidate `ip:port` strings so an IPv4-only listener never advertises unreachable IPv6
/// addresses (and an IPv6-only listener bound to a specific IPv6 family stays consistent).
pub fn filter_candidates_for_bind_addr(addrs: Vec<String>, local_addr: SocketAddr) -> Vec<String> {
    if local_addr.is_ipv4() {
        addrs
            .into_iter()
            .filter(|raw| raw.parse::<SocketAddr>().is_ok_and(|sa| sa.is_ipv4()))
            .collect()
    } else if local_addr.ip().is_unspecified() {
        addrs
            .into_iter()
            .filter(|raw| raw.parse::<SocketAddr>().is_ok())
            .collect()
    } else {
        addrs
            .into_iter()
            .filter(|raw| raw.parse::<SocketAddr>().is_ok_and(|sa| sa.is_ipv6()))
            .collect()
    }
}

/// Successful LAN UDP probe measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanProbeHit {
    pub peer_addr: SocketAddr,
    pub rtt: Duration,
}

/// Handle controlling a spawned [`LanProber`] UDP responder task.
pub struct LanResponderHandle {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl LanResponderHandle {
    /// Stops the UDP responder task.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for LanResponderHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

/// LAN UDP prober implementing Mode A `LAN_PROBE` (`0x14`) / `LAN_PROBE_ACK` (`0x15`)
/// with a `150ms` default probe timeout and `< 5ms` RTT eligibility gate.
pub struct LanProber;

impl LanProber {
    /// Spawns a UDP responder validating `expected_token` and replying with `LanProbeAck`.
    pub async fn spawn_responder(
        bind_addr: SocketAddr,
        expected_token: [u8; 16],
    ) -> Result<(SocketAddr, LanResponderHandle), TransportError> {
        Self::spawn_responder_with_delay(bind_addr, expected_token, Duration::ZERO).await
    }

    /// Spawns a UDP responder with an optional artificial response delay (useful for tests).
    pub async fn spawn_responder_with_delay(
        bind_addr: SocketAddr,
        expected_token: [u8; 16],
        artificial_delay: Duration,
    ) -> Result<(SocketAddr, LanResponderHandle), TransportError> {
        let sock = UdpSocket::bind(bind_addr).await?;
        let local_addr = sock.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    recv_res = sock.recv_from(&mut buf) => {
                        let Ok((len, peer)) = recv_res else {
                            break;
                        };
                        let Ok(frame) = decode_cleartext_for(&buf[..len], Channel::Control, true, false) else {
                            continue;
                        };
                        let FramePayload::LanProbe(probe) = frame.payload else {
                            continue;
                        };
                        if !bool::from(probe.probe_token.ct_eq(&expected_token)) {
                            continue;
                        }
                        if !artificial_delay.is_zero() {
                            tokio::time::sleep(artificial_delay).await;
                        }
                        let ack_frame = match Frame::new(
                            frame.header.seq_id,
                            frame.header.timestamp_us,
                            FramePayload::LanProbeAck(LanProbeAck {
                                probe_nonce: probe.probe_nonce,
                                probe_token: expected_token,
                            }),
                        ) {
                            Ok(f) => f,
                            Err(_) => continue,
                        };
                        if let Ok(encoded) = encode_cleartext(&ack_frame) {
                            let _ = sock.send_to(&encoded, peer).await;
                        }
                    }
                }
            }
        });

        Ok((
            local_addr,
            LanResponderHandle {
                shutdown_tx,
                task,
            },
        ))
    }

    /// Probes candidate addresses on pre-bound UDP sockets (preserving the exact NAT port mapping
    /// for subsequent QUIC hole-punching). Returns `(LanProbeHit, winning_socket)` on success.
    ///
    /// When a public WAN candidate responds while private RFC1918/ULA LAN candidates are also
    /// present, waits up to `20ms` for a private LAN hit before committing the public WAN path.
    pub async fn probe_candidates_on_sockets(
        v4_sock: &mut Option<UdpSocket>,
        v6_sock: &mut Option<UdpSocket>,
        addrs: &[String],
        probe_token: [u8; 16],
        timeout: Duration,
        rtt_threshold: Duration,
    ) -> Result<Option<(LanProbeHit, UdpSocket)>, TransportError> {
        let mut targets = Vec::new();
        for raw in addrs.iter().take(MAX_LAN_ADDRS) {
            if let Ok(addr) = raw.parse::<SocketAddr>() {
                if !is_fakeip_or_tun_ip(addr.ip()) {
                    targets.push(addr);
                }
            }
        }
        if targets.is_empty() {
            return Ok(None);
        }

        let has_private_target = targets.iter().any(|a| is_private_lan_ip(a.ip()));
        let has_v4 = targets.iter().any(|a| a.is_ipv4());
        let has_v6 = targets.iter().any(|a| a.is_ipv6());

        let mut ephemeral_v4 = false;
        let mut ephemeral_v6 = false;
        if v4_sock.is_none() && has_v4 {
            *v4_sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
                .await
                .ok();
            ephemeral_v4 = true;
        }
        if v6_sock.is_none() && has_v6 {
            *v6_sock = UdpSocket::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))
                .await
                .ok();
            ephemeral_v6 = true;
        }
        if v4_sock.is_none() && v6_sock.is_none() {
            return Ok(None);
        }

        let started = Instant::now();
        let deadline = started + timeout;
        const PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(120);

        let mut sent_attempts: Vec<(u64, Instant)> = Vec::with_capacity(16);
        let send_burst = |sent_attempts: &mut Vec<(u64, Instant)>| -> Result<Vec<u8>, TransportError> {
            let probe_nonce = rand::rngs::OsRng.next_u64();
            let probe_frame = Frame::new(
                0,
                0,
                FramePayload::LanProbe(LanProbe {
                    probe_nonce,
                    probe_token,
                }),
            )?;
            let packet = encode_cleartext(&probe_frame)?;
            sent_attempts.push((probe_nonce, Instant::now()));
            Ok(packet)
        };

        let first_packet = send_burst(&mut sent_attempts)?;
        for addr in &targets {
            match addr {
                SocketAddr::V4(_) => {
                    if let Some(sock) = v4_sock.as_ref() {
                        let _ = sock.send_to(&first_packet, addr).await;
                    }
                }
                SocketAddr::V6(_) => {
                    if let Some(sock) = v6_sock.as_ref() {
                        let _ = sock.send_to(&first_packet, addr).await;
                    }
                }
            }
        }

        let mut pending_public_hit: Option<(LanProbeHit, bool, Instant)> = None;
        let mut winning_hit: Option<(LanProbeHit, bool)> = None;
        let mut public_samples: HashMap<SocketAddr, Vec<Duration>> = HashMap::new();
        let mut public_followup_sent: HashSet<SocketAddr> = HashSet::new();
        let effective_public_threshold = if rtt_threshold >= Duration::from_millis(20) {
            rtt_threshold.saturating_sub(Duration::from_millis(10))
        } else {
            rtt_threshold
        };

        let recv_loop = async {
            let mut v4_buf = [0u8; 2048];
            let mut v6_buf = [0u8; 2048];
            let mut retry_tick = tokio::time::interval_at(
                Instant::now() + PROBE_RETRY_INTERVAL,
                PROBE_RETRY_INTERVAL,
            );
            retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                enum Step {
                    Packet(usize, SocketAddr, bool),
                    RetryTick,
                    PublicCommit,
                }

                let pub_deadline = pending_public_hit.map(|(_, _, dl)| dl);
                let step = match (v4_sock.as_ref(), v6_sock.as_ref()) {
                    (Some(s4), Some(s6)) => {
                        tokio::select! {
                            biased;
                            _ = async {
                                if let Some(dl) = pub_deadline {
                                    tokio::time::sleep_until(dl).await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => Step::PublicCommit,
                            r = s4.recv_from(&mut v4_buf) => {
                                match r {
                                    Ok((n, p)) => Step::Packet(n, p, false),
                                    Err(e) if is_ignorable_udp_probe_error(&e) => continue,
                                    Err(e) => return Err(e.into()),
                                }
                            }
                            r = s6.recv_from(&mut v6_buf) => {
                                match r {
                                    Ok((n, p)) => Step::Packet(n, p, true),
                                    Err(e) if is_ignorable_udp_probe_error(&e) => continue,
                                    Err(e) => return Err(e.into()),
                                }
                            }
                            _ = retry_tick.tick() => Step::RetryTick,
                        }
                    }
                    (Some(s4), None) => {
                        tokio::select! {
                            biased;
                            _ = async {
                                if let Some(dl) = pub_deadline {
                                    tokio::time::sleep_until(dl).await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => Step::PublicCommit,
                            r = s4.recv_from(&mut v4_buf) => {
                                match r {
                                    Ok((n, p)) => Step::Packet(n, p, false),
                                    Err(e) if is_ignorable_udp_probe_error(&e) => continue,
                                    Err(e) => return Err(e.into()),
                                }
                            }
                            _ = retry_tick.tick() => Step::RetryTick,
                        }
                    }
                    (None, Some(s6)) => {
                        tokio::select! {
                            biased;
                            _ = async {
                                if let Some(dl) = pub_deadline {
                                    tokio::time::sleep_until(dl).await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => Step::PublicCommit,
                            r = s6.recv_from(&mut v6_buf) => {
                                match r {
                                    Ok((n, p)) => Step::Packet(n, p, true),
                                    Err(e) if is_ignorable_udp_probe_error(&e) => continue,
                                    Err(e) => return Err(e.into()),
                                }
                            }
                            _ = retry_tick.tick() => Step::RetryTick,
                        }
                    }
                    (None, None) => return Ok(()),
                };

                match step {
                    Step::PublicCommit => {
                        if let Some((hit, is_v6, _)) = pending_public_hit.take() {
                            winning_hit = Some((hit, is_v6));
                            return Ok(());
                        }
                    }
                    Step::RetryTick => {
                        if Instant::now() >= deadline {
                            if let Some((hit, is_v6, _)) = pending_public_hit.take() {
                                winning_hit = Some((hit, is_v6));
                            }
                            return Ok(());
                        }
                        if let Ok(pkt) = send_burst(&mut sent_attempts) {
                            for addr in &targets {
                                match addr {
                                    SocketAddr::V4(_) => {
                                        if let Some(sock) = v4_sock.as_ref() {
                                            let _ = sock.send_to(&pkt, addr).await;
                                        }
                                    }
                                    SocketAddr::V6(_) => {
                                        if let Some(sock) = v6_sock.as_ref() {
                                            let _ = sock.send_to(&pkt, addr).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Step::Packet(len, peer_addr, is_v6) => {
                        let slice = if is_v6 { &v6_buf[..len] } else { &v4_buf[..len] };
                        let Ok(frame) =
                            decode_cleartext_for(slice, Channel::Control, true, false)
                        else {
                            continue;
                        };
                        let FramePayload::LanProbeAck(ack) = frame.payload else {
                            continue;
                        };
                        if !bool::from(ack.probe_token.ct_eq(&probe_token)) {
                            continue;
                        }
                        if let Some(&(_, attempt_started)) = sent_attempts
                            .iter()
                            .find(|(nonce, _)| *nonce == ack.probe_nonce)
                        {
                            let rtt = attempt_started.elapsed();
                            if is_private_lan_ip(peer_addr.ip()) {
                                if rtt < rtt_threshold {
                                    winning_hit = Some((LanProbeHit { peer_addr, rtt }, is_v6));
                                    return Ok(());
                                }
                            } else if rtt < rtt_threshold {
                                let samples = public_samples.entry(peer_addr).or_default();
                                samples.push(rtt);
                                if samples.len() < 2 {
                                    if public_followup_sent.insert(peer_addr) {
                                        if let Ok(pkt) = send_burst(&mut sent_attempts) {
                                            match peer_addr {
                                                SocketAddr::V4(_) => {
                                                    if let Some(sock) = v4_sock.as_ref() {
                                                        let _ = sock.send_to(&pkt, peer_addr).await;
                                                    }
                                                }
                                                SocketAddr::V6(_) => {
                                                    if let Some(sock) = v6_sock.as_ref() {
                                                        let _ = sock.send_to(&pkt, peer_addr).await;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    continue;
                                }
                                let mut sorted = samples.clone();
                                sorted.sort_unstable();
                                let mid = sorted.len() / 2;
                                let median_rtt = if sorted.len().is_multiple_of(2) {
                                    (sorted[mid - 1] + sorted[mid]) / 2
                                } else {
                                    sorted[mid]
                                };
                                if median_rtt <= effective_public_threshold {
                                    let hit = LanProbeHit {
                                        peer_addr,
                                        rtt: median_rtt,
                                    };
                                    if !has_private_target {
                                        winning_hit = Some((hit, is_v6));
                                        return Ok(());
                                    }
                                    if pending_public_hit.is_none() {
                                        let commit_at =
                                            (Instant::now() + Duration::from_millis(20)).min(deadline);
                                        pending_public_hit = Some((hit, is_v6, commit_at));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        match tokio::time::timeout_at(deadline, recv_loop).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                if winning_hit.is_none() {
                    if let Some((hit, is_v6, _)) = pending_public_hit.take() {
                        winning_hit = Some((hit, is_v6));
                    }
                }
            }
        }

        let Some((hit, is_v6)) = winning_hit else {
            if ephemeral_v4 {
                *v4_sock = None;
            }
            if ephemeral_v6 {
                *v6_sock = None;
            }
            return Ok(None);
        };
        let winning_sock = if is_v6 {
            v6_sock.take()
        } else {
            v4_sock.take()
        };
        if ephemeral_v4 {
            *v4_sock = None;
        }
        if ephemeral_v6 {
            *v6_sock = None;
        }
        Ok(winning_sock.map(|s| (hit, s)))
    }

    /// Probes candidate LAN addresses in parallel using Mode A `LAN_PROBE` / `LAN_PROBE_ACK`.
    ///
    /// Returns `Ok(Some(hit))` iff a valid matching `LAN_PROBE_ACK` arrives within `timeout`
    /// (default `150ms`) AND the measured RTT is strictly `< rtt_threshold` (default `< 5ms`).
    pub async fn probe_candidates(
        addrs: &[String],
        probe_token: [u8; 16],
        timeout: Duration,
        rtt_threshold: Duration,
    ) -> Result<Option<LanProbeHit>, TransportError> {
        let mut v4 = None;
        let mut v6 = None;
        let res = Self::probe_candidates_on_sockets(
            &mut v4,
            &mut v6,
            addrs,
            probe_token,
            timeout,
            rtt_threshold,
        )
        .await?;
        Ok(res.map(|(hit, _sock)| hit))
    }

    /// Probes with canonical defaults (`150ms` timeout, `< 5ms` RTT threshold).
    pub async fn probe_candidates_default(
        candidates: &LanCandidates,
    ) -> Result<Option<LanProbeHit>, TransportError> {
        Self::probe_candidates(
            &candidates.addrs,
            candidates.probe_token,
            Duration::from_millis(DEFAULT_LAN_PROBE_TIMEOUT_MS),
            Duration::from_millis(DEFAULT_LAN_RTT_THRESHOLD_MS),
        )
        .await
    }
}

/// Ephemeral or configured ECDSA P-256 certificate for [`LanDirectListener`].
#[derive(Clone)]
pub struct LanDirectCert {
    pub cert_der: CertificateDer<'static>,
    pub key_der: Vec<u8>,
    pub sha256: [u8; 32],
}

impl LanDirectCert {
    /// Generates a self-signed ECDSA P-256 certificate covering standard local SANs plus `extra_sans`.
    pub fn generate_self_signed(extra_sans: &[String]) -> Result<Self, TransportError> {
        let mut sans = vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "10.0.2.2".to_string(),
            "::1".to_string(),
        ];
        for san in extra_sans {
            if !sans.contains(san) {
                sans.push(san.clone());
            }
        }
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| TransportError::TlsVerification(format!("rcgen keygen failed: {e}")))?;
        let mut params = CertificateParams::new(sans)
            .map_err(|e| TransportError::TlsVerification(format!("rcgen params failed: {e}")))?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "rp-lan-direct");
        params.distinguished_name = dn;
        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| TransportError::TlsVerification(format!("rcgen self-sign failed: {e}")))?;
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let sha256 = leaf_cert_sha256(cert_der.as_ref());
        let key_der = key_pair.serialize_der();
        Ok(Self {
            cert_der,
            key_der,
            sha256,
        })
    }
}

type DemuxPacketSink = std::sync::Mutex<Option<(u64, mpsc::UnboundedSender<(SocketAddr, Vec<u8>)>)>>;

#[derive(Debug)]
pub(crate) struct LanProbeDemuxSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    expected_token: [u8; 16],
    next_sink_id: AtomicU64,
    stun_sink: DemuxPacketSink,
    ack_sink: DemuxPacketSink,
}

pub(crate) struct DemuxStunSinkGuard<'a>(&'a LanProbeDemuxSocket, u64);

impl Drop for DemuxStunSinkGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.0.stun_sink.lock().unwrap();
        if guard.as_ref().is_some_and(|(id, _)| *id == self.1) {
            *guard = None;
        }
    }
}

struct DemuxAckSinkGuard<'a>(&'a LanProbeDemuxSocket, u64);

impl Drop for DemuxAckSinkGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.0.ack_sink.lock().unwrap();
        if guard.as_ref().is_some_and(|(id, _)| *id == self.1) {
            *guard = None;
        }
    }
}

/// Shared Quinn endpoint config for multiplexed STUN/probe/QUIC sockets with Fixed-Bit greasing
/// disabled so QUIC short-header packets always carry fixed bit `1` and remain RFC 9443 disjoint.
fn mux_endpoint_config() -> quinn::EndpointConfig {
    let mut cfg = quinn::EndpointConfig::default();
    cfg.grease_quic_bit(false);
    cfg
}

const MAX_DEMUX_CLEARTEXT_PROBE_BYTES: usize = 64;

impl LanProbeDemuxSocket {
    fn new(inner: Arc<dyn AsyncUdpSocket>, expected_token: [u8; 16]) -> Self {
        Self {
            inner,
            expected_token,
            next_sink_id: AtomicU64::new(1),
            stun_sink: std::sync::Mutex::new(None),
            ack_sink: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn send_raw(&self, payload: &[u8], dst: SocketAddr) -> io::Result<()> {
        self.inner.try_send(&Transmit {
            destination: dst,
            ecn: None,
            contents: payload,
            segment_size: None,
            src_ip: None,
        })
    }

    pub(crate) fn install_stun_sink(
        &self,
    ) -> (
        mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>)>,
        DemuxStunSinkGuard<'_>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.next_sink_id.fetch_add(1, Ordering::Relaxed);
        *self.stun_sink.lock().unwrap() = Some((id, tx));
        (rx, DemuxStunSinkGuard(self, id))
    }

    fn install_ack_sink(
        &self,
    ) -> (
        mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>)>,
        DemuxAckSinkGuard<'_>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.next_sink_id.fetch_add(1, Ordering::Relaxed);
        *self.ack_sink.lock().unwrap() = Some((id, tx));
        (rx, DemuxAckSinkGuard(self, id))
    }

    fn forward_to_sink(sink: &DemuxPacketSink, peer_addr: SocketAddr, slice: &[u8]) {
        if let Ok(guard) = sink.lock() {
            if let Some((_, ref tx)) = *guard {
                let _ = tx.send((peer_addr, slice.to_vec()));
            }
        }
    }

    fn try_handle_probe(&self, slice: &[u8], peer_addr: SocketAddr, dst_ip: Option<IpAddr>) -> bool {
        let Ok(frame) = decode_cleartext_for(slice, Channel::Control, true, false) else {
            return false;
        };
        let FramePayload::LanProbe(probe) = frame.payload else {
            return false;
        };
        if !bool::from(probe.probe_token.ct_eq(&self.expected_token)) {
            return true;
        }
        let Ok(ack_frame) = Frame::new(
            frame.header.seq_id,
            frame.header.timestamp_us,
            FramePayload::LanProbeAck(LanProbeAck {
                probe_nonce: probe.probe_nonce,
                probe_token: self.expected_token,
            }),
        ) else {
            return true;
        };
        if let Ok(encoded) = encode_cleartext(&ack_frame) {
            let res = self.inner.try_send(&Transmit {
                destination: peer_addr,
                ecn: None,
                contents: &encoded,
                segment_size: None,
                src_ip: dst_ip,
            });
            if res.is_err() && dst_ip.is_some() {
                let _ = self.inner.try_send(&Transmit {
                    destination: peer_addr,
                    ecn: None,
                    contents: &encoded,
                    segment_size: None,
                    src_ip: None,
                });
            }
        }
        true
    }

    fn is_non_quic_packet(&self, slice: &[u8], peer_addr: SocketAddr, dst_ip: Option<IpAddr>) -> bool {
        if (((slice.len() == 19 && slice[12] == 4) || (slice.len() == 31 && slice[12] == 6))
            && slice[0..4] == STUN_RESP_MAGIC)
            || looks_like_rfc5389_binding_response(slice)
        {
            Self::forward_to_sink(&self.stun_sink, peer_addr, slice);
            true
        } else if slice.len() >= 2
            && slice.len() <= MAX_DEMUX_CLEARTEXT_PROBE_BYTES
            && slice[0] == EnvelopeKind::CleartextHandshake as u8
        {
            if slice[1] == FrameType::LanProbe as u8 {
                self.try_handle_probe(slice, peer_addr, dst_ip)
            } else if slice[1] == FrameType::LanProbeAck as u8
                && matches!(
                    decode_cleartext_for(slice, Channel::Control, true, false),
                    Ok(f) if matches!(f.payload, FramePayload::LanProbeAck(_))
                )
            {
                Self::forward_to_sink(&self.ack_sink, peer_addr, slice);
                true
            } else {
                false
            }
        } else {
            false
        }
    }
}

impl AsyncUdpSocket for LanProbeDemuxSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Arc::clone(&self.inner).create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let count = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => n,
                other => return other,
            };
            let mut write_idx = 0usize;
            for i in 0..count {
                let pkt_len = meta[i].len.min(bufs[i].len());
                let is_non_quic =
                    self.is_non_quic_packet(&bufs[i][..pkt_len], meta[i].addr, meta[i].dst_ip);
                if !is_non_quic {
                    if write_idx != i {
                        let (left, right) = bufs.split_at_mut(i);
                        let copy_len = pkt_len.min(left[write_idx].len());
                        left[write_idx][..copy_len].copy_from_slice(&right[0][..copy_len]);
                        meta[write_idx] = meta[i];
                        meta[write_idx].len = copy_len;
                    }
                    write_idx += 1;
                }
            }
            if write_idx > 0 {
                return Poll::Ready(Ok(write_idx));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        // Disable UDP GRO coalescing on the demux socket so coalesced `LanProbe` datagrams
        // (`len > 64`) never bypass `is_non_quic_packet` and get dropped.
        1
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// Best-effort tuning of OS UDP `SO_SNDBUF`/`SO_RCVBUF` for high-bitrate 60–120fps QUIC media.
/// Windows defaults to 64 KiB which drops packets on 100–250 KiB I-frames and fast desktop motion.
pub(crate) fn configure_high_throughput_udp_socket(sock: &std::net::UdpSocket) {
    let sock_ref = socket2::SockRef::from(sock);
    for size in [2 * 1024 * 1024, 1024 * 1024, 512 * 1024] {
        if sock_ref.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in [2 * 1024 * 1024, 1024 * 1024, 512 * 1024] {
        if sock_ref.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
}

fn bind_ipv6_only_udp() -> io::Result<std::net::UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_only_v6(true);
    sock.set_nonblocking(true)?;
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    configure_high_throughput_udp_socket(&std_sock);
    Ok(std_sock)
}

/// Classifies an active direct QUIC remote IP as `LanDirect`, `P2pIpv6`, or `P2pIpv4`.
pub fn classify_direct_path_kind(ip: IpAddr) -> DirectPathKind {
    if is_private_lan_ip(ip) {
        DirectPathKind::LanDirect
    } else {
        match ip {
            IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none() => DirectPathKind::P2pIpv6,
            _ => DirectPathKind::P2pIpv4,
        }
    }
}

#[inline]
fn path_tier(ip: IpAddr) -> u8 {
    match classify_direct_path_kind(ip) {
        DirectPathKind::LanDirect => 0,
        DirectPathKind::P2pIpv6 => 1,
        DirectPathKind::P2pIpv4 => 2,
        DirectPathKind::None => 2,
    }
}

/// Computes the adaptive WAN P2P RTT acceptance limit (`<= 250ms` and `<= 92%` of relay EWMA RTT,
/// clamped to `[60ms, 250ms]` when `relay_ewma_rtt_ms > 0`).
pub fn compute_wan_p2p_rtt_limit(relay_ewma_rtt_ms: Option<u32>) -> Duration {
    let ms = match relay_ewma_rtt_ms {
        Some(r) if r > 0 => ((r as f64 * 0.92).clamp(60.0, MAX_WAN_P2P_RTT_MS as f64)) as u64,
        _ => MAX_WAN_P2P_RTT_MS,
    };
    Duration::from_millis(ms.min(MAX_WAN_P2P_RTT_MS))
}

fn format_nat_metadata(v4: NatType, v6: NatType, gen_num: u32) -> String {
    format!("{META_NAT_PREFIX}v4={};v6={};gen={gen_num}", v4.as_str(), v6.as_str())
}

fn predicted_symmetric_addr(disc: &StunDiscovery) -> Option<SocketAddr> {
    if disc.nat_type != NatType::Symmetric {
        return None;
    }
    let mapped = disc.mapped_addr?;
    let delta = disc.port_delta?;
    if !(1..=4).contains(&delta.abs()) {
        return None;
    }
    let predicted = (mapped.port() as i32).checked_add(delta)?;
    if (1..=65535).contains(&predicted) {
        Some(SocketAddr::new(mapped.ip(), predicted as u16))
    } else {
        None
    }
}

fn gather_family_ips(extra_ips: &[IpAddr], include_loopback: bool, want_v6: bool) -> Vec<IpAddr> {
    enumerate_lan_candidates(1, extra_ips, include_loopback)
        .into_iter()
        .filter_map(|raw| raw.parse::<SocketAddr>().ok().map(|sa| sa.ip()))
        .filter(|ip| ip.is_ipv6() == want_v6)
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn pack_p2p_candidates(
    local_v4_ips: Vec<IpAddr>,
    v4_port: u16,
    local_v6_ips: Vec<IpAddr>,
    v6_port: Option<u16>,
    include_loopback: bool,
    stun_v4: &StunDiscovery,
    stun_v6: &StunDiscovery,
    gen_num: u32,
    cert_sha256: Option<[u8; 32]>,
) -> Vec<String> {
    let reserved_tail = usize::from(cert_sha256.is_some()) + 1; // nat metadata + optional sha256 pin
    let addr_budget = MAX_LAN_ADDRS.saturating_sub(reserved_tail);

    let mut out = Vec::with_capacity(MAX_LAN_ADDRS);
    let mut seen_addrs: HashSet<SocketAddr> = HashSet::new();

    let push_addr = |out: &mut Vec<String>, seen: &mut HashSet<SocketAddr>, sa: SocketAddr| -> bool {
        if out.len() >= addr_budget || !seen.insert(sa) {
            return false;
        }
        let s = sa.to_string();
        if s.len() <= MAX_LAN_ADDR_LEN {
            out.push(s);
            true
        } else {
            false
        }
    };

    // Split local IPs into budgeted buckets inside `MAX_LAN_ADDRS = 16`:
    // - Up to 3 physical RFC1918 IPv4
    // - Up to 3 preferred non-Teredo/non-6to4 Global IPv6
    // - Up to 2 ULA / loopback (when enabled)
    let mut rfc1918_v4_count = 0usize;
    let mut ula_or_lo_count = 0usize;
    if v4_port != 0 {
        for ip in &local_v4_ips {
            if !is_usable_lan_ip(*ip, include_loopback) {
                continue;
            }
            if ip.is_loopback() {
                if ula_or_lo_count < 2 && push_addr(&mut out, &mut seen_addrs, SocketAddr::new(*ip, v4_port)) {
                    ula_or_lo_count += 1;
                }
            } else if is_private_lan_ip(*ip)
                && rfc1918_v4_count < 3
                && push_addr(&mut out, &mut seen_addrs, SocketAddr::new(*ip, v4_port))
            {
                rfc1918_v4_count += 1;
            }
        }
    }

    let mut global_v6_count = 0usize;
    if let Some(p6) = v6_port.filter(|&p| p != 0) {
        for ip in &local_v6_ips {
            if !is_usable_lan_ip(*ip, include_loopback) {
                continue;
            }
            if is_global_unicast_ipv6(*ip) {
                if global_v6_count < 3 && push_addr(&mut out, &mut seen_addrs, SocketAddr::new(*ip, p6)) {
                    global_v6_count += 1;
                }
            } else if is_private_lan_ip(*ip)
                && ula_or_lo_count < 2
                && push_addr(&mut out, &mut seen_addrs, SocketAddr::new(*ip, p6))
            {
                ula_or_lo_count += 1;
            }
        }
    }

    // Up to 2 STUN IPv4 (+ predicted port if Symmetric & 1 <= |delta| <= 4)
    let mut stun_v4_count = 0usize;
    if let Some(obs) = stun_v4.mapped_addr {
        if obs.is_ipv4()
            && is_usable_lan_ip(obs.ip(), include_loopback)
            && push_addr(&mut out, &mut seen_addrs, obs)
        {
            stun_v4_count += 1;
        }
    }
    if stun_v4_count < 2 {
        if let Some(pred) = predicted_symmetric_addr(stun_v4) {
            if pred.is_ipv4() && is_usable_lan_ip(pred.ip(), include_loopback) {
                let _ = push_addr(&mut out, &mut seen_addrs, pred);
            }
        }
    }

    // Up to 1 STUN IPv6
    if let Some(obs6) = stun_v6.mapped_addr {
        if obs6.is_ipv6()
            && (is_global_unicast_ipv6(obs6.ip()) || is_private_lan_ip(obs6.ip()))
            && is_usable_lan_ip(obs6.ip(), include_loopback)
        {
            let _ = push_addr(&mut out, &mut seen_addrs, obs6);
        }
    }

    // Include any non-loopback non-RFC1918 local IPv4 if v4_port bound to a specific public interface.
    if v4_port != 0 {
        for ip in local_v4_ips {
            if is_usable_lan_ip(ip, include_loopback)
                && !is_private_lan_ip(ip)
                && out.len() < addr_budget
            {
                let _ = push_addr(&mut out, &mut seen_addrs, SocketAddr::new(ip, v4_port));
            }
        }
    }

    if !out.is_empty() || cert_sha256.is_some() {
        let meta = format_nat_metadata(stun_v4.nat_type, stun_v6.nat_type, gen_num);
        if meta.len() <= MAX_LAN_ADDR_LEN && out.len() < MAX_LAN_ADDRS {
            out.push(meta);
        }
    }
    if let Some(pin) = cert_sha256 {
        if out.len() < MAX_LAN_ADDRS {
            out.push(encode_cert_pin(&pin));
        }
    }
    out
}

struct RankedProbeState {
    targets: Vec<SocketAddr>,
    has_tier0: bool,
    has_tier1: bool,
    lan_rtt_limit: Duration,
    wan_rtt_limit: Duration,
    sent_attempts: Vec<(u64, Instant)>,
    samples: HashMap<SocketAddr, Vec<Duration>>,
    followup_sent: HashSet<SocketAddr>,
    accepted: HashMap<SocketAddr, (u8, Duration)>,
    commit_deadline: Option<Instant>,
    commit_now: bool,
}

enum AckOutcome {
    Continue,
    SendFollowup(SocketAddr),
    CommitNow,
}

impl RankedProbeState {
    fn new(targets: Vec<SocketAddr>, lan_rtt_limit: Duration, wan_rtt_limit: Duration) -> Self {
        let has_tier0 = targets.iter().any(|a| path_tier(a.ip()) == 0);
        let has_tier1 = targets.iter().any(|a| path_tier(a.ip()) == 1);
        Self {
            targets,
            has_tier0,
            has_tier1,
            lan_rtt_limit,
            wan_rtt_limit,
            sent_attempts: Vec::with_capacity(16),
            samples: HashMap::new(),
            followup_sent: HashSet::new(),
            accepted: HashMap::new(),
            commit_deadline: None,
            commit_now: false,
        }
    }

    fn build_burst(&mut self, probe_token: [u8; 16]) -> Result<Vec<u8>, TransportError> {
        let probe_nonce = rand::rngs::OsRng.next_u64();
        let probe_frame = Frame::new(
            0,
            0,
            FramePayload::LanProbe(LanProbe {
                probe_nonce,
                probe_token,
            }),
        )?;
        let packet = encode_cleartext(&probe_frame)?;
        self.sent_attempts.push((probe_nonce, Instant::now()));
        Ok(packet)
    }

    fn record_accept(&mut self, tier: u8, rtt: Duration, addr: SocketAddr) {
        self.accepted
            .entry(addr)
            .and_modify(|entry| {
                if rtt < entry.1 {
                    *entry = (tier, rtt);
                }
            })
            .or_insert((tier, rtt));
    }

    fn schedule_commit(&mut self, tiebreak: Duration, deadline: Instant) {
        let at = (Instant::now() + tiebreak).min(deadline);
        self.commit_deadline = Some(match self.commit_deadline {
            Some(prev) => prev.min(at),
            None => at,
        });
    }

    fn on_ack(
        &mut self,
        slice: &[u8],
        peer_addr: SocketAddr,
        probe_token: &[u8; 16],
        deadline: Instant,
    ) -> AckOutcome {
        let Ok(frame) = decode_cleartext_for(slice, Channel::Control, true, false) else {
            return AckOutcome::Continue;
        };
        let FramePayload::LanProbeAck(ack) = frame.payload else {
            return AckOutcome::Continue;
        };
        if !bool::from(ack.probe_token.ct_eq(probe_token)) {
            return AckOutcome::Continue;
        }
        let Some(&(_, attempt_started)) = self
            .sent_attempts
            .iter()
            .find(|(nonce, _)| *nonce == ack.probe_nonce)
        else {
            return AckOutcome::Continue;
        };

        let rtt = attempt_started.elapsed();
        let tier = path_tier(peer_addr.ip());
        if tier == 0 {
            if rtt <= self.lan_rtt_limit {
                self.record_accept(0, rtt, peer_addr);
                self.commit_now = true;
                return AckOutcome::CommitNow;
            }
            return AckOutcome::Continue;
        }

        let wan_sample_cap = self.wan_rtt_limit.max(Duration::from_millis(MAX_WAN_P2P_RTT_MS));
        if rtt > wan_sample_cap {
            return AckOutcome::Continue;
        }
        let samples = self.samples.entry(peer_addr).or_default();
        samples.push(rtt);
        if samples.len() < 2 {
            if self.followup_sent.insert(peer_addr) {
                return AckOutcome::SendFollowup(peer_addr);
            }
            return AckOutcome::Continue;
        }

        let mut sorted = samples.clone();
        sorted.sort_unstable();
        let mid = sorted.len() / 2;
        let median_rtt = if sorted.len().is_multiple_of(2) {
            (sorted[mid - 1] + sorted[mid]) / 2
        } else {
            sorted[mid]
        };

        if median_rtt <= self.wan_rtt_limit {
            self.record_accept(tier, median_rtt, peer_addr);
            if tier == 1 {
                if !self.has_tier0 {
                    self.commit_now = true;
                    return AckOutcome::CommitNow;
                }
                self.schedule_commit(LAN_OVER_WAN_TIEBREAK, deadline);
            } else if !self.has_tier0 && !self.has_tier1 {
                self.commit_now = true;
                return AckOutcome::CommitNow;
            } else if self.has_tier0 {
                self.schedule_commit(LAN_OVER_WAN_TIEBREAK, deadline);
            } else {
                self.schedule_commit(IPV6_OVER_IPV4_TIEBREAK, deadline);
            }
        }
        AckOutcome::Continue
    }

    fn finalize_hits(&self) -> Vec<LanProbeHit> {
        let mut items: Vec<(u8, Duration, SocketAddr)> = self
            .accepted
            .iter()
            .map(|(&addr, &(tier, rtt))| (tier, rtt, addr))
            .collect();
        items.sort_by_key(|(tier, rtt, _)| (*tier, *rtt));
        items
            .into_iter()
            .map(|(_, rtt, peer_addr)| LanProbeHit { peer_addr, rtt })
            .collect()
    }
}

async fn probe_ranked_on_demux(
    v4: Option<&LanProbeDemuxSocket>,
    v6: Option<&LanProbeDemuxSocket>,
    targets: Vec<SocketAddr>,
    probe_token: [u8; 16],
    timeout: Duration,
    lan_rtt_limit: Duration,
    wan_rtt_limit: Duration,
) -> Result<Vec<LanProbeHit>, TransportError> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let has_v4 = targets.iter().any(|a| a.is_ipv4()) && v4.is_some();
    let has_v6 = targets.iter().any(|a| a.is_ipv6()) && v6.is_some();
    if !has_v4 && !has_v6 {
        return Ok(Vec::new());
    }

    let (mut rx4, _g4) = match v4 {
        Some(d) if has_v4 => {
            let (rx, g) = d.install_ack_sink();
            (Some(rx), Some(g))
        }
        _ => (None, None),
    };
    let (mut rx6, _g6) = match v6 {
        Some(d) if has_v6 => {
            let (rx, g) = d.install_ack_sink();
            (Some(rx), Some(g))
        }
        _ => (None, None),
    };

    let started = Instant::now();
    let deadline = started + timeout;
    const PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(120);

    let mut state = RankedProbeState::new(targets, lan_rtt_limit, wan_rtt_limit);
    let send_to_target = |pkt: &[u8], addr: SocketAddr| {
        match addr {
            SocketAddr::V4(_) => {
                if let Some(d) = v4 {
                    let _ = d.send_raw(pkt, addr);
                }
            }
            SocketAddr::V6(_) => {
                if let Some(d) = v6 {
                    let _ = d.send_raw(pkt, addr);
                }
            }
        }
    };

    let first_packet = state.build_burst(probe_token)?;
    for &addr in &state.targets {
        send_to_target(&first_packet, addr);
    }

    let mut retry_tick =
        tokio::time::interval_at(Instant::now() + PROBE_RETRY_INTERVAL, PROBE_RETRY_INTERVAL);
    retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        if state.commit_now || Instant::now() >= deadline {
            break;
        }
        enum Step {
            Ack(SocketAddr, Vec<u8>),
            RetryTick,
            Commit,
            Deadline,
        }
        let commit_dl = state.commit_deadline;
        let step = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => Step::Deadline,
            _ = async {
                if let Some(dl) = commit_dl {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => Step::Commit,
            res4 = async {
                if let Some(ref mut rx) = rx4 {
                    rx.recv().await
                } else {
                    std::future::pending().await
                }
            } => match res4 {
                Some((addr, vec)) => Step::Ack(addr, vec),
                None => break,
            },
            res6 = async {
                if let Some(ref mut rx) = rx6 {
                    rx.recv().await
                } else {
                    std::future::pending().await
                }
            } => match res6 {
                Some((addr, vec)) => Step::Ack(addr, vec),
                None => break,
            },
            _ = retry_tick.tick() => Step::RetryTick,
        };

        match step {
            Step::Deadline | Step::Commit => break,
            Step::RetryTick => {
                if Instant::now() >= deadline {
                    break;
                }
                if let Ok(pkt) = state.build_burst(probe_token) {
                    for &addr in &state.targets {
                        send_to_target(&pkt, addr);
                    }
                }
            }
            Step::Ack(peer_addr, bytes) => {
                if let AckOutcome::SendFollowup(target) =
                    state.on_ack(&bytes, peer_addr, &probe_token, deadline)
                {
                    if let Ok(pkt) = state.build_burst(probe_token) {
                        send_to_target(&pkt, target);
                    }
                }
            }
        }
    }

    Ok(state.finalize_hits())
}

struct SecondaryV6Listener {
    endpoint: quinn::Endpoint,
    demux: Arc<LanProbeDemuxSocket>,
    local_addr: SocketAddr,
}

/// Single-port LAN / P2P direct listener serving Mode A `LAN_PROBE`/`LAN_PROBE_ACK`,
/// self-hosted STUN reflection responses, NAT hole-punching bursts, and `QuicDirectMedia`
/// (`ALPN = b"rp-quic-v1"`, Cubic congestion control) on the exact same UDP socket.
pub struct LanDirectListener {
    endpoint: quinn::Endpoint,
    demux: Arc<LanProbeDemuxSocket>,
    v6_listener: Option<SecondaryV6Listener>,
    local_addr: SocketAddr,
    extra_ips: Vec<IpAddr>,
    include_loopback: bool,
    probe_token: [u8; 16],
    cert_sha256: [u8; 32],
    stun_v4: RwLock<StunDiscovery>,
    stun_v6: RwLock<StunDiscovery>,
    candidate_gen: AtomicU32,
}

impl LanDirectListener {
    /// Binds a single-port LAN direct listener on `bind_addr`.
    pub fn bind(
        bind_addr: SocketAddr,
        include_loopback: bool,
        cert: Option<LanDirectCert>,
    ) -> Result<Self, TransportError> {
        let cert = match cert {
            Some(c) => c,
            None => {
                let extra_sans = if bind_addr.ip().is_unspecified() {
                    Vec::new()
                } else {
                    vec![bind_addr.ip().to_string()]
                };
                LanDirectCert::generate_self_signed(&extra_sans)?
            }
        };

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| TransportError::TlsVerification(e.to_string()))?
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert_der.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_der.clone())),
            )
            .map_err(|e| TransportError::TlsVerification(e.to_string()))?;
        tls_cfg.alpn_protocols = vec![RP_QUIC_ALPN.to_vec()];

        let quic_crypto = QuicServerConfig::try_from(Arc::new(tls_cfg))
            .map_err(|e| TransportError::TlsVerification(format!("QUIC server TLS error: {e}")))?;
        let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
        let mut tcfg = quinn::TransportConfig::default();
        let mut bbr = quinn::congestion::BbrConfig::default();
        bbr.initial_window(1024 * 1024);
        tcfg.congestion_controller_factory(Arc::new(bbr));
        tcfg.stream_receive_window((4 * 1024 * 1024u32).into());
        tcfg.receive_window((8 * 1024 * 1024u32).into());
        tcfg.send_window(8 * 1024 * 1024);
        tcfg.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
        tcfg.datagram_send_buffer_size(4 * 1024 * 1024);
        tcfg.keep_alive_interval(Some(LAN_MEDIA_KEEPALIVE));
        if let Ok(idle) = LAN_MEDIA_IDLE_TIMEOUT.try_into() {
            tcfg.max_idle_timeout(Some(idle));
        }
        server_cfg.transport_config(Arc::new(tcfg));

        let std_sock = std::net::UdpSocket::bind(bind_addr)?;
        configure_high_throughput_udp_socket(&std_sock);
        let local_addr = std_sock.local_addr()?;

        let mut probe_token = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut probe_token);

        let runtime = quinn::default_runtime()
            .ok_or_else(|| TransportError::Quic("no active tokio runtime for LanDirectListener".into()))?;
        let wrapped = runtime.wrap_udp_socket(std_sock)?;
        let demux = Arc::new(LanProbeDemuxSocket::new(wrapped, probe_token));
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            mux_endpoint_config(),
            Some(server_cfg.clone()),
            Arc::clone(&demux) as Arc<dyn AsyncUdpSocket>,
            Arc::clone(&runtime),
        )?;

        // When binding an IPv4 socket (wildcard `0.0.0.0:0` or a specific non-loopback IPv4 LAN IP),
        // best-effort also open a companion IPv6-only listener (`[::]:0`) sharing the exact same
        // cert + probe_token so native IPv6 WAN direct connections succeed cleanly.
        let v6_listener = if bind_addr.is_ipv4() && !bind_addr.ip().is_loopback() {
            bind_ipv6_only_udp().ok().and_then(|v6_std| {
                let v6_local = v6_std.local_addr().ok()?;
                let v6_wrapped = runtime.wrap_udp_socket(v6_std).ok()?;
                let v6_demux = Arc::new(LanProbeDemuxSocket::new(v6_wrapped, probe_token));
                let v6_ep = quinn::Endpoint::new_with_abstract_socket(
                    mux_endpoint_config(),
                    Some(server_cfg),
                    Arc::clone(&v6_demux) as Arc<dyn AsyncUdpSocket>,
                    runtime,
                )
                .ok()?;
                Some(SecondaryV6Listener {
                    endpoint: v6_ep,
                    demux: v6_demux,
                    local_addr: v6_local,
                })
            })
        } else {
            None
        };

        let mut extra_ips = Vec::new();
        if !local_addr.ip().is_unspecified() {
            extra_ips.push(local_addr.ip());
        }

        Ok(Self {
            endpoint,
            demux,
            v6_listener,
            local_addr,
            extra_ips,
            include_loopback,
            probe_token,
            cert_sha256: cert.sha256,
            stun_v4: RwLock::new(StunDiscovery::default()),
            stun_v6: RwLock::new(StunDiscovery::default()),
            candidate_gen: AtomicU32::new(1),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn v6_local_addr(&self) -> Option<SocketAddr> {
        self.v6_listener.as_ref().map(|v6| v6.local_addr)
    }

    pub fn probe_token(&self) -> [u8; 16] {
        self.probe_token
    }

    pub fn cert_sha256(&self) -> [u8; 32] {
        self.cert_sha256
    }

    /// Queries self-hosted RPS STUN and configured RFC 5389 STUN servers in parallel across
    /// both IPv4 and companion IPv6 sockets to discover public mapped addresses and `NatType`.
    pub async fn discover_p2p_stun(
        &self,
        relay_quic_addr: Option<&str>,
        stun_servers: &[String],
        budget: Duration,
    ) {
        let primary_v6 = self.local_addr.is_ipv6();
        let primary_fut = async {
            let (rx, guard) = self.demux.install_stun_sink();
            discover_stun_parallel(
                StunTransport::Demux {
                    demux: &self.demux,
                    rx,
                    _sink_guard: guard,
                },
                primary_v6,
                relay_quic_addr,
                stun_servers,
                budget,
            )
            .await
        };
        let v6_fut = async {
            if let Some(ref v6) = self.v6_listener {
                let (rx, guard) = v6.demux.install_stun_sink();
                Some(
                    discover_stun_parallel(
                        StunTransport::Demux {
                            demux: &v6.demux,
                            rx,
                            _sink_guard: guard,
                        },
                        true,
                        relay_quic_addr,
                        stun_servers,
                        budget,
                    )
                    .await,
                )
            } else {
                None
            }
        };

        let (mut primary_disc, v6_disc_opt) = tokio::join!(primary_fut, v6_fut);
        if let Some(obs) = primary_disc.mapped_addr {
            if !is_usable_lan_ip(obs.ip(), self.include_loopback) {
                primary_disc.mapped_addr = None;
            }
        }
        if primary_v6 {
            *self.stun_v6.write().await = primary_disc;
        } else {
            *self.stun_v4.write().await = primary_disc;
        }
        if let Some(mut disc6) = v6_disc_opt {
            if let Some(obs6) = disc6.mapped_addr {
                if !is_usable_lan_ip(obs6.ip(), self.include_loopback) {
                    disc6.mapped_addr = None;
                }
            }
            *self.stun_v6.write().await = disc6;
        }
        self.candidate_gen.fetch_add(1, Ordering::AcqRel);
    }

    /// Queries the self-hosted `relay-server` STUN reflector from THIS exact listening UDP socket
    /// to discover the NAT-mapped public `IP:Port` for WAN UDP hole punching.
    pub async fn discover_stun(&self, quic_addr: &str, timeout: Duration) -> Option<SocketAddr> {
        self.discover_p2p_stun(Some(quic_addr), &[], timeout).await;
        if self.local_addr.is_ipv6() {
            self.stun_v6.read().await.mapped_addr
        } else {
            self.stun_v4.read().await.mapped_addr
        }
    }

    /// Sends timed Mode A `LanProbe` hole-punching bursts FROM this listener's bound UDP socket(s)
    /// toward the peer's advertised addresses on `[0, 60, 140, 250, 400, 650, 1000] ms`, exiting
    /// immediately once `lan_active` becomes `true` or `cancel_rx` advances from `epoch`.
    async fn punch_candidates_inner(
        &self,
        addrs: &[String],
        peer_probe_token: [u8; 16],
        cancel: Option<(&AtomicBool, &watch::Sender<u64>, &mut watch::Receiver<u64>, u64)>,
    ) {
        let targets: Vec<SocketAddr> = addrs
            .iter()
            .filter_map(|raw| raw.parse::<SocketAddr>().ok())
            .collect();
        if targets.is_empty() {
            return;
        }
        let started = Instant::now();
        let mut notify_rx = cancel.as_ref().map(|(_, tx, _, _)| tx.subscribe());
        let schedule_ms = [0u64, 60, 140, 250, 400, 650, 1000];
        let mut cancel_rx_opt = cancel.as_ref().map(|(_, _, rx, _)| (*rx).clone());
        let epoch = cancel.as_ref().map(|(_, _, _, ep)| *ep).unwrap_or(0);

        for at_ms in schedule_ms {
            if at_ms > 0 {
                let target_time = started + Duration::from_millis(at_ms);
                tokio::select! {
                    biased;
                    _ = async {
                        if let Some(ref mut rx) = cancel_rx_opt {
                            wait_upgrade_cancelled(rx, epoch).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => return,
                    _ = async {
                        if let (Some((active, _, _, _)), Some(ref mut nrx)) = (&cancel, &mut notify_rx) {
                            loop {
                                if active.load(Ordering::Acquire) {
                                    return;
                                }
                                if nrx.changed().await.is_err() {
                                    return;
                                }
                            }
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => return,
                    _ = tokio::time::sleep_until(target_time) => {}
                }
            }
            if let Some((active, _, _, _)) = cancel {
                if active.load(Ordering::Acquire) {
                    return;
                }
            }

            let nonce = rand::rngs::OsRng.next_u64();
            let Ok(frame) = Frame::new(
                0,
                0,
                FramePayload::LanProbe(LanProbe {
                    probe_nonce: nonce,
                    probe_token: peer_probe_token,
                }),
            ) else {
                return;
            };
            let Ok(pkt) = encode_cleartext(&frame) else {
                return;
            };
            for &dst in &targets {
                match dst {
                    SocketAddr::V4(_) if self.local_addr.is_ipv4() => {
                        let _ = self.demux.send_raw(&pkt, dst);
                    }
                    SocketAddr::V6(_) if self.local_addr.is_ipv6() => {
                        let _ = self.demux.send_raw(&pkt, dst);
                    }
                    SocketAddr::V6(_) => {
                        if let Some(ref v6) = self.v6_listener {
                            let _ = v6.demux.send_raw(&pkt, dst);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Sends timed Mode A `LanProbe` hole-punching bursts FROM this listener's bound UDP socket(s)
    /// toward the peer's advertised addresses so stateful NAT/firewall pinholes open bidirectionally.
    pub async fn punch_candidates(&self, addrs: &[String], peer_probe_token: [u8; 16]) {
        let mut dummy_rx = watch::channel(0u64).1;
        self.punch_candidates_inner(addrs, peer_probe_token, None)
            .await;
        let _ = &mut dummy_rx;
    }

    /// Returns pure `SocketAddr` `LanCandidates` for direct callers and unit tests.
    pub fn candidates(&self) -> LanCandidates {
        let addrs = if self.local_addr.ip().is_unspecified() {
            let raw = enumerate_lan_candidates(
                self.local_addr.port(),
                &self.extra_ips,
                self.include_loopback,
            );
            filter_candidates_for_bind_addr(raw, self.local_addr)
        } else if is_usable_lan_ip(self.local_addr.ip(), self.include_loopback) {
            vec![self.local_addr.to_string()]
        } else {
            Vec::new()
        };
        LanCandidates {
            addrs,
            probe_token: self.probe_token,
        }
    }

    /// Returns fast local LAN-only `LanCandidates` (RFC1918 / loopback IPv4 + `"sha256:..."` pin)
    /// without public WAN/IPv6 addresses so same-LAN clients upgrade immediately in `< 15ms`
    /// without ever contending with background STUN sockets.
    pub fn candidates_lan_fast(&self) -> LanCandidates {
        let mut base = self.candidates().addrs;
        let max_addr_slots = MAX_LAN_ADDRS.saturating_sub(1);
        base.truncate(max_addr_slots);
        base.push(encode_cert_pin(&self.cert_sha256));
        LanCandidates {
            addrs: base,
            probe_token: self.probe_token,
        }
    }

    /// Returns P2P-enriched `LanCandidates` combining budgeted LAN IPv4, preferred Global IPv6,
    /// STUN-reflected public WAN `IP:Port` (+ symmetric predicted port), NAT metadata, and `"sha256:..."`.
    pub fn candidates_with_p2p(&self) -> LanCandidates {
        let (local_v4_ips, v4_port, local_v6_ips, v6_port) = if self.local_addr.is_ipv4() {
            let v4_ips = if self.local_addr.ip().is_unspecified() {
                gather_family_ips(&self.extra_ips, self.include_loopback, false)
            } else {
                vec![self.local_addr.ip()]
            };
            let v6_ips = if self.v6_listener.is_some() {
                gather_family_ips(&[], self.include_loopback, true)
            } else {
                Vec::new()
            };
            (
                v4_ips,
                self.local_addr.port(),
                v6_ips,
                self.v6_listener.as_ref().map(|v| v.local_addr.port()),
            )
        } else {
            let v6_ips = if self.local_addr.ip().is_unspecified() {
                gather_family_ips(&self.extra_ips, self.include_loopback, true)
            } else {
                vec![self.local_addr.ip()]
            };
            (Vec::new(), 0, v6_ips, Some(self.local_addr.port()))
        };

        let s4 = self
            .stun_v4
            .try_read()
            .map(|g| *g)
            .unwrap_or_default();
        let s6 = self
            .stun_v6
            .try_read()
            .map(|g| *g)
            .unwrap_or_default();
        let gen_num = self.candidate_gen.load(Ordering::Acquire);
        let addrs = pack_p2p_candidates(
            local_v4_ips,
            v4_port,
            local_v6_ips,
            v6_port,
            self.include_loopback,
            &s4,
            &s6,
            gen_num,
            Some(self.cert_sha256),
        );
        LanCandidates {
            addrs,
            probe_token: self.probe_token,
        }
    }

    /// Accepts an incoming direct QUIC connection, verifies the framed 16-byte `probe_token`
    /// within a bounded 2s handshake/stream/token timeout per incoming peer, and returns a
    /// ready [`QuicDirectMedia`].
    pub async fn accept_direct(&self) -> Result<QuicDirectMedia, TransportError> {
        self.accept_direct_with_options(false).await
    }

    /// Accepts an incoming direct QUIC connection with optional dual-stream Control upgrade.
    pub async fn accept_direct_with_options(
        &self,
        allow_control_upgrade: bool,
    ) -> Result<QuicDirectMedia, TransportError> {
        const MAX_PENDING_INCOMING: usize = 16;
        const INCOMING_VALIDATION_TIMEOUT: Duration = Duration::from_secs(2);

        let mut pending: JoinSet<(u64, Option<QuicDirectMedia>)> = JoinSet::new();
        let mut evict_queue: VecDeque<(u64, oneshot::Sender<()>)> = VecDeque::new();
        let mut next_task_id: u64 = 0;
        let mut v4_closed = false;
        let mut v6_closed = self.v6_listener.is_none();

        loop {
            if v4_closed && v6_closed && pending.is_empty() {
                return Err(TransportError::Closed);
            }
            let accepted_incoming: Option<quinn::Incoming> = tokio::select! {
                biased;
                Some(res) = pending.join_next(), if !pending.is_empty() => {
                    if let Ok((done_id, maybe_direct)) = res {
                        evict_queue.retain(|(id, _)| *id != done_id);
                        if let Some(direct) = maybe_direct {
                            pending.abort_all();
                            return Ok(direct);
                        }
                    }
                    continue;
                }
                accepted = self.endpoint.accept(), if !v4_closed => {
                    if accepted.is_none() {
                        v4_closed = true;
                        continue;
                    }
                    accepted
                }
                accepted6 = async {
                    if let Some(ref v6) = self.v6_listener {
                        v6.endpoint.accept().await
                    } else {
                        std::future::pending().await
                    }
                }, if !v6_closed => {
                    if accepted6.is_none() {
                        v6_closed = true;
                        continue;
                    }
                    accepted6
                }
            };
            let Some(incoming) = accepted_incoming else {
                continue;
            };
            while evict_queue.len() >= MAX_PENDING_INCOMING {
                if let Some((_old_id, evict_tx)) = evict_queue.pop_front() {
                    let _ = evict_tx.send(());
                }
            }
            let task_id = next_task_id;
            next_task_id = next_task_id.wrapping_add(1);
            let (evict_tx, evict_rx) = oneshot::channel::<()>();
            evict_queue.push_back((task_id, evict_tx));

            let expected_token = self.probe_token;
            pending.spawn(async move {
                let conn_slot: Arc<std::sync::Mutex<Option<quinn::Connection>>> =
                    Arc::new(std::sync::Mutex::new(None));
                let conn_slot_inner = Arc::clone(&conn_slot);
                let mut evict_rx = evict_rx;
                // Step 1: Bound QUIC handshake + Stream 0 token validation within 2s.
                let validated = tokio::select! {
                    biased;
                    _ = &mut evict_rx => {
                        if let Some(conn) = conn_slot.lock().unwrap().take() {
                            conn.close(0u32.into(), b"lan_evicted");
                        }
                        return (task_id, None);
                    }
                    r = tokio::time::timeout(INCOMING_VALIDATION_TIMEOUT, async move {
                        let Ok(conn) = incoming.await else {
                            return None;
                        };
                        *conn_slot_inner.lock().unwrap() = Some(conn.clone());
                        let Ok((send, recv)) = conn.accept_bi().await else {
                            return None;
                        };
                        let mut state = QuicRecvState::new_with_max(recv, MAX_WIRE_RECORD_LEN);
                        match state.read_record().await {
                            Ok(token)
                                if token.len() == 16
                                    && bool::from(token.as_slice().ct_eq(&expected_token)) =>
                            {
                                Some((conn, send, state))
                            }
                            _ => None,
                        }
                    }) => r,
                };

                let (conn, send, state) = match validated {
                    Ok(Some(v)) => v,
                    _ => {
                        if let Some(conn) = conn_slot.lock().unwrap().take() {
                            conn.close(0u32.into(), b"lan_token_rejected");
                        }
                        return (task_id, None);
                    }
                };

                // Step 2: Optional Stream 1 Control upgrade negotiation runs OUTSIDE the 2s
                // Stream 0 validation timeout so slower P2P handshakes never get killed as
                // `lan_token_rejected`; on timeout it smoothly degrades to Media-only direct.
                let ctrl_pair = if allow_control_upgrade {
                    let ctrl_res = tokio::select! {
                        biased;
                        _ = &mut evict_rx => {
                            conn.close(0u32.into(), b"lan_evicted");
                            return (task_id, None);
                        }
                        r = tokio::time::timeout(LAN_CTRL_UPGRADE_TIMEOUT, async {
                            let Ok((mut ctrl_send, ctrl_recv)) = conn.accept_bi().await else {
                                return None;
                            };
                            let mut ctrl_state =
                                QuicRecvState::new_with_max(ctrl_recv, MAX_CONTROL_WIRE_RECORD_LEN);
                            let valid = matches!(
                                ctrl_state.read_record().await,
                                Ok(rec)
                                    if rec.len() == 20
                                        && &rec[0..4] == LAN_CTRL_HELLO_MAGIC
                                        && bool::from(rec[4..20].ct_eq(&expected_token))
                            );
                            if !valid {
                                return None;
                            }
                            let ok_framed = encode_quic_record(LAN_CTRL_OK_MAGIC).ok()?;
                            ctrl_send.write_all(&ok_framed).await.ok()?;
                            Some((ctrl_send, ctrl_state))
                        }) => r,
                    };
                    ctrl_res.ok().flatten()
                } else {
                    None
                };

                (
                    task_id,
                    Some(QuicDirectMedia::from_accepted_state_with_control(
                        conn, send, state, ctrl_pair,
                    )),
                )
            });
        }
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"lan_listener_closed");
        if let Some(ref v6) = self.v6_listener {
            v6.endpoint.close(0u32.into(), b"lan_listener_closed");
        }
    }
}

impl Drop for LanDirectListener {
    fn drop(&mut self) {
        self.close();
    }
}

const LAN_DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_millis(1_500);
const LAN_DIRECT_TOKEN_SEND_TIMEOUT: Duration = Duration::from_millis(500);
const LAN_CTRL_UPGRADE_TIMEOUT: Duration = Duration::from_millis(1_500);
const LAN_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_millis(2_500);
const LAN_MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(12);
const LAN_MEDIA_IDLE_TIMEOUT: Duration = Duration::from_secs(4);
const LAN_MEDIA_KEEPALIVE: Duration = Duration::from_secs(1);
const LAN_CTRL_HELLO_MAGIC: &[u8; 4] = b"CTRL";
const LAN_CTRL_OK_MAGIC: &[u8; 4] = b"COK!";

/// Direct LAN / P2P QUIC connection carrying `Channel::Media` (stream 0) and optional
/// `Channel::Control` (stream 1) framed records (`[u32 BE len][bytes]`).
pub struct QuicDirectMedia {
    endpoint: Option<quinn::Endpoint>,
    connection: quinn::Connection,
    remote_addr: SocketAddr,
    dgram_msg_seq: AtomicU32,
    dgram_task: Mutex<Option<JoinHandle<()>>>,
    tx: Mutex<Option<quinn::SendStream>>,
    rx: Mutex<Option<QuicMediaReceiver>>,
    ctrl_tx: Mutex<Option<quinn::SendStream>>,
    ctrl_rx: Mutex<Option<QuicRecvState>>,
    ctrl_active: AtomicBool,
    ctrl_tx_committed: AtomicBool,
    ctrl_rx_committed: AtomicBool,
    closed_tx: watch::Sender<bool>,
    _closed_rx: watch::Receiver<bool>,
    stall: Arc<StallTracker>,
    ctrl_stall: Arc<StallTracker>,
}

impl Drop for QuicDirectMedia {
    fn drop(&mut self) {
        self.connection.close(0u32.into(), b"drop");
    }
}

impl QuicDirectMedia {
    fn build_client_config(
        remote: SocketAddr,
        server_name: &str,
        tls_sha256: Option<[u8; 32]>,
        allow_insecure_local: bool,
        allow_private_self_signed: bool,
    ) -> Result<(quinn::ClientConfig, String, bool), TransportError> {
        let use_private_lan_self_signed =
            tls_sha256.is_none() && allow_private_self_signed && is_private_lan_ip(remote.ip());

        let (rustls_cfg, connect_sni) = if use_private_lan_self_signed {
            (
                build_private_lan_rustls_client_config(Some(RP_QUIC_ALPN))?,
                remote.ip().to_string(),
            )
        } else {
            if tls_sha256.is_none() && allow_insecure_local {
                if !is_local_host_str(server_name) {
                    return Err(TransportError::InsecureNonLocalRejected(
                        server_name.to_owned(),
                    ));
                }
                if !is_local_ip(remote.ip()) {
                    return Err(TransportError::InsecureNonLocalRejected(
                        remote.ip().to_string(),
                    ));
                }
            }
            (
                build_rustls_client_config(tls_sha256, allow_insecure_local, Some(RP_QUIC_ALPN))?,
                server_name.to_owned(),
            )
        };

        let quic_crypto = QuicClientConfig::try_from(rustls_cfg)
            .map_err(|e| TransportError::TlsVerification(format!("QUIC TLS config error: {e}")))?;
        let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
        let mut tcfg = quinn::TransportConfig::default();
        let mut bbr = quinn::congestion::BbrConfig::default();
        bbr.initial_window(1024 * 1024);
        tcfg.congestion_controller_factory(Arc::new(bbr));
        tcfg.stream_receive_window((4 * 1024 * 1024u32).into());
        tcfg.receive_window((8 * 1024 * 1024u32).into());
        tcfg.send_window(8 * 1024 * 1024);
        tcfg.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
        tcfg.datagram_send_buffer_size(4 * 1024 * 1024);
        tcfg.keep_alive_interval(Some(LAN_MEDIA_KEEPALIVE));
        if let Ok(idle) = LAN_MEDIA_IDLE_TIMEOUT.try_into() {
            tcfg.max_idle_timeout(Some(idle));
        }
        client_cfg.transport_config(Arc::new(tcfg));
        Ok((client_cfg, connect_sni, use_private_lan_self_signed))
    }

    async fn complete_connect(
        connecting: Result<quinn::Connecting, quinn::ConnectError>,
        use_private_lan_self_signed: bool,
        tls_sha256: Option<[u8; 32]>,
        allow_insecure_local: bool,
    ) -> Result<(quinn::Connection, quinn::SendStream, quinn::RecvStream), TransportError> {
        let conn = connecting
            .map_err(|e| TransportError::Quic(e.to_string()))?
            .await
            .map_err(|e| TransportError::Quic(e.to_string()))?;

        if use_private_lan_self_signed {
            if !is_private_lan_ip(conn.remote_address().ip()) {
                conn.close(0u32.into(), b"insecure_non_private_rejected");
                return Err(TransportError::InsecureNonLocalRejected(
                    conn.remote_address().ip().to_string(),
                ));
            }
        } else if tls_sha256.is_none()
            && allow_insecure_local
            && !is_local_ip(conn.remote_address().ip())
        {
            conn.close(0u32.into(), b"insecure_non_local_rejected");
            return Err(TransportError::InsecureNonLocalRejected(
                conn.remote_address().ip().to_string(),
            ));
        }

        let (send, recv) = conn
            .open_bi()
            .await
            .map_err(|e| TransportError::Quic(e.to_string()))?;
        Ok((conn, send, recv))
    }

    fn from_connected(
        endpoint: Option<quinn::Endpoint>,
        conn: quinn::Connection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) -> Self {
        let remote_addr = conn.remote_address();
        let (closed_tx, _closed_rx) = watch::channel(false);
        let (dgram_rx, dgram_task) = if conn.max_datagram_size().is_some() {
            let (rx, task) = spawn_datagram_fec_reader(conn.clone(), closed_tx.subscribe());
            (Some(rx), Some(task))
        } else {
            (None, None)
        };
        Self {
            endpoint,
            connection: conn,
            remote_addr,
            dgram_msg_seq: AtomicU32::new(1),
            dgram_task: Mutex::new(dgram_task),
            tx: Mutex::new(Some(send)),
            rx: Mutex::new(Some(QuicMediaReceiver::new(recv, dgram_rx))),
            ctrl_tx: Mutex::new(None),
            ctrl_rx: Mutex::new(None),
            ctrl_active: AtomicBool::new(false),
            ctrl_tx_committed: AtomicBool::new(false),
            ctrl_rx_committed: AtomicBool::new(false),
            closed_tx,
            _closed_rx,
            stall: Arc::new(StallTracker::new()),
            ctrl_stall: Arc::new(StallTracker::new()),
        }
    }

    /// Dials a direct LAN QUIC Media stream to `remote`.
    pub async fn connect(
        remote: SocketAddr,
        server_name: &str,
        tls_sha256: Option<[u8; 32]>,
        allow_insecure_local: bool,
    ) -> Result<Self, TransportError> {
        Self::connect_with_options(remote, server_name, tls_sha256, allow_insecure_local, false)
            .await
    }

    /// Dials a direct LAN/P2P QUIC stream to `remote`, optionally permitting ephemeral self-signed
    /// certificates strictly on private RFC1918 / ULA / loopback LAN IP addresses.
    pub async fn connect_with_options(
        remote: SocketAddr,
        server_name: &str,
        tls_sha256: Option<[u8; 32]>,
        allow_insecure_local: bool,
        allow_private_self_signed: bool,
    ) -> Result<Self, TransportError> {
        Self::connect_with_socket(
            None,
            remote,
            server_name,
            tls_sha256,
            allow_insecure_local,
            allow_private_self_signed,
        )
        .await
    }

    /// Dials a direct LAN/P2P QUIC stream to `remote`, optionally reusing an already-bound
    /// `std::net::UdpSocket` so NAT hole-punching port mappings are preserved end-to-end.
    pub async fn connect_with_socket(
        bound_socket: Option<std::net::UdpSocket>,
        remote: SocketAddr,
        server_name: &str,
        tls_sha256: Option<[u8; 32]>,
        allow_insecure_local: bool,
        allow_private_self_signed: bool,
    ) -> Result<Self, TransportError> {
        let (client_cfg, connect_sni, use_private_lan_self_signed) = Self::build_client_config(
            remote,
            server_name,
            tls_sha256,
            allow_insecure_local,
            allow_private_self_signed,
        )?;

        let mut endpoint = {
            let std_sock = match bound_socket {
                Some(s) => s,
                None => {
                    let bind_addr: SocketAddr = if remote.is_ipv6() {
                        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
                    } else {
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
                    };
                    std::net::UdpSocket::bind(bind_addr)?
                }
            };
            let _ = std_sock.set_nonblocking(true);
            configure_high_throughput_udp_socket(&std_sock);
            let runtime = quinn::default_runtime().ok_or_else(|| {
                TransportError::Quic("no active tokio runtime for QuicDirectMedia".into())
            })?;
            quinn::Endpoint::new(mux_endpoint_config(), None, std_sock, runtime)?
        };
        endpoint.set_default_client_config(client_cfg);

        let (conn, send, recv) = tokio::time::timeout(
            LAN_DIRECT_CONNECT_TIMEOUT,
            Self::complete_connect(
                endpoint.connect(remote, &connect_sni),
                use_private_lan_self_signed,
                tls_sha256,
                allow_insecure_local,
            ),
        )
        .await
        .map_err(|_| {
            endpoint.close(0u32.into(), b"lan_connect_timeout");
            TransportError::Timeout {
                stage: "lan_quic_connect",
                timeout_ms: LAN_DIRECT_CONNECT_TIMEOUT.as_millis() as u64,
            }
        })??;

        Ok(Self::from_connected(Some(endpoint), conn, send, recv))
    }

    /// Dials over a caller-owned persistent `quinn::Endpoint` without mutating or closing it on
    /// failure, preserving the UDP socket & NAT pinhole across multi-candidate retries.
    pub(crate) async fn connect_on_existing_endpoint(
        endpoint: &quinn::Endpoint,
        remote: SocketAddr,
        server_name: &str,
        tls_sha256: Option<[u8; 32]>,
        allow_insecure_local: bool,
        allow_private_self_signed: bool,
        dial_timeout: Duration,
    ) -> Result<Self, TransportError> {
        let (client_cfg, connect_sni, use_private_lan_self_signed) = Self::build_client_config(
            remote,
            server_name,
            tls_sha256,
            allow_insecure_local,
            allow_private_self_signed,
        )?;
        let (conn, send, recv) = tokio::time::timeout(
            dial_timeout,
            Self::complete_connect(
                endpoint.connect_with(client_cfg, remote, &connect_sni),
                use_private_lan_self_signed,
                tls_sha256,
                allow_insecure_local,
            ),
        )
        .await
        .map_err(|_| TransportError::Timeout {
            stage: "lan_quic_connect",
            timeout_ms: dial_timeout.as_millis() as u64,
        })??;

        Ok(Self::from_connected(None, conn, send, recv))
    }

    /// Wraps an already-accepted direct LAN QUIC connection + stream (Host side).
    pub fn from_accepted(
        connection: quinn::Connection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) -> Self {
        Self::from_accepted_state_with_control(connection, send, QuicRecvState::new(recv), None)
    }

    pub(crate) fn from_accepted_state_with_control(
        connection: quinn::Connection,
        send: quinn::SendStream,
        recv: QuicRecvState,
        ctrl_pair: Option<(quinn::SendStream, QuicRecvState)>,
    ) -> Self {
        let (closed_tx, _closed_rx) = watch::channel(false);
        let remote_addr = connection.remote_address();
        let has_ctrl = ctrl_pair.is_some();
        let (ctrl_send, ctrl_recv) = match ctrl_pair {
            Some((s, r)) => (Some(s), Some(r)),
            None => (None, None),
        };
        let (dgram_rx, dgram_task) = if connection.max_datagram_size().is_some() {
            let (rx, task) = spawn_datagram_fec_reader(connection.clone(), closed_tx.subscribe());
            (Some(rx), Some(task))
        } else {
            (None, None)
        };
        Self {
            endpoint: None,
            connection,
            remote_addr,
            dgram_msg_seq: AtomicU32::new(1),
            dgram_task: Mutex::new(dgram_task),
            tx: Mutex::new(Some(send)),
            rx: Mutex::new(Some(QuicMediaReceiver {
                stream: recv,
                dgram_rx,
            })),
            ctrl_tx: Mutex::new(ctrl_send),
            ctrl_rx: Mutex::new(ctrl_recv),
            ctrl_active: AtomicBool::new(has_ctrl),
            // Host waits to receive the client's first frame on Stream 1 before sending on
            // Stream 1 or discarding in-flight WSS Control records. This avoids split-brain
            // black holes if the client timed out waiting for `COK!` and preserves pre-upgrade
            // relay frames (e.g. `MouseButton(UP)`).
            ctrl_tx_committed: AtomicBool::new(false),
            ctrl_rx_committed: AtomicBool::new(false),
            closed_tx,
            _closed_rx,
            stall: Arc::new(StallTracker::new()),
            ctrl_stall: Arc::new(StallTracker::new()),
        }
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    pub fn direct_path_kind(&self) -> DirectPathKind {
        classify_direct_path_kind(self.remote_addr.ip())
    }

    /// Returns `true` when Stream 1 (`Channel::Control`) was negotiated over this direct LAN QUIC link.
    pub fn has_control(&self) -> bool {
        self.ctrl_active.load(Ordering::Acquire)
    }

    pub(crate) fn can_send_control(&self) -> bool {
        self.ctrl_active.load(Ordering::Acquire) && self.ctrl_tx_committed.load(Ordering::Acquire)
    }

    pub(crate) fn is_control_rx_committed(&self) -> bool {
        self.ctrl_rx_committed.load(Ordering::Acquire)
    }

    pub(crate) fn mark_control_rx_committed(&self) {
        self.ctrl_rx_committed.store(true, Ordering::Release);
        self.ctrl_tx_committed.store(true, Ordering::Release);
    }

    pub(crate) fn disable_control(&self) {
        self.ctrl_active.store(false, Ordering::Release);
        self.ctrl_tx_committed.store(false, Ordering::Release);
        self.ctrl_rx_committed.store(false, Ordering::Release);
    }

    /// Client-side negotiation of Stream 1 (`Channel::Control`) over direct LAN QUIC.
    /// Gracefully returns `false` (keeping Media-only LAN direct) if the remote peer is an older
    /// host that does not accept the Control bi-stream.
    pub async fn upgrade_control_client(&self, probe_token: &[u8; 16]) -> bool {
        let mut hello = [0u8; 20];
        hello[0..4].copy_from_slice(LAN_CTRL_HELLO_MAGIC);
        hello[4..20].copy_from_slice(probe_token);
        let Ok(framed_hello) = encode_quic_record(&hello) else {
            return false;
        };

        let res = tokio::time::timeout(LAN_CTRL_UPGRADE_TIMEOUT, async {
            let (mut send, recv) = self.connection.open_bi().await.ok()?;
            send.write_all(&framed_hello).await.ok()?;
            let mut state = QuicRecvState::new_with_max(recv, MAX_CONTROL_WIRE_RECORD_LEN);
            let ack = state.read_record().await.ok()?;
            if ack.as_slice() == LAN_CTRL_OK_MAGIC {
                Some((send, state))
            } else {
                None
            }
        })
        .await;

        if let Ok(Some((send, state))) = res {
            *self.ctrl_tx.lock().await = Some(send);
            *self.ctrl_rx.lock().await = Some(state);
            self.ctrl_tx_committed.store(true, Ordering::Release);
            // Keep `ctrl_rx_committed = false` until the first host frame arrives on Stream 1
            // so in-flight pre-upgrade relay frames from the host are delivered in order.
            self.ctrl_rx_committed.store(false, Ordering::Release);
            self.ctrl_active.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub async fn send_control(&self, record: &[u8]) -> Result<SendMetrics, TransportError> {
        if record.len() > MAX_CONTROL_WIRE_RECORD_LEN {
            return Err(core_proto::ProtoError::OversizedPayload {
                len: record.len(),
                max: MAX_CONTROL_WIRE_RECORD_LEN,
            }
            .into());
        }
        let mut closed_rx = self.closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        let guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::Closed),
            g = self.ctrl_tx.lock() => g,
        };
        if *closed_rx.borrow() || guard.is_none() {
            return Err(TransportError::Closed);
        }
        let started = Instant::now();
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            if let Some(mut s) = taken {
                let _ = s.reset(0u32.into());
            }
            self.disable_control();
        });
        let send = active_guard.get_mut().ok_or(TransportError::Closed)?;
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(TransportError::Closed),
            timed = tokio::time::timeout(
                LAN_CONTROL_WRITE_TIMEOUT,
                crate::tcp_relay::write_length_prefixed_vectored(send, record),
            ) => {
                match timed {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(TransportError::Quic(e.to_string())),
                    Err(_) => Err(TransportError::Timeout {
                        stage: "lan_control_write",
                        timeout_ms: LAN_CONTROL_WRITE_TIMEOUT.as_millis() as u64,
                    }),
                }
            }
        };
        if let Err(err) = write_outcome {
            drop(active_guard);
            return Err(err);
        }
        active_guard.disarm();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.ctrl_stall.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }

    pub async fn recv_control(&self) -> Result<TransportMessage, TransportError> {
        let mut closed_rx = self.closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        let mut guard = self.ctrl_rx.lock().await;
        let recv = guard.as_mut().ok_or(TransportError::Closed)?;
        let buf = loop {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    if res.is_err() || *closed_rx.borrow() {
                        return Err(TransportError::Closed);
                    }
                    continue;
                }
                r = recv.read_record() => break r?,
            }
        };
        if buf.len() > MAX_CONTROL_WIRE_RECORD_LEN {
            return Err(core_proto::ProtoError::OversizedPayload {
                len: buf.len(),
                max: MAX_CONTROL_WIRE_RECORD_LEN,
            }
            .into());
        }
        if buf.starts_with(&RELAY_REPLY_MAGIC) {
            return Err(core_proto::ProtoError::InvalidMagic.into());
        }
        Ok(TransportMessage::WireRecord(Bytes::from(buf)))
    }

    pub fn ctrl_stall_metrics(&self) -> StallMetrics {
        self.ctrl_stall.snapshot()
    }

    pub async fn send(&self, record: &[u8]) -> Result<SendMetrics, TransportError> {
        let mut closed_rx = self.closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::MediaNotOpen);
        }
        let guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::MediaNotOpen),
            g = self.tx.lock() => g,
        };
        if *closed_rx.borrow() || guard.is_none() {
            return Err(TransportError::MediaNotOpen);
        }
        let started = Instant::now();
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            if let Some(mut s) = taken {
                let _ = s.reset(0u32.into());
            }
        });
        let send = active_guard.get_mut().ok_or(TransportError::MediaNotOpen)?;
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(TransportError::MediaNotOpen),
            timed = tokio::time::timeout(
                LAN_MEDIA_WRITE_TIMEOUT,
                crate::tcp_relay::write_length_prefixed_vectored(send, record),
            ) => {
                match timed {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(TransportError::Quic(e.to_string())),
                    Err(_) => Err(TransportError::Timeout {
                        stage: "lan_media_write",
                        timeout_ms: LAN_MEDIA_WRITE_TIMEOUT.as_millis() as u64,
                    }),
                }
            }
        };
        if let Err(err) = write_outcome {
            drop(active_guard);
            return Err(err);
        }
        active_guard.disarm();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.stall.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }

    pub async fn send_unreliable(
        &self,
        record: &[u8],
        high_redundancy: bool,
    ) -> Result<SendMetrics, TransportError> {
        let msg_id = self.dgram_msg_seq.fetch_add(1, Ordering::Relaxed);
        if send_fec_datagrams_on_conn(&self.connection, msg_id, record, high_redundancy)? {
            self.stall.record(0);
            return Ok(SendMetrics { send_stall_ms: 0 });
        }
        self.send(record).await
    }

    pub async fn recv(&self) -> Result<TransportMessage, TransportError> {
        let mut closed_rx = self.closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::MediaNotOpen);
        }
        let mut guard = self.rx.lock().await;
        let recv = guard.as_mut().ok_or(TransportError::MediaNotOpen)?;
        let buf = loop {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    if res.is_err() || *closed_rx.borrow() {
                        return Err(TransportError::MediaNotOpen);
                    }
                    continue;
                }
                r = recv.read_next() => break r?,
            }
        };
        if buf.len() > MAX_WIRE_RECORD_LEN {
            return Err(core_proto::ProtoError::OversizedPayload {
                len: buf.len(),
                max: MAX_WIRE_RECORD_LEN,
            }
            .into());
        }
        if buf.starts_with(&RELAY_REPLY_MAGIC) {
            return Err(core_proto::ProtoError::InvalidMagic.into());
        }
        Ok(TransportMessage::WireRecord(Bytes::from(buf)))
    }

    pub fn stall_metrics(&self) -> StallMetrics {
        self.stall.snapshot()
    }

    pub fn take_peak_stall_ms(&self) -> u64 {
        self.stall.take_peak_ms()
    }

    pub async fn close(&self) {
        let _ = self.closed_tx.send(true);
        if let Ok(mut dg) =
            tokio::time::timeout(Duration::from_millis(50), self.dgram_task.lock()).await
        {
            if let Some(task) = dg.take() {
                task.abort();
            }
        }
        let contended = self.tx.try_lock().is_err();
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(100), self.tx.lock()).await
        {
            if let Some(mut send) = guard.take() {
                if contended {
                    let _ = send.reset(0u32.into());
                } else {
                    let _ = send.finish();
                }
            }
        }
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(50), self.rx.lock()).await
        {
            if let Some(mut recv) = guard.take() {
                recv.stop(0u32.into());
            }
        }
        self.disable_control();
        let ctrl_contended = self.ctrl_tx.try_lock().is_err();
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(80), self.ctrl_tx.lock()).await
        {
            if let Some(mut send) = guard.take() {
                if ctrl_contended {
                    let _ = send.reset(0u32.into());
                } else {
                    let _ = send.finish();
                }
            }
        }
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(50), self.ctrl_rx.lock()).await
        {
            if let Some(mut recv) = guard.take() {
                recv.stop(0u32.into());
            }
        }
        self.connection.close(0u32.into(), b"lan_media_closed");
        if let Some(ep) = &self.endpoint {
            let _ = tokio::time::timeout(Duration::from_millis(50), ep.wait_idle()).await;
        }
    }
}

/// Configuration governing `LanTransport::try_lan_upgrade` and direct QUIC TLS checks.
#[derive(Debug, Clone)]
pub struct LanUpgradeConfig {
    pub probe_timeout: Duration,
    pub rtt_threshold: Duration,
    pub tls_sha256: Option<[u8; 32]>,
    pub allow_insecure_local: bool,
    pub allow_private_self_signed: bool,
    pub upgrade_control: bool,
    pub server_name: Option<String>,
    pub local_candidates: Option<LanCandidates>,
    pub relay_quic_addr: Option<String>,
    pub include_loopback: bool,
}

impl Default for LanUpgradeConfig {
    fn default() -> Self {
        Self {
            probe_timeout: Duration::from_millis(DEFAULT_LAN_PROBE_TIMEOUT_MS),
            rtt_threshold: Duration::from_millis(DEFAULT_LAN_RTT_THRESHOLD_MS),
            tls_sha256: None,
            allow_insecure_local: false,
            allow_private_self_signed: false,
            upgrade_control: false,
            server_name: None,
            local_candidates: None,
            relay_quic_addr: None,
            include_loopback: false,
        }
    }
}

struct DemuxUdpEndpoint {
    endpoint: quinn::Endpoint,
    demux: Arc<LanProbeDemuxSocket>,
    port: u16,
}

/// Persistent client-side UDP sockets wrapped in [`LanProbeDemuxSocket`] + `quinn::Endpoint`
/// for parallel STUN, hole-punch probing, and zero-port-change multi-candidate QUIC dialing.
struct ClientPunchState {
    v4: Option<DemuxUdpEndpoint>,
    v6: Option<DemuxUdpEndpoint>,
    probe_token: [u8; 16],
    include_loopback: bool,
    stun_v4: RwLock<StunDiscovery>,
    stun_v6: RwLock<StunDiscovery>,
    candidate_gen: AtomicU32,
}

impl ClientPunchState {
    fn wrap_std_socket(
        std_sock: std::net::UdpSocket,
        probe_token: [u8; 16],
        runtime: Arc<dyn quinn::Runtime>,
    ) -> Option<DemuxUdpEndpoint> {
        std_sock.set_nonblocking(true).ok()?;
        let port = std_sock.local_addr().ok()?.port();
        let wrapped = runtime.wrap_udp_socket(std_sock).ok()?;
        let demux = Arc::new(LanProbeDemuxSocket::new(wrapped, probe_token));
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            mux_endpoint_config(),
            None,
            Arc::clone(&demux) as Arc<dyn quinn::AsyncUdpSocket>,
            runtime,
        )
        .ok()?;
        Some(DemuxUdpEndpoint {
            endpoint,
            demux,
            port,
        })
    }

    fn bind(include_loopback: bool) -> Option<Self> {
        let runtime = quinn::default_runtime()?;
        let mut probe_token = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut probe_token);

        let v4 = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
            .ok()
            .and_then(|std_v4| {
                configure_high_throughput_udp_socket(&std_v4);
                Self::wrap_std_socket(std_v4, probe_token, Arc::clone(&runtime))
            });
        let v6 = bind_ipv6_only_udp()
            .ok()
            .and_then(|s| Self::wrap_std_socket(s, probe_token, runtime));
        if v4.is_none() && v6.is_none() {
            return None;
        }

        Some(Self {
            v4,
            v6,
            probe_token,
            include_loopback,
            stun_v4: RwLock::new(StunDiscovery::default()),
            stun_v6: RwLock::new(StunDiscovery::default()),
            candidate_gen: AtomicU32::new(1),
        })
    }

    fn has_v4_socket(&self) -> bool {
        self.v4.is_some()
    }

    fn v4_port(&self) -> Option<u16> {
        self.v4.as_ref().map(|e| e.port)
    }

    fn v6_port(&self) -> Option<u16> {
        self.v6.as_ref().map(|e| e.port)
    }

    async fn discover_stun(
        &self,
        relay_quic_addr: Option<&str>,
        stun_servers: &[String],
        budget: Duration,
    ) {
        let v4_fut = async {
            if let Some(ref ep) = self.v4 {
                let (rx, guard) = ep.demux.install_stun_sink();
                Some(
                    discover_stun_parallel(
                        StunTransport::Demux {
                            demux: &ep.demux,
                            rx,
                            _sink_guard: guard,
                        },
                        false,
                        relay_quic_addr,
                        stun_servers,
                        budget,
                    )
                    .await,
                )
            } else {
                None
            }
        };
        let v6_fut = async {
            if let Some(ref ep) = self.v6 {
                let (rx, guard) = ep.demux.install_stun_sink();
                Some(
                    discover_stun_parallel(
                        StunTransport::Demux {
                            demux: &ep.demux,
                            rx,
                            _sink_guard: guard,
                        },
                        true,
                        relay_quic_addr,
                        stun_servers,
                        budget,
                    )
                    .await,
                )
            } else {
                None
            }
        };

        let (v4_opt, v6_opt) = tokio::join!(v4_fut, v6_fut);
        if let Some(mut disc) = v4_opt {
            if let Some(obs) = disc.mapped_addr {
                if !is_usable_lan_ip(obs.ip(), self.include_loopback) {
                    disc.mapped_addr = None;
                }
            }
            *self.stun_v4.write().await = disc;
        }
        if let Some(mut disc6) = v6_opt {
            if let Some(obs6) = disc6.mapped_addr {
                if !is_usable_lan_ip(obs6.ip(), self.include_loopback) {
                    disc6.mapped_addr = None;
                }
            }
            *self.stun_v6.write().await = disc6;
        }
        self.candidate_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn candidates(&self) -> LanCandidates {
        let v4_port = self.v4_port().unwrap_or(0);
        let v6_port = self.v6_port();
        let local_v4_ips = if v4_port != 0 {
            gather_family_ips(&[], self.include_loopback, false)
        } else {
            Vec::new()
        };
        let local_v6_ips = if v6_port.is_some_and(|p| p != 0) {
            gather_family_ips(&[], self.include_loopback, true)
        } else {
            Vec::new()
        };
        let s4 = self.stun_v4.try_read().map(|g| *g).unwrap_or_default();
        let s6 = self.stun_v6.try_read().map(|g| *g).unwrap_or_default();
        let gen_num = self.candidate_gen.load(Ordering::Acquire);

        let addrs = pack_p2p_candidates(
            local_v4_ips,
            v4_port,
            local_v6_ips,
            v6_port,
            self.include_loopback,
            &s4,
            &s6,
            gen_num,
            None,
        );
        LanCandidates {
            addrs,
            probe_token: self.probe_token,
        }
    }

    fn close(&self) {
        if let Some(ref ep) = self.v4 {
            ep.endpoint.close(0u32.into(), b"punch_closed");
        }
        if let Some(ref ep) = self.v6 {
            ep.endpoint.close(0u32.into(), b"punch_closed");
        }
    }
}

impl Drop for ClientPunchState {
    fn drop(&mut self) {
        self.close();
    }
}

const CANDIDATE_HYSTERESIS_FAILURES: u32 = 2;
const CANDIDATE_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default)]
struct CandidateHysteresis {
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
    last_cert_pin: Option<[u8; 32]>,
}

struct LanMediaState {
    direct_media: RwLock<Option<Arc<QuicDirectMedia>>>,
    lan_active: AtomicBool,
    transport_closed: AtomicBool,
    media_closing: AtomicBool,
    media_reopening: AtomicBool,
    upgrade_epoch: AtomicU64,
    upgrade_cancel_tx: watch::Sender<u64>,
    _upgrade_cancel_rx: watch::Receiver<u64>,
    upgrade_attempt_lock: Mutex<()>,
    upgrade_lock: Mutex<()>,
    media_reopen_lock: Mutex<()>,
    media_notify_tx: watch::Sender<u64>,
    _media_notify_rx: watch::Receiver<u64>,
    candidate_failures: std::sync::Mutex<HashMap<SocketAddr, CandidateHysteresis>>,
}

struct MediaReopeningGuard<'a>(&'a LanMediaState);

impl<'a> MediaReopeningGuard<'a> {
    fn enter(state: &'a LanMediaState) -> Self {
        state.media_reopening.store(true, Ordering::Release);
        Self(state)
    }
}

impl Drop for MediaReopeningGuard<'_> {
    fn drop(&mut self) {
        self.0.media_reopening.store(false, Ordering::Release);
        self.0
            .media_notify_tx
            .send_modify(|v| *v = v.wrapping_add(1));
    }
}

impl LanMediaState {
    fn new() -> Self {
        let (media_notify_tx, _media_notify_rx) = watch::channel(0u64);
        let (upgrade_cancel_tx, _upgrade_cancel_rx) = watch::channel(0u64);
        Self {
            direct_media: RwLock::new(None),
            lan_active: AtomicBool::new(false),
            transport_closed: AtomicBool::new(false),
            media_closing: AtomicBool::new(false),
            media_reopening: AtomicBool::new(false),
            upgrade_epoch: AtomicU64::new(0),
            upgrade_cancel_tx,
            _upgrade_cancel_rx,
            upgrade_attempt_lock: Mutex::new(()),
            upgrade_lock: Mutex::new(()),
            media_reopen_lock: Mutex::new(()),
            media_notify_tx,
            _media_notify_rx,
            candidate_failures: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn is_candidate_cooled_down(
        &self,
        addr: &SocketAddr,
        cert_pin: Option<[u8; 32]>,
        now: Instant,
    ) -> bool {
        let mut guard = self.candidate_failures.lock().unwrap();
        let Some(entry) = guard.get_mut(addr) else {
            return false;
        };
        if entry.last_cert_pin != cert_pin {
            return false;
        }
        match entry.cooldown_until {
            Some(until) if now < until => true,
            Some(_) => {
                entry.cooldown_until = None;
                entry.consecutive_failures = 0;
                false
            }
            None => false,
        }
    }

    fn record_candidate_failure(&self, addr: SocketAddr, cert_pin: Option<[u8; 32]>) {
        const MAX_CANDIDATE_FAILURES: usize = 64;
        let now = Instant::now();
        let mut guard = self.candidate_failures.lock().unwrap();
        if guard.len() >= MAX_CANDIDATE_FAILURES && !guard.contains_key(&addr) {
            guard.retain(|_, v| v.cooldown_until.is_some_and(|until| now < until));
            if guard.len() >= MAX_CANDIDATE_FAILURES {
                if let Some(evict_addr) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.cooldown_until)
                    .map(|(a, _)| *a)
                {
                    guard.remove(&evict_addr);
                }
            }
        }
        let entry = guard.entry(addr).or_default();
        if entry.last_cert_pin != cert_pin {
            entry.consecutive_failures = 0;
            entry.cooldown_until = None;
            entry.last_cert_pin = cert_pin;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= CANDIDATE_HYSTERESIS_FAILURES {
            entry.cooldown_until = Some(now + CANDIDATE_COOLDOWN);
        }
    }

    fn record_candidate_success(&self, addr: &SocketAddr) {
        self.candidate_failures.lock().unwrap().remove(addr);
    }

    fn cancel_in_flight_upgrades(&self) {
        let next = self.upgrade_epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let _ = self.upgrade_cancel_tx.send(next);
    }

    async fn install_direct(&self, direct: QuicDirectMedia) {
        let old = {
            let mut guard = self.direct_media.write().await;
            guard.replace(Arc::new(direct))
        };
        self.lan_active.store(true, Ordering::Release);
        self.media_notify_tx.send_modify(|v| *v = v.wrapping_add(1));
        if let Some(prev) = old {
            prev.close().await;
        }
    }

    async fn clear_direct(&self) {
        self.lan_active.store(false, Ordering::Release);
        let old = self.direct_media.write().await.take();
        self.media_notify_tx.send_modify(|v| *v = v.wrapping_add(1));
        if let Some(prev) = old {
            prev.close().await;
        }
    }
}

async fn wait_upgrade_cancelled(cancel_rx: &mut watch::Receiver<u64>, epoch: u64) {
    loop {
        if *cancel_rx.borrow() != epoch {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            return;
        }
    }
}

/// Overlay transport keeping `Channel::Control` on an inner relay transport while
/// allowing `Channel::Media` to upgrade to a direct LAN QUIC stream (`WssLanDirect` / `QuicLanDirect`)
/// with clean fallback to the inner relay Media channel on error.
pub struct LanTransport {
    inner: Arc<dyn Transport>,
    state: Arc<LanMediaState>,
    upgrade_cfg: LanUpgradeConfig,
    stun_servers: Vec<String>,
    listener: Option<Arc<LanDirectListener>>,
    client_punch: Option<Arc<ClientPunchState>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

/// Alias matching design documentation.
pub type LanMediaOverlay = LanTransport;

impl LanTransport {
    /// Wraps an inner relay `Transport` with optional direct-LAN Media upgrade support.
    pub fn new(inner: Arc<dyn Transport>) -> Self {
        Self::with_config(inner, LanUpgradeConfig::default(), None)
    }

    /// Wraps an inner relay `Transport` with explicit [`LanUpgradeConfig`] and optional [`LanDirectListener`].
    pub fn with_config(
        inner: Arc<dyn Transport>,
        upgrade_cfg: LanUpgradeConfig,
        listener: Option<Arc<LanDirectListener>>,
    ) -> Self {
        Self {
            inner,
            state: Arc::new(LanMediaState::new()),
            upgrade_cfg,
            stun_servers: default_stun_servers(),
            listener,
            client_punch: None,
            accept_task: Mutex::new(None),
        }
    }

    /// Wraps an inner relay `Transport` using settings from [`TransportConnectConfig`].
    pub fn from_connect_config(
        inner: Arc<dyn Transport>,
        config: &TransportConnectConfig,
    ) -> Self {
        let listener = if config.mode != TransportMode::ForceWss {
            if let Some(bind_addr) = config.lan_listen_addr {
                match LanDirectListener::bind(bind_addr, config.lan_include_loopback, None) {
                    Ok(l) => Some(Arc::new(l)),
                    Err(err) => {
                        tracing::warn!(%bind_addr, error = %err, "LanDirectListener bind failed; continuing relay-only");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let client_punch = if listener.is_none()
            && config.role == Role::Client
            && config.mode != TransportMode::ForceWss
        {
            ClientPunchState::bind(config.lan_include_loopback).map(Arc::new)
        } else {
            None
        };

        let upgrade_cfg = LanUpgradeConfig {
            probe_timeout: Duration::from_millis(config.lan_probe_timeout_ms.max(10)),
            rtt_threshold: Duration::from_millis(config.lan_rtt_threshold_ms.max(1)),
            tls_sha256: config.lan_direct_tls_sha256,
            allow_insecure_local: config.endpoint.allow_insecure_local,
            allow_private_self_signed: config.lan_allow_private_self_signed,
            upgrade_control: config.lan_upgrade_control,
            server_name: config.lan_direct_server_name.clone(),
            local_candidates: None,
            // Noise-UDP endpoints share `quic_addr` for Noise packets (not RPS STUN); skip
            // RPS STUN probing so P2P discovery never wastes 450ms waiting for a silent port.
            relay_quic_addr: if config.endpoint.is_noise_udp() {
                None
            } else {
                config.endpoint.quic_addr.clone()
            },
            include_loopback: config.lan_include_loopback,
        };

        Self {
            inner,
            state: Arc::new(LanMediaState::new()),
            upgrade_cfg,
            stun_servers: config.stun_servers.clone(),
            listener,
            client_punch,
            accept_task: Mutex::new(None),
        }
    }

    /// Switches `Channel::Media` to use the provided `QuicDirectMedia`.
    pub async fn upgrade_media(&self, direct: QuicDirectMedia) {
        let _guard = self.state.upgrade_lock.lock().await;
        self.state.install_direct(direct).await;
    }

    /// Returns `true` if direct LAN Media is currently active.
    pub fn is_lan_direct_active(&self) -> bool {
        self.state.lan_active.load(Ordering::Acquire)
    }

    async fn teardown_direct_without_reopen(&self) {
        let _guard = self.state.upgrade_lock.lock().await;
        self.state.clear_direct().await;
    }

    /// Tears down direct LAN/P2P Media and guarantees inner relay `Channel::Media` is open so
    /// subsequent relay traffic never fails with `MediaNotOpen`.
    pub async fn revert_to_relay_media(&self) {
        let _reopen = self.state.media_reopen_lock.lock().await;
        let _reopening_guard = MediaReopeningGuard::enter(&self.state);
        self.teardown_direct_without_reopen().await;
        let mut notify_rx = self.state.media_notify_tx.subscribe();
        if self.state.transport_closed.load(Ordering::Acquire)
            || self.state.media_closing.load(Ordering::Acquire)
            || self.inner.is_media_open()
        {
            return;
        }
        let outcome = tokio::select! {
            biased;
            _ = async {
                loop {
                    if self.state.transport_closed.load(Ordering::Acquire)
                        || self.state.media_closing.load(Ordering::Acquire)
                    {
                        return;
                    }
                    if notify_rx.changed().await.is_err() {
                        return;
                    }
                }
            } => None,
            res = tokio::time::timeout(Duration::from_secs(3), self.inner.open_media()) => Some(res),
        };
        match outcome {
            Some(Ok(Ok(()))) => {
                tracing::info!("transparently reopened inner relay Media after P2P fallback");
            }
            Some(Ok(Err(err))) => {
                tracing::warn!(error = %err, "failed to reopen inner relay Media on fallback");
            }
            Some(Err(_)) => {
                tracing::warn!("timed out reopening inner relay Media on fallback");
            }
            None => {
                tracing::debug!("aborted relay Media reopen due to close/media_closing");
            }
        }
    }

    /// Returns a reference to the bound [`LanDirectListener`], if any.
    pub fn listener(&self) -> Option<&Arc<LanDirectListener>> {
        self.listener.as_ref()
    }

    /// Returns `true` if a pre-bound client punch IPv4 UDP socket is currently held.
    pub async fn has_client_punch_v4_socket(&self) -> bool {
        match self.client_punch {
            Some(ref punch) => punch.has_v4_socket(),
            None => false,
        }
    }

    /// Returns `(v4_port, v6_port)` currently bound by `client_punch` (primarily for diagnostics/tests).
    pub fn client_punch_ports(&self) -> (Option<u16>, Option<u16>) {
        match self.client_punch {
            Some(ref punch) => (punch.v4_port(), punch.v6_port()),
            None => (None, None),
        }
    }

    /// Overrides the STUN server list used for P2P discovery (primarily for deterministic tests).
    pub fn set_stun_servers(&mut self, servers: Vec<String>) {
        self.stun_servers = servers;
    }
}

#[async_trait]
impl Transport for LanTransport {
    fn kind(&self) -> TransportKind {
        if self.is_lan_direct_active() {
            match self.inner.kind() {
                TransportKind::Quic
                | TransportKind::QuicLanDirect
                | TransportKind::TcpRelay
                | TransportKind::TcpLanDirect => TransportKind::QuicLanDirect,
                TransportKind::NoiseUdp | TransportKind::NoiseUdpLanDirect => {
                    TransportKind::NoiseUdpLanDirect
                }
                TransportKind::Wss | TransportKind::WssLanDirect => TransportKind::WssLanDirect,
                TransportKind::Mock => TransportKind::QuicLanDirect,
            }
        } else {
            self.inner.kind()
        }
    }

    fn conn_id(&self) -> u64 {
        self.inner.conn_id()
    }

    fn initial_control_status(&self) -> RelayStatus {
        self.inner.initial_control_status()
    }

    fn initial_peer_conn_id(&self) -> Option<u64> {
        self.inner.initial_peer_conn_id()
    }

    fn set_media_conn_id(&self, conn_id: u64) {
        self.inner.set_media_conn_id(conn_id);
    }

    fn is_media_open(&self) -> bool {
        self.is_lan_direct_active() || self.inner.is_media_open()
    }

    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
        let maybe_direct = self.state.direct_media.read().await.clone();
        if channel == Channel::Media {
            if let Some(direct) = maybe_direct {
                match direct.send(record).await {
                    Ok(metrics) => return Ok(metrics),
                    Err(err) => {
                        self.revert_to_relay_media().await;
                        if self.inner.is_media_open() {
                            return self.inner.send(Channel::Media, record).await;
                        }
                        return Err(err);
                    }
                }
            }
            if self.state.media_reopening.load(Ordering::Acquire) {
                let _wait_reopen = self.state.media_reopen_lock.lock().await;
            }
        } else if let Some(direct) = maybe_direct {
            if direct.can_send_control() {
                match direct.send_control(record).await {
                    Ok(metrics) => return Ok(metrics),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "direct LAN Control send failed; resending over relay Control before async Media revert"
                        );
                        // Resend urgent Control immediately over relay before awaiting up to 3s
                        // of Media reopen inside `revert_to_relay_media()`.
                        let relay_res = if !self.state.transport_closed.load(Ordering::Acquire) {
                            Some(self.inner.send(Channel::Control, record).await)
                        } else {
                            None
                        };
                        self.revert_to_relay_media().await;
                        if let Some(res) = relay_res {
                            return res;
                        }
                        return Err(err);
                    }
                }
            }
        }
        self.inner.send(channel, record).await
    }

    async fn send_media_unreliable(
        &self,
        record: &[u8],
        high_redundancy: bool,
    ) -> Result<SendMetrics, TransportError> {
        let maybe_direct = self.state.direct_media.read().await.clone();
        if let Some(direct) = maybe_direct {
            match direct.send_unreliable(record, high_redundancy).await {
                Ok(metrics) => return Ok(metrics),
                Err(err) => {
                    self.revert_to_relay_media().await;
                    if self.inner.is_media_open() {
                        return self.inner.send_media_unreliable(record, high_redundancy).await;
                    }
                    return Err(err);
                }
            }
        }
        if self.state.media_reopening.load(Ordering::Acquire) {
            let _wait_reopen = self.state.media_reopen_lock.lock().await;
        }
        self.inner.send_media_unreliable(record, high_redundancy).await
    }

    fn notify_media_packet_loss(&self) {
        self.inner.notify_media_packet_loss();
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        let mut notify_rx = self.state.media_notify_tx.subscribe();
        if channel == Channel::Media {
            let mut inner_media_dead = false;
            loop {
                let maybe_direct = self.state.direct_media.read().await.clone();
                if let Some(direct) = maybe_direct {
                    let drain_inner = !inner_media_dead && self.inner.is_media_open();
                    tokio::select! {
                        biased;
                        res = notify_rx.changed() => {
                            if res.is_err() {
                                return Err(TransportError::Closed);
                            }
                            continue;
                        }
                        r = direct.recv() => {
                            match r {
                                Ok(msg) => return Ok(msg),
                                Err(err) => {
                                    self.revert_to_relay_media().await;
                                    if self.inner.is_media_open() {
                                        continue;
                                    }
                                    return Err(err);
                                }
                            }
                        }
                        r = self.inner.recv(Channel::Media), if drain_inner => {
                            match r {
                                // Drain & discard stale pre-upgrade relay media records while direct
                                // LAN QUIC is active so they cannot stall socket buffers or trigger
                                // `ReplayNonce` on a future LAN -> relay fallback.
                                Ok(_) => continue,
                                Err(_) => {
                                    inner_media_dead = true;
                                    continue;
                                }
                            }
                        }
                    }
                } else {
                    if self.state.media_reopening.load(Ordering::Acquire)
                        && !self.state.transport_closed.load(Ordering::Acquire)
                        && !self.state.media_closing.load(Ordering::Acquire)
                    {
                        if notify_rx.changed().await.is_err() {
                            return Err(TransportError::Closed);
                        }
                        continue;
                    }
                    tokio::select! {
                        biased;
                        res = notify_rx.changed() => {
                            if res.is_err() {
                                return Err(TransportError::Closed);
                            }
                            continue;
                        }
                        r = self.inner.recv(Channel::Media) => return r,
                    }
                }
            }
        }

        let mut inner_ctrl_dead = false;
        loop {
            let maybe_direct = self.state.direct_media.read().await.clone();
            if let Some(direct) = maybe_direct.filter(|d| d.has_control()) {
                tokio::select! {
                    biased;
                    res = notify_rx.changed() => {
                        if res.is_err() {
                            return Err(TransportError::Closed);
                        }
                        continue;
                    }
                    r = direct.recv_control() => {
                        match r {
                            Ok(msg) => {
                                direct.mark_control_rx_committed();
                                return Ok(msg);
                            }
                            Err(err) => {
                                if !direct.is_control_rx_committed() && !inner_ctrl_dead {
                                    // Peer never committed direct Control (e.g. timed out waiting
                                    // for `COK!`); stay cleanly on relay Control while preserving
                                    // direct LAN Media.
                                    direct.disable_control();
                                    continue;
                                }
                                self.revert_to_relay_media().await;
                                if !inner_ctrl_dead
                                    && !self.state.transport_closed.load(Ordering::Acquire)
                                {
                                    tracing::warn!(
                                        error = %err,
                                        "direct LAN Control recv failed; falling back seamlessly to relay Control"
                                    );
                                    continue;
                                }
                                return Err(err);
                            }
                        }
                    }
                    r = self.inner.recv(Channel::Control), if !inner_ctrl_dead => {
                        match r {
                            Ok(msg @ TransportMessage::RelayNotice(_)) => return Ok(msg),
                            Ok(msg @ TransportMessage::WireRecord(_)) => {
                                // Forward late-arriving in-flight pre-upgrade relay Control frames
                                // (e.g. MouseButton(UP) / KeyEvent(UP) racing behind 1ms LAN
                                // RequestIdr) so the session's sliding-window ReplayGuard delivers
                                // unseen input releases instead of silently dropping them.
                                return Ok(msg);
                            }
                            Err(_) => {
                                inner_ctrl_dead = true;
                                continue;
                            }
                        }
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    res = notify_rx.changed() => {
                        if res.is_err() {
                            return Err(TransportError::Closed);
                        }
                        continue;
                    }
                    r = self.inner.recv(Channel::Control) => return r,
                }
            }
        }
    }

    async fn open_media(&self) -> Result<(), TransportError> {
        self.state.media_closing.store(false, Ordering::Release);
        self.inner.open_media().await?;
        if let Some(listener) = &self.listener {
            let mut task_guard = self.accept_task.lock().await;
            if let Some(prev) = task_guard.take() {
                prev.abort();
            }
            let st = Arc::clone(&self.state);
            let lst = Arc::clone(listener);
            let allow_ctrl = self.upgrade_cfg.upgrade_control;
            *task_guard = Some(tokio::spawn(async move {
                loop {
                    if st.transport_closed.load(Ordering::Acquire) {
                        break;
                    }
                    match lst.accept_direct_with_options(allow_ctrl).await {
                        Ok(direct) => {
                            let _guard = st.upgrade_lock.lock().await;
                            if st.transport_closed.load(Ordering::Acquire) {
                                direct.close().await;
                                break;
                            }
                            if !st.lan_active.load(Ordering::Acquire) {
                                tracing::info!(
                                    direct_control = direct.has_control(),
                                    "Host accepted direct LAN QUIC connection"
                                );
                                st.install_direct(direct).await;
                            } else {
                                direct.close().await;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }));
        }
        Ok(())
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        self.state.media_closing.store(true, Ordering::Release);
        self.state
            .media_notify_tx
            .send_modify(|v| *v = v.wrapping_add(1));
        self.state.cancel_in_flight_upgrades();
        if let Some(task) = self.accept_task.lock().await.take() {
            task.abort();
        }
        self.teardown_direct_without_reopen().await;
        let _reopen = self.state.media_reopen_lock.lock().await;
        self.inner.close_media().await
    }

    fn stall_metrics(&self, channel: Channel) -> StallMetrics {
        if self.is_lan_direct_active() {
            if let Ok(guard) = self.state.direct_media.try_read() {
                if let Some(direct) = guard.as_ref() {
                    if channel == Channel::Media {
                        return direct.stall_metrics();
                    }
                    if direct.has_control() {
                        return direct.ctrl_stall_metrics();
                    }
                }
            }
        }
        self.inner.stall_metrics(channel)
    }

    fn take_media_peak_stall_ms(&self) -> u64 {
        if self.is_lan_direct_active() {
            if let Ok(guard) = self.state.direct_media.try_read() {
                if let Some(direct) = guard.as_ref() {
                    return direct.take_peak_stall_ms();
                }
            }
        }
        self.inner.take_media_peak_stall_ms()
    }

    fn direct_path_kind(&self) -> DirectPathKind {
        if !self.is_lan_direct_active() {
            return DirectPathKind::None;
        }
        if let Ok(guard) = self.state.direct_media.try_read() {
            if let Some(direct) = guard.as_ref() {
                return direct.direct_path_kind();
            }
        }
        DirectPathKind::None
    }

    fn direct_control_active(&self) -> bool {
        if !self.is_lan_direct_active() {
            return false;
        }
        if let Ok(guard) = self.state.direct_media.try_read() {
            if let Some(direct) = guard.as_ref() {
                return direct.has_control();
            }
        }
        false
    }

    async fn revert_direct_to_relay(&self) {
        self.state.cancel_in_flight_upgrades();
        self.revert_to_relay_media().await;
    }

    async fn try_lan_upgrade(
        &self,
        candidates: LanCandidates,
    ) -> Result<Option<TransportKind>, TransportError> {
        self.try_lan_upgrade_with_relay_rtt(candidates, None).await
    }

    async fn try_lan_upgrade_with_relay_rtt(
        &self,
        candidates: LanCandidates,
        relay_ewma_rtt_ms: Option<u32>,
    ) -> Result<Option<TransportKind>, TransportError> {
        if self.state.transport_closed.load(Ordering::Acquire) {
            return Ok(None);
        }
        if self.is_lan_direct_active() {
            return Ok(Some(self.kind()));
        }

        // Let Phase-2 WAN/STUN `LanCandidates` immediately supersede an in-flight Phase-1
        // LAN-only Host hole-punch instead of waiting 1000ms for `upgrade_attempt_lock`.
        if self.listener.is_some()
            && !self.is_lan_direct_active()
            && candidates
                .addrs
                .iter()
                .filter_map(|raw| raw.parse::<SocketAddr>().ok())
                .any(|sa| path_tier(sa.ip()) > 0)
        {
            self.state.cancel_in_flight_upgrades();
        }

        let epoch = self.state.upgrade_epoch.load(Ordering::Acquire);
        let mut cancel_rx = self.state.upgrade_cancel_tx.subscribe();

        let _attempt_guard = tokio::select! {
            biased;
            _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => return Ok(None),
            g = self.state.upgrade_attempt_lock.lock() => g,
        };

        if self.state.transport_closed.load(Ordering::Acquire)
            || self.state.upgrade_epoch.load(Ordering::Acquire) != epoch
        {
            return Ok(None);
        }
        if self.is_lan_direct_active() {
            return Ok(Some(self.kind()));
        }

        // If we are the Host listener (`self.listener.is_some()`), immediately send timed UDP
        // hole-punching bursts (`[0, 60, 140, 250, 400, 650, 1000] ms`, stopping immediately once
        // direct QUIC connects or cancelled) toward the client's advertised addresses.
        let peer_cert_pin = extract_cert_pin(&candidates.addrs);
        if let Some(ref listener) = self.listener {
            listener
                .punch_candidates_inner(
                    &candidates.addrs,
                    candidates.probe_token,
                    Some((
                        &self.state.lan_active,
                        &self.state.media_notify_tx,
                        &mut cancel_rx,
                        epoch,
                    )),
                )
                .await;
            if peer_cert_pin.is_none() && self.upgrade_cfg.tls_sha256.is_none() {
                return Ok(None);
            }
        }

        let effective_tls_sha256 = self.upgrade_cfg.tls_sha256.or(peer_cert_pin);
        let now = Instant::now();
        let filtered_targets: Vec<SocketAddr> = candidates
            .addrs
            .iter()
            .filter_map(|raw| raw.parse::<SocketAddr>().ok())
            .filter(|sa| {
                !is_fakeip_or_tun_ip(sa.ip())
                    && !self
                        .state
                        .is_candidate_cooled_down(sa, effective_tls_sha256, now)
            })
            .take(MAX_LAN_ADDRS)
            .collect();
        if filtered_targets.is_empty() {
            return Ok(None);
        }

        let lan_rtt_limit = self
            .upgrade_cfg
            .rtt_threshold
            .max(Duration::from_millis(MIN_LAN_ACCEPT_RTT_MS));
        let wan_rtt_limit = compute_wan_p2p_rtt_limit(relay_ewma_rtt_ms);

        let ranked_hits: Vec<LanProbeHit> = if let Some(ref punch) = self.client_punch {
            tokio::select! {
                biased;
                _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => return Ok(None),
                r = probe_ranked_on_demux(
                    punch.v4.as_ref().map(|e| &*e.demux),
                    punch.v6.as_ref().map(|e| &*e.demux),
                    filtered_targets,
                    candidates.probe_token,
                    self.upgrade_cfg.probe_timeout,
                    lan_rtt_limit,
                    wan_rtt_limit,
                ) => r?,
            }
        } else {
            let filtered_strs: Vec<String> = filtered_targets
                .iter()
                .map(|sa| sa.to_string())
                .collect();
            let has_lan = filtered_targets.iter().any(|sa| path_tier(sa.ip()) == 0);
            let probe_limit = if has_lan {
                lan_rtt_limit
            } else {
                wan_rtt_limit
            };
            tokio::select! {
                biased;
                _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => return Ok(None),
                r = LanProber::probe_candidates(
                    &filtered_strs,
                    candidates.probe_token,
                    self.upgrade_cfg.probe_timeout,
                    probe_limit,
                ) => r?.into_iter().collect(),
            }
        };

        if ranked_hits.is_empty() {
            return Ok(None);
        }

        const MAX_DIAL_CANDIDATES: usize = 3;
        let dial_candidates: Vec<LanProbeHit> =
            ranked_hits.into_iter().take(MAX_DIAL_CANDIDATES).collect();
        let per_dial_timeout = if dial_candidates.len() == 1 {
            LAN_DIRECT_CONNECT_TIMEOUT
        } else {
            Duration::from_millis(1_200)
        };

        for hit in dial_candidates {
            if self.state.transport_closed.load(Ordering::Acquire)
                || self.state.upgrade_epoch.load(Ordering::Acquire) != epoch
            {
                return Ok(None);
            }
            if self.is_lan_direct_active() {
                return Ok(Some(self.kind()));
            }

            let server_name = self
                .upgrade_cfg
                .server_name
                .clone()
                .unwrap_or_else(|| hit.peer_addr.ip().to_string());

            let connect_res = tokio::select! {
                biased;
                _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => return Ok(None),
                r = async {
                    if let Some(ref punch) = self.client_punch {
                        let ep = if hit.peer_addr.is_ipv6() {
                            punch.v6.as_ref().map(|e| &e.endpoint)
                        } else {
                            punch.v4.as_ref().map(|e| &e.endpoint)
                        };
                        match ep {
                            Some(persistent_ep) => {
                                QuicDirectMedia::connect_on_existing_endpoint(
                                    persistent_ep,
                                    hit.peer_addr,
                                    &server_name,
                                    effective_tls_sha256,
                                    self.upgrade_cfg.allow_insecure_local,
                                    self.upgrade_cfg.allow_private_self_signed,
                                    per_dial_timeout,
                                )
                                .await
                            }
                            None => Err(TransportError::Quic("no matching client punch endpoint".into())),
                        }
                    } else {
                        QuicDirectMedia::connect_with_socket(
                            None,
                            hit.peer_addr,
                            &server_name,
                            effective_tls_sha256,
                            self.upgrade_cfg.allow_insecure_local,
                            self.upgrade_cfg.allow_private_self_signed,
                        )
                        .await
                    }
                } => r,
            };

            let direct = match connect_res {
                Ok(d) => d,
                Err(err) => {
                    tracing::debug!(peer = %hit.peer_addr, error = %err, "Direct P2P/LAN QUIC dial declined; trying next candidate if any");
                    self.state
                        .record_candidate_failure(hit.peer_addr, effective_tls_sha256);
                    continue;
                }
            };

            let send_res = tokio::select! {
                biased;
                _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => {
                    direct.close().await;
                    return Ok(None);
                }
                r = tokio::time::timeout(LAN_DIRECT_TOKEN_SEND_TIMEOUT, direct.send(&candidates.probe_token)) => r,
            };
            match send_res {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::debug!(peer = %hit.peer_addr, error = %err, "LAN direct token send failed");
                    direct.close().await;
                    self.state
                        .record_candidate_failure(hit.peer_addr, effective_tls_sha256);
                    continue;
                }
                Err(_) => {
                    tracing::debug!(peer = %hit.peer_addr, "LAN direct token send timed out");
                    direct.close().await;
                    self.state
                        .record_candidate_failure(hit.peer_addr, effective_tls_sha256);
                    continue;
                }
            }

            if self.upgrade_cfg.upgrade_control {
                let upgraded_ctrl = tokio::select! {
                    biased;
                    _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => {
                        direct.close().await;
                        return Ok(None);
                    }
                    ok = direct.upgrade_control_client(&candidates.probe_token) => ok,
                };
                tracing::info!(
                    peer = %hit.peer_addr,
                    path = ?direct.direct_path_kind(),
                    probe_rtt_ms = hit.rtt.as_millis(),
                    direct_control = upgraded_ctrl,
                    "Direct P2P/LAN QUIC upgrade established"
                );
            }

            let _install_guard = self.state.upgrade_lock.lock().await;
            if self.state.transport_closed.load(Ordering::Acquire)
                || self.state.upgrade_epoch.load(Ordering::Acquire) != epoch
            {
                drop(_install_guard);
                direct.close().await;
                return Ok(None);
            }
            if self.is_lan_direct_active() {
                drop(_install_guard);
                direct.close().await;
                return Ok(Some(self.kind()));
            }

            self.state.record_candidate_success(&hit.peer_addr);
            self.state.install_direct(direct).await;
            return Ok(Some(self.kind()));
        }

        Ok(None)
    }

    fn local_lan_candidates(&self) -> Option<LanCandidates> {
        self.listener
            .as_ref()
            .map(|l| l.candidates_lan_fast())
            .or_else(|| self.upgrade_cfg.local_candidates.clone())
            .or_else(|| {
                self.client_punch
                    .as_ref()
                    .map(|p| p.candidates())
                    .filter(|c| !c.addrs.is_empty())
            })
            .or_else(|| self.inner.local_lan_candidates())
    }

    async fn discover_local_lan_candidates(&self) -> Option<LanCandidates> {
        let quic_addr = self.upgrade_cfg.relay_quic_addr.as_deref();
        if let Some(ref listener) = self.listener {
            listener
                .discover_p2p_stun(quic_addr, &self.stun_servers, DEFAULT_STUN_TIMEOUT)
                .await;
        } else if let Some(ref punch) = self.client_punch {
            punch
                .discover_stun(quic_addr, &self.stun_servers, DEFAULT_STUN_TIMEOUT)
                .await;
        }
        self.listener
            .as_ref()
            .map(|l| l.candidates_with_p2p())
            .or_else(|| self.upgrade_cfg.local_candidates.clone())
            .or_else(|| {
                self.client_punch
                    .as_ref()
                    .map(|p| p.candidates())
                    .filter(|c| !c.addrs.is_empty())
            })
            .or_else(|| self.inner.local_lan_candidates())
    }

    async fn wait_kind_change(&self, current: TransportKind) -> TransportKind {
        let mut notify_rx = self.state.media_notify_tx.subscribe();
        loop {
            let now = self.kind();
            if now != current {
                return now;
            }
            if notify_rx.changed().await.is_err() {
                return self.kind();
            }
        }
    }

    async fn send_keepalive(&self) -> Result<(), TransportError> {
        self.inner.send_keepalive().await
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.state.transport_closed.store(true, Ordering::Release);
        self.state.media_closing.store(true, Ordering::Release);
        self.state
            .media_notify_tx
            .send_modify(|v| *v = v.wrapping_add(1));
        self.state.cancel_in_flight_upgrades();
        if let Some(task) = self.accept_task.lock().await.take() {
            task.abort();
        }
        self.teardown_direct_without_reopen().await;
        let _reopen = self.state.media_reopen_lock.lock().await;
        if let Some(listener) = &self.listener {
            listener.close();
        }
        if let Some(punch) = &self.client_punch {
            punch.close();
        }
        self.inner.close().await
    }
}

impl Drop for LanTransport {
    fn drop(&mut self) {
        self.state.transport_closed.store(true, Ordering::Release);
        self.state.cancel_in_flight_upgrades();
        if let Ok(mut guard) = self.accept_task.try_lock() {
            if let Some(task) = guard.take() {
                task.abort();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teredo_6to4_exclusion_and_p2p_candidate_budgeting() {
        assert!(!is_global_unicast_ipv6("2001:0:4136:e378:8000:63bf:3fff:fdd2".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("2002:cb00:7101::1".parse().unwrap()));
        assert!(is_global_unicast_ipv6("2409:8a00:100::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fd00::1".parse().unwrap()));

        assert_eq!(
            classify_direct_path_kind("192.168.1.10".parse().unwrap()),
            DirectPathKind::LanDirect
        );
        assert_eq!(
            classify_direct_path_kind("fd12:3456::1".parse().unwrap()),
            DirectPathKind::LanDirect
        );
        assert_eq!(
            classify_direct_path_kind("2409:8a00::1".parse().unwrap()),
            DirectPathKind::P2pIpv6
        );
        assert_eq!(
            classify_direct_path_kind("203.0.113.5".parse().unwrap()),
            DirectPathKind::P2pIpv4
        );
        assert_eq!(
            classify_direct_path_kind("::ffff:203.0.113.5".parse().unwrap()),
            DirectPathKind::P2pIpv4
        );

        assert_eq!(compute_wan_p2p_rtt_limit(None), Duration::from_millis(250));
        assert_eq!(compute_wan_p2p_rtt_limit(Some(40)), Duration::from_millis(60));
        assert_eq!(compute_wan_p2p_rtt_limit(Some(100)), Duration::from_millis(92));
        assert_eq!(compute_wan_p2p_rtt_limit(Some(400)), Duration::from_millis(250));

        let v4_ips: Vec<IpAddr> = vec![
            "192.168.1.10".parse().unwrap(),
            "192.168.2.10".parse().unwrap(),
            "10.0.0.10".parse().unwrap(),
            "172.16.0.10".parse().unwrap(),
            "127.0.0.1".parse().unwrap(),
        ];
        let v6_ips: Vec<IpAddr> = vec![
            "2001:0::1".parse().unwrap(),          // Teredo -> excluded
            "2002:c000:0201::1".parse().unwrap(),  // 6to4 -> excluded
            "2409:8a00::1".parse().unwrap(),
            "2409:8a00::2".parse().unwrap(),
            "2409:8a00::3".parse().unwrap(),
            "2409:8a00::4".parse().unwrap(),       // 4th global v6 -> capped at 3
            "fd00::1".parse().unwrap(),
            "fd00::2".parse().unwrap(),
            "fd00::3".parse().unwrap(),            // ULA+lo capped at 2
        ];
        let stun_v4 = StunDiscovery {
            mapped_addr: Some("203.0.113.9:40000".parse().unwrap()),
            nat_type: NatType::Symmetric,
            port_delta: Some(2),
        };
        let stun_v6 = StunDiscovery {
            mapped_addr: Some("[240e:100::5]:41000".parse().unwrap()),
            nat_type: NatType::Cone,
            port_delta: Some(0),
        };
        let packed = pack_p2p_candidates(
            v4_ips,
            5000,
            v6_ips,
            Some(5001),
            true,
            &stun_v4,
            &stun_v6,
            7,
            Some([0xAA; 32]),
        );

        assert!(packed.len() <= MAX_LAN_ADDRS);
        assert!(packed.iter().all(|s| s.len() <= MAX_LAN_ADDR_LEN));
        assert!(!packed.iter().any(|s| s.contains("2001:0::1") || s.contains("2002:")));
        assert!(packed.iter().any(|s| s == "203.0.113.9:40000"));
        assert!(packed.iter().any(|s| s == "203.0.113.9:40002"));
        assert!(packed.iter().any(|s| s == "[240e:100::5]:41000"));
        assert!(packed.iter().any(|s| s == "nat:v4=sym;v6=cone;gen=7"));
        assert!(packed.iter().any(|s| s.starts_with(CERT_PIN_PREFIX)));

        // Predicted symmetric port is omitted when |delta| > 4
        let huge_delta = StunDiscovery {
            mapped_addr: Some("203.0.113.9:40000".parse().unwrap()),
            nat_type: NatType::Symmetric,
            port_delta: Some(10),
        };
        assert!(predicted_symmetric_addr(&huge_delta).is_none());
    }

    #[test]
    fn ranked_probe_state_prioritizes_ipv6_over_ipv4_and_lan_over_wan() {
        let lan: SocketAddr = "192.168.1.20:5000".parse().unwrap();
        let v6: SocketAddr = "[2409:8a00::20]:5001".parse().unwrap();
        let v4: SocketAddr = "203.0.113.20:5002".parse().unwrap();
        let token = [0x42u8; 16];

        let mut st = RankedProbeState::new(
            vec![lan, v6, v4],
            Duration::from_millis(45),
            Duration::from_millis(250),
        );
        let dl = Instant::now() + Duration::from_secs(2);
        let pkt = st.build_burst(token).unwrap();
        let probe = decode_cleartext_for(&pkt, Channel::Control, true, false).unwrap();
        let FramePayload::LanProbe(p) = probe.payload else {
            panic!("expected LanProbe");
        };
        let ack_frame = Frame::new(
            0,
            0,
            FramePayload::LanProbeAck(LanProbeAck {
                probe_nonce: p.probe_nonce,
                probe_token: token,
            }),
        )
        .unwrap();
        let ack_wire = encode_cleartext(&ack_frame).unwrap();

        // WAN IPv4 answers (needs 2 samples -> followup then median <= 250ms schedules 80ms LAN tiebreak).
        assert!(matches!(st.on_ack(&ack_wire, v4, &token, dl), AckOutcome::SendFollowup(a) if a == v4));
        assert!(matches!(st.on_ack(&ack_wire, v4, &token, dl), AckOutcome::Continue));
        assert!(st.commit_deadline.is_some());

        // Global IPv6 answers next.
        assert!(matches!(st.on_ack(&ack_wire, v6, &token, dl), AckOutcome::SendFollowup(a) if a == v6));
        assert!(matches!(st.on_ack(&ack_wire, v6, &token, dl), AckOutcome::Continue));

        // LAN answers last -> immediately commits ranked hits `[lan, v6, v4]`.
        assert!(matches!(st.on_ack(&ack_wire, lan, &token, dl), AckOutcome::CommitNow));
        let hits: Vec<SocketAddr> = st.finalize_hits().into_iter().map(|h| h.peer_addr).collect();
        assert_eq!(hits, vec![lan, v6, v4]);
    }

    #[test]
    fn demux_passes_greased_quic_packets_and_preserves_newer_sink_guard() {
        #[derive(Debug)]
        struct DummyPoller;
        impl UdpPoller for DummyPoller {
            fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        #[derive(Debug)]
        struct QueueMockSocket {
            inbound: std::sync::Mutex<VecDeque<(SocketAddr, Vec<u8>)>>,
        }

        impl AsyncUdpSocket for QueueMockSocket {
            fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
                Box::pin(DummyPoller)
            }
            fn try_send(&self, _transmit: &Transmit) -> io::Result<()> {
                Ok(())
            }
            fn poll_recv(
                &self,
                _cx: &mut Context,
                bufs: &mut [IoSliceMut<'_>],
                meta: &mut [RecvMeta],
            ) -> Poll<io::Result<usize>> {
                let mut q = self.inbound.lock().unwrap();
                let mut n = 0usize;
                while n < bufs.len() {
                    let Some((addr, pkt)) = q.pop_front() else {
                        break;
                    };
                    let len = pkt.len().min(bufs[n].len());
                    bufs[n][..len].copy_from_slice(&pkt[..len]);
                    meta[n] = RecvMeta {
                        addr,
                        len,
                        stride: len,
                        ..Default::default()
                    };
                    n += 1;
                }
                if n == 0 {
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(n))
                }
            }
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok("127.0.0.1:50000".parse().unwrap())
            }
        }

        let _ep_cfg = mux_endpoint_config();
        let token = [0x33u8; 16];
        let peer: SocketAddr = "192.0.2.10:40000".parse().unwrap();

        // 1. P1-1: 1200-byte greased QUIC packet starting with `[0x00, FrameType::LanProbe]` or
        //    `[0x00, FrameType::LanProbeAck]`, AND short malformed probe bytes MUST pass straight
        //    to Quinn (`poll_recv` returns them), never blindly swallowed!
        let mut fake_greased_probe = vec![0xABu8; 1200];
        fake_greased_probe[0] = EnvelopeKind::CleartextHandshake as u8;
        fake_greased_probe[1] = FrameType::LanProbe as u8;

        let mut fake_greased_ack = vec![0xCDu8; 1200];
        fake_greased_ack[0] = EnvelopeKind::CleartextHandshake as u8;
        fake_greased_ack[1] = FrameType::LanProbeAck as u8;

        let short_malformed = vec![
            EnvelopeKind::CleartextHandshake as u8,
            FrameType::LanProbe as u8,
            0x01,
            0x02,
        ];

        let valid_probe = encode_cleartext(
            &Frame::new(
                0,
                0,
                FramePayload::LanProbe(LanProbe {
                    probe_nonce: 99,
                    probe_token: token,
                }),
            )
            .unwrap(),
        )
        .unwrap();

        let mock = Arc::new(QueueMockSocket {
            inbound: std::sync::Mutex::new(VecDeque::from([
                (peer, valid_probe),
                (peer, fake_greased_probe.clone()),
                (peer, fake_greased_ack.clone()),
                (peer, short_malformed.clone()),
            ])),
        });
        let demux = LanProbeDemuxSocket::new(mock, token);

        let mut b0 = [0u8; 1500];
        let mut b1 = [0u8; 1500];
        let mut b2 = [0u8; 1500];
        let mut b3 = [0u8; 1500];
        let mut bufs = [
            IoSliceMut::new(&mut b0),
            IoSliceMut::new(&mut b1),
            IoSliceMut::new(&mut b2),
            IoSliceMut::new(&mut b3),
        ];
        let mut metas = [RecvMeta::default(); 4];
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        let Poll::Ready(Ok(cnt)) = demux.poll_recv(&mut cx, &mut bufs, &mut metas) else {
            panic!("expected ready packets");
        };
        assert_eq!(cnt, 3, "valid_probe intercepted, all 3 non-probe packets passed through");
        assert_eq!(&bufs[0][..metas[0].len], fake_greased_probe.as_slice());
        assert_eq!(&bufs[1][..metas[1].len], fake_greased_ack.as_slice());
        assert_eq!(&bufs[2][..metas[2].len], short_malformed.as_slice());

        // 2. P1-5b: Installing sink #2 and then dropping guard #1 MUST NOT clear sink #2!
        let (_rx1, guard1) = demux.install_stun_sink();
        let (mut rx2, guard2) = demux.install_stun_sink();
        drop(guard1);
        LanProbeDemuxSocket::forward_to_sink(&demux.stun_sink, peer, b"still-active-stun");
        let msg = rx2
            .try_recv()
            .expect("dropping older stun sink guard MUST preserve newer sink");
        assert_eq!(msg.1, b"still-active-stun");
        drop(guard2);
        assert!(demux.stun_sink.lock().unwrap().is_none());

        let (_arx1, aguard1) = demux.install_ack_sink();
        let (mut arx2, aguard2) = demux.install_ack_sink();
        drop(aguard1);
        LanProbeDemuxSocket::forward_to_sink(&demux.ack_sink, peer, b"still-active-ack");
        let amsg = arx2
            .try_recv()
            .expect("dropping older ack sink guard MUST preserve newer sink");
        assert_eq!(amsg.1, b"still-active-ack");
        drop(aguard2);
        assert!(demux.ack_sink.lock().unwrap().is_none());
    }

    #[test]
    fn high_throughput_udp_socket_tuning_succeeds_cleanly() {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind ipv4 udp socket");
        configure_high_throughput_udp_socket(&sock);
        let sock_ref = socket2::SockRef::from(&sock);
        assert!(sock_ref.send_buffer_size().unwrap_or(0) > 0);
        assert!(sock_ref.recv_buffer_size().unwrap_or(0) > 0);
    }
}
