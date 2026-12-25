use {
    super::{
        define::CHUNK_SIZE, errors::PackError, ChunkBasicHeader, ChunkHeader, ChunkInfo,
        ChunkMessageHeader, ExtendTimestampType,
    },
    crate::utils::buf::put_u24_be,
    bytes::{BufMut, BytesMut},
    std::collections::HashMap,
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

#[derive(Eq, PartialEq, Debug)]
pub enum PackResult {
    Success,
    NotEnoughBytes,
}

pub struct ChunkPacketizer<'a, W> {
    csid_2_chunk_header: HashMap<u32, ChunkHeader>,
    max_chunk_size: usize,
    buf: BytesMut,
    io: &'a mut W,
    extended_timestamp: Option<u32>,
}

impl<'a, W: AsyncWrite + Unpin> ChunkPacketizer<'a, W> {
    pub fn new(io: &'a mut W) -> Self {
        Self {
            csid_2_chunk_header: HashMap::new(),
            buf: BytesMut::new(),
            io,
            max_chunk_size: CHUNK_SIZE as usize,
            extended_timestamp: None,
        }
    }

    fn zip_chunk_header(&mut self, chunk_info: &mut ChunkInfo) -> PackResult {
        chunk_info.basic_header.format = 0;

        if let Some(pre_header) = self
            .csid_2_chunk_header
            .get_mut(&chunk_info.basic_header.chunk_stream_id)
        {
            let cur_msg_header = &mut chunk_info.message_header;
            let pre_msg_header = &mut pre_header.message_header;

            if cur_msg_header.timestamp < pre_msg_header.timestamp {
                tracing::warn!(
                    "Chunk stream id: {}, the current timestamp:{} is smaller than pre chunk timestamp: {}",
                    chunk_info.basic_header.chunk_stream_id,
                    cur_msg_header.timestamp,
                    pre_msg_header.timestamp
                );
            } else if cur_msg_header.msg_streamd_id == pre_msg_header.msg_streamd_id {
                chunk_info.basic_header.format = 1;
                cur_msg_header.timestamp_delta =
                    cur_msg_header.timestamp - pre_msg_header.timestamp;

                if cur_msg_header.msg_type_id == pre_msg_header.msg_type_id
                    && cur_msg_header.msg_length == pre_msg_header.msg_length
                {
                    chunk_info.basic_header.format = 2;
                    if cur_msg_header.timestamp_delta == pre_msg_header.timestamp_delta {
                        chunk_info.basic_header.format = 3;
                    }
                }
            }
        } else {
            assert_eq!(chunk_info.message_header.timestamp_delta, 0);
        }

        self.csid_2_chunk_header.insert(
            chunk_info.basic_header.chunk_stream_id,
            ChunkHeader {
                basic_header: chunk_info.basic_header.clone(),
                message_header: chunk_info.message_header.clone(),
            },
        );

        PackResult::Success
    }

    fn write_basic_header(&mut self, fmt: u8, csid: u32) {
        if csid >= 64 + 256 {
            self.buf.put_u8((fmt << 6) | 1);
            self.buf.put_u16_le((csid - 64) as u16);
        } else if csid >= 64 {
            self.buf.put_u8(fmt << 6);
            self.buf.put_u8((csid - 64) as u8);
        } else {
            self.buf.put_u8((fmt << 6) | csid as u8);
        }
    }

    fn write_message_header(
        &mut self,
        basic_header: &ChunkBasicHeader,
        message_header: &mut ChunkMessageHeader,
    ) {
        let message_header_timestamp: u32;
        (self.extended_timestamp, message_header_timestamp) = match basic_header.format {
            0 => {
                if message_header.timestamp >= 0xFFFFFF {
                    message_header.extended_timestamp_type = ExtendTimestampType::FORMAT0;
                    (Some(message_header.timestamp), 0xFFFFFF)
                } else {
                    (None, message_header.timestamp)
                }
            }
            1 | 2 => {
                if message_header.timestamp_delta >= 0xFFFFFF {
                    tracing::warn!(
                        "Now use extended timestamp for format {}, the value is: {}",
                        basic_header.format,
                        message_header.timestamp_delta
                    );
                    message_header.extended_timestamp_type = ExtendTimestampType::FORMAT12;
                    (Some(message_header.timestamp_delta), 0xFFFFFF)
                } else {
                    (None, message_header.timestamp_delta)
                }
            }
            _ => (None, 0),
        };

        match basic_header.format {
            0 => {
                put_u24_be(&mut self.buf, message_header_timestamp);
                put_u24_be(&mut self.buf, message_header.msg_length);
                self.buf.put_u8(message_header.msg_type_id);
                self.buf.put_u32_le(message_header.msg_streamd_id);
            }
            1 => {
                put_u24_be(&mut self.buf, message_header_timestamp);
                put_u24_be(&mut self.buf, message_header.msg_length);
                self.buf.put_u8(message_header.msg_type_id);
            }
            2 => {
                put_u24_be(&mut self.buf, message_header_timestamp);
            }
            _ => {}
        }
    }

    fn write_extended_timestamp(&mut self, timestamp: u32) {
        self.buf.put_u32(timestamp);
    }

    pub async fn write_chunk(&mut self, chunk_info: &mut ChunkInfo) -> Result<(), PackError> {
        self.buf.clear();
        self.zip_chunk_header(chunk_info);

        let mut whole_payload_size = chunk_info.payload.len();
        self.write_basic_header(
            chunk_info.basic_header.format,
            chunk_info.basic_header.chunk_stream_id,
        );
        self.write_message_header(&chunk_info.basic_header, &mut chunk_info.message_header);

        if let Some(extended_timestamp) = self.extended_timestamp {
            self.write_extended_timestamp(extended_timestamp);
        }

        while whole_payload_size > 0 {
            let cur_payload_size = whole_payload_size.min(self.max_chunk_size);
            let payload_bytes = chunk_info.payload.split_to(cur_payload_size);
            self.buf.extend_from_slice(&payload_bytes);
            whole_payload_size -= cur_payload_size;

            if whole_payload_size > 0 {
                self.write_basic_header(3, chunk_info.basic_header.chunk_stream_id);
                if let Some(extended_timestamp) = self.extended_timestamp {
                    self.write_extended_timestamp(extended_timestamp);
                }
            }
        }

        self.io.write_all(&self.buf).await?;
        self.buf.clear();
        self.io.flush().await?;
        Ok(())
    }
}
