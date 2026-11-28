use bytes::Bytes;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hls::config::HlsRemuxerConfig;
use hls::remuxer::HlsManager;
use xiu_core::hub::{HlsTriggerMode, Hub};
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
    push_test_gop(&guard.stream.ring, 1);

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
    assert!(vod.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(vod.contains("#EXT-X-ENDLIST"));
}
