use {
    crate::chunk::errors::PackError,
    std::fmt,
    xflv::amf0::errors::{Amf0ReadError, Amf0WriteError},
};

#[derive(Debug)]
pub struct NetConnectionError {
    pub value: NetConnectionErrorValue,
}

#[derive(Debug)]
pub enum NetConnectionErrorValue {
    Amf0WriteError(Amf0WriteError),
    Amf0ReadError(Amf0ReadError),
    PackError(PackError),
}

impl fmt::Display for NetConnectionErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Amf0WriteError(e) => write!(f, "amf0 write error: {e}"),
            Self::Amf0ReadError(e) => write!(f, "amf0 read error: {e}"),
            Self::PackError(e) => write!(f, "pack error: {e}"),
        }
    }
}

impl From<Amf0WriteError> for NetConnectionError {
    fn from(error: Amf0WriteError) -> Self {
        Self {
            value: NetConnectionErrorValue::Amf0WriteError(error),
        }
    }
}

impl From<Amf0ReadError> for NetConnectionError {
    fn from(error: Amf0ReadError) -> Self {
        Self {
            value: NetConnectionErrorValue::Amf0ReadError(error),
        }
    }
}

impl From<PackError> for NetConnectionError {
    fn from(error: PackError) -> Self {
        Self {
            value: NetConnectionErrorValue::PackError(error),
        }
    }
}

impl fmt::Display for NetConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for NetConnectionError {}
