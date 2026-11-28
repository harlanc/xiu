use commonlib::auth::{Auth, SecretCarrier};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xiu_core::hub::Hub;
use xiu_core::media::StreamKey;
use xiu_core::ring::LagPolicy;

use crate::errors::HttpFlvError;
use crate::httpflv::stream_flv_session;

const REQ_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQ_HEADER_BYTES: usize = 8192;

const RESP_NOT_FOUND: &[u8] = concat!(
    "HTTP/1.1 404 Not Found\r\n",
    "Content-Length: 9\r\n",
    "Access-Control-Allow-Origin: *\r\n",
    "Connection: close\r\n\r\nNot Found"
)
.as_bytes();

const RESP_UNAUTHORIZED: &[u8] = concat!(
    "HTTP/1.1 401 Unauthorized\r\n",
    "Content-Length: 12\r\n",
    "Access-Control-Allow-Origin: *\r\n",
    "Connection: close\r\n\r\nUnauthorized"
)
.as_bytes();

const RESP_METHOD_NOT_ALLOWED: &[u8] = concat!(
    "HTTP/1.1 405 Method Not Allowed\r\n",
    "Content-Length: 18\r\n",
    "Access-Control-Allow-Origin: *\r\n",
    "Connection: close\r\n\r\nMethod Not Allowed"
)
.as_bytes();

const RESP_CORS_PREFLIGHT: &[u8] = concat!(
    "HTTP/1.1 204 No Content\r\n",
    "Access-Control-Allow-Origin: *\r\n",
    "Access-Control-Allow-Methods: GET, OPTIONS\r\n",
    "Access-Control-Allow-Headers: *\r\n",
    "Connection: close\r\n\r\n"
)
.as_bytes();

pub async fn run(
    hub: Arc<Hub>,
    port: usize,
    auth: Option<Auth>,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let port_u16: u16 = port.try_into().expect("Port should be a u16");
    let sock_addr = SocketAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port_u16));
    let listener = TcpListener::bind(sock_addr).await?;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    serve_listener(listener, hub, auth, rx).await?;
    Ok(())
}

pub async fn serve_listener(
    listener: TcpListener,
    hub: Arc<Hub>,
    auth: Option<Auth>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    log::info!(
        "Httpflv server listening on http://{}",
        listener.local_addr()?
    );

    loop {
        let (tcp_stream, remote_addr) = tokio::select! {
            biased;
            _ = async {
                while !*shutdown.borrow_and_update() {
                    if shutdown.changed().await.is_err() {
                        return;
                    }
                }
            } => break,
            res = listener.accept() => res?,
        };
        let hub = Arc::clone(&hub);
        let auth = auth.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_client(tcp_stream, remote_addr, hub, auth).await {
                log::debug!("httpflv client {} closed: {}", remote_addr, err);
            }
        });
    }
    Ok(())
}

async fn handle_client(
    tcp_stream: TcpStream,
    remote_addr: SocketAddr,
    hub: Arc<Hub>,
    auth: Option<Auth>,
) -> Result<(), HttpFlvError> {
    let _ = tcp_stream.set_nodelay(true);
    let (mut read_half, mut write_half) = tcp_stream.into_split();

    let header_bytes = read_http_header(&mut read_half).await?;
    let header_str = std::str::from_utf8(&header_bytes)
        .map_err(|_| HttpFlvError::InvalidRequest("non-utf8 request header"))?;
    let request_line = header_str
        .lines()
        .next()
        .ok_or(HttpFlvError::InvalidRequest("empty request"))?;

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method.eq_ignore_ascii_case("OPTIONS") {
        write_half.write_all(RESP_CORS_PREFLIGHT).await?;
        return Ok(());
    }
    if !method.eq_ignore_ascii_case("GET") {
        write_half.write_all(RESP_METHOD_NOT_ALLOWED).await?;
        return Ok(());
    }

    let (raw_path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    let Some(stream_path) = raw_path.strip_suffix(".flv") else {
        write_half.write_all(RESP_NOT_FOUND).await?;
        return Ok(());
    };
    let Ok(key) = StreamKey::from_path(stream_path) else {
        write_half.write_all(RESP_NOT_FOUND).await?;
        return Ok(());
    };

    if let Some(auth_val) = &auth {
        let carrier = query.map(|q| SecretCarrier::Query(q.to_owned()));
        let stream_name = key.stream().to_owned();
        if auth_val.authenticate(&stream_name, &carrier, true).is_err() {
            write_half.write_all(RESP_UNAUTHORIZED).await?;
            return Ok(());
        }
    }

    let policy = LagPolicy::LiveSmooth { initial_gops: 1 };
    let Some((stream, reader)) = hub
        .subscribe_or_pull(&key, policy, Duration::from_secs(5))
        .await
    else {
        write_half.write_all(RESP_NOT_FOUND).await?;
        return Ok(());
    };
    let reader =
        stream.upgrade_aac_reader(reader, policy, xiu_codec::transcode::opus_to_aac_bridge);

    let remote_str = remote_addr.to_string();
    hub.notify_play(&key, "httpflv", Some(&remote_str));
    let res = stream_flv_session(read_half, write_half, reader).await;
    hub.notify_stop(&key, "httpflv", Some(&remote_str));
    res
}

async fn read_http_header(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
) -> Result<Vec<u8>, HttpFlvError> {
    let mut buf = Vec::with_capacity(512);
    let mut scratch = [0u8; 1024];
    let read_fut = async {
        loop {
            let n = reader.read(&mut scratch).await?;
            if n == 0 {
                return Err(HttpFlvError::InvalidRequest("unexpected eof"));
            }
            buf.extend_from_slice(&scratch[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(buf);
            }
            if buf.len() > MAX_REQ_HEADER_BYTES {
                return Err(HttpFlvError::InvalidRequest("header too large"));
            }
        }
    };
    tokio::time::timeout(REQ_READ_TIMEOUT, read_fut)
        .await
        .map_err(|_| HttpFlvError::InvalidRequest("header read timeout"))?
}
