//! Pure-Rust AOM AV1 OBU splitter, `OBU_SEQUENCE_HEADER` bitstream parser,
//! ISO/IEC 14496-15 / AOM `AV1CodecConfigurationRecord` (`av1C`) helpers, and RFC 6381 `CODECS` formatter.

use bytes::Bytes;
use smallvec::SmallVec;

use crate::h264::RbspBitReader;

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_METADATA: u8 = 5;
pub const OBU_FRAME: u8 = 6;
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
pub const OBU_TILE_LIST: u8 = 8;
pub const OBU_PADDING: u8 = 15;

const DEFAULT_AV1_RFC6381: &str = "av01.0.04M.08";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av1SequenceInfo {
    pub seq_profile: u8,
    pub seq_level_idx_0: u8,
    pub seq_tier_0: u8,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub monochrome: bool,
    pub chroma_subsampling_x: u8,
    pub chroma_subsampling_y: u8,
    pub chroma_sample_position: u8,
    pub initial_presentation_delay_present: bool,
    pub initial_presentation_delay_minus_one: u8,
    pub reduced_still_picture_header: bool,
    pub width: u32,
    pub height: u32,
}

impl Av1SequenceInfo {
    #[inline]
    pub fn bit_depth(&self) -> u8 {
        if self.seq_profile == 2 && self.high_bitdepth {
            if self.twelve_bit {
                12
            } else {
                10
            }
        } else if self.high_bitdepth {
            10
        } else {
            8
        }
    }
}

/// Reads an AOM AV1 `leb128()` unsigned integer (up to 8 bytes, value `<= u32::MAX`).
/// Returns `(value, bytes_consumed)`.
pub fn read_uleb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            if value > u64::from(u32::MAX) {
                return None;
            }
            return Some((value as usize, i + 1));
        }
    }
    None
}

/// Encodes `val` in minimal AOM AV1 `leb128()` format.
pub fn write_uleb128(mut val: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

/// Parses the header of the first OBU in `data`, returning `(obu_type, hdr_len, payload_offset, payload_len)`.
pub fn parse_obu_unit(data: &[u8]) -> Option<(u8, usize, usize, usize)> {
    if data.is_empty() {
        return None;
    }
    let b0 = data[0];
    if (b0 & 0x80) != 0 {
        return None;
    }
    let obu_type = (b0 >> 3) & 0x0F;
    let has_ext = (b0 & 0x04) != 0;
    let has_size = (b0 & 0x02) != 0;
    let hdr_len = 1 + usize::from(has_ext);
    if data.len() < hdr_len {
        return None;
    }
    if has_size {
        let (sz, leb_len) = read_uleb128(&data[hdr_len..])?;
        let payload_off = hdr_len + leb_len;
        if payload_off.checked_add(sz)? > data.len() {
            return None;
        }
        Some((obu_type, hdr_len, payload_off, sz))
    } else {
        let payload_off = hdr_len;
        let sz = data.len() - hdr_len;
        Some((obu_type, hdr_len, payload_off, sz))
    }
}

/// Splits an AV1 bitstream chunk into canonical Low-Overhead OBUs (`obu_has_size_field = 1`),
/// stripping `OBU_TEMPORAL_DELIMITER (2)` and `OBU_PADDING (15)`.
/// Uses zero-copy `Bytes::slice` whenever input OBUs already carry `obu_has_size_field = 1`.
pub fn split_av1_obus(data: &Bytes) -> SmallVec<[Bytes; 8]> {
    let mut out = SmallVec::new();
    let mut off = 0usize;
    while off < data.len() {
        let slice = &data[off..];
        let Some((obu_type, _hdr_len, payload_off, payload_len)) = parse_obu_unit(slice) else {
            break;
        };
        let total_consumed = payload_off + payload_len;
        let has_size = (slice[0] & 0x02) != 0;

        if !matches!(obu_type, OBU_TEMPORAL_DELIMITER | OBU_PADDING) {
            if has_size {
                out.push(data.slice(off..off + total_consumed));
            } else if let Some(normalized) = ensure_obu_size_field(&slice[..total_consumed]) {
                out.push(normalized);
            }
        }
        off += total_consumed;
        if !has_size {
            break;
        }
    }
    out
}

/// Converts an RTP OBU element (with `obu_has_size_field == 0` or `1`) into a canonical
/// Low-Overhead OBU (`obu_has_size_field = 1` + `ULEB128` payload size).
pub fn ensure_obu_size_field(raw_obu: &[u8]) -> Option<Bytes> {
    let (_obu_type, hdr_len, payload_off, payload_len) = parse_obu_unit(raw_obu)?;
    if (raw_obu[0] & 0x02) != 0 && payload_off + payload_len == raw_obu.len() {
        return Some(Bytes::copy_from_slice(raw_obu));
    }
    let payload = &raw_obu[payload_off..payload_off + payload_len];
    let mut buf = Vec::with_capacity(hdr_len + 5 + payload.len());
    buf.push((raw_obu[0] | 0x02) & 0x7E);
    if hdr_len == 2 {
        buf.push(raw_obu[1]);
    }
    write_uleb128(payload.len(), &mut buf);
    buf.extend_from_slice(payload);
    Some(Bytes::from(buf))
}

/// Strips `obu_size` and clears `obu_has_size_field = 0` per AOM AV1 RTP Payload Format §4.2.
pub fn strip_obu_size_field(obu: &Bytes) -> Option<Bytes> {
    let (_obu_type, hdr_len, payload_off, payload_len) = parse_obu_unit(obu)?;
    if (obu[0] & 0x02) == 0 && payload_off == hdr_len && payload_off + payload_len == obu.len() {
        return Some(obu.clone());
    }
    let payload = &obu[payload_off..payload_off + payload_len];
    let mut buf = Vec::with_capacity(hdr_len + payload.len());
    buf.push(obu[0] & !0x83);
    if hdr_len == 2 {
        buf.push(obu[1]);
    }
    buf.extend_from_slice(payload);
    Some(Bytes::from(buf))
}

/// Packs canonical Low-Overhead OBUs for ISO BMFF (`fMP4` `mdat`), stripping
/// `OBU_TEMPORAL_DELIMITER (2)`, `OBU_REDUNDANT_FRAME_HEADER (7)`, and `OBU_PADDING (15)` per AV1-ISOBMFF §2.4.
pub fn pack_av1_isobmff_sample(units: &[Bytes]) -> Option<Bytes> {
    let mut total_len = 0usize;
    let mut filtered: SmallVec<[Bytes; 8]> = SmallVec::new();
    for u in units {
        let Some((obu_type, _, _, _)) = parse_obu_unit(u) else {
            continue;
        };
        if matches!(
            obu_type,
            OBU_TEMPORAL_DELIMITER | OBU_REDUNDANT_FRAME_HEADER | OBU_PADDING
        ) {
            continue;
        }
        let normalized = if (u[0] & 0x02) != 0 {
            u.clone()
        } else {
            ensure_obu_size_field(u)?
        };
        total_len += normalized.len();
        filtered.push(normalized);
    }
    if filtered.is_empty() {
        return None;
    }
    if filtered.len() == 1 {
        return Some(filtered.pop().unwrap());
    }
    let mut out = Vec::with_capacity(total_len);
    for chunk in filtered {
        out.extend_from_slice(&chunk);
    }
    Some(Bytes::from(out))
}

fn read_uvlc(r: &mut RbspBitReader<'_>) -> Option<u32> {
    let mut lz = 0u8;
    while r.read_bit()? == 0 {
        lz += 1;
        if lz >= 32 {
            return Some(u32::MAX);
        }
    }
    if lz == 0 {
        Some(0)
    } else {
        let val = r.read_bits(lz)?;
        Some(((1u32 << lz) - 1).saturating_add(val))
    }
}

/// Parses an `OBU_SEQUENCE_HEADER` (either full OBU with header or raw OBU payload if `is_full_obu` is detected).
pub fn parse_sequence_header_obu(obu: &[u8]) -> Option<Av1SequenceInfo> {
    let payload = if let Some((OBU_SEQUENCE_HEADER, _, payload_off, payload_len)) = parse_obu_unit(obu)
    {
        &obu[payload_off..payload_off + payload_len]
    } else {
        return None;
    };
    parse_sequence_header_payload(payload)
}

pub fn parse_sequence_header_payload(payload: &[u8]) -> Option<Av1SequenceInfo> {
    let mut r = RbspBitReader::new(payload);
    let seq_profile = r.read_bits(3)? as u8;
    if seq_profile > 2 {
        return None;
    }
    let _still_picture = r.read_bit()?;
    let reduced_still_picture_header = r.read_bit()? == 1;

    let mut seq_level_idx_0 = 0u8;
    let mut seq_tier_0 = 0u8;
    let mut initial_presentation_delay_present = false;
    let mut initial_presentation_delay_minus_one = 0u8;

    if reduced_still_picture_header {
        seq_level_idx_0 = r.read_bits(5)? as u8;
    } else {
        let timing_info_present = r.read_bit()? == 1;
        let mut decoder_model_info_present = false;
        let mut buffer_delay_length_minus_1 = 0u8;

        if timing_info_present {
            r.skip_bits(64)?; // num_units_in_display_tick (32) + time_scale (32)
            if r.read_bit()? == 1 {
                let _ = read_uvlc(&mut r)?; // num_ticks_per_picture_minus_1
            }
            decoder_model_info_present = r.read_bit()? == 1;
            if decoder_model_info_present {
                buffer_delay_length_minus_1 = r.read_bits(5)? as u8;
                r.skip_bits(32 + 5 + 5)?; // num_units_in_decoding_tick + removal_len + pres_len
            }
        }

        let initial_display_delay_present = r.read_bit()? == 1;
        let operating_points_cnt_minus_1 = r.read_bits(5)? as usize;

        for op in 0..=operating_points_cnt_minus_1 {
            r.skip_bits(12)?; // operating_point_idc
            let level = r.read_bits(5)? as u8;
            let tier = if level > 7 { r.read_bit()? } else { 0 };
            if decoder_model_info_present && r.read_bit()? == 1 {
                let n = usize::from(buffer_delay_length_minus_1) + 1;
                r.skip_bits(n * 2 + 1)?; // decoder_buffer_delay + encoder_buffer_delay + low_delay_mode_flag
            }
            if initial_display_delay_present && r.read_bit()? == 1 {
                let idd = r.read_bits(4)? as u8;
                if op == 0 {
                    initial_presentation_delay_present = true;
                    initial_presentation_delay_minus_one = idd;
                }
            }
            if op == 0 {
                seq_level_idx_0 = level;
                seq_tier_0 = tier;
            }
        }
    }

    let fw_bits = (r.read_bits(4)? + 1) as u8;
    let fh_bits = (r.read_bits(4)? + 1) as u8;
    let width = r.read_bits(fw_bits)? + 1;
    let height = r.read_bits(fh_bits)? + 1;

    // Best-effort parse of trailing sequence flags + `color_config()` (§5.5.2); fall back to 8-bit 4:2:0 if truncated.
    let (high_bitdepth, twelve_bit, monochrome, sub_x, sub_y, chroma_pos) =
        parse_trailing_color_config(&mut r, seq_profile, reduced_still_picture_header).unwrap_or((
            false,
            false,
            false,
            if seq_profile == 1 { 0 } else { 1 },
            if seq_profile == 1 { 0 } else { 1 },
            0,
        ));

    Some(Av1SequenceInfo {
        seq_profile,
        seq_level_idx_0,
        seq_tier_0,
        high_bitdepth,
        twelve_bit,
        monochrome,
        chroma_subsampling_x: sub_x,
        chroma_subsampling_y: sub_y,
        chroma_sample_position: chroma_pos,
        initial_presentation_delay_present,
        initial_presentation_delay_minus_one,
        reduced_still_picture_header,
        width,
        height,
    })
}

fn parse_trailing_color_config(
    r: &mut RbspBitReader<'_>,
    seq_profile: u8,
    reduced_still_picture_header: bool,
) -> Option<(bool, bool, bool, u8, u8, u8)> {
    let frame_id_numbers_present = if reduced_still_picture_header {
        false
    } else {
        r.read_bit()? == 1
    };
    if frame_id_numbers_present {
        r.skip_bits(7)?; // delta_frame_id_length_minus_2 (4) + additional_frame_id_length_minus_1 (3)
    }
    r.skip_bits(3)?; // use_128x128_superblock + enable_filter_intra + enable_intra_edge_filter

    if !reduced_still_picture_header {
        r.skip_bits(4)?; // interintra + masked + warped + dual_filter
        let enable_order_hint = r.read_bit()? == 1;
        if enable_order_hint {
            r.skip_bits(2)?; // enable_jnt_comp + enable_ref_frame_mvs
        }
        let seq_force_screen_content_tools = if r.read_bit()? == 1 {
            2
        } else {
            r.read_bit()?
        };
        if seq_force_screen_content_tools > 0 && r.read_bit()? == 0 {
            let _ = r.read_bit()?; // seq_force_integer_mv
        }
        if enable_order_hint {
            r.skip_bits(3)?; // order_hint_bits_minus_1
        }
    }
    r.skip_bits(3)?; // enable_superres + enable_cdef + enable_restoration

    // color_config() (§5.5.2)
    let high_bitdepth = r.read_bit()? == 1;
    let twelve_bit = if seq_profile == 2 && high_bitdepth {
        r.read_bit()? == 1
    } else {
        false
    };
    let bit_depth = if seq_profile == 2 && high_bitdepth {
        if twelve_bit {
            12
        } else {
            10
        }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    let monochrome = if seq_profile == 1 {
        false
    } else {
        r.read_bit()? == 1
    };

    let (cp, tc, mc) = if r.read_bit()? == 1 {
        (
            r.read_bits(8)? as u8,
            r.read_bits(8)? as u8,
            r.read_bits(8)? as u8,
        )
    } else {
        (2, 2, 2)
    };

    if monochrome {
        let _color_range = r.read_bit()?;
        return Some((high_bitdepth, twelve_bit, true, 1, 1, 0));
    }
    if cp == 1 && tc == 13 && mc == 0 {
        return Some((high_bitdepth, twelve_bit, false, 0, 0, 0));
    }

    let _color_range = r.read_bit()?;
    let (sub_x, sub_y) = match seq_profile {
        0 => (1, 1),
        1 => (0, 0),
        _ => {
            if bit_depth == 12 {
                let sx = r.read_bit()?;
                let sy = if sx == 1 { r.read_bit()? } else { 0 };
                (sx, sy)
            } else {
                (1, 0)
            }
        }
    };
    let chroma_pos = if sub_x == 1 && sub_y == 1 {
        r.read_bits(2)? as u8
    } else {
        0
    };
    Some((high_bitdepth, twelve_bit, false, sub_x, sub_y, chroma_pos))
}

/// Checks whether a Temporal Unit (`obus`) represents an AV1 keyframe (`KEY_FRAME`).
pub fn is_av1_keyframe(obus: &[Bytes]) -> bool {
    let mut reduced_still = false;
    for obu in obus {
        let Some((obu_type, _, payload_off, payload_len)) = parse_obu_unit(obu) else {
            continue;
        };
        let payload = &obu[payload_off..payload_off + payload_len];
        match obu_type {
            OBU_SEQUENCE_HEADER => {
                if payload.first().is_some_and(|b| (b & 0x08) != 0) {
                    reduced_still = true;
                }
            }
            OBU_FRAME | OBU_FRAME_HEADER => {
                if reduced_still {
                    return true;
                }
                if let Some(&b0) = payload.first() {
                    let show_existing_frame = (b0 >> 7) & 1;
                    let frame_type = (b0 >> 5) & 0x03;
                    return show_existing_frame == 0 && frame_type == 0;
                }
            }
            _ => {}
        }
    }
    false
}

/// Parses an `AV1CodecConfigurationRecord` (`av1C`) into `(seq_header_obu, raw_av1c, width, height)`.
pub fn parse_av1c(body: &Bytes) -> Option<(Bytes, Bytes, u32, u32)> {
    if body.len() < 4 || (body[0] & 0x80) == 0 || (body[0] & 0x7F) != 1 {
        return None;
    }
    let config_obus = body.slice(4..);
    let obus = split_av1_obus(&config_obus);
    let mut seq_obu = Bytes::new();
    let mut dims = (0u32, 0u32);
    for u in obus {
        if let Some((OBU_SEQUENCE_HEADER, _, _, _)) = parse_obu_unit(&u) {
            if let Some(info) = parse_sequence_header_obu(&u) {
                dims = (info.width, info.height);
            }
            seq_obu = u;
            break;
        }
    }
    Some((seq_obu, body.clone(), dims.0, dims.1))
}

/// Builds an `AV1CodecConfigurationRecord` (`av1C`) from a single `OBU_SEQUENCE_HEADER` OBU,
/// returning `(raw_av1c, seq_header_obu_with_size, width, height)`.
pub fn build_av1c_from_seq_header(seq_header_obu: &[u8]) -> Option<(Bytes, Bytes, u32, u32)> {
    let normalized_seq = ensure_obu_size_field(seq_header_obu)?;
    let info = parse_sequence_header_obu(&normalized_seq)?;
    let mut av1c = Vec::with_capacity(4 + normalized_seq.len());
    av1c.push(0x81); // marker = 1, version = 1
    av1c.push(((info.seq_profile & 0x07) << 5) | (info.seq_level_idx_0 & 0x1F));
    av1c.push(
        ((info.seq_tier_0 & 1) << 7)
            | (u8::from(info.high_bitdepth) << 6)
            | (u8::from(info.twelve_bit) << 5)
            | (u8::from(info.monochrome) << 4)
            | ((info.chroma_subsampling_x & 1) << 3)
            | ((info.chroma_subsampling_y & 1) << 2)
            | (info.chroma_sample_position & 0x03),
    );
    let delay_byte = if info.initial_presentation_delay_present {
        0x10 | (info.initial_presentation_delay_minus_one & 0x0F)
    } else {
        0x00
    };
    av1c.push(delay_byte);
    av1c.extend_from_slice(&normalized_seq);
    Some((Bytes::from(av1c), normalized_seq, info.width, info.height))
}

/// Formats an AOM / RFC 6381 `av01.P.LLT.DD` `CODECS` identifier from a raw `av1C` record.
pub fn rfc6381_codec(av1c: &[u8]) -> String {
    if av1c.len() < 4 || (av1c[0] & 0x80) == 0 {
        return DEFAULT_AV1_RFC6381.to_owned();
    }
    let profile = (av1c[1] >> 5) & 0x07;
    let level = av1c[1] & 0x1F;
    let tier = if ((av1c[2] >> 7) & 1) == 0 { 'M' } else { 'H' };
    let high_bd = ((av1c[2] >> 6) & 1) != 0;
    let twelve = ((av1c[2] >> 5) & 1) != 0;
    let bit_depth = if profile == 2 && high_bd && twelve {
        12
    } else if high_bd {
        10
    } else {
        8
    };
    format!("av01.{profile}.{level:02}{tier}.{bit_depth:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthesizes a valid Main Profile (0), Level 4.0 (8), Main Tier (0), 1920x1080 8-bit 4:2:0
    /// `OBU_SEQUENCE_HEADER` in Low-Overhead format (`obu_has_size_field = 1`).
    fn sample_1080p_seq_header_obu() -> Bytes {
        // Payload bits:
        // seq_profile=000, still=0, reduced=0, timing=0, idd=0, op_cnt_m1=00000 -> 12 bits: 0x00, 0x0_
        // op_idc[0]=000000000000 (12), seq_level[0]=01000 (8 = Level 4.0), seq_tier[0]=0 (since 8 > 7) -> 18 bits
        // fw_bits_m1=1010 (10 -> 11 bits), fh_bits_m1=1010 (10 -> 11 bits) -> 8 bits
        // max_w_m1=1919 (11101111111, 11 bits), max_h_m1=1079 (10000110111, 11 bits) -> 22 bits
        // frame_id_present=0, sb128=1, filter_intra=1, intra_edge=1,
        // interintra=0, masked=0, warped=0, dual=0, order_hint=0,
        // choose_screen=1, superres=0, cdef=1, restoration=0,
        // high_bd=0, mono=0, color_desc=0, color_range=0, chroma_pos=00, trailing=1000
        let payload: &[u8] = &[
            0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
        ];
        let mut obu = vec![(OBU_SEQUENCE_HEADER << 3) | 0x02, payload.len() as u8];
        obu.extend_from_slice(payload);
        Bytes::from(obu)
    }

    #[test]
    fn uleb128_roundtrip_and_bounds() {
        for val in [0usize, 1, 127, 128, 16_384, 1_048_575, u32::MAX as usize] {
            let mut buf = Vec::new();
            write_uleb128(val, &mut buf);
            assert_eq!(read_uleb128(&buf), Some((val, buf.len())));
        }
        // Unterminated / >8 byte LEB128 returns None without panicking
        assert_eq!(read_uleb128(&[0x80; 9]), None);
    }

    #[test]
    fn av1_seq_header_av1c_and_rfc6381_roundtrip() {
        let seq_obu = sample_1080p_seq_header_obu();
        let info = parse_sequence_header_obu(&seq_obu).expect("valid 1080p seq header");
        assert_eq!(info.seq_profile, 0);
        assert_eq!(info.seq_level_idx_0, 8);
        assert_eq!(info.seq_tier_0, 0);
        assert_eq!(info.bit_depth(), 8);
        assert_eq!((info.width, info.height), (1920, 1080));

        let (av1c, norm_seq, w, h) = build_av1c_from_seq_header(&seq_obu).unwrap();
        assert_eq!((w, h), (1920, 1080));
        assert_eq!(norm_seq, seq_obu);
        assert_eq!(&av1c[..4], &[0x81, 0x08, 0x0C, 0x00]);
        assert_eq!(rfc6381_codec(&av1c), "av01.0.08M.08");

        let (parsed_seq, raw_av1c, pw, ph) = parse_av1c(&av1c).unwrap();
        assert_eq!(parsed_seq, seq_obu);
        assert_eq!(raw_av1c, av1c);
        assert_eq!((pw, ph), (1920, 1080));
    }

    #[test]
    fn split_strip_and_isobmff_pack_obus_preserve_zero_copy_and_keyframe() {
        let td = [OBU_TEMPORAL_DELIMITER << 3 | 0x02, 0x00];
        let seq = sample_1080p_seq_header_obu();
        // OBU_FRAME (6): show_existing_frame=0, frame_type=00 (KEY_FRAME) -> first payload byte 0x10
        let kf_frame = [OBU_FRAME << 3 | 0x02, 0x03, 0x10, 0xAA, 0xBB];
        // OBU_FRAME (6): show_existing_frame=0, frame_type=01 (INTER_FRAME) -> first payload byte 0x30
        let inter_frame = [OBU_FRAME << 3 | 0x02, 0x02, 0x30, 0xCC];

        let mut tu = Vec::new();
        tu.extend_from_slice(&td);
        tu.extend_from_slice(&seq);
        tu.extend_from_slice(&kf_frame);
        let tu_bytes = Bytes::from(tu);

        let units = split_av1_obus(&tu_bytes);
        assert_eq!(units.len(), 2); // TD stripped!
        assert!(is_av1_keyframe(&units));

        let stripped = strip_obu_size_field(&units[1]).unwrap();
        assert_eq!(stripped.as_ref(), &[OBU_FRAME << 3, 0x10, 0xAA, 0xBB]);
        let restored = ensure_obu_size_field(&stripped).unwrap();
        assert_eq!(restored, units[1]);

        let inter_units = split_av1_obus(&Bytes::copy_from_slice(&inter_frame));
        assert!(!is_av1_keyframe(&inter_units));

        let mdat = pack_av1_isobmff_sample(&units).unwrap();
        assert_eq!(mdat.len(), seq.len() + kf_frame.len());
    }
}
