use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use xiu::api::redact_endpoint;
use xiu::config::Config;
use xiu::service::Service;
use xiu_core::media::{
    AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::DEFAULT_RING_CAPACITY;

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
