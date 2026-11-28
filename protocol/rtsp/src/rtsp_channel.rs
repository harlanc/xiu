use crate::rtp::errors::UnPackerError;
use crate::rtp::rtcp::rtcp_context::RtcpContext;
use crate::rtp::rtcp::rtcp_header::RtcpHeader;
use crate::rtp::rtcp::rtcp_sr::RtcpSenderReport;
use crate::rtp::rtcp::{RTCP_RR, RTCP_SR};
use crate::rtp::rtp_aac::{RtpAacPacker, RtpAacUnPacker, RtpRawAudioPacker, RtpRawAudioUnPacker};
use crate::rtp::rtp_h264::{RtpH264Packer, RtpH264UnPacker};
use crate::rtp::rtp_h265::{RtpH265Packer, RtpH265UnPacker};
use crate::rtp::utils::{Marshal, Unmarshal, UnpackedItem};
use crate::rtp::{RtpPacket, RtpPiece};
use crate::rtsp_codec::{RtspCodecId, RtspCodecInfo};
use bytes::{Bytes, BytesMut};
use bytesio::bytes_reader::BytesReader;
use rand::RngExt;
use smallvec::SmallVec;
use xiu_core::media::{AudioCodec, VideoCodecConfig};

pub const DEFAULT_RTP_MTU: usize = 1400;

pub enum RtpPacker {
    H264(RtpH264Packer),
    H265(RtpH265Packer),
    Aac(RtpAacPacker),
    RawAudio(RtpRawAudioPacker),
}

pub enum RtpUnpacker {
    H264(RtpH264UnPacker),
    H265(RtpH265UnPacker),
    Aac(RtpAacUnPacker),
    RawAudio(RtpRawAudioUnPacker),
}

pub struct RtpChannel {
    pub codec_info: RtspCodecInfo,
    pub ssrc: u32,
    pub packer: RtpPacker,
    pub unpacker: RtpUnpacker,
}

impl RtpChannel {
    pub fn new(codec_info: RtspCodecInfo) -> Self {
        let mut rng = rand::rng();
        let ssrc: u32 = rng.random();
        let init_seq: u16 = rng.random();
        let pt = codec_info.payload_type;
        let clock = codec_info.sample_rate;

        let (packer, unpacker) = match codec_info.codec_id {
            RtspCodecId::H264 => (
                RtpPacker::H264(RtpH264Packer::new(pt, ssrc, init_seq, DEFAULT_RTP_MTU)),
                RtpUnpacker::H264(RtpH264UnPacker::new(clock)),
            ),
            RtspCodecId::H265 => (
                RtpPacker::H265(RtpH265Packer::new(pt, ssrc, init_seq, DEFAULT_RTP_MTU)),
                RtpUnpacker::H265(RtpH265UnPacker::new(clock)),
            ),
            RtspCodecId::AAC => (
                RtpPacker::Aac(RtpAacPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::Aac(RtpAacUnPacker::new(clock)),
            ),
            RtspCodecId::G711A => (
                RtpPacker::RawAudio(RtpRawAudioPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::RawAudio(RtpRawAudioUnPacker::new(
                    AudioCodec::Pcma,
                    if clock > 0 { clock } else { 8_000 },
                )),
            ),
            RtspCodecId::G711U => (
                RtpPacker::RawAudio(RtpRawAudioPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::RawAudio(RtpRawAudioUnPacker::new(
                    AudioCodec::Pcmu,
                    if clock > 0 { clock } else { 8_000 },
                )),
            ),
            RtspCodecId::OPUS => (
                RtpPacker::RawAudio(RtpRawAudioPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::RawAudio(RtpRawAudioUnPacker::new(
                    AudioCodec::Opus,
                    if clock > 0 { clock } else { 48_000 },
                )),
            ),
        };

        Self {
            codec_info,
            ssrc,
            packer,
            unpacker,
        }
    }

    pub fn seed_video_config(&mut self, cfg: &VideoCodecConfig) {
        match (&mut self.unpacker, cfg) {
            (RtpUnpacker::H264(u), VideoCodecConfig::H264 { sps, pps, .. }) => {
                u.seed_sps_pps(sps.clone(), pps.clone());
            }
            (RtpUnpacker::H265(u), VideoCodecConfig::H265 { vps, sps, pps, .. }) => {
                u.seed_vps_sps_pps(vps.clone(), sps.clone(), pps.clone());
            }
            _ => {}
        }
    }

    pub fn unpack_packet(
        &mut self,
        pkt: &RtpPacket,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), UnPackerError> {
        match &mut self.unpacker {
            RtpUnpacker::H264(u) => u.unpack(pkt, out),
            RtpUnpacker::H265(u) => u.unpack(pkt, out),
            RtpUnpacker::Aac(u) => u.unpack(pkt, out),
            RtpUnpacker::RawAudio(u) => {
                u.unpack(pkt, out);
                Ok(())
            }
        }
    }

    pub fn flush_unpacker(&mut self, out: &mut SmallVec<[UnpackedItem; 4]>) {
        match &mut self.unpacker {
            RtpUnpacker::H264(u) => u.flush_au(out),
            RtpUnpacker::H265(u) => u.flush_au(out),
            _ => {}
        }
    }

    pub fn pack_video(
        &mut self,
        units: &[Bytes],
        is_keyframe: bool,
        video_cfg: Option<&VideoCodecConfig>,
        rtp_ts: u32,
        out: &mut SmallVec<[RtpPiece; 16]>,
    ) {
        match &mut self.packer {
            RtpPacker::H264(p) => {
                if is_keyframe {
                    if let Some(VideoCodecConfig::H264 { sps, pps, .. }) = video_cfg {
                        let has_sps = units.iter().any(|u| !u.is_empty() && (u[0] & 0x1F) == 7);
                        if !has_sps && !sps.is_empty() && !pps.is_empty() {
                            let mut with_hdrs: SmallVec<[Bytes; 10]> =
                                SmallVec::with_capacity(2 + units.len());
                            with_hdrs.push(sps.clone());
                            with_hdrs.push(pps.clone());
                            with_hdrs.extend(units.iter().cloned());
                            p.pack_units(&with_hdrs, rtp_ts, out);
                            return;
                        }
                    }
                }
                p.pack_units(units, rtp_ts, out);
            }
            RtpPacker::H265(p) => {
                if is_keyframe {
                    if let Some(VideoCodecConfig::H265 { vps, sps, pps, .. }) = video_cfg {
                        let has_vps = units
                            .iter()
                            .any(|u| !u.is_empty() && ((u[0] >> 1) & 0x3F) == 32);
                        if !has_vps && !vps.is_empty() && !sps.is_empty() && !pps.is_empty() {
                            let mut with_hdrs: SmallVec<[Bytes; 12]> =
                                SmallVec::with_capacity(3 + units.len());
                            with_hdrs.push(vps.clone());
                            with_hdrs.push(sps.clone());
                            with_hdrs.push(pps.clone());
                            with_hdrs.extend(units.iter().cloned());
                            p.pack_units(&with_hdrs, rtp_ts, out);
                            return;
                        }
                    }
                }
                p.pack_units(units, rtp_ts, out);
            }
            _ => {}
        }
    }

    pub fn pack_audio(&mut self, data: &Bytes, rtp_ts: u32, out: &mut SmallVec<[RtpPiece; 16]>) {
        match &mut self.packer {
            RtpPacker::Aac(p) => p.pack_frame(data, rtp_ts, out),
            RtpPacker::RawAudio(p) => p.pack_frame(data, rtp_ts, out),
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct RtcpChannel {
    recv_ctx: RtcpContext,
    pub send_ctx: RtcpContext,
    pub channel_identifier: u8,
}

impl RtcpChannel {
    pub fn new(ssrc: u32, sample_rate: u32) -> Self {
        Self {
            recv_ctx: RtcpContext::new(ssrc, 0, sample_rate.max(1)),
            send_ctx: RtcpContext::new(ssrc, 0, sample_rate.max(1)),
            channel_identifier: 1,
        }
    }

    pub fn set_channel_identifier(&mut self, channel_identifier: u8) {
        self.channel_identifier = channel_identifier;
    }

    pub fn on_rtp(&mut self, packet: RtpPacket) {
        self.recv_ctx.received_rtp(packet);
    }

    /// Processes an incoming RTCP packet and optionally returns a serialized RTCP Receiver Report (`RR`) reply.
    pub fn on_rtcp_bytes(&mut self, raw: Bytes) -> Option<Bytes> {
        let mut peek = BytesReader::new(BytesMut::from(raw.as_ref()));
        let rtcp_header = RtcpHeader::unmarshal(&mut peek).ok()?;
        match rtcp_header.payload_type {
            RTCP_SR => {
                let mut reader = BytesReader::new(BytesMut::from(raw.as_ref()));
                let sr = RtcpSenderReport::unmarshal(&mut reader).ok()?;
                self.recv_ctx.received_sr(&sr);
                let rr = self.recv_ctx.generate_rr();
                rr.marshal().ok().map(BytesMut::freeze)
            }
            RTCP_RR => None,
            _ => None,
        }
    }
}
