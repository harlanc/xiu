use bytes::Bytes;
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use hls::config::HlsVariant;
use hls::fmp4_segmenter::{CompletedPart, CompletedSegment, Fmp4Snapshot, INITIAL_GAP_MSN};
use smallvec::SmallVec;

fn build_live_llhls_snapshot() -> Fmp4Snapshot {
    let mut snap = Fmp4Snapshot::empty(HlsVariant::LowLatency, "bench".to_owned(), None);
    snap.has_content = true;
    snap.target_duration_secs = 2;
    snap.part_target_ms = 200;
    snap.codecs = "avc1.64001f,mp4a.40.2".to_owned();
    snap.resolution = Some((1280, 720));
    snap.max_bandwidth_bps = 2_400_000;
    snap.avg_bandwidth_bps = 2_128_000;
    snap.active_init_version = 1;
    snap.init_segments.push((1, Bytes::from(vec![0u8; 768])));

    let dummy_part = Bytes::from(vec![0x11u8; 48 * 1024]);

    // 10 live parent segments (MSN 3..=12), each with 10 x 200ms parts (exercises #EXT-X-SKIP + tail parts)
    for msn in INITIAL_GAP_MSN..(INITIAL_GAP_MSN + 10) {
        let mut parts: SmallVec<[CompletedPart; 16]> = SmallVec::new();
        for idx in 0..10usize {
            parts.push(CompletedPart {
                part_idx: idx,
                duration_us: 200_000,
                independent: idx == 0,
                data: dummy_part.clone(),
            });
        }
        snap.live_segments.push(CompletedSegment {
            msn,
            init_version: 1,
            duration_us: 2_000_000,
            discontinuity: false,
            is_eof: false,
            parts,
            total_bytes: 10 * dummy_part.len(),
        });
    }

    // Active segment (MSN 13) with 4 published parts + upcoming preload hint (13, 4)
    snap.active_msn = INITIAL_GAP_MSN + 10;
    for idx in 0..4usize {
        snap.active_parts.push(CompletedPart {
            part_idx: idx,
            duration_us: 200_000,
            independent: idx == 0,
            data: dummy_part.clone(),
        });
    }

    snap
}

fn bench_llhls_playlist_and_lookup(c: &mut Criterion) {
    let snap = build_live_llhls_snapshot();

    let mut group = c.benchmark_group("llhls_playlist_and_blocking_lookup");
    group.throughput(Throughput::Elements(1));

    group.bench_function("render_full_llhls_m3u8_10seg_34parts", |b| {
        b.iter(|| {
            // Uncached dynamic render (skip=false, non-empty query bypasses static cache)
            let m3u8 = snap.render_media_playlist(black_box(false), black_box("token=bench"));
            black_box(m3u8.len());
        });
    });

    group.bench_function("render_delta_skip_llhls_m3u8_v2", |b| {
        b.iter(|| {
            // RFC 8216bis `_HLS_skip=YES` delta playlist update
            let m3u8 = snap.render_media_playlist(black_box(true), black_box(""));
            black_box(m3u8.len());
        });
    });

    group.bench_function("blocking_reload_validate_and_resolve_part", |b| {
        let msn = snap.active_msn;
        b.iter(|| {
            let q = snap
                .validate_reload_query(black_box(Some(msn)), black_box(Some(3)))
                .unwrap();
            let sat = snap.satisfies_playlist(black_box(msn), black_box(3));
            let part = snap.resolve_part(black_box(msn), black_box(3));
            black_box((q, sat, part));
        });
    });

    group.finish();
}

criterion_group!(benches, bench_llhls_playlist_and_lookup);
criterion_main!(benches);
