//! Native `xmoq` bidirectional probe (`moqt-22` + `MSF draft-01` + `LOC draft-04`)
//! supporting Raw QUIC (`moqt://`) and HTTP/3 WebTransport (`https://` or `http://` with
//! automatic `GET /certificate.sha256` fingerprint bootstrap).

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use bytes::{Buf, Bytes, BytesMut};
use clap::{value_parser, Arg, Command};
use parking_lot::Mutex;
use smallvec::SmallVec;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{watch, Notify},
};
use url::Url;
use xiu_core::{
    hub::Hub,
    media::{AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, VideoCodec, VideoCodecConfig},
    ring::TrackCatalog,
};
use xmoq::{
    config::MoqServerConfig,
    error::MoqError,
    loc::{pack_media_frame, LocAudioUnpacker, LocPtsNormalizer, LocVideoUnpacker},
    msf::{MsfCatalog, DEFAULT_CATALOG_TRACK_NAME},
    server::MoqServer,
    tls::{
        build_quinn_client_config_for_fingerprints, parse_sha256_fingerprint_hex, ALPN_H3,
        ALPN_MOQT_22,
    },
    transport::{MoqRecvStream, MoqSendStream, MoqTransportMode, MoqTransportSession},
    varint::Decoder,
    wire::{
        request::{
            PeerRole, Publish, PublishDone, PublishNamespace, RequestIdAllocator, RequestMessage,
            Subscribe, SubscribeNamespace, SubscribeOk,
        },
        setup::{ControlMessage, Setup},
        subgroup::{GroupFlags, GroupHeader, SubgroupObject, SubgroupReader, SubgroupWriter},
        MSG_SETUP,
    },
};

#[tokio::main]
async fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let cmd = Command::new("moq_probe")
        .about("Native bidirectional MOQT-22 + MSF-01 + LOC-04 probe for xiu")
        .subcommand_required(true)
        .subcommand(
            Command::new("publish")
                .about("Publish synthetic MSF + LOC video/audio tracks to an MoQ server")
                .arg(
                    Arg::new("url")
                        .long("url")
                        .required(true)
                        .help("moqt://host:port[/path], https://host:port[/path], or http://host:port[/path]"),
                )
                .arg(
                    Arg::new("fingerprint")
                        .long("fingerprint")
                        .help("Hex SHA-256 leaf certificate fingerprint (auto-fetched via /certificate.sha256 if omitted)"),
                )
                .arg(
                    Arg::new("namespace")
                        .long("namespace")
                        .help("Explicit MOQT track_namespace (e.g. 'live/test.msf')"),
                )
                .arg(
                    Arg::new("mode")
                        .long("mode")
                        .default_value("namespace")
                        .value_parser(["namespace", "direct"])
                        .help("'namespace' (PUBLISH_NAMESPACE + reverse SUBSCRIBE) or 'direct' (PUBLISH 0x1D)"),
                )
                .arg(
                    Arg::new("video")
                        .long("video")
                        .default_value("h264")
                        .value_parser(["h264", "h265", "av1", "none"]),
                )
                .arg(
                    Arg::new("audio")
                        .long("audio")
                        .default_value("opus")
                        .value_parser(["opus", "aac", "none"]),
                )
                .arg(
                    Arg::new("gops")
                        .long("gops")
                        .default_value("3")
                        .value_parser(value_parser!(usize)),
                )
                .arg(
                    Arg::new("frames_per_gop")
                        .long("frames-per-gop")
                        .default_value("5")
                        .value_parser(value_parser!(usize)),
                )
                .arg(
                    Arg::new("interval_ms")
                        .long("interval-ms")
                        .default_value("20")
                        .value_parser(value_parser!(u64)),
                )
                .arg(
                    Arg::new("hold_ms")
                        .long("hold-ms")
                        .default_value("300")
                        .value_parser(value_parser!(u64)),
                )
                .arg(
                    Arg::new("video_file")
                        .long("video-file")
                        .help("Optional Annex-B (.h264/.h265) or IVF (.ivf AV1) fixture file to loop"),
                )
                .arg(
                    Arg::new("audio_file")
                        .long("audio-file")
                        .help("Optional ADTS (.aac) fixture file to loop (transcoded to Opus when --audio=opus)"),
                ),
        )
        .subcommand(
            Command::new("subscribe")
                .about("Subscribe to an MSF + LOC broadcast and print JSON summary")
                .arg(Arg::new("url").long("url").required(true))
                .arg(Arg::new("fingerprint").long("fingerprint"))
                .arg(Arg::new("namespace").long("namespace"))
                .arg(
                    Arg::new("expect_video")
                        .long("expect-video")
                        .default_value("5")
                        .value_parser(value_parser!(usize)),
                )
                .arg(
                    Arg::new("expect_audio")
                        .long("expect-audio")
                        .default_value("3")
                        .value_parser(value_parser!(usize)),
                )
                .arg(
                    Arg::new("timeout_ms")
                        .long("timeout-ms")
                        .default_value("5000")
                        .value_parser(value_parser!(u64)),
                ),
        )
        .subcommand(
            Command::new("discover")
                .about("Discover active <stream>.msf broadcasts via SUBSCRIBE_NAMESPACE")
                .arg(Arg::new("url").long("url").required(true))
                .arg(Arg::new("fingerprint").long("fingerprint"))
                .arg(Arg::new("prefix").long("prefix").default_value(""))
                .arg(
                    Arg::new("expect")
                        .long("expect")
                        .default_value("1")
                        .value_parser(value_parser!(usize)),
                )
                .arg(
                    Arg::new("timeout_ms")
                        .long("timeout-ms")
                        .default_value("3000")
                        .value_parser(value_parser!(u64)),
                ),
        )
        .subcommand(
            Command::new("subscribe-load")
                .about("Multi-client concurrent MoQ (Raw QUIC or WebTransport) subscriber load generator")
                .arg(Arg::new("url").long("url").required(true))
                .arg(Arg::new("fingerprint").long("fingerprint"))
                .arg(Arg::new("namespace").long("namespace"))
                .arg(
                    Arg::new("conns")
                        .long("conns")
                        .default_value("10")
                        .value_parser(value_parser!(usize)),
                )
                .arg(
                    Arg::new("duration_secs")
                        .long("duration-secs")
                        .default_value("60")
                        .value_parser(value_parser!(u64)),
                )
                .arg(
                    Arg::new("ramp_ms")
                        .long("ramp-ms")
                        .default_value("15")
                        .value_parser(value_parser!(u64)),
                ),
        )
        .subcommand(
            Command::new("selftest")
                .about("Run in-process dual-transport (http->WebTransport + moqt Raw QUIC) E2E self-test"),
        );

    let matches = cmd.get_matches();
    match matches.subcommand() {
        Some(("publish", m)) => {
            let cfg = PublishArgs {
                url: m.get_one::<String>("url").unwrap().clone(),
                fingerprint: m.get_one::<String>("fingerprint").cloned(),
                namespace: parse_opt_ns(m.get_one::<String>("namespace")),
                direct_mode: m.get_one::<String>("mode").unwrap() == "direct",
                video: parse_video_choice(m.get_one::<String>("video").unwrap()),
                audio: parse_audio_choice(m.get_one::<String>("audio").unwrap()),
                gops: *m.get_one::<usize>("gops").unwrap(),
                frames_per_gop: *m.get_one::<usize>("frames_per_gop").unwrap(),
                interval_ms: *m.get_one::<u64>("interval_ms").unwrap(),
                hold_ms: *m.get_one::<u64>("hold_ms").unwrap(),
                video_file: m.get_one::<String>("video_file").cloned(),
                audio_file: m.get_one::<String>("audio_file").cloned(),
            };
            run_publish(cfg).await?;
        }
        Some(("subscribe", m)) => {
            let cfg = SubscribeArgs {
                url: m.get_one::<String>("url").unwrap().clone(),
                fingerprint: m.get_one::<String>("fingerprint").cloned(),
                namespace: parse_opt_ns(m.get_one::<String>("namespace")),
                expect_video: *m.get_one::<usize>("expect_video").unwrap(),
                expect_audio: *m.get_one::<usize>("expect_audio").unwrap(),
                timeout_ms: *m.get_one::<u64>("timeout_ms").unwrap(),
            };
            let summary = run_subscribe(cfg).await?;
            println!("{}", serde_json::to_string(&summary)?);
        }
        Some(("discover", m)) => {
            let url = m.get_one::<String>("url").unwrap();
            let fp = m.get_one::<String>("fingerprint").map(String::as_str);
            let prefix_raw = m.get_one::<String>("prefix").unwrap();
            let prefix: Vec<String> = prefix_raw
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let expect = *m.get_one::<usize>("expect").unwrap();
            let timeout_ms = *m.get_one::<u64>("timeout_ms").unwrap();
            let found = run_discover(url, fp, prefix, expect, timeout_ms).await?;
            println!("{}", serde_json::to_string(&found)?);
        }
        Some(("subscribe-load", m)) => {
            let url = m.get_one::<String>("url").unwrap().clone();
            let fp = m.get_one::<String>("fingerprint").cloned();
            let ns = parse_opt_ns(m.get_one::<String>("namespace"));
            let conns = *m.get_one::<usize>("conns").unwrap();
            let dur = *m.get_one::<u64>("duration_secs").unwrap();
            let ramp_ms = *m.get_one::<u64>("ramp_ms").unwrap();
            run_subscribe_load(url, fp, ns, conns, dur, ramp_ms).await?;
        }
        Some(("selftest", _)) => {
            run_selftest().await?;
        }
        _ => unreachable!(),
    }

    Ok(())
}

#[derive(Clone)]
struct PublishArgs {
    url: String,
    fingerprint: Option<String>,
    namespace: Option<Vec<String>>,
    direct_mode: bool,
    video: Option<VideoCodec>,
    audio: Option<AudioCodec>,
    gops: usize,
    frames_per_gop: usize,
    interval_ms: u64,
    hold_ms: u64,
    video_file: Option<String>,
    audio_file: Option<String>,
}

#[derive(Clone)]
struct SubscribeArgs {
    url: String,
    fingerprint: Option<String>,
    namespace: Option<Vec<String>>,
    expect_video: usize,
    expect_audio: usize,
    timeout_ms: u64,
}

#[derive(Debug, serde::Serialize)]
struct SubscribeSummary {
    transport: &'static str,
    catalog_tracks: Vec<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    video_frames: usize,
    video_keyframes: usize,
    audio_frames: usize,
}

fn parse_opt_ns(s: Option<&String>) -> Option<Vec<String>> {
    s.map(|raw| {
        raw.split('/')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

fn parse_video_choice(s: &str) -> Option<VideoCodec> {
    match s {
        "h264" => Some(VideoCodec::H264),
        "h265" => Some(VideoCodec::H265),
        "av1" => Some(VideoCodec::Av1),
        _ => None,
    }
}

fn parse_audio_choice(s: &str) -> Option<AudioCodec> {
    match s {
        "opus" => Some(AudioCodec::Opus),
        "aac" => Some(AudioCodec::Aac),
        _ => None,
    }
}

struct ConnectedProbe {
    _endpoint: quinn::Endpoint,
    session: MoqTransportSession,
    _local_ctrl: MoqSendStream,
    default_namespace: Vec<String>,
    peer_closed_flag: Arc<AtomicBool>,
    peer_closed_notify: Arc<Notify>,
}

async fn connect_probe(raw_url: &str, explicit_fp: Option<&str>) -> Result<ConnectedProbe> {
    let mut url = Url::parse(raw_url).with_context(|| format!("invalid URL '{raw_url}'"))?;
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host"))?
        .to_owned();
    let port = url.port().unwrap_or(4443);

    let fp_bytes = match explicit_fp {
        Some(hex_str) => parse_sha256_fingerprint_hex(hex_str)?,
        None => fetch_http_fingerprint(&host, port).await?,
    };

    if url.scheme() == "http" {
        url.set_scheme("https")
            .map_err(|_| anyhow!("failed to switch http:// to https://"))?;
    }

    // Extract namespace from path if caller doesn't pass `--namespace`.
    let path_segs: Vec<String> = url
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();

    let bind_addr: SocketAddr = if host.contains(':') {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let endpoint = quinn::Endpoint::client(bind_addr)?;

    let (session, setup_path, default_namespace) = match url.scheme() {
        "https" => {
            // For WebTransport, connect at `/` when path segments are moved into `track_namespace`,
            // or keep URL as-is so both URL-path and namespace routing work naturally.
            let mut wt_url = url.clone();
            if !path_segs.is_empty() {
                wt_url.set_path("/");
            }
            let cli_cfg = build_quinn_client_config_for_fingerprints(vec![fp_bytes], &[ALPN_H3])?;
            let sess =
                MoqTransportSession::connect_webtransport(&endpoint, cli_cfg, &wt_url).await?;
            (sess, None, path_segs)
        }
        "moqt" => {
            let setup_p = match url.query() {
                Some(q) => Some(format!("/?{q}")),
                None => Some("/".to_owned()),
            };
            let cli_cfg =
                build_quinn_client_config_for_fingerprints(vec![fp_bytes], &[ALPN_MOQT_22])?;
            let sess = MoqTransportSession::connect_raw_quic(&endpoint, cli_cfg, &url).await?;
            (sess, setup_p, path_segs)
        }
        other => bail!("unsupported URL scheme '{other}', expected http, https, or moqt"),
    };

    // Exchange MOQT-22 SETUP on unidirectional Control streams (keep local_ctrl open without FIN!).
    let mut local_ctrl = session.open_uni().await?;
    let mut setup = Setup::with_implementation("moq_probe");
    setup.options.path = setup_path;
    let mut sbuf = BytesMut::new();
    setup.encode(&mut sbuf)?;
    local_ctrl.write_chunk(sbuf.freeze()).await?;

    let peer_closed_flag = Arc::new(AtomicBool::new(false));
    let peer_closed_notify = Arc::new(Notify::new());
    let closed_flag_bg = Arc::clone(&peer_closed_flag);
    let closed_notify_bg = Arc::clone(&peer_closed_notify);

    // Spawn listener for server's Control stream SETUP so it never blocks early data streams.
    let sess_ctrl = session.clone();
    let (ctrl_ok_tx, ctrl_ok_rx) = tokio::sync::oneshot::channel::<()>();
    let early_unis: Arc<Mutex<Vec<MoqRecvStream>>> = Arc::new(Mutex::new(Vec::new()));
    let early_unis_bg = Arc::clone(&early_unis);
    tokio::spawn(async move {
        let mut tx_opt = Some(ctrl_ok_tx);
        while let Ok(mut recv) = sess_ctrl.accept_uni().await {
            let mut peek = BytesMut::new();
            let Some(chunk) = recv.read_chunk(4096).await.ok().flatten() else {
                continue;
            };
            peek.extend_from_slice(&chunk);
            let Ok(first_type) = Decoder::new(&peek).read_varint() else {
                continue;
            };
            if first_type == MSG_SETUP {
                let consumed = loop {
                    match ControlMessage::decode_frame(&peek) {
                        Ok((_, used)) => break Some(used),
                        Err(MoqError::UnexpectedEof) => {
                            let Some(more) = recv.read_chunk(4096).await.ok().flatten() else {
                                break None;
                            };
                            peek.extend_from_slice(&more);
                        }
                        Err(_) => break None,
                    }
                };
                if let Some(used) = consumed {
                    peek.advance(used);
                }
                if let Some(tx) = tx_opt.take() {
                    let _ = tx.send(());
                }
                // Monitor server control stream for GOAWAY (e.g. REST API kick) or session close.
                loop {
                    if let Ok((ControlMessage::GoAway(_), _)) = ControlMessage::decode_frame(&peek)
                    {
                        break;
                    }
                    match recv.read_chunk(1024).await {
                        Ok(Some(c)) => peek.extend_from_slice(&c),
                        _ => break,
                    }
                }
                break;
            } else {
                let _ = early_unis_bg;
            }
        }
        closed_flag_bg.store(true, Ordering::Release);
        closed_notify_bg.notify_waiters();
    });
    tokio::time::timeout(Duration::from_secs(5), ctrl_ok_rx)
        .await
        .context("timed out waiting for server SETUP")??;

    Ok(ConnectedProbe {
        _endpoint: endpoint,
        session,
        _local_ctrl: local_ctrl,
        default_namespace,
        peer_closed_flag,
        peer_closed_notify,
    })
}

async fn fetch_http_fingerprint(host: &str, port: u16) -> Result<[u8; 32]> {
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr)
        .await
        .with_context(|| format!("failed to connect TCP {addr} for /certificate.sha256"))?;
    let req = format!(
        "GET /certificate.sha256 HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    let mut raw = Vec::with_capacity(512);
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (_, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from /certificate.sha256"))?;
    if !text.starts_with("HTTP/1.1 200") && !text.starts_with("HTTP/1.0 200") {
        bail!(
            "GET /certificate.sha256 returned non-200: {}",
            text.lines().next().unwrap_or("")
        );
    }
    let hex_line = body.lines().next().unwrap_or(body).trim();
    Ok(parse_sha256_fingerprint_hex(hex_line)?)
}

// ── Publish Command ──────────────────────────────────────────────────────────

async fn run_publish(args: PublishArgs) -> Result<()> {
    let probe = connect_probe(&args.url, args.fingerprint.as_deref()).await?;
    let ns = args
        .namespace
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| probe.default_namespace.clone());
    if ns.is_empty() {
        bail!("publish requires track namespace via URL path (/<app>/<stream>) or --namespace");
    }

    let media_source = load_publish_media(
        args.video,
        args.audio,
        args.video_file.as_deref(),
        args.audio_file.as_deref(),
    )?;
    let msf_bytes = MsfCatalog::from_track_catalog(&media_source.catalog, Some(1_765_000_000_000))
        .to_json_bytes()?;

    let mut req_ids = RequestIdAllocator::new(PeerRole::Client);

    if !args.direct_mode {
        // Mode 1: PUBLISH_NAMESPACE (0x06) + wait for server's reverse SUBSCRIBEs!
        let mut pub_bi = probe.session.open_bi().await?;
        let pub_ns = PublishNamespace {
            request_id: req_ids.next_id()?,
            track_namespace: ns.clone(),
            authorization_token: None,
        };
        write_req_msg(&mut pub_bi.send, &RequestMessage::PublishNamespace(pub_ns)).await?;
        match read_req_msg(&mut pub_bi.recv).await? {
            Some(RequestMessage::RequestOk(_)) => {}
            Some(RequestMessage::RequestError(e)) => {
                bail!(
                    "PUBLISH_NAMESPACE rejected (0x{:x}): {}",
                    e.error_code,
                    e.reason_phrase
                );
            }
            other => bail!("unexpected PUBLISH_NAMESPACE response: {other:?}"),
        }

        let want_subs = 1 + usize::from(args.video.is_some()) + usize::from(args.audio.is_some());
        let mut video_alias: Option<u64> = None;
        let mut audio_alias: Option<u64> = None;
        let mut subs_ready = 0usize;
        let mut held_sub_streams = Vec::new();

        while subs_ready < want_subs {
            let mut bi = tokio::time::timeout(Duration::from_secs(3), probe.session.accept_bi())
                .await
                .context("timed out waiting for server reverse SUBSCRIBE")??;
            let Some(RequestMessage::Subscribe(sub)) = read_req_msg(&mut bi.recv).await? else {
                bail!("expected server SUBSCRIBE on bidi stream");
            };
            let assigned_alias = match sub.track_name.as_str() {
                "catalog" => 0u64,
                "video" => 1u64,
                "audio" => 2u64,
                other => bail!("unexpected reverse SUBSCRIBE track {other:?}"),
            };
            write_req_msg(
                &mut bi.send,
                &RequestMessage::SubscribeOk(SubscribeOk {
                    track_alias: assigned_alias,
                    ..SubscribeOk::default()
                }),
            )
            .await?;

            if sub.track_name == DEFAULT_CATALOG_TRACK_NAME {
                send_single_obj_subgroup(&probe.session, assigned_alias, 0, 0, msf_bytes.clone())
                    .await?;
            } else if sub.track_name == "video" {
                video_alias = Some(assigned_alias);
            } else if sub.track_name == "audio" {
                audio_alias = Some(assigned_alias);
            }
            held_sub_streams.push(bi);
            subs_ready += 1;
        }

        stream_publish_media(
            &probe,
            video_alias,
            audio_alias,
            &media_source,
            args.gops,
            args.frames_per_gop,
            args.interval_ms,
        )
        .await?;

        wait_hold_or_closed(&probe, args.hold_ms).await;
        drop(held_sub_streams);
        drop(pub_bi);
    } else {
        // Mode 2: Direct PUBLISH (0x1D) for catalog, video, and audio!
        let mut open_direct =
            async |track_name: &str, alias: u64| -> Result<xmoq::transport::MoqBiStream> {
                let mut bi = probe.session.open_bi().await?;
                let p = Publish::new(req_ids.next_id()?, ns.clone(), track_name, alias);
                write_req_msg(&mut bi.send, &RequestMessage::Publish(p)).await?;
                match read_req_msg(&mut bi.recv).await? {
                    Some(RequestMessage::PublishOk(_)) => Ok(bi),
                    Some(RequestMessage::RequestError(e)) => {
                        bail!(
                            "PUBLISH {track_name} rejected (0x{:x}): {}",
                            e.error_code,
                            e.reason_phrase
                        )
                    }
                    other => bail!("unexpected PUBLISH response: {other:?}"),
                }
            };

        let mut cat_bi = open_direct("catalog", 0).await?;
        send_single_obj_subgroup(&probe.session, 0, 0, 0, msf_bytes).await?;

        let v_bi = if args.video.is_some() {
            Some(open_direct("video", 1).await?)
        } else {
            None
        };
        let a_bi = if args.audio.is_some() {
            Some(open_direct("audio", 2).await?)
        } else {
            None
        };

        stream_publish_media(
            &probe,
            v_bi.as_ref().map(|_| 1),
            a_bi.as_ref().map(|_| 2),
            &media_source,
            args.gops,
            args.frames_per_gop,
            args.interval_ms,
        )
        .await?;

        wait_hold_or_closed(&probe, args.hold_ms).await;
        if let Some(mut bi) = v_bi {
            let _ = write_req_msg(
                &mut bi.send,
                &RequestMessage::PublishDone(PublishDone::track_ended(args.gops as u64, "done")),
            )
            .await;
        }
        if let Some(mut bi) = a_bi {
            let _ = write_req_msg(
                &mut bi.send,
                &RequestMessage::PublishDone(PublishDone::track_ended(1, "done")),
            )
            .await;
        }
        let _ = write_req_msg(
            &mut cat_bi.send,
            &RequestMessage::PublishDone(PublishDone::track_ended(1, "done")),
        )
        .await;
    }

    probe.session.close(0, "publish complete");
    Ok(())
}

async fn wait_hold_or_closed(probe: &ConnectedProbe, hold_ms: u64) {
    if hold_ms == 0 || probe.peer_closed_flag.load(Ordering::Acquire) {
        return;
    }
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(hold_ms)) => {}
        _ = probe.peer_closed_notify.notified() => {}
    }
}

struct VideoAuSample {
    is_keyframe: bool,
    units: Arc<[Bytes]>,
    total_bytes: usize,
}

struct PublishMediaSource {
    catalog: TrackCatalog,
    video_codec: Option<VideoCodec>,
    /// Either real GOPs loaded from `--video-file` or a 1-GOP synthetic template.
    video_gops: Vec<Vec<VideoAuSample>>,
    from_video_file: bool,
    audio_codec: Option<AudioCodec>,
    /// `(duration_us, encoded_frame_bytes)` looped continuously alongside video timeline.
    audio_packets: Vec<(i64, Bytes)>,
}

#[allow(clippy::too_many_arguments)]
async fn stream_publish_media(
    probe: &ConnectedProbe,
    video_alias: Option<u64>,
    audio_alias: Option<u64>,
    media: &PublishMediaSource,
    gops: usize,
    frames_per_gop: usize,
    interval_ms: u64,
) -> Result<()> {
    let session = &probe.session;
    let mut pts_norm = LocPtsNormalizer::new();
    let mut video_pts_us = 0i64;
    let mut audio_pts_us = 0i64;
    let mut audio_pkt_cursor = 0usize;
    let step_us = (interval_ms.max(1) * 1_000) as i64;

    let mut audio_group_id = 0u64;
    let mut audio_group_anchor_us = 0i64;
    let mut audio_uni: Option<(MoqSendStream, SubgroupWriter, u64)> = None;

    for gop_idx in 0..gops {
        if probe.peer_closed_flag.load(Ordering::Acquire) || session.close_reason().is_some() {
            break;
        }

        let mut video_uni = if let Some(v_alias) = video_alias {
            let Ok(mut u) = session.open_uni().await else {
                break;
            };
            let hdr = GroupHeader::live_gop(v_alias, gop_idx as u64, 128);
            let mut hbuf = BytesMut::new();
            hdr.encode(&mut hbuf)?;
            if u.write_chunk(hbuf.freeze()).await.is_err() {
                break;
            }
            Some((u, SubgroupWriter::new(hdr.flags)))
        } else {
            None
        };

        let gop_frames: Vec<&VideoAuSample> =
            if media.from_video_file && !media.video_gops.is_empty() {
                media.video_gops[gop_idx % media.video_gops.len()]
                    .iter()
                    .collect()
            } else if !media.video_gops.is_empty() {
                let tmpl = &media.video_gops[0];
                (0..frames_per_gop.max(1))
                    .map(|f_idx| {
                        if f_idx == 0 {
                            &tmpl[0]
                        } else {
                            &tmpl[tmpl.len().saturating_sub(1)]
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let slots = if gop_frames.is_empty() {
            frames_per_gop.max(1)
        } else {
            gop_frames.len()
        };

        let mut aborted = false;
        for f_idx in 0..slots {
            if probe.peer_closed_flag.load(Ordering::Acquire) || session.close_reason().is_some() {
                aborted = true;
                break;
            }

            if let (Some((u, w)), Some(v_codec), Some(au_sample)) = (
                video_uni.as_mut(),
                media.video_codec,
                gop_frames.get(f_idx).copied(),
            ) {
                let vf = MediaFrame {
                    dts_us: video_pts_us,
                    pts_us: video_pts_us,
                    payload: FramePayload::Video {
                        codec: v_codec,
                        is_keyframe: au_sample.is_keyframe,
                        units: Arc::clone(&au_sample.units),
                        total_bytes: au_sample.total_bytes,
                    },
                };
                let loc = pack_media_frame(&vf, &mut pts_norm)?.unwrap();
                let mut obuf = BytesMut::new();
                w.encode_object(&SubgroupObject::normal(f_idx as u64, loc), &mut obuf)?;
                if u.write_chunk(obuf.freeze()).await.is_err() {
                    aborted = true;
                    break;
                }
            }

            if let (Some(a_alias), Some(a_codec)) = (audio_alias, media.audio_codec) {
                if !media.audio_packets.is_empty() {
                    let target_end_us = video_pts_us + step_us;
                    while audio_pts_us < target_end_us {
                        if audio_uni.is_none()
                            || (audio_pts_us - audio_group_anchor_us) >= 1_000_000
                        {
                            if let Some((mut prev_au, _, _)) = audio_uni.take() {
                                let _ = prev_au.finish().await;
                            }
                            let Ok(mut u) = session.open_uni().await else {
                                aborted = true;
                                break;
                            };
                            let hdr = GroupHeader::live_gop(a_alias, audio_group_id, 32);
                            audio_group_id += 1;
                            audio_group_anchor_us = audio_pts_us;
                            let mut hbuf = BytesMut::new();
                            hdr.encode(&mut hbuf)?;
                            if u.write_chunk(hbuf.freeze()).await.is_err() {
                                aborted = true;
                                break;
                            }
                            audio_uni = Some((u, SubgroupWriter::new(hdr.flags), 0u64));
                        }
                        let (au, aw, a_obj_id) = audio_uni.as_mut().unwrap();
                        let (dur_us, ref pkt_bytes) =
                            media.audio_packets[audio_pkt_cursor % media.audio_packets.len()];
                        audio_pkt_cursor += 1;

                        let af = MediaFrame {
                            dts_us: audio_pts_us,
                            pts_us: audio_pts_us,
                            payload: FramePayload::Audio {
                                codec: a_codec,
                                data: pkt_bytes.clone(),
                            },
                        };
                        let loc = pack_media_frame(&af, &mut pts_norm)?.unwrap();
                        let mut obuf = BytesMut::new();
                        aw.encode_object(&SubgroupObject::normal(*a_obj_id, loc), &mut obuf)?;
                        *a_obj_id += 1;
                        if au.write_chunk(obuf.freeze()).await.is_err() {
                            aborted = true;
                            break;
                        }
                        audio_pts_us += dur_us.max(1_000);
                    }
                    if aborted {
                        break;
                    }
                }
            }

            video_pts_us += step_us;
            if interval_ms > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(interval_ms)) => {}
                    _ = probe.peer_closed_notify.notified() => {
                        aborted = true;
                        break;
                    }
                }
            }
        }

        if let Some((mut u, _)) = video_uni {
            let _ = u.finish().await;
        }
        if aborted {
            break;
        }
    }

    if let Some((mut au, _, _)) = audio_uni {
        let _ = au.finish().await;
    }
    Ok(())
}

// ── Subscribe Command ────────────────────────────────────────────────────────

async fn run_subscribe(args: SubscribeArgs) -> Result<SubscribeSummary> {
    let url_parsed = Url::parse(&args.url)?;
    let transport_label = match url_parsed.scheme() {
        "moqt" => "raw_quic",
        _ => "webtransport",
    };

    let mut req_ids = RequestIdAllocator::new(PeerRole::Client);
    let url = args.url.clone();
    let fp = args.fingerprint.clone();

    let (probe, ns, alias_map, alias_notify) = {
        // Connect without competing accept_uni consumer: we handle both server SETUP and Subgroup streams here!
        connect_subscriber_with_uni_router(&url, fp.as_deref(), args.namespace).await?
    };

    // 1. Subscribe to `"catalog"`
    let (cat_tx, mut cat_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let mut cat_bi = probe.session.open_bi().await?;
    write_req_msg(
        &mut cat_bi.send,
        &RequestMessage::Subscribe(Subscribe::new(
            req_ids.next_id()?,
            ns.clone(),
            DEFAULT_CATALOG_TRACK_NAME,
        )),
    )
    .await?;
    let cat_alias = match read_req_msg(&mut cat_bi.recv).await? {
        Some(RequestMessage::SubscribeOk(ok)) => ok.track_alias,
        Some(RequestMessage::RequestError(e)) => {
            bail!(
                "SUBSCRIBE catalog rejected (0x{:x}): {}",
                e.error_code,
                e.reason_phrase
            )
        }
        other => bail!("unexpected SUBSCRIBE catalog response: {other:?}"),
    };
    alias_map.lock().insert(cat_alias, cat_tx);
    alias_notify.notify_waiters();

    let cat_json = tokio::time::timeout(Duration::from_millis(args.timeout_ms), cat_rx.recv())
        .await
        .context("timed out waiting for MSF catalog object")?
        .ok_or_else(|| anyhow!("catalog channel closed"))?;

    let msf = MsfCatalog::from_json_bytes(&cat_json)?;
    let resolved = msf.resolve_tracks()?;
    let catalog_tracks: Vec<String> = msf.tracks.iter().map(|t| t.name.clone()).collect();
    let video_codec_str = msf
        .tracks
        .iter()
        .find(|t| t.role.as_deref() == Some("video"))
        .and_then(|t| t.codec.clone());
    let audio_codec_str = msf
        .tracks
        .iter()
        .find(|t| t.role.as_deref() == Some("audio"))
        .and_then(|t| t.codec.clone());

    let (v_tx, mut v_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let mut _v_bi = None;
    let mut v_unpacker = None;
    if let Some(vt) = &resolved.video {
        let mut bi = probe.session.open_bi().await?;
        write_req_msg(
            &mut bi.send,
            &RequestMessage::Subscribe(Subscribe::new(
                req_ids.next_id()?,
                ns.clone(),
                &vt.track_name,
            )),
        )
        .await?;
        if let Some(RequestMessage::SubscribeOk(ok)) = read_req_msg(&mut bi.recv).await? {
            alias_map.lock().insert(ok.track_alias, v_tx);
            alias_notify.notify_waiters();
            v_unpacker = Some(LocVideoUnpacker::new(
                vt.codec,
                vt.nalu_len_size,
                vt.config.clone(),
            ));
            _v_bi = Some(bi);
        }
    }

    let (a_tx, mut a_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let mut _a_bi = None;
    let mut a_unpacker = None;
    if let Some(at) = &resolved.audio {
        let mut bi = probe.session.open_bi().await?;
        write_req_msg(
            &mut bi.send,
            &RequestMessage::Subscribe(Subscribe::new(
                req_ids.next_id()?,
                ns.clone(),
                &at.track_name,
            )),
        )
        .await?;
        if let Some(RequestMessage::SubscribeOk(ok)) = read_req_msg(&mut bi.recv).await? {
            alias_map.lock().insert(ok.track_alias, a_tx);
            alias_notify.notify_waiters();
            a_unpacker = Some(LocAudioUnpacker::new(at.codec));
            _a_bi = Some(bi);
        }
    }

    let want_v = if v_unpacker.is_some() {
        args.expect_video
    } else {
        0
    };
    let want_a = if a_unpacker.is_some() {
        args.expect_audio
    } else {
        0
    };
    let mut video_frames = 0usize;
    let mut video_keyframes = 0usize;
    let mut audio_frames = 0usize;

    let collect_res = tokio::time::timeout(Duration::from_millis(args.timeout_ms), async {
        while video_frames < want_v || audio_frames < want_a {
            tokio::select! {
                Some(raw_v) = v_rx.recv(), if v_unpacker.is_some() => {
                    if let Some(unp) = v_unpacker.as_mut().unwrap().unpack(raw_v)? {
                        if unp.frame.is_video_keyframe() {
                            video_keyframes += 1;
                        }
                        video_frames += 1;
                    }
                }
                Some(raw_a) = a_rx.recv(), if a_unpacker.is_some() => {
                    if a_unpacker.as_mut().unwrap().unpack(raw_a)?.is_some() {
                        audio_frames += 1;
                    }
                }
                else => break,
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;

    probe.session.close(0, "subscribe complete");

    match collect_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!(
            "timed out collecting media frames (got video={video_frames}/{want_v}, audio={audio_frames}/{want_a})"
        ),
    }

    Ok(SubscribeSummary {
        transport: transport_label,
        catalog_tracks,
        video_codec: video_codec_str,
        audio_codec: audio_codec_str,
        video_frames,
        video_keyframes,
        audio_frames,
    })
}

fn percentile_f64(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len().saturating_sub(1) as f64)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

async fn run_subscribe_load(
    url_tpl: String,
    explicit_fp: Option<String>,
    explicit_ns: Option<Vec<String>>,
    conns: usize,
    duration_secs: u64,
    ramp_ms: u64,
) -> Result<()> {
    // Bootstrap SHA-256 certificate fingerprint once over TCP before spawning N QUIC clients
    let sample_url_str = url_tpl.replace("{i}", "1");
    let sample_url = Url::parse(&sample_url_str)?;
    let host = sample_url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host"))?
        .to_owned();
    let port = sample_url.port().unwrap_or(4443);
    let shared_fp_hex = match explicit_fp {
        Some(h) => h,
        None => hex::encode(fetch_http_fingerprint(&host, port).await?),
    };

    let (stop_tx, stop_rx) = watch::channel(false);
    let connected = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let video_objs = Arc::new(AtomicU64::new(0));
    let audio_objs = Arc::new(AtomicU64::new(0));
    let total_bytes = Arc::new(AtomicU64::new(0));
    let ttff_samples = Arc::new(Mutex::new(Vec::<f64>::with_capacity(conns)));

    let mut handles = Vec::with_capacity(conns);
    for idx in 1..=conns {
        let raw_url = if url_tpl.contains("{i}") {
            url_tpl.replace("{i}", &idx.to_string())
        } else {
            url_tpl.clone()
        };
        let fp_hex = shared_fp_hex.clone();
        let ns_opt = explicit_ns.clone();
        let mut rx_stop = stop_rx.clone();
        let connected = Arc::clone(&connected);
        let failed = Arc::clone(&failed);
        let video_objs = Arc::clone(&video_objs);
        let audio_objs = Arc::clone(&audio_objs);
        let total_bytes = Arc::clone(&total_bytes);
        let ttff_samples = Arc::clone(&ttff_samples);

        handles.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let mut req_ids = RequestIdAllocator::new(PeerRole::Client);
            let Ok((probe, ns, alias_map, alias_notify)) =
                connect_subscriber_with_uni_router(&raw_url, Some(&fp_hex), ns_opt).await
            else {
                failed.fetch_add(1, Ordering::Relaxed);
                return;
            };

            // 1. Subscribe to MSF catalog
            let (cat_tx, mut cat_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
            let Ok(mut cat_bi) = probe.session.open_bi().await else {
                failed.fetch_add(1, Ordering::Relaxed);
                probe.session.close(0, "abort");
                return;
            };
            let Ok(cid) = req_ids.next_id() else {
                failed.fetch_add(1, Ordering::Relaxed);
                return;
            };
            if write_req_msg(
                &mut cat_bi.send,
                &RequestMessage::Subscribe(Subscribe::new(
                    cid,
                    ns.clone(),
                    DEFAULT_CATALOG_TRACK_NAME,
                )),
            )
            .await
            .is_err()
            {
                failed.fetch_add(1, Ordering::Relaxed);
                probe.session.close(0, "abort");
                return;
            }
            let Ok(Some(RequestMessage::SubscribeOk(cat_ok))) =
                read_req_msg(&mut cat_bi.recv).await
            else {
                failed.fetch_add(1, Ordering::Relaxed);
                probe.session.close(0, "catalog rejected");
                return;
            };
            alias_map.lock().insert(cat_ok.track_alias, cat_tx);
            alias_notify.notify_waiters();

            let Ok(Some(cat_json)) =
                tokio::time::timeout(Duration::from_secs(5), cat_rx.recv()).await
            else {
                failed.fetch_add(1, Ordering::Relaxed);
                probe.session.close(0, "catalog timeout");
                return;
            };
            let Ok(msf) = MsfCatalog::from_json_bytes(&cat_json) else {
                failed.fetch_add(1, Ordering::Relaxed);
                probe.session.close(0, "bad catalog");
                return;
            };
            let Ok(resolved) = msf.resolve_tracks() else {
                failed.fetch_add(1, Ordering::Relaxed);
                probe.session.close(0, "bad tracks");
                return;
            };

            let (v_tx, mut v_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
            let mut _v_bi = None;
            let mut has_v = false;
            if let Some(vt) = &resolved.video {
                if let Ok(mut bi) = probe.session.open_bi().await {
                    if let Ok(rid) = req_ids.next_id() {
                        if write_req_msg(
                            &mut bi.send,
                            &RequestMessage::Subscribe(Subscribe::new(
                                rid,
                                ns.clone(),
                                &vt.track_name,
                            )),
                        )
                        .await
                        .is_ok()
                        {
                            if let Ok(Some(RequestMessage::SubscribeOk(ok))) =
                                read_req_msg(&mut bi.recv).await
                            {
                                alias_map.lock().insert(ok.track_alias, v_tx);
                                alias_notify.notify_waiters();
                                has_v = true;
                                _v_bi = Some(bi);
                            }
                        }
                    }
                }
            }

            let (a_tx, mut a_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
            let mut _a_bi = None;
            let mut has_a = false;
            if let Some(at) = &resolved.audio {
                if let Ok(mut bi) = probe.session.open_bi().await {
                    if let Ok(rid) = req_ids.next_id() {
                        if write_req_msg(
                            &mut bi.send,
                            &RequestMessage::Subscribe(Subscribe::new(
                                rid,
                                ns.clone(),
                                &at.track_name,
                            )),
                        )
                        .await
                        .is_ok()
                        {
                            if let Ok(Some(RequestMessage::SubscribeOk(ok))) =
                                read_req_msg(&mut bi.recv).await
                            {
                                alias_map.lock().insert(ok.track_alias, a_tx);
                                alias_notify.notify_waiters();
                                has_a = true;
                                _a_bi = Some(bi);
                            }
                        }
                    }
                }
            }

            if !has_v && !has_a {
                failed.fetch_add(1, Ordering::Relaxed);
                probe.session.close(0, "no media tracks subscribed");
                return;
            }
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
                    Some(raw_v) = v_rx.recv(), if has_v => {
                        if !got_first {
                            got_first = true;
                            ttff_samples.lock().push(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                        video_objs.fetch_add(1, Ordering::Relaxed);
                        total_bytes.fetch_add(raw_v.len() as u64, Ordering::Relaxed);
                    }
                    Some(raw_a) = a_rx.recv(), if has_a => {
                        if !got_first {
                            got_first = true;
                            ttff_samples.lock().push(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                        audio_objs.fetch_add(1, Ordering::Relaxed);
                        total_bytes.fetch_add(raw_a.len() as u64, Ordering::Relaxed);
                    }
                    else => break,
                }
            }

            probe.session.close(0, "load complete");
        }));

        if ramp_ms > 0 {
            tokio::time::sleep(Duration::from_millis(ramp_ms)).await;
        }
    }

    tokio::time::sleep(Duration::from_secs(duration_secs)).await;
    let _ = stop_tx.send(true);
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
    }

    let mut ttff = ttff_samples.lock().clone();
    ttff.sort_by(|a, b| a.total_cmp(b));
    let mb = total_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    println!(
        "MOQ_LOAD_SUMMARY conns={} connected={} failed={} ttff_samples={} ttff_p50_ms={:.2} ttff_p95_ms={:.2} ttff_p99_ms={:.2} video_objs={} audio_objs={} total_mb={:.2}",
        conns,
        connected.load(Ordering::Relaxed),
        failed.load(Ordering::Relaxed),
        ttff.len(),
        percentile_f64(&ttff, 50.0),
        percentile_f64(&ttff, 95.0),
        percentile_f64(&ttff, 99.0),
        video_objs.load(Ordering::Relaxed),
        audio_objs.load(Ordering::Relaxed),
        mb
    );
    Ok(())
}

type AliasChannelMap = Arc<Mutex<HashMap<u64, tokio::sync::mpsc::UnboundedSender<Bytes>>>>;

async fn connect_subscriber_with_uni_router(
    raw_url: &str,
    explicit_fp: Option<&str>,
    explicit_ns: Option<Vec<String>>,
) -> Result<(ConnectedProbe, Vec<String>, AliasChannelMap, Arc<Notify>)> {
    let mut url = Url::parse(raw_url)?;
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host"))?
        .to_owned();
    let port = url.port().unwrap_or(4443);
    let fp_bytes = match explicit_fp {
        Some(h) => parse_sha256_fingerprint_hex(h)?,
        None => fetch_http_fingerprint(&host, port).await?,
    };
    if url.scheme() == "http" {
        url.set_scheme("https")
            .map_err(|_| anyhow!("scheme switch failed"))?;
    }

    let path_segs: Vec<String> = url
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();

    let bind_addr = if host.contains(':') {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let endpoint = quinn::Endpoint::client(bind_addr)?;

    let (session, setup_path) = match url.scheme() {
        "https" => {
            let mut wt_url = url.clone();
            if !path_segs.is_empty() {
                wt_url.set_path("/");
            }
            let cfg = build_quinn_client_config_for_fingerprints(vec![fp_bytes], &[ALPN_H3])?;
            (
                MoqTransportSession::connect_webtransport(&endpoint, cfg, &wt_url).await?,
                None,
            )
        }
        "moqt" => {
            let sp = match url.query() {
                Some(q) => Some(format!("/?{q}")),
                None => Some("/".to_owned()),
            };
            let cfg = build_quinn_client_config_for_fingerprints(vec![fp_bytes], &[ALPN_MOQT_22])?;
            (
                MoqTransportSession::connect_raw_quic(&endpoint, cfg, &url).await?,
                sp,
            )
        }
        other => bail!("unsupported scheme {other}"),
    };

    let mut local_ctrl = session.open_uni().await?;
    let mut setup = Setup::with_implementation("moq_probe");
    setup.options.path = setup_path;
    let mut sbuf = BytesMut::new();
    setup.encode(&mut sbuf)?;
    local_ctrl.write_chunk(sbuf.freeze()).await?;

    let alias_map: AliasChannelMap = Arc::new(Mutex::new(HashMap::new()));
    let alias_notify = Arc::new(Notify::new());
    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<()>();

    let sess_uni = session.clone();
    let map_bg = Arc::clone(&alias_map);
    let notify_bg = Arc::clone(&alias_notify);
    tokio::spawn(async move {
        let mut setup_tx = Some(setup_tx);
        while let Ok(recv) = sess_uni.accept_uni().await {
            let map_task = Arc::clone(&map_bg);
            let notify_task = Arc::clone(&notify_bg);
            let setup_opt = setup_tx.take();
            // Dispatch each incoming uni stream in its own task (anti-deadlock!).
            let (back_tx, back_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                handle_client_inbound_uni(recv, map_task, notify_task, setup_opt, back_tx).await;
            });
            if let Ok(Some(unclaimed_setup_tx)) = back_rx.await {
                setup_tx = Some(unclaimed_setup_tx);
            }
        }
    });

    tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .context("timed out waiting for server SETUP")??;

    let ns = explicit_ns
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| path_segs.clone());

    Ok((
        ConnectedProbe {
            _endpoint: endpoint,
            session,
            _local_ctrl: local_ctrl,
            default_namespace: path_segs,
            peer_closed_flag: Arc::new(AtomicBool::new(false)),
            peer_closed_notify: Arc::new(Notify::new()),
        },
        ns,
        alias_map,
        alias_notify,
    ))
}

async fn handle_client_inbound_uni(
    mut recv: MoqRecvStream,
    alias_map: AliasChannelMap,
    alias_notify: Arc<Notify>,
    setup_tx: Option<tokio::sync::oneshot::Sender<()>>,
    return_unclaimed: tokio::sync::oneshot::Sender<Option<tokio::sync::oneshot::Sender<()>>>,
) {
    let mut buf = BytesMut::new();
    let first_type = loop {
        if !buf.is_empty() {
            if let Ok(v) = Decoder::new(&buf).read_varint() {
                break v;
            }
        }
        let Ok(Some(c)) = recv.read_chunk(4096).await else {
            let _ = return_unclaimed.send(setup_tx);
            return;
        };
        buf.extend_from_slice(&c);
    };

    if first_type == MSG_SETUP {
        let _ = return_unclaimed.send(None);
        while ControlMessage::decode_frame(&buf).is_err() {
            let Ok(Some(c)) = recv.read_chunk(4096).await else {
                return;
            };
            buf.extend_from_slice(&c);
        }
        if let Some(tx) = setup_tx {
            let _ = tx.send(());
        }
        while recv.read_chunk(1024).await.ok().flatten().is_some() {}
    } else if GroupFlags::from_stream_type(first_type).is_ok() {
        let _ = return_unclaimed.send(setup_tx);
        let hdr = loop {
            match GroupHeader::decode(&buf) {
                Ok((h, used)) => {
                    buf.advance(used);
                    break h;
                }
                Err(MoqError::UnexpectedEof) => {
                    let Ok(Some(c)) = recv.read_chunk(4096).await else {
                        return;
                    };
                    buf.extend_from_slice(&c);
                }
                Err(_) => return,
            }
        };

        let sender = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let notified = alias_notify.notified();
                if let Some(tx) = alias_map.lock().get(&hdr.track_alias).cloned() {
                    return tx;
                }
                notified.await;
            }
        })
        .await;
        let Ok(tx) = sender else {
            return;
        };

        let mut reader = SubgroupReader::new(hdr.flags);
        let mut pending = buf.freeze();
        loop {
            while !pending.is_empty() {
                match reader.decode_next(&pending) {
                    Ok(Some((obj, used))) => {
                        pending = pending.slice(used..);
                        if !obj.payload.is_empty() {
                            let _ = tx.send(obj.payload);
                        }
                    }
                    _ => break,
                }
            }
            let Ok(Some(chunk)) = recv.read_chunk(64 * 1024).await else {
                break;
            };
            if pending.is_empty() {
                pending = chunk;
            } else {
                let mut m = BytesMut::with_capacity(pending.len() + chunk.len());
                m.extend_from_slice(&pending);
                m.extend_from_slice(&chunk);
                pending = m.freeze();
            }
        }
    } else {
        let _ = return_unclaimed.send(setup_tx);
    }
}

// ── Discover Command (SUBSCRIBE_NAMESPACE) ───────────────────────────────────

async fn run_discover(
    raw_url: &str,
    explicit_fp: Option<&str>,
    prefix: Vec<String>,
    expect_count: usize,
    timeout_ms: u64,
) -> Result<Vec<Vec<String>>> {
    let probe = connect_probe(raw_url, explicit_fp).await?;
    let mut req_ids = RequestIdAllocator::new(PeerRole::Client);
    let mut bi = probe.session.open_bi().await?;
    write_req_msg(
        &mut bi.send,
        &RequestMessage::SubscribeNamespace(SubscribeNamespace {
            request_id: req_ids.next_id()?,
            namespace_prefix: prefix,
            authorization_token: None,
            hidden: false,
        }),
    )
    .await?;

    let mut reader_buf = BytesMut::new();
    match read_req_msg_with_buf(&mut bi.recv, &mut reader_buf).await? {
        Some(RequestMessage::RequestOk(_)) => {}
        other => bail!("unexpected SUBSCRIBE_NAMESPACE response: {other:?}"),
    }

    let mut discovered = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        while discovered.len() < expect_count {
            match read_req_msg_with_buf(&mut bi.recv, &mut reader_buf).await {
                Ok(Some(RequestMessage::Namespace(ns))) => discovered.push(ns.suffix),
                _ => break,
            }
        }
    })
    .await;

    probe.session.close(0, "discover complete");
    Ok(discovered)
}

// ── In-Process Dual-Transport Self-Test ──────────────────────────────────────

async fn run_selftest() -> Result<()> {
    let hub = Hub::new();
    let cfg = MoqServerConfig {
        enabled: true,
        bind: "127.0.0.1".to_owned(),
        port: 0,
        web_ui: true,
        initial_gops: 1,
        ring_capacity: 512,
        tls_cert: None,
        tls_key: None,
    };
    let server = MoqServer::bind(cfg, Arc::clone(&hub), None).await?;
    let udp_addr = server.local_addr();
    let http_addr = server
        .http_local_addr()
        .ok_or_else(|| anyhow!("missing HTTP helper addr"))?;
    let fp_hex = server.sha256_fingerprint_hex().to_owned();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server_task = tokio::spawn(async move { server.serve_with_shutdown(shutdown_rx).await });

    // Verify HTTP /certificate.sha256 bootstrap matches server leaf cert SHA-256!
    let fetched_fp = fetch_http_fingerprint("127.0.0.1", http_addr.port()).await?;
    assert_eq!(hex::encode(fetched_fp), fp_hex);

    // 1. Publish over WebTransport (`https://`) using `PUBLISH_NAMESPACE` + `.msf`
    let pub_wt_url = format!("https://127.0.0.1:{}/live/probe.msf", udp_addr.port());
    let pub_fp = fp_hex.clone();
    let pub_handle = tokio::spawn(async move {
        run_publish(PublishArgs {
            url: pub_wt_url,
            fingerprint: Some(pub_fp),
            namespace: None,
            direct_mode: false,
            video: Some(VideoCodec::H264),
            audio: Some(AudioCodec::Opus),
            gops: 3,
            frames_per_gop: 4,
            interval_ms: 15,
            hold_ms: 800,
            video_file: None,
            audio_file: None,
        })
        .await
    });

    // Wait briefly for publication to register in Hub (verify `.msf` was stripped to `live/probe`!)
    tokio::time::timeout(Duration::from_secs(3), async {
        while hub.list_streams().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let snaps = hub.snapshot_streams(None);
    assert_eq!(snaps.len(), 1);
    assert_eq!(
        (snaps[0].app.as_str(), snaps[0].stream.as_str()),
        ("live", "probe")
    );

    // 2. Discover via SUBSCRIBE_NAMESPACE (`["live"]` -> `[["probe.msf"]]`)
    let disc = run_discover(
        &format!("moqt://127.0.0.1:{}", udp_addr.port()),
        Some(&fp_hex),
        vec!["live".to_owned()],
        1,
        2000,
    )
    .await?;
    assert_eq!(disc, vec![vec!["probe.msf".to_owned()]]);

    // 3. Subscribe over Raw QUIC (`moqt://`) using clean path `/live/probe` (zero-copy cross-mode!)
    let sub_summary = run_subscribe(SubscribeArgs {
        url: format!("moqt://127.0.0.1:{}/live/probe", udp_addr.port()),
        fingerprint: Some(fp_hex.clone()),
        namespace: None,
        expect_video: 4,
        expect_audio: 3,
        timeout_ms: 3000,
    })
    .await?;

    assert_eq!(sub_summary.transport, "raw_quic");
    assert!(sub_summary.video_keyframes >= 1);
    assert!(sub_summary.video_frames >= 4);
    assert!(sub_summary.audio_frames >= 3);

    pub_handle.await??;

    let _ = shutdown_tx.send(true);
    server_task.await??;

    println!(
        "SELFTEST OK: WebTransport (.msf PUBLISH_NAMESPACE) -> Hub(live/probe) -> Raw QUIC (moqt-22 SUBSCRIBE) {}",
        serde_json::to_string(&sub_summary)?
    );
    Ok(())
}

// ── Synthetic Bitstream Builders & Wire Helpers ──────────────────────────────

type SyntheticMediaBundle = (
    TrackCatalog,
    Option<(VideoCodec, Bytes, Bytes)>,
    Option<(AudioCodec, Bytes)>,
);

fn load_publish_media(
    video: Option<VideoCodec>,
    audio: Option<AudioCodec>,
    video_file: Option<&str>,
    audio_file: Option<&str>,
) -> Result<PublishMediaSource> {
    let (syn_cat, syn_v, syn_a) = build_synthetic_media(video, audio);
    let step_us_default = 20_000i64;

    let (v_cfg, video_gops, from_video_file) = match (video, video_file) {
        (Some(codec), Some(path)) => {
            let raw = Bytes::from(
                std::fs::read(path)
                    .with_context(|| format!("failed to read --video-file '{path}'"))?,
            );
            let (cfg, gops) = parse_video_fixture(codec, &raw)?;
            (Some(Arc::new(cfg)), gops, true)
        }
        _ => {
            let gops = match syn_v {
                Some((_, kf, pf)) => vec![vec![
                    VideoAuSample {
                        is_keyframe: true,
                        total_bytes: kf.len(),
                        units: Arc::from([kf]),
                    },
                    VideoAuSample {
                        is_keyframe: false,
                        total_bytes: pf.len(),
                        units: Arc::from([pf]),
                    },
                ]],
                None => Vec::new(),
            };
            (syn_cat.video, gops, false)
        }
    };

    let (a_cfg, audio_packets) = match (audio, audio_file) {
        (Some(codec), Some(path)) => {
            let raw = Bytes::from(
                std::fs::read(path)
                    .with_context(|| format!("failed to read --audio-file '{path}'"))?,
            );
            let (cfg, pkts) = parse_adts_audio_fixture(codec, &raw)?;
            (Some(Arc::new(cfg)), pkts)
        }
        _ => {
            let pkts = match syn_a {
                Some((_, data)) => vec![(step_us_default, data)],
                None => Vec::new(),
            };
            (syn_cat.audio, pkts)
        }
    };

    Ok(PublishMediaSource {
        catalog: TrackCatalog {
            version: 1,
            video: v_cfg,
            audio: a_cfg,
            metadata: None,
        },
        video_codec: video,
        video_gops,
        from_video_file,
        audio_codec: audio,
        audio_packets,
    })
}

fn parse_video_fixture(
    codec: VideoCodec,
    raw: &Bytes,
) -> Result<(VideoCodecConfig, Vec<Vec<VideoAuSample>>)> {
    match codec {
        VideoCodec::H264 => {
            let nalus = xiu_codec::nalu::split_annexb_nalus(raw);
            let mut sps: Option<Bytes> = None;
            let mut pps: Option<Bytes> = None;
            let mut aus: Vec<VideoAuSample> = Vec::new();
            let mut cur: Vec<Bytes> = Vec::new();
            let mut cur_has_vcl = false;
            let mut cur_is_idr = false;

            let flush_au = |cur: &mut Vec<Bytes>,
                            has_vcl: &mut bool,
                            is_idr: &mut bool,
                            aus: &mut Vec<VideoAuSample>| {
                if *has_vcl && !cur.is_empty() {
                    let total_bytes = cur.iter().map(Bytes::len).sum();
                    let units: Arc<[Bytes]> = Arc::from(std::mem::take(cur));
                    aus.push(VideoAuSample {
                        is_keyframe: *is_idr,
                        units,
                        total_bytes,
                    });
                } else {
                    cur.clear();
                }
                *has_vcl = false;
                *is_idr = false;
            };

            for nalu in nalus {
                if nalu.is_empty() {
                    continue;
                }
                let ntype = nalu[0] & 0x1F;
                if ntype == 7 && sps.is_none() {
                    sps = Some(nalu.clone());
                } else if ntype == 8 && pps.is_none() {
                    pps = Some(nalu.clone());
                }
                if ntype == 9 {
                    flush_au(&mut cur, &mut cur_has_vcl, &mut cur_is_idr, &mut aus);
                    continue;
                }
                let is_vcl = (1..=5).contains(&ntype);
                if (is_vcl || matches!(ntype, 6..=8)) && cur_has_vcl {
                    flush_au(&mut cur, &mut cur_has_vcl, &mut cur_is_idr, &mut aus);
                }
                if is_vcl {
                    cur_has_vcl = true;
                    if ntype == 5 {
                        cur_is_idr = true;
                    }
                    cur.push(nalu);
                } else if ntype == 6 {
                    cur.push(nalu);
                }
            }
            flush_au(&mut cur, &mut cur_has_vcl, &mut cur_is_idr, &mut aus);

            let sps = sps.ok_or_else(|| anyhow!("H.264 fixture missing SPS NALU"))?;
            let pps = pps.ok_or_else(|| anyhow!("H.264 fixture missing PPS NALU"))?;
            let (width, height) = xiu_codec::h264::parse_sps_dimensions(&sps);
            let gops = group_aus_into_gops(aus)?;
            Ok((
                VideoCodecConfig::H264 {
                    sps,
                    pps,
                    width,
                    height,
                },
                gops,
            ))
        }
        VideoCodec::H265 => {
            let nalus = xiu_codec::nalu::split_annexb_nalus(raw);
            let mut vps: Option<Bytes> = None;
            let mut sps: Option<Bytes> = None;
            let mut pps: Option<Bytes> = None;
            let mut aus: Vec<VideoAuSample> = Vec::new();
            let mut cur: Vec<Bytes> = Vec::new();
            let mut cur_has_vcl = false;
            let mut cur_is_irap = false;

            let flush_au = |cur: &mut Vec<Bytes>,
                            has_vcl: &mut bool,
                            is_irap: &mut bool,
                            aus: &mut Vec<VideoAuSample>| {
                if *has_vcl && !cur.is_empty() {
                    let total_bytes = cur.iter().map(Bytes::len).sum();
                    let units: Arc<[Bytes]> = Arc::from(std::mem::take(cur));
                    aus.push(VideoAuSample {
                        is_keyframe: *is_irap,
                        units,
                        total_bytes,
                    });
                } else {
                    cur.clear();
                }
                *has_vcl = false;
                *is_irap = false;
            };

            for nalu in nalus {
                if nalu.len() < 2 {
                    continue;
                }
                let ntype = (nalu[0] >> 1) & 0x3F;
                match ntype {
                    32 if vps.is_none() => vps = Some(nalu.clone()),
                    33 if sps.is_none() => sps = Some(nalu.clone()),
                    34 if pps.is_none() => pps = Some(nalu.clone()),
                    _ => {}
                }
                if ntype == 35 {
                    flush_au(&mut cur, &mut cur_has_vcl, &mut cur_is_irap, &mut aus);
                    continue;
                }
                let is_vcl = ntype <= 31;
                let is_first_slice = is_vcl && nalu.len() > 2 && (nalu[2] & 0x80) != 0;
                if (is_first_slice || matches!(ntype, 32..=34 | 39)) && cur_has_vcl {
                    flush_au(&mut cur, &mut cur_has_vcl, &mut cur_is_irap, &mut aus);
                }
                if is_vcl {
                    cur_has_vcl = true;
                    if (16..=21).contains(&ntype) {
                        cur_is_irap = true;
                    }
                    cur.push(nalu);
                }
            }
            flush_au(&mut cur, &mut cur_has_vcl, &mut cur_is_irap, &mut aus);

            let vps = vps.ok_or_else(|| anyhow!("H.265 fixture missing VPS NALU"))?;
            let sps = sps.ok_or_else(|| anyhow!("H.265 fixture missing SPS NALU"))?;
            let pps = pps.ok_or_else(|| anyhow!("H.265 fixture missing PPS NALU"))?;
            let (width, height) = xiu_codec::h265::parse_hevc_sps_dimensions(&sps);
            let gops = group_aus_into_gops(aus)?;
            Ok((
                VideoCodecConfig::H265 {
                    vps,
                    sps,
                    pps,
                    width,
                    height,
                },
                gops,
            ))
        }
        VideoCodec::Av1 => {
            if raw.len() < 32 || &raw[0..4] != b"DKIF" {
                bail!("AV1 --video-file must be an IVF container starting with 'DKIF'");
            }
            let hdr_len = u16::from_le_bytes([raw[6], raw[7]]) as usize;
            let mut off = hdr_len.max(32);
            let mut seq_header_obu: Option<Bytes> = None;
            let mut aus = Vec::new();

            while off + 12 <= raw.len() {
                let sz = u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
                    as usize;
                off += 12;
                if off + sz > raw.len() {
                    break;
                }
                let frame_bytes = raw.slice(off..off + sz);
                off += sz;

                let obus = xiu_codec::av1::split_av1_obus(&frame_bytes);
                if obus.is_empty() {
                    continue;
                }
                for obu in &obus {
                    if !obu.is_empty()
                        && ((obu[0] >> 3) & 0x0F) == xiu_codec::av1::OBU_SEQUENCE_HEADER
                        && seq_header_obu.is_none()
                    {
                        seq_header_obu = Some(obu.clone());
                    }
                }
                let is_kf = xiu_codec::av1::is_av1_keyframe(&obus);
                let total_bytes = obus.iter().map(Bytes::len).sum();
                let units: Arc<[Bytes]> = Arc::from(obus.into_vec());
                aus.push(VideoAuSample {
                    is_keyframe: is_kf,
                    units,
                    total_bytes,
                });
            }

            let seq_obu = seq_header_obu
                .ok_or_else(|| anyhow!("AV1 IVF fixture missing OBU_SEQUENCE_HEADER"))?;
            let (raw_av1c, _, width, height) = xiu_codec::av1::build_av1c_from_seq_header(&seq_obu)
                .ok_or_else(|| anyhow!("failed to build av1C from OBU_SEQUENCE_HEADER"))?;
            let gops = group_aus_into_gops(aus)?;
            Ok((
                VideoCodecConfig::Av1 {
                    seq_header_obu: seq_obu,
                    raw_av1c,
                    width,
                    height,
                },
                gops,
            ))
        }
    }
}

fn group_aus_into_gops(aus: Vec<VideoAuSample>) -> Result<Vec<Vec<VideoAuSample>>> {
    let mut gops: Vec<Vec<VideoAuSample>> = Vec::new();
    for au in aus {
        if au.is_keyframe {
            gops.push(vec![au]);
        } else if let Some(last) = gops.last_mut() {
            last.push(au);
        }
    }
    if gops.is_empty() {
        bail!("video fixture contains no keyframe GOPs");
    }
    Ok(gops)
}

fn parse_adts_audio_fixture(
    codec: AudioCodec,
    raw: &Bytes,
) -> Result<(AudioCodecConfig, Vec<(i64, Bytes)>)> {
    let adts = xiu_codec::aac::parse_adts_frames(raw);
    let Some(first) = adts.first() else {
        bail!("--audio-file contains no valid ADTS AAC frames");
    };
    let sr = first.sample_rate.max(8_000);
    let ch = first.channels.max(1);
    let asc = first.asc.clone();
    let aac_dur_us = ((1024u64 * 1_000_000) / u64::from(sr)) as i64;

    match codec {
        AudioCodec::Aac => {
            let pkts: Vec<(i64, Bytes)> =
                adts.into_iter().map(|f| (aac_dur_us, f.raw_aac)).collect();
            Ok((
                AudioCodecConfig::Aac {
                    asc,
                    sample_rate: sr,
                    channels: ch,
                },
                pkts,
            ))
        }
        AudioCodec::Opus => {
            if let Some((out_sr, out_ch, mut bridge)) =
                xiu_codec::transcode::aac_to_opus_bridge(&asc, sr, ch)
            {
                let mut opus_pkts = Vec::new();
                let mut batch: SmallVec<[(i64, Bytes); 4]> = SmallVec::new();
                let mut pts = 0i64;
                for f in &adts {
                    batch.clear();
                    bridge(pts, &f.raw_aac, &mut batch);
                    for (_, opkt) in batch.drain(..) {
                        opus_pkts.push((20_000i64, opkt));
                    }
                    pts += aac_dur_us;
                }
                if !opus_pkts.is_empty() {
                    return Ok((
                        AudioCodecConfig::Opus {
                            sample_rate: out_sr,
                            channels: out_ch,
                        },
                        opus_pkts,
                    ));
                }
            }
            Ok((
                AudioCodecConfig::Opus {
                    sample_rate: 48_000,
                    channels: 2,
                },
                vec![(20_000i64, Bytes::from_static(&[0xF8, 0xFF, 0xFE]))],
            ))
        }
        other => bail!("unsupported MoQ audio codec {other:?}"),
    }
}

fn build_synthetic_media(
    video: Option<VideoCodec>,
    audio: Option<AudioCodec>,
) -> SyntheticMediaBundle {
    // 64x64 H.264 High Profile SPS + PPS
    let h264_sps = Bytes::from_static(&[
        0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
        0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
    ]);
    let h264_pps = Bytes::from_static(&[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);

    let (v_cfg, v_sample) = match video {
        Some(VideoCodec::H264) => (
            Some(Arc::new(VideoCodecConfig::H264 {
                sps: h264_sps,
                pps: h264_pps,
                width: 64,
                height: 64,
            })),
            Some((
                VideoCodec::H264,
                Bytes::from_static(&[0x65, 0x88, 0x84, 0x00, 0x10]),
                Bytes::from_static(&[0x41, 0x9A, 0x22, 0x11]),
            )),
        ),
        Some(VideoCodec::H265) => {
            let vps = Bytes::from_static(&[
                0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00,
                0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3C, 0x95, 0x98, 0x09,
            ]);
            let sps = Bytes::from_static(&[
                0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
                0x00, 0x03, 0x00, 0x3C, 0xA0, 0x08, 0x08, 0x04, 0x16, 0x59, 0x59, 0xA4, 0x93,
            ]);
            let pps = Bytes::from_static(&[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40]);
            (
                Some(Arc::new(VideoCodecConfig::H265 {
                    vps,
                    sps,
                    pps,
                    width: 64,
                    height: 64,
                })),
                Some((
                    VideoCodec::H265,
                    Bytes::from_static(&[0x26, 0x01, 0xAF, 0x01]),
                    Bytes::from_static(&[0x02, 0x01, 0xD0, 0x02]),
                )),
            )
        }
        Some(VideoCodec::Av1) => {
            let seq_obu = Bytes::from_static(&[
                0x0A, 0x0A, 0x00, 0x00, 0x00, 0x04, 0x1F, 0xF8, 0x1F, 0xF8, 0x20, 0x40,
            ]);
            let raw_av1c = Bytes::from_static(&[
                0x81, 0x00, 0x0C, 0x00, 0x0A, 0x0A, 0x00, 0x00, 0x00, 0x04, 0x1F, 0xF8, 0x1F, 0xF8,
                0x20, 0x40,
            ]);
            (
                Some(Arc::new(VideoCodecConfig::Av1 {
                    seq_header_obu: seq_obu,
                    raw_av1c,
                    width: 64,
                    height: 64,
                })),
                Some((
                    VideoCodec::Av1,
                    Bytes::from_static(&[0x32, 0x03, 0x10, 0xAA, 0xBB]),
                    Bytes::from_static(&[0x32, 0x03, 0x30, 0xCC, 0xDD]),
                )),
            )
        }
        None => (None, None),
    };

    let (a_cfg, a_sample) = match audio {
        Some(AudioCodec::Opus) => (
            Some(Arc::new(AudioCodecConfig::Opus {
                sample_rate: 48_000,
                channels: 2,
            })),
            Some((AudioCodec::Opus, Bytes::from_static(&[0xF8, 0xFF, 0xFE]))),
        ),
        Some(AudioCodec::Aac) => (
            Some(Arc::new(AudioCodecConfig::Aac {
                asc: Bytes::from_static(&[0x11, 0x90]),
                sample_rate: 48_000,
                channels: 2,
            })),
            Some((
                AudioCodec::Aac,
                Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            )),
        ),
        _ => (None, None),
    };

    let cat = TrackCatalog {
        version: 1,
        video: v_cfg,
        audio: a_cfg,
        metadata: None,
    };
    (cat, v_sample, a_sample)
}

async fn write_req_msg(send: &mut MoqSendStream, msg: &RequestMessage) -> Result<()> {
    let mut buf = BytesMut::new();
    msg.encode(&mut buf)?;
    send.write_chunk(buf.freeze()).await?;
    Ok(())
}

async fn read_req_msg(recv: &mut MoqRecvStream) -> Result<Option<RequestMessage>> {
    let mut buf = BytesMut::new();
    read_req_msg_with_buf(recv, &mut buf).await
}

async fn read_req_msg_with_buf(
    recv: &mut MoqRecvStream,
    buf: &mut BytesMut,
) -> Result<Option<RequestMessage>> {
    loop {
        if !buf.is_empty() {
            match RequestMessage::decode_frame(buf) {
                Ok((msg, used)) => {
                    buf.advance(used);
                    return Ok(Some(msg));
                }
                Err(MoqError::UnexpectedEof) => {}
                Err(e) => return Err(anyhow!(e)),
            }
        }
        let Some(chunk) = recv.read_chunk(8192).await? else {
            if buf.is_empty() {
                return Ok(None);
            }
            bail!("truncated request message before FIN");
        };
        buf.extend_from_slice(&chunk);
    }
}

async fn send_single_obj_subgroup(
    session: &MoqTransportSession,
    track_alias: u64,
    group_id: u64,
    prio: u8,
    payload: Bytes,
) -> Result<()> {
    let mut uni = session.open_uni().await?;
    let hdr = GroupHeader::live_gop(track_alias, group_id, prio);
    let mut buf = BytesMut::with_capacity(16 + payload.len());
    hdr.encode(&mut buf)?;
    let mut w = SubgroupWriter::new(hdr.flags);
    w.encode_object(&SubgroupObject::normal(0, payload), &mut buf)?;
    uni.write_chunk(buf.freeze()).await?;
    uni.finish().await?;
    let _ = MoqTransportMode::RawQuic;
    Ok(())
}
