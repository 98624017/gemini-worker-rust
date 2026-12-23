use super::*;

enum PreparedData {
    Ready(String),
    Upload(Bytes),
}

pub(super) async fn build_response(
    state: &AppState,
    body: &mut Value,
    protocol: Protocol,
    transparent: bool,
    upload_ms: &mut i64,
) -> Result<Response> {
    match protocol {
        Protocol::MaiTokenNb3(mode) => {
            gemini_response(state, body, mode, transparent, upload_ms).await
        }
        Protocol::YouzanNb3(mode) => {
            let (mime, data) =
                deliver_youzan_image(state, body, mode, "youzan_nb3_deliver", upload_ms).await?;
            Ok(gemini_payload(state, body, vec![image_part(&mime, data)]))
        }
        Protocol::YouzanSeedream => {
            let (_, url) = deliver_youzan_image(
                state,
                body,
                OutputMode::Url,
                "youzan_seedream_deliver",
                upload_ms,
            )
            .await?;
            let image = crate::openai_image::UploadedImage { url };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let created = crate::openai_image::extract_created_timestamp(body, now);
            Ok(
                Json(crate::openai_image::build_response_payload_from_uploaded(
                    &[image],
                    created,
                ))
                .into_response(),
            )
        }
    }
}

fn youzan_url(body: &Value) -> Result<(&str, Url)> {
    body["data"]
        .as_array()
        .filter(|items| items.len() == 1)
        .and_then(|items| items[0]["url"].as_str())
        .and_then(|raw| {
            let url = parse_image_url(raw)?;
            (!crate::image_io::is_forbidden_fetch_target(&url)).then_some((raw, url))
        })
        .ok_or_else(|| {
            StructuredProxyError::new(
                "上游未返回有效的单张图片地址",
                "youzan_deliver",
                "invalid_image_url",
                "expected a single image at data[0].url",
            )
            .into()
        })
}

pub(super) fn validate_youzan_r2(config: &Config) -> Result<()> {
    anyhow::ensure!(
        config.bucket_provider() == "r2",
        "有米图片转存需要 OBJECT_STORAGE_PROVIDER=r2"
    );
    config.validate_bucket_upload()
}

async fn deliver_youzan_image(
    state: &AppState,
    body: &Value,
    mode: OutputMode,
    stage: &'static str,
    upload_ms: &mut i64,
) -> Result<(String, String)> {
    let (source, url) = youzan_url(body)?;
    let original_mime = || url_mime(&body["data"][0], body, &url);
    if mode == OutputMode::Url && validate_youzan_r2(&state.config).is_err() {
        tracing::debug!(stage, kind = "r2_not_configured", "有米图片返回原链接");
        return Ok((original_mime(), source.to_owned()));
    }

    let mut upload_started = None;
    let transfer = async {
        let bytes = download_image(state, source, stage).await?;
        let (mime, bytes, inline) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mime = verified_mime(&bytes, false, stage)?;
            let inline = (mode == OutputMode::Base64)
                .then(|| base64::engine::general_purpose::STANDARD.encode(&bytes));
            Ok((mime, bytes, inline))
        })
        .await??;
        upload_started = Some((mime, Instant::now()));
        let uploaded = state.uploader.upload_bucket_bytes(bytes, mime).await;
        let uploaded = uploaded.map_err(|error| {
            StructuredProxyError::new(
                "转存有米成品图片到 R2 失败",
                stage,
                "image_upload_failed",
                transfer_detail(&error, "R2 failed to store image"),
            )
        })?;
        let data = if let Some(inline) = inline {
            inline
        } else {
            let url =
                build_openai_image_output_url(&state.config, &uploaded.provider, &uploaded.url);
            parse_image_url(&url).ok_or_else(|| invalid_url(stage))?;
            url
        };
        Ok((mime.to_owned(), data))
    };
    let limit = state.config.youzan_image_transfer_timeout;
    let stored: Result<_> = tokio::time::timeout(limit, transfer)
        .await
        .unwrap_or_else(|_| {
            Err(StructuredProxyError::new(
                "有米成品图片转存超时",
                stage,
                "image_transfer_timeout",
                format!("image transfer exceeded {} ms", limit.as_millis()),
            )
            .into())
        });
    if let Some((_, started)) = upload_started {
        *upload_ms += started.elapsed().as_millis() as i64;
    }

    match stored {
        Err(error) if mode == OutputMode::Url => {
            let kind = error
                .downcast_ref::<StructuredProxyError>()
                .map_or("image_transfer_failed", |error| error.kind);
            tracing::warn!(stage, kind, "有米图片转存失败，返回原链接");
            Ok((
                upload_started.map_or_else(original_mime, |(mime, _)| mime.to_owned()),
                source.to_owned(),
            ))
        }
        result => result,
    }
}

async fn gemini_response(
    state: &AppState,
    body: &mut Value,
    mode: OutputMode,
    transparent: bool,
    upload_ms: &mut i64,
) -> Result<Response> {
    // 有的渠道同时返回 URL 和内联数据。URL 调用方直接取得原有 CDN 成品。
    if mode == OutputMode::Url
        && let Some(items) = body.get_mut("data").and_then(Value::as_array_mut)
    {
        for item in items {
            if item["url"].as_str().and_then(parse_image_url).is_some()
                && let Some(fields) = item.as_object_mut()
            {
                fields.remove("b64_json");
            }
        }
    }
    let items = extract_openai_image_items(body)?;
    let mut prepared = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        prepared
            .push(prepare_item(state, item, mode, transparent, &body["data"][index], body).await?);
    }
    // 校验整批结果后再写入图床，避免后续畸形图片留下部分转存的对象。
    let mut parts = Vec::with_capacity(prepared.len());
    for (mime, data) in prepared {
        let data = match data {
            PreparedData::Ready(data) => data,
            PreparedData::Upload(bytes) => {
                let started = Instant::now();
                let url = upload(state, bytes, &mime).await;
                *upload_ms += started.elapsed().as_millis() as i64;
                url?
            }
        };
        parts.push(image_part(&mime, data));
    }
    Ok(gemini_payload(state, body, parts))
}

fn image_part(mime: &str, data: String) -> Value {
    let mut part = json!({"inlineData": {"mimeType": mime}});
    part["inlineData"]["data"] = Value::String(data);
    part
}

fn gemini_payload(state: &AppState, body: &mut Value, parts: Vec<Value>) -> Response {
    let mut payload = json!({
        "candidates": [{"content": {"role": "model"}, "finishReason": "STOP", "safetyRatings": []}],
        "usageMetadata": usage_metadata(body),
    });
    payload["candidates"][0]["content"]["parts"] = Value::Array(parts);
    let snapshot = state
        .admin
        .as_ref()
        .map(|_| ResponseLogSnapshot::from_value(&payload));
    let mut response = Json(payload).into_response();
    if let Some(snapshot) = snapshot {
        response.extensions_mut().insert(snapshot);
    }
    response
}

async fn prepare_item(
    state: &AppState,
    item: OpenAiImageItem,
    mode: OutputMode,
    transparent: bool,
    metadata: &Value,
    body: &Value,
) -> Result<(String, PreparedData)> {
    match item {
        OpenAiImageItem::Url(raw) => {
            let url = parse_image_url(&raw).ok_or_else(|| invalid_url("mai_token_nb3_deliver"))?;
            if mode == OutputMode::Url {
                let mime = url_mime(metadata, body, &url);
                require_png(transparent, &mime)?;
                let prefix = state.config.resolved_external_image_proxy_prefix();
                let data = if state.config.proxy_special_upstream_urls && !prefix.is_empty() {
                    wrap_external_proxy_url(&prefix, &raw)
                } else {
                    raw
                };
                parse_image_url(&data).ok_or_else(|| invalid_url("mai_token_nb3_deliver"))?;
                return Ok((mime, PreparedData::Ready(data)));
            }
            let bytes = download_image(state, &raw, "mai_token_nb3_download").await?;
            let (mime, data) = verified_inline(InlineSource::Download(bytes), transparent).await?;
            Ok((mime.into(), PreparedData::Ready(data)))
        }
        OpenAiImageItem::B64Json(encoded) => {
            prepare_base64(encoded, mode, transparent, "decode_b64_json").await
        }
        OpenAiImageItem::DataUrl { data_base64, .. } => {
            prepare_base64(data_base64, mode, transparent, "decode_data_url").await
        }
    }
}

async fn download_image(state: &AppState, url: &str, stage: &'static str) -> Result<Bytes> {
    let fetched = crate::response_rewrite::fetch_result_image(
        &state.image_client,
        state.response_inline_data_fetch_service.as_ref(),
        url,
    )
    .await
    .map_err(|error| {
        StructuredProxyError::new(
            "下载上游成品图片失败",
            stage,
            "image_download_failed",
            transfer_detail(&error, "CDN image download failed"),
        )
    })?;
    Ok(fetched.bytes)
}

pub(in super::super) fn parse_image_url(raw: &str) -> Option<Url> {
    if !(raw.starts_with("https://") || raw.starts_with("http://"))
        || raw.chars().any(char::is_whitespace)
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn invalid_url(stage: &'static str) -> StructuredProxyError {
    StructuredProxyError::new(
        "上游成品图片地址无效",
        stage,
        "invalid_image_url",
        "expected an absolute HTTP(S) image URL without embedded credentials",
    )
}

fn url_mime(item: &Value, body: &Value, url: &Url) -> String {
    for field in [
        &item["mime_type"],
        &item["mimeType"],
        &item["output_format"],
        &body["output_format"],
    ] {
        let Some(value) = field.as_str() else {
            continue;
        };
        match value.trim().to_ascii_lowercase().as_str() {
            "png" | "image/png" => return "image/png".into(),
            "jpeg" | "jpg" | "image/jpeg" => return "image/jpeg".into(),
            "webp" | "image/webp" => return "image/webp".into(),
            "gif" | "image/gif" => return "image/gif".into(),
            _ => {}
        }
    }
    crate::image_io::normalize_image_mime_type(Some("application/octet-stream"), url.path())
}

fn require_png(transparent: bool, mime: &str) -> Result<()> {
    if transparent && mime != "image/png" {
        return Err(StructuredProxyError::new(
            "透明底请求没有返回 PNG 图片",
            "mai_token_nb3_validate_image",
            "unexpected_image_format",
            "transparent output must be PNG",
        )
        .into());
    }
    Ok(())
}

async fn prepare_base64(
    encoded: String,
    mode: OutputMode,
    transparent: bool,
    stage: &'static str,
) -> Result<(String, PreparedData)> {
    if mode == OutputMode::Base64 {
        let (mime, data) =
            verified_inline(InlineSource::Base64(encoded, stage), transparent).await?;
        return Ok((mime.into(), PreparedData::Ready(data)));
    }
    tokio::task::spawn_blocking(move || {
        let (bytes, _) = crate::upload::decode_base64_image_in_place(encoded)
            .map_err(|error| invalid_base64(stage, error))?;
        let mime = verified_mime(&bytes, transparent, "mai_token_nb3_validate_image")?;
        Ok((mime.into(), PreparedData::Upload(bytes)))
    })
    .await?
}

fn invalid_base64(stage: &'static str, error: impl fmt::Display) -> StructuredProxyError {
    StructuredProxyError::new(
        MSG_DECODE_UPSTREAM_B64_FAILED,
        stage,
        "invalid_base64",
        error.to_string(),
    )
}

pub(in super::super) enum InlineSource {
    Base64(String, &'static str),
    Download(Bytes),
}

pub(in super::super) async fn verified_inline(
    source: InlineSource,
    transparent: bool,
) -> Result<(&'static str, String)> {
    tokio::task::spawn_blocking(move || match source {
        InlineSource::Base64(encoded, stage) => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&encoded)
                .map_err(|error| invalid_base64(stage, error))?;
            Ok((
                verified_mime(&decoded, transparent, "mai_token_nb3_validate_image")?,
                encoded,
            ))
        }
        InlineSource::Download(bytes) => Ok((
            verified_mime(&bytes, transparent, "mai_token_nb3_validate_image")?,
            base64::engine::general_purpose::STANDARD.encode(bytes),
        )),
    })
    .await?
}

fn verified_mime(bytes: &[u8], transparent: bool, stage: &'static str) -> Result<&'static str> {
    let invalid_image = || {
        StructuredProxyError::new(
            "上游成品数据不是可解码的图片",
            stage,
            "invalid_image",
            "invalid or unsupported image bytes",
        )
    };
    let mime = crate::image_io::sniff_image_mime_type(bytes).ok_or_else(invalid_image)?;
    require_png(transparent, mime)?;
    image::load_from_memory(bytes).map_err(|_| invalid_image())?;
    Ok(mime)
}

async fn upload(state: &AppState, bytes: Bytes, mime: &str) -> Result<String> {
    let uploaded = state
        .uploader
        .upload_bytes(bytes, mime)
        .await
        .map_err(|error| {
            StructuredProxyError::new(
                "转存上游成品图片失败",
                "mai_token_nb3_upload",
                "image_upload_failed",
                transfer_detail(&error, "configured image host failed to store image"),
            )
        })?;
    parse_image_url(&uploaded.url).ok_or_else(|| invalid_url("mai_token_nb3_deliver"))?;
    let url = build_openai_image_output_url(&state.config, &uploaded.provider, &uploaded.url);
    parse_image_url(&url).ok_or_else(|| invalid_url("mai_token_nb3_deliver"))?;
    Ok(url)
}

pub(in super::super) fn transfer_detail(error: &anyhow::Error, summary: &str) -> String {
    let error = crate::cache::fetch_error_cause(error);
    if let Some(crate::image_io::ImageFetchError::Status(status)) = error.downcast_ref() {
        format!("{summary}: HTTP {status}")
    } else if let Some(error) = error.downcast_ref::<crate::upload::BucketPutStatusError>() {
        format!("{summary}: HTTP {}", error.status)
    } else if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        format!("{summary}: {}", classify_reqwest_proxy_error(error).kind)
    } else {
        summary.to_string()
    }
}

fn usage_metadata(body: &mut Value) -> Value {
    if body["usageMetadata"].is_object() {
        return body["usageMetadata"].take();
    }
    let usage = &body["usage"];
    let input = usage["input_tokens"]
        .as_u64()
        .or_else(|| usage["prompt_tokens"].as_u64());
    let output = usage["output_tokens"]
        .as_u64()
        .or_else(|| usage["completion_tokens"].as_u64());
    let total = usage["total_tokens"]
        .as_u64()
        .or_else(|| input?.checked_add(output?));
    if input.is_none() && output.is_none() && total.is_none() {
        // 与 Gemini 单次图片渠道相同的按次计费兼容值。
        return json!({"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2});
    }
    let mut metadata = json!({});
    for (key, count) in [
        ("promptTokenCount", input),
        ("candidatesTokenCount", output),
        ("totalTokenCount", total),
    ] {
        if let Some(count) = count {
            metadata[key] = Value::from(count);
        }
    }
    metadata
}
