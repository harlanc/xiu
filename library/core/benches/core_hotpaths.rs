use std::sync::Arc;

use bytes::Bytes;
use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, FramePayload, MediaFrame, Rational, RtpTimestampExtender, SharedFrame, StreamKey,
    VideoCodec,
};
use xiu_core::ring::{GopRingBuffer, LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};

fn make_video_frame(is_keyframe: bool, size: usize, ts_us: i64) -> SharedFrame {
    let mut nalu = vec![if is_keyframe { 0x65 } else { 0x41 }; size.max(1)];
    if size > 4 {
        nalu[1] = 0x88;
        nalu[2] = 0x84;
    }
    let b = Bytes::from(nalu);
    let len = b.len();
    let units: Arc<[Bytes]> = vec![b].into();
    Arc::new(MediaFrame {
        dts_us: ts_us,
        pts_us: ts_us,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe,
            units,
            total_bytes: len,
        },
    })
}

fn make_audio_frame(size: usize, ts_us: i64) -> SharedFrame {
    Arc::new(MediaFrame {
        dts_us: ts_us,
        pts_us: ts_us,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from(vec![0x21; size]),
        },
    })
}

fn build_gop_batch() -> (Vec<SharedFrame>, u64) {
    // 32-frame live batch: 1x 64KB IDR + 23x 8KB P-frames + 8x 256B AAC frames
    let mut frames = Vec::with_capacity(32);
    let mut total_bytes = 0u64;
    for i in 0..32usize {
        let ts_us = (i as i64) * 33_333;
        let f = if i == 0 {
            make_video_frame(true, 64 * 1024, ts_us)
        } else if i % 4 == 3 {
            make_audio_frame(256, ts_us)
        } else {
            make_video_frame(false, 8 * 1024, ts_us)
        };
        total_bytes += f.byte_len() as u64;
        frames.push(f);
    }
    (frames, total_bytes)
}

fn bench_gop_ring_push(c: &mut Criterion) {
    let (batch, batch_bytes) = build_gop_batch();
    let ring = GopRingBuffer::new(DEFAULT_RING_CAPACITY);

    let mut group = c.benchmark_group("gop_ring_push");
    group.throughput(Throughput::Bytes(batch_bytes));
    group.bench_function("push_32_frame_batch", |b| {
        b.iter(|| {
            for frame in &batch {
                ring.push(Arc::clone(frame));
            }
            black_box(ring.in_frames.load(std::sync::atomic::Ordering::Relaxed));
        });
    });
    group.finish();
}

fn bench_gop_ring_fanout(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (batch, batch_bytes) = build_gop_batch();

    let mut group = c.benchmark_group("gop_ring_zero_copy_fanout");
    for &num_readers in &[1usize, 16, 128, 512] {
        // Egress throughput across all subscribers receiving the 32-frame batch
        group.throughput(Throughput::Bytes(batch_bytes * (num_readers as u64)));
        group.bench_with_input(
            BenchmarkId::from_parameter(num_readers),
            &num_readers,
            |b, &n| {
                let ring = GopRingBuffer::new(DEFAULT_RING_CAPACITY);
                let policy = LagPolicy::LiveSmooth { initial_gops: 1 };
                let mut readers: Vec<_> = (0..n).map(|_| ring.subscribe(policy)).collect();

                b.iter(|| {
                    for frame in &batch {
                        ring.push(Arc::clone(frame));
                    }
                    let mut delivered = 0usize;
                    for reader in &mut readers {
                        if let ReadBatch::Frames { items, .. } =
                            rt.block_on(reader.next_batch(batch.len()))
                        {
                            delivered += items.len();
                        }
                    }
                    black_box(delivered);
                });
            },
        );
    }
    group.finish();
}

fn bench_gop_ring_lag_jump(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let keyframe = make_video_frame(true, 32 * 1024, 0);
    let pframe = make_video_frame(false, 4 * 1024, 33_333);

    let mut group = c.benchmark_group("gop_ring_lag_recovery");
    group.bench_function("realtime_jump_300_frames_to_latest_gop", |b| {
        let ring = GopRingBuffer::new(DEFAULT_RING_CAPACITY);
        let mut slow_reader = ring.subscribe(LagPolicy::RealTime { max_lag_frames: 60 });

        b.iter(|| {
            // Push 5 GOPs x 60 frames (300 frames) before the slow reader polls once
            for i in 0..300usize {
                if i % 60 == 0 {
                    ring.push(Arc::clone(&keyframe));
                } else {
                    ring.push(Arc::clone(&pframe));
                }
            }
            let res = rt.block_on(slow_reader.next_batch(32));
            black_box(res);
        });
    });
    group.finish();
}

fn bench_hub_lookup(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let hub = Hub::new();
    let mut guards = Vec::with_capacity(500);
    for i in 0..500usize {
        let key = StreamKey::new("live", &format!("room_{i:04}")).unwrap();
        let guard = rt
            .block_on(hub.publish(key, "rtmp", DEFAULT_RING_CAPACITY, None))
            .unwrap();
        guards.push(guard);
    }

    let mut group = c.benchmark_group("hub_registry_500_streams");
    group.bench_function("parse_stream_key_and_subscribe", |b| {
        let mut idx = 0usize;
        let paths: Vec<String> = (0..500).map(|i| format!("live/room_{i:04}")).collect();
        b.iter(|| {
            let path = &paths[idx % paths.len()];
            idx = idx.wrapping_add(7);
            let key = StreamKey::from_path(black_box(path)).unwrap();
            let sub = hub.subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 });
            black_box(sub);
        });
    });
    group.finish();
    drop(guards);
}

fn bench_timebase_math(c: &mut Criterion) {
    let mut group = c.benchmark_group("timebase_math");
    group.throughput(Throughput::Elements(1024));
    group.bench_function("rtp_extend_and_rescale_1024_pts", |b| {
        b.iter(|| {
            let mut ext = RtpTimestampExtender::default();
            let mut raw = 0xFFFF_F000u32; // crosses 32-bit wraparound boundary
            let mut acc = 0i64;
            for _ in 0..1024 {
                let pts_90k = ext.extend(black_box(raw));
                let pts_us = Rational::rescale(pts_90k, Rational::MPEG_90K, Rational::US);
                let pts_ms = Rational::rescale(pts_us, Rational::US, Rational::MS);
                acc = acc.wrapping_add(pts_ms);
                raw = raw.wrapping_add(3_000);
            }
            black_box(acc);
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_gop_ring_push,
    bench_gop_ring_fanout,
    bench_gop_ring_lag_jump,
    bench_hub_lookup,
    bench_timebase_math
);
criterion_main!(benches);
