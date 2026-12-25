use {
    bytes::TryGetError,
    std::{fmt, io},
};

#[derive(Debug)]
pub enum UnpackErrorValue {
    NeedMoreData(TryGetError),
    UnknowReadState,
    EmptyChunks,
    CannotParse,
}

impl fmt::Display for UnpackErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeedMoreData(e) => write!(f, "need more data: {e}"),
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

impl From<TryGetError> for UnpackError {
    fn from(error: TryGetError) -> Self {
        Self {
            value: UnpackErrorValue::NeedMoreData(error),
        }
    }
}

#[derive(Debug)]
pub enum PackErrorValue {
    NotExistHeader,
    UnknowReadState,
    Io(io::Error),
}

impl fmt::Display for PackErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotExistHeader => f.write_str("not exist header"),
            Self::UnknowReadState => f.write_str("unknow read state"),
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
