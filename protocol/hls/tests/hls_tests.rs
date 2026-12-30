use bytes::Bytes;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hls::config::{HlsRemuxerConfig, HlsTriggerMode};
use hls::remuxer::HlsManager;
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::DEFAULT_RING_CAPACITY;

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("xiu-hls-test-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn push_test_gop(stream_ring: &xiu_core::ring::GopRingBuffer, start_sec: i64) {
    let base_us = start_sec * 1_000_000;
    stream_ring.push(Arc::new(MediaFrame {
        dts_us: base_us,
        pts_us: base_us,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            total_bytes: 24,
            units: Arc::from([Bytes::from(vec![0x65_u8; 24])]),
        },
    }));
    stream_ring.push(Arc::new(MediaFrame {
        dts_us: base_us + 20_000,
        pts_us: base_us + 20_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        },
    }));
    stream_ring.push(Arc::new(MediaFrame {
        dts_us: base_us + 500_000,
        pts_us: base_us + 500_000,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: false,
            total_bytes: 16,
            units: Arc::from([Bytes::from(vec![0x41_u8; 16])]),
        },
    }));
}

#[tokio::test]
async fn hls_on_demand_lazy_cut_and_idle_hibernation() {
    let dir = TestDir::new("ondemand");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        mode: HlsTriggerMode::OnDemand {
            idle_timeout_secs: 1,
        },
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);

    let key = StreamKey::new("live", "lazy").unwrap();
    let guard = hub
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

    push_test_gop(&guard.stream.ring, 0);
    push_test_gop(&guard.stream.ring, 1);

    let m3u8_path = dir.path().join("live/lazy/lazy.m3u8");

    // Before HTTP request: zero HLS readers and no files written
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(guard.stream.reader_count(), 0);
    assert!(!m3u8_path.exists());

    // First viewer requests playlist -> immediate sub-second cut from cached GOPs
    mgr.on_http_request(&key, true).await;
    assert!(
        m3u8_path.exists(),
        "on_demand should cut first segment immediately"
    );
    let playlist = std::fs::read_to_string(&m3u8_path).unwrap();
    assert!(playlist.contains("#EXTINF:"));
    assert_eq!(guard.stream.reader_count(), 1);

    // Wait for 1s idle timeout -> session hibernates and cleans up live playlist while publisher continues
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if guard.stream.reader_count() == 0 && !m3u8_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("on-demand HLS session should hibernate after idle timeout");
}

#[tokio::test]
async fn hls_eager_record_slices_without_viewers_and_writes_vod() {
    let dir = TestDir::new("eager");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        mode: HlsTriggerMode::EagerRecord,
        need_record: true,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        ..Default::default()
    };
    let _mgr = HlsManager::new(Arc::clone(&hub), cfg, None);

    let key = StreamKey::new("live", "eager").unwrap();
    let guard = hub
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

    push_test_gop(&guard.stream.ring, 0);
    // The keyframe interval is longer than the configured 1s fragment.
    push_test_gop(&guard.stream.ring, 4);

    let m3u8_path = dir.path().join("live/eager/eager.m3u8");
    let vod_path = dir.path().join("live/eager/vod_eager.m3u8");

    // EagerRecord slices automatically with ZERO HTTP requests
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if m3u8_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("eager_record should slice immediately without HTTP viewers");

    // Unpublish -> live playlist removed, VOD playlist written with #EXT-X-ENDLIST
    drop(guard);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !m3u8_path.exists() && vod_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("eager_record with need_record=true should finalize vod playlist");

    let vod = std::fs::read_to_string(&vod_path).unwrap();
    assert!(vod.starts_with("#EXTM3U\n"));
    assert!(vod.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(vod.contains("#EXTINF:4.000,"), "{vod}");
    assert!(vod.contains("#EXT-X-TARGETDURATION:4\n"), "{vod}");
    assert!(vod.contains("#EXT-X-ENDLIST"));
}

#[tokio::test]
async fn hls_ts_discontinuity_marks_first_segment_after_gap() {
    let dir = TestDir::new("discontinuity");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        mode: HlsTriggerMode::EagerRecord,
        need_record: true,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        live_ts_count: Some(3),
        ..Default::default()
    };
    let _mgr = HlsManager::new(Arc::clone(&hub), cfg, None);

    let key = StreamKey::new("live", "gap").unwrap();
    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    });

    let folder = dir.path().join("live/gap");
    let m3u8_path = folder.join("gap.m3u8");
    let wait_for = |marker: &'static str| {
        let m3u8_path = m3u8_path.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let playlist = std::fs::read_to_string(&m3u8_path).unwrap_or_default();
                    if playlist.contains(marker) {
                        return playlist;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("live playlist should advance")
        }
    };
    // Tags and segments of a playlist: 'D' = EXT-X-DISCONTINUITY, 'S' = segment.
    let layout = |playlist: &str| -> String {
        playlist
            .lines()
            .filter_map(|l| match l {
                "#EXT-X-DISCONTINUITY" => Some('D'),
                l if l.starts_with("#EXTINF") => Some('S'),
                _ => None,
            })
            .collect()
    };

    // Wait until the remuxer reads the stream, so that it sees every GOP.
    tokio::time::timeout(Duration::from_secs(2), async {
        while guard.stream.reader_count() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("eager_record should subscribe");

    // The timestamps jump from 1s to 60s, so the third segment is the first one after the gap.
    for start_sec in [0, 1, 60, 61] {
        push_test_gop(&guard.stream.ring, start_sec);
    }
    let playlist = wait_for("2.ts").await;
    assert_eq!(layout(&playlist), "SSDS", "{playlist}");
    assert!(!playlist.contains("#EXT-X-DISCONTINUITY-SEQUENCE"));

    // Push the discontinuity out of the live window.
    for start_sec in 62..65 {
        push_test_gop(&guard.stream.ring, start_sec);
    }
    let playlist = wait_for("#EXT-X-MEDIA-SEQUENCE:3\n").await;
    assert_eq!(layout(&playlist), "SSS", "{playlist}");
    assert!(
        playlist.contains("#EXT-X-DISCONTINUITY-SEQUENCE:1\n"),
        "{playlist}"
    );

    drop(guard);
    let vod_path = folder.join("vod_gap.m3u8");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !vod_path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("vod playlist should be written");
    let vod = std::fs::read_to_string(&vod_path).unwrap();
    assert_eq!(layout(&vod), "SSDSSSSS", "{vod}");
}

#[tokio::test]
async fn hls_h265_segment_mux_and_ts_demux_roundtrip() {
    let dir = TestDir::new("h265");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        mode: HlsTriggerMode::OnDemand {
            idle_timeout_secs: 5,
        },
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);

    let key = StreamKey::new("live", "hevc").unwrap();
    let guard = hub
        .publish(key.clone(), "srt", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();

    let vps = Bytes::from_static(&[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF]);
    let sps = Bytes::from_static(&[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x10, 0xE5, 0x96, 0x56, 0x69, 0x24,
    ]);
    let pps = Bytes::from_static(&[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89]);

    guard.stream.ring.set_video_config(VideoCodecConfig::H265 {
        vps: vps.clone(),
        sps: sps.clone(),
        pps: pps.clone(),
        width: 1920,
        height: 1080,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    for gop_idx in 0..2_i64 {
        let base_us = gop_idx * 1_000_000;
        // IDR_W_RADL (nal_unit_type = 19 -> 19 << 1 = 0x26)
        let mut idr = vec![0x26_u8, 0x01];
        idr.extend_from_slice(&[0xAB; 30]);
        guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us: base_us,
            pts_us: base_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe: true,
                total_bytes: idr.len(),
                units: Arc::from([Bytes::from(idr)]),
            },
        }));
        guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us: base_us + 20_000,
            pts_us: base_us + 20_000,
            payload: FramePayload::Audio {
                codec: AudioCodec::Aac,
                data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            },
        }));
        // TRAIL_R (nal_unit_type = 1 -> 1 << 1 = 0x02)
        guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us: base_us + 500_000,
            pts_us: base_us + 500_000,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe: false,
                total_bytes: 12,
                units: Arc::from([Bytes::from_static(&[
                    0x02, 0x01, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10,
                ])]),
            },
        }));
    }

    mgr.on_http_request(&key, true).await;
    let stream_dir = dir.path().join("live/hevc");
    let m3u8_path = stream_dir.join("hevc.m3u8");
    let playlist = std::fs::read_to_string(&m3u8_path).unwrap();
    let ts_filename = playlist
        .lines()
        .find(|l| l.ends_with(".ts"))
        .expect("expected .ts segment in playlist");
    let ts_data = std::fs::read(stream_dir.join(ts_filename)).unwrap();

    let mut demux = xmpegts::demux::TsDemuxer::new();
    let mut pkts = Vec::new();
    demux.push(&ts_data, &mut pkts).unwrap();
    demux.flush(&mut pkts);

    let video_pkts: Vec<_> = pkts
        .iter()
        .filter(|p| p.stream_type == xmpegts::define::epsi_stream_type::PSI_STREAM_H265)
        .collect();
    assert_eq!(video_pkts.len(), 2);
    assert!(video_pkts[0].is_random_access);

    let nalus = xiu_codec::nalu::split_annexb_nalus(&video_pkts[0].payload);
    // AUD (35), VPS (32), SPS (33), PPS (34), IDR (19)
    let nalu_types: Vec<u8> = nalus.iter().map(|n| (n[0] >> 1) & 0x3F).collect();
    assert_eq!(nalu_types, vec![35, 32, 33, 34, 19]);
    assert_eq!(
        xiu_codec::h265::parse_hevc_sps_dimensions(&nalus[2]),
        (1920, 1080)
    );

    let audio_pkts: Vec<_> = pkts
        .iter()
        .filter(|p| p.stream_type == xmpegts::define::epsi_stream_type::PSI_STREAM_AAC)
        .collect();
    assert_eq!(audio_pkts.len(), 1);
    let adts = xiu_codec::aac::parse_adts_frames(&audio_pkts[0].payload);
    assert_eq!(adts.len(), 1);
    assert_eq!(adts[0].sample_rate, 48_000);
    assert_eq!(adts[0].channels, 2);
    assert_eq!(adts[0].raw_aac.as_ref(), &[0x21, 0x10, 0x04, 0x60]);
}

// ============================================================================
// Window 2: CMAF fMP4 / LL-HLS State Machine, Blocking Reload & TLS + HTTP/2
// ============================================================================

use axum::body::Body;
use commonlib::auth::{Auth, AuthAlgorithm, AuthType};
use hls::config::HlsVariant;
use hls::server as hls_server;
use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper::client::conn::http2;
use hyper::{Request, StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::net::SocketAddr;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

async fn spawn_test_hls_server(
    mgr: Arc<HlsManager>,
    auth: Option<Auth>,
    tls: Option<hls_server::TlsAcceptor>,
) -> (SocketAddr, watch::Sender<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        let _ = hls_server::serve_listener_with_tls(listener, mgr, auth, tls, shutdown_rx).await;
    });
    (addr, shutdown_tx)
}

async fn http1_get(addr: SocketAddr, uri: &str) -> (StatusCode, hyper::HeaderMap, Bytes) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(tcp);
    let (mut sender, conn) = http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("Host", addr.to_string())
        .body(Body::empty())
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

fn push_h264_frame(
    ring: &xiu_core::ring::GopRingBuffer,
    dts_us: i64,
    pts_us: i64,
    is_keyframe: bool,
) {
    let nalu_hdr = if is_keyframe { 0x65_u8 } else { 0x41_u8 };
    let mut unit = vec![nalu_hdr];
    unit.extend_from_slice(&[0x9A; 31]);
    ring.push(Arc::new(MediaFrame {
        dts_us,
        pts_us,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe,
            total_bytes: unit.len(),
            units: Arc::from([Bytes::from(unit)]),
        },
    }));
}

fn push_aac_frame(ring: &xiu_core::ring::GopRingBuffer, ts_us: i64) {
    ring.push(Arc::new(MediaFrame {
        dts_us: ts_us,
        pts_us: ts_us,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        },
    }));
}

#[tokio::test]
async fn llhls_blocking_reload_safari_omit_part_auth_passthrough_and_400() {
    let dir = TestDir::new("ll-blocking");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        mode: HlsTriggerMode::EagerRecord,
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        part_duration_ms: Some(200),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);
    let auth = Some(Auth::new(
        "k".into(),
        "sec123".into(),
        None,
        AuthAlgorithm::Simple,
        AuthType::Pull,
    ));
    let (addr, shutdown_tx) = spawn_test_hls_server(mgr, auth, None).await;

    let key = StreamKey::new("live", "ll").unwrap();
    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x64, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb]),
        width: 1280,
        height: 720,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    // Pre-IDR non-keyframe video and early audio must be dropped by KeyframeStartAligner
    push_h264_frame(&guard.stream.ring, -40_000, -40_000, false);
    push_aac_frame(&guard.stream.ring, -20_000);

    // Push 7 video frames at 30fps (0..=200ms) -> seals part_3_0 (6 frames = 200ms), frame #6 in lookahead
    for i in 0..=6 {
        let ts = i * 33_334;
        push_h264_frame(&guard.stream.ring, ts, ts, i == 0);
        push_aac_frame(&guard.stream.ring, ts);
    }

    // 1. Missing token -> 401 Unauthorized
    let (st, _, _) = http1_get(addr, "/live/ll/ll.m3u8").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. Multivariant index.m3u8 with RFC 6381 CODECS, RESOLUTION, and passthrough query
    let (st, hdrs, master_bytes) = http1_get(addr, "/live/ll/index.m3u8?token=sec123&uid=77").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get("x-accel-buffering").unwrap(), "no");
    let master = std::str::from_utf8(&master_bytes).unwrap();
    assert!(master.contains("CODECS=\"avc1.64001f,mp4a.40.2\""));
    assert!(master.contains("RESOLUTION=1280x720"));
    assert!(master.contains("ll.m3u8?token=sec123&uid=77"));

    // 3. Initial Media Playlist: GAP shims + init_v1.mp4 + part_3_0 + preload hint part_3_1 + query passthrough
    let (st, hdrs, m3u8_bytes) = http1_get(addr, "/live/ll/ll.m3u8?token=sec123&uid=77").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get("cache-control").unwrap(), "no-cache, no-store");
    let m3u8 = std::str::from_utf8(&m3u8_bytes).unwrap();
    assert!(m3u8.contains("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.600"));
    assert!(m3u8.contains("#EXT-X-PART-INF:PART-TARGET=0.200"));
    assert!(m3u8.contains("#EXT-X-GAP"));
    assert!(m3u8.contains("#EXT-X-MAP:URI=\"init_v1.mp4?token=sec123&uid=77\""));
    assert!(m3u8.contains("URI=\"part_3_0.m4s?token=sec123&uid=77\",INDEPENDENT=YES"));
    assert!(m3u8.contains("#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part_3_1.m4s?token=sec123&uid=77\""));

    // 4. GAP URI returns 404 with no-cache, no-store
    let (st, hdrs, _) = http1_get(addr, "/live/ll/gap_0.m4s").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(hdrs.get("cache-control").unwrap(), "no-cache, no-store");

    // 5. Invalid / too-far-ahead queries -> 400 Bad Request
    let (st, _, _) = http1_get(addr, "/live/ll/ll.m3u8?_HLS_part=1&token=sec123").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _) = http1_get(addr, "/live/ll/ll.m3u8?_HLS_msn=99&token=sec123").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _) = http1_get(addr, "/live/ll/ll.m3u8?_HLS_msn=3&_HLS_part=5&token=sec123").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 6. Blocking Playlist Reload wakes up immediately when part_3_1 seals
    let reload_task = tokio::spawn(async move {
        http1_get(addr, "/live/ll/ll.m3u8?_HLS_msn=3&_HLS_part=1&token=sec123").await
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !reload_task.is_finished(),
        "blocking reload must stay suspended before part_3_1 seals"
    );

    for i in 7..=12 {
        let ts = i * 33_334;
        push_h264_frame(&guard.stream.ring, ts, ts, false);
        push_aac_frame(&guard.stream.ring, ts);
    }
    let (st, _, woken_bytes) = tokio::time::timeout(Duration::from_secs(2), reload_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let woken_m3u8 = std::str::from_utf8(&woken_bytes).unwrap();
    assert!(woken_m3u8.contains("part_3_1.m4s"));

    // 7. Safari omitted _HLS_part (?_HLS_msn=4) treats _HLS_part=0 -> wakes on part_4_0, NOT waiting for full seg_4
    let safari_task =
        tokio::spawn(
            async move { http1_get(addr, "/live/ll/ll.m3u8?_HLS_msn=4&token=sec123").await },
        );
    // Push up to t=1.000s IDR (frame #30) -> seals seg_3, advances active_msn=4 with 0 parts
    for i in 13..=30 {
        let ts = i * 33_334;
        push_h264_frame(&guard.stream.ring, ts, ts, i == 30);
        push_aac_frame(&guard.stream.ring, ts);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !safari_task.is_finished(),
        "Safari ?_HLS_msn=4 must wait for part_4_0 rather than waking with 0 parts"
    );

    // Push 6 more frames (31..=36 -> 1.200s) -> seals part_4_0 immediately without waiting until 2.000s!
    for i in 31..=36 {
        let ts = i * 33_334;
        push_h264_frame(&guard.stream.ring, ts, ts, false);
        push_aac_frame(&guard.stream.ring, ts);
    }
    let (st, _, safari_bytes) = tokio::time::timeout(Duration::from_secs(2), safari_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let safari_m3u8 = std::str::from_utf8(&safari_bytes).unwrap();
    assert!(safari_m3u8.contains("seg_3.m4s?token=sec123"));
    assert!(safari_m3u8.contains("URI=\"part_4_0.m4s?token=sec123\",INDEPENDENT=YES"));

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn llhls_part_rollover_and_preload_hint_early_idr_redirect() {
    let dir = TestDir::new("ll-rollover");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        mode: HlsTriggerMode::EagerRecord,
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        part_duration_ms: Some(250),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);
    let (addr, shutdown_tx) = spawn_test_hls_server(mgr, None, None).await;

    let key = StreamKey::new("live", "roll").unwrap();
    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x64, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb]),
        width: 1280,
        height: 720,
    });

    // 20fps (50ms/frame), part_duration=250ms (5 frames/part):
    // Push frames 0..=15 (0..=750ms) -> seals part_3_0, part_3_1, part_3_2 (3 parts: 0, 1, 2)
    // Preload hint in M3U8 is now part_3_3.m4s!
    for i in 0..=15 {
        let ts = i * 50_000;
        push_h264_frame(&guard.stream.ring, ts, ts, i == 0);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Spawn:
    // 1) Normal Preload Hint GET for part_3_3.m4s
    // 2) Speculative / early-IDR rollover Preload Hint GET for part_3_4.m4s (which will NEVER exist because IDR cuts seg_3 at 4 parts: 0..=3!)
    // 3) Blocking Playlist Reload for _HLS_msn=3&_HLS_part=4 (must roll over to wait for (4, 0)!)
    let hint_exact = tokio::spawn(async move { http1_get(addr, "/live/roll/part_3_3.m4s").await });
    let hint_rollover =
        tokio::spawn(async move { http1_get(addr, "/live/roll/part_3_4.m4s").await });
    let playlist_rollover = tokio::spawn(async move {
        http1_get(addr, "/live/roll/roll.m3u8?_HLS_msn=3&_HLS_part=4").await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!hint_exact.is_finished());
    assert!(!hint_rollover.is_finished());
    assert!(!playlist_rollover.is_finished());

    // Push frames 16..=20 where frame 20 (t=1.000s) is an IDR!
    // This seals part_3_3 ([750ms, 1000ms)) AND seals seg_3 with total_parts = 4 (indices 0,1,2,3)!
    for i in 16..=20 {
        let ts = i * 50_000;
        push_h264_frame(&guard.stream.ring, ts, ts, i == 20);
    }

    // hint_exact (part_3_3.m4s) wakes up immediately!
    let (st, hdrs, p3_3) = tokio::time::timeout(Duration::from_secs(2), hint_exact)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get("cache-control").unwrap(), "public, max-age=60");
    assert_eq!(&p3_3[4..8], b"moof");

    // Both hint_rollover (part_3_4 -> part_4_0) and playlist_rollover ((3,4) -> (4,0)) MUST still be waiting for part_4_0!
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!hint_rollover.is_finished());
    assert!(!playlist_rollover.is_finished());

    // Now push frames 21..=25 (1.050s..1.250s) -> seals part_4_0.m4s!
    for i in 21..=25 {
        let ts = i * 50_000;
        push_h264_frame(&guard.stream.ring, ts, ts, false);
    }

    let (st_hr, _, redirected_bytes) = tokio::time::timeout(Duration::from_secs(2), hint_rollover)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(st_hr, StatusCode::OK);

    let (st_pr, _, rolled_m3u8_bytes) =
        tokio::time::timeout(Duration::from_secs(2), playlist_rollover)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(st_pr, StatusCode::OK);
    let rolled_m3u8 = std::str::from_utf8(&rolled_m3u8_bytes).unwrap();
    assert!(rolled_m3u8.contains("part_4_0.m4s"));

    // Verify redirected part_3_4.m4s is byte-for-byte identical to part_4_0.m4s!
    let (st_p40, _, actual_p4_0) = http1_get(addr, "/live/roll/part_4_0.m4s").await;
    assert_eq!(st_p40, StatusCode::OK);
    assert_eq!(redirected_bytes, actual_p4_0);

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn llhls_dynamic_track_change_init_v2_discontinuity_retention_and_skip() {
    let dir = TestDir::new("ll-track-change");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        mode: HlsTriggerMode::EagerRecord,
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        part_duration_ms: Some(250),
        live_ts_count: Some(8),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);
    let (addr, shutdown_tx) = spawn_test_hls_server(mgr, None, None).await;

    let key = StreamKey::new("live", "dyn").unwrap();
    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();

    // v1: 640x360 Baseline
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0xc0, 0x1e]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 640,
        height: 360,
    });

    // Push 2 full segments (0..=2.0s at 20fps -> seg_3, seg_4)
    for i in 0..=40 {
        let ts = i * 50_000;
        push_h264_frame(&guard.stream.ring, ts, ts, i % 20 == 0);
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Switch dynamically to v2: 1920x1080 High Profile!
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x64, 0x00, 0x28]),
        pps: Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb]),
        width: 1920,
        height: 1080,
    });

    // Push 2 segments under v2 (2.05s..=4.05s -> flushes tail of v1 as seg_5, then v2 starts at seg_6 with DISCONTINUITY + init_v2.mp4)
    for i in 41..=82 {
        let ts = i * 50_000;
        push_h264_frame(&guard.stream.ring, ts, ts, i == 41 || i == 61 || i == 81);
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    let (st, _, m3u8_bytes) = http1_get(addr, "/live/dyn/dyn.m3u8").await;
    assert_eq!(st, StatusCode::OK);
    let m3u8 = std::str::from_utf8(&m3u8_bytes).unwrap();
    assert!(m3u8.contains("#EXT-X-MAP:URI=\"init_v1.mp4\""));
    assert!(m3u8.contains("#EXT-X-DISCONTINUITY"));
    assert!(m3u8.contains("#EXT-X-MAP:URI=\"init_v2.mp4\""));

    // Both init_v1.mp4 and init_v2.mp4 must be downloadable
    let (st1, _, init1) = http1_get(addr, "/live/dyn/init_v1.mp4").await;
    let (st2, _, init2) = http1_get(addr, "/live/dyn/init_v2.mp4").await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(st2, StatusCode::OK);
    assert_ne!(init1, init2);

    // Master playlist reflects updated v2 1920x1080 resolution & High Profile codec
    let (_, _, master_bytes) = http1_get(addr, "/live/dyn/master.m3u8").await;
    let master = std::str::from_utf8(&master_bytes).unwrap();
    assert!(master.contains("RESOLUTION=1920x1080"));
    assert!(master.contains("avc1.640028"));

    // Now push 10 more 1s segments so v1 segments (seg_3, seg_4, seg_5) and the discontinuous seg_6
    // first enter the +3 retention grace period, and then exit completely!
    let mut step = 83_i64;
    // Push 6 more segments (total 3+1+6 = 10 segments > live_ts_count 8 -> seg_3 & seg_4 evicted into +3 retention!)
    for _ in 0..6 {
        let idr_idx = step;
        for _ in 0..20 {
            let ts = step * 50_000;
            push_h264_frame(&guard.stream.ring, ts, ts, step == idr_idx);
            step += 1;
        }
        // Finalize GOP boundary with next IDR on last iteration below
    }
    push_h264_frame(&guard.stream.ring, step * 50_000, step * 50_000, true);
    tokio::time::sleep(Duration::from_millis(60)).await;

    let (_, _, m3u8_mid) = http1_get(addr, "/live/dyn/dyn.m3u8").await;
    let mid_txt = std::str::from_utf8(&m3u8_mid).unwrap();
    assert!(
        !mid_txt.contains("seg_3.m4s"),
        "seg_3 should have slid out of the display playlist"
    );
    // Yet seg_3.m4s MUST still return 200 OK via +3 RETENTION_SEGMENTS!
    let (st_ret, _, seg3_bytes) = http1_get(addr, "/live/dyn/seg_3.m4s").await;
    assert_eq!(st_ret, StatusCode::OK);
    assert_eq!(&seg3_bytes[4..8], b"moof");

    // Push 6 more segments so seg_3..seg_6 slide past both live window (8) and retention (3)
    for _ in 0..6 {
        let idr_idx = step;
        for _ in 0..20 {
            let ts = step * 50_000;
            push_h264_frame(&guard.stream.ring, ts, ts, step == idr_idx);
            step += 1;
        }
    }
    push_h264_frame(&guard.stream.ring, step * 50_000, step * 50_000, true);
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Discontinuous segment slid out -> #EXT-X-DISCONTINUITY-SEQUENCE incremented to 1, init_v1 GC'd!
    let (_, _, m3u8_after) = http1_get(addr, "/live/dyn/dyn.m3u8").await;
    let after_txt = std::str::from_utf8(&m3u8_after).unwrap();
    assert!(after_txt.contains("#EXT-X-DISCONTINUITY-SEQUENCE:1"));
    let (st_evicted, _, _) = http1_get(addr, "/live/dyn/seg_3.m4s").await;
    assert_eq!(st_evicted, StatusCode::NOT_FOUND);
    let (st_init1_gc, _, _) = http1_get(addr, "/live/dyn/init_v1.mp4").await;
    assert_eq!(st_init1_gc, StatusCode::NOT_FOUND);

    // Delta Update (_HLS_skip=YES) folds old segments while ALWAYS retaining #EXT-X-MAP!
    let (st_skip, _, skip_bytes) = http1_get(addr, "/live/dyn/dyn.m3u8?_HLS_skip=YES").await;
    assert_eq!(st_skip, StatusCode::OK);
    let skip_txt = std::str::from_utf8(&skip_bytes).unwrap();
    assert!(skip_txt.contains("#EXT-X-SKIP:SKIPPED-SEGMENTS="));
    assert!(skip_txt.contains("#EXT-X-MAP:URI=\"init_v2.mp4\""));

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn llhls_on_demand_idle_hibernation_and_24fps_hvc1_adaptation() {
    let dir = TestDir::new("ll-ondemand-24fps");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        mode: HlsTriggerMode::OnDemand {
            idle_timeout_secs: 1,
        },
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        part_duration_ms: Some(200),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);
    let (addr, shutdown_tx) = spawn_test_hls_server(mgr, None, None).await;

    let key = StreamKey::new("live", "hevc24").unwrap();
    let guard = hub
        .publish(key.clone(), "srt", DEFAULT_RING_CAPACITY, None)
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
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    // Push 2 seconds of 24fps HEVC (41_667 us/frame) with B-frame negative CTS offsets
    for i in 0..=48_i64 {
        let dts_us = i * 41_667;
        let is_idr = i % 24 == 0;
        let pts_us = if is_idr {
            dts_us + 41_667
        } else if i % 2 == 1 {
            dts_us + 83_334
        } else {
            dts_us - 41_667
        };
        let hdr: &[u8] = if is_idr {
            &[0x26, 0x01, 0xAA, 0xBB, 0xCC, 0xDD]
        } else {
            &[0x02, 0x01, 0x11, 0x22, 0x33, 0x44]
        };
        guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us,
            pts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe: is_idr,
                total_bytes: hdr.len(),
                units: Arc::from([Bytes::copy_from_slice(hdr)]),
            },
        }));
        push_aac_frame(&guard.stream.ring, dts_us);
    }

    // Zero readers before viewer arrives
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(guard.stream.reader_count(), 0);

    // Viewer requests index.m3u8 and media playlist
    let (st, _, master_bytes) = http1_get(addr, "/live/hevc24/index.m3u8").await;
    assert_eq!(st, StatusCode::OK);
    let master = std::str::from_utf8(&master_bytes).unwrap();
    assert!(master.contains("CODECS=\"hvc1.1.6.L120.90,mp4a.40.2\""));
    assert!(master.contains("RESOLUTION=1920x1080"));

    let (st, _, m3u8_bytes) = http1_get(addr, "/live/hevc24/hevc24.m3u8").await;
    assert_eq!(st, StatusCode::OK);
    let m3u8 = std::str::from_utf8(&m3u8_bytes).unwrap();
    // 24fps (5 * 41.667ms = 208.335ms) adapts PART-TARGET to 0.209 and PART-HOLD-BACK to 0.627
    assert!(m3u8.contains("#EXT-X-PART-INF:PART-TARGET=0.209"));
    assert!(m3u8.contains("PART-HOLD-BACK=0.627"));
    assert_eq!(guard.stream.reader_count(), 1);

    // Init segment must use Apple-compliant 'hvc1' + 'hvcC', never 'hev1'
    let (st_init, _, init_bytes) = http1_get(addr, "/live/hevc24/init_v1.mp4").await;
    assert_eq!(st_init, StatusCode::OK);
    assert!(init_bytes.windows(4).any(|w| w == b"hvc1"));
    assert!(init_bytes.windows(4).any(|w| w == b"hvcC"));
    assert!(!init_bytes.windows(4).any(|w| w == b"hev1"));

    // Wait for 1s idle timeout -> session hibernates and drops RingReader
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if guard.stream.reader_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("on-demand LL-HLS session must hibernate after idle timeout");

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn llhls_tls_http2_alpn_multiplexed_concurrent_blocking_pull() {
    let dir = TestDir::new("ll-tls-h2");
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_pem = cert_key.cert.pem();
    let key_pem = cert_key.key_pair.serialize_pem();
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, cert_pem).unwrap();
    std::fs::write(&key_path, key_pem).unwrap();

    let tls_acceptor =
        hls_server::build_tls_acceptor(cert_path.to_str().unwrap(), key_path.to_str().unwrap())
            .unwrap();

    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        mode: HlsTriggerMode::EagerRecord,
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        part_duration_ms: Some(200),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);
    let (addr, shutdown_tx) = spawn_test_hls_server(mgr, None, Some(tls_acceptor)).await;

    let key = StreamKey::new("live", "h2").unwrap();
    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x64, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb]),
        width: 1280,
        height: 720,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    // Push 0..=200ms (seals part_3_0)
    for i in 0..=6 {
        let ts = i * 33_334;
        push_h264_frame(&guard.stream.ring, ts, ts, i == 0);
        push_aac_frame(&guard.stream.ring, ts);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Build TLS client trusting the rcgen self-signed certificate with ALPN ["h2"]
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_key.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));

    // Single TCP + TLS connection
    let tcp = TcpStream::connect(addr).await.unwrap();
    let server_name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
    let tls_stream = connector.connect(server_name, tcp).await.unwrap();
    assert_eq!(
        tls_stream.get_ref().1.alpn_protocol(),
        Some(b"h2".as_slice()),
        "TLS handshake must negotiate ALPN h2"
    );

    let (h2_sender, h2_conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(tls_stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = h2_conn.await;
    });

    // Multiplex 3 concurrent requests (including 2 blocking LL-HLS requests!) over the SINGLE H2 connection!
    let mut s1 = h2_sender.clone();
    let req_init = tokio::spawn(async move {
        let req = Request::builder()
            .method("GET")
            .uri(format!(
                "https://localhost:{}/live/h2/init_v1.mp4",
                addr.port()
            ))
            .body(Body::empty())
            .unwrap();
        let resp = s1.send_request(req).await.unwrap();
        assert_eq!(resp.version(), Version::HTTP_2);
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body().collect().await.unwrap().to_bytes()
    });

    let mut s2 = h2_sender.clone();
    let req_block_m3u8 = tokio::spawn(async move {
        let req = Request::builder()
            .method("GET")
            .uri(format!(
                "https://localhost:{}/live/h2/h2.m3u8?_HLS_msn=3&_HLS_part=1",
                addr.port()
            ))
            .body(Body::empty())
            .unwrap();
        let resp = s2.send_request(req).await.unwrap();
        assert_eq!(resp.version(), Version::HTTP_2);
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body().collect().await.unwrap().to_bytes()
    });

    let mut s3 = h2_sender.clone();
    let req_preload_part = tokio::spawn(async move {
        let req = Request::builder()
            .method("GET")
            .uri(format!(
                "https://localhost:{}/live/h2/part_3_1.m4s",
                addr.port()
            ))
            .body(Body::empty())
            .unwrap();
        let resp = s3.send_request(req).await.unwrap();
        assert_eq!(resp.version(), Version::HTTP_2);
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body().collect().await.unwrap().to_bytes()
    });

    // Init segment must complete immediately on Stream 1 EVEN WHILE Streams 2 & 3 are blocked on the same H2 connection!
    let init_bytes = tokio::time::timeout(Duration::from_secs(2), req_init)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&init_bytes[4..8], b"ftyp");
    assert!(!req_block_m3u8.is_finished());
    assert!(!req_preload_part.is_finished());

    // Push frames 7..=12 -> seals part_3_1, waking both H2 blocking streams simultaneously!
    for i in 7..=12 {
        let ts = i * 33_334;
        push_h264_frame(&guard.stream.ring, ts, ts, false);
        push_aac_frame(&guard.stream.ring, ts);
    }

    let (m3u8_res, part_res) = tokio::time::timeout(
        Duration::from_secs(2),
        futures_util::future::join(req_block_m3u8, req_preload_part),
    )
    .await
    .unwrap();
    let m3u8_bytes = m3u8_res.unwrap();
    let part_bytes = part_res.unwrap();

    assert!(std::str::from_utf8(&m3u8_bytes)
        .unwrap()
        .contains("part_3_1.m4s"));
    assert_eq!(&part_bytes[4..8], b"moof");

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn fmp4_standard_variant_and_vod_recording() {
    let dir = TestDir::new("fmp4-vod");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::Fmp4,
        mode: HlsTriggerMode::EagerRecord,
        need_record: true,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);
    let (addr, shutdown_tx) = spawn_test_hls_server(mgr, None, None).await;

    let key = StreamKey::new("live", "cmaf").unwrap();
    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x64, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb]),
        width: 1280,
        height: 720,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    for i in 0..=40_i64 {
        let ts = i * 50_000;
        push_h264_frame(&guard.stream.ring, ts, ts, i % 20 == 0);
        push_aac_frame(&guard.stream.ring, ts);
    }

    let (st, _, m3u8_bytes) = http1_get(addr, "/live/cmaf/cmaf.m3u8").await;
    assert_eq!(st, StatusCode::OK);
    let m3u8 = std::str::from_utf8(&m3u8_bytes).unwrap();
    assert!(m3u8.contains("#EXT-X-VERSION:7"));
    assert!(m3u8.contains("#EXT-X-MAP:URI=\"init_v1.mp4\""));
    assert!(m3u8.contains("seg_3.m4s"));
    assert!(!m3u8.contains("#EXT-X-PART"));
    assert!(!m3u8.contains("#EXT-X-SERVER-CONTROL"));

    drop(guard);
    let vod_path = dir.path().join("live/cmaf/vod_cmaf.m3u8");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if vod_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("fmp4 need_record=true must write vod_cmaf.m3u8 on stream close");

    let vod_txt = std::fs::read_to_string(&vod_path).unwrap();
    assert!(vod_txt.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(vod_txt.contains("#EXT-X-MAP:URI=\"init_v1.mp4\""));
    assert!(vod_txt.contains("seg_3.m4s"));
    assert!(vod_txt.contains("#EXT-X-ENDLIST"));

    // Recorded VOD playlist and segments remain accessible via HTTP fallback
    let (st_vod, _, _) = http1_get(addr, "/live/cmaf/vod_cmaf.m3u8").await;
    assert_eq!(st_vod, StatusCode::OK);
    let (st_seg, _, _) = http1_get(addr, "/live/cmaf/seg_3.m4s").await;
    assert_eq!(st_seg, StatusCode::OK);

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn llhls_av1_av01_master_codecs_init_and_part_streaming() {
    let dir = TestDir::new("ll-av1");
    let hub = Hub::new();
    let cfg = HlsRemuxerConfig {
        variant: HlsVariant::LowLatency,
        mode: HlsTriggerMode::EagerRecord,
        need_record: false,
        path: Some(dir.path().to_string_lossy().into_owned()),
        fragment: Some(1),
        part_duration_ms: Some(200),
        ..Default::default()
    };
    let mgr = HlsManager::new(Arc::clone(&hub), cfg, None);
    let (addr, shutdown_tx) = spawn_test_hls_server(mgr, None, None).await;

    let key = StreamKey::new("live", "av1stream").unwrap();
    let guard = hub
        .publish(key, "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();

    let seq_payload: &[u8] = &[
        0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
    ];
    let mut seq_obu = vec![(1u8 << 3) | 0x02, seq_payload.len() as u8];
    seq_obu.extend_from_slice(seq_payload);
    let (raw_av1c, norm_seq, w, h) = xiu_codec::av1::build_av1c_from_seq_header(&seq_obu).unwrap();

    guard.stream.ring.set_video_config(VideoCodecConfig::Av1 {
        seq_header_obu: norm_seq.clone(),
        raw_av1c,
        width: w,
        height: h,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    for i in 0..=25_i64 {
        let ts = i * 40_000;
        let is_kf = i == 0 || i == 25;
        let frame_obu = if is_kf {
            Bytes::from_static(&[(6u8 << 3) | 0x02, 0x03, 0x10, 0xAA, 0xBB])
        } else {
            Bytes::from_static(&[(6u8 << 3) | 0x02, 0x02, 0x30, 0xCC])
        };
        guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us: ts,
            pts_us: ts,
            payload: FramePayload::Video {
                codec: VideoCodec::Av1,
                is_keyframe: is_kf,
                total_bytes: frame_obu.len(),
                units: Arc::from([frame_obu]),
            },
        }));
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    let (st_m, _, master_bytes) = http1_get(addr, "/live/av1stream/index.m3u8").await;
    assert_eq!(st_m, StatusCode::OK);
    let master = std::str::from_utf8(&master_bytes).unwrap();
    assert!(master.contains("av01.0.08M.08,mp4a.40.2"));
    assert!(master.contains("RESOLUTION=1920x1080"));

    let (st_i, _, init_bytes) = http1_get(addr, "/live/av1stream/init_v1.mp4").await;
    assert_eq!(st_i, StatusCode::OK);
    assert!(init_bytes.windows(4).any(|w| w == b"av01"));
    assert!(init_bytes.windows(4).any(|w| w == b"av1C"));

    let (st_p, _, part_bytes) = http1_get(addr, "/live/av1stream/part_3_0.m4s").await;
    assert_eq!(st_p, StatusCode::OK);
    assert_eq!(&part_bytes[4..8], b"moof");

    let _ = shutdown_tx.send(true);
}
