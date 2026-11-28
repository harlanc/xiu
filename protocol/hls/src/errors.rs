use std::fmt;
use xmpegts::errors::MpegTsError;

#[derive(Debug)]
pub enum MediaError {
    MpegTs(MpegTsError),
    Io(std::io::Error),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MpegTs(e) => write!(f, "mpegts error: {e}"),
            Self::Io(e) => write!(f, "hls io error: {e}"),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<MpegTsError> for MediaError {
    fn from(e: MpegTsError) -> Self {
        Self::MpegTs(e)
    }
}

impl From<std::io::Error> for MediaError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
