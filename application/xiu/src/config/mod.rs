pub mod errors;

use commonlib::auth::AuthAlgorithm;
use errors::ConfigError;
use hls::config::{HlsRemuxerConfig, HlsTriggerMode, S3UploadConfig};
use serde::Deserialize;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use xiu_core::hub::WebhookConfig;
use xiu_core::ring::DEFAULT_RING_CAPACITY;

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

fn default_idle_timeout_secs() -> u64 {
    15
}

fn default_webhook_timeout_ms() -> u64 {
    3_000
}

fn default_log_level() -> String {
    String::from("info")
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub rtmp: Option<RtmpConfig>,
    pub rtsp: Option<RtspConfig>,
    pub webrtc: Option<WebRtcConfig>,
    pub httpflv: Option<HttpFlvConfig>,
    pub hls: Option<HlsConfig>,
    pub api: Option<ApiConfig>,
    pub webhooks: Option<WebhooksSection>,
    #[serde(default)]
    pub auth: AuthSecretConfig,
    pub log: Option<LogConfig>,
}

impl Config {
    pub fn from_cli(
        rtmp_port: Option<u16>,
        rtsp_port: Option<u16>,
        webrtc_port: Option<u16>,
        httpflv_port: Option<u16>,
        hls_port: Option<u16>,
        api_port: Option<u16>,
        log_level: String,
    ) -> Self {
        Self {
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
                auth: None,
            }),
            httpflv: httpflv_port.filter(|&p| p > 0).map(|port| HttpFlvConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                auth: None,
            }),
            hls: hls_port.filter(|&p| p > 0).map(|port| HlsConfig {
                enabled: true,
                bind: default_bind_any(),
                port,
                mode: HlsMode::OnDemand,
                idle_timeout_secs: default_idle_timeout_secs(),
                record: false,
                auth: None,
                path: None,
                fragment: None,
                aof_ratio: None,
                live_ts_count: None,
                prefix: None,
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
                file: None,
            }),
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut active = 0usize;
        let mut check = |name: &str, enabled: bool, port: u16| -> Result<(), ConfigError> {
            if enabled {
                if port == 0 {
                    return Err(ConfigError::Invalid(format!("{name}.port must be > 0")));
                }
                active += 1;
            }
            Ok(())
        };

        if let Some(c) = &self.rtmp {
            check("rtmp", c.enabled, c.port)?;
        }
        if let Some(c) = &self.rtsp {
            check("rtsp", c.enabled, c.port)?;
        }
        if let Some(c) = &self.webrtc {
            check("webrtc", c.enabled, c.port)?;
        }
        if let Some(c) = &self.httpflv {
            check("httpflv", c.enabled, c.port)?;
        }
        if let Some(c) = &self.hls {
            check("hls", c.enabled, c.port)?;
        }
        if let Some(c) = &self.api {
            check("api", c.enabled, c.port)?;
        }

        if active == 0 {
            return Err(ConfigError::Invalid(
                "at least one listener must be enabled".to_owned(),
            ));
        }
        Ok(())
    }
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
    pub auth: Option<AuthConfig>,
}

impl WebRtcConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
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
    pub auth: Option<AuthConfig>,
}

impl HttpFlvConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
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
    pub mode: HlsMode,
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub record: bool,
    pub auth: Option<AuthConfig>,
    pub path: Option<String>,
    pub fragment: Option<i64>,
    pub aof_ratio: Option<i64>,
    pub live_ts_count: Option<usize>,
    pub prefix: Option<String>,
    pub s3: Option<S3Config>,
}

impl HlsConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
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
        HlsRemuxerConfig {
            mode: trigger_mode,
            need_record: self.record,
            path: self.path.clone(),
            fragment: self.fragment,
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

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    pub file: Option<LogFile>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LogFile {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub rotate: String,
    pub path: String,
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
