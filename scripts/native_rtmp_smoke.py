"""Check native RTMP playback and its HTTP-FLV/HLS outputs after bridge removal.

Run `cargo build -p xiu` first, then `python3 scripts/native_rtmp_smoke.py`.
Requires FFmpeg with libx264 and AAC, and local socket access.
"""

import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import (
    FFMPEG, XIU, decode, free_ports, stop, wait_for_listener, wait_for_playlist,
    wait_for_playlist_removal,
)

rtmp, flv, hls = free_ports(3)
with tempfile.TemporaryDirectory(prefix="xiu-native-rtmp-") as folder:
    root = Path(folder)
    (root / "xiu.toml").write_text(
        f'[rtmp]\nenabled = true\nport = {rtmp}\n'
        f'[httpflv]\nenabled = true\nport = {flv}\n'
        f'[hls]\nenabled = true\nport = {hls}\nneed_record = false\nfragment = 2\n'
        '[httpapi]\nenabled = false\n[authsecret]\nkey = ""\npassword = ""\n[log]\nlevel = "info"\n'
    )
    with (root / "server.log").open("w+") as server_log, (root / "push.log").open("w+") as push_log:
        server = subprocess.Popen([str(XIU), "-c", str(root / "xiu.toml")], cwd=root, stdout=server_log, stderr=subprocess.STDOUT)
        try:
            wait_for_listener(rtmp, server)
            playlist = f"http://127.0.0.1:{hls}/live/native/native.m3u8"
            for round_number in (1, 2):
                push = subprocess.Popen([
                    FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                    "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                    "-t", "15", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                    "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                    "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                    "-f", "flv", f"rtmp://127.0.0.1:{rtmp}/live/native"
                ], stdout=push_log, stderr=subprocess.STDOUT)
                try:
                    time.sleep(2)
                    if push.poll() is not None:
                        raise RuntimeError(f"round {round_number} RTMP publisher exited with {push.returncode}")
                    decode(f"rtmp://127.0.0.1:{rtmp}/live/native", f"round {round_number} RTMP")
                    decode(f"http://127.0.0.1:{flv}/live/native.flv", f"round {round_number} HTTP-FLV")
                    wait_for_playlist(playlist)
                    decode(playlist, f"round {round_number} HLS")
                finally:
                    stop(push)
                wait_for_playlist_removal(root / "live/native/native.m3u8")
        except Exception:
            for name, handle in (("server", server_log), ("push", push_log)):
                handle.flush()
                handle.seek(0)
                print(name, handle.read()[-2500:])
            raise
        finally:
            stop(server)
