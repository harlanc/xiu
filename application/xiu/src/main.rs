use anyhow::{bail, Result};
use clap::{value_parser, Arg, Command};
use std::env;
use std::time::Duration;
use xiu::{
    config::{self, Config, LogConfig, RuntimeMode},
    logger,
    service::Service,
};

fn parse_env_bool(key: &str) -> Option<bool> {
    match env::var(key).ok()?.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => Some(false),
        "1" | "true" | "on" | "yes" => Some(true),
        _ => None,
    }
}

fn parse_runtime_mode(raw: &str) -> Option<RuntimeMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "current" | "single" | "current_thread" => Some(RuntimeMode::Current),
        "multi" | "multi_thread" => Some(RuntimeMode::Multi),
        _ => None,
    }
}

fn main() -> Result<()> {
    let mut cmd = Command::new("XIU")
        .bin_name("xiu")
        .version(env!("CARGO_PKG_VERSION"))
        .author("HarlanC <contact@openmedia.rs>")
        .about("A lightweight, zero-copy live media server in pure Rust.")
        .arg(
            Arg::new("config_file_path")
                .long("config")
                .short('c')
                .value_name("path")
                .help("Specify the xiu v2 TOML configuration file path.")
                .value_parser(value_parser!(String))
                .conflicts_with_all([
                    "rtmp", "rtsp", "webrtc", "srt", "moq", "httpflv", "hls", "api", "log",
                ]),
        )
        .arg(
            Arg::new("runtime")
                .long("runtime")
                .value_name("mode")
                .help("Tokio runtime mode: 'multi' (default) or 'current' (single-thread).")
                .value_parser(["multi", "current", "single"]),
        )
        .arg(
            Arg::new("rtmp")
                .long("rtmp")
                .short('r')
                .value_name("port")
                .help("Specify the RTMP listening port (e.g. 1935).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("rtsp")
                .long("rtsp")
                .short('t')
                .value_name("port")
                .help("Specify the RTSP listening port (e.g. 554).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("webrtc")
                .long("webrtc")
                .short('w')
                .value_name("port")
                .help("Specify the WebRTC (WHIP/WHEP) listening port (e.g. 8900).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("srt")
                .long("srt")
                .short('u')
                .value_name("port")
                .help("Specify the SRT UDP listening port (e.g. 9000).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("moq")
                .long("moq")
                .short('m')
                .value_name("port")
                .help("Specify the Media over QUIC (moqt-22 + WebTransport) port (e.g. 4443).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("httpflv")
                .long("httpflv")
                .short('f')
                .value_name("port")
                .help("Specify the HTTP-FLV listening port (e.g. 8080).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("hls")
                .long("hls")
                .short('s')
                .value_name("port")
                .help("Specify the HLS listening port (e.g. 8081).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("api")
                .long("api")
                .short('a')
                .value_name("port")
                .help("Specify the loopback management HTTP API port (e.g. 8000).")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("log")
                .long("log")
                .short('l')
                .value_name("level")
                .help("Specify the log level.")
                .value_parser(["trace", "debug", "info", "warn", "error"]),
        );

    if env::args().len() == 1 {
        cmd.print_help()?;
        return Ok(());
    }

    let matches = cmd.get_matches();
    let config = if let Some(path) = matches.get_one::<String>("config_file_path") {
        config::load(path).map_err(|e| anyhow::anyhow!("{path}: {e}"))?
    } else {
        let rtmp_port = matches.get_one::<u16>("rtmp").copied();
        let rtsp_port = matches.get_one::<u16>("rtsp").copied();
        let webrtc_port = matches.get_one::<u16>("webrtc").copied();
        let srt_port = matches.get_one::<u16>("srt").copied();
        let moq_port = matches.get_one::<u16>("moq").copied();
        let httpflv_port = matches.get_one::<u16>("httpflv").copied();
        let hls_port = matches.get_one::<u16>("hls").copied();
        let api_port = matches.get_one::<u16>("api").copied();
        if rtmp_port.is_none()
            && rtsp_port.is_none()
            && webrtc_port.is_none()
            && srt_port.is_none()
            && moq_port.is_none()
        {
            bail!("when not using --config, enable at least one ingress protocol (--rtmp, --rtsp, --webrtc, --srt, or --moq)");
        }
        let log_level = matches
            .get_one::<String>("log")
            .cloned()
            .unwrap_or_else(|| String::from("info"));
        Config::from_cli(
            rtmp_port,
            rtsp_port,
            webrtc_port,
            srt_port,
            moq_port,
            httpflv_port,
            hls_port,
            api_port,
            log_level,
        )
    };

    // Precedence: ENV > CLI --runtime > config.toml [runtime] > defaults
    let runtime_mode = env::var("XIU_RUNTIME")
        .ok()
        .and_then(|v| parse_runtime_mode(&v))
        .or_else(|| {
            matches
                .get_one::<String>("runtime")
                .and_then(|v| parse_runtime_mode(v))
        })
        .unwrap_or(config.runtime.mode);

    let worker_threads = env::var("XIU_WORKER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .or(config.runtime.worker_threads);

    let merged_write_ms = env::var("XIU_MERGED_WRITE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(config.runtime.merged_write_ms);

    let gop_cache = parse_env_bool("XIU_GOP_CACHE").unwrap_or(config.runtime.gop_cache);

    xiu_core::ring::configure_merged_write_window(Duration::from_millis(merged_write_ms));
    xiu_core::ring::configure_gop_cache(gop_cache);

    let rt = match runtime_mode {
        RuntimeMode::Current => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?,
        RuntimeMode::Multi => {
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.enable_all();
            if let Some(n) = worker_threads {
                builder.worker_threads(n);
            }
            builder.build()?
        }
    };

    rt.block_on(async_main(config))
}

async fn async_main(config: Config) -> Result<()> {
    let default_log = LogConfig::default();
    let _log_guard = logger::init(config.log.as_ref().unwrap_or(&default_log))?;

    let mut service = Service::new(config);
    service.run().await?;

    wait_for_shutdown_signal().await;
    service.shutdown().await;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
