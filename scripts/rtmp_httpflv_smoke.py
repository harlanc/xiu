"""Prototype slice smoke test: RTMP Push -> xiu-core Hub -> HTTP-FLV Pull (writev).

Run `cargo build -p xiu` first, then `python3 scripts/rtmp_httpflv_smoke.py`.
Verifies H.264/AAC decoding, instant GOP start, and clean PublisherGuard reconnect across 2 rounds.
"""

import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import FFMPEG, XIU, decode, free_ports, stop, wait_for_listener

rtmp, flv = free_ports(2)
with tempfile.TemporaryDirectory(prefix="xiu-rtmp-httpflv-") as folder:
    root = Path(folder)
    (root / "xiu.toml").write_text(
        f"[rtmp]\nenabled = true\nport = {rtmp}\n"
        f"[httpflv]\nenabled = true\nport = {flv}\n"
        '[httpapi]\nenabled = false\n[authsecret]\nkey = ""\npassword = ""\n[log]\nlevel = "info"\n'
    )
    flv_url = f"http://127.0.0.1:{flv}/live/prototype.flv"
    with (root / "server.log").open("w+") as server_log, (root / "push.log").open("w+") as push_log:
        server = subprocess.Popen(
            [str(XIU), "-c", str(root / "xiu.toml")],
            cwd=root,
            stdout=server_log,
            stderr=subprocess.STDOUT,
        )
        try:
            wait_for_listener(rtmp, server)
            wait_for_listener(flv, server)
            for round_number in (1, 2):
                push = subprocess.Popen(
                    [
                        FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                        "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                        "-t", "15", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                        "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                        "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                        "-f", "flv", f"rtmp://127.0.0.1:{rtmp}/live/prototype",
                    ],
                    stdout=push_log,
                    stderr=subprocess.STDOUT,
                )
                try:
                    time.sleep(2)
                    if push.poll() is not None:
                        raise RuntimeError(f"round {round_number} RTMP publisher exited with {push.returncode}")
                    decode(flv_url, f"round {round_number} RTMP -> Hub -> HTTP-FLV")
                finally:
                    stop(push)

                for _ in range(40):
                    try:
                        urllib.request.urlopen(flv_url, timeout=1)
                    except urllib.error.HTTPError as err:
                        if err.code == 404:
                            break
                    time.sleep(0.1)
                else:
                    raise RuntimeError(f"round {round_number} stream was not cleaned up on disconnect")
            print("RTMP Push -> xiu-core Hub -> HTTP-FLV Pull passed across 2 rounds")
        except Exception:
            for name, handle in (("server", server_log), ("push", push_log)):
                handle.flush()
                handle.seek(0)
                print(name, handle.read()[-2500:])
            raise
        finally:
            stop(server)
