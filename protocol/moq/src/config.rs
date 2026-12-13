//! Configuration model for the `xmoq` Media over QUIC server (`[moq]`).

use std::{
    net::{AddrParseError, SocketAddr},
    path::Path,
};

use serde::{Deserialize, Serialize};
use xiu_core::ring::DEFAULT_RING_CAPACITY;

use crate::tls::{MoqTlsError, MoqTlsIdentity};

/// Default UDP (QUIC `h3` + `moqt-22`) and optional TCP (`/certificate.sha256` + Web UI) port.
pub const DEFAULT_MOQ_PORT: u16 = 4443;

/// Default number of cached recent GOPs replayed to newly joining video subscribers.
pub const DEFAULT_INITIAL_GOPS: usize = 1;

fn default_bind() -> String {
    "0.0.0.0".to_owned()
}

const fn default_port() -> u16 {
    DEFAULT_MOQ_PORT
}

const fn default_web_ui() -> bool {
    true
}

const fn default_initial_gops() -> usize {
    DEFAULT_INITIAL_GOPS
}

const fn default_ring_capacity() -> usize {
    DEFAULT_RING_CAPACITY
}

/// Server configuration for `protocol/moq` (`[moq]` TOML section).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MoqServerConfig {
    #[serde(default)]
    pub enabled: bool,

    #[serde(default = "default_bind")]
    pub bind: String,

    #[serde(default = "default_port")]
    pub port: u16,

    /// Enables the same-port lightweight TCP HTTP helper serving `GET /certificate.sha256`
    /// (with CORS `Access-Control-Allow-Origin: *`) and the built-in WebCodecs pages.
    #[serde(default = "default_web_ui")]
    pub web_ui: bool,

    /// Number of recent cached GOPs sent immediately to new video subscribers (`>= 1`).
    #[serde(default = "default_initial_gops")]
    pub initial_gops: usize,

    /// `GopRingBuffer` slot capacity allocated for MoQ-ingested streams.
    #[serde(default = "default_ring_capacity")]
    pub ring_capacity: usize,

    /// Optional PEM certificate chain path; when omitted together with `tls_key`,
    /// an ephemeral 13-day ECDSA P-256 self-signed certificate is generated automatically.
    #[serde(default)]
    pub tls_cert: Option<String>,

    /// Optional PEM private key path paired with `tls_cert`.
    #[serde(default)]
    pub tls_key: Option<String>,
}

impl Default for MoqServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_bind(),
            port: default_port(),
            web_ui: default_web_ui(),
            initial_gops: default_initial_gops(),
            ring_capacity: default_ring_capacity(),
            tls_cert: None,
            tls_key: None,
        }
    }
}

impl MoqServerConfig {
    /// Parses `<bind>:<port>` into a [`SocketAddr`].
    pub fn socket_addr(&self) -> Result<SocketAddr, AddrParseError> {
        format!("{}:{}", self.bind, self.port).parse()
    }

    /// Validates static configuration invariants (e.g. `tls_cert` and `tls_key` must be paired).
    pub fn validate(&self) -> Result<(), MoqTlsError> {
        let cert = self.tls_cert.as_deref().filter(|s| !s.trim().is_empty());
        let key = self.tls_key.as_deref().filter(|s| !s.trim().is_empty());
        if cert.is_some() != key.is_some() {
            return Err(MoqTlsError::IncompleteKeyPair);
        }
        Ok(())
    }

    /// Loads the configured PEM identity or auto-generates a 13-day ECDSA P-256 self-signed identity.
    pub fn load_tls_identity(&self) -> Result<MoqTlsIdentity, MoqTlsError> {
        let cert = self
            .tls_cert
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Path::new);
        let key = self
            .tls_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Path::new);
        MoqTlsIdentity::from_pem_or_self_signed(cert, key)
    }
}
