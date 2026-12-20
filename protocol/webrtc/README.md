# xwebrtc

Zero-copy WHIP/WHEP WebRTC server library backed by `xiu-core`'s `GopRingBuffer` for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`xwebrtc` provides WebRTC live ingest (WHIP) and egress (WHEP) over HTTP signaling:

- **Sans-IO single-UDP-port multiplexing**: Built on Sans-IO `rtc` + `xrtp` with `ICE-Lite`, STUN `MESSAGE-INTEGRITY` HMAC route authentication, `< 1ms` synchronous SDP answering, and one Tokio task per active session sharing a single pre-bound UDP media port.
- **WHIP & WHEP**: Standard HTTP SDP offer/answer endpoints for browser and OBS 30+ integration, supporting H.264, H.265, and AV1 (RFC 9628 / AOM AV1 RTP Payload Format v1.0) video plus Opus / G.711 audio.
- **Built-in Web UI**: Zero-dependency browser WHIP publisher (`GET /{app}/{stream}/publish`) and WHEP player (`GET /{app}/{stream}`) served directly on the signaling port.
- **Zero-copy fan-out**: Shares media frames via `xiu-core` across Enhanced RTMP, RTSP, SRT, MoQ (`moqt-22`), HTTP-FLV, and HLS / LL-HLS.
- **On-demand audio transcoding** (`audio-transcode` feature, enabled by default): Bridges Opus and AAC automatically when needed.

## Usage

```toml
[dependencies]
xwebrtc = "0.5"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
