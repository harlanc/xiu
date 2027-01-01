# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.2.5](https://github.com/harlanc/xiu/compare/xsrt-v0.2.4...xsrt-v0.2.5) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.2.4](https://github.com/harlanc/xiu/compare/xsrt-v0.2.3...xsrt-v0.2.4) - 2027-01-01

### Fixed

- *(srt)* grow sender ring lazily up to flow window and refine README/chart
- harden coalesced ring reads, GOP eviction, RTSP-UDP, SRT DropReq, and WHIP mux capacity

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- add configurable runtime/merged-write, GOP ring eviction, and SRT/WHEP/MoQ memory tuning
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.2.3](https://github.com/harlanc/xiu/compare/xsrt-v0.2.2...xsrt-v0.2.3) - 2026-12-25

### Other

- *(mpegts,flv)* migrate container layer to zero-copy bytes and drop bytesio/byteorder deps
- *(log)* complete cross-task trace_id spans across webrtc/rtsp/srt/moq/hls and drop legacy log deps

## [0.2.2](https://github.com/harlanc/xiu/compare/xsrt-v0.2.1...xsrt-v0.2.2) - 2026-12-15

### Other

- updated the following local packages: httpflv, xmpegts

## [0.2.1](https://github.com/harlanc/xiu/compare/xsrt-v0.2.0...xsrt-v0.2.1) - 2026-12-15

### Other

- updated the following local packages: httpflv, xmpegts

## [0.2.0](https://github.com/harlanc/xiu/compare/xsrt-v0.1.1...xsrt-v0.2.0) - 2026-12-06

### Added

- *(xiu,srt)* integrate SRT listener, fail-fast UDP pre-bind, and 4x6=24 E2E matrix
- *(srt)* implement Live ARQ transport, SrtConnection, Hub sessions, and srt_probe
- *(srt)* implement Sans-IO packets, symmetric HSv5 handshake, StreamID, and AES-CTR crypto

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0

## [0.1.1] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,srt): integrate SRT listener, fail-fast UDP pre-bind, and 4x6=24 E2E matrix
- feat(srt): implement Live ARQ transport, SrtConnection, Hub sessions, and srt_probe
- feat(srt): implement Sans-IO packets, symmetric HSv5 handshake, StreamID, and AES-CTR crypto
