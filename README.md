<p align="center" width="100%">
    <img width="20%" src="https://raw.githubusercontent.com/harlanc/xiu/master/docs/xiu-logo.svg">
</p>


![XIU](https://img.shields.io/:XIU-blue.svg)[![crates.io](https://img.shields.io/crates/v/xiu.svg)](https://crates.io/crates/xiu)
[![crates.io](https://img.shields.io/crates/d/xiu.svg)](https://crates.io/crates/xiu) [![](https://img.shields.io/docker/pulls/openmediars/xiu)](https://hub.docker.com/r/openmediars/xiu/tags) [![](https://app.travis-ci.com/harlanc/xiu.svg?branch=master)](https://app.travis-ci.com/github/harlanc/xiu)
[![Streaming E2E](https://github.com/harlanc/xiu/actions/workflows/e2e.yml/badge.svg)](https://github.com/harlanc/xiu/actions/workflows/e2e.yml) [![codecov](https://codecov.io/gh/harlanc/xiu/branch/master/graph/badge.svg)](https://app.codecov.io/gh/harlanc/xiu)
[![](https://img.shields.io/discord/894502149764034560?logo=discord)](https://discord.gg/gS5wBRtpcB)


[English Doc](https://harlanc.github.io/) [中文文档](https://harlanc.github.io/zh-cn/) 

## Sponsors

We would like to thank the following sponsors for their support of this project.

### Recall.ai - API for meeting recordings
<p align="center" width="100%">
    <a href="https://www.recall.ai/product/meeting-recording-api?utm_source=github&utm_medium=sponsorship&utm_campaign=harlanc-xiu">
        <img width="20%" src="https://raw.githubusercontent.com/harlanc/xiu/master/docs/recall-logo.svg">
    </a>
</p>

If you’re looking for a meeting recording API, consider checking out [Recall.ai](https://www.recall.ai/product/meeting-recording-api?utm_source=github&utm_medium=sponsorship&utm_campaign=harlanc-xiu), an API that records Zoom, Google Meet, Microsoft Teams, in-person meetings, and more.





## Overview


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

## Benchmarks

Real-world dual-host benchmarks comparing **XIU v0.18.1** against **SRS 6.0.196** and **MediaMTX v1.23.0** on identical Alibaba Cloud `ecs.c8i.2xlarge` nodes (8 vCPU / 16 GiB RAM, Ubuntu 22.04, same VPC, dedicated LoadGen + SUT).

**[Full Benchmark Report](https://www.openmedia.rs/docs/benchmarks)** · **[Methodology & Engineering Deep Dive](https://www.openmedia.rs/blog/benchmark-methodology-and-results)** 

<p align="center">
  <img src="docs/benchmark-chart.svg" alt="XIU v0.18.1 vs SRS 6.0.196 vs MediaMTX v1.23.0 Benchmark Chart" width="100%" />
</p>

<details>
<summary><b>View full numerical tables (1-to-N Fan-Out &amp; Multi-Stream Ingest)</b></summary>

Each cell shows **average CPU / peak RSS** over a 35 s steady-state window with a **clean server restart before every test point** (0-GOP, 0-HLS aligned across all three servers on the same dual-host pair). CPU follows the `top` convention (100% = one vCPU). **Bold** marks the lowest CPU and RSS for each protocol at that load.

### 1-to-N Live Fan-Out (Egress)

#### 100 connections · L2 (720p, 2 Mbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **HTTP-FLV** | **1.09%** / 29.1 MB | 2.23% / **28.0 MB** | 1.11% / 31.0 MB | *(unsupported)* |
| **RTMP** | 1.14% / 31.0 MB | 2.34% / **29.0 MB** | **0.91%** / 32.1 MB | 15.28% / 62.5 MB |
| **RTSP (TCP)** | **1.26%** / 32.8 MB | 2.77% / **31.4 MB** | *(unsupported)* | 16.97% / 62.6 MB |
| **SRT** | **7.27%** / 42.3 MB | 15.40% / **40.8 MB** | 15.94% / 106.3 MB | 40.36% / 76.0 MB |
| **WebRTC (WHEP)** | 7.84% / **76.5 MB** | 14.77% / 77.6 MB | **6.90%** / 80.9 MB | 20.62% / 484.0 MB |
| **MoQ (Raw QUIC)** | **9.07%** / **46.0 MB** | 19.25% / 46.9 MB | *(unsupported)* | *(draft mismatch)* |
| **MoQ-WT (H3)** | **9.10%** / **46.7 MB** | 19.40% / 46.8 MB | *(unsupported)* | *(draft mismatch)* |

#### 300 connections · L2 (720p, 2 Mbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **MoQ (Raw QUIC)** | **27.43%** / 76.7 MB | 56.82% / **76.3 MB** | *(unsupported)* | *(draft mismatch)* |
| **MoQ-WT (H3)** | **27.20%** / **77.6 MB** | 56.94% / 78.0 MB | *(unsupported)* | *(draft mismatch)* |

#### 500 connections · L2 (720p, 2 Mbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **HTTP-FLV** | 4.65% / 33.1 MB | 9.41% / **32.2 MB** | **4.56%** / 48.6 MB | *(unsupported)* |
| **RTMP** | 4.96% / 41.1 MB | 10.49% / **39.6 MB** | **3.59%** / 53.1 MB | 69.98% / 134.4 MB |
| **RTSP (TCP)** | **5.79%** / 46.7 MB | 12.29% / **45.4 MB** | *(unsupported)* | 104.74% / 120.4 MB |
| **SRT** | **33.71%** / **113.8 MB** | 65.96% / 116.1 MB | 86.31% / 428.1 MB | 189.82% / 178.4 MB |
| **WebRTC (WHEP)** | 41.06% / 295.7 MB (598 Mbps) | 67.00% / 300.9 MB (598 Mbps) | **35.27%** / **291.0 MB** (573 Mbps) | 103.10% / 2,185.3 MB (586 Mbps) |

#### 1,000 connections · L1 (360p, 500 kbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **HTTP-FLV** | 6.81% / 26.7 MB | 14.23% / **25.2 MB** | **5.96%** / 69.8 MB | *(unsupported)* |
| **RTMP** | 6.84% / 41.6 MB | 16.20% / **39.2 MB** | **4.56%** / 79.3 MB | 74.46% / 186.8 MB |

#### 2,000 connections · L1 (360p, 500 kbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **HTTP-FLV** | 13.36% / 36.4 MB | 28.04% / **34.8 MB** | **12.08%** / 113.4 MB | *(unsupported)* |
| **RTMP** | 13.81% / 66.8 MB | 33.47% / **64.8 MB** | **9.40%** / 130.4 MB | 150.98% / 325.5 MB |

### Multi-Stream Concurrent Ingest

GOP caching and HLS were disabled for all three servers, with a clean process restart before each step.

#### 50 streams · L2 (720p, 2 Mbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **WebRTC (WHIP)** (60 Mbps) | **4.36%** / 30.9 MB | 6.59% / **29.8 MB** | 4.85% / 133.2 MB | 15.93% / 103.4 MB |
| **RTSP (TCP)** (110 Mbps) | **2.37%** / 20.2 MB | 2.59% / **18.1 MB** | *(unsupported)* | 10.74% / 57.8 MB |
| **MoQ (Raw QUIC)** | **1.86%** / 24.3 MB | 4.19% / **22.3 MB** | *(unsupported)* | *(draft mismatch)* |

#### 100 streams · L2 (720p, 2 Mbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **RTMP** (220 Mbps) | **2.88%** / 23.6 MB | 3.05% / **21.0 MB** | 3.62% / 122.5 MB | 13.78% / 99.6 MB |
| **SRT** (230 Mbps) | **11.64%** / **77.7 MB** | 19.87% / 78.2 MB | 16.42% / 109.5 MB | 56.94% / 95.6 MB |
| **RTSP (TCP)** (220 Mbps) | **4.65%** / 26.8 MB | 5.16% / **24.5 MB** | *(unsupported)* | 22.10% / 67.7 MB |

#### 200 streams · L2 (720p, 2 Mbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **WebRTC (WHIP)** (243 Mbps) | **16.62%** / 76.8 MB | 30.02% / **76.5 MB** | 18.33% / 455.8 MB | 58.68% / 257.0 MB |

#### 500 streams · L2 (720p, 2 Mbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **RTMP** (1.10 Gbps) | **14.35%** / **63.3 MB** | 15.49% / 63.5 MB | 20.81% / 510.0 MB | 68.19% / 200.3 MB |

#### 1,000 streams · L1 (360p, 500 kbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **RTMP** (600 Mbps) | **13.70%** / **113.2 MB** | 17.19% / 118.6 MB | 30.01% / 985.9 MB | 61.55% / 273.4 MB |

#### 2,000 streams · L1 (360p, 500 kbps)

| Protocol | **XIU (`current`)** | **XIU (`multi`, 8T)** | **SRS `6.0.196`** | **MediaMTX `v1.23.0`** |
| :--- | :---: | :---: | :---: | :---: |
| **RTMP** (1.20 Gbps) | **26.66%** / **213.0 MB** | 33.64% / 222.2 MB | 59.63% / 1,941.3 MB | 128.39% / 495.4 MB |

</details>

- **Memory efficiency**: Zero-copy `GopRingBuffer` fan-out and compact per-session state keep RSS **3.1× lower than SRS** on 2,000-way HTTP-FLV (`36.4 MB` vs `113.4 MB`), **9.1× lower than SRS** on 2,000-stream RTMP ingest (`213 MB` vs `1,941 MB`), and **7.4× lower than MediaMTX** on 500-way WHEP (`296 MB` vs `2,185 MB`).
- **Throughput & CPU trade-offs**: Single-thread Tokio (`runtime.mode = "current"`) wins every multi-stream ingest benchmark (2.2× lower CPU than SRS and 4.8× lower than MediaMTX at 2,000 RTMP streams) and beats SRS by 60.9% CPU on 500-way SRT fan-out, while SRS remains slightly lower CPU on pure RTMP/HTTP-FLV fan-out (with its default 350 ms merged-write window vs XIU's 100 ms). Multi-thread (`runtime.mode = "multi"`) scales across all 8 cores for crypto-heavy workloads.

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
  - [x] Sans-IO single-UDP-port media multiplexing (`udp_port`, `public_ips` 1:1 NAT host candidates) with fail-fast pre-binding and built-in zero-dependency browser WHIP/WHEP Web UI.
  - [x] Support publishing and subscribing H.264, H.265, and AV1 (AOM AV1 RTP v1.0) video + Opus/G.711 audio via WHIP & WHEP.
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


## Contributors
<a href="https://github.com/harlanc/xiu/graphs/contributors"><img src="https://opencollective.com/xiu/contributors.svg?width=890&button=false" /></a>

Thanks for their contributions!


## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=harlanc/xiu&type=Date)](https://star-history.com/#harlanc/xiu)


## Thanks

 - [media-server](https://github.com/ireader/media-server.git)
 - [moq-dev](https://github.com/moq-dev/moq)

## Others

Open issues if you have any problems. Star and pull requests are welcomed. Your stars can make this project go faster and further.
 
