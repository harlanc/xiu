# hls

Pure Rust HLS (HTTP Live Streaming) server and segmenter for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`hls` subscribes to `xiu-core` streams and generates M3U8 playlists and MPEG-TS segments with support for:

- **On-demand & eager recording modes** (`on_demand` with idle timeout, `eager_record` for continuous recording).
- **Cross-protocol ingest**: Serve HLS from RTMP, RTSP, WebRTC (WHIP), or SRT sources.
- **Optional audio transcoding** (`audio-transcode` feature, enabled by default).

## Usage

```toml
[dependencies]
hls = "0.5"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
