use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::Response,
    Router,
};
use bytes::Bytes;
use commonlib::auth::{Auth, SecretCarrier};
use commonlib::trace::extract_or_next_trace_id;
use futures_util::stream;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as AutoConnBuilder,
    service::TowerToHyperService,
};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use smallvec::SmallVec;
use std::{
    convert::{Infallible, TryInto},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{fs::File, net::TcpListener, task::JoinSet};
pub use tokio_rustls::TlsAcceptor;
use tokio_util::codec::{BytesCodec, FramedRead};
use tracing::Instrument;
use xiu_core::media::StreamKey;

use crate::{
    config::HlsVariant,
    remuxer::{HlsManager, WaitOutcome},
};

type GenericError = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, GenericError>;

static NOTFOUND: &[u8] = b"Not Found";
static UNAUTHORIZED: &[u8] = b"Unauthorized";
static BAD_REQUEST: &[u8] = b"Bad Request";
static SERVICE_UNAVAILABLE: &[u8] = b"Service Unavailable";

#[derive(Clone)]
struct HlsHttpState {
    manager: Arc<HlsManager>,
    auth: Option<Auth>,
    root_dir: PathBuf,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HlsFileType {
    Playlist,
    Segment,
    InitMp4,
    Fmp4Segment,
}

impl HlsFileType {
    const CONTENT_TYPE_PLAYLIST: &'static str = "application/vnd.apple.mpegurl";
    const CONTENT_TYPE_SEGMENT: &'static str = "video/mp2t";
    const CONTENT_TYPE_MP4: &'static str = "video/mp4";

    fn content_type(&self) -> &'static str {
        match self {
            Self::Playlist => Self::CONTENT_TYPE_PLAYLIST,
            Self::Segment => Self::CONTENT_TYPE_SEGMENT,
            Self::InitMp4 | Self::Fmp4Segment => Self::CONTENT_TYPE_MP4,
        }
    }

    fn extension(&self) -> &'static str {
        match self {
            Self::Playlist => HlsPath::M3U8_EXT,
            Self::Segment => HlsPath::TS_EXT,
            Self::InitMp4 => HlsPath::MP4_EXT,
            Self::Fmp4Segment => HlsPath::M4S_EXT,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HlsResource {
    MediaPlaylist,
    MasterPlaylist,
    OtherPlaylist,
    TsSegment,
    InitSegment { ver: u64 },
    FullSegment { msn: u64 },
    PartialSegment { msn: u64, part_idx: usize },
    GapSegment,
}

#[derive(Debug)]
struct HlsPath {
    key: StreamKey,
    file_name: String,
    file_type: HlsFileType,
    resource: HlsResource,
}

impl HlsPath {
    const M3U8_EXT: &'static str = "m3u8";
    const TS_EXT: &'static str = "ts";
    const MP4_EXT: &'static str = "mp4";
    const M4S_EXT: &'static str = "m4s";

    fn parse(path: &str) -> Option<Self> {
        if !path.starts_with('/') || path.contains("..") {
            return None;
        }

        let mut parts = path[1..].split('/');
        let app_name = parts.next()?;
        let stream_name = parts.next()?;
        let file_part = parts.next()?;
        if parts.next().is_some() {
            return None;
        }

        let key = StreamKey::new(app_name, stream_name).ok()?;

        let (file_name, ext) = file_part.rsplit_once('.')?;
        if file_name.is_empty()
            || file_name.len() > 255
            || file_name == "."
            || file_name.chars().any(|c| {
                c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '%')
            })
        {
            return None;
        }

        let (file_type, resource) = match ext {
            Self::M3U8_EXT => {
                let res = if file_name == key.stream() {
                    HlsResource::MediaPlaylist
                } else if matches!(file_name, "index" | "master") {
                    HlsResource::MasterPlaylist
                } else {
                    HlsResource::OtherPlaylist
                };
                (HlsFileType::Playlist, res)
            }
            Self::TS_EXT => (HlsFileType::Segment, HlsResource::TsSegment),
            Self::MP4_EXT => {
                let ver_str = file_name.strip_prefix("init_v")?;
                let ver = ver_str.parse::<u64>().ok().filter(|&v| v >= 1)?;
                (HlsFileType::InitMp4, HlsResource::InitSegment { ver })
            }
            Self::M4S_EXT => {
                let res = if let Some(msn_str) = file_name.strip_prefix("seg_") {
                    let msn = msn_str.parse::<u64>().ok()?;
                    HlsResource::FullSegment { msn }
                } else if let Some(rest) = file_name.strip_prefix("part_") {
                    let (msn_str, idx_str) = rest.split_once('_')?;
                    let msn = msn_str.parse::<u64>().ok()?;
                    let part_idx = idx_str.parse::<usize>().ok()?;
                    HlsResource::PartialSegment { msn, part_idx }
                } else if let Some(msn_str) = file_name.strip_prefix("gap_") {
                    let _ = msn_str.parse::<u64>().ok()?;
                    HlsResource::GapSegment
                } else {
                    return None;
                };
                (HlsFileType::Fmp4Segment, res)
            }
            _ => return None,
        };

        Some(Self {
            key,
            file_name: file_name.to_owned(),
            file_type,
            resource,
        })
    }

    fn to_file_path_under(&self, root: &Path) -> PathBuf {
        let ext = self.file_type.extension();
        root.join(self.key.app())
            .join(self.key.stream())
            .join(format!("{}.{ext}", self.file_name))
    }

    #[cfg(test)]
    fn to_file_path(&self) -> String {
        let ext = self.file_type.extension();
        format!(
            "./{}/{}/{}.{}",
            self.key.app(),
            self.key.stream(),
            self.file_name,
            ext
        )
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedHlsQuery {
    msn: Option<u64>,
    part: Option<u64>,
    skip: bool,
    passthrough: String,
}

fn parse_hls_query(raw_query: Option<&str>) -> std::result::Result<ParsedHlsQuery, ()> {
    let Some(query) = raw_query else {
        return Ok(ParsedHlsQuery::default());
    };

    let mut out = ParsedHlsQuery::default();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "_HLS_msn" => {
                out.msn = Some(v.parse::<u64>().map_err(|_| ())?);
            }
            "_HLS_part" => {
                out.part = Some(v.parse::<u64>().map_err(|_| ())?);
            }
            "_HLS_skip" => {
                if matches!(v, "YES" | "v2") {
                    out.skip = true;
                }
            }
            _ if k.starts_with("_HLS_") => {}
            _ => {
                if !out.passthrough.is_empty() {
                    out.passthrough.push('&');
                }
                out.passthrough.push_str(pair);
            }
        }
    }

    if out.part.is_some() && out.msn.is_none() {
        return Err(());
    }
    Ok(out)
}

fn response_unauthorized() -> Response<Body> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .body(UNAUTHORIZED.into())
        .unwrap()
}

fn response_bad_request() -> Response<Body> {
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .body(BAD_REQUEST.into())
        .unwrap()
}

fn response_not_found() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .body(NOTFOUND.into())
        .unwrap()
}

fn response_service_unavailable() -> Response<Body> {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .body(SERVICE_UNAVAILABLE.into())
        .unwrap()
}

fn response_playlist(body: Bytes) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HlsFileType::CONTENT_TYPE_PLAYLIST)
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header("X-Accel-Buffering", "no")
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body))
        .unwrap()
}

fn response_mp4_bytes(body: Bytes) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HlsFileType::CONTENT_TYPE_MP4)
        .header(header::CACHE_CONTROL, "public, max-age=60")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header("X-Accel-Buffering", "no")
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body))
        .unwrap()
}

fn response_mp4_chunks(total_bytes: usize, chunks: SmallVec<[Bytes; 16]>) -> Response<Body> {
    let body_stream = stream::iter(chunks.into_iter().map(Ok::<Bytes, Infallible>));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HlsFileType::CONTENT_TYPE_MP4)
        .header(header::CACHE_CONTROL, "public, max-age=60")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CONTENT_LENGTH, total_bytes)
        .body(Body::from_stream(body_stream))
        .unwrap()
}

async fn response_file(hls_path: &HlsPath, root_dir: &Path) -> Response<Body> {
    let file_path = hls_path.to_file_path_under(root_dir);

    if let Ok(file) = File::open(&file_path).await {
        let mut builder = Response::builder()
            .header(header::CONTENT_TYPE, hls_path.file_type.content_type())
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        match hls_path.file_type {
            HlsFileType::Playlist => {
                builder = builder
                    .header(header::CACHE_CONTROL, "no-cache, no-store")
                    .header("X-Accel-Buffering", "no");
            }
            HlsFileType::InitMp4 | HlsFileType::Fmp4Segment => {
                builder = builder.header(header::CACHE_CONTROL, "public, max-age=60");
            }
            HlsFileType::Segment => {}
        }

        let file_stream = FramedRead::new(file, BytesCodec::new());
        return builder.body(Body::from_stream(file_stream)).unwrap();
    }

    response_not_found()
}

async fn trace_hls_request(req: Request<Body>, next: Next) -> Response<Body> {
    let raw_trace = req
        .headers()
        .get("x-trace-id")
        .or_else(|| req.headers().get("x-request-id"))
        .and_then(|v| v.to_str().ok());
    let trace_id = extract_or_next_trace_id(raw_trace);
    let span = tracing::info_span!(
        "session",
        trace_id = %trace_id,
        proto = "hls",
        method = %req.method(),
        uri = %req.uri(),
    );
    let mut resp = next.run(req).instrument(span).await;
    if let Ok(val) = HeaderValue::from_str(trace_id.as_str()) {
        resp.headers_mut().insert("x-trace-id", val);
    }
    resp
}

async fn handle_connection(
    State(state): State<HlsHttpState>,
    req: Request<Body>,
) -> Response<Body> {
    let path = req.uri().path();
    let raw_query = req.uri().query();

    let Some(hls_path) = HlsPath::parse(path) else {
        return response_not_found();
    };

    let is_playlist = hls_path.file_type == HlsFileType::Playlist;
    if is_playlist {
        if let Some(auth_val) = &state.auth {
            let stream_name = hls_path.key.stream().to_owned();
            let secret = raw_query.map(|q| SecretCarrier::Query(q.to_owned()));
            if auth_val.authenticate(&stream_name, &secret, true).is_err() {
                return response_unauthorized();
            }
        }
    }

    if state.manager.variant() == HlsVariant::MpegTs {
        return match hls_path.resource {
            HlsResource::MasterPlaylist => {
                let passthrough = parse_hls_query(raw_query)
                    .map(|q| q.passthrough)
                    .unwrap_or_default();
                state.manager.on_http_request(&hls_path.key, true).await;
                match state
                    .manager
                    .render_mpegts_master_playlist(&hls_path.key, &passthrough)
                {
                    Some(master) => response_playlist(master),
                    None => response_not_found(),
                }
            }
            HlsResource::MediaPlaylist | HlsResource::OtherPlaylist | HlsResource::TsSegment => {
                state
                    .manager
                    .on_http_request(&hls_path.key, is_playlist)
                    .await;
                response_file(&hls_path, &state.root_dir).await
            }
            _ => response_not_found(),
        };
    }

    // Fmp4 & LowLatency pure-memory paths (with optional VOD disk fallback)
    match hls_path.resource {
        HlsResource::GapSegment | HlsResource::TsSegment => response_not_found(),
        HlsResource::MasterPlaylist => {
            let Ok(q) = parse_hls_query(raw_query) else {
                return response_bad_request();
            };
            let Some(mut session) = state
                .manager
                .acquire_fmp4_session(&hls_path.key, true)
                .await
            else {
                return response_not_found();
            };
            let snap = session.wait_first_ready().await;
            if !snap.has_content {
                return response_not_found();
            }
            response_playlist(snap.render_master_playlist(&q.passthrough))
        }
        HlsResource::MediaPlaylist => {
            let Ok(q) = parse_hls_query(raw_query) else {
                return response_bad_request();
            };
            let Some(mut session) = state
                .manager
                .acquire_fmp4_session(&hls_path.key, true)
                .await
            else {
                return response_not_found();
            };
            let initial_snap = session.wait_first_ready().await;
            if !initial_snap.has_content {
                return response_not_found();
            }
            let Ok(reload_target) = initial_snap.validate_reload_query(q.msn, q.part) else {
                return response_bad_request();
            };
            if let Some((req_msn, req_part)) = reload_target {
                match session.wait_playlist(req_msn, req_part).await {
                    WaitOutcome::Ready(snap) => {
                        response_playlist(snap.render_media_playlist(q.skip, &q.passthrough))
                    }
                    WaitOutcome::Closed => response_not_found(),
                    WaitOutcome::Timeout => response_service_unavailable(),
                }
            } else {
                response_playlist(initial_snap.render_media_playlist(q.skip, &q.passthrough))
            }
        }
        HlsResource::InitSegment { ver } => {
            if let Some(session) = state
                .manager
                .acquire_fmp4_session(&hls_path.key, false)
                .await
            {
                if let Some(bytes) = session.snapshot().find_init(ver) {
                    return response_mp4_bytes(bytes);
                }
            }
            response_file(&hls_path, &state.root_dir).await
        }
        HlsResource::FullSegment { msn } => {
            if let Some(session) = state
                .manager
                .acquire_fmp4_session(&hls_path.key, false)
                .await
            {
                if let Some((total_bytes, chunks)) = session.snapshot().find_segment_parts(msn) {
                    return response_mp4_chunks(total_bytes, chunks);
                }
            }
            response_file(&hls_path, &state.root_dir).await
        }
        HlsResource::PartialSegment { msn, part_idx } => {
            let Some(mut session) = state
                .manager
                .acquire_fmp4_session(&hls_path.key, false)
                .await
            else {
                return response_not_found();
            };
            match session.wait_part(msn, part_idx).await {
                WaitOutcome::Ready(bytes) => response_mp4_bytes(bytes),
                WaitOutcome::Closed => response_not_found(),
                WaitOutcome::Timeout => response_service_unavailable(),
            }
        }
        HlsResource::OtherPlaylist => response_file(&hls_path, &state.root_dir).await,
    }
}

/// Builds a fail-fast `tokio_rustls::TlsAcceptor` from PEM files using explicit `ring` crypto provider
/// and ALPN `["h2", "http/1.1"]` negotiation.
pub fn build_tls_acceptor(cert_path: &str, key_path: &str) -> Result<TlsAcceptor> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| format!("failed to read TLS certificate '{cert_path}': {e}"))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse TLS certificate PEM '{cert_path}': {e}"))?;
    if certs.is_empty() {
        return Err(format!("no certificates found in PEM file '{cert_path}'").into());
    }

    let key = PrivateKeyDer::from_pem_file(key_path)
        .map_err(|e| format!("failed to load TLS private key '{key_path}': {e}"))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(TlsAcceptor::from(Arc::new(server_cfg)))
}

async fn wait_shutdown(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

pub async fn run(port: usize, manager: Arc<HlsManager>, auth: Option<Auth>) -> Result<()> {
    let sock_addr: SocketAddr = SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        port.try_into().expect("Port should be a u16"),
    )
    .into();
    let listener = TcpListener::bind(sock_addr).await?;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    serve_listener(listener, manager, auth, rx).await
}

pub async fn serve_listener(
    listener: TcpListener,
    manager: Arc<HlsManager>,
    auth: Option<Auth>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let tls_acceptor = match &manager.config().tls {
        Some(tls) => Some(build_tls_acceptor(&tls.cert_path, &tls.key_path)?),
        None => None,
    };
    serve_listener_with_tls(listener, manager, auth, tls_acceptor, shutdown).await
}

pub async fn serve_listener_with_tls(
    listener: TcpListener,
    manager: Arc<HlsManager>,
    auth: Option<Auth>,
    tls_acceptor: Option<TlsAcceptor>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let local_addr = listener.local_addr()?;
    let root_dir = PathBuf::from(manager.config().path.as_deref().unwrap_or("./"));
    let state = HlsHttpState {
        manager,
        auth,
        root_dir,
    };
    let app = Router::new()
        .fallback(handle_connection)
        .layer(middleware::from_fn(trace_hls_request))
        .with_state(state);

    let Some(acceptor) = tls_acceptor else {
        tracing::info!("Hls server listening on http://{local_addr}");
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                wait_shutdown(&mut shutdown).await;
            })
            .await?;
        return Ok(());
    };

    tracing::info!("Hls server listening on https://{local_addr} (ALPN: h2, http/1.1)");
    let mut conn_tasks = JoinSet::new();

    loop {
        while conn_tasks.try_join_next().is_some() {}

        tokio::select! {
            accept_res = listener.accept() => {
                let (tcp_stream, _) = match accept_res {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!("hls tls listener accept error: {err}");
                        continue;
                    }
                };
                let _ = tcp_stream.set_nodelay(true);
                let acceptor = acceptor.clone();
                let app = app.clone();
                let mut conn_shutdown = shutdown.clone();

                conn_tasks.spawn(
                    async move {
                        let Ok(Ok(tls_stream)) = tokio::time::timeout(
                            Duration::from_secs(5),
                            acceptor.accept(tcp_stream),
                        )
                        .await
                        else {
                            return;
                        };

                        let io = TokioIo::new(tls_stream);
                        let builder = AutoConnBuilder::new(TokioExecutor::new());
                        let conn = builder.serve_connection(io, TowerToHyperService::new(app));
                        tokio::pin!(conn);

                        tokio::select! {
                            _ = conn.as_mut() => {}
                            _ = wait_shutdown(&mut conn_shutdown) => {
                                conn.as_mut().graceful_shutdown();
                                let _ = tokio::time::timeout(Duration::from_secs(2), conn).await;
                            }
                        }
                    }
                    .instrument(tracing::Span::current()),
                );
            }
            _ = wait_shutdown(&mut shutdown) => {
                break;
            }
        }
    }

    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while conn_tasks.join_next().await.is_some() {}
    })
    .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_hls_query, HlsFileType, HlsPath, HlsResource, ParsedHlsQuery};

    #[test]
    fn test_hls_path_parse() {
        let playlist = HlsPath::parse("/live/stream/stream.m3u8").unwrap();
        assert_eq!(playlist.key.app(), "live");
        assert_eq!(playlist.key.stream(), "stream");
        assert_eq!(playlist.file_name, "stream");
        assert_eq!(playlist.file_type, HlsFileType::Playlist);
        assert_eq!(playlist.resource, HlsResource::MediaPlaylist);
        assert_eq!(playlist.to_file_path(), "./live/stream/stream.m3u8");
        assert_eq!(
            playlist.file_type.content_type(),
            "application/vnd.apple.mpegurl"
        );

        let master = HlsPath::parse("/live/stream/index.m3u8").unwrap();
        assert_eq!(master.resource, HlsResource::MasterPlaylist);
        let master2 = HlsPath::parse("/live/stream/master.m3u8").unwrap();
        assert_eq!(master2.resource, HlsResource::MasterPlaylist);

        // Stream literally named "index": index.m3u8 must resolve as MediaPlaylist, not self-looping MasterPlaylist!
        let index_stream = HlsPath::parse("/live/index/index.m3u8").unwrap();
        assert_eq!(index_stream.resource, HlsResource::MediaPlaylist);

        let segment = HlsPath::parse("/live/stream/123.ts").unwrap();
        assert_eq!(segment.key.app(), "live");
        assert_eq!(segment.key.stream(), "stream");
        assert_eq!(segment.file_name, "123");
        assert_eq!(segment.file_type, HlsFileType::Segment);
        assert_eq!(segment.to_file_path(), "./live/stream/123.ts");
        assert_eq!(segment.file_type.content_type(), "video/mp2t");

        let init = HlsPath::parse("/live/stream/init_v2.mp4").unwrap();
        assert_eq!(init.file_type, HlsFileType::InitMp4);
        assert_eq!(init.resource, HlsResource::InitSegment { ver: 2 });
        assert_eq!(init.file_type.content_type(), "video/mp4");

        let fmp4_seg = HlsPath::parse("/live/stream/seg_5.m4s").unwrap();
        assert_eq!(fmp4_seg.resource, HlsResource::FullSegment { msn: 5 });

        let fmp4_part = HlsPath::parse("/live/stream/part_5_2.m4s").unwrap();
        assert_eq!(
            fmp4_part.resource,
            HlsResource::PartialSegment {
                msn: 5,
                part_idx: 2
            }
        );

        let gap = HlsPath::parse("/live/stream/gap_0.m4s").unwrap();
        assert_eq!(gap.resource, HlsResource::GapSegment);

        assert!(HlsPath::parse("").is_none());
        assert!(HlsPath::parse("/invalid").is_none());
        assert!(HlsPath::parse("/too/many/parts/of/path.m3u8").is_none());
        assert!(HlsPath::parse("/live/stream/invalid.mp4").is_none());
        assert!(HlsPath::parse("/live/stream/init_v0.mp4").is_none());
        assert!(HlsPath::parse("/live/stream/invalid.m4s").is_none());
        assert!(HlsPath::parse("/live/stream/../../etc/passwd").is_none());
        assert!(HlsPath::parse("/live/stream/...").is_none());
        assert!(HlsPath::parse("/live/stream.m3u8").is_none());
        assert!(HlsPath::parse("/live/stream.ts").is_none());
        assert!(HlsPath::parse("/live/stream/").is_none());
        assert!(HlsPath::parse("/live/stream/file.").is_none());
        assert!(HlsPath::parse("/live/stream/.m3u8").is_none());
        assert!(HlsPath::parse("/live/stream/file.M3U8").is_none());
        assert!(HlsPath::parse("/live/stream/file.TS").is_none());
        assert!(HlsPath::parse("/live/%2e%2e/stream.m3u8").is_none());
    }

    #[test]
    fn test_parse_hls_query() {
        assert_eq!(parse_hls_query(None), Ok(ParsedHlsQuery::default()));
        assert_eq!(
            parse_hls_query(Some("_HLS_msn=5&_HLS_part=2&_HLS_skip=YES&token=abc&uid=1")),
            Ok(ParsedHlsQuery {
                msn: Some(5),
                part: Some(2),
                skip: true,
                passthrough: "token=abc&uid=1".to_owned(),
            })
        );
        // _HLS_part without _HLS_msn -> 400 Bad Request
        assert!(parse_hls_query(Some("_HLS_part=0")).is_err());
        assert!(parse_hls_query(Some("_HLS_msn=bad")).is_err());
        assert!(parse_hls_query(Some("_HLS_msn=5&_HLS_part=bad")).is_err());
    }
}
