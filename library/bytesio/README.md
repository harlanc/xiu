# bytesio

In-memory byte and bit buffer readers/writers for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`bytesio` provides ergonomic big-endian/little-endian byte readers, byte writers, and bit-level readers/writers built on `bytes::BytesMut`, used across container and protocol parsers in `xiu` (`xflv`, `xmpegts`, `rtmp`, `xrtsp`, etc.).

## Usage

```toml
[dependencies]
bytesio = "0.3"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
