use {crate::chunk::errors::PackError, std::fmt, xflv::amf0::errors::Amf0WriteError};

#[derive(Debug)]
pub struct NetStreamError {
    pub value: NetStreamErrorValue,
}

#[derive(Debug)]
pub enum NetStreamErrorValue {
    Amf0WriteError(Amf0WriteError),
    InvalidMaxChunkSize { chunk_size: usize },
    PackError(PackError),
}

impl fmt::Display for NetStreamErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Amf0WriteError(e) => write!(f, "amf0 write error: {e}"),
            Self::InvalidMaxChunkSize { chunk_size } => {
                write!(f, "invalid max chunk size: {chunk_size}")
            }
            Self::PackError(e) => write!(f, "pack error: {e}"),
        }
    }
}

impl From<Amf0WriteError> for NetStreamError {
    fn from(error: Amf0WriteError) -> Self {
        Self {
            value: NetStreamErrorValue::Amf0WriteError(error),
        }
    }
}

impl From<PackError> for NetStreamError {
    fn from(error: PackError) -> Self {
        Self {
            value: NetStreamErrorValue::PackError(error),
        }
    }
}

impl fmt::Display for NetStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for NetStreamError {}
