use {
    super::{define, errors::EventMessagesError},
    crate::{messages::define::msg_type_id, utils::buf::put_u24_be},
    bytes::{BufMut, BytesMut},
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

pub struct EventMessagesWriter<'a, W> {
    buf: BytesMut,
    io: &'a mut W,
}

impl<'a, W: AsyncWrite + Unpin> EventMessagesWriter<'a, W> {
    pub fn new(io: &'a mut W) -> Self {
        Self {
            buf: BytesMut::with_capacity(24),
            io,
        }
    }

    async fn flush(&mut self) -> Result<(), EventMessagesError> {
        self.io.write_all(&self.buf).await?;
        self.buf.clear();
        self.io.flush().await?;
        Ok(())
    }

    fn write_control_message_header(&mut self, len: u32) {
        self.buf.clear();
        self.buf.put_u8(0x02);
        put_u24_be(&mut self.buf, 0);
        put_u24_be(&mut self.buf, len);
        self.buf.put_u8(msg_type_id::USER_CONTROL_EVENT);
        self.buf.put_u32(0);
    }

    pub async fn write_stream_begin(&mut self, stream_id: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6);
        self.buf.put_u16(define::RTMP_EVENT_STREAM_BEGIN);
        self.buf.put_u32(stream_id);
        self.flush().await
    }

    pub async fn write_stream_eof(&mut self, stream_id: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6);
        self.buf.put_u16(define::RTMP_EVENT_STREAM_EOF);
        self.buf.put_u32(stream_id);
        self.flush().await
    }

    pub async fn write_stream_dry(&mut self, stream_id: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6);
        self.buf.put_u16(define::RTMP_EVENT_STREAM_DRY);
        self.buf.put_u32(stream_id);
        self.flush().await
    }

    pub async fn write_set_buffer_length(
        &mut self,
        stream_id: u32,
        ms: u32,
    ) -> Result<(), EventMessagesError> {
        self.write_control_message_header(10);
        self.buf.put_u16(define::RTMP_EVENT_SET_BUFFER_LENGTH);
        self.buf.put_u32(stream_id);
        self.buf.put_u32(ms);
        self.flush().await
    }

    pub async fn write_stream_is_record(
        &mut self,
        stream_id: u32,
    ) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6);
        self.buf.put_u16(define::RTMP_EVENT_STREAM_IS_RECORDED);
        self.buf.put_u32(stream_id);
        self.flush().await
    }

    pub async fn write_ping_request(&mut self, timestamp: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6);
        self.buf.put_u16(define::RTMP_EVENT_PING);
        self.buf.put_u32(timestamp);
        self.flush().await
    }

    pub async fn write_ping_response(&mut self, timestamp: u32) -> Result<(), EventMessagesError> {
        self.write_control_message_header(6);
        self.buf.put_u16(define::RTMP_EVENT_PONG);
        self.buf.put_u32(timestamp);
        self.flush().await
    }
}
