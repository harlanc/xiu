use bytes::{Bytes, BytesMut};
use bytesio::bytes_reader::BytesReader;
use h264_decoder::sps::SpsParser;
use smallvec::SmallVec;
use std::net::SocketAddr;
use std::sync::Arc;
use xflv::amf0::{amf0_reader::Amf0Reader, Amf0ValueType};
use xiu_core::hub::{Hub, PublisherGuard};
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};

use super::errors::{SessionError, SessionErrorValue};

const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Zero-copy RTMP Push demuxer feeding `xiu_core::hub::Hub` directly.
pub struct RtmpPublisher {
    guard: PublisherGuard,
    normalizer: TimelineNormalizer,
    avc_nalu_len_size: usize,
    hevc_nalu_len_size: usize,
    g711_configured: bool,
}

impl RtmpPublisher {
    pub async fn start(
        hub: &Arc<Hub>,
        app: &str,
        stream: &str,
        ring_capacity: usize,
        remote_addr: Option<SocketAddr>,
    ) -> Result<Self, SessionError> {
        let key = StreamKey::new(app, stream).map_err(|e| SessionError {
            value: SessionErrorValue::PublishRejected(e.to_string()),
        })?;
        let remote_str = remote_addr.map(|a| a.to_string());
        let guard = hub
            .publish(key, "rtmp", ring_capacity, remote_str.as_deref())
            .await
            .map_err(|e| SessionError {
                value: SessionErrorValue::PublishRejected(e.to_string()),
            })?;

        Ok(Self {
            guard,
            normalizer: TimelineNormalizer::new(),
            avc_nalu_len_size: 4,
            hevc_nalu_len_size: 4,
            g711_configured: false,
        })
    }

    pub fn on_meta_data(&mut self, raw: Bytes, timestamp: u32) {
        let mut reader = Amf0Reader::new(BytesReader::new(BytesMut::from(raw.as_ref())));
        let Ok(values) = reader.read_all() else {
            return;
        };
        let Some(props) = values.into_iter().find_map(|v| match v {
            Amf0ValueType::Object(m) | Amf0ValueType::EcmaArray(m) => Some(m),
            _ => None,
        }) else {
            return;
        };

        let mut json_map = serde_json::Map::with_capacity(props.len());
        for (k, v) in props {
            if let Some(jv) = amf0_to_json(v) {
                json_map.insert(k, jv);
            }
        }
        let dts_us = self.normalizer.normalize(timestamp, 1_000);
        let frame = Arc::new(MediaFrame {
            dts_us,
            pts_us: dts_us,
            payload: FramePayload::MetaData {
                properties: Arc::new(json_map),
            },
        });
        self.guard.stream.ring.set_metadata(frame);
    }

    pub fn on_audio_data(&mut self, raw: Bytes, timestamp: u32) {
        if raw.is_empty() {
            return;
        }
        let flags = raw[0];
        let sound_format = flags >> 4;
        let sound_type = flags & 0x01;

        match sound_format {
            10 => {
                if raw.len() < 2 {
                    return;
                }
                let pkt_type = raw[1];
                let body = raw.slice(2..);
                if pkt_type == 0 {
                    if let Some((sample_rate, channels)) = parse_aac_asc(&body, sound_type) {
                        self.guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
                            asc: body,
                            sample_rate,
                            channels,
                        });
                    }
                } else if pkt_type == 1 && !body.is_empty() {
                    let dts_us = self.normalizer.normalize(timestamp, 1_000);
                    self.guard.stream.ring.push(Arc::new(MediaFrame {
                        dts_us,
                        pts_us: dts_us,
                        payload: FramePayload::Audio {
                            codec: AudioCodec::Aac,
                            data: body,
                        },
                    }));
                }
            }
            7 | 8 => {
                let is_alaw = sound_format == 7;
                let channels = if sound_type == 1 { 2 } else { 1 };
                if !self.g711_configured {
                    self.guard.stream.ring.set_audio_config(AudioCodecConfig::G711 {
                        is_alaw,
                        sample_rate: 8_000,
                        channels,
                    });
                    self.g711_configured = true;
                }
                let body = raw.slice(1..);
                if !body.is_empty() {
                    let dts_us = self.normalizer.normalize(timestamp, 1_000);
                    let codec = if is_alaw { AudioCodec::Pcma } else { AudioCodec::Pcmu };
                    self.guard.stream.ring.push(Arc::new(MediaFrame {
                        dts_us,
                        pts_us: dts_us,
                        payload: FramePayload::Audio { codec, data: body },
                    }));
                }
            }
            13 => {
                let body = raw.slice(1..);
                if !body.is_empty() {
                    let dts_us = self.normalizer.normalize(timestamp, 1_000);
                    self.guard.stream.ring.push(Arc::new(MediaFrame {
                        dts_us,
                        pts_us: dts_us,
                        payload: FramePayload::Audio {
                            codec: AudioCodec::Opus,
                            data: body,
                        },
                    }));
                }
            }
            _ => {}
        }
    }

    pub fn on_video_data(&mut self, raw: Bytes, timestamp: u32) {
        if raw.len() < 5 || (raw[0] & 0x80) != 0 {
            return;
        }
        let frame_type = (raw[0] >> 4) & 0x07;
        let codec_id = raw[0] & 0x0f;
        let is_keyframe = frame_type == 1;
        let pkt_type = raw[1];
        let cts_raw = ((raw[2] as i32) << 16) | ((raw[3] as i32) << 8) | (raw[4] as i32);
        let cts_ms = if (cts_raw & 0x0080_0000) != 0 {
            cts_raw | !0x00FF_FFFF
        } else {
            cts_raw
        };
        let body = raw.slice(5..);

        match codec_id {
            7 => {
                if pkt_type == 0 {
                    if let Some((len_size, sps, pps, width, height)) = parse_avcc(&body) {
                        self.avc_nalu_len_size = len_size;
                        self.guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
                            sps,
                            pps,
                            width,
                            height,
                        });
                    }
                } else if pkt_type == 1 {
                    self.push_length_prefixed_video(
                        VideoCodec::H264,
                        is_keyframe,
                        &body,
                        self.avc_nalu_len_size,
                        timestamp,
                        cts_ms,
                    );
                }
            }
            12 => {
                if pkt_type == 0 {
                    if let Some((len_size, vps, sps, pps)) = parse_hvcc(&body) {
                        self.hevc_nalu_len_size = len_size;
                        self.guard.stream.ring.set_video_config(VideoCodecConfig::H265 {
                            vps,
                            sps,
                            pps,
                            width: 0,
                            height: 0,
                        });
                    }
                } else if pkt_type == 1 {
                    self.push_length_prefixed_video(
                        VideoCodec::H265,
                        is_keyframe,
                        &body,
                        self.hevc_nalu_len_size,
                        timestamp,
                        cts_ms,
                    );
                }
            }
            _ => {}
        }
    }

    fn push_length_prefixed_video(
        &mut self,
        codec: VideoCodec,
        is_keyframe: bool,
        body: &Bytes,
        len_size: usize,
        timestamp: u32,
        cts_ms: i32,
    ) {
        let units = split_length_prefixed_nalus(body, len_size);
        if units.is_empty() {
            return;
        }
        let total_bytes = units.iter().map(|u| u.len()).sum();
        let dts_us = self.normalizer.normalize(timestamp, 1_000);
        let pts_us = dts_us + i64::from(cts_ms) * 1_000;
        self.guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us,
            pts_us,
            payload: FramePayload::Video {
                codec,
                is_keyframe,
                units: units.into_vec().into(),
                total_bytes,
            },
        }));
    }
}

fn amf0_to_json(val: Amf0ValueType) -> Option<serde_json::Value> {
    match val {
        Amf0ValueType::Number(n) => serde_json::Number::from_f64(n).map(serde_json::Value::Number),
        Amf0ValueType::Boolean(b) => Some(serde_json::Value::Bool(b)),
        Amf0ValueType::UTF8String(s) | Amf0ValueType::LongUTF8String(s) => {
            Some(serde_json::Value::String(s))
        }
        Amf0ValueType::Null => Some(serde_json::Value::Null),
        Amf0ValueType::Object(map) | Amf0ValueType::EcmaArray(map) => {
            let mut obj = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if let Some(jv) = amf0_to_json(v) {
                    obj.insert(k, jv);
                }
            }
            Some(serde_json::Value::Object(obj))
        }
        Amf0ValueType::StrictArray(arr) => {
            Some(serde_json::Value::Array(arr.into_iter().filter_map(amf0_to_json).collect()))
        }
        Amf0ValueType::END => None,
    }
}

fn parse_aac_asc(asc: &Bytes, fallback_sound_type: u8) -> Option<(u32, u8)> {
    if asc.len() < 2 {
        return None;
    }
    let b0 = asc[0];
    let b1 = asc[1];
    let freq_idx = (((b0 & 0x07) << 1) | (b1 >> 7)) as usize;
    let sample_rate = if freq_idx == 0x0f && asc.len() >= 5 {
        (((asc[1] & 0x7f) as u32) << 17)
            | ((asc[2] as u32) << 9)
            | ((asc[3] as u32) << 1)
            | ((asc[4] >> 7) as u32)
    } else {
        AAC_SAMPLE_RATES.get(freq_idx).copied().unwrap_or(48_000)
    };
    let ch_cfg = (b1 >> 3) & 0x0f;
    let channels = match ch_cfg {
        0 => if fallback_sound_type == 1 { 2 } else { 1 },
        7 => 8,
        c => c,
    };
    Some((sample_rate, channels))
}

fn parse_avcc(body: &Bytes) -> Option<(usize, Bytes, Bytes, u32, u32)> {
    if body.len() < 7 {
        return None;
    }
    let len_size = ((body[4] & 0x03) + 1) as usize;
    let num_sps = (body[5] & 0x1f) as usize;
    let mut off = 6;
    let mut first_sps = Bytes::new();
    for i in 0..num_sps {
        if off + 2 > body.len() {
            return None;
        }
        let sps_len = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
        off += 2;
        if off + sps_len > body.len() {
            return None;
        }
        if i == 0 {
            first_sps = body.slice(off..off + sps_len);
        }
        off += sps_len;
    }
    if off >= body.len() || first_sps.is_empty() {
        return None;
    }
    let num_pps = body[off] as usize;
    off += 1;
    let mut first_pps = Bytes::new();
    for i in 0..num_pps {
        if off + 2 > body.len() {
            return None;
        }
        let pps_len = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
        off += 2;
        if off + pps_len > body.len() {
            return None;
        }
        if i == 0 {
            first_pps = body.slice(off..off + pps_len);
        }
        off += pps_len;
    }
    if first_pps.is_empty() {
        return None;
    }
    let (width, height) = if first_sps.len() > 1 {
        let reader = BytesReader::new(BytesMut::from(&first_sps[1..]));
        SpsParser::new(reader).parse().unwrap_or((0, 0))
    } else {
        (0, 0)
    };
    Some((len_size, first_sps, first_pps, width, height))
}

fn parse_hvcc(body: &Bytes) -> Option<(usize, Bytes, Bytes, Bytes)> {
    if body.len() < 23 {
        return None;
    }
    let len_size = ((body[21] & 0x03) + 1) as usize;
    let num_arrays = body[22] as usize;
    let mut off = 23;
    let (mut vps, mut sps, mut pps) = (Bytes::new(), Bytes::new(), Bytes::new());
    for _ in 0..num_arrays {
        if off + 3 > body.len() {
            return None;
        }
        let nalu_type = body[off] & 0x3f;
        let num_nalus = u16::from_be_bytes([body[off + 1], body[off + 2]]) as usize;
        off += 3;
        for i in 0..num_nalus {
            if off + 2 > body.len() {
                return None;
            }
            let len = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
            off += 2;
            if off + len > body.len() {
                return None;
            }
            if i == 0 {
                match nalu_type {
                    32 => vps = body.slice(off..off + len),
                    33 => sps = body.slice(off..off + len),
                    34 => pps = body.slice(off..off + len),
                    _ => {}
                }
            }
            off += len;
        }
    }
    (!sps.is_empty() && !pps.is_empty()).then_some((len_size, vps, sps, pps))
}

fn split_length_prefixed_nalus(body: &Bytes, len_size: usize) -> SmallVec<[Bytes; 4]> {
    let mut units = SmallVec::new();
    if !(1..=4).contains(&len_size) {
        return units;
    }
    let mut off = 0;
    while off + len_size <= body.len() {
        let mut nalu_len = 0usize;
        for &b in &body[off..off + len_size] {
            nalu_len = (nalu_len << 8) | (b as usize);
        }
        off += len_size;
        if nalu_len > body.len() - off {
            break;
        }
        if nalu_len > 0 {
            units.push(body.slice(off..off + nalu_len));
        }
        off += nalu_len;
    }
    units
}
