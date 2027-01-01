use super::*;
use tokio::time::timeout;
use xmoq::{
    error::MoqtSessionCode as Code,
    wire::request::{RequestOk, RequestUpdate},
};

const LIMIT: Duration = Duration::from_secs(5);

async fn client(s: &TestServerHandle) -> TestMoqClient {
    TestMoqClient::connect_raw_quic(s.udp_addr, s.fingerprint, "moqt://localhost", None, None).await
}

fn ns(stream: &str) -> Vec<String> {
    vec!["live".into(), stream.into()]
}
fn status(id: u64, namespace: Vec<String>, track: &str) -> RequestMessage {
    RequestMessage::TrackStatus(TrackStatus {
        request_id: id,
        track_namespace: namespace,
        track_name: track.into(),
        include_properties: false,
        authorization_token: None,
    })
}
fn announce(id: u64, namespace: Vec<String>) -> RequestMessage {
    RequestMessage::PublishNamespace(PublishNamespace {
        request_id: id,
        track_namespace: namespace,
        authorization_token: None,
    })
}
fn discover(id: u64, prefix: Vec<String>) -> RequestMessage {
    RequestMessage::SubscribeNamespace(SubscribeNamespace {
        request_id: id,
        namespace_prefix: prefix,
        hidden: false,
        authorization_token: None,
    })
}
fn publish(id: u64, stream: &str, track: &str, alias: u64) -> RequestMessage {
    RequestMessage::Publish(Publish::new(id, ns(stream), track, alias))
}

struct RequestStream {
    io: MoqBiStream,
    buf: BytesMut,
}
impl RequestStream {
    async fn open(client: &TestMoqClient, msg: RequestMessage) -> Self {
        let mut io = client.session.open_bi().await.unwrap();
        write_req(&mut io.send, &msg).await;
        Self {
            io,
            buf: BytesMut::new(),
        }
    }
    async fn read(&mut self) -> RequestMessage {
        timeout(LIMIT, read_req(&mut self.io.recv, &mut self.buf))
            .await
            .expect("response timeout")
            .expect("request stream ended early")
    }
    async fn update(&mut self, client: &mut TestMoqClient, forward: bool) {
        write_req(
            &mut self.io.send,
            &RequestMessage::RequestUpdate(RequestUpdate {
                request_id: client.next_req_id(),
                forward: Some(forward),
                ..Default::default()
            }),
        )
        .await;
        assert!(matches!(self.read().await, RequestMessage::RequestOk(_)));
    }
}

async fn rejected(c: &TestMoqClient, msg: RequestMessage, expected: MoqtRequestErrorCode) {
    let mut req = RequestStream::open(c, msg).await;
    let reply = req.read().await;
    assert!(
        matches!(&reply,RequestMessage::RequestError(err) if err.error_code==expected.as_u64()),
        "{reply:?}, expected {expected:?}"
    );
}
async fn closed(c: &TestMoqClient, expected: Code) {
    let err = timeout(LIMIT, c.session.closed())
        .await
        .expect("session was not closed");
    assert_eq!(
        err.session_close().map(|(code, _)| code),
        Some(expected.as_u32()),
        "{err:?}"
    );
}

#[tokio::test]
async fn namespace_and_track_rejections_leave_connection_usable() {
    use MoqtRequestErrorCode::*;
    let s = TestServerHandle::start(64, None, false).await;
    let mut c = client(&s).await;
    let reserved = vec![".session".into()];
    let invalid = vec!["one".into()];
    for namespace in [reserved.clone(), invalid.clone(), ns("missing")] {
        let msg = status(c.next_req_id(), namespace.clone(), "video");
        rejected(&c, msg, DoesNotExist).await;
        let msg = RequestMessage::Subscribe(Subscribe::new(c.next_req_id(), namespace, "video"));
        rejected(&c, msg, DoesNotExist).await;
    }
    for (namespace, err) in [(reserved.clone(), NotSupported), (invalid, MalformedTrack)] {
        let msg = announce(c.next_req_id(), namespace.clone());
        rejected(&c, msg, err).await;
        let msg = RequestMessage::Publish(Publish::new(c.next_req_id(), namespace, "video", 0));
        rejected(&c, msg, err).await;
    }
    let msg = discover(c.next_req_id(), reserved);
    rejected(&c, msg, DoesNotExist).await;
    let guard = s
        .hub
        .publish(StreamKey::new("live", "busy").unwrap(), "rtmp", 64, None)
        .await
        .unwrap();
    for msg in [
        announce(c.next_req_id(), ns("busy")),
        publish(c.next_req_id(), "busy", "audio", 1),
    ] {
        rejected(&c, msg, DuplicateSubscription).await;
    }
    for msg in [
        status(c.next_req_id(), ns("busy"), "unknown"),
        RequestMessage::Subscribe(Subscribe::new(c.next_req_id(), ns("busy"), "unknown")),
    ] {
        rejected(&c, msg, DoesNotExist).await;
    }
    let msg = status(c.next_req_id(), ns("busy"), "catalog");
    let mut req = RequestStream::open(&c, msg).await;
    assert!(matches!(req.read().await,RequestMessage::RequestOk(ok) if ok.properties.is_empty()));
    assert!(!guard.stream.is_kicked());
    s.stop().await;
}

#[tokio::test]
async fn anonymous_discovery_status_and_direct_publish_obey_auth() {
    let auth = Auth::new(
        "k".into(),
        "pull".into(),
        Some("push".into()),
        AuthAlgorithm::Simple,
        AuthType::Both,
    );
    let s = TestServerHandle::start(64, Some(auth), false).await;
    let c = client(&s).await;
    for msg in [
        discover(0, vec![]),
        status(2, ns("anon"), "catalog"),
        publish(4, "anon", "catalog", 0),
    ] {
        rejected(&c, msg, MoqtRequestErrorCode::Unauthorized).await;
    }
    assert!(s
        .hub
        .get(&StreamKey::new("live", "anon").unwrap())
        .is_none());
    s.stop().await;
}

#[tokio::test]
async fn invalid_initial_request_types_and_parity_are_fatal() {
    let s = TestServerHandle::start(64, None, false).await;
    for msg in [
        discover(1, vec![]),
        announce(1, ns("bad")),
        publish(1, "bad", "audio", 2),
        status(1, ns("bad"), "catalog"),
        RequestMessage::Subscribe(Subscribe::new(1, ns("bad"), "video")),
        RequestMessage::RequestOk(RequestOk::default()),
    ] {
        let c = client(&s).await;
        let expected = if matches!(msg, RequestMessage::RequestOk(_)) {
            Code::ProtocolViolation
        } else {
            Code::InvalidRequestId
        };
        let _request = RequestStream::open(&c, msg).await;
        closed(&c, expected).await;
    }
    s.stop().await;
}

#[tokio::test]
async fn stream_framing_errors_do_not_stall_dispatch() {
    let s = TestServerHandle::start(64, None, false).await;
    let mut setup = BytesMut::new();
    Setup::default().encode(&mut setup).unwrap();
    let mut go = BytesMut::new();
    GoAway::default().encode(&mut go).unwrap();
    for data in [vec![0x40], vec![0x10], vec![0x0c], setup.to_vec()] {
        let c = client(&s).await;
        let mut tx = c.session.open_uni().await.unwrap();
        tx.write_all(&data).await.unwrap();
        tx.finish().await.unwrap();
        closed(&c, Code::ProtocolViolation).await;
    }
    for data in [
        setup.to_vec(),
        go.repeat(2),
        vec![0x09, 0, 0],
        vec![0x10, 0],
        vec![],
    ] {
        let mut c = client(&s).await;
        c._local_ctrl.write_all(&data).await.unwrap();
        c._local_ctrl.finish().await.unwrap();
        closed(&c, Code::ProtocolViolation).await;
    }
    for data in [vec![3, 0], vec![0x09, 0, 0]] {
        let c = client(&s).await;
        let mut bi = c.session.open_bi().await.unwrap();
        bi.send.write_all(&data).await.unwrap();
        bi.send.finish().await.unwrap();
        closed(&c, Code::ProtocolViolation).await;
    }
    s.stop().await;
}

#[tokio::test]
async fn discovery_includes_current_streams_and_honors_half_close() {
    let s = TestServerHandle::start(64, None, false).await;
    let mut c = client(&s).await;
    let guard = s
        .hub
        .publish(
            StreamKey::new("live", "existing").unwrap(),
            "rtmp",
            64,
            None,
        )
        .await
        .unwrap();
    let msg = discover(c.next_req_id(), vec!["live".into()]);
    let mut req = RequestStream::open(&c, msg).await;
    assert!(matches!(req.read().await, RequestMessage::RequestOk(_)));
    assert!(
        matches!(req.read().await,RequestMessage::Namespace(ns) if ns.suffix==["existing.msf"])
    );
    req.update(&mut c, true).await;
    req.io.send.finish().await.unwrap();
    drop(guard);
    assert!(
        matches!(req.read().await,RequestMessage::NamespaceDone(ns) if ns.suffix==["existing.msf"])
    );
    s.stop().await;
}

#[tokio::test]
async fn wrong_request_update_type_and_replayed_request_id_end_sessions() {
    let s = TestServerHandle::start(64, None, false).await;
    let guard = s
        .hub
        .publish(StreamKey::new("live", "source").unwrap(), "rtmp", 64, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(h264_config());
    guard.stream.ring.set_audio_config(AudioCodecConfig::Opus {
        sample_rate: 48000,
        channels: 2,
    });
    for failure in 0..3 {
        for msg in [
            discover(0, vec!["other".into()]),
            announce(0, ns(&format!("push{failure}"))),
            publish(0, &format!("direct{failure}"), "audio", 1),
            RequestMessage::Subscribe(Subscribe::new(0, ns("source"), "catalog")),
            RequestMessage::Subscribe(Subscribe::new(0, ns("source"), "video")),
            RequestMessage::Subscribe(Subscribe::new(0, ns("source"), "audio")),
        ] {
            let mut c = client(&s).await;
            assert_eq!(c.next_req_id(), 0);
            let mut request = RequestStream::open(&c, msg).await;
            let reply = request.read().await;
            assert!(
                matches!(
                    reply,
                    RequestMessage::SubscribeOk(_)
                        | RequestMessage::RequestOk(_)
                        | RequestMessage::PublishOk(_)
                ),
                "{reply:?}"
            );
            request.update(&mut c, false).await;
            request.update(&mut c, true).await;
            match failure {
                0 => {
                    write_req(
                        &mut request.io.send,
                        &RequestMessage::RequestOk(RequestOk::default()),
                    )
                    .await
                }
                1 => request.io.send.write_all(&[9, 0, 0]).await.unwrap(),
                _ => {
                    write_req(
                        &mut request.io.send,
                        &RequestMessage::RequestUpdate(RequestUpdate::default()),
                    )
                    .await
                }
            }
            closed(
                &c,
                if failure == 2 {
                    Code::InvalidRequestId
                } else {
                    Code::ProtocolViolation
                },
            )
            .await;
        }
    }
    s.stop().await;
}

#[tokio::test]
async fn direct_alias_reuse_is_fatal_and_catalog_can_be_paused() {
    let s = TestServerHandle::start(64, None, false).await;
    let mut c = client(&s).await;
    let mut first = RequestStream::open(&c, publish(0, "camera", "audio", 7)).await;
    assert!(matches!(first.read().await, RequestMessage::PublishOk(_)));
    let _second = RequestStream::open(&c, publish(2, "camera", "video", 7)).await;
    closed(&c, Code::DuplicateTrackAlias).await;

    let guard = s
        .hub
        .publish(StreamKey::new("live", "ready").unwrap(), "rtmp", 64, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(h264_config());
    let mut sub = Subscribe::new(4, ns("ready"), "catalog");
    sub.forward = false;
    c = client(&s).await;
    let mut req = RequestStream::open(&c, RequestMessage::Subscribe(sub)).await;
    let RequestMessage::SubscribeOk(ok) = req.read().await else {
        panic!("catalog rejected")
    };
    req.update(&mut c, true).await;
    req.io.send.finish().await.unwrap();
    let (header, _, _) = timeout(LIMIT, c.subgroups_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(header.track_alias, ok.track_alias);
    assert_eq!(header.group_id, 0);
    s.stop().await;
}

async fn direct(c: &TestMoqClient, stream: &str, track: &str, alias: u64) -> RequestStream {
    let mut req = RequestStream::open(c, publish(alias * 2, stream, track, alias)).await;
    assert!(matches!(req.read().await, RequestMessage::PublishOk(_)));
    req
}

async fn open_group(c: &TestMoqClient, alias: u64, id: u64, tail: &[u8]) -> MoqSendStream {
    let mut tx = c.session.open_uni().await.unwrap();
    let mut buf = BytesMut::new();
    GroupHeader::live_gop(alias, id, 32)
        .encode(&mut buf)
        .unwrap();
    buf.extend_from_slice(tail);
    tx.write_chunk(buf.freeze()).await.unwrap();
    tx
}

#[tokio::test]
async fn malformed_group_framing_closes_session_but_unknown_alias_only_stops_stream() {
    let s = TestServerHandle::start(64, None, false).await;
    for tail in [&[0, 0, 5][..], &[0, 1], &[0, 0, 4, 1]] {
        let c = client(&s).await;
        let _pub = direct(&c, &format!("bad{}", tail.len()), "audio", 1).await;
        let mut tx = open_group(&c, 1, 0, tail).await;
        tx.finish().await.unwrap();
        closed(&c, Code::ProtocolViolation).await;
    }
    let c = client(&s).await;
    let mut tx = open_group(&c, 123, 0, &[]).await;
    assert_eq!(
        timeout(LIMIT, tx.stopped()).await.unwrap().unwrap(),
        Some(MoqtStreamResetCode::Cancelled.as_u32())
    );
    assert!(c.session.close_reason().is_none());
    s.stop().await;
}

#[tokio::test]
async fn direct_tracks_without_catalog_support_fragmented_objects_and_reject_old_groups() {
    let s = TestServerHandle::start(64, None, false).await;
    let c = client(&s).await;
    let mut video = direct(&c, "fallback", "video", 1).await;
    let mut audio = direct(&c, "fallback", "audio", 2).await;
    let _other = direct(&c, "fallback", "other", 3).await;
    let stream = s
        .hub
        .get(&StreamKey::new("live", "fallback").unwrap())
        .unwrap();
    let mut other = open_group(&c, 3, 0, &[0, 1, 0]).await;
    assert_eq!(
        timeout(LIMIT, other.stopped()).await.unwrap().unwrap(),
        Some(MoqtStreamResetCode::Cancelled.as_u32())
    );
    let h264 = [
        0, 0, 1, 0x67, 0x42, 0, 0x1f, 0, 0, 1, 0x68, 0x80, 0, 0, 1, 0x65, 0x88,
    ];
    for (alias, media) in [(1, &h264[..]), (2, &[0xf8, 0xff, 0xfe][..])] {
        let loc = LocFrame::with_micros(123, Bytes::copy_from_slice(media))
            .unwrap()
            .encode()
            .unwrap();
        let mut payload = BytesMut::new();
        let mut w = SubgroupWriter::new(GroupFlags::default());
        w.encode_object(&SubgroupObject::normal(0, loc), &mut payload)
            .unwrap();
        let mut tx = open_group(&c, alias, 4, &payload[..1]).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        tx.write_all(&payload[1..]).await.unwrap();
        tx.finish().await.unwrap();
        timeout(LIMIT, async {
            while stream
                .ring
                .in_frames
                .load(std::sync::atomic::Ordering::Relaxed)
                < alias
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("media was not delivered");
        let mut stale = open_group(&c, alias, 2, &payload).await;
        assert_eq!(
            timeout(LIMIT, stale.stopped()).await.unwrap().unwrap(),
            Some(MoqtStreamResetCode::TooFarBehind.as_u32())
        );
        let mut malformed = open_group(&c, alias, 7, &[0, 1, 0xff]).await;
        assert_eq!(
            timeout(LIMIT, malformed.stopped()).await.unwrap().unwrap(),
            Some(MoqtStreamResetCode::MalformedTrack.as_u32())
        );
    }
    let cat = stream.ring.tracks.load();
    assert!(matches!(
        cat.video.as_deref(),
        Some(VideoCodecConfig::H264 { .. })
    ));
    assert!(matches!(
        cat.audio.as_deref(),
        Some(AudioCodecConfig::Opus { .. })
    ));
    audio.io.send.finish().await.unwrap();
    video.io.send.finish().await.unwrap();
    s.stop().await;
}

#[tokio::test]
async fn reverse_catalog_subscribe_validates_reply_sequence() {
    let s = TestServerHandle::start(64, None, false).await;
    for index in 0..5 {
        let c = client(&s).await;
        let mut req = RequestStream::open(&c, announce(0, ns(&format!("up{index}")))).await;
        assert!(matches!(req.read().await, RequestMessage::RequestOk(_)));
        req.io.send.finish().await.unwrap();
        let mut reverse = timeout(LIMIT, c.session.accept_bi())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(read_req(&mut reverse.recv,&mut BytesMut::new()).await,Some(RequestMessage::Subscribe(sub)) if sub.track_name=="catalog")
        );
        if index >= 2 {
            write_req(
                &mut reverse.send,
                &RequestMessage::SubscribeOk(SubscribeOk {
                    track_alias: 13,
                    ..Default::default()
                }),
            )
            .await;
        }
        if index == 4 {
            write_req(
                &mut reverse.send,
                &RequestMessage::PublishDone(PublishDone::track_ended(0, "done")),
            )
            .await;
            assert!(c.session.close_reason().is_none());
        } else {
            if index % 2 == 0 {
                reverse.send.write_all(&[9, 0, 0]).await.unwrap();
            } else {
                write_req(
                    &mut reverse.send,
                    &RequestMessage::RequestOk(RequestOk::default()),
                )
                .await;
            }
            closed(&c, Code::ProtocolViolation).await;
        }
    }
    s.stop().await;
}

#[tokio::test]
async fn missing_tracks_are_rejected_after_startup_window_or_publisher_drop() {
    let s = TestServerHandle::start(64, None, false).await;
    let mut c = client(&s).await;
    for (i, track) in ["video", "audio", "video", "audio"].into_iter().enumerate() {
        let name = format!("absent{i}");
        let guard = s
            .hub
            .publish(StreamKey::new("live", &name).unwrap(), "rtmp", 64, None)
            .await
            .unwrap();
        let msg = RequestMessage::Subscribe(Subscribe::new(c.next_req_id(), ns(&name), track));
        if i < 2 {
            for pts in 0..32 {
                guard.stream.ring.push(Arc::new(MediaFrame {
                    dts_us: pts,
                    pts_us: pts,
                    payload: FramePayload::MetaData {
                        properties: Default::default(),
                    },
                }));
            }
            rejected(&c, msg, MoqtRequestErrorCode::DoesNotExist).await;
        } else {
            let mut request = RequestStream::open(&c, msg).await;
            timeout(LIMIT, async {
                while guard.stream.ring.reader_count() == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            drop(guard);
            assert!(
                matches!(request.read().await,RequestMessage::RequestError(e) if e.error_code==MoqtRequestErrorCode::DoesNotExist.as_u64())
            );
        }
    }
    s.stop().await;
}

#[tokio::test]
async fn default_http_helper_supports_preflight_and_rejects_invalid_publish_path() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, xmoq::server::build_http_helper_router("abc"))
            .await
            .unwrap()
    });
    for (method, path, status, marker) in [
        (
            "OPTIONS",
            "/certificate.sha256",
            "204",
            "access-control-allow-methods: get, options",
        ),
        ("GET", "/live/%2e%2e/publish", "400", "invalid stream path"),
    ] {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let request =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        timeout(LIMIT, socket.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
        assert!(response.to_lowercase().contains(marker));
    }
    server.abort();
}

#[test]
fn namespace_paths_canonicalize_query_and_broadcast_suffix() {
    use commonlib::auth::SecretCarrier;
    use xmoq::path::*;
    let base = ConnectionRouteContext::from_transport_and_setup(
        "/live/cam/publish",
        Some("flag&audio=unknown"),
        None,
        None,
    );
    assert_eq!(
        base.resolve_namespace(&[]).unwrap().stream_key,
        StreamKey::new("live", "cam").unwrap()
    );
    assert!(
        matches!(base.extract_secret_carrier(None),Some(SecretCarrier::Query(q)) if q=="flag&audio=unknown")
    );
    assert!(auth_token_to_carrier(&AuthToken::out_of_band(" ")).is_none());
    assert!(
        matches!(auth_token_to_carrier(&AuthToken::out_of_band("?token=A")),Some(SecretCarrier::Query(q)) if q=="token=A")
    );
    let ctx = ConnectionRouteContext::default();
    assert!(ctx.resolve_namespace(&["/".into()]).is_err());
    assert_eq!(
        ctx.resolve_namespace(&["/live/cam.msf/".into()])
            .unwrap()
            .stream_key,
        StreamKey::new("live", "cam").unwrap()
    );
    let key = StreamKey::new("live", "cam.msf").unwrap();
    let prefix = ["live".into()];
    assert_eq!(
        match_subscribe_namespace_suffix(&prefix, &prefix, &key).unwrap(),
        ["cam.msf"]
    );
    for invalid in [vec![".".into()], ns("cam")] {
        assert_eq!(match_subscribe_namespace_suffix(&[], &invalid, &key), None);
    }
}

#[tokio::test]
async fn incomplete_control_setup_and_missing_setup_have_distinct_close_codes() {
    let s = TestServerHandle::start(64, None, false).await;
    let mut tasks = tokio::task::JoinSet::new();
    for case in 0..3 {
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let cfg = build_quinn_client_config_for_fingerprints(vec![s.fingerprint], &[ALPN_MOQT_22])
            .unwrap();
        let session = MoqTransportSession::connect_raw_quic_addr(
            &endpoint,
            cfg,
            s.udp_addr,
            "localhost",
            &Url::parse("moqt://localhost").unwrap(),
        )
        .await
        .unwrap();
        tasks.spawn(async move {
            let _endpoint = endpoint;
            let mut tx = if case == 0 {
                session.open_bi().await.unwrap().send
            } else {
                session.open_uni().await.unwrap()
            };
            if case == 0 {
                write_req(&mut tx, &status(0, ns("none"), "audio")).await;
            } else {
                let mut buf = BytesMut::new();
                Setup::default().encode(&mut buf).unwrap();
                tx.write_all(&buf[..2]).await.unwrap();
                if case == 2 {
                    tx.finish().await.unwrap();
                }
            }
            let reason = timeout(Duration::from_secs(9), session.closed())
                .await
                .unwrap();
            let expected = if case == 2 {
                Code::ProtocolViolation
            } else {
                Code::ControlMessageTimeout
            };
            assert_eq!(reason.session_close().unwrap().0, expected.as_u32());
        });
    }
    while let Some(outcome) = tasks.join_next().await {
        outcome.unwrap();
    }
    s.stop().await;
}

#[tokio::test]
async fn catalog_is_delayed_until_metadata_and_audio_rolls_groups_across_half_close() {
    let s = TestServerHandle::start(64, None, false).await;
    let c = client(&s).await;
    let key = StreamKey::new("live", "delayed").unwrap();
    let guard = s.hub.publish(key, "rtmp", 64, None).await.unwrap();
    let ring = &guard.stream.ring;
    let mut catalog = RequestStream::open(
        &c,
        RequestMessage::Subscribe(Subscribe::new(0, ns("delayed"), "catalog")),
    )
    .await;
    timeout(LIMIT, async {
        while ring.reader_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    ring.set_audio_config(AudioCodecConfig::Opus {
        sample_rate: 48000,
        channels: 2,
    });
    let push = |pts| {
        ring.push(Arc::new(MediaFrame {
            pts_us: pts,
            dts_us: pts,
            payload: FramePayload::Audio {
                codec: AudioCodec::Opus,
                data: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
            },
        }))
    };
    push(0);
    assert!(matches!(
        catalog.read().await,
        RequestMessage::SubscribeOk(_)
    ));
    let mut audio = RequestStream::open(
        &c,
        RequestMessage::Subscribe(Subscribe::new(2, ns("delayed"), "audio")),
    )
    .await;
    let RequestMessage::SubscribeOk(ack) = audio.read().await else {
        panic!("audio rejected")
    };
    audio.io.send.finish().await.unwrap();
    let mut c = c;
    let mut objects = c.spawn_live_object_reader();
    for pts in [20000, 1100000, 2200000] {
        push(pts);
    }
    let mut groups = std::collections::BTreeSet::new();
    timeout(LIMIT, async {
        while groups.len() < 3 {
            let (alias, group, raw) = objects.recv().await.unwrap();
            if alias == ack.track_alias {
                assert_eq!(
                    LocFrame::decode(raw).unwrap().payload.as_ref(),
                    &[0xf8, 0xff, 0xfe]
                );
                groups.insert(group);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(groups.into_iter().collect::<Vec<_>>(), [0, 1, 2]);
    audio.io.recv.stop(MoqtStreamResetCode::Cancelled.as_u32());
    s.stop().await;
}

#[tokio::test]
async fn direct_catalog_recovers_from_invalid_updates_and_wakes_waiting_audio() {
    let s = TestServerHandle::start(64, None, false).await;
    let c = client(&s).await;
    let _catalog = direct(&c, "early", "catalog", 1).await;
    let _audio = direct(&c, "early", "audio", 2).await;
    let loc = LocFrame::with_micros(30, Bytes::from_static(&[0xf8, 0xff, 0xfe]))
        .unwrap()
        .encode()
        .unwrap();
    send_subgroup_objects(&c.session, 2, 0, 32, &[Bytes::new(), loc]).await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    let good = MsfCatalog::from_track_catalog(
        &TrackCatalog {
            version: 1,
            video: None,
            audio: Some(Arc::new(AudioCodecConfig::Opus {
                sample_rate: 48000,
                channels: 2,
            })),
            metadata: None,
        },
        None,
    )
    .to_json_bytes()
    .unwrap();
    let unsupported = Bytes::from_static(br#"{"version":1,"tracks":[{"name":"audio","role":"audio","codec":"pcm","packaging":"loc"}]}"#);
    send_subgroup_objects(
        &c.session,
        1,
        0,
        32,
        &[Bytes::from_static(b"bad"), unsupported, good],
    )
    .await;
    let stream = s
        .hub
        .get(&StreamKey::new("live", "early").unwrap())
        .unwrap();
    timeout(LIMIT, async {
        while stream
            .ring
            .in_frames
            .load(std::sync::atomic::Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(stream.ring.tracks.load().audio.is_some());
    s.stop().await;
}

#[tokio::test]
async fn wildcard_bind_is_released_on_drop_and_run_task_cancellation() {
    let cfg = MoqServerConfig {
        enabled: true,
        port: 0,
        web_ui: false,
        ..Default::default()
    };
    let server = MoqServer::bind_sync(cfg, Hub::new(), None).unwrap();
    let addr = server.local_addr();
    assert!(addr.ip().is_unspecified());
    assert_ne!(addr.port(), 0);
    drop(server);
    let local = MoqServerConfig {
        enabled: true,
        bind: "127.0.0.1".into(),
        port: 0,
        web_ui: false,
        ..Default::default()
    };
    let server = MoqServer::bind_sync(local, Hub::new(), None).unwrap();
    let addr = server.local_addr();
    let task = tokio::spawn(server.run());
    tokio::task::yield_now().await;
    assert!(std::net::UdpSocket::bind(addr).is_err());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    timeout(LIMIT, async {
        while std::net::UdpSocket::bind(addr).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}
