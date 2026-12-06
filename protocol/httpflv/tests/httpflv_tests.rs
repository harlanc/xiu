use bytes::Bytes;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::DEFAULT_RING_CAPACITY;

#[tokio::test]
async fn httpflv_streams_flv_header_seq_headers_and_media_via_writev() {
    let hub = Hub::new();
    let key = StreamKey::new("live", "unit").unwrap();
    let guard = hub
        .publish(key, "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();

    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f, 0xe9]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });
    let idr = Bytes::from_static(&[0x65, 0x88, 0x84, 0x21]);
    guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 40_000,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            total_bytes: idr.len(),
            units: Arc::from([idr]),
        },
    }));
    guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 21_000,
        pts_us: 21_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
        },
    }));

    // Bind random ephemeral port by probing one first
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port() as usize;
    drop(probe);

    let hub_srv = Arc::clone(&hub);
    let srv_handle = tokio::spawn(async move {
        let _ = httpflv::server::run(hub_srv, port, None).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // 404 for unknown stream
    let mut c404 = TcpStream::connect(("127.0.0.1", port as u16))
        .await
        .unwrap();
    c404.write_all(b"GET /live/missing.flv HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut r404 = Vec::new();
    c404.read_to_end(&mut r404).await.unwrap();
    assert!(String::from_utf8_lossy(&r404).starts_with("HTTP/1.1 404 Not Found"));

    // 200 chunked FLV stream for active publication
    let mut client = TcpStream::connect(("127.0.0.1", port as u16))
        .await
        .unwrap();
    client
        .write_all(b"GET /live/unit.flv HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    // Drop publisher after short delay so server sends terminating 0\r\n\r\n chunk
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(guard);
    });

    let mut raw = Vec::new();
    client.read_to_end(&mut raw).await.unwrap();
    srv_handle.abort();

    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    assert!(headers.starts_with("HTTP/1.1 200 OK"));
    assert!(headers.contains("Transfer-Encoding: chunked"));
    assert!(raw[header_end..].windows(4).any(|w| w == b"FLV\x01"));
    assert!(raw.ends_with(b"0\r\n\r\n"));
}

#[tokio::test]
async fn httpflv_defaults_to_enhanced_hevc_and_supports_legacy_query_and_opus_passthrough() {
    let hub = Hub::new();
    let key = StreamKey::new("live", "hevc_flv").unwrap();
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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let hub_srv = Arc::clone(&hub);
    let srv = tokio::spawn(async move {
        let _ = httpflv::server::serve_listener(listener, hub_srv, None, rx).await;
    });

    // 1. Default GET -> Enhanced FLV `hvc1` (`0x90hvc1` & `0x93hvc1`)
    let mut c_enh = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    c_enh
        .write_all(b"GET /live/hevc_flv.flv HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    // 2. Query override `?hevc=legacy&audio=opus` -> Legacy `0x1C` HEVC + Enhanced `OpusHead` passthrough
    let mut c_leg = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    c_leg
        .write_all(
            b"GET /live/hevc_flv.flv?hevc=legacy&audio=opus HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await
        .unwrap();

    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        drop(guard);
    });

    let mut raw_enh = Vec::new();
    c_enh.read_to_end(&mut raw_enh).await.unwrap();
    assert!(raw_enh.windows(5).any(|w| w == b"\x90hvc1"));
    assert!(raw_enh.windows(5).any(|w| w == b"\x93hvc1"));

    let mut raw_leg = Vec::new();
    c_leg.read_to_end(&mut raw_leg).await.unwrap();
    assert!(raw_leg.windows(5).any(|w| w == [0x1C, 0x00, 0x00, 0x00, 0x00]));
    assert!(raw_leg.windows(5).any(|w| w == b"\x90Opus"));
    assert!(raw_leg.windows(8).any(|w| w == b"OpusHead"));
    srv.abort();
}
