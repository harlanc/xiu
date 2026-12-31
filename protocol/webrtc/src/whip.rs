use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use bytes::Bytes;
use commonlib::trace::{SpanTraceId, TraceId};
use rtc::media_stream::MediaStreamTrackId;
use rtc::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::RTCPeerConnection;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc::rtp_transceiver::RTCRtpReceiverId;
use rtc::sansio::Protocol;
use rtc::shared::error::Error as RtcError;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use smallvec::SmallVec;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument;

use xiu_codec::h264::parse_sps_dimensions;
use xiu_core::hub::{Hub, PublisherGuard};
use xiu_core::media::{AudioCodec, AudioCodecConfig, StreamKey, VideoCodecConfig};
use xiu_core::ring::{GopRingBuffer, DEFAULT_RING_CAPACITY};
use xrtp::{
    push_unpacked_to_ring, Av1RtpDepacketizer, H264RtpDepacketizer, H265RtpDepacketizer,
    RawAudioRtpDepacketizer, RtpPacket, UnpackedItem,
};

use crate::errors::WebRTCError;
use crate::session::{SessionControl, SessionHandle};
use crate::udp_mux::{InboundDatagram, SessionMuxHandle};
use crate::SharedWebRtcContext;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const PLI_INTERVAL: Duration = Duration::from_secs(2);
const IDLE_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3600);

struct OfferMediaSummary {
    media_kinds: Vec<RtpCodecKind>,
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
                media_kinds.push(RtpCodecKind::Video);
                if !inactive && sprop_sps_pps.is_none() {
                    sprop_sps_pps = extract_sprop_sps_pps(&md.attributes);
                }
            }
            "audio" => {
                media_kinds.push(RtpCodecKind::Audio);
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

fn extract_opus_channels(attrs: &[rtc::sdp::description::common::Attribute]) -> Option<u8> {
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
    attrs: &[rtc::sdp::description::common::Attribute],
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
    ctx: &Arc<SharedWebRtcContext>,
    key: StreamKey,
    offer: RTCSessionDescription,
    signaling_local_ip: Option<IpAddr>,
    remote_addr: Option<&str>,
    on_closed: impl FnOnce() + Send + 'static,
) -> Result<(RTCSessionDescription, SessionHandle), WebRTCError> {
    let trace_id = SpanTraceId::from(TraceId::next());
    let peer = remote_addr.unwrap_or("-");
    let session_span = tracing::info_span!(
        "session",
        trace_id = %trace_id,
        proto = "whip",
        peer = %peer,
        stream = %key,
        gen = tracing::field::Empty,
    );
    let inner_span = session_span.clone();
    start_whip_with_trace(
        hub,
        ctx,
        key,
        offer,
        signaling_local_ip,
        remote_addr,
        trace_id,
        inner_span,
        on_closed,
    )
    .instrument(session_span)
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_whip_with_trace(
    hub: &Arc<Hub>,
    ctx: &Arc<SharedWebRtcContext>,
    key: StreamKey,
    offer: RTCSessionDescription,
    signaling_local_ip: Option<IpAddr>,
    remote_addr: Option<&str>,
    trace_id: SpanTraceId,
    session_span: tracing::Span,
    on_closed: impl FnOnce() + Send + 'static,
) -> Result<(RTCSessionDescription, SessionHandle), WebRTCError> {
    let summary = inspect_whip_offer(&offer)?;
    if summary.media_kinds.is_empty() {
        return Err(WebRTCError::BadRequest(
            "sdp offer contains no audio/video media",
        ));
    }

    let guard = hub
        .publish(key.clone(), "webrtc", DEFAULT_RING_CAPACITY, remote_addr)
        .await?;
    let generation = guard.stream.generation;
    session_span.record("gen", generation);

    if let Some((sps, pps)) = &summary.sprop_sps_pps {
        let (width, height) = parse_sps_dimensions(sps);
        guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
            sps: sps.clone(),
            pps: pps.clone(),
            width,
            height,
        });
    }
    if let Some(channels) = summary.opus_channels {
        guard.stream.ring.set_audio_config(AudioCodecConfig::Opus {
            sample_rate: 48_000,
            channels,
        });
    }

    let now = Instant::now();
    let mut pc = ctx.build_peer_connection(&offer, None, now)?;
    pc.set_remote_description(now, offer)?;

    let (local_desc, mux_handle, udp_rx) =
        ctx.finalize_answer_and_register_mux(&mut pc, signaling_local_ip, true, now)?;

    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    tracing::info!("whip publish active for stream: {key}");

    tokio::spawn(
        run_whip_session(
            pc,
            mux_handle,
            udp_rx,
            cmd_rx,
            guard,
            summary.sprop_sps_pps,
            on_closed,
        )
        .instrument(session_span),
    );

    Ok((
        local_desc,
        SessionHandle::new(cmd_tx, trace_id, "whip", key, generation),
    ))
}

enum WhipTrackDepacketizer {
    H264(H264RtpDepacketizer),
    H265(H265RtpDepacketizer),
    Av1(Av1RtpDepacketizer),
    Audio(RawAudioRtpDepacketizer),
    Unsupported,
}

impl WhipTrackDepacketizer {
    #[inline]
    fn push_rtp(&mut self, pkt: &RtpPacket, ring: &GopRingBuffer) {
        match self {
            Self::H264(d) => d.push_rtp(pkt, ring),
            Self::H265(d) => d.push_rtp(pkt, ring),
            Self::Av1(d) => d.push_rtp(pkt, ring),
            Self::Audio(d) => d.push_rtp(pkt, ring),
            Self::Unsupported => {}
        }
    }

    fn flush_to_ring(&mut self, ring: &GopRingBuffer) {
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        match self {
            Self::H264(d) => d.flush_au(&mut out),
            Self::H265(d) => d.flush_au(&mut out),
            Self::Av1(d) => d.flush_tu(&mut out),
            Self::Audio(_) | Self::Unsupported => return,
        }
        push_unpacked_to_ring(out, ring);
    }
}

struct WhipTrackState {
    receiver_id: RTCRtpReceiverId,
    video_ssrc: Option<u32>,
    depacketizer: Option<WhipTrackDepacketizer>,
}

async fn flush_outbound(pc: &mut RTCPeerConnection, socket: &UdpSocket) {
    while let Some(out) = pc.poll_write() {
        let _ = socket.send_to(&out.message, out.transport.peer_addr).await;
    }
}

async fn run_whip_session(
    mut pc: RTCPeerConnection,
    mux_handle: SessionMuxHandle,
    mut udp_rx: mpsc::Receiver<InboundDatagram>,
    mut cmd_rx: mpsc::Receiver<SessionControl>,
    guard: PublisherGuard,
    sprop_seed: Option<(Bytes, Bytes)>,
    on_closed: impl FnOnce() + Send + 'static,
) {
    let stream = Arc::clone(&guard.stream);
    let ring = Arc::clone(&stream.ring);
    let socket = Arc::clone(mux_handle.socket());

    let mut tracks: HashMap<MediaStreamTrackId, WhipTrackState> = HashMap::new();
    let mut connected = false;
    let connect_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut next_pli_at = Instant::now() + PLI_INTERVAL;
    let mut close_ack: Option<oneshot::Sender<()>> = None;

    'session: loop {
        flush_outbound(&mut pc, &socket).await;

        while let Some(event) = pc.poll_event() {
            match event {
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                    tracing::debug!("whip peer connection state ({}): {state}", stream.key);
                    match state {
                        RTCPeerConnectionState::Connected => {
                            connected = true;
                        }
                        RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                            break 'session;
                        }
                        _ => {}
                    }
                }
                RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                    tracks.insert(
                        init.track_id,
                        WhipTrackState {
                            receiver_id: init.receiver_id,
                            video_ssrc: None,
                            depacketizer: None,
                        },
                    );
                }
                RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnClose(track_id)) => {
                    if let Some(mut removed) = tracks.remove(&track_id) {
                        if let Some(depkt) = &mut removed.depacketizer {
                            depkt.flush_to_ring(&ring);
                        }
                    }
                }
                _ => {}
            }
        }

        while let Some(TaggedRTCMessage { message, .. }) = pc.poll_read() {
            if let RTCMessage::RtpPacket(track_id, pkt) = message {
                let Some(t_state) = tracks.get_mut(&track_id) else {
                    continue;
                };
                if t_state.depacketizer.is_none() {
                    let ssrc = pkt.header.ssrc;
                    let codec_meta = pc.rtp_receiver(t_state.receiver_id).and_then(|recv| {
                        let tr = recv.track();
                        tr.codec(ssrc)
                            .or_else(|| tr.ssrcs().next().and_then(|s| tr.codec(s)))
                            .cloned()
                    });
                    let depkt = match codec_meta {
                        Some(codec) => {
                            let mime = codec.mime_type.to_ascii_lowercase();
                            let clock_rate = codec.clock_rate;
                            if mime == "video/h264" {
                                t_state.video_ssrc = Some(ssrc);
                                send_pli(&mut pc, t_state.receiver_id, ssrc);
                                let mut d = H264RtpDepacketizer::new(clock_rate);
                                if let Some((sps, pps)) = &sprop_seed {
                                    if let Some(cfg) = d.seed_sps_pps(sps.clone(), pps.clone()) {
                                        ring.set_video_config(cfg);
                                    }
                                }
                                WhipTrackDepacketizer::H264(d)
                            } else if mime == "video/h265" || mime == "video/hevc" {
                                t_state.video_ssrc = Some(ssrc);
                                send_pli(&mut pc, t_state.receiver_id, ssrc);
                                WhipTrackDepacketizer::H265(H265RtpDepacketizer::new(clock_rate))
                            } else if mime == "video/av1" {
                                t_state.video_ssrc = Some(ssrc);
                                send_pli(&mut pc, t_state.receiver_id, ssrc);
                                WhipTrackDepacketizer::Av1(Av1RtpDepacketizer::new(clock_rate))
                            } else if mime == "audio/opus" {
                                let ch = if codec.channels == 1 { 1 } else { 2 };
                                ring.set_audio_config(AudioCodecConfig::Opus {
                                    sample_rate: 48_000,
                                    channels: ch,
                                });
                                let rate = if clock_rate > 0 { clock_rate } else { 48_000 };
                                WhipTrackDepacketizer::Audio(RawAudioRtpDepacketizer::new(
                                    AudioCodec::Opus,
                                    rate,
                                ))
                            } else if mime == "audio/pcma" || mime == "audio/pcmu" {
                                let is_alaw = mime == "audio/pcma";
                                let ac = if is_alaw {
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
                                WhipTrackDepacketizer::Audio(RawAudioRtpDepacketizer::new(ac, rate))
                            } else {
                                tracing::warn!(
                                    "whip ignoring unsupported track mime: {}",
                                    codec.mime_type
                                );
                                WhipTrackDepacketizer::Unsupported
                            }
                        }
                        None => WhipTrackDepacketizer::Unsupported,
                    };
                    t_state.depacketizer = Some(depkt);
                }

                if let Some(depkt) = &mut t_state.depacketizer {
                    depkt.push_rtp(&pkt, &ring);
                }
            }
        }

        flush_outbound(&mut pc, &socket).await;

        let now = Instant::now();
        if !connected && now >= connect_deadline {
            tracing::debug!("whip handshake timed out for stream: {}", stream.key);
            break 'session;
        }
        if connected && now >= next_pli_at {
            next_pli_at = now + PLI_INTERVAL;
            let video_receivers: SmallVec<[(RTCRtpReceiverId, u32); 2]> = tracks
                .values()
                .filter_map(|t| t.video_ssrc.map(|ssrc| (t.receiver_id, ssrc)))
                .collect();
            for (recv_id, ssrc) in video_receivers {
                send_pli(&mut pc, recv_id, ssrc);
            }
            flush_outbound(&mut pc, &socket).await;
        }

        let mut next_deadline = pc.poll_timeout().unwrap_or(now + IDLE_FALLBACK_TIMEOUT);
        if !connected {
            next_deadline = next_deadline.min(connect_deadline);
        } else if tracks.values().any(|t| t.video_ssrc.is_some()) {
            next_deadline = next_deadline.min(next_pli_at);
        }

        if next_deadline <= Instant::now() {
            if matches!(
                pc.handle_timeout(Instant::now()),
                Err(RtcError::ErrConnectionClosed)
            ) {
                break 'session;
            }
            continue;
        }

        tokio::select! {
            biased;
            _ = stream.cancelled() => break 'session,
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SessionControl::AddRemoteCandidates(cands)) => {
                        for c in cands {
                            if let Err(err) = pc.add_remote_candidate(c) {
                                tracing::debug!("webrtc trickle ice candidate ignored: {err}");
                            }
                        }
                    }
                    Some(SessionControl::Close(ack)) => {
                        close_ack = Some(ack);
                        break 'session;
                    }
                    None => {}
                }
            }
            maybe_pkt = udp_rx.recv() => {
                let Some(pkt) = maybe_pkt else {
                    break 'session;
                };
                if let Err(err) = pc.handle_read(TaggedBytesMut {
                    now: Instant::now(),
                    transport: TransportContext {
                        local_addr: pkt.local_addr,
                        peer_addr: pkt.peer_addr,
                        ecn: None,
                        transport_protocol: TransportProtocol::UDP,
                    },
                    message: pkt.bytes,
                }) {
                    if matches!(err, RtcError::ErrConnectionClosed) {
                        break 'session;
                    }
                    tracing::trace!("whip handle_read ignored packet error: {err}");
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_deadline)) => {
                if matches!(pc.handle_timeout(Instant::now()), Err(RtcError::ErrConnectionClosed)) {
                    break 'session;
                }
            }
        }
    }

    for t in tracks.values_mut() {
        if let Some(depkt) = &mut t.depacketizer {
            depkt.flush_to_ring(&ring);
        }
    }
    let _ = pc.close();
    flush_outbound(&mut pc, &socket).await;
    drop(guard);
    drop(mux_handle);
    on_closed();
    if let Some(ack) = close_ack {
        let _ = ack.send(());
    }
}

fn send_pli(pc: &mut RTCPeerConnection, receiver_id: RTCRtpReceiverId, media_ssrc: u32) {
    if let Some(mut receiver) = pc.rtp_receiver(receiver_id) {
        let _ = receiver.write_rtcp(
            Instant::now(),
            vec![Box::new(PictureLossIndication {
                sender_ssrc: 0,
                media_ssrc,
            })],
        );
    }
}
