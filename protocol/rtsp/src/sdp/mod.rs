pub mod fmtp;
pub mod rtpmap;

use crate::global_trait::{Marshal, Unmarshal};
use base64::{engine::general_purpose, Engine as _};
use bytes::{Bytes, BytesMut};
use rtpmap::RtpMap;
use std::collections::HashMap;
use xiu_core::media::{AudioCodecConfig, VideoCodecConfig};

use self::fmtp::{decode_b64_param, Av1Fmtp, Fmtp, H264Fmtp, H265Fmtp, Mpeg4Fmtp};
use xiu_codec::{
    aac::{aac_lc_asc_or_default as build_aac_lc_asc, parse_asc as parse_aac_asc_info},
    av1::parse_sequence_header_obu,
    h264::parse_sps_dimensions as parse_h264_sps_dimensions,
    h265::parse_hevc_sps_dimensions,
};

#[derive(Debug, Clone, Default)]
pub struct Bandwidth {
    b_type: String,
    bandwidth: u16,
}

impl Unmarshal for Bandwidth {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut sdp_bandwidth = Bandwidth::default();
        let parameters: Vec<&str> = raw_data.split(':').collect();
        if let Some(t) = parameters.first() {
            sdp_bandwidth.b_type = t.to_string();
        }
        if let Some(bandwidth) = parameters.get(1) {
            if let Ok(bandwidth) = bandwidth.parse::<u16>() {
                sdp_bandwidth.bandwidth = bandwidth;
            }
        }
        Some(sdp_bandwidth)
    }
}

impl Marshal for Bandwidth {
    fn marshal(&self) -> String {
        format!("{}:{}\r\n", self.b_type, self.bandwidth)
    }
}

#[derive(Default, Debug, Clone)]
pub struct SdpMediaInfo {
    pub media_type: String,
    pub port: usize,
    pub protocol: String,
    pub fmts: Vec<u8>,
    pub bandwidth: Option<Bandwidth>,
    pub rtpmap: RtpMap,
    pub fmtp: Option<fmtp::Fmtp>,
    pub attributes: HashMap<String, String>,
}

#[derive(Default, Debug, Clone)]
pub struct Sdp {
    pub raw_string: String,
    pub version: u16,
    pub origin: String,
    pub session: String,
    pub connection: String,
    pub timing: String,
    pub medias: Vec<SdpMediaInfo>,
    pub attributes: HashMap<String, String>,
}

impl Unmarshal for SdpMediaInfo {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut sdp_media = SdpMediaInfo::default();
        let parameters: Vec<&str> = raw_data.split_whitespace().collect();
        if let Some(para_0) = parameters.first() {
            sdp_media.media_type = para_0.to_string();
        }
        if let Some(para_1) = parameters.get(1) {
            if let Ok(port) = para_1.parse::<usize>() {
                sdp_media.port = port;
            }
        }
        if let Some(para_2) = parameters.get(2) {
            sdp_media.protocol = para_2.to_string();
        }
        for fmt_str in parameters.iter().skip(3) {
            if let Ok(fmt) = fmt_str.parse::<u8>() {
                sdp_media.fmts.push(fmt);
            }
        }
        if let Some(&pt) = sdp_media.fmts.first() {
            match pt {
                0 => {
                    sdp_media.rtpmap = RtpMap {
                        payload_type: 0,
                        encoding_name: "PCMU".to_string(),
                        clock_rate: 8_000,
                        encoding_param: "1".to_string(),
                    };
                }
                8 => {
                    sdp_media.rtpmap = RtpMap {
                        payload_type: 8,
                        encoding_name: "PCMA".to_string(),
                        clock_rate: 8_000,
                        encoding_param: "1".to_string(),
                    };
                }
                _ => {}
            }
        }
        Some(sdp_media)
    }
}

impl Marshal for SdpMediaInfo {
    fn marshal(&self) -> String {
        let fmts_str = self
            .fmts
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<String>>()
            .join(" ");

        let bandwidth = if let Some(bandwidth) = &self.bandwidth {
            format!("b={}", bandwidth.marshal())
        } else {
            String::new()
        };

        let mut sdp_media_info = format!(
            "m={} {} {} {}\r\n{}a=rtpmap:{}",
            self.media_type,
            self.port,
            self.protocol,
            fmts_str,
            bandwidth,
            self.rtpmap.marshal()
        );

        if let Some(fmtp) = &self.fmtp {
            sdp_media_info = format!("{sdp_media_info}a=fmtp:{}", fmtp.marshal());
        }

        if let Some(ctrl) = self.attributes.get("control") {
            sdp_media_info = format!("{sdp_media_info}a=control:{ctrl}\r\n");
        }
        for (k, v) in &self.attributes {
            if k == "control" {
                continue;
            }
            if v.is_empty() {
                sdp_media_info = format!("{sdp_media_info}a={k}\r\n");
            } else {
                sdp_media_info = format!("{sdp_media_info}a={k}:{v}\r\n");
            }
        }

        sdp_media_info
    }
}

impl Unmarshal for Sdp {
    fn unmarshal(raw_data: &str) -> Option<Self> {
        let mut sdp = Sdp {
            raw_string: raw_data.to_string(),
            ..Default::default()
        };
        let mut deferred_fmtp: Vec<(usize, String)> = Vec::new();

        for line in raw_data.split(['\r', '\n']) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            match k {
                "v" => {
                    if let Ok(version) = v.parse::<u16>() {
                        sdp.version = version;
                    }
                }
                "o" => sdp.origin = v.to_string(),
                "s" => sdp.session = v.to_string(),
                "c" => sdp.connection = v.to_string(),
                "t" => sdp.timing = v.to_string(),
                "m" => {
                    if let Some(sdp_media) = SdpMediaInfo::unmarshal(v) {
                        sdp.medias.push(sdp_media);
                    }
                }
                "b" => {
                    if let Some(cur_media) = sdp.medias.last_mut() {
                        cur_media.bandwidth = Bandwidth::unmarshal(v);
                    }
                }
                "a" => {
                    let (attr_name, attr_value) = v.split_once(':').unwrap_or((v, ""));
                    if let Some(media_idx) = sdp.medias.len().checked_sub(1) {
                        let cur_media = &mut sdp.medias[media_idx];
                        if !attr_value.is_empty() {
                            match attr_name {
                                "rtpmap" => {
                                    if let Some(rtpmap) = RtpMap::unmarshal(attr_value) {
                                        cur_media.rtpmap = rtpmap;
                                        continue;
                                    }
                                }
                                "fmtp" => {
                                    if !cur_media.rtpmap.encoding_name.is_empty() {
                                        cur_media.fmtp =
                                            Fmtp::new(&cur_media.rtpmap.encoding_name, attr_value);
                                    } else {
                                        deferred_fmtp.push((media_idx, attr_value.to_string()));
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        cur_media
                            .attributes
                            .insert(attr_name.to_string(), attr_value.to_string());
                    } else {
                        sdp.attributes
                            .insert(attr_name.to_string(), attr_value.to_string());
                    }
                }
                _ => {}
            }
        }

        for (idx, raw_fmtp) in deferred_fmtp {
            let encoding = sdp.medias[idx].rtpmap.encoding_name.clone();
            if !encoding.is_empty() {
                sdp.medias[idx].fmtp = Fmtp::new(&encoding, &raw_fmtp);
            }
        }

        (!sdp.medias.is_empty() || !sdp.origin.is_empty()).then_some(sdp)
    }
}

impl Marshal for Sdp {
    fn marshal(&self) -> String {
        let origin = if self.origin.is_empty() {
            "- 0 1 IN IP4 0.0.0.0"
        } else {
            &self.origin
        };
        let session = if self.session.is_empty() {
            "xiu"
        } else {
            &self.session
        };
        let conn = if self.connection.is_empty() {
            "IN IP4 0.0.0.0"
        } else {
            &self.connection
        };
        let timing = if self.timing.is_empty() {
            "0 0"
        } else {
            &self.timing
        };
        let mut sdp_str = format!(
            "v={}\r\no={origin}\r\ns={session}\r\nc={conn}\r\nt={timing}\r\n",
            self.version
        );
        for (k, v) in &self.attributes {
            if v.is_empty() {
                sdp_str = format!("{sdp_str}a={k}\r\n");
            } else {
                sdp_str = format!("{sdp_str}a={k}:{v}\r\n");
            }
        }
        for media_info in &self.medias {
            sdp_str.push_str(&media_info.marshal());
        }
        sdp_str
    }
}

impl Sdp {
    /// Extracts initial `VideoCodecConfig` / `AudioCodecConfig` from an `ANNOUNCE` or `DESCRIBE` SDP.
    pub fn extract_codec_configs(&self) -> (Option<VideoCodecConfig>, Option<AudioCodecConfig>) {
        let mut video_cfg = None;
        let mut audio_cfg = None;

        for media in &self.medias {
            match media.media_type.as_str() {
                "video" => {
                    if let Some(fmtp) = &media.fmtp {
                        match fmtp {
                            Fmtp::H264(h) if !h.sps.is_empty() && !h.pps.is_empty() => {
                                let (width, height) = parse_h264_sps_dimensions(&h.sps);
                                video_cfg = Some(VideoCodecConfig::H264 {
                                    sps: Bytes::copy_from_slice(&h.sps),
                                    pps: Bytes::copy_from_slice(&h.pps),
                                    width,
                                    height,
                                });
                            }
                            Fmtp::H265(h)
                                if !h.vps.is_empty() && !h.sps.is_empty() && !h.pps.is_empty() =>
                            {
                                let vps = std::str::from_utf8(&h.vps)
                                    .ok()
                                    .and_then(decode_b64_param)
                                    .map(Bytes::from)
                                    .unwrap_or_else(|| Bytes::copy_from_slice(&h.vps));
                                let sps = std::str::from_utf8(&h.sps)
                                    .ok()
                                    .and_then(decode_b64_param)
                                    .map(Bytes::from)
                                    .unwrap_or_else(|| Bytes::copy_from_slice(&h.sps));
                                let pps = std::str::from_utf8(&h.pps)
                                    .ok()
                                    .and_then(decode_b64_param)
                                    .map(Bytes::from)
                                    .unwrap_or_else(|| Bytes::copy_from_slice(&h.pps));
                                let (width, height) = parse_hevc_sps_dimensions(&sps);
                                video_cfg = Some(VideoCodecConfig::H265 {
                                    vps,
                                    sps,
                                    pps,
                                    width,
                                    height,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                "audio" => {
                    let enc = media.rtpmap.encoding_name.to_ascii_lowercase();
                    let rtpmap_rate = media.rtpmap.clock_rate;
                    let rtpmap_ch = media.rtpmap.encoding_param.parse::<u8>().ok();
                    match enc.as_str() {
                        "mpeg4-generic" => {
                            let raw_asc = match &media.fmtp {
                                Some(Fmtp::Mpeg4(m)) if !m.asc.is_empty() => {
                                    Some(Bytes::copy_from_slice(&m.asc))
                                }
                                _ => None,
                            };
                            let asc_info = raw_asc.as_deref().and_then(parse_aac_asc_info);
                            let sample_rate = asc_info
                                .map(|(sr, _)| sr)
                                .or((rtpmap_rate > 0).then_some(rtpmap_rate))
                                .unwrap_or(48_000);
                            let channels = rtpmap_ch
                                .or_else(|| asc_info.map(|(_, ch)| ch))
                                .unwrap_or(2);
                            let asc =
                                raw_asc.unwrap_or_else(|| build_aac_lc_asc(sample_rate, channels));
                            audio_cfg = Some(AudioCodecConfig::Aac {
                                asc,
                                sample_rate,
                                channels,
                            });
                        }
                        "pcma" => {
                            let sample_rate = if rtpmap_rate > 0 { rtpmap_rate } else { 8_000 };
                            let channels = rtpmap_ch.unwrap_or(1);
                            audio_cfg = Some(AudioCodecConfig::G711 {
                                is_alaw: true,
                                sample_rate,
                                channels,
                            });
                        }
                        "pcmu" => {
                            let sample_rate = if rtpmap_rate > 0 { rtpmap_rate } else { 8_000 };
                            let channels = rtpmap_ch.unwrap_or(1);
                            audio_cfg = Some(AudioCodecConfig::G711 {
                                is_alaw: false,
                                sample_rate,
                                channels,
                            });
                        }
                        "opus" => {
                            let sample_rate = if rtpmap_rate > 0 { rtpmap_rate } else { 48_000 };
                            let channels = rtpmap_ch.unwrap_or(2);
                            audio_cfg = Some(AudioCodecConfig::Opus {
                                sample_rate,
                                channels,
                            });
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        (video_cfg, audio_cfg)
    }

    /// Synthesizes a standards-compliant SDP from `TrackCatalog` so streams published via
    /// RTMP, RTSP, or WHIP can all be played over RTSP (`DESCRIBE` + `SETUP` + `PLAY`).
    pub fn from_track_catalog(
        video: Option<&VideoCodecConfig>,
        audio: Option<&AudioCodecConfig>,
    ) -> Self {
        let mut attributes = HashMap::new();
        attributes.insert("control".to_string(), "*".to_string());
        let mut medias = Vec::new();
        let mut stream_idx = 0usize;

        if let Some(v) = video {
            match v {
                VideoCodecConfig::H264 { sps, pps, .. } => {
                    let plid = if sps.len() >= 4 {
                        format!("{:02X}{:02X}{:02X}", sps[1], sps[2], sps[3])
                    } else {
                        "42C01F".to_string()
                    };
                    let mut m_attrs = HashMap::new();
                    m_attrs.insert("control".to_string(), format!("streamid={stream_idx}"));
                    stream_idx += 1;
                    medias.push(SdpMediaInfo {
                        media_type: "video".to_string(),
                        port: 0,
                        protocol: "RTP/AVP".to_string(),
                        fmts: vec![96],
                        bandwidth: None,
                        rtpmap: RtpMap {
                            payload_type: 96,
                            encoding_name: "H264".to_string(),
                            clock_rate: 90_000,
                            encoding_param: String::new(),
                        },
                        fmtp: Some(Fmtp::H264(H264Fmtp {
                            payload_type: 96,
                            packetization_mode: 1,
                            profile_level_id: BytesMut::from(plid.as_str()),
                            sps: BytesMut::from(sps.as_ref()),
                            pps: BytesMut::from(pps.as_ref()),
                        })),
                        attributes: m_attrs,
                    });
                }
                VideoCodecConfig::H265 { vps, sps, pps, .. } => {
                    let mut m_attrs = HashMap::new();
                    m_attrs.insert("control".to_string(), format!("streamid={stream_idx}"));
                    stream_idx += 1;
                    medias.push(SdpMediaInfo {
                        media_type: "video".to_string(),
                        port: 0,
                        protocol: "RTP/AVP".to_string(),
                        fmts: vec![96],
                        bandwidth: None,
                        rtpmap: RtpMap {
                            payload_type: 96,
                            encoding_name: "H265".to_string(),
                            clock_rate: 90_000,
                            encoding_param: String::new(),
                        },
                        fmtp: Some(Fmtp::H265(H265Fmtp {
                            payload_type: 96,
                            vps: BytesMut::from(general_purpose::STANDARD.encode(vps).as_str()),
                            sps: BytesMut::from(general_purpose::STANDARD.encode(sps).as_str()),
                            pps: BytesMut::from(general_purpose::STANDARD.encode(pps).as_str()),
                        })),
                        attributes: m_attrs,
                    });
                }
                VideoCodecConfig::Av1 { seq_header_obu, .. } => {
                    let mut m_attrs = HashMap::new();
                    m_attrs.insert("control".to_string(), format!("streamid={stream_idx}"));
                    stream_idx += 1;
                    let fmtp = parse_sequence_header_obu(seq_header_obu).map(|info| {
                        Fmtp::Av1(Av1Fmtp {
                            payload_type: 96,
                            profile: Some(info.seq_profile),
                            level_idx: Some(info.seq_level_idx_0),
                            tier: Some(info.seq_tier_0),
                        })
                    });
                    medias.push(SdpMediaInfo {
                        media_type: "video".to_string(),
                        port: 0,
                        protocol: "RTP/AVP".to_string(),
                        fmts: vec![96],
                        bandwidth: None,
                        rtpmap: RtpMap {
                            payload_type: 96,
                            encoding_name: "AV1".to_string(),
                            clock_rate: 90_000,
                            encoding_param: String::new(),
                        },
                        fmtp,
                        attributes: m_attrs,
                    });
                }
            }
        }

        if let Some(a) = audio {
            let mut m_attrs = HashMap::new();
            m_attrs.insert("control".to_string(), format!("streamid={stream_idx}"));
            match a {
                AudioCodecConfig::Aac {
                    asc,
                    sample_rate,
                    channels,
                } => {
                    let sr = if *sample_rate > 0 {
                        *sample_rate
                    } else {
                        48_000
                    };
                    let ch = (*channels).max(1);
                    let asc_bytes = if asc.is_empty() {
                        build_aac_lc_asc(sr, ch)
                    } else {
                        asc.clone()
                    };
                    medias.push(SdpMediaInfo {
                        media_type: "audio".to_string(),
                        port: 0,
                        protocol: "RTP/AVP".to_string(),
                        fmts: vec![97],
                        bandwidth: None,
                        rtpmap: RtpMap {
                            payload_type: 97,
                            encoding_name: "MPEG4-GENERIC".to_string(),
                            clock_rate: sr,
                            encoding_param: ch.to_string(),
                        },
                        fmtp: Some(Fmtp::Mpeg4(Mpeg4Fmtp {
                            payload_type: 97,
                            asc: BytesMut::from(asc_bytes.as_ref()),
                            profile_level_id: BytesMut::from("1"),
                            mode: "AAC-hbr".to_string(),
                            size_length: 13,
                            index_length: 3,
                            index_delta_length: 3,
                        })),
                        attributes: m_attrs,
                    });
                }
                AudioCodecConfig::G711 {
                    is_alaw,
                    sample_rate,
                    channels,
                } => {
                    let (pt, name) = if *is_alaw {
                        (8u8, "PCMA")
                    } else {
                        (0u8, "PCMU")
                    };
                    let sr = if *sample_rate > 0 {
                        *sample_rate
                    } else {
                        8_000
                    };
                    let ch = (*channels).max(1);
                    medias.push(SdpMediaInfo {
                        media_type: "audio".to_string(),
                        port: 0,
                        protocol: "RTP/AVP".to_string(),
                        fmts: vec![pt],
                        bandwidth: None,
                        rtpmap: RtpMap {
                            payload_type: u16::from(pt),
                            encoding_name: name.to_string(),
                            clock_rate: sr,
                            encoding_param: ch.to_string(),
                        },
                        fmtp: None,
                        attributes: m_attrs,
                    });
                }
                AudioCodecConfig::Opus { .. } => {
                    // RFC 7587, section 7: the RTP clock rate MUST be 48000 and the number of
                    // channels MUST be 2, whatever the original sample rate and channels are.
                    medias.push(SdpMediaInfo {
                        media_type: "audio".to_string(),
                        port: 0,
                        protocol: "RTP/AVP".to_string(),
                        fmts: vec![111],
                        bandwidth: None,
                        rtpmap: RtpMap {
                            payload_type: 111,
                            encoding_name: "opus".to_string(),
                            clock_rate: 48_000,
                            encoding_param: "2".to_string(),
                        },
                        fmtp: None,
                        attributes: m_attrs,
                    });
                }
            }
        }

        Sdp {
            raw_string: String::new(),
            version: 0,
            origin: "- 0 1 IN IP4 0.0.0.0".to_string(),
            session: "xiu".to_string(),
            connection: "IN IP4 0.0.0.0".to_string(),
            timing: "0 0".to_string(),
            medias,
            attributes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Sdp;
    use crate::global_trait::{Marshal, Unmarshal};

    #[test]
    fn test_parse_sdp() {
        let raw = "v=0\r\n\
            o=- 0 0 IN IP4 127.0.0.1\r\n\
            s=No Name\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            a=tool:libavformat 58.76.100\r\n\
            m=video 0 RTP/AVP 96\r\n\
            b=AS:284\r\n\
            a=rtpmap:96 H264/90000\r\n\
            a=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z2QAHqzZQKAv+XARAAADAAEAAAMAMg8WLZY=,aOvjyyLA; profile-level-id=64001E\r\n\
            a=control:streamid=0\r\n\
            m=audio 0 RTP/AVP 97\r\n\
            b=AS:128\r\n\
            a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
            a=fmtp:97 profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3; config=119056E500\r\n\
            a=control:streamid=1\r\n";

        let sdp = Sdp::unmarshal(raw).unwrap();
        let (vcfg, acfg) = sdp.extract_codec_configs();
        assert!(vcfg.is_some());
        assert!(acfg.is_some());
        let rebuilt = Sdp::from_track_catalog(vcfg.as_ref(), acfg.as_ref());
        let marshaled = rebuilt.marshal();
        let reparsed = Sdp::unmarshal(&marshaled).unwrap();
        assert_eq!(reparsed.medias.len(), 2);
    }

    #[test]
    fn opus_rtpmap_is_always_48000_2() {
        for (sample_rate, channels) in [(48_000, 2), (48_000, 1), (16_000, 1), (44_100, 2)] {
            let cfg = xiu_core::media::AudioCodecConfig::Opus {
                sample_rate,
                channels,
            };
            let sdp = Sdp::from_track_catalog(None, Some(&cfg)).marshal();
            assert!(sdp.contains("a=rtpmap:111 opus/48000/2\r\n"), "{sdp}");
        }
    }
}
