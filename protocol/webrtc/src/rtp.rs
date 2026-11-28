//! Zero-copy RTP <-> `MediaFrame` packetizers and depacketizers for WebRTC WHIP/WHEP.

use bytes::{BufMut, Bytes, BytesMut};
use smallvec::SmallVec;
use std::sync::Arc;
use webrtc::rtp::header::Header as RtpHeader;
use webrtc::rtp::packet::Packet as RtpPacket;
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
}
