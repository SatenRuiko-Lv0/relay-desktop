//! Pluggable dual-channel (`Control` + `Media`) transport layer:
//! `WssTransport`, `QuicTransport`, `LanProber` / `LanTransport`, `AutoTransport`,
//! TLS certificate pinning, and `send_stall_ms` telemetry.

pub mod auto;
pub mod error;
pub mod lan;
pub mod noise_tcp;
pub mod noise_udp;
pub mod quic;
pub mod stun;
pub mod tcp_relay;
pub mod tls;
pub mod traits;
pub mod udp_fec;
pub mod wss;

pub use auto::{AutoTransport, DefaultTransportConnector, NetworkRouteCache, RouteCacheKey};
pub use error::TransportError;
pub use lan::{
    decode_stun_response, encode_cert_pin, encode_stun_request, enumerate_lan_candidates,
    extract_cert_pin, filter_candidates_for_bind_addr, is_ignorable_udp_probe_error,
    LanDirectCert, LanDirectListener, LanMediaOverlay, LanProbeHit, LanProber, LanResponderHandle,
    LanTransport, LanUpgradeConfig, QuicDirectMedia, STUN_REQ_MAGIC, STUN_RESP_MAGIC,
};
pub use noise_tcp::{NoiseTcpDirectoryChannel, NoiseTcpTransport};
pub use noise_udp::{NoiseUdpDirectoryChannel, NoiseUdpTransport};
pub use quic::QuicTransport;
pub use stun::{
    classify_nat_observations, decode_rfc5389_binding_response, default_stun_servers,
    discover_stun_on_udp_socket, encode_rfc5389_binding_request, NatType, StunDiscovery,
    DEFAULT_STUN_SERVERS, RFC5389_MAGIC_COOKIE,
};
pub use tcp_relay::RawTcpTransport;
pub use tls::{
    build_private_lan_rustls_client_config, build_rustls_client_config,
    interleave_happy_eyeballs_addrs, is_local_host_str, is_local_ip, is_local_server_name,
    is_private_lan_ip, leaf_cert_sha256, PinnedOrLocalVerifier,
};
pub use traits::{
    DirectPathKind, SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig,
    TransportConnector, TransportKind, TransportMessage, TransportMode,
    DEFAULT_LAN_PROBE_TIMEOUT_MS, DEFAULT_LAN_RTT_THRESHOLD_MS, DEFAULT_QUIC_FALLBACK_BUDGET_MS,
    DEFAULT_QUIC_HARD_CUTOFF_MS, DEFAULT_QUIC_HEDGE_DELAY_MS, DEFAULT_ROUTE_CACHE_TTL_SECS,
    DEFAULT_WSS_CONNECT_TIMEOUT_MS, DEFAULT_WSS_PATH, RP_QUIC_ALPN,
};
pub use udp_fec::{
    encode_fec_datagrams, encode_fec_datagrams_with_parity_pct, FecReassembler, UDP_FEC_HEADER_LEN,
    UDP_FEC_MAGIC, UDP_FEC_MAX_DATA_SHARDS, UDP_FEC_MAX_MSG_BYTES, UDP_FEC_MAX_PARITY_SHARDS,
};
pub use wss::{normalize_and_validate_ws_url, WssTextChannel, WssTransport};
