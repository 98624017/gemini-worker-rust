use std::fmt::{Display, Formatter};

use anyhow::Result;
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Body, StatusCode};
use time::OffsetDateTime;
use url::Url;

use crate::config::{Config, ObjectStorageConfig};

use super::{
    UploadResult, build_bucket_object_key, can_use_unsigned_r2_payload, oss, random_hex,
    sign_r2_put_headers,
};

#[derive(Debug)]
pub(crate) struct BucketPutStatusError {
    pub(crate) status: StatusCode,
    provider: &'static str,
    body: String,
}

impl Display for BucketPutStatusError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} put object failed: status {}",
            self.provider, self.status
        )?;
        if !self.body.trim().is_empty() {
            write!(f, ": {}", self.body.trim())?;
        }
        Ok(())
    }
}

impl std::error::Error for BucketPutStatusError {}

pub(super) struct BucketPut<'a> {
    config: &'a Config,
    object_url: Url,
    signing_path: String,
    public_url: String,
    now: OffsetDateTime,
}

impl<'a> BucketPut<'a> {
    pub(super) fn new(config: &'a Config, mime_type: &str) -> Result<Self> {
        let now = OffsetDateTime::now_utc();
        let (object_url, signing_path, public_url) = match &config.object_storage {
            ObjectStorageConfig::R2 => {
                let endpoint = Url::parse(&config.r2_endpoint)?;
                let key = build_bucket_object_key(
                    &config.r2_object_prefix,
                    mime_type,
                    now,
                    random_hex(4),
                );
                let (object_url, canonical_uri) =
                    build_r2_object_url(endpoint, &config.r2_bucket, &key);
                let public_url = format!(
                    "{}/{}",
                    config.r2_public_base_url.trim_end_matches('/'),
                    key
                );
                (object_url, canonical_uri, public_url)
            }
            ObjectStorageConfig::Oss(oss) => {
                let key =
                    build_bucket_object_key(&oss.object_prefix, mime_type, now, random_hex(4));
                let object_path = encode_oss_object_path(&key);
                let mut object_url = oss.endpoint.clone();
                object_url.set_path(&object_path);
                let public_url = format!("{}{}", oss.public_base_url, object_path);
                (object_url, object_path, public_url)
            }
        };
        Ok(Self {
            config,
            object_url,
            signing_path,
            public_url,
            now,
        })
    }

    pub(super) fn uses_unsigned_payload(&self) -> bool {
        matches!(self.config.object_storage, ObjectStorageConfig::Oss(_))
            || can_use_unsigned_r2_payload(&self.object_url, self.config)
    }

    pub(super) async fn send(
        self,
        client: &reqwest::Client,
        mime_type: &str,
        payload_hash: String,
        content_length: u64,
        body: Body,
    ) -> Result<UploadResult> {
        let request = client
            .put(self.object_url.clone())
            .header(CONTENT_TYPE, mime_type)
            .header(CONTENT_LENGTH, content_length.to_string());
        let request = match &self.config.object_storage {
            ObjectStorageConfig::R2 => {
                let signed = sign_r2_put_headers(
                    &self.object_url,
                    &self.signing_path,
                    mime_type,
                    payload_hash,
                    &self.config.r2_access_key_id,
                    &self.config.r2_secret_access_key,
                    self.now,
                )?;
                request
                    .header("X-Amz-Content-Sha256", signed.payload_hash)
                    .header("X-Amz-Date", signed.amz_date)
                    .header(AUTHORIZATION, signed.authorization)
            }
            ObjectStorageConfig::Oss(oss) => request.headers(oss::sign_put_headers(
                &oss.bucket,
                &self.signing_path,
                mime_type,
                &oss.region,
                &oss.access_key_id,
                &oss.access_key_secret,
                self.now,
            )?),
        };
        let response = request.body(body).send().await?;
        let status = response.status();
        let provider = self.config.bucket_provider();
        if !status.is_success() {
            // OSS 的签名错误响应可能回显签名数据。
            let body = if matches!(self.config.object_storage, ObjectStorageConfig::R2) {
                response.text().await.unwrap_or_default()
            } else {
                String::new()
            };
            return Err(BucketPutStatusError {
                status,
                provider,
                body,
            }
            .into());
        }

        Ok(UploadResult {
            url: self.public_url,
            provider: provider.to_owned(),
        })
    }
}

fn build_r2_object_url(mut endpoint: Url, bucket: &str, key: &str) -> (Url, String) {
    let bucket = bucket.trim();
    let key = key.trim().trim_start_matches('/');
    let plain_path = format!("/{bucket}/{key}");
    let canonical_uri = format!(
        "/{}/{}",
        url::form_urlencoded::byte_serialize(bucket.as_bytes()).collect::<String>(),
        key.split('/')
            .map(|part| url::form_urlencoded::byte_serialize(part.as_bytes()).collect::<String>())
            .collect::<Vec<_>>()
            .join("/")
    );
    endpoint.set_path(&(endpoint.path().trim_end_matches('/').to_string() + &plain_path));
    (endpoint, canonical_uri)
}

fn encode_oss_object_path(key: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut path = String::with_capacity(key.len() + 1);
    path.push('/');
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            path.push(char::from(byte));
        } else {
            path.push('%');
            path.push(char::from(HEX[usize::from(byte >> 4)]));
            path.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    path
}
