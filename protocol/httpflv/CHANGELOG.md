# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.6.2](https://github.com/harlanc/xiu/compare/httpflv-v0.6.1...httpflv-v0.6.2) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.6.1](https://github.com/harlanc/xiu/compare/httpflv-v0.6.0...httpflv-v0.6.1) - 2027-01-01

### Other

- add configurable runtime/merged-write, GOP ring eviction, and SRT/WHEP/MoQ memory tuning
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.6.0](https://github.com/harlanc/xiu/compare/httpflv-v0.5.2...httpflv-v0.6.0) - 2026-12-25

### Added

- *(xiu,log)* replace env_logger_extend with non-blocking tracing, hot-reload /api/log, and trace_id spans across core/rtmp/httpflv

## [0.5.2](https://github.com/harlanc/xiu/compare/httpflv-v0.5.1...httpflv-v0.5.2) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.5.1](https://github.com/harlanc/xiu/compare/httpflv-v0.5.0...httpflv-v0.5.1) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.5.0](https://github.com/harlanc/xiu/compare/httpflv-v0.4.7...httpflv-v0.5.0) - 2026-12-06

### Added

- *(rtmp,httpflv,hls,webrtc)* implement Enhanced RTMP v1/v2 and end-to-end AV1/Opus interop
- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges
- *(rtmp,hls,core)* implement RTMP play/relay writev and dual-mode HLS
- *(core,rtmp,httpflv)* implement microkernel and RTMP-to-HTTP-FLV slice

### Fixed

- fix cargo clippy --fix --allow-dirty --allow-no-vcs warnings
- fix RTMP publish single AAC from ffmpeg client.
- fix  gstreamer publish rtmp stream error #39

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(core,codec)* unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- *(release)* prepare v0.14.0
- log ports from listeners' local addrs ([#189](https://github.com/harlanc/xiu/pull/189))
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- update crate version for new release v0.13.0
- support rtsp client
- Implement Authorization header support for WebRTC
- update changelogs and project files for new release
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- Add two new HTTP-APIs to query more detailed statistic data of streams
- CHANGELOG update
- change logs
- move amf0 mod from RTMP to FLV and remove the dependency of HTTP-FLV on RTMP.
- release auth
- support auth for RTMP/HTTP-FLV/HLS
- xiu new release v0.10.0
- 🐞 fix(flv): Change service type
- 🦄 refactor(flv): Change hyper to axum
- Fix 77  ([#83](https://github.com/harlanc/xiu/pull/83))
- dont retry after unsubscribe
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- Implement new feature :WebRTC(Whip/Whep) ([#57](https://github.com/harlanc/xiu/pull/57))
- update release cargo project files
- add makefile;do some fix
- cargo clippy --fix --allow-dirty --allow-no-vcs
- rtsp->rtmp
- Merge branch 'master' into rtsp
- Split the channel module into a library to support multiple input protocols; support RTSP
- new release: xiu v0.6.1 xflv v0.2.1 rtmp v0.3.1 httpflv v0.2.1 hls v0.2.1
- release new version: xiu v0.6.0/rtmp v0.3.0 httpflv v0.2.0 hls v0.2.0
- add a rtmp library example: pull rtmp stream and push rtmp stream
- parse stream name to get URL parameters
- generate notify info
- [release] release xiu 0.5.0
- support audio and video information statistics
- [HTTPFLV][HLS] manual modification for cargo clippy --fix --allow-dirty
- manual modification for cargo clippy --fix --allow-dirty with  rust: stable 1.55.0 and cargo 1.67.0 for RTMP
- cargo clippy --fix  with cargo 1.67.0 (8ecd4f20a 2023-01-10)
- update listening port type; Add new arguments for xiu CLI
- update version
- update versions and README
- Merge remote-tracking branch 'origin/master' into dev
- Automatically fix the clippy lints

## [0.4.7] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- feat(rtmp,hls,core): implement RTMP play/relay writev and dual-mode HLS
- feat(core,rtmp,httpflv): implement microkernel and RTMP-to-HTTP-FLV slice

## [0.4.6] - 2026-10-17
- log ports from listeners' local addrs (#189)
- Pr/versions (#184)
- ignore lint warning:non_local_definitions


## [0.4.5] - 2021-08-11
- some refactor work.

## [0.4.4] - 2021-05-18
- fix RTMP publish single AAC from ffmpeg client.

## [0.4.3] - 2021-03-15
- Upgrade failure library.
- Support querying more detailed statistic data.

## [0.4.2] - 2021-02-28
- Refactor: remove the dependency of HTTP-FLV on RTMP.

## [0.4.1]
- Fix RTMP build error.

## [0.4.0]
- Support auth.

## [0.3.3]
- Replace hyper HTTP library with axum.
- Fix bug: when http connection is disconnected , don't need to retry.
- Receive and process sub event result.

## [0.3.2]
- Reference streamhub new version v0.1.2.

## [0.3.0]
- Reference bytesio v0.3.0.
- Do some refactoring.

## [0.2.1]
- Reference xflv new version v0.2.1.
- Reference rtmp new version v0.3.1.

## [0.2.0]
- Support stream status notify using HTTP.

## [0.1.1]
- Change the listening port type.

## [0.1.0]
- Reference flv v0.1.0/rtmp v0.1.0

## [0.0.3]
- Reference rtmp v0.0.8

## [0.0.2]
- Some improvements.

## [0.0.1]
- Support remux RTMP stream to httpflv stream.