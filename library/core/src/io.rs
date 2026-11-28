use bytes::Bytes;
use smallvec::SmallVec;
use std::io::IoSlice;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::media::{Rational, RtpTimestampExtender};

const MAX_BACKWARD_DRIFT_US: i64 = -2_500_000;
const MAX_FORWARD_JUMP_US: i64 = 10_000_000;
const JITTER_STEP_US: i64 = 1_000;

/// Lock-free input timestamp normalizer: extends 32-bit wrap-around and smooths discontinuities.
#[derive(Debug, Default, Clone)]
pub struct TimelineNormalizer {
    extender: RtpTimestampExtender,
    origin_ticks: Option<i64>,
    last_raw_us: Option<i64>,
    offset_us: i64,
    last_out_us: i64,
}

impl TimelineNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn normalize(&mut self, raw_ts: u32, clock_rate: u32) -> i64 {
        let rate = clock_rate.max(1);
        let extended = self.extender.extend(raw_ts);
        let origin = *self.origin_ticks.get_or_insert(extended);
        let raw_us = Rational::rescale(
            extended - origin,
            Rational { num: 1, den: rate },
            Rational::US,
        );

        if let Some(prev_raw) = self.last_raw_us {
            let delta = raw_us - prev_raw;
            if !(MAX_BACKWARD_DRIFT_US..=MAX_FORWARD_JUMP_US).contains(&delta) {
                self.offset_us = self.last_out_us + JITTER_STEP_US - raw_us;
            }
        }
        self.last_raw_us = Some(raw_us);
        let out = (raw_us + self.offset_us).max(0);
        if out > self.last_out_us {
            self.last_out_us = out;
        }
        out
    }

    /// Normalizes `raw_ts` into microseconds while clamping against backward jitter so `dts_us` is strictly non-decreasing.
    #[inline]
    pub fn normalize_monotonic(&mut self, raw_ts: u32, clock_rate: u32) -> i64 {
        let _ = self.normalize(raw_ts, clock_rate);
        self.last_out_us
    }
}

/// Zero-copy vectored packet queue (`writev`) for merged socket writes.
#[derive(Default)]
pub struct VectoredPacketQueue {
    chunks: SmallVec<[Bytes; 64]>,
    queued_bytes: usize,
}

impl VectoredPacketQueue {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn push(&mut self, chunk: Bytes) {
        if !chunk.is_empty() {
            self.queued_bytes += chunk.len();
            self.chunks.push(chunk);
        }
    }

    #[inline]
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.queued_bytes = 0;
    }

    pub async fn flush_vectored<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        timeout_dur: Duration,
    ) -> std::io::Result<usize> {
        if self.chunks.is_empty() {
            return Ok(0);
        }
        let total = self.queued_bytes;
        let chunks = &self.chunks;
        let fut = async {
            let mut idx = 0;
            let mut off = 0;
            while idx < chunks.len() {
                let mut iov: [IoSlice<'_>; 64] = [IoSlice::new(&[]); 64];
                let n_slices = (chunks.len() - idx).min(64);
                for (i, c) in chunks[idx..idx + n_slices].iter().enumerate() {
                    iov[i] = if i == 0 {
                        IoSlice::new(&c[off..])
                    } else {
                        IoSlice::new(c)
                    };
                }
                let written = writer.write_vectored(&iov[..n_slices]).await?;
                if written == 0 {
                    return Err(std::io::ErrorKind::WriteZero.into());
                }
                let mut rem = written;
                while rem > 0 && idx < chunks.len() {
                    let avail = chunks[idx].len() - off;
                    if rem >= avail {
                        rem -= avail;
                        idx += 1;
                        off = 0;
                    } else {
                        off += rem;
                        rem = 0;
                    }
                }
            }
            writer.flush().await?;
            Ok(total)
        };
        let res = tokio::time::timeout(timeout_dur, fut)
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timeout"))?;
        self.clear();
        res
    }
}
