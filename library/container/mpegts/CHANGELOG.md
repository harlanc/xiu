# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.3.5](https://github.com/harlanc/xiu/compare/xmpegts-v0.3.4...xmpegts-v0.3.5) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.3.4](https://github.com/harlanc/xiu/compare/xmpegts-v0.3.3...xmpegts-v0.3.4) - 2027-01-01

### Other

- add Criterion microbenchmark suites and protocol load probe examples
- Merge pull request #212 from harlanc/refactor
- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.3.3](https://github.com/harlanc/xiu/compare/xmpegts-v0.3.2...xmpegts-v0.3.3) - 2026-12-25

### Other

- *(mpegts,flv)* migrate container layer to zero-copy bytes and drop bytesio/byteorder deps

## [0.3.2](https://github.com/harlanc/xiu/compare/xmpegts-v0.3.1...xmpegts-v0.3.2) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.3.1](https://github.com/harlanc/xiu/compare/xmpegts-v0.3.0...xmpegts-v0.3.1) - 2026-12-15

### Other

- update Cargo.toml dependencies

## [0.3.0](https://github.com/harlanc/xiu/compare/xmpegts-v0.2.6...xmpegts-v0.3.0) - 2026-12-06

### Added

- *(codec,mpegts,hls)* implement bitstream helpers, H.265 muxing, and TsDemuxer
- *(xiu,core,rtmp,rtsp)* implement legacy cleanup, v2 config, and non-blocking management API

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(release)* prepare v0.14.0
- Pr/versions ([#184](https://github.com/harlanc/xiu/pull/184))
- ignore lint warning:non_local_definitions
- update crate version for new release v0.13.0
- update changelogs and project files for new release
- update crate versions and CHANGELOGs
- upgrade the failure library from v0.1.1 to v0.1.8
- xiu new release v0.10.0
- Fix 71 ([#72](https://github.com/harlanc/xiu/pull/72))
- Implement new feature :WebRTC(Whip/Whep) ([#57](https://github.com/harlanc/xiu/pull/57))
- update release cargo project files
- add makefile;do some fix
- rtsp->rtmp
- Split the channel module into a library to support multiple input protocols; support RTSP
- [release] release xiu 0.5.0
- support audio and video information statistics
- manual modification for cargo clippy --fix
- cargo clippy --fix  with cargo 1.67.0 (8ecd4f20a 2023-01-10)
- update versions and README
- Merge remote-tracking branch 'origin/master' into dev
- Update README
- Automatically fix the clippy lints

## [0.2.6] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(codec,mpegts,hls): implement bitstream helpers, H.265 muxing, and TsDemuxer
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API

## [0.2.5] - 2026-10-17
- Pr/versions (#184)
- ignore lint warning:non_local_definitions


## [0.2.4] - 2021-08-11
- Reference bytesio v0.3.4.

## [0.2.3] - 2021-05-18
- Reference bytesio v0.3.3.

## [0.2.2] - 2021-03-15
- Upgrade failure library.

## [0.2.1] 
- Remove no used "\n" for error message.
  
## [0.2.0]
- Reference bytesio v0.3.0.

## [0.1.1]
- Refactor codes.

## [0.1.0] 
- Fix the error chain.
- Remove compile warnings.
  
## [0.0.2]
- Remove no used dependences.

## [0.0.1]
- Support mux H264/AAC data to ts format.












