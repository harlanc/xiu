# hls

Pure Rust HLS and Low-Latency HLS (LL-HLS / CMAF fMP4) server and segmenter for the [xiu](https://github.com/harlanc/xiu) live media server.

## Overview

`hls` subscribes to `xiu-core` streams (`RTMP`, `RTSP`, `WebRTC/WHIP`, `SRT`, `MoQ`) and serves live playlists and segments with zero changes to the `xiu-core` microkernel:

- **Three `variant` modes**:
  - `"mpegts"` *(default)* — Classic HLS (`.ts` segments + `<stream>.m3u8`), 100% backward compatible with existing workflows and legacy players.
  - `"fmp4"` — Standard CMAF fMP4 (`init_v{ver}.mp4` + `seg_{msn}.m4s`, `#EXT-X-VERSION:7`) with muxed H.264 (`avc1`) / H.265 (`hvc1`) / AV1 (`av01`) + AAC (`mp4a`).
  - `"low_latency"` — Production LL-HLS compliant with **IETF `draft-pantos-hls-rfc8216bis`** and **Apple HLS Authoring Specification** (`#EXT-X-VERSION:9`), featuring:
    - Pure in-memory zero-copy `Bytes` sliding window (`+3` retention grace period to eliminate `404` races).
    - `tokio::sync::watch`-driven **Blocking Playlist Reload** (`_HLS_msn` / `_HLS_part`, Safari omitted `_HLS_part -> 0`, and cross-segment Part Rollover).
    - **`#EXT-X-PRELOAD-HINT`** blocking partial segment delivery (`part_{msn}_{idx}.m4s`) with seamless rollover redirection on early IDR boundaries.
    - **Playlist Delta Updates** (`_HLS_skip=YES` -> `#EXT-X-SKIP` while preserving `#EXT-X-MAP`).
    - Frame-rate adaptive `PART-TARGET` (`>= 85%` duration floor), `KeyframeStartAligner`, cumulative segment drift compensation, and dynamic track reconfiguration (`init_v2.mp4` + `#EXT-X-DISCONTINUITY-SEQUENCE`).
- **On-demand & eager recording modes**:
  - `mode = "on_demand"` *(default)*: Lazy segmenting starts on first viewer request and hibernates after `idle_timeout_secs` of inactivity.
  - `mode = "eager_record"` or `record = true` / `s3`: Asynchronously writes full parent segments and VOD playlists (`vod_<stream>.m3u8`) to local disk or S3 without touching the 200ms LL-HLS hot path.
- **Dual-mode HTTP / Native TLS + HTTP/2 (`h2`)**:
  - Serves zero-overhead plaintext HTTP by default, or native `HTTPS + HTTP/2` (ALPN `h2`, `http/1.1` via `tokio-rustls` + `ring`) when `tls_cert` and `tls_key` are configured.

## URL Contract

| Endpoint | Description |
| :--- | :--- |
| `/<app>/<stream>/index.m3u8` (or `master.m3u8`) | **Multivariant Playlist** with RFC 6381 `CODECS` (`avc1.*` / `hvc1.*` / `av01.*`, `mp4a.40.2`) and `RESOLUTION`, pointing to `<stream>.m3u8` (`fmp4` & `low_latency` variants). |
| `/<app>/<stream>/<stream>.m3u8` | **Media Playlist** (supports `?_HLS_msn=<M>&_HLS_part=<P>&_HLS_skip=YES` in `low_latency` mode; non-`_HLS_*` auth query parameters are validated and forwarded). |
| `/<app>/<stream>/init_v<ver>.mp4` | CMAF Initialization Segment (`ftyp` + `moov`). |
| `/<app>/<stream>/seg_<msn>.m4s` | Full CMAF parent segment streamed zero-copy from its constituent parts. |
| `/<app>/<stream>/part_<msn>_<idx>.m4s` | 0-based LL-HLS Partial Segment (`moof` + `mdat`). |

## Configuration (`xiu.toml`)

```toml
[hls]
enabled = true
bind = "0.0.0.0"
port = 8081
variant = "low_latency"  # "mpegts" (default) | "fmp4" | "low_latency"
mode = "on_demand"       # "on_demand" | "eager_record"
idle_timeout_secs = 15
record = false
fragment = 2             # target parent segment duration in seconds (1..=2 recommended for low_latency)
part_duration_ms = 200   # partial segment target duration in ms (default 200, range 100..=1000, < fragment * 1000)
live_ts_count = 6        # sliding window parent segment count
# Optional native HTTPS + HTTP/2 (set both to enable ALPN h2 + http/1.1; fail-fast verified at startup):
# tls_cert = "/path/to/fullchain.pem"
# tls_key  = "/path/to/privkey.pem"
```

## Deployment Modes for LL-HLS

Apple Safari (`AVPlayer`) and browser LL-HLS players multiplex blocking playlist reloads (`_HLS_msn`) alongside `#EXT-X-PRELOAD-HINT` media requests over **HTTP/2 (`h2`)** so long-polling never starves segment downloads under HTTP/1.1 connection limits. `xiu` supports two deployment postures out of the box:

### Mode 1: Standalone Direct HTTPS + HTTP/2 (Single Binary / LAN Safari Debugging)

Generate a self-signed certificate (or use a Let's Encrypt / mkcert certificate) and configure `tls_cert` + `tls_key` in `[hls]`:

```bash
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout server.key -out server.crt -days 365 \
  -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
```

```toml
[hls]
enabled = true
port = 8081
variant = "low_latency"
fragment = 2
part_duration_ms = 200
tls_cert = "./server.crt"
tls_key  = "./server.key"
```

Play directly via `https://<host>:8081/<app>/<stream>/index.m3u8` in Safari, `hls.js`, or `ffplay`.

### Mode 2: Plaintext HTTP behind Nginx / CDN TLS 443 Termination

Leave `tls_cert` and `tls_key` unset so `xiu` listens on plaintext HTTP (`127.0.0.1:8081`). `xiu` automatically emits `X-Accel-Buffering: no` and `Cache-Control: no-cache, no-store` on playlists / `404` responses (and `Cache-Control: public, max-age=60` on immutable `.m4s` / `init_v*.mp4` objects), preventing proxy buffering stalls on blocking reloads:

```nginx
server {
    listen 443 ssl http2;
    server_name live.example.com;

    ssl_certificate     /etc/ssl/certs/fullchain.pem;
    ssl_certificate_key /etc/ssl/private/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8081;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_buffering off;
        proxy_read_timeout 30s;
    }
}
```

## Usage as a Library

```toml
[dependencies]
hls = "0.6"
```

## License

MIT — see the [xiu repository](https://github.com/harlanc/xiu) for details.
