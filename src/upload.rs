use std::fmt::{Display, Formatter};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use hmac::{Hmac, Mac};
use rand::Rng;
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, USER_AGENT};
use reqwest::multipart::{Form, Part};
use reqwest::{Body, StatusCode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;
use url::Url;

use crate::blob_runtime::{BlobHandle, BlobRuntime, BlobStorage};
use crate::config::Config;

type HmacSha256 = Hmac<Sha256>;

pub type BoxUploadFuture = Pin<Box<dyn Future<Output = Result<UploadResult>> + Send>>;

const UPLOAD_USER_AGENT: &str = "ComfyUI-Banana/1.0";
const BASE64_STREAM_INPUT_CHARS: usize = 32 * 1024;
const UNSIGNED_PAYLOAD_HASH: &str = "UNSIGNED-PAYLOAD";

#[derive(Clone)]
enum Base64Source {
    Shared(Arc<str>),
    Owned(Arc<String>),
}

impl std::ops::Deref for Base64Source {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Shared(value) => value,
            Self::Owned(value) => value.as_str(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageHostMode {
    Legacy,
    R2,
    R2ThenLegacy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadResult {
    pub url: String,
    pub provider: String,
}

#[derive(Debug)]
pub(crate) struct R2PutStatusError {
    pub(crate) status: StatusCode,
    body: String,
}

impl Display for R2PutStatusError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "r2 put object failed: status {}: {}",
            self.status,
            self.body.trim()
        )
    }
}

impl std::error::Error for R2PutStatusError {}

#[derive(Clone)]
pub struct Uploader {
    client: reqwest::Client,
    config: Config,
}

impl Uploader {
    pub fn new(client: reqwest::Client, config: Config) -> Self {
        Self { client, config }
    }

    pub async fn upload_image(&self, data: &[u8], mime_type: &str) -> Result<UploadResult> {
        self.upload_bytes(Bytes::copy_from_slice(data), mime_type)
            .await
    }

    pub(crate) async fn upload_bytes(&self, data: Bytes, mime_type: &str) -> Result<UploadResult> {
        match parse_image_host_mode(&self.config.image_host_mode)? {
            ImageHostMode::Legacy => self.upload_legacy_bytes(data, mime_type).await,
            ImageHostMode::R2 => self.upload_r2_bytes(data, mime_type).await,
            ImageHostMode::R2ThenLegacy => match self.upload_r2_bytes(data.clone(), mime_type).await
            {
                Ok(result) => Ok(result),
                Err(_) => self.upload_legacy_bytes(data, mime_type).await,
            },
        }
    }

    pub async fn upload_blob(
        &self,
        runtime: &BlobRuntime,
        blob: &BlobHandle,
        mime_type: &str,
    ) -> Result<UploadResult> {
        match parse_image_host_mode(&self.config.image_host_mode)? {
            ImageHostMode::Legacy => self.upload_legacy_blob(runtime, blob, mime_type).await,
            ImageHostMode::R2 => self.upload_r2_blob(runtime, blob, mime_type).await,
            ImageHostMode::R2ThenLegacy => {
                match self.upload_r2_blob(runtime, blob, mime_type).await {
                    Ok(result) => Ok(result),
                    Err(_) => self.upload_legacy_blob(runtime, blob, mime_type).await,
                }
            }
        }
    }

    pub async fn upload_inline_data_base64(
        &self,
        data_base64: Arc<str>,
        mime_type: &str,
    ) -> Result<UploadResult> {
        self.upload_base64(Base64Source::Shared(data_base64), mime_type)
            .await
    }

    pub(crate) async fn upload_shared_owned_base64(
        &self,
        data_base64: Arc<String>,
        mime_type: &str,
    ) -> Result<UploadResult> {
        self.upload_base64(Base64Source::Owned(data_base64), mime_type)
            .await
    }

    async fn upload_base64(
        &self,
        data_base64: Base64Source,
        mime_type: &str,
    ) -> Result<UploadResult> {
        match parse_image_host_mode(&self.config.image_host_mode)? {
            ImageHostMode::Legacy => self.upload_legacy_base64(data_base64, mime_type).await,
            ImageHostMode::R2 => self.upload_r2_base64(data_base64, mime_type).await,
            ImageHostMode::R2ThenLegacy => {
                match self.upload_r2_base64(data_base64.clone(), mime_type).await {
                    Ok(result) => Ok(result),
                    Err(_) => self.upload_legacy_base64(data_base64, mime_type).await,
                }
            }
        }
    }

    async fn upload_legacy_bytes(&self, data: Bytes, mime_type: &str) -> Result<UploadResult> {
        if let Ok(url) = self
            .upload_bytes_to_uguu(&self.config.legacy_uguu_upload_url, data.clone(), mime_type)
            .await
        {
            return Ok(UploadResult {
                url,
                provider: "legacy".to_string(),
            });
        }

        let url = self
            .upload_bytes_to_kefan(&self.config.legacy_kefan_upload_url, data, mime_type)
            .await?;
        Ok(UploadResult {
            url,
            provider: "legacy".to_string(),
        })
    }

    async fn upload_legacy_base64(
        &self,
        data_base64: Base64Source,
        mime_type: &str,
    ) -> Result<UploadResult> {
        if let Ok(url) = self
            .upload_base64_to_uguu(data_base64.clone(), mime_type)
            .await
        {
            return Ok(UploadResult {
                url,
                provider: "legacy".to_string(),
            });
        }

        let url = self.upload_base64_to_kefan(data_base64, mime_type).await?;
        Ok(UploadResult {
            url,
            provider: "legacy".to_string(),
        })
    }

    async fn upload_bytes_to_uguu(
        &self,
        target_url: &str,
        data: Bytes,
        mime_type: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct UguuResponse {
            success: bool,
            files: Vec<UguuFile>,
        }
        #[derive(Deserialize)]
        struct UguuFile {
            url: String,
        }

        let content_length = data.len() as u64;
        let part = Part::stream_with_length(Body::from(data), content_length)
            .file_name(format!("image{}", extension_from_mime(mime_type)))
            .mime_str(mime_type)?;
        let form = Form::new().part("files[]", part);
        let response = self
            .client
            .post(target_url)
            .header(reqwest::header::USER_AGENT, UPLOAD_USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json")
            .multipart(form)
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(anyhow!("uguu status {}: {}", status, body.trim()));
        }
        let parsed: UguuResponse = serde_json::from_str(&body)
            .map_err(|err| anyhow!("uguu invalid json: {err}: {}", body.trim()))?;
        if !parsed.success || parsed.files.is_empty() || parsed.files[0].url.trim().is_empty() {
            return Err(anyhow!("uguu upload failed: {}", body.trim()));
        }
        Ok(parsed.files[0].url.clone())
    }

    async fn upload_bytes_to_kefan(
        &self,
        target_url: &str,
        data: Bytes,
        mime_type: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct KefanResponse {
            success: bool,
            data: String,
        }

        let content_length = data.len() as u64;
        let part = Part::stream_with_length(Body::from(data), content_length)
            .file_name(format!("image{}", extension_from_mime(mime_type)))
            .mime_str(mime_type)?;
        let form = Form::new().part("file", part);
        let response = self
            .client
            .post(target_url)
            .header(reqwest::header::USER_AGENT, UPLOAD_USER_AGENT)
            .multipart(form)
            .send()
            .await?;
        let body = response.text().await?;
        let parsed: KefanResponse = serde_json::from_str(&body)
            .map_err(|err| anyhow!("kefan invalid json: {err}: {}", body.trim()))?;
        if !parsed.success || parsed.data.trim().is_empty() {
            return Err(anyhow!("kefan upload failed: {}", body.trim()));
        }
        Ok(parsed.data)
    }

    pub(crate) async fn upload_r2_bytes(
        &self,
        data: Bytes,
        mime_type: &str,
    ) -> Result<UploadResult> {
        let endpoint = Url::parse(&self.config.r2_endpoint)?;
        let now = OffsetDateTime::now_utc();
        let key = build_r2_object_key(
            &self.config.r2_object_prefix,
            mime_type,
            now,
            random_hex(4),
        );
        let (object_url, canonical_uri) =
            build_r2_object_url(&endpoint, &self.config.r2_bucket, &key)?;
        let payload_hash = if can_use_unsigned_r2_payload(&endpoint, &self.config) {
            UNSIGNED_PAYLOAD_HASH.to_string()
        } else {
            sha256_hex(&data)
        };
        let signed = sign_r2_put_headers(
            &endpoint,
            &canonical_uri,
            mime_type,
            payload_hash,
            &self.config.r2_access_key_id,
            &self.config.r2_secret_access_key,
            now,
        )?;
        let content_length = data.len() as u64;

        let response = self
            .client
            .put(object_url)
            .header(CONTENT_TYPE, mime_type)
            .header(CONTENT_LENGTH, content_length.to_string())
            .header("X-Amz-Content-Sha256", signed.payload_hash)
            .header("X-Amz-Date", signed.amz_date)
            .header(AUTHORIZATION, signed.authorization)
            .body(Body::from(data))
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(R2PutStatusError { status, body }.into());
        }

        Ok(UploadResult {
            url: format!(
                "{}/{}",
                self.config.r2_public_base_url.trim_end_matches('/'),
                key
            ),
            provider: "r2".to_string(),
        })
    }

    async fn upload_legacy_blob(
        &self,
        runtime: &BlobRuntime,
        blob: &BlobHandle,
        mime_type: &str,
    ) -> Result<UploadResult> {
        if let Ok(url) = self.upload_blob_to_uguu(runtime, blob, mime_type).await {
            return Ok(UploadResult {
                url,
                provider: "legacy".to_string(),
            });
        }

        let url = self.upload_blob_to_kefan(runtime, blob, mime_type).await?;
        Ok(UploadResult {
            url,
            provider: "legacy".to_string(),
        })
    }

    async fn upload_blob_to_uguu(
        &self,
        runtime: &BlobRuntime,
        blob: &BlobHandle,
        mime_type: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct UguuResponse {
            success: bool,
            files: Vec<UguuFile>,
        }
        #[derive(Deserialize)]
        struct UguuFile {
            url: String,
        }

        let response = self
            .send_streaming_multipart(
                runtime,
                blob,
                &self.config.legacy_uguu_upload_url,
                "files[]",
                mime_type,
                true,
            )
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(anyhow!("uguu status {}: {}", status, body.trim()));
        }
        let parsed: UguuResponse = serde_json::from_str(&body)
            .map_err(|err| anyhow!("uguu invalid json: {err}: {}", body.trim()))?;
        if !parsed.success || parsed.files.is_empty() || parsed.files[0].url.trim().is_empty() {
            return Err(anyhow!("uguu upload failed: {}", body.trim()));
        }
        Ok(parsed.files[0].url.clone())
    }

    async fn upload_base64_to_uguu(
        &self,
        data_base64: Base64Source,
        mime_type: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct UguuResponse {
            success: bool,
            files: Vec<UguuFile>,
        }
        #[derive(Deserialize)]
        struct UguuFile {
            url: String,
        }

        let (reader, decoded_len, stream_state) = prepare_base64_stream(data_base64)?;
        let response = self
            .send_streaming_multipart_reader(
                reader,
                decoded_len,
                &self.config.legacy_uguu_upload_url,
                "files[]",
                mime_type,
                true,
            )
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(anyhow!("uguu status {}: {}", status, body.trim()));
        }
        stream_state.verify_complete(decoded_len)?;
        let parsed: UguuResponse = serde_json::from_str(&body)
            .map_err(|err| anyhow!("uguu invalid json: {err}: {}", body.trim()))?;
        if !parsed.success || parsed.files.is_empty() || parsed.files[0].url.trim().is_empty() {
            return Err(anyhow!("uguu upload failed: {}", body.trim()));
        }
        Ok(parsed.files[0].url.clone())
    }

    async fn upload_blob_to_kefan(
        &self,
        runtime: &BlobRuntime,
        blob: &BlobHandle,
        mime_type: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct KefanResponse {
            success: bool,
            data: String,
        }

        let response = self
            .send_streaming_multipart(
                runtime,
                blob,
                &self.config.legacy_kefan_upload_url,
                "file",
                mime_type,
                false,
            )
            .await?;
        let body = response.text().await?;
        let parsed: KefanResponse = serde_json::from_str(&body)
            .map_err(|err| anyhow!("kefan invalid json: {err}: {}", body.trim()))?;
        if !parsed.success || parsed.data.trim().is_empty() {
            return Err(anyhow!("kefan upload failed: {}", body.trim()));
        }
        Ok(parsed.data)
    }

    async fn upload_base64_to_kefan(
        &self,
        data_base64: Base64Source,
        mime_type: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct KefanResponse {
            success: bool,
            data: String,
        }

        let (reader, decoded_len, stream_state) = prepare_base64_stream(data_base64)?;
        let response = self
            .send_streaming_multipart_reader(
                reader,
                decoded_len,
                &self.config.legacy_kefan_upload_url,
                "file",
                mime_type,
                false,
            )
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(anyhow!("kefan status {}: {}", status, body.trim()));
        }
        stream_state.verify_complete(decoded_len)?;
        let parsed: KefanResponse = serde_json::from_str(&body)
            .map_err(|err| anyhow!("kefan invalid json: {err}: {}", body.trim()))?;
        if !parsed.success || parsed.data.trim().is_empty() {
            return Err(anyhow!("kefan upload failed: {}", body.trim()));
        }
        Ok(parsed.data)
    }

    async fn send_streaming_multipart(
        &self,
        runtime: &BlobRuntime,
        blob: &BlobHandle,
        target_url: &str,
        field_name: &str,
        mime_type: &str,
        accept_json: bool,
    ) -> Result<reqwest::Response> {
        let reader = runtime.open_reader(blob).await?;
        self.send_streaming_multipart_reader(
            reader,
            blob.meta().size_bytes,
            target_url,
            field_name,
            mime_type,
            accept_json,
        )
        .await
    }

    async fn send_streaming_multipart_reader<R>(
        &self,
        reader: R,
        content_length: u64,
        target_url: &str,
        field_name: &str,
        mime_type: &str,
        accept_json: bool,
    ) -> Result<reqwest::Response>
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        let body = Body::wrap_stream(ReaderStream::new(reader));
        let part = Part::stream_with_length(body, content_length)
            .file_name(format!("image{}", extension_from_mime(mime_type)))
            .mime_str(mime_type)?;
        let form = Form::new().part(field_name.to_string(), part);

        let mut request = self
            .client
            .post(target_url)
            .header(USER_AGENT, UPLOAD_USER_AGENT)
            .multipart(form);
        if accept_json {
            request = request.header(reqwest::header::ACCEPT, "application/json");
        }
        Ok(request.send().await?)
    }

    async fn upload_r2_blob(
        &self,
        runtime: &BlobRuntime,
        blob: &BlobHandle,
        mime_type: &str,
    ) -> Result<UploadResult> {
        let endpoint = Url::parse(&self.config.r2_endpoint)?;
        let now = OffsetDateTime::now_utc();
        let key = build_r2_object_key(
            &self.config.r2_object_prefix,
            mime_type,
            now,
            random_hex(4),
        );
        let (object_url, canonical_uri) =
            build_r2_object_url(&endpoint, &self.config.r2_bucket, &key)?;
        let payload_hash = if can_use_unsigned_r2_payload(&endpoint, &self.config) {
            UNSIGNED_PAYLOAD_HASH.to_string()
        } else {
            sha256_hex_blob(blob, runtime).await?
        };
        let signed = sign_r2_put_headers(
            &endpoint,
            &canonical_uri,
            mime_type,
            payload_hash,
            &self.config.r2_access_key_id,
            &self.config.r2_secret_access_key,
            now,
        )?;

        let reader = runtime.open_reader(blob).await?;
        let response = put_object_stream(
            &self.client,
            object_url,
            signed.authorization,
            signed.amz_date,
            signed.payload_hash,
            mime_type,
            blob.meta().size_bytes,
            reader,
        )
        .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow!(
                "r2 put object failed: status {}: {}",
                status,
                body.trim()
            ));
        }

        Ok(UploadResult {
            url: format!(
                "{}/{}",
                self.config.r2_public_base_url.trim_end_matches('/'),
                key
            ),
            provider: "r2".to_string(),
        })
    }

    async fn upload_r2_base64(
        &self,
        data_base64: Base64Source,
        mime_type: &str,
    ) -> Result<UploadResult> {
        let endpoint = Url::parse(&self.config.r2_endpoint)?;
        let now = OffsetDateTime::now_utc();
        let key = build_r2_object_key(
            &self.config.r2_object_prefix,
            mime_type,
            now,
            random_hex(4),
        );
        let (object_url, canonical_uri) =
            build_r2_object_url(&endpoint, &self.config.r2_bucket, &key)?;

        let (reader, content_length, stream_state) = prepare_base64_stream(data_base64)?;
        let payload_hash = if can_use_unsigned_r2_payload(&endpoint, &self.config) {
            UNSIGNED_PAYLOAD_HASH.to_string()
        } else {
            sha256_hex_base64_with_first_chunk(
                reader.data_base64.as_ref(),
                reader.offset,
                &reader.pending,
            )?
        };
        let signed = sign_r2_put_headers(
            &endpoint,
            &canonical_uri,
            mime_type,
            payload_hash,
            &self.config.r2_access_key_id,
            &self.config.r2_secret_access_key,
            now,
        )?;

        let response = put_object_stream(
            &self.client,
            object_url,
            signed.authorization,
            signed.amz_date,
            signed.payload_hash,
            mime_type,
            content_length,
            reader,
        )
        .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow!(
                "r2 put object failed: status {}: {}",
                status,
                body.trim()
            ));
        }
        stream_state.verify_complete(content_length)?;

        Ok(UploadResult {
            url: format!(
                "{}/{}",
                self.config.r2_public_base_url.trim_end_matches('/'),
                key
            ),
            provider: "r2".to_string(),
        })
    }
}

pub async fn upload_image_with_mode<R2, Legacy>(
    mode: ImageHostMode,
    data: &[u8],
    mime_type: &str,
    r2_uploader: &R2,
    legacy_uploader: &Legacy,
) -> Result<UploadResult>
where
    R2: Fn(Vec<u8>, String) -> BoxUploadFuture + Sync,
    Legacy: Fn(Vec<u8>, String) -> BoxUploadFuture + Sync,
{
    match mode {
        ImageHostMode::Legacy => legacy_uploader(data.to_vec(), mime_type.to_string()).await,
        ImageHostMode::R2 => r2_uploader(data.to_vec(), mime_type.to_string()).await,
        ImageHostMode::R2ThenLegacy => {
            let owned_data = data.to_vec();
            let owned_mime = mime_type.to_string();
            match r2_uploader(owned_data.clone(), owned_mime.clone()).await {
                Ok(result) => Ok(result),
                Err(_) => legacy_uploader(owned_data, owned_mime).await,
            }
        }
    }
}

pub fn parse_image_host_mode(raw: &str) -> Result<ImageHostMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "legacy" => Ok(ImageHostMode::Legacy),
        "r2" => Ok(ImageHostMode::R2),
        "r2_then_legacy" => Ok(ImageHostMode::R2ThenLegacy),
        other => Err(anyhow!("unsupported IMAGE_HOST_MODE {}", other)),
    }
}

pub fn wrap_external_proxy_url(external_proxy_prefix: &str, target_url: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(target_url.as_bytes()).collect();
    format!("{}{}", external_proxy_prefix.trim(), encoded)
}

pub fn build_r2_object_key(
    prefix: &str,
    mime_type: &str,
    now: OffsetDateTime,
    random_hex: String,
) -> String {
    let prefix = prefix.trim().trim_matches('/');
    let prefix = if prefix.is_empty() { "images" } else { prefix };
    format!(
        "{}/{:04}/{:02}/{:02}/{}-{}.{}",
        prefix,
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.unix_timestamp_nanos() / 1_000_000,
        random_hex,
        extension_from_mime(mime_type).trim_start_matches('.')
    )
}

fn extension_from_mime(mime_type: &str) -> &'static str {
    match mime_type {
        "image/jpeg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        _ => ".png",
    }
}

fn build_r2_object_url(endpoint: &Url, bucket: &str, key: &str) -> Result<(String, String)> {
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
    let mut object_url = endpoint.clone();
    object_url.set_path(&(endpoint.path().trim_end_matches('/').to_string() + &plain_path));
    Ok((object_url.to_string(), canonical_uri))
}

struct SignedR2PutHeaders {
    amz_date: String,
    payload_hash: String,
    authorization: String,
}

fn can_use_unsigned_r2_payload(endpoint: &Url, config: &Config) -> bool {
    endpoint.scheme().eq_ignore_ascii_case("https") && !config.upload_insecure_skip_verify
}

fn sign_r2_put_headers(
    endpoint: &Url,
    canonical_uri: &str,
    mime_type: &str,
    payload_hash: String,
    access_key_id: &str,
    secret_access_key: &str,
    now: OffsetDateTime,
) -> Result<SignedR2PutHeaders> {
    let amz_date_format: &[FormatItem<'static>] =
        format_description!("[year][month][day]T[hour][minute][second]Z");
    let date_stamp_format: &[FormatItem<'static>] = format_description!("[year][month][day]");
    let amz_date = now.format(amz_date_format)?;
    let date_stamp = now.format(date_stamp_format)?;

    let canonical_headers = format!(
        "content-type:{mime_type}\nhost:{}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n",
        endpoint.host_str().unwrap_or_default()
    );
    let signed_headers = "content-type;host;x-amz-content-sha256;x-amz-date";
    let canonical_request = format!(
        "PUT\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let credential_scope = format!("{date_stamp}/auto/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signing_key = derive_aws_v4_signing_key(secret_access_key, &date_stamp, "auto", "s3");
    let signature = hex::encode(hmac_sha256(&signing_key, &string_to_sign)?);
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
        access_key_id, credential_scope, signed_headers, signature
    );

    Ok(SignedR2PutHeaders {
        amz_date,
        payload_hash,
        authorization,
    })
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn validate_base64_image(data: &str) -> Result<Option<&'static str>> {
    let mut output = [0_u8; BASE64_STREAM_INPUT_CHARS / 4 * 3];
    let mut mime_type = None;
    for (index, chunk) in data
        .as_bytes()
        .chunks(BASE64_STREAM_INPUT_CHARS)
        .enumerate()
    {
        let is_last = (index + 1) * BASE64_STREAM_INPUT_CHARS >= data.len();
        if !is_last && chunk.contains(&b'=') {
            return Err(anyhow!("invalid base64 padding before end of image"));
        }
        let written = STANDARD.decode_slice(chunk, &mut output)?;
        if index == 0 {
            mime_type = crate::image_io::sniff_image_mime_type(&output[..written]);
        }
    }
    Ok(mime_type)
}

pub(crate) fn decode_base64_image_in_place(
    data_base64: String,
) -> Result<(Bytes, Option<&'static str>)> {
    let mut buffer = data_base64.into_bytes();
    let total_len = buffer.len();
    if total_len == 0 {
        return Ok((Bytes::new(), None));
    }
    if !total_len.is_multiple_of(4) {
        return Err(anyhow!("invalid base64 length"));
    }

    let mut decoded = [0_u8; BASE64_STREAM_INPUT_CHARS / 4 * 3];
    let mut read_offset = 0;
    let mut write_offset = 0;
    let mut mime_type = None;

    while read_offset < total_len {
        let end = next_base64_chunk_end(total_len, read_offset);
        let is_last = end >= total_len;
        let chunk = &buffer[read_offset..end];
        if !is_last && chunk.contains(&b'=') {
            return Err(anyhow!("invalid base64 padding before end of image"));
        }
        let written = STANDARD.decode_slice(chunk, &mut decoded)?;
        if read_offset == 0 {
            mime_type = crate::image_io::sniff_image_mime_type(&decoded[..written]);
        }
        buffer[write_offset..write_offset + written].copy_from_slice(&decoded[..written]);
        write_offset += written;
        read_offset = end;
    }

    buffer.truncate(write_offset);
    Ok((Bytes::from(buffer), mime_type))
}

fn decoded_base64_len(data_base64: &str) -> Result<u64> {
    if data_base64.is_empty() {
        return Ok(0);
    }
    if !data_base64.len().is_multiple_of(4) {
        return Err(anyhow!("invalid base64 length"));
    }

    let padding = if data_base64.ends_with("==") {
        2
    } else if data_base64.ends_with('=') {
        1
    } else {
        0
    };
    Ok(((data_base64.len() / 4) * 3 - padding) as u64)
}

fn sha256_hex_base64_with_first_chunk(
    data_base64: &str,
    mut offset: usize,
    first_decoded: &[u8],
) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(first_decoded);
    while offset < data_base64.len() {
        let end = next_base64_chunk_end(data_base64.len(), offset);
        let is_last = end >= data_base64.len();
        let chunk = &data_base64.as_bytes()[offset..end];
        if !is_last && chunk.contains(&b'=') {
            return Err(anyhow!("invalid base64 padding before end of image"));
        }
        let decoded = decode_base64_chunk(chunk)?;
        hasher.update(&decoded);
        offset = end;
    }
    Ok(hex::encode(hasher.finalize()))
}

fn next_base64_chunk_end(total_len: usize, offset: usize) -> usize {
    let remaining = total_len.saturating_sub(offset);
    if remaining <= BASE64_STREAM_INPUT_CHARS {
        total_len
    } else {
        offset + BASE64_STREAM_INPUT_CHARS
    }
}

fn decode_base64_chunk(chunk: &[u8]) -> Result<Vec<u8>> {
    let mut decoded = vec![0_u8; chunk.len() / 4 * 3];
    let written = STANDARD.decode_slice(chunk, &mut decoded)?;
    decoded.truncate(written);
    Ok(decoded)
}

#[derive(Default)]
struct Base64StreamState {
    bytes_emitted: AtomicU64,
    failed: AtomicBool,
}

impl Base64StreamState {
    fn record_emitted(&self, count: usize) {
        self.bytes_emitted
            .fetch_add(count as u64, Ordering::AcqRel);
    }

    fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
    }

    fn verify_complete(&self, expected_len: u64) -> Result<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err(anyhow!("base64 stream failed while uploading"));
        }
        let emitted = self.bytes_emitted.load(Ordering::Acquire);
        if emitted != expected_len {
            return Err(anyhow!(
                "base64 stream terminated early: emitted {emitted} of {expected_len} bytes"
            ));
        }
        Ok(())
    }
}

fn prepare_base64_stream(
    data_base64: Base64Source,
) -> Result<(Base64DecodedReader, u64, Arc<Base64StreamState>)> {
    let content_length = decoded_base64_len(data_base64.as_ref())?;
    let state = Arc::new(Base64StreamState::default());
    if data_base64.is_empty() {
        return Ok((
            Base64DecodedReader::with_initial_chunk(data_base64, 0, Vec::new(), Arc::clone(&state)),
            0,
            state,
        ));
    }

    let first_end = next_base64_chunk_end(data_base64.len(), 0);
    let is_last = first_end >= data_base64.len();
    let first_chunk = &data_base64.as_bytes()[..first_end];
    if !is_last && first_chunk.contains(&b'=') {
        return Err(anyhow!("invalid base64 padding before end of image"));
    }
    let first_decoded = decode_base64_chunk(first_chunk)?;

    Ok((
        Base64DecodedReader::with_initial_chunk(
            data_base64,
            first_end,
            first_decoded,
            Arc::clone(&state),
        ),
        content_length,
        state,
    ))
}

struct Base64DecodedReader {
    data_base64: Base64Source,
    offset: usize,
    pending: Vec<u8>,
    pending_offset: usize,
    state: Arc<Base64StreamState>,
}

impl Base64DecodedReader {
    fn with_initial_chunk(
        data_base64: Base64Source,
        offset: usize,
        pending: Vec<u8>,
        state: Arc<Base64StreamState>,
    ) -> Self {
        Self {
            data_base64,
            offset,
            pending,
            pending_offset: 0,
            state,
        }
    }
}

impl tokio::io::AsyncRead for Base64DecodedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }

        if self.pending_offset >= self.pending.len() {
            if self.offset >= self.data_base64.len() {
                return std::task::Poll::Ready(Ok(()));
            }

            let end = next_base64_chunk_end(self.data_base64.len(), self.offset);
            let is_last = end >= self.data_base64.len();
            let chunk = &self.data_base64.as_bytes()[self.offset..end];
            if !is_last && chunk.contains(&b'=') {
                self.state.mark_failed();
                return std::task::Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid base64 padding before end of image",
                )));
            }
            let decoded = match decode_base64_chunk(chunk) {
                Ok(decoded) => decoded,
                Err(err) => {
                    self.state.mark_failed();
                    return std::task::Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        err,
                    )));
                }
            };
            self.pending = decoded;
            self.pending_offset = 0;
            self.offset = end;
        }

        let available = self.pending.len() - self.pending_offset;
        let to_copy = available.min(buf.remaining());
        buf.put_slice(&self.pending[self.pending_offset..self.pending_offset + to_copy]);
        self.pending_offset += to_copy;
        self.state.record_emitted(to_copy);
        if self.pending_offset >= self.pending.len() {
            self.pending.clear();
            self.pending_offset = 0;
        }

        std::task::Poll::Ready(Ok(()))
    }
}

async fn sha256_hex_blob(blob: &BlobHandle, runtime: &BlobRuntime) -> Result<String> {
    match blob.storage() {
        BlobStorage::Inline(bytes) | BlobStorage::Shared(bytes) => Ok(sha256_hex(bytes)),
        BlobStorage::Spilled(_) => {
            let mut reader = runtime.open_reader(blob).await?;
            let mut hasher = Sha256::new();
            let mut chunk = [0_u8; 16 * 1024];
            loop {
                let read = reader.read(&mut chunk).await?;
                if read == 0 {
                    break;
                }
                hasher.update(&chunk[..read]);
            }
            Ok(hex::encode(hasher.finalize()))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn put_object_stream<R>(
    client: &reqwest::Client,
    object_url: String,
    authorization: String,
    amz_date: String,
    payload_hash: String,
    mime_type: &str,
    content_length: u64,
    reader: R,
) -> Result<reqwest::Response>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let body = Body::wrap_stream(ReaderStream::new(reader));
    Ok(client
        .put(object_url)
        .header(CONTENT_TYPE, mime_type)
        .header(CONTENT_LENGTH, content_length.to_string())
        .header("X-Amz-Content-Sha256", payload_hash)
        .header("X-Amz-Date", amz_date)
        .header(AUTHORIZATION, authorization)
        .body(body)
        .send()
        .await?)
}

fn hmac_sha256(key: &[u8], data: &str) -> Result<Vec<u8>> {
    let mut mac = HmacSha256::new_from_slice(key)?;
    mac.update(data.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

fn derive_aws_v4_signing_key(
    secret_access_key: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
) -> Vec<u8> {
    let k_date =
        hmac_sha256(format!("AWS4{secret_access_key}").as_bytes(), date_stamp).unwrap_or_default();
    let k_region = hmac_sha256(&k_date, region).unwrap_or_default();
    let k_service = hmac_sha256(&k_region, service).unwrap_or_default();
    hmac_sha256(&k_service, "aws4_request").unwrap_or_default()
}

fn random_hex(bytes_len: usize) -> String {
    let mut bytes = vec![0u8; bytes_len];
    rand::rng().fill(bytes.as_mut_slice());
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::{Request, State};
    use axum::http::StatusCode;
    use axum::routing::put;
    use base64::Engine;
    use tokio::io::{AsyncRead, ReadBuf};
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, oneshot};
    use tokio::time::{Duration, timeout};

    use super::{Uploader, put_object_stream};

    #[test]
    fn base64_validation_handles_chunk_boundaries_and_rejects_invalid_tails() {
        use super::{BASE64_STREAM_INPUT_CHARS, validate_base64_image};
        use base64::engine::general_purpose::STANDARD;

        for length in [12, 24575, 24576, 24577, 49153] {
            let mut bytes = vec![0_u8; length];
            bytes[..8].copy_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
            let encoded = STANDARD.encode(bytes);
            assert_eq!(validate_base64_image(&encoded).unwrap(), Some("image/png"));
            assert!(validate_base64_image(&format!("{encoded}!")).is_err());
        }
        let mut padded_middle = "A".repeat(BASE64_STREAM_INPUT_CHARS - 4);
        padded_middle.push_str("AA==AQID");
        assert!(STANDARD.decode(&padded_middle).is_err());
        assert!(validate_base64_image(&padded_middle).is_err());
    }

    #[test]
    fn decode_base64_image_in_place_reuses_buffer_and_handles_chunk_boundaries() {
        use super::{BASE64_STREAM_INPUT_CHARS, decode_base64_image_in_place};
        use base64::engine::general_purpose::STANDARD;

        let (empty, mime) = decode_base64_image_in_place(String::new()).unwrap();
        assert!(empty.is_empty());
        assert_eq!(mime, None);

        for length in [12, 24575, 24576, 24577, 49152, 49153] {
            let mut expected = vec![0_u8; length];
            expected[..8].copy_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
            for (idx, byte) in expected[8..].iter_mut().enumerate() {
                *byte = ((idx * 37 + 11) % 251) as u8;
            }
            let encoded = STANDARD.encode(&expected);
            let original_ptr = encoded.as_ptr();
            let (decoded, mime) = decode_base64_image_in_place(encoded).unwrap();
            assert_eq!(decoded.as_ptr(), original_ptr);
            assert_eq!(decoded.as_ref(), expected.as_slice());
            assert_eq!(mime, Some("image/png"));

            let mut bad_tail = STANDARD.encode(&expected);
            bad_tail.pop();
            bad_tail.push('!');
            assert!(decode_base64_image_in_place(bad_tail).is_err());
        }

        let mut padded_middle = "A".repeat(BASE64_STREAM_INPUT_CHARS - 4);
        padded_middle.push_str("AA==AQID");
        assert!(decode_base64_image_in_place(padded_middle).is_err());
    }

    #[test]
    fn r2_unsigned_payload_gating_requires_https_with_cert_verification() {
        use super::can_use_unsigned_r2_payload;

        let https = url::Url::parse("https://account-id.r2.cloudflarestorage.com").unwrap();
        let http = url::Url::parse("http://127.0.0.1:9000").unwrap();

        let mut config = crate::test_config();
        config.upload_insecure_skip_verify = false;
        assert!(can_use_unsigned_r2_payload(&https, &config));
        assert!(!can_use_unsigned_r2_payload(&http, &config));

        config.upload_insecure_skip_verify = true;
        assert!(!can_use_unsigned_r2_payload(&https, &config));
        assert!(!can_use_unsigned_r2_payload(&http, &config));
    }

    #[test]
    fn sign_r2_put_headers_matches_expected_sigv4_for_unsigned_payload() {
        use super::{UNSIGNED_PAYLOAD_HASH, sign_r2_put_headers};
        use time::macros::datetime;

        let endpoint = url::Url::parse("https://account-id.r2.cloudflarestorage.com").unwrap();
        let signed = sign_r2_put_headers(
            &endpoint,
            "/images/2026/04/09/demo.png",
            "image/png",
            UNSIGNED_PAYLOAD_HASH.to_string(),
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            datetime!(2026-04-09 12:34:56 UTC),
        )
        .unwrap();

        assert_eq!(signed.amz_date, "20260409T123456Z");
        assert_eq!(signed.payload_hash, "UNSIGNED-PAYLOAD");
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260409/auto/s3/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature=6233ea32fd3c42bf93e55ec284b35a0641565bb94ced1a1d31d18d64213509d8"
        );
    }

    #[tokio::test]
    async fn base64_stream_reader_reuses_first_chunk_rejects_mid_padding_and_tracks_completion() {
        use super::{BASE64_STREAM_INPUT_CHARS, Base64Source, prepare_base64_stream};
        use base64::engine::general_purpose::STANDARD;
        use tokio::io::AsyncReadExt;

        // 无效首块在发请求前即报错。
        assert!(prepare_base64_stream(Base64Source::Owned(Arc::new("!!!!".to_string()))).is_err());

        // 小图首块复用且完整产出后通过 verify_complete。
        let small = STANDARD.encode(b"hello world");
        let (mut reader, expected_len, state) =
            prepare_base64_stream(Base64Source::Owned(Arc::new(small))).unwrap();
        assert!(state.verify_complete(expected_len).is_err());
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"hello world");
        state.verify_complete(expected_len).unwrap();

        // 多块中第二块含非末块 '=' 填充时流式报错并标记 failed。
        let mut mid_pad = "A".repeat(BASE64_STREAM_INPUT_CHARS);
        mid_pad.push_str(&"A".repeat(BASE64_STREAM_INPUT_CHARS - 4));
        mid_pad.push_str("AA==AQID");
        let (mut reader, expected_len, state) =
            prepare_base64_stream(Base64Source::Owned(Arc::new(mid_pad))).unwrap();
        let mut out = Vec::new();
        assert!(reader.read_to_end(&mut out).await.is_err());
        assert!(state.verify_complete(expected_len).is_err());
    }

    #[tokio::test]
    async fn base64_upload_fails_when_endpoint_replies_200_without_reading_body() {
        use axum::routing::post;
        use base64::engine::general_purpose::STANDARD;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // 模拟宽松端点：未读完请求体即直接返回 200 成功。
        let app = Router::new().route(
            "/early-ok",
            post(|| async {
                axum::Json(serde_json::json!({
                    "success": true,
                    "files": [{"url": "https://img.example.com/early.png"}]
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut config = crate::test_config();
        config.image_host_mode = "legacy".to_string();
        config.legacy_uguu_upload_url = format!("http://{addr}/early-ok");
        config.legacy_kefan_upload_url = format!("http://{addr}/early-ok");
        let uploader = Uploader::new(reqwest::Client::new(), config);

        // 构造多块数据并破坏尾部，确保不会把提前 200 误判为上传成功。
        let mut bad_tail = STANDARD.encode(vec![9_u8; 64 * 1024]);
        bad_tail.pop();
        bad_tail.push('!');
        let err = uploader
            .upload_shared_owned_base64(Arc::new(bad_tail), "image/png")
            .await
            .unwrap_err();
        assert!(
            !err.to_string().is_empty(),
            "early 200 with unreadable/bad tail must fail"
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn uploader_bytes_r2_then_legacy_fallback_preserves_exact_payload() {
        use axum::routing::post;

        let legacy_body = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&legacy_body);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/{*path}", put(|| async { StatusCode::BAD_GATEWAY }))
            .route(
                "/uguu",
                post(move |body: axum::body::Bytes| {
                    let captured = Arc::clone(&captured);
                    async move {
                        *captured.lock().await = body.to_vec();
                        axum::Json(serde_json::json!({
                            "success": true,
                            "files": [{"url": "https://img.example.com/fallback.png"}]
                        }))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut config = crate::test_config();
        config.image_host_mode = "r2_then_legacy".to_string();
        config.r2_endpoint = format!("http://{addr}");
        config.r2_bucket = "images".to_string();
        config.r2_access_key_id = "key".to_string();
        config.r2_secret_access_key = "secret".to_string();
        config.r2_public_base_url = "https://img.example.com".to_string();
        config.legacy_uguu_upload_url = format!("http://{addr}/uguu");
        let uploader = Uploader::new(reqwest::Client::new(), config);

        let payload = bytes::Bytes::from_static(b"\x89PNG\r\n\x1a\nfallback-payload");
        let result = uploader.upload_bytes(payload, "image/png").await.unwrap();
        assert_eq!(result.provider, "legacy");
        assert_eq!(result.url, "https://img.example.com/fallback.png");
        let captured_bytes = legacy_body.lock().await;
        assert!(
            captured_bytes
                .windows(b"fallback-payload".len())
                .any(|w| w == b"fallback-payload")
        );

        server.abort();
        let _ = server.await;
    }

    #[derive(Clone)]
    struct R2StreamState {
        request_started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        body: Arc<Mutex<Vec<u8>>>,
    }

    struct GateReader {
        first: &'static [u8],
        second: &'static [u8],
        gate: Pin<Box<oneshot::Receiver<()>>>,
        stage: GateStage,
    }

    enum GateStage {
        First,
        Waiting,
        Second,
        Done,
    }

    #[tokio::test]
    async fn put_object_stream_starts_request_before_reader_finishes() {
        let (started_tx, started_rx) = oneshot::channel();
        let state = R2StreamState {
            request_started: Arc::new(Mutex::new(Some(started_tx))),
            body: Arc::new(Mutex::new(Vec::new())),
        };
        let server_addr = spawn_r2_server(state.clone()).await;

        let response = timeout(
            Duration::from_millis(500),
            put_object_stream(
                &reqwest::Client::new(),
                format!("http://{server_addr}/bucket/demo.png"),
                "AWS4-HMAC-SHA256 Credential=test".to_string(),
                "20260409T000000Z".to_string(),
                "deadbeef".to_string(),
                "image/png",
                6,
                GateReader::new(started_rx),
            ),
        )
        .await
        .expect("streaming request should start before reader fully drains")
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.body.lock().await.as_slice(), b"abcdef");
    }

    #[tokio::test]
    async fn uploader_r2_base64_path_streams_decoded_bytes() {
        let state = R2StreamState {
            request_started: Arc::new(Mutex::new(None)),
            body: Arc::new(Mutex::new(Vec::new())),
        };
        let server_addr = spawn_r2_server(state.clone()).await;

        let mut config = crate::test_config();
        config.image_host_mode = "r2".to_string();
        config.r2_endpoint = format!("http://{server_addr}");
        config.r2_bucket = "images".to_string();
        config.r2_access_key_id = "key".to_string();
        config.r2_secret_access_key = "secret".to_string();
        config.r2_public_base_url = "https://img.example.com".to_string();
        let uploader = Uploader::new(reqwest::Client::new(), config);

        let result = uploader
            .upload_inline_data_base64(
                Arc::from(base64::engine::general_purpose::STANDARD.encode(b"abcdef")),
                "image/png",
            )
            .await
            .unwrap();

        assert!(result.url.starts_with("https://img.example.com/images/"));
        assert_eq!(state.body.lock().await.as_slice(), b"abcdef");
    }

    #[test]
    fn sha256_hex_base64_with_first_chunk_reuses_first_chunk_and_matches_full_hash() {
        use super::{
            BASE64_STREAM_INPUT_CHARS, Base64Source, prepare_base64_stream, sha256_hex,
            sha256_hex_base64_with_first_chunk,
        };
        use base64::engine::general_purpose::STANDARD;

        for raw in [
            Vec::new(),
            b"small png payload".to_vec(),
            (0..(BASE64_STREAM_INPUT_CHARS / 4 * 3 * 2 + 17))
                .map(|index| (index % 251) as u8)
                .collect::<Vec<_>>(),
        ] {
            let encoded = STANDARD.encode(&raw);
            let (reader, content_length, _) =
                prepare_base64_stream(Base64Source::Shared(Arc::from(encoded.as_str()))).unwrap();
            assert_eq!(content_length, raw.len() as u64);
            let computed = sha256_hex_base64_with_first_chunk(
                reader.data_base64.as_ref(),
                reader.offset,
                &reader.pending,
            )
            .unwrap();
            assert_eq!(computed, sha256_hex(&raw));
        }
    }

    impl GateReader {
        fn new(gate: oneshot::Receiver<()>) -> Self {
            Self {
                first: b"abc",
                second: b"def",
                gate: Box::pin(gate),
                stage: GateStage::First,
            }
        }
    }

    impl AsyncRead for GateReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            loop {
                match self.stage {
                    GateStage::First => {
                        buf.put_slice(self.first);
                        self.stage = GateStage::Waiting;
                        return Poll::Ready(Ok(()));
                    }
                    GateStage::Waiting => match self.gate.as_mut().poll(cx) {
                        Poll::Ready(_) => {
                            self.stage = GateStage::Second;
                            continue;
                        }
                        Poll::Pending => return Poll::Pending,
                    },
                    GateStage::Second => {
                        buf.put_slice(self.second);
                        self.stage = GateStage::Done;
                        return Poll::Ready(Ok(()));
                    }
                    GateStage::Done => return Poll::Ready(Ok(())),
                }
            }
        }
    }

    async fn spawn_r2_server(app_state: R2StreamState) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/{*path}", put(handle_r2_stream))
            .with_state(app_state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        address
    }

    async fn handle_r2_stream(
        State(state): State<R2StreamState>,
        request: Request<Body>,
    ) -> StatusCode {
        if let Some(sender) = state.request_started.lock().await.take() {
            let _ = sender.send(());
        }
        let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
        *state.body.lock().await = body.to_vec();
        StatusCode::OK
    }
}
