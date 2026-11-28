use {
    bytesio::bytes_errors::{BytesReadError, BytesWriteError},
    std::{fmt, io},
};

#[derive(Debug)]
pub enum UnpackErrorValue {
    BytesReadError(BytesReadError),
    UnknowReadState,
    EmptyChunks,
    CannotParse,
}

impl fmt::Display for UnpackErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::UnknowReadState => f.write_str("unknow read state"),
            Self::EmptyChunks => f.write_str("empty chunks"),
            Self::CannotParse => f.write_str("cannot parse"),
        }
    }
}

#[derive(Debug)]
pub struct UnpackError {
    pub value: UnpackErrorValue,
}

impl From<UnpackErrorValue> for UnpackError {
    fn from(value: UnpackErrorValue) -> Self {
        Self { value }
    }
}

impl From<BytesReadError> for UnpackError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: UnpackErrorValue::BytesReadError(error),
        }
    }
}

#[derive(Debug)]
pub enum PackErrorValue {
    NotExistHeader,
    UnknowReadState,
    BytesWriteError(BytesWriteError),
    Io(io::Error),
}

impl fmt::Display for PackErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotExistHeader => f.write_str("not exist header"),
            Self::UnknowReadState => f.write_str("unknow read state"),
            Self::BytesWriteError(e) => write!(f, "bytes writer error: {e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

#[derive(Debug)]
pub struct PackError {
    pub value: PackErrorValue,
}

impl From<PackErrorValue> for PackError {
    fn from(value: PackErrorValue) -> Self {
        Self { value }
    }
}

impl From<BytesWriteError> for PackError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: PackErrorValue::BytesWriteError(error),
        }
    }
}

impl From<io::Error> for PackError {
    fn from(error: io::Error) -> Self {
        Self {
            value: PackErrorValue::Io(error),
        }
    }
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for PackError {}

impl fmt::Display for UnpackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for UnpackError {}
