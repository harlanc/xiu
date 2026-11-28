pub mod define;
pub mod errors;
pub mod rtcp;
pub mod rtp_aac;
pub mod rtp_h264;
pub mod rtp_h265;
pub mod rtp_header;
pub mod utils;

use byteorder::BigEndian;
use bytes::{BufMut, Bytes, BytesMut};
use bytesio::bytes_errors::{BytesReadError, BytesWriteError};
use bytesio::bytes_reader::BytesReader;
use bytesio::bytes_writer::BytesWriter;
use rtp_header::RtpHeader;
use smallvec::SmallVec;
use xiu_core::io::VectoredPacketQueue;

use self::define::RTP_FIXED_HEADER_LEN;
use self::errors::UnPackerError;
use self::utils::{Marshal, Unmarshal};

/// Zero-copy RTP packet backed by `Bytes` slices.
#[derive(Debug, Clone, Default)]
pub struct RtpPacket {
    pub header: RtpHeader,
    pub header_extension_profile: u16,
    pub header_extension_length: u16,
    pub header_extension_payload: Bytes,
    pub payload: Bytes,
    pub padding: Bytes,
}

impl RtpPacket {
    pub fn new(header: RtpHeader) -> Self {
        Self {
            header,
            ..Default::default()
        }
    }

    /// Zero-copy parse of a raw RTP datagram / interleaved frame into `RtpPacket`.
    pub fn parse(raw: Bytes) -> Result<Self, UnPackerError> {
        if raw.len() < RTP_FIXED_HEADER_LEN {
            return Err(UnPackerError::malformed("rtp packet shorter than 12 bytes"));
        }
        let b0 = raw[0];
        let version = b0 >> 6;
        if version != 2 {
            return Err(UnPackerError::malformed("unsupported rtp version"));
        }
        let padding_flag = (b0 >> 5) & 0x01;
        let extension_flag = (b0 >> 4) & 0x01;
        let cc = b0 & 0x0F;

        let b1 = raw[1];
        let marker = b1 >> 7;
        let payload_type = b1 & 0x7F;
        let seq_number = u16::from_be_bytes([raw[2], raw[3]]);
        let timestamp = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let ssrc = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);

        let mut pos = RTP_FIXED_HEADER_LEN;
        let csrc_bytes = (cc as usize) * 4;
        if raw.len() < pos + csrc_bytes {
            return Err(UnPackerError::malformed("truncated rtp csrc list"));
        }
        let mut csrcs = Vec::with_capacity(cc as usize);
        for _ in 0..cc {
            csrcs.push(u32::from_be_bytes([
                raw[pos],
                raw[pos + 1],
                raw[pos + 2],
                raw[pos + 3],
            ]));
            pos += 4;
        }

        let mut header_extension_profile = 0;
        let mut header_extension_length = 0;
        let mut header_extension_payload = Bytes::new();
        if extension_flag == 1 {
            if raw.len() < pos + 4 {
                return Err(UnPackerError::malformed("truncated rtp header extension"));
            }
            header_extension_profile = u16::from_be_bytes([raw[pos], raw[pos + 1]]);
            header_extension_length = u16::from_be_bytes([raw[pos + 2], raw[pos + 3]]);
            pos += 4;
            let ext_bytes = (header_extension_length as usize) * 4;
            if raw.len() < pos + ext_bytes {
                return Err(UnPackerError::malformed("truncated rtp extension payload"));
            }
            header_extension_payload = raw.slice(pos..pos + ext_bytes);
            pos += ext_bytes;
        }

        let mut end = raw.len();
        let mut padding = Bytes::new();
        if padding_flag == 1 {
            if end <= pos {
                return Err(UnPackerError::malformed("missing rtp padding length byte"));
            }
            let pad_len = raw[end - 1] as usize;
            if pad_len == 0 || end - pos < pad_len {
                return Err(UnPackerError::malformed("invalid rtp padding length"));
            }
            padding = raw.slice(end - pad_len..end);
            end -= pad_len;
        }

        Ok(Self {
            header: RtpHeader {
                version,
                padding_flag,
                extension_flag,
                cc,
                marker,
                payload_type,
                seq_number,
                timestamp,
                ssrc,
                csrcs,
            },
            header_extension_profile,
            header_extension_length,
            header_extension_payload,
            payload: raw.slice(pos..end),
            padding,
        })
    }
}

impl Unmarshal<&mut BytesReader, Result<Self, BytesReadError>> for RtpPacket {
    fn unmarshal(reader: &mut BytesReader) -> Result<Self, BytesReadError>
    where
        Self: Sized,
    {
        let header = RtpHeader::unmarshal(reader)?;
        let mut header_extension_profile = 0;
        let mut header_extension_length = 0;
        let mut header_extension_payload = Bytes::new();

        if header.extension_flag == 1 {
            header_extension_profile = reader.read_u16::<BigEndian>()?;
            header_extension_length = reader.read_u16::<BigEndian>()?;
            header_extension_payload = reader
                .read_bytes(4 * header_extension_length as usize)?
                .freeze();
        }

        let (payload, padding) = if header.padding_flag == 1 {
            let padding_length = reader.get(reader.len().saturating_sub(1))? as usize;
            let payload_len = reader.len().saturating_sub(padding_length);
            let p = reader.read_bytes(payload_len)?.freeze();
            let pad = reader.read_bytes(padding_length)?.freeze();
            (p, pad)
        } else {
            (reader.extract_remaining_bytes().freeze(), Bytes::new())
        };

        Ok(Self {
            header,
            header_extension_profile,
            header_extension_length,
            header_extension_payload,
            payload,
            padding,
        })
    }
}

impl Marshal<Result<BytesMut, BytesWriteError>> for RtpPacket {
    fn marshal(&self) -> Result<BytesMut, BytesWriteError> {
        let mut writer = BytesWriter::new();
        let header_bytesmut = self.header.marshal()?;
        writer.write(&header_bytesmut[..])?;
        if self.header.extension_flag == 1 {
            writer.write_u16::<BigEndian>(self.header_extension_profile)?;
            writer.write_u16::<BigEndian>(self.header_extension_length)?;
            writer.write(&self.header_extension_payload[..])?;
        }
        writer.write(&self.payload[..])?;
        if self.header.padding_flag == 1 {
            writer.write(&self.padding[..])?;
        }
        Ok(writer.extract_current_bytes())
    }
}

/// Outgoing zero-copy RTP fragment: tiny stack header + zero-copy `Bytes` payload slice.
#[derive(Debug, Clone)]
pub struct RtpPiece {
    pub header: RtpHeader,
    pub prefix: SmallVec<[u8; 4]>,
    pub payload: Bytes,
}

impl RtpPiece {
    #[inline]
    pub fn rtp_len(&self) -> usize {
        RTP_FIXED_HEADER_LEN + self.prefix.len() + self.payload.len()
    }

    /// Enqueues the 4-byte RTSP `$` interleaved header + 12-byte RTP header + codec prefix
    /// alongside the zero-copy `payload` slice into `VectoredPacketQueue` (`writev`).
    #[inline]
    pub fn enqueue_tcp_interleaved(&self, channel_id: u8, queue: &mut VectoredPacketQueue) {
        let rtp_len = self.rtp_len();
        debug_assert!(rtp_len <= u16::MAX as usize);
        let hdr_total = 4 + RTP_FIXED_HEADER_LEN + self.prefix.len();
        let mut hdr = [0u8; 24];
        hdr[0] = 0x24;
        hdr[1] = channel_id;
        hdr[2..4].copy_from_slice(&(rtp_len as u16).to_be_bytes());
        self.header.write_fixed_12(&mut hdr[4..16]);
        hdr[16..hdr_total].copy_from_slice(&self.prefix);
        queue.push(Bytes::copy_from_slice(&hdr[..hdr_total]));
        queue.push(self.payload.clone());
    }

    /// Writes a contiguous UDP RTP datagram into a reusable scratch buffer.
    #[inline]
    pub fn write_udp_datagram(&self, dst: &mut Vec<u8>) {
        dst.clear();
        dst.reserve(self.rtp_len());
        let mut fixed = [0u8; 12];
        self.header.write_fixed_12(&mut fixed);
        dst.extend_from_slice(&fixed);
        dst.extend_from_slice(&self.prefix);
        dst.extend_from_slice(&self.payload);
    }

    /// Materializes a standalone `Bytes` RTP packet (useful for unit tests and WebRTC).
    pub fn to_rtp_bytes(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(self.rtp_len());
        let mut fixed = [0u8; 12];
        self.header.write_fixed_12(&mut fixed);
        buf.put_slice(&fixed);
        buf.put_slice(&self.prefix);
        buf.put_slice(&self.payload);
        buf.freeze()
    }
}
