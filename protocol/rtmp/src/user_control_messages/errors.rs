use {
    bytes::TryGetError,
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
    NeedMoreData(TryGetError),
    Io(io::Error),
    UnknowEventMessageType,
}

impl fmt::Display for EventMessagesErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Amf0WriteError(e) => write!(f, "amf0 write error: {e}"),
            Self::NeedMoreData(e) => write!(f, "need more data: {e}"),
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

impl From<TryGetError> for EventMessagesError {
    fn from(error: TryGetError) -> Self {
        Self {
            value: EventMessagesErrorValue::NeedMoreData(error),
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
