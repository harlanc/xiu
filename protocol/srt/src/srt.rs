use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use commonlib::auth::{Auth, SecretCarrier};
use commonlib::trace::TraceId;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch, Notify};
use tracing::Instrument;
use xiu_core::hub::{Hub, HubError};
use xiu_core::ring::LagPolicy;

use crate::config::SrtConfig;
use crate::conn::SrtConnection;
use crate::errors::SrtError;
use crate::handshake::{
    random_socket_id, HandshakeListener, ListenerHandshakeStep, VerifiedConclusion,
};
use crate::packet::{ControlPacket, ControlType, ServerRejectReason, ShakeType, SrtPacket};
use crate::session::{play::SrtPlayer, publish::SrtPublisher};
use crate::streamid::SrtStreamMode;

const CONCLUSION_CACHE_TTL: Duration = Duration::from_secs(10);
const SESSION_INBOUND_CAP: usize = 4096;
const PULL_SUBSCRIBE_WAIT: Duration = Duration::from_millis(1200);

struct SessionRoute {
    peer_addr: SocketAddr,
    peer_socket_id: u32,
    inbound_tx: mpsc::Sender<(Instant, SrtPacket)>,
    close_notify: Arc<Notify>,
}

struct CachedConclusion {
    created_at: Instant,
    local_sockid: u32,
    rsp_bytes: Bytes,
}

enum AdmissionEvent {
    Accepted {
        peer_addr: SocketAddr,
        caller_sockid: u32,
        local_sockid: u32,
        rsp_bytes: Bytes,
    },
    Rejected {
        peer_addr: SocketAddr,
        caller_sockid: u32,
        local_sockid: u32,
    },
}

/// Single-port zero-lock multiplexed SRT Live Listener server.
pub struct SrtServer {
    config: SrtConfig,
    hub: Arc<Hub>,
    auth: Option<Auth>,
}

impl SrtServer {
    pub fn new(config: SrtConfig, hub: Arc<Hub>, auth: Option<Auth>) -> Result<Self, SrtError> {
        config.validate()?;
        Ok(Self { config, hub, auth })
    }

    pub async fn run(&self) -> Result<(), SrtError> {
        let addr_str = format!("{}:{}", self.config.bind, self.config.port);
        let bind_addr: SocketAddr = addr_str.parse().map_err(|e| {
            SrtError::InvalidConfig(format!("invalid SRT bind address '{addr_str}': {e}"))
        })?;
        let socket = UdpSocket::bind(bind_addr).await?;
        let (_tx, rx) = watch::channel(false);
        Self::serve_socket(
            socket,
            self.config.clone(),
            Arc::clone(&self.hub),
            self.auth.clone(),
            rx,
        )
        .await
    }

    /// Runs the single-socket SRT multiplexer on a pre-bound `UdpSocket` (Fail-fast startup).
    pub async fn serve_socket(
        socket: UdpSocket,
        config: SrtConfig,
        hub: Arc<Hub>,
        auth: Option<Auth>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), SrtError> {
        config.validate()?;
        let local_addr = socket.local_addr()?;
        tracing::info!("SRT server listening on srt://{local_addr}");

        let socket = Arc::new(socket);
        let listener_sockid = random_socket_id(0);
        let hs_listener = HandshakeListener::new(&config, listener_sockid)?;
        let server_epoch = Instant::now();

        let mut sessions: HashMap<u32, SessionRoute> = HashMap::new();
        let mut recent_conclusions: HashMap<(SocketAddr, u32), CachedConclusion> = HashMap::new();
        let mut in_flight_conclusions: HashSet<(SocketAddr, u32)> = HashSet::new();

        let (closed_sock_tx, mut closed_sock_rx) = mpsc::unbounded_channel::<u32>();
        let (admission_tx, mut admission_rx) = mpsc::unbounded_channel::<AdmissionEvent>();

        let mut buf = vec![0u8; 2048];
        let mut last_cache_gc = server_epoch;

        loop {
            while let Ok(dead_sockid) = closed_sock_rx.try_recv() {
                sessions.remove(&dead_sockid);
            }
            while let Ok(ev) = admission_rx.try_recv() {
                apply_admission_event(
                    ev,
                    &mut sessions,
                    &mut recent_conclusions,
                    &mut in_flight_conclusions,
                );
            }

            let recv_res = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => {
                    broadcast_shutdown(&socket, server_epoch, &sessions).await;
                    return Ok(());
                }
                Some(dead_sockid) = closed_sock_rx.recv(), if !sessions.is_empty() => {
                    sessions.remove(&dead_sockid);
                    continue;
                }
                Some(ev) = admission_rx.recv(), if !in_flight_conclusions.is_empty() => {
                    apply_admission_event(
                        ev,
                        &mut sessions,
                        &mut recent_conclusions,
                        &mut in_flight_conclusions,
                    );
                    continue;
                }
                res = socket.recv_from(&mut buf) => res,
            };

            let (n, peer_addr) = match recv_res {
                Ok(v) => v,
                Err(err) => {
                    // Transient UDP ICMP errors on loopback/WAN must not crash the shared listener.
                    tracing::debug!("SRT recv_from transient error: {err}");
                    continue;
                }
            };

            let Ok(dest_sockid) = SrtPacket::peek_dest_sockid(&buf[..n]) else {
                continue;
            };
            let now = Instant::now();

            // Fast path: O(1) zero-lock demux of established session traffic (`dest_sockid != 0`).
            if dest_sockid != 0 && dest_sockid != listener_sockid {
                if let Some(route) = sessions.get(&dest_sockid) {
                    if route.peer_addr == peer_addr {
                        let raw = Bytes::copy_from_slice(&buf[..n]);
                        if let Ok(pkt) =
                            SrtPacket::parse_with_addr_family(&raw, Some(peer_addr.is_ipv6()))
                        {
                            if let Err(mpsc::error::TrySendError::Closed(_)) =
                                route.inbound_tx.try_send((now, pkt))
                            {
                                sessions.remove(&dest_sockid);
                            }
                        }
                    }
                }
                continue;
            }

            // Handshake path (`dest_sockid == 0` or `listener_sockid`).
            let raw = Bytes::copy_from_slice(&buf[..n]);
            let Ok(SrtPacket::Control(ctrl_pkt)) =
                SrtPacket::parse_with_addr_family(&raw, Some(peer_addr.is_ipv6()))
            else {
                continue;
            };
            let ControlType::Handshake(hs_req) = &ctrl_pkt.control_type else {
                continue;
            };

            if now.saturating_duration_since(last_cache_gc) >= Duration::from_secs(2) {
                recent_conclusions.retain(|_, entry| {
                    now.saturating_duration_since(entry.created_at) < CONCLUSION_CACHE_TTL
                        && sessions.contains_key(&entry.local_sockid)
                });
                last_cache_gc = now;
            }

            let caller_key = (peer_addr, hs_req.socket_id);

            // Idempotent Conclusion response replay if the previous Conclusion response UDP packet was lost.
            if hs_req.shake_type == ShakeType::Conclusion {
                if let Some(cached) = recent_conclusions.get(&caller_key) {
                    if sessions.contains_key(&cached.local_sockid)
                        && now.saturating_duration_since(cached.created_at) < CONCLUSION_CACHE_TTL
                    {
                        let _ = socket.send_to(&cached.rsp_bytes, peer_addr).await;
                        continue;
                    }
                    recent_conclusions.remove(&caller_key);
                }
                if in_flight_conclusions.contains(&caller_key) {
                    continue;
                }
            }

            let now_ts_us = now.saturating_duration_since(server_epoch).as_micros() as u32;
            let time_bucket = current_cookie_bucket();

            let step = match hs_listener.handle_handshake(hs_req, peer_addr, now_ts_us, time_bucket)
            {
                Ok(step) => step,
                Err(_) => continue,
            };

            match step {
                ListenerHandshakeStep::SendPacket(rsp_pkt) => {
                    let _ = socket.send_to(&rsp_pkt.to_bytes(), peer_addr).await;
                }
                ListenerHandshakeStep::ConclusionVerified(verified) => {
                    // Synchronous Auth check (`commonlib::auth::Auth`).
                    if let Some(auth_ref) = &auth {
                        let carrier = verified
                            .stream_id
                            .raw_query
                            .as_ref()
                            .map(|q| SecretCarrier::Query(q.clone()));
                        let stream_name = verified.stream_id.key.stream().to_owned();
                        let is_pull = verified.stream_id.mode.is_pull();
                        if auth_ref
                            .authenticate(&stream_name, &carrier, is_pull)
                            .is_err()
                        {
                            let rej = hs_listener.build_rejection(
                                &verified.req_info,
                                peer_addr,
                                now_ts_us,
                                ServerRejectReason::Unauthorized.into(),
                            );
                            let _ = socket.send_to(&rej.to_bytes(), peer_addr).await;
                            continue;
                        }
                    }

                    // Pre-register `local_sockid` route BEFORE sending Conclusion response so zero
                    // ultra-fast loopback Data packets can arrive prior to route registration.
                    let local_sockid = allocate_local_sockid(listener_sockid, &sessions);
                    let caller_sockid = verified.req_info.socket_id;
                    let (inbound_tx, inbound_rx) = mpsc::channel(SESSION_INBOUND_CAP);
                    let close_notify = Arc::new(Notify::new());

                    sessions.insert(
                        local_sockid,
                        SessionRoute {
                            peer_addr,
                            peer_socket_id: caller_sockid,
                            inbound_tx,
                            close_notify: Arc::clone(&close_notify),
                        },
                    );
                    in_flight_conclusions.insert(caller_key);

                    spawn_admitted_session(
                        Arc::clone(&socket),
                        hs_listener.clone(),
                        config.clone(),
                        Arc::clone(&hub),
                        verified,
                        local_sockid,
                        server_epoch,
                        inbound_rx,
                        close_notify,
                        closed_sock_tx.clone(),
                        admission_tx.clone(),
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_admitted_session(
    socket: Arc<UdpSocket>,
    hs_listener: HandshakeListener,
    config: SrtConfig,
    hub: Arc<Hub>,
    verified: Box<VerifiedConclusion>,
    local_sockid: u32,
    server_epoch: Instant,
    inbound_rx: mpsc::Receiver<(Instant, SrtPacket)>,
    close_notify: Arc<Notify>,
    closed_sock_tx: mpsc::UnboundedSender<u32>,
    admission_tx: mpsc::UnboundedSender<AdmissionEvent>,
) {
    let peer_addr = verified.peer_addr;
    let caller_sockid = verified.req_info.socket_id;
    let stream_key = verified.stream_id.key.clone();
    let session_span = tracing::info_span!(
        "session",
        trace_id = %TraceId::next(),
        proto = "srt",
        peer = %peer_addr,
        sockid = %caller_sockid,
        stream = %stream_key,
        gen = tracing::field::Empty,
    );

    tokio::spawn(
        async move {
            let peer_str = peer_addr.to_string();
            let mode = verified.stream_id.mode;

            match mode {
                SrtStreamMode::Publish => {
                    let pub_res = hub
                        .publish(
                            stream_key.clone(),
                            "srt",
                            config.ring_capacity,
                            Some(&peer_str),
                        )
                        .await;

                    let guard = match pub_res {
                        Ok(g) => g,
                        Err(err) => {
                            let reason = match err {
                                HubError::AlreadyPublished(_) => ServerRejectReason::Conflict,
                                HubError::AdmissionDenied(_) => ServerRejectReason::Forbidden,
                            };
                            let ts_us = server_epoch.elapsed().as_micros() as u32;
                            let rej = hs_listener.build_rejection(
                                &verified.req_info,
                                peer_addr,
                                ts_us,
                                reason.into(),
                            );
                            let _ = socket.send_to(&rej.to_bytes(), peer_addr).await;
                            let _ = admission_tx.send(AdmissionEvent::Rejected {
                                peer_addr,
                                caller_sockid,
                                local_sockid,
                            });
                            return;
                        }
                    };
                    tracing::Span::current().record("gen", guard.stream.generation);

                    let ts_us = server_epoch.elapsed().as_micros() as u32;
                    let (conc_rsp, session) = verified.accept(local_sockid, ts_us);
                    let rsp_bytes = conc_rsp.to_bytes();
                    let _ = socket.send_to(&rsp_bytes, peer_addr).await;
                    let _ = admission_tx.send(AdmissionEvent::Accepted {
                        peer_addr,
                        caller_sockid,
                        local_sockid,
                        rsp_bytes,
                    });

                    let conn = SrtConnection::spawn(
                        socket,
                        session,
                        config.passphrase.clone(),
                        inbound_rx,
                        close_notify,
                        Some(closed_sock_tx),
                    );
                    if let Err(err) = SrtPublisher::run(conn, guard).await {
                        tracing::debug!("SRT publisher {stream_key} ({peer_addr}) finished: {err}");
                    }
                }
                SrtStreamMode::Play => {
                    let policy = LagPolicy::LiveSmooth {
                        initial_gops: config.initial_gops.max(1),
                    };
                    let Some((stream, reader)) = hub
                        .subscribe_or_pull(&stream_key, policy, PULL_SUBSCRIBE_WAIT)
                        .await
                    else {
                        let ts_us = server_epoch.elapsed().as_micros() as u32;
                        let rej = hs_listener.build_rejection(
                            &verified.req_info,
                            peer_addr,
                            ts_us,
                            ServerRejectReason::NotFound.into(),
                        );
                        let _ = socket.send_to(&rej.to_bytes(), peer_addr).await;
                        let _ = admission_tx.send(AdmissionEvent::Rejected {
                            peer_addr,
                            caller_sockid,
                            local_sockid,
                        });
                        return;
                    };
                    tracing::Span::current().record("gen", stream.generation);

                    let reader = stream.upgrade_aac_reader(
                        reader,
                        policy,
                        xiu_codec::transcode::opus_to_aac_bridge,
                    );

                    let ts_us = server_epoch.elapsed().as_micros() as u32;
                    let (conc_rsp, session) = verified.accept(local_sockid, ts_us);
                    let rsp_bytes = conc_rsp.to_bytes();
                    let _ = socket.send_to(&rsp_bytes, peer_addr).await;
                    let _ = admission_tx.send(AdmissionEvent::Accepted {
                        peer_addr,
                        caller_sockid,
                        local_sockid,
                        rsp_bytes,
                    });

                    let conn = SrtConnection::spawn(
                        socket,
                        session,
                        config.passphrase.clone(),
                        inbound_rx,
                        close_notify,
                        Some(closed_sock_tx),
                    );

                    hub.notify_play(&stream_key, "srt", Some(&peer_str));
                    if let Err(err) = SrtPlayer::run(conn, stream, reader).await {
                        tracing::debug!("SRT player {stream_key} ({peer_addr}) finished: {err}");
                    }
                    hub.notify_stop(&stream_key, "srt", Some(&peer_str));
                }
            }
        }
        .instrument(session_span),
    );
}

fn apply_admission_event(
    ev: AdmissionEvent,
    sessions: &mut HashMap<u32, SessionRoute>,
    recent_conclusions: &mut HashMap<(SocketAddr, u32), CachedConclusion>,
    in_flight_conclusions: &mut HashSet<(SocketAddr, u32)>,
) {
    match ev {
        AdmissionEvent::Accepted {
            peer_addr,
            caller_sockid,
            local_sockid,
            rsp_bytes,
        } => {
            in_flight_conclusions.remove(&(peer_addr, caller_sockid));
            if sessions.contains_key(&local_sockid) {
                recent_conclusions.insert(
                    (peer_addr, caller_sockid),
                    CachedConclusion {
                        created_at: Instant::now(),
                        local_sockid,
                        rsp_bytes,
                    },
                );
            }
        }
        AdmissionEvent::Rejected {
            peer_addr,
            caller_sockid,
            local_sockid,
        } => {
            in_flight_conclusions.remove(&(peer_addr, caller_sockid));
            sessions.remove(&local_sockid);
        }
    }
}

fn allocate_local_sockid(listener_sockid: u32, sessions: &HashMap<u32, SessionRoute>) -> u32 {
    loop {
        let id = random_socket_id(listener_sockid);
        if !sessions.contains_key(&id) {
            return id;
        }
    }
}

#[inline]
fn current_cookie_bucket() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn broadcast_shutdown(
    socket: &UdpSocket,
    server_epoch: Instant,
    sessions: &HashMap<u32, SessionRoute>,
) {
    let ts_us = server_epoch.elapsed().as_micros() as u32;
    for route in sessions.values() {
        route.close_notify.notify_waiters();
        let pkt = ControlPacket {
            timestamp: ts_us,
            dest_sockid: route.peer_socket_id,
            control_type: ControlType::Shutdown,
        };
        let _ = socket.send_to(&pkt.to_bytes(), route.peer_addr).await;
    }
}
