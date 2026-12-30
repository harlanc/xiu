use super::define::{rtsp_method_name, ClientSessionType, USER_AGENT};
use super::errors::{SessionError, SessionErrorValue};
use super::server_session::{send_track_pieces, spawn_udp_drain, spawn_udp_reader};
use super::{
    get_header_ci, read_wire_frame, write_interleaved_packet, write_rtsp_text, RtspWireFrame,
    UdpInboundPacket, RTSP_IO_TIMEOUT,
};
use crate::global_trait::{Marshal, Unmarshal};
use crate::rtsp_track::{bind_udp_pair, RtspTrack, TrackType};
use crate::rtsp_transport::{CastType, ProtocolType, RtspTransport};
use crate::sdp::Sdp;
use bytes::{Bytes, BytesMut};
use commonlib::http::{
    HttpRequest as RtspRequest, HttpResponse as RtspResponse, Marshal as RtspMarshal,
    Unmarshal as RtspUnmarshal, Uri,
};
use smallvec::SmallVec;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use tokio::task::AbortHandle;
use xiu_core::hub::{Hub, PublisherGuard};
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{FramePayload, Rational, StreamKey};
use xiu_core::ring::{LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};
use xrtp::{parse_rtp_packet, push_unpacked_to_ring, RtpPiece, UnpackedItem};

pub struct RtspClientSession {
    address: String,
    stream_name: String,
    remote_addr: SocketAddr,
    read_half: OwnedReadHalf,
    write_half: OwnedWriteHalf,
    read_buf: BytesMut,
    protocol_type: ProtocolType,
    tracks: HashMap<TrackType, RtspTrack>,
    sdp: Sdp,
    pub session_id: Option<String>,
    pub client_type: ClientSessionType,
    cseq: u16,
    hub: Arc<Hub>,
    publisher: Option<PublisherGuard>,
    pub is_running: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    udp_tx: mpsc::Sender<UdpInboundPacket>,
    udp_rx: mpsc::Receiver<UdpInboundPacket>,
    udp_tasks: Vec<AbortHandle>,
}

impl Drop for RtspClientSession {
    fn drop(&mut self) {
        for handle in self.udp_tasks.drain(..) {
            handle.abort();
        }
    }
}

impl RtspClientSession {
    pub async fn new(
        address: String,
        stream_name: String,
        protocol_type: ProtocolType,
        hub: Arc<Hub>,
        client_type: ClientSessionType,
    ) -> Result<Self, SessionError> {
        Self::with_shutdown(
            address,
            stream_name,
            protocol_type,
            hub,
            client_type,
            Arc::new(AtomicBool::new(true)),
            Arc::new(Notify::new()),
        )
        .await
    }

    pub async fn with_shutdown(
        address: String,
        stream_name: String,
        protocol_type: ProtocolType,
        hub: Arc<Hub>,
        client_type: ClientSessionType,
        is_running: Arc<AtomicBool>,
        stop_notify: Arc<Notify>,
    ) -> Result<Self, SessionError> {
        let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&address))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "rtsp connect timeout")
            })??;
        let remote_addr = stream
            .peer_addr()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)));
        let _ = stream.set_nodelay(true);
        let (read_half, write_half) = stream.into_split();
        let (udp_tx, udp_rx) = mpsc::channel(512);

        Ok(Self {
            address,
            stream_name: stream_name.trim_matches('/').to_string(),
            remote_addr,
            read_half,
            write_half,
            read_buf: BytesMut::with_capacity(8192),
            protocol_type,
            tracks: HashMap::new(),
            sdp: Sdp::default(),
            session_id: None,
            client_type,
            cseq: 1,
            hub,
            publisher: None,
            is_running,
            stop_notify,
            udp_tx,
            udp_rx,
            udp_tasks: Vec::new(),
        })
    }

    pub async fn run(&mut self) -> Result<(), SessionError> {
        self.send_options().await?;

        match self.client_type {
            ClientSessionType::Pull => {
                self.send_describe().await?;
                self.send_setup(false).await?;
                self.send_play().await?;
                self.run_pull_loop().await
            }
            ClientSessionType::Push => {
                let key = StreamKey::from_path(&self.stream_name)?;
                let (stream, mut reader) = self
                    .hub
                    .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
                    .ok_or_else(|| SessionError::protocol("source stream not found in Hub"))?;
                tracing::Span::current().record("gen", stream.generation);

                let mut catalog = stream.ring.tracks.load_full();
                if catalog.video.is_none() && catalog.audio.is_none() {
                    if let Ok(ReadBatch::TracksUpdated(updated)) =
                        tokio::time::timeout(Duration::from_millis(1500), reader.next_batch(1))
                            .await
                    {
                        catalog = updated;
                    } else {
                        catalog = stream.ring.tracks.load_full();
                    }
                }
                self.sdp =
                    Sdp::from_track_catalog(catalog.video.as_deref(), catalog.audio.as_deref());
                self.rebuild_tracks_from_sdp();

                self.send_announce().await?;
                self.send_setup(true).await?;
                self.send_record().await?;
                self.run_push_loop(stream, reader).await
            }
        }
    }

    async fn run_pull_loop(&mut self) -> Result<(), SessionError> {
        let mut unpacked: SmallVec<[UnpackedItem; 4]> = SmallVec::new();

        while self.is_running.load(Ordering::Acquire) {
            let pub_cancel = self.publisher.as_ref().map(|g| Arc::clone(&g.stream));
            tokio::select! {
                biased;
                _ = self.stop_notify.notified() => {
                    break;
                }
                _ = async {
                    match &pub_cancel {
                        Some(s) => s.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.publisher = None;
                    return Err(SessionError::protocol("pulled stream kicked"));
                }
                wire = read_wire_frame(&mut self.read_half, &mut self.read_buf) => {
                    match wire? {
                        None => {
                            return Err(SessionError::protocol("upstream rtsp server closed connection"));
                        }
                        Some(RtspWireFrame::Interleaved { channel, payload }) => {
                            self.on_interleaved_packet(channel, payload, &mut unpacked).await?;
                        }
                        Some(RtspWireFrame::Message(_)) => {}
                    }
                }
                Some(udp_pkt) = self.udp_rx.recv() => {
                    self.on_udp_packet(udp_pkt, &mut unpacked).await?;
                }
            }
        }

        let _ = self.send_teardown().await;
        self.publisher = None;
        Ok(())
    }

    async fn run_push_loop(
        &mut self,
        stream: Arc<xiu_core::hub::Stream>,
        mut reader: xiu_core::ring::RingReader,
    ) -> Result<(), SessionError> {
        let mut current_tracks = stream.ring.tracks.load_full();
        let mut origin_us: Option<i64> = None;
        let mut tcp_queue = VectoredPacketQueue::new();
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();

        while self.is_running.load(Ordering::Acquire) {
            tokio::select! {
                _ = self.stop_notify.notified() => {
                    break;
                }
                batch = reader.next_batch(32) => {
                    match batch {
                        ReadBatch::Closed => break,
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
                    if matches!(wire, Ok(None) | Err(_)) {
                        break;
                    }
                }
            }
        }

        let _ = self.send_teardown().await;
        Ok(())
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
                let Ok(pkt) = parse_rtp_packet(payload) else {
                    return Ok(());
                };
                unpacked.clear();
                if let Err(err) = track.rtp_channel.unpack_packet(&pkt, unpacked) {
                    tracing::debug!("tcp unpack error: {err}");
                    return Ok(());
                }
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
        } else if let Ok(pkt) = parse_rtp_packet(pkt_in.data) {
            unpacked.clear();
            if track.rtp_channel.unpack_packet(&pkt, unpacked).is_ok() {
                track.rtcp_channel.on_rtp(&pkt);
                if let Some(pub_guard) = &self.publisher {
                    push_unpacked_to_ring(unpacked.drain(..), &pub_guard.stream.ring);
                }
            }
        }
        Ok(())
    }

    async fn send_options(&mut self) -> Result<(), SessionError> {
        let uri_path = format!("rtsp://{}/{}", self.address, self.stream_name);
        let request = self.gen_request(rtsp_method_name::OPTIONS, uri_path);
        self.send_request(&request).await?;
        let _ = self.receive_response().await?;
        Ok(())
    }

    async fn send_announce(&mut self) -> Result<(), SessionError> {
        let uri_path = format!("rtsp://{}/{}", self.address, self.stream_name);
        let sdp_body = self.sdp.marshal();
        let mut request = self.gen_request(rtsp_method_name::ANNOUNCE, uri_path);
        request
            .headers
            .insert("Content-Type".to_string(), "application/sdp".to_string());
        request
            .headers
            .insert("Content-Length".to_string(), sdp_body.len().to_string());
        request.body = Some(sdp_body);
        self.send_request(&request).await?;
        let _ = self.receive_response().await?;
        Ok(())
    }

    async fn send_describe(&mut self) -> Result<(), SessionError> {
        let uri_path = format!("rtsp://{}/{}", self.address, self.stream_name);
        let mut request = self.gen_request(rtsp_method_name::DESCRIBE, uri_path);
        request
            .headers
            .insert("Accept".to_string(), "application/sdp".to_string());
        self.send_request(&request).await?;
        let resp = self.receive_response().await?;

        let body = resp
            .body
            .as_deref()
            .ok_or_else(|| SessionError::protocol("missing sdp in DESCRIBE response"))?;
        let sdp = Sdp::unmarshal(body)
            .ok_or_else(|| SessionError::protocol("invalid sdp in DESCRIBE response"))?;

        self.sdp = sdp;
        self.rebuild_tracks_from_sdp();
        let (video_cfg, audio_cfg) = self.sdp.extract_codec_configs();
        if let (Some(vcfg), Some(vt)) = (&video_cfg, self.tracks.get_mut(&TrackType::Video)) {
            vt.rtp_channel.seed_video_config(vcfg);
        }

        let key = StreamKey::from_path(&self.stream_name)?;
        let guard = self
            .hub
            .publish(
                key.clone(),
                "rtsp",
                DEFAULT_RING_CAPACITY,
                Some(&self.address),
            )
            .await?;

        if let Some(vcfg) = video_cfg {
            guard.stream.ring.set_video_config(vcfg);
        }
        if let Some(acfg) = audio_cfg {
            guard.stream.ring.set_audio_config(acfg);
        }

        tracing::Span::current().record("gen", guard.stream.generation);
        tracing::info!("transceiver run success, identifier: RTSP - stream_name: {key}");
        self.publisher = Some(guard);
        Ok(())
    }

    async fn send_setup(&mut self, is_push: bool) -> Result<(), SessionError> {
        let sdp_medias = self.sdp.medias.clone();

        for (idx, media) in sdp_medias.iter().enumerate() {
            let track_type = match media.media_type.as_str() {
                "video" => TrackType::Video,
                "audio" => TrackType::Audio,
                _ => continue,
            };
            if !self.tracks.contains_key(&track_type) {
                continue;
            }

            let media_control = media
                .attributes
                .get("control")
                .map(|s| s.trim())
                .unwrap_or("");

            let uri_path =
                if media_control.starts_with("rtsp://") || media_control.starts_with("rtsps://") {
                    media_control.to_string()
                } else if media_control.is_empty() || media_control == "*" {
                    format!("rtsp://{}/{}", self.address, self.stream_name)
                } else {
                    format!(
                        "rtsp://{}/{}/{}",
                        self.address,
                        self.stream_name,
                        media_control.trim_start_matches('/')
                    )
                };

            let mut request = self.gen_request(rtsp_method_name::SETUP, uri_path);
            let mut local_transport = RtspTransport {
                protocol_type: self.protocol_type.clone(),
                cast_type: CastType::Unicast,
                transport_mod: is_push.then(|| "record".to_string()),
                ..Default::default()
            };

            match self.protocol_type {
                ProtocolType::TCP => {
                    let ch = (idx * 2) as u8;
                    local_transport.interleaved = Some([ch, ch + 1]);
                    request
                        .headers
                        .insert("Transport".to_string(), local_transport.marshal());
                }
                ProtocolType::UDP => {
                    let (rtp_sock, rtcp_sock, c_rtp, c_rtcp) =
                        bind_udp_pair(self.remote_addr.is_ipv6()).await?;
                    local_transport.client_port = Some([c_rtp, c_rtcp]);
                    request
                        .headers
                        .insert("Transport".to_string(), local_transport.marshal());

                    if let Some(track) = self.tracks.get_mut(&track_type) {
                        track.udp_rtp_sock = Some(Arc::clone(&rtp_sock));
                        track.udp_rtcp_sock = Some(Arc::clone(&rtcp_sock));
                        if is_push {
                            self.udp_tasks.push(spawn_udp_drain(rtcp_sock));
                        } else {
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
                        }
                    }
                }
            }

            self.send_request(&request).await?;
            let resp = self.receive_response().await?;

            if self.session_id.is_none() {
                if let Some(sid_hdr) = get_header_ci(&resp.headers, "Session") {
                    let clean_sid = sid_hdr.split(';').next().unwrap_or(sid_hdr).trim();
                    if !clean_sid.is_empty() {
                        self.session_id = Some(clean_sid.to_string());
                    }
                }
            }

            if let Some(resp_trans_str) = get_header_ci(&resp.headers, "Transport") {
                if let Some(server_trans) = RtspTransport::unmarshal(resp_trans_str) {
                    if server_trans.interleaved.is_some() {
                        local_transport.interleaved = server_trans.interleaved;
                    }
                    if let Some(sp) = server_trans.server_port {
                        local_transport.server_port = Some(sp);
                        if let Some(track) = self.tracks.get_mut(&track_type) {
                            if sp[0] > 0 {
                                track.udp_peer_rtp =
                                    Some(SocketAddr::new(self.remote_addr.ip(), sp[0]));
                            }
                            if sp[1] > 0 {
                                track.udp_peer_rtcp =
                                    Some(SocketAddr::new(self.remote_addr.ip(), sp[1]));
                            }
                        }
                    }
                }
            }

            if let Some(track) = self.tracks.get_mut(&track_type) {
                track.set_transport(local_transport);
            }
        }
        Ok(())
    }

    async fn send_play(&mut self) -> Result<(), SessionError> {
        let uri_path = format!("rtsp://{}/{}", self.address, self.stream_name);
        let mut request = self.gen_request(rtsp_method_name::PLAY, uri_path);
        request
            .headers
            .insert("Range".to_string(), "npt=0.000-".to_string());
        self.send_request(&request).await?;
        let _ = self.receive_response().await?;
        Ok(())
    }

    async fn send_record(&mut self) -> Result<(), SessionError> {
        let uri_path = format!("rtsp://{}/{}", self.address, self.stream_name);
        let mut request = self.gen_request(rtsp_method_name::RECORD, uri_path);
        request
            .headers
            .insert("Range".to_string(), "npt=0.000-".to_string());
        self.send_request(&request).await?;
        let _ = self.receive_response().await?;
        Ok(())
    }

    async fn send_teardown(&mut self) -> Result<(), SessionError> {
        let uri_path = format!("rtsp://{}/{}", self.address, self.stream_name);
        let request = self.gen_request(rtsp_method_name::TEARDOWN, uri_path);
        write_rtsp_text(&mut self.write_half, &request.marshal()).await
    }

    fn gen_request(&mut self, method_name: &str, uri_path: String) -> RtspRequest {
        let uri = Uri::unmarshal(&uri_path).unwrap_or_default();
        let mut request = RtspRequest {
            method: method_name.to_string(),
            uri,
            version: "RTSP/1.0".to_string(),
            ..Default::default()
        };
        request
            .headers
            .insert("CSeq".to_string(), self.cseq.to_string());
        self.cseq = self.cseq.wrapping_add(1);
        request
            .headers
            .insert("User-Agent".to_string(), USER_AGENT.to_string());
        if let Some(sid) = &self.session_id {
            request.headers.insert("Session".to_string(), sid.clone());
        }
        request
    }

    async fn send_request(&mut self, request: &RtspRequest) -> Result<(), SessionError> {
        write_rtsp_text(&mut self.write_half, &request.marshal()).await
    }

    async fn receive_response(&mut self) -> Result<RtspResponse, SessionError> {
        let fut = async {
            loop {
                match read_wire_frame(&mut self.read_half, &mut self.read_buf).await? {
                    None => {
                        return Err(SessionError::protocol(
                            "eof while waiting for rtsp response",
                        ));
                    }
                    Some(RtspWireFrame::Interleaved { .. }) => continue,
                    Some(RtspWireFrame::Message(raw)) => {
                        let resp_str = std::str::from_utf8(&raw)?;
                        let resp = RtspResponse::unmarshal(resp_str)
                            .ok_or_else(|| SessionError::protocol("malformed rtsp response"))?;
                        if resp.status_code != http::StatusCode::OK.as_u16() {
                            return Err(SessionError {
                                value: SessionErrorValue::RtspResponseStatusError,
                            });
                        }
                        return Ok(resp);
                    }
                }
            }
        };

        tokio::time::timeout(RTSP_IO_TIMEOUT, fut)
            .await
            .map_err(|_| {
                SessionError::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "rtsp response timeout",
                ))
            })?
    }

    fn rebuild_tracks_from_sdp(&mut self) {
        self.tracks.clear();
        for media in &self.sdp.medias {
            if let Some((t_type, track)) = RtspTrack::from_sdp_media(media) {
                self.tracks.insert(t_type, track);
            }
        }
    }
}
