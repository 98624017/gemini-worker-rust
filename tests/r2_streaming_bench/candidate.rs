use std::collections::VecDeque;

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::{Bytes, BytesMut};
use futures_util::future::join_all;
use reqwest::{
    Client, RequestBuilder, Response,
    header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG},
};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

// 固定单图样本的 JSON 边界。两种策略共享同一提取器。
pub const PREFIX: &[u8] =
    br#"{"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":""#;
pub const SUFFIX: &[u8] = br#""}}]}}]}"#;
pub const PART_BYTES: usize = 5 * 1024 * 1024;

async fn send(request: RequestBuilder, body: Bytes) -> Result<Response> {
    Ok(request
        .header("x-amz-content-sha256", hex::encode(Sha256::digest(&body)))
        .header(CONTENT_LENGTH, body.len())
        .body(body)
        .send()
        .await?
        .error_for_status()?)
}

#[derive(Default)]
struct Decoder {
    encoded: Vec<u8>,
    decoded: Vec<u8>,
    padded: bool,
}

impl Decoder {
    fn decode(&mut self, chunk: &[u8]) -> Result<&[u8]> {
        ensure!(
            chunk.is_empty() || !self.padded,
            "data after base64 padding"
        );
        self.encoded.extend_from_slice(chunk);
        let end = self.encoded.len() / 4 * 4;
        self.decoded.clear();
        if end != 0 {
            let group = &self.encoded[..end];
            STANDARD.decode_vec(group, &mut self.decoded)?;
            self.padded = group.ends_with(b"=");
            ensure!(
                !self.padded || end == self.encoded.len(),
                "data after padding"
            );
            self.encoded.drain(..end);
        }
        Ok(&self.decoded)
    }
}

struct Upload<'a> {
    client: &'a Client,
    object: &'a str,
    multipart_after: Option<usize>,
    max_in_flight: usize,
    buffer: BytesMut,
    upload_id: Option<String>,
    in_flight: VecDeque<JoinHandle<Result<String>>>,
    etags: Vec<String>,
}

impl Upload<'_> {
    async fn append(&mut self, decoded: &[u8]) -> Result<()> {
        self.buffer.extend_from_slice(decoded);
        if self.upload_id.is_none() {
            if !self.multipart_after.is_some_and(|n| self.buffer.len() > n) {
                return Ok(());
            }
            let create = self.client.post(format!("{}?uploads", self.object));
            let xml = send(create, Bytes::new()).await?.text().await?;
            let id = xml
                .split_once("<UploadId>")
                .and_then(|(_, rest)| rest.split_once("</UploadId>"))
                .map(|(id, _)| id)
                .filter(|id| !id.is_empty())
                .context("mock create response missing upload ID")?;
            self.upload_id = Some(id.to_owned());
        }
        while self.buffer.len() >= PART_BYTES {
            let part = self.buffer.split_to(PART_BYTES).freeze();
            self.queue(part).await?;
        }
        Ok(())
    }

    async fn collect(&mut self) -> Result<()> {
        // 即使前一片失败，也要等其余分片完成才能 Abort。
        for result in join_all(self.in_flight.drain(..)).await {
            self.etags.push(result??);
        }
        Ok(())
    }

    async fn queue(&mut self, body: Bytes) -> Result<()> {
        if self.in_flight.len() == self.max_in_flight {
            let first = self.in_flight.pop_front().expect("part queue is full");
            self.etags.push(first.await??);
        }
        let id = self.upload_id.as_deref().context("missing upload ID")?;
        let number = (self.etags.len() + self.in_flight.len() + 1).to_string();
        let request = self
            .client
            .put(self.object)
            .query(&[("partNumber", number.as_str()), ("uploadId", id)]);
        self.in_flight.push_back(tokio::spawn(async move {
            let res = send(request, body).await?;
            let etag = res
                .headers()
                .get(ETAG)
                .context("missing part ETag")?
                .to_str()?
                .to_owned();
            ensure!(!etag.contains(['<', '&']), "unexpected mock ETag");
            res.bytes().await?;
            Ok(etag)
        }));
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        let tail = self.buffer.split().freeze();
        if self.upload_id.is_none() {
            ensure!(!tail.is_empty(), "empty image");
            send(self.client.put(self.object), tail)
                .await?
                .bytes()
                .await?;
            return Ok(());
        }
        if !tail.is_empty() {
            self.queue(tail).await?;
        }
        self.collect().await?;
        let parts: String = self
            .etags
            .iter()
            .enumerate()
            .map(|(index, etag)| {
                format!(
                    "<Part><PartNumber>{}</PartNumber><ETag>{etag}</ETag></Part>",
                    index + 1
                )
            })
            .collect();
        let xml = format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>");
        let request = self
            .client
            .post(self.object)
            .query(&[("uploadId", self.upload_id.as_deref())])
            .header(CONTENT_TYPE, "application/xml");
        send(request, Bytes::from(xml)).await?.bytes().await?;
        Ok(())
    }

    async fn abort(&mut self) -> Result<()> {
        let Some(id) = self.upload_id.take() else {
            return Ok(());
        };
        // 等待中的 PUT 先结束，避免它在 Abort 之后才写入。
        let part = self.collect().await;
        let delete = self.client.delete(self.object).query(&[("uploadId", id)]);
        send(delete, Bytes::new()).await?.bytes().await?;
        part
    }
}

async fn transfer(mut response: Response, upload: &mut Upload<'_>) -> Result<()> {
    let mut prefix = PREFIX;
    let mut suffix = None;
    let mut decoder = Decoder::default();
    while let Some(chunk) = response.chunk().await? {
        let n = prefix.len().min(chunk.len());
        ensure!(prefix[..n] == chunk[..n], "unexpected fixture prefix");
        prefix = &prefix[n..];
        let mut bytes = &chunk[n..];
        if bytes.is_empty() {
            continue;
        }
        if suffix.is_none() {
            let end = bytes.iter().position(|&b| b == b'"').unwrap_or(bytes.len());
            let decoded = decoder.decode(&bytes[..end])?;
            upload.append(decoded).await?;
            bytes = &bytes[end..];
            if bytes.is_empty() {
                continue;
            }
            suffix = Some(SUFFIX);
        }
        if let Some(expected) = suffix {
            ensure!(expected.starts_with(bytes), "unexpected fixture suffix");
            suffix = Some(&expected[bytes.len()..]);
        }
    }
    ensure!(
        prefix.is_empty() && suffix == Some(&[][..]),
        "truncated fixture JSON"
    );
    ensure!(decoder.encoded.is_empty(), "truncated base64 quartet");
    upload.finish().await
}

pub async fn run(
    client: &Client,
    upstream: &str,
    object: &str,
    multipart_after: Option<usize>,
    max_in_flight: usize,
) -> Result<()> {
    ensure!(max_in_flight > 0, "part queue must have a slot");
    ensure!(
        multipart_after.is_none_or(|n| n >= PART_BYTES),
        "threshold below part size"
    );
    let response = client
        .post(upstream)
        .header(CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await?
        .error_for_status()?;
    let mut upload = Upload {
        client,
        object,
        multipart_after,
        max_in_flight,
        buffer: BytesMut::new(),
        upload_id: None,
        in_flight: VecDeque::new(),
        etags: Vec::new(),
    };
    if let Err(error) = transfer(response, &mut upload).await {
        if let Err(cleanup) = upload.abort().await {
            return Err(error.context(format!("upload cleanup also failed: {cleanup}")));
        }
        return Err(error);
    }
    Ok(())
}
