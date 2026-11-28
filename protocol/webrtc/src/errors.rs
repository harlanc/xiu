use commonlib::errors::AuthError;
use std::fmt;
use xiu_core::hub::HubError;
use xiu_core::media::StreamKeyError;

#[derive(Debug)]
pub enum WebRTCError {
    Io(std::io::Error),
    Utf8(std::str::Utf8Error),
    Rtc(webrtc::Error),
    RtcUtil(webrtc::util::Error),
    Sdp(webrtc::sdp::Error),
    Auth(AuthError),
    Hub(HubError),
    StreamKey(StreamKeyError),
    StreamNotFound,
    BadRequest(&'static str),
    Unsupported(&'static str),
    MissingLocalDescription,
}

impl fmt::Display for WebRTCError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Utf8(e) => write!(f, "utf8 error: {e}"),
            Self::Rtc(e) => write!(f, "webrtc error: {e}"),
            Self::RtcUtil(e) => write!(f, "webrtc util error: {e}"),
            Self::Sdp(e) => write!(f, "sdp error: {e}"),
            Self::Auth(e) => write!(f, "auth error: {e}"),
            Self::Hub(e) => write!(f, "hub error: {e}"),
            Self::StreamKey(e) => write!(f, "invalid stream key: {e}"),
            Self::StreamNotFound => f.write_str("stream not found"),
            Self::BadRequest(msg) => write!(f, "bad webrtc request: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported webrtc request: {msg}"),
            Self::MissingLocalDescription => f.write_str("cannot get local session description"),
        }
    }
}

impl std::error::Error for WebRTCError {}

impl From<std::io::Error> for WebRTCError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<std::str::Utf8Error> for WebRTCError {
    fn from(e: std::str::Utf8Error) -> Self {
        Self::Utf8(e)
    }
}

impl From<webrtc::Error> for WebRTCError {
    fn from(e: webrtc::Error) -> Self {
        Self::Rtc(e)
    }
}

impl From<webrtc::util::Error> for WebRTCError {
    fn from(e: webrtc::util::Error) -> Self {
        Self::RtcUtil(e)
    }
}

impl From<webrtc::sdp::Error> for WebRTCError {
    fn from(e: webrtc::sdp::Error) -> Self {
        Self::Sdp(e)
    }
}

impl From<AuthError> for WebRTCError {
    fn from(e: AuthError) -> Self {
        Self::Auth(e)
    }
}

impl From<HubError> for WebRTCError {
    fn from(e: HubError) -> Self {
        Self::Hub(e)
    }
}

impl From<StreamKeyError> for WebRTCError {
    fn from(e: StreamKeyError) -> Self {
        Self::StreamKey(e)
    }
}
