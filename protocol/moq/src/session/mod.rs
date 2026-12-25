//! Asynchronous `moqt-22` session controller: `SETUP (0x2F00)` & `GOAWAY (0x10)` Control
//! stream keep-alive, non-blocking concurrent Uni/Bidi stream dispatch, `RequestId` parity
//! enforcement, and `SUBSCRIBE_NAMESPACE (0x50)` live `<stream>.msf` discovery.

pub mod egress;
pub mod ingest;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Weak,
    },
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use commonlib::auth::Auth;
use parking_lot::{Mutex, RwLock};
use tokio::{
    sync::{watch, Notify},
    task::JoinSet,
};
use tracing::Instrument;
use xiu_core::{
    hub::{Hub, Stream},
    media::StreamKey,
};

use crate::{
    config::MoqServerConfig,
    error::{MoqError, MoqtRequestErrorCode, MoqtSessionCode},
    path::{is_reserved_namespace, ConnectionRouteContext},
    session::{egress::PlayLeaseMap, ingest::IngestState},
    transport::{
        MoqBiStream, MoqRecvStream, MoqSendStream, MoqTransportError, MoqTransportSession,
    },
    varint::Decoder,
    wire::{
        request::{
            Namespace, NamespaceDone, PeerRole, RequestError, RequestIdAllocator,
            RequestIdValidator, RequestMessage, RequestOk, SubscribeNamespace,
        },
        setup::{ControlMessage, GoAway, Setup},
        subgroup::{GroupFlags, GroupHeader},
        MAX_CONTROL_MESSAGE_LEN, MSG_SETUP,
    },
};

const CONTROL_SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME_BUFFER_LEN: usize = MAX_CONTROL_MESSAGE_LEN + 32;
const MAX_GROUP_HEADER_PEEK_LEN: usize = 64;

/// Internal error produced while reading framed `moqt-22` control or request messages.
#[derive(Debug)]
pub(crate) enum SessionStreamError {
    Transport,
    Wire(MoqError),
}

impl From<MoqTransportError> for SessionStreamError {
    fn from(_: MoqTransportError) -> Self {
        Self::Transport
    }
}

impl From<MoqError> for SessionStreamError {
    fn from(e: MoqError) -> Self {
        Self::Wire(e)
    }
}

/// Incremental `u16`-framed `moqt-22` Control / Request stream reader.
pub(crate) struct FramedMessageReader {
    buf: BytesMut,
}

impl FramedMessageReader {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(512),
        }
    }

    pub fn from_buf(buf: BytesMut) -> Self {
        Self { buf }
    }

    pub async fn next_control(
        &mut self,
        recv: &mut MoqRecvStream,
    ) -> Result<Option<ControlMessage>, SessionStreamError> {
        loop {
            if !self.buf.is_empty() {
                match ControlMessage::decode_frame(&self.buf) {
                    Ok((msg, used)) => {
                        self.buf.advance(used);
                        return Ok(Some(msg));
                    }
                    Err(MoqError::UnexpectedEof) => {}
                    Err(e) => return Err(SessionStreamError::Wire(e)),
                }
            }
            if !self.fill_more(recv).await? {
                return Ok(None);
            }
        }
    }

    pub async fn next_request(
        &mut self,
        recv: &mut MoqRecvStream,
    ) -> Result<Option<RequestMessage>, SessionStreamError> {
        loop {
            if !self.buf.is_empty() {
                match RequestMessage::decode_frame(&self.buf) {
                    Ok((msg, used)) => {
                        self.buf.advance(used);
                        return Ok(Some(msg));
                    }
                    Err(MoqError::UnexpectedEof) => {}
                    Err(e) => return Err(SessionStreamError::Wire(e)),
                }
            }
            if !self.fill_more(recv).await? {
                return Ok(None);
            }
        }
    }

    async fn fill_more(&mut self, recv: &mut MoqRecvStream) -> Result<bool, SessionStreamError> {
        if self.buf.len() >= MAX_FRAME_BUFFER_LEN {
            return Err(SessionStreamError::Wire(MoqError::protocol_violation(
                "control/request frame exceeds u16 maximum",
            )));
        }
        let max_read = (MAX_FRAME_BUFFER_LEN - self.buf.len()).min(16 * 1024);
        match recv.read_chunk(max_read).await? {
            Some(chunk) => {
                self.buf.extend_from_slice(&chunk);
                Ok(true)
            }
            None => {
                if self.buf.is_empty() {
                    Ok(false)
                } else {
                    Err(SessionStreamError::Wire(MoqError::protocol_violation(
                        "truncated framed message before stream FIN",
                    )))
                }
            }
        }
    }
}

/// Shared per-session state held across concurrently dispatched Uni and Bidi stream tasks.
pub(crate) struct SessionContext {
    pub transport: MoqTransportSession,
    pub config: MoqServerConfig,
    pub hub: Arc<Hub>,
    pub auth: Option<Auth>,
    pub shutdown_rx: watch::Receiver<bool>,
    pub remote_addr_str: String,

    /// Outbound Control stream kept open (NO `FIN`!) for the lifetime of the session.
    local_ctrl: tokio::sync::Mutex<Option<MoqSendStream>>,
    goaway_sent: AtomicBool,
    session_closing: AtomicBool,

    has_peer_ctrl: AtomicBool,
    route_ctx: RwLock<Option<ConnectionRouteContext>>,
    peer_setup_notify: Notify,

    inbound_req_validator: Mutex<RequestIdValidator>,
    outbound_req_alloc: Mutex<RequestIdAllocator>,
    next_egress_alias: AtomicU64,

    pub play_leases: PlayLeaseMap,
    pub ingest: IngestState,
}

impl SessionContext {
    fn new(
        transport: MoqTransportSession,
        config: MoqServerConfig,
        hub: Arc<Hub>,
        auth: Option<Auth>,
        shutdown_rx: watch::Receiver<bool>,
        local_ctrl: MoqSendStream,
    ) -> Arc<Self> {
        let remote_addr_str = transport.remote_address().to_string();
        Arc::new(Self {
            transport,
            config,
            hub,
            auth,
            shutdown_rx,
            remote_addr_str,
            local_ctrl: tokio::sync::Mutex::new(Some(local_ctrl)),
            goaway_sent: AtomicBool::new(false),
            session_closing: AtomicBool::new(false),
            has_peer_ctrl: AtomicBool::new(false),
            route_ctx: RwLock::new(None),
            peer_setup_notify: Notify::new(),
            inbound_req_validator: Mutex::new(RequestIdValidator::new(PeerRole::Client)),
            outbound_req_alloc: Mutex::new(RequestIdAllocator::new(PeerRole::Server)),
            next_egress_alias: AtomicU64::new(0),
            play_leases: Mutex::new(HashMap::new()),
            ingest: IngestState::new(),
        })
    }

    #[inline]
    pub fn alloc_egress_track_alias(&self) -> u64 {
        self.next_egress_alias.fetch_add(1, Ordering::Relaxed)
    }

    pub fn validate_peer_request_id(&self, request_id: u64) -> Result<(), MoqError> {
        let res = self.inbound_req_validator.lock().accept(request_id);
        if let Err(err) = &res {
            self.close_session(err.session_code(), "invalid peer RequestId");
        }
        res
    }

    pub fn alloc_server_request_id(&self) -> Result<u64, MoqError> {
        self.outbound_req_alloc.lock().next_id()
    }

    pub fn authenticate(
        &self,
        route: &ConnectionRouteContext,
        stream_name: &str,
        req_tok: Option<&crate::wire::kvp::AuthToken>,
        is_pull: bool,
    ) -> bool {
        let Some(auth) = &self.auth else {
            return true;
        };
        let carrier = route.extract_secret_carrier(req_tok);
        let name = stream_name.to_owned();
        auth.authenticate(&name, &carrier, is_pull).is_ok()
    }

    /// Waits up to `5s` for the peer's `SETUP` message to initialize connection routing metadata.
    pub async fn wait_route_context(&self) -> Option<ConnectionRouteContext> {
        if let Some(ctx) = self.route_ctx.read().clone() {
            return Some(ctx);
        }
        let wait_fut = async {
            loop {
                let notified = self.peer_setup_notify.notified();
                if let Some(ctx) = self.route_ctx.read().clone() {
                    return ctx;
                }
                notified.await;
            }
        };
        match tokio::time::timeout(CONTROL_SETUP_TIMEOUT, wait_fut).await {
            Ok(ctx) => Some(ctx),
            Err(_) => {
                self.close_session(
                    MoqtSessionCode::ControlMessageTimeout,
                    "timed out waiting for peer SETUP",
                );
                None
            }
        }
    }

    /// Sends `GOAWAY (0x10)` on our outbound Control stream at most once.
    pub async fn send_goaway_once(&self, new_session_uri: &str, timeout_ms: u64) {
        if self.goaway_sent.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut buf = BytesMut::with_capacity(32 + new_session_uri.len());
        let goaway = GoAway {
            new_session_uri: new_session_uri.to_owned(),
            timeout_ms,
        };
        if goaway.encode(&mut buf).is_ok() {
            let mut guard = self.local_ctrl.lock().await;
            if let Some(ctrl) = guard.as_mut() {
                let _ = ctrl.write_chunk(buf.freeze()).await;
            }
        }
    }

    /// Closes the underlying transport session with an application `MoqtSessionCode`.
    pub fn close_session(&self, code: MoqtSessionCode, reason: &str) {
        self.session_closing.store(true, Ordering::Release);
        self.transport.close(code.as_u32(), reason);
    }

    #[inline]
    pub fn is_closing(&self) -> bool {
        self.session_closing.load(Ordering::Acquire) || self.transport.close_reason().is_some()
    }
}

/// Server-side `moqt-22` session state machine bridging a single [`MoqTransportSession`] to [`Hub`].
pub struct MoqSession;

impl MoqSession {
    /// Runs a server-side `moqt-22` session to completion.
    pub async fn run(
        transport: MoqTransportSession,
        config: MoqServerConfig,
        hub: Arc<Hub>,
        auth: Option<Auth>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), MoqTransportError> {
        // 1. Open our outbound Control unidirectional stream, send SETUP (0x2F00), and KEEP IT OPEN (no FIN!).
        let mut local_ctrl = transport.open_uni().await?;
        local_ctrl.set_priority(i32::MAX);
        let mut setup_buf = BytesMut::with_capacity(32);
        Setup::with_implementation("xiu")
            .encode(&mut setup_buf)
            .expect("static SETUP encodes within u16");
        local_ctrl.write_chunk(setup_buf.freeze()).await?;

        let ctx = SessionContext::new(
            transport.clone(),
            config,
            hub,
            auth,
            shutdown_rx.clone(),
            local_ctrl,
        );

        let current_span = tracing::Span::current();

        // Enforce timely arrival of the peer's Control stream `SETUP` even on idle connections.
        let setup_watchdog_ctx = Arc::clone(&ctx);
        tokio::spawn(
            async move {
                let _ = setup_watchdog_ctx.wait_route_context().await;
            }
            .instrument(current_span.clone()),
        );

        let mut tasks: JoinSet<()> = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown_rx) => {
                    ctx.session_closing.store(true, Ordering::Release);
                    ctx.send_goaway_once("", 0).await;
                    tokio::task::yield_now().await;
                    ctx.close_session(MoqtSessionCode::NoError, "server shutting down");
                    break;
                }
                uni_res = transport.accept_uni() => {
                    match uni_res {
                        Ok(recv) => {
                            // CRITICAL (Pitfall #4): Immediately spawn per-stream task before reading
                            // the stream header so an unpopulated early data stream can never block SETUP!
                            let task_ctx = Arc::clone(&ctx);
                            tasks.spawn(
                                async move {
                                    dispatch_inbound_uni(task_ctx, recv).await;
                                }
                                .instrument(current_span.clone()),
                            );
                        }
                        Err(_) => break,
                    }
                }
                bi_res = transport.accept_bi() => {
                    match bi_res {
                        Ok(bi) => {
                            let task_ctx = Arc::clone(&ctx);
                            tasks.spawn(
                                async move {
                                    dispatch_inbound_bi(task_ctx, bi).await;
                                }
                                .instrument(current_span.clone()),
                            );
                        }
                        Err(_) => break,
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }

        ctx.ingest.clear_all();
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        Ok(())
    }
}

async fn dispatch_inbound_uni(ctx: Arc<SessionContext>, mut recv: MoqRecvStream) {
    let mut buf = BytesMut::with_capacity(64);
    let first_type = loop {
        if !buf.is_empty() {
            let mut dec = Decoder::new(&buf);
            match dec.read_varint() {
                Ok(v) => break v,
                Err(MoqError::UnexpectedEof) => {}
                Err(e) => {
                    ctx.close_session(e.session_code(), "malformed unidirectional stream type");
                    return;
                }
            }
        }
        match recv.read_chunk(4096).await {
            Ok(Some(chunk)) => buf.extend_from_slice(&chunk),
            Ok(None) => {
                if !buf.is_empty() && !ctx.is_closing() {
                    ctx.close_session(
                        MoqtSessionCode::ProtocolViolation,
                        "truncated unidirectional stream type",
                    );
                }
                return;
            }
            Err(_) => return,
        }
    };

    if first_type == MSG_SETUP {
        handle_peer_control_stream(ctx, recv, buf).await;
    } else if GroupFlags::from_stream_type(first_type).is_ok() {
        let header = loop {
            match GroupHeader::decode(&buf) {
                Ok((hdr, used)) => {
                    buf.advance(used);
                    break hdr;
                }
                Err(MoqError::UnexpectedEof) => {
                    if buf.len() >= MAX_GROUP_HEADER_PEEK_LEN {
                        ctx.close_session(
                            MoqtSessionCode::ProtocolViolation,
                            "oversized GroupHeader",
                        );
                        return;
                    }
                    match recv.read_chunk(4096).await {
                        Ok(Some(chunk)) => buf.extend_from_slice(&chunk),
                        Ok(None) => {
                            if !ctx.is_closing() {
                                ctx.close_session(
                                    MoqtSessionCode::ProtocolViolation,
                                    "truncated GroupHeader before FIN",
                                );
                            }
                            return;
                        }
                        Err(_) => return,
                    }
                }
                Err(e) => {
                    ctx.close_session(e.session_code(), "invalid GroupHeader");
                    return;
                }
            }
        };

        if ctx.wait_route_context().await.is_none() {
            return;
        }
        ingest::handle_subgroup_stream(ctx, header, recv, buf.freeze()).await;
    } else {
        ctx.close_session(
            MoqtSessionCode::ProtocolViolation,
            "unknown unidirectional stream type",
        );
    }
}

async fn handle_peer_control_stream(
    ctx: Arc<SessionContext>,
    mut recv: MoqRecvStream,
    initial_buf: BytesMut,
) {
    if ctx.has_peer_ctrl.swap(true, Ordering::AcqRel) {
        ctx.close_session(
            MoqtSessionCode::ProtocolViolation,
            "duplicate peer Control stream",
        );
        return;
    }

    let mut reader = FramedMessageReader::from_buf(initial_buf);
    let peer_setup =
        match tokio::time::timeout(CONTROL_SETUP_TIMEOUT, reader.next_control(&mut recv)).await {
            Ok(Ok(Some(ControlMessage::Setup(setup)))) => setup,
            Ok(Ok(Some(ControlMessage::GoAway(_)))) => {
                ctx.close_session(
                    MoqtSessionCode::ProtocolViolation,
                    "received GOAWAY before SETUP",
                );
                return;
            }
            Ok(Ok(None)) => {
                if !ctx.is_closing() {
                    ctx.close_session(
                        MoqtSessionCode::ProtocolViolation,
                        "peer closed Control stream before SETUP",
                    );
                }
                return;
            }
            Ok(Err(SessionStreamError::Wire(e))) => {
                ctx.close_session(e.session_code(), "invalid peer SETUP");
                return;
            }
            Ok(Err(SessionStreamError::Transport)) => return,
            Err(_) => {
                ctx.close_session(
                    MoqtSessionCode::ControlMessageTimeout,
                    "timed out reading peer SETUP",
                );
                return;
            }
        };

    let route = ConnectionRouteContext::from_transport_and_setup(
        ctx.transport.connection_path(),
        ctx.transport.raw_query(),
        peer_setup.options.path.as_deref(),
        peer_setup.options.authorization_token,
    );
    *ctx.route_ctx.write() = Some(route);
    ctx.peer_setup_notify.notify_waiters();

    let mut seen_goaway = false;
    loop {
        match reader.next_control(&mut recv).await {
            Ok(Some(ControlMessage::GoAway(goaway))) => {
                if seen_goaway {
                    ctx.close_session(
                        MoqtSessionCode::ProtocolViolation,
                        "duplicate GOAWAY on Control stream",
                    );
                    return;
                }
                seen_goaway = true;
                tracing::debug!(
                    "moq peer {} sent GOAWAY (uri={:?}, timeout_ms={})",
                    ctx.remote_addr_str,
                    goaway.new_session_uri,
                    goaway.timeout_ms
                );
            }
            Ok(Some(ControlMessage::Setup(_))) => {
                ctx.close_session(
                    MoqtSessionCode::ProtocolViolation,
                    "duplicate SETUP on Control stream",
                );
                return;
            }
            Ok(None) => {
                if !ctx.is_closing() {
                    ctx.close_session(
                        MoqtSessionCode::ProtocolViolation,
                        "peer closed Control stream with FIN",
                    );
                }
                return;
            }
            Err(SessionStreamError::Wire(e)) => {
                ctx.close_session(e.session_code(), "malformed Control stream message");
                return;
            }
            Err(SessionStreamError::Transport) => return,
        }
    }
}

async fn dispatch_inbound_bi(ctx: Arc<SessionContext>, mut bi: MoqBiStream) {
    let Some(route) = ctx.wait_route_context().await else {
        return;
    };

    let mut reader = FramedMessageReader::new();
    let first_msg = match reader.next_request(&mut bi.recv).await {
        Ok(Some(msg)) => msg,
        Ok(None) => return,
        Err(SessionStreamError::Wire(MoqError::Request { code, reason })) => {
            reject_request(bi.send, code, reason).await;
            return;
        }
        Err(SessionStreamError::Wire(e)) => {
            ctx.close_session(e.session_code(), "malformed request message");
            return;
        }
        Err(SessionStreamError::Transport) => return,
    };

    match first_msg {
        RequestMessage::Subscribe(sub) => {
            if ctx.validate_peer_request_id(sub.request_id).is_err() {
                return;
            }
            egress::handle_subscribe(ctx, route, sub, bi, reader).await;
        }
        RequestMessage::TrackStatus(ts) => {
            if ctx.validate_peer_request_id(ts.request_id).is_err() {
                return;
            }
            egress::handle_track_status(ctx, route, ts, bi.send).await;
        }
        RequestMessage::SubscribeNamespace(sub_ns) => {
            if ctx.validate_peer_request_id(sub_ns.request_id).is_err() {
                return;
            }
            handle_subscribe_namespace(ctx, route, sub_ns, bi, reader).await;
        }
        RequestMessage::PublishNamespace(pub_ns) => {
            if ctx.validate_peer_request_id(pub_ns.request_id).is_err() {
                return;
            }
            ingest::handle_publish_namespace(ctx, route, pub_ns, bi, reader).await;
        }
        RequestMessage::Publish(pub_msg) => {
            if ctx.validate_peer_request_id(pub_msg.request_id).is_err() {
                return;
            }
            ingest::handle_direct_publish(ctx, route, pub_msg, bi, reader).await;
        }
        _ => {
            ctx.close_session(
                MoqtSessionCode::ProtocolViolation,
                "unexpected initial message on peer request stream",
            );
        }
    }
}

async fn handle_subscribe_namespace(
    ctx: Arc<SessionContext>,
    route: ConnectionRouteContext,
    sub_ns: SubscribeNamespace,
    bi: MoqBiStream,
    mut reader: FramedMessageReader,
) {
    let (mut send, mut recv) = bi.into_split();

    if is_reserved_namespace(&sub_ns.namespace_prefix) {
        reject_request(
            send,
            MoqtRequestErrorCode::DoesNotExist,
            "reserved namespace does not exist",
        )
        .await;
        return;
    }

    if let Some(auth) = &ctx.auth {
        let needs_pull = matches!(
            auth.auth_type,
            commonlib::auth::AuthType::Pull | commonlib::auth::AuthType::Both
        );
        if needs_pull
            && route
                .extract_secret_carrier(sub_ns.authorization_token.as_ref())
                .is_none()
        {
            reject_request(send, MoqtRequestErrorCode::Unauthorized, "unauthorized").await;
            return;
        }
    }

    // Subscribe to publish notifications BEFORE snapshotting `list_streams` to eliminate races.
    let mut pub_rx = ctx.hub.watch_publish();
    if send_request_msg(&mut send, &RequestMessage::RequestOk(RequestOk::default()))
        .await
        .is_err()
    {
        return;
    }

    let mut announced: HashMap<StreamKey, (u64, Vec<String>, Weak<Stream>)> = HashMap::new();
    let mut end_watchers: JoinSet<(StreamKey, u64)> = JoinSet::new();

    for stream in ctx.hub.list_streams() {
        if let Some(suffix) =
            route.match_namespace_announcement(&sub_ns.namespace_prefix, &stream.key)
        {
            if send_request_msg(
                &mut send,
                &RequestMessage::Namespace(Namespace {
                    suffix: suffix.clone(),
                }),
            )
            .await
            .is_err()
            {
                return;
            }
            let key = stream.key.clone();
            let gen = stream.generation;
            announced.insert(key.clone(), (gen, suffix, Arc::downgrade(&stream)));
            end_watchers.spawn(
                async move {
                    stream.cancelled().await;
                    (key, gen)
                }
                .instrument(tracing::Span::current()),
            );
        }
    }

    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut recv_eof = false;

    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => break,
            recv_res = reader.next_request(&mut recv), if !recv_eof => {
                match recv_res {
                    Ok(Some(RequestMessage::RequestUpdate(upd))) => {
                        if ctx.validate_peer_request_id(upd.request_id).is_err() {
                            break;
                        }
                        if send_request_msg(&mut send, &RequestMessage::RequestOk(RequestOk::default()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(_)) => {
                        ctx.close_session(
                            MoqtSessionCode::ProtocolViolation,
                            "unexpected message on SUBSCRIBE_NAMESPACE stream",
                        );
                        break;
                    }
                    // In draft-22, a clean FIN on the requester's send direction merely indicates
                    // no further updates; cancellation uses STOP_SENDING / RESET_STREAM.
                    Ok(None) => recv_eof = true,
                    Err(SessionStreamError::Wire(e)) => {
                        ctx.close_session(e.session_code(), "malformed SUBSCRIBE_NAMESPACE update");
                        break;
                    }
                    Err(SessionStreamError::Transport) => break,
                }
            }
            stop_res = send.stopped(), if recv_eof => {
                let _ = stop_res;
                break;
            }
            pub_res = pub_rx.recv() => {
                let Ok(new_key) = pub_res else {
                    continue;
                };
                let Some(stream) = ctx.hub.get(&new_key) else {
                    continue;
                };
                let Some(suffix) = route.match_namespace_announcement(&sub_ns.namespace_prefix, &new_key) else {
                    continue;
                };
                if let Some((old_gen, _, _)) = announced.get(&new_key) {
                    if *old_gen == stream.generation {
                        continue;
                    }
                } else if send_request_msg(
                    &mut send,
                    &RequestMessage::Namespace(Namespace { suffix: suffix.clone() }),
                )
                .await
                .is_err()
                {
                    break;
                }
                let gen = stream.generation;
                announced.insert(new_key.clone(), (gen, suffix, Arc::downgrade(&stream)));
                end_watchers.spawn(
                    async move {
                        stream.cancelled().await;
                        (new_key, gen)
                    }
                    .instrument(tracing::Span::current()),
                );
            }
            Some(Ok((ended_key, ended_gen))) = end_watchers.join_next(), if !end_watchers.is_empty() => {
                // Only withdraw if no newer generation replaced the same StreamKey.
                let replaced = ctx
                    .hub
                    .get(&ended_key)
                    .is_some_and(|s| s.generation != ended_gen && !s.is_kicked());
                if !replaced {
                    if let Some((cur_gen, suffix, _)) = announced.get(&ended_key) {
                        if *cur_gen == ended_gen {
                            let suffix = suffix.clone();
                            announced.remove(&ended_key);
                            if send_request_msg(
                                &mut send,
                                &RequestMessage::NamespaceDone(NamespaceDone { suffix }),
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    end_watchers.abort_all();
}

pub(crate) async fn send_request_msg(
    send: &mut MoqSendStream,
    msg: &RequestMessage,
) -> Result<(), MoqTransportError> {
    let mut buf = BytesMut::with_capacity(64);
    msg.encode(&mut buf)
        .map_err(|_| MoqTransportError::ClosedStream)?;
    send.write_chunk(buf.freeze()).await
}

pub(crate) async fn reject_request(
    mut send: MoqSendStream,
    code: MoqtRequestErrorCode,
    reason: &str,
) {
    let err_msg = RequestMessage::RequestError(RequestError::new(code.as_u64(), 0, reason));
    let _ = send_request_msg(&mut send, &err_msg).await;
    let _ = send.finish().await;
}

pub(crate) fn single_object_subgroup_bytes(
    track_alias: u64,
    group_id: u64,
    publisher_priority: u8,
    payload: Bytes,
) -> Result<Bytes, MoqError> {
    use crate::wire::subgroup::{GroupHeader, SubgroupObject, SubgroupWriter};
    let hdr = GroupHeader::live_gop(track_alias, group_id, publisher_priority);
    let mut buf = BytesMut::with_capacity(16 + payload.len());
    hdr.encode(&mut buf)?;
    let mut writer = SubgroupWriter::new(hdr.flags);
    writer.encode_object(&SubgroupObject::normal(0, payload), &mut buf)?;
    Ok(buf.freeze())
}

pub(crate) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
