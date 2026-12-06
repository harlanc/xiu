use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rand::RngExt;
use smallvec::SmallVec;
use tokio::sync::watch;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS};
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp::packet::Packet as RtpPacket;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};

use xiu_codec::transcode::aac_to_opus_bridge;
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, FramePayload, Rational, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, RingReader};

use crate::errors::WebRTCError;
use crate::rtp::WebRtcRtpPacketizer;
use crate::{build_webrtc_api_for_whep, install_default_crypto_provider, MIME_TYPE_AV1};

const WHEP_LAG_POLICY: LagPolicy = LagPolicy::RealTime {
    max_lag_frames: 120,
};

pub struct WhepHandle {
    pub peer_connection: Arc<RTCPeerConnection>,
    cancel_tx: watch::Sender<bool>,
}

impl WhepHandle {
    pub async fn close(&self) {
        let _ = self.cancel_tx.send(true);
        let _ = self.peer_connection.close().await;
    }
}

fn spawn_rtcp_drain(sender: Arc<RTCRtpSender>) {
    tokio::spawn(async move {
        let mut rtcp_buf = [0u8; 1500];
        while sender.read(&mut rtcp_buf).await.is_ok() {}
    });
}

pub async fn start_whep(
    hub: &Arc<Hub>,
    key: StreamKey,
    offer: RTCSessionDescription,
    remote_addr: Option<String>,
    on_closed: impl FnOnce() + Send + 'static,
) -> Result<(RTCSessionDescription, Arc<WhepHandle>), WebRTCError> {
    install_default_crypto_provider();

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

    let (video_codec_hint, video_mime) = match catalog.video.as_deref() {
        Some(VideoCodecConfig::H265 { .. }) => (Some(VideoCodec::H265), MIME_TYPE_HEVC),
        Some(VideoCodecConfig::Av1 { .. }) => (Some(VideoCodec::Av1), MIME_TYPE_AV1),
        _ => (Some(VideoCodec::H264), MIME_TYPE_H264),
    };

    let api = build_webrtc_api_for_whep(&offer, video_codec_hint)?;

    let peer_connection = Arc::new(api.new_peer_connection(RTCConfiguration::default()).await?);

    let mut video_track = None;
    let mut audio_track = None;
    for md in &parsed_offer.media_descriptions {
        if md.attributes.iter().any(|a| a.key == "inactive") {
            continue;
        }
        if md.media_name.media.eq_ignore_ascii_case("video") && video_track.is_none() && wants_video
        {
            let vt = Arc::new(TrackLocalStaticRTP::new(
                RTCRtpCodecCapability {
                    mime_type: video_mime.to_owned(),
                    ..Default::default()
                },
                "video".to_owned(),
                key.to_string(),
            ));
            let sender = peer_connection
                .add_track(Arc::clone(&vt) as Arc<dyn TrackLocal + Send + Sync>)
                .await?;
            spawn_rtcp_drain(sender);
            video_track = Some(vt);
        } else if md.media_name.media.eq_ignore_ascii_case("audio")
            && audio_track.is_none()
            && wants_audio
        {
            let at = Arc::new(TrackLocalStaticRTP::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    ..Default::default()
                },
                "audio".to_owned(),
                key.to_string(),
            ));
            let sender = peer_connection
                .add_track(Arc::clone(&at) as Arc<dyn TrackLocal + Send + Sync>)
                .await?;
            spawn_rtcp_drain(sender);
            audio_track = Some(at);
        }
    }

    let (pc_state_tx, pc_state_rx) = watch::channel(RTCPeerConnectionState::New);
    let (cancel_tx, cancel_rx) = watch::channel(false);

    let handle = Arc::new(WhepHandle {
        peer_connection: Arc::clone(&peer_connection),
        cancel_tx,
    });

    let on_closed_slot = Arc::new(Mutex::new(Some(on_closed)));
    let handle_weak = Arc::downgrade(&handle);
    let key_for_state = key.clone();
    peer_connection.on_peer_connection_state_change(Box::new(
        move |state: RTCPeerConnectionState| {
            log::debug!("whep peer connection state ({key_for_state}): {state}");
            let _ = pc_state_tx.send(state);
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

    let hub_bg = Arc::clone(hub);
    let pc_bg = Arc::clone(&peer_connection);
    tokio::spawn(async move {
        hub_bg.notify_play(&key, "webrtc", remote_addr.as_deref());
        run_whep_sender_loop(
            lease_reader,
            video_track,
            audio_track,
            pc_state_rx,
            cancel_rx,
        )
        .await;
        hub_bg.notify_stop(&key, "webrtc", remote_addr.as_deref());
        let _ = pc_bg.close().await;
    });

    Ok((local_desc, handle))
}

async fn wait_until_connected(
    state_rx: &mut watch::Receiver<RTCPeerConnectionState>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    let wait_fut = async {
        loop {
            let s = *state_rx.borrow_and_update();
            match s {
                RTCPeerConnectionState::Connected => return true,
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => return false,
                _ => {}
            }
            if *cancel_rx.borrow_and_update() {
                return false;
            }
            tokio::select! {
                res = state_rx.changed() => {
                    if res.is_err() {
                        return false;
                    }
                }
                res = cancel_rx.changed() => {
                    if res.is_err() || *cancel_rx.borrow() {
                        return false;
                    }
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), wait_fut)
        .await
        .unwrap_or(false)
}

async fn run_whep_sender_loop(
    lease_reader: RingReader,
    video_track: Option<Arc<TrackLocalStaticRTP>>,
    audio_track: Option<Arc<TrackLocalStaticRTP>>,
    mut state_rx: watch::Receiver<RTCPeerConnectionState>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    if !wait_until_connected(&mut state_rx, &mut cancel_rx).await {
        return;
    }

    // Re-anchor cursor to the latest IDR keyframe right when SRTP becomes active!
    let mut reader = match lease_reader.resubscribe(WHEP_LAG_POLICY) {
        Some(fresh) => {
            drop(lease_reader);
            fresh
        }
        None => lease_reader,
    };

    let mut current_tracks = reader.tracks();
    let (init_v_seq, init_a_seq) = {
        let mut rng = rand::rng();
        (rng.random::<u16>(), rng.random::<u16>())
    };
    let mut packetizer = WebRtcRtpPacketizer::new(init_v_seq, init_a_seq);
    let mut rtp_batch: SmallVec<[RtpPacket; 16]> = SmallVec::new();
    let mut origin_us: Option<i64> = None;

    loop {
        if *cancel_rx.borrow()
            || matches!(
                *state_rx.borrow(),
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
            )
        {
            break;
        }

        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    break;
                }
            }
            res = state_rx.changed() => {
                if res.is_err() || matches!(
                    *state_rx.borrow(),
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    break;
                }
            }
            batch = reader.next_batch(32) => {
                match batch {
                    ReadBatch::Closed => break,
                    ReadBatch::TracksUpdated(snap) => {
                        current_tracks = snap;
                    }
                    ReadBatch::Frames { items, .. } => {
                        for frame in items {
                            let base = *origin_us.get_or_insert_with(|| frame.dts_us.min(frame.pts_us));
                            let rel_pts_us = (frame.pts_us - base).max(0);

                            match &frame.payload {
                                FramePayload::Video { codec, is_keyframe, units, .. } => {
                                    let Some(vt) = &video_track else {
                                        continue;
                                    };
                                    let ts_90k = Rational::rescale(rel_pts_us, Rational::US, Rational::MPEG_90K) as u32;
                                    rtp_batch.clear();
                                    match codec {
                                        VideoCodec::H264 => packetizer.pack_h264(
                                            units,
                                            *is_keyframe,
                                            current_tracks.video.as_deref(),
                                            ts_90k,
                                            &mut rtp_batch,
                                        ),
                                        VideoCodec::H265 => packetizer.pack_h265(
                                            units,
                                            *is_keyframe,
                                            current_tracks.video.as_deref(),
                                            ts_90k,
                                            &mut rtp_batch,
                                        ),
                                        VideoCodec::Av1 => packetizer.pack_av1(
                                            units,
                                            *is_keyframe,
                                            current_tracks.video.as_deref(),
                                            ts_90k,
                                            &mut rtp_batch,
                                        ),
                                    }
                                    for pkt in &rtp_batch {
                                        if vt.write_rtp(pkt).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                                FramePayload::Audio { codec: AudioCodec::Opus, data } => {
                                    let Some(at) = &audio_track else {
                                        continue;
                                    };
                                    let ts_48k = Rational::rescale(rel_pts_us, Rational::US, Rational::OPUS_48K) as u32;
                                    if let Some(pkt) = packetizer.pack_opus(data, ts_48k) {
                                        if at.write_rtp(&pkt).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
}
