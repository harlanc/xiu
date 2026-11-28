use std::{fmt, io};

#[derive(Debug)]
pub enum BytesReadErrorValue {
    NotEnoughBytes,
    EmptyStream,
    IO(io::Error),
    IndexOutofRange,
}

impl fmt::Display for BytesReadErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotEnoughBytes => f.write_str("not enough bytes to read"),
            Self::EmptyStream => f.write_str("empty stream"),
            Self::IO(e) => write!(f, "io error: {e}"),
            Self::IndexOutofRange => f.write_str("index out of range"),
        }
    }
}

#[derive(Debug)]
pub struct BytesReadError {
    pub value: BytesReadErrorValue,
}

impl From<BytesReadErrorValue> for BytesReadError {
    fn from(value: BytesReadErrorValue) -> Self {
        Self { value }
    }
}

impl From<io::Error> for BytesReadError {
    fn from(error: io::Error) -> Self {
        Self {
            value: BytesReadErrorValue::IO(error),
        }
    }
}

impl fmt::Display for BytesReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for BytesReadError {}

#[derive(Debug)]
pub enum BytesWriteErrorValue {
    IO(io::Error),
    Timeout,
    OutofIndex,
}

impl fmt::Display for BytesWriteErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IO(e) => write!(f, "io error: {e}"),
            Self::Timeout => f.write_str("write time out"),
            Self::OutofIndex => f.write_str("outof index"),
        }
    }
}

#[derive(Debug)]
pub struct BytesWriteError {
    pub value: BytesWriteErrorValue,
}

impl From<io::Error> for BytesWriteError {
    fn from(error: io::Error) -> Self {
        Self {
            value: BytesWriteErrorValue::IO(error),
        }
    }
}

impl fmt::Display for BytesWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for BytesWriteError {}
