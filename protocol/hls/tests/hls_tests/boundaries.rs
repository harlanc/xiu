use super::*;
use hls::fmp4_segmenter::*;
use xiu_core::ring::{GopRingBuffer, LagPolicy};

fn segment(msn: u64) -> CompletedSegment {
    let mut seg = CompletedSegment {
        msn,
        init_version: 1,
        duration_us: 200000,
        discontinuity: false,
        is_eof: false,
        parts: Default::default(),
        total_bytes: 1,
    };
    seg.parts.push(CompletedPart {
        part_idx: 0,
        duration_us: 200000,
        independent: true,
        data: Bytes::from(vec![msn as u8]),
    });
    seg
}

#[test]
fn reload_and_part_rollover_respect_initialization_and_eof() {
    let mut snap = Fmp4Snapshot::empty(
        HlsVariant::LowLatency,
        "camera".into(),
        Some("/edge/".into()),
    );
    snap.active_msn = 7;
    snap.retained_segments.push(segment(5));
    snap.live_segments.push(segment(6));
    assert_eq!(snap.validate_reload_query(Some(7), None), Ok(Some((7, 0))));
    assert!(snap.validate_reload_query(Some(8), Some(4)).is_err());
    assert!(snap.validate_reload_query(None, Some(1)).is_err());
    assert!(snap.satisfies_playlist(3, 8));
    assert!(snap.satisfies_playlist(5, 0));
    assert!(snap.satisfies_playlist(5, 1));
    assert!(!snap.satisfies_playlist(8, 0));
    assert!(matches!(snap.resolve_part(5,1),PartLookup::Ready(b) if b[..]==[6]));
    for (msn, idx) in [(6, 1), (7, 0), (8, 0)] {
        assert!(matches!(snap.resolve_part(msn, idx), PartLookup::Wait));
    }
    for (msn, idx) in [(1, 0), (4, 0), (5, 5), (7, 3), (8, 1), (9, 0)] {
        assert!(matches!(snap.resolve_part(msn, idx), PartLookup::NotFound));
    }
    snap.live_segments[0].init_version = 2;
    for n in [5, 6] {
        assert!(matches!(snap.resolve_part(n, 1), PartLookup::NotFound));
    }
    snap.active_init_version = 2;
    snap.closed = true;
    for (msn, idx) in [(6, 1), (7, 0), (8, 0)] {
        assert!(matches!(snap.resolve_part(msn, idx), PartLookup::NotFound));
    }
    snap.live_segments.clear();
    assert!(!snap.satisfies_playlist(6, 1));
    snap.variant = HlsVariant::Fmp4;
    assert!(snap.satisfies_playlist(6, 4));
    assert!(!snap.satisfies_playlist(7, 0));
    assert!(matches!(snap.resolve_part(5, 0), PartLookup::NotFound));
    let master = snap.render_master_playlist("token=test");
    let text = std::str::from_utf8(&master).unwrap();
    assert!(text.contains("#EXT-X-VERSION:7"));
    assert!(text.ends_with("/edge/camera.m3u8?token=test\n"));
}

fn video_configs(width: u32, height: u32) -> [(VideoCodecConfig, &'static str); 3] {
    [
        (
            VideoCodecConfig::H264 {
                sps: Bytes::from_static(&[0x67, 0x64, 0, 31]),
                pps: Bytes::from_static(&[0x68, 1]),
                width,
                height,
            },
            "avc1",
        ),
        (
            VideoCodecConfig::H265 {
                vps: Bytes::from_static(&[0x40, 1]),
                sps: Bytes::from_static(&[0x42, 1]),
                pps: Bytes::from_static(&[0x44, 1]),
                width,
                height,
            },
            "hvc1",
        ),
        (
            VideoCodecConfig::Av1 {
                seq_header_obu: Bytes::new(),
                raw_av1c: Bytes::new(),
                width,
                height,
            },
            "av01",
        ),
    ]
}

#[tokio::test]
async fn ts_master_tracks_codec_changes_and_propagates_query() {
    let hub = Hub::new();
    let key = StreamKey::new("live", "camera").unwrap();
    let manager = HlsManager::new(hub.clone(), Default::default(), None);
    assert!(Arc::ptr_eq(manager.hub(), &hub));
    assert!(manager.acquire_fmp4_session(&key, true).await.is_none());
    assert!(manager.render_mpegts_master_playlist(&key, "").is_none());
    let guard = hub.publish(key.clone(), "test", 256, None).await.unwrap();
    let master = manager.render_mpegts_master_playlist(&key, "").unwrap();
    assert!(master.ends_with(b"camera.m3u8\n"));
    let dir = TestDir::new("ts-http");
    let cfg = HlsRemuxerConfig {
        path: Some(dir.path().display().to_string()),
        prefix: Some("/edge/".into()),
        ..Default::default()
    };
    let manager = HlsManager::new(hub.clone(), cfg, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    let srv = tokio::spawn(hls_server::serve_listener(listener, manager, None, rx));
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48000,
        channels: 2,
    });
    for (cfg, codec) in video_configs(640, 360) {
        guard.stream.ring.set_video_config(cfg);
        let (status, _, body) = http1_get(addr, "/live/camera/index.m3u8?token=t").await;
        assert_eq!(status, StatusCode::OK);
        let text = std::str::from_utf8(&body).unwrap();
        for wanted in [
            codec,
            "mp4a.40.2",
            "RESOLUTION=640x360",
            "/edge/live/camera/camera.m3u8?token=t",
        ] {
            assert!(text.contains(wanted), "{text}");
        }
    }
    for path in [
        "/missing/camera/index.m3u8",
        "/live/camera/init_v1.mp4",
        "/live/camera/seg_123.ts",
        "/bad",
    ] {
        assert_eq!(
            http1_get(addr, path).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    tx.send(true).unwrap();
    srv.await.unwrap().unwrap();
}

async fn segment_frames(
    video: Option<VideoCodecConfig>,
    storage: Option<(&Path, aws_sdk_s3::Client)>,
) -> Arc<Fmp4Snapshot> {
    let hub = Hub::new();
    let key = StreamKey::new("live", "camera").unwrap();
    let audio_only = video.is_none();
    let ring = GopRingBuffer::new(1024);
    if let Some(cfg) = video {
        ring.set_video_config(cfg);
    }
    ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::new(),
        sample_rate: 0,
        channels: 0,
    });
    let reader = ring.subscribe(LagPolicy::LiveSmooth { initial_gops: 1 });
    for i in -20..350 {
        push_aac_frame(&ring, i * 20000);
        if !audio_only && i % 2 == 0 {
            push_h264_frame(&ring, i * 20000, i * 20000, i % 50 == 0);
        }
    }
    ring.close();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        fragment: Some(1),
        prefix: Some("/edge/".into()),
        live_ts_count: Some(2),
        path: storage.as_ref().map(|(dir, _)| dir.display().to_string()),
        s3: storage.as_ref().map(|_| object_store()),
        ..Default::default()
    };
    let (tx, rx) = watch::channel(Arc::new(Fmp4Snapshot::empty(
        cfg.variant,
        "camera".into(),
        None,
    )));
    let control = Arc::new(Fmp4SessionControl {
        last_access_ms: Default::default(),
        active_waiters: Default::default(),
        first_ready: Default::default(),
        closing: Default::default(),
        ready_notify: Default::default(),
    });
    let mut segmenter = Fmp4StreamSegmenter::new(
        key,
        hub,
        &cfg,
        storage.map(|(_, client)| client),
        tx,
        control,
        || 0,
    );
    segmenter
        .run(reader, HlsTriggerMode::EagerRecord)
        .await
        .unwrap();
    segmenter.finish().await;
    let result = rx.borrow().clone();
    result
}

#[tokio::test]
async fn aac_only_rolls_the_live_window_and_closes_playlist() {
    let snap = segment_frames(None, None).await;
    assert!(snap.closed && snap.has_content);
    assert_eq!(snap.resolution, None);
    assert!(snap.codecs.starts_with("mp4a.40.2"));
    assert_eq!(snap.live_segments.len(), 2);
    assert!(snap.total_evicted_real_segments > 0);
    assert!(snap.live_segments.last().unwrap().is_eof);
    let media = snap.render_media_playlist(false, "");
    let text = std::str::from_utf8(&media).unwrap();
    assert!(text.contains("#EXT-X-ENDLIST"));
    assert!(text.contains("/edge/live/camera/seg_"));
}

#[tokio::test]
async fn pre_idr_audio_does_not_start_video_timeline() {
    let snap = segment_frames(Some(video_configs(0, 0)[0].0.clone()), None).await;
    assert_eq!(snap.resolution, Some((1280, 720)));
    assert!(snap.closed && snap.has_content);
    assert!(snap.live_segments.iter().all(|s| s.duration_us > 0));
    assert!(snap.find_init(1).is_some());
}

fn object_store() -> hls::config::S3UploadConfig {
    hls::config::S3UploadConfig {
        bucket: "fixtures".into(),
        prefix: Some("/video/".into()),
    }
}

#[tokio::test]
async fn segment_uploads_use_prefix_and_delete_only_evicted_objects() {
    // The SDK reads proxy variables at client construction. Isolate them in a
    // child process so other tests retain their environment.
    let bypass = "localhost,127.0.0.1";
    if ["NO_PROXY", "no_proxy"]
        .iter()
        .any(|key| std::env::var(key).as_deref() != Ok(bypass))
    {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .env("NO_PROXY", bypass)
            .env("no_proxy", bypass)
            .args([
                "--exact",
                "boundaries::segment_uploads_use_prefix_and_delete_only_evicted_objects",
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
    use bytes::BytesMut;
    use hls::m3u8::M3u8;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new("test", "test", None, None, "fixture"))
        .endpoint_url(format!("http://{}", listener.local_addr().unwrap()))
        .force_path_style(true)
        .build();
    let client = aws_sdk_s3::Client::from_conf(config);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app =
        axum::Router::new().fallback(move |method: hyper::Method, uri: hyper::Uri, body: Bytes| {
            let tx = tx.clone();
            async move {
                tx.send((method, uri.path().to_string(), body.len()))
                    .unwrap();
                if uri.path().contains("/denied/") {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::OK
                }
            }
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = TestDir::new("object-store");
    let cfg = HlsRemuxerConfig {
        path: Some(dir.path().display().to_string()),
        s3: Some(object_store()),
        live_ts_count: Some(2),
        prefix: Some("/edge".into()),
        ..Default::default()
    };
    let mut ts = M3u8::new(1, "live", "ts", &cfg, Some(client.clone())).unwrap();
    for i in 0..3 {
        let key = ts
            .add_segment(1000, i == 1, i == 2, BytesMut::from(&[0x47; 188][..]))
            .await
            .unwrap();
        assert_eq!(key, format!("video/live/ts/{i}.ts"));
    }
    let playlist = ts.refresh_playlist().unwrap();
    assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:1"));
    assert!(playlist.contains("#EXT-X-DISCONTINUITY\n#EXTINF:1.000,\n/edge/live/ts/1.ts"));
    let mut denied = M3u8::new(1, "live", "denied", &cfg, Some(client.clone())).unwrap();
    let err = denied
        .add_segment(1000, false, false, BytesMut::from("denied"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("S3 upload failed"));
    let snap = segment_frames(None, Some((dir.path(), client))).await;
    assert!(snap.total_evicted_real_segments > RETENTION_SEGMENTS as u64);
    server.abort();
    let mut uploads = vec![];
    let mut deletes = vec![];
    while let Ok((method, path, len)) = rx.try_recv() {
        assert!(path.starts_with("/fixtures/video/live/"), "{path}");
        match method {
            hyper::Method::PUT => {
                assert!(len > 0);
                uploads.push(path)
            }
            hyper::Method::DELETE => {
                assert!(uploads.contains(&path));
                deletes.push(path)
            }
            other => panic!("unexpected {other}"),
        }
    }
    assert!(
        uploads.iter().any(|p| p.ends_with("/camera/init_v1.mp4")),
        "{uploads:?}"
    );
    assert!(deletes.iter().any(|p| p.ends_with("/ts/0.ts")));
    assert!(deletes.iter().any(|p| p.ends_with("/camera/seg_3.m4s")));
    for seg in &snap.live_segments {
        assert!(!deletes
            .iter()
            .any(|p| p.ends_with(&format!("/seg_{}.m4s", seg.msn))));
    }
}

#[tokio::test]
async fn vod_keeps_discontinuities_after_live_window_eviction() {
    let dir = TestDir::new("vod-discontinuity");
    let cfg = HlsRemuxerConfig {
        path: Some(dir.path().display().to_string()),
        need_record: true,
        live_ts_count: Some(2),
        ..Default::default()
    };
    let mut ts = hls::m3u8::M3u8::new(1, "live", "vod", &cfg, None).unwrap();
    for i in 0..3 {
        ts.add_segment(1000, i == 1, false, bytes::BytesMut::from("media"))
            .await
            .unwrap();
    }
    ts.clear().await.unwrap();
    let path = dir.path().join("live/vod");
    assert!(path.join("0.ts").is_file());
    let vod = std::fs::read_to_string(path.join("vod_vod.m3u8")).unwrap();
    assert_eq!(vod.matches("#EXTINF:").count(), 3);
    assert_eq!(vod.matches("#EXT-X-DISCONTINUITY").count(), 1);
    assert!(vod.ends_with("#EXT-X-ENDLIST\n"));
    let err = hls::errors::MediaError::from(xmpegts::errors::MpegTsError {
        value: xmpegts::errors::MpegTsErrorValue::StreamNotFound,
    });
    assert_eq!(err.to_string(), "mpegts error: stream not found");
}

#[tokio::test]
async fn concurrent_playlist_waiters_share_a_session_and_wake_on_eof() {
    use hls::remuxer::WaitOutcome;
    use tokio::time::timeout;
    let hub = Hub::new();
    let key = StreamKey::new("live", "source").unwrap();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        fragment: Some(1),
        prefix: Some("/media/".into()),
        ..Default::default()
    };
    let mgr = HlsManager::new(hub.clone(), cfg, None);
    let (addr, stop) = spawn_test_hls_server(mgr.clone(), None, None).await;
    for (path, code) in [
        ("/live/source/index.m3u8?_HLS_msn=bad", 400),
        ("/live/source/index.m3u8", 404),
        ("/live/source/source.m3u8", 404),
        ("/live/source/part_3_0.m4s", 404),
    ] {
        assert_eq!(http1_get(addr, path).await.0.as_u16(), code, "{path}");
    }
    let guard = hub.publish(key.clone(), "srt", 256, None).await.unwrap();
    let ring = &guard.stream.ring;
    let feed = async {
        tokio::task::yield_now().await;
        ring.set_video_config(video_configs(640, 360)[0].0.clone());
        tokio::task::yield_now().await;
        ring.set_audio_config(AudioCodecConfig::Aac {
            asc: Bytes::from_static(&[0x11, 0x90]),
            sample_rate: 48000,
            channels: 2,
        });
    };
    let (a, b, ()) = tokio::join!(biased;
        mgr.acquire_fmp4_session(&key,true),
        mgr.acquire_fmp4_session(&key,true),
        feed
    );
    let (mut a, mut b) = (a.unwrap(), b.unwrap());
    assert_eq!(ring.reader_count(), 1);
    for n in 0..40 {
        push_h264_frame(ring, n * 40_000, n * 40_000, n % 25 == 0);
        push_aac_frame(ring, n * 40_000);
    }
    let snap = a.wait_first_ready().await;
    assert!(snap.has_content);
    assert!(matches!(b.wait_playlist(3, 0).await, WaitOutcome::Ready(_)));
    assert!(matches!(a.wait_part(3, 100).await, WaitOutcome::Closed));
    let (state, _, _) = http1_get(addr, "/live/source/part_3_100.m4s").await;
    assert_eq!(state, StatusCode::NOT_FOUND);
    let finish = async {
        tokio::task::yield_now().await;
        ring.close();
    };
    let (playlist, part, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(biased;a.wait_playlist(99,0),b.wait_part(5,0),finish)
    })
    .await
    .unwrap();
    assert!(matches!(playlist, WaitOutcome::Closed));
    assert!(matches!(part, WaitOutcome::Closed));
    assert!(matches!(a.wait_playlist(99, 0).await, WaitOutcome::Closed));
    stop.send(true).unwrap();
}

#[tokio::test]
async fn stalled_source_returns_retryable_response_to_blocking_reload() {
    let hub = Hub::new();
    let key = StreamKey::new("live", "stall").unwrap();
    let guard = hub.publish(key.clone(), "rtmp", 256, None).await.unwrap();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        fragment: Some(1),
        ..Default::default()
    };
    let mgr = HlsManager::new(hub, cfg, None);
    let (addr, stop) = spawn_test_hls_server(mgr.clone(), None, None).await;
    let ring = &guard.stream.ring;
    ring.set_video_config(video_configs(640, 360)[0].0.clone());
    let mut handle = mgr.acquire_fmp4_session(&key, true).await.unwrap();
    for n in 0..12 {
        push_h264_frame(ring, n * 40000, n * 40000, n == 0);
    }
    assert!(handle.wait_first_ready().await.has_content);
    let (playlist, part) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(
            http1_get(addr, "/live/stall/stall.m3u8?_HLS_msn=4"),
            http1_get(addr, "/live/stall/part_4_0.m4s")
        )
    })
    .await
    .unwrap();
    for (status, headers, _) in [playlist, part] {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("no-store"));
    }
    stop.send(true).unwrap();
}
