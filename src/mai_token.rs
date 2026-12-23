use anyhow::{Result, anyhow};
use serde_json::{Map, Value};
use url::Url;

pub use crate::openai_image::TaskState;

pub const MAX_REFERENCE_IMAGES: usize = 10;

const MODEL: &str = "seedream-5.5";
const SUPPORTED_MODELS: [&str; 3] = [MODEL, "doubao-seedream-5-0", "seedream-5-pro"];
const ALLOWED_RATIOS: [&str; 11] = [
    "1:1", "16:9", "9:16", "4:3", "3:4", "5:4", "4:5", "3:2", "2:3", "21:9", "auto",
];

const OFFICE_INPUT_MODEL: &str = "seedream-5.5-office";
const OFFICE_UPSTREAM_MODEL: &str = "doubao-seedream-5.5";
const OFFICE_MAX_PROMPT_CHARS: usize = 5000;
const OFFICE_MAX_EDGE: u32 = 8192;
const OFFICE_MAX_PIXELS: u64 = 16_777_216;
const OFFICE_1_5K_MAX_PIXELS: u64 = 2_610_000;
const OFFICE_2K_MAX_PIXELS: u64 = 6_000_000;
const OFFICE_MAX_ASPECT_RATIO: u32 = 16;
const OFFICE_ALLOWED_RATIOS: [&str; 8] =
    ["1:1", "4:3", "3:4", "16:9", "9:16", "3:2", "2:3", "21:9"];

pub fn is_seedream_55_request(body: &Value) -> bool {
    body.get("model")
        .and_then(Value::as_str)
        .is_some_and(|model| SUPPORTED_MODELS.contains(&model))
}

pub fn is_seedream_55_office_request(body: &Value) -> bool {
    body.get("model")
        .and_then(Value::as_str)
        .is_some_and(|model| model.trim().eq_ignore_ascii_case(OFFICE_INPUT_MODEL))
}

pub fn build_request_body(body: &Value) -> Result<Value> {
    let object = body
        .as_object()
        .ok_or_else(|| anyhow!("MAI 请求内容必须是 JSON 对象"))?;

    if !is_seedream_55_request(body) {
        return Err(anyhow!("MAI model 仅支持 {}", SUPPORTED_MODELS.join("、")));
    }

    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.trim().is_empty())
        .ok_or_else(|| anyhow!("MAI prompt 必须是非空字符串"))?;

    if let Some(n) = object.get("n")
        && !(n.as_i64() == Some(1) || n.as_u64() == Some(1))
    {
        return Err(anyhow!("MAI n 只支持整数 1"));
    }

    if let Some(size) = object.get("size") {
        let size = size
            .as_str()
            .ok_or_else(|| anyhow!("MAI size 必须是字符串，且只支持 1K 或 2K"))?;
        if !size.eq_ignore_ascii_case("1K") && !size.eq_ignore_ascii_case("2K") {
            return Err(anyhow!("MAI size 只支持 1K 或 2K，不支持 4K"));
        }
    }

    let ratio = match object.get("aspect_ratio") {
        None => "1:1",
        Some(Value::String(ratio)) if ALLOWED_RATIOS.contains(&ratio.as_str()) => ratio,
        Some(Value::String(_)) => {
            return Err(anyhow!("MAI aspect_ratio 不是支持的比例"));
        }
        Some(_) => return Err(anyhow!("MAI aspect_ratio 必须是字符串")),
    };

    let image_urls = collect_references(object, false)?;

    if let Some(seed) = object.get("seed")
        && !(seed.is_i64() || seed.is_u64())
    {
        return Err(anyhow!("MAI seed 只允许整数"));
    }

    let mut request = Map::new();
    request.insert("model".to_string(), Value::String(MODEL.to_string()));
    request.insert("prompt".to_string(), Value::String(prompt.to_string()));
    request.insert("n".to_string(), Value::from(1));
    request.insert("aspect_ratio".to_string(), Value::String(ratio.to_string()));
    request.insert("quality".to_string(), Value::String("1440p".to_string()));
    if !image_urls.is_empty() {
        request.insert(
            "image_urls".to_string(),
            Value::Array(image_urls.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(seed) = object.get("seed") {
        request.insert("seed".to_string(), seed.clone());
    }

    Ok(Value::Object(request))
}

pub fn task_id(body: &Value) -> Result<String> {
    let object = body
        .as_object()
        .ok_or_else(|| anyhow!("MAI 任务响应必须是 JSON 对象"))?;
    let mut invalid_field = None;

    for field in ["id", "task_id"] {
        match object.get(field) {
            Some(Value::String(value)) if !value.trim().is_empty() => return Ok(value.clone()),
            Some(_) => invalid_field = Some(field),
            None => {}
        }
    }

    if let Some(field) = invalid_field {
        return Err(anyhow!("MAI 任务响应中的 {field} 必须是非空字符串"));
    }
    Err(anyhow!("MAI 任务响应缺少非空任务 ID"))
}

pub fn parse_task_state(body: &Value) -> Result<TaskState> {
    let object = body
        .as_object()
        .ok_or_else(|| protocol_error("任务响应必须是 JSON 对象"))?;
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error("缺少字符串 status 字段"))?;

    match status {
        "queued" | "in_progress" | "processing" => Ok(TaskState::Pending),
        "unknown" => Ok(TaskState::Unknown),
        "completed" => Ok(TaskState::Completed(parse_completed_urls(object)?)),
        "failed" => Ok(TaskState::Failed(
            failure_reason(object).unwrap_or_else(|| "任务失败".to_string()),
        )),
        _ => Err(protocol_error(&format!("未知任务状态：{status}"))),
    }
}

fn collect_references(object: &Map<String, Value>, office: bool) -> Result<Vec<String>> {
    let (protocol, fields, array_type, string_type): (_, &[_], _, _) = if office {
        (
            "MAI Office",
            &["image_urls", "reference_images", "images", "image"],
            "图片数组",
            "非空字符串",
        )
    } else {
        (
            "MAI",
            &["reference_images", "images", "image"],
            "图片 URL 数组",
            "字符串",
        )
    };
    let mut image_urls = Vec::new();

    for &field in fields {
        let Some(value) = object.get(field) else {
            continue;
        };
        let images = value
            .as_array()
            .ok_or_else(|| anyhow!("{protocol} {field} 必须是{array_type}"))?;
        for image in images {
            if image_urls.len() == MAX_REFERENCE_IMAGES {
                return Err(anyhow!(
                    "{protocol} 参考图片最多支持 {MAX_REFERENCE_IMAGES} 张"
                ));
            }
            let source = image
                .as_str()
                .map(|source| if office { source.trim() } else { source })
                .filter(|source| !office || !source.is_empty())
                .ok_or_else(|| anyhow!("{protocol} {field} 中的图片地址必须是{string_type}"))?;
            if !office || !is_data_image_url(source) {
                validate_http_url(source, &format!("{protocol} 参考图片"))?;
            }
            image_urls.push(source.to_string());
        }
    }

    Ok(image_urls)
}

fn parse_completed_urls(object: &Map<String, Value>) -> Result<Vec<String>> {
    let url = object
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("url"))
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| protocol_error("completed 状态缺少非空 metadata.url"))?;
    validate_http_url(url, "MAI 完成结果图片")
        .map_err(|_| protocol_error("completed 状态包含非法图片 URL"))?;
    Ok(vec![url.to_string()])
}

fn failure_reason(object: &Map<String, Value>) -> Option<String> {
    let candidates = [
        object
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str),
        object.get("error").and_then(Value::as_str),
        object.get("message").and_then(Value::as_str),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|message| !message.is_empty())
        .map(str::to_string)
}

fn validate_http_url(raw: &str, subject: &str) -> Result<()> {
    let parsed = Url::parse(raw).map_err(|_| anyhow!("{subject}必须是完整 URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(anyhow!("{subject} URL 必须使用 http 或 https"));
    }
    if parsed.host_str().is_none_or(|host| host.trim().is_empty()) {
        return Err(anyhow!("{subject} URL 缺少主机名"));
    }
    Ok(())
}

fn protocol_error(message: &str) -> anyhow::Error {
    anyhow!("MAI 协议响应错误：{message}")
}

pub fn build_office_request_body(body: &Value) -> Result<Value> {
    let object = body
        .as_object()
        .ok_or_else(|| anyhow!("MAI Office 请求内容必须是 JSON 对象"))?;

    if !is_seedream_55_office_request(body) {
        return Err(anyhow!("MAI Office model 仅支持 {OFFICE_INPUT_MODEL}"));
    }

    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .ok_or_else(|| anyhow!("MAI Office prompt 必须是非空字符串"))?;
    if prompt.chars().count() > OFFICE_MAX_PROMPT_CHARS {
        return Err(anyhow!(
            "MAI Office prompt 长度不能超过 {OFFICE_MAX_PROMPT_CHARS} 字符"
        ));
    }

    if let Some(n) = object.get("n")
        && !(n.as_i64() == Some(1) || n.as_u64() == Some(1))
    {
        return Err(anyhow!("MAI Office n 只支持整数 1"));
    }

    if let Some(response_format) = object.get("response_format") {
        let value = response_format
            .as_str()
            .map(str::trim)
            .ok_or_else(|| anyhow!("MAI Office response_format 必须是字符串"))?;
        if !value.eq_ignore_ascii_case("url") {
            return Err(anyhow!("MAI Office response_format 只支持 url"));
        }
    }

    let watermark = match object.get("watermark") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(anyhow!("MAI Office watermark 必须是布尔值")),
    };

    let output_format = match object.get("output_format") {
        None => None,
        Some(Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "png" => Some("png"),
            "jpeg" | "jpg" => Some("jpeg"),
            _ => {
                return Err(anyhow!("MAI Office output_format 只支持 png 或 jpeg"));
            }
        },
        Some(_) => return Err(anyhow!("MAI Office output_format 必须是字符串")),
    };

    let background = match object.get("background") {
        None => None,
        Some(Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some("auto"),
            "opaque" => Some("opaque"),
            _ => {
                return Err(anyhow!(
                    "MAI Office background 只支持 auto 或 opaque，不支持透明背景"
                ));
            }
        },
        Some(_) => return Err(anyhow!("MAI Office background 必须是字符串")),
    };

    let resolution = parse_office_resolution_fields(object)?;
    let ratio = parse_office_ratio_fields(object)?;
    let (resolved_size, resolved_resolution) =
        resolve_office_dimensions(object.get("size"), resolution.as_deref(), ratio.as_deref())?;

    let image_urls = collect_references(object, true)?;

    let mut request = Map::new();
    request.insert(
        "model".to_string(),
        Value::String(OFFICE_UPSTREAM_MODEL.to_string()),
    );
    request.insert("prompt".to_string(), Value::String(prompt.to_string()));
    request.insert("n".to_string(), Value::from(1));
    request.insert("async".to_string(), Value::Bool(true));
    request.insert(
        "response_format".to_string(),
        Value::String("url".to_string()),
    );
    request.insert("watermark".to_string(), Value::Bool(watermark));
    if let Some(size) = resolved_size {
        request.insert("size".to_string(), Value::String(size));
    }
    if let Some(resolution) = resolved_resolution {
        request.insert("resolution".to_string(), Value::String(resolution));
    }
    if let Some(output_format) = output_format {
        request.insert(
            "output_format".to_string(),
            Value::String(output_format.to_string()),
        );
    }
    if let Some(background) = background {
        request.insert(
            "background".to_string(),
            Value::String(background.to_string()),
        );
    }
    if !image_urls.is_empty() {
        request.insert(
            "image_urls".to_string(),
            Value::Array(image_urls.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(options) = object.get("optimize_prompt_options") {
        if !options.is_object() {
            return Err(anyhow!(
                "MAI Office optimize_prompt_options 必须是 JSON 对象"
            ));
        }
        request.insert("optimize_prompt_options".to_string(), options.clone());
    }

    Ok(Value::Object(request))
}

pub fn office_task_id(body: &Value) -> Result<String> {
    let object = body
        .as_object()
        .ok_or_else(|| anyhow!("MAI Office 任务响应必须是 JSON 对象"))?;
    let mut invalid_field = None;

    for field in ["task_id", "id"] {
        match object.get(field) {
            Some(Value::String(raw)) => {
                let id = raw.trim();
                if id.is_empty() {
                    invalid_field = Some(field);
                    continue;
                }
                if !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
                {
                    return Err(anyhow!("MAI Office 任务 ID 包含不安全字符"));
                }
                return Ok(id.to_string());
            }
            Some(_) => invalid_field = Some(field),
            None => {}
        }
    }

    if let Some(field) = invalid_field {
        return Err(anyhow!("MAI Office 任务响应中的 {field} 必须是非空字符串"));
    }
    Err(anyhow!("MAI Office 任务响应缺少非空任务 ID"))
}

pub fn parse_office_task_state(body: &Value) -> Result<TaskState> {
    let object = body
        .as_object()
        .ok_or_else(|| protocol_error("任务响应必须是 JSON 对象"))?;
    let status = match object.get("status") {
        None => None,
        Some(Value::String(status)) => Some(status.trim()),
        Some(_) => return Err(protocol_error("status 必须是字符串")),
    };

    match status {
        None if object.contains_key("data") || object.contains_key("urls") => {
            Ok(TaskState::Completed(parse_office_completed_urls(object)?))
        }
        None => Err(protocol_error("缺少 status 字段")),
        Some("queued" | "in_progress" | "pending" | "processing") => Ok(TaskState::Pending),
        Some("unknown") => Ok(TaskState::Unknown),
        Some("completed" | "succeeded") => {
            Ok(TaskState::Completed(parse_office_completed_urls(object)?))
        }
        Some("failed") => Ok(TaskState::Failed(
            failure_reason(object).unwrap_or_else(|| "任务失败".to_string()),
        )),
        Some("cancelled" | "canceled") => Ok(TaskState::Failed(
            failure_reason(object).unwrap_or_else(|| "任务已取消".to_string()),
        )),
        Some(status) => Err(protocol_error(&format!("未知任务状态：{status}"))),
    }
}

fn parse_office_completed_urls(object: &Map<String, Value>) -> Result<Vec<String>> {
    if let Some(data) = object.get("data")
        && !data.is_null()
    {
        let values = data
            .as_array()
            .ok_or_else(|| protocol_error("completed 状态 data 必须是数组"))?;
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
                .ok_or_else(|| protocol_error("图片结果缺少非空 url"))?;
            validate_http_url(raw, "MAI Office 完成结果图片")
                .map_err(|_| protocol_error("completed 状态包含非法图片 URL"))?;
            urls.push(raw.to_string());
        }
        if !urls.is_empty() {
            return Ok(urls);
        }
    }

    if let Some(urls_value) = object.get("urls")
        && !urls_value.is_null()
    {
        let values = urls_value
            .as_array()
            .ok_or_else(|| protocol_error("completed 状态 urls 必须是数组"))?;
        let mut urls = Vec::with_capacity(values.len());
        for value in values {
            let raw = value
                .as_str()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| protocol_error("urls 中的图片地址必须是非空字符串"))?;
            validate_http_url(raw, "MAI Office 完成结果图片")
                .map_err(|_| protocol_error("completed 状态包含非法图片 URL"))?;
            urls.push(raw.to_string());
        }
        if !urls.is_empty() {
            return Ok(urls);
        }
    }

    Err(protocol_error("completed 状态缺少非空图片 URL"))
}

fn upgrade_legacy_office_tier(raw: &str) -> Option<&'static str> {
    raw.trim().eq_ignore_ascii_case("1K").then_some("1.5K")
}

pub(crate) fn upgrade_direct_office_request(body: &mut Value) {
    if body["model"] != OFFICE_UPSTREAM_MODEL {
        return;
    }
    for field in ["size", "resolution", "output_resolution"] {
        if let Some(Value::String(raw)) = body.get_mut(field)
            && let Some(tier) = upgrade_legacy_office_tier(raw)
        {
            *raw = tier.to_string();
        }
    }
}

fn normalize_office_tier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1.5k" => Some("1.5K"),
        "2k" => Some("2K"),
        "3k" => Some("3K"),
        "auto" => Some("auto"),
        _ => upgrade_legacy_office_tier(raw),
    }
}

fn parse_office_resolution_fields(object: &Map<String, Value>) -> Result<Option<String>> {
    let mut resolved: Option<&'static str> = None;
    for field in ["resolution", "output_resolution"] {
        let Some(value) = object.get(field) else {
            continue;
        };
        let raw = value
            .as_str()
            .ok_or_else(|| anyhow!("MAI Office {field} 必须是字符串"))?;
        let tier = normalize_office_tier(raw).ok_or_else(|| {
            anyhow!("MAI Office {field} 仅支持 1K、1.5K、2K、3K 或 auto，不支持 {raw}")
        })?;
        if let Some(prev) = resolved
            && prev != tier
            && prev != "auto"
            && tier != "auto"
        {
            return Err(anyhow!("MAI Office resolution 与 output_resolution 冲突"));
        }
        if resolved.is_none() || resolved == Some("auto") {
            resolved = Some(tier);
        }
    }
    Ok(resolved.map(str::to_string))
}

fn parse_office_ratio_fields(object: &Map<String, Value>) -> Result<Option<String>> {
    let mut resolved: Option<String> = None;
    for field in ["aspect_ratio", "ratio"] {
        let Some(value) = object.get(field) else {
            continue;
        };
        let raw = value
            .as_str()
            .map(str::trim)
            .ok_or_else(|| anyhow!("MAI Office {field} 必须是字符串"))?;
        if raw.eq_ignore_ascii_case("auto") {
            if resolved.is_none() {
                resolved = Some("auto".to_string());
            }
            continue;
        }
        if !OFFICE_ALLOWED_RATIOS.contains(&raw) {
            return Err(anyhow!("MAI Office {field} 不支持比例「{raw}」"));
        }
        if let Some(prev) = &resolved
            && prev != "auto"
            && prev != raw
        {
            return Err(anyhow!("MAI Office aspect_ratio 与 ratio 冲突"));
        }
        resolved = Some(raw.to_string());
    }
    Ok(resolved)
}

fn parse_office_pixel_size(raw: &str) -> Result<Option<(u32, u32)>> {
    if raw.contains('×') {
        return Err(anyhow!("MAI Office size 自定义像素必须使用英文小写 x"));
    }
    let Some((w_raw, h_raw)) = raw.split_once(['x', 'X']) else {
        return Ok(None);
    };
    if w_raw.is_empty()
        || h_raw.is_empty()
        || !w_raw.bytes().all(|b| b.is_ascii_digit())
        || !h_raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(anyhow!("MAI Office size 像素格式无效：{raw}"));
    }
    let width: u32 = w_raw
        .parse()
        .map_err(|_| anyhow!("MAI Office size 宽度超出范围：{raw}"))?;
    let height: u32 = h_raw
        .parse()
        .map_err(|_| anyhow!("MAI Office size 高度超出范围：{raw}"))?;
    if !(1..=OFFICE_MAX_EDGE).contains(&width) || !(1..=OFFICE_MAX_EDGE).contains(&height) {
        return Err(anyhow!(
            "MAI Office size 单边像素须在 1–{OFFICE_MAX_EDGE} 之间"
        ));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > OFFICE_MAX_PIXELS {
        return Err(anyhow!(
            "MAI Office size 总像素不能超过 {OFFICE_MAX_PIXELS}"
        ));
    }
    let max_side = width.max(height);
    let min_side = width.min(height);
    if max_side > min_side.saturating_mul(OFFICE_MAX_ASPECT_RATIO) {
        return Err(anyhow!(
            "MAI Office size 宽高比须在 1:{OFFICE_MAX_ASPECT_RATIO} 至 {OFFICE_MAX_ASPECT_RATIO}:1 之间"
        ));
    }
    Ok(Some((width, height)))
}

fn pixel_tier_matches_resolution(pixels: u64, resolution: &str) -> bool {
    match resolution {
        "auto" => true,
        "1.5K" => pixels <= OFFICE_1_5K_MAX_PIXELS,
        "2K" => pixels > OFFICE_1_5K_MAX_PIXELS && pixels <= OFFICE_2K_MAX_PIXELS,
        "3K" => pixels > OFFICE_2K_MAX_PIXELS,
        _ => false,
    }
}

fn resolve_office_dimensions(
    size_value: Option<&Value>,
    resolution: Option<&str>,
    ratio: Option<&str>,
) -> Result<(Option<String>, Option<String>)> {
    let size_raw = match size_value {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        Some(_) => return Err(anyhow!("MAI Office size 必须是字符串")),
    };

    match size_raw {
        Some(raw) => {
            if let Some((width, height)) = parse_office_pixel_size(raw)? {
                let pixels = u64::from(width) * u64::from(height);
                if let Some(res) = resolution
                    && !pixel_tier_matches_resolution(pixels, res)
                {
                    return Err(anyhow!(
                        "MAI Office size ({width}x{height}) 与 resolution ({res}) 档位冲突"
                    ));
                }
                if let Some(r) = ratio
                    && r != "auto"
                {
                    return Err(anyhow!(
                        "MAI Office 自定义像素 size ({width}x{height}) 不能同时传入 aspect_ratio ({r})"
                    ));
                }
                return Ok((Some(format!("{width}x{height}")), None));
            }

            if let Some(tier) = normalize_office_tier(raw) {
                if let Some(res) = resolution
                    && res != "auto"
                    && tier != "auto"
                    && res != tier
                {
                    return Err(anyhow!(
                        "MAI Office size ({tier}) 与 resolution ({res}) 档位冲突"
                    ));
                }
                let effective_res = match (tier, resolution) {
                    ("auto", Some(res)) if res != "auto" => res.to_string(),
                    (t, _) => t.to_string(),
                };
                if let Some(r) = ratio
                    && r != "auto"
                {
                    return Ok((Some(r.to_string()), Some(effective_res)));
                }
                return Ok((Some(effective_res), None));
            }

            if OFFICE_ALLOWED_RATIOS.contains(&raw) {
                if let Some(r) = ratio
                    && r != "auto"
                    && r != raw
                {
                    return Err(anyhow!(
                        "MAI Office size ({raw}) 与 aspect_ratio ({r}) 冲突"
                    ));
                }
                return Ok((Some(raw.to_string()), resolution.map(str::to_string)));
            }

            Err(anyhow!("MAI Office 不支持的 size：{raw}"))
        }
        None => {
            let out_size = ratio
                .filter(|r| *r != "auto")
                .map(str::to_string)
                .or_else(|| Some(resolution.unwrap_or("2K").to_string()));
            let out_res = if ratio.is_some_and(|r| r != "auto") {
                resolution.map(str::to_string)
            } else {
                None
            };
            Ok((out_size, out_res))
        }
    }
}

fn is_data_image_url(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("data:image/") else {
        return false;
    };
    let Some((meta, payload)) = rest.split_once(";base64,") else {
        return false;
    };
    !meta.is_empty() && !payload.trim().is_empty()
}

#[cfg(test)]
mod office_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rewrites_seedream_55_office_pixel_payload() {
        let body = json!({
            "model": "seedream-5.5-office",
            "prompt": "整套详情页设计草图",
            "size": "750x8000",
            "n": 1,
            "watermark": false,
            "response_format": "url",
            "image": ["https://img.example.com/product.png"]
        });
        assert!(is_seedream_55_office_request(&body));
        assert!(!is_seedream_55_request(&body));
        let rewritten = build_office_request_body(&body).unwrap();
        assert_eq!(
            rewritten,
            json!({
                "model": "doubao-seedream-5.5",
                "prompt": "整套详情页设计草图",
                "n": 1,
                "async": true,
                "response_format": "url",
                "watermark": false,
                "size": "750x8000",
                "image_urls": ["https://img.example.com/product.png"]
            })
        );
    }

    #[test]
    fn rewrites_tier_plus_aspect_ratio_and_rejects_conflicts() {
        for (tier, expected) in [("1K", "1.5K"), ("1.5K", "1.5K"), ("2K", "2K"), ("3K", "3K")] {
            for ratio in OFFICE_ALLOWED_RATIOS {
                let ok = build_office_request_body(&json!({
                    "model": "seedream-5.5-office",
                    "prompt": "coffee cup",
                    "size": tier,
                    "aspect_ratio": ratio
                }))
                .unwrap();
                assert_eq!(ok["size"], ratio);
                assert_eq!(ok["resolution"], expected);
            }
        }

        // 冲突：像素属于 3K 却声明 resolution=2K
        assert!(
            build_office_request_body(&json!({
                "model": "seedream-5.5-office",
                "prompt": "coffee cup",
                "size": "3072x3072",
                "resolution": "2K"
            }))
            .is_err()
        );

        // 冲突：自定义像素同时带 aspect_ratio
        assert!(
            build_office_request_body(&json!({
                "model": "seedream-5.5-office",
                "prompt": "coffee cup",
                "size": "2048x2048",
                "aspect_ratio": "16:9"
            }))
            .is_err()
        );

        // 越界：单边 > 8192、总像素 > 16,777,216、宽高比 > 16:1、中文乘号
        for bad_size in ["8193x1000", "5000x5000", "100x2000", "2048×2048", "4K"] {
            assert!(
                build_office_request_body(&json!({
                    "model": "seedream-5.5-office",
                    "prompt": "coffee cup",
                    "size": bad_size
                }))
                .is_err(),
                "expected error for {bad_size}"
            );
        }
    }

    #[test]
    fn normalizes_legacy_office_tiers_before_checking_conflicts() {
        for field in ["size", "resolution", "output_resolution"] {
            let mut body = json!({"model": OFFICE_INPUT_MODEL, "prompt": "coffee cup"});
            body[field] = json!(" 1k ");
            let request = build_office_request_body(&body).unwrap();
            assert_eq!(request["size"], "1.5K");
            assert!(request.get("resolution").is_none());
        }

        let mut body = json!({
            "model": OFFICE_INPUT_MODEL, "prompt": "coffee cup",
            "size": "1K", "resolution": "1.5K", "output_resolution": "1K"
        });
        assert_eq!(build_office_request_body(&body).unwrap()["size"], "1.5K");
        body["size"] = json!("1920x1080");
        let pixels = build_office_request_body(&body).unwrap();
        assert_eq!(pixels["size"], "1920x1080");
        assert!(pixels.get("resolution").is_none());
        body["resolution"] = json!("2K");
        assert!(build_office_request_body(&body).is_err());
    }

    #[test]
    fn parses_office_sync_async_and_urls_fallback() {
        assert!(matches!(
            parse_office_task_state(&json!({
                "created": 1796220000,
                "data": [{"url": "https://cdn.guoguomg.com/image-jobs/example/image.png"}]
            })),
            Ok(TaskState::Completed(urls))
                if urls == vec!["https://cdn.guoguomg.com/image-jobs/example/image.png".to_string()]
        ));
        assert!(matches!(
            parse_office_task_state(&json!({
                "status": "completed",
                "urls": ["https://cdn.guoguomg.com/image-jobs/example/fallback.png"]
            })),
            Ok(TaskState::Completed(urls))
                if urls == vec!["https://cdn.guoguomg.com/image-jobs/example/fallback.png".to_string()]
        ));
        assert!(matches!(
            parse_office_task_state(&json!({"status": "queued"})),
            Ok(TaskState::Pending)
        ));
        assert!(office_task_id(&json!({"task_id": "../escape"})).is_err());
        assert_eq!(
            office_task_id(&json!({"task_id": "task_EXAMPLE-01"})).unwrap(),
            "task_EXAMPLE-01"
        );
    }
}
