#![allow(non_local_definitions)]
use crate::rtp::errors::{PackerError, UnPackerError};
use bytesio::bytes_errors::{BytesReadError, BytesWriteError};
use bytesio::bytesio_errors::BytesIOError;
use commonlib::errors::AuthError;
use failure::{Backtrace, Fail};
use std::fmt;
use std::io::Error;
use std::str::Utf8Error;
use xiu_core::hub::HubError;
use xiu_core::media::StreamKeyError;

#[derive(Debug)]
pub struct SessionError {
    pub value: SessionErrorValue,
}

#[derive(Debug, Fail)]
pub enum SessionErrorValue {
    #[fail(display = "net io error: {}", _0)]
    BytesIOError(#[cause] BytesIOError),
    #[fail(display = "bytes read error: {}", _0)]
    BytesReadError(#[cause] BytesReadError),
    #[fail(display = "bytes write error: {}", _0)]
    BytesWriteError(#[cause] BytesWriteError),
    #[fail(display = "Utf8Error: {}", _0)]
    Utf8Error(#[cause] Utf8Error),
    #[fail(display = "UnPackerError: {}", _0)]
    UnPackerError(#[cause] UnPackerError),
    #[fail(display = "pack error: {}", _0)]
    PackerError(#[cause] PackerError),
    #[fail(display = "auth err: {}", _0)]
    AuthError(#[cause] AuthError),
    #[fail(display = "io error: {}", _0)]
    IOError(#[cause] Error),
    #[fail(display = "RTSP response status error")]
    RtspResponseStatusError,
    #[fail(display = "hub error: {}", _0)]
    Hub(String),
    #[fail(display = "invalid stream key: {}", _0)]
    StreamKey(String),
    #[fail(display = "rtsp protocol error: {}", _0)]
    Protocol(String),
}

impl SessionError {
    pub fn protocol(msg: impl Into<String>) -> Self {
        Self { value: SessionErrorValue::Protocol(msg.into()) }
    }
}

impl From<BytesIOError> for SessionError {
    fn from(error: BytesIOError) -> Self {
        Self { value: SessionErrorValue::BytesIOError(error) }
    }
}

impl From<BytesReadError> for SessionError {
    fn from(error: BytesReadError) -> Self {
        Self { value: SessionErrorValue::BytesReadError(error) }
    }
}

impl From<BytesWriteError> for SessionError {
    fn from(error: BytesWriteError) -> Self {
        Self { value: SessionErrorValue::BytesWriteError(error) }
    }
}

impl From<Utf8Error> for SessionError {
    fn from(error: Utf8Error) -> Self {
        Self { value: SessionErrorValue::Utf8Error(error) }
    }
}

impl From<PackerError> for SessionError {
    fn from(error: PackerError) -> Self {
        Self { value: SessionErrorValue::PackerError(error) }
    }
}

impl From<UnPackerError> for SessionError {
    fn from(error: UnPackerError) -> Self {
        Self { value: SessionErrorValue::UnPackerError(error) }
    }
}

impl From<AuthError> for SessionError {
    fn from(error: AuthError) -> Self {
        Self { value: SessionErrorValue::AuthError(error) }
    }
}

impl From<Error> for SessionError {
    fn from(error: Error) -> Self {
        Self { value: SessionErrorValue::IOError(error) }
    }
}

impl From<HubError> for SessionError {
    fn from(error: HubError) -> Self {
        Self { value: SessionErrorValue::Hub(error.to_string()) }
    }
}

impl From<StreamKeyError> for SessionError {
    fn from(error: StreamKeyError) -> Self {
        Self { value: SessionErrorValue::StreamKey(error.to_string()) }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl Fail for SessionError {
    fn cause(&self) -> Option<&dyn Fail> {
        self.value.cause()
    }

    fn backtrace(&self) -> Option<&Backtrace> {
        self.value.backtrace()
    }
}
