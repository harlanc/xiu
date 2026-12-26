pub mod errors;

use commonlib::auth::AuthAlgorithm;
use errors::ConfigError;
use hls::config::{HlsRemuxerConfig, HlsTlsConfig, HlsTriggerMode, HlsVariant, S3UploadConfig};
use serde::Deserialize;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use xiu_core::hub::WebhookConfig;
use xiu_core::ring::{DEFAULT_MERGED_WRITE_MS, DEFAULT_RING_CAPACITY};
use xmoq::config::{MoqServerConfig, DEFAULT_MOQ_PORT};
use xsrt::config::{
    DEFAULT_LATENCY_MS as DEFAULT_SRT_LATENCY_MS,
    DEFAULT_MAX_FLOW_WINDOW as DEFAULT_SRT_MAX_FLOW_WINDOW,
    DEFAULT_MAX_PACKET_SIZE as DEFAULT_SRT_MAX_PACKET_SIZE, DEFAULT_SRT_PORT,
};
use xsrt::crypto::KeySize as SrtKeySize;

fn default_true() -> bool {
    true
}

fn default_bind_any() -> IpAddr {
    IpAddr::V4(Ipv4Addr::UNSPECIFIED)
}

fn default_bind_loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn default_rtmp_port() -> u16 {
    1935
}

fn default_rtsp_port() -> u16 {
    554
}

fn default_webrtc_port() -> u16 {
    8900
}

fn default_srt_port() -> u16 {
    DEFAULT_SRT_PORT
}

fn default_srt_latency_ms() -> u16 {
    DEFAULT_SRT_LATENCY_MS
}

fn default_srt_max_packet_size() -> u32 {
    DEFAULT_SRT_MAX_PACKET_SIZE
}

fn default_srt_max_flow_window() -> u32 {
    DEFAULT_SRT_MAX_FLOW_WINDOW
}

fn default_moq_port() -> u16 {
    DEFAULT_MOQ_PORT
}

fn default_httpflv_port() -> u16 {
    8080
}

fn default_hls_port() -> u16 {
    8081
}

fn default_api_port() -> u16 {
    8000
}

fn default_initial_gops() -> usize {
    1
}

fn default_ring_capacity() -> usize {
    DEFAULT_RING_CAPACITY
}

fn default_merged_write_ms() -> u64 {
    DEFAULT_MERGED_WRITE_MS
}

fn default_idle_timeout_secs() -> u64 {
    15
}

fn default_webhook_timeout_ms() -> u64 {
    3_000
}

fn default_log_level() -> String {
    String::from("info")
}

fn default_log_rotate() -> String {
    String::from("day")
}

fn default_log_path() -> String {
    String::from("./logs")
}

fn default_log_max_files() -> usize {
    7
}

fn default_log_prefix() -> String {
    String::from("xiu")
}

#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeMode {
    #[default]
    #[serde(alias = "multi_thread")]
    Multi,
    #[serde(alias = "single", alias = "current_thread")]
    Current,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default)]
    pub mode: RuntimeMode,
    pub worker_threads: Option<usize>,
    #[serde(default = "default_merged_write_ms")]
    pub merged_write_ms: u64,
    #[serde(default = "default_true")]
    pub gop_cache: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            mode: RuntimeMode::Multi,
            worker_threads: None,
            merged_write_ms: default_merged_write_ms(),
            gop_cache: true,
        }
    }
}

impl RuntimeConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.worker_threads == Some(0) {
            return Err(ConfigError::Invalid(
                "runtime.worker_threads must be >= 1 when set".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub runtime: RuntimeConfig,
    pub rtmp: Option<RtmpConfig>,
    pub rtsp: Option<RtspConfig>,
    pub webrtc: Option<WebRtcConfig>,
    pub srt: Option<SrtConfig>,
    pub moq: Option<MoqConfig>,
    pub httpflv: Option<HttpFlvConfig>,
    pub hls: Option<HlsConfig>,
    pub api: Option<ApiConfig>,
    pub webhooks: Option<WebhooksSection>,
    #[serde(default)]
    pub auth: AuthSecretConfig,
    pub log: Option<LogConfig>,
}

impl Config {
    #[allow(clippy::too_many_arguments)]
    pub fn from_cli(
        rtmp_port: Option<u16>,
        rtsp_port: Option<u16>,
        webrtc_port: Option<u16>,
        srt_port: Option<u16>,
        moq_port: Option<u16>,
        httpflv_port: Option<u16>,
        hls_port: Option<u16>,
        api_port: Option<u16>,
        log_level: String,
    ) -> Self {
        Self {
            runtime: RuntimeConfig::default(),
            rtmp: rtmp_port.filter(|&p| p > 0).map(|port| RtmpConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                initial_gops: default_initial_gops(),
                ring_capacity: default_ring_capacity(),
                pull: None,
                push: Vec::new(),
                auth: None,
            }),
            rtsp: rtsp_port.filter(|&p| p > 0).map(|port| RtspConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                auth: None,
            }),
            webrtc: webrtc_port.filter(|&p| p > 0).map(|port| WebRtcConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                udp_port: None,
                public_ips: Vec::new(),
                auth: None,
            }),
            srt: srt_port.filter(|&p| p > 0).map(|port| SrtConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                latency_ms: default_srt_latency_ms(),
                passphrase: None,
                pbkeylen: None,
                max_packet_size: default_srt_max_packet_size(),
                max_flow_window: default_srt_max_flow_window(),
                initial_gops: default_initial_gops(),
                ring_capacity: default_ring_capacity(),
                auth: None,
            }),
            moq: moq_port.filter(|&p| p > 0).map(|port| MoqConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                web_ui: true,
                initial_gops: default_initial_gops(),
                ring_capacity: default_ring_capacity(),
                tls_cert: None,
                tls_key: None,
                auth: None,
            }),
            httpflv: httpflv_port.filter(|&p| p > 0).map(|port| HttpFlvConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                legacy_hevc: false,
                auth: None,
            }),
            hls: hls_port.filter(|&p| p > 0).map(|port| HlsConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                variant: HlsVariantConfig::default(),
                mode: HlsMode::OnDemand,
                idle_timeout_secs: default_idle_timeout_secs(),
                record: false,
                auth: None,
                path: None,
                fragment: None,
                part_duration_ms: None,
                aof_ratio: None,
                live_ts_count: None,
                prefix: None,
                tls_cert: None,
                tls_key: None,
                s3: None,
            }),
            api: api_port.filter(|&p| p > 0).map(|port| ApiConfig {
                enabled: true,
                bind: default_bind_loopback(),
                port,
                token: None,
            }),
            webhooks: None,
            auth: AuthSecretConfig::default(),
            log: Some(LogConfig {
                level: log_level,
                ..LogConfig::default()
            }),
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.runtime.validate()?;
        let mut tcp_listeners: Vec<(&'static str, IpAddr, u16)> = Vec::with_capacity(8);
        let mut udp_listeners: Vec<(&'static str, IpAddr, u16)> = Vec::with_capacity(4);
        let check_port = |proto: &'static str,
                          listeners: &mut Vec<(&'static str, IpAddr, u16)>,
                          name: &'static str,
                          enabled: bool,
                          bind: IpAddr,
                          port: u16|
         -> Result<(), ConfigError> {
            if enabled {
                if port == 0 {
                    return Err(ConfigError::Invalid(format!("{name}.port must be > 0")));
                }
                for &(prev_name, prev_bind, prev_port) in listeners.iter() {
                    if prev_port == port && ips_overlap(prev_bind, bind) {
                        return Err(ConfigError::Invalid(format!(
                            "{proto} port conflict on port {port} between '{prev_name}' ({prev_bind}:{prev_port}) and '{name}' ({bind}:{port})"
                        )));
                    }
                }
                listeners.push((name, bind, port));
            }
            Ok(())
        };

        if let Some(c) = &self.rtmp {
            check_port("TCP", &mut tcp_listeners, "rtmp", c.enabled, c.bind, c.port)?;
        }
        if let Some(c) = &self.rtsp {
            check_port("TCP", &mut tcp_listeners, "rtsp", c.enabled, c.bind, c.port)?;
        }
        if let Some(c) = &self.webrtc {
            c.validate()?;
            check_port(
                "TCP",
                &mut tcp_listeners,
                "webrtc",
                c.enabled,
                c.bind,
                c.port,
            )?;
            check_port(
                "UDP",
                &mut udp_listeners,
                "webrtc",
                c.enabled,
                c.bind,
                c.effective_udp_port(),
            )?;
        }
        if let Some(c) = &self.srt {
            c.to_protocol_config()
                .validate()
                .map_err(|e| ConfigError::Invalid(format!("srt: {e}")))?;
            check_port("UDP", &mut udp_listeners, "srt", c.enabled, c.bind, c.port)?;
        }
        if let Some(c) = &self.moq {
            c.validate()?;
            check_port("UDP", &mut udp_listeners, "moq", c.enabled, c.bind, c.port)?;
            if c.web_ui {
                check_port("TCP", &mut tcp_listeners, "moq", c.enabled, c.bind, c.port)?;
            }
        }
        if let Some(c) = &self.httpflv {
            check_port(
                "TCP",
                &mut tcp_listeners,
                "httpflv",
                c.enabled,
                c.bind,
                c.port,
            )?;
        }
        if let Some(c) = &self.hls {
            c.validate()?;
            check_port("TCP", &mut tcp_listeners, "hls", c.enabled, c.bind, c.port)?;
        }
        if let Some(c) = &self.api {
            check_port("TCP", &mut tcp_listeners, "api", c.enabled, c.bind, c.port)?;
        }
        if let Some(log_cfg) = &self.log {
            log_cfg.validate()?;
        }

        if tcp_listeners.is_empty() && udp_listeners.is_empty() {
            return Err(ConfigError::Invalid(
                "at least one listener must be enabled".to_owned(),
            ));
        }
        Ok(())
    }
}

fn ips_overlap(a: IpAddr, b: IpAddr) -> bool {
    a == b || a.is_unspecified() || b.is_unspecified()
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RtmpConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_any")]
    pub bind: IpAddr,
    #[serde(default = "default_rtmp_port")]
    pub port: u16,
    #[serde(default = "default_initial_gops")]
    pub initial_gops: usize,
    #[serde(default = "default_ring_capacity")]
    pub ring_capacity: usize,
    pub pull: Option<RtmpRelayEndpoint>,
    #[serde(default)]
    pub push: Vec<RtmpRelayEndpoint>,
    pub auth: Option<AuthConfig>,
}

impl RtmpConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RtmpRelayEndpoint {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub address: String,
    #[serde(default = "default_rtmp_port")]
    pub port: u16,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RtspConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_any")]
    pub bind: IpAddr,
    #[serde(default = "default_rtsp_port")]
    pub port: u16,
    pub auth: Option<AuthConfig>,
}

impl RtspConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WebRtcConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_any")]
    pub bind: IpAddr,
    #[serde(default = "default_webrtc_port")]
    pub port: u16,
    pub udp_port: Option<u16>,
    #[serde(default)]
    pub public_ips: Vec<IpAddr>,
    pub auth: Option<AuthConfig>,
}

impl WebRtcConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }

    pub fn effective_udp_port(&self) -> u16 {
        self.udp_port.unwrap_or(self.port)
    }

    pub fn udp_socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.effective_udp_port())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.port == 0 {
            return Err(ConfigError::Invalid("webrtc.port must be > 0".to_owned()));
        }
        if self.udp_port == Some(0) {
            return Err(ConfigError::Invalid(
                "webrtc.udp_port must be > 0".to_owned(),
            ));
        }
        for &ip in &self.public_ips {
            if ip.is_unspecified() || ip.is_multicast() {
                return Err(ConfigError::Invalid(format!(
                    "webrtc.public_ips contains invalid host candidate IP: {ip}"
                )));
            }
            if self.bind.is_ipv4() && matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none())
            {
                return Err(ConfigError::Invalid(format!(
                    "webrtc.public_ips cannot contain IPv6 address {ip} when webrtc.bind ({}) is IPv4",
                    self.bind
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SrtConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_any")]
    pub bind: IpAddr,
    #[serde(default = "default_srt_port")]
    pub port: u16,
    #[serde(default = "default_srt_latency_ms")]
    pub latency_ms: u16,
    pub passphrase: Option<String>,
    pub pbkeylen: Option<SrtKeySize>,
    #[serde(default = "default_srt_max_packet_size")]
    pub max_packet_size: u32,
    #[serde(default = "default_srt_max_flow_window")]
    pub max_flow_window: u32,
    #[serde(default = "default_initial_gops")]
    pub initial_gops: usize,
    #[serde(default = "default_ring_capacity")]
    pub ring_capacity: usize,
    pub auth: Option<AuthConfig>,
}

impl SrtConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }

    pub fn to_protocol_config(&self) -> xsrt::config::SrtConfig {
        xsrt::config::SrtConfig {
            enabled: self.enabled,
            bind: self.bind.to_string(),
            port: self.port,
            latency_ms: self.latency_ms,
            passphrase: self.passphrase.clone(),
            pbkeylen: self.pbkeylen,
            max_packet_size: self.max_packet_size,
            max_flow_window: self.max_flow_window,
            initial_gops: self.initial_gops,
            ring_capacity: self.ring_capacity,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct MoqConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_any")]
    pub bind: IpAddr,
    #[serde(default = "default_moq_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub web_ui: bool,
    #[serde(default = "default_initial_gops")]
    pub initial_gops: usize,
    #[serde(default = "default_ring_capacity")]
    pub ring_capacity: usize,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub auth: Option<AuthConfig>,
}

impl MoqConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.initial_gops == 0 {
            return Err(ConfigError::Invalid(
                "moq.initial_gops must be >= 1".to_owned(),
            ));
        }
        if self.ring_capacity == 0 {
            return Err(ConfigError::Invalid(
                "moq.ring_capacity must be >= 1".to_owned(),
            ));
        }
        match (
            self.tls_cert.as_deref().map(str::trim),
            self.tls_key.as_deref().map(str::trim),
        ) {
            (None, None) => {}
            (Some(cert), Some(key)) => {
                if cert.is_empty() || key.is_empty() {
                    return Err(ConfigError::Invalid(
                        "moq.tls_cert and moq.tls_key must not be empty when set".to_owned(),
                    ));
                }
            }
            _ => {
                return Err(ConfigError::Invalid(
                    "moq.tls_cert and moq.tls_key must both be set or both omitted".to_owned(),
                ));
            }
        }
        self.to_protocol_config()
            .validate()
            .map_err(|e| ConfigError::Invalid(format!("moq: {e}")))?;
        Ok(())
    }

    pub fn to_protocol_config(&self) -> MoqServerConfig {
        MoqServerConfig {
            enabled: self.enabled,
            bind: self.bind.to_string(),
            port: self.port,
            web_ui: self.web_ui,
            initial_gops: self.initial_gops,
            ring_capacity: self.ring_capacity,
            tls_cert: self
                .tls_cert
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            tls_key: self
                .tls_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct HttpFlvConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_any")]
    pub bind: IpAddr,
    #[serde(default = "default_httpflv_port")]
    pub port: u16,
    #[serde(default)]
    pub legacy_hevc: bool,
    pub auth: Option<AuthConfig>,
}

impl HttpFlvConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }
}

#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub enum HlsVariantConfig {
    #[default]
    #[serde(rename = "mpegts")]
    MpegTs,
    #[serde(rename = "fmp4")]
    Fmp4,
    #[serde(rename = "low_latency")]
    LowLatency,
}

impl From<HlsVariantConfig> for HlsVariant {
    fn from(value: HlsVariantConfig) -> Self {
        match value {
            HlsVariantConfig::MpegTs => Self::MpegTs,
            HlsVariantConfig::Fmp4 => Self::Fmp4,
            HlsVariantConfig::LowLatency => Self::LowLatency,
        }
    }
}

#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HlsMode {
    #[default]
    OnDemand,
    EagerRecord,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct HlsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_any")]
    pub bind: IpAddr,
    #[serde(default = "default_hls_port")]
    pub port: u16,
    #[serde(default)]
    pub variant: HlsVariantConfig,
    #[serde(default)]
    pub mode: HlsMode,
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub record: bool,
    pub auth: Option<AuthConfig>,
    pub path: Option<String>,
    pub fragment: Option<i64>,
    pub part_duration_ms: Option<u64>,
    pub aof_ratio: Option<i64>,
    pub live_ts_count: Option<usize>,
    pub prefix: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub s3: Option<S3Config>,
}

impl HlsConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(frag) = self.fragment {
            if frag <= 0 {
                return Err(ConfigError::Invalid(format!(
                    "hls.fragment must be >= 1, got {frag}"
                )));
            }
        }
        let fragment_ms = (self.fragment.unwrap_or(2) as u64).saturating_mul(1_000);
        if let Some(part_ms) = self.part_duration_ms {
            if !(100..=1_000).contains(&part_ms) {
                return Err(ConfigError::Invalid(format!(
                    "hls.part_duration_ms must be in 100..=1000, got {part_ms}"
                )));
            }
            if part_ms >= fragment_ms {
                return Err(ConfigError::Invalid(format!(
                    "hls.part_duration_ms ({part_ms}ms) must be < hls.fragment * 1000 ({fragment_ms}ms)"
                )));
            }
        }
        match (
            self.tls_cert.as_deref().map(str::trim),
            self.tls_key.as_deref().map(str::trim),
        ) {
            (None, None) => {}
            (Some(cert), Some(key)) => {
                if cert.is_empty() || key.is_empty() {
                    return Err(ConfigError::Invalid(
                        "hls.tls_cert and hls.tls_key must not be empty when set".to_owned(),
                    ));
                }
            }
            _ => {
                return Err(ConfigError::Invalid(
                    "hls.tls_cert and hls.tls_key must both be set or both omitted".to_owned(),
                ));
            }
        }
        Ok(())
    }

    pub fn remuxer_config(&self) -> HlsRemuxerConfig {
        let s3_enabled = self.s3.as_ref().is_some_and(|s| s.enabled);
        let trigger_mode = match self.mode {
            HlsMode::EagerRecord => HlsTriggerMode::EagerRecord,
            HlsMode::OnDemand if self.record || s3_enabled => HlsTriggerMode::EagerRecord,
            HlsMode::OnDemand => HlsTriggerMode::OnDemand {
                idle_timeout_secs: self.idle_timeout_secs,
            },
        };
        let tls = match (
            self.tls_cert.as_deref().map(str::trim),
            self.tls_key.as_deref().map(str::trim),
        ) {
            (Some(cert), Some(key)) if !cert.is_empty() && !key.is_empty() => Some(HlsTlsConfig {
                cert_path: cert.to_owned(),
                key_path: key.to_owned(),
            }),
            _ => None,
        };
        HlsRemuxerConfig {
            variant: self.variant.into(),
            mode: trigger_mode,
            need_record: self.record,
            path: self.path.clone(),
            fragment: self.fragment,
            part_duration_ms: self.part_duration_ms,
            aof_ratio: self.aof_ratio,
            live_ts_count: self.live_ts_count,
            prefix: self.prefix.clone(),
            s3: self
                .s3
                .as_ref()
                .filter(|c| c.enabled)
                .map(|c| S3UploadConfig {
                    bucket: c.bucket.clone(),
                    prefix: c.prefix.clone(),
                }),
            tls,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ApiConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bind_loopback")]
    pub bind: IpAddr,
    #[serde(default = "default_api_port")]
    pub port: u16,
    pub token: Option<String>,
}

impl ApiConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WebhooksSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_webhook_timeout_ms")]
    pub timeout_ms: u64,
    pub on_publish: Option<String>,
    pub on_unpublish: Option<String>,
    pub on_play: Option<String>,
    pub on_stop: Option<String>,
    pub on_hls: Option<String>,
}

impl WebhooksSection {
    pub fn to_hub_config(&self) -> WebhookConfig {
        WebhookConfig {
            on_publish: self.on_publish.clone(),
            on_unpublish: self.on_unpublish.clone(),
            on_play: self.on_play.clone(),
            on_stop: self.on_stop.clone(),
            on_hls: self.on_hls.clone(),
            timeout_ms: self.timeout_ms,
        }
    }
}

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthSecretConfig {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub password: String,
    pub push_password: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    #[serde(default)]
    pub pull_enabled: bool,
    pub push_enabled: Option<bool>,
    pub algorithm: AuthAlgorithm,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct S3Config {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub bucket: String,
    pub region: String,
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    pub endpoint: Option<String>,
    pub prefix: Option<String>,
}

#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    pub filter: Option<String>,
    #[serde(default)]
    pub format: LogFormat,
    #[serde(default = "default_true")]
    pub console: bool,
    pub file: Option<LogFile>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            filter: None,
            format: LogFormat::Text,
            console: true,
            file: None,
        }
    }
}

impl LogConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        let directive = match &self.filter {
            Some(f) => {
                let trimmed = f.trim();
                if trimmed.is_empty() {
                    return Err(ConfigError::Invalid(
                        "log.filter must not be empty when set".to_owned(),
                    ));
                }
                trimmed
            }
            None => {
                let trimmed = self.level.trim();
                if trimmed.is_empty() {
                    return Err(ConfigError::Invalid(
                        "log.level must not be empty".to_owned(),
                    ));
                }
                trimmed
            }
        };
        tracing_subscriber::EnvFilter::try_new(directive)
            .map_err(|e| ConfigError::Invalid(format!("invalid log filter '{directive}': {e}")))?;

        if let Some(file) = &self.file {
            match file.rotate.trim() {
                "day" | "hour" | "minute" | "never" => {}
                other => {
                    return Err(ConfigError::Invalid(format!(
                        "invalid log.file.rotate '{other}', expected day|hour|minute|never"
                    )));
                }
            }
            if file.enabled {
                if file.path.trim().is_empty() {
                    return Err(ConfigError::Invalid(
                        "log.file.path must not be empty when enabled".to_owned(),
                    ));
                }
                if file.prefix.trim().is_empty() {
                    return Err(ConfigError::Invalid(
                        "log.file.prefix must not be empty when enabled".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LogFile {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_log_rotate")]
    pub rotate: String,
    #[serde(default = "default_log_path")]
    pub path: String,
    #[serde(default = "default_log_max_files")]
    pub max_files: usize,
    #[serde(default = "default_log_prefix")]
    pub prefix: String,
}

pub fn load(cfg_path: &str) -> Result<Config, ConfigError> {
    let ext = Path::new(cfg_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if ext != "toml" {
        return Err(ConfigError::UnsupportedFormat(ext.to_owned()));
    }
    let content = fs::read_to_string(cfg_path)?;
    let cfg: Config = toml::from_str(&content)?;
    cfg.validate()?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_defaults_when_omitted() {
        let cfg: Config = toml::from_str("[rtmp]\nport = 1935\n").expect("parse config");
        cfg.validate().expect("valid config");
        assert_eq!(cfg.runtime, RuntimeConfig::default());
        assert_eq!(cfg.runtime.mode, RuntimeMode::Multi);
        assert_eq!(cfg.runtime.worker_threads, None);
        assert_eq!(cfg.runtime.merged_write_ms, DEFAULT_MERGED_WRITE_MS);
        assert!(cfg.runtime.gop_cache);
    }

    #[test]
    fn runtime_custom_current_mode_and_options() {
        let toml_str = r#"
[runtime]
mode = "current"
merged_write_ms = 0
gop_cache = false

[rtmp]
port = 1935
"#;
        let cfg: Config = toml::from_str(toml_str).expect("parse config");
        cfg.validate().expect("valid config");
        assert_eq!(cfg.runtime.mode, RuntimeMode::Current);
        assert_eq!(cfg.runtime.merged_write_ms, 0);
        assert!(!cfg.runtime.gop_cache);
    }

    #[test]
    fn runtime_rejects_zero_worker_threads() {
        let toml_str = r#"
[runtime]
mode = "multi"
worker_threads = 0

[rtmp]
port = 1935
"#;
        let cfg: Config = toml::from_str(toml_str).expect("parse config");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn example_config_parses_and_validates() {
        let content = include_str!("examples/config.toml");
        let cfg: Config = toml::from_str(content).expect("parse example config");
        cfg.validate().expect("validate example config");
        assert_eq!(cfg.runtime.mode, RuntimeMode::Multi);
    }
}
