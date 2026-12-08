//! Sans-IO `draft-ietf-moq-transport-22` (`moqt-22`) message framing and wire codecs.
//!
//! In `moqt-22`, every Control and Request stream message uses a **16-bit Big-Endian**
//! message length prefix (`[Message Type (QUIC varint)] [Message Length (u16 BE)] [Body]`),
//! NOT a varint length (which was introduced in `draft-23`).

pub mod kvp;
pub mod request;
pub mod setup;
pub mod subgroup;

use bytes::BytesMut;

use crate::error::MoqError;
use crate::varint::{Decoder, Encoder};

pub const MSG_REQUEST_UPDATE: u64 = 0x02;
pub const MSG_SUBSCRIBE: u64 = 0x03;
pub const MSG_SUBSCRIBE_OK: u64 = 0x04;
pub const MSG_REQUEST_ERROR: u64 = 0x05;
pub const MSG_PUBLISH_NAMESPACE: u64 = 0x06;
pub const MSG_REQUEST_OK: u64 = 0x07;
pub const MSG_NAMESPACE: u64 = 0x08;
pub const MSG_PUBLISH_DONE: u64 = 0x0B;
pub const MSG_TRACK_STATUS: u64 = 0x0D;
pub const MSG_NAMESPACE_DONE: u64 = 0x0E;
pub const MSG_GOAWAY: u64 = 0x10;
pub const MSG_PUBLISH: u64 = 0x1D;
pub const MSG_PUBLISH_OK: u64 = 0x1E;
pub const MSG_SUBSCRIBE_NAMESPACE: u64 = 0x50;
pub const MSG_SETUP: u64 = 0x2F00;

/// Maximum `moqt-22` control/request message body size (`u16::MAX` = 65,535 bytes).
pub const MAX_CONTROL_MESSAGE_LEN: usize = u16::MAX as usize;

/// Unparsed `moqt-22` message envelope peeled from a stream buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawMessageFrame<'a> {
    pub msg_type: u64,
    pub body: &'a [u8],
    pub consumed: usize,
}

/// Encodes `[msg_type (varint)] [body_len (u16 BE)] [body]` in place into `buf`.
pub fn write_message_frame<F>(
    buf: &mut BytesMut,
    msg_type: u64,
    encode_body: F,
) -> Result<(), MoqError>
where
    F: FnOnce(&mut Encoder<'_>) -> Result<(), MoqError>,
{
    let frame_start = buf.len();
    let res = (|| -> Result<(), MoqError> {
        let mut enc = Encoder::new(buf);
        enc.write_varint(msg_type)?;
        let len_offset = enc.len();
        enc.write_u16_be(0);
        let body_start = enc.len();
        encode_body(&mut enc)?;
        let body_len = enc.len() - body_start;
        if body_len > MAX_CONTROL_MESSAGE_LEN {
            return Err(MoqError::MessageTooLarge(body_len));
        }
        let len_bytes = (body_len as u16).to_be_bytes();
        buf[len_offset..len_offset + 2].copy_from_slice(&len_bytes);
        Ok(())
    })();
    if res.is_err() {
        buf.truncate(frame_start);
    }
    res
}

/// Peels a single `[msg_type (varint)] [body_len (u16 BE)] [body]` frame from `data`.
/// Returns `Err(MoqError::UnexpectedEof)` if the complete frame has not arrived yet.
pub fn read_message_frame(data: &[u8]) -> Result<RawMessageFrame<'_>, MoqError> {
    let mut dec = Decoder::new(data);
    let msg_type = dec.read_varint()?;
    let body_len = usize::from(dec.read_u16_be()?);
    let body = dec.read_slice(body_len)?;
    Ok(RawMessageFrame {
        msg_type,
        body,
        consumed: dec.position(),
    })
}

/// Decodes a delimited `u16`-framed message body, converting internal `UnexpectedEof`
/// or leftover trailing bytes into a `PROTOCOL_VIOLATION`.
pub fn decode_complete_body<'a, T, F>(body: &'a [u8], f: F) -> Result<T, MoqError>
where
    F: FnOnce(&mut Decoder<'a>) -> Result<T, MoqError>,
{
    let mut dec = Decoder::new(body);
    let msg = f(&mut dec).map_err(MoqError::complete_frame)?;
    if !dec.is_empty() {
        return Err(MoqError::protocol_violation(
            "trailing bytes in framed message body",
        ));
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};

    use super::*;
    use crate::error::MoqtSessionCode;
    use crate::wire::kvp::{
        AuthToken, EndLocation, FillParameters, GroupOrder, KvpEntry, Location, LocationFilter,
        TrackProperties,
    };
    use crate::wire::request::{
        Namespace, NamespaceDone, PeerRole, Publish, PublishDone, PublishNamespace, PublishOk,
        RequestError, RequestIdAllocator, RequestIdValidator, RequestMessage, RequestOk,
        RequestUpdate, Subscribe, SubscribeNamespace, SubscribeOk, TrackStatus,
    };
    use crate::wire::setup::{ControlMessage, GoAway, Setup};
    use crate::wire::subgroup::{
        GroupFlags, GroupHeader, ObjectStatus, SubgroupObject, SubgroupReader, SubgroupWriter,
    };

    #[test]
    fn setup_and_goaway_golden_u16_be_envelope_vectors() {
        // SETUP (0x2F00 -> 2-byte varint `0x6F, 0x00`), u16 BE length,
        // PATH (0x01) = "/live" (5 bytes), IMPLEMENTATION (0x07, delta=6) = "xiu" (3 bytes),
        // MAX_REQUEST_UPDATES (0x08, delta=1) = 16 (0x10).
        let mut setup = Setup::with_implementation("xiu");
        setup.options.path = Some("/live".to_owned());
        setup.options.max_request_updates = Some(16);

        let mut buf = BytesMut::new();
        setup.encode(&mut buf).unwrap();

        let expected: &[u8] = &[
            0x6F, 0x00, // Message Type = 0x2F00 (QUIC varint)
            0x00, 0x0E, // Message Length = 14 (u16 BE, NOT varint!)
            0x01, 0x05, b'/', b'l', b'i', b'v', b'e', // 0x01 PATH
            0x06, 0x03, b'x', b'i', b'u', // +6 -> 0x07 IMPLEMENTATION
            0x01, 0x10, // +1 -> 0x08 MAX_REQUEST_UPDATES = 16
        ];
        assert_eq!(buf.as_ref(), expected);

        let (decoded, used) = ControlMessage::decode_frame(&buf).unwrap();
        assert_eq!(used, expected.len());
        assert_eq!(decoded, ControlMessage::Setup(setup));

        // Duplicate known SETUP option must fail with KeyValueFormattingError
        let bad_dup: &[u8] = &[
            0x6F, 0x00, 0x00, 0x06, // SETUP, len = 6
            0x07, 0x01, b'a', // 0x07 IMPLEMENTATION
            0x00, 0x01, b'b', // delta 0 -> duplicate 0x07!
        ];
        assert_eq!(
            ControlMessage::decode_frame(bad_dup)
                .unwrap_err()
                .session_code(),
            MoqtSessionCode::KeyValueFormattingError
        );

        // GOAWAY (0x10) roundtrip
        let goaway = GoAway {
            new_session_uri: "https://edge2.example.com/live".to_owned(),
            timeout_ms: 5_000,
        };
        let mut gbuf = BytesMut::new();
        ControlMessage::GoAway(goaway.clone())
            .encode(&mut gbuf)
            .unwrap();
        // Type 0x10 is 1-byte varint `0x10`, followed by u16 BE length
        assert_eq!(gbuf[0], 0x10);
        assert_eq!(
            u16::from_be_bytes([gbuf[1], gbuf[2]]) as usize,
            gbuf.len() - 3
        );
        let (gdec, gused) = ControlMessage::decode_frame(&gbuf).unwrap();
        assert_eq!(gused, gbuf.len());
        assert_eq!(gdec, ControlMessage::GoAway(goaway));
    }

    #[test]
    fn request_id_parity_and_out_of_order_uniqueness() {
        let mut client_alloc = RequestIdAllocator::new(PeerRole::Client);
        let mut server_alloc = RequestIdAllocator::new(PeerRole::Server);
        assert_eq!(client_alloc.next_id().unwrap(), 0);
        assert_eq!(client_alloc.next_id().unwrap(), 2);
        assert_eq!(server_alloc.next_id().unwrap(), 1);
        assert_eq!(server_alloc.next_id().unwrap(), 3);

        // Server validating client-initiated RequestIds arriving out-of-order on concurrent bidi streams
        let mut validator = RequestIdValidator::new(PeerRole::Client);
        assert!(validator.accept(4).is_ok());
        assert!(validator.accept(0).is_ok());
        assert!(validator.accept(2).is_ok());
        // Duplicate even ID must fail with InvalidRequestId
        assert_eq!(
            validator.accept(2).unwrap_err().session_code(),
            MoqtSessionCode::InvalidRequestId
        );
        // Odd ID from client must fail with InvalidRequestId
        assert_eq!(
            validator.accept(5).unwrap_err().session_code(),
            MoqtSessionCode::InvalidRequestId
        );
    }

    #[test]
    fn all_thirteen_request_stream_messages_roundtrip_and_golden_checks() {
        let token = AuthToken::out_of_band(Bytes::from_static(b"token=secret123"));
        let props = TrackProperties {
            max_cache_duration_ms: Some(2_000),
            publisher_priority: Some(128),
            group_order: Some(GroupOrder::Descending),
            dynamic_groups: Some(true),
            timescale: Some(1_000_000),
            extra: vec![KvpEntry::bytes(0x31, Bytes::from_static(b"ext"))],
        };

        let mut sub = Subscribe::new(0, vec!["live".to_owned(), "stream.msf".to_owned()], "video");
        sub.subscriber_priority = 128; // 0x80 must be encoded as 1 raw u8 byte, NOT a 2-byte varint!
        sub.filter = LocationFilter::NextObject;
        sub.fill = Some(FillParameters {
            filter: Some(LocationFilter::RelativeStart(1)),
            group_order: Some(GroupOrder::Ascending),
            has_range_filters: false,
        });
        sub.authorization_token = Some(token.clone());
        sub.new_group_request = Some(0);
        sub.include_properties = false;

        let sub_ok = SubscribeOk {
            track_alias: 7,
            expires_ms: Some(60_000),
            largest: Some(Location::new(42, 19)),
            properties: props.clone(),
        };

        let req_upd = RequestUpdate {
            request_id: 2,
            forward: Some(false),
            subscriber_priority: Some(200),
            filter: Some(LocationFilter::AbsoluteRange {
                start: Location::new(10, 0),
                end: EndLocation {
                    group: 15,
                    object: Some(29),
                },
            }),
            fill: Some(FillParameters {
                filter: Some(LocationFilter::AbsoluteStart(Location::new(9, 0))),
                group_order: None,
                has_range_filters: false,
            }),
            new_group_request: Some(11),
            authorization_token: Some(token.clone()),
            delivery_timeout_ms: Some(500),
            subgroup_delivery_timeout_ms: Some(1_000),
        };

        let pub_ns = PublishNamespace {
            request_id: 4,
            track_namespace: vec!["live".to_owned(), "cam1.msf".to_owned()],
            authorization_token: Some(token.clone()),
        };

        let mut publish = Publish::new(6, vec!["live".to_owned(), "cam1".to_owned()], "audio", 3);
        publish.largest = Some(Location::new(1, 0));
        publish.subscriber_priority = Some(64);
        publish.group_order = Some(GroupOrder::Ascending);
        publish.filter = Some(LocationFilter::AbsoluteRange {
            start: Location::new(1, 0),
            end: EndLocation {
                group: 5,
                object: None,
            },
        });
        publish.authorization_token = Some(token.clone());
        publish.properties = props.clone();

        let pub_ok = PublishOk {
            expires_ms: Some(30_000),
        };
        let pub_done = PublishDone::track_ended(12, "broadcast complete");

        let sub_ns = SubscribeNamespace {
            request_id: 8,
            namespace_prefix: vec!["live".to_owned()],
            authorization_token: Some(token.clone()),
            hidden: true,
        };
        let ns_msg = Namespace {
            suffix: vec!["room1.msf".to_owned()],
        };
        let ns_done = NamespaceDone {
            suffix: vec!["room1.msf".to_owned()],
        };

        let req_ok = RequestOk {
            expires_ms: None,
            largest: Some(Location::new(3, 8)),
            active_count: Some(2),
            properties: props,
        };
        let req_err = RequestError::new(0x10, 1_500, "track does not exist");

        let track_status = TrackStatus {
            request_id: 10,
            track_namespace: vec!["live".to_owned(), "stream.msf".to_owned()],
            track_name: "catalog".to_owned(),
            include_properties: false,
            authorization_token: Some(token),
        };

        let messages = vec![
            RequestMessage::Subscribe(sub),
            RequestMessage::SubscribeOk(sub_ok),
            RequestMessage::RequestUpdate(req_upd),
            RequestMessage::PublishNamespace(pub_ns),
            RequestMessage::Publish(publish),
            RequestMessage::PublishOk(pub_ok),
            RequestMessage::PublishDone(pub_done),
            RequestMessage::SubscribeNamespace(sub_ns),
            RequestMessage::Namespace(ns_msg),
            RequestMessage::NamespaceDone(ns_done),
            RequestMessage::RequestOk(req_ok),
            RequestMessage::RequestError(req_err),
            RequestMessage::TrackStatus(track_status),
        ];

        // Encode all 13 messages back-to-back into a single stream buffer and verify
        // incremental framing + exact roundtrip!
        let mut stream_buf = BytesMut::new();
        for msg in &messages {
            msg.encode(&mut stream_buf).unwrap();
        }

        // Verify partial frame returns UnexpectedEof cleanly
        assert_eq!(
            RequestMessage::decode_frame(&stream_buf[..2]),
            Err(MoqError::UnexpectedEof)
        );

        let mut offset = 0usize;
        for expected_msg in &messages {
            let (decoded, consumed) = RequestMessage::decode_frame(&stream_buf[offset..]).unwrap();
            assert_eq!(&decoded, expected_msg);
            offset += consumed;
        }
        assert_eq!(offset, stream_buf.len());

        // Golden byte vector check for REQUEST_ERROR (0x05):
        // [0x05 (type)] [0x00, 0x05 (u16 BE len)] [0x10 (code)] [0x00 (retry)] [0x02, 'n', 'o']
        let mut err_buf = BytesMut::new();
        RequestError::new(0x10, 0, "no")
            .encode(&mut err_buf)
            .unwrap();
        assert_eq!(
            err_buf.as_ref(),
            &[0x05, 0x00, 0x05, 0x10, 0x00, 0x02, b'n', b'o']
        );
    }

    #[test]
    fn subgroup_header_delta_object_ids_extensions_status_and_retry_safety() {
        // 1. Verify live GOP header wire type is 0x5C (`0x4000 | 0x5C` = 2-byte varint `0x40, 0x5C`)
        // followed by track_alias=2, group_id=10, subgroup_id=0, publisher_priority=128 (6 bytes)
        let live_hdr = GroupHeader::live_gop(2, 10, 128);
        assert_eq!(live_hdr.flags.to_stream_type().unwrap(), 0x5C);
        let mut hbuf = BytesMut::new();
        live_hdr.encode(&mut hbuf).unwrap();
        assert_eq!(hbuf.as_ref(), &[0x40, 0x5C, 0x02, 0x0A, 0x00, 0x80]);
        let (hdec, hlen) = GroupHeader::decode(&hbuf).unwrap();
        assert_eq!(hlen, 6);
        assert_eq!(hdec, live_hdr);

        // Also test no-subgroup + no-priority (`0x78`) header (defaults subgroup_id=0, priority=128)
        let compact_hdr = GroupHeader {
            track_alias: 2,
            group_id: 10,
            subgroup_id: 0,
            publisher_priority: 128,
            flags: GroupFlags {
                has_subgroup: false,
                has_priority: false,
                ..GroupFlags::live_gop()
            },
        };
        assert_eq!(compact_hdr.flags.to_stream_type().unwrap(), 0x78);
        let mut cbuf = BytesMut::new();
        compact_hdr.encode(&mut cbuf).unwrap();
        assert_eq!(cbuf.as_ref(), &[0x40, 0x78, 0x02, 0x0A]);
        assert_eq!(GroupHeader::decode(&cbuf).unwrap(), (compact_hdr, 4));

        // 2. Subgroup stream with extensions enabled (`0x5D`), non-contiguous Object IDs (0, 1, 5),
        // empty normal object, and EndOfGroup status marker
        let ext_flags = GroupFlags {
            has_extensions: true,
            ..GroupFlags::live_gop()
        };
        let mut writer = SubgroupWriter::new(ext_flags);
        let mut sbuf = BytesMut::new();

        let mut obj0 = SubgroupObject::normal(0, Bytes::from_static(b"idr_frame"));
        obj0.properties.prior_group_id_gap = Some(1);
        obj0.properties.timestamp_tie = Some(3);
        obj0.properties
            .extra
            .push(KvpEntry::bytes(0x0D, Bytes::from_static(&[1, 2])));

        // Consecutive ID 1 -> wire id_delta MUST be 0!
        let obj1 = SubgroupObject::normal(1, Bytes::from_static(b"p_frame"));
        // Gap to ID 5 -> wire id_delta MUST be 5 - 1 - 1 = 3, with empty Normal payload (status 0x00)
        let obj5_empty = SubgroupObject::normal(5, Bytes::new());
        // Terminal EndOfGroup at ID 6 (wire id_delta = 0, status = 0x03)
        let obj6_eog = SubgroupObject::status_marker(6, ObjectStatus::EndOfGroup);

        for o in [&obj0, &obj1, &obj5_empty, &obj6_eog] {
            writer.encode_object(o, &mut sbuf).unwrap();
        }
        // Writing past EndOfGroup must be rejected
        assert!(writer
            .encode_object(
                &SubgroupObject::normal(7, Bytes::from_static(b"x")),
                &mut sbuf
            )
            .is_err());

        let frozen = sbuf.freeze();
        let backing_range = frozen.as_ptr_range();
        let mut reader = SubgroupReader::new(ext_flags);

        // Partial slice before full first object must return UnexpectedEof without corrupting state!
        for cut in 1..10 {
            assert_eq!(
                reader.decode_next(&frozen.slice(..cut)),
                Err(MoqError::UnexpectedEof)
            );
        }

        let mut cursor = frozen.clone();
        let mut out = Vec::new();
        while let Some((obj, used)) = reader.decode_next(&cursor).unwrap() {
            if !obj.payload.is_empty() {
                assert!(backing_range.contains(&obj.payload.as_ptr()));
            }
            out.push(obj);
            cursor = cursor.slice(used..);
        }
        assert!(reader.is_ended());
        assert_eq!(out, vec![obj0, obj1, obj5_empty, obj6_eog]);

        // Any extra byte past EndOfGroup must fail as malformed!
        assert!(reader.decode_next(&Bytes::from_static(&[0x00])).is_err());
    }
}
