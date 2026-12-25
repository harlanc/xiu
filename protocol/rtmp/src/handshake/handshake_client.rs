use {
    super::{
        define::{self, ClientHandshakeState},
        errors::HandshakeError,
        handshake_trait::THandshakeClient,
        utils,
    },
    crate::utils::buf::{put_random_bytes, try_split_to},
    bytes::{Buf, BufMut, BytesMut, TryGetError},
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

pub struct SimpleHandshakeClient {
    read_buf: BytesMut,
    write_buf: BytesMut,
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
            read_buf: BytesMut::new(),
            write_buf: BytesMut::with_capacity(1 + define::RTMP_HANDSHAKE_SIZE),
            s1_bytes: BytesMut::new(),
            state: ClientHandshakeState::WriteC0C1,
        }
    }

    pub fn extend_data(&mut self, data: &[u8]) {
        self.read_buf.extend_from_slice(data);
    }

    pub fn buffered_len(&self) -> usize {
        self.read_buf.len()
    }

    pub fn get_remaining_bytes(&mut self) -> BytesMut {
        self.read_buf.split()
    }

    async fn flush<W: AsyncWrite + Unpin>(&mut self, io: &mut W) -> Result<(), HandshakeError> {
        io.write_all(&self.write_buf).await?;
        self.write_buf.clear();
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
                    self.write_buf.clear();
                    self.write_c0()?;
                    self.write_c1()?;
                    self.flush(io).await?;
                    self.state = ClientHandshakeState::ReadS0S1S2;
                    break;
                }
                ClientHandshakeState::ReadS0S1S2 => {
                    let needed = 1 + define::RTMP_HANDSHAKE_SIZE * 2;
                    if self.read_buf.len() < needed {
                        return Err(TryGetError {
                            requested: needed,
                            available: self.read_buf.len(),
                        }
                        .into());
                    }
                    self.read_s0()?;
                    self.read_s1()?;
                    self.read_s2()?;
                    self.state = ClientHandshakeState::WriteC2;
                }
                ClientHandshakeState::WriteC2 => {
                    self.write_buf.clear();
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
        self.write_buf.put_u8(define::RTMP_VERSION as u8);
        Ok(())
    }

    fn write_c1(&mut self) -> Result<(), HandshakeError> {
        self.write_buf.put_u32(utils::current_time());
        self.write_buf.put_u32(0);
        put_random_bytes(&mut self.write_buf, define::RTMP_HANDSHAKE_SIZE - 8);
        Ok(())
    }

    fn write_c2(&mut self) -> Result<(), HandshakeError> {
        self.write_buf.extend_from_slice(&self.s1_bytes);
        Ok(())
    }

    fn read_s0(&mut self) -> Result<(), HandshakeError> {
        let _ = self.read_buf.try_get_u8()?;
        Ok(())
    }

    fn read_s1(&mut self) -> Result<(), HandshakeError> {
        self.s1_bytes = try_split_to(&mut self.read_buf, define::RTMP_HANDSHAKE_SIZE)?;
        Ok(())
    }

    fn read_s2(&mut self) -> Result<(), HandshakeError> {
        let _ = try_split_to(&mut self.read_buf, define::RTMP_HANDSHAKE_SIZE)?;
        Ok(())
    }
}
