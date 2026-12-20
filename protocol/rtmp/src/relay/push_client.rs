use commonlib::trace::TraceId;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;
use tracing::Instrument;
use xiu_core::hub::Hub;
use xiu_core::media::StreamKey;

use super::errors::ClientError;
use crate::session::client_session::{ClientSession, ClientSessionType};

struct ActivePushGuard {
    active: Arc<Mutex<HashSet<StreamKey>>>,
    key: StreamKey,
}

impl Drop for ActivePushGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.active.lock() {
            set.remove(&self.key);
        }
    }
}

pub struct PushClient {
    address: String,
    hub: Arc<Hub>,
}

impl PushClient {
    pub fn new(address: String, hub: Arc<Hub>) -> Self {
        Self { address, hub }
    }

    pub async fn run(&mut self) -> Result<(), ClientError> {
        let mut publish_rx = self.hub.watch_publish();
        let active: Arc<Mutex<HashSet<StreamKey>>> = Arc::new(Mutex::new(HashSet::new()));

        for stream in self.hub.list_streams() {
            self.spawn_push(stream.key.clone(), &active);
        }

        loop {
            match publish_rx.recv().await {
                Ok(key) => self.spawn_push(key, &active),
                Err(RecvError::Lagged(_)) => {
                    for stream in self.hub.list_streams() {
                        self.spawn_push(stream.key.clone(), &active);
                    }
                }
                Err(RecvError::Closed) => break,
            }
        }
        Ok(())
    }

    fn spawn_push(&self, key: StreamKey, active: &Arc<Mutex<HashSet<StreamKey>>>) {
        let Some(src_stream) = self.hub.get(&key) else {
            return;
        };
        {
            let mut set = active.lock().unwrap();
            if !set.insert(key.clone()) {
                return;
            }
        }
        let guard = ActivePushGuard {
            active: Arc::clone(active),
            key: key.clone(),
        };
        let address = self.address.clone();
        let hub = Arc::clone(&self.hub);
        let job_span = tracing::info_span!(
            parent: None,
            "stream_job",
            trace_id = %TraceId::next(),
            job = "rtmp_push",
            stream = %key,
            gen = src_stream.generation,
        );

        tokio::spawn(
            async move {
                let _guard = guard;
                tracing::info!("rtmp push relay starting for {key} -> {address}");
                match TcpStream::connect(&address).await {
                    Ok(stream) => {
                        let mut session = ClientSession::new(
                            stream,
                            ClientSessionType::Push,
                            address,
                            key.app().to_owned(),
                            key.stream().to_owned(),
                            hub,
                            1,
                        );
                        if let Err(err) = session.run().await {
                            tracing::info!("rtmp push relay finished for {key}: {err}");
                        }
                    }
                    Err(err) => {
                        tracing::error!(
                            "rtmp push relay connect failed ({address}) for {key}: {err}"
                        );
                    }
                }
            }
            .instrument(job_span),
        );
    }
}
