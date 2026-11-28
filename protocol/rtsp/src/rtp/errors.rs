use bytesio::bytes_errors::{BytesReadError, BytesWriteError};
use std::fmt;

#[derive(Debug)]
pub struct PackerError {
    pub value: PackerErrorValue,
}

#[derive(Debug)]
pub enum PackerErrorValue {
    BytesReadError(BytesReadError),
    BytesWriteError(BytesWriteError),
    Io(std::io::Error),
}

impl fmt::Display for PackerErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl fmt::Display for PackerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for PackerError {}

impl From<BytesReadError> for PackerError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: PackerErrorValue::BytesReadError(error),
        }
    }
}

impl From<BytesWriteError> for PackerError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: PackerErrorValue::BytesWriteError(error),
        }
    }
}

impl From<std::io::Error> for PackerError {
    fn from(error: std::io::Error) -> Self {
        Self {
            value: PackerErrorValue::Io(error),
        }
    }
}

#[derive(Debug)]
pub struct UnPackerError {
    pub value: UnPackerErrorValue,
}

#[derive(Debug)]
pub enum UnPackerErrorValue {
    BytesReadError(BytesReadError),
    BytesWriteError(BytesWriteError),
    MalformedPacket(&'static str),
}

impl fmt::Display for UnPackerErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::MalformedPacket(msg) => write!(f, "malformed rtp packet: {msg}"),
        }
    }
}

impl fmt::Display for UnPackerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for UnPackerError {}

impl From<BytesReadError> for UnPackerError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: UnPackerErrorValue::BytesReadError(error),
        }
    }
}

impl From<BytesWriteError> for UnPackerError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: UnPackerErrorValue::BytesWriteError(error),
        }
    }
}

impl UnPackerError {
    pub fn malformed(msg: &'static str) -> Self {
        Self {
            value: UnPackerErrorValue::MalformedPacket(msg),
        }
    }
}
