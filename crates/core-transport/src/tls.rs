use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::TransportError;

/// Computes the canonical `tls_sha256` fingerprint: `Sha256(end_entity_cert_der)`.
pub fn leaf_cert_sha256(end_entity_der: &[u8]) -> [u8; 32] {
    Sha256::digest(end_entity_der).into()
}

/// Deduplicates resolved socket addresses and interleaves IPv6 and IPv4 candidates per
/// RFC 8305 (Happy Eyeballs), always starting with IPv6:
/// `[v6_0, v4_0, v6_1, v4_1, ...]`.
pub fn interleave_happy_eyeballs_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut seen = HashSet::with_capacity(addrs.len());
    let mut v6 = Vec::new();
    let mut v4 = Vec::new();
    for addr in addrs {
        if !seen.insert(addr) {
            continue;
        }
        if addr.is_ipv6() {
            v6.push(addr);
        } else {
            v4.push(addr);
        }
    }
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let mut i6 = v6.into_iter();
    let mut i4 = v4.into_iter();
    loop {
        match (i6.next(), i4.next()) {
            (Some(a), Some(b)) => {
                out.push(a);
                out.push(b);
            }
            (Some(a), None) => out.push(a),
            (None, Some(b)) => out.push(b),
            (None, None) => break,
        }
    }
    out
}

/// Returns `true` iff `ip` is strictly a permitted local/emulator address:
/// `127.0.0.0/8`, `::1`, Android emulator host loopback `10.0.2.2`,
/// or their IPv4-mapped IPv6 equivalents (`::ffff:127.0.0.0/8`, `::ffff:10.0.2.2`).
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4 == Ipv4Addr::new(10, 0, 2, 2),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_loopback() || v4 == Ipv4Addr::new(10, 0, 2, 2);
            }
            false
        }
    }
}

/// Returns `true` iff `ip` is a loopback or private RFC1918 / IPv6 ULA (`fc00::/7`) LAN address.
/// Strictly rejects public routable IPs, unspecified addresses, multicast, and APIPA link-local.
pub fn is_private_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_loopback() || v4.is_private();
            }
            false
        }
    }
}

/// Returns `true` iff `host` is strictly `localhost`, `127.0.0.0/8`, `::1`, or `10.0.2.2`.
pub fn is_local_host_str(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return is_local_ip(ip);
    }
    false
}

/// Returns `true` iff `server_name` is strictly `localhost`, `127.0.0.0/8`, `::1`, or `10.0.2.2`.
pub fn is_local_server_name(server_name: &ServerName<'_>) -> bool {
    match server_name {
        ServerName::DnsName(dns) => dns.as_ref().eq_ignore_ascii_case("localhost"),
        ServerName::IpAddress(ip) => is_local_ip(IpAddr::from(*ip)),
        _ => false,
    }
}

/// Custom `rustls` certificate verifier enforcing:
/// 1. Explicit `tls_sha256` leaf DER SHA-256 pinning when `Some(digest)` (no fallback on mismatch).
/// 2. Local-only insecure bypass when `tls_sha256 == None && allow_insecure_local == true`
///    and `server_name` is strictly local (`127.0.0.0/8`, `::1`, `localhost`, `10.0.2.2`).
/// 3. Standard WebPKI (`webpki-roots`) verification otherwise.
///
/// Always delegates TLS 1.2 / 1.3 handshake signature verification to `ring` so proof-of-possession
/// of the leaf certificate private key is strictly enforced in all modes.
fn default_webpki_verifier() -> Result<&'static Arc<WebPkiServerVerifier>, TransportError> {
    static VERIFIER: OnceLock<Result<Arc<WebPkiServerVerifier>, String>> = OnceLock::new();
    VERIFIER
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| TransportError::TlsVerification(e.clone()))
}

#[derive(Debug)]
pub struct PinnedOrLocalVerifier {
    tls_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
    webpki_verifier: Option<Arc<WebPkiServerVerifier>>,
    sig_algs: WebPkiSupportedAlgorithms,
}

impl PinnedOrLocalVerifier {
    /// Constructs a `PinnedOrLocalVerifier` backed by `rustls::crypto::ring`.
    pub fn new(
        tls_sha256: Option<[u8; 32]>,
        allow_insecure_local: bool,
    ) -> Result<Self, TransportError> {
        let provider = rustls::crypto::ring::default_provider();
        let sig_algs = provider.signature_verification_algorithms;
        let webpki_verifier = if tls_sha256.is_none() && !allow_insecure_local {
            Some(Arc::clone(default_webpki_verifier()?))
        } else {
            None
        };

        Ok(Self {
            tls_sha256,
            allow_insecure_local,
            webpki_verifier,
            sig_algs,
        })
    }
}

impl ServerCertVerifier for PinnedOrLocalVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        if let Some(expected) = self.tls_sha256 {
            let actual = leaf_cert_sha256(end_entity.as_ref());
            if bool::from(actual.ct_eq(&expected)) {
                return Ok(ServerCertVerified::assertion());
            }
            return Err(RustlsError::General(
                "tls_sha256 certificate pin mismatch".into(),
            ));
        }

        if self.allow_insecure_local {
            if is_local_server_name(server_name) {
                return Ok(ServerCertVerified::assertion());
            }
            return Err(RustlsError::General(
                "allow_insecure_local rejected for non-local server_name".into(),
            ));
        }

        let verifier = self
            .webpki_verifier
            .as_ref()
            .ok_or_else(|| RustlsError::General("missing WebPKI verifier".into()))?;
        verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.sig_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.sig_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.sig_algs.supported_schemes()
    }
}

/// Builds a `ring`-backed `rustls::ClientConfig` using `PinnedOrLocalVerifier` and optional ALPN.
pub fn build_rustls_client_config(
    tls_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
    alpn: Option<&[u8]>,
) -> Result<Arc<rustls::ClientConfig>, TransportError> {
    build_rustls_client_config_inner(tls_sha256, allow_insecure_local, alpn, false)
}

fn build_rustls_client_config_inner(
    tls_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
    alpn: Option<&[u8]>,
    enable_0rtt: bool,
) -> Result<Arc<rustls::ClientConfig>, TransportError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedOrLocalVerifier::new(
        tls_sha256,
        allow_insecure_local,
    )?);

    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::TlsVerification(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    if let Some(proto) = alpn {
        cfg.alpn_protocols = vec![proto.to_vec()];
    }
    if enable_0rtt {
        cfg.enable_early_data = true;
        cfg.resumption = rustls::client::Resumption::in_memory_sessions(64);
    }

    Ok(Arc::new(cfg))
}

type QuicTlsCacheKey = (Option<[u8; 32]>, bool, Option<Vec<u8>>);

/// Returns a cached `ring`-backed `rustls::ClientConfig` with TLS 1.3 session resumption and
/// `enable_early_data = true` so subsequent QUIC connections to the same pinned relay complete
/// with **0-RTT**.
pub fn build_cached_quic_rustls_client_config(
    tls_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
    alpn: Option<&[u8]>,
) -> Result<Arc<rustls::ClientConfig>, TransportError> {
    static CACHE: OnceLock<Mutex<HashMap<QuicTlsCacheKey, Arc<rustls::ClientConfig>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (tls_sha256, allow_insecure_local, alpn.map(|p| p.to_vec()));
    if let Some(existing) = cache.lock().unwrap().get(&key).cloned() {
        return Ok(existing);
    }
    let created = build_rustls_client_config_inner(tls_sha256, allow_insecure_local, alpn, true)?;
    let mut guard = cache.lock().unwrap();
    let entry = guard.entry(key).or_insert_with(|| Arc::clone(&created));
    Ok(Arc::clone(entry))
}

/// Certificate verifier used ONLY for direct private-LAN QUIC upgrades whose payload is already
/// E2EE-authenticated by Ed25519/X25519 session keys and gated by the 128-bit `probe_token`.
///
/// Strictly requires `ServerName::IpAddress(ip)` with `is_private_lan_ip(ip) == true` and still
/// enforces TLS 1.2/1.3 handshake signature verification via `ring`.
#[derive(Debug)]
struct PrivateLanSelfSignedVerifier {
    sig_algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PrivateLanSelfSignedVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        match server_name {
            ServerName::IpAddress(ip) if is_private_lan_ip(IpAddr::from(*ip)) => {
                Ok(ServerCertVerified::assertion())
            }
            _ => Err(RustlsError::General(
                "private LAN self-signed verifier rejected non-private peer".into(),
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.sig_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.sig_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.sig_algs.supported_schemes()
    }
}

/// Builds a `ring`-backed `rustls::ClientConfig` accepting ephemeral self-signed certificates
/// strictly for private RFC1918 / ULA / loopback LAN IP peers.
pub fn build_private_lan_rustls_client_config(
    alpn: Option<&[u8]>,
) -> Result<Arc<rustls::ClientConfig>, TransportError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let sig_algs = provider.signature_verification_algorithms;
    let verifier = Arc::new(PrivateLanSelfSignedVerifier { sig_algs });

    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::TlsVerification(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    if let Some(proto) = alpn {
        cfg.alpn_protocols = vec![proto.to_vec()];
    }

    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_or_local_verifier_lazily_skips_webpki_when_pinned_or_local() {
        let pinned = PinnedOrLocalVerifier::new(Some([0x11; 32]), false).unwrap();
        assert!(pinned.webpki_verifier.is_none());

        let local = PinnedOrLocalVerifier::new(None, true).unwrap();
        assert!(local.webpki_verifier.is_none());

        let webpki_a = PinnedOrLocalVerifier::new(None, false).unwrap();
        let webpki_b = PinnedOrLocalVerifier::new(None, false).unwrap();
        assert!(Arc::ptr_eq(
            webpki_a.webpki_verifier.as_ref().unwrap(),
            webpki_b.webpki_verifier.as_ref().unwrap(),
        ));
    }

    #[test]
    fn happy_eyeballs_interleaves_v6_first_and_deduplicates() {
        let v4_a: SocketAddr = "203.0.113.1:9443".parse().unwrap();
        let v4_b: SocketAddr = "203.0.113.2:9443".parse().unwrap();
        let v6_a: SocketAddr = "[2001:db8::1]:9443".parse().unwrap();
        let v6_b: SocketAddr = "[2001:db8::2]:9443".parse().unwrap();
        let v6_c: SocketAddr = "[2001:db8::3]:9443".parse().unwrap();

        let mixed = interleave_happy_eyeballs_addrs(vec![v4_a, v4_b, v6_a, v4_a, v6_b, v6_c, v6_a]);
        assert_eq!(mixed, vec![v6_a, v4_a, v6_b, v4_b, v6_c]);

        assert_eq!(
            interleave_happy_eyeballs_addrs(vec![v4_a, v4_b, v4_a]),
            vec![v4_a, v4_b]
        );
        assert_eq!(
            interleave_happy_eyeballs_addrs(vec![v6_a, v6_b]),
            vec![v6_a, v6_b]
        );
        assert!(interleave_happy_eyeballs_addrs(vec![]).is_empty());
    }
}
