use super::errors::RelayError;
use crate::rtsp_transport::ProtocolType;
use crate::session::client_session::RtspClientSession;
use crate::session::define::ClientSessionType;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use xiu_core::hub::Hub;
use xiu_core::media::StreamKey;

#[derive(Clone, Debug)]
pub struct RtspPullInfo {
    pub id: String,
    pub app: String,
    pub stream: String,
    pub server_address: String,
}

struct PullTaskHandle {
    info: RtspPullInfo,
    is_running: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
}

/// Lock-free RTSP Pull Relay manager backed by `DashMap` with zero event-loop channel overhead.
pub struct RtspPullClientManager {
    clients: DashMap<String, PullTaskHandle>,
    hub: Arc<Hub>,
}

impl RtspPullClientManager {
    pub fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self {
            clients: DashMap::new(),
            hub,
        })
    }

    pub fn start_pull(
        &self,
        id: String,
        stream_path: String,
        server_address: String,
    ) -> Result<(), RelayError> {
        let id = id.trim().to_owned();
        if id.is_empty() {
            return Err(RelayError::InvalidStreamKey("empty relay id".to_owned()));
        }
        let server_address = server_address.trim().to_owned();
        if server_address.is_empty() {
            return Err(RelayError::InvalidAddress(
                "empty server_address".to_owned(),
            ));
        }
        let key = StreamKey::from_path(&stream_path)
            .map_err(|e| RelayError::InvalidStreamKey(e.to_string()))?;
        let canonical_path = key.to_string();

        let is_running = Arc::new(AtomicBool::new(true));
        let stop_notify = Arc::new(Notify::new());
        match self.clients.entry(id.clone()) {
            Entry::Occupied(_) => return Err(RelayError::AlreadyExists(id)),
            Entry::Vacant(v) => {
                v.insert(PullTaskHandle {
                    info: RtspPullInfo {
                        id: id.clone(),
                        app: key.app().to_owned(),
                        stream: key.stream().to_owned(),
                        server_address: server_address.clone(),
                    },
                    is_running: Arc::clone(&is_running),
                    stop_notify: Arc::clone(&stop_notify),
                });
            }
        }

        let hub = Arc::clone(&self.hub);
        tokio::spawn(async move {
            while is_running.load(Ordering::Acquire) {
                match RtspClientSession::with_shutdown(
                    server_address.clone(),
                    canonical_path.clone(),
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
                                log::info!(
                                    "rtsp pull relay '{id}' disconnected ({err}), retrying..."
                                );
                            }
                        }
                    }
                    Err(err) => {
                        if is_running.load(Ordering::Acquire) {
                            log::debug!(
                                "rtsp pull relay '{id}' connect failed ({err}), retrying..."
                            );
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

    pub fn stop_pull(&self, id: &str) -> bool {
        if let Some((_, handle)) = self.clients.remove(id) {
            handle.is_running.store(false, Ordering::Release);
            handle.stop_notify.notify_waiters();
            true
        } else {
            false
        }
    }

    pub fn stop_all(&self) {
        let keys: Vec<String> = self.clients.iter().map(|e| e.key().clone()).collect();
        for k in keys {
            let _ = self.stop_pull(&k);
        }
    }

    pub fn list_pulls(&self) -> Vec<RtspPullInfo> {
        let mut items: Vec<RtspPullInfo> = self
            .clients
            .iter()
            .map(|e| e.value().info.clone())
            .collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        items
    }

    #[inline]
    pub fn active_count(&self) -> usize {
        self.clients.len()
    }
}
