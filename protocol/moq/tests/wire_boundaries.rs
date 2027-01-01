use bytes::{Bytes, BytesMut};
use xmoq::{
    config::MoqServerConfig,
    error::{MoqError, MoqtRequestErrorCode as Request, MoqtSessionCode as Session},
    varint::{Decoder, Encoder},
    wire::{kvp::*, request::*, setup::*, subgroup::*, *},
};

fn encode(f: impl FnOnce(&mut Encoder<'_>) -> Result<(), MoqError>) -> Bytes {
    let mut b = BytesMut::new();
    let mut w = Encoder::new(&mut b);
    assert!(w.is_empty());
    f(&mut w).unwrap();
    b.freeze()
}
fn kvps(v: &[KvpEntry]) -> Bytes {
    encode(|w| encode_parity_kvps(v, w))
}
fn block(raw: &[u8]) -> Bytes {
    encode(|w| w.write_varint_bytes(raw))
}

#[test]
fn server_defaults_and_paired_pem() {
    let mut cfg: MoqServerConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(cfg, MoqServerConfig::default());
    assert_eq!(cfg.socket_addr().unwrap().to_string(), "0.0.0.0:4443");
    cfg.tls_key = Some("  ".into());
    assert!(cfg.load_tls_identity().is_ok());
    cfg.tls_cert = Some("missing.pem".into());
    assert!(cfg.validate().is_err());
    assert!(cfg.load_tls_identity().is_err());
    cfg.tls_key = Some("missing.key".into());
    cfg.validate().unwrap();
    assert!(cfg.load_tls_identity().is_err());
}

#[test]
fn code_spaces_preserve_registered_values_only() {
    for id in 0..=0x40 {
        let session = Session::from_u32(id);
        assert_eq!(
            session.map(|c| c.as_u32()),
            matches!(id,0..=8|0x10..=0x19).then_some(id)
        );
        let req = Request::from_u64(id.into());
        assert_eq!(
            req.map(|c| c.as_u64()),
            matches!(id,0..=6|9|0x10..=0x12|0x19|0x20|0x33|0x36).then_some(id.into())
        );
    }
    assert_eq!(
        MoqError::UnexpectedEof.session_code(),
        Session::ProtocolViolation
    );
    assert_eq!(
        MoqError::Loc("bad media").session_code(),
        Session::InternalError
    );
    assert!(PeerRole::Server.matches_parity(3));
    assert!(!PeerRole::Server.matches_parity(4));
}

#[test]
fn alias_rules_and_redaction() {
    let tok = AuthToken::out_of_band("secret");
    assert!(!format!("{tok:?}").contains("secret"));
    for raw in [&[][..], &[1], &[1, 2], &[2], &[2, 1, 0], &[3], &[4]] {
        assert_eq!(
            AuthToken::decode_bytes(raw, false)
                .unwrap_err()
                .session_code(),
            Session::KeyValueFormattingError
        );
    }
    assert_eq!(
        AuthToken::decode_bytes(&[1, 5, 0, 65], true)
            .unwrap()
            .as_str(),
        Some("A")
    );
    assert_eq!(
        AuthToken::decode_bytes(&[1, 5, 0, 65], false)
            .unwrap_err()
            .session_code(),
        Session::AuthTokenCacheOverflow
    );
    for alias in [0, 2] {
        for (setup, expected) in [
            (true, Session::ProtocolViolation),
            (false, Session::UnknownAuthTokenAlias),
        ] {
            assert_eq!(
                AuthToken::decode_bytes(&[alias, 5], setup)
                    .unwrap_err()
                    .session_code(),
                expected
            );
        }
    }
    for (other, expected) in [
        (tok.clone(), Request::MalformedAuthToken),
        (AuthToken::out_of_band("other"), Request::NotSupported),
    ] {
        assert!(
            matches!(collapse_request_tokens(vec![tok.clone(),other]),Err(MoqError::Request{code,..}) if code==expected)
        );
    }
}

#[test]
fn setup_and_goaway_are_typed_bounded_frames() {
    let setup = Setup {
        options: SetupOptions {
            path: Some("/live".into()),
            authority: Some("localhost".into()),
            authorization_token: Some(AuthToken::out_of_band("hello")),
            max_auth_token_cache_size: Some(16),
            extra: vec![KvpEntry::int(100, 3)],
            ..Default::default()
        },
    };
    let mut frames = BytesMut::new();
    ControlMessage::Setup(setup.clone())
        .encode(&mut frames)
        .unwrap();
    let split = frames.len();
    let mut go = GoAway {
        new_session_uri: "a".repeat(MAX_GOAWAY_URI_LEN),
        timeout_ms: 1,
    };
    go.encode(&mut frames).unwrap();
    assert_eq!(Setup::decode_frame(&frames).unwrap(), (setup, split));
    assert!(GoAway::decode_frame(&frames).is_err());
    assert_eq!(
        GoAway::decode_frame(&frames[split..]).unwrap(),
        (go.clone(), frames.len() - split)
    );
    assert!(Setup::decode_frame(&frames[split..]).is_err());
    assert!(RequestMessage::decode_frame(&frames).is_err());
    assert!(ControlMessage::decode_frame(&[3, 0, 0]).is_err());
    go.new_session_uri.push('b');
    let previous = frames.clone();
    assert!(go.encode(&mut frames).is_err());
    assert!(GoAway::decode_body(&block(go.new_session_uri.as_bytes())).is_err());
    assert!(GoAway::decode_body(&[0, 0, 1]).is_err());
    assert!(write_message_frame(&mut frames, MSG_SETUP, |w| w
        .write_varint_bytes(&vec![1; 65536]))
    .is_err());
    assert_eq!(previous, frames);
    for id in [
        SETUP_OPT_PATH,
        SETUP_OPT_AUTHORITY,
        SETUP_OPT_IMPLEMENTATION,
    ] {
        assert!(Setup::decode_body(&kvps(&[KvpEntry::bytes(id, vec![255])])).is_err());
    }
}

#[test]
fn reject_invalid_key_parity_counts_and_lengths() {
    let mut b = BytesMut::new();
    let mut w = Encoder::new(&mut b);
    for entries in [
        vec![KvpEntry::int(1, 0)],
        vec![KvpEntry::bytes(2, "a")],
        vec![KvpEntry::bytes(1, vec![0; 65536])],
        vec![KvpEntry::int(0, 0); 65],
    ] {
        assert!(encode_parity_kvps(&entries, &mut w).is_err());
    }
    assert!(
        encode_message_params(&mut vec![TypedMessageParam::Bool(1, true); 65], &mut w).is_err()
    );
    assert!(w.is_empty());
    assert!(decode_parity_kvps(&mut Decoder::new(&[0; 130])).is_err());
    let huge = encode(|w| {
        w.write_varint(1)?;
        w.write_varint(65536)?;
        Ok(())
    });
    assert!(decode_parity_kvps(&mut Decoder::new(&huge)).is_err());
    let mut r = Decoder::new(&[2]);
    assert_eq!(r.finish_exact(), Err(MoqError::TrailingBytes(1)));
    assert!(r.read_bool().is_err());
    r.finish_exact().unwrap();
    assert!(RequestOk::decode_body(&[0x40, 65]).is_err());
}

#[test]
fn properties_are_singletons_and_preserve_unknown_extensions() {
    let mut track = TrackProperties::default();
    assert!(track.is_empty());
    track.dynamic_groups = Some(false);
    track.extra.push(KvpEntry::bytes(101, "extra"));
    let b = encode(|w| track.encode(w));
    // A false DYNAMIC_GROUPS property is omitted on the wire.
    track.dynamic_groups = None;
    let explicit = kvps(&[KvpEntry::int(TRACK_PROP_DYNAMIC_GROUPS, 0)]);
    assert_eq!(
        TrackProperties::decode(&mut Decoder::new(&explicit))
            .unwrap()
            .dynamic_groups,
        Some(false)
    );
    assert_eq!(
        TrackProperties::decode(&mut Decoder::new(&b)).unwrap(),
        track
    );
    for id in [
        TRACK_PROP_MAX_CACHE_DURATION,
        TRACK_PROP_DEFAULT_PUBLISHER_PRIORITY,
        TRACK_PROP_DEFAULT_PUBLISHER_GROUP_ORDER,
        TRACK_PROP_DYNAMIC_GROUPS,
        TRACK_PROP_TIMESCALE,
    ] {
        let data = kvps(&vec![KvpEntry::int(id, 1); 2]);
        assert!(TrackProperties::decode(&mut Decoder::new(&data)).is_err());
    }
    for (id, v) in [
        (TRACK_PROP_DEFAULT_PUBLISHER_PRIORITY, 256),
        (TRACK_PROP_DEFAULT_PUBLISHER_GROUP_ORDER, 0),
        (TRACK_PROP_DYNAMIC_GROUPS, 2),
    ] {
        assert!(
            TrackProperties::decode(&mut Decoder::new(&kvps(&[KvpEntry::int(id, v)]))).is_err()
        );
    }
    for id in [
        OBJ_PROP_PRIOR_GROUP_ID_GAP,
        OBJ_PROP_PRIOR_OBJECT_ID_GAP,
        OBJ_PROP_TIMESTAMP_TIE,
    ] {
        let data = block(&kvps(&vec![KvpEntry::int(id, 1); 2]));
        assert!(ObjectProperties::decode(&mut Decoder::new(&data)).is_err());
    }
    let mut obj = ObjectProperties {
        prior_object_id_gap: Some(4),
        extra: vec![KvpEntry::int(222, 3)],
        ..Default::default()
    };
    let b = encode(|w| obj.encode(w));
    assert_eq!(
        ObjectProperties::decode(&mut Decoder::new(&b)).unwrap(),
        obj
    );
    obj.extra.push(KvpEntry::bytes(101, vec![0; 65535]));
    assert!(obj.encode(&mut Encoder::new(&mut BytesMut::new())).is_err());
    let b = encode(|w| {
        w.write_varint(65537)?;
        Ok(())
    });
    assert!(ObjectProperties::decode(&mut Decoder::new(&b)).is_err());
}

#[test]
fn nested_fill_parameters_check_inner_boundaries() {
    // Key deltas give FILL_TIMEOUT, SUBSCRIBER_PRIORITY and SUBGROUP_FILTER.
    let b = block(&[3, 10, 1, 22, 3, 5, 0]);
    assert!(
        FillParameters::decode(&mut Decoder::new(&b))
            .unwrap()
            .has_range_filters
    );
    for raw in [
        &[0x40, 65][..],
        &[2, 33, 0, 0],
        &[2, 34, 1, 0],
        &[1, 34, 9],
        &[1, 33, 7],
        &[1, 9],
        &[0, 1],
    ] {
        assert!(
            FillParameters::decode(&mut Decoder::new(&block(raw))).is_err(),
            "{raw:?}"
        );
    }
    let b = encode(|w| LocationFilter::Unfiltered.encode_typed(w));
    assert_eq!(
        LocationFilter::decode_typed(&mut Decoder::new(&b)).unwrap(),
        LocationFilter::Unfiltered
    );
}

#[test]
fn bounded_namespace_and_full_name() {
    for suffix in [
        vec!["x".into(); 33],
        vec!["".into()],
        vec!["x".repeat(4097)],
    ] {
        assert!(Namespace { suffix }.encode(&mut BytesMut::new()).is_err());
    }
    for body in [&[33][..], &[1, 0]] {
        assert!(Namespace::decode_body(body).is_err());
    }
    let b = encode(|w| {
        w.write_u8(1);
        w.write_varint_str(&"x".repeat(4097))
    });
    assert!(Namespace::decode_body(&b).is_err());
    let req = Subscribe::new(0, vec!["x".into()], "y".repeat(4096));
    assert!(req.encode(&mut BytesMut::new()).is_err());
    let b = encode(|w| {
        w.write_slice(&[0, 1, 1, 120]);
        w.write_varint_str(&req.track_name)
    });
    assert!(Subscribe::decode_body(&b).is_err());
}

#[test]
fn parameter_validation_on_request_and_response_streams() {
    for (kind, prefix) in [
        (MSG_SUBSCRIBE, 3),
        (MSG_SUBSCRIBE_OK, 1),
        (MSG_REQUEST_UPDATE, 1),
        (MSG_PUBLISH_NAMESPACE, 2),
        (MSG_PUBLISH, 4),
        (MSG_PUBLISH_OK, 0),
        (MSG_SUBSCRIBE_NAMESPACE, 2),
        (MSG_REQUEST_OK, 0),
    ] {
        let mut b = BytesMut::new();
        write_message_frame(&mut b, kind, |w| {
            w.write_slice(&vec![0; prefix]);
            w.write_slice(&[1, 63]);
            Ok(())
        })
        .unwrap();
        assert!(
            matches!(RequestMessage::decode_frame(&b),Err(MoqError::Session{reason,..}) if reason.contains("unknown parameter")),
            "kind {kind}"
        );
    }
    let b = encode(|w| {
        w.write_slice(&[0, 0]);
        encode_message_params(&mut [TypedMessageParam::Varint(PARAM_HIDDEN, 2)], w)
    });
    assert!(SubscribeNamespace::decode_body(&b).is_err());
    assert!(RequestOk::decode_body(&[2, 8, 1, 0, 1]).is_err());
    assert!(
        Subscribe::decode_body(&[0, 0, 0, 1, 37, 0])
            .unwrap()
            .has_range_filters
    );
    assert!(RequestUpdate::decode_body(&[0, 1, 37, 0]).is_ok());
    assert!(Publish::decode_body(&[0, 0, 0, 0, 2, 2, 1, 4, 1]).is_ok());
}

#[test]
fn timeout_parameter_roundtrips() {
    let mut sub = Subscribe::new(0, vec!["live".into()], "video");
    sub.delivery_timeout_ms = Some(200);
    sub.rendezvous_timeout_ms = Some(100);
    sub.subgroup_delivery_timeout_ms = Some(50);
    let mut publish = Publish::new(2, vec!["live".into()], "video", 3);
    publish.expires_ms = Some(256);
    for msg in [
        RequestMessage::Subscribe(sub),
        RequestMessage::Publish(publish),
        RequestMessage::RequestOk(RequestOk {
            expires_ms: Some(5),
            ..Default::default()
        }),
    ] {
        let mut b = BytesMut::new();
        msg.encode(&mut b).unwrap();
        assert_eq!(RequestMessage::decode_frame(&b).unwrap(), (msg, b.len()));
    }
}

#[test]
fn subgroup_flags_and_object_status_constraints() {
    for raw in [0x0f, 0x16, 0x36] {
        assert!(GroupFlags::from_stream_type(raw).is_err());
    }
    let mut f = GroupFlags {
        has_subgroup_object: true,
        ..Default::default()
    };
    assert!(f.to_stream_type().is_err());
    f.has_subgroup = false;
    f.has_extensions = true;
    f.has_priority = false;
    f.first_object = false;
    assert_eq!(
        GroupFlags::from_stream_type(f.to_stream_type().unwrap()).unwrap(),
        f
    );
    let mut h = GroupHeader::live_gop(3, 5, 20);
    h.flags = f;
    h.subgroup_id = 1;
    let mut b = BytesMut::new();
    assert!(h.encode(&mut b).is_err());
    let mut marker = SubgroupObject::status_marker(0, ObjectStatus::EndOfTrack);
    let mut wr = SubgroupWriter::new(GroupFlags::default());
    marker.payload = Bytes::from_static(b"x");
    assert!(wr.encode_object(&marker, &mut b).is_err());
    marker.payload = Bytes::new();
    marker.properties.timestamp_tie = Some(1);
    assert!(wr.encode_object(&marker, &mut b).is_err());
    marker.status = ObjectStatus::Normal;
    assert!(wr.encode_object(&marker, &mut b).is_err());
    assert!(wr
        .encode_object(&SubgroupObject::normal(u64::MAX, "x"), &mut b)
        .is_err());
    assert!(b.is_empty());
    let mut rd = SubgroupReader::new(GroupFlags::default());
    assert_eq!(
        rd.decode_next(&Bytes::from_static(&[0, 1])),
        Err(MoqError::UnexpectedEof)
    );
    assert!(rd.decode_next(&Bytes::from_static(&[0, 0, 5])).is_err());
    assert_eq!(
        rd.decode_next(&Bytes::from_static(&[0, 0, 4]))
            .unwrap()
            .unwrap()
            .0
            .status,
        ObjectStatus::EndOfTrack
    );
    let mut rd = SubgroupReader::new(f);
    assert!(rd
        .decode_next(&Bytes::from_static(&[0, 2, 60, 1, 0, 4]))
        .is_err());
}
