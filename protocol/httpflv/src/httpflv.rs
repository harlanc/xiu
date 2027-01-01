use bytes::Bytes;
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use xflv::eflv::{
    encode_audio_frame_body, encode_audio_seq_body, encode_color_info_body,
    encode_on_metadata_body, encode_video_frame_body, encode_video_seq_body, FlvMuxPreference,
};
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{
    AudioCodecConfig, FramePayload, MediaFrame, Rational, VideoCodecConfig,
};
use xiu_core::ring::{default_merged_write_window, ReadBatch, RingReader, TrackCatalog};

use crate::errors::HttpFlvError;

const TAG_AUDIO: u8 = 8;
const TAG_VIDEO: u8 = 9;
const TAG_SCRIPT: u8 = 18;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

const HTTP_OK_CHUNKED_FLV: &[u8] = concat!(
    "HTTP/1.1 200 OK\r\n",
    "Content-Type: video/x-flv\r\n",
    "Transfer-Encoding: chunked\r\n",
    "Cache-Control: no-cache, no-store\r\n",
    "Access-Control-Allow-Origin: *\r\n",
    "Connection: close\r\n\r\n"
)
.as_bytes();

/// Streams a `RingReader` as chunked HTTP-FLV over split TCP halves using default Enhanced FLV preferences.
pub async fn stream_flv_session(
    read_half: OwnedReadHalf,
    write_half: OwnedWriteHalf,
    reader: RingReader,
) -> Result<(), HttpFlvError> {
    stream_flv_session_with_pref(read_half, write_half, reader, FlvMuxPreference::default()).await
}

/// Streams a `RingReader` as chunked HTTP-FLV over split TCP halves with explicit `FlvMuxPreference`.
pub async fn stream_flv_session_with_pref(
    mut read_half: OwnedReadHalf,
    mut write_half: OwnedWriteHalf,
    mut reader: RingReader,
    pref: FlvMuxPreference,
) -> Result<(), HttpFlvError> {
    let mut queue = VectoredPacketQueue::new();
    queue.push(Bytes::from_static(HTTP_OK_CHUNKED_FLV));
    queue.flush_vectored(&mut write_half, WRITE_TIMEOUT).await?;

    let mut staging: SmallVec<[Bytes; 64]> = SmallVec::new();
    let mut tag_parts: SmallVec<[Bytes; 16]> = SmallVec::new();
    let mut catalog = Arc::new(TrackCatalog::default());
    let mut header_sent = false;
    let mut eof_probe = [0u8; 64];
    let mw_window = default_merged_write_window();

    loop {
        tokio::select! {
            biased;
            read_res = read_half.read(&mut eof_probe) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            batch = reader.next_batch_coalesced(32, mw_window, 32 * 1024) => {
                match batch {
                    ReadBatch::TracksUpdated(new_cat) => {
                        if !header_sent {
                            catalog = new_cat;
                            if catalog.video.is_some() && catalog.audio.is_some() {
                                encode_flv_preamble_with_pref(&catalog, true, true, pref, &mut tag_parts, &mut staging)?;
                                header_sent = true;
                                flush_http_chunk(&mut queue, &mut staging, &mut write_half).await?;
                            }
                        } else {
                            let meta_changed = match (&new_cat.metadata, &catalog.metadata) {
                                (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                                (Some(_), None) => true,
                                _ => false,
                            };
                            if meta_changed {
                                encode_metadata_tag_with_pref(
                                    new_cat.metadata.as_deref(),
                                    Some(&new_cat),
                                    0,
                                    pref,
                                    &mut staging,
                                );
                            }
                            if new_cat.video != catalog.video {
                                if let Some(v) = &new_cat.video {
                                    encode_video_seq_tag_with_pref(v, pref, &mut tag_parts, &mut staging);
                                }
                            }
                            if new_cat.audio != catalog.audio {
                                if let Some(a) = &new_cat.audio {
                                    encode_audio_seq_tag_with_pref(a, pref, &mut tag_parts, &mut staging);
                                }
                            }
                            if meta_changed || (new_cat.video != catalog.video && new_cat.metadata.is_some()) {
                                if let Some(meta) = &new_cat.metadata {
                                    encode_color_info_tag(meta, pref, &mut tag_parts, &mut staging);
                                }
                            }
                            catalog = new_cat;
                            flush_http_chunk(&mut queue, &mut staging, &mut write_half).await?;
                        }
                    }
                    ReadBatch::Frames { items, .. } => {
                        if !header_sent {
                            let mut has_video = catalog.video.is_some()
                                || items.iter().any(|f| matches!(f.payload, FramePayload::Video { .. }));
                            let mut has_audio = catalog.audio.is_some()
                                || items.iter().any(|f| matches!(f.payload, FramePayload::Audio { .. }));
                            if !has_video && !has_audio {
                                has_video = true;
                                has_audio = true;
                            }
                            encode_flv_preamble_with_pref(&catalog, has_audio, has_video, pref, &mut tag_parts, &mut staging)?;
                            header_sent = true;
                        }
                        for frame in &items {
                            encode_media_frame_with_pref(frame, Some(&catalog), pref, &mut tag_parts, &mut staging)?;
                        }
                        flush_http_chunk(&mut queue, &mut staging, &mut write_half).await?;
                    }
                    ReadBatch::Closed => {
                        queue.push(Bytes::from_static(b"0\r\n\r\n"));
                        let _ = queue.flush_vectored(&mut write_half, WRITE_TIMEOUT).await;
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}

async fn flush_http_chunk<W: AsyncWrite + Unpin>(
    queue: &mut VectoredPacketQueue,
    staging: &mut SmallVec<[Bytes; 64]>,
    writer: &mut W,
) -> std::io::Result<()> {
    let payload_len: usize = staging.iter().map(|b| b.len()).sum();
    if payload_len == 0 {
        return Ok(());
    }
    queue.push(Bytes::from(format!("{payload_len:x}\r\n")));
    for chunk in staging.drain(..) {
        queue.push(chunk);
    }
    queue.push(Bytes::from_static(b"\r\n"));
    queue.flush_vectored(writer, WRITE_TIMEOUT).await?;
    Ok(())
}

pub fn encode_flv_preamble(
    catalog: &TrackCatalog,
    has_audio: bool,
    has_video: bool,
    out: &mut SmallVec<[Bytes; 64]>,
) -> Result<(), HttpFlvError> {
    let mut parts = SmallVec::new();
    encode_flv_preamble_with_pref(
        catalog,
        has_audio,
        has_video,
        FlvMuxPreference::default(),
        &mut parts,
        out,
    )
}

pub fn encode_flv_preamble_with_pref(
    catalog: &TrackCatalog,
    has_audio: bool,
    has_video: bool,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    out: &mut SmallVec<[Bytes; 64]>,
) -> Result<(), HttpFlvError> {
    let flags = (if has_audio { 0x04 } else { 0 }) | (if has_video { 0x01 } else { 0 });
    out.push(Bytes::copy_from_slice(&[
        b'F', b'L', b'V', 0x01, flags, 0, 0, 0, 9, 0, 0, 0, 0,
    ]));
    if catalog.metadata.is_some() || catalog.video.is_some() || catalog.audio.is_some() {
        encode_metadata_tag_with_pref(catalog.metadata.as_deref(), Some(catalog), 0, pref, out);
    }
    if let Some(v) = &catalog.video {
        encode_video_seq_tag_with_pref(v, pref, parts, out);
    }
    if let Some(a) = &catalog.audio {
        encode_audio_seq_tag_with_pref(a, pref, parts, out);
    }
    if let Some(meta) = &catalog.metadata {
        encode_color_info_tag(meta, pref, parts, out);
    }
    Ok(())
}

#[inline]
fn put_flv_tag_header(dst: &mut [u8], tag_type: u8, data_size: u32, timestamp_ms: u32) {
    dst[0] = tag_type;
    dst[1] = (data_size >> 16) as u8;
    dst[2] = (data_size >> 8) as u8;
    dst[3] = data_size as u8;
    dst[4] = (timestamp_ms >> 16) as u8;
    dst[5] = (timestamp_ms >> 8) as u8;
    dst[6] = timestamp_ms as u8;
    dst[7] = (timestamp_ms >> 24) as u8;
    dst[8] = 0;
    dst[9] = 0;
    dst[10] = 0;
}

fn append_flv_tag_from_parts(
    tag_type: u8,
    timestamp_ms: u32,
    parts: &mut SmallVec<[Bytes; 16]>,
    out: &mut SmallVec<[Bytes; 64]>,
) {
    let data_size: usize = parts.iter().map(Bytes::len).sum();
    if data_size == 0 {
        parts.clear();
        return;
    }
    let data_size_u32 = data_size as u32;
    let mut hdr = [0u8; 11];
    put_flv_tag_header(&mut hdr, tag_type, data_size_u32, timestamp_ms);
    out.push(Bytes::copy_from_slice(&hdr));
    for chunk in parts.drain(..) {
        out.push(chunk);
    }
    out.push(Bytes::copy_from_slice(&(11 + data_size_u32).to_be_bytes()));
}

fn encode_metadata_tag_with_pref(
    frame: Option<&MediaFrame>,
    catalog: Option<&TrackCatalog>,
    timestamp_ms: u32,
    pref: FlvMuxPreference,
    out: &mut SmallVec<[Bytes; 64]>,
) {
    let Some(body) = encode_on_metadata_body(frame, catalog, pref) else {
        return;
    };
    let data_size = body.len() as u32;
    let mut hdr = [0u8; 11];
    put_flv_tag_header(&mut hdr, TAG_SCRIPT, data_size, timestamp_ms);
    out.push(Bytes::copy_from_slice(&hdr));
    out.push(body);
    out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
}

fn encode_color_info_tag(
    meta: &MediaFrame,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    out: &mut SmallVec<[Bytes; 64]>,
) {
    encode_color_info_body(meta, pref, parts);
    append_flv_tag_from_parts(TAG_VIDEO, 0, parts, out);
}

pub fn encode_video_seq_tag(cfg: &VideoCodecConfig, out: &mut SmallVec<[Bytes; 64]>) {
    let mut parts = SmallVec::new();
    encode_video_seq_tag_with_pref(cfg, FlvMuxPreference::default(), &mut parts, out);
}

pub fn encode_video_seq_tag_with_pref(
    cfg: &VideoCodecConfig,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    out: &mut SmallVec<[Bytes; 64]>,
) {
    encode_video_seq_body(cfg, pref, parts);
    append_flv_tag_from_parts(TAG_VIDEO, 0, parts, out);
}

pub fn encode_audio_seq_tag(cfg: &AudioCodecConfig, out: &mut SmallVec<[Bytes; 64]>) {
    let mut parts = SmallVec::new();
    encode_audio_seq_tag_with_pref(cfg, FlvMuxPreference::default(), &mut parts, out);
}

pub fn encode_audio_seq_tag_with_pref(
    cfg: &AudioCodecConfig,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    out: &mut SmallVec<[Bytes; 64]>,
) {
    encode_audio_seq_body(cfg, pref, parts);
    append_flv_tag_from_parts(TAG_AUDIO, 0, parts, out);
}

pub fn encode_media_frame(
    frame: &MediaFrame,
    out: &mut SmallVec<[Bytes; 64]>,
) -> Result<(), HttpFlvError> {
    let mut parts = SmallVec::new();
    encode_media_frame_with_pref(frame, None, FlvMuxPreference::default(), &mut parts, out)
}

pub fn encode_media_frame_with_pref(
    frame: &MediaFrame,
    catalog: Option<&TrackCatalog>,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    out: &mut SmallVec<[Bytes; 64]>,
) -> Result<(), HttpFlvError> {
    let dts_ms_i64 = Rational::rescale(frame.dts_us, Rational::US, Rational::MS).max(0);
    let dts_ms = dts_ms_i64 as u32;

    match &frame.payload {
        FramePayload::Video {
            codec,
            is_keyframe,
            units,
            ..
        } => {
            let pts_ms_i64 = Rational::rescale(frame.pts_us, Rational::US, Rational::MS);
            let cts_ms = (pts_ms_i64 - dts_ms_i64).clamp(-0x80_0000, 0x7F_FFFF) as i32;
            encode_video_frame_body(*codec, *is_keyframe, units, cts_ms, pref, parts);
            append_flv_tag_from_parts(TAG_VIDEO, dts_ms, parts, out);
        }
        FramePayload::Audio { codec, data } => {
            encode_audio_frame_body(*codec, data, pref, parts);
            append_flv_tag_from_parts(TAG_AUDIO, dts_ms, parts, out);
        }
        FramePayload::MetaData { .. } => {
            encode_metadata_tag_with_pref(Some(frame), catalog, dts_ms, pref, out);
            encode_color_info_tag(frame, pref, parts, out);
        }
    }
    Ok(())
}
