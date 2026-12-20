use crate::errors::RtpError;
use crate::piece::{push_unpacked_to_ring, RtpPacket, RtpPiece, RtpSeqGen, UnpackedItem};
use bytes::{BufMut, Bytes, BytesMut};
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
use xiu_codec::h265::parse_hevc_sps_dimensions;
use xiu_codec::nalu::strip_annexb_prefix;
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{FramePayload, MediaFrame, VideoCodec, VideoCodecConfig};
use xiu_core::ring::GopRingBuffer;

const H265_AP: u8 = 48;
const H265_FU: u8 = 49;
const H265_PACI: u8 = 50;
const FU_START: u8 = 0x80;
const FU_END: u8 = 0x40;

/// RFC 7798 H.265 `MediaFrame` -> `RtpPiece` zero-copy packetizer.
pub struct H265RtpPacker {
    seq: RtpSeqGen,
    max_payload: usize,
}

impl H265RtpPacker {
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
        let mut nalus: SmallVec<[Bytes; 12]> = SmallVec::new();
        let mut clean_units: SmallVec<[Bytes; 8]> = SmallVec::with_capacity(units.len());
        let mut has_inline_params = false;
        for raw in units {
            let nalu = strip_annexb_prefix(raw.clone());
            if nalu.len() < 2 || matches!((nalu[0] >> 1) & 0x3F, 35 | 38) {
                continue;
            }
            has_inline_params |= matches!((nalu[0] >> 1) & 0x3F, 32..=34);
            clean_units.push(nalu);
        }
        if is_keyframe && !has_inline_params {
            if let Some(VideoCodecConfig::H265 { vps, sps, pps, .. }) = cfg {
                for p in [vps, sps, pps] {
                    let clean = strip_annexb_prefix(p.clone());
                    if clean.len() >= 2 {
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
                let (b0, b1) = (nalu[0], nalu[1]);
                let hdr0 = (b0 & 0x81) | (H265_FU << 1);
                let fu_type = (b0 >> 1) & 0x3F;
                let max_frag = self.max_payload - 3;
                let mut off = 2usize;
                while off < nalu.len() {
                    let frag_len = (nalu.len() - off).min(max_frag);
                    let is_end = off + frag_len == nalu.len();
                    let fu_hdr = fu_type
                        | if off == 2 { FU_START } else { 0 }
                        | if is_end { FU_END } else { 0 };
                    out.push(RtpPiece {
                        header: self.seq.next_header(timestamp, is_last && is_end),
                        prefix: smallvec![hdr0, b1, fu_hdr],
                        payload: nalu.slice(off..off + frag_len),
                    });
                    off += frag_len;
                }
            }
        }
    }
}

/// RFC 7798 H.265 `RtpPacket` -> `MediaFrame` (`units: Arc<[Bytes]>`) zero-copy depacketizer.
pub struct H265RtpDepacketizer {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    vps: Option<Bytes>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    fu_buf: BytesMut,
    fu_active: bool,
    expected_seq: u16,
    using_donl: bool,
    au_ts: Option<u32>,
    au_units: SmallVec<[Bytes; 8]>,
    au_has_vcl: bool,
    au_is_keyframe: bool,
}

impl H265RtpDepacketizer {
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate: if clock_rate > 0 { clock_rate } else { 90_000 },
            normalizer: TimelineNormalizer::new(),
            vps: None,
            sps: None,
            pps: None,
            fu_buf: BytesMut::new(),
            fu_active: false,
            expected_seq: 0,
            using_donl: false,
            au_ts: None,
            au_units: SmallVec::new(),
            au_has_vcl: false,
            au_is_keyframe: false,
        }
    }

    pub fn with_donl(mut self, using_donl: bool) -> Self {
        self.using_donl = using_donl;
        self
    }

    pub fn seed_vps_sps_pps(
        &mut self,
        vps: Bytes,
        sps: Bytes,
        pps: Bytes,
    ) -> Option<VideoCodecConfig> {
        let (vps, sps, pps) = (
            strip_annexb_prefix(vps),
            strip_annexb_prefix(sps),
            strip_annexb_prefix(pps),
        );
        if vps.len() >= 2 {
            self.vps = Some(vps);
        }
        if sps.len() >= 2 {
            self.sps = Some(sps);
        }
        if pps.len() >= 2 {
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
        if payload.len() < 2 {
            return Ok(());
        }
        match (payload[0] >> 1) & 0x3F {
            H265_AP => {
                let mut off = 2usize;
                let mut first = true;
                while off < payload.len() {
                    if self.using_donl {
                        let don = if first { 2 } else { 1 };
                        if off + don > payload.len() {
                            return Err(RtpError::Malformed("truncated h265 ap donl/dond"));
                        }
                        off += don;
                    }
                    first = false;
                    if off + 2 > payload.len() {
                        return Err(RtpError::Malformed("truncated h265 ap length"));
                    }
                    let n = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
                    off += 2;
                    if off + n > payload.len() {
                        return Err(RtpError::Malformed("truncated h265 ap nalu"));
                    }
                    if n > 0 {
                        self.on_nalu(payload.slice(off..off + n), out);
                    }
                    off += n;
                }
            }
            H265_FU => {
                if payload.len() < 3 {
                    return Err(RtpError::Malformed("truncated h265 fu header"));
                }
                let (b0, b1, fu_hdr) = (payload[0], payload[1], payload[2]);
                let is_start = (fu_hdr & FU_START) != 0;
                let hdr_len = if self.using_donl && is_start { 5 } else { 3 };
                if payload.len() < hdr_len {
                    return Err(RtpError::Malformed("truncated h265 fu donl"));
                }
                let seq = pkt.header.sequence_number;
                if is_start {
                    self.fu_buf.clear();
                    self.fu_buf.reserve(2 + payload.len() - hdr_len);
                    self.fu_buf.put_u8((b0 & 0x81) | ((fu_hdr & 0x3F) << 1));
                    self.fu_buf.put_u8(b1);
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
            H265_PACI => {}
            _ => self.on_nalu(payload.clone(), out),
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
                codec: VideoCodec::H265,
                is_keyframe,
                units,
                total_bytes,
            },
        }));
    }

    fn on_nalu(&mut self, raw: Bytes, out: &mut SmallVec<[UnpackedItem; 4]>) {
        let nalu = strip_annexb_prefix(raw);
        if nalu.len() < 2 {
            return;
        }
        match (nalu[0] >> 1) & 0x3F {
            32 if self.vps.as_ref() != Some(&nalu) => {
                self.vps = Some(nalu);
                if let Some(cfg) = self.build_config() {
                    out.push(UnpackedItem::VideoConfig(cfg));
                }
            }
            33 if self.sps.as_ref() != Some(&nalu) => {
                self.sps = Some(nalu);
                if let Some(cfg) = self.build_config() {
                    out.push(UnpackedItem::VideoConfig(cfg));
                }
            }
            34 if self.pps.as_ref() != Some(&nalu) => {
                self.pps = Some(nalu);
                if let Some(cfg) = self.build_config() {
                    out.push(UnpackedItem::VideoConfig(cfg));
                }
            }
            32..=35 | 38 => {}
            16..=21 => {
                self.au_has_vcl = true;
                self.au_is_keyframe = true;
                self.au_units.push(nalu);
            }
            0..=15 | 22..=31 => {
                self.au_has_vcl = true;
                self.au_units.push(nalu);
            }
            _ => self.au_units.push(nalu),
        }
    }

    fn build_config(&self) -> Option<VideoCodecConfig> {
        let (vps, sps, pps) = (self.vps.as_ref()?, self.sps.as_ref()?, self.pps.as_ref()?);
        let (width, height) = parse_hevc_sps_dimensions(sps);
        Some(VideoCodecConfig::H265 {
            vps: vps.clone(),
            sps: sps.clone(),
            pps: pps.clone(),
            width,
            height,
        })
    }
}
