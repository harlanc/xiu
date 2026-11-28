use super::errors::RelayError;
use crate::rtsp_transport::ProtocolType;
use crate::session::client_session::RtspClientSession;
use crate::session::define::ClientSessionType;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use streamhub::define::{BroadcastEvent, BroadcastEventReceiver};
use streamhub::errors::{StreamHubError, StreamHubErrorValue};
use streamhub::stream::StreamIdentifier;
use tokio::sync::Notify;
use xiu_core::hub::Hub;
use xiu_core::media::StreamKey;

struct PullTaskHandle {
    is_running: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
}

pub struct RtspPullClientManager {
    clients: HashMap<String, PullTaskHandle>,
    client_event_consumer: BroadcastEventReceiver,
    hub: Arc<Hub>,
}

impl RtspPullClientManager {
    pub fn new(consumer: BroadcastEventReceiver, hub: Arc<Hub>) -> Self {
        Self {
            clients: HashMap::new(),
            client_event_consumer: consumer,
            hub,
        }
    }

    pub fn start_pull(
        &mut self,
        id: String,
        stream_path: String,
        server_address: String,
    ) -> Result<(), String> {
        if self.clients.contains_key(&id) {
            return Err(format!("stream relay id '{id}' already exists"));
        }
        StreamKey::from_path(&stream_path).map_err(|e| e.to_string())?;

        let is_running = Arc::new(AtomicBool::new(true));
        let stop_notify = Arc::new(Notify::new());
        self.clients.insert(
            id.clone(),
            PullTaskHandle {
                is_running: Arc::clone(&is_running),
                stop_notify: Arc::clone(&stop_notify),
            },
        );

        let hub = Arc::clone(&self.hub);
        tokio::spawn(async move {
            while is_running.load(Ordering::Acquire) {
                match RtspClientSession::with_shutdown(
                    server_address.clone(),
                    stream_path.clone(),
                    ProtocolType::TCP,
                    Arc::clone(&hub),
                    ClientSessionType::Pull,
                    Arc::clone(&is_running),
                    Arc::clone(&stop_notify),
                )
                .await
                {
                    Ok(mut session) => {
                        if let Err(err) = session.run().await {
                            if is_running.load(Ordering::Acquire) {
                                log::info!("rtsp pull relay '{id}' disconnected ({err}), retrying...");
                            }
                        }
                    }
                    Err(err) => {
                        if is_running.load(Ordering::Acquire) {
                            log::debug!("rtsp pull relay '{id}' connect failed ({err}), retrying...");
                        }
                    }
                }

                if !is_running.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    _ = stop_notify.notified() => break,
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                }
            }
            log::info!("rtsp pull relay '{id}' stopped");
        });

        Ok(())
    }

    pub fn stop_pull(&mut self, id: &str) -> bool {
        if let Some(handle) = self.clients.remove(id) {
            handle.is_running.store(false, Ordering::Release);
            handle.stop_notify.notify_waiters();
            true
        } else {
            false
        }
    }

    pub async fn run(&mut self) -> Result<(), RelayError> {
        log::info!("rtsp pull client manager running...");

        loop {
            let val = self.client_event_consumer.recv().await?;

            match val {
                BroadcastEvent::Subscribe {
                    id,
                    identifier,
                    server_address,
                    result_sender,
                } => {
                    let StreamIdentifier::Rtsp { stream_path } = identifier else {
                        continue;
                    };
                    let Some(sender) = result_sender else {
                        continue;
                    };
                    let Some(server_address) = server_address else {
                        let err = Err(StreamHubError {
                            value: StreamHubErrorValue::RtspClientSessionError(
                                "The Rtsp subscribe parameters does not contain server address"
                                    .to_string(),
                            ),
                        });
                        let _ = sender.send(err).await;
                        continue;
                    };

                    let res = self
                        .start_pull(id, stream_path, server_address)
                        .map_err(|msg| StreamHubError {
                            value: StreamHubErrorValue::RtspClientSessionError(msg),
                        });
                    let _ = sender.send(res).await;
                }

                BroadcastEvent::UnSubscribe { id, result_sender } => {
                    let stopped = self.stop_pull(&id);
                    if let Some(sender) = result_sender {
                        let res = if stopped {
                            Ok(())
                        } else {
                            Err(StreamHubError {
                                value: StreamHubErrorValue::RtspClientSessionError(
                                    "the client session not exists".to_string(),
                                ),
                            })
                        };
                        let _ = sender.send(res).await;
                    }
                }

                _ => {}
            }
        }
    }
}
