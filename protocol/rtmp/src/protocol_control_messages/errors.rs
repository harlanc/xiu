use {
    bytesio::bytes_errors::{BytesReadError, BytesWriteError},
    std::{fmt, io},
};

#[derive(Debug)]
pub struct ControlMessagesError {
    pub value: ControlMessagesErrorValue,
}

#[derive(Debug)]
pub enum ControlMessagesErrorValue {
    BytesWriteError(BytesWriteError),
    Io(io::Error),
}

impl fmt::Display for ControlMessagesErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl From<BytesWriteError> for ControlMessagesError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: ControlMessagesErrorValue::BytesWriteError(error),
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
    BytesReadError(BytesReadError),
}

impl fmt::Display for ProtocolControlMessageReaderErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
        }
    }
}

impl From<BytesReadError> for ProtocolControlMessageReaderError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: ProtocolControlMessageReaderErrorValue::BytesReadError(error),
        }
    }
}

impl fmt::Display for ProtocolControlMessageReaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for ProtocolControlMessageReaderError {}
