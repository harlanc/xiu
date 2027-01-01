use bytes::BytesMut;
use xmpegts::{
    define::{epsi_stream_type::*, MPEG_FLAG_IDR_FRAME, PTS_NO_VALUE},
    demux::TsDemuxer,
    errors::MpegTsError,
    pat::{Pat, PatMuxer},
    pes::{Pes, PesMuxer},
    pmt::{Pmt, PmtMuxer},
    ts::TsMuxer,
};
const PMT: u16 = 256;
const ES: u16 = 257;

// Set the adaptation field length so the payload ends exactly at the TS boundary.
fn packet(pid: u16, start: bool, data: &[u8]) -> [u8; 188] {
    assert!(data.len() <= 182);
    let mut ts = [0xff; 188];
    ts[..6].copy_from_slice(&[
        0x47,
        (pid >> 8) as u8 | if start { 0x40 } else { 0 },
        pid as u8,
        0x30,
        183 - data.len() as u8,
        0,
    ]);
    ts[188 - data.len()..].copy_from_slice(data);
    ts
}

fn tables() -> (BytesMut, BytesMut) {
    let mut stream = Pes::default();
    stream.codec_id = PSI_STREAM_AUDIO_OPUS;
    stream.pid = ES;
    let pmt = Pmt {
        pid: PMT,
        program_number: 1,
        pcr_pid: ES,
        program_info: BytesMut::from(&[0x0a, 0][..]),
        streams: vec![stream],
        ..Pmt::default()
    };
    let mut pat = Pat::default();
    pat.pmt.push(pmt);
    let pat_section = PatMuxer::default().write(&pat);
    let pmt_section = PmtMuxer::default().write(&pat.pmt[0]);
    assert_eq!(pmt_section[14], PSI_STREAM_PRIVATE_DATA);
    (pat_section, pmt_section)
}

fn input_with_descriptor(base: &[u8], desc: &[u8]) -> Vec<u8> {
    let mut section = base[..base.len() - 4].to_vec();
    section[2] += desc.len() as u8;
    section[18] = desc.len() as u8;
    section.extend(desc);
    let crc = xmpegts::crc32::gen_crc32(0xffffffff, &section);
    section.extend(crc.to_le_bytes());
    [&[0][..], &section].concat()
}

#[test]
fn split_psi_private_codec_and_program_updates() {
    let (pat, pmt) = tables();
    let mut demux = TsDemuxer::default();
    let mut out = Vec::new();
    // Garbage with a false sync byte, then PAT split across three packets.
    let first = packet(0, true, &[0, pat[0], pat[1]]);
    demux.push(&[0, 0x47, 1, 2], &mut out).unwrap();
    demux.push(&first, &mut out).unwrap();
    demux.push(&packet(0, false, &pat[2..8]), &mut out).unwrap();
    let tail = [&[(pat.len() - 8) as u8][..], &pat[8..], &[255]].concat();
    demux.push(&packet(0, true, &tail), &mut out).unwrap();
    for (desc, codec) in [
        (&b"\x05\x04Opus"[..], PSI_STREAM_AUDIO_OPUS),
        (b"\x05\x04test\x05\x04HEVC", PSI_STREAM_H265),
        (b"\x05\x05oops", PSI_STREAM_PRIVATE_DATA),
    ] {
        let psi = input_with_descriptor(&pmt, desc);
        demux.push(&packet(PMT, true, &psi), &mut out).unwrap();
        let mut headers = PesMuxer::default();
        let mut pes = Pes::default();
        pes.stream_id = 0xbd;
        pes.pts = PTS_NO_VALUE;
        pes.dts = PTS_NO_VALUE;
        headers.write_pes_header(3, &pes, false);
        assert_eq!(headers.len(), 9);
        let mut data = headers.extract_current_bytes();
        assert!(headers.is_empty());
        data.extend_from_slice(b"abc");
        demux.push(&packet(ES, true, &data), &mut out).unwrap();
        let frame = out.pop().unwrap();
        assert_eq!(frame.stream_type, codec);
        assert_eq!((frame.pts_90k, frame.dts_90k), (None, None));
        assert_eq!(frame.payload, b"abc"[..]);
    }
}

#[test]
fn ignore_invalid_transport_and_pes_then_resume() {
    let mut out = Vec::new();
    let mut demux = TsDemuxer::default();
    demux.push(&[], &mut out).unwrap();
    for header in [
        [0x80, 0, 0x10, 0],
        [0x1f, 0xff, 0x10, 0],
        [0, 0, 0x90, 0],
        [0, 0, 0, 0],
        [0, 0, 0x30, 255],
        [0, 0, 0x20, 1],
    ] {
        let mut ts = packet(0, true, &[0]);
        ts[1..5].copy_from_slice(&header);
        demux.push(&ts, &mut out).unwrap();
    }
    let (mut pat, mut pmt) = tables();
    for bad in [&[9][..], &[0, 0, 15, 255], &[0, 0, 0, 0], &[0, 255]] {
        demux.push(&packet(0, true, bad), &mut out).unwrap();
    }
    let mut mux = TsMuxer::default();
    for (pid, sec) in [(0, &mut pat), (PMT, &mut pmt)] {
        mux.write_ts_header_for_pat_pmt(pid, &[0, 0, 0], 0);
        sec[5] &= !1;
        mux.write_ts_header_for_pat_pmt(pid, sec, 1);
        sec[5] |= 1;
        mux.write_ts_header_for_pat_pmt(pid, sec, 2);
    }
    pmt[18] = 255;
    mux.write_ts_header_for_pat_pmt(PMT, &pmt, 3);
    demux.push(&mux.get_data(), &mut out).unwrap();
    demux.push(&packet(ES + 1, true, &[1]), &mut out).unwrap();
    demux.push(&packet(ES, false, &[1]), &mut out).unwrap();
    for bad in [
        &[1, 2, 3, 4, 5, 6][..],
        &[0, 0, 1, 0xbd, 0, 2, 0x80, 0],
        &[0, 0, 1, 0xbe, 0, 3, 128, 0, 0],
        &[0, 0, 1, 0xbd, 0, 3, 0, 0, 0],
        &[0, 0, 1, 0xbd, 0, 3, 128, 0, 8],
        &[0, 0, 1, 0xbd, 0, 3, 128, 0, 0],
        &[0, 0, 1, 0xbd, 0, 9, 128, 0, 0],
    ] {
        demux.push(&packet(ES, true, bad), &mut out).unwrap();
        demux.flush(&mut out);
        assert!(out.is_empty(), "{:?}", bad);
    }
    let good = [0, 0, 1, 0xbd, 0, 4, 128, 0, 0, 42];
    demux.push(&packet(ES, true, &good), &mut out).unwrap();
    assert_eq!(out[0].payload, [42][..]);
}

#[test]
fn mux_limits_errors_and_pts_only_roundtrip() {
    let mut mux = TsMuxer::default();
    mux.write_pes(&[]);
    assert!(mux.get_data().is_empty());
    assert_eq!(
        mux.find_stream(999).unwrap_err().to_string(),
        "stream not found"
    );
    for program in 1..=4 {
        mux.add_program(program, BytesMut::from(&[5, 0][..]))
            .unwrap();
    }
    assert!(mux
        .add_program(1, BytesMut::new())
        .unwrap_err()
        .to_string()
        .contains("exists"));
    assert!(mux
        .add_program(5, BytesMut::new())
        .unwrap_err()
        .to_string()
        .contains("pmt count"));
    let pid = mux.add_stream(PSI_STREAM_H265, BytesMut::new()).unwrap();
    for id in 1..4 {
        mux.add_stream(PSI_STREAM_PRIVATE_DATA, BytesMut::from(&[id][..]))
            .unwrap();
    }
    assert!(mux
        .add_stream(PSI_STREAM_H265, BytesMut::new())
        .unwrap_err()
        .to_string()
        .contains("stream count"));
    let err = MpegTsError::from(std::io::Error::other("closed"));
    assert_eq!(err.to_string(), "io error: closed");
    mux.write(
        pid,
        90000,
        PTS_NO_VALUE,
        MPEG_FLAG_IDR_FRAME,
        BytesMut::from(&b"abc"[..]),
    )
    .unwrap();
    let mut demux = TsDemuxer::default();
    let mut out = Vec::new();
    demux.push(&mux.get_data(), &mut out).unwrap();
    demux.flush(&mut out);
    assert_eq!((out[0].pts_90k, out[0].dts_90k), (Some(90000), Some(90000)));
}
