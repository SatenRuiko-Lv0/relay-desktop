use std::collections::{HashSet, VecDeque};
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use rand::RngCore;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use subtle::ConstantTimeEq;
use tokio::net::UdpSocket;
use tokio::sync::{oneshot, watch, Mutex, RwLock};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use core_proto::frame::{MAX_LAN_ADDRS, MAX_LAN_ADDR_LEN};
use core_proto::{
    decode_cleartext_for, encode_cleartext, encode_quic_record, Channel, EnvelopeKind, Frame,
    FramePayload, FrameType, LanCandidates, LanProbe, LanProbeAck, RelayStatus,
    MAX_WIRE_RECORD_LEN, RELAY_REPLY_MAGIC,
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

fn is_usable_lan_ip(ip: IpAddr, include_loopback: bool) -> bool {
    if ip.is_unspecified() || ip.is_multicast() {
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
fn is_virtual_adapter_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "vethernet",
        "wsl",
        "hyper-v",
        "vmware",
        "virtualbox",
        "vbox",
        "docker",
        "tailscale",
        "zerotier",
        "clash",
        "mihomo",
        "sing-box",
        "wintun",
        "wireguard",
        "tap-windows",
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
    ];
    let mut ranked = Vec::new();
    for (target, tier) in probes {
        if let Some(ip) = probe_outbound_ip(target) {
            if is_usable_lan_ip(ip, include_loopback) && is_private_lan_ip(ip) {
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
        let mut targets = Vec::new();
        for raw in addrs.iter().take(MAX_LAN_ADDRS) {
            if let Ok(addr) = raw.parse::<SocketAddr>() {
                targets.push(addr);
            }
        }
        if targets.is_empty() {
            return Ok(None);
        }

        let has_v4 = targets.iter().any(|a| a.is_ipv4());
        let has_v6 = targets.iter().any(|a| a.is_ipv6());
        // Bind each address family independently so single-stack devices (e.g. IPv6 disabled)
        // still probe reachable addresses on the other family without aborting.
        let v4_sock = if has_v4 {
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
                .await
                .ok()
        } else {
            None
        };
        let v6_sock = if has_v6 {
            UdpSocket::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))
                .await
                .ok()
        } else {
            None
        };
        if v4_sock.is_none() && v6_sock.is_none() {
            return Ok(None);
        }

        let started = Instant::now();
        let deadline = started + timeout;
        const PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(120);

        let mut sent_attempts: Vec<(u64, Instant)> = Vec::with_capacity(8);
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
                    if let Some(sock) = &v4_sock {
                        let _ = sock.send_to(&first_packet, addr).await;
                    }
                }
                SocketAddr::V6(_) => {
                    if let Some(sock) = &v6_sock {
                        let _ = sock.send_to(&first_packet, addr).await;
                    }
                }
            }
        }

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
                }

                let step = match (&v4_sock, &v6_sock) {
                    (Some(s4), Some(s6)) => {
                        tokio::select! {
                            _ = retry_tick.tick() => Step::RetryTick,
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
                        }
                    }
                    (Some(s4), None) => {
                        tokio::select! {
                            _ = retry_tick.tick() => Step::RetryTick,
                            r = s4.recv_from(&mut v4_buf) => {
                                match r {
                                    Ok((n, p)) => Step::Packet(n, p, false),
                                    Err(e) if is_ignorable_udp_probe_error(&e) => continue,
                                    Err(e) => return Err(e.into()),
                                }
                            }
                        }
                    }
                    (None, Some(s6)) => {
                        tokio::select! {
                            _ = retry_tick.tick() => Step::RetryTick,
                            r = s6.recv_from(&mut v6_buf) => {
                                match r {
                                    Ok((n, p)) => Step::Packet(n, p, true),
                                    Err(e) if is_ignorable_udp_probe_error(&e) => continue,
                                    Err(e) => return Err(e.into()),
                                }
                            }
                        }
                    }
                    (None, None) => return Ok(None),
                };

                match step {
                    Step::RetryTick => {
                        if Instant::now() >= deadline {
                            return Ok(None);
                        }
                        if let Ok(pkt) = send_burst(&mut sent_attempts) {
                            for addr in &targets {
                                match addr {
                                    SocketAddr::V4(_) => {
                                        if let Some(sock) = &v4_sock {
                                            let _ = sock.send_to(&pkt, addr).await;
                                        }
                                    }
                                    SocketAddr::V6(_) => {
                                        if let Some(sock) = &v6_sock {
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
                            if rtt < rtt_threshold {
                                return Ok(Some(LanProbeHit { peer_addr, rtt }));
                            }
                        }
                    }
                }
            }
        };

        match tokio::time::timeout_at(deadline, recv_loop).await {
            Ok(res) => res,
            Err(_) => Ok(None),
        }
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
}

impl LanProbeDemuxSocket {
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
                let is_probe = {
                    let slice = &bufs[i][..pkt_len];
                    if slice.len() >= 2
                        && slice[0] == EnvelopeKind::CleartextHandshake as u8
                        && slice[1] == FrameType::LanProbe as u8
                    {
                        self.try_handle_probe(slice, meta[i].addr, meta[i].dst_ip);
                        true
                    } else {
                        false
                    }
                };
                if !is_probe {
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

/// Single-port LAN direct listener serving BOTH Mode A `LAN_PROBE`/`LAN_PROBE_ACK`
/// and `QuicDirectMedia` (`ALPN = b"rp-quic-v1"`) on the same UDP port.
pub struct LanDirectListener {
    endpoint: quinn::Endpoint,
    local_addr: SocketAddr,
    extra_ips: Vec<IpAddr>,
    include_loopback: bool,
    probe_token: [u8; 16],
    cert_sha256: [u8; 32],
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
        let demux = Arc::new(LanProbeDemuxSocket {
            inner: wrapped,
            expected_token: probe_token,
        });
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(server_cfg),
            demux,
            runtime,
        )?;

        let mut extra_ips = Vec::new();
        if !local_addr.ip().is_unspecified() {
            extra_ips.push(local_addr.ip());
        }

        Ok(Self {
            endpoint,
            local_addr,
            extra_ips,
            include_loopback,
            probe_token,
            cert_sha256: cert.sha256,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn probe_token(&self) -> [u8; 16] {
        self.probe_token
    }

    pub fn cert_sha256(&self) -> [u8; 32] {
        self.cert_sha256
    }

    /// Returns `LanCandidates` advertising this listener's reachable addresses and `probe_token`.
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
        let mut endpoint_closed = false;

        loop {
            if endpoint_closed && pending.is_empty() {
                return Err(TransportError::Closed);
            }
            tokio::select! {
                biased;
                Some(res) = pending.join_next(), if !pending.is_empty() => {
                    if let Ok((done_id, maybe_direct)) = res {
                        evict_queue.retain(|(id, _)| *id != done_id);
                        if let Some(direct) = maybe_direct {
                            pending.abort_all();
                            return Ok(direct);
                        }
                    }
                }
                accepted = self.endpoint.accept(), if !endpoint_closed => {
                    let Some(incoming) = accepted else {
                        endpoint_closed = true;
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
                        let res = tokio::select! {
                            biased;
                            _ = evict_rx => {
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
                                let mut state = QuicRecvState::new(recv);
                                match state.read_record().await {
                                    Ok(token)
                                        if token.len() == 16
                                            && bool::from(token.as_slice().ct_eq(&expected_token)) =>
                                    {
                                        let ctrl_pair = if allow_control_upgrade {
                                            match tokio::time::timeout(
                                                LAN_CTRL_UPGRADE_TIMEOUT,
                                                conn.accept_bi(),
                                            )
                                            .await
                                            {
                                                Ok(Ok((mut ctrl_send, ctrl_recv))) => {
                                                    let mut ctrl_state = QuicRecvState::new(ctrl_recv);
                                                    let valid = matches!(
                                                        tokio::time::timeout(
                                                            LAN_CTRL_UPGRADE_TIMEOUT,
                                                            ctrl_state.read_record(),
                                                        )
                                                        .await,
                                                        Ok(Ok(rec))
                                                            if rec.len() == 20
                                                                && &rec[0..4] == LAN_CTRL_HELLO_MAGIC
                                                                && bool::from(rec[4..20].ct_eq(&expected_token))
                                                    );
                                                    if valid {
                                                        if let Ok(ok_framed) =
                                                            encode_quic_record(LAN_CTRL_OK_MAGIC)
                                                        {
                                                            if ctrl_send.write_all(&ok_framed).await.is_ok() {
                                                                Some((ctrl_send, ctrl_state))
                                                            } else {
                                                                None
                                                            }
                                                        } else {
                                                            None
                                                        }
                                                    } else {
                                                        None
                                                    }
                                                }
                                                _ => None,
                                            }
                                        } else {
                                            None
                                        };
                                        Some(QuicDirectMedia::from_accepted_state_with_control(
                                            conn, send, state, ctrl_pair,
                                        ))
                                    }
                                    _ => None,
                                }
                            }) => r,
                        };
                        match res {
                            Ok(Some(direct)) => (task_id, Some(direct)),
                            _ => {
                                if let Some(conn) = conn_slot.lock().unwrap().take() {
                                    conn.close(0u32.into(), b"lan_token_rejected");
                                }
                                (task_id, None)
                            }
                        }
                    });
                }
            }
        }
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"lan_listener_closed");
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

    /// Dials a direct LAN QUIC stream to `remote`, optionally permitting ephemeral self-signed
    /// certificates strictly on private RFC1918 / ULA / loopback LAN IP addresses.
    pub async fn connect_with_options(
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
        tcfg.keep_alive_interval(Some(Duration::from_secs(3)));
        if let Ok(idle) = Duration::from_secs(12).try_into() {
            tcfg.max_idle_timeout(Some(idle));
        }
        client_cfg.transport_config(Arc::new(tcfg));

        let bind_addr: SocketAddr = if remote.is_ipv6() {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        };
        let mut endpoint = quinn::Endpoint::client(bind_addr)?;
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
            let mut state = QuicRecvState::new(recv);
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
        tokio::select! {
            biased;
            res = closed_rx.changed() => {
                let _ = res;
                return Err(TransportError::Closed);
            }
            write_res = send.write_all(&framed) => {
                write_res.map_err(|e| TransportError::Quic(e.to_string()))?;
            }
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
        tokio::select! {
            biased;
            res = closed_rx.changed() => {
                if res.is_err() || *closed_rx.borrow() {
                    return Err(TransportError::MediaNotOpen);
                }
                return Err(TransportError::MediaNotOpen);
            }
            write_res = send.write_all(&framed) => {
                write_res.map_err(|e| TransportError::Quic(e.to_string()))?;
            }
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
        }
    }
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
        }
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

        let upgrade_cfg = LanUpgradeConfig {
            probe_timeout: Duration::from_millis(config.lan_probe_timeout_ms.max(10)),
            rtt_threshold: Duration::from_millis(config.lan_rtt_threshold_ms.max(1)),
            tls_sha256: config.lan_direct_tls_sha256,
            allow_insecure_local: config.endpoint.allow_insecure_local,
            allow_private_self_signed: config.lan_allow_private_self_signed,
            upgrade_control: config.lan_upgrade_control,
            server_name: config.lan_direct_server_name.clone(),
            local_candidates: None,
        };

        Self::with_config(inner, upgrade_cfg, listener)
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
}

#[async_trait]
impl Transport for LanTransport {
    fn kind(&self) -> TransportKind {
        if self.is_lan_direct_active() {
            match self.inner.kind() {
                TransportKind::Quic | TransportKind::QuicLanDirect => TransportKind::QuicLanDirect,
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
                        self.revert_to_relay_media().await;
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
                                return Err(err);
                            }
                        }
                    }
                    r = self.inner.recv(Channel::Control), if !inner_ctrl_dead => {
                        match r {
                            Ok(msg @ TransportMessage::RelayNotice(_)) => return Ok(msg),
                            Ok(msg @ TransportMessage::WireRecord(_)) => {
                                if direct.is_control_rx_committed() {
                                    // Discard stale pre-upgrade relay records once peer is active
                                    // on direct Stream 1 so ReplayGuard never sees lower nonces.
                                    continue;
                                }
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
                if let Ok(direct) = lst.accept_direct_with_options(allow_ctrl).await {
                    let _guard = st.upgrade_lock.lock().await;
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

        let probe_res = tokio::select! {
            biased;
            _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => return Ok(None),
            r = LanProber::probe_candidates(
                &candidates.addrs,
                candidates.probe_token,
                self.upgrade_cfg.probe_timeout,
                self.upgrade_cfg.rtt_threshold,
            ) => r?,
        };
        let Some(hit) = probe_res else {
            return Ok(None);
        };

        let server_name = self
            .upgrade_cfg
            .server_name
            .clone()
            .unwrap_or_else(|| hit.peer_addr.ip().to_string());

        let direct = tokio::select! {
            biased;
            _ = wait_upgrade_cancelled(&mut cancel_rx, epoch) => return Ok(None),
            r = QuicDirectMedia::connect_with_options(
                hit.peer_addr,
                &server_name,
                self.upgrade_cfg.tls_sha256,
                self.upgrade_cfg.allow_insecure_local,
                self.upgrade_cfg.allow_private_self_signed,
            ) => match r {
                Ok(d) => d,
                Err(err) => {
                    tracing::debug!(peer = %hit.peer_addr, error = %err, "LAN direct QUIC dial declined; keeping relay Media");
                    return Ok(None);
                }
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
                tracing::debug!(peer = %hit.peer_addr, error = %err, "LAN direct token send failed; keeping relay Media");
                direct.close().await;
                return Ok(None);
            }
            Err(_) => {
                tracing::debug!(peer = %hit.peer_addr, "LAN direct token send timed out; keeping relay Media");
                direct.close().await;
                return Ok(None);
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
            return Ok(None);
        }
        if self.is_lan_direct_active() {
            drop(_install_guard);
            direct.close().await;
            return Ok(Some(self.kind()));
        }

        self.state.install_direct(direct).await;
        Ok(Some(self.kind()))
    }

    fn local_lan_candidates(&self) -> Option<LanCandidates> {
        self.listener
            .as_ref()
            .map(|l| l.candidates())
            .or_else(|| self.upgrade_cfg.local_candidates.clone())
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
