# xiu-core

Zero-copy media microkernel for the [xiu](https://github.com/harlanc/xiu) live streaming server.

## Overview

`xiu-core` provides the shared in-memory data plane and control plane used by all protocol crates in `xiu` (RTMP, RTSP, WebRTC, SRT, MoQ, HTTP-FLV, HLS):

- **Zero-copy `GopRingBuffer`**: Lock-free/low-contention GOP ring buffer backed by `bytes::Bytes` for instant playback and multi-subscriber fan-out without payload copies.
- **`StreamHub` & `StreamKey`**: Unified `<app>/<stream>` stream registry, publisher/subscriber lifecycle, and on-demand source pulling.
- **Canonical `MediaFrame`**: Protocol-agnostic media frame representation for H.264, H.265, AV1, AAC, Opus, and G.711.
- **Auth & Webhooks**: Token authentication hooks and asynchronous HTTP webhook notifications (`on_publish`, `on_unpublish`, `on_play`, `on_stop`, `on_hls`).

## Usage

Add `xiu-core` to your `Cargo.toml`:

```toml
[dependencies]
xiu-core = "0.2"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
