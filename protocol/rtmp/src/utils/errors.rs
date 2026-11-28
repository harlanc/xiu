use std::fmt;

#[derive(Debug)]
pub struct RtmpUrlParseError {
    pub value: RtmpUrlParseErrorValue,
}

#[derive(Debug)]
pub enum RtmpUrlParseErrorValue {
    Notvalid,
}

impl fmt::Display for RtmpUrlParseErrorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Notvalid => f.write_str("The url is not valid"),
        }
    }
}

impl fmt::Display for RtmpUrlParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl std::error::Error for RtmpUrlParseError {}
