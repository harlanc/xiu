//! Single-UDP-port demultiplexer for Sans-IO `rtc` sessions.
//!
//! Security & protocol invariants:
//! 1. Only STUN `BINDING_REQUEST` packets carrying a registered `local_ufrag` in `USERNAME`,
//!    passing a `512/s` per-session fixed-window rate limiter, AND verifying `MESSAGE-INTEGRITY`
//!    HMAC-SHA1 against `local_pwd` may learn or migrate a `peer_addr` route.
//! 2. Subsequent DTLS / SRTP / SRTCP datagrams (which carry no `ufrag`) route in `O(1)` via
//!    `address_map[peer_addr]` using a zero-copy `BytesMut` slab slice.
//! 3. Under `0.0.0.0` / `[::]` wildcard binds, `learn_route` resolves and caches the exact
//!    `matched_local_addr` matching the session's registered Host Candidates so `rtc-ice`
//!    `find_local_candidate` never silently drops inbound packets.
//! 4. `SessionMuxHandle` cleans up its `ufrag` and all owned `peer_addr` routes on `Drop`.

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use parking_lot::Mutex;
use rtc::crypto::RTCCryptoProvider;
use rtc::stun::attributes::ATTR_USERNAME;
use rtc::stun::integrity::MessageIntegrity;
use rtc::stun::message::{is_stun_message, Message as StunMessage, BINDING_REQUEST};
use smallvec::SmallVec;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Notify};
use tracing::Instrument;

pub const SESSION_CHANNEL_CAPACITY: usize = 128;
pub const INGEST_SESSION_CHANNEL_CAPACITY: usize = 512;
const MAX_STUN_CHECKS_PER_SEC: u32 = 512;
const MAX_LEARNED_ADDRS_PER_SESSION: usize = 16;
const RECV_SLAB_CAPACITY: usize = 64 * 1024;
const MIN_DATAGRAM_HEADROOM: usize = 2048;

#[derive(Debug)]
pub struct InboundDatagram {
    pub peer_addr: SocketAddr,
    pub local_addr: SocketAddr,
    pub bytes: BytesMut,
}

struct CheckRateLimiter {
    window_start: Instant,
    count: u32,
}

impl CheckRateLimiter {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
        }
    }

    #[inline]
    fn allow(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.count = 0;
        }
        self.count += 1;
        self.count <= MAX_STUN_CHECKS_PER_SEC
    }
}

struct MuxSessionEntry {
    ufrag: String,
    pwd: String,
    candidates: SmallVec<[SocketAddr; 4]>,
    tx: mpsc::Sender<InboundDatagram>,
    rate_limiter: Mutex<CheckRateLimiter>,
    learned_addrs: Mutex<VecDeque<SocketAddr>>,
}

struct RouteEntry {
    session: Weak<MuxSessionEntry>,
    matched_local_addr: SocketAddr,
}

pub struct UdpMuxRouter {
    socket: Arc<UdpSocket>,
    bind_addr: SocketAddr,
    base_host_ips: Vec<IpAddr>,
    crypto: Arc<dyn RTCCryptoProvider>,
    sessions_by_ufrag: Mutex<HashMap<String, Arc<MuxSessionEntry>>>,
    sessions_by_id: Mutex<HashMap<u64, Arc<MuxSessionEntry>>>,
    address_map: Mutex<HashMap<SocketAddr, RouteEntry>>,
    next_session_id: AtomicU64,
    closed: AtomicBool,
    close_notify: Arc<Notify>,
}

impl UdpMuxRouter {
    pub fn new(
        socket: Arc<UdpSocket>,
        public_ips: Vec<IpAddr>,
        crypto: Arc<dyn RTCCryptoProvider>,
    ) -> io::Result<Arc<Self>> {
        let bind_addr = normalize_socket_addr(socket.local_addr()?);
        let base_host_ips = discover_base_host_ips(bind_addr, &public_ips);
        let close_notify = Arc::new(Notify::new());
        let router = Arc::new(Self {
            socket: Arc::clone(&socket),
            bind_addr,
            base_host_ips,
            crypto,
            sessions_by_ufrag: Mutex::new(HashMap::new()),
            sessions_by_id: Mutex::new(HashMap::new()),
            address_map: Mutex::new(HashMap::new()),
            next_session_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            close_notify: Arc::clone(&close_notify),
        });
        let listener_span = tracing::info_span!(
            parent: None,
            "listener",
            proto = "webrtc_udp",
            bind = %bind_addr,
        );
        tokio::spawn(
            Self::recv_pump(Arc::downgrade(&router), socket, close_notify)
                .instrument(listener_span),
        );
        Ok(router)
    }

    #[inline]
    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }

    #[inline]
    pub fn bind_addr(&self) -> SocketAddr {
        self.bind_addr
    }

    pub fn active_session_count(&self) -> usize {
        self.sessions_by_id.lock().len()
    }

    pub fn active_route_count(&self) -> usize {
        self.address_map.lock().len()
    }

    /// Computes the ordered list of Host Candidate `SocketAddr`s to inject into a new session's
    /// `RTCPeerConnection` prior to `create_answer`.
    pub fn host_candidates_for(
        &self,
        signaling_local_ip: Option<IpAddr>,
    ) -> SmallVec<[SocketAddr; 4]> {
        let port = self.bind_addr.port();
        let mut out: SmallVec<[SocketAddr; 4]> = self
            .base_host_ips
            .iter()
            .map(|&ip| SocketAddr::new(ip, port))
            .collect();

        if self.bind_addr.ip().is_unspecified() {
            if let Some(ip) = signaling_local_ip.map(normalize_ip) {
                if !ip.is_unspecified() && ip.is_ipv4() == self.bind_addr.is_ipv4() {
                    let cand = SocketAddr::new(ip, port);
                    if !out.contains(&cand) {
                        out.push(cand);
                    }
                }
            }
        }
        out
    }

    /// Synchronously registers `(local_ufrag, local_pwd)` BEFORE the HTTP `201 Created` response
    /// is written so sub-millisecond initial STUN Binding Requests never race registration.
    pub fn register_session(
        self: &Arc<Self>,
        ufrag: String,
        pwd: String,
        candidates: SmallVec<[SocketAddr; 4]>,
    ) -> io::Result<(SessionMuxHandle, mpsc::Receiver<InboundDatagram>)> {
        self.register_session_with_capacity(ufrag, pwd, candidates, SESSION_CHANNEL_CAPACITY)
    }

    pub fn register_session_with_capacity(
        self: &Arc<Self>,
        ufrag: String,
        pwd: String,
        candidates: SmallVec<[SocketAddr; 4]>,
        channel_capacity: usize,
    ) -> io::Result<(SessionMuxHandle, mpsc::Receiver<InboundDatagram>)> {
        validate_ufrag(&ufrag)?;
        if candidates.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "session requires at least one local host candidate",
            ));
        }

        let mut by_ufrag = self.sessions_by_ufrag.lock();
        let mut by_id = self.sessions_by_id.lock();
        if self.closed.load(Ordering::Acquire) {
            return Err(io::Error::new(ErrorKind::BrokenPipe, "udp mux is closed"));
        }
        if by_ufrag.contains_key(&ufrag) {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!("duplicate ICE ufrag registered on udp mux: {ufrag}"),
            ));
        }

        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(channel_capacity.max(16));
        let entry = Arc::new(MuxSessionEntry {
            ufrag: ufrag.clone(),
            pwd,
            candidates,
            tx,
            rate_limiter: Mutex::new(CheckRateLimiter::new()),
            learned_addrs: Mutex::new(VecDeque::with_capacity(MAX_LEARNED_ADDRS_PER_SESSION)),
        });

        by_id.insert(id, Arc::clone(&entry));
        by_ufrag.insert(ufrag, entry);

        Ok((
            SessionMuxHandle {
                id,
                mux: Arc::clone(self),
            },
            rx,
        ))
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.sessions_by_id.lock().clear();
        self.sessions_by_ufrag.lock().clear();
        self.address_map.lock().clear();
        self.close_notify.notify_waiters();
    }

    fn unregister_session(&self, id: u64) {
        let removed = self.sessions_by_id.lock().remove(&id);
        let Some(entry) = removed else {
            return;
        };
        {
            let mut by_ufrag = self.sessions_by_ufrag.lock();
            if by_ufrag
                .get(&entry.ufrag)
                .is_some_and(|cur| Arc::ptr_eq(cur, &entry))
            {
                by_ufrag.remove(&entry.ufrag);
            }
        }
        self.address_map.lock().retain(|_, route| {
            route
                .session
                .upgrade()
                .is_some_and(|c| !Arc::ptr_eq(&c, &entry))
        });
    }

    async fn recv_pump(router: Weak<Self>, socket: Arc<UdpSocket>, close_notify: Arc<Notify>) {
        let mut slab = BytesMut::with_capacity(RECV_SLAB_CAPACITY);
        loop {
            if slab.capacity() - slab.len() < MIN_DATAGRAM_HEADROOM {
                slab.reserve(RECV_SLAB_CAPACITY);
            }

            let recv_res = tokio::select! {
                biased;
                _ = close_notify.notified() => break,
                res = socket.recv_buf_from(&mut slab) => res,
            };

            let Some(this) = router.upgrade() else {
                break;
            };
            if this.closed.load(Ordering::Acquire) {
                break;
            }

            match recv_res {
                Ok((n, raw_peer)) => {
                    let pkt = slab.split_to(n);
                    if n > 0 {
                        this.route_datagram(pkt, raw_peer);
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::Interrupted
                            | ErrorKind::WouldBlock
                            | ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionRefused
                    ) =>
                {
                    continue;
                }
                Err(err) => {
                    tracing::warn!("webrtc udp mux socket recv failed: {err}");
                    this.close();
                    break;
                }
            }
        }
    }

    fn route_datagram(&self, bytes: BytesMut, raw_peer: SocketAddr) {
        let peer_addr = normalize_socket_addr(raw_peer);

        if let Some(entry) = self.authenticate_stun_binding_request(&bytes) {
            let local_addr = self.learn_route(peer_addr, &entry);
            let _ = entry.tx.try_send(InboundDatagram {
                peer_addr,
                local_addr,
                bytes,
            });
            return;
        }

        let matched = {
            let map = self.address_map.lock();
            map.get(&peer_addr)
                .and_then(|r| r.session.upgrade().map(|s| (s, r.matched_local_addr)))
        };
        if let Some((entry, local_addr)) = matched {
            let _ = entry.tx.try_send(InboundDatagram {
                peer_addr,
                local_addr,
                bytes,
            });
        }
    }

    fn authenticate_stun_binding_request(&self, data: &[u8]) -> Option<Arc<MuxSessionEntry>> {
        if !is_stun_message(data) {
            return None;
        }
        let mut msg = StunMessage::new();
        msg.unmarshal_binary(data).ok()?;
        if msg.typ != BINDING_REQUEST {
            return None;
        }
        let raw_username = msg.get(ATTR_USERNAME).ok()?;
        let username = std::str::from_utf8(&raw_username).ok()?;
        let local_ufrag = username.split(':').next()?;

        let entry = self.sessions_by_ufrag.lock().get(local_ufrag).cloned()?;
        if !entry.rate_limiter.lock().allow(Instant::now()) {
            return None;
        }
        MessageIntegrity::check(&mut msg, entry.pwd.as_bytes(), self.crypto.crypto()).ok()?;
        Some(entry)
    }

    fn learn_route(&self, peer_addr: SocketAddr, entry: &Arc<MuxSessionEntry>) -> SocketAddr {
        {
            let map = self.address_map.lock();
            if let Some(existing) = map.get(&peer_addr) {
                if existing
                    .session
                    .upgrade()
                    .is_some_and(|cur| Arc::ptr_eq(&cur, entry))
                {
                    return existing.matched_local_addr;
                }
            }
        }

        let matched_local_addr = self.resolve_matched_local_addr(peer_addr, &entry.candidates);
        let evicted = {
            let mut learned = entry.learned_addrs.lock();
            if let Some(pos) = learned.iter().position(|&a| a == peer_addr) {
                learned.remove(pos);
            }
            let evicted = if learned.len() >= MAX_LEARNED_ADDRS_PER_SESSION {
                learned.pop_front()
            } else {
                None
            };
            learned.push_back(peer_addr);
            evicted
        };

        let mut map = self.address_map.lock();
        map.insert(
            peer_addr,
            RouteEntry {
                session: Arc::downgrade(entry),
                matched_local_addr,
            },
        );
        if let Some(old_addr) = evicted {
            if old_addr != peer_addr
                && map
                    .get(&old_addr)
                    .and_then(|r| r.session.upgrade())
                    .is_some_and(|owner| Arc::ptr_eq(&owner, entry))
            {
                map.remove(&old_addr);
            }
        }
        matched_local_addr
    }

    fn resolve_matched_local_addr(
        &self,
        peer_addr: SocketAddr,
        candidates: &[SocketAddr],
    ) -> SocketAddr {
        if candidates.is_empty() {
            return self.bind_addr;
        }
        if !self.bind_addr.ip().is_unspecified() && candidates.contains(&self.bind_addr) {
            return self.bind_addr;
        }
        if peer_addr.ip().is_loopback() {
            if let Some(&c) = candidates
                .iter()
                .find(|c| c.ip().is_loopback() && c.is_ipv4() == peer_addr.is_ipv4())
            {
                return c;
            }
        }
        if let Some(ip) = probe_outbound_ip(peer_addr) {
            let probed = SocketAddr::new(ip, self.bind_addr.port());
            if candidates.contains(&probed) {
                return probed;
            }
        }
        candidates
            .iter()
            .copied()
            .find(|c| !c.ip().is_loopback() && c.is_ipv4() == peer_addr.is_ipv4())
            .or_else(|| candidates.iter().copied().find(|c| !c.ip().is_loopback()))
            .unwrap_or(candidates[0])
    }
}

impl Drop for UdpMuxRouter {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.close_notify.notify_waiters();
    }
}

/// RAII registration token owned exclusively by a single WHIP/WHEP session task.
pub struct SessionMuxHandle {
    id: u64,
    mux: Arc<UdpMuxRouter>,
}

impl SessionMuxHandle {
    #[inline]
    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.mux.socket
    }
}

impl Drop for SessionMuxHandle {
    fn drop(&mut self) {
        self.mux.unregister_session(self.id);
    }
}

fn validate_ufrag(ufrag: &str) -> io::Result<()> {
    let valid = (4..=256).contains(&ufrag.len())
        && ufrag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
    if valid {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid RFC 8445 ICE ufrag: {ufrag:?}"),
        ))
    }
}

pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

pub(crate) fn normalize_socket_addr(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(normalize_ip(addr.ip()), addr.port())
}

pub(crate) fn probe_outbound_ip(target: SocketAddr) -> Option<IpAddr> {
    let bind_any = if target.is_ipv4() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    };
    let sock = std::net::UdpSocket::bind(bind_any).ok()?;
    sock.connect(target).ok()?;
    Some(normalize_ip(sock.local_addr().ok()?.ip()))
}

fn discover_base_host_ips(bind_addr: SocketAddr, public_ips: &[IpAddr]) -> Vec<IpAddr> {
    let mut ips = Vec::with_capacity(2 + public_ips.len());
    let push_unique = |list: &mut Vec<IpAddr>, ip: IpAddr| {
        let ip = normalize_ip(ip);
        if !ip.is_unspecified() && !list.contains(&ip) {
            list.push(ip);
        }
    };

    if !bind_addr.ip().is_unspecified() {
        push_unique(&mut ips, bind_addr.ip());
        for &pub_ip in public_ips {
            push_unique(&mut ips, pub_ip);
        }
        return ips;
    }

    if bind_addr.is_ipv4() {
        push_unique(&mut ips, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let probe_target = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 80);
        if let Some(ip) = probe_outbound_ip(probe_target) {
            if ip.is_ipv4() {
                push_unique(&mut ips, ip);
            }
        }
        for &pub_ip in public_ips {
            let norm = normalize_ip(pub_ip);
            if norm.is_ipv4() {
                push_unique(&mut ips, norm);
            }
        }
    } else {
        push_unique(&mut ips, IpAddr::V6(Ipv6Addr::LOCALHOST));
        let probe_target = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
            80,
        );
        if let Some(ip) = probe_outbound_ip(probe_target) {
            push_unique(&mut ips, ip);
        }
        for &pub_ip in public_ips {
            push_unique(&mut ips, pub_ip);
        }
    }
    ips
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_discovery_normalizes_mapped_ips_and_ignores_duplicates() {
        let mapped = "::ffff:192.0.2.42".parse().unwrap();
        let native = "192.0.2.42".parse().unwrap();
        let v6 = "2001:db8::1".parse().unwrap();
        let candidates =
            discover_base_host_ips("[::]:5000".parse().unwrap(), &[native, mapped, v6]);
        assert!(candidates.contains(&v6));
        assert!(candidates.contains(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert_eq!(candidates.iter().filter(|&&ip| ip == native).count(), 1);
        assert!(!candidates.contains(&mapped));
    }

    #[test]
    fn check_budget_resets_only_at_the_window_boundary() {
        let mut limiter = CheckRateLimiter::new();
        let now = limiter.window_start;
        for _ in 0..MAX_STUN_CHECKS_PER_SEC {
            assert!(limiter.allow(now));
        }
        assert!(!limiter.allow(now + Duration::from_millis(999)));
        assert!(limiter.allow(now + Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn rebinding_evicts_old_routes_without_removing_the_new_owner() {
        let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap());
        let ctx = crate::SharedWebRtcContext::new(socket, vec![]).unwrap();
        let mux = ctx.mux();
        let local: SocketAddr = "192.0.2.1:9000".parse().unwrap();
        let register = |name: &str| {
            let handle = mux
                .register_session(name.into(), "password".into(), smallvec::smallvec![local])
                .unwrap()
                .0;
            let entry = mux.sessions_by_id.lock()[&handle.id].clone();
            (handle, entry)
        };
        let (a, first) = register("first");
        let (b, second) = register("second");
        let peer = |i| SocketAddr::from(([127, 0, 0, 1], 6000 + i));
        assert_eq!(
            mux.resolve_matched_local_addr(peer(0), &[]),
            mux.bind_addr()
        );
        assert_eq!(mux.learn_route(peer(0), &first), local);
        mux.learn_route(peer(0), &second);
        for i in 1..=MAX_LEARNED_ADDRS_PER_SESSION as u16 + 1 {
            mux.learn_route(peer(i), &first);
        }
        assert_eq!(mux.active_route_count(), MAX_LEARNED_ADDRS_PER_SESSION + 1);
        assert!(!mux.address_map.lock().contains_key(&peer(1)));
        drop(a);
        assert_eq!(mux.active_route_count(), 1);
        drop(b);
        assert_eq!(mux.active_route_count(), 0);
        mux.close();
    }
}
