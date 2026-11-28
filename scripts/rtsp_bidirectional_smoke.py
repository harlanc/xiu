"""Bidirectional RTSP <-> RTMP and RTSP UDP transport smoke test.

Covers:
1. RTMP Push -> RTSP Play (TCP) & RTSP Play (UDP)
2. RTSP Push (UDP) -> RTSP Play (TCP) & RTSP Play (UDP) & HTTP-FLV (with RTMP disabled)
"""

import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True
from rtsp_httpflv_hls_smoke import FFMPEG, XIU, decode, free_ports, stop, wait_for_listener


def test_rtmp_push_to_rtsp_tcp_and_udp():
    rtmp_port, rtsp_port = free_ports(2)
    with tempfile.TemporaryDirectory(prefix="xiu-rtmp2rtsp-") as folder:
        root = Path(folder)
        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtmp]\nenabled = true\nport = {rtmp_port}\n"
            f"[rtsp]\nenabled = true\nport = {rtsp_port}\nrelay_enabled = false\n"
            "[httpapi]\nenabled = false\n[authsecret]\nkey = \"\"\npassword = \"\"\n"
            "[log]\nlevel = \"info\"\n"
        )
        with (root / "server.log").open("w+") as srv_log, (root / "push.log").open("w+") as push_log:
            server = subprocess.Popen([str(XIU), "-c", str(cfg)], cwd=root, stdout=srv_log, stderr=subprocess.STDOUT)
            push = None
            try:
                wait_for_listener(rtmp_port, server)
                wait_for_listener(rtsp_port, server)
                push = subprocess.Popen(
                    [
                        FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                        "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                        "-t", "20", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                        "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                        "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                        "-f", "flv", f"rtmp://127.0.0.1:{rtmp_port}/live/test",
                    ],
                    stdout=push_log,
                    stderr=subprocess.STDOUT,
                )
                time.sleep(2)
                if push.poll() is not None:
                    raise RuntimeError(f"RTMP publisher exited early: {push.returncode}")
                rtsp_url = f"rtsp://127.0.0.1:{rtsp_port}/live/test"
                decode(rtsp_url, "RTMP -> RTSP (TCP)", ("-rtsp_transport", "tcp"))
                decode(rtsp_url, "RTMP -> RTSP (UDP)", ("-rtsp_transport", "udp"))
            except Exception:
                for label, fh in (("server", srv_log), ("push", push_log)):
                    fh.flush()
                    fh.seek(0)
                    print(label, fh.read()[-2500:])
                raise
            finally:
                if push is not None:
                    stop(push)
                stop(server)


def test_rtsp_udp_push_to_rtsp_udp_and_httpflv():
    rtsp_port, flv_port = free_ports(2)
    with tempfile.TemporaryDirectory(prefix="xiu-rtsp-udp-") as folder:
        root = Path(folder)
        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[rtsp]\nenabled = true\nport = {rtsp_port}\nrelay_enabled = false\n"
            f"[httpflv]\nenabled = true\nport = {flv_port}\n"
            "[httpapi]\nenabled = false\n[authsecret]\nkey = \"\"\npassword = \"\"\n"
            "[log]\nlevel = \"info\"\n"
        )
        with (root / "server.log").open("w+") as srv_log, (root / "push.log").open("w+") as push_log:
            server = subprocess.Popen([str(XIU), "-c", str(cfg)], cwd=root, stdout=srv_log, stderr=subprocess.STDOUT)
            push = None
            try:
                wait_for_listener(rtsp_port, server)
                wait_for_listener(flv_port, server)
                push = subprocess.Popen(
                    [
                        FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
                        "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=15",
                        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                        "-t", "20", "-c:v", "libx264", "-pix_fmt", "yuv420p",
                        "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15",
                        "-c:a", "aac", "-b:a", "64k", "-ar", "48000",
                        "-rtsp_transport", "udp", "-f", "rtsp",
                        f"rtsp://127.0.0.1:{rtsp_port}/live/test",
                    ],
                    stdout=push_log,
                    stderr=subprocess.STDOUT,
                )
                time.sleep(2)
                if push.poll() is not None:
                    raise RuntimeError(f"RTSP UDP publisher exited early: {push.returncode}")
                rtsp_url = f"rtsp://127.0.0.1:{rtsp_port}/live/test"
                flv_url = f"http://127.0.0.1:{flv_port}/live/test.flv"
                decode(flv_url, "RTSP (UDP) -> HTTP-FLV")
                decode(rtsp_url, "RTSP (UDP) -> RTSP (UDP)", ("-rtsp_transport", "udp"))
                decode(rtsp_url, "RTSP (UDP) -> RTSP (TCP)", ("-rtsp_transport", "tcp"))
            except Exception:
                for label, fh in (("server", srv_log), ("push", push_log)):
                    fh.flush()
                    fh.seek(0)
                    print(label, fh.read()[-2500:])
                raise
            finally:
                if push is not None:
                    stop(push)
                stop(server)


if __name__ == "__main__":
    test_rtmp_push_to_rtsp_tcp_and_udp()
    test_rtsp_udp_push_to_rtsp_udp_and_httpflv()
    print("bidirectional RTSP <-> RTMP and UDP transport smoke passed")
