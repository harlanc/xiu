# xrtsp

Pure Rust RTSP server and client library for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`xrtsp` implements RTSP publishing, subscribing, and SDP/RTP/RTCP handling backed by `xiu-core`:

- **Transport modes**: Both TCP (Interleaved) and UDP.
- **Codecs**: H.264, H.265, AV1 (RFC 9628 / AOM v1.0), AAC, Opus, and G.711 (PCMA / PCMU).
- **Cross-protocol conversion**: Seamless remuxing with RTMP, WebRTC, SRT, MoQ, HTTP-FLV, and HLS.
- **Optional audio transcoding** (`audio-transcode` feature, enabled by default).

## Usage

```toml
[dependencies]
xrtsp = "0.4"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
