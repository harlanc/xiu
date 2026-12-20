use crate::errors::RtpError;
use crate::piece::{push_unpacked_to_ring, RtpPacket, RtpPiece, RtpSeqGen, UnpackedItem};
use bytes::{BufMut, Bytes, BytesMut};
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
use xiu_codec::h264::parse_sps_dimensions;
use xiu_codec::nalu::strip_annexb_prefix;
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{FramePayload, MediaFrame, VideoCodec, VideoCodecConfig};
use xiu_core::ring::GopRingBuffer;

const STAP_A: u8 = 24;
const STAP_B: u8 = 25;
const MTAP_16: u8 = 26;
const MTAP_24: u8 = 27;
const FU_A: u8 = 28;
const FU_B: u8 = 29;
const FU_START: u8 = 0x80;
const FU_END: u8 = 0x40;

/// RFC 6184 H.264 `MediaFrame` -> `RtpPiece` zero-copy packetizer.
pub struct H264RtpPacker {
    seq: RtpSeqGen,
    max_payload: usize,
}

impl H264RtpPacker {
    pub fn new(payload_type: u8, ssrc: u32, init_seq: u16, max_payload: usize) -> Self {
        Self {
            seq: RtpSeqGen::new(payload_type, ssrc, init_seq),
            max_payload: max_payload.max(64),
        }
    }

    pub fn pack(
        &mut self,
        units: &[Bytes],
        is_keyframe: bool,
        cfg: Option<&VideoCodecConfig>,
        timestamp: u32,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        let mut nalus: SmallVec<[Bytes; 10]> = SmallVec::new();
        let mut clean_units: SmallVec<[Bytes; 8]> = SmallVec::with_capacity(units.len());
        let mut has_inline_params = false;
        for raw in units {
            let nalu = strip_annexb_prefix(raw.clone());
            if nalu.is_empty() || matches!(nalu[0] & 0x1F, 9 | 12) {
                continue;
            }
            has_inline_params |= matches!(nalu[0] & 0x1F, 7 | 8);
            clean_units.push(nalu);
        }
        if is_keyframe && !has_inline_params {
            if let Some(VideoCodecConfig::H264 { sps, pps, .. }) = cfg {
                for p in [sps, pps] {
                    let clean = strip_annexb_prefix(p.clone());
                    if !clean.is_empty() {
                        nalus.push(clean);
                    }
                }
            }
        }
        nalus.extend(clean_units);

        let Some(last_idx) = nalus.len().checked_sub(1) else {
            return;
        };
        for (idx, nalu) in nalus.into_iter().enumerate() {
            let is_last = idx == last_idx;
            if nalu.len() <= self.max_payload {
                out.push(RtpPiece {
                    header: self.seq.next_header(timestamp, is_last),
                    prefix: SmallVec::new(),
                    payload: nalu,
                });
            } else {
                let fu_ind = (nalu[0] & 0xE0) | FU_A;
                let nal_type = nalu[0] & 0x1F;
                let max_frag = self.max_payload - 2;
                let mut off = 1usize;
                while off < nalu.len() {
                    let frag_len = (nalu.len() - off).min(max_frag);
                    let is_end = off + frag_len == nalu.len();
                    let fu_hdr = nal_type
                        | if off == 1 { FU_START } else { 0 }
                        | if is_end { FU_END } else { 0 };
                    out.push(RtpPiece {
                        header: self.seq.next_header(timestamp, is_last && is_end),
                        prefix: smallvec![fu_ind, fu_hdr],
                        payload: nalu.slice(off..off + frag_len),
                    });
                    off += frag_len;
                }
            }
        }
    }
}

/// RFC 6184 H.264 `RtpPacket` -> `MediaFrame` (`units: Arc<[Bytes]>`) zero-copy depacketizer.
pub struct H264RtpDepacketizer {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    fu_buf: BytesMut,
    fu_active: bool,
    expected_seq: u16,
    au_ts: Option<u32>,
    au_units: SmallVec<[Bytes; 8]>,
    au_has_vcl: bool,
    au_is_keyframe: bool,
}

impl H264RtpDepacketizer {
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate: if clock_rate > 0 { clock_rate } else { 90_000 },
            normalizer: TimelineNormalizer::new(),
            sps: None,
            pps: None,
            fu_buf: BytesMut::new(),
            fu_active: false,
            expected_seq: 0,
            au_ts: None,
            au_units: SmallVec::new(),
            au_has_vcl: false,
            au_is_keyframe: false,
        }
    }

    pub fn seed_sps_pps(&mut self, sps: Bytes, pps: Bytes) -> Option<VideoCodecConfig> {
        let (sps, pps) = (strip_annexb_prefix(sps), strip_annexb_prefix(pps));
        if !sps.is_empty() {
            self.sps = Some(sps);
        }
        if !pps.is_empty() {
            self.pps = Some(pps);
        }
        self.build_config()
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
        if self.au_ts != Some(pkt.header.timestamp) {
            if self.au_ts.is_some() {
                self.flush_au(out);
                self.fu_active = false;
                self.fu_buf.clear();
            }
            self.au_ts = Some(pkt.header.timestamp);
        }
        let payload = &pkt.payload;
        if payload.is_empty() {
            return Ok(());
        }
        let pkt_type = payload[0] & 0x1F;
        match pkt_type {
            1..=23 => self.on_nalu(payload.clone(), out),
            STAP_A | STAP_B => {
                let mut off = if pkt_type == STAP_B { 3 } else { 1 };
                if payload.len() < off {
                    return Err(RtpError::Malformed("truncated h264 stap header"));
                }
                while off + 2 <= payload.len() {
                    let n = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
                    off += 2;
                    if off + n > payload.len() {
                        return Err(RtpError::Malformed("truncated h264 stap nalu"));
                    }
                    if n > 0 {
                        self.on_nalu(payload.slice(off..off + n), out);
                    }
                    off += n;
                }
            }
            MTAP_16 | MTAP_24 => {
                let meta_len = if pkt_type == MTAP_24 { 4 } else { 3 };
                let mut off = 3usize;
                if payload.len() < off {
                    return Err(RtpError::Malformed("truncated h264 mtap header"));
                }
                while off + 2 <= payload.len() {
                    let sz = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
                    off += 2;
                    if sz < meta_len || off + sz > payload.len() {
                        return Err(RtpError::Malformed("truncated h264 mtap unit"));
                    }
                    let data_len = sz - meta_len;
                    off += meta_len;
                    if data_len > 0 {
                        self.on_nalu(payload.slice(off..off + data_len), out);
                    }
                    off += data_len;
                }
            }
            FU_A | FU_B => {
                let hdr_len = if pkt_type == FU_B { 4 } else { 2 };
                if payload.len() < hdr_len {
                    return Err(RtpError::Malformed("truncated h264 fu-a/b header"));
                }
                let (fu_ind, fu_hdr) = (payload[0], payload[1]);
                let seq = pkt.header.sequence_number;
                if (fu_hdr & FU_START) != 0 {
                    self.fu_buf.clear();
                    self.fu_buf.reserve(1 + payload.len() - hdr_len);
                    self.fu_buf.put_u8((fu_ind & 0xE0) | (fu_hdr & 0x1F));
                    self.fu_buf.extend_from_slice(&payload[hdr_len..]);
                    self.fu_active = true;
                    self.expected_seq = seq.wrapping_add(1);
                } else if self.fu_active {
                    if seq != self.expected_seq {
                        self.fu_active = false;
                        self.fu_buf.clear();
                        return Ok(());
                    }
                    self.fu_buf.extend_from_slice(&payload[hdr_len..]);
                    self.expected_seq = seq.wrapping_add(1);
                } else {
                    return Ok(());
                }
                if (fu_hdr & FU_END) != 0 && self.fu_active {
                    self.fu_active = false;
                    let nalu = self.fu_buf.split().freeze();
                    self.on_nalu(nalu, out);
                }
            }
            _ => {}
        }
        if pkt.header.marker && self.au_has_vcl {
            self.flush_au(out);
        }
        Ok(())
    }

    pub fn flush_au(&mut self, out: &mut SmallVec<[UnpackedItem; 4]>) {
        let Some(raw_ts) = self.au_ts else { return };
        if !self.au_has_vcl || self.au_units.is_empty() {
            self.au_units.clear();
            self.au_has_vcl = false;
            self.au_is_keyframe = false;
            return;
        }
        let ts_us = self.normalizer.normalize_monotonic(raw_ts, self.clock_rate);
        let total_bytes: usize = self.au_units.iter().map(Bytes::len).sum();
        let units: Arc<[Bytes]> = Arc::from(self.au_units.as_slice());
        self.au_units.clear();
        let is_keyframe = std::mem::replace(&mut self.au_is_keyframe, false);
        self.au_has_vcl = false;
        out.push(UnpackedItem::Frame(MediaFrame {
            dts_us: ts_us,
            pts_us: ts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H264,
                is_keyframe,
                units,
                total_bytes,
            },
        }));
    }

    fn on_nalu(&mut self, raw: Bytes, out: &mut SmallVec<[UnpackedItem; 4]>) {
        let nalu = strip_annexb_prefix(raw);
        if nalu.is_empty() {
            return;
        }
        match nalu[0] & 0x1F {
            7 if self.sps.as_ref() != Some(&nalu) => {
                self.sps = Some(nalu);
                if let Some(cfg) = self.build_config() {
                    out.push(UnpackedItem::VideoConfig(cfg));
                }
            }
            8 if self.pps.as_ref() != Some(&nalu) => {
                self.pps = Some(nalu);
                if let Some(cfg) = self.build_config() {
                    out.push(UnpackedItem::VideoConfig(cfg));
                }
            }
            7..=9 | 12 => {}
            5 => {
                self.au_has_vcl = true;
                self.au_is_keyframe = true;
                self.au_units.push(nalu);
            }
            1..=4 => {
                self.au_has_vcl = true;
                self.au_units.push(nalu);
            }
            _ => self.au_units.push(nalu),
        }
    }

    fn build_config(&self) -> Option<VideoCodecConfig> {
        let (sps, pps) = (self.sps.as_ref()?, self.pps.as_ref()?);
        let (width, height) = parse_sps_dimensions(sps);
        Some(VideoCodecConfig::H264 {
            sps: sps.clone(),
            pps: pps.clone(),
            width,
            height,
        })
    }
}
