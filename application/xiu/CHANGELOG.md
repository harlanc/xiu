# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.18.2](https://github.com/harlanc/xiu/compare/v0.18.1...v0.18.2) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.18.1](https://github.com/harlanc/xiu/compare/v0.18.0...v0.18.1) - 2027-01-01

### Fixed

- harden coalesced ring reads, GOP eviction, RTSP-UDP, SRT DropReq, and WHIP mux capacity

### Other

- add configurable runtime/merged-write, GOP ring eviction, and SRT/WHEP/MoQ memory tuning
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.18.0](https://github.com/harlanc/xiu/compare/v0.17.1...v0.18.0) - 2026-12-25

### Added

- *(xiu,log)* replace env_logger_extend with non-blocking tracing, hot-reload /api/log, and trace_id spans across core/rtmp/httpflv
- *(xiu,webrtc)* integrate single-UDP-port fail-fast pre-binding, transport-aware config validation, and concurrent E2E matrix

## [0.17.1](https://github.com/harlanc/xiu/compare/v0.17.0...v0.17.1) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.17.0](https://github.com/harlanc/xiu/compare/v0.16.0...v0.17.0) - 2026-12-15

### Added

- *(webrtc)* add built-in WHIP/WHEP Web UI and remove legacy clients
- *(moq)* add WebCodecs UI, integrate xiu [moq] service, and complete 5x7 matrix

### Fixed

- fix[readme] update logo ([#204](https://github.com/harlanc/xiu/pull/204))
- fix[readme] update logo ([#202](https://github.com/harlanc/xiu/pull/202))

### Other

- *(release)* update CLI --moq flag, Docker Hub org, and crate READMEs for v0.17.0

## [0.16.0](https://github.com/harlanc/xiu/compare/v0.15.0...v0.16.0) - 2026-12-06

### Added

- *(rtmp,httpflv,hls,webrtc)* implement Enhanced RTMP v1/v2 and end-to-end AV1/Opus interop
- *(xiu,hls)* wire LL-HLS & TLS config, fail-fast PEM check, and matrix E2E suite

### Other

- *(release)* unify workspace manifests and migrate to release-plz

## [0.15.0] - 2026-12-01
- fix(release): limit xiu crate keywords to 5 for crates.io
- fix(release): avoid trailing blank line in new CHANGELOGs
- fix(webrtc): register only supported codecs to negotiate H.264/H.265 with browser offers (#196)
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,srt): integrate SRT listener, fail-fast UDP pre-bind, and 4x6=24 E2E matrix
- feat(srt): implement Live ARQ transport, SrtConnection, Hub sessions, and srt_probe
- feat(srt): implement Sans-IO packets, symmetric HSv5 handshake, StreamID, and AES-CTR crypto
- feat(codec,mpegts,hls): implement bitstream helpers, H.265 muxing, and TsDemuxer
- fix(webrtc): improve OBS WHIP/WHEP H.264 profile negotiation, loopback ICE, and 100-continue
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- feat(rtsp): implement zero-copy RTP/RTSP hub integration and cross-protocol passthrough
- feat(rtmp,hls,core): implement RTMP play/relay writev and dual-mode HLS
- feat(core,rtmp,httpflv): implement microkernel and RTMP-to-HTTP-FLV slice
- skip UPX compress for macos
- fix build error
- fix build error

## [0.14.0] - 2026-10-17
- fix release error
- fix: update crate CHANGELOG and release error
- fix: split config crates library
- fix crates check
- remove rust.yml
- fix: use cargo registry for release publish checks
- update checkout to v7
- update the version number of the crates.io dependency library.
- fix: version check error
- fix: isolate crates during release publishing
- chore: automate release workflow
- Pr/s3 (#187)
- remove deprecated calls (#186)
- hls prefix support (#185)
- log ports from listeners' local addrs (#189)
- fix GOP cache memory leak for audio-only streams (#191)
- add STRICT_ARRAY support (#183)
- initial json support (#182)
- Pr/versions (#184)
- use config object instead of single val (#181)
- kick_stream (#180)
- fix on_hls message (#179)
- update
- add sponsor recall.ai
- add recall logo
- Merge pull request #177 from nikitos/hls_params3
- Update protocol/hls/src/m3u8.rs
- Merge branch 'orig' into hls_params3
- Merge pull request #176 from nikitos/hls_params2
- Merge branch 'hls_params2' into hls_params3
- fix spaces
- Merge branch 'hls_params2' into hls_params3
- fix version
- Merge branch 'orig' into hls_params2
- Merge pull request #175 from nikitos/hls_notify
- Merge branch 'orig' into hls_params2
- Merge branch 'orig' into hls_notify
- Update protocol/hls/src/flv2hls.rs
- Merge pull request #174 from nikitos/hls_params
- Update protocol/hls/src/remuxer.rs
- Update application/xiu/README.md
- use hls notification
- on_hls notification
- use one config object
- move config to separate module
- add examples
- fix tests
- remove unused
- add some hls params
- Merge pull request #172 from feiyangyy/master
- fix(rtp_aac): fix rtp seq_number overflow of the audio stream
- fix(rtp_h264): solve rtsp adding overflow issue
- feat(application): add rtsp example config
- Merge pull request #164 from zamazan4ik/patch-1
- feat: enable LTO and codegen-units = 1 optimization
- Merge pull request #160 from huiminghao/rtsp_udp_fix
- ignore lint warning:non_local_definitions
- rtsp udp remote address fix
- Merge pull request #156 from akadan47/fix-hls-compatibility-security
- Add content types for HLS playlist & segments. Add HLS path parsing for security (countering path traversal attacks).
- Merge pull request #155 from Morb0/fix
- Fix local config dependencies
- Merge pull request #152 from vaptu/master
- feat: add rtmp client session timeout option


## [0.13.0] - 2021-08-11
- Feat: Abstract streamhub message notifications.  by @karaler 
- Feat: Add optional push_password for simple authentication. by @Ceron257 
- Feat: Implement Authorization header support for WebRTC. by @Ceron257 
- Fix: XIU cannot receive RTSP stream published by gstreamer #135
- Feat: Support Rtsp pull client logic, and you can pull a remote RTSP stream using HTTP API to XIU now.

## [0.12.7] - 2021-05-18
- Fix: RTMP publish single AAC from ffmpeg client.  by @suzp1984
- Fix: RTMP Auth failing due to empty string query string in packet. by @radiohertz
- Improve: the xiu application README for new beginners. by @radiohertz
- Fix: the xiu application version.

## [0.12.6] - 2021-04-03
- Fix bug that the whip stream can not be established successfully #111.
- Fix the issue of not correctly recognizing Opus encoding parameters.
- Fix the issue of not being able to read HTTP resources when pulling streams using the WHEP.

## [0.12.5]
- Support querying more detailed statistic data by adding two new HTTP APIs.
- Fix publishing RTSP stream error caused by network problem. by @bailb
- Fix the bug that stopping the playback of RTSP stream leads to push(publish) failure.
- Upgrade failure library.

## [0.12.4]
- Fix the failure in generating Docker images.

## [0.12.0]
- Support pull/push authentication #95 .
- Support publishing pre-built images and docker images using github action #100 Thanks @svenstaro .
- Fix the issue of incomplete HLS recording file generation #101 Thanks @GameEgg .
- Refactor: extract http mod from RTSP/Webrtc to common library.
- Refactor: extract amf0 mod from RTSP to XFLV library.
- Refactor: remove the dependency of HLS on RTMP.
- Refactor: remove the dependency of HTTP-FLV on RTMP.
- Refactor api_kick_off_client of streamhub to simplify the process.
- Update denpendency library of WebRTC from opus-rs to audiopus to support cross compile.
- Use reqwest's vender feature referenced in streamhub to support cross compile.

## [0.10.0]
- Remove no used "\n" for error message.
- Support remux from WHIP to RTMP.

## [0.9.1]
- Support WebRTC(whip/whep).

## [0.8.0]
- Support HLS record.

## [0.7.0]
- Support RTSP.

## [0.6.1]
- Fix error that cannot receive rtmp stream pushed from GStreamer.
- Fix rtmp cts parse error.
- Fix RTMP examples in README.

## [0.6.0]
- Support notify stream status.
- Support HTTP API to kickoff clients.
- Add a http-server for testing http notify.
- Add a pull rtmp and push rtmp example: pprtmp.
- Fix some RTMP library bugs.

## [0.5.0]
- Support rtmp gop number configuration.
- Support query stream information using HTTP api.



