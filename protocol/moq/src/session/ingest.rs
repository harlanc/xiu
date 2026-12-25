//! `moqt-22` Dual-Mode Ingest publisher engine (`MSF draft-01` + `LOC draft-04` -> `GopRingBuffer`):
//! 1. **`PUBLISH_NAMESPACE (0x06)`** (`moq.dev` / WebCodecs): server authenticates & registers
//!    `PublisherGuard`, sends `REQUEST_OK`, and reverse-`SUBSCRIBE`s `"catalog"` -> `"video"` / `"audio"`;
//! 2. **`PUBLISH (0x1D)`** (`moqlivecast` / direct pushers): client pushes tracks directly with
//!    explicit `track_alias`, answered by `PUBLISH_OK (0x1E)`.
//!
//! Includes race-free `track_alias` binding wait (`1s`), `moq-mux` 0-byte LOC end-of-group marker
//! filtering, B-frame microsecond monotonic `dts_us` reconstruction, stale QUIC group `STOP_SENDING`,
//! and immediate `GOAWAY` + disconnect when kicked via REST API (`stream.cancelled()`).

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tracing::Instrument;
use xiu_core::{
    hub::{HubError, PublisherGuard, Stream},
    media::{AudioCodec, AudioCodecConfig, StreamKey, VideoCodec},
};

use crate::{
    error::{MoqError, MoqtRequestErrorCode, MoqtSessionCode, MoqtStreamResetCode},
    loc::{LocAudioUnpacker, LocVideoUnpacker},
    msf::{
        MsfCatalog, ResolvedAudioTrack, ResolvedVideoTrack, DEFAULT_AUDIO_TRACK_NAME,
        DEFAULT_CATALOG_TRACK_NAME, DEFAULT_VIDEO_TRACK_NAME,
    },
    path::{is_reserved_namespace, ConnectionRouteContext},
    session::{
        reject_request, send_request_msg, wait_shutdown, FramedMessageReader, SessionContext,
        SessionStreamError,
    },
    transport::{MoqBiStream, MoqRecvStream},
    wire::{
        request::{Publish, PublishNamespace, PublishOk, RequestMessage, RequestOk, Subscribe},
        subgroup::{GroupHeader, SubgroupReader},
    },
};

/// Maximum time an early incoming Subgroup data stream waits for its `SUBSCRIBE_OK` / `PUBLISH`
/// control message to register `track_alias` (QUIC cross-stream reordering tolerance).
const TRACK_ALIAS_BIND_TIMEOUT: Duration = Duration::from_secs(1);
/// Brief wait in direct `PUBLISH` mode so an in-flight `"catalog"` Subgroup finishes configuring
/// media codecs before the first `"video"`/`"audio"` frame is unpacked.
const DIRECT_CATALOG_PARSE_GRACE: Duration = Duration::from_millis(500);

struct VideoIngestState {
    unpacker: LocVideoUnpacker,
    latest_group_id: Option<u64>,
    /// Armed on initial join and after any group skip/cut so Open-GOP (`CRA`) leading pictures
    /// referencing an undelivered prior GOP are filtered out before entering `GopRingBuffer`.
    recovery_needed: bool,
    /// Presentation timestamp floor (`pts_us`) of the recovery keyframe; frames with `pts_us < floor`
    /// or HEVC `RASL_N`/`RASL_R` NALUs are skipped until the next clean continuous keyframe.
    recovery_floor_pts_us: Option<i64>,
}

impl VideoIngestState {
    fn new(unpacker: LocVideoUnpacker) -> Self {
        Self {
            unpacker,
            latest_group_id: None,
            recovery_needed: true,
            recovery_floor_pts_us: None,
        }
    }

    fn note_group_gap(&mut self) {
        self.recovery_needed = true;
    }

    /// Returns `false` when `frame` is an undecodable Open-GOP leading picture (either `pts_us`
    /// earlier than the recovery keyframe or an HEVC `RASL_N`/`RASL_R` access unit) following
    /// initial join or a group gap.
    fn accept_recovered_frame(&mut self, frame: &xiu_core::media::MediaFrame) -> bool {
        if frame.is_video_keyframe() {
            self.recovery_floor_pts_us = if self.recovery_needed {
                Some(frame.pts_us)
            } else {
                None
            };
            self.recovery_needed = false;
            return true;
        }
        if let Some(floor) = self.recovery_floor_pts_us {
            if frame.pts_us < floor || is_hevc_rasl_frame(frame) {
                return false;
            }
        }
        true
    }
}

/// Returns `true` when an H.265 video access unit carries `RASL_N (8)` or `RASL_R (9)` leading
/// pictures, which cannot be decoded after random access / GOP loss because they reference frames
/// prior to the associated `CRA` keyframe.
fn is_hevc_rasl_frame(frame: &xiu_core::media::MediaFrame) -> bool {
    match &frame.payload {
        xiu_core::media::FramePayload::Video {
            codec: VideoCodec::H265,
            units,
            ..
        } => units
            .iter()
            .any(|u| !u.is_empty() && matches!((u[0] >> 1) & 0x3F, 8 | 9)),
        _ => false,
    }
}

struct AudioIngestState {
    unpacker: LocAudioUnpacker,
    latest_group_id: Option<u64>,
}

struct PublicationEntry {
    stream_key: StreamKey,
    wire_namespace: Vec<String>,
    stream: Arc<Stream>,
    _guard: Mutex<Option<PublisherGuard>>,
    reverse_subscribe_mode: bool,

    has_direct_catalog: AtomicBool,
    catalog_ready: AtomicBool,
    catalog_notify: Notify,
    active_direct_tracks: AtomicUsize,

    resolved_video: Mutex<Option<ResolvedVideoTrack>>,
    resolved_audio: Mutex<Option<ResolvedAudioTrack>>,
    subscribed_video_name: Mutex<Option<String>>,
    subscribed_audio_name: Mutex<Option<String>>,

    video_state: Mutex<Option<VideoIngestState>>,
    audio_state: Mutex<Option<AudioIngestState>>,
}

impl PublicationEntry {
    fn new(
        stream_key: StreamKey,
        wire_namespace: Vec<String>,
        guard: PublisherGuard,
        reverse_subscribe_mode: bool,
    ) -> Arc<Self> {
        let stream = Arc::clone(&guard.stream);
        Arc::new(Self {
            stream_key,
            wire_namespace,
            stream,
            _guard: Mutex::new(Some(guard)),
            reverse_subscribe_mode,
            has_direct_catalog: AtomicBool::new(false),
            catalog_ready: AtomicBool::new(false),
            catalog_notify: Notify::new(),
            active_direct_tracks: AtomicUsize::new(0),
            resolved_video: Mutex::new(None),
            resolved_audio: Mutex::new(None),
            subscribed_video_name: Mutex::new(None),
            subscribed_audio_name: Mutex::new(None),
            video_state: Mutex::new(None),
            audio_state: Mutex::new(None),
        })
    }

    fn release_guard(&self) {
        let _ = self._guard.lock().take();
    }
}

#[derive(Clone)]
enum IngestTrackTarget {
    Catalog(Arc<PublicationEntry>),
    Video(Arc<PublicationEntry>),
    Audio(Arc<PublicationEntry>),
    DirectMedia {
        pub_entry: Arc<PublicationEntry>,
        track_name: String,
    },
}

/// Per-session ingest registry managing active publications and incoming `track_alias` bindings.
pub(crate) struct IngestState {
    publications: Mutex<HashMap<StreamKey, Arc<PublicationEntry>>>,
    direct_init_lock: tokio::sync::Mutex<()>,
    aliases: Mutex<HashMap<u64, IngestTrackTarget>>,
    alias_notify: Notify,
}

impl IngestState {
    pub fn new() -> Self {
        Self {
            publications: Mutex::new(HashMap::new()),
            direct_init_lock: tokio::sync::Mutex::new(()),
            aliases: Mutex::new(HashMap::new()),
            alias_notify: Notify::new(),
        }
    }

    pub fn clear_all(&self) {
        self.aliases.lock().clear();
        let pubs: Vec<Arc<PublicationEntry>> =
            self.publications.lock().drain().map(|(_, v)| v).collect();
        for p in pubs {
            p.release_guard();
        }
    }

    fn bind_alias(&self, alias: u64, target: IngestTrackTarget) -> Result<(), MoqError> {
        let mut map = self.aliases.lock();
        if map.contains_key(&alias) {
            return Err(MoqError::Session {
                code: MoqtSessionCode::DuplicateTrackAlias,
                reason: "duplicate inbound track_alias",
            });
        }
        map.insert(alias, target);
        drop(map);
        self.alias_notify.notify_waiters();
        Ok(())
    }

    async fn resolve_alias(&self, alias: u64) -> Option<IngestTrackTarget> {
        if let Some(t) = self.aliases.lock().get(&alias).cloned() {
            return Some(t);
        }
        let wait_fut = async {
            loop {
                let notified = self.alias_notify.notified();
                if let Some(t) = self.aliases.lock().get(&alias).cloned() {
                    return t;
                }
                notified.await;
            }
        };
        tokio::time::timeout(TRACK_ALIAS_BIND_TIMEOUT, wait_fut)
            .await
            .ok()
    }

    fn remove_publication(&self, key: &StreamKey) {
        if let Some(entry) = self.publications.lock().remove(key) {
            entry.release_guard();
        }
    }
}

/// Spawns the stream kick watcher (`DELETE /api/v1/streams/{app}/{stream}` -> `GOAWAY` + session close).
fn spawn_kick_watcher(ctx: Arc<SessionContext>, entry: Arc<PublicationEntry>) {
    let stream = Arc::clone(&entry.stream);
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    tokio::spawn(
        async move {
            tokio::select! {
                _ = stream.cancelled() => {
                    if !ctx.is_closing() {
                        ctx.send_goaway_once("", 0).await;
                        tokio::task::yield_now().await;
                        ctx.close_session(MoqtSessionCode::NoError, "stream kicked");
                    }
                    entry.release_guard();
                }
                _ = wait_shutdown(&mut shutdown_rx) => {
                    entry.release_guard();
                }
            }
        }
        .instrument(tracing::Span::current()),
    );
}

// ── Mode 1: PUBLISH_NAMESPACE (0x06) + Reverse Server SUBSCRIBE ──────────────

pub(crate) async fn handle_publish_namespace(
    ctx: Arc<SessionContext>,
    route: ConnectionRouteContext,
    pub_ns: PublishNamespace,
    bi: MoqBiStream,
    mut reader: FramedMessageReader,
) {
    let (mut send, mut recv) = bi.into_split();

    if is_reserved_namespace(&pub_ns.track_namespace) {
        reject_request(
            send,
            MoqtRequestErrorCode::NotSupported,
            "reserved namespace",
        )
        .await;
        return;
    }

    let Ok(resolved) = route.resolve_namespace(&pub_ns.track_namespace) else {
        reject_request(
            send,
            MoqtRequestErrorCode::MalformedTrack,
            "invalid publish namespace",
        )
        .await;
        return;
    };

    if !ctx.authenticate(
        &route,
        resolved.stream_key.stream(),
        pub_ns.authorization_token.as_ref(),
        false,
    ) {
        reject_request(send, MoqtRequestErrorCode::Unauthorized, "unauthorized").await;
        return;
    }

    let guard = match ctx
        .hub
        .publish(
            resolved.stream_key.clone(),
            "moq",
            ctx.config.ring_capacity,
            Some(&ctx.remote_addr_str),
        )
        .await
    {
        Ok(g) => g,
        Err(HubError::AlreadyPublished(_)) => {
            reject_request(
                send,
                MoqtRequestErrorCode::DuplicateSubscription,
                "stream already published",
            )
            .await;
            return;
        }
        Err(HubError::AdmissionDenied(reason)) => {
            reject_request(send, MoqtRequestErrorCode::Unauthorized, &reason).await;
            return;
        }
    };

    let current_span = tracing::Span::current();
    current_span.record("stream", tracing::field::display(&resolved.stream_key));
    current_span.record("gen", guard.stream.generation);

    let entry = PublicationEntry::new(
        resolved.stream_key.clone(),
        resolved.wire_namespace,
        guard,
        true,
    );
    ctx.ingest
        .publications
        .lock()
        .insert(resolved.stream_key.clone(), Arc::clone(&entry));
    spawn_kick_watcher(Arc::clone(&ctx), Arc::clone(&entry));

    if send_request_msg(&mut send, &RequestMessage::RequestOk(RequestOk::default()))
        .await
        .is_err()
    {
        ctx.ingest.remove_publication(&resolved.stream_key);
        return;
    }

    // Reverse-subscribe to `"catalog"` using the publisher's exact wire `track_namespace`!
    spawn_reverse_subscribe(
        Arc::clone(&ctx),
        Arc::clone(&entry),
        DEFAULT_CATALOG_TRACK_NAME.to_owned(),
        IngestTrackTarget::Catalog(Arc::clone(&entry)),
    );

    // Keep the `PUBLISH_NAMESPACE` control stream alive while the broadcast runs.
    // Note: in `draft-22`, a clean `FIN` on `recv` simply means no more `REQUEST_UPDATE`s;
    // actual withdrawal uses `RESET_STREAM` / `STOP_SENDING` or session close.
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut recv_eof = false;
    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => break,
            _ = entry.stream.cancelled() => break,
            msg_res = reader.next_request(&mut recv), if !recv_eof => {
                match msg_res {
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
                            "unexpected message on PUBLISH_NAMESPACE stream",
                        );
                        break;
                    }
                    Ok(None) => recv_eof = true,
                    Err(SessionStreamError::Wire(e)) => {
                        ctx.close_session(e.session_code(), "malformed PUBLISH_NAMESPACE update");
                        break;
                    }
                    Err(SessionStreamError::Transport) => break,
                }
            }
            _ = send.stopped(), if recv_eof => break,
        }
    }

    ctx.ingest.remove_publication(&resolved.stream_key);
}

fn spawn_reverse_subscribe(
    ctx: Arc<SessionContext>,
    entry: Arc<PublicationEntry>,
    track_name: String,
    target: IngestTrackTarget,
) {
    tokio::spawn(
        async move {
            let Ok(req_id) = ctx.alloc_server_request_id() else {
                return;
            };
            let Ok(mut bi) = ctx.transport.open_bi().await else {
                return;
            };

            let sub = Subscribe::new(req_id, entry.wire_namespace.clone(), track_name.clone());
            if send_request_msg(&mut bi.send, &RequestMessage::Subscribe(sub))
                .await
                .is_err()
            {
                return;
            }

            let mut reader = FramedMessageReader::new();
            let sub_ok = match reader.next_request(&mut bi.recv).await {
                Ok(Some(RequestMessage::SubscribeOk(ok))) => ok,
                Ok(Some(RequestMessage::RequestError(err))) => {
                    tracing::warn!(
                        "reverse SUBSCRIBE {:?} on {} rejected (code=0x{:x}): {}",
                        track_name,
                        entry.stream_key,
                        err.error_code,
                        err.reason_phrase
                    );
                    return;
                }
                Ok(Some(_)) => {
                    ctx.close_session(
                        MoqtSessionCode::ProtocolViolation,
                        "expected SUBSCRIBE_OK or REQUEST_ERROR",
                    );
                    return;
                }
                Ok(None) | Err(SessionStreamError::Transport) => return,
                Err(SessionStreamError::Wire(e)) => {
                    ctx.close_session(e.session_code(), "malformed SUBSCRIBE_OK");
                    return;
                }
            };

            if let Err(e) = ctx.ingest.bind_alias(sub_ok.track_alias, target) {
                ctx.close_session(e.session_code(), "duplicate track_alias in SUBSCRIBE_OK");
                return;
            }

            // Hold `bi` open for the duration of the subscription until `PUBLISH_DONE` or stream end.
            let mut shutdown_rx = ctx.shutdown_rx.clone();
            tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown_rx) => {}
                _ = entry.stream.cancelled() => {}
                next = reader.next_request(&mut bi.recv) => {
                    match next {
                        Ok(Some(RequestMessage::PublishDone(_))) | Ok(None) => {}
                        Ok(Some(_)) => {
                            ctx.close_session(
                                MoqtSessionCode::ProtocolViolation,
                                "unexpected message after SUBSCRIBE_OK",
                            );
                        }
                        Err(SessionStreamError::Wire(e)) => {
                            ctx.close_session(e.session_code(), "malformed PUBLISH_DONE");
                        }
                        Err(SessionStreamError::Transport) => {}
                    }
                }
            }
        }
        .instrument(tracing::Span::current()),
    );
}

// ── Mode 2: Direct PUBLISH (0x1D) ────────────────────────────────────────────

pub(crate) async fn handle_direct_publish(
    ctx: Arc<SessionContext>,
    route: ConnectionRouteContext,
    pub_msg: Publish,
    bi: MoqBiStream,
    mut reader: FramedMessageReader,
) {
    let (mut send, mut recv) = bi.into_split();

    if is_reserved_namespace(&pub_msg.track_namespace) {
        reject_request(
            send,
            MoqtRequestErrorCode::NotSupported,
            "reserved namespace",
        )
        .await;
        return;
    }

    let Ok(resolved) = route.resolve_namespace(&pub_msg.track_namespace) else {
        reject_request(
            send,
            MoqtRequestErrorCode::MalformedTrack,
            "invalid publish namespace",
        )
        .await;
        return;
    };

    if !ctx.authenticate(
        &route,
        resolved.stream_key.stream(),
        pub_msg.authorization_token.as_ref(),
        false,
    ) {
        reject_request(send, MoqtRequestErrorCode::Unauthorized, "unauthorized").await;
        return;
    }

    // Serialize publication creation on this session so concurrent `PUBLISH` streams for
    // `"catalog"`, `"video"`, and `"audio"` share a single `PublisherGuard` in `Hub`.
    let entry = {
        let _init_guard = ctx.ingest.direct_init_lock.lock().await;
        let existing = ctx
            .ingest
            .publications
            .lock()
            .get(&resolved.stream_key)
            .cloned();
        if let Some(e) = existing {
            e
        } else {
            let guard = match ctx
                .hub
                .publish(
                    resolved.stream_key.clone(),
                    "moq",
                    ctx.config.ring_capacity,
                    Some(&ctx.remote_addr_str),
                )
                .await
            {
                Ok(g) => g,
                Err(HubError::AlreadyPublished(_)) => {
                    reject_request(
                        send,
                        MoqtRequestErrorCode::DuplicateSubscription,
                        "stream already published",
                    )
                    .await;
                    return;
                }
                Err(HubError::AdmissionDenied(reason)) => {
                    reject_request(send, MoqtRequestErrorCode::Unauthorized, &reason).await;
                    return;
                }
            };
            let current_span = tracing::Span::current();
            current_span.record("stream", tracing::field::display(&resolved.stream_key));
            current_span.record("gen", guard.stream.generation);
            let created = PublicationEntry::new(
                resolved.stream_key.clone(),
                resolved.wire_namespace,
                guard,
                false,
            );
            ctx.ingest
                .publications
                .lock()
                .insert(resolved.stream_key.clone(), Arc::clone(&created));
            spawn_kick_watcher(Arc::clone(&ctx), Arc::clone(&created));
            created
        }
    };

    let target = if pub_msg.track_name == DEFAULT_CATALOG_TRACK_NAME {
        entry.has_direct_catalog.store(true, Ordering::Release);
        IngestTrackTarget::Catalog(Arc::clone(&entry))
    } else {
        IngestTrackTarget::DirectMedia {
            pub_entry: Arc::clone(&entry),
            track_name: pub_msg.track_name.clone(),
        }
    };

    if let Err(e) = ctx.ingest.bind_alias(pub_msg.track_alias, target) {
        ctx.close_session(e.session_code(), "duplicate track_alias in PUBLISH");
        if entry.active_direct_tracks.load(Ordering::Acquire) == 0 {
            ctx.ingest.remove_publication(&resolved.stream_key);
        }
        return;
    }

    entry.active_direct_tracks.fetch_add(1, Ordering::AcqRel);

    if send_request_msg(&mut send, &RequestMessage::PublishOk(PublishOk::default()))
        .await
        .is_err()
    {
        if entry.active_direct_tracks.fetch_sub(1, Ordering::AcqRel) == 1 {
            ctx.ingest.remove_publication(&resolved.stream_key);
        }
        return;
    }

    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut recv_eof = false;
    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => break,
            _ = entry.stream.cancelled() => break,
            msg_res = reader.next_request(&mut recv), if !recv_eof => {
                match msg_res {
                    Ok(Some(RequestMessage::PublishDone(_))) => break,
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
                            "unexpected message on PUBLISH stream",
                        );
                        break;
                    }
                    Ok(None) => recv_eof = true,
                    Err(SessionStreamError::Wire(e)) => {
                        ctx.close_session(e.session_code(), "malformed message on PUBLISH stream");
                        break;
                    }
                    Err(SessionStreamError::Transport) => break,
                }
            }
            _ = send.stopped(), if recv_eof => break,
        }
    }

    if entry.active_direct_tracks.fetch_sub(1, Ordering::AcqRel) == 1 {
        ctx.ingest.remove_publication(&resolved.stream_key);
    }
}

// ── Inbound Unidirectional Subgroup Data Stream Handler ──────────────────────

pub(crate) async fn handle_subgroup_stream(
    ctx: Arc<SessionContext>,
    header: GroupHeader,
    mut recv: MoqRecvStream,
    initial_data: Bytes,
) {
    let Some(target) = ctx.ingest.resolve_alias(header.track_alias).await else {
        recv.stop(MoqtStreamResetCode::Cancelled.as_u32());
        return;
    };

    // In direct `PUBLISH` mode, if a `"catalog"` track was declared, wait briefly for Group 0
    // of `"catalog"` to resolve exact codec metadata before unpacking media frames.
    if let IngestTrackTarget::DirectMedia { pub_entry, .. } = &target {
        if pub_entry.has_direct_catalog.load(Ordering::Acquire)
            && !pub_entry.catalog_ready.load(Ordering::Acquire)
        {
            let _ = tokio::time::timeout(DIRECT_CATALOG_PARSE_GRACE, async {
                loop {
                    let notified = pub_entry.catalog_notify.notified();
                    if pub_entry.catalog_ready.load(Ordering::Acquire) {
                        break;
                    }
                    notified.await;
                }
            })
            .await;
        }
    }

    let mut sub_reader = SubgroupReader::new(header.flags);
    let mut pending = initial_data;
    let mut acc = BytesMut::new();

    loop {
        while !pending.is_empty() {
            match sub_reader.decode_next(&pending) {
                Ok(Some((obj, used))) => {
                    pending = pending.slice(used..);
                    if obj.payload.is_empty() {
                        continue;
                    }
                    if !process_subgroup_object(
                        &ctx,
                        &target,
                        header.group_id,
                        obj.payload,
                        &mut recv,
                    ) {
                        return;
                    }
                }
                Ok(None) => break,
                Err(MoqError::UnexpectedEof) => break,
                Err(e) => {
                    ctx.close_session(e.session_code(), "malformed Subgroup Object framing");
                    return;
                }
            }
        }

        if sub_reader.is_ended() {
            // Verify no trailing garbage follows EndOfGroup/EndOfTrack.
            if let Ok(Some(extra)) = recv.read_chunk(64).await {
                if !extra.is_empty() {
                    ctx.close_session(
                        MoqtSessionCode::ProtocolViolation,
                        "trailing bytes after Subgroup EndOfGroup/EndOfTrack",
                    );
                }
            }
            return;
        }

        match recv.read_chunk(64 * 1024).await {
            Ok(Some(chunk)) => {
                if pending.is_empty() {
                    pending = chunk;
                } else {
                    acc.clear();
                    acc.reserve(pending.len() + chunk.len());
                    acc.extend_from_slice(&pending);
                    acc.extend_from_slice(&chunk);
                    pending = acc.split().freeze();
                }
            }
            Ok(None) => {
                if !pending.is_empty() && !ctx.is_closing() {
                    ctx.close_session(
                        MoqtSessionCode::ProtocolViolation,
                        "truncated Subgroup Object before stream FIN",
                    );
                }
                return;
            }
            Err(_) => return,
        }
    }
}

/// Processes a single non-empty Subgroup Object payload; returns `false` if the stream should abort.
fn process_subgroup_object(
    ctx: &Arc<SessionContext>,
    target: &IngestTrackTarget,
    group_id: u64,
    payload: Bytes,
    recv: &mut MoqRecvStream,
) -> bool {
    match target {
        IngestTrackTarget::Catalog(entry) => {
            on_catalog_payload(ctx, entry, payload);
            true
        }
        IngestTrackTarget::Video(entry) => on_video_payload(entry, group_id, payload, recv),
        IngestTrackTarget::Audio(entry) => on_audio_payload(entry, group_id, payload, recv),
        IngestTrackTarget::DirectMedia {
            pub_entry,
            track_name,
        } => {
            let is_video = pub_entry
                .resolved_video
                .lock()
                .as_ref()
                .is_some_and(|v| v.track_name == *track_name)
                || (pub_entry.resolved_video.lock().is_none()
                    && track_name == DEFAULT_VIDEO_TRACK_NAME);

            let is_audio = pub_entry
                .resolved_audio
                .lock()
                .as_ref()
                .is_some_and(|a| a.track_name == *track_name)
                || (pub_entry.resolved_audio.lock().is_none()
                    && track_name == DEFAULT_AUDIO_TRACK_NAME);

            if is_video {
                ensure_default_video_state(pub_entry);
                on_video_payload(pub_entry, group_id, payload, recv)
            } else if is_audio {
                ensure_default_audio_state(pub_entry);
                on_audio_payload(pub_entry, group_id, payload, recv)
            } else {
                recv.stop(MoqtStreamResetCode::Cancelled.as_u32());
                false
            }
        }
    }
}

fn on_catalog_payload(ctx: &Arc<SessionContext>, entry: &Arc<PublicationEntry>, payload: Bytes) {
    let msf = match MsfCatalog::from_json_bytes(&payload) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "ignoring malformed MSF catalog on {}: {e}",
                entry.stream_key
            );
            return;
        }
    };
    let resolved = match msf.resolve_tracks() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("unsupported MSF tracks on {}: {e}", entry.stream_key);
            return;
        }
    };

    if let Some(v) = resolved.video {
        if let Some(cfg) = &v.config {
            entry.stream.ring.set_video_config(cfg.clone());
        }
        {
            let mut vs = entry.video_state.lock();
            if vs.is_none() {
                *vs = Some(VideoIngestState::new(LocVideoUnpacker::new(
                    v.codec,
                    v.nalu_len_size,
                    v.config.clone(),
                )));
            }
        }
        let track_name = v.track_name.clone();
        *entry.resolved_video.lock() = Some(v);

        if entry.reverse_subscribe_mode {
            let mut sub_v = entry.subscribed_video_name.lock();
            if sub_v.is_none() {
                *sub_v = Some(track_name.clone());
                drop(sub_v);
                spawn_reverse_subscribe(
                    Arc::clone(ctx),
                    Arc::clone(entry),
                    track_name,
                    IngestTrackTarget::Video(Arc::clone(entry)),
                );
            }
        }
    }

    if let Some(a) = resolved.audio {
        entry.stream.ring.set_audio_config(a.config.clone());
        {
            let mut as_guard = entry.audio_state.lock();
            if as_guard.is_none() {
                *as_guard = Some(AudioIngestState {
                    unpacker: LocAudioUnpacker::new(a.codec),
                    latest_group_id: None,
                });
            }
        }
        let track_name = a.track_name.clone();
        *entry.resolved_audio.lock() = Some(a);

        if entry.reverse_subscribe_mode {
            let mut sub_a = entry.subscribed_audio_name.lock();
            if sub_a.is_none() {
                *sub_a = Some(track_name.clone());
                drop(sub_a);
                spawn_reverse_subscribe(
                    Arc::clone(ctx),
                    Arc::clone(entry),
                    track_name,
                    IngestTrackTarget::Audio(Arc::clone(entry)),
                );
            }
        }
    }

    entry.catalog_ready.store(true, Ordering::Release);
    entry.catalog_notify.notify_waiters();
}

fn ensure_default_video_state(entry: &PublicationEntry) {
    let mut vs = entry.video_state.lock();
    if vs.is_none() {
        // Minimal Annex-B H.264 fallback when direct `PUBLISH` omits `"catalog"`.
        *vs = Some(VideoIngestState::new(LocVideoUnpacker::new(
            VideoCodec::H264,
            None,
            None,
        )));
    }
}

fn ensure_default_audio_state(entry: &PublicationEntry) {
    let mut as_guard = entry.audio_state.lock();
    if as_guard.is_none() {
        entry.stream.ring.set_audio_config(AudioCodecConfig::Opus {
            sample_rate: 48_000,
            channels: 2,
        });
        *as_guard = Some(AudioIngestState {
            unpacker: LocAudioUnpacker::new(AudioCodec::Opus),
            latest_group_id: None,
        });
    }
}

fn on_video_payload(
    entry: &PublicationEntry,
    group_id: u64,
    payload: Bytes,
    recv: &mut MoqRecvStream,
) -> bool {
    let mut guard = entry.video_state.lock();
    let Some(state) = guard.as_mut() else {
        return false;
    };

    // Prevent late retransmitted P-frames of an older QUIC Subgroup from interleaving
    // into `GopRingBuffer` after a newer GOP keyframe has already started!
    if let Some(latest) = state.latest_group_id {
        if group_id < latest {
            state.note_group_gap();
            recv.stop(MoqtStreamResetCode::TooFarBehind.as_u32());
            return false;
        }
        if group_id > latest.saturating_add(1) {
            state.note_group_gap();
        }
    }

    match state.unpacker.unpack(payload) {
        // `Ok(None)` cleanly drops `moq-mux`'s 0-byte LOC end-of-group duration marker!
        Ok(None) => true,
        Ok(Some(unpacked)) => {
            state.latest_group_id = Some(
                state
                    .latest_group_id
                    .map_or(group_id, |cur| cur.max(group_id)),
            );
            let discovered = unpacked.discovered_config;
            if !state.accept_recovered_frame(&unpacked.frame) {
                if let Some(cfg) = discovered {
                    drop(guard);
                    entry.stream.ring.set_video_config(cfg);
                }
                return true;
            }

            let frame = Arc::new(unpacked.frame);
            drop(guard);

            if let Some(cfg) = discovered {
                entry.stream.ring.set_video_config(cfg);
            }
            entry.stream.ring.push(frame);
            true
        }
        Err(e) => {
            tracing::debug!(
                "dropping malformed LOC video object on {}: {e}",
                entry.stream_key
            );
            recv.stop(MoqtStreamResetCode::MalformedTrack.as_u32());
            false
        }
    }
}

fn on_audio_payload(
    entry: &PublicationEntry,
    group_id: u64,
    payload: Bytes,
    recv: &mut MoqRecvStream,
) -> bool {
    let mut guard = entry.audio_state.lock();
    let Some(state) = guard.as_mut() else {
        return false;
    };

    if let Some(latest) = state.latest_group_id {
        if group_id < latest {
            recv.stop(MoqtStreamResetCode::TooFarBehind.as_u32());
            return false;
        }
    }

    match state.unpacker.unpack(payload) {
        Ok(None) => true,
        Ok(Some(frame)) => {
            state.latest_group_id = Some(
                state
                    .latest_group_id
                    .map_or(group_id, |cur| cur.max(group_id)),
            );
            let frame = Arc::new(frame);
            drop(guard);
            entry.stream.ring.push(frame);
            true
        }
        Err(e) => {
            tracing::debug!(
                "dropping malformed LOC audio object on {}: {e}",
                entry.stream_key
            );
            recv.stop(MoqtStreamResetCode::MalformedTrack.as_u32());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xiu_core::media::{FramePayload, MediaFrame};

    fn hevc_frame(nal_type: u8, pts_us: i64, is_keyframe: bool) -> MediaFrame {
        let header0 = (nal_type & 0x3F) << 1;
        let unit = Bytes::from_static(&[0x00, 0x01]);
        let mut raw = vec![header0, 0x01, 0xAA];
        let _ = unit;
        let nalu = Bytes::from(std::mem::take(&mut raw));
        MediaFrame {
            dts_us: pts_us,
            pts_us,
            payload: FramePayload::Video {
                codec: VideoCodec::H265,
                is_keyframe,
                total_bytes: nalu.len(),
                units: Arc::from([nalu]),
            },
        }
    }

    #[test]
    fn open_gop_recovery_drops_rasl_and_leading_pictures_after_join_or_gap() {
        let mut state =
            VideoIngestState::new(LocVideoUnpacker::new(VideoCodec::H265, Some(4), None));

        // Initial join on CRA (nal_type=21) at pts=100_000 arms floor=100_000.
        assert!(state.accept_recovered_frame(&hevc_frame(21, 100_000, true)));
        // Leading picture with pts < 100_000 and RASL_R (nal_type=9) are dropped.
        assert!(!state.accept_recovered_frame(&hevc_frame(1, 66_666, false)));
        assert!(!state.accept_recovered_frame(&hevc_frame(9, 133_333, false)));
        // Normal trailing picture with pts >= 100_000 passes.
        assert!(state.accept_recovered_frame(&hevc_frame(1, 133_333, false)));

        // Continuous next keyframe clears recovery floor (leading frames are now decodable).
        assert!(state.accept_recovered_frame(&hevc_frame(21, 1_000_000, true)));
        assert!(state.accept_recovered_frame(&hevc_frame(9, 966_666, false)));

        // After a group gap, recovery re-arms on the next keyframe.
        state.note_group_gap();
        assert!(state.accept_recovered_frame(&hevc_frame(21, 3_000_000, true)));
        assert!(!state.accept_recovered_frame(&hevc_frame(8, 3_033_333, false)));
        assert!(!state.accept_recovered_frame(&hevc_frame(1, 2_966_666, false)));
        assert!(state.accept_recovered_frame(&hevc_frame(1, 3_033_333, false)));
    }
}
