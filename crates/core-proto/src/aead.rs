use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, CHACHA20_POLY1305};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Negotiated AEAD cipher suite for Mode B records.
///
/// Defaults to `ChaCha20Poly1305` for legacy interoperability and upgrades automatically to
/// `Aes256Gcm` when both peers advertise hardware AES-NI/CLMUL (x86) or AES/PMULL (ARM64).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum CipherSuite {
    #[default]
    ChaCha20Poly1305 = 0,
    Aes256Gcm = 1,
}

/// Returns the fastest supported cipher suite on the current CPU.
pub fn preferred_cipher_suite() -> CipherSuite {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("aes")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
        {
            return CipherSuite::Aes256Gcm;
        }
        CipherSuite::ChaCha20Poly1305
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("aes")
            && std::arch::is_aarch64_feature_detected!("pmull")
        {
            return CipherSuite::Aes256Gcm;
        }
        CipherSuite::ChaCha20Poly1305
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    {
        CipherSuite::ChaCha20Poly1305
    }
}

use crate::error::ProtoError;
use crate::frame::{
    Frame, FrameHeader, FrameType, FRAME_HEADER_LEN, MAX_CLIPBOARD_LEN, MAX_FRAME_PAYLOAD_LEN,
};
use crate::relay::Channel;

/// Minimum length of a Mode A cleartext record: `[0x00 || 20B Header]`.
pub const CLEARTEXT_MIN_RECORD_LEN: usize = 1 + FRAME_HEADER_LEN;

/// Poly1305 authentication tag length in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// Minimum length of a Mode B AEAD record: `[0x01 || 8B Nonce || 20B Header || 16B Tag]`.
pub const AEAD_MIN_RECORD_LEN: usize = 1 + 8 + FRAME_HEADER_LEN + AEAD_TAG_LEN;

/// Maximum permitted QUIC/Raw-TCP/WSS wire record size (Media channel, `VideoFrame` cap).
pub const MAX_WIRE_RECORD_LEN: usize = MAX_FRAME_PAYLOAD_LEN + 256;

/// Maximum permitted wire record size on `Channel::Control` (caps `ClipboardSync`/`CursorImage`
/// at ~1 MiB so Control streams can never pre-allocate or transfer 16 MiB video-sized records).
pub const MAX_CONTROL_WIRE_RECORD_LEN: usize = MAX_CLIPBOARD_LEN + 4096;

/// Outer wire record envelope mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum EnvelopeKind {
    CleartextHandshake = 0x00,
    Aead = 0x01,
}

impl TryFrom<u8> for EnvelopeKind {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::CleartextHandshake),
            0x01 => Ok(Self::Aead),
            other => Err(ProtoError::InvalidEnvelopeKind(other)),
        }
    }
}

/// Traffic direction bound into AEAD AAD and directional keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Direction {
    HostToClient = 0x00,
    ClientToHost = 0x01,
}

impl Direction {
    /// Returns the opposite direction.
    pub const fn opposite(self) -> Self {
        match self {
            Self::HostToClient => Self::ClientToHost,
            Self::ClientToHost => Self::HostToClient,
        }
    }
}

/// 4 independent 32-byte directional session keys derived by the E2EE handshake.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct SessionKeys {
    pub k_h2c_ctrl: [u8; 32],
    pub k_c2h_ctrl: [u8; 32],
    pub k_h2c_media: [u8; 32],
    pub k_c2h_media: [u8; 32],
    #[zeroize(skip)]
    pub cipher_suite: CipherSuite,
}

impl std::fmt::Debug for SessionKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionKeys")
            .field("k_h2c_ctrl", &"[REDACTED]")
            .field("k_c2h_ctrl", &"[REDACTED]")
            .field("k_h2c_media", &"[REDACTED]")
            .field("k_c2h_media", &"[REDACTED]")
            .field("cipher_suite", &self.cipher_suite)
            .finish()
    }
}

impl SessionKeys {
    /// Selects the 32-byte AEAD key for `(channel, direction)`.
    pub const fn key_for(&self, channel: Channel, direction: Direction) -> &[u8; 32] {
        match (channel, direction) {
            (Channel::Control, Direction::HostToClient) => &self.k_h2c_ctrl,
            (Channel::Control, Direction::ClientToHost) => &self.k_c2h_ctrl,
            (Channel::Media, Direction::HostToClient) => &self.k_h2c_media,
            (Channel::Media, Direction::ClientToHost) => &self.k_c2h_media,
        }
    }
}

/// Sender-side monotonic 64-bit nonce counter (starts at `0`, never wraps `u64::MAX`).
#[derive(Debug, Clone)]
pub struct NonceCounter {
    next: Option<u64>,
}

impl Default for NonceCounter {
    fn default() -> Self {
        Self::new()
    }
}

impl NonceCounter {
    /// Creates a counter starting at `0`.
    pub const fn new() -> Self {
        Self { next: Some(0) }
    }

    /// Creates a counter starting at `start` (useful for boundary testing).
    pub const fn starting_at(start: u64) -> Self {
        Self { next: Some(start) }
    }

    /// Returns the next monotonic nonce or `ProtoError::NonceOverflow` if exhausted.
    pub fn next_nonce(&mut self) -> Result<u64, ProtoError> {
        let current = self.next.ok_or(ProtoError::NonceOverflow)?;
        self.next = current.checked_add(1);
        Ok(current)
    }

    /// Peeks at the next nonce without advancing.
    pub const fn peek(&self) -> Option<u64> {
        self.next
    }
}

/// Receiver-side anti-replay guard for a `(Channel, Direction)` stream.
///
/// Defaults to strict monotonic mode (`ReplayGuard::new()`); `ReplayGuard::with_sliding_window()`
/// enables a 64-slot RFC 6479 bitmap for Control frames, and
/// `ReplayGuard::with_media_sliding_window()` enables a 1024-slot bitmap for Media frames where
/// reliable Stream-1 IDRs can be overtaken by hundreds of unreliable datagram P-frames/audio frames
/// across high-RTT multi-hop relays.
#[derive(Debug, Clone)]
pub struct ReplayGuard {
    last_seen_nonce: Option<u64>,
    window_size: u64,
    window_bitmap: [u64; 16],
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayGuard {
    /// Width of the Control sliding-window anti-replay bitmap in nonces.
    pub const SLIDING_WINDOW_SIZE: u64 = 64;
    /// Width of the Media sliding-window anti-replay bitmap in nonces.
    pub const MEDIA_SLIDING_WINDOW_SIZE: u64 = 1024;

    /// Creates a fresh strict monotonic replay guard (`last_seen_nonce = None`).
    pub const fn new() -> Self {
        Self {
            last_seen_nonce: None,
            window_size: 0,
            window_bitmap: [0u64; 16],
        }
    }

    /// Creates a fresh 64-slot sliding-window anti-replay guard (for Control).
    pub const fn with_sliding_window() -> Self {
        Self {
            last_seen_nonce: None,
            window_size: Self::SLIDING_WINDOW_SIZE,
            window_bitmap: [0u64; 16],
        }
    }

    /// Creates a fresh 1024-slot sliding-window anti-replay guard (for Media).
    pub const fn with_media_sliding_window() -> Self {
        Self {
            last_seen_nonce: None,
            window_size: Self::MEDIA_SLIDING_WINDOW_SIZE,
            window_bitmap: [0u64; 16],
        }
    }

    /// Returns the highest authenticated nonce accepted so far.
    pub const fn last_seen_nonce(&self) -> Option<u64> {
        self.last_seen_nonce
    }

    /// Checks whether `nonce` is permitted (never seen before and within window).
    /// Does NOT mutate state; call [`commit`] only after AEAD tag verification succeeds.
    pub fn check(&self, nonce: u64) -> Result<(), ProtoError> {
        if let Some(last) = self.last_seen_nonce {
            if nonce <= last {
                if self.window_size == 0 {
                    return Err(ProtoError::ReplayNonce { nonce, last });
                }
                let diff = last - nonce;
                if diff >= self.window_size {
                    return Err(ProtoError::ReplayNonce { nonce, last });
                }
                let word = (diff / 64) as usize;
                let bit = diff % 64;
                if (self.window_bitmap[word] & (1u64 << bit)) != 0 {
                    return Err(ProtoError::ReplayNonce { nonce, last });
                }
            }
        }
        Ok(())
    }

    /// Records `nonce` after AEAD tag and inner frame validation have succeeded.
    pub fn commit(&mut self, nonce: u64) {
        if self.window_size == 0 {
            debug_assert!(self.last_seen_nonce.is_none_or(|last| nonce > last));
            self.last_seen_nonce = Some(nonce);
            self.window_bitmap = [0u64; 16];
            self.window_bitmap[0] = 1;
            return;
        }
        match self.last_seen_nonce {
            None => {
                self.last_seen_nonce = Some(nonce);
                self.window_bitmap = [0u64; 16];
                self.window_bitmap[0] = 1;
            }
            Some(last) if nonce > last => {
                let shift = nonce - last;
                if shift >= self.window_size {
                    self.window_bitmap = [0u64; 16];
                    self.window_bitmap[0] = 1;
                } else {
                    let word_shift = (shift / 64) as usize;
                    let bit_shift = (shift % 64) as u32;
                    let mut next = [0u64; 16];
                    for i in 0..16 {
                        let src_idx = i + word_shift;
                        if src_idx < 16 {
                            next[src_idx] |= self.window_bitmap[i] << bit_shift;
                            if bit_shift > 0 && src_idx + 1 < 16 {
                                next[src_idx + 1] |= self.window_bitmap[i] >> (64 - bit_shift);
                            }
                        }
                    }
                    next[0] |= 1;
                    self.window_bitmap = next;
                }
                self.last_seen_nonce = Some(nonce);
            }
            Some(last) => {
                let diff = last - nonce;
                if diff < self.window_size {
                    let word = (diff / 64) as usize;
                    let bit = diff % 64;
                    self.window_bitmap[word] |= 1u64 << bit;
                }
            }
        }
    }
}

/// Constructs the 12-byte ChaCha20-Poly1305 nonce: `[0,0,0,0 || u64_nonce BE]`.
#[inline]
pub fn make_nonce96(nonce_u64: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[4..12].copy_from_slice(&nonce_u64.to_be_bytes());
    out
}

/// Constructs the 3-byte AEAD AAD: `[0x01, channel as u8, direction as u8]`.
#[inline]
pub const fn make_aad(channel: Channel, direction: Direction) -> [u8; 3] {
    [EnvelopeKind::Aead as u8, channel as u8, direction as u8]
}

/// Encodes a pre-auth Mode A cleartext record: `[0x00 || 20B Header || Payload]`.
/// Strictly rejects any `FrameType` outside the Mode A whitelist (`0x08..=0x0D`, `0x14..=0x15`).
pub fn encode_cleartext(frame: &Frame) -> Result<Vec<u8>, ProtoError> {
    if !frame.header.frame_type.is_cleartext_allowed() {
        return Err(ProtoError::CleartextFrameForbidden(
            frame.header.frame_type as u8,
        ));
    }
    let plaintext = frame.encode_plaintext()?;
    let mut out = Vec::with_capacity(1 + plaintext.len());
    out.push(EnvelopeKind::CleartextHandshake as u8);
    out.extend_from_slice(&plaintext);
    Ok(out)
}

/// Context-free Mode A cleartext decoder.
/// Rejects any unknown `EnvelopeKind` and any `FrameType` outside `0x08..=0x0D` / `0x14..=0x15`.
pub fn decode_cleartext(record: &[u8]) -> Result<Frame, ProtoError> {
    if record.is_empty() {
        return Err(ProtoError::Truncated {
            expected: CLEARTEXT_MIN_RECORD_LEN,
            actual: 0,
        });
    }
    match EnvelopeKind::try_from(record[0])? {
        EnvelopeKind::CleartextHandshake => {}
        EnvelopeKind::Aead => return Err(ProtoError::InvalidEnvelopeKind(record[0])),
    }
    if record.len() < CLEARTEXT_MIN_RECORD_LEN {
        return Err(ProtoError::Truncated {
            expected: CLEARTEXT_MIN_RECORD_LEN,
            actual: record.len(),
        });
    }
    let header = FrameHeader::decode(&record[1..])?;
    if !header.frame_type.is_cleartext_allowed() {
        return Err(ProtoError::CleartextFrameForbidden(header.frame_type as u8));
    }
    Frame::decode_plaintext(&record[1..])
}

/// Context-aware Mode A cleartext decoder enforcing channel, UDP-probe, and pre-auth rules.
pub fn decode_cleartext_for(
    record: &[u8],
    channel: Channel,
    is_lan_udp: bool,
    auth_established: bool,
) -> Result<Frame, ProtoError> {
    if channel == Channel::Media && !is_lan_udp {
        return Err(ProtoError::CleartextForbiddenOnChannel);
    }
    let frame = decode_cleartext(record)?;
    let ft = frame.header.frame_type;
    if is_lan_udp {
        if !ft.is_lan_udp_probe() {
            return Err(ProtoError::CleartextFrameForbidden(ft as u8));
        }
    } else {
        if auth_established {
            return Err(ProtoError::CleartextFrameForbidden(ft as u8));
        }
        if !ft.is_control_cleartext_allowed() {
            return Err(ProtoError::CleartextFrameForbidden(ft as u8));
        }
    }
    Ok(frame)
}

/// Cached `ring` AEAD key wrapper (ChaCha20-Poly1305 or AES-256-GCM) for hardware-accelerated
/// Mode B records without reconstructing key schedule state on every frame.
pub struct DirectionalCipher {
    key: LessSafeKey,
    suite: CipherSuite,
}

impl std::fmt::Debug for DirectionalCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectionalCipher")
            .field("suite", &self.suite)
            .finish_non_exhaustive()
    }
}

impl DirectionalCipher {
    /// Expands a 32-byte directional key into a reusable `ring::aead::LessSafeKey` using
    /// `ChaCha20Poly1305` (backward-compatible default).
    pub fn new(key: &[u8; 32]) -> Result<Self, ProtoError> {
        Self::new_with_suite(key, CipherSuite::ChaCha20Poly1305)
    }

    /// Expands a 32-byte directional key for the negotiated [`CipherSuite`].
    pub fn new_with_suite(key: &[u8; 32], suite: CipherSuite) -> Result<Self, ProtoError> {
        let alg = match suite {
            CipherSuite::ChaCha20Poly1305 => &CHACHA20_POLY1305,
            CipherSuite::Aes256Gcm => &AES_256_GCM,
        };
        let unbound = UnboundKey::new(alg, key).map_err(|_| ProtoError::AeadError)?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
            suite,
        })
    }

    /// Returns the active [`CipherSuite`] for this cached cipher.
    pub const fn suite(&self) -> CipherSuite {
        self.suite
    }

    #[inline]
    fn seal_in_place_separate_tag(
        &self,
        nonce96: [u8; 12],
        aad: [u8; 3],
        buf: &mut [u8],
    ) -> Result<[u8; AEAD_TAG_LEN], ProtoError> {
        let nonce = Nonce::assume_unique_for_key(nonce96);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce, Aad::from(aad), buf)
            .map_err(|_| ProtoError::AeadError)?;
        let mut out = [0u8; AEAD_TAG_LEN];
        out.copy_from_slice(tag.as_ref());
        Ok(out)
    }

    #[inline]
    fn open_in_place<'a>(
        &self,
        nonce96: [u8; 12],
        aad: [u8; 3],
        in_out: &'a mut [u8],
    ) -> Result<&'a mut [u8], ProtoError> {
        let nonce = Nonce::assume_unique_for_key(nonce96);
        self.key
            .open_in_place(nonce, Aad::from(aad), in_out)
            .map_err(|_| ProtoError::AeadError)
    }
}

/// Encrypts a frame into a Mode B AEAD wire record using a cached [`DirectionalCipher`]:
/// `[0x01 || 8B MonotonicNonce BE || ChaCha20-Poly1305(20B Header || Payload) || 16B Tag]`.
pub fn encrypt_record_with_cipher(
    cipher: &DirectionalCipher,
    channel: Channel,
    direction: Direction,
    nonce_counter: &mut NonceCounter,
    frame: &Frame,
) -> Result<Vec<u8>, ProtoError> {
    let plaintext_len = frame.validated_plaintext_len()?;
    let nonce_u64 = nonce_counter.next_nonce()?;
    let mut out = Vec::with_capacity(1 + 8 + plaintext_len + AEAD_TAG_LEN);
    out.push(EnvelopeKind::Aead as u8);
    out.extend_from_slice(&nonce_u64.to_be_bytes());
    if let Err(err) = frame.encode_plaintext_into(&mut out) {
        if frame.header.frame_type == FrameType::SystemAction && out.len() > 9 {
            out[9..].zeroize();
        }
        return Err(err);
    }

    let nonce96 = make_nonce96(nonce_u64);
    let aad = make_aad(channel, direction);
    let tag = match cipher.seal_in_place_separate_tag(nonce96, aad, &mut out[9..]) {
        Ok(tag) => tag,
        Err(err) => {
            if frame.header.frame_type == FrameType::SystemAction && out.len() > 9 {
                out[9..].zeroize();
            }
            return Err(err);
        }
    };
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Encrypts a frame into a Mode B AEAD wire record:
/// `[0x01 || 8B MonotonicNonce BE || ChaCha20-Poly1305(20B Header || Payload) || 16B Tag]`.
pub fn encrypt_record(
    key: &[u8; 32],
    channel: Channel,
    direction: Direction,
    nonce_counter: &mut NonceCounter,
    frame: &Frame,
) -> Result<Vec<u8>, ProtoError> {
    let cipher = DirectionalCipher::new(key)?;
    encrypt_record_with_cipher(&cipher, channel, direction, nonce_counter, frame)
}

/// Low-level Mode B AEAD encryption given an explicit `nonce_u64` and `[20B Header || Payload]` plaintext.
pub fn encrypt_record_with_nonce(
    key: &[u8; 32],
    channel: Channel,
    direction: Direction,
    nonce_u64: u64,
    plaintext: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    encrypt_record_with_nonce_and_suite(
        key,
        CipherSuite::ChaCha20Poly1305,
        channel,
        direction,
        nonce_u64,
        plaintext,
    )
}

/// Low-level Mode B AEAD encryption using an explicit [`CipherSuite`], `nonce_u64`, and plaintext.
pub fn encrypt_record_with_nonce_and_suite(
    key: &[u8; 32],
    suite: CipherSuite,
    channel: Channel,
    direction: Direction,
    nonce_u64: u64,
    plaintext: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    let cipher = DirectionalCipher::new_with_suite(key, suite)?;
    let nonce96 = make_nonce96(nonce_u64);
    let aad = make_aad(channel, direction);
    let mut out = Vec::with_capacity(1 + 8 + plaintext.len() + AEAD_TAG_LEN);
    out.push(EnvelopeKind::Aead as u8);
    out.extend_from_slice(&nonce_u64.to_be_bytes());
    out.extend_from_slice(plaintext);
    let tag = cipher.seal_in_place_separate_tag(nonce96, aad, &mut out[9..])?;
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Decrypts a Mode B AEAD wire record using a cached [`DirectionalCipher`] with strict
/// pre-decrypt replay checking and post-AEAD commit.
pub fn decrypt_record_with_cipher(
    cipher: &DirectionalCipher,
    channel: Channel,
    direction: Direction,
    replay_guard: &mut ReplayGuard,
    record: &[u8],
) -> Result<Frame, ProtoError> {
    if record.is_empty() {
        return Err(ProtoError::Truncated {
            expected: AEAD_MIN_RECORD_LEN,
            actual: 0,
        });
    }
    match EnvelopeKind::try_from(record[0])? {
        EnvelopeKind::Aead => {}
        EnvelopeKind::CleartextHandshake => {
            return Err(ProtoError::InvalidEnvelopeKind(record[0]));
        }
    }
    if record.len() < AEAD_MIN_RECORD_LEN {
        return Err(ProtoError::Truncated {
            expected: AEAD_MIN_RECORD_LEN,
            actual: record.len(),
        });
    }

    let nonce_u64 = u64::from_be_bytes([
        record[1], record[2], record[3], record[4], record[5], record[6], record[7], record[8],
    ]);

    // Reject duplicate/non-monotonic nonces BEFORE spending CPU on AEAD.
    replay_guard.check(nonce_u64)?;

    let nonce96 = make_nonce96(nonce_u64);
    let aad = make_aad(channel, direction);
    let mut buf = record[9..].to_vec();
    let plaintext = match cipher.open_in_place(nonce96, aad, &mut buf) {
        Ok(pt) => pt,
        Err(err) => {
            buf.zeroize();
            return Err(err);
        }
    };

    // Validate inner 20B header + payload bounds.
    // On authenticated `InvalidFrameType`, commit the nonce so unknown forward-compat frames
    // ignored by a receiver cannot be replayed before the next valid frame, while other decode
    // errors and unauthenticated ciphertexts leave `replay_guard` unchanged.
    let is_sensitive = plaintext.first().copied() == Some(FrameType::SystemAction as u8);
    let decode_res = Frame::decode_plaintext(plaintext);
    if is_sensitive {
        buf.zeroize();
    }
    let frame = match decode_res {
        Ok(frame) => frame,
        Err(err @ ProtoError::InvalidFrameType(_)) => {
            replay_guard.commit(nonce_u64);
            return Err(err);
        }
        Err(err) => return Err(err),
    };

    // Commit AFTER AEAD tag + inner frame validation succeeded.
    replay_guard.commit(nonce_u64);
    Ok(frame)
}

/// Decrypts a Mode B AEAD wire record with strict pre-decrypt replay checking and post-AEAD commit.
pub fn decrypt_record(
    key: &[u8; 32],
    channel: Channel,
    direction: Direction,
    replay_guard: &mut ReplayGuard,
    record: &[u8],
) -> Result<Frame, ProtoError> {
    let cipher = DirectionalCipher::new(key)?;
    decrypt_record_with_cipher(&cipher, channel, direction, replay_guard, record)
}

/// Wraps an outer wire record with a 4-byte Big-Endian length prefix for QUIC streams.
pub fn encode_quic_record(record: &[u8]) -> Result<Vec<u8>, ProtoError> {
    if record.len() > MAX_WIRE_RECORD_LEN {
        return Err(ProtoError::OversizedPayload {
            len: record.len(),
            max: MAX_WIRE_RECORD_LEN,
        });
    }
    let len_u32 = u32::try_from(record.len()).map_err(|_| ProtoError::OversizedPayload {
        len: record.len(),
        max: MAX_WIRE_RECORD_LEN,
    })?;
    let mut out = Vec::with_capacity(4 + record.len());
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(record);
    Ok(out)
}

/// Decodes a single length-prefixed QUIC wire record from the prefix of `buf`.
/// Returns `(record_slice, total_bytes_consumed)`.
pub fn decode_quic_record_prefix(buf: &[u8]) -> Result<(&[u8], usize), ProtoError> {
    if buf.len() < 4 {
        return Err(ProtoError::Truncated {
            expected: 4,
            actual: buf.len(),
        });
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_WIRE_RECORD_LEN {
        return Err(ProtoError::OversizedPayload {
            len,
            max: MAX_WIRE_RECORD_LEN,
        });
    }
    let total = 4 + len;
    if buf.len() < total {
        return Err(ProtoError::Truncated {
            expected: total,
            actual: buf.len(),
        });
    }
    Ok((&buf[4..total], total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{FramePayload, SystemAction, VideoFrame};

    #[test]
    fn encrypt_in_place_roundtrip_and_system_action_zeroization() {
        let key = [0x42u8; 32];
        let mut tx_nonce = NonceCounter::new();
        let mut rx_guard = ReplayGuard::new();

        let sys_frame = Frame::new(
            1,
            100,
            FramePayload::SystemAction(SystemAction::UnlockScreen {
                credential: "my-password-456".to_string(),
            }),
        )
        .unwrap();
        let rec = encrypt_record(
            &key,
            Channel::Control,
            Direction::ClientToHost,
            &mut tx_nonce,
            &sys_frame,
        )
        .unwrap();
        assert!(!rec.windows(15).any(|w| w == b"my-password-456"));
        let decoded = decrypt_record(
            &key,
            Channel::Control,
            Direction::ClientToHost,
            &mut rx_guard,
            &rec,
        )
        .unwrap();
        assert_eq!(decoded, sys_frame);

        let vf = Frame::new(
            2,
            200,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![0xAB; 4096],
            }),
        )
        .unwrap();
        let pt = vf.encode_plaintext().unwrap();
        let rec_direct = encrypt_record(
            &key,
            Channel::Media,
            Direction::HostToClient,
            &mut NonceCounter::new(),
            &vf,
        )
        .unwrap();
        let rec_explicit = encrypt_record_with_nonce(
            &key,
            Channel::Media,
            Direction::HostToClient,
            0,
            &pt,
        )
        .unwrap();
        assert_eq!(rec_direct, rec_explicit);
        assert_eq!(rec_direct.len(), 1 + 8 + pt.len() + AEAD_TAG_LEN);
    }
}
