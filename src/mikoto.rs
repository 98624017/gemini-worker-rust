use crate::openai_image::{IMAGE_FIELD_ALIASES, TaskState, seedream_2k_dimensions};
use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use url::Url;

pub(crate) const MODEL: &str = "seedream-5.5";
const CUSTOM_SIZE_MODEL: &str = "seedream-5.5-office-size";
const MAX_EDGE: u32 = 8192;
const MAX_RATIO: u32 = 16;
const MIN_PIXELS: u32 = 921_600;
const MAX_PIXELS: u32 = 8_294_400;
const MAX_REFERENCES: usize = 6;
const MAX_PROMPT_CHARS: usize = 5000;

pub(crate) fn matches(base_url: &str, body: &Value) -> bool {
    let Some(model) = body["model"].as_str() else {
        return false;
    };
    if model != CUSTOM_SIZE_MODEL && body.get("size").is_none() {
        return false;
    }
    let seedream = model == MODEL
        || model
            .strip_prefix("seedream-5.5-")
            .is_some_and(|alias| !matches!(alias, "" | "office"));
    seedream && crate::provider::is_mikoto_base_url(base_url)
}

fn request_size(body: &Value) -> Result<(u32, u32)> {
    ensure!(
        ["ratio", "resolution", "output_resolution"]
            .iter()
            .all(|key| body.get(*key).is_none()),
        "Mikoto 请使用 size 指定像素，或使用 2K 和 aspect_ratio 指定预设"
    );
    // NewAPI 可把两种请求映射到同一别名，按 size 区分预设和手填像素。
    if body["size"]
        .as_str()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("2K"))
    {
        ensure!(
            body["model"] != CUSTOM_SIZE_MODEL,
            "Mikoto 自定义尺寸必须为宽x高"
        );
        return body
            .get("aspect_ratio")
            .map_or(Some("1:1"), Value::as_str)
            .map(str::trim)
            .and_then(seedream_2k_dimensions)
            .ok_or_else(|| {
                anyhow!("Mikoto 2K 不支持该 aspect_ratio，请选择 Seedream 5.5 固定比例")
            });
    }
    ensure!(
        body.get("aspect_ratio").is_none(),
        "Mikoto 仅支持 2K 搭配 aspect_ratio，自定义像素不能同时指定比例"
    );
    pixel_size(&body["size"])
}

fn pixel_size(size: &Value) -> Result<(u32, u32)> {
    let (w, h) = size
        .as_str()
        .and_then(|raw| raw.trim().split_once(['x', 'X']))
        .ok_or_else(|| anyhow!("Mikoto size 必须为宽x高，例如 750x8000"))?;
    let edge = |raw: &str| {
        raw.parse::<u32>()
            .ok()
            .filter(|n| raw.bytes().all(|b| b.is_ascii_digit()) && (1..=MAX_EDGE).contains(n))
            .ok_or_else(|| anyhow!("Mikoto size 单边像素须为 1–{MAX_EDGE} 的整数"))
    };
    let (w, h) = (edge(w)?, edge(h)?);
    ensure!(
        (MIN_PIXELS..=MAX_PIXELS).contains(&(w * h)),
        "Mikoto size 总像素须在 {MIN_PIXELS}–{MAX_PIXELS} 之间"
    );
    ensure!(
        w.max(h) <= w.min(h) * MAX_RATIO,
        "Mikoto size 宽高比须在 1:{MAX_RATIO} 至 {MAX_RATIO}:1 之间"
    );
    Ok((w, h))
}

pub(crate) fn build_request_body(body: &Value) -> Result<(Value, (u32, u32))> {
    let prompt = body["prompt"].as_str().unwrap_or_default().trim();
    ensure!(
        !prompt.is_empty() && prompt.chars().count() <= MAX_PROMPT_CHARS,
        "Mikoto prompt 须为 1–{MAX_PROMPT_CHARS} 个字符"
    );
    ensure!(
        body.get("n").is_none_or(|n| n.as_u64() == Some(1)),
        "Mikoto n 只支持整数 1"
    );
    ensure!(
        body.get("stream")
            .is_none_or(|v| v.as_bool() == Some(false)),
        "Mikoto 异步生图不支持 stream"
    );
    let watermark = match body.get("watermark") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return Err(anyhow!("Mikoto watermark 必须是布尔值")),
    };
    let (width, height) = request_size(body)?;
    let mut payload = json!({
        "model": body["model"], "prompt": prompt, "size": format!("{width}x{height}"),
        "n": 1, "watermark": watermark, "response_format": "url"
    });
    // OpenAI 入口已校验 URL，并把多个别名合并到同一个数组。
    if let Some(images) = IMAGE_FIELD_ALIASES
        .iter()
        .find_map(|key| body[*key].as_array())
        && !images.is_empty()
    {
        ensure!(
            images.len() <= MAX_REFERENCES,
            "Mikoto 参考图最多 {MAX_REFERENCES} 张"
        );
        payload["image"] = Value::Array(images.clone());
    }
    Ok((payload, (width, height)))
}

pub(crate) fn task_id(body: &Value) -> Result<String> {
    ["task_id", "id"]
        .iter()
        .find_map(|key| body[*key].as_str().map(str::trim).filter(|s| !s.is_empty()))
        .filter(|id| {
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Mikoto 任务 ID 缺失或包含不安全字符"))
}

pub(crate) fn parse_task_state(body: &Value) -> Result<TaskState> {
    let url = match body.get("status").and_then(Value::as_str) {
        Some("processing") => return Ok(TaskState::Pending),
        Some("failed") => {
            let reason = body["error"]["message"].as_str().unwrap_or("任务失败");
            return Ok(TaskState::Failed(reason.to_string()));
        }
        Some("completed") => body["result"]["data"][0]["url"]
            .as_str()
            .or_else(|| body["image_url"].as_str()),
        None if body.get("status").is_none() => body["data"][0]["url"].as_str(),
        _ => return Err(anyhow!("Mikoto 返回了无效的任务状态")),
    };
    let url = url
        .map(str::trim)
        .filter(|raw| {
            Url::parse(raw).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
        })
        .ok_or_else(|| anyhow!("Mikoto 完成结果缺少有效的图片 URL"))?;
    Ok(TaskState::Completed(vec![url.to_string()]))
}
