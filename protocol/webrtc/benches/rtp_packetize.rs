use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use smallvec::SmallVec;
use tokio::net::UdpSocket;
use xiu_core::media::VideoCodecConfig;
use xiu_core::ring::GopRingBuffer;
use xrtp::{
    H264RtpDepacketizer, H264RtpPacker, H265RtpDepacketizer, H265RtpPacker, RawAudioRtpPacker,
    RtpPacket, RtpPiece, WEBRTC_RTP_MAX_PAYLOAD,
};
use xwebrtc::SharedWebRtcContext;

fn bench_webrtc_h264_rtp(c: &mut Criterion) {
    let sps = Bytes::from_static(&[0x67, 0x42, 0x00, 0x1F, 0xE9, 0x01, 0x40, 0x7B, 0x20]);
    let pps = Bytes::from_static(&[0x68, 0xCE, 0x06, 0xE2]);
    let cfg = VideoCodecConfig::H264 {
        sps: sps.clone(),
        pps: pps.clone(),
        width: 1280,
        height: 720,
    };

    // 64KB IDR NALU (fragmented into ~55 FU-A RTP packets) + 8KB P-frame NALU (~7 FU-A packets)
    let idr_units = vec![Bytes::from(vec![0x65; 64 * 1024])];
    let p_units = vec![Bytes::from(vec![0x41; 8 * 1024])];

    let mut seed_pkt = H264RtpPacker::new(96, 100, 200, WEBRTC_RTP_MAX_PAYLOAD);
    let mut idr_pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    seed_pkt.pack(&idr_units, true, Some(&cfg), 90_000, &mut idr_pieces);
    let idr_template: Vec<RtpPacket> = idr_pieces
        .into_iter()
        .map(RtpPiece::into_rtc_packet)
        .collect();

    let mut group = c.benchmark_group("webrtc_rtp_h264");

    group.throughput(Throughput::Bytes(64 * 1024));
    group.bench_function("pack_h264_idr_64kb_fu_a", |b| {
        let mut packetizer = H264RtpPacker::new(96, 1, 1, WEBRTC_RTP_MAX_PAYLOAD);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::with_capacity(64);
        let mut ts = 90_000u32;
        b.iter(|| {
            pieces.clear();
            packetizer.pack(black_box(&idr_units), true, Some(&cfg), ts, &mut pieces);
            let mut count = 0usize;
            for piece in pieces.drain(..) {
                black_box(piece.into_rtc_packet());
                count += 1;
            }
            ts = ts.wrapping_add(3_000);
            black_box(count);
        });
    });

    group.throughput(Throughput::Bytes(8 * 1024));
    group.bench_function("pack_h264_pframe_8kb_fu_a", |b| {
        let mut packetizer = H264RtpPacker::new(96, 1, 1, WEBRTC_RTP_MAX_PAYLOAD);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::with_capacity(16);
        let mut ts = 90_000u32;
        b.iter(|| {
            pieces.clear();
            packetizer.pack(black_box(&p_units), false, None, ts, &mut pieces);
            let mut count = 0usize;
            for piece in pieces.drain(..) {
                black_box(piece.into_rtc_packet());
                count += 1;
            }
            ts = ts.wrapping_add(3_000);
            black_box(count);
        });
    });

    group.throughput(Throughput::Bytes(64 * 1024));
    group.bench_function("depack_h264_idr_64kb_fu_a_to_ring", |b| {
        let ring = GopRingBuffer::new(256);
        let mut depack = H264RtpDepacketizer::new(90_000);
        depack.seed_sps_pps(sps.clone(), pps.clone());
        let mut ts = 90_000u32;
        let mut seq = 200u16;

        b.iter(|| {
            for pkt in &idr_template {
                let mut p = pkt.clone();
                p.header.timestamp = ts;
                p.header.sequence_number = seq;
                seq = seq.wrapping_add(1);
                depack.push_rtp(black_box(&p), &ring);
            }
            ts = ts.wrapping_add(3_000);
            black_box(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed));
        });
    });

    group.finish();
}

fn bench_webrtc_hevc_opus_and_udp_mux(c: &mut Criterion) {
    let mut hevc_idr = vec![0x26; 32 * 1024];
    hevc_idr[1] = 0x01;
    let hevc_units = vec![Bytes::from(hevc_idr)];

    let mut seed = H265RtpPacker::new(126, 1, 1, WEBRTC_RTP_MAX_PAYLOAD);
    let mut hevc_pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    seed.pack(&hevc_units, true, None, 90_000, &mut hevc_pieces);
    let hevc_template: Vec<RtpPacket> = hevc_pieces
        .into_iter()
        .map(RtpPiece::into_rtc_packet)
        .collect();

    let opus_payload = Bytes::from(vec![0x78; 160]);

    let mut group = c.benchmark_group("webrtc_rtp_hevc_opus_and_mux");

    group.throughput(Throughput::Bytes(32 * 1024));
    group.bench_function("pack_h265_idr_32kb_fu", |b| {
        let mut packetizer = H265RtpPacker::new(126, 1, 1, WEBRTC_RTP_MAX_PAYLOAD);
        let mut out: SmallVec<[RtpPiece; 16]> = SmallVec::with_capacity(32);
        let mut ts = 90_000u32;
        b.iter(|| {
            out.clear();
            packetizer.pack(black_box(&hevc_units), true, None, ts, &mut out);
            ts = ts.wrapping_add(3_000);
            black_box(out.len());
        });
    });

    group.throughput(Throughput::Bytes(32 * 1024));
    group.bench_function("depack_h265_idr_32kb_fu_to_ring", |b| {
        let ring = GopRingBuffer::new(256);
        let mut depack = H265RtpDepacketizer::new(90_000);
        let mut ts = 90_000u32;
        let mut seq = 1u16;
        b.iter(|| {
            for pkt in &hevc_template {
                let mut p = pkt.clone();
                p.header.timestamp = ts;
                p.header.sequence_number = seq;
                seq = seq.wrapping_add(1);
                depack.push_rtp(black_box(&p), &ring);
            }
            ts = ts.wrapping_add(3_000);
            black_box(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed));
        });
    });

    group.throughput(Throughput::Elements(1));
    group.bench_function("pack_opus_20ms_160b", |b| {
        let mut packetizer = RawAudioRtpPacker::new(111, 1, 1);
        let mut ts = 48_000u32;
        b.iter(|| {
            let pkt = packetizer
                .pack_one(black_box(&opus_payload), ts)
                .unwrap()
                .into_rtc_packet();
            ts = ts.wrapping_add(960);
            black_box(pkt);
        });
    });

    // Sans-IO single-UDP-port mux session lifecycle under 200 active concurrent sessions
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    let ctx = rt.block_on(async {
        let sock = UdpSocket::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .unwrap();
        SharedWebRtcContext::new(Arc::new(sock), Vec::new()).unwrap()
    });
    let mut bg_handles = Vec::with_capacity(200);
    for i in 0..200usize {
        let cands = ctx.mux().host_candidates_for(None);
        let (h, _rx) = ctx
            .mux()
            .register_session(format!("bgufrag{i:04}"), "bgpassword123456".to_owned(), cands)
            .unwrap();
        bg_handles.push(h);
    }

    group.bench_function("sansio_udp_mux_register_and_cleanup_at_200_sessions", |b| {
        let mut idx = 0u64;
        b.iter(|| {
            idx = idx.wrapping_add(1);
            let cands = ctx.mux().host_candidates_for(None);
            let (handle, rx) = ctx
                .mux()
                .register_session(
                    format!("benchufrag{idx:08x}"),
                    "benchpwd12345678".to_owned(),
                    cands,
                )
                .unwrap();
            black_box((&handle, &rx));
            drop(handle);
            drop(rx);
        });
    });

    drop(bg_handles);
    ctx.mux().close();
    group.finish();
}

criterion_group!(
    benches,
    bench_webrtc_h264_rtp,
    bench_webrtc_hevc_opus_and_udp_mux
);
criterion_main!(benches);
