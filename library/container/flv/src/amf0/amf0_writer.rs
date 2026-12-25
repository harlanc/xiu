use {
    super::{amf0_markers, errors::Amf0WriteErrorValue, Amf0ValueType, Amf0WriteError},
    bytes::{BufMut, BytesMut},
    indexmap::IndexMap,
};

#[derive(Default)]
pub struct Amf0Writer {
    buf: BytesMut,
}

impl Amf0Writer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
        }
    }

    pub fn write_anys(&mut self, values: &[Amf0ValueType]) -> Result<(), Amf0WriteError> {
        for val in values {
            self.write_any(val)?;
        }

        Ok(())
    }

    pub fn write_any(&mut self, value: &Amf0ValueType) -> Result<(), Amf0WriteError> {
        match *value {
            Amf0ValueType::Boolean(ref val) => self.write_bool(val),
            Amf0ValueType::Null => self.write_null(),
            Amf0ValueType::Undefined => self.write_undefined(),
            Amf0ValueType::Number(ref val) => self.write_number(val),
            Amf0ValueType::UTF8String(ref val) => self.write_string(val),
            Amf0ValueType::LongUTF8String(ref val) => self.write_long_string(val),
            Amf0ValueType::Object(ref val) => self.write_object(val),
            Amf0ValueType::EcmaArray(ref val) => self.write_eacm_array(val),
            Amf0ValueType::StrictArray(ref val) => self.write_strict_array(val),
            Amf0ValueType::END => Ok(()),
        }
    }

    pub fn write_number(&mut self, value: &f64) -> Result<(), Amf0WriteError> {
        self.buf.put_u8(amf0_markers::NUMBER);
        self.buf.put_f64(*value);
        Ok(())
    }

    pub fn write_bool(&mut self, value: &bool) -> Result<(), Amf0WriteError> {
        self.buf.put_u8(amf0_markers::BOOLEAN);
        self.buf.put_u8(u8::from(*value));
        Ok(())
    }

    pub fn write_string(&mut self, value: &str) -> Result<(), Amf0WriteError> {
        if value.len() > (u16::MAX as usize) {
            return self.write_long_string(value);
        }

        self.buf.put_u8(amf0_markers::STRING);
        self.buf.put_u16(value.len() as u16);
        self.buf.extend_from_slice(value.as_bytes());

        Ok(())
    }

    pub fn write_long_string(&mut self, value: &str) -> Result<(), Amf0WriteError> {
        if value.len() > (u32::MAX as usize) {
            return Err(Amf0WriteErrorValue::NormalStringTooLong.into());
        }
        self.buf.put_u8(amf0_markers::LONG_STRING);
        self.buf.put_u32(value.len() as u32);
        self.buf.extend_from_slice(value.as_bytes());
        Ok(())
    }

    pub fn write_null(&mut self) -> Result<(), Amf0WriteError> {
        self.buf.put_u8(amf0_markers::NULL);
        Ok(())
    }

    pub fn write_undefined(&mut self) -> Result<(), Amf0WriteError> {
        self.buf.put_u8(amf0_markers::UNDEFINED);
        Ok(())
    }

    pub fn write_strict_array(&mut self, items: &[Amf0ValueType]) -> Result<(), Amf0WriteError> {
        if items.len() > (u32::MAX as usize) {
            return Err(Amf0WriteErrorValue::NormalStringTooLong.into());
        }
        self.buf.put_u8(amf0_markers::STRICT_ARRAY);
        self.buf.put_u32(items.len() as u32);
        for item in items {
            self.write_any(item)?;
        }
        Ok(())
    }

    pub fn write_object_eof(&mut self) -> Result<(), Amf0WriteError> {
        self.buf.put_uint(u64::from(amf0_markers::OBJECT_END), 3);
        Ok(())
    }

    pub fn write_object(
        &mut self,
        properties: &IndexMap<String, Amf0ValueType>,
    ) -> Result<(), Amf0WriteError> {
        self.buf.put_u8(amf0_markers::OBJECT);

        for (key, value) in properties {
            if key.len() > (u16::MAX as usize) {
                return Err(Amf0WriteErrorValue::NormalStringTooLong.into());
            }
            self.buf.put_u16(key.len() as u16);
            self.buf.extend_from_slice(key.as_bytes());
            self.write_any(value)?;
        }

        self.write_object_eof()?;
        Ok(())
    }

    pub fn write_eacm_array(
        &mut self,
        properties: &IndexMap<String, Amf0ValueType>,
    ) -> Result<(), Amf0WriteError> {
        if properties.len() > (u32::MAX as usize) {
            return Err(Amf0WriteErrorValue::NormalStringTooLong.into());
        }
        self.buf.put_u8(amf0_markers::ECMA_ARRAY);
        self.buf.put_u32(properties.len() as u32);

        for (key, value) in properties {
            if key.len() > (u16::MAX as usize) {
                return Err(Amf0WriteErrorValue::NormalStringTooLong.into());
            }
            self.buf.put_u16(key.len() as u16);
            self.buf.extend_from_slice(key.as_bytes());
            self.write_any(value)?;
        }

        self.write_object_eof()?;
        Ok(())
    }

    pub fn extract_current_bytes(&mut self) -> BytesMut {
        self.buf.split()
    }

    pub fn get_current_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}
