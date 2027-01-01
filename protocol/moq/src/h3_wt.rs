//! Zero-external-`h3`-dependency single-session HTTP/3 WebTransport layer:
//! multi-draft `SETTINGS`, static-table + RFC 7541 Huffman QPACK, Extended `CONNECT`
//! `wt-available-protocols` negotiation, `0x41`/`0x54` stream framing, error code mapping,
//! and `CLOSE_WEBTRANSPORT_SESSION (0x2843)` capsule handling.

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::Mutex as AsyncMutex;
use tracing::Instrument;
use url::Url;

use crate::{
    tls::ALPN_MOQT_22_STR,
    varint::{decode_varint, encode_varint},
};

// ── HTTP/3 & WebTransport Wire Constants ────────────────────────────────────

/// HTTP/3 Control unidirectional stream type (`RFC 9114 §6.2.1`).
pub const H3_STREAM_CONTROL: u64 = 0x00;
/// HTTP/3 Push unidirectional stream type (`RFC 9114 §6.2.2`).
pub const H3_STREAM_PUSH: u64 = 0x01;
/// QPACK Encoder unidirectional stream type (`RFC 9204 §4.2`).
pub const H3_STREAM_QPACK_ENCODER: u64 = 0x02;
/// QPACK Decoder unidirectional stream type (`RFC 9204 §4.2`).
pub const H3_STREAM_QPACK_DECODER: u64 = 0x03;
/// WebTransport unidirectional data stream type (`draft-ietf-webtrans-http3 §4.2`).
pub const H3_STREAM_WEBTRANSPORT_UNI: u64 = 0x54;

/// HTTP/3 `DATA` frame type (`RFC 9114 §7.2.1`).
pub const H3_FRAME_DATA: u64 = 0x00;
/// HTTP/3 `HEADERS` frame type (`RFC 9114 §7.2.2`).
pub const H3_FRAME_HEADERS: u64 = 0x01;
/// HTTP/3 `SETTINGS` frame type (`RFC 9114 §7.2.4`).
pub const H3_FRAME_SETTINGS: u64 = 0x04;
/// HTTP/3 `GOAWAY` frame type (`RFC 9114 §7.2.6`).
pub const H3_FRAME_GOAWAY: u64 = 0x07;
/// WebTransport bidirectional stream signal value (`draft-ietf-webtrans-http3 §4.1`).
pub const H3_FRAME_WEBTRANSPORT_BI: u64 = 0x41;

/// `SETTINGS_ENABLE_CONNECT_PROTOCOL` (`RFC 9220`).
pub const H3_SETTING_ENABLE_CONNECT_PROTOCOL: u64 = 0x08;
/// `SETTINGS_H3_DATAGRAM` (`RFC 9297`).
pub const H3_SETTING_H3_DATAGRAM: u64 = 0x33;
/// `SETTINGS_H3_DATAGRAM` draft-05 compatibility ID.
pub const H3_SETTING_H3_DATAGRAM_DRAFT05: u64 = 0xffd277;
/// `SETTINGS_ENABLE_WEBTRANSPORT` draft-02..06 compatibility ID.
pub const H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02: u64 = 0x2b60_3742;
/// `SETTINGS_WT_MAX_SESSIONS` draft-07..13 compatibility ID.
pub const H3_SETTING_WT_MAX_SESSIONS_DRAFT07: u64 = 0xc671_706a;
/// `SETTINGS_WT_MAX_SESSIONS` draft-14 compatibility ID.
pub const H3_SETTING_WT_MAX_SESSIONS_DRAFT14: u64 = 0x14e9_cd29;
/// `SETTINGS_WT_ENABLED` draft-15+ compatibility ID.
pub const H3_SETTING_WT_ENABLED_DRAFT15: u64 = 0x2c7c_f000;

/// HTTP/3 `H3_NO_ERROR` (`RFC 9114 §8.1`).
pub const H3_NO_ERROR: u64 = 0x0100;
/// HTTP/3 `H3_GENERAL_PROTOCOL_ERROR`.
pub const H3_GENERAL_PROTOCOL_ERROR: u64 = 0x0101;
/// HTTP/3 `H3_STREAM_CREATION_ERROR`.
pub const H3_STREAM_CREATION_ERROR: u64 = 0x0103;
/// HTTP/3 `H3_FRAME_UNEXPECTED`.
pub const H3_FRAME_UNEXPECTED: u64 = 0x0105;
/// HTTP/3 `H3_SETTINGS_ERROR`.
pub const H3_SETTINGS_ERROR: u64 = 0x0109;
/// HTTP/3 `H3_MESSAGE_ERROR`.
pub const H3_MESSAGE_ERROR: u64 = 0x010e;
/// QPACK `QPACK_DECOMPRESSION_FAILED` (`RFC 9204 §6`).
pub const QPACK_DECOMPRESSION_FAILED: u64 = 0x0200;
/// WebTransport `WT_BUFFERED_STREAM_REJECTED`.
pub const WT_BUFFERED_STREAM_REJECTED: u64 = 0x3994_bd84;
/// WebTransport `WT_SESSION_GONE` (`draft-ietf-webtrans-http3 §4.4`).
pub const WT_SESSION_GONE: u64 = 0x170d_7b68;

/// `CLOSE_WEBTRANSPORT_SESSION` HTTP Capsule type (`draft-ietf-webtrans-http3 §5`).
pub const CAPSULE_CLOSE_WEBTRANSPORT_SESSION: u64 = 0x2843;

/// First mapped 32-bit WebTransport application stream error code in HTTP/3 space.
pub const WT_ERROR_FIRST: u64 = 0x52e4_a40f_a8db;
/// Last mapped 32-bit WebTransport application stream error code in HTTP/3 space.
pub const WT_ERROR_LAST: u64 = 0x52e5_ac98_3162;

const MAX_H3_SETTINGS_LEN: usize = 16 * 1024;
const MAX_H3_HEADERS_LEN: usize = 64 * 1024;
const MAX_H3_DATA_FRAME_LEN: usize = 16 * 1024;
const MAX_SKIPPED_FRAME_BYTES: u64 = 64 * 1024;
const MAX_QPACK_FIELD_LINES: usize = 128;
const MAX_CLOSE_REASON_LEN: usize = 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors specific to the HTTP/3 WebTransport handshake and QPACK/Capsule framing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum H3WtError {
    #[error("unexpected EOF on HTTP/3 stream")]
    UnexpectedEof,

    #[error("HTTP/3 protocol error (0x{code:x}): {reason}")]
    Protocol { code: u64, reason: &'static str },

    #[error("QPACK decompression failed: {0}")]
    Qpack(&'static str),

    #[error("peer HTTP/3 SETTINGS do not enable WebTransport")]
    WebTransportUnsupported,

    #[error("WebTransport CONNECT rejected with HTTP status {0}")]
    RejectedStatus(u16),

    #[error("WebTransport subprotocol negotiation failed (offered: {0:?})")]
    SubprotocolMismatch(Vec<String>),

    #[error("invalid WebTransport CONNECT request: {0}")]
    InvalidConnect(String),

    #[error("QUIC transport error during HTTP/3 handshake: {0}")]
    Transport(String),
}

impl H3WtError {
    #[inline]
    pub const fn h3_code(&self) -> u64 {
        match self {
            Self::Protocol { code, .. } => *code,
            Self::Qpack(_) => QPACK_DECOMPRESSION_FAILED,
            Self::InvalidConnect(_) => H3_MESSAGE_ERROR,
            Self::UnexpectedEof
            | Self::WebTransportUnsupported
            | Self::RejectedStatus(_)
            | Self::SubprotocolMismatch(_)
            | Self::Transport(_) => H3_GENERAL_PROTOCOL_ERROR,
        }
    }
}

/// Maps a 32-bit WebTransport application error code into the HTTP/3 error space
/// `[0x52e4a40fa8db, 0x52e5ac983162]` while skipping GREASE codepoints (`0x1f * N + 0x21`).
#[inline]
pub const fn wt_error_to_http3(code: u32) -> u64 {
    let n = code as u64;
    WT_ERROR_FIRST + n + (n / 0x1e)
}

/// Unmaps an HTTP/3 error code back to a 32-bit WebTransport application error code,
/// returning `None` if `h3_code` is outside the WebTransport range or is a GREASE codepoint.
#[inline]
pub const fn wt_error_from_http3(h3_code: u64) -> Option<u32> {
    if h3_code < WT_ERROR_FIRST || h3_code > WT_ERROR_LAST {
        return None;
    }
    if (h3_code - 0x21).is_multiple_of(0x1f) {
        return None;
    }
    let diff = h3_code - WT_ERROR_FIRST;
    let app = diff - (diff / 0x1f);
    if app <= u32::MAX as u64 {
        Some(app as u32)
    } else {
        None
    }
}

// ── Compile-Time RFC 7541 Canonical Huffman Codec ───────────────────────────

/// RFC 7541 Appendix B canonical bit lengths for symbols `0..=255` plus `256` (`EOS`).
const HUFFMAN_BIT_LENS: [u8; 257] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, // 0..15
    28, 28, 28, 28, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 28, // 16..31
    6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6, // 32..47
    5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, // 48..63
    13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, // 64..79
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, // 80..95
    15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6, 6, 5, // 96..111
    6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, // 112..127
    20, 22, 20, 20, 22, 22, 22, 23, 22, 23, 23, 23, 23, 23, 24, 23, // 128..143
    24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, // 144..159
    22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, // 160..175
    21, 21, 22, 21, 23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23, // 176..191
    26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25, // 192..207
    19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, // 208..223
    20, 24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23, // 224..239
    26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26, // 240..255
    30, // 256 = EOS (0x3fff_ffff)
];

struct HuffmanTable {
    codes: [(u32, u8); 257],
    /// 256 internal binary-trie nodes (`> 0` = child node index, `< 0` = `-(symbol + 1)`).
    trie: [[i16; 2]; 256],
}

impl HuffmanTable {
    const fn build() -> Self {
        let mut codes = [(0u32, 0u8); 257];
        let mut code = 0u32;
        let mut prev_len = 5u8;
        let mut len = 5u8;
        while len <= 30 {
            let mut sym = 0usize;
            while sym < 257 {
                if HUFFMAN_BIT_LENS[sym] == len {
                    code <<= len - prev_len;
                    codes[sym] = (code, len);
                    code += 1;
                    prev_len = len;
                }
                sym += 1;
            }
            len += 1;
        }

        let mut trie = [[0i16; 2]; 256];
        let mut next_node = 1usize;
        let mut sym = 0usize;
        while sym < 257 {
            let (c, bits) = codes[sym];
            let mut node = 0usize;
            let mut b = bits;
            while b > 1 {
                b -= 1;
                let bit = ((c >> b) & 1) as usize;
                let entry = trie[node][bit];
                if entry == 0 {
                    assert!(next_node < 256);
                    trie[node][bit] = next_node as i16;
                    node = next_node;
                    next_node += 1;
                } else {
                    assert!(entry > 0);
                    node = entry as usize;
                }
            }
            let last_bit = (c & 1) as usize;
            assert!(trie[node][last_bit] == 0);
            trie[node][last_bit] = -((sym as i16) + 1);
            sym += 1;
        }
        assert!(next_node == 256);
        let mut i = 0usize;
        while i < 256 {
            assert!(trie[i][0] != 0 && trie[i][1] != 0);
            i += 1;
        }

        Self { codes, trie }
    }
}

const HUFFMAN: HuffmanTable = HuffmanTable::build();

/// Decodes an RFC 7541 §5.2 Huffman-encoded byte string with strict EOS & padding checks.
pub fn huffman_decode(src: &[u8]) -> Result<Vec<u8>, H3WtError> {
    let mut out = Vec::with_capacity(src.len().saturating_mul(2));
    let mut node = 0usize;
    let mut rem_bits = 0u8;
    let mut padding_ones = true;

    for &byte in src {
        for shift in (0..8).rev() {
            let bit = usize::from((byte >> shift) & 1);
            rem_bits += 1;
            if bit == 0 {
                padding_ones = false;
            }
            let next = HUFFMAN.trie[node][bit];
            if next < 0 {
                let sym = (-next - 1) as u16;
                if sym == 256 {
                    return Err(H3WtError::Qpack("EOS symbol decoded in Huffman literal"));
                }
                out.push(sym as u8);
                node = 0;
                rem_bits = 0;
                padding_ones = true;
            } else {
                node = next as usize;
            }
        }
    }

    if rem_bits > 7 || !padding_ones {
        return Err(H3WtError::Qpack("invalid Huffman EOS padding"));
    }
    Ok(out)
}

/// Encodes `src` using the RFC 7541 Appendix B Huffman code padded with `1`s to an octet boundary.
pub fn huffman_encode(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut acc = 0u64;
    let mut bits = 0u8;
    for &b in src {
        let (code, len) = HUFFMAN.codes[usize::from(b)];
        acc = (acc << len) | u64::from(code);
        bits += len;
        while bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if bits > 0 {
        let pad = 8 - bits;
        acc = (acc << pad) | ((1u64 << pad) - 1);
        out.push(acc as u8);
    }
    out
}

// ── RFC 9204 Static-Only QPACK Codec ────────────────────────────────────────

/// Exact 99-entry QPACK Static Table from IETF RFC 9204 Appendix A (`0..=98`).
const QPACK_STATIC_TABLE: [(&str, &str); 99] = [
    (":authority", ""),
    (":path", "/"),
    ("age", "0"),
    ("content-disposition", ""),
    ("content-length", "0"),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("referer", ""),
    ("set-cookie", ""),
    (":method", "CONNECT"),
    (":method", "DELETE"),
    (":method", "GET"),
    (":method", "HEAD"),
    (":method", "OPTIONS"),
    (":method", "POST"),
    (":method", "PUT"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "103"),
    (":status", "200"),
    (":status", "304"),
    (":status", "404"),
    (":status", "503"),
    ("accept", "*/*"),
    ("accept", "application/dns-message"),
    ("accept-encoding", "gzip, deflate, br"),
    ("accept-ranges", "bytes"),
    ("access-control-allow-headers", "cache-control"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-allow-origin", "*"),
    ("cache-control", "max-age=0"),
    ("cache-control", "max-age=2592000"),
    ("cache-control", "max-age=604800"),
    ("cache-control", "no-cache"),
    ("cache-control", "no-store"),
    ("cache-control", "public, max-age=31536000"),
    ("content-encoding", "br"),
    ("content-encoding", "gzip"),
    ("content-type", "application/dns-message"),
    ("content-type", "application/javascript"),
    ("content-type", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
    ("content-type", "image/gif"),
    ("content-type", "image/jpeg"),
    ("content-type", "image/png"),
    ("content-type", "text/css"),
    ("content-type", "text/html; charset=utf-8"),
    ("content-type", "text/plain"),
    ("content-type", "text/plain;charset=utf-8"),
    ("range", "bytes=0-"),
    ("strict-transport-security", "max-age=31536000"),
    (
        "strict-transport-security",
        "max-age=31536000; includesubdomains",
    ),
    (
        "strict-transport-security",
        "max-age=31536000; includesubdomains; preload",
    ),
    ("vary", "accept-encoding"),
    ("vary", "origin"),
    ("x-content-type-options", "nosniff"),
    ("x-xss-protection", "1; mode=block"),
    (":status", "100"),
    (":status", "204"),
    (":status", "206"),
    (":status", "302"),
    (":status", "400"),
    (":status", "403"),
    (":status", "421"),
    (":status", "425"),
    (":status", "500"),
    ("accept-language", ""),
    ("access-control-allow-credentials", "FALSE"),
    ("access-control-allow-credentials", "TRUE"),
    ("access-control-allow-headers", "*"),
    ("access-control-allow-methods", "get"),
    ("access-control-allow-methods", "get, post, options"),
    ("access-control-allow-methods", "options"),
    ("access-control-expose-headers", "content-length"),
    ("access-control-request-headers", "content-type"),
    ("access-control-request-method", "get"),
    ("access-control-request-method", "post"),
    ("alt-svc", "clear"),
    ("authorization", ""),
    (
        "content-security-policy",
        "script-src 'none'; object-src 'none'; base-uri 'none'",
    ),
    ("early-data", "1"),
    ("expect-ct", ""),
    ("forwarded", ""),
    ("if-range", ""),
    ("origin", ""),
    ("purpose", "prefetch"),
    ("server", ""),
    ("timing-allow-origin", "*"),
    ("upgrade-insecure-requests", "1"),
    ("user-agent", ""),
    ("x-forwarded-for", ""),
    ("x-frame-options", "deny"),
    ("x-frame-options", "sameorigin"),
];

fn decode_prefix_int(data: &[u8], pos: &mut usize, prefix_bits: u8) -> Result<u64, H3WtError> {
    let &first = data
        .get(*pos)
        .ok_or(H3WtError::Qpack("truncated prefix int"))?;
    *pos += 1;
    let mask = ((1u16 << prefix_bits) - 1) as u8;
    let mut val = u64::from(first & mask);
    if val < u64::from(mask) {
        return Ok(val);
    }
    let mut shift = 0u32;
    loop {
        let &b = data
            .get(*pos)
            .ok_or(H3WtError::Qpack("truncated prefix int continuation"))?;
        *pos += 1;
        if shift >= 63 {
            return Err(H3WtError::Qpack("prefix integer overflow"));
        }
        let add = u64::from(b & 0x7f)
            .checked_shl(shift)
            .ok_or(H3WtError::Qpack("prefix integer shift overflow"))?;
        val = val
            .checked_add(add)
            .ok_or(H3WtError::Qpack("prefix integer add overflow"))?;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
}

fn encode_prefix_int(first_high: u8, prefix_bits: u8, mut val: u64, out: &mut BytesMut) {
    let max_prefix = (1u64 << prefix_bits) - 1;
    if val < max_prefix {
        out.put_u8(first_high | (val as u8));
        return;
    }
    out.put_u8(first_high | (max_prefix as u8));
    val -= max_prefix;
    while val >= 128 {
        out.put_u8(((val & 0x7f) as u8) | 0x80);
        val >>= 7;
    }
    out.put_u8(val as u8);
}

fn decode_qpack_string(data: &[u8], pos: &mut usize, prefix_bits: u8) -> Result<String, H3WtError> {
    let &first = data
        .get(*pos)
        .ok_or(H3WtError::Qpack("truncated QPACK string header"))?;
    let huffman_bit = 1u8 << prefix_bits;
    let is_huffman = (first & huffman_bit) != 0;
    let raw_len = decode_prefix_int(data, pos, prefix_bits)?;
    let len = usize::try_from(raw_len).map_err(|_| H3WtError::Qpack("string length overflow"))?;
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= data.len())
        .ok_or(H3WtError::Qpack("truncated QPACK string bytes"))?;
    let raw = &data[*pos..end];
    *pos = end;

    let bytes = if is_huffman {
        huffman_decode(raw)?
    } else {
        raw.to_vec()
    };
    String::from_utf8(bytes).map_err(|_| H3WtError::Qpack("non-UTF-8 QPACK header string"))
}

fn encode_qpack_literal_str(first_high: u8, prefix_bits: u8, s: &str, out: &mut BytesMut) {
    encode_prefix_int(first_high, prefix_bits, s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

/// Decodes a static-table-only QPACK Encoded Field Section (`RFC 9204 §4.5`).
pub fn qpack_decode_headers(block: &[u8]) -> Result<Vec<(String, String)>, H3WtError> {
    let mut pos = 0usize;
    let ric = decode_prefix_int(block, &mut pos, 8)?;
    if ric != 0 {
        return Err(H3WtError::Qpack(
            "non-zero Required Insert Count with dynamic table disabled",
        ));
    }
    let &base_first = block
        .get(pos)
        .ok_or(H3WtError::Qpack("missing QPACK Delta Base"))?;
    let sign = (base_first & 0x80) != 0;
    let delta_base = decode_prefix_int(block, &mut pos, 7)?;
    if sign || delta_base != 0 {
        return Err(H3WtError::Qpack("invalid non-zero QPACK Delta Base"));
    }

    let mut fields = Vec::new();
    let mut total_bytes = 0usize;

    while pos < block.len() {
        if fields.len() >= MAX_QPACK_FIELD_LINES {
            return Err(H3WtError::Qpack("too many QPACK header lines"));
        }
        let b = block[pos];
        let (name, value) = if (b & 0x80) != 0 {
            // 1 | T | Index(6+): Indexed Field Line
            let is_static = (b & 0x40) != 0;
            if !is_static {
                return Err(H3WtError::Qpack("dynamic table indexed ref forbidden"));
            }
            let idx = decode_prefix_int(block, &mut pos, 6)?;
            let &(n, v) = QPACK_STATIC_TABLE
                .get(usize::try_from(idx).unwrap_or(usize::MAX))
                .ok_or(H3WtError::Qpack("QPACK static index out of bounds"))?;
            (n.to_owned(), v.to_owned())
        } else if (b & 0xc0) == 0x40 {
            // 01 | N | T | NameIndex(4+): Literal Field Line With Name Reference
            let is_static = (b & 0x10) != 0;
            if !is_static {
                return Err(H3WtError::Qpack("dynamic table name ref forbidden"));
            }
            let idx = decode_prefix_int(block, &mut pos, 4)?;
            let &(n, _) = QPACK_STATIC_TABLE
                .get(usize::try_from(idx).unwrap_or(usize::MAX))
                .ok_or(H3WtError::Qpack("QPACK static name index out of bounds"))?;
            let val = decode_qpack_string(block, &mut pos, 7)?;
            (n.to_owned(), val)
        } else if (b & 0xe0) == 0x20 {
            // 001 | N | H | NameLen(3+): Literal Field Line With Literal Name
            let name = decode_qpack_string(block, &mut pos, 3)?;
            let val = decode_qpack_string(block, &mut pos, 7)?;
            (name, val)
        } else {
            // Post-base dynamic table instructions (0001xxxx / 0000xxxx) are invalid when capacity=0
            return Err(H3WtError::Qpack("post-base dynamic table field forbidden"));
        };

        total_bytes = total_bytes.saturating_add(name.len() + value.len());
        if total_bytes > MAX_H3_HEADERS_LEN {
            return Err(H3WtError::Qpack("decoded QPACK headers exceed size limit"));
        }
        fields.push((name, value));
    }

    Ok(fields)
}

/// Encodes an Extended `CONNECT` QPACK header block for a WebTransport client request.
pub fn qpack_encode_connect_request(
    url: &Url,
    protocols: &[&str],
    extra_headers: &http::HeaderMap,
) -> Result<Bytes, H3WtError> {
    let host = url
        .host_str()
        .ok_or_else(|| H3WtError::InvalidConnect("URL missing host".to_owned()))?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let mut path_and_query = if url.path().is_empty() {
        "/".to_owned()
    } else {
        url.path().to_owned()
    };
    if let Some(q) = url.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }

    let mut out = BytesMut::with_capacity(128);
    // Encoded Field Section Prefix: RIC = 0, Delta Base = 0
    out.put_u8(0x00);
    out.put_u8(0x00);

    // :method = CONNECT (static index 15 -> 0xC0 | 15 = 0xCF)
    encode_prefix_int(0xc0, 6, 15, &mut out);

    // :scheme (static index 23 = https, 22 = http)
    match url.scheme() {
        "http" => encode_prefix_int(0xc0, 6, 22, &mut out),
        _ => encode_prefix_int(0xc0, 6, 23, &mut out),
    }

    // :authority (literal with static name ref 0 -> 01 | 0(N) | 1(T) | 0000)
    encode_prefix_int(0x50, 4, 0, &mut out);
    encode_qpack_literal_str(0x00, 7, &authority, &mut out);

    // :path ("/" -> static index 1, otherwise literal with static name ref 1)
    if path_and_query == "/" {
        encode_prefix_int(0xc0, 6, 1, &mut out);
    } else {
        encode_prefix_int(0x50, 4, 1, &mut out);
        encode_qpack_literal_str(0x00, 7, &path_and_query, &mut out);
    }

    // :protocol = webtransport (literal name + literal value: 001 | 0(N) | 0(H) | len(3+))
    encode_qpack_literal_str(0x20, 3, ":protocol", &mut out);
    encode_qpack_literal_str(0x00, 7, "webtransport", &mut out);

    if !protocols.is_empty() {
        let sf_list = protocols
            .iter()
            .map(|p| format_sf_string_item(p))
            .collect::<Vec<_>>()
            .join(", ");
        encode_qpack_literal_str(0x20, 3, "wt-available-protocols", &mut out);
        encode_qpack_literal_str(0x00, 7, &sf_list, &mut out);
    }

    for (name, val) in extra_headers {
        let val_str = val
            .to_str()
            .map_err(|_| H3WtError::InvalidConnect("non-ASCII header value".to_owned()))?;
        encode_qpack_literal_str(0x20, 3, name.as_str(), &mut out);
        encode_qpack_literal_str(0x00, 7, val_str, &mut out);
    }

    Ok(out.freeze())
}

/// Encodes an HTTP/3 response QPACK header block for a WebTransport `CONNECT` response.
pub fn qpack_encode_connect_response(
    status: u16,
    selected_protocol: Option<&str>,
    echo_draft02: bool,
) -> Bytes {
    let mut out = BytesMut::with_capacity(64);
    out.put_u8(0x00);
    out.put_u8(0x00);

    match status {
        200 => encode_prefix_int(0xc0, 6, 25, &mut out),
        400 => encode_prefix_int(0xc0, 6, 67, &mut out),
        403 => encode_prefix_int(0xc0, 6, 68, &mut out),
        404 => encode_prefix_int(0xc0, 6, 27, &mut out),
        500 => encode_prefix_int(0xc0, 6, 71, &mut out),
        503 => encode_prefix_int(0xc0, 6, 28, &mut out),
        code => {
            let s = code.to_string();
            encode_prefix_int(0x50, 4, 24, &mut out);
            encode_qpack_literal_str(0x00, 7, &s, &mut out);
        }
    }

    if let Some(proto) = selected_protocol {
        let sf_item = format_sf_string_item(proto);
        encode_qpack_literal_str(0x20, 3, "wt-protocol", &mut out);
        encode_qpack_literal_str(0x00, 7, &sf_item, &mut out);
    }

    if echo_draft02 {
        encode_qpack_literal_str(0x20, 3, "sec-webtransport-http3-draft", &mut out);
        encode_qpack_literal_str(0x00, 7, "draft02", &mut out);
    }

    out.freeze()
}

// ── RFC 8941 Structured Field String Helpers (`WT-Available-Protocols`) ────

/// Formats `s` as an RFC 8941 Structured Field String Item (`"..."`).
pub fn format_sf_string_item(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Parses an RFC 8941 Structured Field List of Strings (`"moq-lite-07", "moqt-22";p=1`).
pub fn parse_sf_string_list(input: &str) -> Result<Vec<String>, H3WtError> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut items = Vec::new();

    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let item = parse_one_sf_string(bytes, &mut i)?;
        items.push(item);

        // Skip optional item parameters (`;key=val`) until `,` or end of string
        let mut in_param_quotes = false;
        while i < bytes.len() {
            let c = bytes[i];
            if in_param_quotes {
                if c == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if c == b'"' {
                    in_param_quotes = false;
                }
                i += 1;
            } else if c == b'"' {
                in_param_quotes = true;
                i += 1;
            } else if c == b',' {
                i += 1;
                break;
            } else if c == b';' || c == b' ' || c == b'\t' || c.is_ascii_graphic() {
                i += 1;
            } else {
                return Err(H3WtError::InvalidConnect(
                    "invalid character in wt-available-protocols".to_owned(),
                ));
            }
        }
    }

    Ok(items)
}

/// Parses a single RFC 8941 Structured Field String Item (`"moqt-22"`).
pub fn parse_sf_string_item(input: &str) -> Result<String, H3WtError> {
    let mut list = parse_sf_string_list(input)?;
    if list.len() != 1 {
        return Err(H3WtError::InvalidConnect(
            "wt-protocol must contain exactly one SF string".to_owned(),
        ));
    }
    Ok(list.pop().unwrap())
}

fn parse_one_sf_string(bytes: &[u8], i: &mut usize) -> Result<String, H3WtError> {
    if bytes.get(*i) != Some(&b'"') {
        return Err(H3WtError::InvalidConnect(
            "expected '\"' starting RFC 8941 string".to_owned(),
        ));
    }
    *i += 1;
    let mut out = String::new();
    while *i < bytes.len() {
        let b = bytes[*i];
        *i += 1;
        match b {
            b'"' => return Ok(out),
            b'\\' => {
                let &esc = bytes.get(*i).ok_or_else(|| {
                    H3WtError::InvalidConnect("unterminated escape in SF string".to_owned())
                })?;
                if esc != b'"' && esc != b'\\' {
                    return Err(H3WtError::InvalidConnect(
                        "invalid escape in RFC 8941 SF string".to_owned(),
                    ));
                }
                *i += 1;
                out.push(esc as char);
            }
            0x20..=0x7e => out.push(b as char),
            _ => {
                return Err(H3WtError::InvalidConnect(
                    "non-printable byte in RFC 8941 SF string".to_owned(),
                ))
            }
        }
    }
    Err(H3WtError::InvalidConnect(
        "unterminated RFC 8941 SF string".to_owned(),
    ))
}

// ── Parsed Extended CONNECT Request / Response ──────────────────────────────

/// Parsed HTTP/3 Extended `CONNECT` WebTransport request metadata.
#[derive(Debug, Clone)]
pub struct WtConnectRequest {
    pub url: Url,
    pub authority: String,
    pub path: String,
    pub raw_query: Option<String>,
    pub available_protocols: Vec<String>,
    pub has_draft02_header: bool,
}

impl WtConnectRequest {
    /// Parses and validates an Extended `CONNECT :protocol=webtransport` header list.
    pub fn from_headers(fields: &[(String, String)]) -> Result<Self, H3WtError> {
        let mut method: Option<&str> = None;
        let mut scheme: Option<&str> = None;
        let mut authority: Option<&str> = None;
        let mut path_and_query: Option<&str> = None;
        let mut protocol: Option<&str> = None;
        let mut available_protocols = Vec::new();
        let mut has_draft02_header = false;
        let mut seen_regular_header = false;

        for (name, val) in fields {
            if let Some(pseudo) = name.strip_prefix(':') {
                if seen_regular_header {
                    return Err(H3WtError::InvalidConnect(
                        "pseudo-header appeared after regular header".to_owned(),
                    ));
                }
                let slot = match pseudo {
                    "method" => &mut method,
                    "scheme" => &mut scheme,
                    "authority" => &mut authority,
                    "path" => &mut path_and_query,
                    "protocol" => &mut protocol,
                    _ => {
                        return Err(H3WtError::InvalidConnect(format!(
                            "unknown request pseudo-header '{name}'"
                        )))
                    }
                };
                if slot.replace(val.as_str()).is_some() {
                    return Err(H3WtError::InvalidConnect(format!(
                        "duplicate pseudo-header '{name}'"
                    )));
                }
            } else {
                seen_regular_header = true;
                if name.bytes().any(|b| b.is_ascii_uppercase()) {
                    return Err(H3WtError::InvalidConnect(
                        "uppercase characters in HTTP/3 header name".to_owned(),
                    ));
                }
                if name == "wt-available-protocols" {
                    available_protocols.extend(parse_sf_string_list(val)?);
                } else if name == "sec-webtransport-http3-draft02" && val.trim() == "1" {
                    has_draft02_header = true;
                }
            }
        }

        if method != Some("CONNECT") {
            return Err(H3WtError::InvalidConnect(format!(
                "expected :method=CONNECT, got {method:?}"
            )));
        }
        if !matches!(protocol, Some("webtransport" | "webtransport-h3")) {
            return Err(H3WtError::InvalidConnect(format!(
                "expected :protocol=webtransport or webtransport-h3, got {protocol:?}"
            )));
        }
        let scheme = scheme.ok_or_else(|| H3WtError::InvalidConnect("missing :scheme".into()))?;
        let authority = authority
            .filter(|a| !a.is_empty())
            .ok_or_else(|| H3WtError::InvalidConnect("missing :authority".into()))?;
        let pq = path_and_query
            .filter(|p| p.starts_with('/'))
            .ok_or_else(|| H3WtError::InvalidConnect("missing or invalid :path".into()))?;

        let full_url_str = format!("{scheme}://{authority}{pq}");
        let url = Url::parse(&full_url_str)
            .map_err(|e| H3WtError::InvalidConnect(format!("invalid request URL: {e}")))?;
        let (path, raw_query) = match pq.split_once('?') {
            Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
            None => (pq.to_owned(), None),
        };

        Ok(Self {
            url,
            authority: authority.to_owned(),
            path,
            raw_query,
            available_protocols,
            has_draft02_header,
        })
    }
}

/// Encodes our outbound HTTP/3 `0x00` Control stream payload (`[0x00][SETTINGS frame]`)
/// with multi-draft WebTransport + H3 Datagram flags and zero QPACK dynamic table capacity.
///
/// Note: Intentionally omits `SETTINGS_WT_ENABLED (0x2c7cf000)` (draft-15+), which requires
/// the QUIC `RESET_STREAM_AT` transport parameter not yet advertised by `quinn 0.11`.
pub fn encode_h3_control_settings_stream() -> Bytes {
    const SETTINGS: &[(u64, u64)] = &[
        (H3_SETTING_ENABLE_CONNECT_PROTOCOL, 1),
        (H3_SETTING_H3_DATAGRAM, 1),
        (H3_SETTING_H3_DATAGRAM_DRAFT05, 1),
        (H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02, 1),
        (H3_SETTING_WT_MAX_SESSIONS_DRAFT07, 1),
        (H3_SETTING_WT_MAX_SESSIONS_DRAFT14, 1),
    ];

    let mut payload = BytesMut::with_capacity(48);
    for &(id, val) in SETTINGS {
        encode_varint(id, &mut payload).expect("setting ID fits 62-bit varint");
        encode_varint(val, &mut payload).expect("setting val fits 62-bit varint");
    }

    let mut stream = BytesMut::with_capacity(8 + payload.len());
    encode_varint(H3_STREAM_CONTROL, &mut stream).unwrap();
    encode_varint(H3_FRAME_SETTINGS, &mut stream).unwrap();
    encode_varint(payload.len() as u64, &mut stream).unwrap();
    stream.extend_from_slice(&payload);
    stream.freeze()
}

/// Validates an HTTP/3 `SETTINGS` frame body, returning `true` if the peer supports WebTransport.
pub fn decode_h3_settings(body: &[u8]) -> Result<bool, H3WtError> {
    let mut pos = 0usize;
    let mut seen_ids = Vec::new();
    let mut supports_wt = false;

    while pos < body.len() {
        let (id, used_id) = decode_varint(&body[pos..]).map_err(|_| H3WtError::Protocol {
            code: H3_SETTINGS_ERROR,
            reason: "truncated SETTINGS identifier",
        })?;
        pos += used_id;
        let (val, used_val) = decode_varint(&body[pos..]).map_err(|_| H3WtError::Protocol {
            code: H3_SETTINGS_ERROR,
            reason: "truncated SETTINGS value",
        })?;
        pos += used_val;

        // RFC 9114 §7.2.4.1: forbidden HTTP/2 setting identifiers
        if matches!(id, 0x02..=0x05) {
            return Err(H3WtError::Protocol {
                code: H3_SETTINGS_ERROR,
                reason: "forbidden HTTP/2 setting ID in HTTP/3 SETTINGS",
            });
        }
        if seen_ids.contains(&id) {
            return Err(H3WtError::Protocol {
                code: H3_SETTINGS_ERROR,
                reason: "duplicate setting identifier in HTTP/3 SETTINGS",
            });
        }
        seen_ids.push(id);

        if matches!(
            id,
            H3_SETTING_ENABLE_CONNECT_PROTOCOL
                | H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02
                | H3_SETTING_WT_MAX_SESSIONS_DRAFT07
                | H3_SETTING_WT_MAX_SESSIONS_DRAFT14
                | H3_SETTING_WT_ENABLED_DRAFT15
        ) && val >= 1
        {
            supports_wt = true;
        }
    }

    Ok(supports_wt)
}

/// Encodes an HTTP/3 frame `[type(varint)][length(varint)][payload]`.
pub fn encode_h3_frame(frame_type: u64, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(16 + payload.len());
    encode_varint(frame_type, &mut buf).expect("frame_type fits varint");
    encode_varint(payload.len() as u64, &mut buf).expect("payload len fits varint");
    buf.extend_from_slice(payload);
    buf.freeze()
}

/// Encodes a `CLOSE_WEBTRANSPORT_SESSION (0x2843)` capsule wrapped in an HTTP/3 `DATA (0x00)` frame.
pub fn encode_close_session_data_frame(code: u32, reason: &str) -> Bytes {
    let truncated = truncate_utf8(reason, MAX_CLOSE_REASON_LEN);
    let capsule_len = 4 + truncated.len();
    let mut capsule = BytesMut::with_capacity(12 + capsule_len);
    encode_varint(CAPSULE_CLOSE_WEBTRANSPORT_SESSION, &mut capsule).unwrap();
    encode_varint(capsule_len as u64, &mut capsule).unwrap();
    capsule.put_u32(code);
    capsule.extend_from_slice(truncated.as_bytes());
    encode_h3_frame(H3_FRAME_DATA, &capsule)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ── Exact-Width Async QUIC Varint Reader (Zero Over-Read!) ──────────────────

/// Reads a single RFC 9000 QUIC varint from `recv`, consuming **0 bytes** past the varint
/// so subsequent payload bytes stay zero-copy inside `quinn::RecvStream`.
pub async fn read_stream_varint(recv: &mut quinn::RecvStream) -> Result<Option<u64>, H3WtError> {
    let mut first = [0u8; 1];
    match recv.read(&mut first).await {
        Ok(None) => return Ok(None),
        Ok(Some(0)) => return Ok(None),
        Ok(Some(_)) => {}
        Err(e) => return Err(H3WtError::Transport(e.to_string())),
    }

    let width = 1usize << (first[0] >> 6);
    let mut val = u64::from(first[0] & 0x3f);
    if width > 1 {
        let mut tail = [0u8; 7];
        recv.read_exact(&mut tail[..width - 1])
            .await
            .map_err(|e| match e {
                quinn::ReadExactError::FinishedEarly(_) => H3WtError::UnexpectedEof,
                quinn::ReadExactError::ReadError(re) => H3WtError::Transport(re.to_string()),
            })?;
        for &b in &tail[..width - 1] {
            val = (val << 8) | u64::from(b);
        }
    }
    Ok(Some(val))
}

async fn read_required_varint(recv: &mut quinn::RecvStream) -> Result<u64, H3WtError> {
    read_stream_varint(recv)
        .await?
        .ok_or(H3WtError::UnexpectedEof)
}

async fn skip_stream_bytes(recv: &mut quinn::RecvStream, mut len: u64) -> Result<(), H3WtError> {
    if len > MAX_SKIPPED_FRAME_BYTES {
        return Err(H3WtError::Protocol {
            code: H3_GENERAL_PROTOCOL_ERROR,
            reason: "skipped HTTP/3 frame exceeds maximum allowed length",
        });
    }
    let mut scratch = [0u8; 512];
    while len > 0 {
        let chunk = (len as usize).min(scratch.len());
        recv.read_exact(&mut scratch[..chunk])
            .await
            .map_err(|e| match e {
                quinn::ReadExactError::FinishedEarly(_) => H3WtError::UnexpectedEof,
                quinn::ReadExactError::ReadError(re) => H3WtError::Transport(re.to_string()),
            })?;
        len -= chunk as u64;
    }
    Ok(())
}

// ── Single-Session HTTP/3 WebTransport State & Handshake ────────────────────

type BoxUniFuture = Pin<Box<dyn Future<Output = UniClassifyResult> + Send>>;
type BoxBiFuture = Pin<Box<dyn Future<Output = BiClassifyResult> + Send>>;

enum UniClassifyResult {
    Control(quinn::RecvStream),
    QpackEncoder(quinn::RecvStream),
    QpackDecoder(quinn::RecvStream),
    WebTransport {
        session_id: u64,
        recv: quinn::RecvStream,
    },
    Ignore,
}

enum BiClassifyResult {
    ConnectRequest {
        first_frame_type: u64,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    },
    WebTransport {
        session_id: u64,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    },
    Ignore,
}

async fn classify_uni_stream(mut recv: quinn::RecvStream) -> UniClassifyResult {
    let Ok(Some(stream_type)) = read_stream_varint(&mut recv).await else {
        return UniClassifyResult::Ignore;
    };
    match stream_type {
        H3_STREAM_CONTROL => UniClassifyResult::Control(recv),
        H3_STREAM_QPACK_ENCODER => UniClassifyResult::QpackEncoder(recv),
        H3_STREAM_QPACK_DECODER => UniClassifyResult::QpackDecoder(recv),
        H3_STREAM_WEBTRANSPORT_UNI => match read_stream_varint(&mut recv).await {
            Ok(Some(session_id)) => UniClassifyResult::WebTransport { session_id, recv },
            _ => UniClassifyResult::Ignore,
        },
        H3_STREAM_PUSH => UniClassifyResult::Ignore,
        _ => {
            // RFC 9114 §6.2.3: unknown/GREASE unidirectional streams must be ignored or aborted
            if let Ok(code) = quinn::VarInt::from_u64(H3_STREAM_CREATION_ERROR) {
                let _ = recv.stop(code);
            }
            UniClassifyResult::Ignore
        }
    }
}

async fn classify_bi_stream(
    send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    allow_connect: bool,
) -> BiClassifyResult {
    let Ok(Some(first_id)) = read_stream_varint(&mut recv).await else {
        return BiClassifyResult::Ignore;
    };
    if first_id == H3_FRAME_WEBTRANSPORT_BI {
        match read_stream_varint(&mut recv).await {
            Ok(Some(session_id)) => BiClassifyResult::WebTransport {
                session_id,
                send,
                recv,
            },
            _ => BiClassifyResult::Ignore,
        }
    } else if allow_connect {
        BiClassifyResult::ConnectRequest {
            first_frame_type: first_id,
            send,
            recv,
        }
    } else {
        if let Ok(code) = quinn::VarInt::from_u64(H3_REQUEST_REJECTED_CODE) {
            let mut send = send;
            let _ = send.reset(code);
            let _ = recv.stop(code);
        }
        BiClassifyResult::Ignore
    }
}

const H3_REQUEST_REJECTED_CODE: u64 = 0x010b;

/// Recorded close reason from a local `close()` or remote `CLOSE_WEBTRANSPORT_SESSION` capsule.
#[derive(Debug, Default)]
pub struct WtCloseTracker {
    recorded: StdMutex<Option<(u32, String)>>,
}

impl WtCloseTracker {
    pub fn record_once(&self, code: u32, reason: String) -> bool {
        let mut guard = self.recorded.lock().unwrap();
        if guard.is_some() {
            return false;
        }
        *guard = Some((code, reason));
        true
    }

    pub fn get(&self) -> Option<(u32, String)> {
        self.recorded.lock().unwrap().clone()
    }
}

struct WtUniAcceptState {
    early_ready: VecDeque<quinn::RecvStream>,
    classifying: FuturesUnordered<BoxUniFuture>,
    qpack_encoder: Option<quinn::RecvStream>,
    qpack_decoder: Option<quinn::RecvStream>,
}

struct WtBiAcceptState {
    early_ready: VecDeque<(quinn::SendStream, quinn::RecvStream)>,
    classifying: FuturesUnordered<BoxBiFuture>,
}

/// Established single-session HTTP/3 WebTransport state attached to a [`quinn::Connection`].
pub struct WebTransportState {
    pub session_id: u64,
    pub path: String,
    pub raw_query: Option<String>,
    pub authority: String,
    pub connect_url: Url,
    pub negotiated_protocol: Option<String>,
    pub header_uni: Bytes,
    pub header_bi: Bytes,
    pub close_tracker: Arc<WtCloseTracker>,
    /// Kept open for the lifetime of the session per RFC 9114 §6.2.1.
    _local_control_send: quinn::SendStream,
    _peer_control_recv: quinn::RecvStream,
    connect_send: StdMutex<Option<quinn::SendStream>>,
    uni_accept: AsyncMutex<WtUniAcceptState>,
    bi_accept: AsyncMutex<WtBiAcceptState>,
}

impl WebTransportState {
    /// Accepts the next incoming WebTransport unidirectional (`0x54`) stream without head-of-line blocking.
    pub async fn accept_uni(
        &self,
        conn: &quinn::Connection,
    ) -> Result<quinn::RecvStream, quinn::ConnectionError> {
        let mut state = self.uni_accept.lock().await;
        loop {
            if let Some(recv) = state.early_ready.pop_front() {
                return Ok(recv);
            }
            tokio::select! {
                biased;
                Some(res) = state.classifying.next(), if !state.classifying.is_empty() => {
                    if let Some(recv) = handle_post_handshake_uni(&mut state, self.session_id, conn, res) {
                        return Ok(recv);
                    }
                }
                incoming = conn.accept_uni() => {
                    let recv = incoming?;
                    state.classifying.push(Box::pin(classify_uni_stream(recv)));
                }
            }
        }
    }

    /// Accepts the next incoming WebTransport bidirectional (`0x41`) stream without head-of-line blocking.
    pub async fn accept_bi(
        &self,
        conn: &quinn::Connection,
    ) -> Result<(quinn::SendStream, quinn::RecvStream), quinn::ConnectionError> {
        let mut state = self.bi_accept.lock().await;
        loop {
            if let Some(pair) = state.early_ready.pop_front() {
                return Ok(pair);
            }
            tokio::select! {
                biased;
                Some(res) = state.classifying.next(), if !state.classifying.is_empty() => {
                    if let BiClassifyResult::WebTransport { session_id, mut send, mut recv } = res {
                        if session_id == self.session_id {
                            return Ok((send, recv));
                        }
                        if let Ok(c) = quinn::VarInt::from_u64(WT_BUFFERED_STREAM_REJECTED) {
                            let _ = send.reset(c);
                            let _ = recv.stop(c);
                        }
                    }
                }
                incoming = conn.accept_bi() => {
                    let (send, recv) = incoming?;
                    state.classifying.push(Box::pin(classify_bi_stream(send, recv, false)));
                }
            }
        }
    }

    /// Initiates graceful `CLOSE_WEBTRANSPORT_SESSION (0x2843)` capsule delivery and closes `conn`.
    pub fn close(self: &Arc<Self>, conn: quinn::Connection, code: u32, reason: &str) {
        if !self.close_tracker.record_once(code, reason.to_owned()) {
            return;
        }
        let Some(mut connect_send) = self.connect_send.lock().unwrap().take() else {
            conn.close(
                quinn::VarInt::from_u64(H3_NO_ERROR).unwrap(),
                b"session closed",
            );
            return;
        };

        let frame = encode_close_session_data_frame(code, reason);
        let keep_alive = Arc::clone(self);
        tokio::spawn(
            async move {
                let _keep = keep_alive;
                if connect_send.write_all(&frame).await.is_ok() && connect_send.finish().is_ok() {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(250), connect_send.stopped())
                            .await;
                }
                conn.close(quinn::VarInt::from_u64(H3_NO_ERROR).unwrap(), b"");
            }
            .instrument(tracing::Span::current()),
        );
    }
}

fn handle_post_handshake_uni(
    state: &mut WtUniAcceptState,
    expected_session_id: u64,
    conn: &quinn::Connection,
    res: UniClassifyResult,
) -> Option<quinn::RecvStream> {
    match res {
        UniClassifyResult::WebTransport {
            session_id,
            mut recv,
        } => {
            if session_id == expected_session_id {
                Some(recv)
            } else {
                if let Ok(c) = quinn::VarInt::from_u64(WT_BUFFERED_STREAM_REJECTED) {
                    let _ = recv.stop(c);
                }
                None
            }
        }
        UniClassifyResult::QpackEncoder(recv) => {
            if state.qpack_encoder.is_some() {
                conn.close(
                    quinn::VarInt::from_u64(H3_STREAM_CREATION_ERROR).unwrap(),
                    b"duplicate QPACK encoder stream",
                );
            } else {
                state.qpack_encoder = Some(recv);
            }
            None
        }
        UniClassifyResult::QpackDecoder(recv) => {
            if state.qpack_decoder.is_some() {
                conn.close(
                    quinn::VarInt::from_u64(H3_STREAM_CREATION_ERROR).unwrap(),
                    b"duplicate QPACK decoder stream",
                );
            } else {
                state.qpack_decoder = Some(recv);
            }
            None
        }
        UniClassifyResult::Control(_) => {
            conn.close(
                quinn::VarInt::from_u64(H3_STREAM_CREATION_ERROR).unwrap(),
                b"duplicate HTTP/3 control stream",
            );
            None
        }
        UniClassifyResult::Ignore => None,
    }
}

struct ExchangedSettings {
    local_control_send: quinn::SendStream,
    peer_control_recv: quinn::RecvStream,
    early_wt_uni: Vec<(u64, quinn::RecvStream)>,
    pending_uni: FuturesUnordered<BoxUniFuture>,
    qpack_encoder: Option<quinn::RecvStream>,
    qpack_decoder: Option<quinn::RecvStream>,
}

async fn exchange_h3_settings(
    conn: &quinn::Connection,
    require_peer_wt_setting: bool,
) -> Result<ExchangedSettings, H3WtError> {
    let send_fut = async {
        let mut send = conn
            .open_uni()
            .await
            .map_err(|e| H3WtError::Transport(e.to_string()))?;
        let settings_bytes = encode_h3_control_settings_stream();
        send.write_all(&settings_bytes)
            .await
            .map_err(|e| H3WtError::Transport(e.to_string()))?;
        Ok::<quinn::SendStream, H3WtError>(send)
    };

    let recv_fut = async {
        let mut pending = FuturesUnordered::<BoxUniFuture>::new();
        let mut early_wt_uni = Vec::new();
        let mut qpack_encoder = None;
        let mut qpack_decoder = None;

        let mut control_recv = loop {
            tokio::select! {
                biased;
                Some(classified) = pending.next(), if !pending.is_empty() => {
                    match classified {
                        UniClassifyResult::Control(recv) => break recv,
                        UniClassifyResult::QpackEncoder(recv) => {
                            if qpack_encoder.replace(recv).is_some() {
                                return Err(H3WtError::Protocol {
                                    code: H3_STREAM_CREATION_ERROR,
                                    reason: "duplicate QPACK encoder stream",
                                });
                            }
                        }
                        UniClassifyResult::QpackDecoder(recv) => {
                            if qpack_decoder.replace(recv).is_some() {
                                return Err(H3WtError::Protocol {
                                    code: H3_STREAM_CREATION_ERROR,
                                    reason: "duplicate QPACK decoder stream",
                                });
                            }
                        }
                        UniClassifyResult::WebTransport { session_id, recv } => {
                            early_wt_uni.push((session_id, recv));
                        }
                        UniClassifyResult::Ignore => {}
                    }
                }
                incoming = conn.accept_uni() => {
                    let recv = incoming.map_err(|e| H3WtError::Transport(e.to_string()))?;
                    pending.push(Box::pin(classify_uni_stream(recv)));
                }
            }
        };

        // RFC 9114 §7.2.4: SETTINGS MUST be the very first frame on the HTTP/3 control stream.
        let first_frame_type = read_required_varint(&mut control_recv).await?;
        if first_frame_type != H3_FRAME_SETTINGS {
            return Err(H3WtError::Protocol {
                code: 0x010a, // H3_MISSING_SETTINGS
                reason: "first frame on HTTP/3 control stream must be SETTINGS",
            });
        }
        let settings_len = read_required_varint(&mut control_recv).await?;
        if settings_len > MAX_H3_SETTINGS_LEN as u64 {
            return Err(H3WtError::Protocol {
                code: H3_SETTINGS_ERROR,
                reason: "SETTINGS frame exceeds size bound",
            });
        }
        let mut body = vec![0u8; settings_len as usize];
        control_recv
            .read_exact(&mut body)
            .await
            .map_err(|_| H3WtError::UnexpectedEof)?;

        let peer_supports_wt = decode_h3_settings(&body)?;
        if require_peer_wt_setting && !peer_supports_wt {
            return Err(H3WtError::WebTransportUnsupported);
        }

        Ok((
            control_recv,
            early_wt_uni,
            pending,
            qpack_encoder,
            qpack_decoder,
        ))
    };

    let (
        local_control_send,
        (peer_control_recv, early_wt_uni, pending_uni, qpack_encoder, qpack_decoder),
    ) = tokio::try_join!(send_fut, recv_fut)?;

    Ok(ExchangedSettings {
        local_control_send,
        peer_control_recv,
        early_wt_uni,
        pending_uni,
        qpack_encoder,
        qpack_decoder,
    })
}

async fn read_first_headers_frame(
    recv: &mut quinn::RecvStream,
    initial_frame_type: Option<u64>,
) -> Result<Vec<u8>, H3WtError> {
    let mut next_type = initial_frame_type;
    loop {
        let frame_type = match next_type.take() {
            Some(t) => t,
            None => read_required_varint(recv).await?,
        };
        let frame_len = read_required_varint(recv).await?;
        if frame_type == H3_FRAME_HEADERS {
            if frame_len > MAX_H3_HEADERS_LEN as u64 {
                return Err(H3WtError::Protocol {
                    code: H3_MESSAGE_ERROR,
                    reason: "HEADERS frame exceeds 64 KiB maximum",
                });
            }
            let mut block = vec![0u8; frame_len as usize];
            recv.read_exact(&mut block)
                .await
                .map_err(|_| H3WtError::UnexpectedEof)?;
            return Ok(block);
        }
        if matches!(
            frame_type,
            H3_FRAME_DATA | H3_FRAME_SETTINGS | H3_FRAME_GOAWAY | 0x03 | 0x05 | 0x0d
        ) {
            return Err(H3WtError::Protocol {
                code: H3_FRAME_UNEXPECTED,
                reason: "unexpected HTTP/3 frame before initial HEADERS",
            });
        }
        // RFC 9114 §7.2.8: skip reserved/GREASE extension frames before HEADERS
        skip_stream_bytes(recv, frame_len).await?;
    }
}

/// Completes the server-side single-session HTTP/3 WebTransport handshake on `conn`,
/// negotiating `WT-Protocol: "moqt-22"` when offered.
pub async fn accept_webtransport(
    conn: &quinn::Connection,
) -> Result<Arc<WebTransportState>, H3WtError> {
    let res = tokio::time::timeout(HANDSHAKE_TIMEOUT, accept_webtransport_inner(conn)).await;
    match res {
        Ok(Ok(state)) => Ok(state),
        Ok(Err(err)) => {
            conn.close(
                quinn::VarInt::from_u64(err.h3_code()).unwrap_or(quinn::VarInt::from_u32(0x0101)),
                b"WebTransport handshake failed",
            );
            Err(err)
        }
        Err(_) => {
            conn.close(
                quinn::VarInt::from_u64(H3_GENERAL_PROTOCOL_ERROR).unwrap(),
                b"WebTransport handshake timeout",
            );
            Err(H3WtError::Transport(
                "WebTransport handshake timed out".to_owned(),
            ))
        }
    }
}

async fn accept_webtransport_inner(
    conn: &quinn::Connection,
) -> Result<Arc<WebTransportState>, H3WtError> {
    let accept_connect_fut = async {
        let mut pending_bi = FuturesUnordered::<BoxBiFuture>::new();
        let mut early_wt_bi = Vec::new();

        let (first_frame_type, connect_send, mut connect_recv) = loop {
            tokio::select! {
                biased;
                Some(classified) = pending_bi.next(), if !pending_bi.is_empty() => {
                    match classified {
                        BiClassifyResult::ConnectRequest { first_frame_type, send, recv } => {
                            break (first_frame_type, send, recv);
                        }
                        BiClassifyResult::WebTransport { session_id, send, recv } => {
                            early_wt_bi.push((session_id, send, recv));
                        }
                        BiClassifyResult::Ignore => {}
                    }
                }
                incoming = conn.accept_bi() => {
                    let (send, recv) = incoming.map_err(|e| H3WtError::Transport(e.to_string()))?;
                    pending_bi.push(Box::pin(classify_bi_stream(send, recv, true)));
                }
            }
        };

        let header_block =
            read_first_headers_frame(&mut connect_recv, Some(first_frame_type)).await?;
        let decoded = qpack_decode_headers(&header_block)?;
        let req = WtConnectRequest::from_headers(&decoded)?;
        Ok::<_, H3WtError>((req, connect_send, connect_recv, early_wt_bi, pending_bi))
    };

    // Server-side: validate client SETTINGS syntax, but do NOT require server-only
    // WebTransport capability settings (modern browsers signal WebTransport via Extended CONNECT).
    let (settings, (req, mut connect_send, connect_recv, early_wt_bi, pending_bi)) =
        tokio::try_join!(exchange_h3_settings(conn, false), accept_connect_fut)?;

    // Subprotocol selection per ADR-MOQ-02 & draft-ietf-webtrans-http3 §3.3:
    // - If `wt-available-protocols` is present and offers `"moqt-22"`, select `"moqt-22"`;
    // - If `wt-available-protocols` is present and does NOT offer `"moqt-22"`, reject with 406;
    // - If omitted entirely, accept with 200 OK and no `wt-protocol` header.
    let selected_proto = if req.available_protocols.is_empty() {
        None
    } else if req
        .available_protocols
        .iter()
        .any(|p| p == ALPN_MOQT_22_STR)
    {
        Some(ALPN_MOQT_22_STR.to_owned())
    } else {
        let reject_qpack = qpack_encode_connect_response(406, None, false);
        let reject_frame = encode_h3_frame(H3_FRAME_HEADERS, &reject_qpack);
        let _ = connect_send.write_all(&reject_frame).await;
        let _ = connect_send.finish();
        return Err(H3WtError::SubprotocolMismatch(req.available_protocols));
    };

    let resp_qpack =
        qpack_encode_connect_response(200, selected_proto.as_deref(), req.has_draft02_header);
    let resp_frame = encode_h3_frame(H3_FRAME_HEADERS, &resp_qpack);
    connect_send
        .write_all(&resp_frame)
        .await
        .map_err(|e| H3WtError::Transport(e.to_string()))?;

    let session_id = quinn::VarInt::from(connect_send.id()).into_inner();
    Ok(finalize_wt_state(
        conn,
        session_id,
        req.connect_url_parts(),
        selected_proto,
        settings,
        connect_send,
        connect_recv,
        early_wt_bi,
        pending_bi,
    ))
}

impl WtConnectRequest {
    fn connect_url_parts(self) -> (Url, String, String, Option<String>) {
        (self.url, self.authority, self.path, self.raw_query)
    }
}

/// Completes the client-side single-session HTTP/3 WebTransport handshake on `conn`
/// offering `wt-available-protocols: "moqt-22"`.
pub async fn connect_webtransport(
    conn: &quinn::Connection,
    url: &Url,
) -> Result<Arc<WebTransportState>, H3WtError> {
    let res = tokio::time::timeout(HANDSHAKE_TIMEOUT, connect_webtransport_inner(conn, url)).await;
    match res {
        Ok(Ok(state)) => Ok(state),
        Ok(Err(err)) => {
            conn.close(
                quinn::VarInt::from_u64(err.h3_code()).unwrap_or(quinn::VarInt::from_u32(0x0101)),
                b"WebTransport client handshake failed",
            );
            Err(err)
        }
        Err(_) => {
            conn.close(
                quinn::VarInt::from_u64(H3_GENERAL_PROTOCOL_ERROR).unwrap(),
                b"WebTransport client handshake timeout",
            );
            Err(H3WtError::Transport(
                "WebTransport client handshake timed out".to_owned(),
            ))
        }
    }
}

async fn connect_webtransport_inner(
    conn: &quinn::Connection,
    url: &Url,
) -> Result<Arc<WebTransportState>, H3WtError> {
    let settings = exchange_h3_settings(conn, true).await?;

    let (mut connect_send, mut connect_recv) = conn
        .open_bi()
        .await
        .map_err(|e| H3WtError::Transport(e.to_string()))?;
    let session_id = quinn::VarInt::from(connect_send.id()).into_inner();

    let req_qpack =
        qpack_encode_connect_request(url, &[ALPN_MOQT_22_STR], &http::HeaderMap::new())?;
    let req_frame = encode_h3_frame(H3_FRAME_HEADERS, &req_qpack);
    connect_send
        .write_all(&req_frame)
        .await
        .map_err(|e| H3WtError::Transport(e.to_string()))?;

    let resp_block = read_first_headers_frame(&mut connect_recv, None).await?;
    let resp_headers = qpack_decode_headers(&resp_block)?;

    let mut status: Option<u16> = None;
    let mut negotiated_protocol: Option<String> = None;
    for (name, val) in &resp_headers {
        if name == ":status" {
            let parsed: u16 = val
                .parse()
                .map_err(|_| H3WtError::InvalidConnect(format!("invalid :status '{val}'")))?;
            status = Some(parsed);
        } else if name == "wt-protocol" {
            let proto = parse_sf_string_item(val)?;
            if proto != ALPN_MOQT_22_STR {
                return Err(H3WtError::SubprotocolMismatch(vec![proto]));
            }
            negotiated_protocol = Some(proto);
        }
    }

    match status {
        Some(200) => {}
        Some(code) => return Err(H3WtError::RejectedStatus(code)),
        None => {
            return Err(H3WtError::InvalidConnect(
                "CONNECT response missing :status".to_owned(),
            ))
        }
    }

    let authority = match (url.host_str(), url.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_owned(),
        _ => String::new(),
    };
    let path = if url.path().is_empty() {
        "/".to_owned()
    } else {
        url.path().to_owned()
    };
    let raw_query = url.query().map(str::to_owned);

    Ok(finalize_wt_state(
        conn,
        session_id,
        (url.clone(), authority, path, raw_query),
        negotiated_protocol,
        settings,
        connect_send,
        connect_recv,
        Vec::new(),
        FuturesUnordered::new(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn finalize_wt_state(
    conn: &quinn::Connection,
    session_id: u64,
    url_parts: (Url, String, String, Option<String>),
    negotiated_protocol: Option<String>,
    settings: ExchangedSettings,
    connect_send: quinn::SendStream,
    connect_recv: quinn::RecvStream,
    early_wt_bi: Vec<(u64, quinn::SendStream, quinn::RecvStream)>,
    pending_bi: FuturesUnordered<BoxBiFuture>,
) -> Arc<WebTransportState> {
    let mut header_uni_buf = BytesMut::with_capacity(8);
    encode_varint(H3_STREAM_WEBTRANSPORT_UNI, &mut header_uni_buf).unwrap();
    encode_varint(session_id, &mut header_uni_buf).unwrap();

    let mut header_bi_buf = BytesMut::with_capacity(8);
    encode_varint(H3_FRAME_WEBTRANSPORT_BI, &mut header_bi_buf).unwrap();
    encode_varint(session_id, &mut header_bi_buf).unwrap();

    let mut early_uni_queue = VecDeque::new();
    for (sid, mut recv) in settings.early_wt_uni {
        if sid == session_id {
            early_uni_queue.push_back(recv);
        } else if let Ok(c) = quinn::VarInt::from_u64(WT_BUFFERED_STREAM_REJECTED) {
            let _ = recv.stop(c);
        }
    }

    let mut early_bi_queue = VecDeque::new();
    for (sid, mut send, mut recv) in early_wt_bi {
        if sid == session_id {
            early_bi_queue.push_back((send, recv));
        } else if let Ok(c) = quinn::VarInt::from_u64(WT_BUFFERED_STREAM_REJECTED) {
            let _ = send.reset(c);
            let _ = recv.stop(c);
        }
    }

    let close_tracker = Arc::new(WtCloseTracker::default());
    spawn_capsule_listener(conn.clone(), connect_recv, Arc::clone(&close_tracker));

    let (connect_url, authority, path, raw_query) = url_parts;
    Arc::new(WebTransportState {
        session_id,
        path,
        raw_query,
        authority,
        connect_url,
        negotiated_protocol,
        header_uni: header_uni_buf.freeze(),
        header_bi: header_bi_buf.freeze(),
        close_tracker,
        _local_control_send: settings.local_control_send,
        _peer_control_recv: settings.peer_control_recv,
        connect_send: StdMutex::new(Some(connect_send)),
        uni_accept: AsyncMutex::new(WtUniAcceptState {
            early_ready: early_uni_queue,
            classifying: settings.pending_uni,
            qpack_encoder: settings.qpack_encoder,
            qpack_decoder: settings.qpack_decoder,
        }),
        bi_accept: AsyncMutex::new(WtBiAcceptState {
            early_ready: early_bi_queue,
            classifying: pending_bi,
        }),
    })
}

fn spawn_capsule_listener(
    conn: quinn::Connection,
    mut connect_recv: quinn::RecvStream,
    close_tracker: Arc<WtCloseTracker>,
) {
    tokio::spawn(
        async move {
            let mut capsule_buf = BytesMut::new();
            while let Ok(Some(frame_type)) = read_stream_varint(&mut connect_recv).await {
                let Ok(frame_len) = read_required_varint(&mut connect_recv).await else {
                    break;
                };
                if frame_type == H3_FRAME_DATA {
                    if frame_len > MAX_H3_DATA_FRAME_LEN as u64 {
                        conn.close(
                            quinn::VarInt::from_u64(H3_MESSAGE_ERROR).unwrap(),
                            b"CONNECT capsule DATA frame too large",
                        );
                        return;
                    }
                    let prev_len = capsule_buf.len();
                    if prev_len + (frame_len as usize) > MAX_H3_DATA_FRAME_LEN {
                        conn.close(
                            quinn::VarInt::from_u64(H3_MESSAGE_ERROR).unwrap(),
                            b"buffered capsule stream too large",
                        );
                        return;
                    }
                    capsule_buf.resize(prev_len + (frame_len as usize), 0);
                    if connect_recv
                        .read_exact(&mut capsule_buf[prev_len..])
                        .await
                        .is_err()
                    {
                        break;
                    }

                    // Parse any complete RFC 9297 capsules accumulated so far
                    while let Ok((cap_type, used_t)) = decode_varint(&capsule_buf) {
                        let Ok((cap_len, used_l)) = decode_varint(&capsule_buf[used_t..]) else {
                            break;
                        };
                        let header_len = used_t + used_l;
                        let Ok(body_len) = usize::try_from(cap_len) else {
                            return;
                        };
                        if capsule_buf.len() < header_len.saturating_add(body_len) {
                            break;
                        }
                        let _ = capsule_buf.split_to(header_len);
                        let body = capsule_buf.split_to(body_len);
                        if cap_type == CAPSULE_CLOSE_WEBTRANSPORT_SESSION {
                            if body.len() >= 4 && body.len() <= 4 + MAX_CLOSE_REASON_LEN {
                                let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                                let reason = std::str::from_utf8(&body[4..])
                                    .unwrap_or_default()
                                    .to_owned();
                                if close_tracker.record_once(code, reason) {
                                    conn.close(quinn::VarInt::from_u64(H3_NO_ERROR).unwrap(), b"");
                                }
                            } else {
                                conn.close(
                                    quinn::VarInt::from_u64(H3_MESSAGE_ERROR).unwrap(),
                                    b"malformed CLOSE_WEBTRANSPORT_SESSION capsule",
                                );
                            }
                            return;
                        }
                    }
                } else if skip_stream_bytes(&mut connect_recv, frame_len)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        .instrument(tracing::Span::current()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc7541_huffman_appendix_c_vectors_and_all_bytes_roundtrip() {
        let vectors: &[(&[u8], &str)] = &[
            (b"www.example.com", "f1e3c2e5f23a6ba0ab90f4ff"),
            (b"no-cache", "a8eb10649cbf"),
            (b"custom-key", "25a849e95ba97d7f"),
            (b"custom-value", "25a849e95bb8e8b4bf"),
            (b"private", "aec3771a4b"),
            (
                b"Mon, 21 Oct 2013 20:13:21 GMT",
                "d07abe941054d444a8200595040b8166e082a62d1bff",
            ),
            (
                b"https://www.example.com",
                "9d29ad171863c78f0b97c8e9ae82ae43d3",
            ),
        ];

        for &(plain, expected_hex) in vectors {
            let encoded = huffman_encode(plain);
            assert_eq!(hex::encode(&encoded), expected_hex);
            let decoded = huffman_decode(&encoded).unwrap();
            assert_eq!(decoded, plain);
        }

        // Full 0..=255 byte alphabet roundtrip (verifies UTF-8 & arbitrary octet trie completeness)
        let all_bytes: Vec<u8> = (0u8..=255).collect();
        let enc = huffman_encode(&all_bytes);
        assert_eq!(huffman_decode(&enc).unwrap(), all_bytes);

        // RFC 7541 §5.2 invalid padding checks:
        // 1) Non-1 padding bit (0x00 trailing after valid '0' = 00000_000 -> two '0's? Wait: 0x07 = 00000_111 is '0', 0x06 = 00000_110 has 0 in 3-bit padding!)
        assert!(huffman_decode(&[0x06]).is_err());
        // 2) >7 bits of 1-padding (`0xff` alone = 8 bits of 1s)
        assert!(huffman_decode(&[0xff]).is_err());
        // 3) Explicit 30-bit EOS symbol (0xff, 0xff, 0xff, 0xff)
        assert!(huffman_decode(&[0xff, 0xff, 0xff, 0xff]).is_err());
    }

    #[test]
    fn qpack_static_table_and_huffman_real_chrome_connect_decode() {
        // Construct an authentic Chrome Extended CONNECT QPACK header block:
        // Chrome uses:
        // - RIC=0 (0x00), DeltaBase=0 (0x00)
        // - :method = CONNECT -> Static Indexed 15 (0xCF)
        // - :scheme = https   -> Static Indexed 23 (0xD7)
        // - :authority = "127.0.0.1:4443" -> Literal w/ Static Name Ref 0 + Huffman value!
        // - :path = "/live/test.msf?token=abc" -> Literal w/ Static Name Ref 1 + Huffman value!
        // - :protocol = "webtransport" -> Literal w/ Never-Indexed + Huffman name + Huffman value!
        // - origin = "https://127.0.0.1:4443" -> Literal w/ Static Name Ref 90 (multi-byte 4-bit prefix: 15 + 75!) + Huffman value!
        // - user-agent = "Mozilla/5.0 Chrome/136.0" -> Literal w/ Static Name Ref 95 (15 + 80) + Huffman value!
        // - sec-webtransport-http3-draft02 = "1" -> Literal Huffman name + raw value
        // - wt-available-protocols = "\"moq-lite-07\", \"moqt-22\"" -> Literal Huffman name + Huffman value!
        let mut block = BytesMut::new();
        block.extend_from_slice(&[0x00, 0x00]); // RIC=0, Base=0
        block.put_u8(0xc0 | 15); // :method = CONNECT
        block.put_u8(0xc0 | 23); // :scheme = https

        // :authority (name ref 0, Huffman value)
        encode_prefix_int(0x50, 4, 0, &mut block);
        put_huffman_str(&mut block, 0x80, 7, "127.0.0.1:4443");

        // :path (name ref 1, Huffman value)
        encode_prefix_int(0x50, 4, 1, &mut block);
        put_huffman_str(&mut block, 0x80, 7, "/live/test.msf?token=abc&audio=opus");

        // :protocol = webtransport (001 | N=1 (0x10) | H=1 (0x08) -> 0x38, 3-bit prefix!)
        put_huffman_str(&mut block, 0x38, 3, ":protocol");
        put_huffman_str(&mut block, 0x80, 7, "webtransport");

        // origin (static name ref 90 -> 4-bit prefix overflows 15!)
        encode_prefix_int(0x50, 4, 90, &mut block);
        put_huffman_str(&mut block, 0x80, 7, "https://127.0.0.1:4443");

        // user-agent (static name ref 95 -> 4-bit prefix overflows 15!)
        encode_prefix_int(0x50, 4, 95, &mut block);
        put_huffman_str(&mut block, 0x80, 7, "Mozilla/5.0 Chrome/136.0.0.0");

        // sec-webtransport-http3-draft02 = 1
        put_huffman_str(&mut block, 0x28, 3, "sec-webtransport-http3-draft02");
        encode_qpack_literal_str(0x00, 7, "1", &mut block);

        // wt-available-protocols = "\"moq-lite-07\", \"moqt-22\";v=1"
        put_huffman_str(&mut block, 0x28, 3, "wt-available-protocols");
        put_huffman_str(&mut block, 0x80, 7, "\"moq-lite-07\", \"moqt-22\";v=1");

        let headers = qpack_decode_headers(&block).expect("decode Chrome QPACK block");
        let parsed = WtConnectRequest::from_headers(&headers).expect("validate Extended CONNECT");

        assert_eq!(parsed.authority, "127.0.0.1:4443");
        assert_eq!(parsed.path, "/live/test.msf");
        assert_eq!(parsed.raw_query.as_deref(), Some("token=abc&audio=opus"));
        assert_eq!(
            parsed.available_protocols,
            vec!["moq-lite-07".to_owned(), "moqt-22".to_owned()]
        );
        assert!(parsed.has_draft02_header);
        assert_eq!(
            parsed.url.as_str(),
            "https://127.0.0.1:4443/live/test.msf?token=abc&audio=opus"
        );

        // Non-zero Required Insert Count (dynamic table reference) must fail cleanly
        assert!(qpack_decode_headers(&[0x01, 0x00, 0xcf]).is_err());
    }

    #[test]
    fn wt_http3_error_code_mapping_boundaries_and_grease() {
        assert_eq!(wt_error_to_http3(0), WT_ERROR_FIRST);
        assert_eq!(wt_error_to_http3(u32::MAX), WT_ERROR_LAST);
        assert_eq!(wt_error_from_http3(WT_ERROR_FIRST - 1), None);
        assert_eq!(wt_error_from_http3(WT_ERROR_LAST + 1), None);

        for code in [0, 1, 5, 0x1d, 0x1e, 0x1f, 0x20, 0x1234_5678, u32::MAX] {
            let h3 = wt_error_to_http3(code);
            assert_ne!((h3 - 0x21) % 0x1f, 0, "mapped code hit GREASE slot");
            assert_eq!(wt_error_from_http3(h3), Some(code));
        }

        // Every GREASE value inside [WT_ERROR_FIRST..WT_ERROR_LAST] must decode to None
        let first_grease = WT_ERROR_FIRST + (0x1f - ((WT_ERROR_FIRST - 0x21) % 0x1f)) % 0x1f;
        assert_eq!((first_grease - 0x21) % 0x1f, 0);
        assert_eq!(wt_error_from_http3(first_grease), None);
    }

    #[test]
    fn h3_settings_multi_draft_encode_decode_and_validation() {
        let stream = encode_h3_control_settings_stream();
        assert_eq!(stream[0], H3_STREAM_CONTROL as u8);
        assert_eq!(stream[1], H3_FRAME_SETTINGS as u8);
        let (len, used) = decode_varint(&stream[2..]).unwrap();
        let body = &stream[2 + used..];
        assert_eq!(body.len(), len as usize);
        assert!(decode_h3_settings(body).unwrap());

        // Forbidden HTTP/2 setting 0x02 must fail with H3_SETTINGS_ERROR
        assert_eq!(
            decode_h3_settings(&[0x02, 0x01]).unwrap_err().h3_code(),
            H3_SETTINGS_ERROR
        );
        // Duplicate setting ID must fail with H3_SETTINGS_ERROR
        assert_eq!(
            decode_h3_settings(&[0x08, 0x01, 0x08, 0x01])
                .unwrap_err()
                .h3_code(),
            H3_SETTINGS_ERROR
        );

        // Modern Chrome client SETTINGS (QPACK + H3_DATAGRAM only, no server-only WT setting)
        // must parse cleanly without protocol error (returning Ok(false))
        let mut client_settings = BytesMut::new();
        encode_varint(0x01, &mut client_settings).unwrap();
        encode_varint(65536, &mut client_settings).unwrap();
        encode_varint(H3_SETTING_H3_DATAGRAM, &mut client_settings).unwrap();
        encode_varint(1, &mut client_settings).unwrap();
        assert_eq!(decode_h3_settings(&client_settings), Ok(false));

        // Ensure draft-15+ SETTINGS_WT_ENABLED is not advertised before RESET_STREAM_AT support
        let mut pos = 0usize;
        while pos < body.len() {
            let (id, used_id) = decode_varint(&body[pos..]).unwrap();
            pos += used_id;
            let (_, used_val) = decode_varint(&body[pos..]).unwrap();
            pos += used_val;
            assert_ne!(id, H3_SETTING_WT_ENABLED_DRAFT15);
        }
    }

    #[test]
    fn extended_connect_accepts_webtransport_h3_upgrade_token() {
        let fields = vec![
            (":method".to_owned(), "CONNECT".to_owned()),
            (":scheme".to_owned(), "https".to_owned()),
            (":authority".to_owned(), "localhost:4443".to_owned()),
            (":path".to_owned(), "/live/test".to_owned()),
            (":protocol".to_owned(), "webtransport-h3".to_owned()),
            (
                "wt-available-protocols".to_owned(),
                "\"moqt-22\"".to_owned(),
            ),
        ];
        let parsed = WtConnectRequest::from_headers(&fields).expect("accept webtransport-h3");
        assert_eq!(parsed.path, "/live/test");
        assert_eq!(parsed.available_protocols, vec!["moqt-22".to_owned()]);
    }

    fn put_huffman_str(buf: &mut BytesMut, first_high: u8, prefix_bits: u8, s: &str) {
        let h = huffman_encode(s.as_bytes());
        encode_prefix_int(first_high, prefix_bits, h.len() as u64, buf);
        buf.extend_from_slice(&h);
    }
}

#[cfg(test)]
mod conformance;
