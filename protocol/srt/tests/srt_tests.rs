use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use bytes::{Bytes, BytesMut};
use xsrt::config::{SrtConfig, DEFAULT_MAX_TS_PAYLOAD_SIZE};
use xsrt::crypto::{
    aes_key_unwrap, aes_key_wrap, build_ctr_iv, pbkdf2_hmac_sha1, KeySize, SrtCryptoContext,
    RFC3394_DEFAULT_IV,
};
use xsrt::errors::SrtError;
use xsrt::handshake::{
    HandshakeCaller, HandshakeListener, ListenerHandshakeStep, NegotiatedSession, SynCookieJar,
};
use xsrt::packet::{
    compress_loss_seqs, decode_sid_le_words, decompress_loss_ranges, encode_sid_le_words,
    AckControlInfo, AckStats, ControlPacket, ControlType, CoreRejectReason, DataEncryption,
    DataPacket, HandshakeControlInfo, HandshakeVsInfo, HsV5Info, LossRange, MsgNumber,
    PacketLocation, RejectReason, SeqNumber, ServerRejectReason, ShakeType, SrtControlPacket,
    SrtHsExtension, SrtPacket, SrtShakeFlags, SRT_HEADER_SIZE, SRT_VERSION_CURRENT,
};
use xsrt::streamid::{SrtStreamMode, StreamIdInfo};

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2));
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

// ============================================================================
// 1. StreamID 4-Byte Little-Endian Word Flip Golden Vector Tests
// ============================================================================

#[test]
fn sid_le_word_flip_golden_vectors() {
    let cases: &[(&str, &[u8])] = &[
        // Exact 4-byte boundary: "abcd" -> ['d', 'c', 'b', 'a']
        ("abcd", b"dcba"),
        // Remainder 3: padded ['a', 'b', 'c', 0] -> [0, 'c', 'b', 'a']
        ("abc", &[0, b'c', b'b', b'a']),
        // Remainder 2: padded ['a', 'b', 0, 0] -> [0, 0, 'b', 'a']
        ("ab", &[0, 0, b'b', b'a']),
        // Remainder 1: padded ['a', 0, 0, 0] -> [0, 0, 0, 'a']
        ("a", &[0, 0, 0, b'a']),
        // Multi-word ACL string (25 bytes -> 7 x 4B words = 28 bytes):
        // "#!::" | "r=li" | "ve/t" | "est," | "m=pu" | "blis" | "h\0\0\0"
        (
            "#!::r=live/test,m=publish",
            b"::!#il=rt/ev,tseup=msilb\0\0\0h",
        ),
    ];

    for &(input, expected_wire) in cases {
        let mut buf = BytesMut::new();
        encode_sid_le_words(input, &mut buf);
        assert_eq!(
            &buf[..],
            expected_wire,
            "wire bytes mismatch for SID {input:?}"
        );

        let mut slice = &buf[..];
        let decoded = decode_sid_le_words(&mut slice).expect("decode SID");
        assert!(slice.is_empty());
        assert_eq!(decoded, input);
    }

    // Non-4-byte-aligned buffer must fail cleanly without panicking.
    let mut unaligned: &[u8] = b"dcb";
    assert!(matches!(
        decode_sid_le_words(&mut unaligned),
        Err(SrtError::MalformedPacket(_))
    ));
}

#[test]
fn sid_wire_layout_inside_hsv5_conclusion_packet() {
    let pkt = ControlPacket {
        timestamp: 42_000,
        dest_sockid: 0,
        control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
            init_seq_num: SeqNumber::new_truncate(1000),
            max_packet_size: 1500,
            max_flow_window: 8192,
            shake_type: ShakeType::Conclusion,
            socket_id: 0x1234_5678,
            syn_cookie: 0x55AA_1122,
            peer_addr: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            info: HandshakeVsInfo::V5(HsV5Info {
                crypto_size: None,
                ext_hs: Some(SrtControlPacket::HandshakeRequest(SrtHsExtension {
                    srt_version: SRT_VERSION_CURRENT,
                    flags: SrtShakeFlags::LIVE_DEFAULT,
                    recv_tsbpd_delay_ms: 120,
                    send_tsbpd_delay_ms: 120,
                })),
                ext_km: None,
                sid: Some("abcd".to_string()),
                congestion: None,
            }),
        })),
    };

    let raw = pkt.to_bytes();
    // Final 8 bytes of packet must be:
    // ext_type = 0x0005 (CMD_SID), ext_words = 0x0001, data = ['d', 'c', 'b', 'a']
    assert_eq!(
        &raw[raw.len() - 8..],
        &[0x00, 0x05, 0x00, 0x01, b'd', b'c', b'b', b'a']
    );

    let parsed = SrtPacket::parse(&raw).expect("parse conclusion packet");
    assert_eq!(parsed, SrtPacket::Control(pkt));
}

// ============================================================================
// 2. SeqNumber / MsgNumber Wrap-Around & Control/Data Packet Codec Tests
// ============================================================================

#[test]
fn seq_and_msg_number_modular_wrap_arithmetic() {
    let max_seq = SeqNumber::new(SeqNumber::MASK).unwrap();
    assert!(SeqNumber::new(SeqNumber::MODULO).is_err());

    let wrapped = max_seq + 1;
    assert_eq!(wrapped.as_raw(), 0);
    assert_eq!(wrapped - 1, max_seq);
    assert_eq!(wrapped.offset_from(max_seq), 1);
    assert_eq!(max_seq.offset_from(wrapped), -1);
    assert!(wrapped > max_seq);
    assert!(max_seq < wrapped);

    // 26-bit MsgNumber must never bleed into KK (bits 28..27) or R (bit 26).
    let mut msg = MsgNumber::new(MsgNumber::MASK).unwrap();
    assert_eq!(msg.increment_nonzero().as_raw(), MsgNumber::MASK);
    assert_eq!(msg.as_raw(), 1);

    let dp = DataPacket {
        seq_number: max_seq,
        message_loc: PacketLocation::ONLY,
        in_order: true,
        encryption: DataEncryption::Odd,
        retransmitted: true,
        message_number: MsgNumber::new(MsgNumber::MASK).unwrap(),
        timestamp: 0xDEAD_BEEF,
        dest_sockid: 0xCAFE_BABE,
        payload: Bytes::from_static(&[0x47; 188]),
    };
    let wire = dp.to_bytes();
    assert_eq!(wire.len(), SRT_HEADER_SIZE + 188);
    let parsed = DataPacket::parse(&wire).unwrap();
    assert_eq!(parsed, dp);
}

#[test]
fn control_packets_and_nak_wrap_compression_round_trip() {
    // Lost sequences crossing the 31-bit wrap boundary + isolated loss.
    let seqs = [
        SeqNumber::new_truncate(SeqNumber::MASK - 1),
        SeqNumber::new_truncate(SeqNumber::MASK),
        SeqNumber::new_truncate(0),
        SeqNumber::new_truncate(1),
        SeqNumber::new_truncate(7),
    ];
    let ranges = compress_loss_seqs(&seqs);
    assert_eq!(ranges.len(), 2);

    let nak_pkt = ControlPacket {
        timestamp: 999,
        dest_sockid: 42,
        control_type: ControlType::Nak(ranges),
    };
    let nak_bytes = nak_pkt.to_bytes();
    let SrtPacket::Control(parsed_nak) = SrtPacket::parse(&nak_bytes).unwrap() else {
        panic!("expected control packet");
    };
    let ControlType::Nak(parsed_ranges) = parsed_nak.control_type else {
        panic!("expected NAK");
    };
    let expanded = decompress_loss_ranges(&parsed_ranges, 64).unwrap();
    assert_eq!(expanded, seqs);

    // Guard against amplification/OOM when range exceeds max_items.
    let huge = [LossRange::new(
        SeqNumber::new_truncate(0),
        SeqNumber::new_truncate(50_000),
    )];
    assert!(decompress_loss_ranges(&huge, 8192).is_err());

    // Round-trip KeepAlive, Full Ack, AckAck, DropReq, Shutdown, IPv6 Handshake.
    let samples = vec![
        ControlPacket {
            timestamp: 10,
            dest_sockid: 7,
            control_type: ControlType::KeepAlive,
        },
        ControlPacket {
            timestamp: 20,
            dest_sockid: 7,
            control_type: ControlType::Ack(AckControlInfo::Full {
                ack_number: 5,
                ack_seq: SeqNumber::new_truncate(12345),
                stats: Some(AckStats {
                    rtt_us: 15_000,
                    rtt_var_us: 3_000,
                    available_buffer_pkts: 4096,
                    pkt_recv_rate: Some(1000),
                    link_capacity: Some(10_000),
                    byte_recv_rate: Some(1_316_000),
                }),
            }),
        },
        ControlPacket {
            timestamp: 30,
            dest_sockid: 7,
            control_type: ControlType::AckAck(5),
        },
        ControlPacket {
            timestamp: 40,
            dest_sockid: 7,
            control_type: ControlType::DropReq {
                msg_id: 99,
                first_seq: SeqNumber::new_truncate(200),
                last_seq: SeqNumber::new_truncate(205),
            },
        },
        ControlPacket {
            timestamp: 50,
            dest_sockid: 7,
            control_type: ControlType::Shutdown,
        },
        ControlPacket {
            timestamp: 60,
            dest_sockid: 8,
            control_type: ControlType::Handshake(Box::new(HandshakeControlInfo {
                init_seq_num: SeqNumber::new_truncate(77),
                max_packet_size: 1500,
                max_flow_window: 8192,
                shake_type: ShakeType::Induction,
                socket_id: 99,
                syn_cookie: 123456,
                peer_addr: IpAddr::V6(Ipv6Addr::LOCALHOST),
                info: HandshakeVsInfo::V5(HsV5Info {
                    crypto_size: Some(KeySize::Aes256),
                    ..HsV5Info::default()
                }),
            })),
        },
    ];

    for pkt in samples {
        let raw = pkt.to_bytes();
        assert_eq!(SrtPacket::peek_dest_sockid(&raw).unwrap(), pkt.dest_sockid);
        let decoded = SrtPacket::parse(&raw).unwrap();
        assert_eq!(decoded, SrtPacket::Control(pkt));
    }
}

// ============================================================================
// 3. Multi-Ecosystem StreamID Parsing & Path-Traversal Security Tests
// ============================================================================

#[test]
fn streamid_three_syntaxes_and_token_bridging() {
    // Syntax A: Standard `#!::` ACL
    let s1 = StreamIdInfo::parse("#!::r=live/stream01,m=publish").unwrap();
    assert_eq!(s1.mode, SrtStreamMode::Publish);
    assert_eq!(s1.key.to_string(), "live/stream01");
    assert_eq!(s1.raw_query, None);

    // `#!::` with `s=<token>` auto-bridged into `raw_query` + `u=<username>`
    let s2 = StreamIdInfo::parse("#!::h=media.local,r=/live/cam1?foo=bar,m=request,u=obs,s=tok999")
        .unwrap();
    assert_eq!(s2.mode, SrtStreamMode::Play);
    assert_eq!(s2.key.to_string(), "live/cam1");
    assert_eq!(s2.username.as_deref(), Some("obs"));
    assert_eq!(s2.raw_query.as_deref(), Some("foo=bar&token=tok999"));

    // Standard ACL round-trip
    let acl = s2.to_standard_acl_string();
    let reparsed = StreamIdInfo::parse(&acl).unwrap();
    assert_eq!(reparsed, s2);

    // Syntax B: Colon-prefix shorthand (FFmpeg / OBS / MediaMTX)
    let b1 = StreamIdInfo::parse("publish:live/obs_feed?token=sec1").unwrap();
    assert_eq!(b1.mode, SrtStreamMode::Publish);
    assert_eq!(b1.key.to_string(), "live/obs_feed");
    assert_eq!(b1.raw_query.as_deref(), Some("token=sec1"));

    for play_sid in ["play:live/s1", "read:/live/s1", "request:live/s1"] {
        let info = StreamIdInfo::parse(play_sid).unwrap();
        assert_eq!(info.mode, SrtStreamMode::Play);
        assert_eq!(info.key.to_string(), "live/s1");
    }

    // Syntax C: Path / URL query shorthand
    let c1 = StreamIdInfo::parse("srt://127.0.0.1:9000/live/room8?mode=publish&token=xyz").unwrap();
    assert_eq!(c1.mode, SrtStreamMode::Publish);
    assert_eq!(c1.key.to_string(), "live/room8");
    assert_eq!(c1.raw_query.as_deref(), Some("mode=publish&token=xyz"));

    let c2 = StreamIdInfo::parse("/live/room8?token=pull_tok").unwrap();
    assert_eq!(c2.mode, SrtStreamMode::Play);
    assert_eq!(c2.key.to_string(), "live/room8");
    assert_eq!(c2.raw_query.as_deref(), Some("token=pull_tok"));
}

#[test]
fn streamid_rejects_file_mode_bad_mode_and_path_traversal() {
    // File mode must be rejected with 2415 NotSupMedia.
    for file_sid in [
        "#!::r=live/test,t=file",
        "file:live/test",
        "live/test?t=file",
    ] {
        let err = StreamIdInfo::parse(file_sid).unwrap_err();
        assert!(
            matches!(
                err,
                SrtError::StreamIdRejected {
                    reason: RejectReason::Server(ServerRejectReason::NotSupMedia),
                    ..
                }
            ),
            "expected NotSupMedia for {file_sid:?}, got {err:?}"
        );
    }

    // Unsupported mode must be rejected with 2405 BadMode.
    for bad_mode in [
        "#!::r=live/test,m=bidirectional",
        "record:live/test",
        "live/test?mode=unknown",
    ] {
        let err = StreamIdInfo::parse(bad_mode).unwrap_err();
        assert!(
            matches!(
                err,
                SrtError::StreamIdRejected {
                    reason: RejectReason::Server(ServerRejectReason::BadMode),
                    ..
                }
            ),
            "expected BadMode for {bad_mode:?}, got {err:?}"
        );
    }

    // Illegal / path-traversal StreamKeys must be rejected with 2400 BadRequest.
    for bad_path in [
        "",
        "   ",
        "#!::m=publish",
        "only_one_segment",
        "live/extra/segment",
        "../secret",
        "live/..",
        "live/.",
        "live/%2e%2e",
        r"live\escape",
        "#!::r=../etc/passwd,m=publish",
        "publish:live/../hack",
    ] {
        let err = StreamIdInfo::parse(bad_path).unwrap_err();
        assert!(
            matches!(
                err,
                SrtError::StreamIdRejected {
                    reason: RejectReason::Server(ServerRejectReason::BadRequest),
                    ..
                }
            ),
            "expected BadRequest for {bad_path:?}, got {err:?}"
        );
    }
}

// ============================================================================
// 4. Crypto Golden Vectors (RFC 6070 PBKDF2, RFC 3394 KeyWrap, Salt & CTR IV)
// ============================================================================

#[test]
fn pbkdf2_and_rfc3394_official_test_vectors() {
    // RFC 6070 PBKDF2-HMAC-SHA1 vector: P="password", S="salt", c=2, dkLen=20
    let mut dk = [0u8; 20];
    pbkdf2_hmac_sha1(b"password", b"salt", 2, &mut dk);
    assert_eq!(
        dk,
        decode_hex("ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957")[..]
    );

    // RFC 3394 Section 4.1: 128-bit KEK wrapping 128-bit key data
    let kek128 = decode_hex("000102030405060708090A0B0C0D0E0F");
    let key128 = decode_hex("00112233445566778899AABBCCDDEEFF");
    let wrapped128 = aes_key_wrap(&kek128, &key128).unwrap();
    assert_eq!(
        wrapped128,
        decode_hex("1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5")
    );
    assert_eq!(aes_key_unwrap(&kek128, &wrapped128).unwrap(), key128);

    // RFC 3394 Section 4.2: 192-bit KEK wrapping 128-bit key data
    let kek192 = decode_hex("000102030405060708090A0B0C0D0E0F1011121314151617");
    let wrapped192 = aes_key_wrap(&kek192, &key128).unwrap();
    assert_eq!(
        wrapped192,
        decode_hex("96778B25AE6CA435F92B5B97C050AED2468AB8A17AD84E5D")
    );
    assert_eq!(aes_key_unwrap(&kek192, &wrapped192).unwrap(), key128);

    // RFC 3394 Section 4.6: 256-bit KEK wrapping 256-bit key data
    let kek256 = decode_hex("000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F");
    let key256 = decode_hex("00112233445566778899AABBCCDDEEFF000102030405060708090A0B0C0D0E0F");
    let wrapped256 = aes_key_wrap(&kek256, &key256).unwrap();
    assert_eq!(
        wrapped256,
        decode_hex(
            "28C9F404C4B810F4CBCCB35CFB87F8263F5786E2D80ED326CBC7F0E71A99F43BFB988B9B7A02DD21"
        )
    );
    assert_eq!(aes_key_unwrap(&kek256, &wrapped256).unwrap(), key256);

    // Tampered ciphertext must fail integrity check (RFC3394_DEFAULT_IV = 0xA6..A6) with BadSecret.
    assert_eq!(RFC3394_DEFAULT_IV, [0xA6; 8]);
    let mut corrupted = wrapped256;
    corrupted[0] ^= 0x01;
    assert!(matches!(
        aes_key_unwrap(&kek256, &corrupted),
        Err(SrtError::BadSecret)
    ));
}

#[test]
fn haicrypt_salt_lsb64_and_ctr_iv_layout() {
    let salt: [u8; 16] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, // MSB 64 bits
        0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, // LSB 64 bits
    ];
    let iv = build_ctr_iv(&salt, SeqNumber::new_truncate(0x0102_0304));
    assert_eq!(&iv[0..10], &salt[0..10]);
    assert_eq!(
        &iv[10..14],
        &[0x22 ^ 0x01, 0x23 ^ 0x02, 0x24 ^ 0x03, 0x25 ^ 0x04]
    );
    assert_eq!(&iv[14..16], &[0x00, 0x00]);

    // Verify Pitfall #2: KEK derivation uses ONLY salt[8..16], ignoring salt[0..8].
    let (_, mut km) = SrtCryptoContext::new_initiator("ten-char-secret", KeySize::Aes128).unwrap();
    for b in &mut km.salt[0..8] {
        *b ^= 0xFF;
    }
    SrtCryptoContext::from_km_req("ten-char-secret", Some(KeySize::Aes128), &km)
        .expect("mutating salt[0..8] must not invalidate PBKDF2 KEK unwrap");

    // Mutating salt[8..16] MUST invalidate KEK unwrap with BadSecret.
    km.salt[15] ^= 0x01;
    assert!(matches!(
        SrtCryptoContext::from_km_req("ten-char-secret", Some(KeySize::Aes128), &km),
        Err(SrtError::BadSecret)
    ));
}

// ============================================================================
// 5. In-Memory Wire-Level Caller <-> Listener Handshake & Encryption Suite
// ============================================================================

fn round_trip_control_wire(pkt: &ControlPacket) -> ControlPacket {
    let bytes = pkt.to_bytes();
    match SrtPacket::parse(&bytes).expect("valid wire control packet") {
        SrtPacket::Control(c) => c,
        SrtPacket::Data(_) => panic!("expected control packet"),
    }
}

fn execute_full_handshake(
    listener: &HandshakeListener,
    caller: &mut HandshakeCaller,
    caller_addr: SocketAddr,
    listener_addr: SocketAddr,
    time_bucket: u64,
    server_session_sockid: u32,
) -> Result<(NegotiatedSession, NegotiatedSession), SrtError> {
    // 1. Caller -> Listener: Induction Request
    let ind_req_wire = round_trip_control_wire(&caller.build_induction_req(1_000));
    let ControlType::Handshake(ind_req_hs) = &ind_req_wire.control_type else {
        unreachable!()
    };

    // 2. Listener -> Caller: Induction Response (stateless HMAC SYN Cookie)
    let ListenerHandshakeStep::SendPacket(ind_rsp) =
        listener.handle_handshake(ind_req_hs, caller_addr, 1_500, time_bucket)?
    else {
        panic!("expected SendPacket for Induction");
    };
    let ind_rsp_wire = round_trip_control_wire(&ind_rsp);

    // 3. Caller -> Listener: Conclusion Request (HSREQ + SID + optional KMREQ)
    let conc_req = caller.handle_induction_rsp(&ind_rsp_wire, 2_000)?;
    let conc_req_wire = round_trip_control_wire(&conc_req);
    let ControlType::Handshake(conc_req_hs) = &conc_req_wire.control_type else {
        unreachable!()
    };

    // 4. Listener -> Caller: Conclusion Verification & Response (or Rejection)
    match listener.handle_handshake(conc_req_hs, caller_addr, 2_500, time_bucket)? {
        ListenerHandshakeStep::ConclusionVerified(verified) => {
            let (conc_rsp, listener_session) = verified.accept(server_session_sockid, 2_500);
            let conc_rsp_wire = round_trip_control_wire(&conc_rsp);
            let caller_session = caller.handle_conclusion_rsp(&conc_rsp_wire, listener_addr)?;
            Ok((caller_session, listener_session))
        }
        ListenerHandshakeStep::SendPacket(rej_pkt) => {
            let rej_wire = round_trip_control_wire(&rej_pkt);
            let err = caller
                .handle_conclusion_rsp(&rej_wire, listener_addr)
                .unwrap_err();
            Err(err)
        }
    }
}

#[test]
fn memory_handshake_cleartext_caller_listener_round_trip() {
    let cfg = SrtConfig {
        enabled: true,
        latency_ms: 120,
        passphrase: None,
        ..SrtConfig::default()
    };
    let listener = HandshakeListener::new(&cfg, 1).unwrap();
    let caller_addr: SocketAddr = "192.168.1.50:54321".parse().unwrap();
    let listener_addr: SocketAddr = "192.168.1.10:9000".parse().unwrap();

    let mut caller = HandshakeCaller::new(
        0x1001,
        caller_addr.ip(),
        200, // higher peer latency to verify max(120, 200) = 200 negotiation
        Some("#!::r=live/av_stream,m=publish".to_string()),
        None,
    )
    .unwrap()
    .with_init_seq_num(SeqNumber::new_truncate(7777));

    let (caller_sess, listener_sess) = execute_full_handshake(
        &listener,
        &mut caller,
        caller_addr,
        listener_addr,
        50,
        0x2002,
    )
    .expect("cleartext handshake should succeed");

    assert_eq!(caller_sess.local_socket_id, 0x1001);
    assert_eq!(caller_sess.peer_socket_id, 0x2002);
    assert_eq!(listener_sess.local_socket_id, 0x2002);
    assert_eq!(listener_sess.peer_socket_id, 0x1001);
    assert_eq!(caller_sess.recv_latency_ms, 200);
    assert_eq!(listener_sess.recv_latency_ms, 200);
    assert_eq!(caller_sess.max_ts_payload_size, DEFAULT_MAX_TS_PAYLOAD_SIZE);
    assert_eq!(caller_sess.init_send_seq, listener_sess.init_recv_seq);
    assert!(caller_sess.crypto.is_none());
    assert!(listener_sess.crypto.is_none());
    assert_eq!(
        listener_sess.stream_id.as_ref().unwrap().mode,
        SrtStreamMode::Publish
    );
    assert_eq!(
        listener_sess.stream_id.as_ref().unwrap().key.to_string(),
        "live/av_stream"
    );
}

#[test]
fn memory_handshake_aes128_and_aes256_with_encrypted_data_plane() {
    for key_size in [KeySize::Aes128, KeySize::Aes256] {
        let secret = "super-secret-srt-passphrase-2026";
        let cfg = SrtConfig {
            enabled: true,
            latency_ms: 120,
            passphrase: Some(secret.to_string()),
            pbkeylen: None, // Listener dynamically adapts to Caller's AES-128 or AES-256
            ..SrtConfig::default()
        };
        let listener = HandshakeListener::new(&cfg, 1).unwrap();
        let caller_addr: SocketAddr = "127.0.0.1:41000".parse().unwrap();
        let listener_addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();

        let mut caller = HandshakeCaller::new(
            0x3001,
            caller_addr.ip(),
            120,
            Some("publish:live/secure_hd?token=t123".to_string()),
            Some((secret.to_string(), key_size)),
        )
        .unwrap();

        let (caller_sess, listener_sess) = execute_full_handshake(
            &listener,
            &mut caller,
            caller_addr,
            listener_addr,
            100,
            0x4002,
        )
        .unwrap_or_else(|e| panic!("{key_size:?} handshake failed: {e}"));

        assert_eq!(
            listener_sess.crypto.as_ref().unwrap().rx.key_size(),
            key_size
        );

        // Verify Caller -> Listener encrypted MPEG-TS data packet:
        // 16B header remains cleartext, payload is encrypted on the wire and losslessly decrypted.
        let mut ts_payload = vec![0u8; 1316];
        for (i, chunk) in ts_payload.as_chunks_mut::<188>().0.iter_mut().enumerate() {
            chunk[0] = 0x47;
            chunk[1] = i as u8;
        }
        let original_payload = Bytes::from(ts_payload);

        let mut pkt = DataPacket {
            seq_number: caller_sess.init_send_seq,
            message_loc: PacketLocation::ONLY,
            in_order: false,
            encryption: DataEncryption::None,
            retransmitted: false,
            message_number: MsgNumber::INITIAL,
            timestamp: 12_345,
            dest_sockid: caller_sess.peer_socket_id,
            payload: original_payload.clone(),
        };
        caller_sess.seal_data_packet(&mut pkt).unwrap();
        assert_eq!(pkt.encryption, DataEncryption::Even);
        assert_ne!(pkt.payload, original_payload);

        let wire = pkt.to_bytes();
        // Verify 16B header dest_sockid is still in cleartext on wire!
        assert_eq!(SrtPacket::peek_dest_sockid(&wire).unwrap(), 0x4002);

        let mut rx_pkt = DataPacket::parse(&wire).unwrap();
        listener_sess.open_data_packet(&mut rx_pkt).unwrap();
        assert_eq!(rx_pkt.encryption, DataEncryption::None);
        assert_eq!(rx_pkt.payload, original_payload);

        // Unencrypted packet injected into an encrypted session must be rejected!
        let mut spoofed_plain = rx_pkt.clone();
        spoofed_plain.encryption = DataEncryption::None;
        assert!(matches!(
            listener_sess.open_data_packet(&mut spoofed_plain),
            Err(SrtError::UnexpectedUnencryptedPacket)
        ));
    }
}

#[test]
fn memory_handshake_rejects_badsecret_and_unsecure_and_forged_cookie() {
    let cfg = SrtConfig {
        enabled: true,
        latency_ms: 120,
        passphrase: Some("listener-correct-passphrase".to_string()),
        ..SrtConfig::default()
    };
    let listener = HandshakeListener::new(&cfg, 1)
        .unwrap()
        .with_cookie_jar(SynCookieJar::with_secret([7; 32]));
    let caller_addr: SocketAddr = "10.0.0.2:50000".parse().unwrap();
    let listener_addr: SocketAddr = "10.0.0.1:9000".parse().unwrap();

    // 1. Wrong passphrase -> CoreRejectReason::BadSecret (1010)
    let mut wrong_secret_caller = HandshakeCaller::new(
        0x5001,
        caller_addr.ip(),
        120,
        Some("publish:live/s1".to_string()),
        Some(("caller-wrong-passphrase".to_string(), KeySize::Aes256)),
    )
    .unwrap();

    let err = execute_full_handshake(
        &listener,
        &mut wrong_secret_caller,
        caller_addr,
        listener_addr,
        10,
        0x6001,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            SrtError::HandshakeRejected(RejectReason::Core(CoreRejectReason::BadSecret))
        ),
        "expected BadSecret rejection, got {err:?}"
    );

    // 2. Cleartext caller against encrypted listener -> CoreRejectReason::Unsecure (1011)
    let mut unencrypted_caller = HandshakeCaller::new(
        0x5002,
        caller_addr.ip(),
        120,
        Some("publish:live/s1".to_string()),
        None,
    )
    .unwrap();

    let err = execute_full_handshake(
        &listener,
        &mut unencrypted_caller,
        caller_addr,
        listener_addr,
        10,
        0x6002,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        SrtError::HandshakeRejected(RejectReason::Core(CoreRejectReason::Unsecure))
    ));

    // 3. SYN Cookie rollover (bucket N -> N+1 accepted, N+2 or spoofed IP rejected)
    let jar = SynCookieJar::with_secret([9; 32]);
    let c = jar.generate(caller_addr, 100);
    assert!(jar.verify(caller_addr, 100, c));
    assert!(jar.verify(caller_addr, 101, c));
    assert!(!jar.verify(caller_addr, 102, c));
    let spoofed_addr: SocketAddr = "10.0.0.99:50000".parse().unwrap();
    assert!(!jar.verify(spoofed_addr, 100, c));
}

// ============================================================================
// 6. Window 3: Sans-IO Live ARQ (NAK Recovery, RTT, TLPKTDROP, DropReq)
// ============================================================================

#[test]
fn sans_io_live_arq_nak_recovery_rtt_tlpktdrop_and_dropreq() {
    use std::time::{Duration, Instant};
    use xsrt::transport::{LiveReceiver, LiveSender};

    let t0 = Instant::now();
    let wrap_isn = SeqNumber::new_truncate(SeqNumber::MASK - 3);
    let peer_addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();

    let tx_session = NegotiatedSession {
        local_socket_id: 100,
        peer_socket_id: 200,
        peer_addr,
        init_send_seq: wrap_isn,
        init_recv_seq: wrap_isn,
        max_packet_size: 1500,
        max_flow_window: 256,
        max_ts_payload_size: 1316,
        recv_latency_ms: 80,
        send_latency_ms: 80,
        peer_flags: SrtShakeFlags::LIVE_DEFAULT,
        raw_stream_id: None,
        stream_id: None,
        crypto: None,
    };
    let mut rx_session = tx_session.clone();
    rx_session.local_socket_id = 200;
    rx_session.peer_socket_id = 100;

    let mut sender = LiveSender::new(&tx_session);
    let mut receiver = LiveReceiver::new(t0, &rx_session);

    let mut tx_data = Vec::new();
    let mut tx_ctrl = Vec::new();
    let mut rx_ctrl = Vec::new();
    let mut delivered = Vec::new();

    // Send 8 packets across the 31-bit wrap boundary (`MASK-3 ..= 3`).
    let mut original_payloads = Vec::new();
    for i in 0..8u32 {
        let now = t0 + Duration::from_millis(u64::from(i) * 5);
        let ts_us = i * 5_000;
        let payload = Bytes::from(vec![i as u8; 188]);
        original_payloads.push(payload.clone());
        sender
            .send_payload(now, ts_us, payload, &tx_session, &mut tx_data, &mut tx_ctrl)
            .unwrap();
    }
    assert_eq!(tx_data.len(), 8);

    // Deliver packets 0, 1, DROP 2, 3, 4 (spanning 0x7FFF_FFFF -> 0!), deliver 5, 6, 7.
    for (idx, wire) in tx_data.drain(..).enumerate() {
        if matches!(idx, 2..=4) {
            continue;
        }
        let arr_time = t0 + Duration::from_millis((idx as u64) * 5 + 2);
        let pkt = DataPacket::parse(&wire).unwrap();
        receiver.on_data_packet(
            arr_time,
            idx as u32 * 5_000,
            pkt,
            &mut rx_ctrl,
            &mut delivered,
        );
    }

    // Receiver must immediately emit a compressed NAK covering the 3-packet gap!
    let nak_ranges = rx_ctrl
        .drain(..)
        .find_map(|c| match c.control_type {
            ControlType::Nak(r) => Some(r),
            _ => None,
        })
        .expect("immediate NAK on sequence gap");

    // Simulate first retransmission of packet #4 getting lost again; packets #2 and #3 arrive!
    let mut rexmit_wires = Vec::new();
    sender.on_nak(30_000, &nak_ranges, &mut rexmit_wires, &mut tx_ctrl);
    assert_eq!(rexmit_wires.len(), 3);
    for (k, wire) in rexmit_wires.drain(..).enumerate() {
        if k == 2 {
            continue; // drop packet #4 again to exercise periodic NAK!
        }
        let pkt = DataPacket::parse(&wire).unwrap();
        assert!(pkt.retransmitted);
        receiver.on_data_packet(
            t0 + Duration::from_millis(32),
            32_000,
            pkt,
            &mut rx_ctrl,
            &mut delivered,
        );
    }

    // Before first ACKACK sample, initial RTT = 100ms -> nak_interval = max(20ms, 100ms/2) = 50ms.
    // Gap was detected at `t0 + 27ms`, so at `t0 + 78ms` (`51ms >= 50ms`) both Full ACK and periodic NAK fire!
    let t_periodic = t0 + Duration::from_millis(78);
    receiver.poll_timers(t_periodic, 78_000, &mut rx_ctrl, &mut delivered);

    let mut got_periodic_nak = false;
    let mut got_full_ack = false;
    for ctrl in rx_ctrl.drain(..) {
        match ctrl.control_type {
            ControlType::Nak(ranges) => {
                got_periodic_nak = true;
                sender.on_nak(80_000, &ranges, &mut rexmit_wires, &mut tx_ctrl);
            }
            ControlType::Ack(ack_info) => {
                got_full_ack = true;
                let ack2 = sender
                    .on_ack(80_000, &ack_info)
                    .expect("Full ACK yields ACKACK");
                if let ControlType::AckAck(ack_no) = ack2.control_type {
                    receiver.on_ack_ack(t_periodic + Duration::from_millis(4), ack_no);
                }
            }
            _ => {}
        }
    }
    assert!(got_periodic_nak, "expected periodic NAK for missing #4");
    assert!(got_full_ack, "expected Full ACK");
    assert!(
        receiver.rtt_us() < 20_000,
        "RTT should update from 4ms ACKACK sample, got {}",
        receiver.rtt_us()
    );

    // Feed second retransmission of packet #4 -> gap completely healed!
    assert_eq!(rexmit_wires.len(), 1);
    let pkt4 = DataPacket::parse(&rexmit_wires.pop().unwrap()).unwrap();
    receiver.on_data_packet(
        t0 + Duration::from_millis(82),
        82_000,
        pkt4,
        &mut rx_ctrl,
        &mut delivered,
    );

    // Advance past TSBPD latency (`80ms + 40ms`) -> all 8 packets delivered in exact sequence!
    receiver.poll_timers(
        t0 + Duration::from_millis(130),
        130_000,
        &mut rx_ctrl,
        &mut delivered,
    );
    assert_eq!(delivered.len(), 8);
    assert_eq!(receiver.dropped_packets(), 0);
    assert!(receiver.recovered_packets() >= 3);
    for (i, (_, payload)) in delivered.drain(..).enumerate() {
        assert_eq!(payload, original_payloads[i]);
    }

    // Verify TLPKTDROP: send #8 (permanently lost) and #9; after TSBPD deadline, #8 is skipped and #9 delivered!
    let t_p8 = t0 + Duration::from_millis(140);
    sender
        .send_payload(
            t_p8,
            140_000,
            Bytes::from_static(&[0xAA; 188]),
            &tx_session,
            &mut tx_data,
            &mut tx_ctrl,
        )
        .unwrap();
    let _lost_wire_8 = tx_data.remove(0);

    let t_p9 = t0 + Duration::from_millis(150);
    sender
        .send_payload(
            t_p9,
            150_000,
            Bytes::from_static(&[0xBB; 188]),
            &tx_session,
            &mut tx_data,
            &mut tx_ctrl,
        )
        .unwrap();
    let pkt9 = DataPacket::parse(&tx_data.remove(0)).unwrap();
    receiver.on_data_packet(t_p9, 150_000, pkt9, &mut rx_ctrl, &mut delivered);
    assert!(delivered.is_empty());

    // Advance past #9's TSBPD delivery time (`150ms + 80ms = 230ms`): TLPKTDROP skips #8 and delivers #9!
    let t_after_drop = t0 + Duration::from_millis(245);
    receiver.poll_timers(t_after_drop, 245_000, &mut rx_ctrl, &mut delivered);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].1.as_ref(), &[0xBB; 188]);
    assert_eq!(receiver.dropped_packets(), 1);

    // Verify Sender DropReq when head packet remains unacked past `latency_ms * 1.25` (100ms):
    tx_ctrl.clear();
    sender.poll_timers(t0 + Duration::from_millis(300), 300_000, &mut tx_ctrl);
    assert!(
        tx_ctrl
            .iter()
            .any(|c| matches!(c.control_type, ControlType::DropReq { .. })),
        "expected sender DropReq on unacknowledged head timeout"
    );
}

// ============================================================================
// 7. Window 3: UDP Lossy Proxy, AES-256 H.265 E2E, Auth, Kick & HTTP-FLV Gate
// ============================================================================

fn build_h264_aac_ts_sample(frame_count: usize) -> Bytes {
    use xiu_codec::aac::{aac_lc_audio_specific_config, adts_frame};
    use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME};
    use xmpegts::ts::TsMuxer;

    let sps: &[u8] = &[
        0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
        0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
    ];
    let pps: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
    let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();

    let mut muxer = TsMuxer::new();
    let v_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_H264, BytesMut::new())
        .unwrap();
    let a_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
        .unwrap();

    for i in 0..frame_count {
        let is_idr = i % 10 == 0;
        let pts_90k = 90_000 + (i as i64) * 3_600;
        let mut v_buf = BytesMut::new();
        if is_idr {
            v_buf.extend_from_slice(&[0, 0, 0, 1]);
            v_buf.extend_from_slice(sps);
            v_buf.extend_from_slice(&[0, 0, 0, 1]);
            v_buf.extend_from_slice(pps);
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, (i & 0xFF) as u8]);
            v_buf.extend_from_slice(&[0x42; 600]);
        } else {
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, (i & 0xFF) as u8]);
            v_buf.extend_from_slice(&[0x24; 240]);
        }
        muxer
            .write(
                v_pid,
                pts_90k,
                pts_90k,
                if is_idr { MPEG_FLAG_IDR_FRAME } else { 0 },
                v_buf,
            )
            .unwrap();

        let aac_raw = [0x21, 0x10, 0x04, 0x60, (i & 0xFF) as u8, 0x1C];
        let adts = adts_frame(&asc, &aac_raw).unwrap();
        muxer.write(a_pid, pts_90k, pts_90k, 0, adts).unwrap();
    }

    muxer.get_data().freeze()
}

#[tokio::test]
async fn interleaved_tracks_keep_their_own_timestamps() {
    use std::sync::Arc;
    use xiu_codec::aac::{aac_lc_audio_specific_config, adts_frame};
    use xiu_core::hub::Hub;
    use xiu_core::media::{FramePayload, StreamKey};
    use xiu_core::ring::{LagPolicy, ReadBatch, DEFAULT_RING_CAPACITY};
    use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME};
    use xmpegts::ts::TsMuxer;
    use xsrt::session::publish::SrtPublisher;

    const START_90K: i64 = 90_000;
    const FRAME_90K: i64 = 3_600; // 40ms
    const AUDIO_LAG_90K: i64 = 9_000; // 100ms

    let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();
    let mut muxer = TsMuxer::new();
    let v_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_H264, BytesMut::new())
        .unwrap();
    let a_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
        .unwrap();

    // Every audio packet is muxed after a video packet with a DTS 100ms ahead of it.
    for i in 0..20_i64 {
        let v_dts = START_90K + i * FRAME_90K;
        let flags = if i == 0 { MPEG_FLAG_IDR_FRAME } else { 0 };
        let nalu_header = if i == 0 { 0x65 } else { 0x41 };
        muxer
            .write(
                v_pid,
                v_dts,
                v_dts,
                flags,
                BytesMut::from(&[0, 0, 0, 1, nalu_header, 0x88, 0x80][..]),
            )
            .unwrap();
        let a_dts = v_dts - AUDIO_LAG_90K;
        if a_dts >= START_90K {
            let adts = adts_frame(&asc, &[0x21, 0x10, 0x04, 0x60]).unwrap();
            muxer.write(a_pid, a_dts, a_dts, 0, adts).unwrap();
        }
    }

    let hub = Hub::new();
    let key = StreamKey::new("live", "interleaved").unwrap();
    let guard = hub
        .publish(key, "srt", DEFAULT_RING_CAPACITY, None)
        .await
        .unwrap();
    let stream = Arc::clone(&guard.stream);
    let mut reader = stream
        .ring
        .subscribe(LagPolicy::LiveSmooth { initial_gops: 1 });

    let mut publisher = SrtPublisher::new(guard);
    publisher.on_ts_chunk(&muxer.get_data());
    publisher.flush();
    drop(publisher);

    let (mut video, mut audio) = (Vec::new(), Vec::new());
    loop {
        match reader.next_batch(32).await {
            ReadBatch::Frames { items, .. } => {
                for frame in items {
                    match frame.payload {
                        FramePayload::Video { .. } => video.push((frame.dts_us, frame.pts_us)),
                        FramePayload::Audio { .. } => audio.push((frame.dts_us, frame.pts_us)),
                        _ => {}
                    }
                }
            }
            ReadBatch::TracksUpdated(_) => {}
            ReadBatch::Closed => break,
        }
    }

    let expected_video: Vec<_> = (0..20).map(|i| (i * 40_000, i * 40_000)).collect();
    let expected_audio: Vec<_> = (0..17)
        .map(|i| i * 40_000 + 20_000)
        .map(|t| (t, t))
        .collect();
    assert_eq!(video, expected_video);
    assert_eq!(audio, expected_audio);
}

/// Spawns a bidirectional UDP proxy between Caller and `server_addr` that deterministically drops
/// ~25% of initial DataPackets (`retransmitted == false`) in both directions, forcing live NAK ARQ recovery!
async fn spawn_lossy_udp_proxy(
    server_addr: SocketAddr,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) -> SocketAddr {
    use tokio::net::UdpSocket;

    let proxy_sock = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let proxy_addr = proxy_sock.local_addr().unwrap();
    let upstream_sock = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());

    let p1 = std::sync::Arc::clone(&proxy_sock);
    let u1 = std::sync::Arc::clone(&upstream_sock);
    let client_holder = std::sync::Arc::new(std::sync::Mutex::new(None::<SocketAddr>));
    let ch1 = std::sync::Arc::clone(&client_holder);

    tokio::spawn(async move {
        let mut buf1 = vec![0u8; 2048];
        let mut buf2 = vec![0u8; 2048];
        let mut c2s_data_idx = 0usize;
        let mut s2c_data_idx = 0usize;

        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                res = p1.recv_from(&mut buf1) => {
                    let Ok((n, client_addr)) = res else { break };
                    *ch1.lock().unwrap() = Some(client_addr);
                    // Drop every 4th non-retransmitted DataPacket (MSB=0 and R-bit=0)
                    if n >= 16 && (buf1[0] & 0x80) == 0 && (buf1[4] & 0x04) == 0 {
                        c2s_data_idx += 1;
                        if c2s_data_idx.is_multiple_of(4) {
                            continue;
                        }
                    }
                    let _ = u1.send_to(&buf1[..n], server_addr).await;
                }
                res = u1.recv_from(&mut buf2) => {
                    let Ok((n, _)) = res else { break };
                    let target = *ch1.lock().unwrap();
                    if let Some(client_addr) = target {
                        if n >= 16 && (buf2[0] & 0x80) == 0 && (buf2[4] & 0x04) == 0 {
                            s2c_data_idx += 1;
                            if s2c_data_idx.is_multiple_of(4) {
                                continue;
                            }
                        }
                        let _ = p1.send_to(&buf2[..n], client_addr).await;
                    }
                }
            }
        }
    });

    proxy_addr
}

#[tokio::test]
async fn udp_lossy_proxy_srt_push_and_play_nak_recovery() {
    use std::time::Duration;
    use tokio::net::UdpSocket;
    use tokio::sync::watch;
    use xiu_core::hub::Hub;
    use xiu_core::media::StreamKey;
    use xmpegts::demux::TsDemuxer;
    use xsrt::conn::SrtConnection;
    use xsrt::srt::SrtServer;

    let hub = Hub::new();
    let cfg = SrtConfig {
        enabled: true,
        latency_ms: 100,
        ..SrtConfig::default()
    };
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_sock.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let hub_srv = std::sync::Arc::clone(&hub);
    let srv_cfg = cfg.clone();
    tokio::spawn(async move {
        let _ = SrtServer::serve_socket(server_sock, srv_cfg, hub_srv, None, shutdown_rx).await;
    });

    let (proxy_stop_tx, proxy_stop_rx) = watch::channel(false);
    let pub_proxy_addr = spawn_lossy_udp_proxy(server_addr, proxy_stop_rx.clone()).await;
    let play_proxy_addr = spawn_lossy_udp_proxy(server_addr, proxy_stop_rx).await;

    // 1. Connect Publisher through 25%-packet-loss UDP proxy
    let pub_conn = SrtConnection::connect(
        pub_proxy_addr,
        100,
        Some("#!::r=live/lossy,m=publish".to_string()),
        None,
    )
    .await
    .expect("lossy publisher connect");

    // Push first keyframe + frames so Hub has GOP cached, then attach lossy Player
    let ts_stream = build_h264_aac_ts_sample(20);
    let mid = ((ts_stream.len() / 2) / 188) * 188;
    for chunk in ts_stream[..mid].chunks(1316) {
        pub_conn
            .send_data(pub_conn.elapsed_us(), Bytes::copy_from_slice(chunk))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Wait briefly for TSBPD delivery of initial GOP into Hub
    let key = StreamKey::new("live", "lossy").unwrap();
    tokio::time::sleep(Duration::from_millis(140)).await;

    // 2. Connect Player through a separate 25%-packet-loss UDP proxy!
    let mut play_conn = SrtConnection::connect(
        play_proxy_addr,
        100,
        Some("play:live/lossy".to_string()),
        None,
    )
    .await
    .expect("lossy player connect");

    // Push second half of frames under active 25% packet loss on BOTH publish and play links
    for chunk in ts_stream[mid..].chunks(1316) {
        pub_conn
            .send_data(pub_conn.elapsed_us(), Bytes::copy_from_slice(chunk))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(180)).await;
    pub_conn.close().await;

    // Drain all MPEG-TS packets recovered by Player
    let mut demuxer = TsDemuxer::new();
    let mut es_packets = Vec::new();
    while let Ok(Some((_, chunk))) =
        tokio::time::timeout(Duration::from_millis(500), play_conn.recv_data()).await
    {
        demuxer.push(&chunk, &mut es_packets).unwrap();
    }
    demuxer.flush(&mut es_packets);

    // Every single one of the 20 video + 20 audio frames must be recovered via NAK retransmission!
    assert_eq!(
        es_packets.len(),
        40,
        "expected all 40 ES frames (20 video + 20 audio) recovered across lossy publish & play links, got {}",
        es_packets.len()
    );
    let _ = key;
    let _ = proxy_stop_tx.send(true);
    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn e2e_encrypted_aes256_h265_and_multi_adts_srt_roundtrip() {
    use std::time::Duration;
    use tokio::net::UdpSocket;
    use tokio::sync::watch;
    use xiu_codec::aac::{aac_lc_audio_specific_config, adts_frame};
    use xiu_core::hub::Hub;
    use xiu_core::media::StreamKey;
    use xmpegts::define::{epsi_stream_type, MPEG_FLAG_IDR_FRAME};
    use xmpegts::demux::TsDemuxer;
    use xmpegts::ts::TsMuxer;
    use xsrt::conn::SrtConnection;
    use xsrt::srt::SrtServer;

    let secret = "window3-aes256-super-secret";
    let hub = Hub::new();
    let cfg = SrtConfig {
        enabled: true,
        latency_ms: 60,
        passphrase: Some(secret.to_string()),
        pbkeylen: Some(KeySize::Aes256),
        ..SrtConfig::default()
    };
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let hub_srv = std::sync::Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = SrtServer::serve_socket(sock, cfg, hub_srv, None, shutdown_rx).await;
    });

    // 1. Wrong passphrase must be rejected over real UDP with BadSecret (1010)
    let bad_err = SrtConnection::connect(
        addr,
        60,
        Some("publish:live/hevc_enc".to_string()),
        Some(("wrong-passphrase-1234".to_string(), KeySize::Aes256)),
    )
    .await
    .err()
    .expect("expected BadSecret error");
    assert!(matches!(
        bad_err,
        SrtError::HandshakeRejected(RejectReason::Core(CoreRejectReason::BadSecret))
    ));

    // 2. Valid AES-256 Publisher pushing 1080p H.265 + multi-frame ADTS PES
    let pub_conn = SrtConnection::connect(
        addr,
        60,
        Some("#!::r=live/hevc_enc,m=publish".to_string()),
        Some((secret.to_string(), KeySize::Aes256)),
    )
    .await
    .expect("AES-256 publisher connect");

    let vps: &[u8] = &[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
    let sps_1080p: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x10, 0xE5, 0x96, 0x56, 0x69, 0x24,
    ];
    let pps: &[u8] = &[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89];
    let asc = aac_lc_audio_specific_config(48_000, 2).unwrap();

    let mut muxer = TsMuxer::new();
    let v_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_H265, BytesMut::new())
        .unwrap();
    let a_pid = muxer
        .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
        .unwrap();

    for i in 0..8usize {
        let pts_90k = 90_000 + (i as i64) * 3_600;
        let mut v_buf = BytesMut::new();
        let is_idr = i == 0;
        if is_idr {
            for param in [vps, sps_1080p, pps] {
                v_buf.extend_from_slice(&[0, 0, 0, 1]);
                v_buf.extend_from_slice(param);
            }
            // IDR_W_RADL (nalu_type = 19 -> byte0 = 19 << 1 = 0x26)
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01]);
            v_buf.extend_from_slice(&[0x55; 400]);
        } else {
            // TRAIL_R (nalu_type = 1 -> byte0 = 0x02)
            v_buf.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, i as u8]);
            v_buf.extend_from_slice(&[0x33; 180]);
        }
        muxer
            .write(
                v_pid,
                pts_90k,
                pts_90k,
                if is_idr { MPEG_FLAG_IDR_FRAME } else { 0 },
                v_buf,
            )
            .unwrap();

        // Concatenate TWO ADTS frames inside a single audio PES packet!
        let mut multi_adts = BytesMut::new();
        multi_adts.extend_from_slice(&adts_frame(&asc, &[0x11, 0x22, i as u8]).unwrap());
        multi_adts.extend_from_slice(&adts_frame(&asc, &[0x33, 0x44, i as u8]).unwrap());
        muxer.write(a_pid, pts_90k, pts_90k, 0, multi_adts).unwrap();
    }

    let ts_data = muxer.get_data().freeze();
    for chunk in ts_data.chunks(1316) {
        pub_conn
            .send_data(pub_conn.elapsed_us(), Bytes::copy_from_slice(chunk))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Verify Hub snapshot captured exact H.265 1920x1080 dimensions & 24 frames (8 video + 16 split AAC)!
    let key = StreamKey::new("live", "hevc_enc").unwrap();
    let snap = hub.snapshot_stream(&key).expect("active H.265 stream");
    let v_snap = snap.video.expect("video track");
    assert_eq!(v_snap.codec, "h265");
    assert_eq!((v_snap.width, v_snap.height), (1920, 1080));
    let a_snap = snap.audio.expect("audio track");
    assert_eq!(a_snap.codec, "aac");
    assert_eq!((a_snap.sample_rate, a_snap.channels), (48_000, 2));
    assert_eq!(snap.in_frames, 24);

    // 3. Connect AES-256 Player and verify GOP fast-start delivers all H.265 + AAC frames!
    let mut play_conn = SrtConnection::connect(
        addr,
        60,
        Some("srt://127.0.0.1:9000/live/hevc_enc".to_string()),
        Some((secret.to_string(), KeySize::Aes256)),
    )
    .await
    .expect("AES-256 player connect");

    pub_conn.close().await;

    let mut demux = TsDemuxer::new();
    let mut out_es = Vec::new();
    while let Ok(Some((_, chunk))) =
        tokio::time::timeout(Duration::from_millis(400), play_conn.recv_data()).await
    {
        assert_eq!(chunk.len() % 188, 0);
        assert!(chunk.len() <= 1316);
        demux.push(&chunk, &mut out_es).unwrap();
    }
    demux.flush(&mut out_es);

    let hevc_count = out_es
        .iter()
        .filter(|p| p.stream_type == epsi_stream_type::PSI_STREAM_H265)
        .count();
    let aac_count = out_es
        .iter()
        .filter(|p| p.stream_type == epsi_stream_type::PSI_STREAM_AAC)
        .count();
    assert_eq!(hevc_count, 8);
    assert_eq!(aac_count, 16);

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn srt_server_auth_idempotent_conclusion_and_api_kick() {
    use commonlib::auth::{Auth, AuthAlgorithm, AuthType};
    use std::time::Duration;
    use tokio::net::UdpSocket;
    use tokio::sync::watch;
    use xiu_core::hub::Hub;
    use xiu_core::media::StreamKey;
    use xsrt::conn::SrtConnection;
    use xsrt::srt::SrtServer;

    let hub = Hub::new();
    let auth = Auth::new(
        "k".to_string(),
        "pull_tok_123".to_string(),
        Some("push_tok_456".to_string()),
        AuthAlgorithm::Simple,
        AuthType::Both,
    );
    let cfg = SrtConfig {
        enabled: true,
        latency_ms: 50,
        ..SrtConfig::default()
    };
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = sock.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let hub_srv = std::sync::Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = SrtServer::serve_socket(sock, cfg, hub_srv, Some(auth), shutdown_rx).await;
    });

    // 1. Missing/wrong push token -> 2401 Unauthorized
    let unauth = SrtConnection::connect(
        server_addr,
        50,
        Some("#!::r=live/sec,m=publish,s=wrong".to_string()),
        None,
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(
        unauth,
        SrtError::HandshakeRejected(RejectReason::Server(ServerRejectReason::Unauthorized))
    ));

    // 2. Play on non-existent stream with valid pull token -> 2404 NotFound
    let not_found = SrtConnection::connect(
        server_addr,
        50,
        Some("play:live/sec?token=pull_tok_123".to_string()),
        None,
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(
        not_found,
        SrtError::HandshakeRejected(RejectReason::Server(ServerRejectReason::NotFound))
    ));

    // 3. Manual raw Caller handshake replaying identical Conclusion packet 3 times -> idempotent!
    let raw_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local_ip = raw_sock.local_addr().unwrap().ip();
    let mut raw_caller = HandshakeCaller::new(
        0x7788,
        local_ip,
        50,
        Some("#!::r=live/sec,m=publish,s=push_tok_456".to_string()),
        None,
    )
    .unwrap();
    let mut rx_buf = [0u8; 1500];

    let ind_req = raw_caller.build_induction_req(100);
    raw_sock
        .send_to(&ind_req.to_bytes(), server_addr)
        .await
        .unwrap();
    let (n, _) = raw_sock.recv_from(&mut rx_buf).await.unwrap();
    let SrtPacket::Control(ind_rsp) =
        SrtPacket::parse(&Bytes::copy_from_slice(&rx_buf[..n])).unwrap()
    else {
        panic!("expected control");
    };
    let conc_req = raw_caller.handle_induction_rsp(&ind_rsp, 200).unwrap();
    let conc_bytes = conc_req.to_bytes();

    // Send the same Conclusion 3 times! All 3 must return identical Conclusion responses (not Conflict!)
    let mut server_sockids = Vec::new();
    for _ in 0..3 {
        raw_sock.send_to(&conc_bytes, server_addr).await.unwrap();
        let (m, _) = raw_sock.recv_from(&mut rx_buf).await.unwrap();
        let SrtPacket::Control(c_rsp) =
            SrtPacket::parse(&Bytes::copy_from_slice(&rx_buf[..m])).unwrap()
        else {
            panic!("expected control");
        };
        let ControlType::Handshake(hs_rsp) = c_rsp.control_type else {
            panic!("expected Handshake response");
        };
        assert_eq!(hs_rsp.shake_type, ShakeType::Conclusion);
        server_sockids.push(hs_rsp.socket_id);
    }
    assert_eq!(server_sockids[0], server_sockids[1]);
    assert_eq!(server_sockids[1], server_sockids[2]);
    assert_eq!(hub.stats().active_streams, 1);

    // 4. Concurrent DIFFERENT socket attempting to publish same stream -> 2409 Conflict
    let conflict = SrtConnection::connect(
        server_addr,
        50,
        Some("publish:live/sec?token=push_tok_456".to_string()),
        None,
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(
        conflict,
        SrtError::HandshakeRejected(RejectReason::Server(ServerRejectReason::Conflict))
    ));

    // 5. Kick stream via Hub (`DELETE /api/v1/streams/live/sec` path) -> server emits SRT Shutdown!
    let key = StreamKey::new("live", "sec").unwrap();
    assert!(hub.kick(&key));
    let (k_len, _) =
        tokio::time::timeout(Duration::from_millis(500), raw_sock.recv_from(&mut rx_buf))
            .await
            .expect("receive Shutdown on kick")
            .unwrap();
    let SrtPacket::Control(kick_ctrl) =
        SrtPacket::parse(&Bytes::copy_from_slice(&rx_buf[..k_len])).unwrap()
    else {
        panic!("expected Shutdown control packet");
    };
    assert_eq!(kick_ctrl.control_type, ControlType::Shutdown);

    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn prototype_slice_gate_srt_push_to_hub_to_srt_play_and_http_flv() {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio::sync::watch;
    use xiu_core::hub::Hub;
    use xsrt::srt::SrtServer;

    let hub = Hub::new();

    // 1. Bind SRT Server
    let srt_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let srt_addr = srt_sock.local_addr().unwrap();
    let (srt_stop_tx, srt_stop_rx) = watch::channel(false);
    let hub_srt = std::sync::Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = SrtServer::serve_socket(
            srt_sock,
            SrtConfig {
                enabled: true,
                latency_ms: 60,
                ..SrtConfig::default()
            },
            hub_srt,
            None,
            srt_stop_rx,
        )
        .await;
    });

    // 2. Bind HTTP-FLV Server sharing the exact same `Hub`
    let flv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let flv_addr = flv_listener.local_addr().unwrap();
    let (flv_stop_tx, flv_stop_rx) = watch::channel(false);
    let hub_flv = std::sync::Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = httpflv::server::serve_listener(flv_listener, hub_flv, None, flv_stop_rx).await;
    });

    // Build `srt_probe` example binary if not yet built, then invoke it as real OS processes!
    // Wait: inside `cargo test`, let's drive BOTH in-process `SrtConnection` AND verify HTTP-FLV + SRT Play!
    let pub_conn = xsrt::conn::SrtConnection::connect(
        srt_addr,
        60,
        Some("#!::r=live/gate,m=publish".to_string()),
        None,
    )
    .await
    .expect("SRT Push connect");

    let ts_sample = build_h264_aac_ts_sample(25);
    // Push initial ~6 frames (within first GOP starting at i=0 IDR) before viewers join
    // so `initial_gops = 1` replays from i=0 IDR and delivers all 25 video + 25 audio frames!
    let first_burst = ((ts_sample.len() / 5) / 188) * 188;

    for chunk in ts_sample[..first_burst].chunks(1316) {
        pub_conn
            .send_data(pub_conn.elapsed_us(), Bytes::copy_from_slice(chunk))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 3. Connect SRT Play subscriber AND HTTP-FLV subscriber concurrently!
    let mut srt_player_conn =
        xsrt::conn::SrtConnection::connect(srt_addr, 60, Some("play:live/gate".to_string()), None)
            .await
            .expect("SRT Play connect");

    let mut flv_tcp = TcpStream::connect(flv_addr).await.unwrap();
    flv_tcp
        .write_all(b"GET /live/gate.flv HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    // Push remaining live frames while both SRT Play and HTTP-FLV are subscribed!
    for chunk in ts_sample[first_burst..].chunks(1316) {
        pub_conn
            .send_data(pub_conn.elapsed_us(), Bytes::copy_from_slice(chunk))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Connect a late-joining SRT Play viewer after IDR i=20 has been cached:
    // `initial_gops = 1` must lock onto the latest GOP (i=20..24 -> 5 video + 5 audio = 10 ES frames) immediately!
    let mut late_player_conn = xsrt::conn::SrtConnection::connect(
        srt_addr,
        60,
        Some("#!::r=live/gate,m=request".to_string()),
        None,
    )
    .await
    .expect("late SRT Play connect");
    tokio::time::sleep(Duration::from_millis(80)).await;

    pub_conn.close().await;

    // 4. Verify primary SRT Play output: valid MPEG-TS containing all 25 H.264 + 25 AAC frames!
    let mut ts_demux = xmpegts::demux::TsDemuxer::new();
    let mut es_items = Vec::new();
    while let Ok(Some((_, chunk))) =
        tokio::time::timeout(Duration::from_millis(400), srt_player_conn.recv_data()).await
    {
        ts_demux.push(&chunk, &mut es_items).unwrap();
    }
    ts_demux.flush(&mut es_items);
    assert_eq!(es_items.len(), 50, "SRT Play must receive all 50 ES frames");

    // Verify late-joining SRT Play instant GOP lock (i=20..24 = 10 ES frames, starting with RAI keyframe)
    let mut late_demux = xmpegts::demux::TsDemuxer::new();
    let mut late_es = Vec::new();
    while let Ok(Some((_, chunk))) =
        tokio::time::timeout(Duration::from_millis(400), late_player_conn.recv_data()).await
    {
        late_demux.push(&chunk, &mut late_es).unwrap();
    }
    late_demux.flush(&mut late_es);
    assert_eq!(
        late_es.len(),
        10,
        "late SRT Play must start at latest GOP (10 ES frames)"
    );
    assert!(late_es.iter().any(|p| p.is_random_access));

    // 5. Verify HTTP-FLV output: HTTP 200 + FLV\x01\x05 header + AVC & AAC sequence headers + media tags!
    let mut raw_http = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), flv_tcp.read_to_end(&mut raw_http))
        .await
        .expect("HTTP-FLV EOF after SRT publisher close")
        .unwrap();

    let hdr_end = raw_http
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response headers")
        + 4;
    assert!(raw_http[..hdr_end].starts_with(b"HTTP/1.1 200 OK"));

    // Decode HTTP chunked body
    let mut flv_bytes = Vec::new();
    let mut pos = hdr_end;
    while pos < raw_http.len() {
        let Some(crlf) = raw_http[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let len_hex = std::str::from_utf8(&raw_http[pos..pos + crlf]).unwrap();
        let chunk_len = usize::from_str_radix(len_hex.trim(), 16).unwrap();
        pos += crlf + 2;
        if chunk_len == 0 {
            break;
        }
        flv_bytes.extend_from_slice(&raw_http[pos..pos + chunk_len]);
        pos += chunk_len + 2;
    }

    assert_eq!(&flv_bytes[..9], b"FLV\x01\x05\x00\x00\x00\x09");
    // Walk FLV tags to verify AVC seq header (0x17 0x00), AAC seq header (0xAF 0x00), H.264 IDR (0x17 0x01), AAC raw (0xAF 0x01)
    let mut tag_off = 13usize;
    let mut saw_avc_seq = false;
    let mut saw_aac_seq = false;
    let mut video_media_tags = 0usize;
    let mut audio_media_tags = 0usize;

    while tag_off + 11 <= flv_bytes.len() {
        let tag_type = flv_bytes[tag_off];
        let data_size = ((flv_bytes[tag_off + 1] as usize) << 16)
            | ((flv_bytes[tag_off + 2] as usize) << 8)
            | (flv_bytes[tag_off + 3] as usize);
        let body_start = tag_off + 11;
        if body_start + data_size + 4 > flv_bytes.len() {
            break;
        }
        let body = &flv_bytes[body_start..body_start + data_size];
        if tag_type == 9 && body.len() >= 2 {
            if body[0] == 0x17 && body[1] == 0x00 {
                saw_avc_seq = true;
            } else if body[1] == 0x01 {
                video_media_tags += 1;
            }
        } else if tag_type == 8 && body.len() >= 2 {
            if body[0] == 0xAF && body[1] == 0x00 {
                saw_aac_seq = true;
            } else if body[0] == 0xAF && body[1] == 0x01 {
                audio_media_tags += 1;
            }
        }
        tag_off = body_start + data_size + 4;
    }

    assert!(saw_avc_seq, "missing FLV AVC sequence header");
    assert!(saw_aac_seq, "missing FLV AAC sequence header");
    assert_eq!(video_media_tags, 25);
    assert_eq!(audio_media_tags, 25);

    let _ = Stdio::null();
    let _ = flv_stop_tx.send(true);
    let _ = srt_stop_tx.send(true);
}

#[tokio::test]
async fn srt_probe_cli_multi_process_and_opus_bridge_e2e() {
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio::sync::watch;
    use xiu_core::hub::Hub;
    use xsrt::srt::SrtServer;

    let hub = Hub::new();

    // 1. Start live SrtServer + HttpFlvServer sharing `hub`
    let srt_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let srt_addr = srt_sock.local_addr().unwrap();
    let (srt_stop_tx, srt_stop_rx) = watch::channel(false);
    let hub_srt = std::sync::Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = SrtServer::serve_socket(
            srt_sock,
            SrtConfig {
                enabled: true,
                latency_ms: 80,
                passphrase: Some("cli-probe-secret-123".to_string()),
                ..SrtConfig::default()
            },
            hub_srt,
            None,
            srt_stop_rx,
        )
        .await;
    });

    let flv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let flv_addr = flv_listener.local_addr().unwrap();
    let (flv_stop_tx, flv_stop_rx) = watch::channel(false);
    let hub_flv = std::sync::Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = httpflv::server::serve_listener(flv_listener, hub_flv, None, flv_stop_rx).await;
    });

    // Locate `srt_probe` binary in workspace target directory
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let probe_bin = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target/debug/examples/srt_probe");
    assert!(
        probe_bin.exists(),
        "srt_probe binary must be built before running CLI E2E test: {}",
        probe_bin.display()
    );

    // 2. Spawn `srt_probe --mode publish` as an independent OS process!
    let srt_addr_str = srt_addr.to_string();
    let probe_pub_bin = probe_bin.clone();
    let pub_addr_arg = srt_addr_str.clone();
    let pub_handle = tokio::task::spawn_blocking(move || {
        Command::new(probe_pub_bin)
            .args([
                "--mode",
                "publish",
                "--addr",
                &pub_addr_arg,
                "--streamid",
                "#!::r=live/probe_e2e,m=publish",
                "--passphrase",
                "cli-probe-secret-123",
                "--latency-ms",
                "80",
                "--frames",
                "35",
                "--pace-ms",
                "12",
            ])
            .output()
            .expect("spawn srt_probe publish")
    });

    // Wait until stream appears in `Hub`
    let target_key = xiu_core::media::StreamKey::new("live", "probe_e2e").unwrap();
    for _ in 0..50 {
        if hub.get(&target_key).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        hub.get(&target_key).is_some(),
        "srt_probe publish stream must register in Hub"
    );

    // 3. Concurrently spawn `srt_probe --mode play` child process AND HTTP-FLV client!
    let probe_play_bin = probe_bin.clone();
    let play_addr_arg = srt_addr_str.clone();
    let play_handle = tokio::task::spawn_blocking(move || {
        Command::new(probe_play_bin)
            .args([
                "--mode",
                "play",
                "--addr",
                &play_addr_arg,
                "--streamid",
                "play:live/probe_e2e",
                "--passphrase",
                "cli-probe-secret-123",
                "--latency-ms",
                "80",
                "--min-es-frames",
                "20",
                "--duration-ms",
                "3000",
            ])
            .output()
            .expect("spawn srt_probe play")
    });

    let mut flv_stream = TcpStream::connect(flv_addr).await.unwrap();
    flv_stream
        .write_all(b"GET /live/probe_e2e.flv HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    let play_out = play_handle.await.unwrap();
    assert!(
        play_out.status.success(),
        "srt_probe play failed: {}",
        String::from_utf8_lossy(&play_out.stderr)
    );
    let pub_out = pub_handle.await.unwrap();
    assert!(
        pub_out.status.success(),
        "srt_probe publish failed: {}",
        String::from_utf8_lossy(&pub_out.stderr)
    );

    let mut flv_resp = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        flv_stream.read_to_end(&mut flv_resp),
    )
    .await
    .expect("HTTP-FLV finish")
    .unwrap();
    assert!(flv_resp.starts_with(b"HTTP/1.1 200 OK"));
    assert!(
        flv_resp.windows(4).any(|w| w == b"FLV\x01"),
        "HTTP-FLV stream must contain FLV header"
    );

    let _ = flv_stop_tx.send(true);
    let _ = srt_stop_tx.send(true);
}
