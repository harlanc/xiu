use {
    super::{
        define,
        define::{epat_pid, epes_stream_id},
        errors::{MpegTsError, MpegTsErrorValue},
        pat, pes, pmt, utils,
    },
    bytes::{BufMut, BytesMut},
};

pub struct TsMuxer {
    buf: BytesMut,
    pat_continuity_counter: u8,
    pmt_continuity_counter: u8,
    h264_h265_with_aud: bool,
    has_emitted_pat: bool,
    pid: u16,
    pat_period: i64,
    pcr_period: i64,
    pcr_clock: i64,
    pat: pat::Pat,
    cur_pmt_index: usize,
    cur_stream_index: usize,

    packet_number: usize,
}

impl Default for TsMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl TsMuxer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
            pat_continuity_counter: 0,
            pmt_continuity_counter: 0,
            h264_h265_with_aud: false,
            has_emitted_pat: false,
            pid: 0x0100,
            pat_period: 0,
            pcr_period: 80 * 90,
            pcr_clock: 0,
            pat: pat::Pat::new(),
            cur_pmt_index: 0,
            cur_stream_index: 0,
            packet_number: 0,
        }
    }

    pub fn reset(&mut self) {
        self.has_emitted_pat = false;
        self.pat_period = 0;
        self.pcr_period = 80 * 90;
        self.pcr_clock = 0;
        self.packet_number = 0;
    }

    pub fn get_data(&mut self) -> BytesMut {
        self.buf.split()
    }

    pub fn write(
        &mut self,
        pid: u16,
        pts: i64,
        dts: i64,
        flags: u16,
        payload: BytesMut,
    ) -> Result<(), MpegTsError> {
        self.h264_h265_with_aud = (flags & define::MPEG_FLAG_H264_H265_WITH_AUD) > 0;

        self.find_stream(pid)?;

        let cur_pmt = self.pat.pmt.get_mut(self.cur_pmt_index).unwrap();
        let cur_stream = cur_pmt.streams.get_mut(self.cur_stream_index).unwrap();

        if 0x1FFF == cur_pmt.pcr_pid
            || (define::epes_stream_id::PES_SID_VIDEO
                == (cur_stream.stream_id & define::epes_stream_id::PES_SID_VIDEO)
                && (cur_pmt.pcr_pid != cur_stream.pid))
        {
            cur_pmt.pcr_pid = cur_stream.pid;
            self.has_emitted_pat = false;
            self.pat_period = 0;
        }

        if cur_pmt.pcr_pid == cur_stream.pid {
            self.pcr_clock += 1;
        }

        cur_stream.pts = pts;
        cur_stream.dts = dts;

        let is_idr = (flags & define::MPEG_FLAG_IDR_FRAME) > 0;
        cur_stream.data_alignment_indicator = u8::from(is_idr);

        if !self.has_emitted_pat || is_idr || (self.pat_period + define::PAT_PERIOD) <= dts {
            self.has_emitted_pat = true;
            self.pat_period = dts;

            let pat_ref = &self.pat;
            Self::write_psi_ts_packet(
                &mut self.buf,
                epat_pid::PAT_TID_PAS,
                self.pat_continuity_counter,
                |buf| pat::PatMuxer::write_to(pat_ref, buf),
            );
            self.pat_continuity_counter = (self.pat_continuity_counter + 1) % 16;
            self.packet_number += 1;

            for pmt_data in &self.pat.pmt {
                Self::write_psi_ts_packet(
                    &mut self.buf,
                    pmt_data.pid,
                    self.pmt_continuity_counter,
                    |buf| pmt::PmtMuxer::write_to(pmt_data, buf),
                );
                self.pmt_continuity_counter = (self.pmt_continuity_counter + 1) % 16;
                self.packet_number += 1;
            }
        }

        self.write_pes(&payload);

        Ok(())
    }

    fn write_psi_ts_packet(
        buf: &mut BytesMut,
        pid: u16,
        continuity_counter: u8,
        write_section: impl FnOnce(&mut BytesMut),
    ) {
        buf.reserve(define::TS_PACKET_SIZE);
        let pkt_start = buf.len();
        /*sync byte*/
        buf.put_u8(0x47);
        /*PID 13 bits + PUSI*/
        buf.put_u8(0x40 | ((pid >> 8) as u8 & 0x1F));
        buf.put_u8(pid as u8);
        buf.put_u8(0x10 | (continuity_counter & 0x0F));
        /*pointer_field*/
        buf.put_u8(0x00);

        write_section(buf);

        let written = buf.len() - pkt_start;
        if written < define::TS_PACKET_SIZE {
            buf.put_bytes(0xFF, define::TS_PACKET_SIZE - written);
        }
    }

    pub fn write_ts_header_for_pat_pmt(
        &mut self,
        pid: u16,
        payload: &[u8],
        continuity_counter: u8,
    ) {
        Self::write_psi_ts_packet(&mut self.buf, pid, continuity_counter, |buf| {
            buf.extend_from_slice(payload);
        });
    }

    // 2.4.3.6 PES packet P35
    pub fn write_pes(&mut self, mut remaining: &[u8]) {
        if remaining.is_empty() {
            return;
        }
        let est_packets = (remaining.len() / 184) + 2;
        self.buf.reserve(est_packets * define::TS_PACKET_SIZE);

        let mut is_start = true;
        let mut pes_hdr_buf = [0u8; 32];

        while !remaining.is_empty() {
            let cur_pmt = self.pat.pmt.get_mut(self.cur_pmt_index).unwrap();
            let pcr_pid = cur_pmt.pcr_pid;
            let stream_data = cur_pmt.streams.get_mut(self.cur_stream_index).unwrap();

            let pes_hdr_len = if is_start {
                pes::encode_pes_header_stack(
                    &mut pes_hdr_buf,
                    remaining.len(),
                    stream_data,
                    self.h264_h265_with_aud,
                )
            } else {
                0
            };

            self.buf.reserve(define::TS_PACKET_SIZE);
            let pkt_start = self.buf.len();

            /*sync byte + PID 13 bits + PUSI + continuity counter*/
            self.buf.put_u8(0x47);
            let pid_hi = ((stream_data.pid >> 8) as u8 & 0x1F)
                | if is_start {
                    define::TS_PAYLOAD_UNIT_START_INDICATOR
                } else {
                    0
                };
            self.buf.put_u8(pid_hi);
            self.buf.put_u8((stream_data.pid & 0xFF) as u8);
            self.buf
                .put_u8(0x10 | (stream_data.continuity_counter & 0x0F));
            stream_data.continuity_counter = (stream_data.continuity_counter + 1) % 16;

            if is_start {
                let has_pcr = stream_data.pid == pcr_pid;
                let has_rai = (stream_data.data_alignment_indicator > 0)
                    && (define::PTS_NO_VALUE != stream_data.pts);
                if has_pcr || has_rai {
                    /*adaptation_field_control |= 0x20*/
                    self.buf[pkt_start + 3] |= 0x20;
                    /*adaptation_field_length -- starts at 1 for flags byte*/
                    self.buf.put_u8(0x01);
                    let mut af_flags = 0x00u8;
                    if has_pcr {
                        af_flags |= define::AF_FLAG_PCR;
                    }
                    if has_rai {
                        af_flags |= define::AF_FLAG_RANDOM_ACCESS_INDICATOR;
                    }
                    self.buf.put_u8(af_flags);

                    if has_pcr {
                        let pcr = if define::PTS_NO_VALUE == stream_data.dts {
                            stream_data.pts
                        } else {
                            stream_data.dts
                        };
                        utils::pcr_write(&mut self.buf, pcr * 300);
                        self.buf[pkt_start + 4] += 6;
                    }
                }
            }

            let ts_header_length = self.buf.len() - pkt_start;
            let total_needed = ts_header_length + pes_hdr_len + remaining.len();
            let take_len = if total_needed < define::TS_PACKET_SIZE {
                let mut stuffing_length = define::TS_PACKET_SIZE - total_needed;
                if (self.buf[pkt_start + 3] & 0x20) != 0 {
                    self.buf[pkt_start + 4] += stuffing_length as u8;
                } else {
                    self.buf[pkt_start + 3] |= 0x20;
                    stuffing_length -= 1;
                    self.buf.put_u8(stuffing_length as u8);
                    if stuffing_length >= 1 {
                        stuffing_length -= 1;
                        self.buf.put_u8(0x00);
                    }
                }
                if stuffing_length > 0 {
                    self.buf.put_bytes(0xFF, stuffing_length);
                }
                remaining.len()
            } else {
                define::TS_PACKET_SIZE - ts_header_length - pes_hdr_len
            };

            if pes_hdr_len > 0 {
                self.buf.extend_from_slice(&pes_hdr_buf[..pes_hdr_len]);
            }
            self.buf.extend_from_slice(&remaining[..take_len]);
            debug_assert_eq!(self.buf.len() - pkt_start, define::TS_PACKET_SIZE);

            remaining = &remaining[take_len..];
            self.packet_number += 1;
            is_start = false;
        }
    }

    pub fn find_stream(&mut self, pid: u16) -> Result<(), MpegTsError> {
        let mut stream_index: usize = 0;

        for (pmt_index, pmt) in self.pat.pmt.iter_mut().enumerate() {
            for stream in pmt.streams.iter_mut() {
                if stream.pid == pid {
                    self.cur_pmt_index = pmt_index;
                    self.cur_stream_index = stream_index;

                    return Ok(());
                }
                stream_index += 1;
            }
        }

        Err(MpegTsError {
            value: MpegTsErrorValue::StreamNotFound,
        })
    }

    pub fn add_stream(&mut self, codecid: u8, extra_data: BytesMut) -> Result<u16, MpegTsError> {
        if self.pat.pmt.is_empty() {
            self.add_program(1, BytesMut::new())?;
        }

        self.pmt_add_stream(0, codecid, extra_data)
    }

    pub fn pmt_add_stream(
        &mut self,
        pmt_index: usize,
        codecid: u8,
        extra_data: BytesMut,
    ) -> Result<u16, MpegTsError> {
        let pmt = &mut self.pat.pmt[pmt_index];

        if pmt.streams.len() == 4 {
            return Err(MpegTsError {
                value: MpegTsErrorValue::StreamCountExeceed,
            });
        }

        let mut cur_stream = pes::Pes::new();

        cur_stream.codec_id = codecid;
        cur_stream.pid = self.pid;
        self.pid += 1;

        if utils::is_steam_type_video(codecid) {
            cur_stream.stream_id = epes_stream_id::PES_SID_VIDEO;
        } else if utils::is_steam_type_audio(codecid) {
            cur_stream.stream_id = epes_stream_id::PES_SID_AUDIO;
        } else {
            cur_stream.stream_id = epes_stream_id::PES_SID_PRIVATE_1;
        }

        if !extra_data.is_empty() {
            cur_stream.esinfo.put(extra_data);
        }

        pmt.streams.push(cur_stream);
        pmt.version_number = (pmt.version_number + 1) % 32;

        self.reset();

        Ok(self.pid - 1)
    }

    pub fn add_program(&mut self, program_number: u16, info: BytesMut) -> Result<(), MpegTsError> {
        for cur_pmt in self.pat.pmt.iter() {
            if cur_pmt.program_number == program_number {
                return Err(MpegTsError {
                    value: MpegTsErrorValue::ProgramNumberExists,
                });
            }
        }

        if self.pat.pmt.len() == 4 {
            return Err(MpegTsError {
                value: MpegTsErrorValue::PmtCountExeceed,
            });
        }
        let mut cur_pmt = pmt::Pmt::new();

        cur_pmt.pid = self.pid;
        self.pid += 1;
        cur_pmt.program_number = program_number;
        cur_pmt.version_number = 0x00;
        cur_pmt.continuity_counter = 0;
        cur_pmt.pcr_pid = 0x1FFF;

        if !info.is_empty() {
            cur_pmt.program_info.put(&info[..]);
        }

        self.pat.pmt.push(cur_pmt);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        define::{
            epsi_stream_type, MPEG_FLAG_H264_H265_WITH_AUD, MPEG_FLAG_IDR_FRAME, TS_PACKET_SIZE,
        },
        demux::TsDemuxer,
    };

    #[test]
    fn ts_muxer_stuffing_boundaries_and_buffer_split_reuse() {
        let mut muxer = TsMuxer::new();
        let v_pid = muxer
            .add_stream(epsi_stream_type::PSI_STREAM_H264, BytesMut::new())
            .unwrap();
        let a_pid = muxer
            .add_stream(epsi_stream_type::PSI_STREAM_AAC, BytesMut::new())
            .unwrap();

        assert!(matches!(
            muxer.write(0x1999, 0, 0, 0, BytesMut::from(&[1, 2, 3][..])),
            Err(MpegTsError {
                value: MpegTsErrorValue::StreamNotFound
            })
        ));

        // Test every stuffing boundary across 1..=220 bytes (covers 0B, 1B, 2B, 3B+ stuffing both with and without PCR/RAI)
        let mut demuxer = TsDemuxer::new();
        let mut out = Vec::new();
        let mut expected = Vec::new();

        for len in [
            1usize, 150, 168, 169, 170, 171, 172, 173, 174, 175, 183, 184, 185, 350,
        ] {
            let mut payload = BytesMut::with_capacity(len);
            for i in 0..len {
                payload.put_u8(((i % 251) as u8).max(1));
            }
            let pts = (len as i64) * 900;
            // Alternate video (PCR stream) and audio (non-PCR stream -> exercises non-AF 1B/2B/3B stuffing)
            let (pid, flags) = if len % 2 == 0 {
                (v_pid, MPEG_FLAG_H264_H265_WITH_AUD | MPEG_FLAG_IDR_FRAME)
            } else {
                (a_pid, 0)
            };
            expected.push((pid, pts, payload.clone().freeze()));
            muxer.write(pid, pts, pts, flags, payload).unwrap();

            let ts_chunk = muxer.get_data();
            assert_eq!(ts_chunk.len() % TS_PACKET_SIZE, 0);
            demuxer.push(&ts_chunk, &mut out).unwrap();
        }
        demuxer.flush(&mut out);

        assert_eq!(out.len(), expected.len());
        for (pkt, (exp_pid, exp_pts, exp_payload)) in out.iter().zip(expected.iter()) {
            assert_eq!(pkt.pid, *exp_pid);
            assert_eq!(pkt.pts_90k, Some(*exp_pts));
            assert_eq!(&pkt.payload, exp_payload);
        }
    }
}
