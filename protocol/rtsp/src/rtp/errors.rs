#![allow(non_local_definitions)]
use bytesio::bytes_errors::{BytesReadError, BytesWriteError};
use failure::{Backtrace, Fail};
use std::fmt;

#[derive(Debug)]
pub struct PackerError {
    pub value: PackerErrorValue,
}

#[derive(Debug, Fail)]
pub enum PackerErrorValue {
    #[fail(display = "bytes read error: {}", _0)]
    BytesReadError(BytesReadError),
    #[fail(display = "bytes write error: {}", _0)]
    BytesWriteError(#[cause] BytesWriteError),
    #[fail(display = "io error: {}", _0)]
    Io(#[cause] std::io::Error),
}

impl fmt::Display for PackerError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl Fail for PackerError {
    fn cause(&self) -> Option<&dyn Fail> {
        self.value.cause()
    }

    fn backtrace(&self) -> Option<&Backtrace> {
        self.value.backtrace()
    }
}

impl From<BytesReadError> for PackerError {
    fn from(error: BytesReadError) -> Self {
        Self { value: PackerErrorValue::BytesReadError(error) }
    }
}

impl From<BytesWriteError> for PackerError {
    fn from(error: BytesWriteError) -> Self {
        Self { value: PackerErrorValue::BytesWriteError(error) }
    }
}

impl From<std::io::Error> for PackerError {
    fn from(error: std::io::Error) -> Self {
        Self { value: PackerErrorValue::Io(error) }
    }
}

#[derive(Debug)]
pub struct UnPackerError {
    pub value: UnPackerErrorValue,
}

#[derive(Debug, Fail)]
pub enum UnPackerErrorValue {
    #[fail(display = "bytes read error: {}", _0)]
    BytesReadError(BytesReadError),
    #[fail(display = "bytes write error: {}", _0)]
    BytesWriteError(#[cause] BytesWriteError),
    #[fail(display = "malformed rtp packet: {}", _0)]
    MalformedPacket(&'static str),
}

impl fmt::Display for UnPackerError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl Fail for UnPackerError {
    fn cause(&self) -> Option<&dyn Fail> {
        self.value.cause()
    }

    fn backtrace(&self) -> Option<&Backtrace> {
        self.value.backtrace()
    }
}

impl From<BytesReadError> for UnPackerError {
    fn from(error: BytesReadError) -> Self {
        Self { value: UnPackerErrorValue::BytesReadError(error) }
    }
}

impl From<BytesWriteError> for UnPackerError {
    fn from(error: BytesWriteError) -> Self {
        Self { value: UnPackerErrorValue::BytesWriteError(error) }
    }
}

impl UnPackerError {
    pub fn malformed(msg: &'static str) -> Self {
        Self { value: UnPackerErrorValue::MalformedPacket(msg) }
    }
}
