use commonlib::errors::AuthError;
use std::fmt;
use std::io::Error;
use std::str::Utf8Error;
use xiu_core::hub::HubError;
use xiu_core::media::StreamKeyError;
use xrtp::RtpError;

#[derive(Debug)]
pub struct SessionError {
    pub value: SessionErrorValue,
}

#[derive(Debug)]
pub enum SessionErrorValue {
    Utf8Error(Utf8Error),
    RtpError(RtpError),
    AuthError(AuthError),
    IOError(Error),
    RtspResponseStatusError,
    Hub(String),
    StreamKey(String),
    Protocol(String),
}

impl fmt::Display for SessionErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Utf8Error(e) => write!(f, "Utf8Error: {e}"),
            Self::RtpError(e) => write!(f, "rtp error: {e}"),
            Self::AuthError(e) => write!(f, "auth err: {e}"),
            Self::IOError(e) => write!(f, "io error: {e}"),
            Self::RtspResponseStatusError => f.write_str("RTSP response status error"),
            Self::Hub(s) => write!(f, "hub error: {s}"),
            Self::StreamKey(s) => write!(f, "invalid stream key: {s}"),
            Self::Protocol(s) => write!(f, "rtsp protocol error: {s}"),
        }
    }
}

impl SessionError {
    pub fn protocol(msg: impl Into<String>) -> Self {
        Self {
            value: SessionErrorValue::Protocol(msg.into()),
        }
    }
}

impl From<Utf8Error> for SessionError {
    fn from(error: Utf8Error) -> Self {
        Self {
            value: SessionErrorValue::Utf8Error(error),
        }
    }
}

impl From<RtpError> for SessionError {
    fn from(error: RtpError) -> Self {
        Self {
            value: SessionErrorValue::RtpError(error),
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

impl From<Error> for SessionError {
    fn from(error: Error) -> Self {
        Self {
            value: SessionErrorValue::IOError(error),
        }
    }
}

impl From<HubError> for SessionError {
    fn from(error: HubError) -> Self {
        Self {
            value: SessionErrorValue::Hub(error.to_string()),
        }
    }
}

impl From<StreamKeyError> for SessionError {
    fn from(error: StreamKeyError) -> Self {
        Self {
            value: SessionErrorValue::StreamKey(error.to_string()),
        }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for SessionError {}
