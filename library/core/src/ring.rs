use arc_swap::ArcSwap;
use parking_lot::RwLock;
use smallvec::SmallVec;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

use crate::media::{AudioCodecConfig, SharedFrame, VideoCodecConfig};

pub const DEFAULT_RING_CAPACITY: usize = 2048;
pub const DEFAULT_MERGED_WRITE_MS: u64 = 100;
const IDLE_CLOSED_BIT: usize = 1usize << (usize::BITS - 1);
const GOP_CACHE_UNINIT: u8 = 2;
const MERGED_WRITE_UNINIT: u64 = u64::MAX;

static GOP_CACHE_STATE: AtomicU8 = AtomicU8::new(GOP_CACHE_UNINIT);
static MERGED_WRITE_MS_STATE: AtomicU64 = AtomicU64::new(MERGED_WRITE_UNINIT);

#[derive(Clone, Default, Debug)]
pub struct TrackCatalog {
    pub version: u64,
    pub video: Option<Arc<VideoCodecConfig>>,
    pub audio: Option<Arc<AudioCodecConfig>>,
    pub metadata: Option<SharedFrame>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LagPolicy {
    RealTime { max_lag_frames: u64 },
    LiveSmooth { initial_gops: usize },
}

type RingSlot = RwLock<Option<(u64, SharedFrame)>>;

pub struct GopRingBuffer {
    capacity: usize,
    mask: usize,
    slots: Box<[RingSlot]>,
    write_seq: AtomicU64,
    evicted_seq: AtomicU64,
    recent_gop_seqs: RwLock<SmallVec<[u64; 8]>>,
    pub tracks: ArcSwap<TrackCatalog>,
    notify: Notify,
    idle_notify: Arc<Notify>,
    closed: AtomicBool,
    readers: AtomicUsize,
    pub in_bytes: AtomicU64,
    pub in_frames: AtomicU64,
    pub out_bytes: Arc<AtomicU64>,
    pub out_frames: Arc<AtomicU64>,
}

impl GopRingBuffer {
    pub fn new(capacity_pow2: usize) -> Arc<Self> {
        Self::with_egress(
            capacity_pow2,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        )
    }

    pub(crate) fn with_egress(
        capacity_pow2: usize,
        out_bytes: Arc<AtomicU64>,
        out_frames: Arc<AtomicU64>,
    ) -> Arc<Self> {
        let cap = capacity_pow2.max(8).next_power_of_two();
        let slots = (0..cap)
            .map(|_| RwLock::new(None))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Arc::new(Self {
            capacity: cap,
            mask: cap - 1,
            slots,
            write_seq: AtomicU64::new(0),
            evicted_seq: AtomicU64::new(0),
            recent_gop_seqs: RwLock::new(SmallVec::new()),
            tracks: ArcSwap::from_pointee(TrackCatalog::default()),
            notify: Notify::new(),
            idle_notify: Arc::new(Notify::new()),
            closed: AtomicBool::new(false),
            readers: AtomicUsize::new(0),
            in_bytes: AtomicU64::new(0),
            in_frames: AtomicU64::new(0),
            out_bytes,
            out_frames,
        })
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn idle_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.idle_notify)
    }

    fn update_tracks(&self, mut f: impl FnMut(&mut TrackCatalog)) {
        self.tracks.rcu(|c| {
            let mut next = (**c).clone();
            next.version += 1;
            f(&mut next);
            next
        });
        self.notify.notify_waiters();
    }

    pub fn set_video_config(&self, cfg: VideoCodecConfig) {
        if self.tracks.load().video.as_deref() != Some(&cfg) {
            let cfg = Arc::new(cfg);
            self.update_tracks(|c| c.video = Some(Arc::clone(&cfg)));
        }
    }

    pub fn set_audio_config(&self, cfg: AudioCodecConfig) {
        if self.tracks.load().audio.as_deref() != Some(&cfg) {
            let cfg = Arc::new(cfg);
            self.update_tracks(|c| c.audio = Some(Arc::clone(&cfg)));
        }
    }

    pub fn set_metadata(&self, metadata: SharedFrame) {
        let unchanged = self
            .tracks
            .load()
            .metadata
            .as_ref()
            .is_some_and(|m| Arc::ptr_eq(m, &metadata));
        if !unchanged {
            self.update_tracks(|c| c.metadata = Some(Arc::clone(&metadata)));
        }
    }

    pub fn push(&self, frame: SharedFrame) {
        let seq = self.write_seq.load(Ordering::Relaxed);
        self.in_bytes
            .fetch_add(frame.byte_len() as u64, Ordering::Relaxed);
        self.in_frames.fetch_add(1, Ordering::Relaxed);

        let no_readers = self.reader_count() == 0;
        if no_readers && !default_gop_cache_enabled() {
            // 0-GOP cache mode: drop idle frames immediately without retaining payloads.
            self.write_seq.store(seq + 1, Ordering::Release);
            return;
        }

        let mut evict_before: Option<u64> = None;
        if frame.is_video_keyframe() {
            let mut gops = self.recent_gop_seqs.write();
            if gops.len() >= 4 {
                gops.remove(0);
            }
            gops.push(seq);
            // Release aged frame payloads promptly so multi-stream ingest does not retain
            // 20-30s of history per idle stream:
            // - When no readers are attached, retain only the current GOP (starting at `seq`),
            //   matching SRS `gop_cache on` (1 GOP).
            // - When readers are attached, retain up to 4 GOPs (~8s) and evict anything older.
            if no_readers {
                evict_before = Some(seq);
            } else if gops.len() >= 4 {
                evict_before = Some(gops[0]);
            }
        }
        *self.slots[(seq as usize) & self.mask].write() = Some((seq, frame));
        self.write_seq.store(seq + 1, Ordering::Release);
        self.notify.notify_waiters();

        if let Some(target) = evict_before {
            let min_live = (seq + 1).saturating_sub(self.capacity as u64);
            let mut cur = self.evicted_seq.load(Ordering::Relaxed).max(min_live);
            if target > cur {
                while cur < target {
                    let mut slot = self.slots[(cur as usize) & self.mask].write();
                    if let Some((slot_seq, _)) = *slot {
                        if slot_seq < target {
                            *slot = None;
                        }
                    }
                    cur += 1;
                }
                self.evicted_seq.store(target, Ordering::Relaxed);
            }
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Atomically marks the ring closed if and only if active reader count is 0.
    pub fn try_close_if_idle(&self) -> bool {
        let idle = self
            .readers
            .compare_exchange(0, IDLE_CLOSED_BIT, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if idle {
            self.close();
        }
        idle
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    #[inline]
    pub fn reader_count(&self) -> usize {
        self.readers.load(Ordering::Acquire) & !IDLE_CLOSED_BIT
    }

    pub fn subscribe(self: &Arc<Self>, policy: LagPolicy) -> RingReader {
        self.readers.fetch_add(1, Ordering::AcqRel);
        self.build_reader(policy, true)
    }

    pub(crate) fn subscribe_internal(self: &Arc<Self>, policy: LagPolicy) -> RingReader {
        self.readers.fetch_add(1, Ordering::AcqRel);
        self.build_reader(policy, false)
    }

    /// Subscribes only if the ring has not been closed or idle-retired.
    pub fn try_subscribe(self: &Arc<Self>, policy: LagPolicy) -> Option<RingReader> {
        let mut cur = self.readers.load(Ordering::Acquire);
        loop {
            if (cur & IDLE_CLOSED_BIT) != 0 || self.is_closed() {
                return None;
            }
            match self.readers.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(self.build_reader(policy, true)),
                Err(actual) => cur = actual,
            }
        }
    }

    fn build_reader(self: &Arc<Self>, policy: LagPolicy, track_egress: bool) -> RingReader {
        let head = self.write_seq.load(Ordering::Acquire);
        let min_valid = head.saturating_sub(self.capacity as u64);
        let gops = self.recent_gop_seqs.read();
        let start_seq = match policy {
            LagPolicy::LiveSmooth { initial_gops } if initial_gops > 0 && !gops.is_empty() => {
                gops[gops.len().saturating_sub(initial_gops)].max(min_valid)
            }
            _ => gops
                .last()
                .copied()
                .map(|s| s.max(min_valid))
                .unwrap_or(head),
        };
        drop(gops);
        RingReader {
            ring: Arc::clone(self),
            cursor: start_seq,
            seen_version: 0,
            policy,
            track_egress,
            delivered_any_batch: false,
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum ReadBatch {
    TracksUpdated(Arc<TrackCatalog>),
    Frames {
        items: SmallVec<[SharedFrame; 32]>,
        skipped: u64,
    },
    Closed,
}

/// Sets whether `GopRingBuffer` retains the latest GOP when no readers are attached.
///
/// Typically called once at process startup from `[runtime].gop_cache` / `XIU_GOP_CACHE`.
pub fn configure_gop_cache(enabled: bool) {
    GOP_CACHE_STATE.store(u8::from(enabled), Ordering::Relaxed);
}

/// Controls whether `GopRingBuffer` retains the latest GOP when no readers are attached.
///
/// Defaults to `true` unless overridden via [`configure_gop_cache`] or `XIU_GOP_CACHE=0|false|off|no`.
pub fn default_gop_cache_enabled() -> bool {
    match GOP_CACHE_STATE.load(Ordering::Relaxed) {
        0 => false,
        1 => true,
        _ => {
            let enabled = !matches!(
                std::env::var("XIU_GOP_CACHE")
                    .ok()
                    .as_deref()
                    .map(str::trim),
                Some("0" | "false" | "off" | "no")
            );
            let _ = GOP_CACHE_STATE.compare_exchange(
                GOP_CACHE_UNINIT,
                u8::from(enabled),
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            GOP_CACHE_STATE.load(Ordering::Relaxed) != 0
        }
    }
}

/// Sets the default merged-write coalescing window for TCP egress protocols (HTTP-FLV / RTMP / RTSP).
///
/// Typically called once at process startup from `[runtime].merged_write_ms` / `XIU_MERGED_WRITE_MS`.
pub fn configure_merged_write_window(window: Duration) {
    let ms = window.as_millis().min((MERGED_WRITE_UNINIT - 1) as u128) as u64;
    MERGED_WRITE_MS_STATE.store(ms, Ordering::Relaxed);
}

/// Default merged-write coalescing window for TCP egress protocols (HTTP-FLV / RTMP / RTSP).
///
/// Defaults to `100` ms unless overridden via [`configure_merged_write_window`] or
/// `XIU_MERGED_WRITE_MS` (set to `0` to disable coalescing).
/// Matches the SRS `mw_latency` principle at a much tighter latency budget: reduces per-frame
/// `Notify` thundering-herd wakeups and `writev` syscalls by ~7-8x while keeping TTFF untouched.
pub fn default_merged_write_window() -> Duration {
    let cached = MERGED_WRITE_MS_STATE.load(Ordering::Relaxed);
    if cached != MERGED_WRITE_UNINIT {
        return Duration::from_millis(cached);
    }
    let ms = std::env::var("XIU_MERGED_WRITE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MERGED_WRITE_MS)
        .min(MERGED_WRITE_UNINIT - 1);
    let _ = MERGED_WRITE_MS_STATE.compare_exchange(
        MERGED_WRITE_UNINIT,
        ms,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    Duration::from_millis(MERGED_WRITE_MS_STATE.load(Ordering::Relaxed))
}

pub struct RingReader {
    ring: Arc<GopRingBuffer>,
    cursor: u64,
    seen_version: u64,
    policy: LagPolicy,
    track_egress: bool,
    delivered_any_batch: bool,
}

impl Drop for RingReader {
    fn drop(&mut self) {
        let prev = self.ring.readers.fetch_sub(1, Ordering::AcqRel);
        if (prev & !IDLE_CLOSED_BIT) == 1 {
            self.ring.idle_notify.notify_waiters();
        }
    }
}

impl RingReader {
    #[inline]
    pub fn tracks(&self) -> Arc<TrackCatalog> {
        self.ring.tracks.load_full()
    }

    /// Creates a fresh cursor on the same underlying ring buffer (e.g. starting at the latest GOP keyframe).
    #[inline]
    pub fn resubscribe(&self, policy: LagPolicy) -> Option<RingReader> {
        self.ring.try_subscribe(policy)
    }
    pub async fn next_batch(&mut self, max_batch: usize) -> ReadBatch {
        let batch_cap = max_batch.max(1) as u64;
        let cap_u64 = self.ring.capacity as u64;
        let margin = (cap_u64 / 8).clamp(1, 32);
        let keep_window = cap_u64.saturating_sub(margin / 2).max(1);

        loop {
            let notified = self.ring.notify.notified();
            let snap = self.ring.tracks.load_full();
            if snap.version != self.seen_version && snap.version > 0 {
                self.seen_version = snap.version;
                return ReadBatch::TracksUpdated(snap);
            }

            let head = self.ring.write_seq.load(Ordering::Acquire);
            if self.cursor < head {
                let mut skipped = 0;
                let max_lag = match self.policy {
                    LagPolicy::RealTime { max_lag_frames } => max_lag_frames.min(cap_u64 - 1),
                    LagPolicy::LiveSmooth { .. } => cap_u64.saturating_sub(margin),
                };
                if head - self.cursor > max_lag {
                    let min_valid = head.saturating_sub(keep_window);
                    let jump = self
                        .ring
                        .recent_gop_seqs
                        .read()
                        .last()
                        .copied()
                        .filter(|&s| s >= min_valid && s > self.cursor)
                        .unwrap_or(min_valid);
                    skipped = jump.saturating_sub(self.cursor);
                    self.cursor = jump;
                }

                let mut items: SmallVec<[SharedFrame; 32]> = SmallVec::new();
                let limit = head.min(self.cursor + batch_cap);
                while self.cursor < limit {
                    let slot = self.ring.slots[(self.cursor as usize) & self.ring.mask].read();
                    match *slot {
                        Some((seq, ref f)) if seq == self.cursor => items.push(Arc::clone(f)),
                        _ => skipped += 1,
                    }
                    self.cursor += 1;
                }
                if !items.is_empty() {
                    if self.track_egress {
                        let bytes: u64 = items.iter().map(|f| f.byte_len() as u64).sum();
                        self.ring.out_bytes.fetch_add(bytes, Ordering::Relaxed);
                        self.ring
                            .out_frames
                            .fetch_add(items.len() as u64, Ordering::Relaxed);
                    }
                    self.delivered_any_batch = true;
                    return ReadBatch::Frames { items, skipped };
                }
            }

            if self.ring.closed.load(Ordering::Acquire) {
                return ReadBatch::Closed;
            }
            notified.await;
        }
    }

    /// Reads a batch of frames with optional steady-state merged-write coalescing.
    ///
    /// - Initial GOP / first batch is always returned immediately (zero TTFF penalty).
    /// - `TracksUpdated` and `Closed` are always returned immediately.
    /// - In steady-state live delivery, if the first batch is smaller than `min_bytes` and
    ///   `max_batch`, sleeps for `window` so subsequent frames accumulate in the ring buffer
    ///   without per-frame `Notify` wakeups, then drains all newly arrived frames in one batch.
    pub async fn next_batch_coalesced(
        &mut self,
        max_batch: usize,
        window: Duration,
        min_bytes: usize,
    ) -> ReadBatch {
        let was_first = !self.delivered_any_batch;
        let first = self.next_batch(max_batch).await;
        if was_first || window.is_zero() {
            return first;
        }

        let (mut items, mut skipped) = match first {
            ReadBatch::Frames { items, skipped } => (items, skipped),
            other => return other,
        };

        let batch_cap = max_batch.max(1);
        let mut total_bytes: usize = items.iter().map(|f| f.byte_len()).sum();
        if items.len() >= batch_cap || total_bytes >= min_bytes {
            return ReadBatch::Frames { items, skipped };
        }

        // Sleep briefly to coalesce multiple frames (eliminates per-frame Notify thundering herd).
        tokio::time::sleep(window).await;

        // If tracks updated while sleeping, flush current items now; next call delivers TracksUpdated.
        if self.ring.tracks.load().version != self.seen_version {
            return ReadBatch::Frames { items, skipped };
        }

        let head = self.ring.write_seq.load(Ordering::Acquire);
        if self.cursor < head {
            let remaining = (batch_cap - items.len()) as u64;
            let limit = head.min(self.cursor + remaining);
            let mut added_bytes: u64 = 0;
            let mut added_frames: u64 = 0;
            while self.cursor < limit {
                let slot = self.ring.slots[(self.cursor as usize) & self.ring.mask].read();
                match *slot {
                    Some((seq, ref f)) if seq == self.cursor => {
                        let b = f.byte_len();
                        added_bytes += b as u64;
                        total_bytes += b;
                        added_frames += 1;
                        items.push(Arc::clone(f));
                    }
                    _ => skipped += 1,
                }
                self.cursor += 1;
                if total_bytes >= min_bytes {
                    break;
                }
            }
            if self.track_egress && added_frames > 0 {
                self.ring
                    .out_bytes
                    .fetch_add(added_bytes, Ordering::Relaxed);
                self.ring
                    .out_frames
                    .fetch_add(added_frames, Ordering::Relaxed);
            }
        }

        ReadBatch::Frames { items, skipped }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{FramePayload, MediaFrame, VideoCodec};
    use bytes::Bytes;
    use parking_lot::Mutex;

    static CONFIG_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn make_video_frame(dts_us: i64, is_keyframe: bool, payload_len: usize) -> SharedFrame {
        let unit = Bytes::from(vec![0u8; payload_len]);
        Arc::new(MediaFrame {
            dts_us,
            pts_us: dts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H264,
                is_keyframe,
                units: Arc::from([unit]),
                total_bytes: payload_len,
            },
        })
    }

    #[test]
    fn gop_ring_evicts_previous_gop_when_idle() {
        let _guard = CONFIG_TEST_LOCK.lock();
        configure_gop_cache(true);

        let ring = GopRingBuffer::new(32);
        // Push GOP 1: keyframe (seq 0) + 2 inter frames (seq 1, 2)
        ring.push(make_video_frame(0, true, 128));
        ring.push(make_video_frame(33_000, false, 64));
        ring.push(make_video_frame(66_000, false, 64));

        // Push GOP 2: keyframe (seq 3) -> should evict seq 0..3 since no readers attached
        ring.push(make_video_frame(100_000, true, 128));

        for seq in 0..3 {
            assert!(
                ring.slots[seq & ring.mask].read().is_none(),
                "slot {seq} should be evicted when new GOP arrives with 0 readers"
            );
        }
        assert!(ring.slots[3 & ring.mask].read().is_some());
    }

    #[test]
    fn gop_ring_zero_gop_cache_drops_idle_frames() {
        let _guard = CONFIG_TEST_LOCK.lock();
        configure_gop_cache(false);

        let ring = GopRingBuffer::new(16);
        ring.push(make_video_frame(0, true, 128));
        ring.push(make_video_frame(33_000, false, 64));

        assert!(ring.slots[0].read().is_none());
        assert!(ring.slots[1].read().is_none());

        // Restore default
        configure_gop_cache(true);
    }

    #[test]
    fn configure_runtime_helpers_override_defaults() {
        let _guard = CONFIG_TEST_LOCK.lock();
        configure_merged_write_window(Duration::from_millis(25));
        assert_eq!(default_merged_write_window(), Duration::from_millis(25));
        configure_merged_write_window(Duration::from_millis(DEFAULT_MERGED_WRITE_MS));
        assert_eq!(
            default_merged_write_window(),
            Duration::from_millis(DEFAULT_MERGED_WRITE_MS)
        );
    }
}
