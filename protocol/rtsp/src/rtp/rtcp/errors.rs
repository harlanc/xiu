use bytesio::bytes_errors::{BytesReadError, BytesWriteError};
use std::fmt;

#[derive(Debug)]
pub struct RtcpError {
    pub value: RtcpErrorValue,
}

#[derive(Debug)]
pub enum RtcpErrorValue {
    BytesReadError(BytesReadError),
    BytesWriteError(BytesWriteError),
}

impl fmt::Display for RtcpErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
        }
    }
}

impl fmt::Display for RtcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for RtcpError {}

impl From<BytesReadError> for RtcpError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: RtcpErrorValue::BytesReadError(error),
        }
    }
}

impl From<BytesWriteError> for RtcpError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: RtcpErrorValue::BytesWriteError(error),
        }
    }
}
