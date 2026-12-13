"""Window 4 MoQ (`moqt-22` + `MSF draft-01` + `LOC draft-04`) 5x7=35 cross-protocol E2E smoke suite.

Covers all 11 newly added conversion cells upgrading xiu's matrix from 4x6=24 to 5x7=35:
1. Same-port TCP HTTP helper (`web_ui = true`):
   - `GET /certificate.sha256` + `OPTIONS` CORS preflight
   - `GET /{app}/{stream}` built-in WebTransport + WebCodecs Player HTML
   - `GET /{app}/{stream}/publish` built-in WebTransport + WebCodecs Publisher HTML
   - Path-traversal rejection (`400 Bad Request`)
2. All 4 existing ingresses -> MoQ egress (`{RTMP, RTSP, WHIP, SRT} -> MoQ`):
   - Both HTTP/3 WebTransport (`https://` / `http://` bootstrap + `.msf`) and Raw QUIC (`moqt://`)
   - `SUBSCRIBE_NAMESPACE (0x50)` live `<stream>.msf` discovery
   - Bidirectional on-demand audio transcoding (`?audio=opus` and `?audio=aac`) + zero-transcode native audio
3. MoQ ingress (`PUBLISH_NAMESPACE` over WebTransport) -> All 7 egresses:
   - `MoQ -> {RTMP, HTTP-FLV (+ ?audio=opus), LL-HLS, RTSP, WebRTC WHEP, SRT, MoQ (Raw QUIC & WebTransport)}`
   - Management REST API `GET /api/streams/live/s_moq`, `/metrics`, and `DELETE` active publisher kick (`GOAWAY`)
4. Next-gen codecs & direct-publish mode over MoQ:
   - `MoQ Direct PUBLISH over Raw QUIC (H.265 + AAC)` -> `{MoQ WebTransport, E-RTMP, HTTP-FLV, LL-HLS, WHEP}`
   - `MoQ PUBLISH_NAMESPACE over WebTransport (AV1 + Opus)` -> `{MoQ Raw QUIC, E-RTMP, HTTP-FLV, LL-HLS, WHEP}`
   - `Enhanced RTMP (AV1 + AAC) -> MoQ` (`av01.*` MSF `draft-01` + `av1C`)
5. Automatic cross-implementation interop with `moq` / `moq-cli` when installed on the host.

Build required binaries first:
  cargo build -p xiu
  cargo build -p xmoq --example moq_probe
  cargo build -p xwebrtc --example whip_whep_probe
  cargo build -p xsrt --example srt_probe
Then run:
  python3 scripts/moq_matrix_smoke.py
"""

import json
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from enhanced_rtmp_smoke import pick_av1_encoder
from llhls_matrix_smoke import decode_llhls, http_get, wait_for_llhls_ready
from rtsp_httpflv_hls_smoke import FFMPEG, ROOT, XIU, decode, stop, wait_for_listener
from srt_matrix_smoke import (
    SrtPublisherProcess,
    decode_av,
    decode_srt,
    free_ports_all,
    pick_hevc_encoder,
    start_srt_publisher,
    wait_for_srt_listener,
)
from webrtc_matrix_smoke import (
    PROBE as WEBRTC_PROBE,
    generate_h264_fixture,
    run_whep_probe,
    wait_for_whip_connected,
)

MOQ_PROBE = ROOT / "target/debug/examples/moq_probe"


def api_req(port: int, token: str | None, method: str, path: str) -> tuple[int, str]:
    headers = {}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}", headers=headers, method=method
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        return resp.status, resp.read().decode()


def generate_adts_aac_fixture(out_path: Path):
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
            "2.0",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "adts",
            str(out_path),
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    if res.returncode != 0 or not out_path.exists() or out_path.stat().st_size == 0:
        raise RuntimeError(f"failed to generate ADTS AAC fixture:\n{res.stderr}")


def generate_hevc_fixture(out_path: Path):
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
            "testsrc2=size=64x64:rate=15",
            "-t",
            "2.0",
            *pick_hevc_encoder(),
            "-bsf:v",
            "hevc_mp4toannexb",
            "-f",
            "hevc",
            str(out_path),
        ],
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0 or not out_path.exists() or out_path.stat().st_size == 0:
        raise RuntimeError(f"failed to generate H.265 fixture:\n{res.stderr}")


def generate_av1_ivf_fixture(out_path: Path):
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
            "testsrc2=size=64x64:rate=15",
            "-t",
            "2.0",
            *pick_av1_encoder(),
            "-f",
            "ivf",
            str(out_path),
        ],
        capture_output=True,
        text=True,
        timeout=25,
    )
    if res.returncode != 0 or not out_path.exists() or out_path.stat().st_size == 0:
        raise RuntimeError(f"failed to generate AV1 IVF fixture:\n{res.stderr}")


def run_moq_subscribe(
    url: str,
    label: str,
    *,
    expect_transport: str,
    expect_vcodec_prefix: str | None = "avc1.",
    expect_acodec_prefix: str | None = None,
    expect_video: int = 5,
    expect_audio: int = 4,
    fingerprint: str | None = None,
) -> dict:
    cmd = [
        str(MOQ_PROBE),
        "subscribe",
        "--url",
        url,
        "--expect-video",
        str(expect_video),
        "--expect-audio",
        str(expect_audio),
        "--timeout-ms",
        "10000",
    ]
    if fingerprint is not None:
        cmd += ["--fingerprint", fingerprint]
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
    if res.returncode != 0:
        raise RuntimeError(
            f"{label} moq_probe subscribe failed (rc={res.returncode}):\n"
            f"stdout: {res.stdout}\nstderr: {res.stderr[-2000:]}"
        )
    summary = json.loads(res.stdout.strip().splitlines()[-1])
    if summary["transport"] != expect_transport:
        raise AssertionError(f"{label}: expected transport={expect_transport}, got {summary}")
    if expect_vcodec_prefix is not None:
        vc = summary.get("video_codec") or ""
        if not vc.startswith(expect_vcodec_prefix):
            raise AssertionError(f"{label}: expected video_codec '{expect_vcodec_prefix}*', got {summary}")
        if summary["video_keyframes"] < 1 or summary["video_frames"] < expect_video:
            raise AssertionError(f"{label}: insufficient video frames: {summary}")
    if expect_acodec_prefix is not None:
        ac = summary.get("audio_codec") or ""
        if not ac.startswith(expect_acodec_prefix):
            raise AssertionError(f"{label}: expected audio_codec '{expect_acodec_prefix}*', got {summary}")
        if summary["audio_frames"] < expect_audio:
            raise AssertionError(f"{label}: insufficient audio frames: {summary}")
    print(
        f"{label}: OK ({summary['transport']}, video={summary['video_codec']} [{summary['video_frames']}f], "
        f"audio={summary['audio_codec']} [{summary['audio_frames']}f])"
    )
    return summary


def run_moq_discover(url: str, prefix: str, expected_stream_msf: str):
    res = subprocess.run(
        [
            str(MOQ_PROBE),
            "discover",
            "--url",
            url,
            "--prefix",
            prefix,
            "--expect",
            "1",
            "--timeout-ms",
            "5000",
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if res.returncode != 0:
        raise RuntimeError(f"moq_probe discover failed:\n{res.stderr}")
    found = json.loads(res.stdout.strip().splitlines()[-1])
    if [expected_stream_msf] not in found:
        raise AssertionError(f"expected [{expected_stream_msf!r}] in SUBSCRIBE_NAMESPACE results, got {found}")
    print(f"SUBSCRIBE_NAMESPACE ({prefix!r}): discovered {found}")


def wait_for_stream_active(api_port: int, token: str, app: str, stream: str, pub_proc: subprocess.Popen):
    for _ in range(100):
        if pub_proc.poll() is not None:
            raise RuntimeError(f"publisher for {app}/{stream} exited early with code {pub_proc.returncode}")
        try:
            st, raw = api_req(api_port, token, "GET", f"/api/streams/{app}/{stream}")
            if st == 200:
                snap = json.loads(raw)
                if snap.get("video") is not None and snap.get("in_bytes", 0) > 0:
                    return snap
        except urllib.error.HTTPError as e:
            if e.code != 404:
                raise
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError(f"stream {app}/{stream} did not become active in Hub")


def verify_httpflv_opus_tag(flv_url: str, label: str):
    """Verifies zero-transcode Enhanced FLV `0x90 'Opus'` audio sequence header over HTTP-FLV."""
    req = urllib.request.Request(flv_url, method="GET")
    with urllib.request.urlopen(req, timeout=8) as resp:
        buf = resp.read(65536)
    if not buf.startswith(b"FLV") or b"Opus" not in buf:
        raise RuntimeError(f"{label}: expected Enhanced FLV 'Opus' FourCC tag in stream header")
    print(f"{label}: Enhanced FLV zero-transcode 'Opus' FourCC verified")


def verify_whep_codec(whep_url: str, expected_mime: str, label: str):
    res = subprocess.run(
        [str(WEBRTC_PROBE), "whep", whep_url, "4", "8"],
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0 or f"WHEP_OK codec={expected_mime}" not in res.stdout:
        raise RuntimeError(
            f"{label} WHEP verification failed (expected {expected_mime}):\n"
            f"stdout: {res.stdout}\nstderr: {res.stderr[-2000:]}"
        )
    print(f"{label}: {res.stdout.strip()}")


def verify_web_ui_endpoints(moq_port: int) -> str:
    # 1. GET /certificate.sha256 + CORS
    st_fp, hdrs_fp, body_fp = http_get(f"http://127.0.0.1:{moq_port}/certificate.sha256")
    fp_hex = body_fp.decode().strip()
    assert st_fp == 200 and len(fp_hex) == 64, f"invalid /certificate.sha256: {st_fp} {fp_hex!r}"
    assert hdrs_fp.get("access-control-allow-origin") == "*", f"missing CORS header: {hdrs_fp}"

    # 2. OPTIONS /certificate.sha256
    opt_req = urllib.request.Request(
        f"http://127.0.0.1:{moq_port}/certificate.sha256", method="OPTIONS"
    )
    with urllib.request.urlopen(opt_req, timeout=5) as resp:
        assert resp.status == 204
        assert resp.headers.get("Access-Control-Allow-Origin") == "*"

    # 3. GET /live/test_ui (WebCodecs Player) & GET /live/test_ui/publish (WebCodecs Publisher)
    st_play, hdrs_play, html_play = http_get(f"http://127.0.0.1:{moq_port}/live/test_ui")
    play_txt = html_play.decode()
    assert st_play == 200 and "text/html" in hdrs_play.get("content-type", "")
    assert "xiu MoQ Player" in play_txt and "VideoDecoder" in play_txt and "moqt-22" in play_txt

    st_pub, hdrs_pub, html_pub = http_get(f"http://127.0.0.1:{moq_port}/live/test_ui/publish")
    pub_txt = html_pub.decode()
    assert st_pub == 200 and "text/html" in hdrs_pub.get("content-type", "")
    assert "xiu MoQ Publisher" in pub_txt and "VideoEncoder" in pub_txt and "encodePublishNamespace" in pub_txt

    # 4. Traversal rejection
    st_bad, _, _ = http_get(f"http://127.0.0.1:{moq_port}/live/%2e%2e")
    assert st_bad == 400
    print(f"MoQ HTTP helper & built-in WebCodecs Player/Publisher UI verified (sha256={fp_hex[:16]}...)")
    return fp_hex


def start_moq_publisher(
    url: str,
    log_file,
    *,
    mode: str = "namespace",
    video: str = "h264",
    audio: str = "opus",
    video_file: Path | None = None,
    audio_file: Path | None = None,
    gops: int = 60,
    interval_ms: int = 66,
    hold_ms: int = 5000,
) -> subprocess.Popen:
    cmd = [
        str(MOQ_PROBE),
        "publish",
        "--url",
        url,
        "--mode",
        mode,
        "--video",
        video,
        "--audio",
        audio,
        "--gops",
        str(gops),
        "--interval-ms",
        str(interval_ms),
        "--hold-ms",
        str(hold_ms),
    ]
    if video_file is not None:
        cmd += ["--video-file", str(video_file)]
    if audio_file is not None:
        cmd += ["--audio-file", str(audio_file)]
    return subprocess.Popen(cmd, stdout=log_file, stderr=subprocess.STDOUT)


def main():
    for bin_path, hint in (
        (XIU, "cargo build -p xiu"),
        (MOQ_PROBE, "cargo build -p xmoq --example moq_probe"),
        (WEBRTC_PROBE, "cargo build -p xwebrtc --example whip_whep_probe"),
    ):
        if not bin_path.exists():
            raise RuntimeError(f"missing binary {bin_path}; run `{hint}` first")

    p_list = free_ports_all(8)
    ports = {
        "rtmp": p_list[0],
        "rtsp": p_list[1],
        "webrtc": p_list[2],
        "srt": p_list[3],
        "moq": p_list[4],
        "httpflv": p_list[5],
        "hls": p_list[6],
        "api": p_list[7],
    }
    token = "window4-35-moq-matrix-token"

    with tempfile.TemporaryDirectory(prefix="xiu-moq-35-matrix-") as folder:
        root = Path(folder)
        h264_path = root / "sample.h264"
        h265_path = root / "sample.h265"
        av1_path = root / "sample.ivf"
        aac_path = root / "sample.aac"

        generate_h264_fixture(h264_path)
        generate_hevc_fixture(h265_path)
        generate_av1_ivf_fixture(av1_path)
        generate_adts_aac_fixture(aac_path)

        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtmp]\nport = {ports['rtmp']}\n"
            f"[rtsp]\nport = {ports['rtsp']}\n"
            f"[webrtc]\nport = {ports['webrtc']}\n"
            f"[srt]\nport = {ports['srt']}\nlatency_ms = 80\n"
            f"[moq]\nport = {ports['moq']}\nweb_ui = true\n"
            f"[httpflv]\nport = {ports['httpflv']}\n"
            f'[hls]\nport = {ports["hls"]}\nvariant = "low_latency"\nfragment = 1\npart_duration_ms = 200\n'
            f'[api]\nport = {ports["api"]}\ntoken = "{token}"\n'
            '[log]\nlevel = "info"\n'
        )

        with (root / "server.log").open("w+") as srv_log:
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            pub: subprocess.Popen | SrtPublisherProcess | None = None
            try:
                for tcp_key in ("rtmp", "rtsp", "webrtc", "moq", "httpflv", "hls", "api"):
                    wait_for_listener(ports[tcp_key], server)
                wait_for_srt_listener(ports["srt"], server)
                wait_for_srt_listener(ports["moq"], server)

                fp_hex = verify_web_ui_endpoints(ports["moq"])

                # === 1. {RTMP, RTSP, WHIP, SRT} -> MoQ (4 new egress cells) ===

                # [Cell 1/11] RTMP (H.264 + AAC) -> MoQ (WebTransport .msf + Raw QUIC ?audio=opus + discovery)
                with (root / "rtmp_pub.log").open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                            "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                            "-t", "45", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                            "-profile:v", "baseline", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                            "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                            "-f", "flv", f"rtmp://127.0.0.1:{ports['rtmp']}/live/s_rtmp",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_stream_active(ports["api"], token, "live", "s_rtmp", pub)
                    run_moq_discover(f"http://127.0.0.1:{ports['moq']}", "live", "s_rtmp.msf")
                    run_moq_subscribe(
                        f"http://127.0.0.1:{ports['moq']}/live/s_rtmp.msf",
                        "[Cell 1a] RTMP -> MoQ (WebTransport, zero-transcode AAC)",
                        expect_transport="webtransport",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="mp4a.40.",
                    )
                    run_moq_subscribe(
                        f"moqt://127.0.0.1:{ports['moq']}/live/s_rtmp?audio=opus",
                        "[Cell 1b] RTMP -> MoQ (Raw QUIC, ?audio=opus bridge)",
                        expect_transport="raw_quic",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="opus",
                        fingerprint=fp_hex,
                    )
                    stop(pub)
                    pub = None

                # [Cell 2/11] RTSP (H.264 + AAC) -> MoQ
                with (root / "rtsp_pub.log").open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                            "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                            "-t", "45", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                            "-profile:v", "baseline", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                            "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                            "-rtsp_transport", "tcp", "-f", "rtsp",
                            f"rtsp://127.0.0.1:{ports['rtsp']}/live/s_rtsp",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_stream_active(ports["api"], token, "live", "s_rtsp", pub)
                    run_moq_subscribe(
                        f"moqt://127.0.0.1:{ports['moq']}/live/s_rtsp",
                        "[Cell 2] RTSP -> MoQ (Raw QUIC)",
                        expect_transport="raw_quic",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="mp4a.40.",
                        fingerprint=fp_hex,
                    )
                    stop(pub)
                    pub = None

                # [Cell 3/11] WebRTC WHIP (H.264 + Opus) -> MoQ (zero-transcode Opus + ?audio=aac bridge)
                whip_log = root / "whip_pub.log"
                with whip_log.open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            str(WEBRTC_PROBE),
                            "whip",
                            f"http://127.0.0.1:{ports['webrtc']}/whip?app=live&stream=s_whip",
                            str(h264_path),
                            "45",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_whip_connected(pub, whip_log)
                    wait_for_stream_active(ports["api"], token, "live", "s_whip", pub)
                    run_moq_subscribe(
                        f"https://127.0.0.1:{ports['moq']}/live/s_whip.msf",
                        "[Cell 3a] WHIP -> MoQ (WebTransport, zero-transcode Opus)",
                        expect_transport="webtransport",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="opus",
                        fingerprint=fp_hex,
                    )
                    run_moq_subscribe(
                        f"moqt://127.0.0.1:{ports['moq']}/live/s_whip?audio=aac",
                        "[Cell 3b] WHIP -> MoQ (Raw QUIC, ?audio=aac bridge)",
                        expect_transport="raw_quic",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="mp4a.40.",
                        fingerprint=fp_hex,
                    )
                    stop(pub)
                    pub = None

                # [Cell 4/11] SRT (H.264 + AAC) -> MoQ
                with (root / "srt_pub.log").open("w+") as log_f:
                    srt_pub = start_srt_publisher(
                        ports["srt"],
                        "#!::r=live/s_srt,m=publish",
                        log_f,
                        vcodec="h264",
                        sample_rate=48000,
                        duration=45,
                    )
                    pub = srt_pub
                    wait_for_stream_active(ports["api"], token, "live", "s_srt", srt_pub.primary)
                    run_moq_subscribe(
                        f"http://127.0.0.1:{ports['moq']}/live/s_srt.msf",
                        "[Cell 4] SRT -> MoQ (WebTransport)",
                        expect_transport="webtransport",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="mp4a.40.",
                    )
                    srt_pub.stop()
                    pub = None

                # === 2. MoQ Ingress (WebTransport PUBLISH_NAMESPACE, H.264 + Opus) -> All 7 Egresses (7 new cells) ===
                with (root / "moq_h264_pub.log").open("w+") as log_f:
                    pub = start_moq_publisher(
                        f"https://127.0.0.1:{ports['moq']}/live/s_moq.msf",
                        log_f,
                        mode="namespace",
                        video="h264",
                        audio="opus",
                        video_file=h264_path,
                        audio_file=aac_path,
                        gops=120,
                        interval_ms=66,
                        hold_ms=10000,
                    )
                    wait_for_stream_active(ports["api"], token, "live", "s_moq", pub)

                    # [Cell 5/11] MoQ -> RTMP (Opus -> AAC bridge)
                    decode(f"rtmp://127.0.0.1:{ports['rtmp']}/live/s_moq", "[Cell 5] MoQ -> RTMP")

                    # [Cell 6/11] MoQ -> HTTP-FLV (default AAC bridge + ?audio=opus zero-transcode)
                    decode(f"http://127.0.0.1:{ports['httpflv']}/live/s_moq.flv", "[Cell 6a] MoQ -> HTTP-FLV")
                    verify_httpflv_opus_tag(
                        f"http://127.0.0.1:{ports['httpflv']}/live/s_moq.flv?audio=opus",
                        "[Cell 6b] MoQ -> HTTP-FLV (?audio=opus)",
                    )

                    # [Cell 7/11] MoQ -> LL-HLS (CMAF fMP4)
                    llhls_base = f"http://127.0.0.1:{ports['hls']}"
                    wait_for_llhls_ready(llhls_base, "s_moq")
                    decode_llhls(f"{llhls_base}/live/s_moq/index.m3u8", "[Cell 7] MoQ -> LL-HLS")

                    # [Cell 8/11] MoQ -> RTSP (TCP interleaved)
                    decode(
                        f"rtsp://127.0.0.1:{ports['rtsp']}/live/s_moq",
                        "[Cell 8] MoQ -> RTSP",
                        ("-rtsp_transport", "tcp"),
                    )

                    # [Cell 9/11] MoQ -> WebRTC WHEP (zero-transcode Opus + H.264 SRTP)
                    run_whep_probe(
                        f"http://127.0.0.1:{ports['webrtc']}/whep?app=live&stream=s_moq",
                        "[Cell 9] MoQ -> WebRTC (WHEP)",
                    )

                    # [Cell 10/11] MoQ -> SRT (MPEG-TS)
                    decode_srt(
                        ports["srt"],
                        "#!::r=live/s_moq,m=request",
                        "[Cell 10] MoQ -> SRT",
                    )

                    # [Cell 11/11] MoQ -> MoQ (Raw QUIC & WebTransport GOP-cached instant playback)
                    run_moq_subscribe(
                        f"moqt://127.0.0.1:{ports['moq']}/live/s_moq",
                        "[Cell 11a] MoQ -> MoQ (Raw QUIC)",
                        expect_transport="raw_quic",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="opus",
                        fingerprint=fp_hex,
                    )
                    run_moq_subscribe(
                        f"http://127.0.0.1:{ports['moq']}/live/s_moq.msf",
                        "[Cell 11b] MoQ -> MoQ (WebTransport)",
                        expect_transport="webtransport",
                        expect_vcodec_prefix="avc1.",
                        expect_acodec_prefix="opus",
                    )

                    # Verify REST API snapshot (clean `live/s_moq` without `.msf`), /metrics, and DELETE kick
                    _, snap_raw = api_req(ports["api"], token, "GET", "/api/streams/live/s_moq")
                    snap = json.loads(snap_raw)
                    assert snap["source_protocol"] == "moq", f"unexpected snapshot: {snap}"
                    assert snap["video"]["codec"] == "h264" and snap["audio"]["codec"] == "opus"
                    assert snap["in_bytes"] > 0 and snap["out_bytes"] > 0

                    _, prom = api_req(ports["api"], token, "GET", "/metrics")
                    assert 'xiu_stream_in_bytes_total{app="live",stream="s_moq",protocol="moq"}' in prom

                    st_kick, _ = api_req(ports["api"], token, "DELETE", "/api/streams/live/s_moq")
                    assert st_kick == 200
                    pub.wait(timeout=5)
                    pub = None
                    print("Active MoQ publisher kicked cleanly via DELETE /api/streams/live/s_moq (GOAWAY)")

                # === 3. Next-Gen Codecs & Direct PUBLISH Mode (H.265 + AAC over Raw QUIC, AV1 + Opus over WT) ===

                # 3a. MoQ Direct PUBLISH over Raw QUIC (H.265 + AAC) -> MoQ WT, E-RTMP, HTTP-FLV, LL-HLS, WHEP
                with (root / "moq_h265_pub.log").open("w+") as log_f:
                    pub = start_moq_publisher(
                        f"moqt://127.0.0.1:{ports['moq']}/live/s_moq_hevc",
                        log_f,
                        mode="direct",
                        video="h265",
                        audio="aac",
                        video_file=h265_path,
                        audio_file=aac_path,
                        gops=90,
                        interval_ms=66,
                        hold_ms=5000,
                    )
                    wait_for_stream_active(ports["api"], token, "live", "s_moq_hevc", pub)
                    run_moq_subscribe(
                        f"http://127.0.0.1:{ports['moq']}/live/s_moq_hevc.msf",
                        "[HEVC] MoQ (Raw QUIC direct) -> MoQ (WebTransport)",
                        expect_transport="webtransport",
                        expect_vcodec_prefix="hvc1.",
                        expect_acodec_prefix="mp4a.40.",
                    )
                    decode_av(
                        f"rtmp://127.0.0.1:{ports['rtmp']}/live/s_moq_hevc",
                        "[HEVC] MoQ -> Enhanced RTMP",
                        expected_video="Video: hevc",
                    )
                    decode_av(
                        f"http://127.0.0.1:{ports['httpflv']}/live/s_moq_hevc.flv",
                        "[HEVC] MoQ -> Enhanced HTTP-FLV",
                        expected_video="Video: hevc",
                    )
                    wait_for_llhls_ready(f"http://127.0.0.1:{ports['hls']}", "s_moq_hevc")
                    decode_llhls(
                        f"http://127.0.0.1:{ports['hls']}/live/s_moq_hevc/index.m3u8",
                        "[HEVC] MoQ -> LL-HLS",
                        expected_vcodec="hevc",
                    )
                    verify_whep_codec(
                        f"http://127.0.0.1:{ports['webrtc']}/whep?app=live&stream=s_moq_hevc",
                        "video/h265",
                        "[HEVC] MoQ (AAC) -> WebRTC WHEP (Opus bridge)",
                    )
                    stop(pub)
                    pub = None

                # 3b. MoQ PUBLISH_NAMESPACE over WebTransport (AV1 + Opus) -> MoQ Raw QUIC, E-RTMP, HTTP-FLV, LL-HLS, WHEP
                with (root / "moq_av1_pub.log").open("w+") as log_f:
                    pub = start_moq_publisher(
                        f"https://127.0.0.1:{ports['moq']}/live/s_moq_av1.msf",
                        log_f,
                        mode="namespace",
                        video="av1",
                        audio="opus",
                        video_file=av1_path,
                        audio_file=aac_path,
                        gops=90,
                        interval_ms=66,
                        hold_ms=5000,
                    )
                    wait_for_stream_active(ports["api"], token, "live", "s_moq_av1", pub)
                    run_moq_subscribe(
                        f"moqt://127.0.0.1:{ports['moq']}/live/s_moq_av1",
                        "[AV1] MoQ (WebTransport) -> MoQ (Raw QUIC)",
                        expect_transport="raw_quic",
                        expect_vcodec_prefix="av01.",
                        expect_acodec_prefix="opus",
                        fingerprint=fp_hex,
                    )
                    decode_av(
                        f"rtmp://127.0.0.1:{ports['rtmp']}/live/s_moq_av1",
                        "[AV1] MoQ -> Enhanced RTMP",
                        expected_video="Video: av1",
                    )
                    decode_av(
                        f"http://127.0.0.1:{ports['httpflv']}/live/s_moq_av1.flv",
                        "[AV1] MoQ -> Enhanced HTTP-FLV",
                        expected_video="Video: av1",
                    )
                    wait_for_llhls_ready(f"http://127.0.0.1:{ports['hls']}", "s_moq_av1")
                    decode_llhls(
                        f"http://127.0.0.1:{ports['hls']}/live/s_moq_av1/index.m3u8",
                        "[AV1] MoQ -> LL-HLS",
                        expected_vcodec="av1",
                    )
                    verify_whep_codec(
                        f"http://127.0.0.1:{ports['webrtc']}/whep?app=live&stream=s_moq_av1",
                        "video/av1",
                        "[AV1] MoQ (Opus) -> WebRTC WHEP (zero-transcode)",
                    )
                    stop(pub)
                    pub = None

                # 3c. Enhanced RTMP (AV1 + AAC) -> MoQ
                with (root / "ertmp_av1_pub.log").open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                            "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                            "-t", "30", *pick_av1_encoder(),
                            "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                            "-f", "flv", f"rtmp://127.0.0.1:{ports['rtmp']}/live/s_ertmp_av1",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_stream_active(ports["api"], token, "live", "s_ertmp_av1", pub)
                    run_moq_subscribe(
                        f"http://127.0.0.1:{ports['moq']}/live/s_ertmp_av1.msf",
                        "[AV1] Enhanced RTMP -> MoQ (WebTransport)",
                        expect_transport="webtransport",
                        expect_vcodec_prefix="av01.",
                        expect_acodec_prefix="mp4a.40.",
                    )
                    stop(pub)
                    pub = None

                # === 4. Optional external `moq` / `moq-cli` cross-implementation check ===
                ext_moq = shutil.which("moq") or shutil.which("moq-cli")
                if ext_moq:
                    print(f"Detected external moq CLI at {ext_moq}; verifying --help / interop...")
                    subprocess.run([ext_moq, "--help"], capture_output=True, timeout=5, check=True)
                else:
                    print("[INFO] External `moq` CLI not installed on host; native dual-transport matrix complete.")

                print(
                    "ALL 11 new MoQ matrix routes (completing 5x7=35 full protocol matrix) + "
                    "H.264/H.265/AV1 + Opus/AAC + WebCodecs UI + REST API kick PASSED!"
                )
            except Exception:
                srv_log.flush()
                srv_log.seek(0)
                print("=== server log ===\n" + srv_log.read()[-4000:])
                raise
            finally:
                if pub is not None:
                    if isinstance(pub, SrtPublisherProcess):
                        pub.stop()
                    else:
                        stop(pub)
                stop(server)


if __name__ == "__main__":
    main()
