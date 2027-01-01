use bytes::Bytes;
use serde_json::json;
use smallvec::SmallVec;
use xflv::{
    amf0::{
        amf0_reader::Amf0Reader, amf0_to_json, amf0_writer::Amf0Writer, json_to_amf0,
        Amf0ValueType as Amf,
    },
    eflv::*,
};
use xiu_core::{media::*, ring::TrackCatalog};

fn video(bytes: &[u8]) -> Vec<DemuxedFlvVideo> {
    demux_video_tag(Bytes::copy_from_slice(bytes), &mut 4, &mut 4).into_vec()
}
fn audio(bytes: &[u8]) -> Option<DemuxedFlvAudio> {
    demux_audio_tag(Bytes::copy_from_slice(bytes), &mut 2)
}
#[test]
fn nested_amf_and_ecma_array_boundaries() {
    let value = json!({"tags":["hdr",null,true,1.5],"stream":{"id":"test"}});
    let mut writer = Amf0Writer::new();
    let long = "x".repeat(65536);
    writer
        .write_anys(&[
            json_to_amf0(&value).unwrap(),
            Amf::LongUTF8String(long.clone()),
            Amf::Undefined,
            Amf::END,
        ])
        .unwrap();
    assert_eq!(writer.len(), writer.get_current_bytes().len());
    let mut reader = Amf0Reader::new(writer.get_current_bytes());
    assert_eq!(amf0_to_json(reader.read_any().unwrap()), Some(value));
    assert_eq!(amf0_to_json(reader.read_any().unwrap()), Some(json!(long)));
    assert_eq!(amf0_to_json(reader.read_any().unwrap()), Some(json!(null)));
    assert_eq!(amf0_to_json(reader.read_any().unwrap()), None);

    let map = [(long, Amf::Null)].into_iter().collect();
    assert_eq!(
        writer.write_object(&map).unwrap_err().to_string(),
        "normal string too long"
    );
    assert!(writer.write_eacm_array(&map).is_err());
    // The terminator determines the number of entries even if the declared count is stale.
    let ecma = [8, 0, 0, 0, 2, 0, 1, b'a', 1, 1, 0, 0, 9];
    assert_eq!(
        amf0_to_json(Amf0Reader::new(&ecma).read_any().unwrap()),
        Some(json!({"a":true}))
    );
    for n in 1..ecma.len() {
        assert!(Amf0Reader::new(&ecma[..n]).read_any().is_err(), "{n}");
    }
    assert!(matches!(
        Amf0Reader::new(&[9]).read_any().unwrap(),
        Amf::END
    ));
    for (bad, reason) in [
        (&[255][..], "unknown marker"),
        (&[0], "not enough"),
        (&[2, 0, 1, 255], "parser string"),
    ] {
        assert!(Amf0Reader::new(bad)
            .read_any()
            .unwrap_err()
            .to_string()
            .contains(reason));
    }
    assert_eq!(
        Amf0Reader::new(&[5])
            .read_with_type(0)
            .unwrap_err()
            .to_string(),
        "wrong type"
    );
}

#[test]
fn multitrack_selects_primary_codec_and_rejects_truncated_headers() {
    for header in [
        &b"\x95\x01Opus\0"[..],
        b"\x95\x11Opus\x02\0\0\x01x\0\0\0\x01",
        b"\x95\x21mp4a\x02\0\0\x01xOpus\0\0\0\x01",
    ] {
        assert!(
            matches!(audio(&[header,b"z"].concat()),Some(DemuxedFlvAudio::Frame{codec:AudioCodec::Opus,data,..}) if data==b"z"[..])
        );
    }
    for bytes in [
        &b"\x95"[..],
        b"\x95\x05",
        b"\x95\x07",
        b"\x95\x31",
        b"\x95\x01Opus",
        b"\x95\x01Opus\x01x",
        b"\x95\x11",
        b"\x95\x11Opus\x01\0\0\0",
        b"\x95\x11Opus\0\0\0\x02x",
        b"\x95\x21Opus\0\0\0\x02x",
        b"\x95\x21Opus\x01\0\0\x01x",
        b"\x97",
        b"\x97\xff",
        b"\x97\xff\0\x04x",
        b"\x91",
        b"\x91Opus",
        b"\x94Opus\0\0",
        b"\x90bad!",
        b"\x91bad!x",
        b"\x93Opus",
        b"\xa0",
        b"\xaf\x02",
        b"\x10",
        b"",
    ] {
        assert!(audio(bytes).is_none(), "{bytes:?}");
    }
    assert!(matches!(
        audio(b"\x97\xff\0\x02\xff\xff\xff\x01mp4ax"),
        Some(DemuxedFlvAudio::Frame {
            codec: AudioCodec::Aac,
            nano_offset_ns: 999999,
            ..
        })
    ));
    let mut channels = 1;
    assert!(matches!(
        demux_audio_tag(Bytes::from_static(b"\x94Opus\0\x06"), &mut channels),
        Some(DemuxedFlvAudio::MultichannelConfig { channels: 6 })
    ));
    assert_eq!(channels, 6);
    assert!(matches!(
        audio(b"\x92Opus"),
        Some(DemuxedFlvAudio::SequenceEnd)
    ));
}

#[test]
fn audio_formats_keep_codec_and_payload() {
    let mut out = SmallVec::new();
    let pref = FlvMuxPreference::LEGACY;
    for (codec, header) in [
        (AudioCodec::Pcma, 0x72),
        (AudioCodec::Pcmu, 0x82),
        (AudioCodec::Opus, 0xdf),
    ] {
        encode_audio_frame_body(codec, &Bytes::from_static(b"a"), pref, &mut out);
        let raw = out.concat();
        assert_eq!(raw, [header, b'a']);
        match audio(&raw).unwrap() {
            DemuxedFlvAudio::LegacyG711 {
                is_alaw,
                channels: 1,
                data,
            } => {
                assert_eq!(is_alaw, codec == AudioCodec::Pcma);
                assert_eq!(data, b"a"[..]);
            }
            DemuxedFlvAudio::Frame {
                codec: AudioCodec::Opus,
                data,
                ..
            } => {
                assert_eq!(codec, AudioCodec::Opus);
                assert_eq!(data, b"a"[..]);
            }
            event => panic!("{event:?}"),
        }
    }
    let opus = AudioCodecConfig::Opus {
        sample_rate: 48000,
        channels: 1,
    };
    encode_audio_seq_body(&opus, pref, &mut out);
    assert!(out.is_empty());
    encode_audio_seq_body(&opus, Default::default(), &mut out);
    assert!(matches!(audio(&out.concat()),Some(DemuxedFlvAudio::Config(cfg)) if cfg==opus));
    assert!(matches!(
        audio(b"\x90mp4a\x12\x10"),
        Some(DemuxedFlvAudio::Config(AudioCodecConfig::Aac {
            sample_rate: 44100,
            channels: 2,
            ..
        }))
    ));
    encode_audio_frame_body(AudioCodec::Aac, &Bytes::new(), pref, &mut out);
    assert!(out.is_empty());
}

#[test]
fn legacy_hevc_and_enhanced_avc() {
    let mut out = SmallVec::new();
    let pref = FlvMuxPreference::LEGACY;
    let sps = Bytes::from_static(&[
        0x42, 1, 1, 1, 96, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 0x78, 0xa0, 3, 0xc0, 0x80, 0x10,
        0xe5, 0x96, 0x56, 0x69, 0x24,
    ]);
    let cfg = VideoCodecConfig::H265 {
        vps: Bytes::from_static(&[0x40, 1, 12, 1, 255, 255]),
        sps: sps.clone(),
        pps: Bytes::from_static(&[0x44, 1, 0xc1, 0x73, 0xd1, 0x89]),
        width: 1920,
        height: 1080,
    };
    encode_video_seq_body(&cfg, pref, &mut out);
    assert!(
        matches!(video(&out.concat()).as_slice(),[DemuxedFlvVideo::Config(VideoCodecConfig::H265{sps:got,..})] if *got==sps)
    );
    encode_video_frame_body(
        VideoCodec::H265,
        true,
        &[Bytes::from_static(&[0x26, 1, 2])],
        -11,
        pref,
        &mut out,
    );
    assert!(matches!(
        video(&out.concat()).as_slice(),
        [DemuxedFlvVideo::Frame {
            codec: VideoCodec::H265,
            total_bytes: 3,
            cts_ms: -11,
            ..
        }]
    ));
    encode_video_frame_body(VideoCodec::H265, true, &[], 0, pref, &mut out);
    assert!(out.is_empty());
    let avcc = xiu_codec::h264::build_avcc(&[0x67, 0x42, 0, 30, 0x80], &[0x68, 1]);
    assert!(matches!(
        video(&[&b"\x90avc1"[..], &avcc].concat()).as_slice(),
        [DemuxedFlvVideo::Config(VideoCodecConfig::H264 { .. })]
    ));
    assert!(matches!(
        video(b"\x96\x03avc1\0\0\0\0\x02\x65x").as_slice(),
        [DemuxedFlvVideo::Frame {
            codec: VideoCodec::H264,
            total_bytes: 2,
            ..
        }]
    ));
    for end in [b"\x92avc1", b"\x17\x02\0\0\0", b"\x1c\x02\0\0\0"] {
        assert!(matches!(
            video(end).as_slice(),
            [DemuxedFlvVideo::SequenceEnd]
        ));
    }
    for tag in [
        &b""[..],
        b"\x17",
        b"\x17\x03\0\0\0",
        b"\x1c\x03\0\0\0",
        b"\x11abcd",
        b"\x97",
        b"\xd0avc1",
        b"\x91",
        b"\x91hvc1",
        b"\x90junk",
        b"\x91junk",
        b"\x9favc1",
    ] {
        assert!(video(tag).is_empty(), "{tag:?}");
    }
}

#[test]
fn av1_inband_config_and_metadata_codec_ids() {
    let events = video(b"\x91av01\x0a\x0b\0\0\0\x42\xab\xbf\xc3\x77\x06\x80\x40");
    let [DemuxedFlvVideo::Config(cfg), DemuxedFlvVideo::Frame {
        codec: VideoCodec::Av1,
        ..
    }] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    let metadata = |value| MediaFrame {
        pts_us: 0,
        dts_us: 0,
        payload: FramePayload::MetaData {
            properties: std::sync::Arc::new(serde_json::from_value(value).unwrap()),
        },
    };
    let frame = metadata(
        json!({"tags":[true,null,"sample"],INTERNAL_ERTMP_COLOR_INFO_KEY:{"fourcc":"av01","colorInfo":{"custom":[true,null,"hdr"]}}}),
    );
    for (audio, id) in [
        (
            AudioCodecConfig::G711 {
                is_alaw: true,
                sample_rate: 8000,
                channels: 1,
            },
            7.,
        ),
        (
            AudioCodecConfig::G711 {
                is_alaw: false,
                sample_rate: 8000,
                channels: 1,
            },
            8.,
        ),
        (
            AudioCodecConfig::Opus {
                sample_rate: 48000,
                channels: 2,
            },
            13.,
        ),
    ] {
        let tracks = TrackCatalog {
            version: 1,
            video: Some(cfg.clone().into()),
            audio: Some(audio.into()),
            metadata: None,
        };
        let body =
            encode_on_metadata_body(Some(&frame), Some(&tracks), FlvMuxPreference::LEGACY).unwrap();
        let values = Amf0Reader::new(&body).read_all().unwrap();
        let map = amf0_to_json(values[1].clone()).unwrap();
        assert_eq!(map["audiocodecid"], id);
        assert_eq!(map["videocodecid"], make_fourcc_f64(FOURCC_AV01));
        assert_eq!(map["width"], 1920.);
        assert_eq!(map["height"], 1080.);
        assert_eq!(map["tags"], json!([true, null, "sample"]));
        assert!(map.get(INTERNAL_ERTMP_COLOR_INFO_KEY).is_none());
    }
    assert!(encode_on_metadata_body(None, None, Default::default()).is_none());
    let mut out = SmallVec::new();
    encode_color_info_body(&frame, Default::default(), &mut out);
    assert!(
        matches!(video(&out.concat()).as_slice(),[DemuxedFlvVideo::ColorInfo{color_info:Some(ci),..}] if ci["custom"]==json!([true,null,"hdr"]))
    );
    encode_color_info_body(&frame, FlvMuxPreference::LEGACY, &mut out);
    assert!(out.is_empty());
    for wrapper in [
        json!(null),
        json!({}),
        json!({"fourcc":"x"}),
        json!({"fourcc":"av01"}),
    ] {
        encode_color_info_body(
            &metadata(json!({INTERNAL_ERTMP_COLOR_INFO_KEY:wrapper})),
            Default::default(),
            &mut out,
        );
        assert!(out.is_empty());
    }
    for (val, reset) in [
        (Amf::Object(Default::default()), true),
        (Amf::Boolean(true), false),
    ] {
        let mut w = Amf0Writer::new();
        w.write_anys(&[Amf::Null, Amf::UTF8String("colorInfo".into()), val])
            .unwrap();
        let got = video(&[&b"\x94av01"[..], w.get_current_bytes()].concat());
        assert_eq!(
            matches!(
                got.as_slice(),
                [DemuxedFlvVideo::ColorInfo {
                    color_info: None,
                    ..
                }]
            ),
            reset
        );
    }
}
