use {
    super::errors::ControlMessagesError,
    crate::messages::define::msg_type_id,
    byteorder::BigEndian,
    bytesio::bytes_writer::BytesWriter,
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

pub struct ProtocolControlMessagesWriter<'a, W> {
    writer: BytesWriter,
    io: &'a mut W,
}

impl<'a, W: AsyncWrite + Unpin> ProtocolControlMessagesWriter<'a, W> {
    pub fn new(io: &'a mut W) -> Self {
        Self {
            writer: BytesWriter::new(),
            io,
        }
    }

    async fn flush(&mut self) -> Result<(), ControlMessagesError> {
        let out = self.writer.extract_current_bytes();
        self.io.write_all(&out).await?;
        self.io.flush().await?;
        Ok(())
    }

    pub fn write_control_message_header(
        &mut self,
        msg_type_id: u8,
        len: u32,
    ) -> Result<(), ControlMessagesError> {
        self.writer.write_u8(0x02)?;
        self.writer.write_u24::<BigEndian>(0)?;
        self.writer.write_u24::<BigEndian>(len)?;
        self.writer.write_u8(msg_type_id)?;
        self.writer.write_u32::<BigEndian>(0)?;
        Ok(())
    }

    pub async fn write_set_chunk_size(
        &mut self,
        chunk_size: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::SET_CHUNK_SIZE, 4)?;
        self.writer
            .write_u32::<BigEndian>(chunk_size & 0x7FFFFFFF)?;
        self.flush().await
    }

    pub async fn write_abort_message(
        &mut self,
        chunk_stream_id: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::ABORT, 4)?;
        self.writer.write_u32::<BigEndian>(chunk_stream_id)?;
        self.flush().await
    }

    pub async fn write_acknowledgement(
        &mut self,
        sequence_number: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::ACKNOWLEDGEMENT, 4)?;
        self.writer.write_u32::<BigEndian>(sequence_number)?;
        self.flush().await
    }

    pub async fn write_window_acknowledgement_size(
        &mut self,
        window_size: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::WIN_ACKNOWLEDGEMENT_SIZE, 4)?;
        self.writer.write_u32::<BigEndian>(window_size)?;
        self.flush().await
    }

    pub async fn write_set_peer_bandwidth(
        &mut self,
        window_size: u32,
        limit_type: u8,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::SET_PEER_BANDWIDTH, 5)?;
        self.writer.write_u32::<BigEndian>(window_size)?;
        self.writer.write_u8(limit_type)?;
        self.flush().await
    }
}
