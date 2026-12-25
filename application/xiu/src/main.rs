use anyhow::{bail, Result};
use clap::{value_parser, Arg, Command};
use std::env;
use xiu::{
    config::{self, Config, LogConfig},
    logger,
    service::Service,
};

#[tokio::main]
async fn main() -> Result<()> {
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
