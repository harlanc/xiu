"""Window 4 final acceptance test: 4x6=24 full protocol matrix + v2 API, /metrics, kick & fail-fast.

Build required binaries first:
  cargo build -p xiu
  cargo build -p xwebrtc --example whip_whep_probe
  cargo build -p xsrt --example srt_probe
Then run:
  python3 scripts/full_matrix_e2e.py
"""

import json
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import (
    FFMPEG,
    XIU,
    decode,
    stop,
    wait_for_listener,
    wait_for_playlist,
)
from srt_matrix_smoke import (
    SrtPublisherProcess,
    decode_srt,
    free_ports_all,
    start_srt_publisher,
    wait_for_srt_listener,
)
from webrtc_matrix_smoke import (
    PROBE,
    generate_h264_fixture,
    run_whep_probe,
    wait_for_whip_connected,
)


def api_req(port: int, token: str | None, method: str, path: str):
    headers = {}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}", headers=headers, method=method
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        return resp.status, resp.read().decode()


def verify_all_six_outputs(ports: dict, stream_name: str, src_label: str):
    rtmp_p, rtsp_p, rtc_p, srt_p, flv_p, hls_p = (
        ports["rtmp"],
        ports["rtsp"],
        ports["webrtc"],
        ports["srt"],
        ports["httpflv"],
        ports["hls"],
    )
    decode(f"rtmp://127.0.0.1:{rtmp_p}/live/{stream_name}", f"{src_label} -> RTMP")
    decode(f"http://127.0.0.1:{flv_p}/live/{stream_name}.flv", f"{src_label} -> HTTP-FLV")
    hls_url = f"http://127.0.0.1:{hls_p}/live/{stream_name}/{stream_name}.m3u8"
    wait_for_playlist(hls_url)
    decode(hls_url, f"{src_label} -> HLS")
    decode(
        f"rtsp://127.0.0.1:{rtsp_p}/live/{stream_name}",
        f"{src_label} -> RTSP",
        ("-rtsp_transport", "tcp"),
    )
    run_whep_probe(
        f"http://127.0.0.1:{rtc_p}/whep?app=live&stream={stream_name}",
        f"{src_label} -> WHEP",
    )
    decode_srt(
        srt_p,
        f"#!::r=live/{stream_name},m=request",
        f"{src_label} -> SRT",
    )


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
    token = "window4-24-matrix-token"

    with tempfile.TemporaryDirectory(prefix="xiu-24-matrix-") as folder:
        root = Path(folder)
        h264_path = root / "sample.h264"
        generate_h264_fixture(h264_path)

        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtmp]\nport = {ports['rtmp']}\n"
            f"[rtsp]\nport = {ports['rtsp']}\n"
            f"[webrtc]\nport = {ports['webrtc']}\n"
            f"[srt]\nport = {ports['srt']}\nlatency_ms = 80\n"
            f"[httpflv]\nport = {ports['httpflv']}\n"
            f"[hls]\nport = {ports['hls']}\nfragment = 1\n"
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
                for tcp_key in ("rtmp", "rtsp", "webrtc", "httpflv", "hls", "api"):
                    wait_for_listener(ports[tcp_key], server)
                wait_for_srt_listener(ports["srt"], server)

                # Fail-fast verification: second xiu on same config must exit non-zero immediately
                dup = subprocess.run(
                    [str(XIU), "-c", str(cfg)],
                    cwd=root,
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                if dup.returncode == 0:
                    raise RuntimeError("expected fail-fast non-zero exit on duplicate port bind")
                print("Fail-fast TCP/UDP port pre-binding verified (duplicate server exited immediately)")

                # Auth verification: missing token must return 401
                try:
                    api_req(ports["api"], None, "GET", "/api/streams")
                    raise RuntimeError("expected 401 without bearer token")
                except urllib.error.HTTPError as err:
                    assert err.code == 401

                # === Ingress 1/4: RTMP -> {RTMP, HTTP-FLV, HLS, RTSP, WHEP, SRT} (6 routes) ===
                with (root / "rtmp_pub.log").open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                            "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                            "-t", "60", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                            "-profile:v", "baseline", "-preset", "ultrafast",
                            "-tune", "zerolatency", "-g", "15",
                            "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                            "-f", "flv", f"rtmp://127.0.0.1:{ports['rtmp']}/live/s_rtmp",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    time.sleep(1.5)
                    verify_all_six_outputs(ports, "s_rtmp", "[1..6] RTMP")

                    # Check /api/streams/live/s_rtmp & /metrics while active
                    _, snap_raw = api_req(ports["api"], token, "GET", "/api/streams/live/s_rtmp")
                    snap = json.loads(snap_raw)
                    assert snap["in_bytes"] > 0 and snap["out_bytes"] > 0
                    assert snap["video"]["codec"] == "h264"
                    _, prom = api_req(ports["api"], token, "GET", "/metrics")
                    assert 'xiu_stream_out_bytes_total{app="live",stream="s_rtmp",protocol="rtmp"}' in prom

                    # Active Kick test via DELETE /api/streams/live/s_rtmp
                    st, _ = api_req(ports["api"], token, "DELETE", "/api/streams/live/s_rtmp")
                    assert st == 200
                    pub.wait(timeout=5)
                    pub = None
                    print("Active stream kick via DELETE /api/streams/live/s_rtmp terminated publisher cleanly")

                # === Ingress 2/4: RTSP -> {RTMP, HTTP-FLV, HLS, RTSP, WHEP, SRT} (6 routes) ===
                with (root / "rtsp_pub.log").open("w+") as log_f:
                    pub = subprocess.Popen(
                        [
                            FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                            "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                            "-t", "60", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                            "-profile:v", "baseline", "-preset", "ultrafast",
                            "-tune", "zerolatency", "-g", "15",
                            "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                            "-rtsp_transport", "tcp", "-f", "rtsp",
                            f"rtsp://127.0.0.1:{ports['rtsp']}/live/s_rtsp",
                        ],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    time.sleep(1.5)
                    verify_all_six_outputs(ports, "s_rtsp", "[7..12] RTSP")
                    stop(pub)
                    pub = None

                # === Ingress 3/4: WHIP -> {RTMP, HTTP-FLV, HLS, RTSP, WHEP, SRT} (6 routes) ===
                whip_log_path = root / "whip_pub.log"
                with whip_log_path.open("w+") as log_f:
                    whip_url = f"http://127.0.0.1:{ports['webrtc']}/whip?app=live&stream=s_whip"
                    pub = subprocess.Popen(
                        [str(PROBE), "whip", whip_url, str(h264_path), "60"],
                        stdout=log_f,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_whip_connected(pub, whip_log_path)
                    time.sleep(0.5)
                    verify_all_six_outputs(ports, "s_whip", "[13..18] WHIP")
                    stop(pub)
                    pub = None

                # === Ingress 4/4: SRT -> {RTMP, HTTP-FLV, HLS, RTSP, WHEP, SRT} (6 routes) ===
                with (root / "srt_pub.log").open("w+") as log_f:
                    srt_pub = start_srt_publisher(
                        ports["srt"],
                        "#!::r=live/s_srt,m=publish",
                        log_f,
                        vcodec="h264",
                        sample_rate=48000,
                        duration=60,
                    )
                    pub = srt_pub
                    time.sleep(1.5)
                    if srt_pub.poll() is not None:
                        raise RuntimeError(f"SRT publisher exited early ({srt_pub.returncode})")
                    verify_all_six_outputs(ports, "s_srt", "[19..24] SRT")

                    # Check /api/streams/live/s_srt & /metrics + active SRT Kick
                    _, snap_raw = api_req(ports["api"], token, "GET", "/api/streams/live/s_srt")
                    snap = json.loads(snap_raw)
                    assert snap["source_protocol"] == "srt"
                    assert snap["in_bytes"] > 0 and snap["out_bytes"] > 0
                    _, prom = api_req(ports["api"], token, "GET", "/metrics")
                    assert 'xiu_stream_out_bytes_total{app="live",stream="s_srt",protocol="srt"}' in prom

                    st, _ = api_req(ports["api"], token, "DELETE", "/api/streams/live/s_srt")
                    assert st == 200
                    srt_pub.wait(timeout=5)
                    pub = None
                    print("Active stream kick via DELETE /api/streams/live/s_srt terminated SRT publisher cleanly")

                print("ALL 4x6=24 protocol conversion routes + v2 API + /metrics + kick + fail-fast PASSED!")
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


if __name__ == "__main__":
    main()
