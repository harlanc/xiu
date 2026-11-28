use super::rtsp_channel::{RtcpChannel, RtpChannel};
use super::rtsp_codec::{RtspCodecInfo, RTSP_CODEC_NAME_2_ID};
use super::rtsp_transport::RtspTransport;
use crate::sdp::SdpMediaInfo;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::UdpSocket;

#[derive(Debug, Copy, Clone, Default, Hash, Eq, PartialEq)]
pub enum TrackType {
    #[default]
    Audio,
    Video,
    Application,
}

pub struct RtspTrack {
    pub track_type: TrackType,
    pub transport: RtspTransport,
    pub uri: String,
    pub media_control: String,
    pub is_setup: bool,
    pub rtp_channel: RtpChannel,
    pub rtcp_channel: RtcpChannel,
    pub udp_rtp_sock: Option<Arc<UdpSocket>>,
    pub udp_rtcp_sock: Option<Arc<UdpSocket>>,
    pub udp_peer_rtp: Option<SocketAddr>,
    pub udp_peer_rtcp: Option<SocketAddr>,
    pub udp_scratch: Vec<u8>,
}

impl RtspTrack {
    pub fn new(track_type: TrackType, codec_info: RtspCodecInfo, media_control: String) -> Self {
        let sample_rate = codec_info.sample_rate;
        let rtp_channel = RtpChannel::new(codec_info);
        let rtcp_channel = RtcpChannel::new(rtp_channel.ssrc, sample_rate);
        Self {
            track_type,
            transport: RtspTransport::default(),
            uri: String::new(),
            media_control,
            is_setup: false,
            rtp_channel,
            rtcp_channel,
            udp_rtp_sock: None,
            udp_rtcp_sock: None,
            udp_peer_rtp: None,
            udp_peer_rtcp: None,
            udp_scratch: Vec::with_capacity(1500),
        }
    }

    pub fn from_sdp_media(media: &SdpMediaInfo) -> Option<(TrackType, Self)> {
        let media_control = media.attributes.get("control").cloned().unwrap_or_default();
        let enc_lower = media.rtpmap.encoding_name.to_ascii_lowercase();
        let codec_id = *RTSP_CODEC_NAME_2_ID.get(enc_lower.as_str())?;
        match media.media_type.as_str() {
            "audio" => {
                let channel_count = media.rtpmap.encoding_param.parse::<u8>().unwrap_or(2);
                let sample_rate = if media.rtpmap.clock_rate > 0 {
                    media.rtpmap.clock_rate
                } else {
                    48_000
                };
                let codec_info = RtspCodecInfo {
                    codec_id,
                    payload_type: media.rtpmap.payload_type as u8,
                    sample_rate,
                    channel_count,
                };
                Some((
                    TrackType::Audio,
                    Self::new(TrackType::Audio, codec_info, media_control),
                ))
            }
            "video" => {
                let sample_rate = if media.rtpmap.clock_rate > 0 {
                    media.rtpmap.clock_rate
                } else {
                    90_000
                };
                let codec_info = RtspCodecInfo {
                    codec_id,
                    payload_type: media.rtpmap.payload_type as u8,
                    sample_rate,
                    channel_count: 0,
                };
                Some((
                    TrackType::Video,
                    Self::new(TrackType::Video, codec_info, media_control),
                ))
            }
            _ => None,
        }
    }

    pub fn set_transport(&mut self, transport: RtspTransport) {
        if let Some(interleaveds) = transport.interleaved {
            self.rtcp_channel.set_channel_identifier(interleaveds[1]);
        }
        self.transport = transport;
        self.is_setup = true;
    }

    pub fn matches_setup_uri(&self, request_uri: &str, single_track: bool) -> bool {
        let ctrl = self.media_control.trim();
        if ctrl.is_empty() || ctrl == "*" {
            return single_track;
        }
        request_uri.ends_with(ctrl) || request_uri.contains(ctrl)
    }
}

/// Binds an RFC 3550 compliant `(even_rtp_port, odd_rtcp_port)` UDP socket pair.
pub async fn bind_udp_pair(
    is_ipv6: bool,
) -> std::io::Result<(Arc<UdpSocket>, Arc<UdpSocket>, u16, u16)> {
    let bind_ip = if is_ipv6 {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };

    for _ in 0..32 {
        let s1 = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
        let p1 = s1.local_addr()?.port();
        if p1 % 2 == 0 {
            if let Some(rtcp_port) = p1.checked_add(1) {
                if let Ok(s2) = UdpSocket::bind(SocketAddr::new(bind_ip, rtcp_port)).await {
                    return Ok((Arc::new(s1), Arc::new(s2), p1, rtcp_port));
                }
            }
        } else if p1 > 1024 {
            let rtp_port = p1 - 1;
            if let Ok(s0) = UdpSocket::bind(SocketAddr::new(bind_ip, rtp_port)).await {
                return Ok((Arc::new(s0), Arc::new(s1), rtp_port, p1));
            }
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        "failed to allocate even/odd UDP port pair for RTP/RTCP",
    ))
}
