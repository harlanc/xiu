use super::define;
use std::time::SystemTime;
use xiu_core::media::{AudioCodecConfig, MediaFrame, VideoCodecConfig};

pub use xiu_codec::nalu::strip_annexb_prefix;

pub trait Unmarshal<T1, T2> {
    fn unmarshal(data: T1) -> T2
    where
        Self: Sized;
}

pub trait Marshal<T> {
    fn marshal(&self) -> T;
}

/// Output item emitted by zero-copy RTP depacketizers.
#[derive(Debug)]
pub enum UnpackedItem {
    VideoConfig(VideoCodecConfig),
    AudioConfig(AudioCodecConfig),
    Frame(MediaFrame),
}

#[inline]
pub(super) fn is_fu_start(fu_header: u8) -> bool {
    (fu_header & define::FU_START) != 0
}

#[inline]
pub(super) fn is_fu_end(fu_header: u8) -> bool {
    (fu_header & define::FU_END) != 0
}

pub fn current_time() -> u64 {
    match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(result) => (result.as_nanos() / 1000) as u64,
        Err(_) => 0,
    }
}
