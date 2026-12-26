use bytes::Bytes;
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use xfmp4::{
    write_init_segment, write_media_part, Fmp4Sample, Fmp4TrackCodec, Fmp4TrackConfig,
    Fmp4TrackFragment,
};

fn bench_fmp4(c: &mut Criterion) {
    // Representative avcC + AAC AudioSpecificConfig
    let avcc = Bytes::from_static(&[
        0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x09, 0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40,
        0x50, 0x05, 0x01, 0x00, 0x04, 0x68, 0xEB, 0xEF, 0x20,
    ]);
    let asc = Bytes::from_static(&[0x11, 0x90]);

    let tracks = vec![
        Fmp4TrackConfig {
            track_id: 1,
            timescale: 90_000,
            codec: Fmp4TrackCodec::H264 {
                width: 1280,
                height: 720,
                avcc,
            },
        },
        Fmp4TrackConfig {
            track_id: 2,
            timescale: 48_000,
            codec: Fmp4TrackCodec::Aac {
                sample_rate: 48_000,
                channels: 2,
                asc,
            },
        },
    ];

    // 200ms LL-HLS part: 6 video samples @ 30fps + 10 AAC samples
    let idr_sample = Bytes::from(vec![0x65; 48 * 1024]);
    let p_sample = Bytes::from(vec![0x41; 8 * 1024]);
    let aac_sample = Bytes::from(vec![0x21; 256]);

    let part_v_samples: Vec<Fmp4Sample> = (0..6)
        .map(|i| Fmp4Sample {
            duration: 3_000,
            cts_offset: 0,
            is_sync: i == 0,
            data: if i == 0 {
                idr_sample.clone()
            } else {
                p_sample.clone()
            },
        })
        .collect();
    let part_a_samples: Vec<Fmp4Sample> = (0..10)
        .map(|_| Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_sample.clone(),
        })
        .collect();
    let part_bytes: u64 = part_v_samples
        .iter()
        .chain(part_a_samples.iter())
        .map(|s| s.data.len() as u64)
        .sum();

    // 2s full CMAF segment: 60 video samples + 94 AAC samples
    let seg_v_samples: Vec<Fmp4Sample> = (0..60)
        .map(|i| Fmp4Sample {
            duration: 3_000,
            cts_offset: if i % 3 == 1 { 3_000 } else { 0 }, // exercise signed CTS trun path too
            is_sync: i == 0,
            data: if i == 0 {
                idr_sample.clone()
            } else {
                p_sample.clone()
            },
        })
        .collect();
    let seg_a_samples: Vec<Fmp4Sample> = (0..94)
        .map(|_| Fmp4Sample {
            duration: 1_024,
            cts_offset: 0,
            is_sync: true,
            data: aac_sample.clone(),
        })
        .collect();
    let seg_bytes: u64 = seg_v_samples
        .iter()
        .chain(seg_a_samples.iter())
        .map(|s| s.data.len() as u64)
        .sum();

    let mut group = c.benchmark_group("fmp4_cmaf_llhls");

    group.bench_function("write_init_segment_ftyp_moov", |b| {
        b.iter(|| {
            let init = write_init_segment(black_box(&tracks));
            black_box(init.len());
        });
    });

    group.throughput(Throughput::Bytes(part_bytes));
    group.bench_function("write_llhls_part_200ms", |b| {
        b.iter(|| {
            let frags = [
                Fmp4TrackFragment {
                    track_id: 1,
                    base_decode_time: 180_000,
                    samples: &part_v_samples,
                },
                Fmp4TrackFragment {
                    track_id: 2,
                    base_decode_time: 96_000,
                    samples: &part_a_samples,
                },
            ];
            let part = write_media_part(black_box(42), black_box(&frags));
            black_box(part.len());
        });
    });

    group.throughput(Throughput::Bytes(seg_bytes));
    group.bench_function("write_full_segment_2s_with_cts", |b| {
        b.iter(|| {
            let frags = [
                Fmp4TrackFragment {
                    track_id: 1,
                    base_decode_time: 180_000,
                    samples: &seg_v_samples,
                },
                Fmp4TrackFragment {
                    track_id: 2,
                    base_decode_time: 96_000,
                    samples: &seg_a_samples,
                },
            ];
            let seg = write_media_part(black_box(100), black_box(&frags));
            black_box(seg.len());
        });
    });

    group.finish();
}

criterion_group!(benches, bench_fmp4);
criterion_main!(benches);
