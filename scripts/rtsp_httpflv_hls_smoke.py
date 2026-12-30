"""End-to-end RTSP -> HTTP-FLV/HLS smoke test with the RTMP listener disabled.

Run `cargo build -p xiu` first, then `python3 scripts/rtsp_httpflv_hls_smoke.py`.
Requires FFmpeg with libx264 and AAC, and permission to use loopback sockets.
"""

import argparse
import os
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
XIU = ROOT / "target/debug/xiu"
FFMPEG = (
    os.environ.get("FFMPEG")
    or shutil.which("ffmpeg")
    or ("/opt/local/bin/ffmpeg" if Path("/opt/local/bin/ffmpeg").exists() else "ffmpeg")
)


def free_ports(count):
    ports = set()
    while len(ports) < count:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            ports.add(sock.getsockname()[1])
    return sorted(ports)


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def wait_for_listener(port, process):
    for _ in range(80):
        if process.poll() is not None:
            raise RuntimeError(f"Xiu exited with {process.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"listener on port {port} did not start")


def wait_for_flv(url, publisher):
    # A listening server can still return 404 while FFmpeg starts publishing.
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        if publisher.poll() is not None:
            raise RuntimeError(f"publisher exited with {publisher.returncode} before {url} was ready")
        try:
            with urllib.request.urlopen(url, timeout=2) as response:
                if response.read(3) != b"FLV":
                    raise RuntimeError(f"invalid FLV header from {url}")
                return
        except urllib.error.HTTPError as err:
            if err.code != 404:
                raise
            err.close()
            time.sleep(0.1)
    raise RuntimeError(f"stream did not become available at {url}")


def decode(url, label, input_options=()):
    result = subprocess.run(
        [FFMPEG, "-hide_banner", "-v", "info", *input_options, "-i", url, "-t", "3", "-f", "null", "-"],
        capture_output=True,
        text=True,
        timeout=20,
    )
    if result.returncode or "Video: h264" not in result.stderr or "Audio: aac" not in result.stderr:
        raise RuntimeError(f"{label} H264/AAC decode failed:\n{result.stderr[-2500:]}")
    print(f"{label}: H264 64x64 and AAC 48 kHz decoded")


def wait_for_playlist(url):
    for _ in range(120):
        try:
            with urllib.request.urlopen(url, timeout=1) as response:
                content = response.read().decode()
            if "#EXTINF:" in content:
                return content
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError("HLS playlist with a segment did not become visible")


def wait_for_playlist_removal(path):
    for _ in range(60):
        if not path.exists():
            return
        time.sleep(0.1)
    raise RuntimeError("previous HLS session did not remove its live playlist")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--with-rtmp", action="store_true", help="also decode direct RTSP -> RTMP playback")
    parser.add_argument("--with-rtsp-playback", action="store_true", help="also decode direct RTSP playback over TCP")
    args = parser.parse_args()
    ports = free_ports(4 if args.with_rtmp else 3)
    rtsp, flv, hls = ports[:3]
    rtmp = ports[3] if args.with_rtmp else None
    with tempfile.TemporaryDirectory(prefix="xiu-rtsp-smoke-") as folder:
        root = Path(folder)
        config = root / "xiu.toml"
        config.write_text(
            f"""[rtsp]
port = {rtsp}
[httpflv]
port = {flv}
[hls]
port = {hls}
fragment = 2
{f'[rtmp]\nport = {rtmp}\n' if rtmp else ''}[log]
level = "info"
"""
        )
        flv_url = f"http://127.0.0.1:{flv}/live/test.flv"
        hls_url = f"http://127.0.0.1:{hls}/live/test/test.m3u8"
        rtmp_url = f"rtmp://127.0.0.1:{rtmp}/live/test" if rtmp else None
        playlist_path = root / "live/test/test.m3u8"

        with (root / "server.log").open("w+") as server_log:
            server = subprocess.Popen(
                [str(XIU), "-c", str(config)], cwd=root,
                stdout=server_log, stderr=subprocess.STDOUT,
            )
            try:
                wait_for_listener(rtsp, server)
                for round_number in (1, 2):
                    with (root / f"push-{round_number}.log").open("w+") as push_log:
                        push = subprocess.Popen(
                            [FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                             "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                             "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                             "-t", "24", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                             "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                             "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                             "-rtsp_transport", "tcp", "-f", "rtsp",
                             f"rtsp://127.0.0.1:{rtsp}/live/test"],
                            stdout=push_log, stderr=subprocess.STDOUT,
                        )
                        try:
                            wait_for_flv(flv_url, push)
                            decode(flv_url, f"round {round_number} HTTP-FLV")
                            if args.with_rtsp_playback:
                                decode(f"rtsp://127.0.0.1:{rtsp}/live/test", f"round {round_number} RTSP", ("-rtsp_transport", "tcp"))
                            if rtmp_url:
                                decode(rtmp_url, f"round {round_number} RTMP")
                            playlist = wait_for_playlist(hls_url)
                            print(f"round {round_number} HLS playlist: {playlist.count('#EXTINF:')} segments")
                            decode(hls_url, f"round {round_number} HLS")
                        finally:
                            stop(push)
                            if push.returncode not in (0, -15):
                                push_log.seek(0)
                                print(push_log.read()[-1500:])
                    wait_for_playlist_removal(playlist_path)
                server_log.flush()
                server_log.seek(0)
                log = server_log.read()
                if "transceiver run success, identifier: RTMP - app_name: live, stream_name: test" in log:
                    raise RuntimeError("RTSP publisher created an unwanted RTMP mirror publication")
                print("no RTMP mirror publication; reconnect and resubscription passed")
            except Exception:
                server_log.flush()
                server_log.seek(0)
                print("Xiu log tail:\n" + server_log.read()[-2500:])
                raise
            finally:
                stop(server)


if __name__ == "__main__":
    main()
