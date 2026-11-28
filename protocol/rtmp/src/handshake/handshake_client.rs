use {
    super::{
        define, define::ClientHandshakeState, errors::HandshakeError,
        handshake_trait::THandshakeClient, utils,
    },
    byteorder::BigEndian,
    bytes::BytesMut,
    bytesio::{bytes_reader::BytesReader, bytes_writer::BytesWriter},
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

pub struct SimpleHandshakeClient {
    reader: BytesReader,
    writer: BytesWriter,
    s1_bytes: BytesMut,
    pub state: ClientHandshakeState,
}

impl Default for SimpleHandshakeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SimpleHandshakeClient {
    pub fn new() -> Self {
        Self {
            reader: BytesReader::new(BytesMut::new()),
            writer: BytesWriter::new(),
            s1_bytes: BytesMut::new(),
            state: ClientHandshakeState::WriteC0C1,
        }
    }

    pub fn extend_data(&mut self, data: &[u8]) {
        self.reader.extend_from_slice(data);
    }

    pub fn get_remaining_bytes(&mut self) -> BytesMut {
        self.reader.extract_remaining_bytes()
    }

    async fn flush<W: AsyncWrite + Unpin>(&mut self, io: &mut W) -> Result<(), HandshakeError> {
        let out = self.writer.extract_current_bytes();
        io.write_all(&out).await?;
        io.flush().await?;
        Ok(())
    }

    pub async fn handshake<W: AsyncWrite + Unpin>(
        &mut self,
        io: &mut W,
    ) -> Result<(), HandshakeError> {
        loop {
            match self.state {
                ClientHandshakeState::WriteC0C1 => {
                    self.write_c0()?;
                    self.write_c1()?;
                    self.flush(io).await?;
                    self.state = ClientHandshakeState::ReadS0S1S2;
                    break;
                }
                ClientHandshakeState::ReadS0S1S2 => {
                    self.read_s0()?;
                    self.read_s1()?;
                    self.read_s2()?;
                    self.state = ClientHandshakeState::WriteC2;
                }
                ClientHandshakeState::WriteC2 => {
                    self.write_c2()?;
                    self.flush(io).await?;
                    self.state = ClientHandshakeState::Finish;
                }
                ClientHandshakeState::Finish => {
                    break;
                }
            }
        }
        Ok(())
    }
}

impl THandshakeClient for SimpleHandshakeClient {
    fn write_c0(&mut self) -> Result<(), HandshakeError> {
        self.writer.write_u8(define::RTMP_VERSION as u8)?;
        Ok(())
    }
    fn write_c1(&mut self) -> Result<(), HandshakeError> {
        self.writer.write_u32::<BigEndian>(utils::current_time())?;
        self.writer.write_u32::<BigEndian>(0)?;
        self.writer
            .write_random_bytes((define::RTMP_HANDSHAKE_SIZE - 8) as u32)?;
        Ok(())
    }
    fn write_c2(&mut self) -> Result<(), HandshakeError> {
        self.writer.write(&self.s1_bytes[..])?;
        Ok(())
    }
    fn read_s0(&mut self) -> Result<(), HandshakeError> {
        self.reader.read_u8()?;
        Ok(())
    }
    fn read_s1(&mut self) -> Result<(), HandshakeError> {
        self.s1_bytes = self.reader.read_bytes(define::RTMP_HANDSHAKE_SIZE)?;
        Ok(())
    }
    fn read_s2(&mut self) -> Result<(), HandshakeError> {
        let _ = self.reader.read_bytes(define::RTMP_HANDSHAKE_SIZE)?;
        Ok(())
    }
}
