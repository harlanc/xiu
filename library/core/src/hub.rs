use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use serde::Deserialize;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Mutex, Notify};

use crate::media::StreamKey;
use crate::ring::{GopRingBuffer, LagPolicy, RingReader};

#[derive(Copy, Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HlsTriggerMode {
    OnDemand { idle_timeout_secs: u64 },
    EagerRecord,
}

impl Default for HlsTriggerMode {
    fn default() -> Self {
        Self::OnDemand {
            idle_timeout_secs: 15,
        }
    }
}

fn default_timeout_ms() -> u64 {
    3_000
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct WebhookConfig {
    pub on_publish: Option<String>,
    pub on_unpublish: Option<String>,
    pub on_play: Option<String>,
    pub on_stop: Option<String>,
    pub on_hls: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    AlreadyPublished(StreamKey),
    AdmissionDenied(String),
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyPublished(k) => write!(f, "stream already published: {k}"),
            Self::AdmissionDenied(reason) => write!(f, "publish admission denied: {reason}"),
        }
    }
}

impl std::error::Error for HubError {}

pub struct Stream {
    pub key: StreamKey,
    pub generation: u64,
    pub source_protocol: &'static str,
    pub ring: Arc<GopRingBuffer>,
    pub aac_bridge: Mutex<Weak<GopRingBuffer>>,
    pub opus_bridge: Mutex<Weak<GopRingBuffer>>,
}

impl Stream {
    #[inline]
    pub fn reader_count(&self) -> usize {
        self.ring.reader_count()
    }
}

/// Exclusive publication guard: removes the stream only if `generation` still matches.
pub struct PublisherGuard {
    hub: Arc<Hub>,
    pub stream: Arc<Stream>,
}

impl Drop for PublisherGuard {
    fn drop(&mut self) {
        let gen = self.stream.generation;
        if let Some((_, s)) = self
            .hub
            .streams
            .remove_if(&self.stream.key, |_, v| v.generation == gen)
        {
            s.ring.close();
            self.hub.enqueue(
                self.hub.webhooks.on_unpublish.as_deref(),
                "on_unpublish",
                &s.key,
                s.source_protocol,
                None,
            );
        }
    }
}

pub struct Hub {
    next_gen: AtomicU64,
    streams: DashMap<StreamKey, Arc<Stream>>,
    publish_tx: broadcast::Sender<StreamKey>,
    publish_notify: Notify,
    pull_tx: OnceLock<mpsc::Sender<StreamKey>>,
    webhooks: WebhookConfig,
    http_client: Option<reqwest::Client>,
    notify_tx: Option<mpsc::Sender<(String, serde_json::Value)>>,
}

impl Hub {
    pub fn new() -> Arc<Self> {
        Self::with_webhooks(WebhookConfig::default())
    }

    pub fn with_webhooks(cfg: WebhookConfig) -> Arc<Self> {
        let async_hooks = cfg.on_unpublish.is_some()
            || cfg.on_play.is_some()
            || cfg.on_stop.is_some()
            || cfg.on_hls.is_some();
        let http_client = (cfg.on_publish.is_some() || async_hooks).then(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_millis(cfg.timeout_ms.max(100)))
                .build()
                .unwrap_or_default()
        });
        let notify_tx = async_hooks.then(|| {
            let (tx, mut rx) = mpsc::channel::<(String, serde_json::Value)>(256);
            let client = http_client.clone().unwrap_or_default();
            tokio::spawn(async move {
                while let Some((url, body)) = rx.recv().await {
                    if let Err(err) = client.post(&url).json(&body).send().await {
                        log::warn!("webhook post failed ({url}): {err}");
                    }
                }
            });
            tx
        });
        let (publish_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            next_gen: AtomicU64::new(1),
            streams: DashMap::new(),
            publish_tx,
            publish_notify: Notify::new(),
            pull_tx: OnceLock::new(),
            webhooks: cfg,
            http_client,
            notify_tx,
        })
    }

    pub fn watch_publish(&self) -> broadcast::Receiver<StreamKey> {
        self.publish_tx.subscribe()
    }

    pub fn set_pull_trigger(&self, tx: mpsc::Sender<StreamKey>) {
        let _ = self.pull_tx.set(tx);
    }

    pub async fn publish(
        self: &Arc<Self>,
        key: StreamKey,
        source_protocol: &'static str,
        ring_capacity: usize,
        remote_addr: Option<&str>,
    ) -> Result<PublisherGuard, HubError> {
        if self.streams.contains_key(&key) {
            return Err(HubError::AlreadyPublished(key));
        }
        if let (Some(url), Some(client)) = (&self.webhooks.on_publish, &self.http_client) {
            let payload = serde_json::json!({
                "event": "on_publish", "app": key.app(), "stream": key.stream(),
                "protocol": source_protocol, "remote_addr": remote_addr,
            });
            let resp = client
                .post(url)
                .json(&payload)
                .send()
                .await
                .map_err(|e| HubError::AdmissionDenied(e.to_string()))?;
            if !resp.status().is_success() {
                return Err(HubError::AdmissionDenied(format!(
                    "status {}",
                    resp.status()
                )));
            }
        }

        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let stream = Arc::new(Stream {
            key: key.clone(),
            generation,
            source_protocol,
            ring: GopRingBuffer::new(ring_capacity),
            aac_bridge: Mutex::new(Weak::new()),
            opus_bridge: Mutex::new(Weak::new()),
        });
        match self.streams.entry(key) {
            Entry::Occupied(e) => Err(HubError::AlreadyPublished(e.key().clone())),
            Entry::Vacant(v) => {
                v.insert(Arc::clone(&stream));
                let _ = self.publish_tx.send(stream.key.clone());
                self.publish_notify.notify_waiters();
                Ok(PublisherGuard {
                    hub: Arc::clone(self),
                    stream,
                })
            }
        }
    }

    pub fn subscribe(
        &self,
        key: &StreamKey,
        policy: LagPolicy,
    ) -> Option<(Arc<Stream>, RingReader)> {
        let stream = self.streams.get(key)?.clone();
        let reader = stream.ring.subscribe(policy);
        Some((stream, reader))
    }

    pub async fn subscribe_or_pull(
        &self,
        key: &StreamKey,
        policy: LagPolicy,
        wait: Duration,
    ) -> Option<(Arc<Stream>, RingReader)> {
        if let Some(sub) = self.subscribe(key, policy) {
            return Some(sub);
        }
        let tx = self.pull_tx.get()?;
        let _ = tx.try_send(key.clone());
        tokio::time::timeout(wait, async {
            loop {
                let notified = self.publish_notify.notified();
                if let Some(sub) = self.subscribe(key, policy) {
                    return sub;
                }
                notified.await;
            }
        })
        .await
        .ok()
    }

    pub fn get(&self, key: &StreamKey) -> Option<Arc<Stream>> {
        self.streams.get(key).map(|s| Arc::clone(&*s))
    }

    pub fn list_streams(&self) -> Vec<Arc<Stream>> {
        self.streams.iter().map(|e| Arc::clone(e.value())).collect()
    }

    pub fn notify_play(&self, key: &StreamKey, protocol: &'static str, remote_addr: Option<&str>) {
        self.enqueue(
            self.webhooks.on_play.as_deref(),
            "on_play",
            key,
            protocol,
            remote_addr,
        );
    }

    pub fn notify_stop(&self, key: &StreamKey, protocol: &'static str, remote_addr: Option<&str>) {
        self.enqueue(
            self.webhooks.on_stop.as_deref(),
            "on_stop",
            key,
            protocol,
            remote_addr,
        );
    }

    pub fn notify_hls(&self, key: &StreamKey, segment_path: &str) {
        self.enqueue(
            self.webhooks.on_hls.as_deref(),
            "on_hls",
            key,
            "hls",
            Some(segment_path),
        );
    }

    fn enqueue(
        &self,
        url: Option<&str>,
        event: &'static str,
        key: &StreamKey,
        protocol: &'static str,
        detail: Option<&str>,
    ) {
        if let (Some(url), Some(tx)) = (url, &self.notify_tx) {
            let body = serde_json::json!({
                "event": event, "app": key.app(), "stream": key.stream(), "protocol": protocol, "detail": detail,
            });
            let _ = tx.try_send((url.to_owned(), body));
        }
    }
}
