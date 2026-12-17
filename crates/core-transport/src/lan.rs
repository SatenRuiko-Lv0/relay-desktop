use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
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
use tokio::sync::{oneshot, watch, Mutex, RwLock};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use core_proto::frame::{MAX_LAN_ADDRS, MAX_LAN_ADDR_LEN};
use core_proto::{
    decode_cleartext_for, encode_cleartext, encode_quic_record, Channel, EnvelopeKind, Frame,
    FramePayload, FrameType, LanCandidates, LanProbe, LanProbeAck, RelayStatus, Role,
    MAX_CONTROL_WIRE_RECORD_LEN, MAX_WIRE_RECORD_LEN, RELAY_REPLY_MAGIC,
};

use crate::error::TransportError;
use crate::quic::QuicRecvState;
use crate::tls::{
    build_private_lan_rustls_client_config, build_rustls_client_config, is_local_host_str,
    is_local_ip, is_private_lan_ip, leaf_cert_sha256,
};
use crate::traits::{
    SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig, TransportKind,
    TransportMessage, TransportMode, DEFAULT_LAN_PROBE_TIMEOUT_MS, DEFAULT_LAN_RTT_THRESHOLD_MS,
    RP_QUIC_ALPN,
};

/// Private self-hosted STUN request magic multiplexed on `relay-server`'s QUIC UDP port.
/// First byte `0x00` satisfies RFC 9443 (`bits 7..6 == 00`), strictly disjoint from QUIC packets.
pub const STUN_REQ_MAGIC: [u8; 4] = [0x00, b'R', b'P', b'S'];

/// Private self-hosted STUN response magic returned by `relay-server`.
pub const STUN_RESP_MAGIC: [u8; 4] = [0x01, b'R', b'P', b'S'];

const CERT_PIN_PREFIX: &str = "sha256:";
const DEFAULT_STUN_TIMEOUT: Duration = Duration::from_millis(600);
const PUBLIC_HIT_LAN_TIEBREAK: Duration = Duration::from_millis(20);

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
        IpAddr::V6(v6) => (v6.segments()[0] & 0xe000) == 0x2000,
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
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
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
                        let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
                        let bytes = unsafe { sin6.sin6_addr.u.Byte };
                        Some((IpAddr::V6(Ipv6Addr::from(bytes)), u.OnLinkPrefixLength >= 128))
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

#[cfg(not(windows))]
fn enumerate_os_lan_ips(include_loopback: bool) -> Vec<(u8, IpAddr)> {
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
                                            (Instant::now() + PUBLIC_HIT_LAN_TIEBREAK).min(deadline);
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

#[derive(Debug)]
struct LanProbeDemuxSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    expected_token: [u8; 16],
    stun_waiter: std::sync::Mutex<Option<([u8; 8], oneshot::Sender<SocketAddr>)>>,
}

impl LanProbeDemuxSocket {
    fn new(inner: Arc<dyn AsyncUdpSocket>, expected_token: [u8; 16]) -> Self {
        Self {
            inner,
            expected_token,
            stun_waiter: std::sync::Mutex::new(None),
        }
    }

    fn send_raw(&self, payload: &[u8], dst: SocketAddr) -> io::Result<()> {
        self.inner.try_send(&Transmit {
            destination: dst,
            ecn: None,
            contents: payload,
            segment_size: None,
            src_ip: None,
        })
    }

    fn arm_stun_waiter(&self, txid: [u8; 8]) -> oneshot::Receiver<SocketAddr> {
        let (tx, rx) = oneshot::channel();
        *self.stun_waiter.lock().unwrap() = Some((txid, tx));
        rx
    }

    fn clear_stun_waiter(&self, txid: [u8; 8]) {
        let mut guard = self.stun_waiter.lock().unwrap();
        if guard.as_ref().is_some_and(|(id, _)| *id == txid) {
            *guard = None;
        }
    }

    fn try_handle_stun_response(&self, slice: &[u8]) {
        let mut guard = self.stun_waiter.lock().unwrap();
        if let Some((expected_txid, _)) = guard.as_ref() {
            if let Some(observed) = decode_stun_response(slice, *expected_txid) {
                if let Some((_, tx)) = guard.take() {
                    let _ = tx.send(observed);
                }
            }
        }
    }

    fn try_handle_probe(&self, slice: &[u8], peer_addr: SocketAddr, dst_ip: Option<IpAddr>) {
        let Ok(frame) = decode_cleartext_for(slice, Channel::Control, true, false) else {
            return;
        };
        let FramePayload::LanProbe(probe) = frame.payload else {
            return;
        };
        if !bool::from(probe.probe_token.ct_eq(&self.expected_token)) {
            return;
        }
        let Ok(ack_frame) = Frame::new(
            frame.header.seq_id,
            frame.header.timestamp_us,
            FramePayload::LanProbeAck(LanProbeAck {
                probe_nonce: probe.probe_nonce,
                probe_token: self.expected_token,
            }),
        ) else {
            return;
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
                let is_non_quic = {
                    let slice = &bufs[i][..pkt_len];
                    if slice.len() >= 19 && slice[0..4] == STUN_RESP_MAGIC {
                        self.try_handle_stun_response(slice);
                        true
                    } else if slice.len() >= 2
                        && slice[0] == EnvelopeKind::CleartextHandshake as u8
                        && slice[1] == FrameType::LanProbe as u8
                    {
                        self.try_handle_probe(slice, meta[i].addr, meta[i].dst_ip);
                        true
                    } else {
                        false
                    }
                };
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
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

fn bind_ipv6_only_udp() -> io::Result<std::net::UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_only_v6(true);
    sock.set_nonblocking(true)?;
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

async fn resolve_stun_targets(quic_addr: &str) -> (Option<SocketAddr>, Option<SocketAddr>) {
    let trimmed = quic_addr.trim();
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return if sa.is_ipv4() {
            (Some(sa), None)
        } else {
            (None, Some(sa))
        };
    }
    let Ok(addrs) = tokio::net::lookup_host(trimmed).await else {
        return (None, None);
    };
    let mut v4 = None;
    let mut v6 = None;
    for sa in addrs {
        if sa.is_ipv4() && v4.is_none() {
            v4 = Some(sa);
        } else if sa.is_ipv6() && v6.is_none() {
            v6 = Some(sa);
        }
    }
    (v4, v6)
}

async fn run_stun_on_demux(
    demux: &LanProbeDemuxSocket,
    target: SocketAddr,
    timeout: Duration,
) -> Option<SocketAddr> {
    let mut txid = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut txid);
    let req = encode_stun_request(txid);
    let mut rx = demux.arm_stun_waiter(txid);
    let _ = demux.send_raw(&req, target);

    let retry_at = Instant::now() + Duration::from_millis(180);
    let deadline = Instant::now() + timeout;
    let mut retried = false;

    loop {
        tokio::select! {
            biased;
            res = &mut rx => {
                return res.ok();
            }
            _ = tokio::time::sleep_until(retry_at), if !retried && retry_at < deadline => {
                retried = true;
                let _ = demux.send_raw(&req, target);
            }
            _ = tokio::time::sleep_until(deadline) => {
                demux.clear_stun_waiter(txid);
                return None;
            }
        }
    }
}

async fn run_stun_on_udp_socket(
    sock: &UdpSocket,
    target: SocketAddr,
    timeout: Duration,
) -> Option<SocketAddr> {
    let mut txid = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut txid);
    let req = encode_stun_request(txid);
    let _ = sock.send_to(&req, target).await;

    let retry_at = Instant::now() + Duration::from_millis(180);
    let deadline = Instant::now() + timeout;
    let mut retried = false;
    let mut buf = [0u8; 256];

    loop {
        tokio::select! {
            biased;
            res = sock.recv_from(&mut buf) => {
                match res {
                    Ok((len, _)) => {
                        if let Some(observed) = decode_stun_response(&buf[..len], txid) {
                            return Some(observed);
                        }
                    }
                    Err(e) if is_ignorable_udp_probe_error(&e) => continue,
                    Err(_) => return None,
                }
            }
            _ = tokio::time::sleep_until(retry_at), if !retried && retry_at < deadline => {
                retried = true;
                let _ = sock.send_to(&req, target).await;
            }
            _ = tokio::time::sleep_until(deadline) => {
                return None;
            }
        }
    }
}

struct SecondaryV6Listener {
    endpoint: quinn::Endpoint,
    demux: Arc<LanProbeDemuxSocket>,
    local_addr: SocketAddr,
}

/// Single-port LAN / P2P direct listener serving Mode A `LAN_PROBE`/`LAN_PROBE_ACK`,
/// self-hosted STUN reflection responses, NAT hole-punching bursts, and `QuicDirectMedia`
/// (`ALPN = b"rp-quic-v1"`, BBR congestion control) on the exact same UDP socket.
pub struct LanDirectListener {
    endpoint: quinn::Endpoint,
    demux: Arc<LanProbeDemuxSocket>,
    v6_listener: Option<SecondaryV6Listener>,
    local_addr: SocketAddr,
    extra_ips: Vec<IpAddr>,
    include_loopback: bool,
    probe_token: [u8; 16],
    cert_sha256: [u8; 32],
    stun_reflexive: RwLock<Option<SocketAddr>>,
    stun_reflexive_v6: RwLock<Option<SocketAddr>>,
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
        let mut cubic = quinn::congestion::CubicConfig::default();
        cubic.initial_window(512 * 1024);
        tcfg.congestion_controller_factory(Arc::new(cubic));
        tcfg.keep_alive_interval(Some(Duration::from_secs(3)));
        if let Ok(idle) = Duration::from_secs(12).try_into() {
            tcfg.max_idle_timeout(Some(idle));
        }
        server_cfg.transport_config(Arc::new(tcfg));

        let std_sock = std::net::UdpSocket::bind(bind_addr)?;
        let local_addr = std_sock.local_addr()?;

        let mut probe_token = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut probe_token);

        let runtime = quinn::default_runtime()
            .ok_or_else(|| TransportError::Quic("no active tokio runtime for LanDirectListener".into()))?;
        let wrapped = runtime.wrap_udp_socket(std_sock)?;
        let demux = Arc::new(LanProbeDemuxSocket::new(wrapped, probe_token));
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(server_cfg.clone()),
            Arc::clone(&demux) as Arc<dyn AsyncUdpSocket>,
            Arc::clone(&runtime),
        )?;

        // When binding wildcard IPv4 (`0.0.0.0:0`), best-effort also open a companion IPv6-only
        // listener (`[::]:0`) sharing the exact same cert + probe_token so native IPv6 WAN direct
        // connections succeed with zero extra configuration.
        let v6_listener = if bind_addr == SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0) {
            bind_ipv6_only_udp().ok().and_then(|v6_std| {
                let v6_local = v6_std.local_addr().ok()?;
                let v6_wrapped = runtime.wrap_udp_socket(v6_std).ok()?;
                let v6_demux = Arc::new(LanProbeDemuxSocket::new(v6_wrapped, probe_token));
                let v6_ep = quinn::Endpoint::new_with_abstract_socket(
                    quinn::EndpointConfig::default(),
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
            stun_reflexive: RwLock::new(None),
            stun_reflexive_v6: RwLock::new(None),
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

    /// Queries the self-hosted `relay-server` STUN reflector from THIS exact listening UDP socket
    /// to discover the NAT-mapped public `IP:Port` for WAN UDP hole punching.
    pub async fn discover_stun(&self, quic_addr: &str, timeout: Duration) -> Option<SocketAddr> {
        let (v4_target, v6_target) = resolve_stun_targets(quic_addr).await;
        let primary_obs = if let Some(target) = match self.local_addr {
            SocketAddr::V4(_) => v4_target,
            SocketAddr::V6(_) => v6_target,
        } {
            run_stun_on_demux(&self.demux, target, timeout).await
        } else {
            None
        };
        if let Some(obs) = primary_obs {
            if is_usable_lan_ip(obs.ip(), self.include_loopback) {
                *self.stun_reflexive.write().await = Some(obs);
            }
        }
        if let (Some(v6), Some(target)) = (&self.v6_listener, v6_target) {
            if let Some(obs6) = run_stun_on_demux(&v6.demux, target, timeout).await {
                if is_usable_lan_ip(obs6.ip(), self.include_loopback) {
                    *self.stun_reflexive_v6.write().await = Some(obs6);
                }
            }
        }
        primary_obs
    }

    /// Sends timed Mode A `LanProbe` hole-punching bursts FROM this listener's bound UDP socket(s)
    /// toward the peer's advertised addresses so stateful NAT/firewall pinholes open bidirectionally.
    pub async fn punch_candidates(&self, addrs: &[String], peer_probe_token: [u8; 16]) {
        let targets: Vec<SocketAddr> = addrs
            .iter()
            .filter_map(|raw| raw.parse::<SocketAddr>().ok())
            .collect();
        if targets.is_empty() {
            return;
        }
        let delays_ms = [0u64, 100, 120, 160];
        for delay_ms in delays_ms {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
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

    /// Returns P2P-enriched `LanCandidates` combining LAN IPv4, optional Global IPv6,
    /// STUN-reflected public WAN `IP:Port`, and the E2EE-authenticated `"sha256:..."` cert pin.
    pub fn candidates_with_p2p(&self) -> LanCandidates {
        let mut base = self.candidates().addrs;
        let max_addr_slots = MAX_LAN_ADDRS.saturating_sub(1);
        base.truncate(max_addr_slots);

        let push_unique = |list: &mut Vec<String>, s: String| {
            if list.len() < max_addr_slots
                && s.len() <= MAX_LAN_ADDR_LEN
                && !list.iter().any(|existing| existing == &s)
            {
                list.push(s);
            }
        };

        if let Some(ref v6) = self.v6_listener {
            let v6_all = enumerate_lan_candidates(v6.local_addr.port(), &[], self.include_loopback);
            for raw in v6_all {
                if let Ok(sa) = raw.parse::<SocketAddr>() {
                    if sa.is_ipv6() && (is_global_unicast_ipv6(sa.ip()) || is_private_lan_ip(sa.ip())) {
                        push_unique(&mut base, raw);
                    }
                }
            }
        }

        if let Ok(guard) = self.stun_reflexive.try_read() {
            if let Some(obs) = *guard {
                push_unique(&mut base, obs.to_string());
            }
        }
        if let Ok(guard) = self.stun_reflexive_v6.try_read() {
            if let Some(obs) = *guard {
                push_unique(&mut base, obs.to_string());
            }
        }

        base.push(encode_cert_pin(&self.cert_sha256));
        LanCandidates {
            addrs: base,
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
const LAN_CTRL_UPGRADE_TIMEOUT: Duration = Duration::from_millis(750);
const LAN_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(8);
const LAN_MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(12);
const LAN_CTRL_HELLO_MAGIC: &[u8; 4] = b"CTRL";
const LAN_CTRL_OK_MAGIC: &[u8; 4] = b"COK!";

/// Direct LAN QUIC connection carrying `Channel::Media` (stream 0) and optional `Channel::Control`
/// (stream 1) framed records (`[u32 BE len][bytes]`).
pub struct QuicDirectMedia {
    endpoint: Option<quinn::Endpoint>,
    connection: quinn::Connection,
    tx: Mutex<Option<quinn::SendStream>>,
    rx: Mutex<Option<QuicRecvState>>,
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

impl QuicDirectMedia {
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
        let mut cubic = quinn::congestion::CubicConfig::default();
        cubic.initial_window(512 * 1024);
        tcfg.congestion_controller_factory(Arc::new(cubic));
        tcfg.keep_alive_interval(Some(Duration::from_secs(3)));
        if let Ok(idle) = Duration::from_secs(12).try_into() {
            tcfg.max_idle_timeout(Some(idle));
        }
        client_cfg.transport_config(Arc::new(tcfg));

        let mut endpoint = if let Some(std_sock) = bound_socket {
            let _ = std_sock.set_nonblocking(true);
            let runtime = quinn::default_runtime().ok_or_else(|| {
                TransportError::Quic("no active tokio runtime for QuicDirectMedia".into())
            })?;
            quinn::Endpoint::new(quinn::EndpointConfig::default(), None, std_sock, runtime)?
        } else {
            let bind_addr: SocketAddr = if remote.is_ipv6() {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
            } else {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
            };
            quinn::Endpoint::client(bind_addr)?
        };
        endpoint.set_default_client_config(client_cfg);

        let (conn, send, recv) = tokio::time::timeout(LAN_DIRECT_CONNECT_TIMEOUT, async {
            let conn = endpoint
                .connect(remote, &connect_sni)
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
            Ok::<_, TransportError>((conn, send, recv))
        })
        .await
        .map_err(|_| {
            endpoint.close(0u32.into(), b"lan_connect_timeout");
            TransportError::Timeout {
                stage: "lan_quic_connect",
                timeout_ms: LAN_DIRECT_CONNECT_TIMEOUT.as_millis() as u64,
            }
        })??;
        let (closed_tx, _closed_rx) = watch::channel(false);

        Ok(Self {
            endpoint: Some(endpoint),
            connection: conn,
            tx: Mutex::new(Some(send)),
            rx: Mutex::new(Some(QuicRecvState::new(recv))),
            ctrl_tx: Mutex::new(None),
            ctrl_rx: Mutex::new(None),
            ctrl_active: AtomicBool::new(false),
            ctrl_tx_committed: AtomicBool::new(false),
            ctrl_rx_committed: AtomicBool::new(false),
            closed_tx,
            _closed_rx,
            stall: Arc::new(StallTracker::new()),
            ctrl_stall: Arc::new(StallTracker::new()),
        })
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
        let has_ctrl = ctrl_pair.is_some();
        let (ctrl_send, ctrl_recv) = match ctrl_pair {
            Some((s, r)) => (Some(s), Some(r)),
            None => (None, None),
        };
        Self {
            endpoint: None,
            connection,
            tx: Mutex::new(Some(send)),
            rx: Mutex::new(Some(recv)),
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
        let framed = encode_quic_record(record)?;
        let mut closed_rx = self.closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        let mut guard = loop {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    if res.is_err() || *closed_rx.borrow() {
                        return Err(TransportError::Closed);
                    }
                    continue;
                }
                g = self.ctrl_tx.lock() => break g,
            }
        };
        if *closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        let send = guard.as_mut().ok_or(TransportError::Closed)?;
        let started = Instant::now();
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            res = closed_rx.changed() => {
                let _ = res;
                Err(TransportError::Closed)
            }
            timed = tokio::time::timeout(LAN_CONTROL_WRITE_TIMEOUT, send.write_all(&framed)) => {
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
            if let Some(mut s) = guard.take() {
                let _ = s.reset(0u32.into());
            }
            self.disable_control();
            return Err(err);
        }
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
        let framed = encode_quic_record(record)?;
        let mut closed_rx = self.closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::MediaNotOpen);
        }
        let mut guard = loop {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    if res.is_err() || *closed_rx.borrow() {
                        return Err(TransportError::MediaNotOpen);
                    }
                    continue;
                }
                g = self.tx.lock() => break g,
            }
        };
        if *closed_rx.borrow() {
            return Err(TransportError::MediaNotOpen);
        }
        let send = guard.as_mut().ok_or(TransportError::MediaNotOpen)?;
        let started = Instant::now();
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            res = closed_rx.changed() => {
                let _ = res;
                Err(TransportError::MediaNotOpen)
            }
            timed = tokio::time::timeout(LAN_MEDIA_WRITE_TIMEOUT, send.write_all(&framed)) => {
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
            if let Some(mut s) = guard.take() {
                let _ = s.reset(0u32.into());
            }
            return Err(err);
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.stall.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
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
                r = recv.read_record() => break r?,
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

/// Reusable client-side UDP sockets pre-bound for self-hosted STUN discovery, NAT hole-punch
/// candidate advertisement, and zero-port-change QUIC dialing.
struct ClientPunchState {
    v4_sock: Mutex<Option<UdpSocket>>,
    v6_sock: Mutex<Option<UdpSocket>>,
    v4_port: AtomicU16,
    v6_port: AtomicU16,
    v6_supported: AtomicBool,
    probe_token: [u8; 16],
    include_loopback: bool,
    stun_v4: RwLock<Option<SocketAddr>>,
    stun_v6: RwLock<Option<SocketAddr>>,
}

impl ClientPunchState {
    fn bind_v4_udp() -> Option<(UdpSocket, u16)> {
        let std_v4 = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
            .ok()?;
        std_v4.set_nonblocking(true).ok()?;
        let port = std_v4.local_addr().ok()?.port();
        let sock = UdpSocket::from_std(std_v4).ok()?;
        Some((sock, port))
    }

    fn bind_v6_udp() -> Option<(UdpSocket, u16)> {
        let s = bind_ipv6_only_udp().ok()?;
        let port = s.local_addr().ok()?.port();
        let ts = UdpSocket::from_std(s).ok()?;
        Some((ts, port))
    }

    fn bind(include_loopback: bool) -> Option<Self> {
        let (v4_sock, v4_port) = Self::bind_v4_udp()?;
        let (v6_sock, v6_port, v6_supported) = match Self::bind_v6_udp() {
            Some((ts, port)) => (Some(ts), port, true),
            None => (None, 0, false),
        };

        let mut probe_token = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut probe_token);

        Some(Self {
            v4_sock: Mutex::new(Some(v4_sock)),
            v6_sock: Mutex::new(v6_sock),
            v4_port: AtomicU16::new(v4_port),
            v6_port: AtomicU16::new(v6_port),
            v6_supported: AtomicBool::new(v6_supported),
            probe_token,
            include_loopback,
            stun_v4: RwLock::new(None),
            stun_v6: RwLock::new(None),
        })
    }

    /// Ensures pre-bound UDP sockets exist after a failed QUIC dial or cancelled upgrade attempt,
    /// re-binding fresh sockets and clearing stale STUN reflexive mappings if a socket was consumed.
    async fn rebind_missing_sockets(&self) {
        {
            let mut g4 = self.v4_sock.lock().await;
            if g4.is_none() {
                if let Some((sock, port)) = Self::bind_v4_udp() {
                    self.v4_port.store(port, Ordering::Release);
                    *g4 = Some(sock);
                    *self.stun_v4.write().await = None;
                }
            }
        }
        if self.v6_supported.load(Ordering::Acquire) {
            let mut g6 = self.v6_sock.lock().await;
            if g6.is_none() {
                if let Some((sock, port)) = Self::bind_v6_udp() {
                    self.v6_port.store(port, Ordering::Release);
                    *g6 = Some(sock);
                    *self.stun_v6.write().await = None;
                }
            }
        }
    }

    async fn has_v4_socket(&self) -> bool {
        self.v4_sock.lock().await.is_some()
    }

    async fn discover_stun(&self, quic_addr: &str, timeout: Duration) {
        self.rebind_missing_sockets().await;
        let (v4_target, v6_target) = resolve_stun_targets(quic_addr).await;
        if let Some(target) = v4_target {
            let guard = self.v4_sock.lock().await;
            if let Some(ref sock) = *guard {
                if let Some(obs) = run_stun_on_udp_socket(sock, target, timeout).await {
                    if is_usable_lan_ip(obs.ip(), self.include_loopback) {
                        *self.stun_v4.write().await = Some(obs);
                    }
                }
            }
        }
        if let Some(target) = v6_target {
            let guard = self.v6_sock.lock().await;
            if let Some(ref sock) = *guard {
                if let Some(obs6) = run_stun_on_udp_socket(sock, target, timeout).await {
                    if is_usable_lan_ip(obs6.ip(), self.include_loopback) {
                        *self.stun_v6.write().await = Some(obs6);
                    }
                }
            }
        }
    }

    fn candidates(&self) -> LanCandidates {
        let mut addrs = Vec::new();
        let mut push_unique = |s: String| {
            if addrs.len() < MAX_LAN_ADDRS
                && s.len() <= MAX_LAN_ADDR_LEN
                && !addrs.iter().any(|existing| existing == &s)
            {
                addrs.push(s);
            }
        };

        if let Ok(guard) = self.stun_v4.try_read() {
            if let Some(obs) = *guard {
                push_unique(obs.to_string());
            }
        }
        if let Ok(guard) = self.stun_v6.try_read() {
            if let Some(obs6) = *guard {
                push_unique(obs6.to_string());
            }
        }
        let v6_port = self.v6_port.load(Ordering::Acquire);
        if v6_port != 0 {
            for raw in enumerate_lan_candidates(v6_port, &[], self.include_loopback) {
                if let Ok(sa) = raw.parse::<SocketAddr>() {
                    if sa.is_ipv6() && (is_global_unicast_ipv6(sa.ip()) || is_private_lan_ip(sa.ip())) {
                        push_unique(raw);
                    }
                }
            }
        }
        let v4_port = self.v4_port.load(Ordering::Acquire);
        if v4_port != 0 {
            for raw in enumerate_lan_candidates(v4_port, &[], self.include_loopback) {
                if let Ok(sa) = raw.parse::<SocketAddr>() {
                    if sa.is_ipv4() {
                        push_unique(raw);
                    }
                }
            }
        }
        LanCandidates {
            addrs,
            probe_token: self.probe_token,
        }
    }

    async fn take_sockets(&self) -> (Option<UdpSocket>, Option<UdpSocket>) {
        self.rebind_missing_sockets().await;
        let v4 = self.v4_sock.lock().await.take();
        let v6 = self.v6_sock.lock().await.take();
        (v4, v6)
    }

    async fn restore_sockets(&self, v4: Option<UdpSocket>, v6: Option<UdpSocket>) {
        if let Some(s) = v4 {
            let mut g = self.v4_sock.lock().await;
            if g.is_none() {
                if let Ok(addr) = s.local_addr() {
                    self.v4_port.store(addr.port(), Ordering::Release);
                }
                *g = Some(s);
            }
        }
        if let Some(s) = v6 {
            let mut g = self.v6_sock.lock().await;
            if g.is_none() {
                if let Ok(addr) = s.local_addr() {
                    self.v6_port.store(addr.port(), Ordering::Release);
                }
                *g = Some(s);
            }
        }
    }
}

/// RAII guard restoring taken pre-bound client punch sockets even if an in-flight
/// `try_lan_upgrade` future is cancelled or aborted mid-probe, preserving NAT hole-punch ports.
struct PunchSocketGuard {
    punch: Option<Arc<ClientPunchState>>,
    v4: Option<UdpSocket>,
    v6: Option<UdpSocket>,
}

impl PunchSocketGuard {
    fn new(punch: Option<Arc<ClientPunchState>>, v4: Option<UdpSocket>, v6: Option<UdpSocket>) -> Self {
        Self { punch, v4, v6 }
    }

    async fn restore_now(&mut self) {
        let v4 = self.v4.take();
        let v6 = self.v6.take();
        if let Some(ref punch) = self.punch {
            punch.restore_sockets(v4, v6).await;
        }
    }
}

impl Drop for PunchSocketGuard {
    fn drop(&mut self) {
        let Some(ref punch) = self.punch else {
            return;
        };
        let mut rem_v4 = self.v4.take();
        let mut rem_v6 = self.v6.take();
        let mut need_async_rebind = false;

        if let Ok(mut g) = punch.v4_sock.try_lock() {
            if let Some(s) = rem_v4.take() {
                if g.is_none() {
                    if let Ok(addr) = s.local_addr() {
                        punch.v4_port.store(addr.port(), Ordering::Release);
                    }
                    *g = Some(s);
                }
            } else if g.is_none() {
                if let Some((sock, port)) = ClientPunchState::bind_v4_udp() {
                    punch.v4_port.store(port, Ordering::Release);
                    *g = Some(sock);
                    if let Ok(mut stun) = punch.stun_v4.try_write() {
                        *stun = None;
                    }
                } else {
                    need_async_rebind = true;
                }
            }
        } else {
            need_async_rebind = true;
        }

        if let Ok(mut g) = punch.v6_sock.try_lock() {
            if let Some(s) = rem_v6.take() {
                if g.is_none() {
                    if let Ok(addr) = s.local_addr() {
                        punch.v6_port.store(addr.port(), Ordering::Release);
                    }
                    *g = Some(s);
                }
            } else if g.is_none() && punch.v6_supported.load(Ordering::Acquire) {
                if let Some((sock, port)) = ClientPunchState::bind_v6_udp() {
                    punch.v6_port.store(port, Ordering::Release);
                    *g = Some(sock);
                    if let Ok(mut stun) = punch.stun_v6.try_write() {
                        *stun = None;
                    }
                } else {
                    need_async_rebind = true;
                }
            }
        } else {
            need_async_rebind = true;
        }

        if rem_v4.is_some() || rem_v6.is_some() || need_async_rebind {
            let punch_clone = Arc::clone(punch);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    punch_clone.restore_sockets(rem_v4, rem_v6).await;
                    punch_clone.rebind_missing_sockets().await;
                });
            }
        }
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
    upgrade_epoch: AtomicU64,
    upgrade_cancel_tx: watch::Sender<u64>,
    _upgrade_cancel_rx: watch::Receiver<u64>,
    upgrade_attempt_lock: Mutex<()>,
    upgrade_lock: Mutex<()>,
    media_notify_tx: watch::Sender<u64>,
    _media_notify_rx: watch::Receiver<u64>,
    candidate_failures: std::sync::Mutex<HashMap<SocketAddr, CandidateHysteresis>>,
}

impl LanMediaState {
    fn new() -> Self {
        let (media_notify_tx, _media_notify_rx) = watch::channel(0u64);
        let (upgrade_cancel_tx, _upgrade_cancel_rx) = watch::channel(0u64);
        Self {
            direct_media: RwLock::new(None),
            lan_active: AtomicBool::new(false),
            transport_closed: AtomicBool::new(false),
            upgrade_epoch: AtomicU64::new(0),
            upgrade_cancel_tx,
            _upgrade_cancel_rx,
            upgrade_attempt_lock: Mutex::new(()),
            upgrade_lock: Mutex::new(()),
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
        let mut guard = self.candidate_failures.lock().unwrap();
        let entry = guard.entry(addr).or_default();
        if entry.last_cert_pin != cert_pin {
            entry.consecutive_failures = 0;
            entry.cooldown_until = None;
            entry.last_cert_pin = cert_pin;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= CANDIDATE_HYSTERESIS_FAILURES {
            entry.cooldown_until = Some(Instant::now() + CANDIDATE_COOLDOWN);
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
            relay_quic_addr: config.endpoint.quic_addr.clone(),
            include_loopback: config.lan_include_loopback,
        };

        Self {
            inner,
            state: Arc::new(LanMediaState::new()),
            upgrade_cfg,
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

    /// Tears down direct LAN Media and reverts to inner relay Media if open.
    pub async fn revert_to_relay_media(&self) {
        let _guard = self.state.upgrade_lock.lock().await;
        self.state.clear_direct().await;
    }

    /// Returns a reference to the bound [`LanDirectListener`], if any.
    pub fn listener(&self) -> Option<&Arc<LanDirectListener>> {
        self.listener.as_ref()
    }

    /// Returns `true` if a pre-bound client punch IPv4 UDP socket is currently held.
    pub async fn has_client_punch_v4_socket(&self) -> bool {
        match self.client_punch {
            Some(ref punch) => punch.has_v4_socket().await,
            None => false,
        }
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
        } else if let Some(direct) = maybe_direct {
            if direct.can_send_control() {
                match direct.send_control(record).await {
                    Ok(metrics) => return Ok(metrics),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "direct LAN Control send failed; reverting seamlessly to relay Control"
                        );
                        self.revert_to_relay_media().await;
                        if !self.state.transport_closed.load(Ordering::Acquire) {
                            return self.inner.send(Channel::Control, record).await;
                        }
                        return Err(err);
                    }
                }
            }
        }
        self.inner.send(channel, record).await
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
        self.state.cancel_in_flight_upgrades();
        if let Some(task) = self.accept_task.lock().await.take() {
            task.abort();
        }
        self.revert_to_relay_media().await;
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

    async fn try_lan_upgrade(
        &self,
        candidates: LanCandidates,
    ) -> Result<Option<TransportKind>, TransportError> {
        if self.state.transport_closed.load(Ordering::Acquire) {
            return Ok(None);
        }
        if self.is_lan_direct_active() {
            return Ok(Some(self.kind()));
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
        // hole-punching bursts from our listening socket(s) toward the client's advertised
        // candidates so stateful NAT/IPv6 firewalls open inbound pinholes for the client's QUIC dial.
        let peer_cert_pin = extract_cert_pin(&candidates.addrs);
        if let Some(ref listener) = self.listener {
            tokio::select! {
                biased;
                _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => return Ok(None),
                _ = listener.punch_candidates(&candidates.addrs, candidates.probe_token) => {}
            }
            if peer_cert_pin.is_none() && self.upgrade_cfg.tls_sha256.is_none() {
                // Client is punch-only (not running a QUIC server listener); our background
                // `accept_task` will accept its incoming QUIC connection through the opened pinhole.
                return Ok(None);
            }
        }

        let effective_tls_sha256 = self.upgrade_cfg.tls_sha256.or(peer_cert_pin);
        let now = Instant::now();
        let filtered_addrs: Vec<String> = candidates
            .addrs
            .iter()
            .filter(|raw| {
                if let Ok(sa) = raw.parse::<SocketAddr>() {
                    !is_fakeip_or_tun_ip(sa.ip())
                        && !self
                            .state
                            .is_candidate_cooled_down(&sa, effective_tls_sha256, now)
                } else {
                    false
                }
            })
            .cloned()
            .collect();
        if filtered_addrs.is_empty() {
            return Ok(None);
        }

        let has_public_candidate = filtered_addrs.iter().any(|raw| {
            raw.parse::<SocketAddr>()
                .is_ok_and(|sa| !is_private_lan_ip(sa.ip()))
        });
        let (pre_v4, pre_v6) = if has_public_candidate {
            if let Some(ref punch) = self.client_punch {
                punch.take_sockets().await
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let mut punch_guard = PunchSocketGuard::new(self.client_punch.clone(), pre_v4, pre_v6);

        let probe_res = tokio::select! {
            biased;
            _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => {
                punch_guard.restore_now().await;
                if let Some(ref punch) = self.client_punch {
                    punch.rebind_missing_sockets().await;
                }
                return Ok(None);
            }
            r = LanProber::probe_candidates_on_sockets(
                &mut punch_guard.v4,
                &mut punch_guard.v6,
                &filtered_addrs,
                candidates.probe_token,
                self.upgrade_cfg.probe_timeout,
                self.upgrade_cfg.rtt_threshold,
            ) => r,
        };
        punch_guard.restore_now().await;
        let Some((hit, winning_sock)) = probe_res? else {
            if let Some(ref punch) = self.client_punch {
                punch.rebind_missing_sockets().await;
            }
            return Ok(None);
        };

        let server_name = self
            .upgrade_cfg
            .server_name
            .clone()
            .unwrap_or_else(|| hit.peer_addr.ip().to_string());
        let bound_std_sock = winning_sock.into_std().ok();

        let direct = tokio::select! {
            biased;
            _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => {
                if let Some(ref punch) = self.client_punch {
                    punch.rebind_missing_sockets().await;
                }
                return Ok(None);
            }
            r = QuicDirectMedia::connect_with_socket(
                bound_std_sock,
                hit.peer_addr,
                &server_name,
                effective_tls_sha256,
                self.upgrade_cfg.allow_insecure_local,
                self.upgrade_cfg.allow_private_self_signed,
            ) => match r {
                Ok(d) => d,
                Err(err) => {
                    tracing::debug!(peer = %hit.peer_addr, error = %err, "Direct P2P/LAN QUIC dial declined; keeping relay Media");
                    self.state
                        .record_candidate_failure(hit.peer_addr, effective_tls_sha256);
                    if let Some(ref punch) = self.client_punch {
                        punch.rebind_missing_sockets().await;
                    }
                    return Ok(None);
                }
            }
        };

        let send_res = tokio::select! {
            biased;
            _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => {
                direct.close().await;
                if let Some(ref punch) = self.client_punch {
                    punch.rebind_missing_sockets().await;
                }
                return Ok(None);
            }
            r = tokio::time::timeout(LAN_DIRECT_TOKEN_SEND_TIMEOUT, direct.send(&candidates.probe_token)) => r,
        };
        match send_res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::debug!(peer = %hit.peer_addr, error = %err, "LAN direct token send failed; keeping relay Media");
                direct.close().await;
                self.state
                    .record_candidate_failure(hit.peer_addr, effective_tls_sha256);
                if let Some(ref punch) = self.client_punch {
                    punch.rebind_missing_sockets().await;
                }
                return Ok(None);
            }
            Err(_) => {
                tracing::debug!(peer = %hit.peer_addr, "LAN direct token send timed out; keeping relay Media");
                direct.close().await;
                self.state
                    .record_candidate_failure(hit.peer_addr, effective_tls_sha256);
                if let Some(ref punch) = self.client_punch {
                    punch.rebind_missing_sockets().await;
                }
                return Ok(None);
            }
        }

        if self.upgrade_cfg.upgrade_control {
            let upgraded_ctrl = tokio::select! {
                biased;
                _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => {
                    direct.close().await;
                    if let Some(ref punch) = self.client_punch {
                        punch.rebind_missing_sockets().await;
                    }
                    return Ok(None);
                }
                ok = direct.upgrade_control_client(&candidates.probe_token) => ok,
            };
            tracing::info!(
                peer = %hit.peer_addr,
                probe_rtt_ms = hit.rtt.as_millis(),
                direct_control = upgraded_ctrl,
                "LAN direct QUIC upgrade established"
            );
        }

        let _install_guard = self.state.upgrade_lock.lock().await;
        if self.state.transport_closed.load(Ordering::Acquire)
            || self.state.upgrade_epoch.load(Ordering::Acquire) != epoch
        {
            drop(_install_guard);
            direct.close().await;
            if let Some(ref punch) = self.client_punch {
                punch.rebind_missing_sockets().await;
            }
            return Ok(None);
        }
        if self.is_lan_direct_active() {
            drop(_install_guard);
            direct.close().await;
            if let Some(ref punch) = self.client_punch {
                punch.rebind_missing_sockets().await;
            }
            return Ok(Some(self.kind()));
        }

        self.state.record_candidate_success(&hit.peer_addr);
        self.state.install_direct(direct).await;
        if let Some(ref punch) = self.client_punch {
            punch.rebind_missing_sockets().await;
        }
        Ok(Some(self.kind()))
    }

    fn local_lan_candidates(&self) -> Option<LanCandidates> {
        self.listener
            .as_ref()
            .map(|l| l.candidates_lan_fast())
            .or_else(|| self.upgrade_cfg.local_candidates.clone())
            .or_else(|| self.inner.local_lan_candidates())
    }

    async fn discover_local_lan_candidates(&self) -> Option<LanCandidates> {
        if let Some(ref quic_addr) = self.upgrade_cfg.relay_quic_addr {
            if let Some(ref listener) = self.listener {
                let _ = listener.discover_stun(quic_addr, DEFAULT_STUN_TIMEOUT).await;
            } else if let Some(ref punch) = self.client_punch {
                punch.discover_stun(quic_addr, DEFAULT_STUN_TIMEOUT).await;
            }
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
        self.state.cancel_in_flight_upgrades();
        if let Some(task) = self.accept_task.lock().await.take() {
            task.abort();
        }
        self.revert_to_relay_media().await;
        if let Some(listener) = &self.listener {
            listener.close();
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
