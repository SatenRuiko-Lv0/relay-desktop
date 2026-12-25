use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use quinn::crypto::rustls::QuicClientConfig;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinSet;
use tokio::time::Instant;
use url::Url;

use core_proto::{
    Channel, RelayRegisterPacket, RelayRegisterPayload, RelayReply, RelayStatus,
    MAX_CONTROL_WIRE_RECORD_LEN, MAX_RELAY_REPLY_MSG_LEN, MAX_WIRE_RECORD_LEN,
    RELAY_REPLY_HEADER_LEN, RELAY_REPLY_MAGIC, RELAY_VERSION,
};

use crate::error::TransportError;
use crate::tls::{
    build_cached_quic_rustls_client_config, interleave_happy_eyeballs_addrs, is_local_host_str,
    is_local_ip,
};
use crate::traits::{
    wait_epoch_changed, wait_watch_true, ActiveWriteGuard, SendMetrics, StallMetrics, StallTracker,
    Transport, TransportConnectConfig, TransportKind, TransportMessage, RP_QUIC_ALPN,
};

const QUIC_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIC_ADDR_STAGGER: Duration = Duration::from_millis(120);
const QUIC_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(8);
const QUIC_MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(12);
const INITIAL_RECORD_BUF_CAP: usize = 8 * 1024;
const RECORD_READ_CHUNK_BYTES: usize = 16 * 1024;

fn extract_host_from_addr_str(addr_str: &str) -> &str {
    let trimmed = addr_str.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host;
        }
    }
    trimmed.rsplit_once(':').map(|(h, _)| h).unwrap_or(trimmed)
}

async fn resolve_quic_addrs(addr_str: &str) -> Result<Vec<SocketAddr>, TransportError> {
    let trimmed = addr_str.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Ok(vec![sock]);
    }
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host(trimmed)
        .await
        .map_err(|e| {
            TransportError::InvalidConfig(format!("cannot resolve quic_addr '{addr_str}': {e}"))
        })?
        .collect();
    if resolved.is_empty() {
        return Err(TransportError::InvalidConfig(format!(
            "quic_addr '{addr_str}' resolved to no addresses"
        )));
    }
    Ok(interleave_happy_eyeballs_addrs(resolved))
}

fn resolve_quic_server_name(config: &TransportConnectConfig, remote: SocketAddr) -> String {
    if let Some(explicit) = &config.quic_server_name {
        if !explicit.trim().is_empty() {
            return explicit.trim().to_owned();
        }
    }
    if let Ok(parsed) = Url::parse(&config.endpoint.wss_url) {
        if let Some(host) = parsed.host_str() {
            return host.trim_matches(['[', ']']).to_owned();
        }
    }
    remote.ip().to_string()
}

pub(crate) fn build_quic_endpoint(
    remote: SocketAddr,
    tls_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
) -> Result<quinn::Endpoint, TransportError> {
    let rustls_cfg =
        build_cached_quic_rustls_client_config(tls_sha256, allow_insecure_local, Some(RP_QUIC_ALPN))?;
    let quic_crypto = QuicClientConfig::try_from(rustls_cfg)
        .map_err(|e| TransportError::TlsVerification(format!("QUIC TLS config error: {e}")))?;

    let mut transport_cfg = quinn::TransportConfig::default();
    let mut bbr = quinn::congestion::BbrConfig::default();
    bbr.initial_window(512 * 1024);
    transport_cfg.congestion_controller_factory(Arc::new(bbr));
    transport_cfg.stream_receive_window((4 * 1024 * 1024u32).into());
    transport_cfg.receive_window((8 * 1024 * 1024u32).into());
    transport_cfg.send_window(8 * 1024 * 1024);
    transport_cfg.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
    transport_cfg.datagram_send_buffer_size(4 * 1024 * 1024);
    transport_cfg.keep_alive_interval(Some(Duration::from_secs(5)));
    transport_cfg.max_idle_timeout(Some(
        Duration::from_secs(20)
            .try_into()
            .map_err(|e| TransportError::Quic(format!("invalid idle timeout: {e}")))?,
    ));

    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(Arc::new(transport_cfg));

    let bind_addr: SocketAddr = if remote.is_ipv6() {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let std_sock = std::net::UdpSocket::bind(bind_addr)?;
    let _ = std_sock.set_nonblocking(true);
    crate::lan::configure_high_throughput_udp_socket(&std_sock);
    let runtime = quinn::default_runtime()
        .ok_or_else(|| TransportError::Quic("no active tokio runtime for QuicTransport".into()))?;
    let mut endpoint = quinn::Endpoint::new(quinn::EndpointConfig::default(), None, std_sock, runtime)?;
    endpoint.set_default_client_config(client_cfg);
    Ok(endpoint)
}

async fn read_raw_relay_reply(recv: &mut quinn::RecvStream) -> Result<RelayReply, TransportError> {
    let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
    recv.read_exact(&mut hdr).await.map_err(|e| match e {
        quinn::ReadExactError::FinishedEarly(_) => TransportError::Closed,
        quinn::ReadExactError::ReadError(err) => TransportError::Quic(err.to_string()),
    })?;

    if hdr[0..2] != RELAY_REPLY_MAGIC {
        return Err(core_proto::ProtoError::InvalidMagic.into());
    }
    if hdr[2] != RELAY_VERSION {
        return Err(core_proto::ProtoError::UnsupportedVersion(hdr[2]).into());
    }

    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    if msg_len > MAX_RELAY_REPLY_MSG_LEN {
        return Err(core_proto::ProtoError::OversizedPayload {
            len: msg_len,
            max: MAX_RELAY_REPLY_MSG_LEN,
        }
        .into());
    }

    let mut full = Vec::with_capacity(RELAY_REPLY_HEADER_LEN + msg_len);
    full.extend_from_slice(&hdr);
    if msg_len > 0 {
        let mut tail = vec![0u8; msg_len];
        recv.read_exact(&mut tail).await.map_err(|e| match e {
            quinn::ReadExactError::FinishedEarly(_) => TransportError::Closed,
            quinn::ReadExactError::ReadError(err) => TransportError::Quic(err.to_string()),
        })?;
        full.extend_from_slice(&tail);
    }

    Ok(RelayReply::decode(&full)?)
}

/// Cancellation-safe incremental reader for `[u32 BE len][bytes]` QUIC stream records.
///
/// Preserves partially received header/body bytes across `tokio::select!` cancellations so
/// interrupting `recv()` never corrupts stream framing, and grows `body_buf` progressively as
/// actual bytes arrive so a 4-byte oversized length header cannot pre-allocate 16 MiB upfront.
pub(crate) struct QuicRecvState {
    stream: quinn::RecvStream,
    max_record_len: usize,
    len_buf: [u8; 4],
    len_pos: usize,
    target_len: Option<usize>,
    body_buf: Vec<u8>,
}

impl QuicRecvState {
    pub(crate) fn new(stream: quinn::RecvStream) -> Self {
        Self::new_with_max(stream, MAX_WIRE_RECORD_LEN)
    }

    pub(crate) fn new_with_max(stream: quinn::RecvStream, max_record_len: usize) -> Self {
        Self {
            stream,
            max_record_len,
            len_buf: [0u8; 4],
            len_pos: 0,
            target_len: None,
            body_buf: Vec::new(),
        }
    }

    pub(crate) async fn read_record(&mut self) -> Result<Vec<u8>, TransportError> {
        if self.target_len.is_none() {
            while self.len_pos < 4 {
                match self.stream.read(&mut self.len_buf[self.len_pos..]).await {
                    Ok(Some(n)) => self.len_pos += n,
                    Ok(None) => return Err(TransportError::Closed),
                    Err(e) => return Err(TransportError::Quic(e.to_string())),
                }
            }
            let len = u32::from_be_bytes(self.len_buf) as usize;
            if len > self.max_record_len {
                self.len_pos = 0;
                return Err(core_proto::ProtoError::OversizedPayload {
                    len,
                    max: self.max_record_len,
                }
                .into());
            }
            self.target_len = Some(len);
            self.body_buf = if len > 0 {
                Vec::with_capacity(len.min(INITIAL_RECORD_BUF_CAP))
            } else {
                Vec::new()
            };
        }

        let len = self.target_len.unwrap_or(0);
        struct TruncateOnDrop<'a> {
            buf: &'a mut Vec<u8>,
            len: usize,
        }
        impl Drop for TruncateOnDrop<'_> {
            fn drop(&mut self) {
                self.buf.truncate(self.len);
            }
        }
        while self.body_buf.len() < len {
            let cur = self.body_buf.len();
            let remaining = len - cur;
            let step = remaining.min(RECORD_READ_CHUNK_BYTES);
            self.body_buf.resize(cur + step, 0);
            let mut guard = TruncateOnDrop {
                buf: &mut self.body_buf,
                len: cur,
            };
            match self.stream.read(&mut guard.buf[cur..cur + step]).await {
                Ok(Some(n)) => guard.len = cur + n,
                Ok(None) => return Err(TransportError::Closed),
                Err(e) => return Err(TransportError::Quic(e.to_string())),
            }
        }

        let out = std::mem::take(&mut self.body_buf);
        self.len_pos = 0;
        self.target_len = None;
        Ok(out)
    }

    pub(crate) fn stop(&mut self, code: quinn::VarInt) {
        let _ = self.stream.stop(code);
    }
}

pub(crate) fn spawn_datagram_fec_reader(
    connection: quinn::Connection,
    mut closed_rx: watch::Receiver<bool>,
) -> (mpsc::Receiver<Bytes>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(64);
    let handle = tokio::spawn(async move {
        let mut reasm = crate::udp_fec::FecReassembler::new();
        loop {
            if *closed_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = wait_watch_true(&mut closed_rx) => break,
                res = connection.read_datagram() => {
                    match res {
                        Ok(pkt) => {
                            if let Some(msg) = reasm.push_datagram(&pkt, std::time::Instant::now()) {
                                if tx.try_send(msg).is_err() {
                                    tracing::trace!("dropped reassembled datagram due to full queue");
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });
    (rx, handle)
}

pub(crate) fn send_fec_datagrams_with_mode(
    connection: &quinn::Connection,
    msg_id: u32,
    record: &[u8],
    fec_mode: core_proto::FecMode,
    high_redundancy: bool,
) -> Result<bool, TransportError> {
    let Some(max_dgram) = connection.max_datagram_size() else {
        return Ok(false);
    };
    let parity_pct = match fec_mode {
        core_proto::FecMode::Off => 0,
        core_proto::FecMode::Always => if high_redundancy { 25 } else { 15 },
        core_proto::FecMode::Auto => if high_redundancy { 15 } else { 0 },
    };
    let Some(shards) =
        crate::udp_fec::encode_fec_datagrams_with_parity_pct(msg_id, record, max_dgram, parity_pct)
    else {
        return Ok(false);
    };
    for (idx, shard) in shards.into_iter().enumerate() {
        match connection.send_datagram(Bytes::from(shard)) {
            Ok(()) => {}
            Err(quinn::SendDatagramError::TooLarge)
            | Err(quinn::SendDatagramError::Disabled)
            | Err(quinn::SendDatagramError::UnsupportedByPeer) => {
                if idx == 0 {
                    return Ok(false);
                }
                return Ok(true);
            }
            Err(quinn::SendDatagramError::ConnectionLost(e)) => {
                return Err(TransportError::Quic(e.to_string()));
            }
        }
    }
    Ok(true)
}

pub(crate) fn send_fec_datagrams_on_conn(
    connection: &quinn::Connection,
    msg_id: u32,
    record: &[u8],
    high_redundancy: bool,
) -> Result<bool, TransportError> {
    send_fec_datagrams_with_mode(
        connection,
        msg_id,
        record,
        core_proto::FecMode::Auto,
        high_redundancy,
    )
}

pub(crate) struct QuicMediaReceiver {
    pub(crate) stream: QuicRecvState,
    pub(crate) dgram_rx: Option<mpsc::Receiver<Bytes>>,
}

impl QuicMediaReceiver {
    pub(crate) fn new(stream: quinn::RecvStream, dgram_rx: Option<mpsc::Receiver<Bytes>>) -> Self {
        Self {
            stream: QuicRecvState::new(stream),
            dgram_rx,
        }
    }

    pub(crate) async fn read_next(&mut self) -> Result<Vec<u8>, TransportError> {
        if let Some(ref mut rx) = self.dgram_rx {
            tokio::select! {
                biased;
                msg = rx.recv() => {
                    if let Some(bytes) = msg {
                        return Ok(bytes.to_vec());
                    }
                    self.dgram_rx = None;
                    self.stream.read_record().await
                }
                rec = self.stream.read_record() => rec,
            }
        } else {
            self.stream.read_record().await
        }
    }

    pub(crate) fn stop(&mut self, code: quinn::VarInt) {
        self.dgram_rx = None;
        self.stream.stop(code);
    }
}

/// Single-connection QUIC transport (`quinn` + `ring`, ALPN `b"rp-quic-v1"`)
/// multiplexing `Channel::Control` and `Channel::Media` over two bidirectional streams,
/// plus optional RFC 9221 unreliable UDP datagrams with Cauchy RS-FEC for Media frames.
pub struct QuicTransport {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    config: TransportConnectConfig,
    initial_control_status: RelayStatus,
    initial_peer_conn_id: Option<u64>,
    media_conn_id_override: AtomicU64,
    dgram_msg_seq: AtomicU32,
    ctrl_tx: Mutex<Option<quinn::SendStream>>,
    ctrl_rx: Mutex<Option<QuicRecvState>>,
    media_tx: Mutex<Option<quinn::SendStream>>,
    media_rx: Mutex<Option<QuicMediaReceiver>>,
    dgram_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    media_init_lock: Mutex<()>,
    media_open: AtomicBool,
    media_epoch: AtomicU64,
    media_cancel_tx: watch::Sender<u64>,
    _media_cancel_rx: watch::Receiver<u64>,
    ctrl_closed_tx: watch::Sender<bool>,
    _ctrl_closed_rx: watch::Receiver<bool>,
    media_closed_tx: watch::Sender<bool>,
    _media_closed_rx: watch::Receiver<bool>,
    ctrl_stall: Arc<StallTracker>,
    media_stall: Arc<StallTracker>,
}

pub(crate) struct DialedQuicControl {
    config: TransportConnectConfig,
    endpoint: quinn::Endpoint,
    pub(crate) connection: quinn::Connection,
    zero_rtt_accepted: Option<quinn::ZeroRttAccepted>,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

type QuicConnectOutcome =
    Result<(quinn::Endpoint, quinn::Connection, Option<quinn::ZeroRttAccepted>), TransportError>;

async fn connect_single_quic_addr(
    remote: SocketAddr,
    server_name: String,
    tls_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
    allow_0rtt: bool,
) -> QuicConnectOutcome {
    let endpoint = build_quic_endpoint(remote, tls_sha256, allow_insecure_local)?;
    let connecting = endpoint
        .connect(remote, &server_name)
        .map_err(|e| TransportError::Quic(e.to_string()))?;
    let (connection, zero_rtt_accepted) = if allow_0rtt {
        match connecting.into_0rtt() {
            Ok((conn, z)) => (conn, Some(z)),
            Err(connecting) => {
                let conn = tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, connecting)
                    .await
                    .map_err(|_| TransportError::Timeout {
                        stage: "quic_connect",
                        timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
                    })?
                    .map_err(|e| TransportError::Quic(e.to_string()))?;
                (conn, None)
            }
        }
    } else {
        // Multi-address Happy Eyeballs racing must confirm real reachability before declaring
        // a winner; otherwise a cached TLS 1.3 ticket would let `into_0rtt()` return locally at
        // t=0ms on a blackholed IPv6 path and abort IPv4 fallback.
        let conn = tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, connecting)
            .await
            .map_err(|_| TransportError::Timeout {
                stage: "quic_connect",
                timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
            })?
            .map_err(|e| TransportError::Quic(e.to_string()))?;
        (conn, None)
    };

    if tls_sha256.is_none()
        && allow_insecure_local
        && !is_local_ip(connection.remote_address().ip())
    {
        connection.close(0u32.into(), b"insecure_non_local_rejected");
        return Err(TransportError::InsecureNonLocalRejected(
            connection.remote_address().ip().to_string(),
        ));
    }

    Ok((endpoint, connection, zero_rtt_accepted))
}

async fn connect_across_addrs(
    addrs: &[SocketAddr],
    config: &TransportConnectConfig,
    allow_single_0rtt: bool,
) -> QuicConnectOutcome {
    if addrs.len() == 1 {
        let remote = addrs[0];
        let server_name = resolve_quic_server_name(config, remote);
        return connect_single_quic_addr(
            remote,
            server_name,
            config.endpoint.tls_sha256,
            config.endpoint.allow_insecure_local,
            allow_single_0rtt,
        )
        .await;
    }

    let mut join_set: JoinSet<QuicConnectOutcome> = JoinSet::new();
    let mut last_err: Option<TransportError> = None;

    for (idx, &remote) in addrs.iter().enumerate() {
        let server_name = resolve_quic_server_name(config, remote);
        let tls_sha256 = config.endpoint.tls_sha256;
        let allow_insecure = config.endpoint.allow_insecure_local;
        join_set.spawn(async move {
            connect_single_quic_addr(remote, server_name, tls_sha256, allow_insecure, false).await
        });

        if idx + 1 < addrs.len() {
            let stagger = tokio::time::sleep(QUIC_ADDR_STAGGER);
            tokio::pin!(stagger);
            tokio::select! {
                biased;
                joined = join_set.join_next() => {
                    match joined {
                        Some(Ok(Ok(pair))) => {
                            join_set.abort_all();
                            return Ok(pair);
                        }
                        Some(Ok(Err(e @ TransportError::InsecureNonLocalRejected(_)))) => {
                            join_set.abort_all();
                            return Err(e);
                        }
                        Some(Ok(Err(e))) => {
                            last_err = Some(e);
                        }
                        Some(Err(e)) => {
                            last_err = Some(TransportError::Quic(e.to_string()));
                        }
                        None => {}
                    }
                }
                _ = &mut stagger => {}
            }
        }
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(pair)) => {
                join_set.abort_all();
                return Ok(pair);
            }
            Ok(Err(e @ TransportError::InsecureNonLocalRejected(_))) => {
                join_set.abort_all();
                return Err(e);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(e) => last_err = Some(TransportError::Quic(e.to_string())),
        }
    }

    Err(last_err.unwrap_or_else(|| TransportError::Quic("no QUIC addresses succeeded".into())))
}

impl QuicTransport {
    /// Phase A: resolves `quic_addr`, completes QUIC handshake across candidate addresses, and
    /// opens the Control bi-stream without sending `"RP"`.
    pub(crate) async fn dial_control(
        config: TransportConnectConfig,
    ) -> Result<DialedQuicControl, TransportError> {
        Self::dial_control_inner(config, true).await
    }

    /// Phase A variant disabling 0-RTT so Auto hedging never leaks a blackholed cached ticket
    /// into `Registering`.
    pub(crate) async fn dial_control_no_0rtt(
        config: TransportConnectConfig,
    ) -> Result<DialedQuicControl, TransportError> {
        Self::dial_control_inner(config, false).await
    }

    async fn dial_control_inner(
        config: TransportConnectConfig,
        allow_single_0rtt: bool,
    ) -> Result<DialedQuicControl, TransportError> {
        config.endpoint.validate()?;
        let quic_addr = config
            .endpoint
            .quic_addr
            .as_deref()
            .ok_or_else(|| TransportError::InvalidConfig("quic_addr is required for QUIC".into()))?;
        let addrs = resolve_quic_addrs(quic_addr).await?;
        Self::dial_control_with_addrs_inner(config, addrs, allow_single_0rtt).await
    }

    pub(crate) async fn dial_control_with_addrs(
        config: TransportConnectConfig,
        addrs: Vec<SocketAddr>,
    ) -> Result<DialedQuicControl, TransportError> {
        Self::dial_control_with_addrs_inner(config, addrs, true).await
    }

    async fn dial_control_with_addrs_inner(
        config: TransportConnectConfig,
        addrs: Vec<SocketAddr>,
        allow_single_0rtt: bool,
    ) -> Result<DialedQuicControl, TransportError> {
        config.endpoint.validate()?;
        if addrs.is_empty() {
            return Err(TransportError::InvalidConfig(
                "quic addrs list must not be empty".into(),
            ));
        }

        if config.endpoint.tls_sha256.is_none() && config.endpoint.allow_insecure_local {
            for &addr in &addrs {
                let server_name = resolve_quic_server_name(&config, addr);
                if !is_local_host_str(&server_name) {
                    return Err(TransportError::InsecureNonLocalRejected(server_name));
                }
            }
            if let Some(quic_addr) = config.endpoint.quic_addr.as_deref() {
                let raw_host = extract_host_from_addr_str(quic_addr);
                if !is_local_host_str(raw_host) {
                    return Err(TransportError::InsecureNonLocalRejected(
                        raw_host.to_owned(),
                    ));
                }
            }
            for addr in &addrs {
                if !is_local_ip(addr.ip()) {
                    return Err(TransportError::InsecureNonLocalRejected(
                        addr.ip().to_string(),
                    ));
                }
            }
        }

        let (endpoint, connection, zero_rtt_accepted) =
            connect_across_addrs(&addrs, &config, allow_single_0rtt).await?;

        let (send, recv) = tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, connection.open_bi())
            .await
            .map_err(|_| {
                connection.close(0u32.into(), b"quic_open_bi_timeout");
                TransportError::Timeout {
                    stage: "quic_open_bi",
                    timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
                }
            })?
            .map_err(|e| TransportError::Quic(e.to_string()))?;

        Ok(DialedQuicControl {
            config,
            endpoint,
            connection,
            zero_rtt_accepted,
            send,
            recv,
        })
    }

    /// Phase B: sends `"RP"` and reads initial `"RR"` on an already-connected QUIC Control stream,
    /// seamlessly retrying on a fresh 1-RTT stream if a 0-RTT attempt was rejected by the server.
    pub(crate) async fn finish_control_registration(
        dialed: DialedQuicControl,
    ) -> Result<Self, TransportError> {
        let DialedQuicControl {
            config,
            endpoint,
            connection,
            zero_rtt_accepted,
            mut send,
            mut recv,
        } = dialed;

        let reg = RelayRegisterPacket {
            role: config.role,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: config.room_id.clone(),
                relay_token: config.endpoint.relay_token.clone(),
                conn_id: config.conn_id,
            },
        };
        let reg_bytes = reg.encode()?;

        let first_attempt = tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, async {
            send.write_all(&reg_bytes)
                .await
                .map_err(|e| TransportError::Quic(e.to_string()))?;
            read_raw_relay_reply(&mut recv).await
        })
        .await;

        let reply = match first_attempt {
            Ok(Ok(r)) => r,
            Err(_) => {
                // Do not double the timeout (5s + 5s = 10s) on a dead/blackholed 0-RTT path.
                connection.close(0u32.into(), b"quic_register_timeout");
                return Err(TransportError::Timeout {
                    stage: "quic_register_reply",
                    timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
                });
            }
            Ok(Err(first_err)) => {
                if let Some(z) = zero_rtt_accepted {
                    // Server rejected 0-RTT early data; wait for 1-RTT handshake completion and
                    // re-send `"RP"` once on a fresh bidirectional stream.
                    let accepted = tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, z)
                        .await
                        .map_err(|_| {
                            connection.close(0u32.into(), b"quic_1rtt_fallback_timeout");
                            TransportError::Timeout {
                                stage: "quic_1rtt_fallback",
                                timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
                            }
                        })?;
                    tracing::debug!(zero_rtt_accepted = accepted, "retrying QUIC Control registration on 1-RTT stream");
                    if connection.close_reason().is_some() {
                        return Err(first_err);
                    }
                    let (mut s2, mut r2) =
                        tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, connection.open_bi())
                            .await
                            .map_err(|_| {
                                connection.close(0u32.into(), b"quic_open_bi_retry_timeout");
                                TransportError::Timeout {
                                    stage: "quic_open_bi_retry",
                                    timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
                                }
                            })?
                            .map_err(|e| TransportError::Quic(e.to_string()))?;
                    let r = tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, async {
                        s2.write_all(&reg_bytes)
                            .await
                            .map_err(|e| TransportError::Quic(e.to_string()))?;
                        read_raw_relay_reply(&mut r2).await
                    })
                    .await
                    .map_err(|_| {
                        connection.close(0u32.into(), b"quic_register_retry_timeout");
                        TransportError::Timeout {
                            stage: "quic_register_retry_reply",
                            timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
                        }
                    })??;
                    send = s2;
                    recv = r2;
                    r
                } else {
                    return Err(first_err);
                }
            }
        };

        match reply.status {
            RelayStatus::AuthRejected => {
                connection.close(0u32.into(), b"relay_auth_rejected");
                return Err(TransportError::RelayAuthRejected {
                    reason: reply.reason,
                });
            }
            RelayStatus::PeerPaired | RelayStatus::RegisteredWaiting => {}
            other => {
                connection.close(0u32.into(), b"unexpected_relay_status");
                return Err(TransportError::UnexpectedRelayStatus {
                    status: other,
                    reason: reply.reason,
                });
            }
        };

        let initial_peer_conn_id = reply.peer_conn_id();
        let (ctrl_closed_tx, _ctrl_closed_rx) = watch::channel(false);
        let (media_closed_tx, _media_closed_rx) = watch::channel(true);
        let (media_cancel_tx, _media_cancel_rx) = watch::channel(0u64);

        Ok(Self {
            endpoint,
            connection,
            config,
            initial_control_status: reply.status,
            initial_peer_conn_id,
            media_conn_id_override: AtomicU64::new(initial_peer_conn_id.unwrap_or(0)),
            dgram_msg_seq: AtomicU32::new(1),
            ctrl_tx: Mutex::new(Some(send)),
            ctrl_rx: Mutex::new(Some(QuicRecvState::new_with_max(
                recv,
                MAX_CONTROL_WIRE_RECORD_LEN,
            ))),
            media_tx: Mutex::new(None),
            media_rx: Mutex::new(None),
            dgram_task: Mutex::new(None),
            media_init_lock: Mutex::new(()),
            media_open: AtomicBool::new(false),
            media_epoch: AtomicU64::new(0),
            media_cancel_tx,
            _media_cancel_rx,
            ctrl_closed_tx,
            _ctrl_closed_rx,
            media_closed_tx,
            _media_closed_rx,
            ctrl_stall: Arc::new(StallTracker::new()),
            media_stall: Arc::new(StallTracker::new()),
        })
    }

    /// Connects a QUIC session and opens `Channel::Control` (`"RP"`/`"RR"` raw stream preamble).
    /// After the single initial raw `"RR"` `RelayReply`, ALL subsequent Control records
    /// (including `PeerPaired` and post-handshake notices) use `[u32 BE len][bytes]` framing.
    pub async fn connect_control(config: TransportConnectConfig) -> Result<Self, TransportError> {
        let dialed = Self::dial_control(config).await?;
        Self::finish_control_registration(dialed).await
    }

    /// Connects `Channel::Control` using an explicit ordered list of resolved candidate addresses.
    pub async fn connect_control_with_addrs(
        config: TransportConnectConfig,
        addrs: Vec<SocketAddr>,
    ) -> Result<Self, TransportError> {
        let dialed = Self::dial_control_with_addrs(config, addrs).await?;
        Self::finish_control_registration(dialed).await
    }

    /// Returns the underlying `quinn::Connection`.
    pub fn connection(&self) -> &quinn::Connection {
        &self.connection
    }

    /// Returns the `TransportConnectConfig` used to open this QUIC session.
    pub fn connect_config(&self) -> &TransportConnectConfig {
        &self.config
    }
}

impl Drop for QuicTransport {
    fn drop(&mut self) {
        self.connection.close(0u32.into(), b"drop");
    }
}

#[async_trait]
impl Transport for QuicTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Quic
    }

    fn conn_id(&self) -> u64 {
        self.config.conn_id
    }

    fn initial_control_status(&self) -> RelayStatus {
        self.initial_control_status
    }

    fn initial_peer_conn_id(&self) -> Option<u64> {
        self.initial_peer_conn_id
    }

    fn set_media_conn_id(&self, conn_id: u64) {
        if conn_id != 0 {
            self.media_conn_id_override.store(conn_id, Ordering::Release);
        }
    }

    fn is_media_open(&self) -> bool {
        self.media_open.load(Ordering::Acquire)
    }

    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
        let max_len = match channel {
            Channel::Control => MAX_CONTROL_WIRE_RECORD_LEN,
            Channel::Media => MAX_WIRE_RECORD_LEN,
        };
        if record.len() > max_len {
            return Err(core_proto::ProtoError::OversizedPayload {
                len: record.len(),
                max: max_len,
            }
            .into());
        }

        let closed_err = || match channel {
            Channel::Control => TransportError::Closed,
            Channel::Media => TransportError::MediaNotOpen,
        };
        let (tx_lock, tracker, closed_tx, write_timeout, stage) = match channel {
            Channel::Control => (
                &self.ctrl_tx,
                &self.ctrl_stall,
                &self.ctrl_closed_tx,
                QUIC_CONTROL_WRITE_TIMEOUT,
                "quic_control_write",
            ),
            Channel::Media => {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                (
                    &self.media_tx,
                    &self.media_stall,
                    &self.media_closed_tx,
                    QUIC_MEDIA_WRITE_TIMEOUT,
                    "quic_media_write",
                )
            }
        };
        let mut closed_rx = closed_tx.subscribe();

        if *closed_rx.borrow() {
            return Err(closed_err());
        }

        let guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => return Err(closed_err()),
            g = tx_lock.lock() => g,
        };
        if *closed_rx.borrow() || guard.is_none() {
            return Err(closed_err());
        }

        let started = Instant::now();
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            if let Some(mut s) = taken {
                let _ = s.reset(0u32.into());
            }
            if channel == Channel::Media {
                self.media_open.store(false, Ordering::Release);
            }
            let _ = closed_tx.send(true);
        });
        let send = active_guard.get_mut().ok_or_else(closed_err)?;
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(closed_err()),
            timed = tokio::time::timeout(
                write_timeout,
                crate::tcp_relay::write_length_prefixed_vectored(send, record),
            ) => {
                match timed {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(TransportError::Quic(e.to_string())),
                    Err(_) => Err(TransportError::Timeout {
                        stage,
                        timeout_ms: write_timeout.as_millis() as u64,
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
        tracker.record(elapsed_ms);

        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }

    async fn send_media_unreliable(
        &self,
        record: &[u8],
        high_redundancy: bool,
    ) -> Result<SendMetrics, TransportError> {
        if !self.is_media_open() {
            return Err(TransportError::MediaNotOpen);
        }
        let msg_id = self.dgram_msg_seq.fetch_add(1, Ordering::Relaxed);
        if send_fec_datagrams_with_mode(
            &self.connection,
            msg_id,
            record,
            self.config.fec_mode,
            high_redundancy,
        )? {
            self.media_stall.record(0);
            return Ok(SendMetrics { send_stall_ms: 0 });
        }
        self.send(Channel::Media, record).await
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        let buf = if channel == Channel::Media {
            if !self.is_media_open() {
                return Err(TransportError::MediaNotOpen);
            }
            let mut closed_rx = self.media_closed_tx.subscribe();
            if *closed_rx.borrow() {
                return Err(TransportError::MediaNotOpen);
            }
            let mut guard = tokio::select! {
                biased;
                _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::MediaNotOpen),
                g = self.media_rx.lock() => g,
            };
            if *closed_rx.borrow() {
                return Err(TransportError::MediaNotOpen);
            }
            let recv = guard.as_mut().ok_or(TransportError::MediaNotOpen)?;
            tokio::select! {
                biased;
                _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::MediaNotOpen),
                r = recv.read_next() => match r {
                    Ok(rec) => rec,
                    Err(err) => {
                        *guard = None;
                        self.media_open.store(false, Ordering::Release);
                        let _ = self.media_closed_tx.send(true);
                        return Err(err);
                    }
                },
            }
        } else {
            let mut closed_rx = self.ctrl_closed_tx.subscribe();
            if *closed_rx.borrow() {
                return Err(TransportError::Closed);
            }
            let mut guard = tokio::select! {
                biased;
                _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::Closed),
                g = self.ctrl_rx.lock() => g,
            };
            if *closed_rx.borrow() {
                return Err(TransportError::Closed);
            }
            let recv = guard.as_mut().ok_or(TransportError::Closed)?;
            tokio::select! {
                biased;
                _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::Closed),
                r = recv.read_record() => r?,
            }
        };

        if buf.starts_with(&RELAY_REPLY_MAGIC) {
            if channel != Channel::Control {
                *self.media_rx.lock().await = None;
                self.media_open.store(false, Ordering::Release);
                let _ = self.media_closed_tx.send(true);
                return Err(core_proto::ProtoError::InvalidMagic.into());
            }
            let reply = RelayReply::decode(&buf)?;
            return Ok(TransportMessage::RelayNotice(reply));
        }

        Ok(TransportMessage::WireRecord(Bytes::from(buf)))
    }

    async fn open_media(&self) -> Result<(), TransportError> {
        let mut ctrl_closed_rx = self.ctrl_closed_tx.subscribe();
        let mut media_cancel_rx = self.media_cancel_tx.subscribe();
        let start_epoch = *media_cancel_rx.borrow();

        if *ctrl_closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        if self.media_epoch.load(Ordering::Acquire) != start_epoch {
            return Err(TransportError::MediaNotOpen);
        }

        let _init_guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut ctrl_closed_rx) => return Err(TransportError::Closed),
            _ = wait_epoch_changed(&mut media_cancel_rx, start_epoch) => {
                return Err(TransportError::MediaNotOpen);
            }
            g = self.media_init_lock.lock() => g,
        };

        if *ctrl_closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        if *media_cancel_rx.borrow() != start_epoch
            || self.media_epoch.load(Ordering::Acquire) != start_epoch
        {
            return Err(TransportError::MediaNotOpen);
        }
        if self.is_media_open() {
            return Err(TransportError::MediaAlreadyOpen);
        }

        let override_cid = self.media_conn_id_override.load(Ordering::Acquire);
        let eff_conn_id = if override_cid != 0 {
            override_cid
        } else {
            self.config.conn_id
        };
        let reg = RelayRegisterPacket {
            role: self.config.role,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: self.config.room_id.clone(),
                relay_token: self.config.endpoint.relay_token.clone(),
                conn_id: eff_conn_id,
            },
        };
        let reg_bytes = reg.encode()?;

        let (mut send, mut recv, reply) = tokio::select! {
            biased;
            _ = wait_watch_true(&mut ctrl_closed_rx) => return Err(TransportError::Closed),
            _ = wait_epoch_changed(&mut media_cancel_rx, start_epoch) => {
                return Err(TransportError::MediaNotOpen);
            }
            res = tokio::time::timeout(QUIC_HANDSHAKE_TIMEOUT, async {
                let (mut send, mut recv) = self
                    .connection
                    .open_bi()
                    .await
                    .map_err(|e| TransportError::Quic(e.to_string()))?;
                send.write_all(&reg_bytes)
                    .await
                    .map_err(|e| TransportError::Quic(e.to_string()))?;
                let reply = read_raw_relay_reply(&mut recv).await?;
                Ok::<_, TransportError>((send, recv, reply))
            }) => {
                res.map_err(|_| TransportError::Timeout {
                    stage: "quic_media_reply",
                    timeout_ms: QUIC_HANDSHAKE_TIMEOUT.as_millis() as u64,
                })??
            }
        };

        if *ctrl_closed_rx.borrow() {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return Err(TransportError::Closed);
        }
        if *media_cancel_rx.borrow() != start_epoch
            || self.media_epoch.load(Ordering::Acquire) != start_epoch
        {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return Err(TransportError::MediaNotOpen);
        }

        match reply.status {
            RelayStatus::MediaBound | RelayStatus::RegisteredWaiting => {}
            RelayStatus::AuthRejected => {
                let _ = send.finish();
                return Err(TransportError::RelayAuthRejected {
                    reason: reply.reason,
                });
            }
            other => {
                let _ = send.finish();
                return Err(TransportError::UnexpectedRelayStatus {
                    status: other,
                    reason: reply.reason,
                });
            }
        }

        let _ = self.media_closed_tx.send(false);
        let dgram_rx = if self.connection.max_datagram_size().is_some() {
            let (rx, task) =
                spawn_datagram_fec_reader(self.connection.clone(), self.media_closed_tx.subscribe());
            if let Some(prev) = self.dgram_task.lock().await.replace(task) {
                prev.abort();
            }
            Some(rx)
        } else {
            None
        };
        *self.media_tx.lock().await = Some(send);
        *self.media_rx.lock().await = Some(QuicMediaReceiver::new(recv, dgram_rx));
        self.media_open.store(true, Ordering::Release);
        Ok(())
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        self.media_open.store(false, Ordering::Release);
        let _ = self.media_closed_tx.send(true);
        let next_epoch = self.media_epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let _ = self.media_cancel_tx.send(next_epoch);
        if let Ok(mut dg) =
            tokio::time::timeout(Duration::from_millis(50), self.dgram_task.lock()).await
        {
            if let Some(task) = dg.take() {
                task.abort();
            }
        }
        let contended = self.media_tx.try_lock().is_err();
        let _init_guard =
            tokio::time::timeout(Duration::from_millis(100), self.media_init_lock.lock()).await;
        self.media_open.store(false, Ordering::Release);
        let _ = self.media_closed_tx.send(true);
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(100), self.media_tx.lock()).await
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
            tokio::time::timeout(Duration::from_millis(50), self.media_rx.lock()).await
        {
            if let Some(mut recv) = guard.take() {
                recv.stop(0u32.into());
            }
        }
        Ok(())
    }

    fn stall_metrics(&self, channel: Channel) -> StallMetrics {
        match channel {
            Channel::Control => self.ctrl_stall.snapshot(),
            Channel::Media => self.media_stall.snapshot(),
        }
    }

    fn take_media_peak_stall_ms(&self) -> u64 {
        self.media_stall.take_peak_ms()
    }

    async fn close(&self) -> Result<(), TransportError> {
        let _ = self.ctrl_closed_tx.send(true);
        let _ = self.close_media().await;
        let contended = self.ctrl_tx.try_lock().is_err();
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(100), self.ctrl_tx.lock()).await
        {
            if let Some(mut send) = guard.take() {
                if contended {
                    let _ = send.reset(0u32.into());
                } else {
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_millis(400), send.stopped()).await;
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
        self.connection.close(0u32.into(), b"transport_closed");
        let _ = tokio::time::timeout(Duration::from_millis(50), self.endpoint.wait_idle()).await;
        Ok(())
    }
}
