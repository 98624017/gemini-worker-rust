use super::*;
use crate::image_io::{inspect_upscale_reference, sniff_image_mime_type, upscale_image_format};
use crate::request_materialize::MaterializedRequestImages;
use mai_token_nb3_images::{InlineSource, parse_image_url, verified_inline};
use tokio::sync::Semaphore;

// 限制并行解码的内存开销，8K RGBA 单帧可达 256 MiB。
static REFERENCE_DECODE_SLOTS: Semaphore = Semaphore::const_new(1);

pub(super) async fn validate_inputs(
    materialized: &mut MaterializedRequestImages,
    runtime: &BlobRuntime,
) -> Result<bool> {
    let check_alpha = request_targets_8k(&materialized.request);
    let parts = materialized
        .request
        .pointer("/contents/0/parts")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing normalized upscale image parts"))?;
    let mut refs = materialized.replacements.iter_mut().peekable();
    for (index, part) in parts.iter().enumerate() {
        let pointer = format!("/contents/0/parts/{index}/inlineData");
        let permit = REFERENCE_DECODE_SLOTS.acquire().await?;
        let (mime, source) =
            if let Some(image) = refs.next_if(|image| image.json_pointer == pointer) {
                let bytes = runtime.read_bytes(&image.blob).await?;
                // URL 和 Content-Type 可能标错，出站 MIME 必须取自实际下载的图片。
                if let Some(mime) = sniff_image_mime_type(&bytes) {
                    image.mime_type = mime.into();
                } else if upscale_image_format(&image.mime_type).is_some()
                    || !image.mime_type.starts_with("image/")
                {
                    return Err(invalid_reference(index, "no matching image signature").into());
                }
                (image.mime_type.as_str(), InlineSource::Download(bytes))
            } else {
                let inline = &part["inlineData"];
                let mime = inline["mimeType"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing normalized upscale reference MIME"))?;
                let encoded = inline["data"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing normalized upscale reference data"))?;
                (
                    mime,
                    InlineSource::Base64(encoded.to_owned(), "validate_request"),
                )
            };
        let Some(format) = upscale_image_format(mime) else {
            // 保留其余原生图片格式的渠道处理逻辑。
            continue;
        };
        let transparent = tokio::task::spawn_blocking(move || -> Result<bool> {
            // 请求取消后，已启动的阻塞解码仍持有配额直至退出。
            let _permit = permit;
            let bytes = match source {
                InlineSource::Download(bytes) => bytes,
                InlineSource::Base64(encoded, _) => {
                    crate::upload::decode_base64_image_in_place(encoded)?.0
                }
            };
            inspect_upscale_reference(&bytes, format, check_alpha)
        })
        .await?
        .map_err(|error| invalid_reference(index, error))?;
        if transparent {
            return Ok(true);
        }
    }
    Ok(false)
}

fn invalid_reference(index: usize, error: impl fmt::Display) -> StructuredProxyError {
    StructuredProxyError::new(
        "高清放大参考图无法解码",
        "validate_request",
        "invalid_image",
        format!("upscale reference {}: {error}", index + 1),
    )
}

// 整批校验后才进入通用上传流程，以免只交付了部分输入的超分结果。
pub(super) async fn prepare_result(
    body: &mut Value,
    expected: usize,
    mode: OutputMode,
    image_client: &reqwest::Client,
    fetch_service: Option<&Arc<InlineDataUrlFetchService>>,
) -> Result<()> {
    let images: Vec<_> = body
        .get_mut("candidates")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|candidate| candidate.pointer_mut("/content/parts")?.as_array_mut())
        .flatten()
        .filter_map(|part| part.get_mut("inlineData"))
        .collect();
    if images.len() != expected {
        return Err(StructuredProxyError::new(
            "高清放大返回的图片数量与输入不符",
            "parse_upstream_response",
            "image_count_mismatch",
            format!(
                "expected {expected} upscale images, received {}",
                images.len()
            ),
        )
        .into());
    }
    for inline in images {
        prepare_inline(inline, mode, image_client, fetch_service).await?;
    }
    Ok(())
}

async fn prepare_inline(
    inline: &mut Value,
    mode: OutputMode,
    client: &reqwest::Client,
    fetch_service: Option<&Arc<InlineDataUrlFetchService>>,
) -> Result<()> {
    let Value::String(raw) = inline.get_mut("data").ok_or_else(invalid_image)?.take() else {
        return Err(invalid_image().into());
    };
    if raw.is_empty() {
        return Err(invalid_image().into());
    }
    let source = if let Some(url) = parse_image_url(&raw) {
        if mode == OutputMode::Url {
            let declared = inline["mimeType"]
                .as_str()
                .filter(|mime| mime.starts_with("image/"));
            let mime = crate::image_io::normalize_image_mime_type(
                Some(declared.unwrap_or("application/octet-stream")),
                url.path(),
            );
            inline["mimeType"] = Value::String(mime);
            inline["data"] = Value::String(raw);
            return Ok(());
        }
        let fetched = crate::response_rewrite::fetch_result_image(client, fetch_service, &raw)
            .await
            .map_err(|_| {
                StructuredProxyError::new(
                    "下载高清放大结果失败",
                    "fetch_result_image",
                    "image_download_failed",
                    "failed to fetch native upscale image from CDN",
                )
            })?;
        InlineSource::Download(fetched.bytes)
    } else {
        InlineSource::Base64(raw, "decode_upscale_result")
    };
    let (mime, data) = verified_inline(source, false).await?;
    inline["mimeType"] = Value::from(mime);
    inline["data"] = Value::String(data);
    Ok(())
}

fn invalid_image() -> StructuredProxyError {
    StructuredProxyError::new(
        "高清放大未返回有效图片",
        "parse_upstream_response",
        "invalid_image",
        "invalid native upscale image payload",
    )
}

pub(super) fn verify_result_urls(body: &Value) -> Result<()> {
    let all_uploaded = body
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|candidate| candidate.pointer("/content/parts")?.as_array())
        .flatten()
        .filter_map(|part| part.pointer("/inlineData/data"))
        .all(|data| data.as_str().and_then(parse_image_url).is_some());
    if !all_uploaded {
        return Err(StructuredProxyError::new(
            "高清放大结果转存失败",
            "upload_result_image",
            "image_delivery_failed",
            "upscale output=url did not yield an HTTP image URL",
        )
        .into());
    }
    Ok(())
}
