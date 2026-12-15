use std::collections::HashMap;
use std::io::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use commonlib::auth::Auth;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::sync::watch;
use xiu_core::hub::Hub;

use crate::install_default_crypto_provider;
use crate::session::{handle_http_connection, SessionRegistry};

pub struct WebRTCServer {
    address: String,
    hub: Arc<Hub>,
    auth: Option<Auth>,
}

impl WebRTCServer {
    pub fn new(address: String, hub: Arc<Hub>, auth: Option<Auth>) -> Self {
        install_default_crypto_provider();
        Self { address, hub, auth }
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        install_default_crypto_provider();
        let socket_addr: SocketAddr = self
            .address
            .parse()
            .map_err(|e| Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let listener = TcpListener::bind(socket_addr).await?;
        let (_tx, rx) = watch::channel(false);
        Self::serve_listener(listener, Arc::clone(&self.hub), self.auth.clone(), rx).await
    }

    pub async fn serve_listener(
        listener: TcpListener,
        hub: Arc<Hub>,
        auth: Option<Auth>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), Error> {
        install_default_crypto_provider();
        log::info!(
            "WebRTC server listening on http://{} (UI: /<app>/<stream>[/publish], signaling: /whip, /whep)",
            listener.local_addr()?
        );
        let sessions: SessionRegistry = Arc::new(Mutex::new(HashMap::new()));

        loop {
            let (tcp_stream, remote_addr) = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                res = listener.accept() => res?,
            };
            let hub = Arc::clone(&hub);
            let sessions = Arc::clone(&sessions);
            let auth = auth.clone();
            tokio::spawn(async move {
                if let Err(err) =
                    handle_http_connection(tcp_stream, remote_addr, hub, sessions, auth).await
                {
                    log::debug!("webrtc http session ({remote_addr}) closed: {err}");
                }
            });
        }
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
