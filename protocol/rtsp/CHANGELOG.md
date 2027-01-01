# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.4.3](https://github.com/harlanc/xiu/compare/xrtsp-v0.4.2...xrtsp-v0.4.3) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.4.2](https://github.com/harlanc/xiu/compare/xrtsp-v0.4.1...xrtsp-v0.4.2) - 2027-01-01

### Fixed

- harden coalesced ring reads, GOP eviction, RTSP-UDP, SRT DropReq, and WHIP mux capacity
- *(rtsp)* always announce Opus as opus/48000/2
- *(rtsp)* do not panic on Transport parameters without a value

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- add configurable runtime/merged-write, GOP ring eviction, and SRT/WHEP/MoQ memory tuning
- Merge pull request #221 from marco8154/fix-rtsp-opus-sdp
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.4.1](https://github.com/harlanc/xiu/compare/xrtsp-v0.4.0...xrtsp-v0.4.1) - 2026-12-25

### Other

- *(log)* complete cross-task trace_id spans across webrtc/rtsp/srt/moq/hls and drop legacy log deps
- *(rtp,rtsp)* extract stateless zero-copy xrtp crate, drop bytesio from xrtsp, and add RTSP AV1 support

## [0.4.0](https://github.com/harlanc/xiu/compare/xrtsp-v0.3.2...xrtsp-v0.4.0) - 2026-12-06

### Added

- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges
- *(rtsp)* implement zero-copy RTP/RTSP hub integration and cross-protocol passthrough

### Fixed

- *(rtp_aac)* fix rtp seq_number overflow of the audio stream
- *(rtp_h264)* solve rtsp adding overflow issue
- fix cargo clippy --fix --allow-dirty --allow-no-vcs warnings
- fix RTSP remux to RTMP error
- fix error that xiu cannot receive RTSP stream published by gstreamer #135
- fix cargo build warnings and cargo clippy --fix --allow-dirty --allow-no-vcs warnings; update config.toml which will be copied to docker image; Adjusting the release process.
- fix UT

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(core,codec)* unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- *(release)* prepare v0.14.0
- remove deprecated calls ([#186](https://github.com/harlanc/xiu/pull/186))
- log ports from listeners' local addrs ([#189](https://github.com/harlanc/xiu/pull/189))
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- rtsp udp remote address fix
- update crate version for new release v0.13.0
- support rtsp client
- Implement Authorization header support for WebRTC
- update changelogs and project files for new release
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- Fix the issue that stopping the playback of RTSP stream leads to push(publish) failure
- Merge remote-tracking branch 'origin/master' into add_new_http_apis
- Add two new HTTP-APIs to query more detailed statistic data of streams
- during use ffmpeg to push stream to server, occur this error.
- CHANGELOG update
- refactor api_kick_off_client of streamhub to simplify the process; rename struct name
- release auth
- remove no used codes
- extract http mod into common library; support WebRTC/RTSP auth
- support auth for RTMP/HTTP-FLV/HLS
- xiu new release v0.10.0
- Fix 77  ([#83](https://github.com/harlanc/xiu/pull/83))
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- Implement new feature :WebRTC(Whip/Whep) ([#57](https://github.com/harlanc/xiu/pull/57))
- add rtsp library license
- update rtsp package name
- update release cargo project files
- add makefile;do some fix
- cargo clippy --fix --allow-dirty --allow-no-vcs
- rtsp->rtmp
- Split the channel module into a library to support multiple input protocols; support RTSP
- refactor
- add sdp parser and rtsp transport parser

## [0.3.2] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- feat(rtsp): implement zero-copy RTP/RTSP hub integration and cross-protocol passthrough

## [0.3.1] - 2026-10-17
- remove deprecated calls (#186)
- log ports from listeners' local addrs (#189)
- Pr/versions (#184)
- fix(rtp_aac): fix rtp seq_number overflow of the audio stream
- fix(rtp_h264): solve rtsp adding overflow issue
- ignore lint warning:non_local_definitions
- rtsp udp remote address fix


## [0.3.0] - 2021-08-11
- Support Rtsp pull client.

## [0.2.3] - 2021-05-18
- Reference bytesio v0.3.3.

## [0.2.2] - 2021-03-15
- Upgrade failure library.
- Some changes for statistics feature.
- Fix publishing RTSP stream error caused by network.
- Fix the issue that stopping the playback of RTSP stream leads to push(publish) failure.

## [0.2.1] - 2021-02-29
- Reference the new version streamhub library.

## [0.2.0]
- Support auth.

## [0.1.3]
- Remove no used "\n" for error message.
- Receive and process sub event result.

## [0.1.2]
- Reference streamhub new version v0.1.2.

## [0.1.0]
- Support subscribe/publish RTSP stream
- Support transfer from RTSP to RTMP/HTTP-FLV/HLS.






