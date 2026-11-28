use crate::global_trait::{Marshal, Unmarshal};
use base64::{engine::general_purpose, Engine as _};
use bytes::{BufMut, Bytes, BytesMut};

#[derive(Debug, Clone, Default)]
pub struct H264Fmtp {
    pub payload_type: u16,
    pub packetization_mode: u8,
    pub profile_level_id: BytesMut,
    pub sps: BytesMut,
    pub pps: BytesMut,
}

#[derive(Debug, Clone, Default)]
pub struct H265Fmtp {
    pub payload_type: u16,
    pub vps: BytesMut,
    pub sps: BytesMut,
    pub pps: BytesMut,
}

#[derive(Debug, Clone, Default)]
pub struct Mpeg4Fmtp {
    pub payload_type: u16,
    pub asc: BytesMut,
    pub profile_level_id: BytesMut,
    pub mode: String,
    pub size_length: u16,
    pub index_length: u16,
    pub index_delta_length: u16,
}

#[derive(Debug, Clone)]
pub enum Fmtp {
    H264(H264Fmtp),
    H265(H265Fmtp),
    Mpeg4(Mpeg4Fmtp),
}

impl Fmtp {
    pub fn new(codec: &str, raw_data: &str) -> Option<Fmtp> {
        match codec.to_ascii_lowercase().as_str() {
            "h264" => H264Fmtp::unmarshal(raw_data).map(Fmtp::H264),
            "h265" | "hevc" => H265Fmtp::unmarshal(raw_data).map(Fmtp::H265),
            "mpeg4-generic" => Mpeg4Fmtp::unmarshal(raw_data).map(Fmtp::Mpeg4),
            _ => None,
        }
    }

    pub fn marshal(&self) -> String {
        match self {
            Fmtp::H264(h264fmtp) => h264fmtp.marshal(),
            Fmtp::H265(h265fmtp) => h265fmtp.marshal(),
            Fmtp::Mpeg4(mpeg4fmtp) => mpeg4fmtp.marshal(),
        }
    }
}

pub fn decode_b64_param(s: &str) -> Option<Vec<u8>> {
    let trimmed = s.trim();
    general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| general_purpose::STANDARD_NO_PAD.decode(trimmed.trim_end_matches('=')))
        .ok()
}

impl Unmarshal for H264Fmtp {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut h264_fmtp = H264Fmtp::default();
        let eles: Vec<&str> = raw_data.trim().splitn(2, ' ').collect();
        if eles.len() < 2 {
            log::warn!("H264FmtpSdp parse err: {}", raw_data);
            return None;
        }
        if let Ok(payload_type) = eles[0].parse::<u16>() {
            h264_fmtp.payload_type = payload_type;
        }
        for parameter in eles[1].split(';') {
            let kv: Vec<&str> = parameter.trim().splitn(2, '=').collect();
            if kv.len() < 2 {
                continue;
            }
            match kv[0].trim().to_ascii_lowercase().as_str() {
                "packetization-mode" => {
                    if let Ok(pm) = kv[1].trim().parse::<u8>() {
                        h264_fmtp.packetization_mode = pm;
                    }
                }
                "sprop-parameter-sets" => {
                    let mut parts = kv[1].split(',');
                    if let Some(sps_b64) = parts.next() {
                        if let Some(sps) = decode_b64_param(sps_b64) {
                            h264_fmtp.sps.put_slice(&sps);
                        }
                    }
                    if let Some(pps_b64) = parts.next() {
                        if let Some(pps) = decode_b64_param(pps_b64) {
                            h264_fmtp.pps.put_slice(&pps);
                        }
                    }
                }
                "profile-level-id" => {
                    h264_fmtp.profile_level_id = kv[1].trim().into();
                }
                _ => {}
            }
        }
        Some(h264_fmtp)
    }
}

impl Marshal for H264Fmtp {
    fn marshal(&self) -> String {
        let sps_str = general_purpose::STANDARD.encode(&self.sps);
        let pps_str = general_purpose::STANDARD.encode(&self.pps);
        let profile_level_id_str = String::from_utf8_lossy(&self.profile_level_id);
        if self.sps.is_empty() || self.pps.is_empty() {
            format!(
                "{} packetization-mode={}; profile-level-id={}\r\n",
                self.payload_type, self.packetization_mode, profile_level_id_str
            )
        } else {
            format!(
                "{} packetization-mode={}; sprop-parameter-sets={},{}; profile-level-id={}\r\n",
                self.payload_type, self.packetization_mode, sps_str, pps_str, profile_level_id_str
            )
        }
    }
}

impl Unmarshal for H265Fmtp {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut h265_fmtp = H265Fmtp::default();
        let eles: Vec<&str> = raw_data.trim().splitn(2, ' ').collect();
        if eles.len() < 2 {
            log::warn!("H265FmtpSdp parse err: {}", raw_data);
            return None;
        }
        if let Ok(payload_type) = eles[0].parse::<u16>() {
            h265_fmtp.payload_type = payload_type;
        }
        for parameter in eles[1].split(';') {
            let kv: Vec<&str> = parameter.trim().splitn(2, '=').collect();
            if kv.len() < 2 {
                continue;
            }
            match kv[0].trim().to_ascii_lowercase().as_str() {
                "sprop-vps" => h265_fmtp.vps = kv[1].trim().into(),
                "sprop-sps" => h265_fmtp.sps = kv[1].trim().into(),
                "sprop-pps" => h265_fmtp.pps = kv[1].trim().into(),
                _ => {}
            }
        }
        Some(h265_fmtp)
    }
}

impl Marshal for H265Fmtp {
    fn marshal(&self) -> String {
        let sps_str = String::from_utf8_lossy(&self.sps);
        let pps_str = String::from_utf8_lossy(&self.pps);
        let vps_str = String::from_utf8_lossy(&self.vps);
        format!(
            "{} sprop-vps={}; sprop-sps={}; sprop-pps={}\r\n",
            self.payload_type, vps_str, sps_str, pps_str
        )
    }
}

impl Unmarshal for Mpeg4Fmtp {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut mpeg4_fmtp = Mpeg4Fmtp::default();
        let eles: Vec<&str> = raw_data.trim().splitn(2, ' ').collect();
        if eles.len() < 2 {
            log::warn!("Mpeg4FmtpSdp parse err: {}", raw_data);
            return None;
        }
        if let Ok(payload_type) = eles[0].parse::<u16>() {
            mpeg4_fmtp.payload_type = payload_type;
        }
        for parameter in eles[1].split(';') {
            let kv: Vec<&str> = parameter.trim().splitn(2, '=').collect();
            if kv.len() < 2 {
                continue;
            }
            match kv[0].trim().to_ascii_lowercase().as_str() {
                "mode" => mpeg4_fmtp.mode = kv[1].trim().to_string(),
                "config" => {
                    if let Ok(asc) = hex::decode(kv[1].trim()) {
                        mpeg4_fmtp.asc.put_slice(&asc);
                    }
                }
                "profile-level-id" => mpeg4_fmtp.profile_level_id = kv[1].trim().into(),
                "sizelength" => {
                    if let Ok(v) = kv[1].trim().parse::<u16>() {
                        mpeg4_fmtp.size_length = v;
                    }
                }
                "indexlength" => {
                    if let Ok(v) = kv[1].trim().parse::<u16>() {
                        mpeg4_fmtp.index_length = v;
                    }
                }
                "indexdeltalength" => {
                    if let Ok(v) = kv[1].trim().parse::<u16>() {
                        mpeg4_fmtp.index_delta_length = v;
                    }
                }
                _ => {}
            }
        }
        Some(mpeg4_fmtp)
    }
}

impl Marshal for Mpeg4Fmtp {
    fn marshal(&self) -> String {
        let profile_level_id_str = if self.profile_level_id.is_empty() {
            "1".into()
        } else {
            String::from_utf8_lossy(&self.profile_level_id)
        };
        let mode = if self.mode.is_empty() { "AAC-hbr" } else { &self.mode };
        let size_len = if self.size_length == 0 { 13 } else { self.size_length };
        let idx_len = if self.index_length == 0 { 3 } else { self.index_length };
        let idx_delta = if self.index_delta_length == 0 { 3 } else { self.index_delta_length };
        let asc_str = hex::encode(&self.asc);
        format!(
            "{} profile-level-id={};mode={};sizelength={};indexlength={};indexdeltalength={}; config={}\r\n",
            self.payload_type, profile_level_id_str, mode, size_len, idx_len, idx_delta, asc_str
        )
    }
}

const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Parses `(sample_rate, channels)` from an ISO/IEC 14496-3 AudioSpecificConfig.
pub fn parse_aac_asc_info(asc: &[u8]) -> Option<(u32, u8)> {
    if asc.len() < 2 {
        return None;
    }
    let freq_idx = (((asc[0] & 0x07) << 1) | (asc[1] >> 7)) as usize;
    let sample_rate = *AAC_SAMPLE_RATES.get(freq_idx)?;
    let channels = (asc[1] >> 3) & 0x0F;
    (1..=7).contains(&channels).then_some((sample_rate, channels))
}

/// Builds a standard 2-byte AAC-LC AudioSpecificConfig when SDP omits `config=`.
pub fn build_aac_lc_asc(sample_rate: u32, channels: u8) -> Bytes {
    let freq_idx = AAC_SAMPLE_RATES
        .iter()
        .position(|&r| r == sample_rate)
        .unwrap_or(3) as u16;
    let ch = u16::from(channels.clamp(1, 7));
    let bits = (2u16 << 11) | (freq_idx << 7) | (ch << 3);
    Bytes::copy_from_slice(&bits.to_be_bytes())
}

struct RbspBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> RbspBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Some((self.data[byte_idx] >> shift) & 1)
    }

    fn read_bits(&mut self, count: u8) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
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

    fn read_se(&mut self) -> Option<i32> {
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
            last_scale = if next_scale == 0 { last_scale } else { next_scale };
        }
        Some(())
    }
}

/// Panic-free ITU-T H.264 SPS RBSP dimension parser (strips `00 00 03` emulation prevention bytes).
pub fn parse_h264_sps_dimensions(sps: &[u8]) -> (u32, u32) {
    parse_h264_sps_dimensions_inner(sps).unwrap_or((0, 0))
}

fn parse_h264_sps_dimensions_inner(mut sps: &[u8]) -> Option<(u32, u32)> {
    if sps.starts_with(&[0, 0, 0, 1]) {
        sps = &sps[4..];
    } else if sps.starts_with(&[0, 0, 1]) {
        sps = &sps[3..];
    }
    if sps.len() < 4 || (sps[0] & 0x1F) != 7 {
        return None;
    }
    let mut rbsp = Vec::with_capacity(sps.len() - 1);
    let mut zeros = 0usize;
    for &b in &sps[1..] {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }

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

    let chroma_array_type = if separate_colour_plane_flag == 0 { chroma_format_idc } else { 0 };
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

#[cfg(test)]
mod tests {
    use super::{parse_aac_asc_info, parse_h264_sps_dimensions, H264Fmtp, H265Fmtp, Mpeg4Fmtp};
    use crate::global_trait::{Marshal, Unmarshal};

    #[test]
    fn test_parse_h264fmtpsdp() {
        let parser = H264Fmtp::unmarshal(
            "96 packetization-mode=1; sprop-parameter-sets=Z2QAFqyyAUBf8uAiAAADAAIAAAMAPB4sXJA=,aOvDyyLA; profile-level-id=640016",
        )
        .unwrap();
        assert_eq!(parser.packetization_mode, 1);
        assert_eq!(parser.profile_level_id, "640016");
        let (w, h) = parse_h264_sps_dimensions(&parser.sps);
        assert!(w > 0 && h > 0);
        let _ = parser.marshal();
    }

    #[test]
    fn test_parse_h265fmtpsdp() {
        let parser = H265Fmtp::unmarshal(
            "96 sprop-vps=QAEMAf//AWAAAAMAkAAAAwAAAwA/ugJA; sprop-sps=QgEBAWAAAAMAkAAAAwAAAwA/oAUCAXHy5bpKTC8BAQAAAwABAAADAA8I; sprop-pps=RAHAc8GJ",
        )
        .unwrap();
        assert_eq!(parser.vps, "QAEMAf//AWAAAAMAkAAAAwAAAwA/ugJA");
        assert_eq!(parser.sps, "QgEBAWAAAAMAkAAAAwAAAwA/oAUCAXHy5bpKTC8BAQAAAwABAAADAA8I");
        assert_eq!(parser.pps, "RAHAc8GJ");
        let _ = parser.marshal();
    }

    #[test]
    fn test_parse_mpeg4fmtpsdp() {
        let parser = Mpeg4Fmtp::unmarshal(
            "97 profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=23; config=121056e500",
        )
        .unwrap();
        assert_eq!(hex::encode(&parser.asc), "121056e500");
        assert_eq!(parse_aac_asc_info(&parser.asc), Some((44_100, 2)));
        assert_eq!(parser.profile_level_id, "1");
        assert_eq!(parser.mode, "AAC-hbr");
        assert_eq!(parser.size_length, 13);
        assert_eq!(parser.index_length, 3);
        assert_eq!(parser.index_delta_length, 23);
    }
}
