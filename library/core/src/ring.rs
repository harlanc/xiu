use arc_swap::ArcSwap;
use parking_lot::RwLock;
use smallvec::SmallVec;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

use crate::media::{AudioCodecConfig, SharedFrame, VideoCodecConfig};

pub const DEFAULT_RING_CAPACITY: usize = 2048;
const IDLE_CLOSED_BIT: usize = 1usize << (usize::BITS - 1);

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
        if frame.is_video_keyframe() {
            let mut gops = self.recent_gop_seqs.write();
            if gops.len() >= 4 {
                gops.remove(0);
            }
            gops.push(seq);
        }
        *self.slots[(seq as usize) & self.mask].write() = Some((seq, frame));
        self.write_seq.store(seq + 1, Ordering::Release);
        self.notify.notify_waiters();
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

pub struct RingReader {
    ring: Arc<GopRingBuffer>,
    cursor: u64,
    seen_version: u64,
    policy: LagPolicy,
    track_egress: bool,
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
                    return ReadBatch::Frames { items, skipped };
                }
            }

            if self.ring.closed.load(Ordering::Acquire) {
                return ReadBatch::Closed;
            }
            notified.await;
        }
    }
}
