//! `moqt-22` Control unidirectional stream messages: `SETUP (0x2F00)` and `GOAWAY (0x10)`.

use bytes::BytesMut;

use crate::error::MoqError;
use crate::wire::kvp::SetupOptions;
use crate::wire::{
    decode_complete_body, read_message_frame, write_message_frame, MSG_GOAWAY, MSG_SETUP,
};

pub const MAX_GOAWAY_URI_LEN: usize = 8192;

/// Unified `moqt-22` `SETUP` message (`0x2F00`), sent as the first message on each peer's
/// unidirectional Control stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub options: SetupOptions,
}

impl Setup {
    pub fn with_implementation(implementation: impl Into<String>) -> Self {
        Self {
            options: SetupOptions {
                implementation: Some(implementation.into()),
                ..SetupOptions::default()
            },
        }
    }

    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        write_message_frame(buf, MSG_SETUP, |w| self.options.encode(w))
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            Ok(Self {
                options: SetupOptions::decode(r)?,
            })
        })
    }

    pub fn decode_frame(data: &[u8]) -> Result<(Self, usize), MoqError> {
        let frame = read_message_frame(data)?;
        if frame.msg_type != MSG_SETUP {
            return Err(MoqError::protocol_violation(
                "expected SETUP (0x2F00) on control stream",
            ));
        }
        Ok((Self::decode_body(frame.body)?, frame.consumed))
    }
}

/// `moqt-22` `GOAWAY` message (`0x10`), sent on the Control stream to gracefully drain a session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GoAway {
    pub new_session_uri: String,
    pub timeout_ms: u64,
}

impl GoAway {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        if self.new_session_uri.len() > MAX_GOAWAY_URI_LEN {
            return Err(MoqError::MessageTooLarge(self.new_session_uri.len()));
        }
        write_message_frame(buf, MSG_GOAWAY, |w| {
            w.write_varint_str(&self.new_session_uri)?;
            w.write_varint(self.timeout_ms)?;
            Ok(())
        })
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, MoqError> {
        decode_complete_body(body, |r| {
            let uri = r.read_varint_str()?;
            if uri.len() > MAX_GOAWAY_URI_LEN {
                return Err(MoqError::protocol_violation(
                    "GOAWAY new_session_uri exceeds 8192 bytes",
                ));
            }
            let timeout_ms = r.read_varint()?;
            Ok(Self {
                new_session_uri: uri.to_owned(),
                timeout_ms,
            })
        })
    }

    pub fn decode_frame(data: &[u8]) -> Result<(Self, usize), MoqError> {
        let frame = read_message_frame(data)?;
        if frame.msg_type != MSG_GOAWAY {
            return Err(MoqError::protocol_violation("expected GOAWAY (0x10)"));
        }
        Ok((Self::decode_body(frame.body)?, frame.consumed))
    }
}

/// Dispatched message arriving on a `moqt-22` unidirectional Control stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlMessage {
    Setup(Setup),
    GoAway(GoAway),
}

impl ControlMessage {
    pub fn encode(&self, buf: &mut BytesMut) -> Result<(), MoqError> {
        match self {
            Self::Setup(m) => m.encode(buf),
            Self::GoAway(m) => m.encode(buf),
        }
    }

    pub fn decode_frame(data: &[u8]) -> Result<(Self, usize), MoqError> {
        let frame = read_message_frame(data)?;
        let msg = match frame.msg_type {
            MSG_SETUP => Self::Setup(Setup::decode_body(frame.body)?),
            MSG_GOAWAY => Self::GoAway(GoAway::decode_body(frame.body)?),
            _ => {
                return Err(MoqError::protocol_violation(
                    "unexpected message type on control stream",
                ));
            }
        };
        Ok((msg, frame.consumed))
    }
}
