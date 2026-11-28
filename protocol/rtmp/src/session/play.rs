use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use bytesio::{
    bytesio::{NetType, TNetIO},
    bytesio_errors::{BytesIOError, BytesIOErrorValue},
};
use indexmap::IndexMap;
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::Mutex;
use xflv::amf0::{amf0_writer::Amf0Writer, Amf0ValueType};
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{
    AudioCodec, AudioCodecConfig, FramePayload, MediaFrame, Rational, VideoCodec, VideoCodecConfig,
};
use xiu_core::ring::{ReadBatch, RingReader, TrackCatalog};

use super::errors::{SessionError, SessionErrorValue};
use crate::chunk::{
    define::csid_type,
    unpacketizer::{ChunkUnpacketizer, UnpackResult},
};
use crate::messages::{
    define::{msg_type_id, RtmpMessageData},
    parser::MessageParser,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct SharedWriteHalf(pub Arc<Mutex<Option<OwnedWriteHalf>>>);

#[async_trait]
impl TNetIO for SharedWriteHalf {
    fn get_net_type(&self) -> NetType {
        NetType::TCP
    }

    async fn write(&mut self, bytes: Bytes) -> Result<(), BytesIOError> {
        let mut guard = self.0.lock().await;
        let writer = guard.as_mut().ok_or(BytesIOError {
            value: BytesIOErrorValue::NoneReturn,
        })?;
        writer.write_all(&bytes).await?;
        writer.flush().await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<BytesMut, BytesIOError> {
        Err(BytesIOError {
            value: BytesIOErrorValue::NoneReturn,
        })
    }

    async fn read_timeout(&mut self, _duration: Duration) -> Result<BytesMut, BytesIOError> {
        self.read().await
    }
}

/// Streams a `RingReader` over split TCP halves as RTMP chunks using `VectoredPacketQueue` (`writev`).
pub async fn stream_rtmp_session(
    read_half: &mut OwnedReadHalf,
    write_half: &mut OwnedWriteHalf,
    unpacketizer: &mut ChunkUnpacketizer,
    mut reader: RingReader,
    msg_stream_id: u32,
    out_chunk_size: usize,
) -> Result<(), SessionError> {
    let mut queue = VectoredPacketQueue::new();
    let mut parts: SmallVec<[Bytes; 16]> = SmallVec::new();
    let mut catalog = Arc::new(TrackCatalog::default());
    let mut inbound_buf = [0u8; 512];

    loop {
        tokio::select! {
            biased;
            read_res = read_half.read(&mut inbound_buf) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if handle_inbound_play_control(unpacketizer, &inbound_buf[..n])? {
                            break;
                        }
                    }
                }
            }
            batch = reader.next_batch(32) => {
                match batch {
                    ReadBatch::TracksUpdated(new_cat) => {
                        let meta_changed = match (&new_cat.metadata, &catalog.metadata) {
                            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                            (Some(_), None) => true,
                            _ => false,
                        };
                        if meta_changed {
                            if let Some(meta) = &new_cat.metadata {
                                encode_metadata_msg(meta, 0, msg_stream_id, out_chunk_size, &mut parts, &mut queue)?;
                            }
                        }
                        if new_cat.video != catalog.video {
                            if let Some(v) = &new_cat.video {
                                encode_video_seq_msg(v, msg_stream_id, out_chunk_size, &mut parts, &mut queue);
                            }
                        }
                        if new_cat.audio != catalog.audio {
                            if let Some(a) = &new_cat.audio {
                                encode_audio_seq_msg(a, msg_stream_id, out_chunk_size, &mut parts, &mut queue);
                            }
                        }
                        catalog = new_cat;
                        flush_rtmp_queue(&mut queue, write_half).await?;
                    }
                    ReadBatch::Frames { items, .. } => {
                        for frame in &items {
                            encode_media_frame_msg(frame, msg_stream_id, out_chunk_size, &mut parts, &mut queue)?;
                        }
                        flush_rtmp_queue(&mut queue, write_half).await?;
                    }
                    ReadBatch::Closed => break,
                }
            }
        }
    }

    Ok(())
}

fn handle_inbound_play_control(
    unpacketizer: &mut ChunkUnpacketizer,
    data: &[u8],
) -> Result<bool, SessionError> {
    unpacketizer.extend_data(data);
    while let Ok(UnpackResult::Chunks(chunks)) = unpacketizer.read_chunks() {
        for chunk_info in chunks {
            if let Ok(Some(msg)) = MessageParser::new(chunk_info).parse() {
                match msg {
                    RtmpMessageData::SetChunkSize { chunk_size } => {
                        unpacketizer.update_max_chunk_size(chunk_size as usize);
                    }
                    RtmpMessageData::Amf0Command {
                        command_name: Amf0ValueType::UTF8String(cmd),
                        ..
                    } if cmd == "deleteStream" || cmd == "closeStream" => {
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(false)
}

async fn flush_rtmp_queue(
    queue: &mut VectoredPacketQueue,
    write_half: &mut OwnedWriteHalf,
) -> Result<(), SessionError> {
    if queue.is_empty() {
        return Ok(());
    }
    queue
        .flush_vectored(write_half, WRITE_TIMEOUT)
        .await
        .map_err(|io_err| SessionError {
            value: SessionErrorValue::BytesIOError(BytesIOError {
                value: BytesIOErrorValue::IOError(io_err),
            }),
        })?;
    Ok(())
}

/// Zero-copy RTMP Type-0 + Type-3 chunk framing directly into `VectoredPacketQueue`.
pub fn encode_rtmp_message(
    csid: u8,
    timestamp_ms: u32,
    msg_type_id: u8,
    msg_stream_id: u32,
    parts: &[Bytes],
    max_chunk_size: usize,
    queue: &mut VectoredPacketQueue,
) {
    let msg_len: usize = parts.iter().map(|p| p.len()).sum();
    if msg_len == 0 {
        return;
    }

    let has_ext_ts = timestamp_ms >= 0xFF_FFFF;
    let ts_24 = if has_ext_ts { 0xFF_FFFF } else { timestamp_ms };

    let mut hdr = [0u8; 16];
    hdr[0] = csid & 0x3f;
    hdr[1] = (ts_24 >> 16) as u8;
    hdr[2] = (ts_24 >> 8) as u8;
    hdr[3] = ts_24 as u8;
    hdr[4] = (msg_len >> 16) as u8;
    hdr[5] = (msg_len >> 8) as u8;
    hdr[6] = msg_len as u8;
    hdr[7] = msg_type_id;
    hdr[8..12].copy_from_slice(&msg_stream_id.to_le_bytes());
    let hdr_len = if has_ext_ts {
        hdr[12..16].copy_from_slice(&timestamp_ms.to_be_bytes());
        16
    } else {
        12
    };
    queue.push(Bytes::copy_from_slice(&hdr[..hdr_len]));

    let mut cont = [0u8; 5];
    cont[0] = 0xC0 | (csid & 0x3f);
    let cont_len = if has_ext_ts {
        cont[1..5].copy_from_slice(&timestamp_ms.to_be_bytes());
        5
    } else {
        1
    };
    let cont_bytes = Bytes::copy_from_slice(&cont[..cont_len]);

    let chunk_cap = max_chunk_size.max(128);
    let mut chunk_rem = chunk_cap;
    let mut msg_rem = msg_len;

    for part in parts {
        let mut slice = part.clone();
        while !slice.is_empty() {
            let take = slice.len().min(chunk_rem);
            queue.push(slice.split_to(take));
            chunk_rem -= take;
            msg_rem -= take;
            if chunk_rem == 0 && msg_rem > 0 {
                queue.push(cont_bytes.clone());
                chunk_rem = chunk_cap;
            }
        }
    }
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

fn encode_metadata_msg(
    frame: &MediaFrame,
    timestamp_ms: u32,
    msg_stream_id: u32,
    max_chunk_size: usize,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) -> Result<(), SessionError> {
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
    parts.clear();
    parts.push(writer.extract_current_bytes().freeze());
    encode_rtmp_message(
        csid_type::DATA_AMF0_AMF3 as u8,
        timestamp_ms,
        msg_type_id::DATA_AMF0,
        msg_stream_id,
        parts,
        max_chunk_size,
        queue,
    );
    Ok(())
}

pub fn encode_video_seq_msg(
    cfg: &VideoCodecConfig,
    msg_stream_id: u32,
    max_chunk_size: usize,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    parts.clear();
    match cfg {
        VideoCodecConfig::H264 { sps, pps, .. } => {
            let profile_idc = sps.get(1).copied().unwrap_or(0x42);
            let profile_compat = sps.get(2).copied().unwrap_or(0x00);
            let level_idc = sps.get(3).copied().unwrap_or(0x1f);
            let mut body = Vec::with_capacity(21 + sps.len() + pps.len());
            body.extend_from_slice(&[0x17, 0x00, 0x00, 0x00, 0x00]);
            body.extend_from_slice(&[0x01, profile_idc, profile_compat, level_idc, 0xff, 0xe1]);
            body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            body.extend_from_slice(sps);
            body.push(0x01);
            body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
            body.extend_from_slice(pps);
            if matches!(
                profile_idc,
                100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134
            ) {
                body.extend_from_slice(&[0xfd, 0xf8, 0xf8, 0x00]);
            }
            parts.push(Bytes::from(body));
        }
        VideoCodecConfig::H265 { vps, sps, pps, .. } => {
            let mut body = Vec::with_capacity(53 + vps.len() + sps.len() + pps.len());
            body.extend_from_slice(&[0x1c, 0x00, 0x00, 0x00, 0x00, 0x01]);
            body.extend_from_slice(&[
                0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78,
            ]);
            body.extend_from_slice(&[0xf0, 0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x03]);
            for (nalu_type, unit) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
                body.extend_from_slice(&[0x80 | nalu_type, 0x00, 0x01]);
                body.extend_from_slice(&(unit.len() as u16).to_be_bytes());
                body.extend_from_slice(unit);
            }
            parts.push(Bytes::from(body));
        }
        VideoCodecConfig::Av1 { raw_av1c, .. } => {
            parts.push(Bytes::from_static(&[0x90, b'a', b'v', b'0', b'1']));
            parts.push(raw_av1c.clone());
        }
    }
    encode_rtmp_message(
        csid_type::VIDEO as u8,
        0,
        msg_type_id::VIDEO,
        msg_stream_id,
        parts,
        max_chunk_size,
        queue,
    );
}

pub fn encode_audio_seq_msg(
    cfg: &AudioCodecConfig,
    msg_stream_id: u32,
    max_chunk_size: usize,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    if let AudioCodecConfig::Aac { asc, .. } = cfg {
        parts.clear();
        parts.push(Bytes::from_static(&[0xAF, 0x00]));
        parts.push(asc.clone());
        encode_rtmp_message(
            csid_type::AUDIO as u8,
            0,
            msg_type_id::AUDIO,
            msg_stream_id,
            parts,
            max_chunk_size,
            queue,
        );
    }
}

pub fn encode_media_frame_msg(
    frame: &MediaFrame,
    msg_stream_id: u32,
    max_chunk_size: usize,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) -> Result<(), SessionError> {
    let dts_ms_i64 = Rational::rescale(frame.dts_us, Rational::US, Rational::MS).max(0);
    let dts_ms = dts_ms_i64 as u32;

    match &frame.payload {
        FramePayload::Video {
            codec,
            is_keyframe,
            units,
            ..
        } => {
            if units.is_empty() {
                return Ok(());
            }
            parts.clear();
            let pts_ms_i64 = Rational::rescale(frame.pts_us, Rational::US, Rational::MS);
            let cts_ms = (pts_ms_i64 - dts_ms_i64).clamp(-0x80_0000, 0x7F_FFFF) as i32;
            match codec {
                VideoCodec::H264 | VideoCodec::H265 => {
                    let codec_id = if *codec == VideoCodec::H264 { 7 } else { 12 };
                    let frame_type = if *is_keyframe { 1 } else { 2 };
                    let tag_hdr = [
                        (frame_type << 4) | codec_id,
                        0x01,
                        (cts_ms >> 16) as u8,
                        (cts_ms >> 8) as u8,
                        cts_ms as u8,
                    ];
                    parts.push(Bytes::copy_from_slice(&tag_hdr));
                    for u in units.iter() {
                        parts.push(Bytes::copy_from_slice(&(u.len() as u32).to_be_bytes()));
                        parts.push(u.clone());
                    }
                }
                VideoCodec::Av1 => {
                    let frame_type = if *is_keyframe { 1 } else { 2 };
                    parts.push(Bytes::copy_from_slice(&[
                        0x80 | (frame_type << 4) | 0x03,
                        b'a',
                        b'v',
                        b'0',
                        b'1',
                    ]));
                    for u in units.iter() {
                        parts.push(u.clone());
                    }
                }
            }
            encode_rtmp_message(
                csid_type::VIDEO as u8,
                dts_ms,
                msg_type_id::VIDEO,
                msg_stream_id,
                parts,
                max_chunk_size,
                queue,
            );
        }
        FramePayload::Audio { codec, data } => {
            parts.clear();
            match codec {
                AudioCodec::Aac => {
                    parts.push(Bytes::from_static(&[0xAF, 0x01]));
                    parts.push(data.clone());
                }
                AudioCodec::Pcma | AudioCodec::Pcmu | AudioCodec::Opus => {
                    let flags = match codec {
                        AudioCodec::Pcma => 0x72,
                        AudioCodec::Pcmu => 0x82,
                        AudioCodec::Opus => 0xDF,
                        AudioCodec::Aac => unreachable!(),
                    };
                    parts.push(Bytes::copy_from_slice(&[flags]));
                    parts.push(data.clone());
                }
            }
            encode_rtmp_message(
                csid_type::AUDIO as u8,
                dts_ms,
                msg_type_id::AUDIO,
                msg_stream_id,
                parts,
                max_chunk_size,
                queue,
            );
        }
        FramePayload::MetaData { .. } => {
            encode_metadata_msg(
                frame,
                dts_ms,
                msg_stream_id,
                max_chunk_size,
                parts,
                queue,
            )?;
        }
    }
    Ok(())
}
