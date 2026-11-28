//! Pure-Rust ISO/IEC 14496-15 HEVCDecoderConfigurationRecord (`hvcC`) helpers.

use bytes::Bytes;

/// Zero-copy parse of an `HEVCDecoderConfigurationRecord` into `(nalu_len_size, vps, sps, pps)`.
pub fn parse_hvcc(body: &Bytes) -> Option<(usize, Bytes, Bytes, Bytes)> {
    if body.len() < 23 {
        return None;
    }
    let len_size = ((body[21] & 0x03) + 1) as usize;
    let num_arrays = body[22] as usize;
    let mut off = 23;
    let (mut vps, mut sps, mut pps) = (Bytes::new(), Bytes::new(), Bytes::new());
    for _ in 0..num_arrays {
        if off + 3 > body.len() {
            return None;
        }
        let nalu_type = body[off] & 0x3F;
        let num_nalus = u16::from_be_bytes([body[off + 1], body[off + 2]]) as usize;
        off += 3;
        for i in 0..num_nalus {
            if off + 2 > body.len() {
                return None;
            }
            let len = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
            off += 2;
            if off + len > body.len() {
                return None;
            }
            if i == 0 {
                match nalu_type {
                    32 => vps = body.slice(off..off + len),
                    33 => sps = body.slice(off..off + len),
                    34 => pps = body.slice(off..off + len),
                    _ => {}
                }
            }
            off += len;
        }
    }
    (!sps.is_empty() && !pps.is_empty()).then_some((len_size, vps, sps, pps))
}

/// Builds an `HEVCDecoderConfigurationRecord` (4-byte NALU length size) from raw `vps`, `sps`, and `pps`.
pub fn build_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Bytes {
    let mut hvcc = Vec::with_capacity(48 + vps.len() + sps.len() + pps.len());
    hvcc.push(0x01);
    hvcc.extend_from_slice(&[
        0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78,
    ]);
    hvcc.extend_from_slice(&[0xF0, 0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00, 0x0F, 0x03]);
    for (nalu_type, unit) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        hvcc.extend_from_slice(&[0x80 | nalu_type, 0x00, 0x01]);
        hvcc.extend_from_slice(&(unit.len() as u16).to_be_bytes());
        hvcc.extend_from_slice(unit);
    }
    Bytes::from(hvcc)
}
