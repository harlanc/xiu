use bytes::{Bytes, BytesMut};
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME};
use xmpegts::demux::{DemuxedEsPacket, TsDemuxer};
use xmpegts::ts::TsMuxer;

fn build_annexb_frame(is_idr: bool, payload_len: usize) -> Bytes {
    let mut buf = Vec::with_capacity(payload_len + 32);
    if is_idr {
        // Minimal Annex-B SPS + PPS + IDR slice
        buf.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0xe9, 0x01, 0x40, 0x7b, 0x20]);
        buf.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x06, 0xe2]);
        buf.extend_from_slice(&[0, 0, 0, 1, 0x65]);
    } else {
        buf.extend_from_slice(&[0, 0, 0, 1, 0x41]);
    }
    buf.resize(buf.len() + payload_len, 0x5A);
    Bytes::from(buf)
}

fn build_adts_aac_frame(raw_len: usize) -> Bytes {
    let frame_len = 7 + raw_len;
    let mut adts = Vec::with_capacity(frame_len);
    adts.push(0xFF);
    adts.push(0xF1); // MPEG-4, Layer 0, no CRC
    adts.push((1 << 6) | (3 << 2)); // AAC-LC (profile=1), 48kHz (idx=3), ch bit0=0
    adts.push((2 << 6) | (((frame_len >> 11) & 0x03) as u8));
    adts.push(((frame_len >> 3) & 0xFF) as u8);
    adts.push((((frame_len & 0x07) << 5) as u8) | 0x1F);
    adts.push(0xFC);
    adts.resize(frame_len, 0x33);
    Bytes::from(adts)
}

fn mux_one_gop(idr: &Bytes, pframe: &Bytes, aac: &Bytes) -> Bytes {
    let mut muxer = TsMuxer::new();
    let v_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_H264, BytesMut::new())
        .unwrap();
    let a_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
        .unwrap();

    // 30-frame 1s GOP (1x 48KB IDR + 29x 6KB P-frames + 45x 200B ADTS AAC frames)
    for i in 0..30i64 {
        let pts_90k = 90_000 + i * 3_000;
        let (frame, flags) = if i == 0 {
            (idr, MPEG_FLAG_IDR_FRAME)
        } else {
            (pframe, 0)
        };
        muxer
            .write(v_pid, pts_90k, pts_90k, flags, BytesMut::from(frame.as_ref()))
            .unwrap();

        if i % 2 == 0 {
            for k in 0..3i64 {
                let a_pts = pts_90k + k * 1_920;
                muxer
                    .write(a_pid, a_pts, a_pts, 0, BytesMut::from(aac.as_ref()))
                    .unwrap();
            }
        }
    }
    muxer.get_data().freeze()
}

fn bench_mpegts(c: &mut Criterion) {
    let idr = build_annexb_frame(true, 48 * 1024);
    let pframe = build_annexb_frame(false, 6 * 1024);
    let aac = build_adts_aac_frame(200);

    let es_bytes_total = (idr.len() + 29 * pframe.len() + 45 * aac.len()) as u64;
    let ts_segment = mux_one_gop(&idr, &pframe, &aac);
    let ts_bytes_total = ts_segment.len() as u64;

    let mut group = c.benchmark_group("mpegts_gop_1s");

    group.throughput(Throughput::Bytes(es_bytes_total));
    group.bench_function("mux_30v_45a_to_188b_ts", |b| {
        b.iter(|| {
            let ts = mux_one_gop(black_box(&idr), black_box(&pframe), black_box(&aac));
            black_box(ts.len());
        });
    });

    group.throughput(Throughput::Bytes(ts_bytes_total));
    group.bench_function("demux_188b_ts_to_es_packets", |b| {
        let mut out: Vec<DemuxedEsPacket> = Vec::with_capacity(80);
        b.iter(|| {
            let mut demuxer = TsDemuxer::new();
            out.clear();
            demuxer.push(black_box(&ts_segment), &mut out).unwrap();
            demuxer.flush(&mut out);
            black_box(out.len());
        });
    });

    group.finish();
}

criterion_group!(benches, bench_mpegts);
criterion_main!(benches);
