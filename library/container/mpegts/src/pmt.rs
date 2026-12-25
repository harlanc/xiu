use {
    super::{
        crc32,
        define::{epat_pid, epsi_stream_type},
        pes,
    },
    bytes::{BufMut, BytesMut},
};

#[derive(Debug, Clone)]
pub struct Pmt {
    pub pid: u16,
    pub program_number: u16,
    pub version_number: u8,     // 5 bits
    pub continuity_counter: u8, // 4 bits
    pub pcr_pid: u16,           // 13 bits
    pub program_info: BytesMut,
    pub streams: Vec<pes::Pes>,
}

impl Default for Pmt {
    fn default() -> Self {
        Self::new()
    }
}

impl Pmt {
    pub fn new() -> Self {
        Self {
            pid: 0,
            program_number: 0,
            version_number: 0,
            continuity_counter: 0,
            pcr_pid: 0,
            program_info: BytesMut::new(),
            streams: Vec::new(),
        }
    }
}

pub struct PmtMuxer {
    buf: BytesMut,
}

impl Default for PmtMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl PmtMuxer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
        }
    }

    pub fn write(&mut self, pmt: &Pmt) -> BytesMut {
        self.buf.clear();
        Self::write_to(pmt, &mut self.buf);
        self.buf.split()
    }

    pub fn write_to(pmt: &Pmt, buf: &mut BytesMut) {
        let start = buf.len();
        /*table id*/
        buf.put_u8(epat_pid::PAT_TID_PMS as u8);
        /*section_length placeholder (backfilled once body length is known)*/
        buf.put_u16(0);
        let body_start = buf.len();

        /*program_number*/
        buf.put_u16(pmt.program_number);
        /*version_number*/
        buf.put_u8(0xC1 | (pmt.version_number << 1));
        /*section_number*/
        buf.put_u8(0x00);
        /*last_section_number*/
        buf.put_u8(0x00);
        /*PCR_PID*/
        buf.put_u16(0xE000 | pmt.pcr_pid);
        /*program_info_length*/
        let program_info_length = pmt.program_info.len() as u16;
        buf.put_u16(0xF000 | program_info_length);

        if program_info_length > 0 && program_info_length < 0x400 {
            buf.extend_from_slice(&pmt.program_info);
        }

        for stream in &pmt.streams {
            /*stream_type*/
            let stream_type = if stream.codec_id == epsi_stream_type::PSI_STREAM_AUDIO_OPUS {
                epsi_stream_type::PSI_STREAM_PRIVATE_DATA
            } else {
                stream.codec_id
            };
            buf.put_u8(stream_type);
            /*elementary_PID*/
            buf.put_u16(0xE000 | stream.pid);
            /*ES_info_length*/
            buf.put_u16(0xF000);
        }

        /*backfill section_length in big-endian*/
        let section_len = 0xB000 | (((buf.len() - body_start) as u16) + 4);
        buf[start + 1] = (section_len >> 8) as u8;
        buf[start + 2] = section_len as u8;

        /*crc32 (stored in little-endian per crc32::gen_crc32 byte layout)*/
        let crc32_value = crc32::gen_crc32(0xffffffff, &buf[start..]);
        buf.put_u32_le(crc32_value);
    }

    pub fn write_descriptor(&mut self) {}
}
