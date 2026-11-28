use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayError {
    AlreadyExists(String),
    InvalidStreamKey(String),
    InvalidAddress(String),
    NotFound(String),
}

impl fmt::Display for RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists(id) => write!(f, "stream relay id '{id}' already exists"),
            Self::InvalidStreamKey(msg) => write!(f, "invalid stream key: {msg}"),
            Self::InvalidAddress(msg) => write!(f, "invalid server address: {msg}"),
            Self::NotFound(id) => write!(f, "stream relay id '{id}' not found"),
        }
    }
}

impl std::error::Error for RelayError {}
