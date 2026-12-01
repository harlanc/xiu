"""Window 4 SRT cross-protocol E2E smoke test.

Automatically adapts to either native `ffmpeg srt://` (if built with `libsrt`)
or `ffmpeg mpegts <-> srt_probe` stdio piping.

Covers:
1. H.264 + AAC SRT publish & multi-protocol playback (SRT, HTTP-FLV, HLS, RTMP, RTSP)
2. Bidirectional on-demand WebRTC audio transcoding (`SRT [AAC] -> WHEP [Opus]` & `WHIP [Opus] -> SRT [AAC]`)
3. Active stream kick via `DELETE /api/streams/{app}/{stream}` & `/metrics` inspection
4. H.265 (HEVC) + AAC over SRT (`SRT -> SRT` & `SRT -> HLS` + `/api/streams` dimensions)
5. AES-256-CTR encrypted SRT publish/play + wrong/missing passphrase handshake rejection
"""

import json
import os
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
from webrtc_matrix_smoke import (
    PROBE as WEBRTC_PROBE,
    generate_h264_fixture,
    run_whep_probe,
    wait_for_whip_connected,
)

SRT_PROBE = ROOT / "target/debug/examples/srt_probe"
_HAS_LIBSRT: bool | None = None


def ffmpeg_has_libsrt() -> bool:
    global _HAS_LIBSRT
    override = os.environ.get("XIU_SRT_BACKEND", "").strip().lower()
    if override == "probe":
        return False
    if override == "ffmpeg":
        return True
    if _HAS_LIBSRT is None:
        res = subprocess.run(
            [FFMPEG, "-hide_banner", "-protocols"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        _HAS_LIBSRT = any(line.strip() == "srt" for line in res.stdout.splitlines())
    return _HAS_LIBSRT


def pick_hevc_encoder() -> list[str]:
    res = subprocess.run(
        [FFMPEG, "-hide_banner", "-encoders"],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if "libx265" in res.stdout:
        return [
            "-c:v", "libx265",
            "-pix_fmt", "yuv420p",
            "-preset", "ultrafast",
            "-tune", "zerolatency",
            "-x265-params", "keyint=15:min-keyint=15:repeat-headers=1",
        ]
    if "hevc_videotoolbox" in res.stdout:
        return [
            "-c:v", "hevc_videotoolbox",
            "-pix_fmt", "yuv420p",
            "-g", "15",
            "-realtime", "true",
        ]
    raise RuntimeError("FFmpeg has neither libx265 nor hevc_videotoolbox encoder")


def free_ports_all(count: int) -> list[int]:
    """Allocates `count` distinct loopback ports verified free on both TCP and UDP."""
    ports: set[int] = set()
    while len(ports) < count:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as tcp_sock:
            tcp_sock.bind(("127.0.0.1", 0))
            port = tcp_sock.getsockname()[1]
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp_sock:
                udp_sock.bind(("0.0.0.0", port))
        except OSError:
            continue
        ports.add(port)
    return sorted(ports)


def wait_for_srt_listener(port: int, process: subprocess.Popen):
    """Waits until `xiu` has bound the UDP SRT socket on `port`."""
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
    raise RuntimeError(f"SRT UDP listener on port {port} did not bind")


class SrtPublisherProcess:
    """Uniform handle for either native `ffmpeg srt://` or `ffmpeg mpegts | srt_probe`."""

    def __init__(self, primary: subprocess.Popen, aux: subprocess.Popen | None = None):
        self.primary = primary
        self.aux = aux

    @property
    def returncode(self):
        return self.primary.returncode

    def poll(self):
        return self.primary.poll()

    def wait(self, timeout: float = 5.0):
        rc = self.primary.wait(timeout=timeout)
        if self.aux is not None:
            stop(self.aux)
        return rc

    def stop(self):
        stop(self.primary)
        if self.aux is not None:
            stop(self.aux)


def start_srt_publisher(
    srt_port: int,
    streamid: str,
    log_file,
    *,
    vcodec: str = "h264",
    size: str = "64x64",
    sample_rate: int = 48000,
    duration: int = 45,
    passphrase: str | None = None,
    pbkeylen: int = 16,
    force_probe: bool = False,
) -> SrtPublisherProcess:
    v_opts = (
        [
            "-c:v", "libx264",
            "-pix_fmt", "yuv420p",
            "-profile:v", "baseline",
            "-preset", "ultrafast",
            "-tune", "zerolatency",
            "-g", "15",
        ]
        if vcodec == "h264"
        else pick_hevc_encoder()
    )
    base_ff = [
        FFMPEG, "-hide_banner", "-loglevel", "warning", "-re",
        "-f", "lavfi", "-i", f"testsrc2=size={size}:rate=15",
        "-f", "lavfi", "-i", f"sine=frequency=440:sample_rate={sample_rate}",
        "-t", str(duration),
        *v_opts,
        "-c:a", "aac", "-b:a", "64k", "-ar", str(sample_rate),
    ]

    if ffmpeg_has_libsrt() and not force_probe:
        srt_opts = ["-streamid", streamid]
        if passphrase is not None:
            srt_opts += ["-passphrase", passphrase, "-pbkeylen", str(pbkeylen)]
        proc = subprocess.Popen(
            [*base_ff, *srt_opts, "-f", "mpegts", f"srt://127.0.0.1:{srt_port}?mode=caller&pkt_size=1316"],
            stdout=log_file,
            stderr=subprocess.STDOUT,
        )
        return SrtPublisherProcess(proc)

    ff_proc = subprocess.Popen(
        [*base_ff, "-f", "mpegts", "-"],
        stdout=subprocess.PIPE,
        stderr=log_file,
    )
    assert ff_proc.stdout is not None
    probe_cmd = [
        str(SRT_PROBE),
        "--mode", "publish",
        "--addr", f"127.0.0.1:{srt_port}",
        "--streamid", streamid,
        "--input", "-",
    ]
    if passphrase is not None:
        probe_cmd += ["--passphrase", passphrase, "--pbkeylen", str(pbkeylen)]
    probe_proc = subprocess.Popen(
        probe_cmd,
        stdin=ff_proc.stdout,
        stdout=log_file,
        stderr=subprocess.STDOUT,
    )
    # Close parent's pipe reader FD so API kick (`probe_proc` exit) delivers SIGPIPE to `ff_proc` immediately.
    ff_proc.stdout.close()
    return SrtPublisherProcess(primary=probe_proc, aux=ff_proc)


def decode_srt(
    srt_port: int,
    streamid: str,
    label: str,
    *,
    expected_video: str = "Video: h264",
    passphrase: str | None = None,
    pbkeylen: int = 16,
    force_probe: bool = False,
):
    probe_opts = ["-analyzeduration", "2000000", "-probesize", "500000"]
    if ffmpeg_has_libsrt() and not force_probe:
        srt_opts = ["-streamid", streamid]
        if passphrase is not None:
            srt_opts += ["-passphrase", passphrase, "-pbkeylen", str(pbkeylen)]
        res = subprocess.run(
            [
                FFMPEG, "-hide_banner", "-v", "info",
                *probe_opts, *srt_opts,
                "-i", f"srt://127.0.0.1:{srt_port}?mode=caller",
                "-t", "2.5", "-f", "null", "-",
            ],
            capture_output=True,
            text=True,
            timeout=20,
        )
        if res.returncode != 0 or expected_video not in res.stderr or "Audio: aac" not in res.stderr:
            raise RuntimeError(f"{label} native SRT decode failed:\n{res.stderr[-2500:]}")
        print(f"{label}: {expected_video} and Audio: aac decoded (native ffmpeg libsrt)")
        return

    probe_cmd = [
        str(SRT_PROBE),
        "--mode", "play",
        "--addr", f"127.0.0.1:{srt_port}",
        "--streamid", streamid,
        "--duration-ms", "15000",
        "--output", "-",
    ]
    if passphrase is not None:
        probe_cmd += ["--passphrase", passphrase, "--pbkeylen", str(pbkeylen)]
    probe_proc = subprocess.Popen(
        probe_cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert probe_proc.stdout is not None
    ff_proc = subprocess.Popen(
        [
            FFMPEG, "-hide_banner", "-v", "info",
            *probe_opts, "-f", "mpegts", "-i", "-",
            "-t", "2.5", "-f", "null", "-",
        ],
        stdin=probe_proc.stdout,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    probe_proc.stdout.close()
    try:
        _, ff_err = ff_proc.communicate(timeout=20)
    finally:
        stop(probe_proc)
        _, probe_err_bytes = probe_proc.communicate(timeout=3)

    if ff_proc.returncode != 0 or expected_video not in ff_err or "Audio: aac" not in ff_err:
        probe_err = probe_err_bytes.decode(errors="replace")
        raise RuntimeError(
            f"{label} SRT pipe decode failed (ff_rc={ff_proc.returncode}):\n"
            f"--- srt_probe stderr ---\n{probe_err[-1200:]}\n"
            f"--- ffmpeg stderr ---\n{ff_err[-2000:]}"
        )
    print(f"{label}: {expected_video} and Audio: aac decoded (srt_probe <-> ffmpeg)")


def decode_av(url: str, label: str, expected_video: str = "Video: h264", input_options=()):
    res = subprocess.run(
        [FFMPEG, "-hide_banner", "-v", "info", *input_options, "-i", url, "-t", "2.5", "-f", "null", "-"],
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0 or expected_video not in res.stderr or "Audio: aac" not in res.stderr:
        raise RuntimeError(f"{label} decode failed:\n{res.stderr[-2500:]}")
    print(f"{label}: {expected_video} and Audio: aac decoded")


def api_req(port: int, token: str, method: str, path: str):
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}",
        headers={"Authorization": f"Bearer {token}"},
        method=method,
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        return resp.status, resp.read().decode()


def test_srt_h264_whep_bidirectional_and_api_kick():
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
    token = "srt-smoke-token"

    with tempfile.TemporaryDirectory(prefix="xiu-srt-smoke-") as folder:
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
            srt_pub: SrtPublisherProcess | None = None
            whip_pub: subprocess.Popen | None = None
            try:
                for tcp_key in ("rtmp", "rtsp", "webrtc", "httpflv", "hls", "api"):
                    wait_for_listener(ports[tcp_key], server)
                wait_for_srt_listener(ports["srt"], server)

                # Part A: SRT (H.264 + 44.1kHz AAC) -> {SRT, HTTP-FLV, HLS, RTMP, RTSP, WHEP} + API Kick
                with (root / "srt_h264_pub.log").open("w+") as pub_log:
                    srt_pub = start_srt_publisher(
                        ports["srt"],
                        "#!::r=live/srt_h264,m=publish",
                        pub_log,
                        vcodec="h264",
                        sample_rate=44100,
                        duration=50,
                    )
                    time.sleep(1.5)
                    if srt_pub.poll() is not None:
                        raise RuntimeError(f"SRT publisher exited early ({srt_pub.returncode})")

                    decode_srt(ports["srt"], "play:live/srt_h264", "SRT -> SRT (GOP instant start)")
                    decode(f"http://127.0.0.1:{ports['httpflv']}/live/srt_h264.flv", "SRT -> HTTP-FLV")
                    hls_url = f"http://127.0.0.1:{ports['hls']}/live/srt_h264/srt_h264.m3u8"
                    wait_for_playlist(hls_url)
                    decode(hls_url, "SRT -> HLS")
                    decode(f"rtmp://127.0.0.1:{ports['rtmp']}/live/srt_h264", "SRT -> RTMP")
                    decode(
                        f"rtsp://127.0.0.1:{ports['rtsp']}/live/srt_h264",
                        "SRT -> RTSP",
                        ("-rtsp_transport", "tcp"),
                    )
                    run_whep_probe(
                        f"http://127.0.0.1:{ports['webrtc']}/whep?app=live&stream=srt_h264",
                        "SRT (44.1kHz AAC) -> WHEP (Opus on-demand bridge)",
                    )

                    _, snap_raw = api_req(ports["api"], token, "GET", "/api/streams/live/srt_h264")
                    snap = json.loads(snap_raw)
                    assert snap["source_protocol"] == "srt"
                    assert snap["video"]["codec"] == "h264"
                    assert snap["audio"]["codec"] == "aac"
                    _, prom = api_req(ports["api"], token, "GET", "/metrics")
                    assert 'xiu_stream_in_bytes_total{app="live",stream="srt_h264",protocol="srt"}' in prom

                    st_kick, _ = api_req(ports["api"], token, "DELETE", "/api/streams/live/srt_h264")
                    assert st_kick == 200
                    srt_pub.wait(timeout=5)
                    srt_pub = None
                    print("Active SRT publisher kick via DELETE /api/streams/live/srt_h264 verified")

                # Part B: WHIP (H.264 + 48kHz Opus) -> SRT (Opus -> AAC on-demand bridge + URL query SID)
                whip_log_path = root / "whip_pub.log"
                with whip_log_path.open("w+") as whip_log:
                    whip_url = f"http://127.0.0.1:{ports['webrtc']}/whip?app=live&stream=whip_to_srt"
                    whip_pub = subprocess.Popen(
                        [str(WEBRTC_PROBE), "whip", whip_url, str(h264_path), "30"],
                        stdout=whip_log,
                        stderr=subprocess.STDOUT,
                    )
                    wait_for_whip_connected(whip_pub, whip_log_path)
                    time.sleep(0.5)
                    decode_srt(
                        ports["srt"],
                        "live/whip_to_srt?mode=request",
                        "WHIP (Opus) -> SRT (AAC on-demand bridge)",
                    )
                    stop(whip_pub)
                    whip_pub = None
            except Exception:
                srv_log.flush()
                srv_log.seek(0)
                print("=== server log ===\n" + srv_log.read()[-3500:])
                raise
            finally:
                if srt_pub is not None:
                    srt_pub.stop()
                if whip_pub is not None:
                    stop(whip_pub)
                stop(server)


def test_srt_h265_and_aes_encryption():
    srt_plain_port, srt_enc_port, flv_port, hls_port, api_port = free_ports_all(5)
    token = "srt-h265-aes-token"
    secret = "xiu-srt-aes256-super-secret-2026"

    # 1. H.265 (HEVC) + AAC over SRT -> {SRT Play, HLS} + /api/streams dimensions check
    with tempfile.TemporaryDirectory(prefix="xiu-srt-h265-") as folder:
        root = Path(folder)
        cfg = root / "xiu.toml"
        cfg.write_text(
            f"[srt]\nport = {srt_plain_port}\nlatency_ms = 80\n"
            f"[httpflv]\nport = {flv_port}\n"
            f"[hls]\nport = {hls_port}\nfragment = 1\n"
            f'[api]\nport = {api_port}\ntoken = "{token}"\n'
            '[log]\nlevel = "info"\n'
        )

        with (root / "server.log").open("w+") as srv_log, (root / "h265_pub.log").open("w+") as pub_log:
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            h265_pub: SrtPublisherProcess | None = None
            try:
                for p in (flv_port, hls_port, api_port):
                    wait_for_listener(p, server)
                wait_for_srt_listener(srt_plain_port, server)

                h265_pub = start_srt_publisher(
                    srt_plain_port,
                    "publish:live/srt_h265",
                    pub_log,
                    vcodec="h265",
                    size="128x128",
                    sample_rate=48000,
                    duration=35,
                )
                time.sleep(1.5)
                if h265_pub.poll() is not None:
                    pub_log.flush()
                    pub_log.seek(0)
                    raise RuntimeError(f"H.265 SRT publisher exited early:\n{pub_log.read()}")

                decode_srt(
                    srt_plain_port,
                    "#!::r=live/srt_h265,m=request",
                    "SRT (H.265) -> SRT",
                    expected_video="Video: hevc",
                )
                hls_url = f"http://127.0.0.1:{hls_port}/live/srt_h265/srt_h265.m3u8"
                wait_for_playlist(hls_url)
                decode_av(hls_url, "SRT (H.265) -> HLS", expected_video="Video: hevc")

                _, snap_raw = api_req(api_port, token, "GET", "/api/streams/live/srt_h265")
                snap = json.loads(snap_raw)
                assert snap["video"]["codec"] == "h265"
                assert snap["video"]["width"] == 128
                assert snap["video"]["height"] == 128
                print("SRT H.265 SPS dimensions (128x128) verified in /api/streams")
            except Exception:
                for label, fh in (("server", srv_log), ("h265_pub", pub_log)):
                    fh.flush()
                    fh.seek(0)
                    print(f"=== {label} log ===\n" + fh.read()[-3000:])
                raise
            finally:
                if h265_pub is not None:
                    h265_pub.stop()
                stop(server)

    # 2. AES-256-CTR Encrypted SRT publish/play + wrong passphrase rejection
    with tempfile.TemporaryDirectory(prefix="xiu-srt-aes-") as folder:
        root = Path(folder)
        cfg = root / "xiu_enc.toml"
        cfg.write_text(
            f'[srt]\nport = {srt_enc_port}\nlatency_ms = 80\npassphrase = "{secret}"\npbkeylen = 32\n'
            f"[httpflv]\nport = {flv_port}\n"
            '[log]\nlevel = "info"\n'
        )

        with (root / "server_enc.log").open("w+") as srv_log, (root / "enc_pub.log").open("w+") as pub_log:
            server = subprocess.Popen(
                [str(XIU), "-c", str(cfg)],
                cwd=root,
                stdout=srv_log,
                stderr=subprocess.STDOUT,
            )
            enc_pub: SrtPublisherProcess | None = None
            try:
                wait_for_listener(flv_port, server)
                wait_for_srt_listener(srt_enc_port, server)

                # Unencrypted and wrong-passphrase callers must be rejected during HSv5 handshake
                for bad_args, desc in (
                    ([], "unencrypted caller"),
                    (["--passphrase", "wrong-passphrase-value", "--pbkeylen", "32"], "wrong passphrase caller"),
                ):
                    rej = subprocess.run(
                        [
                            str(SRT_PROBE),
                            "--mode", "publish",
                            "--addr", f"127.0.0.1:{srt_enc_port}",
                            "--streamid", "publish:live/srt_aes",
                            *bad_args,
                            "--frames", "3",
                        ],
                        capture_output=True,
                        text=True,
                        timeout=10,
                    )
                    if rej.returncode == 0:
                        raise RuntimeError(f"expected handshake rejection for {desc}")
                print("AES-256-CTR wrong/missing passphrase handshake rejection verified")

                enc_pub = start_srt_publisher(
                    srt_enc_port,
                    "publish:live/srt_aes",
                    pub_log,
                    passphrase=secret,
                    pbkeylen=32,
                    duration=35,
                )
                time.sleep(1.5)
                if enc_pub.poll() is not None:
                    pub_log.flush()
                    pub_log.seek(0)
                    raise RuntimeError(f"Encrypted SRT publisher exited early:\n{pub_log.read()}")

                decode_srt(
                    srt_enc_port,
                    "play:live/srt_aes",
                    "AES-256-CTR SRT -> Encrypted SRT",
                    passphrase=secret,
                    pbkeylen=32,
                )
                if ffmpeg_has_libsrt():
                    # Also explicitly verify native `srt_probe` caller <-> `xiu` AES-256 interop
                    decode_srt(
                        srt_enc_port,
                        "play:live/srt_aes",
                        "AES-256-CTR SRT -> srt_probe Caller",
                        passphrase=secret,
                        pbkeylen=32,
                        force_probe=True,
                    )
                decode(
                    f"http://127.0.0.1:{flv_port}/live/srt_aes.flv",
                    "AES-256-CTR SRT -> decrypted HTTP-FLV",
                )
            except Exception:
                for label, fh in (("server_enc", srv_log), ("enc_pub", pub_log)):
                    fh.flush()
                    fh.seek(0)
                    print(f"=== {label} log ===\n" + fh.read()[-3000:])
                raise
            finally:
                if enc_pub is not None:
                    enc_pub.stop()
                stop(server)


if __name__ == "__main__":
    print(f"SRT smoke backend: {'native ffmpeg libsrt' if ffmpeg_has_libsrt() else 'ffmpeg mpegts <-> srt_probe pipe'}")
    test_srt_h264_whep_bidirectional_and_api_kick()
    test_srt_h265_and_aes_encryption()
    print("Window 4 SRT full smoke suite passed!")
