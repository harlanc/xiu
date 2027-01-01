# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.5.5](https://github.com/harlanc/xiu/compare/xflv-v0.5.4...xflv-v0.5.5) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.5.4](https://github.com/harlanc/xiu/compare/xflv-v0.5.3...xflv-v0.5.4) - 2027-01-01

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.5.3](https://github.com/harlanc/xiu/compare/xflv-v0.5.2...xflv-v0.5.3) - 2026-12-25

### Other

- *(mpegts,flv)* migrate container layer to zero-copy bytes and drop bytesio/byteorder deps
- *(log)* complete cross-task trace_id spans across webrtc/rtsp/srt/moq/hls and drop legacy log deps

## [0.5.2](https://github.com/harlanc/xiu/compare/xflv-v0.5.1...xflv-v0.5.2) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.5.1](https://github.com/harlanc/xiu/compare/xflv-v0.5.0...xflv-v0.5.1) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.5.0](https://github.com/harlanc/xiu/compare/xflv-v0.4.6...xflv-v0.5.0) - 2026-12-06

### Added

- *(rtmp,httpflv,hls,webrtc)* implement Enhanced RTMP v1/v2 and end-to-end AV1/Opus interop
- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges

### Fixed

- fix RTMP publish single AAC from ffmpeg client.
- fix build error
- fix composition time(CTS) decode and send buffer length msg encoder

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(core,codec)* unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- *(release)* prepare v0.14.0
- add STRICT_ARRAY support ([#183](https://github.com/harlanc/xiu/pull/183))
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- update crate version for new release v0.13.0
- update changelogs and project files for new release
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- Add two new HTTP-APIs to query more detailed statistic data of streams
- change logs
- move amf0 mod from RTMP to FLV and remove the dependency of HTTP-FLV on RTMP.
- xiu new release v0.10.0
- some fix
- aac asc generate
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- Implement new feature :WebRTC(Whip/Whep) ([#57](https://github.com/harlanc/xiu/pull/57))
- update release cargo project files
- add makefile;do some fix
- cargo clippy --fix --allow-dirty --allow-no-vcs
- rtsp->rtmp
- new release: xiu v0.6.1 xflv v0.2.1 rtmp v0.3.1 httpflv v0.2.1 hls v0.2.1
- [release] release xiu 0.5.0
- rename json tag/values
- support audio and video information statistics
- manual modification for cargo clippy --fix
- manual modification for cargo clippy --fix --allow-dirty with  rust: stable 1.55.0 and cargo 1.67.0 for RTMP
- cargo clippy --fix  with cargo 1.67.0 (8ecd4f20a 2023-01-10)
- update versions and README
- Merge remote-tracking branch 'origin/master' into dev
- add comments and do some fix
- Automatically fix the clippy lints

## [0.4.6] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail

## [0.4.5] - 2026-10-17
- add STRICT_ARRAY support (#183)
- Pr/versions (#184)
- ignore lint warning:non_local_definitions


## [0.4.4] - 2021-08-11
- Reference bytesio v0.3.4.

## [0.4.3] - 2021-05-18
- fix RTMP publish single AAC from ffmpeg client.

## [0.4.2] - 2021-03-15
- Upgrade failure library.

## [0.4.1] - 2021-02-28
- Move amf0 mod from RTMP library to this library

## [0.4.0]
- Remove no used "\n" for error message.
- Add audio specific config generator.
  
## [0.3.0]
- Reference bytesio v0.3.0.
- Do some refactoring for rtsp2rtmp.

## [0.2.1]
- Fix rtmp cts parse error.

## [0.2.0]
- Read audio and video codec information.

## [0.1.0]
- Fix #20, clean up the remaing PPS data.
- Fix the error chain.





