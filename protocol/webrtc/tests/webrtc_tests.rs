use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use audiopus::coder::{Decoder as OpusDecoder, Encoder as OpusEncoder};
use audiopus::packet::Packet as OpusPacket;
use audiopus::{Application, Channels, MutSignals, SampleRate};
use bytes::{Bytes, BytesMut};
use fdk_aac::enc::{
    AudioObjectType, BitRate as AacBitRate, ChannelMode, Encoder as AacEncoder, EncoderParams,
    Transport as AacEncTransport,
};
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::Registry;
use rtc::media_stream::{MediaStreamTrack, MediaStreamTrackId};
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{
    MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS,
};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtc::rtp_transceiver::{
    RTCRtpReceiverId, RTCRtpSenderId, RTCRtpTransceiverDirection, RTCRtpTransceiverInit,
};
use rtc::sansio::Protocol;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::stun::attributes::ATTR_USERNAME;
use rtc::stun::integrity::MessageIntegrity;
use rtc::stun::message::{Message as StunMessage, BINDING_REQUEST};
use rtc::stun::textattrs::TextAttribute;
use smallvec::SmallVec;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};

use xiu_codec::aac::aac_lc_audio_specific_config;
use xiu_codec::av1::{write_uleb128, OBU_FRAME, OBU_SEQUENCE_HEADER};
use xiu_codec::transcode::opus_to_aac_bridge;
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{GopRingBuffer, LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};
use xrtp::{
    Av1RtpDepacketizer, Av1RtpPacker, H264RtpDepacketizer, H264RtpPacker, RawAudioRtpPacker,
    RtpPacket, RtpPiece, WEBRTC_RTP_MAX_PAYLOAD,
};
use xwebrtc::session::{handle_http_connection, SessionRegistry};
use xwebrtc::{
    ecdsa_dtls_cipher_suites, extract_ice_credentials, inject_host_candidates, SharedWebRtcContext,
    MIME_TYPE_AV1,
};

const SAMPLE_SPS: &[u8] = &[
    0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00,
    0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
];
const SAMPLE_PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

struct TestServerHandle {
    http_addr: SocketAddr,
    udp_port: u16,
    ctx: Arc<SharedWebRtcContext>,
}

async fn spawn_test_webrtc_server_on(hub: Arc<Hub>, udp_bind_ip: IpAddr) -> TestServerHandle {
    let (listener, udp_socket) = loop {
        let udp = UdpSocket::bind(SocketAddr::new(udp_bind_ip, 0))
            .await
            .unwrap();
        let port = udp.local_addr().unwrap().port();
        if let Ok(tcp) =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).await
        {
            break (tcp, udp);
        }
    };
    let http_addr = listener.local_addr().unwrap();
    let udp_port = udp_socket.local_addr().unwrap().port();
    let ctx = SharedWebRtcContext::new(Arc::new(udp_socket), Vec::new()).unwrap();
    let ctx_ret = Arc::clone(&ctx);
    let sessions: SessionRegistry = Arc::new(parking_lot::Mutex::new(HashMap::new()));

    tokio::spawn(async move {
        while let Ok((stream, remote)) = listener.accept().await {
            let h = Arc::clone(&hub);
            let c = Arc::clone(&ctx);
            let s = Arc::clone(&sessions);
            tokio::spawn(async move {
                let _ = handle_http_connection(stream, remote, h, c, s, None).await;
            });
        }
    });

    TestServerHandle {
        http_addr,
        udp_port,
        ctx: ctx_ret,
    }
}

async fn spawn_test_webrtc_server(hub: Arc<Hub>) -> SocketAddr {
    spawn_test_webrtc_server_on(hub, IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await
        .http_addr
}

async fn http_post_sdp(addr: SocketAddr, path_and_query: &str, sdp: &str) -> (u16, String, String) {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST {path_and_query} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sdp}",
        sdp.len()
    );
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (hdrs, body) = text.split_once("\r\n\r\n").unwrap();
    let mut lines = hdrs.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut location = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("location") {
                location = v.trim().to_owned();
            }
        }
    }
    (status, location, body.to_owned())
}

async fn http_delete(addr: SocketAddr, location: &str) -> u16 {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "DELETE {location} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    text.lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

fn build_test_client_pc(av1_only: bool) -> RTCPeerConnection {
    let mut m = MediaEngine::default();
    if av1_only {
        m.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                    rtcp_feedback: Vec::new(),
                },
                payload_type: 111,
            },
            RtpCodecKind::Audio,
        )
        .unwrap();
        m.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_AV1.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: "level-idx=8;profile=0;tier=0".to_owned(),
                    rtcp_feedback: Vec::new(),
                },
                payload_type: 45,
            },
            RtpCodecKind::Video,
        )
        .unwrap();
    } else {
        m.register_default_codecs().unwrap();
    }
    let reg = register_default_interceptors(Registry::new(), &mut m).unwrap();
    let setting = SettingEngineBuilder::new()
        .with_include_loopback_candidate(true)
        .with_dtls_cipher_suites(ecdsa_dtls_cipher_suites())
        .with_multicast_dns_mode(MulticastDnsMode::Disabled)
        .build();
    RTCPeerConnectionBuilder::new()
        .with_media_engine(m)
        .with_setting_engine(setting)
        .with_interceptor_registry(reg)
        .build(Instant::now())
        .unwrap()
}

fn negotiated_sender_pt_ssrc(
    pc: &mut RTCPeerConnection,
    sender_id: RTCRtpSenderId,
    mime: &str,
) -> (u8, u32) {
    let mut sender = pc.rtp_sender(sender_id).unwrap();
    let ssrc = sender.track().ssrcs().next().unwrap();
    let pt = sender
        .get_parameters()
        .rtp_parameters
        .codecs
        .iter()
        .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(mime))
        .map(|c| c.payload_type)
        .unwrap();
    (pt, ssrc)
}

async fn flush_client_pc(pc: &mut RTCPeerConnection, socket: &UdpSocket) {
    while let Some(msg) = pc.poll_write() {
        let _ = socket.send_to(&msg.message, msg.transport.peer_addr).await;
    }
}

enum ClientPubCmd {
    Video(Vec<RtpPacket>),
    Audio(RtpPacket),
    Close,
}

struct TestWhipClient {
    location: String,
    answer_sdp: String,
    v_pt: u8,
    v_ssrc: u32,
    a_pt: u8,
    a_ssrc: u32,
    tx: mpsc::Sender<ClientPubCmd>,
}

impl TestWhipClient {
    async fn connect(server_addr: SocketAddr, path: &str, av1_only: bool) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local_addr = socket.local_addr().unwrap();
        let mut pc = build_test_client_pc(av1_only);

        let video_mime = if av1_only {
            MIME_TYPE_AV1
        } else {
            MIME_TYPE_H264
        };
        let vt = MediaStreamTrack::new(
            "test-whip".to_owned(),
            "video".to_owned(),
            "video".to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(rand::random::<u32>().max(1)),
                    ..Default::default()
                },
                codec: RTCRtpCodec {
                    mime_type: video_mime.to_owned(),
                    clock_rate: 90_000,
                    ..Default::default()
                },
                ..Default::default()
            }],
        );
        let at = MediaStreamTrack::new(
            "test-whip".to_owned(),
            "audio".to_owned(),
            "audio".to_owned(),
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(rand::random::<u32>().max(1)),
                    ..Default::default()
                },
                codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                    ..Default::default()
                },
                ..Default::default()
            }],
        );

        let v_sid = pc.add_track(vt).unwrap();
        let a_sid = pc.add_track(at).unwrap();
        inject_host_candidates(&mut pc, &[local_addr]).unwrap();

        let offer = pc.create_offer(None).unwrap();
        pc.set_local_description(Instant::now(), offer).unwrap();
        pc.add_local_candidate(RTCIceCandidateInit::default())
            .unwrap();
        let offer_sdp = pc.local_description().unwrap().sdp;

        let (status, location, answer_sdp) = http_post_sdp(server_addr, path, &offer_sdp).await;
        assert_eq!(status, 201, "WHIP POST failed ({status}): {answer_sdp}");

        pc.set_remote_description(
            Instant::now(),
            RTCSessionDescription::answer(answer_sdp.clone()).unwrap(),
        )
        .unwrap();

        let (v_pt, v_ssrc) = negotiated_sender_pt_ssrc(&mut pc, v_sid, video_mime);
        let (a_pt, a_ssrc) = negotiated_sender_pt_ssrc(&mut pc, a_sid, MIME_TYPE_OPUS);

        let (conn_tx, conn_rx) = oneshot::channel();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ClientPubCmd>(128);

        tokio::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            let mut slab = BytesMut::with_capacity(16 * 1024);
            loop {
                flush_client_pc(&mut pc, &socket).await;
                while let Some(ev) = pc.poll_event() {
                    if let RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) = ev {
                        match state {
                            RTCPeerConnectionState::Connected => {
                                if let Some(tx) = conn_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                                return;
                            }
                            _ => {}
                        }
                    }
                }
                while pc.poll_read().is_some() {}

                let now = Instant::now();
                let next_to = pc.poll_timeout().unwrap_or(now + Duration::from_secs(60));
                if next_to <= now {
                    if pc.handle_timeout(now).is_err() {
                        break;
                    }
                    continue;
                }
                if slab.capacity() - slab.len() < 2048 {
                    slab.reserve(16 * 1024);
                }

                tokio::select! {
                    biased;
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(ClientPubCmd::Video(pkts)) => {
                                let send_now = Instant::now();
                                if let Some(mut sender) = pc.rtp_sender(v_sid) {
                                    for p in pkts {
                                        if sender.write_rtp(send_now, p).is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                            Some(ClientPubCmd::Audio(pkt)) => {
                                if let Some(mut sender) = pc.rtp_sender(a_sid) {
                                    if sender.write_rtp(Instant::now(), pkt).is_err() {
                                        return;
                                    }
                                }
                            }
                            Some(ClientPubCmd::Close) | None => break,
                        }
                    }
                    res = socket.recv_buf_from(&mut slab) => {
                        let Ok((n, peer_addr)) = res else {
                            break;
                        };
                        let pkt = slab.split_to(n);
                        let _ = pc.handle_read(TaggedBytesMut {
                            now: Instant::now(),
                            transport: TransportContext {
                                local_addr,
                                peer_addr,
                                ecn: None,
                                transport_protocol: TransportProtocol::UDP,
                            },
                            message: pkt,
                        });
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_to)) => {
                        if pc.handle_timeout(Instant::now()).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = pc.close();
            flush_client_pc(&mut pc, &socket).await;
        });

        tokio::time::timeout(Duration::from_secs(5), conn_rx)
            .await
            .expect("WHIP client DTLS handshake timed out")
            .unwrap();

        Self {
            location,
            answer_sdp,
            v_pt,
            v_ssrc,
            a_pt,
            a_ssrc,
            tx: cmd_tx,
        }
    }

    async fn close(self) {
        let _ = self.tx.send(ClientPubCmd::Close).await;
    }
}

struct TestWhepSubscriber {
    location: String,
    answer_sdp: String,
    video_pkts: Arc<AtomicUsize>,
    audio_pkts: Arc<AtomicUsize>,
    decoded_opus_pkts: Arc<AtomicUsize>,
    max_pcm_peak: Arc<AtomicUsize>,
    rx_ring: Arc<GopRingBuffer>,
    stop_tx: oneshot::Sender<()>,
}

impl TestWhepSubscriber {
    async fn connect(server_addr: SocketAddr, path: &str, av1_only: bool) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local_addr = socket.local_addr().unwrap();
        let mut pc = build_test_client_pc(av1_only);

        for kind in [RtpCodecKind::Video, RtpCodecKind::Audio] {
            pc.add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    streams: Vec::new(),
                    send_encodings: Vec::new(),
                }),
            )
            .unwrap();
        }
        inject_host_candidates(&mut pc, &[local_addr]).unwrap();

        let offer = pc.create_offer(None).unwrap();
        pc.set_local_description(Instant::now(), offer).unwrap();
        pc.add_local_candidate(RTCIceCandidateInit::default())
            .unwrap();
        let offer_sdp = pc.local_description().unwrap().sdp;

        let (status, location, answer_sdp) = http_post_sdp(server_addr, path, &offer_sdp).await;
        assert_eq!(status, 201, "WHEP POST failed ({status}): {answer_sdp}");

        pc.set_remote_description(
            Instant::now(),
            RTCSessionDescription::answer(answer_sdp.clone()).unwrap(),
        )
        .unwrap();

        let video_pkts = Arc::new(AtomicUsize::new(0));
        let audio_pkts = Arc::new(AtomicUsize::new(0));
        let decoded_opus_pkts = Arc::new(AtomicUsize::new(0));
        let max_pcm_peak = Arc::new(AtomicUsize::new(0));
        let rx_ring = GopRingBuffer::new(32);
        let (stop_tx, mut stop_rx) = oneshot::channel();

        let vp = Arc::clone(&video_pkts);
        let ap = Arc::clone(&audio_pkts);
        let dop = Arc::clone(&decoded_opus_pkts);
        let peak = Arc::clone(&max_pcm_peak);
        let ring_bg = Arc::clone(&rx_ring);

        tokio::spawn(async move {
            enum VideoDepkt {
                H264(H264RtpDepacketizer),
                Av1(Av1RtpDepacketizer),
            }
            let mut track_receivers: HashMap<MediaStreamTrackId, RTCRtpReceiverId> = HashMap::new();
            let mut video_depkts: HashMap<MediaStreamTrackId, VideoDepkt> = HashMap::new();
            let mut opus_dec = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
            let mut pcm_out = vec![0i16; 5760 * 2];
            let mut slab = BytesMut::with_capacity(32 * 1024);

            loop {
                flush_client_pc(&mut pc, &socket).await;
                while let Some(ev) = pc.poll_event() {
                    match ev {
                        RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                            track_receivers.insert(init.track_id, init.receiver_id);
                        }
                        RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed,
                        ) => return,
                        _ => {}
                    }
                }
                while let Some(TaggedRTCMessage { message, .. }) = pc.poll_read() {
                    if let RTCMessage::RtpPacket(track_id, pkt) = message {
                        let Some(&recv_id) = track_receivers.get(&track_id) else {
                            continue;
                        };
                        let mime = pc
                            .rtp_receiver(recv_id)
                            .and_then(|r| {
                                let tr = r.track();
                                tr.codec(pkt.header.ssrc)
                                    .or_else(|| tr.ssrcs().next().and_then(|s| tr.codec(s)))
                                    .map(|c| c.mime_type.to_ascii_lowercase())
                            })
                            .unwrap_or_default();

                        if mime.starts_with("video/") {
                            vp.fetch_add(1, Ordering::Relaxed);
                            let d = video_depkts.entry(track_id).or_insert_with(|| {
                                if mime == "video/av1" {
                                    VideoDepkt::Av1(Av1RtpDepacketizer::new(90_000))
                                } else {
                                    VideoDepkt::H264(H264RtpDepacketizer::new(90_000))
                                }
                            });
                            match d {
                                VideoDepkt::H264(h) => h.push_rtp(&pkt, &ring_bg),
                                VideoDepkt::Av1(a) => a.push_rtp(&pkt, &ring_bg),
                            }
                        } else if mime == "audio/opus" {
                            ap.fetch_add(1, Ordering::Relaxed);
                            if let Ok(opkt) = OpusPacket::try_from(pkt.payload.as_ref()) {
                                let sig = MutSignals::try_from(pcm_out.as_mut_slice()).unwrap();
                                if let Ok(n) = opus_dec.decode(Some(opkt), sig, false) {
                                    let local_max = pcm_out[..n * 2]
                                        .iter()
                                        .map(|s| s.unsigned_abs() as usize)
                                        .max()
                                        .unwrap_or(0);
                                    peak.fetch_max(local_max, Ordering::Relaxed);
                                    dop.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }

                let now = Instant::now();
                let next_to = pc.poll_timeout().unwrap_or(now + Duration::from_secs(60));
                if next_to <= now {
                    if pc.handle_timeout(now).is_err() {
                        break;
                    }
                    continue;
                }
                if slab.capacity() - slab.len() < 2048 {
                    slab.reserve(32 * 1024);
                }

                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    res = socket.recv_buf_from(&mut slab) => {
                        let Ok((n, peer_addr)) = res else {
                            break;
                        };
                        let pkt = slab.split_to(n);
                        let _ = pc.handle_read(TaggedBytesMut {
                            now: Instant::now(),
                            transport: TransportContext {
                                local_addr,
                                peer_addr,
                                ecn: None,
                                transport_protocol: TransportProtocol::UDP,
                            },
                            message: pkt,
                        });
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_to)) => {
                        if pc.handle_timeout(Instant::now()).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = pc.close();
            flush_client_pc(&mut pc, &socket).await;
        });

        Self {
            location,
            answer_sdp,
            video_pkts,
            audio_pkts,
            decoded_opus_pkts,
            max_pcm_peak,
            rx_ring,
            stop_tx,
        }
    }

    fn close(self) {
        let _ = self.stop_tx.send(());
    }
}

#[tokio::test]
async fn whip_to_whep_zero_transcode_and_on_demand_aac_bridge_lifecycle() {
    let hub = Hub::new();
    let srv = spawn_test_webrtc_server_on(Arc::clone(&hub), IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let addr = srv.http_addr;

    // 1. Start a WHIP publisher client sending H.264 + Opus
    let whip = TestWhipClient::connect(addr, "/whip?app=live&stream=rtc0", false).await;
    let whip_loc = whip.location.clone();
    let tx = whip.tx.clone();
    let (v_pt, v_ssrc, a_pt, a_ssrc) = (whip.v_pt, whip.v_ssrc, whip.a_pt, whip.a_ssrc);

    let sender_handle = tokio::spawn(async move {
        let opus_enc =
            OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio).unwrap();
        let mut pcm = vec![0i16; 960 * 2];
        for (i, slot) in pcm.iter_mut().enumerate() {
            *slot = (((i / 2) as f64 * 0.05).sin() * 10_000.0) as i16;
        }
        let mut opus_raw = vec![0u8; 512];
        let opus_len = opus_enc.encode(&pcm, &mut opus_raw).unwrap();
        let opus_bytes = Bytes::copy_from_slice(&opus_raw[..opus_len]);

        let mut h264_packer = H264RtpPacker::new(v_pt, v_ssrc, 1, WEBRTC_RTP_MAX_PAYLOAD);
        let mut opus_packer = RawAudioRtpPacker::new(a_pt, a_ssrc, 1);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        let key_units = [
            Bytes::from_static(SAMPLE_SPS),
            Bytes::from_static(SAMPLE_PPS),
            Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0xA0]),
        ];

        for step in 0..200u32 {
            if step.is_multiple_of(5) {
                pieces.clear();
                h264_packer.pack(&key_units, true, None, step * 1800, &mut pieces);
                let pkts: Vec<RtpPacket> =
                    pieces.drain(..).map(RtpPiece::into_rtc_packet).collect();
                if tx.send(ClientPubCmd::Video(pkts)).await.is_err() {
                    return;
                }
            }
            if let Some(ap) = opus_packer.pack_one(&opus_bytes, step * 960) {
                if tx
                    .send(ClientPubCmd::Audio(ap.into_rtc_packet()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let key = StreamKey::new("live", "rtc0").unwrap();
    let stream = hub
        .get(&key)
        .expect("WHIP stream must be registered in Hub");

    tokio::time::timeout(Duration::from_secs(3), async {
        while stream.ring.tracks.load().video.is_none()
            || stream.ring.in_frames.load(Ordering::Relaxed) < 4
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    assert!(stream.aac_bridge.lock().upgrade().is_none());
    assert!(stream.opus_bridge.lock().upgrade().is_none());

    // 2. Connect a WHEP subscriber -> verify H.264 + Opus arrive AND zero transcoding occurs!
    let whep = TestWhepSubscriber::connect(addr, "/whep?app=live&stream=rtc0", false).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while whep.video_pkts.load(Ordering::Relaxed) < 3
            || whep.audio_pkts.load(Ordering::Relaxed) < 5
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("WHEP subscriber must receive both H264 and Opus RTP packets");

    assert!(stream.aac_bridge.lock().upgrade().is_none());
    assert!(stream.opus_bridge.lock().upgrade().is_none());
    assert_eq!(srv.ctx.mux().active_session_count(), 2);

    // 3. Attach an AAC subscriber -> aac_bridge starts on demand, then auto-releases!
    let (_, raw_reader) = hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let mut aac_reader = stream.upgrade_aac_reader(
        raw_reader,
        LagPolicy::LiveSmooth { initial_gops: 1 },
        opus_to_aac_bridge,
    );
    assert!(stream.aac_bridge.lock().upgrade().is_some());

    let mut received_aac_frames = 0usize;
    tokio::time::timeout(Duration::from_secs(3), async {
        while received_aac_frames < 3 {
            if let ReadBatch::Frames { items, .. } = aac_reader.next_batch(16).await {
                for f in items {
                    if matches!(
                        f.payload,
                        FramePayload::Audio {
                            codec: AudioCodec::Aac,
                            ..
                        }
                    ) {
                        received_aac_frames += 1;
                    }
                }
            }
        }
    })
    .await
    .expect("aac_bridge must emit transcoded AAC frames from WHIP Opus");

    drop(aac_reader);
    tokio::time::timeout(Duration::from_secs(2), async {
        while stream.aac_bridge.lock().upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("aac_bridge must auto-release as soon as last AAC viewer disconnects");

    // 4. Clean DELETE teardown for WHEP and WHIP -> Hub + UdpMuxRouter tables must be empty
    let whep_loc = whep.location.clone();
    assert_eq!(http_delete(addr, &whep_loc).await, 200);
    whep.close();
    sender_handle.abort();
    assert_eq!(http_delete(addr, &whip_loc).await, 200);
    whip.close().await;

    assert!(
        hub.get(&key).is_none(),
        "DELETE /whip must evict stream from Hub"
    );
    assert_eq!(srv.ctx.mux().active_session_count(), 0);
    assert_eq!(srv.ctx.mux().active_route_count(), 0);
}

#[tokio::test]
async fn rtmp_aac_source_to_whep_triggers_shared_opus_bridge_and_decodes_cleanly() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;
    let key = StreamKey::new("live", "aac_src").unwrap();

    let guard = hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    let stream = Arc::clone(&guard.stream);

    let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();
    stream.ring.set_video_config(VideoCodecConfig::H264 {
        sps: Bytes::from_static(SAMPLE_SPS),
        pps: Bytes::from_static(SAMPLE_PPS),
        width: 64,
        height: 64,
    });
    stream.ring.set_audio_config(AudioCodecConfig::Aac {
        asc,
        sample_rate: 48_000,
        channels: 2,
    });

    let ring_pub = Arc::clone(&stream.ring);
    let pub_task = tokio::spawn(async move {
        let aac_enc = AacEncoder::new(EncoderParams {
            bit_rate: AacBitRate::Cbr(128_000),
            sample_rate: 48_000,
            transport: AacEncTransport::Raw,
            channels: ChannelMode::Stereo,
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .unwrap();
        let mut pcm = vec![0i16; 1024 * 2];
        let mut aac_buf = vec![0u8; 1500];

        for i in 0..160u64 {
            let pts_us = ((i * 1024 * 1_000_000) / 48_000) as i64;
            if i.is_multiple_of(5) {
                let idr = Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0xA0]);
                ring_pub.push(Arc::new(MediaFrame {
                    dts_us: pts_us,
                    pts_us,
                    payload: FramePayload::Video {
                        codec: VideoCodec::H264,
                        is_keyframe: true,
                        total_bytes: idr.len(),
                        units: Arc::from([idr]),
                    },
                }));
            }
            for s in 0..1024 {
                let phase = ((i as usize * 1024 + s) as f64) * 2.0 * std::f64::consts::PI * 440.0
                    / 48_000.0;
                let v = (phase.sin() * 12_000.0) as i16;
                pcm[s * 2] = v;
                pcm[s * 2 + 1] = v;
            }
            let info = aac_enc.encode(&pcm, &mut aac_buf).unwrap();
            if info.output_size > 0 {
                ring_pub.push(Arc::new(MediaFrame {
                    dts_us: pts_us,
                    pts_us,
                    payload: FramePayload::Audio {
                        codec: AudioCodec::Aac,
                        data: Bytes::copy_from_slice(&aac_buf[..info.output_size]),
                    },
                }));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(stream.opus_bridge.lock().upgrade().is_none());

    let whep = TestWhepSubscriber::connect(addr, "/whep?app=live&stream=aac_src", false).await;
    assert!(stream.opus_bridge.lock().upgrade().is_some());

    tokio::time::timeout(Duration::from_secs(5), async {
        while whep.video_pkts.load(Ordering::Relaxed) < 3
            || whep.decoded_opus_pkts.load(Ordering::Relaxed) < 8
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("WHEP should receive video + transcoded Opus from AAC stream");

    assert!(
        whep.max_pcm_peak.load(Ordering::Relaxed) > 1000,
        "decoded Opus waveform should carry non-silent 440Hz tone"
    );

    let whep_loc = whep.location.clone();
    assert_eq!(http_delete(addr, &whep_loc).await, 200);
    whep.close();

    tokio::time::timeout(Duration::from_secs(2), async {
        while stream.opus_bridge.lock().upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("opus_bridge must auto-release once WHEP viewer disconnects");

    pub_task.abort();
    drop(guard);
}

#[tokio::test]
async fn whip_negotiates_main_profile_h264_includes_loopback_and_accepts_trickle_patch() {
    let hub = Hub::new();
    let srv =
        spawn_test_webrtc_server_on(Arc::clone(&hub), IpAddr::V4(Ipv4Addr::UNSPECIFIED)).await;
    let addr = srv.http_addr;

    for path in ["/", "/publish"] {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK for {path}, got: {}",
            text.lines().next().unwrap_or("")
        );
    }

    let offer_sdp = concat!(
        "v=0\r\n",
        "o=- 42 2 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0 1\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:0\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:obs1\r\n",
        "a=ice-pwd:obspassword12345678901234\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:111 opus/48000/2\r\n",
        "a=fmtp:111 minptime=10;useinbandfec=1\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 96\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:1\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:obs1\r\n",
        "a=ice-pwd:obspassword12345678901234\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:96 H264/90000\r\n",
        "a=fmtp:96 packetization-mode=1;profile-level-id=4d401f;level-asymmetry-allowed=1\r\n",
    );

    let mut sock = TcpStream::connect(addr).await.unwrap();
    let hdrs = format!(
        "POST /whip?app=live&stream=obs_main HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/sdp\r\nExpect: 100-continue\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        offer_sdp.len()
    );
    sock.write_all(hdrs.as_bytes()).await.unwrap();

    let mut cont_buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut cont_buf))
        .await
        .expect("server must reply 100 Continue immediately")
        .unwrap();
    let cont_str = std::str::from_utf8(&cont_buf[..n]).unwrap();
    assert!(
        cont_str.starts_with("HTTP/1.1 100 Continue\r\n\r\n"),
        "expected 100 Continue, got: {cont_str:?}"
    );

    sock.write_all(offer_sdp.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let resp = String::from_utf8(raw).unwrap();
    let (resp_hdrs, answer_sdp) = resp.split_once("\r\n\r\n").unwrap();
    assert!(
        resp_hdrs.starts_with("HTTP/1.1 201 Created"),
        "expected 201 Created, got: {resp_hdrs}"
    );
    let location = resp_hdrs
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("location")
                .then(|| v.trim().to_owned())
        })
        .expect("Location header missing");

    assert!(
        answer_sdp.contains("m=video 9 "),
        "Main Profile H.264 must not be rejected with port 0:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("a=setup:passive"),
        "WHIP answer should use a=setup:passive:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("a=ice-lite"),
        "WHIP answer must declare a=ice-lite:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains(&format!(" 127.0.0.1 {} typ host", srv.udp_port)),
        "WHIP answer must include 127.0.0.1 loopback candidate on single UDP port:\n{answer_sdp}"
    );

    let trickle_frag = concat!(
        "a=ice-ufrag:obs1\r\n",
        "a=ice-pwd:obspassword12345678901234\r\n",
        "m=audio 9 RTP/AVP 0\r\n",
        "a=mid:0\r\n",
        "a=candidate:1 1 udp 2122260223 127.0.0.1 54321 typ host\r\n",
        "a=end-of-candidates\r\n",
    );
    let mut patch_sock = TcpStream::connect(addr).await.unwrap();
    let patch_req = format!(
        "PATCH {location} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/trickle-ice-sdpfrag\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{trickle_frag}",
        trickle_frag.len()
    );
    patch_sock.write_all(patch_req.as_bytes()).await.unwrap();
    let mut patch_raw = Vec::new();
    patch_sock.read_to_end(&mut patch_raw).await.unwrap();
    let patch_resp = String::from_utf8(patch_raw).unwrap();
    assert!(
        patch_resp.starts_with("HTTP/1.1 204 No Content"),
        "expected 204 No Content for Trickle ICE PATCH, got: {patch_resp}"
    );

    assert_eq!(http_delete(addr, &location).await, 200);
    assert_eq!(srv.ctx.mux().active_session_count(), 0);
}

#[tokio::test]
async fn whip_chrome_offer_with_av1_vp8_vp9_negotiates_h264_and_opus() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    let offer_sdp = concat!(
        "v=0\r\n",
        "o=- 7234567890123456789 2 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0 1\r\n",
        "a=msid-semantic: WMS chrome-screen\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111 63 9 0 8\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:0\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:chr1\r\n",
        "a=ice-pwd:chromepassword123456789012\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:111 opus/48000/2\r\n",
        "a=fmtp:111 minptime=10;useinbandfec=1\r\n",
        "a=rtpmap:63 red/48000/2\r\n",
        "a=fmtp:63 111/111\r\n",
        "a=rtpmap:9 G722/8000\r\n",
        "a=rtpmap:0 PCMU/8000\r\n",
        "a=rtpmap:8 PCMA/8000\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 96 97 98 99 45 46 102 103 108 109\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:1\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:chr1\r\n",
        "a=ice-pwd:chromepassword123456789012\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:96 VP8/90000\r\n",
        "a=rtpmap:97 rtx/90000\r\n",
        "a=fmtp:97 apt=96\r\n",
        "a=rtpmap:98 VP9/90000\r\n",
        "a=fmtp:98 profile-id=0\r\n",
        "a=rtpmap:99 rtx/90000\r\n",
        "a=fmtp:99 apt=98\r\n",
        "a=rtpmap:45 AV1/90000\r\n",
        "a=fmtp:45 level-idx=5;profile=0;tier=0\r\n",
        "a=rtpmap:46 rtx/90000\r\n",
        "a=fmtp:46 apt=45\r\n",
        "a=rtpmap:102 H264/90000\r\n",
        "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
        "a=rtpmap:103 rtx/90000\r\n",
        "a=fmtp:103 apt=102\r\n",
        "a=rtpmap:108 H264/90000\r\n",
        "a=fmtp:108 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n",
        "a=rtpmap:109 rtx/90000\r\n",
        "a=fmtp:109 apt=108\r\n",
    );

    let (status, location, answer_sdp) =
        http_post_sdp(addr, "/whip?app=live&stream=chrome_screen", offer_sdp).await;
    assert_eq!(
        status, 201,
        "WHIP offer with AV1/VP8/VP9 failed:\n{answer_sdp}"
    );

    assert!(
        answer_sdp.contains("m=video 9 "),
        "video m-line must be accepted:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("m=audio 9 "),
        "audio m-line must be accepted:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("H264/90000"),
        "answer must negotiate H.264:\n{answer_sdp}"
    );
    assert!(
        answer_sdp.contains("opus/48000/2"),
        "answer must negotiate Opus:\n{answer_sdp}"
    );
    for unsupported in ["AV1/90000", "VP8/90000", "VP9/90000", "G722/8000"] {
        assert!(
            !answer_sdp.contains(unsupported),
            "answer must not advertise unsupported codec {unsupported}:\n{answer_sdp}"
        );
    }

    assert_eq!(http_delete(addr, &location).await, 200);
}

#[tokio::test]
async fn whip_av1_preferred_negotiation_and_srtp_whep_loopback() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    let av1_pref_offer = concat!(
        "v=0\r\n",
        "o=- 8234567890123456789 2 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 45 46 102\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=mid:0\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=ice-ufrag:av1p\r\n",
        "a=ice-pwd:av1preferredpassword123456\r\n",
        "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
        "a=setup:actpass\r\n",
        "a=rtpmap:45 AV1/90000\r\n",
        "a=fmtp:45 level-idx=5;profile=0;tier=0\r\n",
        "a=rtpmap:46 rtx/90000\r\n",
        "a=fmtp:46 apt=45\r\n",
        "a=rtpmap:102 H264/90000\r\n",
        "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
    );
    let (st_pref, loc_pref, ans_pref) =
        http_post_sdp(addr, "/whip?app=live&stream=av1_pref_sdp", av1_pref_offer).await;
    assert_eq!(st_pref, 201, "AV1-preferred WHIP failed:\n{ans_pref}");
    assert!(
        ans_pref.to_ascii_lowercase().contains("av1/90000"),
        "AV1-preferred WHIP must negotiate AV1/90000:\n{ans_pref}"
    );
    assert_eq!(http_delete(addr, &loc_pref).await, 200);

    // 2. Full SRTP loopback: WHIP (AV1 1920x1080 + Opus) -> GopRingBuffer -> WHEP (AV1 + Opus).
    let whip = TestWhipClient::connect(addr, "/whip?app=live&stream=av1_loop", true).await;
    assert!(whip.answer_sdp.to_ascii_lowercase().contains("av1/90000"));
    let whip_loc = whip.location.clone();
    let tx = whip.tx.clone();
    let (v_pt, v_ssrc, a_pt, a_ssrc) = (whip.v_pt, whip.v_ssrc, whip.a_pt, whip.a_ssrc);

    let seq_payload: &[u8] = &[
        0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
    ];
    let mut seq_vec = vec![(OBU_SEQUENCE_HEADER << 3) | 0x02, seq_payload.len() as u8];
    seq_vec.extend_from_slice(seq_payload);
    let seq_obu = Bytes::from(seq_vec);

    let mut kf_payload = vec![0x66u8; 2800];
    kf_payload[0] = 0x10;
    let mut kf_vec = vec![(OBU_FRAME << 3) | 0x02];
    write_uleb128(kf_payload.len(), &mut kf_vec);
    kf_vec.extend_from_slice(&kf_payload);
    let kf_obu = Bytes::from(kf_vec);
    let inter_obu = Bytes::from_static(&[(OBU_FRAME << 3) | 0x02, 0x04, 0x30, 0x01, 0x02, 0x03]);

    let pub_stop = Arc::new(AtomicBool::new(false));
    let pub_stop_bg = Arc::clone(&pub_stop);
    tokio::spawn(async move {
        let opus_enc =
            OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio).unwrap();
        let mut pcm = vec![2000i16; 960 * 2];
        let mut opus_buf = vec![0u8; 512];
        let mut av1_packer = Av1RtpPacker::new(v_pt, v_ssrc, 100, WEBRTC_RTP_MAX_PAYLOAD);
        let mut opus_packer = RawAudioRtpPacker::new(a_pt, a_ssrc, 200);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        let mut step = 0u32;

        while !pub_stop_bg.load(Ordering::Relaxed) {
            pcm[0] = (step as i16).wrapping_mul(31);
            let n = opus_enc.encode(&pcm, &mut opus_buf).unwrap();
            if let Some(ap) =
                opus_packer.pack_one(&Bytes::copy_from_slice(&opus_buf[..n]), step * 960)
            {
                let _ = tx.send(ClientPubCmd::Audio(ap.into_rtc_packet())).await;
            }
            pieces.clear();
            if step.is_multiple_of(10) {
                av1_packer.pack(
                    &[seq_obu.clone(), kf_obu.clone()],
                    true,
                    None,
                    step * 1800,
                    &mut pieces,
                );
            } else {
                av1_packer.pack(
                    std::slice::from_ref(&inter_obu),
                    false,
                    None,
                    step * 1800,
                    &mut pieces,
                );
            }
            let pkts: Vec<RtpPacket> = pieces.drain(..).map(RtpPiece::into_rtc_packet).collect();
            if tx.send(ClientPubCmd::Video(pkts)).await.is_err() {
                break;
            }
            step += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let key = StreamKey::new("live", "av1_loop").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((s, _)) = hub
                .subscribe_or_pull(
                    &key,
                    LagPolicy::LiveSmooth { initial_gops: 1 },
                    Duration::from_millis(100),
                )
                .await
            {
                if matches!(
                    s.ring.tracks.load().video.as_deref(),
                    Some(VideoCodecConfig::Av1 {
                        width: 1920,
                        height: 1080,
                        ..
                    })
                ) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Hub never populated 1920x1080 VideoCodecConfig::Av1 from WHIP");

    let whep = TestWhepSubscriber::connect(addr, "/whep?app=live&stream=av1_loop", true).await;
    assert!(
        whep.answer_sdp.to_ascii_lowercase().contains("av1/90000"),
        "WHEP answer must negotiate AV1/90000:\n{}",
        whep.answer_sdp
    );

    tokio::time::timeout(Duration::from_secs(6), async {
        while whep.rx_ring.in_frames.load(Ordering::Relaxed) < 4
            || whep.audio_pkts.load(Ordering::Relaxed) < 4
            || whep.rx_ring.tracks.load().video.is_none()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("WHEP subscriber did not receive AV1 video + Opus frames");

    assert!(matches!(
        whep.rx_ring.tracks.load().video.as_deref(),
        Some(VideoCodecConfig::Av1 {
            width: 1920,
            height: 1080,
            ..
        })
    ));

    pub_stop.store(true, Ordering::Relaxed);
    let whep_loc = whep.location.clone();
    assert_eq!(http_delete(addr, &whep_loc).await, 200);
    assert_eq!(http_delete(addr, &whip_loc).await, 200);
    whep.close();
    whip.close().await;
}

#[tokio::test]
async fn single_udp_port_wildcard_bind_concurrent_multi_whip_whep_isolation_and_stun_hmac_guard() {
    let hub = Hub::new();
    // Explicitly bind the shared media socket on wildcard `0.0.0.0` to validate Pitfall #1
    // (`matched_local_addr` resolution + `rtc-ice` `find_local_candidate`) and single-port muxing!
    let srv =
        spawn_test_webrtc_server_on(Arc::clone(&hub), IpAddr::V4(Ipv4Addr::UNSPECIFIED)).await;
    let addr = srv.http_addr;
    let shared_port = srv.udp_port;
    let expected_cand = format!(" 127.0.0.1 {shared_port} typ host");

    // 1. Two concurrent WHIP publishers on the same single UDP port:
    //    - Stream A (`live/mux_h264`): H.264 64x64 + Opus
    //    - Stream B (`live/mux_av1`):  AV1 1920x1080 + Opus
    let whip_a = TestWhipClient::connect(addr, "/whip?app=live&stream=mux_h264", false).await;
    let whip_b = TestWhipClient::connect(addr, "/whip?app=live&stream=mux_av1", true).await;
    assert!(whip_a.answer_sdp.contains(&expected_cand));
    assert!(whip_b.answer_sdp.contains(&expected_cand));

    let (ufrag_a, _) =
        extract_ice_credentials(&RTCSessionDescription::answer(whip_a.answer_sdp.clone()).unwrap())
            .unwrap();

    let stop_flag = Arc::new(AtomicBool::new(false));

    // Publisher A task (H.264 + Opus)
    {
        let stop = Arc::clone(&stop_flag);
        let tx = whip_a.tx.clone();
        let (v_pt, v_ssrc, a_pt, a_ssrc) = (whip_a.v_pt, whip_a.v_ssrc, whip_a.a_pt, whip_a.a_ssrc);
        tokio::spawn(async move {
            let mut v_pack = H264RtpPacker::new(v_pt, v_ssrc, 1, WEBRTC_RTP_MAX_PAYLOAD);
            let mut a_pack = RawAudioRtpPacker::new(a_pt, a_ssrc, 1);
            let opus_enc =
                OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
                    .unwrap();
            let pcm = vec![4000i16; 960 * 2];
            let mut opus_raw = vec![0u8; 512];
            let n = opus_enc.encode(&pcm, &mut opus_raw).unwrap();
            let opus_frame = Bytes::copy_from_slice(&opus_raw[..n]);
            let units = [
                Bytes::from_static(SAMPLE_SPS),
                Bytes::from_static(SAMPLE_PPS),
                Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0xA0]),
            ];
            let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
            let mut step = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if step.is_multiple_of(4) {
                    pieces.clear();
                    v_pack.pack(&units, true, None, step * 1800, &mut pieces);
                    let pkts = pieces.drain(..).map(RtpPiece::into_rtc_packet).collect();
                    if tx.send(ClientPubCmd::Video(pkts)).await.is_err() {
                        break;
                    }
                }
                if let Some(ap) = a_pack.pack_one(&opus_frame, step * 960) {
                    if tx
                        .send(ClientPubCmd::Audio(ap.into_rtc_packet()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                step += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
    }

    // Publisher B task (AV1 1080p + Opus)
    {
        let stop = Arc::clone(&stop_flag);
        let tx = whip_b.tx.clone();
        let (v_pt, v_ssrc, a_pt, a_ssrc) = (whip_b.v_pt, whip_b.v_ssrc, whip_b.a_pt, whip_b.a_ssrc);
        tokio::spawn(async move {
            let mut v_pack = Av1RtpPacker::new(v_pt, v_ssrc, 10, WEBRTC_RTP_MAX_PAYLOAD);
            let mut a_pack = RawAudioRtpPacker::new(a_pt, a_ssrc, 10);
            let opus_enc =
                OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
                    .unwrap();
            let pcm = vec![3000i16; 960 * 2];
            let mut opus_raw = vec![0u8; 512];
            let n = opus_enc.encode(&pcm, &mut opus_raw).unwrap();
            let opus_frame = Bytes::copy_from_slice(&opus_raw[..n]);

            let seq_payload: &[u8] = &[
                0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
            ];
            let mut seq_vec = vec![(OBU_SEQUENCE_HEADER << 3) | 0x02, seq_payload.len() as u8];
            seq_vec.extend_from_slice(seq_payload);
            let seq_obu = Bytes::from(seq_vec);
            let kf_obu =
                Bytes::from_static(&[(OBU_FRAME << 3) | 0x02, 0x04, 0x10, 0xAA, 0xBB, 0xCC]);

            let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
            let mut step = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if step.is_multiple_of(4) {
                    pieces.clear();
                    v_pack.pack(
                        &[seq_obu.clone(), kf_obu.clone()],
                        true,
                        None,
                        step * 1800,
                        &mut pieces,
                    );
                    let pkts = pieces.drain(..).map(RtpPiece::into_rtc_packet).collect();
                    if tx.send(ClientPubCmd::Video(pkts)).await.is_err() {
                        break;
                    }
                }
                if let Some(ap) = a_pack.pack_one(&opus_frame, step * 960) {
                    if tx
                        .send(ClientPubCmd::Audio(ap.into_rtc_packet()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                step += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
    }

    let key_a = StreamKey::new("live", "mux_h264").unwrap();
    let key_b = StreamKey::new("live", "mux_av1").unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let a_ok = hub
                .get(&key_a)
                .is_some_and(|s| s.ring.tracks.load().video.is_some());
            let b_ok = hub
                .get(&key_b)
                .is_some_and(|s| s.ring.tracks.load().video.is_some());
            if a_ok && b_ok {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    // 2. Connect 4 concurrent WHEP subscribers (2 per stream) on the exact same single UDP port!
    let sub_a1 = TestWhepSubscriber::connect(addr, "/whep?app=live&stream=mux_h264", false).await;
    let sub_a2 = TestWhepSubscriber::connect(addr, "/whep?app=live&stream=mux_h264", false).await;
    let sub_b1 = TestWhepSubscriber::connect(addr, "/whep?app=live&stream=mux_av1", true).await;
    let sub_b2 = TestWhepSubscriber::connect(addr, "/whep?app=live&stream=mux_av1", true).await;

    for sub in [&sub_a1, &sub_a2, &sub_b1, &sub_b2] {
        assert!(
            sub.answer_sdp.contains(&expected_cand),
            "every concurrent WHEP session must share the single UDP port {shared_port}:\n{}",
            sub.answer_sdp
        );
    }
    assert_eq!(srv.ctx.mux().active_session_count(), 6);

    // 3. Wait until all 4 concurrent WHEP subscribers have connected and received initial media
    //    so all 6 legitimate routes (2 WHIP + 4 WHEP) are active in `UdpMuxRouter`.
    tokio::time::timeout(Duration::from_secs(5), async {
        while sub_a1.rx_ring.in_frames.load(Ordering::Relaxed) < 2
            || sub_a2.rx_ring.in_frames.load(Ordering::Relaxed) < 2
            || sub_b1.rx_ring.in_frames.load(Ordering::Relaxed) < 2
            || sub_b2.rx_ring.in_frames.load(Ordering::Relaxed) < 2
            || sub_a1.audio_pkts.load(Ordering::Relaxed) < 2
            || sub_b1.audio_pkts.load(Ordering::Relaxed) < 2
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("all 4 concurrent single-port WHEP subscribers must connect and receive media");
    assert_eq!(srv.ctx.mux().active_route_count(), 6);

    // 4. Security test (Pitfall #3): send forged STUN BINDING_REQUEST datagrams naming `ufrag_a`
    //    with a wrong HMAC password from an attacker socket -> must NOT hijack `whip_a` or add a 7th route!
    let attacker_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let crypto = rtc::crypto::default_provider().unwrap();
    let mut forged_stun = StunMessage::new();
    forged_stun
        .build(&[
            Box::new(BINDING_REQUEST),
            Box::new(rtc::stun::message::TransactionId::new()),
            Box::new(TextAttribute::new(
                ATTR_USERNAME,
                format!("{ufrag_a}:attacker"),
            )),
            Box::new(MessageIntegrity::new_short_term_integrity_with_provider(
                "wrong-password-forged".to_owned(),
                crypto.crypto(),
            )),
        ])
        .unwrap();
    for _ in 0..8 {
        attacker_sock
            .send_to(
                &forged_stun.raw,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), shared_port),
            )
            .await
            .unwrap();
    }

    // 5. Verify post-attack media continues flowing to all 4 concurrent WHEP subscribers with
    //    strict stream isolation and zero route table mutation!
    let prev_a1 = sub_a1.rx_ring.in_frames.load(Ordering::Relaxed);
    let prev_b1 = sub_b1.rx_ring.in_frames.load(Ordering::Relaxed);
    tokio::time::timeout(Duration::from_secs(5), async {
        while sub_a1.rx_ring.in_frames.load(Ordering::Relaxed) <= prev_a1 + 1
            || sub_b1.rx_ring.in_frames.load(Ordering::Relaxed) <= prev_b1 + 1
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("media must continue flowing cleanly after forged STUN flood");

    assert_eq!(
        srv.ctx.mux().active_route_count(),
        6,
        "forged STUN BINDING_REQUEST with invalid HMAC must never learn a peer_addr route"
    );
    for sub_a in [&sub_a1, &sub_a2] {
        assert!(matches!(
            sub_a.rx_ring.tracks.load().video.as_deref(),
            Some(VideoCodecConfig::H264 { .. })
        ));
    }
    for sub_b in [&sub_b1, &sub_b2] {
        assert!(matches!(
            sub_b.rx_ring.tracks.load().video.as_deref(),
            Some(VideoCodecConfig::Av1 {
                width: 1920,
                height: 1080,
                ..
            })
        ));
    }

    // 5. Tear down all 6 sessions via HTTP DELETE and verify 0 leaked routes / sessions / streams!
    stop_flag.store(true, Ordering::Relaxed);
    for sub in [sub_a1, sub_a2, sub_b1, sub_b2] {
        let loc = sub.location.clone();
        assert_eq!(http_delete(addr, &loc).await, 200);
        sub.close();
    }
    for whip in [whip_a, whip_b] {
        let loc = whip.location.clone();
        assert_eq!(http_delete(addr, &loc).await, 200);
        whip.close().await;
    }

    assert_eq!(srv.ctx.mux().active_session_count(), 0);
    assert_eq!(srv.ctx.mux().active_route_count(), 0);
    assert!(hub.get(&key_a).is_none());
    assert!(hub.get(&key_b).is_none());
}

#[tokio::test]
async fn web_ui_serves_whep_player_and_whip_publisher_routes() {
    let hub = Hub::new();
    let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

    async fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (hdrs, body) = text.split_once("\r\n\r\n").unwrap();
        let status: u16 = hdrs
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_owned())
    }

    let (st, body) = http_get(addr, "/").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Player"));
    assert!(body.contains("WHEP · RFC 9725"));

    let (st, body) = http_get(addr, "/live/cam01").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Player"));
    assert!(body.contains("live/cam01"));
    assert!(body.contains("/live/cam01/publish"));

    let (st, body) = http_get(addr, "/live/cam01/publish").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Publisher"));
    assert!(body.contains("WHIP · RFC 9725"));
    assert!(body.contains("live/cam01"));
    assert!(body.contains("<option value=\"file\">"));

    let (st, body) = http_get(addr, "/publish?app=demo&stream=s1").await;
    assert_eq!(st, 200);
    assert!(body.contains("xiu WebRTC Publisher"));
    assert!(body.contains("demo/s1"));

    let (st, _) = http_get(addr, "/a/b/c/d").await;
    assert_eq!(st, 404);
}

#[test]
fn whip_post_media_session_patch_and_delete_share_same_trace_id() {
    use std::cell::RefCell;
    use std::fmt;
    use std::sync::atomic::AtomicU64;
    use std::sync::OnceLock;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Clone, Debug, Default)]
    struct SpanSnapshot {
        name: &'static str,
        fields: HashMap<String, String>,
    }

    #[derive(Clone, Debug)]
    struct CapturedEvent {
        message: String,
        span: Option<SpanSnapshot>,
    }

    struct MapVisitor<'a>(&'a mut HashMap<String, String>);

    impl Visit for MapVisitor<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.0.insert(
                field.name().to_owned(),
                format!("{value:?}").trim_matches('"').to_owned(),
            );
        }
    }

    #[derive(Default)]
    struct ThreadCaptureState {
        spans: parking_lot::Mutex<HashMap<u64, SpanSnapshot>>,
        events: parking_lot::Mutex<Vec<CapturedEvent>>,
    }

    thread_local! {
        static THREAD_CAPTURE: RefCell<Option<Arc<ThreadCaptureState>>> = const { RefCell::new(None) };
        static SPAN_STACK: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    struct ScopedRoutingSubscriber {
        next_id: AtomicU64,
    }

    impl Subscriber for ScopedRoutingSubscriber {
        fn register_callsite(
            &self,
            _metadata: &'static Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }

        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            THREAD_CAPTURE.with(|c| c.borrow().is_some())
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            THREAD_CAPTURE.with(|c| {
                if let Some(state) = c.borrow().as_ref() {
                    let mut fields = HashMap::new();
                    attrs.record(&mut MapVisitor(&mut fields));
                    state.spans.lock().insert(
                        id,
                        SpanSnapshot {
                            name: attrs.metadata().name(),
                            fields,
                        },
                    );
                }
            });
            Id::from_u64(id)
        }

        fn record(&self, span: &Id, values: &Record<'_>) {
            THREAD_CAPTURE.with(|c| {
                if let Some(state) = c.borrow().as_ref() {
                    if let Some(entry) = state.spans.lock().get_mut(&span.into_u64()) {
                        values.record(&mut MapVisitor(&mut entry.fields));
                    }
                }
            });
        }

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            THREAD_CAPTURE.with(|c| {
                if let Some(state) = c.borrow().as_ref() {
                    let mut ev_fields = HashMap::new();
                    event.record(&mut MapVisitor(&mut ev_fields));
                    let message = ev_fields.remove("message").unwrap_or_default();
                    let active_span_id = SPAN_STACK.with(|s| s.borrow().last().copied());
                    let span = active_span_id.and_then(|id| state.spans.lock().get(&id).cloned());
                    state.events.lock().push(CapturedEvent { message, span });
                }
            });
        }

        fn enter(&self, span: &Id) {
            SPAN_STACK.with(|s| s.borrow_mut().push(span.into_u64()));
        }

        fn exit(&self, span: &Id) {
            SPAN_STACK.with(|s| {
                let mut stack = s.borrow_mut();
                if let Some(pos) = stack.iter().rposition(|&x| x == span.into_u64()) {
                    stack.remove(pos);
                }
            });
        }
    }

    static GLOBAL_INIT: OnceLock<()> = OnceLock::new();
    GLOBAL_INIT.get_or_init(|| {
        let _ = tracing::subscriber::set_global_default(ScopedRoutingSubscriber {
            next_id: AtomicU64::new(1),
        });
        tracing::callsite::rebuild_interest_cache();
    });

    struct ThreadCaptureGuard;
    impl Drop for ThreadCaptureGuard {
        fn drop(&mut self) {
            THREAD_CAPTURE.with(|c| *c.borrow_mut() = None);
            SPAN_STACK.with(|s| s.borrow_mut().clear());
        }
    }

    async fn raw_http_req(
        addr: SocketAddr,
        method: &str,
        target: &str,
        extra_headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, HashMap<String, String>, String) {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            req.push_str(k);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        req.push_str(body);
        sock.write_all(req.as_bytes()).await.unwrap();

        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (hdrs, resp_body) = text.split_once("\r\n\r\n").unwrap();
        let mut lines = hdrs.lines();
        let status: u16 = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut map = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        (status, map, resp_body.to_owned())
    }

    let sub_ref = Arc::new(ThreadCaptureState::default());
    THREAD_CAPTURE.with(|c| *c.borrow_mut() = Some(Arc::clone(&sub_ref)));
    let _capture_guard = ThreadCaptureGuard;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let hub = Hub::new();
        let addr = spawn_test_webrtc_server(Arc::clone(&hub)).await;

        // Build a real WHIP SDP offer with local UDP candidate
        let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_local = client_udp.local_addr().unwrap();
        let mut pc = build_test_client_pc(false);
        let v_track = MediaStreamTrack::new(
            "trace-whip".to_owned(),
            "video".to_owned(),
            "video".to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(0x1234_5678),
                    ..Default::default()
                },
                codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90_000,
                    ..Default::default()
                },
                ..Default::default()
            }],
        );
        pc.add_track(v_track).unwrap();
        inject_host_candidates(&mut pc, &[client_local]).unwrap();
        let offer = pc.create_offer(None).unwrap();
        pc.set_local_description(Instant::now(), offer).unwrap();
        pc.add_local_candidate(RTCIceCandidateInit::default())
            .unwrap();
        let offer_sdp = pc.local_description().unwrap().sdp;

        // 1. POST /whip with explicit upstream X-Trace-Id -> 201 Created echoes X-Trace-Id
        let expected_tid = "whip-e2e_trace.2026";
        let (status, post_hdrs, answer_sdp) = raw_http_req(
            addr,
            "POST",
            "/whip?app=live&stream=trace_corr",
            &[
                ("Content-Type", "application/sdp"),
                ("X-Trace-Id", expected_tid),
            ],
            &offer_sdp,
        )
        .await;
        assert_eq!(status, 201);
        assert_eq!(
            post_hdrs.get("x-trace-id").map(String::as_str),
            Some(expected_tid)
        );
        let location = post_hdrs.get("location").unwrap().clone();

        // 2. Drive real ICE + DTLS handshake so spawned `run_whip_session` logs state transitions
        pc.set_remote_description(
            Instant::now(),
            RTCSessionDescription::answer(answer_sdp).unwrap(),
        )
        .unwrap();
        let mut slab = BytesMut::with_capacity(16 * 1024);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut connected = false;
        while !connected && Instant::now() < deadline {
            flush_client_pc(&mut pc, &client_udp).await;
            while let Some(ev) = pc.poll_event() {
                if let RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                    RTCPeerConnectionState::Connected,
                ) = ev
                {
                    connected = true;
                }
            }
            while pc.poll_read().is_some() {}
            if connected {
                break;
            }
            if slab.capacity() - slab.len() < 2048 {
                slab.reserve(16 * 1024);
            }
            let wait_to = pc
                .poll_timeout()
                .unwrap_or(Instant::now() + Duration::from_millis(50))
                .min(Instant::now() + Duration::from_millis(50));
            if wait_to <= Instant::now() {
                let _ = pc.handle_timeout(Instant::now());
                tokio::task::yield_now().await;
                continue;
            }
            tokio::select! {
                Ok((n, peer_addr)) = client_udp.recv_buf_from(&mut slab) => {
                    let pkt = slab.split_to(n);
                    let _ = pc.handle_read(TaggedBytesMut {
                        now: Instant::now(),
                        transport: TransportContext {
                            local_addr: client_local,
                            peer_addr,
                            ecn: None,
                            transport_protocol: TransportProtocol::UDP,
                        },
                        message: pkt,
                    });
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wait_to)) => {
                    let _ = pc.handle_timeout(Instant::now());
                }
            }
        }
        assert!(connected, "WHIP DTLS/ICE handshake must reach Connected");
        // Yield so `run_whip_session` finishes processing its own `Connected` event
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 3. PATCH Trickle ICE (without passing X-Trace-Id!) -> must reuse SessionHandle's trace_id
        let patch_body = "a=mid:0\r\na=candidate:malformed_candidate\r\n";
        let (patch_status, patch_hdrs, _) = raw_http_req(
            addr,
            "PATCH",
            &location,
            &[("Content-Type", "application/trickle-ice-sdpfrag")],
            patch_body,
        )
        .await;
        assert_eq!(patch_status, 204);
        assert_eq!(
            patch_hdrs.get("x-trace-id").map(String::as_str),
            Some(expected_tid)
        );
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 4. DELETE session (without passing X-Trace-Id!) -> must reuse SessionHandle's trace_id
        let (del_status, del_hdrs, _) = raw_http_req(addr, "DELETE", &location, &[], "").await;
        assert_eq!(del_status, 200);
        assert_eq!(
            del_hdrs.get("x-trace-id").map(String::as_str),
            Some(expected_tid)
        );

        // 5. Also verify invalid external X-Trace-Id (injection chars) falls back to 16-hex ID
        let (fb_status, fb_hdrs, _) = raw_http_req(
            addr,
            "POST",
            "/whip?app=live&stream=trace_fallback",
            &[
                ("Content-Type", "application/sdp"),
                ("X-Trace-Id", "bad;injected space\"quote"),
            ],
            &offer_sdp,
        )
        .await;
        assert_eq!(fb_status, 201);
        let fb_tid = fb_hdrs.get("x-trace-id").expect("missing X-Trace-Id");
        assert_eq!(fb_tid.len(), 16);
        assert!(fb_tid
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let fb_loc = fb_hdrs.get("location").unwrap().clone();
        let _ = raw_http_req(addr, "DELETE", &fb_loc, &[], "").await;
    });

    let events = sub_ref.events.lock();
    let assert_has_session_event = |needle: &str| {
        let matched = events.iter().find(|ev| {
            ev.message.contains(needle)
                && ev.span.as_ref().is_some_and(|sp| {
                    sp.name == "session"
                        && sp.fields.get("trace_id").map(String::as_str)
                            == Some("whip-e2e_trace.2026")
                        && sp.fields.get("proto").map(String::as_str) == Some("whip")
                        && sp.fields.get("stream").map(String::as_str) == Some("live/trace_corr")
                        && sp.fields.get("gen").is_some_and(|g| !g.is_empty())
                })
        });
        assert!(
            matched.is_some(),
            "expected event containing {needle:?} under session span with trace_id=whip-e2e_trace.2026, captured events: {events:#?}"
        );
    };

    // Verify all 4 lifecycle phases share the exact same session trace_id, proto, stream, and recorded gen!
    assert_has_session_event("whip publish active for stream: live/trace_corr");
    assert_has_session_event("whip peer connection state (live/trace_corr):");
    assert_has_session_event("webrtc trickle ice patch received");
    assert_has_session_event("webrtc trickle ice candidate ignored");
    assert_has_session_event("webrtc session closed by client DELETE");
}
