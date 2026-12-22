use axum::http::StatusCode;
use serde_json::{Value, json};
use url::Url;

const IMAGE_ALIASES: [&str; 3] = ["image", "images", "reference_images"];
const DEFAULT_VERSION: &str = "8.2";
const MAX_SD_RATIO: u128 = 14;
const MAX_HD_RATIO: u128 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resolution {
    Sd,
    Hd,
}

impl Resolution {
    fn flag(self) -> &'static str {
        match self {
            Self::Sd => "--sd",
            Self::Hd => "--hd",
        }
    }

    fn max_ratio(self) -> u128 {
        match self {
            Self::Sd => MAX_SD_RATIO,
            Self::Hd => MAX_HD_RATIO,
        }
    }
}

struct ModelVersion {
    prompt_argument: String,
    is_niji_7: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Mode {
    Fast,
    Relax,
}

impl Mode {
    fn from_model(model: &str) -> Option<Self> {
        match model {
            "mj_fast_imagine" => Some(Self::Fast),
            "mj_relax_imagine" => Some(Self::Relax),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "FAST",
            Self::Relax => "RELAX",
        }
    }

    pub(crate) fn submit_path(self) -> &'static str {
        match self {
            Self::Fast => "/mj/submit/imagine",
            Self::Relax => "/mj-relax/mj/submit/imagine",
        }
    }

    fn flag(self) -> &'static str {
        match self {
            Self::Fast => "--fast",
            Self::Relax => "--relax",
        }
    }
}

pub(crate) struct PreparedRequest {
    pub mode: Mode,
    pub payload: Value,
    pub reference_urls: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct CompletedTask {
    pub urls: Vec<String>,
    pub created: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct Error {
    pub status: StatusCode,
    pub source: &'static str,
    pub stage: &'static str,
    pub kind: &'static str,
    pub message: String,
    pub detail: Option<String>,
    pub upstream_fields: Option<Box<UpstreamErrorFields>>,
}

#[derive(Debug)]
pub(crate) struct UpstreamErrorFields {
    pub business_code: Option<i64>,
    pub fail_reason: Option<String>,
}

impl Error {
    pub(crate) fn new(
        status: StatusCode,
        source: &'static str,
        stage: &'static str,
        kind: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            source,
            stage,
            kind,
            message: message.into(),
            detail: None,
            upstream_fields: None,
        }
    }

    pub(crate) fn protocol(stage: &'static str, message: impl AsRef<str>) -> Self {
        Self::new(
            StatusCode::BAD_GATEWAY,
            "upstream",
            stage,
            "invalid_response",
            format!("Magic 上游响应格式错误：{}", message.as_ref()),
        )
    }

    pub(crate) fn upstream(status: StatusCode, stage: &'static str, body: &Value) -> Self {
        let details = [
            body.get("failReason"),
            body.get("description"),
            body.get("message"),
            body.get("msg"),
            body.pointer("/error/message"),
            body.get("error"),
        ]
        .into_iter()
        .filter_map(nonempty_string)
        .collect::<Vec<_>>();
        let detail = details.first().copied();
        let mapped = classify_upstream_status(status, business_code(body), &details.join("\n"));
        let (kind, context) = match mapped {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                ("upstream_auth_failed", "Magic 上游鉴权失败")
            }
            StatusCode::TOO_MANY_REQUESTS => {
                ("upstream_rate_limited", "Magic 上游请求受限，请稍后再试")
            }
            StatusCode::SERVICE_UNAVAILABLE => (
                "upstream_capacity_exhausted",
                "Magic 上游暂无可用容量，请稍后再试",
            ),
            StatusCode::BAD_REQUEST => (
                "upstream_input_rejected",
                "Magic 上游拒绝了输入，请检查请求",
            ),
            _ => ("upstream_request_failed", "Magic 上游任务请求失败"),
        };
        Self::new(
            mapped,
            "upstream",
            stage,
            kind,
            detail.map_or_else(
                || context.to_string(),
                |detail| format!("{context}：{detail}"),
            ),
        )
        .with_body(body)
    }

    fn with_body(mut self, body: &Value) -> Self {
        self.upstream_fields = Some(Box::new(UpstreamErrorFields {
            business_code: business_code(body),
            fail_reason: nonempty_string(body.get("failReason")).map(str::to_string),
        }));
        self
    }
}

pub(crate) fn matches(base_url: &str, body: &Value) -> bool {
    body.get("model")
        .and_then(Value::as_str)
        .and_then(Mode::from_model)
        .is_some()
        && is_magic_upstream(base_url)
}

pub(crate) fn is_magic_upstream(base_url: &str) -> bool {
    Url::parse(base_url)
        .ok()
        .is_some_and(|url| url.host_str() == Some("magic666.top"))
}

pub(crate) fn prepare_request(
    body: Value,
    max_reference_images: usize,
) -> Result<PreparedRequest, Error> {
    let object = body
        .as_object()
        .ok_or_else(|| invalid_request("请求内容必须是 JSON 对象"))?;
    for field in ["model", "prompt"] {
        if nonempty_string(object.get(field)).is_none() {
            return Err(invalid_request(format!("{field} 必须是非空字符串")));
        }
    }
    let mode = Mode::from_model(object.get("model").and_then(Value::as_str).unwrap()).ok_or_else(
        || invalid_request("此 Magic 生图路径仅支持 mj_fast_imagine 或 mj_relax_imagine"),
    )?;
    if let Some(format) = object.get("response_format")
        && !format
            .as_str()
            .is_some_and(|format| format.eq_ignore_ascii_case("url"))
    {
        return Err(invalid_request("response_format 只支持 url，请调整后再试"));
    }
    for field in ["stream", "base64Array"] {
        if object.contains_key(field) {
            return Err(invalid_request(format!(
                "Magic 生图不支持下游 {field} 字段；参考图请使用 HTTP(S) URL 数组，生成参数请通过 size、quality、style 或 prompt 设置"
            )));
        }
    }
    let aspect_ratio = object.get("size").map(parse_aspect_ratio).transpose()?;
    let resolution = object.get("quality").map(parse_resolution).transpose()?;
    let version = object.get("style").map(parse_version).transpose()?;

    let body = crate::openai_image::normalize_request_body(body, false)
        .map_err(|error| invalid_request(error.to_string()))?;
    let images = IMAGE_ALIASES
        .iter()
        .find_map(|alias| body.get(*alias).and_then(Value::as_array));
    if images.is_some_and(|images| images.len() > max_reference_images) {
        return Err(invalid_request(format!(
            "参考图片最多支持 {max_reference_images} 张，请减少后再试"
        )));
    }
    let reference_urls = images
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let prompt = body.get("prompt").and_then(Value::as_str).unwrap();
    let prompt = normalize_prompt(prompt, mode, aspect_ratio, resolution, version)?;
    Ok(PreparedRequest {
        mode,
        payload: json!({"mode": mode.as_str(), "prompt": prompt}),
        reference_urls,
    })
}

pub(crate) fn submitted_task(body: &Value) -> Result<String, Error> {
    let code = body
        .get("code")
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::protocol("magic_submit", "缺少整数 code 字段").with_body(body))?;
    if !matches!(code, 1 | 21 | 22) {
        return Err(Error::upstream(StatusCode::OK, "magic_submit", body));
    }
    nonempty_string(body.get("result"))
        .map(str::to_string)
        .ok_or_else(|| Error::protocol("magic_submit", "缺少非空字符串任务 ID").with_body(body))
}

pub(crate) fn task_result(body: &Value) -> Result<Option<CompletedTask>, Error> {
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::protocol("magic_poll", "缺少字符串 status 字段").with_body(body))?;
    match status {
        "SUCCESS" => Ok(Some(CompletedTask {
            urls: result_urls(body).map_err(|error| error.with_body(body))?,
            created: ["finishTime", "submitTime"].into_iter().find_map(|field| {
                body.get(field)
                    .and_then(Value::as_i64)
                    .filter(|timestamp| *timestamp > 0)
                    .map(|timestamp| timestamp / 1000)
            }),
        })),
        "FAILURE" | "FAILED" | "CANCEL" | "CANCELLED" | "MODAL" => {
            let mut error = Error::upstream(StatusCode::OK, "magic_poll", body);
            let context = if status == "MODAL" {
                "Magic 任务需要额外交互，当前同步生图不支持"
            } else {
                "Magic 生图任务已失败或取消"
            };
            error.message = format!("{context}（{status}）：{}", error.message);
            error.kind = if status == "MODAL" {
                "upstream_interaction_required"
            } else {
                error.kind
            };
            Err(error)
        }
        _ => Ok(None),
    }
}

fn invalid_request(message: impl Into<String>) -> Error {
    Error::new(
        StatusCode::BAD_REQUEST,
        "proxy",
        "magic_validate_request",
        "invalid_request",
        message,
    )
}

fn parse_aspect_ratio_str(raw: &str) -> Option<(u64, u64)> {
    let raw = raw.trim();
    let (w, h) = raw.split_once(':')?;
    if w.is_empty()
        || h.is_empty()
        || !w.bytes().all(|b| b.is_ascii_digit())
        || !h.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let w = w.parse::<u64>().ok()?;
    let h = h.parse::<u64>().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_aspect_ratio(value: &Value) -> Result<(u64, u64), Error> {
    value
        .as_str()
        .and_then(parse_aspect_ratio_str)
        .ok_or_else(|| invalid_request("size 必须是正整数宽高比，例如 1:1、3:2 或 16:9"))
}

fn parse_resolution(value: &Value) -> Result<Resolution, Error> {
    let raw = value
        .as_str()
        .map(str::trim)
        .ok_or_else(|| invalid_request("quality 只支持 sd、hd（兼容 1K、2K），请调整后再试"))?;
    if raw.eq_ignore_ascii_case("sd") || raw.eq_ignore_ascii_case("1K") {
        Ok(Resolution::Sd)
    } else if raw.eq_ignore_ascii_case("hd") || raw.eq_ignore_ascii_case("2K") {
        Ok(Resolution::Hd)
    } else {
        Err(invalid_request(
            "quality 只支持 sd、hd（兼容 1K、2K），请调整后再试",
        ))
    }
}

fn parse_version(value: &Value) -> Result<ModelVersion, Error> {
    let invalid_style = || invalid_request("style 必须是单个版本字符串，例如 8.2、v 9.1 或 niji-8");
    let raw = value.as_str().ok_or_else(invalid_style)?.trim();
    let (flag, version) = if let Some((prefix, suffix)) = raw.split_at_checked("niji".len())
        && prefix.eq_ignore_ascii_case("niji")
    {
        let suffix = suffix.trim_start();
        ("--niji", suffix.strip_prefix('-').unwrap_or(suffix))
    } else {
        let suffix = raw.strip_prefix(['v', 'V']).filter(|suffix| {
            suffix.is_empty()
                || suffix.starts_with(|ch: char| ch.is_ascii_digit() || ch.is_whitespace())
        });
        ("--v", suffix.unwrap_or(raw))
    };
    let version = version.trim_start();
    if version.is_empty()
        || version.starts_with('-')
        || version.contains(|ch: char| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid_style());
    }
    Ok(ModelVersion {
        prompt_argument: format!("{flag} {version}"),
        is_niji_7: flag == "--niji" && version == "7",
    })
}

fn validate_aspect_ratio_limit(
    (w, h): (u64, u64),
    resolution: Option<Resolution>,
) -> Result<(), Error> {
    let effective = resolution.unwrap_or(Resolution::Sd);
    let limit = effective.max_ratio();
    let (w, h) = (u128::from(w), u128::from(h));
    if w > h * limit || h > w * limit {
        let message = match effective {
            Resolution::Hd => "高清 (hd/2K) 模式下 size 比例不能超过 4:1 或 1:4",
            Resolution::Sd => "size 比例不能超过 14:1 或 1:14",
        };
        return Err(invalid_request(message));
    }
    Ok(())
}

fn normalize_prompt(
    prompt: &str,
    mode: Mode,
    aspect_ratio: Option<(u64, u64)>,
    resolution: Option<Resolution>,
    version: Option<ModelVersion>,
) -> Result<String, Error> {
    let mut normalized = String::with_capacity(prompt.len() + 40);
    let mut has_version = false;
    let mut prompt_uses_niji_7 = false;
    let mut prompt_resolution = None;
    let mut prompt_ratio = None;
    let mut pending_value = None;

    for piece in prompt.split_inclusive(char::is_whitespace) {
        let token = piece.trim_end_matches(char::is_whitespace);
        if let Some(flag) = pending_value {
            let is_ratio = matches!(flag, "--ar" | "--aspect");
            if token.is_empty() {
                let keep = if is_ratio {
                    aspect_ratio.is_none()
                } else {
                    version.is_none()
                };
                if keep {
                    normalized.push_str(piece);
                }
                continue;
            }
            pending_value = None;
            if !token.starts_with("--") {
                if is_ratio {
                    if aspect_ratio.is_none() {
                        prompt_ratio = parse_aspect_ratio_str(token);
                        normalized.push_str(piece);
                    }
                } else if version.is_none() {
                    prompt_uses_niji_7 |= flag == "--niji" && token == "7";
                    normalized.push_str(piece);
                }
                continue;
            }
        }
        if matches!(token, "--fast" | "--relax" | "--turbo") {
            continue;
        }
        if matches!(token, "--ar" | "--aspect") {
            pending_value = Some(token);
            if aspect_ratio.is_some() {
                continue;
            }
        } else if matches!(token, "--sd" | "--hd") {
            prompt_resolution = Some(if token == "--hd" {
                Resolution::Hd
            } else {
                Resolution::Sd
            });
            if resolution.is_some() {
                continue;
            }
        } else if matches!(token, "--v" | "--version" | "--niji") {
            pending_value = Some(token);
            has_version = true;
            if version.is_some() {
                continue;
            }
        }
        normalized.push_str(piece);
    }

    let uses_niji_7 = version
        .as_ref()
        .map_or(prompt_uses_niji_7, |version| version.is_niji_7);
    if uses_niji_7
        && (resolution == Some(Resolution::Hd)
            || normalized.split_whitespace().any(|token| token == "--hd"))
    {
        return Err(invalid_request(
            "Niji 7 不支持高清 (hd/2K)，请使用默认清晰度",
        ));
    }
    if let Some(ratio) = aspect_ratio.or(prompt_ratio) {
        validate_aspect_ratio_limit(ratio, resolution.or(prompt_resolution))?;
    }

    let mut result = normalized.trim_end().to_string();
    let mut append = |flag: &str| {
        if !result.is_empty() {
            result.push(' ');
        }
        result.push_str(flag);
    };
    if let Some((w, h)) = aspect_ratio {
        append(&format!("--ar {w}:{h}"));
    }
    if let Some(version) = version {
        append(&version.prompt_argument);
    } else if !has_version {
        append(&format!("--v {DEFAULT_VERSION}"));
    }
    if let Some(res) = resolution.filter(|_| !uses_niji_7) {
        append(res.flag());
    }
    append(mode.flag());
    Ok(result)
}

fn result_urls(body: &Value) -> Result<Vec<String>, Error> {
    let mut urls = Vec::new();
    match body.get("imageUrls") {
        None => {}
        Some(Value::Array(values)) => {
            for value in values {
                let raw = value
                    .as_str()
                    .or_else(|| value.get("url").and_then(Value::as_str))
                    .ok_or_else(|| {
                        Error::protocol("magic_result", "imageUrls 中存在非法图片地址")
                    })?;
                validate_result_url(raw)?;
                if !urls.iter().any(|url| url == raw) {
                    urls.push(raw.to_string());
                }
            }
        }
        Some(_) => return Err(Error::protocol("magic_result", "imageUrls 必须是数组")),
    }
    if urls.is_empty() {
        let raw = body
            .get("imageUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::protocol("magic_result", "成功任务缺少图片 URL"))?;
        validate_result_url(raw)?;
        urls.push(raw.to_string());
    }
    Ok(urls)
}

fn validate_result_url(raw: &str) -> Result<(), Error> {
    if !Url::parse(raw).ok().is_some_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| !host.is_empty())
    }) {
        return Err(Error::protocol(
            "magic_result",
            "图片地址必须是包含主机名的完整 HTTP(S) URL",
        ));
    }
    Ok(())
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn business_code(body: &Value) -> Option<i64> {
    body.get("code")
        .or_else(|| body.pointer("/error/code"))
        .and_then(Value::as_i64)
}

fn classify_upstream_status(status: StatusCode, code: Option<i64>, detail: &str) -> StatusCode {
    if matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) {
        return status;
    }
    let detail = detail.to_ascii_lowercase();
    if matches!(code, Some(3 | 23 | 30))
        || [
            "无可用实例",
            "没有可用实例",
            "没有可用的实例",
            "队列已满",
            "队列满",
            "分组饱和",
            "分组负载饱和",
            "no available instance",
            "no available account instance",
            "no instance available",
            "queue is full",
            "queue full",
            "group saturated",
            "group is saturated",
        ]
        .iter()
        .any(|pattern| detail.contains(pattern))
    {
        StatusCode::SERVICE_UNAVAILABLE
    } else if matches!(code, Some(4 | 24))
        || [
            "敏感词",
            "违反内容政策",
            "违反政策",
            "违规提示词",
            "输入违规",
            "sensitive word",
            "content policy",
            "policy violation",
            "banned word",
        ]
        .iter()
        .any(|pattern| detail.contains(pattern))
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::BAD_GATEWAY
    }
}
