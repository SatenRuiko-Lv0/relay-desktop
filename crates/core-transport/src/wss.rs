use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use url::Url;

use core_proto::{
    Channel, RelayEndpointConfig, RelayRegisterPacket, RelayRegisterPayload, RelayReply,
    RelayStatus, Role, MAX_CONTROL_WIRE_RECORD_LEN, MAX_WIRE_RECORD_LEN, RELAY_REPLY_MAGIC,
};

use crate::error::TransportError;
use crate::tls::{
    build_rustls_client_config, interleave_happy_eyeballs_addrs, is_local_host_str, is_local_ip,
};
use crate::traits::{
    wait_epoch_changed, wait_watch_true, ActiveWriteGuard, SendMetrics, StallMetrics, StallTracker,
    Transport, TransportConnectConfig, TransportKind, TransportMessage, DEFAULT_WSS_PATH,
};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsSink = SplitSink<WsStream, Message>;
type WsSource = SplitStream<WsStream>;

const WSS_TCP_ADDR_STAGGER: Duration = Duration::from_millis(120);
const WSS_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(8);
const WSS_MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(12);

/// Normalizes a WebSocket relay URL:
/// - Preserves an explicit non-root path if provided.
/// - Defaults empty or `"/"` paths to [`DEFAULT_WSS_PATH`] (`/v1/connect`).
/// - Rejects non-`ws`/`wss` schemes and rejects `ws://` or insecure local bypass for non-local hosts.
pub fn normalize_and_validate_ws_url(
    endpoint: &RelayEndpointConfig,
) -> Result<(Url, String), TransportError> {
    endpoint.validate()?;
    let mut parsed = Url::parse(&endpoint.wss_url)
        .map_err(|e| TransportError::InvalidConfig(format!("invalid wss_url: {e}")))?;

    let host = parsed
        .host_str()
        .ok_or_else(|| TransportError::InvalidConfig("wss_url missing host".into()))?
        .to_string();

    if parsed.path().is_empty() || parsed.path() == "/" {
        parsed.set_path(DEFAULT_WSS_PATH);
    }

    match parsed.scheme() {
        "ws" => {
            if !endpoint.allow_insecure_local {
                return Err(TransportError::InvalidConfig(
                    "ws:// scheme requires allow_insecure_local == true".into(),
                ));
            }
            if !is_local_host_str(&host) {
                return Err(TransportError::InsecureNonLocalRejected(host));
            }
        }
        "wss" => {
            if endpoint.tls_sha256.is_none()
                && endpoint.allow_insecure_local
                && !is_local_host_str(&host)
            {
                return Err(TransportError::InsecureNonLocalRejected(host));
            }
        }
        other => {
            return Err(TransportError::InvalidConfig(format!(
                "unsupported WebSocket scheme '{other}'"
            )));
        }
    }

    Ok((parsed, host))
}

fn build_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WIRE_RECORD_LEN);
    cfg.max_frame_size = Some(MAX_WIRE_RECORD_LEN);
    cfg.write_buffer_size = 0;
    cfg.max_write_buffer_size = MAX_WIRE_RECORD_LEN + 4096;
    cfg
}

fn build_ws_connector(url: &Url, endpoint: &RelayEndpointConfig) -> Result<Connector, TransportError> {
    if url.scheme() == "ws" {
        Ok(Connector::Plain)
    } else {
        let tls_cfg =
            build_rustls_client_config(endpoint.tls_sha256, endpoint.allow_insecure_local, None)?;
        Ok(Connector::Rustls(tls_cfg))
    }
}

async fn connect_tcp_across_addrs(addrs: &[SocketAddr]) -> Result<TcpStream, TransportError> {
    if addrs.len() == 1 {
        return TcpStream::connect(addrs[0])
            .await
            .map_err(|e| TransportError::WebSocket(e.to_string()));
    }

    let mut join_set: JoinSet<Result<TcpStream, std::io::Error>> = JoinSet::new();
    let mut last_err: Option<String> = None;

    for (idx, &addr) in addrs.iter().enumerate() {
        join_set.spawn(async move { TcpStream::connect(addr).await });

        if idx + 1 < addrs.len() {
            let stagger = tokio::time::sleep(WSS_TCP_ADDR_STAGGER);
            tokio::pin!(stagger);
            tokio::select! {
                biased;
                joined = join_set.join_next() => {
                    match joined {
                        Some(Ok(Ok(stream))) => {
                            join_set.abort_all();
                            return Ok(stream);
                        }
                        Some(Ok(Err(e))) => {
                            last_err = Some(e.to_string());
                        }
                        Some(Err(e)) => {
                            last_err = Some(e.to_string());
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
            Ok(Ok(stream)) => {
                join_set.abort_all();
                return Ok(stream);
            }
            Ok(Err(e)) => last_err = Some(e.to_string()),
            Err(e) => last_err = Some(e.to_string()),
        }
    }

    Err(TransportError::WebSocket(
        last_err.unwrap_or_else(|| "TCP connect failed".into()),
    ))
}

pub(crate) async fn resolve_ws_addrs(
    url: &Url,
    endpoint: &RelayEndpointConfig,
) -> Result<(Vec<SocketAddr>, bool), TransportError> {
    let host = url
        .host_str()
        .ok_or_else(|| TransportError::InvalidConfig("wss_url missing host".into()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| TransportError::InvalidConfig("wss_url missing port".into()))?;

    let enforce_local_ip =
        url.scheme() == "ws" || (endpoint.tls_sha256.is_none() && endpoint.allow_insecure_local);

    if enforce_local_ip && !is_local_host_str(host) {
        return Err(TransportError::InsecureNonLocalRejected(host.to_owned()));
    }

    let clean_host = host.trim_matches(['[', ']']);
    let addrs: Vec<SocketAddr> = if let Ok(ip) = clean_host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        let resolved: Vec<SocketAddr> = tokio::net::lookup_host((clean_host, port))
            .await
            .map_err(|e| TransportError::WebSocket(format!("DNS lookup failed for {clean_host}: {e}")))?
            .collect();
        interleave_happy_eyeballs_addrs(resolved)
    };

    if addrs.is_empty() {
        return Err(TransportError::WebSocket(format!(
            "DNS lookup for '{clean_host}' returned no addresses"
        )));
    }

    Ok((addrs, enforce_local_ip))
}

pub(crate) async fn connect_tcp_verified_addrs(
    addrs: &[SocketAddr],
    enforce_local_ip: bool,
) -> Result<TcpStream, TransportError> {
    if addrs.is_empty() {
        return Err(TransportError::InvalidConfig(
            "wss addrs list must not be empty".into(),
        ));
    }

    // Reject BEFORE dialing any socket if any resolved IP is non-local (prevents DNS rebinding / SSRF).
    if enforce_local_ip {
        for addr in addrs {
            if !is_local_ip(addr.ip()) {
                return Err(TransportError::InsecureNonLocalRejected(
                    addr.ip().to_string(),
                ));
            }
        }
    }

    let tcp = connect_tcp_across_addrs(addrs).await?;

    // Post-connect peer_addr verification on the exact connected socket (zero TOCTOU).
    if enforce_local_ip {
        let peer_ip = tcp.peer_addr()?.ip();
        if !is_local_ip(peer_ip) {
            return Err(TransportError::InsecureNonLocalRejected(
                peer_ip.to_string(),
            ));
        }
    }

    tcp.set_nodelay(true)?;
    // Enable OS TCP keepalive (idle 20s, interval 5s) so NAT/firewalls do not silently drop
    // long-lived idle WSS control/standby sockets without alerting the host or client.
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(20))
        .with_interval(Duration::from_secs(5));
    let _ = socket2::SockRef::from(&tcp).set_tcp_keepalive(&ka);
    Ok(tcp)
}

async fn connect_tcp_verified(
    url: &Url,
    endpoint: &RelayEndpointConfig,
) -> Result<TcpStream, TransportError> {
    let (addrs, enforce_local_ip) = resolve_ws_addrs(url, endpoint).await?;
    connect_tcp_verified_addrs(&addrs, enforce_local_ip).await
}

pub(crate) struct DialedWssControl {
    url: Url,
    config: TransportConnectConfig,
    ws: WsStream,
}

impl DialedWssControl {
    pub(crate) async fn abort(mut self) {
        let _ = tokio::time::timeout(Duration::from_millis(50), self.ws.close(None)).await;
    }
}

async fn dial_ws_stream_with_addrs(
    url: &Url,
    endpoint: &RelayEndpointConfig,
    explicit_addrs: Option<&[SocketAddr]>,
    connect_timeout: Duration,
) -> Result<WsStream, TransportError> {
    let connector = build_ws_connector(url, endpoint)?;
    let ws_cfg = build_ws_config();

    let connect_fut = async {
        let tcp = match explicit_addrs {
            Some(addrs) => {
                let host = url
                    .host_str()
                    .ok_or_else(|| TransportError::InvalidConfig("wss_url missing host".into()))?;
                let enforce_local_ip = url.scheme() == "ws"
                    || (endpoint.tls_sha256.is_none() && endpoint.allow_insecure_local);
                if enforce_local_ip && !is_local_host_str(host) {
                    return Err(TransportError::InsecureNonLocalRejected(host.to_owned()));
                }
                connect_tcp_verified_addrs(addrs, enforce_local_ip).await?
            }
            None => connect_tcp_verified(url, endpoint).await?,
        };
        tokio_tungstenite::client_async_tls_with_config(
            url.as_str(),
            tcp,
            Some(ws_cfg),
            Some(connector),
        )
        .await
        .map_err(|e| TransportError::WebSocket(e.to_string()))
    };
    let (ws, _resp) = tokio::time::timeout(connect_timeout, connect_fut)
        .await
        .map_err(|_| TransportError::Timeout {
            stage: "wss_connect",
            timeout_ms: connect_timeout.as_millis() as u64,
        })??;
    Ok(ws)
}

async fn dial_ws_stream(
    url: &Url,
    endpoint: &RelayEndpointConfig,
    connect_timeout: Duration,
) -> Result<WsStream, TransportError> {
    dial_ws_stream_with_addrs(url, endpoint, None, connect_timeout).await
}

async fn register_ws_stream(
    mut ws: WsStream,
    relay_token: &str,
    role: Role,
    channel: Channel,
    room_id: &str,
    conn_id: u64,
    connect_timeout: Duration,
) -> Result<(WsSink, WsSource, RelayReply), TransportError> {
    let reg = RelayRegisterPacket {
        role,
        channel,
        payload: RelayRegisterPayload {
            room_id: room_id.to_owned(),
            relay_token: relay_token.to_owned(),
            conn_id,
        },
    };
    let reg_bytes = reg.encode()?;

    tokio::time::timeout(connect_timeout, ws.send(Message::Binary(reg_bytes.into())))
        .await
        .map_err(|_| TransportError::Timeout {
            stage: "wss_register_send",
            timeout_ms: connect_timeout.as_millis() as u64,
        })?
        .map_err(|e| TransportError::WebSocket(e.to_string()))?;

    let reply = loop {
        let msg = tokio::time::timeout(connect_timeout, ws.next())
            .await
            .map_err(|_| TransportError::Timeout {
                stage: "wss_register_reply",
                timeout_ms: connect_timeout.as_millis() as u64,
            })?;
        match msg {
            Some(Ok(Message::Binary(b))) => break RelayReply::decode(&b)?,
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_))) | None => return Err(TransportError::Closed),
            Some(Ok(Message::Text(_))) | Some(Ok(Message::Frame(_))) => {
                return Err(TransportError::WebSocket(
                    "unexpected non-binary relay registration reply".into(),
                ));
            }
            Some(Err(e)) => return Err(TransportError::WebSocket(e.to_string())),
        }
    };

    match (channel, reply.status) {
        (_, RelayStatus::AuthRejected) => {
            let _ = ws.close(None).await;
            return Err(TransportError::RelayAuthRejected {
                reason: reply.reason,
            });
        }
        (Channel::Control, RelayStatus::RegisteredWaiting | RelayStatus::PeerPaired)
        | (Channel::Media, RelayStatus::MediaBound | RelayStatus::RegisteredWaiting) => {}
        (_, other) => {
            let _ = ws.close(None).await;
            return Err(TransportError::UnexpectedRelayStatus {
                status: other,
                reason: reply.reason,
            });
        }
    }

    let (sink, source) = ws.split();
    Ok((sink, source, reply))
}

async fn connect_ws_channel(
    url: &Url,
    endpoint: &RelayEndpointConfig,
    role: Role,
    channel: Channel,
    room_id: &str,
    conn_id: u64,
    connect_timeout: Duration,
) -> Result<(WsSink, WsSource, RelayReply), TransportError> {
    let ws = dial_ws_stream(url, endpoint, connect_timeout).await?;
    register_ws_stream(
        ws,
        &endpoint.relay_token,
        role,
        channel,
        room_id,
        conn_id,
        connect_timeout,
    )
    .await
}

/// Dual-channel WebSocket transport (`wss://` or local-only `ws://`) with independent
/// `Control` and `Media` TCP/TLS sockets and independent send/recv locks.
pub struct WssTransport {
    url: Url,
    config: TransportConnectConfig,
    initial_control_status: RelayStatus,
    initial_peer_conn_id: Option<u64>,
    media_conn_id_override: AtomicU64,
    ctrl_tx: Mutex<Option<WsSink>>,
    ctrl_rx: Mutex<Option<WsSource>>,
    media_tx: Mutex<Option<WsSink>>,
    media_rx: Mutex<Option<WsSource>>,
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

impl WssTransport {
    /// Phase A: validates config and completes TCP+TLS+WebSocket upgrade without sending `"RP"`.
    pub(crate) async fn dial_control(
        config: TransportConnectConfig,
    ) -> Result<DialedWssControl, TransportError> {
        let (url, _host) = normalize_and_validate_ws_url(&config.endpoint)?;
        let connect_timeout = Duration::from_millis(config.wss_connect_timeout_ms.max(100));
        let ws = dial_ws_stream(&url, &config.endpoint, connect_timeout).await?;
        Ok(DialedWssControl { url, config, ws })
    }

    /// Phase B: sends `"RP"` registration and reads initial `"RR"` on an already-upgraded WS stream.
    pub(crate) async fn finish_control_registration(
        dialed: DialedWssControl,
    ) -> Result<Self, TransportError> {
        let DialedWssControl { url, config, ws } = dialed;
        let connect_timeout = Duration::from_millis(config.wss_connect_timeout_ms.max(100));
        let (ctrl_sink, ctrl_source, reply) = register_ws_stream(
            ws,
            &config.endpoint.relay_token,
            config.role,
            Channel::Control,
            &config.room_id,
            config.conn_id,
            connect_timeout,
        )
        .await?;
        let initial_peer_conn_id = reply.peer_conn_id();

        let (ctrl_closed_tx, _ctrl_closed_rx) = watch::channel(false);
        let (media_closed_tx, _media_closed_rx) = watch::channel(true);
        let (media_cancel_tx, _media_cancel_rx) = watch::channel(0u64);

        Ok(Self {
            url,
            config,
            initial_control_status: reply.status,
            initial_peer_conn_id,
            media_conn_id_override: AtomicU64::new(initial_peer_conn_id.unwrap_or(0)),
            ctrl_tx: Mutex::new(Some(ctrl_sink)),
            ctrl_rx: Mutex::new(Some(ctrl_source)),
            media_tx: Mutex::new(None),
            media_rx: Mutex::new(None),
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

    /// Connects `Channel::Control` (`conn_id`) and completes `"RP"`/`"RR"` registration.
    /// `Channel::Media` remains closed until `open_media()` is called post-E2EE auth.
    pub async fn connect_control(config: TransportConnectConfig) -> Result<Self, TransportError> {
        let dialed = Self::dial_control(config).await?;
        Self::finish_control_registration(dialed).await
    }

    /// Connects `Channel::Control` using an explicit ordered list of resolved candidate addresses.
    pub async fn connect_control_with_addrs(
        config: TransportConnectConfig,
        addrs: Vec<SocketAddr>,
    ) -> Result<Self, TransportError> {
        let (url, _host) = normalize_and_validate_ws_url(&config.endpoint)?;
        let connect_timeout = Duration::from_millis(config.wss_connect_timeout_ms.max(100));
        let ws =
            dial_ws_stream_with_addrs(&url, &config.endpoint, Some(&addrs), connect_timeout)
                .await?;
        Self::finish_control_registration(DialedWssControl { url, config, ws }).await
    }

    /// Returns the normalized endpoint URL used by this transport.
    pub fn endpoint_url(&self) -> &Url {
        &self.url
    }
}

#[async_trait]
impl Transport for WssTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Wss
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

        let (tx_lock, tracker, closed_tx, write_timeout, stage) = match channel {
            Channel::Control => (
                &self.ctrl_tx,
                &self.ctrl_stall,
                &self.ctrl_closed_tx,
                WSS_CONTROL_WRITE_TIMEOUT,
                "wss_control_write",
            ),
            Channel::Media => {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                (
                    &self.media_tx,
                    &self.media_stall,
                    &self.media_closed_tx,
                    WSS_MEDIA_WRITE_TIMEOUT,
                    "wss_media_write",
                )
            }
        };
        let closed_err = || match channel {
            Channel::Control => TransportError::Closed,
            Channel::Media => TransportError::MediaNotOpen,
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
        let msg = Message::Binary(Bytes::copy_from_slice(record));
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            drop(taken);
            if channel == Channel::Media {
                self.media_open.store(false, Ordering::Release);
            }
            let _ = closed_tx.send(true);
        });
        let sink = active_guard.get_mut().ok_or_else(closed_err)?;
        let send_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(closed_err()),
            timed = tokio::time::timeout(write_timeout, sink.send(msg)) => {
                match timed {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(TransportError::WebSocket(e.to_string())),
                    Err(_) => Err(TransportError::Timeout {
                        stage,
                        timeout_ms: write_timeout.as_millis() as u64,
                    }),
                }
            }
        };
        if let Err(err) = send_outcome {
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

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        let (rx_lock, mut closed_rx) = match channel {
            Channel::Control => (&self.ctrl_rx, self.ctrl_closed_tx.subscribe()),
            Channel::Media => {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                (&self.media_rx, self.media_closed_tx.subscribe())
            }
        };
        let closed_err = || match channel {
            Channel::Control => TransportError::Closed,
            Channel::Media => TransportError::MediaNotOpen,
        };

        if *closed_rx.borrow() {
            return Err(closed_err());
        }

        let mut guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => return Err(closed_err()),
            g = rx_lock.lock() => g,
        };
        if *closed_rx.borrow() {
            return Err(closed_err());
        }
        let stream = guard.as_mut().ok_or_else(closed_err)?;

        let close_media_if_needed = |guard: &mut Option<WsSource>| {
            if channel == Channel::Media {
                *guard = None;
                self.media_open.store(false, Ordering::Release);
                let _ = self.media_closed_tx.send(true);
            }
        };

        loop {
            let next_msg = tokio::select! {
                biased;
                _ = wait_watch_true(&mut closed_rx) => return Err(closed_err()),
                msg = stream.next() => msg,
            };

            match next_msg {
                Some(Ok(Message::Binary(b))) => {
                    let max_len = match channel {
                        Channel::Control => MAX_CONTROL_WIRE_RECORD_LEN,
                        Channel::Media => MAX_WIRE_RECORD_LEN,
                    };
                    if b.len() > max_len {
                        close_media_if_needed(&mut guard);
                        return Err(core_proto::ProtoError::OversizedPayload {
                            len: b.len(),
                            max: max_len,
                        }
                        .into());
                    }
                    if b.starts_with(&RELAY_REPLY_MAGIC) {
                        if channel != Channel::Control {
                            close_media_if_needed(&mut guard);
                            return Err(core_proto::ProtoError::InvalidMagic.into());
                        }
                        let reply = RelayReply::decode(&b)?;
                        return Ok(TransportMessage::RelayNotice(reply));
                    }
                    return Ok(TransportMessage::WireRecord(b));
                }
                Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) | None => {
                    close_media_if_needed(&mut guard);
                    return Err(TransportError::Closed);
                }
                Some(Ok(Message::Text(_))) => {
                    close_media_if_needed(&mut guard);
                    return Err(TransportError::WebSocket(
                        "unexpected text websocket message".into(),
                    ));
                }
                Some(Ok(Message::Frame(_))) => continue,
                Some(Err(e)) => {
                    close_media_if_needed(&mut guard);
                    return Err(TransportError::WebSocket(e.to_string()));
                }
            }
        }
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

        let connect_timeout = Duration::from_millis(self.config.wss_connect_timeout_ms.max(100));
        let override_cid = self.media_conn_id_override.load(Ordering::Acquire);
        let eff_conn_id = if override_cid != 0 {
            override_cid
        } else {
            self.config.conn_id
        };
        let (mut media_sink, media_source, _reply) = tokio::select! {
            biased;
            _ = wait_watch_true(&mut ctrl_closed_rx) => return Err(TransportError::Closed),
            _ = wait_epoch_changed(&mut media_cancel_rx, start_epoch) => {
                return Err(TransportError::MediaNotOpen);
            }
            res = connect_ws_channel(
                &self.url,
                &self.config.endpoint,
                self.config.role,
                Channel::Media,
                &self.config.room_id,
                eff_conn_id,
                connect_timeout,
            ) => res?,
        };

        if *ctrl_closed_rx.borrow() {
            let _ = tokio::time::timeout(Duration::from_millis(50), media_sink.close()).await;
            return Err(TransportError::Closed);
        }
        if *media_cancel_rx.borrow() != start_epoch
            || self.media_epoch.load(Ordering::Acquire) != start_epoch
        {
            let _ = tokio::time::timeout(Duration::from_millis(50), media_sink.close()).await;
            return Err(TransportError::MediaNotOpen);
        }

        let _ = self.media_closed_tx.send(false);
        *self.media_tx.lock().await = Some(media_sink);
        *self.media_rx.lock().await = Some(media_source);
        self.media_open.store(true, Ordering::Release);
        Ok(())
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        self.media_open.store(false, Ordering::Release);
        let _ = self.media_closed_tx.send(true);
        let next_epoch = self.media_epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let _ = self.media_cancel_tx.send(next_epoch);
        let contended = self.media_tx.try_lock().is_err();
        let _init_guard =
            tokio::time::timeout(Duration::from_millis(100), self.media_init_lock.lock()).await;
        self.media_open.store(false, Ordering::Release);
        let _ = self.media_closed_tx.send(true);

        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(100), self.media_tx.lock()).await
        {
            if let Some(mut sink) = guard.take() {
                if !contended {
                    let _ = tokio::time::timeout(Duration::from_millis(250), async {
                        let _ = sink.flush().await;
                        let _ = sink.close().await;
                    })
                    .await;
                }
            }
        }
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(50), self.media_rx.lock()).await
        {
            let _ = guard.take();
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

    async fn send_keepalive(&self) -> Result<(), TransportError> {
        let mut closed_rx = self.ctrl_closed_tx.subscribe();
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
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            drop(taken);
            let _ = self.ctrl_closed_tx.send(true);
        });
        let sink = active_guard.get_mut().ok_or(TransportError::Closed)?;
        let send_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(TransportError::Closed),
            timed = tokio::time::timeout(Duration::from_secs(5), sink.send(Message::Ping(Bytes::new()))) => {
                match timed {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(TransportError::WebSocket(e.to_string())),
                    Err(_) => Err(TransportError::Timeout {
                        stage: "wss_keepalive_ping",
                        timeout_ms: 5_000,
                    }),
                }
            }
        };
        if let Err(err) = send_outcome {
            drop(active_guard);
            return Err(err);
        }
        active_guard.disarm();
        Ok(())
    }

    async fn close(&self) -> Result<(), TransportError> {
        let _ = self.ctrl_closed_tx.send(true);
        // Close Control first so relay-server immediately tears down the paired session before Media FIN.
        let contended = self.ctrl_tx.try_lock().is_err();
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(100), self.ctrl_tx.lock()).await
        {
            if let Some(mut sink) = guard.take() {
                if !contended {
                    let _ = tokio::time::timeout(Duration::from_millis(150), async {
                        let _ = sink.flush().await;
                        let _ = sink.close().await;
                    })
                    .await;
                }
            }
        }
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(50), self.ctrl_rx.lock()).await
        {
            let _ = guard.take();
        }
        let _ = self.close_media().await;
        Ok(())
    }
}

/// Authenticated pinned-TLS WebSocket text channel used by the personal-VPS host directory
/// (`/v1/directory`), reusing the exact same Happy Eyeballs TCP + SHA-256 TLS pinning pipeline
/// as [`WssTransport`].
pub struct WssTextChannel {
    ws: WsStream,
}

impl WssTextChannel {
    /// Connects a text WebSocket to `path` on `endpoint`'s WSS host:port using pinned TLS.
    pub async fn connect(
        endpoint: &RelayEndpointConfig,
        path: &str,
        connect_timeout: Duration,
    ) -> Result<Self, TransportError> {
        let (mut url, _host) = normalize_and_validate_ws_url(endpoint)?;
        url.set_path(path);
        let ws = dial_ws_stream_with_addrs(&url, endpoint, None, connect_timeout).await?;
        Ok(Self { ws })
    }

    /// Sends a UTF-8 text message.
    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<(), TransportError> {
        self.ws
            .send(Message::Text(text.into().into()))
            .await
            .map_err(|e| TransportError::WebSocket(e.to_string()))
    }

    /// Receives the next UTF-8 text message, automatically replying to WebSocket pings.
    /// Returns `Ok(None)` when the peer closes cleanly.
    pub async fn recv_text(&mut self) -> Result<Option<String>, TransportError> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(txt))) => return Ok(Some(txt.to_string())),
                Some(Ok(Message::Binary(bin))) => {
                    let s = String::from_utf8(bin.to_vec())
                        .map_err(|e| TransportError::WebSocket(format!("invalid utf8: {e}")))?;
                    return Ok(Some(s));
                }
                Some(Ok(Message::Ping(p))) => {
                    let _ = self.ws.send(Message::Pong(p)).await;
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => continue,
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                Some(Err(e)) => return Err(TransportError::WebSocket(e.to_string())),
            }
        }
    }

    /// Gracefully closes the WebSocket connection.
    pub async fn close(&mut self) {
        let _ = tokio::time::timeout(Duration::from_millis(200), self.ws.close(None)).await;
    }
}
