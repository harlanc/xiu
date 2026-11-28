use super::bytes_errors::{BytesReadError, BytesWriteError};
use std::fmt;

#[derive(Debug)]
pub enum BitErrorValue {
    BytesReadError(BytesReadError),
    BytesWriteError(BytesWriteError),
    TooBig,
    CannotWrite8Bit,
    CannotReadByte,
}

impl fmt::Display for BitErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::TooBig => f.write_str("the size is bigger than 64"),
            Self::CannotWrite8Bit => f.write_str("cannot write the whole 8 bits"),
            Self::CannotReadByte => f.write_str("cannot read byte"),
        }
    }
}

#[derive(Debug)]
pub struct BitError {
    pub value: BitErrorValue,
}

impl From<BitErrorValue> for BitError {
    fn from(value: BitErrorValue) -> Self {
        Self { value }
    }
}

impl From<BytesReadError> for BitError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: BitErrorValue::BytesReadError(error),
        }
    }
}

impl From<BytesWriteError> for BitError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: BitErrorValue::BytesWriteError(error),
        }
    }
}

impl fmt::Display for BitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for BitError {}
