use {
    super::{
        define::{self, SchemaVersion},
        errors::{DigestError, DigestErrorValue},
    },
    bytes::BytesMut,
    hmac::{Hmac, Mac},
    sha2::Sha256,
};

pub struct DigestProcessor<'a> {
    data: &'a [u8],
    key: &'a [u8],
}

impl<'a> DigestProcessor<'a> {
    pub fn new(data: &'a [u8], key: &'a [u8]) -> Self {
        Self { data, key }
    }

    pub fn compute_hmac(
        key: &[u8],
        parts: &[&[u8]],
    ) -> Result<[u8; define::RTMP_DIGEST_LENGTH], DigestError> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| DigestError {
            value: DigestErrorValue::CannotGenerate,
        })?;
        for part in parts {
            mac.update(part);
        }
        let result = mac.finalize().into_bytes();
        <[u8; define::RTMP_DIGEST_LENGTH]>::try_from(result.as_slice()).map_err(|_| DigestError {
            value: DigestErrorValue::DigestLengthNotCorrect,
        })
    }

    pub fn find_offset(data: &[u8], version: SchemaVersion) -> Result<usize, DigestError> {
        if data.len() != define::RTMP_HANDSHAKE_SIZE {
            return Err(DigestError {
                value: DigestErrorValue::DigestLengthNotCorrect,
            });
        }

        let digest_offset = match version {
            SchemaVersion::Schema0 => {
                let sum = usize::from(data[772])
                    + usize::from(data[773])
                    + usize::from(data[774])
                    + usize::from(data[775]);
                (sum % 728) + 776
            }
            SchemaVersion::Schema1 => {
                let sum = usize::from(data[8])
                    + usize::from(data[9])
                    + usize::from(data[10])
                    + usize::from(data[11]);
                (sum % 728) + 12
            }
            SchemaVersion::Unknown => {
                return Err(DigestError {
                    value: DigestErrorValue::UnknowSchema,
                });
            }
        };

        Ok(digest_offset)
    }

    pub fn fill_digest_in_place(
        data: &mut [u8],
        key: &[u8],
        version: SchemaVersion,
    ) -> Result<[u8; define::RTMP_DIGEST_LENGTH], DigestError> {
        let offset = Self::find_offset(data, version)?;
        let computed = {
            let left = &data[..offset];
            let right = &data[offset + define::RTMP_DIGEST_LENGTH..];
            Self::compute_hmac(key, &[left, right])?
        };
        data[offset..offset + define::RTMP_DIGEST_LENGTH].copy_from_slice(&computed);
        Ok(computed)
    }

    /* return validated digest and schema version */
    pub fn read_digest(&self) -> Result<(BytesMut, SchemaVersion), DigestError> {
        if let Ok(digest) = self.generate_and_validate(SchemaVersion::Schema0) {
            return Ok((digest, SchemaVersion::Schema0));
        }

        let digest = self.generate_and_validate(SchemaVersion::Schema1)?;
        Ok((digest, SchemaVersion::Schema1))
    }

    pub fn generate_and_fill_digest(&self) -> Result<Vec<u8>, DigestError> {
        if self.data.len() != define::RTMP_HANDSHAKE_SIZE {
            return Err(DigestError {
                value: DigestErrorValue::DigestLengthNotCorrect,
            });
        }
        let mut result = self.data.to_vec();
        Self::fill_digest_in_place(&mut result, self.key, SchemaVersion::Schema0)?;
        Ok(result)
    }

    pub fn generate_digest(&self) -> Result<BytesMut, DigestError> {
        let offset = Self::find_offset(self.data, SchemaVersion::Schema0)?;
        let left = &self.data[..offset];
        let right = &self.data[offset + define::RTMP_DIGEST_LENGTH..];
        let digest = Self::compute_hmac(self.key, &[left, right])?;
        Ok(BytesMut::from(digest.as_slice()))
    }

    pub fn make_digest(&self, raw_message: &[u8]) -> Result<BytesMut, DigestError> {
        let digest = Self::compute_hmac(self.key, &[raw_message])?;
        Ok(BytesMut::from(digest.as_slice()))
    }

    fn generate_and_validate(&self, version: SchemaVersion) -> Result<BytesMut, DigestError> {
        let offset = Self::find_offset(self.data, version)?;
        let left = &self.data[..offset];
        let digest_data = &self.data[offset..offset + define::RTMP_DIGEST_LENGTH];
        let right = &self.data[offset + define::RTMP_DIGEST_LENGTH..];

        let computed_digest = Self::compute_hmac(self.key, &[left, right])?;
        if digest_data == computed_digest.as_slice() {
            return Ok(BytesMut::from(digest_data));
        }

        Err(DigestError {
            value: DigestErrorValue::CannotGenerate,
        })
    }
}
