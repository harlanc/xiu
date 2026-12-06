# `xfmp4`

Stateless pure-Rust ISO BMFF / CMAF (`fMP4`) muxing primitives for HLS and LL-HLS:

- `write_init_segment`: builds `ftyp` + `moov` (`avc1` + `avcC`, `hvc1` + `hvcC`, `av01` + `av1C`, `mp4a` + `esds`, `mvex`/`trex`).
- `write_media_part`: builds `moof` (`mfhd` + `traf` with `default-base-is-moof`, 64-bit `tfdt` v1, signed CTS `trun` v1) + `mdat` with single-pass `O(1)` offset calculation so multiple partial segments concatenate directly into full CMAF segments with zero byte modifications.
