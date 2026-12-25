use std::collections::HashMap;
use std::io::Error;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use commonlib::auth::Auth;
use parking_lot::Mutex;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;
use xiu_core::hub::Hub;

use crate::session::{handle_http_connection, SessionRegistry};
use crate::{SharedWebRtcContext, WebRtcServerConfig};

pub struct WebRTCServer {
    config: Option<WebRtcServerConfig>,
    raw_address: Option<String>,
    hub: Arc<Hub>,
    auth: Option<Auth>,
}

impl WebRTCServer {
    pub fn new(address: String, hub: Arc<Hub>, auth: Option<Auth>) -> Self {
        Self {
            config: None,
            raw_address: Some(address),
            hub,
            auth,
        }
    }

    pub fn with_config(config: WebRtcServerConfig, hub: Arc<Hub>, auth: Option<Auth>) -> Self {
        Self {
            config: Some(config),
            raw_address: None,
            hub,
            auth,
        }
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        let cfg = match &self.config {
            Some(c) => c.clone(),
            None => {
                let addr_str = self.raw_address.as_deref().unwrap_or("0.0.0.0:8900");
                let addr: SocketAddr = addr_str
                    .parse()
                    .map_err(|e| Error::new(std::io::ErrorKind::InvalidInput, e))?;
                WebRtcServerConfig::single_port(addr)
            }
        };
        let listener = TcpListener::bind(cfg.tcp_addr).await?;
        let udp_socket = UdpSocket::bind(cfg.udp_addr).await?;
        let (_tx, rx) = watch::channel(false);
        Self::serve(
            listener,
            udp_socket,
            cfg.public_ips,
            Arc::clone(&self.hub),
            self.auth.clone(),
            rx,
        )
        .await
    }

    /// Serves WHIP/WHEP HTTP signaling + built-in Web UI over a pre-bound `TcpListener` while
    /// multiplexing all WebRTC STUN/DTLS/SRTP sessions over a single pre-bound `UdpSocket`.
    pub async fn serve(
        listener: TcpListener,
        udp_socket: UdpSocket,
        public_ips: Vec<IpAddr>,
        hub: Arc<Hub>,
        auth: Option<Auth>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), Error> {
        let tcp_local = listener.local_addr()?;
        let udp_local = udp_socket.local_addr()?;
        let ctx = SharedWebRtcContext::new(Arc::new(udp_socket), public_ips)?;

        tracing::info!(
            "WebRTC server listening on http://{} (single UDP media port: {}, UI: /<app>/<stream>[/publish], signaling: /whip, /whep)",
            tcp_local,
            udp_local
        );

        let sessions: SessionRegistry = Arc::new(Mutex::new(HashMap::new()));

        loop {
            let (tcp_stream, remote_addr) = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                res = listener.accept() => res?,
            };
            let hub = Arc::clone(&hub);
            let ctx = Arc::clone(&ctx);
            let sessions = Arc::clone(&sessions);
            let auth = auth.clone();
            tokio::spawn(async move {
                if let Err(err) =
                    handle_http_connection(tcp_stream, remote_addr, hub, ctx, sessions, auth).await
                {
                    tracing::debug!("webrtc http session ({remote_addr}) closed: {err}");
                }
            });
        }

        let remaining: Vec<_> = sessions.lock().drain().map(|(_, h)| h).collect();
        for handle in remaining {
            handle.close().await;
        }
        ctx.mux().close();
        Ok(())
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}
