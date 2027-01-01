use bytes::{BufMut, Bytes, BytesMut};
use xsrt::packet::*;

#[test]
fn counters_and_loss_ranges_wrap_at_their_own_bit_widths() {
    let mut last = MsgNumber::new(MsgNumber::MASK).unwrap();
    assert!(MsgNumber::new(MsgNumber::MODULO).is_err());
    let old = last.increment();
    assert_eq!(last.to_string(), "0");
    assert_eq!(last - 1, old);
    assert!(old < last);
    assert_eq!(last.offset_from(old), 1);
    assert_eq!(old.offset_from(last), -1);
    let zero = SeqNumber::new(0).unwrap();
    let end = zero - 1;
    assert_eq!(end.to_string(), "2147483647");
    assert!(compress_loss_seqs(&[]).is_empty());
    let compressed = compress_loss_seqs(&[end, end, zero, zero + 2]);
    assert_eq!(
        compressed,
        [LossRange::new(end, zero), LossRange::single(zero + 2)]
    );
    assert_eq!(
        decompress_loss_ranges(&compressed, 3).unwrap(),
        [end, zero, zero + 2]
    );
    assert!(decompress_loss_ranges(&compressed, 2).is_err());
    assert!(LossRange::new(zero + 2, zero).count().is_err());
}

#[test]
fn handshake_codes_preserve_wire_identity() {
    for code in [0, 1, -1, -2] {
        assert_eq!(ShakeType::from_i32(code).unwrap().to_i32(), code);
    }
    assert!(ShakeType::from_i32(42).is_err());
    assert_eq!(SocketType::from_u16(1).unwrap(), SocketType::Stream);
    assert!(SocketType::from_u16(9).is_err());
    for code in (1001..=1016)
        .chain(2000..=2003)
        .chain(2400..=2406)
        .chain([2409, 2415, 2423, 2424, 2500, 2501, 2502, 2503, 2505, 2507])
    {
        let reason = RejectReason::from_code(code);
        assert!(!matches!(reason, RejectReason::Other(_)), "{code}");
        assert_eq!(reason.code(), code);
        assert!(reason.to_string().ends_with(&format!("({code})")));
    }
    let unknown = RejectReason::from_code(2999);
    assert_eq!(unknown.code(), 2999);
    assert_eq!(unknown.to_string(), "Reject(2999)");
}

fn roundtrip(pkt: SrtPacket) {
    let bytes = pkt.to_bytes();
    let mut encoded = BytesMut::new();
    pkt.encode(&mut encoded);
    assert_eq!(encoded.freeze(), bytes);
    let decoded = SrtPacket::parse(&bytes).unwrap();
    assert_eq!(decoded.timestamp(), pkt.timestamp());
    assert_eq!(
        decoded.dest_sockid(),
        SrtPacket::peek_dest_sockid(&bytes).unwrap()
    );
    assert_eq!(decoded, pkt);
}

#[test]
fn control_and_data_round_trips() {
    let seq = SeqNumber::new(42).unwrap();
    let lite = AckControlInfo::Lite { ack_seq: seq };
    let small = AckControlInfo::Small {
        ack_seq: seq,
        stats: AckStats {
            rtt_us: 500,
            ..Default::default()
        },
    };
    assert_eq!(lite.ack_number(), None);
    assert!(lite.stats().is_none());
    assert_eq!(small.stats().unwrap().rtt_us, 500);
    assert_eq!(small.ack_number(), None);
    let response = KmResponse::Error(3);
    assert_eq!(response.size_words(), 1);
    assert_eq!(SrtControlPacket::Reject.size_words(), 0);
    for control_type in [
        ControlType::Ack(lite),
        ControlType::Ack(small),
        ControlType::CongestionWarning,
        ControlType::PeerError(88),
        ControlType::Srt(SrtControlPacket::Reject),
        ControlType::Srt(SrtControlPacket::Congestion("live".into())),
        ControlType::Srt(SrtControlPacket::KeyRefreshResponse(response)),
    ] {
        roundtrip(SrtPacket::Control(ControlPacket {
            timestamp: 999,
            dest_sockid: 123,
            control_type,
        }));
    }
    let mut data = BytesMut::zeroed(16);
    data[4] = 0xc0;
    data[11] = 25;
    data[15] = 7;
    data.extend_from_slice(b"frame");
    let pkt = SrtPacket::parse(&data.freeze()).unwrap();
    assert_eq!((pkt.timestamp(), pkt.dest_sockid()), (25, 7));
    roundtrip(pkt);
}

#[test]
fn malformed_control_headers_and_nak_ranges() {
    for n in 0..16 {
        let buf = Bytes::from(vec![0; n]);
        assert!(SrtPacket::parse(&buf).is_err());
        assert!(DataPacket::parse(&buf).is_err());
        assert!(SrtPacket::peek_dest_sockid(&buf).is_err());
        assert!(ControlPacket::parse_slice(&buf, None).is_err());
    }
    assert!(ControlPacket::parse_slice(&[0; 16], None).is_err());
    assert!(DataPacket::parse(&Bytes::from_static(&[0xff; 16])).is_err());
    assert!(DataEncryption::from_header_byte(0x18).is_err());
    for (kind, cif) in [
        (2, &[][..]),
        (7, &[0; 4]),
        (3, &[1]),
        (3, &[128, 0, 0, 1]),
        (3, &[128, 0, 0, 1, 128, 0, 0, 9]),
        (88, &[]),
    ] {
        let mut raw = BytesMut::new();
        raw.put_u16(0x8000 | kind);
        raw.resize(16, 0);
        raw.extend_from_slice(cif);
        assert!(ControlPacket::parse_slice(&raw, None).is_err(), "{kind}");
    }
}

#[test]
fn extension_size_and_type_guards() {
    assert!(SrtHsExtension::parse(&mut &[0; 11][..]).is_err());
    assert!(SrtControlPacket::parse(99, &mut &[][..]).is_err());
    assert!(SrtControlPacket::parse(5, &mut &[b'x'; 516][..]).is_err());
    let header = [0x12, 0x20, 0x29, 1, 0, 0, 0, 0, 2, 0, 2, 0, 0, 0, 4, 4];
    for n in 0..=16 {
        assert!(KeyingMaterialMessage::parse(&mut &header[..n]).is_err());
    }
    for index in [0, 1, 3, 10, 14, 15] {
        let mut msg = header.to_vec();
        msg.resize(56, 0);
        msg[index] = 0;
        assert!(
            KeyingMaterialMessage::parse(&mut msg.as_slice()).is_err(),
            "{index}"
        );
    }
    let parse = |raw: &[u8]| HandshakeControlInfo::parse(&mut &raw[..], None);
    assert!(parse(&[0; 47]).is_err());
    assert!(parse(&[0; 48]).is_err());
    let mut raw = vec![0; 48];
    raw[3] = 5;
    raw[23] = 1;
    assert!(parse(&raw).is_err());
    raw[20..24].copy_from_slice(&(-1i32).to_be_bytes());
    raw.extend_from_slice(&[0, 6, 0, 1]);
    assert!(parse(&raw).is_err());
    raw.extend_from_slice(b"evil"); // Little-endian string "live".
    raw.extend_from_slice(&[0, 90, 0, 0]);
    let hs = parse(&raw).unwrap();
    let mut out = BytesMut::new();
    hs.encode(&mut out);
    assert_eq!(parse(&out).unwrap(), hs);
    raw.push(0);
    assert!(parse(&raw).is_err());
}
