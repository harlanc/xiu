use bytes::Bytes;
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use smallvec::SmallVec;
use xiu_codec::av1::{write_uleb128, OBU_FRAME};
use xiu_core::io::VectoredPacketQueue;
use xrtp::{
    parse_rtp_packet, AacRtpDepacketizer, AacRtpPacker, Av1RtpDepacketizer, Av1RtpPacker,
    H264RtpDepacketizer, H264RtpPacker, H265RtpDepacketizer, H265RtpPacker, RawAudioRtpPacker,
    RtpPacket, RtpPiece, UnpackedItem, RTSP_RTP_MAX_PAYLOAD, WEBRTC_RTP_MAX_PAYLOAD,
};

fn build_obu_with_size(obu_type: u8, payload: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(6 + payload.len());
    out.push((obu_type << 3) | 0x02);
    write_uleb128(payload.len(), &mut out);
    out.extend_from_slice(payload);
    Bytes::from(out)
}

fn bench_xrtp_h264_zero_copy(c: &mut Criterion) {
    let sps = Bytes::from_static(&[0x67, 0x42, 0x00, 0x1F, 0xE9, 0x01, 0x40, 0x7B, 0x20]);
    let pps = Bytes::from_static(&[0x68, 0xCE, 0x06, 0xE2]);
    let idr_units = vec![
        sps.clone(),
        pps.clone(),
        Bytes::from(vec![0x65; 64 * 1024]),
    ];
    let idr_bytes: u64 = idr_units.iter().map(|b| b.len() as u64).sum();

    let mut seed_packer = H264RtpPacker::new(96, 0x1234_5678, 100, RTSP_RTP_MAX_PAYLOAD);
    let mut seed_pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    seed_packer.pack(&idr_units, true, None, 90_000, &mut seed_pieces);
    let raw_datagrams: Vec<Bytes> = seed_pieces.iter().map(RtpPiece::to_rtp_bytes).collect();
    let parsed_pkts: Vec<RtpPacket> = raw_datagrams
        .iter()
        .map(|b| parse_rtp_packet(b.clone()).unwrap())
        .collect();

    let mut group = c.benchmark_group("xrtp_h264_zero_copy");
    group.throughput(Throughput::Bytes(idr_bytes));

    group.bench_function("pack_h264_idr_64kb_pieces_and_tcp_interleave", |b| {
        let mut packer = H264RtpPacker::new(96, 0x1234_5678, 1, RTSP_RTP_MAX_PAYLOAD);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::with_capacity(64);
        let mut queue = VectoredPacketQueue::new();
        let mut ts = 90_000u32;
        b.iter(|| {
            pieces.clear();
            packer.pack(black_box(&idr_units), true, None, ts, &mut pieces);
            for p in &pieces {
                p.enqueue_tcp_interleaved(0, &mut queue);
            }
            let queued_bytes = queue.queued_bytes();
            queue.clear();
            ts = ts.wrapping_add(3_000);
            black_box(queued_bytes);
        });
    });

    group.bench_function("parse_and_unpack_h264_idr_64kb_fu_a", |b| {
        let mut unpacker = H264RtpDepacketizer::new(90_000);
        unpacker.seed_sps_pps(sps.clone(), pps.clone());
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        let mut ts = 90_000u32;
        let mut seq = 100u16;
        b.iter(|| {
            out.clear();
            for template in &parsed_pkts {
                let mut pkt = template.clone();
                pkt.header.timestamp = ts;
                pkt.header.sequence_number = seq;
                seq = seq.wrapping_add(1);
                unpacker.unpack(black_box(&pkt), &mut out).unwrap();
            }
            ts = ts.wrapping_add(3_000);
            black_box(out.len());
        });
    });

    group.finish();
}

fn bench_xrtp_h265_av1_and_audio(c: &mut Criterion) {
    // HEVC IDR NALU (type 19 -> 0x26, 0x01)
    let mut hevc_idr = vec![0x26; 32 * 1024];
    hevc_idr[1] = 0x01;
    let hevc_units = vec![Bytes::from(hevc_idr)];

    let mut seed_hevc = H265RtpPacker::new(98, 0xCAFE_BABE, 1, RTSP_RTP_MAX_PAYLOAD);
    let mut hevc_pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    seed_hevc.pack(&hevc_units, true, None, 90_000, &mut hevc_pieces);
    let hevc_pkts: Vec<RtpPacket> = hevc_pieces
        .iter()
        .map(|p| parse_rtp_packet(p.to_rtp_bytes()).unwrap())
        .collect();

    // AV1 keyframe (Sequence Header OBU + 32KB Frame OBU)
    let seq_obu = Bytes::from_static(&[
        0x0A, 0x0A, 0x00, 0x00, 0x00, 0x04, 0x1F, 0xF8, 0x1F, 0xF8, 0x20, 0x40,
    ]);
    let mut av1_frame_body = vec![0x10u8; 32 * 1024];
    av1_frame_body[0] = 0x10; // keyframe uncompressed header bit pattern
    let av1_units = vec![
        seq_obu,
        build_obu_with_size(OBU_FRAME, &av1_frame_body),
    ];
    let av1_bytes: u64 = av1_units.iter().map(|b| b.len() as u64).sum();

    let mut seed_av1 = Av1RtpPacker::new(45, 0x3344_5566, 1, WEBRTC_RTP_MAX_PAYLOAD);
    let mut av1_pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    seed_av1.pack(&av1_units, true, None, 90_000, &mut av1_pieces);
    let av1_pkts: Vec<RtpPacket> = av1_pieces
        .iter()
        .cloned()
        .map(RtpPiece::into_rtc_packet)
        .collect();

    let aac_au = Bytes::from(vec![0x21; 256]);
    let mut seed_aac = AacRtpPacker::new(97, 0x1111_2222, 1);
    let mut aac_pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    seed_aac.pack_frame(&aac_au, 48_000, &mut aac_pieces);
    let aac_raw = aac_pieces[0].to_rtp_bytes();

    let opus_au = Bytes::from(vec![0x78; 160]);

    let mut group = c.benchmark_group("xrtp_hevc_av1_and_audio");

    group.throughput(Throughput::Bytes(32 * 1024));
    group.bench_function("pack_and_unpack_h265_idr_32kb", |b| {
        let mut packer = H265RtpPacker::new(98, 0xCAFE_BABE, 1, RTSP_RTP_MAX_PAYLOAD);
        let mut unpacker = H265RtpDepacketizer::new(90_000);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::with_capacity(32);
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        let mut ts = 90_000u32;
        let mut seq = 1u16;
        b.iter(|| {
            pieces.clear();
            out.clear();
            packer.pack(black_box(&hevc_units), true, None, ts, &mut pieces);
            for template in &hevc_pkts {
                let mut pkt = template.clone();
                pkt.header.timestamp = ts;
                pkt.header.sequence_number = seq;
                seq = seq.wrapping_add(1);
                unpacker.unpack(black_box(&pkt), &mut out).unwrap();
            }
            ts = ts.wrapping_add(3_000);
            black_box((pieces.len(), out.len()));
        });
    });

    group.throughput(Throughput::Bytes(av1_bytes));
    group.bench_function("pack_and_unpack_av1_keyframe_32kb", |b| {
        let mut packer = Av1RtpPacker::new(45, 0x3344_5566, 1, WEBRTC_RTP_MAX_PAYLOAD);
        let mut unpacker = Av1RtpDepacketizer::new(90_000);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::with_capacity(32);
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        let mut ts = 90_000u32;
        let mut seq = 1u16;
        b.iter(|| {
            pieces.clear();
            out.clear();
            packer.pack(black_box(&av1_units), true, None, ts, &mut pieces);
            for template in &av1_pkts {
                let mut pkt = template.clone();
                pkt.header.timestamp = ts;
                pkt.header.sequence_number = seq;
                seq = seq.wrapping_add(1);
                unpacker.unpack(black_box(&pkt), &mut out).unwrap();
            }
            ts = ts.wrapping_add(3_000);
            black_box((pieces.len(), out.len()));
        });
    });

    group.throughput(Throughput::Elements(1));
    group.bench_function("rfc3640_aac_pack_parse_unpack_256b", |b| {
        let mut packer = AacRtpPacker::new(97, 0x1111_2222, 1);
        let mut unpacker = AacRtpDepacketizer::new(48_000);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
        let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
        let mut ts = 48_000u32;
        b.iter(|| {
            pieces.clear();
            out.clear();
            packer.pack_frame(black_box(&aac_au), ts, &mut pieces);
            let mut pkt = parse_rtp_packet(black_box(aac_raw.clone())).unwrap();
            pkt.header.timestamp = ts;
            unpacker.unpack(&pkt, &mut out).unwrap();
            ts = ts.wrapping_add(1024);
            black_box((pieces.len(), out.len()));
        });
    });

    group.bench_function("raw_opus_pack_into_rtc_packet_160b", |b| {
        let mut packer = RawAudioRtpPacker::new(111, 0x7788_99AA, 1);
        let mut ts = 48_000u32;
        b.iter(|| {
            let pkt = packer
                .pack_one(black_box(&opus_au), ts)
                .unwrap()
                .into_rtc_packet();
            ts = ts.wrapping_add(960);
            black_box(pkt);
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_xrtp_h264_zero_copy,
    bench_xrtp_h265_av1_and_audio
);
criterion_main!(benches);
