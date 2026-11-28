use bytes::Bytes;
use indexmap::IndexMap;
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use xflv::amf0::{amf0_writer::Amf0Writer, Amf0ValueType};
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, Rational, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{ReadBatch, RingReader, TrackCatalog};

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

/// Streams a `RingReader` as chunked HTTP-FLV over split TCP halves using `writev` (`VectoredPacketQueue`).
pub async fn stream_flv_session(
    mut read_half: OwnedReadHalf,
    mut write_half: OwnedWriteHalf,
    mut reader: RingReader,
) -> Result<(), HttpFlvError> {
    let mut queue = VectoredPacketQueue::new();
    queue.push(Bytes::from_static(HTTP_OK_CHUNKED_FLV));
    queue.flush_vectored(&mut write_half, WRITE_TIMEOUT).await?;

    let mut staging: SmallVec<[Bytes; 64]> = SmallVec::new();
    let mut catalog = Arc::new(TrackCatalog::default());
    let mut header_sent = false;
    let mut eof_probe = [0u8; 64];

    loop {
        tokio::select! {
            biased;
            read_res = read_half.read(&mut eof_probe) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            batch = reader.next_batch(32) => {
                match batch {
                    ReadBatch::TracksUpdated(new_cat) => {
                        if !header_sent {
                            catalog = new_cat;
                            if catalog.video.is_some() && catalog.audio.is_some() {
                                encode_flv_preamble(&catalog, true, true, &mut staging)?;
                                header_sent = true;
                                flush_http_chunk(&mut queue, &mut staging, &mut write_half).await?;
                            }
                        } else {
                            if new_cat.video != catalog.video {
                                if let Some(v) = &new_cat.video {
                                    encode_video_seq_tag(v, &mut staging);
                                }
                            }
                            if new_cat.audio != catalog.audio {
                                if let Some(a) = &new_cat.audio {
                                    encode_audio_seq_tag(a, &mut staging);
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
                            encode_flv_preamble(&catalog, has_audio, has_video, &mut staging)?;
                            header_sent = true;
                        }
                        for frame in &items {
                            encode_media_frame(frame, &mut staging)?;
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
    let flags = (if has_audio { 0x04 } else { 0 }) | (if has_video { 0x01 } else { 0 });
    out.push(Bytes::copy_from_slice(&[
        b'F', b'L', b'V', 0x01, flags, 0, 0, 0, 9, 0, 0, 0, 0,
    ]));
    if let Some(meta) = &catalog.metadata {
        encode_metadata_tag(meta, 0, out)?;
    }
    if let Some(v) = &catalog.video {
        encode_video_seq_tag(v, out);
    }
    if let Some(a) = &catalog.audio {
        encode_audio_seq_tag(a, out);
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

fn json_to_amf0(val: &serde_json::Value) -> Option<Amf0ValueType> {
    match val {
        serde_json::Value::Null => Some(Amf0ValueType::Null),
        serde_json::Value::Bool(b) => Some(Amf0ValueType::Boolean(*b)),
        serde_json::Value::Number(n) => n.as_f64().map(Amf0ValueType::Number),
        serde_json::Value::String(s) => Some(Amf0ValueType::UTF8String(s.clone())),
        serde_json::Value::Object(map) => {
            let mut obj = IndexMap::with_capacity(map.len());
            for (k, v) in map {
                if let Some(av) = json_to_amf0(v) {
                    obj.insert(k.clone(), av);
                }
            }
            Some(Amf0ValueType::Object(obj))
        }
        serde_json::Value::Array(_) => None,
    }
}

fn encode_metadata_tag(
    frame: &MediaFrame,
    timestamp_ms: u32,
    out: &mut SmallVec<[Bytes; 64]>,
) -> Result<(), HttpFlvError> {
    let FramePayload::MetaData { properties } = &frame.payload else {
        return Ok(());
    };
    let mut amf_map = IndexMap::with_capacity(properties.len());
    for (k, v) in properties.iter() {
        if let Some(av) = json_to_amf0(v) {
            amf_map.insert(k.clone(), av);
        }
    }
    let mut writer = Amf0Writer::new();
    writer.write_string(&String::from("onMetaData"))?;
    writer.write_eacm_array(&amf_map)?;
    let body = writer.extract_current_bytes().freeze();
    let data_size = body.len() as u32;
    let mut hdr = [0u8; 11];
    put_flv_tag_header(&mut hdr, TAG_SCRIPT, data_size, timestamp_ms);
    out.push(Bytes::copy_from_slice(&hdr));
    out.push(body);
    out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
    Ok(())
}

pub fn encode_video_seq_tag(cfg: &VideoCodecConfig, out: &mut SmallVec<[Bytes; 64]>) {
    match cfg {
        VideoCodecConfig::H264 { sps, pps, .. } => {
            let profile_idc = sps.get(1).copied().unwrap_or(0x42);
            let profile_compat = sps.get(2).copied().unwrap_or(0x00);
            let level_idc = sps.get(3).copied().unwrap_or(0x1f);
            let mut avcc = Vec::with_capacity(16 + sps.len() + pps.len());
            avcc.extend_from_slice(&[0x01, profile_idc, profile_compat, level_idc, 0xff, 0xe1]);
            avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            avcc.extend_from_slice(sps);
            avcc.push(0x01);
            avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
            avcc.extend_from_slice(pps);
            if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134) {
                avcc.extend_from_slice(&[0xfd, 0xf8, 0xf8, 0x00]);
            }
            let data_size = (5 + avcc.len()) as u32;
            let mut hdr = [0u8; 16];
            put_flv_tag_header(&mut hdr[..11], TAG_VIDEO, data_size, 0);
            hdr[11] = 0x17;
            out.push(Bytes::copy_from_slice(&hdr));
            out.push(Bytes::from(avcc));
            out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
        }
        VideoCodecConfig::H265 { vps, sps, pps, .. } => {
            let mut hvcc = Vec::with_capacity(48 + vps.len() + sps.len() + pps.len());
            hvcc.push(0x01);
            hvcc.extend_from_slice(&[0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78]);
            hvcc.extend_from_slice(&[0xf0, 0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x03]);
            for (nalu_type, unit) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
                hvcc.extend_from_slice(&[0x80 | nalu_type, 0x00, 0x01]);
                hvcc.extend_from_slice(&(unit.len() as u16).to_be_bytes());
                hvcc.extend_from_slice(unit);
            }
            let data_size = (5 + hvcc.len()) as u32;
            let mut hdr = [0u8; 16];
            put_flv_tag_header(&mut hdr[..11], TAG_VIDEO, data_size, 0);
            hdr[11] = 0x1c;
            out.push(Bytes::copy_from_slice(&hdr));
            out.push(Bytes::from(hvcc));
            out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
        }
        VideoCodecConfig::Av1 { raw_av1c, .. } => {
            let data_size = (5 + raw_av1c.len()) as u32;
            let mut hdr = [0u8; 16];
            put_flv_tag_header(&mut hdr[..11], TAG_VIDEO, data_size, 0);
            hdr[11..16].copy_from_slice(&[0x90, b'a', b'v', b'0', b'1']);
            out.push(Bytes::copy_from_slice(&hdr));
            out.push(raw_av1c.clone());
            out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
        }
    }
}

pub fn encode_audio_seq_tag(cfg: &AudioCodecConfig, out: &mut SmallVec<[Bytes; 64]>) {
    if let AudioCodecConfig::Aac { asc, .. } = cfg {
        let data_size = (2 + asc.len()) as u32;
        let mut hdr = [0u8; 13];
        put_flv_tag_header(&mut hdr[..11], TAG_AUDIO, data_size, 0);
        hdr[11] = 0xAF;
        hdr[12] = 0x00;
        out.push(Bytes::copy_from_slice(&hdr));
        out.push(asc.clone());
        out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
    }
}

pub fn encode_media_frame(
    frame: &MediaFrame,
    out: &mut SmallVec<[Bytes; 64]>,
) -> Result<(), HttpFlvError> {
    let dts_ms_i64 = Rational::rescale(frame.dts_us, Rational::US, Rational::MS).max(0);
    let dts_ms = dts_ms_i64 as u32;

    match &frame.payload {
        FramePayload::Video { codec, is_keyframe, units, .. } => {
            if units.is_empty() {
                return Ok(());
            }
            let pts_ms_i64 = Rational::rescale(frame.pts_us, Rational::US, Rational::MS);
            let cts_ms = (pts_ms_i64 - dts_ms_i64).clamp(-0x80_0000, 0x7F_FFFF) as i32;
            match codec {
                VideoCodec::H264 | VideoCodec::H265 => {
                    let codec_id = if *codec == VideoCodec::H264 { 7 } else { 12 };
                    let frame_type = if *is_keyframe { 1 } else { 2 };
                    let body_len: usize = units.iter().map(|u| 4 + u.len()).sum();
                    let data_size = (5 + body_len) as u32;
                    let mut hdr = [0u8; 16];
                    put_flv_tag_header(&mut hdr[..11], TAG_VIDEO, data_size, dts_ms);
                    hdr[11] = (frame_type << 4) | codec_id;
                    hdr[12] = 0x01;
                    hdr[13] = (cts_ms >> 16) as u8;
                    hdr[14] = (cts_ms >> 8) as u8;
                    hdr[15] = cts_ms as u8;
                    out.push(Bytes::copy_from_slice(&hdr));
                    for u in units.iter() {
                        out.push(Bytes::copy_from_slice(&(u.len() as u32).to_be_bytes()));
                        out.push(u.clone());
                    }
                    out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
                }
                VideoCodec::Av1 => {
                    let frame_type = if *is_keyframe { 1 } else { 2 };
                    let body_len: usize = units.iter().map(|u| u.len()).sum();
                    let data_size = (5 + body_len) as u32;
                    let mut hdr = [0u8; 16];
                    put_flv_tag_header(&mut hdr[..11], TAG_VIDEO, data_size, dts_ms);
                    hdr[11..16].copy_from_slice(&[0x80 | (frame_type << 4) | 0x03, b'a', b'v', b'0', b'1']);
                    out.push(Bytes::copy_from_slice(&hdr));
                    for u in units.iter() {
                        out.push(u.clone());
                    }
                    out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
                }
            }
        }
        FramePayload::Audio { codec, data } => match codec {
            AudioCodec::Aac => {
                let data_size = (2 + data.len()) as u32;
                let mut hdr = [0u8; 13];
                put_flv_tag_header(&mut hdr[..11], TAG_AUDIO, data_size, dts_ms);
                hdr[11] = 0xAF;
                hdr[12] = 0x01;
                out.push(Bytes::copy_from_slice(&hdr));
                out.push(data.clone());
                out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
            }
            AudioCodec::Pcma | AudioCodec::Pcmu | AudioCodec::Opus => {
                let flags = match codec {
                    AudioCodec::Pcma => 0x72,
                    AudioCodec::Pcmu => 0x82,
                    AudioCodec::Opus => 0xDF,
                    AudioCodec::Aac => unreachable!(),
                };
                let data_size = (1 + data.len()) as u32;
                let mut hdr = [0u8; 12];
                put_flv_tag_header(&mut hdr[..11], TAG_AUDIO, data_size, dts_ms);
                hdr[11] = flags;
                out.push(Bytes::copy_from_slice(&hdr));
                out.push(data.clone());
                out.push(Bytes::copy_from_slice(&(11 + data_size).to_be_bytes()));
            }
        },
        FramePayload::MetaData { .. } => {
            encode_metadata_tag(frame, dts_ms, out)?;
        }
    }
    Ok(())
}
