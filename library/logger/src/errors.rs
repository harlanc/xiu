use std::fmt;

#[derive(Debug)]
pub struct LogError {
    pub value: LogErrorValue,
}

#[derive(Debug)]
pub enum LogErrorValue {
    IOError(std::io::Error),
}

impl fmt::Display for LogErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IOError(e) => write!(f, "write file error: {e}"),
        }
    }
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for LogError {}
