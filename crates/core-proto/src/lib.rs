//! Shared canonical protocol framing, relay handshake, E2EE cryptography,
//! pairing/trust management, and active frame-dropping flow control.

pub mod aead;
pub mod crypto;
pub mod error;
pub mod flow;
pub mod frame;
pub mod noise_udp;
pub mod pairing;
pub mod relay;
pub mod trust;

pub use aead::{
    decode_cleartext, decode_cleartext_for, decode_quic_record_prefix, decrypt_record,
    decrypt_record_with_cipher, encode_cleartext, encode_quic_record, encrypt_record,
    encrypt_record_with_cipher, encrypt_record_with_nonce, encrypt_record_with_nonce_and_suite,
    make_aad, make_nonce96,
    preferred_cipher_suite, CipherSuite, Direction, DirectionalCipher, EnvelopeKind, NonceCounter,
    ReplayGuard, SessionKeys, AEAD_MIN_RECORD_LEN, AEAD_TAG_LEN, CLEARTEXT_MIN_RECORD_LEN,
    MAX_CONTROL_WIRE_RECORD_LEN, MAX_WIRE_RECORD_LEN,
};
pub use crypto::{derive_device_id, verify_ed25519, ClientAuthHandshake, HostAuthHandshake, IdentityKeypair};
pub use error::{AuthRejectCode, ProtoError};
pub use flow::{
    ExcessDelayDecision, ExcessDelayQos, ExcessDelayQosConfig, FlowConfig, FlowController,
    FlowDecision, FlowInput, FlowTier, RttBaselineTracker,
};
pub use frame::{
    AudioCodec, AudioConfig, AudioFrame, AuthChallenge, AuthConfirm, AuthHello, AuthReject,
    ClientCapabilities, ClipboardSync, CursorImage, CursorState, DisplayConfig, Frame, FrameHeader,
    FramePayload, FrameType, HostLockState, IdrReason, KeyEvent, LanCandidates, LanProbe,
    LanProbeAck, MediaAck, MonitorInfo, MonitorList, MouseButton, MouseButtonEvent, MouseMoveAbs,
    MouseMoveRel, MouseWheel, PairRequest, PairResponse, PingPong, QualityConfig, RequestIdr,
    RequestMonitors, SessionMode, SessionModeConfig, SwitchMonitor, SystemAction, TouchEvent,
    TouchPhase, TouchPoint, UnicodeText, VideoCodec, VideoConfig, VideoFrame,
    FLAG_AUTH_CHALLENGE_AES256GCM, FLAG_AUTH_HELLO_AES256GCM, FLAG_AUTH_HELLO_PREVIEW,
    FLAG_PING_PONG_IS_PONG, FLAG_VIDEO_CONFIG_DUAL_ATLAS, FLAG_VIDEO_IDR,
    FRAME_HEADER_LEN, MAX_FRAME_PAYLOAD_LEN, MAX_HOST_STATUS_MSG_LEN, MAX_UNLOCK_CREDENTIAL_LEN,
};
pub use noise_udp::{
    accept_0rtt, compute_mac1, derive_psk_bytes, generate_noise_static_keypair, initiate_0rtt,
    noise_pub_from_priv, random_session_id, zeroize_key, AdaptiveFecSelector, FecMode,
    HostPlatform, NoiseClientPending, NoiseDataCipher, NoiseInitReplayCache, NoiseRxCipher,
    NoiseServerAccepted, NoiseSessionKeys, NoiseTxCipher, RelAckFrame, RelDataFrame,
    ReliableStreamEndpoint, NOISE_DIR_EARLY_PREFIX, NOISE_INIT_MAX_EARLY_PAYLOAD,
    NOISE_INIT_TIMESTAMP_WINDOW_MS, NOISE_INNER_CLOSE, NOISE_INNER_KEEPALIVE,
    NOISE_INNER_MEDIA_DGRAM, NOISE_INNER_REL_ACK, NOISE_INNER_REL_DATA,
    NOISE_MEDIA_MAX_DGRAM_BYTES, NOISE_NO_DGRAM_CAP_TAG, NOISE_REL_MAX_CHUNK_BYTES,
    NOISE_REPLAY_CACHE_MAX_ENTRIES, NOISE_REPLAY_CACHE_TTL_SECS, NOISE_STREAM_CONTROL_OR_DIR,
    NOISE_STREAM_RELIABLE_MEDIA, NOISE_UDP_MAX_PACKET_BYTES, NOISE_UDP_PKT_DATA,
    NOISE_UDP_PKT_INIT_0RTT, NOISE_UDP_PKT_INIT_RESP,
};
pub use pairing::{
    derive_vps_enroll_secret, generate_pairing_code, handle_vps_key_enroll,
    normalize_relay_udp_addr, validate_pairing_code, ClientPairingHandshake, PairingBundle,
    PairingSession, RelayAccessKey, RelayEndpointConfig, DEFAULT_PAIRING_TTL_MS,
    DEFAULT_RELAY_UDP_PORT, MAX_PAIRING_FAILED_ATTEMPTS, PAIRING_BUNDLE_URI_PREFIX,
    RELAY_CONFIG_URI_PREFIX, RELAY_KEY_URI_PREFIX, RELAY_UDP_URI_PREFIX,
    VPS_AUTO_ENROLL_HKDF_INFO, VPS_KEY_AUTO_PAIR_CODE,
};
pub use relay::{
    compute_raw_tcp_mac, compute_raw_tcp_server_mac, Channel, RawTcpChallenge,
    RawTcpRegisterPacket, RawTcpServerProof, RelayRegisterPacket, RelayRegisterPayload, RelayReply,
    RelayReplyStatus, RelayStatus, Role, MAX_RELAY_REGISTER_LEN, MAX_RELAY_REPLY_MSG_LEN,
    MAX_RELAY_TOKEN_LEN, MAX_ROOM_ID_LEN, RAW_TCP_CHALLENGE_MAGIC, RAW_TCP_KEEPALIVE_CAP_TAG,
    RAW_TCP_MAGIC, RAW_TCP_REGISTER_HEADER_LEN, RAW_TCP_REGISTER_MAGIC,
    RAW_TCP_SERVER_PROOF_LEN, RAW_TCP_SERVER_PROOF_MAGIC, RELAY_PEER_CONN_ID_TAG_PREFIX,
    RELAY_REGISTER_HEADER_LEN, RELAY_REGISTER_MAGIC, RELAY_REPLY_HEADER_LEN, RELAY_REPLY_MAGIC,
    RELAY_VERSION,
};
pub use trust::{TrustStore, TrustedDevice};
