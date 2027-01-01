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
const IDLE_RETAINED_GOPS: usize = 3;
const ACTIVE_TRACKED_GOPS: usize = 8;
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

        if self.reader_count() == 0 && !default_gop_cache_enabled() {
            // 0-GOP cache mode: drop idle frames immediately and purge any leftover history.
            if self.evicted_seq.load(Ordering::Relaxed) < seq {
                let mut gops = self.recent_gop_seqs.write();
                if self.reader_count() == 0 {
                    gops.clear();
                    drop(gops);
                    self.evict_up_to(seq);
                }
            }
            self.evicted_seq.fetch_max(seq + 1, Ordering::AcqRel);
            self.write_seq.store(seq + 1, Ordering::Release);
            return;
        }

        let mut evict_before: Option<u64> = None;
        if frame.is_video_keyframe() {
            let mut gops = self.recent_gop_seqs.write();
            let no_readers = self.reader_count() == 0;
            if no_readers && !default_gop_cache_enabled() {
                gops.clear();
                drop(gops);
                self.evict_up_to(seq);
                self.evicted_seq.fetch_max(seq + 1, Ordering::AcqRel);
                self.write_seq.store(seq + 1, Ordering::Release);
                return;
            }
            let max_gops = if no_readers {
                IDLE_RETAINED_GOPS
            } else {
                ACTIVE_TRACKED_GOPS
            };
            if gops.len() >= max_gops {
                let drop_count = gops.len() + 1 - max_gops;
                gops.drain(..drop_count);
            }
            gops.push(seq);
            // Release aged frame payloads promptly when idle so multi-stream ingest does not
            // retain 20-30s of history per idle stream, while keeping 3 GOPs so on-demand /
            // eager HLS can cut its first segment immediately without waiting for another IDR.
            if no_readers {
                evict_before = Some(gops[0]);
            }
        }
        *self.slots[(seq as usize) & self.mask].write() = Some((seq, frame));
        self.write_seq.store(seq + 1, Ordering::Release);
        self.notify.notify_waiters();

        if let Some(target) = evict_before {
            self.evict_up_to(target);
        }
    }

    fn evict_up_to(&self, target: u64) {
        let prev = self.evicted_seq.fetch_max(target, Ordering::AcqRel);
        if target <= prev {
            return;
        }
        let min_scan = target.saturating_sub(self.capacity as u64);
        let mut cur = prev.max(min_scan);
        while cur < target {
            let mut slot = self.slots[(cur as usize) & self.mask].write();
            if let Some((slot_seq, _)) = *slot {
                if slot_seq < target {
                    *slot = None;
                }
            }
            cur += 1;
        }
    }

    fn on_became_idle(&self) {
        let mut gops = self.recent_gop_seqs.write();
        if self.reader_count() != 0 {
            return;
        }
        if !default_gop_cache_enabled() {
            let head = self.write_seq.load(Ordering::Acquire);
            gops.clear();
            drop(gops);
            self.evict_up_to(head);
        } else if gops.len() > IDLE_RETAINED_GOPS {
            let drop_count = gops.len() - IDLE_RETAINED_GOPS;
            gops.drain(..drop_count);
            let target = gops[0];
            drop(gops);
            self.evict_up_to(target);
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
        let evicted = self.evicted_seq.load(Ordering::Acquire);
        let min_valid = head.saturating_sub(self.capacity as u64).max(evicted);
        let gops = self.recent_gop_seqs.read();
        let start_seq = match policy {
            LagPolicy::LiveSmooth { initial_gops } if initial_gops > 0 => gops
                .iter()
                .rev()
                .take(initial_gops)
                .rev()
                .copied()
                .find(|&s| s >= min_valid)
                .unwrap_or(head),
            _ => gops
                .last()
                .copied()
                .filter(|&s| s >= min_valid)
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
            pending_skipped: 0,
            coalesce: None,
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

/// Sets whether `GopRingBuffer` retains recent GOPs when no readers are attached.
///
/// Typically called once at process startup from `[runtime].gop_cache` / `XIU_GOP_CACHE`.
pub fn configure_gop_cache(enabled: bool) {
    GOP_CACHE_STATE.store(u8::from(enabled), Ordering::Relaxed);
}

/// Controls whether `GopRingBuffer` retains recent GOPs when no readers are attached.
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

struct CoalesceState {
    items: SmallVec<[SharedFrame; 32]>,
    skipped: u64,
    total_bytes: usize,
    deadline: tokio::time::Instant,
}

pub struct RingReader {
    ring: Arc<GopRingBuffer>,
    cursor: u64,
    seen_version: u64,
    policy: LagPolicy,
    track_egress: bool,
    delivered_any_batch: bool,
    pending_skipped: u64,
    coalesce: Option<CoalesceState>,
}

impl Drop for RingReader {
    fn drop(&mut self) {
        let prev = self.ring.readers.fetch_sub(1, Ordering::AcqRel);
        if (prev & !IDLE_CLOSED_BIT) == 1 {
            self.ring.on_became_idle();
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
        let batch_cap_usize = max_batch.max(1);
        if let Some(pending) = self.coalesce.take() {
            return self.finish_coalesced(pending, batch_cap_usize, None);
        }

        let batch_cap = batch_cap_usize as u64;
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
                let evicted = self.ring.evicted_seq.load(Ordering::Acquire);
                let min_valid = head.saturating_sub(keep_window).max(evicted);
                let max_lag = match self.policy {
                    LagPolicy::RealTime { max_lag_frames } => max_lag_frames.min(cap_u64 - 1),
                    LagPolicy::LiveSmooth { .. } => cap_u64.saturating_sub(margin),
                };
                if head - self.cursor > max_lag {
                    let jump = self
                        .ring
                        .recent_gop_seqs
                        .read()
                        .last()
                        .copied()
                        .filter(|&s| s >= min_valid && s > self.cursor)
                        .unwrap_or_else(|| min_valid.max(self.cursor));
                    self.pending_skipped += jump.saturating_sub(self.cursor);
                    self.cursor = jump;
                } else if self.cursor < min_valid {
                    let jump = self
                        .ring
                        .recent_gop_seqs
                        .read()
                        .iter()
                        .copied()
                        .find(|&s| s >= min_valid && s > self.cursor)
                        .unwrap_or(min_valid);
                    self.pending_skipped += jump.saturating_sub(self.cursor);
                    self.cursor = jump;
                }

                let mut items: SmallVec<[SharedFrame; 32]> = SmallVec::new();
                let limit = head.min(self.cursor + batch_cap);
                while self.cursor < limit {
                    let slot = self.ring.slots[(self.cursor as usize) & self.ring.mask].read();
                    match *slot {
                        Some((seq, ref f)) if seq == self.cursor => items.push(Arc::clone(f)),
                        _ => self.pending_skipped += 1,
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
                    let skipped = std::mem::take(&mut self.pending_skipped);
                    return ReadBatch::Frames { items, skipped };
                }
                if self.cursor < head {
                    continue;
                }
            }

            if self.ring.closed.load(Ordering::Acquire) {
                return ReadBatch::Closed;
            }
            notified.await;
        }
    }

    /// Reads a batch of frames with cancel-safe steady-state merged-write coalescing.
    ///
    /// - Initial GOP / first batch is always returned immediately (zero TTFF penalty).
    /// - `TracksUpdated` and `Closed` are always returned immediately.
    /// - In steady-state live delivery, if the first batch is smaller than `min_bytes` and
    ///   `max_batch`, retains the popped batch in `self` across `tokio::select!` cancellations
    ///   until the coalescing deadline expires, then drains newly arrived frames in one batch.
    pub async fn next_batch_coalesced(
        &mut self,
        max_batch: usize,
        window: Duration,
        min_bytes: usize,
    ) -> ReadBatch {
        let batch_cap = max_batch.max(1);

        if self.coalesce.is_none() {
            let was_first = !self.delivered_any_batch;
            let first = self.next_batch(batch_cap).await;
            if was_first || window.is_zero() {
                return first;
            }
            let (items, skipped) = match first {
                ReadBatch::Frames { items, skipped } => (items, skipped),
                other => return other,
            };
            let total_bytes: usize = items.iter().map(|f| f.byte_len()).sum();
            if items.len() >= batch_cap || total_bytes >= min_bytes {
                return ReadBatch::Frames { items, skipped };
            }
            self.coalesce = Some(CoalesceState {
                items,
                skipped,
                total_bytes,
                deadline: tokio::time::Instant::now() + window,
            });
        } else if window.is_zero() {
            let pending = self.coalesce.take().unwrap();
            return self.finish_coalesced(pending, batch_cap, Some(min_bytes));
        }

        let deadline = self.coalesce.as_ref().unwrap().deadline;
        if self.ring.tracks.load().version == self.seen_version
            && !self.ring.is_closed()
            && tokio::time::Instant::now() < deadline
        {
            let mut pending = self.coalesce.take().unwrap();
            self.drain_more_into(
                &mut pending.items,
                &mut pending.skipped,
                &mut pending.total_bytes,
                batch_cap,
                Some(min_bytes),
            );
            if pending.items.len() >= batch_cap || pending.total_bytes >= min_bytes {
                return ReadBatch::Frames {
                    items: pending.items,
                    skipped: pending.skipped,
                };
            }
            self.coalesce = Some(pending);
            tokio::time::sleep_until(deadline).await;
        }

        let pending = self.coalesce.take().unwrap();
        self.finish_coalesced(pending, batch_cap, Some(min_bytes))
    }

    fn finish_coalesced(
        &mut self,
        mut pending: CoalesceState,
        batch_cap: usize,
        min_bytes_limit: Option<usize>,
    ) -> ReadBatch {
        self.drain_more_into(
            &mut pending.items,
            &mut pending.skipped,
            &mut pending.total_bytes,
            batch_cap,
            min_bytes_limit,
        );
        ReadBatch::Frames {
            items: pending.items,
            skipped: pending.skipped,
        }
    }

    fn drain_more_into(
        &mut self,
        items: &mut SmallVec<[SharedFrame; 32]>,
        skipped: &mut u64,
        total_bytes: &mut usize,
        batch_cap: usize,
        min_bytes_limit: Option<usize>,
    ) {
        if items.len() >= batch_cap {
            return;
        }
        if let Some(min_b) = min_bytes_limit {
            if *total_bytes >= min_b {
                return;
            }
        }
        // Flush pre-change frames immediately; next call will deliver TracksUpdated.
        if self.ring.tracks.load().version != self.seen_version {
            return;
        }

        let head = self.ring.write_seq.load(Ordering::Acquire);
        if self.cursor >= head {
            return;
        }

        let cap_u64 = self.ring.capacity as u64;
        let margin = (cap_u64 / 8).clamp(1, 32);
        let keep_window = cap_u64.saturating_sub(margin / 2).max(1);
        let evicted = self.ring.evicted_seq.load(Ordering::Acquire);
        let min_valid = head.saturating_sub(keep_window).max(evicted);
        if self.cursor < min_valid {
            let jump = self
                .ring
                .recent_gop_seqs
                .read()
                .iter()
                .copied()
                .find(|&s| s >= min_valid && s > self.cursor)
                .unwrap_or(min_valid);
            *skipped += jump.saturating_sub(self.cursor);
            self.cursor = jump;
        }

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
                    *total_bytes += b;
                    added_frames += 1;
                    items.push(Arc::clone(f));
                }
                _ => *skipped += 1,
            }
            self.cursor += 1;
            if let Some(min_b) = min_bytes_limit {
                if *total_bytes >= min_b {
                    break;
                }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{FramePayload, MediaFrame, VideoCodec};
    use bytes::Bytes;

    static CONFIG_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    fn gop_ring_evicts_aged_gops_beyond_three_when_idle() {
        let _guard = CONFIG_TEST_LOCK.blocking_lock();
        configure_gop_cache(true);

        let ring = GopRingBuffer::new(32);
        // Push 3 GOPs (seq 0..3, 3..6, 6..9): all 3 retained for instant HLS first-segment cut.
        for gop_idx in 0..3_i64 {
            let base = gop_idx * 100_000;
            ring.push(make_video_frame(base, true, 128));
            ring.push(make_video_frame(base + 33_000, false, 64));
            ring.push(make_video_frame(base + 66_000, false, 64));
        }
        assert!(ring.slots[0].read().is_some());

        // Push GOP 4 keyframe (seq 9) -> should evict GOP 1 (seq 0..3) and prune recent_gop_seqs.
        ring.push(make_video_frame(300_000, true, 128));

        for seq in 0..3 {
            assert!(
                ring.slots[seq & ring.mask].read().is_none(),
                "slot {seq} should be evicted once 4th GOP arrives while idle"
            );
        }
        for seq in 3..=9 {
            assert!(
                ring.slots[seq & ring.mask].read().is_some(),
                "slot {seq} in latest 3 GOPs should remain cached"
            );
        }
        assert_eq!(ring.recent_gop_seqs.read().as_slice(), &[3, 6, 9]);
        assert_eq!(ring.evicted_seq.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn idle_gop_eviction_never_stalls_reader_across_batch_boundary() {
        let _guard = CONFIG_TEST_LOCK.lock().await;
        configure_gop_cache(true);

        let ring = GopRingBuffer::new(512);
        // Push 4 GOPs of 64 frames each (exceeding max_batch = 32) with 0 readers.
        for g in 0..4_i64 {
            ring.push(make_video_frame(g * 1_000, true, 128));
            for f in 1..64_i64 {
                ring.push(make_video_frame(g * 1_000 + f, false, 64));
            }
        }

        let mut reader = ring.subscribe(LagPolicy::LiveSmooth { initial_gops: 3 });
        let batch = tokio::time::timeout(Duration::from_millis(50), reader.next_batch(32))
            .await
            .expect("cached GOPs must be readable immediately without waiting for new frames");
        match batch {
            ReadBatch::Frames { items, .. } => {
                assert_eq!(items.len(), 32);
                assert_eq!(items[0].dts_us, 1_000);
            }
            other => panic!("expected cached frames, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn coalesced_batch_is_cancel_safe_across_select() {
        let _guard = CONFIG_TEST_LOCK.lock().await;
        configure_gop_cache(true);

        // 1) Resuming with `next_batch_coalesced` after multiple `select!` cancellations
        let ring = GopRingBuffer::new(128);
        let mut reader = ring.subscribe(LagPolicy::LiveSmooth { initial_gops: 2 });
        ring.push(make_video_frame(0, true, 64));
        assert!(matches!(reader.next_batch(32).await, ReadBatch::Frames { .. }));

        ring.push(make_video_frame(1, true, 64));
        for _ in 0..2 {
            tokio::select! {
                biased;
                _ = reader.next_batch_coalesced(32, Duration::from_millis(100), 32 * 1024) => {
                    panic!("coalesced read should still be waiting on original deadline");
                }
                _ = tokio::time::sleep(Duration::from_millis(2)) => {}
            }
        }

        ring.push(make_video_frame(2, false, 64));
        ring.close();

        match reader.next_batch_coalesced(32, Duration::from_millis(100), 32 * 1024).await {
            ReadBatch::Frames { items, .. } => {
                let dts: Vec<i64> = items.iter().map(|f| f.dts_us).collect();
                assert_eq!(dts, vec![1, 2], "cancelled frame 1 must not be dropped");
            }
            other => panic!("expected frames [1, 2], got {other:?}"),
        }
        assert!(matches!(reader.next_batch(32).await, ReadBatch::Closed));

        // 2) Resuming with plain `next_batch` after `next_batch_coalesced` cancellation
        let ring2 = GopRingBuffer::new(128);
        let mut reader2 = ring2.subscribe(LagPolicy::LiveSmooth { initial_gops: 2 });
        ring2.push(make_video_frame(0, true, 64));
        assert!(matches!(reader2.next_batch(32).await, ReadBatch::Frames { .. }));
        ring2.push(make_video_frame(1, true, 64));
        tokio::select! {
            biased;
            _ = reader2.next_batch_coalesced(32, Duration::from_millis(100), 32 * 1024) => panic!(),
            _ = tokio::time::sleep(Duration::from_millis(1)) => {}
        }
        ring2.push(make_video_frame(2, true, 64));
        ring2.close();
        match reader2.next_batch(32).await {
            ReadBatch::Frames { items, .. } => {
                let dts: Vec<i64> = items.iter().map(|f| f.dts_us).collect();
                assert_eq!(dts, vec![1, 2]);
            }
            other => panic!("expected frames [1, 2], got {other:?}"),
        }
    }

    #[tokio::test]
    async fn zero_gop_cache_purges_history_when_last_reader_leaves() {
        let _guard = CONFIG_TEST_LOCK.lock().await;
        configure_gop_cache(false);

        // Case 1: idle push arrives after last reader disconnects
        let ring1 = GopRingBuffer::new(128);
        let r1 = ring1.subscribe(LagPolicy::LiveSmooth { initial_gops: 2 });
        ring1.push(make_video_frame(0, true, 128));
        drop(r1);
        ring1.push(make_video_frame(1, true, 128));
        let mut sub1 = ring1.subscribe(LagPolicy::LiveSmooth { initial_gops: 2 });
        ring1.push(make_video_frame(2, true, 128));
        match sub1.next_batch(32).await {
            ReadBatch::Frames { items, .. } => assert_eq!(items[0].dts_us, 2),
            other => panic!("expected live frame dts=2, got {other:?}"),
        }
        drop(sub1);

        // Case 2: new reader reconnects immediately after drop without intermediate push
        let ring2 = GopRingBuffer::new(128);
        let r2 = ring2.subscribe(LagPolicy::LiveSmooth { initial_gops: 2 });
        ring2.push(make_video_frame(0, true, 128));
        drop(r2);
        let mut sub2 = ring2.subscribe(LagPolicy::LiveSmooth { initial_gops: 2 });
        ring2.push(make_video_frame(2, true, 128));
        match sub2.next_batch(32).await {
            ReadBatch::Frames { items, .. } => assert_eq!(items[0].dts_us, 2),
            other => panic!("expected live frame dts=2, got {other:?}"),
        }
        drop(sub2);

        configure_gop_cache(true);
    }

    #[test]
    fn gop_ring_zero_gop_cache_drops_idle_frames() {
        let _guard = CONFIG_TEST_LOCK.blocking_lock();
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
        let _guard = CONFIG_TEST_LOCK.blocking_lock();
        configure_merged_write_window(Duration::from_millis(25));
        assert_eq!(default_merged_write_window(), Duration::from_millis(25));
        configure_merged_write_window(Duration::from_millis(DEFAULT_MERGED_WRITE_MS));
        assert_eq!(
            default_merged_write_window(),
            Duration::from_millis(DEFAULT_MERGED_WRITE_MS)
        );
    }
}
