use {
    super::{
        define,
        errors::{UnpackError, UnpackErrorValue},
        ChunkBasicHeader, ChunkInfo, ChunkMessageHeader, ExtendTimestampType,
    },
    crate::{
        messages::define::msg_type_id,
        utils::buf::{try_get_u24_be, try_split_to},
    },
    bytes::{Buf, BytesMut},
    std::{cmp::min, collections::HashMap, fmt, vec::Vec},
};

const PARSE_ERROR_NUMVER: usize = 5;

#[derive(Eq, PartialEq, Debug)]
pub enum UnpackResult {
    ChunkBasicHeaderResult(ChunkBasicHeader),
    ChunkMessageHeaderResult(ChunkMessageHeader),
    ChunkInfo(ChunkInfo),
    Chunks(Vec<ChunkInfo>),
    Success,
    NotEnoughBytes,
    Empty,
}

#[derive(Copy, Clone, Debug)]
enum ChunkReadState {
    ReadBasicHeader = 1,
    ReadMessageHeader = 2,
    ReadExtendedTimestamp = 3,
    ReadMessagePayload = 4,
    Finish = 5,
}

impl fmt::Display for ChunkReadState {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ChunkReadState::ReadBasicHeader => write!(f, "ReadBasicHeader"),
            ChunkReadState::ReadMessageHeader => write!(f, "ReadMessageHeader"),
            ChunkReadState::ReadExtendedTimestamp => write!(f, "ReadExtendedTimestamp"),
            ChunkReadState::ReadMessagePayload => write!(f, "ReadMessagePayload"),
            ChunkReadState::Finish => write!(f, "Finish"),
        }
    }
}

#[derive(Copy, Clone, Debug)]
enum MessageHeaderReadState {
    ReadTimeStamp = 1,
    ReadMsgLength = 2,
    ReadMsgTypeID = 3,
    ReadMsgStreamID = 4,
}

pub struct ChunkUnpacketizer {
    buf: BytesMut,

    // We use this member to generate a complete message:
    // - basic_header:   the 2 fields will be updated from each chunk.
    // - message_header: whose fields need to be updated for current chunk
    //                   depends on the format id from basic header.
    //                   Each field can inherit the value from the previous chunk.
    // - payload:        If the message's payload size is longer than the max chunk size,
    //                   the whole payload will be split into several chunks.
    pub current_chunk_info: ChunkInfo,
    chunk_message_headers: HashMap<u32, ChunkMessageHeader>,
    chunk_read_state: ChunkReadState,
    msg_header_read_state: MessageHeaderReadState,
    max_chunk_size: usize,
    chunk_index: u32,
    pub session_type: u8,
    parse_error_number: usize,
}

impl Default for ChunkUnpacketizer {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkUnpacketizer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
            current_chunk_info: ChunkInfo::default(),
            chunk_message_headers: HashMap::new(),
            chunk_read_state: ChunkReadState::ReadBasicHeader,
            msg_header_read_state: MessageHeaderReadState::ReadTimeStamp,
            max_chunk_size: define::INIT_CHUNK_SIZE as usize,
            chunk_index: 0,
            session_type: 0,
            parse_error_number: 0,
        }
    }

    pub fn extend_data(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);

        tracing::trace!(
            "extend_data length: {}: content:{:X?}",
            self.buf.len(),
            &self.buf[..]
        );
    }

    pub fn update_max_chunk_size(&mut self, chunk_size: usize) {
        tracing::trace!("update max chunk size: {}", chunk_size);
        self.max_chunk_size = chunk_size;
    }

    pub fn read_chunks(&mut self) -> Result<UnpackResult, UnpackError> {
        let mut chunks: Vec<ChunkInfo> = Vec::new();

        loop {
            match self.read_chunk() {
                Ok(UnpackResult::ChunkInfo(chunk_info)) => {
                    let msg_type_id = chunk_info.message_header.msg_type_id;
                    chunks.push(chunk_info);

                    // If the chunk_size is changed, break immediately so caller can update chunk_size.
                    if msg_type_id == msg_type_id::SET_CHUNK_SIZE {
                        break;
                    }
                }
                Ok(UnpackResult::NotEnoughBytes) => break,
                Ok(_) => continue,
                Err(err) => match err.value {
                    UnpackErrorValue::NeedMoreData(_) | UnpackErrorValue::EmptyChunks => break,
                    UnpackErrorValue::CannotParse | UnpackErrorValue::UnknowReadState => {
                        return Err(err);
                    }
                },
            }
        }

        if !chunks.is_empty() {
            Ok(UnpackResult::Chunks(chunks))
        } else {
            Err(UnpackError {
                value: UnpackErrorValue::EmptyChunks,
            })
        }
    }

    /******************************************************************************
     * 5.3.1 Chunk Format
     * Each chunk consists of a header and data. The header itself has three parts:
     * +--------------+----------------+--------------------+--------------+
     * | Basic Header | Message Header | Extended Timestamp | Chunk Data |
     * +--------------+----------------+--------------------+--------------+
     * |<------------------- Chunk Header ----------------->|
     ******************************************************************************/
    pub fn read_chunk(&mut self) -> Result<UnpackResult, UnpackError> {
        let mut result: UnpackResult = UnpackResult::Empty;

        self.chunk_index += 1;

        loop {
            result = match self.chunk_read_state {
                ChunkReadState::ReadBasicHeader => self.read_basic_header()?,
                ChunkReadState::ReadMessageHeader => self.read_message_header()?,
                ChunkReadState::ReadExtendedTimestamp => self.read_extended_timestamp()?,
                ChunkReadState::ReadMessagePayload => self.read_message_payload()?,
                ChunkReadState::Finish => {
                    self.chunk_read_state = ChunkReadState::ReadBasicHeader;
                    break;
                }
            };
            if matches!(result, UnpackResult::NotEnoughBytes) {
                break;
            }
        }

        Ok(result)
    }

    pub fn print_current_basic_header(&mut self) {
        tracing::trace!(
            "print_current_basic_header, csid: {},format id: {}",
            self.current_chunk_info.basic_header.chunk_stream_id,
            self.current_chunk_info.basic_header.format
        );
    }

    /******************************************************************
     * 5.3.1.1. Chunk Basic Header
     * Chunk Basic Header field may be 1, 2, or 3 bytes, depending on CSID:
     * - CSID 2..=63:   1 byte  |fmt(2b)|csid(6b)|
     * - CSID 64..=319: 2 bytes |fmt(2b)|0| + |csid - 64|
     * - CSID 64..=65599: 3 bytes |fmt(2b)|1| + |csid - 64 (16-bit LE)|
     ***********************************************************************/
    pub fn read_basic_header(&mut self) -> Result<UnpackResult, UnpackError> {
        let Some(&byte) = self.buf.first() else {
            return Ok(UnpackResult::NotEnoughBytes);
        };

        let format_id = (byte >> 6) & 0b0000_0011;
        let low6 = byte & 0b0011_1111;
        let hdr_len = match low6 {
            0 => 2,
            1 => 3,
            _ => 1,
        };
        if self.buf.len() < hdr_len {
            return Ok(UnpackResult::NotEnoughBytes);
        }

        let csid = match low6 {
            0 => 64 + u32::from(self.buf[1]),
            1 => 64 + u32::from(self.buf[1]) + u32::from(self.buf[2]) * 256,
            _ => u32::from(low6),
        };
        self.buf.advance(hdr_len);

        if csid != self.current_chunk_info.basic_header.chunk_stream_id {
            tracing::trace!(
                "read_basic_header, chunk stream id update, new: {}, old:{}, byte: {}",
                csid,
                self.current_chunk_info.basic_header.chunk_stream_id,
                byte
            );
            match self.chunk_message_headers.get_mut(&csid) {
                Some(header) => {
                    self.current_chunk_info.message_header = header.clone();
                    self.print_current_basic_header();
                }
                None => {
                    if format_id != 0 {
                        tracing::warn!(
                            "The chunk stream id: {}'s first chunk format is {}.",
                            csid,
                            format_id
                        );

                        if self.parse_error_number > PARSE_ERROR_NUMVER {
                            return Err(UnpackError {
                                value: UnpackErrorValue::CannotParse,
                            });
                        }
                        self.parse_error_number += 1;
                    } else {
                        self.parse_error_number = 0;
                    }
                }
            }
        }

        if format_id == 0 {
            self.current_message_header().timestamp_delta = 0;
        }
        self.current_chunk_info.basic_header.chunk_stream_id = csid;
        self.current_chunk_info.basic_header.format = format_id;
        self.print_current_basic_header();

        self.chunk_read_state = ChunkReadState::ReadMessageHeader;

        Ok(UnpackResult::ChunkBasicHeaderResult(ChunkBasicHeader::new(
            format_id, csid,
        )))
    }

    fn current_message_header(&mut self) -> &mut ChunkMessageHeader {
        &mut self.current_chunk_info.message_header
    }

    fn print_current_message_header(&self, state: ChunkReadState) {
        tracing::trace!(
            "print_current_basic_header state {}, timestamp:{}, timestamp delta:{}, msg length: {},msg type id: {}, msg stream id:{}",
            state,
            self.current_chunk_info.message_header.timestamp,
            self.current_chunk_info.message_header.timestamp_delta,
            self.current_chunk_info.message_header.msg_length,
            self.current_chunk_info.message_header.msg_type_id,
            self.current_chunk_info.message_header.msg_streamd_id
        );
    }

    pub fn read_message_header(&mut self) -> Result<UnpackResult, UnpackError> {
        tracing::trace!(
            "read_message_header, data left in buffer: {}",
            self.buf.len(),
        );

        // Reset extended_timestamp_type for type 0, 1, 2; for type 3 this field is
        // inherited from the most recent chunk 0, 1, or 2 (5.3.1.3).
        if self.current_chunk_info.basic_header.format != 3 {
            self.current_message_header().extended_timestamp_type = ExtendTimestampType::NONE;
        }

        match self.current_chunk_info.basic_header.format {
            // 5.3.1.2.1. Type 0 (11 bytes: timestamp u24 BE, msg_length u24 BE, msg_type_id u8, msg_stream_id u32 LE)
            0 => {
                loop {
                    match self.msg_header_read_state {
                        MessageHeaderReadState::ReadTimeStamp => {
                            self.current_message_header().timestamp =
                                try_get_u24_be(&mut self.buf)?;
                            self.msg_header_read_state = MessageHeaderReadState::ReadMsgLength;
                        }
                        MessageHeaderReadState::ReadMsgLength => {
                            self.current_message_header().msg_length =
                                try_get_u24_be(&mut self.buf)?;

                            tracing::trace!(
                                "read_message_header format 0, msg_length: {}",
                                self.current_message_header().msg_length,
                            );
                            self.msg_header_read_state = MessageHeaderReadState::ReadMsgTypeID;
                        }
                        MessageHeaderReadState::ReadMsgTypeID => {
                            self.current_message_header().msg_type_id = self.buf.try_get_u8()?;

                            tracing::trace!(
                                "read_message_header format 0, msg_type_id: {}",
                                self.current_message_header().msg_type_id
                            );
                            self.msg_header_read_state = MessageHeaderReadState::ReadMsgStreamID;
                        }
                        MessageHeaderReadState::ReadMsgStreamID => {
                            self.current_message_header().msg_streamd_id =
                                self.buf.try_get_u32_le()?;
                            self.msg_header_read_state = MessageHeaderReadState::ReadTimeStamp;
                            break;
                        }
                    }
                }

                if self.current_message_header().timestamp >= 0xFFFFFF {
                    self.current_message_header().extended_timestamp_type =
                        ExtendTimestampType::FORMAT0;
                }
            }
            // 5.3.1.2.2. Type 1 (7 bytes: timestamp_delta u24 BE, msg_length u24 BE, msg_type_id u8)
            1 => {
                loop {
                    match self.msg_header_read_state {
                        MessageHeaderReadState::ReadTimeStamp => {
                            self.current_message_header().timestamp_delta =
                                try_get_u24_be(&mut self.buf)?;
                            self.msg_header_read_state = MessageHeaderReadState::ReadMsgLength;
                        }
                        MessageHeaderReadState::ReadMsgLength => {
                            self.current_message_header().msg_length =
                                try_get_u24_be(&mut self.buf)?;

                            tracing::trace!(
                                "read_message_header format 1, msg_length: {}",
                                self.current_message_header().msg_length
                            );
                            self.msg_header_read_state = MessageHeaderReadState::ReadMsgTypeID;
                        }
                        MessageHeaderReadState::ReadMsgTypeID => {
                            self.current_message_header().msg_type_id = self.buf.try_get_u8()?;

                            tracing::trace!(
                                "read_message_header format 1, msg_type_id: {}",
                                self.current_message_header().msg_type_id
                            );
                            self.msg_header_read_state = MessageHeaderReadState::ReadTimeStamp;
                            break;
                        }
                        MessageHeaderReadState::ReadMsgStreamID => {
                            self.msg_header_read_state = MessageHeaderReadState::ReadTimeStamp;
                            return Err(UnpackError {
                                value: UnpackErrorValue::UnknowReadState,
                            });
                        }
                    }
                }

                if self.current_message_header().timestamp_delta >= 0xFFFFFF {
                    self.current_message_header().extended_timestamp_type =
                        ExtendTimestampType::FORMAT12;
                }
            }
            // 5.3.1.2.3. Type 2 (3 bytes: timestamp_delta u24 BE)
            2 => {
                tracing::trace!(
                    "read_message_header format 2, msg_type_id: {}",
                    self.current_message_header().msg_type_id
                );
                self.current_message_header().timestamp_delta = try_get_u24_be(&mut self.buf)?;

                if self.current_message_header().timestamp_delta >= 0xFFFFFF {
                    self.current_message_header().extended_timestamp_type =
                        ExtendTimestampType::FORMAT12;
                }
            }

            _ => {}
        }

        self.chunk_read_state = ChunkReadState::ReadExtendedTimestamp;
        self.print_current_message_header(ChunkReadState::ReadMessageHeader);

        Ok(UnpackResult::Success)
    }

    pub fn read_extended_timestamp(&mut self) -> Result<UnpackResult, UnpackError> {
        match self.current_message_header().extended_timestamp_type {
            ExtendTimestampType::FORMAT0 => {
                self.current_message_header().timestamp = self.buf.try_get_u32()?;
            }
            ExtendTimestampType::FORMAT12 => {
                self.current_message_header().timestamp_delta = self.buf.try_get_u32()?;
            }
            ExtendTimestampType::NONE => {}
        }

        let cur_format_id = self.current_chunk_info.basic_header.format;
        if cur_format_id == 1
            || cur_format_id == 2
            || (cur_format_id == 3 && self.current_chunk_info.payload.is_empty())
        {
            let timestamp = self.current_message_header().timestamp;
            let timestamp_delta = self.current_message_header().timestamp_delta;

            let (cur_abs_timestamp, is_overflow) = timestamp.overflowing_add(timestamp_delta);
            if is_overflow {
                tracing::warn!(
                    "The current timestamp is overflow, current basic header: {:?}, current message header: {:?}, payload len: {}, abs timestamp: {}",
                    self.current_chunk_info.basic_header,
                    self.current_chunk_info.message_header,
                    self.current_chunk_info.payload.len(),
                    cur_abs_timestamp
                );
            }
            self.current_message_header().timestamp = cur_abs_timestamp;
        }

        self.chunk_read_state = ChunkReadState::ReadMessagePayload;
        self.print_current_message_header(ChunkReadState::ReadExtendedTimestamp);

        Ok(UnpackResult::Success)
    }

    pub fn read_message_payload(&mut self) -> Result<UnpackResult, UnpackError> {
        let whole_msg_length = self.current_message_header().msg_length as usize;
        let cur_payload_len = self.current_chunk_info.payload.len();
        let remaining_bytes = whole_msg_length.saturating_sub(cur_payload_len);

        tracing::trace!(
            "read_message_payload whole msg length: {} and remaining bytes need to be read: {}",
            whole_msg_length,
            remaining_bytes
        );

        let need_read_length = if whole_msg_length > self.max_chunk_size {
            min(remaining_bytes, self.max_chunk_size)
        } else {
            remaining_bytes
        };

        tracing::trace!(
            "read_message_payload buffer len:{}, need_read_length: {}",
            self.buf.len(),
            need_read_length
        );

        let payload_data = try_split_to(&mut self.buf, need_read_length)?;
        if cur_payload_len == 0 && payload_data.len() == whole_msg_length {
            self.current_chunk_info.payload = payload_data;
        } else {
            self.current_chunk_info
                .payload
                .extend_from_slice(&payload_data);
        }

        tracing::trace!(
            "read_message_payload current msg payload len:{}",
            self.current_chunk_info.payload.len()
        );

        if self.current_chunk_info.payload.len() == whole_msg_length {
            self.chunk_read_state = ChunkReadState::Finish;
            let payload = std::mem::take(&mut self.current_chunk_info.payload);
            let chunk_info = ChunkInfo {
                basic_header: self.current_chunk_info.basic_header.clone(),
                message_header: self.current_chunk_info.message_header.clone(),
                payload,
            };

            let csid = self.current_chunk_info.basic_header.chunk_stream_id;
            self.chunk_message_headers
                .insert(csid, self.current_chunk_info.message_header.clone());

            return Ok(UnpackResult::ChunkInfo(chunk_info));
        }

        self.chunk_read_state = ChunkReadState::ReadBasicHeader;

        Ok(UnpackResult::Success)
    }
}

#[cfg(test)]
mod tests {
    use super::{ChunkInfo, ChunkUnpacketizer, UnpackResult};
    use bytes::BytesMut;

    #[test]
    fn test_set_chunk_size() {
        let mut unpacker = ChunkUnpacketizer::new();

        let data: [u8; 16] = [
            2, // |format+csid|
            0, 0, 0, // timestamp
            0, 0, 4, // msg_length
            1, // msg_type_id
            0, 0, 0, 0, // msg_stream_id
            0, 0, 10, 0, // body
        ];

        unpacker.extend_data(&data[..]);

        let rv = unpacker.read_chunk();

        let mut body = BytesMut::new();
        body.extend_from_slice(&[0, 0, 10, 0]);

        let expected = ChunkInfo::new(2, 0, 0, 4, 1, 0, body);

        assert_eq!(
            rv.unwrap(),
            UnpackResult::ChunkInfo(expected),
            "not correct"
        );
    }
}
