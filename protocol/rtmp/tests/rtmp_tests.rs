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
