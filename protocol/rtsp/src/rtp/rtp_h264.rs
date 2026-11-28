use super::define;
use super::errors::UnPackerError;
use super::rtp_header::RtpHeader;
use super::utils::{self, strip_annexb_prefix, UnpackedItem};
use super::{RtpPacket, RtpPiece};
use crate::sdp::fmtp::parse_h264_sps_dimensions;
use bytes::{BufMut, Bytes, BytesMut};
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{FramePayload, MediaFrame, VideoCodec, VideoCodecConfig};

pub struct RtpH264Packer {
    header: RtpHeader,
    mtu: usize,
}

impl RtpH264Packer {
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

    /// Zero-copy RFC 6184 packetization of an H.264 Access Unit (`units` = raw NALUs without start codes).
    /// Sets the RTP Marker bit (`M=1`) strictly on the final packet of the final NALU in the AU.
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
            if nalu.is_empty() {
                continue;
            }
            let is_last_nalu = idx == last_idx;
            if define::RTP_FIXED_HEADER_LEN + nalu.len() <= self.mtu {
                self.pack_single(nalu, is_last_nalu, out);
            } else {
                self.pack_fu_a(nalu, is_last_nalu, out);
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

    fn pack_fu_a(
        &mut self,
        nalu: Bytes,
        is_last_nalu: bool,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        let nal_hdr = nalu[0];
        let fu_indicator = (nal_hdr & 0xE0) | define::FU_A;
        let nal_type = nal_hdr & 0x1F;
        let max_frag = self.mtu - define::RTP_FIXED_HEADER_LEN - 2;

        let mut offset = 1usize;
        while offset < nalu.len() {
            let frag_len = (nalu.len() - offset).min(max_frag);
            let is_start = offset == 1;
            let is_end = offset + frag_len == nalu.len();

            let mut fu_header = nal_type;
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
                prefix: smallvec![fu_indicator, fu_header],
                payload: nalu.slice(offset..offset + frag_len),
            });

            offset += frag_len;
        }
    }
}

pub struct RtpH264UnPacker {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    last_dts_us: Option<i64>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    fu_buffer: BytesMut,
    fu_active: bool,
    expected_seq: u16,
    au_ts: Option<u32>,
    au_units: SmallVec<[Bytes; 8]>,
    au_has_vcl: bool,
    au_is_keyframe: bool,
}

impl Default for RtpH264UnPacker {
    fn default() -> Self {
        Self::new(90_000)
    }
}

impl RtpH264UnPacker {
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate: if clock_rate > 0 { clock_rate } else { 90_000 },
            normalizer: TimelineNormalizer::new(),
            last_dts_us: None,
            sps: None,
            pps: None,
            fu_buffer: BytesMut::new(),
            fu_active: false,
            expected_seq: 0,
            au_ts: None,
            au_units: SmallVec::new(),
            au_has_vcl: false,
            au_is_keyframe: false,
        }
    }

    pub fn seed_sps_pps(&mut self, sps: Bytes, pps: Bytes) {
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

        if pkt.payload.is_empty() {
            return Ok(());
        }

        let packet_type = pkt.payload[0] & 0x1F;
        match packet_type {
            1..=23 => {
                self.push_nalu(pkt.payload.clone(), out);
            }
            define::STAP_A | define::STAP_B => {
                self.unpack_stap(&pkt.payload, packet_type, out)?;
            }
            define::MTAP_16 | define::MTAP_24 => {
                self.unpack_mtap(&pkt.payload, packet_type, out)?;
            }
            define::FU_A | define::FU_B => {
                self.unpack_fu(&pkt.payload, pkt.header.seq_number, packet_type, out)?;
            }
            _ => {}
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
                codec: VideoCodec::H264,
                is_keyframe,
                units,
                total_bytes,
            },
        }));
    }

    fn push_nalu(&mut self, raw_nalu: Bytes, out: &mut SmallVec<[UnpackedItem; 4]>) {
        let nalu = strip_annexb_prefix(raw_nalu);
        if nalu.is_empty() {
            return;
        }
        match nalu[0] & 0x1F {
            7 => {
                if self.sps.as_ref() != Some(&nalu) {
                    self.sps = Some(nalu);
                    self.maybe_emit_config(out);
                }
            }
            8 => {
                if self.pps.as_ref() != Some(&nalu) {
                    self.pps = Some(nalu);
                    self.maybe_emit_config(out);
                }
            }
            9 => {}
            5 => {
                self.au_has_vcl = true;
                self.au_is_keyframe = true;
                self.au_units.push(nalu);
            }
            1..=4 => {
                self.au_has_vcl = true;
                self.au_units.push(nalu);
            }
            _ => {
                self.au_units.push(nalu);
            }
        }
    }

    fn maybe_emit_config(&self, out: &mut SmallVec<[UnpackedItem; 4]>) {
        if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
            let (width, height) = parse_h264_sps_dimensions(sps);
            out.push(UnpackedItem::VideoConfig(VideoCodecConfig::H264 {
                sps: sps.clone(),
                pps: pps.clone(),
                width,
                height,
            }));
        }
    }

    fn unpack_stap(
        &mut self,
        payload: &Bytes,
        t: define::RtpNalType,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        let mut off = if t == define::STAP_B { 3usize } else { 1usize };
        if payload.len() < off {
            return Err(UnPackerError::malformed("truncated stap header"));
        }
        while off + 2 <= payload.len() {
            let len = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
            off += 2;
            if off + len > payload.len() {
                return Err(UnPackerError::malformed("truncated stap nalu"));
            }
            if len > 0 {
                self.push_nalu(payload.slice(off..off + len), out);
            }
            off += len;
        }
        Ok(())
    }

    fn unpack_mtap(
        &mut self,
        payload: &Bytes,
        t: define::RtpNalType,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        let ts_bytes = if t == define::MTAP_24 { 3usize } else { 2usize };
        let mut off = 3usize; // 1B header + 2B DONB
        if payload.len() < off {
            return Err(UnPackerError::malformed("truncated mtap header"));
        }
        while off + 2 <= payload.len() {
            let nalu_size = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
            off += 2;
            let meta_len = 1 + ts_bytes; // 1B DOND + TS offset
            if nalu_size < meta_len || off + nalu_size > payload.len() {
                return Err(UnPackerError::malformed("truncated mtap unit"));
            }
            let data_len = nalu_size - meta_len;
            off += meta_len;
            if data_len > 0 {
                self.push_nalu(payload.slice(off..off + data_len), out);
            }
            off += data_len;
        }
        Ok(())
    }

    fn unpack_fu(
        &mut self,
        payload: &Bytes,
        seq_number: u16,
        t: define::RtpNalType,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        let hdr_len = if t == define::FU_B { 4usize } else { 2usize };
        if payload.len() < hdr_len {
            return Err(UnPackerError::malformed("truncated fu-a/b header"));
        }
        let fu_indicator = payload[0];
        let fu_header = payload[1];
        let is_start = utils::is_fu_start(fu_header);
        let is_end = utils::is_fu_end(fu_header);

        if is_start {
            self.fu_buffer.clear();
            let frag = &payload[hdr_len..];
            self.fu_buffer.reserve(1 + frag.len());
            self.fu_buffer
                .put_u8((fu_indicator & 0xE0) | (fu_header & 0x1F));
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
