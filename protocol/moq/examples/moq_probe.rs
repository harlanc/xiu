//! Native `xmoq` bidirectional probe (`moqt-22` + `MSF draft-01` + `LOC draft-04`)
//! supporting Raw QUIC (`moqt://`) and HTTP/3 WebTransport (`https://` or `http://` with
//! automatic `GET /certificate.sha256` fingerprint bootstrap).

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use bytes::{Buf, Bytes, BytesMut};
use clap::{value_parser, Arg, Command};
use parking_lot::Mutex;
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
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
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
                while ControlMessage::decode_frame(&peek).is_err() {
                    let Some(more) = recv.read_chunk(4096).await.ok().flatten() else {
                        break;
                    };
                    peek.extend_from_slice(&more);
                }
                if let Some(tx) = tx_opt.take() {
                    let _ = tx.send(());
                }
                // Keep reading server control stream (e.g. GOAWAY) until session ends.
                while recv.read_chunk(1024).await.ok().flatten().is_some() {}
                break;
            } else {
                // Should not happen before SUBSCRIBE on client, stash if needed.
                let _ = early_unis_bg;
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(5), ctrl_ok_rx)
        .await
        .context("timed out waiting for server SETUP")??;

    Ok(ConnectedProbe {
        _endpoint: endpoint,
        session,
        _local_ctrl: local_ctrl,
        default_namespace,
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

    let (track_cat, sample_video, sample_audio) = build_synthetic_media(args.video, args.audio);
    let msf_bytes =
        MsfCatalog::from_track_catalog(&track_cat, Some(1_765_000_000_000)).to_json_bytes()?;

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

        stream_synthetic_gops(
            &probe.session,
            video_alias,
            audio_alias,
            sample_video.as_ref(),
            sample_audio.as_ref(),
            args.gops,
            args.frames_per_gop,
            args.interval_ms,
        )
        .await?;

        tokio::time::sleep(Duration::from_millis(args.hold_ms)).await;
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

        stream_synthetic_gops(
            &probe.session,
            v_bi.as_ref().map(|_| 1),
            a_bi.as_ref().map(|_| 2),
            sample_video.as_ref(),
            sample_audio.as_ref(),
            args.gops,
            args.frames_per_gop,
            args.interval_ms,
        )
        .await?;

        tokio::time::sleep(Duration::from_millis(args.hold_ms)).await;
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

#[allow(clippy::too_many_arguments)]
async fn stream_synthetic_gops(
    session: &MoqTransportSession,
    video_alias: Option<u64>,
    audio_alias: Option<u64>,
    sample_video: Option<&(VideoCodec, Bytes, Bytes)>,
    sample_audio: Option<&(AudioCodec, Bytes)>,
    gops: usize,
    frames_per_gop: usize,
    interval_ms: u64,
) -> Result<()> {
    let mut pts_norm = LocPtsNormalizer::new();
    let mut pts_us = 0i64;
    let step_us = (interval_ms.max(1) * 1_000) as i64;

    let mut audio_uni = if let Some(a_alias) = audio_alias {
        let mut u = session.open_uni().await?;
        let hdr = GroupHeader::live_gop(a_alias, 0, 32);
        let mut hbuf = BytesMut::new();
        hdr.encode(&mut hbuf)?;
        u.write_chunk(hbuf.freeze()).await?;
        Some((u, SubgroupWriter::new(hdr.flags), 0u64))
    } else {
        None
    };

    for gop_idx in 0..gops {
        let mut video_uni = if let Some(v_alias) = video_alias {
            let mut u = session.open_uni().await?;
            let hdr = GroupHeader::live_gop(v_alias, gop_idx as u64, 128);
            let mut hbuf = BytesMut::new();
            hdr.encode(&mut hbuf)?;
            u.write_chunk(hbuf.freeze()).await?;
            Some((u, SubgroupWriter::new(hdr.flags)))
        } else {
            None
        };

        for f_idx in 0..frames_per_gop.max(1) {
            if let (Some((u, w)), Some((v_codec, kf_unit, pf_unit))) =
                (video_uni.as_mut(), sample_video)
            {
                let is_kf = f_idx == 0;
                let unit = if is_kf {
                    kf_unit.clone()
                } else {
                    pf_unit.clone()
                };
                let total_bytes = unit.len();
                let vf = MediaFrame {
                    dts_us: pts_us,
                    pts_us,
                    payload: FramePayload::Video {
                        codec: *v_codec,
                        is_keyframe: is_kf,
                        units: Arc::from([unit]),
                        total_bytes,
                    },
                };
                let loc = pack_media_frame(&vf, &mut pts_norm)?.unwrap();
                let mut obuf = BytesMut::new();
                w.encode_object(&SubgroupObject::normal(f_idx as u64, loc), &mut obuf)?;
                u.write_chunk(obuf.freeze()).await?;
            }

            if let (Some((au, aw, a_obj_id)), Some((a_codec, a_data))) =
                (audio_uni.as_mut(), sample_audio)
            {
                let af = MediaFrame {
                    dts_us: pts_us,
                    pts_us,
                    payload: FramePayload::Audio {
                        codec: *a_codec,
                        data: a_data.clone(),
                    },
                };
                let loc = pack_media_frame(&af, &mut pts_norm)?.unwrap();
                let mut obuf = BytesMut::new();
                aw.encode_object(&SubgroupObject::normal(*a_obj_id, loc), &mut obuf)?;
                *a_obj_id += 1;
                au.write_chunk(obuf.freeze()).await?;
            }

            pts_us += step_us;
            if interval_ms > 0 {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
            }
        }

        if let Some((mut u, _)) = video_uni {
            u.finish().await?;
        }
    }

    if let Some((mut au, _, _)) = audio_uni {
        au.finish().await?;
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
