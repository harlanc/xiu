use {
    bytes::TryGetError,
    std::{fmt, str::Utf8Error},
};

#[derive(Debug, PartialEq, Eq)]
pub enum Amf0ReadErrorValue {
    UnknownMarker { marker: u8 },
    StringParseError(Utf8Error),
    NotEnoughBytes,
    WrongType,
}

impl fmt::Display for Amf0ReadErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownMarker { marker } => write!(f, "Encountered unknown marker: {marker}"),
            Self::StringParseError(e) => write!(f, "parser string error: {e}"),
            Self::NotEnoughBytes => f.write_str("not enough bytes"),
            Self::WrongType => f.write_str("wrong type"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Amf0ReadError {
    pub value: Amf0ReadErrorValue,
}

impl From<Amf0ReadErrorValue> for Amf0ReadError {
    fn from(value: Amf0ReadErrorValue) -> Self {
        Self { value }
    }
}

impl From<Utf8Error> for Amf0ReadError {
    fn from(error: Utf8Error) -> Self {
        Self {
            value: Amf0ReadErrorValue::StringParseError(error),
        }
    }
}

impl From<TryGetError> for Amf0ReadError {
    fn from(_: TryGetError) -> Self {
        Self {
            value: Amf0ReadErrorValue::NotEnoughBytes,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Amf0WriteErrorValue {
    NormalStringTooLong,
}

impl fmt::Display for Amf0WriteErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NormalStringTooLong => f.write_str("normal string too long"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Amf0WriteError {
    pub value: Amf0WriteErrorValue,
}

impl From<Amf0WriteErrorValue> for Amf0WriteError {
    fn from(value: Amf0WriteErrorValue) -> Self {
        Self { value }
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
