# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.3.2](https://github.com/harlanc/xiu/compare/commonlib-v0.3.1...commonlib-v0.3.2) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.3.1](https://github.com/harlanc/xiu/compare/commonlib-v0.3.0...commonlib-v0.3.1) - 2027-01-01

### Fixed

- *(common)* parse RTSP URIs with an IPv6 host

### Other

- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.3.0](https://github.com/harlanc/xiu/compare/commonlib-v0.2.0...commonlib-v0.3.0) - 2026-12-25

### Added

- *(xiu,log)* replace env_logger_extend with non-blocking tracing, hot-reload /api/log, and trace_id spans across core/rtmp/httpflv

### Other

- *(mpegts,flv)* migrate container layer to zero-copy bytes and drop bytesio/byteorder deps

## [0.2.0](https://github.com/harlanc/xiu/compare/commonlib-v0.1.4...commonlib-v0.2.0) - 2026-12-06

### Added

- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API

### Fixed

- fix cargo clippy --fix --allow-dirty --allow-no-vcs warnings

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(release)* prepare v0.14.0
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- update crate version for new release v0.13.0
- support rtsp client
- Implement Authorization header support for WebRTC
- Add optional push_password for simple authentication
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- edit README
- extract http mod into common library; support WebRTC/RTSP auth
- support auth for RTMP/HTTP-FLV/HLS

## [0.1.4] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API

## [0.1.3] - 2026-10-17
- Pr/versions (#184)
- ignore lint warning:non_local_definitions


## [0.1.2] - 2021-08-11
- Implement Authorization header support for WebRTC.
- Add get header for HttpResponse.

## [0.1.1] - 2021-03-15
- Upgrade failure library.

## [0.1.0]
- The first version including HTTP/auth logics.












