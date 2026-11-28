use super::errors::MediaError;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::ObjectCannedAcl;
use aws_sdk_s3::Client as S3Client;
use bytes::BytesMut;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

pub struct Ts {
    ts_number: u32,
    live_dir: PathBuf,
    s3_client: Option<S3Client>,
    s3_bucket: Option<String>,
    s3_prefix: String,
}

impl Ts {
    pub fn new(
        live_dir: PathBuf,
        s3_client: Option<S3Client>,
        s3_bucket: Option<String>,
        s3_prefix: String,
    ) -> Result<Self, MediaError> {
        fs::create_dir_all(&live_dir)?;
        Ok(Self {
            ts_number: 0,
            live_dir,
            s3_client,
            s3_bucket,
            s3_prefix,
        })
    }

    pub async fn write(&mut self, data: BytesMut) -> Result<(String, String), MediaError> {
        let ts_file_name = format!("{}.ts", self.ts_number);
        self.ts_number += 1;

        if let (Some(client), Some(bucket)) = (&self.s3_client, &self.s3_bucket) {
            let body = ByteStream::from(data.to_vec());
            let key = format!("{}/{}", self.s3_prefix.trim_end_matches('/'), ts_file_name);
            client
                .put_object()
                .bucket(bucket)
                .key(&key)
                .acl(ObjectCannedAcl::PublicRead)
                .body(body)
                .send()
                .await
                .map_err(|e| {
                    MediaError::Io(std::io::Error::other(format!("S3 upload failed: {e}")))
                })?;
            Ok((ts_file_name, key))
        } else {
            fs::create_dir_all(&self.live_dir)?;
            let final_path = self.live_dir.join(&ts_file_name);
            let tmp_path = self.live_dir.join(format!(".{ts_file_name}.tmp"));
            {
                let mut f = File::create(&tmp_path)?;
                f.write_all(&data)?;
            }
            fs::rename(&tmp_path, &final_path)?;
            Ok((ts_file_name, final_path.to_string_lossy().into_owned()))
        }
    }

    pub async fn delete(&mut self, ts_file_path: &str) {
        if let (Some(client), Some(bucket)) = (&self.s3_client, &self.s3_bucket) {
            let _ = client
                .delete_object()
                .bucket(bucket)
                .key(ts_file_path)
                .send()
                .await;
        } else {
            let _ = fs::remove_file(ts_file_path);
        }
    }
}
