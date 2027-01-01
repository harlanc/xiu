//! Window 3 end-to-end integration tests for `xmoq`:
//! - Dual-mode Ingest (`PUBLISH_NAMESPACE` reverse-subscribe & `PUBLISH` direct push) -> `Hub` -> Egress
//!   across H.264, H.265, AV1 + AAC, Opus and both Raw QUIC (`moqt-22`) & WebTransport (`h3`);
//! - `.msf` lossless stripping in `Hub` + `SUBSCRIBE_NAMESPACE` `<stream>.msf` live discovery & `NAMESPACE_DONE`;
//! - `?audio=aac` / `?audio=opus` on-demand shared audio transcoding bridge;
//! - Slow-consumer `GopRingBuffer` jump (`skipped > 0`) triggering `RESET_STREAM (TooFarBehind)` on stale GOP streams;
//! - `commonlib::auth::Auth` push & pull admission / rejection across URL query and MOQT `AUTHORIZATION_TOKEN`;
//! - `Hub::kick()` triggering `GOAWAY (0x10)` on the Control stream and clean session teardown.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use commonlib::auth::{Auth, AuthAlgorithm, AuthType};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, watch},
};
use url::Url;
use xiu_core::{
    hub::Hub,
    media::{
        AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec,
        VideoCodecConfig,
    },
    ring::TrackCatalog,
};
use xmoq::{
    config::MoqServerConfig,
    error::{MoqError, MoqtRequestErrorCode, MoqtStreamResetCode},
    loc::{pack_media_frame, LocAudioUnpacker, LocFrame, LocPtsNormalizer, LocVideoUnpacker},
    msf::{
        MsfCatalog, DEFAULT_AUDIO_TRACK_NAME, DEFAULT_CATALOG_TRACK_NAME, DEFAULT_VIDEO_TRACK_NAME,
    },
    server::MoqServer,
    tls::{build_quinn_client_config_for_fingerprints, ALPN_H3, ALPN_MOQT_22},
    transport::{
        MoqBiStream, MoqRecvStream, MoqSendStream, MoqTransportError, MoqTransportSession,
    },
    varint::Decoder,
    wire::{
        kvp::AuthToken,
        request::{
            PeerRole, Publish, PublishDone, PublishNamespace, RequestIdAllocator, RequestMessage,
            Subscribe, SubscribeNamespace, SubscribeOk, TrackStatus,
        },
        setup::{ControlMessage, GoAway, Setup},
        subgroup::{GroupFlags, GroupHeader, SubgroupObject, SubgroupReader, SubgroupWriter},
        MSG_SETUP,
    },
};

struct TestServerHandle {
    hub: Arc<Hub>,
    udp_addr: SocketAddr,
    http_addr: Option<SocketAddr>,
    fingerprint: [u8; 32],
    fingerprint_hex: String,
    shutdown_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl TestServerHandle {
    async fn start(ring_capacity: usize, auth: Option<Auth>, web_ui: bool) -> Self {
        let hub = Hub::new();
        let cfg = MoqServerConfig {
            enabled: true,
            bind: "127.0.0.1".to_owned(),
            port: 0,
            web_ui,
            initial_gops: 1,
            ring_capacity,
            tls_cert: None,
            tls_key: None,
        };
        let server = MoqServer::bind(cfg, Arc::clone(&hub), auth)
            .await
            .expect("bind MoqServer");
        let udp_addr = server.local_addr();
        let http_addr = server.http_local_addr();
        let fingerprint = *server.tls_identity().sha256_fingerprint();
        let fingerprint_hex = server.sha256_fingerprint_hex().to_owned();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let join = tokio::spawn(async move {
            let _ = server.serve_with_shutdown(shutdown_rx).await;
        });
        Self {
            hub,
            udp_addr,
            http_addr,
            fingerprint,
            fingerprint_hex,
            shutdown_tx,
            join,
        }
    }

    async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), self.join).await;
    }
}

struct TestMoqClient {
    _endpoint: quinn::Endpoint,
    session: MoqTransportSession,
    _local_ctrl: MoqSendStream,
    req_ids: RequestIdAllocator,
    goaway_rx: mpsc::UnboundedReceiver<GoAway>,
    subgroups_rx: mpsc::UnboundedReceiver<(GroupHeader, MoqRecvStream, Bytes)>,
}

impl TestMoqClient {
    async fn connect_raw_quic(
        addr: SocketAddr,
        fp: [u8; 32],
        url_str: &str,
        setup_path: Option<&str>,
        setup_token: Option<AuthToken>,
    ) -> Self {
        let endpoint =
            quinn::Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).unwrap();
        let cfg = build_quinn_client_config_for_fingerprints(vec![fp], &[ALPN_MOQT_22]).unwrap();
        let url = Url::parse(url_str).unwrap();
        let session =
            MoqTransportSession::connect_raw_quic_addr(&endpoint, cfg, addr, "localhost", &url)
                .await
                .expect("connect raw quic");
        Self::finish_setup(endpoint, session, setup_path, setup_token).await
    }

    async fn connect_webtransport(
        addr: SocketAddr,
        fp: [u8; 32],
        url_str: &str,
        setup_token: Option<AuthToken>,
    ) -> Self {
        let endpoint =
            quinn::Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).unwrap();
        let cfg = build_quinn_client_config_for_fingerprints(vec![fp], &[ALPN_H3]).unwrap();
        let url = Url::parse(url_str).unwrap();
        let session =
            MoqTransportSession::connect_webtransport_addr(&endpoint, cfg, addr, "localhost", &url)
                .await
                .expect("connect webtransport");
        Self::finish_setup(endpoint, session, None, setup_token).await
    }

    async fn finish_setup(
        endpoint: quinn::Endpoint,
        session: MoqTransportSession,
        setup_path: Option<&str>,
        setup_token: Option<AuthToken>,
    ) -> Self {
        let mut local_ctrl = session.open_uni().await.expect("open client ctrl");
        let mut setup = Setup::with_implementation("xmoq-test");
        setup.options.path = setup_path.map(str::to_owned);
        setup.options.authorization_token = setup_token;
        let mut sbuf = BytesMut::new();
        setup.encode(&mut sbuf).unwrap();
        local_ctrl.write_chunk(sbuf.freeze()).await.unwrap();

        let (setup_done_tx, setup_done_rx) = tokio::sync::oneshot::channel::<()>();
        let (goaway_tx, goaway_rx) = mpsc::unbounded_channel::<GoAway>();
        let (sub_tx, subgroups_rx) =
            mpsc::unbounded_channel::<(GroupHeader, MoqRecvStream, Bytes)>();

        let sess_bg = session.clone();
        let setup_slot = Arc::new(Mutex::new(Some(setup_done_tx)));
        tokio::spawn(async move {
            while let Ok(mut recv) = sess_bg.accept_uni().await {
                let slot = Arc::clone(&setup_slot);
                let g_tx = goaway_tx.clone();
                let s_tx = sub_tx.clone();
                tokio::spawn(async move {
                    let mut buf = BytesMut::new();
                    let first_type = loop {
                        if !buf.is_empty() {
                            if let Ok(v) = Decoder::new(&buf).read_varint() {
                                break v;
                            }
                        }
                        let Ok(Some(c)) = recv.read_chunk(4096).await else {
                            return;
                        };
                        buf.extend_from_slice(&c);
                    };

                    if first_type == MSG_SETUP {
                        loop {
                            match ControlMessage::decode_frame(&buf) {
                                Ok((ControlMessage::Setup(_), used)) => {
                                    buf.advance(used);
                                    if let Some(tx) = slot.lock().take() {
                                        let _ = tx.send(());
                                    }
                                    break;
                                }
                                Err(MoqError::UnexpectedEof) => {
                                    let Ok(Some(c)) = recv.read_chunk(4096).await else {
                                        return;
                                    };
                                    buf.extend_from_slice(&c);
                                }
                                _ => return,
                            }
                        }
                        loop {
                            while !buf.is_empty() {
                                match ControlMessage::decode_frame(&buf) {
                                    Ok((ControlMessage::GoAway(g), used)) => {
                                        buf.advance(used);
                                        let _ = g_tx.send(g);
                                    }
                                    Err(MoqError::UnexpectedEof) => break,
                                    _ => return,
                                }
                            }
                            let Ok(Some(c)) = recv.read_chunk(1024).await else {
                                return;
                            };
                            buf.extend_from_slice(&c);
                        }
                    } else if GroupFlags::from_stream_type(first_type).is_ok() {
                        loop {
                            match GroupHeader::decode(&buf) {
                                Ok((hdr, used)) => {
                                    buf.advance(used);
                                    let _ = s_tx.send((hdr, recv, buf.freeze()));
                                    return;
                                }
                                Err(MoqError::UnexpectedEof) => {
                                    let Ok(Some(c)) = recv.read_chunk(4096).await else {
                                        return;
                                    };
                                    buf.extend_from_slice(&c);
                                }
                                Err(_) => return,
                            }
                        }
                    }
                });
            }
        });

        tokio::time::timeout(Duration::from_secs(3), setup_done_rx)
            .await
            .expect("server SETUP timeout")
            .expect("server SETUP channel");

        Self {
            _endpoint: endpoint,
            session,
            _local_ctrl: local_ctrl,
            req_ids: RequestIdAllocator::new(PeerRole::Client),
            goaway_rx,
            subgroups_rx,
        }
    }

    fn next_req_id(&mut self) -> u64 {
        self.req_ids.next_id().unwrap()
    }

    /// Spawns per-Subgroup tasks that emit `(track_alias, group_id, object_payload)` incrementally
    /// as live objects arrive (without blocking on end-of-GOP `FIN`).
    fn spawn_live_object_reader(&mut self) -> mpsc::UnboundedReceiver<(u64, u64, Bytes)> {
        let (obj_tx, obj_rx) = mpsc::unbounded_channel();
        let mut sub_rx = std::mem::replace(&mut self.subgroups_rx, mpsc::unbounded_channel().1);
        tokio::spawn(async move {
            while let Some((hdr, mut recv, initial)) = sub_rx.recv().await {
                let tx = obj_tx.clone();
                tokio::spawn(async move {
                    let mut reader = SubgroupReader::new(hdr.flags);
                    let mut pending = initial;
                    loop {
                        while !pending.is_empty() {
                            match reader.decode_next(&pending) {
                                Ok(Some((obj, used))) => {
                                    pending = pending.slice(used..);
                                    if !obj.payload.is_empty() {
                                        let _ =
                                            tx.send((hdr.track_alias, hdr.group_id, obj.payload));
                                    }
                                }
                                _ => break,
                            }
                        }
                        let Ok(Some(chunk)) = recv.read_chunk(64 * 1024).await else {
                            break;
                        };
                        if pending.is_empty() {
                            pending = chunk;
                        } else {
                            let mut m = BytesMut::with_capacity(pending.len() + chunk.len());
                            m.extend_from_slice(&pending);
                            m.extend_from_slice(&chunk);
                            pending = m.freeze();
                        }
                    }
                });
            }
        });
        obj_rx
    }
}

async fn write_req(send: &mut MoqSendStream, msg: &RequestMessage) {
    let mut buf = BytesMut::new();
    msg.encode(&mut buf).unwrap();
    send.write_chunk(buf.freeze()).await.unwrap();
}

async fn read_req(recv: &mut MoqRecvStream, buf: &mut BytesMut) -> Option<RequestMessage> {
    loop {
        if !buf.is_empty() {
            match RequestMessage::decode_frame(buf) {
                Ok((m, used)) => {
                    buf.advance(used);
                    return Some(m);
                }
                Err(MoqError::UnexpectedEof) => {}
                Err(e) => panic!("unexpected wire decode error: {e}"),
            }
        }
        let chunk = recv.read_chunk(8192).await.ok()??;
        buf.extend_from_slice(&chunk);
    }
}

async fn send_subgroup_objects(
    session: &MoqTransportSession,
    alias: u64,
    group_id: u64,
    prio: u8,
    objects: &[Bytes],
) {
    let mut uni = session.open_uni().await.unwrap();
    let hdr = GroupHeader::live_gop(alias, group_id, prio);
    let mut buf = BytesMut::new();
    hdr.encode(&mut buf).unwrap();
    let mut w = SubgroupWriter::new(hdr.flags);
    for (idx, payload) in objects.iter().enumerate() {
        w.encode_object(
            &SubgroupObject::normal(idx as u64, payload.clone()),
            &mut buf,
        )
        .unwrap();
    }
    uni.write_chunk(buf.freeze()).await.unwrap();
    uni.finish().await.unwrap();
}

async fn drain_subgroup_objects(
    flags: GroupFlags,
    mut recv: MoqRecvStream,
    initial: Bytes,
) -> Result<Vec<Bytes>, MoqTransportError> {
    let mut reader = SubgroupReader::new(flags);
    let mut pending = initial;
    let mut out = Vec::new();
    loop {
        while !pending.is_empty() {
            match reader.decode_next(&pending) {
                Ok(Some((obj, used))) => {
                    pending = pending.slice(used..);
                    if !obj.payload.is_empty() {
                        out.push(obj.payload);
                    }
                }
                _ => break,
            }
        }
        let Some(chunk) = recv.read_chunk(64 * 1024).await? else {
            break;
        };
        if pending.is_empty() {
            pending = chunk;
        } else {
            let mut m = BytesMut::with_capacity(pending.len() + chunk.len());
            m.extend_from_slice(&pending);
            m.extend_from_slice(&chunk);
            pending = m.freeze();
        }
    }
    Ok(out)
}

fn h264_config() -> VideoCodecConfig {
    VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04,
            0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
        ]),
        pps: Bytes::from_static(&[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]),
        width: 64,
        height: 64,
    }
}

fn h265_config() -> VideoCodecConfig {
    VideoCodecConfig::H265 {
        vps: Bytes::from_static(&[
            0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00,
            0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3C, 0x95, 0x98, 0x09,
        ]),
        sps: Bytes::from_static(&[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x3C, 0xA0, 0x08, 0x08, 0x04, 0x16, 0x59, 0x59, 0xA4, 0x93,
        ]),
        pps: Bytes::from_static(&[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40]),
        width: 64,
        height: 64,
    }
}

fn av1_config() -> VideoCodecConfig {
    VideoCodecConfig::Av1 {
        seq_header_obu: Bytes::from_static(&[
            0x0A, 0x0A, 0x00, 0x00, 0x00, 0x04, 0x1F, 0xF8, 0x1F, 0xF8, 0x20, 0x40,
        ]),
        raw_av1c: Bytes::from_static(&[
            0x81, 0x00, 0x0C, 0x00, 0x0A, 0x0A, 0x00, 0x00, 0x00, 0x04, 0x1F, 0xF8, 0x1F, 0xF8,
            0x20, 0x40,
        ]),
        width: 64,
        height: 64,
    }
}

// ── 1. PUBLISH_NAMESPACE (.msf WebTransport) -> Hub -> SUBSCRIBE (Raw QUIC) ─
//       Covers H.264 + Opus, B-frame PTS reordering, 0-byte LOC end marker drop,
//       SUBSCRIBE_NAMESPACE discovery, `/certificate.sha256` CORS, and Hub::kick() GOAWAY!

#[tokio::test]
async fn publish_namespace_msf_wt_to_raw_quic_h264_opus_discovery_and_kick_goaway() {
    let srv = TestServerHandle::start(256, None, true).await;

    // 1. Verify GET & OPTIONS `/certificate.sha256` HTTP helper + CORS headers
    let http_addr = srv.http_addr.expect("http_addr enabled");
    {
        let mut tcp = TcpStream::connect(http_addr).await.unwrap();
        tcp.write_all(
            b"GET /certificate.sha256 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp = String::new();
        tcp.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"));
        assert!(resp
            .to_ascii_lowercase()
            .contains("access-control-allow-origin: *"));
        let body = resp.split_once("\r\n\r\n").unwrap().1.trim();
        assert_eq!(body, srv.fingerprint_hex);
    }

    // 2. Connect a watcher client via Raw QUIC and start `SUBSCRIBE_NAMESPACE` for `["live"]`
    let mut watcher = TestMoqClient::connect_raw_quic(
        srv.udp_addr,
        srv.fingerprint,
        &format!("moqt://localhost:{}", srv.udp_addr.port()),
        Some("/"),
        None,
    )
    .await;
    let mut watch_bi = watcher.session.open_bi().await.unwrap();
    let watch_req_id = watcher.next_req_id();
    write_req(
        &mut watch_bi.send,
        &RequestMessage::SubscribeNamespace(SubscribeNamespace {
            request_id: watch_req_id,
            namespace_prefix: vec!["live".to_owned()],
            authorization_token: None,
            hidden: false,
        }),
    )
    .await;
    let mut watch_buf = BytesMut::new();
    assert!(matches!(
        read_req(&mut watch_bi.recv, &mut watch_buf).await,
        Some(RequestMessage::RequestOk(_))
    ));

    // 3. Publisher connects via HTTP/3 WebTransport and sends `PUBLISH_NAMESPACE` `["live", "cam1.msf"]`
    let mut pub_cli = TestMoqClient::connect_webtransport(
        srv.udp_addr,
        srv.fingerprint,
        &format!("https://localhost:{}/", srv.udp_addr.port()),
        None,
    )
    .await;
    let mut pub_ns_bi = pub_cli.session.open_bi().await.unwrap();
    let pub_req_id = pub_cli.next_req_id();
    let wire_ns = vec!["live".to_owned(), "cam1.msf".to_owned()];
    write_req(
        &mut pub_ns_bi.send,
        &RequestMessage::PublishNamespace(PublishNamespace {
            request_id: pub_req_id,
            track_namespace: wire_ns.clone(),
            authorization_token: None,
        }),
    )
    .await;
    let mut pub_buf = BytesMut::new();
    assert!(matches!(
        read_req(&mut pub_ns_bi.recv, &mut pub_buf).await,
        Some(RequestMessage::RequestOk(_))
    ));

    // Verify `Hub` stripped `.msf` -> clean `StreamKey("live", "cam1")`, while `SUBSCRIBE_NAMESPACE`
    // announces `["cam1.msf"]`!
    assert!(srv
        .hub
        .get(&StreamKey::new("live", "cam1").unwrap())
        .is_some());
    match tokio::time::timeout(
        Duration::from_secs(2),
        read_req(&mut watch_bi.recv, &mut watch_buf),
    )
    .await
    .unwrap()
    {
        Some(RequestMessage::Namespace(ns)) => {
            assert_eq!(ns.suffix, vec!["cam1.msf".to_owned()]);
        }
        other => panic!("expected NAMESPACE announcement, got {other:?}"),
    }

    // Answer server's reverse SUBSCRIBEs (`"catalog"`, `"video"`, `"audio"`)
    let cat = TrackCatalog {
        version: 1,
        video: Some(Arc::new(h264_config())),
        audio: Some(Arc::new(AudioCodecConfig::Opus {
            sample_rate: 48_000,
            channels: 2,
        })),
        metadata: None,
    };
    let msf_json = MsfCatalog::from_track_catalog(&cat, Some(1_765_000_000_000))
        .to_json_bytes()
        .unwrap();

    let mut held_server_subs: Vec<MoqBiStream> = Vec::new();
    let mut v_alias = None;
    let mut a_alias = None;

    for _ in 0..3 {
        let mut bi = tokio::time::timeout(Duration::from_secs(2), pub_cli.session.accept_bi())
            .await
            .unwrap()
            .unwrap();
        let mut rbuf = BytesMut::new();
        let Some(RequestMessage::Subscribe(sub)) = read_req(&mut bi.recv, &mut rbuf).await else {
            panic!("expected server reverse SUBSCRIBE");
        };
        // Server MUST preserve exact wire_namespace `["live", "cam1.msf"]` and use odd RequestId!
        assert_eq!(sub.track_namespace, wire_ns);
        assert_eq!(sub.request_id % 2, 1);

        let alias = match sub.track_name.as_str() {
            DEFAULT_CATALOG_TRACK_NAME => 10u64,
            DEFAULT_VIDEO_TRACK_NAME => {
                v_alias = Some(11u64);
                11u64
            }
            DEFAULT_AUDIO_TRACK_NAME => {
                a_alias = Some(12u64);
                12u64
            }
            other => panic!("unexpected track {other}"),
        };
        write_req(
            &mut bi.send,
            &RequestMessage::SubscribeOk(SubscribeOk {
                track_alias: alias,
                ..SubscribeOk::default()
            }),
        )
        .await;
        if sub.track_name == DEFAULT_CATALOG_TRACK_NAME {
            send_subgroup_objects(
                &pub_cli.session,
                alias,
                0,
                0,
                std::slice::from_ref(&msf_json),
            )
            .await;
        }
        held_server_subs.push(bi);
    }

    // Push 1 video GOP with B-frame reordering + trailing 0-byte LOC duration marker (moq-mux quirk!) + 2 Opus frames
    let mut norm = LocPtsNormalizer::new();
    let mk_h264 = |pts: i64, kf: bool, nalu: &'static [u8]| MediaFrame {
        dts_us: pts,
        pts_us: pts,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: kf,
            units: Arc::from([Bytes::from_static(nalu)]),
            total_bytes: nalu.len(),
        },
    };
    let v_objs = vec![
        pack_media_frame(&mk_h264(0, true, &[0x65, 0x88, 0x84, 0x01]), &mut norm)
            .unwrap()
            .unwrap(),
        pack_media_frame(&mk_h264(90_000, false, &[0x41, 0x9A, 0x03]), &mut norm)
            .unwrap()
            .unwrap(),
        pack_media_frame(&mk_h264(30_000, false, &[0x41, 0x9A, 0x02]), &mut norm)
            .unwrap()
            .unwrap(),
        // 0-byte LOC group-end marker MUST be dropped by ingest and NOT enter GopRingBuffer!
        LocFrame::with_micros(120_000, Bytes::new())
            .unwrap()
            .encode()
            .unwrap(),
    ];
    send_subgroup_objects(&pub_cli.session, v_alias.unwrap(), 0, 128, &v_objs).await;

    let a_objs = vec![
        pack_media_frame(
            &MediaFrame {
                dts_us: 0,
                pts_us: 0,
                payload: FramePayload::Audio {
                    codec: AudioCodec::Opus,
                    data: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
                },
            },
            &mut norm,
        )
        .unwrap()
        .unwrap(),
        pack_media_frame(
            &MediaFrame {
                dts_us: 20_000,
                pts_us: 20_000,
                payload: FramePayload::Audio {
                    codec: AudioCodec::Opus,
                    data: Bytes::from_static(&[0xF8, 0x11, 0x22]),
                },
            },
            &mut norm,
        )
        .unwrap()
        .unwrap(),
    ];
    send_subgroup_objects(&pub_cli.session, a_alias.unwrap(), 0, 32, &a_objs).await;

    // Wait until all 5 real frames (3 video + 2 audio; NOT 6!) land in `GopRingBuffer`
    let stream_ref = srv
        .hub
        .get(&StreamKey::new("live", "cam1").unwrap())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while stream_ref
            .ring
            .in_frames
            .load(std::sync::atomic::Ordering::Relaxed)
            < 5
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        stream_ref
            .ring
            .in_frames
            .load(std::sync::atomic::Ordering::Relaxed),
        5,
        "0-byte LOC end marker must not be pushed to GopRingBuffer"
    );

    // 4. Subscriber connects over Raw QUIC (`moqt-22`) using clean namespace `["live", "cam1"]`
    //    and replays the cached GOP immediately!
    let mut sub_cli = TestMoqClient::connect_raw_quic(
        srv.udp_addr,
        srv.fingerprint,
        &format!("moqt://localhost:{}", srv.udp_addr.port()),
        Some("/live"),
        None,
    )
    .await;

    let mut sub_aliases = HashMap::new();
    let mut sub_streams = Vec::new();
    for tname in [
        DEFAULT_CATALOG_TRACK_NAME,
        DEFAULT_VIDEO_TRACK_NAME,
        DEFAULT_AUDIO_TRACK_NAME,
    ] {
        let mut bi = sub_cli.session.open_bi().await.unwrap();
        let rid = sub_cli.next_req_id();
        write_req(
            &mut bi.send,
            &RequestMessage::Subscribe(Subscribe::new(rid, vec!["cam1".to_owned()], tname)),
        )
        .await;
        let mut rbuf = BytesMut::new();
        let Some(RequestMessage::SubscribeOk(ok)) = read_req(&mut bi.recv, &mut rbuf).await else {
            panic!("expected SUBSCRIBE_OK for {tname}");
        };
        sub_aliases.insert(ok.track_alias, tname);
        sub_streams.push((tname, bi, rbuf));
    }

    // Collect catalog + video GOP (3 frames) + audio group (2 frames)
    let mut live_objs = sub_cli.spawn_live_object_reader();
    let mut got_catalog = false;
    let mut got_v_pts = Vec::new();
    let mut got_a_pts = Vec::new();
    let mut v_unp = LocVideoUnpacker::new(VideoCodec::H264, Some(4), Some(h264_config()));
    let mut a_unp = LocAudioUnpacker::new(AudioCodec::Opus);

    tokio::time::timeout(Duration::from_secs(3), async {
        while !got_catalog || got_v_pts.len() < 3 || got_a_pts.len() < 2 {
            let (track_alias, _group_id, raw) = live_objs.recv().await.unwrap();
            match *sub_aliases.get(&track_alias).unwrap() {
                DEFAULT_CATALOG_TRACK_NAME => {
                    let parsed = MsfCatalog::from_json_bytes(&raw).unwrap();
                    assert_eq!(parsed.tracks.len(), 2);
                    got_catalog = true;
                }
                DEFAULT_VIDEO_TRACK_NAME => {
                    if let Some(u) = v_unp.unpack(raw).unwrap() {
                        got_v_pts.push(u.frame.pts_us);
                    }
                }
                DEFAULT_AUDIO_TRACK_NAME => {
                    if let Some(f) = a_unp.unpack(raw).unwrap() {
                        got_a_pts.push(f.pts_us);
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("receive catalog + video + audio over Raw QUIC");

    // Verify B-frame PTS order was preserved intact across Ingest -> Hub -> Egress!
    assert_eq!(got_v_pts, vec![0, 90_000, 30_000]);
    assert_eq!(got_a_pts, vec![0, 20_000]);

    // 5. Kick stream via `Hub::kick` -> Publisher MUST receive `GOAWAY` on Control stream,
    //    Subscriber MUST receive `PUBLISH_DONE` on SUBSCRIBE streams, and Watcher MUST receive `NAMESPACE_DONE`!
    assert!(srv.hub.kick(&StreamKey::new("live", "cam1").unwrap()));

    let goaway = tokio::time::timeout(Duration::from_secs(2), pub_cli.goaway_rx.recv())
        .await
        .expect("GOAWAY timeout on kick")
        .expect("GOAWAY received");
    assert_eq!(goaway.timeout_ms, 0);

    for (tname, mut bi, mut rbuf) in sub_streams {
        let msg = tokio::time::timeout(Duration::from_secs(2), read_req(&mut bi.recv, &mut rbuf))
            .await
            .unwrap();
        assert!(
            matches!(msg, Some(RequestMessage::PublishDone(_))),
            "expected PUBLISH_DONE on {tname}, got {msg:?}"
        );
    }

    match tokio::time::timeout(
        Duration::from_secs(2),
        read_req(&mut watch_bi.recv, &mut watch_buf),
    )
    .await
    .unwrap()
    {
        Some(RequestMessage::NamespaceDone(done)) => {
            assert_eq!(done.suffix, vec!["cam1.msf".to_owned()]);
        }
        other => panic!("expected NAMESPACE_DONE after kick, got {other:?}"),
    }

    drop(held_server_subs);
    srv.stop().await;
}

// ── 2. Direct PUBLISH (0x1D) H.265 + AAC & AV1 + On-Demand Audio Transcode ──

#[tokio::test]
async fn direct_publish_h265_aac_and_av1_with_audio_transcode_query() {
    let srv = TestServerHandle::start(256, None, false).await;

    // Part A: Direct PUBLISH (`0x1D`) H.265 + AAC over Raw QUIC -> Subscribe over WebTransport (`?audio=opus` when audio-transcode enabled)
    let mut pub_h265 = TestMoqClient::connect_raw_quic(
        srv.udp_addr,
        srv.fingerprint,
        &format!("moqt://localhost:{}", srv.udp_addr.port()),
        Some("/live"),
        None,
    )
    .await;

    let cat_h265 = TrackCatalog {
        version: 1,
        video: Some(Arc::new(h265_config())),
        audio: Some(Arc::new(AudioCodecConfig::Aac {
            asc: Bytes::from_static(&[0x11, 0x90]),
            sample_rate: 48_000,
            channels: 2,
        })),
        metadata: None,
    };
    let msf_h265 = MsfCatalog::from_track_catalog(&cat_h265, None)
        .to_json_bytes()
        .unwrap();

    let mut direct_bis = Vec::new();
    for (tname, alias) in [("catalog", 0u64), ("video", 1u64), ("audio", 2u64)] {
        let mut bi = pub_h265.session.open_bi().await.unwrap();
        let rid = pub_h265.next_req_id();
        write_req(
            &mut bi.send,
            &RequestMessage::Publish(Publish::new(rid, vec!["hevc".to_owned()], tname, alias)),
        )
        .await;
        let mut rbuf = BytesMut::new();
        assert!(matches!(
            read_req(&mut bi.recv, &mut rbuf).await,
            Some(RequestMessage::PublishOk(_))
        ));
        direct_bis.push(bi);
    }

    send_subgroup_objects(&pub_h265.session, 0, 0, 0, &[msf_h265]).await;

    let mut norm = LocPtsNormalizer::new();
    let v_idr = pack_media_frame(
        &MediaFrame {
            dts_us: 0,
            pts_us: 0,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe: true,
                units: Arc::from([Bytes::from_static(&[0x26, 0x01, 0xAF, 0x99])]),
                total_bytes: 4,
            },
        },
        &mut norm,
    )
    .unwrap()
    .unwrap();
    let v_trail = pack_media_frame(
        &MediaFrame {
            dts_us: 40_000,
            pts_us: 40_000,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe: false,
                units: Arc::from([Bytes::from_static(&[0x02, 0x01, 0xD0, 0x88])]),
                total_bytes: 4,
            },
        },
        &mut norm,
    )
    .unwrap()
    .unwrap();
    send_subgroup_objects(&pub_h265.session, 1, 0, 128, &[v_idr, v_trail]).await;

    let a_aac = pack_media_frame(
        &MediaFrame {
            dts_us: 0,
            pts_us: 0,
            payload: FramePayload::Audio {
                codec: AudioCodec::Aac,
                data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            },
        },
        &mut norm,
    )
    .unwrap()
    .unwrap();
    send_subgroup_objects(&pub_h265.session, 2, 0, 32, &[a_aac]).await;

    // Subscribe over WebTransport (native zero-transcode H.265 + AAC)
    let mut sub_wt = TestMoqClient::connect_webtransport(
        srv.udp_addr,
        srv.fingerprint,
        &format!("https://localhost:{}/live/hevc.msf", srv.udp_addr.port()),
        None,
    )
    .await;

    let mut aliases = HashMap::new();
    let mut _held_subs = Vec::new();
    for tname in ["catalog", "video", "audio"] {
        let mut bi = sub_wt.session.open_bi().await.unwrap();
        let rid = sub_wt.next_req_id();
        write_req(
            &mut bi.send,
            &RequestMessage::Subscribe(Subscribe::new(rid, vec![], tname)),
        )
        .await;
        let mut rbuf = BytesMut::new();
        let Some(RequestMessage::SubscribeOk(ok)) = read_req(&mut bi.recv, &mut rbuf).await else {
            panic!("expected SUBSCRIBE_OK");
        };
        aliases.insert(ok.track_alias, tname);
        _held_subs.push(bi);
    }

    let mut wt_objs = sub_wt.spawn_live_object_reader();
    let mut got_h265_cat = false;
    let mut seen_h265 = 0usize;
    let mut seen_aac = 0usize;
    let mut h265_unp = LocVideoUnpacker::new(VideoCodec::H265, Some(4), Some(h265_config()));
    let mut aac_unp = LocAudioUnpacker::new(AudioCodec::Aac);

    tokio::time::timeout(Duration::from_secs(3), async {
        while !got_h265_cat || seen_h265 < 2 || seen_aac < 1 {
            let (track_alias, _group_id, raw) = wt_objs.recv().await.unwrap();
            match *aliases.get(&track_alias).unwrap() {
                "catalog" => {
                    let c = MsfCatalog::from_json_bytes(&raw).unwrap();
                    let rt = c.resolve_tracks().unwrap();
                    assert_eq!(rt.video.unwrap().codec, VideoCodec::H265);
                    assert_eq!(rt.audio.unwrap().codec, AudioCodec::Aac);
                    got_h265_cat = true;
                }
                "video" => {
                    seen_h265 += usize::from(h265_unp.unpack(raw).unwrap().is_some());
                }
                "audio" => {
                    seen_aac += usize::from(aac_unp.unpack(raw).unwrap().is_some());
                }
                _ => {}
            }
        }
    })
    .await
    .expect("H.265 + AAC direct PUBLISH -> WebTransport Egress");

    // Verify clean direct PUBLISH withdrawal via PUBLISH_DONE releases stream from Hub!
    for mut bi in direct_bis {
        write_req(
            &mut bi.send,
            &RequestMessage::PublishDone(PublishDone::track_ended(1, "done")),
        )
        .await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while srv
            .hub
            .get(&StreamKey::new("live", "hevc").unwrap())
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("direct PUBLISH stream released after PUBLISH_DONE");

    // Part B: AV1 + Opus in Hub -> Egress over WebTransport (and `?audio=aac` catalog upgrade check!)
    let av1_guard = srv
        .hub
        .publish(
            StreamKey::new("live", "av1stream").unwrap(),
            "webrtc",
            256,
            None,
        )
        .await
        .unwrap();
    av1_guard.stream.ring.set_video_config(av1_config());
    av1_guard
        .stream
        .ring
        .set_audio_config(AudioCodecConfig::Opus {
            sample_rate: 48_000,
            channels: 2,
        });
    let av1_kf_obu = Bytes::from_static(&[0x32, 0x03, 0x10, 0xAA, 0xBB]);
    av1_guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Video {
            codec: VideoCodec::Av1,
            is_keyframe: true,
            units: Arc::from([av1_kf_obu.clone()]),
            total_bytes: av1_kf_obu.len(),
        },
    }));

    let query_suffix = if cfg!(feature = "audio-transcode") {
        "?audio=aac"
    } else {
        ""
    };
    let mut sub_av1 = TestMoqClient::connect_webtransport(
        srv.udp_addr,
        srv.fingerprint,
        &format!(
            "https://localhost:{}/live/av1stream.msf{query_suffix}",
            srv.udp_addr.port()
        ),
        None,
    )
    .await;

    let mut cat_bi = sub_av1.session.open_bi().await.unwrap();
    let rid = sub_av1.next_req_id();
    write_req(
        &mut cat_bi.send,
        &RequestMessage::Subscribe(Subscribe::new(rid, vec![], "catalog")),
    )
    .await;
    let mut rbuf = BytesMut::new();
    assert!(matches!(
        read_req(&mut cat_bi.recv, &mut rbuf).await,
        Some(RequestMessage::SubscribeOk(_))
    ));

    let mut vid_bi = sub_av1.session.open_bi().await.unwrap();
    let rid_v = sub_av1.next_req_id();
    write_req(
        &mut vid_bi.send,
        &RequestMessage::Subscribe(Subscribe::new(rid_v, vec![], "video")),
    )
    .await;
    let mut vbuf = BytesMut::new();
    let Some(RequestMessage::SubscribeOk(v_ok)) = read_req(&mut vid_bi.recv, &mut vbuf).await
    else {
        panic!("expected video SUBSCRIBE_OK");
    };

    let mut av1_objs = sub_av1.spawn_live_object_reader();
    let mut got_av1_cat = false;
    let mut got_av1_frame = false;
    let mut av1_unp = LocVideoUnpacker::new(VideoCodec::Av1, None, Some(av1_config()));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !got_av1_cat || !got_av1_frame {
            let (track_alias, _group_id, raw) = av1_objs.recv().await.unwrap();
            if track_alias == v_ok.track_alias {
                let u = av1_unp.unpack(raw).unwrap().unwrap();
                assert!(u.frame.is_video_keyframe());
                got_av1_frame = true;
            } else {
                let c = MsfCatalog::from_json_bytes(&raw).unwrap();
                let rt = c.resolve_tracks().unwrap();
                assert_eq!(rt.video.unwrap().codec, VideoCodec::Av1);
                #[cfg(feature = "audio-transcode")]
                assert_eq!(rt.audio.unwrap().codec, AudioCodec::Aac);
                got_av1_cat = true;
            }
        }
    })
    .await
    .expect("AV1 + ?audio=aac catalog & keyframe egress");

    drop(av1_guard);
    srv.stop().await;
}

// ── 3. Slow Consumer GOP Skip -> Immediate Old Video SendStream Reset ────────

#[tokio::test]
async fn slow_consumer_ring_skip_resets_unfinished_old_video_gop_stream() {
    // Small 16-slot ring buffer so bursting 28 frames triggers `ReadBatch::Frames { skipped > 0 }`.
    let srv = TestServerHandle::start(16, None, false).await;

    let guard = srv
        .hub
        .publish(StreamKey::new("live", "lagtest").unwrap(), "rtmp", 16, None)
        .await
        .unwrap();
    guard.stream.ring.set_video_config(h264_config());

    let push_v = |pts_us: i64, is_kf: bool| {
        let nalu: &[u8] = if is_kf {
            &[0x65, 0x88, 0x84, 0x01]
        } else {
            &[0x41, 0x9A, 0x22]
        };
        guard.stream.ring.push(Arc::new(MediaFrame {
            dts_us: pts_us,
            pts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H264,
                is_keyframe: is_kf,
                units: Arc::from([Bytes::from_static(nalu)]),
                total_bytes: nalu.len(),
            },
        }));
    };

    // Push start of GOP #0 (1 keyframe + 1 P-frame -> GOP #0 Subgroup stream stays OPEN without FIN!)
    push_v(0, true);
    push_v(33_333, false);

    let mut sub_cli = TestMoqClient::connect_webtransport(
        srv.udp_addr,
        srv.fingerprint,
        &format!("https://localhost:{}/live/lagtest", srv.udp_addr.port()),
        None,
    )
    .await;
    let mut v_bi = sub_cli.session.open_bi().await.unwrap();
    let rid = sub_cli.next_req_id();
    write_req(
        &mut v_bi.send,
        &RequestMessage::Subscribe(Subscribe::new(rid, vec![], "video")),
    )
    .await;
    let mut rbuf = BytesMut::new();
    assert!(matches!(
        read_req(&mut v_bi.recv, &mut rbuf).await,
        Some(RequestMessage::SubscribeOk(_))
    ));

    // Receive GOP #0's Subgroup header (`group_id == 0`), keeping `gop0_recv` open!
    let (gop0_hdr, mut gop0_recv, _gop0_init) =
        tokio::time::timeout(Duration::from_secs(2), sub_cli.subgroups_rx.recv())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(gop0_hdr.group_id, 0);

    // Burst 28 frames across GOP #1 and GOP #2, overflowing the 16-slot ring buffer!
    for i in 2..30i64 {
        let is_kf = i == 10 || i == 22;
        push_v(i * 33_333, is_kf);
    }

    // 1) Old unfinished GOP #0 stream MUST be abruptly reset with `TooFarBehind` (`0x05`)!
    let gop0_end = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match gop0_recv.read_chunk(4096).await {
                Ok(Some(_)) => continue,
                Ok(None) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    })
    .await
    .expect("gop0 reset timeout");

    let reset_err =
        gop0_end.expect_err("expected old unfinished GOP stream to be RESET, not FINed");
    assert_eq!(
        reset_err.stream_reset_code(),
        Some(MoqtStreamResetCode::TooFarBehind.as_u32())
    );

    // 2) Subscriber immediately receives the latest GOP (`group_id >= 1`) starting cleanly with an IDR keyframe!
    let (fresh_hdr, fresh_recv, fresh_init) =
        tokio::time::timeout(Duration::from_secs(2), sub_cli.subgroups_rx.recv())
            .await
            .unwrap()
            .unwrap();
    assert!(fresh_hdr.group_id >= 1);

    // Push next GOP keyframe so `fresh_recv` finishes cleanly for verification
    push_v(30 * 33_333, true);
    let objs = tokio::time::timeout(
        Duration::from_secs(2),
        drain_subgroup_objects(fresh_hdr.flags, fresh_recv, fresh_init),
    )
    .await
    .unwrap()
    .unwrap();
    let mut unp = LocVideoUnpacker::new(VideoCodec::H264, Some(4), Some(h264_config()));
    let first_frame = unp.unpack(objs[0].clone()).unwrap().unwrap().frame;
    assert!(first_frame.is_video_keyframe());

    drop(guard);
    srv.stop().await;
}

// ── 4. Auth Push & Pull Admission / Rejection ────────────────────────────────

#[tokio::test]
async fn auth_enforces_push_and_pull_across_url_query_and_moqt_tokens() {
    let auth = Auth::new(
        "k".to_owned(),
        "pull_secret".to_owned(),
        Some("push_secret".to_owned()),
        AuthAlgorithm::Simple,
        AuthType::Both,
    );
    let srv = TestServerHandle::start(128, Some(auth), false).await;

    // 1. Unauthenticated PUBLISH_NAMESPACE must be rejected with `REQUEST_ERROR (Unauthorized)`
    let mut bad_pub = TestMoqClient::connect_webtransport(
        srv.udp_addr,
        srv.fingerprint,
        &format!("https://localhost:{}/", srv.udp_addr.port()),
        None,
    )
    .await;
    let mut bad_bi = bad_pub.session.open_bi().await.unwrap();
    let rid = bad_pub.next_req_id();
    write_req(
        &mut bad_bi.send,
        &RequestMessage::PublishNamespace(PublishNamespace {
            request_id: rid,
            track_namespace: vec!["live".to_owned(), "sec.msf".to_owned()],
            authorization_token: Some(AuthToken::out_of_band(Bytes::from_static(b"wrong"))),
        }),
    )
    .await;
    let mut rbuf = BytesMut::new();
    match read_req(&mut bad_bi.recv, &mut rbuf).await {
        Some(RequestMessage::RequestError(e)) => {
            assert_eq!(e.error_code, MoqtRequestErrorCode::Unauthorized.as_u64());
        }
        other => panic!("expected Unauthorized RequestError, got {other:?}"),
    }

    // 2. Authenticated PUBLISH_NAMESPACE via MOQT `AUTHORIZATION_TOKEN` succeeds!
    let mut ok_bi = bad_pub.session.open_bi().await.unwrap();
    let rid2 = bad_pub.next_req_id();
    write_req(
        &mut ok_bi.send,
        &RequestMessage::PublishNamespace(PublishNamespace {
            request_id: rid2,
            track_namespace: vec!["live".to_owned(), "sec.msf".to_owned()],
            authorization_token: Some(AuthToken::out_of_band(Bytes::from_static(b"push_secret"))),
        }),
    )
    .await;
    let mut ok_buf = BytesMut::new();
    assert!(matches!(
        read_req(&mut ok_bi.recv, &mut ok_buf).await,
        Some(RequestMessage::RequestOk(_))
    ));
    let stream = srv
        .hub
        .get(&StreamKey::new("live", "sec").unwrap())
        .unwrap();
    stream.ring.set_video_config(h264_config());

    // 3. Unauthenticated SUBSCRIBE over Raw QUIC is rejected with `Unauthorized`
    let mut sub_raw = TestMoqClient::connect_raw_quic(
        srv.udp_addr,
        srv.fingerprint,
        &format!("moqt://localhost:{}", srv.udp_addr.port()),
        Some("/live"),
        None,
    )
    .await;
    let mut s_bad_bi = sub_raw.session.open_bi().await.unwrap();
    let s_rid = sub_raw.next_req_id();
    write_req(
        &mut s_bad_bi.send,
        &RequestMessage::Subscribe(Subscribe::new(s_rid, vec!["sec.msf".to_owned()], "catalog")),
    )
    .await;
    let mut s_buf = BytesMut::new();
    match read_req(&mut s_bad_bi.recv, &mut s_buf).await {
        Some(RequestMessage::RequestError(e)) => {
            assert_eq!(e.error_code, MoqtRequestErrorCode::Unauthorized.as_u64());
        }
        other => panic!("expected Unauthorized on pull, got {other:?}"),
    }

    // 4. Authenticated SUBSCRIBE via URL query `?token=pull_secret` succeeds!
    let mut sub_ok = TestMoqClient::connect_webtransport(
        srv.udp_addr,
        srv.fingerprint,
        &format!(
            "https://localhost:{}/live/sec.msf?token=pull_secret",
            srv.udp_addr.port()
        ),
        None,
    )
    .await;
    let mut s_ok_bi = sub_ok.session.open_bi().await.unwrap();
    let s_rid2 = sub_ok.next_req_id();
    write_req(
        &mut s_ok_bi.send,
        &RequestMessage::Subscribe(Subscribe::new(s_rid2, vec![], "catalog")),
    )
    .await;
    let mut s_ok_buf = BytesMut::new();
    assert!(matches!(
        read_req(&mut s_ok_bi.recv, &mut s_ok_buf).await,
        Some(RequestMessage::SubscribeOk(_))
    ));

    srv.stop().await;
}

// ── 5. Dynamic Catalog Group Update (`TracksUpdated`) & `TRACK_STATUS` ───────

#[tokio::test]
async fn dynamic_catalog_tracks_updated_reemission_and_track_status() {
    let srv = TestServerHandle::start(128, None, false).await;
    let key = StreamKey::new("live", "dyn").unwrap();
    let guard = srv
        .hub
        .publish(key.clone(), "rtmp", 128, None)
        .await
        .unwrap();
    // Initially configure ONLY video
    guard.stream.ring.set_video_config(h264_config());

    let mut sub_cli = TestMoqClient::connect_raw_quic(
        srv.udp_addr,
        srv.fingerprint,
        &format!("moqt://localhost:{}", srv.udp_addr.port()),
        Some("/live"),
        None,
    )
    .await;

    // 1. `TRACK_STATUS` for `"video"` -> `RequestOk`; for `"audio"` (not yet configured) -> `DoesNotExist`
    {
        let mut ts_v = sub_cli.session.open_bi().await.unwrap();
        let rid = sub_cli.next_req_id();
        write_req(
            &mut ts_v.send,
            &RequestMessage::TrackStatus(TrackStatus {
                request_id: rid,
                track_namespace: vec!["dyn.msf".to_owned()],
                track_name: "video".to_owned(),
                include_properties: true,
                authorization_token: None,
            }),
        )
        .await;
        let mut rbuf = BytesMut::new();
        assert!(matches!(
            read_req(&mut ts_v.recv, &mut rbuf).await,
            Some(RequestMessage::RequestOk(_))
        ));

        let mut ts_a = sub_cli.session.open_bi().await.unwrap();
        let rid_a = sub_cli.next_req_id();
        write_req(
            &mut ts_a.send,
            &RequestMessage::TrackStatus(TrackStatus {
                request_id: rid_a,
                track_namespace: vec!["dyn.msf".to_owned()],
                track_name: "audio".to_owned(),
                include_properties: false,
                authorization_token: None,
            }),
        )
        .await;
        let mut abuf = BytesMut::new();
        match read_req(&mut ts_a.recv, &mut abuf).await {
            Some(RequestMessage::RequestError(e)) => {
                assert_eq!(e.error_code, MoqtRequestErrorCode::DoesNotExist.as_u64());
            }
            other => panic!("expected DoesNotExist for missing audio track, got {other:?}"),
        }
    }

    // 2. Subscribe to `"catalog"`: Group 0 has 1 track (`video`), then adding Opus dynamically
    //    emits Group 1 with 2 tracks (`video` + `audio`)!
    let mut live_objs = sub_cli.spawn_live_object_reader();
    let mut cat_bi = sub_cli.session.open_bi().await.unwrap();
    let rid_c = sub_cli.next_req_id();
    write_req(
        &mut cat_bi.send,
        &RequestMessage::Subscribe(Subscribe::new(rid_c, vec!["dyn.msf".to_owned()], "catalog")),
    )
    .await;
    let mut cbuf = BytesMut::new();
    let Some(RequestMessage::SubscribeOk(cat_ok)) = read_req(&mut cat_bi.recv, &mut cbuf).await
    else {
        panic!("expected catalog SUBSCRIBE_OK");
    };

    let (alias0, grp0, raw0) = tokio::time::timeout(Duration::from_secs(2), live_objs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((alias0, grp0), (cat_ok.track_alias, 0));
    let msf0 = MsfCatalog::from_json_bytes(&raw0).unwrap();
    assert_eq!(msf0.tracks.len(), 1);

    // Dynamically add Opus audio config -> triggers `TracksUpdated` -> Group 1 MSF catalog!
    guard.stream.ring.set_audio_config(AudioCodecConfig::Opus {
        sample_rate: 48_000,
        channels: 2,
    });

    let (alias1, grp1, raw1) = tokio::time::timeout(Duration::from_secs(2), live_objs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((alias1, grp1), (cat_ok.track_alias, 1));
    let msf1 = MsfCatalog::from_json_bytes(&raw1).unwrap();
    assert_eq!(msf1.tracks.len(), 2);

    drop(guard);
    srv.stop().await;
}

#[tokio::test]
async fn web_ui_http_routes_serve_fingerprint_player_publisher_and_reject_traversal() {
    let srv = TestServerHandle::start(256, None, true).await;
    let http_addr = srv
        .http_addr
        .expect("HTTP helper must bind when web_ui=true");
    let quic_port = srv.udp_addr.port();

    async fn raw_get(addr: SocketAddr, path: &str) -> (u16, String, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let txt = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = txt.split_once("\r\n\r\n").unwrap();
        let code = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (code, head.to_ascii_lowercase(), body.to_owned())
    }

    // 1. GET /certificate.sha256
    let (st_fp, hdr_fp, body_fp) = raw_get(http_addr, "/certificate.sha256").await;
    assert_eq!(st_fp, 200);
    assert!(hdr_fp.contains("access-control-allow-origin: *"));
    assert_eq!(body_fp.trim(), srv.fingerprint_hex);

    // 2. GET /live/demo.msf -> Player HTML (strips .msf in normalized STREAM constant)
    let (st_play, hdr_play, body_play) = raw_get(http_addr, "/live/demo.msf").await;
    assert_eq!(st_play, 200);
    assert!(hdr_play.contains("text/html"));
    assert!(body_play.contains("xiu MoQ Player"));
    assert!(body_play.contains("const STREAM = \"demo\";"));
    assert!(body_play.contains(&format!("const QUIC_PORT = {quic_port};")));

    // 3. GET /live/demo/publish -> Publisher HTML
    let (st_pub, hdr_pub, body_pub) = raw_get(http_addr, "/live/demo/publish").await;
    assert_eq!(st_pub, 200);
    assert!(hdr_pub.contains("text/html"));
    assert!(body_pub.contains("xiu MoQ Publisher"));
    assert!(body_pub.contains("encodePublishNamespace"));

    // 4. Invalid StreamKey traversal (%2e%2e) -> 400 Bad Request
    let (st_bad, _, _) = raw_get(http_addr, "/live/%2e%2e").await;
    assert_eq!(st_bad, 400);

    srv.stop().await;
}

#[path = "session_e2e/lifecycle.rs"]
mod lifecycle;
