use thiserror::Error;

/// IETF `draft-ietf-moq-transport-22` session termination error codes (§12.1).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum MoqtSessionCode {
    NoError = 0x0,
    InternalError = 0x1,
    Unauthorized = 0x2,
    ProtocolViolation = 0x3,
    InvalidRequestId = 0x4,
    DuplicateTrackAlias = 0x5,
    KeyValueFormattingError = 0x6,
    TooManyRequests = 0x7,
    InvalidPath = 0x8,
    GoawayTimeout = 0x10,
    ControlMessageTimeout = 0x11,
    DataStreamTimeout = 0x12,
    AuthTokenCacheOverflow = 0x13,
    DuplicateAuthTokenAlias = 0x14,
    VersionNegotiationFailed = 0x15,
    MalformedAuthToken = 0x16,
    UnknownAuthTokenAlias = 0x17,
    ExpiredAuthToken = 0x18,
    InvalidAuthority = 0x19,
}

impl MoqtSessionCode {
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn from_u32(code: u32) -> Option<Self> {
        Some(match code {
            0x0 => Self::NoError,
            0x1 => Self::InternalError,
            0x2 => Self::Unauthorized,
            0x3 => Self::ProtocolViolation,
            0x4 => Self::InvalidRequestId,
            0x5 => Self::DuplicateTrackAlias,
            0x6 => Self::KeyValueFormattingError,
            0x7 => Self::TooManyRequests,
            0x8 => Self::InvalidPath,
            0x10 => Self::GoawayTimeout,
            0x11 => Self::ControlMessageTimeout,
            0x12 => Self::DataStreamTimeout,
            0x13 => Self::AuthTokenCacheOverflow,
            0x14 => Self::DuplicateAuthTokenAlias,
            0x15 => Self::VersionNegotiationFailed,
            0x16 => Self::MalformedAuthToken,
            0x17 => Self::UnknownAuthTokenAlias,
            0x18 => Self::ExpiredAuthToken,
            0x19 => Self::InvalidAuthority,
            _ => return None,
        })
    }
}

/// IETF `draft-ietf-moq-transport-22` `REQUEST_ERROR` codes (§12.3).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u64)]
pub enum MoqtRequestErrorCode {
    InternalError = 0x0,
    Unauthorized = 0x1,
    Timeout = 0x2,
    NotSupported = 0x3,
    MalformedAuthToken = 0x4,
    ExpiredAuthToken = 0x5,
    GoingAway = 0x6,
    ExcessiveLoad = 0x9,
    DoesNotExist = 0x10,
    InvalidRange = 0x11,
    MalformedTrack = 0x12,
    DuplicateSubscription = 0x19,
    Uninterested = 0x20,
    UnsupportedExtension = 0x33,
    InvalidFilter = 0x36,
}

impl MoqtRequestErrorCode {
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self as u64
    }

    pub const fn from_u64(code: u64) -> Option<Self> {
        Some(match code {
            0x0 => Self::InternalError,
            0x1 => Self::Unauthorized,
            0x2 => Self::Timeout,
            0x3 => Self::NotSupported,
            0x4 => Self::MalformedAuthToken,
            0x5 => Self::ExpiredAuthToken,
            0x6 => Self::GoingAway,
            0x9 => Self::ExcessiveLoad,
            0x10 => Self::DoesNotExist,
            0x11 => Self::InvalidRange,
            0x12 => Self::MalformedTrack,
            0x19 => Self::DuplicateSubscription,
            0x20 => Self::Uninterested,
            0x33 => Self::UnsupportedExtension,
            0x36 => Self::InvalidFilter,
            _ => return None,
        })
    }
}

/// IETF `draft-ietf-moq-transport-22` stream `RESET_STREAM` / `STOP_SENDING` codes (§12.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum MoqtStreamResetCode {
    InternalError = 0x0,
    Cancelled = 0x1,
    DeliveryTimeout = 0x2,
    SessionClosed = 0x3,
    GoingAway = 0x4,
    TooFarBehind = 0x5,
    ExpiredAuthToken = 0x7,
    MalformedTrack = 0x12,
}

impl MoqtStreamResetCode {
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Unified error type for `xmoq` Sans-IO codecs, containers, and session engines.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MoqError {
    #[error("unexpected end of buffer")]
    UnexpectedEof,

    #[error("varint {0} exceeds 62-bit QUIC varint maximum")]
    VarintOutOfRange(u64),

    #[error("message or block length {0} exceeds protocol maximum")]
    MessageTooLarge(usize),

    #[error("trailing {0} unexpected bytes in bounded frame")]
    TrailingBytes(usize),

    #[error("invalid UTF-8 string in wire field")]
    InvalidUtf8,

    #[error("MOQT session error ({code:?}): {reason}")]
    Session {
        code: MoqtSessionCode,
        reason: &'static str,
    },

    #[error("MOQT request error ({code:?}): {reason}")]
    Request {
        code: MoqtRequestErrorCode,
        reason: &'static str,
    },

    #[error("invalid MOQT wire message: {0}")]
    InvalidMessage(&'static str),

    #[error("MSF catalog error: {0}")]
    Msf(String),

    #[error("LOC container error: {0}")]
    Loc(&'static str),
}

impl MoqError {
    #[inline]
    pub const fn protocol_violation(reason: &'static str) -> Self {
        Self::Session {
            code: MoqtSessionCode::ProtocolViolation,
            reason,
        }
    }

    #[inline]
    pub const fn kvp_formatting(reason: &'static str) -> Self {
        Self::Session {
            code: MoqtSessionCode::KeyValueFormattingError,
            reason,
        }
    }

    /// Maps an `UnexpectedEof` encountered inside an already-delimited frame body
    /// into a `PROTOCOL_VIOLATION` session error.
    #[inline]
    pub fn complete_frame(self) -> Self {
        match self {
            Self::UnexpectedEof => Self::protocol_violation("truncated field inside framed body"),
            other => other,
        }
    }

    /// Returns the `MoqtSessionCode` to close the session with on fatal wire errors.
    pub const fn session_code(&self) -> MoqtSessionCode {
        match self {
            Self::Session { code, .. } => *code,
            Self::UnexpectedEof
            | Self::VarintOutOfRange(_)
            | Self::MessageTooLarge(_)
            | Self::TrailingBytes(_)
            | Self::InvalidUtf8
            | Self::InvalidMessage(_) => MoqtSessionCode::ProtocolViolation,
            Self::Request { .. } | Self::Msf(_) | Self::Loc(_) => MoqtSessionCode::InternalError,
        }
    }
}
