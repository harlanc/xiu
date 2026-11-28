use super::define;
use bytes::Bytes;
use std::time::SystemTime;
use xiu_core::media::{AudioCodecConfig, MediaFrame, VideoCodecConfig};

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

/// Strips any accidental leading Annex-B start code (`00 00 00 01` or `00 00 01`) in O(1) via `Bytes::slice`.
#[inline]
pub fn strip_annexb_prefix(nalu: Bytes) -> Bytes {
    if nalu.starts_with(&[0, 0, 0, 1]) {
        nalu.slice(4..)
    } else if nalu.starts_with(&[0, 0, 1]) {
        nalu.slice(3..)
    } else {
        nalu
    }
}

pub fn current_time() -> u64 {
    match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(result) => (result.as_nanos() / 1000) as u64,
        Err(_) => 0,
    }
}
