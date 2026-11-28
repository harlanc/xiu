"""Exercise RTSP -> remote RTMP push relay without a local RTMP mirror.

Run `cargo build -p xiu` first, then `python3 scripts/rtsp_rtmp_relay_smoke.py`.
Requires FFmpeg with libx264 and AAC, and local socket access.
"""

import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import FFMPEG, XIU, decode, free_ports, stop, wait_for_listener

rtsp, source_rtmp, target_rtmp = free_ports(3)
with tempfile.TemporaryDirectory(prefix="xiu-relay-smoke-") as folder:
    root = Path(folder)
    source_dir = root / "source"
    target_dir = root / "target"
    source_dir.mkdir()
    target_dir.mkdir()
    common = '[httpapi]\nenabled = false\n[authsecret]\nkey = ""\npassword = ""\n[log]\nlevel = "info"\n'
    (source_dir / "xiu.toml").write_text(
        f'[rtsp]\nenabled = true\nport = {rtsp}\nrelay_enabled = false\n'
        f'[rtmp]\nenabled = true\nport = {source_rtmp}\n'
        f'[[rtmp.push]]\nenabled = true\naddress = "127.0.0.1"\nport = {target_rtmp}\n' + common
    )
    (target_dir / "xiu.toml").write_text(
        f'[rtmp]\nenabled = true\nport = {target_rtmp}\n' + common
    )
    with (source_dir / "server.log").open("w+") as source_log, (target_dir / "server.log").open("w+") as target_log, (root / "push.log").open("w+") as push_log:
        target = subprocess.Popen([str(XIU), "-c", str(target_dir / "xiu.toml")], cwd=target_dir, stdout=target_log, stderr=subprocess.STDOUT)
        source = None
        push = None
        try:
            wait_for_listener(target_rtmp, target)
            source = subprocess.Popen([str(XIU), "-c", str(source_dir / "xiu.toml")], cwd=source_dir, stdout=source_log, stderr=subprocess.STDOUT)
            wait_for_listener(rtsp, source)
            push = subprocess.Popen([
                FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                "-t", "15", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                "-rtsp_transport", "tcp", "-f", "rtsp",
                f"rtsp://127.0.0.1:{rtsp}/live/test",
            ], stdout=push_log, stderr=subprocess.STDOUT)
            for _ in range(100):
                source_log.flush()
                target_log.flush()
                src_text = (source_dir / "server.log").read_text()
                tgt_text = (target_dir / "server.log").read_text()
                if "live/test" in src_text and ("live/test" in tgt_text or "profile_idc:" in tgt_text):
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("relay did not publish target RTMP stream")
            decode(f"rtmp://127.0.0.1:{target_rtmp}/live/test", "RTSP -> RTMP push relay")
            if "transceiver run success, identifier: RTMP" in (source_dir / "server.log").read_text():
                raise RuntimeError("source created an unwanted local RTMP mirror publication")
            print("source has one RTSP publication and target has one RTMP publication")
        except Exception:
            for name, handle in (("source", source_log), ("target", target_log), ("push", push_log)):
                handle.flush()
                handle.seek(0)
                print(name, handle.read()[-2500:])
            raise
        finally:
            if push is not None:
                stop(push)
            if source is not None:
                stop(source)
            stop(target)
