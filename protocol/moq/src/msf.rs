//! IETF `draft-ietf-moq-msf-01` (with `draft-00` backward-compatible parsing) Catalog codec
//! and lossless bidirectional mapping with `xiu_core::ring::TrackCatalog`
//! across H.264, H.265, AV1, AAC, and Opus.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use xiu_core::media::{AudioCodec, AudioCodecConfig, VideoCodec, VideoCodecConfig};
use xiu_core::ring::TrackCatalog;

use crate::error::MoqError;

pub const DEFAULT_CATALOG_TRACK_NAME: &str = "catalog";
pub const DEFAULT_VIDEO_TRACK_NAME: &str = "video";
pub const DEFAULT_AUDIO_TRACK_NAME: &str = "audio";
pub const MSF_VERSION_DRAFT01: &str = "draft-01";
pub const PACKAGING_LOC: &str = "loc";

/// Maximum serialized MSF catalog size and resolved `initData` aggregate byte cap (4 MiB).
pub const MAX_MSF_CATALOG_BYTES: usize = 4 * 1024 * 1024;

/// Version-agnostic MSF catalog snapshot: parses both `draft-00` (`version: 1` + inline `initData`)
/// and `draft-01` (`version: "draft-01"` + `initDataList`/`initRef`), always serializing as `draft-01`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MsfCatalog {
    pub generated_at: Option<u64>,
    pub is_complete: bool,
    pub tracks: Vec<MsfTrack>,
}

/// Single track entry in an MSF catalog (`init_data` is already base64-decoded and dereferenced).
#[derive(Clone, Debug, PartialEq)]
pub struct MsfTrack {
    pub name: String,
    pub namespace: Option<String>,
    pub packaging: String,
    pub is_live: bool,
    pub role: Option<String>,
    pub label: Option<String>,
    pub lang: Option<String>,
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub framerate: Option<f64>,
    pub samplerate: Option<u32>,
    pub channel_config: Option<String>,
    pub bitrate: Option<u64>,
    pub init_data: Option<Bytes>,
    pub render_group: Option<u32>,
    pub alt_group: Option<u32>,
    pub max_grp_sap_starting_type: Option<u8>,
    pub max_obj_sap_starting_type: Option<u8>,
}

impl MsfTrack {
    pub fn new_loc(name: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            namespace: None,
            packaging: PACKAGING_LOC.to_owned(),
            is_live: true,
            role: Some(role.into()),
            label: None,
            lang: None,
            codec: None,
            width: None,
            height: None,
            framerate: None,
            samplerate: None,
            channel_config: None,
            bitrate: None,
            init_data: None,
            render_group: Some(1),
            alt_group: None,
            max_grp_sap_starting_type: None,
            max_obj_sap_starting_type: None,
        }
    }
}

/// Resolved LOC media tracks extracted from an incoming MSF catalog for `xmoq` ingest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedMsfTracks {
    pub video: Option<ResolvedVideoTrack>,
    pub audio: Option<ResolvedAudioTrack>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedVideoTrack {
    pub track_name: String,
    pub codec: VideoCodec,
    /// `Some` when `initData` (`avcC`/`hvcC`/`av1C`) was provided in the catalog;
    /// `None` when parameter sets arrive in-band (e.g. `avc3.*` Annex-B keyframes).
    pub config: Option<VideoCodecConfig>,
    /// Length-prefix byte size (`1..=4`, typically `4`) when `avcC`/`hvcC` `initData` is present;
    /// `None` when frames use Annex-B start codes (`initData` absent).
    pub nalu_len_size: Option<usize>,
    pub coded_width: Option<u32>,
    pub coded_height: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAudioTrack {
    pub track_name: String,
    pub codec: AudioCodec,
    pub config: AudioCodecConfig,
}

impl MsfCatalog {
    /// Parses an MSF `draft-00` or `draft-01` JSON catalog payload.
    pub fn from_json_bytes(raw: &[u8]) -> Result<Self, MoqError> {
        if raw.len() > MAX_MSF_CATALOG_BYTES {
            return Err(MoqError::MessageTooLarge(raw.len()));
        }
        let s = std::str::from_utf8(raw).map_err(|_| MoqError::InvalidUtf8)?;
        serde_json::from_str(s).map_err(|e| MoqError::Msf(e.to_string()))
    }

    /// Serializes this catalog as UTF-8 `draft-01` JSON bytes (`initDataList` + `initRef`).
    pub fn to_json_bytes(&self) -> Result<Bytes, MoqError> {
        serde_json::to_vec(self)
            .map(Bytes::from)
            .map_err(|e| MoqError::Msf(e.to_string()))
    }

    /// Builds an MSF `draft-01` catalog from `xiu-core`'s `TrackCatalog` snapshot.
    pub fn from_track_catalog(catalog: &TrackCatalog, generated_at_ms: Option<u64>) -> Self {
        let mut tracks = Vec::with_capacity(2);

        if let Some(video) = catalog.video.as_deref() {
            let mut t = MsfTrack::new_loc(DEFAULT_VIDEO_TRACK_NAME, "video");
            t.max_grp_sap_starting_type = Some(1);
            match video {
                VideoCodecConfig::H264 {
                    sps,
                    pps,
                    width,
                    height,
                } => {
                    t.codec = Some(xiu_codec::h264::rfc6381_codec(sps));
                    t.init_data = Some(xiu_codec::h264::build_avcc(sps, pps));
                    let (w, h) = if *width > 0 && *height > 0 {
                        (*width, *height)
                    } else {
                        xiu_codec::h264::parse_sps_dimensions(sps)
                    };
                    if w > 0 && h > 0 {
                        t.width = Some(w);
                        t.height = Some(h);
                    }
                }
                VideoCodecConfig::H265 {
                    vps,
                    sps,
                    pps,
                    width,
                    height,
                } => {
                    t.codec = Some(xiu_codec::h265::rfc6381_codec(sps));
                    t.init_data = Some(xiu_codec::h265::build_hvcc(vps, sps, pps));
                    let (w, h) = if *width > 0 && *height > 0 {
                        (*width, *height)
                    } else {
                        xiu_codec::h265::parse_hevc_sps_dimensions(sps)
                    };
                    if w > 0 && h > 0 {
                        t.width = Some(w);
                        t.height = Some(h);
                    }
                }
                VideoCodecConfig::Av1 {
                    seq_header_obu,
                    raw_av1c,
                    width,
                    height,
                } => {
                    let (av1c, seq_w, seq_h) = if !raw_av1c.is_empty() {
                        let (_, _, pw, ph) =
                            xiu_codec::av1::parse_av1c(raw_av1c).unwrap_or_default();
                        (raw_av1c.clone(), pw, ph)
                    } else if let Some((c, _, pw, ph)) =
                        xiu_codec::av1::build_av1c_from_seq_header(seq_header_obu)
                    {
                        (c, pw, ph)
                    } else {
                        (Bytes::new(), 0, 0)
                    };
                    t.codec = Some(xiu_codec::av1::rfc6381_codec(&av1c));
                    if !av1c.is_empty() {
                        t.init_data = Some(av1c);
                    }
                    let (w, h) = if *width > 0 && *height > 0 {
                        (*width, *height)
                    } else {
                        (seq_w, seq_h)
                    };
                    if w > 0 && h > 0 {
                        t.width = Some(w);
                        t.height = Some(h);
                    }
                }
            }
            tracks.push(t);
        }

        if let Some(audio) = catalog.audio.as_deref() {
            match audio {
                AudioCodecConfig::Aac {
                    asc,
                    sample_rate,
                    channels,
                } => {
                    let effective_asc = if !asc.is_empty() {
                        asc.clone()
                    } else {
                        xiu_codec::aac::aac_lc_asc_or_default(*sample_rate, *channels)
                    };
                    let (sr, ch) = if *sample_rate > 0 && *channels > 0 {
                        (*sample_rate, *channels)
                    } else {
                        xiu_codec::aac::parse_asc_with_fallback(&effective_asc, 2)
                            .unwrap_or((48_000, 2))
                    };
                    let mut t = MsfTrack::new_loc(DEFAULT_AUDIO_TRACK_NAME, "audio");
                    t.codec = Some(xiu_codec::aac::rfc6381_codec(&effective_asc));
                    t.init_data = Some(effective_asc);
                    t.samplerate = Some(sr);
                    t.channel_config = Some(ch.to_string());
                    tracks.push(t);
                }
                AudioCodecConfig::Opus {
                    sample_rate,
                    channels,
                } => {
                    let sr = if *sample_rate == 0 {
                        48_000
                    } else {
                        *sample_rate
                    };
                    let ch = (*channels).max(1);
                    let mut t = MsfTrack::new_loc(DEFAULT_AUDIO_TRACK_NAME, "audio");
                    t.codec = Some("opus".to_owned());
                    t.init_data = Some(xiu_codec::opus::build_opus_head(ch, sr));
                    t.samplerate = Some(sr);
                    t.channel_config = Some(ch.to_string());
                    tracks.push(t);
                }
                AudioCodecConfig::G711 { .. } => {}
            }
        }

        Self {
            generated_at: generated_at_ms,
            is_complete: false,
            tracks,
        }
    }

    /// Resolves the primary LOC video and audio tracks from this MSF catalog.
    pub fn resolve_tracks(&self) -> Result<ResolvedMsfTracks, MoqError> {
        let mut resolved = ResolvedMsfTracks::default();
        let mut unsupported_media_packaging: Option<String> = None;

        for track in &self.tracks {
            let role = track
                .role
                .as_deref()
                .or_else(|| infer_role_from_codec(track.codec.as_deref()?));
            let Some(role) = role else {
                continue;
            };
            if !matches!(role, "video" | "audio") {
                continue;
            }
            if track.packaging != PACKAGING_LOC {
                unsupported_media_packaging = Some(track.packaging.clone());
                continue;
            }

            match role {
                "video" if resolved.video.is_none() => {
                    resolved.video = Some(resolve_video_track(track)?);
                }
                "audio" if resolved.audio.is_none() => {
                    resolved.audio = Some(resolve_audio_track(track)?);
                }
                _ => {}
            }
        }

        if resolved.video.is_none() && resolved.audio.is_none() {
            if let Some(pkg) = unsupported_media_packaging {
                return Err(MoqError::Msf(format!(
                    "unsupported MSF packaging {pkg:?}, expected \"loc\""
                )));
            }
        }

        Ok(resolved)
    }

    /// Converts this MSF catalog directly into a `xiu_core::ring::TrackCatalog`.
    pub fn to_track_catalog(&self) -> Result<TrackCatalog, MoqError> {
        let resolved = self.resolve_tracks()?;
        Ok(TrackCatalog {
            version: 1,
            video: resolved.video.and_then(|v| v.config.map(Arc::new)),
            audio: resolved.audio.map(|a| Arc::new(a.config)),
            metadata: None,
        })
    }
}

fn infer_role_from_codec(codec: &str) -> Option<&'static str> {
    let lower = codec.to_ascii_lowercase();
    if lower.starts_with("avc1")
        || lower.starts_with("avc3")
        || lower.starts_with("hvc1")
        || lower.starts_with("hev1")
        || lower.starts_with("av01")
    {
        Some("video")
    } else if lower.starts_with("mp4a") || lower == "opus" || lower.starts_with("opus.") {
        Some("audio")
    } else {
        None
    }
}

fn resolve_video_track(track: &MsfTrack) -> Result<ResolvedVideoTrack, MoqError> {
    let codec_str = track
        .codec
        .as_deref()
        .ok_or_else(|| MoqError::Msf(format!("video track {:?} missing codec", track.name)))?;
    let lower = codec_str.to_ascii_lowercase();

    if lower.starts_with("avc1") || lower.starts_with("avc3") {
        if let Some(avcc) = &track.init_data {
            let (len_size, sps, pps, sps_w, sps_h) =
                xiu_codec::h264::parse_avcc(avcc).ok_or_else(|| {
                    MoqError::Msf(format!("malformed H.264 avcC on {:?}", track.name))
                })?;
            let width = track.width.filter(|&w| w > 0).unwrap_or(sps_w);
            let height = track.height.filter(|&h| h > 0).unwrap_or(sps_h);
            Ok(ResolvedVideoTrack {
                track_name: track.name.clone(),
                codec: VideoCodec::H264,
                config: Some(VideoCodecConfig::H264 {
                    sps,
                    pps,
                    width,
                    height,
                }),
                nalu_len_size: Some(len_size),
                coded_width: track.width,
                coded_height: track.height,
            })
        } else {
            Ok(ResolvedVideoTrack {
                track_name: track.name.clone(),
                codec: VideoCodec::H264,
                config: None,
                nalu_len_size: None,
                coded_width: track.width,
                coded_height: track.height,
            })
        }
    } else if lower.starts_with("hvc1") || lower.starts_with("hev1") {
        if let Some(hvcc) = &track.init_data {
            let (len_size, vps, sps, pps) = xiu_codec::h265::parse_hvcc(hvcc).ok_or_else(|| {
                MoqError::Msf(format!("malformed H.265 hvcC on {:?}", track.name))
            })?;
            let (sps_w, sps_h) = xiu_codec::h265::parse_hevc_sps_dimensions(&sps);
            let width = track.width.filter(|&w| w > 0).unwrap_or(sps_w);
            let height = track.height.filter(|&h| h > 0).unwrap_or(sps_h);
            Ok(ResolvedVideoTrack {
                track_name: track.name.clone(),
                codec: VideoCodec::H265,
                config: Some(VideoCodecConfig::H265 {
                    vps,
                    sps,
                    pps,
                    width,
                    height,
                }),
                nalu_len_size: Some(len_size),
                coded_width: track.width,
                coded_height: track.height,
            })
        } else {
            Ok(ResolvedVideoTrack {
                track_name: track.name.clone(),
                codec: VideoCodec::H265,
                config: None,
                nalu_len_size: None,
                coded_width: track.width,
                coded_height: track.height,
            })
        }
    } else if lower.starts_with("av01") {
        if let Some(av1c) = &track.init_data {
            let (seq_header_obu, raw_av1c, seq_w, seq_h) = xiu_codec::av1::parse_av1c(av1c)
                .ok_or_else(|| MoqError::Msf(format!("malformed AV1 av1C on {:?}", track.name)))?;
            let width = track.width.filter(|&w| w > 0).unwrap_or(seq_w);
            let height = track.height.filter(|&h| h > 0).unwrap_or(seq_h);
            Ok(ResolvedVideoTrack {
                track_name: track.name.clone(),
                codec: VideoCodec::Av1,
                config: Some(VideoCodecConfig::Av1 {
                    seq_header_obu,
                    raw_av1c,
                    width,
                    height,
                }),
                nalu_len_size: None,
                coded_width: track.width,
                coded_height: track.height,
            })
        } else {
            Ok(ResolvedVideoTrack {
                track_name: track.name.clone(),
                codec: VideoCodec::Av1,
                config: None,
                nalu_len_size: None,
                coded_width: track.width,
                coded_height: track.height,
            })
        }
    } else {
        Err(MoqError::Msf(format!(
            "unsupported video codec {codec_str:?} on track {:?}",
            track.name
        )))
    }
}

fn resolve_audio_track(track: &MsfTrack) -> Result<ResolvedAudioTrack, MoqError> {
    let codec_str = track
        .codec
        .as_deref()
        .ok_or_else(|| MoqError::Msf(format!("audio track {:?} missing codec", track.name)))?;
    let lower = codec_str.to_ascii_lowercase();
    let ch_opt = track
        .channel_config
        .as_deref()
        .and_then(|s| s.trim().parse::<u8>().ok())
        .filter(|&c| c > 0);

    if lower.starts_with("mp4a") {
        let (asc, sample_rate, channels) = if let Some(init) = &track.init_data {
            let (derived_sr, derived_ch) =
                xiu_codec::aac::parse_asc_with_fallback(init, ch_opt.unwrap_or(2)).ok_or_else(
                    || MoqError::Msf(format!("malformed AAC ASC on {:?}", track.name)),
                )?;
            let sr = track.samplerate.filter(|&r| r > 0).unwrap_or(derived_sr);
            let ch = ch_opt.unwrap_or(derived_ch);
            (init.clone(), sr, ch)
        } else {
            let sr = track.samplerate.filter(|&r| r > 0).ok_or_else(|| {
                MoqError::Msf(format!(
                    "AAC track {:?} missing both initData and samplerate",
                    track.name
                ))
            })?;
            let ch = ch_opt.unwrap_or(2);
            let asc = xiu_codec::aac::aac_lc_audio_specific_config(sr, ch).ok_or_else(|| {
                MoqError::Msf(format!(
                    "unsupported AAC samplerate={sr} channels={ch} on {:?}",
                    track.name
                ))
            })?;
            (asc, sr, ch)
        };
        Ok(ResolvedAudioTrack {
            track_name: track.name.clone(),
            codec: AudioCodec::Aac,
            config: AudioCodecConfig::Aac {
                asc,
                sample_rate,
                channels,
            },
        })
    } else if lower == "opus" || lower.starts_with("opus.") {
        let (sample_rate, channels) = if let Some(init) = &track.init_data {
            let (derived_sr, derived_ch) =
                xiu_codec::opus::parse_opus_head(init, ch_opt.unwrap_or(2)).ok_or_else(|| {
                    MoqError::Msf(format!("malformed OpusHead on {:?}", track.name))
                })?;
            (
                track.samplerate.filter(|&r| r > 0).unwrap_or(derived_sr),
                ch_opt.unwrap_or(derived_ch),
            )
        } else {
            (
                track.samplerate.filter(|&r| r > 0).unwrap_or(48_000),
                ch_opt.unwrap_or(2),
            )
        };
        Ok(ResolvedAudioTrack {
            track_name: track.name.clone(),
            codec: AudioCodec::Opus,
            config: AudioCodecConfig::Opus {
                sample_rate,
                channels,
            },
        })
    } else {
        Err(MoqError::Msf(format!(
            "unsupported audio codec {codec_str:?} on track {:?}",
            track.name
        )))
    }
}

fn decode_base64(b64: &str) -> Result<Bytes, String> {
    let trimmed = b64.trim();
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .map(Bytes::from)
        .map_err(|e| format!("invalid base64 initData: {e}"))
}

fn is_false(v: &bool) -> bool {
    !*v
}

struct WireVersion;

impl Serialize for WireVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(MSF_VERSION_DRAFT01)
    }
}

impl<'de> Deserialize<'de> for WireVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = WireVersion;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("number 1 (MSF draft-00) or a \"draft-XX\" string (MSF draft-01+)")
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<WireVersion, E> {
                if v == 1 {
                    Ok(WireVersion)
                } else {
                    Err(E::custom(format!("unsupported MSF numeric version: {v}")))
                }
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<WireVersion, E> {
                if v == 1 {
                    Ok(WireVersion)
                } else {
                    Err(E::custom(format!("unsupported MSF numeric version: {v}")))
                }
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<WireVersion, E> {
                if (v - 1.0).abs() < f64::EPSILON {
                    Ok(WireVersion)
                } else {
                    Err(E::custom(format!("unsupported MSF numeric version: {v}")))
                }
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<WireVersion, E> {
                if v.is_empty() {
                    return Err(E::custom("empty MSF version string"));
                }
                Ok(WireVersion)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireInitData {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    data: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTrack {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
    packaging: String,
    #[serde(default)]
    is_live: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lang: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    framerate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    samplerate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_config: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bitrate: Option<u64>,
    /// `draft-00` inline base64 initialization payload (accepted on parse, never emitted on `draft-01` serialize).
    #[serde(skip_serializing_if = "Option::is_none")]
    init_data: Option<String>,
    /// `draft-01` pointer into root `initDataList`.
    #[serde(skip_serializing_if = "Option::is_none")]
    init_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    render_group: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alt_group: Option<u32>,
    #[serde(
        rename = "maxGrpSapStartingType",
        skip_serializing_if = "Option::is_none"
    )]
    max_grp_sap_starting_type: Option<u8>,
    #[serde(
        rename = "maxObjSapStartingType",
        skip_serializing_if = "Option::is_none"
    )]
    max_obj_sap_starting_type: Option<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireCatalog {
    version: WireVersion,
    #[serde(skip_serializing_if = "Option::is_none")]
    generated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    is_complete: bool,
    #[serde(default)]
    tracks: Vec<WireTrack>,
    #[serde(skip_serializing_if = "Option::is_none")]
    init_data_list: Option<Vec<WireInitData>>,
}

impl Serialize for MsfCatalog {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut init_data_list: Vec<WireInitData> = Vec::new();
        let mut dedup: HashMap<&[u8], String> = HashMap::new();
        let mut wire_tracks = Vec::with_capacity(self.tracks.len());

        for t in &self.tracks {
            let init_ref = t.init_data.as_ref().map(|raw| {
                if let Some(existing) = dedup.get(raw.as_ref()) {
                    existing.clone()
                } else {
                    let id = format!("init{}", init_data_list.len());
                    let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
                    init_data_list.push(WireInitData {
                        id: id.clone(),
                        kind: "inline".to_owned(),
                        data: b64,
                    });
                    dedup.insert(raw.as_ref(), id.clone());
                    id
                }
            });

            wire_tracks.push(WireTrack {
                name: t.name.clone(),
                namespace: t.namespace.clone(),
                packaging: t.packaging.clone(),
                is_live: t.is_live,
                role: t.role.clone(),
                label: t.label.clone(),
                lang: t.lang.clone(),
                codec: t.codec.clone(),
                width: t.width,
                height: t.height,
                framerate: t.framerate,
                samplerate: t.samplerate,
                channel_config: t.channel_config.clone(),
                bitrate: t.bitrate,
                init_data: None,
                init_ref,
                render_group: t.render_group,
                alt_group: t.alt_group,
                max_grp_sap_starting_type: t.max_grp_sap_starting_type,
                max_obj_sap_starting_type: t.max_obj_sap_starting_type,
            });
        }

        WireCatalog {
            version: WireVersion,
            generated_at: self.generated_at,
            is_complete: self.is_complete,
            tracks: wire_tracks,
            init_data_list: (!init_data_list.is_empty()).then_some(init_data_list),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MsfCatalog {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = WireCatalog::deserialize(deserializer)?;
        let init_list = wire.init_data_list.unwrap_or_default();

        let mut by_id: HashMap<&str, (&WireInitData, Option<Bytes>)> =
            HashMap::with_capacity(init_list.len());
        for entry in &init_list {
            if by_id.insert(entry.id.as_str(), (entry, None)).is_some() {
                return Err(serde::de::Error::custom(format!(
                    "duplicate MSF initDataList id {:?}",
                    entry.id
                )));
            }
        }

        let mut budget = MAX_MSF_CATALOG_BYTES;
        for wt in &wire.tracks {
            let b64_len = wt
                .init_data
                .as_ref()
                .map(String::len)
                .or_else(|| {
                    wt.init_ref
                        .as_deref()
                        .and_then(|id| by_id.get(id).map(|(e, _)| e.data.len()))
                })
                .unwrap_or(0);
            budget = budget.checked_sub(b64_len).ok_or_else(|| {
                serde::de::Error::custom("MSF catalog resolved initData exceeds byte limit")
            })?;
        }

        let mut tracks = Vec::with_capacity(wire.tracks.len());
        for wt in wire.tracks {
            let resolved_init = if let Some(ref_id) = wt.init_ref.as_deref() {
                let slot = by_id.get_mut(ref_id).ok_or_else(|| {
                    serde::de::Error::custom(format!(
                        "MSF track {:?} references missing initRef {ref_id:?}",
                        wt.name
                    ))
                })?;
                if slot.0.kind != "inline" {
                    return Err(serde::de::Error::custom(format!(
                        "MSF track {:?} uses unsupported initData type {:?}",
                        wt.name, slot.0.kind
                    )));
                }
                if let Some(inline) = wt.init_data.as_deref() {
                    if inline != slot.0.data {
                        return Err(serde::de::Error::custom(format!(
                            "MSF track {:?} has conflicting initData and initRef {ref_id:?}",
                            wt.name
                        )));
                    }
                }
                if let Some(cached) = &slot.1 {
                    Some(cached.clone())
                } else {
                    let decoded = decode_base64(&slot.0.data).map_err(serde::de::Error::custom)?;
                    slot.1 = Some(decoded.clone());
                    Some(decoded)
                }
            } else if let Some(inline_b64) = wt.init_data.as_deref() {
                Some(decode_base64(inline_b64).map_err(serde::de::Error::custom)?)
            } else {
                None
            };

            tracks.push(MsfTrack {
                name: wt.name,
                namespace: wt.namespace,
                packaging: wt.packaging,
                is_live: wt.is_live,
                role: wt.role,
                label: wt.label,
                lang: wt.lang,
                codec: wt.codec,
                width: wt.width,
                height: wt.height,
                framerate: wt.framerate,
                samplerate: wt.samplerate,
                channel_config: wt.channel_config,
                bitrate: wt.bitrate,
                init_data: resolved_init,
                render_group: wt.render_group,
                alt_group: wt.alt_group,
                max_grp_sap_starting_type: wt.max_grp_sap_starting_type,
                max_obj_sap_starting_type: wt.max_obj_sap_starting_type,
            });
        }

        Ok(Self {
            generated_at: wire.generated_at,
            is_complete: wire.is_complete,
            tracks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_h264_config() -> VideoCodecConfig {
        let sps = Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD9, 0x44, 0x26, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04,
            0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x48, 0x96, 0x58,
        ]);
        let pps = Bytes::from_static(&[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0]);
        let (width, height) = xiu_codec::h264::parse_sps_dimensions(&sps);
        VideoCodecConfig::H264 {
            sps,
            pps,
            width,
            height,
        }
    }

    fn sample_h265_config() -> VideoCodecConfig {
        let vps = Bytes::from_static(&[0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF]);
        let sps = Bytes::from_static(&[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78, 0xA0, 0x03, 0xC0, 0x80, 0x10, 0xE5, 0x96, 0x56, 0x69, 0x24,
        ]);
        let pps = Bytes::from_static(&[0x44, 0x01, 0xC1, 0x73, 0xD1, 0x89]);
        VideoCodecConfig::H265 {
            vps,
            sps,
            pps,
            width: 1920,
            height: 1080,
        }
    }

    fn sample_av1_config() -> VideoCodecConfig {
        let payload: &[u8] = &[
            0x00, 0x00, 0x00, 0x42, 0xAB, 0xBF, 0xC3, 0x77, 0x06, 0x80, 0x40,
        ];
        let mut seq_obu = vec![
            (xiu_codec::av1::OBU_SEQUENCE_HEADER << 3) | 0x02,
            payload.len() as u8,
        ];
        seq_obu.extend_from_slice(payload);
        let (raw_av1c, seq_header_obu, width, height) =
            xiu_codec::av1::build_av1c_from_seq_header(&seq_obu).unwrap();
        VideoCodecConfig::Av1 {
            seq_header_obu,
            raw_av1c,
            width,
            height,
        }
    }

    #[test]
    fn msf_draft01_all_five_codecs_track_catalog_roundtrip() {
        let aac_asc = xiu_codec::aac::aac_lc_audio_specific_config(48_000, 2).unwrap();
        let video_cases = [
            sample_h264_config(),
            sample_h265_config(),
            sample_av1_config(),
        ];
        let audio_cases = [
            AudioCodecConfig::Aac {
                asc: aac_asc,
                sample_rate: 48_000,
                channels: 2,
            },
            AudioCodecConfig::Opus {
                sample_rate: 48_000,
                channels: 2,
            },
        ];

        for vcfg in &video_cases {
            for acfg in &audio_cases {
                let src = TrackCatalog {
                    version: 1,
                    video: Some(Arc::new(vcfg.clone())),
                    audio: Some(Arc::new(acfg.clone())),
                    metadata: None,
                };
                let msf = MsfCatalog::from_track_catalog(&src, Some(1_765_168_800_000));
                let json_bytes = msf.to_json_bytes().unwrap();

                // Verify wire output uses draft-01 initDataList + initRef
                let json_val: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
                assert_eq!(json_val["version"], "draft-01");
                assert_eq!(json_val["initDataList"].as_array().unwrap().len(), 2);
                assert_eq!(json_val["tracks"][0]["initRef"], "init0");
                assert!(json_val["tracks"][0].get("initData").is_none());
                assert_eq!(json_val["tracks"][1]["initRef"], "init1");

                let decoded = MsfCatalog::from_json_bytes(&json_bytes).unwrap();
                assert_eq!(decoded, msf);

                let restored = decoded.to_track_catalog().unwrap();
                assert_eq!(restored.video.as_deref(), Some(vcfg));
                assert_eq!(restored.audio.as_deref(), Some(acfg));
            }
        }
    }

    #[test]
    fn msf_draft00_numeric_version_and_inline_initdata_compat() {
        let h265 = sample_h265_config();
        let VideoCodecConfig::H265 { vps, sps, pps, .. } = &h265 else {
            unreachable!()
        };
        let hvcc_b64 = base64::engine::general_purpose::STANDARD
            .encode(xiu_codec::h265::build_hvcc(vps, sps, pps));
        let asc_b64 = base64::engine::general_purpose::STANDARD
            .encode(xiu_codec::aac::aac_lc_audio_specific_config(44_100, 1).unwrap());

        // draft-00 wire format: numeric `version: 1`, inline `initData`, `hev1.*` codec alias,
        // and omitted `samplerate`/`channelConfig` on AAC (derived from ASC!).
        let draft00 = serde_json::json!({
            "version": 1,
            "generatedAt": 1700000000000u64,
            "tracks": [
                {
                    "name": "v0",
                    "packaging": "loc",
                    "isLive": true,
                    "role": "video",
                    "codec": "hev1.1.6.L120.90",
                    "initData": hvcc_b64
                },
                {
                    "name": "a0",
                    "packaging": "loc",
                    "isLive": true,
                    "role": "audio",
                    "codec": "mp4a.40.2",
                    "initData": asc_b64
                },
                {
                    "name": "timeline",
                    "packaging": "mediatimeline"
                }
            ]
        });

        let parsed = MsfCatalog::from_json_bytes(draft00.to_string().as_bytes()).unwrap();
        let resolved = parsed.resolve_tracks().unwrap();
        let v = resolved.video.unwrap();
        assert_eq!(v.track_name, "v0");
        assert_eq!(v.nalu_len_size, Some(4));
        assert_eq!(v.config, Some(h265));

        let a = resolved.audio.unwrap();
        assert_eq!(a.track_name, "a0");
        assert_eq!(
            a.config,
            AudioCodecConfig::Aac {
                asc: xiu_codec::aac::aac_lc_audio_specific_config(44_100, 1).unwrap(),
                sample_rate: 44_100,
                channels: 1,
            }
        );

        // Also verify Opus without initData and avc3 without initData (Annex-B in-band mode)
        let inband = serde_json::json!({
            "version": "draft-01",
            "tracks": [
                {
                    "name": "video",
                    "packaging": "loc",
                    "role": "video",
                    "codec": "avc3.42e01f",
                    "width": 1280,
                    "height": 720
                },
                {
                    "name": "audio",
                    "packaging": "loc",
                    "role": "audio",
                    "codec": "opus"
                }
            ]
        });
        let parsed_inband = MsfCatalog::from_json_bytes(inband.to_string().as_bytes()).unwrap();
        let res_inband = parsed_inband.resolve_tracks().unwrap();
        let vin = res_inband.video.unwrap();
        assert_eq!(vin.codec, VideoCodec::H264);
        assert!(vin.config.is_none());
        assert!(vin.nalu_len_size.is_none());
        assert_eq!(
            res_inband.audio.unwrap().config,
            AudioCodecConfig::Opus {
                sample_rate: 48_000,
                channels: 2,
            }
        );
    }

    #[test]
    fn msf_rejects_invalid_version_missing_initref_and_duplicate_ids() {
        let bad_ver = br#"{"version": 2, "tracks": []}"#;
        assert!(MsfCatalog::from_json_bytes(bad_ver).is_err());

        let missing_ref = br#"{"version":"draft-01","tracks":[{"name":"v","packaging":"loc","initRef":"missing"}]}"#;
        assert!(MsfCatalog::from_json_bytes(missing_ref).is_err());

        let dup_id = br#"{"version":"draft-01","tracks":[],"initDataList":[{"id":"i0","type":"inline","data":"AQ=="},{"id":"i0","type":"inline","data":"Ag=="}]}"#;
        assert!(MsfCatalog::from_json_bytes(dup_id).is_err());
    }
}
