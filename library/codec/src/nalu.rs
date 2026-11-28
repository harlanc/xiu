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
