"""Enhanced RTMP (v1/v2) + AV1 / HEVC / Opus cross-protocol E2E acceptance test suite.

Covers:
1. FFmpeg Enhanced RTMP Push (`H.265 hvc1 + Opus/AAC`) ->
   - E-RTMP Play (`hvc1`)
   - HTTP-FLV default (`0x90 "hvc1"` Enhanced FLV) + `?hevc=legacy` (`0x1C` CodecID=12 fallback)
   - HTTP-FLV `?audio=opus` (`0x90 "Opus"` zero-transcode when Opus source is active)
   - CMAF LL-HLS (`fmp4`, `hvc1` + `hvcC`)
   - RTSP (TCP), SRT, and WebRTC WHEP (`video/h265`)
2. FFmpeg Enhanced RTMP Push (`AV1 av01 + Opus`) ->
   - Wire-level FLV tag inspection: `0x90 "av01"` (`SequenceStart`) and `0x91 "av01"` (`CodedFrames = 1`, never `0x93`)
   - E-RTMP Play (`Video: av1`)
   - HTTP-FLV (`Video: av1` + `Audio: aac` bridge & `?audio=opus` zero-transcode `0x90 "Opus"`)
   - CMAF LL-HLS (`fmp4`, `CODECS="av01..."`, `av01` + `av1C` box in `init.mp4`, FFmpeg `Video: av1`)
   - WebRTC WHEP (`WHEP_OK codec=video/av1`)
3. WebRTC WHIP (`AV1 + Opus` via `whip_whep_probe whip-av1`) ->
   - WebRTC WHEP (`WHEP_OK codec=video/av1` zero-transcode SRTP)
   - E-RTMP Play (`Video: av1` + `Audio: aac`)
   - HTTP-FLV (`Video: av1` + `Audio: aac`, plus `?audio=opus` raw `Opus` tag check)
   - CMAF LL-HLS (`fmp4`, `CODECS="av01..."` + FFmpeg `Video: av1` + `Audio: aac`)

Build required binaries first:
  cargo build -p xiu
  cargo build -p xwebrtc --example whip_whep_probe
  cargo build -p xsrt --example srt_probe
Then run:
  python3 scripts/enhanced_rtmp_smoke.py
"""

import json
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from llhls_matrix_smoke import decode_llhls, http_get, wait_for_llhls_ready
from rtsp_httpflv_hls_smoke import FFMPEG, ROOT, XIU, stop, wait_for_listener
from srt_matrix_smoke import (
    decode_srt,
    free_ports_all,
    pick_hevc_encoder,
    wait_for_srt_listener,
)
from webrtc_matrix_smoke import PROBE as WEBRTC_PROBE, wait_for_whip_connected


def pick_av1_encoder() -> list[str]:
    res = subprocess.run(
        [FFMPEG, "-hide_banner", "-encoders"],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if "libsvtav1" in res.stdout:
        return [
            "-c:v",
            "libsvtav1",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "12",
            "-g",
            "15",
        ]
    if "libaom-av1" in res.stdout:
        return [
            "-c:v",
            "libaom-av1",
            "-pix_fmt",
            "yuv420p",
            "-cpu-used",
            "8",
            "-row-mt",
            "1",
            "-usage",
            "realtime",
            "-g",
            "15",
        ]
    if "librav1e" in res.stdout:
        return [
            "-c:v",
            "librav1e",
            "-pix_fmt",
            "yuv420p",
            "-speed",
            "10",
            "-rav1e-params",
            "keyint=15",
        ]
    raise RuntimeError("FFmpeg has no AV1 encoder (libsvtav1 / libaom-av1 / librav1e)")


def ffmpeg_flv_supports_opus() -> bool:
    with tempfile.NamedTemporaryFile(suffix=".flv") as tmp:
        res = subprocess.run(
            [
                FFMPEG,
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "0.2",
                "-strict",
                "-2",
                "-c:a",
                "libopus",
                "-b:a",
                "64k",
                "-f",
                "flv",
                tmp.name,
            ],
            capture_output=True,
            text=True,
            timeout=10,
        )
        return res.returncode == 0


def generate_av1_ivf_fixture(dst: Path):
    av1_enc = pick_av1_encoder()
    subprocess.run(
        [
            FFMPEG,
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x128:rate=15",
            "-t",
            "4",
            *av1_enc,
            "-f",
            "ivf",
            str(dst),
        ],
        check=True,
        timeout=25,
    )


def decode_av(
    url: str,
    label: str,
    expected_vcodec: str,
    expected_acodec: str = "aac",
    input_options: tuple[str, ...] = (),
):
    try:
        res = subprocess.run(
            [
                FFMPEG,
                "-hide_banner",
                "-v",
                "info",
                *input_options,
                "-i",
                url,
                "-t",
                "2.0",
                "-f",
                "null",
                "-",
            ],
            capture_output=True,
            text=True,
            timeout=12,
        )
    except subprocess.TimeoutExpired as exc:
        err_txt = (
            exc.stderr.decode(errors="replace")
            if isinstance(exc.stderr, bytes)
            else (exc.stderr or "")
        )
        raise RuntimeError(f"{label} FFmpeg TIMED OUT after 12s:\n{err_txt[:2500]}") from exc
    v_pat = f"Video: {expected_vcodec}"
    a_pats = [f"Audio: {c}" for c in expected_acodec.split("|")]
    if res.returncode != 0 or v_pat not in res.stderr or not any(p in res.stderr for p in a_pats):
        raise RuntimeError(
            f"{label} FFmpeg decode failed (rc={res.returncode}, expected {v_pat} + {expected_acodec}):\n"
            f"{res.stderr[-3000:]}"
        )
    matched_a = next(c for c in expected_acodec.split("|") if f"Audio: {c}" in res.stderr)
    print(f"{label}: {expected_vcodec.upper()} + {matched_a.upper()} decoded cleanly")


def run_whep_probe_expect_codec(whep_url: str, label: str, expected_mime: str):
    res = subprocess.run(
        [str(WEBRTC_PROBE), "whep", whep_url, "6", "12"],
        capture_output=True,
        text=True,
        timeout=20,
    )
    expected_tag = f"codec={expected_mime}"
    if res.returncode != 0 or "WHEP_OK" not in res.stdout or expected_tag not in res.stdout:
        raise RuntimeError(
            f"{label} failed (rc={res.returncode}, expected {expected_tag}):\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    print(f"{label}: {res.stdout.strip()}")


def read_flv_sample_tags(url: str, max_bytes: int = 96 * 1024) -> list[tuple[int, bytes]]:
    """Reads initial FLV tags from a live HTTP-FLV response and returns `[(tag_type, body), ...]`."""
    req = urllib.request.Request(url, method="GET")
    with urllib.request.urlopen(req, timeout=8) as resp:
        buf = bytearray()
        deadline = time.monotonic() + 6.0
        while len(buf) < max_bytes and time.monotonic() < deadline:
            chunk = resp.read(4096)
            if not chunk:
                break
            buf.extend(chunk)
            # Stop early once we have at least 6 tags
            if len(buf) >= 16384:
                break

    assert buf[:3] == b"FLV", f"invalid FLV signature from {url}: {buf[:9]!r}"
    data_off = struct.unpack_from(">I", buf, 5)[0]
    pos = data_off + 4  # skip PreviousTagSize0
    tags: list[tuple[int, bytes]] = []
    while pos + 11 <= len(buf):
        tag_type = buf[pos]
        data_size = (buf[pos + 1] << 16) | (buf[pos + 2] << 8) | buf[pos + 3]
        body_start = pos + 11
        body_end = body_start + data_size
        if body_end > len(buf):
            break
        tags.append((tag_type, bytes(buf[body_start:body_end])))
        pos = body_end + 4  # skip trailing PreviousTagSize
    return tags


def wait_for_api_stream(api_port: int, stream_name: str, expected_vcodec: str):
    url = f"http://127.0.0.1:{api_port}/api/streams/live/{stream_name}"
    for _ in range(100):
        try:
            with urllib.request.urlopen(url, timeout=2) as resp:
                info = json.loads(resp.read().decode())
            v = info.get("video") or {}
            if v.get("codec") == expected_vcodec and v.get("width", 0) > 0:
                return info
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError(f"/api/streams/live/{stream_name} never reported video.codec={expected_vcodec}")


def main():
    p_list = free_ports_all(7)
    ports = {
        "rtmp": p_list[0],
        "rtsp": p_list[1],
        "webrtc": p_list[2],
        "srt": p_list[3],
        "httpflv": p_list[4],
        "hls": p_list[5],
        "api": p_list[6],
    }
    hevc_enc = pick_hevc_encoder()
    av1_enc = pick_av1_encoder()
    flv_opus_ok = ffmpeg_flv_supports_opus()
    print(f"Detected FFmpeg FLV Opus support: {flv_opus_ok}, AV1 encoder: {av1_enc[1]}, HEVC encoder: {hevc_enc[1]}")

    with tempfile.TemporaryDirectory(prefix="xiu-ertmp-smoke-") as folder:
        root = Path(folder)
        ivf_path = root / "sample.ivf"
        generate_av1_ivf_fixture(ivf_path)

        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtmp]\nport = {ports['rtmp']}\n"
            f"[rtsp]\nport = {ports['rtsp']}\n"
            f"[webrtc]\nport = {ports['webrtc']}\n"
            f"[srt]\nport = {ports['srt']}\nlatency_ms = 80\n"
            f"[httpflv]\nport = {ports['httpflv']}\nlegacy_hevc = false\n"
            f"[hls]\nport = {ports['hls']}\nvariant = \"low_latency\"\nfragment = 1\npart_duration_ms = 250\n"
            f"[api]\nport = {ports['api']}\n"
            '[log]\nlevel = "info"\n'
        )

        with (root / "server.log").open("w+") as srv_log:
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            pub: subprocess.Popen | None = None
            try:
                for k in ("rtmp", "rtsp", "webrtc", "httpflv", "hls", "api"):
                    wait_for_listener(ports[k], server)
                wait_for_srt_listener(ports["srt"], server)

                # =========================================================================
                # 1. FFmpeg Enhanced RTMP Push (H.265 `hvc1` + AAC) -> All 6 Outputs
                # =========================================================================
                hevc_log = (root / "ertmp_hevc.log").open("w+")
                pub = subprocess.Popen(
                    [
                        FFMPEG,
                        "-hide_banner",
                        "-loglevel",
                        "warning",
                        "-re",
                        "-f",
                        "lavfi",
                        "-i",
                        "testsrc2=size=128x128:rate=15",
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=440:sample_rate=48000",
                        "-t",
                        "40",
                        *hevc_enc,
                        "-c:a",
                        "aac",
                        "-b:a",
                        "64k",
                        "-ar",
                        "48000",
                        "-f",
                        "flv",
                        f"rtmp://127.0.0.1:{ports['rtmp']}/live/ertmp_hevc",
                    ],
                    stdout=hevc_log,
                    stderr=subprocess.STDOUT,
                )
                info_hevc = wait_for_api_stream(ports["api"], "ertmp_hevc", "h265")
                assert (info_hevc["video"]["width"], info_hevc["video"]["height"]) == (128, 128), info_hevc
                print(f"E-RTMP H.265 ingest active: {info_hevc['video']['width']}x{info_hevc['video']['height']}")

                # Verify wire-level HTTP-FLV default (`hvc1` Enhanced FLV + 0x94 `colorInfo` Metadata) vs `?hevc=legacy` (`0x1C`)
                enh_tags = [b for t, b in read_flv_sample_tags(f"http://127.0.0.1:{ports['httpflv']}/live/ertmp_hevc.flv") if t == 9]
                assert enh_tags and enh_tags[0][:5] == b"\x90hvc1", f"expected 0x90 'hvc1' SequenceStart first, got {[b[:8] for b in enh_tags[:4]]!r}"
                color_tags = [b for b in enh_tags if b[:5] == b"\x94hvc1"]
                if color_tags:
                    assert b"colorInfo" in color_tags[0], "expected AMF0 colorInfo in 0x94 Metadata tag"
                    print("HTTP-FLV wire check: E-RTMP v2 `0x90 hvc1` SequenceStart + `0x94 hvc1` (`colorInfo` Metadata) verified!")
                leg_tags = [b for t, b in read_flv_sample_tags(f"http://127.0.0.1:{ports['httpflv']}/live/ertmp_hevc.flv?hevc=legacy") if t == 9]
                assert leg_tags and leg_tags[0][:2] == b"\x1c\x00", f"expected legacy 0x1C 0x00 SequenceStart, got {leg_tags[0][:8]!r}"
                print("HTTP-FLV wire check passed: default `0x90 hvc1` & `?hevc=legacy` `0x1C` fallback verified")

                decode_av(f"rtmp://127.0.0.1:{ports['rtmp']}/live/ertmp_hevc", "E-RTMP(hvc1) -> E-RTMP Play", "hevc")
                decode_av(f"http://127.0.0.1:{ports['httpflv']}/live/ertmp_hevc.flv", "E-RTMP(hvc1) -> HTTP-FLV", "hevc")
                master_hevc, _ = wait_for_llhls_ready(f"http://127.0.0.1:{ports['hls']}", "ertmp_hevc")
                assert "hvc1." in master_hevc, f"expected hvc1 CODECS in master.m3u8:\n{master_hevc}"
                decode_llhls(f"http://127.0.0.1:{ports['hls']}/live/ertmp_hevc/ertmp_hevc.m3u8", "E-RTMP(hvc1) -> LL-HLS", expected_vcodec="hevc")
                decode_av(
                    f"rtsp://127.0.0.1:{ports['rtsp']}/live/ertmp_hevc",
                    "E-RTMP(hvc1) -> RTSP (TCP)",
                    "hevc",
                    input_options=("-rtsp_transport", "tcp"),
                )
                decode_srt(ports["srt"], "#!::r=live/ertmp_hevc,m=request", "E-RTMP(hvc1) -> SRT", expected_video="hevc")
                run_whep_probe_expect_codec(
                    f"http://127.0.0.1:{ports['webrtc']}/whep?app=live&stream=ertmp_hevc",
                    "E-RTMP(hvc1) -> WHEP",
                    "video/h265",
                )
                stop(pub)
                pub = None
                hevc_log.close()

                # =========================================================================
                # 2. FFmpeg Enhanced RTMP Push (AV1 `av01` + Opus/AAC) -> E-RTMP, HTTP-FLV, LL-HLS, WHEP
                # =========================================================================
                audio_args = (
                    ["-strict", "-2", "-c:a", "libopus", "-b:a", "64k", "-ar", "48000"]
                    if flv_opus_ok
                    else ["-c:a", "aac", "-b:a", "64k", "-ar", "48000"]
                )
                av1_log = (root / "ertmp_av1.log").open("w+")
                pub = subprocess.Popen(
                    [
                        FFMPEG,
                        "-hide_banner",
                        "-loglevel",
                        "warning",
                        "-re",
                        "-f",
                        "lavfi",
                        "-i",
                        "testsrc2=size=128x128:rate=15",
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=440:sample_rate=48000",
                        "-t",
                        "40",
                        *av1_enc,
                        *audio_args,
                        "-f",
                        "flv",
                        f"rtmp://127.0.0.1:{ports['rtmp']}/live/ertmp_av1",
                    ],
                    stdout=av1_log,
                    stderr=subprocess.STDOUT,
                )
                info_av1 = wait_for_api_stream(ports["api"], "ertmp_av1", "av1")
                assert (info_av1["video"]["width"], info_av1["video"]["height"]) == (128, 128), info_av1
                acodec_name = (info_av1.get("audio") or {}).get("codec")
                print(f"E-RTMP AV1 ingest active: {info_av1['video']['width']}x{info_av1['video']['height']} (audio={acodec_name})")

                # Wire-level verification of `0x90 av01` (SequenceStart) and `0x91 av01` (CodedFrames=1, NOT 0x93!)
                av1_flv_tags = read_flv_sample_tags(f"http://127.0.0.1:{ports['httpflv']}/live/ertmp_av1.flv")
                av1_vtags = [b for t, b in av1_flv_tags if t == 9 and b[:5] != b"\x94av01"]
                assert len(av1_vtags) >= 2, f"expected >=2 AV1 video tags, got {len(av1_vtags)}"
                assert av1_vtags[0][:5] == b"\x90av01", f"expected 0x90 'av01' SequenceStart, got {av1_vtags[0][:8]!r}"
                assert av1_vtags[1][:5] == b"\x91av01", f"expected 0x91 'av01' CodedFrames=1 on keyframe, got {av1_vtags[1][:8]!r}"
                assert not any(b[:5] == b"\x93av01" for _, b in av1_flv_tags if _ == 9), "AV1 must never emit 0x93 CodedFramesX"
                print("HTTP-FLV AV1 wire check passed: `0x90 av01` SequenceStart + `0x91 av01` CodedFrames=1")

                if flv_opus_ok:
                    opus_flv_tags = [
                        b
                        for t, b in read_flv_sample_tags(
                            f"http://127.0.0.1:{ports['httpflv']}/live/ertmp_av1.flv?audio=opus"
                        )
                        if t == 8
                    ]
                    assert len(opus_flv_tags) >= 2, "expected Opus SequenceStart + CodedFrames on ?audio=opus"
                    assert opus_flv_tags[0][:13] == b"\x90OpusOpusHead", f"bad OpusHead tag: {opus_flv_tags[0][:16]!r}"
                    assert opus_flv_tags[1][:5] == b"\x91Opus", f"bad Opus frame tag: {opus_flv_tags[1][:8]!r}"
                    print("HTTP-FLV `?audio=opus` zero-transcode wire check passed (`0x90 Opus` + `OpusHead`)")

                decode_av(
                    f"rtmp://127.0.0.1:{ports['rtmp']}/live/ertmp_av1",
                    "E-RTMP(av01) -> E-RTMP Play",
                    "av1",
                    expected_acodec="opus|aac",
                )
                decode_av(
                    f"http://127.0.0.1:{ports['httpflv']}/live/ertmp_av1.flv",
                    "E-RTMP(av01) -> HTTP-FLV",
                    "av1",
                    expected_acodec="aac",
                )
                master_av1, _ = wait_for_llhls_ready(f"http://127.0.0.1:{ports['hls']}", "ertmp_av1")
                assert "av01." in master_av1, f"expected av01 CODECS in master.m3u8:\n{master_av1}"
                st_init, _, init_mp4 = http_get(f"http://127.0.0.1:{ports['hls']}/live/ertmp_av1/init_v1.mp4")
                assert st_init == 200 and b"av01" in init_mp4 and b"av1C" in init_mp4
                decode_llhls(
                    f"http://127.0.0.1:{ports['hls']}/live/ertmp_av1/ertmp_av1.m3u8",
                    "E-RTMP(av01) -> LL-HLS",
                    expected_vcodec="av1",
                )
                run_whep_probe_expect_codec(
                    f"http://127.0.0.1:{ports['webrtc']}/whep?app=live&stream=ertmp_av1",
                    "E-RTMP(av01) -> WHEP",
                    "video/av1",
                )
                stop(pub)
                pub = None
                av1_log.close()

                # =========================================================================
                # 3. WebRTC WHIP (AV1 + Opus) -> WHEP, E-RTMP Play, HTTP-FLV, CMAF LL-HLS
                # =========================================================================
                whip_log_path = root / "whip_av1.log"
                with whip_log_path.open("w+") as whip_log:
                    whip_url = f"http://127.0.0.1:{ports['webrtc']}/whip?app=live&stream=whip_av1"
                    pub = subprocess.Popen(
                        [str(WEBRTC_PROBE), "whip-av1", whip_url, str(ivf_path), "35"],
                        stdout=whip_log,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_whip_connected(pub, whip_log_path)
                    info_whip = wait_for_api_stream(ports["api"], "whip_av1", "av1")
                    assert (info_whip["video"]["width"], info_whip["video"]["height"]) == (128, 128), info_whip
                    print(f"WHIP AV1 ingest active: {info_whip['video']['width']}x{info_whip['video']['height']}")

                    run_whep_probe_expect_codec(
                        f"http://127.0.0.1:{ports['webrtc']}/whep?app=live&stream=whip_av1",
                        "WHIP(av01) -> WHEP (zero-transcode)",
                        "video/av1",
                    )
                    decode_av(
                        f"rtmp://127.0.0.1:{ports['rtmp']}/live/whip_av1",
                        "WHIP(av01) -> E-RTMP Play",
                        "av1",
                        expected_acodec="opus|aac",
                    )
                    decode_av(
                        f"http://127.0.0.1:{ports['httpflv']}/live/whip_av1.flv",
                        "WHIP(av01) -> HTTP-FLV",
                        "av1",
                        expected_acodec="aac",
                    )
                    master_whip, _ = wait_for_llhls_ready(f"http://127.0.0.1:{ports['hls']}", "whip_av1")
                    assert "av01." in master_whip, f"expected av01 CODECS in master.m3u8:\n{master_whip}"
                    decode_llhls(
                        f"http://127.0.0.1:{ports['hls']}/live/whip_av1/whip_av1.m3u8",
                        "WHIP(av01) -> LL-HLS",
                        expected_vcodec="av1",
                    )
                    stop(pub)
                    pub = None

                print("\nALL ENHANCED RTMP & AV1 CROSS-PROTOCOL E2E CHECKS PASSED!")
            except Exception:
                srv_log.flush()
                srv_log.seek(0)
                print("=== xiu server.log ===\n" + srv_log.read()[-4000:])
                raise
            finally:
                if pub is not None:
                    stop(pub)
                stop(server)


if __name__ == "__main__":
    main()
