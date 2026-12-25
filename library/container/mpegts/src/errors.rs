use std::{fmt, io::Error};

#[derive(Debug)]
pub enum MpegTsErrorValue {
    IOError(Error),
    ProgramNumberExists,
    PmtCountExeceed,
    StreamCountExeceed,
    StreamNotFound,
}

impl fmt::Display for MpegTsErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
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
