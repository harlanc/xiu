use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;

use xiu_core::hub::{Hub, HubError};
use xiu_core::io::{TimelineNormalizer, VectoredPacketQueue};
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, Rational, RtpTimestampExtender,
    StreamKey, StreamKeyError, TimeError, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{GopRingBuffer, LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};

fn make_video_frame(dts_us: i64, is_keyframe: bool, marker: u8) -> Arc<MediaFrame> {
    let unit = Bytes::from(vec![marker; 16]);
    Arc::new(MediaFrame {
        dts_us,
        pts_us: dts_us,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe,
            total_bytes: unit.len(),
            units: Arc::from([unit]),
        },
    })
}

fn make_audio_frame(dts_us: i64) -> Arc<MediaFrame> {
    Arc::new(MediaFrame {
        dts_us,
        pts_us: dts_us,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        },
    })
}

#[test]
fn stream_key_validation_blocks_path_traversal() {
    let key = StreamKey::from_path("/live/camera_01/").unwrap();
    assert_eq!(key.app(), "live");
    assert_eq!(key.stream(), "camera_01");
    assert_eq!(key.to_string(), "live/camera_01");

    assert_eq!(
        StreamKey::new("..", "test"),
        Err(StreamKeyError::InvalidSegment)
    );
    assert_eq!(
        StreamKey::new("live", "."),
        Err(StreamKeyError::InvalidSegment)
    );
    assert_eq!(
        StreamKey::new("", "test"),
        Err(StreamKeyError::InvalidSegment)
    );
    assert_eq!(
        StreamKey::new("live", "%2e%2e"),
        Err(StreamKeyError::InvalidCharacter)
    );
    assert_eq!(
        StreamKey::new("live", "a\\b"),
        Err(StreamKeyError::InvalidCharacter)
    );
    assert_eq!(
        StreamKey::new("live", "a/b"),
        Err(StreamKeyError::InvalidCharacter)
    );
    assert_eq!(
        StreamKey::new("live", "a?token=1"),
        Err(StreamKeyError::InvalidCharacter)
    );
    assert_eq!(
        StreamKey::from_path("only_one_segment"),
        Err(StreamKeyError::InvalidFormat)
    );
}

#[test]
fn exact_audio_and_video_clock_conversion_and_rtp_wrap() {
    for rate in [44_100_u32, 48_000, 90_000] {
        let clock = Rational::new(1, rate).unwrap();
        assert_eq!(
            Rational::checked_rescale(i64::from(rate), clock, Rational::MS),
            Ok(1000)
        );
    }
    let c44k = Rational::new(1, 44_100).unwrap();
    assert_eq!(Rational::checked_rescale(44, c44k, Rational::MS), Ok(1));
    assert_eq!(Rational::checked_rescale(-44, c44k, Rational::MS), Ok(-1));

    let c90k = Rational::MPEG_90K;
    assert_eq!(
        Rational::checked_rescale(9_000, c90k, Rational::MS),
        Ok(100)
    );
    assert_eq!(Rational::checked_rescale(6_000, c90k, Rational::MS), Ok(67));
    assert_eq!(
        Rational::checked_rescale(i64::MAX, Rational::new(u32::MAX, 1).unwrap(), Rational::MS),
        Err(TimeError::Overflow)
    );

    let mut ext = RtpTimestampExtender::default();
    let origin = ext.extend(u32::MAX - 89);
    assert_eq!(
        Rational::checked_rescale(ext.extend(90) - origin, c90k, Rational::MS),
        Ok(2)
    );
    assert_eq!(
        Rational::checked_rescale(ext.extend(0) - origin, c90k, Rational::MS),
        Ok(1)
    );
    assert_eq!(
        Rational::checked_rescale(ext.extend(180) - origin, c90k, Rational::MS),
        Ok(3)
    );
}

#[test]
fn timeline_normalizer_handles_wrap_and_discontinuity() {
    let mut norm = TimelineNormalizer::new();
    assert_eq!(norm.normalize(u32::MAX - 39, 1_000), 0);
    assert_eq!(norm.normalize(0, 1_000), 40_000);
    // Slight A/V interleave (-17ms) preserves exact lip-sync without triggering discontinuity reset
    assert_eq!(norm.normalize(u32::MAX - 16, 1_000), 23_000);
    // Monotonic variant clamps minor interleave backward drift to high-water mark
    assert_eq!(norm.normalize_monotonic(u32::MAX - 20, 1_000), 40_000);
    // Large forward jump (+60s) smooths to last_out + 1ms
    let smoothed = norm.normalize(60_000, 1_000);
    assert_eq!(smoothed, 41_000);
    assert_eq!(norm.normalize(60_040, 1_000), 81_000);
}

#[tokio::test]
async fn gop_ring_instant_gop_and_slow_consumer_keyframe_jump() {
    let ring = GopRingBuffer::new(16);
    ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    });
    ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });
    // Setting identical configs must be idempotent (no spurious version bump)
    ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    });
    ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    // Push GOP #1 at seq 0..4, GOP #2 at seq 4..7
    ring.push(make_video_frame(0, true, 1));
    ring.push(make_audio_frame(10_000));
    ring.push(make_video_frame(40_000, false, 2));
    ring.push(make_video_frame(80_000, false, 3));
    ring.push(make_video_frame(120_000, true, 10));
    ring.push(make_video_frame(160_000, false, 11));

    let mut reader = ring.subscribe(LagPolicy::LiveSmooth { initial_gops: 1 });
    assert_eq!(ring.reader_count(), 1);

    // First batch delivers current TrackCatalog snapshot
    match reader.next_batch(8).await {
        ReadBatch::TracksUpdated(cat) => {
            assert!(cat.video.is_some());
            assert!(cat.audio.is_some());
            assert_eq!(cat.version, 2);
        }
        other => panic!("expected TracksUpdated, got {other:?}"),
    }

    // Second batch starts immediately at latest keyframe (marker 10, dts 120_000)
    match reader.next_batch(8).await {
        ReadBatch::Frames { items, skipped } => {
            assert_eq!(skipped, 0);
            assert_eq!(items.len(), 2);
            assert!(items[0].is_video_keyframe());
            assert_eq!(items[0].dts_us, 120_000);
        }
        other => panic!("expected Frames, got {other:?}"),
    }

    // Overflow ring while reader lags -> reader jumps to newest GOP keyframe
    for i in 0..18 {
        let is_key = i == 15;
        ring.push(make_video_frame(200_000 + i * 40_000, is_key, 50 + i as u8));
    }

    match reader.next_batch(8).await {
        ReadBatch::Frames { items, skipped } => {
            assert!(skipped > 0);
            assert!(items[0].is_video_keyframe());
            assert_eq!(items[0].dts_us, 200_000 + 15 * 40_000);
        }
        other => panic!("expected jumped Frames, got {other:?}"),
    }

    ring.close();
    // Drain remaining frames then verify Closed
    loop {
        match reader.next_batch(8).await {
            ReadBatch::Frames { .. } => continue,
            ReadBatch::Closed => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    drop(reader);
    assert_eq!(ring.reader_count(), 0);
}

#[tokio::test]
async fn hub_generation_guard_prevents_stale_drop_from_evicting_reconnected_stream() {
    let hub = Hub::new();
    let key = StreamKey::new("live", "reconnect").unwrap();

    let guard_old = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    let old_gen = guard_old.stream.generation;

    // Duplicate publish while active is rejected
    assert!(matches!(
        hub.publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
            .await,
        Err(HubError::AlreadyPublished(_))
    ));

    drop(guard_old);
    assert!(hub.get(&key).is_none());

    // Reconnect publishes a new generation
    let guard_new = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    assert!(guard_new.stream.generation > old_gen);
    assert!(hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .is_some());

    drop(guard_new);
    assert!(hub.get(&key).is_none());
}

#[tokio::test]
async fn vectored_packet_queue_flushes_all_slices_across_partial_writes() {
    let (mut client, mut server) = tokio::io::duplex(64);
    let mut queue = VectoredPacketQueue::new();
    for i in 0..80_u8 {
        queue.push(Bytes::from(vec![i; 17]));
    }
    let expected_len = 80 * 17;
    assert_eq!(queue.queued_bytes(), expected_len);

    let reader_task = tokio::spawn(async move {
        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        received
    });

    let written = queue
        .flush_vectored(&mut client, Duration::from_secs(2))
        .await
        .unwrap();
    drop(client);

    assert_eq!(written, expected_len);
    assert!(queue.is_empty());
    let received = reader_task.await.unwrap();
    assert_eq!(received.len(), expected_len);
    assert_eq!(&received[0..17], &[0_u8; 17]);
    assert_eq!(&received[79 * 17..80 * 17], &[79_u8; 17]);
}

#[tokio::test]
async fn hub_watch_publish_and_subscribe_or_pull_trigger() {
    let hub = Hub::new();
    let mut watch_rx = hub.watch_publish();
    let (pull_tx, mut pull_rx) = tokio::sync::mpsc::channel(8);
    hub.set_pull_trigger(pull_tx);

    let key = StreamKey::new("live", "auto_pull").unwrap();
    let hub_bg = Arc::clone(&hub);
    let bg = tokio::spawn(async move {
        let req_key = pull_rx.recv().await.unwrap();
        let guard = hub_bg
            .publish(req_key, "rtmp_pull", DEFAULT_RING_CAPACITY, None)
            .await
            .unwrap();
        guard.stream.ring.push(make_video_frame(0, true, 7));
        guard
    });

    let (_stream, mut reader) = hub
        .subscribe_or_pull(
            &key,
            LagPolicy::LiveSmooth { initial_gops: 1 },
            Duration::from_secs(2),
        )
        .await
        .expect("subscribe_or_pull should succeed once background pull publishes");

    assert_eq!(watch_rx.recv().await.unwrap(), key);
    let _guard = bg.await.unwrap();
    match reader.next_batch(4).await {
        ReadBatch::Frames { items, .. } => assert_eq!(items.len(), 1),
        other => panic!("expected frame from pulled stream, got {other:?}"),
    }
}

#[tokio::test]
async fn on_demand_audio_bridge_single_flight_and_auto_release_on_zero_viewers() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hub = Hub::new();
    let key = StreamKey::new("live", "bridge_lifecycle").unwrap();
    let pub_guard = hub
        .publish(key.clone(), "webrtc", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    let stream = Arc::clone(&pub_guard.stream);

    stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    });
    stream.ring.set_audio_config(AudioCodecConfig::Opus {
        sample_rate: 48_000,
        channels: 2,
    });
    stream.ring.push(make_video_frame(0, true, 0x65));
    stream.ring.push(Arc::new(MediaFrame {
        dts_us: 20_000,
        pts_us: 20_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Opus,
            data: Bytes::from_static(&[0xFC, 0xFF, 0xFE]),
        },
    }));

    let init_calls = Arc::new(AtomicUsize::new(0));

    // Direct Opus subscriber (e.g. WHEP on WHIP stream) must NOT trigger opus_bridge
    let (_, direct_opus) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let init_calls_opus = Arc::clone(&init_calls);
    let direct_opus = stream.upgrade_opus_reader(
        direct_opus,
        LagPolicy::LiveSmooth { initial_gops: 1 },
        move |_, _, _| {
            init_calls_opus.fetch_add(1, Ordering::SeqCst);
            Some((
                48_000,
                2,
                |_: i64, _: &[u8], _: &mut smallvec::SmallVec<[(i64, Bytes); 4]>| {},
            ))
        },
    );
    assert_eq!(init_calls.load(Ordering::SeqCst), 0);
    assert_eq!(stream.reader_count(), 1);
    drop(direct_opus);
    assert_eq!(stream.reader_count(), 0);

    // Two cross-codec AAC subscribers must share a single-flight bridge (`init` called once)
    let make_aac_factory = || {
        let counter = Arc::clone(&init_calls);
        move |_sr: u32, _ch: u8| {
            counter.fetch_add(1, Ordering::SeqCst);
            Some((
                Bytes::from_static(&[0x11, 0x90]),
                48_000,
                2,
                move |pts_us: i64, data: &[u8], out: &mut smallvec::SmallVec<[(i64, Bytes); 4]>| {
                    out.push((pts_us, Bytes::copy_from_slice(data)));
                },
            ))
        }
    };

    let (_, r1_raw) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let mut r1 = stream.upgrade_aac_reader(
        r1_raw,
        LagPolicy::LiveSmooth { initial_gops: 1 },
        make_aac_factory(),
    );
    let (_, r2_raw) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let mut r2 = stream.upgrade_aac_reader(
        r2_raw,
        LagPolicy::LiveSmooth { initial_gops: 1 },
        make_aac_factory(),
    );

    assert_eq!(init_calls.load(Ordering::SeqCst), 1);
    assert_eq!(stream.reader_count(), 2);

    // Verify bridged TrackCatalog reports AAC and bridged frames deliver video + AAC audio
    match r1.next_batch(8).await {
        ReadBatch::TracksUpdated(cat) => {
            assert!(matches!(
                cat.audio.as_deref(),
                Some(AudioCodecConfig::Aac { .. })
            ));
        }
        other => panic!("expected TracksUpdated, got {other:?}"),
    }
    let mut saw_video = false;
    let mut saw_aac = false;
    for _ in 0..3 {
        if let ReadBatch::Frames { items, .. } = r1.next_batch(8).await {
            for f in items {
                match f.payload {
                    FramePayload::Video { .. } => saw_video = true,
                    FramePayload::Audio {
                        codec: AudioCodec::Aac,
                        ..
                    } => saw_aac = true,
                    _ => {}
                }
            }
        }
        if saw_video && saw_aac {
            break;
        }
    }
    assert!(saw_video && saw_aac);
    let _ = r2.next_batch(8).await;

    // Drop both cross-codec viewers -> bridge worker must auto-stop and drop its source reader!
    drop(r1);
    drop(r2);
    for _ in 0..50 {
        if stream.ring.reader_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(stream.ring.reader_count(), 0);
    assert_eq!(stream.reader_count(), 0);
    assert!(stream.aac_bridge.lock().upgrade().is_none());

    // Subsequent viewer after idle shutdown cleanly starts a second bridge instance
    let (_, r3_raw) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let _r3 = stream.upgrade_aac_reader(
        r3_raw,
        LagPolicy::LiveSmooth { initial_gops: 1 },
        make_aac_factory(),
    );
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);
    assert_eq!(stream.reader_count(), 1);
}

#[tokio::test]
async fn hub_snapshot_egress_accounting_and_active_kick_signal() {
    let hub = Hub::new();
    let key = StreamKey::new("live", "kick_target").unwrap();
    let guard = hub
        .publish(
            key.clone(),
            "rtmp",
            DEFAULT_RING_CAPACITY,
            Some("127.0.0.1:1935"),
        )
        .await
        .unwrap();
    let stream = Arc::clone(&guard.stream);

    stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 1280,
        height: 720,
    });
    stream.ring.set_audio_config(AudioCodecConfig::Opus {
        sample_rate: 48_000,
        channels: 2,
    });
    stream.ring.push(make_video_frame(0, true, 0x65));

    let (_, mut direct_reader) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let _ = direct_reader.next_batch(8).await;
    let _ = direct_reader.next_batch(8).await;

    let snap = hub.snapshot_stream(&key).expect("snapshot must exist");
    assert_eq!(snap.app, "live");
    assert_eq!(snap.stream, "kick_target");
    assert_eq!(snap.source_protocol, "rtmp");
    assert_eq!(snap.readers, 1);
    assert_eq!(snap.in_frames, 1);
    assert_eq!(snap.in_bytes, 16);
    assert_eq!(snap.out_frames, 1);
    assert_eq!(snap.out_bytes, 16);
    assert_eq!(snap.video.as_ref().unwrap().codec, "h264");
    assert_eq!(snap.video.as_ref().unwrap().width, 1280);
    assert_eq!(snap.audio.as_ref().unwrap().codec, "opus");

    let stream_wait = Arc::clone(&stream);
    let cancel_waiter = tokio::spawn(async move {
        stream_wait.cancelled().await;
    });

    assert!(hub.kick(&key));
    assert!(!hub.kick(&key));
    tokio::time::timeout(Duration::from_secs(1), cancel_waiter)
        .await
        .expect("cancelled() must resolve immediately on kick")
        .unwrap();
    assert!(matches!(
        direct_reader.next_batch(4).await,
        ReadBatch::Closed
    ));
    assert!(hub.get(&key).is_none());

    // A new publisher can immediately reuse the kicked StreamKey without waiting for stale guard drop
    let guard2 = hub
        .publish(key.clone(), "rtsp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    drop(guard); // Stale guard drop must NOT evict guard2!
    assert_eq!(hub.get(&key).unwrap().generation, guard2.stream.generation);

    let stats = hub.stats();
    assert_eq!(stats.active_streams, 1);
    assert_eq!(stats.publishes_total, 2);
    assert_eq!(stats.kicks_total, 1);

    hub.shutdown();
    assert_eq!(hub.stats().active_streams, 0);
    assert!(guard2.stream.is_kicked());
}
