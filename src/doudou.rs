use crate::openai_image::TaskState;
use anyhow::anyhow;
use serde_json::{Map, Value};
use url::Url;

const MODEL: &str = "seedream-5.5";
const MAX_REFERENCE_IMAGES: usize = 10;
const IMAGE_FIELDS: [&str; 3] = ["reference_images", "images", "image"];

pub(crate) fn is_seedream_55_request(body: &Value) -> bool {
    body.get("model").and_then(Value::as_str) == Some(MODEL)
}

pub(crate) fn build_request_body(normalized: &Value) -> anyhow::Result<Value> {
    let object = normalized
        .as_object()
        .ok_or_else(|| anyhow!("DouDou 请求内容必须是 JSON 对象"))?;
    if !is_seedream_55_request(normalized) {
        return Err(anyhow!("DouDou 仅支持 seedream-5.5 模型"));
    }

    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.trim().is_empty())
        .ok_or_else(|| anyhow!("DouDou prompt 必须是非空字符串"))?;

    if let Some(n) = object.get("n")
        && !(n.as_i64() == Some(1) || n.as_u64() == Some(1))
    {
        return Err(anyhow!("DouDou n 只支持整数 1"));
    }

    if let Some(size) = object.get("size") {
        let size = size
            .as_str()
            .ok_or_else(|| anyhow!("DouDou size 必须是字符串，且只支持 1K 或 2K"))?;
        if !is_supported_size(size.trim()) {
            return Err(anyhow!("DouDou size 只支持 1K 或 2K"));
        }
    }

    let aspect_ratio = match object.get("aspect_ratio") {
        None => "1:1".to_string(),
        Some(Value::String(value)) if !value.trim().is_empty() => value.trim().to_string(),
        Some(Value::String(_)) => return Err(anyhow!("DouDou aspect_ratio 必须是非空字符串")),
        Some(_) => return Err(anyhow!("DouDou aspect_ratio 必须是字符串")),
    };
    let images = collect_images(object)?;

    let mut request = Map::new();
    request.insert("model".to_string(), Value::String(MODEL.to_string()));
    request.insert("prompt".to_string(), Value::String(prompt.to_string()));
    request.insert("quality".to_string(), Value::String("2K".to_string()));
    request.insert("aspect_ratio".to_string(), Value::String(aspect_ratio));
    request.insert("n".to_string(), Value::from(1));
    if !images.is_empty() {
        request.insert(
            "images".to_string(),
            Value::Array(images.into_iter().map(Value::String).collect()),
        );
    }

    Ok(Value::Object(request))
}

pub(crate) fn task_id(body: &Value) -> anyhow::Result<String> {
    let object = body
        .as_object()
        .ok_or_else(|| anyhow!("DouDou 任务响应必须是 JSON 对象"))?;
    let raw = object
        .get("id")
        .ok_or_else(|| anyhow!("DouDou 任务响应缺少任务 ID"))?
        .as_str()
        .ok_or_else(|| anyhow!("DouDou 任务 ID 必须是非空字符串"))?;
    let id = raw.trim();
    if id.is_empty() {
        return Err(anyhow!("DouDou 任务 ID 必须是非空字符串"));
    }
    if !id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(anyhow!("DouDou 任务 ID 包含不安全字符"));
    }
    Ok(id.to_string())
}

pub(crate) fn parse_task_state(body: &Value) -> anyhow::Result<TaskState> {
    let object = body
        .as_object()
        .ok_or_else(|| protocol_error("任务响应必须是 JSON 对象"))?;
    let status = match object.get("status") {
        None => None,
        Some(Value::String(status)) => Some(status.trim()),
        Some(_) => return Err(protocol_error("status 必须是字符串")),
    };

    match status {
        None if object.contains_key("data") => {
            Ok(TaskState::Completed(parse_completed_urls(object)?))
        }
        None => Err(protocol_error("缺少 status 字段")),
        Some("queued" | "in_progress" | "pending" | "processing") => Ok(TaskState::Pending),
        Some("completed") => Ok(TaskState::Completed(parse_completed_urls(object)?)),
        Some("failed") => Ok(TaskState::Failed(
            failure_message(object).unwrap_or_else(|| "DouDou 任务失败".to_string()),
        )),
        Some("cancelled" | "canceled") => Ok(TaskState::Failed(
            failure_message(object).unwrap_or_else(|| "DouDou 任务已取消".to_string()),
        )),
        Some(status) => Err(protocol_error(&format!("未知任务状态：{status}"))),
    }
}

fn collect_images(object: &Map<String, Value>) -> anyhow::Result<Vec<String>> {
    let mut images = Vec::new();
    for field in IMAGE_FIELDS {
        let Some(value) = object.get(field) else {
            continue;
        };
        let values = value
            .as_array()
            .ok_or_else(|| anyhow!("DouDou {field} 必须是图片 URL 数组"))?;
        if images.len() + values.len() > MAX_REFERENCE_IMAGES {
            return Err(anyhow!("DouDou 参考图片最多支持 {MAX_REFERENCE_IMAGES} 张"));
        }
        for value in values {
            let image = value
                .as_str()
                .map(str::trim)
                .filter(|image| !image.is_empty())
                .ok_or_else(|| anyhow!("DouDou {field} 中的图片地址必须是非空字符串"))?;
            images.push(image.to_string());
        }
    }
    Ok(images)
}

fn parse_completed_urls(object: &Map<String, Value>) -> anyhow::Result<Vec<String>> {
    let values = object
        .get("data")
        .ok_or_else(|| protocol_error("completed 状态缺少 data 字段"))?
        .as_array()
        .ok_or_else(|| protocol_error("data 必须是数组"))?;
    if values.is_empty() {
        return Err(protocol_error("completed 状态缺少图片 URL"));
    }

    let mut urls = Vec::with_capacity(values.len());
    for value in values {
        let item = value
            .as_object()
            .ok_or_else(|| protocol_error("data 中的图片结果必须是对象"))?;
        let raw = item
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| protocol_error("图片结果缺少非空 URL"))?;
        validate_output_url(raw)?;
        urls.push(raw.to_string());
    }
    Ok(urls)
}

fn validate_output_url(raw: &str) -> anyhow::Result<()> {
    let parsed = Url::parse(raw).map_err(|_| protocol_error("图片 URL 不是有效地址"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none_or(|host| host.trim().is_empty())
    {
        return Err(protocol_error("图片 URL 必须是包含主机名的 HTTP(S) 地址"));
    }
    Ok(())
}

fn failure_message(object: &Map<String, Value>) -> Option<String> {
    let error_message = object.get("error").and_then(|error| error.get("message"));
    [error_message, object.get("error"), object.get("message")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|message| !message.is_empty())
        .map(ToString::to_string)
}

fn is_supported_size(size: &str) -> bool {
    size.eq_ignore_ascii_case("1K") || size.eq_ignore_ascii_case("2K")
}

fn protocol_error(message: &str) -> anyhow::Error {
    anyhow!("DouDou 协议响应错误：{message}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_fixed_doudou_payload_and_drops_source_fields() {
        let body = json!({
            "model": "seedream-5.5",
            "prompt": "draw a cat",
            "size": "1K",
            "n": 1,
            "aspect_ratio": "3:2",
            "reference_images": ["https://img.example.com/reference.png"],
            "response_format": "url",
            "seed": 42
        });
        assert_eq!(
            build_request_body(&body).unwrap(),
            json!({
                "model": "seedream-5.5",
                "prompt": "draw a cat",
                "quality": "2K",
                "aspect_ratio": "3:2",
                "n": 1,
                "images": ["https://img.example.com/reference.png"]
            })
        );
    }

    #[test]
    fn parses_sync_and_async_task_states() {
        assert!(matches!(
            parse_task_state(&json!({"data": [{"url": "https://api.7887.mom/a.png"}]})),
            Ok(TaskState::Completed(urls))
                if urls == vec!["https://api.7887.mom/a.png".to_string()]
        ));
        assert!(matches!(
            parse_task_state(&json!({"status": "in_progress"})),
            Ok(TaskState::Pending)
        ));
        assert!(matches!(
            parse_task_state(&json!({
                "status": "completed",
                "metadata": {"url": "https://evil.example/ignored.png"},
                "data": [{"url": "https://api.7887.mom/a.png"}]
            })),
            Ok(TaskState::Completed(_))
        ));
    }

    #[test]
    fn rejects_unsafe_task_ids_and_invalid_output_urls() {
        assert!(task_id(&json!({"id": "../secret"})).is_err());
        assert!(
            parse_task_state(&json!({
                "status": "completed",
                "data": [{"url": "data:image/png;base64,AAAA"}]
            }))
            .is_err()
        );
    }
}
