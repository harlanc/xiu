//! Concrete dual-mode transport abstraction unifying Raw QUIC (`ALPN = "moqt-22"`)
//! and single-session HTTP/3 WebTransport (`ALPN = "h3"`, `WT-Protocol: "moqt-22"`).

use std::{
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use url::Url;

use crate::{
    error::MoqtSessionCode,
    h3_wt::{
        accept_webtransport, connect_webtransport, wt_error_from_http3, wt_error_to_http3,
        H3WtError, WebTransportState,
    },
    tls::{MoqTlsError, ALPN_H3, ALPN_MOQT_22, ALPN_MOQT_22_STR},
};

/// Active wire transport mode of a [`MoqTransportSession`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MoqTransportMode {
    /// Native MOQT over Raw QUIC (`ALPN = "moqt-22"`).
    RawQuic,
    /// MOQT over HTTP/3 WebTransport (`ALPN = "h3"`).
    WebTransport,
}

/// Unified transport-layer error preserving application session & stream reset error codes.
#[derive(Debug, thiserror::Error)]
pub enum MoqTransportError {
    #[error("TLS error: {0}")]
    Tls(#[from] MoqTlsError),

    #[error("HTTP/3 WebTransport error: {0}")]
    WebTransport(#[from] H3WtError),

    #[error("QUIC connect initiation error: {0}")]
    Connect(#[from] quinn::ConnectError),

    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),

    #[error("unsupported or missing TLS ALPN: {0}")]
    UnsupportedAlpn(String),

    #[error("invalid MoQ endpoint URL: {0}")]
    InvalidUrl(String),

    #[error("DNS resolution error: {0}")]
    Resolve(String),

    #[error("stream reset by peer with MOQT code 0x{0:x}")]
    StreamReset(u32),

    #[error("stream stopped by peer (STOP_SENDING) with MOQT code 0x{0:x}")]
    StreamStopped(u32),

    #[error("HTTP/3 stream terminated with unmapped H3 code 0x{0:x}")]
    Http3StreamError(u64),

    #[error("stream already closed")]
    ClosedStream,

    #[error("unexpected EOF before exact read completed")]
    UnexpectedEof,

    #[error("stream exceeded maximum read limit ({0} bytes)")]
    ReadTooLong(usize),

    #[error("session closed by peer (code=0x{code:x}, reason={reason:?})")]
    SessionClosed { code: u32, reason: String },
}

impl MoqTransportError {
    /// Extracts the 32-bit MOQT stream reset code if the peer sent `RESET_STREAM`.
    #[inline]
    pub const fn stream_reset_code(&self) -> Option<u32> {
        match self {
            Self::StreamReset(c) => Some(*c),
            _ => None,
        }
    }

    /// Extracts the 32-bit MOQT stream stop code if the peer sent `STOP_SENDING`.
    #[inline]
    pub const fn stream_stopped_code(&self) -> Option<u32> {
        match self {
            Self::StreamStopped(c) => Some(*c),
            _ => None,
        }
    }

    /// Extracts `(code, reason)` if the session was closed cleanly at the application layer.
    #[inline]
    pub fn session_close(&self) -> Option<(u32, &str)> {
        match self {
            Self::SessionClosed { code, reason } => Some((*code, reason.as_str())),
            _ => None,
        }
    }
}

struct RawQuicMeta {
    path: String,
    raw_query: Option<String>,
    authority: Option<String>,
    url: Option<Url>,
}

enum SessionInnerMode {
    RawQuic(RawQuicMeta),
    WebTransport(Arc<WebTransportState>),
}

struct SessionInner {
    conn: quinn::Connection,
    mode: SessionInnerMode,
}

/// Concrete dual-mode QUIC / HTTP/3 WebTransport session handle.
#[derive(Clone)]
pub struct MoqTransportSession {
    inner: Arc<SessionInner>,
}

impl MoqTransportSession {
    /// Accepts an established [`quinn::Connection`], demultiplexing Raw QUIC (`moqt-22`)
    /// vs single-session HTTP/3 WebTransport (`h3`) by negotiated TLS ALPN.
    pub async fn accept(conn: quinn::Connection) -> Result<Self, MoqTransportError> {
        let (alpn, sni) = extract_handshake_info(&conn);
        match alpn.as_deref() {
            Some(ALPN_MOQT_22) => Ok(Self {
                inner: Arc::new(SessionInner {
                    conn,
                    mode: SessionInnerMode::RawQuic(RawQuicMeta {
                        path: "/".to_owned(),
                        raw_query: None,
                        authority: sni,
                        url: None,
                    }),
                }),
            }),
            Some(ALPN_H3) => {
                let wt = accept_webtransport(&conn).await?;
                Ok(Self {
                    inner: Arc::new(SessionInner {
                        conn,
                        mode: SessionInnerMode::WebTransport(wt),
                    }),
                })
            }
            other => {
                let label = other
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_else(|| "<none>".to_owned());
                conn.close(
                    quinn::VarInt::from_u32(MoqtSessionCode::VersionNegotiationFailed.as_u32()),
                    b"unsupported ALPN",
                );
                Err(MoqTransportError::UnsupportedAlpn(label))
            }
        }
    }

    /// Awaits an incoming [`quinn::Incoming`] handshake and runs [`Self::accept`].
    pub async fn accept_incoming(incoming: quinn::Incoming) -> Result<Self, MoqTransportError> {
        let conn = incoming.await?;
        Self::accept(conn).await
    }

    /// Dials a Raw QUIC (`ALPN = "moqt-22"`) session to `url` (e.g. `moqt://host:4443/app/stream`).
    pub async fn connect_raw_quic(
        endpoint: &quinn::Endpoint,
        client_config: quinn::ClientConfig,
        url: &Url,
    ) -> Result<Self, MoqTransportError> {
        let (remote_addr, server_name) = resolve_url_target(endpoint, url).await?;
        Self::connect_raw_quic_addr(endpoint, client_config, remote_addr, &server_name, url).await
    }

    /// Dials a Raw QUIC (`ALPN = "moqt-22"`) session to an explicit `remote_addr`.
    pub async fn connect_raw_quic_addr(
        endpoint: &quinn::Endpoint,
        client_config: quinn::ClientConfig,
        remote_addr: SocketAddr,
        server_name: &str,
        url: &Url,
    ) -> Result<Self, MoqTransportError> {
        let conn = endpoint
            .connect_with(client_config, remote_addr, server_name)?
            .await?;
        let (alpn, _) = extract_handshake_info(&conn);
        if alpn.as_deref() != Some(ALPN_MOQT_22) {
            let label = alpn
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_else(|| "<none>".to_owned());
            conn.close(
                quinn::VarInt::from_u32(MoqtSessionCode::VersionNegotiationFailed.as_u32()),
                b"expected moqt-22 ALPN",
            );
            return Err(MoqTransportError::UnsupportedAlpn(label));
        }

        let path = if url.path().is_empty() {
            "/".to_owned()
        } else {
            url.path().to_owned()
        };
        let authority = url.host_str().map(|h| match url.port() {
            Some(p) => format!("{h}:{p}"),
            None => h.to_owned(),
        });

        Ok(Self {
            inner: Arc::new(SessionInner {
                conn,
                mode: SessionInnerMode::RawQuic(RawQuicMeta {
                    path,
                    raw_query: url.query().map(str::to_owned),
                    authority,
                    url: Some(url.clone()),
                }),
            }),
        })
    }

    /// Dials an HTTP/3 WebTransport (`ALPN = "h3"`, `WT-Available-Protocols: "moqt-22"`) session to `url`.
    pub async fn connect_webtransport(
        endpoint: &quinn::Endpoint,
        client_config: quinn::ClientConfig,
        url: &Url,
    ) -> Result<Self, MoqTransportError> {
        let (remote_addr, server_name) = resolve_url_target(endpoint, url).await?;
        Self::connect_webtransport_addr(endpoint, client_config, remote_addr, &server_name, url)
            .await
    }

    /// Dials an HTTP/3 WebTransport (`ALPN = "h3"`) session to an explicit `remote_addr`.
    pub async fn connect_webtransport_addr(
        endpoint: &quinn::Endpoint,
        client_config: quinn::ClientConfig,
        remote_addr: SocketAddr,
        server_name: &str,
        url: &Url,
    ) -> Result<Self, MoqTransportError> {
        let conn = endpoint
            .connect_with(client_config, remote_addr, server_name)?
            .await?;
        let (alpn, _) = extract_handshake_info(&conn);
        if alpn.as_deref() != Some(ALPN_H3) {
            let label = alpn
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_else(|| "<none>".to_owned());
            conn.close(quinn::VarInt::from_u32(0x0101), b"expected h3 ALPN");
            return Err(MoqTransportError::UnsupportedAlpn(label));
        }

        let wt = connect_webtransport(&conn, url).await?;
        Ok(Self {
            inner: Arc::new(SessionInner {
                conn,
                mode: SessionInnerMode::WebTransport(wt),
            }),
        })
    }

    /// Returns whether this session runs over Raw QUIC or HTTP/3 WebTransport.
    #[inline]
    pub fn mode(&self) -> MoqTransportMode {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => MoqTransportMode::RawQuic,
            SessionInnerMode::WebTransport(_) => MoqTransportMode::WebTransport,
        }
    }

    /// Negotiated MOQT protocol token (`"moqt-22"`).
    #[inline]
    pub fn protocol(&self) -> &str {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => ALPN_MOQT_22_STR,
            SessionInnerMode::WebTransport(wt) => wt
                .negotiated_protocol
                .as_deref()
                .unwrap_or(ALPN_MOQT_22_STR),
        }
    }

    /// Connection URI path (from Extended `CONNECT :path` in WebTransport, or dial URL / `"/"` in Raw QUIC).
    #[inline]
    pub fn connection_path(&self) -> &str {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(meta) => &meta.path,
            SessionInnerMode::WebTransport(wt) => &wt.path,
        }
    }

    /// Connection URI query string without leading `'?'`, if present.
    #[inline]
    pub fn raw_query(&self) -> Option<&str> {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(meta) => meta.raw_query.as_deref(),
            SessionInnerMode::WebTransport(wt) => wt.raw_query.as_deref(),
        }
    }

    /// Connection `:authority` (WebTransport) or TLS SNI / host (Raw QUIC).
    #[inline]
    pub fn authority(&self) -> Option<&str> {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(meta) => meta.authority.as_deref(),
            SessionInnerMode::WebTransport(wt) => Some(wt.authority.as_str()),
        }
    }

    /// Full connection [`Url`] if established via HTTP/3 WebTransport or dialed as a client.
    #[inline]
    pub fn connect_url(&self) -> Option<&Url> {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(meta) => meta.url.as_ref(),
            SessionInnerMode::WebTransport(wt) => Some(&wt.connect_url),
        }
    }

    /// Remote peer UDP [`SocketAddr`].
    #[inline]
    pub fn remote_address(&self) -> SocketAddr {
        self.inner.conn.remote_address()
    }

    /// Process-unique stable identifier for this QUIC connection.
    #[inline]
    pub fn stable_id(&self) -> usize {
        self.inner.conn.stable_id()
    }

    /// Current smoothed RTT estimate from the underlying QUIC connection.
    #[inline]
    pub fn rtt(&self) -> Duration {
        self.inner.conn.rtt()
    }

    /// Opens an outbound unidirectional MOQT stream (`Control` or `Subgroup` data stream).
    pub async fn open_uni(&self) -> Result<MoqSendStream, MoqTransportError> {
        let send = self
            .inner
            .conn
            .open_uni()
            .await
            .map_err(|e| self.map_conn_error(e))?;
        let (mode, prefix) = match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => (MoqTransportMode::RawQuic, Bytes::new()),
            SessionInnerMode::WebTransport(wt) => {
                (MoqTransportMode::WebTransport, wt.header_uni.clone())
            }
        };
        Ok(MoqSendStream::new(send, mode, prefix))
    }

    /// Accepts the next inbound unidirectional MOQT stream (with any WebTransport `0x54` header stripped).
    pub async fn accept_uni(&self) -> Result<MoqRecvStream, MoqTransportError> {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => {
                let recv = self
                    .inner
                    .conn
                    .accept_uni()
                    .await
                    .map_err(|e| self.map_conn_error(e))?;
                Ok(MoqRecvStream::new(recv, MoqTransportMode::RawQuic))
            }
            SessionInnerMode::WebTransport(wt) => {
                let recv = wt
                    .accept_uni(&self.inner.conn)
                    .await
                    .map_err(|e| self.map_conn_error(e))?;
                Ok(MoqRecvStream::new(recv, MoqTransportMode::WebTransport))
            }
        }
    }

    /// Opens an outbound bidirectional MOQT request stream.
    pub async fn open_bi(&self) -> Result<MoqBiStream, MoqTransportError> {
        let (send, recv) = self
            .inner
            .conn
            .open_bi()
            .await
            .map_err(|e| self.map_conn_error(e))?;
        let (mode, prefix) = match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => (MoqTransportMode::RawQuic, Bytes::new()),
            SessionInnerMode::WebTransport(wt) => {
                (MoqTransportMode::WebTransport, wt.header_bi.clone())
            }
        };
        Ok(MoqBiStream {
            send: MoqSendStream::new(send, mode, prefix),
            recv: MoqRecvStream::new(recv, mode),
        })
    }

    /// Accepts the next inbound bidirectional MOQT request stream (with any WebTransport `0x41` header stripped).
    pub async fn accept_bi(&self) -> Result<MoqBiStream, MoqTransportError> {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => {
                let (send, recv) = self
                    .inner
                    .conn
                    .accept_bi()
                    .await
                    .map_err(|e| self.map_conn_error(e))?;
                Ok(MoqBiStream {
                    send: MoqSendStream::new(send, MoqTransportMode::RawQuic, Bytes::new()),
                    recv: MoqRecvStream::new(recv, MoqTransportMode::RawQuic),
                })
            }
            SessionInnerMode::WebTransport(wt) => {
                let (send, recv) = wt
                    .accept_bi(&self.inner.conn)
                    .await
                    .map_err(|e| self.map_conn_error(e))?;
                Ok(MoqBiStream {
                    send: MoqSendStream::new(send, MoqTransportMode::WebTransport, Bytes::new()),
                    recv: MoqRecvStream::new(recv, MoqTransportMode::WebTransport),
                })
            }
        }
    }

    /// Closes the MOQT session with an application error `code` and human-readable `reason`.
    ///
    /// - Raw QUIC: sends QUIC `CONNECTION_CLOSE (Application)` directly with `code`.
    /// - WebTransport: delivers `CLOSE_WEBTRANSPORT_SESSION (0x2843)` capsule on the `CONNECT` stream
    ///   before closing the HTTP/3 connection with `H3_NO_ERROR`.
    pub fn close(&self, code: u32, reason: &str) {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => {
                self.inner
                    .conn
                    .close(quinn::VarInt::from_u32(code), reason.as_bytes());
            }
            SessionInnerMode::WebTransport(wt) => {
                wt.close(self.inner.conn.clone(), code, reason);
            }
        }
    }

    /// Waits until the underlying session closes and returns the mapped close reason.
    pub async fn closed(&self) -> MoqTransportError {
        let err = self.inner.conn.closed().await;
        self.map_conn_error(err)
    }

    /// Non-blocking check returning `Some` once the session has closed.
    pub fn close_reason(&self) -> Option<MoqTransportError> {
        self.inner
            .conn
            .close_reason()
            .map(|e| self.map_conn_error(e))
    }

    fn map_conn_error(&self, err: quinn::ConnectionError) -> MoqTransportError {
        match &self.inner.mode {
            SessionInnerMode::RawQuic(_) => match &err {
                quinn::ConnectionError::ApplicationClosed(app) => {
                    if let Ok(code) = u32::try_from(app.error_code.into_inner()) {
                        return MoqTransportError::SessionClosed {
                            code,
                            reason: String::from_utf8_lossy(&app.reason).into_owned(),
                        };
                    }
                    MoqTransportError::Connection(err)
                }
                _ => MoqTransportError::Connection(err),
            },
            SessionInnerMode::WebTransport(wt) => {
                if let Some((code, reason)) = wt.close_tracker.get() {
                    return MoqTransportError::SessionClosed { code, reason };
                }
                if let quinn::ConnectionError::ApplicationClosed(app) = &err {
                    if let Some(code) = wt_error_from_http3(app.error_code.into_inner()) {
                        return MoqTransportError::SessionClosed {
                            code,
                            reason: String::from_utf8_lossy(&app.reason).into_owned(),
                        };
                    }
                }
                MoqTransportError::Connection(err)
            }
        }
    }
}

/// Bidirectional MOQT request stream pair (`send` + `recv`).
pub struct MoqBiStream {
    pub send: MoqSendStream,
    pub recv: MoqRecvStream,
}

impl MoqBiStream {
    /// Splits this bidirectional stream into independent send and receive halves.
    #[inline]
    pub fn into_split(self) -> (MoqSendStream, MoqRecvStream) {
        (self.send, self.recv)
    }
}

/// Outbound MOQT send stream unifying Raw QUIC and WebTransport prefixing, priority, and `RESET_STREAM`.
pub struct MoqSendStream {
    inner: quinn::SendStream,
    mode: MoqTransportMode,
    /// Coalesced with the first outbound payload write (or flushed on empty `finish()`).
    pending_prefix: Bytes,
}

impl MoqSendStream {
    fn new(inner: quinn::SendStream, mode: MoqTransportMode, pending_prefix: Bytes) -> Self {
        Self {
            inner,
            mode,
            pending_prefix,
        }
    }

    /// Underlying 62-bit QUIC wire stream ID.
    #[inline]
    pub fn id(&self) -> u64 {
        quinn::VarInt::from(self.inner.id()).into_inner()
    }

    /// Sets the QUIC send scheduler priority (`i32`, higher values are transmitted first).
    #[inline]
    pub fn set_priority(&self, priority: i32) {
        let _ = self.inner.set_priority(priority);
    }

    /// Reads back the current stream scheduler priority.
    #[inline]
    pub fn priority(&self) -> Option<i32> {
        self.inner.priority().ok()
    }

    /// Writes some bytes from `buf`, returning the number of payload bytes written.
    pub async fn write(&mut self, buf: &[u8]) -> Result<usize, MoqTransportError> {
        self.flush_prefix().await?;
        self.inner
            .write(buf)
            .await
            .map_err(|e| map_write_error(self.mode, e))
    }

    /// Writes the entire `buf` to the stream.
    pub async fn write_all(&mut self, buf: &[u8]) -> Result<(), MoqTransportError> {
        if !self.pending_prefix.is_empty() {
            let prefix = std::mem::take(&mut self.pending_prefix);
            let mut chunks = [prefix, Bytes::copy_from_slice(buf)];
            return self
                .inner
                .write_all_chunks(&mut chunks)
                .await
                .map_err(|e| map_write_error(self.mode, e));
        }
        self.inner
            .write_all(buf)
            .await
            .map_err(|e| map_write_error(self.mode, e))
    }

    /// Sends a single [`Bytes`] chunk zero-copy, coalescing any pending WebTransport stream header.
    pub async fn write_chunk(&mut self, chunk: Bytes) -> Result<(), MoqTransportError> {
        if !self.pending_prefix.is_empty() {
            let prefix = std::mem::take(&mut self.pending_prefix);
            let mut chunks = [prefix, chunk];
            return self
                .inner
                .write_all_chunks(&mut chunks)
                .await
                .map_err(|e| map_write_error(self.mode, e));
        }
        self.inner
            .write_chunk(chunk)
            .await
            .map_err(|e| map_write_error(self.mode, e))
    }

    /// Sends a slice of [`Bytes`] chunks zero-copy using vectored QUIC buffer insertion.
    pub async fn write_chunks(&mut self, chunks: &mut [Bytes]) -> Result<(), MoqTransportError> {
        self.flush_prefix().await?;
        self.inner
            .write_all_chunks(chunks)
            .await
            .map_err(|e| map_write_error(self.mode, e))
    }

    /// Queues `FIN` on the send stream (flushing any pending WebTransport stream header first).
    pub async fn finish(&mut self) -> Result<(), MoqTransportError> {
        self.flush_prefix().await?;
        self.inner
            .finish()
            .map_err(|_| MoqTransportError::ClosedStream)
    }

    /// Waits until the peer either acknowledges all data up to `FIN` (`Ok(None)`)
    /// or sends `STOP_SENDING` (`Ok(Some(moqt_code))`).
    pub async fn stopped(&mut self) -> Result<Option<u32>, MoqTransportError> {
        match self.inner.stopped().await {
            Ok(None) => Ok(None),
            Ok(Some(raw_code)) => match decode_peer_stream_code(self.mode, raw_code.into_inner()) {
                Some(app_code) => Ok(Some(app_code)),
                None => Err(MoqTransportError::Http3StreamError(raw_code.into_inner())),
            },
            Err(_) => Err(MoqTransportError::ClosedStream),
        }
    }

    /// Abruptly resets this outbound stream (`RESET_STREAM`) with 32-bit MOQT error `code`
    /// (automatically mapped into HTTP/3 WebTransport error space when in WebTransport mode).
    pub fn reset(&mut self, code: u32) {
        self.pending_prefix = Bytes::new();
        let wire_code = encode_local_stream_code(self.mode, code);
        let _ = self.inner.reset(wire_code);
    }

    async fn flush_prefix(&mut self) -> Result<(), MoqTransportError> {
        if !self.pending_prefix.is_empty() {
            let prefix = std::mem::take(&mut self.pending_prefix);
            self.inner
                .write_chunk(prefix)
                .await
                .map_err(|e| map_write_error(self.mode, e))?;
        }
        Ok(())
    }
}

impl AsyncWrite for MoqSendStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        while !this.pending_prefix.is_empty() {
            match <quinn::SendStream as AsyncWrite>::poll_write(
                Pin::new(&mut this.inner),
                cx,
                &this.pending_prefix,
            ) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write WebTransport stream header",
                    )))
                }
                Poll::Ready(Ok(n)) => this.pending_prefix.advance(n),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        <quinn::SendStream as AsyncWrite>::poll_write(Pin::new(&mut this.inner), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        while !this.pending_prefix.is_empty() {
            match <quinn::SendStream as AsyncWrite>::poll_write(
                Pin::new(&mut this.inner),
                cx,
                &this.pending_prefix,
            ) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to flush WebTransport stream header",
                    )))
                }
                Poll::Ready(Ok(n)) => this.pending_prefix.advance(n),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        <quinn::SendStream as AsyncWrite>::poll_flush(Pin::new(&mut this.inner), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                <quinn::SendStream as AsyncWrite>::poll_shutdown(Pin::new(&mut self.inner), cx)
            }
            other => other,
        }
    }
}

/// Inbound MOQT receive stream unifying Raw QUIC and WebTransport `STOP_SENDING` / `RESET_STREAM` codes.
pub struct MoqRecvStream {
    inner: quinn::RecvStream,
    mode: MoqTransportMode,
}

impl MoqRecvStream {
    fn new(inner: quinn::RecvStream, mode: MoqTransportMode) -> Self {
        Self { inner, mode }
    }

    /// Underlying 62-bit QUIC wire stream ID.
    #[inline]
    pub fn id(&self) -> u64 {
        quinn::VarInt::from(self.inner.id()).into_inner()
    }

    /// Reads bytes into `buf`, returning `Ok(None)` on clean `FIN`.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<Option<usize>, MoqTransportError> {
        self.inner
            .read(buf)
            .await
            .map_err(|e| map_read_error(self.mode, e))
    }

    /// Reads the exact length of `buf`, returning `UnexpectedEof` if `FIN` arrives early.
    pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), MoqTransportError> {
        self.inner.read_exact(buf).await.map_err(|e| match e {
            quinn::ReadExactError::FinishedEarly(_) => MoqTransportError::UnexpectedEof,
            quinn::ReadExactError::ReadError(re) => map_read_error(self.mode, re),
        })
    }

    /// Reads the next contiguous [`Bytes`] chunk zero-copy up to `max_length` bytes (`Ok(None)` on `FIN`).
    pub async fn read_chunk(
        &mut self,
        max_length: usize,
    ) -> Result<Option<Bytes>, MoqTransportError> {
        self.inner
            .read_chunk(max_length, true)
            .await
            .map(|opt| opt.map(|chunk| chunk.bytes))
            .map_err(|e| map_read_error(self.mode, e))
    }

    /// Reads all remaining stream bytes up to `size_limit`.
    pub async fn read_to_end(&mut self, size_limit: usize) -> Result<Vec<u8>, MoqTransportError> {
        self.inner
            .read_to_end(size_limit)
            .await
            .map_err(|e| match e {
                quinn::ReadToEndError::Read(re) => map_read_error(self.mode, re),
                quinn::ReadToEndError::TooLong => MoqTransportError::ReadTooLong(size_limit),
            })
    }

    /// Signals the peer to stop transmitting (`STOP_SENDING`) with 32-bit MOQT error `code`
    /// (automatically mapped into HTTP/3 WebTransport error space when in WebTransport mode).
    pub fn stop(&mut self, code: u32) {
        let wire_code = encode_local_stream_code(self.mode, code);
        let _ = self.inner.stop(wire_code);
    }
}

impl AsyncRead for MoqRecvStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

// ── Error Mapping & Endpoint Dialing Helpers ────────────────────────────────

#[inline]
fn encode_local_stream_code(mode: MoqTransportMode, code: u32) -> quinn::VarInt {
    match mode {
        MoqTransportMode::RawQuic => quinn::VarInt::from_u32(code),
        MoqTransportMode::WebTransport => {
            quinn::VarInt::from_u64(wt_error_to_http3(code)).expect("WT HTTP/3 code fits 62-bit")
        }
    }
}

#[inline]
fn decode_peer_stream_code(mode: MoqTransportMode, wire_code: u64) -> Option<u32> {
    match mode {
        MoqTransportMode::RawQuic => {
            wt_error_from_http3(wire_code).or_else(|| u32::try_from(wire_code).ok())
        }
        MoqTransportMode::WebTransport => wt_error_from_http3(wire_code),
    }
}

fn map_write_error(mode: MoqTransportMode, err: quinn::WriteError) -> MoqTransportError {
    match err {
        quinn::WriteError::Stopped(raw) => match decode_peer_stream_code(mode, raw.into_inner()) {
            Some(code) => MoqTransportError::StreamStopped(code),
            None => MoqTransportError::Http3StreamError(raw.into_inner()),
        },
        quinn::WriteError::ConnectionLost(ce) => MoqTransportError::Connection(ce),
        quinn::WriteError::ClosedStream | quinn::WriteError::ZeroRttRejected => {
            MoqTransportError::ClosedStream
        }
    }
}

fn map_read_error(mode: MoqTransportMode, err: quinn::ReadError) -> MoqTransportError {
    match err {
        quinn::ReadError::Reset(raw) => match decode_peer_stream_code(mode, raw.into_inner()) {
            Some(code) => MoqTransportError::StreamReset(code),
            None => MoqTransportError::Http3StreamError(raw.into_inner()),
        },
        quinn::ReadError::ConnectionLost(ce) => MoqTransportError::Connection(ce),
        quinn::ReadError::ClosedStream
        | quinn::ReadError::IllegalOrderedRead
        | quinn::ReadError::ZeroRttRejected => MoqTransportError::ClosedStream,
    }
}

fn extract_handshake_info(conn: &quinn::Connection) -> (Option<Vec<u8>>, Option<String>) {
    let Some(any) = conn.handshake_data() else {
        return (None, None);
    };
    let Ok(hs) = any.downcast::<quinn::crypto::rustls::HandshakeData>() else {
        return (None, None);
    };
    (hs.protocol, hs.server_name)
}

async fn resolve_url_target(
    endpoint: &quinn::Endpoint,
    url: &Url,
) -> Result<(SocketAddr, String), MoqTransportError> {
    let host = url
        .host()
        .ok_or_else(|| MoqTransportError::InvalidUrl("URL missing host".to_owned()))?;
    let port = url.port().unwrap_or(443);

    let server_name = match &host {
        url::Host::Ipv6(ip) => ip.to_string(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Domain(d) => (*d).to_owned(),
    };

    match host {
        url::Host::Ipv4(ip) => Ok((SocketAddr::new(IpAddr::V4(ip), port), server_name)),
        url::Host::Ipv6(ip) => Ok((SocketAddr::new(IpAddr::V6(ip), port), server_name)),
        url::Host::Domain(domain) => {
            let local_v4 = endpoint.local_addr().map(|a| a.is_ipv4()).unwrap_or(true);
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|e| MoqTransportError::Resolve(e.to_string()))?
                .collect();
            if addrs.is_empty() {
                return Err(MoqTransportError::Resolve(format!(
                    "no addresses resolved for {domain}:{port}"
                )));
            }
            // Prefer matching IP family so an IPv4-bound client socket (`0.0.0.0:0`) doesn't pick
            // macOS's `::1` first entry for `localhost`.
            let picked = addrs
                .iter()
                .copied()
                .find(|a| a.is_ipv4() == local_v4)
                .unwrap_or(addrs[0]);
            Ok((picked, server_name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        error::MoqtStreamResetCode,
        h3_wt::{
            encode_h3_control_settings_stream, encode_h3_frame, qpack_encode_connect_request,
            H3_FRAME_HEADERS, H3_STREAM_QPACK_DECODER, H3_STREAM_QPACK_ENCODER,
            H3_STREAM_WEBTRANSPORT_UNI,
        },
        tls::{build_quinn_client_config_for_fingerprints, MoqTlsIdentity},
        varint::encode_varint,
    };
    use bytes::BytesMut;

    fn spawn_dual_alpn_server() -> (MoqTlsIdentity, quinn::Endpoint, SocketAddr) {
        let identity = MoqTlsIdentity::generate_self_signed(&[]).unwrap();
        let server_cfg = identity.build_quinn_server_config().unwrap();
        let endpoint = quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        (identity, endpoint, addr)
    }

    fn make_client_endpoint() -> quinn::Endpoint {
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn loopback_raw_quic_moqt22_concurrent_bidi_and_uni_streams() {
        let (identity, server_ep, addr) = spawn_dual_alpn_server();
        let fp = *identity.sha256_fingerprint();

        let server_task = tokio::spawn(async move {
            let incoming = server_ep.accept().await.expect("incoming conn");
            let session = MoqTransportSession::accept_incoming(incoming)
                .await
                .expect("accept raw quic");
            assert_eq!(session.mode(), MoqTransportMode::RawQuic);
            assert_eq!(session.protocol(), "moqt-22");
            assert_eq!(session.connection_path(), "/");
            assert_eq!(session.raw_query(), None);

            // Concurrently accept 4 bidi streams (echo back reversed) and 4 uni streams,
            // while opening 2 server->client uni GOP streams with priority!
            let s_bidi = session.clone();
            let bidi_job = tokio::spawn(async move {
                for _ in 0..4 {
                    let mut bi = s_bidi.accept_bi().await.unwrap();
                    let req = bi.recv.read_to_end(1024).await.unwrap();
                    let rev: Vec<u8> = req.into_iter().rev().collect();
                    bi.send.write_all(&rev).await.unwrap();
                    bi.send.finish().await.unwrap();
                }
            });

            let s_uni_in = session.clone();
            let uni_in_job = tokio::spawn(async move {
                let mut payloads = Vec::new();
                for _ in 0..4 {
                    let mut recv = s_uni_in.accept_uni().await.unwrap();
                    payloads.push(recv.read_to_end(4096).await.unwrap());
                }
                payloads.sort();
                payloads
            });

            for idx in 0..2u8 {
                let mut send = session.open_uni().await.unwrap();
                send.set_priority(10_000 + i32::from(idx));
                assert_eq!(send.priority(), Some(10_000 + i32::from(idx)));
                send.write_chunk(Bytes::from(vec![0xAA, idx]))
                    .await
                    .unwrap();
                send.finish().await.unwrap();
            }

            bidi_job.await.unwrap();
            let got_unis = uni_in_job.await.unwrap();
            assert_eq!(
                got_unis,
                vec![
                    b"uni-0".to_vec(),
                    b"uni-1".to_vec(),
                    b"uni-2".to_vec(),
                    b"uni-3".to_vec()
                ]
            );
            let err = session.closed().await;
            assert_eq!(err.session_close(), Some((0, "done")));
        });

        let client_ep = make_client_endpoint();
        let client_cfg =
            build_quinn_client_config_for_fingerprints(vec![fp], &[ALPN_MOQT_22]).unwrap();
        let url = Url::parse(&format!("moqt://{addr}/live/raw.msf?token=xyz")).unwrap();
        let client = MoqTransportSession::connect_raw_quic(&client_ep, client_cfg, &url)
            .await
            .expect("connect raw quic");
        assert_eq!(client.mode(), MoqTransportMode::RawQuic);
        assert_eq!(client.connection_path(), "/live/raw.msf");
        assert_eq!(client.raw_query(), Some("token=xyz"));

        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..4u8 {
            let c = client.clone();
            tasks.spawn(async move {
                let mut bi = c.open_bi().await.unwrap();
                let msg = vec![10, 20, 30, i];
                bi.send.write_all(&msg).await.unwrap();
                bi.send.finish().await.unwrap();
                let resp = bi.recv.read_to_end(1024).await.unwrap();
                assert_eq!(resp, vec![i, 30, 20, 10]);

                let mut uni = c.open_uni().await.unwrap();
                uni.write_all(format!("uni-{i}").as_bytes()).await.unwrap();
                uni.finish().await.unwrap();
            });
        }
        while let Some(r) = tasks.join_next().await {
            r.unwrap();
        }

        let mut srv_gop = Vec::new();
        for _ in 0..2 {
            let mut r = client.accept_uni().await.unwrap();
            srv_gop.push(r.read_to_end(64).await.unwrap());
        }
        srv_gop.sort();
        assert_eq!(srv_gop, vec![vec![0xAA, 0], vec![0xAA, 1]]);

        client.close(0, "done");
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn loopback_h3_webtransport_moqt22_concurrent_streams_and_close_capsule() {
        let (identity, server_ep, addr) = spawn_dual_alpn_server();
        let fp = *identity.sha256_fingerprint();

        let server_task = tokio::spawn(async move {
            let incoming = server_ep.accept().await.unwrap();
            let session = MoqTransportSession::accept_incoming(incoming)
                .await
                .expect("accept h3 webtransport");
            assert_eq!(session.mode(), MoqTransportMode::WebTransport);
            assert_eq!(session.protocol(), "moqt-22");
            assert_eq!(session.connection_path(), "/live/cam.msf");
            assert_eq!(session.raw_query(), Some("token=wt123&audio=opus"));

            // Echo 4 concurrent WebTransport bidi (0x41) streams & read 4 concurrent uni (0x54) streams
            let s_bi = session.clone();
            let bi_handle = tokio::spawn(async move {
                for _ in 0..4 {
                    let mut bi = s_bi.accept_bi().await.unwrap();
                    let data = bi.recv.read_to_end(4096).await.unwrap();
                    bi.send
                        .write_chunks(&mut [Bytes::from_static(b"ok:"), Bytes::from(data)])
                        .await
                        .unwrap();
                    bi.send.finish().await.unwrap();
                }
            });

            let s_uni = session.clone();
            let uni_handle = tokio::spawn(async move {
                let mut items = Vec::new();
                for _ in 0..4 {
                    let mut recv = s_uni.accept_uni().await.unwrap();
                    items.push(recv.read_to_end(4096).await.unwrap());
                }
                items.sort();
                items
            });

            // Server -> Client WebTransport unidirectional streams (including an empty FIN stream!)
            let mut empty_uni = session.open_uni().await.unwrap();
            empty_uni.set_priority(i32::MAX);
            empty_uni.finish().await.unwrap();

            let mut media_uni = session.open_uni().await.unwrap();
            media_uni.set_priority(1_000_000);
            media_uni
                .write_chunk(Bytes::from_static(b"catalog-json"))
                .await
                .unwrap();
            media_uni.finish().await.unwrap();

            bi_handle.await.unwrap();
            let unis = uni_handle.await.unwrap();
            assert_eq!(
                unis,
                vec![
                    b"wt-uni-0".to_vec(),
                    b"wt-uni-1".to_vec(),
                    b"wt-uni-2".to_vec(),
                    b"wt-uni-3".to_vec()
                ]
            );

            // Wait for CLOSE_WEBTRANSPORT_SESSION (0x2843) capsule from client
            let close_err = session.closed().await;
            assert_eq!(close_err.session_close(), Some((0x10, "goaway_timeout")));
        });

        let client_ep = make_client_endpoint();
        let client_cfg = build_quinn_client_config_for_fingerprints(vec![fp], &[ALPN_H3]).unwrap();
        let url = Url::parse(&format!(
            "https://{addr}/live/cam.msf?token=wt123&audio=opus"
        ))
        .unwrap();
        let client = MoqTransportSession::connect_webtransport(&client_ep, client_cfg, &url)
            .await
            .expect("connect webtransport");
        assert_eq!(client.mode(), MoqTransportMode::WebTransport);
        assert_eq!(client.protocol(), "moqt-22");
        assert_eq!(client.connection_path(), "/live/cam.msf");
        assert_eq!(client.raw_query(), Some("token=wt123&audio=opus"));

        let mut set = tokio::task::JoinSet::new();
        for i in 0..4u8 {
            let c = client.clone();
            set.spawn(async move {
                let mut bi = c.open_bi().await.unwrap();
                let payload = format!("req-{i}");
                bi.send.write_all(payload.as_bytes()).await.unwrap();
                bi.send.finish().await.unwrap();
                let echoed = bi.recv.read_to_end(1024).await.unwrap();
                assert_eq!(echoed, format!("ok:req-{i}").into_bytes());

                let mut uni = c.open_uni().await.unwrap();
                uni.write_chunk(Bytes::from(format!("wt-uni-{i}")))
                    .await
                    .unwrap();
                uni.finish().await.unwrap();
            });
        }
        while let Some(res) = set.join_next().await {
            res.unwrap();
        }

        let mut got_srv = Vec::new();
        for _ in 0..2 {
            let mut recv = client.accept_uni().await.unwrap();
            got_srv.push(recv.read_to_end(1024).await.unwrap());
        }
        got_srv.sort();
        assert_eq!(got_srv, vec![b"".to_vec(), b"catalog-json".to_vec()]);

        client.close(0x10, "goaway_timeout");
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn early_qpack_grease_stalled_and_wt_uni_streams_do_not_deadlock() {
        let (identity, server_ep, addr) = spawn_dual_alpn_server();
        let fp = *identity.sha256_fingerprint();

        let server_task = tokio::spawn(async move {
            let incoming = server_ep.accept().await.unwrap();
            let session = tokio::time::timeout(
                Duration::from_secs(3),
                MoqTransportSession::accept_incoming(incoming),
            )
            .await
            .expect("must not deadlock on stalled/early uni streams")
            .expect("WebTransport handshake must succeed");

            // The eager 0x54 WebTransport stream opened BEFORE 0x00 SETTINGS must arrive intact!
            let mut early_uni = session.accept_uni().await.unwrap();
            let data = early_uni.read_to_end(256).await.unwrap();
            assert_eq!(data, b"eager-setup-before-settings");
            session
        });

        let client_ep = make_client_endpoint();
        let client_cfg = build_quinn_client_config_for_fingerprints(vec![fp], &[ALPN_H3]).unwrap();
        let raw_conn = client_ep
            .connect_with(client_cfg, addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        // 1) Open a stalled unidirectional stream that writes 1 byte of a 4-byte varint (`0x80`)
        //    and NEVER finishes its header!
        let mut stalled_uni = raw_conn.open_uni().await.unwrap();
        stalled_uni.write_all(&[0x80]).await.unwrap();

        // 2) Open QPACK Encoder (0x02) & QPACK Decoder (0x03) streams BEFORE Control (0x00)
        let mut qpack_enc = raw_conn.open_uni().await.unwrap();
        qpack_enc
            .write_all(&[H3_STREAM_QPACK_ENCODER as u8])
            .await
            .unwrap();
        let mut qpack_dec = raw_conn.open_uni().await.unwrap();
        qpack_dec
            .write_all(&[H3_STREAM_QPACK_DECODER as u8])
            .await
            .unwrap();

        // 3) Open an HTTP/3 GREASE unidirectional stream (`0x21`)
        let mut grease_uni = raw_conn.open_uni().await.unwrap();
        grease_uni.write_all(&[0x21, 0xAA, 0xBB]).await.unwrap();

        // 4) Open an eager WebTransport unidirectional stream (`0x54`, `session_id = 0`) BEFORE SETTINGS!
        let mut eager_wt = raw_conn.open_uni().await.unwrap();
        let mut wt_buf = BytesMut::new();
        encode_varint(H3_STREAM_WEBTRANSPORT_UNI, &mut wt_buf).unwrap();
        encode_varint(0, &mut wt_buf).unwrap(); // session_id = 0 (first bidi stream ID)
        wt_buf.extend_from_slice(b"eager-setup-before-settings");
        eager_wt.write_all(&wt_buf).await.unwrap();
        eager_wt.finish().unwrap();

        // 5) Finally send Control (0x00 + SETTINGS) and Extended CONNECT on Bidi #0
        let mut ctrl_send = raw_conn.open_uni().await.unwrap();
        ctrl_send
            .write_all(&encode_h3_control_settings_stream())
            .await
            .unwrap();

        let (mut connect_send, mut connect_recv) = raw_conn.open_bi().await.unwrap();
        let url = Url::parse(&format!("https://{addr}/app/early.msf")).unwrap();
        let qpack =
            qpack_encode_connect_request(&url, &["moqt-22"], &http::HeaderMap::new()).unwrap();
        connect_send
            .write_all(&encode_h3_frame(H3_FRAME_HEADERS, &qpack))
            .await
            .unwrap();

        // Read 200 OK from server
        let mut resp_peek = [0u8; 64];
        let n = connect_recv.read(&mut resp_peek).await.unwrap().unwrap();
        assert!(n > 0);

        let server_session = server_task.await.unwrap();

        // Verify server kept QPACK Encoder & Decoder streams open (did NOT send STOP_SENDING!)
        assert!(
            tokio::time::timeout(Duration::from_millis(40), qpack_enc.stopped())
                .await
                .is_err(),
            "server must keep peer QPACK encoder stream open"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(40), qpack_dec.stopped())
                .await
                .is_err(),
            "server must keep peer QPACK decoder stream open"
        );

        drop(stalled_uni);
        server_session.close(0, "bye");
    }

    #[tokio::test]
    async fn stream_reset_and_stop_error_code_mapping_raw_and_webtransport() {
        for use_wt in [false, true] {
            let (identity, server_ep, addr) = spawn_dual_alpn_server();
            let fp = *identity.sha256_fingerprint();

            let reset_codes = [
                MoqtStreamResetCode::InternalError.as_u32(),
                MoqtStreamResetCode::TooFarBehind.as_u32(),
                0x1e,        // GREASE skip boundary
                0x1234_5678, // multi-byte u32 code
            ];
            let stop_code = MoqtStreamResetCode::Cancelled.as_u32();

            let server_task = tokio::spawn(async move {
                let incoming = server_ep.accept().await.unwrap();
                let session = MoqTransportSession::accept_incoming(incoming)
                    .await
                    .unwrap();

                // 1) Server opens uni streams, writes initial bytes, then resets with each code
                for code in reset_codes {
                    let mut send = session.open_uni().await.unwrap();
                    send.write_all(b"partial-gop").await.unwrap();
                    // Wait until client reads initial bytes and signals ready on bidi
                    let mut ack_bi = session.accept_bi().await.unwrap();
                    let _ = ack_bi.recv.read_to_end(16).await.unwrap();
                    send.reset(code);
                    ack_bi.send.write_all(b"reset-sent").await.unwrap();
                    ack_bi.send.finish().await.unwrap();
                }

                // 2) Client opens a uni stream, server calls `stop(Cancelled)` -> client sees `stopped() == Some(Cancelled)`
                let mut recv = session.accept_uni().await.unwrap();
                let mut one = [0u8; 4];
                recv.read_exact(&mut one).await.unwrap();
                assert_eq!(&one, b"ping");
                recv.stop(stop_code);

                let _ = session.closed().await;
            });

            let client_ep = make_client_endpoint();
            let client = if use_wt {
                let cfg = build_quinn_client_config_for_fingerprints(vec![fp], &[ALPN_H3]).unwrap();
                let url = Url::parse(&format!("https://{addr}/live/reset")).unwrap();
                MoqTransportSession::connect_webtransport(&client_ep, cfg, &url)
                    .await
                    .unwrap()
            } else {
                let cfg =
                    build_quinn_client_config_for_fingerprints(vec![fp], &[ALPN_MOQT_22]).unwrap();
                let url = Url::parse(&format!("moqt://{addr}/live/reset")).unwrap();
                MoqTransportSession::connect_raw_quic(&client_ep, cfg, &url)
                    .await
                    .unwrap()
            };

            for expected_code in reset_codes {
                let mut recv = client.accept_uni().await.unwrap();
                let mut head = [0u8; 11];
                recv.read_exact(&mut head).await.unwrap();
                assert_eq!(&head, b"partial-gop");

                let mut sync_bi = client.open_bi().await.unwrap();
                sync_bi.send.write_all(b"ready").await.unwrap();
                sync_bi.send.finish().await.unwrap();
                let _ = sync_bi.recv.read_to_end(32).await.unwrap();

                let err = recv.read_to_end(1024).await.unwrap_err();
                assert_eq!(
                    err.stream_reset_code(),
                    Some(expected_code),
                    "mode use_wt={use_wt} failed to roundtrip reset code 0x{expected_code:x}: {err:?}"
                );
            }

            let mut client_send = client.open_uni().await.unwrap();
            client_send.write_all(b"ping").await.unwrap();
            let stopped = client_send.stopped().await.unwrap();
            assert_eq!(stopped, Some(stop_code));

            client.close(0, "ok");
            server_task.await.unwrap();
        }
    }
}

#[cfg(test)]
mod stream_io;
