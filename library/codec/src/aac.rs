//! Pure-Rust ISO/IEC 14496-3 AudioSpecificConfig and ADTS framing utilities.

use bytes::{Bytes, BytesMut};

pub const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AacError {
    UnsupportedConfig,
    FrameTooLarge,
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

/// Wraps a raw AAC-LC frame in the 7-byte ADTS header required by MPEG-TS.
pub fn adts_frame(config: &[u8], frame: &[u8]) -> Result<BytesMut, AacError> {
    if config.len() < 2 {
        return Err(AacError::UnsupportedConfig);
    }
    let object_type = config[0] >> 3;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_asc_and_adts_roundtrip() {
        let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();
        assert_eq!(asc.as_ref(), &[0x11, 0x90]);
        assert_eq!(parse_asc(&asc), Some((48_000, 2)));
        assert!(aac_lc_audio_specific_config(48_000, 0).is_none());
        assert!(aac_lc_audio_specific_config(47_000, 2).is_none());

        let frame = adts_frame(&asc, &[1, 2, 3]).unwrap();
        assert_eq!(&frame[..7], &[0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x5F, 0xFC]);
        assert_eq!(&frame[7..], &[1, 2, 3]);
        assert_eq!(
            adts_frame(&[0x29, 0x90], &[1]),
            Err(AacError::UnsupportedConfig)
        );
        assert_eq!(
            adts_frame(&[0x11, 0x90], &[0; 8185]),
            Err(AacError::FrameTooLarge)
        );
    }
}
