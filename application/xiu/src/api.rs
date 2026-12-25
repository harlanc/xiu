use std::fmt::Write as _;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use commonlib::trace::SpanTraceId;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::Instrument;
use xiu_core::hub::{Hub, HubStats, StreamSnapshot};
use xiu_core::media::StreamKey;
use xrtsp::relay::errors::RelayError;
use xrtsp::relay::pull_client_manager::RtspPullClientManager;

#[derive(Clone)]
pub struct ApiState {
    pub hub: Arc<Hub>,
    pub rtsp_pulls: Arc<RtspPullClientManager>,
    pub token: Option<Arc<str>>,
}

#[derive(Deserialize, Default)]
struct ListStreamsQuery {
    top: Option<usize>,
    app: Option<String>,
}

#[derive(Serialize)]
struct StreamsListResponse {
    stats: HubStats,
    streams: Vec<StreamSnapshot>,
}

#[derive(Deserialize)]
struct CreateRtspPullRequest {
    id: String,
    app: String,
    stream: String,
    server_address: String,
}

#[derive(Serialize)]
struct RtspPullView {
    id: String,
    app: String,
    stream: String,
    server_address: String,
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Deserialize, Serialize)]
struct LogFilterPayload {
    filter: String,
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ErrorBody { error: msg.into() })).into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Redacts embedded `user:password@` credentials and `?query` tokens from upstream addresses/URLs.
pub fn redact_endpoint(raw: &str) -> String {
    let without_query = match raw.split_once('?') {
        Some((prefix, _)) => format!("{prefix}?<redacted>"),
        None => raw.to_owned(),
    };
    if let Some((scheme, rest)) = without_query.split_once("://") {
        if let Some((_, host_part)) = rest.rsplit_once('@') {
            return format!("{scheme}://***@{host_part}");
        }
    } else if let Some((_, host_part)) = without_query.rsplit_once('@') {
        return format!("***@{host_part}");
    }
    without_query
}

async fn trace_request(req: Request<Body>, next: Next) -> Response {
    let raw_tid = req
        .headers()
        .get("x-trace-id")
        .or_else(|| req.headers().get("x-request-id"))
        .and_then(|v| v.to_str().ok());
    let tid = SpanTraceId::from_header_or_next(raw_tid);
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();
    let span = tracing::info_span!(
        parent: None,
        "session",
        trace_id = %tid,
        proto = "api",
        method = %method,
        path = %path,
    );
    let mut resp = next.run(req).instrument(span).await;
    if let Ok(val) = HeaderValue::from_str(tid.as_str()) {
        resp.headers_mut().insert("x-trace-id", val);
    }
    resp
}

async fn bearer_auth(State(state): State<ApiState>, req: Request<Body>, next: Next) -> Response {
    let Some(expected) = &state.token else {
        return next.run(req).await;
    };
    let supplied = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let (scheme, tok) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(tok.trim())
        });

    match supplied {
        Some(tok) if constant_time_eq(tok.as_bytes(), expected.as_bytes()) => next.run(req).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(ErrorBody {
                error: "unauthorized".to_owned(),
            }),
        )
            .into_response(),
    }
}

async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn list_streams(
    State(state): State<ApiState>,
    Query(query): Query<ListStreamsQuery>,
) -> Json<StreamsListResponse> {
    let stats = state.hub.stats();
    let mut streams = state.hub.snapshot_streams(query.top);
    if let Some(app_filter) = &query.app {
        streams.retain(|s| &s.app == app_filter);
    }
    Json(StreamsListResponse { stats, streams })
}

async fn get_stream(
    State(state): State<ApiState>,
    Path((app, stream)): Path<(String, String)>,
) -> Response {
    let key = match StreamKey::new(&app, &stream) {
        Ok(k) => k,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    match state.hub.snapshot_stream(&key) {
        Some(snap) => (StatusCode::OK, Json(snap)).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "stream not found"),
    }
}

async fn kick_stream(
    State(state): State<ApiState>,
    Path((app, stream)): Path<(String, String)>,
) -> Response {
    let key = match StreamKey::new(&app, &stream) {
        Ok(k) => k,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    if state.hub.kick(&key) {
        tracing::info!(stream = %key, "stream kicked via management api");
        (
            StatusCode::OK,
            Json(serde_json::json!({
                "kicked": true,
                "app": key.app(),
                "stream": key.stream(),
            })),
        )
            .into_response()
    } else {
        json_error(StatusCode::NOT_FOUND, "stream not found")
    }
}

async fn list_rtsp_pulls(State(state): State<ApiState>) -> Json<serde_json::Value> {
    let relays: Vec<RtspPullView> = state
        .rtsp_pulls
        .list_pulls()
        .into_iter()
        .map(|r| RtspPullView {
            id: r.id,
            app: r.app,
            stream: r.stream,
            server_address: redact_endpoint(&r.server_address),
        })
        .collect();
    Json(serde_json::json!({ "relays": relays }))
}

async fn start_rtsp_pull(
    State(state): State<ApiState>,
    Json(req): Json<CreateRtspPullRequest>,
) -> Response {
    let key = match StreamKey::new(&req.app, &req.stream) {
        Ok(k) => k,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    match state
        .rtsp_pulls
        .start_pull(req.id.clone(), key.to_string(), req.server_address)
    {
        Ok(()) => {
            tracing::info!(relay_id = %req.id.trim(), stream = %key, "rtsp pull relay started via management api");
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "id": req.id.trim(),
                    "app": key.app(),
                    "stream": key.stream(),
                    "status": "started",
                })),
            )
                .into_response()
        }
        Err(RelayError::AlreadyExists(id)) => {
            json_error(StatusCode::CONFLICT, format!("relay '{id}' already exists"))
        }
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn stop_rtsp_pull(State(state): State<ApiState>, Path(id): Path<String>) -> Response {
    if state.rtsp_pulls.stop_pull(&id) {
        tracing::info!(relay_id = %id, "rtsp pull relay stopped via management api");
        (
            StatusCode::OK,
            Json(serde_json::json!({ "stopped": true, "id": id })),
        )
            .into_response()
    } else {
        json_error(StatusCode::NOT_FOUND, "relay not found")
    }
}

async fn get_log_filter() -> Json<LogFilterPayload> {
    Json(LogFilterPayload {
        filter: crate::logger::current_filter(),
    })
}

async fn put_log_filter(Json(req): Json<LogFilterPayload>) -> Response {
    match crate::logger::update_filter(&req.filter) {
        Ok(filter) => {
            tracing::info!(filter = %filter, "runtime log filter updated via management api");
            (StatusCode::OK, Json(LogFilterPayload { filter })).into_response()
        }
        Err(err) => json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid log filter: {err}"),
        ),
    }
}

fn escape_prom_label(val: &str) -> String {
    val.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

async fn metrics(State(state): State<ApiState>) -> Response {
    let stats = state.hub.stats();
    let streams = state.hub.snapshot_streams(None);
    let relays = state.rtsp_pulls.active_count();

    let mut out = String::with_capacity(1024 + streams.len() * 256);
    let _ = writeln!(
        out,
        "# HELP xiu_active_streams Number of active published streams."
    );
    let _ = writeln!(out, "# TYPE xiu_active_streams gauge");
    let _ = writeln!(out, "xiu_active_streams {}", stats.active_streams);

    let _ = writeln!(
        out,
        "# HELP xiu_active_subscribers Total active subscribers across streams."
    );
    let _ = writeln!(out, "# TYPE xiu_active_subscribers gauge");
    let _ = writeln!(out, "xiu_active_subscribers {}", stats.active_subscribers);

    let _ = writeln!(
        out,
        "# HELP xiu_publishes_total Total streams published since startup."
    );
    let _ = writeln!(out, "# TYPE xiu_publishes_total counter");
    let _ = writeln!(out, "xiu_publishes_total {}", stats.publishes_total);

    let _ = writeln!(
        out,
        "# HELP xiu_kicks_total Total streams actively kicked via API."
    );
    let _ = writeln!(out, "# TYPE xiu_kicks_total counter");
    let _ = writeln!(out, "xiu_kicks_total {}", stats.kicks_total);

    let _ = writeln!(
        out,
        "# HELP xiu_rtsp_pull_relays_active Active RTSP pull relay workers."
    );
    let _ = writeln!(out, "# TYPE xiu_rtsp_pull_relays_active gauge");
    let _ = writeln!(out, "xiu_rtsp_pull_relays_active {relays}");

    let _ = writeln!(
        out,
        "# HELP xiu_stream_in_bytes_total Ingress media bytes per stream."
    );
    let _ = writeln!(out, "# TYPE xiu_stream_in_bytes_total counter");
    for s in &streams {
        let _ = writeln!(
            out,
            "xiu_stream_in_bytes_total{{app=\"{}\",stream=\"{}\",protocol=\"{}\"}} {}",
            escape_prom_label(&s.app),
            escape_prom_label(&s.stream),
            s.source_protocol,
            s.in_bytes
        );
    }

    let _ = writeln!(
        out,
        "# HELP xiu_stream_in_frames_total Ingress media frames per stream."
    );
    let _ = writeln!(out, "# TYPE xiu_stream_in_frames_total counter");
    for s in &streams {
        let _ = writeln!(
            out,
            "xiu_stream_in_frames_total{{app=\"{}\",stream=\"{}\",protocol=\"{}\"}} {}",
            escape_prom_label(&s.app),
            escape_prom_label(&s.stream),
            s.source_protocol,
            s.in_frames
        );
    }

    let _ = writeln!(
        out,
        "# HELP xiu_stream_out_bytes_total Egress media bytes per stream."
    );
    let _ = writeln!(out, "# TYPE xiu_stream_out_bytes_total counter");
    for s in &streams {
        let _ = writeln!(
            out,
            "xiu_stream_out_bytes_total{{app=\"{}\",stream=\"{}\",protocol=\"{}\"}} {}",
            escape_prom_label(&s.app),
            escape_prom_label(&s.stream),
            s.source_protocol,
            s.out_bytes
        );
    }

    let _ = writeln!(
        out,
        "# HELP xiu_stream_out_frames_total Egress media frames per stream."
    );
    let _ = writeln!(out, "# TYPE xiu_stream_out_frames_total counter");
    for s in &streams {
        let _ = writeln!(
            out,
            "xiu_stream_out_frames_total{{app=\"{}\",stream=\"{}\",protocol=\"{}\"}} {}",
            escape_prom_label(&s.app),
            escape_prom_label(&s.stream),
            s.source_protocol,
            s.out_frames
        );
    }

    let _ = writeln!(
        out,
        "# HELP xiu_stream_subscribers Active subscribers per stream."
    );
    let _ = writeln!(out, "# TYPE xiu_stream_subscribers gauge");
    for s in &streams {
        let _ = writeln!(
            out,
            "xiu_stream_subscribers{{app=\"{}\",stream=\"{}\",protocol=\"{}\"}} {}",
            escape_prom_label(&s.app),
            escape_prom_label(&s.stream),
            s.source_protocol,
            s.readers
        );
    }

    let _ = writeln!(
        out,
        "# HELP xiu_stream_uptime_seconds Stream uptime in seconds."
    );
    let _ = writeln!(out, "# TYPE xiu_stream_uptime_seconds gauge");
    for s in &streams {
        let _ = writeln!(
            out,
            "xiu_stream_uptime_seconds{{app=\"{}\",stream=\"{}\",protocol=\"{}\"}} {:.3}",
            escape_prom_label(&s.app),
            escape_prom_label(&s.stream),
            s.source_protocol,
            (s.uptime_ms as f64) / 1000.0
        );
    }

    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
        .into_response()
}

pub fn build_router(state: ApiState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/api/log", get(get_log_filter).put(put_log_filter))
        .route("/api/streams", get(list_streams))
        .route(
            "/api/streams/{app}/{stream}",
            get(get_stream).delete(kick_stream),
        )
        .route(
            "/api/relays/rtsp-pull",
            get(list_rtsp_pulls).post(start_rtsp_pull),
        )
        .route("/api/relays/rtsp-pull/{id}", delete(stop_rtsp_pull))
        .layer(middleware::from_fn_with_state(state.clone(), bearer_auth))
        .layer(middleware::from_fn(trace_request))
        .with_state(state)
}

pub async fn serve_listener(
    listener: TcpListener,
    state: ApiState,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    tracing::info!(
        "Management HTTP API listening on http://{}",
        listener.local_addr()?
    );
    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            while !*shutdown.borrow_and_update() {
                if shutdown.changed().await.is_err() {
                    return;
                }
            }
        })
        .await
}
