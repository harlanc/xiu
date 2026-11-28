"""Exercise RTSP pull source via v2 REST API, direct RTSP playback, and reconnect over loopback.

Run `cargo build -p xiu` first, then `python3 scripts/rtsp_pull_source_smoke.py`.
Requires FFmpeg with libx264/AAC and local socket access.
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
    free_ports,
    stop,
    wait_for_listener,
    wait_for_playlist,
    wait_for_playlist_removal,
)


def api_call(port, token, method, path, payload=None):
    data = json.dumps(payload).encode() if payload is not None else None
    headers = {"Authorization": f"Bearer {token}"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}",
        data=data,
        headers=headers,
        method=method,
    )
    with urllib.request.urlopen(req, timeout=6) as resp:
        return resp.status, json.load(resp)


def wait_for_stream_generation(port, token, min_gen):
    for _ in range(100):
        try:
            status, snap = api_call(port, token, "GET", "/api/streams/live/test")
            if status == 200 and snap.get("generation", 0) >= min_gen:
                return snap["generation"]
        except urllib.error.HTTPError as err:
            if err.code != 404:
                raise
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError(f"RTSP pull publication (gen >= {min_gen}) did not become ready")


upstream_rtsp, downstream_rtsp, downstream_flv, downstream_hls, downstream_rtmp, api_port = free_ports(6)
token = "local-rtsp-relay-smoke"
with tempfile.TemporaryDirectory(prefix="xiu-rtsp-pull-") as folder:
    root = Path(folder)
    upstream_dir = root / "upstream"
    downstream_dir = root / "downstream"
    upstream_dir.mkdir()
    downstream_dir.mkdir()
    common = '[log]\nlevel = "info"\n'
    (upstream_dir / "xiu.toml").write_text(f"[rtsp]\nport = {upstream_rtsp}\n" + common)
    (downstream_dir / "xiu.toml").write_text(
        f"[rtsp]\nport = {downstream_rtsp}\n"
        f"[httpflv]\nport = {downstream_flv}\n"
        f"[hls]\nport = {downstream_hls}\nfragment = 2\n"
        f"[rtmp]\nport = {downstream_rtmp}\n"
        f'[api]\nport = {api_port}\ntoken = "{token}"\n' + common
    )
    with (upstream_dir / "server.log").open("w+") as upstream_log, (downstream_dir / "server.log").open("w+") as downstream_log:
        upstream = subprocess.Popen([str(XIU), "-c", str(upstream_dir / "xiu.toml")], cwd=upstream_dir, stdout=upstream_log, stderr=subprocess.STDOUT)
        downstream = subprocess.Popen([str(XIU), "-c", str(downstream_dir / "xiu.toml")], cwd=downstream_dir, stdout=downstream_log, stderr=subprocess.STDOUT)
        try:
            wait_for_listener(upstream_rtsp, upstream)
            wait_for_listener(downstream_rtsp, downstream)
            wait_for_listener(api_port, downstream)
            prev_gen = 0
            for round_number in (1, 2):
                with (root / f"push-{round_number}.log").open("w+") as push_log:
                    push = subprocess.Popen([
                        FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                        "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                        "-t", "24", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                        "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                        "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                        "-rtsp_transport", "tcp", "-f", "rtsp",
                        f"rtsp://127.0.0.1:{upstream_rtsp}/live/test",
                    ], stdout=push_log, stderr=subprocess.STDOUT)
                    try:
                        time.sleep(2)
                        if push.poll() is not None:
                            raise RuntimeError(f"round {round_number} publisher exited with {push.returncode}")
                        if round_number == 1:
                            st, _ = api_call(api_port, token, "POST", "/api/relays/rtsp-pull", {
                                "id": "rtsp-source",
                                "app": "live",
                                "stream": "test",
                                "server_address": f"127.0.0.1:{upstream_rtsp}",
                            })
                            assert st == 201
                        prev_gen = wait_for_stream_generation(api_port, token, prev_gen + 1)
                        decode(f"rtsp://127.0.0.1:{downstream_rtsp}/live/test", f"round {round_number} RTSP pull playback", ("-rtsp_transport", "tcp"))
                        decode(f"http://127.0.0.1:{downstream_flv}/live/test.flv", f"round {round_number} RTSP pull HTTP-FLV")
                        decode(f"rtmp://127.0.0.1:{downstream_rtmp}/live/test", f"round {round_number} RTSP pull RTMP")
                        playlist = f"http://127.0.0.1:{downstream_hls}/live/test/test.m3u8"
                        wait_for_playlist(playlist)
                        decode(playlist, f"round {round_number} RTSP pull HLS")
                    finally:
                        stop(push)
                wait_for_playlist_removal(downstream_dir / "live/test/test.m3u8")
                time.sleep(1)
            st, _ = api_call(api_port, token, "DELETE", "/api/relays/rtsp-pull/rtsp-source")
            assert st == 200
            print("RTSP pull source stopped after two publications")
        except Exception:
            for name, handle in (("upstream", upstream_log), ("downstream", downstream_log)):
                handle.flush()
                handle.seek(0)
                print(name, handle.read()[-3000:])
            raise
        finally:
            stop(downstream)
            stop(upstream)
