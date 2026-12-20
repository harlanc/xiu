"""WebRTC single-UDP-port & cross-protocol matrix E2E smoke test.

Covers all WebRTC conversion routes and single-UDP-port multi-stream concurrency
against the real `xiu` server binary + `whip_whep_probe` + FFmpeg:
1. WHIP -> WHEP (zero-transcode SRTP passthrough on single UDP port)
2. WHIP -> RTMP (on-demand Opus -> AAC bridge)
3. WHIP -> HTTP-FLV (on-demand Opus -> AAC bridge)
4. WHIP -> HLS (on-demand Opus -> AAC bridge + lazy segmenting)
5. WHIP -> RTSP over TCP & UDP (on-demand Opus -> AAC bridge)
6. RTMP (FFmpeg H.264 + AAC) -> WHEP (on-demand AAC -> Opus bridge)
7. RTSP (FFmpeg H.264 + AAC) -> WHEP (on-demand AAC -> Opus bridge)
8. Single WebRTC UDP port multiplexing: 2 concurrent WHIP streams x 2 concurrent WHEP players (6 concurrent sessions on 1 UDP port) + /api/streams verification
"""

from concurrent.futures import ThreadPoolExecutor
import json
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import (
    FFMPEG,
    ROOT,
    XIU,
    decode,
    stop,
    wait_for_listener,
    wait_for_playlist,
)

PROBE = ROOT / "target/debug/examples/whip_whep_probe"


def free_ports_tcp_udp(count: int) -> list[int]:
    """Allocates `count` distinct ports verified free on both TCP and UDP."""
    ports: set[int] = set()
    while len(ports) < count:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as tcp_sock:
            tcp_sock.bind(("0.0.0.0", 0))
            port = tcp_sock.getsockname()[1]
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp_sock:
                udp_sock.bind(("0.0.0.0", port))
        except OSError:
            continue
        ports.add(port)
    return sorted(ports)


def wait_for_udp_listener(port: int, process: subprocess.Popen):
    """Waits until `xiu` has bound the shared WebRTC UDP socket on `port`."""
    for _ in range(80):
        if process.poll() is not None:
            raise RuntimeError(f"Xiu exited early with {process.returncode}")
        for host in ("0.0.0.0", "127.0.0.1"):
            try:
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
                    sock.bind((host, port))
            except OSError:
                return
        time.sleep(0.1)
    raise RuntimeError(f"WebRTC UDP listener on port {port} did not bind")


def generate_h264_fixture(dst: Path):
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
            "testsrc2=size=64x64:rate=15",
            "-t",
            "4",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-profile:v",
            "baseline",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "15",
            "-f",
            "h264",
            str(dst),
        ],
        check=True,
        timeout=15,
    )


def run_whep_probe(whep_url: str, label: str, min_v: int = 8, min_a: int = 15):
    res = subprocess.run(
        [str(PROBE), "whep", whep_url, str(min_v), str(min_a)],
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0 or "WHEP_OK" not in res.stdout:
        raise RuntimeError(
            f"{label} failed (rc={res.returncode}):\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    print(f"{label}: {res.stdout.strip()}")


def wait_for_whip_connected(proc, log_file: Path):
    for _ in range(80):
        if proc.poll() is not None:
            raise RuntimeError(f"WHIP publisher exited early ({proc.returncode}):\n{log_file.read_text()}")
        if log_file.exists() and "WHIP_CONNECTED" in log_file.read_text():
            return
        time.sleep(0.1)
    raise RuntimeError(f"WHIP publisher did not connect:\n{log_file.read_text()}")


def test_whip_to_all_five_outputs():
    rtmp_port, rtsp_port, webrtc_port, flv_port, hls_port = free_ports_tcp_udp(5)
    with tempfile.TemporaryDirectory(prefix="xiu-whip-matrix-") as folder:
        root = Path(folder)
        h264_path = root / "sample.h264"
        generate_h264_fixture(h264_path)

        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtmp]\nport = {rtmp_port}\n"
            f"[rtsp]\nport = {rtsp_port}\n"
            f"[webrtc]\nport = {webrtc_port}\n"
            f"[httpflv]\nport = {flv_port}\n"
            f"[hls]\nport = {hls_port}\nfragment = 1\n"
            '[log]\nlevel = "info"\n'
        )

        whip_log_path = root / "whip.log"
        with (root / "server.log").open("w+") as srv_log, whip_log_path.open("w+") as whip_log:
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            whip_pub = None
            try:
                for p in (rtmp_port, rtsp_port, webrtc_port, flv_port, hls_port):
                    wait_for_listener(p, server)
                wait_for_udp_listener(webrtc_port, server)

                whip_url = f"http://127.0.0.1:{webrtc_port}/whip?app=live&stream=whip_test"
                whip_pub = subprocess.Popen(
                    [str(PROBE), "whip", whip_url, str(h264_path), "35"],
                    stdout=whip_log,
                    stderr=subprocess.STDOUT,
                )
                wait_for_whip_connected(whip_pub, whip_log_path)
                time.sleep(0.5)

                # 1. WHIP -> WHEP (zero-transcode)
                run_whep_probe(
                    f"http://127.0.0.1:{webrtc_port}/whep?app=live&stream=whip_test",
                    "WHIP -> WHEP (zero-transcode)",
                )

                # 2. WHIP -> HTTP-FLV
                decode(f"http://127.0.0.1:{flv_port}/live/whip_test.flv", "WHIP -> HTTP-FLV")

                # 3. WHIP -> RTMP
                decode(f"rtmp://127.0.0.1:{rtmp_port}/live/whip_test", "WHIP -> RTMP")

                # 4. WHIP -> RTSP (TCP & UDP)
                rtsp_url = f"rtsp://127.0.0.1:{rtsp_port}/live/whip_test"
                decode(rtsp_url, "WHIP -> RTSP (TCP)", ("-rtsp_transport", "tcp"))
                decode(rtsp_url, "WHIP -> RTSP (UDP)", ("-rtsp_transport", "udp"))

                # 5. WHIP -> HLS (OnDemand)
                hls_url = f"http://127.0.0.1:{hls_port}/live/whip_test/whip_test.m3u8"
                wait_for_playlist(hls_url)
                decode(hls_url, "WHIP -> HLS")
            except Exception:
                for label, fh in (("server", srv_log), ("whip", whip_log)):
                    fh.flush()
                    fh.seek(0)
                    print(f"=== {label} log ===\n" + fh.read()[-3000:])
                raise
            finally:
                if whip_pub is not None:
                    stop(whip_pub)
                stop(server)


def test_rtmp_and_rtsp_to_whep():
    rtmp_port, rtsp_port, webrtc_port = free_ports_tcp_udp(3)
    with tempfile.TemporaryDirectory(prefix="xiu-to-whep-") as folder:
        root = Path(folder)
        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtmp]\nport = {rtmp_port}\n"
            f"[rtsp]\nport = {rtsp_port}\n"
            f"[webrtc]\nport = {webrtc_port}\n"
            '[log]\nlevel = "info"\n'
        )

        with (
            (root / "server.log").open("w+") as srv_log,
            (root / "rtmp_push.log").open("w+") as rtmp_log,
            (root / "rtsp_push.log").open("w+") as rtsp_log,
        ):
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            rtmp_push = None
            rtsp_push = None
            try:
                for p in (rtmp_port, rtsp_port, webrtc_port):
                    wait_for_listener(p, server)
                wait_for_udp_listener(webrtc_port, server)

                # 6. RTMP (44.1 kHz AAC + H.264) -> WHEP (tests resampling + opus_bridge!)
                rtmp_push = subprocess.Popen(
                    [
                        FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                        "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
                        "-t", "20", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                        "-profile:v", "baseline", "-preset", "ultrafast",
                        "-tune", "zerolatency", "-g", "15",
                        "-c:a", "aac", "-b:a", "64k", "-ar", "44100",
                        "-f", "flv", f"rtmp://127.0.0.1:{rtmp_port}/live/from_rtmp",
                    ],
                    stdout=rtmp_log,
                    stderr=subprocess.STDOUT,
                )
                time.sleep(1.5)
                if rtmp_push.poll() is not None:
                    raise RuntimeError(f"RTMP push exited early: {rtmp_push.returncode}")

                run_whep_probe(
                    f"http://127.0.0.1:{webrtc_port}/whep?app=live&stream=from_rtmp",
                    "RTMP (H264 + 44.1kHz AAC) -> WHEP",
                )
                stop(rtmp_push)
                rtmp_push = None

                # 7. RTSP (48 kHz AAC + H.264) -> WHEP
                rtsp_push = subprocess.Popen(
                    [
                        FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                        "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                        "-t", "20", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                        "-profile:v", "baseline", "-preset", "ultrafast",
                        "-tune", "zerolatency", "-g", "15",
                        "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                        "-rtsp_transport", "tcp", "-f", "rtsp",
                        f"rtsp://127.0.0.1:{rtsp_port}/live/from_rtsp",
                    ],
                    stdout=rtsp_log,
                    stderr=subprocess.STDOUT,
                )
                time.sleep(1.5)
                if rtsp_push.poll() is not None:
                    raise RuntimeError(f"RTSP push exited early: {rtsp_push.returncode}")

                run_whep_probe(
                    f"http://127.0.0.1:{webrtc_port}/whep?app=live&stream=from_rtsp",
                    "RTSP (H264 + 48kHz AAC) -> WHEP",
                )
            except Exception:
                for label, fh in (("server", srv_log), ("rtmp_push", rtmp_log), ("rtsp_push", rtsp_log)):
                    fh.flush()
                    fh.seek(0)
                    print(f"=== {label} log ===\n" + fh.read()[-3000:])
                raise
            finally:
                if rtmp_push is not None:
                    stop(rtmp_push)
                if rtsp_push is not None:
                    stop(rtsp_push)
                stop(server)


def test_single_udp_port_concurrent_multi_stream():
    webrtc_tcp_port, webrtc_udp_port, api_port = free_ports_tcp_udp(3)
    with tempfile.TemporaryDirectory(prefix="xiu-webrtc-single-udp-") as folder:
        root = Path(folder)
        h264_path = root / "sample.h264"
        generate_h264_fixture(h264_path)

        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[webrtc]\nport = {webrtc_tcp_port}\nudp_port = {webrtc_udp_port}\n"
            f"[api]\nport = {api_port}\n"
            '[log]\nlevel = "info"\n'
        )

        whip_a_log_path = root / "whip_a.log"
        whip_b_log_path = root / "whip_b.log"
        with (
            (root / "server.log").open("w+") as srv_log,
            whip_a_log_path.open("w+") as whip_a_log,
            whip_b_log_path.open("w+") as whip_b_log,
        ):
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            whip_pubs: list[subprocess.Popen] = []
            try:
                wait_for_listener(webrtc_tcp_port, server)
                wait_for_listener(api_port, server)
                wait_for_udp_listener(webrtc_udp_port, server)

                for stream_name, log_fh, log_path in (
                    ("conc_a", whip_a_log, whip_a_log_path),
                    ("conc_b", whip_b_log, whip_b_log_path),
                ):
                    url = f"http://127.0.0.1:{webrtc_tcp_port}/whip?app=live&stream={stream_name}"
                    proc = subprocess.Popen(
                        [str(PROBE), "whip", url, str(h264_path), "30"],
                        stdout=log_fh,
                        stderr=subprocess.STDOUT,
                    )
                    whip_pubs.append(proc)
                    wait_for_whip_connected(proc, log_path)

                time.sleep(0.5)

                # Concurrently pull 4 WHEP sessions (2 per stream) over the single shared UDP port
                whep_jobs = [
                    (
                        f"http://127.0.0.1:{webrtc_tcp_port}/whep?app=live&stream=conc_a",
                        "Single-UDP concurrent WHEP #1 (live/conc_a)",
                    ),
                    (
                        f"http://127.0.0.1:{webrtc_tcp_port}/whep?app=live&stream=conc_a",
                        "Single-UDP concurrent WHEP #2 (live/conc_a)",
                    ),
                    (
                        f"http://127.0.0.1:{webrtc_tcp_port}/whep?app=live&stream=conc_b",
                        "Single-UDP concurrent WHEP #3 (live/conc_b)",
                    ),
                    (
                        f"http://127.0.0.1:{webrtc_tcp_port}/whep?app=live&stream=conc_b",
                        "Single-UDP concurrent WHEP #4 (live/conc_b)",
                    ),
                ]
                with ThreadPoolExecutor(max_workers=4) as pool:
                    futures = [
                        pool.submit(run_whep_probe, url, label, 8, 15)
                        for url, label in whep_jobs
                    ]
                    for fut in futures:
                        fut.result()

                with urllib.request.urlopen(
                    f"http://127.0.0.1:{api_port}/api/streams", timeout=5
                ) as resp:
                    payload = json.loads(resp.read().decode())
                streams = payload["streams"]
                by_key = {f"{s['app']}/{s['stream']}": s for s in streams}
                for key in ("live/conc_a", "live/conc_b"):
                    if key not in by_key:
                        raise RuntimeError(f"missing active WebRTC stream {key} in /api/streams: {streams}")
                    snap = by_key[key]
                    if snap["source_protocol"] != "webrtc" or snap["in_bytes"] <= 0 or snap["out_bytes"] <= 0:
                        raise RuntimeError(f"unexpected stream metrics for {key}: {snap}")
                print(
                    f"Single-UDP-port ({webrtc_udp_port}/udp) 2xWHIP + 4xWHEP concurrent isolation verified!"
                )
            except Exception:
                for label, fh in (
                    ("server", srv_log),
                    ("whip_a", whip_a_log),
                    ("whip_b", whip_b_log),
                ):
                    fh.flush()
                    fh.seek(0)
                    print(f"=== {label} log ===\n" + fh.read()[-3000:])
                raise
            finally:
                for proc in whip_pubs:
                    stop(proc)
                stop(server)


if __name__ == "__main__":
    test_whip_to_all_five_outputs()
    test_rtmp_and_rtsp_to_whep()
    test_single_udp_port_concurrent_multi_stream()
    print("WebRTC single-UDP-port & full cross-protocol matrix smoke passed!")
