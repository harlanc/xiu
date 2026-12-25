use {
    super::{amf0_markers, errors::Amf0ReadErrorValue, Amf0ReadError, Amf0ValueType},
    bytes::Buf,
    indexmap::IndexMap,
};

pub struct Amf0Reader<'a> {
    data: &'a [u8],
}

impl<'a> Amf0Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    #[inline]
    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], Amf0ReadError> {
        if self.data.len() < len {
            return Err(Amf0ReadErrorValue::NotEnoughBytes.into());
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    pub fn read_all(&mut self) -> Result<Vec<Amf0ValueType>, Amf0ReadError> {
        let mut results = vec![];

        loop {
            let result = self.read_any()?;
            match result {
                Amf0ValueType::END => {
                    break;
                }
                _ => {
                    results.push(result);
                }
            }
        }
        Ok(results)
    }

    pub fn read_any(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        if self.data.is_empty() {
            return Ok(Amf0ValueType::END);
        }
        let markers = self.data.try_get_u8()?;

        if markers == amf0_markers::OBJECT_END {
            return Ok(Amf0ValueType::END);
        }

        match markers {
            amf0_markers::NUMBER => self.read_number(),
            amf0_markers::BOOLEAN => self.read_bool(),
            amf0_markers::STRING => self.read_string(),
            amf0_markers::OBJECT => self.read_object(),
            amf0_markers::NULL => self.read_null(),
            amf0_markers::UNDEFINED => Ok(Amf0ValueType::Undefined),
            amf0_markers::ECMA_ARRAY => self.read_ecma_array(),
            amf0_markers::LONG_STRING => self.read_long_string(),
            amf0_markers::STRICT_ARRAY => self.read_strict_array(),
            _ => Err(Amf0ReadErrorValue::UnknownMarker { marker: markers }.into()),
        }
    }

    pub fn read_with_type(&mut self, specified_marker: u8) -> Result<Amf0ValueType, Amf0ReadError> {
        let marker = self
            .data
            .first()
            .copied()
            .ok_or(Amf0ReadErrorValue::NotEnoughBytes)?;

        if marker != specified_marker {
            return Err(Amf0ReadErrorValue::WrongType.into());
        }

        self.read_any()
    }

    pub fn read_number(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        let number = self.data.try_get_f64()?;
        Ok(Amf0ValueType::Number(number))
    }

    pub fn read_bool(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        let value = self.data.try_get_u8()?;

        match value {
            1 => Ok(Amf0ValueType::Boolean(true)),
            _ => Ok(Amf0ValueType::Boolean(false)),
        }
    }

    pub fn read_raw_string(&mut self) -> Result<String, Amf0ReadError> {
        let l = self.data.try_get_u16()? as usize;
        let bytes = self.read_slice(l)?;
        Ok(std::str::from_utf8(bytes)?.to_owned())
    }

    pub fn read_string(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        let raw_string = self.read_raw_string()?;
        Ok(Amf0ValueType::UTF8String(raw_string))
    }

    pub fn read_null(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        Ok(Amf0ValueType::Null)
    }

    pub fn is_read_object_eof(&mut self) -> Result<bool, Amf0ReadError> {
        if self.data.len() < 3 {
            return Err(Amf0ReadErrorValue::NotEnoughBytes.into());
        }
        if self
            .data
            .starts_with(&[0x00, 0x00, amf0_markers::OBJECT_END])
        {
            self.data.advance(3);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn read_object(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        let mut properties = IndexMap::new();

        loop {
            if self.is_read_object_eof()? {
                break;
            }

            let key = self.read_raw_string()?;
            if self.data.is_empty() {
                return Err(Amf0ReadErrorValue::NotEnoughBytes.into());
            }
            let val = self.read_any()?;

            properties.insert(key, val);
        }

        Ok(Amf0ValueType::Object(properties))
    }

    pub fn read_ecma_array(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        let len = self.data.try_get_u32()?;

        let mut properties = IndexMap::new();

        // Do not rely on declared length to terminate: some encoders emit 0 and terminate via 00 00 09.
        while !self.is_read_object_eof()? {
            let key = self.read_raw_string()?;
            if self.data.is_empty() {
                return Err(Amf0ReadErrorValue::NotEnoughBytes.into());
            }
            let val = self.read_any()?;
            properties.insert(key, val);
        }

        if len != properties.len() as u32 {
            tracing::warn!("the ecma array length is not correct!");
        }

        Ok(Amf0ValueType::Object(properties))
    }

    pub fn read_long_string(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        let l = self.data.try_get_u32()? as usize;
        let buff = self.read_slice(l)?;
        Ok(Amf0ValueType::LongUTF8String(
            std::str::from_utf8(buff)?.to_owned(),
        ))
    }

    pub fn read_strict_array(&mut self) -> Result<Amf0ValueType, Amf0ReadError> {
        let l = self.data.try_get_u32()? as usize;
        // Every AMF0 element requires at least a 1-byte marker; reject impossible counts upfront.
        if self.data.len() < l {
            return Err(Amf0ReadErrorValue::NotEnoughBytes.into());
        }

        let mut properties = Vec::with_capacity(l);

        for _ in 0..l {
            if self.data.is_empty() {
                return Err(Amf0ReadErrorValue::NotEnoughBytes.into());
            }
            let val = self.read_any()?;
            properties.push(val);
        }

        Ok(Amf0ValueType::StrictArray(properties))
    }
}

#[cfg(test)]
mod tests {
    use super::amf0_markers;
    use super::Amf0Reader;
    use super::Amf0ValueType;
    use crate::amf0::amf0_writer::Amf0Writer;
    use crate::amf0::errors::Amf0ReadErrorValue;
    use bytes::Buf;
    use indexmap::IndexMap;

    #[test]
    fn test_f64_big_endian_roundtrip() {
        let sample = 12345.6789_f64;
        let buf = sample.to_be_bytes();
        assert_eq!(sample, (&buf[..]).try_get_f64().unwrap());
    }

    #[test]
    fn test_amf_reader() {
        let data: [u8; 177] = [
            2, 0, 7, 99, 111, 110, 110, 101, 99, 116, 0, 63, 240, 0, 0, 0, 0, 0, 0, // body
            3, 0, 3, 97, 112, 112, 2, 0, 6, 104, 97, 114, 108, 97, 110, 0, 4, 116, 121, 112, 101,
            2, 0, 10, 110, 111, 110, 112, 114, 105, 118, 97, 116, 101, 0, 8, 102, 108, 97, 115,
            104, 86, 101, 114, 2, 0, 31, 70, 77, 76, 69, 47, 51, 46, 48, 32, 40, 99, 111, 109, 112,
            97, 116, 105, 98, 108, 101, 59, 32, 70, 77, 83, 99, 47, 49, 46, 48, 41, 0, 6, 115, 119,
            102, 85, 114, 108, 2, 0, 28, 114, 116, 109, 112, 58, 47, 47, 108, 111, 99, 97, 108,
            104, 111, 115, 116, 58, 49, 57, 51, 53, 47, 104, 97, 114, 108, 97, 110, 0, 5, 116, 99,
            85, 114, 108, 2, 0, 28, 114, 116, 109, 112, 58, 47, 47, 108, 111, 99, 97, 108, 104,
            111, 115, 116, 58, 49, 57, 51, 53, 47, 104, 97, 114, 108, 97, 110, 0, 0, 9,
        ];

        let mut amf_reader = Amf0Reader::new(&data);

        let command_name = amf_reader.read_with_type(amf0_markers::STRING).unwrap();
        assert_eq!(
            command_name,
            Amf0ValueType::UTF8String(String::from("connect"))
        );

        let transaction_id = amf_reader.read_with_type(amf0_markers::NUMBER).unwrap();
        assert_eq!(transaction_id, Amf0ValueType::Number(1.0));

        let command_obj_raw = amf_reader.read_with_type(amf0_markers::OBJECT).unwrap();
        let mut properties = IndexMap::new();
        properties.insert(
            String::from("app"),
            Amf0ValueType::UTF8String(String::from("harlan")),
        );
        properties.insert(
            String::from("type"),
            Amf0ValueType::UTF8String(String::from("nonprivate")),
        );
        properties.insert(
            String::from("flashVer"),
            Amf0ValueType::UTF8String(String::from("FMLE/3.0 (compatible; FMSc/1.0)")),
        );
        properties.insert(
            String::from("swfUrl"),
            Amf0ValueType::UTF8String(String::from("rtmp://localhost:1935/harlan")),
        );
        properties.insert(
            String::from("tcUrl"),
            Amf0ValueType::UTF8String(String::from("rtmp://localhost:1935/harlan")),
        );
        assert_eq!(command_obj_raw, Amf0ValueType::Object(properties));

        assert!(amf_reader.read_all().unwrap().is_empty());
    }

    fn bytes_to_i24(bytes: [u8; 3]) -> i32 {
        let sign_extend_mask = 0xff_ff << 23;
        let value = ((bytes[0] as i32) << 16) | ((bytes[1] as i32) << 8) | (bytes[2] as i32);

        if value & (1 << 23) != 0 {
            value | sign_extend_mask
        } else {
            value
        }
    }

    #[test]
    fn test_number() {
        let data: [u8; 3] = [0xFF, 0xFF, 0xF0];
        let mut slice = &data[..];
        let mut t: u32 = 0;
        for _ in 0..3 {
            let time = slice.try_get_u8().unwrap();
            t = (t << 8) + u32::from(time);
        }
        assert_eq!(t, 0xFF_FFF0);
        assert_eq!(bytes_to_i24(data), -16);
    }

    #[test]
    fn test_player_connect_reader() {
        let data: [u8; 170] = [
            0x02, 0x00, 0x07, 0x63, 0x6f, 0x6e, 0x6e, 0x65, 0x63, 0x74, 0x00, 0x3f, 0xf0, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x61, 0x70, 0x70, 0x02, 0x00, 0x04,
            0x6c, 0x69, 0x76, 0x65, 0x00, 0x05, 0x74, 0x63, 0x55, 0x72, 0x6c, 0x02, 0x00, 0x1a,
            0x72, 0x74, 0x6d, 0x70, 0x3a, 0x2f, 0x2f, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f,
            0x73, 0x74, 0x3a, 0x31, 0x39, 0x33, 0x35, 0x2f, 0x6c, 0x69, 0x76, 0x65, 0x00, 0x04,
            0x66, 0x70, 0x61, 0x64, 0x01, 0x00, 0x00, 0x0c, 0x63, 0x61, 0x70, 0x61, 0x62, 0x69,
            0x6c, 0x69, 0x74, 0x69, 0x65, 0x73, 0x00, 0x40, 0x2e, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x0b, 0x61, 0x75, 0x64, 0x69, 0x6f, 0x43, 0x6f, 0x64, 0x65, 0x63, 0x73,
            0x00, 0x40, 0xa8, 0xee, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x76, 0x69, 0x64,
            0x65, 0x6f, 0x43, 0x6f, 0x64, 0x65, 0x63, 0x73, 0x00, 0x40, 0x6f, 0x80, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x0d, 0x76, 0x69, 0x64, 0x65, 0x6f, 0x46, 0x75, 0x6e, 0x63,
            0x74, 0x69, 0x6f, 0x6e, 0x00, 0x3f, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x09,
        ];

        let mut amf_reader = Amf0Reader::new(&data);

        let command_name = amf_reader.read_with_type(amf0_markers::STRING).unwrap();
        assert_eq!(
            command_name,
            Amf0ValueType::UTF8String(String::from("connect"))
        );

        let transaction_id = amf_reader.read_with_type(amf0_markers::NUMBER).unwrap();
        assert_eq!(transaction_id, Amf0ValueType::Number(1.0));

        let command_obj_raw = amf_reader.read_with_type(amf0_markers::OBJECT).unwrap();

        let mut properties = IndexMap::new();
        properties.insert(String::from("audioCodecs"), Amf0ValueType::Number(3191.0));
        properties.insert(String::from("videoCodecs"), Amf0ValueType::Number(252.0));
        properties.insert(String::from("videoFunction"), Amf0ValueType::Number(1.0));
        properties.insert(
            String::from("tcUrl"),
            Amf0ValueType::UTF8String(String::from("rtmp://localhost:1935/live")),
        );
        properties.insert(
            String::from("app"),
            Amf0ValueType::UTF8String(String::from("live")),
        );
        properties.insert(String::from("fpad"), Amf0ValueType::Boolean(false));
        properties.insert(String::from("capabilities"), Amf0ValueType::Number(15.0));

        assert_eq!(command_obj_raw, Amf0ValueType::Object(properties));
    }

    #[test]
    fn test_strict_array() {
        let data: [u8; 23] = [
            0x0a, // STRICT_ARRAY marker
            0x00, 0x00, 0x00, 0x03, // length = 3
            0x00, 0x40, 0x45, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, // NUMBER marker + 42.0 (1+8 bytes)
            0x02, 0x00, 0x05, 0x68, 0x65, 0x6c, 0x6c,
            0x6f, // STRING marker + "hello" (1+2+5 bytes)
            0x05, // NULL marker
        ];

        let mut amf_reader = Amf0Reader::new(&data);
        let strict_array = amf_reader.read_any().unwrap();

        let expected = vec![
            Amf0ValueType::Number(42.0),
            Amf0ValueType::UTF8String(String::from("hello")),
            Amf0ValueType::Null,
        ];

        assert_eq!(strict_array, Amf0ValueType::StrictArray(expected));
    }

    #[test]
    fn truncated_and_oversized_amf0_packets_never_panic() {
        // 1. STRING declaring 60_000 bytes with only 3 bytes in buffer
        let oversized_str = [amf0_markers::STRING, 0xEA, 0x60, b'a', b'b', b'c'];
        assert_eq!(
            Amf0Reader::new(&oversized_str)
                .read_any()
                .unwrap_err()
                .value,
            Amf0ReadErrorValue::NotEnoughBytes
        );

        // 2. LONG_STRING declaring u32::MAX (4 GB) bytes with only 2 bytes in buffer
        let oversized_long_str = [
            amf0_markers::LONG_STRING,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
            b'x',
            b'y',
        ];
        assert_eq!(
            Amf0Reader::new(&oversized_long_str)
                .read_any()
                .unwrap_err()
                .value,
            Amf0ReadErrorValue::NotEnoughBytes
        );

        // 3. STRICT_ARRAY declaring u32::MAX elements on a 5-byte slice (must not panic/OOM)
        let oversized_array = [amf0_markers::STRICT_ARRAY, 0xFF, 0xFF, 0xFF, 0xFF];
        assert_eq!(
            Amf0Reader::new(&oversized_array)
                .read_any()
                .unwrap_err()
                .value,
            Amf0ReadErrorValue::NotEnoughBytes
        );

        // 4. STRICT_ARRAY declaring 3 elements where first element consumes all remaining bytes
        let short_array = [
            amf0_markers::STRICT_ARRAY,
            0x00,
            0x00,
            0x00,
            0x03,
            amf0_markers::STRING,
            0x00,
            0x01,
            b'a',
        ];
        assert_eq!(
            Amf0Reader::new(&short_array).read_any().unwrap_err().value,
            Amf0ReadErrorValue::NotEnoughBytes
        );

        // 5. Truncated NUMBER (< 8 bytes), BOOLEAN (0 bytes), OBJECT (missing 00 00 09 EOF / missing value)
        assert_eq!(
            Amf0Reader::new(&[amf0_markers::NUMBER, 0x3F, 0xF0])
                .read_any()
                .unwrap_err()
                .value,
            Amf0ReadErrorValue::NotEnoughBytes
        );
        assert_eq!(
            Amf0Reader::new(&[amf0_markers::BOOLEAN])
                .read_any()
                .unwrap_err()
                .value,
            Amf0ReadErrorValue::NotEnoughBytes
        );
        assert_eq!(
            Amf0Reader::new(&[amf0_markers::OBJECT, 0x00, 0x03, b'a', b'p', b'p'])
                .read_any()
                .unwrap_err()
                .value,
            Amf0ReadErrorValue::NotEnoughBytes
        );
        assert_eq!(
            Amf0Reader::new(&[amf0_markers::ECMA_ARRAY, 0x00, 0x00])
                .read_any()
                .unwrap_err()
                .value,
            Amf0ReadErrorValue::NotEnoughBytes
        );

        // 6. Invalid UTF-8 string returns StringParseError without panic
        let bad_utf8 = [amf0_markers::STRING, 0x00, 0x02, 0xFF, 0xFE];
        assert!(matches!(
            Amf0Reader::new(&bad_utf8).read_any().unwrap_err().value,
            Amf0ReadErrorValue::StringParseError(_)
        ));

        // 7. read_with_type peeks without advancing on WrongType so fallback marker succeeds
        let mut r = Amf0Reader::new(&[amf0_markers::NULL]);
        assert_eq!(
            r.read_with_type(amf0_markers::OBJECT).unwrap_err().value,
            Amf0ReadErrorValue::WrongType
        );
        assert_eq!(
            r.read_with_type(amf0_markers::NULL).unwrap(),
            Amf0ValueType::Null
        );
        assert_eq!(
            r.read_with_type(amf0_markers::NULL).unwrap_err().value,
            Amf0ReadErrorValue::NotEnoughBytes
        );
    }

    #[test]
    fn amf0_writer_split_reuse_and_long_string_upgrade() {
        let mut writer = Amf0Writer::new();
        let big = "x".repeat(70_000);
        writer.write_string(&big).unwrap();
        let first = writer.extract_current_bytes();
        assert!(writer.is_empty());
        assert_eq!(first[0], amf0_markers::LONG_STRING);

        let mut reader = Amf0Reader::new(&first);
        assert_eq!(
            reader.read_any().unwrap(),
            Amf0ValueType::LongUTF8String(big)
        );

        // Reuse same Amf0Writer for subsequent small write
        writer.write_bool(&true).unwrap();
        let second = writer.extract_current_bytes();
        assert_eq!(
            Amf0Reader::new(&second).read_any().unwrap(),
            Amf0ValueType::Boolean(true)
        );
    }
}
