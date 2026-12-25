use {
    super::{crc32, define::epat_pid, pmt},
    bytes::{BufMut, BytesMut},
};

#[derive(Debug, Clone)]
pub struct Pat {
    transport_stream_id: u16,
    version_number: u8, // 5 bits
    pub pmt: Vec<pmt::Pmt>,
}

impl Default for Pat {
    fn default() -> Self {
        Self::new()
    }
}

impl Pat {
    pub fn new() -> Self {
        Self {
            transport_stream_id: 1,
            version_number: 0,
            pmt: Vec::new(),
        }
    }
}

pub struct PatMuxer {
    buf: BytesMut,
}

impl Default for PatMuxer {
    fn default() -> Self {
        Self::new()
    }
}

// ITU-T H.222.0
impl PatMuxer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
        }
    }

    pub fn write(&mut self, pat: &Pat) -> BytesMut {
        self.buf.clear();
        Self::write_to(pat, &mut self.buf);
        self.buf.split()
    }

    pub fn write_to(pat: &Pat, buf: &mut BytesMut) {
        let start = buf.len();
        /*table id*/
        buf.put_u8(epat_pid::PAT_TID_PAS as u8);

        /*section length*/
        let length = pat.pmt.len() as u16 * 4 + 5 + 4;
        buf.put_u16(0xb000 | length);
        /*transport_stream_id*/
        buf.put_u16(pat.transport_stream_id);
        /*version_number*/
        buf.put_u8(0xC1 | (pat.version_number << 1));

        /*section_number + last_section_number*/
        buf.put_u16(0x00);

        for ele in &pat.pmt {
            /*program number*/
            buf.put_u16(ele.program_number);
            /*PID*/
            buf.put_u16(0xE000 | ele.pid);
        }

        /*crc32 (stored in little-endian per crc32::gen_crc32 byte layout)*/
        let crc32_value = crc32::gen_crc32(0xffffffff, &buf[start..]);
        buf.put_u32_le(crc32_value);
    }
}
