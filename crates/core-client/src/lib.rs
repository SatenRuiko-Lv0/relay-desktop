//! Universal client & host session engine: 2-RTT E2EE authentication,
//! first-time pairing, device revocation, heartbeat/RTT tracking, strict channel guards,
//! and automatic reconnect.

pub mod client_session;
pub mod config;
pub mod error;
pub mod heartbeat;
pub mod host_session;
pub mod pairing;
pub mod reconnect;
pub mod session;

pub use client_session::ClientSession;
pub use config::{
    validate_endpoint_config, ClientCredential, CredentialStore, FileCredentialStore,
    FileTrustStoreRepo, InMemoryCredentialStore, InMemoryTrustStoreRepo, SessionConfig,
    TrustStoreRepository,
};
pub use error::ClientError;
pub use heartbeat::{
    HeartbeatTracker, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_HEARTBEAT_TIMEOUT, EWMA_ALPHA,
};
pub use host_session::{
    HostHandle, HostSessionManager, HostTransportAcceptor, RelayHostAcceptor,
};
pub use pairing::{
    current_unix_ms, current_unix_sec, pair_from_bundle_uri, pair_over_transport,
    HostPairingManager,
};
pub use reconnect::{ReconnectBackoff, ReconnectConfig};
pub use session::{
    decode_pre_auth_control, AeadSession, InputEvent, SessionEvent, SessionHandle, SessionState,
    SessionStats,
};
