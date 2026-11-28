use std::{fmt, io};
use xflv::amf0::errors::Amf0WriteError;

#[derive(Debug)]
pub enum HttpFlvError {
    Io(io::Error),
    Amf0Write(Amf0WriteError),
    InvalidRequest(&'static str),
}

impl fmt::Display for HttpFlvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Amf0Write(err) => write!(f, "amf0 write error: {err}"),
            Self::InvalidRequest(msg) => write!(f, "invalid http-flv request: {msg}"),
        }
    }
}

impl std::error::Error for HttpFlvError {}

impl From<io::Error> for HttpFlvError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<Amf0WriteError> for HttpFlvError {
    fn from(err: Amf0WriteError) -> Self {
        Self::Amf0Write(err)
    }
}
