# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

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







