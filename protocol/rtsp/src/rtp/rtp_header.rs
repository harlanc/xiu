use byteorder::BigEndian;
use bytes::BytesMut;
use bytesio::bytes_errors::{BytesReadError, BytesWriteError};
use bytesio::bytes_reader::BytesReader;
use bytesio::bytes_writer::BytesWriter;

use super::utils::{Marshal, Unmarshal};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtpHeader {
    pub version: u8,        // 2 bits
    pub padding_flag: u8,   // 1 bit
    pub extension_flag: u8, // 1 bit
    pub cc: u8,             // 4 bits
    pub marker: u8,         // 1 bit
    pub payload_type: u8,   // 7 bits
    pub seq_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub csrcs: Vec<u32>,
}

impl RtpHeader {
    #[inline]
    pub fn fixed_len(&self) -> usize {
        12 + self.csrcs.len() * 4
    }

    /// Writes the 12-byte fixed RTP header (assuming no CSRCs) into `dst[..12]`.
    #[inline]
    pub fn write_fixed_12(&self, dst: &mut [u8]) {
        dst[0] = (self.version << 6)
            | (self.padding_flag << 5)
            | (self.extension_flag << 4)
            | (self.cc & 0x0F);
        dst[1] = (self.marker << 7) | (self.payload_type & 0x7F);
        dst[2..4].copy_from_slice(&self.seq_number.to_be_bytes());
        dst[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        dst[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
    }
}

impl Unmarshal<&mut BytesReader, Result<Self, BytesReadError>> for RtpHeader {
    fn unmarshal(reader: &mut BytesReader) -> Result<Self, BytesReadError>
    where
        Self: Sized,
    {
        let mut rtp_header = RtpHeader::default();
        let byte_1st: u8 = reader.read_u8()?;
        rtp_header.version = byte_1st >> 6;
        rtp_header.padding_flag = (byte_1st >> 5) & 0x01;
        rtp_header.extension_flag = (byte_1st >> 4) & 0x01;
        rtp_header.cc = byte_1st & 0x0F;

        let byte_2nd = reader.read_u8()?;
        rtp_header.marker = byte_2nd >> 7;
        rtp_header.payload_type = byte_2nd & 0x7F;
        rtp_header.seq_number = reader.read_u16::<BigEndian>()?;
        rtp_header.timestamp = reader.read_u32::<BigEndian>()?;
        rtp_header.ssrc = reader.read_u32::<BigEndian>()?;

        for _ in 0..rtp_header.cc {
            rtp_header.csrcs.push(reader.read_u32::<BigEndian>()?);
        }

        Ok(rtp_header)
    }
}

impl Marshal<Result<BytesMut, BytesWriteError>> for RtpHeader {
    fn marshal(&self) -> Result<BytesMut, BytesWriteError> {
        let mut writer = BytesWriter::default();
        let byte_1st: u8 = (self.version << 6)
            | (self.padding_flag << 5)
            | (self.extension_flag << 4)
            | (self.cc & 0x0F);
        writer.write_u8(byte_1st)?;
        let byte_2nd: u8 = (self.marker << 7) | (self.payload_type & 0x7F);
        writer.write_u8(byte_2nd)?;
        writer.write_u16::<BigEndian>(self.seq_number)?;
        writer.write_u32::<BigEndian>(self.timestamp)?;
        writer.write_u32::<BigEndian>(self.ssrc)?;
        for csrc in &self.csrcs {
            writer.write_u32::<BigEndian>(*csrc)?;
        }
        Ok(writer.extract_current_bytes())
    }
}
