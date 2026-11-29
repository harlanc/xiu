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
