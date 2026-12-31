use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use commonlib::auth::{Auth, AuthType};
use hls::remuxer::HlsManager;
use hls::server as hls_server;
use httpflv::server as httpflv_server;
use rtmp::relay::{pull_client::PullClient, push_client::PushClient};
use rtmp::rtmp::RtmpServer;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use xiu_core::hub::Hub;
use xmoq::server::MoqServer;
use xrtsp::relay::pull_client_manager::RtspPullClientManager;
use xrtsp::rtsp::RtspServer;
use xsrt::srt::SrtServer;
use xwebrtc::webrtc::WebRTCServer;

use crate::api::{self, ApiState};
use crate::config::{AuthConfig, AuthSecretConfig, Config, HlsConfig};

pub struct Service {
    cfg: Config,
    hub: Option<Arc<Hub>>,
    rtsp_pulls: Option<Arc<RtspPullClientManager>>,
    shutdown_tx: Option<watch::Sender<bool>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Service {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            hub: None,
            rtsp_pulls: None,
            shutdown_tx: None,
            tasks: Vec::new(),
        }
    }

    fn gen_auth(auth_config: &Option<AuthConfig>, secret: &AuthSecretConfig) -> Option<Auth> {
        let cfg = auth_config.as_ref()?;
        let auth_type = match (cfg.push_enabled.unwrap_or(false), cfg.pull_enabled) {
            (true, true) => AuthType::Both,
            (true, false) => AuthType::Push,
            (false, true) => AuthType::Pull,
            (false, false) => AuthType::None,
        };
        Some(Auth::new(
            secret.key.clone(),
            secret.password.clone(),
            secret.push_password.clone(),
            cfg.algorithm.clone(),
            auth_type,
        ))
    }

    /// Pre-binds all configured TCP/UDP listeners synchronously before spawning workers (Fail-fast).
    pub async fn run(&mut self) -> Result<()> {
        self.cfg.validate()?;

        let merged_write_ms = std::env::var("XIU_MERGED_WRITE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(self.cfg.runtime.merged_write_ms);
        let gop_cache = std::env::var("XIU_GOP_CACHE")
            .ok()
            .and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
                "0" | "false" | "off" | "no" => Some(false),
                "1" | "true" | "on" | "yes" => Some(true),
                _ => None,
            })
            .unwrap_or(self.cfg.runtime.gop_cache);
        xiu_core::ring::configure_merged_write_window(Duration::from_millis(merged_write_ms));
        xiu_core::ring::configure_gop_cache(gop_cache);

        let hub = match &self.cfg.webhooks {
            Some(w) if w.enabled => Hub::with_webhooks(w.to_hub_config()),
            _ => Hub::new(),
        };

        // Phase 1: Fail-fast synchronous TLS initialization & port pre-binding
        let rtmp_listener = match &self.cfg.rtmp {
            Some(c) if c.enabled => {
                Some(TcpListener::bind(c.socket_addr()).await.with_context(|| {
                    format!("failed to bind RTMP listener on {}", c.socket_addr())
                })?)
            }
            _ => None,
        };
        let rtsp_listener = match &self.cfg.rtsp {
            Some(c) if c.enabled => {
                Some(TcpListener::bind(c.socket_addr()).await.with_context(|| {
                    format!("failed to bind RTSP listener on {}", c.socket_addr())
                })?)
            }
            _ => None,
        };
        let webrtc_bound = match &self.cfg.webrtc {
            Some(c) if c.enabled => {
                let listener = TcpListener::bind(c.socket_addr()).await.with_context(|| {
                    format!("failed to bind WebRTC TCP listener on {}", c.socket_addr())
                })?;
                let udp_socket = UdpSocket::bind(c.udp_socket_addr())
                    .await
                    .with_context(|| {
                        format!(
                            "failed to bind WebRTC UDP media listener on {}",
                            c.udp_socket_addr()
                        )
                    })?;
                Some((listener, udp_socket))
            }
            _ => None,
        };
        let srt_socket = match &self.cfg.srt {
            Some(c) if c.enabled => {
                Some(UdpSocket::bind(c.socket_addr()).await.with_context(|| {
                    format!("failed to bind SRT UDP listener on {}", c.socket_addr())
                })?)
            }
            _ => None,
        };
        let moq_server = match &self.cfg.moq {
            Some(c) if c.enabled => {
                let auth = Self::gen_auth(&c.auth, &self.cfg.auth);
                Some(
                    MoqServer::bind_sync(c.to_protocol_config(), Arc::clone(&hub), auth)
                        .with_context(|| {
                            format!("failed to initialize MoQ server on {}", c.socket_addr())
                        })?,
                )
            }
            _ => None,
        };
        let httpflv_listener = match &self.cfg.httpflv {
            Some(c) if c.enabled => {
                Some(TcpListener::bind(c.socket_addr()).await.with_context(|| {
                    format!("failed to bind HTTP-FLV listener on {}", c.socket_addr())
                })?)
            }
            _ => None,
        };
        let hls_bound = match &self.cfg.hls {
            Some(c) if c.enabled => {
                let tls_acceptor = match (
                    c.tls_cert.as_deref().map(str::trim),
                    c.tls_key.as_deref().map(str::trim),
                ) {
                    (Some(cert), Some(key)) => Some(
                        hls_server::build_tls_acceptor(cert, key)
                            .map_err(|e| anyhow::anyhow!("failed to initialize HLS TLS: {e}"))?,
                    ),
                    _ => None,
                };
                let listener = TcpListener::bind(c.socket_addr()).await.with_context(|| {
                    format!("failed to bind HLS listener on {}", c.socket_addr())
                })?;
                Some((listener, tls_acceptor))
            }
            _ => None,
        };
        let api_listener = match &self.cfg.api {
            Some(c) if c.enabled => {
                if !c.bind.is_loopback() && c.token.as_deref().unwrap_or("").is_empty() {
                    tracing::warn!(
                        "management API is bound to non-loopback address {} without a bearer token!",
                        c.socket_addr()
                    );
                }
                Some(TcpListener::bind(c.socket_addr()).await.with_context(|| {
                    format!("failed to bind API listener on {}", c.socket_addr())
                })?)
            }
            _ => None,
        };

        // Phase 2: Construct protocol managers & spawn tasks
        let rtsp_pulls = RtspPullClientManager::new(Arc::clone(&hub));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        if let (Some(listener), Some(c)) = (httpflv_listener, &self.cfg.httpflv) {
            let hub_flv = Arc::clone(&hub);
            let auth = Self::gen_auth(&c.auth, &self.cfg.auth);
            let legacy_hevc = c.legacy_hevc;
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) = httpflv_server::serve_listener_with_options(
                    listener,
                    hub_flv,
                    auth,
                    legacy_hevc,
                    rx,
                )
                .await
                {
                    tracing::error!("httpflv server error: {err}");
                }
            }));
        }

        if let (Some((listener, tls_acceptor)), Some(c)) = (hls_bound, &self.cfg.hls) {
            let s3_client = Self::build_s3_client(c).await;
            let manager = HlsManager::new(Arc::clone(&hub), c.remuxer_config(), s3_client);
            let auth = Self::gen_auth(&c.auth, &self.cfg.auth);
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) =
                    hls_server::serve_listener_with_tls(listener, manager, auth, tls_acceptor, rx)
                        .await
                {
                    tracing::error!("hls server error: {err}");
                }
            }));
        }

        if let (Some(listener), Some(c)) = (rtmp_listener, &self.cfg.rtmp) {
            for push_ep in &c.push {
                if !push_ep.enabled {
                    continue;
                }
                let address = format!("{}:{}", push_ep.address, push_ep.port);
                let mut push_client = PushClient::new(address, Arc::clone(&hub));
                let mut rx = shutdown_rx.clone();
                self.tasks.push(tokio::spawn(async move {
                    tokio::select! {
                        res = push_client.run() => {
                            if let Err(err) = res {
                                tracing::error!("rtmp push client error: {err}");
                            }
                        }
                        _ = wait_shutdown(&mut rx) => {}
                    }
                }));
            }

            if let Some(pull_ep) = &c.pull {
                if pull_ep.enabled {
                    let address = format!("{}:{}", pull_ep.address, pull_ep.port);
                    tracing::info!("start rtmp pull client from address: {address}");
                    let (pull_tx, pull_rx) = mpsc::channel(64);
                    hub.set_pull_trigger(pull_tx);
                    let mut pull_client = PullClient::new(address, Arc::clone(&hub), pull_rx);
                    let mut rx = shutdown_rx.clone();
                    self.tasks.push(tokio::spawn(async move {
                        tokio::select! {
                            res = pull_client.run() => {
                                if let Err(err) = res {
                                    tracing::error!("rtmp pull client error: {err}");
                                }
                            }
                            _ = wait_shutdown(&mut rx) => {}
                        }
                    }));
                }
            }

            let hub_rtmp = Arc::clone(&hub);
            let initial_gops = c.initial_gops;
            let ring_cap = Some(c.ring_capacity);
            let auth = Self::gen_auth(&c.auth, &self.cfg.auth);
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) =
                    RtmpServer::serve_listener(listener, hub_rtmp, initial_gops, ring_cap, auth, rx)
                        .await
                {
                    tracing::error!("rtmp server error: {err}");
                }
            }));
        }

        if let (Some(listener), Some(c)) = (rtsp_listener, &self.cfg.rtsp) {
            let hub_rtsp = Arc::clone(&hub);
            let auth = Self::gen_auth(&c.auth, &self.cfg.auth);
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) =
                    RtspServer::serve_listener_with_shutdown(listener, hub_rtsp, auth, rx).await
                {
                    tracing::error!("rtsp server error: {err}");
                }
            }));
        }

        if let (Some((listener, udp_socket)), Some(c)) = (webrtc_bound, &self.cfg.webrtc) {
            let hub_rtc = Arc::clone(&hub);
            let public_ips = c.public_ips.clone();
            let auth = Self::gen_auth(&c.auth, &self.cfg.auth);
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) =
                    WebRTCServer::serve(listener, udp_socket, public_ips, hub_rtc, auth, rx).await
                {
                    tracing::error!("webrtc server error: {err}");
                }
            }));
        }

        if let (Some(socket), Some(c)) = (srt_socket, &self.cfg.srt) {
            let hub_srt = Arc::clone(&hub);
            let srt_cfg = c.to_protocol_config();
            let auth = Self::gen_auth(&c.auth, &self.cfg.auth);
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) = SrtServer::serve_socket(socket, srt_cfg, hub_srt, auth, rx).await
                {
                    tracing::error!("srt server error: {err}");
                }
            }));
        }

        if let Some(server) = moq_server {
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) = server.serve_with_shutdown(rx).await {
                    tracing::error!("moq server error: {err}");
                }
            }));
        }

        if let (Some(listener), Some(c)) = (api_listener, &self.cfg.api) {
            let token = c
                .token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(Arc::from);
            let state = ApiState {
                hub: Arc::clone(&hub),
                rtsp_pulls: Arc::clone(&rtsp_pulls),
                token,
            };
            let rx = shutdown_rx.clone();
            self.tasks.push(tokio::spawn(async move {
                if let Err(err) = api::serve_listener(listener, state, rx).await {
                    tracing::error!("management api server error: {err}");
                }
            }));
        }

        self.hub = Some(hub);
        self.rtsp_pulls = Some(rtsp_pulls);
        self.shutdown_tx = Some(shutdown_tx);
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        tracing::info!("shutting down xiu services gracefully...");
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(pulls) = self.rtsp_pulls.take() {
            pulls.stop_all();
        }
        if let Some(hub) = self.hub.take() {
            hub.shutdown();
        }
        let handles = std::mem::take(&mut self.tasks);
        let _ = tokio::time::timeout(Duration::from_secs(2), async move {
            for handle in handles {
                let _ = handle.await;
            }
        })
        .await;
    }

    async fn build_s3_client(hls_cfg: &HlsConfig) -> Option<aws_sdk_s3::Client> {
        let s3_config = hls_cfg.s3.as_ref().filter(|s| s.enabled)?;
        let mut builder = aws_config::from_env();
        if let Some(access_key) = &s3_config.access_key {
            let credentials = aws_credential_types::Credentials::new(
                access_key.clone(),
                s3_config.secret_key.clone().unwrap_or_default(),
                None,
                None,
                "hls_s3_client",
            );
            builder = builder.credentials_provider(credentials);
        }
        builder = builder.region(aws_sdk_s3::config::Region::new(s3_config.region.clone()));
        if let Some(endpoint) = &s3_config.endpoint {
            builder = builder.endpoint_url(endpoint.clone());
        }
        let sdk_cfg = builder.load().await;
        Some(aws_sdk_s3::Client::new(&sdk_cfg))
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}
