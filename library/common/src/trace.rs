use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
pub const MAX_EXTERNAL_TRACE_ID_LEN: usize = 64;

/// Fixed-size stack-allocated 16-byte lowercase hexadecimal TraceId (zero heap allocation, `Copy`).
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct TraceId([u8; 16]);

/// Zero-heap-allocation span trace identifier supporting both internal 16-hex IDs and validated
/// upstream HTTP `x-trace-id` values (`1..=64` bytes in `[0-9a-zA-Z._-]`).
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct SpanTraceId {
    buf: [u8; MAX_EXTERNAL_TRACE_ID_LEN],
    len: u8,
}

impl TraceId {
    #[inline]
    pub fn next() -> Self {
        static SEED: OnceLock<u64> = OnceLock::new();
        static COUNTER: AtomicU64 = AtomicU64::new(1);

        let seed = *SEED.get_or_init(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9e37_79b9_7f4a_7c15);
            splitmix64(nanos ^ u64::from(std::process::id()))
        });
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mixed = splitmix64(seed.wrapping_add(seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)));

        let mut out = [0u8; 16];
        for (i, byte) in mixed.to_be_bytes().iter().enumerate() {
            out[i * 2] = HEX_LOWER[(byte >> 4) as usize];
            out[i * 2 + 1] = HEX_LOWER[(byte & 0x0f) as usize];
        }
        Self(out)
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("0000000000000000")
    }
}

impl fmt::Display for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl SpanTraceId {
    /// Extracts a validated trace ID from an upstream HTTP header (`x-trace-id` / `x-request-id`),
    /// strictly blocking CRLF log injection and oversized values. Only trim HTTP OWS (`' '` / `'\t'`);
    /// any string outside `1..=64` bytes or containing bytes outside `[0-9a-zA-Z._-]` is rejected
    /// in favor of a freshly generated 16-hex `TraceId`.
    #[inline]
    pub fn from_header_or_next(raw: Option<&str>) -> Self {
        if let Some(s) = raw.map(|v| v.trim_matches([' ', '\t'])) {
            let bytes = s.as_bytes();
            if !bytes.is_empty()
                && bytes.len() <= MAX_EXTERNAL_TRACE_ID_LEN
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                let mut buf = [0u8; MAX_EXTERNAL_TRACE_ID_LEN];
                buf[..bytes.len()].copy_from_slice(bytes);
                return Self {
                    buf,
                    len: bytes.len() as u8,
                };
            }
        }
        Self::from(TraceId::next())
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("0000000000000000")
    }
}

impl From<TraceId> for SpanTraceId {
    #[inline]
    fn from(id: TraceId) -> Self {
        let mut buf = [0u8; MAX_EXTERNAL_TRACE_ID_LEN];
        buf[..16].copy_from_slice(&id.0);
        Self { buf, len: 16 }
    }
}

impl fmt::Display for SpanTraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for SpanTraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[inline]
pub fn extract_or_next_trace_id(raw: Option<&str>) -> SpanTraceId {
    SpanTraceId::from_header_or_next(raw)
}

#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn is_internal_hex16(s: &str) -> bool {
        s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn trace_id_is_16_lowercase_hex_and_unique() {
        let mut seen = HashSet::with_capacity(4096);
        for _ in 0..4096 {
            let tid = TraceId::next();
            let s = tid.as_str();
            assert!(is_internal_hex16(s), "unexpected TraceId format: {}", s);
            assert_eq!(tid.to_string(), s);
            assert!(seen.insert(tid), "duplicate TraceId generated: {}", s);
        }
    }

    #[test]
    fn span_trace_id_preserves_valid_external_ids() {
        assert_eq!(SpanTraceId::from_header_or_next(Some("a")).as_str(), "a");
        assert_eq!(
            SpanTraceId::from_header_or_next(Some("  gw-01_trace.99\t ")).as_str(),
            "gw-01_trace.99"
        );
        let max_valid = "A1_b-2.Z".repeat(8); // 64 bytes
        assert_eq!(max_valid.len(), 64);
        assert_eq!(
            SpanTraceId::from_header_or_next(Some(&max_valid)).as_str(),
            max_valid
        );
    }

    #[test]
    fn span_trace_id_rejects_crlf_injection_and_length_violations() {
        let too_long = "a".repeat(65);
        let invalid_cases = [
            None,
            Some(""),
            Some("   \t  "),
            Some(too_long.as_str()),
            Some("legit\r\n2026-12-20T00:00:00Z INFO forged_entry"),
            Some("legit\nforged"),
            Some("legit\rforged"),
            Some("trailing_crlf\r\n"),
            Some("\nleading_lf"),
            Some("ansi\x1b[31mred"),
            Some("has space"),
            Some("semi;colon"),
            Some("slash/path"),
            Some("quote\"json"),
            Some("非ASCII追踪号"),
        ];

        let mut fallbacks = HashSet::new();
        for case in invalid_cases {
            let tid = extract_or_next_trace_id(case);
            assert!(
                is_internal_hex16(tid.as_str()),
                "invalid external input {case:?} must fall back to 16-hex TraceId, got {}",
                tid.as_str()
            );
            assert!(fallbacks.insert(tid));
        }
    }
}
