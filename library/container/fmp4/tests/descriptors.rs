use xfmp4::{write_init_segment, Fmp4TrackCodec, Fmp4TrackConfig};

#[test]
fn audio_descriptor_size_uses_minimal_seven_bit_encoding() {
    for (size, encoded) in [
        (0, &[][..]),
        (127, &[127]),
        (128, &[129, 0]),
        (16384, &[129, 128, 0]),
        (2097152, &[129, 128, 128, 0]),
    ] {
        let init = write_init_segment(&[Fmp4TrackConfig {
            track_id: 1,
            timescale: 96000,
            codec: Fmp4TrackCodec::Aac {
                sample_rate: 96000,
                channels: 2,
                asc: vec![0xab; size].into(),
            },
        }]);
        let entry = init.windows(4).position(|w| w == b"mp4a").unwrap();
        assert_eq!(&init[entry + 28..entry + 32], &[0; 4]);
        let esds = init.windows(4).position(|w| w == b"esds").unwrap();
        let end = esds - 4 + u32::from_be_bytes(init[esds - 4..esds].try_into().unwrap()) as usize;
        assert_eq!(&init[end - 3..end], &[6, 1, 2]);
        let body = &init[esds + 8..end - 3];
        if size == 0 {
            assert!(!body.contains(&5));
        } else {
            let start = body.len() - size - encoded.len() - 1;
            assert_eq!(body[start], 5);
            assert_eq!(&body[start + 1..body.len() - size], encoded);
            assert!(body[body.len() - size..].iter().all(|&v| v == 0xab));
        }
    }
}
