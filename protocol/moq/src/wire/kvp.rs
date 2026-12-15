//! Three distinct `moqt-22` Key-Value-Pair wire codecs and typed parameter helpers:
//! 1. **`SetupOptions` & `TrackProperties`**: NO count prefix, runs to end of message;
//!    ascending delta-encoded keys where even keys hold a bare `varint` and odd keys hold
//!    `[len(varint)][bytes]` (`len <= 65535`).
//! 2. **`MessageParameters`**: `count(varint)` prefix + ascending delta-encoded keys,
//!    where each known Parameter ID uses its own fixed wire representation (NO outer length
//!    on `u8`, `bool`, `varint`, `Location`, or `draft-22` `LocationFilter`).
//! 3. **`ObjectProperties`**: `byte_length(varint)` prefix bounding an inner parity-delta KVP block,
//!    allowing safe skipping of any unknown object extensions.

use bytes::{Bytes, BytesMut};

use crate::error::{MoqError, MoqtRequestErrorCode, MoqtSessionCode};
use crate::varint::{Decoder, Encoder};

pub const MAX_KVP_COUNT: usize = 64;
pub const MAX_KVP_VALUE_LEN: usize = u16::MAX as usize;
pub const MAX_OBJECT_PROPERTIES_LEN: usize = 64 * 1024;

// ---- SETUP Option IDs (draft-22 §9.1) ----
pub const SETUP_OPT_PATH: u64 = 0x01;
pub const SETUP_OPT_AUTHORIZATION_TOKEN: u64 = 0x03;
pub const SETUP_OPT_MAX_AUTH_TOKEN_CACHE_SIZE: u64 = 0x04;
pub const SETUP_OPT_AUTHORITY: u64 = 0x05;
pub const SETUP_OPT_IMPLEMENTATION: u64 = 0x07;
pub const SETUP_OPT_MAX_REQUEST_UPDATES: u64 = 0x08;
pub const SETUP_OPT_SOLICIT: u64 = 0x40B5A;
pub const SETUP_OPT_HIDDEN: u64 = 0x40B5C;
pub const SETUP_OPT_ACTIVE_COUNT: u64 = 0x40B64;

// ---- Message Parameter IDs (draft-22 §9.2) ----
pub const PARAM_DELIVERY_TIMEOUT: u64 = 0x02;
pub const PARAM_AUTHORIZATION_TOKEN: u64 = 0x03;
pub const PARAM_RENDEZVOUS_TIMEOUT: u64 = 0x04;
pub const PARAM_SUBGROUP_DELIVERY_TIMEOUT: u64 = 0x06;
pub const PARAM_EXPIRES: u64 = 0x08;
pub const PARAM_LARGEST_OBJECT: u64 = 0x09;
pub const PARAM_FILL_TIMEOUT: u64 = 0x0A;
pub const PARAM_FORWARD: u64 = 0x10;
pub const PARAM_SUBSCRIBER_PRIORITY: u64 = 0x20;
pub const PARAM_LOCATION_FILTER: u64 = 0x21;
pub const PARAM_GROUP_ORDER: u64 = 0x22;
pub const PARAM_FILL_PARAMETERS: u64 = 0x23;
pub const PARAM_SUBGROUP_FILTER: u64 = 0x25;
pub const PARAM_OBJECT_ID_FILTER: u64 = 0x26;
pub const PARAM_PRIORITY_FILTER: u64 = 0x27;
pub const PARAM_OBJECT_PROPERTY_FILTER: u64 = 0x28;
pub const PARAM_TRACK_PROPERTY_FILTER: u64 = 0x29;
pub const PARAM_NEW_GROUP_REQUEST: u64 = 0x32;
pub const PARAM_INCLUDE_PROPERTIES: u64 = 0x35;
pub const PARAM_HIDDEN: u64 = 0x40B5E;
pub const PARAM_ACTIVE_COUNT: u64 = 0x40B66;

// ---- Track Property IDs (draft-22 §10.4) ----
pub const TRACK_PROP_MAX_CACHE_DURATION: u64 = 0x04;
pub const TRACK_PROP_IMMUTABLE: u64 = 0x0B;
pub const TRACK_PROP_DEFAULT_PUBLISHER_PRIORITY: u64 = 0x0E;
pub const TRACK_PROP_DEFAULT_PUBLISHER_GROUP_ORDER: u64 = 0x22;
pub const TRACK_PROP_DYNAMIC_GROUPS: u64 = 0x30;
pub const TRACK_PROP_TIMESCALE: u64 = 0x40B70;

// ---- Object Property IDs ----
pub const OBJ_PROP_PRIOR_GROUP_ID_GAP: u64 = 0x3C;
pub const OBJ_PROP_PRIOR_OBJECT_ID_GAP: u64 = 0x3E;
pub const OBJ_PROP_TIMESTAMP_TIE: u64 = 0x40B72;

// ---- AuthToken Alias Types (draft-22 §8.9) ----
const TOKEN_ALIAS_DELETE: u64 = 0x00;
const TOKEN_ALIAS_REGISTER: u64 = 0x01;
const TOKEN_ALIAS_USE_ALIAS: u64 = 0x02;
const TOKEN_ALIAS_USE_VALUE: u64 = 0x03;

/// Object coordinates `(group_id, object_id)`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Location {
    pub group: u64,
    pub object: u64,
}

impl Location {
    pub const fn new(group: u64, object: u64) -> Self {
        Self { group, object }
    }

    pub fn encode(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        w.write_varint(self.group)?;
        w.write_varint(self.object)?;
        Ok(())
    }

    pub fn decode(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        Ok(Self {
            group: r.read_varint()?,
            object: r.read_varint()?,
        })
    }
}

/// Subscription / publisher group delivery ordering (`0x01 = Ascending`, `0x02 = Descending`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum GroupOrder {
    Ascending = 0x01,
    Descending = 0x02,
}

impl GroupOrder {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::Ascending),
            0x02 => Some(Self::Descending),
            _ => None,
        }
    }

    pub fn decode_param(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        Self::from_u8(r.read_u8()?)
            .ok_or_else(|| MoqError::protocol_violation("invalid GroupOrder parameter byte"))
    }
}

/// Inclusive upper bound for `LocationFilter::AbsoluteRange`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EndLocation {
    pub group: u64,
    pub object: Option<u64>,
}

/// `draft-22` typed `LOCATION_FILTER` (`0x21`) parameter value (no outer byte-length prefix).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum LocationFilter {
    #[default]
    Unfiltered,
    NextObject,
    RelativeStart(u64),
    AbsoluteStart(Location),
    AbsoluteRange {
        start: Location,
        end: EndLocation,
    },
}

impl LocationFilter {
    const TYPE_NONE: u64 = 0x00;
    const TYPE_RELATIVE_START: u64 = 0x01;
    const TYPE_ABSOLUTE_START: u64 = 0x02;
    const TYPE_ABSOLUTE_GROUP_END: u64 = 0x03;
    const TYPE_ABSOLUTE_RANGE: u64 = 0x04;
    const TYPE_NEXT_OBJECT: u64 = 0x05;

    #[inline]
    pub const fn is_unfiltered(&self) -> bool {
        matches!(self, Self::Unfiltered)
    }

    pub fn encode_typed(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        match *self {
            Self::Unfiltered => {
                w.write_varint(Self::TYPE_NONE)?;
            }
            Self::NextObject => {
                w.write_varint(Self::TYPE_NEXT_OBJECT)?;
            }
            Self::RelativeStart(groups_back) => {
                w.write_varint(Self::TYPE_RELATIVE_START)?;
                w.write_varint(groups_back)?;
            }
            Self::AbsoluteStart(start) => {
                w.write_varint(Self::TYPE_ABSOLUTE_START)?;
                start.encode(w)?;
            }
            Self::AbsoluteRange { start, end } => {
                let delta = end
                    .group
                    .checked_sub(start.group)
                    .ok_or(MoqError::InvalidMessage(
                        "LocationFilter end.group < start.group",
                    ))?;
                match end.object {
                    None => {
                        w.write_varint(Self::TYPE_ABSOLUTE_GROUP_END)?;
                        start.encode(w)?;
                        w.write_varint(delta)?;
                    }
                    Some(end_obj) => {
                        w.write_varint(Self::TYPE_ABSOLUTE_RANGE)?;
                        start.encode(w)?;
                        w.write_varint(delta)?;
                        w.write_varint(end_obj)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn decode_typed(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        match r.read_varint()? {
            Self::TYPE_NONE => Ok(Self::Unfiltered),
            Self::TYPE_RELATIVE_START => Ok(Self::RelativeStart(r.read_varint()?)),
            Self::TYPE_ABSOLUTE_START => Ok(Self::AbsoluteStart(Location::decode(r)?)),
            kind @ (Self::TYPE_ABSOLUTE_GROUP_END | Self::TYPE_ABSOLUTE_RANGE) => {
                let start = Location::decode(r)?;
                let delta = r.read_varint()?;
                let end_group = start.group.checked_add(delta).ok_or_else(|| {
                    MoqError::protocol_violation("LocationFilter end_group overflow")
                })?;
                let end_obj = if kind == Self::TYPE_ABSOLUTE_RANGE {
                    Some(r.read_varint()?)
                } else {
                    None
                };
                Ok(Self::AbsoluteRange {
                    start,
                    end: EndLocation {
                        group: end_group,
                        object: end_obj,
                    },
                })
            }
            Self::TYPE_NEXT_OBJECT => Ok(Self::NextObject),
            _ => Err(MoqError::protocol_violation("unknown LocationFilter type")),
        }
    }
}

/// `draft-22` `FILL_PARAMETERS` (`0x23`) nested backfill scope (length-prefixed in `draft-22`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FillParameters {
    pub filter: Option<LocationFilter>,
    pub group_order: Option<GroupOrder>,
    pub has_range_filters: bool,
}

impl FillParameters {
    pub fn encode(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        let mut inner_buf = BytesMut::with_capacity(16);
        let mut inner = Encoder::new(&mut inner_buf);
        let count = u64::from(self.filter.is_some()) + u64::from(self.group_order.is_some());
        inner.write_varint(count)?;
        if let Some(filter) = self.filter {
            inner.write_varint(PARAM_LOCATION_FILTER)?;
            filter.encode_typed(&mut inner)?;
        }
        if let Some(order) = self.group_order {
            let key_delta = if self.filter.is_some() {
                PARAM_GROUP_ORDER - PARAM_LOCATION_FILTER
            } else {
                PARAM_GROUP_ORDER
            };
            inner.write_varint(key_delta)?;
            inner.write_u8(order.as_u8());
        }
        w.write_varint_bytes(&inner_buf)
    }

    pub fn decode(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        let raw = r.read_varint_bytes()?;
        let mut sub = Decoder::new(raw);
        let count = sub.read_varint().map_err(MoqError::complete_frame)?;
        if count > MAX_KVP_COUNT as u64 {
            return Err(MoqError::protocol_violation(
                "too many FILL_PARAMETERS entries",
            ));
        }

        let mut filter = None;
        let mut group_order = None;
        let mut has_range_filters = false;
        let mut prev_key = 0u64;

        for i in 0..count {
            let delta = sub.read_varint().map_err(MoqError::complete_frame)?;
            let key = if i == 0 {
                delta
            } else {
                prev_key
                    .checked_add(delta)
                    .ok_or_else(|| MoqError::protocol_violation("FILL_PARAMETERS key overflow"))?
            };
            prev_key = key;

            match key {
                PARAM_FILL_TIMEOUT => {
                    sub.read_varint().map_err(MoqError::complete_frame)?;
                }
                PARAM_SUBSCRIBER_PRIORITY => {
                    sub.read_u8().map_err(MoqError::complete_frame)?;
                }
                PARAM_LOCATION_FILTER => {
                    if filter.is_some() {
                        return Err(MoqError::protocol_violation(
                            "duplicate fill LOCATION_FILTER",
                        ));
                    }
                    filter = Some(
                        LocationFilter::decode_typed(&mut sub).map_err(MoqError::complete_frame)?,
                    );
                }
                PARAM_GROUP_ORDER => {
                    if group_order.is_some() {
                        return Err(MoqError::protocol_violation("duplicate fill GROUP_ORDER"));
                    }
                    group_order =
                        Some(GroupOrder::decode_param(&mut sub).map_err(MoqError::complete_frame)?);
                }
                PARAM_SUBGROUP_FILTER..=PARAM_OBJECT_PROPERTY_FILTER => {
                    has_range_filters = true;
                    sub.read_varint_bytes().map_err(MoqError::complete_frame)?;
                }
                _ => {
                    return Err(MoqError::protocol_violation(
                        "unsupported parameter inside FILL_PARAMETERS",
                    ));
                }
            }
        }

        if !sub.is_empty() {
            return Err(MoqError::protocol_violation(
                "trailing bytes in FILL_PARAMETERS",
            ));
        }

        Ok(Self {
            filter,
            group_order,
            has_range_filters,
        })
    }
}

/// `draft-22` §8.9 `AUTHORIZATION_TOKEN` credential payload.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthToken {
    pub kind: u64,
    pub value: Bytes,
}

impl std::fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AuthToken(kind={}, len={})", self.kind, self.value.len())
    }
}

impl AuthToken {
    pub const KIND_OUT_OF_BAND: u64 = 0x00;

    pub fn out_of_band(value: impl Into<Bytes>) -> Self {
        Self {
            kind: Self::KIND_OUT_OF_BAND,
            value: value.into(),
        }
    }

    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.value).ok()
    }

    pub fn encode_bytes(&self) -> Result<Bytes, MoqError> {
        let mut buf = BytesMut::with_capacity(8 + self.value.len());
        let mut enc = Encoder::new(&mut buf);
        enc.write_varint(TOKEN_ALIAS_USE_VALUE)?;
        enc.write_varint(self.kind)?;
        enc.write_slice(&self.value);
        Ok(buf.freeze())
    }

    pub fn decode_bytes(raw: &[u8], in_setup: bool) -> Result<Self, MoqError> {
        let mut dec = Decoder::new(raw);
        let alias_type = dec
            .read_varint()
            .map_err(|_| MoqError::kvp_formatting("truncated auth token alias type"))?;
        match alias_type {
            TOKEN_ALIAS_USE_VALUE => {}
            TOKEN_ALIAS_REGISTER => {
                dec.read_varint()
                    .map_err(|_| MoqError::kvp_formatting("truncated auth token alias"))?;
                if !in_setup {
                    dec.read_varint()
                        .map_err(|_| MoqError::kvp_formatting("truncated auth token kind"))?;
                    return Err(MoqError::Session {
                        code: MoqtSessionCode::AuthTokenCacheOverflow,
                        reason: "auth token registration exceeds zero cache size",
                    });
                }
            }
            TOKEN_ALIAS_DELETE | TOKEN_ALIAS_USE_ALIAS => {
                dec.read_varint()
                    .map_err(|_| MoqError::kvp_formatting("truncated auth token alias"))?;
                if !dec.is_empty() {
                    return Err(MoqError::kvp_formatting(
                        "trailing bytes in auth token alias reference",
                    ));
                }
                return if in_setup {
                    Err(MoqError::protocol_violation(
                        "auth token alias reference not allowed in SETUP",
                    ))
                } else {
                    Err(MoqError::Session {
                        code: MoqtSessionCode::UnknownAuthTokenAlias,
                        reason: "unknown auth token alias",
                    })
                };
            }
            _ => return Err(MoqError::kvp_formatting("unknown auth token alias type")),
        }

        let kind = dec
            .read_varint()
            .map_err(|_| MoqError::kvp_formatting("truncated auth token kind"))?;
        Ok(Self {
            kind,
            value: Bytes::copy_from_slice(dec.rest()),
        })
    }
}

/// Validates and collapses `0..N` `AUTHORIZATION_TOKEN` message parameters on a request.
pub fn collapse_request_tokens(tokens: Vec<AuthToken>) -> Result<Option<AuthToken>, MoqError> {
    for (i, token) in tokens.iter().enumerate() {
        if tokens[..i].contains(token) {
            return Err(MoqError::Request {
                code: MoqtRequestErrorCode::MalformedAuthToken,
                reason: "repeated identical AUTHORIZATION_TOKEN",
            });
        }
    }
    let mut iter = tokens.into_iter();
    match (iter.next(), iter.next()) {
        (tok, None) => Ok(tok),
        _ => Err(MoqError::Request {
            code: MoqtRequestErrorCode::NotSupported,
            reason: "multiple AUTHORIZATION_TOKEN parameters not supported",
        }),
    }
}

/// Parity-typed Key-Value-Pair value (even ID => `Int(u64)`, odd ID => `Bytes(Bytes)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvpValue {
    Int(u64),
    Bytes(Bytes),
}

/// Single entry in a parity-delta Key-Value-Pair block (`SetupOptions`, `TrackProperties`, `ObjectProperties`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvpEntry {
    pub id: u64,
    pub value: KvpValue,
}

impl KvpEntry {
    pub const fn int(id: u64, val: u64) -> Self {
        Self {
            id,
            value: KvpValue::Int(val),
        }
    }

    pub fn bytes(id: u64, val: impl Into<Bytes>) -> Self {
        Self {
            id,
            value: KvpValue::Bytes(val.into()),
        }
    }
}

/// Encodes parity-typed KVPs in ascending `id` delta order without any count or length prefix.
pub fn encode_parity_kvps(entries: &[KvpEntry], w: &mut Encoder<'_>) -> Result<(), MoqError> {
    if entries.len() > MAX_KVP_COUNT {
        return Err(MoqError::InvalidMessage("too many KVP entries"));
    }
    let mut sorted: Vec<&KvpEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        match (entry.id.is_multiple_of(2), &entry.value) {
            (true, KvpValue::Int(_)) => {}
            (false, KvpValue::Bytes(b)) if b.len() <= MAX_KVP_VALUE_LEN => {}
            (false, KvpValue::Bytes(b)) => return Err(MoqError::MessageTooLarge(b.len())),
            _ => {
                return Err(MoqError::InvalidMessage(
                    "KVP key parity does not match value variant",
                ));
            }
        }
        sorted.push(entry);
    }
    sorted.sort_by_key(|e| e.id);

    let mut prev_id = 0u64;
    for entry in sorted {
        w.write_varint(entry.id - prev_id)?;
        prev_id = entry.id;
        match &entry.value {
            KvpValue::Int(v) => {
                w.write_varint(*v)?;
            }
            KvpValue::Bytes(b) => {
                w.write_varint_bytes(b)?;
            }
        }
    }
    Ok(())
}

/// Decodes parity-typed KVPs until `r` is exhausted.
pub fn decode_parity_kvps(r: &mut Decoder<'_>) -> Result<Vec<KvpEntry>, MoqError> {
    let mut out = Vec::new();
    let mut prev_id = 0u64;
    let mut count = 0usize;

    while !r.is_empty() {
        if count >= MAX_KVP_COUNT {
            return Err(MoqError::kvp_formatting("too many KVP entries"));
        }
        let delta = r.read_varint().map_err(MoqError::complete_frame)?;
        let id = if count == 0 {
            delta
        } else {
            prev_id
                .checked_add(delta)
                .ok_or_else(|| MoqError::kvp_formatting("KVP delta key overflow"))?
        };
        prev_id = id;
        count += 1;

        let value = if id.is_multiple_of(2) {
            KvpValue::Int(r.read_varint().map_err(MoqError::complete_frame)?)
        } else {
            let bytes = r.read_varint_bytes().map_err(MoqError::complete_frame)?;
            if bytes.len() > MAX_KVP_VALUE_LEN {
                return Err(MoqError::kvp_formatting("KVP byte value exceeds 65535"));
            }
            KvpValue::Bytes(Bytes::copy_from_slice(bytes))
        };
        out.push(KvpEntry { id, value });
    }
    Ok(out)
}

fn is_known_singleton_setup_opt(id: u64) -> bool {
    matches!(
        id,
        SETUP_OPT_PATH
            | SETUP_OPT_AUTHORIZATION_TOKEN
            | SETUP_OPT_MAX_AUTH_TOKEN_CACHE_SIZE
            | SETUP_OPT_AUTHORITY
            | SETUP_OPT_IMPLEMENTATION
            | SETUP_OPT_MAX_REQUEST_UPDATES
    )
}

/// Form ①a: `SETUP` Options (no count prefix, runs to end of `SETUP` body).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupOptions {
    pub path: Option<String>,
    pub authority: Option<String>,
    pub implementation: Option<String>,
    pub authorization_token: Option<AuthToken>,
    pub max_auth_token_cache_size: Option<u64>,
    pub max_request_updates: Option<u64>,
    pub extra: Vec<KvpEntry>,
}

impl SetupOptions {
    pub fn encode(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        let mut entries = Vec::with_capacity(6 + self.extra.len());
        if let Some(path) = &self.path {
            entries.push(KvpEntry::bytes(
                SETUP_OPT_PATH,
                Bytes::copy_from_slice(path.as_bytes()),
            ));
        }
        if let Some(tok) = &self.authorization_token {
            entries.push(KvpEntry::bytes(
                SETUP_OPT_AUTHORIZATION_TOKEN,
                tok.encode_bytes()?,
            ));
        }
        if let Some(sz) = self.max_auth_token_cache_size {
            entries.push(KvpEntry::int(SETUP_OPT_MAX_AUTH_TOKEN_CACHE_SIZE, sz));
        }
        if let Some(auth) = &self.authority {
            entries.push(KvpEntry::bytes(
                SETUP_OPT_AUTHORITY,
                Bytes::copy_from_slice(auth.as_bytes()),
            ));
        }
        if let Some(imp) = &self.implementation {
            entries.push(KvpEntry::bytes(
                SETUP_OPT_IMPLEMENTATION,
                Bytes::copy_from_slice(imp.as_bytes()),
            ));
        }
        if let Some(max_upd) = self.max_request_updates {
            entries.push(KvpEntry::int(SETUP_OPT_MAX_REQUEST_UPDATES, max_upd));
        }
        entries.extend(self.extra.iter().cloned());
        encode_parity_kvps(&entries, w)
    }

    pub fn decode(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        let raw_entries = decode_parity_kvps(r)?;
        let mut opts = Self::default();
        let mut seen_known = [0u64; 6];
        let mut seen_len = 0usize;

        for entry in raw_entries {
            if is_known_singleton_setup_opt(entry.id) {
                if seen_known[..seen_len].contains(&entry.id) {
                    return Err(MoqError::kvp_formatting("duplicate known SETUP option"));
                }
                seen_known[seen_len] = entry.id;
                seen_len += 1;
            }

            match (entry.id, entry.value) {
                (SETUP_OPT_PATH, KvpValue::Bytes(b)) => {
                    opts.path = Some(
                        std::str::from_utf8(&b)
                            .map_err(|_| MoqError::protocol_violation("non-UTF8 SETUP PATH"))?
                            .to_owned(),
                    );
                }
                (SETUP_OPT_AUTHORIZATION_TOKEN, KvpValue::Bytes(b)) => {
                    opts.authorization_token = Some(AuthToken::decode_bytes(&b, true)?);
                }
                (SETUP_OPT_MAX_AUTH_TOKEN_CACHE_SIZE, KvpValue::Int(v)) => {
                    opts.max_auth_token_cache_size = Some(v);
                }
                (SETUP_OPT_AUTHORITY, KvpValue::Bytes(b)) => {
                    opts.authority = Some(
                        std::str::from_utf8(&b)
                            .map_err(|_| MoqError::protocol_violation("non-UTF8 SETUP AUTHORITY"))?
                            .to_owned(),
                    );
                }
                (SETUP_OPT_IMPLEMENTATION, KvpValue::Bytes(b)) => {
                    opts.implementation = Some(
                        std::str::from_utf8(&b)
                            .map_err(|_| {
                                MoqError::protocol_violation("non-UTF8 SETUP IMPLEMENTATION")
                            })?
                            .to_owned(),
                    );
                }
                (SETUP_OPT_MAX_REQUEST_UPDATES, KvpValue::Int(v)) => {
                    opts.max_request_updates = Some(v);
                }
                (id, value) => opts.extra.push(KvpEntry { id, value }),
            }
        }
        Ok(opts)
    }
}

/// Form ①b: `TrackProperties` carried at the tail of `SUBSCRIBE_OK`, `PUBLISH`, and `TRACK_STATUS_OK`.
/// Has NO count prefix and NO outer byte length — runs until the end of the `u16`-framed message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackProperties {
    pub max_cache_duration_ms: Option<u64>,
    pub publisher_priority: Option<u8>,
    pub group_order: Option<GroupOrder>,
    pub dynamic_groups: Option<bool>,
    pub timescale: Option<u64>,
    pub extra: Vec<KvpEntry>,
}

impl TrackProperties {
    pub fn is_empty(&self) -> bool {
        self.max_cache_duration_ms.is_none()
            && self.publisher_priority.is_none()
            && self.group_order.is_none()
            && self.dynamic_groups.is_none()
            && self.timescale.is_none()
            && self.extra.is_empty()
    }

    pub fn encode(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        let mut entries = Vec::with_capacity(5 + self.extra.len());
        if let Some(ms) = self.max_cache_duration_ms {
            entries.push(KvpEntry::int(TRACK_PROP_MAX_CACHE_DURATION, ms));
        }
        if let Some(prio) = self.publisher_priority {
            entries.push(KvpEntry::int(
                TRACK_PROP_DEFAULT_PUBLISHER_PRIORITY,
                u64::from(prio),
            ));
        }
        if let Some(order) = self.group_order {
            entries.push(KvpEntry::int(
                TRACK_PROP_DEFAULT_PUBLISHER_GROUP_ORDER,
                u64::from(order.as_u8()),
            ));
        }
        if let Some(dyn_grp) = self.dynamic_groups {
            if dyn_grp {
                entries.push(KvpEntry::int(TRACK_PROP_DYNAMIC_GROUPS, 1));
            }
        }
        if let Some(ts) = self.timescale {
            entries.push(KvpEntry::int(TRACK_PROP_TIMESCALE, ts));
        }
        entries.extend(self.extra.iter().cloned());
        encode_parity_kvps(&entries, w)
    }

    pub fn decode(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        let raw_entries = decode_parity_kvps(r)?;
        let mut props = Self::default();
        for entry in raw_entries {
            match (entry.id, entry.value) {
                (TRACK_PROP_MAX_CACHE_DURATION, KvpValue::Int(v)) => {
                    if props.max_cache_duration_ms.replace(v).is_some() {
                        return Err(MoqError::protocol_violation(
                            "duplicate MAX_CACHE_DURATION track property",
                        ));
                    }
                }
                (TRACK_PROP_DEFAULT_PUBLISHER_PRIORITY, KvpValue::Int(v)) => {
                    let p = u8::try_from(v).map_err(|_| {
                        MoqError::protocol_violation("DEFAULT_PUBLISHER_PRIORITY > 255")
                    })?;
                    if props.publisher_priority.replace(p).is_some() {
                        return Err(MoqError::protocol_violation(
                            "duplicate DEFAULT_PUBLISHER_PRIORITY",
                        ));
                    }
                }
                (TRACK_PROP_DEFAULT_PUBLISHER_GROUP_ORDER, KvpValue::Int(v)) => {
                    let order = u8::try_from(v)
                        .ok()
                        .and_then(GroupOrder::from_u8)
                        .ok_or_else(|| {
                            MoqError::protocol_violation("invalid DEFAULT_PUBLISHER_GROUP_ORDER")
                        })?;
                    if props.group_order.replace(order).is_some() {
                        return Err(MoqError::protocol_violation(
                            "duplicate DEFAULT_PUBLISHER_GROUP_ORDER",
                        ));
                    }
                }
                (TRACK_PROP_DYNAMIC_GROUPS, KvpValue::Int(v)) => {
                    let b = match v {
                        0 => false,
                        1 => true,
                        _ => {
                            return Err(MoqError::protocol_violation(
                                "DYNAMIC_GROUPS must be 0 or 1",
                            ));
                        }
                    };
                    if props.dynamic_groups.replace(b).is_some() {
                        return Err(MoqError::protocol_violation("duplicate DYNAMIC_GROUPS"));
                    }
                }
                (TRACK_PROP_TIMESCALE, KvpValue::Int(v)) => {
                    if props.timescale.is_some() {
                        return Err(MoqError::protocol_violation("duplicate TIMESCALE"));
                    }
                    if v > 0 {
                        props.timescale = Some(v);
                    }
                }
                (id, value) => props.extra.push(KvpEntry { id, value }),
            }
        }
        Ok(props)
    }
}

/// Form ②: Typed `MessageParameters` entry for deterministic sorted delta encoding.
#[derive(Clone, Debug)]
pub enum TypedMessageParam {
    Varint(u64, u64),
    U8(u64, u8),
    Bool(u64, bool),
    Bytes(u64, Bytes),
    Location(u64, Location),
    Filter(u64, LocationFilter),
    Fill(u64, FillParameters),
}

impl TypedMessageParam {
    #[inline]
    pub const fn key(&self) -> u64 {
        match *self {
            Self::Varint(k, _)
            | Self::U8(k, _)
            | Self::Bool(k, _)
            | Self::Bytes(k, _)
            | Self::Location(k, _)
            | Self::Filter(k, _)
            | Self::Fill(k, _) => k,
        }
    }

    pub fn encode_value(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        match self {
            Self::Varint(_, v) => {
                w.write_varint(*v)?;
            }
            Self::U8(_, v) => w.write_u8(*v),
            Self::Bool(_, v) => w.write_bool(*v),
            Self::Bytes(_, b) => w.write_varint_bytes(b)?,
            Self::Location(_, loc) => loc.encode(w)?,
            Self::Filter(_, flt) => flt.encode_typed(w)?,
            Self::Fill(_, fill) => fill.encode(w)?,
        }
        Ok(())
    }
}

/// Encodes Form ② `MessageParameters`: `[count(varint)]` + ascending delta keys + type-specific values.
pub fn encode_message_params(
    params: &mut [TypedMessageParam],
    w: &mut Encoder<'_>,
) -> Result<(), MoqError> {
    if params.len() > MAX_KVP_COUNT {
        return Err(MoqError::InvalidMessage("too many message parameters"));
    }
    params.sort_by_key(TypedMessageParam::key);
    w.write_varint(params.len() as u64)?;
    let mut prev_key = 0u64;
    for (i, param) in params.iter().enumerate() {
        let key = param.key();
        let delta = if i == 0 { key } else { key - prev_key };
        w.write_varint(delta)?;
        prev_key = key;
        param.encode_value(w)?;
    }
    Ok(())
}

/// Walks Form ② `MessageParameters` (`[count(varint)]` + delta keys), delegating each key to `visit`.
pub fn decode_message_params<'a, F>(r: &mut Decoder<'a>, mut visit: F) -> Result<(), MoqError>
where
    F: FnMut(u64, &mut Decoder<'a>) -> Result<(), MoqError>,
{
    let count = r.read_varint().map_err(MoqError::complete_frame)?;
    if count > MAX_KVP_COUNT as u64 {
        return Err(MoqError::protocol_violation(
            "too many message parameters (> 64)",
        ));
    }
    let mut prev_key = 0u64;
    for i in 0..count {
        let delta = r.read_varint().map_err(MoqError::complete_frame)?;
        let key = if i == 0 {
            delta
        } else {
            prev_key
                .checked_add(delta)
                .ok_or_else(|| MoqError::protocol_violation("message parameter key overflow"))?
        };
        prev_key = key;
        visit(key, r)?;
    }
    Ok(())
}

/// Form ③: `ObjectProperties` carried inside Subgroup Objects when `GroupFlags.has_extensions == true`.
/// Prefixed with `[ext_len (varint)]`, bounding an inner parity-delta KVP block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectProperties {
    pub prior_group_id_gap: Option<u64>,
    pub prior_object_id_gap: Option<u64>,
    pub timestamp_tie: Option<u64>,
    pub extra: Vec<KvpEntry>,
}

impl ObjectProperties {
    pub fn is_empty(&self) -> bool {
        self.prior_group_id_gap.is_none()
            && self.prior_object_id_gap.is_none()
            && self.timestamp_tie.is_none()
            && self.extra.is_empty()
    }

    pub fn encode(&self, w: &mut Encoder<'_>) -> Result<(), MoqError> {
        if self.is_empty() {
            w.write_varint(0)?;
            return Ok(());
        }
        let mut entries = Vec::with_capacity(3 + self.extra.len());
        if let Some(g) = self.prior_group_id_gap {
            entries.push(KvpEntry::int(OBJ_PROP_PRIOR_GROUP_ID_GAP, g));
        }
        if let Some(o) = self.prior_object_id_gap {
            entries.push(KvpEntry::int(OBJ_PROP_PRIOR_OBJECT_ID_GAP, o));
        }
        if let Some(t) = self.timestamp_tie {
            entries.push(KvpEntry::int(OBJ_PROP_TIMESTAMP_TIE, t));
        }
        entries.extend(self.extra.iter().cloned());

        let mut block = BytesMut::with_capacity(16);
        let mut block_enc = Encoder::new(&mut block);
        encode_parity_kvps(&entries, &mut block_enc)?;
        if block.len() > MAX_OBJECT_PROPERTIES_LEN {
            return Err(MoqError::MessageTooLarge(block.len()));
        }
        w.write_varint_bytes(&block)
    }

    /// Decodes `[ext_len (varint)] [ext_bytes]` from a Subgroup stream.
    /// Returns `Err(MoqError::UnexpectedEof)` if `ext_len` or its slice hasn't fully arrived yet,
    /// and `ProtocolViolation` if the inner bounded KVP block is malformed.
    pub fn decode(r: &mut Decoder<'_>) -> Result<Self, MoqError> {
        let raw_len = r.read_varint()?;
        let ext_len = usize::try_from(raw_len)
            .map_err(|_| MoqError::protocol_violation("object properties length overflow"))?;
        if ext_len > MAX_OBJECT_PROPERTIES_LEN {
            return Err(MoqError::MessageTooLarge(ext_len));
        }
        let mut sub = r.read_sub(ext_len)?;
        if sub.is_empty() {
            return Ok(Self::default());
        }

        let raw_entries = decode_parity_kvps(&mut sub)?;
        let mut props = Self::default();
        for entry in raw_entries {
            match (entry.id, entry.value) {
                (OBJ_PROP_PRIOR_GROUP_ID_GAP, KvpValue::Int(v)) => {
                    if props.prior_group_id_gap.replace(v).is_some() {
                        return Err(MoqError::protocol_violation("duplicate PRIOR_GROUP_ID_GAP"));
                    }
                }
                (OBJ_PROP_PRIOR_OBJECT_ID_GAP, KvpValue::Int(v)) => {
                    if props.prior_object_id_gap.replace(v).is_some() {
                        return Err(MoqError::protocol_violation(
                            "duplicate PRIOR_OBJECT_ID_GAP",
                        ));
                    }
                }
                (OBJ_PROP_TIMESTAMP_TIE, KvpValue::Int(v)) => {
                    if props.timestamp_tie.replace(v).is_some() {
                        return Err(MoqError::protocol_violation("duplicate TIMESTAMP_TIE"));
                    }
                }
                (id, value) => props.extra.push(KvpEntry { id, value }),
            }
        }
        Ok(props)
    }
}
