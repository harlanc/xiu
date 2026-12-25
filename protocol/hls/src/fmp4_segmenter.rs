//! In-memory muxed CMAF (`fmp4`) and Low-Latency HLS (`low_latency`) segmenter,
//! `KeyframeStartAligner`, 1-sample lookahead duration calculator, and `watch` snapshot state.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write as IoWrite;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::ObjectCannedAcl;
use aws_sdk_s3::Client as S3Client;
use bytes::Bytes;
use smallvec::SmallVec;
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;
use tracing::Instrument;
use xfmp4::{
    write_init_segment, write_media_part, Fmp4Sample, Fmp4TrackCodec, Fmp4TrackConfig,
    Fmp4TrackFragment,
};
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, Rational, StreamKey, VideoCodec,
    VideoCodecConfig,
};
use xiu_core::ring::{ReadBatch, RingReader, TrackCatalog};

use crate::config::{HlsRemuxerConfig, HlsTriggerMode, HlsVariant};
use crate::errors::MediaError;

/// Virtual startup `#EXT-X-GAP` shims occupy MSNs `0..3` so real segment MSNs start at `3`
/// and never shift backwards as startup GAPs slide out of the live window.
pub const INITIAL_GAP_MSN: u64 = 3;

/// Evicted segments remain addressable in memory for 3 extra cycles to prevent client `404` races.
pub const RETENTION_SEGMENTS: usize = 3;

const DEFAULT_PART_DURATION_MS: u64 = 200;
const VIDEO_TIMESCALE: u32 = 90_000;

#[derive(Clone, Debug)]
pub struct CompletedPart {
    pub part_idx: usize,
    pub duration_us: i64,
    pub independent: bool,
    pub data: Bytes,
}

#[derive(Clone, Debug)]
pub struct CompletedSegment {
    pub msn: u64,
    pub init_version: u64,
    pub duration_us: i64,
    pub discontinuity: bool,
    pub is_eof: bool,
    pub parts: SmallVec<[CompletedPart; 16]>,
    pub total_bytes: usize,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ReloadQueryError;

#[derive(Clone, Debug)]
pub enum PartLookup {
    Ready(Bytes),
    Wait,
    NotFound,
}

#[derive(Clone, Debug)]
pub struct Fmp4Snapshot {
    pub variant: HlsVariant,
    pub has_content: bool,
    pub closed: bool,
    pub stream_name: String,
    pub prefix: Option<String>,
    pub target_duration_secs: u64,
    pub part_target_ms: u64,
    pub discontinuity_sequence: u64,
    pub codecs: String,
    pub resolution: Option<(u32, u32)>,
    pub max_bandwidth_bps: u64,
    pub avg_bandwidth_bps: u64,
    pub init_segments: SmallVec<[(u64, Bytes); 4]>,
    pub retained_segments: SmallVec<[CompletedSegment; 4]>,
    pub live_segments: Vec<CompletedSegment>,
    pub total_evicted_real_segments: u64,
    pub active_msn: u64,
    pub active_init_version: u64,
    pub active_discontinuity: bool,
    pub active_parts: SmallVec<[CompletedPart; 16]>,
    pub default_playlist_cache: Bytes,
}

impl Fmp4Snapshot {
    pub fn empty(variant: HlsVariant, stream_name: String, prefix: Option<String>) -> Self {
        Self {
            variant,
            has_content: false,
            closed: false,
            stream_name,
            prefix,
            target_duration_secs: 2,
            part_target_ms: DEFAULT_PART_DURATION_MS,
            discontinuity_sequence: 0,
            codecs: "avc1.64001f,mp4a.40.2".to_owned(),
            resolution: None,
            max_bandwidth_bps: 2_000_000,
            avg_bandwidth_bps: 1_500_000,
            init_segments: SmallVec::new(),
            retained_segments: SmallVec::new(),
            live_segments: Vec::new(),
            total_evicted_real_segments: 0,
            active_msn: INITIAL_GAP_MSN,
            active_init_version: 1,
            active_discontinuity: false,
            active_parts: SmallVec::new(),
            default_playlist_cache: Bytes::new(),
        }
    }

    pub fn find_init(&self, ver: u64) -> Option<Bytes> {
        self.init_segments
            .iter()
            .find(|(v, _)| *v == ver)
            .map(|(_, data)| data.clone())
    }

    pub fn find_completed_segment(&self, msn: u64) -> Option<&CompletedSegment> {
        self.live_segments
            .iter()
            .find(|s| s.msn == msn)
            .or_else(|| self.retained_segments.iter().find(|s| s.msn == msn))
    }

    pub fn find_segment_parts(&self, msn: u64) -> Option<(usize, SmallVec<[Bytes; 16]>)> {
        let seg = self.find_completed_segment(msn)?;
        let chunks = seg.parts.iter().map(|p| p.data.clone()).collect();
        Some((seg.total_bytes, chunks))
    }

    /// Validates RFC 8216bis §6.2.5.2 blocking reload query parameters (`_HLS_msn`, `_HLS_part`).
    ///
    /// - `_HLS_part` without `_HLS_msn` -> `Err(ReloadQueryError)` (`400 Bad Request`)
    /// - Safari omitted `_HLS_part` (`_HLS_msn=M` alone) -> normalized to `(M, 0)`
    /// - `msn > active_msn + 1` or `part` > 3 ahead -> `Err(ReloadQueryError)` (`400 Bad Request`)
    pub fn validate_reload_query(
        &self,
        msn: Option<u64>,
        part: Option<u64>,
    ) -> Result<Option<(u64, u64)>, ReloadQueryError> {
        match (msn, part) {
            (None, None) => Ok(None),
            (None, Some(_)) => Err(ReloadQueryError),
            (Some(req_msn), opt_part) => {
                let req_part = opt_part.unwrap_or(0);
                if req_msn > self.active_msn + 1 {
                    return Err(ReloadQueryError);
                }
                if req_msn == self.active_msn {
                    let max_part = self.active_parts.len().saturating_sub(1) as u64 + 3;
                    if req_part > max_part {
                        return Err(ReloadQueryError);
                    }
                } else if req_msn == self.active_msn + 1 && req_part > 3 {
                    return Err(ReloadQueryError);
                }
                Ok(Some((req_msn, req_part)))
            }
        }
    }

    /// Checks whether `(req_msn, req_part)` is already published, applying RFC 8216bis
    /// cross-segment Part Rollover (`req_part >= seg.parts.len()` -> wait for `(req_msn + 1, 0)`).
    pub fn satisfies_playlist(&self, req_msn: u64, req_part: u64) -> bool {
        if self.variant == HlsVariant::Fmp4 {
            return req_msn < self.active_msn;
        }

        if req_msn < self.active_msn {
            if let Some(seg) = self.find_completed_segment(req_msn) {
                if (req_part as usize) < seg.parts.len() {
                    return true;
                }
                return self.satisfies_exact(req_msn + 1, 0);
            }
            if req_msn < INITIAL_GAP_MSN || req_msn + 1 < self.active_msn {
                return true;
            }
            return self.satisfies_exact(req_msn + 1, 0);
        }

        if req_msn == self.active_msn {
            return (req_part as usize) < self.active_parts.len();
        }

        false
    }

    fn satisfies_exact(&self, msn: u64, part: usize) -> bool {
        if msn < self.active_msn {
            true
        } else if msn == self.active_msn {
            part < self.active_parts.len()
        } else {
            false
        }
    }

    /// Resolves `part_{msn}_{part_idx}.m4s`, supporting `#EXT-X-PRELOAD-HINT` blocking wait and
    /// OME-style seamless rollover redirection to `part_{msn+1}_0.m4s` when an early IDR seals `msn`
    /// (provided `init_version` has not changed).
    pub fn resolve_part(&self, msn: u64, part_idx: usize) -> PartLookup {
        if self.variant != HlsVariant::LowLatency || msn < INITIAL_GAP_MSN {
            return PartLookup::NotFound;
        }

        if let Some(seg) = self.find_completed_segment(msn) {
            if part_idx < seg.parts.len() {
                return PartLookup::Ready(seg.parts[part_idx].data.clone());
            }
            if part_idx <= seg.parts.len() + 1 {
                if let Some(next_seg) = self.find_completed_segment(msn + 1) {
                    if next_seg.init_version == seg.init_version && !next_seg.parts.is_empty() {
                        return PartLookup::Ready(next_seg.parts[0].data.clone());
                    }
                    return PartLookup::NotFound;
                }
                if msn + 1 == self.active_msn {
                    if self.active_init_version != seg.init_version {
                        return PartLookup::NotFound;
                    }
                    if let Some(first) = self.active_parts.first() {
                        return PartLookup::Ready(first.data.clone());
                    }
                    return if self.closed {
                        PartLookup::NotFound
                    } else {
                        PartLookup::Wait
                    };
                }
            }
            return PartLookup::NotFound;
        }

        if msn == self.active_msn {
            if part_idx < self.active_parts.len() {
                return PartLookup::Ready(self.active_parts[part_idx].data.clone());
            }
            if part_idx <= self.active_parts.len() + 1 {
                return if self.closed {
                    PartLookup::NotFound
                } else {
                    PartLookup::Wait
                };
            }
            return PartLookup::NotFound;
        }

        if msn == self.active_msn + 1 && part_idx == 0 {
            return if self.closed {
                PartLookup::NotFound
            } else {
                PartLookup::Wait
            };
        }

        PartLookup::NotFound
    }

    pub fn render_media_playlist(&self, skip: bool, passthrough_query: &str) -> Bytes {
        if !skip && passthrough_query.is_empty() && !self.default_playlist_cache.is_empty() {
            return self.default_playlist_cache.clone();
        }
        self.render_media_playlist_inner(skip, passthrough_query)
    }

    pub fn render_master_playlist(&self, passthrough_query: &str) -> Bytes {
        let version = if self.variant == HlsVariant::LowLatency {
            9
        } else {
            7
        };
        let mut out = String::with_capacity(256);
        let _ = writeln!(out, "#EXTM3U");
        let _ = writeln!(out, "#EXT-X-VERSION:{version}");
        let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");

        let _ = write!(
            out,
            "#EXT-X-STREAM-INF:BANDWIDTH={},AVERAGE-BANDWIDTH={},CODECS=\"{}\"",
            self.max_bandwidth_bps.max(64_000),
            self.avg_bandwidth_bps.max(64_000),
            self.codecs
        );
        if let Some((w, h)) = self.resolution {
            if w > 0 && h > 0 {
                let _ = write!(out, ",RESOLUTION={w}x{h}");
            }
        }
        out.push('\n');
        let media_name = format!("{}.m3u8", self.stream_name);
        let _ = writeln!(
            out,
            "{}",
            fmt_uri(self.prefix.as_deref(), &media_name, passthrough_query)
        );
        Bytes::from(out)
    }

    fn render_media_playlist_inner(&self, skip: bool, passthrough_query: &str) -> Bytes {
        let is_ll = self.variant == HlsVariant::LowLatency;
        let version = if is_ll { 9 } else { 7 };
        let target_secs = self.target_duration_secs.max(1);

        let mut out = String::with_capacity(1024);
        let _ = writeln!(out, "#EXTM3U");
        let _ = writeln!(out, "#EXT-X-VERSION:{version}");
        let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");
        let _ = writeln!(out, "#EXT-X-TARGETDURATION:{target_secs}");

        if is_ll {
            let part_target_s = self.part_target_ms.max(1) as f64 / 1_000.0;
            let hold_back_s = (self.part_target_ms.max(1) * 3) as f64 / 1_000.0;
            let can_skip_until_s = (target_secs * 6) as f64;
            let _ = writeln!(
                out,
                "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={hold_back_s:.3},CAN-SKIP-UNTIL={can_skip_until_s:.1}"
            );
            let _ = writeln!(out, "#EXT-X-PART-INF:PART-TARGET={part_target_s:.3}");
        }

        let first_real_msn = self
            .live_segments
            .first()
            .map(|s| s.msn)
            .unwrap_or(self.active_msn);
        let gap_count = if self.total_evicted_real_segments == 0 {
            (INITIAL_GAP_MSN as usize).saturating_sub(self.live_segments.len())
        } else {
            0
        };
        let media_seq = first_real_msn.saturating_sub(gap_count as u64);

        let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{media_seq}");
        let _ = writeln!(
            out,
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}",
            self.discontinuity_sequence
        );

        let active_parts_us: i64 = self.active_parts.iter().map(|p| p.duration_us).sum();
        let skip_until_us = (target_secs as i64) * 6 * 1_000_000;
        let mut skip_count = 0usize;
        if skip && is_ll && gap_count == 0 && self.live_segments.len() > 1 {
            let mut rem_us: i64 = self
                .live_segments
                .iter()
                .map(|s| s.duration_us)
                .sum::<i64>()
                + active_parts_us;
            for seg in &self.live_segments[..self.live_segments.len() - 1] {
                if seg.discontinuity {
                    break;
                }
                rem_us -= seg.duration_us;
                if rem_us >= skip_until_us {
                    skip_count += 1;
                } else {
                    break;
                }
            }
        }

        let prefix = self.prefix.as_deref();
        let mut current_map_ver: Option<u64> = None;

        if skip_count > 0 {
            let _ = writeln!(out, "#EXT-X-SKIP:SKIPPED-SEGMENTS={skip_count}");
        } else if gap_count > 0 {
            let init_ver = self
                .live_segments
                .first()
                .map(|s| s.init_version)
                .unwrap_or(self.active_init_version);
            let init_uri = fmt_uri(prefix, &format!("init_v{init_ver}.mp4"), passthrough_query);
            let _ = writeln!(out, "#EXT-X-MAP:URI=\"{init_uri}\"");
            current_map_ver = Some(init_ver);

            for g in 0..gap_count {
                let gap_msn = media_seq + g as u64;
                let gap_uri = fmt_uri(prefix, &format!("gap_{gap_msn}.m4s"), passthrough_query);
                let _ = writeln!(out, "#EXT-X-GAP");
                let _ = writeln!(out, "#EXTINF:{:.3},\n{gap_uri}", target_secs as f64);
            }
        }

        let mut emitted_endlist = false;
        let part_tail_start = self.live_segments.len().saturating_sub(3);
        for (idx, seg) in self.live_segments.iter().enumerate().skip(skip_count) {
            if seg.discontinuity {
                let _ = writeln!(out, "#EXT-X-DISCONTINUITY");
            }
            if current_map_ver != Some(seg.init_version) || seg.discontinuity {
                let init_uri = fmt_uri(
                    prefix,
                    &format!("init_v{}.mp4", seg.init_version),
                    passthrough_query,
                );
                let _ = writeln!(out, "#EXT-X-MAP:URI=\"{init_uri}\"");
                current_map_ver = Some(seg.init_version);
            }

            if is_ll && idx >= part_tail_start {
                for p in &seg.parts {
                    let part_uri = fmt_uri(
                        prefix,
                        &format!("part_{}_{}.m4s", seg.msn, p.part_idx),
                        passthrough_query,
                    );
                    let indep = if p.independent {
                        ",INDEPENDENT=YES"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        out,
                        "#EXT-X-PART:DURATION={:.3},URI=\"{part_uri}\"{indep}",
                        p.duration_us.max(1_000) as f64 / 1_000_000.0
                    );
                }
            }

            let seg_uri = fmt_uri(prefix, &format!("seg_{}.m4s", seg.msn), passthrough_query);
            let _ = writeln!(
                out,
                "#EXTINF:{:.3},\n{seg_uri}",
                seg.duration_us.max(1_000) as f64 / 1_000_000.0
            );
            if seg.is_eof {
                let _ = writeln!(out, "#EXT-X-ENDLIST");
                emitted_endlist = true;
                break;
            }
        }

        if !self.closed && !emitted_endlist {
            if is_ll {
                if !self.active_parts.is_empty() || current_map_ver.is_none() {
                    if self.active_discontinuity {
                        let _ = writeln!(out, "#EXT-X-DISCONTINUITY");
                    }
                    if current_map_ver != Some(self.active_init_version)
                        || self.active_discontinuity
                    {
                        let init_uri = fmt_uri(
                            prefix,
                            &format!("init_v{}.mp4", self.active_init_version),
                            passthrough_query,
                        );
                        let _ = writeln!(out, "#EXT-X-MAP:URI=\"{init_uri}\"");
                    }
                }
                for p in &self.active_parts {
                    let part_uri = fmt_uri(
                        prefix,
                        &format!("part_{}_{}.m4s", self.active_msn, p.part_idx),
                        passthrough_query,
                    );
                    let indep = if p.independent {
                        ",INDEPENDENT=YES"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        out,
                        "#EXT-X-PART:DURATION={:.3},URI=\"{part_uri}\"{indep}",
                        p.duration_us.max(1_000) as f64 / 1_000_000.0
                    );
                }
                let hint_uri = fmt_uri(
                    prefix,
                    &format!("part_{}_{}.m4s", self.active_msn, self.active_parts.len()),
                    passthrough_query,
                );
                let _ = writeln!(out, "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"{hint_uri}\"");
            } else if current_map_ver.is_none() {
                let init_uri = fmt_uri(
                    prefix,
                    &format!("init_v{}.mp4", self.active_init_version),
                    passthrough_query,
                );
                let _ = writeln!(out, "#EXT-X-MAP:URI=\"{init_uri}\"");
            }
        } else if self.closed && !emitted_endlist && !self.live_segments.is_empty() {
            let _ = writeln!(out, "#EXT-X-ENDLIST");
        }

        Bytes::from(out)
    }
}

fn fmt_uri(prefix: Option<&str>, name: &str, passthrough_query: &str) -> String {
    match (prefix, passthrough_query.is_empty()) {
        (Some(p), true) => format!("{p}{name}"),
        (Some(p), false) => format!("{p}{name}?{passthrough_query}"),
        (None, true) => name.to_owned(),
        (None, false) => format!("{name}?{passthrough_query}"),
    }
}

#[derive(Clone, Debug)]
struct LookaheadSample {
    dts_us: i64,
    dts_ticks: u64,
    cts_offset: i32,
    is_sync: bool,
    data: Bytes,
}

#[derive(Debug)]
struct TrackBuffer {
    track_id: u32,
    timescale: u32,
    last_dur_ticks: u32,
    last_dur_us: i64,
    lookahead: Option<LookaheadSample>,
    queued_base_dts_ticks: u64,
    queued_dur_us: i64,
    queued_independent: bool,
    queued_samples: Vec<Fmp4Sample>,
}

impl TrackBuffer {
    fn new(track_id: u32, timescale: u32, is_video: bool) -> Self {
        let timescale = timescale.max(1);
        let (default_dur_ticks, default_dur_us) = if is_video {
            ((timescale / 30).max(1), 33_333)
        } else {
            (1_024, (1_024_i64 * 1_000_000 / i64::from(timescale)).max(1))
        };
        Self {
            track_id,
            timescale,
            last_dur_ticks: default_dur_ticks,
            last_dur_us: default_dur_us,
            lookahead: None,
            queued_base_dts_ticks: 0,
            queued_dur_us: 0,
            queued_independent: false,
            queued_samples: Vec::with_capacity(16),
        }
    }

    fn reset(&mut self) {
        self.lookahead = None;
        self.queued_base_dts_ticks = 0;
        self.queued_dur_us = 0;
        self.queued_independent = false;
        self.queued_samples.clear();
    }

    fn to_ticks(&self, ts_us: i64) -> i64 {
        let tb = Rational::new(1, self.timescale).unwrap_or(Rational::MPEG_90K);
        Rational::rescale(ts_us, Rational::US, tb)
    }

    fn push_finalized(&mut self, prev: LookaheadSample, dur_ticks: u32, dur_us: i64) {
        if self.queued_samples.is_empty() {
            self.queued_base_dts_ticks = prev.dts_ticks;
            self.queued_independent = prev.is_sync;
        } else if prev.is_sync {
            self.queued_independent = true;
        }
        self.queued_dur_us += dur_us.max(1);
        self.queued_samples.push(Fmp4Sample {
            duration: dur_ticks.max(1),
            cts_offset: prev.cts_offset,
            is_sync: prev.is_sync,
            data: prev.data,
        });
    }

    fn flush_lookahead(&mut self) {
        if let Some(prev) = self.lookahead.take() {
            let dur_ticks = self.last_dur_ticks.max(1);
            let dur_us = self.last_dur_us.max(1);
            self.push_finalized(prev, dur_ticks, dur_us);
        }
    }
}

enum RecordJob {
    Init {
        file_name: String,
        data: Bytes,
    },
    Segment {
        msn: u64,
        init_version: u64,
        duration_us: i64,
        discontinuity: bool,
        parts: Vec<Bytes>,
        total_bytes: usize,
    },
    EvictSegment {
        msn: u64,
    },
    Finalize {
        target_duration_secs: u64,
    },
}

struct Fmp4RecorderHandle {
    tx: mpsc::Sender<RecordJob>,
    join: JoinHandle<()>,
}

impl Fmp4RecorderHandle {
    fn spawn(
        key: StreamKey,
        hub: Arc<Hub>,
        cfg: &HlsRemuxerConfig,
        s3_client: Option<S3Client>,
    ) -> Option<Self> {
        if !cfg.need_record && cfg.s3.is_none() {
            return None;
        }
        let base_path = cfg.path.as_deref().unwrap_or("./");
        let folder = PathBuf::from(base_path).join(key.app()).join(key.stream());
        let need_record = cfg.need_record;
        let stream_name = key.stream().to_owned();
        let s3_bucket = cfg.s3.as_ref().map(|s| s.bucket.clone());
        let s3_prefix = match cfg.s3.as_ref().and_then(|s| s.prefix.as_deref()) {
            Some(p) if !p.is_empty() => {
                format!("{}/{}/{}", p.trim_matches('/'), key.app(), key.stream())
            }
            _ => format!("{}/{}", key.app(), key.stream()),
        };
        let prefix = cfg.prefix.as_deref().map(|p| {
            format!(
                "{}/{}/{}/",
                p.trim_end_matches('/'),
                key.app(),
                key.stream()
            )
        });

        let current = tracing::Span::current();
        let recorder_span = if current.metadata().is_some_and(|m| m.name() == "stream_job") {
            current
        } else {
            let generation = hub.get(&key).map_or(0, |s| s.generation);
            tracing::info_span!(
                parent: None,
                "stream_job",
                trace_id = %commonlib::trace::TraceId::next(),
                job = "hls_mux",
                stream = %key,
                gen = generation,
            )
        };

        let (tx, mut rx) = mpsc::channel::<RecordJob>(64);
        let join = tokio::spawn(async move {
            let mut vod_body = String::new();
            let mut current_vod_map: Option<u64> = None;
            let mut recorded_count = 0usize;

            while let Some(job) = rx.recv().await {
                match job {
                    RecordJob::Init { file_name, data } => {
                        let _ = write_blob(
                            &folder,
                            &file_name,
                            data.to_vec(),
                            &s3_client,
                            s3_bucket.as_deref(),
                            &s3_prefix,
                        )
                        .await;
                    }
                    RecordJob::Segment {
                        msn,
                        init_version,
                        duration_us,
                        discontinuity,
                        parts,
                        total_bytes,
                    } => {
                        let file_name = format!("seg_{msn}.m4s");
                        let mut combined = Vec::with_capacity(total_bytes);
                        for p in &parts {
                            combined.extend_from_slice(p);
                        }
                        if let Ok(written_path) = write_blob(
                            &folder,
                            &file_name,
                            combined,
                            &s3_client,
                            s3_bucket.as_deref(),
                            &s3_prefix,
                        )
                        .await
                        {
                            hub.notify_hls(&key, &written_path);
                        }

                        if need_record {
                            if discontinuity {
                                let _ = writeln!(vod_body, "#EXT-X-DISCONTINUITY");
                            }
                            if current_vod_map != Some(init_version) || discontinuity {
                                let map_uri = fmt_uri(
                                    prefix.as_deref(),
                                    &format!("init_v{init_version}.mp4"),
                                    "",
                                );
                                let _ = writeln!(vod_body, "#EXT-X-MAP:URI=\"{map_uri}\"");
                                current_vod_map = Some(init_version);
                            }
                            let seg_uri = fmt_uri(prefix.as_deref(), &file_name, "");
                            let _ = writeln!(
                                vod_body,
                                "#EXTINF:{:.3},\n{seg_uri}",
                                duration_us.max(1_000) as f64 / 1_000_000.0
                            );
                            recorded_count += 1;
                        }
                    }
                    RecordJob::EvictSegment { msn } => {
                        if !need_record {
                            let file_name = format!("seg_{msn}.m4s");
                            if let (Some(client), Some(bucket)) = (&s3_client, s3_bucket.as_deref())
                            {
                                let obj_key =
                                    format!("{}/{}", s3_prefix.trim_end_matches('/'), file_name);
                                let _ = client
                                    .delete_object()
                                    .bucket(bucket)
                                    .key(obj_key)
                                    .send()
                                    .await;
                            } else {
                                let _ = fs::remove_file(folder.join(file_name));
                            }
                        }
                    }
                    RecordJob::Finalize {
                        target_duration_secs,
                    } => {
                        if need_record && recorded_count > 0 {
                            let _ = fs::create_dir_all(&folder);
                            let vod_path = folder.join(format!("vod_{stream_name}.m3u8"));
                            let mut full = format!(
                                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n",
                                target_duration_secs.max(1)
                            );
                            full.push_str(&vod_body);
                            full.push_str("#EXT-X-ENDLIST\n");
                            if let Ok(mut f) = File::create(vod_path) {
                                let _ = f.write_all(full.as_bytes());
                            }
                        }
                        break;
                    }
                }
            }
        }
        .instrument(recorder_span));

        Some(Self { tx, join })
    }
}

async fn write_blob(
    folder: &PathBuf,
    file_name: &str,
    data: Vec<u8>,
    s3_client: &Option<S3Client>,
    s3_bucket: Option<&str>,
    s3_prefix: &str,
) -> Result<String, MediaError> {
    if let (Some(client), Some(bucket)) = (s3_client, s3_bucket) {
        let obj_key = format!("{}/{}", s3_prefix.trim_end_matches('/'), file_name);
        client
            .put_object()
            .bucket(bucket)
            .key(&obj_key)
            .acl(ObjectCannedAcl::PublicRead)
            .body(ByteStream::from(data))
            .send()
            .await
            .map_err(|e| MediaError::Io(std::io::Error::other(format!("S3 upload failed: {e}"))))?;
        Ok(obj_key)
    } else {
        fs::create_dir_all(folder)?;
        let final_path = folder.join(file_name);
        let tmp_path = folder.join(format!(".{file_name}.tmp"));
        {
            let mut f = File::create(&tmp_path)?;
            f.write_all(&data)?;
        }
        fs::rename(&tmp_path, &final_path)?;
        Ok(final_path.to_string_lossy().into_owned())
    }
}

pub struct Fmp4SessionControl {
    pub last_access_ms: AtomicU64,
    pub active_waiters: AtomicUsize,
    pub first_ready: AtomicBool,
    pub closing: AtomicBool,
    pub ready_notify: Notify,
}

pub struct Fmp4StreamSegmenter {
    key: StreamKey,
    variant: HlsVariant,
    prefix: Option<String>,
    live_seg_limit: usize,
    nominal_fragment_us: i64,
    configured_part_ms: u64,
    part_target_ms: u64,
    part_cut_threshold_us: i64,
    frame_interval_us: i64,
    aof_ratio: i64,

    // Drift compensation ledger
    drift_expected_us: i64,
    drift_actual_us: i64,
    next_target_seg_us: i64,

    // Track state & KeyframeStartAligner
    video_cfg: Option<Arc<VideoCodecConfig>>,
    audio_cfg: Option<Arc<AudioCodecConfig>>,
    video_track: Option<TrackBuffer>,
    audio_track: Option<TrackBuffer>,
    aligned_origin_dts_us: Option<i64>,
    timeline_offset_us: i64,
    pre_idr_audio: SmallVec<[(i64, i64, Bytes); 16]>,
    has_started_media: bool,
    seg_start_dts_us: Option<i64>,

    // CMAF / LL-HLS sequence & sliding window state
    frag_seq: u32,
    active_msn: u64,
    active_init_version: u64,
    active_discontinuity: bool,
    active_parts: SmallVec<[CompletedPart; 16]>,
    live_segments: VecDeque<CompletedSegment>,
    retained_segments: VecDeque<CompletedSegment>,
    init_segments: SmallVec<[(u64, Bytes); 4]>,
    total_evicted_real_segments: u64,
    discontinuity_sequence: u64,
    target_duration_secs: u64,
    codecs: String,
    resolution: Option<(u32, u32)>,
    max_bandwidth_bps: u64,
    avg_bandwidth_bps: u64,
    stream_closed: bool,

    watch_tx: watch::Sender<Arc<Fmp4Snapshot>>,
    control: Arc<Fmp4SessionControl>,
    monotonic_ms_fn: fn() -> u64,
    recorder: Option<Fmp4RecorderHandle>,
}

impl Fmp4StreamSegmenter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        key: StreamKey,
        hub: Arc<Hub>,
        cfg: &HlsRemuxerConfig,
        s3_client: Option<S3Client>,
        watch_tx: watch::Sender<Arc<Fmp4Snapshot>>,
        control: Arc<Fmp4SessionControl>,
        monotonic_ms_fn: fn() -> u64,
    ) -> Self {
        let fragment_secs = cfg.fragment.unwrap_or(2).max(1) as u64;
        let nominal_fragment_us = (fragment_secs as i64) * 1_000_000;
        let configured_part_ms = cfg
            .part_duration_ms
            .unwrap_or(DEFAULT_PART_DURATION_MS)
            .clamp(50, (fragment_secs * 1_000).max(100));
        let part_cut_threshold_us = ((configured_part_ms as i64) * 1_000 * 92) / 100;
        let live_seg_limit = cfg.live_ts_count.unwrap_or(6).max(2);
        let aof_ratio = cfg.aof_ratio.unwrap_or(5).max(1);
        let prefix = cfg.prefix.as_deref().map(|p| {
            format!(
                "{}/{}/{}/",
                p.trim_end_matches('/'),
                key.app(),
                key.stream()
            )
        });
        let recorder = Fmp4RecorderHandle::spawn(key.clone(), hub, cfg, s3_client);

        Self {
            key,
            variant: cfg.variant,
            prefix,
            live_seg_limit,
            nominal_fragment_us,
            configured_part_ms,
            part_target_ms: configured_part_ms,
            part_cut_threshold_us,
            frame_interval_us: 33_333,
            aof_ratio,
            drift_expected_us: 0,
            drift_actual_us: 0,
            next_target_seg_us: nominal_fragment_us,
            video_cfg: None,
            audio_cfg: None,
            video_track: None,
            audio_track: None,
            aligned_origin_dts_us: None,
            timeline_offset_us: 0,
            pre_idr_audio: SmallVec::new(),
            has_started_media: false,
            seg_start_dts_us: None,
            frag_seq: 1,
            active_msn: INITIAL_GAP_MSN,
            active_init_version: 1,
            active_discontinuity: false,
            active_parts: SmallVec::new(),
            live_segments: VecDeque::with_capacity(live_seg_limit + 1),
            retained_segments: VecDeque::with_capacity(RETENTION_SEGMENTS + 1),
            init_segments: SmallVec::new(),
            total_evicted_real_segments: 0,
            discontinuity_sequence: 0,
            target_duration_secs: fragment_secs,
            codecs: "avc1.64001f,mp4a.40.2".to_owned(),
            resolution: None,
            max_bandwidth_bps: 2_000_000,
            avg_bandwidth_bps: 1_500_000,
            stream_closed: false,
            watch_tx,
            control,
            monotonic_ms_fn,
            recorder,
        }
    }

    pub async fn run(
        &mut self,
        mut reader: RingReader,
        mode: HlsTriggerMode,
    ) -> Result<(), MediaError> {
        let initial_tracks = reader.tracks();
        self.apply_track_catalog(&initial_tracks).await;

        let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
        idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = idle_tick.tick(), if matches!(mode, HlsTriggerMode::OnDemand { .. }) => {
                    if let HlsTriggerMode::OnDemand { idle_timeout_secs } = mode {
                        if self.control.active_waiters.load(Ordering::Acquire) == 0 {
                            let idle_ms = (self.monotonic_ms_fn)().saturating_sub(
                                self.control.last_access_ms.load(Ordering::Relaxed)
                            );
                            if idle_ms >= idle_timeout_secs.max(1) * 1_000 {
                                tracing::info!(
                                    "hls fmp4/ll-hls on-demand session idle ({idle_ms}ms) for {}, hibernating",
                                    self.key
                                );
                                break;
                            }
                        }
                    }
                }
                batch = reader.next_batch(32) => {
                    match batch {
                        ReadBatch::TracksUpdated(cat) => {
                            self.apply_track_catalog(&cat).await;
                        }
                        ReadBatch::Frames { items, skipped } => {
                            if skipped > 0 {
                                self.handle_ring_skip().await;
                            }
                            for frame in &items {
                                self.process_frame(frame).await;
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

    pub async fn finish(&mut self) {
        if self.stream_closed && self.has_started_media {
            self.flush_remaining_as_segment(true).await;
        }
        self.control.closing.store(true, Ordering::Release);
        self.publish_snapshot(true);
        self.control.ready_notify.notify_waiters();

        if let Some(rec) = self.recorder.take() {
            let _ = rec
                .tx
                .send(RecordJob::Finalize {
                    target_duration_secs: self.target_duration_secs,
                })
                .await;
            let _ = rec.join.await;
        }
    }

    async fn handle_ring_skip(&mut self) {
        if self.has_started_media {
            self.flush_remaining_as_segment(false).await;
            self.reset_alignment_and_drift();
            self.active_discontinuity = true;
            self.publish_snapshot(false);
        }
    }

    fn reset_alignment_and_drift(&mut self) {
        if let Some(vt) = &mut self.video_track {
            vt.reset();
        }
        if let Some(at) = &mut self.audio_track {
            at.reset();
        }
        self.aligned_origin_dts_us = None;
        self.timeline_offset_us = 0;
        self.pre_idr_audio.clear();
        self.seg_start_dts_us = None;
        self.drift_expected_us = 0;
        self.drift_actual_us = 0;
        self.next_target_seg_us = self.nominal_fragment_us;
    }

    async fn apply_track_catalog(&mut self, cat: &TrackCatalog) {
        let next_video = cat.video.clone();
        let next_audio = cat.audio.as_ref().and_then(|a| match **a {
            AudioCodecConfig::Aac { .. } => Some(Arc::clone(a)),
            _ => None,
        });

        if next_video == self.video_cfg && next_audio == self.audio_cfg {
            return;
        }
        if next_video.is_none() && next_audio.is_none() {
            return;
        }

        if self.has_started_media {
            self.flush_remaining_as_segment(false).await;
            self.active_init_version += 1;
            self.active_discontinuity = true;
            self.has_started_media = false;
        }

        self.video_cfg = next_video;
        self.audio_cfg = next_audio;
        self.rebuild_tracks_and_init().await;
        self.reset_alignment_and_drift();

        if !self.live_segments.is_empty() || !self.active_parts.is_empty() {
            self.publish_snapshot(false);
        }
    }

    async fn rebuild_tracks_and_init(&mut self) {
        let mut fmp4_tracks = SmallVec::<[Fmp4TrackConfig; 2]>::new();
        let mut codec_parts = SmallVec::<[String; 2]>::new();
        let mut resolution = None;
        let mut next_track_id = 1u32;

        self.video_track = None;
        self.audio_track = None;

        if let Some(vcfg) = self.video_cfg.as_deref() {
            match vcfg {
                VideoCodecConfig::H264 {
                    sps,
                    pps,
                    width,
                    height,
                } => {
                    let (mut w, mut h) = (*width, *height);
                    if w == 0 || h == 0 {
                        let parsed = xiu_codec::h264::parse_sps_dimensions(sps);
                        w = if parsed.0 > 0 { parsed.0 } else { 1280 };
                        h = if parsed.1 > 0 { parsed.1 } else { 720 };
                    }
                    let avcc = xiu_codec::h264::build_avcc(sps, pps);
                    codec_parts.push(xiu_codec::h264::rfc6381_codec(sps));
                    resolution = Some((w, h));
                    fmp4_tracks.push(Fmp4TrackConfig {
                        track_id: next_track_id,
                        timescale: VIDEO_TIMESCALE,
                        codec: Fmp4TrackCodec::H264 {
                            width: w,
                            height: h,
                            avcc,
                        },
                    });
                    self.video_track = Some(TrackBuffer::new(next_track_id, VIDEO_TIMESCALE, true));
                    next_track_id += 1;
                }
                VideoCodecConfig::H265 {
                    vps,
                    sps,
                    pps,
                    width,
                    height,
                } => {
                    let (mut w, mut h) = (*width, *height);
                    if w == 0 || h == 0 {
                        let parsed = xiu_codec::h265::parse_hevc_sps_dimensions(sps);
                        w = if parsed.0 > 0 { parsed.0 } else { 1920 };
                        h = if parsed.1 > 0 { parsed.1 } else { 1080 };
                    }
                    let hvcc = xiu_codec::h265::build_hvcc(vps, sps, pps);
                    codec_parts.push(xiu_codec::h265::rfc6381_codec(sps));
                    resolution = Some((w, h));
                    fmp4_tracks.push(Fmp4TrackConfig {
                        track_id: next_track_id,
                        timescale: VIDEO_TIMESCALE,
                        codec: Fmp4TrackCodec::H265 {
                            width: w,
                            height: h,
                            hvcc,
                        },
                    });
                    self.video_track = Some(TrackBuffer::new(next_track_id, VIDEO_TIMESCALE, true));
                    next_track_id += 1;
                }
                VideoCodecConfig::Av1 {
                    seq_header_obu,
                    raw_av1c,
                    width,
                    height,
                } => {
                    let av1c = if !raw_av1c.is_empty() {
                        raw_av1c.clone()
                    } else if let Some((built, _, _, _)) =
                        xiu_codec::av1::build_av1c_from_seq_header(seq_header_obu)
                    {
                        built
                    } else {
                        Bytes::from_static(&[0x81, 0x08, 0x0C, 0x00])
                    };
                    let (mut w, mut h) = (*width, *height);
                    if w == 0 || h == 0 {
                        if let Some(info) =
                            xiu_codec::av1::parse_sequence_header_obu(seq_header_obu)
                        {
                            w = info.width;
                            h = info.height;
                        }
                        if w == 0 || h == 0 {
                            w = 1920;
                            h = 1080;
                        }
                    }
                    codec_parts.push(xiu_codec::av1::rfc6381_codec(&av1c));
                    resolution = Some((w, h));
                    fmp4_tracks.push(Fmp4TrackConfig {
                        track_id: next_track_id,
                        timescale: VIDEO_TIMESCALE,
                        codec: Fmp4TrackCodec::Av1 {
                            width: w,
                            height: h,
                            av1c,
                        },
                    });
                    self.video_track = Some(TrackBuffer::new(next_track_id, VIDEO_TIMESCALE, true));
                    next_track_id += 1;
                }
            }
        }

        if let Some(AudioCodecConfig::Aac {
            asc,
            sample_rate,
            channels,
        }) = self.audio_cfg.as_deref()
        {
            let parsed = xiu_codec::aac::parse_asc_with_fallback(asc, (*channels).max(1));
            let sr = if *sample_rate > 0 {
                *sample_rate
            } else {
                parsed.map(|p| p.0).unwrap_or(48_000)
            };
            let ch = if *channels > 0 {
                *channels
            } else {
                parsed.map(|p| p.1).unwrap_or(2)
            };
            let asc_bytes = if asc.is_empty() {
                xiu_codec::aac::aac_lc_asc_or_default(sr, ch)
            } else {
                asc.clone()
            };
            codec_parts.push(xiu_codec::aac::rfc6381_codec(&asc_bytes));
            fmp4_tracks.push(Fmp4TrackConfig {
                track_id: next_track_id,
                timescale: sr,
                codec: Fmp4TrackCodec::Aac {
                    sample_rate: sr,
                    channels: ch,
                    asc: asc_bytes,
                },
            });
            self.audio_track = Some(TrackBuffer::new(next_track_id, sr, false));
        }

        if fmp4_tracks.is_empty() {
            return;
        }

        self.codecs = codec_parts.join(",");
        self.resolution = resolution;
        if resolution.is_none() {
            self.max_bandwidth_bps = 192_000;
            self.avg_bandwidth_bps = 128_000;
        }

        let init_bytes = write_init_segment(&fmp4_tracks);
        let ver = self.active_init_version;
        if let Some(existing) = self.init_segments.iter_mut().find(|(v, _)| *v == ver) {
            existing.1 = init_bytes.clone();
        } else {
            self.init_segments.push((ver, init_bytes.clone()));
        }
        self.gc_init_segments();

        if let Some(rec) = &self.recorder {
            let _ = rec
                .tx
                .send(RecordJob::Init {
                    file_name: format!("init_v{ver}.mp4"),
                    data: init_bytes,
                })
                .await;
        }
    }

    fn gc_init_segments(&mut self) {
        let active_ver = self.active_init_version;
        let live = &self.live_segments;
        let retained = &self.retained_segments;
        self.init_segments.retain(|(v, _)| {
            *v == active_ver
                || live.iter().any(|s| s.init_version == *v)
                || retained.iter().any(|s| s.init_version == *v)
        });
    }

    async fn process_frame(&mut self, frame: &MediaFrame) {
        match &frame.payload {
            FramePayload::Video {
                codec,
                is_keyframe,
                units,
                ..
            } => {
                if self.video_track.is_none() {
                    return;
                }
                let maybe_sample = match codec {
                    VideoCodec::H264 | VideoCodec::H265 => {
                        pack_length_prefixed_video(*codec, units)
                    }
                    VideoCodec::Av1 => xiu_codec::av1::pack_av1_isobmff_sample(units),
                };
                let Some(sample_data) = maybe_sample else {
                    return;
                };

                if self.aligned_origin_dts_us.is_none() {
                    if !*is_keyframe {
                        return;
                    }
                    self.aligned_origin_dts_us = Some(frame.dts_us);
                    self.timeline_offset_us = if frame.dts_us < 0 { -frame.dts_us } else { 0 };
                    self.push_leading_sample(frame.dts_us, frame.pts_us, true, sample_data, true)
                        .await;
                    let idr_dts = frame.dts_us;
                    let buffered: SmallVec<[(i64, i64, Bytes); 16]> =
                        self.pre_idr_audio.drain(..).collect();
                    for (a_dts, a_pts, a_data) in buffered {
                        if a_dts >= idr_dts {
                            self.push_secondary_audio_sample(a_dts, a_pts, a_data);
                        }
                    }
                    return;
                }

                self.push_leading_sample(
                    frame.dts_us,
                    frame.pts_us,
                    *is_keyframe,
                    sample_data,
                    true,
                )
                .await;
            }
            FramePayload::Audio {
                codec: AudioCodec::Aac,
                data,
            } => {
                if data.is_empty() || self.audio_track.is_none() {
                    return;
                }
                if self.video_track.is_some() {
                    let Some(idr_dts) = self.aligned_origin_dts_us else {
                        if self.pre_idr_audio.len() >= 16 {
                            self.pre_idr_audio.remove(0);
                        }
                        self.pre_idr_audio
                            .push((frame.dts_us, frame.pts_us, data.clone()));
                        return;
                    };
                    if frame.dts_us < idr_dts {
                        return;
                    }
                    self.push_secondary_audio_sample(frame.dts_us, frame.pts_us, data.clone());

                    if let Some(seg_start) = self.seg_start_dts_us {
                        if frame.dts_us - seg_start >= self.nominal_fragment_us * self.aof_ratio
                            && self
                                .video_track
                                .as_ref()
                                .is_some_and(|vt| vt.queued_samples.is_empty())
                        {
                            self.seal_part_and_segment_on_boundary(frame.dts_us - seg_start)
                                .await;
                            self.seg_start_dts_us = Some(frame.dts_us);
                        }
                    }
                } else {
                    if self.aligned_origin_dts_us.is_none() {
                        self.aligned_origin_dts_us = Some(frame.dts_us);
                        self.timeline_offset_us = if frame.dts_us < 0 { -frame.dts_us } else { 0 };
                    }
                    self.push_leading_sample(frame.dts_us, frame.pts_us, true, data.clone(), false)
                        .await;
                }
            }
            _ => {}
        }
    }

    fn push_secondary_audio_sample(&mut self, dts_us: i64, pts_us: i64, data: Bytes) {
        let offset = self.timeline_offset_us;
        let Some(at) = &mut self.audio_track else {
            return;
        };
        let raw_dts_ticks = at.to_ticks(dts_us + offset).max(0) as u64;
        let pts_ticks = at.to_ticks(pts_us + offset);

        if let Some(prev) = at.lookahead.take() {
            let next_dts_ticks = raw_dts_ticks.max(prev.dts_ticks + 1);
            let dur_ticks = (next_dts_ticks - prev.dts_ticks).min(u32::MAX as u64) as u32;
            let dur_us = (dts_us - prev.dts_us).max(1);
            at.last_dur_ticks = dur_ticks;
            at.last_dur_us = dur_us;
            at.push_finalized(prev, dur_ticks, dur_us);

            let cts_offset =
                (pts_ticks - next_dts_ticks as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            at.lookahead = Some(LookaheadSample {
                dts_us,
                dts_ticks: next_dts_ticks,
                cts_offset,
                is_sync: true,
                data,
            });
        } else {
            let cts_offset =
                (pts_ticks - raw_dts_ticks as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            at.lookahead = Some(LookaheadSample {
                dts_us,
                dts_ticks: raw_dts_ticks,
                cts_offset,
                is_sync: true,
                data,
            });
        }
    }

    async fn push_leading_sample(
        &mut self,
        dts_us: i64,
        pts_us: i64,
        is_sync: bool,
        data: Bytes,
        is_video_lead: bool,
    ) {
        let offset = self.timeline_offset_us;
        let (prev_opt, raw_dts_ticks, pts_ticks) = {
            let lead = if is_video_lead {
                self.video_track.as_mut().unwrap()
            } else {
                self.audio_track.as_mut().unwrap()
            };
            let raw_dts = lead.to_ticks(dts_us + offset).max(0) as u64;
            let pts = lead.to_ticks(pts_us + offset);
            (lead.lookahead.take(), raw_dts, pts)
        };

        let Some(prev) = prev_opt else {
            let cts_offset =
                (pts_ticks - raw_dts_ticks as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            let lead = if is_video_lead {
                self.video_track.as_mut().unwrap()
            } else {
                self.audio_track.as_mut().unwrap()
            };
            lead.lookahead = Some(LookaheadSample {
                dts_us,
                dts_ticks: raw_dts_ticks,
                cts_offset,
                is_sync,
                data,
            });
            self.seg_start_dts_us.get_or_insert(dts_us);
            self.has_started_media = true;
            return;
        };

        let next_dts_ticks = raw_dts_ticks.max(prev.dts_ticks + 1);
        let dur_ticks = (next_dts_ticks - prev.dts_ticks).min(u32::MAX as u64) as u32;
        let dur_us = (dts_us - prev.dts_us).max(1);

        if (1_000..=250_000).contains(&dur_us) {
            self.adapt_part_target(dur_us);
        }

        // Before adding `prev`, ensure adding it won't push a non-empty part past `PART-TARGET`
        // when the current part already meets the 85% `PART-TARGET` minimum.
        if self.variant == HlsVariant::LowLatency {
            let (has_queued, queued_dur_us) = {
                let lead = if is_video_lead {
                    self.video_track.as_ref().unwrap()
                } else {
                    self.audio_track.as_ref().unwrap()
                };
                (!lead.queued_samples.is_empty(), lead.queued_dur_us)
            };
            let min_85_us = (self.part_target_ms as i64) * 850;
            let max_target_us = (self.part_target_ms as i64) * 1_000;
            if has_queued && queued_dur_us >= min_85_us && queued_dur_us + dur_us > max_target_us {
                self.seal_part(true);
            }
        }

        let cts_offset =
            (pts_ticks - next_dts_ticks as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let queued_dur_after = {
            let lead = if is_video_lead {
                self.video_track.as_mut().unwrap()
            } else {
                self.audio_track.as_mut().unwrap()
            };
            lead.last_dur_ticks = dur_ticks;
            lead.last_dur_us = dur_us;
            lead.push_finalized(prev, dur_ticks, dur_us);
            lead.lookahead = Some(LookaheadSample {
                dts_us,
                dts_ticks: next_dts_ticks,
                cts_offset,
                is_sync,
                data,
            });
            lead.queued_dur_us
        };

        let seg_start = *self.seg_start_dts_us.get_or_insert(dts_us - dur_us);
        let elapsed_us = dts_us - seg_start;
        let tolerance_us = (self.frame_interval_us / 2).clamp(2_000, 25_000);

        if is_sync && elapsed_us + tolerance_us >= self.next_target_seg_us {
            self.seal_part_and_segment_on_boundary(elapsed_us).await;
            self.seg_start_dts_us = Some(dts_us);
        } else if self.variant == HlsVariant::LowLatency
            && queued_dur_after >= self.part_cut_threshold_us
        {
            self.seal_part(true);
        }
    }

    fn adapt_part_target(&mut self, sample_dur_us: i64) {
        self.frame_interval_us = sample_dur_us;
        let nominal_part_us = (self.configured_part_ms as i64) * 1_000;
        let frames_per_part = ((nominal_part_us + sample_dur_us / 2) / sample_dur_us).max(1);
        let expected_part_us = frames_per_part * sample_dur_us;
        let needed_target_ms = ((expected_part_us + 900) / 1_000).max(1) as u64;
        if needed_target_ms > self.part_target_ms {
            self.part_target_ms = needed_target_ms;
        }
        let min_86_us = ((self.part_target_ms as i64) * 1_000 * 86) / 100;
        let frame_boundary_us = expected_part_us - (sample_dur_us / 2);
        self.part_cut_threshold_us = frame_boundary_us.max(min_86_us).min(expected_part_us);
    }

    fn seal_part(&mut self, publish: bool) -> bool {
        let mut frags = SmallVec::<[Fmp4TrackFragment<'_>; 2]>::new();
        let mut part_dur_us = 0i64;
        let mut independent = false;

        let has_video = self.video_track.is_some();
        if let Some(vt) = &self.video_track {
            if !vt.queued_samples.is_empty() {
                part_dur_us = vt.queued_dur_us;
                independent = vt.queued_independent;
                frags.push(Fmp4TrackFragment {
                    track_id: vt.track_id,
                    base_decode_time: vt.queued_base_dts_ticks,
                    samples: &vt.queued_samples,
                });
            }
        }
        if let Some(at) = &self.audio_track {
            if !at.queued_samples.is_empty() {
                if !has_video || part_dur_us == 0 {
                    part_dur_us = at.queued_dur_us;
                    independent = !has_video;
                }
                frags.push(Fmp4TrackFragment {
                    track_id: at.track_id,
                    base_decode_time: at.queued_base_dts_ticks,
                    samples: &at.queued_samples,
                });
            }
        }

        if frags.is_empty() {
            return false;
        }

        let seq = self.frag_seq;
        self.frag_seq = self.frag_seq.wrapping_add(1).max(1);
        let bytes = write_media_part(seq, &frags);
        drop(frags);

        if let Some(vt) = &mut self.video_track {
            vt.queued_samples.clear();
            vt.queued_dur_us = 0;
            vt.queued_independent = false;
        }
        if let Some(at) = &mut self.audio_track {
            at.queued_samples.clear();
            at.queued_dur_us = 0;
            at.queued_independent = false;
        }

        let actual_ms = ((part_dur_us.max(1_000) + 900) / 1_000) as u64;
        if actual_ms > self.part_target_ms {
            self.part_target_ms = actual_ms;
        }

        let part_idx = self.active_parts.len();
        self.active_parts.push(CompletedPart {
            part_idx,
            duration_us: part_dur_us.max(1_000),
            independent,
            data: bytes,
        });

        if publish {
            self.mark_first_ready();
            self.publish_snapshot(false);
        }
        true
    }

    async fn seal_part_and_segment_on_boundary(&mut self, elapsed_us: i64) {
        self.seal_part(false);
        self.seal_segment(elapsed_us, false, true).await;
    }

    async fn flush_remaining_as_segment(&mut self, is_eof: bool) {
        if let Some(vt) = &mut self.video_track {
            vt.flush_lookahead();
        }
        if let Some(at) = &mut self.audio_track {
            at.flush_lookahead();
        }
        self.seal_part(false);
        let dur_us: i64 = self.active_parts.iter().map(|p| p.duration_us).sum();
        if dur_us > 0 {
            self.seal_segment(dur_us, is_eof, false).await;
        }
    }

    async fn seal_segment(&mut self, raw_duration_us: i64, is_eof: bool, update_drift: bool) {
        if self.active_parts.is_empty() {
            return;
        }

        let parts_sum_us: i64 = self.active_parts.iter().map(|p| p.duration_us).sum();
        let duration_us = if parts_sum_us > 0 {
            parts_sum_us
        } else {
            raw_duration_us.max(1_000)
        };

        let mut parts = SmallVec::<[CompletedPart; 16]>::new();
        std::mem::swap(&mut parts, &mut self.active_parts);
        let total_bytes: usize = parts.iter().map(|p| p.data.len()).sum();

        let msn = self.active_msn;
        self.active_msn += 1;
        let discontinuity = std::mem::replace(&mut self.active_discontinuity, false);

        if discontinuity || !update_drift {
            self.drift_expected_us = 0;
            self.drift_actual_us = 0;
            self.next_target_seg_us = self.nominal_fragment_us;
        } else {
            self.drift_expected_us += self.nominal_fragment_us;
            self.drift_actual_us += duration_us;
            let adjusted = self.drift_expected_us - self.drift_actual_us + self.nominal_fragment_us;
            self.next_target_seg_us = adjusted.clamp(
                self.nominal_fragment_us / 2,
                (self.nominal_fragment_us * 3) / 2,
            );
        }

        let rounded_secs = ((duration_us.max(0) + 500_000) / 1_000_000) as u64;
        if rounded_secs > self.target_duration_secs {
            self.target_duration_secs = rounded_secs;
        }

        if self.live_segments.len() >= self.live_seg_limit {
            if let Some(evicted) = self.live_segments.pop_front() {
                self.total_evicted_real_segments += 1;
                if evicted.discontinuity {
                    self.discontinuity_sequence += 1;
                }
                if self.retained_segments.len() >= RETENTION_SEGMENTS {
                    if let Some(dropped) = self.retained_segments.pop_front() {
                        if let Some(rec) = &self.recorder {
                            let _ = rec
                                .tx
                                .send(RecordJob::EvictSegment { msn: dropped.msn })
                                .await;
                        }
                    }
                }
                self.retained_segments.push_back(evicted);
            }
        }

        let completed = CompletedSegment {
            msn,
            init_version: self.active_init_version,
            duration_us,
            discontinuity,
            is_eof,
            parts,
            total_bytes,
        };

        if let Some(rec) = &self.recorder {
            let chunk_bytes = completed.parts.iter().map(|p| p.data.clone()).collect();
            let _ = rec
                .tx
                .send(RecordJob::Segment {
                    msn,
                    init_version: completed.init_version,
                    duration_us,
                    discontinuity,
                    parts: chunk_bytes,
                    total_bytes,
                })
                .await;
        }

        self.live_segments.push_back(completed);
        self.recompute_bandwidth();
        self.gc_init_segments();
        self.mark_first_ready();
        self.publish_snapshot(is_eof);
    }

    fn recompute_bandwidth(&mut self) {
        if self.live_segments.is_empty() {
            return;
        }
        let mut max_bps = 0u64;
        let mut sum_bytes = 0u128;
        let mut sum_us = 0u128;
        for seg in &self.live_segments {
            let us = seg.duration_us.max(1) as u128;
            let bps = ((seg.total_bytes as u128) * 8 * 1_000_000 / us) as u64;
            max_bps = max_bps.max(bps);
            sum_bytes += seg.total_bytes as u128;
            sum_us += us;
        }
        if let Some(avg_bps) = (sum_bytes * 8 * 1_000_000).checked_div(sum_us) {
            self.max_bandwidth_bps = max_bps.max(64_000);
            self.avg_bandwidth_bps = (avg_bps as u64).max(64_000);
        }
    }

    fn mark_first_ready(&self) {
        if !self.control.first_ready.swap(true, Ordering::Release) {
            self.control.ready_notify.notify_waiters();
        }
    }

    fn publish_snapshot(&self, closed: bool) {
        let has_content = !self.live_segments.is_empty() || !self.active_parts.is_empty();
        let mut snap = Fmp4Snapshot {
            variant: self.variant,
            has_content,
            closed,
            stream_name: self.key.stream().to_owned(),
            prefix: self.prefix.clone(),
            target_duration_secs: self.target_duration_secs,
            part_target_ms: self.part_target_ms,
            discontinuity_sequence: self.discontinuity_sequence,
            codecs: self.codecs.clone(),
            resolution: self.resolution,
            max_bandwidth_bps: self.max_bandwidth_bps,
            avg_bandwidth_bps: self.avg_bandwidth_bps,
            init_segments: self.init_segments.clone(),
            retained_segments: self.retained_segments.iter().cloned().collect(),
            live_segments: self.live_segments.iter().cloned().collect(),
            total_evicted_real_segments: self.total_evicted_real_segments,
            active_msn: self.active_msn,
            active_init_version: self.active_init_version,
            active_discontinuity: self.active_discontinuity,
            active_parts: self.active_parts.clone(),
            default_playlist_cache: Bytes::new(),
        };
        if has_content {
            snap.default_playlist_cache = snap.render_media_playlist_inner(false, "");
        }
        let _ = self.watch_tx.send_replace(Arc::new(snap));
    }
}

fn strip_annexb(nalu: &[u8]) -> &[u8] {
    if let Some(rest) = nalu.strip_prefix(&[0, 0, 0, 1]) {
        rest
    } else if let Some(rest) = nalu.strip_prefix(&[0, 0, 1]) {
        rest
    } else {
        nalu
    }
}

/// Packs raw video NALUs into 4-byte BE length-prefixed ISO BMFF (`avc1` / `hvc1`) sample format,
/// stripping Annex-B start codes, AUDs, and out-of-band parameter sets (`SPS`/`PPS`/`VPS`).
fn pack_length_prefixed_video(codec: VideoCodec, units: &[Bytes]) -> Option<Bytes> {
    let mut total_len = 0usize;
    for raw in units {
        let u = strip_annexb(raw);
        if u.is_empty() || should_strip_nalu(codec, u[0]) {
            continue;
        }
        total_len += 4 + u.len();
    }
    if total_len == 0 {
        return None;
    }

    let mut buf = Vec::with_capacity(total_len);
    for raw in units {
        let u = strip_annexb(raw);
        if u.is_empty() || should_strip_nalu(codec, u[0]) {
            continue;
        }
        buf.extend_from_slice(&(u.len() as u32).to_be_bytes());
        buf.extend_from_slice(u);
    }
    Some(Bytes::from(buf))
}

#[inline]
fn should_strip_nalu(codec: VideoCodec, header_byte: u8) -> bool {
    match codec {
        VideoCodec::H264 => matches!(header_byte & 0x1F, 7..=9),
        VideoCodec::H265 => matches!((header_byte >> 1) & 0x3F, 32..=35),
        _ => false,
    }
}
