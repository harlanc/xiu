use std::sync::Arc;

use bytes::BytesMut;
use xiu_codec::aac::adts_frame;
use xiu_core::hub::Stream;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, Rational, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, RingReader, TrackCatalog};
use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME, TS_PACKET_SIZE};
use xmpegts::ts::TsMuxer;

use crate::config::DEFAULT_MAX_TS_PAYLOAD_SIZE;
use crate::conn::SrtConnection;
use crate::errors::SrtError;

const TS_BASE_OFFSET_90K: i64 = 90_000;

/// Remultiplexes `MediaFrame`s from `xiu_core::hub::Stream` into `<= 1316B` (`7 * 188B`)
/// MPEG-TS datagrams over an `SrtConnection`.
///
/// Role-agnostic: serves both Listener-accepted SRT viewers today and Caller Push Relay in Phase 2.
pub struct SrtPlayer {
    ts_muxer: TsMuxer,
    video_pid: Option<u16>,
    video_codec: Option<VideoCodec>,
    audio_pid: Option<u16>,
    video_cfg: Option<Arc<VideoCodecConfig>>,
    audio_cfg: Option<Arc<AudioCodecConfig>>,
    max_ts_payload_size: usize,
    staging: BytesMut,
}

impl SrtPlayer {
    pub fn new(max_ts_payload_size: usize) -> Self {
        let aligned = (max_ts_payload_size / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let max_ts = aligned.clamp(TS_PACKET_SIZE, DEFAULT_MAX_TS_PAYLOAD_SIZE);
        Self {
            ts_muxer: TsMuxer::new(),
            video_pid: None,
            video_codec: None,
            audio_pid: None,
            video_cfg: None,
            audio_cfg: None,
            max_ts_payload_size: max_ts,
            staging: BytesMut::with_capacity(max_ts * 2),
        }
    }

    pub async fn run(
        mut conn: SrtConnection,
        stream: Arc<Stream>,
        mut reader: RingReader,
    ) -> Result<(), SrtError> {
        let mut player = Self::new(conn.max_ts_payload_size);
        let init_cat = reader.tracks();
        player.sync_catalog(&init_cat)?;

        loop {
            tokio::select! {
                biased;
                incoming = conn.recv_data() => {
                    if incoming.is_none() {
                        break;
                    }
                }
                batch = reader.next_batch(32) => {
                    match batch {
                        ReadBatch::TracksUpdated(cat) => {
                            if matches!(cat.audio.as_deref(), Some(AudioCodecConfig::Opus { .. })) {
                                let policy = LagPolicy::LiveSmooth { initial_gops: 1 };
                                reader = stream.upgrade_aac_reader(
                                    reader,
                                    policy,
                                    xiu_codec::transcode::opus_to_aac_bridge,
                                );
                                let bridged = reader.tracks();
                                player.sync_catalog(&bridged)?;
                            } else {
                                player.sync_catalog(&cat)?;
                            }
                        }
                        ReadBatch::Frames { items, .. } => {
                            for frame in &items {
                                player.mux_and_send_frame(frame, &conn).await?;
                            }
                            player.flush_staging(&conn).await?;
                        }
                        ReadBatch::Closed => {
                            player.flush_staging(&conn).await?;
                            conn.close().await;
                            break;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn sync_catalog(&mut self, cat: &TrackCatalog) -> Result<(), SrtError> {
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
        if matches!(cat.audio.as_deref(), Some(AudioCodecConfig::Aac { .. })) {
            let _ = self.ensure_audio_pid()?;
        }
        self.video_cfg = cat.video.clone();
        self.audio_cfg = cat.audio.clone();
        Ok(())
    }

    fn ensure_video_pid(&mut self, codec: VideoCodec) -> Result<Option<u16>, SrtError> {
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
        let pid = self
            .ts_muxer
            .add_stream(stream_type, BytesMut::new())
            .map_err(|e| SrtError::InvalidConfig(format!("TsMuxer video add_stream error: {e}")))?;
        self.video_pid = Some(pid);
        self.video_codec = Some(codec);
        Ok(Some(pid))
    }

    fn ensure_audio_pid(&mut self) -> Result<u16, SrtError> {
        if let Some(pid) = self.audio_pid {
            return Ok(pid);
        }
        let pid = self
            .ts_muxer
            .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
            .map_err(|e| SrtError::InvalidConfig(format!("TsMuxer audio add_stream error: {e}")))?;
        self.audio_pid = Some(pid);
        Ok(pid)
    }

    async fn mux_and_send_frame(
        &mut self,
        frame: &MediaFrame,
        conn: &SrtConnection,
    ) -> Result<(), SrtError> {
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
                let mut payload = BytesMut::with_capacity(frame.byte_len() + 96);
                match codec {
                    VideoCodec::H264 => {
                        if *is_keyframe {
                            let has_inline_params = units
                                .iter()
                                .any(|u| matches!(u.first().map(|b| b & 0x1F), Some(7 | 8)));
                            if !has_inline_params {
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
                            if u.is_empty() || (u[0] & 0x1F) == 9 {
                                continue;
                            }
                            payload.extend_from_slice(&[0, 0, 0, 1]);
                            payload.extend_from_slice(u);
                        }
                    }
                    VideoCodec::H265 => {
                        if *is_keyframe {
                            let has_inline_params = units.iter().any(|u| {
                                matches!(u.first().map(|b| (b >> 1) & 0x3F), Some(32..=34))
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
                            if u.is_empty() || ((u[0] >> 1) & 0x3F) == 35 {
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

                let pts_90k = TS_BASE_OFFSET_90K
                    + Rational::rescale(frame.pts_us, Rational::US, Rational::MPEG_90K).max(0);
                let dts_90k = TS_BASE_OFFSET_90K
                    + Rational::rescale(frame.dts_us, Rational::US, Rational::MPEG_90K).max(0);
                let flags = if *is_keyframe { MPEG_FLAG_IDR_FRAME } else { 0 };

                self.ts_muxer
                    .write(video_pid, pts_90k, dts_90k, flags, payload)
                    .map_err(|e| SrtError::InvalidConfig(format!("TsMuxer video write: {e}")))?;

                let ts_out = self.ts_muxer.get_data();
                self.stage_and_drain(ts_out, conn).await?;
            }
            FramePayload::Audio {
                codec: AudioCodec::Aac,
                data,
            } => {
                let Some(AudioCodecConfig::Aac { asc, .. }) = self.audio_cfg.as_deref() else {
                    return Ok(());
                };
                let asc = asc.clone();
                let Ok(adts) = adts_frame(&asc, data) else {
                    return Ok(());
                };
                let audio_pid = self.ensure_audio_pid()?;
                let pts_90k = TS_BASE_OFFSET_90K
                    + Rational::rescale(frame.pts_us, Rational::US, Rational::MPEG_90K).max(0);
                let dts_90k = TS_BASE_OFFSET_90K
                    + Rational::rescale(frame.dts_us, Rational::US, Rational::MPEG_90K).max(0);

                self.ts_muxer
                    .write(audio_pid, pts_90k, dts_90k, 0, adts)
                    .map_err(|e| SrtError::InvalidConfig(format!("TsMuxer audio write: {e}")))?;

                let ts_out = self.ts_muxer.get_data();
                self.stage_and_drain(ts_out, conn).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn stage_and_drain(
        &mut self,
        ts_bytes: BytesMut,
        conn: &SrtConnection,
    ) -> Result<(), SrtError> {
        if ts_bytes.is_empty() {
            return Ok(());
        }
        self.staging.extend_from_slice(&ts_bytes);
        let mut sent_pkts = 0usize;
        while self.staging.len() >= self.max_ts_payload_size {
            let chunk = self.staging.split_to(self.max_ts_payload_size).freeze();
            conn.send_data(conn.elapsed_us(), chunk).await?;
            sent_pkts += 1;
            if sent_pkts.is_multiple_of(32) {
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }

    async fn flush_staging(&mut self, conn: &SrtConnection) -> Result<(), SrtError> {
        let aligned_len = (self.staging.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let mut sent_pkts = 0usize;
        let mut remaining = aligned_len;
        while remaining > 0 {
            let take = remaining.min(self.max_ts_payload_size);
            let chunk = self.staging.split_to(take).freeze();
            remaining -= take;
            conn.send_data(conn.elapsed_us(), chunk).await?;
            sent_pkts += 1;
            if sent_pkts.is_multiple_of(32) {
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }
}
