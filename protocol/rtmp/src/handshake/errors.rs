use {
    bytesio::bytes_errors::{BytesReadError, BytesWriteError},
    std::{fmt, io::Error, time::SystemTimeError},
};

#[derive(Debug)]
pub enum HandshakeErrorValue {
    BytesReadError(BytesReadError),
    BytesWriteError(BytesWriteError),
    SysTimeError(SystemTimeError),
    DigestError(DigestError),
    DigestNotFound,
    S0VersionNotCorrect,
    IOError(Error),
}

impl fmt::Display for HandshakeErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::SysTimeError(e) => write!(f, "system time error: {e}"),
            Self::DigestError(e) => write!(f, "digest error: {e}"),
            Self::DigestNotFound => f.write_str("Digest not found error"),
            Self::S0VersionNotCorrect => f.write_str("s0 version not correct error"),
            Self::IOError(e) => write!(f, "io error: {e}"),
        }
    }
}

impl From<Error> for HandshakeError {
    fn from(error: Error) -> Self {
        Self {
            value: HandshakeErrorValue::IOError(error),
        }
    }
}

#[derive(Debug)]
pub struct HandshakeError {
    pub value: HandshakeErrorValue,
}

impl From<HandshakeErrorValue> for HandshakeError {
    fn from(value: HandshakeErrorValue) -> Self {
        Self { value }
    }
}

impl From<BytesReadError> for HandshakeError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: HandshakeErrorValue::BytesReadError(error),
        }
    }
}

impl From<BytesWriteError> for HandshakeError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: HandshakeErrorValue::BytesWriteError(error),
        }
    }
}

impl From<SystemTimeError> for HandshakeError {
    fn from(error: SystemTimeError) -> Self {
        Self {
            value: HandshakeErrorValue::SysTimeError(error),
        }
    }
}

impl From<DigestError> for HandshakeError {
    fn from(error: DigestError) -> Self {
        Self {
            value: HandshakeErrorValue::DigestError(error),
        }
    }
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for HandshakeError {}

#[derive(Debug)]
pub struct DigestError {
    pub value: DigestErrorValue,
}

#[derive(Debug)]
pub enum DigestErrorValue {
    BytesReadError(BytesReadError),
    DigestLengthNotCorrect,
    CannotGenerate,
    UnknowSchema,
}

impl fmt::Display for DigestErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::DigestLengthNotCorrect => f.write_str("digest length not correct"),
            Self::CannotGenerate => f.write_str("cannot generate digest"),
            Self::UnknowSchema => f.write_str("unknow schema"),
        }
    }
}

impl From<BytesReadError> for DigestError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: DigestErrorValue::BytesReadError(error),
        }
    }
}

impl fmt::Display for DigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for DigestError {}
