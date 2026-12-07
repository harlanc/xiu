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
- [x] Support RTMP & Enhanced RTMP (v1/v2).
  - [x] Support publishing and subscribing H.264 (`avc1`), H.265 (`hvc1` & legacy `CodecID=12`), AV1 (`av01`), AAC (`mp4a`), and zero-transcode Opus (`Opus`) streams.
  - [x] Support per-connection FourCC / `FourCcInfoMap` / `capsEx` capability negotiation (automatic `0x1C` fallback for legacy RTMP clients), `ModEx` nanosecond timestamps, Multitrack default track ingest, HDR `colorInfo` metadata, and graceful `ReconnectRequest`.
  - [x] Support GOP cache (zero-copy `GopRingBuffer`) for instant playback.
  - [x] Support protocol conversion from RTMP to RTSP/WebRTC/SRT/HTTP-FLV/HLS (including CMAF `fMP4` & `LL-HLS`).
  - [x] Support cluster relay (static push & pull with Enhanced RTMP capability negotiation).
- [x] Support RTSP.
  - [x] Support publishing or subscribing H.265/H.264/AAC/Opus streams over both TCP (Interleaved) and UDP.
  - [x] Support protocol conversion from RTSP to RTMP/WebRTC/SRT/HLS/HTTP-FLV.
- [x] Support WebRTC (WHIP/WHEP).
  - [x] Support publishing and subscribing H.264, H.265, and AV1 (AOM AV1 RTP v1.0) video + Opus/G.711 audio via WHIP & WHEP.
  - [x] Support on-demand audio transcoding (Opus ↔ AAC) and cross-protocol conversion to/from Enhanced RTMP/RTSP/SRT/HLS/HTTP-FLV.
- [x] Support SRT (Pure Safe Rust Live SRT).
  - [x] Support publishing and subscribing MPEG-TS over SRT (Caller/Listener with StreamID routing).
  - [x] Support AES encryption via passphrase (`pbkeylen`: 16/24/32) and configurable latency.
  - [x] Support cross-protocol conversion to/from RTMP/RTSP/WebRTC/HTTP-FLV/HLS.
- [x] Support HTTP-FLV & HLS / LL-HLS protocols.
  - [x] HTTP-FLV: Standard Enhanced FLV (`hvc1`, `av01`, `?audio=opus`) by default, with `legacy_hevc` config and per-request `?hevc=legacy|enhanced` overrides.
  - [x] HLS: Classic `mpegts`, CMAF `fMP4`, and Low-Latency HLS (`low_latency` with H.264 / H.265 `hvc1` / AV1 `av01`, blocking playlist reload, `#EXT-X-PRELOAD-HINT`, delta updates, and optional native HTTPS + HTTP/2).
- [x] Support configuring the service using command line or a v2 TOML configuration file.
- [x] Support HTTP API and webhook notifications (`on_publish`, `on_unpublish`, `on_play`, `on_stop`, `on_hls`).
- [x] Support token authentication.
- [x] Support recording live streams into HLS files (m3u8 + ts).


## Contributors
<a href="https://github.com/harlanc/xiu/graphs/contributors"><img src="https://opencollective.com/xiu/contributors.svg?width=890&button=false" /></a>

Thanks for their contributions!


## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=harlanc/xiu&type=Date)](https://star-history.com/#harlanc/xiu)


## Thanks

 - [media_server](https://github.com/ireader/media-server.git)

## Others

Open issues if you have any problems. Star and pull requests are welcomed. Your stars can make this project go faster and further.
 
