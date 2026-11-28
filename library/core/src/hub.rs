use bytes::Bytes;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::Deserialize;
use smallvec::SmallVec;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Notify};

use crate::media::{AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey};
use crate::ring::{GopRingBuffer, LagPolicy, ReadBatch, RingReader, TrackCatalog};

pub type BridgeAudioFrames = SmallVec<[(i64, Bytes); 4]>;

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
    pub fn reader_count(&self) -> usize {
        let mut internal_bridges = 0usize;
        let mut bridge_viewers = 0usize;
        for slot in [&self.aac_bridge, &self.opus_bridge] {
            if let Some(b) = slot.lock().upgrade() {
                if !b.is_closed() {
                    internal_bridges += 1;
                    bridge_viewers += b.reader_count();
                }
            }
        }
        self.ring.reader_count().saturating_sub(internal_bridges) + bridge_viewers
    }

    /// Upgrades `reader` to the shared on-demand `Opus -> AAC` bridge if the source audio track is Opus.
    /// When source audio is already AAC (or absent), returns `reader` untouched with zero overhead.
    pub fn upgrade_aac_reader<Init, Step>(
        self: &Arc<Self>,
        reader: RingReader,
        policy: LagPolicy,
        init: Init,
    ) -> RingReader
    where
        Init: FnOnce(u32, u8) -> Option<(Bytes, u32, u8, Step)>,
        Step: FnMut(i64, &[u8], &mut BridgeAudioFrames) + Send + 'static,
    {
        let snap = self.ring.tracks.load_full();
        let Some(AudioCodecConfig::Opus {
            sample_rate,
            channels,
        }) = snap.audio.as_deref()
        else {
            return reader;
        };

        let mut guard = self.aac_bridge.lock();
        if let Some(existing) = guard.upgrade() {
            if let Some(bridged) = existing.try_subscribe(policy) {
                drop(reader);
                return bridged;
            }
        }

        let Some((asc, out_sr, out_ch, step)) = init(*sample_rate, *channels) else {
            return reader;
        };
        let dst_cfg = AudioCodecConfig::Aac {
            asc,
            sample_rate: out_sr,
            channels: out_ch,
        };
        let bridged =
            self.spawn_audio_bridge(&mut guard, &snap, AudioCodec::Aac, dst_cfg, policy, step);
        drop(reader);
        bridged
    }

    /// Upgrades `reader` to the shared on-demand `AAC -> Opus` bridge if the source audio track is AAC.
    /// When source audio is already Opus (e.g. `WHIP -> WHEP`) or absent, returns `reader` untouched with zero transcode.
    pub fn upgrade_opus_reader<Init, Step>(
        self: &Arc<Self>,
        reader: RingReader,
        policy: LagPolicy,
        init: Init,
    ) -> RingReader
    where
        Init: FnOnce(&[u8], u32, u8) -> Option<(u32, u8, Step)>,
        Step: FnMut(i64, &[u8], &mut BridgeAudioFrames) + Send + 'static,
    {
        let snap = self.ring.tracks.load_full();
        let Some(AudioCodecConfig::Aac {
            asc,
            sample_rate,
            channels,
        }) = snap.audio.as_deref()
        else {
            return reader;
        };

        let mut guard = self.opus_bridge.lock();
        if let Some(existing) = guard.upgrade() {
            if let Some(bridged) = existing.try_subscribe(policy) {
                drop(reader);
                return bridged;
            }
        }

        let Some((out_sr, out_ch, step)) = init(asc, *sample_rate, *channels) else {
            return reader;
        };
        let dst_cfg = AudioCodecConfig::Opus {
            sample_rate: out_sr,
            channels: out_ch,
        };
        let bridged =
            self.spawn_audio_bridge(&mut guard, &snap, AudioCodec::Opus, dst_cfg, policy, step);
        drop(reader);
        bridged
    }

    fn spawn_audio_bridge<Step>(
        &self,
        slot: &mut Weak<GopRingBuffer>,
        initial_snap: &TrackCatalog,
        target_codec: AudioCodec,
        dst_audio_cfg: AudioCodecConfig,
        policy: LagPolicy,
        mut step: Step,
    ) -> RingReader
    where
        Step: FnMut(i64, &[u8], &mut BridgeAudioFrames) + Send + 'static,
    {
        let bridge_ring = GopRingBuffer::new(self.ring.capacity());
        if let Some(meta) = &initial_snap.metadata {
            bridge_ring.set_metadata(Arc::clone(meta));
        }
        if let Some(video) = &initial_snap.video {
            bridge_ring.set_video_config((**video).clone());
        }
        bridge_ring.set_audio_config(dst_audio_cfg);

        let first_reader = bridge_ring.subscribe(policy);
        let weak_bridge = Arc::downgrade(&bridge_ring);
        let idle_notify = bridge_ring.idle_notify();
        *slot = weak_bridge.clone();
        drop(bridge_ring);

        let mut seen_meta = initial_snap.metadata.clone();
        let mut source_reader = self
            .ring
            .subscribe(LagPolicy::LiveSmooth { initial_gops: 1 });
        tokio::spawn(async move {
            let mut out_frames: SmallVec<[(i64, Bytes); 4]> = SmallVec::new();
            loop {
                let idle = idle_notify.notified();
                match weak_bridge.upgrade() {
                    None => break,
                    Some(b) if b.try_close_if_idle() => break,
                    Some(_) => {}
                }

                let batch = tokio::select! {
                    _ = idle => continue,
                    b = source_reader.next_batch(32) => b,
                };

                let Some(bridge) = weak_bridge.upgrade() else {
                    break;
                };
                if bridge.try_close_if_idle() {
                    break;
                }

                match batch {
                    ReadBatch::TracksUpdated(cat) => {
                        let meta_changed = match (&cat.metadata, &seen_meta) {
                            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                            (Some(_), None) => true,
                            _ => false,
                        };
                        if meta_changed {
                            if let Some(m) = &cat.metadata {
                                bridge.set_metadata(Arc::clone(m));
                            }
                            seen_meta = cat.metadata.clone();
                        }
                        if let Some(v) = &cat.video {
                            bridge.set_video_config((**v).clone());
                        }
                    }
                    ReadBatch::Frames { items, .. } => {
                        for frame in items {
                            match &frame.payload {
                                FramePayload::Video { .. } | FramePayload::MetaData { .. } => {
                                    bridge.push(frame);
                                }
                                FramePayload::Audio { codec, data } if *codec == target_codec => {
                                    let _ = data;
                                    bridge.push(frame);
                                }
                                FramePayload::Audio { data, .. } => {
                                    out_frames.clear();
                                    step(frame.pts_us, data, &mut out_frames);
                                    for (pts_us, encoded) in out_frames.drain(..) {
                                        bridge.push(Arc::new(MediaFrame {
                                            dts_us: pts_us,
                                            pts_us,
                                            payload: FramePayload::Audio {
                                                codec: target_codec,
                                                data: encoded,
                                            },
                                        }));
                                    }
                                }
                            }
                        }
                    }
                    ReadBatch::Closed => {
                        bridge.close();
                        break;
                    }
                }
            }
        });

        first_reader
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
