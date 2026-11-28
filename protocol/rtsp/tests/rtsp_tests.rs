use base64::{engine::general_purpose, Engine as _};
use bytes::{BufMut, Bytes, BytesMut};
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use xiu_core::hub::Hub;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, StreamKey, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};
use xrtsp::relay::pull_client_manager::RtspPullClientManager;
use xrtsp::rtp::rtp_aac::{RtpAacPacker, RtpAacUnPacker};
use xrtsp::rtp::rtp_h264::{RtpH264Packer, RtpH264UnPacker};
use xrtsp::rtp::rtp_h265::{RtpH265Packer, RtpH265UnPacker};
use xrtsp::rtp::rtp_header::RtpHeader;
use xrtsp::rtp::utils::UnpackedItem;
use xrtsp::rtp::{RtpPacket, RtpPiece};
use xrtsp::rtsp::RtspServer;
use xrtsp::rtsp_transport::ProtocolType;
use xrtsp::session::client_session::RtspClientSession;
use xrtsp::session::define::ClientSessionType;

fn sample_h264_sps_pps() -> (Bytes, Bytes) {
    let sps = general_purpose::STANDARD
        .decode("Z2QAFqyyAUBf8uAiAAADAAIAAAMAPB4sXJA=")
        .unwrap();
    let pps = general_purpose::STANDARD.decode("aOvDyyLA").unwrap();
    (Bytes::from(sps), Bytes::from(pps))
}

#[test]
fn h264_rtp_zero_copy_single_stap_and_fua_roundtrip() {
    let (sps, pps) = sample_h264_sps_pps();

    // 1. Single NALU zero-copy slice check
    let small_idr = Bytes::from_static(&[0x65, 0x88, 0x84, 0x21, 0xA0]);
    let mut packer = RtpH264Packer::new(96, 0x1234_5678, 10, 1400);
    let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    packer.pack_units(std::slice::from_ref(&small_idr), 90_000, &mut pieces);
    assert_eq!(pieces.len(), 1);
    assert_eq!(pieces[0].header.marker, 1);
    assert_eq!(pieces[0].payload.as_ptr(), small_idr.as_ptr());

    let raw_pkt = pieces[0].to_rtp_bytes();
    let parsed = RtpPacket::parse(raw_pkt.clone()).unwrap();
    let mut unpacker = RtpH264UnPacker::new(90_000);
    let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
    unpacker.unpack(&parsed, &mut out).unwrap();
    assert_eq!(out.len(), 1);
    match &out[0] {
        UnpackedItem::Frame(f) => match &f.payload {
            FramePayload::Video {
                is_keyframe, units, ..
            } => {
                assert!(*is_keyframe);
                assert_eq!(units.len(), 1);
                assert_eq!(units[0], small_idr);
                // Underlying slice points straight into `raw_pkt` without copying!
                assert_eq!(units[0].as_ptr(), unsafe { raw_pkt.as_ptr().add(12) });
            }
            _ => panic!("expected video frame"),
        },
        _ => panic!("expected frame"),
    }

    // 2. Multi-NALU AU: SEI + fragmented 4000-byte IDR -> marker only on final FU-A packet
    let sei = Bytes::from_static(&[0x06, 0x05, 0x02, 0x11, 0x22, 0x80]);
    let mut big_idr_vec = vec![0x65];
    for i in 0..4000usize {
        big_idr_vec.push((i & 0xFF) as u8);
    }
    let big_idr = Bytes::from(big_idr_vec);

    pieces.clear();
    packer.pack_units(
        &[sps.clone(), pps.clone(), sei.clone(), big_idr.clone()],
        180_000,
        &mut pieces,
    );
    assert!(pieces.len() >= 6);
    for p in &pieces[..pieces.len() - 1] {
        assert_eq!(
            p.header.marker, 0,
            "only the final packet of AU may carry M=1"
        );
    }
    assert_eq!(pieces.last().unwrap().header.marker, 1);

    out.clear();
    let mut unpacker2 = RtpH264UnPacker::new(90_000);
    for piece in &pieces {
        let pkt = RtpPacket::parse(piece.to_rtp_bytes()).unwrap();
        unpacker2.unpack(&pkt, &mut out).unwrap();
    }

    assert_eq!(out.len(), 2, "expected VideoConfig followed by keyframe AU");
    assert!(matches!(
        &out[0],
        UnpackedItem::VideoConfig(VideoCodecConfig::H264 { width, height, .. }) if *width > 0 && *height > 0
    ));
    match &out[1] {
        UnpackedItem::Frame(f) => match &f.payload {
            FramePayload::Video {
                is_keyframe,
                units,
                total_bytes,
                ..
            } => {
                assert!(*is_keyframe);
                assert_eq!(units.len(), 2);
                assert_eq!(units[0], sei);
                assert_eq!(units[1], big_idr);
                assert_eq!(*total_bytes, sei.len() + big_idr.len());
            }
            _ => panic!("expected video payload"),
        },
        _ => panic!("expected unpacked frame"),
    }

    // 3. STAP-A aggregation packet unpacking
    let mut stap = BytesMut::new();
    stap.put_u8(24); // STAP-A
    stap.put_u16(sps.len() as u16);
    stap.put_slice(&sps);
    stap.put_u16(pps.len() as u16);
    stap.put_slice(&pps);
    stap.put_u16(small_idr.len() as u16);
    stap.put_slice(&small_idr);
    let stap_pkt = RtpPacket {
        header: RtpHeader {
            version: 2,
            marker: 1,
            payload_type: 96,
            seq_number: 99,
            timestamp: 270_000,
            ssrc: 1,
            ..Default::default()
        },
        payload: stap.freeze(),
        ..Default::default()
    };
    out.clear();
    let mut stap_unpacker = RtpH264UnPacker::new(90_000);
    stap_unpacker.unpack(&stap_pkt, &mut out).unwrap();
    assert_eq!(out.len(), 2);
}

#[test]
fn h265_fu_fragmentation_preserves_6bit_nal_type() {
    let mut big_hevc_idr = vec![(19u8 << 1), 0x01]; // IDR_W_RADL (type 19)
    big_hevc_idr.extend((0..3200usize).map(|i| (i % 251) as u8));
    let nalu = Bytes::from(big_hevc_idr);

    let mut packer = RtpH265Packer::new(96, 0xAABB_CCDD, 1, 1400);
    let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    packer.pack_units(std::slice::from_ref(&nalu), 90_000, &mut pieces);
    assert_eq!(pieces.len(), 3);
    assert_eq!(pieces[0].header.marker, 0);
    assert_eq!(pieces[1].header.marker, 0);
    assert_eq!(pieces[2].header.marker, 1);

    let mut unpacker = RtpH265UnPacker::new(90_000);
    let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
    for p in &pieces {
        let pkt = RtpPacket::parse(p.to_rtp_bytes()).unwrap();
        unpacker.unpack(&pkt, &mut out).unwrap();
    }
    assert_eq!(out.len(), 1);
    match &out[0] {
        UnpackedItem::Frame(f) => match &f.payload {
            FramePayload::Video {
                codec,
                is_keyframe,
                units,
                ..
            } => {
                assert_eq!(*codec, VideoCodec::H265);
                assert!(*is_keyframe);
                assert_eq!(units.len(), 1);
                assert_eq!(units[0], nalu);
            }
            _ => panic!("expected h265 frame"),
        },
        _ => panic!("expected frame"),
    }
}

#[test]
fn aac_multi_au_zero_copy_and_44100_exact_timestamps() {
    let au1 = Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01]);
    let au2 = Bytes::from_static(&[0xCA, 0xFE, 0xBA, 0xBE, 0x02, 0x03]);

    let mut payload = BytesMut::new();
    payload.put_u16(32); // 2 AU headers = 32 bits
    payload.put_u16((au1.len() as u16) << 3);
    payload.put_u16((au2.len() as u16) << 3);
    payload.put_slice(&au1);
    payload.put_slice(&au2);

    let pkt = RtpPacket {
        header: RtpHeader {
            version: 2,
            marker: 1,
            payload_type: 97,
            seq_number: 1,
            timestamp: 44_100,
            ssrc: 7,
            ..Default::default()
        },
        payload: payload.freeze(),
        ..Default::default()
    };

    let mut unpacker = RtpAacUnPacker::new(44_100);
    let mut out: SmallVec<[UnpackedItem; 4]> = SmallVec::new();
    unpacker.unpack(&pkt, &mut out).unwrap();
    assert_eq!(out.len(), 2);

    // Next packet exactly 1 second (44100 ticks) later -> must be exactly 1_000_000 us (0 drift!)
    let mut packer = RtpAacPacker::new(97, 7, 2);
    let mut pieces: SmallVec<[RtpPiece; 16]> = SmallVec::new();
    packer.pack_frame(&au1, 88_200, &mut pieces);
    let pkt2 = RtpPacket::parse(pieces[0].to_rtp_bytes()).unwrap();
    out.clear();
    unpacker.unpack(&pkt2, &mut out).unwrap();
    match &out[0] {
        UnpackedItem::Frame(f) => {
            assert_eq!(f.pts_us, 1_000_000);
            match &f.payload {
                FramePayload::Audio { codec, data } => {
                    assert_eq!(*codec, AudioCodec::Aac);
                    assert_eq!(data, &au1);
                }
                _ => panic!("expected audio"),
            }
        }
        _ => panic!("expected frame"),
    }
}

async fn spawn_test_rtsp_server(hub: Arc<Hub>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _ = RtspServer::serve_listener(listener, hub, None).await;
    });
    addr
}

fn push_sample_gop(ring: &xiu_core::ring::GopRingBuffer) {
    let (sps, pps) = sample_h264_sps_pps();
    ring.set_video_config(VideoCodecConfig::H264 {
        sps,
        pps,
        width: 320,
        height: 240,
    });
    ring.set_audio_config(AudioCodecConfig::Aac {
        asc: Bytes::from_static(&[0x11, 0x90]),
        sample_rate: 48_000,
        channels: 2,
    });

    let mut idr = vec![0x65];
    idr.extend((0..2000usize).map(|i| (i & 0xFF) as u8));
    let idr_bytes = Bytes::from(idr);
    ring.push(Arc::new(MediaFrame {
        dts_us: 0,
        pts_us: 0,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: true,
            total_bytes: idr_bytes.len(),
            units: Arc::from([idr_bytes]),
        },
    }));
    ring.push(Arc::new(MediaFrame {
        dts_us: 21_333,
        pts_us: 21_333,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
        },
    }));
    let p_bytes = Bytes::from_static(&[0x41, 0x9A, 0x22, 0x33, 0x44]);
    ring.push(Arc::new(MediaFrame {
        dts_us: 66_667,
        pts_us: 66_667,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: false,
            total_bytes: p_bytes.len(),
            units: Arc::from([p_bytes]),
        },
    }));
}

#[tokio::test]
async fn rtsp_tcp_announce_and_play_and_udp_play_end_to_end() {
    let src_hub = Hub::new();
    let server_hub = Hub::new();
    let tcp_dst_hub = Hub::new();
    let udp_dst_hub = Hub::new();

    let server_addr = spawn_test_rtsp_server(Arc::clone(&server_hub)).await;
    let key = StreamKey::new("live", "cam").unwrap();

    // Source stream in `src_hub` -> pushed into `server_hub` via RTSP ANNOUNCE over TCP
    let src_pub = src_hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    push_sample_gop(&src_pub.stream.ring);

    let mut push_rx = server_hub.watch_publish();
    let server_addr_push = server_addr.clone();
    let src_hub_clone = Arc::clone(&src_hub);
    let push_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_push,
            "live/cam".to_string(),
            ProtocolType::TCP,
            src_hub_clone,
            ClientSessionType::Push,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let published_key = tokio::time::timeout(Duration::from_secs(3), push_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published_key, key);

    // Wait until the server ring receives the pushed frames
    let (_, mut srv_reader) = server_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    let mut got_video = false;
    let mut got_audio = false;
    while !(got_video && got_audio) {
        match tokio::time::timeout(Duration::from_secs(3), srv_reader.next_batch(8))
            .await
            .unwrap()
        {
            ReadBatch::Frames { items, .. } => {
                for f in items {
                    match &f.payload {
                        FramePayload::Video { .. } => got_video = true,
                        FramePayload::Audio { .. } => got_audio = true,
                        _ => {}
                    }
                }
            }
            ReadBatch::TracksUpdated(_) => {}
            ReadBatch::Closed => panic!("unexpected close"),
        }
    }

    // 1. RTSP PLAY over TCP into `tcp_dst_hub`
    let mut tcp_rx = tcp_dst_hub.watch_publish();
    let server_addr_tcp = server_addr.clone();
    let tcp_hub_clone = Arc::clone(&tcp_dst_hub);
    let tcp_pull_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_tcp,
            "live/cam".to_string(),
            ProtocolType::TCP,
            tcp_hub_clone,
            ClientSessionType::Pull,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let _ = tokio::time::timeout(Duration::from_secs(3), tcp_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (_, mut tcp_reader) = tcp_dst_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();

    // 2. RTSP PLAY over UDP into `udp_dst_hub`
    let mut udp_rx = udp_dst_hub.watch_publish();
    let server_addr_udp = server_addr.clone();
    let udp_hub_clone = Arc::clone(&udp_dst_hub);
    let udp_pull_handle = tokio::spawn(async move {
        let mut client = RtspClientSession::new(
            server_addr_udp,
            "live/cam".to_string(),
            ProtocolType::UDP,
            udp_hub_clone,
            ClientSessionType::Pull,
        )
        .await
        .unwrap();
        let _ = client.run().await;
    });

    let _ = tokio::time::timeout(Duration::from_secs(3), udp_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (_, mut udp_reader) = udp_dst_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();

    // Push live frames so both TCP and UDP players receive fresh RTP packets
    let live_p = Bytes::from_static(&[0x41, 0x9A, 0x55, 0x66, 0x77]);
    src_pub.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 133_333,
        pts_us: 133_333,
        payload: FramePayload::Video {
            codec: VideoCodec::H264,
            is_keyframe: false,
            total_bytes: live_p.len(),
            units: Arc::from([live_p]),
        },
    }));
    src_pub.stream.ring.push(Arc::new(MediaFrame {
        dts_us: 150_000,
        pts_us: 150_000,
        payload: FramePayload::Audio {
            codec: AudioCodec::Aac,
            data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
        },
    }));

    for reader in [&mut tcp_reader, &mut udp_reader] {
        let mut v_ok = false;
        let mut a_ok = false;
        while !(v_ok && a_ok) {
            match tokio::time::timeout(Duration::from_secs(3), reader.next_batch(8))
                .await
                .unwrap()
            {
                ReadBatch::Frames { items, .. } => {
                    for f in items {
                        match &f.payload {
                            FramePayload::Video { .. } => v_ok = true,
                            FramePayload::Audio { .. } => a_ok = true,
                            _ => {}
                        }
                    }
                }
                ReadBatch::TracksUpdated(_) => {}
                ReadBatch::Closed => panic!("unexpected close"),
            }
        }
    }

    drop(src_pub);
    push_handle.abort();
    tcp_pull_handle.abort();
    udp_pull_handle.abort();
}

#[tokio::test]
async fn rtsp_pull_relay_manager_reconnects_and_stops_cleanly() {
    let upstream_hub = Hub::new();
    let downstream_hub = Hub::new();
    let upstream_addr = spawn_test_rtsp_server(Arc::clone(&upstream_hub)).await;

    let manager = RtspPullClientManager::new(Arc::clone(&downstream_hub));
    let key = StreamKey::new("live", "relay").unwrap();
    let mut down_watch = downstream_hub.watch_publish();

    manager
        .start_pull(
            "relay-1".to_string(),
            "live/relay".to_string(),
            upstream_addr,
        )
        .unwrap();

    // Round 1 publication on upstream
    let up_pub1 = upstream_hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    push_sample_gop(&up_pub1.stream.ring);

    let pub1 = tokio::time::timeout(Duration::from_secs(3), down_watch.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pub1, key);

    // Drop Round 1 upstream -> downstream publication must close
    let (_, mut down_reader1) = downstream_hub
        .subscribe(&key, LagPolicy::LiveSmooth { initial_gops: 1 })
        .unwrap();
    drop(up_pub1);
    loop {
        if matches!(
            tokio::time::timeout(Duration::from_secs(3), down_reader1.next_batch(8))
                .await
                .unwrap(),
            ReadBatch::Closed
        ) {
            break;
        }
    }

    // Round 2 publication on upstream -> manager must auto-reconnect without calling start_pull again!
    let up_pub2 = upstream_hub
        .publish(key.clone(), "rtmp", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    push_sample_gop(&up_pub2.stream.ring);

    let pub2 = tokio::time::timeout(Duration::from_secs(3), down_watch.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pub2, key);

    assert!(manager.stop_pull("relay-1"));
    drop(up_pub2);
}
