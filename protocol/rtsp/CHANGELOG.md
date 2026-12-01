# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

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






