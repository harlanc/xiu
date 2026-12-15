//! RFC 9000 §16 62-bit QUIC Variable-Length Integer codec and zero-copy buffer cursors.

use bytes::{BufMut, BytesMut};

use crate::error::MoqError;

/// Maximum value representable by a 62-bit QUIC variable-length integer (`2^62 - 1`).
pub const MAX_VARINT: u64 = (1u64 << 62) - 1;

/// Returns the encoded byte width (`1`, `2`, `4`, or `8`) for `val`.
#[inline]
pub const fn varint_len(val: u64) -> Result<usize, MoqError> {
    if val < (1u64 << 6) {
        Ok(1)
    } else if val < (1u64 << 14) {
        Ok(2)
    } else if val < (1u64 << 30) {
        Ok(4)
    } else if val <= MAX_VARINT {
        Ok(8)
    } else {
        Err(MoqError::VarintOutOfRange(val))
    }
}

/// Appends `val` as a minimal-width RFC 9000 QUIC varint into `buf`, returning bytes written.
#[inline]
pub fn encode_varint<B: BufMut>(val: u64, buf: &mut B) -> Result<usize, MoqError> {
    let width = varint_len(val)?;
    match width {
        1 => buf.put_u8(val as u8),
        2 => buf.put_u16(0x4000 | (val as u16)),
        4 => buf.put_u32(0x8000_0000 | (val as u32)),
        8 => buf.put_u64(0xC000_0000_0000_0000 | val),
        _ => unreachable!(),
    }
    Ok(width)
}

/// Decodes a QUIC varint from the front of `data`, returning `(value, bytes_consumed)`.
/// Accepts both minimal and non-minimal encodings per RFC 9000 §16.
#[inline]
pub fn decode_varint(data: &[u8]) -> Result<(u64, usize), MoqError> {
    let &first = data.first().ok_or(MoqError::UnexpectedEof)?;
    let width = 1usize << (first >> 6);
    if data.len() < width {
        return Err(MoqError::UnexpectedEof);
    }
    let mut val = u64::from(first & 0x3F);
    for &b in &data[1..width] {
        val = (val << 8) | u64::from(b);
    }
    Ok((val, width))
}

/// Zero-copy Sans-IO slice reader for `moqt-22` frames and properties.
#[derive(Clone, Copy, Debug)]
pub struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    #[inline]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    #[inline]
    pub const fn position(&self) -> usize {
        self.pos
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }

    #[inline]
    pub fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    #[inline]
    pub fn finish_exact(&self) -> Result<(), MoqError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(MoqError::TrailingBytes(self.remaining()))
        }
    }

    #[inline]
    pub fn read_u8(&mut self) -> Result<u8, MoqError> {
        let &b = self.data.get(self.pos).ok_or(MoqError::UnexpectedEof)?;
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    pub fn read_bool(&mut self) -> Result<bool, MoqError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(MoqError::protocol_violation("boolean byte must be 0 or 1")),
        }
    }

    #[inline]
    pub fn read_u16_be(&mut self) -> Result<u16, MoqError> {
        let s = self.read_slice(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }

    #[inline]
    pub fn read_varint(&mut self) -> Result<u64, MoqError> {
        let (val, used) = decode_varint(self.rest())?;
        self.pos += used;
        Ok(val)
    }

    #[inline]
    pub fn read_slice(&mut self, len: usize) -> Result<&'a [u8], MoqError> {
        if len > self.remaining() {
            return Err(MoqError::UnexpectedEof);
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.data[start..self.pos])
    }

    #[inline]
    pub fn read_sub(&mut self, len: usize) -> Result<Self, MoqError> {
        Ok(Self::new(self.read_slice(len)?))
    }

    #[inline]
    pub fn read_varint_bytes(&mut self) -> Result<&'a [u8], MoqError> {
        let raw_len = self.read_varint()?;
        let len = usize::try_from(raw_len)
            .map_err(|_| MoqError::protocol_violation("length overflows usize"))?;
        self.read_slice(len)
    }

    #[inline]
    pub fn read_varint_str(&mut self) -> Result<&'a str, MoqError> {
        let bytes = self.read_varint_bytes()?;
        std::str::from_utf8(bytes).map_err(|_| MoqError::InvalidUtf8)
    }
}

/// Sans-IO encoder appending `moqt-22` primitives into a `BytesMut`.
pub struct Encoder<'a> {
    buf: &'a mut BytesMut,
}

impl<'a> Encoder<'a> {
    #[inline]
    pub fn new(buf: &'a mut BytesMut) -> Self {
        Self { buf }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline]
    pub fn write_u8(&mut self, val: u8) {
        self.buf.put_u8(val);
    }

    #[inline]
    pub fn write_bool(&mut self, val: bool) {
        self.buf.put_u8(u8::from(val));
    }

    #[inline]
    pub fn write_u16_be(&mut self, val: u16) {
        self.buf.put_u16(val);
    }

    #[inline]
    pub fn write_varint(&mut self, val: u64) -> Result<usize, MoqError> {
        encode_varint(val, self.buf)
    }

    #[inline]
    pub fn write_slice(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn write_varint_bytes(&mut self, data: &[u8]) -> Result<(), MoqError> {
        self.write_varint(data.len() as u64)?;
        self.write_slice(data);
        Ok(())
    }

    #[inline]
    pub fn write_varint_str(&mut self, s: &str) -> Result<(), MoqError> {
        self.write_varint_bytes(s.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc9000_varint_boundaries_and_golden_vectors() {
        // RFC 9000 Appendix A.1 sample vectors + exact 1/2/4/8-byte boundaries
        let vectors: &[(u64, &[u8])] = &[
            (0, &[0x00]),
            (37, &[0x25]),
            (63, &[0x3F]),
            (64, &[0x40, 0x40]),
            (15_293, &[0x7B, 0xBD]),
            (16_383, &[0x7F, 0xFF]),
            (16_384, &[0x80, 0x00, 0x40, 0x00]),
            (494_878_333, &[0x9D, 0x7F, 0x3E, 0x7D]),
            (1_073_741_823, &[0xBF, 0xFF, 0xFF, 0xFF]),
            (
                1_073_741_824,
                &[0xC0, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00],
            ),
            (
                151_288_809_941_952_652,
                &[0xC2, 0x19, 0x7C, 0x5E, 0xFF, 0x14, 0xE8, 0x8C],
            ),
            (
                MAX_VARINT,
                &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
            ),
        ];

        for &(val, expected) in vectors {
            assert_eq!(varint_len(val), Ok(expected.len()));
            let mut buf = BytesMut::new();
            assert_eq!(encode_varint(val, &mut buf), Ok(expected.len()));
            assert_eq!(buf.as_ref(), expected);
            assert_eq!(decode_varint(&buf), Ok((val, expected.len())));

            // Truncated by 1 byte must return UnexpectedEof
            assert_eq!(
                decode_varint(&expected[..expected.len() - 1]),
                Err(MoqError::UnexpectedEof)
            );
        }

        // RFC 9000 Appendix A.1 non-minimal 2-byte encoding of 37 (`0x40 0x25`)
        assert_eq!(decode_varint(&[0x40, 0x25]), Ok((37, 2)));

        // Out-of-range (>= 2^62) must reject without panicking
        let mut buf = BytesMut::new();
        for bad in [MAX_VARINT + 1, 1u64 << 63, u64::MAX] {
            assert_eq!(varint_len(bad), Err(MoqError::VarintOutOfRange(bad)));
            assert_eq!(
                encode_varint(bad, &mut buf),
                Err(MoqError::VarintOutOfRange(bad))
            );
        }
        assert!(buf.is_empty());
    }
}
