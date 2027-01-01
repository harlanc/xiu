use bytes::Bytes;
use smallvec::SmallVec;
use std::sync::atomic::Ordering;
use xiu_core::{io::VectoredPacketQueue, media::*, ring::GopRingBuffer};
use xrtp::*;

fn packet(data: &[u8]) -> RtpPacket {
    RtpPacket {
        header: RtpHeader {
            ssrc: 13,
            version: 2,
            marker: true,
            ..Default::default()
        },
        payload: Bytes::copy_from_slice(data),
    }
}

#[test]
fn aac_lengths_and_rtp_framing() {
    let mut pack = AacRtpPacker::new(97, 11, 65535);
    let mut dep = AacRtpDepacketizer::new(48000);
    let mut pieces = SmallVec::new();
    pack.pack_frame(&Bytes::new(), 0, &mut pieces);
    assert!(pieces.is_empty());
    let ring = GopRingBuffer::new(8);
    let cfg = AudioCodecConfig::Aac {
        sample_rate: 48000,
        channels: 2,
        asc: Bytes::from_static(&[0x11, 0x90]),
    };
    push_unpacked_to_ring([UnpackedItem::AudioConfig(cfg.clone())], &ring);
    assert_eq!(ring.tracks.load().audio.as_deref(), Some(&cfg));
    let mut out = SmallVec::new();
    for data in [&[0][..], &[0, 32, 0, 0], &[0, 16, 0, 8]] {
        let pkt = packet(data);
        assert!(dep.unpack(&pkt, &mut out).is_err());
        dep.push_rtp(&pkt, &ring);
    }
    dep.unpack(&packet(&[0, 16, 0, 0]), &mut out).unwrap();
    assert!(out.is_empty());
    let raw = Bytes::from(vec![9; 257]);
    pack.pack_frame(&raw, 8000, &mut pieces);
    let mut piece = pieces.pop().unwrap();
    assert_eq!(&piece.prefix[..], &[0, 16, 8, 8]);
    piece.header.csrc = vec![1, 2, 3, 4, 5];
    let mut queue = VectoredPacketQueue::new();
    piece.enqueue_tcp_interleaved(3, &mut queue);
    assert_eq!(queue.queued_bytes(), piece.rtp_len() + 4);
    let pkt = parse_rtp_packet(piece.to_rtp_bytes()).unwrap();
    dep.push_rtp(&pkt, &ring);
    assert_eq!(ring.in_bytes.load(Ordering::Relaxed), 257);
    let mut padded = piece.to_rtp_bytes().to_vec();
    padded[0] |= 0x20;
    padded.push(0);
    assert!(parse_rtp_packet(padded.into()).is_err());
    let mut rawpack = RawAudioRtpPacker::new(8, 1, 1);
    for data in [Bytes::new(), raw.clone()] {
        rawpack.pack_frame(&data, 1, &mut pieces);
    }
    assert_eq!(pieces.len(), 1);
    let mut pcm = RawAudioRtpDepacketizer::new(AudioCodec::Pcma, 8000);
    pcm.unpack(&packet(&[]), &mut out);
    assert!(out.is_empty());
    pcm.unpack(&pieces.pop().unwrap().into_rtc_packet(), &mut out);
    assert!(
        matches!(&out[0],UnpackedItem::Frame(MediaFrame{payload:FramePayload::Audio{data,..},..}) if data==&raw)
    );
}

#[test]
fn avc_aggregation_layouts_and_truncation() {
    let mut dep = H264RtpDepacketizer::new(90000);
    let mut out = SmallVec::new();
    for bad in [
        &[25][..],
        &[24, 0, 4, 1],
        &[26, 0],
        &[27, 0, 0, 0, 2, 1, 2],
        &[28],
    ] {
        assert!(dep.unpack(&packet(bad), &mut out).is_err(), "{bad:?}");
    }
    for good in [
        &[24, 0, 0, 0, 2, 0x65, 7][..],
        &[25, 0, 0, 0, 2, 0x65, 7],
        &[26, 0, 0, 0, 5, 0, 0, 1, 0x65, 7],
        &[27, 0, 0, 0, 6, 0, 0, 0, 1, 0x65, 7],
    ] {
        dep.unpack(&packet(good), &mut out).unwrap();
        assert!(
            matches!(out.pop(),Some(UnpackedItem::Frame(MediaFrame{payload:FramePayload::Video{units,is_keyframe:true,..},..})) if units[0]==[0x65,7][..])
        );
    }
    for ignored in [&[][..], &[0], &[28, 0x41, 0x11], &[24, 0, 3, 0, 0, 1]] {
        dep.unpack(&packet(ignored), &mut out).unwrap();
    }
    assert!(out.is_empty());
    assert!(dep.seed_sps_pps(Bytes::new(), Bytes::new()).is_none());
    dep.unpack(&packet(&[0x68, 1]), &mut out).unwrap();
    dep.unpack(&packet(&[0x67, 0x42, 0, 0x1e, 0x80]), &mut out)
        .unwrap();
    assert!(matches!(out.pop(), Some(UnpackedItem::VideoConfig(_))));
    let mut pack = H264RtpPacker::new(96, 1, 1, 1200);
    let mut pieces = SmallVec::new();
    pack.pack(
        &[Bytes::new(), Bytes::from_static(&[9])],
        false,
        None,
        1,
        &mut pieces,
    );
    assert!(pieces.is_empty());
    dep.push_rtp(&packet(&[0x65, 1]), &GopRingBuffer::new(8));
}

#[test]
fn hevc_donl_aggregation_and_recovery_after_fu_loss() {
    let mut dep = H265RtpDepacketizer::new(90000).with_donl(true);
    let mut out = SmallVec::new();
    for bad in [
        &[96, 1, 0][..],
        &[96, 1, 0, 1, 0],
        &[96, 1, 0, 1, 0, 2, 0],
        &[98, 1],
        &[98, 1, 0x81, 0],
    ] {
        assert!(dep.unpack(&packet(bad), &mut out).is_err(), "{bad:?}");
    }
    for ignored in [
        &[][..],
        &[100, 1],
        &[96, 1, 0, 0, 0, 1, 2],
        &[98, 1, 0x81, 0, 0, 10],
        &[98, 1, 1, 11],
        &[98, 1, 0x41, 12],
    ] {
        dep.unpack(&packet(ignored), &mut out).unwrap();
    }
    assert!(out.is_empty());
    // Initial DONL and one DOND, with prefix SEI followed by a non-IDR slice.
    dep.unpack(
        &packet(&[96, 1, 0, 12, 0, 2, 78, 1, 0, 0, 3, 2, 1, 7]),
        &mut out,
    )
    .unwrap();
    assert!(
        matches!(out.pop(),Some(UnpackedItem::Frame(MediaFrame{payload:FramePayload::Video{units,is_keyframe:false,total_bytes:5,..},..})) if units.len()==2)
    );
    let mut unmarked = packet(&[38, 1]);
    unmarked.header.marker = false;
    dep.unpack(&unmarked, &mut out).unwrap();
    assert!(out.is_empty());
    let mut next = packet(&[70, 1]);
    next.header.timestamp = 90;
    dep.unpack(&next, &mut out).unwrap();
    assert!(matches!(out.pop(), Some(UnpackedItem::Frame(_))));
    dep.flush_au(&mut out);
    assert!(out.is_empty());
    assert!(dep
        .seed_vps_sps_pps(Bytes::new(), Bytes::new(), Bytes::new())
        .is_none());
    let cfg = dep
        .seed_vps_sps_pps(
            Bytes::from_static(&[0, 0, 1, 64, 1]),
            Bytes::from_static(&[66, 1, 1]),
            Bytes::from_static(&[68, 1]),
        )
        .unwrap();
    for ty in [64, 66, 68] {
        dep.unpack(&packet(&[ty, 1, 2]), &mut out).unwrap();
        assert!(matches!(out.pop(), Some(UnpackedItem::VideoConfig(_))));
    }
    let mut pack = H265RtpPacker::new(96, 1, 3, 1200);
    let mut pieces = SmallVec::new();
    pack.pack(&[Bytes::from_static(&[70, 1])], false, None, 1, &mut pieces);
    assert!(pieces.is_empty());
    pack.pack(
        &[Bytes::from_static(&[38, 1])],
        true,
        Some(&cfg),
        1,
        &mut pieces,
    );
    assert_eq!(pieces.len(), 4);
    let ring = GopRingBuffer::new(8);
    for piece in pieces {
        dep.push_rtp(&piece.into_rtc_packet(), &ring);
    }
    assert_eq!(ring.in_bytes.load(Ordering::Relaxed), 2);
}

#[test]
fn av1_resync_and_sequence_header_injection() {
    let mut dep = Av1RtpDepacketizer::new(90000);
    let mut out = SmallVec::new();
    for bad in [&[0, 128][..], &[0, 2, 0]] {
        assert!(dep.unpack(&packet(bad), &mut out).is_err());
    }
    for skip in [
        &[][..],
        &[0, 0],
        &[0xd0, 1],
        &[0x50, 0x30],
        &[0x10, 0x10],
        &[0x10, 0x0c],
        &[0x10, 0x80],
    ] {
        dep.unpack(&packet(skip), &mut out).unwrap();
    }
    assert!(out.is_empty());
    let cfg = dep
        .seed_seq_header(Bytes::from_static(
            b"\x0a\x0b\0\0\0\x42\xab\xbf\xc3\x77\x06\x80\x40",
        ))
        .unwrap();
    assert!(matches!(
        cfg,
        VideoCodecConfig::Av1 {
            width: 1920,
            height: 1080,
            ..
        }
    ));
    let mut pack = Av1RtpPacker::new(97, 1, 9, 256);
    let mut pieces = SmallVec::new();
    pack.pack(&[Bytes::new()], false, None, 0, &mut pieces);
    assert!(pieces.is_empty());
    let mut frame = vec![0x34, 0x20];
    frame.resize(162, 0);
    pack.pack(
        &[frame.clone().into(), frame.into()],
        true,
        Some(&cfg),
        3000,
        &mut pieces,
    );
    assert!(pieces.len() >= 2);
    assert_ne!(pieces[0].to_rtp_bytes()[12] & 8, 0);
    let ring = GopRingBuffer::new(8);
    for piece in pieces {
        dep.push_rtp(&piece.into_rtc_packet(), &ring);
    }
    assert!(ring.in_bytes.load(Ordering::Relaxed) > 300);
}

#[test]
fn rtcp_distinguishes_large_jump_from_confirmed_restart() {
    let mut stats = RtcpStatsTracker::default();
    assert!(stats.build_receiver_report().reports.is_empty());
    assert!(stats.handle_incoming_rtcp(Bytes::new()).is_none());
    let mut pkt = packet(&[1]);
    for seq in [1, 2, 3, 23000] {
        pkt.header.sequence_number = seq;
        stats.on_rtp(&pkt);
    }
    let reports = stats.build_receiver_report().reports;
    assert_eq!(reports[0].last_sequence_number, 3);
    pkt.header.sequence_number = 23001;
    stats.on_rtp(&pkt);
    let report = stats.build_receiver_report().reports.remove(0);
    assert_eq!(report.last_sequence_number, 23001);
    assert_eq!(report.total_lost, 0);
    assert_eq!(report.fraction_lost, 0);
    assert_eq!(report.last_sender_report, 0);
}
