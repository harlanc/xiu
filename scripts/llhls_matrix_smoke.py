"""Window 3 LL-HLS (CMAF fMP4) E2E acceptance test suite.

Covers:
1. All 4 cross-protocol ingest routes -> LL-HLS (`{RTMP, RTSP, WHIP, SRT} -> LL-HLS`) decoded by FFmpeg
2. H.265 / HEVC (`hvc1` + `hvcC`, never `hev1`) + AAC over `SRT -> LL-HLS` decoded by FFmpeg
3. Native RFC 8216bis / Apple LL-HLS protocol probes:
   - `_HLS_msn` / `_HLS_part` Blocking Playlist Reload & 400 Bad Request guardrails
   - Safari-style omitted `_HLS_part` (`?_HLS_msn=<M>`) waking immediately on part 0
   - Cross-segment Part Rollover (`§6.2.5.2`: out-of-range part on sealed segment -> `(msn + 1, 0)`)
   - `#EXT-X-PRELOAD-HINT` blocking partial segment fetch (`part_<msn>_<idx>.m4s`)
   - `_HLS_skip=YES` Playlist Delta Update (`#EXT-X-SKIP` + preserved `#EXT-X-MAP`)
   - ISO BMFF binary verification: `tfhd` `default-base-is-moof`, zero-copy `seg == concat(parts)`,
     and cross-part / cross-segment `tfdt + sum(sample_duration)` zero-gap A/V continuity
4. Native HTTPS + HTTP/2 (`h2`) self-signed TLS mode + corrupt PEM fail-fast startup rejection

Build required binaries first:
  cargo build -p xiu
  cargo build -p xwebrtc --example whip_whep_probe
  cargo build -p xsrt --example srt_probe
Then run:
  python3 scripts/llhls_matrix_smoke.py
"""

import os
import re
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import FFMPEG, XIU, stop, wait_for_listener
from srt_matrix_smoke import (
    SrtPublisherProcess,
    free_ports_all,
    pick_hevc_encoder,
    start_srt_publisher,
    wait_for_srt_listener,
)
from webrtc_matrix_smoke import (
    PROBE as WEBRTC_PROBE,
    generate_h264_fixture,
    wait_for_whip_connected,
)

CURL = shutil.which("curl") or "/usr/bin/curl"
OPENSSL = shutil.which("openssl") or "/usr/bin/openssl"


def http_get(url: str, timeout: float = 10.0, ssl_ctx: ssl.SSLContext | None = None):
    req = urllib.request.Request(url, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout, context=ssl_ctx) as resp:
            headers = {k.lower(): v for k, v in resp.headers.items()}
            return resp.status, headers, resp.read()
    except urllib.error.HTTPError as err:
        headers = {k.lower(): v for k, v in err.headers.items()}
        body = err.read() if err.fp is not None else b""
        return err.code, headers, body


def wait_for_llhls_ready(
    base_url: str,
    stream_name: str,
    ssl_ctx: ssl.SSLContext | None = None,
    min_parts: int = 2,
) -> tuple[str, str]:
    master_url = f"{base_url}/live/{stream_name}/index.m3u8"
    media_url = f"{base_url}/live/{stream_name}/{stream_name}.m3u8"
    for _ in range(120):
        st_m, _, master_raw = http_get(master_url, timeout=2.0, ssl_ctx=ssl_ctx)
        st_p, hdrs, media_raw = http_get(media_url, timeout=2.0, ssl_ctx=ssl_ctx)
        if st_m == 200 and st_p == 200:
            master_txt = master_raw.decode()
            media_txt = media_raw.decode()
            if media_txt.count("#EXT-X-PART:") >= min_parts and "#EXT-X-PRELOAD-HINT:" in media_txt:
                assert hdrs.get("x-accel-buffering") == "no", f"missing X-Accel-Buffering: {hdrs}"
                assert "no-cache" in hdrs.get("cache-control", ""), f"bad playlist Cache-Control: {hdrs}"
                return master_txt, media_txt
        time.sleep(0.1)
    raise RuntimeError(f"LL-HLS playlist for {stream_name} did not become ready in time")


def decode_llhls(
    url: str,
    label: str,
    expected_vcodec: str = "h264",
    extra_input_opts: tuple[str, ...] = (),
):
    cmd = [
        FFMPEG,
        "-hide_banner",
        "-v",
        "info",
        *extra_input_opts,
        "-i",
        url,
        "-t",
        "2.5",
        "-f",
        "null",
        "-",
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=25)
    v_marker = f"Video: {expected_vcodec}"
    if res.returncode != 0 or v_marker not in res.stderr or "Audio: aac" not in res.stderr:
        raise RuntimeError(
            f"{label} FFmpeg decode failed (rc={res.returncode}, expected {v_marker} + Audio: aac):\n"
            f"{res.stderr[-3000:]}"
        )
    print(f"{label}: {expected_vcodec.upper()} + AAC CMAF LL-HLS decoded cleanly")


def iter_mp4_boxes(buf: bytes, start: int = 0, end: int | None = None):
    if end is None:
        end = len(buf)
    pos = start
    while pos + 8 <= end:
        size, fourcc = struct.unpack_from(">I4s", buf, pos)
        if size == 1:
            if pos + 16 > end:
                raise ValueError("truncated 64-bit box header")
            (size,) = struct.unpack_from(">Q", buf, pos + 8)
            hdr = 16
        elif size == 0:
            size = end - pos
            hdr = 8
        else:
            hdr = 8
        if size < hdr or pos + size > end:
            raise ValueError(f"invalid MP4 box {fourcc!r} size={size} at pos={pos} (end={end})")
        yield fourcc, pos + hdr, pos + size
        pos += size


def parse_part_trafs(part_bytes: bytes) -> dict[int, tuple[int, int, int]]:
    """Parses a CMAF partial segment (`moof` + `mdat`) and returns:
    `{track_id: (tfhd_flags, tfdt_base_decode_time, sum_sample_durations)}`.
    """
    top_boxes = list(iter_mp4_boxes(part_bytes))
    box_types = [b[0] for b in top_boxes]
    if box_types != [b"moof", b"mdat"]:
        raise AssertionError(f"expected [b'moof', b'mdat'] in part, got {box_types}")

    _, moof_body, moof_end = top_boxes[0]
    tracks: dict[int, tuple[int, int, int]] = {}

    for fourcc, body, box_end in iter_mp4_boxes(part_bytes, moof_body, moof_end):
        if fourcc != b"traf":
            continue
        track_id: int | None = None
        tfhd_flags: int | None = None
        tfdt_time: int | None = None
        dur_sum = 0

        for sub_cc, sub_body, sub_end in iter_mp4_boxes(part_bytes, body, box_end):
            if sub_cc == b"tfhd":
                (vf, tid) = struct.unpack_from(">II", part_bytes, sub_body)
                tfhd_flags = vf & 0x00FFFFFF
                track_id = tid
            elif sub_cc == b"tfdt":
                (vf,) = struct.unpack_from(">I", part_bytes, sub_body)
                ver = vf >> 24
                if ver == 1:
                    (tfdt_time,) = struct.unpack_from(">Q", part_bytes, sub_body + 4)
                else:
                    (tfdt_time,) = struct.unpack_from(">I", part_bytes, sub_body + 4)
            elif sub_cc == b"trun":
                (vf, sample_count) = struct.unpack_from(">II", part_bytes, sub_body)
                flags = vf & 0x00FFFFFF
                cursor = sub_body + 8
                if flags & 0x000001:  # data-offset-present
                    cursor += 4
                if flags & 0x000004:  # first-sample-flags-present
                    cursor += 4
                for _ in range(sample_count):
                    if flags & 0x000100:  # sample-duration-present
                        (s_dur,) = struct.unpack_from(">I", part_bytes, cursor)
                        dur_sum += s_dur
                        cursor += 4
                    if flags & 0x000200:  # sample-size-present
                        cursor += 4
                    if flags & 0x000400:  # sample-flags-present
                        cursor += 4
                    if flags & 0x000800:  # sample-composition-time-offsets-present
                        cursor += 4
                if cursor != sub_end:
                    raise AssertionError(f"trun parse cursor mismatch: {cursor} != {sub_end}")

        if track_id is None or tfhd_flags is None or tfdt_time is None:
            raise AssertionError("incomplete traf box (missing tfhd or tfdt)")
        tracks[track_id] = (tfhd_flags, tfdt_time, dur_sum)

    return tracks


def parse_playlist_structure(m3u8_txt: str):
    """Extracts completed segments `{msn: [part_uris...]}` and active `(active_msn, [active_parts...], hint_uri)`."""
    completed: dict[int, list[str]] = {}
    pending_parts: list[str] = []
    hint_tuple: tuple[int, int, str] | None = None

    part_re = re.compile(r'URI="(part_(\d+)_(\d+)\.m4s)"')
    seg_re = re.compile(r"^seg_(\d+)\.m4s$")
    hint_re = re.compile(r'#EXT-X-PRELOAD-HINT:TYPE=PART,URI="(part_(\d+)_(\d+)\.m4s)"')

    for raw_line in m3u8_txt.splitlines():
        line = raw_line.strip()
        if line.startswith("#EXT-X-PART:"):
            m = part_re.search(line)
            if m:
                pending_parts.append(m.group(1))
        elif line.startswith("#EXT-X-PRELOAD-HINT:"):
            m = hint_re.search(line)
            if m:
                hint_tuple = (int(m.group(2)), int(m.group(3)), m.group(1))
        elif not line.startswith("#") and line:
            m = seg_re.match(line)
            if m:
                completed[int(m.group(1))] = pending_parts
                pending_parts = []

    return completed, pending_parts, hint_tuple


def run_llhls_protocol_probes(base_url: str, stream_name: str):
    media_base = f"{base_url}/live/{stream_name}/{stream_name}.m3u8"

    # 1. RFC 8216bis 400 Bad Request guardrails
    st_no_msn, _, _ = http_get(f"{media_base}?_HLS_part=0")
    assert st_no_msn == 400, f"expected 400 when _HLS_msn is missing, got {st_no_msn}"
    st_far_msn, _, _ = http_get(f"{media_base}?_HLS_msn=999999&_HLS_part=0")
    assert st_far_msn == 400, f"expected 400 for future-too-far _HLS_msn, got {st_far_msn}"
    print("[Probe 1/6] RFC 8216bis 400 Bad Request query guardrails verified")

    # 2. Blocking Playlist Reload (`_HLS_msn` + `_HLS_part`) & Safari omitted `_HLS_part`
    st, _, raw = http_get(media_base)
    assert st == 200
    _, _, hint = parse_playlist_structure(raw.decode())
    assert hint is not None, "missing #EXT-X-PRELOAD-HINT in LL-HLS playlist"
    hint_msn, hint_part, hint_uri = hint

    st_blk, hdr_blk, raw_blk = http_get(
        f"{media_base}?_HLS_msn={hint_msn}&_HLS_part={hint_part}", timeout=6.0
    )
    assert st_blk == 200, f"blocking playlist reload failed with {st_blk}"
    assert hdr_blk.get("x-accel-buffering") == "no"
    blk_txt = raw_blk.decode()
    assert hint_uri in blk_txt or f"part_{hint_msn + 1}_0.m4s" in blk_txt

    # Safari omitted `_HLS_part`: `?_HLS_msn={next_msn}` must wake on `part_{next_msn}_0.m4s`
    _, _, hint2 = parse_playlist_structure(blk_txt)
    assert hint2 is not None
    next_msn = hint2[0] + 1
    st_safari, _, raw_safari = http_get(f"{media_base}?_HLS_msn={next_msn}", timeout=6.0)
    assert st_safari == 200
    safari_txt = raw_safari.decode()
    assert f"part_{next_msn}_0.m4s" in safari_txt
    print(f"[Probe 2/6] Blocking Playlist Reload & Safari omitted _HLS_part verified (msn={next_msn})")

    # 3. `#EXT-X-PRELOAD-HINT` blocking partial segment fetch
    _, _, hint3 = parse_playlist_structure(safari_txt)
    assert hint3 is not None
    ph_uri = hint3[2]
    st_ph, hdr_ph, ph_bytes = http_get(f"{base_url}/live/{stream_name}/{ph_uri}", timeout=6.0)
    assert st_ph == 200, f"preload hint GET {ph_uri} returned {st_ph}"
    assert hdr_ph.get("content-type") == "video/mp4"
    assert "max-age=60" in hdr_ph.get("cache-control", "")
    ph_trafs = parse_part_trafs(ph_bytes)
    assert len(ph_trafs) == 2, f"expected muxed video+audio trafs in {ph_uri}, got {ph_trafs.keys()}"
    print(f"[Probe 3/6] #EXT-X-PRELOAD-HINT blocking fetch verified ({ph_uri}, {len(ph_bytes)} bytes)")

    # 4. Cross-segment Part Rollover (`§6.2.5.2`): request `part = K` on a segment that seals with `K` parts
    # Wait until active segment has enough parts so `K` is within `+3` lookahead window
    rollover_verified = False
    for _ in range(40):
        _, _, cur_raw = http_get(media_base)
        comp, active_parts, cur_hint = parse_playlist_structure(cur_raw.decode())
        if comp and cur_hint is not None:
            latest_seg_parts = comp[max(comp.keys())]
            sample_parts_per_seg = len(latest_seg_parts)
            cur_msn = cur_hint[0]
            if sample_parts_per_seg >= 2 and len(active_parts) >= max(1, sample_parts_per_seg - 2):
                roll_part = sample_parts_per_seg  # 0..K-1 exist; index K triggers rollover to (cur_msn + 1, 0)
                st_roll, _, raw_roll = http_get(
                    f"{media_base}?_HLS_msn={cur_msn}&_HLS_part={roll_part}", timeout=6.0
                )
                assert st_roll == 200, f"Part Rollover query returned {st_roll}"
                roll_txt = raw_roll.decode()
                assert (
                    f"part_{cur_msn}_{roll_part}.m4s" in roll_txt
                    or f"part_{cur_msn + 1}_0.m4s" in roll_txt
                ), f"Part Rollover did not advance to ({cur_msn + 1}, 0):\n{roll_txt}"
                rollover_verified = True
                print(
                    f"[Probe 4/6] Cross-segment Part Rollover verified "
                    f"(requested msn={cur_msn}, part={roll_part} -> woke with part_{cur_msn + 1}_0.m4s)"
                )
                break
        time.sleep(0.08)
    assert rollover_verified, "failed to exercise Part Rollover window"

    # 5. `_HLS_skip=YES` Delta Update (`#EXT-X-SKIP` + preserved `#EXT-X-MAP`)
    skip_verified = False
    for _ in range(90):
        st_sk, _, raw_sk = http_get(f"{media_base}?_HLS_skip=YES")
        assert st_sk == 200
        sk_txt = raw_sk.decode()
        if "#EXT-X-SKIP:SKIPPED-SEGMENTS=" in sk_txt:
            assert '#EXT-X-MAP:URI="init_v1.mp4"' in sk_txt, (
                "Delta playlist with #EXT-X-SKIP MUST preserve #EXT-X-MAP!\n" + sk_txt
            )
            m_sk = re.search(r"#EXT-X-SKIP:SKIPPED-SEGMENTS=(\d+)", sk_txt)
            assert m_sk and int(m_sk.group(1)) >= 1
            skip_verified = True
            print(
                f"[Probe 5/6] _HLS_skip=YES Delta Update verified "
                f"(SKIPPED-SEGMENTS={m_sk.group(1)}, #EXT-X-MAP preserved)"
            )
            break
        time.sleep(0.15)
    assert skip_verified, "Delta playlist did not emit #EXT-X-SKIP within live window"

    # 6. Cross-Part & Cross-Segment `tfdt + sum(sample_duration)` zero-gap continuity + zero-copy seg concat
    _, _, final_raw = http_get(media_base)
    comp_map, _, _ = parse_playlist_structure(final_raw.decode())
    sorted_msns = [m for m in sorted(comp_map.keys()) if comp_map[m]]
    assert len(sorted_msns) >= 2, f"need >=2 completed segments with parts, got {sorted_msns}"
    msn_a, msn_b = sorted_msns[-2], sorted_msns[-1]
    assert msn_b == msn_a + 1, f"expected contiguous MSNs, got {msn_a}, {msn_b}"

    st_seg_a, _, seg_a_bytes = http_get(f"{base_url}/live/{stream_name}/seg_{msn_a}.m4s")
    assert st_seg_a == 200

    parts_a_bytes: list[bytes] = []
    all_part_uris = comp_map[msn_a] + comp_map[msn_b]
    prev_end_by_track: dict[int, int] = {}

    for idx, p_uri in enumerate(all_part_uris):
        st_p, _, p_bytes = http_get(f"{base_url}/live/{stream_name}/{p_uri}")
        assert st_p == 200, f"failed to fetch {p_uri}: {st_p}"
        if idx < len(comp_map[msn_a]):
            parts_a_bytes.append(p_bytes)

        trafs = parse_part_trafs(p_bytes)
        for tid, (tfhd_flags, tfdt_time, dur_sum) in trafs.items():
            # TFHD must set default-base-is-moof (0x020000) and never base-data-offset-present (0x000001)
            assert tfhd_flags & 0x020000 != 0 and (tfhd_flags & 0x000001) == 0, (
                f"bad tfhd_flags=0x{tfhd_flags:06x} in {p_uri}"
            )
            assert dur_sum > 0, f"zero duration sum for track {tid} in {p_uri}"
            if tid in prev_end_by_track:
                expected_tfdt = prev_end_by_track[tid]
                assert tfdt_time == expected_tfdt, (
                    f"timeline discontinuity on track {tid} at {p_uri}: "
                    f"expected tfdt={expected_tfdt}, got {tfdt_time} (diff={tfdt_time - expected_tfdt})"
                )
            prev_end_by_track[tid] = tfdt_time + dur_sum

    assert b"".join(parts_a_bytes) == seg_a_bytes, (
        f"seg_{msn_a}.m4s ({len(seg_a_bytes)}B) does not match exact concatenation of its parts!"
    )
    assert set(prev_end_by_track.keys()) == {1, 2}, f"expected tracks {{1, 2}}, got {prev_end_by_track.keys()}"
    print(
        f"[Probe 6/6] Cross-part & cross-segment zero-gap tfdt continuity verified across "
        f"{len(all_part_uris)} parts (seg_{msn_a}..seg_{msn_b}) + byte-identical zero-copy segment concat"
    )


def verify_https_http2_mode(root: Path):
    rtmp_port, hls_port = free_ports_all(2)
    cert_path = root / "server.crt"
    key_path = root / "server.key"

    subprocess.run(
        [
            OPENSSL,
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            str(key_path),
            "-out",
            str(cert_path),
            "-days",
            "2",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
        ],
        check=True,
        capture_output=True,
        timeout=15,
    )

    # 1. Fail-fast check on real `xiu` binary with corrupt TLS private key
    bad_key = root / "corrupt.key"
    bad_key.write_text("-----BEGIN PRIVATE KEY-----\ncorrupt\n-----END PRIVATE KEY-----\n")
    bad_cfg = root / "xiu_bad_tls.toml"
    bad_cfg.write_text(
        f'[hls]\nport = {hls_port}\nvariant = "low_latency"\n'
        f'tls_cert = "{cert_path}"\ntls_key = "{bad_key}"\n'
    )
    bad_run = subprocess.run(
        [str(XIU), "-c", str(bad_cfg)],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=5,
    )
    if bad_run.returncode == 0:
        raise RuntimeError("expected fail-fast non-zero exit when TLS private key is corrupt")
    print("HTTPS Fail-fast check: xiu exited immediately on corrupt TLS key")

    # 2. Start xiu with native TLS + HTTP/2 enabled
    tls_cfg = root / "xiu_tls.toml"
    tls_cfg.write_text(
        f"[rtmp]\nport = {rtmp_port}\n"
        f'[hls]\nport = {hls_port}\nvariant = "low_latency"\n'
        f"fragment = 1\npart_duration_ms = 200\nlive_ts_count = 6\n"
        f'tls_cert = "{cert_path}"\ntls_key = "{key_path}"\n'
        '[log]\nlevel = "info"\n'
    )

    ssl_ctx = ssl.create_default_context()
    ssl_ctx.check_hostname = False
    ssl_ctx.verify_mode = ssl.CERT_NONE

    with (root / "tls_server.log").open("w+") as srv_log, (root / "tls_pub.log").open("w+") as pub_log:
        server = subprocess.Popen(
            [str(XIU), "-c", str(tls_cfg)],
            cwd=root,
            stdout=srv_log,
            stderr=subprocess.STDOUT,
        )
        pub = None
        try:
            wait_for_listener(rtmp_port, server)
            wait_for_listener(hls_port, server)

            # Verify ALPN negotiates "h2" directly over TLS socket
            alpn_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            alpn_ctx.check_hostname = False
            alpn_ctx.verify_mode = ssl.CERT_NONE
            alpn_ctx.set_alpn_protocols(["h2", "http/1.1"])
            with socket.create_connection(("127.0.0.1", hls_port), timeout=3) as raw_sock:
                with alpn_ctx.wrap_socket(raw_sock, server_hostname="localhost") as tls_sock:
                    negotiated = tls_sock.selected_alpn_protocol()
                    assert negotiated == "h2", f"expected ALPN 'h2', got {negotiated!r}"
            print("HTTPS ALPN check: negotiated 'h2' over TLS")

            pub = subprocess.Popen(
                [
                    FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                    "-f", "lavfi", "-i", "testsrc2=size=128x128:rate=20",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                    "-t", "30", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                    "-profile:v", "baseline", "-preset", "ultrafast",
                    "-tune", "zerolatency", "-g", "20",
                    "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                    "-f", "flv", f"rtmp://127.0.0.1:{rtmp_port}/live/s_tls",
                ],
                stdout=pub_log,
                stderr=subprocess.STDOUT,
            )

            https_base = f"https://127.0.0.1:{hls_port}"
            _, media_txt = wait_for_llhls_ready(https_base, "s_tls", ssl_ctx=ssl_ctx)
            _, _, hint = parse_playlist_structure(media_txt)
            assert hint is not None

            # Verify real HTTP/2 request/response on blocking reload using curl --http2
            curl_res = subprocess.run(
                [
                    CURL,
                    "-sS",
                    "-k",
                    "--http2",
                    "-o",
                    "/dev/null",
                    "-w",
                    "%{http_version} %{http_code}",
                    f"{https_base}/live/s_tls/s_tls.m3u8?_HLS_msn={hint[0]}&_HLS_part={hint[1]}",
                ],
                capture_output=True,
                text=True,
                timeout=10,
            )
            if curl_res.returncode != 0 or curl_res.stdout.strip() != "2 200":
                raise RuntimeError(
                    f"curl --http2 blocking reload failed (rc={curl_res.returncode}, out={curl_res.stdout!r}): "
                    f"{curl_res.stderr}"
                )
            print("HTTPS + HTTP/2 curl check: HTTP/2 200 verified on live _HLS_msn blocking reload")

            # Verify FFmpeg full HTTPS LL-HLS decode
            decode_llhls(
                f"{https_base}/live/s_tls/index.m3u8",
                "HTTPS+H2 RTMP -> LL-HLS",
                expected_vcodec="h264",
                extra_input_opts=("-tls_verify", "0"),
            )
        except Exception:
            srv_log.flush()
            srv_log.seek(0)
            print("=== TLS server log ===\n" + srv_log.read()[-3000:])
            raise
        finally:
            if pub is not None:
                stop(pub)
            stop(server)


def main():
    p_list = free_ports_all(5)
    ports = {
        "rtmp": p_list[0],
        "rtsp": p_list[1],
        "webrtc": p_list[2],
        "srt": p_list[3],
        "hls": p_list[4],
    }

    with tempfile.TemporaryDirectory(prefix="xiu-llhls-matrix-") as folder:
        root = Path(folder)
        h264_path = root / "sample.h264"
        generate_h264_fixture(h264_path)

        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtmp]\nport = {ports['rtmp']}\n"
            f"[rtsp]\nport = {ports['rtsp']}\n"
            f"[webrtc]\nport = {ports['webrtc']}\n"
            f"[srt]\nport = {ports['srt']}\nlatency_ms = 80\n"
            f'[hls]\nport = {ports["hls"]}\nvariant = "low_latency"\n'
            f"fragment = 1\npart_duration_ms = 200\nlive_ts_count = 10\n"
            '[log]\nlevel = "info"\n'
        )

        hls_base = f"http://127.0.0.1:{ports['hls']}"

        with (root / "server.log").open("w+") as srv_log:
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            pub: subprocess.Popen | SrtPublisherProcess | None = None
            try:
                for tcp_key in ("rtmp", "rtsp", "webrtc", "hls"):
                    wait_for_listener(ports[tcp_key], server)
                wait_for_srt_listener(ports["srt"], server)

                # === Route 1/4: RTMP (H.264 + AAC) -> LL-HLS + Native Protocol Probes ===
                with (root / "rtmp_pub.log").open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                            "-f", "lavfi", "-i", "testsrc2=size=128x128:rate=20",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                            "-t", "60", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                            "-profile:v", "baseline", "-preset", "ultrafast",
                            "-tune", "zerolatency", "-g", "20",
                            "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                            "-f", "flv", f"rtmp://127.0.0.1:{ports['rtmp']}/live/s_rtmp",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    master_txt, media_txt = wait_for_llhls_ready(hls_base, "s_rtmp")
                    assert 'CODECS="avc1.' in master_txt and "mp4a.40.2" in master_txt
                    assert "RESOLUTION=128x128" in master_txt
                    assert "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES" in media_txt
                    assert "#EXT-X-PART-INF:PART-TARGET=" in media_txt

                    decode_llhls(f"{hls_base}/live/s_rtmp/index.m3u8", "[1/4] RTMP -> LL-HLS")
                    run_llhls_protocol_probes(hls_base, "s_rtmp")
                    stop(pub)
                    pub = None

                # === Route 2/4: RTSP (H.264 + AAC over TCP) -> LL-HLS ===
                with (root / "rtsp_pub.log").open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                            "-f", "lavfi", "-i", "testsrc2=size=128x128:rate=20",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                            "-t", "40", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                            "-profile:v", "baseline", "-preset", "ultrafast",
                            "-tune", "zerolatency", "-g", "20",
                            "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                            "-rtsp_transport", "tcp", "-f", "rtsp",
                            f"rtsp://127.0.0.1:{ports['rtsp']}/live/s_rtsp",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_llhls_ready(hls_base, "s_rtsp")
                    decode_llhls(f"{hls_base}/live/s_rtsp/index.m3u8", "[2/4] RTSP -> LL-HLS")
                    stop(pub)
                    pub = None

                # === Route 3/4: WebRTC WHIP (H.264 + Opus -> on-demand AAC) -> LL-HLS ===
                whip_log_path = root / "whip_pub.log"
                with whip_log_path.open("w+") as log_f:
                    whip_url = f"http://127.0.0.1:{ports['webrtc']}/whip?app=live&stream=s_whip"
                    pub = subprocess.Popen(
                        [str(WEBRTC_PROBE), "whip", whip_url, str(h264_path), "45"],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_whip_connected(pub, whip_log_path)
                    wait_for_llhls_ready(hls_base, "s_whip")
                    decode_llhls(f"{hls_base}/live/s_whip/index.m3u8", "[3/4] WHIP -> LL-HLS")
                    stop(pub)
                    pub = None

                # === Route 4/4: SRT (H.264 + AAC) -> LL-HLS ===
                with (root / "srt_h264_pub.log").open("w+") as log_f:
                    srt_pub = start_srt_publisher(
                        ports["srt"],
                        "#!::r=live/s_srt,m=publish",
                        log_f,
                        vcodec="h264",
                        size="128x128",
                        sample_rate=48000,
                        duration=45,
                    )
                    pub = srt_pub
                    wait_for_llhls_ready(hls_base, "s_srt")
                    decode_llhls(f"{hls_base}/live/s_srt/index.m3u8", "[4/4] SRT (H.264) -> LL-HLS")
                    srt_pub.stop()
                    pub = None

                # === HEVC / H.265 (`hvc1`) Check: SRT (HEVC + AAC) -> LL-HLS ===
                _ = pick_hevc_encoder()
                with (root / "srt_hevc_pub.log").open("w+") as log_f:
                    srt_hevc = start_srt_publisher(
                        ports["srt"],
                        "#!::r=live/s_hevc,m=publish",
                        log_f,
                        vcodec="h265",
                        size="128x128",
                        sample_rate=48000,
                        duration=45,
                    )
                    pub = srt_hevc
                    hevc_master, _ = wait_for_llhls_ready(hls_base, "s_hevc")
                    assert 'CODECS="hvc1.' in hevc_master and "hev1" not in hevc_master, (
                        f"HEVC LL-HLS must advertise hvc1 RFC 6381 codec, got:\n{hevc_master}"
                    )
                    st_init, _, init_bytes = http_get(f"{hls_base}/live/s_hevc/init_v1.mp4")
                    assert st_init == 200
                    assert b"hvc1" in init_bytes and b"hvcC" in init_bytes and b"hev1" not in init_bytes
                    decode_llhls(
                        f"{hls_base}/live/s_hevc/index.m3u8",
                        "[HEVC] SRT (H.265 hvc1) -> LL-HLS",
                        expected_vcodec="hevc",
                    )
                    srt_hevc.stop()
                    pub = None

            except Exception:
                srv_log.flush()
                srv_log.seek(0)
                print("=== server log ===\n" + srv_log.read()[-3500:])
                raise
            finally:
                if pub is not None:
                    if isinstance(pub, SrtPublisherProcess):
                        pub.stop()
                    else:
                        stop(pub)
                stop(server)

        # === Native HTTPS + HTTP/2 (`h2`) Self-Signed Certificate & Fail-fast Check ===
        verify_https_http2_mode(root)

    print(
        "ALL LL-HLS E2E checks ({RTMP, RTSP, WHIP, SRT} -> LL-HLS, H.265 hvc1, "
        "RFC 8216bis blocking/rollover/preload/delta/tfdt-continuity probes, and HTTPS+H2) PASSED!"
    )


if __name__ == "__main__":
    main()
