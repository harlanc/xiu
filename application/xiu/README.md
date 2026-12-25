<p align="center" width="100%">
    <img width="20%" src="https://raw.githubusercontent.com/harlanc/xiu/master/docs/xiu-logo.svg">
</p>

![XIU](https://img.shields.io/:XIU-blue.svg)[![crates.io](https://img.shields.io/crates/v/xiu.svg)](https://crates.io/crates/xiu)
[![crates.io](https://img.shields.io/crates/d/xiu.svg)](https://crates.io/crates/xiu) [![](https://img.shields.io/docker/pulls/openmediars/xiu)](https://hub.docker.com/r/openmediars/xiu/tags) [![](https://app.travis-ci.com/harlanc/xiu.svg?branch=master)](https://app.travis-ci.com/github/harlanc/xiu)
[![](https://img.shields.io/discord/894502149764034560?logo=discord)](https://discord.gg/gS5wBRtpcB)


[中文文档](https://github.com/harlanc/xiu/blob/master/README_CN.md)

Xiu is a simple, high-performance, and secure live media server written in pure Rust powered by a zero-copy microkernel. It supports popular live protocols including RTMP, RTSP, WebRTC (WHIP/WHEP), SRT, Media over QUIC (`moqt-22` over HTTP/3 WebTransport & Raw QUIC), HLS / LL-HLS, and HTTP-FLV, with seamless `5×7 = 35` cross-protocol remuxing.

## Protocol Conversion Matrix

Rows are **input (ingest)** protocols and columns are **output (egress)** protocols. Powered by the zero-copy `xiu-core` microkernel, all 5 ingest protocols can be remuxed to any of the 7 egress protocols (`5×7 = 35` routes, with automatic on-demand Opus ↔ AAC audio transcoding when `audio-transcode` is enabled):

| Input \ Output | RTMP | RTSP | WebRTC (WHEP) | SRT | HTTP-FLV | HLS / LL-HLS | MoQ (`moqt-22` + MSF) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **RTMP / E-RTMP** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **RTSP** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **WebRTC (WHIP)** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **SRT** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **MoQ (`moqt-22` + MSF)** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |

## Features
- [x] Support multiple platforms (Linux/macOS/Windows).
- [x] Support RTMP & Enhanced RTMP (v1/v2).
  - [x] Support publishing and subscribing H.264 (`avc1`), H.265 (`hvc1` & legacy `CodecID=12`), AV1 (`av01`), AAC (`mp4a`), and zero-transcode Opus (`Opus`) streams.
  - [x] Support per-connection FourCC / `FourCcInfoMap` / `capsEx` capability negotiation (automatic `0x1C` fallback for legacy RTMP clients), `ModEx` nanosecond timestamps, Multitrack default track ingest, HDR `colorInfo` metadata, and graceful `ReconnectRequest`.
  - [x] Support GOP cache (zero-copy `GopRingBuffer`) for instant playback.
  - [x] Support protocol conversion from RTMP to RTSP/WebRTC/SRT/MoQ/HTTP-FLV/HLS (including CMAF `fMP4` & `LL-HLS`).
  - [x] Support cluster relay (static push & pull with Enhanced RTMP capability negotiation).
- [x] Support RTSP.
  - [x] Support publishing or subscribing H.265/H.264/AV1/AAC/Opus/G.711 streams over both TCP (Interleaved) and UDP.
  - [x] Support protocol conversion from RTSP to RTMP/WebRTC/SRT/MoQ/HLS/HTTP-FLV.
- [x] Support WebRTC (WHIP/WHEP).
  - [x] Sans-IO single-UDP-port media multiplexing (`udp_port`, `public_ips` 1:1 NAT host candidates) with fail-fast pre-binding.
  - [x] Support publishing and subscribing H.264, H.265, and AV1 (AOM AV1 RTP v1.0) video + Opus/G.711 audio via WHIP & WHEP.
  - [x] Support built-in zero-dependency WHIP/WHEP browser player (`GET /{app}/{stream}`) & publisher (`GET /{app}/{stream}/publish`).
  - [x] Support on-demand audio transcoding (Opus ↔ AAC) and cross-protocol conversion to/from Enhanced RTMP/RTSP/SRT/MoQ/HLS/HTTP-FLV.
- [x] Support SRT (Pure Safe Rust Live SRT).
  - [x] Support publishing and subscribing MPEG-TS over SRT (Caller/Listener with StreamID routing).
  - [x] Support AES encryption via passphrase (`pbkeylen`: 16/24/32) and configurable latency.
  - [x] Support cross-protocol conversion to/from RTMP/RTSP/WebRTC/MoQ/HTTP-FLV/HLS.
- [x] Support Media over QUIC (`xmoq`: Pure Safe Rust `moqt-22` + `MSF draft-01` + `LOC draft-04`).
  - [x] Single UDP port multiplexing HTTP/3 WebTransport (`h3`, `WT-Protocol: moqt-22`) and Raw QUIC (`ALPN: moqt-22`).
  - [x] Dual ingest modes (`PUBLISH_NAMESPACE` reverse-subscribe & direct `PUBLISH`), lossless `.msf` suffix routing, `SUBSCRIBE_NAMESPACE` live stream discovery, and GOP-prioritized Subgroup streaming (`H.264`/`H.265`/`AV1` + zero-transcode `Opus`/`AAC` & `?audio=aac|opus` on-demand transcoding).
  - [x] Automatic 13-day ECDSA P-256 self-signed TLS generation, `GET /certificate.sha256` CORS bootstrap, and built-in zero-dependency WebTransport + WebCodecs browser player (`GET /{app}/{stream}`) & publisher (`GET /{app}/{stream}/publish`).
- [x] Support HTTP-FLV & HLS / LL-HLS protocols.
  - [x] HTTP-FLV: Standard Enhanced FLV (`hvc1`, `av01`, `?audio=opus`) by default, with `legacy_hevc` config and per-request `?hevc=legacy|enhanced` overrides.
  - [x] HLS: Classic `mpegts`, CMAF `fMP4`, and Low-Latency HLS (`low_latency` with H.264 / H.265 `hvc1` / AV1 `av01`, blocking playlist reload, `#EXT-X-PRELOAD-HINT`, delta updates, and optional native HTTPS + HTTP/2).
- [x] Support configuring the service using command line or a v2 TOML configuration file.
- [x] Support HTTP API (including Prometheus `/metrics` and runtime log filter hot-reload via `GET/PUT /api/log`), non-blocking structured `tracing` logs (Text/JSON + file rotation + cross-task `trace_id`), and webhook notifications (`on_publish`, `on_unpublish`, `on_play`, `on_stop`, `on_hls`).
- [x] Support token authentication.
- [x] Support recording live streams into HLS files (m3u8 + ts).


## Preparation
#### Install Rust and Cargo

[Document](https://doc.rust-lang.org/cargo/getting-started/installation.html)

## Install and run 

There are two ways to install xiu :
 
 - Using cargo to install
 - Building from source


### Install using cargo

Issue the following command to install xiu:

    cargo install xiu
Start the service with the following command to get help:

    xiu -h
    A lightweight, zero-copy live media server in pure Rust.

    Usage: xiu [OPTIONS]

    Options:
      -c, --config <path>   Specify the xiu v2 TOML configuration file path.
      -r, --rtmp <port>     Specify the RTMP listening port (e.g. 1935).
      -t, --rtsp <port>     Specify the RTSP listening port (e.g. 554).
      -w, --webrtc <port>   Specify the WebRTC (WHIP/WHEP) listening port (e.g. 8900).
      -u, --srt <port>      Specify the SRT UDP listening port (e.g. 9000).
      -m, --moq <port>      Specify the Media over QUIC (moqt-22 + WebTransport) port (e.g. 4443).
      -f, --httpflv <port>  Specify the HTTP-FLV listening port (e.g. 8080).
      -s, --hls <port>      Specify the HLS listening port (e.g. 8081).
      -a, --api <port>      Specify the loopback management HTTP API port (e.g. 8000).
      -l, --log <level>     Specify the log level. [possible values: trace, debug, info, warn, error]
      -h, --help            Print help
      -V, --version         Print version
    
### Build from souce

#### Clone Xiu

    git clone https://github.com/harlanc/xiu.git
    
use master branch
    
#### Build

We use makefile to build xiu and revelant libraries.

- Build the checked-out local source code:

        make

#### Run

    cd ./xiu/target/release or ./xiu/target/debug
    ./xiu -h
    
## CLI

#### Instructions

You can use command line to configure the xiu server easily. You can specify to configure xiu using configuration file or from the command lines.

##### Configure using file

    xiu -c configuration_file_path

##### Configure using command line

    xiu -r 1935 -t 5544 -w 8900 -u 9000 -m 4443 -f 8080 -s 8081 -a 8000 -l info


#### How to configure the v2 TOML configuration file

See the full example in `application/xiu/src/config/examples/config.toml`:

```toml
# xiu v2 configuration (StreamKey = "<app>/<stream>")

[rtmp]
enabled = true
bind = "0.0.0.0"
port = 1935
initial_gops = 1
ring_capacity = 2048

[rtsp]
enabled = true
bind = "0.0.0.0"
port = 5544

[webrtc]
enabled = true
bind = "0.0.0.0"
port = 8900              # HTTP signaling (/whip, /whep) & built-in browser publish/play Web UI (TCP)
# udp_port = 8900        # Optional single multiplexed WebRTC media UDP port (defaults to `port`, i.e. 8900/udp)
# public_ips = ["203.0.113.10"] # Optional 1:1 NAT public IP(s) advertised as ICE Host Candidates

[srt]
enabled = true
bind = "0.0.0.0"
port = 9000
latency_ms = 120
# passphrase = "optional-10-to-79-char-secret"
# pbkeylen = 16
initial_gops = 1
ring_capacity = 2048

[moq]
enabled = true
bind = "0.0.0.0"
port = 4443
web_ui = true
initial_gops = 1
ring_capacity = 2048
# tls_cert = "/path/to/fullchain.pem"
# tls_key = "/path/to/privkey.pem"

[httpflv]
enabled = true
bind = "0.0.0.0"
port = 8080
legacy_hevc = false      # false (default): standard E-FLV 'hvc1'; true: legacy CodecID=12 (0x1C)

[hls]
enabled = true
bind = "0.0.0.0"
port = 8081
variant = "mpegts"       # "mpegts" (default) | "fmp4" | "low_latency"
mode = "on_demand"       # "on_demand" | "eager_record"
idle_timeout_secs = 15
record = false
fragment = 2
part_duration_ms = 200
live_ts_count = 6
# tls_cert = "/path/to/fullchain.pem"
# tls_key  = "/path/to/privkey.pem"

[api]
enabled = true
bind = "127.0.0.1"
port = 8000
# token = "replace-with-strong-bearer-token"

[webhooks]
enabled = false
timeout_ms = 3000
# on_publish = "http://127.0.0.1:3001/on_publish"
# on_unpublish = "http://127.0.0.1:3001/on_unpublish"
# on_play = "http://127.0.0.1:3001/on_play"
# on_stop = "http://127.0.0.1:3001/on_stop"
# on_hls = "http://127.0.0.1:3001/on_hls"

[auth]
key = ""
password = ""

[log]
level = "info"           # trace | debug | info | warn | error
# filter = "info,rtmp=debug" # Optional fine-grained EnvFilter directive (RUST_LOG env overrides)
format = "text"          # "text" (default) | "json" (structured JSON with flattened active span fields)
console = true           # Output to stdout (can remain enabled alongside [log.file])

[log.file]
enabled = false
rotate = "day"           # "day" | "hour" | "minute" | "never"
path = "./logs"
max_files = 7            # Retain latest N rotated log files (0 disables cleanup)
prefix = "xiu"           # File pattern: <prefix>.YYYY-MM-DD.log
```

    

    
## Scenarios

##### Push

###### Push RTMP

You can use two ways:

- Use OBS to push a live rtmp stream
- Or use FFmpeg to push a rtmp stream:
     
        ffmpeg -re -stream_loop -1 -i test.mp4 -c:a copy -c:v copy -f flv -flvflags no_duration_filesize rtmp://127.0.0.1:1935/live/test

###### Push RTSP

- Over TCP(Interleaved mode)

        ffmpeg -re -stream_loop -1  -i test.mp4 -c:v copy  -c:a copy  -rtsp_transport tcp   -f rtsp rtsp://127.0.0.1:5544/live/test
    
- Over UDP

        ffmpeg -re -stream_loop -1  -i test.mp4 -c:v copy  -c:a copy     -f rtsp rtsp://127.0.0.1:5544/live/test

###### Push RTC(Whip)

Now OBS (version 3.0 or above) can support whip output. The configurations are as follows:
    
    
![](https://github-production-user-asset-6210df.s3.amazonaws.com/10411078/271836332-39238b1a-d6e0-4059-bbf3-02ee298df8e7.png)

###### Push SRT

    ffmpeg -re -stream_loop -1 -i test.mp4 -c:v copy -c:a copy -f mpegts "srt://127.0.0.1:9000?streamid=#!::r=live/test,m=publish"

##### Play

Use ffplay to play the rtmp/rtsp/srt/httpflv/hls live stream:

    ffplay -i rtmp://localhost:1935/live/test
    ffplay -i rtsp://127.0.0.1:5544/live/test
    ffplay -rtsp_transport tcp -i rtsp://127.0.0.1:5544/live/test
    ffplay -i "srt://127.0.0.1:9000?streamid=#!::r=live/test,m=request"
    ffplay -i http://localhost:8080/live/test.flv
    ffplay -i http://localhost:8081/live/test/test.m3u8

- How to publish & play WebRTC streams via built-in Web UI (WHIP / WHEP, no external static files needed)

  1. Play (WHEP): Open `http://localhost:8900/live/test` (or `http://localhost:8900/`) in the browser and click **Connect & Play**.
  2. Publish (WHIP): Open `http://localhost:8900/live/test/publish` (or `http://localhost:8900/publish`), select Camera + Mic, Screen Share, or a Local File, and click **Start Publish**.
  
- How to publish & play MoQ streams via built-in WebTransport + WebCodecs UI (`moqt-22` + `MSF` + `LOC`)

  1. Play: Open `http://localhost:4443/live/test` in Chrome/Edge and click **Connect & Play**.
  2. Publish: Open `http://localhost:4443/live/test/publish`, choose Camera, Screen Share, or Local File, and click **Start Publish**.

![image](https://github.com/harlanc/xiu/assets/10411078/a6e1317f-0ad0-4f98-8b79-5ed8c96741f7)
    
##### Relay - Static push

The configuration files are as follows:

The configuration file of Service 1 named config.toml:

    [rtmp]
    enabled = true
    port = 1935
    [[rtmp.push]]
    enabled = true
    address = "localhost"
    port = 1936
    
The configuration file of Service 2 named config_push.toml:

    [rtmp]
    enabled = true
    port = 1936

Run the 2 services:

    ./xiu config.toml
    ./xiu config_push.toml


Use the above methods to push rtmp live stream to service 1, then the stream can be pushed to service 2 automatically, you can play the same live stream from both the two services:

    ffplay -i rtmp://localhost:1935/live/test
    ffplay -i rtmp://localhost:1936/live/test


    
##### Relay - Static pull

The configuration file are as follows:

The configuration file of Service 1 named config.toml:

    [rtmp]
    enabled = true
    port = 1935

 
The configuration file of Service 2 named config_pull.toml:

    [rtmp]
    enabled = true
    port = 1936
    [rtmp.pull]
    enabled = false
    address = "localhost"
    port = 1935

Run the 2 services:

    ./xiu config.toml
    ./xiu config_pull.toml

Use the above methods to push live stream to service 1, when you play the stream from serivce 2, it will pull the stream from service 1:

    ffplay -i rtmp://localhost:1935/live/test
    ffplay -i rtmp://localhost:1936/live/test
## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=harlanc/xiu&type=Date)](https://star-history.com/#harlanc/xiu)

## Thanks

 - [media-server](https://github.com/ireader/media-server.git)
 - [moq-dev](https://github.com/moq-dev/moq)

## Others

Open issues if you have any problems. Star and pull requests are welcomed. Your stars can make this project go faster and further.



