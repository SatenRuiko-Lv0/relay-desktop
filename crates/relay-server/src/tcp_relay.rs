use std::io::IoSlice;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    Channel, RawTcpChallenge, RawTcpRegisterPacket, RawTcpServerProof, RelayReply, RelayStatus,
    Role, MAX_CONTROL_WIRE_RECORD_LEN, MAX_ROOM_ID_LEN, MAX_WIRE_RECORD_LEN,
    RAW_TCP_KEEPALIVE_CAP_TAG, RAW_TCP_MAGIC, RAW_TCP_REGISTER_HEADER_LEN, RELAY_REPLY_MAGIC,
};
use rand::rngs::OsRng;
use rand::RngCore;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::warn;

use crate::hub::{ConnectionPermit, PeerRegistrationGuard, RawTcpMediaBind, RelayHub, RelayOutbound};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const MEDIA_PAIR_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-write stall timeout for paired raw TCP Media forwarding (`30s`, matching `hbbr`).
/// Read idle is governed by TCP keepalive (`20s` + `5s`) and `cancel_rx` tied to `Channel::Control`
/// so a completely static desktop never drops mid-session.
const MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MEDIA_COPY_BUF_BYTES: usize = 64 * 1024;
const INITIAL_CONTROL_RECORD_BUF_CAP: usize = 8 * 1024;
const INITIAL_MEDIA_RECORD_BUF_CAP: usize = 64 * 1024;
const RECORD_READ_CHUNK_BYTES: usize = 16 * 1024;
pub(crate) const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

pub(crate) struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    pub(crate) fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    pub(crate) async fn finish_or_abort(&mut self, timeout: Duration) {
        if let Some(mut handle) = self.0.take() {
            if tokio::time::timeout(timeout, &mut handle).await.is_err() {
                handle.abort();
            }
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub(crate) async fn write_length_prefixed_vectored<W>(
    writer: &mut W,
    payload: &[u8],
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_WIRE_RECORD_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "record exceeds MAX_WIRE_RECORD_LEN",
        ));
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "record exceeds u32::MAX",
        )
    })?;
    let hdr = len_u32.to_be_bytes();
    let total = 4 + payload.len();
    let mut written = 0usize;
    while written < total {
        if written < 4 {
            let bufs = [IoSlice::new(&hdr[written..]), IoSlice::new(payload)];
            let n = writer.write_vectored(&bufs).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write length-prefixed record",
                ));
            }
            written += n;
        } else {
            writer.write_all(&payload[written - 4..]).await?;
            break;
        }
    }
    Ok(())
}

pub(crate) struct RawTcpMediaGuard {
    pub(crate) hub: Arc<RelayHub>,
    pub(crate) room_id: String,
    pub(crate) eff_conn_id: u64,
    pub(crate) role: Role,
}
impl Drop for RawTcpMediaGuard {
    fn drop(&mut self) {
        self.hub
            .cleanup_raw_tcp_media(&self.room_id, self.eff_conn_id, self.role);
    }
}

fn encode_reply_with_server_proof(
    reply: &RelayReply,
    token: &str,
    server_nonce: &[u8; 16],
    pkt: &RawTcpRegisterPacket,
) -> Result<Vec<u8>> {
    let mut out = reply
        .encode()
        .context("failed to encode raw tcp RelayReply")?;
    let proof = RawTcpServerProof::new_signed(
        token,
        server_nonce,
        &pkt.client_nonce,
        pkt.role,
        pkt.channel,
        pkt.conn_id,
        &pkt.room_id,
        reply,
    );
    out.extend_from_slice(&proof.encode());
    Ok(out)
}

pub fn configure_raw_tcp_socket(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    // Leave OS TCP SO_SNDBUF / SO_RCVBUF autotuning enabled to avoid kernel-side bufferbloat.
    let sock = SockRef::from(stream);
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "android", target_os = "macos")),
        allow(unused_mut)
    )]
    let mut keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(20))
        .with_interval(Duration::from_secs(5));
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        keepalive = keepalive.with_retries(3);
    }
    let _ = sock.set_tcp_keepalive(&keepalive);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let fd = stream.as_raw_fd();
        let lowat: libc::c_int = 64 * 1024;
        let user_timeout_ms: libc::c_uint = 15_000;
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                (&lowat as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                (&user_timeout_ms as *const libc::c_uint).cast(),
                std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
            );
        }
    }
}

async fn copy_half_with_write_timeout<R, W>(
    reader: &mut R,
    writer: &mut W,
    counter: &std::sync::atomic::AtomicU64,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; MEDIA_COPY_BUF_BYTES];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            let _ = writer.shutdown().await;
            return Ok(());
        }
        tokio::time::timeout(MEDIA_WRITE_TIMEOUT, writer.write_all(&buf[..n]))
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "raw tcp media relay write timed out",
                )
            })??;
        counter.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
struct PipeGuard {
    r: libc::c_int,
    w: libc::c_int,
}

#[cfg(target_os = "linux")]
impl Drop for PipeGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::close(self.r);
            let _ = libc::close(self.w);
        }
    }
}

#[cfg(target_os = "linux")]
fn create_splice_pipe() -> std::io::Result<PipeGuard> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    const SPLICE_PIPE_BYTES: libc::c_int = 256 * 1024;
    unsafe {
        let _ = libc::fcntl(fds[1], libc::F_SETPIPE_SZ, SPLICE_PIPE_BYTES);
    }
    Ok(PipeGuard {
        r: fds[0],
        w: fds[1],
    })
}

#[cfg(target_os = "linux")]
fn splice_once(from_fd: libc::c_int, to_fd: libc::c_int, len: usize) -> std::io::Result<usize> {
    loop {
        let n = unsafe {
            libc::splice(
                from_fd,
                std::ptr::null_mut(),
                to_fd,
                std::ptr::null_mut(),
                len,
                libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

#[cfg(target_os = "linux")]
async fn copy_half_splice(
    src: &TcpStream,
    dst: &TcpStream,
    pipe: PipeGuard,
    counter: &std::sync::atomic::AtomicU64,
) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    const SPLICE_CHUNK_BYTES: usize = 256 * 1024;
    let src_fd = src.as_raw_fd();
    let dst_fd = dst.as_raw_fd();
    let mut in_pipe = 0usize;
    loop {
        if in_pipe == 0 {
            src.readable().await?;
            match src.try_io(tokio::io::Interest::READABLE, || {
                splice_once(src_fd, pipe.w, SPLICE_CHUNK_BYTES)
            }) {
                Ok(0) => {
                    unsafe {
                        let _ = libc::shutdown(dst_fd, libc::SHUT_WR);
                    }
                    return Ok(());
                }
                Ok(n) => {
                    in_pipe = n;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            }
        }
        let write_deadline = tokio::time::Instant::now() + MEDIA_WRITE_TIMEOUT;
        while in_pipe > 0 {
            tokio::time::timeout_at(write_deadline, dst.writable())
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "raw tcp media splice write timed out",
                    )
                })??;
            match dst.try_io(tokio::io::Interest::WRITABLE, || {
                splice_once(pipe.r, dst_fd, in_pipe)
            }) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "splice returned 0 bytes writing to peer socket",
                    ));
                }
                Ok(n) => {
                    in_pipe -= n;
                    counter.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

pub(crate) async fn relay_bidirectional_media(a: &mut TcpStream, b: &mut TcpStream) -> u64 {
    let total = std::sync::atomic::AtomicU64::new(0);
    #[cfg(target_os = "linux")]
    {
        if let (Ok(pipe_ab), Ok(pipe_ba)) = (create_splice_pipe(), create_splice_pipe()) {
            let mut a_to_b = std::pin::pin!(copy_half_splice(&*a, &*b, pipe_ab, &total));
            let mut b_to_a = std::pin::pin!(copy_half_splice(&*b, &*a, pipe_ba, &total));
            let res = tokio::select! {
                r = &mut a_to_b => r,
                r = &mut b_to_a => r,
            };
            let is_unsupported = res.as_ref().is_err_and(|err| {
                matches!(
                    err.raw_os_error(),
                    Some(libc::EPERM | libc::ENOSYS | libc::EINVAL)
                )
            });
            if is_unsupported && total.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                warn!("splice(2) unavailable in runtime environment; falling back to userspace copy");
            } else {
                return total.load(std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    let (mut ar, mut aw) = a.split();
    let (mut br, mut bw) = b.split();
    let mut a_to_b = std::pin::pin!(copy_half_with_write_timeout(&mut ar, &mut bw, &total));
    let mut b_to_a = std::pin::pin!(copy_half_with_write_timeout(&mut br, &mut aw, &total));
    tokio::select! {
        _ = &mut a_to_b => {}
        _ = &mut b_to_a => {}
    }
    total.load(std::sync::atomic::Ordering::Relaxed)
}

async fn read_raw_register_packet(stream: &mut TcpStream) -> Result<RawTcpRegisterPacket> {
    let mut hdr = [0u8; RAW_TCP_REGISTER_HEADER_LEN];
    stream
        .read_exact(&mut hdr)
        .await
        .context("failed to read RPR1 header")?;
    let room_len = u16::from_be_bytes([hdr[63], hdr[64]]) as usize;
    if room_len == 0 || room_len > MAX_ROOM_ID_LEN {
        anyhow::bail!("invalid RPR1 room_id length {room_len}");
    }
    let mut full = Vec::with_capacity(RAW_TCP_REGISTER_HEADER_LEN + room_len);
    full.extend_from_slice(&hdr);
    let mut room_buf = vec![0u8; room_len];
    stream
        .read_exact(&mut room_buf)
        .await
        .context("failed to read RPR1 room_id")?;
    full.extend_from_slice(&room_buf);
    RawTcpRegisterPacket::decode(&full).context("invalid RawTcpRegisterPacket")
}

/// Handles a Raw TCP Relay (`"RPT1"`) connection multiplexed on the same TCP port as WSS (`:8443`).
///
/// - Zero outer TLS (all payload records are already E2EE ChaCha20-Poly1305 with X25519 + Ed25519).
/// - Zero WebSocket framing / XOR masking overhead.
/// - Challenge-response HMAC-SHA256 authentication (`RPN1` -> `RPR1`) so `relay_token` never
///   traverses the wire in cleartext, plus 0-RTT NAT-reflected public TCP address delivery.
/// - Zero-copy `tokio::io::copy_bidirectional` byte-pipe for Raw TCP Media pairs (`hbbr`-style).
pub async fn handle_raw_tcp_connection(
    stream: TcpStream,
    hub: Arc<RelayHub>,
) -> Result<()> {
    handle_raw_tcp_connection_with_permit(stream, hub, None).await
}

pub async fn handle_raw_tcp_connection_with_permit(
    mut stream: TcpStream,
    hub: Arc<RelayHub>,
    mut conn_permit: Option<ConnectionPermit>,
) -> Result<()> {
    configure_raw_tcp_socket(&stream);

    let mut magic = [0u8; 4];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut magic))
        .await
        .context("raw tcp magic read timeout")?
        .context("raw tcp magic read failed")?;
    if magic != RAW_TCP_MAGIC {
        anyhow::bail!("unexpected raw tcp magic");
    }

    let mut nonce = [0u8; 16];
    OsRng.fill_bytes(&mut nonce);
    let challenge = RawTcpChallenge {
        nonce,
        reflected_addr: stream.peer_addr().ok(),
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(&challenge.encode()))
        .await
        .context("raw tcp challenge write timeout")?
        .context("raw tcp challenge write failed")?;

    let peer_ip = stream.peer_addr().ok().map(|sa| sa.ip());
    let pkt = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_raw_register_packet(&mut stream))
        .await
    {
        Ok(Ok(pkt)) => pkt,
        Ok(Err(err)) => {
            if let Some(ip) = peer_ip {
                hub.record_rejected_auth_for_ip(ip);
            } else {
                hub.record_rejected_auth();
            }
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: format!("invalid raw tcp registration packet: {err}"),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(&encoded)).await;
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return Ok(());
        }
        Err(_) => {
            if let Some(ip) = peer_ip {
                hub.record_rejected_auth_for_ip(ip);
            } else {
                hub.record_rejected_auth();
            }
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "raw tcp handshake timeout".to_string(),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(&encoded)).await;
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return Ok(());
        }
    };

    let verified_token = hub.current_token();
    if !pkt.verify_mac(&verified_token, &nonce) {
        if let Some(ip) = peer_ip {
            hub.record_rejected_auth_for_ip(ip);
        } else {
            hub.record_rejected_auth();
        }
        let reply = RelayReply {
            status: RelayStatus::AuthRejected,
            reason: "invalid raw tcp relay_token HMAC".to_string(),
        };
        if let Ok(encoded) = reply.encode() {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(&encoded)).await;
        }
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
        return Ok(());
    }

    if pkt.channel == Channel::Media {
        let bound_reply = RelayReply {
            status: RelayStatus::MediaBound,
            reason: "media bound".to_string(),
        };
        let bound_reply_wire =
            encode_reply_with_server_proof(&bound_reply, &verified_token, &nonce, &pkt)?;
        let (stream_opt, permit_opt, bind) = hub.try_bind_raw_tcp_media(
            &pkt.room_id,
            pkt.role,
            pkt.conn_id,
            stream,
            bound_reply_wire,
            conn_permit.take(),
        );
        conn_permit = permit_opt;
        match bind {
            RawTcpMediaBind::HandedOff => {
                // Waiting peer's task now owns both sockets AND both ConnectionPermits,
                // writes our authenticated `MediaBound` reply + `RPS1` server proof, and runs
                // zero-copy `copy_bidirectional`.
                return Ok(());
            }
            RawTcpMediaBind::Waiting {
                eff_conn_id,
                peer_rx,
                mut cancel_rx,
            } => {
                let _media_guard = RawTcpMediaGuard {
                    hub: Arc::clone(&hub),
                    room_id: pkt.room_id.clone(),
                    eff_conn_id,
                    role: pkt.role,
                };
                let mut my_stream = stream_opt.expect("waiting bind retains stream");
                let _my_permit = conn_permit.take();
                let waiting_reply = RelayReply {
                    status: RelayStatus::RegisteredWaiting,
                    reason: "media registered waiting".to_string(),
                };
                let waiting_wire = encode_reply_with_server_proof(
                    &waiting_reply,
                    &verified_token,
                    &nonce,
                    &pkt,
                )?;
                if !matches!(
                    tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.write_all(&waiting_wire))
                        .await,
                    Ok(Ok(()))
                ) {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                    return Ok(());
                }

                let peer_handoff_opt = tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => None,
                    res = tokio::time::timeout(MEDIA_PAIR_WAIT_TIMEOUT, peer_rx) => {
                        match res {
                            Ok(Ok(ph)) => Some(ph),
                            _ => None,
                        }
                    }
                };

                let Some(mut peer_handoff) = peer_handoff_opt else {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                    return Ok(());
                };
                let _peer_permit = peer_handoff.permit.take();

                // Deliver the single initial authenticated `MediaBound` reply + `RPS1` proof
                // to the second-arriving peer before entering zero-copy byte-pipe mode.
                if !matches!(
                    tokio::time::timeout(
                        HANDSHAKE_TIMEOUT,
                        peer_handoff
                            .stream
                            .write_all(&peer_handoff.bound_reply_wire),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                    return Ok(());
                }

                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => {}
                    relayed = relay_bidirectional_media(&mut my_stream, &mut peer_handoff.stream) => {
                        if relayed > 0 {
                            hub.record_bytes_relayed(relayed as usize);
                        }
                    }
                }

                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                let _ =
                    tokio::time::timeout(HANDSHAKE_TIMEOUT, peer_handoff.stream.shutdown()).await;
                return Ok(());
            }
            RawTcpMediaBind::Rejected(reply) => {
                let mut s = stream_opt.expect("rejected bind retains stream");
                if let Ok(encoded) = reply.encode() {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.write_all(&encoded)).await;
                }
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.shutdown()).await;
                return Ok(());
            }
            RawTcpMediaBind::FallbackFramed => {
                stream = stream_opt.expect("fallback bind retains stream");
            }
        }
    }

    let _held_permit = conn_permit;
    handle_framed_raw_tcp(stream, hub, pkt, &verified_token, &nonce, peer_ip).await
}

async fn handle_framed_raw_tcp(
    mut stream: TcpStream,
    hub: Arc<RelayHub>,
    pkt: RawTcpRegisterPacket,
    verified_token: &str,
    server_nonce: &[u8; 16],
    peer_ip: Option<std::net::IpAddr>,
) -> Result<()> {
    let channel = pkt.channel;
    let reg = hub.register_raw_tcp(pkt.role, channel, &pkt.room_id, pkt.conn_id);
    if !reg.accepted {
        if let Some(ip) = peer_ip {
            hub.record_ip_auth_failure(ip);
        }
        if let Ok(init_bytes) = reg.initial_reply.encode() {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(&init_bytes)).await;
        }
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
        return Ok(());
    }

    let peer_id = reg.peer_id;
    let _peer_guard = PeerRegistrationGuard::new(Arc::clone(&hub), peer_id);

    let mut initial_reply = reg.initial_reply;
    if channel == Channel::Control && !initial_reply.supports_raw_tcp_keepalive() {
        if !initial_reply.reason.is_empty() {
            initial_reply.reason.push(';');
        }
        initial_reply.reason.push_str(RAW_TCP_KEEPALIVE_CAP_TAG);
    }
    let init_wire = encode_reply_with_server_proof(&initial_reply, verified_token, server_nonce, &pkt)?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(&init_wire))
        .await
        .context("initial raw tcp RelayReply write timeout")?
        .context("failed to write initial raw tcp RelayReply")?;

    let mut rx = reg.rx;
    let target_slot = reg.target_slot;
    let (mut read_half, mut write_half) = stream.into_split();
    let (close_tx, mut close_rx) = watch::channel(false);

    let mut writer_guard = AbortOnDrop::new(tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            match outbound {
                RelayOutbound::InitialReply(rr) => {
                    if let Ok(encoded) = rr.encode() {
                        if !matches!(
                            tokio::time::timeout(MEDIA_WRITE_TIMEOUT, write_half.write_all(&encoded))
                                .await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                }
                RelayOutbound::NoticeReply(rr) => {
                    if channel == Channel::Control {
                        if let Ok(encoded) = rr.encode() {
                            if !matches!(
                                tokio::time::timeout(
                                    MEDIA_WRITE_TIMEOUT,
                                    write_length_prefixed_vectored(&mut write_half, &encoded),
                                )
                                .await,
                                Ok(Ok(()))
                            ) {
                                break;
                            }
                        }
                    }
                }
                RelayOutbound::Data(bytes) => {
                    if !matches!(
                        tokio::time::timeout(
                            MEDIA_WRITE_TIMEOUT,
                            write_length_prefixed_vectored(&mut write_half, &bytes),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
                RelayOutbound::Close(maybe_rr) => {
                    if channel == Channel::Control {
                        if let Some(rr) = maybe_rr {
                            if let Ok(encoded) = rr.encode() {
                                let _ = tokio::time::timeout(
                                    HANDSHAKE_TIMEOUT,
                                    write_length_prefixed_vectored(&mut write_half, &encoded),
                                )
                                .await;
                            }
                        }
                    }
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_half.shutdown()).await;
                    break;
                }
            }
        }
        let _ = close_tx.send(true);
    }));

    let (max_record_len, initial_buf_cap) = match channel {
        Channel::Control => (MAX_CONTROL_WIRE_RECORD_LEN, INITIAL_CONTROL_RECORD_BUF_CAP),
        Channel::Media => (MAX_WIRE_RECORD_LEN, INITIAL_MEDIA_RECORD_BUF_CAP),
    };
    let mut chunk = [0u8; RECORD_READ_CHUNK_BYTES];
    loop {
        let mut len_buf = [0u8; 4];
        let read_len_res = tokio::select! {
            biased;
            _ = close_rx.changed() => {
                if *close_rx.borrow() {
                    break;
                }
                continue;
            }
            res = read_half.read_exact(&mut len_buf) => res,
        };
        if read_len_res.is_err() {
            break;
        }
        let record_len = u32::from_be_bytes(len_buf) as usize;
        if record_len == 0 && channel == Channel::Control {
            // Swallow 0-length Raw TCP Control keepalive probes before forwarding to peer / hub.
            continue;
        }
        if record_len > max_record_len {
            break;
        }
        let mut buf = Vec::with_capacity(record_len.min(initial_buf_cap));
        let mut body_ok = true;
        while buf.len() < record_len {
            let remaining = record_len - buf.len();
            let to_read = remaining.min(chunk.len());
            let read_chunk_res = tokio::select! {
                biased;
                _ = close_rx.changed() => {
                    if *close_rx.borrow() {
                        body_ok = false;
                        break;
                    }
                    continue;
                }
                res = read_half.read(&mut chunk[..to_read]) => res,
            };
            match read_chunk_res {
                Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                _ => {
                    body_ok = false;
                    break;
                }
            }
        }
        if !body_ok {
            break;
        }

        let bytes = Bytes::from(buf);
        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
            if let Some(ip) = peer_ip {
                hub.record_rejected_auth_for_ip(ip);
            } else {
                hub.record_rejected_auth();
            }
            warn!(
                peer_id,
                "disconnecting peer attempting to forward forged RelayReply over Raw TCP"
            );
            break;
        }
        if let Some(peer_tx) = hub.take_forward_target(&target_slot, &bytes) {
            tokio::select! {
                biased;
                _ = close_rx.changed() => break,
                res = peer_tx.send(RelayOutbound::Data(bytes)) => {
                    match res {
                        Ok(()) => hub.record_bytes_relayed(record_len),
                        Err(_) => break,
                    }
                }
            }
        }
    }

    drop(_peer_guard);
    writer_guard.finish_or_abort(WRITER_DRAIN_TIMEOUT).await;

    Ok(())
}
