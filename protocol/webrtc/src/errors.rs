use commonlib::errors::AuthError;
use thiserror::Error;
use xiu_core::hub::HubError;
use xiu_core::media::StreamKeyError;

#[derive(Debug, Error)]
pub enum WebRTCError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("utf8 error: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("webrtc error: {0}")]
    Rtc(#[from] rtc::shared::error::Error),
    #[error("rtp error: {0}")]
    Rtp(#[from] xrtp::RtpError),
    #[error("auth error: {0}")]
    Auth(#[from] AuthError),
    #[error("hub error: {0}")]
    Hub(#[from] HubError),
    #[error("invalid stream key: {0}")]
    StreamKey(#[from] StreamKeyError),
    #[error("stream not found")]
    StreamNotFound,
    #[error("bad webrtc request: {0}")]
    BadRequest(&'static str),
    #[error("unsupported webrtc request: {0}")]
    Unsupported(&'static str),
    #[error("cannot get local session description")]
    MissingLocalDescription,
}
