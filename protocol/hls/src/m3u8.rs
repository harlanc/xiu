use super::{errors::MediaError, ts::Ts};
use crate::config::HlsRemuxerConfig;
use aws_sdk_s3::Client as S3Client;
use bytes::BytesMut;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Segment {
    pub duration_ms: i64,
    pub discontinuity: bool,
    pub name: String,
    pub path: String,
    pub is_eof: bool,
}

pub struct M3u8 {
    version: u16,
    sequence_no: u64,
    discontinuity_sequence_no: u64,
    target_duration_ms: i64,
    live_ts_count: usize,
    pub segments: VecDeque<Segment>,
    m3u8_folder: PathBuf,
    live_m3u8_name: String,
    ts_handler: Ts,
    need_record: bool,
    /// Segment entries of the VOD playlist. The header is written when the recording ends, because
    /// EXT-X-TARGETDURATION depends on the longest segment.
    vod_m3u8_content: String,
    vod_m3u8_name: String,
    prefix: Option<String>,
}

impl M3u8 {
    pub fn new(
        target_duration_secs: i64,
        app_name: &str,
        stream_name: &str,
        hls_config: &HlsRemuxerConfig,
        s3_client: Option<S3Client>,
    ) -> Result<Self, MediaError> {
        let base_path = hls_config.path.as_deref().unwrap_or("./");
        let m3u8_folder = Path::new(base_path).join(app_name).join(stream_name);
        fs::create_dir_all(&m3u8_folder)?;

        let live_m3u8_name = format!("{stream_name}.m3u8");
        let need_record = hls_config.need_record;
        let live_ts_count = hls_config.live_ts_count.unwrap_or(6).max(2);
        let vod_m3u8_name = if need_record {
            format!("vod_{stream_name}.m3u8")
        } else {
            String::new()
        };

        let s3_bucket = hls_config.s3.as_ref().map(|c| c.bucket.clone());
        let s3_prefix = match hls_config.s3.as_ref().and_then(|c| c.prefix.as_deref()) {
            Some(p) if !p.is_empty() => {
                format!("{}/{}/{}", p.trim_matches('/'), app_name, stream_name)
            }
            _ => format!("{app_name}/{stream_name}"),
        };

        let prefix = hls_config
            .prefix
            .as_deref()
            .map(|p| format!("{}/{}/{}/", p.trim_end_matches('/'), app_name, stream_name));

        let target_duration_ms = target_duration_secs.max(1) * 1_000;
        Ok(Self {
            version: 3,
            sequence_no: 0,
            discontinuity_sequence_no: 0,
            target_duration_ms,
            live_ts_count,
            segments: VecDeque::new(),
            ts_handler: Ts::new(m3u8_folder.clone(), s3_client, s3_bucket, s3_prefix)?,
            m3u8_folder,
            live_m3u8_name,
            need_record,
            vod_m3u8_content: String::new(),
            vod_m3u8_name,
            prefix,
        })
    }

    pub async fn add_segment(
        &mut self,
        duration_ms: i64,
        discontinuity: bool,
        is_eof: bool,
        ts_data: BytesMut,
    ) -> Result<String, MediaError> {
        if self.segments.len() >= self.live_ts_count {
            if let Some(evicted) = self.segments.pop_front() {
                if !self.need_record {
                    self.ts_handler.delete(&evicted.path).await;
                }
                self.sequence_no += 1;
                if evicted.discontinuity {
                    self.discontinuity_sequence_no += 1;
                }
            }
        }
        self.target_duration_ms = self.target_duration_ms.max(duration_ms);
        let (ts_name, ts_path) = self.ts_handler.write(ts_data).await?;
        let display_name = match &self.prefix {
            Some(p) => format!("{p}{ts_name}"),
            None => ts_name,
        };
        let segment = Segment {
            duration_ms,
            discontinuity,
            name: display_name,
            path: ts_path.clone(),
            is_eof,
        };

        if self.need_record {
            self.update_vod_m3u8(&segment);
        }
        self.segments.push_back(segment);
        Ok(ts_path)
    }

    pub async fn clear(&mut self) -> Result<(), MediaError> {
        if self.need_record && !self.segments.is_empty() {
            fs::create_dir_all(&self.m3u8_folder)?;
            let vod_path = self.m3u8_folder.join(&self.vod_m3u8_name);
            let mut content = self.generate_m3u8_header(true);
            content.push_str(&self.vod_m3u8_content);
            content.push_str("#EXT-X-ENDLIST\n");
            let mut f = File::create(&vod_path)?;
            f.write_all(content.as_bytes())?;
        } else {
            for segment in &self.segments {
                self.ts_handler.delete(&segment.path).await;
            }
        }
        let live_path = self.m3u8_folder.join(&self.live_m3u8_name);
        let _ = fs::remove_file(live_path);
        if !self.need_record {
            let _ = fs::remove_dir(&self.m3u8_folder);
        }
        Ok(())
    }

    fn generate_m3u8_header(&self, is_vod: bool) -> String {
        let target_secs = ((self.target_duration_ms + 999) / 1_000).max(1);
        let mut hdr = format!(
            "#EXTM3U\n#EXT-X-VERSION:{}\n#EXT-X-TARGETDURATION:{}\n",
            self.version, target_secs
        );
        if is_vod {
            hdr.push_str(
                "#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-ALLOW-CACHE:YES\n",
            );
        } else {
            hdr.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", self.sequence_no));
            if self.discontinuity_sequence_no > 0 {
                hdr.push_str(&format!(
                    "#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
                    self.discontinuity_sequence_no
                ));
            }
        }
        hdr
    }

    pub fn refresh_playlist(&mut self) -> Result<String, MediaError> {
        let mut content = self.generate_m3u8_header(false);
        for segment in &self.segments {
            if segment.discontinuity {
                content.push_str("#EXT-X-DISCONTINUITY\n");
            }
            content.push_str(&format!(
                "#EXTINF:{:.3},\n{}\n",
                segment.duration_ms as f64 / 1000.0,
                segment.name
            ));
            if segment.is_eof {
                content.push_str("#EXT-X-ENDLIST\n");
                break;
            }
        }

        fs::create_dir_all(&self.m3u8_folder)?;
        let final_path = self.m3u8_folder.join(&self.live_m3u8_name);
        let tmp_path = self
            .m3u8_folder
            .join(format!(".{}.tmp", self.live_m3u8_name));
        {
            let mut f = File::create(&tmp_path)?;
            f.write_all(content.as_bytes())?;
        }
        fs::rename(&tmp_path, &final_path)?;
        Ok(content)
    }

    fn update_vod_m3u8(&mut self, segment: &Segment) {
        if segment.discontinuity {
            self.vod_m3u8_content.push_str("#EXT-X-DISCONTINUITY\n");
        }
        self.vod_m3u8_content.push_str(&format!(
            "#EXTINF:{:.3},\n{}\n",
            segment.duration_ms as f64 / 1000.0,
            segment.name
        ));
    }
}
