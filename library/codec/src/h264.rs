//! Pure-Rust ITU-T H.264 SPS RBSP parser and ISO/IEC 14496-15 AVCC codec configuration helpers.

use bytes::Bytes;

pub(crate) fn unescape_rbsp(nalu_payload: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(nalu_payload.len());
    let mut zeros = 0usize;
    for &b in nalu_payload {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    rbsp
}

pub(crate) struct RbspBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> RbspBitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub(crate) fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Some((self.data[byte_idx] >> shift) & 1)
    }

    pub(crate) fn read_bits(&mut self, count: u8) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Some(val)
    }

    pub(crate) fn skip_bits(&mut self, count: usize) -> Option<()> {
        let end = self.bit_pos.checked_add(count)?;
        if end > self.data.len().checked_mul(8)? {
            return None;
        }
        self.bit_pos = end;
        Some(())
    }

    pub(crate) fn read_ue(&mut self) -> Option<u32> {
        let mut lz = 0u8;
        while self.read_bit()? == 0 {
            lz += 1;
            if lz > 31 {
                return None;
            }
        }
        if lz == 0 {
            Some(0)
        } else {
            Some(((1u32 << lz) - 1).checked_add(self.read_bits(lz)?)?)
        }
    }

    pub(crate) fn read_se(&mut self) -> Option<i32> {
        let v = self.read_ue()?;
        let mag = (v.saturating_add(1) >> 1) as i32;
        Some(if (v & 1) != 0 { mag } else { -mag })
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let delta = self.read_se()?;
                next_scale = (last_scale + delta + 256).rem_euclid(256);
            }
            last_scale = if next_scale == 0 {
                last_scale
            } else {
                next_scale
            };
        }
        Some(())
    }
}

pub(crate) fn strip_annexb_prefix(nalu: &[u8]) -> &[u8] {
    if let Some(rest) = nalu.strip_prefix(&[0, 0, 0, 1]) {
        rest
    } else if let Some(rest) = nalu.strip_prefix(&[0, 0, 1]) {
        rest
    } else {
        nalu
    }
}

/// Panic-free H.264 SPS dimension parser (accepts raw NALU with or without Annex-B start code).
/// Unescapes RBSP `00 00 03` emulation-prevention bytes, skips scaling lists, and handles cropping.
pub fn parse_sps_dimensions(sps: &[u8]) -> (u32, u32) {
    parse_sps_dimensions_inner(sps).unwrap_or((0, 0))
}

fn parse_sps_dimensions_inner(sps: &[u8]) -> Option<(u32, u32)> {
    let sps = strip_annexb_prefix(sps);
    if sps.len() < 4 || (sps[0] & 0x1F) != 7 {
        return None;
    }

    let rbsp = unescape_rbsp(&sps[1..]);

    let mut r = RbspBitReader::new(&rbsp);
    let profile_idc = r.read_bits(8)? as u8;
    let _constraint = r.read_bits(8)?;
    let _level_idc = r.read_bits(8)?;
    let _sps_id = r.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u8;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = r.read_bit()?;
        }
        let _bit_depth_luma = r.read_ue()?;
        let _bit_depth_chroma = r.read_ue()?;
        let _qpprime = r.read_bit()?;
        if r.read_bit()? == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.read_bit()? == 1 {
                    r.skip_scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num = r.read_ue()?;
    match r.read_ue()? {
        0 => {
            let _ = r.read_ue()?;
        }
        1 => {
            let _ = r.read_bit()?;
            let _ = r.read_se()?;
            let _ = r.read_se()?;
            let n = r.read_ue()?.min(256);
            for _ in 0..n {
                let _ = r.read_se()?;
            }
        }
        _ => {}
    }

    let _max_num_ref = r.read_ue()?;
    let _gaps = r.read_bit()?;
    let pic_width_in_mbs_minus1 = r.read_ue()?;
    let pic_height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only_flag = r.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _ = r.read_bit()?;
    }
    let _direct_8x8 = r.read_bit()?;
    let (crop_l, crop_r, crop_t, crop_b) = if r.read_bit()? == 1 {
        (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let chroma_array_type = if separate_colour_plane_flag == 0 {
        chroma_format_idc
    } else {
        0
    };
    let (sub_w, sub_h) = match chroma_array_type {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_unit_x = if chroma_array_type == 0 { 1 } else { sub_w };
    let crop_unit_y =
        (if chroma_array_type == 0 { 1 } else { sub_h }) * (2 - u32::from(frame_mbs_only_flag));

    let width = (pic_width_in_mbs_minus1 + 1)
        .checked_mul(16)?
        .checked_sub(crop_l.checked_add(crop_r)?.checked_mul(crop_unit_x)?)?;
    let height = (2 - u32::from(frame_mbs_only_flag))
        .checked_mul(pic_height_in_map_units_minus1 + 1)?
        .checked_mul(16)?
        .checked_sub(crop_t.checked_add(crop_b)?.checked_mul(crop_unit_y)?)?;

    Some((width, height))
}

/// Zero-copy parse of an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` into `(nalu_len_size, sps, pps, width, height)`.
pub fn parse_avcc(body: &Bytes) -> Option<(usize, Bytes, Bytes, u32, u32)> {
    if body.len() < 7 {
        return None;
    }
    let len_size = ((body[4] & 0x03) + 1) as usize;
    let num_sps = (body[5] & 0x1F) as usize;
    let mut off = 6;
    let mut first_sps = Bytes::new();
    for i in 0..num_sps {
        if off + 2 > body.len() {
            return None;
        }
        let sps_len = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
        off += 2;
        if off + sps_len > body.len() {
            return None;
        }
        if i == 0 {
            first_sps = body.slice(off..off + sps_len);
        }
        off += sps_len;
    }
    if off >= body.len() || first_sps.is_empty() {
        return None;
    }
    let num_pps = body[off] as usize;
    off += 1;
    let mut first_pps = Bytes::new();
    for i in 0..num_pps {
        if off + 2 > body.len() {
            return None;
        }
        let pps_len = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
        off += 2;
        if off + pps_len > body.len() {
            return None;
        }
        if i == 0 {
            first_pps = body.slice(off..off + pps_len);
        }
        off += pps_len;
    }
    if first_pps.is_empty() {
        return None;
    }
    let (width, height) = parse_sps_dimensions(&first_sps);
    Some((len_size, first_sps, first_pps, width, height))
}

/// Builds an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` (4-byte NALU length size) from raw `sps` and `pps`.
pub fn build_avcc(sps: &[u8], pps: &[u8]) -> Bytes {
    let sps = strip_annexb_prefix(sps);
    let pps = strip_annexb_prefix(pps);
    let profile_idc = sps.get(1).copied().unwrap_or(0x42);
    let profile_compat = sps.get(2).copied().unwrap_or(0x00);
    let level_idc = sps.get(3).copied().unwrap_or(0x1F);
    let mut avcc = Vec::with_capacity(16 + sps.len() + pps.len());
    avcc.extend_from_slice(&[0x01, profile_idc, profile_compat, level_idc, 0xFF, 0xE1]);
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(sps);
    avcc.push(0x01);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(pps);
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134
    ) {
        avcc.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0x00]);
    }
    Bytes::from(avcc)
}

/// Builds an RFC 6381 `CODECS` identifier (e.g. `"avc1.64001f"`) from an H.264 SPS NALU
/// (with or without an Annex-B start code). Falls back to `"avc1.64001f"` if malformed.
pub fn rfc6381_codec(sps: &[u8]) -> String {
    let sps = strip_annexb_prefix(sps);
    if sps.len() >= 4 && (sps[0] & 0x80) == 0 && (sps[0] & 0x1F) == 7 {
        let rbsp = unescape_rbsp(&sps[1..sps.len().min(8)]);
        if rbsp.len() >= 3 {
            return format!("avc1.{:02x}{:02x}{:02x}", rbsp[0], rbsp[1], rbsp[2]);
        }
    }
    "avc1.64001f".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_roundtrip_and_rbsp_sps_dimensions() {
        // High Profile 64x64 SPS containing 00 00 03 emulation prevention bytes
        let sps: &[u8] = &[
            0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04,
            0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
        ];
        let pps: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let avcc = build_avcc(sps, pps);
        let (len_size, out_sps, out_pps, w, h) = parse_avcc(&avcc).unwrap();
        assert_eq!(len_size, 4);
        assert_eq!(out_sps.as_ref(), sps);
        assert_eq!(out_pps.as_ref(), pps);
        assert!(w > 0 && h > 0);

        assert_eq!(rfc6381_codec(sps), "avc1.64000a");
        assert_eq!(
            rfc6381_codec(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1E]),
            "avc1.42c01e"
        );
        assert_eq!(rfc6381_codec(&[]), "avc1.64001f");
        assert_eq!(rfc6381_codec(pps), "avc1.64001f");
    }
}
