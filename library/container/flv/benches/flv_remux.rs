use bytes::{BufMut, Bytes, BytesMut};
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use smallvec::SmallVec;
use xflv::eflv::{
    demux_audio_tag, demux_video_tag, encode_audio_frame_body, encode_video_frame_body,
    FlvMuxPreference,
};
use xiu_core::media::{AudioCodec, VideoCodec};

fn flatten_chunks(chunks: &[Bytes]) -> Bytes {
    let total: usize = chunks.iter().map(Bytes::len).sum();
    let mut buf = BytesMut::with_capacity(total);
    for c in chunks {
        buf.put_slice(c);
    }
    buf.freeze()
}

fn bench_flv_video_mux_demux(c: &mut Criterion) {
    // 64KB multi-slice H.264/H.265 keyframe (4 slices x 16KB) and 8KB P-frame
    let idr_units: Vec<Bytes> = (0..4)
        .map(|i| {
            let mut v = vec![0x65; 16 * 1024];
            v[1] = i as u8;
            Bytes::from(v)
        })
        .collect();
    let idr_bytes: u64 = idr_units.iter().map(|b| b.len() as u64).sum();

    let p_units: Vec<Bytes> = vec![Bytes::from(vec![0x41; 8 * 1024])];
    let p_bytes: u64 = 8 * 1024;

    // Pre-build raw FLV / E-FLV video tag payloads for demux benchmarks
    let mut tmp = SmallVec::<[Bytes; 16]>::new();
    encode_video_frame_body(
        VideoCodec::H264,
        true,
        &idr_units,
        33,
        FlvMuxPreference::default(),
        &mut tmp,
    );
    let raw_h264_idr_tag = flatten_chunks(&tmp);

    encode_video_frame_body(
        VideoCodec::H265,
        false,
        &p_units,
        0,
        FlvMuxPreference::default(),
        &mut tmp,
    );
    let raw_hevc_eflv_tag = flatten_chunks(&tmp);

    let mut group = c.benchmark_group("flv_video_remux");

    group.throughput(Throughput::Bytes(idr_bytes));
    group.bench_function("encode_h264_idr_64kb_zero_copy", |b| {
        let mut out = SmallVec::<[Bytes; 16]>::new();
        b.iter(|| {
            encode_video_frame_body(
                VideoCodec::H264,
                true,
                black_box(&idr_units),
                33,
                FlvMuxPreference::default(),
                &mut out,
            );
            black_box(out.len());
        });
    });

    group.throughput(Throughput::Bytes(idr_bytes));
    group.bench_function("demux_h264_idr_64kb_4_slices", |b| {
        b.iter(|| {
            let mut avc_len = 4usize;
            let mut hevc_len = 4usize;
            let parsed = demux_video_tag(
                black_box(raw_h264_idr_tag.clone()),
                &mut avc_len,
                &mut hevc_len,
            );
            black_box(parsed);
        });
    });

    group.throughput(Throughput::Bytes(p_bytes));
    group.bench_function("encode_hevc_eflv_coded_frames_x_8kb", |b| {
        let mut out = SmallVec::<[Bytes; 16]>::new();
        b.iter(|| {
            encode_video_frame_body(
                VideoCodec::H265,
                false,
                black_box(&p_units),
                0,
                FlvMuxPreference::default(),
                &mut out,
            );
            black_box(out.len());
        });
    });

    group.throughput(Throughput::Bytes(p_bytes));
    group.bench_function("demux_hevc_eflv_coded_frames_x_8kb", |b| {
        b.iter(|| {
            let mut avc_len = 4usize;
            let mut hevc_len = 4usize;
            let parsed = demux_video_tag(
                black_box(raw_hevc_eflv_tag.clone()),
                &mut avc_len,
                &mut hevc_len,
            );
            black_box(parsed);
        });
    });

    group.finish();
}

fn bench_flv_audio_mux_demux(c: &mut Criterion) {
    let aac_frame = Bytes::from(vec![0x21; 256]);
    let opus_frame = Bytes::from(vec![0x78; 160]);

    let mut tmp = SmallVec::<[Bytes; 16]>::new();
    encode_audio_frame_body(
        AudioCodec::Opus,
        &opus_frame,
        FlvMuxPreference::default(),
        &mut tmp,
    );
    let raw_opus_eflv_tag = flatten_chunks(&tmp);

    let mut group = c.benchmark_group("flv_audio_remux");
    group.throughput(Throughput::Elements(1));

    group.bench_function("encode_aac_256b", |b| {
        let mut out = SmallVec::<[Bytes; 16]>::new();
        b.iter(|| {
            encode_audio_frame_body(
                AudioCodec::Aac,
                black_box(&aac_frame),
                FlvMuxPreference::default(),
                &mut out,
            );
            black_box(out.len());
        });
    });

    group.bench_function("demux_eflv_opus_160b", |b| {
        b.iter(|| {
            let mut ch = 2u8;
            let parsed = demux_audio_tag(black_box(raw_opus_eflv_tag.clone()), &mut ch);
            black_box(parsed);
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_flv_video_mux_demux,
    bench_flv_audio_mux_demux
);
criterion_main!(benches);
