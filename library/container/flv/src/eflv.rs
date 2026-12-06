//! Stateless Enhanced RTMP (v1/v2 `v2-2026-11-22-r2`) & Classic FLV tag payload demuxer and zero-copy muxer.

use bytes::{Bytes, BytesMut};
use bytesio::bytes_reader::BytesReader;
use indexmap::IndexMap;
use smallvec::SmallVec;
use std::sync::Arc;
use xiu_codec::{
    aac::parse_asc_with_fallback,
    av1::{
        build_av1c_from_seq_header, is_av1_keyframe, parse_av1c, parse_obu_unit, split_av1_obus,
        OBU_SEQUENCE_HEADER,
    },
    h264::{build_avcc, parse_avcc},
    h265::{build_hvcc, parse_hevc_sps_dimensions, parse_hvcc},
    nalu::split_length_prefixed_nalus,
    opus::{build_opus_head, parse_opus_head},
};
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::TrackCatalog;

use crate::amf0::{amf0_reader::Amf0Reader, amf0_to_json, amf0_writer::Amf0Writer, json_to_amf0, Amf0ValueType};

pub const FOURCC_AVC1: [u8; 4] = *b"avc1";
pub const FOURCC_HVC1: [u8; 4] = *b"hvc1";
pub const FOURCC_AV01: [u8; 4] = *b"av01";
pub const FOURCC_MP4A: [u8; 4] = *b"mp4a";
pub const FOURCC_OPUS: [u8; 4] = *b"Opus";

/// Internal `TrackCatalog.metadata` key holding active E-RTMP `VideoPacketType::Metadata` (`colorInfo`).
/// Stripped before serializing `ScriptData` `onMetaData`.
pub const INTERNAL_ERTMP_COLOR_INFO_KEY: &str = "__ertmp_color_info";

pub mod fourcc_info_mask {
    pub const CAN_DECODE: u32 = 0x01;
    pub const CAN_ENCODE: u32 = 0x02;
    pub const CAN_FORWARD: u32 = 0x04;
}

pub mod caps_ex_mask {
    pub const RECONNECT: u32 = 0x01;
    pub const MULTITRACK: u32 = 0x02;
    pub const MODEX: u32 = 0x04;
    pub const TIMESTAMP_NANO_OFFSET: u32 = 0x08;
    pub const ALL_SUPPORTED: u32 = RECONNECT | MULTITRACK | MODEX | TIMESTAMP_NANO_OFFSET;
}

pub mod video_function_mask {
    pub const CLIENT_SEEK: u32 = 0x0001;
    pub const HDR: u32 = 0x0002;
    pub const PACKET_TYPE_METADATA: u32 = 0x0004;
}

const VIDEO_PKT_SEQ_START: u8 = 0;
const VIDEO_PKT_CODED_FRAMES: u8 = 1;
const VIDEO_PKT_SEQ_END: u8 = 2;
const VIDEO_PKT_CODED_FRAMES_X: u8 = 3;
const VIDEO_PKT_METADATA: u8 = 4;
const VIDEO_PKT_MULTITRACK: u8 = 6;
const PKT_MODEX: u8 = 7;

const AUDIO_PKT_SEQ_START: u8 = 0;
const AUDIO_PKT_CODED_FRAMES: u8 = 1;
const AUDIO_PKT_SEQ_END: u8 = 2;
const AUDIO_PKT_MULTICHANNEL_CONFIG: u8 = 4;
const AUDIO_PKT_MULTITRACK: u8 = 5;

const MODEX_TIMESTAMP_OFFSET_NANO: u8 = 0;

#[inline]
pub const fn make_fourcc_f64(fourcc: [u8; 4]) -> f64 {
    u32::from_be_bytes(fourcc) as f64
}

#[inline]
fn read_si24(b: &[u8]) -> i32 {
    let raw = ((b[0] as i32) << 16) | ((b[1] as i32) << 8) | (b[2] as i32);
    if (raw & 0x0080_0000) != 0 {
        raw | !0x00FF_FFFF
    } else {
        raw
    }
}

/// Outbound FLV / RTMP encapsulation preferences for a single subscriber session.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FlvMuxPreference {
    /// Emit Enhanced Video (`hvc1` FourCC + `CodedFramesX` optimization) for H.265 instead of legacy `CodecID=12` (`0x1C`).
    pub enhanced_hevc: bool,
    /// Emit Enhanced Audio (`SoundFormat=9`, `Opus` FourCC + `OpusHead`) for Opus instead of legacy `0xDF`.
    pub enhanced_opus: bool,
    /// Emit `VideoPacketType::Metadata (4)` (`colorInfo`) prior to video sequence headers when HDR metadata is present.
    pub allow_video_metadata: bool,
}

impl Default for FlvMuxPreference {
    fn default() -> Self {
        Self {
            enhanced_hevc: true,
            enhanced_opus: true,
            allow_video_metadata: true,
        }
    }
}

impl FlvMuxPreference {
    pub const LEGACY: Self = Self {
        enhanced_hevc: false,
        enhanced_opus: false,
        allow_video_metadata: false,
    };
}

#[derive(Clone, Debug)]
pub enum DemuxedFlvVideo {
    Config(VideoCodecConfig),
    Frame {
        codec: VideoCodec,
        is_keyframe: bool,
        units: Arc<[Bytes]>,
        total_bytes: usize,
        cts_ms: i32,
        nano_offset_ns: u32,
    },
    ColorInfo {
        fourcc: [u8; 4],
        /// `Some(obj)` sets/updates HDR `colorInfo`; `None` resets to SDR (`Undefined` / `Null` / `{}`).
        color_info: Option<serde_json::Value>,
    },
    SequenceEnd,
}

#[derive(Clone, Debug)]
pub enum DemuxedFlvAudio {
    Config(AudioCodecConfig),
    Frame {
        codec: AudioCodec,
        data: Bytes,
        nano_offset_ns: u32,
    },
    LegacyG711 {
        is_alaw: bool,
        channels: u8,
        data: Bytes,
    },
    MultichannelConfig {
        channels: u8,
    },
    SequenceEnd,
}

/// Strips zero or more `ModEx (7)` extensions from an Enhanced Audio/Video header.
/// Returns `(next_pkt_type, remaining_bytes, timestamp_nano_offset_ns)`.
fn strip_modex_headers(mut pkt_type: u8, mut data: Bytes) -> Option<(u8, Bytes, u32)> {
    let mut nano_offset_ns = 0u32;
    while pkt_type == PKT_MODEX {
        if data.is_empty() {
            return None;
        }
        let mut modex_size = usize::from(data[0]) + 1;
        let mut off = 1usize;
        if modex_size == 256 {
            if data.len() < 3 {
                return None;
            }
            modex_size = usize::from(u16::from_be_bytes([data[1], data[2]])) + 1;
            off = 3;
        }
        if data.len() < off + modex_size + 1 {
            return None;
        }
        let modex_payload = &data[off..off + modex_size];
        let next_byte = data[off + modex_size];
        let modex_type = next_byte >> 4;
        pkt_type = next_byte & 0x0F;
        if modex_type == MODEX_TIMESTAMP_OFFSET_NANO && modex_payload.len() >= 3 {
            let ns = (u32::from(modex_payload[0]) << 16)
                | (u32::from(modex_payload[1]) << 8)
                | u32::from(modex_payload[2]);
            nano_offset_ns = ns.min(999_999);
        }
        data = data.slice(off + modex_size + 1..);
    }
    Some((pkt_type, data, nano_offset_ns))
}

/// Parses `AvMultitrackType` (`OneTrack=0`, `ManyTracks=1`, `ManyTracksManyCodecs=2`) and returns
/// `(inner_pkt_type, fourcc, payload_slice)` for the default primary track (`track_id == 0`).
fn extract_default_multitrack_slice(
    data: Bytes,
    multitrack_pkt_type: u8,
) -> Option<(u8, [u8; 4], Bytes)> {
    if data.is_empty() {
        return None;
    }
    let av_type = data[0] >> 4;
    let inner_pkt_type = data[0] & 0x0F;
    if inner_pkt_type == multitrack_pkt_type || inner_pkt_type == PKT_MODEX {
        return None;
    }

    match av_type {
        0 => {
            // OneTrack: [FourCC(4)] [trackId(1)] [payload...]
            if data.len() < 6 {
                return None;
            }
            let fourcc = [data[1], data[2], data[3], data[4]];
            let track_id = data[5];
            if track_id == 0 {
                Some((inner_pkt_type, fourcc, data.slice(6..)))
            } else {
                None
            }
        }
        1 => {
            // ManyTracks: [shared FourCC(4)] + repeated [trackId(1) | size(UI24) | payload(size)]
            if data.len() < 5 {
                return None;
            }
            let fourcc = [data[1], data[2], data[3], data[4]];
            let mut off = 5usize;
            while off + 4 <= data.len() {
                let track_id = data[off];
                let sz = ((data[off + 1] as usize) << 16)
                    | ((data[off + 2] as usize) << 8)
                    | (data[off + 3] as usize);
                off += 4;
                if off + sz > data.len() {
                    return None;
                }
                if track_id == 0 {
                    return Some((inner_pkt_type, fourcc, data.slice(off..off + sz)));
                }
                off += sz;
            }
            None
        }
        2 => {
            // ManyTracksManyCodecs: repeated [FourCC(4) | trackId(1) | size(UI24) | payload(size)]
            let mut off = 1usize;
            while off + 8 <= data.len() {
                let fourcc = [data[off], data[off + 1], data[off + 2], data[off + 3]];
                let track_id = data[off + 4];
                let sz = ((data[off + 5] as usize) << 16)
                    | ((data[off + 6] as usize) << 8)
                    | (data[off + 7] as usize);
                off += 8;
                if off + sz > data.len() {
                    return None;
                }
                if track_id == 0 {
                    return Some((inner_pkt_type, fourcc, data.slice(off..off + sz)));
                }
                off += sz;
            }
            None
        }
        _ => None,
    }
}

/// Demultiplexes an RTMP/FLV Video Tag payload (both Legacy FLV and Enhanced RTMP v1/v2).
pub fn demux_video_tag(
    raw: Bytes,
    avc_nalu_len_size: &mut usize,
    hevc_nalu_len_size: &mut usize,
) -> SmallVec<[DemuxedFlvVideo; 2]> {
    let mut out = SmallVec::new();
    if raw.is_empty() {
        return out;
    }

    let is_ex = (raw[0] & 0x80) != 0;
    if !is_ex {
        let frame_type = (raw[0] >> 4) & 0x0F;
        let codec_id = raw[0] & 0x0F;
        if frame_type == 5 || raw.len() < 5 {
            return out;
        }
        let is_keyframe = frame_type == 1;
        let pkt_type = raw[1];
        let cts_ms = read_si24(&raw[2..5]);
        let body = raw.slice(5..);

        match codec_id {
            7 => match pkt_type {
                0 => {
                    if let Some((len_size, sps, pps, width, height)) = parse_avcc(&body) {
                        *avc_nalu_len_size = len_size;
                        out.push(DemuxedFlvVideo::Config(VideoCodecConfig::H264 {
                            sps,
                            pps,
                            width,
                            height,
                        }));
                    }
                }
                1 => {
                    let units = split_length_prefixed_nalus(&body, *avc_nalu_len_size);
                    if !units.is_empty() {
                        let total_bytes = units.iter().map(Bytes::len).sum();
                        out.push(DemuxedFlvVideo::Frame {
                            codec: VideoCodec::H264,
                            is_keyframe,
                            units: units.into_vec().into(),
                            total_bytes,
                            cts_ms,
                            nano_offset_ns: 0,
                        });
                    }
                }
                2 => out.push(DemuxedFlvVideo::SequenceEnd),
                _ => {}
            },
            12 => match pkt_type {
                0 => {
                    if let Some((len_size, vps, sps, pps)) = parse_hvcc(&body) {
                        *hevc_nalu_len_size = len_size;
                        let (width, height) = parse_hevc_sps_dimensions(&sps);
                        out.push(DemuxedFlvVideo::Config(VideoCodecConfig::H265 {
                            vps,
                            sps,
                            pps,
                            width,
                            height,
                        }));
                    }
                }
                1 => {
                    let units = split_length_prefixed_nalus(&body, *hevc_nalu_len_size);
                    if !units.is_empty() {
                        let total_bytes = units.iter().map(Bytes::len).sum();
                        out.push(DemuxedFlvVideo::Frame {
                            codec: VideoCodec::H265,
                            is_keyframe,
                            units: units.into_vec().into(),
                            total_bytes,
                            cts_ms,
                            nano_offset_ns: 0,
                        });
                    }
                }
                2 => out.push(DemuxedFlvVideo::SequenceEnd),
                _ => {}
            },
            _ => {}
        }
        return out;
    }

    // ExVideoTagHeader (`isExVideoHeader == 1`)
    let frame_type = (raw[0] >> 4) & 0x07;
    let Some((pkt_type, rest, nano_offset_ns)) = strip_modex_headers(raw[0] & 0x0F, raw.slice(1..))
    else {
        return out;
    };

    // Per E-RTMP v2: frame_type == Command (5) is a 1-byte command ONLY when pkt_type != Metadata (4)
    if pkt_type != VIDEO_PKT_METADATA && frame_type == 5 {
        return out;
    }

    let Some((inner_pkt_type, fourcc, body)) = (if pkt_type == VIDEO_PKT_MULTITRACK {
        extract_default_multitrack_slice(rest, VIDEO_PKT_MULTITRACK)
    } else if rest.len() >= 4 {
        let fcc = [rest[0], rest[1], rest[2], rest[3]];
        Some((pkt_type, fcc, rest.slice(4..)))
    } else {
        None
    }) else {
        return out;
    };

    let is_keyframe = frame_type == 1;

    match inner_pkt_type {
        VIDEO_PKT_SEQ_START => match fourcc {
            FOURCC_AVC1 => {
                if let Some((len_size, sps, pps, width, height)) = parse_avcc(&body) {
                    *avc_nalu_len_size = len_size;
                    out.push(DemuxedFlvVideo::Config(VideoCodecConfig::H264 {
                        sps,
                        pps,
                        width,
                        height,
                    }));
                }
            }
            FOURCC_HVC1 => {
                if let Some((len_size, vps, sps, pps)) = parse_hvcc(&body) {
                    *hevc_nalu_len_size = len_size;
                    let (width, height) = parse_hevc_sps_dimensions(&sps);
                    out.push(DemuxedFlvVideo::Config(VideoCodecConfig::H265 {
                        vps,
                        sps,
                        pps,
                        width,
                        height,
                    }));
                }
            }
            FOURCC_AV01 => {
                if let Some((seq_header_obu, raw_av1c, width, height)) = parse_av1c(&body) {
                    out.push(DemuxedFlvVideo::Config(VideoCodecConfig::Av1 {
                        seq_header_obu,
                        raw_av1c,
                        width,
                        height,
                    }));
                }
            }
            _ => {}
        },
        VIDEO_PKT_CODED_FRAMES | VIDEO_PKT_CODED_FRAMES_X => match fourcc {
            FOURCC_AVC1 | FOURCC_HVC1 => {
                let (cts_ms, nalu_bytes) = if inner_pkt_type == VIDEO_PKT_CODED_FRAMES {
                    if body.len() < 3 {
                        return out;
                    }
                    (read_si24(&body[..3]), body.slice(3..))
                } else {
                    (0, body)
                };
                let (codec, len_size) = if fourcc == FOURCC_AVC1 {
                    (VideoCodec::H264, *avc_nalu_len_size)
                } else {
                    (VideoCodec::H265, *hevc_nalu_len_size)
                };
                let units = split_length_prefixed_nalus(&nalu_bytes, len_size);
                if !units.is_empty() {
                    let total_bytes = units.iter().map(Bytes::len).sum();
                    out.push(DemuxedFlvVideo::Frame {
                        codec,
                        is_keyframe,
                        units: units.into_vec().into(),
                        total_bytes,
                        cts_ms,
                        nano_offset_ns,
                    });
                }
            }
            FOURCC_AV01 => {
                let obus = split_av1_obus(&body);
                if !obus.is_empty() {
                    for u in &obus {
                        if let Some((OBU_SEQUENCE_HEADER, _, _, _)) = parse_obu_unit(u) {
                            if let Some((raw_av1c, seq_header_obu, width, height)) =
                                build_av1c_from_seq_header(u)
                            {
                                out.push(DemuxedFlvVideo::Config(VideoCodecConfig::Av1 {
                                    seq_header_obu,
                                    raw_av1c,
                                    width,
                                    height,
                                }));
                            }
                            break;
                        }
                    }
                    let kf = is_keyframe || is_av1_keyframe(&obus);
                    let total_bytes = obus.iter().map(Bytes::len).sum();
                    out.push(DemuxedFlvVideo::Frame {
                        codec: VideoCodec::Av1,
                        is_keyframe: kf,
                        units: obus.into_vec().into(),
                        total_bytes,
                        cts_ms: 0,
                        nano_offset_ns,
                    });
                }
            }
            _ => {}
        },
        VIDEO_PKT_METADATA => {
            if let Some(evt) = parse_video_metadata_color_info(fourcc, &body) {
                out.push(evt);
            }
        }
        VIDEO_PKT_SEQ_END => out.push(DemuxedFlvVideo::SequenceEnd),
        _ => {}
    }

    out
}

fn parse_video_metadata_color_info(fourcc: [u8; 4], body: &[u8]) -> Option<DemuxedFlvVideo> {
    let mut reader = Amf0Reader::new(BytesReader::new(BytesMut::from(body)));
    let values = reader.read_all().ok()?;
    let mut idx = 0usize;
    while idx + 1 < values.len() {
        let key = match &values[idx] {
            Amf0ValueType::UTF8String(s) | Amf0ValueType::LongUTF8String(s) => s.as_str(),
            _ => {
                idx += 1;
                continue;
            }
        };
        let val = &values[idx + 1];
        idx += 2;
        if key == "colorInfo" {
            return match val {
                Amf0ValueType::Undefined | Amf0ValueType::Null => Some(DemuxedFlvVideo::ColorInfo {
                    fourcc,
                    color_info: None,
                }),
                Amf0ValueType::Object(map) | Amf0ValueType::EcmaArray(map) => {
                    if map.is_empty() {
                        Some(DemuxedFlvVideo::ColorInfo {
                            fourcc,
                            color_info: None,
                        })
                    } else {
                        let json_val = amf0_to_json(val.clone())?;
                        Some(DemuxedFlvVideo::ColorInfo {
                            fourcc,
                            color_info: Some(json_val),
                        })
                    }
                }
                _ => None,
            };
        }
    }
    None
}

/// Demultiplexes an RTMP/FLV Audio Tag payload (both Legacy FLV and Enhanced RTMP v2 `ExAudioTagHeader`).
pub fn demux_audio_tag(raw: Bytes, opus_channels: &mut u8) -> Option<DemuxedFlvAudio> {
    if raw.is_empty() {
        return None;
    }
    let flags = raw[0];
    let sound_format = flags >> 4;
    let sound_type = flags & 0x01;

    match sound_format {
        10 => {
            if raw.len() < 2 {
                return None;
            }
            let pkt_type = raw[1];
            let body = raw.slice(2..);
            if pkt_type == 0 {
                let fallback_ch = if sound_type == 1 { 2 } else { 1 };
                let (sample_rate, channels) = parse_asc_with_fallback(&body, fallback_ch)?;
                Some(DemuxedFlvAudio::Config(AudioCodecConfig::Aac {
                    asc: body,
                    sample_rate,
                    channels,
                }))
            } else if pkt_type == 1 && !body.is_empty() {
                Some(DemuxedFlvAudio::Frame {
                    codec: AudioCodec::Aac,
                    data: body,
                    nano_offset_ns: 0,
                })
            } else {
                None
            }
        }
        7 | 8 => {
            let is_alaw = sound_format == 7;
            let channels = if sound_type == 1 { 2 } else { 1 };
            let body = raw.slice(1..);
            (!body.is_empty()).then_some(DemuxedFlvAudio::LegacyG711 {
                is_alaw,
                channels,
                data: body,
            })
        }
        13 => {
            let body = raw.slice(1..);
            (!body.is_empty()).then_some(DemuxedFlvAudio::Frame {
                codec: AudioCodec::Opus,
                data: body,
                nano_offset_ns: 0,
            })
        }
        9 => {
            // ExAudioTagHeader (`SoundFormat == 9`)
            let (pkt_type, rest, nano_offset_ns) =
                strip_modex_headers(flags & 0x0F, raw.slice(1..))?;
            let (inner_pkt_type, fourcc, body) = if pkt_type == AUDIO_PKT_MULTITRACK {
                extract_default_multitrack_slice(rest, AUDIO_PKT_MULTITRACK)?
            } else if rest.len() >= 4 {
                let fcc = [rest[0], rest[1], rest[2], rest[3]];
                (pkt_type, fcc, rest.slice(4..))
            } else {
                return None;
            };

            match inner_pkt_type {
                AUDIO_PKT_MULTICHANNEL_CONFIG => {
                    if body.len() >= 2 && body[1] > 0 {
                        *opus_channels = body[1];
                        Some(DemuxedFlvAudio::MultichannelConfig {
                            channels: *opus_channels,
                        })
                    } else {
                        None
                    }
                }
                AUDIO_PKT_SEQ_START => match fourcc {
                    FOURCC_MP4A => {
                        let (sample_rate, channels) = parse_asc_with_fallback(&body, 2)?;
                        Some(DemuxedFlvAudio::Config(AudioCodecConfig::Aac {
                            asc: body,
                            sample_rate,
                            channels,
                        }))
                    }
                    FOURCC_OPUS => {
                        let (sample_rate, channels) = parse_opus_head(&body, *opus_channels)?;
                        *opus_channels = channels;
                        Some(DemuxedFlvAudio::Config(AudioCodecConfig::Opus {
                            sample_rate,
                            channels,
                        }))
                    }
                    _ => None,
                },
                AUDIO_PKT_CODED_FRAMES => {
                    if body.is_empty() {
                        return None;
                    }
                    match fourcc {
                        FOURCC_MP4A => Some(DemuxedFlvAudio::Frame {
                            codec: AudioCodec::Aac,
                            data: body,
                            nano_offset_ns,
                        }),
                        FOURCC_OPUS => Some(DemuxedFlvAudio::Frame {
                            codec: AudioCodec::Opus,
                            data: body,
                            nano_offset_ns,
                        }),
                        _ => None,
                    }
                }
                AUDIO_PKT_SEQ_END => Some(DemuxedFlvAudio::SequenceEnd),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Encodes a Video Sequence Header tag body (`SequenceStart`) into zero-copy slices.
pub fn encode_video_seq_body(
    cfg: &VideoCodecConfig,
    pref: FlvMuxPreference,
    out: &mut SmallVec<[Bytes; 16]>,
) {
    out.clear();
    match cfg {
        VideoCodecConfig::H264 { sps, pps, .. } => {
            out.push(Bytes::from_static(&[0x17, 0x00, 0x00, 0x00, 0x00]));
            out.push(build_avcc(sps, pps));
        }
        VideoCodecConfig::H265 { vps, sps, pps, .. } => {
            if pref.enhanced_hevc {
                out.push(Bytes::from_static(&[0x90, b'h', b'v', b'c', b'1']));
            } else {
                out.push(Bytes::from_static(&[0x1C, 0x00, 0x00, 0x00, 0x00]));
            }
            out.push(build_hvcc(vps, sps, pps));
        }
        VideoCodecConfig::Av1 { raw_av1c, .. } => {
            out.push(Bytes::from_static(&[0x90, b'a', b'v', b'0', b'1']));
            out.push(raw_av1c.clone());
        }
    }
}

/// Encodes an Audio Sequence Header tag body (`SequenceStart`) into zero-copy slices.
pub fn encode_audio_seq_body(
    cfg: &AudioCodecConfig,
    pref: FlvMuxPreference,
    out: &mut SmallVec<[Bytes; 16]>,
) {
    out.clear();
    match cfg {
        AudioCodecConfig::Aac { asc, .. } => {
            out.push(Bytes::from_static(&[0xAF, 0x00]));
            out.push(asc.clone());
        }
        AudioCodecConfig::Opus {
            sample_rate,
            channels,
        } if pref.enhanced_opus => {
            out.push(Bytes::from_static(&[0x90, b'O', b'p', b'u', b's']));
            out.push(build_opus_head(*channels, *sample_rate));
        }
        _ => {}
    }
}

fn json_to_amf0_ecma(val: &serde_json::Value) -> Option<Amf0ValueType> {
    match val {
        serde_json::Value::Null => Some(Amf0ValueType::Null),
        serde_json::Value::Bool(b) => Some(Amf0ValueType::Boolean(*b)),
        serde_json::Value::Number(n) => n.as_f64().map(Amf0ValueType::Number),
        serde_json::Value::String(s) => Some(Amf0ValueType::UTF8String(s.clone())),
        serde_json::Value::Object(map) => {
            let mut obj = IndexMap::with_capacity(map.len());
            for (k, v) in map {
                if let Some(av) = json_to_amf0_ecma(v) {
                    obj.insert(k.clone(), av);
                }
            }
            Some(Amf0ValueType::EcmaArray(obj))
        }
        serde_json::Value::Array(arr) => Some(Amf0ValueType::StrictArray(
            arr.iter().filter_map(json_to_amf0_ecma).collect(),
        )),
    }
}

/// Encodes an E-RTMP `VideoPacketType::Metadata (4)` (`colorInfo`) video tag body if present in `meta_frame`.
/// Uses AMF0 `ECMA_ARRAY (0x08)` for `colorInfo` maps to match FFmpeg `flvenc.c` / `flvdec.c` (`AMF_DATA_TYPE_MIXEDARRAY`).
pub fn encode_color_info_body(
    meta_frame: &MediaFrame,
    pref: FlvMuxPreference,
    out: &mut SmallVec<[Bytes; 16]>,
) {
    out.clear();
    if !pref.allow_video_metadata {
        return;
    }
    let FramePayload::MetaData { properties } = &meta_frame.payload else {
        return;
    };
    let Some(serde_json::Value::Object(wrapper)) = properties.get(INTERNAL_ERTMP_COLOR_INFO_KEY)
    else {
        return;
    };
    let Some(fourcc_str) = wrapper.get("fourcc").and_then(|v| v.as_str()) else {
        return;
    };
    let Ok(fourcc): Result<[u8; 4], _> = fourcc_str.as_bytes().try_into() else {
        return;
    };
    let Some(color_val) = wrapper.get("colorInfo") else {
        return;
    };
    let Some(amf_color) = json_to_amf0_ecma(color_val) else {
        return;
    };

    let mut writer = Amf0Writer::new();
    if writer.write_string("colorInfo").is_err() || writer.write_any(&amf_color).is_err() {
        return;
    }
    let hdr = [
        0x80 | (1 << 4) | VIDEO_PKT_METADATA,
        fourcc[0],
        fourcc[1],
        fourcc[2],
        fourcc[3],
    ];
    out.push(Bytes::copy_from_slice(&hdr));
    out.push(writer.extract_current_bytes().freeze());
}

/// Builds an `onMetaData` AMF0 ScriptData payload, stripping internal keys and aligning
/// `videocodecid` / `audiocodecid` with `pref` and `catalog`.
pub fn encode_on_metadata_body(
    meta_frame: Option<&MediaFrame>,
    catalog: Option<&TrackCatalog>,
    pref: FlvMuxPreference,
) -> Option<Bytes> {
    let mut amf_map = IndexMap::new();

    if let Some(FramePayload::MetaData { properties }) = meta_frame.map(|f| &f.payload) {
        for (k, v) in properties.iter() {
            if k == INTERNAL_ERTMP_COLOR_INFO_KEY {
                continue;
            }
            if let Some(av) = json_to_amf0(v) {
                amf_map.insert(k.clone(), av);
            }
        }
    }

    if let Some(cat) = catalog {
        if let Some(v) = cat.video.as_deref() {
            match v {
                VideoCodecConfig::H264 { width, height, .. } => {
                    amf_map.insert("videocodecid".to_owned(), Amf0ValueType::Number(7.0));
                    if *width > 0 && *height > 0 {
                        amf_map.insert("width".to_owned(), Amf0ValueType::Number(*width as f64));
                        amf_map.insert("height".to_owned(), Amf0ValueType::Number(*height as f64));
                    }
                }
                VideoCodecConfig::H265 { width, height, .. } => {
                    let cid = if pref.enhanced_hevc {
                        make_fourcc_f64(FOURCC_HVC1)
                    } else {
                        12.0
                    };
                    amf_map.insert("videocodecid".to_owned(), Amf0ValueType::Number(cid));
                    if *width > 0 && *height > 0 {
                        amf_map.insert("width".to_owned(), Amf0ValueType::Number(*width as f64));
                        amf_map.insert("height".to_owned(), Amf0ValueType::Number(*height as f64));
                    }
                }
                VideoCodecConfig::Av1 { width, height, .. } => {
                    amf_map.insert(
                        "videocodecid".to_owned(),
                        Amf0ValueType::Number(make_fourcc_f64(FOURCC_AV01)),
                    );
                    if *width > 0 && *height > 0 {
                        amf_map.insert("width".to_owned(), Amf0ValueType::Number(*width as f64));
                        amf_map.insert("height".to_owned(), Amf0ValueType::Number(*height as f64));
                    }
                }
            }
        }
        if let Some(a) = cat.audio.as_deref() {
            match a {
                AudioCodecConfig::Aac {
                    sample_rate,
                    channels,
                    ..
                } => {
                    amf_map.insert("audiocodecid".to_owned(), Amf0ValueType::Number(10.0));
                    amf_map.insert(
                        "audiosamplerate".to_owned(),
                        Amf0ValueType::Number(*sample_rate as f64),
                    );
                    amf_map.insert("stereo".to_owned(), Amf0ValueType::Boolean(*channels > 1));
                }
                AudioCodecConfig::Opus {
                    sample_rate,
                    channels,
                } => {
                    let cid = if pref.enhanced_opus {
                        make_fourcc_f64(FOURCC_OPUS)
                    } else {
                        13.0
                    };
                    amf_map.insert("audiocodecid".to_owned(), Amf0ValueType::Number(cid));
                    amf_map.insert(
                        "audiosamplerate".to_owned(),
                        Amf0ValueType::Number(*sample_rate as f64),
                    );
                    amf_map.insert("stereo".to_owned(), Amf0ValueType::Boolean(*channels > 1));
                }
                AudioCodecConfig::G711 {
                    is_alaw,
                    sample_rate,
                    channels,
                } => {
                    let cid = if *is_alaw { 7.0 } else { 8.0 };
                    amf_map.insert("audiocodecid".to_owned(), Amf0ValueType::Number(cid));
                    amf_map.insert(
                        "audiosamplerate".to_owned(),
                        Amf0ValueType::Number(*sample_rate as f64),
                    );
                    amf_map.insert("stereo".to_owned(), Amf0ValueType::Boolean(*channels > 1));
                }
            }
        }
    }

    if amf_map.is_empty() && meta_frame.is_none() {
        return None;
    }

    let mut writer = Amf0Writer::new();
    writer.write_string("onMetaData").ok()?;
    writer.write_eacm_array(&amf_map).ok()?;
    Some(writer.extract_current_bytes().freeze())
}

/// Encodes a single Video `MediaFrame` payload into zero-copy FLV/E-FLV tag body slices.
pub fn encode_video_frame_body(
    codec: VideoCodec,
    is_keyframe: bool,
    units: &[Bytes],
    cts_ms: i32,
    pref: FlvMuxPreference,
    out: &mut SmallVec<[Bytes; 16]>,
) {
    out.clear();
    if units.is_empty() {
        return;
    }
    let frame_type = if is_keyframe { 1u8 } else { 2u8 };

    match codec {
        VideoCodec::H264 => {
            let tag_hdr = [
                (frame_type << 4) | 7,
                0x01,
                (cts_ms >> 16) as u8,
                (cts_ms >> 8) as u8,
                cts_ms as u8,
            ];
            out.push(Bytes::copy_from_slice(&tag_hdr));
            for u in units {
                out.push(Bytes::copy_from_slice(&(u.len() as u32).to_be_bytes()));
                out.push(u.clone());
            }
        }
        VideoCodec::H265 => {
            if pref.enhanced_hevc {
                if cts_ms == 0 {
                    let hdr = [
                        0x80 | (frame_type << 4) | VIDEO_PKT_CODED_FRAMES_X,
                        b'h',
                        b'v',
                        b'c',
                        b'1',
                    ];
                    out.push(Bytes::copy_from_slice(&hdr));
                } else {
                    let hdr = [
                        0x80 | (frame_type << 4) | VIDEO_PKT_CODED_FRAMES,
                        b'h',
                        b'v',
                        b'c',
                        b'1',
                        (cts_ms >> 16) as u8,
                        (cts_ms >> 8) as u8,
                        cts_ms as u8,
                    ];
                    out.push(Bytes::copy_from_slice(&hdr));
                }
            } else {
                let hdr = [
                    (frame_type << 4) | 12,
                    0x01,
                    (cts_ms >> 16) as u8,
                    (cts_ms >> 8) as u8,
                    cts_ms as u8,
                ];
                out.push(Bytes::copy_from_slice(&hdr));
            }
            for u in units {
                out.push(Bytes::copy_from_slice(&(u.len() as u32).to_be_bytes()));
                out.push(u.clone());
            }
        }
        VideoCodec::Av1 => {
            // Per E-RTMP v2: AV1 CodedFrames uses VideoPacketType = 1 (no SI24 CTS field).
            let hdr = [
                0x80 | (frame_type << 4) | VIDEO_PKT_CODED_FRAMES,
                b'a',
                b'v',
                b'0',
                b'1',
            ];
            out.push(Bytes::copy_from_slice(&hdr));
            for u in units {
                out.push(u.clone());
            }
        }
    }
}

/// Encodes a single Audio `MediaFrame` payload into zero-copy FLV/E-FLV tag body slices.
pub fn encode_audio_frame_body(
    codec: AudioCodec,
    data: &Bytes,
    pref: FlvMuxPreference,
    out: &mut SmallVec<[Bytes; 16]>,
) {
    out.clear();
    if data.is_empty() {
        return;
    }
    match codec {
        AudioCodec::Aac => {
            out.push(Bytes::from_static(&[0xAF, 0x01]));
            out.push(data.clone());
        }
        AudioCodec::Opus if pref.enhanced_opus => {
            out.push(Bytes::from_static(&[
                (9 << 4) | AUDIO_PKT_CODED_FRAMES,
                b'O',
                b'p',
                b'u',
                b's',
            ]));
            out.push(data.clone());
        }
        AudioCodec::Pcma | AudioCodec::Pcmu | AudioCodec::Opus => {
            let flags = match codec {
                AudioCodec::Pcma => 0x72,
                AudioCodec::Pcmu => 0x82,
                AudioCodec::Opus => 0xDF,
                AudioCodec::Aac => unreachable!(),
            };
            out.push(Bytes::copy_from_slice(&[flags]));
            out.push(data.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flatten(parts: &[Bytes]) -> Bytes {
        let total: usize = parts.iter().map(Bytes::len).sum();
        let mut v = Vec::with_capacity(total);
        for p in parts {
            v.extend_from_slice(p);
        }
        Bytes::from(v)
    }

    #[test]
    fn amf0_strict_array_and_undefined_roundtrip() {
        let mut obj = IndexMap::new();
        obj.insert(
            "fourCcList".to_owned(),
            Amf0ValueType::StrictArray(vec![
                Amf0ValueType::UTF8String("hvc1".to_owned()),
                Amf0ValueType::UTF8String("av01".to_owned()),
                Amf0ValueType::UTF8String("Opus".to_owned()),
            ]),
        );
        obj.insert("optionalReset".to_owned(), Amf0ValueType::Undefined);

        let mut writer = Amf0Writer::new();
        writer.write_object(&obj).unwrap();
        let raw = writer.extract_current_bytes();

        let mut reader = Amf0Reader::new(BytesReader::new(raw));
        let parsed = reader.read_any().unwrap();
        assert_eq!(parsed, Amf0ValueType::Object(obj));
    }

    #[test]
    fn enhanced_hevc_coded_frames_and_coded_frames_x_roundtrip() {
        let vps = Bytes::from_static(&[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF]);
        let sps = Bytes::from_static(&[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x10, 0xE5, 0x96, 0x56, 0x69, 0x24,
        ]);
        let pps = Bytes::from_static(&[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89]);

        let cfg = VideoCodecConfig::H265 {
            vps: vps.clone(),
            sps: sps.clone(),
            pps: pps.clone(),
            width: 1920,
            height: 1080,
        };

        let mut parts = SmallVec::new();
        encode_video_seq_body(&cfg, FlvMuxPreference::default(), &mut parts);
        let seq_raw = flatten(&parts);
        assert_eq!(&seq_raw[..5], &[0x90, b'h', b'v', b'c', b'1']);

        let (mut avc_ls, mut hevc_ls) = (4usize, 4usize);
        let evts = demux_video_tag(seq_raw, &mut avc_ls, &mut hevc_ls);
        assert_eq!(evts.len(), 1);
        match &evts[0] {
            DemuxedFlvVideo::Config(VideoCodecConfig::H265 { width, height, .. }) => {
                assert_eq!((*width, *height), (1920, 1080));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // cts == 0 -> CodedFramesX (0x93)
        let idr = Bytes::from_static(&[0x26, 0x01, 0xAA, 0xBB]);
        encode_video_frame_body(
            VideoCodec::H265,
            true,
            std::slice::from_ref(&idr),
            0,
            FlvMuxPreference::default(),
            &mut parts,
        );
        let kf_raw = flatten(&parts);
        assert_eq!(&kf_raw[..5], &[0x93, b'h', b'v', b'c', b'1']);
        let kf_evts = demux_video_tag(kf_raw, &mut avc_ls, &mut hevc_ls);
        match &kf_evts[0] {
            DemuxedFlvVideo::Frame {
                codec,
                is_keyframe,
                cts_ms,
                units,
                ..
            } => {
                assert_eq!(*codec, VideoCodec::H265);
                assert!(*is_keyframe);
                assert_eq!(*cts_ms, 0);
                assert_eq!(units[0], idr);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Negative B-frame CTS (-33 ms) -> CodedFrames (0xA1)
        let b_nalu = Bytes::from_static(&[0x02, 0x01, 0xCC]);
        encode_video_frame_body(
            VideoCodec::H265,
            false,
            std::slice::from_ref(&b_nalu),
            -33,
            FlvMuxPreference::default(),
            &mut parts,
        );
        let bf_raw = flatten(&parts);
        assert_eq!(&bf_raw[..5], &[0xA1, b'h', b'v', b'c', b'1']);
        let bf_evts = demux_video_tag(bf_raw, &mut avc_ls, &mut hevc_ls);
        match &bf_evts[0] {
            DemuxedFlvVideo::Frame {
                is_keyframe,
                cts_ms,
                ..
            } => {
                assert!(!*is_keyframe);
                assert_eq!(*cts_ms, -33);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn modex_nano_offset_multitrack_and_opus_ex_audio_roundtrip() {
        // ExAudioTagHeader with ModEx TimestampOffsetNano = 750_000 ns (0x0B71B0) + Multitrack ManyTracks (track 1 + track 0)
        // Outer byte: SoundFormat=9, AudioPacketType=ModEx(7) -> 0x97
        // modExDataSize = 3 -> UI8 = 2; modExData = [0x0B, 0x71, 0xB0]; [modExType=0 | nextPkt=Multitrack(5)] -> 0x05
        // Multitrack byte: [ManyTracks(1) | CodedFrames(1)] -> 0x11; shared FourCC = "Opus"
        // Track 1: id=1, size=2, [0xDE, 0xAD]; Track 0: id=0, size=3, [0xF8, 0xFF, 0xFE]
        let pkt = Bytes::from_static(&[
            0x97, 0x02, 0x0B, 0x71, 0xB0, 0x05, 0x11, b'O', b'p', b'u', b's', 0x01, 0x00, 0x00,
            0x02, 0xDE, 0xAD, 0x00, 0x00, 0x00, 0x03, 0xF8, 0xFF, 0xFE,
        ]);
        let mut ch = 2u8;
        let demuxed = demux_audio_tag(pkt, &mut ch).expect("valid multitrack+modex opus");
        match demuxed {
            DemuxedFlvAudio::Frame {
                codec,
                data,
                nano_offset_ns,
            } => {
                assert_eq!(codec, AudioCodec::Opus);
                assert_eq!(nano_offset_ns, 750_000);
                assert_eq!(data.as_ref(), &[0xF8, 0xFF, 0xFE]);
            }
            other => panic!("unexpected audio event: {other:?}"),
        }
    }

    #[test]
    fn hdr_color_info_metadata_mux_demux_and_reset() {
        let mut color_cfg = IndexMap::new();
        color_cfg.insert("bitDepth".to_owned(), Amf0ValueType::Number(10.0));
        color_cfg.insert("colorPrimaries".to_owned(), Amf0ValueType::Number(9.0));
        color_cfg.insert(
            "transferCharacteristics".to_owned(),
            Amf0ValueType::Number(16.0),
        );
        let mut color_info = IndexMap::new();
        color_info.insert("colorConfig".to_owned(), Amf0ValueType::Object(color_cfg));

        let mut w = Amf0Writer::new();
        w.write_string("colorInfo").unwrap();
        w.write_object(&color_info).unwrap();
        let mut raw = vec![0x80 | VIDEO_PKT_METADATA, b'h', b'v', b'c', b'1'];
        raw.extend_from_slice(&w.extract_current_bytes());

        let (mut avc_ls, mut hevc_ls) = (4, 4);
        let evts = demux_video_tag(Bytes::from(raw), &mut avc_ls, &mut hevc_ls);
        assert_eq!(evts.len(), 1);
        let parsed_ci = match &evts[0] {
            DemuxedFlvVideo::ColorInfo {
                fourcc,
                color_info: Some(ci),
            } => {
                assert_eq!(fourcc, &FOURCC_HVC1);
                ci.clone()
            }
            other => panic!("unexpected: {other:?}"),
        };

        // Re-mux from MediaFrame::MetaData and verify roundtrip
        let mut props = serde_json::Map::new();
        props.insert(
            INTERNAL_ERTMP_COLOR_INFO_KEY.to_owned(),
            serde_json::json!({ "fourcc": "hvc1", "colorInfo": parsed_ci }),
        );
        let meta_frame = MediaFrame {
            dts_us: 0,
            pts_us: 0,
            payload: FramePayload::MetaData {
                properties: Arc::new(props),
            },
        };
        let mut out = SmallVec::new();
        encode_color_info_body(&meta_frame, FlvMuxPreference::default(), &mut out);
        assert!(!out.is_empty());
        let remuxed = flatten(&out);
        assert_eq!(&remuxed[..5], &[0x94, b'h', b'v', b'c', b'1']);

        // Reset via Undefined (0x06)
        let mut w_reset = Amf0Writer::new();
        w_reset.write_string("colorInfo").unwrap();
        w_reset.write_undefined().unwrap();
        let mut reset_raw = vec![0x94, b'h', b'v', b'c', b'1'];
        reset_raw.extend_from_slice(&w_reset.extract_current_bytes());
        let reset_evts = demux_video_tag(Bytes::from(reset_raw), &mut avc_ls, &mut hevc_ls);
        assert!(matches!(
            reset_evts.first(),
            Some(DemuxedFlvVideo::ColorInfo {
                color_info: None,
                ..
            })
        ));
    }
}
