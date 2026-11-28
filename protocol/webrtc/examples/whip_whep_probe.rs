//! Standalone WebRTC WHIP publisher / WHEP subscriber probe for E2E cross-protocol smoke tests.
//!
//! Usage:
//! - Publish H.264 Annex-B file + live 48 kHz Opus 440 Hz tone via WHIP:
//!   `whip_whep_probe whip <http://host:port/whip?app=live&stream=test> <sample.h264> <duration_secs>`
//! - Subscribe via WHEP and verify real SRTP H.264 IDR + decoded Opus waveform:
//!   `whip_whep_probe whep <http://host:port/whep?app=live&stream=test> <min_video_aus> <min_opus_pkts>`

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use audiopus::coder::{Decoder as OpusDecoder, Encoder as OpusEncoder};
use audiopus::packet::Packet as OpusPacket;
use audiopus::{Application, Channels, MutSignals, SampleRate};
use bytes::Bytes;
use smallvec::SmallVec;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS};
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp::packet::Packet as RtpPacket;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};

use xiu_core::ring::GopRingBuffer;
use xwebrtc::install_default_crypto_provider;
use xwebrtc::rtp::{H264RtpDepacketizer, WebRtcRtpPacketizer};

fn parse_http_url(url: &str) -> (SocketAddr, String) {
    let rest = url.strip_prefix("http://").expect("expected http:// url");
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };
    let addr: SocketAddr = host_port.parse().expect("expected ip:port in url");
    (addr, path)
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

fn build_api() -> webrtc::api::API {
    install_default_crypto_provider();
    let mut m = MediaEngine::default();
    m.register_default_codecs().unwrap();
    let registry = register_default_interceptors(Registry::new(), &mut m).unwrap();
    APIBuilder::new()
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .build()
}

async fn run_whip(url: &str, h264_file: &str, duration_secs: u64) {
    let (addr, path) = parse_http_url(url);
    let raw_h264 = std::fs::read(h264_file).expect("failed to read h264 file");
    let aus = split_annexb_access_units(&raw_h264);
    assert!(
        !aus.is_empty(),
        "no H.264 access units found in {h264_file}"
    );

    let api = build_api();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let v_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "probe-whip".to_owned(),
    ));
    let a_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            ..Default::default()
        },
        "audio".to_owned(),
        "probe-whip".to_owned(),
    ));

    let v_sender = pc
        .add_track(Arc::clone(&v_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();
    let a_sender = pc
        .add_track(Arc::clone(&a_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();
    tokio::spawn(async move {
        let mut b = [0u8; 1500];
        while v_sender.read(&mut b).await.is_ok() {}
    });
    tokio::spawn(async move {
        let mut b = [0u8; 1500];
        while a_sender.read(&mut b).await.is_ok() {}
    });

    let (conn_tx, conn_rx) = tokio::sync::oneshot::channel();
    let conn_slot = Arc::new(parking_lot::Mutex::new(Some(conn_tx)));
    pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
        if s == RTCPeerConnectionState::Connected {
            if let Some(tx) = conn_slot.lock().take() {
                let _ = tx.send(());
            }
        }
        Box::pin(async {})
    }));

    let offer = pc.create_offer(None).await.unwrap();
    let mut gather = pc.gathering_complete_promise().await;
    pc.set_local_description(offer).await.unwrap();
    let _ = gather.recv().await;
    let offer_sdp = pc.local_description().await.unwrap().sdp;

    let (status, location, answer_sdp) = http_post_sdp(addr, &path, &offer_sdp).await;
    assert_eq!(
        status, 201,
        "WHIP POST failed with status {status}: {answer_sdp}"
    );
    pc.set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), conn_rx)
        .await
        .expect("WHIP DTLS handshake timed out")
        .unwrap();
    println!("WHIP_CONNECTED location={location}");

    let opus_enc =
        OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio).unwrap();
    let mut packetizer = WebRtcRtpPacketizer::new(1000, 2000);
    let mut rtp_pkts: SmallVec<[RtpPacket; 16]> = SmallVec::new();
    let mut pcm = vec![0i16; 960 * 2];
    let mut opus_buf = vec![0u8; 1500];

    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let total_ticks = duration_secs * 50; // 20 ms per tick
    let mut au_idx = 0usize;
    let mut next_video_us = 0u64;

    for step in 0..total_ticks {
        tick.tick().await;
        let cur_us = step * 20_000;

        // 48 kHz Opus packet every 20 ms
        for s in 0..960 {
            let sample_idx = (step as usize) * 960 + s;
            let phase = (sample_idx as f64) * 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;
            let val = (phase.sin() * 12_000.0) as i16;
            pcm[s * 2] = val;
            pcm[s * 2 + 1] = val;
        }
        let n = opus_enc.encode(&pcm, &mut opus_buf).unwrap();
        if let Some(apkt) =
            packetizer.pack_opus(&Bytes::copy_from_slice(&opus_buf[..n]), (step as u32) * 960)
        {
            if a_track.write_rtp(&apkt).await.is_err() {
                break;
            }
        }

        // 15 fps H.264 video (~66_667 us per AU)
        if cur_us >= next_video_us {
            let units = &aus[au_idx % aus.len()];
            let is_key = units.iter().any(|u| (u[0] & 0x1F) == 5);
            let ts_90k = ((cur_us * 90_000) / 1_000_000) as u32;
            rtp_pkts.clear();
            packetizer.pack_h264(units, is_key, None, ts_90k, &mut rtp_pkts);
            for pkt in &rtp_pkts {
                if v_track.write_rtp(pkt).await.is_err() {
                    break;
                }
            }
            au_idx += 1;
            next_video_us += 66_667;
        }
    }

    http_delete(addr, &location).await;
    let _ = pc.close().await;
}

async fn run_whep(url: &str, min_video_aus: usize, min_opus_pkts: usize) {
    let (addr, path) = parse_http_url(url);
    let api = build_api();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );

    for kind in [RTPCodecType::Video, RTPCodecType::Audio] {
        pc.add_transceiver_from_kind(
            kind,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: Vec::new(),
            }),
        )
        .await
        .unwrap();
    }

    let ring = GopRingBuffer::new(64);
    let saw_keyframe = Arc::new(AtomicBool::new(false));
    let opus_count = Arc::new(AtomicUsize::new(0));
    let max_pcm_peak = Arc::new(AtomicUsize::new(0));

    let ring_v = Arc::clone(&ring);
    let key_flag = Arc::clone(&saw_keyframe);
    let oc = Arc::clone(&opus_count);
    let peak = Arc::clone(&max_pcm_peak);

    pc.on_track(Box::new(move |track, _, _| {
        let is_video = track
            .codec()
            .capability
            .mime_type
            .to_ascii_lowercase()
            .starts_with("video/");
        let rv = Arc::clone(&ring_v);
        let kf = Arc::clone(&key_flag);
        let oc2 = Arc::clone(&oc);
        let pk2 = Arc::clone(&peak);
        tokio::spawn(async move {
            if is_video {
                let mut depkt = H264RtpDepacketizer::new(90_000);
                while let Ok((pkt, _)) = track.read_rtp().await {
                    let prev = rv.in_frames.load(Ordering::Relaxed);
                    depkt.push_rtp(&pkt, &rv);
                    if rv.in_frames.load(Ordering::Relaxed) > prev
                        && rv.tracks.load().video.is_some()
                    {
                        kf.store(true, Ordering::Relaxed);
                    }
                }
            } else {
                let mut dec = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
                let mut pcm_out = vec![0i16; 5760 * 2];
                while let Ok((pkt, _)) = track.read_rtp().await {
                    if let Ok(opkt) = OpusPacket::try_from(pkt.payload.as_ref()) {
                        let sig = MutSignals::try_from(pcm_out.as_mut_slice()).unwrap();
                        if let Ok(n) = dec.decode(Some(opkt), sig, false) {
                            let m = pcm_out[..n * 2]
                                .iter()
                                .map(|s| s.unsigned_abs() as usize)
                                .max()
                                .unwrap_or(0);
                            pk2.fetch_max(m, Ordering::Relaxed);
                            oc2.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });
        Box::pin(async {})
    }));

    let offer = pc.create_offer(None).await.unwrap();
    let mut gather = pc.gathering_complete_promise().await;
    pc.set_local_description(offer).await.unwrap();
    let _ = gather.recv().await;
    let offer_sdp = pc.local_description().await.unwrap().sdp;

    let (status, location, answer_sdp) = http_post_sdp(addr, &path, &offer_sdp).await;
    assert_eq!(
        status, 201,
        "WHEP POST failed with status {status}: {answer_sdp}"
    );
    pc.set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(12), async {
        while (ring.in_frames.load(Ordering::Relaxed) as usize) < min_video_aus
            || opus_count.load(Ordering::Relaxed) < min_opus_pkts
            || !saw_keyframe.load(Ordering::Relaxed)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "WHEP probe timed out: video_aus={}, saw_keyframe={}, opus_pkts={}, pcm_peak={}",
            ring.in_frames.load(Ordering::Relaxed),
            saw_keyframe.load(Ordering::Relaxed),
            opus_count.load(Ordering::Relaxed),
            max_pcm_peak.load(Ordering::Relaxed)
        )
    });

    let peak_val = max_pcm_peak.load(Ordering::Relaxed);
    assert!(
        peak_val > 500,
        "expected non-silent decoded Opus audio waveform, got peak={peak_val}"
    );
    println!(
        "WHEP_OK video_aus={} opus_pkts={} pcm_peak={}",
        ring.in_frames.load(Ordering::Relaxed),
        opus_count.load(Ordering::Relaxed),
        peak_val
    );

    http_delete(addr, &location).await;
    let _ = pc.close().await;
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("whip") => {
            let url = &args[2];
            let h264_file = &args[3];
            let dur: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(20);
            run_whip(url, h264_file, dur).await;
        }
        Some("whep") => {
            let url = &args[2];
            let min_v: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(8);
            let min_a: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(15);
            run_whep(url, min_v, min_a).await;
        }
        _ => {
            eprintln!("Usage:\n  whip_whep_probe whip <url> <h264_file> [duration_secs]\n  whip_whep_probe whep <url> [min_video_aus] [min_opus_pkts]");
            std::process::exit(2);
        }
    }
}
