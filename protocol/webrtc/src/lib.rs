pub mod errors;
pub mod rtp;
pub mod session;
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

use crate::errors::WebRTCError;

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
            let mut h264_pts: HashSet<&str> = HashSet::new();
            for attr in &md.attributes {
                if attr.key.eq_ignore_ascii_case("rtpmap") {
                    if let Some(val) = &attr.value {
                        if let Some((pt, codec)) = val.split_once(char::is_whitespace) {
                            if codec.trim().to_ascii_lowercase().starts_with("h264/") {
                                h264_pts.insert(pt.trim());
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
