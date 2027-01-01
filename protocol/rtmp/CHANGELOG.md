# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.8.2](https://github.com/harlanc/xiu/compare/rtmp-v0.8.1...rtmp-v0.8.2) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.8.1](https://github.com/harlanc/xiu/compare/rtmp-v0.8.0...rtmp-v0.8.1) - 2027-01-01

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- add configurable runtime/merged-write, GOP ring eviction, and SRT/WHEP/MoQ memory tuning
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.8.0](https://github.com/harlanc/xiu/compare/rtmp-v0.7.2...rtmp-v0.8.0) - 2026-12-25

### Added

- *(xiu,log)* replace env_logger_extend with non-blocking tracing, hot-reload /api/log, and trace_id spans across core/rtmp/httpflv

### Other

- *(rtmp,workspace)* migrate rtmp to native bytes, fix header framing, and retire bytesio/byteorder
- *(mpegts,flv)* migrate container layer to zero-copy bytes and drop bytesio/byteorder deps

## [0.7.2](https://github.com/harlanc/xiu/compare/rtmp-v0.7.1...rtmp-v0.7.2) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.7.1](https://github.com/harlanc/xiu/compare/rtmp-v0.7.0...rtmp-v0.7.1) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.7.0](https://github.com/harlanc/xiu/compare/rtmp-v0.6.7...rtmp-v0.7.0) - 2026-12-06

### Added

- *(rtmp,httpflv,hls,webrtc)* implement Enhanced RTMP v1/v2 and end-to-end AV1/Opus interop
- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges
- *(rtmp,hls,core)* implement RTMP play/relay writev and dual-mode HLS
- *(core,rtmp,httpflv)* implement microkernel and RTMP-to-HTTP-FLV slice
- add rtmp client session timeout option

### Fixed

- fix GOP cache memory leak for audio-only streams ([#191](https://github.com/harlanc/xiu/pull/191))
- rtmp server failing to connect when auth is configured
- fix RTMP publish single AAC from ffmpeg client.
- fix cargo build warnings and cargo clippy --fix --allow-dirty --allow-no-vcs warnings; update config.toml which will be copied to docker image; Adjusting the release process.
- fix composition time(CTS) decode and send buffer length msg encoder
- fix  gstreamer publish rtmp stream error #39
- fix client session pull and push RTMP streams error

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(core,codec)* unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- *(release)* prepare v0.14.0
- log ports from listeners' local addrs ([#189](https://github.com/harlanc/xiu/pull/189))
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- update crate version for new release v0.13.0
- support rtsp client
- Implement Authorization header support for WebRTC
- update changelogs and project files for new release
- update changelog
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- Add two new HTTP-APIs to query more detailed statistic data of streams
- CHANGELOG update
- add release github action
- move amf0 mod from RTMP to FLV and remove the dependency of HTTP-FLV on RTMP.
- release auth
- extract http mod into common library; support WebRTC/RTSP auth
- support auth for RTMP/HTTP-FLV/HLS
- xiu new release v0.10.0
- remove no used SPS/PPS; add rtp cache for whip
- some fix
- whip2rtmp
- coding for whip2rtmp
- sync codes from gb28181
- clear rtmp logs
- remove rtmp dump codes
- Fix 77  ([#83](https://github.com/harlanc/xiu/pull/83))
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- Implement new feature :WebRTC(Whip/Whep) ([#57](https://github.com/harlanc/xiu/pull/57))
- update release cargo project files
- add makefile;do some fix
- cargo clippy --fix --allow-dirty --allow-no-vcs
- rtsp->rtmp
- Merge branch 'master' into rtsp
- Split the channel module into a library to support multiple input protocols; support RTSP
- new release: xiu v0.6.1 xflv v0.2.1 rtmp v0.3.1 httpflv v0.2.1 hls v0.2.1
- README: fix cluster example
- README: fix single server example
- README: use Rust formatting code block
- release new version: xiu v0.6.0/rtmp v0.3.0 httpflv v0.2.0 hls v0.2.0
- cargo clippy --fix --allow-dirty --allow-no-vcs
- add a rtmp library example: pull rtmp stream and push rtmp stream
- impl kick off client
- parse stream name to get URL parameters
- cargo clippy --fix --allow-dirty
- implement  http notify feature
- generate notify info
- rename variable
- parse connect properties
- [release] release xiu 0.5.0
- remove no used logs
- [dev] support av statistics; refactor codes
- add app name and stream name for av statistic data
- rename json tag/values
- refactor
- support audio and video information statistics
- remove the redundant locks
- add gop number as a rtmp configuration; remove the redundant process of rtmp logic
- manual modification for cargo clippy --fix
- manual modification for cargo clippy --fix --allow-dirty with  rust: stable 1.55.0 and cargo 1.67.0 for RTMP
- cargo clippy --fix  with cargo 1.67.0 (8ecd4f20a 2023-01-10)
- update version
- update versions and README
- Merge remote-tracking branch 'origin/master' into dev
- add comments and do some fix
- Automatically fix the clippy lints

## [0.6.7] - 2026-12-01
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- feat(rtmp,hls,core): implement RTMP play/relay writev and dual-mode HLS
- feat(core,rtmp,httpflv): implement microkernel and RTMP-to-HTTP-FLV slice

## [0.6.6] - 2026-10-17
- log ports from listeners' local addrs (#189)
- fix GOP cache memory leak for audio-only streams (#191)
- Pr/versions (#184)
- ignore lint warning:non_local_definitions
- feat: add rtmp client session timeout option


## [0.6.5] - 2021-08-11
- Some refactor work. 

## [0.6.4] - 2021-05-18
- Fix: RTMP publish single AAC from ffmpeg client. 
- Fix: RTMP Auth failing due to empty string query string in packet.

## [0.6.3] - 2021-03-15
- Upgrade failure library.
- Support querying more detailed statistic data.

## [0.6.2] - 2021-02-29
- Move the amf0 mod to FLV library.

## [0.6.1]
- Fix RTMP build error.

## [0.6.0]
- Support auth.

## [0.5.0]
- Remove no used "\n" for error message.
- Receive and process sub event result.
- Fix RTMP chunk parse error.
- Fix RTMP chunks are uncompressed in packetizer mod.
- Fix err: when encountering an unknown RTMP message type, it should be skipped rather than returning an error.
- Support remuxing from WHIP to rtmp.

## [0.4.2]
- Reference streamhub new version v0.1.2.

## [0.4.0]
- Reference bytesio v0.3.0.
- Support transferring from rtsp to rtmp.
- Do some refactoring.

## [0.3.1]
- Fix error that cannot receive rtmp stream pushed from GStreamer.
- Reference xflv new version v0.2.1.
- Fix RTMP examples in README.

## [0.3.0]
- Support notify stream status.
- Add HTTP API to kickoff clients.
- Fix some client session bugs.

## [0.2.0]
- Support audio and video information statistics.

## [0.1.0]
- Update RTMP library version.

## [0.0.14]
- Fix handshake error.[#23]

## [0.0.13]
- Add introductions and example codes in doc

## [0.0.12]
- Fix overflow error.[#17]

## [0.0.9]
- Support cache GOP;
- Fix bugs;
- Refactor handshake mod;

## [0.0.8]
- Fix bugs;

## [0.0.7]
- Fix bugs;
- Add detail logs;
- Improve subscriber id;

## [0.0.6]
- Refactor some codes,update dependencies

## [0.0.5]
- Support complex handshake

## [0.0.4]
- Add timestamp for metadata 

## [0.0.3]
- Add amf0 functions 

## [0.0.2]
- Support rtmp relay pull and static push

## [0.0.1]
- Support rtmp pushlish and play



