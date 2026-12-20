use super::session::server_session::RtspServerSession;
use commonlib::auth::Auth;
use commonlib::trace::TraceId;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::Error;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::Instrument;
use xiu_core::hub::Hub;

pub struct RtspServer {
    address: String,
    hub: Arc<Hub>,
    auth: Option<Auth>,
}

impl RtspServer {
    pub fn new(address: String, hub: Arc<Hub>, auth: Option<Auth>) -> Self {
        Self { address, hub, auth }
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        let socket_addr: SocketAddr = self.address.parse().map_err(|e| {
            Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid rtsp bind addr: {e}"),
            )
        })?;
        let listener = TcpListener::bind(socket_addr).await?;
        Self::serve_listener(listener, Arc::clone(&self.hub), self.auth.clone()).await
    }

    pub async fn serve_listener(
        listener: TcpListener,
        hub: Arc<Hub>,
        auth: Option<Auth>,
    ) -> Result<(), Error> {
        let (_tx, rx) = watch::channel(false);
        Self::serve_listener_with_shutdown(listener, hub, auth, rx).await
    }

    pub async fn serve_listener_with_shutdown(
        listener: TcpListener,
        hub: Arc<Hub>,
        auth: Option<Auth>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), Error> {
        tracing::info!("Rtsp server listening on tcp://{}", listener.local_addr()?);

        loop {
            let (tcp_stream, peer_addr) = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                res = listener.accept() => res?,
            };
            let session_span = tracing::info_span!(
                "session",
                trace_id = %TraceId::next(),
                proto = "rtsp",
                peer = %peer_addr,
                stream = tracing::field::Empty,
                gen = tracing::field::Empty,
            );
            let mut session = RtspServerSession::new(tcp_stream, Arc::clone(&hub), auth.clone());
            tokio::spawn(
                async move {
                    if let Err(err) = session.run().await {
                        let session_id = session.session_id.as_deref().unwrap_or("none");
                        tracing::info!(
                            "session run exit: session id: {session_id} session type: {} , err: {err}",
                            session.session_type,
                        );
                    }
                }
                .instrument(session_span),
            );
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
