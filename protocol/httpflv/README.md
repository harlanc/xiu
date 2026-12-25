# httpflv

Zero-copy HTTP-FLV server with vectored writes for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`httpflv` serves live FLV streams over HTTP directly from `xiu-core`'s `GopRingBuffer`, supporting:

- **Zero-copy vectored writes** for high-concurrency fan-out.
- **Enhanced FLV (v1/v2) & Legacy compatibility**: Emits standard Enhanced FLV (`hvc1` with `CodedFramesX`, `av01`, and HDR `colorInfo` metadata) by default, with `legacy_hevc` server option and per-request `?hevc=legacy|enhanced` & `?audio=opus` (zero-transcode `OpusHead` passthrough) query overrides.
- **Cross-protocol ingest**: Play streams ingested via RTMP / Enhanced RTMP, RTSP, WebRTC (WHIP), SRT, or MoQ.
- **Optional audio transcoding** (`audio-transcode` feature, enabled by default).

## Usage

```toml
[dependencies]
httpflv = "0.5"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
