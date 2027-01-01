use bytes::Bytes;
use xiu_codec::{aac, av1, h264, h265, nalu, opus};

// Build syntax fields MSB first. Exp-Golomb values avoid dependence on byte
// alignment when switching SPS profiles or adding AV1 operating points.
#[derive(Default)]
struct Bits(Vec<bool>);
impl Bits {
    fn field(&mut self, width: usize, value: u32) {
        for i in (0..width).rev() {
            self.0.push(i < 32 && (value >> i) & 1 != 0);
        }
    }
    fn ue(&mut self, value: u32) {
        let code = value + 1;
        let len = 32 - code.leading_zeros() as usize;
        self.field(2 * len - 1, code);
    }
    fn finish(mut self) -> Vec<u8> {
        self.0.push(true);
        self.0
            .chunks(8)
            .map(|chunk| {
                chunk
                    .iter()
                    .enumerate()
                    .fold(0, |acc, (i, &v)| acc | ((v as u8) << (7 - i)))
            })
            .collect()
    }
}

#[test]
fn avc_scaling_lists_signed_offsets_and_field_cropping() {
    for (chroma, expected) in [(2, (30, 62)), (3, (31, 62))] {
        let mut b = Bits::default();
        b.ue(0);
        b.ue(chroma);
        if chroma == 3 {
            b.field(1, 1);
        }
        b.ue(0);
        b.ue(0);
        b.field(2, 1);
        for i in 0..if chroma == 3 { 12 } else { 8 } {
            match i {
                0 => {
                    b.field(1, 1);
                    b.ue(16);
                } // delta_scale = -8 selects the default matrix
                6 => {
                    b.field(1, 1);
                    for _ in 0..64 {
                        b.ue(0);
                    }
                }
                _ => b.field(1, 0),
            }
        }
        b.ue(0);
        b.ue(1);
        b.field(1, 0);
        for field in [1, 2, 1, 0] {
            b.ue(field);
        } // signed POC offsets and cycle
        b.ue(1);
        b.field(1, 0);
        b.ue(1);
        b.ue(1);
        b.field(4, 0b0011);
        for offset in [0, 1, 0, 1] {
            b.ue(offset);
        }
        let sps = [&[0x67, 100, 0, 40][..], &b.finish()].concat();
        assert_eq!(h264::parse_sps_dimensions(&sps), expected);
        let avcc = h264::build_avcc(&sps, &[0x68, 1]);
        // The high-profile extension follows the required SPS and PPS.
        for n in 0..avcc.len() - 4 {
            assert!(h264::parse_avcc(&avcc.slice(..n)).is_none());
        }
        let (_, _, _, w, h) = h264::parse_avcc(&avcc).unwrap();
        assert_eq!((w, h), expected);
    }
    assert_eq!(h264::parse_sps_dimensions(&[0x68, 1, 2, 3]), (0, 0));
    assert_eq!(
        h264::parse_sps_dimensions(&[0x67, 100, 0, 40, 0, 0, 0, 0]),
        (0, 0)
    );
    assert!(h264::parse_avcc(&h264::build_avcc(&[0x67, 100, 0, 40], &[])).is_none());
}

#[test]
fn hevc_profile_spaces_sublayer_ptl_and_truncated_arrays() {
    for (space, name) in [(1, "A"), (2, "B"), (3, "C")] {
        let mut sps = vec![66, 1, 3, space << 6 | 1];
        sps.extend([0; 10]);
        sps.push(93);
        let mut b = Bits::default();
        b.field(16, 0xc000);
        b.field(96, 0);
        b.ue(0);
        b.ue(3);
        b.field(1, 1);
        b.ue(128);
        b.ue(64);
        b.field(1, 1);
        for v in [1, 1, 0, 1, 0, 0] {
            b.ue(v);
        }
        sps.extend(b.finish());
        assert_eq!(h265::parse_hevc_sps_dimensions(&sps), (126, 63));
        assert!(h265::rfc6381_codec(&sps).starts_with(&format!("hvc1.{name}1.")));
        let hvcc = h265::build_hvcc(&[64, 1], &sps, &[68, 1]);
        for n in 0..hvcc.len() {
            assert!(h265::parse_hvcc(&hvcc.slice(..n)).is_none());
        }
        let mut augmented = hvcc.to_vec();
        augmented[22] += 1;
        augmented.extend([39, 0, 2, 0, 1, 0, 0, 1, 1]);
        assert_eq!(h265::parse_hvcc(&augmented.into()), h265::parse_hvcc(&hvcc));
    }
    assert_eq!(h265::rfc6381_codec(&[66, 1, 15]), "hvc1.1.6.L93.B0");
}

fn timed_sequence(ticks: u32) -> Vec<u8> {
    let mut b = Bits::default();
    b.field(6, 1);
    b.field(32, 1);
    b.field(32, 60000);
    b.field(1, 1);
    b.ue(ticks);
    b.field(1, 1);
    b.field(5, 3);
    b.field(32, 1000);
    b.field(10, 0); // decoder model
    b.field(1, 1);
    b.field(5, 1);
    for op in 0..2 {
        b.field(12, 0);
        b.field(5, 10);
        b.field(1, 1);
        b.field(1, 1);
        b.field(9, 0);
        b.field(1, 1);
        b.field(4, op + 3);
    }
    b.field(8, 0x77);
    b.field(8, 127);
    b.field(8, 63);
    b.field(8, 0x80);
    b.field(7, 0);
    b.field(3, 4);
    b.field(4, 0b0101);
    b.field(6, 0);
    b.field(6, 0);
    b.finish()
}

#[test]
fn av1_timing_model_and_first_operating_point() {
    for ticks in [0, 3] {
        let mut obu = vec![8];
        obu.extend(timed_sequence(ticks));
        let info = av1::parse_sequence_header_obu(&obu).unwrap();
        assert_eq!((info.width, info.height), (128, 64));
        assert_eq!(info.initial_presentation_delay_minus_one, 3);
        let (av1c, _, _, _) = av1::build_av1c_from_seq_header(&obu).unwrap();
        assert_eq!(av1c[3] & 31, 0x13);
        assert_eq!(av1::rfc6381_codec(&av1c), "av01.0.10H.08");
    }
}

#[test]
fn av1_still_picture_chroma_and_depth() {
    // Profile, color_config bits, depth, monochrome, chroma subsampling.
    for (profile, width, bits, depth, mono, xy) in [
        (0, 4, 0b1100, 10, true, (1, 1)),
        (1, 3, 0b100, 10, false, (0, 0)),
        (1, 26, (1 << 24) | (1 << 16) | (13 << 8), 8, false, (0, 0)),
        (2, 5, 0b10000, 10, false, (1, 0)),
        (2, 9, 0b110001101, 12, false, (1, 1)),
        (2, 6, 0b110000, 12, false, (0, 0)),
    ] {
        let mut b = Bits::default();
        b.field(3, profile);
        b.field(2, 3);
        b.field(5, 4);
        b.field(8, 0x33);
        b.field(8, 0xff);
        b.field(6, 0);
        b.field(width, bits);
        let mut raw = vec![8];
        raw.extend(b.finish());
        let info = av1::parse_sequence_header_obu(&raw).unwrap();
        assert_eq!((info.bit_depth(), info.monochrome), (depth, mono));
        assert_eq!((info.chroma_subsampling_x, info.chroma_subsampling_y), xy);
        let (av1c, seq, _, _) = av1::build_av1c_from_seq_header(&raw).unwrap();
        assert!(av1::rfc6381_codec(&av1c).ends_with(&format!(".{depth:02}")));
        assert!(av1::is_av1_keyframe(&[
            seq,
            Bytes::from_static(&[0x30, 0xff])
        ]));
    }
}

#[test]
fn obu_extension_normalization_and_invalid_headers() {
    let raw = Bytes::from_static(&[0x34, 0x20, 0x21]);
    let sized = Bytes::from_static(&[0x36, 0x20, 1, 0x21]);
    assert_eq!(av1::strip_obu_size_field(&raw).unwrap(), raw);
    assert_eq!(av1::strip_obu_size_field(&sized).unwrap(), raw);
    assert_eq!(
        av1::split_av1_obus(&raw).as_slice(),
        std::slice::from_ref(&sized)
    );
    let mut units = vec![
        Bytes::new(),
        Bytes::from_static(&[0x12, 0]),
        Bytes::from_static(&[0x7a, 0]),
    ];
    assert!(!av1::is_av1_keyframe(&units));
    assert!(av1::pack_av1_isobmff_sample(&units).is_none());
    units.push(raw.clone());
    assert_eq!(av1::pack_av1_isobmff_sample(&units), Some(sized));
    for bad in [&[][..], &[0x80], &[4], &[2, 3, 2]] {
        assert!(av1::parse_obu_unit(bad).is_none());
        assert!(av1::split_av1_obus(&Bytes::copy_from_slice(bad)).is_empty());
    }
    assert!(av1::parse_sequence_header_obu(&raw).is_none());
    assert!(av1::parse_sequence_header_payload(&[0xe0]).is_none());
    assert!(av1::read_uleb128(&[255, 255, 255, 255, 127]).is_none());
    assert!(av1::parse_av1c(&Bytes::from_static(&[1, 0, 0, 0])).is_none());
    assert_eq!(av1::rfc6381_codec(&[]), "av01.0.04M.08");
}
#[test]
fn aac_rates_channels_and_adts_bounds() {
    assert_eq!(
        aac::parse_asc(&[0x17, 0x80, 0x5d, 0xc0, 0x10]),
        Some((48000, 2))
    );
    for bad in [&[0x17][..], &[0x17, 0x80], &[0x12, 0x40]] {
        assert!(aac::parse_asc(bad).is_none());
    }
    assert_eq!(
        aac::parse_asc_with_fallback(&[0x12, 0], 0),
        Some((44100, 1))
    );
    assert_eq!(
        aac::parse_asc(&aac::aac_lc_asc_or_default(44100, 7)),
        Some((44100, 6))
    );
    let asc = aac::aac_lc_asc_or_default(12345, 8);
    assert_eq!(asc, aac::aac_lc_audio_specific_config(48000, 8).unwrap());
    assert!(aac::adts_frame(&[], &[]).is_err());
    assert_eq!(aac::rfc6381_codec(&[0xf8]), "mp4a.40.2");
    let adts = aac::adts_frame(&asc, b"123").unwrap().freeze();
    assert_eq!(aac::parse_adts_frames(&adts)[0].channels, 8);
    assert!(aac::parse_adts_frames(&adts.slice(..9)).is_empty());
    for (index, val) in [(0, 0), (2, 0xfc), (2, 0x40)] {
        let mut broken = adts.to_vec();
        broken[index] = val;
        if index == 2 && val == 0x40 {
            broken[3] = 0;
        }
        assert!(aac::parse_adts_frames(&broken.into()).is_empty());
    }
    for (index, value) in [(8, 16), (9, 0)] {
        let mut head = opus::build_opus_head(1, 48000).to_vec();
        head[index] = value;
        assert!(opus::parse_opus_head(&head, 1).is_none());
    }
}
#[test]
fn nalu_prefixes_and_short_length_fields() {
    for prefix in [&[0, 0, 1][..], &[0, 0, 0, 1]] {
        let data = Bytes::from([prefix, b"abc"].concat());
        assert_eq!(nalu::strip_annexb_prefix(data), b"abc"[..]);
    }
    let data = Bytes::from_static(&[0, 1, 7, 4, 1]);
    assert!(nalu::split_length_prefixed_nalus(&data, 5).is_empty());
    assert_eq!(
        nalu::split_length_prefixed_nalus(&data, 1).as_slice(),
        &[Bytes::from_static(&[7])]
    );
}
#[cfg(feature = "audio-transcode")]
#[test]
fn mono_opus_silence_transcodes_with_fallback_asc() {
    use xiu_codec::transcode::*;
    let mut enc = Opus2AacTranscoder::new(48000, 1).unwrap();
    let mut dec = Aac2OpusTranscoder::new(&[], 48000, 1).unwrap();
    let mut aac = TranscodedAudioBatch::new();
    let mut opus = TranscodedAudioBatch::new();
    enc.transcode(0, &[], &mut aac).unwrap();
    dec.transcode(0, &[], &mut opus).unwrap();
    assert!(aac.is_empty() && opus.is_empty());
    for i in 0..10 {
        enc.transcode(i * 20000, &[0xf8, 0xff, 0xfe], &mut aac)
            .unwrap();
    }
    assert!(!aac.is_empty());
    for (pts, data) in aac {
        dec.transcode(pts, &data, &mut opus).unwrap();
    }
    assert!(!opus.is_empty());
    assert!(opus.windows(2).all(|w| w[1].0 - w[0].0 == 20000));
}
