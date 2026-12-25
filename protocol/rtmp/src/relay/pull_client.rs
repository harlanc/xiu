use commonlib::trace::TraceId;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::Instrument;
use xiu_core::hub::Hub;
use xiu_core::media::StreamKey;
use xiu_core::ring::DEFAULT_RING_CAPACITY;

use super::errors::ClientError;
use crate::session::client_session::{ClientSession, ClientSessionType};

struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<StreamKey>>>,
    key: StreamKey,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.in_flight.lock() {
            set.remove(&self.key);
        }
    }
}

pub struct PullClient {
    address: String,
    hub: Arc<Hub>,
    pull_rx: mpsc::Receiver<StreamKey>,
}

impl PullClient {
    pub fn new(address: String, hub: Arc<Hub>, pull_rx: mpsc::Receiver<StreamKey>) -> Self {
        Self {
            address,
            hub,
            pull_rx,
        }
    }

    pub async fn run(&mut self) -> Result<(), ClientError> {
        let in_flight: Arc<Mutex<HashSet<StreamKey>>> = Arc::new(Mutex::new(HashSet::new()));

        while let Some(key) = self.pull_rx.recv().await {
            if self.hub.get(&key).is_some() {
                continue;
            }
            {
                let mut set = in_flight.lock().unwrap();
                if !set.insert(key.clone()) {
                    continue;
                }
            }

            let guard = InFlightGuard {
                in_flight: Arc::clone(&in_flight),
                key: key.clone(),
            };
            let address = self.address.clone();
            let hub = Arc::clone(&self.hub);
            let job_span = tracing::info_span!(
                parent: None,
                "stream_job",
                trace_id = %TraceId::next(),
                job = "rtmp_pull",
                stream = %key,
                gen = tracing::field::Empty,
            );

            tokio::spawn(
                async move {
                    let _guard = guard;
                    tracing::info!("rtmp pull relay starting for {key} from {address}");
                    match TcpStream::connect(&address).await {
                        Ok(stream) => {
                            let mut session = ClientSession::new(
                                stream,
                                ClientSessionType::Pull,
                                address,
                                key.app().to_owned(),
                                key.stream().to_owned(),
                                hub,
                                DEFAULT_RING_CAPACITY,
                            );
                            if let Err(err) = session.run().await {
                                tracing::info!("rtmp pull relay finished for {key}: {err}");
                            }
                        }
                        Err(err) => {
                            tracing::error!(
                                "rtmp pull relay connect failed ({address}) for {key}: {err}"
                            );
                        }
                    }
                }
                .instrument(job_span),
            );
        }
        Ok(())
    }
}
