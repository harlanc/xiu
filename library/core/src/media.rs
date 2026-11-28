use bytes::Bytes;
use std::{fmt, sync::Arc};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StreamKeyError {
    InvalidFormat,
    InvalidSegment,
    InvalidCharacter,
}

impl fmt::Display for StreamKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat => {
                f.write_str("invalid stream path format, expected <app>/<stream>")
            }
            Self::InvalidSegment => f.write_str("invalid stream segment"),
            Self::InvalidCharacter => f.write_str("illegal character in stream key"),
        }
    }
}

impl std::error::Error for StreamKeyError {}

/// Protocol-agnostic stream identifier (`<app>/<stream>`) with path-traversal protection.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct StreamKey {
    app: Arc<str>,
    stream: Arc<str>,
}

impl StreamKey {
    pub fn new(app: &str, stream: &str) -> Result<Self, StreamKeyError> {
        Self::check_segment(app)?;
        Self::check_segment(stream)?;
        Ok(Self {
            app: Arc::from(app),
            stream: Arc::from(stream),
        })
    }

    pub fn from_path(path: &str) -> Result<Self, StreamKeyError> {
        let (app, stream) = path
            .trim_matches('/')
            .split_once('/')
            .ok_or(StreamKeyError::InvalidFormat)?;
        Self::new(app, stream)
    }

    fn check_segment(seg: &str) -> Result<(), StreamKeyError> {
        if seg.is_empty() || seg.len() > 255 || seg == "." || seg == ".." {
            return Err(StreamKeyError::InvalidSegment);
        }
        if seg.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '%')
        }) {
            return Err(StreamKeyError::InvalidCharacter);
        }
        Ok(())
    }

    #[inline]
    pub fn app(&self) -> &str {
        &self.app
    }

    #[inline]
    pub fn stream(&self) -> &str {
        &self.stream
    }
}

impl fmt::Display for StreamKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.app, self.stream)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeError {
    Overflow,
    ZeroClockRate,
}

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overflow => f.write_str("media timestamp overflow"),
            Self::ZeroClockRate => f.write_str("zero media clock rate"),
        }
    }
}

impl std::error::Error for TimeError {}

/// Exact rational timebase with i128 nearest-integer rounding (ties away from zero).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Rational {
    pub num: u32,
    pub den: u32,
}

impl Rational {
    pub const MS: Self = Self { num: 1, den: 1_000 };
    pub const MPEG_90K: Self = Self {
        num: 1,
        den: 90_000,
    };
    pub const OPUS_48K: Self = Self {
        num: 1,
        den: 48_000,
    };
    pub const US: Self = Self {
        num: 1,
        den: 1_000_000,
    };

    pub fn new(num: u32, den: u32) -> Result<Self, TimeError> {
        (num != 0 && den != 0)
            .then_some(Self { num, den })
            .ok_or(TimeError::ZeroClockRate)
    }

    #[inline]
    pub fn checked_rescale(val: i64, from: Self, to: Self) -> Result<i64, TimeError> {
        if from.num == 0 || from.den == 0 || to.num == 0 || to.den == 0 {
            return Err(TimeError::ZeroClockRate);
        }
        if from == to {
            return Ok(val);
        }
        let num = i128::from(val) * i128::from(from.num) * i128::from(to.den);
        let den = i128::from(from.den) * i128::from(to.num);
        let rounded = (num.abs() + den / 2) / den;
        let signed = if num.is_negative() { -rounded } else { rounded };
        i64::try_from(signed).map_err(|_| TimeError::Overflow)
    }

    #[inline]
    pub fn rescale(val: i64, from: Self, to: Self) -> i64 {
        Self::checked_rescale(val, from, to).unwrap_or(if val < 0 { i64::MIN } else { i64::MAX })
    }
}

/// Maps 32-bit wrapping RTP/RTMP timestamps onto a signed 64-bit timeline.
#[derive(Debug, Default, Clone)]
pub struct RtpTimestampExtender {
    highest: Option<i64>,
}

impl RtpTimestampExtender {
    pub fn extend(&mut self, raw: u32) -> i64 {
        let Some(highest) = self.highest else {
            let first = i64::from(raw);
            self.highest = Some(first);
            return first;
        };
        let extended = highest + i64::from(raw.wrapping_sub(highest as u32) as i32);
        if extended > highest {
            self.highest = Some(extended);
        }
        extended
    }
}

#[derive(Debug, Default, Clone)]
pub struct RtpMediaClock {
    extender: RtpTimestampExtender,
    origin: Option<i64>,
}

impl RtpMediaClock {
    pub fn milliseconds(&mut self, raw: u32, clock_rate: u32) -> Result<i64, TimeError> {
        self.convert(raw, clock_rate, Rational::MS)
    }

    pub fn microseconds(&mut self, raw: u32, clock_rate: u32) -> Result<i64, TimeError> {
        self.convert(raw, clock_rate, Rational::US)
    }

    fn convert(&mut self, raw: u32, clock_rate: u32, target: Rational) -> Result<i64, TimeError> {
        let base = Rational::new(1, clock_rate)?;
        let extended = self.extender.extend(raw);
        let origin = *self.origin.get_or_insert(extended);
        Rational::checked_rescale(extended - origin, base, target)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    Aac,
    Opus,
    Pcma,
    Pcmu,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoCodecConfig {
    H264 {
        sps: Bytes,
        pps: Bytes,
        width: u32,
        height: u32,
    },
    H265 {
        vps: Bytes,
        sps: Bytes,
        pps: Bytes,
        width: u32,
        height: u32,
    },
    Av1 {
        seq_header_obu: Bytes,
        raw_av1c: Bytes,
        width: u32,
        height: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioCodecConfig {
    Aac {
        asc: Bytes,
        sample_rate: u32,
        channels: u8,
    },
    Opus {
        sample_rate: u32,
        channels: u8,
    },
    G711 {
        is_alaw: bool,
        sample_rate: u32,
        channels: u8,
    },
}

pub type SharedFrame = Arc<MediaFrame>;

#[derive(Debug)]
pub struct MediaFrame {
    pub dts_us: i64,
    pub pts_us: i64,
    pub payload: FramePayload,
}

#[derive(Clone, Debug)]
pub enum FramePayload {
    Video {
        codec: VideoCodec,
        is_keyframe: bool,
        units: Arc<[Bytes]>,
        total_bytes: usize,
    },
    Audio {
        codec: AudioCodec,
        data: Bytes,
    },
    MetaData {
        properties: Arc<serde_json::Map<String, serde_json::Value>>,
    },
}

impl MediaFrame {
    #[inline]
    pub fn is_video_keyframe(&self) -> bool {
        matches!(
            self.payload,
            FramePayload::Video {
                is_keyframe: true,
                ..
            }
        )
    }

    #[inline]
    pub fn byte_len(&self) -> usize {
        match &self.payload {
            FramePayload::Video { total_bytes, .. } => *total_bytes,
            FramePayload::Audio { data, .. } => data.len(),
            FramePayload::MetaData { .. } => 0,
        }
    }
}
