use bytes::Bytes;
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::watch;
use xflv::{
    amf0::Amf0ValueType,
    eflv::{
        encode_audio_frame_body, encode_audio_seq_body, encode_color_info_body,
        encode_on_metadata_body, encode_video_frame_body, encode_video_seq_body, FlvMuxPreference,
    },
};
use xiu_core::io::VectoredPacketQueue;
use xiu_core::media::{
    AudioCodecConfig, FramePayload, MediaFrame, Rational, VideoCodecConfig,
};
use xiu_core::ring::{default_merged_write_window, ReadBatch, RingReader, TrackCatalog};

use super::errors::SessionError;
use crate::chunk::{
    define::csid_type,
    unpacketizer::{ChunkUnpacketizer, UnpackResult},
};
use crate::messages::{
    define::{msg_type_id, RtmpMessageData},
    parser::MessageParser,
};
use crate::netconnection::writer::NetConnection;

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Streams a `RingReader` over split TCP halves using default Enhanced RTMP preferences.
pub async fn stream_rtmp_session(
    read_half: &mut OwnedReadHalf,
    write_half: &mut OwnedWriteHalf,
    unpacketizer: &mut ChunkUnpacketizer,
    reader: RingReader,
    msg_stream_id: u32,
    out_chunk_size: usize,
) -> Result<(), SessionError> {
    stream_rtmp_session_with_pref(
        read_half,
        write_half,
        unpacketizer,
        reader,
        msg_stream_id,
        out_chunk_size,
        FlvMuxPreference::default(),
        false,
        None,
    )
    .await
}

/// Streams a `RingReader` over split TCP halves with negotiated `FlvMuxPreference` and graceful `ReconnectRequest` support.
#[allow(clippy::too_many_arguments)]
pub async fn stream_rtmp_session_with_pref(
    read_half: &mut OwnedReadHalf,
    write_half: &mut OwnedWriteHalf,
    unpacketizer: &mut ChunkUnpacketizer,
    mut reader: RingReader,
    msg_stream_id: u32,
    out_chunk_size: usize,
    pref: FlvMuxPreference,
    supports_reconnect: bool,
    mut shutdown: Option<watch::Receiver<bool>>,
) -> Result<(), SessionError> {
    let mut queue = VectoredPacketQueue::new();
    let mut parts: SmallVec<[Bytes; 16]> = SmallVec::new();
    let mut catalog = Arc::new(TrackCatalog::default());
    let mut inbound_buf = [0u8; 512];
    let mw_window = default_merged_write_window();

    loop {
        tokio::select! {
            biased;
            _ = wait_optional_shutdown(&mut shutdown) => {
                if supports_reconnect {
                    let _ = NetConnection::new(write_half)
                        .write_reconnect_request(None, "Server is shutting down.")
                        .await;
                }
                break;
            }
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
            batch = reader.next_batch_coalesced(32, mw_window, 32 * 1024) => {
                match batch {
                    ReadBatch::TracksUpdated(new_cat) => {
                        let meta_changed = match (&new_cat.metadata, &catalog.metadata) {
                            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                            (Some(_), None) => true,
                            _ => false,
                        };
                        let tracks_changed = new_cat.video != catalog.video || new_cat.audio != catalog.audio;
                        if meta_changed || (tracks_changed && new_cat.metadata.is_some()) {
                            encode_metadata_msg_with_pref(
                                new_cat.metadata.as_deref(),
                                Some(&new_cat),
                                0,
                                msg_stream_id,
                                out_chunk_size,
                                pref,
                                &mut parts,
                                &mut queue,
                            );
                        }
                        if new_cat.video != catalog.video {
                            if let Some(v) = &new_cat.video {
                                encode_video_seq_msg_with_pref(v, msg_stream_id, out_chunk_size, pref, &mut parts, &mut queue);
                            }
                        }
                        if new_cat.audio != catalog.audio {
                            if let Some(a) = &new_cat.audio {
                                encode_audio_seq_msg_with_pref(a, msg_stream_id, out_chunk_size, pref, &mut parts, &mut queue);
                            }
                        }
                        if meta_changed || (new_cat.video != catalog.video && new_cat.metadata.is_some()) {
                            if let Some(meta) = &new_cat.metadata {
                                encode_color_info_msg(meta, msg_stream_id, out_chunk_size, pref, &mut parts, &mut queue);
                            }
                        }
                        catalog = new_cat;
                        flush_rtmp_queue(&mut queue, write_half).await?;
                    }
                    ReadBatch::Frames { items, .. } => {
                        for frame in &items {
                            encode_media_frame_msg_with_pref(
                                frame,
                                Some(&catalog),
                                msg_stream_id,
                                out_chunk_size,
                                pref,
                                &mut parts,
                                &mut queue,
                            )?;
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

async fn wait_optional_shutdown(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(r) => {
            while !*r.borrow_and_update() {
                if r.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        }
        None => std::future::pending::<()>().await,
    }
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
                        others,
                        ..
                    } => {
                        if cmd == "deleteStream" || cmd == "closeStream" {
                            return Ok(true);
                        }
                        if cmd == "onStatus" {
                            if let Some(Amf0ValueType::Object(obj) | Amf0ValueType::EcmaArray(obj)) =
                                others.first()
                            {
                                if matches!(
                                    obj.get("code"),
                                    Some(Amf0ValueType::UTF8String(c))
                                        if c == "NetConnection.Connect.ReconnectRequest"
                                ) {
                                    return Ok(true);
                                }
                            }
                        }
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
    queue.flush_vectored(write_half, WRITE_TIMEOUT).await?;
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

#[allow(clippy::too_many_arguments)]
fn encode_metadata_msg_with_pref(
    frame: Option<&MediaFrame>,
    catalog: Option<&TrackCatalog>,
    timestamp_ms: u32,
    msg_stream_id: u32,
    max_chunk_size: usize,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    let Some(body) = encode_on_metadata_body(frame, catalog, pref) else {
        return;
    };
    parts.clear();
    parts.push(body);
    encode_rtmp_message(
        csid_type::DATA_AMF0_AMF3 as u8,
        timestamp_ms,
        msg_type_id::DATA_AMF0,
        msg_stream_id,
        parts,
        max_chunk_size,
        queue,
    );
}

fn encode_color_info_msg(
    meta: &MediaFrame,
    msg_stream_id: u32,
    max_chunk_size: usize,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    encode_color_info_body(meta, pref, parts);
    if !parts.is_empty() {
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
}

pub fn encode_video_seq_msg(
    cfg: &VideoCodecConfig,
    msg_stream_id: u32,
    max_chunk_size: usize,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    encode_video_seq_msg_with_pref(
        cfg,
        msg_stream_id,
        max_chunk_size,
        FlvMuxPreference::default(),
        parts,
        queue,
    );
}

pub fn encode_video_seq_msg_with_pref(
    cfg: &VideoCodecConfig,
    msg_stream_id: u32,
    max_chunk_size: usize,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    encode_video_seq_body(cfg, pref, parts);
    if !parts.is_empty() {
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
}

pub fn encode_audio_seq_msg(
    cfg: &AudioCodecConfig,
    msg_stream_id: u32,
    max_chunk_size: usize,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    encode_audio_seq_msg_with_pref(
        cfg,
        msg_stream_id,
        max_chunk_size,
        FlvMuxPreference::default(),
        parts,
        queue,
    );
}

pub fn encode_audio_seq_msg_with_pref(
    cfg: &AudioCodecConfig,
    msg_stream_id: u32,
    max_chunk_size: usize,
    pref: FlvMuxPreference,
    parts: &mut SmallVec<[Bytes; 16]>,
    queue: &mut VectoredPacketQueue,
) {
    encode_audio_seq_body(cfg, pref, parts);
    if !parts.is_empty() {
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
    encode_media_frame_msg_with_pref(
        frame,
        None,
        msg_stream_id,
        max_chunk_size,
        FlvMuxPreference::default(),
        parts,
        queue,
    )
}

pub fn encode_media_frame_msg_with_pref(
    frame: &MediaFrame,
    catalog: Option<&TrackCatalog>,
    msg_stream_id: u32,
    max_chunk_size: usize,
    pref: FlvMuxPreference,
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
            let pts_ms_i64 = Rational::rescale(frame.pts_us, Rational::US, Rational::MS);
            let cts_ms = (pts_ms_i64 - dts_ms_i64).clamp(-0x80_0000, 0x7F_FFFF) as i32;
            encode_video_frame_body(*codec, *is_keyframe, units, cts_ms, pref, parts);
            if !parts.is_empty() {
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
        }
        FramePayload::Audio { codec, data } => {
            encode_audio_frame_body(*codec, data, pref, parts);
            if !parts.is_empty() {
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
        }
        FramePayload::MetaData { .. } => {
            encode_metadata_msg_with_pref(
                Some(frame),
                catalog,
                dts_ms,
                msg_stream_id,
                max_chunk_size,
                pref,
                parts,
                queue,
            );
            encode_color_info_msg(frame, msg_stream_id, max_chunk_size, pref, parts, queue);
        }
    }
    Ok(())
}
