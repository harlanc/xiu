use {
    super::{define, errors::EventMessagesError},
    crate::messages::define::msg_type_id,
    byteorder::BigEndian,
    bytesio::bytes_writer::BytesWriter,
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

pub struct EventMessagesWriter<'a, W> {
    writer: BytesWriter,
    io: &'a mut W,
}

impl<'a, W: AsyncWrite + Unpin> EventMessagesWriter<'a, W> {
    pub fn new(io: &'a mut W) -> Self {
        Self {
            writer: BytesWriter::new(),
            io,
        }
    }

    async fn flush(&mut self) -> Result<(), EventMessagesError> {
        let out = self.writer.extract_current_bytes();
        self.io.write_all(&out).await?;
        self.io.flush().await?;
        Ok(())
    }

    fn write_control_message_header(&mut self, len: u32) -> Result<(), EventMessagesError> {
        self.writer.write_u8(0x02)?;
        self.writer.write_u24::<BigEndian>(0)?;
        self.writer.write_u24::<BigEndian>(len)?;
        self.writer.write_u8(msg_type_id::USER_CONTROL_EVENT)?;
        self.writer.write_u32::<BigEndian>(0)?;
        Ok(())
    }

    pub async fn write_stream_begin(&mut self, stream_id: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6)?;
        self.writer
            .write_u16::<BigEndian>(define::RTMP_EVENT_STREAM_BEGIN)?;
        self.writer.write_u32::<BigEndian>(stream_id)?;
        self.flush().await
    }

    pub async fn write_stream_eof(&mut self, stream_id: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6)?;
        self.writer
            .write_u16::<BigEndian>(define::RTMP_EVENT_STREAM_EOF)?;
        self.writer.write_u32::<BigEndian>(stream_id)?;
        self.flush().await
    }

    pub async fn write_stream_dry(&mut self, stream_id: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6)?;
        self.writer
            .write_u16::<BigEndian>(define::RTMP_EVENT_STREAM_DRY)?;
        self.writer.write_u32::<BigEndian>(stream_id)?;
        self.flush().await
    }

    pub async fn write_set_buffer_length(
        &mut self,
        stream_id: u32,
        ms: u32,
    ) -> Result<(), EventMessagesError> {
        self.write_control_message_header(10)?;
        self.writer
            .write_u16::<BigEndian>(define::RTMP_EVENT_SET_BUFFER_LENGTH)?;
        self.writer.write_u32::<BigEndian>(stream_id)?;
        self.writer.write_u32::<BigEndian>(ms)?;
        self.flush().await
    }

    pub async fn write_stream_is_record(
        &mut self,
        stream_id: u32,
    ) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6)?;
        self.writer
            .write_u16::<BigEndian>(define::RTMP_EVENT_STREAM_IS_RECORDED)?;
        self.writer.write_u32::<BigEndian>(stream_id)?;
        self.flush().await
    }

    pub async fn write_ping_request(&mut self, timestamp: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6)?;
        self.writer
            .write_u16::<BigEndian>(define::RTMP_EVENT_PING)?;
        self.writer.write_u32::<BigEndian>(timestamp)?;
        self.flush().await
    }

    pub async fn write_ping_response(&mut self, timestamp: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6)?;
        self.writer
            .write_u16::<BigEndian>(define::RTMP_EVENT_PONG)?;
        self.writer.write_u32::<BigEndian>(timestamp)?;
        self.flush().await
    }
}
