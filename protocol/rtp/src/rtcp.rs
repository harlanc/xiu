use crate::piece::RtpPacket;
use bytes::{Bytes, BytesMut};
use rtc_rtcp::{
    goodbye::Goodbye, packet::unmarshal as unmarshal_rtcp_packets, receiver_report::ReceiverReport,
    reception_report::ReceptionReport, sender_report::SenderReport,
};
use rtc_shared::marshal::Marshal;
use std::time::Instant;

const MIN_SEQUENTIAL: u32 = 2;
const RTP_SEQ_MOD: u32 = 1 << 16;
const MAX_DROPOUT: u16 = 3000;
const MAX_MISORDER: u32 = 100;
const MAX_TOTAL_LOST_24BIT: u32 = 0x007F_FFFF;

#[derive(Debug, Clone)]
struct RtcpSeqSource {
    initialized: bool,
    max_seq: u16,
    cycles: u32,
    base_seq: u32,
    bad_seq: u32,
    probation: u32,
    received: u32,
    expected_prior: u32,
    received_prior: u32,
    jitter: f64,
}

impl Default for RtcpSeqSource {
    fn default() -> Self {
        Self {
            initialized: false,
            max_seq: 0u16.wrapping_sub(1),
            cycles: 0,
            base_seq: 0,
            bad_seq: RTP_SEQ_MOD + 1,
            probation: MIN_SEQUENTIAL,
            received: 0,
            expected_prior: 0,
            received_prior: 0,
            jitter: 0.0,
        }
    }
}

impl RtcpSeqSource {
    fn init_seq(&mut self, seq: u16) {
        self.initialized = true;
        self.base_seq = u32::from(seq);
        self.max_seq = seq;
        self.bad_seq = RTP_SEQ_MOD + 1;
        self.cycles = 0;
        self.received = 0;
        self.received_prior = 0;
        self.expected_prior = 0;
    }

    fn update_sequence(&mut self, seq: u16) -> bool {
        let delta = seq.wrapping_sub(self.max_seq);

        if self.probation > 0 {
            if seq == self.max_seq.wrapping_add(1) {
                self.probation -= 1;
                self.max_seq = seq;
                if self.probation == 0 {
                    self.init_seq(seq);
                    self.received += 1;
                    return true;
                }
            } else {
                self.probation = MIN_SEQUENTIAL - 1;
                self.max_seq = seq;
            }
            return false;
        }

        if delta < MAX_DROPOUT {
            if seq < self.max_seq {
                self.cycles = self.cycles.wrapping_add(RTP_SEQ_MOD);
            }
            self.max_seq = seq;
        } else if u32::from(delta) <= RTP_SEQ_MOD - MAX_MISORDER {
            if u32::from(seq) == self.bad_seq {
                self.init_seq(seq);
            } else {
                self.bad_seq = (u32::from(seq) + 1) & (RTP_SEQ_MOD - 1);
                return false;
            }
        }
        self.received = self.received.saturating_add(1);
        true
    }
}

/// Lightweight RFC 3550 Appendix A.1 reception statistics tracker producing `rtc_rtcp::ReceiverReport` / `Goodbye`.
#[derive(Debug, Clone)]
pub struct RtcpStatsTracker {
    local_ssrc: u32,
    remote_ssrc: u32,
    clock_rate: u32,
    last_sr_ntp: u64,
    last_sr_at: Option<Instant>,
    last_rtp_arrival: Option<(Instant, u32)>,
    source: RtcpSeqSource,
}

impl Default for RtcpStatsTracker {
    fn default() -> Self {
        Self::new(0, 90_000)
    }
}

impl RtcpStatsTracker {
    pub fn new(local_ssrc: u32, clock_rate: u32) -> Self {
        Self {
            local_ssrc,
            remote_ssrc: 0,
            clock_rate: clock_rate.max(1),
            last_sr_ntp: 0,
            last_sr_at: None,
            last_rtp_arrival: None,
            source: RtcpSeqSource::default(),
        }
    }

    pub fn on_rtp(&mut self, pkt: &RtpPacket) {
        self.on_rtp_at(pkt, Instant::now());
    }

    pub fn on_rtp_at(&mut self, pkt: &RtpPacket, now: Instant) {
        if self.remote_ssrc == 0 {
            self.remote_ssrc = pkt.header.ssrc;
        }
        if !self.source.update_sequence(pkt.header.sequence_number) {
            return;
        }

        if let Some((prev_at, prev_ts)) = self.last_rtp_arrival {
            let wall_ticks = (now.saturating_duration_since(prev_at).as_micros()
                * u128::from(self.clock_rate)
                / 1_000_000) as i64;
            let rtp_delta = i64::from(pkt.header.timestamp.wrapping_sub(prev_ts) as i32);
            let d = (wall_ticks - rtp_delta).abs() as f64;
            self.source.jitter += (d - self.source.jitter) / 16.0;
        } else {
            self.source.jitter = 0.0;
        }
        self.last_rtp_arrival = Some((now, pkt.header.timestamp));
    }

    pub fn on_sender_report(&mut self, sr: &SenderReport) {
        self.remote_ssrc = sr.ssrc;
        self.last_sr_ntp = sr.ntp_time;
        self.last_sr_at = Some(Instant::now());
    }

    pub fn build_receiver_report(&mut self) -> ReceiverReport {
        let (lsr, dlsr) = match self.last_sr_at {
            Some(at) => {
                let middle_ntp = ((self.last_sr_ntp >> 16) & 0xFFFF_FFFF) as u32;
                let delay = (at.elapsed().as_secs_f64() * 65536.0) as u32;
                (middle_ntp, delay)
            }
            None => (0, 0),
        };

        let (fraction_lost, total_lost, ext_max) = if self.source.initialized {
            let ext_max = self
                .source
                .cycles
                .wrapping_add(u32::from(self.source.max_seq));
            let expected = ext_max
                .saturating_sub(self.source.base_seq)
                .saturating_add(1);
            let lost = expected
                .saturating_sub(self.source.received)
                .min(MAX_TOTAL_LOST_24BIT);
            let expected_interval = expected.saturating_sub(self.source.expected_prior);
            self.source.expected_prior = expected;
            let received_interval = self
                .source
                .received
                .saturating_sub(self.source.received_prior);
            self.source.received_prior = self.source.received;
            let lost_interval = i64::from(expected_interval) - i64::from(received_interval);
            let fraction = if expected_interval == 0 || lost_interval <= 0 {
                0u8
            } else {
                (((lost_interval as u32) << 8) / expected_interval).min(255) as u8
            };
            (fraction, lost, ext_max)
        } else {
            (0, 0, 0)
        };

        let reports = if self.remote_ssrc != 0 || self.source.initialized {
            vec![ReceptionReport {
                ssrc: self.remote_ssrc,
                fraction_lost,
                total_lost,
                last_sequence_number: ext_max,
                jitter: self.source.jitter as u32,
                last_sender_report: lsr,
                delay: dlsr,
            }]
        } else {
            Vec::new()
        };

        ReceiverReport {
            ssrc: self.local_ssrc,
            reports,
            profile_extensions: Bytes::new(),
        }
    }

    pub fn build_goodbye(&self, reason: Option<Bytes>) -> Goodbye {
        Goodbye {
            sources: vec![self.local_ssrc],
            reason: reason.unwrap_or_default(),
        }
    }

    /// Parses an incoming (possibly compound) RTCP datagram and returns a marshaled `ReceiverReport`
    /// whenever a `SenderReport` was observed.
    pub fn handle_incoming_rtcp(&mut self, mut raw: Bytes) -> Option<Bytes> {
        let packets = unmarshal_rtcp_packets(&mut raw).ok()?;
        let mut saw_sr = false;
        for pkt in &packets {
            if let Some(sr) = pkt.as_any().downcast_ref::<SenderReport>() {
                self.on_sender_report(sr);
                saw_sr = true;
            }
        }
        if saw_sr {
            self.build_receiver_report()
                .marshal()
                .ok()
                .map(BytesMut::freeze)
        } else {
            None
        }
    }
}
