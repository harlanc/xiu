use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use xsrt::crypto::{KeySize, SrtCryptoContext, PBKDF2_ITERATIONS};
use xsrt::packet::SeqNumber;

/// Standard live SRT payload size: 7 x 188-byte MPEG-TS packets = 1316 bytes (fits 1500 MTU).
const LIVE_SRT_PAYLOAD_LEN: usize = 7 * 188;

fn bench_srt_aes_ctr_dataplane(c: &mut Criterion) {
    let mut group = c.benchmark_group("srt_aes_ctr_1316b_packet");
    group.throughput(Throughput::Bytes(LIVE_SRT_PAYLOAD_LEN as u64));

    for (label, key_size) in [("aes128", KeySize::Aes128), ("aes256", KeySize::Aes256)] {
        let (tx_ctx, km) =
            SrtCryptoContext::new_initiator("xiu-bench-aes-secret-key", key_size).unwrap();
        let (rx_ctx, _) =
            SrtCryptoContext::from_km_req("xiu-bench-aes-secret-key", Some(key_size), &km).unwrap();

        group.bench_with_input(
            BenchmarkId::new("encrypt_in_place", label),
            &key_size,
            |b, _| {
                let mut buf = [0x47u8; LIVE_SRT_PAYLOAD_LEN];
                let mut seq = SeqNumber::new_truncate(1);
                b.iter(|| {
                    let s = seq.increment();
                    let slot = tx_ctx.encrypt_in_place(s, black_box(&mut buf)).unwrap();
                    black_box(slot);
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("decrypt_in_place", label),
            &key_size,
            |b, _| {
                let mut buf = [0x47u8; LIVE_SRT_PAYLOAD_LEN];
                let slot = tx_ctx
                    .encrypt_in_place(SeqNumber::new_truncate(1), &mut buf)
                    .unwrap();
                let mut seq = SeqNumber::new_truncate(1);
                b.iter(|| {
                    let s = seq.increment();
                    rx_ctx
                        .decrypt_in_place(slot, s, black_box(&mut buf))
                        .unwrap();
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("encrypt_payload_alloc_bytes", label),
            &key_size,
            |b, _| {
                let plain = [0x47u8; LIVE_SRT_PAYLOAD_LEN];
                let mut seq = SeqNumber::new_truncate(1);
                b.iter(|| {
                    let s = seq.increment();
                    let out = tx_ctx.encrypt_payload(s, black_box(&plain)).unwrap();
                    black_box(out);
                });
            },
        );
    }

    group.finish();
}

fn bench_srt_km_handshake(c: &mut Criterion) {
    let mut group = c.benchmark_group("srt_km_handshake_pbkdf2");
    group.sample_size(30);

    group.bench_function(
        format!("kmreq_kmrsp_aes128_{PBKDF2_ITERATIONS}_iters"),
        |b| {
            b.iter(|| {
                let (_, km) = SrtCryptoContext::new_initiator(
                    black_box("xiu-bench-aes-secret-key"),
                    KeySize::Aes128,
                )
                .unwrap();
                let (rx, rsp) = SrtCryptoContext::from_km_req(
                    black_box("xiu-bench-aes-secret-key"),
                    Some(KeySize::Aes128),
                    black_box(&km),
                )
                .unwrap();
                black_box((rx.key_size(), rsp.wrapped_keys.len()));
            });
        },
    );

    group.finish();
}

criterion_group!(
    benches,
    bench_srt_aes_ctr_dataplane,
    bench_srt_km_handshake
);
criterion_main!(benches);
