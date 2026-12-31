use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use commonlib::trace::{SpanTraceId, TraceId};
use rand::RngExt;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS,
};
use rtc::peer_connection::event::RTCPeerConnectionEvent;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::RTCPeerConnection;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpSenderId, RTCRtpTransceiverDirection};
use rtc::sansio::Protocol;
use rtc::shared::error::Error as RtcError;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use smallvec::SmallVec;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument;

use xiu_codec::transcode::aac_to_opus_bridge;
use xiu_core::hub::{Hub, Stream};
use xiu_core::media::{
    AudioCodec, FramePayload, Rational, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, RingReader};
use xrtp::{
    Av1RtpPacker, H264RtpPacker, H265RtpPacker, RawAudioRtpPacker, RtpPiece, WEBRTC_RTP_MAX_PAYLOAD,
};

use crate::errors::WebRTCError;
use crate::session::{SessionControl, SessionHandle};
use crate::udp_mux::{InboundDatagram, SessionMuxHandle};
use crate::{SharedWebRtcContext, MIME_TYPE_AV1};

const WHEP_LAG_POLICY: LagPolicy = LagPolicy::RealTime {
    max_lag_frames: 120,
};
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3600);

pub async fn start_whep(
    hub: &Arc<Hub>,
    ctx: &Arc<SharedWebRtcContext>,
    key: StreamKey,
    offer: RTCSessionDescription,
    signaling_local_ip: Option<IpAddr>,
    remote_addr: Option<String>,
    on_closed: impl FnOnce() + Send + 'static,
) -> Result<(RTCSessionDescription, SessionHandle), WebRTCError> {
    let trace_id = SpanTraceId::from(TraceId::next());
    let peer = remote_addr.as_deref().unwrap_or("-");
    let session_span = tracing::info_span!(
        "session",
        trace_id = %trace_id,
        proto = "whep",
        peer = %peer,
        stream = %key,
        gen = tracing::field::Empty,
    );
    let inner_span = session_span.clone();
    start_whep_with_trace(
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
pub(crate) async fn start_whep_with_trace(
    hub: &Arc<Hub>,
    ctx: &Arc<SharedWebRtcContext>,
    key: StreamKey,
    offer: RTCSessionDescription,
    signaling_local_ip: Option<IpAddr>,
    remote_addr: Option<String>,
    trace_id: SpanTraceId,
    session_span: tracing::Span,
    on_closed: impl FnOnce() + Send + 'static,
) -> Result<(RTCSessionDescription, SessionHandle), WebRTCError> {
    let parsed_offer = offer.unmarshal()?;
    let wants_video = parsed_offer.media_descriptions.iter().any(|m| {
        m.media_name.media.eq_ignore_ascii_case("video")
            && !m.attributes.iter().any(|a| a.key == "inactive")
    });
    let wants_audio = parsed_offer.media_descriptions.iter().any(|m| {
        m.media_name.media.eq_ignore_ascii_case("audio")
            && !m.attributes.iter().any(|a| a.key == "inactive")
    });
    if !wants_video && !wants_audio {
        return Err(WebRTCError::BadRequest(
            "whep offer requests neither audio nor video",
        ));
    }

    let (stream, mut probe_reader) = hub
        .subscribe_or_pull(
            &key,
            LagPolicy::LiveSmooth { initial_gops: 1 },
            Duration::from_secs(5),
        )
        .await
        .ok_or(WebRTCError::StreamNotFound)?;
    let generation = stream.generation;
    session_span.record("gen", generation);

    let mut catalog = stream.ring.tracks.load_full();
    if wants_video && catalog.video.is_none() && stream.ring.in_frames.load(Ordering::Relaxed) < 25
    {
        let _ = tokio::time::timeout(Duration::from_millis(1500), async {
            while stream.ring.tracks.load().video.is_none() && !stream.ring.is_closed() {
                let _ = probe_reader.next_batch(1).await;
            }
        })
        .await;
        catalog = stream.ring.tracks.load_full();
    }
    if wants_audio && catalog.audio.is_none() && stream.ring.in_frames.load(Ordering::Relaxed) < 8 {
        let _ = tokio::time::timeout(Duration::from_millis(250), async {
            while stream.ring.tracks.load().audio.is_none() && !stream.ring.is_closed() {
                let _ = probe_reader.next_batch(1).await;
            }
        })
        .await;
    }

    let lease_reader = if wants_audio {
        stream.upgrade_opus_reader(probe_reader, WHEP_LAG_POLICY, aac_to_opus_bridge)
    } else {
        probe_reader
    };

    let (video_codec, video_mime) = match catalog.video.as_deref() {
        Some(VideoCodecConfig::H265 { .. }) => (VideoCodec::H265, MIME_TYPE_HEVC),
        Some(VideoCodecConfig::Av1 { .. }) => (VideoCodec::Av1, MIME_TYPE_AV1),
        _ => (VideoCodec::H264, MIME_TYPE_H264),
    };

    let now = Instant::now();
    let mut pc = ctx.build_peer_connection(&offer, Some(video_codec), now)?;
    pc.set_remote_description(now, offer)?;

    let (v_ssrc_seed, a_ssrc_seed, init_v_seq, init_a_seq) = {
        let mut rng = rand::rng();
        (
            rng.random::<u32>().max(1),
            rng.random::<u32>().max(1),
            rng.random::<u16>(),
            rng.random::<u16>(),
        )
    };

    let stream_id = key.to_string();
    let mut video_sender_id = None;
    let mut audio_sender_id = None;

    for md in &parsed_offer.media_descriptions {
        if md.attributes.iter().any(|a| a.key == "inactive") {
            continue;
        }
        if md.media_name.media.eq_ignore_ascii_case("video")
            && video_sender_id.is_none()
            && wants_video
        {
            let vt = MediaStreamTrack::new(
                stream_id.clone(),
                "video".to_owned(),
                "video".to_owned(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(v_ssrc_seed),
                        ..Default::default()
                    },
                    codec: RTCRtpCodec {
                        mime_type: video_mime.to_owned(),
                        clock_rate: 90_000,
                        ..Default::default()
                    },
                    ..Default::default()
                }],
            );
            let sid = pc.add_track(vt)?;
            video_sender_id = Some(sid);
        } else if md.media_name.media.eq_ignore_ascii_case("audio")
            && audio_sender_id.is_none()
            && wants_audio
        {
            let at = MediaStreamTrack::new(
                stream_id.clone(),
                "audio".to_owned(),
                "audio".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(a_ssrc_seed),
                        ..Default::default()
                    },
                    codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: 48_000,
                        channels: 2,
                        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
            );
            let sid = pc.add_track(at)?;
            audio_sender_id = Some(sid);
        }
    }

    let transceiver_ids: SmallVec<[usize; 4]> = pc.get_transceivers().collect();
    for tid in transceiver_ids {
        if let Some(mut t) = pc.rtp_transceiver(tid) {
            if t.sender().is_some() {
                t.set_direction(RTCRtpTransceiverDirection::Sendonly);
            }
        }
    }

    let (local_desc, mux_handle, udp_rx) =
        ctx.finalize_answer_and_register_mux(&mut pc, signaling_local_ip, false, now)?;

    let video_sender = video_sender_id
        .and_then(|id| resolve_video_sender(&mut pc, id, video_codec, video_mime, init_v_seq));
    let audio_sender = audio_sender_id.and_then(|id| resolve_opus_sender(&mut pc, id, init_a_seq));

    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let hub_bg = Arc::clone(hub);
    let handle_key = key.clone();

    tokio::spawn(
        run_whep_session(
            pc,
            mux_handle,
            udp_rx,
            cmd_rx,
            hub_bg,
            stream,
            key,
            remote_addr,
            lease_reader,
            video_sender,
            audio_sender,
            on_closed,
        )
        .instrument(session_span),
    );

    Ok((
        local_desc,
        SessionHandle::new(cmd_tx, trace_id, "whep", handle_key, generation),
    ))
}

enum WhepVideoPacker {
    H264(H264RtpPacker),
    H265(H265RtpPacker),
    Av1(Av1RtpPacker),
}

struct NegotiatedVideoSender {
    sender_id: RTCRtpSenderId,
    packer: WhepVideoPacker,
}

struct NegotiatedAudioSender {
    sender_id: RTCRtpSenderId,
    packer: RawAudioRtpPacker,
}

fn resolve_negotiated_pt_and_ssrc(
    pc: &mut RTCPeerConnection,
    sender_id: RTCRtpSenderId,
    target_mime: &str,
) -> Option<(u8, u32)> {
    let mut sender = pc.rtp_sender(sender_id)?;
    let ssrc = sender.track().ssrcs().next()?;
    let pt = sender
        .get_parameters()
        .rtp_parameters
        .codecs
        .iter()
        .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(target_mime))
        .map(|c| c.payload_type)?;
    Some((pt, ssrc))
}

fn resolve_video_sender(
    pc: &mut RTCPeerConnection,
    sender_id: RTCRtpSenderId,
    codec: VideoCodec,
    mime: &str,
    init_seq: u16,
) -> Option<NegotiatedVideoSender> {
    let (pt, ssrc) = resolve_negotiated_pt_and_ssrc(pc, sender_id, mime)?;
    let packer = match codec {
        VideoCodec::H264 => WhepVideoPacker::H264(H264RtpPacker::new(
            pt,
            ssrc,
            init_seq,
            WEBRTC_RTP_MAX_PAYLOAD,
        )),
        VideoCodec::H265 => WhepVideoPacker::H265(H265RtpPacker::new(
            pt,
            ssrc,
            init_seq,
            WEBRTC_RTP_MAX_PAYLOAD,
        )),
        VideoCodec::Av1 => WhepVideoPacker::Av1(Av1RtpPacker::new(
            pt,
            ssrc,
            init_seq,
            WEBRTC_RTP_MAX_PAYLOAD,
        )),
    };
    Some(NegotiatedVideoSender { sender_id, packer })
}

fn resolve_opus_sender(
    pc: &mut RTCPeerConnection,
    sender_id: RTCRtpSenderId,
    init_seq: u16,
) -> Option<NegotiatedAudioSender> {
    let (pt, ssrc) = resolve_negotiated_pt_and_ssrc(pc, sender_id, MIME_TYPE_OPUS)?;
    Some(NegotiatedAudioSender {
        sender_id,
        packer: RawAudioRtpPacker::new(pt, ssrc, init_seq),
    })
}

async fn flush_outbound(pc: &mut RTCPeerConnection, socket: &UdpSocket) {
    while let Some(out) = pc.poll_write() {
        let _ = socket.send_to(&out.message, out.transport.peer_addr).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_whep_session(
    mut pc: RTCPeerConnection,
    mux_handle: SessionMuxHandle,
    mut udp_rx: mpsc::Receiver<InboundDatagram>,
    mut cmd_rx: mpsc::Receiver<SessionControl>,
    hub: Arc<Hub>,
    stream: Arc<Stream>,
    key: StreamKey,
    remote_addr: Option<String>,
    lease_reader: RingReader,
    mut video_sender: Option<NegotiatedVideoSender>,
    mut audio_sender: Option<NegotiatedAudioSender>,
    on_closed: impl FnOnce() + Send + 'static,
) {
    hub.notify_play(&key, "webrtc", remote_addr.as_deref());
    let socket = Arc::clone(mux_handle.socket());

    let mut lease_slot = Some(lease_reader);
    let mut active_reader: Option<RingReader> = None;
    let mut current_tracks = stream.ring.tracks.load_full();
    let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    let mut origin_us: Option<i64> = None;
    let mut connected = false;
    let connect_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut close_ack: Option<oneshot::Sender<()>> = None;

    'session: loop {
        flush_outbound(&mut pc, &socket).await;

        while let Some(event) = pc.poll_event() {
            if let RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) = event {
                tracing::debug!("whep peer connection state ({key}): {state}");
                match state {
                    RTCPeerConnectionState::Connected => {
                        if !connected {
                            connected = true;
                            if let Some(lease) = lease_slot.take() {
                                let fresh = match lease.resubscribe(WHEP_LAG_POLICY) {
                                    Some(r) => {
                                        drop(lease);
                                        r
                                    }
                                    None => lease,
                                };
                                current_tracks = fresh.tracks();
                                active_reader = Some(fresh);
                            }
                        }
                    }
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        break 'session;
                    }
                    _ => {}
                }
            }
        }

        // Drain incoming RTCP so rtc-interceptor (NACK retransmission, TWCC, RR) advances cleanly.
        while pc.poll_read().is_some() {}
        flush_outbound(&mut pc, &socket).await;

        let now = Instant::now();
        if !connected && now >= connect_deadline {
            tracing::debug!("whep handshake timed out for stream: {key}");
            break 'session;
        }

        let mut next_deadline = pc.poll_timeout().unwrap_or(now + IDLE_FALLBACK_TIMEOUT);
        if !connected {
            next_deadline = next_deadline.min(connect_deadline);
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
                    tracing::trace!("whep handle_read ignored packet error: {err}");
                }
            }
            batch = async { active_reader.as_mut().unwrap().next_batch(32).await }, if active_reader.is_some() => {
                match batch {
                    ReadBatch::Closed => break 'session,
                    ReadBatch::TracksUpdated(snap) => {
                        current_tracks = snap;
                    }
                    ReadBatch::Frames { items, .. } => {
                        let send_now = Instant::now();
                        for frame in items {
                            let base = *origin_us.get_or_insert_with(|| frame.dts_us.min(frame.pts_us));
                            let rel_pts_us = (frame.pts_us - base).max(0);

                            match &frame.payload {
                                FramePayload::Video { codec, is_keyframe, units, .. } => {
                                    let Some(vs) = &mut video_sender else {
                                        continue;
                                    };
                                    let ts_90k = Rational::rescale(rel_pts_us, Rational::US, Rational::MPEG_90K) as u32;
                                    pieces.clear();
                                    match (&mut vs.packer, codec) {
                                        (WhepVideoPacker::H264(p), VideoCodec::H264) => {
                                            p.pack(units, *is_keyframe, current_tracks.video.as_deref(), ts_90k, &mut pieces);
                                        }
                                        (WhepVideoPacker::H265(p), VideoCodec::H265) => {
                                            p.pack(units, *is_keyframe, current_tracks.video.as_deref(), ts_90k, &mut pieces);
                                        }
                                        (WhepVideoPacker::Av1(p), VideoCodec::Av1) => {
                                            p.pack(units, *is_keyframe, current_tracks.video.as_deref(), ts_90k, &mut pieces);
                                        }
                                        _ => continue,
                                    }
                                    if let Some(mut sender) = pc.rtp_sender(vs.sender_id) {
                                        for piece in pieces.drain(..) {
                                            if matches!(sender.write_rtp(send_now, piece.into_rtc_packet()), Err(RtcError::ErrConnectionClosed)) {
                                                break 'session;
                                            }
                                        }
                                    }
                                    flush_outbound(&mut pc, &socket).await;
                                }
                                FramePayload::Audio { codec: AudioCodec::Opus, data } => {
                                    let Some(asnd) = &mut audio_sender else {
                                        continue;
                                    };
                                    let ts_48k = Rational::rescale(rel_pts_us, Rational::US, Rational::OPUS_48K) as u32;
                                    if let Some(piece) = asnd.packer.pack_one(data, ts_48k) {
                                        if let Some(mut sender) = pc.rtp_sender(asnd.sender_id) {
                                            if matches!(sender.write_rtp(send_now, piece.into_rtc_packet()), Err(RtcError::ErrConnectionClosed)) {
                                                break 'session;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_deadline)) => {
                if matches!(pc.handle_timeout(Instant::now()), Err(RtcError::ErrConnectionClosed)) {
                    break 'session;
                }
            }
        }
    }

    let _ = pc.close();
    flush_outbound(&mut pc, &socket).await;
    drop(active_reader);
    drop(lease_slot);
    hub.notify_stop(&key, "webrtc", remote_addr.as_deref());
    drop(mux_handle);
    on_closed();
    if let Some(ack) = close_ack {
        let _ = ack.send(());
    }
}
