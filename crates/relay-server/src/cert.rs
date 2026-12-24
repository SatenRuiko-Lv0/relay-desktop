use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct GeneratedCert {
    pub cert_pem: String,
    pub key_pem: String,
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub tls_sha256: [u8; 32],
}

/// Generates a self-signed ECDSA P-256 certificate using `ring` via `rcgen`.
/// SANs always include `localhost`, `127.0.0.1`, and `10.0.2.2`, plus `extra_sans`.
pub fn generate_self_signed_cert(extra_sans: &[String]) -> Result<GeneratedCert> {
    let mut sans = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "10.0.2.2".to_string(),
    ];
    for san in extra_sans {
        let trimmed = san.trim();
        if !trimmed.is_empty() && !sans.iter().any(|s| s == trimmed) {
            sans.push(trimmed.to_string());
        }
    }

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate ECDSA P-256 keypair")?;
    let mut params = CertificateParams::new(sans)
        .context("invalid SAN entry while building TLS certificate params")?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "relay-server");
    params.distinguished_name = dn;

    let cert = params
        .self_signed(&key_pair)
        .context("failed to self-sign relay certificate")?;
    let cert_der = cert.der().to_vec();
    let tls_sha256: [u8; 32] = Sha256::digest(&cert_der).into();

    Ok(GeneratedCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
        cert_der,
        key_der: key_pair.serialize_der(),
        tls_sha256,
    })
}

/// Loads an X.509 certificate chain and PKCS#8/EC private key from PEM files,
/// returning `(certs, key, sha256(leaf_cert_der))`.
pub fn load_tls_identity(
    cert_path: &Path,
    key_path: &Path,
) -> Result<(
    Vec<CertificateDer<'static>>,
    PrivateKeyDer<'static>,
    [u8; 32],
)> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .with_context(|| format!("failed to open certificate file {}", cert_path.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse certificate PEM {}", cert_path.display()))?;
    if certs.is_empty() {
        anyhow::bail!("no certificates found in {}", cert_path.display());
    }
    let key = PrivateKeyDer::from_pem_file(key_path)
        .with_context(|| format!("failed to load private key PEM {}", key_path.display()))?;
    let tls_sha256: [u8; 32] = Sha256::digest(certs[0].as_ref()).into();
    Ok((certs, key, tls_sha256))
}

/// Builds a `rustls::ServerConfig` backed strictly by `ring`.
pub fn build_rustls_server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    alpn_protocols: Vec<Vec<u8>>,
) -> Result<Arc<rustls::ServerConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to configure TLS server certificate/key")?;
    cfg.alpn_protocols = alpn_protocols;
    Ok(Arc::new(cfg))
}

/// Builds a `quinn::ServerConfig` using `rustls` (`ring` provider), ALPN `rp-quic-v1`,
/// TLS 1.3 0-RTT early data, and RFC 9221 unreliable datagram buffers.
pub fn build_quinn_server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<quinn::ServerConfig> {
    let base_cfg = build_rustls_server_config(certs, key, vec![b"rp-quic-v1".to_vec()])?;
    let mut tls_cfg = (*base_cfg).clone();
    tls_cfg.max_early_data_size = u32::MAX;
    tls_cfg.send_half_rtt_data = true;
    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::new(tls_cfg))
        .context("failed to build quinn QuicServerConfig")?;
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    let mut bbr = quinn::congestion::BbrConfig::default();
    bbr.initial_window(512 * 1024);
    transport.congestion_controller_factory(Arc::new(bbr));
    transport.stream_receive_window((4 * 1024 * 1024u32).into());
    transport.receive_window((8 * 1024 * 1024u32).into());
    transport.send_window(8 * 1024 * 1024);
    transport.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
    transport.datagram_send_buffer_size(4 * 1024 * 1024);
    transport.max_idle_timeout(Some(
        Duration::from_secs(30)
            .try_into()
            .expect("30s fits VarInt"),
    ));
    // Server intentionally disables keep-alive so unauthenticated idle QUIC connections
    // expire naturally on max_idle_timeout instead of being kept alive indefinitely by the server.
    // Authenticated clients drive liveness with their own 5s client keep-alive interval.
    transport.keep_alive_interval(None);
    server_cfg.transport_config(Arc::new(transport));
    Ok(server_cfg)
}
