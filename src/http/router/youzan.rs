use super::*;
use Rejection::{Invalid, Unsupported};

const MAX_PROMPT_CHARS: usize = 20_000;
const MAX_URL_CHARS: usize = 2_048;
const MAX_NB3_REFERENCES: usize = 14;

pub(super) enum Rejection {
    Invalid(&'static str),
    Unsupported(&'static str),
}

impl Rejection {
    pub(super) fn response(self, entry: AdminLogEntry) -> (Response, AdminLogEntry) {
        let (status, stage, kind, message) = match self {
            Invalid(reason) => (
                StatusCode::BAD_REQUEST,
                "validate_request",
                "invalid_request",
                reason.to_owned(),
            ),
            Unsupported(reason) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "select_upstream",
                "unsupported_image_request",
                format!("当前上游渠道{reason}，请重试其他渠道"),
            ),
        };
        gemini_proxy_error_response(entry, status, &message, stage, kind, &message)
    }
}

pub(super) fn is_seedream(base_url: &str, body: &Value) -> bool {
    body["model"] == "seedream-5.5" && crate::provider::is_youzan_base_url(base_url)
}

pub(super) fn seedream(body: &Value) -> Result<Value, Rejection> {
    let prompt = body["prompt"]
        .as_str()
        .ok_or(Invalid("prompt 必须是非空字符串"))?;
    let quality = field(body, "size", "2K")?.to_ascii_uppercase();
    if !matches!(quality.as_str(), "1K" | "2K") {
        return Err(Unsupported("的 Seedream 5.5 仅支持 1K、2K"));
    }
    let ratio = field(body, "aspect_ratio", "1:1")?;
    if crate::openai_image::seedream_2k_dimensions(ratio).is_none() {
        return Err(Unsupported("的 Seedream 5.5 不支持该画幅"));
    }
    if let Some(count) = body.get("n") {
        require_single_image(count)?;
    }
    for key in ["watermark", "stream"] {
        match body.get(key) {
            None => {}
            Some(v) if v == false || v == 0 || v == "false" || v == "0" => {}
            Some(v) if v == true || v == 1 || v == "true" || v == "1" => {
                return Err(Unsupported("不支持开启水印或流式输出"));
            }
            Some(_) => return Err(Invalid("watermark 和 stream 必须是布尔值或 0、1")),
        }
    }
    if !field(body, "response_format", "url")?.eq_ignore_ascii_case("url")
        || has_other_fields(
            body,
            &[
                "model",
                "prompt",
                "size",
                "aspect_ratio",
                "n",
                "response_format",
                "stream",
                "watermark",
                "image",
                "images",
                "reference_images",
            ],
        )
    {
        return Err(Unsupported("不支持该 Seedream 5.5 请求参数"));
    }
    let mut refs = Vec::new();
    for key in crate::openai_image::IMAGE_FIELD_ALIASES {
        if let Some(images) = body.get(key) {
            for image in images.as_array().ok_or(Invalid("参考图片必须是数组"))? {
                add_reference(&mut refs, image, MAX_OPENAI_REFERENCE_IMAGES)?;
            }
        }
    }
    images_request("o-seedream-5.5", prompt, &quality, ratio, refs)
}

pub(super) fn nb3(body: &Value, output_mode: OutputMode) -> Result<(Value, OutputMode), Rejection> {
    let generation = alias(body, "generationConfig", "generation_config")?;
    let config = alias(generation, "imageConfig", "image_config")?;
    if (!generation.is_null() && !generation.is_object())
        || (!config.is_null() && !config.is_object())
    {
        return Err(Invalid("generationConfig 和 imageConfig 必须是对象"));
    }
    let thinking = alias(generation, "thinkingConfig", "thinking_config")?;
    if !thinking.is_null() && !thinking.is_object() {
        return Err(Invalid("thinkingConfig 必须是对象"));
    }
    let count = alias(generation, "candidateCount", "candidate_count")?;
    if !count.is_null() {
        require_single_image(count)?;
    }
    let modes = alias(generation, "responseModalities", "response_modalities")?;
    if !modes.is_null() {
        let modes = modes
            .as_array()
            .filter(|modes| modes.iter().all(Value::is_string))
            .ok_or(Invalid("responseModalities 必须是字符串数组"))?;
        if !matches!(modes.as_slice(), [mode] if mode == "IMAGE") {
            return Err(Unsupported("仅支持 IMAGE 响应模态"));
        }
    }
    if has_other_fields(
        body,
        &[
            "contents",
            "generationConfig",
            "generation_config",
            "output",
        ],
    ) || has_other_fields(
        generation,
        &[
            "imageConfig",
            "image_config",
            "responseModalities",
            "response_modalities",
            "candidateCount",
            "candidate_count",
            "thinkingConfig",
            "thinking_config",
        ],
    ) || has_other_fields(thinking, &["thinkingLevel", "thinking_level"])
    {
        return Err(Unsupported("不支持该额外生成参数"));
    }
    let (quality, ratio) = nb3_options(config)?;
    let mut refs = Vec::new();
    let mut texts = Vec::new();
    for content in body["contents"]
        .as_array()
        .ok_or(Invalid("contents 必须是数组"))?
    {
        if content.get("role").is_some_and(|role| role != "user") {
            return Err(Unsupported("不支持多角色对话生图"));
        }
        for part in content["parts"]
            .as_array()
            .ok_or(Invalid("parts 必须是数组"))?
        {
            if let Some(text) = part.get("text") {
                let text = text.as_str().ok_or(Invalid("提示词必须是字符串"))?;
                if !text.trim().is_empty() {
                    texts.push(text);
                }
            }
            if let Some(image) = nb3_reference(part)? {
                add_reference(&mut refs, image, MAX_NB3_REFERENCES)?;
            }
        }
    }
    let output_mode = if config["output"]
        .as_str()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("url"))
    {
        OutputMode::Url
    } else {
        output_mode
    };
    let payload = images_request("o-nano-banana-3", &texts.join("\n"), &quality, ratio, refs)?;
    Ok((payload, output_mode))
}

fn nb3_options(config: &Value) -> Result<(String, &str), Rejection> {
    if !config["task"].is_null() {
        return Err(Unsupported("仅支持普通生图和参考图编辑，不支持该图片任务"));
    }
    let quality = alias(config, "imageSize", "image_size")?;
    let quality = if quality.is_null() {
        "4K".to_string()
    } else {
        quality
            .as_str()
            .ok_or(Invalid("图片分辨率必须是字符串"))?
            .trim()
            .to_ascii_uppercase()
    };
    if !matches!(quality.as_str(), "1K" | "2K" | "4K") {
        return Err(Unsupported("的全能图片 3 仅支持 1K、2K、4K"));
    }
    let ratio = alias(config, "aspectRatio", "aspect_ratio")?;
    let ratio = if ratio.is_null() {
        "1:1"
    } else {
        ratio.as_str().ok_or(Invalid("画幅必须是字符串"))?.trim()
    };
    if crate::openai_image::seedream_2k_dimensions(ratio).is_none()
        && !matches!(ratio, "4:5" | "5:4" | "4:1" | "1:4" | "8:1" | "1:8")
    {
        return Err(Unsupported("的全能图片 3 不支持该画幅"));
    }
    if !matches!(
        field(config, "background", "AUTO")?
            .to_ascii_uppercase()
            .as_str(),
        "AUTO" | "OPAQUE"
    ) {
        return Err(Unsupported("不支持透明背景或该背景设置"));
    }
    if has_other_fields(
        config,
        &[
            "imageSize",
            "image_size",
            "aspectRatio",
            "aspect_ratio",
            "background",
            "output",
            "task",
        ],
    ) {
        return Err(Unsupported("不支持该图片配置"));
    }
    Ok((quality, ratio))
}

fn nb3_reference(part: &Value) -> Result<Option<&Value>, Rejection> {
    let inline = alias(part, "inlineData", "inline_data")?;
    let file = alias(part, "fileData", "file_data")?;
    let (source, data) = match (inline.is_null(), file.is_null()) {
        (false, true) => (inline, &inline["data"]),
        (true, false) => (file, alias(file, "fileUri", "file_uri")?),
        (true, true) if part.get("text").is_some() => return Ok(None),
        (true, true) => return Err(Unsupported("仅支持文本和图片输入")),
        (false, false) => return Err(Invalid("每个 part 只能提供一种图片来源")),
    };
    let mime = alias(source, "mimeType", "mime_type")?;
    if !mime.is_null()
        && !mime
            .as_str()
            .is_some_and(|m| m.starts_with("image/") || m == "application/octet-stream")
    {
        return Err(Unsupported("仅支持图片参考素材"));
    }
    Ok(Some(data))
}

fn require_single_image(value: &Value) -> Result<(), Rejection> {
    match value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
    {
        Some(1) => Ok(()),
        Some(2..) => Err(Unsupported("每次只能生成一张图片")),
        _ => Err(Invalid("图片数量必须是正整数")),
    }
}

fn has_other_fields(obj: &Value, allowed: &[&str]) -> bool {
    obj.as_object()
        .is_some_and(|map| map.keys().any(|key| !allowed.contains(&key.as_str())))
}

fn alias<'a>(obj: &'a Value, camel: &str, snake: &str) -> Result<&'a Value, Rejection> {
    match (obj.get(camel), obj.get(snake)) {
        (Some(a), Some(b)) if a != b => Err(Invalid("同一图片参数的设置冲突")),
        (Some(value), _) | (_, Some(value)) => Ok(value),
        _ => Ok(&Value::Null),
    }
}

fn field<'a>(config: &'a Value, name: &str, default: &'a str) -> Result<&'a str, Rejection> {
    match config.get(name) {
        Some(value) => value
            .as_str()
            .map(str::trim)
            .ok_or(Invalid("图片参数必须是字符串")),
        None => Ok(default),
    }
}

fn add_reference<'a>(
    refs: &mut Vec<&'a str>,
    value: &'a Value,
    limit: usize,
) -> Result<(), Rejection> {
    let raw = value.as_str().ok_or(Invalid("参考图片缺少地址"))?;
    if refs.len() == limit {
        return Err(Unsupported("的参考图数量超限"));
    }
    if raw.chars().count() > MAX_URL_CHARS || refs.contains(&raw) {
        return Err(Unsupported(
            "要求参考图地址互不重复且每条不超过 2048 个字符",
        ));
    }
    if !raw.starts_with("https://")
        || raw.chars().any(char::is_whitespace)
        || !Url::parse(raw).is_ok_and(|url| {
            url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && !crate::image_io::is_forbidden_fetch_target(&url)
        })
    {
        return Err(Unsupported("仅支持公网 HTTPS 参考图片直链"));
    }
    refs.push(raw);
    Ok(())
}

fn images_request(
    model: &str,
    prompt: &str,
    quality: &str,
    ratio: &str,
    refs: Vec<&str>,
) -> Result<Value, Rejection> {
    if prompt.trim().is_empty() {
        return Err(Invalid("生图需要非空提示词"));
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(Unsupported("的提示词最多支持 20000 个字符"));
    }
    let mut request = json!({
        "model": model, "prompt": prompt, "quality": quality, "aspectRatio": ratio,
        "n": 1, "response_format": "url"
    });
    if !refs.is_empty() {
        request["referenceUrls"] = json!(refs);
    }
    Ok(request)
}
