use {
    crate::{
        chunk::errors::{PackError, UnpackError},
        handshake::errors::HandshakeError,
        messages::errors::MessageError,
        netconnection::errors::NetConnectionError,
        netstream::errors::NetStreamError,
        protocol_control_messages::errors::ControlMessagesError,
        user_control_messages::errors::EventMessagesError,
    },
    bytesio::bytes_errors::BytesWriteError,
    commonlib::errors::AuthError,
    std::{fmt, io},
    xflv::amf0::errors::Amf0WriteError,
};

#[derive(Debug)]
pub struct SessionError {
    pub value: SessionErrorValue,
}

#[derive(Debug)]
pub enum SessionErrorValue {
    Amf0WriteError(Amf0WriteError),
    BytesWriteError(BytesWriteError),
    UnPackError(UnpackError),
    MessageError(MessageError),
    ControlMessagesError(ControlMessagesError),
    NetConnectionError(NetConnectionError),
    NetStreamError(NetStreamError),
    EventMessagesError(EventMessagesError),
    Io(io::Error),
    Timeout,
    PackError(PackError),
    HandshakeError(HandshakeError),
    Amf0ValueCountNotCorrect,
    Amf0ValueTypeNotCorrect,
    NoAppName,
    NoMediaDataReceived,
    Finish,
    PublishRejected(String),
    AuthError(AuthError),
}

impl fmt::Display for SessionErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Amf0WriteError(e) => write!(f, "amf0 write error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::UnPackError(e) => write!(f, "unpack error: {e}"),
            Self::MessageError(e) => write!(f, "message error: {e}"),
            Self::ControlMessagesError(e) => write!(f, "control message error: {e}"),
            Self::NetConnectionError(e) => write!(f, "net connection error: {e}"),
            Self::NetStreamError(e) => write!(f, "net stream error: {e}"),
            Self::EventMessagesError(e) => write!(f, "event messages error: {e}"),
            Self::Io(e) => write!(f, "net io error: {e}"),
            Self::Timeout => f.write_str("net io timeout"),
            Self::PackError(e) => write!(f, "pack error: {e}"),
            Self::HandshakeError(e) => write!(f, "handshake error: {e}"),
            Self::Amf0ValueCountNotCorrect => f.write_str("amf0 count not correct error"),
            Self::Amf0ValueTypeNotCorrect => f.write_str("amf0 value type not correct error"),
            Self::NoAppName => f.write_str("no app name error"),
            Self::NoMediaDataReceived => f.write_str("no media data can be received now."),
            Self::Finish => f.write_str("session is finished."),
            Self::PublishRejected(msg) => write!(f, "publish rejected: {msg}"),
            Self::AuthError(e) => write!(f, "Auth err: {e}"),
        }
    }
}

impl From<Amf0WriteError> for SessionError {
    fn from(error: Amf0WriteError) -> Self {
        Self {
            value: SessionErrorValue::Amf0WriteError(error),
        }
    }
}

impl From<BytesWriteError> for SessionError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: SessionErrorValue::BytesWriteError(error),
        }
    }
}

impl From<UnpackError> for SessionError {
    fn from(error: UnpackError) -> Self {
        Self {
            value: SessionErrorValue::UnPackError(error),
        }
    }
}

impl From<MessageError> for SessionError {
    fn from(error: MessageError) -> Self {
        Self {
            value: SessionErrorValue::MessageError(error),
        }
    }
}

impl From<ControlMessagesError> for SessionError {
    fn from(error: ControlMessagesError) -> Self {
        Self {
            value: SessionErrorValue::ControlMessagesError(error),
        }
    }
}

impl From<NetConnectionError> for SessionError {
    fn from(error: NetConnectionError) -> Self {
        Self {
            value: SessionErrorValue::NetConnectionError(error),
        }
    }
}

impl From<NetStreamError> for SessionError {
    fn from(error: NetStreamError) -> Self {
        Self {
            value: SessionErrorValue::NetStreamError(error),
        }
    }
}

impl From<EventMessagesError> for SessionError {
    fn from(error: EventMessagesError) -> Self {
        Self {
            value: SessionErrorValue::EventMessagesError(error),
        }
    }
}

impl From<io::Error> for SessionError {
    fn from(error: io::Error) -> Self {
        Self {
            value: SessionErrorValue::Io(error),
        }
    }
}

impl From<PackError> for SessionError {
    fn from(error: PackError) -> Self {
        Self {
            value: SessionErrorValue::PackError(error),
        }
    }
}

impl From<HandshakeError> for SessionError {
    fn from(error: HandshakeError) -> Self {
        Self {
            value: SessionErrorValue::HandshakeError(error),
        }
    }
}

impl From<AuthError> for SessionError {
    fn from(error: AuthError) -> Self {
        Self {
            value: SessionErrorValue::AuthError(error),
        }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for SessionError {}
