use bytes::BytesMut;
use commonlib::auth::{Auth, SecretCarrier};
use indexmap::IndexMap;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt,
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpStream,
    },
    sync::watch,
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
    config, handshake,
    handshake::{define::ServerHandshakeState, handshake_server::HandshakeServer},
    messages::{define::RtmpMessageData, parser::MessageParser},
    netconnection::writer::{ConnectProperties, EnhancedCapabilities, NetConnection},
    netstream::writer::NetStreamWriter,
    protocol_control_messages::writer::ProtocolControlMessagesWriter,
    user_control_messages::writer::EventMessagesWriter,
    utils::RtmpUrlParser,
};

enum ServerSessionState {
    Handshake,
    ReadChunk,
    DeleteStream,
    Play,
}

pub struct ServerSession {
    pub app_name: String,
    pub stream_name: String,
    pub query: Option<String>,
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    handshaker: HandshakeServer,
    unpacketizer: ChunkUnpacketizer,
    state: ServerSessionState,
    read_buf: BytesMut,
    has_remaining_data: bool,
    connect_properties: ConnectProperties,
    client_caps: EnhancedCapabilities,
    hub: Arc<Hub>,
    publisher: Option<RtmpPublisher>,
    play_target: Option<(StreamKey, RingReader, u32)>,
    remote_addr: Option<SocketAddr>,
    gop_num: usize,
    gop_max_frame_num: Option<usize>,
    auth: Option<Auth>,
    shutdown: Option<watch::Receiver<bool>>,
}

impl ServerSession {
    pub fn new(
        stream: TcpStream,
        hub: Arc<Hub>,
        gop_num: usize,
        gop_max_frame_num: Option<usize>,
        auth: Option<Auth>,
    ) -> Self {
        Self::with_shutdown(stream, hub, gop_num, gop_max_frame_num, auth, None)
    }

    pub fn with_shutdown(
        stream: TcpStream,
        hub: Arc<Hub>,
        gop_num: usize,
        gop_max_frame_num: Option<usize>,
        auth: Option<Auth>,
        shutdown: Option<watch::Receiver<bool>>,
    ) -> Self {
        let remote_addr = stream.peer_addr().ok();
        let _ = stream.set_nodelay(true);
        let (reader, writer) = stream.into_split();

        Self {
            app_name: String::new(),
            stream_name: String::new(),
            query: None,
            reader,
            writer,
            handshaker: HandshakeServer::new(),
            unpacketizer: ChunkUnpacketizer::new(),
            state: ServerSessionState::Handshake,
            hub,
            publisher: None,
            play_target: None,
            remote_addr,
            read_buf: BytesMut::with_capacity(8192),
            has_remaining_data: false,
            connect_properties: ConnectProperties::default(),
            client_caps: EnhancedCapabilities::default(),
            gop_num,
            gop_max_frame_num,
            auth,
            shutdown,
        }
    }

    async fn wait_shutdown_signal(rx: &mut Option<watch::Receiver<bool>>) {
        match rx {
            Some(r) => {
                while !*r.borrow_and_update() {
                    if r.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            None => std::future::pending::<()>().await,
        }
    }

    async fn read_into_buf(&mut self, timeout_dur: Duration) -> Result<(), SessionError> {
        self.read_buf.clear();
        let read_fut =
            tokio::time::timeout(timeout_dur, self.reader.read_buf(&mut self.read_buf));
        let mut shutdown_rx = self.shutdown.clone();
        let res = match &self.publisher {
            Some(pub_ctx) => {
                let pub_stream = Arc::clone(pub_ctx.stream());
                tokio::select! {
                    biased;
                    _ = Self::wait_shutdown_signal(&mut shutdown_rx) => {
                        self.publisher = None;
                        if self.client_caps.supports_reconnect() {
                            let _ = NetConnection::new(&mut self.writer)
                                .write_reconnect_request(None, "Server is shutting down.")
                                .await;
                        }
                        return Err(SessionError {
                            value: SessionErrorValue::Finish,
                        });
                    }
                    _ = pub_stream.cancelled() => {
                        self.publisher = None;
                        if self.client_caps.supports_reconnect() {
                            let _ = NetConnection::new(&mut self.writer)
                                .write_reconnect_request(None, "Stream terminated by administrator.")
                                .await;
                        }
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
            Ok(Ok(0)) => {
                self.publisher = None;
                Err(SessionError {
                    value: SessionErrorValue::Finish,
                })
            }
            Ok(Ok(_)) => Ok(()),
            Ok(Err(io_err)) => {
                self.publisher = None;
                Err(SessionError::from(io_err))
            }
            Err(_) => {
                self.publisher = None;
                Err(SessionError {
                    value: SessionErrorValue::Timeout,
                })
            }
        }
    }

    pub async fn run(&mut self) -> Result<(), SessionError> {
        loop {
            match self.state {
                ServerSessionState::Handshake => {
                    self.handshake().await?;
                }
                ServerSessionState::ReadChunk => {
                    self.read_parse_chunks().await?;
                }
                ServerSessionState::Play => {
                    self.play().await?;
                    return Ok(());
                }
                ServerSessionState::DeleteStream => {
                    self.publisher = None;
                    return Ok(());
                }
            }
        }
    }

    async fn handshake(&mut self) -> Result<(), SessionError> {
        let needed = match self.handshaker.state() {
            ServerHandshakeState::ReadC0C1 => 1 + handshake::define::RTMP_HANDSHAKE_SIZE,
            ServerHandshakeState::ReadC2 => handshake::define::RTMP_HANDSHAKE_SIZE,
            ServerHandshakeState::WriteS0S1S2 | ServerHandshakeState::Finish => 0,
        };

        while self.handshaker.buffered_len() < needed {
            self.read_into_buf(Duration::from_secs(10)).await?;
            self.handshaker.extend_data(&self.read_buf[..]);
        }

        self.handshaker.handshake(&mut self.writer).await?;

        if let ServerHandshakeState::Finish = self.handshaker.state() {
            self.state = ServerSessionState::ReadChunk;
            let left_bytes = self.handshaker.get_remaining_bytes();
            if !left_bytes.is_empty() {
                self.unpacketizer.extend_data(&left_bytes[..]);
                self.has_remaining_data = true;
            }
            self.send_set_chunk_size().await?;
        }

        Ok(())
    }

    async fn read_parse_chunks(&mut self) -> Result<(), SessionError> {
        if !self.has_remaining_data {
            self.read_into_buf(Duration::from_secs(30)).await?;
            self.unpacketizer.extend_data(&self.read_buf[..]);
        }

        self.has_remaining_data = false;

        loop {
            match self.unpacketizer.read_chunks() {
                Ok(UnpackResult::Chunks(chunks)) => {
                    for chunk_info in chunks {
                        let timestamp = chunk_info.message_header.timestamp;
                        let msg_stream_id = chunk_info.message_header.msg_streamd_id;

                        if let Some(mut msg) = MessageParser::new(chunk_info).parse()? {
                            self.process_messages(&mut msg, &msg_stream_id, &timestamp)
                                .await?;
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
        Ok(())
    }

    async fn play(&mut self) -> Result<(), SessionError> {
        let Some((key, ring_reader, msg_stream_id)) = self.play_target.take() else {
            return Ok(());
        };
        let remote_str = self.remote_addr.map(|a| a.to_string());
        self.hub.notify_play(&key, "rtmp", remote_str.as_deref());
        let pref = self.client_caps.to_mux_preference();
        let supports_reconnect = self.client_caps.supports_reconnect();
        let shutdown = self.shutdown.clone();
        let res = stream_rtmp_session_with_pref(
            &mut self.reader,
            &mut self.writer,
            &mut self.unpacketizer,
            ring_reader,
            msg_stream_id,
            CHUNK_SIZE as usize,
            pref,
            supports_reconnect,
            shutdown,
        )
        .await;
        self.hub.notify_stop(&key, "rtmp", remote_str.as_deref());
        res
    }

    pub async fn send_set_chunk_size(&mut self) -> Result<(), SessionError> {
        let mut controlmessage = ProtocolControlMessagesWriter::new(&mut self.writer);
        controlmessage.write_set_chunk_size(CHUNK_SIZE).await?;
        Ok(())
    }

    pub async fn process_messages(
        &mut self,
        rtmp_msg: &mut RtmpMessageData,
        msg_stream_id: &u32,
        timestamp: &u32,
    ) -> Result<(), SessionError> {
        match rtmp_msg {
            RtmpMessageData::Amf0Command {
                command_name,
                transaction_id,
                command_object,
                others,
            } => {
                self.on_amf0_command_message(
                    msg_stream_id,
                    command_name,
                    transaction_id,
                    command_object,
                    others,
                )
                .await?
            }
            RtmpMessageData::SetChunkSize { chunk_size } => {
                self.unpacketizer
                    .update_max_chunk_size(*chunk_size as usize);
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
        stream_id: &u32,
        command_name: &Amf0ValueType,
        transaction_id: &Amf0ValueType,
        command_object: &Amf0ValueType,
        others: &mut Vec<Amf0ValueType>,
    ) -> Result<(), SessionError> {
        let cmd_name = match command_name {
            Amf0ValueType::UTF8String(s) => s.as_str(),
            _ => "",
        };

        let transaction_id = match transaction_id {
            Amf0ValueType::Number(number) => number,
            _ => &0.0,
        };

        let empty_cmd_obj: IndexMap<String, Amf0ValueType> = IndexMap::new();
        let obj = match command_object {
            Amf0ValueType::Object(obj) => obj,
            _ => &empty_cmd_obj,
        };

        match cmd_name {
            "connect" => {
                self.on_connect(transaction_id, obj).await?;
            }
            "createStream" => {
                self.on_create_stream(transaction_id).await?;
            }
            "deleteStream" => {
                if let Some(Amf0ValueType::Number(sid)) = others.pop() {
                    self.on_delete_stream(transaction_id, &sid).await?;
                } else {
                    self.publisher = None;
                }
                self.state = ServerSessionState::DeleteStream;
            }
            "play" => {
                self.unpacketizer.session_type = config::SERVER_PULL;
                self.on_play(transaction_id, stream_id, others).await?;
            }
            "publish" => {
                self.unpacketizer.session_type = config::SERVER_PUSH;
                self.on_publish(transaction_id, stream_id, others).await?;
            }
            _ => {}
        }

        Ok(())
    }

    fn parse_connect_properties(&mut self, command_obj: &IndexMap<String, Amf0ValueType>) {
        self.client_caps.merge_amf_map(command_obj);
        for (property, value) in command_obj {
            match property.as_str() {
                "app" => {
                    if let Amf0ValueType::UTF8String(app) = value {
                        self.connect_properties.app = Some(app.clone());
                    }
                }
                "flashVer" => {
                    if let Amf0ValueType::UTF8String(flash_ver) = value {
                        self.connect_properties.flash_ver = Some(flash_ver.clone());
                    }
                }
                "swfUrl" => {
                    if let Amf0ValueType::UTF8String(swf_url) = value {
                        self.connect_properties.swf_url = Some(swf_url.clone());
                    }
                }
                "tcUrl" => {
                    if let Amf0ValueType::UTF8String(tc_url) = value {
                        self.connect_properties.tc_url = Some(tc_url.clone());
                    }
                }
                "fpad" => {
                    if let Amf0ValueType::Boolean(fpad) = value {
                        self.connect_properties.fpad = Some(*fpad);
                    }
                }
                "audioCodecs" => {
                    if let Amf0ValueType::Number(audio_codecs) = value {
                        self.connect_properties.audio_codecs = Some(*audio_codecs);
                    }
                }
                "videoCodecs" => {
                    if let Amf0ValueType::Number(video_codecs) = value {
                        self.connect_properties.video_codecs = Some(*video_codecs);
                    }
                }
                "videoFunction" => {
                    if let Amf0ValueType::Number(video_function) = value {
                        self.connect_properties.video_function = Some(*video_function);
                    }
                }
                "pageUrl" => {
                    if let Amf0ValueType::UTF8String(page_url) = value {
                        self.connect_properties.page_url = Some(page_url.clone());
                    }
                }
                "objectEncoding" => {
                    if let Amf0ValueType::Number(object_encoding) = value {
                        self.connect_properties.object_encoding = Some(*object_encoding);
                    }
                }
                _ => {}
            }
        }
    }

    async fn on_connect(
        &mut self,
        transaction_id: &f64,
        command_obj: &IndexMap<String, Amf0ValueType>,
    ) -> Result<(), SessionError> {
        self.parse_connect_properties(command_obj);
        {
            let mut control_message = ProtocolControlMessagesWriter::new(&mut self.writer);
            control_message
                .write_window_acknowledgement_size(define::WINDOW_ACKNOWLEDGEMENT_SIZE)
                .await?;
            control_message
                .write_set_peer_bandwidth(
                    define::PEER_BANDWIDTH,
                    define::peer_bandwidth_limit_type::DYNAMIC,
                )
                .await?;
        }

        let encoding = match command_obj.get("objectEncoding") {
            Some(Amf0ValueType::Number(encoding)) => encoding,
            _ => &define::OBJENCODING_AMF0,
        };

        self.app_name = match command_obj.get("app") {
            Some(Amf0ValueType::UTF8String(app)) => {
                app.split(&['?', '/']).next().unwrap_or(app).to_string()
            }
            _ => {
                return Err(SessionError {
                    value: SessionErrorValue::NoAppName,
                });
            }
        };

        let mut netconnection = NetConnection::new(&mut self.writer);
        netconnection
            .write_connect_response_ext(
                transaction_id,
                define::FMSVER,
                &define::CAPABILITIES,
                "NetConnection.Connect.Success",
                define::LEVEL,
                "Connection Succeeded.",
                encoding,
                self.client_caps.is_enhanced,
            )
            .await?;

        Ok(())
    }

    pub async fn on_create_stream(&mut self, transaction_id: &f64) -> Result<(), SessionError> {
        let mut netconnection = NetConnection::new(&mut self.writer);
        netconnection
            .write_create_stream_response(transaction_id, &define::STREAM_ID)
            .await?;
        Ok(())
    }

    pub async fn on_delete_stream(
        &mut self,
        transaction_id: &f64,
        _stream_id: &f64,
    ) -> Result<(), SessionError> {
        self.publisher = None;
        let mut netstream = NetStreamWriter::new(&mut self.writer);
        netstream
            .write_on_status(
                transaction_id,
                "status",
                "NetStream.DeleteStream.Suceess",
                "",
            )
            .await?;
        Ok(())
    }

    pub async fn on_play(
        &mut self,
        transaction_id: &f64,
        stream_id: &u32,
        other_values: &mut Vec<Amf0ValueType>,
    ) -> Result<(), SessionError> {
        let raw_stream_name = match other_values.first() {
            Some(Amf0ValueType::UTF8String(val)) => val.clone(),
            _ => {
                return Err(SessionError {
                    value: SessionErrorValue::Amf0ValueCountNotCorrect,
                });
            }
        };
        other_values.clear();

        (self.stream_name, self.query) =
            RtmpUrlParser::parse_stream_name_with_query(&raw_stream_name);
        if let Ok(k) = StreamKey::new(&self.app_name, &self.stream_name) {
            tracing::Span::current().record("stream", tracing::field::display(&k));
        }

        if let Some(auth) = &self.auth {
            auth.authenticate(
                &self.stream_name,
                &self
                    .query
                    .as_ref()
                    .map(|q| SecretCarrier::Query(q.to_string())),
                true,
            )?;
        }

        let key = StreamKey::new(&self.app_name, &self.stream_name).map_err(|_| SessionError {
            value: SessionErrorValue::NoMediaDataReceived,
        })?;

        let policy = LagPolicy::LiveSmooth {
            initial_gops: self.gop_num.max(1),
        };
        let Some((stream, ring_reader)) = self
            .hub
            .subscribe_or_pull(&key, policy, Duration::from_secs(5))
            .await
        else {
            let mut netstream = NetStreamWriter::new(&mut self.writer);
            let _ = netstream
                .write_on_status(
                    transaction_id,
                    "error",
                    "NetStream.Play.StreamNotFound",
                    "stream not found",
                )
                .await;
            return Err(SessionError {
                value: SessionErrorValue::NoMediaDataReceived,
            });
        };
        tracing::Span::current().record("gen", stream.generation);
        let ring_reader = if self.client_caps.to_mux_preference().enhanced_opus {
            ring_reader
        } else {
            stream.upgrade_aac_reader(
                ring_reader,
                policy,
                xiu_codec::transcode::opus_to_aac_bridge,
            )
        };

        EventMessagesWriter::new(&mut self.writer)
            .write_stream_begin(*stream_id)
            .await?;
        {
            let mut netstream = NetStreamWriter::new(&mut self.writer);
            netstream
                .write_on_status(transaction_id, "status", "NetStream.Play.Reset", "reset")
                .await?;
            netstream
                .write_on_status(
                    transaction_id,
                    "status",
                    "NetStream.Play.Start",
                    "play start",
                )
                .await?;
            netstream
                .write_on_status(
                    transaction_id,
                    "status",
                    "NetStream.Data.Start",
                    "data start.",
                )
                .await?;
            netstream
                .write_on_status(
                    transaction_id,
                    "status",
                    "NetStream.Play.PublishNotify",
                    "play publish notify.",
                )
                .await?;
        }
        EventMessagesWriter::new(&mut self.writer)
            .write_stream_is_record(*stream_id)
            .await?;

        self.play_target = Some((key, ring_reader, (*stream_id).max(1)));
        self.state = ServerSessionState::Play;

        Ok(())
    }

    pub async fn on_publish(
        &mut self,
        transaction_id: &f64,
        stream_id: &u32,
        other_values: &mut Vec<Amf0ValueType>,
    ) -> Result<(), SessionError> {
        if other_values.len() < 2 {
            return Err(SessionError {
                value: SessionErrorValue::Amf0ValueCountNotCorrect,
            });
        }

        let stream_name_with_query = match other_values.remove(0) {
            Amf0ValueType::UTF8String(val) => val,
            _ => {
                return Err(SessionError {
                    value: SessionErrorValue::Amf0ValueCountNotCorrect,
                });
            }
        };

        if !stream_name_with_query.is_empty() {
            (self.stream_name, self.query) =
                RtmpUrlParser::parse_stream_name_with_query(&stream_name_with_query);
        } else {
            let mut url =
                RtmpUrlParser::new(self.connect_properties.swf_url.clone().unwrap_or_default());
            if url.parse_url().is_ok() {
                self.stream_name = url.stream_name;
                self.query = url.query;
            }
        }

        if let Ok(k) = StreamKey::new(&self.app_name, &self.stream_name) {
            tracing::Span::current().record("stream", tracing::field::display(&k));
        }

        if let Some(auth) = &self.auth {
            auth.authenticate(
                &self.stream_name,
                &self
                    .query
                    .as_ref()
                    .map(|q| SecretCarrier::Query(q.to_string())),
                false,
            )?;
        }

        let _ = match other_values.remove(0) {
            Amf0ValueType::UTF8String(val) => val,
            _ => {
                return Err(SessionError {
                    value: SessionErrorValue::Amf0ValueCountNotCorrect,
                });
            }
        };

        let ring_cap = self
            .gop_max_frame_num
            .unwrap_or(DEFAULT_RING_CAPACITY)
            .max(DEFAULT_RING_CAPACITY);
        let publisher = RtmpPublisher::start(
            &self.hub,
            &self.app_name,
            &self.stream_name,
            ring_cap,
            self.remote_addr,
        )
        .await?;
        let cur_span = tracing::Span::current();
        cur_span.record("stream", tracing::field::display(&publisher.stream().key));
        cur_span.record("gen", publisher.stream().generation);
        self.publisher = Some(publisher);

        EventMessagesWriter::new(&mut self.writer)
            .write_stream_begin(*stream_id)
            .await?;

        let mut netstream = NetStreamWriter::new(&mut self.writer);
        netstream
            .write_on_status(transaction_id, "status", "NetStream.Publish.Start", "")
            .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn publisher_release_and_reconnect_on_shutdown_or_kick() {
        for reason in ["shutdown", "kick", "timeout", "eof"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut peer = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (tx, rx) = watch::channel(false);
            let hub = Hub::new();
            let key = StreamKey::new("live", "x").unwrap();
            let mut session = ServerSession::with_shutdown(
                listener.accept().await.unwrap().0,
                hub.clone(),
                1,
                None,
                None,
                Some(rx),
            );
            session.client_caps.caps_ex = xflv::eflv::caps_ex_mask::RECONNECT;
            session.publisher = Some(
                RtmpPublisher::start(&hub, "live", "x", 64, None)
                    .await
                    .unwrap(),
            );
            let expected = match reason {
                "shutdown" => {
                    tx.send(true).unwrap();
                    Some("Server is shutting down.")
                }
                "kick" => {
                    assert!(hub.kick(&key));
                    Some("Stream terminated by administrator.")
                }
                "eof" => {
                    tokio::io::AsyncWriteExt::shutdown(&mut peer).await.unwrap();
                    None
                }
                _ => {
                    drop(tx);
                    None
                }
            };
            let err = session
                .read_into_buf(if reason == "timeout" {
                    Duration::ZERO
                } else {
                    Duration::from_secs(2)
                })
                .await
                .unwrap_err();
            if reason == "timeout" {
                assert!(matches!(err.value, SessionErrorValue::Timeout));
            } else {
                assert!(matches!(err.value, SessionErrorValue::Finish));
            }
            assert!(session.publisher.is_none());
            assert!(hub.get(&key).is_none());
            drop(session);
            let mut wire = Vec::new();
            peer.read_to_end(&mut wire).await.unwrap();
            if let Some(message) = expected {
                let reply = String::from_utf8_lossy(&wire);
                assert!(reply.contains("NetConnection.Connect.ReconnectRequest"));
                assert!(reply.contains(message));
            } else {
                assert!(wire.is_empty())
            }
        }
    }
}
