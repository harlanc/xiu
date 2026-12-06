use bytes::Bytes;
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

use rtmp::chunk::{
    define::CHUNK_SIZE,
    unpacketizer::{ChunkUnpacketizer, UnpackResult},
};
use rtmp::messages::{define::RtmpMessageData, parser::MessageParser};
use rtmp::relay::{pull_client::PullClient, push_client::PushClient};
use rtmp::session::play::{encode_audio_seq_msg, encode_media_frame_msg, encode_video_seq_msg};
use rtmp::session::publish::RtmpPublisher;
use rtmp::session::server_session::ServerSession;
use xiu_core::hub::Hub;
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};

#[tokio::test]
async fn rtmp_vectored_multi_chunk_keyframe_and_extended_ts_roundtrip() {
    let mut queue = VectoredPacketQueue::new();
    let mut parts: SmallVec<[Bytes; 16]> = SmallVec::new();

    let vcfg = VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f, 0x96, 0x54]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    };
    let acfg = AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    };

    encode_video_seq_msg(&vcfg, 1, CHUNK_SIZE as usize, &mut parts, &mut queue);
    encode_audio_seq_msg(&acfg, 1, CHUNK_SIZE as usize, &mut parts, &mut queue);

    // Large 9500-byte keyframe (> 2 * 4096 chunks) with extended timestamp >= 0xFFFFFF
    let big_idr = Bytes::from(vec![0x65_u8; 9_500]);
    let ext_ts_ms: i64 = 0x0102_0304;
    let keyframe = MediaFrame {
        dts_us: ext_ts_ms * 1_000,
        pts_us: (ext_ts_ms + 33) * 1_000,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            total_bytes: big_idr.len(),
            units: Arc::from([big_idr.clone()]),
        },
    };
    encode_media_frame_msg(&keyframe, 1, CHUNK_SIZE as usize, &mut parts, &mut queue).unwrap();

    let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);
    let _ = queue
        .flush_vectored(&mut writer, Duration::from_secs(2))
        .await
        .unwrap();
    drop(writer);

    let mut wire = Vec::new();
    reader.read_to_end(&mut wire).await.unwrap();

    let mut unpkt = ChunkUnpacketizer::new();
    unpkt.update_max_chunk_size(CHUNK_SIZE as usize);
    unpkt.extend_data(&wire);

    let UnpackResult::Chunks(chunks) = unpkt.read_chunks().unwrap() else {
        panic!("expected unpacked RTMP chunks");
    };
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[2].message_header.timestamp, ext_ts_ms as u32);

    let hub = Hub::new();
    let mut pub_ctx = RtmpPublisher::start(&hub, "live", "unit", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    for c in chunks {
        let ts = c.message_header.timestamp;
        if let Some(msg) = MessageParser::new(c).parse().unwrap() {
            match msg {
                RtmpMessageData::VideoData { data } => pub_ctx.on_video_data(data.freeze(), ts),
                RtmpMessageData::AudioData { data } => pub_ctx.on_audio_data(data.freeze(), ts),
                _ => {}
            }
        }
    }

    let key = StreamKey::new("live", "unit").unwrap();
    let (_s, mut ring_reader) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    match ring_reader.next_batch(8).await {
        ReadBatch::TracksUpdated(cat) => {
            assert!(cat.video.is_some());
            assert!(cat.audio.is_some());
        }
        other => panic!("expected TracksUpdated, got {other:?}"),
    }
    match ring_reader.next_batch(8).await {
        ReadBatch::Frames { items, .. } => {
            assert_eq!(items.len(), 1);
            assert!(items[0].is_video_keyframe());
            assert_eq!(items[0].byte_len(), 9_500);
            assert_eq!(items[0].pts_us - items[0].dts_us, 33_000);
        }
        other => panic!("expected Frames, got {other:?}"),
    }
}

async fn spawn_test_rtmp_server(hub: Arc<Hub>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut sess = ServerSession::new(stream, Arc::clone(&hub), 1, None, None);
            tokio::spawn(async move {
                let _ = sess.run().await;
            });
        }
    });
    port
}

#[tokio::test]
async fn rtmp_push_and_pull_relay_end_to_end_over_tcp() {
    let origin_hub = Hub::new();
    let edge_push_hub = Hub::new();
    let edge_pull_hub = Hub::new();

    let origin_port = spawn_test_rtmp_server(Arc::clone(&origin_hub)).await;
    let edge_push_port = spawn_test_rtmp_server(Arc::clone(&edge_push_hub)).await;

    // 1. Start PushClient from origin_hub -> edge_push_port
    let mut push_relay = PushClient::new(
        format!("127.0.0.1:{edge_push_port}"),
        Arc::clone(&origin_hub),
    );
    tokio::spawn(async move {
        let _ = push_relay.run().await;
    });

    // 2. Start PullClient on edge_pull_hub <- origin_port
    let (pull_tx, pull_rx) = tokio::sync::mpsc::channel(16);
    edge_pull_hub.set_pull_trigger(pull_tx);
    let mut pull_relay = PullClient::new(
        format!("127.0.0.1:{origin_port}"),
        Arc::clone(&edge_pull_hub),
        pull_rx,
    );
    tokio::spawn(async move {
        let _ = pull_relay.run().await;
    });

    // Publish synthetic H.264 + AAC stream into origin_hub
    let key = StreamKey::new("live", "relay_test").unwrap();
    let guard = origin_hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });
    guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            total_bytes: 32,
            units: Arc::from([Bytes::from(vec![0x65_u8; 32])]),
        },
    }));
    guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 20_000,
        pts_us: 20_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        },
    }));

    // Verify Push Relay arrived in edge_push_hub
    let mut pushed_reader = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_s, r)) =
                edge_push_hub.subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
            {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("push relay should publish to edge_push_hub");

    assert!(matches!(
        pushed_reader.next_batch(8).await,
        ReadBatch::TracksUpdated(_)
    ));
    match pushed_reader.next_batch(8).await {
        ReadBatch::Frames { items, .. } => assert!(!items.is_empty()),
        other => panic!("expected frames on edge_push_hub, got {other:?}"),
    }

    // Verify On-Demand Pull Relay pulls from origin_port into edge_pull_hub
    let (_pulled_stream, mut pulled_reader) = edge_pull_hub
        .subscribe_or_pull(
            &key,
            LagPolicy::LiveSmooth { initial_gops: 1 },
            Duration::from_secs(3),
        )
        .await
        .expect("pull relay should pull stream from origin");

    assert!(matches!(
        pulled_reader.next_batch(8).await,
        ReadBatch::TracksUpdated(_)
    ));
    match pulled_reader.next_batch(8).await {
        ReadBatch::Frames { items, .. } => assert!(!items.is_empty()),
        other => panic!("expected frames on edge_pull_hub, got {other:?}"),
    }

    drop(guard);
    let _ = TcpStream::connect(("127.0.0.1", origin_port)).await;
}

#[tokio::test]
async fn enhanced_rtmp_av1_coded_frames_packet_type_1_roundtrip() {
    let seq_payload: &[u8] = &[
        0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
    ];
    let mut seq_obu = vec![(1u8 << 3) | 0x02, seq_payload.len() as u8];
    seq_obu.extend_from_slice(seq_payload);
    let (raw_av1c, norm_seq, w, h) = xiu_codec::av1::build_av1c_from_seq_header(&seq_obu).unwrap();
    assert_eq!((w, h), (1920, 1080));

    let vcfg = VideoCodecConfig::Av1 {
        seq_header_obu: norm_seq.clone(),
        raw_av1c,
        width: w,
        height: h,
    };
    let kf_obu = Bytes::from_static(&[(6u8 << 3) | 0x02, 0x03, 0x10, 0xAA, 0xBB]);
    let kf_frame = MediaFrame {
        dts_us: 40_000,
        pts_us: 40_000,
        payload: FramePayload::Video {
            codec: VideoCodec::Av1,
            is_keyframe: true,
            total_bytes: kf_obu.len(),
            units: Arc::from([kf_obu.clone()]),
        },
    };

    let mut queue = VectoredPacketQueue::new();
    let mut parts: SmallVec<[Bytes; 16]> = SmallVec::new();
    encode_video_seq_msg(&vcfg, 1, CHUNK_SIZE as usize, &mut parts, &mut queue);
    encode_media_frame_msg(&kf_frame, 1, CHUNK_SIZE as usize, &mut parts, &mut queue).unwrap();

    let (mut writer, mut reader) = tokio::io::duplex(16 * 1024);
    let _ = queue
        .flush_vectored(&mut writer, Duration::from_secs(2))
        .await
        .unwrap();
    drop(writer);
    let mut wire = Vec::new();
    reader.read_to_end(&mut wire).await.unwrap();

    let mut unpkt = ChunkUnpacketizer::new();
    unpkt.update_max_chunk_size(CHUNK_SIZE as usize);
    unpkt.extend_data(&wire);
    let UnpackResult::Chunks(chunks) = unpkt.read_chunks().unwrap() else {
        panic!("expected chunks");
    };
    assert_eq!(chunks.len(), 2);
    // SequenceStart = 0x90 + "av01"; CodedFrames = 0x91 (NOT 0x93 CodedFramesX!) + "av01"
    assert_eq!(&chunks[0].payload[..5], &[0x90, b'a', b'v', b'0', b'1']);
    assert_eq!(&chunks[1].payload[..5], &[0x91, b'a', b'v', b'0', b'1']);

    let hub = Hub::new();
    let mut pub_ctx = RtmpPublisher::start(&hub, "live", "av1_unit", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    for c in chunks {
        let ts = c.message_header.timestamp;
        if let Some(RtmpMessageData::VideoData { data }) = MessageParser::new(c).parse().unwrap() {
            pub_ctx.on_video_data(data.freeze(), ts);
        }
    }

    let key = StreamKey::new("live", "av1_unit").unwrap();
    let (_s, mut rr) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    match rr.next_batch(8).await {
        ReadBatch::TracksUpdated(cat) => match cat.video.as_deref() {
            Some(VideoCodecConfig::Av1 { width, height, .. }) => {
                assert_eq!((*width, *height), (1920, 1080));
            }
            other => panic!("expected Av1 config, got {other:?}"),
        },
        other => panic!("expected TracksUpdated, got {other:?}"),
    }
    match rr.next_batch(8).await {
        ReadBatch::Frames { items, .. } => {
            assert_eq!(items.len(), 1);
            assert!(items[0].is_video_keyframe());
        }
        other => panic!("expected Frames, got {other:?}"),
    }
}

#[tokio::test]
async fn enhanced_rtmp_negotiation_mixed_hevc_opus_subscribers_and_reconnect_request() {
    use indexmap::IndexMap;
    use rtmp::handshake::{define::ClientHandshakeState, handshake_client::SimpleHandshakeClient};
    use rtmp::netconnection::writer::{ConnectProperties, NetConnection};
    use rtmp::netstream::writer::NetStreamWriter;
    use rtmp::rtmp::RtmpServer;
    use xflv::amf0::Amf0ValueType;

    let hub = Hub::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let hub_srv = Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = RtmpServer::serve_listener(listener, hub_srv, 1, None, None, shutdown_rx).await;
    });

    // Publish H.265 + Opus stream into Hub
    let key = StreamKey::new("live", "ertmp_mix").unwrap();
    let guard = hub
        .publish(key, "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    let vps = Bytes::from_static(&[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF]);
    let sps = Bytes::from_static(&[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x10, 0xE5, 0x96, 0x56, 0x69, 0x24,
    ]);
    let pps = Bytes::from_static(&[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89]);
    guard.stream.ring.set_video_config(VideoCodecConfig::H265 {
        vps,
        sps,
        pps,
        width: 1920,
        height: 1080,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Opus {
        sample_rate: 48_000,
        channels: 2,
    });
    guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Video {
            codec: VideoCodec::H265,
            is_keyframe: true,
            total_bytes: 4,
            units: Arc::from([Bytes::from_static(&[0x26, 0x01, 0xAA, 0xBB])]),
        },
    }));
    guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 20_000,
        pts_us: 20_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Opus,
            data: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
        },
    }));

    async fn connect_and_play(port: u16, announce_enhanced: bool) -> (tokio::net::tcp::OwnedReadHalf, tokio::net::tcp::OwnedWriteHalf, ChunkUnpacketizer, Vec<RtmpMessageData>) {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (mut r, mut w) = stream.into_split();
        let mut hs = SimpleHandshakeClient::new();
        hs.handshake(&mut w).await.unwrap();
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        while total < 1 + 1536 * 2 {
            let n = r.read(&mut buf).await.unwrap();
            total += n;
            hs.extend_data(&buf[..n]);
        }
        hs.handshake(&mut w).await.unwrap();
        assert!(hs.state == ClientHandshakeState::Finish);

        let mut unpkt = ChunkUnpacketizer::new();
        let rem = hs.get_remaining_bytes();
        if !rem.is_empty() {
            unpkt.extend_data(&rem);
        }

        use rtmp::protocol_control_messages::writer::ProtocolControlMessagesWriter;
        let mut props = ConnectProperties::new("live".to_owned());
        props.announce_enhanced = announce_enhanced;
        ProtocolControlMessagesWriter::new(&mut w)
            .write_set_chunk_size(CHUNK_SIZE)
            .await
            .unwrap();
        NetConnection::new(&mut w)
            .write_connect(&1.0, &props)
            .await
            .unwrap();
        NetConnection::new(&mut w)
            .write_create_stream(&2.0)
            .await
            .unwrap();
        NetStreamWriter::new(&mut w)
            .write_play(&0.0, "ertmp_mix", &0.0, &0.0, &false)
            .await
            .unwrap();

        let mut msgs = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            while let Ok(UnpackResult::Chunks(chunks)) = unpkt.read_chunks() {
                for c in chunks {
                    if let Ok(Some(m)) = MessageParser::new(c).parse() {
                        if let RtmpMessageData::SetChunkSize { chunk_size } = &m {
                            unpkt.update_max_chunk_size(*chunk_size as usize);
                        }
                        msgs.push(m);
                    }
                }
            }
            let has_video_frame = msgs.iter().filter(|m| matches!(m, RtmpMessageData::VideoData { .. })).count() >= 2;
            if has_video_frame {
                break;
            }
            let n = tokio::time::timeout(Duration::from_millis(200), r.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            unpkt.extend_data(&buf[..n]);
        }
        (r, w, unpkt, msgs)
    }

    // 1. Enhanced RTMP client receives echoed fourCcList/capsEx + `hvc1` (0x90/0x93) + zero-transcode `Opus` (0x90/0x91)
    let (mut enh_r, _enh_w, mut enh_unpkt, enh_msgs) = connect_and_play(port, true).await;
    let echoed_enhanced = enh_msgs.iter().any(|m| match m {
        RtmpMessageData::Amf0Command {
            command_name: Amf0ValueType::UTF8String(cmd),
            command_object: Amf0ValueType::Object(obj),
            ..
        } if cmd == "_result" => obj.contains_key("fourCcList") && obj.contains_key("capsEx"),
        _ => false,
    });
    assert!(echoed_enhanced, "server _result must echo E-RTMP capabilities");

    let enh_videos: Vec<&[u8]> = enh_msgs
        .iter()
        .filter_map(|m| match m {
            RtmpMessageData::VideoData { data } => Some(data.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(&enh_videos[0][..5], &[0x90, b'h', b'v', b'c', b'1']);
    assert_eq!(&enh_videos[1][..5], &[0x93, b'h', b'v', b'c', b'1']);

    let enh_audios: Vec<&[u8]> = enh_msgs
        .iter()
        .filter_map(|m| match m {
            RtmpMessageData::AudioData { data } => Some(data.as_ref()),
            _ => None,
        })
        .collect();
    assert!(enh_audios.len() >= 2);
    assert_eq!(&enh_audios[0][..5], &[0x90, b'O', b'p', b'u', b's']);
    assert_eq!(&enh_audios[1][..5], &[0x91, b'O', b'p', b'u', b's']);

    // 2. Legacy RTMP client on the SAME stream receives fallback CodecID=12 (`0x1C` / `0x1C`)
    let (_leg_r, _leg_w, _leg_unpkt, leg_msgs) = connect_and_play(port, false).await;
    let leg_videos: Vec<&[u8]> = leg_msgs
        .iter()
        .filter_map(|m| match m {
            RtmpMessageData::VideoData { data } => Some(data.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(&leg_videos[0][..2], &[0x1C, 0x00]);
    assert_eq!(&leg_videos[1][..2], &[0x1C, 0x01]);

    // 3. Trigger graceful shutdown -> Enhanced client receives `NetConnection.Connect.ReconnectRequest`!
    let _ = shutdown_tx.send(true);
    let mut tail = Vec::new();
    enh_r.read_to_end(&mut tail).await.unwrap();
    if !tail.is_empty() {
        enh_unpkt.extend_data(&tail);
    }
    let mut saw_reconnect = false;
    if let Ok(UnpackResult::Chunks(chunks)) = enh_unpkt.read_chunks() {
        for c in chunks {
            if let Ok(Some(RtmpMessageData::Amf0Command {
                command_name: Amf0ValueType::UTF8String(cmd),
                others,
                ..
            })) = MessageParser::new(c).parse()
            {
                if cmd == "onStatus" {
                    if let Some(Amf0ValueType::Object( info )) = others.first() {
                        let expected: IndexMap<_, _> = info.clone();
                        if matches!(
                            expected.get("code"),
                            Some(Amf0ValueType::UTF8String(code))
                                if code == "NetConnection.Connect.ReconnectRequest"
                        ) {
                            saw_reconnect = true;
                        }
                    }
                }
            }
        }
    }
    assert!(saw_reconnect, "Enhanced client with CapsEx::Reconnect must receive ReconnectRequest on shutdown");
    drop(guard);
}
