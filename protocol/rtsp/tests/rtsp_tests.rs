use base64::{engine::general_purpose, Engine as _};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xiu_codec::av1::{
    build_av1c_from_seq_header, write_uleb128, OBU_FRAME, OBU_FRAME_HEADER, OBU_SEQUENCE_HEADER,
    OBU_TILE_GROUP,
};
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};
use xrtsp::relay::pull_client_manager::RtspPullClientManager;
use xrtsp::rtsp::RtspServer;
use xrtsp::rtsp_transport::ProtocolType;
use xrtsp::session::client_session::RtspClientSession;
use xrtsp::session::define::ClientSessionType;

fn sample_h264_sps_pps() -> (Bytes, Bytes) {
    let sps = general_purpose::STANDARD
        .decode("Z2QAFqyyAUBf8uAiAAADAAIAAAMAPB4sXJA=")
        .unwrap();
    let pps = general_purpose::STANDARD.decode("aOvDyyLA").unwrap();
    (Bytes::from(sps), Bytes::from(pps))
}

async fn spawn_test_rtsp_server(hub: Arc<Hub>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _ = RtspServer::serve_listener(listener, hub, None).await;
    });
    addr
}

fn push_sample_gop(ring: &xiu_core::ring::GopRingBuffer) {
    let (sps, pps) = sample_h264_sps_pps();
    ring.set_video_config(VideoCodecConfig::H264 {
        sps,
        pps,
        width: 320,
        height: 240,
    });
    ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    let mut idr = vec![0x65];
    idr.extend((0..2000usize).map(|i| (i & 0xFF) as u8));
    let idr_bytes = Bytes::from(idr);
    ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            total_bytes: idr_bytes.len(),
            units: Arc::from([idr_bytes]),
        },
    }));
    ring.push(Arc::new(MediaFrame {
        dts_us: 21_333,
        pts_us: 21_333,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
        },
    }));
    let p_bytes = Bytes::from_static(&[0x41, 0x9A, 0x22, 0x33, 0x44]);
    ring.push(Arc::new(MediaFrame {
        dts_us: 66_667,
        pts_us: 66_667,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: false,
            total_bytes: p_bytes.len(),
            units: Arc::from([p_bytes]),
        },
    }));
}

#[tokio::test]
async fn rtsp_tcp_announce_and_play_and_udp_play_end_to_end() {
    let src_hub = Hub::new();
    let server_hub = Hub::new();
    let tcp_dst_hub = Hub::new();
    let udp_dst_hub = Hub::new();

    let server_addr = spawn_test_rtsp_server(Arc::clone(&server_hub)).await;
    let key = StreamKey::new("live", "cam").unwrap();

    let src_pub = src_hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    push_sample_gop(&src_pub.stream.ring);

    let mut push_rx = server_hub.watch_publish();
    let server_addr_push = server_addr.clone();
    let src_hub_clone = Arc::clone(&src_hub);
    let push_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_push,
            "live/cam".to_string(),
            ProtocolType::TCP,
            src_hub_clone,
            ClientSessionType::Push,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let published_key = tokio::time::timeout(Duration::from_secs(3), push_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published_key, key);

    let (_, mut srv_reader) = server_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let (mut got_video, mut got_audio) = (false, false);
    while !(got_video && got_audio) {
        match tokio::time::timeout(Duration::from_secs(3), srv_reader.next_batch(8))
            .await
            .unwrap()
        {
            ReadBatch::Frames { items, .. } => {
                for f in items {
                    match &f.payload {
                        FramePayload::Video { .. } => got_video = true,
                        FramePayload::Audio { .. } => got_audio = true,
                        _ => {}
                    }
                }
            }
            ReadBatch::TracksUpdated(_) => {}
            ReadBatch::Closed => panic!("unexpected close"),
        }
    }

    let mut tcp_rx = tcp_dst_hub.watch_publish();
    let server_addr_tcp = server_addr.clone();
    let tcp_hub_clone = Arc::clone(&tcp_dst_hub);
    let tcp_pull_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_tcp,
            "live/cam".to_string(),
            ProtocolType::TCP,
            tcp_hub_clone,
            ClientSessionType::Pull,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let mut udp_rx = udp_dst_hub.watch_publish();
    let server_addr_udp = server_addr.clone();
    let udp_hub_clone = Arc::clone(&udp_dst_hub);
    let udp_pull_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_udp,
            "live/cam".to_string(),
            ProtocolType::UDP,
            udp_hub_clone,
            ClientSessionType::Pull,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let _ = tokio::time::timeout(Duration::from_secs(3), tcp_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), udp_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let (_, mut tcp_reader) = tcp_dst_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let (_, mut udp_reader) = udp_dst_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();

    let live_p = Bytes::from_static(&[0x41, 0x9A, 0x55, 0x66, 0x77]);
    src_pub.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 133_333,
        pts_us: 133_333,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: false,
            total_bytes: live_p.len(),
            units: Arc::from([live_p]),
        },
    }));
    src_pub.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 150_000,
        pts_us: 150_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
        },
    }));

    for reader in [&mut tcp_reader, &mut udp_reader] {
        let (mut v_ok, mut a_ok) = (false, false);
        while !(v_ok && a_ok) {
            match tokio::time::timeout(Duration::from_secs(3), reader.next_batch(8))
                .await
                .unwrap()
            {
                ReadBatch::Frames { items, .. } => {
                    for f in items {
                        match &f.payload {
                            FramePayload::Video { .. } => v_ok = true,
                            FramePayload::Audio { .. } => a_ok = true,
                            _ => {}
                        }
                    }
                }
                ReadBatch::TracksUpdated(_) => {}
                ReadBatch::Closed => panic!("unexpected close"),
            }
        }
    }

    drop(src_pub);
    push_handle.abort();
    tcp_pull_handle.abort();
    udp_pull_handle.abort();
}

fn build_obu_with_size(obu_type: u8, payload: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(6 + payload.len());
    out.push((obu_type << 3) | 0x02);
    write_uleb128(payload.len(), &mut out);
    out.extend_from_slice(payload);
    Bytes::from(out)
}

fn push_sample_av1_gop(ring: &xiu_core::ring::GopRingBuffer) {
    let seq_obu = build_obu_with_size(
        OBU_SEQUENCE_HEADER,
        &[
            0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
        ],
    );
    let (av1c, norm_seq, width, height) = build_av1c_from_seq_header(&seq_obu).unwrap();
    ring.set_video_config(VideoCodecConfig::Av1 {
        seq_header_obu: norm_seq,
        raw_av1c: av1c,
        width,
        height,
    });
    ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    let mut kf_payload = vec![0xAAu8; 4200];
    kf_payload[0] = 0x10;
    let kf_obu = build_obu_with_size(OBU_FRAME, &kf_payload);
    ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Video {
            codec: VideoCodec::Av1,
            is_keyframe: true,
            total_bytes: kf_obu.len(),
            units: Arc::from([kf_obu]),
        },
    }));
    ring.push(Arc::new(MediaFrame {
        dts_us: 20_000,
        pts_us: 20_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
        },
    }));
    let fh = build_obu_with_size(OBU_FRAME_HEADER, &[0x30, 0x11, 0x22]);
    let tg = build_obu_with_size(OBU_TILE_GROUP, &[0x77; 64]);
    ring.push(Arc::new(MediaFrame {
        dts_us: 40_000,
        pts_us: 40_000,
        payload: FramePayload::Video {
            codec: VideoCodec::Av1,
            is_keyframe: false,
            total_bytes: fh.len() + tg.len(),
            units: Arc::from([fh, tg]),
        },
    }));
}

#[tokio::test]
async fn rtsp_av1_tcp_announce_and_tcp_udp_play_end_to_end() {
    let src_hub = Hub::new();
    let server_hub = Hub::new();
    let tcp_dst_hub = Hub::new();
    let udp_dst_hub = Hub::new();

    let server_addr = spawn_test_rtsp_server(Arc::clone(&server_hub)).await;
    let key = StreamKey::new("live", "av1cam").unwrap();

    let src_pub = src_hub
        .publish(key.clone(), "moq", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    push_sample_av1_gop(&src_pub.stream.ring);

    let mut push_rx = server_hub.watch_publish();
    let server_addr_push = server_addr.clone();
    let src_hub_clone = Arc::clone(&src_hub);
    let push_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_push,
            "live/av1cam".to_string(),
            ProtocolType::TCP,
            src_hub_clone,
            ClientSessionType::Push,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let published_key = tokio::time::timeout(Duration::from_secs(3), push_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published_key, key);

    let (srv_stream, mut srv_reader) = server_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let mut got_av1 = false;
    while !got_av1 {
        match tokio::time::timeout(Duration::from_secs(3), srv_reader.next_batch(8))
            .await
            .unwrap()
        {
            ReadBatch::Frames { items, .. } => {
                got_av1 |= items.iter().any(|f| {
                    matches!(
                        &f.payload,
                        FramePayload::Video {
                            codec: VideoCodec::Av1,
                            is_keyframe: true,
                            ..
                        }
                    )
                });
            }
            ReadBatch::TracksUpdated(_) => {}
            ReadBatch::Closed => panic!("unexpected close"),
        }
    }
    assert!(matches!(
        srv_stream.ring.tracks.load_full().video.as_deref(),
        Some(VideoCodecConfig::Av1 {
            width: 1920,
            height: 1080,
            ..
        })
    ));

    let mut tcp_rx = tcp_dst_hub.watch_publish();
    let server_addr_tcp = server_addr.clone();
    let tcp_hub_clone = Arc::clone(&tcp_dst_hub);
    let tcp_pull_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_tcp,
            "live/av1cam".to_string(),
            ProtocolType::TCP,
            tcp_hub_clone,
            ClientSessionType::Pull,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let mut udp_rx = udp_dst_hub.watch_publish();
    let server_addr_udp = server_addr.clone();
    let udp_hub_clone = Arc::clone(&udp_dst_hub);
    let udp_pull_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_udp,
            "live/av1cam".to_string(),
            ProtocolType::UDP,
            udp_hub_clone,
            ClientSessionType::Pull,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let _ = tokio::time::timeout(Duration::from_secs(3), tcp_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), udp_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let (tcp_stream, mut tcp_reader) = tcp_dst_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let (udp_stream, mut udp_reader) = udp_dst_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();

    let live_av1 = build_obu_with_size(OBU_FRAME, &[0x30, 0x44, 0x55, 0x66]);
    src_pub.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 80_000,
        pts_us: 80_000,
        payload: FramePayload::Video {
            codec: VideoCodec::Av1,
            is_keyframe: false,
            total_bytes: live_av1.len(),
            units: Arc::from([live_av1]),
        },
    }));

    for (dst_stream, reader) in [
        (&tcp_stream, &mut tcp_reader),
        (&udp_stream, &mut udp_reader),
    ] {
        let mut v_ok = false;
        while !v_ok {
            match tokio::time::timeout(Duration::from_secs(3), reader.next_batch(8))
                .await
                .unwrap()
            {
                ReadBatch::Frames { items, .. } => {
                    v_ok |= items.iter().any(|f| {
                        matches!(
                            &f.payload,
                            FramePayload::Video {
                                codec: VideoCodec::Av1,
                                ..
                            }
                        )
                    });
                }
                ReadBatch::TracksUpdated(_) => {}
                ReadBatch::Closed => panic!("unexpected close"),
            }
        }
        assert!(matches!(
            dst_stream.ring.tracks.load_full().video.as_deref(),
            Some(VideoCodecConfig::Av1 {
                width: 1920,
                height: 1080,
                ..
            })
        ));
    }

    drop(src_pub);
    push_handle.abort();
    tcp_pull_handle.abort();
    udp_pull_handle.abort();
}

#[tokio::test]
async fn rtsp_pull_relay_manager_reconnects_and_stops_cleanly() {
    let upstream_hub = Hub::new();
    let downstream_hub = Hub::new();
    let upstream_addr = spawn_test_rtsp_server(Arc::clone(&upstream_hub)).await;

    let manager = RtspPullClientManager::new(Arc::clone(&downstream_hub));
    let key = StreamKey::new("live", "relay").unwrap();
    let mut down_watch = downstream_hub.watch_publish();

    manager
        .start_pull(
            "relay-1".to_string(),
            "live/relay".to_string(),
            upstream_addr,
        )
        .unwrap();

    let up_pub1 = upstream_hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    push_sample_gop(&up_pub1.stream.ring);

    let pub1 = tokio::time::timeout(Duration::from_secs(3), down_watch.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pub1, key);

    let (_, mut down_reader1) = downstream_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    drop(up_pub1);
    loop {
        if matches!(
            tokio::time::timeout(Duration::from_secs(3), down_reader1.next_batch(8))
                .await
                .unwrap(),
            ReadBatch::Closed
        ) {
            break;
        }
    }

    let up_pub2 = upstream_hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    push_sample_gop(&up_pub2.stream.ring);

    let pub2 = tokio::time::timeout(Duration::from_secs(3), down_watch.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pub2, key);

    assert!(manager.stop_pull("relay-1"));
    drop(up_pub2);
}

#[tokio::test]
async fn rtsp_tcp_publish_survives_malformed_rtp_payload() {
    async fn request(conn: &mut TcpStream, request: String) {
        conn.write_all(request.as_bytes()).await.unwrap();
        let mut buf = [0; 4096];
        let n = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf))
            .await
            .expect("rtsp response")
            .unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("RTSP/1.0 200 "), "{resp}");
    }
    fn interleaved_rtp(seq: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![b'$', 0];
        out.extend_from_slice(&(12 + payload.len() as u16).to_be_bytes());
        out.extend_from_slice(&[0x80, 0x80 | 96]);
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&timestamp.to_be_bytes());
        out.extend_from_slice(&1_u32.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    let hub = Hub::new();
    let addr = spawn_test_rtsp_server(Arc::clone(&hub)).await;
    let uri = format!("rtsp://{addr}/live/cam");
    let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
        m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n\
        a=control:streamid=0\r\n";

    let mut conn = TcpStream::connect(&addr).await.unwrap();
    request(
        &mut conn,
        format!(
            "ANNOUNCE {uri} RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        ),
    )
    .await;
    request(
        &mut conn,
        format!(
            "SETUP {uri}/streamid=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n"
        ),
    )
    .await;
    request(
        &mut conn,
        format!("RECORD {uri} RTSP/1.0\r\nCSeq: 3\r\n\r\n"),
    )
    .await;

    let key = StreamKey::new("live", "cam").unwrap();
    let (_stream, mut reader) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();

    // A STAP-A whose NAL unit is longer than the packet, followed by a valid IDR slice.
    conn.write_all(&interleaved_rtp(1, 0, &[24, 0xFF, 0xFF, 0x67]))
        .await
        .unwrap();
    conn.write_all(&interleaved_rtp(2, 3_000, &[0x65, 0x88, 0x80]))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match reader.next_batch(8).await {
                ReadBatch::Frames { items, .. } if !items.is_empty() => break,
                ReadBatch::Closed => panic!("publish session was closed"),
                _ => {}
            }
        }
    })
    .await
    .expect("frame after the malformed packet");
}
