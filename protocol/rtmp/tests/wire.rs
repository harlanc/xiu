use bytes::BytesMut;
use indexmap::IndexMap;
use rtmp::{
    chunk::{
        define::CHUNK_SIZE,
        packetizer::ChunkPacketizer,
        unpacketizer::{ChunkUnpacketizer, UnpackResult},
        ChunkHeader, ChunkInfo,
    },
    messages::{
        define::{msg_type_id as id, RtmpMessageData as Msg},
        parser::MessageParser,
    },
    netconnection::writer::{ConnectProperties, EnhancedCapabilities, NetConnection},
    protocol_control_messages::writer::ProtocolControlMessagesWriter,
    user_control_messages::writer::EventMessagesWriter,
};
use xflv::{amf0::define::Amf0ValueType::*, eflv::fourcc_info_mask::CAN_ENCODE};

fn parse_chunks(wire: &[u8]) -> Vec<ChunkInfo> {
    let mut decoder = ChunkUnpacketizer::new();
    decoder.update_max_chunk_size(CHUNK_SIZE as usize);
    decoder.extend_data(wire);
    let UnpackResult::Chunks(chunks) = decoder.read_chunks().unwrap() else {
        panic!("incomplete wire data")
    };
    chunks
}
fn parse(chunk: ChunkInfo) -> Msg {
    MessageParser::new(chunk).parse().unwrap().unwrap()
}

#[tokio::test]
async fn abort_acknowledgement_and_user_events_have_network_byte_order() {
    let mut wire = Vec::new();
    let mut ctrl = ProtocolControlMessagesWriter::new(&mut wire);
    ctrl.write_abort_message(300).await.unwrap();
    ctrl.write_acknowledgement(0xfedcba98).await.unwrap();
    let mut ev = EventMessagesWriter::new(&mut wire);
    ev.write_stream_is_record(27).await.unwrap();
    ev.write_set_buffer_length(27, 1024).await.unwrap();
    ev.write_stream_eof(27).await.unwrap();
    ev.write_stream_dry(27).await.unwrap();
    ev.write_ping_request(27).await.unwrap();
    ev.write_ping_response(27).await.unwrap();
    let mut chunks = parse_chunks(&wire).into_iter();
    assert!(matches!(
        parse(chunks.next().unwrap()),
        Msg::AbortMessage {
            chunk_stream_id: 300
        }
    ));
    assert!(matches!(
        parse(chunks.next().unwrap()),
        Msg::Acknowledgement {
            sequence_number: 0xfedcba98
        }
    ));
    assert!(matches!(
        parse(chunks.next().unwrap()),
        Msg::StreamIsRecorded { stream_id: 27 }
    ));
    assert!(matches!(
        parse(chunks.next().unwrap()),
        Msg::SetBufferLength {
            stream_id: 27,
            buffer_length: 1024
        }
    ));
    for kind in [1, 2, 6, 7] {
        let c = chunks.next().unwrap();
        assert_eq!(c.message_header.msg_type_id, id::USER_CONTROL_EVENT);
        assert_eq!(&c.payload[..], &[0, kind, 0, 0, 0, 27]);
    }
    assert!(chunks.next().is_none());
}

#[tokio::test]
async fn connection_responses_and_optional_properties_round_trip() {
    let mut wire = Vec::new();
    let mut nc = NetConnection::new(&mut wire);
    let mut props = ConnectProperties::new("media".into());
    props.announce_enhanced = true;
    nc.write_connect(&1., &props).await.unwrap();
    nc.write_connect(&2., &ConnectProperties::new_none())
        .await
        .unwrap();
    nc.write_connect_with_value(
        &3.,
        IndexMap::from([("app".into(), UTF8String("live".into()))]),
    )
    .await
    .unwrap();
    nc.write_connect_response(&4., "Xiu", &15., "Success", "status", "ok", &0.)
        .await
        .unwrap();
    nc.write_get_stream_length(&5., "movie").await.unwrap();
    nc.error(&6., "Unavailable", "error", "busy").await.unwrap();
    nc.write_reconnect_request(None, "").await.unwrap();
    let chunks = parse_chunks(&wire);
    assert_eq!(chunks.len(), 7);
    for (chunk, (name, tx)) in chunks.into_iter().zip([
        ("connect", 1.),
        ("connect", 2.),
        ("connect", 3.),
        ("_result", 4.),
        ("getStreamLength", 5.),
        ("_error", 6.),
        ("onStatus", 0.),
    ]) {
        let Msg::Amf0Command {
            command_name,
            transaction_id,
            command_object,
            others,
        } = parse(chunk)
        else {
            panic!("not a command")
        };
        assert_eq!(command_name, UTF8String(name.into()));
        assert_eq!(transaction_id, Number(tx));
        if name == "connect" {
            let Object(map) = command_object else {
                panic!("missing connect properties")
            };
            match tx as i32 {
                1 => {
                    assert_eq!(map["app"], UTF8String("media".into()));
                    assert_eq!(map["fpad"], Boolean(false));
                    assert!(EnhancedCapabilities::from_amf_map(&map).is_enhanced);
                }
                2 => assert!(map.is_empty()),
                _ => assert_eq!(map["app"], UTF8String("live".into())),
            }
        } else if name == "getStreamLength" {
            assert_eq!(others, [UTF8String("movie".into())]);
        } else {
            let Object(map) = &others[0] else {
                panic!("missing response status")
            };
            match name {
                "_result" => assert_eq!(map["code"], UTF8String("Success".into())),
                "_error" => assert_eq!(map["description"], UTF8String("busy".into())),
                _ => {
                    assert!(!map.contains_key("tcUrl"));
                    assert!(!map.contains_key("description"));
                }
            }
        }
    }
}

#[test]
fn capabilities_merge_maps_wildcards_and_reject_malformed_fourccs() {
    let mut c = EnhancedCapabilities::from_amf_map(&IndexMap::from([
        (
            "fourCcList".into(),
            EcmaArray(IndexMap::from([
                ("0".into(), UTF8String("av01".into())),
                ("1".into(), UTF8String("too-long".into())),
            ])),
        ),
        (
            "videoFourCcInfoMap".into(),
            Object(IndexMap::from([
                ("hvc1".into(), Number(CAN_ENCODE as f64)),
                ("junk".into(), Null),
            ])),
        ),
        (
            "audioFourCcInfoMap".into(),
            Object(IndexMap::from([("Opus".into(), Number(-1.))])),
        ),
    ]));
    assert!(c.supports_video_fourcc(*b"av01"));
    assert!(!c.supports_video_fourcc(*b"hvc1"));
    assert!(!c.supports_audio_fourcc(*b"Opus"));
    assert_eq!(c.video_fourccs.len(), 3);
    c.merge_amf_map(&IndexMap::from([(
        "fourCcList".into(),
        StrictArray(vec![UTF8String("*".into())]),
    )]));
    assert!(c.supports_video_fourcc(*b"hvc1"));
    assert!(c.supports_audio_fourcc(*b"Opus"));
}

#[tokio::test]
async fn compressed_headers_handle_wide_csid_extended_deltas_and_timestamp_reset() {
    let mut wire = Vec::new();
    let mut enc = ChunkPacketizer::new(&mut wire);
    let samples = [(0, 2), (3, 3), (0x01000003, 3), (0x02000004, 3), (2, 3)];
    for csid in [63, 64, 319, 320, 65599] {
        for (ts, len) in samples {
            let mut c = ChunkInfo::new(
                csid,
                0,
                ts,
                len,
                id::VIDEO,
                1,
                BytesMut::from(&[0xaa, 0xbb, 0xcc][..len as usize]),
            );
            enc.write_chunk(&mut c).await.unwrap();
        }
    }
    let chunks = parse_chunks(&wire);
    assert_eq!(chunks.len(), 25);
    for (group, csid) in chunks.chunks_exact(5).zip([63, 64, 319, 320, 65599]) {
        for (c, (ts, len)) in group.iter().zip(samples) {
            assert_eq!(c.basic_header.chunk_stream_id, csid);
            assert_eq!(c.message_header.timestamp, ts);
            assert_eq!(c.payload.len(), len as usize);
        }
    }
    assert!(format!("{:?}", chunks[0]).contains("0xaa, 0xbb"));
    let empty = ChunkInfo::default();
    let header = ChunkHeader::default();
    assert_eq!(header.basic_header, empty.basic_header);
    assert_eq!(header.message_header, empty.message_header);
}

#[test]
fn aggregate_shared_objects_and_unknown_types_are_skipped() {
    for kind in [id::SHARED_OBJ_AMF0, id::SHARED_OBJ_AMF3, id::AGGREGATE, 255] {
        let chunk = ChunkInfo::new(3, 0, 0, 0, kind, 1, BytesMut::new());
        assert!(MessageParser::new(chunk).parse().unwrap().is_none());
    }
}

#[test]
fn handshake_schema_round_trips_and_rejects_wrong_frame_length() {
    use rtmp::handshake::{
        define::{SchemaVersion, RTMP_HANDSHAKE_SIZE},
        digest::DigestProcessor,
    };
    let key = b"test peer";
    let frame = [0x21; RTMP_HANDSHAKE_SIZE];
    let writer = DigestProcessor::new(&frame, key);
    let encoded = writer.generate_and_fill_digest().unwrap();
    let reader = DigestProcessor::new(&encoded, key);
    assert_eq!(
        reader.read_digest().unwrap(),
        (writer.generate_digest().unwrap(), SchemaVersion::Schema0)
    );
    let mut other = frame;
    let expected =
        DigestProcessor::fill_digest_in_place(&mut other, key, SchemaVersion::Schema1).unwrap();
    let (actual, schema) = DigestProcessor::new(&other, key).read_digest().unwrap();
    assert_eq!(actual.as_ref(), expected.as_slice());
    assert_eq!(schema, SchemaVersion::Schema1);
    assert!(DigestProcessor::find_offset(&frame, SchemaVersion::Unknown).is_err());
    let partial = DigestProcessor::new(&frame[..50], key);
    assert!(partial.generate_and_fill_digest().is_err());
    assert!(partial.generate_digest().is_err());
}

#[tokio::test]
async fn extended_absolute_timestamp_survives_multi_chunk_payload() {
    let mut wire = Vec::new();
    let len = CHUNK_SIZE * 2 + 17;
    let payload = BytesMut::from(vec![0x65; len as usize].as_slice());
    let mut msg = ChunkInfo::new(320, 0, 0x1020304, len, id::VIDEO, 5, payload.clone());
    ChunkPacketizer::new(&mut wire)
        .write_chunk(&mut msg)
        .await
        .unwrap();
    let chunks = parse_chunks(&wire);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].message_header.timestamp, 0x1020304);
    assert_eq!(chunks[0].payload, payload);
}

#[test]
fn first_chunks_without_context_eventually_fail_and_data_messages_preserve_metadata() {
    let mut decoder = ChunkUnpacketizer::default();
    decoder.extend_data(&[0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8]);
    assert!(matches!(
        decoder.read_chunks().err().unwrap().value,
        rtmp::chunk::errors::UnpackErrorValue::CannotParse
    ));
    for kind in [id::DATA_AMF0, id::DATA_AMF3] {
        let chunk = ChunkInfo::new(6, 0, 7, 4, kind, 1, BytesMut::from("meta"));
        assert!(matches!(parse(chunk),Msg::AmfData{raw_data} if raw_data==b"meta"[..]));
    }
    let bad = ChunkInfo::new(
        2,
        0,
        0,
        2,
        id::USER_CONTROL_EVENT,
        0,
        BytesMut::from(&[0xff, 0xff][..]),
    );
    assert!(MessageParser::new(bad).parse().is_err());
}

#[tokio::test]
async fn incomplete_handshake_preserves_the_prefix_without_writing_a_response() {
    use rtmp::handshake::{
        define::{ClientHandshakeState, ServerHandshakeState},
        handshake_client::SimpleHandshakeClient,
        handshake_server::{ComplexHandshakeServer, HandshakeServer, SimpleHandshakeServer},
    };
    assert_eq!(
        HandshakeServer::default().state(),
        ServerHandshakeState::ReadC0C1
    );
    assert_eq!(
        ComplexHandshakeServer::default().state,
        ServerHandshakeState::ReadC0C1
    );
    assert_eq!(
        SimpleHandshakeClient::default().state,
        ClientHandshakeState::WriteC0C1
    );
    let mut handshake = SimpleHandshakeServer::default();
    handshake.extend_data(&[3, 1, 2]);
    let mut wire = Vec::new();
    assert!(handshake.handshake(&mut wire).await.is_err());
    assert_eq!(handshake.read_buf[..], [3, 1, 2]);
    assert!(wire.is_empty());
}
