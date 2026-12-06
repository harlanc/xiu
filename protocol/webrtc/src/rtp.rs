//! Zero-copy RTP <-> `MediaFrame` packetizers and depacketizers for WebRTC WHIP/WHEP.

use bytes::{BufMut, Bytes, BytesMut};
use smallvec::SmallVec;
use std::sync::Arc;
use webrtc::rtp::header::Header as RtpHeader;
use webrtc::rtp::packet::Packet as RtpPacket;
use xiu_codec::av1::{
    build_av1c_from_seq_header, ensure_obu_size_field, is_av1_keyframe, parse_obu_unit,
    read_uleb128, strip_obu_size_field, write_uleb128, OBU_FRAME, OBU_FRAME_HEADER, OBU_PADDING,
    OBU_REDUNDANT_FRAME_HEADER, OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER, OBU_TILE_GROUP,
    OBU_TILE_LIST,
};
use xiu_codec::h264::parse_sps_dimensions;
use xiu_codec::nalu::strip_annexb_prefix;
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{FramePayload, MediaFrame, VideoCodec, VideoCodecConfig};
use xiu_core::ring::GopRingBuffer;

const WEBRTC_MAX_RTP_PAYLOAD: usize = 1188;

const H264_STAP_A: u8 = 24;
const H264_STAP_B: u8 = 25;
const H264_FU_A: u8 = 28;
const H264_FU_B: u8 = 29;

const H265_AP: u8 = 48;
const H265_FU: u8 = 49;

const FU_START: u8 = 0x80;
const FU_END: u8 = 0x40;

/// RFC 6184 H.264 RTP -> `MediaFrame` (`units: Arc<[Bytes]>`) zero-copy depacketizer.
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

    pub fn seed_sps_pps(&mut self, sps: Bytes, pps: Bytes, ring: &GopRingBuffer) {
        if !sps.is_empty() {
            self.sps = Some(sps);
        }
        if !pps.is_empty() {
            self.pps = Some(pps);
        }
        self.emit_config_if_ready(ring);
    }

    pub fn push_rtp(&mut self, pkt: &RtpPacket, ring: &GopRingBuffer) {
        if self.au_ts != Some(pkt.header.timestamp) {
            if self.au_ts.is_some() {
                self.flush_au(ring);
                if self.fu_active {
                    self.fu_active = false;
                    self.fu_buf.clear();
                }
            }
            self.au_ts = Some(pkt.header.timestamp);
        }

        let payload = &pkt.payload;
        if payload.is_empty() {
            return;
        }

        let pkt_type = payload[0] & 0x1F;
        match pkt_type {
            1..=23 => self.on_nalu(payload.clone(), ring),
            H264_STAP_A | H264_STAP_B => {
                let mut off = if pkt_type == H264_STAP_B {
                    3usize
                } else {
                    1usize
                };
                while off + 2 <= payload.len() {
                    let n = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
                    off += 2;
                    if off + n > payload.len() {
                        break;
                    }
                    if n > 0 {
                        self.on_nalu(payload.slice(off..off + n), ring);
                    }
                    off += n;
                }
            }
            H264_FU_A | H264_FU_B => {
                let hdr_len = if pkt_type == H264_FU_B {
                    4usize
                } else {
                    2usize
                };
                if payload.len() < hdr_len {
                    return;
                }
                let fu_ind = payload[0];
                let fu_hdr = payload[1];
                let is_start = (fu_hdr & FU_START) != 0;
                let is_end = (fu_hdr & FU_END) != 0;

                if is_start {
                    self.fu_buf.clear();
                    let frag = &payload[hdr_len..];
                    self.fu_buf.reserve(1 + frag.len());
                    self.fu_buf.put_u8((fu_ind & 0xE0) | (fu_hdr & 0x1F));
                    self.fu_buf.extend_from_slice(frag);
                    self.fu_active = true;
                    self.expected_seq = pkt.header.sequence_number.wrapping_add(1);
                } else if self.fu_active {
                    if pkt.header.sequence_number != self.expected_seq {
                        self.fu_active = false;
                        self.fu_buf.clear();
                        return;
                    }
                    self.fu_buf.extend_from_slice(&payload[hdr_len..]);
                    self.expected_seq = pkt.header.sequence_number.wrapping_add(1);
                } else {
                    return;
                }

                if is_end && self.fu_active {
                    self.fu_active = false;
                    let nalu = self.fu_buf.split().freeze();
                    self.on_nalu(nalu, ring);
                }
            }
            _ => {}
        }

        if pkt.header.marker && self.au_has_vcl {
            self.flush_au(ring);
        }
    }

    pub fn flush_au(&mut self, ring: &GopRingBuffer) {
        let Some(raw_ts) = self.au_ts else {
            return;
        };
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
        let is_keyframe = self.au_is_keyframe;
        self.au_has_vcl = false;
        self.au_is_keyframe = false;

        ring.push(Arc::new(MediaFrame {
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

    fn on_nalu(&mut self, raw: Bytes, ring: &GopRingBuffer) {
        let nalu = strip_annexb_prefix(raw);
        if nalu.is_empty() {
            return;
        }
        match nalu[0] & 0x1F {
            7 => {
                if self.sps.as_ref() != Some(&nalu) {
                    self.sps = Some(nalu);
                    self.emit_config_if_ready(ring);
                }
            }
            8 => {
                if self.pps.as_ref() != Some(&nalu) {
                    self.pps = Some(nalu);
                    self.emit_config_if_ready(ring);
                }
            }
            9 | 12 => {}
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

    fn emit_config_if_ready(&self, ring: &GopRingBuffer) {
        if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
            let (width, height) = parse_sps_dimensions(sps);
            ring.set_video_config(VideoCodecConfig::H264 {
                sps: sps.clone(),
                pps: pps.clone(),
                width,
                height,
            });
        }
    }
}

/// RFC 7798 H.265 RTP -> `MediaFrame` (`units: Arc<[Bytes]>`) zero-copy depacketizer.
pub struct H265RtpDepacketizer {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    vps: Option<Bytes>,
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
            au_ts: None,
            au_units: SmallVec::new(),
            au_has_vcl: false,
            au_is_keyframe: false,
        }
    }

    pub fn push_rtp(&mut self, pkt: &RtpPacket, ring: &GopRingBuffer) {
        if self.au_ts != Some(pkt.header.timestamp) {
            if self.au_ts.is_some() {
                self.flush_au(ring);
                if self.fu_active {
                    self.fu_active = false;
                    self.fu_buf.clear();
                }
            }
            self.au_ts = Some(pkt.header.timestamp);
        }

        let payload = &pkt.payload;
        if payload.len() < 2 {
            return;
        }
        let pkt_type = (payload[0] >> 1) & 0x3F;
        match pkt_type {
            H265_AP => {
                let mut off = 2usize;
                while off + 2 <= payload.len() {
                    let n = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
                    off += 2;
                    if off + n > payload.len() {
                        break;
                    }
                    if n > 0 {
                        self.on_nalu(payload.slice(off..off + n), ring);
                    }
                    off += n;
                }
            }
            H265_FU => {
                if payload.len() < 3 {
                    return;
                }
                let b0 = payload[0];
                let b1 = payload[1];
                let fu_hdr = payload[2];
                let is_start = (fu_hdr & FU_START) != 0;
                let is_end = (fu_hdr & FU_END) != 0;

                if is_start {
                    self.fu_buf.clear();
                    let frag = &payload[3..];
                    self.fu_buf.reserve(2 + frag.len());
                    self.fu_buf.put_u8((b0 & 0x81) | ((fu_hdr & 0x3F) << 1));
                    self.fu_buf.put_u8(b1);
                    self.fu_buf.extend_from_slice(frag);
                    self.fu_active = true;
                    self.expected_seq = pkt.header.sequence_number.wrapping_add(1);
                } else if self.fu_active {
                    if pkt.header.sequence_number != self.expected_seq {
                        self.fu_active = false;
                        self.fu_buf.clear();
                        return;
                    }
                    self.fu_buf.extend_from_slice(&payload[3..]);
                    self.expected_seq = pkt.header.sequence_number.wrapping_add(1);
                } else {
                    return;
                }

                if is_end && self.fu_active {
                    self.fu_active = false;
                    let nalu = self.fu_buf.split().freeze();
                    self.on_nalu(nalu, ring);
                }
            }
            50 => {}
            _ => self.on_nalu(payload.clone(), ring),
        }

        if pkt.header.marker && self.au_has_vcl {
            self.flush_au(ring);
        }
    }

    pub fn flush_au(&mut self, ring: &GopRingBuffer) {
        let Some(raw_ts) = self.au_ts else {
            return;
        };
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
        let is_keyframe = self.au_is_keyframe;
        self.au_has_vcl = false;
        self.au_is_keyframe = false;

        ring.push(Arc::new(MediaFrame {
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

    fn on_nalu(&mut self, raw: Bytes, ring: &GopRingBuffer) {
        let nalu = strip_annexb_prefix(raw);
        if nalu.len() < 2 {
            return;
        }
        let nal_type = (nalu[0] >> 1) & 0x3F;
        match nal_type {
            32 => {
                if self.vps.as_ref() != Some(&nalu) {
                    self.vps = Some(nalu);
                    self.emit_config_if_ready(ring);
                }
            }
            33 => {
                if self.sps.as_ref() != Some(&nalu) {
                    self.sps = Some(nalu);
                    self.emit_config_if_ready(ring);
                }
            }
            34 => {
                if self.pps.as_ref() != Some(&nalu) {
                    self.pps = Some(nalu);
                    self.emit_config_if_ready(ring);
                }
            }
            35 | 38 => {}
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

    fn emit_config_if_ready(&self, ring: &GopRingBuffer) {
        if let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) {
            ring.set_video_config(VideoCodecConfig::H265 {
                vps: vps.clone(),
                sps: sps.clone(),
                pps: pps.clone(),
                width: 0,
                height: 0,
            });
        }
    }
}

/// AOM AV1 RTP Payload Format v1.0 -> `MediaFrame` (`units: Arc<[Bytes]>`) depacketizer.
/// Normalizes every output OBU to canonical Low-Overhead Bitstream Format (`obu_has_size_field = 1`).
pub struct Av1RtpDepacketizer {
    clock_rate: u32,
    normalizer: TimelineNormalizer,
    seq_header_obu: Option<Bytes>,
    frag_buf: BytesMut,
    frag_active: bool,
    expected_seq: u16,
    tu_ts: Option<u32>,
    tu_units: SmallVec<[Bytes; 8]>,
    tu_has_frame: bool,
    tu_is_keyframe: bool,
}

impl Av1RtpDepacketizer {
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate: if clock_rate > 0 { clock_rate } else { 90_000 },
            normalizer: TimelineNormalizer::new(),
            seq_header_obu: None,
            frag_buf: BytesMut::new(),
            frag_active: false,
            expected_seq: 0,
            tu_ts: None,
            tu_units: SmallVec::new(),
            tu_has_frame: false,
            tu_is_keyframe: false,
        }
    }

    pub fn push_rtp(&mut self, pkt: &RtpPacket, ring: &GopRingBuffer) {
        if self.tu_ts != Some(pkt.header.timestamp) {
            if self.tu_ts.is_some() {
                if self.frag_active {
                    self.frag_active = false;
                    self.frag_buf.clear();
                }
                self.flush_tu(ring);
            }
            self.tu_ts = Some(pkt.header.timestamp);
        }

        let payload = &pkt.payload;
        if payload.len() < 2 {
            return;
        }

        let agg = payload[0];
        let z_flag = (agg & 0x80) != 0;
        let y_flag = (agg & 0x40) != 0;
        let w_count = (agg >> 4) & 0x03;
        let n_flag = (agg & 0x08) != 0;

        if n_flag && !z_flag {
            self.tu_is_keyframe = true;
        }

        let mut elements: SmallVec<[&[u8]; 8]> = SmallVec::new();
        let mut off = 1usize;
        if w_count == 0 {
            while off < payload.len() {
                let Some((elem_len, leb_len)) = read_uleb128(&payload[off..]) else {
                    self.frag_active = false;
                    self.frag_buf.clear();
                    return;
                };
                off += leb_len;
                if off + elem_len > payload.len() {
                    self.frag_active = false;
                    self.frag_buf.clear();
                    return;
                }
                if elem_len > 0 {
                    elements.push(&payload[off..off + elem_len]);
                }
                off += elem_len;
            }
        } else {
            for _ in 0..(w_count as usize - 1) {
                let Some((elem_len, leb_len)) = read_uleb128(&payload[off..]) else {
                    self.frag_active = false;
                    self.frag_buf.clear();
                    return;
                };
                off += leb_len;
                if off + elem_len > payload.len() {
                    self.frag_active = false;
                    self.frag_buf.clear();
                    return;
                }
                if elem_len > 0 {
                    elements.push(&payload[off..off + elem_len]);
                }
                off += elem_len;
            }
            if off < payload.len() {
                elements.push(&payload[off..]);
            }
        }

        if elements.is_empty() {
            return;
        }

        if !z_flag && self.frag_active {
            self.frag_active = false;
            self.frag_buf.clear();
        }

        let last_idx = elements.len() - 1;
        for (idx, elem) in elements.into_iter().enumerate() {
            if last_idx == 0 && z_flag && y_flag {
                // Middle fragment of a multi-packet OBU
                if self.frag_active && pkt.header.sequence_number == self.expected_seq {
                    self.frag_buf.extend_from_slice(elem);
                    self.expected_seq = pkt.header.sequence_number.wrapping_add(1);
                } else {
                    self.frag_active = false;
                    self.frag_buf.clear();
                }
            } else if idx == 0 && z_flag {
                // Final fragment of an OBU started in an earlier packet
                if self.frag_active && pkt.header.sequence_number == self.expected_seq {
                    self.frag_buf.extend_from_slice(elem);
                    self.frag_active = false;
                    let full = self.frag_buf.split().freeze();
                    self.on_obu_element(&full, ring);
                } else {
                    self.frag_active = false;
                    self.frag_buf.clear();
                }
            } else if idx == last_idx && y_flag {
                // First fragment of an OBU continuing in the next packet
                self.frag_buf.clear();
                self.frag_buf.extend_from_slice(elem);
                self.frag_active = true;
                self.expected_seq = pkt.header.sequence_number.wrapping_add(1);
            } else {
                self.on_obu_element(elem, ring);
            }
        }

        if pkt.header.marker && !self.frag_active && self.tu_has_frame {
            self.flush_tu(ring);
        }
    }

    pub fn flush_tu(&mut self, ring: &GopRingBuffer) {
        let Some(raw_ts) = self.tu_ts else {
            return;
        };
        if !self.tu_has_frame || self.tu_units.is_empty() {
            self.tu_units.clear();
            self.tu_has_frame = false;
            self.tu_is_keyframe = false;
            return;
        }

        let is_keyframe = self.tu_is_keyframe || is_av1_keyframe(&self.tu_units);
        let ts_us = self.normalizer.normalize_monotonic(raw_ts, self.clock_rate);
        let total_bytes: usize = self.tu_units.iter().map(Bytes::len).sum();
        let units: Arc<[Bytes]> = Arc::from(self.tu_units.as_slice());
        self.tu_units.clear();
        self.tu_has_frame = false;
        self.tu_is_keyframe = false;

        ring.push(Arc::new(MediaFrame {
            dts_us: ts_us,
            pts_us: ts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::Av1,
                is_keyframe,
                units,
                total_bytes,
            },
        }));
    }

    fn on_obu_element(&mut self, raw_elem: &[u8], ring: &GopRingBuffer) {
        let Some(obu) = ensure_obu_size_field(raw_elem) else {
            return;
        };
        let Some((obu_type, _, _, _)) = parse_obu_unit(&obu) else {
            return;
        };
        match obu_type {
            OBU_TEMPORAL_DELIMITER | OBU_TILE_LIST | OBU_PADDING => {}
            OBU_SEQUENCE_HEADER => {
                if self.seq_header_obu.as_ref() != Some(&obu) {
                    if let Some((av1c, norm_seq, width, height)) =
                        build_av1c_from_seq_header(&obu)
                    {
                        self.seq_header_obu = Some(norm_seq.clone());
                        ring.set_video_config(VideoCodecConfig::Av1 {
                            seq_header_obu: norm_seq,
                            raw_av1c: av1c,
                            width,
                            height,
                        });
                    }
                }
                self.tu_units.push(obu);
            }
            OBU_FRAME | OBU_FRAME_HEADER | OBU_TILE_GROUP | OBU_REDUNDANT_FRAME_HEADER => {
                self.tu_has_frame = true;
                self.tu_units.push(obu);
            }
            _ => {
                self.tu_units.push(obu);
            }
        }
    }
}

/// Outbound WebRTC video/audio RTP packetizer producing `webrtc::rtp::packet::Packet`.
pub struct WebRtcRtpPacketizer {
    video_seq: u16,
    audio_seq: u16,
}

impl WebRtcRtpPacketizer {
    pub fn new(init_video_seq: u16, init_audio_seq: u16) -> Self {
        Self {
            video_seq: init_video_seq,
            audio_seq: init_audio_seq,
        }
    }

    pub fn pack_h264(
        &mut self,
        units: &[Bytes],
        is_keyframe: bool,
        cfg: Option<&VideoCodecConfig>,
        timestamp_90k: u32,
        out: &mut SmallVec<[RtpPacket; 16]>,
    ) {
        let mut nalus: SmallVec<[Bytes; 10]> = SmallVec::new();
        if is_keyframe {
            let has_inline_sps_pps = units
                .iter()
                .any(|u| matches!(u.first().map(|b| b & 0x1F), Some(7 | 8)));
            if !has_inline_sps_pps {
                if let Some(VideoCodecConfig::H264 { sps, pps, .. }) = cfg {
                    if !sps.is_empty() {
                        nalus.push(sps.clone());
                    }
                    if !pps.is_empty() {
                        nalus.push(pps.clone());
                    }
                }
            }
        }
        for raw in units {
            let nalu = strip_annexb_prefix(raw.clone());
            if nalu.is_empty() || matches!(nalu[0] & 0x1F, 9 | 12) {
                continue;
            }
            nalus.push(nalu);
        }

        let Some(last_idx) = nalus.len().checked_sub(1) else {
            return;
        };

        for (idx, nalu) in nalus.into_iter().enumerate() {
            let is_last_nalu = idx == last_idx;
            if nalu.len() <= WEBRTC_MAX_RTP_PAYLOAD {
                let seq = self.next_video_seq();
                out.push(RtpPacket {
                    header: RtpHeader {
                        version: 2,
                        marker: is_last_nalu,
                        sequence_number: seq,
                        timestamp: timestamp_90k,
                        ..Default::default()
                    },
                    payload: nalu,
                });
            } else {
                let nal_hdr = nalu[0];
                let fu_indicator = (nal_hdr & 0xE0) | H264_FU_A;
                let nal_type = nal_hdr & 0x1F;
                let max_frag = WEBRTC_MAX_RTP_PAYLOAD - 2;
                let mut offset = 1usize;
                while offset < nalu.len() {
                    let frag_len = (nalu.len() - offset).min(max_frag);
                    let is_start = offset == 1;
                    let is_end = offset + frag_len == nalu.len();
                    let mut fu_header = nal_type;
                    if is_start {
                        fu_header |= FU_START;
                    }
                    if is_end {
                        fu_header |= FU_END;
                    }
                    let mut buf = BytesMut::with_capacity(2 + frag_len);
                    buf.put_u8(fu_indicator);
                    buf.put_u8(fu_header);
                    buf.extend_from_slice(&nalu[offset..offset + frag_len]);
                    let seq = self.next_video_seq();
                    out.push(RtpPacket {
                        header: RtpHeader {
                            version: 2,
                            marker: is_last_nalu && is_end,
                            sequence_number: seq,
                            timestamp: timestamp_90k,
                            ..Default::default()
                        },
                        payload: buf.freeze(),
                    });
                    offset += frag_len;
                }
            }
        }
    }

    pub fn pack_h265(
        &mut self,
        units: &[Bytes],
        is_keyframe: bool,
        cfg: Option<&VideoCodecConfig>,
        timestamp_90k: u32,
        out: &mut SmallVec<[RtpPacket; 16]>,
    ) {
        let mut nalus: SmallVec<[Bytes; 10]> = SmallVec::new();
        if is_keyframe {
            let has_inline_params = units
                .iter()
                .any(|u| matches!(u.first().map(|b| (b >> 1) & 0x3F), Some(32..=34)));
            if !has_inline_params {
                if let Some(VideoCodecConfig::H265 { vps, sps, pps, .. }) = cfg {
                    for p in [vps, sps, pps] {
                        if p.len() >= 2 {
                            nalus.push(p.clone());
                        }
                    }
                }
            }
        }
        for raw in units {
            let nalu = strip_annexb_prefix(raw.clone());
            if nalu.len() < 2 || matches!((nalu[0] >> 1) & 0x3F, 35 | 38) {
                continue;
            }
            nalus.push(nalu);
        }

        let Some(last_idx) = nalus.len().checked_sub(1) else {
            return;
        };

        for (idx, nalu) in nalus.into_iter().enumerate() {
            let is_last_nalu = idx == last_idx;
            if nalu.len() <= WEBRTC_MAX_RTP_PAYLOAD {
                let seq = self.next_video_seq();
                out.push(RtpPacket {
                    header: RtpHeader {
                        version: 2,
                        marker: is_last_nalu,
                        sequence_number: seq,
                        timestamp: timestamp_90k,
                        ..Default::default()
                    },
                    payload: nalu,
                });
            } else {
                let b0 = nalu[0];
                let b1 = nalu[1];
                let hdr0 = (b0 & 0x81) | (H265_FU << 1);
                let fu_type = (b0 >> 1) & 0x3F;
                let max_frag = WEBRTC_MAX_RTP_PAYLOAD - 3;
                let mut offset = 2usize;
                while offset < nalu.len() {
                    let frag_len = (nalu.len() - offset).min(max_frag);
                    let is_start = offset == 2;
                    let is_end = offset + frag_len == nalu.len();
                    let mut fu_header = fu_type;
                    if is_start {
                        fu_header |= FU_START;
                    }
                    if is_end {
                        fu_header |= FU_END;
                    }
                    let mut buf = BytesMut::with_capacity(3 + frag_len);
                    buf.put_u8(hdr0);
                    buf.put_u8(b1);
                    buf.put_u8(fu_header);
                    buf.extend_from_slice(&nalu[offset..offset + frag_len]);
                    let seq = self.next_video_seq();
                    out.push(RtpPacket {
                        header: RtpHeader {
                            version: 2,
                            marker: is_last_nalu && is_end,
                            sequence_number: seq,
                            timestamp: timestamp_90k,
                            ..Default::default()
                        },
                        payload: buf.freeze(),
                    });
                    offset += frag_len;
                }
            }
        }
    }

    pub fn pack_av1(
        &mut self,
        units: &[Bytes],
        is_keyframe: bool,
        cfg: Option<&VideoCodecConfig>,
        timestamp_90k: u32,
        out: &mut SmallVec<[RtpPacket; 16]>,
    ) {
        let mut obus: SmallVec<[Bytes; 10]> = SmallVec::new();
        if is_keyframe {
            let has_inline_seq = units
                .iter()
                .any(|u| matches!(parse_obu_unit(u), Some((OBU_SEQUENCE_HEADER, _, _, _))));
            if !has_inline_seq {
                if let Some(VideoCodecConfig::Av1 { seq_header_obu, .. }) = cfg {
                    if let Some(stripped) = strip_obu_size_field(seq_header_obu) {
                        if !stripped.is_empty() {
                            obus.push(stripped);
                        }
                    }
                }
            }
        }

        for u in units {
            let Some((obu_type, _, _, _)) = parse_obu_unit(u) else {
                continue;
            };
            if matches!(
                obu_type,
                OBU_TEMPORAL_DELIMITER | OBU_TILE_LIST | OBU_PADDING
            ) {
                continue;
            }
            if let Some(stripped) = strip_obu_size_field(u) {
                if !stripped.is_empty() {
                    obus.push(stripped);
                }
            }
        }

        let Some(last_obu_idx) = obus.len().checked_sub(1) else {
            return;
        };

        let max_single_elem = WEBRTC_MAX_RTP_PAYLOAD - 1;
        let mut agg_batch: SmallVec<[Bytes; 8]> = SmallVec::new();
        let mut n_bit_pending = is_keyframe;

        for (idx, obu) in obus.into_iter().enumerate() {
            let is_last_obu = idx == last_obu_idx;
            if obu.len() <= max_single_elem {
                if !agg_batch.is_empty()
                    && av1_agg_packet_len_with(&agg_batch, &obu) > WEBRTC_MAX_RTP_PAYLOAD
                {
                    self.flush_av1_agg_batch(
                        &mut agg_batch,
                        &mut n_bit_pending,
                        false,
                        timestamp_90k,
                        out,
                    );
                }
                agg_batch.push(obu);
                if is_last_obu {
                    self.flush_av1_agg_batch(
                        &mut agg_batch,
                        &mut n_bit_pending,
                        true,
                        timestamp_90k,
                        out,
                    );
                }
            } else {
                if !agg_batch.is_empty() {
                    self.flush_av1_agg_batch(
                        &mut agg_batch,
                        &mut n_bit_pending,
                        false,
                        timestamp_90k,
                        out,
                    );
                }
                let mut offset = 0usize;
                while offset < obu.len() {
                    let frag_len = (obu.len() - offset).min(max_single_elem);
                    let is_start = offset == 0;
                    let is_end = offset + frag_len == obu.len();
                    let mut agg_hdr = 0x10u8; // W = 1
                    if !is_start {
                        agg_hdr |= 0x80; // Z = 1
                    }
                    if !is_end {
                        agg_hdr |= 0x40; // Y = 1
                    }
                    if is_start && n_bit_pending {
                        agg_hdr |= 0x08; // N = 1 (always Z = 0 here)
                        n_bit_pending = false;
                    }
                    let mut buf = BytesMut::with_capacity(1 + frag_len);
                    buf.put_u8(agg_hdr);
                    buf.extend_from_slice(&obu[offset..offset + frag_len]);
                    let seq = self.next_video_seq();
                    out.push(RtpPacket {
                        header: RtpHeader {
                            version: 2,
                            marker: is_last_obu && is_end,
                            sequence_number: seq,
                            timestamp: timestamp_90k,
                            ..Default::default()
                        },
                        payload: buf.freeze(),
                    });
                    offset += frag_len;
                }
            }
        }
    }

    fn flush_av1_agg_batch(
        &mut self,
        batch: &mut SmallVec<[Bytes; 8]>,
        n_bit_pending: &mut bool,
        marker: bool,
        timestamp_90k: u32,
        out: &mut SmallVec<[RtpPacket; 16]>,
    ) {
        if batch.is_empty() {
            return;
        }
        let w_field = if batch.len() <= 3 {
            batch.len() as u8
        } else {
            0u8
        };
        let mut agg_hdr = w_field << 4;
        if *n_bit_pending {
            agg_hdr |= 0x08;
            *n_bit_pending = false;
        }

        let mut payload = Vec::with_capacity(WEBRTC_MAX_RTP_PAYLOAD);
        payload.push(agg_hdr);
        if w_field == 0 {
            for b in batch.iter() {
                write_uleb128(b.len(), &mut payload);
                payload.extend_from_slice(b);
            }
        } else {
            let last = batch.len() - 1;
            for b in &batch[..last] {
                write_uleb128(b.len(), &mut payload);
                payload.extend_from_slice(b);
            }
            payload.extend_from_slice(&batch[last]);
        }
        batch.clear();

        let seq = self.next_video_seq();
        out.push(RtpPacket {
            header: RtpHeader {
                version: 2,
                marker,
                sequence_number: seq,
                timestamp: timestamp_90k,
                ..Default::default()
            },
            payload: Bytes::from(payload),
        });
    }

    #[inline]
    pub fn pack_opus(&mut self, opus_data: &Bytes, timestamp_48k: u32) -> Option<RtpPacket> {
        if opus_data.is_empty() {
            return None;
        }
        let seq = self.audio_seq;
        self.audio_seq = self.audio_seq.wrapping_add(1);
        Some(RtpPacket {
            header: RtpHeader {
                version: 2,
                marker: true,
                sequence_number: seq,
                timestamp: timestamp_48k,
                ..Default::default()
            },
            payload: opus_data.clone(),
        })
    }

    #[inline]
    fn next_video_seq(&mut self) -> u16 {
        let seq = self.video_seq;
        self.video_seq = self.video_seq.wrapping_add(1);
        seq
    }
}

#[inline]
fn uleb128_len(mut val: usize) -> usize {
    let mut n = 1usize;
    while val >= 0x80 {
        val >>= 7;
        n += 1;
    }
    n
}

fn av1_agg_packet_len_with(batch: &[Bytes], candidate: &Bytes) -> usize {
    let new_len = batch.len() + 1;
    match new_len {
        1 => 1 + candidate.len(),
        2 | 3 => {
            let mut total = 1usize;
            for b in batch {
                total += uleb128_len(b.len()) + b.len();
            }
            total + candidate.len()
        }
        _ => {
            let mut total = 1usize;
            for b in batch {
                total += uleb128_len(b.len()) + b.len();
            }
            total + uleb128_len(candidate.len()) + candidate.len()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_rtp_packetize_and_depacketize_roundtrip_large_keyframe() {
        let sps = Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04,
            0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
        ]);
        let pps = Bytes::from_static(&[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);
        let mut idr = vec![0x65u8; 3200];
        idr[1] = 0x88;
        let idr_bytes = Bytes::from(idr);

        let cfg = VideoCodecConfig::H264 {
            sps: sps.clone(),
            pps: pps.clone(),
            width: 64,
            height: 64,
        };

        let mut packetizer = WebRtcRtpPacketizer::new(100, 200);
        let mut pkts: SmallVec<[RtpPacket; 16]> = SmallVec::new();
        packetizer.pack_h264(
            std::slice::from_ref(&idr_bytes),
            true,
            Some(&cfg),
            9000,
            &mut pkts,
        );
        assert!(pkts.len() >= 5); // SPS + PPS + 3 FU-A fragments
        assert!(!pkts[0].header.marker);
        assert!(pkts.last().unwrap().header.marker);

        let ring = GopRingBuffer::new(16);
        let mut depkt = H264RtpDepacketizer::new(90_000);
        for pkt in &pkts {
            depkt.push_rtp(pkt, &ring);
        }

        let snap = ring.tracks.load_full();
        assert!(matches!(
            snap.video.as_deref(),
            Some(VideoCodecConfig::H264 { width, height, .. }) if *width > 0 && *height > 0
        ));
        assert_eq!(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    fn sample_av1_seq_header_obu() -> Bytes {
        let payload: &[u8] = &[
            0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
        ];
        let mut v = vec![(OBU_SEQUENCE_HEADER << 3) | 0x02, payload.len() as u8];
        v.extend_from_slice(payload);
        Bytes::from(v)
    }

    fn build_obu_with_size(obu_type: u8, payload: &[u8]) -> Bytes {
        let mut out = Vec::with_capacity(6 + payload.len());
        out.push((obu_type << 3) | 0x02);
        write_uleb128(payload.len(), &mut out);
        out.extend_from_slice(payload);
        Bytes::from(out)
    }

    #[test]
    fn av1_rtp_multi_obu_aggregation_and_large_keyframe_fragmentation_roundtrip() {
        let seq_obu = sample_av1_seq_header_obu();
        let (av1c, norm_seq, width, height) = build_av1c_from_seq_header(&seq_obu).unwrap();
        assert_eq!((width, height), (1920, 1080));
        let cfg = VideoCodecConfig::Av1 {
            seq_header_obu: norm_seq.clone(),
            raw_av1c: av1c,
            width,
            height,
        };

        // 1. Large keyframe (> 5000 B) without inline seq header: packetizer must prepend seq_obu
        //    with N=1 on the first packet, fragment OBU_FRAME across multiple Z/Y packets, and set M=1 on last.
        let mut kf_payload = vec![0xAAu8; 5200];
        kf_payload[0] = 0x10; // show_existing_frame=0, frame_type=00 (KEY_FRAME)
        let kf_obu = build_obu_with_size(OBU_FRAME, &kf_payload);

        let mut packetizer = WebRtcRtpPacketizer::new(500, 600);
        let mut pkts: SmallVec<[RtpPacket; 16]> = SmallVec::new();
        packetizer.pack_av1(
            std::slice::from_ref(&kf_obu),
            true,
            Some(&cfg),
            9000,
            &mut pkts,
        );
        assert!(pkts.len() >= 6);
        assert_eq!(pkts[0].payload[0] & 0x08, 0x08); // N = 1 on first packet
        assert_eq!(pkts[0].payload[0] & 0x80, 0x00); // Z = 0 when N = 1
        for p in &pkts[..pkts.len() - 1] {
            assert!(!p.header.marker);
        }
        assert!(pkts.last().unwrap().header.marker);

        let ring = GopRingBuffer::new(16);
        let mut depkt = Av1RtpDepacketizer::new(90_000);
        for pkt in &pkts {
            depkt.push_rtp(pkt, &ring);
        }
        let snap = ring.tracks.load_full();
        assert!(matches!(
            snap.video.as_deref(),
            Some(VideoCodecConfig::Av1 { width: 1920, height: 1080, .. })
        ));
        assert_eq!(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed), 1);

        // 2. W = 0 aggregation (>= 4 small OBUs in a single packet) + inter-frame roundtrip.
        let meta1 = build_obu_with_size(5, &[0x01, 0x02, 0x03]);
        let meta2 = build_obu_with_size(5, &[0x04, 0x05, 0x06]);
        let fh = build_obu_with_size(OBU_FRAME_HEADER, &[0x30, 0x11, 0x22]); // INTER_FRAME
        let tg = build_obu_with_size(OBU_TILE_GROUP, &[0x77; 48]);
        let multi_units = [meta1, meta2, fh, tg];

        pkts.clear();
        packetizer.pack_av1(&multi_units, false, Some(&cfg), 12_000, &mut pkts);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].payload[0] & 0x30, 0x00); // W = 0 for 4 OBUs
        assert_eq!(pkts[0].payload[0] & 0x08, 0x00); // N = 0 on inter-frame
        assert!(pkts[0].header.marker);

        depkt.push_rtp(&pkts[0], &ring);
        assert_eq!(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed), 2);

        // 3. Mid-fragment packet loss recovery: drop middle fragment of a 3000B inter-frame ->
        //    corrupted frame must be discarded, and the next complete frame must still decode cleanly.
        let mut big_inter = vec![0x55u8; 3000];
        big_inter[0] = 0x30;
        let big_inter_obu = build_obu_with_size(OBU_FRAME, &big_inter);
        pkts.clear();
        packetizer.pack_av1(
            std::slice::from_ref(&big_inter_obu),
            false,
            Some(&cfg),
            15_000,
            &mut pkts,
        );
        assert_eq!(pkts.len(), 3);
        depkt.push_rtp(&pkts[0], &ring); // Z=0, Y=1
        // Drop pkts[1] (middle fragment)!
        depkt.push_rtp(&pkts[2], &ring); // Z=1, Y=0 with seq gap -> must drop!
        assert_eq!(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed), 2);

        // Subsequent clean frame at timestamp 18_000 succeeds:
        let small_inter = build_obu_with_size(OBU_FRAME, &[0x30, 0x99, 0x88]);
        pkts.clear();
        packetizer.pack_av1(
            std::slice::from_ref(&small_inter),
            false,
            Some(&cfg),
            18_000,
            &mut pkts,
        );
        depkt.push_rtp(&pkts[0], &ring);
        assert_eq!(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed), 3);
    }
}
