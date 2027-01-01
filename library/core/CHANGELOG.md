# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.3.2](https://github.com/harlanc/xiu/compare/xiu-core-v0.3.1...xiu-core-v0.3.2) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.3.1](https://github.com/harlanc/xiu/compare/xiu-core-v0.3.0...xiu-core-v0.3.1) - 2027-01-01

### Fixed

- harden coalesced ring reads, GOP eviction, RTSP-UDP, SRT DropReq, and WHIP mux capacity

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- add configurable runtime/merged-write, GOP ring eviction, and SRT/WHEP/MoQ memory tuning
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.3.0](https://github.com/harlanc/xiu/compare/xiu-core-v0.2.0...xiu-core-v0.3.0) - 2026-12-25

### Added

- *(xiu,log)* replace env_logger_extend with non-blocking tracing, hot-reload /api/log, and trace_id spans across core/rtmp/httpflv

## [0.2.0](https://github.com/harlanc/xiu/compare/xiu-core-v0.1.1...xiu-core-v0.2.0) - 2026-12-06

### Added

- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges
- *(rtmp,hls,core)* implement RTMP play/relay writev and dual-mode HLS
- *(core,rtmp,httpflv)* implement microkernel and RTMP-to-HTTP-FLV slice

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(core,codec)* unify stateless codec helpers in xiu-codec and refine core LOC guardrail

## [0.1.1] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- feat(rtmp,hls,core): implement RTMP play/relay writev and dual-mode HLS
- feat(core,rtmp,httpflv): implement microkernel and RTMP-to-HTTP-FLV slice
