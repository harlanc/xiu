use {
    super::{
        define::{self, SchemaVersion, ServerHandshakeState},
        digest::DigestProcessor,
        errors::{HandshakeError, HandshakeErrorValue},
        handshake_trait::THandshakeServer,
        utils,
    },
    crate::utils::buf::{put_random_bytes, try_split_to},
    bytes::{Buf, BufMut, BytesMut, TryGetError},
    tokio::io::{AsyncWrite, AsyncWriteExt},
};

pub struct SimpleHandshakeServer {
    pub read_buf: BytesMut,
    pub write_buf: BytesMut,
    pub state: ServerHandshakeState,

    c1_bytes: BytesMut,
    c1_timestamp: u32,
}

pub struct ComplexHandshakeServer {
    pub read_buf: BytesMut,
    pub write_buf: BytesMut,
    pub state: ServerHandshakeState,

    c1_digest: BytesMut,
    c1_timestamp: u32,
}

impl Default for SimpleHandshakeServer {
    fn default() -> Self {
        Self::new()
    }
}

impl SimpleHandshakeServer {
    pub fn new() -> Self {
        Self {
            read_buf: BytesMut::new(),
            write_buf: BytesMut::with_capacity(1 + define::RTMP_HANDSHAKE_SIZE * 2),
            state: ServerHandshakeState::ReadC0C1,

            c1_bytes: BytesMut::new(),
            c1_timestamp: 0,
        }
    }

    pub fn extend_data(&mut self, data: &[u8]) {
        self.read_buf.extend_from_slice(data);
    }

    pub async fn handshake<W: AsyncWrite + Unpin>(
        &mut self,
        io: &mut W,
    ) -> Result<(), HandshakeError> {
        loop {
            match self.state {
                ServerHandshakeState::ReadC0C1 => {
                    tracing::debug!("[ S<-C ] [simple handshake] read C0C1");
                    let needed = 1 + define::RTMP_HANDSHAKE_SIZE;
                    if self.read_buf.len() < needed {
                        return Err(TryGetError {
                            requested: needed,
                            available: self.read_buf.len(),
                        }
                        .into());
                    }
                    self.read_c0()?;
                    self.read_c1()?;
                    self.state = ServerHandshakeState::WriteS0S1S2;
                }

                ServerHandshakeState::WriteS0S1S2 => {
                    tracing::debug!("[ S->C ] [simple handshake] write S0S1S2");
                    self.write_buf.clear();
                    self.write_s0()?;
                    self.write_s1()?;
                    self.write_s2()?;
                    io.write_all(&self.write_buf).await?;
                    self.write_buf.clear();
                    io.flush().await?;
                    self.state = ServerHandshakeState::ReadC2;
                    break;
                }

                ServerHandshakeState::ReadC2 => {
                    tracing::debug!("[ S<-C ] [simple handshake] read C2");
                    self.read_c2()?;
                    self.state = ServerHandshakeState::Finish;
                }

                ServerHandshakeState::Finish => {
                    tracing::debug!("simple handshake successfully..");
                    break;
                }
            }
        }

        Ok(())
    }
}

impl Default for ComplexHandshakeServer {
    fn default() -> Self {
        Self::new()
    }
}

impl ComplexHandshakeServer {
    pub fn new() -> Self {
        Self {
            read_buf: BytesMut::new(),
            write_buf: BytesMut::with_capacity(1 + define::RTMP_HANDSHAKE_SIZE * 2),
            state: ServerHandshakeState::ReadC0C1,

            c1_digest: BytesMut::new(),
            c1_timestamp: 0,
        }
    }

    pub fn extend_data(&mut self, data: &[u8]) {
        self.read_buf.extend_from_slice(data);
    }

    pub async fn handshake<W: AsyncWrite + Unpin>(
        &mut self,
        io: &mut W,
    ) -> Result<(), HandshakeError> {
        loop {
            match self.state {
                ServerHandshakeState::ReadC0C1 => {
                    tracing::debug!("[ S<-C ] [complex handshake] read C0C1");
                    let needed = 1 + define::RTMP_HANDSHAKE_SIZE;
                    if self.read_buf.len() < needed {
                        return Err(TryGetError {
                            requested: needed,
                            available: self.read_buf.len(),
                        }
                        .into());
                    }
                    self.read_c0()?;
                    self.read_c1()?;
                    self.state = ServerHandshakeState::WriteS0S1S2;
                }

                ServerHandshakeState::WriteS0S1S2 => {
                    tracing::debug!("[ S->C ] [complex handshake] write S0S1S2");
                    self.write_buf.clear();
                    self.write_s0()?;
                    self.write_s1()?;
                    self.write_s2()?;
                    io.write_all(&self.write_buf).await?;
                    self.write_buf.clear();
                    io.flush().await?;
                    tracing::debug!("[ S->C ] [complex handshake] write S0S1S2 finish");
                    self.state = ServerHandshakeState::ReadC2;
                    break;
                }

                ServerHandshakeState::ReadC2 => {
                    tracing::debug!("[ S<-C ] [complex handshake] read C2");
                    self.read_c2()?;
                    self.state = ServerHandshakeState::Finish;
                }

                ServerHandshakeState::Finish => {
                    tracing::debug!("complex handshake successfully..");
                    break;
                }
            }
        }

        Ok(())
    }
}

impl THandshakeServer for SimpleHandshakeServer {
    fn read_c0(&mut self) -> Result<(), HandshakeError> {
        let _ = self.read_buf.try_get_u8()?;
        Ok(())
    }

    fn read_c1(&mut self) -> Result<(), HandshakeError> {
        let c1_bytes = try_split_to(&mut self.read_buf, define::RTMP_HANDSHAKE_SIZE)?;
        self.c1_timestamp = (&c1_bytes[..]).try_get_u32()?;
        self.c1_bytes = c1_bytes;
        Ok(())
    }

    fn read_c2(&mut self) -> Result<(), HandshakeError> {
        let _ = try_split_to(&mut self.read_buf, define::RTMP_HANDSHAKE_SIZE)?;
        Ok(())
    }

    fn write_s0(&mut self) -> Result<(), HandshakeError> {
        self.write_buf.put_u8(define::RTMP_VERSION as u8);
        Ok(())
    }

    fn write_s1(&mut self) -> Result<(), HandshakeError> {
        self.write_buf.put_u32(utils::current_time());
        self.write_buf.put_u32(self.c1_timestamp);
        put_random_bytes(&mut self.write_buf, define::RTMP_HANDSHAKE_SIZE - 8);
        Ok(())
    }

    fn write_s2(&mut self) -> Result<(), HandshakeError> {
        self.write_buf.extend_from_slice(&self.c1_bytes);
        Ok(())
    }
}

impl THandshakeServer for ComplexHandshakeServer {
    fn read_c0(&mut self) -> Result<(), HandshakeError> {
        let _ = self.read_buf.try_get_u8()?;
        Ok(())
    }

    fn read_c1(&mut self) -> Result<(), HandshakeError> {
        let c1_bytes = try_split_to(&mut self.read_buf, define::RTMP_HANDSHAKE_SIZE)?;
        self.c1_timestamp = (&c1_bytes[..]).try_get_u32()?;

        let digest_processor =
            DigestProcessor::new(&c1_bytes, define::RTMP_CLIENT_KEY_FIRST_HALF.as_bytes());
        let (digest_content, _) = digest_processor.read_digest()?;
        self.c1_digest = digest_content;

        Ok(())
    }

    fn read_c2(&mut self) -> Result<(), HandshakeError> {
        let _ = try_split_to(&mut self.read_buf, define::RTMP_HANDSHAKE_SIZE)?;
        Ok(())
    }

    fn write_s0(&mut self) -> Result<(), HandshakeError> {
        self.write_buf.put_u8(define::RTMP_VERSION as u8);
        Ok(())
    }

    fn write_s1(&mut self) -> Result<(), HandshakeError> {
        let s1_start = self.write_buf.len();
        self.write_buf.put_u32(utils::current_time());
        self.write_buf
            .extend_from_slice(&define::RTMP_SERVER_VERSION);
        put_random_bytes(&mut self.write_buf, define::RTMP_HANDSHAKE_SIZE - 8);

        DigestProcessor::fill_digest_in_place(
            &mut self.write_buf[s1_start..s1_start + define::RTMP_HANDSHAKE_SIZE],
            define::RTMP_SERVER_KEY_FIRST_HALF.as_bytes(),
            SchemaVersion::Schema0,
        )?;
        Ok(())
    }

    fn write_s2(&mut self) -> Result<(), HandshakeError> {
        let s2_body_len = define::RTMP_HANDSHAKE_SIZE - define::RTMP_DIGEST_LENGTH;
        let s2_start = self.write_buf.len();

        self.write_buf.put_u32(utils::current_time());
        self.write_buf.put_u32(self.c1_timestamp);
        put_random_bytes(&mut self.write_buf, s2_body_len - 8);

        let tmp_key = DigestProcessor::compute_hmac(&define::RTMP_SERVER_KEY, &[&self.c1_digest])?;
        let digest = DigestProcessor::compute_hmac(
            &tmp_key,
            &[&self.write_buf[s2_start..s2_start + s2_body_len]],
        )?;
        self.write_buf.extend_from_slice(&digest);

        Ok(())
    }
}

pub struct HandshakeServer {
    simple_handshaker: SimpleHandshakeServer,
    complex_handshaker: ComplexHandshakeServer,
    is_complex: bool,

    saved_data: BytesMut,
}

impl Default for HandshakeServer {
    fn default() -> Self {
        Self::new()
    }
}

impl HandshakeServer {
    pub fn new() -> Self {
        Self {
            simple_handshaker: SimpleHandshakeServer::new(),
            complex_handshaker: ComplexHandshakeServer::new(),
            is_complex: true,

            saved_data: BytesMut::new(),
        }
    }

    pub fn is_complex(&self) -> bool {
        self.is_complex
    }

    pub fn buffered_len(&self) -> usize {
        if self.is_complex {
            self.complex_handshaker.read_buf.len()
        } else {
            self.simple_handshaker.read_buf.len()
        }
    }

    pub fn extend_data(&mut self, data: &[u8]) {
        if self.is_complex {
            self.complex_handshaker.extend_data(data);
            if matches!(self.complex_handshaker.state, ServerHandshakeState::ReadC0C1) {
                self.saved_data.extend_from_slice(data);
            }
        } else {
            self.simple_handshaker.extend_data(data);
        }
    }

    pub fn state(&self) -> ServerHandshakeState {
        if self.is_complex {
            self.complex_handshaker.state
        } else {
            self.simple_handshaker.state
        }
    }

    pub fn get_remaining_bytes(&mut self) -> BytesMut {
        if self.is_complex {
            self.complex_handshaker.read_buf.split()
        } else {
            self.simple_handshaker.read_buf.split()
        }
    }

    pub async fn handshake<W: AsyncWrite + Unpin>(
        &mut self,
        io: &mut W,
    ) -> Result<(), HandshakeError> {
        if self.is_complex {
            match self.complex_handshaker.handshake(io).await {
                Ok(()) => {
                    if !matches!(self.complex_handshaker.state, ServerHandshakeState::ReadC0C1) {
                        self.saved_data = BytesMut::new();
                    }
                }
                Err(err) => match err.value {
                    HandshakeErrorValue::NeedMoreData(_) | HandshakeErrorValue::IOError(_) => {
                        return Err(err);
                    }
                    _ if matches!(
                        self.complex_handshaker.state,
                        ServerHandshakeState::ReadC0C1 | ServerHandshakeState::WriteS0S1S2
                    ) =>
                    {
                        tracing::warn!("complex handshake failed.. err:{err}");
                        self.is_complex = false;
                        let saved = std::mem::take(&mut self.saved_data);
                        self.simple_handshaker.extend_data(&saved);
                        self.simple_handshaker.handshake(io).await?;
                    }
                    _ => return Err(err),
                },
            }
        } else {
            self.simple_handshaker.handshake(io).await?;
        }

        Ok(())
    }
}
