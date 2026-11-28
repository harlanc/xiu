use {
    bytesio::bytes_errors::{BytesReadError, BytesWriteError},
    std::{fmt, io::Error},
};

#[derive(Debug)]
pub enum MpegTsErrorValue {
    BytesReadError(BytesReadError),
    BytesWriteError(BytesWriteError),
    IOError(Error),
    ProgramNumberExists,
    PmtCountExeceed,
    StreamCountExeceed,
    StreamNotFound,
}

impl fmt::Display for MpegTsErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesReadError(e) => write!(f, "bytes read error: {e}"),
            Self::BytesWriteError(e) => write!(f, "bytes write error: {e}"),
            Self::IOError(e) => write!(f, "io error: {e}"),
            Self::ProgramNumberExists => f.write_str("program number exists"),
            Self::PmtCountExeceed => f.write_str("pmt count execeed"),
            Self::StreamCountExeceed => f.write_str("stream count execeed"),
            Self::StreamNotFound => f.write_str("stream not found"),
        }
    }
}

#[derive(Debug)]
pub struct MpegTsError {
    pub value: MpegTsErrorValue,
}

impl From<BytesReadError> for MpegTsError {
    fn from(error: BytesReadError) -> Self {
        Self {
            value: MpegTsErrorValue::BytesReadError(error),
        }
    }
}

impl From<BytesWriteError> for MpegTsError {
    fn from(error: BytesWriteError) -> Self {
        Self {
            value: MpegTsErrorValue::BytesWriteError(error),
        }
    }
}

impl From<Error> for MpegTsError {
    fn from(error: Error) -> Self {
        Self {
            value: MpegTsErrorValue::IOError(error),
        }
    }
}

impl fmt::Display for MpegTsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for MpegTsError {}
