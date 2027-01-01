//! Native lightweight SRT Caller probe (`publish` / `play` MPEG-TS over HSv5 + Live ARQ + optional AES-CTR).
//!
//! Examples:
//!   # Push synthetic H.264+AAC MPEG-TS stream to a running SrtServer:
//!   cargo run -p xsrt --example srt_probe -- --mode publish --addr 127.0.0.1:9000 --streamid "#!::r=live/test,m=publish"
//!
//!   # Pipe FFmpeg MPEG-TS output into SrtServer:
//!   ffmpeg -re -f lavfi -i testsrc=size=320x240:rate=25 -c:v libx264 -f mpegts - | \
//!     cargo run -p xsrt --example srt_probe -- --mode publish --addr 127.0.0.1:9000 --streamid publish:live/test --input -
//!
//!   # Pull MPEG-TS stream from SrtServer and verify elementary stream packets (or pipe to stdout with `--output -`):
//!   cargo run -p xsrt --example srt_probe -- --mode play --addr 127.0.0.1:9000 --streamid play:live/test --min-es-frames 10

use std::env;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use xiu_codec::aac::{aac_lc_audio_specific_config, adts_frame};
use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME};
use xmpegts::demux::{DemuxedEsPacket, TsDemuxer};
use xmpegts::ts::TsMuxer;
use xsrt::config::{DEFAULT_LATENCY_MS, TS_PACKET_SIZE};
use xsrt::conn::SrtConnection;
use xsrt::crypto::KeySize;
use xsrt::errors::SrtError;
use xsrt::streamid::SrtStreamMode;

struct ProbeArgs {
    mode: SrtStreamMode,
    addr: SocketAddr,
    stream_id: String,
    latency_ms: u16,
    passphrase: Option<(String, KeySize)>,
    input: String,
    output: Option<String>,
    frames: usize,
    pace_ms: u64,
    duration_ms: Option<u64>,
    min_es_frames: Option<usize>,
    conns: usize,
    ramp_ms: u64,
}

fn print_usage() {
    eprintln!(
        "Usage: srt_probe [OPTIONS]\n\
         Options:\n\
         \x20 --mode <publish|play>       Caller stream mode (default: publish)\n\
         \x20 --addr <ip:port>            Remote SRT listener address (default: 127.0.0.1:9000)\n\
         \x20 --streamid <sid>            SRT StreamID (default: #!::r=live/test,m=publish|request)\n\
         \x20 --latency-ms <ms>           TSBPD latency in ms (default: 120)\n\
         \x20 --passphrase <secret>       10..=79 byte passphrase for AES-CTR encryption\n\
         \x20 --pbkeylen <16|24|32>       AES key length in bytes (default: 16)\n\
         \x20 --input <-|path|synthetic>  Publish input source (default: synthetic)\n\
         \x20 --output <-|path>           Play output destination ('-' for stdout; omit to demux & verify)\n\
         \x20 --frames <n>                Synthetic video frame count (default: 50)\n\
         \x20 --pace-ms <ms>              Inter-frame pacing in ms for synthetic/file input (default: 10)\n\
         \x20 --duration-ms <ms>          Max play duration before clean exit\n\
         \x20 --min-es-frames <n>         Exit play cleanly once >= n demuxed ES packets arrive\n\
         \x20 --conns <n>                 Concurrent play clients in one process (default: 1)\n\
         \x20 --ramp-ms <ms>              Pacing delay between concurrent play clients (default: 5)"
    );
}

fn parse_args() -> Result<ProbeArgs, String> {
    let mut mode: Option<SrtStreamMode> = None;
    let mut addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();
    let mut stream_id: Option<String> = None;
    let mut latency_ms: u16 = DEFAULT_LATENCY_MS;
    let mut passphrase_raw: Option<String> = None;
    let mut pbkeylen: KeySize = KeySize::Aes128;
    let mut input = "synthetic".to_string();
    let mut output: Option<String> = None;
    let mut frames: usize = 50;
    let mut pace_ms: u64 = 10;
    let mut duration_ms: Option<u64> = None;
    let mut min_es_frames: Option<usize> = None;
    let mut conns: usize = 1;
    let mut ramp_ms: u64 = 5;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--mode" => {
                let val = args.next().ok_or("missing value for --mode")?;
                mode = Some(match val.as_str() {
                    "publish" | "push" => SrtStreamMode::Publish,
                    "play" | "pull" | "request" => SrtStreamMode::Play,
                    other => return Err(format!("unsupported --mode '{other}'")),
                });
            }
            "--addr" => {
                let val = args.next().ok_or("missing value for --addr")?;
                let stripped = val.strip_prefix("srt://").unwrap_or(&val);
                addr = stripped
                    .parse()
                    .map_err(|e| format!("invalid --addr '{val}': {e}"))?;
            }
            "--streamid" => {
                stream_id = Some(args.next().ok_or("missing value for --streamid")?);
            }
            "--latency-ms" => {
                let val = args.next().ok_or("missing value for --latency-ms")?;
                latency_ms = val
                    .parse()
                    .map_err(|e| format!("invalid --latency-ms '{val}': {e}"))?;
            }
            "--passphrase" => {
                passphrase_raw = Some(args.next().ok_or("missing value for --passphrase")?);
            }
            "--pbkeylen" => {
                let val = args.next().ok_or("missing value for --pbkeylen")?;
                let bytes: usize = val
                    .parse()
                    .map_err(|e| format!("invalid --pbkeylen '{val}': {e}"))?;
                pbkeylen =
                    KeySize::from_bytes(bytes).map_err(|e| format!("invalid --pbkeylen: {e}"))?;
            }
            "--input" => {
                input = args.next().ok_or("missing value for --input")?;
            }
            "--output" => {
                output = Some(args.next().ok_or("missing value for --output")?);
            }
            "--frames" => {
                let val = args.next().ok_or("missing value for --frames")?;
                frames = val
                    .parse()
                    .map_err(|e| format!("invalid --frames '{val}': {e}"))?;
            }
            "--pace-ms" => {
                let val = args.next().ok_or("missing value for --pace-ms")?;
                pace_ms = val
                    .parse()
                    .map_err(|e| format!("invalid --pace-ms '{val}': {e}"))?;
            }
            "--duration-ms" => {
                let val = args.next().ok_or("missing value for --duration-ms")?;
                duration_ms = Some(
                    val.parse()
                        .map_err(|e| format!("invalid --duration-ms '{val}': {e}"))?,
                );
            }
            "--min-es-frames" => {
                let val = args.next().ok_or("missing value for --min-es-frames")?;
                min_es_frames = Some(
                    val.parse()
                        .map_err(|e| format!("invalid --min-es-frames '{val}': {e}"))?,
                );
            }
            "--conns" => {
                let val = args.next().ok_or("missing value for --conns")?;
                conns = val
                    .parse()
                    .map_err(|e| format!("invalid --conns '{val}': {e}"))?;
                if conns == 0 {
                    return Err("--conns must be >= 1".to_string());
                }
            }
            "--ramp-ms" => {
                let val = args.next().ok_or("missing value for --ramp-ms")?;
                ramp_ms = val
                    .parse()
                    .map_err(|e| format!("invalid --ramp-ms '{val}': {e}"))?;
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }

    let resolved_mode = mode.unwrap_or(SrtStreamMode::Publish);
    let resolved_sid = stream_id.unwrap_or_else(|| match resolved_mode {
        SrtStreamMode::Publish => "#!::r=live/test,m=publish".to_string(),
        SrtStreamMode::Play => "#!::r=live/test,m=request".to_string(),
    });
    let passphrase = passphrase_raw.map(|p| (p, pbkeylen));

    Ok(ProbeArgs {
        mode: resolved_mode,
        addr,
        stream_id: resolved_sid,
        latency_ms,
        passphrase,
        input,
        output,
        frames,
        pace_ms,
        duration_ms,
        min_es_frames,
        conns,
        ramp_ms,
    })
}

async fn send_ts_buffer(conn: &SrtConnection, ts_bytes: &[u8]) -> Result<usize, SrtError> {
    let max_chunk = conn.max_ts_payload_size;
    let aligned_len = (ts_bytes.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
    let mut sent = 0usize;
    let mut off = 0usize;
    while off < aligned_len {
        let end = (off + max_chunk).min(aligned_len);
        conn.send_data(
            conn.elapsed_us(),
            Bytes::copy_from_slice(&ts_bytes[off..end]),
        )
        .await?;
        sent += end - off;
        off = end;
    }
    Ok(sent)
}

async fn run_publish(args: ProbeArgs, mut conn: SrtConnection) -> Result<(), SrtError> {
    let mut total_bytes = 0usize;

    if args.input == "-" || args.input == "stdin" {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(64);
        tokio::task::spawn_blocking(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 4096];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx
                            .blocking_send(Ok(Bytes::copy_from_slice(&buf[..n])))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut staging = BytesMut::with_capacity(8192);
        let mut peer_closed = false;
        loop {
            tokio::select! {
                biased;
                incoming = conn.recv_data() => {
                    if incoming.is_none() {
                        peer_closed = true;
                        break;
                    }
                }
                chunk_opt = rx.recv() => {
                    let Some(chunk_res) = chunk_opt else {
                        break;
                    };
                    let data = chunk_res?;
                    staging.extend_from_slice(&data);
                    while staging.len() >= TS_PACKET_SIZE {
                        let max_pkts = (conn.max_ts_payload_size / TS_PACKET_SIZE).max(1);
                        let take_pkts = (staging.len() / TS_PACKET_SIZE).min(max_pkts);
                        let chunk = staging.split_to(take_pkts * TS_PACKET_SIZE).freeze();
                        total_bytes += chunk.len();
                        match conn.send_data(conn.elapsed_us(), chunk).await {
                            Ok(()) => {}
                            Err(SrtError::ConnectionClosed) => {
                                peer_closed = true;
                                break;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    if peer_closed {
                        break;
                    }
                }
            }
        }
        if !peer_closed {
            let rem = (staging.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
            if rem > 0 {
                let chunk = staging.split_to(rem).freeze();
                total_bytes += chunk.len();
                let _ = conn.send_data(conn.elapsed_us(), chunk).await;
            }
        }
    } else if args.input == "synthetic" {
        // Valid 64x64 High Profile H.264 SPS + PPS + synthetic IDR/P slices + 48kHz Stereo AAC ADTS
        let sps: &[u8] = &[
            0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04,
            0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
        ];
        let pps: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();

        let mut muxer = TsMuxer::new();
        let video_pid = muxer
            .add_stream(epsi_stream_type::PSI_STREAM_H264, BytesMut::new())
            .expect("video stream");
        let audio_pid = muxer
            .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
            .expect("audio stream");

        for i in 0..args.frames {
            let is_idr = i % 15 == 0;
            let pts_90k = 90_000 + (i as i64) * 3_600; // 25 fps

            let mut v_payload = BytesMut::with_capacity(512);
            if is_idr {
                v_payload.extend_from_slice(&[0, 0, 0, 1]);
                v_payload.extend_from_slice(sps);
                v_payload.extend_from_slice(&[0, 0, 0, 1]);
                v_payload.extend_from_slice(pps);
                v_payload.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
                v_payload.extend_from_slice(&[0x21; 320]);
            } else {
                v_payload.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, (i & 0xFF) as u8]);
                v_payload.extend_from_slice(&[0x11; 120]);
            }
            let flags = if is_idr { MPEG_FLAG_IDR_FRAME } else { 0 };
            muxer
                .write(video_pid, pts_90k, pts_90k, flags, v_payload)
                .expect("mux video");

            let raw_aac = [0x21, 0x10, 0x04, 0x60, (i & 0xFF) as u8, 0x1C];
            let adts = adts_frame(&asc, &raw_aac).expect("adts");
            muxer
                .write(audio_pid, pts_90k, pts_90k, 0, adts)
                .expect("mux audio");

            let ts_out = muxer.get_data();
            total_bytes += send_ts_buffer(&conn, &ts_out).await?;

            if args.pace_ms > 0 {
                tokio::time::sleep(Duration::from_millis(args.pace_ms)).await;
            }
        }
    } else {
        let raw_file = std::fs::read(&args.input)?;
        let chunk_size = conn.max_ts_payload_size;
        let aligned = (raw_file.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let mut off = 0usize;
        while off < aligned {
            let end = (off + chunk_size).min(aligned);
            conn.send_data(
                conn.elapsed_us(),
                Bytes::copy_from_slice(&raw_file[off..end]),
            )
            .await?;
            total_bytes += end - off;
            off = end;
            if args.pace_ms > 0 && (off / chunk_size).is_multiple_of(4) {
                tokio::time::sleep(Duration::from_millis(args.pace_ms)).await;
            }
        }
    }

    conn.close().await;
    eprintln!(
        "srt_probe publish finished: addr={} streamid={} ts_bytes={total_bytes}",
        args.addr, args.stream_id
    );
    Ok(())
}

async fn run_play(args: ProbeArgs, mut conn: SrtConnection) -> Result<(), SrtError> {
    let mut stdout = (args.output.as_deref() == Some("-")).then(std::io::stdout);
    let mut out_file = match args.output.as_deref() {
        Some("-") | None => None,
        Some(path) => Some(std::fs::File::create(path)?),
    };

    let mut demuxer = TsDemuxer::new();
    let mut es_out: Vec<DemuxedEsPacket> = Vec::new();
    let mut ts_bytes_total = 0usize;
    let mut video_frames = 0usize;
    let mut keyframes = 0usize;
    let mut audio_frames = 0usize;

    let deadline = args
        .duration_ms
        .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));

    loop {
        let recv_fut = conn.recv_data();
        let item = match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, recv_fut).await {
                Ok(v) => v,
                Err(_) => break,
            },
            None => recv_fut.await,
        };

        let Some((_ts_us, chunk)) = item else {
            break;
        };
        ts_bytes_total += chunk.len();

        if let Some(out) = &mut stdout {
            if let Err(e) = out.write_all(&chunk).and_then(|()| out.flush()) {
                if e.kind() == std::io::ErrorKind::BrokenPipe {
                    break;
                }
                return Err(e.into());
            }
        } else if let Some(file) = &mut out_file {
            file.write_all(&chunk)?;
        }

        es_out.clear();
        if demuxer.push(&chunk, &mut es_out).is_ok() {
            for es in &es_out {
                match es.stream_type {
                    epsi_stream_type::PSI_STREAM_H264 | epsi_stream_type::PSI_STREAM_H265 => {
                        video_frames += 1;
                        if es.is_random_access {
                            keyframes += 1;
                        }
                    }
                    epsi_stream_type::PSI_STREAM_AAC | epsi_stream_type::PSI_STREAM_MPEG4_AAC => {
                        audio_frames += 1;
                    }
                    _ => {}
                }
            }
        }

        if let Some(min_es) = args.min_es_frames {
            if video_frames + audio_frames >= min_es {
                break;
            }
        }
    }

    es_out.clear();
    demuxer.flush(&mut es_out);
    for es in &es_out {
        match es.stream_type {
            epsi_stream_type::PSI_STREAM_H264 | epsi_stream_type::PSI_STREAM_H265 => {
                video_frames += 1;
                if es.is_random_access {
                    keyframes += 1;
                }
            }
            epsi_stream_type::PSI_STREAM_AAC | epsi_stream_type::PSI_STREAM_MPEG4_AAC => {
                audio_frames += 1;
            }
            _ => {}
        }
    }

    if let Some(file) = &mut out_file {
        file.flush()?;
    }
    conn.close().await;

    eprintln!(
        "srt_probe play finished: addr={} ts_bytes={ts_bytes_total} video_frames={video_frames} keyframes={keyframes} audio_frames={audio_frames}",
        args.addr
    );

    if let Some(min_es) = args.min_es_frames {
        if video_frames + audio_frames < min_es {
            return Err(SrtError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "expected at least {min_es} demuxed ES frames, got {}",
                    video_frames + audio_frames
                ),
            )));
        }
    }

    Ok(())
}

fn percentile_f64(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len().saturating_sub(1) as f64)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

async fn wait_load_duration(duration_ms: Option<u64>) {
    let ms = duration_ms.unwrap_or(60_000);
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn run_play_load(args: ProbeArgs) -> Result<(), SrtError> {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let total_bytes = Arc::new(AtomicU64::new(0));
    let ttff_samples = Arc::new(std::sync::Mutex::new(Vec::<f64>::with_capacity(args.conns)));

    let mut handles = Vec::with_capacity(args.conns);
    for _ in 0..args.conns {
        let addr = args.addr;
        let latency_ms = args.latency_ms;
        let sid = args.stream_id.clone();
        let passphrase = args.passphrase.clone();
        let mut rx_stop = stop_rx.clone();
        let connected = Arc::clone(&connected);
        let failed = Arc::clone(&failed);
        let total_bytes = Arc::clone(&total_bytes);
        let ttff_samples = Arc::clone(&ttff_samples);

        handles.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let mut conn =
                match SrtConnection::connect(addr, latency_ms, Some(sid), passphrase).await {
                    Ok(c) => c,
                    Err(_) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                };
            connected.fetch_add(1, Ordering::Relaxed);
            let mut got_first = false;

            loop {
                tokio::select! {
                    biased;
                    _ = rx_stop.changed() => {
                        if *rx_stop.borrow() {
                            break;
                        }
                    }
                    item = conn.recv_data() => {
                        let Some((_ts_us, chunk)) = item else {
                            break;
                        };
                        if !got_first {
                            got_first = true;
                            let ms = t0.elapsed().as_secs_f64() * 1000.0;
                            if let Ok(mut guard) = ttff_samples.lock() {
                                guard.push(ms);
                            }
                        }
                        total_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    }
                }
            }
            conn.close().await;
        }));

        if args.ramp_ms > 0 {
            tokio::time::sleep(Duration::from_millis(args.ramp_ms)).await;
        }
    }

    wait_load_duration(args.duration_ms).await;
    let _ = stop_tx.send(true);
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }

    let mut ttff = ttff_samples.lock().unwrap().clone();
    ttff.sort_by(|a, b| a.total_cmp(b));
    let conn_ok = connected.load(Ordering::Relaxed);
    let conn_fail = failed.load(Ordering::Relaxed);
    let mb = total_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    println!(
        "SRT_LOAD_SUMMARY conns={} connected={} failed={} ttff_samples={} ttff_p50_ms={:.2} ttff_p95_ms={:.2} ttff_p99_ms={:.2} total_mb={:.2}",
        args.conns,
        conn_ok,
        conn_fail,
        ttff.len(),
        percentile_f64(&ttff, 50.0),
        percentile_f64(&ttff, 95.0),
        percentile_f64(&ttff, 99.0),
        mb
    );
    Ok(())
}

#[tokio::main]
async fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(err) => {
            eprintln!("error: {err}");
            print_usage();
            std::process::exit(2);
        }
    };

    if matches!(args.mode, SrtStreamMode::Play) && args.conns > 1 {
        if let Err(err) = run_play_load(args).await {
            eprintln!("srt_probe load error: {err}");
            std::process::exit(1);
        }
        return;
    }

    let conn = match SrtConnection::connect(
        args.addr,
        args.latency_ms,
        Some(args.stream_id.clone()),
        args.passphrase.clone(),
    )
    .await
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("SRT Caller handshake failed ({}): {err}", args.addr);
            std::process::exit(1);
        }
    };

    let res = match args.mode {
        SrtStreamMode::Publish => run_publish(args, conn).await,
        SrtStreamMode::Play => run_play(args, conn).await,
    };

    if let Err(err) = res {
        eprintln!("srt_probe error: {err}");
        std::process::exit(1);
    }
}
