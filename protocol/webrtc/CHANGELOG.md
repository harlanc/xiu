# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.5.3](https://github.com/harlanc/xiu/compare/xwebrtc-v0.5.2...xwebrtc-v0.5.3) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.5.2](https://github.com/harlanc/xiu/compare/xwebrtc-v0.5.1...xwebrtc-v0.5.2) - 2027-01-01

### Fixed

- harden coalesced ring reads, GOP eviction, RTSP-UDP, SRT DropReq, and WHIP mux capacity

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- add configurable runtime/merged-write, GOP ring eviction, and SRT/WHEP/MoQ memory tuning

## [0.5.1](https://github.com/harlanc/xiu/compare/xwebrtc-v0.5.0...xwebrtc-v0.5.1) - 2026-12-25

### Other

- *(log)* complete cross-task trace_id spans across webrtc/rtsp/srt/moq/hls and drop legacy log deps
- *(webrtc)* migrate xwebrtc to Sans-IO rtc single-UDP-port mux and drop webrtc 0.17

## [0.5.0](https://github.com/harlanc/xiu/compare/xwebrtc-v0.4.0...xwebrtc-v0.5.0) - 2026-12-15

### Added

- *(webrtc)* add built-in WHIP/WHEP Web UI and remove legacy clients

### Other

- *(release)* update CLI --moq flag, Docker Hub org, and crate READMEs for v0.17.0

## [0.4.0](https://github.com/harlanc/xiu/compare/xwebrtc-v0.3.7...xwebrtc-v0.4.0) - 2026-12-06

### Added

- *(rtmp,httpflv,hls,webrtc)* implement Enhanced RTMP v1/v2 and end-to-end AV1/Opus interop
- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges

### Fixed

- *(webrtc)* register only supported codecs to negotiate H.264/H.265 with browser offers ([#196](https://github.com/harlanc/xiu/pull/196))
- *(webrtc)* improve OBS WHIP/WHEP H.264 profile negotiation, loopback ICE, and 100-continue
- fix two bugs of xwebrtc library #111
- fix some errors for cross compile on github action
- fix HTTP response error

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(release)* prepare v0.14.0
- log ports from listeners' local addrs ([#189](https://github.com/harlanc/xiu/pull/189))
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- update crate version for new release v0.13.0
- support rtsp client
- Add Authorization support to client example
- Implement Authorization header support for WebRTC
- update changelogs and project files for new release
- update changelog
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- Add two new HTTP-APIs to query more detailed statistic data of streams
- CHANGELOG update
- refactor api_kick_off_client of streamhub to simplify the process; rename struct name
- release auth
- remove no used codes
- extract http mod into common library; support WebRTC/RTSP auth
- xiu new release v0.10.0
- remove UT
- remove no used SPS/PPS; add rtp cache for whip
- remove not passed unit tests
- some fix
- whip2rtmp
- coding for whip2rtmp
- add test cases for transcode between opus<=>aac
- sync codes from gb28181
- Fix 77  ([#83](https://github.com/harlanc/xiu/pull/83))
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- Implement new feature :WebRTC(Whip/Whep) ([#57](https://github.com/harlanc/xiu/pull/57))

## [0.3.7] - 2026-12-01
- fix(webrtc): register only supported codecs to negotiate H.264/H.265 with browser offers (#196)
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- fix(webrtc): improve OBS WHIP/WHEP H.264 profile negotiation, loopback ICE, and 100-continue
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges

## [0.3.6] - 2026-10-17
- log ports from listeners' local addrs (#189)
- Pr/versions (#184)
- ignore lint warning:non_local_definitions


## [0.3.5] - 2021-08-11
- Implement Authorization header support for WebRTC.

## [0.3.4] - 2021-05-18
- Reference bytesio v0.3.3.

## [0.3.3] - 2021-04-03
- Fix bug that the whip stream can not be established successfully.
- Fix the issue of not correctly recognizing Opus encoding parameters.
- Fix the issue of not being able to read HTTP resources when pulling streams using the WHEP.

## [0.3.2] - 2021-03-15
- Upgrade failure library.
- Some changes for statistics feature.

## [0.3.1] - 2021-02-29
- Update the opus library from opus-rs to audiopus for cross compile。

## [0.3.0]
- Support auth.

## [0.2.0]
- Remove no used "\n" for error message.
- Receive and process sub event result.
- Support remux from WHIP to RTMP.

## [0.1.1]
- Support receiving RTC stream using Whip
- Support sending RTC stream using Whep







