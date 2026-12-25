# Introduction

This is a pure-Rust RTMP and **Enhanced RTMP (v1/v2)** library built on top of `xiu-core` (`Hub` + zero-copy `GopRingBuffer`). It supports H.264 (`avc1`), H.265 (`hvc1` + automatic `CodecID=12` fallback for legacy peers), AV1 (`av01`), AAC (`mp4a`), and zero-transcode Opus (`Opus`), along with per-connection `fourCcList` / `FourCcInfoMap` / `capsEx` negotiation, `ModEx` nanosecond timestamps, Multitrack default track ingest, HDR `colorInfo` metadata, graceful `ReconnectRequest`, and pull/push cluster relays.

# Examples

## Client

You can use this library to push or pull RTMP streams; refer to `application/pprtmp`.

## Single Server

```rust
use anyhow::Result;
use rtmp::rtmp::RtmpServer;
use xiu_core::hub::Hub;

fn start_single_server() {
    let hub = Hub::new();
    let mut rtmp_server = RtmpServer::new("0.0.0.0:1935".to_string(), hub, 1, None, None);
    tokio::spawn(async move {
        if let Err(err) = rtmp_server.run().await {
            tracing::error!("rtmp server error: {err}");
        }
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    start_single_server();
    tokio::signal::ctrl_c().await?;
    Ok(())
}
```

## Cluster

```rust
use anyhow::Result;
use rtmp::{
    relay::{pull_client::PullClient, push_client::PushClient},
    rtmp::RtmpServer,
};
use std::sync::Arc;
use tokio::sync::mpsc;
use xiu_core::hub::Hub;

fn start_cluster() {
    let hub = Hub::new();

    // Push local streams to upstream 192.168.0.2:1935
    let mut push_client = PushClient::new("192.168.0.2:1935".to_string(), Arc::clone(&hub));
    tokio::spawn(async move {
        if let Err(err) = push_client.run().await {
            tracing::error!("push client error: {err}");
        }
    });

    // Pull missing streams on demand from origin 192.168.0.3:1935
    let (pull_tx, pull_rx) = mpsc::channel(64);
    hub.set_pull_trigger(pull_tx);
    let mut pull_client = PullClient::new("192.168.0.3:1935".to_string(), Arc::clone(&hub), pull_rx);
    tokio::spawn(async move {
        if let Err(err) = pull_client.run().await {
            tracing::error!("pull client error: {err}");
        }
    });

    // Local RTMP server
    let mut rtmp_server = RtmpServer::new("0.0.0.0:1935".to_string(), hub, 1, None, None);
    tokio::spawn(async move {
        if let Err(err) = rtmp_server.run().await {
            tracing::error!("rtmp server error: {err}");
        }
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    start_cluster();
    tokio::signal::ctrl_c().await?;
    Ok(())
}
```

For a complete server setup, refer to `application/xiu/src/service.rs`.
