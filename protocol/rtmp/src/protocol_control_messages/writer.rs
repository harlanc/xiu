use {
    super::errors::ControlMessagesError,
    crate::{messages::define::msg_type_id, utils::buf::put_u24_be},
    bytes::{BufMut, BytesMut},
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

pub struct ProtocolControlMessagesWriter<'a, W> {
    buf: BytesMut,
    io: &'a mut W,
}

impl<'a, W: AsyncWrite + Unpin> ProtocolControlMessagesWriter<'a, W> {
    pub fn new(io: &'a mut W) -> Self {
        Self {
            buf: BytesMut::with_capacity(24),
            io,
        }
    }

    async fn flush(&mut self) -> Result<(), ControlMessagesError> {
        self.io.write_all(&self.buf).await?;
        self.buf.clear();
        self.io.flush().await?;
        Ok(())
    }

    pub fn write_control_message_header(&mut self, msg_type_id: u8, len: u32) {
        self.buf.clear();
        self.buf.put_u8(0x02);
        put_u24_be(&mut self.buf, 0);
        put_u24_be(&mut self.buf, len);
        self.buf.put_u8(msg_type_id);
        self.buf.put_u32(0);
    }

    pub async fn write_set_chunk_size(
        &mut self,
        chunk_size: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::SET_CHUNK_SIZE, 4);
        self.buf.put_u32(chunk_size & 0x7FFFFFFF);
        self.flush().await
    }

    pub async fn write_abort_message(
        &mut self,
        chunk_stream_id: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::ABORT, 4);
        self.buf.put_u32(chunk_stream_id);
        self.flush().await
    }

    pub async fn write_acknowledgement(
        &mut self,
        sequence_number: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::ACKNOWLEDGEMENT, 4);
        self.buf.put_u32(sequence_number);
        self.flush().await
    }

    pub async fn write_window_acknowledgement_size(
        &mut self,
        window_size: u32,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::WIN_ACKNOWLEDGEMENT_SIZE, 4);
        self.buf.put_u32(window_size);
        self.flush().await
    }

    pub async fn write_set_peer_bandwidth(
        &mut self,
        window_size: u32,
        limit_type: u8,
    ) -> Result<(), ControlMessagesError> {
        self.write_control_message_header(msg_type_id::SET_PEER_BANDWIDTH, 5);
        self.buf.put_u32(window_size);
        self.buf.put_u8(limit_type);
        self.flush().await
    }
}
