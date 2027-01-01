# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.2.2](https://github.com/harlanc/xiu/compare/xiu-codec-v0.2.1...xiu-codec-v0.2.2) - 2027-01-01

### Other

- expand workspace coverage across streaming protocols, media formats and service lifecycle

## [0.2.1](https://github.com/harlanc/xiu/compare/xiu-codec-v0.2.0...xiu-codec-v0.2.1) - 2027-01-01

### Other

- *(release)* sync docs, author email, release checklist, and skip redundant release-plz PR

## [0.2.0](https://github.com/harlanc/xiu/compare/xiu-codec-v0.1.1...xiu-codec-v0.2.0) - 2026-12-06

### Added

- *(rtmp,httpflv,hls,webrtc)* implement Enhanced RTMP v1/v2 and end-to-end AV1/Opus interop
- *(codec,fmp4)* parse real HEVC SPS for hvcC, add RFC 6381 helpers, and implement stateless xfmp4
- *(codec,mpegts,hls)* implement bitstream helpers, H.265 muxing, and TsDemuxer
- *(webrtc,codec,core)* implement WHIP/WHEP hub integration and on-demand audio bridges

### Fixed

- fix parse H264 sps panic

### Other

- *(release)* unify workspace manifests and migrate to release-plz
- *(release)* prepare v0.15.0
- *(release)* prepare manifests, scripts, and docs for v0.15.0
- *(core,codec)* unify stateless codec helpers in xiu-codec and refine core LOC guardrail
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
- H264 cargo.toml
- [release] release xiu 0.5.0
- support audio and video information statistics

## [0.1.1] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(codec,mpegts,hls): implement bitstream helpers, H.265 muxing, and TsDemuxer
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
