# xiu-codec

Stateless codec bitstream parsers, sequence header builders, and on-demand audio transcoders for the [xiu](https://github.com/harlanc/xiu) live streaming server.

## Overview

- **Video bitstream utilities**:
  - **H.264 (AVC)** & **H.265 (HEVC)**: NAL unit parsing, Annex-B ↔ AVCC/HVCC conversion, SPS/PPS/VPS sequence header extraction, and RFC 6381 `CODECS` formatting.
  - **AV1**: `ULEB128` coding, zero-copy Low-Overhead OBU splitting (`split_av1_obus`), RTP OBU size field stripping/restoration, full `OBU_SEQUENCE_HEADER` parser (including `uvlc` timing/decoder model and `color_config`), `AV1CodecConfigurationRecord` (`av1C`) builder/parser, keyframe detection, and RFC 6381 `av01.P.LLT.DD` formatting.
- **Audio bitstream utilities**: AAC `AudioSpecificConfig` / ADTS parsing and RFC 7845 `OpusHead` sequence header construction/parsing.
- **On-demand audio transcoding** (gated by the `audio-transcode` feature, enabled by default): Opus ↔ AAC transcoding for seamless cross-protocol playback (e.g., WebRTC ↔ RTMP/HLS/SRT).

## Features

- `audio-transcode` (default): Enables Opus ↔ AAC transcoding via `audiopus` and `fdk-aac`. Disable with `default-features = false` if transcoding is not needed.

## Usage

```toml
[dependencies]
xiu-codec = "0.1"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
