use bytes::BytesMut;
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use rtmp::chunk::define::CHUNK_SIZE;
use rtmp::chunk::packetizer::ChunkPacketizer;
use rtmp::chunk::unpacketizer::{ChunkUnpacketizer, UnpackResult};
use rtmp::chunk::ChunkInfo;

fn build_128b_chunked_stream(csid: u8, ts: u32, payload: &[u8]) -> Vec<u8> {
    let mut wire = Vec::with_capacity(payload.len() + (payload.len() / 128) + 32);
    // fmt=0 basic header + 11-byte message header
    wire.push(csid & 0x3F);
    wire.extend_from_slice(&ts.to_be_bytes()[1..4]);
    let len = payload.len() as u32;
    wire.extend_from_slice(&len.to_be_bytes()[1..4]);
    wire.push(9); // video message type
    wire.extend_from_slice(&1u32.to_le_bytes());

    let mut offset = 0usize;
    while offset < payload.len() {
        let take = (payload.len() - offset).min(128);
        wire.extend_from_slice(&payload[offset..offset + take]);
        offset += take;
        if offset < payload.len() {
            // fmt=3 continuation basic header
            wire.push(0xC0 | (csid & 0x3F));
        }
    }
    wire
}

fn bench_rtmp_chunk_stream(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    // 64KB video keyframe message (msg_type_id = 9, csid = 6, stream_id = 1)
    let raw_64kb = vec![0x17u8; 64 * 1024];

    // Pre-generate 4096-byte chunked wire stream via ChunkPacketizer (16 chunks for 64KB)
    let wire_4096b: Vec<u8> = rt.block_on(async {
        let mut out = Vec::with_capacity(68 * 1024);
        let mut pkt = ChunkPacketizer::new(&mut out);
        let mut info = ChunkInfo::new(
            6,
            0,
            1_000,
            raw_64kb.len() as u32,
            9,
            1,
            BytesMut::from(raw_64kb.as_slice()),
        );
        pkt.write_chunk(&mut info).await.unwrap();
        out
    });

    // Pre-generate unnegotiated 128-byte chunked wire stream (512 chunks for 64KB)
    let wire_128b = build_128b_chunked_stream(6, 1_000, &raw_64kb);

    let mut group = c.benchmark_group("rtmp_chunk_64kb_video");
    group.throughput(Throughput::Bytes(64 * 1024));

    group.bench_function("packetize_64kb_into_4096b_chunks", |b| {
        let mut sink = Vec::with_capacity(68 * 1024);
        let mut ts = 1_000u32;
        b.iter(|| {
            sink.clear();
            rt.block_on(async {
                let mut pkt = ChunkPacketizer::new(&mut sink);
                let mut info = ChunkInfo::new(
                    6,
                    0,
                    ts,
                    raw_64kb.len() as u32,
                    9,
                    1,
                    BytesMut::from(black_box(raw_64kb.as_slice())),
                );
                pkt.write_chunk(&mut info).await.unwrap();
            });
            ts = ts.wrapping_add(33);
            black_box(sink.len());
        });
    });

    group.bench_function("unpacketize_64kb_from_16x4096b_chunks", |b| {
        b.iter(|| {
            let mut unpkt = ChunkUnpacketizer::new();
            unpkt.update_max_chunk_size(CHUNK_SIZE as usize);
            unpkt.extend_data(black_box(&wire_4096b));
            match unpkt.read_chunks().unwrap() {
                UnpackResult::Chunks(chunks) => black_box(chunks.len()),
                other => panic!("unexpected unpack result: {other:?}"),
            };
        });
    });

    group.bench_function("unpacketize_64kb_from_512x128b_chunks", |b| {
        b.iter(|| {
            let mut unpkt = ChunkUnpacketizer::new();
            unpkt.extend_data(black_box(&wire_128b));
            match unpkt.read_chunks().unwrap() {
                UnpackResult::Chunks(chunks) => black_box(chunks.len()),
                other => panic!("unexpected unpack result: {other:?}"),
            };
        });
    });

    group.finish();
}

criterion_group!(benches, bench_rtmp_chunk_stream);
criterion_main!(benches);
