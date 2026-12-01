# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/)
and this project adheres to [Semantic Versioning](http://semver.org/).

<!-- next-header -->

## [Unreleased] - ReleaseDate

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



