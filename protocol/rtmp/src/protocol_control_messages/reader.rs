use {
    super::errors::ProtocolControlMessageReaderError,
    crate::messages::define::SetPeerBandwidthProperties,
    bytes::Buf,
};

pub struct ProtocolControlMessageReader<'a> {
    data: &'a [u8],
}

impl<'a> ProtocolControlMessageReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    pub fn read_set_chunk_size(&mut self) -> Result<u32, ProtocolControlMessageReaderError> {
        Ok(self.data.try_get_u32()?)
    }

    pub fn read_abort_message(&mut self) -> Result<u32, ProtocolControlMessageReaderError> {
        Ok(self.data.try_get_u32()?)
    }

    pub fn read_acknowledgement(&mut self) -> Result<u32, ProtocolControlMessageReaderError> {
        Ok(self.data.try_get_u32()?)
    }

    pub fn read_window_acknowledgement_size(
        &mut self,
    ) -> Result<u32, ProtocolControlMessageReaderError> {
        Ok(self.data.try_get_u32()?)
    }

    pub fn read_set_peer_bandwidth(
        &mut self,
    ) -> Result<SetPeerBandwidthProperties, ProtocolControlMessageReaderError> {
        let window_size = self.data.try_get_u32()?;
        let limit_type = self.data.try_get_u8()?;

        Ok(SetPeerBandwidthProperties::new(window_size, limit_type))
    }
}
