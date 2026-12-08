//! IETF `draft-ietf-moq-loc-04` Low Overhead Container (LOC) codec
//! and zero-copy `xiu_core::media::MediaFrame` packing / unpacking across
//! H.264 (AVCC / Annex-B), H.265 (HVCC / Annex-B), AV1 (OBU), AAC, and Opus.

use std::sync::Arc;

use bytes::{BufMut, Bytes, BytesMut};
use smallvec::SmallVec;
use xiu_core::media::{
    AudioCodec, FramePayload, MediaFrame, Rational, VideoCodec, VideoCodecConfig,
};

use crate::error::MoqError;
use crate::varint::{encode_varint, varint_len, Decoder};

pub const LOC_PROP_TIMESTAMP_DRAFT03: u64 = 0x06;
pub const LOC_PROP_TIMESCALE: u64 = 0x08;
pub const LOC_PROP_VIDEO_CONFIG: u64 = 0x0D;
pub const LOC_PROP_TIMESTAMP: u64 = 0x10;

pub const MAX_LOC_PROPERTIES_LEN: usize = 64 * 1024;
const MAX_LOC_KVP_COUNT: usize = 64;
const MAX_LOC_ODD_VALUE_LEN: usize = u16::MAX as usize;

/// Parsed or constructible `draft-ietf-moq-loc-04` Object container frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocFrame {
    /// Raw presentation timestamp in `timescale` units (microseconds when `timescale` is `None`).
    pub timestamp: u64,
    /// Optional per-frame `0x08` timescale override (Hz).
    pub timescale: Option<u32>,
    /// Presentation timestamp converted to microseconds (`Rational::US`).
    pub pts_us: i64,
    /// Zero-copy slice of the codec bitstream following the LOC property header.
    pub payload: Bytes,
}

impl LocFrame {
    pub fn with_micros(pts_us: u64, payload: Bytes) -> Result<Self, MoqError> {
        let signed =
            i64::try_from(pts_us).map_err(|_| MoqError::Loc("LOC timestamp overflows i64"))?;
        Ok(Self {
            timestamp: pts_us,
            timescale: None,
            pts_us: signed,
            payload,
        })
    }

    /// Returns `true` when `payload` is empty (`moq-mux` appends a 0-byte LOC frame at the end
    /// of a video Group to signal the last frame's end timestamp; ingest must drop it).
    #[inline]
    pub fn is_group_end_marker(&self) -> bool {
        self.payload.is_empty()
    }

    /// Encodes this LOC frame into a `Bytes` buffer using `draft-04` `0x10` Timestamp.
    pub fn encode(&self) -> Result<Bytes, MoqError> {
        let mut props = BytesMut::with_capacity(16);
        let mut prev_id = 0u64;
        if let Some(ts) = self.timescale {
            if ts == 0 {
                return Err(MoqError::Loc("zero LOC timescale"));
            }
            encode_varint(LOC_PROP_TIMESCALE, &mut props)?;
            encode_varint(u64::from(ts), &mut props)?;
            prev_id = LOC_PROP_TIMESCALE;
        }
        encode_varint(LOC_PROP_TIMESTAMP - prev_id, &mut props)?;
        encode_varint(self.timestamp, &mut props)?;

        let mut out = BytesMut::with_capacity(8 + props.len() + self.payload.len());
        encode_varint(props.len() as u64, &mut out)?;
        out.extend_from_slice(&props);
        out.extend_from_slice(&self.payload);
        Ok(out.freeze())
    }

    /// Zero-copy decode of a `draft-04` (or `draft-03`) LOC Object payload.
    pub fn decode(buf: Bytes) -> Result<Self, MoqError> {
        let mut dec = Decoder::new(&buf);
        let raw_props_len = dec
            .read_varint()
            .map_err(|_| MoqError::Loc("truncated LOC properties_length"))?;
        let props_len = usize::try_from(raw_props_len)
            .map_err(|_| MoqError::Loc("LOC properties_length overflow"))?;
        if props_len > MAX_LOC_PROPERTIES_LEN || props_len > dec.remaining() {
            return Err(MoqError::Loc("malformed LOC properties_length"));
        }

        let mut props = dec
            .read_sub(props_len)
            .map_err(|_| MoqError::Loc("truncated LOC properties block"))?;
        let payload_offset = dec.position();

        let mut ts_draft04: Option<u64> = None;
        let mut ts_draft03: Option<u64> = None;
        let mut timescale: Option<u32> = None;
        let mut prev_id = 0u64;
        let mut count = 0usize;

        while !props.is_empty() {
            if count >= MAX_LOC_KVP_COUNT {
                return Err(MoqError::Loc("too many LOC properties"));
            }
            let delta = props
                .read_varint()
                .map_err(|_| MoqError::Loc("truncated LOC property key"))?;
            let id = if count == 0 {
                delta
            } else {
                prev_id
                    .checked_add(delta)
                    .ok_or(MoqError::Loc("LOC property key delta overflow"))?
            };
            prev_id = id;
            count += 1;

            if id.is_multiple_of(2) {
                let val = props
                    .read_varint()
                    .map_err(|_| MoqError::Loc("truncated LOC even property value"))?;
                match id {
                    LOC_PROP_TIMESTAMP => ts_draft04 = Some(val),
                    LOC_PROP_TIMESTAMP_DRAFT03 => ts_draft03 = Some(val),
                    LOC_PROP_TIMESCALE => {
                        if val == 0 || val > u64::from(u32::MAX) {
                            return Err(MoqError::Loc("invalid LOC timescale property"));
                        }
                        timescale = Some(val as u32);
                    }
                    _ => {}
                }
            } else {
                let bytes = props
                    .read_varint_bytes()
                    .map_err(|_| MoqError::Loc("truncated LOC odd property bytes"))?;
                if bytes.len() > MAX_LOC_ODD_VALUE_LEN {
                    return Err(MoqError::Loc("LOC odd property exceeds 65535 bytes"));
                }
            }
        }

        let timestamp = ts_draft04
            .or(ts_draft03)
            .ok_or(MoqError::Loc("missing LOC timestamp property"))?;
        let raw_i64 =
            i64::try_from(timestamp).map_err(|_| MoqError::Loc("LOC timestamp overflows i64"))?;
        let pts_us = match timescale {
            None | Some(1_000_000) => raw_i64,
            Some(hz) => {
                let from = Rational::new(1, hz).map_err(|_| MoqError::Loc("zero LOC timescale"))?;
                Rational::checked_rescale(raw_i64, from, Rational::US)
                    .map_err(|_| MoqError::Loc("LOC timestamp rescale overflow"))?
            }
        };

        Ok(Self {
            timestamp,
            timescale,
            pts_us,
            payload: buf.slice(payload_offset..),
        })
    }
}

/// Shared per-stream PTS origin guard ensuring LOC `u64` timestamps stay non-negative
/// while preserving exact A/V sync when an upstream source begins with negative `pts_us`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocPtsNormalizer {
    offset_us: Option<i64>,
}

impl LocPtsNormalizer {
    pub const fn new() -> Self {
        Self { offset_us: None }
    }

    #[inline]
    pub fn to_wire_pts_us(&mut self, pts_us: i64) -> u64 {
        let offset = *self.offset_us.get_or_insert_with(|| {
            if pts_us < 0 {
                pts_us.saturating_neg()
            } else {
                0
            }
        });
        pts_us.saturating_add(offset).max(0) as u64
    }
}

#[inline]
fn write_loc_micros_header(pts_us: u64, out: &mut BytesMut) -> Result<(), MoqError> {
    // Property block: `[0x10 (1 byte)] [pts_us (1..8 bytes)]`
    let props_len = 1 + varint_len(pts_us)?;
    encode_varint(props_len as u64, out)?;
    out.put_u8(LOC_PROP_TIMESTAMP as u8);
    encode_varint(pts_us, out)?;
    Ok(())
}

/// Packs a `xiu_core::media::MediaFrame` into a `draft-ietf-moq-loc-04` Object payload:
/// - H.264 / H.265: `4-byte BE length + raw NALU` (matching `avcC`/`hvcC` in MSF Catalog);
/// - AV1: canonical Low-Overhead OBUs (`obu_has_size_field = 1`, `TD`/`PADDING` stripped);
/// - AAC / Opus: raw encoded audio access unit;
/// - MetaData: returns `Ok(None)`.
pub fn pack_media_frame(
    frame: &MediaFrame,
    pts_norm: &mut LocPtsNormalizer,
) -> Result<Option<Bytes>, MoqError> {
    match &frame.payload {
        FramePayload::MetaData { .. } => Ok(None),
        FramePayload::Audio { codec, data } => {
            if !matches!(codec, AudioCodec::Aac | AudioCodec::Opus) || data.is_empty() {
                return Ok(None);
            }
            let wire_pts = pts_norm.to_wire_pts_us(frame.pts_us);
            let mut out = BytesMut::with_capacity(12 + data.len());
            write_loc_micros_header(wire_pts, &mut out)?;
            out.extend_from_slice(data);
            Ok(Some(out.freeze()))
        }
        FramePayload::Video { codec, units, .. } => match codec {
            VideoCodec::H264 | VideoCodec::H265 => {
                let mut stripped: SmallVec<[Bytes; 8]> = SmallVec::with_capacity(units.len());
                let mut body_len = 0usize;
                for u in units.iter() {
                    let clean = xiu_codec::nalu::strip_annexb_prefix(u.clone());
                    if clean.is_empty() || u32::try_from(clean.len()).is_err() {
                        continue;
                    }
                    body_len += 4 + clean.len();
                    stripped.push(clean);
                }
                if stripped.is_empty() {
                    return Ok(None);
                }
                let wire_pts = pts_norm.to_wire_pts_us(frame.pts_us);
                let mut out = BytesMut::with_capacity(12 + body_len);
                write_loc_micros_header(wire_pts, &mut out)?;
                for nalu in stripped {
                    out.put_u32(nalu.len() as u32);
                    out.extend_from_slice(&nalu);
                }
                Ok(Some(out.freeze()))
            }
            VideoCodec::Av1 => {
                let Some(obu_sample) = xiu_codec::av1::pack_av1_isobmff_sample(units) else {
                    return Ok(None);
                };
                let wire_pts = pts_norm.to_wire_pts_us(frame.pts_us);
                let mut out = BytesMut::with_capacity(12 + obu_sample.len());
                write_loc_micros_header(wire_pts, &mut out)?;
                out.extend_from_slice(&obu_sample);
                Ok(Some(out.freeze()))
            }
        },
    }
}

/// Output of `LocVideoUnpacker::unpack`, carrying the reconstructed zero-copy `MediaFrame`
/// and any newly discovered in-band `VideoCodecConfig` (`SPS/PPS/VPS/OBU_SEQUENCE_HEADER`).
#[derive(Debug)]
pub struct UnpackedVideoFrame {
    pub frame: MediaFrame,
    pub discovered_config: Option<VideoCodecConfig>,
}

/// Stateful per-video-track LOC unpacker:
/// - Drops `moq-mux` 0-byte LOC group-end duration markers without advancing `dts_us`;
/// - Reconstructs strictly monotonic microsecond `dts_us` across B-frame `pts_us` reordering;
/// - Splits length-prefixed (`avcC`/`hvcC`) or Annex-B (`initData` absent) NALUs / AV1 OBUs zero-copy;
/// - Extracts in-band `VideoCodecConfig` when keyframes carry parameter sets.
#[derive(Clone, Debug)]
pub struct LocVideoUnpacker {
    codec: VideoCodec,
    nalu_len_size: Option<usize>,
    last_dts_us: Option<i64>,
    vps: Option<Bytes>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    last_emitted_config: Option<VideoCodecConfig>,
}

impl LocVideoUnpacker {
    pub fn new(
        codec: VideoCodec,
        nalu_len_size: Option<usize>,
        initial_config: Option<VideoCodecConfig>,
    ) -> Self {
        let (mut vps, mut sps, mut pps) = (None, None, None);
        match &initial_config {
            Some(VideoCodecConfig::H264 { sps: s, pps: p, .. }) => {
                sps = Some(s.clone());
                pps = Some(p.clone());
            }
            Some(VideoCodecConfig::H265 {
                vps: v,
                sps: s,
                pps: p,
                ..
            }) => {
                if !v.is_empty() {
                    vps = Some(v.clone());
                }
                sps = Some(s.clone());
                pps = Some(p.clone());
            }
            _ => {}
        }
        Self {
            codec,
            nalu_len_size,
            last_dts_us: None,
            vps,
            sps,
            pps,
            last_emitted_config: initial_config,
        }
    }

    pub fn unpack(&mut self, raw_object: Bytes) -> Result<Option<UnpackedVideoFrame>, MoqError> {
        let loc = LocFrame::decode(raw_object)?;
        if loc.is_group_end_marker() {
            return Ok(None);
        }

        let mut discovered_config = None;
        let (units_vec, is_keyframe): (Vec<Bytes>, bool) = match self.codec {
            VideoCodec::H264 => {
                let units = self.split_h26x_units(&loc.payload);
                if units.is_empty() {
                    return Err(MoqError::Loc("malformed H.264 NALU framing in LOC payload"));
                }
                let mut kf = false;
                let mut ps_touched = false;
                for u in &units {
                    match u[0] & 0x1F {
                        5 => kf = true,
                        7 => {
                            self.sps = Some(u.clone());
                            ps_touched = true;
                        }
                        8 => {
                            self.pps = Some(u.clone());
                            ps_touched = true;
                        }
                        _ => {}
                    }
                }
                if ps_touched {
                    if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                        let (width, height) = xiu_codec::h264::parse_sps_dimensions(sps);
                        let cfg = VideoCodecConfig::H264 {
                            sps: sps.clone(),
                            pps: pps.clone(),
                            width,
                            height,
                        };
                        if self.last_emitted_config.as_ref() != Some(&cfg) {
                            self.last_emitted_config = Some(cfg.clone());
                            discovered_config = Some(cfg);
                        }
                    }
                }
                (units, kf)
            }
            VideoCodec::H265 => {
                let units = self.split_h26x_units(&loc.payload);
                if units.is_empty() {
                    return Err(MoqError::Loc("malformed H.265 NALU framing in LOC payload"));
                }
                let mut kf = false;
                let mut ps_touched = false;
                for u in &units {
                    let nal_type = (u[0] >> 1) & 0x3F;
                    match nal_type {
                        16..=21 => kf = true,
                        32 => {
                            self.vps = Some(u.clone());
                            ps_touched = true;
                        }
                        33 => {
                            self.sps = Some(u.clone());
                            ps_touched = true;
                        }
                        34 => {
                            self.pps = Some(u.clone());
                            ps_touched = true;
                        }
                        _ => {}
                    }
                }
                if ps_touched {
                    if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                        let (width, height) = xiu_codec::h265::parse_hevc_sps_dimensions(sps);
                        let cfg = VideoCodecConfig::H265 {
                            vps: self.vps.clone().unwrap_or_default(),
                            sps: sps.clone(),
                            pps: pps.clone(),
                            width,
                            height,
                        };
                        if self.last_emitted_config.as_ref() != Some(&cfg) {
                            self.last_emitted_config = Some(cfg.clone());
                            discovered_config = Some(cfg);
                        }
                    }
                }
                (units, kf)
            }
            VideoCodec::Av1 => {
                let obus = xiu_codec::av1::split_av1_obus(&loc.payload);
                if obus.is_empty() {
                    return Err(MoqError::Loc("malformed AV1 OBU framing in LOC payload"));
                }
                let kf = xiu_codec::av1::is_av1_keyframe(&obus);
                for u in &obus {
                    if let Some((xiu_codec::av1::OBU_SEQUENCE_HEADER, _, _, _)) =
                        xiu_codec::av1::parse_obu_unit(u)
                    {
                        if let Some((raw_av1c, seq_header_obu, width, height)) =
                            xiu_codec::av1::build_av1c_from_seq_header(u)
                        {
                            let cfg = VideoCodecConfig::Av1 {
                                seq_header_obu,
                                raw_av1c,
                                width,
                                height,
                            };
                            if self.last_emitted_config.as_ref() != Some(&cfg) {
                                self.last_emitted_config = Some(cfg.clone());
                                discovered_config = Some(cfg);
                            }
                        }
                    }
                }
                (obus.into_vec(), kf)
            }
        };

        let pts_us = loc.pts_us;
        let dts_us = next_monotonic_dts(&mut self.last_dts_us, pts_us);
        let total_bytes: usize = units_vec.iter().map(Bytes::len).sum();

        Ok(Some(UnpackedVideoFrame {
            frame: MediaFrame {
                dts_us,
                pts_us,
                payload: FramePayload::Video {
                    codec: self.codec,
                    is_keyframe,
                    units: Arc::from(units_vec),
                    total_bytes,
                },
            },
            discovered_config,
        }))
    }

    fn split_h26x_units(&self, payload: &Bytes) -> Vec<Bytes> {
        if let Some(len_size) = self.nalu_len_size {
            let units = xiu_codec::nalu::split_length_prefixed_nalus(payload, len_size);
            if !units.is_empty() {
                return units.into_vec();
            }
        }
        xiu_codec::nalu::split_annexb_nalus(payload).into_vec()
    }
}

/// Stateful per-audio-track LOC unpacker (AAC & Opus).
#[derive(Clone, Debug)]
pub struct LocAudioUnpacker {
    codec: AudioCodec,
    last_dts_us: Option<i64>,
}

impl LocAudioUnpacker {
    pub const fn new(codec: AudioCodec) -> Self {
        Self {
            codec,
            last_dts_us: None,
        }
    }

    pub fn unpack(&mut self, raw_object: Bytes) -> Result<Option<MediaFrame>, MoqError> {
        let loc = LocFrame::decode(raw_object)?;
        if loc.is_group_end_marker() {
            return Ok(None);
        }
        let pts_us = loc.pts_us;
        let dts_us = next_monotonic_dts(&mut self.last_dts_us, pts_us);
        Ok(Some(MediaFrame {
            dts_us,
            pts_us,
            payload: FramePayload::Audio {
                codec: self.codec,
                data: loc.payload,
            },
        }))
    }
}

#[inline]
fn next_monotonic_dts(last_dts_us: &mut Option<i64>, pts_us: i64) -> i64 {
    let dts = match *last_dts_us {
        Some(last) if pts_us <= last => last.saturating_add(1),
        _ => pts_us,
    };
    *last_dts_us = Some(dts);
    dts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loc_draft04_draft03_timescale_rescale_and_unknown_props_skip() {
        // Hand-build a LOC frame with:
        // - 0x06 (draft-03 timestamp) = 90_000 (overridden by 0x10 below if present, test alone first)
        // - 0x08 (Timescale) = 90_000 Hz -> 90_000 ticks == 1_000_000 us!
        // - 0x0D (Video Config, odd) = [0xDE, 0xAD, 0xBE]
        // - 0x20 (unknown even) = 777
        let mut props = BytesMut::new();
        encode_varint(LOC_PROP_TIMESTAMP_DRAFT03, &mut props).unwrap();
        encode_varint(90_000, &mut props).unwrap();
        encode_varint(LOC_PROP_TIMESCALE - LOC_PROP_TIMESTAMP_DRAFT03, &mut props).unwrap();
        encode_varint(90_000, &mut props).unwrap();
        encode_varint(LOC_PROP_VIDEO_CONFIG - LOC_PROP_TIMESCALE, &mut props).unwrap();
        encode_varint(3, &mut props).unwrap();
        props.extend_from_slice(&[0xDE, 0xAD, 0xBE]);
        encode_varint(0x20 - LOC_PROP_VIDEO_CONFIG, &mut props).unwrap();
        encode_varint(777, &mut props).unwrap();

        let mut raw = BytesMut::new();
        encode_varint(props.len() as u64, &mut raw).unwrap();
        raw.extend_from_slice(&props);
        raw.extend_from_slice(b"codec_payload");
        let frozen = raw.freeze();
        let backing_range = frozen.as_ptr_range();

        let decoded = LocFrame::decode(frozen).unwrap();
        assert_eq!(decoded.timestamp, 90_000);
        assert_eq!(decoded.timescale, Some(90_000));
        assert_eq!(decoded.pts_us, 1_000_000);
        assert_eq!(decoded.payload.as_ref(), b"codec_payload");
        assert!(backing_range.contains(&decoded.payload.as_ptr()));

        // Zero timescale and missing timestamp must be rejected
        let bad_ts = LocFrame {
            timestamp: 10,
            timescale: Some(0),
            pts_us: 10,
            payload: Bytes::from_static(b"x"),
        };
        assert!(bad_ts.encode().is_err());

        let mut no_ts = BytesMut::new();
        encode_varint(0, &mut no_ts).unwrap();
        no_ts.extend_from_slice(b"x");
        assert!(LocFrame::decode(no_ts.freeze()).is_err());
    }

    #[test]
    fn loc_bframe_reordering_and_empty_group_end_marker_filtering() {
        // Simulate decode-order GOP with B-frame PTS reordering:
        // I0 (pts=0), P3 (pts=100_000), B1 (pts=33_333), B2 (pts=66_667),
        // followed by moq-mux's 0-byte LOC end-of-group duration marker (pts=133_333),
        // then next GOP I4 (pts=133_333).
        let idr_nalu = Bytes::from_static(&[0x65, 0x88, 0x84, 0x00]);
        let non_idr_nalu = Bytes::from_static(&[0x41, 0x9A, 0x22]);

        let mut norm = LocPtsNormalizer::new();
        let make_vframe = |pts_us: i64, is_kf: bool| MediaFrame {
            dts_us: pts_us,
            pts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H264,
                is_keyframe: is_kf,
                units: Arc::from([if is_kf {
                    idr_nalu.clone()
                } else {
                    non_idr_nalu.clone()
                }]),
                total_bytes: if is_kf { 4 } else { 3 },
            },
        };

        let p0 = pack_media_frame(&make_vframe(0, true), &mut norm)
            .unwrap()
            .unwrap();
        let p3 = pack_media_frame(&make_vframe(100_000, false), &mut norm)
            .unwrap()
            .unwrap();
        let b1 = pack_media_frame(&make_vframe(33_333, false), &mut norm)
            .unwrap()
            .unwrap();
        let b2 = pack_media_frame(&make_vframe(66_667, false), &mut norm)
            .unwrap()
            .unwrap();
        let end_marker = LocFrame::with_micros(133_333, Bytes::new())
            .unwrap()
            .encode()
            .unwrap();
        let p4 = pack_media_frame(&make_vframe(133_333, true), &mut norm)
            .unwrap()
            .unwrap();

        let mut unpacker = LocVideoUnpacker::new(VideoCodec::H264, Some(4), None);

        let f0 = unpacker.unpack(p0).unwrap().unwrap().frame;
        assert!(f0.is_video_keyframe());
        assert_eq!((f0.dts_us, f0.pts_us), (0, 0));

        let f3 = unpacker.unpack(p3).unwrap().unwrap().frame;
        assert!(!f3.is_video_keyframe());
        assert_eq!((f3.dts_us, f3.pts_us), (100_000, 100_000));

        let fb1 = unpacker.unpack(b1).unwrap().unwrap().frame;
        assert_eq!((fb1.dts_us, fb1.pts_us), (100_001, 33_333));

        let fb2 = unpacker.unpack(b2).unwrap().unwrap().frame;
        assert_eq!((fb2.dts_us, fb2.pts_us), (100_002, 66_667));

        // 0-byte LOC end-of-group marker MUST be silently dropped and MUST NOT advance last_dts_us!
        assert!(unpacker.unpack(end_marker).unwrap().is_none());

        let f4 = unpacker.unpack(p4).unwrap().unwrap().frame;
        assert!(f4.is_video_keyframe());
        assert_eq!((f4.dts_us, f4.pts_us), (133_333, 133_333));
    }

    #[test]
    fn loc_annexb_inband_sps_pps_extraction_and_all_codecs_zero_copy() {
        // 1. Annex-B H.264 without initData (`nalu_len_size = None`) extracts SPS/PPS in-band
        let annexb_kf = Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00,
            0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58, 0x00,
            0x00, 0x00, 0x01, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0, 0x00, 0x00, 0x01, 0x65, 0x88,
            0x84,
        ]);
        let loc_annexb = LocFrame::with_micros(5_000, annexb_kf)
            .unwrap()
            .encode()
            .unwrap();
        let range = loc_annexb.as_ptr_range();

        let mut h264_unp = LocVideoUnpacker::new(VideoCodec::H264, None, None);
        let res = h264_unp.unpack(loc_annexb).unwrap().unwrap();
        assert!(res.frame.is_video_keyframe());
        assert!(matches!(
            res.discovered_config,
            Some(VideoCodecConfig::H264 { width, height, .. }) if width > 0 && height > 0
        ));
        if let FramePayload::Video { units, .. } = &res.frame.payload {
            assert_eq!(units.len(), 3);
            for u in units.iter() {
                assert!(range.contains(&u.as_ptr()));
            }
        } else {
            panic!("expected video payload");
        }

        // 2. Negative PTS normalizer + H.265 / AV1 / AAC / Opus pack & unpack roundtrip
        let mut norm = LocPtsNormalizer::new();
        let opus_frame = MediaFrame {
            dts_us: -20_000,
            pts_us: -20_000,
            payload: FramePayload::Audio {
                codec: AudioCodec::Opus,
                data: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
            },
        };
        let packed_opus = pack_media_frame(&opus_frame, &mut norm).unwrap().unwrap();
        let mut opus_unp = LocAudioUnpacker::new(AudioCodec::Opus);
        let unpacked_opus = opus_unp.unpack(packed_opus).unwrap().unwrap();
        assert_eq!(unpacked_opus.pts_us, 0); // shifted by +20_000 us

        let aac_frame = MediaFrame {
            dts_us: 1_333,
            pts_us: 1_333,
            payload: FramePayload::Audio {
                codec: AudioCodec::Aac,
                data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            },
        };
        let packed_aac = pack_media_frame(&aac_frame, &mut norm).unwrap().unwrap();
        let mut aac_unp = LocAudioUnpacker::new(AudioCodec::Aac);
        let unpacked_aac = aac_unp.unpack(packed_aac).unwrap().unwrap();
        assert_eq!(unpacked_aac.pts_us, 21_333); // shares the exact +20_000 us offset!

        // H.265 IDR (`nal_type = 19` -> `19 << 1 = 0x26`)
        let h265_frame = MediaFrame {
            dts_us: 0,
            pts_us: 0,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe: true,
                units: Arc::from([Bytes::from_static(&[0x26, 0x01, 0xAA, 0xBB])]),
                total_bytes: 4,
            },
        };
        let packed_h265 = pack_media_frame(&h265_frame, &mut norm).unwrap().unwrap();
        let mut h265_unp = LocVideoUnpacker::new(VideoCodec::H265, Some(4), None);
        let unpacked_h265 = h265_unp.unpack(packed_h265).unwrap().unwrap();
        assert!(unpacked_h265.frame.is_video_keyframe());
        assert_eq!(unpacked_h265.frame.pts_us, 20_000);

        // AV1 keyframe OBU (`OBU_FRAME = 6`, `frame_type = 0` -> `0x10`)
        let av1_kf_obu = Bytes::from_static(&[(6 << 3) | 0x02, 0x03, 0x10, 0x11, 0x22]);
        let av1_frame = MediaFrame {
            dts_us: 10_000,
            pts_us: 10_000,
            payload: FramePayload::Video {
                codec: VideoCodec::Av1,
                is_keyframe: true,
                units: Arc::from([av1_kf_obu.clone()]),
                total_bytes: av1_kf_obu.len(),
            },
        };
        let packed_av1 = pack_media_frame(&av1_frame, &mut norm).unwrap().unwrap();
        let mut av1_unp = LocVideoUnpacker::new(VideoCodec::Av1, None, None);
        let unpacked_av1 = av1_unp.unpack(packed_av1).unwrap().unwrap();
        assert!(unpacked_av1.frame.is_video_keyframe());
        assert_eq!(unpacked_av1.frame.pts_us, 30_000);
    }
}
