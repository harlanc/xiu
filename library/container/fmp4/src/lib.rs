//! Stateless ISO BMFF / CMAF (`fMP4`) initialization segment and media fragment builder.

use bytes::Bytes;

const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

const TFHD_FLAG_DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;
const TRUN_FLAGS_NO_CTS: u32 = 0x00_0701;
const TRUN_FLAGS_WITH_CTS: u32 = 0x00_0F01;
const SAMPLE_FLAG_SYNC: u32 = 0x0200_0000;
const SAMPLE_FLAG_NON_SYNC: u32 = 0x0101_0000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fmp4TrackCodec {
    /// AVC Sample Entry (`avc1` + `avcC`).
    H264 {
        width: u32,
        height: u32,
        avcc: Bytes,
    },
    /// HEVC Sample Entry (`hvc1` + `hvcC`, Apple HLS compliant).
    H265 {
        width: u32,
        height: u32,
        hvcc: Bytes,
    },
    /// AV1 Sample Entry (`av01` + `av1C`, AOM AV1-ISOBMFF §2.3 compliant).
    Av1 {
        width: u32,
        height: u32,
        av1c: Bytes,
    },
    /// MPEG-4 AAC Sample Entry (`mp4a` + `esds`).
    Aac {
        sample_rate: u32,
        channels: u8,
        asc: Bytes,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fmp4TrackConfig {
    pub track_id: u32,
    pub timescale: u32,
    pub codec: Fmp4TrackCodec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fmp4Sample {
    pub duration: u32,
    pub cts_offset: i32,
    pub is_sync: bool,
    pub data: Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fmp4TrackFragment<'a> {
    pub track_id: u32,
    pub base_decode_time: u64,
    pub samples: &'a [Fmp4Sample],
}

/// Generates a CMAF Initialization Segment (`ftyp` + `moov`).
pub fn write_init_segment(tracks: &[Fmp4TrackConfig]) -> Bytes {
    let mut buf = Vec::with_capacity(1024);

    // ftyp: major_brand = mp42, compatible = [isom, iso6, mp42, cmfc, hlsf]
    write_box(&mut buf, b"ftyp", |b| {
        b.extend_from_slice(b"mp42");
        b.extend_from_slice(&0u32.to_be_bytes());
        for brand in [b"isom", b"iso6", b"mp42", b"cmfc", b"hlsf"] {
            b.extend_from_slice(brand);
        }
    });

    let next_track_id = tracks
        .iter()
        .map(|t| t.track_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(1);

    write_box(&mut buf, b"moov", |b| {
        write_mvhd(b, next_track_id);
        for track in tracks {
            write_trak(b, track);
        }
        write_box(b, b"mvex", |b| {
            for track in tracks {
                write_trex(b, track.track_id);
            }
        });
    });

    Bytes::from(buf)
}

/// Generates a single CMAF Fragment / LL-HLS Partial Segment (`moof` + `mdat`).
///
/// Uses `tfhd` `default-base-is-moof` (`0x020000`), `tfdt` v1 (64-bit), and `trun` v1 (signed CTS)
/// with single-pass `O(1)` offset pre-calculation so multiple parts can be concatenated directly
/// into a full parent segment without modifying a single byte.
pub fn write_media_part(sequence_number: u32, tracks: &[Fmp4TrackFragment<'_>]) -> Bytes {
    let mut trafs_size = 0usize;
    let mut mdat_payload_size = 0usize;

    for track in tracks {
        if track.samples.is_empty() {
            continue;
        }
        let has_cts = track.samples.iter().any(|s| s.cts_offset != 0);
        let entry_size = if has_cts { 16 } else { 12 };
        let trun_size = 20 + track.samples.len() * entry_size;
        let traf_size = 8 + 16 + 20 + trun_size;
        trafs_size += traf_size;
        mdat_payload_size += track.samples.iter().map(|s| s.data.len()).sum::<usize>();
    }

    let moof_size = 8 + 16 + trafs_size;
    let mdat_size = 8 + mdat_payload_size;
    let mut buf = Vec::with_capacity(moof_size + mdat_size);

    // moof header
    buf.extend_from_slice(&(moof_size as u32).to_be_bytes());
    buf.extend_from_slice(b"moof");

    // mfhd (16 bytes)
    buf.extend_from_slice(&16u32.to_be_bytes());
    buf.extend_from_slice(b"mfhd");
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&sequence_number.to_be_bytes());

    let mut track_mdat_offset = 0usize;
    for track in tracks {
        if track.samples.is_empty() {
            continue;
        }
        let has_cts = track.samples.iter().any(|s| s.cts_offset != 0);
        let entry_size = if has_cts { 16 } else { 12 };
        let trun_size = 20 + track.samples.len() * entry_size;
        let traf_size = 8 + 16 + 20 + trun_size;
        let data_offset = (moof_size + 8 + track_mdat_offset) as i32;

        // traf header
        buf.extend_from_slice(&(traf_size as u32).to_be_bytes());
        buf.extend_from_slice(b"traf");

        // tfhd (16 bytes, flags = default-base-is-moof)
        buf.extend_from_slice(&16u32.to_be_bytes());
        buf.extend_from_slice(b"tfhd");
        buf.extend_from_slice(&TFHD_FLAG_DEFAULT_BASE_IS_MOOF.to_be_bytes());
        buf.extend_from_slice(&track.track_id.to_be_bytes());

        // tfdt v1 (20 bytes, 64-bit baseMediaDecodeTime)
        buf.extend_from_slice(&20u32.to_be_bytes());
        buf.extend_from_slice(b"tfdt");
        buf.extend_from_slice(&0x0100_0000u32.to_be_bytes());
        buf.extend_from_slice(&track.base_decode_time.to_be_bytes());

        // trun v1
        let trun_flags = if has_cts {
            TRUN_FLAGS_WITH_CTS
        } else {
            TRUN_FLAGS_NO_CTS
        };
        buf.extend_from_slice(&(trun_size as u32).to_be_bytes());
        buf.extend_from_slice(b"trun");
        buf.extend_from_slice(&((1u32 << 24) | trun_flags).to_be_bytes());
        buf.extend_from_slice(&(track.samples.len() as u32).to_be_bytes());
        buf.extend_from_slice(&data_offset.to_be_bytes());

        let mut track_bytes = 0usize;
        for sample in track.samples {
            let flags = if sample.is_sync {
                SAMPLE_FLAG_SYNC
            } else {
                SAMPLE_FLAG_NON_SYNC
            };
            buf.extend_from_slice(&sample.duration.to_be_bytes());
            buf.extend_from_slice(&(sample.data.len() as u32).to_be_bytes());
            buf.extend_from_slice(&flags.to_be_bytes());
            if has_cts {
                buf.extend_from_slice(&sample.cts_offset.to_be_bytes());
            }
            track_bytes += sample.data.len();
        }
        track_mdat_offset += track_bytes;
    }

    debug_assert_eq!(buf.len(), moof_size);

    // mdat header + payloads
    buf.extend_from_slice(&(mdat_size as u32).to_be_bytes());
    buf.extend_from_slice(b"mdat");
    for track in tracks {
        for sample in track.samples {
            buf.extend_from_slice(&sample.data);
        }
    }

    debug_assert_eq!(buf.len(), moof_size + mdat_size);
    Bytes::from(buf)
}

fn write_box(buf: &mut Vec<u8>, fourcc: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = buf.len();
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(fourcc);
    body(buf);
    let size = (buf.len() - start) as u32;
    buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn write_full_box(
    buf: &mut Vec<u8>,
    fourcc: &[u8; 4],
    version: u8,
    flags: u32,
    body: impl FnOnce(&mut Vec<u8>),
) {
    write_box(buf, fourcc, |b| {
        let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
        b.extend_from_slice(&vf.to_be_bytes());
        body(b);
    });
}

fn write_mvhd(buf: &mut Vec<u8>, next_track_id: u32) {
    write_full_box(buf, b"mvhd", 0, 0, |b| {
        b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        b.extend_from_slice(&1_000u32.to_be_bytes()); // timescale
        b.extend_from_slice(&0u32.to_be_bytes()); // duration (fragmented live)
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate = 1.0
        b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
        b.extend_from_slice(&[0u8; 10]); // reserved
        for m in UNITY_MATRIX {
            b.extend_from_slice(&m.to_be_bytes());
        }
        b.extend_from_slice(&[0u8; 24]); // pre_defined
        b.extend_from_slice(&next_track_id.to_be_bytes());
    });
}

fn write_trak(buf: &mut Vec<u8>, track: &Fmp4TrackConfig) {
    let (is_audio, width, height) = match &track.codec {
        Fmp4TrackCodec::H264 { width, height, .. }
        | Fmp4TrackCodec::H265 { width, height, .. }
        | Fmp4TrackCodec::Av1 { width, height, .. } => (false, *width, *height),
        Fmp4TrackCodec::Aac { .. } => (true, 0, 0),
    };

    write_box(buf, b"trak", |b| {
        // tkhd (flags = enabled | in_movie | in_preview = 0x000007)
        write_full_box(b, b"tkhd", 0, 0x00_0007, |b| {
            b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
            b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
            b.extend_from_slice(&track.track_id.to_be_bytes());
            b.extend_from_slice(&0u32.to_be_bytes()); // reserved
            b.extend_from_slice(&0u32.to_be_bytes()); // duration
            b.extend_from_slice(&[0u8; 8]); // reserved
            b.extend_from_slice(&0i16.to_be_bytes()); // layer
            b.extend_from_slice(&0i16.to_be_bytes()); // alternate_group
            let volume: u16 = if is_audio { 0x0100 } else { 0x0000 };
            b.extend_from_slice(&volume.to_be_bytes());
            b.extend_from_slice(&0u16.to_be_bytes()); // reserved
            for m in UNITY_MATRIX {
                b.extend_from_slice(&m.to_be_bytes());
            }
            b.extend_from_slice(&(width.min(u16::MAX as u32) << 16).to_be_bytes());
            b.extend_from_slice(&(height.min(u16::MAX as u32) << 16).to_be_bytes());
        });

        write_box(b, b"mdia", |b| {
            // mdhd (ISO-639-2/T "und" = 0x55C4)
            write_full_box(b, b"mdhd", 0, 0, |b| {
                b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
                b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
                b.extend_from_slice(&track.timescale.max(1).to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes()); // duration
                b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = "und"
                b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
            });

            // hdlr
            write_full_box(b, b"hdlr", 0, 0, |b| {
                b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
                if is_audio {
                    b.extend_from_slice(b"soun");
                    b.extend_from_slice(&[0u8; 12]);
                    b.extend_from_slice(b"SoundHandler\0");
                } else {
                    b.extend_from_slice(b"vide");
                    b.extend_from_slice(&[0u8; 12]);
                    b.extend_from_slice(b"VideoHandler\0");
                }
            });

            // minf
            write_box(b, b"minf", |b| {
                if is_audio {
                    write_full_box(b, b"smhd", 0, 0, |b| {
                        b.extend_from_slice(&[0u8; 4]); // balance + reserved
                    });
                } else {
                    write_full_box(b, b"vmhd", 0, 0x00_0001, |b| {
                        b.extend_from_slice(&[0u8; 8]); // graphicsmode + opcolor
                    });
                }

                write_box(b, b"dinf", |b| {
                    write_full_box(b, b"dref", 0, 0, |b| {
                        b.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
                        write_full_box(b, b"url ", 0, 0x00_0001, |_| {});
                    });
                });

                write_box(b, b"stbl", |b| {
                    write_full_box(b, b"stsd", 0, 0, |b| {
                        b.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
                        match &track.codec {
                            Fmp4TrackCodec::H264 {
                                width,
                                height,
                                avcc,
                            } => write_visual_sample_entry(
                                b, b"avc1", *width, *height, b"avcC", avcc,
                            ),
                            Fmp4TrackCodec::H265 {
                                width,
                                height,
                                hvcc,
                            } => write_visual_sample_entry(
                                b, b"hvc1", *width, *height, b"hvcC", hvcc,
                            ),
                            Fmp4TrackCodec::Av1 {
                                width,
                                height,
                                av1c,
                            } => write_visual_sample_entry(
                                b, b"av01", *width, *height, b"av1C", av1c,
                            ),
                            Fmp4TrackCodec::Aac {
                                sample_rate,
                                channels,
                                asc,
                            } => write_audio_sample_entry(
                                b,
                                track.track_id,
                                *sample_rate,
                                *channels,
                                asc,
                            ),
                        }
                    });

                    // Empty sample tables mandatory in fragmented MP4 init segment
                    write_full_box(b, b"stts", 0, 0, |b| {
                        b.extend_from_slice(&0u32.to_be_bytes())
                    });
                    write_full_box(b, b"stsc", 0, 0, |b| {
                        b.extend_from_slice(&0u32.to_be_bytes())
                    });
                    write_full_box(b, b"stsz", 0, 0, |b| b.extend_from_slice(&[0u8; 8]));
                    write_full_box(b, b"stco", 0, 0, |b| {
                        b.extend_from_slice(&0u32.to_be_bytes())
                    });
                });
            });
        });
    });
}

fn write_visual_sample_entry(
    buf: &mut Vec<u8>,
    entry_fourcc: &[u8; 4],
    width: u32,
    height: u32,
    config_fourcc: &[u8; 4],
    config_bytes: &[u8],
) {
    write_box(buf, entry_fourcc, |b| {
        b.extend_from_slice(&[0u8; 6]); // reserved
        b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index = 1
        b.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
        b.extend_from_slice(&(width.min(u16::MAX as u32) as u16).to_be_bytes());
        b.extend_from_slice(&(height.min(u16::MAX as u32) as u16).to_be_bytes());
        b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution = 72 dpi
        b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution = 72 dpi
        b.extend_from_slice(&0u32.to_be_bytes()); // reserved
        b.extend_from_slice(&1u16.to_be_bytes()); // frame_count = 1
        b.extend_from_slice(&[0u8; 32]); // compressorname
        b.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
        b.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1

        write_box(b, config_fourcc, |b| b.extend_from_slice(config_bytes));
        write_box(b, b"pasp", |b| {
            b.extend_from_slice(&1u32.to_be_bytes()); // hSpacing
            b.extend_from_slice(&1u32.to_be_bytes()); // vSpacing
        });
    });
}

fn write_audio_sample_entry(
    buf: &mut Vec<u8>,
    track_id: u32,
    sample_rate: u32,
    channels: u8,
    asc: &[u8],
) {
    write_box(buf, b"mp4a", |b| {
        b.extend_from_slice(&[0u8; 6]); // reserved
        b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index = 1
        b.extend_from_slice(&[0u8; 8]); // reserved (version 0)
        b.extend_from_slice(&u16::from(channels.max(1)).to_be_bytes());
        b.extend_from_slice(&16u16.to_be_bytes()); // samplesize = 16
        b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
        b.extend_from_slice(&0u16.to_be_bytes()); // reserved
        let sr_fixed = if sample_rate <= u16::MAX as u32 {
            sample_rate << 16
        } else {
            0
        };
        b.extend_from_slice(&sr_fixed.to_be_bytes());

        write_esds(b, track_id, asc);
    });
}

fn descr_len_size(len: usize) -> usize {
    if len < (1 << 7) {
        1
    } else if len < (1 << 14) {
        2
    } else if len < (1 << 21) {
        3
    } else {
        4
    }
}

fn push_descr_hdr(buf: &mut Vec<u8>, tag: u8, len: usize) {
    buf.push(tag);
    let n = descr_len_size(len);
    for i in (1..n).rev() {
        buf.push(0x80 | (((len >> (i * 7)) & 0x7F) as u8));
    }
    buf.push((len & 0x7F) as u8);
}

fn write_esds(buf: &mut Vec<u8>, track_id: u32, asc: &[u8]) {
    write_full_box(buf, b"esds", 0, 0, |b| {
        let dec_spec_len = if asc.is_empty() {
            0
        } else {
            1 + descr_len_size(asc.len()) + asc.len()
        };
        let dec_cfg_payload_len = 13 + dec_spec_len;
        let dec_cfg_total_len = 1 + descr_len_size(dec_cfg_payload_len) + dec_cfg_payload_len;
        let sl_cfg_total_len = 3; // [0x06, 0x01, 0x02]
        let es_payload_len = 3 + dec_cfg_total_len + sl_cfg_total_len;

        // ES_Descriptor (tag = 0x03)
        push_descr_hdr(b, 0x03, es_payload_len);
        b.extend_from_slice(&(track_id.max(1) as u16).to_be_bytes());
        b.push(0x00); // flags = 0

        // DecoderConfigDescriptor (tag = 0x04)
        push_descr_hdr(b, 0x04, dec_cfg_payload_len);
        b.push(0x40); // objectTypeIndication = Audio ISO/IEC 14496-3 (MPEG-4 AAC)
        b.push(0x15); // streamType = 0x05 (AudioStream) << 2 | reserved (1)
        b.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
        b.extend_from_slice(&0u32.to_be_bytes()); // maxBitrate
        b.extend_from_slice(&0u32.to_be_bytes()); // avgBitrate

        // DecoderSpecificInfo (tag = 0x05)
        if !asc.is_empty() {
            push_descr_hdr(b, 0x05, asc.len());
            b.extend_from_slice(asc);
        }

        // SLConfigDescriptor (tag = 0x06, predefined = 2)
        b.extend_from_slice(&[0x06, 0x01, 0x02]);
    });
}

fn write_trex(buf: &mut Vec<u8>, track_id: u32) {
    write_full_box(buf, b"trex", 0, 0, |b| {
        b.extend_from_slice(&track_id.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index = 1
        b.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
        b.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
        b.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    });
}
