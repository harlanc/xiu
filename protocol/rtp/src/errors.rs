use thiserror::Error;

#[derive(Debug, Error)]
pub enum RtpError {
    #[error("rtp/rtcp wire error: {0}")]
    Wire(#[from] rtc_shared::error::Error),
    #[error("malformed rtp payload: {0}")]
    Malformed(&'static str),
}
