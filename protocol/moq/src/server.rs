//! `MoqServer`: drives a pre-bound dual-ALPN (`h3` + `moqt-22`) `quinn::Endpoint` alongside
//! an optional same-port TCP HTTP helper serving `GET /certificate.sha256` and built-in
//! WebTransport + WebCodecs player/publisher pages.

use std::{
    io,
    net::{AddrParseError, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use commonlib::auth::Auth;
use tokio::{net::TcpListener, sync::watch, task::JoinSet};
use xiu_core::hub::Hub;

use crate::{
    config::{MoqServerConfig, DEFAULT_MOQ_PORT},
    session::{wait_shutdown, MoqSession},
    tls::{MoqTlsError, MoqTlsIdentity},
    transport::MoqTransportSession,
    web_ui::{handle_publish_page, handle_watch_page, WebUiState},
};

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Errors emitted while initializing or running [`MoqServer`].
#[derive(Debug, thiserror::Error)]
pub enum MoqServerError {
    #[error("invalid MoQ bind address: {0}")]
    InvalidBindAddr(#[from] AddrParseError),

    #[error("MoQ TLS error: {0}")]
    Tls(#[from] MoqTlsError),

    #[error("MoQ socket I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Pre-bound Media over QUIC (`moqt-22` + WebTransport `h3`) server instance.
pub struct MoqServer {
    config: MoqServerConfig,
    hub: Arc<Hub>,
    auth: Option<Auth>,
    tls_identity: Arc<MoqTlsIdentity>,
    endpoint: Option<quinn::Endpoint>,
    udp_local_addr: SocketAddr,
    http_listener: Option<TcpListener>,
    http_local_addr: Option<SocketAddr>,
}

impl Drop for MoqServer {
    fn drop(&mut self) {
        if let Some(ep) = self.endpoint.take() {
            ep.close(0u32.into(), b"server dropped");
        }
    }
}

impl MoqServer {
    /// Synchronously loads/generates TLS credentials and pre-binds UDP (QUIC) and optional TCP
    /// (`/certificate.sha256`) listeners for fail-fast Phase 1 startup.
    ///
    /// Must be invoked inside a Tokio runtime context.
    pub fn bind_sync(
        config: MoqServerConfig,
        hub: Arc<Hub>,
        auth: Option<Auth>,
    ) -> Result<Self, MoqServerError> {
        config.validate()?;
        let bind_addr = config.socket_addr()?;
        let tls_identity = Arc::new(config.load_tls_identity()?);
        let quinn_server_cfg = tls_identity.build_quinn_server_config()?;

        let endpoint = quinn::Endpoint::server(quinn_server_cfg, bind_addr)?;
        let udp_local_addr = endpoint.local_addr()?;

        let (http_listener, http_local_addr) = if config.web_ui {
            let desired_tcp = SocketAddr::new(bind_addr.ip(), udp_local_addr.port());
            let std_tcp = match std::net::TcpListener::bind(desired_tcp) {
                Ok(l) => l,
                Err(e) if config.port == 0 && e.kind() == io::ErrorKind::AddrInUse => {
                    match std::net::TcpListener::bind(SocketAddr::new(bind_addr.ip(), 0)) {
                        Ok(l) => l,
                        Err(e2) => {
                            endpoint.close(0u32.into(), b"tcp bind failed");
                            return Err(MoqServerError::Io(e2));
                        }
                    }
                }
                Err(e) => {
                    endpoint.close(0u32.into(), b"tcp bind failed");
                    return Err(MoqServerError::Io(e));
                }
            };
            std_tcp.set_nonblocking(true)?;
            let tcp_addr = std_tcp.local_addr()?;
            let tokio_tcp = TcpListener::from_std(std_tcp)?;
            (Some(tokio_tcp), Some(tcp_addr))
        } else {
            (None, None)
        };

        Ok(Self {
            config,
            hub,
            auth,
            tls_identity,
            endpoint: Some(endpoint),
            udp_local_addr,
            http_listener,
            http_local_addr,
        })
    }

    /// Async convenience wrapper around [`Self::bind_sync`].
    pub async fn bind(
        config: MoqServerConfig,
        hub: Arc<Hub>,
        auth: Option<Auth>,
    ) -> Result<Self, MoqServerError> {
        Self::bind_sync(config, hub, auth)
    }

    /// Local UDP [`SocketAddr`] of the QUIC endpoint.
    #[inline]
    pub const fn local_addr(&self) -> SocketAddr {
        self.udp_local_addr
    }

    /// Local TCP [`SocketAddr`] of the HTTP helper listener when `web_ui = true`.
    #[inline]
    pub const fn http_local_addr(&self) -> Option<SocketAddr> {
        self.http_local_addr
    }

    /// Loaded or auto-generated server TLS identity.
    #[inline]
    pub fn tls_identity(&self) -> &MoqTlsIdentity {
        &self.tls_identity
    }

    /// Lowercase 64-character SHA-256 hex fingerprint of the leaf certificate DER.
    #[inline]
    pub fn sha256_fingerprint_hex(&self) -> &str {
        self.tls_identity.sha256_fingerprint_hex()
    }

    /// Runs the server until process termination (without external shutdown channel).
    pub async fn run(self) -> Result<(), MoqServerError> {
        let (_tx, rx) = watch::channel(false);
        self.serve_with_shutdown(rx).await
    }

    /// Drives the QUIC `Endpoint` accept loop and optional TCP `/certificate.sha256` + WebCodecs UI
    /// HTTP server until `shutdown_rx` signals `true`.
    pub async fn serve_with_shutdown(
        mut self,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), MoqServerError> {
        let config = self.config.clone();
        let hub = Arc::clone(&self.hub);
        let auth = self.auth.clone();
        let tls_identity = Arc::clone(&self.tls_identity);
        let endpoint = self
            .endpoint
            .take()
            .expect("MoqServer endpoint initialized");
        let udp_local_addr = self.udp_local_addr;
        let http_listener = self.http_listener.take();
        let http_local_addr = self.http_local_addr;

        log::info!(
            "MoQ server listening on UDP {udp_local_addr} (ALPN: h3, moqt-22; self_signed={}, sha256={})",
            tls_identity.is_self_signed(),
            tls_identity.sha256_fingerprint_hex()
        );

        let http_task = if let Some(tcp_listener) = http_listener {
            if let Some(addr) = http_local_addr {
                log::info!(
                    "MoQ HTTP helper & WebCodecs UI listening on http://{addr} (/certificate.sha256, /<app>/<stream>[/publish])"
                );
            }
            let app = build_web_ui_router(
                tls_identity.sha256_fingerprint_hex(),
                udp_local_addr.port(),
                tls_identity.is_self_signed(),
            );
            let mut http_shutdown = shutdown_rx.clone();
            Some(tokio::spawn(async move {
                let _ = axum::serve(tcp_listener, app)
                    .with_graceful_shutdown(async move {
                        wait_shutdown(&mut http_shutdown).await;
                    })
                    .await;
            }))
        } else {
            None
        };

        let mut sessions: JoinSet<()> = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown_rx) => {
                    break;
                }
                incoming_opt = endpoint.accept() => {
                    let Some(incoming) = incoming_opt else {
                        break;
                    };
                    let session_cfg = config.clone();
                    let session_hub = Arc::clone(&hub);
                    let session_auth = auth.clone();
                    let session_shutdown = shutdown_rx.clone();

                    sessions.spawn(async move {
                        match MoqTransportSession::accept_incoming(incoming).await {
                            Ok(transport) => {
                                let peer = transport.remote_address();
                                let mode = transport.mode();
                                if let Err(err) = MoqSession::run(
                                    transport,
                                    session_cfg,
                                    session_hub,
                                    session_auth,
                                    session_shutdown,
                                )
                                .await
                                {
                                    log::debug!("MoQ session {peer} ({mode:?}) ended: {err}");
                                }
                            }
                            Err(err) => {
                                log::debug!("MoQ incoming handshake failed: {err}");
                            }
                        }
                    });
                }
                Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
            }
        }

        let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while sessions.join_next().await.is_some() {}
            endpoint.wait_idle().await;
        })
        .await;
        sessions.abort_all();
        endpoint.close(0u32.into(), b"server shutdown");

        if let Some(h) = http_task {
            let _ = tokio::time::timeout(Duration::from_millis(500), h).await;
        }

        Ok(())
    }
}

/// Builds the lightweight Axum router exposing `GET /certificate.sha256` (with permissive CORS),
/// `GET /{app}/{stream}` (WebCodecs player), and `GET /{app}/{stream}/publish` (WebCodecs publisher).
pub fn build_web_ui_router(fingerprint_hex: &str, quic_port: u16, is_self_signed: bool) -> Router {
    let state = WebUiState {
        fingerprint_hex: Arc::from(fingerprint_hex),
        quic_port,
        is_self_signed,
    };
    Router::new()
        .route(
            "/certificate.sha256",
            get(handle_certificate_sha256).options(handle_certificate_options),
        )
        .route("/{app}/{stream}", get(handle_watch_page))
        .route("/{app}/{stream}/publish", get(handle_publish_page))
        .with_state(state)
}

/// Convenience wrapper building the HTTP helper & Web UI router with default port metadata.
pub fn build_http_helper_router(fingerprint_hex: &str) -> Router {
    build_web_ui_router(fingerprint_hex, DEFAULT_MOQ_PORT, true)
}

async fn handle_certificate_sha256(State(state): State<WebUiState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, OPTIONS"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        state.fingerprint_hex.to_string(),
    )
}

async fn handle_certificate_options() -> impl IntoResponse {
    (
        StatusCode::NO_CONTENT,
        [
            (
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, OPTIONS"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
    )
}
