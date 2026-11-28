use std::collections::HashMap;
use std::io::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use commonlib::auth::Auth;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use xiu_core::hub::Hub;

use crate::install_default_crypto_provider;
use crate::session::{handle_http_connection, SessionRegistry};

pub struct WebRTCServer {
    address: String,
    hub: Arc<Hub>,
    sessions: SessionRegistry,
    auth: Option<Auth>,
}

impl WebRTCServer {
    pub fn new(address: String, hub: Arc<Hub>, auth: Option<Auth>) -> Self {
        install_default_crypto_provider();
        Self {
            address,
            hub,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            auth,
        }
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        install_default_crypto_provider();
        let socket_addr: SocketAddr = self
            .address
            .parse()
            .map_err(|e| Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let listener = TcpListener::bind(socket_addr).await?;

        log::info!(
            "WebRTC server listening on http://{}",
            listener.local_addr()?
        );

        loop {
            let (tcp_stream, remote_addr) = listener.accept().await?;
            let hub = Arc::clone(&self.hub);
            let sessions = Arc::clone(&self.sessions);
            let auth = self.auth.clone();
            tokio::spawn(async move {
                if let Err(err) =
                    handle_http_connection(tcp_stream, remote_addr, hub, sessions, auth).await
                {
                    log::debug!("webrtc http session ({remote_addr}) closed: {err}");
                }
            });
        }
    }
}
