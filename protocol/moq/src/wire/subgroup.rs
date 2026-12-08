//! `moqt-22` Subgroup unidirectional data stream codecs (`GroupHeader` `0x10..=0x7D`
//! and delta-ID `SubgroupObject` stream framing).

use bytes::{Bytes, BytesMut};

use crate::error::MoqError;
use crate::varint::{Decoder, Encoder};
use crate::wire::kvp::ObjectProperties;
use crate::wire::request::DEFAULT_SUBSCRIBER_PRIORITY;

/// Subgroup stream header flags encoded into the initial stream type varint (`0x10..=0x7D`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct GroupFlags {
    pub has_extensions: bool,
    pub has_subgroup_object: bool,
    pub has_subgroup: bool,
    pub has_end: bool,
    pub has_priority: bool,
    pub first_object: bool,
}

impl Default for GroupFlags {
    fn default() -> Self {
        Self::live_gop()
    }
}

impl GroupFlags {
    pub const START_WITH_PRIORITY: u64 = 0x10;
    pub const END_WITH_PRIORITY: u64 = 0x1D;
    pub const START_NO_PRIORITY: u64 = 0x30;
    pub const END_NO_PRIORITY: u64 = 0x3D;
    pub const FIRST_OBJECT_BIT: u64 = 0x40;

    /// Standard live GOP subgroup flags (`0x5C = 0x10 | 0x04 | 0x08 | 0x40`):
    /// explicit `subgroup_id`, `publisher_priority` present, stream `FIN` marks end-of-group,
    /// and starts from the subgroup's first object without per-object extension overhead.
    pub const fn live_gop() -> Self {
        Self {
            has_extensions: false,
            has_subgroup_object: false,
            has_subgroup: true,
            has_end: true,
            has_priority: true,
            first_object: true,
        }
    }

    pub fn to_stream_type(self) -> Result<u64, MoqError> {
        if self.has_subgroup && self.has_subgroup_object {
            return Err(MoqError::InvalidMessage(
                "GroupFlags cannot set both has_subgroup and has_subgroup_object",
            ));
        }
        let mut raw = if self.has_priority {
            Self::START_WITH_PRIORITY
        } else {
            Self::START_NO_PRIORITY
        };
        if self.has_extensions {
            raw |= 0x01;
        }
        if self.has_subgroup_object {
            raw |= 0x02;
        }
        if self.has_subgroup {
            raw |= 0x04;
        }
        if self.has_end {
            raw |= 0x08;
        }
        if self.first_object {
            raw |= Self::FIRST_OBJECT_BIT;
        }
        Ok(raw)
    }

    pub fn from_stream_type(raw: u64) -> Result<Self, MoqError> {
        let first_object = (raw & Self::FIRST_OBJECT_BIT) != 0;
        let stripped = raw & !Self::FIRST_OBJECT_BIT;

        let (has_priority, base) =
            if (Self::START_WITH_PRIORITY..=Self::END_WITH_PRIORITY).contains(&stripped) {
                (true, stripped)
            } else if (Self::START_NO_PRIORITY..=Self::END_NO_PRIORITY).contains(&stripped) {
                (
                    false,
                    stripped - (Self::START_NO_PRIORITY - Self::START_WITH_PRIORITY),
                )
            } else {
                return Err(MoqError::protocol_violation("unknown subgroup stream type"));
            };

        let has_extensions = (base & 0x01) != 0;
        let has_subgroup_object = (base & 0x02) != 0;
        let has_subgroup = (base & 0x04) != 0;
        let has_end = (base & 0x08) != 0;
        if has_subgroup && has_subgroup_object {
            return Err(MoqError::protocol_violation(
                "subgroup stream sets both has_subgroup and has_subgroup_object",
            ));
        }

        Ok(Self {
            has_extensions,
            has_subgroup_object,
            has_subgroup,
            has_end,
            has_priority,
            first_object,
        })
    }
}

/// Header written once at the start of each unidirectional Subgroup stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupHeader {
    pub track_alias: u64,
    pub group_id: u64,
    pub subgroup_id: u64,
    pub publisher_priority: u8,
    pub flags: GroupFlags,
}

impl GroupHeader {
    pub const fn live_gop(track_alias: u64, group_id: u64, publisher_priority: u8) -> Self {
        Self {
            track_alias,
            group_id,
            subgroup_id: 0,
            publisher_priority,
            flags: GroupFlags::live_gop(),
        }
    }

    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        if !self.flags.has_subgroup && self.subgroup_id != 0 {
            return Err(MoqError::InvalidMessage(
                "non-zero subgroup_id requires GroupFlags.has_subgroup = true",
            ));
        }
        let stream_type = self.flags.to_stream_type()?;
        let mut w = Encoder::new(buf);
        w.write_varint(stream_type)?;
        w.write_varint(self.track_alias)?;
        w.write_varint(self.group_id)?;
        if self.flags.has_subgroup {
            w.write_varint(self.subgroup_id)?;
        }
        if self.flags.has_priority {
            w.write_u8(self.publisher_priority);
        }
        Ok(())
    }

    /// Decodes a `GroupHeader` from the front of `data`, returning `(header, bytes_consumed)`.
    /// Returns `Err(MoqError::UnexpectedEof)` if more stream bytes are needed.
    pub fn decode(data: &[u8]) -> Result<(Self, usize), MoqError> {
        let mut r = Decoder::new(data);
        let flags = GroupFlags::from_stream_type(r.read_varint()?)?;
        let track_alias = r.read_varint()?;
        let group_id = r.read_varint()?;
        let subgroup_id = if flags.has_subgroup {
            r.read_varint()?
        } else {
            0
        };
        let publisher_priority = if flags.has_priority {
            r.read_u8()?
        } else {
            DEFAULT_SUBSCRIBER_PRIORITY
        };
        Ok((
            Self {
                track_alias,
                group_id,
                subgroup_id,
                publisher_priority,
                flags,
            },
            r.position(),
        ))
    }
}

/// `moqt-22` Object Status (`varint` following `payload_len == 0`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(u64)]
pub enum ObjectStatus {
    #[default]
    Normal = 0x00,
    EndOfGroup = 0x03,
    EndOfTrack = 0x04,
}

impl ObjectStatus {
    pub const fn as_u64(self) -> u64 {
        self as u64
    }

    pub const fn from_u64(v: u64) -> Option<Self> {
        match v {
            0x00 => Some(Self::Normal),
            0x03 => Some(Self::EndOfGroup),
            0x04 => Some(Self::EndOfTrack),
            _ => None,
        }
    }
}

/// Single Object within a Subgroup stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubgroupObject {
    pub object_id: u64,
    pub properties: ObjectProperties,
    pub status: ObjectStatus,
    pub payload: Bytes,
}

impl SubgroupObject {
    pub fn normal(object_id: u64, payload: impl Into<Bytes>) -> Self {
        Self {
            object_id,
            properties: ObjectProperties::default(),
            status: ObjectStatus::Normal,
            payload: payload.into(),
        }
    }

    pub fn status_marker(object_id: u64, status: ObjectStatus) -> Self {
        Self {
            object_id,
            properties: ObjectProperties::default(),
            status,
            payload: Bytes::new(),
        }
    }
}

/// Stateful incremental encoder for Objects on a single Subgroup stream.
#[derive(Clone, Debug)]
pub struct SubgroupWriter {
    flags: GroupFlags,
    prev_object_id: Option<u64>,
    ended: bool,
}

impl SubgroupWriter {
    pub const fn new(flags: GroupFlags) -> Self {
        Self {
            flags,
            prev_object_id: None,
            ended: false,
        }
    }

    pub fn encode_object(
        &mut self,
        obj: &SubgroupObject,
        buf: &mut BytesMut,
    ) -> Result<(), MoqError> {
        if self.ended {
            return Err(MoqError::InvalidMessage(
                "cannot encode object after EndOfGroup or EndOfTrack",
            ));
        }
        if !obj.payload.is_empty() && obj.status != ObjectStatus::Normal {
            return Err(MoqError::InvalidMessage(
                "non-empty object payload must have ObjectStatus::Normal",
            ));
        }
        if obj.status != ObjectStatus::Normal && !obj.properties.is_empty() {
            return Err(MoqError::InvalidMessage(
                "terminal status object must not carry object properties",
            ));
        }
        if !self.flags.has_extensions && !obj.properties.is_empty() {
            return Err(MoqError::InvalidMessage(
                "object properties require GroupFlags.has_extensions = true",
            ));
        }

        let id_delta = match self.prev_object_id {
            None => obj.object_id,
            Some(prev) => {
                let min_next = prev
                    .checked_add(1)
                    .ok_or(MoqError::InvalidMessage("object_id overflow"))?;
                obj.object_id
                    .checked_sub(min_next)
                    .ok_or(MoqError::InvalidMessage(
                        "object_id within subgroup must strictly increase",
                    ))?
            }
        };

        let start = buf.len();
        let res = (|| -> Result<(), MoqError> {
            let mut w = Encoder::new(buf);
            w.write_varint(id_delta)?;
            if self.flags.has_extensions {
                obj.properties.encode(&mut w)?;
            }
            w.write_varint(obj.payload.len() as u64)?;
            if obj.payload.is_empty() {
                w.write_varint(obj.status.as_u64())?;
            } else {
                w.write_slice(&obj.payload);
            }
            Ok(())
        })();

        if res.is_err() {
            buf.truncate(start);
            return res;
        }

        self.prev_object_id = Some(obj.object_id);
        if matches!(
            obj.status,
            ObjectStatus::EndOfGroup | ObjectStatus::EndOfTrack
        ) {
            self.ended = true;
        }
        Ok(())
    }
}

/// Stateful incremental zero-copy decoder for Objects on a single Subgroup stream.
/// Retry-safe: returning `Err(MoqError::UnexpectedEof)` leaves internal state untouched.
#[derive(Clone, Debug)]
pub struct SubgroupReader {
    flags: GroupFlags,
    prev_object_id: Option<u64>,
    ended: bool,
}

impl SubgroupReader {
    pub const fn new(flags: GroupFlags) -> Self {
        Self {
            flags,
            prev_object_id: None,
            ended: false,
        }
    }

    #[inline]
    pub const fn is_ended(&self) -> bool {
        self.ended
    }

    /// Decodes the next `SubgroupObject` from `data` using zero-copy `Bytes::slice` for payload.
    /// - Returns `Ok(None)` when `data` is empty (clean EOF at an object boundary).
    /// - Returns `Err(MoqError::UnexpectedEof)` if a partial object is buffered (without mutating state).
    pub fn decode_next(
        &mut self,
        data: &Bytes,
    ) -> Result<Option<(SubgroupObject, usize)>, MoqError> {
        if data.is_empty() {
            return Ok(None);
        }
        if self.ended {
            return Err(MoqError::InvalidMessage(
                "trailing bytes after subgroup EndOfGroup/EndOfTrack status",
            ));
        }

        let mut r = Decoder::new(data);
        let id_delta = r.read_varint()?;
        let object_id = match self.prev_object_id {
            None => id_delta,
            Some(prev) => prev
                .checked_add(id_delta)
                .and_then(|v| v.checked_add(1))
                .ok_or_else(|| MoqError::protocol_violation("subgroup object_id overflow"))?,
        };

        let properties = if self.flags.has_extensions {
            ObjectProperties::decode(&mut r)?
        } else {
            ObjectProperties::default()
        };

        let raw_payload_len = r.read_varint()?;
        let payload_len = usize::try_from(raw_payload_len)
            .map_err(|_| MoqError::protocol_violation("object payload length overflow"))?;

        let (status, payload) = if payload_len == 0 {
            let status_raw = r.read_varint()?;
            let status = ObjectStatus::from_u64(status_raw)
                .ok_or_else(|| MoqError::protocol_violation("unknown ObjectStatus"))?;
            if status != ObjectStatus::Normal && !properties.is_empty() {
                return Err(MoqError::protocol_violation(
                    "terminal status object must not carry properties",
                ));
            }
            (status, Bytes::new())
        } else {
            if r.remaining() < payload_len {
                return Err(MoqError::UnexpectedEof);
            }
            let start = r.position();
            let _ = r.read_slice(payload_len)?;
            (ObjectStatus::Normal, data.slice(start..start + payload_len))
        };

        self.prev_object_id = Some(object_id);
        if matches!(status, ObjectStatus::EndOfGroup | ObjectStatus::EndOfTrack) {
            self.ended = true;
        }

        Ok(Some((
            SubgroupObject {
                object_id,
                properties,
                status,
                payload,
            },
            r.position(),
        )))
    }
}
