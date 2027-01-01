use bytes::Bytes;
use smallvec::SmallVec;
use xiu_core::media::{AudioCodecConfig, FramePayload, VideoCodecConfig};
use xrtp::UnpackedItem;
use xrtsp::{
    global_trait::{Marshal, Unmarshal},
    rtsp_track::{RtspTrack, TrackType},
    sdp::{
        fmtp::{decode_b64_param, Fmtp},
        rtpmap::RtpMap,
        Bandwidth, Sdp, SdpMediaInfo,
    },
};

#[test]
fn static_payload_types_preserve_g711_law_and_audio_payload() {
    for (pt, is_alaw, name) in [(0, false, "PCMU"), (8, true, "PCMA")] {
        let sdp = Sdp::unmarshal(&format!("m=audio 0 RTP/AVP {pt}\r\n")).unwrap();
        let expected = AudioCodecConfig::G711 {
            is_alaw,
            sample_rate: 8000,
            channels: 1,
        };
        assert_eq!(sdp.extract_codec_configs(), (None, Some(expected.clone())));
        for sample_rate in [8000, 0] {
            let audio = AudioCodecConfig::G711 {
                is_alaw,
                sample_rate,
                channels: 0,
            };
            let generated = Sdp::from_track_catalog(None, Some(&audio)).marshal();
            assert!(generated.contains(&format!("a=rtpmap:{pt} {name}/8000/1")));
            assert_eq!(
                Sdp::unmarshal(&generated)
                    .unwrap()
                    .extract_codec_configs()
                    .1,
                Some(expected.clone())
            );
        }
        verify_audio_rtp(&sdp.medias[0]);
    }
}

fn verify_audio_rtp(media: &SdpMediaInfo) {
    let (kind, mut track) = RtspTrack::from_sdp_media(media).unwrap();
    assert_eq!(kind, TrackType::Audio);
    assert!(!track.matches_setup_uri("rtsp://localhost/live/a", false));
    assert!(track.matches_setup_uri("rtsp://localhost/live/a", true));
    let audio = Bytes::from_static(&[1, 2, 3, 4]);
    let mut packets = SmallVec::new();
    let channel = &mut track.rtp_channel;
    channel.pack_video(&[], false, None, 0, &mut packets);
    assert!(packets.is_empty());
    channel.pack_audio(&audio, 1024, &mut packets);
    assert_eq!(packets.len(), 1);
    let pkt = packets.pop().unwrap().into_rtc_packet();
    let mut output = SmallVec::new();
    channel.unpack_packet(&pkt, &mut output).unwrap();
    channel.flush_unpacker(&mut output);
    assert!(output.iter().any(|item|matches!(item,UnpackedItem::Frame(f) if matches!(&f.payload,FramePayload::Audio{data,..} if data==&audio))));
    track.rtcp_channel.on_rtp(&pkt);
    assert!(track
        .rtcp_channel
        .on_rtcp_bytes(Bytes::from_static(&[0]))
        .is_none());
}

#[test]
fn missing_audio_parameters_and_deferred_aac_config() {
    let opus = Sdp::unmarshal("m=audio 0 RTP/AVP 111\na=rtpmap:111 opus\na=control:*\n").unwrap();
    assert_eq!(
        opus.extract_codec_configs().1,
        Some(AudioCodecConfig::Opus {
            sample_rate: 48000,
            channels: 2
        })
    );
    verify_audio_rtp(&opus.medias[0]);
    let aac = Sdp::unmarshal(
        "m=audio 0 RTP/AVP 97\na=fmtp:97 config=1210\na=rtpmap:97 MPEG4-GENERIC/48000\n",
    )
    .unwrap();
    assert!(matches!(
        aac.extract_codec_configs().1,
        Some(AudioCodecConfig::Aac {
            sample_rate: 44100,
            channels: 2,
            ..
        })
    ));
    verify_audio_rtp(&aac.medias[0]);
    let missing = Sdp::unmarshal("m=audio 0 RTP/AVP 97\na=rtpmap:97 MPEG4-GENERIC\n").unwrap();
    assert!(
        matches!(missing.extract_codec_configs().1,Some(AudioCodecConfig::Aac{sample_rate:48000,channels:2,asc}) if !asc.is_empty())
    );
    let audio = AudioCodecConfig::Aac {
        asc: Bytes::new(),
        sample_rate: 0,
        channels: 0,
    };
    let synthetic = Sdp::from_track_catalog(None, Some(&audio));
    assert!(synthetic.marshal().contains("MPEG4-GENERIC/48000/1"));
    assert!(
        matches!(synthetic.extract_codec_configs().1,Some(AudioCodecConfig::Aac{asc,..}) if !asc.is_empty())
    );
}

#[test]
fn hevc_parameter_sets_round_trip_and_configure_packetizer() {
    let video = VideoCodecConfig::H265 {
        vps: Bytes::from_static(&[0x40, 1, 12]),
        sps: Bytes::from_static(&[0x42, 1, 1, 2]),
        pps: Bytes::from_static(&[0x44, 1, 1]),
        width: 0,
        height: 0,
    };
    let wire = Sdp::from_track_catalog(Some(&video), None).marshal();
    assert!(wire.contains("H265/90000"));
    let parsed = Sdp::unmarshal(&wire).unwrap();
    let Some(VideoCodecConfig::H265 { vps, sps, pps, .. }) = parsed.extract_codec_configs().0
    else {
        panic!("no HEVC parameters")
    };
    assert_eq!(&vps[..], &[0x40, 1, 12]);
    assert_eq!(&sps[..], &[0x42, 1, 1, 2]);
    assert_eq!(&pps[..], &[0x44, 1, 1]);
    let (_, mut track) = RtspTrack::from_sdp_media(&parsed.medias[0]).unwrap();
    assert!(track.matches_setup_uri("/live/a/streamid=0?session=1", false));
    let channel = &mut track.rtp_channel;
    channel.seed_video_config(&video);
    let mut out = SmallVec::new();
    let nal = Bytes::from_static(&[0x26, 1, 0x88]);
    channel.pack_audio(&nal, 0, &mut out);
    assert!(out.is_empty());
    channel.pack_video(std::slice::from_ref(&nal), true, None, 9000, &mut out);
    let mut frames = SmallVec::new();
    for piece in out {
        channel
            .unpack_packet(&piece.into_rtc_packet(), &mut frames)
            .unwrap();
    }
    channel.flush_unpacker(&mut frames);
    assert!(frames.iter().any(|x|matches!(x,UnpackedItem::Frame(f) if matches!(&f.payload,FramePayload::Video{units,..} if units.contains(&nal)))));
}

#[test]
fn media_bandwidth_attributes_defaults_and_unsupported_tracks() {
    let sdp = Sdp::unmarshal("ignored\nv=bad\nz=unknown\na=recvonly\nm=video 0 RTP/AVP 96\nb=AS:256\na=rtpmap:96 H264\na=sendonly\na=framerate:25\nm=application 0 RTP/AVP 100\na=rtpmap:100 opus/48000/2\nm=audio 0 RTP/AVP 127\na=rtpmap:127 OTHER/16000\n").unwrap();
    let text = sdp.marshal();
    for expected in [
        "s=xiu",
        "o=- 0 1 IN IP4 0.0.0.0",
        "c=IN IP4 0.0.0.0",
        "t=0 0",
        "a=recvonly",
        "b=AS:256",
        "a=sendonly",
        "a=framerate:25",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert_eq!(sdp.extract_codec_configs(), (None, None));
    assert_eq!(
        RtspTrack::from_sdp_media(&sdp.medias[0])
            .unwrap()
            .1
            .rtp_channel
            .codec_info
            .sample_rate,
        90000
    );
    for media in &sdp.medias[1..] {
        assert!(RtspTrack::from_sdp_media(media).is_none())
    }
    assert_eq!(
        Bandwidth::unmarshal("AS:bad").unwrap().marshal(),
        "AS:0\r\n"
    );
    assert!(SdpMediaInfo::unmarshal("audio bad RTP/AVP invalid")
        .unwrap()
        .fmts
        .is_empty());
    assert_eq!(RtpMap::unmarshal("x opus/bad").unwrap().clock_rate, 0);
    let short = VideoCodecConfig::H264 {
        sps: Bytes::new(),
        pps: Bytes::new(),
        width: 0,
        height: 0,
    };
    assert!(Sdp::from_track_catalog(Some(&short), None)
        .marshal()
        .contains("profile-level-id=42C01F"));
}

#[test]
fn fmtp_ignores_unknown_parameters_and_uses_codec_defaults() {
    for codec in ["H264", "HEVC", "MPEG4-GENERIC", "unknown"] {
        assert!(Fmtp::new(codec, "96").is_none());
    }
    assert_eq!(decode_b64_param(" Zg "), Some(vec![b'f']));
    assert!(decode_b64_param("%%%").is_none());
    let malformed = "x flag;unknown=42;packetization-mode=no;sprop-parameter-sets=%,%;sizeLength=bad;indexLength=bad;indexDeltaLength=bad;config=xx";
    let h264 = Fmtp::new("H264", malformed).unwrap().marshal();
    assert!(!h264.contains("sprop-parameter-sets"));
    let hevc = Fmtp::new("HEVC", malformed).unwrap().marshal();
    assert!(hevc.contains("sprop-vps="));
    let aac = Fmtp::new("MPEG4-GENERIC", malformed).unwrap().marshal();
    assert!(aac.contains(
        "profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3"
    ));
    assert_eq!(
        Fmtp::new("AV1", "96 invalid;other=1").unwrap().marshal(),
        "96 profile=0\r\n"
    );
    assert_eq!(
        Fmtp::new("AV1", "96 profile=1;level-idx=8;tier=0")
            .unwrap()
            .marshal(),
        "96 profile=1;level-idx=8;tier=0\r\n"
    );
}
