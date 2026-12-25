//! Stateless zero-copy RTP/RTCP wire re-exports, `MediaFrame <-> RTP` packetizers/depacketizers,
//! and RFC 3550 reception statistics shared across `xrtsp` and `xwebrtc`.

pub mod audio;
pub mod av1;
pub mod errors;
pub mod h264;
pub mod h265;
pub mod piece;
pub mod rtcp;

pub use audio::{AacRtpDepacketizer, AacRtpPacker, RawAudioRtpDepacketizer, RawAudioRtpPacker};
pub use av1::{Av1RtpDepacketizer, Av1RtpPacker};
pub use errors::RtpError;
pub use h264::{H264RtpDepacketizer, H264RtpPacker};
pub use h265::{H265RtpDepacketizer, H265RtpPacker};
pub use piece::{
    parse_rtp_packet, push_unpacked_to_ring, RtpHeader, RtpPacket, RtpPiece, UnpackedItem,
    RTP_FIXED_HEADER_LEN, RTSP_RTP_MAX_PAYLOAD, WEBRTC_RTP_MAX_PAYLOAD,
};
pub use rtc_rtcp;
pub use rtc_rtp;
pub use rtc_shared::marshal::{Marshal, MarshalSize, Unmarshal};
pub use rtcp::RtcpStatsTracker;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose, Engine as _};
    use bytes::{BufMut, Bytes, BytesMut};
    use rtc_rtcp::compound_packet::CompoundPacket;
    use rtc_rtcp::receiver_report::ReceiverReport;
    use rtc_rtcp::sender_report::SenderReport;
    use rtc_rtcp::source_description::{
        SdesType, SourceDescription, SourceDescriptionChunk, SourceDescriptionItem,
    };
    use smallvec::SmallVec;
    use std::sync::atomic::Ordering;
    use xiu_codec::av1::{
        build_av1c_from_seq_header, write_uleb128, OBU_FRAME, OBU_FRAME_HEADER,
        OBU_SEQUENCE_HEADER, OBU_TILE_GROUP,
    };
    use xiu_core::io::VectoredPacketQueue;
    use xiu_core::media::{AudioCodec, FramePayload, VideoCodec, VideoCodecConfig};
    use xiu_core::ring::GopRingBuffer;

    fn build_obu_with_size(obu_type: u8, payload: &[u8]) -> Bytes {
        let mut out = Vec::with_capacity(6 + payload.len());
        out.push((obu_type << 3) | 0x02);
        write_uleb128(payload.len(), &mut out);
        out.extend_from_slice(payload);
        Bytes::from(out)
    }

    #[test]
    fn single_nalu_zero_copy_pointer_identity_and_piece_framing() {
        let small_idr = Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0xA0]);
        let mut packer = H264RtpPacker::new(96, 0x1234_5678, 10, RTSP_RTP_MAX_PAYLOAD);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        packer.pack(
            std::slice::from_ref(&small_idr),
            true,
            None,
            90_000,
            &mut pieces,
        );
        assert_eq!(pieces.len(), 1);
        assert!(pieces[0].header.marker);
        assert_eq!(pieces[0].payload.as_ptr(), small_idr.as_ptr());

        let rtc_pkt = pieces[0].clone().into_rtc_packet();
        assert_eq!(rtc_pkt.payload.as_ptr(), small_idr.as_ptr());

        let raw_pkt = pieces[0].to_rtp_bytes();
        let parsed = parse_rtp_packet(raw_pkt.clone()).unwrap();
        let mut depkt = H264RtpDepacketizer::new(90_000);
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        depkt.unpack(&parsed, &mut out).unwrap();
        match &out[0] {
            UnpackedItem::Frame(f) => match &f.payload {
                FramePayload::Video {
                    is_keyframe, units, ..
                } => {
                    assert!(*is_keyframe);
                    assert_eq!(units[0].as_ptr(), unsafe { raw_pkt.as_ptr().add(12) });
                }
                _ => panic!("expected video"),
            },
            _ => panic!("expected frame"),
        }

        let mut queue = VectoredPacketQueue::new();
        pieces[0].enqueue_tcp_interleaved(0, &mut queue);
        assert_eq!(queue.queued_bytes(), 4 + raw_pkt.len());
        let mut udp_buf = Vec::new();
        pieces[0].write_udp_datagram(&mut udp_buf);
        assert_eq!(udp_buf.as_slice(), raw_pkt.as_ref());
    }

    #[test]
    fn h264_and_h265_roundtrip_real_dimensions_and_seq_gap_recovery() {
        let sps = Bytes::from(
            general_purpose::STANDARD
                .decode("Z2QAFqyyAUBf8uAiAAADAAIAAAMAPB4sXJA=")
                .unwrap(),
        );
        let pps = Bytes::from(general_purpose::STANDARD.decode("aOvDyyLA").unwrap());
        let h264_cfg = VideoCodecConfig::H264 {
            sps: sps.clone(),
            pps: pps.clone(),
            width: 320,
            height: 240,
        };
        let mut big_idr = vec![0x65];
        big_idr.extend((0..3600usize).map(|i| (i & 0xFF) as u8));
        let big_idr = Bytes::from(big_idr);

        let mut h264_packer = H264RtpPacker::new(96, 1, 100, WEBRTC_RTP_MAX_PAYLOAD);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        h264_packer.pack(
            std::slice::from_ref(&big_idr),
            true,
            Some(&h264_cfg),
            90_000,
            &mut pieces,
        );
        assert!(pieces
            .iter()
            .take(pieces.len() - 1)
            .all(|p| !p.header.marker));
        assert!(pieces.last().unwrap().header.marker);

        let ring = GopRingBuffer::new(16);
        let mut h264_depkt = H264RtpDepacketizer::new(90_000);
        for p in &pieces {
            h264_depkt.push_rtp(&p.clone().into_rtc_packet(), &ring);
        }
        assert_eq!(ring.in_frames.load(Ordering::Relaxed), 1);

        // Drop middle FU-A fragment -> must drop frame and recover on next clean frame
        let mut big_p = vec![0x41];
        big_p.extend((0..3000usize).map(|i| (i & 0xFF) as u8));
        let big_p = Bytes::from(big_p);
        pieces.clear();
        h264_packer.pack(
            std::slice::from_ref(&big_p),
            false,
            None,
            93_000,
            &mut pieces,
        );
        h264_depkt.push_rtp(&pieces[0].clone().into_rtc_packet(), &ring);
        h264_depkt.push_rtp(&pieces[2].clone().into_rtc_packet(), &ring);
        assert_eq!(ring.in_frames.load(Ordering::Relaxed), 1);

        let small_p = Bytes::from_static(&[0x41, 0x9A, 0x11, 0x22]);
        pieces.clear();
        h264_packer.pack(
            std::slice::from_ref(&small_p),
            false,
            None,
            96_000,
            &mut pieces,
        );
        h264_depkt.push_rtp(&pieces[0].clone().into_rtc_packet(), &ring);
        assert_eq!(ring.in_frames.load(Ordering::Relaxed), 2);

        // H.265 real SPS dimensions + AP DONL/DOND + FU roundtrip
        let vps = Bytes::from(
            general_purpose::STANDARD
                .decode("QAEMAf//AWAAAAMAkAAAAwAAAwA/ugJA")
                .unwrap(),
        );
        let hsps = Bytes::from(
            general_purpose::STANDARD
                .decode("QgEBAWAAAAMAkAAAAwAAAwA/oAUCAXHy5bpKTC8BAQAAAwABAAADAA8I")
                .unwrap(),
        );
        let hpps = Bytes::from(general_purpose::STANDARD.decode("RAHAc8GJ").unwrap());
        let h265_cfg = VideoCodecConfig::H265 {
            vps: vps.clone(),
            sps: hsps.clone(),
            pps: hpps.clone(),
            width: 0,
            height: 0,
        };
        let mut hevc_idr = vec![19u8 << 1, 0x01];
        hevc_idr.extend((0..3200usize).map(|i| (i % 251) as u8));
        let hevc_idr = Bytes::from(hevc_idr);

        let mut h265_packer = H265RtpPacker::new(96, 2, 1, RTSP_RTP_MAX_PAYLOAD);
        pieces.clear();
        h265_packer.pack(
            std::slice::from_ref(&hevc_idr),
            true,
            Some(&h265_cfg),
            90_000,
            &mut pieces,
        );
        let mut h265_depkt = H265RtpDepacketizer::new(90_000);
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        for p in &pieces {
            h265_depkt
                .unpack(&parse_rtp_packet(p.to_rtp_bytes()).unwrap(), &mut out)
                .unwrap();
        }
        assert!(matches!(
            &out[0],
            UnpackedItem::VideoConfig(VideoCodecConfig::H265 { width, height, .. }) if *width > 0 && *height > 0
        ));
        assert!(matches!(
            &out[1],
            UnpackedItem::Frame(f) if matches!(&f.payload, FramePayload::Video { codec: VideoCodec::H265, is_keyframe: true, units, .. } if units[0] == hevc_idr)
        ));
    }

    #[test]
    fn av1_rtp_aggregation_fragmentation_and_loss_recovery() {
        let seq_obu = build_obu_with_size(
            OBU_SEQUENCE_HEADER,
            &[
                0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
            ],
        );
        let (av1c, norm_seq, width, height) = build_av1c_from_seq_header(&seq_obu).unwrap();
        assert_eq!((width, height), (1920, 1080));
        let cfg = VideoCodecConfig::Av1 {
            seq_header_obu: norm_seq,
            raw_av1c: av1c,
            width,
            height,
        };

        let mut kf_payload = vec![0xAAu8; 5200];
        kf_payload[0] = 0x10;
        let kf_obu = build_obu_with_size(OBU_FRAME, &kf_payload);

        let mut packer = Av1RtpPacker::new(96, 3, 500, WEBRTC_RTP_MAX_PAYLOAD);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        packer.pack(
            std::slice::from_ref(&kf_obu),
            true,
            Some(&cfg),
            9_000,
            &mut pieces,
        );
        let pkts: Vec<RtpPacket> = pieces
            .iter()
            .cloned()
            .map(RtpPiece::into_rtc_packet)
            .collect();
        assert_eq!(pkts[0].payload[0] & 0x88, 0x08); // N=1, Z=0
        assert!(pkts.last().unwrap().header.marker);

        let ring = GopRingBuffer::new(16);
        let mut depkt = Av1RtpDepacketizer::new(90_000);
        for pkt in &pkts {
            depkt.push_rtp(pkt, &ring);
        }
        assert_eq!(ring.in_frames.load(Ordering::Relaxed), 1);

        // W = 0 (>= 4 small OBUs) + mid-fragment loss recovery
        let multi = [
            build_obu_with_size(5, &[1, 2]),
            build_obu_with_size(5, &[3, 4]),
            build_obu_with_size(OBU_FRAME_HEADER, &[0x30, 0x11]),
            build_obu_with_size(OBU_TILE_GROUP, &[0x77; 32]),
        ];
        pieces.clear();
        packer.pack(&multi, false, None, 12_000, &mut pieces);
        assert_eq!(pieces.len(), 1);
        depkt.push_rtp(&pieces[0].clone().into_rtc_packet(), &ring);
        assert_eq!(ring.in_frames.load(Ordering::Relaxed), 2);

        let mut big_inter = vec![0x55u8; 3000];
        big_inter[0] = 0x30;
        let big_inter_obu = build_obu_with_size(OBU_FRAME, &big_inter);
        pieces.clear();
        packer.pack(
            std::slice::from_ref(&big_inter_obu),
            false,
            None,
            15_000,
            &mut pieces,
        );
        depkt.push_rtp(&pieces[0].clone().into_rtc_packet(), &ring);
        depkt.push_rtp(&pieces[2].clone().into_rtc_packet(), &ring);
        assert_eq!(ring.in_frames.load(Ordering::Relaxed), 2);

        let small_inter = build_obu_with_size(OBU_FRAME, &[0x30, 0x99]);
        pieces.clear();
        packer.pack(
            std::slice::from_ref(&small_inter),
            false,
            None,
            18_000,
            &mut pieces,
        );
        depkt.push_rtp(&pieces[0].clone().into_rtc_packet(), &ring);
        assert_eq!(ring.in_frames.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn aac_opus_and_rtcp_stats_tracker_roundtrip() {
        let au1 = Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01]);
        let au2 = Bytes::from_static(&[0xCA, 0xFE, 0xBA, 0xBE, 0x02, 0x03]);
        let mut payload = BytesMut::new();
        payload.put_u16(32);
        payload.put_u16((au1.len() as u16) << 3);
        payload.put_u16((au2.len() as u16) << 3);
        payload.put_slice(&au1);
        payload.put_slice(&au2);

        let mut depkt = AacRtpDepacketizer::new(44_100);
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        depkt
            .unpack(
                &RtpPacket {
                    header: RtpHeader {
                        version: 2,
                        marker: true,
                        payload_type: 97,
                        sequence_number: 1,
                        timestamp: 44_100,
                        ssrc: 7,
                        ..Default::default()
                    },
                    payload: payload.freeze(),
                },
                &mut out,
            )
            .unwrap();
        assert_eq!(out.len(), 2);

        let mut packer = AacRtpPacker::new(97, 7, 2);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        packer.pack_frame(&au1, 88_200, &mut pieces);
        out.clear();
        depkt
            .unpack(
                &parse_rtp_packet(pieces[0].to_rtp_bytes()).unwrap(),
                &mut out,
            )
            .unwrap();
        assert!(matches!(&out[0], UnpackedItem::Frame(f) if f.pts_us == 1_000_000));

        let opus = Bytes::from_static(&[0xFC, 0x11, 0x22]);
        let mut opus_packer = RawAudioRtpPacker::new(111, 9, 10);
        let opus_pkt = opus_packer.pack_one(&opus, 960).unwrap().into_rtc_packet();
        assert_eq!(opus_pkt.payload.as_ptr(), opus.as_ptr());
        let mut opus_depkt = RawAudioRtpDepacketizer::new(AudioCodec::Opus, 48_000);
        out.clear();
        opus_depkt.unpack(&opus_pkt, &mut out);
        assert_eq!(out.len(), 1);

        let mut tracker = RtcpStatsTracker::new(0x1111_2222, 90_000);
        for (i, &seq) in [65534u16, 65535, 1, 2].iter().enumerate() {
            tracker.on_rtp(&RtpPacket {
                header: RtpHeader {
                    version: 2,
                    payload_type: 96,
                    sequence_number: seq,
                    timestamp: 90_000 + (i as u32) * 3000,
                    ssrc: 0xAAAA_BBBB,
                    ..Default::default()
                },
                payload: Bytes::from_static(&[1]),
            });
        }
        let compound = CompoundPacket(vec![
            Box::new(SenderReport {
                ssrc: 0xAAAA_BBBB,
                ntp_time: 0x1122_3344_5566_7788,
                rtp_time: 99_000,
                packet_count: 4,
                octet_count: 400,
                ..Default::default()
            }),
            Box::new(SourceDescription {
                chunks: vec![SourceDescriptionChunk {
                    source: 0xAAAA_BBBB,
                    items: vec![SourceDescriptionItem {
                        sdes_type: SdesType::SdesCname,
                        text: Bytes::from_static(b"xiu"),
                    }],
                }],
            }),
        ]);
        let mut rr_bytes = tracker
            .handle_incoming_rtcp(compound.marshal().unwrap().freeze())
            .unwrap();
        let rr = ReceiverReport::unmarshal(&mut rr_bytes).unwrap();
        assert_eq!(rr.reports[0].total_lost, 1);
        assert_eq!(rr.reports[0].fraction_lost, 64);
        assert_eq!(rr.reports[0].last_sequence_number, 65538);
        assert_eq!(rr.reports[0].last_sender_report, 0x3344_5566);
        assert!(!tracker.build_goodbye(None).marshal().unwrap().is_empty());
    }
}
