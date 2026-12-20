use crate::errors::RtpError;
use crate::piece::{push_unpacked_to_ring, RtpPacket, RtpPiece, RtpSeqGen, UnpackedItem};
use bytes::Bytes;
use smallvec::{smallvec, SmallVec};
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{AudioCodec, FramePayload, MediaFrame};
use xiu_core::ring::GopRingBuffer;

/// Zero-copy RFC 3640 (`AAC-hbr`) RTP packetizer.
pub struct AacRtpPacker {
    seq: RtpSeqGen,
}

impl AacRtpPacker {
    pub fn new(payload_type: u8, ssrc: u32, init_seq: u16) -> Self {
        Self {
            seq: RtpSeqGen::new(payload_type, ssrc, init_seq),
        }
    }

    pub fn pack_frame(
        &mut self,
        raw_aac: &Bytes,
        timestamp: u32,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        if raw_aac.is_empty() {
            return;
        }
        let len = raw_aac.len();
        out.push(RtpPiece {
            header: self.seq.next_header(timestamp, true),
            prefix: smallvec![
                0x00,
                0x10,
                ((len >> 5) & 0xFF) as u8,
                ((len & 0x1F) << 3) as u8,
            ],
            payload: raw_aac.clone(),
        });
    }
}

/// Zero-copy RFC 3640 (`AAC-hbr`) RTP depacketizer.
pub struct AacRtpDepacketizer {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
}

impl AacRtpDepacketizer {
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate: if clock_rate > 0 { clock_rate } else { 48_000 },
            normalizer: TimelineNormalizer::new(),
        }
    }

    #[inline]
    pub fn push_rtp(&mut self, pkt: &RtpPacket, ring: &GopRingBuffer) {
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        if self.unpack(pkt, &mut out).is_ok() {
            push_unpacked_to_ring(out, ring);
        }
    }

    pub fn unpack(
        &mut self,
        pkt: &RtpPacket,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), RtpError> {
        let payload = &pkt.payload;
        if payload.len() < 4 {
            return Err(RtpError::Malformed("truncated rtp aac au-headers-length"));
        }
        let au_headers_bytes = (u16::from_be_bytes([payload[0], payload[1]]) as usize).div_ceil(8);
        if payload.len() < 2 + au_headers_bytes {
            return Err(RtpError::Malformed("truncated rtp aac au-header section"));
        }
        let au_count = au_headers_bytes / 2;
        let mut data_off = 2 + au_headers_bytes;
        for i in 0..au_count {
            let hdr_off = 2 + i * 2;
            let au_size =
                (u16::from_be_bytes([payload[hdr_off], payload[hdr_off + 1]]) >> 3) as usize;
            if data_off + au_size > payload.len() {
                return Err(RtpError::Malformed("truncated rtp aac access unit"));
            }
            if au_size > 0 {
                let rtp_ts = pkt.header.timestamp.wrapping_add((i as u32) * 1024);
                let ts_us = self.normalizer.normalize_monotonic(rtp_ts, self.clock_rate);
                out.push(UnpackedItem::Frame(MediaFrame {
                    dts_us: ts_us,
                    pts_us: ts_us,
                    payload: FramePayload::Audio {
                        codec: AudioCodec::Aac,
                        data: payload.slice(data_off..data_off + au_size),
                    },
                }));
            }
            data_off += au_size;
        }
        Ok(())
    }
}

/// Zero-copy raw single-frame audio RTP packetizer (Opus RFC 7587, G.711 PCMA / PCMU).
pub struct RawAudioRtpPacker {
    seq: RtpSeqGen,
}

impl RawAudioRtpPacker {
    pub fn new(payload_type: u8, ssrc: u32, init_seq: u16) -> Self {
        Self {
            seq: RtpSeqGen::new(payload_type, ssrc, init_seq),
        }
    }

    #[inline]
    pub fn pack_one(&mut self, data: &Bytes, timestamp: u32) -> Option<RtpPiece> {
        (!data.is_empty()).then(|| RtpPiece {
            header: self.seq.next_header(timestamp, true),
            prefix: SmallVec::new(),
            payload: data.clone(),
        })
    }

    pub fn pack_frame(&mut self, data: &Bytes, timestamp: u32, out: &mut SmallVec<[RtpPiece; 16]>) {
        if let Some(piece) = self.pack_one(data, timestamp) {
            out.push(piece);
        }
    }
}

/// Zero-copy raw single-frame audio RTP depacketizer (Opus RFC 7587, G.711 PCMA / PCMU).
pub struct RawAudioRtpDepacketizer {
    codec: AudioCodec,
    clock_rate: u32,
    normalizer: TimelineNormalizer,
}

impl RawAudioRtpDepacketizer {
    pub fn new(codec: AudioCodec, clock_rate: u32) -> Self {
        Self {
            codec,
            clock_rate: clock_rate.max(1),
            normalizer: TimelineNormalizer::new(),
        }
    }

    #[inline]
    pub fn push_rtp(&mut self, pkt: &RtpPacket, ring: &GopRingBuffer) {
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        self.unpack(pkt, &mut out);
        push_unpacked_to_ring(out, ring);
    }

    pub fn unpack(&mut self, pkt: &RtpPacket, out: &mut SmallVec<[UnpackedItem; 4]>) {
        if pkt.payload.is_empty() {
            return;
        }
        let ts_us = self
            .normalizer
            .normalize_monotonic(pkt.header.timestamp, self.clock_rate);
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
