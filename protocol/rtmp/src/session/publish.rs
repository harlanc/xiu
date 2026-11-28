use bytes::{Bytes, BytesMut};
use bytesio::bytes_reader::BytesReader;
use std::net::SocketAddr;
use std::sync::Arc;
use xflv::amf0::{amf0_reader::Amf0Reader, amf0_to_json, Amf0ValueType};
use xiu_codec::{
    aac::parse_asc_with_fallback, h264::parse_avcc, h265::parse_hvcc,
    nalu::split_length_prefixed_nalus,
};
use xiu_core::hub::{Hub, PublisherGuard};
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};

use super::errors::{SessionError, SessionErrorValue};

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

    #[inline]
    pub fn stream(&self) -> &Arc<xiu_core::hub::Stream> {
        &self.guard.stream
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
        let dts_us = self.normalizer.normalize_monotonic(timestamp, 1_000);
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
                    let fallback_ch = if sound_type == 1 { 2 } else { 1 };
                    if let Some((sample_rate, channels)) =
                        parse_asc_with_fallback(&body, fallback_ch)
                    {
                        self.guard
                            .stream
                            .ring
                            .set_audio_config(AudioCodecConfig::Aac {
                                asc: body,
                                sample_rate,
                                channels,
                            });
                    }
                } else if pkt_type == 1 && !body.is_empty() {
                    let dts_us = self.normalizer.normalize_monotonic(timestamp, 1_000);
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
                    self.guard
                        .stream
                        .ring
                        .set_audio_config(AudioCodecConfig::G711 {
                            is_alaw,
                            sample_rate: 8_000,
                            channels,
                        });
                    self.g711_configured = true;
                }
                let body = raw.slice(1..);
                if !body.is_empty() {
                    let dts_us = self.normalizer.normalize_monotonic(timestamp, 1_000);
                    let codec = if is_alaw {
                        AudioCodec::Pcma
                    } else {
                        AudioCodec::Pcmu
                    };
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
                    let dts_us = self.normalizer.normalize_monotonic(timestamp, 1_000);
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
                        self.guard
                            .stream
                            .ring
                            .set_video_config(VideoCodecConfig::H264 {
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
                        self.guard
                            .stream
                            .ring
                            .set_video_config(VideoCodecConfig::H265 {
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
        let total_bytes = units.iter().map(Bytes::len).sum();
        let dts_us = self.normalizer.normalize_monotonic(timestamp, 1_000);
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
