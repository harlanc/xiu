use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    process::Command,
    time::{timeout, Duration},
};

fn binary() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pprtmp"));
    cmd.kill_on_drop(true).env_remove("RUST_LOG");
    cmd
}

#[tokio::test]
async fn relay_requires_input_and_output_urls() {
    let help = binary().output().await.unwrap();
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("--pull_rtmp_url") && text.contains("--push_rtmp_url"));
    let missing = binary()
        .args(["-i", "rtmp://localhost/live/in"])
        .output()
        .await
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--push_rtmp_url"));
}

#[cfg(unix)]
#[tokio::test]
async fn relay_opens_both_connections_and_exits_on_interrupt() {
    let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = binary()
        .arg("-i")
        .arg(format!("rtmp://{}/live/in", source.local_addr().unwrap()))
        .arg("-o")
        .arg(format!("rtmp://{}/live/out", sink.local_addr().unwrap()))
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(15), async {
        let mut sockets = Vec::new();
        for endpoint in [source, sink] {
            let (mut socket, _) = endpoint.accept().await.unwrap();
            let mut handshake = [0u8; 1537];
            socket.read_exact(&mut handshake).await.unwrap();
            assert_eq!(handshake[0], 3);
            sockets.push(socket);
        }
        let status = Command::new("kill")
            .arg("-INT")
            .arg(child.id().unwrap().to_string())
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .unwrap();
}
