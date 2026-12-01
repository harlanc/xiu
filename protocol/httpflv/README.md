# httpflv

Zero-copy HTTP-FLV server with vectored writes for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`httpflv` serves live FLV streams over HTTP directly from `xiu-core`'s `GopRingBuffer`, supporting:

- **Zero-copy vectored writes** for high-concurrency fan-out.
- **Cross-protocol ingest**: Play streams ingested via RTMP, RTSP, WebRTC (WHIP), or SRT.
- **Optional audio transcoding** (`audio-transcode` feature, enabled by default).

## Usage

```toml
[dependencies]
httpflv = "0.4"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
