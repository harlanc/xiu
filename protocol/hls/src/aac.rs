//! MPEG-4 AudioSpecificConfig and ADTS framing utilities for MPEG-TS / HLS.

use bytes::{Bytes, BytesMut};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AacError {
    UnsupportedConfig,
    FrameTooLarge,
}

/// Wrap a raw AAC-LC frame in the seven-byte ADTS header used by MPEG-TS.
pub fn adts_frame(config: &[u8], frame: &[u8]) -> Result<BytesMut, AacError> {
    if config.len() < 2 {
        return Err(AacError::UnsupportedConfig);
    }
    let object_type = config[0] >> 3;
    let frequency_index = (config[0] & 7) << 1 | config[1] >> 7;
    let channels = (config[1] >> 3) & 15;
    if object_type != 2 || frequency_index > 12 || !(1..=7).contains(&channels) {
        return Err(AacError::UnsupportedConfig);
    }
    let length = frame
        .len()
        .checked_add(7)
        .filter(|length| *length <= 8191)
        .ok_or(AacError::FrameTooLarge)?;
    let mut output = BytesMut::with_capacity(length);
    output.extend_from_slice(&[
        0xff,
        0xf1,
        (1 << 6) | (frequency_index << 2) | (channels >> 2),
        ((channels & 3) << 6) | ((length >> 11) as u8),
        (length >> 3) as u8,
        (((length & 7) as u8) << 5) | 0x1f,
        0xfc,
    ]);
    output.extend_from_slice(frame);
    Ok(output)
}

/// Build the two-byte AudioSpecificConfig for AAC-LC, defined by ISO/IEC 14496-3.
pub fn aac_lc_audio_specific_config(sample_rate: u32, channels: u8) -> Option<Bytes> {
    const SAMPLE_RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let index = SAMPLE_RATES.iter().position(|rate| *rate == sample_rate)? as u16;
    if !(1..=7).contains(&channels) {
        return None;
    }
    let bits = (2u16 << 11) | (index << 7) | (u16::from(channels) << 3);
    Some(Bytes::copy_from_slice(&bits.to_be_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_lc_48khz_stereo_has_standard_asc() {
        assert_eq!(
            aac_lc_audio_specific_config(48_000, 2).unwrap().as_ref(),
            &[0x11, 0x90]
        );
        assert!(aac_lc_audio_specific_config(48_000, 0).is_none());
        assert!(aac_lc_audio_specific_config(47_000, 2).is_none());
    }

    #[test]
    fn aac_lc_frame_has_adts_header_and_bounded_length() {
        let frame = adts_frame(&[0x11, 0x90], &[1, 2, 3]).unwrap();
        assert_eq!(&frame[..7], &[0xff, 0xf1, 0x4c, 0x80, 0x01, 0x5f, 0xfc]);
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
