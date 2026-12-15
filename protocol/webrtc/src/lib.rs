pub mod errors;
pub mod rtp;
pub mod session;
pub mod web_ui;
pub mod webrtc;
pub mod whep;
pub mod whip;

use std::collections::HashSet;

use ::webrtc::api::interceptor_registry::register_default_interceptors;
use ::webrtc::api::media_engine::{
    MediaEngine, MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MIME_TYPE_PCMA, MIME_TYPE_PCMU,
};
use ::webrtc::api::setting_engine::SettingEngine;
use ::webrtc::api::{APIBuilder, API};
use ::webrtc::dtls_transport::dtls_role::DTLSRole;
use ::webrtc::interceptor::registry::Registry;
use ::webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use ::webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use ::webrtc::rtp_transceiver::RTCPFeedback;
use xiu_core::media::VideoCodec;

use crate::errors::WebRTCError;

pub const MIME_TYPE_AV1: &str = "video/AV1";

/// Explicitly installs the `ring` CryptoProvider for `rustls` 0.23 so WebRTC DTLS never panics
/// when workspace dependencies unify both `ring` and `aws-lc-rs`.
pub fn install_default_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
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

const DYNAMIC_H264_FALLBACK_PTS: &[u8] = &[96, 97, 98, 99, 100, 101, 112, 113, 114, 115, 117, 122, 124];

/// Builds a `webrtc-rs` API configured for WHIP/WHEP compatibility:
/// - Enables loopback (`127.0.0.1`) host ICE candidates for local OBS / browser workflows.
/// - Sets RFC 5763 answering DTLS role (`passive` unless remote explicitly offered `passive`).
/// - Registers only codecs xiu actually handles (H.264, H.265/HEVC, Opus, PCMU, PCMA) so browser
///   offers listing VP8/VP9/AV1 ahead of H.264 negotiate H.264/H.265 instead of unsupported codecs.
/// - Dynamically registers any custom H.264 `fmtp` lines present in the incoming SDP offer so
///   browser / OBS encoders are never rejected with `m=video 0`.
pub(crate) fn build_webrtc_api(offer: &RTCSessionDescription) -> Result<API, WebRTCError> {
    build_webrtc_api_with_hint(offer, None)
}

pub(crate) fn build_webrtc_api_for_whep(
    offer: &RTCSessionDescription,
    video_codec: Option<VideoCodec>,
) -> Result<API, WebRTCError> {
    build_webrtc_api_with_hint(offer, video_codec)
}

fn build_webrtc_api_with_hint(
    offer: &RTCSessionDescription,
    whep_video_codec: Option<VideoCodec>,
) -> Result<API, WebRTCError> {
    install_default_crypto_provider();

    let mut media_engine = MediaEngine::default();

    for codec in [
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: Vec::new(),
            },
            payload_type: 111,
            ..Default::default()
        },
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_PCMU.to_owned(),
                clock_rate: 8_000,
                channels: 0,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: Vec::new(),
            },
            payload_type: 0,
            ..Default::default()
        },
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_PCMA.to_owned(),
                clock_rate: 8_000,
                channels: 0,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: Vec::new(),
            },
            payload_type: 8,
            ..Default::default()
        },
    ] {
        media_engine.register_codec(codec, RTPCodecType::Audio)?;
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

    for &(pt, fmtp) in SUPPORTED_H264_PROFILES {
        media_engine.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: fmtp.to_owned(),
                    rtcp_feedback: video_rtcp_feedback.clone(),
                },
                payload_type: pt,
                ..Default::default()
            },
            RTPCodecType::Video,
        )?;
    }

    media_engine.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_HEVC.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: video_rtcp_feedback.clone(),
            },
            payload_type: 126,
            ..Default::default()
        },
        RTPCodecType::Video,
    )?;

    let mut answering_role = DTLSRole::Server;
    if let Ok(parsed) = offer.unmarshal() {
        let mut seen_fmtps: HashSet<String> = SUPPORTED_H264_PROFILES
            .iter()
            .map(|(_, f)| (*f).to_ascii_lowercase())
            .collect();
        let mut next_pt_idx = 0usize;

        for md in &parsed.media_descriptions {
            for attr in &md.attributes {
                if attr.key == "setup" && attr.value.as_deref() == Some("passive") {
                    answering_role = DTLSRole::Client;
                }
            }
            if !md.media_name.media.eq_ignore_ascii_case("video") {
                continue;
            }
            let mut pt_to_codec: std::collections::HashMap<&str, String> =
                std::collections::HashMap::new();
            let mut h264_pts: HashSet<&str> = HashSet::new();
            let mut av1_pts: Vec<(u8, String)> = Vec::new();
            for attr in &md.attributes {
                if attr.key.eq_ignore_ascii_case("rtpmap") {
                    if let Some(val) = &attr.value {
                        if let Some((pt, codec)) = val.split_once(char::is_whitespace) {
                            let codec_lower = codec.trim().to_ascii_lowercase();
                            pt_to_codec.insert(pt.trim(), codec_lower.clone());
                            if codec_lower.starts_with("h264/") {
                                h264_pts.insert(pt.trim());
                            } else if codec_lower.starts_with("av1/") {
                                if let Ok(pt_num) = pt.trim().parse::<u8>() {
                                    av1_pts.push((pt_num, String::new()));
                                }
                            }
                        }
                    }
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
                if let Ok(pt_num) = pt.trim().parse::<u8>() {
                    for (apt, afmtp) in &mut av1_pts {
                        if *apt == pt_num {
                            *afmtp = fmtp_line.trim().to_owned();
                        }
                    }
                }
                if !h264_pts.contains(pt.trim()) {
                    continue;
                }
                let fmtp_trimmed = fmtp_line.trim();
                let key = fmtp_trimmed.to_ascii_lowercase();
                if !fmtp_trimmed.is_empty()
                    && seen_fmtps.insert(key)
                    && next_pt_idx < DYNAMIC_H264_FALLBACK_PTS.len()
                {
                    let dyn_pt = DYNAMIC_H264_FALLBACK_PTS[next_pt_idx];
                    next_pt_idx += 1;
                    media_engine.register_codec(
                        RTCRtpCodecParameters {
                            capability: RTCRtpCodecCapability {
                                mime_type: MIME_TYPE_H264.to_owned(),
                                clock_rate: 90_000,
                                channels: 0,
                                sdp_fmtp_line: fmtp_trimmed.to_owned(),
                                rtcp_feedback: video_rtcp_feedback.clone(),
                            },
                            payload_type: dyn_pt,
                            ..Default::default()
                        },
                        RTPCodecType::Video,
                    )?;
                }
            }

            // Decide whether to register AV1 on this PeerConnection:
            // - WHEP: register whenever the source stream is AV1;
            // - WHIP: register only when AV1 is explicitly the #1 preferred video codec in the offer
            //   (e.g. OBS AV1 WHIP or `setCodecPreferences([AV1])`) OR when neither H.264 nor H.265 is offered,
            //   preserving H.264 negotiation for default Chrome multi-codec offers (`[VP8, VP9, AV1, H264]`).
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
                if av1_pts.is_empty() {
                    av1_pts.push((45, String::new()));
                }
                for (pt_num, fmtp_str) in av1_pts {
                    media_engine.register_codec(
                        RTCRtpCodecParameters {
                            capability: RTCRtpCodecCapability {
                                mime_type: MIME_TYPE_AV1.to_owned(),
                                clock_rate: 90_000,
                                channels: 0,
                                sdp_fmtp_line: fmtp_str,
                                rtcp_feedback: video_rtcp_feedback.clone(),
                            },
                            payload_type: pt_num,
                            ..Default::default()
                        },
                        RTPCodecType::Video,
                    )?;
                }
            }
        }
    }

    let mut setting_engine = SettingEngine::default();
    setting_engine.set_include_loopback_candidate(true);
    let _ = setting_engine.set_answering_dtls_role(answering_role);

    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    Ok(APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build())
}
