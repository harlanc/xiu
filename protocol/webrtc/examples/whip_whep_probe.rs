//! Standalone Sans-IO WebRTC WHIP publisher / WHEP subscriber probe for E2E cross-protocol tests.
//!
//! Usage:
//! - Publish H.264 Annex-B file + live 48 kHz Opus 440 Hz tone via WHIP:
//!   `whip_whep_probe whip <http://host:port/whip?app=live&stream=test> <sample.h264> <duration_secs>`
//! - Publish AV1 IVF file + live 48 kHz Opus 440 Hz tone via WHIP:
//!   `whip_whep_probe whip-av1 <http://host:port/whip?app=live&stream=test> <sample.ivf> <duration_secs>`
//! - Subscribe via WHEP and verify real SRTP H.264/H.265/AV1 keyframe + decoded Opus waveform:
//!   `whip_whep_probe whep <http://host:port/whep?app=live&stream=test> <min_video_aus> <min_opus_pkts>`

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use audiopus::coder::{Decoder as OpusDecoder, Encoder as OpusEncoder};
use audiopus::packet::Packet as OpusPacket;
use audiopus::{Application, Channels, MutSignals, SampleRate};
use bytes::{Bytes, BytesMut};
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::Registry;
use rtc::media_stream::{MediaStreamTrack, MediaStreamTrackId};
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{
    MediaEngine, MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS,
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
use smallvec::SmallVec;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

use xiu_codec::av1::{is_av1_keyframe, split_av1_obus};
use xiu_core::ring::GopRingBuffer;
use xrtp::{
    Av1RtpDepacketizer, Av1RtpPacker, H264RtpDepacketizer, H264RtpPacker, H265RtpDepacketizer,
    RawAudioRtpPacker, RtpPiece, WEBRTC_RTP_MAX_PAYLOAD,
};
use xwebrtc::{ecdsa_dtls_cipher_suites, inject_host_candidates, MIME_TYPE_AV1};

fn parse_http_url(url: &str) -> (SocketAddr, String) {
    let rest = url.strip_prefix("http://").expect("expected http:// url");
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };
    let addr: SocketAddr = host_port.parse().expect("expected ip:port in url");
    (addr, path)
}

async fn bind_client_udp_for(target: SocketAddr) -> (UdpSocket, SocketAddr) {
    let local_ip = if target.ip().is_loopback() {
        if target.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        }
    } else {
        let probe_bind = if target.is_ipv4() {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        };
        let probe = std::net::UdpSocket::bind(probe_bind).unwrap();
        probe.connect(target).unwrap();
        probe.local_addr().unwrap().ip()
    };
    let sock = UdpSocket::bind(SocketAddr::new(local_ip, 0)).await.unwrap();
    let addr = sock.local_addr().unwrap();
    (sock, addr)
}

async fn http_post_sdp(addr: SocketAddr, path: &str, sdp: &str) -> (u16, String, String) {
    let mut sock = TcpStream::connect(addr).await.expect("connect failed");
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sdp}",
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

async fn http_delete(addr: SocketAddr, location: &str) {
    if location.is_empty() {
        return;
    }
    if let Ok(mut sock) = TcpStream::connect(addr).await {
        let req = format!(
            "DELETE {location} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = sock.write_all(req.as_bytes()).await;
        let mut sink = Vec::new();
        let _ = sock.read_to_end(&mut sink).await;
    }
}

fn split_annexb_access_units(data: &[u8]) -> Vec<Vec<Bytes>> {
    let mut nalus: Vec<Bytes> = Vec::new();
    let mut i = 0usize;
    let mut start: Option<usize> = None;

    while i < data.len() {
        let sc_len = if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            4
        } else if i + 3 <= data.len() && data[i..i + 3] == [0, 0, 1] {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(s) = start {
                if i > s {
                    nalus.push(Bytes::copy_from_slice(&data[s..i]));
                }
            }
            i += sc_len;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < data.len() {
            nalus.push(Bytes::copy_from_slice(&data[s..]));
        }
    }

    let mut aus: Vec<Vec<Bytes>> = Vec::new();
    let mut cur: Vec<Bytes> = Vec::new();
    let mut cur_has_vcl = false;
    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        let ntype = nalu[0] & 0x1F;
        if ntype == 9 {
            if cur_has_vcl {
                aus.push(std::mem::take(&mut cur));
                cur_has_vcl = false;
            }
            continue;
        }
        let is_vcl = (1..=5).contains(&ntype);
        if (is_vcl || matches!(ntype, 6..=8)) && cur_has_vcl {
            aus.push(std::mem::take(&mut cur));
            cur_has_vcl = false;
        }
        if is_vcl {
            cur_has_vcl = true;
        }
        cur.push(nalu);
    }
    if cur_has_vcl && !cur.is_empty() {
        aus.push(cur);
    }
    aus
}

fn split_ivf_temporal_units(data: &[u8]) -> Vec<Vec<Bytes>> {
    assert!(
        data.len() >= 32 && &data[0..4] == b"DKIF",
        "expected IVF container starting with DKIF"
    );
    let hdr_len = u16::from_le_bytes([data[6], data[7]]) as usize;
    let mut off = hdr_len.max(32);
    let mut tus = Vec::new();
    while off + 12 <= data.len() {
        let sz =
            u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        off += 12;
        if off + sz > data.len() {
            break;
        }
        let chunk = Bytes::copy_from_slice(&data[off..off + sz]);
        let obus = split_av1_obus(&chunk);
        if !obus.is_empty() {
            tus.push(obus.into_vec());
        }
        off += sz;
    }
    tus
}

fn build_client_pc(av1_only: bool) -> RTCPeerConnection {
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
                    sdp_fmtp_line: "level-idx=5;profile=0;tier=0".to_owned(),
                    rtcp_feedback: Vec::new(),
                },
                payload_type: 45,
            },
            RtpCodecKind::Video,
        )
        .unwrap();
    } else {
        m.register_default_codecs().unwrap();
        let _ = m.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_HEVC.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: Vec::new(),
                },
                payload_type: 126,
            },
            RtpCodecKind::Video,
        );
        let _ = m.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_AV1.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: Vec::new(),
                },
                payload_type: 45,
            },
            RtpCodecKind::Video,
        );
    }

    let registry = register_default_interceptors(Registry::new(), &mut m).unwrap();
    let setting = SettingEngineBuilder::new()
        .with_include_loopback_candidate(true)
        .with_dtls_cipher_suites(ecdsa_dtls_cipher_suites())
        .with_multicast_dns_mode(MulticastDnsMode::Disabled)
        .build();

    RTCPeerConnectionBuilder::new()
        .with_media_engine(m)
        .with_setting_engine(setting)
        .with_interceptor_registry(registry)
        .build(Instant::now())
        .unwrap()
}

fn negotiated_sender_pt_ssrc(
    pc: &mut RTCPeerConnection,
    sender_id: RTCRtpSenderId,
    mime: &str,
) -> (u8, u32) {
    let mut sender = pc.rtp_sender(sender_id).expect("missing rtp sender");
    let ssrc = sender
        .track()
        .ssrcs()
        .next()
        .expect("sender missing primary ssrc");
    let pt = sender
        .get_parameters()
        .rtp_parameters
        .codecs
        .iter()
        .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(mime))
        .map(|c| c.payload_type)
        .unwrap_or_else(|| panic!("negotiated codec {mime} not found on sender"));
    (pt, ssrc)
}

async fn flush_outbound(pc: &mut RTCPeerConnection, socket: &UdpSocket) {
    while let Some(msg) = pc.poll_write() {
        let _ = socket.send_to(&msg.message, msg.transport.peer_addr).await;
    }
}

async fn wait_pc_connected(
    pc: &mut RTCPeerConnection,
    socket: &UdpSocket,
    local_addr: SocketAddr,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    let mut slab = BytesMut::with_capacity(16 * 1024);

    loop {
        flush_outbound(pc, socket).await;
        while let Some(ev) = pc.poll_event() {
            if let RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) = ev {
                match state {
                    RTCPeerConnectionState::Connected => return,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        panic!("client PeerConnection failed during handshake: {state}");
                    }
                    _ => {}
                }
            }
        }
        while pc.poll_read().is_some() {}

        let now = Instant::now();
        assert!(now < deadline, "WebRTC DTLS handshake timed out");
        let next_to = pc.poll_timeout().unwrap_or(deadline).min(deadline);
        if next_to <= now {
            pc.handle_timeout(now).unwrap();
            continue;
        }

        if slab.capacity() - slab.len() < 2048 {
            slab.reserve(16 * 1024);
        }
        tokio::select! {
            biased;
            res = socket.recv_buf_from(&mut slab) => {
                let (n, peer_addr) = res.unwrap();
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
                pc.handle_timeout(Instant::now()).unwrap();
            }
        }
    }
}

enum ProbeVideoSource {
    H264 {
        aus: Vec<Vec<Bytes>>,
        packer: H264RtpPacker,
    },
    Av1 {
        tus: Vec<Vec<Bytes>>,
        packer: Av1RtpPacker,
    },
}

async fn run_whip_common(url: &str, media_file: &str, duration_secs: u64, is_av1: bool) {
    let (addr, path) = parse_http_url(url);
    let raw = std::fs::read(media_file).expect("failed to read input video file");
    let parsed_units = if is_av1 {
        let tus = split_ivf_temporal_units(&raw);
        assert!(!tus.is_empty(), "no AV1 temporal units in {media_file}");
        tus
    } else {
        let aus = split_annexb_access_units(&raw);
        assert!(!aus.is_empty(), "no H.264 access units in {media_file}");
        aus
    };

    let (socket, local_addr) = bind_client_udp_for(addr).await;
    let mut pc = build_client_pc(is_av1);

    let video_mime = if is_av1 {
        MIME_TYPE_AV1
    } else {
        MIME_TYPE_H264
    };
    let v_track = MediaStreamTrack::new(
        "probe-whip".to_owned(),
        "video".to_owned(),
        "video".to_owned(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(0x1122_3344),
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
    let a_track = MediaStreamTrack::new(
        "probe-whip".to_owned(),
        "audio".to_owned(),
        "audio".to_owned(),
        RtpCodecKind::Audio,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(0x5566_7788),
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

    let v_sender_id = pc.add_track(v_track).unwrap();
    let a_sender_id = pc.add_track(a_track).unwrap();
    inject_host_candidates(&mut pc, &[local_addr]).unwrap();

    let offer = pc.create_offer(None).unwrap();
    pc.set_local_description(Instant::now(), offer).unwrap();
    pc.add_local_candidate(RTCIceCandidateInit::default())
        .unwrap();
    let offer_sdp = pc.local_description().unwrap().sdp;

    let (status, location, answer_sdp) = http_post_sdp(addr, &path, &offer_sdp).await;
    assert_eq!(
        status, 201,
        "WHIP POST failed with status {status}: {answer_sdp}"
    );
    if is_av1 {
        assert!(
            answer_sdp.to_ascii_lowercase().contains("av1/90000"),
            "expected WHIP answer to negotiate AV1/90000:\n{answer_sdp}"
        );
    }
    pc.set_remote_description(
        Instant::now(),
        RTCSessionDescription::answer(answer_sdp).unwrap(),
    )
    .unwrap();

    let (v_pt, v_ssrc) = negotiated_sender_pt_ssrc(&mut pc, v_sender_id, video_mime);
    let (a_pt, a_ssrc) = negotiated_sender_pt_ssrc(&mut pc, a_sender_id, MIME_TYPE_OPUS);

    wait_pc_connected(&mut pc, &socket, local_addr, Duration::from_secs(5)).await;
    if is_av1 {
        println!("WHIP_CONNECTED codec=av1 location={location}");
    } else {
        println!("WHIP_CONNECTED location={location}");
    }

    let opus_enc =
        OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio).unwrap();
    let mut opus_packer = RawAudioRtpPacker::new(a_pt, a_ssrc, 2000);
    let mut video_src = if is_av1 {
        ProbeVideoSource::Av1 {
            tus: parsed_units,
            packer: Av1RtpPacker::new(v_pt, v_ssrc, 1000, WEBRTC_RTP_MAX_PAYLOAD),
        }
    } else {
        ProbeVideoSource::H264 {
            aus: parsed_units,
            packer: H264RtpPacker::new(v_pt, v_ssrc, 1000, WEBRTC_RTP_MAX_PAYLOAD),
        }
    };

    let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    let mut pcm = vec![0i16; 960 * 2];
    let mut opus_buf = vec![0u8; 1500];
    let mut slab = BytesMut::with_capacity(16 * 1024);

    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let total_ticks = duration_secs * 50;
    let mut step = 0u64;
    let mut frame_idx = 0usize;
    let mut next_video_us = 0u64;

    while step < total_ticks {
        flush_outbound(&mut pc, &socket).await;
        while let Some(ev) = pc.poll_event() {
            if let RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed,
            ) = ev
            {
                step = total_ticks;
                break;
            }
        }
        while pc.poll_read().is_some() {}
        if step >= total_ticks {
            break;
        }

        let now = Instant::now();
        let next_to = pc.poll_timeout().unwrap_or(now + Duration::from_secs(60));
        if next_to <= now {
            let _ = pc.handle_timeout(now);
            continue;
        }

        if slab.capacity() - slab.len() < 2048 {
            slab.reserve(16 * 1024);
        }

        tokio::select! {
            biased;
            res = socket.recv_buf_from(&mut slab) => {
                if let Ok((n, peer_addr)) = res {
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
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_to)) => {
                let _ = pc.handle_timeout(Instant::now());
            }
            _ = tick.tick() => {
                let send_now = Instant::now();
                let cur_us = step * 20_000;

                for s in 0..960 {
                    let sample_idx = (step as usize) * 960 + s;
                    let phase = (sample_idx as f64) * 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;
                    let val = (phase.sin() * 12_000.0) as i16;
                    pcm[s * 2] = val;
                    pcm[s * 2 + 1] = val;
                }
                let n = opus_enc.encode(&pcm, &mut opus_buf).unwrap();
                if let Some(apiece) = opus_packer.pack_one(&Bytes::copy_from_slice(&opus_buf[..n]), (step as u32) * 960) {
                    if let Some(mut sender) = pc.rtp_sender(a_sender_id) {
                        if sender.write_rtp(send_now, apiece.into_rtc_packet()).is_err() {
                            break;
                        }
                    }
                }

                if cur_us >= next_video_us {
                    let ts_90k = ((cur_us * 90_000) / 1_000_000) as u32;
                    pieces.clear();
                    match &mut video_src {
                        ProbeVideoSource::H264 { aus, packer } => {
                            let units = &aus[frame_idx % aus.len()];
                            let is_key = units.iter().any(|u| (u[0] & 0x1F) == 5);
                            packer.pack(units, is_key, None, ts_90k, &mut pieces);
                        }
                        ProbeVideoSource::Av1 { tus, packer } => {
                            let units = &tus[frame_idx % tus.len()];
                            let is_key = is_av1_keyframe(units);
                            packer.pack(units, is_key, None, ts_90k, &mut pieces);
                        }
                    }
                    if let Some(mut sender) = pc.rtp_sender(v_sender_id) {
                        for p in pieces.drain(..) {
                            if sender.write_rtp(send_now, p.into_rtc_packet()).is_err() {
                                break;
                            }
                        }
                    }
                    frame_idx += 1;
                    next_video_us += 66_667;
                }
                step += 1;
            }
        }
    }

    let _ = pc.close();
    flush_outbound(&mut pc, &socket).await;
    http_delete(addr, &location).await;
}

enum WhepVideoReceiver {
    H264(H264RtpDepacketizer),
    H265(H265RtpDepacketizer),
    Av1(Av1RtpDepacketizer),
}

async fn run_whep(url: &str, min_video_aus: usize, min_opus_pkts: usize) {
    let (addr, path) = parse_http_url(url);
    let (socket, local_addr) = bind_client_udp_for(addr).await;
    let mut pc = build_client_pc(false);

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

    let (status, location, answer_sdp) = http_post_sdp(addr, &path, &offer_sdp).await;
    assert_eq!(
        status, 201,
        "WHEP POST failed with status {status}: {answer_sdp}"
    );
    pc.set_remote_description(
        Instant::now(),
        RTCSessionDescription::answer(answer_sdp).unwrap(),
    )
    .unwrap();

    let ring = GopRingBuffer::new(64);
    let mut saw_keyframe = false;
    let mut opus_count = 0usize;
    let mut max_pcm_peak = 0usize;
    let mut video_mime_seen = String::from("none");

    let mut track_receivers: HashMap<MediaStreamTrackId, RTCRtpReceiverId> = HashMap::new();
    let mut video_depkts: HashMap<MediaStreamTrackId, WhepVideoReceiver> = HashMap::new();
    let mut opus_dec = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
    let mut pcm_out = vec![0i16; 5760 * 2];
    let mut slab = BytesMut::with_capacity(32 * 1024);
    let deadline = Instant::now() + Duration::from_secs(12);

    while (ring.in_frames.load(Ordering::Relaxed) as usize) < min_video_aus
        || opus_count < min_opus_pkts
        || !saw_keyframe
    {
        flush_outbound(&mut pc, &socket).await;

        while let Some(ev) = pc.poll_event() {
            match ev {
                RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                    track_receivers.insert(init.track_id, init.receiver_id);
                }
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed,
                ) => {
                    panic!("WHEP client PeerConnection failed before completing media probe");
                }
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
                    video_mime_seen.clone_from(&mime);
                    let depkt = video_depkts.entry(track_id).or_insert_with(|| {
                        if mime == "video/av1" {
                            WhepVideoReceiver::Av1(Av1RtpDepacketizer::new(90_000))
                        } else if mime == "video/h265" || mime == "video/hevc" {
                            WhepVideoReceiver::H265(H265RtpDepacketizer::new(90_000))
                        } else {
                            WhepVideoReceiver::H264(H264RtpDepacketizer::new(90_000))
                        }
                    });
                    let prev = ring.in_frames.load(Ordering::Relaxed);
                    match depkt {
                        WhepVideoReceiver::H264(d) => d.push_rtp(&pkt, &ring),
                        WhepVideoReceiver::H265(d) => d.push_rtp(&pkt, &ring),
                        WhepVideoReceiver::Av1(d) => d.push_rtp(&pkt, &ring),
                    }
                    if ring.in_frames.load(Ordering::Relaxed) > prev
                        && ring.tracks.load().video.is_some()
                    {
                        saw_keyframe = true;
                    }
                } else if mime == "audio/opus" {
                    if let Ok(opkt) = OpusPacket::try_from(pkt.payload.as_ref()) {
                        let sig = MutSignals::try_from(pcm_out.as_mut_slice()).unwrap();
                        if let Ok(n) = opus_dec.decode(Some(opkt), sig, false) {
                            let m = pcm_out[..n * 2]
                                .iter()
                                .map(|s| s.unsigned_abs() as usize)
                                .max()
                                .unwrap_or(0);
                            max_pcm_peak = max_pcm_peak.max(m);
                            opus_count += 1;
                        }
                    }
                }
            }
        }

        if (ring.in_frames.load(Ordering::Relaxed) as usize) >= min_video_aus
            && opus_count >= min_opus_pkts
            && saw_keyframe
        {
            break;
        }

        let now = Instant::now();
        if now >= deadline {
            panic!(
                "WHEP probe timed out: video_aus={}, saw_keyframe={}, opus_pkts={}, pcm_peak={}",
                ring.in_frames.load(Ordering::Relaxed),
                saw_keyframe,
                opus_count,
                max_pcm_peak
            );
        }

        let next_to = pc.poll_timeout().unwrap_or(deadline).min(deadline);
        if next_to <= now {
            pc.handle_timeout(now).unwrap();
            continue;
        }

        if slab.capacity() - slab.len() < 2048 {
            slab.reserve(32 * 1024);
        }
        tokio::select! {
            biased;
            res = socket.recv_buf_from(&mut slab) => {
                let (n, peer_addr) = res.unwrap();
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
                pc.handle_timeout(Instant::now()).unwrap();
            }
        }
    }

    assert!(
        max_pcm_peak > 500,
        "expected non-silent decoded Opus audio waveform, got peak={max_pcm_peak}"
    );
    println!(
        "WHEP_OK codec={} video_aus={} opus_pkts={} pcm_peak={}",
        video_mime_seen,
        ring.in_frames.load(Ordering::Relaxed),
        opus_count,
        max_pcm_peak
    );

    let _ = pc.close();
    flush_outbound(&mut pc, &socket).await;
    http_delete(addr, &location).await;
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("whip") => {
            let url = &args[2];
            let h264_file = &args[3];
            let dur: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(20);
            run_whip_common(url, h264_file, dur, false).await;
        }
        Some("whip-av1") => {
            let url = &args[2];
            let ivf_file = &args[3];
            let dur: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(20);
            run_whip_common(url, ivf_file, dur, true).await;
        }
        Some("whep") => {
            let url = &args[2];
            let min_v: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(8);
            let min_a: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(15);
            run_whep(url, min_v, min_a).await;
        }
        _ => {
            eprintln!("Usage:\n  whip_whep_probe whip <url> <h264_file> [duration_secs]\n  whip_whep_probe whip-av1 <url> <ivf_file> [duration_secs]\n  whip_whep_probe whep <url> [min_video_aus] [min_opus_pkts]");
            std::process::exit(2);
        }
    }
}
