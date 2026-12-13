//! `MoqServer`: drives a pre-bound dual-ALPN (`h3` + `moqt-22`) `quinn::Endpoint` alongside
//! an optional same-port TCP HTTP helper serving `GET /certificate.sha256` with CORS.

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
    config::MoqServerConfig,
    session::{wait_shutdown, MoqSession},
    tls::{MoqTlsError, MoqTlsIdentity},
    transport::MoqTransportSession,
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

#[derive(Clone)]
struct HttpHelperState {
    fingerprint_hex: Arc<str>,
}

/// Pre-bound Media over QUIC (`moqt-22` + WebTransport `h3`) server instance.
pub struct MoqServer {
    config: MoqServerConfig,
    hub: Arc<Hub>,
    auth: Option<Auth>,
    tls_identity: Arc<MoqTlsIdentity>,
    endpoint: quinn::Endpoint,
    udp_local_addr: SocketAddr,
    http_listener: Option<TcpListener>,
    http_local_addr: Option<SocketAddr>,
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
                    std::net::TcpListener::bind(SocketAddr::new(bind_addr.ip(), 0))?
                }
                Err(e) => return Err(MoqServerError::Io(e)),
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
            endpoint,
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

    /// Drives the QUIC `Endpoint` accept loop and optional TCP `/certificate.sha256` HTTP server
    /// until `shutdown_rx` signals `true`.
    pub async fn serve_with_shutdown(
        self,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), MoqServerError> {
        let Self {
            config,
            hub,
            auth,
            tls_identity,
            endpoint,
            udp_local_addr,
            http_listener,
            http_local_addr,
        } = self;

        log::info!(
            "MoQ server listening on UDP {udp_local_addr} (ALPN: h3, moqt-22; self_signed={}, sha256={})",
            tls_identity.is_self_signed(),
            tls_identity.sha256_fingerprint_hex()
        );

        let http_task = if let Some(tcp_listener) = http_listener {
            if let Some(addr) = http_local_addr {
                log::info!("MoQ HTTP helper listening on http://{addr}/certificate.sha256");
            }
            let app = build_http_helper_router(tls_identity.sha256_fingerprint_hex());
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

/// Builds the lightweight Axum router exposing `GET /certificate.sha256` with permissive CORS.
pub fn build_http_helper_router(fingerprint_hex: &str) -> Router {
    let state = HttpHelperState {
        fingerprint_hex: Arc::from(fingerprint_hex),
    };
    Router::new()
        .route(
            "/certificate.sha256",
            get(handle_certificate_sha256).options(handle_certificate_options),
        )
        .with_state(state)
}

async fn handle_certificate_sha256(State(state): State<HttpHelperState>) -> impl IntoResponse {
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
