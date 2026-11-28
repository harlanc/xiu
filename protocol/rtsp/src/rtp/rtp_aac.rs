use super::errors::UnPackerError;
use super::rtp_header::RtpHeader;
use super::utils::UnpackedItem;
use super::{RtpPacket, RtpPiece};
use bytes::Bytes;
use smallvec::{smallvec, SmallVec};
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{AudioCodec, FramePayload, MediaFrame};

/// Zero-copy RFC 3640 (`AAC-hbr`) RTP packetizer.
pub struct RtpAacPacker {
    header: RtpHeader,
}

impl RtpAacPacker {
    pub fn new(payload_type: u8, ssrc: u32, init_seq: u16) -> Self {
        Self {
            header: RtpHeader {
                version: 2,
                marker: 1,
                payload_type,
                seq_number: init_seq,
                ssrc,
                ..Default::default()
            },
        }
    }

    pub fn pack_frame(&mut self, raw_aac: &Bytes, timestamp: u32, out: &mut SmallVec<[RtpPiece; 16]>) {
        if raw_aac.is_empty() {
            return;
        }
        let len = raw_aac.len();
        let mut hdr = self.header.clone();
        hdr.timestamp = timestamp;
        self.header.seq_number = self.header.seq_number.wrapping_add(1);

        // RFC 3640 AU-Header-Section: 16-bit AU-headers-length (= 16 bits) + 13-bit AU-size + 3-bit AU-Index(0).
        let prefix = smallvec![
            0x00,
            0x10,
            ((len >> 5) & 0xFF) as u8,
            ((len & 0x1F) << 3) as u8,
        ];
        out.push(RtpPiece {
            header: hdr,
            prefix,
            payload: raw_aac.clone(),
        });
    }
}

/// Zero-copy RFC 3640 (`AAC-hbr`) RTP depacketizer.
pub struct RtpAacUnPacker {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    last_dts_us: Option<i64>,
}

impl Default for RtpAacUnPacker {
    fn default() -> Self {
        Self::new(48_000)
    }
}

impl RtpAacUnPacker {
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate: if clock_rate > 0 { clock_rate } else { 48_000 },
            normalizer: TimelineNormalizer::new(),
            last_dts_us: None,
        }
    }

    pub fn unpack(
        &mut self,
        pkt: &RtpPacket,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        let payload = &pkt.payload;
        if payload.len() < 4 {
            return Err(UnPackerError::malformed("truncated rtp aac au-headers-length"));
        }
        let au_headers_bits = u16::from_be_bytes([payload[0], payload[1]]) as usize;
        let au_headers_bytes = au_headers_bits.div_ceil(8);
        if payload.len() < 2 + au_headers_bytes {
            return Err(UnPackerError::malformed("truncated rtp aac au-header section"));
        }
        let au_count = au_headers_bytes / 2;
        let mut data_off = 2 + au_headers_bytes;

        for i in 0..au_count {
            let hdr_off = 2 + i * 2;
            let au_hdr = u16::from_be_bytes([payload[hdr_off], payload[hdr_off + 1]]);
            let au_size = (au_hdr >> 3) as usize;
            if data_off + au_size > payload.len() {
                return Err(UnPackerError::malformed("truncated rtp aac access unit"));
            }
            if au_size > 0 {
                let au_data = payload.slice(data_off..data_off + au_size);
                let rtp_ts = pkt.header.timestamp.wrapping_add((i as u32) * 1024);
                let norm_us = self.normalizer.normalize(rtp_ts, self.clock_rate);
                let ts_us = match self.last_dts_us {
                    Some(prev) if norm_us < prev => prev,
                    _ => norm_us,
                };
                self.last_dts_us = Some(ts_us);
                out.push(UnpackedItem::Frame(MediaFrame {
                    dts_us: ts_us,
                    pts_us: ts_us,
                    payload: FramePayload::Audio {
                        codec: AudioCodec::Aac,
                        data: au_data,
                    },
                }));
            }
            data_off += au_size;
        }

        Ok(())
    }
}

/// Zero-copy raw single-frame audio RTP packetizer (PCMA / PCMU / Opus).
pub struct RtpRawAudioPacker {
    header: RtpHeader,
}

impl RtpRawAudioPacker {
    pub fn new(payload_type: u8, ssrc: u32, init_seq: u16) -> Self {
        Self {
            header: RtpHeader {
                version: 2,
                marker: 1,
                payload_type,
                seq_number: init_seq,
                ssrc,
                ..Default::default()
            },
        }
    }

    pub fn pack_frame(&mut self, data: &Bytes, timestamp: u32, out: &mut SmallVec<[RtpPiece; 16]>) {
        if data.is_empty() {
            return;
        }
        let mut hdr = self.header.clone();
        hdr.timestamp = timestamp;
        self.header.seq_number = self.header.seq_number.wrapping_add(1);
        out.push(RtpPiece {
            header: hdr,
            prefix: SmallVec::new(),
            payload: data.clone(),
        });
    }
}

/// Zero-copy raw single-frame audio RTP depacketizer (PCMA / PCMU / Opus).
pub struct RtpRawAudioUnPacker {
    codec: AudioCodec,
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    last_dts_us: Option<i64>,
}

impl RtpRawAudioUnPacker {
    pub fn new(codec: AudioCodec, clock_rate: u32) -> Self {
        Self {
            codec,
            clock_rate: clock_rate.max(1),
            normalizer: TimelineNormalizer::new(),
            last_dts_us: None,
        }
    }

    pub fn unpack(&mut self, pkt: &RtpPacket, out: &mut SmallVec<[UnpackedItem; 4]>) {
        if pkt.payload.is_empty() {
            return;
        }
        let norm_us = self.normalizer.normalize(pkt.header.timestamp, self.clock_rate);
        let ts_us = match self.last_dts_us {
            Some(prev) if norm_us < prev => prev,
            _ => norm_us,
        };
        self.last_dts_us = Some(ts_us);
        out.push(UnpackedItem::Frame(MediaFrame {
            dts_us: ts_us,
            pts_us: ts_us,
            payload: FramePayload::Audio {
                codec: self.codec,
                data: pkt.payload.clone(),
            },
        }));
    }
}
