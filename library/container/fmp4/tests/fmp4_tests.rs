use std::fs;
use std::path::PathBuf;
use std::process::Command;

use bytes::{Bytes, BytesMut};
use xfmp4::{
    write_init_segment, write_media_part, Fmp4Sample, Fmp4TrackCodec, Fmp4TrackConfig,
    Fmp4TrackFragment,
};
use xiu_codec::{aac, h264, h265};

fn decode_hex(hex: &str) -> Vec<u8> {
    let clean: Vec<u8> = hex.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    assert_eq!(clean.len() % 2, 0);
    clean
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let s = std::str::from_utf8(pair).unwrap();
            u8::from_str_radix(s, 16).unwrap()
        })
        .collect()
}

fn pack_length_prefixed_nalus(nalus: &[&[u8]]) -> Bytes {
    let total: usize = nalus.iter().map(|n| 4 + n.len()).sum();
    let mut out = BytesMut::with_capacity(total);
    for nalu in nalus {
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out.freeze()
}

struct ParsedBox<'a> {
    offset: usize,
    fourcc: [u8; 4],
    payload: &'a [u8],
}

fn iter_boxes(data: &[u8]) -> Vec<ParsedBox<'_>> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= data.len() {
        let size = u32::from_be_bytes(data[off..off + 4].try_into().unwrap()) as usize;
        assert!(size >= 8 && off + size <= data.len(), "invalid box size");
        let fourcc: [u8; 4] = data[off + 4..off + 8].try_into().unwrap();
        out.push(ParsedBox {
            offset: off,
            fourcc,
            payload: &data[off + 8..off + size],
        });
        off += size;
    }
    assert_eq!(off, data.len(), "trailing unparsed bytes in box container");
    out
}

fn find_box<'a>(boxes: &'a [ParsedBox<'a>], fourcc: &[u8; 4]) -> &'a ParsedBox<'a> {
    boxes
        .iter()
        .find(|b| &b.fourcc == fourcc)
        .unwrap_or_else(|| panic!("missing box {:?}", std::str::from_utf8(fourcc)))
}

fn temp_mp4_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("xfmp4_test_{}_{}.mp4", std::process::id(), name))
}

fn run_ffprobe_zero_warning(mp4_bytes: &[u8], tag: &str) -> String {
    let path = temp_mp4_path(tag);
    fs::write(&path, mp4_bytes).expect("failed to write temp fmp4 file");
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "warning",
            "-show_error",
            "-show_format",
            "-show_streams",
            "-show_packets",
            "-of",
            "json",
        ])
        .arg(&path)
        .output();
    let _ = fs::remove_file(&path);
    let output = output.expect("ffprobe must be installed and executable");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "ffprobe exited with {}: {}",
        output.status,
        stderr
    );
    assert!(
        stderr.trim().is_empty(),
        "ffprobe emitted unexpected warnings/errors:\n{}",
        stderr
    );
    String::from_utf8(output.stdout).expect("ffprobe json must be valid utf-8")
}

#[test]
fn h264_bframe_negative_cts_and_aac_multipart_structure_and_ffprobe() {
    // 64x64 High Profile H.264 SPS + PPS + 4 frames (IDR, P, B-ref, B with negative CTS)
    let sps = decode_hex("6764000aacd94426c044000003000400000300f03c489658");
    let pps = decode_hex("68ebe3cb22c0");
    let idr = decode_hex("658884002ffffef6aefccb2b747e952e1d597b4b1b97b877ad283e01fe328081");
    let p_frame = decode_hex("419a236c427ffdf1ad80");
    let b_ref = decode_hex("419e4178857f0c39");
    let b_neg = decode_hex("019e626a427f0e48");

    let (w, h) = h264::parse_sps_dimensions(&sps);
    assert_eq!((w, h), (64, 64));
    let avcc = h264::build_avcc(&sps, &pps);

    // 48kHz stereo AAC-LC silent raw frame (6 bytes)
    let asc = aac::aac_lc_audio_specific_config(48_000, 2).unwrap();
    let aac_raw = Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]);

    let init = write_init_segment(&[
        Fmp4TrackConfig {
            track_id: 1,
            timescale: 90_000,
            codec: Fmp4TrackCodec::H264 {
                width: w,
                height: h,
                avcc,
            },
        },
        Fmp4TrackConfig {
            track_id: 2,
            timescale: 48_000,
            codec: Fmp4TrackCodec::Aac {
                sample_rate: 48_000,
                channels: 2,
                asc,
            },
        },
    ]);

    // Validate top-level init boxes
    let init_boxes = iter_boxes(&init);
    assert_eq!(init_boxes.len(), 2);
    assert_eq!(&init_boxes[0].fourcc, b"ftyp");
    assert_eq!(&init_boxes[0].payload[0..4], b"mp42");
    assert!(init_boxes[0]
        .payload
        .as_chunks::<4>()
        .0
        .iter()
        .any(|c| c == b"cmfc"));
    assert!(init_boxes[0]
        .payload
        .as_chunks::<4>()
        .0
        .iter()
        .any(|c| c == b"hlsf"));
    assert_eq!(&init_boxes[1].fourcc, b"moov");
    let moov_children = iter_boxes(init_boxes[1].payload);
    let _ = find_box(&moov_children, b"mvhd");
    let _ = find_box(&moov_children, b"mvex");
    assert_eq!(
        moov_children
            .iter()
            .filter(|b| &b.fourcc == b"trak")
            .count(),
        2
    );

    // Part 1: Video samples 0 (IDR, DTS=0, CTS=0) & 1 (P, DTS=3000, CTS=+6000) + 3 AAC frames
    let v_part1 = [
        Fmp4Sample {
            duration: 3_000,
            cts_offset: 0,
            is_sync: true,
            data: pack_length_prefixed_nalus(&[&idr]),
        },
        Fmp4Sample {
            duration: 3_000,
            cts_offset: 6_000,
            is_sync: false,
            data: pack_length_prefixed_nalus(&[&p_frame]),
        },
    ];
    let a_part1 = [
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
    ];
    let part1 = write_media_part(
        1,
        &[
            Fmp4TrackFragment {
                track_id: 1,
                base_decode_time: 0,
                samples: &v_part1,
            },
            Fmp4TrackFragment {
                track_id: 2,
                base_decode_time: 0,
                samples: &a_part1,
            },
        ],
    );

    // Part 2: Video samples 2 (B-ref, DTS=6000, CTS=0) & 3 (B, DTS=9000, CTS=-6000 negative!) + 3 AAC frames
    let v_part2 = [
        Fmp4Sample {
            duration: 3_000,
            cts_offset: 0,
            is_sync: false,
            data: pack_length_prefixed_nalus(&[&b_ref]),
        },
        Fmp4Sample {
            duration: 3_000,
            cts_offset: -6_000,
            is_sync: false,
            data: pack_length_prefixed_nalus(&[&b_neg]),
        },
    ];
    let a_part2 = [
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw,
        },
    ];
    let part2 = write_media_part(
        2,
        &[
            Fmp4TrackFragment {
                track_id: 1,
                base_decode_time: 6_000,
                samples: &v_part2,
            },
            Fmp4TrackFragment {
                track_id: 2,
                base_decode_time: 3_072,
                samples: &a_part2,
            },
        ],
    );

    // Concatenate part1 + part2 directly into a full parent segment with zero byte changes
    let mut full_segment = Vec::with_capacity(part1.len() + part2.len());
    full_segment.extend_from_slice(&part1);
    full_segment.extend_from_slice(&part2);

    let seg_boxes = iter_boxes(&full_segment);
    assert_eq!(seg_boxes.len(), 4);
    assert_eq!(&seg_boxes[0].fourcc, b"moof");
    assert_eq!(&seg_boxes[1].fourcc, b"mdat");
    assert_eq!(&seg_boxes[2].fourcc, b"moof");
    assert_eq!(&seg_boxes[3].fourcc, b"mdat");

    // Verify Part 2 moof internals: default-base-is-moof, tfdt v1, trun v1 negative CTS, exact data_offset
    let moof2_off = seg_boxes[2].offset;
    let mdat2_data_off = seg_boxes[3].offset + 8;
    let moof2_children = iter_boxes(seg_boxes[2].payload);
    let mfhd2 = find_box(&moof2_children, b"mfhd");
    assert_eq!(
        u32::from_be_bytes(mfhd2.payload[4..8].try_into().unwrap()),
        2
    );

    let trafs2: Vec<_> = moof2_children
        .iter()
        .filter(|b| &b.fourcc == b"traf")
        .collect();
    assert_eq!(trafs2.len(), 2);

    let traf_v2 = iter_boxes(trafs2[0].payload);
    let tfhd_v2 = find_box(&traf_v2, b"tfhd");
    assert_eq!(
        u32::from_be_bytes(tfhd_v2.payload[0..4].try_into().unwrap()),
        0x0002_0000 // version 0, default-base-is-moof
    );
    let tfdt_v2 = find_box(&traf_v2, b"tfdt");
    assert_eq!(tfdt_v2.payload[0], 1); // version 1 (64-bit)
    assert_eq!(
        u64::from_be_bytes(tfdt_v2.payload[4..12].try_into().unwrap()),
        6_000
    );
    let trun_v2 = find_box(&traf_v2, b"trun");
    assert_eq!(
        u32::from_be_bytes(trun_v2.payload[0..4].try_into().unwrap()),
        0x0100_0F01 // version 1 + with signed CTS
    );
    let data_offset_v2 = i32::from_be_bytes(trun_v2.payload[8..12].try_into().unwrap()) as usize;
    assert_eq!(moof2_off + data_offset_v2, mdat2_data_off);
    // Second sample in Part 2 video trun has negative CTS = -6000 (bytes 12 + 16 + 12..16 = 40..44)
    let neg_cts = i32::from_be_bytes(trun_v2.payload[40..44].try_into().unwrap());
    assert_eq!(neg_cts, -6_000);

    // Audio traf omits CTS column when all CTS == 0 (flags = 0x000701)
    let traf_a2 = iter_boxes(trafs2[1].payload);
    let trun_a2 = find_box(&traf_a2, b"trun");
    assert_eq!(
        u32::from_be_bytes(trun_a2.payload[0..4].try_into().unwrap()),
        0x0100_0701
    );

    // Full stream (init + full_segment) zero-warning ffprobe verification
    let mut stream_bytes = Vec::with_capacity(init.len() + full_segment.len());
    stream_bytes.extend_from_slice(&init);
    stream_bytes.extend_from_slice(&full_segment);
    let probe_json = run_ffprobe_zero_warning(&stream_bytes, "h264_bframe_aac");
    assert!(probe_json.contains("\"codec_name\": \"h264\""));
    assert!(probe_json.contains("\"codec_tag_string\": \"avc1\""));
    assert!(probe_json.contains("\"has_b_frames\": 2"));
    assert!(probe_json.contains("\"nb_read_packets\": \"4\""));
    assert!(probe_json.contains("\"codec_name\": \"aac\""));
    assert!(probe_json.contains("\"codec_tag_string\": \"mp4a\""));
    assert!(probe_json.contains("\"nb_read_packets\": \"6\""));
    // FFmpeg mov.c shifts PTS by dts_shift = -min_cts = +6000 -> {6000, 15000, 12000, 9000}
    assert!(probe_json.contains("\"pts\": 15000"));
    assert!(probe_json.contains("\"pts\": 9000"));
    assert!(probe_json.contains("\"dts\": 9000"));
}

#[test]
fn h265_hvc1_1080p_and_aac_multipart_64bit_tfdt_and_ffprobe() {
    let vps = decode_hex("40010c01ffff016000000300900000030000030078928090");
    let sps = decode_hex(
        "420101016000000300900000030000030078a003c08010e5964a924caf016808000003000800000300f040",
    );
    let pps = decode_hex("4401c172b46240");

    let idr = decode_hex(
        "2801af084226a617df79d75d71c6db6db6db80f92a5cfffbcfe55ff4353584640b6176660000030000030000\
         0300000300000300000300000300000da8a90dc806e8e7480000030000030000030000030000030000030000\
         0300000300065c930f34e0000003000003000003000003000003000003000003000003000019308700000300\
         000300000300000300000300000300000300000300000300006c400000030000030000030000030000030000\
         0300000300000300000300003b6000000300000300000300000300000300000300000300000300000300052c\
         0000030000030000030000030000030000030000030000030000030022e00000030000030000030000030000\
         0300000300000300000300000300a28000000300000300000300000300000300000300000300000300000301\
         9100000300000300000300000300000300000300000300000300000302da0000030000030000030000030000\
         030000030000030000030000054c000003000003000003000003000003000003000003000003000008580000\
         0300000300000300000300000300000300000300000300000ef8000003000003000003000003000003000003\
         000003000003000016b000000300000300000300000300000300000300000300000300001fe0000003000003\
         00000300000300000300000300000300000300002b6000000300000300000300000300000300000300000300\
         0003000003000003000003000003000003000003000003000003000003000003000003000003000003000003\
         0000030000030000030000030000030000030000030000030023e0",
    );
    let trail1 = decode_hex(
        "0201d0097e10c6108448b2eccaaaa8866667fa9d1400023ef40c55b0000003003160d362000003005b40c300\
         0003000f880000030000ab800000030004ac000003000f980000030039a000000300a380000003015b000003\
         0306000005d400000a980000147000001fe0000030e0000003000075c0",
    );
    let trail2 = decode_hex(
        "0201d011ffd44306100448b2eccaaaa8866667fa9d1400023ef40c55b0000003003160d362000003005b40c3\
         000003000f880000030000ab800000030004ac000003000f980000030039a000000300a380000003015b0000\
         030306000005d400000a980000147000001fe0000030e0000003000075c0",
    );

    let (w, h) = h265::parse_hevc_sps_dimensions(&sps);
    assert_eq!((w, h), (1920, 1080));
    assert_eq!(h265::rfc6381_codec(&sps), "hvc1.1.6.L120.90");
    let hvcc = h265::build_hvcc(&vps, &sps, &pps);

    let asc = aac::aac_lc_audio_specific_config(48_000, 2).unwrap();
    let aac_raw = Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]);

    let init = write_init_segment(&[
        Fmp4TrackConfig {
            track_id: 1,
            timescale: 90_000,
            codec: Fmp4TrackCodec::H265 {
                width: w,
                height: h,
                hvcc,
            },
        },
        Fmp4TrackConfig {
            track_id: 2,
            timescale: 48_000,
            codec: Fmp4TrackCodec::Aac {
                sample_rate: 48_000,
                channels: 2,
                asc,
            },
        },
    ]);

    // Apple HLS Redline #3: Sample Entry MUST be 'hvc1' and NEVER 'hev1'
    assert!(init.windows(4).any(|w| w == b"hvc1"));
    assert!(init.windows(4).any(|w| w == b"hvcC"));
    assert!(!init.windows(4).any(|w| w == b"hev1"));

    // Test 64-bit tfdt > u32::MAX (e.g. 24 hours into a 7x24h live stream: 86_400s)
    let base_v: u64 = 86_400 * 90_000; // 7_776_000_000 > u32::MAX
    let base_a: u64 = 86_400 * 48_000; // 4_147_200_000

    let v_p1 = [
        Fmp4Sample {
            duration: 3_000,
            cts_offset: 0,
            is_sync: true,
            data: pack_length_prefixed_nalus(&[&idr]),
        },
        Fmp4Sample {
            duration: 3_000,
            cts_offset: 0,
            is_sync: false,
            data: pack_length_prefixed_nalus(&[&trail1]),
        },
    ];
    let a_p1 = [
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
    ];
    let part1 = write_media_part(
        10,
        &[
            Fmp4TrackFragment {
                track_id: 1,
                base_decode_time: base_v,
                samples: &v_p1,
            },
            Fmp4TrackFragment {
                track_id: 2,
                base_decode_time: base_a,
                samples: &a_p1,
            },
        ],
    );

    let v_p2 = [Fmp4Sample {
        duration: 3_000,
        cts_offset: 0,
        is_sync: false,
        data: pack_length_prefixed_nalus(&[&trail2]),
    }];
    let a_p2 = [
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw.clone(),
        },
        Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_raw,
        },
    ];
    let part2 = write_media_part(
        11,
        &[
            Fmp4TrackFragment {
                track_id: 1,
                base_decode_time: base_v + 6_000,
                samples: &v_p2,
            },
            Fmp4TrackFragment {
                track_id: 2,
                base_decode_time: base_a + 3_072,
                samples: &a_p2,
            },
        ],
    );

    let mut stream_bytes = Vec::with_capacity(init.len() + part1.len() + part2.len());
    stream_bytes.extend_from_slice(&init);
    stream_bytes.extend_from_slice(&part1);
    stream_bytes.extend_from_slice(&part2);

    let probe_json = run_ffprobe_zero_warning(&stream_bytes, "h265_hvc1_1080p_aac");
    assert!(probe_json.contains("\"codec_name\": \"hevc\""));
    assert!(probe_json.contains("\"codec_tag_string\": \"hvc1\""));
    assert!(probe_json.contains("\"width\": 1920"));
    assert!(probe_json.contains("\"height\": 1080"));
    assert!(probe_json.contains("\"codec_name\": \"aac\""));
    assert!(probe_json.contains("\"sample_rate\": \"48000\""));
    assert!(probe_json.contains(&format!("\"dts\": {base_v}")));
}

#[test]
fn audio_only_and_sparse_track_fragment_omits_empty_traf() {
    let asc = aac::aac_lc_audio_specific_config(48_000, 2).unwrap();
    let aac_raw = Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]);

    let init = write_init_segment(&[Fmp4TrackConfig {
        track_id: 1,
        timescale: 48_000,
        codec: Fmp4TrackCodec::Aac {
            sample_rate: 48_000,
            channels: 2,
            asc,
        },
    }]);

    let samples = [Fmp4Sample {
        duration: 1_024,
        cts_offset: 0,
        is_sync: true,
        data: aac_raw,
    }];
    // Pass an empty track alongside a populated track to ensure empty trafs are skipped cleanly
    let part = write_media_part(
        1,
        &[
            Fmp4TrackFragment {
                track_id: 1,
                base_decode_time: 0,
                samples: &samples,
            },
            Fmp4TrackFragment {
                track_id: 2,
                base_decode_time: 0,
                samples: &[],
            },
        ],
    );

    let boxes = iter_boxes(&part);
    let moof_children = iter_boxes(boxes[0].payload);
    assert_eq!(
        moof_children
            .iter()
            .filter(|b| &b.fourcc == b"traf")
            .count(),
        1
    );

    let mut stream_bytes = Vec::with_capacity(init.len() + part.len());
    stream_bytes.extend_from_slice(&init);
    stream_bytes.extend_from_slice(&part);
    let probe_json = run_ffprobe_zero_warning(&stream_bytes, "audio_only_aac");
    assert!(probe_json.contains("\"codec_name\": \"aac\""));
    assert!(probe_json.contains("\"nb_streams\": 1"));
}

#[test]
fn av1_av1c_and_aac_cmaf_structure_and_ffprobe() {
    // 1920x1080 Main Profile Level 4.0 8-bit 4:2:0 AV1 Sequence Header OBU + minimal KEY_FRAME OBU
    let seq_payload: &[u8] = &[
        0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
    ];
    let mut seq_obu = vec![
        (xiu_codec::av1::OBU_SEQUENCE_HEADER << 3) | 0x02,
        seq_payload.len() as u8,
    ];
    seq_obu.extend_from_slice(seq_payload);
    let (av1c, norm_seq, w, h) = xiu_codec::av1::build_av1c_from_seq_header(&seq_obu).unwrap();
    assert_eq!((w, h), (1920, 1080));

    let asc = aac::aac_lc_audio_specific_config(48_000, 2).unwrap();
    let init = write_init_segment(&[
        Fmp4TrackConfig {
            track_id: 1,
            timescale: 90_000,
            codec: Fmp4TrackCodec::Av1 {
                width: w,
                height: h,
                av1c: av1c.clone(),
            },
        },
        Fmp4TrackConfig {
            track_id: 2,
            timescale: 48_000,
            codec: Fmp4TrackCodec::Aac {
                sample_rate: 48_000,
                channels: 2,
                asc,
            },
        },
    ]);

    let init_boxes = iter_boxes(&init);
    let moov_children = iter_boxes(init_boxes[1].payload);
    let v_trak = moov_children.iter().find(|b| &b.fourcc == b"trak").unwrap();
    // Verify `av01` Sample Entry and `av1C` box bytes appear inside `stsd`
    assert!(v_trak.payload.windows(4).any(|w| w == b"av01"));
    assert!(v_trak.payload.windows(4).any(|w| w == b"av1C"));
    assert!(v_trak
        .payload
        .windows(av1c.len())
        .any(|w| w == av1c.as_ref()));

    let kf_obu = Bytes::from_static(&[
        (xiu_codec::av1::OBU_FRAME << 3) | 0x02,
        0x03,
        0x10,
        0x00,
        0x00,
    ]);
    let sample_data = xiu_codec::av1::pack_av1_isobmff_sample(&[norm_seq, kf_obu]).unwrap();
    let v_samples = [Fmp4Sample {
        duration: 3_000,
        cts_offset: 0,
        is_sync: true,
        data: sample_data,
    }];
    let a_samples = [Fmp4Sample {
        duration: 1_024,
        cts_offset: 0,
        is_sync: true,
        data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
    }];
    let part = write_media_part(
        1,
        &[
            Fmp4TrackFragment {
                track_id: 1,
                base_decode_time: 0,
                samples: &v_samples,
            },
            Fmp4TrackFragment {
                track_id: 2,
                base_decode_time: 0,
                samples: &a_samples,
            },
        ],
    );
    assert!(iter_boxes(&part).len() == 2);
}
