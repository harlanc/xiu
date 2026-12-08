//! `moqt-22` Request bidirectional stream messages, `RequestId` parity validator,
//! and Track Namespace tuple codecs.

use std::collections::BTreeSet;

use bytes::BytesMut;

use crate::error::{MoqError, MoqtSessionCode};
use crate::varint::{Decoder, Encoder, MAX_VARINT};
use crate::wire::kvp::{
    collapse_request_tokens, decode_message_params, encode_message_params, AuthToken,
    FillParameters, GroupOrder, Location, LocationFilter, TrackProperties, TypedMessageParam,
    PARAM_ACTIVE_COUNT, PARAM_AUTHORIZATION_TOKEN, PARAM_DELIVERY_TIMEOUT, PARAM_EXPIRES,
    PARAM_FILL_PARAMETERS, PARAM_FORWARD, PARAM_GROUP_ORDER, PARAM_HIDDEN,
    PARAM_INCLUDE_PROPERTIES, PARAM_LARGEST_OBJECT, PARAM_LOCATION_FILTER, PARAM_NEW_GROUP_REQUEST,
    PARAM_OBJECT_PROPERTY_FILTER, PARAM_RENDEZVOUS_TIMEOUT, PARAM_SUBGROUP_DELIVERY_TIMEOUT,
    PARAM_SUBGROUP_FILTER, PARAM_SUBSCRIBER_PRIORITY, PARAM_TRACK_PROPERTY_FILTER,
};
use crate::wire::{
    decode_complete_body, read_message_frame, write_message_frame, MSG_NAMESPACE,
    MSG_NAMESPACE_DONE, MSG_PUBLISH, MSG_PUBLISH_DONE, MSG_PUBLISH_NAMESPACE, MSG_PUBLISH_OK,
    MSG_REQUEST_ERROR, MSG_REQUEST_OK, MSG_REQUEST_UPDATE, MSG_SUBSCRIBE, MSG_SUBSCRIBE_NAMESPACE,
    MSG_SUBSCRIBE_OK, MSG_TRACK_STATUS,
};

pub const DEFAULT_SUBSCRIBER_PRIORITY: u8 = 128;
pub const MAX_NAMESPACE_SEGMENTS: usize = 32;
pub const MAX_FULL_TRACK_NAME_BYTES: usize = 4096;

/// `PUBLISH_DONE` (`0x0B`) status codes in `draft-22`.
pub mod publish_done_status {
    pub const INTERNAL_ERROR: u64 = 0x00;
    pub const UNAUTHORIZED: u64 = 0x01;
    pub const TRACK_ENDED: u64 = 0x02;
    pub const UPDATE_FAILED: u64 = 0x08;
    pub const MALFORMED_TRACK: u64 = 0x12;
}

/// Endpoint role determining `RequestId` parity (`Client` = even `0, 2, 4...`, `Server` = odd `1, 3, 5...`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PeerRole {
    Client,
    Server,
}

impl PeerRole {
    #[inline]
    pub const fn initial_request_id(self) -> u64 {
        match self {
            Self::Client => 0,
            Self::Server => 1,
        }
    }

    #[inline]
    pub const fn matches_parity(self, request_id: u64) -> bool {
        match self {
            Self::Client => request_id.is_multiple_of(2),
            Self::Server => !request_id.is_multiple_of(2),
        }
    }
}

/// Local `RequestId` generator stepping by `+2` while preserving role parity.
#[derive(Clone, Debug)]
pub struct RequestIdAllocator {
    next: u64,
}

impl RequestIdAllocator {
    pub const fn new(local_role: PeerRole) -> Self {
        Self {
            next: local_role.initial_request_id(),
        }
    }

    pub fn next_id(&mut self) -> Result<u64, MoqError> {
        let id = self.next;
        if id > MAX_VARINT {
            return Err(MoqError::VarintOutOfRange(id));
        }
        self.next = self.next.saturating_add(2);
        Ok(id)
    }
}

/// Validates incoming `RequestId`s from a remote peer (enforcing role parity and uniqueness
/// even when concurrent QUIC bidirectional streams are scheduled out of order).
#[derive(Clone, Debug)]
pub struct RequestIdValidator {
    remote_role: PeerRole,
    /// Contiguous floor: every ID of `remote_role` parity `< floor` has already been seen.
    floor: u64,
    /// Out-of-order IDs `>= floor` already seen.
    above_floor: BTreeSet<u64>,
}

impl RequestIdValidator {
    pub const fn new(remote_role: PeerRole) -> Self {
        Self {
            remote_role,
            floor: remote_role.initial_request_id(),
            above_floor: BTreeSet::new(),
        }
    }

    pub fn accept(&mut self, request_id: u64) -> Result<(), MoqError> {
        if !self.remote_role.matches_parity(request_id) {
            return Err(MoqError::Session {
                code: MoqtSessionCode::InvalidRequestId,
                reason: "incoming RequestId violates peer parity rule",
            });
        }
        if request_id < self.floor || !self.above_floor.insert(request_id) {
            return Err(MoqError::Session {
                code: MoqtSessionCode::InvalidRequestId,
                reason: "duplicate incoming RequestId",
            });
        }
        while self.above_floor.remove(&self.floor) {
            self.floor = self.floor.saturating_add(2);
        }
        Ok(())
    }
}

/// Encodes a `moqt-22` Track Namespace tuple (`count(varint)` + `count` non-empty UTF-8 strings).
pub fn encode_namespace<S: AsRef<str>>(
    segments: &[S],
    w: &mut Encoder<'_>,
) -> Result<usize, MoqError> {
    if segments.len() > MAX_NAMESPACE_SEGMENTS {
        return Err(MoqError::InvalidMessage(
            "track namespace exceeds 32 segments",
        ));
    }
    let mut total_bytes = 0usize;
    for seg in segments {
        let s = seg.as_ref();
        if s.is_empty() {
            return Err(MoqError::InvalidMessage(
                "track namespace segment must not be empty",
            ));
        }
        total_bytes += s.len();
    }
    if total_bytes > MAX_FULL_TRACK_NAME_BYTES {
        return Err(MoqError::MessageTooLarge(total_bytes));
    }
    w.write_varint(segments.len() as u64)?;
    for seg in segments {
        w.write_varint_str(seg.as_ref())?;
    }
    Ok(total_bytes)
}

/// Decodes a `moqt-22` Track Namespace tuple (`0..=32` non-empty UTF-8 segments, `<= 4096` bytes).
pub fn decode_namespace(r: &mut Decoder<'_>) -> Result<(Vec<String>, usize), MoqError> {
    let count = r.read_varint().map_err(MoqError::complete_frame)?;
    if count > MAX_NAMESPACE_SEGMENTS as u64 {
        return Err(MoqError::protocol_violation(
            "track namespace exceeds 32 segments",
        ));
    }
    let mut out = Vec::with_capacity(count as usize);
    let mut total_bytes = 0usize;
    for _ in 0..count {
        let seg = r.read_varint_str().map_err(MoqError::complete_frame)?;
        if seg.is_empty() {
            return Err(MoqError::protocol_violation(
                "track namespace segment must not be empty",
            ));
        }
        total_bytes += seg.len();
        if total_bytes > MAX_FULL_TRACK_NAME_BYTES {
            return Err(MoqError::protocol_violation(
                "track namespace exceeds 4096 bytes",
            ));
        }
        out.push(seg.to_owned());
    }
    Ok((out, total_bytes))
}

pub fn encode_full_track_name<S: AsRef<str>>(
    namespace: &[S],
    track_name: &str,
    w: &mut Encoder<'_>,
) -> Result<(), MoqError> {
    let ns_bytes = encode_namespace(namespace, w)?;
    if ns_bytes + track_name.len() > MAX_FULL_TRACK_NAME_BYTES {
        return Err(MoqError::MessageTooLarge(ns_bytes + track_name.len()));
    }
    w.write_varint_str(track_name)
}

pub fn decode_full_track_name(r: &mut Decoder<'_>) -> Result<(Vec<String>, String), MoqError> {
    let (ns, ns_bytes) = decode_namespace(r)?;
    let name = r.read_varint_str().map_err(MoqError::complete_frame)?;
    if ns_bytes + name.len() > MAX_FULL_TRACK_NAME_BYTES {
        return Err(MoqError::protocol_violation(
            "full track name exceeds 4096 bytes",
        ));
    }
    Ok((ns, name.to_owned()))
}

fn set_once<T>(slot: &mut Option<T>, val: T) -> Result<(), MoqError> {
    if slot.replace(val).is_some() {
        return Err(MoqError::protocol_violation("duplicate message parameter"));
    }
    Ok(())
}

/// `SUBSCRIBE` (`0x03`) request sent on a newly opened bidirectional Request stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscribe {
    pub request_id: u64,
    pub track_namespace: Vec<String>,
    pub track_name: String,
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub forward: bool,
    pub filter: LocationFilter,
    pub fill: Option<FillParameters>,
    pub new_group_request: Option<u64>,
    pub include_properties: bool,
    pub authorization_token: Option<AuthToken>,
    pub delivery_timeout_ms: Option<u64>,
    pub rendezvous_timeout_ms: Option<u64>,
    pub subgroup_delivery_timeout_ms: Option<u64>,
    pub has_range_filters: bool,
}

impl Subscribe {
    pub fn new(
        request_id: u64,
        track_namespace: Vec<String>,
        track_name: impl Into<String>,
    ) -> Self {
        Self {
            request_id,
            track_namespace,
            track_name: track_name.into(),
            subscriber_priority: DEFAULT_SUBSCRIBER_PRIORITY,
            group_order: GroupOrder::Descending,
            forward: true,
            filter: LocationFilter::Unfiltered,
            fill: None,
            new_group_request: None,
            include_properties: true,
            authorization_token: None,
            delivery_timeout_ms: None,
            rendezvous_timeout_ms: None,
            subgroup_delivery_timeout_ms: None,
            has_range_filters: false,
        }
    }

    pub(crate) fn encode_body(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        w.write_varint(self.request_id)?;
        encode_full_track_name(&self.track_namespace, &self.track_name, w)?;

        let mut params = Vec::with_capacity(10);
        if let Some(ms) = self.delivery_timeout_ms {
            params.push(TypedMessageParam::Varint(PARAM_DELIVERY_TIMEOUT, ms));
        }
        if let Some(tok) = &self.authorization_token {
            params.push(TypedMessageParam::Bytes(
                PARAM_AUTHORIZATION_TOKEN,
                tok.encode_bytes()?,
            ));
        }
        if let Some(ms) = self.rendezvous_timeout_ms {
            params.push(TypedMessageParam::Varint(PARAM_RENDEZVOUS_TIMEOUT, ms));
        }
        if let Some(ms) = self.subgroup_delivery_timeout_ms {
            params.push(TypedMessageParam::Varint(
                PARAM_SUBGROUP_DELIVERY_TIMEOUT,
                ms,
            ));
        }
        params.push(TypedMessageParam::Bool(PARAM_FORWARD, self.forward));
        params.push(TypedMessageParam::U8(
            PARAM_SUBSCRIBER_PRIORITY,
            self.subscriber_priority,
        ));
        if !self.filter.is_unfiltered() {
            params.push(TypedMessageParam::Filter(
                PARAM_LOCATION_FILTER,
                self.filter,
            ));
        }
        params.push(TypedMessageParam::U8(
            PARAM_GROUP_ORDER,
            self.group_order.as_u8(),
        ));
        if let Some(fill) = self.fill {
            params.push(TypedMessageParam::Fill(PARAM_FILL_PARAMETERS, fill));
        }
        if let Some(ng) = self.new_group_request {
            params.push(TypedMessageParam::Varint(PARAM_NEW_GROUP_REQUEST, ng));
        }
        if !self.include_properties {
            params.push(TypedMessageParam::Bool(PARAM_INCLUDE_PROPERTIES, false));
        }
        encode_message_params(&mut params, w)
    }

    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_SUBSCRIBE, |w| self.encode_body(w))
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, Self::decode_from)
    }

    pub(crate) fn decode_from(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        let request_id = r.read_varint()?;
        let (track_namespace, track_name) = decode_full_track_name(r)?;

        let mut delivery_timeout_ms = None;
        let mut tokens = Vec::new();
        let mut rendezvous_timeout_ms = None;
        let mut subgroup_delivery_timeout_ms = None;
        let mut forward = None;
        let mut subscriber_priority = None;
        let mut filter = None;
        let mut group_order = None;
        let mut fill = None;
        let mut has_range_filters = false;
        let mut new_group_request = None;
        let mut include_properties = None;

        decode_message_params(r, |key, r| {
            match key {
                PARAM_DELIVERY_TIMEOUT => {
                    set_once(&mut delivery_timeout_ms, r.read_varint()?)?;
                }
                PARAM_AUTHORIZATION_TOKEN => {
                    let raw = r.read_varint_bytes()?;
                    tokens.push(AuthToken::decode_bytes(raw, false)?);
                }
                PARAM_RENDEZVOUS_TIMEOUT => {
                    set_once(&mut rendezvous_timeout_ms, r.read_varint()?)?;
                }
                PARAM_SUBGROUP_DELIVERY_TIMEOUT => {
                    set_once(&mut subgroup_delivery_timeout_ms, r.read_varint()?)?;
                }
                PARAM_FORWARD => {
                    set_once(&mut forward, r.read_bool()?)?;
                }
                PARAM_SUBSCRIBER_PRIORITY => {
                    set_once(&mut subscriber_priority, r.read_u8()?)?;
                }
                PARAM_LOCATION_FILTER => {
                    set_once(&mut filter, LocationFilter::decode_typed(r)?)?;
                }
                PARAM_GROUP_ORDER => {
                    set_once(&mut group_order, GroupOrder::decode_param(r)?)?;
                }
                PARAM_FILL_PARAMETERS => {
                    set_once(&mut fill, FillParameters::decode(r)?)?;
                }
                PARAM_SUBGROUP_FILTER..=PARAM_OBJECT_PROPERTY_FILTER => {
                    has_range_filters = true;
                    r.read_varint_bytes()?;
                }
                PARAM_NEW_GROUP_REQUEST => {
                    set_once(&mut new_group_request, r.read_varint()?)?;
                }
                PARAM_INCLUDE_PROPERTIES => {
                    set_once(&mut include_properties, r.read_bool()?)?;
                }
                _ => {
                    return Err(MoqError::protocol_violation(
                        "unknown parameter in SUBSCRIBE",
                    ));
                }
            }
            Ok(())
        })?;

        let authorization_token = collapse_request_tokens(tokens)?;
        Ok(Self {
            request_id,
            track_namespace,
            track_name,
            subscriber_priority: subscriber_priority.unwrap_or(DEFAULT_SUBSCRIBER_PRIORITY),
            group_order: group_order.unwrap_or(GroupOrder::Descending),
            forward: forward.unwrap_or(true),
            filter: filter.unwrap_or(LocationFilter::Unfiltered),
            fill,
            new_group_request,
            include_properties: include_properties.unwrap_or(true),
            authorization_token,
            delivery_timeout_ms,
            rendezvous_timeout_ms,
            subgroup_delivery_timeout_ms,
            has_range_filters,
        })
    }
}

/// `SUBSCRIBE_OK` (`0x04`) response sent back on the `SUBSCRIBE` bidirectional stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscribeOk {
    pub track_alias: u64,
    pub expires_ms: Option<u64>,
    pub largest: Option<Location>,
    pub properties: TrackProperties,
}

impl SubscribeOk {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_SUBSCRIBE_OK, |w| {
            w.write_varint(self.track_alias)?;
            let mut params = Vec::with_capacity(2);
            if let Some(exp) = self.expires_ms {
                params.push(TypedMessageParam::Varint(PARAM_EXPIRES, exp));
            }
            if let Some(loc) = self.largest {
                params.push(TypedMessageParam::Location(PARAM_LARGEST_OBJECT, loc));
            }
            encode_message_params(&mut params, w)?;
            self.properties.encode(w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let track_alias = r.read_varint()?;
            let mut expires_ms = None;
            let mut largest = None;
            decode_message_params(r, |key, r| {
                match key {
                    PARAM_EXPIRES => set_once(&mut expires_ms, r.read_varint()?)?,
                    PARAM_LARGEST_OBJECT => set_once(&mut largest, Location::decode(r)?)?,
                    _ => {
                        return Err(MoqError::protocol_violation(
                            "unknown parameter in SUBSCRIBE_OK",
                        ));
                    }
                }
                Ok(())
            })?;
            let properties = TrackProperties::decode(r)?;
            Ok(Self {
                track_alias,
                expires_ms,
                largest,
                properties,
            })
        })
    }
}

/// `REQUEST_UPDATE` (`0x02`) sent on an active bidirectional Request stream (consumes a new `RequestId`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestUpdate {
    pub request_id: u64,
    pub forward: Option<bool>,
    pub subscriber_priority: Option<u8>,
    pub filter: Option<LocationFilter>,
    pub fill: Option<FillParameters>,
    pub new_group_request: Option<u64>,
    pub authorization_token: Option<AuthToken>,
    pub delivery_timeout_ms: Option<u64>,
    pub subgroup_delivery_timeout_ms: Option<u64>,
}

impl RequestUpdate {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_REQUEST_UPDATE, |w| {
            w.write_varint(self.request_id)?;
            let mut params = Vec::with_capacity(8);
            if let Some(ms) = self.delivery_timeout_ms {
                params.push(TypedMessageParam::Varint(PARAM_DELIVERY_TIMEOUT, ms));
            }
            if let Some(tok) = &self.authorization_token {
                params.push(TypedMessageParam::Bytes(
                    PARAM_AUTHORIZATION_TOKEN,
                    tok.encode_bytes()?,
                ));
            }
            if let Some(ms) = self.subgroup_delivery_timeout_ms {
                params.push(TypedMessageParam::Varint(
                    PARAM_SUBGROUP_DELIVERY_TIMEOUT,
                    ms,
                ));
            }
            if let Some(fwd) = self.forward {
                params.push(TypedMessageParam::Bool(PARAM_FORWARD, fwd));
            }
            if let Some(prio) = self.subscriber_priority {
                params.push(TypedMessageParam::U8(PARAM_SUBSCRIBER_PRIORITY, prio));
            }
            if let Some(flt) = self.filter {
                if !flt.is_unfiltered() {
                    params.push(TypedMessageParam::Filter(PARAM_LOCATION_FILTER, flt));
                }
            }
            if let Some(fill) = self.fill {
                params.push(TypedMessageParam::Fill(PARAM_FILL_PARAMETERS, fill));
            }
            if let Some(ng) = self.new_group_request {
                params.push(TypedMessageParam::Varint(PARAM_NEW_GROUP_REQUEST, ng));
            }
            encode_message_params(&mut params, w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let request_id = r.read_varint()?;
            let mut delivery_timeout_ms = None;
            let mut tokens = Vec::new();
            let mut subgroup_delivery_timeout_ms = None;
            let mut forward = None;
            let mut subscriber_priority = None;
            let mut filter = None;
            let mut fill = None;
            let mut new_group_request = None;

            decode_message_params(r, |key, r| {
                match key {
                    PARAM_DELIVERY_TIMEOUT => set_once(&mut delivery_timeout_ms, r.read_varint()?)?,
                    PARAM_AUTHORIZATION_TOKEN => {
                        let raw = r.read_varint_bytes()?;
                        tokens.push(AuthToken::decode_bytes(raw, false)?);
                    }
                    PARAM_SUBGROUP_DELIVERY_TIMEOUT => {
                        set_once(&mut subgroup_delivery_timeout_ms, r.read_varint()?)?;
                    }
                    PARAM_FORWARD => set_once(&mut forward, r.read_bool()?)?,
                    PARAM_SUBSCRIBER_PRIORITY => set_once(&mut subscriber_priority, r.read_u8()?)?,
                    PARAM_LOCATION_FILTER => {
                        set_once(&mut filter, LocationFilter::decode_typed(r)?)?;
                    }
                    PARAM_FILL_PARAMETERS => set_once(&mut fill, FillParameters::decode(r)?)?,
                    PARAM_SUBGROUP_FILTER..=PARAM_TRACK_PROPERTY_FILTER => {
                        r.read_varint_bytes()?;
                    }
                    PARAM_NEW_GROUP_REQUEST => {
                        set_once(&mut new_group_request, r.read_varint()?)?;
                    }
                    _ => {
                        return Err(MoqError::protocol_violation(
                            "unknown parameter in REQUEST_UPDATE",
                        ));
                    }
                }
                Ok(())
            })?;

            Ok(Self {
                request_id,
                forward,
                subscriber_priority,
                filter,
                fill,
                new_group_request,
                authorization_token: collapse_request_tokens(tokens)?,
                delivery_timeout_ms,
                subgroup_delivery_timeout_ms,
            })
        })
    }
}

/// `PUBLISH_NAMESPACE` (`0x06`) sent by a publisher (e.g. `moq.dev`) to announce an active namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishNamespace {
    pub request_id: u64,
    pub track_namespace: Vec<String>,
    pub authorization_token: Option<AuthToken>,
}

impl PublishNamespace {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_PUBLISH_NAMESPACE, |w| {
            w.write_varint(self.request_id)?;
            encode_namespace(&self.track_namespace, w)?;
            let mut params = Vec::with_capacity(1);
            if let Some(tok) = &self.authorization_token {
                params.push(TypedMessageParam::Bytes(
                    PARAM_AUTHORIZATION_TOKEN,
                    tok.encode_bytes()?,
                ));
            }
            encode_message_params(&mut params, w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let request_id = r.read_varint()?;
            let (track_namespace, _) = decode_namespace(r)?;
            let mut tokens = Vec::new();
            decode_message_params(r, |key, r| {
                match key {
                    PARAM_AUTHORIZATION_TOKEN => {
                        let raw = r.read_varint_bytes()?;
                        tokens.push(AuthToken::decode_bytes(raw, false)?);
                    }
                    _ => {
                        return Err(MoqError::protocol_violation(
                            "unknown parameter in PUBLISH_NAMESPACE",
                        ));
                    }
                }
                Ok(())
            })?;
            Ok(Self {
                request_id,
                track_namespace,
                authorization_token: collapse_request_tokens(tokens)?,
            })
        })
    }
}

/// `PUBLISH` (`0x1D`) direct track push request in `draft-22`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publish {
    pub request_id: u64,
    pub track_namespace: Vec<String>,
    pub track_name: String,
    pub track_alias: u64,
    pub forward: bool,
    pub largest: Option<Location>,
    pub subscriber_priority: Option<u8>,
    pub group_order: Option<GroupOrder>,
    pub filter: Option<LocationFilter>,
    pub expires_ms: Option<u64>,
    pub authorization_token: Option<AuthToken>,
    pub properties: TrackProperties,
}

impl Publish {
    pub fn new(
        request_id: u64,
        track_namespace: Vec<String>,
        track_name: impl Into<String>,
        track_alias: u64,
    ) -> Self {
        Self {
            request_id,
            track_namespace,
            track_name: track_name.into(),
            track_alias,
            forward: true,
            largest: None,
            subscriber_priority: None,
            group_order: None,
            filter: None,
            expires_ms: None,
            authorization_token: None,
            properties: TrackProperties::default(),
        }
    }

    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_PUBLISH, |w| {
            w.write_varint(self.request_id)?;
            encode_full_track_name(&self.track_namespace, &self.track_name, w)?;
            w.write_varint(self.track_alias)?;

            let mut params = Vec::with_capacity(7);
            if let Some(tok) = &self.authorization_token {
                params.push(TypedMessageParam::Bytes(
                    PARAM_AUTHORIZATION_TOKEN,
                    tok.encode_bytes()?,
                ));
            }
            if let Some(exp) = self.expires_ms {
                params.push(TypedMessageParam::Varint(PARAM_EXPIRES, exp));
            }
            if let Some(loc) = self.largest {
                params.push(TypedMessageParam::Location(PARAM_LARGEST_OBJECT, loc));
            }
            params.push(TypedMessageParam::Bool(PARAM_FORWARD, self.forward));
            if let Some(prio) = self.subscriber_priority {
                params.push(TypedMessageParam::U8(PARAM_SUBSCRIBER_PRIORITY, prio));
            }
            if let Some(flt) = self.filter {
                if !flt.is_unfiltered() {
                    params.push(TypedMessageParam::Filter(PARAM_LOCATION_FILTER, flt));
                }
            }
            if let Some(order) = self.group_order {
                params.push(TypedMessageParam::U8(PARAM_GROUP_ORDER, order.as_u8()));
            }
            encode_message_params(&mut params, w)?;
            self.properties.encode(w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let request_id = r.read_varint()?;
            let (track_namespace, track_name) = decode_full_track_name(r)?;
            let track_alias = r.read_varint()?;

            let mut delivery_timeout = None;
            let mut subgroup_timeout = None;
            let mut tokens = Vec::new();
            let mut expires_ms = None;
            let mut largest = None;
            let mut forward = None;
            let mut subscriber_priority = None;
            let mut filter = None;
            let mut group_order = None;

            decode_message_params(r, |key, r| {
                match key {
                    PARAM_DELIVERY_TIMEOUT => set_once(&mut delivery_timeout, r.read_varint()?)?,
                    PARAM_AUTHORIZATION_TOKEN => {
                        let raw = r.read_varint_bytes()?;
                        tokens.push(AuthToken::decode_bytes(raw, false)?);
                    }
                    PARAM_SUBGROUP_DELIVERY_TIMEOUT => {
                        set_once(&mut subgroup_timeout, r.read_varint()?)?;
                    }
                    PARAM_EXPIRES => set_once(&mut expires_ms, r.read_varint()?)?,
                    PARAM_LARGEST_OBJECT => set_once(&mut largest, Location::decode(r)?)?,
                    PARAM_FORWARD => set_once(&mut forward, r.read_bool()?)?,
                    PARAM_SUBSCRIBER_PRIORITY => set_once(&mut subscriber_priority, r.read_u8()?)?,
                    PARAM_LOCATION_FILTER => {
                        set_once(&mut filter, LocationFilter::decode_typed(r)?)?;
                    }
                    PARAM_GROUP_ORDER => set_once(&mut group_order, GroupOrder::decode_param(r)?)?,
                    _ => {
                        return Err(MoqError::protocol_violation("unknown parameter in PUBLISH"));
                    }
                }
                Ok(())
            })?;

            let properties = TrackProperties::decode(r)?;
            let authorization_token = collapse_request_tokens(tokens)?;
            Ok(Self {
                request_id,
                track_namespace,
                track_name,
                track_alias,
                forward: forward.unwrap_or(true),
                largest,
                subscriber_priority,
                group_order,
                filter,
                expires_ms,
                authorization_token,
                properties,
            })
        })
    }
}

/// `PUBLISH_OK` (`0x1E`) response sent on the `PUBLISH` bidirectional stream (`draft-22`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishOk {
    pub expires_ms: Option<u64>,
}

impl PublishOk {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_PUBLISH_OK, |w| {
            let mut params = Vec::with_capacity(1);
            if let Some(exp) = self.expires_ms {
                params.push(TypedMessageParam::Varint(PARAM_EXPIRES, exp));
            }
            encode_message_params(&mut params, w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let mut expires_ms = None;
            decode_message_params(r, |key, r| {
                match key {
                    PARAM_EXPIRES => set_once(&mut expires_ms, r.read_varint()?)?,
                    _ => {
                        return Err(MoqError::protocol_violation(
                            "unknown parameter in PUBLISH_OK",
                        ));
                    }
                }
                Ok(())
            })?;
            Ok(Self { expires_ms })
        })
    }
}

/// `PUBLISH_DONE` (`0x0B`) sent by the publisher on a `SUBSCRIBE` or `PUBLISH` request stream
/// when track delivery concludes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishDone {
    pub status_code: u64,
    pub stream_count: u64,
    pub reason_phrase: String,
}

impl PublishDone {
    pub fn track_ended(stream_count: u64, reason: impl Into<String>) -> Self {
        Self {
            status_code: publish_done_status::TRACK_ENDED,
            stream_count,
            reason_phrase: reason.into(),
        }
    }

    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_PUBLISH_DONE, |w| {
            w.write_varint(self.status_code)?;
            w.write_varint(self.stream_count)?;
            w.write_varint_str(&self.reason_phrase)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            Ok(Self {
                status_code: r.read_varint()?,
                stream_count: r.read_varint()?,
                reason_phrase: r.read_varint_str()?.to_owned(),
            })
        })
    }
}

/// `SUBSCRIBE_NAMESPACE` (`0x50`) sent to discover active stream namespaces under a prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscribeNamespace {
    pub request_id: u64,
    pub namespace_prefix: Vec<String>,
    pub authorization_token: Option<AuthToken>,
    pub hidden: bool,
}

impl SubscribeNamespace {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_SUBSCRIBE_NAMESPACE, |w| {
            w.write_varint(self.request_id)?;
            encode_namespace(&self.namespace_prefix, w)?;
            let mut params = Vec::with_capacity(2);
            if let Some(tok) = &self.authorization_token {
                params.push(TypedMessageParam::Bytes(
                    PARAM_AUTHORIZATION_TOKEN,
                    tok.encode_bytes()?,
                ));
            }
            if self.hidden {
                params.push(TypedMessageParam::Varint(PARAM_HIDDEN, 1));
            }
            encode_message_params(&mut params, w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let request_id = r.read_varint()?;
            let (namespace_prefix, _) = decode_namespace(r)?;
            let mut tokens = Vec::new();
            let mut hidden_raw = None;

            decode_message_params(r, |key, r| {
                match key {
                    PARAM_AUTHORIZATION_TOKEN => {
                        let raw = r.read_varint_bytes()?;
                        tokens.push(AuthToken::decode_bytes(raw, false)?);
                    }
                    PARAM_HIDDEN => set_once(&mut hidden_raw, r.read_varint()?)?,
                    _ => {
                        return Err(MoqError::protocol_violation(
                            "unknown parameter in SUBSCRIBE_NAMESPACE",
                        ));
                    }
                }
                Ok(())
            })?;

            let hidden = match hidden_raw {
                None | Some(0) => false,
                Some(1) => true,
                Some(_) => {
                    return Err(MoqError::protocol_violation(
                        "HIDDEN parameter must be 0 or 1",
                    ));
                }
            };
            Ok(Self {
                request_id,
                namespace_prefix,
                authorization_token: collapse_request_tokens(tokens)?,
                hidden,
            })
        })
    }
}

/// `NAMESPACE` (`0x08`) suffix announcement sent on a `SUBSCRIBE_NAMESPACE` bidirectional stream.
/// (`draft-22` base form carries only the suffix tuple without trailing parameters.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Namespace {
    pub suffix: Vec<String>,
}

impl Namespace {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_NAMESPACE, |w| {
            encode_namespace(&self.suffix, w)?;
            Ok(())
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let (suffix, _) = decode_namespace(r)?;
            Ok(Self { suffix })
        })
    }
}

/// `NAMESPACE_DONE` (`0x0E`) sent on a `SUBSCRIBE_NAMESPACE` bidirectional stream when a stream ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceDone {
    pub suffix: Vec<String>,
}

impl NamespaceDone {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_NAMESPACE_DONE, |w| {
            encode_namespace(&self.suffix, w)?;
            Ok(())
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let (suffix, _) = decode_namespace(r)?;
            Ok(Self { suffix })
        })
    }
}

/// `REQUEST_OK` (`0x07`): generic positive response for `PUBLISH_NAMESPACE`, `SUBSCRIBE_NAMESPACE`,
/// `REQUEST_UPDATE`, and `TRACK_STATUS` (where trailing `properties` may be populated).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestOk {
    pub expires_ms: Option<u64>,
    pub largest: Option<Location>,
    pub active_count: Option<u64>,
    pub properties: TrackProperties,
}

impl RequestOk {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_REQUEST_OK, |w| {
            let mut params = Vec::with_capacity(3);
            if let Some(exp) = self.expires_ms {
                params.push(TypedMessageParam::Varint(PARAM_EXPIRES, exp));
            }
            if let Some(loc) = self.largest {
                params.push(TypedMessageParam::Location(PARAM_LARGEST_OBJECT, loc));
            }
            if let Some(cnt) = self.active_count {
                params.push(TypedMessageParam::Varint(PARAM_ACTIVE_COUNT, cnt));
            }
            encode_message_params(&mut params, w)?;
            self.properties.encode(w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let mut expires_ms = None;
            let mut largest = None;
            let mut active_count = None;
            decode_message_params(r, |key, r| {
                match key {
                    PARAM_EXPIRES => set_once(&mut expires_ms, r.read_varint()?)?,
                    PARAM_LARGEST_OBJECT => set_once(&mut largest, Location::decode(r)?)?,
                    PARAM_ACTIVE_COUNT => set_once(&mut active_count, r.read_varint()?)?,
                    _ => {
                        return Err(MoqError::protocol_violation(
                            "unknown parameter in REQUEST_OK",
                        ));
                    }
                }
                Ok(())
            })?;
            let properties = TrackProperties::decode(r)?;
            Ok(Self {
                expires_ms,
                largest,
                active_count,
                properties,
            })
        })
    }
}

/// `REQUEST_ERROR` (`0x05`): generic rejection response on any bidirectional Request stream.
/// Wire field order in `draft-22`: `[error_code (varint)] [retry_interval_ms (varint)] [reason_phrase (str)]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestError {
    pub error_code: u64,
    pub retry_interval_ms: u64,
    pub reason_phrase: String,
}

impl RequestError {
    pub fn new(error_code: u64, retry_interval_ms: u64, reason: impl Into<String>) -> Self {
        Self {
            error_code,
            retry_interval_ms,
            reason_phrase: reason.into(),
        }
    }

    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_REQUEST_ERROR, |w| {
            w.write_varint(self.error_code)?;
            w.write_varint(self.retry_interval_ms)?;
            w.write_varint_str(&self.reason_phrase)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let error_code = r.read_varint()?;
            let retry_interval_ms = r.read_varint()?;
            let reason_phrase = r.read_varint_str()?.to_owned();
            Ok(Self {
                error_code,
                retry_interval_ms,
                reason_phrase,
            })
        })
    }
}

/// `TRACK_STATUS` (`0x0D`) request, sharing `SUBSCRIBE`'s wire layout and answered by `REQUEST_OK`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackStatus {
    pub request_id: u64,
    pub track_namespace: Vec<String>,
    pub track_name: String,
    pub include_properties: bool,
    pub authorization_token: Option<AuthToken>,
}

impl TrackStatus {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_TRACK_STATUS, |w| {
            w.write_varint(self.request_id)?;
            encode_full_track_name(&self.track_namespace, &self.track_name, w)?;
            let mut params = Vec::with_capacity(2);
            if let Some(tok) = &self.authorization_token {
                params.push(TypedMessageParam::Bytes(
                    PARAM_AUTHORIZATION_TOKEN,
                    tok.encode_bytes()?,
                ));
            }
            if !self.include_properties {
                params.push(TypedMessageParam::Bool(PARAM_INCLUDE_PROPERTIES, false));
            }
            encode_message_params(&mut params, w)
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        let sub = decode_complete_body(body, Subscribe::decode_from)?;
        Ok(Self {
            request_id: sub.request_id,
            track_namespace: sub.track_namespace,
            track_name: sub.track_name,
            include_properties: sub.include_properties,
            authorization_token: sub.authorization_token,
        })
    }
}

/// Dispatched message arriving on a `moqt-22` bidirectional Request stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestMessage {
    Subscribe(Subscribe),
    SubscribeOk(SubscribeOk),
    RequestUpdate(RequestUpdate),
    PublishNamespace(PublishNamespace),
    Publish(Publish),
    PublishOk(PublishOk),
    PublishDone(PublishDone),
    SubscribeNamespace(SubscribeNamespace),
    Namespace(Namespace),
    NamespaceDone(NamespaceDone),
    RequestOk(RequestOk),
    RequestError(RequestError),
    TrackStatus(TrackStatus),
}

impl RequestMessage {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        match self {
            Self::Subscribe(m) => m.encode(buf),
            Self::SubscribeOk(m) => m.encode(buf),
            Self::RequestUpdate(m) => m.encode(buf),
            Self::PublishNamespace(m) => m.encode(buf),
            Self::Publish(m) => m.encode(buf),
            Self::PublishOk(m) => m.encode(buf),
            Self::PublishDone(m) => m.encode(buf),
            Self::SubscribeNamespace(m) => m.encode(buf),
            Self::Namespace(m) => m.encode(buf),
            Self::NamespaceDone(m) => m.encode(buf),
            Self::RequestOk(m) => m.encode(buf),
            Self::RequestError(m) => m.encode(buf),
            Self::TrackStatus(m) => m.encode(buf),
        }
    }

    pub fn decode_frame(data: &[u8]) -> Result<(Self, usize), MoqError> {
        let frame = read_message_frame(data)?;
        let msg = match frame.msg_type {
            MSG_SUBSCRIBE => Self::Subscribe(Subscribe::decode_body(frame.body)?),
            MSG_SUBSCRIBE_OK => Self::SubscribeOk(SubscribeOk::decode_body(frame.body)?),
            MSG_REQUEST_UPDATE => Self::RequestUpdate(RequestUpdate::decode_body(frame.body)?),
            MSG_PUBLISH_NAMESPACE => {
                Self::PublishNamespace(PublishNamespace::decode_body(frame.body)?)
            }
            MSG_PUBLISH => Self::Publish(Publish::decode_body(frame.body)?),
            MSG_PUBLISH_OK => Self::PublishOk(PublishOk::decode_body(frame.body)?),
            MSG_PUBLISH_DONE => Self::PublishDone(PublishDone::decode_body(frame.body)?),
            MSG_SUBSCRIBE_NAMESPACE => {
                Self::SubscribeNamespace(SubscribeNamespace::decode_body(frame.body)?)
            }
            MSG_NAMESPACE => Self::Namespace(Namespace::decode_body(frame.body)?),
            MSG_NAMESPACE_DONE => Self::NamespaceDone(NamespaceDone::decode_body(frame.body)?),
            MSG_REQUEST_OK => Self::RequestOk(RequestOk::decode_body(frame.body)?),
            MSG_REQUEST_ERROR => Self::RequestError(RequestError::decode_body(frame.body)?),
            MSG_TRACK_STATUS => Self::TrackStatus(TrackStatus::decode_body(frame.body)?),
            _ => {
                return Err(MoqError::protocol_violation(
                    "unexpected message type on request stream",
                ));
            }
        };
        Ok((msg, frame.consumed))
    }
}
