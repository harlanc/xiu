//! `moqt-22` Egress subscriber engine (`Hub` -> MSF `draft-01` Catalog + LOC `draft-04` GOP Subgroups):
//! - `"catalog"` track: waits up to `3s` for initial `TrackCatalog`, dynamically re-emits on codec/track updates;
//! - Zero-transcode native audio passthrough (`Opus` / `AAC`) with optional `?audio=aac|opus` shared bridge;
//! - One QUIC unidirectional Subgroup stream per video GOP and per ~1s audio group;
//! - Strict QUIC send priority (`catalog = i32::MAX` > `audio = 1_000_000` > `newest video GOP`)
//!   with immediate `reset(TooFarBehind)` on stale/lagging video GOP streams;
//! - Single `notify_play` / `notify_stop` lifecycle & shared `LocPtsNormalizer` per `(session, StreamKey)`.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument;
use xiu_codec::transcode::{aac_to_opus_bridge, opus_to_aac_bridge};
use xiu_core::{
    hub::{Hub, Stream},
    media::{FramePayload, MediaFrame, StreamKey},
    ring::{LagPolicy, ReadBatch, RingReader, TrackCatalog},
};

use crate::{
    error::{MoqtRequestErrorCode, MoqtSessionCode, MoqtStreamResetCode},
    loc::{pack_media_frame, LocPtsNormalizer},
    msf::{
        MsfCatalog, MsfTrack, DEFAULT_AUDIO_TRACK_NAME, DEFAULT_CATALOG_TRACK_NAME,
        DEFAULT_VIDEO_TRACK_NAME,
    },
    path::{is_reserved_namespace, ConnectionRouteContext, MoqAudioPreference},
    session::{
        reject_request, send_request_msg, single_object_subgroup_bytes, wait_shutdown,
        FramedMessageReader, SessionContext, SessionStreamError,
    },
    transport::{MoqBiStream, MoqRecvStream, MoqSendStream},
    wire::{
        kvp::{GroupOrder, TrackProperties},
        request::{PublishDone, RequestMessage, RequestOk, Subscribe, SubscribeOk, TrackStatus},
        subgroup::{GroupHeader, SubgroupObject, SubgroupWriter},
    },
};

/// QUIC scheduler priority for `"catalog"` Subgroup streams (highest).
pub const CATALOG_STREAM_PRIORITY: i32 = i32::MAX;
/// QUIC scheduler priority for `"audio"` Subgroup streams (strictly above all video GOPs).
pub const AUDIO_STREAM_PRIORITY: i32 = 1_000_000;
/// Base QUIC scheduler priority for `"video"` GOP Subgroup streams (`10_000 + group_id`, `< 1_000_000`).
pub const VIDEO_BASE_STREAM_PRIORITY: i32 = 10_000;

const PULL_SUBSCRIBE_WAIT: Duration = Duration::from_millis(1500);
const INITIAL_CATALOG_WAIT: Duration = Duration::from_secs(3);
const COMPANION_TRACK_GRACE: Duration = Duration::from_millis(60);
const AUDIO_GROUP_SPAN_US: u64 = 1_000_000; // ~1s per audio Subgroup stream
const MAX_INFLIGHT_OLD_VIDEO_GOPS: usize = 2;
const PER_GOP_CHANNEL_CAP: usize = 256;

pub(crate) type PlayLeaseMap = Mutex<HashMap<StreamKey, Weak<PlayLeaseInner>>>;

pub(crate) struct PlayLeaseInner {
    hub: Arc<Hub>,
    key: StreamKey,
    remote_addr: String,
    pub pts_norm: Mutex<LocPtsNormalizer>,
}

impl Drop for PlayLeaseInner {
    fn drop(&mut self) {
        self.hub
            .notify_stop(&self.key, "moq", Some(&self.remote_addr));
    }
}

fn acquire_play_lease(ctx: &SessionContext, key: &StreamKey) -> Arc<PlayLeaseInner> {
    let mut map = ctx.play_leases.lock();
    map.retain(|_, w| w.strong_count() > 0);
    if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
        return existing;
    }
    ctx.hub.notify_play(key, "moq", Some(&ctx.remote_addr_str));
    let lease = Arc::new(PlayLeaseInner {
        hub: Arc::clone(&ctx.hub),
        key: key.clone(),
        remote_addr: ctx.remote_addr_str.clone(),
        pts_norm: Mutex::new(LocPtsNormalizer::new()),
    });
    map.insert(key.clone(), Arc::downgrade(&lease));
    lease
}

#[inline]
pub(crate) fn video_gop_priority(group_id: u64) -> i32 {
    VIDEO_BASE_STREAM_PRIORITY + ((group_id % 900_000) as i32)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum EgressTrackKind {
    Catalog,
    Video,
    Audio,
}

impl EgressTrackKind {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            DEFAULT_CATALOG_TRACK_NAME => Some(Self::Catalog),
            DEFAULT_VIDEO_TRACK_NAME => Some(Self::Video),
            DEFAULT_AUDIO_TRACK_NAME => Some(Self::Audio),
            _ => None,
        }
    }

    const fn default_publisher_priority(self) -> u8 {
        match self {
            Self::Catalog => 0,
            Self::Audio => 32,
            Self::Video => 128,
        }
    }
}

pub(crate) async fn handle_track_status(
    ctx: Arc<SessionContext>,
    route: ConnectionRouteContext,
    ts: TrackStatus,
    mut send: MoqSendStream,
) {
    if is_reserved_namespace(&ts.track_namespace) {
        reject_request(
            send,
            MoqtRequestErrorCode::DoesNotExist,
            "reserved namespace",
        )
        .await;
        return;
    }
    let Ok(resolved) = route.resolve_namespace(&ts.track_namespace) else {
        reject_request(
            send,
            MoqtRequestErrorCode::DoesNotExist,
            "invalid namespace",
        )
        .await;
        return;
    };
    if !ctx.authenticate(
        &route,
        resolved.stream_key.stream(),
        ts.authorization_token.as_ref(),
        true,
    ) {
        reject_request(send, MoqtRequestErrorCode::Unauthorized, "unauthorized").await;
        return;
    }
    let Some(kind) = EgressTrackKind::from_name(&ts.track_name) else {
        reject_request(send, MoqtRequestErrorCode::DoesNotExist, "unknown track").await;
        return;
    };
    let Some(stream) = ctx.hub.get(&resolved.stream_key) else {
        reject_request(send, MoqtRequestErrorCode::DoesNotExist, "stream not found").await;
        return;
    };
    let cat = stream.ring.tracks.load();
    let exists = match kind {
        EgressTrackKind::Catalog => true,
        EgressTrackKind::Video => cat.video.is_some(),
        EgressTrackKind::Audio => cat.audio.is_some(),
    };
    if !exists {
        reject_request(send, MoqtRequestErrorCode::DoesNotExist, "track not active").await;
        return;
    }

    let ok = RequestOk {
        properties: build_track_properties(kind, ts.include_properties),
        ..RequestOk::default()
    };
    let _ = send_request_msg(&mut send, &RequestMessage::RequestOk(ok)).await;
    let _ = send.finish().await;
}

pub(crate) async fn handle_subscribe(
    ctx: Arc<SessionContext>,
    route: ConnectionRouteContext,
    sub: Subscribe,
    bi: MoqBiStream,
    reader: FramedMessageReader,
) {
    let (send, recv) = bi.into_split();

    if is_reserved_namespace(&sub.track_namespace) {
        reject_request(
            send,
            MoqtRequestErrorCode::DoesNotExist,
            "reserved namespace does not exist",
        )
        .await;
        return;
    }

    let Ok(resolved) = route.resolve_namespace(&sub.track_namespace) else {
        reject_request(
            send,
            MoqtRequestErrorCode::DoesNotExist,
            "invalid stream namespace",
        )
        .await;
        return;
    };

    if !ctx.authenticate(
        &route,
        resolved.stream_key.stream(),
        sub.authorization_token.as_ref(),
        true,
    ) {
        reject_request(send, MoqtRequestErrorCode::Unauthorized, "unauthorized").await;
        return;
    }

    let Some(kind) = EgressTrackKind::from_name(&sub.track_name) else {
        reject_request(
            send,
            MoqtRequestErrorCode::DoesNotExist,
            "track does not exist",
        )
        .await;
        return;
    };

    let policy = LagPolicy::LiveSmooth {
        initial_gops: ctx.config.initial_gops.max(1),
    };
    let Some((stream, mut ring_reader)) = ctx
        .hub
        .subscribe_or_pull(&resolved.stream_key, policy, PULL_SUBSCRIBE_WAIT)
        .await
    else {
        reject_request(
            send,
            MoqtRequestErrorCode::DoesNotExist,
            "stream does not exist",
        )
        .await;
        return;
    };
    let current_span = tracing::Span::current();
    current_span.record("stream", tracing::field::display(&resolved.stream_key));
    current_span.record("gen", stream.generation);

    match kind {
        EgressTrackKind::Catalog => {
            wait_initial_catalog_ready(&stream, &mut ring_reader).await;
            let ring_reader =
                apply_audio_preference(&stream, ring_reader, policy, route.audio_preference);
            let lease = acquire_play_lease(&ctx, &resolved.stream_key);
            run_catalog_egress(ctx, sub, send, recv, reader, ring_reader, lease).await;
        }
        EgressTrackKind::Video => {
            if !wait_video_track_ready(&stream, &mut ring_reader).await {
                reject_request(
                    send,
                    MoqtRequestErrorCode::DoesNotExist,
                    "video track does not exist",
                )
                .await;
                return;
            }
            // Re-anchor to the latest GOP keyframe after any readiness wait.
            if let Some(fresh) = ring_reader.resubscribe(policy) {
                ring_reader = fresh;
            }
            let lease = acquire_play_lease(&ctx, &resolved.stream_key);
            run_video_egress(ctx, sub, send, recv, reader, ring_reader, lease).await;
        }
        EgressTrackKind::Audio => {
            if !wait_audio_track_ready(&stream, &mut ring_reader).await {
                reject_request(
                    send,
                    MoqtRequestErrorCode::DoesNotExist,
                    "audio track does not exist",
                )
                .await;
                return;
            }
            let mut ring_reader =
                apply_audio_preference(&stream, ring_reader, policy, route.audio_preference);
            if ring_reader.tracks().audio.is_none() {
                reject_request(
                    send,
                    MoqtRequestErrorCode::DoesNotExist,
                    "audio track unavailable",
                )
                .await;
                return;
            }
            if let Some(fresh) = ring_reader.resubscribe(policy) {
                ring_reader = fresh;
            }
            let lease = acquire_play_lease(&ctx, &resolved.stream_key);
            run_audio_egress(ctx, sub, send, recv, reader, ring_reader, lease).await;
        }
    }
}

fn build_track_properties(kind: EgressTrackKind, include: bool) -> TrackProperties {
    if !include {
        return TrackProperties::default();
    }
    TrackProperties {
        publisher_priority: Some(kind.default_publisher_priority()),
        group_order: Some(GroupOrder::Ascending),
        timescale: match kind {
            EgressTrackKind::Catalog => None,
            EgressTrackKind::Video | EgressTrackKind::Audio => Some(1_000_000),
        },
        ..TrackProperties::default()
    }
}

fn apply_audio_preference(
    stream: &Arc<Stream>,
    reader: RingReader,
    policy: LagPolicy,
    pref: MoqAudioPreference,
) -> RingReader {
    match pref {
        MoqAudioPreference::Native => reader,
        MoqAudioPreference::Aac => stream.upgrade_aac_reader(reader, policy, opus_to_aac_bridge),
        MoqAudioPreference::Opus => stream.upgrade_opus_reader(reader, policy, aac_to_opus_bridge),
    }
}

/// Waits up to `3s` when a newly published stream has neither video nor audio config yet,
/// plus a brief `60ms` grace if `in_frames == 0` and only one track header has arrived so far.
async fn wait_initial_catalog_ready(stream: &Stream, reader: &mut RingReader) {
    let snap = stream.ring.tracks.load();
    if snap.video.is_none() && snap.audio.is_none() {
        let _ = tokio::time::timeout(INITIAL_CATALOG_WAIT, async {
            while {
                let s = stream.ring.tracks.load();
                s.video.is_none() && s.audio.is_none() && !stream.ring.is_closed()
            } {
                if matches!(reader.next_batch(1).await, ReadBatch::Closed) {
                    break;
                }
            }
        })
        .await;
    }

    let snap = stream.ring.tracks.load();
    let only_one = snap.video.is_some() ^ snap.audio.is_some();
    if only_one && stream.ring.in_frames.load(Ordering::Relaxed) == 0 && !stream.ring.is_closed() {
        let _ = tokio::time::timeout(COMPANION_TRACK_GRACE, async {
            while {
                let s = stream.ring.tracks.load();
                (s.video.is_none() || s.audio.is_none())
                    && stream.ring.in_frames.load(Ordering::Relaxed) == 0
                    && !stream.ring.is_closed()
            } {
                if matches!(reader.next_batch(1).await, ReadBatch::Closed) {
                    break;
                }
            }
        })
        .await;
    }
}

async fn wait_video_track_ready(stream: &Stream, reader: &mut RingReader) -> bool {
    if stream.ring.tracks.load().video.is_some() {
        return true;
    }
    if stream.ring.in_frames.load(Ordering::Relaxed) >= 30 {
        return false;
    }
    let _ = tokio::time::timeout(INITIAL_CATALOG_WAIT, async {
        while stream.ring.tracks.load().video.is_none()
            && stream.ring.in_frames.load(Ordering::Relaxed) < 30
            && !stream.ring.is_closed()
        {
            if matches!(reader.next_batch(1).await, ReadBatch::Closed) {
                break;
            }
        }
    })
    .await;
    stream.ring.tracks.load().video.is_some()
}

async fn wait_audio_track_ready(stream: &Stream, reader: &mut RingReader) -> bool {
    if stream.ring.tracks.load().audio.is_some() {
        return true;
    }
    if stream.ring.in_frames.load(Ordering::Relaxed) >= 15 {
        return false;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while stream.ring.tracks.load().audio.is_none()
            && stream.ring.in_frames.load(Ordering::Relaxed) < 15
            && !stream.ring.is_closed()
        {
            if matches!(reader.next_batch(1).await, ReadBatch::Closed) {
                break;
            }
        }
    })
    .await;
    stream.ring.tracks.load().audio.is_some()
}

fn now_epoch_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
}

async fn emit_catalog_group(
    ctx: &SessionContext,
    track_alias: u64,
    group_id: u64,
    cat: &TrackCatalog,
) -> Result<Vec<MsfTrack>, ()> {
    let msf = MsfCatalog::from_track_catalog(cat, now_epoch_ms());
    let json = msf.to_json_bytes().map_err(|_| ())?;
    let wire_bytes =
        single_object_subgroup_bytes(track_alias, group_id, 0, json).map_err(|_| ())?;
    let mut uni = ctx.transport.open_uni().await.map_err(|_| ())?;
    uni.set_priority(CATALOG_STREAM_PRIORITY);
    uni.write_chunk(wire_bytes).await.map_err(|_| ())?;
    uni.finish().await.map_err(|_| ())?;
    Ok(msf.tracks)
}

async fn run_catalog_egress(
    ctx: Arc<SessionContext>,
    sub: Subscribe,
    mut send: MoqSendStream,
    mut recv: MoqRecvStream,
    mut req_reader: FramedMessageReader,
    mut ring_reader: RingReader,
    _lease: Arc<PlayLeaseInner>,
) {
    let track_alias = ctx.alloc_egress_track_alias();
    let sub_ok = SubscribeOk {
        track_alias,
        properties: build_track_properties(EgressTrackKind::Catalog, sub.include_properties),
        ..SubscribeOk::default()
    };
    if send_request_msg(&mut send, &RequestMessage::SubscribeOk(sub_ok))
        .await
        .is_err()
    {
        return;
    }

    let mut forward = sub.forward;
    let mut group_id = 0u64;
    let mut stream_count = 0u64;
    let mut last_tracks: Option<Vec<MsfTrack>> = None;

    let initial_cat = ring_reader.tracks();
    if forward {
        let Ok(sent) = emit_catalog_group(&ctx, track_alias, group_id, &initial_cat).await else {
            return;
        };
        last_tracks = Some(sent);
        group_id += 1;
        stream_count += 1;
    }

    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut recv_eof = false;

    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => break,
            upd_res = poll_subscribe_updates(&ctx, &mut req_reader, &mut recv), if !recv_eof => {
                match upd_res {
                    UpdatePoll::Updated(new_fwd) => {
                        if send_request_msg(&mut send, &RequestMessage::RequestOk(RequestOk::default()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if let Some(f) = new_fwd {
                            let became_true = !forward && f;
                            forward = f;
                            if became_true && last_tracks.is_none() {
                                let snap = ring_reader.tracks();
                                let Ok(sent) = emit_catalog_group(&ctx, track_alias, group_id, &snap).await else {
                                    break;
                                };
                                last_tracks = Some(sent);
                                group_id += 1;
                                stream_count += 1;
                            }
                        }
                    }
                    UpdatePoll::CleanFin => recv_eof = true,
                    UpdatePoll::Ended => break,
                }
            }
            _ = send.stopped() => break,
            batch = ring_reader.next_batch(64) => {
                match batch {
                    ReadBatch::TracksUpdated(new_cat) => {
                        if !forward {
                            continue;
                        }
                        let candidate = MsfCatalog::from_track_catalog(&new_cat, None);
                        if last_tracks.as_ref() != Some(&candidate.tracks) {
                            let Ok(sent) = emit_catalog_group(&ctx, track_alias, group_id, &new_cat).await else {
                                break;
                            };
                            last_tracks = Some(sent);
                            group_id += 1;
                            stream_count += 1;
                        }
                    }
                    ReadBatch::Frames { .. } => {}
                    ReadBatch::Closed => {
                        let done = PublishDone::track_ended(stream_count, "stream ended");
                        let _ = send_request_msg(&mut send, &RequestMessage::PublishDone(done)).await;
                        let _ = send.finish().await;
                        break;
                    }
                }
            }
        }
    }
}

// ── Non-blocking Per-GOP Video Subgroup Dispatcher ───────────────────────────

enum GopCmd {
    Chunk(Bytes),
    Finish,
}

struct InFlightVideoGop {
    cmd_tx: mpsc::Sender<GopCmd>,
    reset_tx: Option<oneshot::Sender<u32>>,
    done: Arc<AtomicBool>,
}

impl InFlightVideoGop {
    fn spawn(mut send: MoqSendStream, initial_chunk: Bytes) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<GopCmd>(PER_GOP_CHANNEL_CAP);
        let (reset_tx, mut reset_rx) = oneshot::channel::<u32>();
        let done = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done);

        tokio::spawn(
            async move {
                let run = async {
                    if send.write_chunk(initial_chunk).await.is_err() {
                        return;
                    }
                    while let Some(cmd) = cmd_rx.recv().await {
                        match cmd {
                            GopCmd::Chunk(chunk) => {
                                if send.write_chunk(chunk).await.is_err() {
                                    return;
                                }
                            }
                            GopCmd::Finish => {
                                let _ = send.finish().await;
                                return;
                            }
                        }
                    }
                    let _ = send.finish().await;
                };

                tokio::select! {
                    biased;
                    Ok(code) = &mut reset_rx => {
                        send.reset(code);
                    }
                    _ = run => {}
                }
                done_bg.store(true, Ordering::Release);
            }
            .instrument(tracing::Span::current()),
        );

        Self {
            cmd_tx,
            reset_tx: Some(reset_tx),
            done,
        }
    }

    #[inline]
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn reset_now(&mut self, code: u32) {
        if let Some(tx) = self.reset_tx.take() {
            let _ = tx.send(code);
        }
    }

    fn finish_gracefully(&self) {
        let _ = self.cmd_tx.try_send(GopCmd::Finish);
    }
}

async fn run_video_egress(
    ctx: Arc<SessionContext>,
    sub: Subscribe,
    mut send: MoqSendStream,
    mut recv: MoqRecvStream,
    mut req_reader: FramedMessageReader,
    mut ring_reader: RingReader,
    lease: Arc<PlayLeaseInner>,
) {
    let pub_prio = EgressTrackKind::Video.default_publisher_priority();
    let track_alias = ctx.alloc_egress_track_alias();
    let sub_ok = SubscribeOk {
        track_alias,
        properties: build_track_properties(EgressTrackKind::Video, sub.include_properties),
        ..SubscribeOk::default()
    };
    if send_request_msg(&mut send, &RequestMessage::SubscribeOk(sub_ok))
        .await
        .is_err()
    {
        return;
    }

    let mut forward = sub.forward;
    let mut group_id = 0u64;
    let mut stream_count = 0u64;
    let mut object_id = 0u64;
    let mut awaiting_keyframe = true;

    let mut current_gop: Option<(InFlightVideoGop, SubgroupWriter)> = None;
    let mut draining_gops: VecDeque<InFlightVideoGop> = VecDeque::new();

    let reset_all_inflight = |cur: &mut Option<(InFlightVideoGop, SubgroupWriter)>,
                              draining: &mut VecDeque<InFlightVideoGop>,
                              code: u32| {
        if let Some((mut gop, _)) = cur.take() {
            gop.reset_now(code);
        }
        while let Some(mut old) = draining.pop_front() {
            if !old.is_done() {
                old.reset_now(code);
            }
        }
    };

    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut recv_eof = false;

    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => {
                reset_all_inflight(
                    &mut current_gop,
                    &mut draining_gops,
                    MoqtStreamResetCode::GoingAway.as_u32(),
                );
                break;
            }
            upd_res = poll_subscribe_updates(&ctx, &mut req_reader, &mut recv), if !recv_eof => {
                match upd_res {
                    UpdatePoll::Updated(new_fwd) => {
                        if send_request_msg(&mut send, &RequestMessage::RequestOk(RequestOk::default()))
                            .await
                            .is_err()
                        {
                            reset_all_inflight(
                                &mut current_gop,
                                &mut draining_gops,
                                MoqtStreamResetCode::Cancelled.as_u32(),
                            );
                            break;
                        }
                        if let Some(f) = new_fwd {
                            if !f && forward {
                                reset_all_inflight(
                                    &mut current_gop,
                                    &mut draining_gops,
                                    MoqtStreamResetCode::Cancelled.as_u32(),
                                );
                                awaiting_keyframe = true;
                            }
                            forward = f;
                        }
                    }
                    UpdatePoll::CleanFin => recv_eof = true,
                    UpdatePoll::Ended => {
                        reset_all_inflight(
                            &mut current_gop,
                            &mut draining_gops,
                            MoqtStreamResetCode::Cancelled.as_u32(),
                        );
                        break;
                    }
                }
            }
            _ = send.stopped() => {
                reset_all_inflight(
                    &mut current_gop,
                    &mut draining_gops,
                    MoqtStreamResetCode::Cancelled.as_u32(),
                );
                break;
            }
            batch = ring_reader.next_batch(32) => {
                match batch {
                    ReadBatch::TracksUpdated(_) => {}
                    ReadBatch::Frames { items, skipped } => {
                        if skipped > 0 {
                            // Ring buffer jumped forward: immediately RESET unfinished old GOP streams
                            // so stale video tail bytes never cause head-of-line blocking!
                            reset_all_inflight(
                                &mut current_gop,
                                &mut draining_gops,
                                MoqtStreamResetCode::TooFarBehind.as_u32(),
                            );
                            awaiting_keyframe = true;
                        }

                        if !forward {
                            continue;
                        }

                        for frame in items {
                            let FramePayload::Video { is_keyframe, .. } = &frame.payload else {
                                continue;
                            };

                            if *is_keyframe {
                                awaiting_keyframe = false;
                                if let Some((prev_gop, _)) = current_gop.take() {
                                    prev_gop.finish_gracefully();
                                    if !prev_gop.is_done() {
                                        draining_gops.push_back(prev_gop);
                                    }
                                }
                                draining_gops.retain(|g| !g.is_done());
                                // Bound concurrent stalled old GOPs on slow QUIC consumers.
                                while draining_gops.len() > MAX_INFLIGHT_OLD_VIDEO_GOPS {
                                    if let Some(mut stale) = draining_gops.pop_front() {
                                        stale.reset_now(MoqtStreamResetCode::TooFarBehind.as_u32());
                                    }
                                }

                                let Some(loc_payload) = pack_frame(&frame, &lease) else {
                                    continue;
                                };
                                let Ok(uni) = ctx.transport.open_uni().await else {
                                    return;
                                };
                                uni.set_priority(video_gop_priority(group_id));

                                let hdr = GroupHeader::live_gop(track_alias, group_id, pub_prio);
                                let mut writer = SubgroupWriter::new(hdr.flags);
                                let mut buf = BytesMut::with_capacity(16 + loc_payload.len());
                                if hdr.encode(&mut buf).is_err()
                                    || writer
                                        .encode_object(&SubgroupObject::normal(0, loc_payload), &mut buf)
                                        .is_err()
                                {
                                    continue;
                                }

                                let gop_handle = InFlightVideoGop::spawn(uni, buf.freeze());
                                current_gop = Some((gop_handle, writer));
                                object_id = 1;
                                group_id += 1;
                                stream_count += 1;
                            } else if !awaiting_keyframe {
                                let Some((gop_handle, writer)) = current_gop.as_mut() else {
                                    continue;
                                };
                                let Some(loc_payload) = pack_frame(&frame, &lease) else {
                                    continue;
                                };
                                let mut buf = BytesMut::with_capacity(8 + loc_payload.len());
                                if writer
                                    .encode_object(
                                        &SubgroupObject::normal(object_id, loc_payload),
                                        &mut buf,
                                    )
                                    .is_err()
                                {
                                    continue;
                                }
                                object_id += 1;

                                if gop_handle.cmd_tx.try_send(GopCmd::Chunk(buf.freeze())).is_err()
                                {
                                    // Per-GOP buffer saturated on severely stalled consumer -> reset and resync at next IDR.
                                    reset_all_inflight(
                                        &mut current_gop,
                                        &mut draining_gops,
                                        MoqtStreamResetCode::TooFarBehind.as_u32(),
                                    );
                                    awaiting_keyframe = true;
                                }
                            }
                        }
                    }
                    ReadBatch::Closed => {
                        if let Some((gop, _)) = current_gop.take() {
                            gop.finish_gracefully();
                            draining_gops.push_back(gop);
                        }
                        let _ = tokio::time::timeout(Duration::from_millis(200), async {
                            while draining_gops.iter().any(|g| !g.is_done()) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        })
                        .await;
                        let done = PublishDone::track_ended(stream_count, "stream ended");
                        let _ = send_request_msg(&mut send, &RequestMessage::PublishDone(done)).await;
                        let _ = send.finish().await;
                        break;
                    }
                }
            }
        }
    }
}

async fn run_audio_egress(
    ctx: Arc<SessionContext>,
    sub: Subscribe,
    mut send: MoqSendStream,
    mut recv: MoqRecvStream,
    mut req_reader: FramedMessageReader,
    mut ring_reader: RingReader,
    lease: Arc<PlayLeaseInner>,
) {
    let pub_prio = EgressTrackKind::Audio.default_publisher_priority();
    let track_alias = ctx.alloc_egress_track_alias();
    let sub_ok = SubscribeOk {
        track_alias,
        properties: build_track_properties(EgressTrackKind::Audio, sub.include_properties),
        ..SubscribeOk::default()
    };
    if send_request_msg(&mut send, &RequestMessage::SubscribeOk(sub_ok))
        .await
        .is_err()
    {
        return;
    }

    let mut forward = sub.forward;
    let mut group_id = 0u64;
    let mut stream_count = 0u64;
    let mut object_id = 0u64;
    let mut group_anchor_pts_us: Option<u64> = None;
    let mut active_stream: Option<(MoqSendStream, SubgroupWriter)> = None;

    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut recv_eof = false;

    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => {
                if let Some((mut s, _)) = active_stream.take() {
                    s.reset(MoqtStreamResetCode::GoingAway.as_u32());
                }
                break;
            }
            upd_res = poll_subscribe_updates(&ctx, &mut req_reader, &mut recv), if !recv_eof => {
                match upd_res {
                    UpdatePoll::Updated(new_fwd) => {
                        if send_request_msg(&mut send, &RequestMessage::RequestOk(RequestOk::default()))
                            .await
                            .is_err()
                        {
                            if let Some((mut s, _)) = active_stream.take() {
                                s.reset(MoqtStreamResetCode::Cancelled.as_u32());
                            }
                            break;
                        }
                        if let Some(f) = new_fwd {
                            if !f && forward {
                                if let Some((mut s, _)) = active_stream.take() {
                                    let _ = s.finish().await;
                                }
                                group_anchor_pts_us = None;
                            }
                            forward = f;
                        }
                    }
                    UpdatePoll::CleanFin => recv_eof = true,
                    UpdatePoll::Ended => {
                        if let Some((mut s, _)) = active_stream.take() {
                            s.reset(MoqtStreamResetCode::Cancelled.as_u32());
                        }
                        break;
                    }
                }
            }
            _ = send.stopped() => {
                if let Some((mut s, _)) = active_stream.take() {
                    s.reset(MoqtStreamResetCode::Cancelled.as_u32());
                }
                break;
            }
            batch = ring_reader.next_batch(32) => {
                match batch {
                    ReadBatch::TracksUpdated(_) => {}
                    ReadBatch::Frames { items, skipped } => {
                        if skipped > 0 {
                            if let Some((mut s, _)) = active_stream.take() {
                                s.reset(MoqtStreamResetCode::TooFarBehind.as_u32());
                            }
                            group_anchor_pts_us = None;
                        }
                        if !forward {
                            continue;
                        }

                        for frame in items {
                            if !matches!(frame.payload, FramePayload::Audio { .. }) {
                                continue;
                            }
                            let (wire_pts_us, loc_payload) = {
                                let mut norm = lease.pts_norm.lock();
                                let wire_pts = norm.to_wire_pts_us(frame.pts_us);
                                let Ok(Some(packed)) = pack_media_frame(&frame, &mut norm) else {
                                    continue;
                                };
                                (wire_pts, packed)
                            };

                            let rotate_group = match (active_stream.is_some(), group_anchor_pts_us) {
                                (false, _) => true,
                                (true, Some(anchor)) => {
                                    wire_pts_us.saturating_sub(anchor) >= AUDIO_GROUP_SPAN_US
                                }
                                (true, None) => false,
                            };

                            if rotate_group {
                                if let Some((mut prev_s, _)) = active_stream.take() {
                                    let _ = prev_s.finish().await;
                                }
                                let Ok(mut uni) = ctx.transport.open_uni().await else {
                                    return;
                                };
                                uni.set_priority(AUDIO_STREAM_PRIORITY);
                                let hdr = GroupHeader::live_gop(track_alias, group_id, pub_prio);
                                let mut writer = SubgroupWriter::new(hdr.flags);
                                let mut buf = BytesMut::with_capacity(16 + loc_payload.len());
                                if hdr.encode(&mut buf).is_err()
                                    || writer
                                        .encode_object(&SubgroupObject::normal(0, loc_payload), &mut buf)
                                        .is_err()
                                {
                                    continue;
                                }
                                if uni.write_chunk(buf.freeze()).await.is_err() {
                                    return;
                                }
                                active_stream = Some((uni, writer));
                                group_anchor_pts_us = Some(wire_pts_us);
                                object_id = 1;
                                group_id += 1;
                                stream_count += 1;
                            } else if let Some((uni, writer)) = active_stream.as_mut() {
                                let mut buf = BytesMut::with_capacity(8 + loc_payload.len());
                                if writer
                                    .encode_object(
                                        &SubgroupObject::normal(object_id, loc_payload),
                                        &mut buf,
                                    )
                                    .is_err()
                                {
                                    continue;
                                }
                                object_id += 1;
                                if uni.write_chunk(buf.freeze()).await.is_err() {
                                    active_stream = None;
                                    group_anchor_pts_us = None;
                                }
                            }
                        }
                    }
                    ReadBatch::Closed => {
                        if let Some((mut s, _)) = active_stream.take() {
                            let _ = s.finish().await;
                        }
                        let done = PublishDone::track_ended(stream_count, "stream ended");
                        let _ = send_request_msg(&mut send, &RequestMessage::PublishDone(done)).await;
                        let _ = send.finish().await;
                        break;
                    }
                }
            }
        }
    }
}

#[inline]
fn pack_frame(frame: &MediaFrame, lease: &PlayLeaseInner) -> Option<Bytes> {
    let mut norm = lease.pts_norm.lock();
    pack_media_frame(frame, &mut norm).ok().flatten()
}

enum UpdatePoll {
    Updated(Option<bool>),
    CleanFin,
    Ended,
}

async fn poll_subscribe_updates(
    ctx: &SessionContext,
    req_reader: &mut FramedMessageReader,
    recv: &mut MoqRecvStream,
) -> UpdatePoll {
    match req_reader.next_request(recv).await {
        Ok(Some(RequestMessage::RequestUpdate(upd))) => {
            if ctx.validate_peer_request_id(upd.request_id).is_err() {
                return UpdatePoll::Ended;
            }
            UpdatePoll::Updated(upd.forward)
        }
        Ok(Some(_)) => {
            ctx.close_session(
                MoqtSessionCode::ProtocolViolation,
                "unexpected message on SUBSCRIBE request stream",
            );
            UpdatePoll::Ended
        }
        Ok(None) => UpdatePoll::CleanFin,
        Err(SessionStreamError::Wire(e)) => {
            ctx.close_session(e.session_code(), "malformed REQUEST_UPDATE");
            UpdatePoll::Ended
        }
        Err(SessionStreamError::Transport) => UpdatePoll::Ended,
    }
}
