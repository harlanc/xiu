use bytes::Bytes;
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use smallvec::SmallVec;
use xiu_core::io::VectoredPacketQueue;
use xrtp::{AacRtpPacker, H264RtpPacker, RtpPiece, RTSP_RTP_MAX_PAYLOAD};
use xrtsp::global_trait::{Marshal, Unmarshal};
use xrtsp::rtsp_track::RtspTrack;
use xrtsp::sdp::Sdp;

const SAMPLE_AV_SDP: &str = "v=0\r\n\
o=- 1700000000 1 IN IP4 10.0.0.10\r\n\
s=Xiu RTSP Live Stream\r\n\
c=IN IP4 0.0.0.0\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1;sprop-parameter-sets=Z2QAH6zZQFAFuwEQAAADABAAAAMDKPGDGWA=,aOvssiw=\r\n\
a=control:trackID=0\r\n\
m=audio 0 RTP/AVP 97\r\n\
a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
a=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config=1190\r\n\
a=control:trackID=1\r\n";

fn bench_rtsp_sdp(c: &mut Criterion) {
    let mut group = c.benchmark_group("rtsp_sdp_signaling");
    group.throughput(Throughput::Elements(1));

    group.bench_function("unmarshal_build_tracks_and_marshal_av_sdp", |b| {
        b.iter(|| {
            let sdp = Sdp::unmarshal(black_box(SAMPLE_AV_SDP)).unwrap();
            let track_count = sdp
                .medias
                .iter()
                .filter_map(RtspTrack::from_sdp_media)
                .count();
            let wire = sdp.marshal();
            black_box((track_count, wire.len()));
        });
    });

    group.finish();
}

fn bench_rtsp_tcp_interleaved_gop(c: &mut Criterion) {
    let sps = Bytes::from_static(&[0x67, 0x42, 0x00, 0x1F, 0xE9, 0x01, 0x40, 0x7B, 0x20]);
    let pps = Bytes::from_static(&[0x68, 0xCE, 0x06, 0xE2]);
    let idr_units = vec![
        sps,
        pps,
        Bytes::from(vec![0x65; 48 * 1024]),
    ];
    let p_units = vec![Bytes::from(vec![0x41; 6 * 1024])];
    let aac_frame = Bytes::from(vec![0x21; 256]);

    let gop_es_bytes = (48 * 1024 + 29 * 6 * 1024 + 45 * 256) as u64;

    let mut group = c.benchmark_group("rtsp_tcp_interleaved_1s_gop");
    group.throughput(Throughput::Bytes(gop_es_bytes));

    group.bench_function("pack_30v_45a_and_enqueue_vectored_tcp", |b| {
        let mut v_packer = H264RtpPacker::new(96, 0x1234_5678, 1, RTSP_RTP_MAX_PAYLOAD);
        let mut a_packer = AacRtpPacker::new(97, 0x8765_4321, 1);
        let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::with_capacity(48);
        let mut queue = VectoredPacketQueue::new();
        let mut v_ts = 90_000u32;
        let mut a_ts = 48_000u32;

        b.iter(|| {
            queue.clear();
            for i in 0..30usize {
                pieces.clear();
                if i == 0 {
                    v_packer.pack(black_box(&idr_units), true, None, v_ts, &mut pieces);
                } else {
                    v_packer.pack(black_box(&p_units), false, None, v_ts, &mut pieces);
                }
                for p in &pieces {
                    p.enqueue_tcp_interleaved(0, &mut queue);
                }
                v_ts = v_ts.wrapping_add(3_000);

                if i % 2 == 0 {
                    for _ in 0..3 {
                        pieces.clear();
                        a_packer.pack_frame(black_box(&aac_frame), a_ts, &mut pieces);
                        for p in &pieces {
                            p.enqueue_tcp_interleaved(2, &mut queue);
                        }
                        a_ts = a_ts.wrapping_add(1_024);
                    }
                }
            }
            black_box(queue.queued_bytes());
        });
    });

    group.finish();
}

criterion_group!(benches, bench_rtsp_sdp, bench_rtsp_tcp_interleaved_gop);
criterion_main!(benches);
