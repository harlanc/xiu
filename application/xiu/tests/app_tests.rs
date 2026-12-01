use bytes::{Bytes, BytesMut};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use xiu::api::redact_endpoint;
use xiu::config::{self, Config};
use xiu::service::Service;
use xiu_codec::aac::{aac_lc_audio_specific_config, adts_frame};
use xiu_core::media::{
    AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::DEFAULT_RING_CAPACITY;
use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME};
use xmpegts::demux::TsDemuxer;
use xmpegts::ts::TsMuxer;
use xsrt::conn::SrtConnection;
use xsrt::crypto::KeySize;

async fn http_request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let payload = body.unwrap_or("");
    let auth_hdr = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let content_hdr = if body.is_some() {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        )
    } else {
        String::new()
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_hdr}{content_hdr}Connection: close\r\n\r\n{payload}"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, resp_body.to_owned())
}

#[test]
fn v2_toml_config_defaults_and_rejects_legacy_v1_fields() {
    let cfg: Config = toml::from_str(
        r#"
        [rtmp]
        port = 19350

        [hls]
        port = 18081

        [api]
        token = "s3cr3t"
        "#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert!(cfg.rtmp.as_ref().unwrap().enabled);
    assert_eq!(
        cfg.api.as_ref().unwrap().socket_addr().to_string(),
        "127.0.0.1:8000"
    );

    // Legacy v1 sections/fields must be rejected cleanly (ADR-03: no legacy shims)
    assert!(toml::from_str::<Config>("[httpapi]\nport = 8000\n").is_err());
    assert!(toml::from_str::<Config>("[rtsp]\nport = 5544\nrelay_enabled = true\n").is_err());
    assert!(toml::from_str::<Config>("[hls]\nport = 8081\nneed_record = true\n").is_err());
}

#[test]
fn endpoint_redaction_strips_credentials_and_query_tokens() {
    assert_eq!(
        redact_endpoint("rtsp://admin:supersecret@10.0.0.5:554/live/cam?token=xyz"),
        "rtsp://***@10.0.0.5:554/live/cam?<redacted>"
    );
    assert_eq!(
        redact_endpoint("user:pass@127.0.0.1:8554"),
        "***@127.0.0.1:8554"
    );
    assert_eq!(redact_endpoint("127.0.0.1:8554"), "127.0.0.1:8554");
}

#[tokio::test]
async fn service_fail_fast_prebind_and_nonblocking_api_metrics_and_kick() {
    // 1. Fail-fast when configured port is already occupied
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_port = occupied.local_addr().unwrap().port();
    let bad_cfg: Config = toml::from_str(&format!(
        "[rtmp]\nbind = \"127.0.0.1\"\nport = {occupied_port}\n"
    ))
    .unwrap();
    let mut bad_service = Service::new(bad_cfg);
    assert!(
        bad_service.run().await.is_err(),
        "Service::run must fail fast synchronously when port is already bound"
    );
    drop(occupied);

    // 2. Start service with API enabled on loopback + bearer token
    let probe_rtsp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rtsp_port = probe_rtsp.local_addr().unwrap().port();
    drop(probe_rtsp);
    let probe_api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_port = probe_api.local_addr().unwrap().port();
    drop(probe_api);

    let token = "window5-secret-token";
    let cfg: Config = toml::from_str(&format!(
        r#"
        [rtsp]
        bind = "127.0.0.1"
        port = {rtsp_port}

        [api]
        port = {api_port}
        token = "{token}"
        "#
    ))
    .unwrap();

    // Test direct API router + Hub snapshot/kick/metrics/relays
    let hub = xiu_core::hub::Hub::new();
    let rtsp_pulls =
        xrtsp::relay::pull_client_manager::RtspPullClientManager::new(Arc::clone(&hub));
    let api_listener = TcpListener::bind(("127.0.0.1", api_port)).await.unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let api_state = xiu::api::ApiState {
        hub: Arc::clone(&hub),
        rtsp_pulls: Arc::clone(&rtsp_pulls),
        token: Some(Arc::from(token)),
    };
    let api_task = tokio::spawn(async move {
        let _ = xiu::api::serve_listener(api_listener, api_state, shutdown_rx).await;
    });

    // Unauthenticated & wrong-token requests must return 401
    let (st_no_tok, _) = http_request(api_port, "GET", "/api/streams", None, None).await;
    assert_eq!(st_no_tok, 401);
    let (st_bad_tok, _) = http_request(api_port, "GET", "/api/streams", Some("wrong"), None).await;
    assert_eq!(st_bad_tok, 401);

    // Publish a stream into Hub and verify snapshot + metrics + kick
    let key = StreamKey::new("live", "cam01").unwrap();
    let guard = hub
        .publish(
            key.clone(),
            "rtsp",
            DEFAULT_RING_CAPACITY,
            Some("127.0.0.1:554"),
        )
        .await
        .unwrap();
    guard.stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(&[0x67, 0x42, 0x00, 0x1f]),
        pps: Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]),
        width: 1920,
        height: 1080,
    });
    guard.stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });
    guard.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            units: Arc::from([Bytes::from_static(&[0x65, 1, 2, 3, 4])]),
            total_bytes: 5,
        },
    }));

    let (st_one, body_one) = http_request(
        api_port,
        "GET",
        "/api/streams/live/cam01",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_one, 200);
    let snap_json: serde_json::Value = serde_json::from_str(&body_one).unwrap();
    assert_eq!(snap_json["video"]["codec"], "h264");
    assert_eq!(snap_json["video"]["width"], 1920);
    assert_eq!(snap_json["in_bytes"], 5);

    let (st_metrics, prom_text) =
        http_request(api_port, "GET", "/metrics", Some(token), None).await;
    assert_eq!(st_metrics, 200);
    assert!(prom_text.contains("xiu_active_streams 1"));
    assert!(prom_text
        .contains("xiu_stream_in_bytes_total{app=\"live\",stream=\"cam01\",protocol=\"rtsp\"} 5"));

    // Kick stream via DELETE /api/streams/live/cam01
    let (st_kick, _) = http_request(
        api_port,
        "DELETE",
        "/api/streams/live/cam01",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_kick, 200);
    assert!(guard.stream.is_kicked());
    let (st_after, _) = http_request(
        api_port,
        "GET",
        "/api/streams/live/cam01",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_after, 404);
    drop(guard);

    // Relay management + credential redaction
    let relay_payload = serde_json::json!({
        "id": "pull-1",
        "app": "live",
        "stream": "pulled",
        "server_address": "user:secret@127.0.0.1:65530?tok=123"
    })
    .to_string();
    let (st_create, _) = http_request(
        api_port,
        "POST",
        "/api/relays/rtsp-pull",
        Some(token),
        Some(&relay_payload),
    )
    .await;
    assert_eq!(st_create, 201);

    let (st_list_relays, relays_body) =
        http_request(api_port, "GET", "/api/relays/rtsp-pull", Some(token), None).await;
    assert_eq!(st_list_relays, 200);
    assert!(!relays_body.contains("secret"));
    assert!(!relays_body.contains("123"));
    assert!(relays_body.contains("***@127.0.0.1:65530?<redacted>"));

    let (st_del_relay, _) = http_request(
        api_port,
        "DELETE",
        "/api/relays/rtsp-pull/pull-1",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_del_relay, 200);

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), api_task).await;

    // Also verify full Service lifecycle start + graceful shutdown
    let mut svc = Service::new(cfg);
    svc.run().await.unwrap();
    svc.shutdown().await;
}

#[test]
fn srt_config_validation_passphrase_bounds_and_port_conflicts() {
    // Example config file must parse and validate cleanly with [srt] enabled on 9000
    let example_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/config/examples/config.toml"
    );
    let example_cfg = config::load(example_path).expect("example config.toml must be valid");
    let srt_ex = example_cfg.srt.as_ref().expect("[srt] present in example");
    assert!(srt_ex.enabled);
    assert_eq!(srt_ex.port, 9000);
    assert_eq!(srt_ex.latency_ms, 120);
    assert_eq!(srt_ex.initial_gops, 1);
    assert_eq!(srt_ex.ring_capacity, 2048);

    // Valid passphrase boundary lengths: 10 and 79 bytes
    for valid_pass in ["0123456789".to_owned(), "k".repeat(79)] {
        let cfg: Config = toml::from_str(&format!(
            "[srt]\nport = 9000\npassphrase = \"{valid_pass}\"\npbkeylen = 32\n"
        ))
        .unwrap();
        cfg.validate().expect("10..=79 passphrase must pass");
    }

    // Invalid passphrase lengths (< 10 or > 79) must fail validation
    for bad_pass in ["123456789".to_owned(), "k".repeat(80), String::new()] {
        let cfg: Config = toml::from_str(&format!(
            "[srt]\nport = 9000\npassphrase = \"{bad_pass}\"\n"
        ))
        .unwrap();
        assert!(
            cfg.validate().is_err(),
            "passphrase length {} must be rejected",
            bad_pass.len()
        );
    }

    // Invalid pbkeylen must be rejected at TOML parse time
    assert!(toml::from_str::<Config>("[srt]\nport = 9000\npbkeylen = 128\n").is_err());

    // Port conflicts across enabled listeners (including SRT vs TCP listeners and wildcard IP overlap)
    let conflict_srt_webrtc: Config =
        toml::from_str("[webrtc]\nport = 9000\n[srt]\nport = 9000\n").unwrap();
    assert!(conflict_srt_webrtc.validate().is_err());

    let conflict_loopback_vs_wildcard: Config = toml::from_str(
        "[api]\nbind = \"127.0.0.1\"\nport = 9000\n[srt]\nbind = \"0.0.0.0\"\nport = 9000\n",
    )
    .unwrap();
    assert!(conflict_loopback_vs_wildcard.validate().is_err());

    // Disabled listener on same port must NOT trigger port conflict
    let disabled_no_conflict: Config =
        toml::from_str("[webrtc]\nport = 9000\n[srt]\nenabled = false\nport = 9000\n").unwrap();
    disabled_no_conflict.validate().unwrap();
}

#[tokio::test]
async fn srt_service_udp_prebind_fail_fast_and_encrypted_publish_play_kick() {
    // 1. Fail-fast when SRT UDP port is already occupied
    let occupied_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let occupied_port = occupied_udp.local_addr().unwrap().port();
    let bad_cfg: Config = toml::from_str(&format!(
        "[srt]\nbind = \"127.0.0.1\"\nport = {occupied_port}\n"
    ))
    .unwrap();
    let mut bad_svc = Service::new(bad_cfg);
    assert!(
        bad_svc.run().await.is_err(),
        "Service::run must fail fast synchronously when SRT UDP port is already bound"
    );
    drop(occupied_udp);

    // 2. Reserve distinct loopback ports for SRT (UDP) and API (TCP)
    let probe_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let srt_port = probe_udp.local_addr().unwrap().port();
    let probe_api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut api_port = probe_api.local_addr().unwrap().port();
    let _extra_tcp = if api_port == srt_port {
        let extra = TcpListener::bind("127.0.0.1:0").await.unwrap();
        api_port = extra.local_addr().unwrap().port();
        Some(extra)
    } else {
        None
    };
    drop(probe_udp);
    drop(probe_api);
    drop(_extra_tcp);

    let token = "window4-srt-token";
    let secret = "xiu-window4-aes-secret";
    let cfg: Config = toml::from_str(&format!(
        r#"
        [srt]
        bind = "127.0.0.1"
        port = {srt_port}
        latency_ms = 40
        passphrase = "{secret}"
        pbkeylen = 16

        [api]
        bind = "127.0.0.1"
        port = {api_port}
        token = "{token}"
        "#
    ))
    .unwrap();

    let mut svc = Service::new(cfg);
    svc.run().await.expect("Service with SRT + API must start");

    let srt_addr = format!("127.0.0.1:{srt_port}").parse().unwrap();

    // Wrong passphrase caller must be rejected cleanly
    let wrong_res = SrtConnection::connect(
        srt_addr,
        40,
        Some("#!::r=live/srt_cam,m=publish".to_owned()),
        Some(("wrong-passphrase-1234".to_owned(), KeySize::Aes128)),
    )
    .await;
    assert!(wrong_res.is_err(), "mismatched passphrase must be rejected");

    // Connect encrypted SRT publisher
    let mut pub_conn = SrtConnection::connect(
        srt_addr,
        40,
        Some("#!::r=live/srt_cam,m=publish".to_owned()),
        Some((secret.to_owned(), KeySize::Aes128)),
    )
    .await
    .expect("encrypted SRT publisher handshake");

    // Mux valid 64x64 H.264 SPS/PPS/IDR + 48kHz Stereo AAC ADTS into MPEG-TS
    let sps: &[u8] = &[
        0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
        0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
    ];
    let pps: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
    let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();

    let mut muxer = TsMuxer::new();
    let v_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_H264, BytesMut::new())
        .unwrap();
    let a_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
        .unwrap();

    for i in 0..4 {
        let pts_90k = 90_000 + i * 3_600;
        let mut v_buf = BytesMut::new();
        if i == 0 {
            v_buf.extend_from_slice(&[0, 0, 0, 1]);
            v_buf.extend_from_slice(sps);
            v_buf.extend_from_slice(&[0, 0, 0, 1]);
            v_buf.extend_from_slice(pps);
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0x21]);
        } else {
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, i as u8, 0x11]);
        }
        let flags = if i == 0 { MPEG_FLAG_IDR_FRAME } else { 0 };
        muxer.write(v_pid, pts_90k, pts_90k, flags, v_buf).unwrap();
        let adts = adts_frame(&asc, &[0x21, 0x10, 0x04, 0x60, i as u8, 0x1C]).unwrap();
        muxer.write(a_pid, pts_90k, pts_90k, 0, adts).unwrap();

        let ts_bytes = muxer.get_data();
        let mut off = 0usize;
        while off < ts_bytes.len() {
            let end = (off + pub_conn.max_ts_payload_size).min(ts_bytes.len());
            pub_conn
                .send_data(
                    pub_conn.elapsed_us(),
                    Bytes::copy_from_slice(&ts_bytes[off..end]),
                )
                .await
                .unwrap();
            off = end;
        }
    }

    // Connect encrypted SRT player and verify GOP-cached MPEG-TS playback
    let mut play_conn = SrtConnection::connect(
        srt_addr,
        40,
        Some("play:live/srt_cam".to_owned()),
        Some((secret.to_owned(), KeySize::Aes128)),
    )
    .await
    .expect("encrypted SRT player handshake");

    // Push one more frame so player flushes staged TS packets immediately
    let pts_next = 90_000 + 4 * 3_600;
    let mut v_tail = BytesMut::from(&[0, 0, 0, 1, 0x41, 0x9A, 4, 0x22][..]);
    v_tail.extend_from_slice(&[0x33; 1400]);
    muxer.write(v_pid, pts_next, pts_next, 0, v_tail).unwrap();
    let tail_ts = muxer.get_data();
    let mut off = 0usize;
    while off < tail_ts.len() {
        let end = (off + pub_conn.max_ts_payload_size).min(tail_ts.len());
        pub_conn
            .send_data(
                pub_conn.elapsed_us(),
                Bytes::copy_from_slice(&tail_ts[off..end]),
            )
            .await
            .unwrap();
        off = end;
    }

    let mut demuxer = TsDemuxer::new();
    let mut es_pkts = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while es_pkts.is_empty() {
        let (_, chunk) = tokio::time::timeout_at(deadline, play_conn.recv_data())
            .await
            .expect("SRT player recv timeout")
            .expect("SRT player stream open");
        demuxer.push(&chunk, &mut es_pkts).unwrap();
    }
    assert!(
        es_pkts
            .iter()
            .any(|p| p.stream_type == epsi_stream_type::PSI_STREAM_H264
                || p.stream_type == epsi_stream_type::PSI_STREAM_AAC),
        "expected demuxed H.264 or AAC ES packet from SrtPlayer"
    );

    // Verify management API snapshot and Prometheus /metrics for the SRT stream
    let (st_snap, snap_body) = http_request(
        api_port,
        "GET",
        "/api/streams/live/srt_cam",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_snap, 200);
    let snap: serde_json::Value = serde_json::from_str(&snap_body).unwrap();
    assert_eq!(snap["source_protocol"], "srt");
    assert_eq!(snap["video"]["codec"], "h264");
    assert_eq!(snap["video"]["width"], 64);
    assert_eq!(snap["video"]["height"], 64);
    assert_eq!(snap["audio"]["codec"], "aac");
    assert!(snap["in_bytes"].as_u64().unwrap() > 0);
    assert!(snap["out_bytes"].as_u64().unwrap() > 0);

    let (st_prom, prom_body) = http_request(api_port, "GET", "/metrics", Some(token), None).await;
    assert_eq!(st_prom, 200);
    assert!(prom_body
        .contains("xiu_stream_in_bytes_total{app=\"live\",stream=\"srt_cam\",protocol=\"srt\"}"));

    // Kick the active SRT publisher via DELETE /api/streams/live/srt_cam
    let (st_kick, _) = http_request(
        api_port,
        "DELETE",
        "/api/streams/live/srt_cam",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_kick, 200);

    // Publisher must receive SRT Shutdown and close its data stream promptly
    let pub_closed = tokio::time::timeout(Duration::from_secs(2), pub_conn.recv_data())
        .await
        .expect("SRT publisher should close promptly on API kick");
    assert!(pub_closed.is_none());

    let (st_after, _) = http_request(
        api_port,
        "GET",
        "/api/streams/live/srt_cam",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_after, 404);

    play_conn.close().await;
    svc.shutdown().await;
}
