<p align="center" width="100%">
    <img width="20%" src="https://raw.githubusercontent.com/harlanc/xiu/master/docs/xiu-logo.svg">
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
![MOQ](https://img.shields.io/:MOQ-blue.svg)[![crates.io](https://img.shields.io/crates/v/xmoq.svg)](https://crates.io/crates/xmoq)
[![crates.io](https://img.shields.io/crates/d/xmoq.svg)](https://crates.io/crates/xmoq)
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


XIU 是用纯 Rust 开发、基于零拷贝微内核的高性能安全流媒体服务器，目前支持的流媒体协议包括 RTMP[cluster]/RTSP/WebRTC[WHIP/WHEP]/SRT/MoQ[`moqt-22` WebTransport & Raw QUIC]/HLS[LL-HLS]/HTTP-FLV，并支持 `5×7 = 35` 全协议无缝互通。

## 协议转换矩阵

每一行为**输入（推流/拉流）协议**，每一列为**输出（播放）协议**。基于零拷贝 `xiu-core` 微内核，全部 5 种输入协议均可无缝转换为任意 7 种输出协议（共 `5×7 = 35` 条链路，开启默认 `audio-transcode` 特性时自动支持 Opus ↔ AAC 按需音频转码）：

| 输入 \ 输出 | RTMP | RTSP | WebRTC (WHEP) | SRT | HTTP-FLV | HLS / LL-HLS | MoQ (`moqt-22` + MSF) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **RTMP / E-RTMP** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **RTSP** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **WebRTC (WHIP)** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **SRT** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| **MoQ (`moqt-22` + MSF)** | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |

## 功能

- [x] 支持多平台（Linux/macOS/Windows）
- [x] 支持 RTMP 与 Enhanced RTMP（v1/v2）
  - [x] 支持发布和订阅 H.264（`avc1`）、H.265（`hvc1` 及传统 `CodecID=12`）、AV1（`av01`）、AAC（`mp4a`）与零转码 Opus（`Opus`）直播流；
  - [x] 支持连接级 FourCC / `FourCcInfoMap` / `capsEx` 能力协商（对传统客户端自动回退 `0x1C`）、`ModEx` 纳秒时间戳偏移、`Multitrack` 默认主轨解析、HDR `colorInfo` 元数据透传与停机 `ReconnectRequest` 优雅重连通知；
  - [x] 支持秒开（零拷贝 `GopRingBuffer` GOP 缓存）；
  - [x] 支持转换到 RTSP/WebRTC/SRT/MoQ/HLS（含 CMAF `fMP4` 与 `LL-HLS`）/HTTP-FLV 协议；
  - [x] 支持部署集群（静态转推 / 回源，自动协商 Enhanced RTMP 能力）；
- [x] 支持 RTSP
  - [x] 支持通过 TCP（Interleaved）和 UDP 发布或订阅 H.265/H.264/AAC/Opus 流；
  - [x] 支持转换到 RTMP/WebRTC/SRT/MoQ/HLS/HTTP-FLV 协议；
- [x] 支持 WebRTC（WHIP/WHEP）
  - [x] 支持通过 WHIP / WHEP 发布与订阅 H.264、H.265、AV1（AOM AV1 RTP v1.0）视频及 Opus/G.711 音频；
  - [x] 支持按需音频转码（Opus ↔ AAC）及与 Enhanced RTMP/RTSP/SRT/MoQ/HLS/HTTP-FLV 无缝互通；
- [x] 支持 SRT（纯安全 Rust Live SRT）
  - [x] 支持通过 SRT 推流和拉流（基于 MPEG-TS 与 StreamID 路由）；
  - [x] 支持 Passphrase AES 加密（`pbkeylen`：16/24/32）与可配置延迟；
  - [x] 支持与 RTMP/RTSP/WebRTC/MoQ/HTTP-FLV/HLS 跨协议互通；
- [x] 支持 Media over QUIC（`xmoq`：纯安全 Rust `moqt-22` + `MSF draft-01` + `LOC draft-04`）
  - [x] 单 UDP 端口按 TLS ALPN 同时承载 HTTP/3 WebTransport（`h3`，`WT-Protocol: moqt-22`）与 Raw QUIC（`ALPN: moqt-22`）；
  - [x] 同时支持 `PUBLISH_NAMESPACE` 反向订阅与 `PUBLISH` 直推、`.msf` 后缀透明归一化、`SUBSCRIBE_NAMESPACE` 活跃流发现，以及 H.264/H.265/AV1 + 零转码 Opus/AAC（及 `?audio=aac|opus` 按需转码）GOP 单向流优先级调度；
  - [x] 未配置 PEM 时自动生成 Chrome 兼容的 13 天有效期 ECDSA P-256 自签证书，同端口 TCP 提供 `GET /certificate.sha256` 指纹引导及零构建依赖内置 WebTransport + WebCodecs 播放页（`GET /{app}/{stream}`）与推流页（`GET /{app}/{stream}/publish`）；
- [x] 支持 HTTP-FLV 与 HLS / LL-HLS 直播流（按需/自动录制模式）
  - [x] HTTP-FLV：默认输出标准 Enhanced FLV（`hvc1`、`av01`），支持 `legacy_hevc` 配置及单请求 `?hevc=legacy|enhanced`、`?audio=opus` 零转码直通参数；
  - [x] HLS：支持传统 `mpegts`、标准 CMAF `fmp4` 与低延迟 `low_latency`（LL-HLS，支持 H.264 / H.265 `hvc1` / AV1 `av01`、阻塞列表重载、`#EXT-X-PRELOAD-HINT`、Delta 更新及原生 HTTPS + HTTP/2）
- [x] 支持命令行或者 v2 TOML 配置文件配置服务
- [x] 支持 HTTP 管理 API 与 Webhook 事件通知（`on_publish`/`on_unpublish`/`on_play`/`on_stop`/`on_hls`）
- [x] 支持 Token 鉴权
- [x] 支持把直播流录制成 HLS（m3u8 + ts）文件

## 准备工作
#### 安装 Rust and Cargo


[Document](https://doc.rust-lang.org/cargo/getting-started/installation.html)

## 安装和运行

有两种方式来安装xiu：
 
 - 直接用cargo来安装
 - 源码编译安装


### 用cargo命令安装

执行下面的命令来安装xiu:

    cargo install xiu
    
执行下面的命令来查看帮助信息:

    xiu -h

    A lightweight, zero-copy live media server in pure Rust.

    Usage: xiu [OPTIONS]

    Options:
      -c, --config <path>   Specify the xiu v2 TOML configuration file path.
      -r, --rtmp <port>     Specify the RTMP listening port (e.g. 1935).
      -t, --rtsp <port>     Specify the RTSP listening port (e.g. 554).
      -w, --webrtc <port>    Specify the WebRTC (WHIP/WHEP) listening port (e.g. 8900).
      -u, --srt <port>       Specify the SRT UDP listening port (e.g. 9000).
      -m, --moq-port <port>  Specify the Media over QUIC (moqt-22 + WebTransport) port (e.g. 4443).
      -f, --httpflv <port>   Specify the HTTP-FLV listening port (e.g. 8080).
      -s, --hls <port>      Specify the HLS listening port (e.g. 8081).
      -a, --api <port>      Specify the loopback management HTTP API port (e.g. 8000).
      -l, --log <level>     Specify the log level. [possible values: trace, debug, info, warn, error]
      -h, --help            Print help
      -V, --version         Print version
    
### 源码编译安装

#### 克隆 Xiu

    git clone https://github.com/harlanc/xiu.git
 Checkout最新发布的版本代码：
 
    git checkout tags/<tag_name> -b <branch_name>
    
#### 编译
为了编译方便，把cargo相关的编译命令封装到了makefle中，使用下面的命令进行编译：

- 编译本地代码：

        make


#### 运行

    cd ./xiu/target/release or ./xiu/target/debug
    ./xiu -h
    
## CLI

#### 说明

可以使用配置文件或者在命令行对服务进行配置。比如：

##### 通过配置文件进行配置

    xiu -c configuration_file_path

##### 通过命令行

    xiu -r 1935 -t 5544 -w 8900 -u 9000 -m 4443 -f 8080 -s 8081 -a 8000 -l info


#### 配置文件说明（v2 TOML）

完整示例见 `application/xiu/src/config/examples/config.toml`：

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

[moq]
enabled = true
bind = "0.0.0.0"
port = 4443
web_ui = true
initial_gops = 1
ring_capacity = 2048

[httpflv]
enabled = true
bind = "0.0.0.0"
port = 8080
legacy_hevc = false      # false (default): 标准 E-FLV 'hvc1'; true: 传统 CodecID=12 (0x1C)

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
    

    
## 应用场景

##### 推流

###### RTMP / Enhanced RTMP 推流

可以用 OBS（29.1+ 支持 Enhanced RTMP H.265/AV1）或 FFmpeg 推送传统 RTMP 或 Enhanced RTMP（`hvc1` / `av01` / `Opus`）流：

    ffmpeg -re -stream_loop -1 -i test.mp4 -c:a copy -c:v copy -f flv -flvflags no_duration_filesize rtmp://127.0.0.1:1935/live/test
    ffmpeg -re -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 -c:v libsvtav1 -preset 10 -g 30 -strict -2 -c:a libopus -b:a 64k -f flv rtmp://127.0.0.1:1935/live/av1_test

###### RTSP推流

-  基于TCP推流(Interleaved mode)

        ffmpeg -re -stream_loop -1  -i test.mp4 -c:v copy  -c:a copy  -rtsp_transport tcp   -f rtsp rtsp://127.0.0.1:5544/live/test
    
- 基于UDP推流

        ffmpeg -re -stream_loop -1  -i test.mp4 -c:v copy  -c:a copy     -f rtsp rtsp://127.0.0.1:5544/live/test

###### 使用Whip协议推送RTC流

OBS（3.0或者更高版本）支持whip协议，按照如下配置推流：

![](https://github-production-user-asset-6210df.s3.amazonaws.com/10411078/271836332-39238b1a-d6e0-4059-bbf3-02ee298df8e7.png)

###### SRT推流

    ffmpeg -re -stream_loop -1 -i test.mp4 -c:v copy -c:a copy -f mpegts "srt://127.0.0.1:9000?streamid=#!::r=live/test,m=publish"

###### MoQ (WebTransport / Raw QUIC) 推流与播放

- 浏览器直连内置 WebTransport + WebCodecs 摄像头/屏幕推流页与播放器（开启 `moq.web_ui = true` 时无需安装任何前端依赖）：
  - 推流页：`http://127.0.0.1:4443/live/test/publish`
  - 播放页：`http://127.0.0.1:4443/live/test`
- 原生命令行探针 `moq_probe`（同时支持 HTTP/3 WebTransport 与 `moqt://` Raw QUIC）：

        cargo run -p xmoq --example moq_probe -- publish --url http://127.0.0.1:4443/live/test.msf --video h264 --audio opus
        cargo run -p xmoq --example moq_probe -- subscribe --url moqt://127.0.0.1:4443/live/test

##### 播放

使用 ffplay 播放 rtmp/rtsp/srt/httpflv/hls 协议的直播流：

    ffplay -i rtmp://localhost:1935/live/test
    ffplay -i rtsp://127.0.0.1:5544/live/test
    ffplay -rtsp_transport tcp -i rtsp://127.0.0.1:5544/live/test
    ffplay -i "srt://127.0.0.1:9000?streamid=#!::r=live/test,m=request"
    ffplay -i http://localhost:8080/live/test.flv
    ffplay -i http://localhost:8081/live/test/test.m3u8

- 如何通过内置 Web UI 进行 WebRTC 推拉流（WHIP / WHEP，无需拷贝任何静态文件）

  1. 拉流（WHEP）：浏览器打开 `http://localhost:8900/live/test`（或 `http://localhost:8900/`），确认 app/stream 后点击 **Connect & Play**；
  2. 推流（WHIP）：浏览器打开 `http://localhost:8900/live/test/publish`（或 `http://localhost:8900/publish`），选择摄像头、屏幕共享或本地视频文件后点击 **Start Publish**。

![image](https://github.com/harlanc/xiu/assets/10411078/a6e1317f-0ad0-4f98-8b79-5ed8c96741f7)    

##### 转发 - 静态转推

应用场景为边缘节点的直播流被转推到源站，配置如下：

边缘节点的配置文件config_push.toml:

    [rtmp]
    enabled = true
    port = 1935
    [[rtmp.push]]
    enabled = true
    address = "localhost"
    port = 1936
    
源站节点的配置文件config.toml:

    [rtmp]
    enabled = true
    port = 1936

启动两个服务:

    ./xiu config.toml
    ./xiu config_push.toml

将一路RTMP直播流推送到边缘节点，此直播流会被自动转推到源站，可以同时播放源站或者边缘节点的直播流：

    ffplay -i rtmp://localhost:1935/live/test
    ffplay -i rtmp://localhost:1936/live/test


    
##### 转发 - 静态回源

应用场景为播放过程中用户从边缘节点拉流，边缘节点无此流，则回源拉流，配置文件如下：

源站节点的配置文件为 config.toml:

    [rtmp]
    enabled = true
    port = 1935

 
边缘节点的配置文件为 config_pull.toml:

    [rtmp]
    enabled = true
    port = 1936
    [rtmp.pull]
    enabled = false
    address = "localhost"
    port = 1935

运行两个服务:

    ./xiu config.toml
    ./xiu config_pull.toml
    
直接将直播流推送到源站，到边缘节点请求此路直播流，边缘节点会回源拉流，可以同时播放边缘和源站节点上的直播流：

    ffplay -i rtmp://localhost:1935/live/test
    ffplay -i rtmp://localhost:1936/live/test

## Contributors

<a href="https://github.com/harlanc/xiu/graphs/contributors"><img src="https://opencollective.com/xiu/contributors.svg?width=890&button=false" /></a>
    
## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=harlanc/xiu&type=Date)](https://star-history.com/#harlanc/xiu)


## 鸣谢

 - [media_server](https://github.com/ireader/media-server.git)

## 其它

有任何问题请在issues提问，欢迎star和提pull request。你的关注可以让此项目走的更快更远。
 
