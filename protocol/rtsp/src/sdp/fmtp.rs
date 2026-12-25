use crate::global_trait::{Marshal, Unmarshal};
use base64::{engine::general_purpose, Engine as _};
use bytes::{BufMut, BytesMut};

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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Av1Fmtp {
    pub payload_type: u16,
    pub profile: Option<u8>,
    pub level_idx: Option<u8>,
    pub tier: Option<u8>,
}

#[derive(Debug, Clone)]
pub enum Fmtp {
    H264(H264Fmtp),
    H265(H265Fmtp),
    Av1(Av1Fmtp),
    Mpeg4(Mpeg4Fmtp),
}

impl Fmtp {
    pub fn new(codec: &str, raw_data: &str) -> Option<Fmtp> {
        match codec.to_ascii_lowercase().as_str() {
            "h264" => H264Fmtp::unmarshal(raw_data).map(Fmtp::H264),
            "h265" | "hevc" => H265Fmtp::unmarshal(raw_data).map(Fmtp::H265),
            "av1" => Av1Fmtp::unmarshal(raw_data).map(Fmtp::Av1),
            "mpeg4-generic" => Mpeg4Fmtp::unmarshal(raw_data).map(Fmtp::Mpeg4),
            _ => None,
        }
    }

    pub fn marshal(&self) -> String {
        match self {
            Fmtp::H264(h264fmtp) => h264fmtp.marshal(),
            Fmtp::H265(h265fmtp) => h265fmtp.marshal(),
            Fmtp::Av1(av1fmtp) => av1fmtp.marshal(),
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
            tracing::warn!("H264FmtpSdp parse err: {}", raw_data);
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
            tracing::warn!("H265FmtpSdp parse err: {}", raw_data);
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

impl Unmarshal for Av1Fmtp {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut av1_fmtp = Av1Fmtp::default();
        let eles: Vec<&str> = raw_data.trim().splitn(2, ' ').collect();
        if eles.is_empty() {
            return None;
        }
        av1_fmtp.payload_type = eles[0].parse::<u16>().ok()?;
        if let Some(params) = eles.get(1) {
            for parameter in params.split(';') {
                let Some((k, v)) = parameter.trim().split_once('=') else {
                    continue;
                };
                match k.trim().to_ascii_lowercase().as_str() {
                    "profile" => av1_fmtp.profile = v.trim().parse::<u8>().ok(),
                    "level-idx" => av1_fmtp.level_idx = v.trim().parse::<u8>().ok(),
                    "tier" => av1_fmtp.tier = v.trim().parse::<u8>().ok(),
                    _ => {}
                }
            }
        }
        Some(av1_fmtp)
    }
}

impl Marshal for Av1Fmtp {
    fn marshal(&self) -> String {
        let mut parts = Vec::with_capacity(3);
        if let Some(profile) = self.profile {
            parts.push(format!("profile={profile}"));
        }
        if let Some(level_idx) = self.level_idx {
            parts.push(format!("level-idx={level_idx}"));
        }
        if let Some(tier) = self.tier {
            parts.push(format!("tier={tier}"));
        }
        if parts.is_empty() {
            format!("{} profile=0\r\n", self.payload_type)
        } else {
            format!("{} {}\r\n", self.payload_type, parts.join(";"))
        }
    }
}

impl Unmarshal for Mpeg4Fmtp {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut mpeg4_fmtp = Mpeg4Fmtp::default();
        let eles: Vec<&str> = raw_data.trim().splitn(2, ' ').collect();
        if eles.len() < 2 {
            tracing::warn!("Mpeg4FmtpSdp parse err: {}", raw_data);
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
        let mode = if self.mode.is_empty() {
            "AAC-hbr"
        } else {
            &self.mode
        };
        let size_len = if self.size_length == 0 {
            13
        } else {
            self.size_length
        };
        let idx_len = if self.index_length == 0 {
            3
        } else {
            self.index_length
        };
        let idx_delta = if self.index_delta_length == 0 {
            3
        } else {
            self.index_delta_length
        };
        let asc_str = hex::encode(&self.asc);
        format!(
            "{} profile-level-id={};mode={};sizelength={};indexlength={};indexdeltalength={}; config={}\r\n",
            self.payload_type, profile_level_id_str, mode, size_len, idx_len, idx_delta, asc_str
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{H264Fmtp, H265Fmtp, Mpeg4Fmtp};
    use crate::global_trait::{Marshal, Unmarshal};
    use xiu_codec::{aac::parse_asc, h264::parse_sps_dimensions};

    #[test]
    fn test_parse_h264fmtpsdp() {
        let parser = H264Fmtp::unmarshal(
            "96 packetization-mode=1; sprop-parameter-sets=Z2QAFqyyAUBf8uAiAAADAAIAAAMAPB4sXJA=,aOvDyyLA; profile-level-id=640016",
        )
        .unwrap();
        assert_eq!(parser.packetization_mode, 1);
        assert_eq!(parser.profile_level_id, "640016");
        let (w, h) = parse_sps_dimensions(&parser.sps);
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
        assert_eq!(
            parser.sps,
            "QgEBAWAAAAMAkAAAAwAAAwA/oAUCAXHy5bpKTC8BAQAAAwABAAADAA8I"
        );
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
        assert_eq!(parse_asc(&parser.asc), Some((44_100, 2)));
        assert_eq!(parser.profile_level_id, "1");
        assert_eq!(parser.mode, "AAC-hbr");
        assert_eq!(parser.size_length, 13);
        assert_eq!(parser.index_length, 3);
        assert_eq!(parser.index_delta_length, 23);
    }
}
