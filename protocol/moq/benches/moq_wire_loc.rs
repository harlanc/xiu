use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use xiu_core::media::{AudioCodec, FramePayload, MediaFrame, VideoCodec, VideoCodecConfig};
use xmoq::loc::{pack_media_frame, LocAudioUnpacker, LocPtsNormalizer, LocVideoUnpacker};
use xmoq::varint::{decode_varint, encode_varint};
use xmoq::wire::subgroup::{
    GroupFlags, GroupHeader, ObjectStatus, SubgroupObject, SubgroupReader, SubgroupWriter,
};

fn bench_moq_varint(c: &mut Criterion) {
    let values: [u64; 8] = [
        0,
        37,
        63,
        15_293,
        16_384,
        494_878_333,
        1_073_741_824,
        151_288_809_941_952_652,
    ];
    let mut group = c.benchmark_group("moq_quic_varint");
    group.throughput(Throughput::Elements(values.len() as u64 * 128));

    group.bench_function("encode_decode_1024_mixed_varints", |b| {
        let mut buf = BytesMut::with_capacity(8 * 1024);
        b.iter(|| {
            buf.clear();
            for _ in 0..128 {
                for &v in &values {
                    encode_varint(black_box(v), &mut buf).unwrap();
                }
            }
            let mut slice: &[u8] = &buf;
            let mut sum = 0u64;
            while !slice.is_empty() {
                let (v, used) = decode_varint(slice).unwrap();
                sum = sum.wrapping_add(v);
                slice = &slice[used..];
            }
            black_box(sum);
        });
    });

    group.finish();
}

fn bench_moq_loc_container(c: &mut Criterion) {
    let sps = Bytes::from_static(&[0x67, 0x42, 0x00, 0x1F, 0xE9, 0x01, 0x40, 0x7B, 0x20]);
    let pps = Bytes::from_static(&[0x68, 0xCE, 0x06, 0xE2]);
    let vcfg = VideoCodecConfig::H264 {
        sps,
        pps,
        width: 1280,
        height: 720,
    };

    // 64KB multi-slice H.264 keyframe (4 slices x 16KB)
    let units: Arc<[Bytes]> = (0..4)
        .map(|i| {
            let mut v = vec![0x65; 16 * 1024];
            v[1] = i as u8;
            Bytes::from(v)
        })
        .collect::<Vec<_>>()
        .into();
    let vframe = MediaFrame {
        dts_us: 1_000_000,
        pts_us: 1_000_000,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            units,
            total_bytes: 64 * 1024,
        },
    };
    let mut norm = LocPtsNormalizer::new();
    let packed_video = pack_media_frame(&vframe, &mut norm).unwrap().unwrap();

    let aframe = MediaFrame {
        dts_us: 1_000_000,
        pts_us: 1_000_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Opus,
            data: Bytes::from(vec![0x78; 160]),
        },
    };
    let packed_audio = pack_media_frame(&aframe, &mut norm).unwrap().unwrap();

    let mut group = c.benchmark_group("moq_loc_draft04_container");

    group.throughput(Throughput::Bytes(64 * 1024));
    group.bench_function("pack_h264_idr_64kb_4_slices", |b| {
        let mut pts_norm = LocPtsNormalizer::new();
        b.iter(|| {
            let obj = pack_media_frame(black_box(&vframe), &mut pts_norm)
                .unwrap()
                .unwrap();
            black_box(obj.len());
        });
    });

    group.throughput(Throughput::Bytes(64 * 1024));
    group.bench_function("unpack_h264_idr_64kb_zero_copy", |b| {
        let mut unpacker = LocVideoUnpacker::new(VideoCodec::H264, Some(4), Some(vcfg.clone()));
        b.iter(|| {
            let frame = unpacker
                .unpack(black_box(packed_video.clone()))
                .unwrap()
                .unwrap();
            black_box(frame.frame.byte_len());
        });
    });

    group.throughput(Throughput::Elements(1));
    group.bench_function("pack_and_unpack_opus_160b", |b| {
        let mut pts_norm = LocPtsNormalizer::new();
        let mut unpacker = LocAudioUnpacker::new(AudioCodec::Opus);
        b.iter(|| {
            let _ = pack_media_frame(black_box(&aframe), &mut pts_norm).unwrap();
            let decoded = unpacker
                .unpack(black_box(packed_audio.clone()))
                .unwrap()
                .unwrap();
            black_box(decoded.byte_len());
        });
    });

    group.finish();
}

fn bench_moq_subgroup_stream(c: &mut Criterion) {
    // 30-frame live GOP over a single MOQT Subgroup unidirectional stream:
    // GroupHeader + 1x 48KB IDR + 29x 6KB P-frames + EndOfGroup marker
    let flags = GroupFlags::live_gop();
    let header = GroupHeader::live_gop(1, 42, 128);
    let idr = Bytes::from(vec![0x65; 48 * 1024]);
    let pframe = Bytes::from(vec![0x41; 6 * 1024]);
    let gop_payload_bytes = (idr.len() + 29 * pframe.len()) as u64;

    let encode_gop = || -> Bytes {
        let mut buf = BytesMut::with_capacity(gop_payload_bytes as usize + 512);
        header.encode(&mut buf).unwrap();
        let mut writer = SubgroupWriter::new(flags);
        for obj_id in 0..30u64 {
            let payload = if obj_id == 0 {
                idr.clone()
            } else {
                pframe.clone()
            };
            writer
                .encode_object(&SubgroupObject::normal(obj_id, payload), &mut buf)
                .unwrap();
        }
        writer
            .encode_object(
                &SubgroupObject::status_marker(30, ObjectStatus::EndOfGroup),
                &mut buf,
            )
            .unwrap();
        buf.freeze()
    };

    let wire_gop = encode_gop();

    let mut group = c.benchmark_group("moq_subgroup_gop_stream");
    group.throughput(Throughput::Bytes(gop_payload_bytes));

    group.bench_function("encode_30_frame_gop_with_end_marker", |b| {
        b.iter(|| {
            let out = encode_gop();
            black_box(out.len());
        });
    });

    group.bench_function("decode_30_frame_gop_zero_copy", |b| {
        b.iter(|| {
            let raw = black_box(wire_gop.clone());
            let (hdr, used) = GroupHeader::decode(&raw).unwrap();
            let mut cursor = raw.slice(used..);
            let mut reader = SubgroupReader::new(hdr.flags);
            let mut count = 0usize;
            while let Some((obj, n)) = reader.decode_next(&cursor).unwrap() {
                cursor = cursor.slice(n..);
                count += 1;
                black_box(&obj);
                if reader.is_ended() {
                    break;
                }
            }
            black_box(count);
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_moq_varint,
    bench_moq_loc_container,
    bench_moq_subgroup_stream
);
criterion_main!(benches);
