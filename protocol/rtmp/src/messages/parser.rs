use {
    super::{
        define::{msg_type_id, RtmpMessageData},
        errors::MessageError,
    },
    crate::{
        chunk::ChunkInfo,
        protocol_control_messages::reader::ProtocolControlMessageReader,
        user_control_messages::reader::EventMessagesReader,
    },
    bytes::Buf,
    xflv::amf0::{amf0_markers, amf0_reader::Amf0Reader},
};

pub struct MessageParser {
    chunk_info: ChunkInfo,
}

impl MessageParser {
    pub fn new(chunk_info: ChunkInfo) -> Self {
        Self { chunk_info }
    }

    pub fn parse(self) -> Result<Option<RtmpMessageData>, MessageError> {
        match self.chunk_info.message_header.msg_type_id {
            msg_type_id::COMMAND_AMF0 | msg_type_id::COMMAND_AMF3 => {
                let mut payload: &[u8] = &self.chunk_info.payload;
                if self.chunk_info.message_header.msg_type_id == msg_type_id::COMMAND_AMF3 {
                    let _ = payload.try_get_u8()?;
                }
                let mut amf_reader = Amf0Reader::new(payload);

                let command_name = amf_reader.read_with_type(amf0_markers::STRING)?;
                let transaction_id = amf_reader.read_with_type(amf0_markers::NUMBER)?;

                // The third value can be an object or NULL object
                let command_obj = match amf_reader.read_with_type(amf0_markers::OBJECT) {
                    Ok(val) => val,
                    Err(_) => amf_reader.read_with_type(amf0_markers::NULL)?,
                };

                let others = amf_reader.read_all()?;

                return Ok(Some(RtmpMessageData::Amf0Command {
                    command_name,
                    transaction_id,
                    command_object: command_obj,
                    others,
                }));
            }

            msg_type_id::AUDIO => {
                tracing::trace!(
                    "receive audio msg , msg length is{}\n",
                    self.chunk_info.message_header.msg_length
                );

                return Ok(Some(RtmpMessageData::AudioData {
                    data: self.chunk_info.payload,
                }));
            }
            msg_type_id::VIDEO => {
                tracing::trace!(
                    "receive video msg , msg length is{}\n",
                    self.chunk_info.message_header.msg_length
                );
                return Ok(Some(RtmpMessageData::VideoData {
                    data: self.chunk_info.payload,
                }));
            }
            msg_type_id::USER_CONTROL_EVENT => {
                tracing::trace!(
                    "receive user control event msg , msg length is{}\n",
                    self.chunk_info.message_header.msg_length
                );
                let data = EventMessagesReader::new(&self.chunk_info.payload).parse_event()?;
                return Ok(Some(data));
            }
            msg_type_id::SET_CHUNK_SIZE => {
                let chunk_size =
                    ProtocolControlMessageReader::new(&self.chunk_info.payload)
                        .read_set_chunk_size()?;
                return Ok(Some(RtmpMessageData::SetChunkSize { chunk_size }));
            }
            msg_type_id::ABORT => {
                let chunk_stream_id =
                    ProtocolControlMessageReader::new(&self.chunk_info.payload)
                        .read_abort_message()?;
                return Ok(Some(RtmpMessageData::AbortMessage { chunk_stream_id }));
            }
            msg_type_id::ACKNOWLEDGEMENT => {
                let sequence_number =
                    ProtocolControlMessageReader::new(&self.chunk_info.payload)
                        .read_acknowledgement()?;
                return Ok(Some(RtmpMessageData::Acknowledgement { sequence_number }));
            }
            msg_type_id::WIN_ACKNOWLEDGEMENT_SIZE => {
                let size = ProtocolControlMessageReader::new(&self.chunk_info.payload)
                    .read_window_acknowledgement_size()?;
                return Ok(Some(RtmpMessageData::WindowAcknowledgementSize { size }));
            }
            msg_type_id::SET_PEER_BANDWIDTH => {
                let properties = ProtocolControlMessageReader::new(&self.chunk_info.payload)
                    .read_set_peer_bandwidth()?;
                return Ok(Some(RtmpMessageData::SetPeerBandwidth { properties }));
            }
            msg_type_id::DATA_AMF0 | msg_type_id::DATA_AMF3 => {
                return Ok(Some(RtmpMessageData::AmfData {
                    raw_data: self.chunk_info.payload,
                }));
            }

            msg_type_id::SHARED_OBJ_AMF3 | msg_type_id::SHARED_OBJ_AMF0 => {}

            msg_type_id::AGGREGATE => {}

            _ => {}
        }
        tracing::warn!(
            "the msg_type_id is not processed: {}",
            self.chunk_info.message_header.msg_type_id
        );
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::MessageParser;
    use crate::chunk::unpacketizer::{ChunkUnpacketizer, UnpackResult};
    use crate::messages::define::RtmpMessageData;

    #[test]
    fn test_message_parse() {
        let mut unpacker = ChunkUnpacketizer::new();

        let data: [u8; 205] = [
            2, 0, 0, 0, 0, 0, 4, 1, 0, 0, 0, 0, 0, 0, 16, 0, // set chunk size = 4096
            // connect
            3, // |format+csid|
            0, 0, 0, // timestamp
            0, 0, 177, // msg_length
            20,  // msg_type_id 0x14
            0, 0, 0, 0, // msg_stream_id
            2, 0, 7, 99, 111, 110, 110, 101, 99, 116, 0, 63, 240, 0, 0, 0, 0, 0, 0, // body
            3, 0, 3, 97, 112, 112, 2, 0, 6, 104, 97, 114, 108, 97, 110, 0, 4, 116, 121, 112, 101,
            2, 0, 10, 110, 111, 110, 112, 114, 105, 118, 97, 116, 101, 0, 8, 102, 108, 97, 115,
            104, 86, 101, 114, 2, 0, 31, 70, 77, 76, 69, 47, 51, 46, 48, 32, 40, 99, 111, 109, 112,
            97, 116, 105, 98, 108, 101, 59, 32, 70, 77, 83, 99, 47, 49, 46, 48, 41, 0, 6, 115, 119,
            102, 85, 114, 108, 2, 0, 28, 114, 116, 109, 112, 58, 47, 47, 108, 111, 99, 97, 108,
            104, 111, 115, 116, 58, 49, 57, 51, 53, 47, 104, 97, 114, 108, 97, 110, 0, 5, 116, 99,
            85, 114, 108, 2, 0, 28, 114, 116, 109, 112, 58, 47, 47, 108, 111, 99, 97, 108, 104,
            111, 115, 116, 58, 49, 57, 51, 53, 47, 104, 97, 114, 108, 97, 110, 0, 0, 9,
        ];

        unpacker.extend_data(&data[..]);

        let mut parsed_count = 0;
        loop {
            let rv = match unpacker.read_chunk() {
                Ok(UnpackResult::NotEnoughBytes) | Err(_) => break,
                Ok(val) => val,
            };

            if let UnpackResult::ChunkInfo(chunk_info) = rv {
                let msg = MessageParser::new(chunk_info).parse().unwrap().unwrap();
                if let RtmpMessageData::SetChunkSize { chunk_size } = &msg {
                    unpacker.update_max_chunk_size(*chunk_size as usize);
                }
                parsed_count += 1;
            }
        }
        assert_eq!(parsed_count, 2);
    }
}
