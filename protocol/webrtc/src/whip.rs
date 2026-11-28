use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use parking_lot::Mutex;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::track::track_remote::TrackRemote;

use xiu_codec::h264::parse_sps_dimensions;
use xiu_core::hub::{Hub, PublisherGuard};
use xiu_core::io::TimelineNormalizer;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodecConfig,
};
use xiu_core::ring::{GopRingBuffer, DEFAULT_RING_CAPACITY};

use crate::errors::WebRTCError;
use crate::install_default_crypto_provider;
use crate::rtp::{H264RtpDepacketizer, H265RtpDepacketizer};

pub struct WhipHandle {
    pub peer_connection: Arc<RTCPeerConnection>,
    publisher: Arc<Mutex<Option<PublisherGuard>>>,
}

impl WhipHandle {
    pub async fn close(&self) {
        let _ = self.publisher.lock().take();
        let _ = self.peer_connection.close().await;
    }
}

struct OfferMediaSummary {
    media_kinds: Vec<RTPCodecType>,
    sprop_sps_pps: Option<(Bytes, Bytes)>,
    opus_channels: Option<u8>,
}

fn inspect_whip_offer(offer: &RTCSessionDescription) -> Result<OfferMediaSummary, WebRTCError> {
    let parsed = offer.unmarshal()?;
    let mut media_kinds = Vec::with_capacity(parsed.media_descriptions.len());
    let mut sprop_sps_pps = None;
    let mut opus_channels = None;

    for md in &parsed.media_descriptions {
        let inactive = md.attributes.iter().any(|a| a.key == "inactive");
        match md.media_name.media.to_ascii_lowercase().as_str() {
            "video" => {
                media_kinds.push(RTPCodecType::Video);
                if !inactive && sprop_sps_pps.is_none() {
                    sprop_sps_pps = extract_sprop_sps_pps(&md.attributes);
                }
            }
            "audio" => {
                media_kinds.push(RTPCodecType::Audio);
                if !inactive && opus_channels.is_none() {
                    opus_channels = extract_opus_channels(&md.attributes);
                }
            }
            _ => {}
        }
    }

    Ok(OfferMediaSummary {
        media_kinds,
        sprop_sps_pps,
        opus_channels,
    })
}

fn extract_opus_channels(attrs: &[webrtc::sdp::description::common::Attribute]) -> Option<u8> {
    for attr in attrs {
        if !attr.key.eq_ignore_ascii_case("rtpmap") {
            continue;
        }
        let Some(val) = &attr.value else {
            continue;
        };
        let Some((_, encoding)) = val.split_once(char::is_whitespace) else {
            continue;
        };
        let mut parts = encoding.trim().split('/');
        let codec_name = parts.next().unwrap_or("");
        if codec_name.eq_ignore_ascii_case("opus") {
            let _clock = parts.next();
            let ch = parts
                .next()
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(2)
                .clamp(1, 2);
            return Some(ch);
        }
    }
    None
}

fn extract_sprop_sps_pps(
    attrs: &[webrtc::sdp::description::common::Attribute],
) -> Option<(Bytes, Bytes)> {
    let b64 = base64::engine::general_purpose::STANDARD;
    for attr in attrs {
        if !attr.key.eq_ignore_ascii_case("fmtp") {
            continue;
        }
        let Some(val) = &attr.value else {
            continue;
        };
        let params = val
            .split_once(char::is_whitespace)
            .map(|x| x.1)
            .unwrap_or(val);
        for kv in params.split(';') {
            let Some((k, v)) = kv.trim().split_once('=') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("sprop-parameter-sets") {
                let mut parts = v.trim().split(',');
                let sps = b64.decode(parts.next()?.trim()).ok()?;
                let pps = b64.decode(parts.next()?.trim()).ok()?;
                if !sps.is_empty() && !pps.is_empty() {
                    return Some((Bytes::from(sps), Bytes::from(pps)));
                }
            }
        }
    }
    None
}

pub async fn start_whip(
    hub: &Arc<Hub>,
    key: StreamKey,
    offer: RTCSessionDescription,
    remote_addr: Option<&str>,
    on_closed: impl FnOnce() + Send + 'static,
) -> Result<(RTCSessionDescription, Arc<WhipHandle>), WebRTCError> {
    install_default_crypto_provider();

    let summary = inspect_whip_offer(&offer)?;
    if summary.media_kinds.is_empty() {
        return Err(WebRTCError::BadRequest(
            "sdp offer contains no audio/video media",
        ));
    }

    let guard = hub
        .publish(key.clone(), "webrtc", DEFAULT_RING_CAPACITY, remote_addr)
        .await?;
    let ring = Arc::clone(&guard.stream.ring);

    if let Some((sps, pps)) = &summary.sprop_sps_pps {
        let (width, height) = parse_sps_dimensions(sps);
        ring.set_video_config(VideoCodecConfig::H264 {
            sps: sps.clone(),
            pps: pps.clone(),
            width,
            height,
        });
    }
    if let Some(channels) = summary.opus_channels {
        ring.set_audio_config(AudioCodecConfig::Opus {
            sample_rate: 48_000,
            channels,
        });
    }

    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    let api = APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build();

    let peer_connection = Arc::new(api.new_peer_connection(RTCConfiguration::default()).await?);

    for kind in &summary.media_kinds {
        peer_connection
            .add_transceiver_from_kind(
                *kind,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await?;
    }

    let sprop_seed = summary.sprop_sps_pps.clone();
    let ring_for_tracks = Arc::clone(&ring);
    let weak_pc = Arc::downgrade(&peer_connection);
    peer_connection.on_track(Box::new(move |track, _, _| {
        let ring_track = Arc::clone(&ring_for_tracks);
        let pc_weak = weak_pc.clone();
        let sprop = sprop_seed.clone();
        tokio::spawn(async move {
            run_whip_remote_track(track, pc_weak, ring_track, sprop).await;
        });
        Box::pin(async {})
    }));

    let stream_cancel = Arc::clone(&guard.stream);
    let publisher_slot = Arc::new(Mutex::new(Some(guard)));
    let handle = Arc::new(WhipHandle {
        peer_connection: Arc::clone(&peer_connection),
        publisher: Arc::clone(&publisher_slot),
    });

    let on_closed_slot = Arc::new(Mutex::new(Some(on_closed)));
    let handle_kick = Arc::downgrade(&handle);
    let on_closed_kick = Arc::clone(&on_closed_slot);
    tokio::spawn(async move {
        stream_cancel.cancelled().await;
        if let Some(h) = handle_kick.upgrade() {
            h.close().await;
        }
        if let Some(f) = on_closed_kick.lock().take() {
            f();
        }
    });
    let handle_weak = Arc::downgrade(&handle);
    peer_connection.on_peer_connection_state_change(Box::new(
        move |state: RTCPeerConnectionState| {
            log::debug!("whip peer connection state ({key}): {state}");
            if matches!(
                state,
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
            ) {
                let cb = on_closed_slot.lock().take();
                let h_opt = handle_weak.upgrade();
                tokio::spawn(async move {
                    if let Some(h) = h_opt {
                        h.close().await;
                    }
                    if let Some(f) = cb {
                        f();
                    }
                });
            }
            Box::pin(async {})
        },
    ));

    peer_connection.set_remote_description(offer).await?;
    let answer = peer_connection.create_answer(None).await?;
    let mut gather_complete = peer_connection.gathering_complete_promise().await;
    peer_connection.set_local_description(answer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(3), gather_complete.recv()).await;

    let local_desc = peer_connection
        .local_description()
        .await
        .ok_or(WebRTCError::MissingLocalDescription)?;

    log::info!(
        "whip publish active for stream: {}",
        handle.publisher_key_or_empty()
    );
    Ok((local_desc, handle))
}

impl WhipHandle {
    fn publisher_key_or_empty(&self) -> String {
        self.publisher
            .lock()
            .as_ref()
            .map(|g| g.stream.key.to_string())
            .unwrap_or_default()
    }
}

async fn run_whip_remote_track(
    track: Arc<TrackRemote>,
    pc_weak: std::sync::Weak<RTCPeerConnection>,
    ring: Arc<GopRingBuffer>,
    sprop: Option<(Bytes, Bytes)>,
) {
    let cap = track.codec().capability;
    let mime = cap.mime_type.to_ascii_lowercase();
    let clock_rate = cap.clock_rate;

    if mime.starts_with("video/") {
        let media_ssrc = track.ssrc();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            loop {
                let Some(pc) = pc_weak.upgrade() else {
                    break;
                };
                if pc
                    .write_rtcp(&[Box::new(PictureLossIndication {
                        sender_ssrc: 0,
                        media_ssrc,
                    })])
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });

        if mime == "video/h265" || mime == "video/hevc" {
            let mut depkt = H265RtpDepacketizer::new(clock_rate);
            while let Ok((pkt, _)) = track.read_rtp().await {
                depkt.push_rtp(&pkt, &ring);
            }
            depkt.flush_au(&ring);
        } else {
            let mut depkt = H264RtpDepacketizer::new(clock_rate);
            if let Some((sps, pps)) = sprop {
                depkt.seed_sps_pps(sps, pps, &ring);
            }
            while let Ok((pkt, _)) = track.read_rtp().await {
                depkt.push_rtp(&pkt, &ring);
            }
            depkt.flush_au(&ring);
        }
    } else if mime == "audio/opus" {
        let ch = if cap.channels == 1 { 1 } else { 2 };
        ring.set_audio_config(AudioCodecConfig::Opus {
            sample_rate: 48_000,
            channels: ch,
        });
        let mut norm = TimelineNormalizer::new();
        let rate = if clock_rate > 0 { clock_rate } else { 48_000 };
        while let Ok((pkt, _)) = track.read_rtp().await {
            if pkt.payload.is_empty() {
                continue;
            }
            let ts_us = norm.normalize_monotonic(pkt.header.timestamp, rate);
            ring.push(Arc::new(MediaFrame {
                dts_us: ts_us,
                pts_us: ts_us,
                payload: FramePayload::Audio {
                    codec: AudioCodec::Opus,
                    data: pkt.payload,
                },
            }));
        }
    } else if mime == "audio/pcma" || mime == "audio/pcmu" {
        let is_alaw = mime == "audio/pcma";
        let codec = if is_alaw {
            AudioCodec::Pcma
        } else {
            AudioCodec::Pcmu
        };
        let rate = if clock_rate > 0 { clock_rate } else { 8_000 };
        ring.set_audio_config(AudioCodecConfig::G711 {
            is_alaw,
            sample_rate: rate,
            channels: 1,
        });
        let mut norm = TimelineNormalizer::new();
        while let Ok((pkt, _)) = track.read_rtp().await {
            if pkt.payload.is_empty() {
                continue;
            }
            let ts_us = norm.normalize_monotonic(pkt.header.timestamp, rate);
            ring.push(Arc::new(MediaFrame {
                dts_us: ts_us,
                pts_us: ts_us,
                payload: FramePayload::Audio {
                    codec,
                    data: pkt.payload,
                },
            }));
        }
    } else {
        log::warn!("whip ignoring unsupported track mime: {}", cap.mime_type);
    }
}
