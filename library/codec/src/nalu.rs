//! Zero-copy NALU framing helpers (`Bytes::slice`).

use bytes::Bytes;
use smallvec::SmallVec;

/// Strips an optional leading Annex-B start code (`00 00 00 01` or `00 00 01`) in O(1) via `Bytes::slice`.
#[inline]
pub fn strip_annexb_prefix(nalu: Bytes) -> Bytes {
    if nalu.starts_with(&[0, 0, 0, 1]) {
        nalu.slice(4..)
    } else if nalu.starts_with(&[0, 0, 1]) {
        nalu.slice(3..)
    } else {
        nalu
    }
}

/// Zero-copy split of AVCC/HVCC length-prefixed NALUs into individual `Bytes` slices.
pub fn split_length_prefixed_nalus(body: &Bytes, len_size: usize) -> SmallVec<[Bytes; 4]> {
    let mut units = SmallVec::new();
    if !(1..=4).contains(&len_size) {
        return units;
    }
    let mut off = 0;
    while off + len_size <= body.len() {
        let mut nalu_len = 0usize;
        for &b in &body[off..off + len_size] {
            nalu_len = (nalu_len << 8) | (b as usize);
        }
        off += len_size;
        if nalu_len > body.len() - off {
            break;
        }
        if nalu_len > 0 {
            units.push(body.slice(off..off + nalu_len));
        }
        off += nalu_len;
    }
    units
}

#[inline]
fn find_annexb_3byte_code(buf: &[u8], mut pos: usize) -> Option<usize> {
    while pos + 3 <= buf.len() {
        if buf[pos + 2] != 0 {
            if buf[pos + 2] == 1 && buf[pos] == 0 && buf[pos + 1] == 0 {
                return Some(pos);
            }
            pos += 3;
        } else if buf[pos + 1] != 0 {
            pos += 2;
        } else {
            pos += 1;
        }
    }
    None
}

/// Zero-copy split of an Annex-B byte stream (`00 00 01` / `00 00 00 01`) into raw NALU `Bytes` slices.
///
/// When encountering `00 00 01`, at most one immediately preceding `0x00` byte is stripped as the
/// first byte of a 4-byte `00 00 00 01` start code, preserving legitimate trailing `0x00` bytes in
/// the previous NALU's RBSP.
pub fn split_annexb_nalus(data: &Bytes) -> SmallVec<[Bytes; 8]> {
    let mut units = SmallVec::new();
    let buf = data.as_ref();
    let Some(first) = find_annexb_3byte_code(buf, 0) else {
        return units;
    };
    let mut nalu_start = first + 3;
    while let Some(next) = find_annexb_3byte_code(buf, nalu_start) {
        let nalu_end = if next > nalu_start && buf[next - 1] == 0 {
            next - 1
        } else {
            next
        };
        if nalu_end > nalu_start {
            units.push(data.slice(nalu_start..nalu_end));
        }
        nalu_start = next + 3;
    }
    if nalu_start < buf.len() {
        units.push(data.slice(nalu_start..buf.len()));
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_annexb_preserves_rbsp_trailing_zeros_and_zero_copy() {
        let stream = Bytes::from_static(&[
            // 4-byte start code + SPS ending with 1 legitimate 0x00
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00,
            // 4-byte start code + PPS ending with 2 legitimate 0x00s
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x00, 0x00,
            // 4-byte start code + SEI followed by 3-byte start code
            0x00, 0x00, 0x00, 0x01, 0x06, 0x05, 0x80,
            // 3-byte start code + IDR ending with legitimate 0x00
            0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00,
        ]);

        let units = split_annexb_nalus(&stream);
        assert_eq!(units.len(), 4);
        assert_eq!(units[0].as_ref(), &[0x67, 0x42, 0x00]);
        assert_eq!(units[1].as_ref(), &[0x68, 0xCE, 0x00, 0x00]);
        assert_eq!(units[2].as_ref(), &[0x06, 0x05, 0x80]);
        assert_eq!(units[3].as_ref(), &[0x65, 0x88, 0x84, 0x00]);

        // Verify zero-copy slicing into original backing buffer
        let base_range = stream.as_ptr_range();
        for u in &units {
            assert!(base_range.contains(&u.as_ptr()));
        }
    }

    #[test]
    fn split_annexb_handles_empty_and_consecutive_start_codes() {
        assert!(split_annexb_nalus(&Bytes::new()).is_empty());
        assert!(split_annexb_nalus(&Bytes::from_static(&[0x01, 0x02, 0x03])).is_empty());

        let edge = Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x00, 0x01,
        ]);
        let units = split_annexb_nalus(&edge);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].as_ref(), &[0x67, 0x64]);
    }
}
