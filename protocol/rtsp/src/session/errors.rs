use crate::rtp::errors::{PackerError, UnPackerError};
use bytesio::bytes_errors::{BytesReadError, BytesWriteError};
use commonlib::errors::AuthError;
use std::fmt;
use std::io::Error;
use std::str::Utf8Error;
use xiu_core::hub::HubError;
use xiu_core::media::StreamKeyError;

#[derive(Debug)]
pub struct SessionError {
    pub value: SessionErrorValue,
}

#[derive(Debug)]
pub enum SessionErrorValue {
    BytesReadError(BytesReadError),
    BytesWriteError(BytesWriteError),
    Utf8Error(Utf8Error),
    UnPackerError(UnPackerError),
    PackerError(PackerError),
    AuthError(AuthError),
    IOError(Error),
    RtspResponseStatusError,
    Hub(String),
    StreamKey(String),
    Protocol(String),
}

impl fmt::Display for SessionErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::Utf8Error(e) => write!(f, "Utf8Error: {e}"),
            Self::UnPackerError(e) => write!(f, "UnPackerError: {e}"),
            Self::PackerError(e) => write!(f, "pack error: {e}"),
            Self::AuthError(e) => write!(f, "auth err: {e}"),
            Self::IOError(e) => write!(f, "io error: {e}"),
            Self::RtspResponseStatusError => f.write_str("RTSP response status error"),
            Self::Hub(s) => write!(f, "hub error: {s}"),
            Self::StreamKey(s) => write!(f, "invalid stream key: {s}"),
            Self::Protocol(s) => write!(f, "rtsp protocol error: {s}"),
        }
    }
}

impl SessionError {
    pub fn protocol(msg: impl Into<String>) -> Self {
        Self {
            value: SessionErrorValue::Protocol(msg.into()),
        }
    }
}

impl From<BytesReadError> for SessionError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: SessionErrorValue::BytesReadError(error),
        }
    }
}

impl From<BytesWriteError> for SessionError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: SessionErrorValue::BytesWriteError(error),
        }
    }
}

impl From<Utf8Error> for SessionError {
    fn from(error: Utf8Error) -> Self {
        Self {
            value: SessionErrorValue::Utf8Error(error),
        }
    }
}

impl From<PackerError> for SessionError {
    fn from(error: PackerError) -> Self {
        Self {
            value: SessionErrorValue::PackerError(error),
        }
    }
}

impl From<UnPackerError> for SessionError {
    fn from(error: UnPackerError) -> Self {
        Self {
            value: SessionErrorValue::UnPackerError(error),
        }
    }
}

impl From<AuthError> for SessionError {
    fn from(error: AuthError) -> Self {
        Self {
            value: SessionErrorValue::AuthError(error),
        }
    }
}

impl From<Error> for SessionError {
    fn from(error: Error) -> Self {
        Self {
            value: SessionErrorValue::IOError(error),
        }
    }
}

impl From<HubError> for SessionError {
    fn from(error: HubError) -> Self {
        Self {
            value: SessionErrorValue::Hub(error.to_string()),
        }
    }
}

impl From<StreamKeyError> for SessionError {
    fn from(error: StreamKeyError) -> Self {
        Self {
            value: SessionErrorValue::StreamKey(error.to_string()),
        }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for SessionError {}
