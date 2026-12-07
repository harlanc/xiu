<p align="center" width="100%">
    <img width="20%" src="https://private-user-images.githubusercontent.com/10411078/731480755-0691fad5-3862-4215-ac4e-94c31fdf7406.svg?jwt=eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJnaXRodWIuY29tIiwiYXVkIjoicmF3LmdpdGh1YnVzZXJjb250ZW50LmNvbSIsImtleSI6ImtleTUiLCJleHAiOjE3OTY1NzQ4MDgsIm5iZiI6MTc5NjU3NDUwOCwicGF0aCI6Ii8xMDQxMTA3OC83MzE0ODA3NTUtMDY5MWZhZDUtMzg2Mi00MjE1LWFjNGUtOTRjMzFmZGY3NDA2LnN2Zz9YLUFtei1BbGdvcml0aG09QVdTNC1ITUFDLVNIQTI1NiZYLUFtei1DcmVkZW50aWFsPUFLSUFWQ09EWUxTQTUzUFFLNFpBJTJGMjAyNjEyMDYlMkZ1cy1lYXN0LTElMkZzMyUyRmF3czRfcmVxdWVzdCZYLUFtei1EYXRlPTIwMjYxMjA2VDE2MjgyOFomWC1BbXotRXhwaXJlcz0zMDAmWC1BbXotU2lnbmF0dXJlPTVlZTlkYjJmY2Q5YmFiN2FkODUxNmY3MzhhYmQ2NzNmM2RmM2JkY2ZkNjRlNjMyZGYxOTZhY2M5NTE2YmZiZTImWC1BbXotU2lnbmVkSGVhZGVycz1ob3N0JnJlc3BvbnNlLWNvbnRlbnQtdHlwZT1pbWFnZSUyRnN2ZyUyQnhtbCJ9.j32mlEEBK7FFhNkrYaKhPlcp8zkS5gA38MGJj4KOQXg">
</p>

![XIU](https://img.shields.io/:XIU-blue.svg)[![crates.io](https://img.shields.io/crates/v/xiu.svg)](https://crates.io/crates/xiu)
[![crates.io](https://img.shields.io/crates/d/xiu.svg)](https://crates.io/crates/xiu)
![RTMP](https://img.shields.io/:RTMP-blue.svg)[![crates.io](https://img.shields.io/crates/v/rtmp.svg)](https://crates.io/crates/rtmp)
[![crates.io](https://img.shields.io/crates/d/rtmp.svg)](https://crates.io/crates/rtmp)
![RTSP](https://img.shields.io/:RTSP-blue.svg)[![crates.io](https://img.shields.io/crates/v/xrtsp.svg)](https://crates.io/crates/xrtsp)
[![crates.io](https://img.shields.io/crates/d/xrtsp.svg)](https://crates.io/crates/xrtsp)
![WEBRTC](https://img.shields.io/:WEBRTC-blue.svg)[![crates.io](https://img.shields.io/crates/v/xwebrtc.svg)](https://crates.io/crates/xwebrtc)
[![crates.io](https://img.shields.io/crates/d/xwebrtc.svg)](https://crates.io/crates/xwebrtc)
![SRT](https://img.shields.io/:SRT-blue.svg)[![crates.io](https://img.shields.io/crates/v/xsrt.svg)](https://crates.io/crates/xsrt)
[![crates.io](https://img.shields.io/crates/d/xsrt.svg)](https://crates.io/crates/xsrt)
![HTTPFLV](https://img.shields.io/:HTTPFLV-blue.svg)[![crates.io](https://img.shields.io/crates/v/httpflv.svg)](https://crates.io/crates/httpflv)
[![crates.io](https://img.shields.io/crates/d/httpflv.svg)](https://crates.io/crates/httpflv)
![HLS](https://img.shields.io/:HLS-blue.svg)[![crates.io](https://img.shields.io/crates/v/hls.svg)](https://crates.io/crates/hls)
[![crates.io](https://img.shields.io/crates/d/hls.svg)](https://crates.io/crates/hls)
![FLV](https://img.shields.io/:FLV-blue.svg)[![crates.io](https://img.shields.io/crates/v/xflv.svg)](https://crates.io/crates/xflv)
[![crates.io](https://img.shields.io/crates/d/xflv.svg)](https://crates.io/crates/xflv)
![MPEGTS](https://img.shields.io/:MPEGTS-blue.svg)[![crates.io](https://img.shields.io/crates/v/xmpegts.svg)](https://crates.io/crates/xmpegts)
[![crates.io](https://img.shields.io/crates/d/xmpegts.svg)](https://crates.io/crates/xmpegts)
[![](https://app.travis-ci.com/harlanc/xiu.svg?branch=master)](https://app.travis-ci.com/github/harlanc/xiu)
[![](https://img.shields.io/discord/894502149764034560?logo=discord)](https://discord.gg/gS5wBRtpcB)
![wechat](https://img.shields.io/:微信-harlancc-blue.svg)


[中文文档](https://github.com/harlanc/xiu/blob/master/README_CN.md)

Xiu is a simple, high-performance, and secure live media server written in pure Rust powered by a zero-copy microkernel. It supports popular live protocols including RTMP, RTSP, WebRTC (WHIP/WHEP), SRT, HLS, and HTTP-FLV, with seamless cross-protocol remuxing.

## Protocol Conversion Matrix

Rows are **input (ingest)** protocols and columns are **output (egress)** protocols. Powered by the zero-copy `xiu-core` microkernel, all ingest protocols can be remuxed to any egress protocol (with automatic on-demand Opus ↔ AAC audio transcoding when `audio-transcode` is enabled):

| Input \ Output | RTMP | RTSP | WebRTC (WHEP) | SRT | HTTP-FLV | HLS |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **RTMP** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **RTSP** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **WebRTC (WHIP)** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **SRT** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |

## Features
- [x] Support multiple platforms (Linux/macOS/Windows).
- [x] Support RTMP.
  - [x] Support publishing or subscribing H.264/H.265/AAC streams.
  - [x] Support GOP cache (zero-copy `GopRingBuffer`) for instant playback.
  - [x] Support protocol conversion from RTMP to RTSP/WebRTC/SRT/HTTP-FLV/HLS.
  - [x] Support cluster relay (static push & pull).
- [x] Support RTSP.
  - [x] Support publishing or subscribing H.265/H.264/AAC/Opus streams over both TCP (Interleaved) and UDP.
  - [x] Support protocol conversion from RTSP to RTMP/WebRTC/SRT/HLS/HTTP-FLV.
- [x] Support WebRTC (WHIP/WHEP).
  - [x] Support publishing RTC streams using WHIP.
  - [x] Support subscribing RTC streams using WHEP.
  - [x] Support on-demand audio transcoding (Opus ↔ AAC) and cross-protocol conversion.
- [x] Support SRT (Pure Safe Rust Live SRT).
  - [x] Support publishing and subscribing MPEG-TS over SRT (Caller/Listener with StreamID routing).
  - [x] Support AES encryption via passphrase (`pbkeylen`: 16/24/32) and configurable latency.
  - [x] Support cross-protocol conversion to/from RTMP/RTSP/WebRTC/HTTP-FLV/HLS.
- [x] Support HTTP-FLV/HLS protocols (on-demand and eager recording modes).
- [x] Support configuring the service using command line or a v2 TOML configuration file.
- [x] Support HTTP API and webhook notifications (`on_publish`, `on_unpublish`, `on_play`, `on_stop`, `on_hls`).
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

    xiu -r 1935 -t 5544 -w 8900 -u 9000 -f 8080 -s 8081 -a 8000 -l info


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
port = 8900

[srt]
enabled = true
bind = "0.0.0.0"
port = 9000
latency_ms = 120
# passphrase = "optional-10-to-79-char-secret"
# pbkeylen = 16
initial_gops = 1
ring_capacity = 2048

[httpflv]
enabled = true
bind = "0.0.0.0"
port = 8080

[hls]
enabled = true
bind = "0.0.0.0"
port = 8081
mode = "on_demand" # "on_demand" | "eager_record"
idle_timeout_secs = 15
record = false
fragment = 2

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
level = "info"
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

- How to play WebRTC stream*(Whep)

  1. Copy the files under xiu/protocol/webrtc/src/clients/ folder to the same level directory of the binary file xiu.
  2. Open the address http://localhost:8900 in the browser.
  3. Enter the app name and stream name corresponding to the OBS whip publish address.
  4. Click Start WHEP(After OBS publish) to play the RTC stream.
  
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

 - [media_server](https://github.com/ireader/media-server.git)

## Others

Open issues if you have any problems. Star and pull requests are welcomed. Your stars can make this project go faster and further.



