use bytes::BytesMut;
use indexmap::IndexMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::{
    io::AsyncReadExt,
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpStream,
    },
};
use xflv::amf0::Amf0ValueType;
use xiu_core::{
    hub::Hub,
    media::StreamKey,
    ring::{LagPolicy, RingReader, DEFAULT_RING_CAPACITY},
};

use super::{
    define,
    errors::{SessionError, SessionErrorValue},
    play::stream_rtmp_session_with_pref,
    publish::RtmpPublisher,
};
use crate::{
    chunk::{
        define::CHUNK_SIZE,
        errors::UnpackErrorValue,
        unpacketizer::{ChunkUnpacketizer, UnpackResult},
    },
    handshake,
    handshake::{define::ClientHandshakeState, handshake_client::SimpleHandshakeClient},
    messages::{define::RtmpMessageData, parser::MessageParser},
    netconnection::writer::{ConnectProperties, EnhancedCapabilities, NetConnection},
    netstream::writer::NetStreamWriter,
    protocol_control_messages::writer::ProtocolControlMessagesWriter,
    user_control_messages::writer::EventMessagesWriter,
    utils::RtmpUrlParser,
};

enum ClientSessionState {
    Handshake,
    Connect,
    CreateStream,
    Play,
    PublishingContent,
    StartPublish,
    WaitStateChange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientSessionType {
    Pull,
    Push,
}

pub struct ClientSession {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    read_buf: BytesMut,
    has_remaining_data: bool,
    timeout: Option<Duration>,
    handshaker: SimpleHandshakeClient,
    unpacketizer: ChunkUnpacketizer,
    raw_domain_name: String,
    app_name: String,
    raw_stream_name: String,
    stream_name: String,
    state: ClientSessionState,
    client_type: ClientSessionType,
    sub_app_name: Option<String>,
    sub_stream_name: Option<String>,
    hub: Arc<Hub>,
    publisher: Option<RtmpPublisher>,
    push_reader: Option<RingReader>,
    remote_addr: Option<SocketAddr>,
    remote_caps: EnhancedCapabilities,
    stream_id: u32,
    gop_num: usize,
}

impl ClientSession {
    pub fn new(
        stream: TcpStream,
        client_type: ClientSessionType,
        raw_domain_name: String,
        app_name: String,
        raw_stream_name: String,
        hub: Arc<Hub>,
        gop_num: usize,
    ) -> Self {
        let remote_addr = stream.peer_addr().ok();
        let _ = stream.set_nodelay(true);
        let (reader, writer) = stream.into_split();
        let (stream_name, _) = RtmpUrlParser::parse_stream_name_with_query(&raw_stream_name);

        Self {
            reader,
            writer,
            read_buf: BytesMut::with_capacity(8192),
            has_remaining_data: false,
            timeout: None,
            handshaker: SimpleHandshakeClient::new(),
            unpacketizer: ChunkUnpacketizer::new(),
            raw_domain_name,
            app_name,
            raw_stream_name,
            stream_name,
            state: ClientSessionState::Handshake,
            client_type,
            sub_app_name: None,
            sub_stream_name: None,
            hub,
            publisher: None,
            push_reader: None,
            remote_addr,
            remote_caps: EnhancedCapabilities::default(),
            stream_id: 1,
            gop_num,
        }
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = Some(timeout);
    }

    async fn read_into_buf(
        &mut self,
        override_timeout: Option<Duration>,
    ) -> Result<(), SessionError> {
        self.read_buf.clear();
        let dur = override_timeout.or(self.timeout);
        let read_fut = async {
            match dur {
                Some(t) => tokio::time::timeout(t, self.reader.read_buf(&mut self.read_buf))
                    .await
                    .map_err(|_| SessionError {
                        value: SessionErrorValue::Timeout,
                    })?
                    .map_err(SessionError::from),
                None => self
                    .reader
                    .read_buf(&mut self.read_buf)
                    .await
                    .map_err(SessionError::from),
            }
        };
        let res = match &self.publisher {
            Some(pub_ctx) => {
                let pub_stream = Arc::clone(pub_ctx.stream());
                tokio::select! {
                    biased;
                    _ = pub_stream.cancelled() => {
                        self.publisher = None;
                        return Err(SessionError {
                            value: SessionErrorValue::Finish,
                        });
                    }
                    r = read_fut => r,
                }
            }
            None => read_fut.await,
        };
        match res {
            Ok(0) => {
                self.publisher = None;
                Err(SessionError {
                    value: SessionErrorValue::Finish,
                })
            }
            Ok(_) => Ok(()),
            Err(err) => {
                self.publisher = None;
                Err(err)
            }
        }
    }

    pub async fn run(&mut self) -> Result<(), SessionError> {
        loop {
            match self.state {
                ClientSessionState::Handshake => {
                    self.handshake().await?;
                    continue;
                }
                ClientSessionState::Connect => {
                    self.send_connect(&(define::TRANSACTION_ID_CONNECT as f64))
                        .await?;
                    self.state = ClientSessionState::WaitStateChange;
                }
                ClientSessionState::CreateStream => {
                    self.send_create_stream(&(define::TRANSACTION_ID_CREATE_STREAM as f64))
                        .await?;
                    self.state = ClientSessionState::WaitStateChange;
                }
                ClientSessionState::Play => {
                    self.send_play(&0.0, &self.raw_stream_name.clone(), &0.0, &0.0, &false)
                        .await?;
                    self.state = ClientSessionState::WaitStateChange;
                }
                ClientSessionState::PublishingContent => {
                    self.send_publish(&3.0, &self.raw_stream_name.clone(), "live")
                        .await?;
                    self.state = ClientSessionState::WaitStateChange;
                }
                ClientSessionState::StartPublish => {
                    let Some(ring_reader) = self.push_reader.take() else {
                        return Err(SessionError {
                            value: SessionErrorValue::NoMediaDataReceived,
                        });
                    };
                    let pref = self.remote_caps.to_mux_preference();
                    return stream_rtmp_session_with_pref(
                        &mut self.reader,
                        &mut self.writer,
                        &mut self.unpacketizer,
                        ring_reader,
                        self.stream_id.max(1),
                        CHUNK_SIZE as usize,
                        pref,
                        false,
                        None,
                    )
                    .await;
                }
                ClientSessionState::WaitStateChange => {}
            }

            if !self.has_remaining_data {
                self.read_into_buf(None).await?;
                self.unpacketizer.extend_data(&self.read_buf[..]);
            }
            self.has_remaining_data = false;

            loop {
                match self.unpacketizer.read_chunks() {
                    Ok(UnpackResult::Chunks(chunks)) => {
                        for chunk_info in chunks {
                            let timestamp = chunk_info.message_header.timestamp;
                            if let Some(mut msg) = MessageParser::new(chunk_info).parse()? {
                                self.process_messages(&mut msg, &timestamp).await?;
                            }
                        }
                    }
                    Ok(_) => break,
                    Err(err) => match err.value {
                        UnpackErrorValue::NeedMoreData(_) | UnpackErrorValue::EmptyChunks => break,
                        UnpackErrorValue::CannotParse | UnpackErrorValue::UnknowReadState => {
                            self.publisher = None;
                            return Err(err.into());
                        }
                    },
                }
            }
        }
    }

    async fn handshake(&mut self) -> Result<(), SessionError> {
        self.handshaker.handshake(&mut self.writer).await?;
        let target = 1 + handshake::define::RTMP_HANDSHAKE_SIZE * 2;
        while self.handshaker.buffered_len() < target {
            self.read_into_buf(Some(Duration::from_secs(10))).await?;
            self.handshaker.extend_data(&self.read_buf[..]);
        }
        self.handshaker.handshake(&mut self.writer).await?;
        if self.handshaker.state == ClientHandshakeState::Finish {
            let left = self.handshaker.get_remaining_bytes();
            if !left.is_empty() {
                self.unpacketizer.extend_data(&left[..]);
                self.has_remaining_data = true;
            }
            self.state = ClientSessionState::Connect;
        }
        Ok(())
    }

    pub async fn process_messages(
        &mut self,
        msg: &mut RtmpMessageData,
        timestamp: &u32,
    ) -> Result<(), SessionError> {
        match msg {
            RtmpMessageData::Amf0Command {
                command_name,
                transaction_id,
                command_object,
                others,
            } => {
                self.on_amf0_command_message(command_name, transaction_id, command_object, others)
                    .await?
            }
            RtmpMessageData::SetPeerBandwidth { .. } => self.on_set_peer_bandwidth().await?,
            RtmpMessageData::SetChunkSize { chunk_size } => {
                self.on_set_chunk_size(chunk_size)?;
            }
            RtmpMessageData::AudioData { data } => {
                if let Some(pub_ctx) = &mut self.publisher {
                    pub_ctx.on_audio_data(std::mem::take(data).freeze(), *timestamp);
                }
            }
            RtmpMessageData::VideoData { data } => {
                if let Some(pub_ctx) = &mut self.publisher {
                    pub_ctx.on_video_data(std::mem::take(data).freeze(), *timestamp);
                }
            }
            RtmpMessageData::AmfData { raw_data } => {
                if let Some(pub_ctx) = &mut self.publisher {
                    pub_ctx.on_meta_data(std::mem::take(raw_data).freeze(), *timestamp);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn on_amf0_command_message(
        &mut self,
        command_name: &Amf0ValueType,
        transaction_id: &Amf0ValueType,
        command_object: &Amf0ValueType,
        others: &[Amf0ValueType],
    ) -> Result<(), SessionError> {
        let cmd_name = match command_name {
            Amf0ValueType::UTF8String(s) => s.as_str(),
            _ => "",
        };

        let transaction_id = match transaction_id {
            Amf0ValueType::Number(number) => *number as u8,
            _ => 0,
        };

        match cmd_name {
            "_result" => match transaction_id {
                define::TRANSACTION_ID_CONNECT => {
                    if let Amf0ValueType::Object(obj) | Amf0ValueType::EcmaArray(obj) =
                        command_object
                    {
                        self.remote_caps.merge_amf_map(obj);
                    }
                    for extra in others {
                        if let Amf0ValueType::Object(obj) | Amf0ValueType::EcmaArray(obj) = extra {
                            self.remote_caps.merge_amf_map(obj);
                        }
                    }
                    self.on_result_connect().await?;
                }
                define::TRANSACTION_ID_CREATE_STREAM => {
                    if let Some(Amf0ValueType::Number(sid)) = others.first() {
                        self.stream_id = (*sid as u32).max(1);
                    }
                    self.on_result_create_stream()?;
                }
                _ => {}
            },
            "onStatus" => {
                if let Some(Amf0ValueType::Object(obj) | Amf0ValueType::EcmaArray(obj)) =
                    others.first()
                {
                    let obj_cloned = obj.clone();
                    self.on_status(&obj_cloned).await?;
                } else {
                    return Err(SessionError {
                        value: SessionErrorValue::Amf0ValueCountNotCorrect,
                    });
                }
            }
            _ => {}
        }

        Ok(())
    }

    pub async fn send_connect(&mut self, transaction_id: &f64) -> Result<(), SessionError> {
        self.send_set_chunk_size().await?;

        let mut netconnection = NetConnection::new(&mut self.writer);
        let mut properties = ConnectProperties::new_none();
        let url = format!("rtmp://{}/{}", self.raw_domain_name, self.app_name);
        properties.app = Some(self.app_name.clone());
        properties.announce_enhanced = true;

        match self.client_type {
            ClientSessionType::Pull => {
                properties.flash_ver = Some("LNX 9,0,124,2".to_string());
                properties.tc_url = Some(url);
                properties.fpad = Some(false);
                properties.capabilities = Some(15_f64);
                properties.audio_codecs = Some(4071_f64);
                properties.video_codecs = Some(252_f64);
                properties.video_function = Some(7_f64);
            }
            ClientSessionType::Push => {
                properties.pub_type = Some("nonprivate".to_string());
                properties.flash_ver = Some("FMLE/3.0 (compatible; xiu)".to_string());
                properties.fpad = Some(false);
                properties.tc_url = Some(url);
                properties.video_function = Some(7_f64);
            }
        }

        netconnection
            .write_connect(transaction_id, &properties)
            .await?;

        Ok(())
    }

    pub async fn send_create_stream(&mut self, transaction_id: &f64) -> Result<(), SessionError> {
        let mut netconnection = NetConnection::new(&mut self.writer);
        netconnection.write_create_stream(transaction_id).await?;
        Ok(())
    }

    pub async fn send_publish(
        &mut self,
        transaction_id: &f64,
        stream_name: &str,
        stream_type: &str,
    ) -> Result<(), SessionError> {
        let mut netstream = NetStreamWriter::new(&mut self.writer);
        netstream
            .write_publish(transaction_id, stream_name, stream_type)
            .await?;
        Ok(())
    }

    pub async fn send_play(
        &mut self,
        transaction_id: &f64,
        stream_name: &str,
        start: &f64,
        duration: &f64,
        reset: &bool,
    ) -> Result<(), SessionError> {
        NetStreamWriter::new(&mut self.writer)
            .write_play(transaction_id, stream_name, start, duration, reset)
            .await?;
        NetConnection::new(&mut self.writer)
            .write_get_stream_length(transaction_id, stream_name)
            .await?;
        self.send_set_buffer_length(1, 1300).await?;
        Ok(())
    }

    pub async fn send_set_chunk_size(&mut self) -> Result<(), SessionError> {
        ProtocolControlMessagesWriter::new(&mut self.writer)
            .write_set_chunk_size(CHUNK_SIZE)
            .await?;
        Ok(())
    }

    pub async fn send_window_acknowledgement_size(
        &mut self,
        window_size: u32,
    ) -> Result<(), SessionError> {
        ProtocolControlMessagesWriter::new(&mut self.writer)
            .write_window_acknowledgement_size(window_size)
            .await?;
        Ok(())
    }

    pub async fn send_set_buffer_length(
        &mut self,
        stream_id: u32,
        ms: u32,
    ) -> Result<(), SessionError> {
        EventMessagesWriter::new(&mut self.writer)
            .write_set_buffer_length(stream_id, ms)
            .await?;
        Ok(())
    }

    pub async fn on_result_connect(&mut self) -> Result<(), SessionError> {
        ProtocolControlMessagesWriter::new(&mut self.writer)
            .write_acknowledgement(3107)
            .await?;

        if self.client_type == ClientSessionType::Push {
            let mut netstream = NetStreamWriter::new(&mut self.writer);
            netstream
                .write_release_stream(&(define::TRANSACTION_ID_CONNECT as f64), &self.stream_name)
                .await?;
            netstream
                .write_fcpublish(&(define::TRANSACTION_ID_CONNECT as f64), &self.stream_name)
                .await?;
        }

        self.state = ClientSessionState::CreateStream;
        Ok(())
    }

    pub fn on_result_create_stream(&mut self) -> Result<(), SessionError> {
        self.state = match self.client_type {
            ClientSessionType::Pull => ClientSessionState::Play,
            ClientSessionType::Push => ClientSessionState::PublishingContent,
        };
        Ok(())
    }

    pub fn on_set_chunk_size(&mut self, chunk_size: &mut u32) -> Result<(), SessionError> {
        self.unpacketizer
            .update_max_chunk_size(*chunk_size as usize);
        Ok(())
    }

    pub async fn on_set_peer_bandwidth(&mut self) -> Result<(), SessionError> {
        self.send_window_acknowledgement_size(5_000_000).await?;
        Ok(())
    }

    pub async fn on_status(
        &mut self,
        obj: &IndexMap<String, Amf0ValueType>,
    ) -> Result<(), SessionError> {
        if let Some(Amf0ValueType::UTF8String(code_info)) = obj.get("code") {
            match code_info.as_str() {
                "NetStream.Publish.Start" => {
                    let app = self.sub_app_name.as_deref().unwrap_or(&self.app_name);
                    let stream = self.sub_stream_name.as_deref().unwrap_or(&self.stream_name);
                    let key = StreamKey::new(app, stream).map_err(|e| SessionError {
                        value: SessionErrorValue::PublishRejected(e.to_string()),
                    })?;
                    let policy = LagPolicy::LiveSmooth {
                        initial_gops: self.gop_num.max(1),
                    };
                    let (stream, reader) =
                        self.hub.subscribe(&key, policy).ok_or(SessionError {
                            value: SessionErrorValue::NoMediaDataReceived,
                        })?;
                    let reader = if self.remote_caps.to_mux_preference().enhanced_opus {
                        reader
                    } else {
                        stream.upgrade_aac_reader(
                            reader,
                            policy,
                            xiu_codec::transcode::opus_to_aac_bridge,
                        )
                    };
                    self.push_reader = Some(reader);
                    self.state = ClientSessionState::StartPublish;
                }
                "NetStream.Play.Start" => {
                    let ring_cap = self.gop_num.max(DEFAULT_RING_CAPACITY);
                    let publisher = RtmpPublisher::start(
                        &self.hub,
                        &self.app_name,
                        &self.stream_name,
                        ring_cap,
                        self.remote_addr,
                    )
                    .await?;
                    tracing::Span::current().record("gen", publisher.stream().generation);
                    self.publisher = Some(publisher);
                }
                "NetConnection.Connect.ReconnectRequest" => {
                    self.publisher = None;
                    return Err(SessionError {
                        value: SessionErrorValue::Finish,
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn subscribe(&mut self, app_name: String, stream_name: String) {
        self.sub_app_name = Some(app_name);
        self.sub_stream_name = Some(stream_name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn pull_reader_releases_local_stream_on_cancel_timeout_and_eof() {
        let hub = Hub::new();
        for mode in ["cancel", "timeout", "eof"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let mut client = ClientSession::new(
                listener.accept().await.unwrap().0,
                ClientSessionType::Pull,
                "localhost".into(),
                "app".into(),
                "stream".into(),
                hub.clone(),
                1,
            );
            let key = StreamKey::new("app", "stream").unwrap();
            client.publisher = Some(
                RtmpPublisher::start(&hub, "app", "stream", 64, None)
                    .await
                    .unwrap(),
            );
            match mode {
                "eof" => drop(peer),
                "cancel" => assert!(hub.kick(&key)),
                _ => client.set_timeout(Duration::ZERO),
            }
            let err = tokio::time::timeout(Duration::from_secs(3), client.read_into_buf(None))
                .await
                .unwrap()
                .unwrap_err();
            if mode == "timeout" {
                assert!(matches!(err.value, SessionErrorValue::Timeout))
            } else {
                assert!(matches!(err.value, SessionErrorValue::Finish))
            }
            assert!(hub.get(&key).is_none());
        }
    }
}
