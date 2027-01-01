//! TLS identity management, 13-day ECDSA P-256 self-signed certificate generation,
//! SHA-256 leaf fingerprint calculation, and `quinn` server/client builders.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{
        ring::default_provider, verify_tls12_signature, verify_tls13_signature, CryptoProvider,
    },
    pki_types::{
        pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime,
    },
    sign::CertifiedKey,
    DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme,
};
use sha2::{Digest, Sha256};

/// HTTP/3 ALPN token used by WebTransport connections.
pub const ALPN_H3: &[u8] = b"h3";

/// Raw QUIC ALPN token for IETF `draft-ietf-moq-transport-22`.
pub const ALPN_MOQT_22: &[u8] = b"moqt-22";

/// String form of [`ALPN_H3`].
pub const ALPN_H3_STR: &str = "h3";

/// String form of [`ALPN_MOQT_22`].
pub const ALPN_MOQT_22_STR: &str = "moqt-22";

/// Default QUIC maximum concurrent unidirectional streams (`1024`) for GOP fan-out.
pub const DEFAULT_MAX_UNI_STREAMS: u32 = 1024;

/// Default QUIC maximum concurrent bidirectional streams (`256`) for control/requests.
pub const DEFAULT_MAX_BIDI_STREAMS: u32 = 256;

/// Default QUIC keep-alive interval (`5s`).
pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(5);

/// Default QUIC idle timeout (`15s`) so abruptly dropped clients release send buffers promptly.
pub const DEFAULT_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Default QUIC connection-level send window (`512 KiB`, down from `quinn`'s 8 MiB default)
/// to bound in-flight memory when many subscribers go black-hole simultaneously.
pub const DEFAULT_QUIC_SEND_WINDOW: u64 = 512 * 1024;

/// Default QUIC connection-level receive window (`1 MiB`).
pub const DEFAULT_QUIC_RECEIVE_WINDOW: u32 = 1024 * 1024;

/// Default QUIC per-stream receive window (`256 KiB`).
pub const DEFAULT_QUIC_STREAM_RECEIVE_WINDOW: u32 = 256 * 1024;

/// Default QUIC datagram receive buffer (`64 KiB`), ensuring RFC 9297 `max_datagram_frame_size`
/// is advertised when HTTP/3 `SETTINGS` announces `H3_DATAGRAM = 1`.
const DEFAULT_DATAGRAM_RECV_BUF: usize = 65_536;

/// Default SANs placed in auto-generated development ECDSA certificates.
const DEFAULT_SELF_SIGNED_SANS: &[&str] = &["localhost", "127.0.0.1", "::1"];

/// Errors produced when loading, generating, or configuring MoQ TLS credentials.
#[derive(Debug, thiserror::Error)]
pub enum MoqTlsError {
    #[error("both tls_cert and tls_key must be provided together")]
    IncompleteKeyPair,

    #[error("failed to load TLS certificate '{path}': {reason}")]
    CertRead { path: String, reason: String },

    #[error("no certificates found in PEM file '{0}'")]
    EmptyCertChain(String),

    #[error("failed to load TLS private key '{path}': {reason}")]
    KeyRead { path: String, reason: String },

    #[error("TLS certificate and private key do not match: {0}")]
    KeyMismatch(#[source] RustlsError),

    #[error("failed to generate self-signed ECDSA P-256 certificate: {0}")]
    SelfSignedGen(String),

    #[error("invalid SHA-256 certificate fingerprint: {0}")]
    InvalidFingerprint(String),

    #[error("rustls configuration error: {0}")]
    Rustls(#[from] RustlsError),

    #[error("QUIC TLS configuration error: {0}")]
    QuicCrypto(String),
}

/// Computes the raw 32-byte SHA-256 digest of a leaf certificate's DER encoding.
#[inline]
pub fn cert_sha256_fingerprint(cert_der: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(cert_der);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Parses a 64-character hex (or colon-separated `AA:BB:...`) SHA-256 fingerprint.
pub fn parse_sha256_fingerprint_hex(input: &str) -> Result<[u8; 32], MoqTlsError> {
    let trimmed = input.trim();
    let normalized: String = trimmed.chars().filter(|&c| c != ':').collect();
    let bytes = hex::decode(&normalized)
        .map_err(|e| MoqTlsError::InvalidFingerprint(format!("hex decode error: {e}")))?;
    bytes.try_into().map_err(|v: Vec<u8>| {
        MoqTlsError::InvalidFingerprint(format!("expected 32 bytes, got {}", v.len()))
    })
}

/// Builds the tuned [`quinn::TransportConfig`] shared by `xmoq` server and client endpoints.
pub fn default_quic_transport_config() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_uni_streams(DEFAULT_MAX_UNI_STREAMS.into());
    transport.max_concurrent_bidi_streams(DEFAULT_MAX_BIDI_STREAMS.into());
    transport.keep_alive_interval(Some(DEFAULT_KEEP_ALIVE));
    if let Ok(idle) = quinn::IdleTimeout::try_from(DEFAULT_MAX_IDLE_TIMEOUT) {
        transport.max_idle_timeout(Some(idle));
    }
    transport.send_window(DEFAULT_QUIC_SEND_WINDOW);
    transport.receive_window(DEFAULT_QUIC_RECEIVE_WINDOW.into());
    transport.stream_receive_window(DEFAULT_QUIC_STREAM_RECEIVE_WINDOW.into());
    transport.datagram_receive_buffer_size(Some(DEFAULT_DATAGRAM_RECV_BUF));
    transport
}

/// Loaded or auto-generated TLS certificate chain, private key, and leaf SHA-256 fingerprint.
pub struct MoqTlsIdentity {
    cert_chain: Vec<CertificateDer<'static>>,
    private_key: PrivateKeyDer<'static>,
    fingerprint_sha256: [u8; 32],
    fingerprint_hex: String,
    is_self_signed: bool,
}

impl MoqTlsIdentity {
    /// Loads a PEM certificate chain and private key from disk, validating key-pair match fail-fast.
    pub fn load_pem(
        cert_path: impl AsRef<Path>,
        key_path: impl AsRef<Path>,
    ) -> Result<Self, MoqTlsError> {
        let cert_path = cert_path.as_ref();
        let key_path = key_path.as_ref();

        let cert_chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
            .map_err(|e| MoqTlsError::CertRead {
                path: cert_path.display().to_string(),
                reason: e.to_string(),
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| MoqTlsError::CertRead {
                path: cert_path.display().to_string(),
                reason: e.to_string(),
            })?;

        if cert_chain.is_empty() {
            return Err(MoqTlsError::EmptyCertChain(cert_path.display().to_string()));
        }

        let private_key =
            PrivateKeyDer::from_pem_file(key_path).map_err(|e| MoqTlsError::KeyRead {
                path: key_path.display().to_string(),
                reason: e.to_string(),
            })?;

        Self::from_der(cert_chain, private_key, false)
    }

    /// Generates a Chrome WebTransport `serverCertificateHashes`-compatible self-signed certificate:
    /// **ECDSA P-256 (`PKCS_ECDSA_P256_SHA256`)** with **`now - 1h .. now + 13d`** validity (`<= 14d`).
    pub fn generate_self_signed(subject_alt_names: &[String]) -> Result<Self, MoqTlsError> {
        let sans: Vec<String> = if subject_alt_names.is_empty() {
            DEFAULT_SELF_SIGNED_SANS
                .iter()
                .map(|&s| s.to_owned())
                .collect()
        } else {
            subject_alt_names.to_vec()
        };

        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|e| MoqTlsError::SelfSignedGen(e.to_string()))?;

        let mut params = rcgen::CertificateParams::new(sans)
            .map_err(|e| MoqTlsError::SelfSignedGen(e.to_string()))?;

        let now = SystemTime::now();
        let not_before = now
            .checked_sub(Duration::from_secs(3600))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let not_after = now
            .checked_add(Duration::from_secs(13 * 86_400))
            .ok_or_else(|| MoqTlsError::SelfSignedGen("timestamp overflow".to_owned()))?;
        params.not_before = not_before.into();
        params.not_after = not_after.into();

        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| MoqTlsError::SelfSignedGen(e.to_string()))?;

        let cert_der: CertificateDer<'static> = cert.into();
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));

        Self::from_der(vec![cert_der], key_der, true)
    }

    /// Loads PEM files when both paths are supplied, or falls back to a 13-day ECDSA self-signed cert.
    pub fn from_pem_or_self_signed(
        cert_path: Option<&Path>,
        key_path: Option<&Path>,
    ) -> Result<Self, MoqTlsError> {
        match (cert_path, key_path) {
            (Some(cert), Some(key)) => Self::load_pem(cert, key),
            (None, None) => Self::generate_self_signed(&[]),
            _ => Err(MoqTlsError::IncompleteKeyPair),
        }
    }

    fn from_der(
        cert_chain: Vec<CertificateDer<'static>>,
        private_key: PrivateKeyDer<'static>,
        is_self_signed: bool,
    ) -> Result<Self, MoqTlsError> {
        if cert_chain.is_empty() {
            return Err(MoqTlsError::EmptyCertChain("<memory>".to_owned()));
        }

        // Fail-fast verify that the private key matches the leaf certificate's public key
        // using the explicit `ring` provider.
        let provider = default_provider();
        let signing_key = provider
            .key_provider
            .load_private_key(private_key.clone_key())?;
        let certified = CertifiedKey::new(cert_chain.clone(), signing_key);
        certified.keys_match().map_err(MoqTlsError::KeyMismatch)?;

        let fingerprint_sha256 = cert_sha256_fingerprint(cert_chain[0].as_ref());
        let fingerprint_hex = hex::encode(fingerprint_sha256);

        Ok(Self {
            cert_chain,
            private_key,
            fingerprint_sha256,
            fingerprint_hex,
            is_self_signed,
        })
    }

    /// Leaf certificate DER bytes.
    #[inline]
    pub fn leaf_cert_der(&self) -> &CertificateDer<'static> {
        &self.cert_chain[0]
    }

    /// Full certificate chain in leaf-first order.
    #[inline]
    pub fn cert_chain(&self) -> &[CertificateDer<'static>] {
        &self.cert_chain
    }

    /// Raw 32-byte SHA-256 digest of the leaf certificate DER.
    #[inline]
    pub const fn sha256_fingerprint(&self) -> &[u8; 32] {
        &self.fingerprint_sha256
    }

    /// Lowercase 64-character hex SHA-256 fingerprint served by `GET /certificate.sha256`.
    #[inline]
    pub fn sha256_fingerprint_hex(&self) -> &str {
        &self.fingerprint_hex
    }

    /// Whether this identity was auto-generated via `rcgen`.
    #[inline]
    pub const fn is_self_signed(&self) -> bool {
        self.is_self_signed
    }

    /// Builds a dual-ALPN (`["h3", "moqt-22"]`) [`quinn::ServerConfig`] backed explicitly by `ring`.
    pub fn build_quinn_server_config(&self) -> Result<quinn::ServerConfig, MoqTlsError> {
        self.build_quinn_server_config_with_alpns(&[ALPN_H3, ALPN_MOQT_22])
    }

    /// Builds a [`quinn::ServerConfig`] advertising the specified ALPN protocols in order.
    pub fn build_quinn_server_config_with_alpns(
        &self,
        alpns: &[&[u8]],
    ) -> Result<quinn::ServerConfig, MoqTlsError> {
        let provider = Arc::new(default_provider());
        let mut rustls_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(self.cert_chain.clone(), self.private_key.clone_key())?;
        rustls_cfg.alpn_protocols = alpns.iter().map(|a| a.to_vec()).collect();
        rustls_cfg.max_early_data_size = u32::MAX;

        let quic_crypto = QuicServerConfig::try_from(rustls_cfg)
            .map_err(|e| MoqTlsError::QuicCrypto(e.to_string()))?;
        let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
        server_cfg.transport_config(Arc::new(default_quic_transport_config()));
        Ok(server_cfg)
    }
}

/// Client-side certificate verifier pinning one or more leaf SHA-256 DER fingerprints
/// (matching WebTransport `serverCertificateHashes` and `moq-cli` fingerprint bootstrap).
#[derive(Debug)]
pub struct FingerprintVerifier {
    provider: Arc<CryptoProvider>,
    fingerprints: Vec<[u8; 32]>,
}

impl FingerprintVerifier {
    /// Creates a verifier trusting any leaf certificate whose SHA-256 DER digest is in `fingerprints`,
    /// while still cryptographically verifying the server's TLS 1.3 handshake signature via `ring`.
    pub fn new(fingerprints: Vec<[u8; 32]>) -> Self {
        Self::with_provider(Arc::new(default_provider()), fingerprints)
    }

    /// Creates a verifier using an explicit [`CryptoProvider`].
    pub fn with_provider(provider: Arc<CryptoProvider>, fingerprints: Vec<[u8; 32]>) -> Self {
        Self {
            provider,
            fingerprints,
        }
    }

    /// Parses a hex-encoded SHA-256 fingerprint into a single-pin [`FingerprintVerifier`].
    pub fn from_hex(fingerprint_hex: &str) -> Result<Self, MoqTlsError> {
        let fp = parse_sha256_fingerprint_hex(fingerprint_hex)?;
        Ok(Self::new(vec![fp]))
    }
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let actual = cert_sha256_fingerprint(end_entity.as_ref());
        if self.fingerprints.iter().any(|expected| expected == &actual) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a [`quinn::ClientConfig`] using a custom [`ServerCertVerifier`] (such as [`FingerprintVerifier`]).
pub fn build_quinn_client_config_with_verifier(
    verifier: Arc<dyn ServerCertVerifier>,
    alpns: &[&[u8]],
) -> Result<quinn::ClientConfig, MoqTlsError> {
    let provider = Arc::new(default_provider());
    let mut rustls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    rustls_cfg.alpn_protocols = alpns.iter().map(|a| a.to_vec()).collect();

    wrap_quinn_client_config(rustls_cfg)
}

/// Builds a [`quinn::ClientConfig`] pinned to one or more leaf SHA-256 certificate fingerprints.
pub fn build_quinn_client_config_for_fingerprints(
    fingerprints: Vec<[u8; 32]>,
    alpns: &[&[u8]],
) -> Result<quinn::ClientConfig, MoqTlsError> {
    build_quinn_client_config_with_verifier(Arc::new(FingerprintVerifier::new(fingerprints)), alpns)
}

/// Builds a [`quinn::ClientConfig`] trusting the provided [`RootCertStore`].
pub fn build_quinn_client_config_with_roots(
    roots: RootCertStore,
    alpns: &[&[u8]],
) -> Result<quinn::ClientConfig, MoqTlsError> {
    let provider = Arc::new(default_provider());
    let mut rustls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    rustls_cfg.alpn_protocols = alpns.iter().map(|a| a.to_vec()).collect();

    wrap_quinn_client_config(rustls_cfg)
}

fn wrap_quinn_client_config(
    rustls_cfg: rustls::ClientConfig,
) -> Result<quinn::ClientConfig, MoqTlsError> {
    let quic_crypto = QuicClientConfig::try_from(rustls_cfg)
        .map_err(|e| MoqTlsError::QuicCrypto(e.to_string()))?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(Arc::new(default_quic_transport_config()));
    Ok(client_cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal ASN.1 DER scan verifying the generated certificate:
    /// 1) Contains OID `1.2.840.10045.3.1.7` (`prime256v1` / `secp256r1` ECDSA P-256)
    ///    and OID `1.2.840.10045.4.3.2` (`ecdsa-with-SHA256`);
    /// 2) Has UTCTime validity span strictly `<= 14 days` (13d + 1h = 1,126,800s <= 1,209,600s)
    ///    as required by Chrome WebTransport `serverCertificateHashes`.
    #[test]
    fn self_signed_ecdsa_p256_13_day_validity_and_fingerprint() {
        let identity = MoqTlsIdentity::generate_self_signed(&[]).expect("generate self-signed");
        assert!(identity.is_self_signed());
        assert_eq!(identity.sha256_fingerprint_hex().len(), 64);

        let der = identity.leaf_cert_der().as_ref();
        assert_eq!(&cert_sha256_fingerprint(der), identity.sha256_fingerprint());
        assert_eq!(
            parse_sha256_fingerprint_hex(identity.sha256_fingerprint_hex()).unwrap(),
            *identity.sha256_fingerprint()
        );

        // OID 1.2.840.10045.3.1.7 (prime256v1): 06 08 2A 86 48 CE 3D 03 01 07
        const OID_SECP256R1: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
        // OID 1.2.840.10045.4.3.2 (ecdsa-with-SHA256): 06 08 2A 86 48 CE 3D 04 03 02
        const OID_ECDSA_SHA256: &[u8] =
            &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
        assert!(
            der.windows(OID_SECP256R1.len()).any(|w| w == OID_SECP256R1),
            "certificate must use ECDSA P-256 (secp256r1) key"
        );
        assert!(
            der.windows(OID_ECDSA_SHA256.len())
                .any(|w| w == OID_ECDSA_SHA256),
            "certificate must be signed with ecdsa-with-SHA256"
        );

        // Extract the two ASN.1 UTCTime (tag 0x17, length 13 = "YYMMDDHHMMSSZ") fields in Validity
        let mut utc_times = Vec::new();
        let mut i = 0;
        while i + 15 <= der.len() {
            if der[i] == 0x17 && der[i + 1] == 13 && der[i + 14] == b'Z' {
                if let Ok(s) = std::str::from_utf8(&der[i + 2..i + 14]) {
                    if s.bytes().all(|b| b.is_ascii_digit()) {
                        utc_times.push(parse_utctime_epoch_secs(s));
                        i += 15;
                        continue;
                    }
                }
            }
            i += 1;
        }
        assert_eq!(
            utc_times.len(),
            2,
            "expected notBefore and notAfter UTCTime"
        );
        let span_secs = utc_times[1] - utc_times[0];
        // 13 days + 1 hour = 1,126,800 seconds (allow +-5s rounding); must be <= 14 days (1,209,600s)
        assert!(
            (13 * 86_400..=13 * 86_400 + 3610).contains(&span_secs),
            "unexpected validity span {span_secs}s"
        );
        assert!(
            span_secs <= 14 * 86_400,
            "Chrome WebTransport requires validity <= 14 days"
        );

        // Verify FingerprintVerifier accepts matching leaf cert and rejects non-matching cert
        let verifier = FingerprintVerifier::from_hex(identity.sha256_fingerprint_hex()).unwrap();
        let sn = ServerName::try_from("localhost").unwrap();
        assert!(verifier
            .verify_server_cert(identity.leaf_cert_der(), &[], &sn, &[], UnixTime::now())
            .is_ok());

        let other = MoqTlsIdentity::generate_self_signed(&[]).unwrap();
        assert!(verifier
            .verify_server_cert(other.leaf_cert_der(), &[], &sn, &[], UnixTime::now())
            .is_err());

        // Building quinn ServerConfig & ClientConfig succeeds without global CryptoProvider installed
        let _srv_cfg = identity.build_quinn_server_config().expect("server config");
        let _cli_cfg = build_quinn_client_config_for_fingerprints(
            vec![*identity.sha256_fingerprint()],
            &[ALPN_H3],
        )
        .expect("client config");
    }

    #[test]
    fn parse_fingerprint_colon_and_error_cases() {
        let raw = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let colon = "01:23:45:67:89:AB:CD:EF:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef";
        assert_eq!(
            parse_sha256_fingerprint_hex(raw).unwrap(),
            parse_sha256_fingerprint_hex(colon).unwrap()
        );
        assert!(parse_sha256_fingerprint_hex("abcd").is_err());
        assert!(parse_sha256_fingerprint_hex("zzzz").is_err());
        assert!(matches!(
            MoqTlsIdentity::from_pem_or_self_signed(Some(Path::new("/tmp/a.pem")), None),
            Err(MoqTlsError::IncompleteKeyPair)
        ));
    }

    fn parse_utctime_epoch_secs(s: &str) -> i64 {
        let yy: i32 = s[0..2].parse().unwrap();
        let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
        let month: u32 = s[2..4].parse().unwrap();
        let day: u32 = s[4..6].parse().unwrap();
        let hour: i64 = s[6..8].parse().unwrap();
        let min: i64 = s[8..10].parse().unwrap();
        let sec: i64 = s[10..12].parse().unwrap();
        days_from_civil(year, month, day) * 86_400 + hour * 3600 + min * 60 + sec
    }

    // Howard Hinnant's civil-from-days / days-from-civil algorithm
    fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
        let y = i64::from(y) - i64::from(m <= 2);
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = (y - era * 400) as u64;
        let mp = if m > 2 {
            u64::from(m) - 3
        } else {
            u64::from(m) + 9
        };
        let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + (doe as i64) - 719_468
    }

    #[test]
    fn load_pem_valid_and_key_mismatch_fail_fast() {
        let cert_a = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert_b = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();

        let dir = std::env::temp_dir().join(format!("xmoq_tls_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_a_path = dir.join("cert_a.pem");
        let key_a_path = dir.join("key_a.pem");
        let key_b_path = dir.join("key_b.pem");

        std::fs::write(&cert_a_path, cert_a.cert.pem()).unwrap();
        std::fs::write(&key_a_path, cert_a.key_pair.serialize_pem()).unwrap();
        std::fs::write(&key_b_path, cert_b.key_pair.serialize_pem()).unwrap();

        let loaded =
            MoqTlsIdentity::load_pem(&cert_a_path, &key_a_path).expect("load matching PEM");
        assert!(!loaded.is_self_signed());
        assert_eq!(
            loaded.sha256_fingerprint(),
            &cert_sha256_fingerprint(cert_a.cert.der().as_ref())
        );

        let mismatch = MoqTlsIdentity::load_pem(&cert_a_path, &key_b_path);
        assert!(matches!(mismatch, Err(MoqTlsError::KeyMismatch(_))));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
