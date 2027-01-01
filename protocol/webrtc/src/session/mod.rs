use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use commonlib::auth::{Auth, SecretCarrier};
use commonlib::trace::{extract_or_next_trace_id, SpanTraceId};
use http::StatusCode;
use parking_lot::Mutex;
use rand::RngExt;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument;

use xiu_core::hub::{Hub, HubError};
use xiu_core::media::StreamKey;

use crate::errors::WebRTCError;
use crate::web_ui::{render_publish_html, render_watch_html};
use crate::whep::start_whep_with_trace;
use crate::whip::start_whip_with_trace;
use crate::SharedWebRtcContext;

const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_SDP_BODY_BYTES: usize = 256 * 1024;

pub enum SessionControl {
    AddRemoteCandidates(Vec<RTCIceCandidateInit>),
    Close(oneshot::Sender<()>),
}

#[derive(Clone)]
pub struct SessionHandle {
    cmd_tx: mpsc::Sender<SessionControl>,
    trace_id: SpanTraceId,
    proto: &'static str,
    stream: StreamKey,
    generation: u64,
}

impl SessionHandle {
    pub(crate) fn new(
        cmd_tx: mpsc::Sender<SessionControl>,
        trace_id: SpanTraceId,
        proto: &'static str,
        stream: StreamKey,
        generation: u64,
    ) -> Self {
        Self {
            cmd_tx,
            trace_id,
            proto,
            stream,
            generation,
        }
    }

    #[inline]
    pub fn trace_id(&self) -> SpanTraceId {
        self.trace_id
    }

    #[inline]
    pub fn proto(&self) -> &'static str {
        self.proto
    }

    #[inline]
    pub fn stream(&self) -> &StreamKey {
        &self.stream
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub async fn add_remote_candidates(&self, candidates: Vec<RTCIceCandidateInit>) {
        if !candidates.is_empty() {
            let _ = self
                .cmd_tx
                .send(SessionControl::AddRemoteCandidates(candidates))
                .await;
        }
    }

    pub async fn close(&self) {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(SessionControl::Close(tx)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(300), rx).await;
        }
    }
}

pub type SessionRegistry = Arc<Mutex<HashMap<String, SessionHandle>>>;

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
    trace_header: Option<String>,
    body: String,
}

pub async fn handle_http_connection(
    tcp_stream: TcpStream,
    remote_addr: SocketAddr,
    hub: Arc<Hub>,
    ctx: Arc<SharedWebRtcContext>,
    sessions: SessionRegistry,
    auth: Option<Auth>,
) -> Result<(), WebRTCError> {
    let _ = tcp_stream.set_nodelay(true);
    let signaling_local_ip = tcp_stream.local_addr().ok().map(|a| a.ip());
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
            let handle = sessions.lock().get(&sid).cloned();
            let Some(handle) = handle else {
                write_http_response(&mut write_half, StatusCode::NOT_FOUND, &[], "not found")
                    .await?;
                return Ok(());
            };
            let patch_span = tracing::info_span!(
                "session",
                trace_id = %handle.trace_id(),
                proto = handle.proto(),
                peer = %remote_addr,
                stream = %handle.stream(),
                gen = handle.generation(),
            );
            return async {
                let candidates = parse_trickle_ice_candidates(&req.body);
                tracing::debug!(
                    count = candidates.len(),
                    "webrtc trickle ice patch received"
                );
                handle.add_remote_candidates(candidates).await;
                let etag = format!("\"{sid}\"");
                write_http_response(
                    &mut write_half,
                    StatusCode::NO_CONTENT,
                    &[
                        ("ETag", etag.as_str()),
                        ("X-Trace-Id", handle.trace_id().as_str()),
                    ],
                    "",
                )
                .await
            }
            .instrument(patch_span)
            .await;
        }
        write_http_response(&mut write_half, StatusCode::NO_CONTENT, &[], "").await?;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("DELETE") {
        if let Some(sid) = extract_session_id(&req) {
            let removed = sessions.lock().remove(&sid);
            if let Some(handle) = removed {
                let delete_span = tracing::info_span!(
                    "session",
                    trace_id = %handle.trace_id(),
                    proto = handle.proto(),
                    peer = %remote_addr,
                    stream = %handle.stream(),
                    gen = handle.generation(),
                );
                return async {
                    tracing::info!("webrtc session closed by client DELETE");
                    handle.close().await;
                    write_http_response(
                        &mut write_half,
                        StatusCode::OK,
                        &[("X-Trace-Id", handle.trace_id().as_str())],
                        "",
                    )
                    .await
                }
                .instrument(delete_span)
                .await;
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

    let trace_id = extract_or_next_trace_id(req.trace_header.as_deref());
    let session_span = tracing::info_span!(
        "session",
        trace_id = %trace_id,
        proto = endpoint.as_str(),
        peer = %remote_addr,
        stream = %key,
        gen = tracing::field::Empty,
    );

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

    let inner_span = session_span.clone();
    async {
        let sdp_result = match endpoint {
            EndpointKind::Whip => start_whip_with_trace(
                &hub,
                &ctx,
                key,
                offer,
                signaling_local_ip,
                Some(&remote_str),
                trace_id,
                inner_span,
                on_closed,
            )
            .await
            .map(|(answer, handle)| {
                sessions.lock().insert(session_id.clone(), handle);
                answer.sdp
            }),
            EndpointKind::Whep => start_whep_with_trace(
                &hub,
                &ctx,
                key,
                offer,
                signaling_local_ip,
                Some(remote_str),
                trace_id,
                inner_span,
                on_closed,
            )
            .await
            .map(|(answer, handle)| {
                sessions.lock().insert(session_id.clone(), handle);
                answer.sdp
            }),
        };

        match sdp_result {
            Ok(answer_sdp) => {
                let etag = format!("\"{session_id}\"");
                let headers = [
                    ("Content-Type", "application/sdp"),
                    ("Location", location.as_str()),
                    ("ETag", etag.as_str()),
                    ("X-Trace-Id", trace_id.as_str()),
                ];
                write_http_response(&mut write_half, StatusCode::CREATED, &headers, &answer_sdp)
                    .await?;
            }
            Err(WebRTCError::StreamNotFound) => {
                write_http_response(&mut write_half, StatusCode::NOT_FOUND, &[], "not found")
                    .await?;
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
                write_http_response(&mut write_half, StatusCode::FORBIDDEN, &[], "forbidden")
                    .await?;
            }
            Err(WebRTCError::BadRequest(msg)) => {
                write_http_response(&mut write_half, StatusCode::BAD_REQUEST, &[], msg).await?;
            }
            Err(err) => {
                tracing::error!("webrtc {} error: {err}", endpoint.as_str());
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
    .instrument(session_span)
    .await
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

fn parse_trickle_ice_candidates(sdp_frag: &str) -> Vec<RTCIceCandidateInit> {
    let mut current_mid: Option<String> = None;
    let mut out = Vec::new();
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
            out.push(RTCIceCandidateInit {
                candidate,
                sdp_mid: current_mid.clone(),
                ..Default::default()
            });
        }
    }
    out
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

/// Percent-decode a query key or value. Invalid escape sequences are left as-is.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                (Some(hi), Some(lo)) => Some((hi * 16 + lo) as u8),
                _ => None,
            }
        } else {
            None
        };
        if let Some(byte) = decoded {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query_pairs(query: &str) -> HashMap<String, String> {
    // Some WHIP clients cannot send a literal '&' in the endpoint URL and
    // percent-encode the separator instead, e.g. ?app=live%26stream=test.
    // When there is no literal separator, treat %26 as one so those clients
    // can still publish. Encoded '&' inside a value keeps working whenever
    // the query also contains a literal separator.
    let normalized;
    let query = if !query.contains('&') && query.to_ascii_lowercase().contains("%26") {
        normalized = query.replace("%26", "&");
        &normalized
    } else {
        query
    };

    let mut pairs = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            pairs.insert(percent_decode(k), percent_decode(v));
        }
    }
    pairs
}

#[cfg(test)]
mod query_tests {
    use super::parse_query_pairs;

    #[test]
    fn plain_pairs() {
        let pairs = parse_query_pairs("app=live&stream=test");
        assert_eq!(pairs.get("app").map(String::as_str), Some("live"));
        assert_eq!(pairs.get("stream").map(String::as_str), Some("test"));
    }

    #[test]
    fn encoded_separator_without_literal_ampersand() {
        let pairs = parse_query_pairs("app=live%26stream=test");
        assert_eq!(pairs.get("app").map(String::as_str), Some("live"));
        assert_eq!(pairs.get("stream").map(String::as_str), Some("test"));
    }

    #[test]
    fn encoded_ampersand_inside_value_is_kept() {
        let pairs = parse_query_pairs("app=live&stream=a%26b");
        assert_eq!(pairs.get("stream").map(String::as_str), Some("a&b"));
    }

    #[test]
    fn percent_decodes_values_and_leaves_invalid_escapes() {
        let pairs = parse_query_pairs("app=my%20app&stream=100%zz");
        assert_eq!(pairs.get("app").map(String::as_str), Some("my app"));
        assert_eq!(pairs.get("stream").map(String::as_str), Some("100%zz"));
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
        let mut trace_id_header = None;
        let mut request_id_header = None;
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
                } else if k.eq_ignore_ascii_case("x-trace-id") {
                    trace_id_header = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("x-request-id") {
                    request_id_header = Some(v.to_owned());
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
        let query_pairs = raw_query
            .as_deref()
            .map(parse_query_pairs)
            .unwrap_or_default();

        Ok(ParsedSignalingRequest {
            method,
            path: raw_path,
            query: raw_query,
            query_pairs,
            auth_header,
            trace_header: trace_id_header.or(request_id_header),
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
        "HTTP/1.1 {} {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, PATCH, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: content-type, authorization, if-match, x-trace-id, x-request-id\r\nAccess-Control-Expose-Headers: Location, ETag, X-Trace-Id\r\nContent-Length: {}\r\nConnection: close\r\n",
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
