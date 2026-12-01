//! Pure-Rust ITU-T H.265 SPS RBSP parser and ISO/IEC 14496-15 HEVCDecoderConfigurationRecord (`hvcC`) helpers.

use std::fmt::Write as _;

use bytes::Bytes;

use crate::h264::{strip_annexb_prefix, unescape_rbsp, RbspBitReader};

const DEFAULT_GENERAL_PTL: [u8; 12] = [
    0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78,
];

struct HevcSpsPtl {
    general_ptl: [u8; 12],
    max_sub_layers_minus1: usize,
    temporal_id_nesting: u8,
}

struct HevcSpsDetails {
    chroma_format_idc: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    width: u32,
    height: u32,
}

fn parse_sps_ptl_and_reader(rbsp: &[u8]) -> Option<(HevcSpsPtl, RbspBitReader<'_>)> {
    let mut r = RbspBitReader::new(rbsp);
    let _vps_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    let temporal_id_nesting = r.read_bit()?;

    let mut general_ptl = [0u8; 12];
    for b in &mut general_ptl {
        *b = r.read_bits(8)? as u8;
    }
    Some((
        HevcSpsPtl {
            general_ptl,
            max_sub_layers_minus1,
            temporal_id_nesting,
        },
        r,
    ))
}

fn parse_sps_details(
    max_sub_layers_minus1: usize,
    mut r: RbspBitReader<'_>,
) -> Option<HevcSpsDetails> {
    let mut sub_layer_profile_present = [false; 6];
    let mut sub_layer_level_present = [false; 6];
    for i in 0..max_sub_layers_minus1 {
        sub_layer_profile_present[i] = r.read_bit()? == 1;
        sub_layer_level_present[i] = r.read_bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.read_bits(2)?;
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
    if width == 0 || height == 0 {
        return None;
    }

    let bit_depth_luma_minus8 = r.read_ue().filter(|&v| v <= 7).unwrap_or(0) as u8;
    let bit_depth_chroma_minus8 = r.read_ue().filter(|&v| v <= 7).unwrap_or(0) as u8;

    Some(HevcSpsDetails {
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        width,
        height,
    })
}

fn sps_rbsp(sps: &[u8]) -> Option<Vec<u8>> {
    let sps = strip_annexb_prefix(sps);
    if sps.len() < 3 || (sps[0] & 0x80) != 0 || ((sps[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    Some(unescape_rbsp(&sps[2..]))
}

/// Panic-free ITU-T H.265 (HEVC) SPS dimension parser (accepts raw NALU with or without Annex-B start code).
/// Unescapes RBSP `00 00 03` emulation-prevention bytes, skips `profile_tier_level`, and applies `conformance_window` cropping.
pub fn parse_hevc_sps_dimensions(sps: &[u8]) -> (u32, u32) {
    sps_rbsp(sps)
        .and_then(|rbsp| {
            let (ptl, r) = parse_sps_ptl_and_reader(&rbsp)?;
            let details = parse_sps_details(ptl.max_sub_layers_minus1, r)?;
            Some((details.width, details.height))
        })
        .unwrap_or((0, 0))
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

/// Builds an `HEVCDecoderConfigurationRecord` (4-byte NALU length size) from raw `vps`, `sps`, and `pps`,
/// populating real `general_profile_tier_level`, chroma format, and bit depth parsed from `sps`.
pub fn build_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Bytes {
    let vps = strip_annexb_prefix(vps);
    let sps = strip_annexb_prefix(sps);
    let pps = strip_annexb_prefix(pps);

    let mut general_ptl = DEFAULT_GENERAL_PTL;
    let mut max_sub_layers_minus1 = 0u8;
    let mut temporal_id_nesting = 1u8;
    let mut chroma_format_idc = 1u8;
    let mut bit_depth_luma_minus8 = 0u8;
    let mut bit_depth_chroma_minus8 = 0u8;

    if let Some(rbsp) = sps_rbsp(sps) {
        if let Some((ptl, r)) = parse_sps_ptl_and_reader(&rbsp) {
            general_ptl = ptl.general_ptl;
            max_sub_layers_minus1 = ptl.max_sub_layers_minus1 as u8;
            temporal_id_nesting = ptl.temporal_id_nesting;
            if let Some(details) = parse_sps_details(ptl.max_sub_layers_minus1, r) {
                chroma_format_idc = details.chroma_format_idc;
                bit_depth_luma_minus8 = details.bit_depth_luma_minus8;
                bit_depth_chroma_minus8 = details.bit_depth_chroma_minus8;
            }
        }
    }

    let mut hvcc = Vec::with_capacity(48 + vps.len() + sps.len() + pps.len());
    hvcc.push(0x01);
    hvcc.extend_from_slice(&general_ptl);
    hvcc.extend_from_slice(&[
        0xF0,
        0x00,
        0xFC,
        0xFC | (chroma_format_idc & 0x03),
        0xF8 | (bit_depth_luma_minus8 & 0x07),
        0xF8 | (bit_depth_chroma_minus8 & 0x07),
        0x00,
        0x00,
        (((max_sub_layers_minus1 + 1) & 0x07) << 3) | ((temporal_id_nesting & 0x01) << 2) | 0x03,
    ]);

    let arrays: [(u8, &[u8]); 3] = [(32, vps), (33, sps), (34, pps)];
    let num_arrays = arrays.iter().filter(|(_, u)| !u.is_empty()).count() as u8;
    hvcc.push(num_arrays);
    for (nalu_type, unit) in arrays {
        if unit.is_empty() {
            continue;
        }
        hvcc.extend_from_slice(&[0x80 | nalu_type, 0x00, 0x01]);
        hvcc.extend_from_slice(&(unit.len() as u16).to_be_bytes());
        hvcc.extend_from_slice(unit);
    }
    Bytes::from(hvcc)
}

/// Builds an ISO/IEC 14496-15 E.3 / RFC 6381 `hvc1.*` `CODECS` identifier (e.g. `"hvc1.1.6.L120.90"`)
/// from an HEVC SPS NALU (with or without an Annex-B start code). Falls back to `"hvc1.1.6.L93.B0"`.
pub fn rfc6381_codec(sps: &[u8]) -> String {
    let Some(rbsp) = sps_rbsp(sps) else {
        return "hvc1.1.6.L93.B0".to_string();
    };
    let Some((ptl_info, _)) = parse_sps_ptl_and_reader(&rbsp) else {
        return "hvc1.1.6.L93.B0".to_string();
    };
    let ptl = ptl_info.general_ptl;
    let space = match (ptl[0] >> 6) & 0x03 {
        1 => "A",
        2 => "B",
        3 => "C",
        _ => "",
    };
    let tier = if ((ptl[0] >> 5) & 0x01) == 0 {
        'L'
    } else {
        'H'
    };
    let profile_idc = ptl[0] & 0x1F;
    let compat = u32::from_be_bytes([ptl[1], ptl[2], ptl[3], ptl[4]]).reverse_bits();
    let level_idc = ptl[11];

    let mut out = format!("hvc1.{space}{profile_idc}.{compat:X}.{tier}{level_idc}");
    let constraints = &ptl[5..11];
    let end = constraints
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |i| i + 1);
    for &b in &constraints[..end] {
        let _ = write!(out, ".{b:X}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_sps_dimensions_uncropped_cropped_and_hvcc_roundtrip() {
        // 1920x1080 Main Profile 4:2:0 Level 4.0 with 00 00 03 emulation prevention bytes
        let sps_1080p: &[u8] = &[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x10, 0xE5, 0x96, 0x56, 0x69, 0x24,
        ];
        assert_eq!(parse_hevc_sps_dimensions(sps_1080p), (1920, 1080));
        assert_eq!(rfc6381_codec(sps_1080p), "hvc1.1.6.L120.90");

        // Same SPS with 4-byte Annex-B start code prefix
        let mut annexb_sps = vec![0x00, 0x00, 0x00, 0x01];
        annexb_sps.extend_from_slice(sps_1080p);
        assert_eq!(parse_hevc_sps_dimensions(&annexb_sps), (1920, 1080));
        assert_eq!(rfc6381_codec(&annexb_sps), "hvc1.1.6.L120.90");

        // 1920x1088 coded luma cropped to 1920x1080 via conf_win_bottom_offset = 4 (SubHeightC = 2)
        let sps_cropped: &[u8] = &[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x11, 0x07, 0xCA, 0x80,
        ];
        assert_eq!(parse_hevc_sps_dimensions(sps_cropped), (1920, 1080));

        // Invalid / non-SPS inputs return (0, 0) and fallback codec string without panicking
        assert_eq!(parse_hevc_sps_dimensions(&[]), (0, 0));
        assert_eq!(parse_hevc_sps_dimensions(&[0x40, 0x01, 0x0C, 0x01]), (0, 0));
        assert_eq!(rfc6381_codec(&[]), "hvc1.1.6.L93.B0");
        assert_eq!(rfc6381_codec(&[0x40, 0x01, 0x0C, 0x01]), "hvc1.1.6.L93.B0");

        // hvcc roundtrip & golden header assertion for 1080p Main Profile 4:2:0 8-bit Level 4.0
        let vps: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
        let pps: &[u8] = &[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89];
        let hvcc = build_hvcc(vps, sps_1080p, pps);
        assert_eq!(
            &hvcc[..23],
            &[
                0x01, // configurationVersion
                0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, // PTL
                0xF0, 0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00, 0x0F, 0x03,
            ]
        );
        let (len_size, out_vps, out_sps, out_pps) = parse_hvcc(&hvcc).unwrap();
        assert_eq!(len_size, 4);
        assert_eq!(out_vps.as_ref(), vps);
        assert_eq!(out_sps.as_ref(), sps_1080p);
        assert_eq!(out_pps.as_ref(), pps);
    }

    #[test]
    fn hevc_hvcc_and_rfc6381_main10_high_tier_422_10bit_sps() {
        // 1920x1080 Main 10 (profile_idc=2), High Tier (tier=1), Level 5.1 (153 = 0x99),
        // compat = 0x20000000 (bit-reversed = 0x4), constraints = [0xB0, 0x00, 0x80, 0, 0, 0],
        // chroma_format_idc = 2 (4:2:2), bit_depth_luma_minus8 = 2, bit_depth_chroma_minus8 = 2.
        // RBSP tail after PTL:
        //   sps_id=0 ("1"), chroma=2 ("011"), width=1920 ("00000000001" + "1110000001"),
        //   height=1080 ("00000000001" + "0000111001"), conf_win=0 ("0"),
        //   bit_depth_luma_minus8=2 ("011"), bit_depth_chroma_minus8=2 ("011"), pad ("00")
        //   -> 1_011_0000 | 0000_0011 | 1100_0001 | 0000_0000 | 0010_0001 | 1100_1001 | 1011_0000
        //   -> [0xB0, 0x03, 0xC0, 0x80, 0x10, 0xE4, 0xDC]
        let sps_main10: &[u8] = &[
            0x42, 0x01, // NALU header (type 33)
            0x01, // vps_id=0, max_sub_layers_minus1=0, temporal_id_nesting=1
            0x22, // space=0, tier=1 (High), profile_idc=2 (Main 10)
            0x20, 0x00, 0x00, 0x03, 0x00, // compat with emulation prevention
            0xB0, 0x00, 0x80, 0x00, 0x00, 0x03, 0x00, // constraints with emulation prevention
            0x99, // general_level_idc = 153 (Level 5.1)
            0xB0, 0x03, 0xC0, 0x80, 0x10, 0xE4, 0xDC,
        ];
        assert_eq!(parse_hevc_sps_dimensions(sps_main10), (1920, 1080));
        assert_eq!(rfc6381_codec(sps_main10), "hvc1.2.4.H153.B0.0.80");

        let vps: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
        let pps: &[u8] = &[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89];
        let hvcc = build_hvcc(vps, sps_main10, pps);
        assert_eq!(
            &hvcc[1..13],
            &[0x22, 0x20, 0x00, 0x00, 0x00, 0xB0, 0x00, 0x80, 0x00, 0x00, 0x00, 0x99]
        );
        assert_eq!(hvcc[16], 0xFC | 2); // chroma_format_idc = 2 (4:2:2)
        assert_eq!(hvcc[17], 0xF8 | 2); // bit_depth_luma_minus8 = 2 (10-bit)
        assert_eq!(hvcc[18], 0xF8 | 2); // bit_depth_chroma_minus8 = 2 (10-bit)
    }
}
