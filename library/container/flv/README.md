# xflv

Pure Rust FLV (Flash Video) container muxer and demuxer for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`xflv` implements FLV header/tag parsing and serialization, AMF0 metadata handling, and AVC/HEVC/AAC tag encapsulation for RTMP and HTTP-FLV streaming.

## Usage

```toml
[dependencies]
xflv = "0.4"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
