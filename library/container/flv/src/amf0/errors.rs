use {
    bytesio::bytes_errors::{BytesReadError, BytesWriteError},
    std::{fmt, io, string},
};

#[derive(Debug)]
pub enum Amf0ReadErrorValue {
    UnknownMarker { marker: u8 },
    StringParseError(string::FromUtf8Error),
    BytesReadError(BytesReadError),
    WrongType,
}

impl fmt::Display for Amf0ReadErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownMarker { marker } => write!(f, "Encountered unknown marker: {marker}"),
            Self::StringParseError(e) => write!(f, "parser string error: {e}"),
            Self::BytesReadError(e) => write!(f, "bytes read error :{e}"),
            Self::WrongType => f.write_str("wrong type"),
        }
    }
}

#[derive(Debug)]
pub struct Amf0ReadError {
    pub value: Amf0ReadErrorValue,
}

impl From<string::FromUtf8Error> for Amf0ReadError {
    fn from(error: string::FromUtf8Error) -> Self {
        Self {
            value: Amf0ReadErrorValue::StringParseError(error),
        }
    }
}

impl From<BytesReadError> for Amf0ReadError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: Amf0ReadErrorValue::BytesReadError(error),
        }
    }
}

#[derive(Debug)]
pub enum Amf0WriteErrorValue {
    NormalStringTooLong,
    BufferWriteError(io::Error),
    BytesWriteError(BytesWriteError),
}

impl fmt::Display for Amf0WriteErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NormalStringTooLong => f.write_str("normal string too long"),
            Self::BufferWriteError(e) => write!(f, "io error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
        }
    }
}

#[derive(Debug)]
pub struct Amf0WriteError {
    pub value: Amf0WriteErrorValue,
}

impl From<io::Error> for Amf0WriteError {
    fn from(error: io::Error) -> Self {
        Self {
            value: Amf0WriteErrorValue::BufferWriteError(error),
        }
    }
}

impl From<BytesWriteError> for Amf0WriteError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: Amf0WriteErrorValue::BytesWriteError(error),
        }
    }
}

impl fmt::Display for Amf0ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for Amf0ReadError {}

impl fmt::Display for Amf0WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for Amf0WriteError {}
