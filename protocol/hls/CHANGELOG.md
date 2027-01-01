# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.6.5](https://github.com/harlanc/xiu/compare/hls-v0.6.4...hls-v0.6.5) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.6.4](https://github.com/harlanc/xiu/compare/hls-v0.6.3...hls-v0.6.4) - 2027-01-01

### Fixed

- *(hls)* write the final target duration into the TS VOD playlist

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.6.3](https://github.com/harlanc/xiu/compare/hls-v0.6.2...hls-v0.6.3) - 2026-12-25

### Other

- *(mpegts,flv)* migrate container layer to zero-copy bytes and drop bytesio/byteorder deps
- *(log)* complete cross-task trace_id spans across webrtc/rtsp/srt/moq/hls and drop legacy log deps

## [0.6.2](https://github.com/harlanc/xiu/compare/hls-v0.6.1...hls-v0.6.2) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.6.1](https://github.com/harlanc/xiu/compare/hls-v0.6.0...hls-v0.6.1) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.6.0](https://github.com/harlanc/xiu/compare/hls-v0.5.7...hls-v0.6.0) - 2026-12-06

### Added

- *(rtmp,httpflv,hls,webrtc)* implement Enhanced RTMP v1/v2 and end-to-end AV1/Opus interop
- *(xiu,hls)* wire LL-HLS & TLS config, fail-fast PEM check, and matrix E2E suite
- *(hls)* implement CMAF/LL-HLS segmenter, blocking reload state machine, and TLS+H2 server
- *(codec,mpegts,hls)* implement bitstream helpers, H.265 muxing, and TsDemuxer
- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges
- *(rtmp,hls,core)* implement RTMP play/relay writev and dual-mode HLS

### Fixed

- split config crates library
- fix tests
- fix cargo clippy --fix --allow-dirty --allow-no-vcs warnings
- fix RTMP publish single AAC from ffmpeg client.
- fix cargo build warnings and cargo clippy --fix --allow-dirty --allow-no-vcs warnings; update config.toml which will be copied to docker image; Adjusting the release process.
- hls: need flush remaining data
- fix  gstreamer publish rtmp stream error #39

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(core,codec)* unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- *(release)* prepare v0.14.0
- Pr/s3 ([#187](https://github.com/harlanc/xiu/pull/187))
- hls prefix support ([#185](https://github.com/harlanc/xiu/pull/185))
- log ports from listeners' local addrs ([#189](https://github.com/harlanc/xiu/pull/189))
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- Update protocol/hls/src/m3u8.rs
- Merge branch 'hls_params2' into hls_params3
- Merge branch 'orig' into hls_notify
- Update protocol/hls/src/flv2hls.rs
- Update protocol/hls/src/remuxer.rs
- use hls notification
- on_hls notification
- use one config object
- remove unused
- add some hls params
- ignore lint warning:non_local_definitions
- Add content types for HLS playlist & segments.
- update crate version for new release v0.13.0
- support rtsp client
- Implement Authorization header support for WebRTC
- update changelogs and project files for new release
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- Add two new HTTP-APIs to query more detailed statistic data of streams
- CHANGELOG update
- change logs
- Remove the dependency of HLS on RTMP
- release auth
- support auth for RTMP/HTTP-FLV/HLS
- xiu new release v0.10.0
- 🦄 refactor(hls): Change hyper to axum
- Fix 77  ([#83](https://github.com/harlanc/xiu/pull/83))
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- Implement new feature :WebRTC(Whip/Whep) ([#57](https://github.com/harlanc/xiu/pull/57))
- [feat] support HLS record
- update release cargo project files
- add makefile;do some fix
- cargo clippy --fix --allow-dirty --allow-no-vcs
- rtsp->rtmp
- Merge branch 'master' into rtsp
- Split the channel module into a library to support multiple input protocols; support RTSP
- new release: xiu v0.6.1 xflv v0.2.1 rtmp v0.3.1 httpflv v0.2.1 hls v0.2.1
- release new version: xiu v0.6.0/rtmp v0.3.0 httpflv v0.2.0 hls v0.2.0
- add a rtmp library example: pull rtmp stream and push rtmp stream
- generate notify info
- [release] release xiu 0.5.0
- support audio and video information statistics
- [HTTPFLV][HLS] manual modification for cargo clippy --fix --allow-dirty
- cargo clippy --fix  with cargo 1.67.0 (8ecd4f20a 2023-01-10)
- update listening port type; Add new arguments for xiu CLI
- update versions and README
- Merge remote-tracking branch 'origin/master' into dev
- Automatically fix the clippy lints

## [0.5.7] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(codec,mpegts,hls): implement bitstream helpers, H.265 muxing, and TsDemuxer
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- feat(rtmp,hls,core): implement RTMP play/relay writev and dual-mode HLS

## [0.5.6] - 2026-10-17
- fix: split config crates library
- Pr/s3 (#187)
- hls prefix support (#185)
- log ports from listeners' local addrs (#189)
- Pr/versions (#184)
- Update protocol/hls/src/m3u8.rs
- Merge branch 'hls_params2' into hls_params3
- Merge branch 'orig' into hls_notify
- Update protocol/hls/src/flv2hls.rs
- Update protocol/hls/src/remuxer.rs
- use hls notification
- on_hls notification
- use one config object
- fix tests
- remove unused
- add some hls params
- ignore lint warning:non_local_definitions
- Add content types for HLS playlist & segments. Add HLS path parsing for security (countering path traversal attacks).


## [0.5.5] - 2021-08-11
- Some refactor work.

## [0.5.4] - 2021-05-18
- fix RTMP publish single AAC from ffmpeg client.

## [0.5.3] - 2021-03-15
- Upgrade failure library.
- Some changes for statistics feature.

## [0.5.2] - 2021-02-28
- Refactor: remove the dependecy of HLS on RTMP.

## [0.5.1]
- Fix RTMP build error.
  
## [0.5.0]
- Support auth.
  
## [0.4.3]
- Remove no used "\n" for error message.
- Replace hyper HTTP library with axum.
- Receive and process sub event result.

## [0.4.2]
- Reference streamhub new version v0.1.2.
  
## [0.4.0]
- Support record.
  
## [0.3.0]
- Do some refactoring.
- Reference bytesio v0.3.0.
  
## [0.2.1]
- Reference xflv new version v0.2.1.
- Reference rtmp new version v0.3.1.

## [0.2.0]
- Support stream status notify using HTTP.

## [0.1.2]
- Refactor codes
- Reference rtmp/xflv/mpegts new version.

## [0.1.1]
Change the listening port type.

## [0.1.0]
- Fix the error chain.
  
## [0.0.8]
- fix #16
- clear ts ans m3u8 files when the rtmp streasm is interupted.

## [0.0.4]
- Reference rtmp version v0.0.8

## [0.0.3]
- Reference xmpegts version v0.0.2

## [0.0.2]
- Some improvements.

## [0.0.1]
- Support remux RTMP stream to hls stream.