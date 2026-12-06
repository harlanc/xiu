# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.4.0](https://github.com/harlanc/xiu/compare/bytesio-v0.3.6...bytesio-v0.4.0) - 2026-12-06

### Added

- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API

### Fixed

- fix cargo clippy --fix --allow-dirty --allow-no-vcs warnings
- fix RTMP publish single AAC from ffmpeg client.
- rtmp: improve code
- rtmp: read timeout #67
- fix bug : when publisher disconnected abnormal,we should process this case to unpublish to channels and release resources.

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(release)* prepare v0.14.0
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- update crate version for new release v0.13.0
- support rtsp client
- update changelogs and project files for new release
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- xiu new release v0.10.0
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- update release cargo project files
- add makefile;do some fix
- cargo clippy --fix --allow-dirty --allow-no-vcs
- rtsp->rtmp
- Split the channel module into a library to support multiple input protocols; support RTSP
- [release] release xiu 0.5.0
- support audio and video information statistics
- add bit reader and bit wirter
- manual modification for cargo clippy --fix
- cargo clippy --fix  with cargo 1.67.0 (8ecd4f20a 2023-01-10)
- Automatically fix the clippy lints
- publish bytesio v0.1.27
- refactor handshake mod
- update bytesio version for publish
- update library name

## [0.3.6] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API

## [0.3.5] - 2026-10-17
- Pr/versions (#184)
- ignore lint warning:non_local_definitions


## [0.3.4] - 2021-08-11
- Add new function new_udpio_pair for RTSP protocol.

## [0.3.3] - 2021-05-18
- Support localhost domain.

## [0.3.2] - 2021-03-15
- Upgrade failure library.

## [0.3.1]
- Remove no used "\n" for error message.
- Fix read timeout for UDP/TCP IO.
  
## [0.3.0]
- Support Udp.

## [0.2.0]
- Add bits reader and writer.

## [0.1.27]
- Add functions.









