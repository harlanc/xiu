use {
    super::errors::NetConnectionError,
    crate::{
        chunk::{define as chunk_define, packetizer::ChunkPacketizer, ChunkInfo},
        messages::define as messages_define,
    },
    indexmap::IndexMap,
    std::collections::HashMap,
    tokio::io::AsyncWrite,
    xflv::{
        amf0::{amf0_writer::Amf0Writer, define::Amf0ValueType},
        eflv::{
            caps_ex_mask, fourcc_info_mask, video_function_mask, FlvMuxPreference, FOURCC_AV01,
            FOURCC_AVC1, FOURCC_HVC1, FOURCC_MP4A, FOURCC_OPUS,
        },
    },
};

/// Negotiated Enhanced RTMP (v1/v2) peer capabilities extracted from `connect` or `_result`.
#[derive(Clone, Default, Debug)]
pub struct EnhancedCapabilities {
    pub is_enhanced: bool,
    pub video_wildcard: bool,
    pub audio_wildcard: bool,
    pub video_fourccs: HashMap<[u8; 4], u32>,
    pub audio_fourccs: HashMap<[u8; 4], u32>,
    pub caps_ex: u32,
    pub video_function: u32,
}

impl EnhancedCapabilities {
    pub fn from_amf_map(map: &IndexMap<String, Amf0ValueType>) -> Self {
        let mut caps = Self::default();
        caps.merge_amf_map(map);
        caps
    }

    pub fn merge_amf_map(&mut self, map: &IndexMap<String, Amf0ValueType>) {
        if let Some(Amf0ValueType::Number(vf)) = map.get("videoFunction") {
            if *vf >= 0.0 {
                self.video_function |= *vf as u32;
            }
        }
        if let Some(Amf0ValueType::Number(ce)) = map.get("capsEx") {
            self.is_enhanced = true;
            if *ce >= 0.0 {
                self.caps_ex |= *ce as u32;
            }
        }
        if let Some(val) = map.get("fourCcList") {
            self.is_enhanced = true;
            let default_mask = fourcc_info_mask::CAN_DECODE
                | fourcc_info_mask::CAN_ENCODE
                | fourcc_info_mask::CAN_FORWARD;
            match val {
                Amf0ValueType::StrictArray(arr) => {
                    for item in arr {
                        if let Amf0ValueType::UTF8String(s) = item {
                            self.insert_fourcc_entry(s, default_mask, true, true);
                        }
                    }
                }
                Amf0ValueType::Object(obj) | Amf0ValueType::EcmaArray(obj) => {
                    for (_, item) in obj {
                        if let Amf0ValueType::UTF8String(s) = item {
                            self.insert_fourcc_entry(s, default_mask, true, true);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(Amf0ValueType::Object(vmap) | Amf0ValueType::EcmaArray(vmap)) =
            map.get("videoFourCcInfoMap")
        {
            self.is_enhanced = true;
            for (k, v) in vmap {
                let mask = match v {
                    Amf0ValueType::Number(n) if *n >= 0.0 => *n as u32,
                    _ => 0,
                };
                self.insert_fourcc_entry(k, mask, true, false);
            }
        }
        if let Some(Amf0ValueType::Object(amap) | Amf0ValueType::EcmaArray(amap)) =
            map.get("audioFourCcInfoMap")
        {
            self.is_enhanced = true;
            for (k, v) in amap {
                let mask = match v {
                    Amf0ValueType::Number(n) if *n >= 0.0 => *n as u32,
                    _ => 0,
                };
                self.insert_fourcc_entry(k, mask, false, true);
            }
        }
    }

    fn insert_fourcc_entry(&mut self, key: &str, mask: u32, is_video: bool, is_audio: bool) {
        if key == "*" {
            if mask > 0 {
                if is_video {
                    self.video_wildcard = true;
                }
                if is_audio {
                    self.audio_wildcard = true;
                }
            }
            return;
        }
        if let Ok(fcc) = <[u8; 4]>::try_from(key.as_bytes()) {
            if is_video {
                *self.video_fourccs.entry(fcc).or_insert(0) |= mask;
            }
            if is_audio {
                *self.audio_fourccs.entry(fcc).or_insert(0) |= mask;
            }
        }
    }

    #[inline]
    pub fn supports_video_fourcc(&self, fourcc: [u8; 4]) -> bool {
        if self.video_wildcard {
            return true;
        }
        self.video_fourccs.get(&fourcc).copied().unwrap_or(0)
            & (fourcc_info_mask::CAN_DECODE | fourcc_info_mask::CAN_FORWARD)
            != 0
    }

    #[inline]
    pub fn supports_audio_fourcc(&self, fourcc: [u8; 4]) -> bool {
        if self.audio_wildcard {
            return true;
        }
        self.audio_fourccs.get(&fourcc).copied().unwrap_or(0)
            & (fourcc_info_mask::CAN_DECODE | fourcc_info_mask::CAN_FORWARD)
            != 0
    }

    #[inline]
    pub fn supports_reconnect(&self) -> bool {
        (self.caps_ex & caps_ex_mask::RECONNECT) != 0
    }

    #[inline]
    pub fn supports_video_metadata(&self) -> bool {
        self.is_enhanced
            || (self.video_function & (video_function_mask::HDR | video_function_mask::PACKET_TYPE_METADATA))
                != 0
    }

    #[inline]
    pub fn to_mux_preference(&self) -> FlvMuxPreference {
        FlvMuxPreference {
            enhanced_hevc: self.supports_video_fourcc(FOURCC_HVC1),
            enhanced_opus: self.supports_audio_fourcc(FOURCC_OPUS),
            allow_video_metadata: self.supports_video_metadata(),
        }
    }
}

pub fn populate_server_enhanced_amf(props: &mut IndexMap<String, Amf0ValueType>) {
    let full_mask = (fourcc_info_mask::CAN_DECODE
        | fourcc_info_mask::CAN_ENCODE
        | fourcc_info_mask::CAN_FORWARD) as f64;

    props.insert(
        String::from("fourCcList"),
        Amf0ValueType::StrictArray(
            [FOURCC_AVC1, FOURCC_HVC1, FOURCC_AV01, FOURCC_MP4A, FOURCC_OPUS]
                .into_iter()
                .map(|fcc| Amf0ValueType::UTF8String(std::str::from_utf8(&fcc).unwrap().to_owned()))
                .collect(),
        ),
    );

    let mut vmap = IndexMap::new();
    for fcc in [FOURCC_AVC1, FOURCC_HVC1, FOURCC_AV01] {
        vmap.insert(
            std::str::from_utf8(&fcc).unwrap().to_owned(),
            Amf0ValueType::Number(full_mask),
        );
    }
    props.insert(String::from("videoFourCcInfoMap"), Amf0ValueType::Object(vmap));

    let mut amap = IndexMap::new();
    for fcc in [FOURCC_MP4A, FOURCC_OPUS] {
        amap.insert(
            std::str::from_utf8(&fcc).unwrap().to_owned(),
            Amf0ValueType::Number(full_mask),
        );
    }
    props.insert(String::from("audioFourCcInfoMap"), Amf0ValueType::Object(amap));

    props.insert(
        String::from("capsEx"),
        Amf0ValueType::Number(caps_ex_mask::ALL_SUPPORTED as f64),
    );
}

#[derive(Clone, Default, Debug)]
pub struct ConnectProperties {
    pub app: Option<String>,         // Server application name, e.g.: testapp
    pub flash_ver: Option<String>,   // Flash Player version, FMSc/1.0
    pub swf_url: Option<String>,     // URL of the source SWF file file://C:/FlvPlayer.swf
    pub tc_url: Option<String>,      // URL of the Server, rtmp://host:1935/testapp/instance1
    pub fpad: Option<bool>,          // True if proxy is being used.
    pub capabilities: Option<f64>,   // double default: 15
    pub audio_codecs: Option<f64>,   // double default: 4071
    pub video_codecs: Option<f64>,   // double default: 252
    pub video_function: Option<f64>, // double default: 1
    pub object_encoding: Option<f64>,
    pub page_url: Option<String>, // http://host/sample.html
    pub pub_type: Option<String>,
    pub announce_enhanced: bool,
}

impl ConnectProperties {
    pub fn new(app_name: String) -> Self {
        Self {
            app: Some(app_name),
            flash_ver: Some("LNX 9,0,124,2".to_string()),
            swf_url: Some("".to_string()),
            tc_url: Some("".to_string()),
            fpad: Some(false),
            capabilities: Some(15_f64),
            audio_codecs: Some(4071_f64),
            video_codecs: Some(252_f64),
            video_function: Some(1_f64),
            object_encoding: Some(0_f64),
            page_url: Some("".to_string()),
            pub_type: Some("nonprivate".to_string()),
            announce_enhanced: false,
        }
    }
    pub fn new_none() -> Self {
        Self::default()
    }
}

pub struct NetConnection<'a, W> {
    amf0_writer: Amf0Writer,
    packetizer: ChunkPacketizer<'a, W>,
}

impl<'a, W: AsyncWrite + Unpin> NetConnection<'a, W> {
    pub fn new(io: &'a mut W) -> Self {
        Self {
            amf0_writer: Amf0Writer::new(),
            packetizer: ChunkPacketizer::new(io),
        }
    }

    async fn write_chunk(&mut self) -> Result<(), NetConnectionError> {
        let data = self.amf0_writer.extract_current_bytes();
        let mut chunk_info = ChunkInfo::new(
            chunk_define::csid_type::COMMAND_AMF0_AMF3,
            chunk_define::chunk_type::TYPE_0,
            0,
            data.len() as u32,
            messages_define::msg_type_id::COMMAND_AMF0,
            0,
            data,
        );

        self.packetizer.write_chunk(&mut chunk_info).await?;
        Ok(())
    }

    pub async fn write_connect_with_value(
        &mut self,
        transaction_id: &f64,
        properties: IndexMap<String, Amf0ValueType>,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("connect")?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_object(&properties)?;
        self.write_chunk().await
    }

    pub async fn write_connect(
        &mut self,
        transaction_id: &f64,
        properties: &ConnectProperties,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("connect")?;
        self.amf0_writer.write_number(transaction_id)?;

        let mut properties_map = IndexMap::new();

        if let Some(app) = properties.app.clone() {
            properties_map.insert(String::from("app"), Amf0ValueType::UTF8String(app));
        }
        if let Some(pub_type) = properties.pub_type.clone() {
            properties_map.insert(String::from("type"), Amf0ValueType::UTF8String(pub_type));
        }
        if let Some(flash_ver) = properties.flash_ver.clone() {
            properties_map.insert(
                String::from("flashVer"),
                Amf0ValueType::UTF8String(flash_ver),
            );
        }
        if let Some(tc_url) = properties.tc_url.clone() {
            properties_map.insert(String::from("tcUrl"), Amf0ValueType::UTF8String(tc_url));
        }
        if let Some(swf_url) = properties.swf_url.clone() {
            properties_map.insert(String::from("swfUrl"), Amf0ValueType::UTF8String(swf_url));
        }
        if let Some(page_url) = properties.page_url.clone() {
            properties_map.insert(String::from("pageUrl"), Amf0ValueType::UTF8String(page_url));
        }
        if let Some(fpad) = properties.fpad {
            properties_map.insert(String::from("fpad"), Amf0ValueType::Boolean(fpad));
        }
        if let Some(capabilities) = properties.capabilities {
            properties_map.insert(
                String::from("capabilities"),
                Amf0ValueType::Number(capabilities),
            );
        }
        if let Some(audio_codecs) = properties.audio_codecs {
            properties_map.insert(
                String::from("audioCodecs"),
                Amf0ValueType::Number(audio_codecs),
            );
        }
        if let Some(video_codecs) = properties.video_codecs {
            properties_map.insert(
                String::from("videoCodecs"),
                Amf0ValueType::Number(video_codecs),
            );
        }
        if let Some(video_function) = properties.video_function {
            properties_map.insert(
                String::from("videoFunction"),
                Amf0ValueType::Number(video_function),
            );
        }
        if let Some(object_encoding) = properties.object_encoding {
            properties_map.insert(
                String::from("objectEncoding"),
                Amf0ValueType::Number(object_encoding),
            );
        }
        if properties.announce_enhanced {
            populate_server_enhanced_amf(&mut properties_map);
        }

        self.amf0_writer.write_object(&properties_map)?;
        self.write_chunk().await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn write_connect_response(
        &mut self,
        transaction_id: &f64,
        fmsver: &str,
        capabilities: &f64,
        code: &str,
        level: &str,
        description: &str,
        encoding: &f64,
    ) -> Result<(), NetConnectionError> {
        self.write_connect_response_ext(
            transaction_id,
            fmsver,
            capabilities,
            code,
            level,
            description,
            encoding,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn write_connect_response_ext(
        &mut self,
        transaction_id: &f64,
        fmsver: &str,
        capabilities: &f64,
        code: &str,
        level: &str,
        description: &str,
        encoding: &f64,
        echo_enhanced: bool,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("_result")?;
        self.amf0_writer.write_number(transaction_id)?;

        let mut properties_map_a = IndexMap::new();
        properties_map_a.insert(
            String::from("fmsVer"),
            Amf0ValueType::UTF8String(fmsver.to_owned()),
        );
        properties_map_a.insert(
            String::from("capabilities"),
            Amf0ValueType::Number(*capabilities),
        );
        if echo_enhanced {
            populate_server_enhanced_amf(&mut properties_map_a);
        }

        self.amf0_writer.write_object(&properties_map_a)?;

        let mut properties_map_b = IndexMap::new();
        properties_map_b.insert(
            String::from("level"),
            Amf0ValueType::UTF8String(level.to_owned()),
        );
        properties_map_b.insert(
            String::from("code"),
            Amf0ValueType::UTF8String(code.to_owned()),
        );
        properties_map_b.insert(
            String::from("description"),
            Amf0ValueType::UTF8String(description.to_owned()),
        );
        properties_map_b.insert(
            String::from("objectEncoding"),
            Amf0ValueType::Number(*encoding),
        );
        if echo_enhanced {
            populate_server_enhanced_amf(&mut properties_map_b);
        }

        self.amf0_writer.write_object(&properties_map_b)?;

        self.write_chunk().await
    }

    /// Sends an E-RTMP v2 `NetConnection.Connect.ReconnectRequest` `onStatus` command (`TransactionID = 0`).
    pub async fn write_reconnect_request(
        &mut self,
        tc_url: Option<&str>,
        description: &str,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("onStatus")?;
        self.amf0_writer.write_number(&0.0)?;
        self.amf0_writer.write_null()?;

        let mut info = IndexMap::new();
        info.insert(
            String::from("level"),
            Amf0ValueType::UTF8String(String::from("status")),
        );
        info.insert(
            String::from("code"),
            Amf0ValueType::UTF8String(String::from("NetConnection.Connect.ReconnectRequest")),
        );
        if !description.is_empty() {
            info.insert(
                String::from("description"),
                Amf0ValueType::UTF8String(description.to_owned()),
            );
        }
        if let Some(url) = tc_url {
            info.insert(
                String::from("tcUrl"),
                Amf0ValueType::UTF8String(url.to_owned()),
            );
        }
        self.amf0_writer.write_object(&info)?;
        self.write_chunk().await
    }

    pub async fn write_create_stream(
        &mut self,
        transaction_id: &f64,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("createStream")?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;

        self.write_chunk().await
    }

    pub async fn write_create_stream_response(
        &mut self,
        transaction_id: &f64,
        stream_id: &f64,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("_result")?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_number(stream_id)?;

        self.write_chunk().await
    }

    pub async fn write_get_stream_length(
        &mut self,
        transaction_id: &f64,
        stream_name: &str,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("getStreamLength")?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_string(stream_name)?;

        self.write_chunk().await
    }

    pub async fn error(
        &mut self,
        transaction_id: &f64,
        code: &str,
        level: &str,
        description: &str,
    ) -> Result<(), NetConnectionError> {
        self.amf0_writer.write_string("_error")?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;

        let mut properties_map = IndexMap::new();
        properties_map.insert(
            String::from("level"),
            Amf0ValueType::UTF8String(level.to_owned()),
        );
        properties_map.insert(
            String::from("code"),
            Amf0ValueType::UTF8String(code.to_owned()),
        );
        properties_map.insert(
            String::from("description"),
            Amf0ValueType::UTF8String(description.to_owned()),
        );
        self.amf0_writer.write_object(&properties_map)?;

        self.write_chunk().await
    }
}
