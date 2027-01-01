//! Lightweight native async RTSP/TCP (interleaved `$`) subscriber probe & multi-client load generator.
//!
//! Usage:
//!   # Single-client RTSP/TCP playback sanity check:
//!   rtsp_probe play rtsp://127.0.0.1:5544/live/test [min_rtp_pkts]
//!
//!   # Multi-client RTSP/TCP load test (supports optional `{i}` placeholder in URL):
//!   rtsp_probe play-load rtsp://10.0.0.10:5544/live/bench 200 60 10

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn parse_rtsp_url(raw: &str) -> Result<(SocketAddr, String), String> {
    let rest = raw
        .strip_prefix("rtsp://")
        .ok_or_else(|| format!("expected rtsp:// URL, got '{raw}'"))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };
    let addr: SocketAddr = if host_port.contains(':') {
        host_port
            .parse()
            .map_err(|e| format!("invalid host:port '{host_port}': {e}"))?
    } else {
        format!("{host_port}:554")
            .parse()
            .map_err(|e| format!("invalid host '{host_port}': {e}"))?
    };
    Ok((addr, format!("rtsp://{addr}{path}")))
}

struct RtspResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RtspResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn read_rtsp_response(
    sock: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<RtspResp, String> {
    loop {
        // Skip any interleaved '$' frames that arrive before an RTSP text response
        while !buf.is_empty() && buf[0] == b'$' {
            if buf.len() < 4 {
                break;
            }
            let frame_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if buf.len() < 4 + frame_len {
                break;
            }
            buf.drain(..4 + frame_len);
        }

        if buf.is_empty() || buf[0] != b'$' {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head_str = String::from_utf8_lossy(&buf[..pos]).into_owned();
                let mut lines = head_str.lines();
                let status_line = lines.next().ok_or("empty RTSP response")?;
                let status: u16 = status_line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| format!("malformed RTSP status line: {status_line}"))?;

                let mut headers = Vec::new();
                let mut content_len = 0usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim().to_owned();
                        let val = v.trim().to_owned();
                        if key.eq_ignore_ascii_case("content-length") {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.push((key, val));
                    }
                }

                let total_needed = pos + 4 + content_len;
                while buf.len() < total_needed {
                    let mut tmp = [0u8; 4096];
                    let n = sock
                        .read(&mut tmp)
                        .await
                        .map_err(|e| format!("read body error: {e}"))?;
                    if n == 0 {
                        return Err("EOF while reading RTSP response body".to_owned());
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = String::from_utf8_lossy(&buf[pos + 4..total_needed]).into_owned();
                buf.drain(..total_needed);
                return Ok(RtspResp {
                    status,
                    headers,
                    body,
                });
            }
        }

        let mut tmp = [0u8; 4096];
        let n = sock
            .read(&mut tmp)
            .await
            .map_err(|e| format!("read error: {e}"))?;
        if n == 0 {
            return Err("EOF waiting for RTSP response".to_owned());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn extract_sdp_track_controls(sdp: &str, base_url: &str) -> Vec<String> {
    let base = base_url.trim_end_matches('/');
    let mut tracks = Vec::new();
    let mut in_media = false;
    let mut current_ctrl: Option<String> = None;

    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        if line.starts_with("m=") {
            if in_media {
                let ctrl = current_ctrl
                    .take()
                    .unwrap_or_else(|| format!("trackID={}", tracks.len()));
                tracks.push(resolve_control_uri(base, &ctrl));
            }
            in_media = true;
            current_ctrl = None;
        } else if in_media {
            if let Some(rest) = line.strip_prefix("a=control:") {
                let val = rest.trim();
                if !val.is_empty() && val != "*" {
                    current_ctrl = Some(val.to_owned());
                }
            }
        }
    }
    if in_media {
        let ctrl = current_ctrl.unwrap_or_else(|| format!("trackID={}", tracks.len()));
        tracks.push(resolve_control_uri(base, &ctrl));
    }
    tracks
}

fn resolve_control_uri(base_no_slash: &str, ctrl: &str) -> String {
    if ctrl.starts_with("rtsp://") {
        ctrl.to_owned()
    } else {
        format!("{base_no_slash}/{}", ctrl.trim_start_matches('/'))
    }
}

async fn handshake_rtsp_tcp_play(
    addr: SocketAddr,
    canon_url: &str,
) -> Result<(TcpStream, Vec<u8>, Option<String>), String> {
    let mut sock = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("connect {addr} failed: {e}"))?;
    let _ = sock.set_nodelay(true);
    let mut buf = Vec::with_capacity(8192);
    let mut cseq = 1u32;

    // 1. OPTIONS
    let req_opt = format!(
        "OPTIONS {canon_url} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: xiu-rtsp-probe/1.0\r\n\r\n"
    );
    cseq += 1;
    sock.write_all(req_opt.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let resp_opt = read_rtsp_response(&mut sock, &mut buf).await?;
    if resp_opt.status != 200 {
        return Err(format!("OPTIONS status {}", resp_opt.status));
    }

    // 2. DESCRIBE
    let req_desc = format!(
        "DESCRIBE {canon_url} RTSP/1.0\r\nCSeq: {cseq}\r\nAccept: application/sdp\r\nUser-Agent: xiu-rtsp-probe/1.0\r\n\r\n"
    );
    cseq += 1;
    sock.write_all(req_desc.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let resp_desc = read_rtsp_response(&mut sock, &mut buf).await?;
    if resp_desc.status != 200 {
        return Err(format!("DESCRIBE status {}", resp_desc.status));
    }
    let content_base = resp_desc
        .header("Content-Base")
        .or_else(|| resp_desc.header("Content-Location"))
        .unwrap_or(canon_url);
    let controls = extract_sdp_track_controls(&resp_desc.body, content_base);
    if controls.is_empty() {
        return Err("SDP contained no media tracks".to_owned());
    }

    // 3. SETUP each media track with TCP interleaved channels (0-1, 2-3, ...)
    let mut session_id: Option<String> = None;
    for (idx, ctrl_uri) in controls.iter().enumerate() {
        let rtp_ch = idx * 2;
        let rtcp_ch = rtp_ch + 1;
        let sess_hdr = match &session_id {
            Some(sid) => format!("Session: {sid}\r\n"),
            None => String::new(),
        };
        let req_setup = format!(
            "SETUP {ctrl_uri} RTSP/1.0\r\nCSeq: {cseq}\r\nTransport: RTP/AVP/TCP;unicast;interleaved={rtp_ch}-{rtcp_ch}\r\n{sess_hdr}User-Agent: xiu-rtsp-probe/1.0\r\n\r\n"
        );
        cseq += 1;
        sock.write_all(req_setup.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let resp_setup = read_rtsp_response(&mut sock, &mut buf).await?;
        if resp_setup.status != 200 {
            return Err(format!("SETUP({ctrl_uri}) status {}", resp_setup.status));
        }
        if session_id.is_none() {
            if let Some(raw_sid) = resp_setup.header("Session") {
                let clean = raw_sid.split(';').next().unwrap_or(raw_sid).trim();
                if !clean.is_empty() {
                    session_id = Some(clean.to_owned());
                }
            }
        }
    }

    // 4. PLAY
    let sess_hdr = match &session_id {
        Some(sid) => format!("Session: {sid}\r\n"),
        None => String::new(),
    };
    let req_play = format!(
        "PLAY {canon_url} RTSP/1.0\r\nCSeq: {cseq}\r\n{sess_hdr}Range: npt=0.000-\r\nUser-Agent: xiu-rtsp-probe/1.0\r\n\r\n"
    );
    sock.write_all(req_play.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let resp_play = read_rtsp_response(&mut sock, &mut buf).await?;
    if resp_play.status != 200 {
        return Err(format!("PLAY status {}", resp_play.status));
    }

    Ok((sock, buf, session_id))
}

fn percentile_f64(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len().saturating_sub(1) as f64)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

async fn run_play_single(raw_url: &str, min_pkts: usize) {
    let (addr, canon_url) = parse_rtsp_url(raw_url).expect("invalid rtsp URL");
    let t0 = Instant::now();
    let (mut sock, mut buf, session_id) = tokio::time::timeout(
        Duration::from_secs(8),
        handshake_rtsp_tcp_play(addr, &canon_url),
    )
    .await
    .expect("RTSP handshake timed out")
    .expect("RTSP handshake failed");

    let mut rtp_pkts = 0usize;
    let mut rtp_bytes = 0usize;
    let mut ttff_ms = None;
    let mut tmp = [0u8; 8192];

    tokio::time::timeout(Duration::from_secs(12), async {
        while rtp_pkts < min_pkts {
            while buf.len() >= 4 {
                if buf[0] != b'$' {
                    if let Some(pos) = buf.iter().position(|&b| b == b'$') {
                        buf.drain(..pos);
                        continue;
                    }
                    buf.clear();
                    break;
                }
                let ch = buf[1];
                let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                if buf.len() < 4 + len {
                    break;
                }
                if ch % 2 == 0 {
                    if ttff_ms.is_none() {
                        ttff_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                    }
                    rtp_pkts += 1;
                    rtp_bytes += len;
                }
                buf.drain(..4 + len);
            }
            if rtp_pkts >= min_pkts {
                break;
            }
            let n = sock.read(&mut tmp).await.expect("socket read failed");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    })
    .await
    .expect("timed out collecting RTSP interleaved RTP packets");

    if let Some(sid) = session_id {
        let td = format!("TEARDOWN {canon_url} RTSP/1.0\r\nCSeq: 99\r\nSession: {sid}\r\n\r\n");
        let _ = sock.write_all(td.as_bytes()).await;
    }
    println!(
        "RTSP_OK rtp_pkts={rtp_pkts} rtp_bytes={rtp_bytes} ttff_ms={:.2}",
        ttff_ms.unwrap_or(0.0)
    );
}

async fn run_play_load(url_tpl: &str, conns: usize, duration_secs: u64, ramp_ms: u64) {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let rtp_pkts = Arc::new(AtomicU64::new(0));
    let total_bytes = Arc::new(AtomicU64::new(0));
    let ttff_samples = Arc::new(Mutex::new(Vec::<f64>::with_capacity(conns)));

    let mut handles = Vec::with_capacity(conns);
    for idx in 1..=conns {
        let raw_url = if url_tpl.contains("{i}") {
            url_tpl.replace("{i}", &idx.to_string())
        } else {
            url_tpl.to_owned()
        };
        let (addr, canon_url) = match parse_rtsp_url(&raw_url) {
            Ok(v) => v,
            Err(_) => {
                failed.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };

        let mut rx_stop = stop_rx.clone();
        let connected = Arc::clone(&connected);
        let failed = Arc::clone(&failed);
        let rtp_pkts = Arc::clone(&rtp_pkts);
        let total_bytes = Arc::clone(&total_bytes);
        let ttff_samples = Arc::clone(&ttff_samples);

        handles.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let hs = tokio::time::timeout(
                Duration::from_secs(8),
                handshake_rtsp_tcp_play(addr, &canon_url),
            )
            .await;
            let Ok(Ok((mut sock, mut buf, session_id))) = hs else {
                failed.fetch_add(1, Ordering::Relaxed);
                return;
            };
            connected.fetch_add(1, Ordering::Relaxed);

            let mut got_first = false;
            let mut tmp = [0u8; 16384];

            loop {
                while buf.len() >= 4 {
                    if buf[0] != b'$' {
                        if let Some(pos) = buf.iter().position(|&b| b == b'$') {
                            buf.drain(..pos);
                            continue;
                        }
                        buf.clear();
                        break;
                    }
                    let ch = buf[1];
                    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                    if buf.len() < 4 + len {
                        break;
                    }
                    if ch % 2 == 0 {
                        if !got_first {
                            got_first = true;
                            let ms = t0.elapsed().as_secs_f64() * 1000.0;
                            if let Ok(mut g) = ttff_samples.lock() {
                                g.push(ms);
                            }
                        }
                        rtp_pkts.fetch_add(1, Ordering::Relaxed);
                        total_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    }
                    buf.drain(..4 + len);
                }

                tokio::select! {
                    biased;
                    _ = rx_stop.changed() => {
                        if *rx_stop.borrow() {
                            break;
                        }
                    }
                    res = sock.read(&mut tmp) => {
                        match res {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                }
            }

            if let Some(sid) = session_id {
                let td =
                    format!("TEARDOWN {canon_url} RTSP/1.0\r\nCSeq: 99\r\nSession: {sid}\r\n\r\n");
                let _ = sock.write_all(td.as_bytes()).await;
            }
        }));

        if ramp_ms > 0 {
            tokio::time::sleep(Duration::from_millis(ramp_ms)).await;
        }
    }

    tokio::time::sleep(Duration::from_secs(duration_secs)).await;
    let _ = stop_tx.send(true);
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }

    let mut ttff = ttff_samples.lock().unwrap().clone();
    ttff.sort_by(|a, b| a.total_cmp(b));
    let mb = total_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    println!(
        "RTSP_LOAD_SUMMARY conns={} connected={} failed={} ttff_samples={} ttff_p50_ms={:.2} ttff_p95_ms={:.2} ttff_p99_ms={:.2} rtp_pkts={} total_mb={:.2}",
        conns,
        connected.load(Ordering::Relaxed),
        failed.load(Ordering::Relaxed),
        ttff.len(),
        percentile_f64(&ttff, 50.0),
        percentile_f64(&ttff, 95.0),
        percentile_f64(&ttff, 99.0),
        rtp_pkts.load(Ordering::Relaxed),
        mb
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("play") if args.len() >= 3 => {
            let url = &args[2];
            let min_pkts: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
            run_play_single(url, min_pkts).await;
        }
        Some("play-load") if args.len() >= 4 => {
            let url = &args[2];
            let conns: usize = args[3].parse().expect("invalid conns");
            let dur: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(60);
            let ramp_ms: u64 = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(10);
            run_play_load(url, conns, dur, ramp_ms).await;
        }
        _ => {
            eprintln!(
                "Usage:\n  rtsp_probe play <rtsp://host:port/app/stream> [min_rtp_pkts]\n  rtsp_probe play-load <rtsp://host:port/app/stream> <conns> [duration_secs] [ramp_ms]"
            );
            std::process::exit(2);
        }
    }
}
