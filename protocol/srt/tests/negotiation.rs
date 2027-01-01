use std::net::SocketAddr;
use xsrt::{
    config::SrtConfig,
    crypto::{KeySize, SrtCryptoContext},
    errors::SrtError,
    handshake::{HandshakeCaller, HandshakeListener, ListenerHandshakeStep, SynCookieJar},
    packet::*,
    streamid::{SrtStreamMode, StreamIdInfo},
};

#[test]
fn stream_id_aliases_and_canonical_acl() {
    for input in [
        "#!::",
        "#!::r=live/test,oops",
        "#!::=key,r=live/test",
        "srt://localhost",
        "live/test?type=file",
        "live/test?m=other",
    ] {
        assert!(StreamIdInfo::parse(input).is_err(), "{input}");
    }
    assert!(StreamIdInfo::parse(&"x".repeat(MAX_STREAM_ID_LEN + 1)).is_err());
    for alias in ["play", "read", "request"] {
        let info = StreamIdInfo::parse(&format!(
            "srt://localhost/live/test?&&type=stream&m={alias}"
        ))
        .unwrap();
        assert_eq!(info.mode, SrtStreamMode::Play);
    }
    let publisher =
        StreamIdInfo::parse("#!::r=live/test?token=ok,t=stream,m=publish,u=alice").unwrap();
    assert_eq!(
        publisher.to_string(),
        "#!::r=live/test?token=ok,m=publish,u=alice"
    );
    assert_eq!(
        StreamIdInfo::parse(&publisher.to_string()).unwrap(),
        publisher
    );
}

fn handshake(pkt: &mut ControlPacket) -> &mut HandshakeControlInfo {
    let ControlType::Handshake(hs) = &mut pkt.control_type else {
        panic!("expected handshake")
    };
    hs
}
fn v5(hs: &mut HandshakeControlInfo) -> &mut HsV5Info {
    let HandshakeVsInfo::V5(info) = &mut hs.info else {
        panic!("expected HSv5")
    };
    info
}
fn caller(peer: SocketAddr) -> HandshakeCaller {
    HandshakeCaller::new(12, peer.ip(), 120, Some("live/test".into()), None).unwrap()
}

#[test]
fn listener_rejections_identify_the_offending_extension() {
    let peer = "[::1]:5000".parse::<SocketAddr>().unwrap();
    let listener = HandshakeListener::new(&SrtConfig::default(), 0)
        .unwrap()
        .with_cookie_jar(SynCookieJar::default());
    assert_eq!(listener.listener_socket_id(), 1);
    let mut client = caller(peer);
    assert!(client.pending_conclusion_packet().is_none());
    let mut induction = client.build_induction_req(1);
    let req = handshake(&mut induction);
    let response = listener.handle_induction(req, peer, 2, 33).unwrap();
    req.info = HandshakeVsInfo::V4(SocketType::Stream);
    let mut rejected = listener.handle_induction(req, peer, 2, 33).unwrap();
    assert!(matches!(
        handshake(&mut rejected).shake_type,
        ShakeType::Rejection(_)
    ));
    assert!(matches!(
        client.handle_induction_rsp(&rejected, 3),
        Err(SrtError::HandshakeRejected(_))
    ));
    req.shake_type = ShakeType::Agreement;
    assert!(listener.handle_induction(req, peer, 2, 33).is_err());
    assert!(listener.handle_handshake(req, peer, 2, 33).is_err());
    let mut conclusion = client.handle_induction_rsp(&response, 3).unwrap();
    assert_eq!(client.pending_conclusion_packet(), Some(&conclusion));
    let valid = handshake(&mut conclusion);
    assert!(matches!(
        listener.verify_conclusion(valid, peer, 4, 90),
        Err(SrtError::InvalidCookie)
    ));
    let check = |change: fn(&mut HandshakeControlInfo), code| {
        let mut hs = valid.clone();
        change(&mut hs);
        let ListenerHandshakeStep::SendPacket(mut pkt) =
            listener.verify_conclusion(&hs, peer, 4, 33).unwrap()
        else {
            panic!("accepted invalid negotiation")
        };
        assert_eq!(
            handshake(&mut pkt).shake_type,
            ShakeType::Rejection(RejectReason::from_code(code))
        );
    };
    check(
        |hs| hs.info = HandshakeVsInfo::V4(SocketType::Datagram),
        2505,
    );
    check(|hs| v5(hs).ext_hs = None, 1004);
    check(
        |hs| {
            if let Some(SrtControlPacket::HandshakeRequest(ext)) = &mut v5(hs).ext_hs {
                ext.flags.insert(SrtShakeFlags::STREAM)
            }
        },
        1012,
    );
    check(|hs| v5(hs).congestion = Some("file".into()), 1013);
    check(|hs| v5(hs).sid = None, 2400);
    check(|hs| v5(hs).sid = Some("live/channel?mode=bad".into()), 2405);
    check(
        |hs| v5(hs).sid = Some("a".repeat(MAX_STREAM_ID_LEN + 1)),
        2400,
    );
    check(|hs| v5(hs).crypto_size = Some(KeySize::Aes128), 1011);
    let ListenerHandshakeStep::ConclusionVerified(verified) =
        listener.verify_conclusion(valid, peer, 4, 33).unwrap()
    else {
        panic!("valid request rejected")
    };
    let (mut accepted, _) = verified.accept(12, 4);
    assert!(caller(peer).handle_conclusion_rsp(&accepted, peer).is_err());
    assert!(client.handle_induction_rsp(&accepted, 3).is_err());
    assert!(client.handle_conclusion_rsp(&response, peer).is_err());
    let mut invalid = accepted.clone();
    v5(handshake(&mut invalid)).ext_hs = None;
    assert!(client.handle_conclusion_rsp(&invalid, peer).is_err());
    let mut invalid = accepted.clone();
    v5(handshake(&mut invalid)).ext_km = Some(SrtControlPacket::Reject);
    assert!(matches!(
        client.handle_conclusion_rsp(&invalid, peer),
        Err(SrtError::Unsecure)
    ));
    handshake(&mut accepted).info = HandshakeVsInfo::V4(SocketType::Datagram);
    assert!(matches!(
        client.handle_conclusion_rsp(&accepted, peer),
        Err(SrtError::UnsupportedUdtVersion(4))
    ));
    assert!(matches!(
        client.handle_induction_rsp(&induction, 4),
        Err(SrtError::UnexpectedHandshake(_))
    ));
    handshake(&mut induction).shake_type = ShakeType::Induction;
    assert!(matches!(
        client.handle_induction_rsp(&induction, 4),
        Err(SrtError::UnsupportedUdtVersion(4))
    ));
    induction.control_type = ControlType::KeepAlive;
    assert!(client.handle_induction_rsp(&induction, 4).is_err());
    assert!(client.handle_conclusion_rsp(&induction, peer).is_err());
    assert!(HandshakeCaller::new(0, peer.ip(), 120, None, None).is_err());
}

#[test]
fn refreshed_session_keys_interoperate_and_reject_wrong_slots() {
    let pass = "local-fixture-pass";
    let size = KeySize::from_bytes(24).unwrap();
    let (tx, km) = SrtCryptoContext::new_initiator(pass, size).unwrap();
    let (mut rx, echo) = SrtCryptoContext::from_km_req(pass, Some(size), &km).unwrap();
    assert_eq!(echo, km);
    assert_eq!(tx.salt(), rx.salt());
    assert_eq!(tx.active_tx_slot(), DataEncryption::Even);
    let seq = SeqNumber::new(33).unwrap();
    let (slot, body) = tx.encrypt_payload(seq, b"one frame").unwrap();
    assert_eq!(
        &rx.decrypt_payload(slot, seq, &body).unwrap()[..],
        b"one frame"
    );
    for wrong in [DataEncryption::None, DataEncryption::Odd] {
        assert!(rx.decrypt_payload(wrong, seq, &body).is_err());
    }
    assert!(SrtCryptoContext::from_km_req(pass, Some(KeySize::Aes128), &km).is_err());
    let mut invalid = km.clone();
    invalid.auth = 1;
    assert!(rx.apply_km_refresh(pass, &invalid).is_err());
    invalid = km.clone();
    invalid.key_flags = KmKeyFlags::empty();
    assert!(rx.apply_km_refresh(pass, &invalid).is_err());
    assert_eq!(rx.apply_km_refresh(pass, &km).unwrap(), km);
    let mut odd = km.clone();
    odd.key_flags = KmKeyFlags::ODD;
    assert_eq!(rx.apply_km_refresh(pass, &odd).unwrap(), odd);
    assert_eq!(
        &rx.decrypt_payload(DataEncryption::Odd, seq, &body).unwrap()[..],
        b"one frame"
    );
}
