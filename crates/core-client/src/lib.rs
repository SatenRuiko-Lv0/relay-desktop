//! Universal client & host session engine: 2-RTT E2EE authentication,
//! first-time pairing, device revocation, heartbeat/RTT tracking, strict channel guards,
//! and automatic reconnect.

pub mod client_session;
pub mod config;
pub mod directory;
pub mod error;
pub mod heartbeat;
pub mod host_session;
pub mod pairing;
pub mod reconnect;
pub mod session;

pub use client_session::ClientSession;
pub use core_transport::DirectPathKind;
pub use config::{
    clear_relay_config_uri, load_relay_config_uri, save_relay_config_uri, validate_endpoint_config,
    ClientCredential, CredentialStore, FileCredentialStore, FileTrustStoreRepo,
    InMemoryCredentialStore, InMemoryTrustStoreRepo, SessionConfig, TrustStoreRepository,
};
pub use directory::{
    discover_online_hosts, enroll_with_vps_key, fetch_relay_geo_policy,
    run_host_directory_announcer, run_host_directory_announcer_with_timeouts, set_relay_geo_policy,
    GeoPolicyMode, HostAnnounceStatus, OnlineHostEntry, RelayGeoPolicyStatus, VpsRegion,
    VPS_DIRECTORY_PATH,
};
pub use error::ClientError;
pub use heartbeat::{
    HeartbeatTracker, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_HEARTBEAT_TIMEOUT, EWMA_ALPHA,
};
pub use host_session::{
    HostHandle, HostSessionManager, HostTransportAcceptor, RelayHostAcceptor,
};
pub use pairing::{
    current_unix_ms, current_unix_sec, pair_from_bundle_uri, pair_over_transport, pair_with_bundle,
    HostPairingManager,
};
pub use reconnect::{ReconnectBackoff, ReconnectConfig};
pub use session::{
    decode_pre_auth_control, AeadSession, InputEvent, SessionEvent, SessionHandle, SessionState,
    SessionStats,
};
