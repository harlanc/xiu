use crate::rtsp_codec::{RtspCodecId, RtspCodecInfo};
use bytes::Bytes;
use rand::RngExt;
use smallvec::SmallVec;
use xiu_core::media::{AudioCodec, VideoCodecConfig};
use xrtp::{
    AacRtpDepacketizer, AacRtpPacker, Av1RtpDepacketizer, Av1RtpPacker, H264RtpDepacketizer,
    H264RtpPacker, H265RtpDepacketizer, H265RtpPacker, RawAudioRtpDepacketizer, RawAudioRtpPacker,
    RtcpStatsTracker, RtpError, RtpPacket, RtpPiece, UnpackedItem, RTSP_RTP_MAX_PAYLOAD,
};

pub enum RtpPacker {
    H264(H264RtpPacker),
    H265(H265RtpPacker),
    Av1(Av1RtpPacker),
    Aac(AacRtpPacker),
    RawAudio(RawAudioRtpPacker),
}

pub enum RtpUnpacker {
    H264(H264RtpDepacketizer),
    H265(H265RtpDepacketizer),
    Av1(Av1RtpDepacketizer),
    Aac(AacRtpDepacketizer),
    RawAudio(RawAudioRtpDepacketizer),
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
                RtpPacker::H264(H264RtpPacker::new(pt, ssrc, init_seq, RTSP_RTP_MAX_PAYLOAD)),
                RtpUnpacker::H264(H264RtpDepacketizer::new(clock)),
            ),
            RtspCodecId::H265 => (
                RtpPacker::H265(H265RtpPacker::new(pt, ssrc, init_seq, RTSP_RTP_MAX_PAYLOAD)),
                RtpUnpacker::H265(H265RtpDepacketizer::new(clock)),
            ),
            RtspCodecId::AV1 => (
                RtpPacker::Av1(Av1RtpPacker::new(pt, ssrc, init_seq, RTSP_RTP_MAX_PAYLOAD)),
                RtpUnpacker::Av1(Av1RtpDepacketizer::new(clock)),
            ),
            RtspCodecId::AAC => (
                RtpPacker::Aac(AacRtpPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::Aac(AacRtpDepacketizer::new(clock)),
            ),
            RtspCodecId::G711A => (
                RtpPacker::RawAudio(RawAudioRtpPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::RawAudio(RawAudioRtpDepacketizer::new(
                    AudioCodec::Pcma,
                    if clock > 0 { clock } else { 8_000 },
                )),
            ),
            RtspCodecId::G711U => (
                RtpPacker::RawAudio(RawAudioRtpPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::RawAudio(RawAudioRtpDepacketizer::new(
                    AudioCodec::Pcmu,
                    if clock > 0 { clock } else { 8_000 },
                )),
            ),
            RtspCodecId::OPUS => (
                RtpPacker::RawAudio(RawAudioRtpPacker::new(pt, ssrc, init_seq)),
                RtpUnpacker::RawAudio(RawAudioRtpDepacketizer::new(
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
                let _ = u.seed_sps_pps(sps.clone(), pps.clone());
            }
            (RtpUnpacker::H265(u), VideoCodecConfig::H265 { vps, sps, pps, .. }) => {
                let _ = u.seed_vps_sps_pps(vps.clone(), sps.clone(), pps.clone());
            }
            (RtpUnpacker::Av1(u), VideoCodecConfig::Av1 { seq_header_obu, .. }) => {
                let _ = u.seed_seq_header(seq_header_obu.clone());
            }
            _ => {}
        }
    }

    pub fn unpack_packet(
        &mut self,
        pkt: &RtpPacket,
        out: &mut SmallVec<[UnpackedItem; 4]>,
    ) -> Result<(), RtpError> {
        match &mut self.unpacker {
            RtpUnpacker::H264(u) => u.unpack(pkt, out),
            RtpUnpacker::H265(u) => u.unpack(pkt, out),
            RtpUnpacker::Av1(u) => u.unpack(pkt, out),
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
            RtpUnpacker::Av1(u) => u.flush_tu(out),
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
            RtpPacker::H264(p) => p.pack(units, is_keyframe, video_cfg, rtp_ts, out),
            RtpPacker::H265(p) => p.pack(units, is_keyframe, video_cfg, rtp_ts, out),
            RtpPacker::Av1(p) => p.pack(units, is_keyframe, video_cfg, rtp_ts, out),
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
    tracker: RtcpStatsTracker,
    pub channel_identifier: u8,
}

impl RtcpChannel {
    pub fn new(ssrc: u32, sample_rate: u32) -> Self {
        Self {
            tracker: RtcpStatsTracker::new(ssrc, sample_rate.max(1)),
            channel_identifier: 1,
        }
    }

    pub fn set_channel_identifier(&mut self, channel_identifier: u8) {
        self.channel_identifier = channel_identifier;
    }

    pub fn on_rtp(&mut self, packet: &RtpPacket) {
        self.tracker.on_rtp(packet);
    }

    /// Processes an incoming RTCP packet and optionally returns a serialized RTCP Receiver Report (`RR`) reply.
    pub fn on_rtcp_bytes(&mut self, raw: Bytes) -> Option<Bytes> {
        self.tracker.handle_incoming_rtcp(raw)
    }
}
