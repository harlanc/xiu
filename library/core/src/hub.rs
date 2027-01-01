use bytes::Bytes;
use commonlib::trace::TraceId;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, Notify};
use tracing::Instrument;

use crate::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodecConfig,
};
use crate::ring::{GopRingBuffer, LagPolicy, ReadBatch, RingReader, TrackCatalog};

pub type BridgeAudioFrames = SmallVec<[(i64, Bytes); 4]>;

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

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct VideoTrackSnapshot {
    pub codec: &'static str,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AudioTrackSnapshot {
    pub codec: &'static str,
    pub sample_rate: u32,
    pub channels: u8,
}

impl From<&VideoCodecConfig> for VideoTrackSnapshot {
    fn from(v: &VideoCodecConfig) -> Self {
        let (codec, width, height) = match *v {
            VideoCodecConfig::H264 { width, height, .. } => ("h264", width, height),
            VideoCodecConfig::H265 { width, height, .. } => ("h265", width, height),
            VideoCodecConfig::Av1 { width, height, .. } => ("av1", width, height),
        };
        Self {
            codec,
            width,
            height,
        }
    }
}

impl From<&AudioCodecConfig> for AudioTrackSnapshot {
    fn from(a: &AudioCodecConfig) -> Self {
        let (codec, sample_rate, channels) = match *a {
            AudioCodecConfig::Aac {
                sample_rate,
                channels,
                ..
            } => ("aac", sample_rate, channels),
            AudioCodecConfig::Opus {
                sample_rate,
                channels,
            } => ("opus", sample_rate, channels),
            AudioCodecConfig::G711 {
                is_alaw,
                sample_rate,
                channels,
            } => (if is_alaw { "pcma" } else { "pcmu" }, sample_rate, channels),
        };
        Self {
            codec,
            sample_rate,
            channels,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct StreamSnapshot {
    pub app: String,
    pub stream: String,
    pub generation: u64,
    pub source_protocol: &'static str,
    pub uptime_ms: u64,
    pub readers: usize,
    pub in_bytes: u64,
    pub in_frames: u64,
    pub out_bytes: u64,
    pub out_frames: u64,
    pub video: Option<VideoTrackSnapshot>,
    pub audio: Option<AudioTrackSnapshot>,
    pub aac_bridge_active: bool,
    pub opus_bridge_active: bool,
}

#[derive(Copy, Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct HubStats {
    pub active_streams: usize,
    pub active_subscribers: usize,
    pub publishes_total: u64,
    pub kicks_total: u64,
}

pub struct Stream {
    pub key: StreamKey,
    pub generation: u64,
    pub source_protocol: &'static str,
    pub ring: Arc<GopRingBuffer>,
    pub aac_bridge: Mutex<Weak<GopRingBuffer>>,
    pub opus_bridge: Mutex<Weak<GopRingBuffer>>,
    started_at: Instant,
    kicked: AtomicBool,
    kick_notify: Notify,
}

impl Stream {
    pub fn kick(&self) {
        self.kicked.store(true, Ordering::Release);
        self.ring.close();
        self.kick_notify.notify_waiters();
    }

    #[inline]
    pub fn is_kicked(&self) -> bool {
        self.kicked.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.kick_notify.notified();
            if self.is_kicked() {
                return;
            }
            notified.await;
        }
    }

    fn inspect_bridges(&self) -> (usize, bool, bool) {
        let check = |slot: &Mutex<Weak<GopRingBuffer>>| match slot.lock().upgrade() {
            Some(b) if !b.is_closed() => (1usize, b.reader_count(), true),
            _ => (0, 0, false),
        };
        let (i1, v1, aac) = check(&self.aac_bridge);
        let (i2, v2, opus) = check(&self.opus_bridge);
        (
            self.ring.reader_count().saturating_sub(i1 + i2) + v1 + v2,
            aac,
            opus,
        )
    }

    pub fn reader_count(&self) -> usize {
        self.inspect_bridges().0
    }

    pub fn snapshot(&self) -> StreamSnapshot {
        let (readers, aac_bridge_active, opus_bridge_active) = self.inspect_bridges();
        let tracks = self.ring.tracks.load();
        StreamSnapshot {
            app: self.key.app().to_owned(),
            stream: self.key.stream().to_owned(),
            generation: self.generation,
            source_protocol: self.source_protocol,
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
            readers,
            in_bytes: self.ring.in_bytes.load(Ordering::Relaxed),
            in_frames: self.ring.in_frames.load(Ordering::Relaxed),
            out_bytes: self.ring.out_bytes.load(Ordering::Relaxed),
            out_frames: self.ring.out_frames.load(Ordering::Relaxed),
            video: tracks.video.as_deref().map(VideoTrackSnapshot::from),
            audio: tracks.audio.as_deref().map(AudioTrackSnapshot::from),
            aac_bridge_active,
            opus_bridge_active,
        }
    }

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
        self.upgrade_bridge(false, reader, policy, |src| {
            let AudioCodecConfig::Opus {
                sample_rate,
                channels,
            } = *src
            else {
                return None;
            };
            let (asc, sr, ch, step) = init(sample_rate, channels)?;
            let cfg = AudioCodecConfig::Aac {
                asc,
                sample_rate: sr,
                channels: ch,
            };
            Some((cfg, step))
        })
    }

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
        self.upgrade_bridge(true, reader, policy, |src| {
            let AudioCodecConfig::Aac {
                asc,
                sample_rate,
                channels,
            } = src
            else {
                return None;
            };
            let (sr, ch, step) = init(asc, *sample_rate, *channels)?;
            let cfg = AudioCodecConfig::Opus {
                sample_rate: sr,
                channels: ch,
            };
            Some((cfg, step))
        })
    }

    fn upgrade_bridge<Step>(
        &self,
        to_opus: bool,
        reader: RingReader,
        policy: LagPolicy,
        build: impl FnOnce(&AudioCodecConfig) -> Option<(AudioCodecConfig, Step)>,
    ) -> RingReader
    where
        Step: FnMut(i64, &[u8], &mut BridgeAudioFrames) + Send + 'static,
    {
        let snap = self.ring.tracks.load_full();
        let Some(src_audio) = snap.audio.as_deref() else {
            return reader;
        };
        let (slot_mutex, target_codec) = if to_opus {
            (&self.opus_bridge, AudioCodec::Opus)
        } else {
            (&self.aac_bridge, AudioCodec::Aac)
        };
        let mut guard = slot_mutex.lock();
        if let Some(existing) = guard.upgrade() {
            if let Some(bridged) = existing.try_subscribe(policy) {
                drop(reader);
                return bridged;
            }
        }
        let Some((dst_cfg, step)) = build(src_audio) else {
            return reader;
        };
        let bridged =
            self.spawn_audio_bridge(&mut guard, &snap, target_codec, dst_cfg, policy, step);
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
        let sync_tracks = |b: &GopRingBuffer, c: &TrackCatalog| {
            if let Some(m) = &c.metadata {
                b.set_metadata(Arc::clone(m));
            }
            if let Some(v) = &c.video {
                b.set_video_config((**v).clone());
            }
        };
        let bridge_ring = GopRingBuffer::with_egress(
            self.ring.capacity(),
            Arc::clone(&self.ring.out_bytes),
            Arc::clone(&self.ring.out_frames),
        );
        sync_tracks(&bridge_ring, initial_snap);
        bridge_ring.set_audio_config(dst_audio_cfg);

        let first_reader = bridge_ring.subscribe(policy);
        let weak_bridge = Arc::downgrade(&bridge_ring);
        let idle_notify = bridge_ring.idle_notify();
        *slot = weak_bridge.clone();
        drop(bridge_ring);

        let mut source_reader = self
            .ring
            .subscribe_internal(LagPolicy::LiveSmooth { initial_gops: 1 });
        let span = tracing::info_span!(
            parent: None,
            "stream_job",
            trace_id = %TraceId::next(),
            job = "audio_bridge",
            stream = %self.key,
            gen = self.generation
        );
        let fut = async move {
            let mut out_frames: SmallVec<[(i64, Bytes); 4]> = SmallVec::new();
            loop {
                let idle = idle_notify.notified();
                if weak_bridge.upgrade().is_none_or(|b| b.try_close_if_idle()) {
                    break;
                }

                let batch = tokio::select! {
                    _ = idle => continue,
                    b = source_reader.next_batch(32) => b,
                };
                let Some(bridge) = weak_bridge.upgrade() else {
                    break;
                };

                match batch {
                    ReadBatch::TracksUpdated(cat) => sync_tracks(&bridge, &cat),
                    ReadBatch::Frames { items, .. } => {
                        for frame in items {
                            match &frame.payload {
                                FramePayload::Audio { codec, data } if *codec != target_codec => {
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
                                _ => bridge.push(frame),
                            }
                        }
                    }
                    ReadBatch::Closed => {
                        bridge.close();
                        break;
                    }
                }
            }
        };
        tokio::spawn(fut.instrument(span));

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
        let evicted = self
            .hub
            .streams
            .remove_if(&self.stream.key, |_, v| v.generation == gen);
        self.stream.kick();
        if let Some((_, s)) = evicted {
            self.hub
                .enqueue("on_unpublish", &s.key, s.source_protocol, None);
        }
    }
}

pub struct Hub {
    next_gen: AtomicU64,
    publishes_total: AtomicU64,
    kicks_total: AtomicU64,
    streams: DashMap<StreamKey, Arc<Stream>>,
    publish_tx: broadcast::Sender<StreamKey>,
    pull_tx: OnceLock<mpsc::Sender<StreamKey>>,
    webhooks: WebhookConfig,
    http_client: Option<reqwest::Client>,
    notify_tx: Option<mpsc::Sender<(String, serde_json::Value, tracing::Span)>>,
}

impl Hub {
    pub fn new() -> Arc<Self> {
        Self::with_webhooks(WebhookConfig::default())
    }

    pub fn with_webhooks(cfg: WebhookConfig) -> Arc<Self> {
        let async_hooks = [&cfg.on_unpublish, &cfg.on_play, &cfg.on_stop, &cfg.on_hls]
            .into_iter()
            .any(Option::is_some);
        let http_client = (cfg.on_publish.is_some() || async_hooks).then(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_millis(cfg.timeout_ms.max(100)))
                .build()
                .unwrap_or_default()
        });
        let notify_tx = async_hooks.then(|| {
            let (tx, mut rx) = mpsc::channel::<(String, serde_json::Value, tracing::Span)>(256);
            let client = http_client.clone().unwrap_or_default();
            tokio::spawn(async move {
                while let Some((url, body, span)) = rx.recv().await {
                    async {
                        if let Err(err) = client.post(&url).json(&body).send().await {
                            tracing::warn!("webhook post failed ({url}): {err}");
                        }
                    }
                    .instrument(span)
                    .await;
                }
            });
            tx
        });
        let (publish_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            next_gen: AtomicU64::new(1),
            publishes_total: AtomicU64::new(0),
            kicks_total: AtomicU64::new(0),
            streams: DashMap::new(),
            publish_tx,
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
            let status = resp.status();
            if !status.is_success() {
                return Err(HubError::AdmissionDenied(format!("status {status}")));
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
            started_at: Instant::now(),
            kicked: AtomicBool::new(false),
            kick_notify: Notify::new(),
        });
        match self.streams.entry(key) {
            Entry::Occupied(e) => Err(HubError::AlreadyPublished(e.key().clone())),
            Entry::Vacant(v) => {
                v.insert(Arc::clone(&stream));
                self.publishes_total.fetch_add(1, Ordering::Relaxed);
                let _ = self.publish_tx.send(stream.key.clone());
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
        let mut rx = self.publish_tx.subscribe();
        let _ = tx.try_send(key.clone());
        tokio::time::timeout(wait, async {
            loop {
                if let Some(sub) = self.subscribe(key, policy) {
                    return Some(sub);
                }
                if matches!(rx.recv().await, Err(broadcast::error::RecvError::Closed)) {
                    return None;
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    pub fn get(&self, key: &StreamKey) -> Option<Arc<Stream>> {
        self.streams.get(key).map(|s| Arc::clone(&*s))
    }

    pub fn list_streams(&self) -> Vec<Arc<Stream>> {
        self.streams.iter().map(|e| Arc::clone(e.value())).collect()
    }

    pub fn snapshot_stream(&self, key: &StreamKey) -> Option<StreamSnapshot> {
        self.streams.get(key).map(|s| s.snapshot())
    }

    pub fn snapshot_streams(&self, top_n: Option<usize>) -> Vec<StreamSnapshot> {
        let mut snaps: Vec<StreamSnapshot> =
            self.streams.iter().map(|e| e.value().snapshot()).collect();
        if let Some(n) = top_n {
            snaps.sort_by(|a, b| {
                (b.readers, b.in_bytes)
                    .cmp(&(a.readers, a.in_bytes))
                    .then(a.generation.cmp(&b.generation))
            });
            snaps.truncate(n);
        } else {
            snaps.sort_by(|a, b| (&a.app, &a.stream).cmp(&(&b.app, &b.stream)));
        }
        snaps
    }

    pub fn stats(&self) -> HubStats {
        let active_subscribers = self.streams.iter().map(|e| e.value().reader_count()).sum();
        HubStats {
            active_streams: self.streams.len(),
            active_subscribers,
            publishes_total: self.publishes_total.load(Ordering::Relaxed),
            kicks_total: self.kicks_total.load(Ordering::Relaxed),
        }
    }

    pub fn kick(&self, key: &StreamKey) -> bool {
        let Some((_, s)) = self.streams.remove(key) else {
            return false;
        };
        self.kicks_total.fetch_add(1, Ordering::Relaxed);
        s.kick();
        self.enqueue("on_unpublish", &s.key, s.source_protocol, Some("kicked"));
        true
    }

    pub fn shutdown(&self) {
        self.streams.retain(|_, s| {
            s.kick();
            false
        });
    }

    pub fn notify_play(&self, key: &StreamKey, protocol: &'static str, remote_addr: Option<&str>) {
        self.enqueue("on_play", key, protocol, remote_addr);
    }

    pub fn notify_stop(&self, key: &StreamKey, protocol: &'static str, remote_addr: Option<&str>) {
        self.enqueue("on_stop", key, protocol, remote_addr);
    }

    pub fn notify_hls(&self, key: &StreamKey, segment_path: &str) {
        self.enqueue("on_hls", key, "hls", Some(segment_path));
    }

    fn enqueue(
        &self,
        event: &'static str,
        key: &StreamKey,
        protocol: &'static str,
        detail: Option<&str>,
    ) {
        let url = match event {
            "on_unpublish" => &self.webhooks.on_unpublish,
            "on_play" => &self.webhooks.on_play,
            "on_stop" => &self.webhooks.on_stop,
            "on_hls" => &self.webhooks.on_hls,
            _ => &None,
        };
        if let (Some(url), Some(tx)) = (url, &self.notify_tx) {
            let body = serde_json::json!({
                "event": event, "app": key.app(), "stream": key.stream(), "protocol": protocol, "detail": detail,
            });
            let _ = tx.try_send((url.clone(), body, tracing::Span::current()));
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    #[tokio::test]
    async fn publish_admission_denial_and_duplicate_race() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut hooks: WebhookConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(hooks.timeout_ms, 3000);
        hooks.on_publish = Some(format!("http://{}/publish", listener.local_addr().unwrap()));
        let mut hub = Hub::with_webhooks(hooks);
        // Keep local admission requests independent of the host's proxy settings.
        Arc::get_mut(&mut hub).unwrap().http_client =
            Some(reqwest::Client::builder().no_proxy().build().unwrap());
        let key = StreamKey::new("app", "camera").unwrap();
        let check = || async {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            while !data.windows(4).any(|w| w == b"\r\n\r\n") {
                assert_ne!(conn.read_buf(&mut data).await.unwrap(), 0);
            }
            assert!(data.starts_with(b"POST /publish "));
            conn
        };
        let server = async {
            let mut rejected = check().await;
            rejected
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
            // Wait for both admissions before accepting either to exercise the insert race.
            let a = check().await;
            let b = check().await;
            for mut conn in [a, b] {
                conn.write_all(b"HTTP/1.1 204 OK\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        };
        let publish = || hub.publish(key.clone(), "rtmp", 8, None);
        let clients = async {
            let err = publish().await.err().unwrap();
            assert!(err.to_string().contains("403"), "{err}");
            assert!(hub.get(&key).is_none());
            let (a, b) = tokio::join!(publish(), publish());
            assert_ne!(a.is_ok(), b.is_ok());
            assert_eq!(hub.list_streams().len(), 1);
            let err = a.err().or_else(|| b.err()).unwrap();
            assert!(err.to_string().contains("already published"));
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(server, clients)
        })
        .await
        .unwrap();
    }
}
