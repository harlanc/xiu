use super::define::{self, rtsp_method_name};
use super::errors::SessionError;
use super::{
    get_header_ci, read_wire_frame, write_interleaved_packet, write_rtsp_text, RtspWireFrame,
    UdpInboundPacket, RTSP_IO_TIMEOUT,
};
use crate::global_trait::{Marshal, Unmarshal};
use crate::rtsp_range::RtspRange;
use crate::rtsp_track::{bind_udp_pair, RtspTrack, TrackType};
use crate::rtsp_transport::{ProtocolType, RtspTransport};
use crate::sdp::Sdp;
use bytes::{Bytes, BytesMut};
use commonlib::auth::{Auth, SecretCarrier};
use commonlib::http::{
    HttpRequest as RtspRequest, HttpResponse as RtspResponse, Marshal as RtspMarshal,
    Unmarshal as RtspUnmarshal,
};
use http::StatusCode;
use rand::RngExt;
use smallvec::SmallVec;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tracing::Instrument;
use xiu_core::hub::{Hub, HubError, PublisherGuard, Stream};
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{FramePayload, Rational, StreamKey};
use xiu_core::ring::{LagPolicy, ReadBatch, RingReader, DEFAULT_RING_CAPACITY};
use xrtp::{parse_rtp_packet, push_unpacked_to_ring, RtpPiece, UnpackedItem};

const MAX_MERGED_WRITE_BYTES: usize = 32 * 1024;

pub struct RtspServerSession {
    read_half: OwnedReadHalf,
    write_half: OwnedWriteHalf,
    read_buf: BytesMut,
    hub: Arc<Hub>,
    auth: Option<Auth>,
    remote_addr: SocketAddr,
    pub session_id: Option<String>,
    pub session_type: define::ServerSessionType,
    pub stream_key: Option<StreamKey>,
    sdp: Sdp,
    tracks: HashMap<TrackType, RtspTrack>,
    publisher: Option<PublisherGuard>,
    play_stream: Option<Arc<Stream>>,
    play_reader: Option<RingReader>,
    udp_tx: mpsc::Sender<UdpInboundPacket>,
    udp_rx: mpsc::Receiver<UdpInboundPacket>,
    udp_tasks: Vec<AbortHandle>,
}

impl Drop for RtspServerSession {
    fn drop(&mut self) {
        for handle in self.udp_tasks.drain(..) {
            handle.abort();
        }
    }
}

impl RtspServerSession {
    pub fn new(stream: TcpStream, hub: Arc<Hub>, auth: Option<Auth>) -> Self {
        let remote_addr = stream
            .peer_addr()
            .or_else(|_| stream.local_addr())
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)));
        let _ = stream.set_nodelay(true);
        let (read_half, write_half) = stream.into_split();
        let (udp_tx, udp_rx) = mpsc::channel(512);

        Self {
            read_half,
            write_half,
            read_buf: BytesMut::with_capacity(8192),
            hub,
            auth,
            remote_addr,
            session_id: None,
            session_type: define::ServerSessionType::Push,
            stream_key: None,
            sdp: Sdp::default(),
            tracks: HashMap::new(),
            publisher: None,
            play_stream: None,
            play_reader: None,
            udp_tx,
            udp_rx,
            udp_tasks: Vec::new(),
        }
    }

    pub async fn run(&mut self) -> Result<(), SessionError> {
        let mut unpacked: SmallVec<[UnpackedItem; 4]> = SmallVec::new();

        loop {
            let pub_cancel = self.publisher.as_ref().map(|g| Arc::clone(&g.stream));
            tokio::select! {
                biased;
                _ = async {
                    match &pub_cancel {
                        Some(s) => s.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.publisher = None;
                    return Ok(());
                }
                wire = read_wire_frame(&mut self.read_half, &mut self.read_buf) => {
                    match wire? {
                        None => {
                            self.flush_publish_tracks(&mut unpacked);
                            return Ok(());
                        }
                        Some(RtspWireFrame::Interleaved { channel, payload }) => {
                            self.on_interleaved_packet(channel, payload, &mut unpacked).await?;
                        }
                        Some(RtspWireFrame::Message(raw)) => {
                            let should_exit = self.on_rtsp_request(&raw).await?;
                            if should_exit {
                                self.flush_publish_tracks(&mut unpacked);
                                return Ok(());
                            }
                        }
                    }
                }
                Some(udp_pkt) = self.udp_rx.recv() => {
                    self.on_udp_packet(udp_pkt, &mut unpacked).await?;
                }
            }
        }
    }

    fn flush_publish_tracks(&mut self, unpacked: &mut SmallVec<[UnpackedItem; 4]>) {
        let Some(pub_guard) = &self.publisher else {
            return;
        };
        for track in self.tracks.values_mut() {
            unpacked.clear();
            track.rtp_channel.flush_unpacker(unpacked);
            push_unpacked_to_ring(unpacked.drain(..), &pub_guard.stream.ring);
        }
    }

    async fn on_interleaved_packet(
        &mut self,
        channel_id: u8,
        payload: Bytes,
        unpacked: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), SessionError> {
        let mut rtcp_reply: Option<(u8, Bytes)> = None;
        for track in self.tracks.values_mut() {
            let Some(interleaved) = track.transport.interleaved else {
                continue;
            };
            if channel_id == interleaved[0] {
                let pkt = match parse_rtp_packet(payload) {
                    Ok(p) => p,
                    Err(err) => {
                        tracing::debug!("skip malformed tcp rtp packet: {err}");
                        return Ok(());
                    }
                };
                unpacked.clear();
                track.rtp_channel.unpack_packet(&pkt, unpacked)?;
                track.rtcp_channel.on_rtp(&pkt);
                if let Some(pub_guard) = &self.publisher {
                    push_unpacked_to_ring(unpacked.drain(..), &pub_guard.stream.ring);
                }
                break;
            } else if channel_id == interleaved[1] {
                if let Some(rr) = track.rtcp_channel.on_rtcp_bytes(payload) {
                    rtcp_reply = Some((interleaved[1], rr));
                }
                break;
            }
        }

        if let Some((ch, rr)) = rtcp_reply {
            write_interleaved_packet(&mut self.write_half, ch, &rr).await?;
        }
        Ok(())
    }

    async fn on_udp_packet(
        &mut self,
        pkt_in: UdpInboundPacket,
        unpacked: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), SessionError> {
        let Some(track) = self.tracks.get_mut(&pkt_in.track_type) else {
            return Ok(());
        };
        if pkt_in.is_rtcp {
            if let Some(rr) = track.rtcp_channel.on_rtcp_bytes(pkt_in.data) {
                let target = track.udp_peer_rtcp.unwrap_or(pkt_in.peer_addr);
                if let Some(sock) = &track.udp_rtcp_sock {
                    let _ = sock.send_to(&rr, target).await;
                }
            }
        } else {
            let pkt = match parse_rtp_packet(pkt_in.data) {
                Ok(p) => p,
                Err(err) => {
                    tracing::debug!("skip malformed udp rtp packet: {err}");
                    return Ok(());
                }
            };
            unpacked.clear();
            if let Err(err) = track.rtp_channel.unpack_packet(&pkt, unpacked) {
                tracing::debug!("udp unpack error: {err}");
                return Ok(());
            }
            track.rtcp_channel.on_rtp(&pkt);
            if let Some(pub_guard) = &self.publisher {
                push_unpacked_to_ring(unpacked.drain(..), &pub_guard.stream.ring);
            }
        }
        Ok(())
    }

    /// Returns `Ok(true)` when the session should terminate cleanly (after `PLAY` or `TEARDOWN`).
    async fn on_rtsp_request(&mut self, raw: &Bytes) -> Result<bool, SessionError> {
        let req_str = std::str::from_utf8(raw)?;
        let Some(rtsp_request) = RtspRequest::unmarshal(req_str) else {
            return Err(SessionError::protocol("malformed rtsp request"));
        };

        match rtsp_request.method.as_str() {
            rtsp_method_name::OPTIONS => {
                self.handle_options(&rtsp_request).await?;
                Ok(false)
            }
            rtsp_method_name::DESCRIBE => {
                self.handle_describe(&rtsp_request).await?;
                Ok(false)
            }
            rtsp_method_name::ANNOUNCE => {
                self.handle_announce(&rtsp_request).await?;
                Ok(false)
            }
            rtsp_method_name::SETUP => {
                self.handle_setup(&rtsp_request).await?;
                Ok(false)
            }
            rtsp_method_name::RECORD => {
                self.handle_record(&rtsp_request).await?;
                Ok(false)
            }
            rtsp_method_name::PLAY => {
                self.handle_play(&rtsp_request).await?;
                Ok(true)
            }
            rtsp_method_name::TEARDOWN => {
                self.handle_teardown(&rtsp_request).await?;
                Ok(true)
            }
            rtsp_method_name::PAUSE
            | rtsp_method_name::GET_PARAMETER
            | rtsp_method_name::SET_PARAMETER
            | rtsp_method_name::REDIRECT => {
                let mut resp = Self::gen_response(StatusCode::OK, &rtsp_request);
                if let Some(sid) = &self.session_id {
                    resp.headers.insert("Session".to_string(), sid.clone());
                }
                self.send_response(&resp).await?;
                Ok(false)
            }
            _ => {
                let resp = Self::gen_response(StatusCode::METHOD_NOT_ALLOWED, &rtsp_request);
                self.send_response(&resp).await?;
                Ok(false)
            }
        }
    }

    async fn handle_options(&mut self, rtsp_request: &RtspRequest) -> Result<(), SessionError> {
        let mut response = Self::gen_response(StatusCode::OK, rtsp_request);
        response
            .headers
            .insert("Public".to_string(), rtsp_method_name::ARRAY.join(","));
        self.send_response(&response).await
    }

    async fn handle_describe(&mut self, rtsp_request: &RtspRequest) -> Result<(), SessionError> {
        let key = match StreamKey::from_path(&rtsp_request.uri.path) {
            Ok(k) => k,
            Err(_) => {
                let resp = Self::gen_response(StatusCode::BAD_REQUEST, rtsp_request);
                self.send_response(&resp).await?;
                return Ok(());
            }
        };

        let policy = LagPolicy::LiveSmooth { initial_gops: 1 };
        let Some((stream, reader)) = self
            .hub
            .subscribe_or_pull(&key, policy, Duration::from_secs(5))
            .await
        else {
            let resp = Self::gen_response(StatusCode::NOT_FOUND, rtsp_request);
            self.send_response(&resp).await?;
            return Ok(());
        };
        let current_span = tracing::Span::current();
        current_span.record("stream", tracing::field::display(&key));
        current_span.record("gen", stream.generation);

        let mut reader =
            stream.upgrade_aac_reader(reader, policy, xiu_codec::transcode::opus_to_aac_bridge);
        if reader.tracks().video.is_none()
            && stream
                .ring
                .in_frames
                .load(std::sync::atomic::Ordering::Relaxed)
                < 25
        {
            let _ = tokio::time::timeout(Duration::from_millis(1500), async {
                while reader.tracks().video.is_none() && !stream.ring.is_closed() {
                    if matches!(reader.next_batch(1).await, ReadBatch::Closed) {
                        break;
                    }
                }
            })
            .await;
            if let Some(fresh) = reader.resubscribe(policy) {
                reader = fresh;
            }
        }
        let catalog = reader.tracks();

        self.sdp = Sdp::from_track_catalog(catalog.video.as_deref(), catalog.audio.as_deref());
        self.rebuild_tracks_from_sdp();
        self.stream_key = Some(key);
        self.session_type = define::ServerSessionType::Pull;
        self.play_stream = Some(stream);
        self.play_reader = Some(reader);

        let mut response = Self::gen_response(StatusCode::OK, rtsp_request);
        let base_uri = rtsp_request.uri.marshal();
        let content_base = format!("{}/", base_uri.trim_end_matches('/'));
        let sdp_body = self.sdp.marshal();
        response
            .headers
            .insert("Content-Base".to_string(), content_base);
        response
            .headers
            .insert("Content-Type".to_string(), "application/sdp".to_string());
        response
            .headers
            .insert("Content-Length".to_string(), sdp_body.len().to_string());
        response.body = Some(sdp_body);
        self.send_response(&response).await
    }

    async fn handle_announce(&mut self, rtsp_request: &RtspRequest) -> Result<(), SessionError> {
        let key = match StreamKey::from_path(&rtsp_request.uri.path) {
            Ok(k) => k,
            Err(err) => {
                let resp = Self::gen_response(StatusCode::BAD_REQUEST, rtsp_request);
                self.send_response(&resp).await?;
                return Err(err.into());
            }
        };

        if let Some(auth) = &self.auth {
            if let Err(err) = auth.authenticate(
                &rtsp_request.uri.path,
                &rtsp_request
                    .uri
                    .query
                    .as_ref()
                    .map(|q| SecretCarrier::Query(q.to_string())),
                false,
            ) {
                let resp = Self::gen_response(StatusCode::UNAUTHORIZED, rtsp_request);
                self.send_response(&resp).await?;
                return Err(err.into());
            }
        }

        let Some(body) = &rtsp_request.body else {
            let resp = Self::gen_response(StatusCode::BAD_REQUEST, rtsp_request);
            self.send_response(&resp).await?;
            return Err(SessionError::protocol("missing sdp body in ANNOUNCE"));
        };
        let Some(sdp) = Sdp::unmarshal(body) else {
            let resp = Self::gen_response(StatusCode::BAD_REQUEST, rtsp_request);
            self.send_response(&resp).await?;
            return Err(SessionError::protocol("invalid sdp body in ANNOUNCE"));
        };

        self.sdp = sdp;
        self.rebuild_tracks_from_sdp();
        let (video_cfg, audio_cfg) = self.sdp.extract_codec_configs();
        if let (Some(vcfg), Some(vt)) = (&video_cfg, self.tracks.get_mut(&TrackType::Video)) {
            vt.rtp_channel.seed_video_config(vcfg);
        }

        let remote_str = self.remote_addr.to_string();
        let guard = match self
            .hub
            .publish(
                key.clone(),
                "rtsp",
                DEFAULT_RING_CAPACITY,
                Some(&remote_str),
            )
            .await
        {
            Ok(g) => g,
            Err(HubError::AlreadyPublished(k)) => {
                let resp = Self::gen_response(StatusCode::NOT_ACCEPTABLE, rtsp_request);
                self.send_response(&resp).await?;
                return Err(HubError::AlreadyPublished(k).into());
            }
            Err(HubError::AdmissionDenied(reason)) => {
                let resp = Self::gen_response(StatusCode::FORBIDDEN, rtsp_request);
                self.send_response(&resp).await?;
                return Err(HubError::AdmissionDenied(reason).into());
            }
        };

        if let Some(vcfg) = video_cfg {
            guard.stream.ring.set_video_config(vcfg);
        }
        if let Some(acfg) = audio_cfg {
            guard.stream.ring.set_audio_config(acfg);
        }

        let current_span = tracing::Span::current();
        current_span.record("stream", tracing::field::display(&key));
        current_span.record("gen", guard.stream.generation);
        tracing::info!("transceiver run success, identifier: RTSP - stream_name: {key}");
        self.stream_key = Some(key);
        self.session_type = define::ServerSessionType::Push;
        self.publisher = Some(guard);

        let response = Self::gen_response(StatusCode::OK, rtsp_request);
        self.send_response(&response).await
    }

    async fn handle_setup(&mut self, rtsp_request: &RtspRequest) -> Result<(), SessionError> {
        let Some(transport_hdr) = get_header_ci(&rtsp_request.headers, "Transport") else {
            let resp = Self::gen_response(StatusCode::BAD_REQUEST, rtsp_request);
            self.send_response(&resp).await?;
            return Ok(());
        };
        let Some(mut trans) = RtspTransport::unmarshal(transport_hdr) else {
            let resp = Self::gen_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, rtsp_request);
            self.send_response(&resp).await?;
            return Ok(());
        };

        let req_uri = rtsp_request.uri.marshal();
        let single_track = self.tracks.len() == 1;
        let matched_type = self
            .tracks
            .iter()
            .find(|(_, t)| t.matches_setup_uri(&req_uri, single_track))
            .map(|(k, _)| *k);

        let Some(track_type) = matched_type else {
            let resp = Self::gen_response(StatusCode::NOT_FOUND, rtsp_request);
            self.send_response(&resp).await?;
            return Ok(());
        };

        let sid = self
            .session_id
            .get_or_insert_with(|| format!("{:016x}", rand::rng().random::<u64>()))
            .clone();

        let is_publish = self.publisher.is_some()
            || trans
                .transport_mod
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("record"));

        let track = self.tracks.get_mut(&track_type).unwrap();
        match trans.protocol_type {
            ProtocolType::TCP => {
                if trans.interleaved.is_none() {
                    let base = if track_type == TrackType::Video {
                        0u8
                    } else {
                        2u8
                    };
                    trans.interleaved = Some([base, base + 1]);
                }
                track.set_transport(trans.clone());
            }
            ProtocolType::UDP => {
                let (c_rtp, c_rtcp) = trans.client_port.map(|p| (p[0], p[1])).unwrap_or((0, 0));
                let (rtp_sock, rtcp_sock, s_rtp, s_rtcp) =
                    bind_udp_pair(self.remote_addr.is_ipv6()).await?;

                if c_rtp > 0 {
                    track.udp_peer_rtp = Some(SocketAddr::new(self.remote_addr.ip(), c_rtp));
                }
                if c_rtcp > 0 {
                    track.udp_peer_rtcp = Some(SocketAddr::new(self.remote_addr.ip(), c_rtcp));
                }
                track.udp_rtp_sock = Some(Arc::clone(&rtp_sock));
                track.udp_rtcp_sock = Some(Arc::clone(&rtcp_sock));
                trans.server_port = Some([s_rtp, s_rtcp]);
                track.set_transport(trans.clone());

                if is_publish {
                    self.udp_tasks.push(spawn_udp_reader(
                        rtp_sock,
                        track_type,
                        false,
                        self.udp_tx.clone(),
                    ));
                    self.udp_tasks.push(spawn_udp_reader(
                        rtcp_sock,
                        track_type,
                        true,
                        self.udp_tx.clone(),
                    ));
                } else {
                    self.udp_tasks.push(spawn_udp_drain(rtcp_sock));
                }
            }
        }

        let mut response = Self::gen_response(StatusCode::OK, rtsp_request);
        response
            .headers
            .insert("Transport".to_string(), trans.marshal());
        response.headers.insert("Session".to_string(), sid);
        self.send_response(&response).await
    }

    async fn handle_record(&mut self, rtsp_request: &RtspRequest) -> Result<(), SessionError> {
        let mut response = Self::gen_response(StatusCode::OK, rtsp_request);
        if let Some(range_str) = get_header_ci(&rtsp_request.headers, "Range") {
            if let Some(range) = RtspRange::unmarshal(range_str) {
                let m = range.marshal();
                if !m.is_empty() {
                    response.headers.insert("Range".to_string(), m);
                }
            }
        }
        if let Some(sid) = &self.session_id {
            response.headers.insert("Session".to_string(), sid.clone());
        }
        self.send_response(&response).await
    }

    async fn handle_play(&mut self, rtsp_request: &RtspRequest) -> Result<(), SessionError> {
        if let Some(auth) = &self.auth {
            if let Err(err) = auth.authenticate(
                &rtsp_request.uri.path,
                &rtsp_request
                    .uri
                    .query
                    .as_ref()
                    .map(|q| SecretCarrier::Query(q.to_string())),
                true,
            ) {
                let resp = Self::gen_response(StatusCode::UNAUTHORIZED, rtsp_request);
                self.send_response(&resp).await?;
                return Err(err.into());
            }
        }

        let key = match &self.stream_key {
            Some(k) => k.clone(),
            None => StreamKey::from_path(&rtsp_request.uri.path)?,
        };

        let (stream, reader) = match (self.play_stream.take(), self.play_reader.take()) {
            (Some(s), Some(r)) => (s, r),
            _ => {
                let policy = LagPolicy::LiveSmooth { initial_gops: 1 };
                let Some((s, r)) = self.hub.subscribe(&key, policy) else {
                    let resp = Self::gen_response(StatusCode::NOT_FOUND, rtsp_request);
                    self.send_response(&resp).await?;
                    return Ok(());
                };
                let r = s.upgrade_aac_reader(r, policy, xiu_codec::transcode::opus_to_aac_bridge);
                (s, r)
            }
        };
        let current_span = tracing::Span::current();
        current_span.record("stream", tracing::field::display(&key));
        current_span.record("gen", stream.generation);

        let mut response = Self::gen_response(StatusCode::OK, rtsp_request);
        if let Some(sid) = &self.session_id {
            response.headers.insert("Session".to_string(), sid.clone());
        }
        self.send_response(&response).await?;

        self.session_type = define::ServerSessionType::Pull;
        let remote_str = self.remote_addr.to_string();
        self.hub.notify_play(&key, "rtsp", Some(&remote_str));
        let res = self.run_play_loop(reader).await;
        self.hub.notify_stop(&key, "rtsp", Some(&remote_str));
        res
    }

    async fn run_play_loop(&mut self, mut reader: RingReader) -> Result<(), SessionError> {
        let mut current_tracks = reader.tracks();
        let mut origin_us: Option<i64> = None;
        let mut tcp_queue = VectoredPacketQueue::new();
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        let has_udp_track = self
            .tracks
            .values()
            .any(|t| t.is_setup && t.transport.protocol_type == ProtocolType::UDP);
        let mw_window = if has_udp_track {
            Duration::ZERO
        } else {
            xiu_core::ring::default_merged_write_window()
        };

        loop {
            tokio::select! {
                batch = reader.next_batch_coalesced(32, mw_window, 32 * 1024) => {
                    match batch {
                        ReadBatch::Closed => return Ok(()),
                        ReadBatch::TracksUpdated(snap) => {
                            current_tracks = snap;
                        }
                        ReadBatch::Frames { items, .. } => {
                            for frame in items {
                                let base = *origin_us.get_or_insert_with(|| frame.dts_us.min(frame.pts_us));
                                let rel_pts_us = (frame.pts_us - base).max(0);

                                match &frame.payload {
                                    FramePayload::Video { is_keyframe, units, .. } => {
                                        if let Some(vt) = self.tracks.get_mut(&TrackType::Video) {
                                            if vt.is_setup {
                                                let clock = vt.rtp_channel.codec_info.sample_rate.max(1);
                                                let rtp_ts = Rational::rescale(
                                                    rel_pts_us,
                                                    Rational::US,
                                                    Rational { num: 1, den: clock },
                                                ) as u32;
                                                pieces.clear();
                                                vt.rtp_channel.pack_video(
                                                    units,
                                                    *is_keyframe,
                                                    current_tracks.video.as_deref(),
                                                    rtp_ts,
                                                    &mut pieces,
                                                );
                                                send_track_pieces(vt, &pieces, &mut tcp_queue).await;
                                            }
                                        }
                                    }
                                    FramePayload::Audio { data, .. } => {
                                        if let Some(at) = self.tracks.get_mut(&TrackType::Audio) {
                                            if at.is_setup {
                                                let clock = at.rtp_channel.codec_info.sample_rate.max(1);
                                                let rtp_ts = Rational::rescale(
                                                    rel_pts_us,
                                                    Rational::US,
                                                    Rational { num: 1, den: clock },
                                                ) as u32;
                                                pieces.clear();
                                                at.rtp_channel.pack_audio(data, rtp_ts, &mut pieces);
                                                send_track_pieces(at, &pieces, &mut tcp_queue).await;
                                            }
                                        }
                                    }
                                    FramePayload::MetaData { .. } => {}
                                }

                                if tcp_queue.queued_bytes() >= MAX_MERGED_WRITE_BYTES {
                                    tcp_queue
                                        .flush_vectored(&mut self.write_half, RTSP_IO_TIMEOUT)
                                        .await?;
                                }
                            }

                            if !tcp_queue.is_empty() {
                                tcp_queue
                                    .flush_vectored(&mut self.write_half, RTSP_IO_TIMEOUT)
                                    .await?;
                            }
                        }
                    }
                }
                wire = read_wire_frame(&mut self.read_half, &mut self.read_buf) => {
                    match wire {
                        Ok(None) | Err(_) => return Ok(()),
                        Ok(Some(RtspWireFrame::Interleaved { .. })) => {}
                        Ok(Some(RtspWireFrame::Message(raw))) => {
                            let Ok(req_str) = std::str::from_utf8(&raw) else {
                                return Ok(());
                            };
                            if let Some(req) = RtspRequest::unmarshal(req_str) {
                                match req.method.as_str() {
                                    rtsp_method_name::TEARDOWN => {
                                        let _ = self.handle_teardown(&req).await;
                                        return Ok(());
                                    }
                                    rtsp_method_name::OPTIONS => {
                                        let _ = self.handle_options(&req).await;
                                    }
                                    _ => {
                                        let mut resp = Self::gen_response(StatusCode::OK, &req);
                                        if let Some(sid) = &self.session_id {
                                            resp.headers.insert("Session".to_string(), sid.clone());
                                        }
                                        let _ = self.send_response(&resp).await;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    async fn handle_teardown(&mut self, rtsp_request: &RtspRequest) -> Result<(), SessionError> {
        let mut response = Self::gen_response(StatusCode::OK, rtsp_request);
        if let Some(sid) = &self.session_id {
            response.headers.insert("Session".to_string(), sid.clone());
        }
        let _ = self.send_response(&response).await;
        self.publisher = None;
        Ok(())
    }

    fn rebuild_tracks_from_sdp(&mut self) {
        self.tracks.clear();
        for media in &self.sdp.medias {
            if let Some((t_type, track)) = RtspTrack::from_sdp_media(media) {
                self.tracks.insert(t_type, track);
            }
        }
    }

    fn gen_response(status_code: StatusCode, rtsp_request: &RtspRequest) -> RtspResponse {
        let reason_phrase = status_code.canonical_reason().unwrap_or("").to_string();
        let mut response = RtspResponse {
            version: "RTSP/1.0".to_string(),
            status_code: status_code.as_u16(),
            reason_phrase,
            ..Default::default()
        };
        if let Some(cseq) = get_header_ci(&rtsp_request.headers, "CSeq") {
            response
                .headers
                .insert("CSeq".to_string(), cseq.to_string());
        }
        response
    }

    async fn send_response(&mut self, response: &RtspResponse) -> Result<(), SessionError> {
        write_rtsp_text(&mut self.write_half, &response.marshal()).await
    }
}

pub(crate) async fn send_track_pieces(
    track: &mut RtspTrack,
    pieces: &[RtpPiece],
    tcp_queue: &mut VectoredPacketQueue,
) {
    match track.transport.protocol_type {
        ProtocolType::TCP => {
            let ch = track.transport.interleaved.map(|i| i[0]).unwrap_or(0);
            for piece in pieces {
                piece.enqueue_tcp_interleaved(ch, tcp_queue);
            }
        }
        ProtocolType::UDP => {
            if let (Some(sock), Some(peer)) = (&track.udp_rtp_sock, track.udp_peer_rtp) {
                for piece in pieces {
                    piece.write_udp_datagram(&mut track.udp_scratch);
                    let _ = sock.send_to(&track.udp_scratch, peer).await;
                }
            }
        }
    }
}

pub(crate) fn spawn_udp_reader(
    sock: Arc<UdpSocket>,
    track_type: TrackType,
    is_rtcp: bool,
    tx: mpsc::Sender<UdpInboundPacket>,
) -> AbortHandle {
    tokio::spawn(
        async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, peer_addr)) = sock.recv_from(&mut buf).await {
                if n == 0 {
                    continue;
                }
                let pkt = UdpInboundPacket {
                    track_type,
                    is_rtcp,
                    data: Bytes::copy_from_slice(&buf[..n]),
                    peer_addr,
                };
                if tx.send(pkt).await.is_err() {
                    break;
                }
            }
        }
        .instrument(tracing::Span::current()),
    )
    .abort_handle()
}

pub(crate) fn spawn_udp_drain(sock: Arc<UdpSocket>) -> AbortHandle {
    tokio::spawn(
        async move {
            let mut buf = [0u8; 2048];
            while sock.recv_from(&mut buf).await.is_ok() {}
        }
        .instrument(tracing::Span::current()),
    )
    .abort_handle()
}
