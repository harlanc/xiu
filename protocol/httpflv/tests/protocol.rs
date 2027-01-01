use bytes::Bytes;
use commonlib::auth::{Auth, AuthAlgorithm, AuthType};
use httpflv::{errors::HttpFlvError, httpflv::*, server};
use smallvec::SmallVec;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use xflv::amf0::errors::{Amf0WriteError, Amf0WriteErrorValue};
use xiu_core::{
    hub::Hub,
    media::{AudioCodecConfig, FramePayload, MediaFrame, VideoCodecConfig},
    ring::{GopRingBuffer, LagPolicy, TrackCatalog},
};

fn audio() -> AudioCodecConfig {
    AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48000,
        channels: 2,
    }
}
fn video() -> VideoCodecConfig {
    VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0, 31, 0xe9]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 64,
        height: 64,
    }
}
fn metadata(width: u32) -> Arc<MediaFrame> {
    Arc::new(MediaFrame {
        dts_us: 0x01020304 * 1000,
        pts_us: 0x01020304 * 1000,
        payload: FramePayload::MetaData {
            properties: Arc::new([("width".into(), width.into())].into_iter().collect()),
        },
    })
}
fn check_tag(tag: &[u8], kind: u8) {
    assert_eq!(tag[0], kind);
    let size = u32::from_be_bytes([0, tag[1], tag[2], tag[3]]) as usize;
    assert_eq!(tag.len(), size + 15);
    assert_eq!(&tag[11 + size..], &((size + 11) as u32).to_be_bytes());
}
#[test]
fn default_encoders_write_matching_tag_lengths_and_extended_timestamp() {
    let mut out = SmallVec::new();
    encode_video_seq_tag(&video(), &mut out);
    check_tag(&out.concat(), 9);
    out.clear();
    encode_audio_seq_tag(&audio(), &mut out);
    check_tag(&out.concat(), 8);
    out.clear();
    encode_media_frame(&metadata(640), &mut out).unwrap();
    let tag = out.concat();
    check_tag(&tag, 18);
    assert_eq!(&tag[4..8], &[2, 3, 4, 1]);
    assert!(tag.windows(10).any(|w| w == b"onMetaData"));
    for (a, v, flags) in [
        (true, false, 4),
        (false, true, 1),
        (true, true, 5),
        (false, false, 0),
    ] {
        let catalog = TrackCatalog {
            audio: a.then(|| Arc::new(audio())),
            video: v.then(|| Arc::new(video())),
            metadata: Some(metadata(320)),
            ..Default::default()
        };
        out.clear();
        encode_flv_preamble(&catalog, a, v, &mut out).unwrap();
        assert_eq!(&out[0][..4], b"FLV\x01");
        assert_eq!(out[0][4], flags);
        assert_eq!(out[1][0], 18);
    }
}

#[test]
fn error_context_disambiguates_transport_request_and_metadata() {
    let io = std::io::Error::other("closed");
    assert_eq!(HttpFlvError::from(io).to_string(), "io error: closed");
    let amf = Amf0WriteError::from(Amf0WriteErrorValue::NormalStringTooLong);
    assert_eq!(
        HttpFlvError::from(amf).to_string(),
        "amf0 write error: normal string too long"
    );
    assert!(HttpFlvError::InvalidRequest("bad target")
        .to_string()
        .ends_with("bad target"));
}

#[tokio::test]
async fn preflight_methods_and_auth_before_stream_lookup() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let auth = Auth::new(
        String::new(),
        "secret".into(),
        None,
        AuthAlgorithm::Simple,
        AuthType::Pull,
    );
    let task = tokio::spawn(server::serve_listener_with_options(
        listener,
        Hub::new(),
        Some(auth),
        true,
        rx,
    ));
    for (request, status) in [
        ("OPTIONS /live/a.flv", 204),
        ("POST /live/a.flv", 405),
        ("GET /live/a", 404),
        ("GET /.flv", 404),
        ("GET /live/a.flv", 401),
        ("GET /live/a.flv?token=wrong", 401),
        ("GET /live/a.flv?token=secret&flag&hevc=hvc1", 404),
    ] {
        let mut client = TcpStream::connect(addr).await.unwrap();
        let req = format!("{request} HTTP/1.1\r\nHost: localhost\r\nX-Request-ID: old\r\nMalformed\r\nX-Trace-Id: new\r\n\r\n");
        client.write_all(req.as_bytes()).await.unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(7), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{request}: {response}"
        );
        assert!(response.contains("Access-Control-Allow-Origin: *"));
    }
    for bad in [
        vec![0xff, 13, 10, 13, 10],
        b"GET /".to_vec(),
        vec![65; 8193],
    ] {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&bad).await.unwrap();
        client.shutdown().await.unwrap();
        let mut response = vec![];
        timeout(Duration::from_secs(3), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.is_empty());
    }
    drop(tx);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

async fn read_until(stream: &mut TcpStream, marker: &[u8]) -> Vec<u8> {
    timeout(Duration::from_secs(3), async {
        let mut buf = Vec::new();
        while !buf.windows(marker.len()).any(|v| v == marker) {
            assert_ne!(stream.read_buf(&mut buf).await.unwrap(), 0);
        }
        buf
    })
    .await
    .expect("missing FLV chunk")
}

#[tokio::test]
async fn live_catalog_changes_emit_metadata_and_sequence_tags_without_repeating_header() {
    let ring = GopRingBuffer::new(64);
    let reader = ring.subscribe(LagPolicy::LiveSmooth { initial_gops: 1 });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (r, w) = listener.accept().await.unwrap().0.into_split();
    let task = tokio::spawn(stream_flv_session(r, w, reader));
    read_until(&mut client, b"\r\n\r\n").await;
    client.write_all(b"extra").await.unwrap();
    ring.push(metadata(320));
    let first = read_until(&mut client, b"onMetaData").await;
    assert!(first.windows(5).any(|x| x == b"FLV\x01\x05"));
    for width in [640, 1280] {
        ring.set_metadata(metadata(width));
        let update = read_until(&mut client, b"onMetaData").await;
        assert!(!update.windows(3).any(|x| x == b"FLV"));
    }
    ring.set_video_config(video());
    read_until(&mut client, &[0x67, 0x42, 0, 31, 0xe9]).await;
    ring.set_audio_config(audio());
    read_until(&mut client, &[0xaf, 0, 0x11, 0x90]).await;
    client.shutdown().await.unwrap();
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ring.reader_count(), 0);
}
