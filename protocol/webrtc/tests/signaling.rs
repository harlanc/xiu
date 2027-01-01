use commonlib::auth::{Auth, AuthAlgorithm, AuthType};
use rtc::peer_connection::sdp::RTCSessionDescription;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::watch,
    time::timeout,
};
use xiu_core::{hub::Hub, media::StreamKey};
use xwebrtc::{
    extract_ice_credentials, webrtc::WebRTCServer, whep::start_whep, whip::start_whip,
    SharedWebRtcContext, WebRtcServerConfig,
};

const BASE: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
const VIDEO: &str = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 H264/90000\r\n";

async fn exchange(addr: SocketAddr, request: &str) -> String {
    timeout(Duration::from_secs(5), async {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        socket.write_all(request.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .expect("signaling response timed out")
}

async fn check(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    headers: &str,
    expected: u16,
) {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    );
    let response = exchange(addr, &request).await;
    assert_eq!(
        response.split_whitespace().nth(1),
        Some(expected.to_string().as_str()),
        "{method} {path}: {response}"
    );
}

#[tokio::test]
async fn signaling_routes_validate_requests_before_allocating_sessions() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (tx, rx) = watch::channel(false);
    let hub = Hub::new();
    let auth = Auth::new(
        String::new(),
        "watch".into(),
        Some("publish".into()),
        AuthAlgorithm::Simple,
        AuthType::Both,
    );
    let server = tokio::spawn(WebRTCServer::serve(
        tcp,
        udp,
        vec![],
        hub.clone(),
        Some(auth),
        rx,
    ));
    for (method, path, status) in [
        ("OPTIONS", "/whip", 204),
        ("PUT", "/whep", 405),
        ("PATCH", "/whip", 204),
        ("PATCH", "/whep/0123456789abcdef", 404),
        ("DELETE", "/whip/0123456789abcdef", 200),
        ("GET", "/?app=..", 400),
        ("GET", "/publish?stream=.", 400),
        ("GET", "/../test", 400),
        ("GET", "/live/../publish", 400),
        ("POST", "/unknown", 400),
        ("POST", "/a/b", 400),
        ("POST", "/whip/../demo", 400),
        ("POST", "/live/demo/whep", 401),
        ("POST", "/whip/live/demo", 401),
        ("POST", "/live/demo/whep?token=watch", 400),
    ] {
        check(addr, method, path, "", "", status).await;
    }
    let header = "Authorization: Bearer publish\r\nX-Request-Id: fixture\r\n";
    let path = "/whip/live/demo";
    check(addr, "POST", path, "invalid", header, 400).await;
    check(addr, "POST", path, BASE, header, 400).await;
    let active = format!("{BASE}{VIDEO}");
    check(
        addr,
        "POST",
        "/whep/live/demo?token=watch",
        &active,
        "",
        404,
    )
    .await;
    let key = StreamKey::new("live", "demo").unwrap();
    assert!(hub.get(&key).is_none());
    let _guard = hub.publish(key, "fixture", 64, None).await.unwrap();
    check(addr, "POST", path, &active, header, 409).await;
    for req in [
        "POST /whip",
        "POST /whip HTTP/1.1\r\nContent-Length: -1\r\n\r\n",
        "POST /whip HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
        "POST /whip HTTP/1.1\r\nContent-Length: 7\r\n\r\na",
    ] {
        assert!(exchange(addr, req).await.is_empty());
    }
    tx.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn listener_configuration_reports_bind_errors() {
    let hub = Hub::new();
    let bad = WebRTCServer::new("invalid".into(), hub.clone(), None)
        .run()
        .await
        .unwrap_err();
    assert_eq!(bad.kind(), std::io::ErrorKind::InvalidInput);
    let http: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let blocked = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let config = WebRtcServerConfig::single_port(http)
        .with_udp_addr(blocked.local_addr().unwrap())
        .with_public_ips(vec![http.ip()]);
    let err = WebRTCServer::with_config(config, hub, None)
        .run()
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
}

#[tokio::test]
async fn udp_mux_rejects_duplicates_and_shutdown_closes_live_sessions() {
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap());
    let public = "192.0.2.42".parse().unwrap();
    let ctx = SharedWebRtcContext::new(socket.clone(), vec![public, public]).unwrap();
    let mux = ctx.mux();
    assert_eq!(mux.bind_addr(), socket.local_addr().unwrap());
    assert!(Arc::ptr_eq(mux.socket(), &socket));
    let local = "192.0.2.55".parse().unwrap();
    let candidates = mux.host_candidates_for(Some(local));
    for ip in [public, local] {
        assert_eq!(candidates.iter().filter(|a| a.ip() == ip).count(), 1);
    }
    let register =
        |name: &str| mux.register_session(name.into(), "password".into(), candidates.clone());
    assert!(register("!").is_err());
    assert!(mux
        .register_session("test".into(), "password".into(), Default::default())
        .is_err());
    let (handle, mut rx) = register("test").unwrap();
    assert!(Arc::ptr_eq(handle.socket(), &socket));
    assert_eq!(
        register("test").err().unwrap().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(mux.active_session_count(), 1);
    mux.close();
    mux.close();
    assert!(rx.recv().await.is_none());
    drop(handle);
    assert_eq!(mux.active_session_count(), 0);
    assert_eq!(
        register("other").err().unwrap().kind(),
        std::io::ErrorKind::BrokenPipe
    );
}

#[tokio::test]
async fn offer_credentials_and_inactive_media() {
    let offer = |s: String| RTCSessionDescription::offer(s).unwrap();
    let desc = offer(format!(
        "{BASE}a=ice-ufrag:session\r\na=ice-pwd:password\r\n{VIDEO}a=ice-ufrag:media\r\n"
    ));
    assert_eq!(
        extract_ice_credentials(&desc).unwrap(),
        ("session".into(), "password".into())
    );
    let empty = offer(BASE.into());
    assert!(extract_ice_credentials(&empty).is_err());
    let ctx = SharedWebRtcContext::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        vec![],
    )
    .unwrap();
    let hub = Hub::new();
    let key = StreamKey::new("live", "empty").unwrap();
    assert!(
        start_whip(&hub, &ctx, key.clone(), empty, None, None, || {})
            .await
            .is_err()
    );
    let inactive = offer(format!("{BASE}{VIDEO}a=inactive\r\n"));
    assert!(start_whep(&hub, &ctx, key, inactive, None, None, || {})
        .await
        .is_err());
    assert_eq!(ctx.mux().active_session_count(), 0);
    ctx.mux().close();
}

fn video_offer(direction: &str, codec: &str, fmtp: &str) -> RTCSessionDescription {
    let fingerprint = vec!["AB"; 32].join(":");
    RTCSessionDescription::offer(format!(
        "{BASE}a=group:BUNDLE 0\r\na=setup:passive\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na={direction}\r\na=rtcp-mux\r\na=ice-ufrag:test\r\na=ice-pwd:testingsecret12345678901234\r\na=fingerprint:sha-256 {fingerprint}\r\na=setup:passive\r\na=rtpmap:96 {codec}/90000\r\na=fmtp:96 {fmtp}\r\n"
    )).unwrap()
}

#[tokio::test]
async fn whip_imports_sprop_before_first_rtp_and_releases_publication() {
    use xiu_core::media::VideoCodecConfig;
    let hub = Hub::new();
    let key = StreamKey::new("live", "camera").unwrap();
    let ctx = SharedWebRtcContext::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        vec![],
    )
    .unwrap();
    let desc = video_offer("sendonly","H264","packetization-mode=1;profile-level-id=42e01f;sprop-parameter-sets=Z0IAH5WoFAFuQA==,aM4G4g==");
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (answer, session) = start_whip(&hub, &ctx, key.clone(), desc, None, None, move || {
        let _ = tx.send(());
    })
    .await
    .unwrap();
    assert!(answer.sdp.contains("a=setup:active"));
    let stream = hub.get(&key).unwrap();
    let catalog = stream.ring.tracks.load_full();
    let Some(VideoCodecConfig::H264 { sps, pps, .. }) = catalog.video.as_deref() else {
        panic!("missing H.264 parameters")
    };
    assert_eq!((sps[0], pps[0]), (0x67, 0x68));
    session.close().await;
    timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert!(hub.get(&key).is_none());
    ctx.mux().close();
}

#[tokio::test]
async fn whep_waits_for_hevc_catalog_and_negotiates_video_only() {
    use bytes::Bytes;
    use xiu_core::media::VideoCodecConfig;
    let hub = Hub::new();
    let key = StreamKey::new("live", "hevc").unwrap();
    let ctx = SharedWebRtcContext::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        vec![],
    )
    .unwrap();
    let guard = hub.publish(key.clone(), "fixture", 64, None).await.unwrap();
    let offer = video_offer("recvonly", "H265", "profile-id=1;tier-flag=0;level-id=93");
    let setup = start_whep(&hub, &ctx, key, offer, None, None, || {});
    let publish = async {
        tokio::task::yield_now().await;
        guard.stream.ring.set_video_config(VideoCodecConfig::H265 {
            vps: Bytes::from_static(&[64, 1]),
            sps: Bytes::from_static(&[66, 1]),
            pps: Bytes::from_static(&[68, 1]),
            width: 640,
            height: 360,
        });
    };
    let (result, ()) = tokio::join!(biased;setup,publish);
    let (answer, session) = result.unwrap();
    assert!(
        answer.sdp.to_uppercase().contains("H265/90000"),
        "{}",
        answer.sdp
    );
    session.close().await;
    ctx.mux().close();
}
