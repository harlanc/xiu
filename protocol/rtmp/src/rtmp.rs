use super::session::server_session;
use commonlib::auth::Auth;
use commonlib::trace::TraceId;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::Error;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::Instrument;
use xiu_core::hub::Hub;

pub struct RtmpServer {
    address: String,
    hub: Arc<Hub>,
    gop_num: usize,
    gop_max_frame_num: Option<usize>,
    auth: Option<Auth>,
}

impl RtmpServer {
    pub fn new(
        address: String,
        hub: Arc<Hub>,
        gop_num: usize,
        gop_max_frame_num: Option<usize>,
        auth: Option<Auth>,
    ) -> Self {
        Self {
            address,
            hub,
            gop_num,
            gop_max_frame_num,
            auth,
        }
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        let socket_addr: SocketAddr = self.address.parse().map_err(|e| {
            Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid rtmp bind addr: {e}"),
            )
        })?;
        let listener = TcpListener::bind(socket_addr).await?;
        let (_tx, rx) = watch::channel(false);
        Self::serve_listener(
            listener,
            Arc::clone(&self.hub),
            self.gop_num,
            self.gop_max_frame_num,
            self.auth.clone(),
            rx,
        )
        .await
    }

    pub async fn serve_listener(
        listener: TcpListener,
        hub: Arc<Hub>,
        gop_num: usize,
        gop_max_frame_num: Option<usize>,
        auth: Option<Auth>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), Error> {
        tracing::info!("Rtmp server listening on tcp://{}", listener.local_addr()?);

        loop {
            let (tcp_stream, peer_addr) = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                res = listener.accept() => res?,
            };

            let session_span = tracing::info_span!(
                parent: None,
                "session",
                trace_id = %TraceId::next(),
                proto = "rtmp",
                peer = %peer_addr,
                stream = tracing::field::Empty,
                gen = tracing::field::Empty,
            );
            let mut session = server_session::ServerSession::with_shutdown(
                tcp_stream,
                Arc::clone(&hub),
                gop_num,
                gop_max_frame_num,
                auth.clone(),
                Some(shutdown.clone()),
            );
            tokio::spawn(
                async move {
                    if let Err(err) = session.run().await {
                        tracing::info!(
                            "rtmp server session closed: app_name: {}, stream_name: {}, err: {}",
                            session.app_name,
                            session.stream_name,
                            err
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
