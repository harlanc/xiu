use {
    crate::{
        protocol_control_messages::errors::ProtocolControlMessageReaderError,
        user_control_messages::errors::EventMessagesError,
    },
    bytesio::bytes_errors::BytesReadError,
    std::fmt,
    xflv::amf0::errors::Amf0ReadError,
};

#[derive(Debug)]
pub enum MessageErrorValue {
    BytesReadError(BytesReadError),
    UnknowReadState,
    Amf0ReadError(Amf0ReadError),
    UnknowMessageType,
    ProtocolControlMessageReaderError(ProtocolControlMessageReaderError),
    EventMessagesError(EventMessagesError),
}

impl fmt::Display for MessageErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::UnknowReadState => f.write_str("unknow read state"),
            Self::Amf0ReadError(e) => write!(f, "amf0 read error: {e}"),
            Self::UnknowMessageType => f.write_str("unknown message type"),
            Self::ProtocolControlMessageReaderError(e) => {
                write!(f, "protocol control message read error: {e}")
            }
            Self::EventMessagesError(e) => write!(f, "user control message read error: {e}"),
        }
    }
}

#[derive(Debug)]
pub struct MessageError {
    pub value: MessageErrorValue,
}

impl From<MessageErrorValue> for MessageError {
    fn from(value: MessageErrorValue) -> Self {
        Self { value }
    }
}

impl From<BytesReadError> for MessageError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: MessageErrorValue::BytesReadError(error),
        }
    }
}

impl From<Amf0ReadError> for MessageError {
    fn from(error: Amf0ReadError) -> Self {
        Self {
            value: MessageErrorValue::Amf0ReadError(error),
        }
    }
}

impl From<ProtocolControlMessageReaderError> for MessageError {
    fn from(error: ProtocolControlMessageReaderError) -> Self {
        Self {
            value: MessageErrorValue::ProtocolControlMessageReaderError(error),
        }
    }
}

impl From<EventMessagesError> for MessageError {
    fn from(error: EventMessagesError) -> Self {
        Self {
            value: MessageErrorValue::EventMessagesError(error),
        }
    }
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for MessageError {}
