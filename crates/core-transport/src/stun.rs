use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use rand::RngCore;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// RFC 5389 STUN fixed magic cookie (`0x2112A442`).
pub const RFC5389_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_MSG_BINDING_REQUEST: u16 = 0x0001;
const STUN_MSG_BINDING_RESPONSE: u16 = 0x0101;
const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Total UDP STUN parallel discovery budget (`450ms`).
pub const DEFAULT_STUN_DISCOVERY_BUDGET: Duration = Duration::from_millis(450);
/// Single retry interval (`150ms`) for unresponsive STUN servers.
pub const DEFAULT_STUN_RETRY_DELAY: Duration = Duration::from_millis(150);
/// Upper bound on DNS resolution (`250ms`) so offline/LAN setups never stall.
pub const DEFAULT_STUN_DNS_TIMEOUT: Duration = Duration::from_millis(250);

/// Default RFC 5389 public STUN endpoints queried in parallel alongside self-hosted RPS STUN.
pub const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.qq.com:3478",
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
];

/// Returns default public RFC 5389 STUN servers for NAT traversal and mapping classification.
pub fn default_stun_servers() -> Vec<String> {
    DEFAULT_STUN_SERVERS
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

/// NAT mapping behavior observed by querying multiple independent STUN responders from the same socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum NatType {
    #[default]
    Unknown,
    Cone,
    Symmetric,
}

impl NatType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unk",
            Self::Cone => "cone",
            Self::Symmetric => "sym",
        }
    }
}

/// Result of parallel STUN NAT reflection & mapping classification for one UDP address family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StunDiscovery {
    pub mapped_addr: Option<SocketAddr>,
    pub nat_type: NatType,
    pub port_delta: Option<i32>,
}

/// Encodes a minimal 20-byte RFC 5389 STUN Binding Request (`0x0001`).
pub fn encode_rfc5389_binding_request(txid: [u8; 12]) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..2].copy_from_slice(&STUN_MSG_BINDING_REQUEST.to_be_bytes());
    out[2..4].copy_from_slice(&0u16.to_be_bytes());
    out[4..8].copy_from_slice(&RFC5389_MAGIC_COOKIE.to_be_bytes());
    out[8..20].copy_from_slice(&txid);
    out
}

/// Fast pre-check distinguishing an RFC 5389 Binding Success Response from QUIC and RPS packets.
#[inline]
pub(crate) fn looks_like_rfc5389_binding_response(pkt: &[u8]) -> bool {
    if pkt.len() < 20
        || pkt.len() > 512
        || pkt[0..2] != STUN_MSG_BINDING_RESPONSE.to_be_bytes()
        || pkt[4..8] != RFC5389_MAGIC_COOKIE.to_be_bytes()
    {
        return false;
    }
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    20usize.saturating_add(msg_len) <= pkt.len()
}

fn decode_mapped_attr_value(val: &[u8], expected_txid: &[u8; 12], xor: bool) -> Option<SocketAddr> {
    if val.len() < 8 {
        return None;
    }
    let family = val[1];
    let raw_port = u16::from_be_bytes([val[2], val[3]]);
    let port = if xor {
        raw_port ^ ((RFC5389_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    if port == 0 {
        return None;
    }

    let magic_bytes = RFC5389_MAGIC_COOKIE.to_be_bytes();
    let ip = match family {
        0x01 => {
            let mut oct = [val[4], val[5], val[6], val[7]];
            if xor {
                for (b, m) in oct.iter_mut().zip(magic_bytes.iter()) {
                    *b ^= *m;
                }
            }
            IpAddr::V4(Ipv4Addr::from(oct))
        }
        0x02 if val.len() >= 20 => {
            let mut oct = [0u8; 16];
            oct.copy_from_slice(&val[4..20]);
            if xor {
                for (i, b) in oct[..4].iter_mut().enumerate() {
                    *b ^= magic_bytes[i];
                }
                for (i, b) in oct[4..16].iter_mut().enumerate() {
                    *b ^= expected_txid[i];
                }
            }
            IpAddr::V6(Ipv6Addr::from(oct))
        }
        _ => return None,
    };

    if ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    Some(SocketAddr::new(ip, port))
}

/// Decodes an RFC 5389 STUN Binding Success Response matching `RFC5389_MAGIC_COOKIE` and
/// `expected_txid`, preferring `XOR-MAPPED-ADDRESS` (`0x0020`) with fallback to `MAPPED-ADDRESS` (`0x0001`).
pub fn decode_rfc5389_binding_response(
    pkt: &[u8],
    expected_txid: &[u8; 12],
) -> Option<SocketAddr> {
    if !looks_like_rfc5389_binding_response(pkt) || &pkt[8..20] != expected_txid {
        return None;
    }
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let body_end = 20usize.checked_add(msg_len)?;
    if body_end > pkt.len() {
        return None;
    }

    let mut pos = 20usize;
    let mut mapped_fallback: Option<SocketAddr> = None;
    while pos + 4 <= body_end {
        let attr_type = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let attr_len = u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]) as usize;
        pos += 4;
        let Some(val_end) = pos.checked_add(attr_len) else {
            break;
        };
        if val_end > body_end {
            break;
        }
        let val = &pkt[pos..val_end];
        match attr_type {
            STUN_ATTR_XOR_MAPPED_ADDRESS => {
                if let Some(sa) = decode_mapped_attr_value(val, expected_txid, true) {
                    return Some(sa);
                }
            }
            STUN_ATTR_MAPPED_ADDRESS if mapped_fallback.is_none() => {
                mapped_fallback = decode_mapped_attr_value(val, expected_txid, false);
            }
            _ => {}
        }
        let padded = (attr_len + 3) & !3;
        pos = match pos.checked_add(padded) {
            Some(next) => next,
            None => break,
        };
    }
    mapped_fallback
}

/// Classifies `NatType` and `port_delta` from observed `(responder_ip, mapped_addr, is_rps)` pairs
/// gathered on the same UDP socket.
pub fn classify_nat_observations(samples: &[(IpAddr, SocketAddr, bool)]) -> StunDiscovery {
    let mut seen_ips: Vec<(IpAddr, SocketAddr, bool)> = Vec::new();
    for &(resp_ip, mapped, is_rps) in samples {
        if !seen_ips.iter().any(|(ip, _, _)| *ip == resp_ip) {
            seen_ips.push((resp_ip, mapped, is_rps));
        }
    }
    if seen_ips.is_empty() {
        return StunDiscovery::default();
    }

    let primary = seen_ips
        .iter()
        .find(|(_, _, is_rps)| *is_rps)
        .or_else(|| seen_ips.first())
        .map(|(_, addr, _)| *addr);

    if seen_ips.len() == 1 {
        return StunDiscovery {
            mapped_addr: primary,
            nat_type: NatType::Unknown,
            port_delta: None,
        };
    }

    let first_mapped = seen_ips[0].1;
    let all_same = seen_ips.iter().all(|(_, addr, _)| *addr == first_mapped);
    if all_same {
        return StunDiscovery {
            mapped_addr: primary,
            nat_type: NatType::Cone,
            port_delta: Some(0),
        };
    }

    let mut best_delta: Option<i32> = None;
    for pair in seen_ips.windows(2) {
        let p_a = pair[0].1.port() as i32;
        let p_b = pair[1].1.port() as i32;
        let d = p_b - p_a;
        if d != 0 && d.abs() <= 64 && best_delta.is_none_or(|prev| d.abs() < prev.abs()) {
            best_delta = Some(d);
        }
    }

    StunDiscovery {
        mapped_addr: seen_ips.last().map(|(_, addr, _)| *addr).or(primary),
        nat_type: NatType::Symmetric,
        port_delta: best_delta,
    }
}

#[derive(Clone, Copy)]
enum TxKey {
    Rps([u8; 8]),
    Rfc5389([u8; 12]),
}

impl PartialEq for TxKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Rps(a), Self::Rps(b)) => a == b,
            (Self::Rfc5389(a), Self::Rfc5389(b)) => a == b,
            _ => false,
        }
    }
}

struct PendingTarget {
    addr: SocketAddr,
    is_rps: bool,
    txid: TxKey,
    packet: Vec<u8>,
    replied: bool,
}

impl PendingTarget {
    fn new(addr: SocketAddr, is_rps: bool) -> Self {
        if is_rps {
            let mut txid = [0u8; 8];
            rand::rngs::OsRng.fill_bytes(&mut txid);
            let pkt = crate::lan::encode_stun_request(txid).to_vec();
            Self {
                addr,
                is_rps: true,
                txid: TxKey::Rps(txid),
                packet: pkt,
                replied: false,
            }
        } else {
            let mut txid = [0u8; 12];
            rand::rngs::OsRng.fill_bytes(&mut txid);
            let pkt = encode_rfc5389_binding_request(txid).to_vec();
            Self {
                addr,
                is_rps: false,
                txid: TxKey::Rfc5389(txid),
                packet: pkt,
                replied: false,
            }
        }
    }

    fn decode_reply(&self, pkt: &[u8]) -> Option<SocketAddr> {
        match self.txid {
            TxKey::Rps(id) => crate::lan::decode_stun_response(pkt, id),
            TxKey::Rfc5389(id) => decode_rfc5389_binding_response(pkt, &id),
        }
    }
}

pub(crate) enum StunTransport<'a> {
    Demux {
        demux: &'a crate::lan::LanProbeDemuxSocket,
        rx: mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>)>,
        _sink_guard: crate::lan::DemuxStunSinkGuard<'a>,
    },
    Udp(&'a UdpSocket),
}

impl<'a> StunTransport<'a> {
    async fn send_packet(&self, payload: &[u8], dst: SocketAddr) {
        match self {
            Self::Demux { demux, .. } => {
                let _ = demux.send_raw(payload, dst);
            }
            Self::Udp(sock) => {
                let _ = sock.send_to(payload, dst).await;
            }
        }
    }

    async fn recv_packet(&mut self, buf: &mut [u8]) -> Option<(SocketAddr, usize, Option<Vec<u8>>)> {
        match self {
            Self::Demux { rx, .. } => {
                let (addr, vec) = rx.recv().await?;
                Some((addr, vec.len(), Some(vec)))
            }
            Self::Udp(sock) => loop {
                match sock.recv_from(buf).await {
                    Ok((len, addr)) => return Some((addr, len, None)),
                    Err(e) if crate::lan::is_ignorable_udp_probe_error(&e) => continue,
                    Err(_) => return None,
                }
            },
        }
    }
}

const MAX_RESOLVED_ADDRS_PER_HOST: usize = 2;

async fn collect_join_set_bounded<T: 'static>(
    mut futs: tokio::task::JoinSet<Vec<T>>,
    timeout: Duration,
) -> Vec<T> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, futs.join_next()).await {
            Ok(Some(Ok(items))) => out.extend(items),
            Ok(Some(Err(_))) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    // Dropping `futs` cancels any stalled tasks immediately while preserving fast completions.
    out
}

async fn resolve_host_list_bounded(
    hosts: Vec<(String, bool)>,
    family_v6: bool,
    timeout: Duration,
) -> Vec<(SocketAddr, bool)> {
    if hosts.is_empty() || timeout.is_zero() {
        return Vec::new();
    }
    let mut futs = tokio::task::JoinSet::new();
    for (host, is_rps) in hosts {
        futs.spawn(async move {
            let mut found = Vec::with_capacity(MAX_RESOLVED_ADDRS_PER_HOST);
            if let Ok(addrs) = tokio::net::lookup_host(host.trim()).await {
                for sa in addrs {
                    if sa.is_ipv6() == family_v6 {
                        found.push((sa, is_rps));
                        if found.len() >= MAX_RESOLVED_ADDRS_PER_HOST {
                            break;
                        }
                    }
                }
            }
            found
        });
    }
    collect_join_set_bounded(futs, timeout).await
}

/// Runs parallel RPS + RFC 5389 STUN discovery on `transport` within `budget` (default 450ms),
/// bounding DNS lookup to `<= 250ms` and issuing a single retry at `150ms`.
pub(crate) async fn discover_stun_parallel(
    mut transport: StunTransport<'_>,
    family_v6: bool,
    relay_quic_addr: Option<&str>,
    stun_servers: &[String],
    budget: Duration,
) -> StunDiscovery {
    let started = Instant::now();
    let deadline = started + budget;
    let retry_at = started + DEFAULT_STUN_RETRY_DELAY.min(budget);
    let dns_budget = DEFAULT_STUN_DNS_TIMEOUT.min(budget);

    let mut targets: Vec<PendingTarget> = Vec::new();
    let mut seen_addrs: HashSet<SocketAddr> = HashSet::new();
    let mut to_resolve: Vec<(String, bool)> = Vec::new();

    if let Some(raw) = relay_quic_addr {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Ok(sa) = trimmed.parse::<SocketAddr>() {
                if sa.is_ipv6() == family_v6 && seen_addrs.insert(sa) {
                    targets.push(PendingTarget::new(sa, true));
                }
            } else {
                to_resolve.push((trimmed.to_owned(), true));
            }
        }
    }

    for srv in stun_servers {
        let trimmed = srv.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(sa) = trimmed.parse::<SocketAddr>() {
            if sa.is_ipv6() == family_v6 && seen_addrs.insert(sa) {
                targets.push(PendingTarget::new(sa, false));
            }
        } else {
            to_resolve.push((trimmed.to_owned(), false));
        }
    }

    for t in &targets {
        transport.send_packet(&t.packet, t.addr).await;
    }

    let dns_fut = resolve_host_list_bounded(to_resolve, family_v6, dns_budget);
    tokio::pin!(dns_fut);
    let mut dns_done = false;
    let mut retried = false;
    let mut observations: Vec<(IpAddr, SocketAddr, bool)> = Vec::new();
    let mut udp_buf = [0u8; 512];

    loop {
        let distinct_ips: HashSet<IpAddr> = observations.iter().map(|(ip, _, _)| *ip).collect();
        let all_targets_done = dns_done && !targets.is_empty() && targets.iter().all(|t| t.replied);
        let rps_satisfied =
            relay_quic_addr.is_none() || observations.iter().any(|(_, _, is_rps)| *is_rps);
        if (distinct_ips.len() >= 2 && rps_satisfied) || all_targets_done {
            break;
        }
        let now = Instant::now();
        if now >= deadline || (dns_done && targets.is_empty()) {
            break;
        }

        tokio::select! {
            biased;
            resolved = &mut dns_fut, if !dns_done => {
                dns_done = true;
                for (sa, is_rps) in resolved {
                    let cap = if is_rps { 10 } else { 8 };
                    if seen_addrs.insert(sa) && targets.len() < cap {
                        let t = PendingTarget::new(sa, is_rps);
                        transport.send_packet(&t.packet, t.addr).await;
                        targets.push(t);
                    }
                }
            }
            pkt = transport.recv_packet(&mut udp_buf) => {
                let Some((peer_addr, len, owned)) = pkt else {
                    break;
                };
                let slice = match owned.as_deref() {
                    Some(v) => v,
                    None => &udp_buf[..len],
                };
                for t in &mut targets {
                    if t.replied {
                        continue;
                    }
                    if let Some(mapped) = t.decode_reply(slice) {
                        t.replied = true;
                        observations.push((peer_addr.ip(), mapped, t.is_rps));
                        break;
                    }
                }
            }
            _ = tokio::time::sleep_until(retry_at), if !retried && retry_at < deadline => {
                retried = true;
                for t in &targets {
                    if !t.replied {
                        transport.send_packet(&t.packet, t.addr).await;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                break;
            }
        }
    }

    classify_nat_observations(&observations)
}

/// Discovers mapped public address and NAT mapping behavior on an arbitrary raw UDP socket.
pub async fn discover_stun_on_udp_socket(
    sock: &UdpSocket,
    family_v6: bool,
    relay_quic_addr: Option<&str>,
    stun_servers: &[String],
    budget: Duration,
) -> StunDiscovery {
    discover_stun_parallel(
        StunTransport::Udp(sock),
        family_v6,
        relay_quic_addr,
        stun_servers,
        budget,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_rfc5389_xor_response(txid: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(48);
        pkt.extend_from_slice(&STUN_MSG_BINDING_RESPONSE.to_be_bytes());
        let attr_val_len: u16 = match mapped {
            SocketAddr::V4(_) => 8,
            SocketAddr::V6(_) => 20,
        };
        pkt.extend_from_slice(&(4 + attr_val_len).to_be_bytes());
        pkt.extend_from_slice(&RFC5389_MAGIC_COOKIE.to_be_bytes());
        pkt.extend_from_slice(&txid);
        pkt.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        pkt.extend_from_slice(&attr_val_len.to_be_bytes());
        pkt.push(0);
        match mapped {
            SocketAddr::V4(v4) => {
                pkt.push(0x01);
                let xport = v4.port() ^ ((RFC5389_MAGIC_COOKIE >> 16) as u16);
                pkt.extend_from_slice(&xport.to_be_bytes());
                let mut ip = v4.ip().octets();
                let mb = RFC5389_MAGIC_COOKIE.to_be_bytes();
                for (b, m) in ip.iter_mut().zip(mb.iter()) {
                    *b ^= *m;
                }
                pkt.extend_from_slice(&ip);
            }
            SocketAddr::V6(v6) => {
                pkt.push(0x02);
                let xport = v6.port() ^ ((RFC5389_MAGIC_COOKIE >> 16) as u16);
                pkt.extend_from_slice(&xport.to_be_bytes());
                let mut ip = v6.ip().octets();
                let mb = RFC5389_MAGIC_COOKIE.to_be_bytes();
                for (b, m) in ip[..4].iter_mut().zip(mb.iter()) {
                    *b ^= *m;
                }
                for (b, t) in ip[4..16].iter_mut().zip(txid.iter()) {
                    *b ^= *t;
                }
                pkt.extend_from_slice(&ip);
            }
        }
        pkt
    }

    fn encode_rfc5389_mapped_fallback_response(txid: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(48);
        pkt.extend_from_slice(&STUN_MSG_BINDING_RESPONSE.to_be_bytes());
        let attr_val_len: u16 = match mapped {
            SocketAddr::V4(_) => 8,
            SocketAddr::V6(_) => 20,
        };
        pkt.extend_from_slice(&(4 + attr_val_len).to_be_bytes());
        pkt.extend_from_slice(&RFC5389_MAGIC_COOKIE.to_be_bytes());
        pkt.extend_from_slice(&txid);
        pkt.extend_from_slice(&STUN_ATTR_MAPPED_ADDRESS.to_be_bytes());
        pkt.extend_from_slice(&attr_val_len.to_be_bytes());
        pkt.push(0);
        match mapped {
            SocketAddr::V4(v4) => {
                pkt.push(0x01);
                pkt.extend_from_slice(&v4.port().to_be_bytes());
                pkt.extend_from_slice(&v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                pkt.push(0x02);
                pkt.extend_from_slice(&v6.port().to_be_bytes());
                pkt.extend_from_slice(&v6.ip().octets());
            }
        }
        pkt
    }

    #[test]
    fn rfc5389_encode_decode_v4_v6_xor_and_mapped_fallback() {
        let txid = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC];
        let req = encode_rfc5389_binding_request(txid);
        assert_eq!(req.len(), 20);
        assert_eq!(&req[0..4], &[0x00, 0x01, 0x00, 0x00]);
        assert_eq!(&req[4..8], &RFC5389_MAGIC_COOKIE.to_be_bytes());
        assert_eq!(&req[8..20], &txid);

        let v4: SocketAddr = "203.0.113.45:54321".parse().unwrap();
        let xor_v4 = encode_rfc5389_xor_response(txid, v4);
        assert_eq!(decode_rfc5389_binding_response(&xor_v4, &txid), Some(v4));

        let v6: SocketAddr = "[2400:3200:baba::1]:42000".parse().unwrap();
        let xor_v6 = encode_rfc5389_xor_response(txid, v6);
        assert_eq!(decode_rfc5389_binding_response(&xor_v6, &txid), Some(v6));

        let mapped_v4 = encode_rfc5389_mapped_fallback_response(txid, v4);
        assert_eq!(decode_rfc5389_binding_response(&mapped_v4, &txid), Some(v4));

        let mapped_v6 = encode_rfc5389_mapped_fallback_response(txid, v6);
        assert_eq!(decode_rfc5389_binding_response(&mapped_v6, &txid), Some(v6));

        // Wrong txid rejected
        let mut wrong_txid = txid;
        wrong_txid[0] ^= 0xFF;
        assert_eq!(decode_rfc5389_binding_response(&xor_v4, &wrong_txid), None);

        // Corrupted magic cookie rejected
        let mut bad_magic = xor_v4;
        bad_magic[4] ^= 0x01;
        assert_eq!(decode_rfc5389_binding_response(&bad_magic, &txid), None);
    }

    async fn spawn_mock_rfc5389_server(fixed_mapped: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            while let Ok((len, peer)) = sock.recv_from(&mut buf).await {
                if len >= 20
                    && buf[0..2] == STUN_MSG_BINDING_REQUEST.to_be_bytes()
                    && buf[4..8] == RFC5389_MAGIC_COOKIE.to_be_bytes()
                {
                    let mut txid = [0u8; 12];
                    txid.copy_from_slice(&buf[8..20]);
                    let resp = encode_rfc5389_xor_response(txid, fixed_mapped);
                    let _ = sock.send_to(&resp, peer).await;
                }
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn parallel_stun_classifies_cone_vs_symmetric_and_port_delta() {
        // Test Cone directly via distinct responder IPs + identical mapped address:
        let cone_obs = classify_nat_observations(&[
            ("1.1.1.1".parse().unwrap(), "203.0.113.9:40000".parse().unwrap(), false),
            ("8.8.8.8".parse().unwrap(), "203.0.113.9:40000".parse().unwrap(), false),
        ]);
        assert_eq!(cone_obs.nat_type, NatType::Cone);
        assert_eq!(cone_obs.port_delta, Some(0));
        assert_eq!(cone_obs.mapped_addr, Some("203.0.113.9:40000".parse().unwrap()));

        // Test Symmetric directly via distinct responder IPs + differing ports (+2 stride):
        let sym_obs = classify_nat_observations(&[
            ("1.1.1.1".parse().unwrap(), "203.0.113.9:40000".parse().unwrap(), false),
            ("8.8.8.8".parse().unwrap(), "203.0.113.9:40002".parse().unwrap(), false),
        ]);
        assert_eq!(sym_obs.nat_type, NatType::Symmetric);
        assert_eq!(sym_obs.port_delta, Some(2));
        assert_eq!(sym_obs.mapped_addr, Some("203.0.113.9:40002".parse().unwrap()));

        // End-to-end UDP Binding Request/Response against local mock RFC 5389 STUN server:
        let expected_mapped: SocketAddr = "198.51.100.77:51234".parse().unwrap();
        let (srv_addr, srv_task) = spawn_mock_rfc5389_server(expected_mapped).await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let disc = discover_stun_on_udp_socket(
            &client,
            false,
            None,
            &[srv_addr.to_string()],
            Duration::from_millis(300),
        )
        .await;
        assert_eq!(disc.mapped_addr, Some(expected_mapped));
        assert_eq!(disc.nat_type, NatType::Unknown);
        srv_task.abort();
    }

    #[tokio::test]
    async fn collect_join_set_bounded_preserves_fast_results_when_one_stalls() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let stalled_dropped = Arc::new(AtomicBool::new(false));
        let stalled_flag = Arc::clone(&stalled_dropped);

        let mut futs = tokio::task::JoinSet::new();
        futs.spawn(async move { vec![("192.0.2.10:3478".parse::<SocketAddr>().unwrap(), true)] });
        futs.spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            vec![("198.51.100.20:3478".parse::<SocketAddr>().unwrap(), false)]
        });
        futs.spawn(async move {
            let _guard = DropFlag(stalled_flag);
            tokio::time::sleep(Duration::from_secs(10)).await;
            vec![("203.0.113.99:3478".parse::<SocketAddr>().unwrap(), false)]
        });

        let t0 = Instant::now();
        let resolved = collect_join_set_bounded(futs, Duration::from_millis(120)).await;
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert_eq!(resolved.len(), 2, "fast resolutions MUST NOT be discarded when one stalls");
        assert!(resolved.iter().any(|(a, rps)| *rps && a.port() == 3478));

        tokio::task::yield_now().await;
        assert!(
            stalled_dropped.load(Ordering::Acquire),
            "stalled resolution task must be aborted promptly on JoinSet drop"
        );

        // Full-MTU greased packet must never trigger RFC 5389 response pre-filter.
        let mut fake_mtu = vec![0u8; 1200];
        fake_mtu[0..2].copy_from_slice(&STUN_MSG_BINDING_RESPONSE.to_be_bytes());
        fake_mtu[4..8].copy_from_slice(&RFC5389_MAGIC_COOKIE.to_be_bytes());
        assert!(!looks_like_rfc5389_binding_response(&fake_mtu));
    }
}
