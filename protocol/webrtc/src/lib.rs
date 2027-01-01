pub mod errors;
pub mod session;
pub mod udp_mux;
pub mod web_ui;
pub mod webrtc;
pub mod whep;
pub mod whip;

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::RwLock;
use rtc::crypto::{RTCCrypto, RTCCryptoProvider, SignatureScheme};
use rtc::dtls::cipher_suite::CipherSuiteId;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{NackResponderBuilder, Registry, SenderReportBuilder, Slot};
use rtc::peer_connection::certificate::{CertificateParams, RTCCertificate};
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{
    MediaEngine, MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MIME_TYPE_PCMA, MIME_TYPE_PCMU,
};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCDtlsRole, RTCIceCandidate, RTCIceCandidateInit,
};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind,
};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use xiu_core::media::VideoCodec;

use crate::errors::WebRTCError;
use crate::udp_mux::{
    InboundDatagram, SessionMuxHandle, UdpMuxRouter, INGEST_SESSION_CHANNEL_CAPACITY,
    SESSION_CHANNEL_CAPACITY,
};

pub const MIME_TYPE_AV1: &str = "video/AV1";

#[derive(Debug, Clone)]
pub struct WebRtcServerConfig {
    pub tcp_addr: SocketAddr,
    pub udp_addr: SocketAddr,
    pub public_ips: Vec<IpAddr>,
}

impl WebRtcServerConfig {
    pub fn single_port(addr: SocketAddr) -> Self {
        Self {
            tcp_addr: addr,
            udp_addr: addr,
            public_ips: Vec::new(),
        }
    }

    pub fn with_udp_addr(mut self, udp_addr: SocketAddr) -> Self {
        self.udp_addr = udp_addr;
        self
    }

    pub fn with_public_ips(mut self, public_ips: Vec<IpAddr>) -> Self {
        self.public_ips = public_ips;
        self
    }
}

/// Shared server-wide resources reused across all WHIP/WHEP sessions:
/// - Single `UdpMuxRouter` bound to the WebRTC UDP media port;
/// - Pre-generated ECDSA P-256 `RTCCertificate` (eliminating per-session keygen overhead);
/// - Unified `ring` `RTCCryptoProvider`.
pub struct SharedWebRtcContext {
    mux: Arc<UdpMuxRouter>,
    crypto: Arc<dyn RTCCryptoProvider>,
    certificate: RwLock<RTCCertificate>,
}

impl SharedWebRtcContext {
    pub fn new(udp_socket: Arc<UdpSocket>, public_ips: Vec<IpAddr>) -> io::Result<Arc<Self>> {
        let crypto = rtc::crypto::default_provider()
            .map_err(|e| io::Error::other(format!("rtc crypto provider error: {e}")))?;
        let cert = generate_ecdsa_certificate(crypto.crypto())
            .map_err(|e| io::Error::other(format!("webrtc ecdsa certificate error: {e}")))?;
        let mux = UdpMuxRouter::new(udp_socket, public_ips, Arc::clone(&crypto))?;
        Ok(Arc::new(Self {
            mux,
            crypto,
            certificate: RwLock::new(cert),
        }))
    }

    #[inline]
    pub fn mux(&self) -> &Arc<UdpMuxRouter> {
        &self.mux
    }

    pub fn valid_certificate(&self) -> Result<RTCCertificate, WebRTCError> {
        let now = SystemTime::now();
        {
            let guard = self.certificate.read();
            if guard.expires.duration_since(now).unwrap_or(Duration::ZERO)
                >= Duration::from_secs(3600)
            {
                return Ok(guard.clone());
            }
        }
        let mut guard = self.certificate.write();
        if guard.expires.duration_since(now).unwrap_or(Duration::ZERO) < Duration::from_secs(3600) {
            *guard = generate_ecdsa_certificate(self.crypto.crypto())?;
        }
        Ok(guard.clone())
    }

    pub(crate) fn build_peer_connection(
        &self,
        offer: &RTCSessionDescription,
        whep_video_codec: Option<VideoCodec>,
        now: Instant,
    ) -> Result<RTCPeerConnection, WebRTCError> {
        let (mut media_engine, answering_role) =
            build_media_engine_for_offer(offer, whep_video_codec)?;
        let registry = if whep_video_codec.is_some() {
            // Send-only WHEP: use a compact 256-packet NACK retransmission buffer (~4x less RSS
            // than the default 1024-packet buffer) plus Sender Reports, skipping inbound-only
            // NackGenerator / ReceiverReport / TWCC overhead.
            Registry::new()
                .with(
                    Slot::NackResponder,
                    NackResponderBuilder::new().with_size(256).build(),
                )
                .with(Slot::SenderReport, SenderReportBuilder::new().build())
        } else {
            register_default_interceptors(Registry::new(), &mut media_engine)?
        };

        let setting_engine = SettingEngineBuilder::new()
            .with_crypto_provider(Arc::clone(&self.crypto))
            .with_lite(true)
            .with_include_loopback_candidate(true)
            .with_answering_dtls_role(answering_role)
            .with_dtls_cipher_suites(ecdsa_dtls_cipher_suites())
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .build();

        let config = RTCConfigurationBuilder::new()
            .with_certificates(vec![self.valid_certificate()?])
            .build();

        Ok(RTCPeerConnectionBuilder::new()
            .with_configuration(config)
            .with_media_engine(media_engine)
            .with_setting_engine(setting_engine)
            .with_interceptor_registry(registry)
            .build(now)?)
    }

    /// Injects local Host Candidates + end-of-gathering sentinel, creates and applies the SDP
    /// Answer synchronously (`< 1ms`), and registers `(local_ufrag, local_pwd)` in `UdpMuxRouter`
    /// BEFORE the HTTP `201 Created` response is sent.
    pub(crate) fn finalize_answer_and_register_mux(
        &self,
        pc: &mut RTCPeerConnection,
        signaling_local_ip: Option<IpAddr>,
        is_ingest: bool,
        now: Instant,
    ) -> Result<
        (
            RTCSessionDescription,
            SessionMuxHandle,
            mpsc::Receiver<InboundDatagram>,
        ),
        WebRTCError,
    > {
        let candidates = self.mux.host_candidates_for(signaling_local_ip);
        inject_host_candidates(pc, &candidates)?;
        let answer = pc.create_answer(None)?;
        pc.set_local_description(now, answer)?;
        pc.add_local_candidate(RTCIceCandidateInit::default())?;

        let local_desc = pc
            .local_description()
            .ok_or(WebRTCError::MissingLocalDescription)?;
        let (ufrag, pwd) = extract_ice_credentials(&local_desc)?;
        let cap = if is_ingest {
            INGEST_SESSION_CHANNEL_CAPACITY
        } else {
            SESSION_CHANNEL_CAPACITY
        };
        let (mux_handle, udp_rx) =
            self.mux
                .register_session_with_capacity(ufrag, pwd, candidates, cap)?;
        Ok((local_desc, mux_handle, udp_rx))
    }
}

pub fn generate_ecdsa_certificate(crypto: &dyn RTCCrypto) -> Result<RTCCertificate, WebRTCError> {
    let params = CertificateParams::new(vec!["xiu.webrtc.local".to_owned()])
        .map_err(|e| WebRTCError::Rtc(rtc::shared::error::Error::Other(e.to_string())))?;
    Ok(RTCCertificate::generate(
        crypto,
        SignatureScheme::EcdsaP256Sha256,
        params,
    )?)
}

pub fn ecdsa_dtls_cipher_suites() -> Vec<CipherSuiteId> {
    vec![
        CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256,
        CipherSuiteId::Tls_Ecdhe_Ecdsa_With_ChaCha20_Poly1305_Sha256,
        CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_256_Cbc_Sha,
    ]
}

pub fn inject_host_candidates(
    pc: &mut RTCPeerConnection,
    candidates: &[SocketAddr],
) -> Result<(), WebRTCError> {
    for &addr in candidates {
        let host = CandidateHostConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: addr.ip().to_string(),
                port: addr.port(),
                component: 1,
                ..Default::default()
            },
            ..Default::default()
        }
        .new_candidate_host()?;
        let init = RTCIceCandidate::from(&host).to_json()?;
        pc.add_local_candidate(init)?;
    }
    pc.add_local_candidate(RTCIceCandidateInit::default())?;
    Ok(())
}

pub fn extract_ice_credentials(
    desc: &RTCSessionDescription,
) -> Result<(String, String), WebRTCError> {
    let parsed = desc.unmarshal()?;
    let mut ufrag = None;
    let mut pwd = None;

    for attr in &parsed.attributes {
        if ufrag.is_none() && attr.key.eq_ignore_ascii_case("ice-ufrag") {
            ufrag = attr
                .value
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        } else if pwd.is_none() && attr.key.eq_ignore_ascii_case("ice-pwd") {
            pwd = attr
                .value
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    for md in &parsed.media_descriptions {
        for attr in &md.attributes {
            if ufrag.is_none() && attr.key.eq_ignore_ascii_case("ice-ufrag") {
                ufrag = attr
                    .value
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            } else if pwd.is_none() && attr.key.eq_ignore_ascii_case("ice-pwd") {
                pwd = attr
                    .value
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
        }
        if ufrag.is_some() && pwd.is_some() {
            break;
        }
    }

    match (ufrag, pwd) {
        (Some(u), Some(p)) => Ok((u, p)),
        _ => Err(WebRTCError::MissingLocalDescription),
    }
}

const SUPPORTED_H264_PROFILES: &[(u8, &str)] = &[
    // Baseline / Constrained Baseline (standard WebRTC defaults)
    (
        102,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
    ),
    (
        127,
        "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f",
    ),
    (
        125,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
    ),
    (
        108,
        "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f",
    ),
    // High Profile (Chrome / Safari / OBS hardware encoders)
    (
        123,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032",
    ),
    (
        118,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640028",
    ),
    (
        119,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640029",
    ),
    (
        120,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64002a",
    ),
    (
        121,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640033",
    ),
    // Main Profile (OBS x264 / Apple VT / NVENC)
    (
        103,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f",
    ),
    (
        104,
        "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=4d001f",
    ),
    (
        105,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d401f",
    ),
    (
        106,
        "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=4d401f",
    ),
    // Constrained High Profile (Apple VT / NVENC)
    (
        107,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f",
    ),
    // Baseline constraint variants
    (
        109,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42c01f",
    ),
    (
        110,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42801f",
    ),
];

const DYNAMIC_FALLBACK_PTS: &[u8] = &[96, 97, 98, 99, 100, 101, 112, 113, 114, 115, 117, 122, 124];

fn build_media_engine_for_offer(
    offer: &RTCSessionDescription,
    whep_video_codec: Option<VideoCodec>,
) -> Result<(MediaEngine, RTCDtlsRole), WebRTCError> {
    let mut media_engine = MediaEngine::default();
    let mut used_pts: HashSet<u8> = HashSet::new();

    media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: Vec::new(),
            },
            payload_type: 111,
        },
        RtpCodecKind::Audio,
    )?;
    used_pts.insert(111);

    if whep_video_codec.is_none() {
        for (pt, mime) in [(0u8, MIME_TYPE_PCMU), (8u8, MIME_TYPE_PCMA)] {
            media_engine.register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: RTCRtpCodec {
                        mime_type: mime.to_owned(),
                        clock_rate: 8_000,
                        channels: 0,
                        sdp_fmtp_line: String::new(),
                        rtcp_feedback: Vec::new(),
                    },
                    payload_type: pt,
                },
                RtpCodecKind::Audio,
            )?;
            used_pts.insert(pt);
        }
    }

    let video_rtcp_feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: "fir".to_owned(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
    ];

    let register_h264 = matches!(whep_video_codec, None | Some(VideoCodec::H264));
    let register_hevc = matches!(whep_video_codec, None | Some(VideoCodec::H265));

    if register_h264 {
        for &(pt, fmtp) in SUPPORTED_H264_PROFILES {
            media_engine.register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_H264.to_owned(),
                        clock_rate: 90_000,
                        channels: 0,
                        sdp_fmtp_line: fmtp.to_owned(),
                        rtcp_feedback: video_rtcp_feedback.clone(),
                    },
                    payload_type: pt,
                },
                RtpCodecKind::Video,
            )?;
            used_pts.insert(pt);
        }
    }

    if register_hevc {
        media_engine.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_HEVC.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: video_rtcp_feedback.clone(),
                },
                payload_type: 126,
            },
            RtpCodecKind::Video,
        )?;
        used_pts.insert(126);
    }

    let mut answering_role = RTCDtlsRole::Server;
    let parsed_opt = offer.unmarshal().ok();

    if let Some(parsed) = parsed_opt {
        for attr in &parsed.attributes {
            if attr.key == "setup" && attr.value.as_deref() == Some("passive") {
                answering_role = RTCDtlsRole::Client;
            }
        }

        let mut seen_h264_fmtps: HashSet<String> = SUPPORTED_H264_PROFILES
            .iter()
            .map(|(_, f)| (*f).to_ascii_lowercase())
            .collect();
        let mut seen_hevc_fmtps: HashSet<String> = HashSet::from([String::new()]);

        for md in &parsed.media_descriptions {
            for attr in &md.attributes {
                if attr.key == "setup" && attr.value.as_deref() == Some("passive") {
                    answering_role = RTCDtlsRole::Client;
                }
            }
            if !md.media_name.media.eq_ignore_ascii_case("video") {
                continue;
            }

            let mut pt_to_codec: HashMap<&str, String> = HashMap::new();
            let mut h264_pts: HashSet<&str> = HashSet::new();
            let mut hevc_pts: HashSet<&str> = HashSet::new();
            let mut av1_pts: Vec<(u8, String)> = Vec::new();

            for attr in &md.attributes {
                if attr.key.eq_ignore_ascii_case("rtpmap") {
                    if let Some(val) = &attr.value {
                        if let Some((pt, codec)) = val.split_once(char::is_whitespace) {
                            let codec_lower = codec.trim().to_ascii_lowercase();
                            pt_to_codec.insert(pt.trim(), codec_lower.clone());
                            if codec_lower.starts_with("h264/") {
                                h264_pts.insert(pt.trim());
                            } else if codec_lower.starts_with("h265/")
                                || codec_lower.starts_with("hevc/")
                            {
                                hevc_pts.insert(pt.trim());
                            } else if codec_lower.starts_with("av1/") {
                                if let Ok(pt_num) = pt.trim().parse::<u8>() {
                                    av1_pts.push((pt_num, String::new()));
                                }
                            }
                        }
                    }
                }
            }

            let ordered_primary_codecs: Vec<&str> = md
                .media_name
                .formats
                .iter()
                .filter_map(|fmt| pt_to_codec.get(fmt.as_str()).map(String::as_str))
                .filter(|c| {
                    !c.starts_with("rtx/") && !c.starts_with("red/") && !c.starts_with("ulpfec/")
                })
                .collect();
            let first_is_av1 = ordered_primary_codecs
                .first()
                .is_some_and(|c| c.starts_with("av1/"));
            let has_h264_or_hevc = ordered_primary_codecs.iter().any(|c| {
                c.starts_with("h264/") || c.starts_with("h265/") || c.starts_with("hevc/")
            });
            let enable_av1 = match whep_video_codec {
                Some(VideoCodec::Av1) => true,
                Some(_) => false,
                None => !av1_pts.is_empty() && (first_is_av1 || !has_h264_or_hevc),
            };

            if enable_av1 {
                for &(pt_num, _) in &av1_pts {
                    used_pts.insert(pt_num);
                }
            }

            for attr in &md.attributes {
                if !attr.key.eq_ignore_ascii_case("fmtp") {
                    continue;
                }
                let Some(val) = &attr.value else {
                    continue;
                };
                let Some((pt, fmtp_line)) = val.split_once(char::is_whitespace) else {
                    continue;
                };
                let fmtp_trimmed = fmtp_line.trim();
                if let Ok(pt_num) = pt.trim().parse::<u8>() {
                    for (apt, afmtp) in &mut av1_pts {
                        if *apt == pt_num {
                            *afmtp = fmtp_trimmed.to_owned();
                        }
                    }
                }
                if register_h264 && h264_pts.contains(pt.trim()) && !fmtp_trimmed.is_empty() {
                    let key = fmtp_trimmed.to_ascii_lowercase();
                    if seen_h264_fmtps.insert(key) {
                        if let Some(&dyn_pt) =
                            DYNAMIC_FALLBACK_PTS.iter().find(|p| !used_pts.contains(p))
                        {
                            used_pts.insert(dyn_pt);
                            media_engine.register_codec(
                                RTCRtpCodecParameters {
                                    rtp_codec: RTCRtpCodec {
                                        mime_type: MIME_TYPE_H264.to_owned(),
                                        clock_rate: 90_000,
                                        channels: 0,
                                        sdp_fmtp_line: fmtp_trimmed.to_owned(),
                                        rtcp_feedback: video_rtcp_feedback.clone(),
                                    },
                                    payload_type: dyn_pt,
                                },
                                RtpCodecKind::Video,
                            )?;
                        }
                    }
                } else if register_hevc && hevc_pts.contains(pt.trim()) && !fmtp_trimmed.is_empty()
                {
                    let key = fmtp_trimmed.to_ascii_lowercase();
                    if seen_hevc_fmtps.insert(key) {
                        if let Some(&dyn_pt) =
                            DYNAMIC_FALLBACK_PTS.iter().find(|p| !used_pts.contains(p))
                        {
                            used_pts.insert(dyn_pt);
                            media_engine.register_codec(
                                RTCRtpCodecParameters {
                                    rtp_codec: RTCRtpCodec {
                                        mime_type: MIME_TYPE_HEVC.to_owned(),
                                        clock_rate: 90_000,
                                        channels: 0,
                                        sdp_fmtp_line: fmtp_trimmed.to_owned(),
                                        rtcp_feedback: video_rtcp_feedback.clone(),
                                    },
                                    payload_type: dyn_pt,
                                },
                                RtpCodecKind::Video,
                            )?;
                        }
                    }
                }
            }

            if enable_av1 {
                if av1_pts.is_empty() {
                    let fallback_pt = if used_pts.contains(&45) { 49 } else { 45 };
                    av1_pts.push((fallback_pt, String::new()));
                }
                for (pt_num, fmtp_str) in av1_pts {
                    media_engine.register_codec(
                        RTCRtpCodecParameters {
                            rtp_codec: RTCRtpCodec {
                                mime_type: MIME_TYPE_AV1.to_owned(),
                                clock_rate: 90_000,
                                channels: 0,
                                sdp_fmtp_line: fmtp_str,
                                rtcp_feedback: video_rtcp_feedback.clone(),
                            },
                            payload_type: pt_num,
                        },
                        RtpCodecKind::Video,
                    )?;
                }
            }
        }
    }

    Ok((media_engine, answering_role))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn renews_expired_certificate_and_reuses_valid_replacement() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ctx = SharedWebRtcContext::new(Arc::new(socket), vec![]).unwrap();
        ctx.certificate.write().expires = SystemTime::UNIX_EPOCH;
        let expires = ctx.valid_certificate().unwrap().expires;
        assert!(expires > SystemTime::now() + Duration::from_secs(3600));
        assert_eq!(ctx.valid_certificate().unwrap().expires, expires);
        ctx.mux().close();
    }

    #[test]
    fn passive_video_offer_supports_av1_fallback_without_payload_advertisement() {
        let offer = RTCSessionDescription::offer(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=setup:passive\r\na=rtpmap:96 H264/90000\r\na=fmtp:96\r\n".into(),
        ).unwrap();
        let (_, role) = build_media_engine_for_offer(&offer, Some(VideoCodec::Av1)).unwrap();
        assert_eq!(role, RTCDtlsRole::Client);
    }
}
