use {
    std::{fmt, io::Error},
    tokio::sync::broadcast::error::RecvError,
};

#[derive(Debug)]
pub struct ClientError {
    pub value: PushClientErrorValue,
}

#[derive(Debug)]
pub enum PushClientErrorValue {
    ReceiveError(RecvError),
    SendError,
    IOError(Error),
}

impl fmt::Display for PushClientErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReceiveError(e) => write!(f, "receive error: {e}"),
            Self::SendError => f.write_str("send error"),
            Self::IOError(e) => write!(f, "io error: {e}"),
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for ClientError {}

impl From<Error> for ClientError {
    fn from(error: Error) -> Self {
        Self {
            value: PushClientErrorValue::IOError(error),
        }
    }
}

impl From<RecvError> for ClientError {
    fn from(error: RecvError) -> Self {
        Self {
            value: PushClientErrorValue::ReceiveError(error),
        }
    }
}
