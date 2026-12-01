# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.4.7] - 2026-12-01
- chore(release): prepare manifests, scripts, and docs for v0.15.0
- feat(xiu,core,rtmp,rtsp): implement legacy cleanup, v2 config, and non-blocking management API
- feat(webrtc,codec,core): implement WHIP/WHEP hub integration and on-demand audio bridges
- refactor(core,codec): unify stateless codec helpers in xiu-codec and refine core LOC guardrail
- feat(rtmp,hls,core): implement RTMP play/relay writev and dual-mode HLS
- feat(core,rtmp,httpflv): implement microkernel and RTMP-to-HTTP-FLV slice

## [0.4.6] - 2026-10-17
- log ports from listeners' local addrs (#189)
- Pr/versions (#184)
- ignore lint warning:non_local_definitions


## [0.4.5] - 2021-08-11
- some refactor work.

## [0.4.4] - 2021-05-18
- fix RTMP publish single AAC from ffmpeg client.

## [0.4.3] - 2021-03-15
- Upgrade failure library.
- Support querying more detailed statistic data.

## [0.4.2] - 2021-02-28
- Refactor: remove the dependency of HTTP-FLV on RTMP.

## [0.4.1]
- Fix RTMP build error.

## [0.4.0]
- Support auth.

## [0.3.3]
- Replace hyper HTTP library with axum.
- Fix bug: when http connection is disconnected , don't need to retry.
- Receive and process sub event result.

## [0.3.2]
- Reference streamhub new version v0.1.2.

## [0.3.0]
- Reference bytesio v0.3.0.
- Do some refactoring.

## [0.2.1]
- Reference xflv new version v0.2.1.
- Reference rtmp new version v0.3.1.

## [0.2.0]
- Support stream status notify using HTTP.

## [0.1.1]
- Change the listening port type.

## [0.1.0]
- Reference flv v0.1.0/rtmp v0.1.0

## [0.0.3]
- Reference rtmp v0.0.8

## [0.0.2]
- Some improvements.

## [0.0.1]
- Support remux RTMP stream to httpflv stream.