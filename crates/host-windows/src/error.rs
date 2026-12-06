use thiserror::Error;

/// Typed errors across `host-windows` capture, encode, display, control, IPC, and session layers.
#[derive(Debug, Error)]
pub enum HostError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("capture access denied (desktop/session unavailable): {0}")]
    AccessDenied(String),

    #[error("capture surface lost (DXGI_ERROR_ACCESS_LOST / display mode change): {0}")]
    AccessLost(String),

    #[error("capture error: {0}")]
    Capture(String),

    #[error("encoder error: {0}")]
    Encode(String),

    #[error("display error: {0}")]
    Display(String),

    #[error("control/input injection error: {0}")]
    Control(String),

    #[error("IPC/HTTP server error: {0}")]
    Ipc(String),

    #[error("core client error: {0}")]
    Client(#[from] core_client::ClientError),

    #[error("protocol error: {0}")]
    Proto(#[from] core_proto::ProtoError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
