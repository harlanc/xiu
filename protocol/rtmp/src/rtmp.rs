use streamhub::define::StreamHubEventSender;
use xiu_core::hub::Hub;

use super::session::server_session;
use commonlib::auth::Auth;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::Error;
use tokio::net::TcpListener;

pub struct RtmpServer {
    address: String,
    hub: Arc<Hub>,
    event_producer: StreamHubEventSender,
    gop_num: usize,
    gop_max_frame_num: Option<usize>,
    auth: Option<Auth>,
}

impl RtmpServer {
    pub fn new(
        address: String,
        hub: Arc<Hub>,
        event_producer: StreamHubEventSender,
        gop_num: usize,
        gop_max_frame_num: Option<usize>,
        auth: Option<Auth>,
    ) -> Self {
        Self {
            address,
            hub,
            event_producer,
            gop_num,
            gop_max_frame_num,
            auth,
        }
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        let socket_addr: &SocketAddr = &self.address.parse().unwrap();
        let listener = TcpListener::bind(socket_addr).await?;

        log::info!("Rtmp server listening on tcp://{}", listener.local_addr()?);

        loop {
            let (tcp_stream, _) = listener.accept().await?;

            let mut session = server_session::ServerSession::new(
                tcp_stream,
                Arc::clone(&self.hub),
                self.event_producer.clone(),
                self.gop_num,
                self.gop_max_frame_num,
                self.auth.clone(),
            );
            tokio::spawn(async move {
                if let Err(err) = session.run().await {
                    log::info!(
                        "session run error: session_type: {}, app_name: {}, stream_name: {}, err: {}",
                        session.common.session_type,
                        session.app_name,
                        session.stream_name,
                        err
                    );
                }
            });
        }
    }
}
