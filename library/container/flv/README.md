# xflv

Pure Rust FLV (Flash Video) container muxer and demuxer for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`xflv` implements FLV header/tag parsing and serialization, AMF0 (`Object`, `EcmaArray`, `StrictArray`, `LongUTF8String`, `Undefined`) handling, and stateless Classic FLV + **Enhanced RTMP (v1/v2)** (`eflv`) tag demuxing/muxing (`avc1`, `hvc1` with `CodedFramesX` optimization, `av01`, `mp4a`, `Opus`, `ModEx` nanosecond offsets, `Multitrack`, and HDR `colorInfo` metadata) for RTMP and HTTP-FLV streaming.

## Usage

```toml
[dependencies]
xflv = "0.4"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
