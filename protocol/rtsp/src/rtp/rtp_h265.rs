use super::define;
use super::errors::UnPackerError;
use super::rtp_header::RtpHeader;
use super::utils::{self, strip_annexb_prefix, UnpackedItem};
use super::{RtpPacket, RtpPiece};
use bytes::{BufMut, Bytes, BytesMut};
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{FramePayload, MediaFrame, VideoCodec, VideoCodecConfig};

pub struct RtpH265Packer {
    header: RtpHeader,
    mtu: usize,
}

impl RtpH265Packer {
    pub fn new(payload_type: u8, ssrc: u32, init_seq: u16, mtu: usize) -> Self {
        Self {
            header: RtpHeader {
                version: 2,
                payload_type,
                seq_number: init_seq,
                ssrc,
                ..Default::default()
            },
            mtu: mtu.max(64),
        }
    }

    pub fn pack_units(
        &mut self,
        units: &[Bytes],
        timestamp: u32,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        self.header.timestamp = timestamp;
        let last_non_empty = units.iter().rposition(|u| !u.is_empty());
        let Some(last_idx) = last_non_empty else {
            return;
        };

        for (idx, raw_nalu) in units.iter().enumerate() {
            let nalu = strip_annexb_prefix(raw_nalu.clone());
            if nalu.len() < 2 {
                continue;
            }
            let is_last_nalu = idx == last_idx;
            if define::RTP_FIXED_HEADER_LEN + nalu.len() <= self.mtu {
                self.pack_single(nalu, is_last_nalu, out);
            } else {
                self.pack_fu(nalu, is_last_nalu, out);
            }
        }
    }

    #[inline]
    fn pack_single(
        &mut self,
        nalu: Bytes,
        is_last_nalu: bool,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        let mut hdr = self.header.clone();
        hdr.marker = u8::from(is_last_nalu);
        self.header.seq_number = self.header.seq_number.wrapping_add(1);
        out.push(RtpPiece {
            header: hdr,
            prefix: SmallVec::new(),
            payload: nalu,
        });
    }

    fn pack_fu(
        &mut self,
        nalu: Bytes,
        is_last_nalu: bool,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        let b0 = nalu[0];
        let b1 = nalu[1];
        let payload_hdr_0 = (b0 & 0x81) | (define::FU << 1);
        let fu_type = (b0 >> 1) & 0x3F;
        let max_frag = self.mtu - define::RTP_FIXED_HEADER_LEN - 3;

        let mut offset = 2usize;
        while offset < nalu.len() {
            let frag_len = (nalu.len() - offset).min(max_frag);
            let is_start = offset == 2;
            let is_end = offset + frag_len == nalu.len();

            let mut fu_header = fu_type;
            if is_start {
                fu_header |= define::FU_START;
            }
            if is_end {
                fu_header |= define::FU_END;
            }

            let mut hdr = self.header.clone();
            hdr.marker = u8::from(is_last_nalu && is_end);
            self.header.seq_number = self.header.seq_number.wrapping_add(1);

            out.push(RtpPiece {
                header: hdr,
                prefix: smallvec![payload_hdr_0, b1, fu_header],
                payload: nalu.slice(offset..offset + frag_len),
            });

            offset += frag_len;
        }
    }
}

pub struct RtpH265UnPacker {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    last_dts_us: Option<i64>,
    vps: Option<Bytes>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    fu_buffer: BytesMut,
    fu_active: bool,
    expected_seq: u16,
    using_donl_field: bool,
    au_ts: Option<u32>,
    au_units: SmallVec<[Bytes; 8]>,
    au_has_vcl: bool,
    au_is_keyframe: bool,
}

impl Default for RtpH265UnPacker {
    fn default() -> Self {
        Self::new(90_000)
    }
}

impl RtpH265UnPacker {
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate: if clock_rate > 0 { clock_rate } else { 90_000 },
            normalizer: TimelineNormalizer::new(),
            last_dts_us: None,
            vps: None,
            sps: None,
            pps: None,
            fu_buffer: BytesMut::new(),
            fu_active: false,
            expected_seq: 0,
            using_donl_field: false,
            au_ts: None,
            au_units: SmallVec::new(),
            au_has_vcl: false,
            au_is_keyframe: false,
        }
    }

    pub fn seed_vps_sps_pps(&mut self, vps: Bytes, sps: Bytes, pps: Bytes) {
        if !vps.is_empty() {
            self.vps = Some(vps);
        }
        if !sps.is_empty() {
            self.sps = Some(sps);
        }
        if !pps.is_empty() {
            self.pps = Some(pps);
        }
    }

    pub fn unpack(
        &mut self,
        pkt: &RtpPacket,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        if self.au_ts != Some(pkt.header.timestamp) {
            if self.au_ts.is_some() {
                self.flush_au(out);
                if self.fu_active {
                    self.fu_active = false;
                    self.fu_buffer.clear();
                }
            }
            self.au_ts = Some(pkt.header.timestamp);
        }

        if pkt.payload.len() < 2 {
            return Ok(());
        }

        let packet_type = (pkt.payload[0] >> 1) & 0x3F;
        match packet_type {
            define::FU => self.unpack_fu(&pkt.payload, pkt.header.seq_number, out)?,
            define::AP => self.unpack_ap(&pkt.payload, out)?,
            define::PACI => {}
            _ => self.push_nalu(pkt.payload.clone(), out),
        }

        if pkt.header.marker != 0 && self.au_has_vcl {
            self.flush_au(out);
        }

        Ok(())
    }

    pub fn flush_au(&mut self, out: &mut SmallVec<[UnpackedItem; 4]>) {
        let Some(raw_ts) = self.au_ts else {
            return;
        };
        if !self.au_has_vcl || self.au_units.is_empty() {
            self.au_units.clear();
            self.au_has_vcl = false;
            self.au_is_keyframe = false;
            return;
        }
        let norm_us = self.normalizer.normalize(raw_ts, self.clock_rate);
        let dts_us = match self.last_dts_us {
            Some(prev) if norm_us < prev => prev,
            _ => norm_us,
        };
        self.last_dts_us = Some(dts_us);
        let pts_us = norm_us.max(dts_us);
        let total_bytes: usize = self.au_units.iter().map(Bytes::len).sum();
        let units: Arc<[Bytes]> = Arc::from(self.au_units.as_slice());
        self.au_units.clear();
        let is_keyframe = self.au_is_keyframe;
        self.au_has_vcl = false;
        self.au_is_keyframe = false;

        out.push(UnpackedItem::Frame(MediaFrame {
            dts_us,
            pts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe,
                units,
                total_bytes,
            },
        }));
    }

    fn push_nalu(&mut self, raw_nalu: Bytes, out: &mut SmallVec<[UnpackedItem; 4]>) {
        let nalu = strip_annexb_prefix(raw_nalu);
        if nalu.len() < 2 {
            return;
        }
        let nal_type = (nalu[0] >> 1) & 0x3F;
        match nal_type {
            32 => {
                if self.vps.as_ref() != Some(&nalu) {
                    self.vps = Some(nalu);
                    self.maybe_emit_config(out);
                }
            }
            33 => {
                if self.sps.as_ref() != Some(&nalu) {
                    self.sps = Some(nalu);
                    self.maybe_emit_config(out);
                }
            }
            34 => {
                if self.pps.as_ref() != Some(&nalu) {
                    self.pps = Some(nalu);
                    self.maybe_emit_config(out);
                }
            }
            35 => {}
            16..=21 => {
                self.au_has_vcl = true;
                self.au_is_keyframe = true;
                self.au_units.push(nalu);
            }
            0..=15 | 22..=31 => {
                self.au_has_vcl = true;
                self.au_units.push(nalu);
            }
            _ => {
                self.au_units.push(nalu);
            }
        }
    }

    fn maybe_emit_config(&self, out: &mut SmallVec<[UnpackedItem; 4]>) {
        if let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) {
            out.push(UnpackedItem::VideoConfig(VideoCodecConfig::H265 {
                vps: vps.clone(),
                sps: sps.clone(),
                pps: pps.clone(),
                width: 0,
                height: 0,
            }));
        }
    }

    fn unpack_ap(
        &mut self,
        payload: &Bytes,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        let mut off = 2usize;
        while off + 2 <= payload.len() {
            if self.using_donl_field {
                if off + 2 > payload.len() {
                    return Err(UnPackerError::malformed("truncated h265 ap donl"));
                }
                off += 2;
            }
            if off + 2 > payload.len() {
                break;
            }
            let nalu_len = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
            off += 2;
            if off + nalu_len > payload.len() {
                return Err(UnPackerError::malformed("truncated h265 ap nalu"));
            }
            if nalu_len > 0 {
                self.push_nalu(payload.slice(off..off + nalu_len), out);
            }
            off += nalu_len;
        }
        Ok(())
    }

    fn unpack_fu(
        &mut self,
        payload: &Bytes,
        seq_number: u16,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        let hdr_len = if self.using_donl_field { 5usize } else { 3usize };
        if payload.len() < hdr_len {
            return Err(UnPackerError::malformed("truncated h265 fu header"));
        }
        let b0 = payload[0];
        let b1 = payload[1];
        let fu_header = payload[2];
        let is_start = utils::is_fu_start(fu_header);
        let is_end = utils::is_fu_end(fu_header);

        if is_start {
            self.fu_buffer.clear();
            let frag = &payload[hdr_len..];
            self.fu_buffer.reserve(2 + frag.len());
            let nal_b0 = (b0 & 0x81) | ((fu_header & 0x3F) << 1);
            self.fu_buffer.put_u8(nal_b0);
            self.fu_buffer.put_u8(b1);
            self.fu_buffer.extend_from_slice(frag);
            self.fu_active = true;
            self.expected_seq = seq_number.wrapping_add(1);
        } else if self.fu_active {
            if seq_number != self.expected_seq {
                self.fu_active = false;
                self.fu_buffer.clear();
                return Ok(());
            }
            self.fu_buffer.extend_from_slice(&payload[hdr_len..]);
            self.expected_seq = seq_number.wrapping_add(1);
        } else {
            return Ok(());
        }

        if is_end && self.fu_active {
            self.fu_active = false;
            let nalu = self.fu_buffer.split().freeze();
            self.push_nalu(nalu, out);
        }

        Ok(())
    }
}
