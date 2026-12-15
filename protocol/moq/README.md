# `xmoq` — Pure Safe Rust Media over QUIC (`moqt-22` + `MSF` + `LOC`)

`xmoq` (`protocol/moq`) is `xiu`'s native Media over QUIC protocol stack built directly on `quinn` and the zero-copy `xiu-core` (`Hub` + `GopRingBuffer`) microkernel, without external `h3` or third-party relay caches.

## Standards & Interoperability

- **Transport**: Single UDP port multiplexing **HTTP/3 WebTransport (`h3`, `WT-Protocol: moqt-22`)** and **Raw QUIC (`ALPN: moqt-22`)**.
- **Wire Protocol**: IETF `draft-ietf-moq-transport-22` (`moqt-22`), enforcing `u16` Big-Endian message lengths, strict Control / Request / Subgroup stream separation, and client/server `RequestId` parity.
- **Catalog & Media Container**:
  - **MSF (`draft-ietf-moq-msf-01`, backward-compatible with `draft-00`)** on the `"catalog"` track (`packaging = "loc"`, `initDataList` / `initRef`).
  - **LOC (`draft-ietf-moq-loc-04`)** microsecond presentation timestamps (`0x10` / `0x06`, optional `0x08` timescale rescaling) carrying H.264 (`avc1`/`avcC`), H.265 (`hvc1`/`hvcC`), AV1 (`av01`/`av1C`), AAC (`mp4a.40.2`/ASC), and Opus (`opus`/`OpusHead`).
- **Dual Ingest & `.msf` Transparent Routing**:
  - Supports both `PUBLISH_NAMESPACE (0x06)` reverse-subscription (`moq.dev` / WebCodecs) and direct `PUBLISH (0x1D)` push.
  - Automatically strips trailing `.msf` broadcast suffixes when mapping to `xiu-core`'s `StreamKey(app, stream)` so streams remux cleanly across RTMP, RTSP, WebRTC (WHIP/WHEP), SRT, HTTP-FLV, and LL-HLS, while advertising `<stream>.msf` to `SUBSCRIBE_NAMESPACE (0x50)` discovery clients.
- **Zero-Setup 13-Day ECDSA TLS & Built-in WebCodecs UI**:
  - Auto-generates a Chrome-compatible **13-day ECDSA P-256** self-signed certificate via `rcgen` when `tls_cert` / `tls_key` are omitted.
  - When `web_ui = true` (default), binds a lightweight same-port TCP HTTP server exposing:
    - `GET /certificate.sha256` — Leaf certificate SHA-256 hex fingerprint (`Access-Control-Allow-Origin: *`).
    - `GET /{app}/{stream}` — Built-in zero-dependency **WebTransport + WebCodecs Player** (`VideoDecoder` + `AudioDecoder`).
    - `GET /{app}/{stream}/publish` — Built-in **WebTransport + WebCodecs Camera / Screen / Local File Publisher** (`VideoEncoder` + `AudioEncoder`).

## Configuration (`[moq]`)

```toml
[moq]
enabled = true
bind = "0.0.0.0"
port = 4443
web_ui = true
initial_gops = 1
ring_capacity = 2048
# tls_cert = "/path/to/fullchain.pem"
# tls_key  = "/path/to/privkey.pem"
```

## CLI Probe (`moq_probe`)

```bash
# Run in-process WebTransport <-> Hub <-> Raw QUIC self-test
cargo run -p xmoq --example moq_probe -- selftest

# Publish over HTTP/3 WebTransport (auto-fetches /certificate.sha256)
cargo run -p xmoq --example moq_probe -- publish --url http://127.0.0.1:4443/live/test.msf --video h264 --audio opus

# Subscribe over Raw QUIC (ALPN: moqt-22) with on-demand Opus -> AAC audio bridge
cargo run -p xmoq --example moq_probe -- subscribe --url "moqt://127.0.0.1:4443/live/test?audio=aac"
```
