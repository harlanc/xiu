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

#[tokio::test]
async fn chunk_1byte_drip_feed_with_2b_3b_basic_headers_and_extended_timestamps() {
    use bytes::BytesMut;
    use rtmp::chunk::{packetizer::ChunkPacketizer, ChunkInfo};

    let mut wire = Vec::new();
    let expected_messages: Vec<(u32, u32, u8, u32, Vec<u8>)> = vec![
        // 1. 1-byte Basic Header (csid = 3), multi-chunk payload (> 4096B)
        (
            3,
            120,
            20,
            1,
            (0..5_000).map(|i| (i % 251) as u8).collect(),
        ),
        // 2. 2-byte Basic Header boundary low (csid = 64) + Extended Timestamp (>= 0xFFFFFF) + multi-chunk
        (
            64,
            0x0102_0304,
            9,
            7,
            (0..9_000).map(|i| ((i * 3) % 253) as u8).collect(),
        ),
        // 3. Same 2-byte CSID (csid = 64) -> Format 1/2 delta with Extended Timestamp delta (>= 0xFFFFFF)
        (
            64,
            0x0205_0608,
            9,
            7,
            (0..4_500).map(|i| ((i * 7) % 249) as u8).collect(),
        ),
        // 4. 2-byte Basic Header boundary high (csid = 319)
        (
            319,
            500,
            8,
            2,
            (0..300).map(|i| (i ^ 0x5A) as u8).collect(),
        ),
        // 5. 3-byte Basic Header boundary low (csid = 320) + Extended Timestamp + multi-chunk
        (
            320,
            0x0A0B_0C0D,
            9,
            99,
            (0..8_500).map(|i| ((i + 17) % 255) as u8).collect(),
        ),
        // 6. 3-byte Basic Header high CSID (csid = 40_000) + Format 0 -> Format 1 follow-up
        (
            40_000,
            1_000,
            18,
            3,
            (0..5_200).map(|i| ((i * 11) & 0xFF) as u8).collect(),
        ),
        (
            40_000,
            1_040,
            18,
            3,
            (0..600).map(|i| ((i * 13) & 0xFF) as u8).collect(),
        ),
    ];

    {
        let mut packetizer = ChunkPacketizer::new(&mut wire);
        for (csid, ts, msg_type, stream_id, payload) in &expected_messages {
            let mut info = ChunkInfo::new(
                *csid,
                0,
                *ts,
                payload.len() as u32,
                *msg_type,
                *stream_id,
                BytesMut::from(payload.as_slice()),
            );
            packetizer.write_chunk(&mut info).await.unwrap();
        }
    }

    let mut unpacker = ChunkUnpacketizer::new();
    unpacker.update_max_chunk_size(CHUNK_SIZE as usize);

    let mut decoded = Vec::new();
    for &byte in &wire {
        unpacker.extend_data(&[byte]);
        match unpacker.read_chunks() {
            Ok(UnpackResult::Chunks(chunks)) => decoded.extend(chunks),
            Ok(_) => {}
            Err(err) => {
                assert!(
                    !matches!(
                        err.value,
                        rtmp::chunk::errors::UnpackErrorValue::CannotParse
                            | rtmp::chunk::errors::UnpackErrorValue::UnknowReadState
                    ),
                    "unexpected fatal unpack error during 1-byte drip feed: {err}"
                );
            }
        }
    }

    assert_eq!(decoded.len(), expected_messages.len());
    for (got, (csid, ts, msg_type, stream_id, payload)) in
        decoded.iter().zip(expected_messages.iter())
    {
        assert_eq!(got.basic_header.chunk_stream_id, *csid);
        assert_eq!(got.message_header.timestamp, *ts);
        assert_eq!(got.message_header.msg_length, payload.len() as u32);
        assert_eq!(got.message_header.msg_type_id, *msg_type);
        assert_eq!(got.message_header.msg_streamd_id, *stream_id);
        assert_eq!(&got.payload[..], payload.as_slice());
    }
}

#[tokio::test]
async fn handshake_complex_and_simple_segmented_at_1536_boundary_and_tcp_session() {
    use tokio::io::AsyncWriteExt;
    use rtmp::handshake::{
        define::{
            ClientHandshakeState, SchemaVersion, ServerHandshakeState, RTMP_CLIENT_KEY_FIRST_HALF,
            RTMP_CLIENT_VERSION, RTMP_DIGEST_LENGTH, RTMP_HANDSHAKE_SIZE, RTMP_SERVER_KEY,
            RTMP_SERVER_KEY_FIRST_HALF, RTMP_VERSION,
        },
        digest::DigestProcessor,
        errors::HandshakeErrorValue,
        handshake_client::SimpleHandshakeClient,
        handshake_server::HandshakeServer,
    };

    fn build_complex_c0_c1(schema: SchemaVersion) -> (Vec<u8>, [u8; RTMP_DIGEST_LENGTH]) {
        let mut buf = Vec::with_capacity(1 + RTMP_HANDSHAKE_SIZE);
        buf.push(RTMP_VERSION as u8);
        // C1: time (4B) + client version (4B) + pseudo-random payload (1528B)
        buf.extend_from_slice(&0x1122_3344_u32.to_be_bytes());
        buf.extend_from_slice(&RTMP_CLIENT_VERSION);
        for i in 0..(RTMP_HANDSHAKE_SIZE - 8) {
            buf.push(((i * 37 + 19) & 0xFF) as u8);
        }
        let c1_digest = DigestProcessor::fill_digest_in_place(
            &mut buf[1..],
            RTMP_CLIENT_KEY_FIRST_HALF.as_bytes(),
            schema,
        )
        .unwrap();
        (buf, c1_digest)
    }

    // Part A: Complex handshake (both Schema0 & Schema1) segmented at exact 1536B (1537 - 1) boundary
    for schema in [SchemaVersion::Schema0, SchemaVersion::Schema1] {
        let (c0_c1, c1_digest) = build_complex_c0_c1(schema);
        assert_eq!(c0_c1.len(), 1537);

        let mut hs = HandshakeServer::new();
        let mut server_out = Vec::new();

        // Feed 500B, then 1036B -> total 1536B (1 byte short of C0+C1!)
        hs.extend_data(&c0_c1[..500]);
        assert!(matches!(
            hs.handshake(&mut server_out).await.unwrap_err().value,
            HandshakeErrorValue::NeedMoreData(_)
        ));
        hs.extend_data(&c0_c1[500..1536]);
        assert_eq!(hs.buffered_len(), 1536);
        assert!(matches!(
            hs.handshake(&mut server_out).await.unwrap_err().value,
            HandshakeErrorValue::NeedMoreData(_)
        ));
        // Must NOT consume C0 prematurely and must NOT downgrade complex -> simple!
        assert_eq!(hs.buffered_len(), 1536);
        assert!(hs.is_complex());
        assert_eq!(hs.state(), ServerHandshakeState::ReadC0C1);
        assert!(server_out.is_empty());

        // Feed the 1537th byte -> completes ReadC0C1 + WriteS0S1S2
        hs.extend_data(&c0_c1[1536..1537]);
        hs.handshake(&mut server_out).await.unwrap();
        assert!(hs.is_complex());
        assert_eq!(hs.state(), ServerHandshakeState::ReadC2);
        assert_eq!(server_out.len(), 1 + RTMP_HANDSHAKE_SIZE * 2);
        assert_eq!(server_out[0], RTMP_VERSION as u8);

        // Validate S1 carries a valid Complex digest signed with RTMP_SERVER_KEY_FIRST_HALF
        let s1 = &server_out[1..1 + RTMP_HANDSHAKE_SIZE];
        let (_, s1_schema) = DigestProcessor::new(s1, RTMP_SERVER_KEY_FIRST_HALF.as_bytes())
            .read_digest()
            .expect("S1 must carry valid complex digest");
        assert_eq!(s1_schema, SchemaVersion::Schema0);

        // Validate S2 HMAC signature derived from client's C1 digest
        let s2 = &server_out[1 + RTMP_HANDSHAKE_SIZE..];
        let tmp_key = DigestProcessor::compute_hmac(&RTMP_SERVER_KEY, &[&c1_digest]).unwrap();
        let expected_s2_sig =
            DigestProcessor::compute_hmac(&tmp_key, &[&s2[..RTMP_HANDSHAKE_SIZE - 32]]).unwrap();
        assert_eq!(&s2[RTMP_HANDSHAKE_SIZE - 32..], expected_s2_sig.as_slice());

        // Feed C2 segmented (1535B + 1B) + 5 trailing chunk bytes
        let mut c2_with_trailing = vec![0xAB_u8; RTMP_HANDSHAKE_SIZE];
        c2_with_trailing.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00]);
        hs.extend_data(&c2_with_trailing[..1535]);
        assert!(matches!(
            hs.handshake(&mut server_out).await.unwrap_err().value,
            HandshakeErrorValue::NeedMoreData(_)
        ));
        assert_eq!(hs.buffered_len(), 1535);

        hs.extend_data(&c2_with_trailing[1535..]);
        hs.handshake(&mut server_out).await.unwrap();
        assert_eq!(hs.state(), ServerHandshakeState::Finish);
        assert_eq!(
            &hs.get_remaining_bytes()[..],
            &[0x02, 0x00, 0x00, 0x00, 0x00]
        );
    }

    // Part B: SimpleHandshakeClient <-> HandshakeServer fallback & 3072B (3073 - 1) boundary
    let mut client = SimpleHandshakeClient::new();
    let mut c0_c1_simple = Vec::new();
    client.handshake(&mut c0_c1_simple).await.unwrap();
    assert_eq!(c0_c1_simple.len(), 1537);
    assert_eq!(client.state, ClientHandshakeState::ReadS0S1S2);

    let mut hs_fallback = HandshakeServer::new();
    let mut s0_s1_s2_simple = Vec::new();
    hs_fallback.extend_data(&c0_c1_simple[..1536]);
    assert!(hs_fallback.handshake(&mut s0_s1_s2_simple).await.is_err());
    assert!(hs_fallback.is_complex());

    hs_fallback.extend_data(&c0_c1_simple[1536..]);
    hs_fallback.handshake(&mut s0_s1_s2_simple).await.unwrap();
    assert!(!hs_fallback.is_complex());
    assert_eq!(hs_fallback.state(), ServerHandshakeState::ReadC2);
    assert_eq!(s0_s1_s2_simple.len(), 3073);

    // Feed 3072 bytes (1 byte short of S0+S1+S2!) to SimpleHandshakeClient
    let mut c2_out = Vec::new();
    client.extend_data(&s0_s1_s2_simple[..3072]);
    assert!(matches!(
        client.handshake(&mut c2_out).await.unwrap_err().value,
        HandshakeErrorValue::NeedMoreData(_)
    ));
    assert_eq!(client.buffered_len(), 3072);
    assert!(c2_out.is_empty());

    client.extend_data(&s0_s1_s2_simple[3072..]);
    client.handshake(&mut c2_out).await.unwrap();
    assert_eq!(client.state, ClientHandshakeState::Finish);
    assert_eq!(c2_out.len(), RTMP_HANDSHAKE_SIZE);
    assert_eq!(&c2_out[..], &s0_s1_s2_simple[1..1 + RTMP_HANDSHAKE_SIZE]);

    hs_fallback.extend_data(&c2_out);
    hs_fallback.handshake(&mut s0_s1_s2_simple).await.unwrap();
    assert_eq!(hs_fallback.state(), ServerHandshakeState::Finish);

    // Part C: Real TCP ServerSession with 1536B + 1B Complex C0+C1 and pure 1536B C2
    let hub = Hub::new();
    let port = spawn_test_rtmp_server(hub).await;
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.set_nodelay(true).unwrap();

    let (complex_c0_c1, _) = build_complex_c0_c1(SchemaVersion::Schema0);
    tcp.write_all(&complex_c0_c1[..1536]).await.unwrap();
    tcp.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    tcp.write_all(&complex_c0_c1[1536..]).await.unwrap();
    tcp.flush().await.unwrap();

    let mut s0_s1_s2 = vec![0u8; 3073];
    tokio::time::timeout(Duration::from_secs(2), tcp.read_exact(&mut s0_s1_s2))
        .await
        .expect("server must respond with S0S1S2 after 1537th byte")
        .unwrap();
    DigestProcessor::new(
        &s0_s1_s2[1..1 + RTMP_HANDSHAKE_SIZE],
        RTMP_SERVER_KEY_FIRST_HALF.as_bytes(),
    )
    .read_digest()
    .expect("TCP ServerSession must complete complex handshake without false fallback");

    // Send ONLY 1536B C2 (no pipelined chunks) -> ServerSession must finish handshake and send SetChunkSize (16B)
    tcp.write_all(&vec![0u8; RTMP_HANDSHAKE_SIZE])
        .await
        .unwrap();
    tcp.flush().await.unwrap();

    let mut set_chunk_size_pkt = [0u8; 16];
    tokio::time::timeout(
        Duration::from_secs(2),
        tcp.read_exact(&mut set_chunk_size_pkt),
    )
    .await
    .expect("ServerSession must finish ReadC2 at 1536B and emit SetChunkSize")
    .unwrap();
    assert_eq!(set_chunk_size_pkt[0], 0x02);
    assert_eq!(set_chunk_size_pkt[7], 0x01); // msg_type_id::SET_CHUNK_SIZE
}

#[test]
fn oversized_msg_length_and_truncated_messages_never_panic() {
    use bytes::BytesMut;
    use rtmp::chunk::{errors::UnpackErrorValue, ChunkInfo};
    use rtmp::handshake::{define::RTMP_SERVER_KEY_FIRST_HALF, digest::DigestProcessor};
    use rtmp::protocol_control_messages::reader::ProtocolControlMessageReader;
    use rtmp::user_control_messages::reader::EventMessagesReader;

    // 1. Chunk header declaring max 24-bit msg_length = 0xFF_FFFF (~16MB) with only 4 payload bytes
    let short_huge_chunk: [u8; 16] = [
        0x05, // format 0, csid 5
        0x00, 0x00, 0x10, // timestamp = 16
        0xFF, 0xFF, 0xFF, // msg_length = 16,777,215
        0x09, // VIDEO
        0x01, 0x00, 0x00, 0x00, // msg_stream_id = 1 (LE)
        0x17, 0x01, 0x00, 0x00, // only 4 bytes of payload arrived
    ];

    for max_chunk in [128_usize, 0xFF_FFFF_usize] {
        let mut unpkt = ChunkUnpacketizer::new();
        unpkt.update_max_chunk_size(max_chunk);
        unpkt.extend_data(&short_huge_chunk);

        let err = unpkt.read_chunks().unwrap_err();
        assert!(matches!(err.value, UnpackErrorValue::EmptyChunks));

        let step_err = unpkt.read_chunk().unwrap_err();
        assert!(matches!(step_err.value, UnpackErrorValue::NeedMoreData(_)));
    }

    // 2. Truncated ProtocolControlMessageReader / EventMessagesReader / MessageParser / DigestProcessor
    assert!(ProtocolControlMessageReader::new(&[0x00, 0x01])
        .read_set_chunk_size()
        .is_err());
    assert!(ProtocolControlMessageReader::new(&[0x00, 0x00, 0x10, 0x00])
        .read_set_peer_bandwidth()
        .is_err());
    assert!(EventMessagesReader::new(&[0x00]).parse_event().is_err());
    assert!(EventMessagesReader::new(&[0x00, 0x03, 0x00, 0x00, 0x00, 0x01])
        .parse_event()
        .is_err());

    // Empty COMMAND_AMF3 payload
    let empty_amf3 = ChunkInfo::new(3, 0, 0, 0, 17, 0, BytesMut::new());
    assert!(MessageParser::new(empty_amf3).parse().is_err());

    // Short handshake buffers into DigestProcessor
    for bad_len in [0_usize, 12, 776, 1535] {
        let buf = vec![0u8; bad_len];
        assert!(
            DigestProcessor::new(&buf, RTMP_SERVER_KEY_FIRST_HALF.as_bytes())
                .read_digest()
                .is_err()
        );
    }
}
