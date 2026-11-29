use aws_sdk_s3::Client as S3Client;
use bytes::BytesMut;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Notify;
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, Rational, StreamKey, VideoCodec,
    VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, RingReader};
use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME};
use xmpegts::ts::TsMuxer;

use crate::config::{HlsRemuxerConfig, HlsTriggerMode};
use crate::errors::MediaError;
use crate::m3u8::M3u8;
use xiu_codec::aac::adts_frame;

fn monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

struct HlsSessionState {
    id: u64,
    last_access_ms: AtomicU64,
    first_ready: AtomicBool,
    closing: AtomicBool,
    ready_notify: Notify,
}

impl HlsSessionState {
    fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            last_access_ms: AtomicU64::new(monotonic_ms()),
            first_ready: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            ready_notify: Notify::new(),
        })
    }

    #[inline]
    fn touch(&self) {
        self.last_access_ms.store(monotonic_ms(), Ordering::Relaxed);
    }
}

/// Manages HLS segmenters across `OnDemand` (lazy start + idle hibernate) and `EagerRecord` modes.
pub struct HlsManager {
    hub: Arc<Hub>,
    config: HlsRemuxerConfig,
    s3_client: Option<S3Client>,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<StreamKey, Arc<HlsSessionState>>>,
}

impl HlsManager {
    pub fn new(hub: Arc<Hub>, config: HlsRemuxerConfig, s3_client: Option<S3Client>) -> Arc<Self> {
        let mgr = Arc::new(Self {
            hub,
            config,
            s3_client,
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
        });

        if mgr.config.mode == HlsTriggerMode::EagerRecord {
            mgr.spawn_eager_watcher();
        }
        mgr
    }

    pub fn config(&self) -> &HlsRemuxerConfig {
        &self.config
    }

    fn spawn_eager_watcher(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        let mut publish_rx = self.hub.watch_publish();
        tokio::spawn(async move {
            for stream in mgr.hub.list_streams() {
                let _ = mgr.ensure_session(&stream.key, false).await;
            }
            loop {
                match publish_rx.recv().await {
                    Ok(key) => {
                        let _ = mgr.ensure_session(&key, false).await;
                    }
                    Err(RecvError::Lagged(_)) => {
                        for stream in mgr.hub.list_streams() {
                            let _ = mgr.ensure_session(&stream.key, false).await;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }

    /// Called by the HTTP server on `.m3u8` / `.ts` requests.
    /// Touches idle timer, lazily starts `OnDemand` slicing on playlist request, and waits briefly for first segment.
    pub async fn on_http_request(self: &Arc<Self>, key: &StreamKey, is_playlist: bool) {
        let existing = {
            let map = self.sessions.lock().unwrap();
            map.get(key)
                .cloned()
                .filter(|s| !s.closing.load(Ordering::Acquire))
        };

        let state = match existing {
            Some(s) => {
                s.touch();
                Some(s)
            }
            None if is_playlist => self.ensure_session(key, true).await,
            None => None,
        };

        if is_playlist {
            if let Some(s) = state {
                if !s.first_ready.load(Ordering::Acquire) {
                    let _ = tokio::time::timeout(Duration::from_millis(650), async {
                        loop {
                            let notified = s.ready_notify.notified();
                            if s.first_ready.load(Ordering::Acquire)
                                || s.closing.load(Ordering::Acquire)
                            {
                                break;
                            }
                            notified.await;
                        }
                    })
                    .await;
                }
            }
        }
    }

    async fn ensure_session(
        self: &Arc<Self>,
        key: &StreamKey,
        allow_pull: bool,
    ) -> Option<Arc<HlsSessionState>> {
        {
            let map = self.sessions.lock().unwrap();
            if let Some(existing) = map.get(key) {
                if !existing.closing.load(Ordering::Acquire) {
                    existing.touch();
                    return Some(Arc::clone(existing));
                }
            }
        }

        let policy = LagPolicy::LiveSmooth { initial_gops: 3 };
        let (stream, mut reader) = if allow_pull {
            self.hub
                .subscribe_or_pull(key, policy, Duration::from_millis(800))
                .await?
        } else {
            self.hub.subscribe(key, policy)?
        };
        if !allow_pull
            && stream.source_protocol == "webrtc"
            && stream.ring.tracks.load().audio.is_none()
        {
            let _ = tokio::time::timeout(Duration::from_millis(50), reader.next_batch(1)).await;
        }
        let reader =
            stream.upgrade_aac_reader(reader, policy, xiu_codec::transcode::opus_to_aac_bridge);

        let state = {
            let mut map = self.sessions.lock().unwrap();
            if let Some(existing) = map.get(key) {
                if !existing.closing.load(Ordering::Acquire) {
                    existing.touch();
                    return Some(Arc::clone(existing));
                }
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let s = HlsSessionState::new(id);
            map.insert(key.clone(), Arc::clone(&s));
            s
        };

        let mgr = Arc::clone(self);
        let key_cloned = key.clone();
        let state_bg = Arc::clone(&state);
        tokio::spawn(async move {
            mgr.run_segmenter_session(key_cloned, reader, state_bg)
                .await;
        });

        Some(state)
    }

    async fn run_segmenter_session(
        self: &Arc<Self>,
        key: StreamKey,
        reader: RingReader,
        state: Arc<HlsSessionState>,
    ) {
        let seg_res = StreamSegmenter::new(
            key.clone(),
            Arc::clone(&self.hub),
            &self.config,
            self.s3_client.clone(),
            Arc::clone(&state),
        );
        match seg_res {
            Ok(mut segmenter) => {
                if let Err(err) = segmenter.run(reader, self.config.mode).await {
                    log::warn!("hls segmenter error for {key}: {err}");
                }
                let _ = segmenter.finish().await;
            }
            Err(err) => {
                log::error!("failed to init hls segmenter for {key}: {err}");
            }
        }

        state.closing.store(true, Ordering::Release);
        {
            let mut map = self.sessions.lock().unwrap();
            if map.get(&key).is_some_and(|cur| cur.id == state.id) {
                map.remove(&key);
            }
        }
        state.ready_notify.notify_waiters();
    }
}

struct StreamSegmenter {
    key: StreamKey,
    hub: Arc<Hub>,
    ts_muxer: TsMuxer,
    video_pid: Option<u16>,
    video_codec: Option<VideoCodec>,
    audio_pid: u16,
    m3u8: M3u8,
    video_cfg: Option<Arc<VideoCodecConfig>>,
    audio_cfg: Option<Arc<AudioCodecConfig>>,
    seg_start_dts_us: Option<i64>,
    last_dts_us: i64,
    has_packets_in_seg: bool,
    has_seen_video: bool,
    fragment_us: i64,
    aof_ratio: i64,
    need_record: bool,
    stream_closed: bool,
    state: Arc<HlsSessionState>,
}

impl StreamSegmenter {
    fn new(
        key: StreamKey,
        hub: Arc<Hub>,
        cfg: &HlsRemuxerConfig,
        s3_client: Option<S3Client>,
        state: Arc<HlsSessionState>,
    ) -> Result<Self, MediaError> {
        let mut ts_muxer = TsMuxer::new();
        let audio_pid = ts_muxer.add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())?;

        let fragment_secs = cfg.fragment.unwrap_or(2).max(1);
        let aof_ratio = cfg.aof_ratio.unwrap_or(5).max(1);
        let m3u8 = M3u8::new(fragment_secs, key.app(), key.stream(), cfg, s3_client)?;

        Ok(Self {
            key,
            hub,
            ts_muxer,
            video_pid: None,
            video_codec: None,
            audio_pid,
            m3u8,
            video_cfg: None,
            audio_cfg: None,
            seg_start_dts_us: None,
            last_dts_us: 0,
            has_packets_in_seg: false,
            has_seen_video: false,
            fragment_us: fragment_secs * 1_000_000,
            aof_ratio,
            need_record: cfg.need_record,
            stream_closed: false,
            state,
        })
    }

    fn ensure_video_pid(&mut self, codec: VideoCodec) -> Result<Option<u16>, MediaError> {
        if self.video_codec == Some(codec) {
            return Ok(self.video_pid);
        }
        if self.video_pid.is_some() {
            return Ok(None);
        }
        let stream_type = match codec {
            VideoCodec::H264 => epsi_stream_type::PSI_STREAM_H264,
            VideoCodec::H265 => epsi_stream_type::PSI_STREAM_H265,
            _ => return Ok(None),
        };
        let pid = self.ts_muxer.add_stream(stream_type, BytesMut::new())?;
        self.video_pid = Some(pid);
        self.video_codec = Some(codec);
        Ok(Some(pid))
    }

    async fn run(
        &mut self,
        mut reader: RingReader,
        mode: HlsTriggerMode,
    ) -> Result<(), MediaError> {
        let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
        idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = idle_tick.tick(), if matches!(mode, HlsTriggerMode::OnDemand { .. }) => {
                    if let HlsTriggerMode::OnDemand { idle_timeout_secs } = mode {
                        let idle_ms = monotonic_ms().saturating_sub(
                            self.state.last_access_ms.load(Ordering::Relaxed)
                        );
                        if idle_ms >= idle_timeout_secs.max(1) * 1_000 {
                            log::info!("hls on-demand session idle ({idle_ms}ms) for {}, hibernating", self.key);
                            break;
                        }
                    }
                }
                batch = reader.next_batch(32) => {
                    match batch {
                        ReadBatch::TracksUpdated(cat) => {
                            if let Some(vcfg) = cat.video.as_deref() {
                                match vcfg {
                                    VideoCodecConfig::H264 { .. } => {
                                        let _ = self.ensure_video_pid(VideoCodec::H264)?;
                                    }
                                    VideoCodecConfig::H265 { .. } => {
                                        let _ = self.ensure_video_pid(VideoCodec::H265)?;
                                    }
                                    _ => {}
                                }
                            }
                            self.video_cfg = cat.video.clone();
                            self.audio_cfg = cat.audio.clone();
                        }
                        ReadBatch::Frames { items, skipped } => {
                            let mut force_discont = skipped > 0;
                            for frame in &items {
                                self.process_frame(frame, force_discont).await?;
                                force_discont = false;
                            }
                        }
                        ReadBatch::Closed => {
                            self.stream_closed = true;
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn process_frame(&mut self, frame: &MediaFrame, skipped: bool) -> Result<(), MediaError> {
        match &frame.payload {
            FramePayload::Video {
                codec: codec @ (VideoCodec::H264 | VideoCodec::H265),
                is_keyframe,
                units,
                ..
            } => {
                let Some(video_pid) = self.ensure_video_pid(*codec)? else {
                    return Ok(());
                };
                self.has_seen_video = true;
                if *is_keyframe && self.has_packets_in_seg {
                    let seg_start = self.seg_start_dts_us.unwrap_or(frame.dts_us);
                    let elapsed = frame.dts_us - seg_start;
                    let threshold = if self.state.first_ready.load(Ordering::Relaxed) {
                        self.fragment_us
                    } else {
                        (self.fragment_us / 2).max(500_000)
                    };
                    if elapsed >= threshold || skipped {
                        self.cut_segment(frame.dts_us, skipped, false).await?;
                    }
                }

                let mut payload = BytesMut::with_capacity(frame.byte_len() + 96);
                match codec {
                    VideoCodec::H264 => {
                        if *is_keyframe {
                            let has_inline_sps_pps = units.iter().any(|u| {
                                let t = u.first().map(|b| b & 0x1f).unwrap_or(0);
                                t == 7 || t == 8
                            });
                            if !has_inline_sps_pps {
                                if let Some(VideoCodecConfig::H264 { sps, pps, .. }) =
                                    self.video_cfg.as_deref()
                                {
                                    payload.extend_from_slice(&[0, 0, 0, 1]);
                                    payload.extend_from_slice(sps);
                                    payload.extend_from_slice(&[0, 0, 0, 1]);
                                    payload.extend_from_slice(pps);
                                }
                            }
                        }
                        for u in units.iter() {
                            if u.is_empty() || (u[0] & 0x1f) == 9 {
                                continue;
                            }
                            payload.extend_from_slice(&[0, 0, 0, 1]);
                            payload.extend_from_slice(u);
                        }
                    }
                    VideoCodec::H265 => {
                        if *is_keyframe {
                            let has_inline_params = units.iter().any(|u| {
                                matches!(u.first().map(|b| (b >> 1) & 0x3f), Some(32..=34))
                            });
                            if !has_inline_params {
                                if let Some(VideoCodecConfig::H265 { vps, sps, pps, .. }) =
                                    self.video_cfg.as_deref()
                                {
                                    if !vps.is_empty() {
                                        payload.extend_from_slice(&[0, 0, 0, 1]);
                                        payload.extend_from_slice(vps);
                                    }
                                    payload.extend_from_slice(&[0, 0, 0, 1]);
                                    payload.extend_from_slice(sps);
                                    payload.extend_from_slice(&[0, 0, 0, 1]);
                                    payload.extend_from_slice(pps);
                                }
                            }
                        }
                        for u in units.iter() {
                            if u.is_empty() || ((u[0] >> 1) & 0x3f) == 35 {
                                continue;
                            }
                            payload.extend_from_slice(&[0, 0, 0, 1]);
                            payload.extend_from_slice(u);
                        }
                    }
                    _ => unreachable!(),
                }
                if payload.is_empty() {
                    return Ok(());
                }

                let pts_90k = Rational::rescale(frame.pts_us, Rational::US, Rational::MPEG_90K);
                let dts_90k = Rational::rescale(frame.dts_us, Rational::US, Rational::MPEG_90K);
                let flags = if *is_keyframe { MPEG_FLAG_IDR_FRAME } else { 0 };

                self.seg_start_dts_us.get_or_insert(frame.dts_us);
                self.last_dts_us = frame.dts_us;
                self.has_packets_in_seg = true;
                self.ts_muxer
                    .write(video_pid, pts_90k, dts_90k, flags, payload)?;
            }
            FramePayload::Audio {
                codec: AudioCodec::Aac,
                data,
            } => {
                let Some(AudioCodecConfig::Aac { asc, .. }) = self.audio_cfg.as_deref() else {
                    return Ok(());
                };
                let asc = asc.clone();
                if self.has_packets_in_seg {
                    let seg_start = self.seg_start_dts_us.unwrap_or(frame.dts_us);
                    let limit = if self.has_seen_video {
                        self.fragment_us * self.aof_ratio
                    } else {
                        self.fragment_us
                    };
                    if frame.dts_us - seg_start >= limit {
                        self.cut_segment(frame.dts_us, skipped, false).await?;
                    }
                }
                let Ok(adts) = adts_frame(&asc, data) else {
                    return Ok(());
                };
                let pts_90k = Rational::rescale(frame.pts_us, Rational::US, Rational::MPEG_90K);
                let dts_90k = Rational::rescale(frame.dts_us, Rational::US, Rational::MPEG_90K);

                self.seg_start_dts_us.get_or_insert(frame.dts_us);
                self.last_dts_us = frame.dts_us;
                self.has_packets_in_seg = true;
                self.ts_muxer
                    .write(self.audio_pid, pts_90k, dts_90k, 0, adts)?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn cut_segment(
        &mut self,
        next_dts_us: i64,
        force_discontinuity: bool,
        is_eof: bool,
    ) -> Result<(), MediaError> {
        let seg_start = self.seg_start_dts_us.unwrap_or(next_dts_us);
        let duration_ms = ((next_dts_us - seg_start) / 1_000).max(100);
        let discontinuity = force_discontinuity || (next_dts_us - seg_start > 15_000_000);
        let ts_data = self.ts_muxer.get_data();

        if !ts_data.is_empty() {
            let seg_path = self
                .m3u8
                .add_segment(duration_ms, discontinuity, is_eof, ts_data)
                .await?;
            self.m3u8.refresh_playlist()?;
            self.hub.notify_hls(&self.key, &seg_path);
            self.state.first_ready.store(true, Ordering::Release);
            self.state.ready_notify.notify_waiters();
        }

        self.ts_muxer.reset();
        self.seg_start_dts_us = Some(next_dts_us);
        self.has_packets_in_seg = false;
        Ok(())
    }

    async fn finish(&mut self) -> Result<(), MediaError> {
        if self.stream_closed && self.need_record && self.has_packets_in_seg {
            let _ = self.cut_segment(self.last_dts_us, false, true).await;
        }
        self.state.closing.store(true, Ordering::Release);
        self.m3u8.clear().await
    }
}
