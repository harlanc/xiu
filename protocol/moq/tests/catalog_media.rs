use bytes::Bytes;
use serde_json::json;
use xiu_core::{media::*, ring::TrackCatalog};
use xmoq::{error::MoqError, loc::*, msf::*, varint::encode_varint};

fn catalog(tracks: Vec<MsfTrack>) -> MsfCatalog {
    MsfCatalog {
        tracks,
        ..Default::default()
    }
}

#[test]
fn inferred_roles_and_in_band_tracks_without_init_data() {
    for (tag, codec) in [
        ("avc1", VideoCodec::H264),
        ("avc3", VideoCodec::H264),
        ("hvc1", VideoCodec::H265),
        ("hev1", VideoCodec::H265),
        ("av01", VideoCodec::Av1),
    ] {
        let mut track = MsfTrack::new_loc("picture", "video");
        track.role = None;
        track.codec = Some(tag.into());
        track.width = Some(640);
        track.height = Some(360);
        let mut alt = track.clone();
        alt.name = "alt".into();
        let video = catalog(vec![track, alt])
            .resolve_tracks()
            .unwrap()
            .video
            .unwrap();
        assert_eq!(video.codec, codec);
        assert_eq!(video.track_name, "picture");
        assert_eq!(
            (video.coded_width, video.coded_height),
            (Some(640), Some(360))
        );
        assert_eq!(video.config, None);
    }
    for tag in ["opus", "opus.1", "mp4a.40.2"] {
        let mut track = MsfTrack::new_loc("sound", "audio");
        track.role = None;
        track.codec = Some(tag.into());
        track.samplerate = Some(48000);
        let audio = catalog(vec![track])
            .resolve_tracks()
            .unwrap()
            .audio
            .unwrap();
        assert_eq!(
            audio.codec,
            if tag.starts_with("opus") {
                AudioCodec::Opus
            } else {
                AudioCodec::Aac
            }
        );
    }
    let mut unknown = MsfTrack::new_loc("info", "metadata");
    let explicit = unknown.clone();
    unknown.role = None;
    unknown.codec = Some("text".into());
    assert_eq!(
        catalog(vec![unknown, explicit]).resolve_tracks().unwrap(),
        ResolvedMsfTracks::default()
    );
}

#[test]
fn invalid_media_metadata_is_not_silently_accepted() {
    for (role, tag) in [
        ("video", "avc1"),
        ("video", "hvc1"),
        ("video", "av01"),
        ("audio", "mp4a.40.2"),
        ("audio", "opus"),
    ] {
        let mut track = MsfTrack::new_loc("test", role);
        for value in [None, Some("unknown"), Some(tag)] {
            track.codec = value.map(String::from);
            track.init_data = Some(Bytes::from_static(&[255]));
            assert!(
                catalog(vec![track.clone()]).resolve_tracks().is_err(),
                "{tag} {value:?}"
            );
        }
    }
    let mut a = MsfTrack::new_loc("audio", "audio");
    a.codec = Some("mp4a.40.2".into());
    for rate in [None, Some(0), Some(123)] {
        a.samplerate = rate;
        assert!(catalog(vec![a.clone()]).resolve_tracks().is_err());
    }
    a.packaging = "cmaf".into();
    assert!(catalog(vec![a])
        .resolve_tracks()
        .unwrap_err()
        .to_string()
        .contains("packaging"));
}

#[test]
fn shared_init_reference_budget_versions_and_conflicts() {
    let track = json!({"name":"audio","packaging":"loc","initRef":"a"});
    let mut doc = json!({"version":1.0,"initDataList":[{"id":"a","type":"inline","data":"QQ"}],"tracks":[track,track]});
    let parsed = MsfCatalog::from_json_bytes(doc.to_string().as_bytes()).unwrap();
    assert_eq!(parsed.tracks[0].init_data.as_deref(), Some(&b"A"[..]));
    assert_eq!(parsed.tracks[0].init_data, parsed.tracks[1].init_data);
    let encoded: serde_json::Value =
        serde_json::from_slice(&parsed.to_json_bytes().unwrap()).unwrap();
    assert_eq!(encoded["initDataList"].as_array().unwrap().len(), 1);
    for v in [json!(-1), json!(1.2), json!(""), json!(true)] {
        doc["version"] = v;
        assert!(MsfCatalog::from_json_bytes(doc.to_string().as_bytes()).is_err());
    }
    doc["version"] = json!("draft-01");
    for (kind, inline, data) in [
        ("external", "QQ", "QQ"),
        ("inline", "QQ", "Qg"),
        ("inline", "!", "!"),
    ] {
        doc["initDataList"][0]["type"] = json!(kind);
        doc["initDataList"][0]["data"] = json!(data);
        doc["tracks"][0]["initData"] = json!(inline);
        assert!(MsfCatalog::from_json_bytes(doc.to_string().as_bytes()).is_err());
    }
    doc["tracks"][0].as_object_mut().unwrap().remove("initData");
    doc["initDataList"][0]["data"] = json!("A".repeat(MAX_MSF_CATALOG_BYTES / 2 + 4));
    assert!(MsfCatalog::from_json_bytes(doc.to_string().as_bytes())
        .unwrap_err()
        .to_string()
        .contains("exceeds byte limit"));
    assert!(matches!(
        MsfCatalog::from_json_bytes(&vec![0; MAX_MSF_CATALOG_BYTES + 1]),
        Err(MoqError::MessageTooLarge(_))
    ));
}

const SEQUENCE: &[u8] = &[10, 11, 0, 0, 0, 0x42, 0xab, 0xbf, 0xc3, 0x77, 6, 0x80, 0x40];

#[test]
fn incomplete_hub_metadata_uses_codec_fallbacks() {
    for cfg in [
        AudioCodecConfig::Aac {
            asc: Bytes::new(),
            sample_rate: 44100,
            channels: 2,
        },
        AudioCodecConfig::Aac {
            asc: Bytes::from_static(&[0x12, 0x10]),
            sample_rate: 0,
            channels: 0,
        },
        AudioCodecConfig::Opus {
            sample_rate: 0,
            channels: 1,
        },
        AudioCodecConfig::G711 {
            is_alaw: true,
            sample_rate: 8000,
            channels: 1,
        },
    ] {
        let hub = TrackCatalog {
            version: 1,
            video: None,
            audio: Some(cfg.clone().into()),
            metadata: None,
        };
        let msf = MsfCatalog::from_track_catalog(&hub, None);
        match cfg {
            AudioCodecConfig::G711 { .. } => assert!(msf.tracks.is_empty()),
            AudioCodecConfig::Opus { .. } => assert_eq!(msf.tracks[0].samplerate, Some(48000)),
            _ => assert_eq!(msf.tracks[0].samplerate, Some(44100)),
        }
    }
    for header in [Bytes::from_static(SEQUENCE), Bytes::new()] {
        let cfg = VideoCodecConfig::Av1 {
            seq_header_obu: header.clone(),
            raw_av1c: Bytes::new(),
            width: 0,
            height: 0,
        };
        let hub = TrackCatalog {
            version: 1,
            video: Some(cfg.into()),
            audio: None,
            metadata: None,
        };
        let msf = MsfCatalog::from_track_catalog(&hub, None);
        assert_eq!(msf.tracks[0].init_data.is_some(), !header.is_empty());
    }
}

fn object(data: &[u8]) -> Bytes {
    LocFrame::with_micros(10, Bytes::copy_from_slice(data))
        .unwrap()
        .encode()
        .unwrap()
}

#[test]
fn loc_rescales_time_and_checks_property_bounds() {
    let mut f = LocFrame::with_micros(90000, Bytes::new()).unwrap();
    f.timescale = Some(90000);
    assert_eq!(
        LocFrame::decode(f.encode().unwrap()).unwrap().pts_us,
        1000000
    );
    f.timescale = Some(1);
    f.timestamp = (1 << 62) - 1;
    assert!(LocFrame::decode(f.encode().unwrap()).is_err());
    for data in [&[][..], &[2, 0], &[1, 64], &[1, 2], &[2, 8, 0], &[2, 1, 5]] {
        assert!(LocFrame::decode(Bytes::copy_from_slice(data)).is_err());
    }
    let mut b = Vec::new();
    encode_varint(130, &mut b).unwrap();
    b.extend([0; 130]);
    assert!(LocFrame::decode(b.into())
        .unwrap_err()
        .to_string()
        .contains("too many"));
}

#[test]
fn video_configuration_is_emitted_only_on_change() {
    let annex_b = &[
        0, 0, 0, 1, 0x40, 1, 12, 0, 0, 0, 1, 0x42, 1, 1, 0, 0, 0, 1, 0x44, 1, 0xc0, 0, 0, 0, 1,
        0x26, 1, 0x80,
    ];
    for (codec, raw) in [
        (VideoCodec::H265, &annex_b[..]),
        (VideoCodec::Av1, SEQUENCE),
    ] {
        let mut up = LocVideoUnpacker::new(codec, None, None);
        let first = up.unpack(object(raw)).unwrap().unwrap();
        assert!(first.discovered_config.is_some(), "{codec:?}");
        assert!(up
            .unpack(object(raw))
            .unwrap()
            .unwrap()
            .discovered_config
            .is_none());
        let mut seeded = LocVideoUnpacker::new(codec, None, first.discovered_config);
        assert!(seeded
            .unpack(object(raw))
            .unwrap()
            .unwrap()
            .discovered_config
            .is_none());
    }
    for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
        assert!(LocVideoUnpacker::new(codec, None, None)
            .unpack(object(&[0xff]))
            .is_err());
    }
    assert!(LocAudioUnpacker::new(AudioCodec::Opus)
        .unpack(object(&[]))
        .unwrap()
        .is_none());
}

#[test]
fn empty_or_non_media_frames_are_not_sent() {
    let mut norm = LocPtsNormalizer::default();
    for payload in [
        FramePayload::MetaData {
            properties: Default::default(),
        },
        FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::new(),
        },
    ]
    .into_iter()
    .chain(
        [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1].map(|codec| FramePayload::Video {
            codec,
            is_keyframe: false,
            units: vec![Bytes::new()].into(),
            total_bytes: 0,
        }),
    ) {
        let frame = MediaFrame {
            dts_us: 1,
            pts_us: 1,
            payload,
        };
        assert!(pack_media_frame(&frame, &mut norm).unwrap().is_none());
    }
}
