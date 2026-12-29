//! Pure-Rust ISO/IEC 14496-3 AudioSpecificConfig and ADTS framing utilities.

use bytes::{Bytes, BytesMut};
use smallvec::SmallVec;

pub const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AacError {
    UnsupportedConfig,
    FrameTooLarge,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdtsFrame {
    pub asc: Bytes,
    pub sample_rate: u32,
    pub channels: u8,
    pub raw_aac: Bytes,
}

/// Parses `(sample_rate, channels)` from an AudioSpecificConfig, returning `None` if `channelConfiguration == 0`.
pub fn parse_asc(asc: &[u8]) -> Option<(u32, u8)> {
    let (sr, ch) = parse_asc_raw(asc)?;
    (ch > 0).then_some((sr, ch))
}

/// Parses `(sample_rate, channels)` from an AudioSpecificConfig, using `fallback_channels` if `channelConfiguration == 0`.
pub fn parse_asc_with_fallback(asc: &[u8], fallback_channels: u8) -> Option<(u32, u8)> {
    let (sr, ch) = parse_asc_raw(asc)?;
    let channels = if ch == 0 {
        fallback_channels.max(1)
    } else {
        ch
    };
    Some((sr, channels))
}

fn parse_asc_raw(asc: &[u8]) -> Option<(u32, u8)> {
    if asc.len() < 2 {
        return None;
    }
    let b0 = asc[0];
    let b1 = asc[1];
    let freq_idx = (((b0 & 0x07) << 1) | (b1 >> 7)) as usize;
    let (sample_rate, ch_cfg) = if freq_idx == 0x0F {
        if asc.len() < 5 {
            return None;
        }
        let sr = (u32::from(asc[1] & 0x7F) << 17)
            | (u32::from(asc[2]) << 9)
            | (u32::from(asc[3]) << 1)
            | (u32::from(asc[4]) >> 7);
        let ch = (asc[4] >> 3) & 0x0F;
        (sr, ch)
    } else {
        let sr = *AAC_SAMPLE_RATES.get(freq_idx)?;
        let ch = (b1 >> 3) & 0x0F;
        (sr, ch)
    };
    let channels = match ch_cfg {
        0..=6 => ch_cfg,
        7 => 8,
        _ => return None,
    };
    (sample_rate > 0).then_some((sample_rate, channels))
}

/// Builds the 2-byte ISO/IEC 14496-3 AudioSpecificConfig for AAC-LC.
pub fn aac_lc_audio_specific_config(sample_rate: u32, channels: u8) -> Option<Bytes> {
    let index = AAC_SAMPLE_RATES.iter().position(|&r| r == sample_rate)? as u16;
    let ch_cfg: u16 = match channels {
        1..=6 => u16::from(channels),
        8 => 7,
        _ => return None,
    };
    let bits = (2u16 << 11) | (index << 7) | (ch_cfg << 3);
    Some(Bytes::copy_from_slice(&bits.to_be_bytes()))
}

/// Builds a 2-byte AAC-LC AudioSpecificConfig, falling back to 48 kHz / clamped channels if non-standard.
pub fn aac_lc_asc_or_default(sample_rate: u32, channels: u8) -> Bytes {
    aac_lc_audio_specific_config(sample_rate, channels).unwrap_or_else(|| {
        let freq_idx = AAC_SAMPLE_RATES
            .iter()
            .position(|&r| r == sample_rate)
            .unwrap_or(3) as u16;
        let ch_cfg = match channels {
            8 => 7u16,
            c => u16::from(c.clamp(1, 6)),
        };
        let bits = (2u16 << 11) | (freq_idx << 7) | (ch_cfg << 3);
        Bytes::copy_from_slice(&bits.to_be_bytes())
    })
}

/// Builds an RFC 6381 `CODECS` identifier (e.g. `"mp4a.40.2"`) from an ISO/IEC 14496-3
/// `AudioSpecificConfig`. Falls back to `"mp4a.40.2"` if empty or invalid.
pub fn rfc6381_codec(asc: &[u8]) -> String {
    let Some(&b0) = asc.first() else {
        return "mp4a.40.2".to_string();
    };
    let mut aot = b0 >> 3;
    if aot == 31 {
        let Some(&b1) = asc.get(1) else {
            return "mp4a.40.2".to_string();
        };
        aot = 32 + (((b0 & 0x07) << 3) | (b1 >> 5));
    }
    if aot == 0 {
        return "mp4a.40.2".to_string();
    }
    format!("mp4a.40.{aot}")
}

/// Wraps a raw AAC-LC, HE-AAC or HE-AACv2 frame in the 7-byte ADTS header required by MPEG-TS.
///
/// ADTS has no object type for SBR and PS: such a stream is labelled as AAC-LC with the sampling
/// rate and channels of its core, and decoders detect the extensions in the payload.
pub fn adts_frame(config: &[u8], frame: &[u8]) -> Result<BytesMut, AacError> {
    if config.len() < 2 {
        return Err(AacError::UnsupportedConfig);
    }
    let object_type = match config[0] >> 3 {
        // SBR / PS: the object type of the core follows the 4-bit extension sampling rate index.
        5 | 29 if (config[1] & 7) != 7 || config.get(2).is_some_and(|b| b & 0x80 == 0) => {
            config.get(2).map_or(0, |b| (b >> 2) & 0x1F)
        }
        object_type => object_type,
    };
    let frequency_index = ((config[0] & 7) << 1) | (config[1] >> 7);
    let ch_cfg = (config[1] >> 3) & 0x0F;
    if object_type != 2 || frequency_index > 12 || !(1..=7).contains(&ch_cfg) {
        return Err(AacError::UnsupportedConfig);
    }
    let length = frame
        .len()
        .checked_add(7)
        .filter(|&len| len <= 8191)
        .ok_or(AacError::FrameTooLarge)?;
    let mut output = BytesMut::with_capacity(length);
    output.extend_from_slice(&[
        0xFF,
        0xF1,
        (1 << 6) | (frequency_index << 2) | (ch_cfg >> 2),
        ((ch_cfg & 3) << 6) | ((length >> 11) as u8),
        (length >> 3) as u8,
        (((length & 7) as u8) << 5) | 0x1F,
        0xFC,
    ]);
    output.extend_from_slice(frame);
    Ok(output)
}

/// Zero-copy split and parse of one or more concatenated ADTS frames within a single PES packet.
/// Supports both 7-byte (`protection_absent == 1`) and 9-byte CRC (`protection_absent == 0`) headers.
pub fn parse_adts_frames(data: &Bytes) -> SmallVec<[AdtsFrame; 4]> {
    let mut frames = SmallVec::new();
    let buf = data.as_ref();
    let mut off = 0;
    while off + 7 <= buf.len() {
        if buf[off] != 0xFF || (buf[off + 1] & 0xF6) != 0xF0 {
            break;
        }
        let protection_absent = (buf[off + 1] & 0x01) != 0;
        let hdr_len = if protection_absent { 7 } else { 9 };
        let b2 = buf[off + 2];
        let b3 = buf[off + 3];
        let b4 = buf[off + 4];
        let b5 = buf[off + 5];

        let audio_object_type = u16::from((b2 >> 6) & 0x03) + 1;
        let freq_idx = ((b2 >> 2) & 0x0F) as usize;
        let Some(&sample_rate) = AAC_SAMPLE_RATES.get(freq_idx) else {
            break;
        };
        let ch_cfg = ((b2 & 0x01) << 2) | (b3 >> 6);
        let channels = match ch_cfg {
            1..=6 => ch_cfg,
            7 => 8,
            _ => break,
        };

        let frame_len =
            (usize::from(b3 & 0x03) << 11) | (usize::from(b4) << 3) | usize::from(b5 >> 5);
        if frame_len <= hdr_len || off + frame_len > buf.len() {
            break;
        }

        let asc_bits =
            (audio_object_type << 11) | ((freq_idx as u16) << 7) | (u16::from(ch_cfg) << 3);
        let asc = Bytes::copy_from_slice(&asc_bits.to_be_bytes());
        let raw_aac = data.slice(off + hdr_len..off + frame_len);
        frames.push(AdtsFrame {
            asc,
            sample_rate,
            channels,
            raw_aac,
        });
        off += frame_len;
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_asc_and_adts_roundtrip() {
        let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();
        assert_eq!(asc.as_ref(), &[0x11, 0x90]);
        assert_eq!(parse_asc(&asc), Some((48_000, 2)));
        assert_eq!(rfc6381_codec(&asc), "mp4a.40.2");
        assert_eq!(rfc6381_codec(&[0x2B, 0x92]), "mp4a.40.5");
        assert_eq!(rfc6381_codec(&[0xF9, 0x40]), "mp4a.40.42");
        assert_eq!(rfc6381_codec(&[]), "mp4a.40.2");
        assert_eq!(rfc6381_codec(&[0x00, 0x00]), "mp4a.40.2");
        assert!(aac_lc_audio_specific_config(48_000, 0).is_none());
        assert!(aac_lc_audio_specific_config(47_000, 2).is_none());

        let frame = adts_frame(&asc, &[1, 2, 3]).unwrap();
        assert_eq!(&frame[..7], &[0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x5F, 0xFC]);
        assert_eq!(&frame[7..], &[1, 2, 3]);
        assert_eq!(
            adts_frame(&[0x29, 0x90], &[1]),
            Err(AacError::UnsupportedConfig)
        );
        // HE-AAC (24 kHz stereo core, 48 kHz output) and HE-AACv2 (24 kHz mono core).
        let he_aac = adts_frame(&[0x2B, 0x11, 0x88, 0x00], &[1, 2, 3]).unwrap();
        assert_eq!(&he_aac[..7], &[0xFF, 0xF1, 0x58, 0x80, 0x01, 0x5F, 0xFC]);
        let he_aac_v2 = adts_frame(&[0xEB, 0x09, 0x88, 0x00], &[1, 2, 3]).unwrap();
        assert_eq!(&he_aac_v2[..7], &[0xFF, 0xF1, 0x58, 0x40, 0x01, 0x5F, 0xFC]);
        // HE-AAC with a core other than AAC-LC cannot be expressed.
        assert_eq!(
            adts_frame(&[0x2B, 0x11, 0x84, 0x00], &[1]),
            Err(AacError::UnsupportedConfig)
        );
        assert_eq!(
            adts_frame(&[0x11, 0x90], &[0; 8185]),
            Err(AacError::FrameTooLarge)
        );
    }

    #[test]
    fn parse_multi_frame_adts_and_crc_headers() {
        let asc_48k_stereo = aac_lc_audio_specific_config(48_000, 2).unwrap();
        let f1 = adts_frame(&asc_48k_stereo, &[0xAA, 0xBB, 0xCC]).unwrap();

        // Build a 9-byte CRC ADTS frame (44.1 kHz mono: freq_idx = 4, ch_cfg = 1, total len = 9 + 4 = 13)
        let crc_frame: [u8; 13] = [
            0xFF,
            0xF0, // protection_absent = 0 -> 9-byte header
            (1 << 6) | (4 << 2),
            (1 << 6),
            (13 >> 3) as u8,
            ((13 & 7) << 5) as u8 | 0x1F,
            0xFC,
            0xBE,
            0xEF, // 16-bit CRC
            0x10,
            0x20,
            0x30,
            0x40,
        ];

        let f3 = adts_frame(&asc_48k_stereo, &[0xDD, 0xEE]).unwrap();

        let mut combined = BytesMut::new();
        combined.extend_from_slice(&f1);
        combined.extend_from_slice(&crc_frame);
        combined.extend_from_slice(&f3);
        let payload = combined.freeze();

        let parsed = parse_adts_frames(&payload);
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].asc, asc_48k_stereo);
        assert_eq!(parsed[0].sample_rate, 48_000);
        assert_eq!(parsed[0].channels, 2);
        assert_eq!(parsed[0].raw_aac.as_ref(), &[0xAA, 0xBB, 0xCC]);

        assert_eq!(
            parsed[1].asc,
            aac_lc_audio_specific_config(44_100, 1).unwrap()
        );
        assert_eq!(parsed[1].sample_rate, 44_100);
        assert_eq!(parsed[1].channels, 1);
        assert_eq!(parsed[1].raw_aac.as_ref(), &[0x10, 0x20, 0x30, 0x40]);

        assert_eq!(parsed[2].asc, asc_48k_stereo);
        assert_eq!(parsed[2].raw_aac.as_ref(), &[0xDD, 0xEE]);
    }
}
