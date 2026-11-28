//! On-demand bidirectional `Opus <-> AAC-LC` audio transcoders (`audio-transcode` default feature).
//! Compiles cleanly in pure-Rust mode (`--no-default-features`) by returning `None` from bridge factories.

use bytes::Bytes;
use smallvec::SmallVec;

pub type TranscodedAudioBatch = SmallVec<[(i64, Bytes); 4]>;

#[cfg(feature = "audio-transcode")]
mod imp {
    use super::*;
    use crate::aac::aac_lc_asc_or_default;
    use audiopus::coder::{Decoder as OpusDecoder, Encoder as OpusEncoder};
    use audiopus::packet::Packet as OpusPacket;
    use audiopus::{Application, Bitrate, Channels, MutSignals, SampleRate};
    use fdk_aac::dec::{Decoder as AacDecoder, Transport as AacDecTransport};
    use fdk_aac::enc::{
        AudioObjectType, BitRate as AacBitRate, ChannelMode, Encoder as AacEncoder, EncoderParams,
        Transport as AacEncTransport,
    };
    use std::fmt;

    const TARGET_SAMPLE_RATE: u32 = 48_000;
    const AAC_FRAME_SAMPLES: usize = 1024;
    const OPUS_FRAME_SAMPLES: usize = 960; // 20 ms @ 48 kHz
    const MAX_OPUS_DECODE_SAMPLES_PER_CH: usize = 5760; // 120 ms @ 48 kHz
    const DISCONTINUITY_THRESHOLD_US: i64 = 250_000;

    #[derive(Debug)]
    pub enum TranscodeError {
        Opus(audiopus::Error),
        AacEncode(fdk_aac::enc::EncoderError),
        AacDecode(fdk_aac::dec::DecoderError),
    }

    impl fmt::Display for TranscodeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Opus(e) => write!(f, "opus error: {e}"),
                Self::AacEncode(e) => write!(f, "fdk-aac encode error: {e}"),
                Self::AacDecode(e) => write!(f, "fdk-aac decode error: {}", e.message()),
            }
        }
    }

    impl std::error::Error for TranscodeError {}

    impl From<audiopus::Error> for TranscodeError {
        fn from(e: audiopus::Error) -> Self {
            Self::Opus(e)
        }
    }

    impl From<fdk_aac::enc::EncoderError> for TranscodeError {
        fn from(e: fdk_aac::enc::EncoderError) -> Self {
            Self::AacEncode(e)
        }
    }

    impl From<fdk_aac::dec::DecoderError> for TranscodeError {
        fn from(e: fdk_aac::dec::DecoderError) -> Self {
            Self::AacDecode(e)
        }
    }

    #[inline]
    fn samples_to_us(samples: u64, sample_rate: u32) -> i64 {
        let rate = i128::from(sample_rate.max(1));
        ((i128::from(samples) * 1_000_000 + rate / 2) / rate) as i64
    }

    /// Stateful `Opus (48 kHz) -> Raw AAC-LC (48 kHz)` transcoder with drift-free sample timeline tracking.
    pub struct Opus2AacTranscoder {
        channels: usize,
        asc: Bytes,
        decoder: OpusDecoder,
        encoder: AacEncoder,
        dec_scratch: Vec<i16>,
        pcm_fifo: Vec<i16>,
        enc_buf: Vec<u8>,
        base_pts_us: Option<i64>,
        emitted_samples: u64,
    }

    impl Opus2AacTranscoder {
        pub fn new(_opus_sample_rate: u32, channels: u8) -> Result<Self, TranscodeError> {
            let ch_count = if channels == 1 { 1usize } else { 2usize };
            let opus_ch = if ch_count == 1 {
                Channels::Mono
            } else {
                Channels::Stereo
            };
            let aac_ch = if ch_count == 1 {
                ChannelMode::Mono
            } else {
                ChannelMode::Stereo
            };
            let bit_rate = if ch_count == 1 {
                AacBitRate::Cbr(64_000)
            } else {
                AacBitRate::Cbr(128_000)
            };

            let decoder = OpusDecoder::new(SampleRate::Hz48000, opus_ch)?;
            let encoder = AacEncoder::new(EncoderParams {
                bit_rate,
                sample_rate: TARGET_SAMPLE_RATE,
                transport: AacEncTransport::Raw,
                channels: aac_ch,
                audio_object_type: AudioObjectType::Mpeg4LowComplexity,
            })?;
            let asc = aac_lc_asc_or_default(TARGET_SAMPLE_RATE, ch_count as u8);

            Ok(Self {
                channels: ch_count,
                asc,
                decoder,
                encoder,
                dec_scratch: vec![0i16; MAX_OPUS_DECODE_SAMPLES_PER_CH * ch_count],
                pcm_fifo: Vec::with_capacity(AAC_FRAME_SAMPLES * ch_count * 4),
                enc_buf: vec![0u8; 2048],
                base_pts_us: None,
                emitted_samples: 0,
            })
        }

        #[inline]
        pub fn asc(&self) -> Bytes {
            self.asc.clone()
        }

        #[inline]
        pub fn sample_rate(&self) -> u32 {
            TARGET_SAMPLE_RATE
        }

        #[inline]
        pub fn channels(&self) -> u8 {
            self.channels as u8
        }

        pub fn transcode(
            &mut self,
            pts_us: i64,
            opus_packet: &[u8],
            out: &mut TranscodedAudioBatch,
        ) -> Result<(), TranscodeError> {
            if opus_packet.is_empty() {
                return Ok(());
            }

            let expected_us = self
                .base_pts_us
                .map(|b| b + samples_to_us(self.emitted_samples, TARGET_SAMPLE_RATE));
            if expected_us.is_none_or(|exp| (pts_us - exp).abs() > DISCONTINUITY_THRESHOLD_US) {
                self.base_pts_us = Some(pts_us);
                self.emitted_samples = 0;
            }

            let pkt = OpusPacket::try_from(opus_packet)?;
            let signals = MutSignals::try_from(self.dec_scratch.as_mut_slice())?;
            let samples_per_ch = self.decoder.decode(Some(pkt), signals, false)?;
            self.pcm_fifo
                .extend_from_slice(&self.dec_scratch[..samples_per_ch * self.channels]);

            let frame_i16s = AAC_FRAME_SAMPLES * self.channels;
            while self.pcm_fifo.len() >= frame_i16s {
                let info = self
                    .encoder
                    .encode(&self.pcm_fifo[..frame_i16s], &mut self.enc_buf)?;
                self.pcm_fifo.drain(..frame_i16s);
                if info.output_size > 0 {
                    let base = self.base_pts_us.unwrap_or(pts_us);
                    let out_pts = base + samples_to_us(self.emitted_samples, TARGET_SAMPLE_RATE);
                    self.emitted_samples += AAC_FRAME_SAMPLES as u64;
                    out.push((
                        out_pts,
                        Bytes::copy_from_slice(&self.enc_buf[..info.output_size]),
                    ));
                }
            }
            Ok(())
        }
    }

    /// Stateful `Raw AAC -> Opus (48 kHz Stereo)` transcoder with arbitrary sample-rate linear resampling.
    pub struct Aac2OpusTranscoder {
        decoder: AacDecoder,
        encoder: OpusEncoder,
        dec_scratch: Vec<i16>,
        pcm_fifo: Vec<i16>,
        enc_buf: Vec<u8>,
        resample_pos: f64,
        prev_lr: Option<[i16; 2]>,
        base_pts_us: Option<i64>,
        emitted_samples: u64,
    }

    impl Aac2OpusTranscoder {
        pub fn new(asc: &[u8], sample_rate: u32, channels: u8) -> Result<Self, TranscodeError> {
            let mut decoder = AacDecoder::new(AacDecTransport::Raw);
            let fallback_asc;
            let cfg_bytes = if asc.len() >= 2 {
                asc
            } else {
                fallback_asc = aac_lc_asc_or_default(sample_rate.max(8_000), channels.max(1));
                &fallback_asc
            };
            decoder.config_raw(cfg_bytes)?;

            let mut encoder =
                OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)?;
            let _ = encoder.set_bitrate(Bitrate::BitsPerSecond(96_000));

            Ok(Self {
                decoder,
                encoder,
                dec_scratch: vec![0i16; 2048 * 8],
                pcm_fifo: Vec::with_capacity(OPUS_FRAME_SAMPLES * 2 * 6),
                enc_buf: vec![0u8; 1500],
                resample_pos: 0.0,
                prev_lr: None,
                base_pts_us: None,
                emitted_samples: 0,
            })
        }

        #[inline]
        pub fn sample_rate(&self) -> u32 {
            TARGET_SAMPLE_RATE
        }

        #[inline]
        pub fn channels(&self) -> u8 {
            2
        }

        pub fn transcode(
            &mut self,
            pts_us: i64,
            raw_aac: &[u8],
            out: &mut TranscodedAudioBatch,
        ) -> Result<(), TranscodeError> {
            if raw_aac.is_empty() {
                return Ok(());
            }

            let expected_us = self
                .base_pts_us
                .map(|b| b + samples_to_us(self.emitted_samples, TARGET_SAMPLE_RATE));
            if expected_us.is_none_or(|exp| (pts_us - exp).abs() > DISCONTINUITY_THRESHOLD_US) {
                self.base_pts_us = Some(pts_us);
                self.emitted_samples = 0;
            }

            let mut offset = 0usize;
            while offset < raw_aac.len() {
                let filled = self.decoder.fill(&raw_aac[offset..])?;
                if filled == 0 {
                    break;
                }
                offset += filled;

                while self.decoder.decode_frame(&mut self.dec_scratch).is_ok() {
                    let total_i16 = self.decoder.decoded_frame_size();
                    let info = self.decoder.stream_info();
                    let in_rate = (info.sampleRate as u32).max(8_000);
                    let in_ch = (info.numChannels as usize).clamp(1, 8);
                    if total_i16 >= in_ch {
                        self.push_decoded_pcm(in_rate, in_ch, total_i16);
                    }
                }
            }

            let frame_i16s = OPUS_FRAME_SAMPLES * 2;
            while self.pcm_fifo.len() >= frame_i16s {
                let n = self
                    .encoder
                    .encode(&self.pcm_fifo[..frame_i16s], &mut self.enc_buf)?;
                self.pcm_fifo.drain(..frame_i16s);
                if n > 0 {
                    let base = self.base_pts_us.unwrap_or(pts_us);
                    let out_pts = base + samples_to_us(self.emitted_samples, TARGET_SAMPLE_RATE);
                    self.emitted_samples += OPUS_FRAME_SAMPLES as u64;
                    out.push((out_pts, Bytes::copy_from_slice(&self.enc_buf[..n])));
                }
            }
            Ok(())
        }

        fn push_decoded_pcm(&mut self, in_rate: u32, in_ch: usize, total_i16: usize) {
            let pcm = &self.dec_scratch[..total_i16];
            if in_rate == TARGET_SAMPLE_RATE && in_ch == 2 {
                self.pcm_fifo.extend_from_slice(pcm);
                return;
            }
            if in_rate == TARGET_SAMPLE_RATE && in_ch == 1 {
                self.pcm_fifo.reserve(pcm.len() * 2);
                for &s in pcm {
                    self.pcm_fifo.extend_from_slice(&[s, s]);
                }
                return;
            }

            let in_frames = total_i16 / in_ch;
            if in_frames == 0 {
                return;
            }
            let frame_lr = |idx: usize| -> [i16; 2] {
                let base = idx * in_ch;
                if in_ch == 1 {
                    [pcm[base], pcm[base]]
                } else {
                    [pcm[base], pcm[base + 1]]
                }
            };

            let step = f64::from(in_rate) / f64::from(TARGET_SAMPLE_RATE);
            let prev = self.prev_lr.unwrap_or_else(|| frame_lr(0));

            while self.resample_pos < in_frames as f64 {
                let (a, b, frac) = if self.resample_pos < 0.0 {
                    (prev, frame_lr(0), self.resample_pos + 1.0)
                } else {
                    let idx = self.resample_pos as usize;
                    let f = self.resample_pos - (idx as f64);
                    let cur = frame_lr(idx);
                    let next = if idx + 1 < in_frames {
                        frame_lr(idx + 1)
                    } else {
                        cur
                    };
                    (cur, next, f)
                };
                let l = (f64::from(a[0]) + (f64::from(b[0]) - f64::from(a[0])) * frac)
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                let r = (f64::from(a[1]) + (f64::from(b[1]) - f64::from(a[1])) * frac)
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                self.pcm_fifo.extend_from_slice(&[l, r]);
                self.resample_pos += step;
            }

            self.resample_pos -= in_frames as f64;
            self.prev_lr = Some(frame_lr(in_frames - 1));
        }
    }

    #[allow(clippy::type_complexity)]
    pub fn opus_to_aac_bridge(
        sample_rate: u32,
        channels: u8,
    ) -> Option<(
        Bytes,
        u32,
        u8,
        impl FnMut(i64, &[u8], &mut TranscodedAudioBatch) + Send + 'static,
    )> {
        let mut tc = match Opus2AacTranscoder::new(sample_rate, channels) {
            Ok(t) => t,
            Err(err) => {
                log_init_err("opus->aac", &err);
                return None;
            }
        };
        let asc = tc.asc();
        let out_sr = tc.sample_rate();
        let out_ch = tc.channels();
        Some((
            asc,
            out_sr,
            out_ch,
            move |pts_us: i64, data: &[u8], out: &mut TranscodedAudioBatch| {
                let _ = tc.transcode(pts_us, data, out);
            },
        ))
    }

    #[allow(clippy::type_complexity)]
    pub fn aac_to_opus_bridge(
        asc: &[u8],
        sample_rate: u32,
        channels: u8,
    ) -> Option<(
        u32,
        u8,
        impl FnMut(i64, &[u8], &mut TranscodedAudioBatch) + Send + 'static,
    )> {
        let mut tc = match Aac2OpusTranscoder::new(asc, sample_rate, channels) {
            Ok(t) => t,
            Err(err) => {
                log_init_err("aac->opus", &err);
                return None;
            }
        };
        let out_sr = tc.sample_rate();
        let out_ch = tc.channels();
        Some((
            out_sr,
            out_ch,
            move |pts_us: i64, data: &[u8], out: &mut TranscodedAudioBatch| {
                let _ = tc.transcode(pts_us, data, out);
            },
        ))
    }

    #[inline]
    fn log_init_err(_dir: &str, _err: &TranscodeError) {}
}

#[cfg(feature = "audio-transcode")]
pub use imp::{
    aac_to_opus_bridge, opus_to_aac_bridge, Aac2OpusTranscoder, Opus2AacTranscoder, TranscodeError,
};

#[cfg(not(feature = "audio-transcode"))]
#[allow(clippy::type_complexity)]
pub fn opus_to_aac_bridge(
    _sample_rate: u32,
    _channels: u8,
) -> Option<(
    Bytes,
    u32,
    u8,
    impl FnMut(i64, &[u8], &mut TranscodedAudioBatch) + Send + 'static,
)> {
    None::<(Bytes, u32, u8, fn(i64, &[u8], &mut TranscodedAudioBatch))>
}

#[cfg(not(feature = "audio-transcode"))]
#[allow(clippy::type_complexity)]
pub fn aac_to_opus_bridge(
    _asc: &[u8],
    _sample_rate: u32,
    _channels: u8,
) -> Option<(
    u32,
    u8,
    impl FnMut(i64, &[u8], &mut TranscodedAudioBatch) + Send + 'static,
)> {
    None::<(u32, u8, fn(i64, &[u8], &mut TranscodedAudioBatch))>
}

#[cfg(all(test, feature = "audio-transcode"))]
mod tests {
    use super::*;
    use crate::aac::aac_lc_audio_specific_config;
    use audiopus::coder::Encoder as OpusEncoder;
    use audiopus::{Application, Channels, SampleRate};
    use fdk_aac::enc::{
        AudioObjectType, BitRate as AacBitRate, ChannelMode, Encoder as AacEncoder, EncoderParams,
        Transport as AacEncTransport,
    };

    #[test]
    fn opus_to_aac_and_back_preserves_timeline_and_payloads() {
        let opus_enc =
            OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio).unwrap();
        let mut opus2aac = Opus2AacTranscoder::new(48_000, 2).unwrap();
        assert_eq!(opus2aac.asc().as_ref(), &[0x11, 0x90]);

        let mut aac2opus = Aac2OpusTranscoder::new(&opus2aac.asc(), 48_000, 2).unwrap();

        let mut aac_frames: SmallVec<[(i64, Bytes); 4]> = SmallVec::new();
        let mut opus_frames: SmallVec<[(i64, Bytes); 4]> = SmallVec::new();
        let mut total_aac = 0usize;
        let mut total_opus = 0usize;
        let mut last_opus_pts = -1i64;

        let mut pcm_in = vec![0i16; 960 * 2];
        let mut opus_pkt = vec![0u8; 1500];

        for i in 0..25u64 {
            for s in 0..960 {
                let phase =
                    ((i as usize * 960 + s) as f64) * 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;
                let sample = (phase.sin() * 12_000.0) as i16;
                pcm_in[s * 2] = sample;
                pcm_in[s * 2 + 1] = sample;
            }
            let n = opus_enc.encode(&pcm_in, &mut opus_pkt).unwrap();
            let pts_us = (i * 20_000) as i64;

            aac_frames.clear();
            opus2aac
                .transcode(pts_us, &opus_pkt[..n], &mut aac_frames)
                .unwrap();
            for (aac_pts, aac_bytes) in aac_frames.drain(..) {
                assert!(!aac_bytes.is_empty());
                total_aac += 1;
                opus_frames.clear();
                aac2opus
                    .transcode(aac_pts, &aac_bytes, &mut opus_frames)
                    .unwrap();
                for (out_pts, out_bytes) in opus_frames.drain(..) {
                    assert!(!out_bytes.is_empty());
                    if last_opus_pts >= 0 {
                        assert_eq!(out_pts - last_opus_pts, 20_000);
                    }
                    last_opus_pts = out_pts;
                    total_opus += 1;
                }
            }
        }

        assert!(
            total_aac >= 18,
            "expected >= 18 AAC frames, got {total_aac}"
        );
        assert!(
            total_opus >= 18,
            "expected >= 18 Opus frames, got {total_opus}"
        );
    }

    #[test]
    fn aac_44k1_mono_resamples_cleanly_to_48k_stereo_opus() {
        let aac_enc = AacEncoder::new(EncoderParams {
            bit_rate: AacBitRate::Cbr(64_000),
            sample_rate: 44_100,
            transport: AacEncTransport::Raw,
            channels: ChannelMode::Mono,
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .unwrap();
        let asc = aac_lc_audio_specific_config(44_100, 1).unwrap();
        let mut aac2opus = Aac2OpusTranscoder::new(&asc, 44_100, 1).unwrap();

        let mut pcm_mono = vec![0i16; 1024];
        let mut aac_buf = vec![0u8; 1500];
        let mut out_opus: SmallVec<[(i64, Bytes); 4]> = SmallVec::new();
        let mut emitted = 0usize;

        for i in 0..20u64 {
            for (s, slot) in pcm_mono.iter_mut().enumerate() {
                let t = ((i as usize * 1024 + s) as f64) * 2.0 * std::f64::consts::PI * 440.0
                    / 44_100.0;
                *slot = (t.sin() * 10_000.0) as i16;
            }
            let info = aac_enc.encode(&pcm_mono, &mut aac_buf).unwrap();
            if info.output_size > 0 {
                let pts_us = ((i * 1024 * 1_000_000) / 44_100) as i64;
                out_opus.clear();
                aac2opus
                    .transcode(pts_us, &aac_buf[..info.output_size], &mut out_opus)
                    .unwrap();
                emitted += out_opus.len();
            }
        }
        assert!(
            emitted >= 15,
            "expected >= 15 resampled Opus packets, got {emitted}"
        );
    }
}
