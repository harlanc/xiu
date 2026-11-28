use {
    bytesio::bytes_errors::{BytesReadError, BytesWriteError},
    std::{fmt, io},
    xflv::amf0::errors::Amf0WriteError,
};

#[derive(Debug)]
pub struct EventMessagesError {
    pub value: EventMessagesErrorValue,
}

#[derive(Debug)]
pub enum EventMessagesErrorValue {
    Amf0WriteError(Amf0WriteError),
    BytesWriteError(BytesWriteError),
    BytesReadError(BytesReadError),
    Io(io::Error),
    UnknowEventMessageType,
}

impl fmt::Display for EventMessagesErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Amf0WriteError(e) => write!(f, "amf0 write error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::UnknowEventMessageType => f.write_str("unknow event message type"),
        }
    }
}

impl From<Amf0WriteError> for EventMessagesError {
    fn from(error: Amf0WriteError) -> Self {
        Self {
            value: EventMessagesErrorValue::Amf0WriteError(error),
        }
    }
}

impl From<BytesWriteError> for EventMessagesError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: EventMessagesErrorValue::BytesWriteError(error),
        }
    }
}

impl From<BytesReadError> for EventMessagesError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: EventMessagesErrorValue::BytesReadError(error),
        }
    }
}

impl From<io::Error> for EventMessagesError {
    fn from(error: io::Error) -> Self {
        Self {
            value: EventMessagesErrorValue::Io(error),
        }
    }
}

impl fmt::Display for EventMessagesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for EventMessagesError {}
