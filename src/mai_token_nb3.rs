use serde_json::{Map, Value, json};
use url::Url;

use crate::response_rewrite::OutputMode;
use crate::upload::validate_base64_image;
use crate::upstream::request_image_sizes;

pub(crate) const MODEL_PATH: &str = "/v1beta/models/gemini-nano-banana-3:generateContent";
const MODEL: &str = "gemini-nano-banana-3";
const MAX_GENERATION_REFERENCES: usize = 14;
const MAX_UPSCALE_IMAGES: usize = crate::request_scan::MAX_INLINE_DATA_URLS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Images,
    Upscale,
    SvgLayering,
    UnsupportedTransparent8k,
    Passthrough,
}

pub(crate) fn route(body: &Value) -> Result<Route, &'static str> {
    let config = image_config(body);
    let supported_task = match config.get("task") {
        None | Some(Value::Null) => Route::Images,
        Some(task) => match task.as_str() {
            Some("UPSCALE") => Route::Upscale,
            Some("SVG_LAYERING") => return Ok(Route::SvgLayering),
            _ => return Ok(Route::Passthrough),
        },
    };
    if config["background"]
        .as_str()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("TRANSPARENT"))
        && image_size(body)?.is_some_and(|size| size.eq_ignore_ascii_case("8K"))
    {
        return Ok(Route::UnsupportedTransparent8k);
    }
    Ok(supported_task)
}

pub(crate) fn images_request(
    mut body: Value,
    output_mode: OutputMode,
) -> Result<Value, &'static str> {
    let config = image_config(&body);
    let size = config
        .get("aspectRatio")
        .or_else(|| config.get("aspect_ratio"));
    let mut request = json!({
        "model": MODEL, "n": 1,
        "size": size.and_then(Value::as_str).unwrap_or("auto"),
        "response_format": match output_mode {
            OutputMode::Url => "url",
            OutputMode::Base64 => "b64_json",
        }
    });
    if let Some(target) = image_size(&body)? {
        let resolution = target.to_ascii_lowercase();
        if !matches!(resolution.as_str(), "1k" | "2k" | "4k" | "8k") {
            return Err("生图分辨率只支持 1K、2K、4K 或 8K");
        }
        request["resolution"] = Value::String(resolution);
    }
    if let Some(background) = config.get("background") {
        let background = background
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match background.as_str() {
            "transparent" => request["output_format"] = "png".into(),
            "opaque" | "auto" => {}
            _ => return Err("生图背景只支持 TRANSPARENT、OPAQUE 或 AUTO"),
        }
        request["background"] = Value::String(background);
    }

    let mut prompt = String::new();
    let mut images = Vec::new();
    for (user, part) in content_parts(&mut body) {
        if user
            && let Some(Value::String(text)) = part.remove("text")
            && !text.trim().is_empty()
        {
            if prompt.is_empty() {
                prompt = text;
            } else {
                prompt.push('\n');
                prompt.push_str(&text);
            }
        }
        if let Some(image) = reference(part)? {
            if images.len() == MAX_GENERATION_REFERENCES {
                return Err("生图最多支持 14 张参考图片");
            }
            images.push(Value::String(image.into_images_input()));
        }
    }
    if prompt.is_empty() {
        return Err("生图需要非空提示词");
    }
    request["prompt"] = Value::String(prompt);
    if !images.is_empty() {
        request["images"] = Value::Array(images);
    }
    Ok(request)
}

pub(crate) fn upscale_request(mut body: Value) -> Result<(Value, usize), &'static str> {
    let mut parts = Vec::new();
    for (_, part) in content_parts(&mut body) {
        if let Some(image) = reference(part)?.and_then(Reference::into_native_part) {
            if parts.len() == MAX_UPSCALE_IMAGES {
                return Err("高清放大最多支持 10 张图片");
            }
            parts.push(image);
        }
    }
    let count = parts.len();
    if count == 0 {
        return Err("高清放大需要至少一张图片");
    }
    let target = image_size(&body)?.unwrap_or_default().to_ascii_uppercase();
    if !matches!(target.as_str(), "2K" | "4K" | "8K") {
        return Err("高清放大分辨率只支持 2K、4K 或 8K");
    }
    let mut request = json!({
        "contents": [{"role": "user"}],
        "generationConfig": {
            "responseModalities": ["IMAGE"],
            "imageConfig": {"task": "UPSCALE", "imageSize": target}
        }
    });
    request["contents"][0]["parts"] = Value::Array(parts);
    Ok((request, count))
}

fn image_config(body: &Value) -> &Value {
    body.pointer("/generationConfig/imageConfig")
        .or_else(|| body.pointer("/generation_config/image_config"))
        .unwrap_or(&Value::Null)
}

fn image_size(body: &Value) -> Result<Option<&str>, &'static str> {
    let mut sizes = request_image_sizes(body);
    let Some(first) = sizes.next() else {
        return Ok(None);
    };
    let size = first.as_str().ok_or("图片分辨率必须是字符串")?.trim();
    if sizes.any(|other| {
        !other
            .as_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case(size))
    }) {
        return Err("图片分辨率设置冲突，请只指定一个档位");
    }
    Ok(Some(size))
}

fn content_parts(body: &mut Value) -> impl Iterator<Item = (bool, &mut Map<String, Value>)> {
    body.get_mut("contents")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .flat_map(|content| {
            let user = matches!(
                content.get("role").and_then(Value::as_str),
                None | Some("user")
            );
            content
                .get_mut("parts")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object_mut)
                .map(move |part| (user, part))
        })
}

enum Reference {
    Url(String),
    Inline {
        data: String,
        mime: String,
        detected: Option<&'static str>,
    },
}

impl Reference {
    fn into_images_input(self) -> String {
        match self {
            Self::Url(url) => url,
            Self::Inline { mut data, mime, .. } => {
                let prefix = format!("data:{mime};base64,");
                data.reserve_exact(prefix.len());
                data.insert_str(0, &prefix);
                data
            }
        }
    }

    fn into_native_part(self) -> Option<Value> {
        // URL 的完整 inlineData 会由现有物化器用实取图片的信息替换。
        let mut part = json!({"inlineData": {}});
        let data = match self {
            Self::Url(url) => url,
            Self::Inline {
                data,
                mime,
                detected,
            } => {
                part["inlineData"]["mimeType"] = match detected {
                    Some(detected) => Value::from(detected),
                    None if crate::image_io::upscale_image_format(&mime).is_some() => return None,
                    None => Value::String(mime),
                };
                data
            }
        };
        part["inlineData"]["data"] = Value::String(data);
        Some(part)
    }
}

fn reference(part: &mut Map<String, Value>) -> Result<Option<Reference>, &'static str> {
    let (mut source, is_file) = if let Some(inline) = part
        .remove("inlineData")
        .or_else(|| part.remove("inline_data"))
    {
        (inline, false)
    } else if let Some(file) = part.remove("fileData").or_else(|| part.remove("file_data")) {
        (file, true)
    } else {
        return Ok(None);
    };
    let source = source.as_object_mut().ok_or("参考图片格式无效")?;
    let mime = source
        .get("mimeType")
        .or_else(|| source.get("mime_type"))
        .map(|value| {
            value
                .as_str()
                .and_then(|raw| raw.parse::<mime::Mime>().ok())
                .ok_or("参考图片 MIME 类型无效")
        })
        .transpose()?;
    if mime.as_ref().is_some_and(|mime| {
        mime.type_() != mime::IMAGE && mime.essence_str() != "application/octet-stream"
    }) {
        return Ok(None);
    }
    let data = if is_file {
        source
            .remove("fileUri")
            .or_else(|| source.remove("file_uri"))
    } else {
        source.remove("data")
    };
    let Some(Value::String(data)) = data else {
        return Err("参考图片缺少数据");
    };
    if data.starts_with("https://") || data.starts_with("http://") {
        let url = Url::parse(&data)
            .ok()
            .filter(Url::has_host)
            .ok_or("参考图片需要完整的 HTTP(S) 地址")?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err("参考图片地址不能包含用户名或密码");
        }
        return Ok(Some(Reference::Url(data)));
    }
    if is_file {
        return Err("参考图片需要完整的 HTTP(S) 地址");
    }
    if data.is_empty() {
        return Err("参考图片缺少数据");
    }
    let detected = validate_base64_image(&data).map_err(|_| "内联参考图片的 Base64 数据无效")?;
    let mime = mime
        .as_ref()
        .filter(|mime| mime.type_() == mime::IMAGE)
        .map(|mime| mime.essence_str())
        .or(detected)
        .ok_or("内联参考图片缺少图片 MIME 类型")?;
    Ok(Some(Reference::Inline {
        data,
        mime: mime.to_owned(),
        detected,
    }))
}

#[cfg(test)]
mod tests;
