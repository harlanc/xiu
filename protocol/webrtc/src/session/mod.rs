use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use commonlib::auth::{Auth, SecretCarrier};
use http::StatusCode;
use parking_lot::Mutex;
use rand::RngExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;

use xiu_core::hub::{Hub, HubError};
use xiu_core::media::StreamKey;

use crate::errors::WebRTCError;
use crate::web_ui::{render_publish_html, render_watch_html};
use crate::whep::{start_whep, WhepHandle};
use crate::whip::{start_whip, WhipHandle};

const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_SDP_BODY_BYTES: usize = 256 * 1024;

pub enum ActiveWebRtcSession {
    Whip(Arc<WhipHandle>),
    Whep(Arc<WhepHandle>),
}

impl ActiveWebRtcSession {
    pub fn peer_connection(&self) -> Arc<RTCPeerConnection> {
        match self {
            Self::Whip(h) => Arc::clone(&h.peer_connection),
            Self::Whep(h) => Arc::clone(&h.peer_connection),
        }
    }

    pub async fn close(self) {
        match self {
            Self::Whip(h) => h.close().await,
            Self::Whep(h) => h.close().await,
        }
    }
}

pub type SessionRegistry = Arc<Mutex<HashMap<String, ActiveWebRtcSession>>>;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum EndpointKind {
    Whip,
    Whep,
}

impl EndpointKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Whip => "whip",
            Self::Whep => "whep",
        }
    }
}

struct ParsedSignalingRequest {
    method: String,
    path: String,
    query: Option<String>,
    query_pairs: HashMap<String, String>,
    auth_header: Option<String>,
    body: String,
}

pub async fn handle_http_connection(
    tcp_stream: TcpStream,
    remote_addr: SocketAddr,
    hub: Arc<Hub>,
    sessions: SessionRegistry,
    auth: Option<Auth>,
) -> Result<(), WebRTCError> {
    let _ = tcp_stream.set_nodelay(true);
    let (mut read_half, mut write_half) = tcp_stream.into_split();

    let req = read_http_request(&mut read_half, &mut write_half).await?;
    let method = req.method.as_str();

    if method.eq_ignore_ascii_case("OPTIONS") {
        write_http_response(&mut write_half, StatusCode::NO_CONTENT, &[], "").await?;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("GET") {
        serve_get_request(&mut write_half, &req.path, &req.query_pairs).await?;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("PATCH") {
        if let Some(sid) = extract_session_id(&req) {
            let pc = sessions.lock().get(&sid).map(|s| s.peer_connection());
            let Some(pc) = pc else {
                write_http_response(&mut write_half, StatusCode::NOT_FOUND, &[], "not found")
                    .await?;
                return Ok(());
            };
            apply_trickle_ice_candidates(&pc, &req.body).await;
            let etag = format!("\"{sid}\"");
            write_http_response(
                &mut write_half,
                StatusCode::NO_CONTENT,
                &[("ETag", etag.as_str())],
                "",
            )
            .await?;
            return Ok(());
        }
        write_http_response(&mut write_half, StatusCode::NO_CONTENT, &[], "").await?;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("DELETE") {
        if let Some(sid) = extract_session_id(&req) {
            let removed = sessions.lock().remove(&sid);
            if let Some(active) = removed {
                active.close().await;
            }
        }
        write_http_response(&mut write_half, StatusCode::OK, &[], "").await?;
        return Ok(());
    }

    if !method.eq_ignore_ascii_case("POST") {
        write_http_response(&mut write_half, StatusCode::METHOD_NOT_ALLOWED, &[], "").await?;
        return Ok(());
    }

    let Some((endpoint, app, stream)) = resolve_endpoint_and_stream(&req.path, &req.query_pairs)
    else {
        write_http_response(&mut write_half, StatusCode::BAD_REQUEST, &[], "bad path").await?;
        return Ok(());
    };

    let key = match StreamKey::new(&app, &stream) {
        Ok(k) => k,
        Err(_) => {
            write_http_response(&mut write_half, StatusCode::BAD_REQUEST, &[], "invalid key")
                .await?;
            return Ok(());
        }
    };

    if let Some(auth_cfg) = &auth {
        let carrier = req
            .auth_header
            .clone()
            .map(SecretCarrier::Bearer)
            .or_else(|| req.query.clone().map(SecretCarrier::Query));
        let is_pull = endpoint == EndpointKind::Whep;
        if auth_cfg.authenticate(&stream, &carrier, is_pull).is_err() {
            write_http_response(
                &mut write_half,
                StatusCode::UNAUTHORIZED,
                &[],
                "unauthorized",
            )
            .await?;
            return Ok(());
        }
    }

    if req.body.trim().is_empty() {
        write_http_response(&mut write_half, StatusCode::BAD_REQUEST, &[], "empty sdp").await?;
        return Ok(());
    }

    let offer = match RTCSessionDescription::offer(req.body) {
        Ok(o) => o,
        Err(_) => {
            write_http_response(&mut write_half, StatusCode::BAD_REQUEST, &[], "invalid sdp")
                .await?;
            return Ok(());
        }
    };

    let session_id = format!("{:032x}", rand::rng().random::<u128>());
    let location = format!(
        "/{}?app={}&stream={}&session_id={}",
        endpoint.as_str(),
        key.app(),
        key.stream(),
        session_id
    );
    let remote_str = remote_addr.to_string();

    let sessions_cleanup = Arc::clone(&sessions);
    let sid_cleanup = session_id.clone();
    let on_closed = move || {
        sessions_cleanup.lock().remove(&sid_cleanup);
    };

    let sdp_result = match endpoint {
        EndpointKind::Whip => {
            match start_whip(&hub, key, offer, Some(&remote_str), on_closed).await {
                Ok((answer, handle)) => {
                    sessions
                        .lock()
                        .insert(session_id.clone(), ActiveWebRtcSession::Whip(handle));
                    Ok(answer.sdp)
                }
                Err(e) => Err(e),
            }
        }
        EndpointKind::Whep => match start_whep(&hub, key, offer, Some(remote_str), on_closed).await
        {
            Ok((answer, handle)) => {
                sessions
                    .lock()
                    .insert(session_id.clone(), ActiveWebRtcSession::Whep(handle));
                Ok(answer.sdp)
            }
            Err(e) => Err(e),
        },
    };

    match sdp_result {
        Ok(answer_sdp) => {
            let etag = format!("\"{session_id}\"");
            let headers = [
                ("Content-Type", "application/sdp"),
                ("Location", location.as_str()),
                ("ETag", etag.as_str()),
            ];
            write_http_response(&mut write_half, StatusCode::CREATED, &headers, &answer_sdp)
                .await?;
        }
        Err(WebRTCError::StreamNotFound) => {
            write_http_response(&mut write_half, StatusCode::NOT_FOUND, &[], "not found").await?;
        }
        Err(WebRTCError::Hub(HubError::AlreadyPublished(_))) => {
            write_http_response(
                &mut write_half,
                StatusCode::CONFLICT,
                &[],
                "already published",
            )
            .await?;
        }
        Err(WebRTCError::Hub(HubError::AdmissionDenied(_))) => {
            write_http_response(&mut write_half, StatusCode::FORBIDDEN, &[], "forbidden").await?;
        }
        Err(WebRTCError::BadRequest(msg)) => {
            write_http_response(&mut write_half, StatusCode::BAD_REQUEST, &[], msg).await?;
        }
        Err(err) => {
            log::error!("webrtc {} error: {err}", endpoint.as_str());
            write_http_response(
                &mut write_half,
                StatusCode::SERVICE_UNAVAILABLE,
                &[],
                "webrtc error",
            )
            .await?;
        }
    }

    Ok(())
}

fn resolve_endpoint_and_stream(
    path: &str,
    query_pairs: &HashMap<String, String>,
) -> Option<(EndpointKind, String, String)> {
    let segments: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match segments.as_slice() {
        [ep] => {
            let kind = parse_endpoint_segment(ep)?;
            let app = query_pairs.get("app")?.clone();
            let stream = query_pairs.get("stream")?.clone();
            Some((kind, app, stream))
        }
        [ep, app, stream] if parse_endpoint_segment(ep).is_some() => {
            let kind = parse_endpoint_segment(ep)?;
            Some((kind, (*app).to_owned(), (*stream).to_owned()))
        }
        [app, stream, ep] if parse_endpoint_segment(ep).is_some() => {
            let kind = parse_endpoint_segment(ep)?;
            Some((kind, (*app).to_owned(), (*stream).to_owned()))
        }
        _ => None,
    }
}

fn parse_endpoint_segment(seg: &str) -> Option<EndpointKind> {
    if seg.eq_ignore_ascii_case("whip") {
        Some(EndpointKind::Whip)
    } else if seg.eq_ignore_ascii_case("whep") {
        Some(EndpointKind::Whep)
    } else {
        None
    }
}

fn extract_session_id(req: &ParsedSignalingRequest) -> Option<String> {
    if let Some(sid) = req.query_pairs.get("session_id") {
        return Some(sid.clone());
    }
    req.path
        .trim_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| s.len() >= 16)
        .map(str::to_owned)
}

async fn apply_trickle_ice_candidates(pc: &RTCPeerConnection, sdp_frag: &str) {
    let mut current_mid: Option<String> = None;
    for raw_line in sdp_frag.lines() {
        let line = raw_line.trim();
        if let Some(mid) = line.strip_prefix("a=mid:") {
            current_mid = Some(mid.trim().to_owned());
            continue;
        }
        let cand_line = line
            .strip_prefix("a=candidate:")
            .map(|rest| format!("candidate:{rest}"))
            .or_else(|| line.starts_with("candidate:").then(|| line.to_owned()));
        if let Some(candidate) = cand_line {
            let init = RTCIceCandidateInit {
                candidate,
                sdp_mid: current_mid.clone(),
                ..Default::default()
            };
            if let Err(err) = pc.add_ice_candidate(init).await {
                log::debug!("webrtc trickle ice candidate ignored: {err}");
            }
        }
    }
}

async fn serve_get_request(
    write_half: &mut OwnedWriteHalf,
    path: &str,
    query_pairs: &HashMap<String, String>,
) -> Result<(), WebRTCError> {
    match path {
        "/" | "/index.html" => {
            let app = query_pairs.get("app").map(String::as_str).unwrap_or("live");
            let stream = query_pairs
                .get("stream")
                .map(String::as_str)
                .unwrap_or("test");
            if StreamKey::new(app, stream).is_err() {
                write_http_response(
                    write_half,
                    StatusCode::BAD_REQUEST,
                    &[("Content-Type", "text/plain; charset=utf-8")],
                    "invalid stream path",
                )
                .await?;
                return Ok(());
            }
            let body = render_watch_html(app, stream);
            write_http_response(
                write_half,
                StatusCode::OK,
                &[
                    ("Content-Type", "text/html; charset=utf-8"),
                    ("Cache-Control", "no-store"),
                ],
                &body,
            )
            .await?;
            return Ok(());
        }
        "/publish" => {
            let app = query_pairs.get("app").map(String::as_str).unwrap_or("live");
            let stream = query_pairs
                .get("stream")
                .map(String::as_str)
                .unwrap_or("test");
            if StreamKey::new(app, stream).is_err() {
                write_http_response(
                    write_half,
                    StatusCode::BAD_REQUEST,
                    &[("Content-Type", "text/plain; charset=utf-8")],
                    "invalid stream path",
                )
                .await?;
                return Ok(());
            }
            let body = render_publish_html(app, stream);
            write_http_response(
                write_half,
                StatusCode::OK,
                &[
                    ("Content-Type", "text/html; charset=utf-8"),
                    ("Cache-Control", "no-store"),
                ],
                &body,
            )
            .await?;
            return Ok(());
        }
        _ => {}
    }

    let segments: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match segments.as_slice() {
        [app, stream] => {
            if StreamKey::new(app, stream).is_err() {
                write_http_response(
                    write_half,
                    StatusCode::BAD_REQUEST,
                    &[("Content-Type", "text/plain; charset=utf-8")],
                    "invalid stream path",
                )
                .await?;
                return Ok(());
            }
            let body = render_watch_html(app, stream);
            write_http_response(
                write_half,
                StatusCode::OK,
                &[
                    ("Content-Type", "text/html; charset=utf-8"),
                    ("Cache-Control", "no-store"),
                ],
                &body,
            )
            .await
        }
        [app, stream, "publish"] => {
            if StreamKey::new(app, stream).is_err() {
                write_http_response(
                    write_half,
                    StatusCode::BAD_REQUEST,
                    &[("Content-Type", "text/plain; charset=utf-8")],
                    "invalid stream path",
                )
                .await?;
                return Ok(());
            }
            let body = render_publish_html(app, stream);
            write_http_response(
                write_half,
                StatusCode::OK,
                &[
                    ("Content-Type", "text/html; charset=utf-8"),
                    ("Cache-Control", "no-store"),
                ],
                &body,
            )
            .await
        }
        _ => write_http_response(write_half, StatusCode::NOT_FOUND, &[], "not found").await,
    }
}

async fn read_http_request(
    read_half: &mut OwnedReadHalf,
    write_half: &mut OwnedWriteHalf,
) -> Result<ParsedSignalingRequest, WebRTCError> {
    let mut buf = Vec::with_capacity(2048);
    let mut scratch = [0u8; 2048];

    let read_fut = async {
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > MAX_HEADER_BYTES {
                return Err(WebRTCError::BadRequest("http header too large"));
            }
            let n = read_half.read(&mut scratch).await?;
            if n == 0 {
                return Err(WebRTCError::BadRequest("unexpected eof in http header"));
            }
            buf.extend_from_slice(&scratch[..n]);
        };

        let header_str = std::str::from_utf8(&buf[..header_end])?;
        let mut lines = header_str.split("\r\n");
        let req_line = lines
            .next()
            .ok_or(WebRTCError::BadRequest("missing request line"))?;
        let mut req_parts = req_line.split_whitespace();
        let method = req_parts
            .next()
            .ok_or(WebRTCError::BadRequest("missing method"))?
            .to_owned();
        let target = req_parts
            .next()
            .ok_or(WebRTCError::BadRequest("missing target"))?
            .to_owned();

        let mut content_length = 0usize;
        let mut auth_header = None;
        let mut expect_continue = false;
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v
                        .parse::<usize>()
                        .map_err(|_| WebRTCError::BadRequest("invalid content-length"))?;
                } else if k.eq_ignore_ascii_case("authorization") {
                    auth_header = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("expect") && v.eq_ignore_ascii_case("100-continue")
                {
                    expect_continue = true;
                }
            }
        }

        if content_length > MAX_SDP_BODY_BYTES {
            return Err(WebRTCError::BadRequest("sdp body too large"));
        }

        if expect_continue && buf.len() < header_end + content_length {
            write_half
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await?;
            write_half.flush().await?;
        }

        let total_needed = header_end + content_length;
        while buf.len() < total_needed {
            let n = read_half.read(&mut scratch).await?;
            if n == 0 {
                return Err(WebRTCError::BadRequest("unexpected eof in http body"));
            }
            buf.extend_from_slice(&scratch[..n]);
        }

        let body = std::str::from_utf8(&buf[header_end..total_needed])?.to_owned();
        let (raw_path, raw_query) = match target.split_once('?') {
            Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
            None => (target, None),
        };
        let mut query_pairs = HashMap::new();
        if let Some(q) = &raw_query {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    query_pairs.insert(k.to_owned(), v.to_owned());
                }
            }
        }

        Ok(ParsedSignalingRequest {
            method,
            path: raw_path,
            query: raw_query,
            query_pairs,
            auth_header,
            body,
        })
    };

    tokio::time::timeout(HTTP_READ_TIMEOUT, read_fut)
        .await
        .map_err(|_| WebRTCError::BadRequest("http request timeout"))?
}

async fn write_http_response(
    write_half: &mut OwnedWriteHalf,
    status: StatusCode,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> Result<(), WebRTCError> {
    let reason = status.canonical_reason().unwrap_or("OK");
    let mut resp = format!(
        "HTTP/1.1 {} {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, PATCH, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: content-type, authorization, if-match\r\nAccess-Control-Expose-Headers: Location, ETag\r\nContent-Length: {}\r\nConnection: close\r\n",
        status.as_u16(),
        reason,
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(k);
        resp.push_str(": ");
        resp.push_str(v);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    resp.push_str(body);

    tokio::time::timeout(HTTP_READ_TIMEOUT, async {
        write_half.write_all(resp.as_bytes()).await?;
        write_half.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "http write timeout"))??;
    Ok(())
}
