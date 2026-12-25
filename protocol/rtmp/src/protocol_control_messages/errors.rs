use {
    bytes::TryGetError,
    std::{fmt, io},
};

#[derive(Debug)]
pub struct ControlMessagesError {
    pub value: ControlMessagesErrorValue,
}

#[derive(Debug)]
pub enum ControlMessagesErrorValue {
    Io(io::Error),
}

impl fmt::Display for ControlMessagesErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl From<io::Error> for ControlMessagesError {
    fn from(error: io::Error) -> Self {
        Self {
            value: ControlMessagesErrorValue::Io(error),
        }
    }
}

impl fmt::Display for ControlMessagesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for ControlMessagesError {}

#[derive(Debug)]
pub struct ProtocolControlMessageReaderError {
    pub value: ProtocolControlMessageReaderErrorValue,
}

#[derive(Debug)]
pub enum ProtocolControlMessageReaderErrorValue {
    NeedMoreData(TryGetError),
}

impl fmt::Display for ProtocolControlMessageReaderErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeedMoreData(e) => write!(f, "need more data: {e}"),
        }
    }
}

impl From<TryGetError> for ProtocolControlMessageReaderError {
    fn from(error: TryGetError) -> Self {
        Self {
            value: ProtocolControlMessageReaderErrorValue::NeedMoreData(error),
        }
    }
}

impl fmt::Display for ProtocolControlMessageReaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for ProtocolControlMessageReaderError {}
