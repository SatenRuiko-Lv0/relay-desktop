//! Pluggable dual-channel (`Control` + `Media`) transport layer:
//! `WssTransport`, `QuicTransport`, `LanProber` / `LanTransport`, `AutoTransport`,
//! TLS certificate pinning, and `send_stall_ms` telemetry.

pub mod auto;
pub mod error;
pub mod lan;
pub mod quic;
pub mod tcp_relay;
pub mod tls;
pub mod traits;
pub mod wss;

pub use auto::{AutoTransport, DefaultTransportConnector, NetworkRouteCache, RouteCacheKey};
pub use error::TransportError;
pub use lan::{
    decode_stun_response, encode_cert_pin, encode_stun_request, enumerate_lan_candidates,
    extract_cert_pin, filter_candidates_for_bind_addr, is_ignorable_udp_probe_error,
    LanDirectCert, LanDirectListener, LanMediaOverlay, LanProbeHit, LanProber, LanResponderHandle,
    LanTransport, LanUpgradeConfig, QuicDirectMedia, STUN_REQ_MAGIC, STUN_RESP_MAGIC,
};
pub use quic::QuicTransport;
pub use tcp_relay::RawTcpTransport;
pub use tls::{
    build_private_lan_rustls_client_config, build_rustls_client_config, is_local_host_str,
    is_local_ip, is_local_server_name, is_private_lan_ip, leaf_cert_sha256, PinnedOrLocalVerifier,
};
pub use traits::{
    SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig, TransportConnector,
    TransportKind, TransportMessage, TransportMode, DEFAULT_LAN_PROBE_TIMEOUT_MS,
    DEFAULT_LAN_RTT_THRESHOLD_MS, DEFAULT_QUIC_FALLBACK_BUDGET_MS, DEFAULT_QUIC_HARD_CUTOFF_MS,
    DEFAULT_QUIC_HEDGE_DELAY_MS, DEFAULT_ROUTE_CACHE_TTL_SECS, DEFAULT_WSS_CONNECT_TIMEOUT_MS,
    DEFAULT_WSS_PATH, RP_QUIC_ALPN,
};
pub use wss::{normalize_and_validate_ws_url, WssTextChannel, WssTransport};
