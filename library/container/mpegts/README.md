# xmpegts

Pure Rust MPEG-TS (Transport Stream) muxer and demuxer for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`xmpegts` implements PAT/PMT/PES packetization and demuxing for H.264, H.265, and AAC streams, powering HLS segment generation and SRT MPEG-TS transport in `xiu`.

## Usage

```toml
[dependencies]
xmpegts = "0.2"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
