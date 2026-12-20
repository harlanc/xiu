use crate::errors::RtpError;
use bytes::{BufMut, Bytes, BytesMut};
pub use rtc_rtp::{Header as RtpHeader, Packet as RtpPacket};
use rtc_shared::marshal::{Marshal, MarshalSize, Unmarshal};
use smallvec::SmallVec;
use std::sync::Arc;
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{AudioCodecConfig, MediaFrame, VideoCodecConfig};
use xiu_core::ring::GopRingBuffer;

pub const RTP_FIXED_HEADER_LEN: usize = 12;
/// Recommended WebRTC RTP payload ceiling (reserves room for RTP extensions, SRTP tag, DTLS/UDP/IPv6).
pub const WEBRTC_RTP_MAX_PAYLOAD: usize = 1188;
/// Default RTSP RTP payload ceiling (1400 MTU - 12B fixed RTP header).
pub const RTSP_RTP_MAX_PAYLOAD: usize = 1388;

pub(crate) struct RtpSeqGen {
    payload_type: u8,
    ssrc: u32,
    seq_number: u16,
}

impl RtpSeqGen {
    #[inline]
    pub(crate) fn new(payload_type: u8, ssrc: u32, init_seq: u16) -> Self {
        Self {
            payload_type,
            ssrc,
            seq_number: init_seq,
        }
    }

    #[inline]
    pub(crate) fn next_header(&mut self, timestamp: u32, marker: bool) -> RtpHeader {
        let seq = self.seq_number;
        self.seq_number = self.seq_number.wrapping_add(1);
        RtpHeader {
            version: 2,
            marker,
            payload_type: self.payload_type,
            sequence_number: seq,
            timestamp,
            ssrc: self.ssrc,
            ..Default::default()
        }
    }
}

/// Outbound zero-copy RTP fragment: stack-resident RTP header + short codec prefix + reference-counted `Bytes` slice.
#[derive(Debug, Clone)]
pub struct RtpPiece {
    pub header: RtpHeader,
    pub prefix: SmallVec<[u8; 6]>,
    pub payload: Bytes,
}

impl RtpPiece {
    #[inline]
    pub fn rtp_len(&self) -> usize {
        self.header.marshal_size() + self.prefix.len() + self.payload.len()
    }

    /// Enqueues an RTSP over TCP (`$` interleaved) RTP frame into `VectoredPacketQueue` (`writev`)
    /// by marshaling framing + RTP header + codec prefix on the stack and pushing `payload` zero-copy.
    #[inline]
    pub fn enqueue_tcp_interleaved(&self, channel_id: u8, queue: &mut VectoredPacketQueue) {
        let hdr_size = self.header.marshal_size();
        let rtp_len = hdr_size + self.prefix.len() + self.payload.len();
        debug_assert!(rtp_len <= u16::MAX as usize);
        let total_hdr = 4 + hdr_size + self.prefix.len();
        let mut stack_hdr = [0u8; 32];
        if total_hdr <= stack_hdr.len() {
            stack_hdr[0] = 0x24;
            stack_hdr[1] = channel_id;
            stack_hdr[2..4].copy_from_slice(&(rtp_len as u16).to_be_bytes());
            let _ = self.header.marshal_to(&mut stack_hdr[4..4 + hdr_size]);
            stack_hdr[4 + hdr_size..total_hdr].copy_from_slice(&self.prefix);
            queue.push(Bytes::copy_from_slice(&stack_hdr[..total_hdr]));
        } else {
            let mut dyn_hdr = vec![0u8; total_hdr];
            dyn_hdr[0] = 0x24;
            dyn_hdr[1] = channel_id;
            dyn_hdr[2..4].copy_from_slice(&(rtp_len as u16).to_be_bytes());
            let _ = self.header.marshal_to(&mut dyn_hdr[4..4 + hdr_size]);
            dyn_hdr[4 + hdr_size..total_hdr].copy_from_slice(&self.prefix);
            queue.push(Bytes::from(dyn_hdr));
        }
        if !self.payload.is_empty() {
            queue.push(self.payload.clone());
        }
    }

    /// Writes a contiguous UDP RTP datagram into a reusable buffer (0 steady-state heap allocations).
    #[inline]
    pub fn write_udp_datagram(&self, dst: &mut Vec<u8>) {
        let hdr_size = self.header.marshal_size();
        dst.clear();
        dst.reserve(hdr_size + self.prefix.len() + self.payload.len());
        dst.resize(hdr_size, 0);
        let _ = self.header.marshal_to(&mut dst[..hdr_size]);
        dst.extend_from_slice(&self.prefix);
        dst.extend_from_slice(&self.payload);
    }

    /// Converts into `rtc_rtp::Packet`, moving `payload` with 0 copies whenever `prefix` is empty.
    #[inline]
    pub fn into_rtc_packet(self) -> RtpPacket {
        let payload = if self.prefix.is_empty() {
            self.payload
        } else {
            let mut buf = BytesMut::with_capacity(self.prefix.len() + self.payload.len());
            buf.put_slice(&self.prefix);
            buf.put_slice(&self.payload);
            buf.freeze()
        };
        RtpPacket {
            header: self.header,
            payload,
        }
    }

    /// Materializes a standalone wire-encoded RTP packet as `Bytes`.
    pub fn to_rtp_bytes(&self) -> Bytes {
        let hdr_size = self.header.marshal_size();
        let mut buf = BytesMut::with_capacity(hdr_size + self.prefix.len() + self.payload.len());
        buf.resize(hdr_size, 0);
        let _ = self.header.marshal_to(&mut buf[..hdr_size]);
        buf.put_slice(&self.prefix);
        buf.put_slice(&self.payload);
        buf.freeze()
    }
}

/// Zero-copy parse of a wire RTP datagram or RTSP interleaved frame into `RtpPacket`.
#[inline]
pub fn parse_rtp_packet(mut raw: Bytes) -> Result<RtpPacket, RtpError> {
    if raw.len() >= RTP_FIXED_HEADER_LEN && (raw[0] & 0x20) != 0 && *raw.last().unwrap() == 0 {
        return Err(RtpError::Malformed("invalid zero rtp padding length"));
    }
    RtpPacket::unmarshal(&mut raw).map_err(RtpError::from)
}

#[derive(Debug)]
pub enum UnpackedItem {
    VideoConfig(VideoCodecConfig),
    AudioConfig(AudioCodecConfig),
    Frame(MediaFrame),
}

#[inline]
pub fn push_unpacked_to_ring<I: IntoIterator<Item = UnpackedItem>>(items: I, ring: &GopRingBuffer) {
    for item in items {
        match item {
            UnpackedItem::VideoConfig(cfg) => ring.set_video_config(cfg),
            UnpackedItem::AudioConfig(cfg) => ring.set_audio_config(cfg),
            UnpackedItem::Frame(frame) => ring.push(Arc::new(frame)),
        }
    }
}
