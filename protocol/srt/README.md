# xsrt

Pure Safe Rust Live SRT protocol library for the [xiu](https://github.com/harlanc/xiu) live streaming server.

## Overview

`xsrt` implements the Secure Reliable Transport (SRT) Live mode protocol in pure safe Rust without C/C++ FFI dependencies, integrated directly with `xiu-core`'s zero-copy `GopRingBuffer`:

- **SRT v5 Handshake**: Induction / Conclusion handshake, StreamID parsing (`#!::r=<app>/<stream>,m=publish|request`), and latency negotiation.
- **ARQ & TSBPD**: Packet loss recovery (ACK / NAK / ACKACK), retransmission, and Timestamp-Based Packet Delivery.
- **Encryption**: Optional AES-CTR payload encryption via passphrase and PBKDF2 / AES Key Wrap (`pbkeylen`: 16, 24, or 32 bytes).
- **MPEG-TS Remuxing**: Demuxing incoming SRT MPEG-TS into `xiu-core` frames and muxing outgoing streams to SRT subscribers, enabling cross-protocol conversion with RTMP, RTSP, WebRTC, MoQ, HTTP-FLV, and HLS.

## Features

- `audio-transcode` (default): Enables `xiu-codec/audio-transcode` for Opus ↔ AAC audio transcoding when bridging with WebRTC.

## Usage

```toml
[dependencies]
xsrt = "0.2"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
