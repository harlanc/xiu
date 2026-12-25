use {super::define, bytes::BytesMut};

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Pes {
    pub program_number: u16,
    pub pid: u16,
    pub stream_id: u8,
    pub codec_id: u8,
    pub continuity_counter: u8,
    pub esinfo: BytesMut,
    pub esinfo_length: usize,

    pub data_alignment_indicator: u8, // 1

    pub pts: i64,
    pub dts: i64,
    escr_base: u64,
    escr_extension: u32,
    es_rate: u32,
}

impl Default for Pes {
    fn default() -> Self {
        Self::new()
    }
}

impl Pes {
    pub fn new() -> Self {
        Self {
            program_number: 0,
            pid: 0,
            stream_id: 0,
            codec_id: 0,
            continuity_counter: 0,
            esinfo: BytesMut::new(),
            esinfo_length: 0,

            data_alignment_indicator: 0,

            pts: 0,
            dts: 0,
            escr_base: 0,
            escr_extension: 0,
            es_rate: 0,
        }
    }
}

/// Formats a PES header (+ optional H.264/H.265 AUD) into a fixed 32-byte stack buffer,
/// returning the exact byte count written (at most 26 bytes).
pub(crate) fn encode_pes_header_stack(
    out: &mut [u8; 32],
    payload_data_length: usize,
    stream_data: &Pes,
    h264_h265_with_aud: bool,
) -> usize {
    /*pes start code 3 bytes*/
    out[0] = 0x00;
    out[1] = 0x00;
    out[2] = 0x01;

    /*stream id 1 byte*/
    out[3] = stream_data.stream_id;

    /*pes packet length 2 bytes (backfilled below if <= 0xFFFF)*/
    out[4] = 0x00;
    out[5] = 0x00;

    /*first flag 1 byte*/
    out[6] = if stream_data.data_alignment_indicator > 0 {
        0x84
    } else {
        0x80
    };

    let mut flags: u8 = 0x00;
    let mut length: u8 = 0x00;
    if define::PTS_NO_VALUE != stream_data.pts {
        flags |= 0x80;
        length += 5;
    }

    if define::PTS_NO_VALUE != stream_data.dts && stream_data.dts != stream_data.pts {
        flags |= 0x40;
        length += 5;
    }

    /*second flag + pes header data length*/
    out[7] = flags;
    out[8] = length;
    let mut pos = 9usize;

    // http://dvdnav.mplayerhq.hu/dvdinfo/pes-hdr.html
    /*PTS -- 5 bytes*/
    if (flags & 0x80) > 0 {
        out[pos] = ((flags >> 2) & 0x30) | (((stream_data.pts >> 30) & 0x07) << 1) as u8 | 0x01;
        out[pos + 1] = (stream_data.pts >> 22) as u8;
        out[pos + 2] = ((stream_data.pts >> 14) & 0xFE) as u8 | 0x01;
        out[pos + 3] = (stream_data.pts >> 7) as u8;
        out[pos + 4] = ((stream_data.pts << 1) & 0xFE) as u8 | 0x01;
        pos += 5;
    }

    /*DTS -- 5 bytes*/
    if (flags & 0x40) > 0 {
        out[pos] = 0x10 | (((stream_data.dts >> 30) & 0x07) << 1) as u8 | 0x01;
        out[pos + 1] = (stream_data.dts >> 22) as u8;
        out[pos + 2] = ((stream_data.dts >> 14) & 0xFE) as u8 | 0x01;
        out[pos + 3] = (stream_data.dts >> 7) as u8;
        out[pos + 4] = ((stream_data.dts << 1) as u8 & 0xFE) | 0x01;
        pos += 5;
    }

    if !h264_h265_with_aud {
        if define::epsi_stream_type::PSI_STREAM_H264 == stream_data.codec_id {
            out[pos..pos + 6].copy_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0]);
            pos += 6;
        } else if define::epsi_stream_type::PSI_STREAM_H265 == stream_data.codec_id {
            out[pos..pos + 7].copy_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50]);
            pos += 7;
        }
    }

    let pes_payload_length = pos - define::PES_HEADER_LEN as usize + payload_data_length;
    if pes_payload_length <= 0xFFFF {
        out[4] = (pes_payload_length >> 8) as u8;
        out[5] = pes_payload_length as u8;
    }

    pos
}

pub struct PesMuxer {
    buf: BytesMut,
}

impl Default for PesMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl PesMuxer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn extract_current_bytes(&mut self) -> BytesMut {
        self.buf.split()
    }

    pub fn write_pes_header(
        &mut self,
        payload_data_length: usize,
        stream_data: &Pes,
        h264_h265_with_aud: bool,
    ) {
        let mut stack_hdr = [0u8; 32];
        let n = encode_pes_header_stack(
            &mut stack_hdr,
            payload_data_length,
            stream_data,
            h264_h265_with_aud,
        );
        self.buf.extend_from_slice(&stack_hdr[..n]);
    }
}
