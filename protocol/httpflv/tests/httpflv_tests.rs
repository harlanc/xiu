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
