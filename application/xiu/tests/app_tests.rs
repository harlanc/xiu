use axum::{
    body::Body,
    http::{Request, StatusCode, Version},
};
use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use hls::config::HlsVariant;
use xiu::api::redact_endpoint;
use xiu::config::{self, Config, HlsVariantConfig};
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

    // Transport-aware UDP port conflicts (including wildcard vs loopback IP overlap)
    let conflict_srt_webrtc: Config =
        toml::from_str("[webrtc]\nport = 9000\n[srt]\nport = 9000\n").unwrap();
    assert!(conflict_srt_webrtc.validate().is_err());

    let conflict_udp_loopback_vs_wildcard: Config = toml::from_str(
        "[webrtc]\nbind = \"127.0.0.1\"\nport = 8900\nudp_port = 9000\n[srt]\nbind = \"0.0.0.0\"\nport = 9000\n",
    )
    .unwrap();
    assert!(conflict_udp_loopback_vs_wildcard.validate().is_err());

    // Distinct transport protocols (TCP API vs UDP SRT) on same numeric port must NOT conflict
    let tcp_vs_udp_ok: Config = toml::from_str(
        "[api]\nbind = \"127.0.0.1\"\nport = 9000\n[srt]\nbind = \"0.0.0.0\"\nport = 9000\n",
    )
    .unwrap();
    tcp_vs_udp_ok.validate().unwrap();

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

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("xiu-app-test-{prefix}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn hls_variant_part_duration_and_tls_config_validation() {
    // 1. Default [hls] preserves 100% backward-compatible mpegts behavior
    let default_cfg: Config = toml::from_str("[hls]\nport = 18081\n").unwrap();
    default_cfg.validate().unwrap();
    let hls_default = default_cfg.hls.as_ref().unwrap();
    assert_eq!(hls_default.variant, HlsVariantConfig::MpegTs);
    let remux_default = hls_default.remuxer_config();
    assert_eq!(remux_default.variant, HlsVariant::MpegTs);
    assert!(remux_default.part_duration_ms.is_none());
    assert!(remux_default.tls.is_none());

    // 2. Example config.toml parses and exposes expected [hls] defaults
    let example_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/config/examples/config.toml"
    );
    let example_cfg = config::load(example_path).expect("example config.toml must be valid");
    let hls_ex = example_cfg.hls.as_ref().expect("[hls] present in example");
    assert_eq!(hls_ex.variant, HlsVariantConfig::MpegTs);
    assert_eq!(hls_ex.fragment, Some(2));
    assert_eq!(hls_ex.part_duration_ms, Some(200));
    assert_eq!(hls_ex.live_ts_count, Some(6));
    assert!(hls_ex.tls_cert.is_none() && hls_ex.tls_key.is_none());

    // 3. Variant enum serialization names: "mpegts" | "fmp4" | "low_latency"
    for (raw, expected) in [
        ("mpegts", HlsVariant::MpegTs),
        ("fmp4", HlsVariant::Fmp4),
        ("low_latency", HlsVariant::LowLatency),
    ] {
        let cfg: Config =
            toml::from_str(&format!("[hls]\nport = 18081\nvariant = \"{raw}\"\n")).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.hls.unwrap().remuxer_config().variant, expected);
    }
    assert!(toml::from_str::<Config>("[hls]\nport = 18081\nvariant = \"mpeg_ts\"\n").is_err());
    assert!(toml::from_str::<Config>("[hls]\nport = 18081\nvariant = \"dash\"\n").is_err());

    // 4. part_duration_ms bounds (100..=1000) and strict `< fragment * 1000`
    for valid_toml in [
        "[hls]\nport = 18081\nfragment = 1\npart_duration_ms = 100\n",
        "[hls]\nport = 18081\nfragment = 1\npart_duration_ms = 999\n",
        "[hls]\nport = 18081\nfragment = 2\npart_duration_ms = 1000\n",
    ] {
        let cfg: Config = toml::from_str(valid_toml).unwrap();
        cfg.validate().expect("valid part_duration_ms must pass");
    }
    for invalid_toml in [
        "[hls]\nport = 18081\npart_duration_ms = 99\n",
        "[hls]\nport = 18081\npart_duration_ms = 1001\n",
        "[hls]\nport = 18081\nfragment = 1\npart_duration_ms = 1000\n",
        "[hls]\nport = 18081\nfragment = 1\npart_duration_ms = 500\ntls_cert = \"/only/cert.pem\"\n",
        "[hls]\nport = 18081\ntls_key = \"/only/key.pem\"\n",
        "[hls]\nport = 18081\ntls_cert = \"   \"\ntls_key = \"/a/key.pem\"\n",
        "[hls]\nport = 18081\nfragment = 0\n",
        "[hls]\nport = 18081\nfragment = -1\n",
    ] {
        let cfg: Config = toml::from_str(invalid_toml).unwrap();
        assert!(
            cfg.validate().is_err(),
            "expected config validation error for:\n{invalid_toml}"
        );
    }

    // 5. Paired tls_cert + tls_key passes validation and maps to HlsTlsConfig
    let paired: Config = toml::from_str(
        "[hls]\nport = 18081\nvariant = \"low_latency\"\ntls_cert = \" /tmp/c.pem \"\ntls_key = \" /tmp/k.pem \"\n",
    )
    .unwrap();
    paired.validate().unwrap();
    let tls_cfg = paired.hls.unwrap().remuxer_config().tls.unwrap();
    assert_eq!(tls_cfg.cert_path, "/tmp/c.pem");
    assert_eq!(tls_cfg.key_path, "/tmp/k.pem");
}

#[tokio::test]
async fn service_hls_tls_fail_fast_rejects_missing_corrupt_or_mismatched_pem() {
    let dir = TempDir::new("bad-tls");
    let probe_hls = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hls_port = probe_hls.local_addr().unwrap().port();
    drop(probe_hls);

    // 1. Non-existent certificate / key files -> synchronous Phase 1 error
    let missing_cert = dir.path().join("missing_cert.pem");
    let missing_key = dir.path().join("missing_key.pem");
    let cfg_missing: Config = toml::from_str(&format!(
        "[hls]\nbind = \"127.0.0.1\"\nport = {hls_port}\ntls_cert = \"{}\"\ntls_key = \"{}\"\n",
        missing_cert.display(),
        missing_key.display()
    ))
    .unwrap();
    let mut svc_missing = Service::new(cfg_missing);
    assert!(
        svc_missing.run().await.is_err(),
        "Service::run must fail fast when TLS PEM files are missing"
    );

    // 2. Corrupt PEM contents -> synchronous Phase 1 error
    let corrupt_cert = dir.path().join("corrupt_cert.pem");
    let corrupt_key = dir.path().join("corrupt_key.pem");
    std::fs::write(&corrupt_cert, b"not a valid certificate pem").unwrap();
    std::fs::write(&corrupt_key, b"not a valid private key pem").unwrap();
    let cfg_corrupt: Config = toml::from_str(&format!(
        "[hls]\nbind = \"127.0.0.1\"\nport = {hls_port}\ntls_cert = \"{}\"\ntls_key = \"{}\"\n",
        corrupt_cert.display(),
        corrupt_key.display()
    ))
    .unwrap();
    let mut svc_corrupt = Service::new(cfg_corrupt);
    assert!(
        svc_corrupt.run().await.is_err(),
        "Service::run must fail fast when TLS PEM files are corrupt"
    );

    // 3. Mismatched valid certificate and private key -> synchronous Phase 1 error
    let cert_a = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_b = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let mismatch_cert = dir.path().join("cert_a.pem");
    let mismatch_key = dir.path().join("key_b.pem");
    std::fs::write(&mismatch_cert, cert_a.cert.pem()).unwrap();
    std::fs::write(&mismatch_key, cert_b.key_pair.serialize_pem()).unwrap();
    let cfg_mismatch: Config = toml::from_str(&format!(
        "[hls]\nbind = \"127.0.0.1\"\nport = {hls_port}\ntls_cert = \"{}\"\ntls_key = \"{}\"\n",
        mismatch_cert.display(),
        mismatch_key.display()
    ))
    .unwrap();
    let mut svc_mismatch = Service::new(cfg_mismatch);
    assert!(
        svc_mismatch.run().await.is_err(),
        "Service::run must fail fast when TLS cert and key do not match"
    );

    // Ensure Phase 1 fail-fast did not leak the bound port
    let rebind = TcpListener::bind(("127.0.0.1", hls_port)).await;
    assert!(
        rebind.is_ok(),
        "HLS port must remain unbound after fail-fast"
    );
}

#[tokio::test]
async fn service_https_http2_llhls_end_to_end_srt_ingest_and_multiplexed_blocking_pull() {
    let dir = TempDir::new("svc-h2-llhls");
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_path = dir.path().join("fullchain.pem");
    let key_path = dir.path().join("privkey.pem");
    std::fs::write(&cert_path, cert_key.cert.pem()).unwrap();
    std::fs::write(&key_path, cert_key.key_pair.serialize_pem()).unwrap();

    // Reserve distinct loopback ports for SRT (UDP) and HLS (TCP)
    let probe_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let srt_port = probe_udp.local_addr().unwrap().port();
    let probe_hls = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut hls_port = probe_hls.local_addr().unwrap().port();
    let _extra_tcp = if hls_port == srt_port {
        let extra = TcpListener::bind("127.0.0.1:0").await.unwrap();
        hls_port = extra.local_addr().unwrap().port();
        Some(extra)
    } else {
        None
    };
    drop(probe_udp);
    drop(probe_hls);
    drop(_extra_tcp);

    let cfg: Config = toml::from_str(&format!(
        r#"
        [srt]
        bind = "127.0.0.1"
        port = {srt_port}
        latency_ms = 40

        [hls]
        bind = "127.0.0.1"
        port = {hls_port}
        variant = "low_latency"
        mode = "on_demand"
        fragment = 1
        part_duration_ms = 200
        path = "{}"
        tls_cert = "{}"
        tls_key = "{}"
        "#,
        dir.path().display(),
        cert_path.display(),
        key_path.display(),
    ))
    .unwrap();

    let mut svc = Service::new(cfg);
    svc.run()
        .await
        .expect("Service with SRT + HTTPS/H2 LL-HLS must start");

    // Connect SRT publisher and push initial frames (0..=250ms at 20fps = 50ms/frame)
    let srt_addr = format!("127.0.0.1:{srt_port}").parse().unwrap();
    let pub_conn = SrtConnection::connect(
        srt_addr,
        40,
        Some("#!::r=live/h2_cam,m=publish".to_owned()),
        None,
    )
    .await
    .expect("SRT publisher handshake");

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

    let send_frame = |muxer: &mut TsMuxer, idx: i64| -> BytesMut {
        let pts_90k = 90_000 + idx * 4_500; // 50ms/frame (20fps)
        let is_idr = idx % 20 == 0;
        let mut v_buf = BytesMut::new();
        if is_idr {
            v_buf.extend_from_slice(&[0, 0, 0, 1]);
            v_buf.extend_from_slice(sps);
            v_buf.extend_from_slice(&[0, 0, 0, 1]);
            v_buf.extend_from_slice(pps);
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0x21]);
        } else {
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, idx as u8, 0x11]);
        }
        v_buf.extend_from_slice(&[0x55; 256]);
        let flags = if is_idr { MPEG_FLAG_IDR_FRAME } else { 0 };
        muxer.write(v_pid, pts_90k, pts_90k, flags, v_buf).unwrap();
        let adts = adts_frame(&asc, &[0x21, 0x10, 0x04, 0x60, idx as u8, 0x1C]).unwrap();
        muxer.write(a_pid, pts_90k, pts_90k, 0, adts).unwrap();
        muxer.get_data()
    };

    // Push frames 0..=6 so GopRingBuffer holds >200ms of demuxed frames ready for on-demand LL-HLS
    for i in 0..=6 {
        let ts_bytes = send_frame(&mut muxer, i);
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
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Connect a single TLS + ALPN "h2" HTTP/2 client connection
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_key.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));

    let tcp = TcpStream::connect(("127.0.0.1", hls_port)).await.unwrap();
    let server_name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
    let tls_stream = connector.connect(server_name, tcp).await.unwrap();
    assert_eq!(
        tls_stream.get_ref().1.alpn_protocol(),
        Some(b"h2".as_slice()),
        "Service HLS listener must negotiate ALPN h2"
    );

    let (mut h2_sender, h2_conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(tls_stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = h2_conn.await;
    });

    // 1. Request Multivariant Playlist (index.m3u8) -> triggers on-demand LL-HLS session & seals part_3_0
    let master_req = Request::builder()
        .method("GET")
        .uri(format!(
            "https://localhost:{hls_port}/live/h2_cam/index.m3u8"
        ))
        .body(Body::empty())
        .unwrap();
    let master_resp = h2_sender.send_request(master_req).await.unwrap();
    assert_eq!(master_resp.version(), Version::HTTP_2);
    assert_eq!(master_resp.status(), StatusCode::OK);
    let master_txt = String::from_utf8(
        master_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(master_txt.contains("CODECS=\"avc1.64000a,mp4a.40.2\""));
    assert!(master_txt.contains("RESOLUTION=64x64"));
    assert!(master_txt.contains("h2_cam.m3u8"));

    // 2. Multiplex init_v1.mp4 + blocking reload (msn=3, part=1) + preload hint (part_3_1.m4s) on ONE H2 conn
    let mut s_init = h2_sender.clone();
    let fut_init = tokio::spawn(async move {
        let req = Request::builder()
            .method("GET")
            .uri(format!(
                "https://localhost:{hls_port}/live/h2_cam/init_v1.mp4"
            ))
            .body(Body::empty())
            .unwrap();
        let resp = s_init.send_request(req).await.unwrap();
        assert_eq!(resp.version(), Version::HTTP_2);
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body().collect().await.unwrap().to_bytes()
    });

    let mut s_m3u8 = h2_sender.clone();
    let fut_block_m3u8 = tokio::spawn(async move {
        let req = Request::builder()
            .method("GET")
            .uri(format!(
                "https://localhost:{hls_port}/live/h2_cam/h2_cam.m3u8?_HLS_msn=3&_HLS_part=1"
            ))
            .body(Body::empty())
            .unwrap();
        let resp = s_m3u8.send_request(req).await.unwrap();
        assert_eq!(resp.version(), Version::HTTP_2);
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body().collect().await.unwrap().to_bytes()
    });

    let mut s_part = h2_sender.clone();
    let fut_preload_part = tokio::spawn(async move {
        let req = Request::builder()
            .method("GET")
            .uri(format!(
                "https://localhost:{hls_port}/live/h2_cam/part_3_1.m4s"
            ))
            .body(Body::empty())
            .unwrap();
        let resp = s_part.send_request(req).await.unwrap();
        assert_eq!(resp.version(), Version::HTTP_2);
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body().collect().await.unwrap().to_bytes()
    });

    // Init segment returns immediately while blocking H2 streams wait on the same TCP/TLS connection
    let init_bytes = tokio::time::timeout(Duration::from_secs(2), fut_init)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&init_bytes[4..8], b"ftyp");
    assert!(!fut_block_m3u8.is_finished());
    assert!(!fut_preload_part.is_finished());

    // Push frames 7..=12 over SRT to seal part_3_1.m4s and wake both H2 streams
    for i in 7..=12 {
        let ts_bytes = send_frame(&mut muxer, i);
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

    let (m3u8_res, part_res) = tokio::time::timeout(
        Duration::from_secs(2),
        futures_util::future::join(fut_block_m3u8, fut_preload_part),
    )
    .await
    .expect("blocking H2 LL-HLS streams should wake once part_3_1 seals");
    let m3u8_txt = String::from_utf8(m3u8_res.unwrap().to_vec()).unwrap();
    let part_bytes = part_res.unwrap();
    assert!(m3u8_txt.contains("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES"));
    assert!(m3u8_txt.contains("part_3_1.m4s"));
    assert_eq!(&part_bytes[4..8], b"moof");

    pub_conn.close().await;
    svc.shutdown().await;
}

#[test]
fn moq_config_validation_tls_pairing_cli_and_port_conflicts() {
    let example_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/config/examples/config.toml"
    );
    let example_cfg = config::load(example_path).expect("example config.toml must be valid");
    let moq_ex = example_cfg.moq.as_ref().expect("[moq] present in example");
    assert!(moq_ex.enabled);
    assert_eq!(moq_ex.port, 4443);
    assert!(moq_ex.web_ui);
    assert_eq!(moq_ex.initial_gops, 1);
    assert_eq!(moq_ex.ring_capacity, 2048);
    assert!(moq_ex.tls_cert.is_none() && moq_ex.tls_key.is_none());

    // Config::from_cli with --moq alone must validate cleanly as a first-class ingress
    let cli_cfg = Config::from_cli(
        None,
        None,
        None,
        None,
        Some(14443),
        None,
        None,
        None,
        "info".to_owned(),
    );
    cli_cfg.validate().expect("CLI --moq must validate");
    assert_eq!(cli_cfg.moq.as_ref().unwrap().port, 14443);

    // Invalid [moq] field combinations must be rejected synchronously
    for bad_toml in [
        "[moq]\nport = 0\n",
        "[moq]\nport = 4443\ninitial_gops = 0\n",
        "[moq]\nport = 4443\nring_capacity = 0\n",
        "[moq]\nport = 4443\ntls_cert = \"/only/cert.pem\"\n",
        "[moq]\nport = 4443\ntls_key = \"/only/key.pem\"\n",
        "[moq]\nport = 4443\ntls_cert = \"  \"\ntls_key = \"/a/key.pem\"\n",
        "[srt]\nport = 4443\n[moq]\nport = 4443\n",
        "[httpflv]\nport = 4443\n[moq]\nport = 4443\n",
        "[api]\nbind = \"127.0.0.1\"\nport = 4443\n[moq]\nbind = \"0.0.0.0\"\nport = 4443\n",
    ] {
        let cfg: Config = toml::from_str(bad_toml).unwrap();
        assert!(
            cfg.validate().is_err(),
            "expected [moq] validation failure for:\n{bad_toml}"
        );
    }

    // Disabled [moq] on same port must NOT conflict
    let disabled_ok: Config =
        toml::from_str("[srt]\nport = 4443\n[moq]\nenabled = false\nport = 4443\n").unwrap();
    disabled_ok.validate().unwrap();
}

#[tokio::test]
async fn service_moq_fail_fast_rejects_bad_tls_pem_and_occupied_udp_or_tcp_ports() {
    let dir = TempDir::new("moq-fail-fast");

    // Reserve a free port on both TCP and UDP
    let probe_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let moq_port = probe_tcp.local_addr().unwrap().port();
    drop(probe_tcp);

    // 1. Missing TLS PEM files -> fail-fast error
    let cfg_missing: Config = toml::from_str(&format!(
        "[moq]\nbind = \"127.0.0.1\"\nport = {moq_port}\ntls_cert = \"{}\"\ntls_key = \"{}\"\n",
        dir.path().join("no_cert.pem").display(),
        dir.path().join("no_key.pem").display(),
    ))
    .unwrap();
    let mut svc_missing = Service::new(cfg_missing);
    assert!(svc_missing.run().await.is_err());

    // 2. Corrupt TLS PEM files -> fail-fast error
    let bad_cert = dir.path().join("bad_cert.pem");
    let bad_key = dir.path().join("bad_key.pem");
    std::fs::write(&bad_cert, b"invalid cert pem").unwrap();
    std::fs::write(&bad_key, b"invalid key pem").unwrap();
    let cfg_corrupt: Config = toml::from_str(&format!(
        "[moq]\nbind = \"127.0.0.1\"\nport = {moq_port}\ntls_cert = \"{}\"\ntls_key = \"{}\"\n",
        bad_cert.display(),
        bad_key.display(),
    ))
    .unwrap();
    let mut svc_corrupt = Service::new(cfg_corrupt);
    assert!(svc_corrupt.run().await.is_err());

    // 3. Mismatched certificate & private key -> fail-fast error
    let cert_a = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_b = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let mm_cert = dir.path().join("mm_cert.pem");
    let mm_key = dir.path().join("mm_key.pem");
    std::fs::write(&mm_cert, cert_a.cert.pem()).unwrap();
    std::fs::write(&mm_key, cert_b.key_pair.serialize_pem()).unwrap();
    let cfg_mismatch: Config = toml::from_str(&format!(
        "[moq]\nbind = \"127.0.0.1\"\nport = {moq_port}\ntls_cert = \"{}\"\ntls_key = \"{}\"\n",
        mm_cert.display(),
        mm_key.display(),
    ))
    .unwrap();
    let mut svc_mismatch = Service::new(cfg_mismatch);
    assert!(svc_mismatch.run().await.is_err());

    // 4. Occupied UDP port -> fail-fast error
    let occ_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let occ_udp_port = occ_udp.local_addr().unwrap().port();
    let cfg_occ_udp: Config = toml::from_str(&format!(
        "[moq]\nbind = \"127.0.0.1\"\nport = {occ_udp_port}\nweb_ui = false\n"
    ))
    .unwrap();
    let mut svc_occ_udp = Service::new(cfg_occ_udp);
    assert!(svc_occ_udp.run().await.is_err());
    drop(occ_udp);

    // 5. Occupied TCP port when web_ui = true -> fail-fast error without leaking the UDP socket
    let occ_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occ_tcp_port = occ_tcp.local_addr().unwrap().port();
    let cfg_occ_tcp: Config = toml::from_str(&format!(
        "[moq]\nbind = \"127.0.0.1\"\nport = {occ_tcp_port}\nweb_ui = true\n"
    ))
    .unwrap();
    let mut svc_occ_tcp = Service::new(cfg_occ_tcp);
    assert!(svc_occ_tcp.run().await.is_err());
    // Allow Tokio runtime one brief tick for quinn EndpointDriver teardown, then verify UDP port is free
    tokio::time::sleep(Duration::from_millis(25)).await;
    let rebind_udp = UdpSocket::bind(("127.0.0.1", occ_tcp_port)).await;
    assert!(
        rebind_udp.is_ok(),
        "MoQ QUIC UDP socket must not leak when web_ui TCP pre-bind fails"
    );
    drop(occ_tcp);
}

#[tokio::test]
async fn service_moq_end_to_end_web_ui_publish_play_api_snapshot_metrics_and_kick() {
    use bytes::Buf as _;
    use xiu_core::media::AudioCodec;
    use xiu_core::ring::TrackCatalog;
    use xmoq::{
        error::MoqError,
        loc::{pack_media_frame, LocPtsNormalizer},
        msf::MsfCatalog,
        tls::{
            build_quinn_client_config_for_fingerprints, parse_sha256_fingerprint_hex, ALPN_H3,
            ALPN_MOQT_22,
        },
        transport::{MoqRecvStream, MoqSendStream, MoqTransportSession},
        varint::Decoder,
        wire::{
            request::{
                PeerRole, PublishNamespace, RequestIdAllocator, RequestMessage, Subscribe,
                SubscribeOk,
            },
            setup::{ControlMessage, Setup},
            subgroup::{GroupFlags, GroupHeader, SubgroupObject, SubgroupReader, SubgroupWriter},
            MSG_SETUP,
        },
    };

    // Reserve a free port on both TCP and UDP for MoQ, plus a distinct TCP port for Management API
    let moq_port = loop {
        let t = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = t.local_addr().unwrap().port();
        if let Ok(u) = UdpSocket::bind(("127.0.0.1", p)).await {
            drop(u);
            drop(t);
            break p;
        }
    };
    let api_port = loop {
        let t = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = t.local_addr().unwrap().port();
        drop(t);
        if p != moq_port {
            break p;
        }
    };

    let token = "window4-moq-api-token";
    let cfg: Config = toml::from_str(&format!(
        r#"
        [moq]
        bind = "127.0.0.1"
        port = {moq_port}
        web_ui = true

        [api]
        bind = "127.0.0.1"
        port = {api_port}
        token = "{token}"
        "#
    ))
    .unwrap();

    let mut svc = Service::new(cfg);
    svc.run().await.expect("Service with MoQ + API must start");

    // 1. Verify HTTP /certificate.sha256 and built-in WebCodecs Player & Publisher routes
    let (st_fp, fp_body) = http_request(moq_port, "GET", "/certificate.sha256", None, None).await;
    assert_eq!(st_fp, 200);
    let fp_bytes = parse_sha256_fingerprint_hex(fp_body.trim()).expect("valid 64-char hex SHA-256");

    let (st_watch, watch_html) = http_request(moq_port, "GET", "/live/moq_cam", None, None).await;
    assert_eq!(st_watch, 200);
    assert!(watch_html.contains("xiu MoQ Player"));
    assert!(watch_html.contains("VideoDecoder"));

    let (st_pub_ui, pub_html) =
        http_request(moq_port, "GET", "/live/moq_cam/publish", None, None).await;
    assert_eq!(st_pub_ui, 200);
    assert!(pub_html.contains("xiu MoQ Publisher"));
    assert!(pub_html.contains("VideoEncoder"));

    let (st_bad_ui, _) = http_request(moq_port, "GET", "/live/%2e%2e", None, None).await;
    assert_eq!(st_bad_ui, 400);

    async fn send_req(send: &mut MoqSendStream, msg: &RequestMessage) {
        let mut b = BytesMut::new();
        msg.encode(&mut b).unwrap();
        send.write_chunk(b.freeze()).await.unwrap();
    }
    async fn recv_req(recv: &mut MoqRecvStream) -> RequestMessage {
        let mut b = BytesMut::new();
        loop {
            if !b.is_empty() {
                match RequestMessage::decode_frame(&b) {
                    Ok((m, _)) => return m,
                    Err(MoqError::UnexpectedEof) => {}
                    Err(e) => panic!("wire decode error: {e}"),
                }
            }
            let c = recv
                .read_chunk(4096)
                .await
                .unwrap()
                .expect("expected req frame");
            b.extend_from_slice(&c);
        }
    }

    // 2. Connect WebTransport publisher (ALPN h3, WT-Protocol: moqt-22) with `.msf` broadcast name
    let pub_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let wt_cfg = build_quinn_client_config_for_fingerprints(vec![fp_bytes], &[ALPN_H3]).unwrap();
    let wt_url = format!("https://127.0.0.1:{moq_port}/").parse().unwrap();
    let pub_sess = MoqTransportSession::connect_webtransport(&pub_ep, wt_cfg, &wt_url)
        .await
        .expect("WebTransport handshake");

    let mut pub_ctrl = pub_sess.open_uni().await.unwrap();
    let mut sbuf = BytesMut::new();
    Setup::with_implementation("app_test_pub")
        .encode(&mut sbuf)
        .unwrap();
    pub_ctrl.write_chunk(sbuf.freeze()).await.unwrap();

    let (goaway_tx, goaway_rx) = tokio::sync::oneshot::channel::<()>();
    let pub_sess_ctrl = pub_sess.clone();
    tokio::spawn(async move {
        let mut goaway_tx = Some(goaway_tx);
        while let Ok(mut recv) = pub_sess_ctrl.accept_uni().await {
            let mut peek = BytesMut::new();
            let Some(c) = recv.read_chunk(4096).await.ok().flatten() else {
                continue;
            };
            peek.extend_from_slice(&c);
            if Decoder::new(&peek).read_varint().ok() == Some(MSG_SETUP) {
                while let Err(MoqError::UnexpectedEof) = ControlMessage::decode_frame(&peek) {
                    let Some(m) = recv.read_chunk(4096).await.ok().flatten() else {
                        break;
                    };
                    peek.extend_from_slice(&m);
                }
                if let Ok((_, used)) = ControlMessage::decode_frame(&peek) {
                    peek.advance(used);
                }
                loop {
                    if let Ok((ControlMessage::GoAway(_), _)) = ControlMessage::decode_frame(&peek)
                    {
                        if let Some(tx) = goaway_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                    match recv.read_chunk(1024).await {
                        Ok(Some(m)) => peek.extend_from_slice(&m),
                        _ => break,
                    }
                }
                break;
            }
        }
    });

    let mut pub_reqs = RequestIdAllocator::new(PeerRole::Client);
    let mut pub_ns_bi = pub_sess.open_bi().await.unwrap();
    send_req(
        &mut pub_ns_bi.send,
        &RequestMessage::PublishNamespace(PublishNamespace {
            request_id: pub_reqs.next_id().unwrap(),
            track_namespace: vec!["live".to_owned(), "moq_cam.msf".to_owned()],
            authorization_token: None,
        }),
    )
    .await;
    assert!(matches!(
        recv_req(&mut pub_ns_bi.recv).await,
        RequestMessage::RequestOk(_)
    ));

    let sps = Bytes::from_static(&[
        0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
        0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
    ]);
    let pps = Bytes::from_static(&[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);
    let cat = TrackCatalog {
        version: 1,
        video: Some(Arc::new(VideoCodecConfig::H264 {
            sps,
            pps,
            width: 64,
            height: 64,
        })),
        audio: Some(Arc::new(AudioCodecConfig::Opus {
            sample_rate: 48_000,
            channels: 2,
        })),
        metadata: None,
    };
    let msf_json = MsfCatalog::from_track_catalog(&cat, Some(1_765_000_000_000))
        .to_json_bytes()
        .unwrap();

    let mut held_subs = Vec::new();
    for _ in 0..3 {
        let mut bi = tokio::time::timeout(Duration::from_secs(2), pub_sess.accept_bi())
            .await
            .unwrap()
            .unwrap();
        let RequestMessage::Subscribe(sub) = recv_req(&mut bi.recv).await else {
            panic!("expected server reverse SUBSCRIBE");
        };
        let alias = match sub.track_name.as_str() {
            "catalog" => 0,
            "video" => 1,
            "audio" => 2,
            other => panic!("unexpected track {other}"),
        };
        send_req(
            &mut bi.send,
            &RequestMessage::SubscribeOk(SubscribeOk {
                track_alias: alias,
                ..SubscribeOk::default()
            }),
        )
        .await;
        if alias == 0 {
            let mut u = pub_sess.open_uni().await.unwrap();
            let hdr = GroupHeader::live_gop(0, 0, 0);
            let mut b = BytesMut::new();
            hdr.encode(&mut b).unwrap();
            SubgroupWriter::new(hdr.flags)
                .encode_object(&SubgroupObject::normal(0, msf_json.clone()), &mut b)
                .unwrap();
            u.write_chunk(b.freeze()).await.unwrap();
            u.finish().await.unwrap();
        }
        held_subs.push(bi);
    }

    // Push 1 GOP of H.264 + Opus LOC objects
    let mut pts_norm = LocPtsNormalizer::new();
    let mut v_uni = pub_sess.open_uni().await.unwrap();
    let v_hdr = GroupHeader::live_gop(1, 0, 128);
    let mut v_buf = BytesMut::new();
    v_hdr.encode(&mut v_buf).unwrap();
    let mut vw = SubgroupWriter::new(v_hdr.flags);
    for (idx, is_kf, unit) in [
        (
            0u64,
            true,
            Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0x21]),
        ),
        (1u64, false, Bytes::from_static(&[0x41, 0x9A, 0x11, 0x22])),
    ] {
        let vf = MediaFrame {
            dts_us: (idx * 33_000) as i64,
            pts_us: (idx * 33_000) as i64,
            payload: FramePayload::Video {
                codec: VideoCodec::H264,
                is_keyframe: is_kf,
                total_bytes: unit.len(),
                units: Arc::from([unit]),
            },
        };
        let loc = pack_media_frame(&vf, &mut pts_norm).unwrap().unwrap();
        vw.encode_object(&SubgroupObject::normal(idx, loc), &mut v_buf)
            .unwrap();
    }
    v_uni.write_chunk(v_buf.freeze()).await.unwrap();
    v_uni.finish().await.unwrap();

    let mut a_uni = pub_sess.open_uni().await.unwrap();
    let a_hdr = GroupHeader::live_gop(2, 0, 32);
    let mut a_buf = BytesMut::new();
    a_hdr.encode(&mut a_buf).unwrap();
    let af = MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Audio {
            codec: AudioCodec::Opus,
            data: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
        },
    };
    let a_loc = pack_media_frame(&af, &mut pts_norm).unwrap().unwrap();
    SubgroupWriter::new(a_hdr.flags)
        .encode_object(&SubgroupObject::normal(0, a_loc), &mut a_buf)
        .unwrap();
    a_uni.write_chunk(a_buf.freeze()).await.unwrap();
    a_uni.finish().await.unwrap();

    // 3. Connect Raw QUIC (`ALPN: moqt-22`) subscriber on clean `/live/moq_cam` namespace
    let sub_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let rq_cfg =
        build_quinn_client_config_for_fingerprints(vec![fp_bytes], &[ALPN_MOQT_22]).unwrap();
    let rq_url = format!("moqt://127.0.0.1:{moq_port}/").parse().unwrap();
    let sub_sess = MoqTransportSession::connect_raw_quic(&sub_ep, rq_cfg, &rq_url)
        .await
        .expect("Raw QUIC moqt-22 handshake");
    let mut sub_ctrl = sub_sess.open_uni().await.unwrap();
    let mut sub_sbuf = BytesMut::new();
    let mut sub_setup = Setup::with_implementation("app_test_sub");
    sub_setup.options.path = Some("/".to_owned());
    sub_setup.encode(&mut sub_sbuf).unwrap();
    sub_ctrl.write_chunk(sub_sbuf.freeze()).await.unwrap();

    let (obj_tx, mut obj_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Bytes)>();
    let sub_sess_uni = sub_sess.clone();
    tokio::spawn(async move {
        while let Ok(mut recv) = sub_sess_uni.accept_uni().await {
            let tx = obj_tx.clone();
            tokio::spawn(async move {
                let mut b = BytesMut::new();
                let first = loop {
                    if !b.is_empty() {
                        if let Ok(v) = Decoder::new(&b).read_varint() {
                            break v;
                        }
                    }
                    let Some(c) = recv.read_chunk(4096).await.ok().flatten() else {
                        return;
                    };
                    b.extend_from_slice(&c);
                };
                if first == MSG_SETUP {
                    while recv.read_chunk(1024).await.ok().flatten().is_some() {}
                    return;
                }
                if GroupFlags::from_stream_type(first).is_err() {
                    return;
                }
                let hdr = loop {
                    match GroupHeader::decode(&b) {
                        Ok((h, u)) => {
                            b.advance(u);
                            break h;
                        }
                        Err(MoqError::UnexpectedEof) => {
                            let Some(c) = recv.read_chunk(4096).await.ok().flatten() else {
                                return;
                            };
                            b.extend_from_slice(&c);
                        }
                        Err(_) => return,
                    }
                };
                let mut rdr = SubgroupReader::new(hdr.flags);
                let mut pend = b.freeze();
                loop {
                    while let Ok(Some((o, u))) = rdr.decode_next(&pend) {
                        pend = pend.slice(u..);
                        if !o.payload.is_empty() {
                            let _ = tx.send((hdr.track_alias, o.payload));
                        }
                    }
                    let Some(c) = recv.read_chunk(8192).await.ok().flatten() else {
                        break;
                    };
                    let mut m = BytesMut::with_capacity(pend.len() + c.len());
                    m.extend_from_slice(&pend);
                    m.extend_from_slice(&c);
                    pend = m.freeze();
                }
            });
        }
    });

    let mut sub_reqs = RequestIdAllocator::new(PeerRole::Client);
    let mut sub_bis = Vec::new();
    for track in ["catalog", "video", "audio"] {
        let mut bi = sub_sess.open_bi().await.unwrap();
        send_req(
            &mut bi.send,
            &RequestMessage::Subscribe(Subscribe::new(
                sub_reqs.next_id().unwrap(),
                vec!["live".to_owned(), "moq_cam".to_owned()],
                track,
            )),
        )
        .await;
        assert!(matches!(
            recv_req(&mut bi.recv).await,
            RequestMessage::SubscribeOk(_)
        ));
        sub_bis.push(bi);
    }

    let mut got_objs = 0usize;
    tokio::time::timeout(Duration::from_secs(3), async {
        while got_objs < 3 {
            if obj_rx.recv().await.is_some() {
                got_objs += 1;
            }
        }
    })
    .await
    .expect("Raw QUIC subscriber must receive catalog + video + audio objects");

    // 4. Verify REST API stream snapshot (clean StreamKey `live/moq_cam` without `.msf`) & Prometheus /metrics
    let (st_snap, snap_body) = http_request(
        api_port,
        "GET",
        "/api/streams/live/moq_cam",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_snap, 200);
    let snap: serde_json::Value = serde_json::from_str(&snap_body).unwrap();
    assert_eq!(snap["source_protocol"], "moq");
    assert_eq!(snap["video"]["codec"], "h264");
    assert_eq!(snap["video"]["width"], 64);
    assert_eq!(snap["video"]["height"], 64);
    assert_eq!(snap["audio"]["codec"], "opus");
    assert!(snap["in_bytes"].as_u64().unwrap() > 0);
    assert!(snap["out_bytes"].as_u64().unwrap() > 0);

    let (st_prom, prom_body) = http_request(api_port, "GET", "/metrics", Some(token), None).await;
    assert_eq!(st_prom, 200);
    assert!(prom_body
        .contains("xiu_stream_in_bytes_total{app=\"live\",stream=\"moq_cam\",protocol=\"moq\"}"));

    // 5. Kick active MoQ publisher via DELETE /api/streams/live/moq_cam -> GOAWAY + 404
    let (st_kick, _) = http_request(
        api_port,
        "DELETE",
        "/api/streams/live/moq_cam",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_kick, 200);

    tokio::time::timeout(Duration::from_secs(2), goaway_rx)
        .await
        .expect("MoQ publisher must receive GOAWAY promptly on API kick")
        .unwrap();

    let (st_after, _) = http_request(
        api_port,
        "GET",
        "/api/streams/live/moq_cam",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_after, 404);

    drop(sub_bis);
    drop(held_subs);
    sub_sess.close(0, "done");
    pub_sess.close(0, "done");
    svc.shutdown().await;
}

#[test]
fn webrtc_config_udp_port_public_ips_and_transport_aware_port_conflicts() {
    let example_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/config/examples/config.toml"
    );
    let example_cfg = config::load(example_path).expect("example config.toml must be valid");
    let rtc_ex = example_cfg
        .webrtc
        .as_ref()
        .expect("[webrtc] present in example");
    assert!(rtc_ex.enabled);
    assert_eq!(rtc_ex.port, 8900);
    assert_eq!(rtc_ex.udp_port, None);
    assert_eq!(rtc_ex.effective_udp_port(), 8900);
    assert_eq!(rtc_ex.socket_addr().to_string(), "0.0.0.0:8900");
    assert_eq!(rtc_ex.udp_socket_addr().to_string(), "0.0.0.0:8900");
    assert!(rtc_ex.public_ips.is_empty());

    // Explicit split udp_port + 1:1 NAT public_ips + TCP/UDP coexistence on same numeric port
    let split_cfg: Config = toml::from_str(
        r#"
        [webrtc]
        bind = "0.0.0.0"
        port = 9000
        udp_port = 18900
        public_ips = ["203.0.113.10", "198.51.100.20"]

        [srt]
        port = 9000

        [httpflv]
        port = 18900
        "#,
    )
    .unwrap();
    split_cfg
        .validate()
        .expect("WebRTC TCP 9000 + UDP 18900 must coexist with SRT UDP 9000 & HTTP-FLV TCP 18900");
    let rtc_split = split_cfg.webrtc.as_ref().unwrap();
    assert_eq!(rtc_split.effective_udp_port(), 18900);
    assert_eq!(rtc_split.public_ips.len(), 2);

    // Invalid WebRtcConfig fields and TCP / UDP listener collisions must fail validation
    for bad_toml in [
        "[webrtc]\nport = 0\n",
        "[webrtc]\nport = 8900\nudp_port = 0\n",
        "[webrtc]\nport = 8900\npublic_ips = [\"0.0.0.0\"]\n",
        "[webrtc]\nport = 8900\npublic_ips = [\"::\"]\n",
        "[webrtc]\nport = 8900\npublic_ips = [\"224.0.0.1\"]\n",
        "[webrtc]\nbind = \"0.0.0.0\"\nport = 8900\npublic_ips = [\"2001:db8::1\"]\n",
        "[webrtc]\nport = 8900\nudp_port = 9000\n[srt]\nport = 9000\n",
        "[webrtc]\nport = 8900\nudp_port = 4443\n[moq]\nport = 4443\n",
        "[webrtc]\nport = 8080\nudp_port = 18900\n[httpflv]\nport = 8080\n",
        "[webrtc]\nport = 4443\nudp_port = 18900\n[moq]\nport = 4443\nweb_ui = true\n",
    ] {
        let cfg: Config = toml::from_str(bad_toml).unwrap();
        assert!(
            cfg.validate().is_err(),
            "expected [webrtc] validation failure for:\n{bad_toml}"
        );
    }
}

#[tokio::test]
async fn service_webrtc_dual_prebind_fail_fast_and_public_ip_candidate_advertisement() {
    // 1. Same-port [webrtc]: occupied UDP port fails fast synchronously without leaking TCP port
    let same_port = loop {
        let t = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = t.local_addr().unwrap().port();
        if let Ok(u) = UdpSocket::bind(("127.0.0.1", p)).await {
            drop(t);
            break (p, u);
        }
    };
    let (occ_port, occ_udp) = same_port;
    let cfg_occ_same_udp: Config = toml::from_str(&format!(
        "[webrtc]\nbind = \"127.0.0.1\"\nport = {occ_port}\n"
    ))
    .unwrap();
    let mut svc_occ_same_udp = Service::new(cfg_occ_same_udp);
    assert!(
        svc_occ_same_udp.run().await.is_err(),
        "Service::run must fail fast when WebRTC UDP port is already bound"
    );
    assert!(
        TcpListener::bind(("127.0.0.1", occ_port)).await.is_ok(),
        "WebRTC TCP signaling socket must not leak when UDP pre-bind fails"
    );
    drop(occ_udp);

    // 2. Split-port [webrtc]: occupied explicit udp_port fails fast without leaking TCP port
    let probe_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_port = probe_tcp.local_addr().unwrap().port();
    drop(probe_tcp);
    let occ_split_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_port = occ_split_udp.local_addr().unwrap().port();
    let cfg_occ_split_udp: Config = toml::from_str(&format!(
        "[webrtc]\nbind = \"127.0.0.1\"\nport = {tcp_port}\nudp_port = {udp_port}\n"
    ))
    .unwrap();
    let mut svc_occ_split_udp = Service::new(cfg_occ_split_udp);
    assert!(svc_occ_split_udp.run().await.is_err());
    assert!(
        TcpListener::bind(("127.0.0.1", tcp_port)).await.is_ok(),
        "WebRTC TCP signaling socket must not leak when split udp_port pre-bind fails"
    );
    drop(occ_split_udp);

    // 3. Occupied TCP signaling port fails fast without leaking UDP media port
    let occ_tcp = TcpListener::bind(("127.0.0.1", tcp_port)).await.unwrap();
    let cfg_occ_tcp: Config = toml::from_str(&format!(
        "[webrtc]\nbind = \"127.0.0.1\"\nport = {tcp_port}\nudp_port = {udp_port}\n"
    ))
    .unwrap();
    let mut svc_occ_tcp = Service::new(cfg_occ_tcp);
    assert!(svc_occ_tcp.run().await.is_err());
    assert!(
        UdpSocket::bind(("127.0.0.1", udp_port)).await.is_ok(),
        "WebRTC UDP media socket must not leak when TCP signaling pre-bind fails"
    );
    drop(occ_tcp);

    // 4. Start Service with split udp_port + public_ips and verify instant WHIP 201 SDP candidates
    let api_port = loop {
        let t = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = t.local_addr().unwrap().port();
        drop(t);
        if p != tcp_port && p != udp_port {
            break p;
        }
    };
    let token = "window3-webrtc-token";
    let cfg_live: Config = toml::from_str(&format!(
        r#"
        [webrtc]
        bind = "127.0.0.1"
        port = {tcp_port}
        udp_port = {udp_port}
        public_ips = ["203.0.113.10"]

        [api]
        bind = "127.0.0.1"
        port = {api_port}
        token = "{token}"
        "#
    ))
    .unwrap();
    let mut svc = Service::new(cfg_live);
    svc.run()
        .await
        .expect("Service with split-port WebRTC + API must start");

    assert!(
        UdpSocket::bind(("127.0.0.1", udp_port)).await.is_err(),
        "WebRTC single UDP media socket must remain actively bound while Service is running"
    );

    let offer_sdp = concat!(
        "v=0\r\n",
        "o=- 42 2 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0 1\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:0\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:app1\r\n",
        "a=ice-pwd:apppassword12345678901234\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:111 opus/48000/2\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 102\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:1\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:app1\r\n",
        "a=ice-pwd:apppassword12345678901234\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:102 H264/90000\r\n",
        "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
    );
    let mut sock = TcpStream::connect(("127.0.0.1", tcp_port)).await.unwrap();
    let req = format!(
        "POST /whip?app=live&stream=rtc_cam HTTP/1.1\r\nHost: 127.0.0.1:{tcp_port}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{offer_sdp}",
        offer_sdp.len()
    );
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let resp_text = String::from_utf8_lossy(&raw);
    let (head, answer_sdp) = resp_text.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("HTTP/1.1 201"),
        "expected 201 Created, got: {head}"
    );
    assert!(
        answer_sdp.contains(&format!("127.0.0.1 {udp_port} typ host")),
        "SDP Answer must advertise loopback Host Candidate on split udp_port {udp_port}:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains(&format!("203.0.113.10 {udp_port} typ host")),
        "SDP Answer must advertise configured public_ips Host Candidate on udp_port {udp_port}:\n{answer_sdp}"
    );

    let (st_kick, _) = http_request(
        api_port,
        "DELETE",
        "/api/streams/live/rtc_cam",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_kick, 200);

    svc.shutdown().await;
}

#[derive(Clone, Default)]
struct SharedMemWriter {
    buf: Arc<std::sync::Mutex<Vec<u8>>>,
}

struct MemGuard(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for MemGuard {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedMemWriter {
    type Writer = MemGuard;

    fn make_writer(&'a self) -> Self::Writer {
        MemGuard(Arc::clone(&self.buf))
    }
}

impl SharedMemWriter {
    fn take_string(&self) -> String {
        let mut guard = self.buf.lock().unwrap();
        let out = String::from_utf8_lossy(&guard).into_owned();
        guard.clear();
        out
    }
}

async fn http_request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, Vec<(String, String)>, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let payload = body.unwrap_or("");
    let mut hdrs = String::new();
    if let Some(t) = token {
        hdrs.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    for (k, v) in extra_headers {
        hdrs.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        hdrs.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{hdrs}Connection: close\r\n\r\n{payload}"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut parsed_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            parsed_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    (status, parsed_headers, resp_body.to_owned())
}

#[test]
fn log_config_backward_compatibility_and_validation() {
    // 1. Legacy [log] + [log.file] without new fields must stay 100% backward-compatible
    let legacy: Config = toml::from_str(
        r#"
        [rtmp]
        port = 19355

        [log]
        level = "debug"

        [log.file]
        enabled = true
        rotate = "hour"
        path = "./logs"
        "#,
    )
    .unwrap();
    legacy.validate().unwrap();
    let log_cfg = legacy.log.unwrap();
    assert_eq!(log_cfg.level, "debug");
    assert!(log_cfg.filter.is_none());
    assert_eq!(log_cfg.format, xiu::config::LogFormat::Text);
    assert!(log_cfg.console);
    let file_cfg = log_cfg.file.unwrap();
    assert!(file_cfg.enabled);
    assert_eq!(file_cfg.rotate, "hour");
    assert_eq!(file_cfg.max_files, 7);
    assert_eq!(file_cfg.prefix, "xiu");

    // 2. Extended [log] with JSON format, fine-grained filter, and "never" rotation
    let extended: Config = toml::from_str(
        r#"
        [rtmp]
        port = 19356

        [log]
        level = "info"
        filter = "info,rtmp=debug,[{stream=\"live/test\"}]=trace"
        format = "json"
        console = false

        [log.file]
        enabled = true
        rotate = "never"
        path = "/tmp/xiu-logs"
        max_files = 0
        prefix = "xiu-edge"
        "#,
    )
    .unwrap();
    extended.validate().unwrap();
    let ext_log = extended.log.unwrap();
    assert_eq!(ext_log.format, xiu::config::LogFormat::Json);
    assert!(!ext_log.console);
    assert_eq!(ext_log.file.as_ref().unwrap().max_files, 0);

    // 3. Invalid rotate mode, format, or broken EnvFilter syntax must be rejected
    assert!(
        toml::from_str::<Config>("[rtmp]\nport = 1935\n[log]\nformat = \"xml\"\n").is_err(),
        "unsupported log.format must fail TOML deserialization"
    );
    let bad_rotate: Config = toml::from_str(
        "[rtmp]\nport = 1935\n[log.file]\nenabled = true\nrotate = \"weekly\"\npath = \"./logs\"\n",
    )
    .unwrap();
    assert!(bad_rotate.validate().is_err());

    let bad_filter: Config =
        toml::from_str("[rtmp]\nport = 1935\n[log]\nfilter = \"info,[{stream=\"\n").unwrap();
    assert!(bad_filter.validate().is_err());
}

#[test]
fn tracing_cross_spawn_propagation_dynamic_record_json_and_hot_reload() {
    use commonlib::trace::TraceId;
    use tracing::Instrument;
    use xiu::config::LogFormat;

    let writer = SharedMemWriter::default();
    let (sub, reload_handle) =
        xiu::logger::build_writer_subscriber("info", LogFormat::Json, false, writer.clone())
            .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let expected_tid = TraceId::next();

    tracing::subscriber::with_default(sub, || {
        rt.block_on(async {
            // Find an unused closed port so Hub's async webhook worker deterministically logs a warn!
            let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let closed_port = probe.local_addr().unwrap().port();
            drop(probe);

            let hub = xiu_core::hub::Hub::with_webhooks(xiu_core::hub::WebhookConfig {
                on_play: Some(format!("http://127.0.0.1:{closed_port}/on_play")),
                timeout_ms: 200,
                ..Default::default()
            });

            let key = StreamKey::new("live", "demo").unwrap();
            let pub_guard = hub
                .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
                .await
                .unwrap();
            let gen = pub_guard.stream.generation;
            pub_guard
                .stream
                .ring
                .set_audio_config(AudioCodecConfig::Opus {
                    sample_rate: 48_000,
                    channels: 2,
                });

            let session_span = tracing::info_span!(
                parent: None,
                "session",
                trace_id = %expected_tid,
                proto = "rtmp",
                peer = "127.0.0.1:54321",
                stream = tracing::field::Empty,
                gen = tracing::field::Empty,
            );

            // Level-1 -> Level-2 nested tokio::spawn + dynamic Span::record + Hub webhook + detached audio_bridge
            let hub_clone = Arc::clone(&hub);
            let stream_arc = Arc::clone(&pub_guard.stream);
            let key_clone = key.clone();
            tokio::spawn(
                async move {
                    let cur = tracing::Span::current();
                    cur.record("stream", tracing::field::display(&key_clone));
                    cur.record("gen", gen);

                    // Debug must be filtered out while directive is "info"
                    tracing::debug!("debug_before_reload");

                    // Trigger shared audio_bridge from inside viewer's session span;
                    // bridge must get its OWN independent stream_job trace_id (not expected_tid!)
                    let base_reader = stream_arc
                        .ring
                        .subscribe(xiu_core::ring::LagPolicy::LiveSmooth { initial_gops: 1 });
                    let mut bridged_reader = stream_arc.upgrade_aac_reader(
                        base_reader,
                        xiu_core::ring::LagPolicy::LiveSmooth { initial_gops: 1 },
                        |_sr, _ch| {
                            Some((
                                Bytes::from_static(&[0x11, 0x90]),
                                48_000,
                                2,
                                |_pts: i64,
                                 _data: &[u8],
                                 out: &mut xiu_core::hub::BridgeAudioFrames| {
                                    tracing::info!("bridge_step_executed");
                                    out.push((0, Bytes::from_static(&[0xAA, 0xBB])));
                                },
                            ))
                        },
                    );
                    stream_arc.ring.push(Arc::new(MediaFrame {
                        dts_us: 0,
                        pts_us: 0,
                        payload: FramePayload::Audio {
                            codec: xiu_core::media::AudioCodec::Opus,
                            data: Bytes::from_static(&[0x01, 0x02]),
                        },
                    }));
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), bridged_reader.next_batch(8))
                            .await;
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), bridged_reader.next_batch(8))
                            .await;

                    let nested = tokio::spawn(
                        async move {
                            tracing::info!("nested_child_event");
                            hub_clone.notify_play(&key_clone, "rtmp", Some("127.0.0.1:54321"));
                        }
                        .instrument(tracing::Span::current()),
                    );
                    nested.await.unwrap();
                }
                .instrument(session_span.clone()),
            )
            .await
            .unwrap();

            // Wait briefly for the background webhook worker to fail connecting to closed_port and log warn!
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let current_logs = writer.buf.lock().unwrap().clone();
                if String::from_utf8_lossy(&current_logs).contains("webhook post failed") {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for async webhook warning log"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Hot-reload filter to enable debug ONLY for stream="live/demo" (including already-active spans!)
            let targeted_filter =
                xiu::logger::HotFilter::try_new("info,[{stream=\"live/demo\"}]=debug").unwrap();
            reload_handle.reload(targeted_filter).unwrap();

            let other_span = tracing::info_span!(
                parent: None,
                "session",
                trace_id = %TraceId::next(),
                proto = "rtmp",
                peer = "127.0.0.1:55555",
                stream = "live/other",
                gen = 99u64,
            );
            async {
                tracing::debug!("debug_other_stream_must_stay_muted");
            }
            .instrument(other_span)
            .await;

            async {
                tracing::debug!("debug_target_stream_after_reload");
            }
            .instrument(session_span)
            .await;

            drop(pub_guard);
        });
    });

    let output = writer.take_string();
    assert!(
        !output.contains("\x1b["),
        "JSON output must contain zero ANSI codes"
    );
    assert!(!output.contains("debug_before_reload"));
    assert!(!output.contains("debug_other_stream_must_stay_muted"));

    let mut saw_nested = false;
    let mut saw_webhook = false;
    let mut saw_bridge = false;
    let mut saw_targeted_debug = false;

    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("invalid JSON log line: {e}: {line}"));
        let msg = v["message"].as_str().unwrap_or("");
        let span = &v["span"];
        match msg {
            "nested_child_event" => {
                saw_nested = true;
                assert_eq!(span["name"], "session");
                assert_eq!(span["trace_id"], expected_tid.as_str());
                assert_eq!(span["proto"], "rtmp");
                assert_eq!(span["stream"], "live/demo");
                assert_eq!(span["gen"], 1);
            }
            m if m.starts_with("webhook post failed") => {
                saw_webhook = true;
                assert_eq!(
                    span["trace_id"],
                    expected_tid.as_str(),
                    "Hub background webhook worker must inherit caller session trace_id"
                );
                assert_eq!(span["stream"], "live/demo");
            }
            "bridge_step_executed" => {
                saw_bridge = true;
                assert_eq!(span["name"], "stream_job");
                assert_eq!(span["job"], "audio_bridge");
                assert_eq!(span["stream"], "live/demo");
                assert_eq!(span["gen"], 1);
                let bridge_tid = span["trace_id"].as_str().unwrap();
                assert_ne!(
                    bridge_tid,
                    expected_tid.as_str(),
                    "shared audio_bridge stream_job must not inherit first viewer's trace_id"
                );
                assert_eq!(bridge_tid.len(), 16);
            }
            "debug_target_stream_after_reload" => {
                saw_targeted_debug = true;
                assert_eq!(span["trace_id"], expected_tid.as_str());
                assert_eq!(span["stream"], "live/demo");
            }
            _ => {}
        }
    }

    assert!(
        saw_nested,
        "missing nested_child_event in JSON logs:\n{output}"
    );
    assert!(
        saw_webhook,
        "missing webhook post failed in JSON logs:\n{output}"
    );
    assert!(
        saw_bridge,
        "missing bridge_step_executed in JSON logs:\n{output}"
    );
    assert!(
        saw_targeted_debug,
        "missing debug_target_stream_after_reload after reload:\n{output}"
    );
}

#[test]
fn non_blocking_file_appender_zero_ansi_and_rtmp_httpflv_trace_e2e() {
    let dir = TempDir::new("nonblocking-log");
    let file_cfg = xiu::config::LogFile {
        enabled: true,
        rotate: String::from("never"),
        path: dir.path().to_string_lossy().into_owned(),
        max_files: 3,
        prefix: String::from("xiu-sample"),
    };

    let (nb_writer, file_guard) = xiu::logger::build_non_blocking_file(&file_cfg).unwrap();
    let (sub, _reload) = xiu::logger::build_writer_subscriber(
        "debug",
        xiu::config::LogFormat::Text,
        false,
        nb_writer,
    )
    .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    tracing::subscriber::with_default(sub, || {
        rt.block_on(async {
            let hub = xiu_core::hub::Hub::new();
            let flv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let flv_port = flv_listener.local_addr().unwrap().port();
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let auth = Some(commonlib::auth::Auth::new(
                String::new(),
                String::from("topsecret"),
                None,
                commonlib::auth::AuthAlgorithm::Simple,
                commonlib::auth::AuthType::Pull,
            ));

            let hub_srv = Arc::clone(&hub);
            let srv_task = tokio::spawn(async move {
                let _ = httpflv::server::serve_listener_with_options(
                    flv_listener,
                    hub_srv,
                    auth,
                    false,
                    shutdown_rx,
                )
                .await;
            });

            // 1. Valid X-Trace-Id header -> auth rejection logs inside session span with custom trace_id & dynamic stream
            let mut c1 = TcpStream::connect(("127.0.0.1", flv_port)).await.unwrap();
            c1.write_all(
                format!(
                    "GET /live/missing_one.flv HTTP/1.1\r\nHost: 127.0.0.1:{flv_port}\r\nX-Trace-Id: upstream-trace_001\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let mut resp1 = Vec::new();
            c1.read_to_end(&mut resp1).await.unwrap();
            assert!(String::from_utf8_lossy(&resp1).starts_with("HTTP/1.1 401"));

            // 2. Malicious X-Trace-Id header with ANSI escape -> sanitized to 16-hex fallback TraceId
            let mut c2 = TcpStream::connect(("127.0.0.1", flv_port)).await.unwrap();
            c2.write_all(
                format!(
                    "GET /live/bad_hdr.flv HTTP/1.1\r\nHost: 127.0.0.1:{flv_port}\r\nX-Trace-Id: evil;inject\x1b[31m\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let mut resp2 = Vec::new();
            c2.read_to_end(&mut resp2).await.unwrap();
            assert!(String::from_utf8_lossy(&resp2).starts_with("HTTP/1.1 401"));

            let _ = shutdown_tx.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
        });
    });

    // Dropping WorkerGuard must flush all background queued log bytes synchronously
    drop(file_guard);

    let log_path = dir.path().join("xiu-sample.log");
    let disk_text = std::fs::read_to_string(&log_path)
        .expect("RollingFileAppender must create and flush xiu-sample.log on WorkerGuard drop");
    assert!(!disk_text.is_empty(), "flushed log file must not be empty");
    assert!(
        !disk_text.contains('\x1b'),
        "file log output must contain zero ANSI escape sequences:\n{disk_text}"
    );
    assert!(
        disk_text.contains("Httpflv server listening"),
        "expected HTTP-FLV startup log in file:\n{disk_text}"
    );
    assert!(
        disk_text.contains("upstream-trace_001") && disk_text.contains("live/missing_one"),
        "expected validated X-Trace-Id and recorded stream key in flushed file:\n{disk_text}"
    );
    assert!(
        disk_text.contains("live/bad_hdr") && !disk_text.contains("evil;inject"),
        "untrusted X-Trace-Id characters must be replaced by internal TraceId:\n{disk_text}"
    );
}

#[tokio::test]
async fn api_log_hot_reload_validation_and_x_trace_id_echo() {
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_port = api_listener.local_addr().unwrap().port();
    let token = "log-admin-secret";
    let hub = xiu_core::hub::Hub::new();
    let rtsp_pulls =
        xrtsp::relay::pull_client_manager::RtspPullClientManager::new(Arc::clone(&hub));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let state = xiu::api::ApiState {
        hub,
        rtsp_pulls,
        token: Some(Arc::from(token)),
    };
    let srv_task = tokio::spawn(async move {
        let _ = xiu::api::serve_listener(api_listener, state, shutdown_rx).await;
    });

    // 1. Unauthenticated access to /api/log must return 401 and still echo sanitized x-trace-id
    let (st_unauth, hdrs_unauth, _) = http_request_with_headers(
        api_port,
        "GET",
        "/api/log",
        None,
        &[("X-Trace-Id", "audit-unauth-01")],
        None,
    )
    .await;
    assert_eq!(st_unauth, 401);
    assert_eq!(
        hdrs_unauth
            .iter()
            .find(|(k, _)| k == "x-trace-id")
            .map(|(_, v)| v.as_str()),
        Some("audit-unauth-01")
    );

    // 2. Untrusted X-Trace-Id must be sanitized to 16-hex internal TraceId in response header
    let (st_sanitized, hdrs_sanitized, _) = http_request_with_headers(
        api_port,
        "GET",
        "/api/log",
        Some(token),
        &[("X-Trace-Id", "bad value;with spaces!")],
        None,
    )
    .await;
    assert_eq!(st_sanitized, 200);
    let echoed_tid = hdrs_sanitized
        .iter()
        .find(|(k, _)| k == "x-trace-id")
        .map(|(_, v)| v.as_str())
        .expect("x-trace-id header must be present");
    assert_eq!(echoed_tid.len(), 16);
    assert!(echoed_tid
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

    // 3. Valid PUT /api/log updates active filter immediately
    let new_directive = "info,[{stream=\"live/hot_debug\"}]=debug";
    let put_body = serde_json::json!({ "filter": new_directive }).to_string();
    let (st_put, hdrs_put, body_put) = http_request_with_headers(
        api_port,
        "PUT",
        "/api/log",
        Some(token),
        &[("X-Trace-Id", "ops-hot-reload.1")],
        Some(&put_body),
    )
    .await;
    assert_eq!(st_put, 200);
    assert_eq!(
        hdrs_put
            .iter()
            .find(|(k, _)| k == "x-trace-id")
            .map(|(_, v)| v.as_str()),
        Some("ops-hot-reload.1")
    );
    let put_json: serde_json::Value = serde_json::from_str(&body_put).unwrap();
    assert_eq!(put_json["filter"], new_directive);

    let (st_get, _, body_get) =
        http_request_with_headers(api_port, "GET", "/api/log", Some(token), &[], None).await;
    assert_eq!(st_get, 200);
    let get_json: serde_json::Value = serde_json::from_str(&body_get).unwrap();
    assert_eq!(get_json["filter"], new_directive);

    // 4. Invalid EnvFilter syntax or empty directive must return 400 Bad Request without corrupting current filter
    for invalid in ["", "   ", "info,[{stream="] {
        let bad_body = serde_json::json!({ "filter": invalid }).to_string();
        let (st_bad, _, _) = http_request_with_headers(
            api_port,
            "PUT",
            "/api/log",
            Some(token),
            &[],
            Some(&bad_body),
        )
        .await;
        assert_eq!(
            st_bad, 400,
            "invalid filter {invalid:?} must be rejected with 400"
        );
    }

    let (_, _, body_after_bad) =
        http_request_with_headers(api_port, "GET", "/api/log", Some(token), &[], None).await;
    let after_json: serde_json::Value = serde_json::from_str(&body_after_bad).unwrap();
    assert_eq!(after_json["filter"], new_directive);

    // Restore default "info" filter cleanly
    let reset_body = serde_json::json!({ "filter": "info" }).to_string();
    let (st_reset, _, _) = http_request_with_headers(
        api_port,
        "PUT",
        "/api/log",
        Some(token),
        &[],
        Some(&reset_body),
    )
    .await;
    assert_eq!(st_reset, 200);

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
}

#[tokio::test]
async fn management_api_open_mode_filters_streams_and_rejects_invalid_requests() {
    let hub = xiu_core::hub::Hub::new();
    let rtsp_pulls = xrtsp::relay::pull_client_manager::RtspPullClientManager::new(hub.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown, rx) = tokio::sync::watch::channel(false);
    let state = xiu::api::ApiState {
        hub: hub.clone(),
        rtsp_pulls,
        token: None,
    };
    let task = tokio::spawn(xiu::api::serve_listener(listener, state, rx));
    let _live = hub
        .publish(StreamKey::new("live", "cam").unwrap(), "rtmp", 8, None)
        .await
        .unwrap();
    let _other = hub
        .publish(StreamKey::new("remote", "cam").unwrap(), "rtsp", 8, None)
        .await
        .unwrap();
    let (code, health) = http_request(port, "GET", "/healthz", None, None).await;
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&health).unwrap()["status"],
        "ok"
    );
    let (code, list) = http_request(port, "GET", "/api/streams?app=live", None, None).await;
    assert_eq!(code, 200);
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list["streams"].as_array().unwrap().len(), 1);
    assert_eq!(list["streams"][0]["app"], "live");

    for (method, path, status) in [
        ("GET", "/api/streams/live/bad%20name", 400),
        ("DELETE", "/api/streams/live/bad%20name", 400),
        ("DELETE", "/api/streams/live/missing", 404),
        ("DELETE", "/api/relays/rtsp-pull/missing", 404),
    ] {
        let (code, body) = http_request(port, method, path, None, None).await;
        assert_eq!(code, status, "{body}");
        assert!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["error"].is_string());
    }
    let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
    for (id, stream, status) in [
        ("local", "bad name", 400),
        (" ", "cam", 400),
        ("local", "pulled", 201),
        ("local", "pulled", 409),
    ] {
        let request = serde_json::json!({"id":id,"app":"live","stream":stream,"server_address": source.local_addr().unwrap().to_string()});
        let (code, body) = http_request(
            port,
            "POST",
            "/api/relays/rtsp-pull",
            None,
            Some(&request.to_string()),
        )
        .await;
        assert_eq!(code, status, "{body}");
    }
    assert_eq!(
        http_request(port, "DELETE", "/api/relays/rtsp-pull/local", None, None)
            .await
            .0,
        200
    );
    drop(shutdown);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn span_rules_apply_to_existing_spans_after_reload() {
    use xiu::{
        config::LogFormat,
        logger::{build_writer_subscriber, HotFilter},
    };
    let writer = SharedMemWriter::default();
    let (sub, reload) =
        build_writer_subscriber("info", LogFormat::Text, false, writer.clone()).unwrap();
    tracing::subscriber::with_default(sub, || {
        let span = tracing::info_span!(
            "session",
            stream = "pending",
            active = false,
            offset = -1i64
        );
        let _entered = span.enter();
        span.record("stream", "live");
        span.record("active", true);
        let rules = "info,[other]=debug,elsewhere[session]=trace,video[session{stream=live}]=debug";
        reload.reload(HotFilter::try_new(rules).unwrap()).unwrap();
        tracing::debug!(target:"video","active stream");
        tracing::trace!(target:"video","not enabled");
        tracing::debug!(target:"audio","not enabled");
        span.record("stream", "closed");
        tracing::debug!(target:"video","closed stream");
        let logs = writer.take_string();
        assert!(logs.contains("active stream"), "{logs}");
        assert!(
            !logs.contains("not enabled") && !logs.contains("closed stream"),
            "{logs}"
        );
    });
}
