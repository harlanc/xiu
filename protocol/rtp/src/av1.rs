use crate::errors::RtpError;
use crate::piece::{push_unpacked_to_ring, RtpPacket, RtpPiece, RtpSeqGen, UnpackedItem};
use bytes::{Bytes, BytesMut};
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
use xiu_codec::av1::{
    build_av1c_from_seq_header, ensure_obu_size_field, is_av1_keyframe, parse_obu_unit,
    read_uleb128, write_uleb128, OBU_FRAME, OBU_FRAME_HEADER, OBU_PADDING,
    OBU_REDUNDANT_FRAME_HEADER, OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER, OBU_TILE_GROUP,
    OBU_TILE_LIST,
};
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{FramePayload, MediaFrame, VideoCodec, VideoCodecConfig};
use xiu_core::ring::GopRingBuffer;

struct StrippedObu {
    hdr: [u8; 2],
    hdr_len: u8,
    payload: Bytes,
}

impl StrippedObu {
    fn from_obu(obu: &Bytes) -> Option<Self> {
        let (obu_type, hdr_len, payload_off, payload_len) = parse_obu_unit(obu)?;
        if matches!(
            obu_type,
            OBU_TEMPORAL_DELIMITER | OBU_TILE_LIST | OBU_PADDING
        ) || hdr_len + payload_len == 0
        {
            return None;
        }
        let mut hdr = [obu[0] & !0x83, 0];
        if hdr_len == 2 {
            hdr[1] = obu[1];
        }
        Some(Self {
            hdr,
            hdr_len: hdr_len as u8,
            payload: obu.slice(payload_off..payload_off + payload_len),
        })
    }

    #[inline]
    fn len(&self) -> usize {
        self.hdr_len as usize + self.payload.len()
    }

    #[inline]
    fn hdr_slice(&self) -> &[u8] {
        &self.hdr[..self.hdr_len as usize]
    }
}

/// RFC 9628 / AOM AV1 RTP Payload Format v1.0 `MediaFrame` -> `RtpPiece` zero-copy packetizer.
pub struct Av1RtpPacker {
    seq: RtpSeqGen,
    max_payload: usize,
}

impl Av1RtpPacker {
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
        let mut obus: SmallVec<[StrippedObu; 10]> = SmallVec::new();
        if is_keyframe
            && !units
                .iter()
                .any(|u| matches!(parse_obu_unit(u), Some((OBU_SEQUENCE_HEADER, _, _, _))))
        {
            if let Some(VideoCodecConfig::Av1 { seq_header_obu, .. }) = cfg {
                if let Some(s) = StrippedObu::from_obu(seq_header_obu) {
                    obus.push(s);
                }
            }
        }
        obus.extend(units.iter().filter_map(StrippedObu::from_obu));

        let Some(last_obu_idx) = obus.len().checked_sub(1) else {
            return;
        };
        let max_single = self.max_payload - 1;
        let mut batch: SmallVec<[StrippedObu; 8]> = SmallVec::new();
        let mut n_pending = is_keyframe;

        for (idx, obu) in obus.into_iter().enumerate() {
            let is_last = idx == last_obu_idx;
            if obu.len() <= max_single {
                if !batch.is_empty() && av1_agg_len_with(&batch, obu.len()) > self.max_payload {
                    self.flush_batch(&mut batch, &mut n_pending, false, timestamp, out);
                }
                batch.push(obu);
                if is_last {
                    self.flush_batch(&mut batch, &mut n_pending, true, timestamp, out);
                }
            } else {
                if !batch.is_empty() {
                    self.flush_batch(&mut batch, &mut n_pending, false, timestamp, out);
                }
                let hlen = obu.hdr_len as usize;
                let first_take = (max_single - hlen).min(obu.payload.len());
                let first_end = first_take == obu.payload.len();
                let first_agg = 0x10
                    | if !first_end { 0x40 } else { 0 }
                    | if std::mem::replace(&mut n_pending, false) {
                        0x08
                    } else {
                        0
                    };
                let mut prefix: SmallVec<[u8; 6]> = SmallVec::with_capacity(1 + hlen);
                prefix.push(first_agg);
                prefix.extend_from_slice(obu.hdr_slice());
                out.push(RtpPiece {
                    header: self.seq.next_header(timestamp, is_last && first_end),
                    prefix,
                    payload: obu.payload.slice(0..first_take),
                });

                let mut p_off = first_take;
                while p_off < obu.payload.len() {
                    let frag_len = (obu.payload.len() - p_off).min(max_single);
                    let is_end = p_off + frag_len == obu.payload.len();
                    let agg_hdr = 0x90 | if !is_end { 0x40 } else { 0 };
                    out.push(RtpPiece {
                        header: self.seq.next_header(timestamp, is_last && is_end),
                        prefix: smallvec![agg_hdr],
                        payload: obu.payload.slice(p_off..p_off + frag_len),
                    });
                    p_off += frag_len;
                }
            }
        }
    }

    fn flush_batch(
        &mut self,
        batch: &mut SmallVec<[StrippedObu; 8]>,
        n_pending: &mut bool,
        marker: bool,
        timestamp: u32,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        if batch.is_empty() {
            return;
        }
        let n_bit = if std::mem::replace(n_pending, false) {
            0x08
        } else {
            0
        };
        if batch.len() == 1 {
            let obu = batch.pop().unwrap();
            let mut prefix: SmallVec<[u8; 6]> = SmallVec::with_capacity(1 + obu.hdr_len as usize);
            prefix.push(0x10 | n_bit);
            prefix.extend_from_slice(obu.hdr_slice());
            out.push(RtpPiece {
                header: self.seq.next_header(timestamp, marker),
                prefix,
                payload: obu.payload,
            });
            return;
        }
        let w_field = if batch.len() <= 3 {
            batch.len() as u8
        } else {
            0
        };
        let mut payload = Vec::with_capacity(self.max_payload);
        payload.push((w_field << 4) | n_bit);
        let last = batch.len() - 1;
        for (i, b) in batch.iter().enumerate() {
            if w_field == 0 || i < last {
                write_uleb128(b.len(), &mut payload);
            }
            payload.extend_from_slice(b.hdr_slice());
            payload.extend_from_slice(&b.payload);
        }
        batch.clear();
        out.push(RtpPiece {
            header: self.seq.next_header(timestamp, marker),
            prefix: SmallVec::new(),
            payload: Bytes::from(payload),
        });
    }
}

fn av1_agg_len_with(batch: &[StrippedObu], candidate_len: usize) -> usize {
    let uleb_len = |mut v: usize| {
        let mut n = 1;
        while v >= 0x80 {
            v >>= 7;
            n += 1;
        }
        n
    };
    let mut total = 1usize;
    for b in batch {
        total += uleb_len(b.len()) + b.len();
    }
    if batch.len() + 1 > 3 {
        total + uleb_len(candidate_len) + candidate_len
    } else {
        total + candidate_len
    }
}

/// RFC 9628 / AOM AV1 RTP Payload Format v1.0 `RtpPacket` -> `MediaFrame` depacketizer.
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

    pub fn seed_seq_header(&mut self, seq_header_obu: Bytes) -> Option<VideoCodecConfig> {
        let (av1c, norm_seq, width, height) = build_av1c_from_seq_header(&seq_header_obu)?;
        self.seq_header_obu = Some(norm_seq.clone());
        Some(VideoCodecConfig::Av1 {
            seq_header_obu: norm_seq,
            raw_av1c: av1c,
            width,
            height,
        })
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
        if self.tu_ts != Some(pkt.header.timestamp) {
            if self.tu_ts.is_some() {
                self.frag_active = false;
                self.frag_buf.clear();
                self.flush_tu(out);
            }
            self.tu_ts = Some(pkt.header.timestamp);
        }
        let payload = &pkt.payload;
        if payload.len() < 2 {
            return Ok(());
        }
        let agg = payload[0];
        let (z_flag, y_flag) = ((agg & 0x80) != 0, (agg & 0x40) != 0);
        let w_count = ((agg >> 4) & 0x03) as usize;
        if (agg & 0x08) != 0 && !z_flag {
            self.tu_is_keyframe = true;
        }

        let mut elements: SmallVec<[&[u8]; 8]> = SmallVec::new();
        let mut off = 1usize;
        while off < payload.len() {
            if w_count > 0 && elements.len() + 1 == w_count {
                elements.push(&payload[off..]);
                break;
            }
            let Some((elem_len, leb_len)) = read_uleb128(&payload[off..]) else {
                self.frag_active = false;
                self.frag_buf.clear();
                return Err(RtpError::Malformed("invalid av1 uleb128 element length"));
            };
            off += leb_len;
            if off + elem_len > payload.len() {
                self.frag_active = false;
                self.frag_buf.clear();
                return Err(RtpError::Malformed("truncated av1 obu element"));
            }
            if elem_len > 0 {
                elements.push(&payload[off..off + elem_len]);
            }
            off += elem_len;
        }
        if elements.is_empty() {
            return Ok(());
        }
        if !z_flag && self.frag_active {
            self.frag_active = false;
            self.frag_buf.clear();
        }

        let last_idx = elements.len() - 1;
        let seq = pkt.header.sequence_number;
        for (idx, elem) in elements.into_iter().enumerate() {
            if last_idx == 0 && z_flag && y_flag {
                if self.frag_active && seq == self.expected_seq {
                    self.frag_buf.extend_from_slice(elem);
                    self.expected_seq = seq.wrapping_add(1);
                } else {
                    self.frag_active = false;
                    self.frag_buf.clear();
                }
            } else if idx == 0 && z_flag {
                if self.frag_active && seq == self.expected_seq {
                    self.frag_buf.extend_from_slice(elem);
                    self.frag_active = false;
                    let full = self.frag_buf.split().freeze();
                    self.on_obu_element(&full, out);
                } else {
                    self.frag_active = false;
                    self.frag_buf.clear();
                }
            } else if idx == last_idx && y_flag {
                self.frag_buf.clear();
                self.frag_buf.extend_from_slice(elem);
                self.frag_active = true;
                self.expected_seq = seq.wrapping_add(1);
            } else {
                self.on_obu_element(elem, out);
            }
        }
        if pkt.header.marker && !self.frag_active && self.tu_has_frame {
            self.flush_tu(out);
        }
        Ok(())
    }

    pub fn flush_tu(&mut self, out: &mut SmallVec<[UnpackedItem; 4]>) {
        let Some(raw_ts) = self.tu_ts else { return };
        if !self.tu_has_frame || self.tu_units.is_empty() {
            self.tu_units.clear();
            self.tu_has_frame = false;
            self.tu_is_keyframe = false;
            return;
        }
        let is_keyframe =
            std::mem::replace(&mut self.tu_is_keyframe, false) || is_av1_keyframe(&self.tu_units);
        let ts_us = self.normalizer.normalize_monotonic(raw_ts, self.clock_rate);
        let total_bytes: usize = self.tu_units.iter().map(Bytes::len).sum();
        let units: Arc<[Bytes]> = Arc::from(self.tu_units.as_slice());
        self.tu_units.clear();
        self.tu_has_frame = false;
        out.push(UnpackedItem::Frame(MediaFrame {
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

    fn on_obu_element(&mut self, raw_elem: &[u8], out: &mut SmallVec<[UnpackedItem; 4]>) {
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
                    if let Some((av1c, norm_seq, width, height)) = build_av1c_from_seq_header(&obu)
                    {
                        self.seq_header_obu = Some(norm_seq.clone());
                        out.push(UnpackedItem::VideoConfig(VideoCodecConfig::Av1 {
                            seq_header_obu: norm_seq,
                            raw_av1c: av1c,
                            width,
                            height,
                        }));
                    }
                }
                self.tu_units.push(obu);
            }
            OBU_FRAME | OBU_FRAME_HEADER | OBU_TILE_GROUP | OBU_REDUNDANT_FRAME_HEADER => {
                self.tu_has_frame = true;
                self.tu_units.push(obu);
            }
            _ => self.tu_units.push(obu),
        }
    }
}
