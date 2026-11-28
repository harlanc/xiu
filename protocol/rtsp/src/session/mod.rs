pub mod client_session;
pub mod define;
pub mod errors;
pub mod server_session;

use bytes::{Buf, Bytes, BytesMut};
use indexmap::IndexMap;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use xiu_core::ring::GopRingBuffer;

use crate::rtp::utils::UnpackedItem;
use crate::rtsp_track::TrackType;
use errors::SessionError;

pub const RTSP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RTSP_HEADER_LEN: usize = 64 * 1024;
const MAX_RTSP_BODY_LEN: usize = 512 * 1024;

#[derive(Debug)]
pub enum RtspWireFrame {
    Interleaved { channel: u8, payload: Bytes },
    Message(Bytes),
}

#[derive(Debug)]
pub struct UdpInboundPacket {
    pub track_type: TrackType,
    pub is_rtcp: bool,
    pub data: Bytes,
    pub peer_addr: SocketAddr,
}

/// Reads either an RTSP `$` interleaved RTP/RTCP packet or a complete RTSP text message
/// (headers + exact `Content-Length` body) without corrupting pipelined binary packets.
pub async fn read_wire_frame(
    reader: &mut OwnedReadHalf,
    buf: &mut BytesMut,
) -> Result<Option<RtspWireFrame>, SessionError> {
    loop {
        if !buf.is_empty() {
            if buf[0] == 0x24 {
                if buf.len() >= 4 {
                    let channel = buf[1];
                    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                    if buf.len() >= 4 + len {
                        buf.advance(4);
                        let payload = buf.split_to(len).freeze();
                        return Ok(Some(RtspWireFrame::Interleaved { channel, payload }));
                    }
                }
            } else if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr_str = std::str::from_utf8(&buf[..hdr_end])?;
                let content_len = parse_content_length(hdr_str)?;
                let total_len = hdr_end + 4 + content_len;
                if buf.len() >= total_len {
                    let msg = buf.split_to(total_len).freeze();
                    return Ok(Some(RtspWireFrame::Message(msg)));
                }
            } else if buf.len() > MAX_RTSP_HEADER_LEN {
                return Err(SessionError::protocol("rtsp header exceeds 64 KiB"));
            }
        }

        let n = reader.read_buf(buf).await?;
        if n == 0 {
            return Ok(None);
        }
    }
}

fn parse_content_length(hdr_block: &str) -> Result<usize, SessionError> {
    for line in hdr_block.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                let len = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| SessionError::protocol("invalid content-length"))?;
                if len > MAX_RTSP_BODY_LEN {
                    return Err(SessionError::protocol("rtsp body exceeds 512 KiB"));
                }
                return Ok(len);
            }
        }
    }
    Ok(0)
}

pub fn get_header_ci<'a>(headers: &'a IndexMap<String, String>, key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

pub async fn write_rtsp_text(
    writer: &mut OwnedWriteHalf,
    raw: &str,
) -> Result<(), SessionError> {
    tokio::time::timeout(RTSP_IO_TIMEOUT, async {
        writer.write_all(raw.as_bytes()).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "rtsp write timeout"))??;
    Ok(())
}

pub async fn write_interleaved_packet(
    writer: &mut OwnedWriteHalf,
    channel: u8,
    payload: &[u8],
) -> Result<(), SessionError> {
    if payload.len() > u16::MAX as usize {
        return Ok(());
    }
    let mut hdr = [0u8; 4];
    hdr[0] = 0x24;
    hdr[1] = channel;
    hdr[2..4].copy_from_slice(&(payload.len() as u16).to_be_bytes());
    tokio::time::timeout(RTSP_IO_TIMEOUT, async {
        writer.write_all(&hdr).await?;
        writer.write_all(payload).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "rtsp rtcp write timeout"))??;
    Ok(())
}

#[inline]
pub fn push_unpacked_items(ring: &GopRingBuffer, items: impl IntoIterator<Item = UnpackedItem>) {
    for item in items {
        match item {
            UnpackedItem::VideoConfig(cfg) => ring.set_video_config(cfg),
            UnpackedItem::AudioConfig(cfg) => ring.set_audio_config(cfg),
            UnpackedItem::Frame(frame) => ring.push(std::sync::Arc::new(frame)),
        }
    }
}
