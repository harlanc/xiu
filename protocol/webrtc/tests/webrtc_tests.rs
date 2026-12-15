use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use audiopus::coder::{Decoder as OpusDecoder, Encoder as OpusEncoder};
use audiopus::packet::Packet as OpusPacket;
use audiopus::{Application, Channels, MutSignals, SampleRate};
use bytes::Bytes;
use fdk_aac::enc::{
    AudioObjectType, BitRate as AacBitRate, ChannelMode, Encoder as AacEncoder, EncoderParams,
    Transport as AacEncTransport,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS};
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp::header::Header as RtpHeader;
use webrtc::rtp::packet::Packet as RtpPacket;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};

use xiu_codec::aac::aac_lc_audio_specific_config;
use xiu_codec::transcode::opus_to_aac_bridge;
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};
use xwebrtc::install_default_crypto_provider;
use xwebrtc::session::{handle_http_connection, SessionRegistry};

const SAMPLE_SPS: &[u8] = &[
    0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00,
    0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
];
const SAMPLE_PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

async fn spawn_test_webrtc_server(hub: Arc<Hub>) -> SocketAddr {
    install_default_crypto_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sessions: SessionRegistry =
        Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
    tokio::spawn(async move {
        while let Ok((stream, remote)) = listener.accept().await {
            let h = Arc::clone(&hub);
            let s = Arc::clone(&sessions);
            tokio::spawn(async move {
                let _ = handle_http_connection(stream, remote, h, s, None).await;
            });
        }
    });
    addr
}

async fn http_post_sdp(addr: SocketAddr, path_and_query: &str, sdp: &str) -> (u16, String, String) {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST {path_and_query} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sdp}",
        sdp.len()
    );
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (hdrs, body) = text.split_once("\r\n\r\n").unwrap();
    let mut lines = hdrs.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut location = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("location") {
                location = v.trim().to_owned();
            }
        }
    }
    (status, location, body.to_owned())
}

async fn http_delete(addr: SocketAddr, location: &str) -> u16 {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!("DELETE {location} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    text.lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

fn build_webrtc_api() -> webrtc::api::API {
    install_default_crypto_provider();
    let mut m = MediaEngine::default();
    m.register_default_codecs().unwrap();
    let registry = register_default_interceptors(Registry::new(), &mut m).unwrap();
    APIBuilder::new()
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .build()
}

#[tokio::test]
async fn whip_to_whep_zero_transcode_and_on_demand_aac_bridge_lifecycle() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    // 1. Start a WHIP publisher client sending H.264 + Opus
    let pub_api = build_webrtc_api();
    let pub_pc = Arc::new(
        pub_api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let v_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "whip-pub".to_owned(),
    ));
    let a_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            ..Default::default()
        },
        "audio".to_owned(),
        "whip-pub".to_owned(),
    ));
    let v_sender = pub_pc
        .add_track(Arc::clone(&v_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();
    let a_sender = pub_pc
        .add_track(Arc::clone(&a_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();
    tokio::spawn(async move {
        let mut b = [0u8; 1500];
        while v_sender.read(&mut b).await.is_ok() {}
    });
    tokio::spawn(async move {
        let mut b = [0u8; 1500];
        while a_sender.read(&mut b).await.is_ok() {}
    });

    let (pub_connected_tx, pub_connected_rx) = tokio::sync::oneshot::channel();
    let pub_tx_slot = Arc::new(parking_lot::Mutex::new(Some(pub_connected_tx)));
    pub_pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
        if s == RTCPeerConnectionState::Connected {
            if let Some(tx) = pub_tx_slot.lock().take() {
                let _ = tx.send(());
            }
        }
        Box::pin(async {})
    }));

    let offer = pub_pc.create_offer(None).await.unwrap();
    let mut gather = pub_pc.gathering_complete_promise().await;
    pub_pc.set_local_description(offer).await.unwrap();
    let _ = gather.recv().await;
    let offer_sdp = pub_pc.local_description().await.unwrap().sdp;

    let (status, whip_loc, answer_sdp) =
        http_post_sdp(addr, "/whip?app=live&stream=rtc0", &offer_sdp).await;
    assert_eq!(status, 201);
    assert!(!whip_loc.is_empty());
    pub_pc
        .set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), pub_connected_rx)
        .await
        .expect("WHIP DTLS should connect")
        .unwrap();

    // Background sender task pushing H.264 SPS/PPS/IDR + Opus sine frames
    let v_send = Arc::clone(&v_track);
    let a_send = Arc::clone(&a_track);
    let sender_handle = tokio::spawn(async move {
        let opus_enc =
            OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio).unwrap();
        let mut pcm = vec![0i16; 960 * 2];
        for (i, slot) in pcm.iter_mut().enumerate() {
            *slot = (((i / 2) as f64 * 0.05).sin() * 10_000.0) as i16;
        }
        let mut opus_raw = vec![0u8; 512];
        let opus_len = opus_enc.encode(&pcm, &mut opus_raw).unwrap();
        let opus_bytes = Bytes::copy_from_slice(&opus_raw[..opus_len]);

        let mut v_seq = 1u16;
        let mut a_seq = 1u16;
        for step in 0..200u32 {
            if step % 5 == 0 {
                let ts_90k = step * 1800;
                for (m, nalu) in [
                    (false, Bytes::from_static(SAMPLE_SPS)),
                    (false, Bytes::from_static(SAMPLE_PPS)),
                    (true, Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0xA0])),
                ] {
                    let pkt = RtpPacket {
                        header: RtpHeader {
                            version: 2,
                            marker: m,
                            sequence_number: v_seq,
                            timestamp: ts_90k,
                            ..Default::default()
                        },
                        payload: nalu,
                    };
                    v_seq = v_seq.wrapping_add(1);
                    if v_send.write_rtp(&pkt).await.is_err() {
                        return;
                    }
                }
            }
            let apkt = RtpPacket {
                header: RtpHeader {
                    version: 2,
                    marker: true,
                    sequence_number: a_seq,
                    timestamp: step * 960,
                    ..Default::default()
                },
                payload: opus_bytes.clone(),
            };
            a_seq = a_seq.wrapping_add(1);
            if a_send.write_rtp(&apkt).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let key = StreamKey::new("live", "rtc0").unwrap();
    let stream = hub
        .get(&key)
        .expect("WHIP stream must be registered in Hub");

    // Wait for first video & audio frames to populate GopRingBuffer
    tokio::time::timeout(Duration::from_secs(3), async {
        while stream.ring.tracks.load().video.is_none()
            || stream.ring.in_frames.load(Ordering::Relaxed) < 4
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    // Assert 0 transcode bridges exist with 0 cross-codec viewers
    assert!(stream.aac_bridge.lock().upgrade().is_none());
    assert!(stream.opus_bridge.lock().upgrade().is_none());

    // 2. Connect a WHEP subscriber -> verify H.264 + Opus arrive AND zero transcoding occurs!
    let sub_api = build_webrtc_api();
    let sub_pc = Arc::new(
        sub_api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    sub_pc
        .add_transceiver_from_kind(
            RTPCodecType::Video,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: Vec::new(),
            }),
        )
        .await
        .unwrap();
    sub_pc
        .add_transceiver_from_kind(
            RTPCodecType::Audio,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: Vec::new(),
            }),
        )
        .await
        .unwrap();

    let got_video = Arc::new(AtomicUsize::new(0));
    let got_audio = Arc::new(AtomicUsize::new(0));
    let gv = Arc::clone(&got_video);
    let ga = Arc::clone(&got_audio);
    sub_pc.on_track(Box::new(move |track, _, _| {
        let is_video = track
            .codec()
            .capability
            .mime_type
            .to_ascii_lowercase()
            .starts_with("video/");
        let counter = if is_video {
            Arc::clone(&gv)
        } else {
            Arc::clone(&ga)
        };
        tokio::spawn(async move {
            while let Ok((_pkt, _)) = track.read_rtp().await {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        });
        Box::pin(async {})
    }));

    let sub_offer = sub_pc.create_offer(None).await.unwrap();
    let mut sub_gather = sub_pc.gathering_complete_promise().await;
    sub_pc.set_local_description(sub_offer).await.unwrap();
    let _ = sub_gather.recv().await;
    let sub_offer_sdp = sub_pc.local_description().await.unwrap().sdp;

    let (sub_status, whep_loc, sub_answer_sdp) =
        http_post_sdp(addr, "/whep?app=live&stream=rtc0", &sub_offer_sdp).await;
    assert_eq!(sub_status, 201);
    sub_pc
        .set_remote_description(RTCSessionDescription::answer(sub_answer_sdp).unwrap())
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        while got_video.load(Ordering::Relaxed) < 3 || got_audio.load(Ordering::Relaxed) < 5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("WHEP subscriber must receive both H264 and Opus RTP packets");

    // Crucial guardrail: WHIP -> WHEP must execute ZERO audio transcoding!
    assert!(stream.aac_bridge.lock().upgrade().is_none());
    assert!(stream.opus_bridge.lock().upgrade().is_none());

    // 3. Attach an AAC subscriber (simulating RTMP/FLV/HLS/RTSP) -> aac_bridge starts on demand, then auto-releases!
    let (_, raw_reader) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let mut aac_reader = stream.upgrade_aac_reader(
        raw_reader,
        LagPolicy::LiveSmooth { initial_gops: 1 },
        opus_to_aac_bridge,
    );
    assert!(stream.aac_bridge.lock().upgrade().is_some());

    let mut received_aac_frames = 0usize;
    tokio::time::timeout(Duration::from_secs(3), async {
        while received_aac_frames < 3 {
            if let ReadBatch::Frames { items, .. } = aac_reader.next_batch(16).await {
                for f in items {
                    if matches!(
                        f.payload,
                        FramePayload::Audio {
                            codec: AudioCodec::Aac,
                            ..
                        }
                    ) {
                        received_aac_frames += 1;
                    }
                }
            }
        }
    })
    .await
    .expect("aac_bridge must emit transcoded AAC frames from WHIP Opus");

    drop(aac_reader);
    tokio::time::timeout(Duration::from_secs(2), async {
        while stream.aac_bridge.lock().upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("aac_bridge must auto-release as soon as last AAC viewer disconnects");

    // 4. Clean DELETE teardown for WHEP and WHIP
    assert_eq!(http_delete(addr, &whep_loc).await, 200);
    let _ = sub_pc.close().await;
    assert_eq!(http_delete(addr, &whip_loc).await, 200);
    sender_handle.abort();
    let _ = pub_pc.close().await;

    tokio::time::timeout(Duration::from_secs(2), async {
        while hub.get(&key).is_some() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("DELETE /whip must evict stream from Hub");
}

#[tokio::test]
async fn rtmp_aac_source_to_whep_triggers_shared_opus_bridge_and_decodes_cleanly() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;
    let key = StreamKey::new("live", "aac_src").unwrap();

    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    let stream = Arc::clone(&guard.stream);

    let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();
    stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(SAMPLE_SPS),
        pps: Bytes::from_static(SAMPLE_PPS),
        width: 64,
        height: 64,
    });
    stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc,
        sample_rate: 48_000,
        channels: 2,
    });

    // Background publisher pushing H.264 keyframes + real FDK-encoded 440 Hz AAC frames
    let ring_pub = Arc::clone(&stream.ring);
    let pub_task = tokio::spawn(async move {
        let aac_enc = AacEncoder::new(EncoderParams {
            bit_rate: AacBitRate::Cbr(128_000),
            sample_rate: 48_000,
            transport: AacEncTransport::Raw,
            channels: ChannelMode::Stereo,
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .unwrap();
        let mut pcm = vec![0i16; 1024 * 2];
        let mut aac_buf = vec![0u8; 1500];

        for i in 0..160u64 {
            let pts_us = ((i * 1024 * 1_000_000) / 48_000) as i64;
            if i % 5 == 0 {
                let idr = Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0xA0]);
                ring_pub.push(Arc::new(MediaFrame {
                    dts_us: pts_us,
                    pts_us,
                    payload: FramePayload::Video {
                        codec: VideoCodec::H264,
                        is_keyframe: true,
                        total_bytes: idr.len(),
                        units: Arc::from([idr]),
                    },
                }));
            }
            for s in 0..1024 {
                let phase = ((i as usize * 1024 + s) as f64) * 2.0 * std::f64::consts::PI * 440.0
                    / 48_000.0;
                let v = (phase.sin() * 12_000.0) as i16;
                pcm[s * 2] = v;
                pcm[s * 2 + 1] = v;
            }
            let info = aac_enc.encode(&pcm, &mut aac_buf).unwrap();
            if info.output_size > 0 {
                ring_pub.push(Arc::new(MediaFrame {
                    dts_us: pts_us,
                    pts_us,
                    payload: FramePayload::Audio {
                        codec: AudioCodec::Aac,
                        data: Bytes::copy_from_slice(&aac_buf[..info.output_size]),
                    },
                }));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    // Wait until initial GOP + AAC frames are in ring, verify opus_bridge is NOT running yet!
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(stream.opus_bridge.lock().upgrade().is_none());

    // Subscribe via WHEP -> must spin up opus_bridge and deliver valid Opus + H264 over SRTP!
    let sub_api = build_webrtc_api();
    let sub_pc: Arc<RTCPeerConnection> = Arc::new(
        sub_api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    for kind in [RTPCodecType::Video, RTPCodecType::Audio] {
        sub_pc
            .add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await
            .unwrap();
    }

    let video_pkts = Arc::new(AtomicUsize::new(0));
    let decoded_opus_pkts = Arc::new(AtomicUsize::new(0));
    let max_pcm_peak = Arc::new(AtomicUsize::new(0));

    let vp = Arc::clone(&video_pkts);
    let op = Arc::clone(&decoded_opus_pkts);
    let peak = Arc::clone(&max_pcm_peak);
    sub_pc.on_track(Box::new(move |track, _, _| {
        let is_video = track
            .codec()
            .capability
            .mime_type
            .to_ascii_lowercase()
            .starts_with("video/");
        let vp2 = Arc::clone(&vp);
        let op2 = Arc::clone(&op);
        let peak2 = Arc::clone(&peak);
        tokio::spawn(async move {
            if is_video {
                while let Ok((_pkt, _)) = track.read_rtp().await {
                    vp2.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                let mut dec = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
                let mut pcm_out = vec![0i16; 5760 * 2];
                while let Ok((pkt, _)) = track.read_rtp().await {
                    if let Ok(opkt) = OpusPacket::try_from(pkt.payload.as_ref()) {
                        let sig = MutSignals::try_from(pcm_out.as_mut_slice()).unwrap();
                        if let Ok(n) = dec.decode(Some(opkt), sig, false) {
                            let local_max = pcm_out[..n * 2]
                                .iter()
                                .map(|s| s.unsigned_abs() as usize)
                                .max()
                                .unwrap_or(0);
                            peak2.fetch_max(local_max, Ordering::Relaxed);
                            op2.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });
        Box::pin(async {})
    }));

    let offer = sub_pc.create_offer(None).await.unwrap();
    let mut gather = sub_pc.gathering_complete_promise().await;
    sub_pc.set_local_description(offer).await.unwrap();
    let _ = gather.recv().await;
    let offer_sdp = sub_pc.local_description().await.unwrap().sdp;

    let (status, whep_loc, answer_sdp) =
        http_post_sdp(addr, "/whep?app=live&stream=aac_src", &offer_sdp).await;
    assert_eq!(status, 201);
    assert!(stream.opus_bridge.lock().upgrade().is_some());

    sub_pc
        .set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        while video_pkts.load(Ordering::Relaxed) < 3
            || decoded_opus_pkts.load(Ordering::Relaxed) < 8
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("WHEP should receive video + transcoded Opus from AAC stream");

    assert!(
        max_pcm_peak.load(Ordering::Relaxed) > 1000,
        "decoded Opus waveform should carry non-silent 440Hz tone"
    );

    // Tear down WHEP viewer -> opus_bridge must auto-release while source remains active!
    assert_eq!(http_delete(addr, &whep_loc).await, 200);
    let _ = sub_pc.close().await;

    tokio::time::timeout(Duration::from_secs(2), async {
        while stream.opus_bridge.lock().upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("opus_bridge must auto-release once WHEP viewer disconnects");

    pub_task.abort();
    drop(guard);
}

#[tokio::test]
async fn whip_negotiates_main_profile_h264_includes_loopback_and_accepts_trickle_patch() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    // 1. Built-in WHEP player & WHIP publisher pages must work out of the box without manual file copy.
    for path in ["/", "/publish"] {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK for {path}, got: {}",
            text.lines().next().unwrap_or("")
        );
    }

    // 2. OBS-like WHIP SDP offer: H.264 Main Profile (4d401f) ONLY, zero initial candidates,
    //    sent with `Expect: 100-continue` (libcurl behavior for >1KB SDP bodies).
    let offer_sdp = concat!(
        "v=0\r\n",
        "o=- 42 2 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0 1\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:0\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:obs1\r\n",
        "a=ice-pwd:obspassword12345678901234\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:111 opus/48000/2\r\n",
        "a=fmtp:111 minptime=10;useinbandfec=1\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 96\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:1\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:obs1\r\n",
        "a=ice-pwd:obspassword12345678901234\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:96 H264/90000\r\n",
        "a=fmtp:96 packetization-mode=1;profile-level-id=4d401f;level-asymmetry-allowed=1\r\n",
    );

    let mut sock = TcpStream::connect(addr).await.unwrap();
    let hdrs = format!(
        "POST /whip?app=live&stream=obs_main HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/sdp\r\nExpect: 100-continue\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        offer_sdp.len()
    );
    sock.write_all(hdrs.as_bytes()).await.unwrap();

    let mut cont_buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut cont_buf))
        .await
        .expect("server must reply 100 Continue immediately")
        .unwrap();
    let cont_str = std::str::from_utf8(&cont_buf[..n]).unwrap();
    assert!(
        cont_str.starts_with("HTTP/1.1 100 Continue\r\n\r\n"),
        "expected 100 Continue, got: {cont_str:?}"
    );

    sock.write_all(offer_sdp.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let resp = String::from_utf8(raw).unwrap();
    let (resp_hdrs, answer_sdp) = resp.split_once("\r\n\r\n").unwrap();
    assert!(
        resp_hdrs.starts_with("HTTP/1.1 201 Created"),
        "expected 201 Created, got: {resp_hdrs}"
    );
    let location = resp_hdrs
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("location")
                .then(|| v.trim().to_owned())
        })
        .expect("Location header missing");

    // Verify video m-line was accepted (port != 0), DTLS role is passive, and 127.0.0.1 host candidate is present.
    assert!(
        answer_sdp.contains("m=video 9 "),
        "Main Profile H.264 must not be rejected with port 0:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("a=setup:passive"),
        "WHIP answer should use a=setup:passive:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains(" 127.0.0.1 "),
        "WHIP answer must include 127.0.0.1 loopback candidate:\n{answer_sdp}"
    );

    // 3. Trickle ICE PATCH to Location must return 204 No Content and apply candidate.
    let trickle_frag = concat!(
        "a=ice-ufrag:obs1\r\n",
        "a=ice-pwd:obspassword12345678901234\r\n",
        "m=audio 9 RTP/AVP 0\r\n",
        "a=mid:0\r\n",
        "a=candidate:1 1 udp 2122260223 127.0.0.1 54321 typ host\r\n",
        "a=end-of-candidates\r\n",
    );
    let mut patch_sock = TcpStream::connect(addr).await.unwrap();
    let patch_req = format!(
        "PATCH {location} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/trickle-ice-sdpfrag\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{trickle_frag}",
        trickle_frag.len()
    );
    patch_sock.write_all(patch_req.as_bytes()).await.unwrap();
    let mut patch_raw = Vec::new();
    patch_sock.read_to_end(&mut patch_raw).await.unwrap();
    let patch_resp = String::from_utf8(patch_raw).unwrap();
    assert!(
        patch_resp.starts_with("HTTP/1.1 204 No Content"),
        "expected 204 No Content for Trickle ICE PATCH, got: {patch_resp}"
    );

    assert_eq!(http_delete(addr, &location).await, 200);
}

#[tokio::test]
async fn whip_chrome_offer_with_av1_vp8_vp9_negotiates_h264_and_opus() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    // Simulates a Chrome 121+ getDisplayMedia/getUserMedia WHIP SDP offer that lists
    // VP8, VP9, and AV1 (with RTX) ahead of H.264, plus RED and G722 on audio.
    let offer_sdp = concat!(
        "v=0\r\n",
        "o=- 7234567890123456789 2 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0 1\r\n",
        "a=msid-semantic: WMS chrome-screen\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111 63 9 0 8\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:0\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:chr1\r\n",
        "a=ice-pwd:chromepassword123456789012\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:111 opus/48000/2\r\n",
        "a=fmtp:111 minptime=10;useinbandfec=1\r\n",
        "a=rtpmap:63 red/48000/2\r\n",
        "a=fmtp:63 111/111\r\n",
        "a=rtpmap:9 G722/8000\r\n",
        "a=rtpmap:0 PCMU/8000\r\n",
        "a=rtpmap:8 PCMA/8000\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 96 97 98 99 45 46 102 103 108 109\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:1\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:chr1\r\n",
        "a=ice-pwd:chromepassword123456789012\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:96 VP8/90000\r\n",
        "a=rtpmap:97 rtx/90000\r\n",
        "a=fmtp:97 apt=96\r\n",
        "a=rtpmap:98 VP9/90000\r\n",
        "a=fmtp:98 profile-id=0\r\n",
        "a=rtpmap:99 rtx/90000\r\n",
        "a=fmtp:99 apt=98\r\n",
        "a=rtpmap:45 AV1/90000\r\n",
        "a=fmtp:45 level-idx=5;profile=0;tier=0\r\n",
        "a=rtpmap:46 rtx/90000\r\n",
        "a=fmtp:46 apt=45\r\n",
        "a=rtpmap:102 H264/90000\r\n",
        "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
        "a=rtpmap:103 rtx/90000\r\n",
        "a=fmtp:103 apt=102\r\n",
        "a=rtpmap:108 H264/90000\r\n",
        "a=fmtp:108 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n",
        "a=rtpmap:109 rtx/90000\r\n",
        "a=fmtp:109 apt=108\r\n",
    );

    let (status, location, answer_sdp) =
        http_post_sdp(addr, "/whip?app=live&stream=chrome_screen", offer_sdp).await;
    assert_eq!(status, 201, "WHIP offer with AV1/VP8/VP9 failed:\n{answer_sdp}");

    assert!(
        answer_sdp.contains("m=video 9 "),
        "video m-line must be accepted:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("m=audio 9 "),
        "audio m-line must be accepted:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("H264/90000"),
        "answer must negotiate H.264:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("opus/48000/2"),
        "answer must negotiate Opus:\n{answer_sdp}"
    );
    for unsupported in ["AV1/90000", "VP8/90000", "VP9/90000", "G722/8000"] {
        assert!(
            !answer_sdp.contains(unsupported),
            "answer must not advertise unsupported codec {unsupported}:\n{answer_sdp}"
        );
    }

    assert_eq!(http_delete(addr, &location).await, 200);
}

#[tokio::test]
async fn whip_av1_preferred_negotiation_and_srtp_whep_loopback() {
    use smallvec::SmallVec;
    use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters;
    use xiu_codec::av1::{write_uleb128, OBU_FRAME, OBU_SEQUENCE_HEADER};
    use xiu_core::ring::GopRingBuffer;
    use xwebrtc::rtp::{Av1RtpDepacketizer, WebRtcRtpPacketizer};
    use xwebrtc::MIME_TYPE_AV1;

    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    // 1. Verify OBS / setCodecPreferences([AV1, H264]) WHIP offer with AV1 #1 negotiates AV1/90000!
    let av1_pref_offer = concat!(
        "v=0\r\n",
        "o=- 8234567890123456789 2 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 45 46 102\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:0\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:av1p\r\n",
        "a=ice-pwd:av1preferredpassword123456\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:45 AV1/90000\r\n",
        "a=fmtp:45 level-idx=5;profile=0;tier=0\r\n",
        "a=rtpmap:46 rtx/90000\r\n",
        "a=fmtp:46 apt=45\r\n",
        "a=rtpmap:102 H264/90000\r\n",
        "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
    );
    let (st_pref, loc_pref, ans_pref) =
        http_post_sdp(addr, "/whip?app=live&stream=av1_pref_sdp", av1_pref_offer).await;
    assert_eq!(st_pref, 201, "AV1-preferred WHIP failed:\n{ans_pref}");
    assert!(
        ans_pref.to_ascii_lowercase().contains("av1/90000"),
        "AV1-preferred WHIP must negotiate AV1/90000:\n{ans_pref}"
    );
    assert_eq!(http_delete(addr, &loc_pref).await, 200);

    // 2. Full SRTP loopback: WHIP (AV1 1920x1080 + Opus) -> GopRingBuffer -> WHEP (AV1 + Opus).
    let build_av1_client_api = || {
        install_default_crypto_provider();
        let mut m = MediaEngine::default();
        m.register_codec(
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
            RTPCodecType::Audio,
        )
        .unwrap();
        m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_AV1.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: "level-idx=8;profile=0;tier=0".to_owned(),
                    rtcp_feedback: Vec::new(),
                },
                payload_type: 45,
                ..Default::default()
            },
            RTPCodecType::Video,
        )
        .unwrap();
        let reg = register_default_interceptors(Registry::new(), &mut m).unwrap();
        APIBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(reg)
            .build()
    };

    let pub_api = build_av1_client_api();
    let pub_pc = Arc::new(
        pub_api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let v_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_AV1.to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "av1-pub".to_owned(),
    ));
    let a_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            ..Default::default()
        },
        "audio".to_owned(),
        "av1-pub".to_owned(),
    ));
    let vs = pub_pc
        .add_track(Arc::clone(&v_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();
    let asnd = pub_pc
        .add_track(Arc::clone(&a_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();
    tokio::spawn(async move {
        let mut b = [0u8; 1500];
        while vs.read(&mut b).await.is_ok() {}
    });
    tokio::spawn(async move {
        let mut b = [0u8; 1500];
        while asnd.read(&mut b).await.is_ok() {}
    });

    let (pub_conn_tx, pub_conn_rx) = tokio::sync::oneshot::channel();
    let pub_conn_slot = Arc::new(parking_lot::Mutex::new(Some(pub_conn_tx)));
    pub_pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
        if s == RTCPeerConnectionState::Connected {
            if let Some(tx) = pub_conn_slot.lock().take() {
                let _ = tx.send(());
            }
        }
        Box::pin(async {})
    }));

    let pub_offer = pub_pc.create_offer(None).await.unwrap();
    let mut pub_gather = pub_pc.gathering_complete_promise().await;
    pub_pc.set_local_description(pub_offer).await.unwrap();
    let _ = pub_gather.recv().await;
    let (whip_st, whip_loc, whip_ans) = http_post_sdp(
        addr,
        "/whip?app=live&stream=av1_loop",
        &pub_pc.local_description().await.unwrap().sdp,
    )
    .await;
    assert_eq!(whip_st, 201);
    pub_pc
        .set_remote_description(RTCSessionDescription::answer(whip_ans).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), pub_conn_rx)
        .await
        .unwrap()
        .unwrap();

    // Build 1080p OBU_SEQUENCE_HEADER + fragmented keyframe OBU_FRAME + inter OBU_FRAME
    let seq_payload: &[u8] = &[
        0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
    ];
    let mut seq_vec = vec![(OBU_SEQUENCE_HEADER << 3) | 0x02, seq_payload.len() as u8];
    seq_vec.extend_from_slice(seq_payload);
    let seq_obu = Bytes::from(seq_vec);

    let mut kf_payload = vec![0x66u8; 2800];
    kf_payload[0] = 0x10; // KEY_FRAME
    let mut kf_vec = vec![(OBU_FRAME << 3) | 0x02];
    write_uleb128(kf_payload.len(), &mut kf_vec);
    kf_vec.extend_from_slice(&kf_payload);
    let kf_obu = Bytes::from(kf_vec);

    let inter_obu = Bytes::from_static(&[(OBU_FRAME << 3) | 0x02, 0x04, 0x30, 0x01, 0x02, 0x03]);

    // Spawn continuous AV1 + Opus publisher task
    let pub_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pub_stop_bg = Arc::clone(&pub_stop);
    let vt_bg = Arc::clone(&v_track);
    let at_bg = Arc::clone(&a_track);
    tokio::spawn(async move {
        let opus_enc =
            OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio).unwrap();
        let mut pcm = vec![2000i16; 960 * 2];
        let mut opus_buf = vec![0u8; 512];
        let mut pktzr = WebRtcRtpPacketizer::new(100, 200);
        let mut batch: SmallVec<[RtpPacket; 16]> = SmallVec::new();
        let mut step = 0u32;
        while !pub_stop_bg.load(Ordering::Relaxed) {
            pcm[0] = (step as i16).wrapping_mul(31);
            let n = opus_enc.encode(&pcm, &mut opus_buf).unwrap();
            if let Some(ap) = pktzr.pack_opus(&Bytes::copy_from_slice(&opus_buf[..n]), step * 960) {
                let _ = at_bg.write_rtp(&ap).await;
            }
            batch.clear();
            if step.is_multiple_of(10) {
                pktzr.pack_av1(
                    &[seq_obu.clone(), kf_obu.clone()],
                    true,
                    None,
                    step * 1800,
                    &mut batch,
                );
            } else {
                pktzr.pack_av1(
                    std::slice::from_ref(&inter_obu),
                    false,
                    None,
                    step * 1800,
                    &mut batch,
                );
            }
            for vp in &batch {
                let _ = vt_bg.write_rtp(vp).await;
            }
            step += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    // Wait for Hub stream to register VideoCodecConfig::Av1 (1920x1080)
    let key = StreamKey::new("live", "av1_loop").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((s, _)) = hub
                .subscribe_or_pull(
                    &key,
                    LagPolicy::LiveSmooth { initial_gops: 1 },
                    Duration::from_millis(100),
                )
                .await
            {
                if matches!(
                    s.ring.tracks.load().video.as_deref(),
                    Some(VideoCodecConfig::Av1 {
                        width: 1920,
                        height: 1080,
                        ..
                    })
                ) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Hub never populated 1920x1080 VideoCodecConfig::Av1 from WHIP");

    // Subscribe via WHEP with AV1 client PeerConnection
    let sub_api = build_av1_client_api();
    let sub_pc = Arc::new(
        sub_api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    for kind in [RTPCodecType::Video, RTPCodecType::Audio] {
        sub_pc
            .add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await
            .unwrap();
    }

    let rx_ring = GopRingBuffer::new(32);
    let rx_ring_cb = Arc::clone(&rx_ring);
    let rx_opus = Arc::new(AtomicUsize::new(0));
    let rx_opus_cb = Arc::clone(&rx_opus);

    sub_pc.on_track(Box::new(move |track, _, _| {
        let mime = track.codec().capability.mime_type.to_ascii_lowercase();
        let rr = Arc::clone(&rx_ring_cb);
        let ro = Arc::clone(&rx_opus_cb);
        tokio::spawn(async move {
            if mime == "video/av1" {
                let mut depkt = Av1RtpDepacketizer::new(90_000);
                while let Ok((pkt, _)) = track.read_rtp().await {
                    depkt.push_rtp(&pkt, &rr);
                }
            } else if mime == "audio/opus" {
                while track.read_rtp().await.is_ok() {
                    ro.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        Box::pin(async {})
    }));

    let sub_offer = sub_pc.create_offer(None).await.unwrap();
    let mut sub_gather = sub_pc.gathering_complete_promise().await;
    sub_pc.set_local_description(sub_offer).await.unwrap();
    let _ = sub_gather.recv().await;
    let (whep_st, whep_loc, whep_ans) = http_post_sdp(
        addr,
        "/whep?app=live&stream=av1_loop",
        &sub_pc.local_description().await.unwrap().sdp,
    )
    .await;
    assert_eq!(whep_st, 201, "WHEP AV1 failed:\n{whep_ans}");
    assert!(
        whep_ans.to_ascii_lowercase().contains("av1/90000"),
        "WHEP answer must negotiate AV1/90000:\n{whep_ans}"
    );
    sub_pc
        .set_remote_description(RTCSessionDescription::answer(whep_ans).unwrap())
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(6), async {
        while rx_ring.in_frames.load(Ordering::Relaxed) < 4
            || rx_opus.load(Ordering::Relaxed) < 4
            || rx_ring.tracks.load().video.is_none()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("WHEP subscriber did not receive AV1 video + Opus frames");

    assert!(matches!(
        rx_ring.tracks.load().video.as_deref(),
        Some(VideoCodecConfig::Av1 {
            width: 1920,
            height: 1080,
            ..
        })
    ));

    pub_stop.store(true, Ordering::Relaxed);
    assert_eq!(http_delete(addr, &whep_loc).await, 200);
    assert_eq!(http_delete(addr, &whip_loc).await, 200);
    let _ = sub_pc.close().await;
    let _ = pub_pc.close().await;
}

#[tokio::test]
async fn web_ui_serves_whep_player_and_whip_publisher_routes() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    async fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (hdrs, body) = text.split_once("\r\n\r\n").unwrap();
        let status: u16 = hdrs
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_owned())
    }

    let (st, body) = http_get(addr, "/").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Player"));
    assert!(body.contains("WHEP · RFC 9725"));

    let (st, body) = http_get(addr, "/live/cam01").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Player"));
    assert!(body.contains("live/cam01"));
    assert!(body.contains("/live/cam01/publish"));

    let (st, body) = http_get(addr, "/live/cam01/publish").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Publisher"));
    assert!(body.contains("WHIP · RFC 9725"));
    assert!(body.contains("live/cam01"));
    assert!(body.contains("<option value=\"file\">"));

    let (st, body) = http_get(addr, "/publish?app=demo&stream=s1").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Publisher"));
    assert!(body.contains("demo/s1"));

    let (st, _) = http_get(addr, "/a/b/c/d").await;
    assert_eq!(st, 404);
}
