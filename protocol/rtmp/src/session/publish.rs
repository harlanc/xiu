use bytes::{Bytes, BytesMut};
use bytesio::bytes_reader::BytesReader;
use std::net::SocketAddr;
use std::sync::Arc;
use xflv::{
    amf0::{amf0_reader::Amf0Reader, amf0_to_json, Amf0ValueType},
    eflv::{
        demux_audio_tag, demux_video_tag, DemuxedFlvAudio, DemuxedFlvVideo,
        INTERNAL_ERTMP_COLOR_INFO_KEY,
    },
};
use xiu_core::hub::{Hub, PublisherGuard};
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey};

use super::errors::{SessionError, SessionErrorValue};

/// Zero-copy RTMP / Enhanced RTMP (v1/v2) Push demuxer feeding `xiu_core::hub::Hub` directly.
pub struct RtmpPublisher {
    guard: PublisherGuard,
    normalizer: TimelineNormalizer,
    last_emitted_dts_us: i64,
    avc_nalu_len_size: usize,
    hevc_nalu_len_size: usize,
    opus_channels: u8,
    g711_configured: bool,
    legacy_opus_configured: bool,
    user_metadata: serde_json::Map<String, serde_json::Value>,
    color_info_entry: Option<serde_json::Value>,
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
            last_emitted_dts_us: 0,
            avc_nalu_len_size: 4,
            hevc_nalu_len_size: 4,
            opus_channels: 2,
            g711_configured: false,
            legacy_opus_configured: false,
            user_metadata: serde_json::Map::new(),
            color_info_entry: None,
        })
    }

    #[inline]
    pub fn stream(&self) -> &Arc<xiu_core::hub::Stream> {
        &self.guard.stream
    }

    #[inline]
    fn compute_dts_us(&mut self, timestamp_ms: u32, nano_offset_ns: u32) -> i64 {
        let base_us = self.normalizer.normalize_monotonic(timestamp_ms, 1_000);
        let sub_ms_us = i64::from((nano_offset_ns.min(999_999) + 500) / 1_000);
        let dts_us = (base_us + sub_ms_us).max(self.last_emitted_dts_us);
        self.last_emitted_dts_us = dts_us;
        dts_us
    }

    fn publish_combined_metadata(&self, dts_us: i64) {
        let mut combined = self.user_metadata.clone();
        if let Some(ci) = &self.color_info_entry {
            combined.insert(INTERNAL_ERTMP_COLOR_INFO_KEY.to_owned(), ci.clone());
        }
        let frame = Arc::new(MediaFrame {
            dts_us,
            pts_us: dts_us,
            payload: FramePayload::MetaData {
                properties: Arc::new(combined),
            },
        });
        self.guard.stream.ring.set_metadata(frame);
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

        self.user_metadata.clear();
        for (k, v) in props {
            if k == INTERNAL_ERTMP_COLOR_INFO_KEY {
                continue;
            }
            if let Some(jv) = amf0_to_json(v) {
                self.user_metadata.insert(k, jv);
            }
        }
        let dts_us = self.compute_dts_us(timestamp, 0);
        self.publish_combined_metadata(dts_us);
    }

    pub fn on_audio_data(&mut self, raw: Bytes, timestamp: u32) {
        let Some(evt) = demux_audio_tag(raw, &mut self.opus_channels) else {
            return;
        };
        match evt {
            DemuxedFlvAudio::Config(cfg) => {
                if matches!(cfg, AudioCodecConfig::Opus { .. }) {
                    self.legacy_opus_configured = true;
                }
                self.guard.stream.ring.set_audio_config(cfg);
            }
            DemuxedFlvAudio::Frame {
                codec,
                data,
                nano_offset_ns,
            } => {
                if codec == AudioCodec::Opus && !self.legacy_opus_configured {
                    self.guard
                        .stream
                        .ring
                        .set_audio_config(AudioCodecConfig::Opus {
                            sample_rate: 48_000,
                            channels: self.opus_channels,
                        });
                    self.legacy_opus_configured = true;
                }
                let dts_us = self.compute_dts_us(timestamp, nano_offset_ns);
                self.guard.stream.ring.push(Arc::new(MediaFrame {
                    dts_us,
                    pts_us: dts_us,
                    payload: FramePayload::Audio { codec, data },
                }));
            }
            DemuxedFlvAudio::LegacyG711 {
                is_alaw,
                channels,
                data,
            } => {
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
                let dts_us = self.compute_dts_us(timestamp, 0);
                let codec = if is_alaw {
                    AudioCodec::Pcma
                } else {
                    AudioCodec::Pcmu
                };
                self.guard.stream.ring.push(Arc::new(MediaFrame {
                    dts_us,
                    pts_us: dts_us,
                    payload: FramePayload::Audio { codec, data },
                }));
            }
            DemuxedFlvAudio::MultichannelConfig { .. } | DemuxedFlvAudio::SequenceEnd => {}
        }
    }

    pub fn on_video_data(&mut self, raw: Bytes, timestamp: u32) {
        let events = demux_video_tag(
            raw,
            &mut self.avc_nalu_len_size,
            &mut self.hevc_nalu_len_size,
        );
        for evt in events {
            match evt {
                DemuxedFlvVideo::Config(cfg) => {
                    self.guard.stream.ring.set_video_config(cfg);
                }
                DemuxedFlvVideo::Frame {
                    codec,
                    is_keyframe,
                    units,
                    total_bytes,
                    cts_ms,
                    nano_offset_ns,
                } => {
                    let dts_us = self.compute_dts_us(timestamp, nano_offset_ns);
                    let pts_us = (dts_us + i64::from(cts_ms) * 1_000).max(0);
                    self.guard.stream.ring.push(Arc::new(MediaFrame {
                        dts_us,
                        pts_us,
                        payload: FramePayload::Video {
                            codec,
                            is_keyframe,
                            units,
                            total_bytes,
                        },
                    }));
                }
                DemuxedFlvVideo::ColorInfo { fourcc, color_info } => {
                    let dts_us = self.compute_dts_us(timestamp, 0);
                    self.color_info_entry = color_info.and_then(|ci| {
                        let fcc_str = std::str::from_utf8(&fourcc).ok()?;
                        Some(serde_json::json!({
                            "fourcc": fcc_str,
                            "colorInfo": ci,
                        }))
                    });
                    self.publish_combined_metadata(dts_us);
                }
                DemuxedFlvVideo::SequenceEnd => {}
            }
        }
    }
}
