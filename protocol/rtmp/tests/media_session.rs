use bytes::{Bytes, BytesMut};
use commonlib::auth::{Auth, AuthAlgorithm, AuthType};
use indexmap::IndexMap;
use rtmp::{
    chunk::unpacketizer::ChunkUnpacketizer,
    messages::define::RtmpMessageData,
    netconnection::writer::NetConnection,
    netstream::writer::NetStreamWriter,
    protocol_control_messages::writer::ProtocolControlMessagesWriter,
    rtmp::RtmpServer,
    session::{
        define::SessionType, errors::SessionErrorValue, play::stream_rtmp_session,
        publish::RtmpPublisher, server_session::ServerSession,
    },
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use xflv::{
    amf0::{amf0_writer::Amf0Writer, Amf0ValueType::*},
    eflv::INTERNAL_ERTMP_COLOR_INFO_KEY,
};
use xiu_core::{
    hub::Hub,
    media::{AudioCodec, AudioCodecConfig, FramePayload, StreamKey},
    ring::{LagPolicy, ReadBatch},
};

async fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    (listener.accept().await.unwrap().0, client)
}

#[tokio::test]
async fn g711_and_legacy_opus_configure_once_and_keep_monotone_time() {
    let hub = Hub::new();
    assert!(RtmpPublisher::start(&hub, "", "test", 64, None)
        .await
        .is_err());
    for (header, expected_codec, config) in [
        (
            0x70,
            AudioCodec::Pcma,
            AudioCodecConfig::G711 {
                is_alaw: true,
                sample_rate: 8000,
                channels: 1,
            },
        ),
        (
            0x81,
            AudioCodec::Pcmu,
            AudioCodecConfig::G711 {
                is_alaw: false,
                sample_rate: 8000,
                channels: 2,
            },
        ),
        (
            0xdf,
            AudioCodec::Opus,
            AudioCodecConfig::Opus {
                sample_rate: 48000,
                channels: 2,
            },
        ),
    ] {
        let mut publisher = RtmpPublisher::start(&hub, "live", "test", 64, None)
            .await
            .unwrap();
        assert!(RtmpPublisher::start(&hub, "live", "test", 64, None)
            .await
            .is_err());
        let mut reader = publisher
            .stream()
            .ring
            .subscribe(LagPolicy::LiveSmooth { initial_gops: 1 });
        publisher.on_audio_data(Bytes::new(), 0);
        publisher.on_audio_data(Bytes::from(vec![header, 1, 2]), 10);
        let tracks = reader.tracks();
        assert_eq!(tracks.audio.as_deref(), Some(&config));
        publisher.on_audio_data(Bytes::from(vec![header, 3, 4]), 9);
        assert_eq!(reader.tracks().version, tracks.version);
        let items = timeout(Duration::from_secs(1), async {
            loop {
                match reader.next_batch(10).await {
                    ReadBatch::Frames { items, .. } => break items,
                    ReadBatch::TracksUpdated(_) => continue,
                    ReadBatch::Closed => panic!("publisher closed"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0].dts_us <= items[1].dts_us);
        for (f, payload) in items.iter().zip([[1, 2], [3, 4]]) {
            assert!(
                matches!(&f.payload,FramePayload::Audio{codec,data} if *codec==expected_codec && data[..]==payload)
            );
        }
    }
}

fn metadata(name: &str) -> BytesMut {
    let mut w = Amf0Writer::new();
    w.write_string("onMetaData").unwrap();
    w.write_object(&IndexMap::from([
        ("title".into(), UTF8String(name.into())),
        (
            INTERNAL_ERTMP_COLOR_INFO_KEY.into(),
            UTF8String("spoofed".into()),
        ),
    ]))
    .unwrap();
    w.extract_current_bytes()
}
fn color_info(reset: bool) -> Bytes {
    let mut w = Amf0Writer::new();
    w.write_string("colorInfo").unwrap();
    if reset {
        w.write_undefined().unwrap();
    } else {
        w.write_object(&IndexMap::from([(
            "colorConfig".into(),
            Object(IndexMap::from([("bitDepth".into(), Number(10.))])),
        )]))
        .unwrap();
    }
    let mut tag = BytesMut::from(&b"\x94hvc1"[..]);
    tag.extend_from_slice(&w.extract_current_bytes());
    tag.freeze()
}
async fn read_through(client: &mut TcpStream, marker: &[u8]) -> Vec<u8> {
    timeout(Duration::from_secs(3), async {
        let mut b = vec![];
        while !b.windows(marker.len()).any(|v| v == marker) {
            assert_ne!(client.read_buf(&mut b).await.unwrap(), 0);
        }
        b
    })
    .await
    .expect("missing RTMP data")
}

#[tokio::test]
async fn metadata_updates_keep_hdr_separate_and_playback_honors_control_commands() {
    for action in ["deleteStream", "reconnect", "eof"] {
        let hub = Hub::new();
        let mut publisher = RtmpPublisher::start(&hub, "live", "hdr", 64, None)
            .await
            .unwrap();
        publisher.on_meta_data(Bytes::from_static(&[255]), 0);
        publisher.on_meta_data(Bytes::from_static(&[5]), 0);
        let ring = Arc::clone(&publisher.stream().ring);
        assert!(ring.tracks.load().metadata.is_none());
        let reader = ring.subscribe(LagPolicy::LiveSmooth { initial_gops: 1 });
        let (server, mut client) = sockets().await;
        let (mut r, mut w) = server.into_split();
        let task = tokio::spawn(async move {
            stream_rtmp_session(
                &mut r,
                &mut w,
                &mut ChunkUnpacketizer::new(),
                reader,
                1,
                4096,
            )
            .await
        });
        publisher.on_meta_data(metadata("first").freeze(), 10);
        let first = read_through(&mut client, b"first").await;
        assert!(!first.windows(7).any(|v| v == b"spoofed"));
        publisher.on_video_data(color_info(false), 12);
        read_through(&mut client, b"bitDepth").await;
        publisher.on_meta_data(metadata("second").freeze(), 13);
        read_through(&mut client, b"second").await;
        let frame = ring.tracks.load().metadata.clone().unwrap();
        let FramePayload::MetaData { properties } = &frame.payload else {
            panic!()
        };
        assert_eq!(properties[INTERNAL_ERTMP_COLOR_INFO_KEY]["fourcc"], "hvc1");
        assert_eq!(properties["title"], "second");
        publisher.on_video_data(color_info(true), 14);
        let reset = ring.tracks.load().metadata.clone().unwrap();
        let FramePayload::MetaData { properties } = &reset.payload else {
            panic!()
        };
        assert!(!properties.contains_key(INTERNAL_ERTMP_COLOR_INFO_KEY));
        ring.push(reset);
        read_through(&mut client, b"second").await;
        let mut wire = Vec::new();
        let mut ctrl = ProtocolControlMessagesWriter::new(&mut wire);
        ctrl.write_set_chunk_size(4096).await.unwrap();
        ctrl.write_acknowledgement(1).await.unwrap();
        let mut ns = NetStreamWriter::new(&mut wire);
        ns.write_on_status(&0., "status", "NetStream.Play.Start", "ready")
            .await
            .unwrap();
        match action {
            "deleteStream" => ns.write_delete_stream(&0., &1.).await.unwrap(),
            "reconnect" => NetConnection::new(&mut wire)
                .write_reconnect_request(None, "move")
                .await
                .unwrap(),
            _ => {}
        }
        client.write_all(&wire).await.unwrap();
        if action == "eof" {
            client.shutdown().await.unwrap();
        }
        timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(ring.reader_count(), 0);
    }
}

#[tokio::test]
async fn authenticated_commands_validate_inputs_and_release_publisher() {
    let hub = Hub::new();
    let (server, _client) = sockets().await;
    let auth = Auth::new(
        String::new(),
        "secret".into(),
        None,
        AuthAlgorithm::Simple,
        AuthType::Both,
    );
    let mut sess = ServerSession::new(server, hub.clone(), 1, None, Some(auth));
    let connect = UTF8String("connect".into());
    let error = sess
        .on_amf0_command_message(&0, &connect, &Null, &Null, &mut vec![])
        .await
        .unwrap_err();
    assert!(matches!(error.value, SessionErrorValue::NoAppName));
    sess.on_amf0_command_message(&0, &Null, &Null, &Null, &mut vec![])
        .await
        .unwrap();
    let obj = Object(IndexMap::from([
        ("app".into(), UTF8String("live?query".into())),
        (
            "swfUrl".into(),
            UTF8String("rtmp://localhost/live/key?token=secret".into()),
        ),
        ("flashVer".into(), UTF8String("client".into())),
        ("pageUrl".into(), UTF8String("/".into())),
        ("tcUrl".into(), UTF8String("rtmp://localhost/live".into())),
        ("fpad".into(), Boolean(true)),
        ("audioCodecs".into(), Number(4071.)),
        ("videoCodecs".into(), Number(252.)),
        ("videoFunction".into(), Number(1.)),
        ("objectEncoding".into(), Number(0.)),
    ]));
    sess.on_amf0_command_message(&0, &connect, &Number(1.), &obj, &mut vec![])
        .await
        .unwrap();
    assert_eq!(sess.app_name, "live");
    assert!(sess.on_play(&0., &1, &mut vec![]).await.is_err());
    assert!(matches!(
        sess.on_play(&0., &1, &mut vec![UTF8String("key".into())])
            .await
            .unwrap_err()
            .value,
        SessionErrorValue::AuthError(_)
    ));
    for name in ["bad/key?token=secret", "missing?token=secret"] {
        assert!(matches!(
            sess.on_play(&0., &1, &mut vec![UTF8String(name.into())])
                .await
                .unwrap_err()
                .value,
            SessionErrorValue::NoMediaDataReceived
        ));
    }
    for mut args in [
        vec![],
        vec![Null, Null],
        vec![UTF8String("key?token=secret".into()), Null],
        vec![UTF8String("key".into()), UTF8String("live".into())],
    ] {
        assert!(sess.on_publish(&0., &1, &mut args).await.is_err());
    }
    let key = StreamKey::new("live", "key").unwrap();
    for mut delete in [vec![Number(1.)], vec![]] {
        sess.on_publish(
            &0.,
            &1,
            &mut vec![UTF8String(String::new()), UTF8String("live".into())],
        )
        .await
        .unwrap();
        assert_eq!(sess.stream_name, "key");
        sess.process_messages(
            &mut RtmpMessageData::AmfData {
                raw_data: metadata("broadcast"),
            },
            &1,
            &200,
        )
        .await
        .unwrap();
        assert!(hub.get(&key).unwrap().ring.tracks.load().metadata.is_some());
        sess.on_amf0_command_message(
            &1,
            &UTF8String("deleteStream".into()),
            &Number(2.),
            &Null,
            &mut delete,
        )
        .await
        .unwrap();
        assert!(hub.get(&key).is_none());
    }
}

#[tokio::test]
async fn listener_shutdown_and_invalid_address() {
    assert_eq!(SessionType::Client.to_string(), "client");
    assert_eq!(SessionType::Server.to_string(), "server");
    let hub = Hub::new();
    let err = RtmpServer::new("invalid".into(), hub.clone(), 1, None, None)
        .run()
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(
        RtmpServer::new(addr.to_string(), hub.clone(), 1, None, None)
            .run()
            .await
            .is_err()
    );
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(RtmpServer::serve_listener(listener, hub, 1, None, None, rx));
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(&[3; 1537]).await.unwrap();
    let mut response = [0; 1];
    timeout(Duration::from_secs(3), client.read_exact(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response[0], 3);
    drop(client);
    drop(tx);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_on_status_publishes_metadata_and_releases_stream_on_reconnect() {
    use rtmp::session::client_session::{ClientSession, ClientSessionType};
    let (client, _peer) = sockets().await;
    let hub = Hub::new();
    let mut session = ClientSession::new(
        client,
        ClientSessionType::Pull,
        "localhost".into(),
        "live".into(),
        "cam".into(),
        hub.clone(),
        1,
    );
    session.set_timeout(Duration::from_secs(2));
    let status = |code: &str| IndexMap::from([("code".into(), UTF8String(code.into()))]);
    let argument = UTF8String("onStatus".into());
    assert!(session
        .on_amf0_command_message(&argument, &Null, &Null, &[])
        .await
        .is_err());
    session
        .on_amf0_command_message(&Null, &Null, &Null, &[])
        .await
        .unwrap();
    session
        .on_amf0_command_message(&UTF8String("_result".into()), &Number(99.), &Null, &[])
        .await
        .unwrap();
    session
        .on_status(&status("NetStream.Play.Start"))
        .await
        .unwrap();
    session
        .process_messages(
            &mut RtmpMessageData::AmfData {
                raw_data: metadata("relayed"),
            },
            &1,
        )
        .await
        .unwrap();
    let key = StreamKey::new("live", "cam").unwrap();
    assert!(hub.get(&key).unwrap().ring.tracks.load().metadata.is_some());
    let err = session
        .on_status(&status("NetConnection.Connect.ReconnectRequest"))
        .await
        .unwrap_err();
    assert!(matches!(err.value, SessionErrorValue::Finish));
    assert!(hub.get(&key).is_none());
    let publish = status("NetStream.Publish.Start");
    assert!(matches!(
        session.on_status(&publish).await.unwrap_err().value,
        SessionErrorValue::NoMediaDataReceived
    ));
    session.subscribe("live".into(), "bad/path".into());
    assert!(matches!(
        session.on_status(&publish).await.unwrap_err().value,
        SessionErrorValue::PublishRejected(_)
    ));
}

#[tokio::test]
async fn pull_relay_skips_local_streams_and_coalesces_concurrent_requests() {
    let hub = Hub::new();
    let local = StreamKey::new("live", "local").unwrap();
    let remote = StreamKey::new("live", "remote").unwrap();
    let _guard = hub.publish(local.clone(), "rtmp", 64, None).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    for key in [local, remote.clone(), remote] {
        tx.send(key).await.unwrap();
    }
    drop(tx);
    let mut relay = rtmp::relay::pull_client::PullClient::new(
        listener.local_addr().unwrap().to_string(),
        hub,
        rx,
    );
    relay.run().await.unwrap();
    let (mut socket, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut c0 = [0];
    timeout(Duration::from_secs(2), socket.read_exact(&mut c0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c0, [3]);
    assert!(timeout(Duration::from_millis(100), listener.accept())
        .await
        .is_err());
}
