//! Pure-Rust ITU-T H.265 SPS RBSP parser and ISO/IEC 14496-15 HEVCDecoderConfigurationRecord (`hvcC`) helpers.

use bytes::Bytes;

use crate::h264::{unescape_rbsp, RbspBitReader};

/// Panic-free ITU-T H.265 (HEVC) SPS dimension parser (accepts raw NALU with or without Annex-B start code).
/// Unescapes RBSP `00 00 03` emulation-prevention bytes, skips `profile_tier_level`, and applies `conformance_window` cropping.
pub fn parse_hevc_sps_dimensions(sps: &[u8]) -> (u32, u32) {
    parse_hevc_sps_dimensions_inner(sps).unwrap_or((0, 0))
}

fn parse_hevc_sps_dimensions_inner(mut sps: &[u8]) -> Option<(u32, u32)> {
    if sps.starts_with(&[0, 0, 0, 1]) {
        sps = &sps[4..];
    } else if sps.starts_with(&[0, 0, 1]) {
        sps = &sps[3..];
    }
    if sps.len() < 3 || (sps[0] & 0x80) != 0 || ((sps[0] >> 1) & 0x3F) != 33 {
        return None;
    }

    let rbsp = unescape_rbsp(&sps[2..]);
    let mut r = RbspBitReader::new(&rbsp);

    let _vps_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    let _temporal_id_nesting = r.read_bit()?;

    // general profile_tier_level: 1B space/tier/idc + 4B compat + 6B constraint + 1B level = 96 bits
    r.skip_bits(96)?;

    let mut sub_layer_profile_present = [false; 6];
    let mut sub_layer_level_present = [false; 6];
    for i in 0..max_sub_layers_minus1 {
        sub_layer_profile_present[i] = r.read_bit()? == 1;
        sub_layer_level_present[i] = r.read_bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            let _ = r.read_bits(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_layer_profile_present[i] {
            r.skip_bits(88)?;
        }
        if sub_layer_level_present[i] {
            r.skip_bits(8)?;
        }
    }

    let _sps_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc > 3 {
        return None;
    }
    let separate_colour_plane_flag = if chroma_format_idc == 3 {
        r.read_bit()?
    } else {
        0
    };

    let pic_width_in_luma_samples = r.read_ue()?;
    let pic_height_in_luma_samples = r.read_ue()?;
    let (conf_left, conf_right, conf_top, conf_bottom) = if r.read_bit()? == 1 {
        (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let effective_chroma = if separate_colour_plane_flag == 1 {
        0
    } else {
        chroma_format_idc
    };
    let (sub_w, sub_h) = match effective_chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };

    let width = pic_width_in_luma_samples
        .checked_sub(conf_left.checked_add(conf_right)?.checked_mul(sub_w)?)?;
    let height = pic_height_in_luma_samples
        .checked_sub(conf_top.checked_add(conf_bottom)?.checked_mul(sub_h)?)?;

    (width > 0 && height > 0).then_some((width, height))
}

/// Zero-copy parse of an `HEVCDecoderConfigurationRecord` into `(nalu_len_size, vps, sps, pps)`.
pub fn parse_hvcc(body: &Bytes) -> Option<(usize, Bytes, Bytes, Bytes)> {
    if body.len() < 23 {
        return None;
    }
    let len_size = ((body[21] & 0x03) + 1) as usize;
    let num_arrays = body[22] as usize;
    let mut off = 23;
    let (mut vps, mut sps, mut pps) = (Bytes::new(), Bytes::new(), Bytes::new());
    for _ in 0..num_arrays {
        if off + 3 > body.len() {
            return None;
        }
        let nalu_type = body[off] & 0x3F;
        let num_nalus = u16::from_be_bytes([body[off + 1], body[off + 2]]) as usize;
        off += 3;
        for i in 0..num_nalus {
            if off + 2 > body.len() {
                return None;
            }
            let len = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
            off += 2;
            if off + len > body.len() {
                return None;
            }
            if i == 0 {
                match nalu_type {
                    32 => vps = body.slice(off..off + len),
                    33 => sps = body.slice(off..off + len),
                    34 => pps = body.slice(off..off + len),
                    _ => {}
                }
            }
            off += len;
        }
    }
    (!sps.is_empty() && !pps.is_empty()).then_some((len_size, vps, sps, pps))
}

/// Builds an `HEVCDecoderConfigurationRecord` (4-byte NALU length size) from raw `vps`, `sps`, and `pps`.
pub fn build_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Bytes {
    let mut hvcc = Vec::with_capacity(48 + vps.len() + sps.len() + pps.len());
    hvcc.push(0x01);
    hvcc.extend_from_slice(&[
        0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78,
    ]);
    hvcc.extend_from_slice(&[0xF0, 0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00, 0x0F, 0x03]);
    for (nalu_type, unit) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        hvcc.extend_from_slice(&[0x80 | nalu_type, 0x00, 0x01]);
        hvcc.extend_from_slice(&(unit.len() as u16).to_be_bytes());
        hvcc.extend_from_slice(unit);
    }
    Bytes::from(hvcc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_sps_dimensions_uncropped_cropped_and_hvcc_roundtrip() {
        // 1920x1080 Main Profile 4:2:0 with 00 00 03 emulation prevention bytes (no conformance window)
        let sps_1080p: &[u8] = &[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x10, 0xE5, 0x96, 0x56, 0x69, 0x24,
        ];
        assert_eq!(parse_hevc_sps_dimensions(sps_1080p), (1920, 1080));

        // Same SPS with 4-byte Annex-B start code prefix
        let mut annexb_sps = vec![0x00, 0x00, 0x00, 0x01];
        annexb_sps.extend_from_slice(sps_1080p);
        assert_eq!(parse_hevc_sps_dimensions(&annexb_sps), (1920, 1080));

        // 1920x1088 coded luma cropped to 1920x1080 via conf_win_bottom_offset = 4 (SubHeightC = 2)
        let sps_cropped: &[u8] = &[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x11, 0x07, 0xCA, 0x80,
        ];
        assert_eq!(parse_hevc_sps_dimensions(sps_cropped), (1920, 1080));

        // Invalid / non-SPS inputs return (0, 0) without panicking
        assert_eq!(parse_hevc_sps_dimensions(&[]), (0, 0));
        assert_eq!(parse_hevc_sps_dimensions(&[0x40, 0x01, 0x0C, 0x01]), (0, 0));

        // hvcc roundtrip
        let vps: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
        let pps: &[u8] = &[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89];
        let hvcc = build_hvcc(vps, sps_1080p, pps);
        let (len_size, out_vps, out_sps, out_pps) = parse_hvcc(&hvcc).unwrap();
        assert_eq!(len_size, 4);
        assert_eq!(out_vps.as_ref(), vps);
        assert_eq!(out_sps.as_ref(), sps_1080p);
        assert_eq!(out_pps.as_ref(), pps);
    }
}
