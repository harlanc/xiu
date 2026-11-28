use axum::{
    body::Body,
    extract::{Request, State},
    handler::Handler,
    http::{header, StatusCode},
    response::Response,
};
use commonlib::auth::{Auth, SecretCarrier};
use std::{
    convert::TryInto,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{fs::File, net::TcpListener};
use tokio_util::codec::{BytesCodec, FramedRead};
use xiu_core::media::StreamKey;

use crate::remuxer::HlsManager;

type GenericError = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, GenericError>;

static NOTFOUND: &[u8] = b"Not Found";
static UNAUTHORIZED: &[u8] = b"Unauthorized";

#[derive(Clone)]
struct HlsHttpState {
    manager: Arc<HlsManager>,
    auth: Option<Auth>,
    root_dir: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
enum HlsFileType {
    Playlist,
    Segment,
}

impl HlsFileType {
    const CONTENT_TYPE_PLAYLIST: &'static str = "application/vnd.apple.mpegurl";
    const CONTENT_TYPE_SEGMENT: &'static str = "video/mp2t";

    fn content_type(&self) -> &str {
        match self {
            Self::Playlist => Self::CONTENT_TYPE_PLAYLIST,
            Self::Segment => Self::CONTENT_TYPE_SEGMENT,
        }
    }
}

#[derive(Debug)]
struct HlsPath {
    key: StreamKey,
    file_name: String,
    file_type: HlsFileType,
}

impl HlsPath {
    const M3U8_EXT: &'static str = "m3u8";
    const TS_EXT: &'static str = "ts";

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

        let file_type = match ext {
            Self::M3U8_EXT => HlsFileType::Playlist,
            Self::TS_EXT => HlsFileType::Segment,
            _ => return None,
        };

        Some(Self {
            key,
            file_name: file_name.to_owned(),
            file_type,
        })
    }

    fn to_file_path_under(&self, root: &Path) -> PathBuf {
        let ext = match self.file_type {
            HlsFileType::Playlist => Self::M3U8_EXT,
            HlsFileType::Segment => Self::TS_EXT,
        };
        root.join(self.key.app())
            .join(self.key.stream())
            .join(format!("{}.{ext}", self.file_name))
    }

    #[cfg(test)]
    fn to_file_path(&self) -> String {
        let ext = match self.file_type {
            HlsFileType::Playlist => Self::M3U8_EXT,
            HlsFileType::Segment => Self::TS_EXT,
        };
        format!(
            "./{}/{}/{}.{}",
            self.key.app(),
            self.key.stream(),
            self.file_name,
            ext
        )
    }
}

fn response_unauthorized() -> Response<Body> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(UNAUTHORIZED.into())
        .unwrap()
}

fn response_not_found() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(NOTFOUND.into())
        .unwrap()
}

async fn response_file(hls_path: &HlsPath, root_dir: &Path) -> Response<Body> {
    let file_path = hls_path.to_file_path_under(root_dir);

    if let Ok(file) = File::open(&file_path).await {
        let mut builder = Response::builder()
            .header(header::CONTENT_TYPE, hls_path.file_type.content_type())
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        if hls_path.file_type == HlsFileType::Playlist {
            builder = builder.header(header::CACHE_CONTROL, "no-cache, no-store");
        }

        let stream = FramedRead::new(file, BytesCodec::new());
        return builder.body(Body::from_stream(stream)).unwrap();
    }

    response_not_found()
}

async fn handle_connection(
    State(state): State<HlsHttpState>,
    req: Request<Body>,
) -> Response<Body> {
    let path = req.uri().path();
    let query_string = req.uri().query().map(|s| s.to_string());

    let Some(hls_path) = HlsPath::parse(path) else {
        return response_not_found();
    };

    let is_playlist = hls_path.file_type == HlsFileType::Playlist;
    if is_playlist {
        if let Some(auth_val) = &state.auth {
            let stream_name = hls_path.key.stream().to_owned();
            if auth_val
                .authenticate(&stream_name, &query_string.map(SecretCarrier::Query), true)
                .is_err()
            {
                return response_unauthorized();
            }
        }
    }

    state
        .manager
        .on_http_request(&hls_path.key, is_playlist)
        .await;

    response_file(&hls_path, &state.root_dir).await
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
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    log::info!("Hls server listening on http://{}", listener.local_addr()?);

    let root_dir = PathBuf::from(manager.config().path.as_deref().unwrap_or("./"));
    let state = HlsHttpState {
        manager,
        auth,
        root_dir,
    };
    let app = handle_connection.with_state(state);

    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(async move {
            while !*shutdown.borrow_and_update() {
                if shutdown.changed().await.is_err() {
                    return;
                }
            }
        })
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{HlsFileType, HlsPath};

    #[test]
    fn test_hls_path_parse() {
        let playlist = HlsPath::parse("/live/stream/stream.m3u8").unwrap();
        assert_eq!(playlist.key.app(), "live");
        assert_eq!(playlist.key.stream(), "stream");
        assert_eq!(playlist.file_name, "stream");
        assert_eq!(playlist.file_type, HlsFileType::Playlist);
        assert_eq!(playlist.to_file_path(), "./live/stream/stream.m3u8");
        assert_eq!(
            playlist.file_type.content_type(),
            "application/vnd.apple.mpegurl"
        );

        let segment = HlsPath::parse("/live/stream/123.ts").unwrap();
        assert_eq!(segment.key.app(), "live");
        assert_eq!(segment.key.stream(), "stream");
        assert_eq!(segment.file_name, "123");
        assert_eq!(segment.file_type, HlsFileType::Segment);
        assert_eq!(segment.to_file_path(), "./live/stream/123.ts");
        assert_eq!(segment.file_type.content_type(), "video/mp2t");

        assert!(HlsPath::parse("").is_none());
        assert!(HlsPath::parse("/invalid").is_none());
        assert!(HlsPath::parse("/too/many/parts/of/path.m3u8").is_none());
        assert!(HlsPath::parse("/live/stream/invalid.mp4").is_none());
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
}
