use std::{net::TcpListener, process::Command};
use xiu::{
    config::{Config, LogConfig, LogFile},
    logger,
    service::Service,
};

// These tests hand a reserved port to a new listener via configuration.
// Serialize the handoff so another test cannot claim the port in between.
static LISTENER_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xiu"));
    command.env_remove("RUST_LOG");
    command
}

#[test]
fn command_line_help_and_configuration_errors() {
    let help = binary().output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--rtmp"));

    let dir = std::env::temp_dir().join(format!("xiu-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("broken.toml"), "[rtsp").unwrap();
    for (args, message) in [
        (vec!["--api", "8081"], "at least one ingress"),
        (
            vec!["--config", "bad.json"],
            "unsupported configuration format",
        ),
        (vec!["--config", "missing.toml"], "config IO error"),
        (vec!["--config", "broken.toml"], "TOML parse error"),
        (vec!["--rtsp", "0"], "at least one listener"),
        (vec!["--moq", "0"], "at least one listener"),
        (vec!["--webrtc", "0"], "at least one listener"),
        (vec!["--srt", "0"], "at least one listener"),
        (vec!["--rtmp", "1935", "--httpflv", "1935"], "1935"),
        (
            vec!["--config", "broken.toml", "--log", "warn"],
            "cannot be used",
        ),
    ] {
        let out = binary().current_dir(&dir).args(&args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(message), "{args:?}: {error}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cli_and_toml_choose_matching_defaults() {
    let defaults: Config = toml::from_str(
        "[rtmp]\n[rtsp]\n[webrtc]\n[srt]\n[moq]\n[httpflv]\n[hls]\n[api]\n[webhooks]\n[log.file]",
    )
    .unwrap();
    defaults.validate().unwrap();
    let cli = Config::from_cli(
        Some(1935),
        Some(554),
        Some(8900),
        Some(9000),
        Some(4443),
        Some(8080),
        Some(8081),
        Some(8000),
        "info".into(),
    );
    cli.validate().unwrap();
    macro_rules! compare {
        ($($name:ident),*) => {$(
            let expected = defaults.$name.unwrap();
            let actual = cli.$name.unwrap();
            assert_eq!((actual.bind,actual.port),(expected.bind,expected.port),stringify!($name));
        )*}
    }
    compare!(rtmp, rtsp, webrtc, srt, moq, httpflv, hls, api);
    assert_eq!(defaults.webhooks.unwrap().to_hub_config().timeout_ms, 3000);
    let log = defaults.log.unwrap().file.unwrap();
    assert_eq!(log.path, "./logs");
    assert_eq!(log.rotate, "day");
}

#[test]
fn invalid_log_settings_have_actionable_errors() {
    for key in ["level", "filter", "file.path", "file.prefix"] {
        let log: LogConfig = toml::from_str(&format!("{key}='  '")).unwrap();
        assert!(log
            .validate()
            .unwrap_err()
            .to_string()
            .contains(&format!("log.{key}")));
        if let Some(file) = log.file {
            assert!(logger::build_non_blocking_file(&file).is_err());
        }
    }
    for rotate in ["minute", "hour", "day", "never"] {
        assert!(logger::parse_rotation(rotate).is_ok());
    }
    assert!(logger::parse_rotation("week").is_err());
    let file: LogFile = toml::from_str("enabled=false\npath=''\nprefix=''").unwrap();
    LogConfig {
        file: Some(file),
        ..Default::default()
    }
    .validate()
    .unwrap();
}

#[tokio::test]
async fn occupied_listeners_report_protocol_and_release_earlier_bindings() {
    let _guard = LISTENER_TEST.lock().await;
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    for (name, label) in [
        ("rtsp", "RTSP"),
        ("httpflv", "HTTP-FLV"),
        ("hls", "HLS"),
        ("api", "API"),
    ] {
        let early = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let cfg = toml::from_str(&format!(
            "[rtmp]\nbind='127.0.0.1'\nport={}\n[{name}]\nbind='127.0.0.1'\nport={port}",
            early.port()
        ))
        .unwrap();
        let mut service = Service::new(cfg);
        let err = service.run().await.unwrap_err().to_string();
        assert!(
            err.contains(label) && err.contains(&port.to_string()),
            "{err}"
        );
        service.shutdown().await;
        assert!(TcpListener::bind(early).is_ok());
    }
}

#[tokio::test]
async fn relay_and_webhook_tasks_stop_and_release_listeners() {
    let _guard = LISTENER_TEST.lock().await;
    let reserved: Vec<_> = (0..4)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let ports: Vec<_> = reserved
        .iter()
        .map(|l| l.local_addr().unwrap().port())
        .collect();
    let cfg: Config = toml::from_str(&format!(
        r#"
        [auth]
        password="test"
        [webhooks]
        [rtmp]
        bind="127.0.0.1"
        port={}
        [rtmp.auth]
        algorithm="simple"
        push_enabled=true
        pull_enabled=true
        [[rtmp.push]]
        enabled=false
        address="127.0.0.1"
        [[rtmp.push]]
        address="127.0.0.1"
        [rtmp.pull]
        address="127.0.0.1"
        [rtsp]
        bind="127.0.0.1"
        port={}
        [rtsp.auth]
        algorithm="simple"
        push_enabled=true
        [httpflv]
        bind="127.0.0.1"
        port={}
        [httpflv.auth]
        algorithm="simple"
        pull_enabled=true
        [hls]
        bind="127.0.0.1"
        port={}
        mode="eager_record"
        [hls.auth]
        algorithm="simple"
        [hls.s3]
        bucket="fixtures"
        region="us-east-1"
        endpoint="http://127.0.0.1:1"
        access_key="fixture"
        secret_key="fixture"
        prefix="media"
    "#,
        ports[0], ports[1], ports[2], ports[3]
    ))
    .unwrap();
    let upload = cfg.hls.as_ref().unwrap().remuxer_config().s3.unwrap();
    assert_eq!(upload.bucket, "fixtures");
    assert_eq!(upload.prefix.as_deref(), Some("media"));
    drop(reserved);
    let mut service = Service::new(cfg);
    service.run().await.unwrap();
    tokio::task::yield_now().await;
    service.shutdown().await;
    service.shutdown().await;
    for port in ports {
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn termination_flushes_text_and_json_logs_after_runtime_filter_reload() {
    let _guard = LISTENER_TEST.lock().await;
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        time::{sleep, timeout},
    };
    for format in ["text", "json"] {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("xiu-log-{}-{format}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = format!(
            r#"
[api]
bind="127.0.0.1"
port={}
[log]
filter="info"
format="{format}"
[log.file]
path="."
prefix="server"
rotate="never"
"#,
            addr.port()
        );
        std::fs::write(dir.join("test.toml"), cfg).unwrap();
        let mut cmd = tokio::process::Command::from(binary());
        cmd.current_dir(&dir)
            .args(["-c", "test.toml"])
            .kill_on_drop(true);
        if format == "json" {
            cmd.env("RUST_LOG", "debug");
        }
        let mut child = cmd.spawn().unwrap();
        let reload_and_shutdown = async {
            let mut stream = loop {
                if let Ok(s) = TcpStream::connect(addr).await {
                    break s;
                }
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "server exited before listening"
                );
                sleep(Duration::from_millis(30)).await;
            };
            let body = r#"{"filter":"info"}"#;
            let request = format!("PUT /api/log HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len());
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).await.unwrap();
            assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
            let status = Command::new("kill")
                .arg("-TERM")
                .arg(child.id().unwrap().to_string())
                .status()
                .unwrap();
            assert!(status.success());
            assert!(child.wait().await.unwrap().success());
        };
        timeout(Duration::from_secs(15), reload_and_shutdown)
            .await
            .unwrap();
        let log = std::fs::read_to_string(dir.join("server.log")).unwrap();
        assert!(log.contains("shutting down xiu services"), "{log}");
        if format == "json" {
            for line in log.lines() {
                assert!(
                    serde_json::from_str::<serde_json::Value>(line).unwrap()["message"].is_string()
                );
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
