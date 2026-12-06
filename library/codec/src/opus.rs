//! Pure-Rust RFC 7845 `OpusHead` sequence header builder and parser for Enhanced RTMP (`Opus` FourCC).

use bytes::Bytes;

const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";
const DEFAULT_PRE_SKIP: u16 = 3840; // 80 ms @ 48 kHz standard encoder delay

/// Builds a 19-byte RFC 7845 Section 5.1 `OpusHead` ID header (`mapping_family = 0`).
pub fn build_opus_head(channels: u8, sample_rate: u32) -> Bytes {
    let ch = channels.clamp(1, 2);
    let rate = if sample_rate == 0 { 48_000 } else { sample_rate };
    let mut buf = Vec::with_capacity(19);
    buf.extend_from_slice(OPUS_HEAD_MAGIC);
    buf.push(1); // version = 1
    buf.push(ch);
    buf.extend_from_slice(&DEFAULT_PRE_SKIP.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&0i16.to_le_bytes()); // output_gain = 0
    buf.push(0); // channel_mapping_family = 0 (mono/stereo RTP/RTMP)
    Bytes::from(buf)
}

/// Parses an Enhanced RTMP Opus `SequenceStart` payload (RFC 7845 `OpusHead` or empty payload).
/// Returns `(sample_rate_hz, channels)`. Per E-RTMP v2, an empty `SequenceStart` defaults to `(48_000, fallback_channels)`.
pub fn parse_opus_head(data: &[u8], fallback_channels: u8) -> Option<(u32, u8)> {
    let default_ch = fallback_channels.clamp(1, 8);
    if data.is_empty() {
        return Some((48_000, default_ch));
    }
    if data.len() < 19 || &data[..8] != OPUS_HEAD_MAGIC {
        return None;
    }
    let version = data[8];
    if (version >> 4) != 0 {
        return None;
    }
    let channels = data[9];
    if channels == 0 {
        return None;
    }
    let input_rate = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
    // Opus internal decoding clock in WebRTC/E-RTMP is always 48 kHz; preserve 48 kHz when input_rate is 0.
    let _ = input_rate;
    Some((48_000, channels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_head_roundtrip_and_empty_fallback() {
        let hdr = build_opus_head(2, 48_000);
        assert_eq!(hdr.len(), 19);
        assert_eq!(&hdr[..8], b"OpusHead");
        assert_eq!(parse_opus_head(&hdr, 1), Some((48_000, 2)));
        assert_eq!(parse_opus_head(&[], 1), Some((48_000, 1)));
        assert_eq!(parse_opus_head(b"NotOpus", 2), None);
    }
}
