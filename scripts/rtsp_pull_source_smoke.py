"""Exercise RTSP pull source, direct RTSP playback, and reconnect over loopback.

Run `cargo build -p xiu` first, then `python3 scripts/rtsp_pull_source_smoke.py`.
Requires FFmpeg with libx264/AAC and local socket access.
"""

import json
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import FFMPEG, XIU, decode, free_ports, stop, wait_for_listener, wait_for_playlist, wait_for_playlist_removal


def relay_request(port, token, action, payload):
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/api/{action}",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=6) as response:
        result = json.load(response)
    if result.get("error_code") != 0:
        raise RuntimeError(f"{action} failed: {result}")


def wait_for_publication(log_path, count):
    marker = "transceiver run success, identifier: RTSP - stream_name: live/test"
    for _ in range(100):
        if log_path.read_text().count(marker) >= count:
            return
        time.sleep(0.1)
    raise RuntimeError(f"RTSP source publication {count} did not become ready")


upstream_rtsp, downstream_rtsp, downstream_flv, downstream_hls, downstream_rtmp, api_port = free_ports(6)
token = "local-rtsp-relay-smoke"
with tempfile.TemporaryDirectory(prefix="xiu-rtsp-pull-") as folder:
    root = Path(folder)
    upstream_dir = root / "upstream"
    downstream_dir = root / "downstream"
    upstream_dir.mkdir()
    downstream_dir.mkdir()
    common = '[authsecret]\nkey = ""\npassword = ""\n[log]\nlevel = "info"\n'
    (upstream_dir / "xiu.toml").write_text(
        f"[rtsp]\nenabled = true\nport = {upstream_rtsp}\nrelay_enabled = false\n"
        "[httpapi]\nenabled = false\n" + common
    )
    (downstream_dir / "xiu.toml").write_text(
        f"[rtsp]\nenabled = true\nport = {downstream_rtsp}\nrelay_enabled = true\n"
        f"[httpflv]\nenabled = true\nport = {downstream_flv}\n"
        f"[hls]\nenabled = true\nport = {downstream_hls}\nneed_record = false\nfragment = 2\n"
        f"[rtmp]\nenabled = true\nport = {downstream_rtmp}\n"
        f"[httpapi]\nenabled = true\nport = {api_port}\ncontrol_token = \"{token}\"\n" + common
    )
    with (upstream_dir / "server.log").open("w+") as upstream_log, (downstream_dir / "server.log").open("w+") as downstream_log:
        upstream = subprocess.Popen([str(XIU), "-c", str(upstream_dir / "xiu.toml")], cwd=upstream_dir, stdout=upstream_log, stderr=subprocess.STDOUT)
        downstream = subprocess.Popen([str(XIU), "-c", str(downstream_dir / "xiu.toml")], cwd=downstream_dir, stdout=downstream_log, stderr=subprocess.STDOUT)
        try:
            wait_for_listener(upstream_rtsp, upstream)
            wait_for_listener(downstream_rtsp, downstream)
            wait_for_listener(api_port, downstream)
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
                            relay_request(api_port, token, "start_relay_stream", {
                                "id": "rtsp-source", "identifier": {"rtsp": {"stream_path": "live/test"}},
                                "server_address": f"127.0.0.1:{upstream_rtsp}", "relay_type": "Pull",
                            })
                        wait_for_publication(downstream_dir / "server.log", round_number)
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
            relay_request(api_port, token, "stop_relay_stream", {"id": "rtsp-source", "relay_type": "Pull"})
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
