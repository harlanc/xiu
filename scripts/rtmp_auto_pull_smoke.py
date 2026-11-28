"""Verify a missing Xiu output starts one configured RTMP pull source.

Run `cargo build -p xiu`, then this script with FFmpeg and loopback access.
"""

import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import FFMPEG, XIU, decode, free_ports, stop, wait_for_listener

upstream_rtmp, downstream_rtmp, downstream_flv = free_ports(3)
with tempfile.TemporaryDirectory(prefix="xiu-rtmp-auto-pull-") as folder:
    root = Path(folder)
    upstream_dir = root / "upstream"
    downstream_dir = root / "downstream"
    upstream_dir.mkdir()
    downstream_dir.mkdir()
    common = '[httpapi]\nenabled = false\n[authsecret]\nkey = ""\npassword = ""\n[log]\nlevel = "info"\n'
    (upstream_dir / "xiu.toml").write_text(
        f"[rtmp]\nenabled = true\nport = {upstream_rtmp}\n" + common
    )
    (downstream_dir / "xiu.toml").write_text(
        f"[rtmp]\nenabled = true\nport = {downstream_rtmp}\n"
        f"[rtmp.pull]\nenabled = true\naddress = \"127.0.0.1\"\nport = {upstream_rtmp}\n"
        f"[httpflv]\nenabled = true\nport = {downstream_flv}\n" + common
    )
    with (root / "upstream.log").open("w+") as upstream_log, (root / "downstream.log").open("w+") as downstream_log, (root / "push.log").open("w+") as push_log:
        upstream = subprocess.Popen([str(XIU), "-c", str(upstream_dir / "xiu.toml")], cwd=upstream_dir, stdout=upstream_log, stderr=subprocess.STDOUT)
        downstream = subprocess.Popen([str(XIU), "-c", str(downstream_dir / "xiu.toml")], cwd=downstream_dir, stdout=downstream_log, stderr=subprocess.STDOUT)
        push = None
        try:
            wait_for_listener(upstream_rtmp, upstream)
            wait_for_listener(downstream_rtmp, downstream)
            wait_for_listener(downstream_flv, downstream)
            push = subprocess.Popen([
                FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                "-t", "15", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                "-f", "flv", f"rtmp://127.0.0.1:{upstream_rtmp}/live/auto",
            ], stdout=push_log, stderr=subprocess.STDOUT)
            time.sleep(2)
            decode(f"http://127.0.0.1:{downstream_flv}/live/auto.flv", "RTMP auto pull HTTP-FLV")
            decode(f"rtmp://127.0.0.1:{downstream_rtmp}/live/auto", "RTMP auto pull RTMP")
            downstream_log.flush()
            print("missing stream started one RTMP pull source")
        except Exception:
            for name, handle in (("upstream", upstream_log), ("downstream", downstream_log), ("push", push_log)):
                handle.flush()
                handle.seek(0)
                print(name, handle.read()[-3000:])
            raise
        finally:
            if push is not None:
                stop(push)
            stop(downstream)
            stop(upstream)
