# xrtp

Stateless zero-copy RTP/RTCP transport protocol library for [`xiu`](https://github.com/harlanc/xiu), shared across `xrtsp` and `xwebrtc`:

- Re-exports `rtc-rtp` (`RtpHeader`, `RtpPacket`) and `rtc-rtcp` wire codecs.
- Provides `RtpPiece` for zero-copy RTSP TCP `writev` (`VectoredPacketQueue`), UDP datagram emission, and zero-copy WebRTC `RtpPacket` conversion.
- Implements unified `MediaFrame <-> RTP` packetizers and depacketizers for H.264 (RFC 6184), H.265 (RFC 7798), AV1 (RFC 9628 / AOM v1.0), AAC (`AAC-hbr`, RFC 3640), Opus (RFC 7587), and G.711 (`PCMA` / `PCMU`).
- Implements `RtcpStatsTracker` (RFC 3550 Appendix A.1 sequence wrap-around, packet loss, and interarrival jitter tracking) producing `rtc_rtcp::ReceiverReport` and `Goodbye`.
