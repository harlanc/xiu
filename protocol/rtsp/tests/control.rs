use bytes::{Bytes, BytesMut};
use commonlib::{
    auth::{Auth, AuthAlgorithm, AuthType},
    errors::{AuthError, AuthErrorValue},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpListener, TcpStream, UdpSocket,
    },
    time::timeout,
};
use xiu_core::{
    hub::{Hub, HubError},
    media::{StreamKey, StreamKeyError, VideoCodecConfig},
};
use xrtsp::{
    global_trait::{Marshal, Unmarshal},
    relay::{errors::RelayError, pull_client_manager::RtspPullClientManager},
    rtsp::RtspServer,
    rtsp_transport::{ProtocolType, RtspTransport},
    session::{
        client_session::RtspClientSession,
        define::{ClientSessionType, ServerSessionType},
        errors::{SessionError, SessionErrorValue},
        read_wire_frame, write_interleaved_packet, write_rtsp_text, RtspWireFrame,
    },
};
fn sender_report() -> [u8; 28] {
    let mut packet = [0; 28];
    packet[..8].copy_from_slice(&[128, 200, 0, 6, 0, 0, 0, 1]);
    packet
}
const SDP: &str = "v=0\r\ns=test\r\nt=0 0\r\nm=audio 0 RTP/AVP 0\r\na=control:audio\r\n";
const TCP: &str = "Transport: RTP/AVP/TCP;unicast\r\n";

struct Peer {
    r: OwnedReadHalf,
    w: OwnedWriteHalf,
    buf: BytesMut,
    seq: u32,
}
impl Peer {
    async fn connect(addr: SocketAddr) -> Self {
        let (r, w) = TcpStream::connect(addr).await.unwrap().into_split();
        Self {
            r,
            w,
            buf: BytesMut::new(),
            seq: 0,
        }
    }
    async fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &str,
        body: &str,
        status: u16,
    ) -> String {
        self.seq += 1;
        let request = format!("{method} rtsp://127.0.0.1/{path} RTSP/1.0\r\nCSeq: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}",self.seq,body.len());
        write_rtsp_text(&mut self.w, &request).await.unwrap();
        let response = timeout(Duration::from_secs(4), async {
            loop {
                match read_wire_frame(&mut self.r, &mut self.buf)
                    .await
                    .unwrap()
                    .expect("session closed before reply")
                {
                    RtspWireFrame::Message(msg) => break String::from_utf8(msg.to_vec()).unwrap(),
                    RtspWireFrame::Interleaved { .. } => continue,
                }
            }
        })
        .await
        .unwrap();
        assert!(
            response.starts_with(&format!("RTSP/1.0 {status}")),
            "{method} {path}: {response}"
        );
        response
    }
}

async fn listen(hub: Arc<Hub>, auth: Option<Auth>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(RtspServer::serve_listener(listener, hub, auth));
    addr
}

#[tokio::test]
async fn rejected_announcements_and_invalid_methods() {
    let hub = Hub::new();
    let addr = listen(hub.clone(), None).await;
    for (method, path, headers, body, status) in [
        ("DESCRIBE", "invalid", "", "", 400),
        ("DESCRIBE", "live/test", "", "", 404),
        ("ANNOUNCE", "invalid", "", SDP, 400),
        ("ANNOUNCE", "live/test", "", "", 400),
        ("PLAY", "live/test", "", "", 404),
        ("SETUP", "live/test", "", "", 400),
        ("SETUP", "live/test", TCP, "", 404),
        ("UNSUPPORTED", "live/test", "", "", 405),
        ("GET_PARAMETER", "live/test", "", "", 200),
        ("TEARDOWN", "live/test", "", "", 200),
    ] {
        Peer::connect(addr)
            .await
            .request(method, path, headers, body, status)
            .await;
    }
    let auth = Auth::new(
        String::new(),
        "secret".into(),
        None,
        AuthAlgorithm::Simple,
        AuthType::Both,
    );
    let protected = listen(hub.clone(), Some(auth)).await;
    for method in ["ANNOUNCE", "PLAY"] {
        Peer::connect(protected)
            .await
            .request(method, "live/test?token=wrong", "", SDP, 401)
            .await;
    }
    assert!(hub.list_streams().is_empty());
    let mut peer = Peer::connect(protected).await;
    peer.request("ANNOUNCE", "live/test?token=secret", "", SDP, 200)
        .await;
    Peer::connect(addr)
        .await
        .request("ANNOUNCE", "live/test", "", SDP, 406)
        .await;
    let setup = peer.request("SETUP", "live/test/audio", TCP, "", 200).await;
    assert!(setup.contains("interleaved=2-3"));
    write_interleaved_packet(&mut peer.w, 2, b"bad")
        .await
        .unwrap();
    write_interleaved_packet(&mut peer.w, 3, b"bad")
        .await
        .unwrap();
    write_interleaved_packet(&mut peer.w, 3, &sender_report())
        .await
        .unwrap();
    let reply = timeout(
        Duration::from_secs(3),
        read_wire_frame(&mut peer.r, &mut peer.buf),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(reply,Some(RtspWireFrame::Interleaved{channel:3,payload}) if payload[1]==201));
    for method in [
        "RECORD",
        "GET_PARAMETER",
        "SET_PARAMETER",
        "PAUSE",
        "TEARDOWN",
    ] {
        let text = peer
            .request(
                method,
                "live/test",
                "Range: npt=01:02:03.004-02:00:00\r\n",
                "",
                200,
            )
            .await;
        assert!(text.contains("Session:"));
    }
}

#[tokio::test]
async fn playback_accepts_interleaved_control_and_teardown() {
    let hub = Hub::new();
    let key = StreamKey::new("live", "cam").unwrap();
    let publisher = hub.publish(key, "rtmp", 64, None).await.unwrap();
    let addr = listen(hub, None).await;
    let mut peer = Peer::connect(addr).await;
    let ring = publisher.stream.ring.clone();
    tokio::spawn(async move {
        while ring.reader_count() == 0 {
            tokio::task::yield_now().await;
        }
        ring.set_video_config(VideoCodecConfig::H264 {
            sps: Bytes::from_static(&[0x67, 0x42, 0, 31]),
            pps: Bytes::from_static(&[0x68, 1]),
            width: 0,
            height: 0,
        });
    });
    let desc = peer.request("DESCRIBE", "live/cam", "", "", 200).await;
    assert!(desc.contains("H264/90000"));
    let setup = peer
        .request("SETUP", "live/cam/streamid=0", TCP, "", 200)
        .await;
    assert!(setup.contains("interleaved=0-1"));
    peer.request("PLAY", "live/cam", "", "", 200).await;
    write_interleaved_packet(&mut peer.w, 1, b"feedback")
        .await
        .unwrap();
    let options = peer.request("OPTIONS", "live/cam", "", "", 200).await;
    assert!(options.contains("TEARDOWN"));
    for method in ["GET_PARAMETER", "TEARDOWN"] {
        assert!(peer
            .request(method, "live/cam", "", "", 200)
            .await
            .contains("Session:"));
    }
    let mut direct = Peer::connect(addr).await;
    direct.request("PLAY", "live/cam", "", "", 200).await;
    direct.w.shutdown().await.unwrap();
}

#[tokio::test]
async fn udp_record_ingests_rtp_after_short_datagram() {
    let hub = Hub::new();
    let addr = listen(hub.clone(), None).await;
    let mut peer = Peer::connect(addr).await;
    peer.request("ANNOUNCE", "live/test", "", SDP, 200).await;
    let text = peer
        .request(
            "SETUP",
            "live/test/audio",
            "Transport: RTP/AVP/UDP;unicast;mode=record\r\n",
            "",
            200,
        )
        .await;
    let transport = text
        .lines()
        .find_map(|line| line.strip_prefix("Transport: "))
        .unwrap();
    let [rtp, rtcp] = RtspTransport::unmarshal(transport)
        .unwrap()
        .server_port
        .unwrap();
    assert_eq!(rtp + 1, rtcp);
    peer.request("RECORD", "live/test", "", "", 200).await;
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    sender.send_to(b"x", ("127.0.0.1", rtp)).await.unwrap();
    sender.send_to(b"x", ("127.0.0.1", rtcp)).await.unwrap();
    let stream = hub.get(&StreamKey::new("live", "test").unwrap()).unwrap();
    let mut reader = stream
        .ring
        .subscribe(xiu_core::ring::LagPolicy::LiveSmooth { initial_gops: 1 });
    sender
        .send_to(
            &[128, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 12, 13, 14],
            ("127.0.0.1", rtp),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if let xiu_core::ring::ReadBatch::Frames { items, .. } = reader.next_batch(1).await {
                assert_eq!(items[0].byte_len(), 3);
                break;
            }
        }
    })
    .await
    .unwrap();
    sender
        .send_to(&sender_report(), ("127.0.0.1", rtcp))
        .await
        .unwrap();
    let mut reply = [0; 128];
    let n = timeout(Duration::from_secs(3), sender.recv(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(n >= 8);
    assert_eq!(reply[1], 201);
    assert!(hub.kick(&stream.key));
    assert!(timeout(
        Duration::from_secs(3),
        read_wire_frame(&mut peer.r, &mut peer.buf)
    )
    .await
    .unwrap()
    .unwrap()
    .is_none());
}

#[tokio::test]
async fn framing_enforces_body_header_limits_and_preserves_pipelined_messages() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut peer = Peer::connect(listener.local_addr().unwrap()).await;
    let (mut r, _) = listener.accept().await.unwrap().0.into_split();
    for (payload, reason) in [
        (vec![65; 65537], "64 KiB"),
        (
            b"RTSP/1.0 200 OK\r\nContent-Length: -1\r\n\r\n".to_vec(),
            "invalid content-length",
        ),
        (
            b"RTSP/1.0 200 OK\r\nContent-Length: 524289\r\n\r\n".to_vec(),
            "512 KiB",
        ),
        (b"\xff\r\n\r\n".to_vec(), "Utf8Error"),
    ] {
        let mut buf = BytesMut::from(payload.as_slice());
        assert!(read_wire_frame(&mut r, &mut buf)
            .await
            .unwrap_err()
            .to_string()
            .contains(reason));
    }
    let mut buf = BytesMut::from("RTSP/1.0 200 OK\r\nmalformed\r\nContent-length: 4\r\n\r\n$a");
    write_rtsp_text(&mut peer.w, "bc").await.unwrap();
    write_interleaved_packet(&mut peer.w, 2, &vec![0; 65536])
        .await
        .unwrap();
    write_interleaved_packet(&mut peer.w, 9, b"binary")
        .await
        .unwrap();
    peer.w.shutdown().await.unwrap();
    assert!(
        matches!(read_wire_frame(&mut r,&mut buf).await.unwrap(),Some(RtspWireFrame::Message(m)) if m.ends_with(b"$abc"))
    );
    assert!(
        matches!(read_wire_frame(&mut r,&mut buf).await.unwrap(),Some(RtspWireFrame::Interleaved{channel:9,payload}) if payload==b"binary"[..])
    );
    assert!(read_wire_frame(&mut r, &mut buf).await.unwrap().is_none());
}

#[tokio::test]
async fn diagnostics_and_relay_validation() {
    let hub = Hub::new();
    let manager = RtspPullClientManager::new(hub.clone());
    for (id, path, addr, reason) in [
        (" ", "live/key", "127.0.0.1", "empty relay id"),
        ("a", "bad", "127.0.0.1", "invalid stream key"),
        ("b", "live/key", " ", "invalid server address"),
    ] {
        assert!(manager
            .start_pull(id.into(), path.into(), addr.into())
            .unwrap_err()
            .to_string()
            .contains(reason));
    }
    assert!(manager.list_pulls().is_empty());
    assert!(!manager.stop_pull("none"));
    assert!(RelayError::NotFound("a".into())
        .to_string()
        .contains("not found"));
    assert!(RelayError::AlreadyExists("a".into())
        .to_string()
        .contains("already exists"));
    assert_eq!(ServerSessionType::Pull.to_string(), "pull");
    assert_eq!(ServerSessionType::Push.to_string(), "push");
    let failures: [(SessionError, &str); 7] = [
        (
            StreamKeyError::InvalidCharacter.into(),
            "invalid stream key",
        ),
        (HubError::AdmissionDenied("busy".into()).into(), "busy"),
        (
            AuthError {
                value: AuthErrorValue::NoTokenFound,
            }
            .into(),
            "no token",
        ),
        (xrtp::RtpError::Malformed("packet").into(), "packet"),
        (std::io::Error::other("closed").into(), "closed"),
        (
            SessionError {
                value: SessionErrorValue::RtspResponseStatusError,
            },
            "response status",
        ),
        (SessionError::protocol("bad frame"), "bad frame"),
    ];
    for (err, reason) in failures {
        assert!(err.to_string().contains(reason));
    }
    let invalid = RtspServer::new("bad".into(), hub.clone(), None)
        .run()
        .await
        .unwrap_err();
    assert_eq!(invalid.kind(), std::io::ErrorKind::InvalidInput);
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = occupied.local_addr().unwrap();
    assert!(RtspServer::new(addr.to_string(), hub.clone(), None)
        .run()
        .await
        .is_err());
    let (tx, rx) = tokio::sync::watch::channel(false);
    drop(tx);
    RtspServer::serve_listener_with_shutdown(occupied, hub, None, rx)
        .await
        .unwrap();
    let transport = RtspTransport::unmarshal(
        "RTP/AVP;multicast;client_port=4-5;server_port=6-7;ssrc=42;mode=record",
    )
    .unwrap();
    assert_eq!(
        transport.marshal(),
        "RTP/AVP/UDP;multicast;client_port=4-5;server_port=6-7;ssrc=42;mode=record"
    );
}

#[tokio::test]
async fn client_distinguishes_rejected_and_truncated_responses() {
    for (reply, reason) in [
        (
            "RTSP/1.0 404 Not Found\r\nCSeq: 1\r\n\r\n",
            "response status",
        ),
        ("RTSP/1.0", "eof"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = RtspClientSession::new(
            listener.local_addr().unwrap().to_string(),
            "live/cam".into(),
            ProtocolType::TCP,
            Hub::new(),
            ClientSessionType::Pull,
        )
        .await
        .unwrap();
        let (mut r, mut w) = listener.accept().await.unwrap().0.into_split();
        let server = tokio::spawn(async move {
            let mut buf = BytesMut::new();
            read_wire_frame(&mut r, &mut buf).await.unwrap().unwrap();
            write_interleaved_packet(&mut w, 3, b"early").await.unwrap();
            write_rtsp_text(&mut w, reply).await.unwrap();
            w.shutdown().await.unwrap();
        });
        let err = timeout(Duration::from_secs(3), client.run())
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn udp_push_relays_gop_and_stops_when_source_closes() {
    use xiu_core::media::{AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, VideoCodec};
    use xiu_core::ring::{LagPolicy, ReadBatch};
    let hub = Hub::new();
    let dst = Hub::new();
    let addr = listen(dst.clone(), None).await;
    let mut session = RtspClientSession::new(
        addr.to_string(),
        "live/relay".into(),
        ProtocolType::UDP,
        hub.clone(),
        ClientSessionType::Push,
    )
    .await
    .unwrap();
    let key = StreamKey::new("live", "relay").unwrap();
    let source = hub.publish(key, "rtmp", 64, None).await.unwrap();
    let mut rx = dst.watch_publish();
    let task = tokio::spawn(async move { session.run().await });
    timeout(Duration::from_secs(5), async {
        let ring = &source.stream.ring;
        while ring.reader_count() == 0 {
            tokio::task::yield_now().await;
        }
        ring.set_video_config(VideoCodecConfig::H264 {
            sps: Bytes::from_static(&[0x67, 0x42, 0, 31]),
            pps: Bytes::from_static(&[0x68, 1]),
            width: 0,
            height: 0,
        });
        ring.set_audio_config(AudioCodecConfig::G711 {
            is_alaw: false,
            sample_rate: 8000,
            channels: 1,
        });
        let key = rx.recv().await.unwrap();
        let (_, mut reader) = dst
            .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
            .unwrap();
        for payload in [
            FramePayload::Video {
                codec: VideoCodec::H264,
                is_keyframe: true,
                total_bytes: 3,
                units: Arc::from([Bytes::from_static(&[0x65, 0x88, 0x84])]),
            },
            FramePayload::Audio {
                codec: AudioCodec::Pcmu,
                data: Bytes::from_static(&[7, 8, 9]),
            },
            FramePayload::MetaData {
                properties: Default::default(),
            },
        ] {
            ring.push(Arc::new(MediaFrame {
                dts_us: 0,
                pts_us: 0,
                payload,
            }));
        }
        let (mut video, mut audio) = (false, false);
        while !(video && audio) {
            match reader.next_batch(4).await {
                ReadBatch::Frames { items, .. } => {
                    for f in items {
                        video |= matches!(f.payload, FramePayload::Video { .. });
                        audio |= matches!(f.payload, FramePayload::Audio { .. });
                    }
                }
                ReadBatch::Closed => panic!("premature EOF"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    drop(source);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn pull_client_handles_absolute_control_uri_and_rtcp_then_releases_publication() {
    use std::sync::atomic::AtomicBool;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hub = Hub::new();
    let stop = Arc::new(tokio::sync::Notify::new());
    let mut session = RtspClientSession::with_shutdown(
        addr.to_string(),
        "live/cam".into(),
        ProtocolType::TCP,
        hub.clone(),
        ClientSessionType::Pull,
        Arc::new(AtomicBool::new(true)),
        stop.clone(),
    )
    .await
    .unwrap();
    let (mut r, mut w) = listener.accept().await.unwrap().0.into_split();
    let task = tokio::spawn(async move { session.run().await });
    let mut buf = BytesMut::new();
    let exercise = async {
        for (i, method) in ["OPTIONS", "DESCRIBE", "SETUP", "PLAY"]
            .into_iter()
            .enumerate()
        {
            let Some(RtspWireFrame::Message(request)) =
                read_wire_frame(&mut r, &mut buf).await.unwrap()
            else {
                panic!("expected {method}")
            };
            assert!(request.starts_with(method.as_bytes()));
            let body = if method == "DESCRIBE" {
                "v=0\r\nm=application 0 RTP/AVP 100\r\nm=video 0 RTP/AVP 101\r\na=rtpmap:101 unknown/90000\r\nm=audio 0 RTP/AVP 0\r\na=control:rtsp://127.0.0.1/absolute\r\n"
            } else {
                ""
            };
            let headers = if method == "SETUP" {
                assert!(request.starts_with(b"SETUP rtsp://127.0.0.1/absolute "));
                "Transport: RTP/AVP/TCP;interleaved=4-5\r\nSession: id;timeout=30\r\n"
            } else {
                ""
            };
            write_rtsp_text(
                &mut w,
                &format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                    i + 1,
                    body.len()
                ),
            )
            .await
            .unwrap();
        }
        write_rtsp_text(&mut w, "RTSP/1.0 200 OK\r\nCSeq: 5\r\n\r\n")
            .await
            .unwrap();
        write_interleaved_packet(&mut w, 4, b"x").await.unwrap();
        write_interleaved_packet(&mut w, 5, &sender_report())
            .await
            .unwrap();
        let reply = read_wire_frame(&mut r, &mut buf).await.unwrap();
        assert!(
            matches!(reply,Some(RtspWireFrame::Interleaved{channel:5,payload}) if payload[1]==201)
        );
        stop.notify_one();
        let teardown = read_wire_frame(&mut r, &mut buf).await.unwrap();
        assert!(matches!(teardown,Some(RtspWireFrame::Message(m)) if m.starts_with(b"TEARDOWN ")));
        task.await.unwrap().unwrap();
        assert!(hub.list_streams().is_empty());
    };
    timeout(Duration::from_secs(5), exercise).await.unwrap();
}

#[tokio::test]
async fn publisher_disconnect_flushes_tracks_and_allows_republication() {
    let hub = Hub::new();
    let addr = listen(hub.clone(), None).await;
    let key = StreamKey::new("live", "test").unwrap();
    for _ in 0..2 {
        let mut peer = Peer::connect(addr).await;
        peer.request("ANNOUNCE", "live/test", "", SDP, 200).await;
        assert!(hub.get(&key).is_some());
        peer.w.shutdown().await.unwrap();
        timeout(Duration::from_secs(3), async {
            while hub.get(&key).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn failed_publish_admission_is_forbidden_without_creating_a_stream() {
    use xiu_core::hub::WebhookConfig;
    // A bad webhook configuration must fail closed even before an HTTP connection is made.
    let hub = Hub::with_webhooks(WebhookConfig {
        on_publish: Some("missing-url-scheme".into()),
        timeout_ms: 2000,
        ..Default::default()
    });
    let addr = listen(hub.clone(), None).await;
    Peer::connect(addr)
        .await
        .request("ANNOUNCE", "live/test", "", SDP, 403)
        .await;
    assert!(hub.list_streams().is_empty());
}

#[tokio::test]
async fn udp_pull_reports_reception_and_exits_when_kicked() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = Hub::new();
    let mut session = RtspClientSession::new(
        listener.local_addr().unwrap().to_string(),
        "live/cam".into(),
        ProtocolType::UDP,
        hub.clone(),
        ClientSessionType::Pull,
    )
    .await
    .unwrap();
    let (mut r, mut w) = listener.accept().await.unwrap().0.into_split();
    let task = tokio::spawn(async move { session.run().await });
    let mut buf = BytesMut::new();
    let feedback = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = feedback.local_addr().unwrap().port();
    let mut client_port = None;
    timeout(Duration::from_secs(5), async {
        for (i, method) in ["OPTIONS", "DESCRIBE", "SETUP", "PLAY"]
            .into_iter()
            .enumerate()
        {
            let Some(RtspWireFrame::Message(request)) =
                read_wire_frame(&mut r, &mut buf).await.unwrap()
            else {
                panic!("expected {method}")
            };
            assert!(request.starts_with(method.as_bytes()));
            let body = if method == "DESCRIBE" {
                "v=0\r\nm=audio 0 RTP/AVP 8\r\na=control:*\r\n"
            } else {
                ""
            };
            let headers = if method == "SETUP" {
                let text = std::str::from_utf8(&request).unwrap();
                let transport = text
                    .lines()
                    .find_map(|line| line.strip_prefix("Transport: "))
                    .unwrap();
                client_port = RtspTransport::unmarshal(transport).unwrap().client_port;
                format!("Transport: RTP/AVP;unicast;server_port={port}-{port}\r\n")
            } else {
                String::new()
            };
            write_rtsp_text(
                &mut w,
                &format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                    i + 1,
                    body.len()
                ),
            )
            .await
            .unwrap();
        }
        write_interleaved_packet(&mut w, 0, b"ignored")
            .await
            .unwrap();
        let dest = ("127.0.0.1", client_port.unwrap()[1]);
        feedback.send_to(&sender_report(), dest).await.unwrap();
        let mut response = [0; 128];
        let n = feedback.recv(&mut response).await.unwrap();
        assert!(n >= 8);
        assert_eq!(response[1], 201);
        assert!(hub.kick(&StreamKey::new("live", "cam").unwrap()));
        assert!(task
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("kicked"));
    })
    .await
    .unwrap();
}
