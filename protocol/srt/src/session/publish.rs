use std::sync::Arc;

use bytes::Bytes;
use smallvec::SmallVec;
use xiu_codec::{
    aac::parse_adts_frames, h264::parse_sps_dimensions, h265::parse_hevc_sps_dimensions,
    nalu::split_annexb_nalus,
};
use xiu_core::hub::PublisherGuard;
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, Rational, VideoCodec, VideoCodecConfig,
};
use xmpegts::define::epsi_stream_type;
use xmpegts::demux::{DemuxedEsPacket, TsDemuxer};

use crate::conn::SrtConnection;
use crate::errors::SrtError;

/// Demultiplexes incoming MPEG-TS payloads from an `SrtConnection` and pushes normalized
/// zero-copy `MediaFrame`s into `xiu_core::hub::Hub`.
///
/// Role-agnostic: serves both Listener-accepted publishers today and Caller Pull Relay in Phase 2.
pub struct SrtPublisher {
    guard: PublisherGuard,
    demuxer: TsDemuxer,
    normalizer: TimelineNormalizer,
    last_video_dts_us: i64,
    last_audio_dts_us: i64,
    h264_sps: Option<Bytes>,
    h264_pps: Option<Bytes>,
    h265_vps: Option<Bytes>,
    h265_sps: Option<Bytes>,
    h265_pps: Option<Bytes>,
    es_batch: Vec<DemuxedEsPacket>,
}

impl SrtPublisher {
    pub fn new(guard: PublisherGuard) -> Self {
        Self {
            guard,
            demuxer: TsDemuxer::new(),
            normalizer: TimelineNormalizer::new(),
            last_video_dts_us: 0,
            last_audio_dts_us: 0,
            h264_sps: None,
            h264_pps: None,
            h265_vps: None,
            h265_sps: None,
            h265_pps: None,
            es_batch: Vec::with_capacity(8),
        }
    }

    pub async fn run(mut conn: SrtConnection, guard: PublisherGuard) -> Result<(), SrtError> {
        let mut publisher = Self::new(guard);

        loop {
            tokio::select! {
                biased;
                _ = publisher.guard.stream.cancelled() => {
                    conn.close().await;
                    return Ok(());
                }
                item = conn.recv_data() => {
                    match item {
                        Some((_srt_ts_us, chunk)) => {
                            publisher.on_ts_chunk(&chunk);
                        }
                        None => {
                            publisher.flush();
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    pub fn on_ts_chunk(&mut self, chunk: &[u8]) {
        self.es_batch.clear();
        if self.demuxer.push(chunk, &mut self.es_batch).is_ok() {
            self.drain_es_batch();
        }
    }

    pub fn flush(&mut self) {
        self.es_batch.clear();
        self.demuxer.flush(&mut self.es_batch);
        self.drain_es_batch();
    }

    fn drain_es_batch(&mut self) {
        let mut batch = std::mem::take(&mut self.es_batch);
        for es in batch.drain(..) {
            self.on_es_packet(es);
        }
        self.es_batch = batch;
    }

    fn on_es_packet(&mut self, es: DemuxedEsPacket) {
        let is_audio = matches!(
            es.stream_type,
            epsi_stream_type::PSI_STREAM_AAC | epsi_stream_type::PSI_STREAM_MPEG4_AAC
        );
        let (dts_us, pts_us) = self.normalize_90k(is_audio, es.dts_90k, es.pts_90k);

        match es.stream_type {
            epsi_stream_type::PSI_STREAM_H264 => {
                self.on_h264_access_unit(&es.payload, dts_us, pts_us);
            }
            epsi_stream_type::PSI_STREAM_H265 => {
                self.on_h265_access_unit(&es.payload, dts_us, pts_us);
            }
            epsi_stream_type::PSI_STREAM_AAC | epsi_stream_type::PSI_STREAM_MPEG4_AAC => {
                self.on_aac_pes(&es.payload, dts_us);
            }
            _ => {}
        }
    }

    /// Maps both tracks onto one timeline. Muxers interleave audio and video with an offset, so
    /// DTS is only kept monotonic within a track, not across tracks.
    fn normalize_90k(
        &mut self,
        is_audio: bool,
        dts_90k: Option<i64>,
        pts_90k: Option<i64>,
    ) -> (i64, i64) {
        let last_dts_us = if is_audio {
            &mut self.last_audio_dts_us
        } else {
            &mut self.last_video_dts_us
        };
        let Some(raw_dts) = dts_90k.or(pts_90k) else {
            return (*last_dts_us, *last_dts_us);
        };
        let dts_us = self
            .normalizer
            .normalize(raw_dts as u32, 90_000)
            .max(*last_dts_us);
        *last_dts_us = dts_us;
        let cts_90k = pts_90k.unwrap_or(raw_dts) - raw_dts;
        let cts_us = Rational::rescale(cts_90k, Rational::MPEG_90K, Rational::US);
        let pts_us = (dts_us + cts_us).max(0);
        (dts_us, pts_us)
    }

    fn on_h264_access_unit(&mut self, payload: &Bytes, dts_us: i64, pts_us: i64) {
        let nalus = split_annexb_nalus(payload);
        if nalus.is_empty() {
            return;
        }

        let mut cfg_updated = false;
        let mut is_keyframe = false;
        let mut units: SmallVec<[Bytes; 4]> = SmallVec::new();

        for u in nalus {
            if u.is_empty() {
                continue;
            }
            let nalu_type = u[0] & 0x1F;
            match nalu_type {
                7 => {
                    if self.h264_sps.as_ref() != Some(&u) {
                        self.h264_sps = Some(u);
                        cfg_updated = true;
                    }
                }
                8 => {
                    if self.h264_pps.as_ref() != Some(&u) {
                        self.h264_pps = Some(u);
                        cfg_updated = true;
                    }
                }
                9 => {}
                5 => {
                    is_keyframe = true;
                    units.push(u);
                }
                _ => {
                    units.push(u);
                }
            }
        }

        if cfg_updated {
            if let (Some(sps), Some(pps)) = (&self.h264_sps, &self.h264_pps) {
                let (width, height) = parse_sps_dimensions(sps);
                self.guard
                    .stream
                    .ring
                    .set_video_config(VideoCodecConfig::H264 {
                        sps: sps.clone(),
                        pps: pps.clone(),
                        width,
                        height,
                    });
            }
        }

        if units.is_empty() {
            return;
        }
        let total_bytes: usize = units.iter().map(Bytes::len).sum();
        self.guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us,
            pts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H264,
                is_keyframe,
                units: units.into_vec().into(),
                total_bytes,
            },
        }));
    }

    fn on_h265_access_unit(&mut self, payload: &Bytes, dts_us: i64, pts_us: i64) {
        let nalus = split_annexb_nalus(payload);
        if nalus.is_empty() {
            return;
        }

        let mut cfg_updated = false;
        let mut is_keyframe = false;
        let mut units: SmallVec<[Bytes; 4]> = SmallVec::new();

        for u in nalus {
            if u.is_empty() {
                continue;
            }
            let nalu_type = (u[0] >> 1) & 0x3F;
            match nalu_type {
                32 => {
                    if self.h265_vps.as_ref() != Some(&u) {
                        self.h265_vps = Some(u);
                        cfg_updated = true;
                    }
                }
                33 => {
                    if self.h265_sps.as_ref() != Some(&u) {
                        self.h265_sps = Some(u);
                        cfg_updated = true;
                    }
                }
                34 => {
                    if self.h265_pps.as_ref() != Some(&u) {
                        self.h265_pps = Some(u);
                        cfg_updated = true;
                    }
                }
                35 => {}
                16..=21 => {
                    is_keyframe = true;
                    units.push(u);
                }
                _ => {
                    units.push(u);
                }
            }
        }

        if cfg_updated {
            if let (Some(sps), Some(pps)) = (&self.h265_sps, &self.h265_pps) {
                let vps = self.h265_vps.clone().unwrap_or_default();
                let (width, height) = parse_hevc_sps_dimensions(sps);
                self.guard
                    .stream
                    .ring
                    .set_video_config(VideoCodecConfig::H265 {
                        vps,
                        sps: sps.clone(),
                        pps: pps.clone(),
                        width,
                        height,
                    });
            }
        }

        if units.is_empty() {
            return;
        }
        let total_bytes: usize = units.iter().map(Bytes::len).sum();
        self.guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us,
            pts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe,
                units: units.into_vec().into(),
                total_bytes,
            },
        }));
    }

    fn on_aac_pes(&mut self, payload: &Bytes, base_dts_us: i64) {
        let frames = parse_adts_frames(payload);
        for (idx, adts) in frames.into_iter().enumerate() {
            self.guard
                .stream
                .ring
                .set_audio_config(AudioCodecConfig::Aac {
                    asc: adts.asc,
                    sample_rate: adts.sample_rate,
                    channels: adts.channels,
                });

            let offset_us = if idx == 0 {
                0
            } else {
                Rational::rescale(
                    (idx as i64) * 1024,
                    Rational {
                        num: 1,
                        den: adts.sample_rate.max(1),
                    },
                    Rational::US,
                )
            };
            let ts_us = base_dts_us + offset_us;
            self.guard.stream.ring.push(Arc::new(MediaFrame {
                dts_us: ts_us,
                pts_us: ts_us,
                payload: FramePayload::Audio {
                    codec: AudioCodec::Aac,
                    data: adts.raw_aac,
                },
            }));
        }
    }
}
