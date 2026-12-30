# Pull request checks

## Repository setup

1. Grant the [CodeRabbit GitHub App](https://github.com/apps/coderabbitai) access to `harlanc/xiu`. [The review configuration](../.coderabbit.yaml) requests English feedback on non-draft PRs and leaves approval to maintainers.
2. Connect [Codecov](https://app.codecov.io/gh/harlanc/xiu) to the repository and grant the [Codecov GitHub App](https://github.com/apps/codecov) access for PR reports. The upload job uses GitHub OIDC for trusted runs and tokenless uploads for public fork PRs. No repository token is needed.
3. After the workflows land on `master`, check the first [Rust coverage run](https://github.com/harlanc/xiu/actions/workflows/coverage.yml) for the baseline and run [Streaming E2E](https://github.com/harlanc/xiu/actions/workflows/e2e.yml) manually for the full suite. Check the next non-draft PR for both app reports.

## Coverage

PRs, pushes to `master`, and manual runs measure the Rust workspace tests. The Python streaming suites run separately and do not contribute to this report. Codecov compares overall coverage against the baseline and reports an 80% target for changed lines. Both targets are informational. Test or upload failures still surface in Actions. The LCOV artifact is available for seven days.

To reproduce locally with stable Rust, cargo-llvm-cov and ffprobe installed, run

```sh
rustup component add llvm-tools-preview
cargo build --locked -p xsrt --example srt_probe
cargo llvm-cov --locked --workspace --lcov --output-path lcov.info
```

## Streaming tests

Use Python 3.10+, FFmpeg 8+ with H.264, HEVC, AV1, AAC and Opus support, OpenSSL and curl with HTTP/2. Allow local TCP and UDP sockets. Run from the repository root with the default Cargo target directory.

PRs and pushes to `master` run the following smoke tests.

```sh
cargo build --locked -p xiu
python3 scripts/rtmp_httpflv_smoke.py
python3 scripts/rtsp_httpflv_hls_smoke.py
```

Manual runs and the daily run scheduled for 19:17 UTC also exercise 24 core routes, 11 additional MoQ routes and LL-HLS.

```sh
cargo build --locked -p xiu -p xwebrtc -p xsrt -p xmoq --bins --examples
python3 scripts/full_matrix_e2e.py
python3 scripts/moq_matrix_smoke.py
python3 scripts/llhls_matrix_smoke.py
```

On macOS, FFmpeg 9.1 can reject the temporary self-signed certificate when loading a nested HLS playlist (TLS error `-9807`). The LL-HLS suite passed with FFmpeg 7.1. To select a separate binary for that test only, run `FFMPEG=/path/to/ffmpeg python3 scripts/llhls_matrix_smoke.py`.
