use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{error::Error as StdError, fmt};

use anyhow::{Result, anyhow};
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use bytes::Bytes;
use http_body_util::LengthLimitError;
use serde_json::{Value, json};
use tokio_util::io::ReaderStream;
use url::{Url, form_urlencoded};

use crate::admin::{self, AdminLogEntry, AdminState, SanitizedAdminLog};
use crate::blob_runtime::{BlobRuntime, BlobRuntimeConfig};
use crate::cache::InlineDataUrlFetchService;
use crate::config::{Config, SUBAPI_IMAGE_HOST};
use crate::mai_token_nb3;
use crate::provider::{ProviderKind, resolve_provider};
use crate::request_encode::encode_request_body;
use crate::request_materialize::{
    RequestMaterializeServices, materialize_request_images_with_services,
};
use crate::request_rewrite::rewrite_aiapidev_request_body;
use crate::response_materialize::{finalize_output_urls, optimize_inline_data_images};
use crate::response_rewrite::{
    OutputMode, extract_aiapidev_image_urls, normalize_aiapidev_task_response,
    normalize_gemini_response, normalize_special_markdown_image_response,
};
use crate::upload::{Uploader, wrap_external_proxy_url};
use crate::upstream::{
    ResolvedUpstream, request_targets_8k, resolve_upstream_for_request_from_header_map,
    rewrite_aiapidev_model_path,
};
use crate::upstream_block_cache::{
    COPYRIGHT_VIOLATION_REASON, CachedBlockResponse, UpstreamBlockCache, UpstreamBlockCacheKey,
    classify_blockable_upstream_error, copyright_violation_message,
};

mod image_tasks;
mod mai_token_nb3_upscale;
mod midjourney;
mod request_image_error;
mod seedream_delivery;
mod sync_images;
mod youzan;

#[cfg(test)]
mod ai666_tests;
#[cfg(test)]
mod api888_tests;
#[cfg(test)]
mod image_tasks_tests;
#[cfg(test)]
mod midjourney_tests;

const MAX_REQUEST_BODY_BYTES: usize = 20 * 1024 * 1024;
const MAX_UPSTREAM_BLOCK_CACHE_BODY_BYTES: usize = 64 * 1024;
const AIAPIDEV_POLL_INTERVAL: Duration = Duration::from_secs(1);
const AIAPIDEV_OPENAI_IMAGE_POLL_INTERVAL: Duration = Duration::from_secs(10);
const AIAPIDEV_MAX_POLL_TIME: Duration = Duration::from_secs(450);
const AIAPIDEV_MAX_CONSECUTIVE_POLL_FAILURES: usize = 5;
const MAX_OPENAI_REFERENCE_IMAGES: usize = 10;
const AI666_SEEDREAM_ASSET_HOST: &str = "us-asset.ai666.live";
const OPENAI_IMAGE_REFERENCE_FIELDS: [&str; 3] = ["image", "images", "reference_images"];
const MSG_INVALID_REQUEST_JSON: &str = "请求内容不是有效的 JSON，请检查后再试";
const MSG_REQUEST_BODY_TOO_LARGE: &str = "请求内容太大，请缩小后再试";
const MSG_READ_REQUEST_BODY_FAILED: &str = "读取请求内容失败，请重试";
const MSG_READ_REQUEST_BODY_TIMEOUT: &str = "读取请求内容超时，请检查网络或缩小请求后重试";
const MSG_UPSTREAM_TIMEOUT: &str = "上游服务响应超时，请稍后再试";
const MSG_UPSTREAM_CONNECT_FAILED: &str = "连接上游服务失败，请稍后再试";
const MSG_UPSTREAM_CONNECT_TIMEOUT: &str = "连接上游服务超时，请检查上游网络或地址配置";
const MSG_UPSTREAM_DNS_FAILED: &str = "解析上游服务域名失败，请检查上游地址或 DNS 配置";
const MSG_UPSTREAM_CONNECTION_REFUSED: &str = "上游服务拒绝连接，请检查地址、端口或服务状态";
const MSG_UPSTREAM_TLS_FAILED: &str = "上游服务 TLS 握手失败，请检查证书或协议配置";
const MSG_UPSTREAM_REQUEST_BODY_FAILED: &str = "发送请求内容到上游服务时失败，请稍后再试";
const MSG_UPSTREAM_REQUEST_FAILED: &str = "请求上游服务失败，请稍后再试";
const MSG_UPSTREAM_TRANSPORT_ERROR: &str = "上游服务通信异常，请稍后再试";
const MSG_READ_UPSTREAM_BODY_FAILED: &str = "读取上游服务响应失败，请稍后再试";
const MSG_PARSE_UPSTREAM_JSON_FAILED: &str = "解析上游服务响应失败，请稍后再试";
const MSG_DECODE_UPSTREAM_B64_FAILED: &str = "解码上游图片数据失败，请稍后再试";
const MSG_AIAPIDEV_CREATE_PARSE_FAILED: &str = "解析任务创建响应失败，请稍后再试";
const MSG_AIAPIDEV_MISSING_REQUEST_ID: &str = "任务创建响应缺少请求 ID，请稍后再试";
const MSG_AIAPIDEV_MISSING_IMAGE_URLS: &str = "任务结果里没有可用的图片地址，请稍后再试";
const MSG_AIAPIDEV_TASK_FAILED: &str = "上游任务处理失败，请稍后再试";
const MSG_AIAPIDEV_POLL_TIMEOUT: &str = "等待上游任务完成超时，请稍后再试";
const MSG_AIAPIDEV_POLL_PARSE_FAILED: &str = "解析任务轮询响应失败，请稍后再试";
const MSG_OPENAI_IMAGE_MISSING_DATA: &str = "上游服务没有返回可用的图片数据，请稍后再试";
const MSG_OPENAI_IMAGE_MISSING_PAYLOAD: &str = "上游服务返回的图片数据不完整，请稍后再试";
const MSG_PROXY_INTERNAL_ERROR: &str = "代理处理请求时遇到问题，请稍后再试";
const MSG_UPSTREAM_URL_INVALID: &str = "上游服务地址配置有误，请检查后再试";
const MSG_UPSTREAM_BLOCKED_INPUT: &str =
    "输入内容触发上游违规提示，请调整输入提示词和参考图或尝试更换模型。";

type CacheObserver = Arc<dyn Fn(&str, bool) + Send + Sync>;

#[derive(Clone, Copy)]
struct OriginalUpstreamStatus(StatusCode);

fn contains_cjk(text: &str) -> bool {
    text.chars()
        .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
}

fn downstream_anyhow_message(err: &anyhow::Error) -> String {
    let message = err.to_string();
    if contains_cjk(&message) {
        message
    } else {
        MSG_PROXY_INTERNAL_ERROR.to_string()
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn proxy_error_json(code: u16, message: &str, source: &str, stage: &str, kind: &str) -> Value {
    json!({
        "error": {
            "code": code,
            "message": message,
            "source": source,
            "stage": stage,
            "kind": kind
        }
    })
}

fn proxy_error_response(status: StatusCode, message: &str, stage: &str, kind: &str) -> Response {
    (
        status,
        Json(proxy_error_json(
            status.as_u16(),
            message,
            "proxy",
            stage,
            kind,
        )),
    )
        .into_response()
}

fn openai_upstream_error_response(
    status: StatusCode,
    message: &str,
    stage: &str,
    kind: &str,
) -> Response {
    let code = if kind == "upstream_auth_failed" {
        "auth_error".to_string()
    } else {
        format!("upstream_http_{}", status.as_u16())
    };
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message,
                "type": "banana_error",
                "param": Value::Null,
                "source": "proxy",
                "stage": stage,
                "kind": kind
            }
        })),
    )
        .into_response()
}

async fn upstream_block_cache_json_error_response(
    status: StatusCode,
    value: Value,
    block_cache: Option<&Arc<UpstreamBlockCache>>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Response {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| {
        json!({"error": {"code": status.as_u16(), "message": "生成错误响应失败，请稍后再试"}})
            .to_string()
            .into_bytes()
    });
    let content_type = HeaderValue::from_static("application/json");
    maybe_store_upstream_block_error(
        block_cache,
        block_cache_key,
        status,
        content_type.clone(),
        &body,
    )
    .await;
    let response_status = block_error_response_status(status, &body);
    raw_response_with_upstream_status(response_status, status, content_type, body)
}

fn request_body_read_error_response(err: &axum::Error) -> (StatusCode, &'static str, &'static str) {
    let mut source = StdError::source(err);
    while let Some(err) = source {
        if err.is::<LengthLimitError>() {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                MSG_REQUEST_BODY_TOO_LARGE,
                "request_body_too_large",
            );
        }
        source = err.source();
    }

    (
        StatusCode::BAD_GATEWAY,
        MSG_READ_REQUEST_BODY_FAILED,
        "request_body_read_failed",
    )
}

fn invalid_json_response() -> Response {
    proxy_error_response(
        StatusCode::BAD_REQUEST,
        MSG_INVALID_REQUEST_JSON,
        "parse_request_json",
        "invalid_json",
    )
}

#[derive(Debug)]
struct StructuredProxyError {
    message: &'static str,
    stage: &'static str,
    kind: &'static str,
    detail: String,
}

impl StructuredProxyError {
    fn new(
        message: &'static str,
        stage: &'static str,
        kind: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            message,
            stage,
            kind,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for StructuredProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl StdError for StructuredProxyError {}

#[derive(Clone, Copy)]
struct ReqwestProxyErrorClass {
    message: &'static str,
    kind: &'static str,
}

fn upstream_body_read_error(error: reqwest::Error) -> StructuredProxyError {
    let (message, kind) = if error.is_timeout() {
        (MSG_UPSTREAM_TIMEOUT, "upstream_timeout")
    } else {
        (MSG_READ_UPSTREAM_BODY_FAILED, "body_truncated")
    };
    StructuredProxyError::new(
        message,
        "read_upstream_body",
        kind,
        error.without_url().to_string(),
    )
}

fn classify_standard_proxy_error_detail(err: &anyhow::Error) -> Option<StructuredProxyError> {
    if let Some(structured) = err.downcast_ref::<StructuredProxyError>() {
        return Some(StructuredProxyError::new(
            structured.message,
            structured.stage,
            structured.kind,
            structured.detail.clone(),
        ));
    }

    let reqwest_error = err.downcast_ref::<reqwest::Error>()?;
    let class = classify_reqwest_proxy_error(reqwest_error);
    let detail = reqwest_error_detail(reqwest_error);

    Some(StructuredProxyError::new(
        class.message,
        "send_upstream_request",
        class.kind,
        detail,
    ))
}

fn classify_reqwest_proxy_error(err: &reqwest::Error) -> ReqwestProxyErrorClass {
    if err.is_connect() {
        let detail = reqwest_error_detail(err);
        if let Some(class) = classify_reqwest_connect_error_detail(&detail) {
            return class;
        }
        if err.is_timeout() {
            return ReqwestProxyErrorClass {
                message: MSG_UPSTREAM_CONNECT_TIMEOUT,
                kind: "upstream_connect_timeout",
            };
        }
        return ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_CONNECT_FAILED,
            kind: "upstream_connect_failed",
        };
    }
    if err.is_timeout() {
        return ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_TIMEOUT,
            kind: "upstream_timeout",
        };
    }
    if err.is_body() {
        return ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_REQUEST_BODY_FAILED,
            kind: "upstream_request_body_failed",
        };
    }
    if err.is_request() {
        return ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_REQUEST_FAILED,
            kind: "upstream_request_failed",
        };
    }
    ReqwestProxyErrorClass {
        message: MSG_UPSTREAM_TRANSPORT_ERROR,
        kind: "upstream_transport_error",
    }
}

fn reqwest_error_detail(err: &reqwest::Error) -> String {
    let mut detail = err.to_string();
    let mut source = StdError::source(err);
    while let Some(err) = source {
        detail.push_str(": ");
        detail.push_str(&err.to_string());
        source = err.source();
    }
    detail
}

fn classify_reqwest_connect_error_detail(detail: &str) -> Option<ReqwestProxyErrorClass> {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("dns error")
        || lower.contains("failed to lookup address information")
        || lower.contains("name or service not known")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("nodename nor servname provided")
        || lower.contains("no such host")
    {
        return Some(ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_DNS_FAILED,
            kind: "upstream_dns_failed",
        });
    }
    if lower.contains("connection refused")
        || lower.contains("actively refused")
        || lower.contains("os error 111")
    {
        return Some(ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_CONNECTION_REFUSED,
            kind: "upstream_connection_refused",
        });
    }
    if lower.contains("timed out") || lower.contains("operation timed out") {
        return Some(ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_CONNECT_TIMEOUT,
            kind: "upstream_connect_timeout",
        });
    }
    if lower.contains("tls")
        || lower.contains("certificate")
        || lower.contains("invalid peer certificate")
    {
        return Some(ReqwestProxyErrorClass {
            message: MSG_UPSTREAM_TLS_FAILED,
            kind: "upstream_tls_failed",
        });
    }
    None
}

fn classify_reqwest_proxy_message(err: &reqwest::Error) -> &'static str {
    classify_reqwest_proxy_error(err).message
}

fn classify_standard_proxy_error(err: &anyhow::Error) -> Option<Value> {
    classify_standard_proxy_error_detail(err).map(|structured| {
        proxy_error_json(
            502,
            structured.message,
            "proxy",
            structured.stage,
            structured.kind,
        )
    })
}

fn apply_structured_proxy_error(entry: &mut AdminLogEntry, structured: &StructuredProxyError) {
    entry.error_source = "proxy".to_string();
    entry.error_stage = structured.stage.to_string();
    entry.error_kind = structured.kind.to_string();
    entry.error_message = structured.message.to_string();
    entry.error_detail = structured.detail.clone();
}

fn build_structured_proxy_error_response(structured: &StructuredProxyError) -> Response {
    proxy_error_response(
        StatusCode::BAD_GATEWAY,
        structured.message,
        structured.stage,
        structured.kind,
    )
}

struct RequestCacheTracking {
    observer: Option<CacheObserver>,
    hit_urls: Arc<std::sync::Mutex<Vec<String>>>,
}

#[derive(Clone, Debug, Default)]
struct RequestLogSnapshot {
    request_raw: Option<SanitizedAdminLog>,
}

impl RequestLogSnapshot {
    fn from_request_body(raw: &[u8], parsed: Option<&Value>, enabled: bool) -> Self {
        Self {
            request_raw: sanitize_request_body_for_log(raw, parsed, enabled),
        }
    }

    fn apply_to_entry(&self, entry: &mut AdminLogEntry) {
        if let Some(value) = &self.request_raw {
            entry.request_raw = value.pretty.clone();
            entry.request_raw_images = value.image_urls.clone();
        }
    }

    fn base_entry(&self) -> AdminLogEntry {
        let mut entry = AdminLogEntry::default();
        self.apply_to_entry(&mut entry);
        entry
    }
}

#[cfg(test)]
static REQUEST_LOG_SANITIZE_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn sanitize_request_body_for_log(
    raw: &[u8],
    parsed: Option<&Value>,
    enabled: bool,
) -> Option<SanitizedAdminLog> {
    #[cfg(test)]
    REQUEST_LOG_SANITIZE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    enabled.then(|| match parsed {
        Some(value) => admin::sanitize_json_value_for_log(value),
        None => admin::sanitize_json_for_log(raw),
    })
}

#[derive(Clone)]
struct ResponseLogSnapshot {
    sanitized: SanitizedAdminLog,
    finish_reason: String,
    error: Option<Value>,
}

impl ResponseLogSnapshot {
    fn from_value(value: &Value) -> Self {
        Self {
            sanitized: admin::sanitize_json_value_for_log(value),
            finish_reason: admin::extract_finish_reason(value).unwrap_or_default(),
            error: value.get("error").cloned(),
        }
    }
}

#[derive(Debug)]
struct ForwardRequestFailure {
    error: anyhow::Error,
    admin_entry: Box<AdminLogEntry>,
}

impl ForwardRequestFailure {
    fn new(error: impl Into<anyhow::Error>, admin_entry: AdminLogEntry) -> Self {
        Self {
            error: error.into(),
            admin_entry: Box::new(admin_entry),
        }
    }
}

fn build_request_cache_tracking(
    admin_stats: Option<Arc<crate::admin::AdminStats>>,
) -> RequestCacheTracking {
    let hit_urls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observer = admin_stats.map(|stats| {
        let hit_urls = Arc::clone(&hit_urls);
        Arc::new(move |raw_url: &str, from_cache: bool| {
            if from_cache {
                stats
                    .cache_hits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                hit_urls.lock().unwrap().push(raw_url.to_string());
            }
        }) as Arc<dyn Fn(&str, bool) + Send + Sync>
    });

    RequestCacheTracking { observer, hit_urls }
}

fn update_request_cache_hits(entry: &mut AdminLogEntry, tracking: &RequestCacheTracking) {
    entry.request_raw_image_cache_hits = tracking.hit_urls.lock().unwrap().clone();
}

fn preserves_admin_error_fields(entry: &AdminLogEntry) -> bool {
    entry.error_source == "proxy"
        && entry.error_stage == "upstream_block_cache"
        && entry.error_kind == "cache_hit"
}

fn build_upstream_client(config: &Config) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(config.upstream_timeout)
        .connect_timeout(config.upstream_connect_timeout)
        .danger_accept_invalid_certs(config.upstream_insecure_skip_verify)
        .tcp_keepalive(config.upstream_tcp_keepalive)
        .pool_idle_timeout(config.upstream_pool_idle_timeout)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn apply_admin_error_fields(
    entry: &mut AdminLogEntry,
    status: StatusCode,
    response_json: &Value,
    sanitized_response: &str,
) {
    let Some(error) = response_json.get("error").and_then(Value::as_object) else {
        return;
    };

    entry.error_source = error
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    entry.error_stage = error
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    entry.error_kind = error
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    entry.error_message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    if entry.error_source == "upstream" {
        entry.upstream_status_code = status.as_u16();
        entry.upstream_error_body = sanitized_response.to_string();
    }
}

fn annotate_upstream_error_json(status: StatusCode, body_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut body: Value = serde_json::from_slice(body_bytes).ok()?;
    let error = body.get_mut("error")?.as_object_mut()?;

    error
        .entry("code".to_string())
        .or_insert_with(|| json!(status.as_u16()));
    error
        .entry("source".to_string())
        .or_insert_with(|| json!("upstream"));
    error
        .entry("stage".to_string())
        .or_insert_with(|| json!("upstream_response"));
    error
        .entry("kind".to_string())
        .or_insert_with(|| json!("upstream_error"));

    serde_json::to_vec(&body).ok()
}

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    upstream_client: reqwest::Client,
    image_client: reqwest::Client,
    uploader: Arc<Uploader>,
    admin: Option<Arc<AdminState>>,
    request_inline_data_fetch_service: Option<Arc<InlineDataUrlFetchService>>,
    response_inline_data_fetch_service: Option<Arc<InlineDataUrlFetchService>>,
    blob_runtime: Arc<BlobRuntime>,
    upstream_block_cache: Option<Arc<UpstreamBlockCache>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ResponseStageDurations {
    response_process_ms: i64,
    upload_ms: i64,
}

pub fn build_router(config: Config) -> Router {
    let admin = if config.admin_password.trim().is_empty() {
        None
    } else {
        Some(Arc::new(AdminState::new(config.admin_password.clone())))
    };
    let image_client = build_http_client(
        config.image_fetch_timeout,
        config.image_tls_handshake_timeout,
        config.image_fetch_insecure_skip_verify,
    );
    let upload_client = build_http_client(
        config.upload_timeout,
        config.upload_tls_handshake_timeout,
        config.upload_insecure_skip_verify,
    );
    let request_inline_data_fetch_service = InlineDataUrlFetchService::from_config(
        &config,
        image_client.clone(),
        crate::image_io::REQUEST_MAX_IMAGE_BYTES,
        false,
    );
    let response_inline_data_fetch_service = InlineDataUrlFetchService::from_response_config(
        &config,
        image_client.clone(),
        crate::image_io::DEFAULT_MAX_IMAGE_BYTES,
        false,
    );
    let upstream_client = build_upstream_client(&config);
    let blob_runtime = Arc::new(BlobRuntime::new(BlobRuntimeConfig {
        inline_max_bytes: config.blob_inline_max_bytes,
        request_hot_budget_bytes: config.blob_request_hot_budget_bytes,
        global_hot_budget_bytes: config.blob_global_hot_budget_bytes,
        spill_dir: config.blob_spill_dir.clone().into(),
    }));
    let upstream_block_cache = UpstreamBlockCache::new(
        config.upstream_block_cache_ttl,
        config.upstream_block_cache_max_entries,
    )
    .map(Arc::new);
    let state = AppState {
        uploader: Arc::new(Uploader::new(upload_client, config.clone())),
        config: Arc::new(config),
        upstream_client,
        image_client,
        admin,
        request_inline_data_fetch_service,
        response_inline_data_fetch_service,
        blob_runtime,
        upstream_block_cache,
    };

    Router::new()
        .route("/admin", get(admin_root))
        .route("/admin/", get(admin_root))
        .route("/admin/logs", get(admin_logs_page))
        .route("/admin/api/logs", get(admin_logs_api))
        .route("/admin/api/stats", get(admin_stats_api))
        .route("/v1/images/generations", post(image_generations_action))
        .route("/v1beta/models/{*rest}", post(model_action))
        .with_state(state)
}

async fn image_generations_action(State(state): State<AppState>, request: Request) -> Response {
    let started_at = Instant::now();
    let deadline = tokio::time::Instant::now() + state.config.upstream_timeout;
    let created_at = admin::now_rfc3339();
    let request_method = request.method().to_string();
    let request_path = request.uri().path().to_string();
    let request_query = request.uri().query().unwrap_or_default().to_string();
    let remote_addr = request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();

    let request_parse_started = Instant::now();
    let (parts, body) = request.into_parts();
    let body_result = tokio::time::timeout_at(deadline, to_bytes(body, MAX_REQUEST_BODY_BYTES))
        .await
        .map_err(|err| {
            (
                StatusCode::GATEWAY_TIMEOUT,
                MSG_READ_REQUEST_BODY_TIMEOUT,
                "timeout",
                err.to_string(),
            )
        })
        .and_then(|result| {
            result.map_err(|err| {
                let (status, message, kind) = request_body_read_error_response(&err);
                (status, message, kind, err.to_string())
            })
        });
    let request_body = match body_result {
        Ok(body) => body,
        Err((status, message, kind, detail)) => {
            let response = proxy_error_response(status, message, "read_request_body", kind);
            return finalize_admin_response(
                &state,
                response,
                AdminLogEntry {
                    created_at,
                    method: request_method,
                    path: request_path,
                    query: request_query,
                    remote_addr,
                    is_stream: false,
                    status_code: status.as_u16(),
                    duration_ms: started_at.elapsed().as_millis() as i64,
                    request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
                    error_source: "proxy".to_string(),
                    error_stage: "read_request_body".to_string(),
                    error_kind: kind.to_string(),
                    error_message: message.to_string(),
                    error_detail: detail,
                    ..Default::default()
                },
            )
            .await;
        }
    };
    let parsed = serde_json::from_slice::<Value>(&request_body);
    let request_log = RequestLogSnapshot::from_request_body(
        &request_body,
        parsed.as_ref().ok(),
        state.admin.is_some(),
    );

    let parsed_body = match parsed {
        Ok(body) => body,
        Err(err) => {
            let mut admin_entry = AdminLogEntry {
                created_at,
                method: request_method,
                path: request_path,
                query: request_query,
                remote_addr,
                is_stream: false,
                status_code: StatusCode::BAD_REQUEST.as_u16(),
                duration_ms: started_at.elapsed().as_millis() as i64,
                request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
                error_source: "proxy".to_string(),
                error_stage: "parse_request_json".to_string(),
                error_kind: "invalid_json".to_string(),
                error_message: MSG_INVALID_REQUEST_JSON.to_string(),
                error_detail: format!("{MSG_INVALID_REQUEST_JSON}: {err}"),
                ..Default::default()
            };
            request_log.apply_to_entry(&mut admin_entry);
            let response = invalid_json_response();
            return finalize_admin_response(&state, response, admin_entry).await;
        }
    };

    let resolved = match resolve_upstream_for_request_from_header_map(
        &parts.headers,
        &parsed_body,
        &state.config.upstream_base_url,
        &state.config.upstream_api_key,
    ) {
        Ok(resolved) => resolved,
        Err(err) => {
            let status = err.status_code();
            let mut admin_entry = AdminLogEntry {
                created_at,
                method: request_method,
                path: request_path,
                query: request_query,
                remote_addr,
                is_stream: false,
                status_code: status.as_u16(),
                duration_ms: started_at.elapsed().as_millis() as i64,
                request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
                ..Default::default()
            };
            request_log.apply_to_entry(&mut admin_entry);
            let response = (
                status,
                Json(json!({"error": {"code": status.as_u16(), "message": err.to_string()}})),
            )
                .into_response();
            return finalize_admin_response(&state, response, admin_entry).await;
        }
    };

    let invalid_magic_model = crate::midjourney::is_magic_upstream(&resolved.base_url)
        && parsed_body
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(|model| model.trim().is_empty());
    if invalid_magic_model || crate::midjourney::matches(&resolved.base_url, &parsed_body) {
        let entry = AdminLogEntry {
            created_at,
            method: request_method,
            path: request_path,
            query: request_query,
            remote_addr,
            request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
            ..request_log.base_entry()
        };
        let (response, mut entry) =
            midjourney::handle(&state, &resolved, parsed_body, entry, started_at, deadline).await;
        entry.duration_ms = started_at.elapsed().as_millis() as i64;
        return finalize_admin_response(&state, response, entry).await;
    }

    let force_b64_json = state
        .config
        .should_force_openai_image_b64_json_for_upstream(&resolved.base_url);
    // 有米的参考图和格式限制需要在通用校验前区分可换渠道的请求。
    let normalized = if youzan::is_seedream(&resolved.base_url, &parsed_body) {
        Ok(parsed_body)
    } else {
        crate::openai_image::normalize_request_body_for_upstream(
            parsed_body,
            force_b64_json,
            &resolved.base_url,
        )
    };
    let normalized_body = match normalized {
        Ok(body) => body,
        Err(err) => {
            let mut admin_entry = AdminLogEntry {
                created_at,
                method: request_method,
                path: request_path,
                query: request_query,
                remote_addr,
                is_stream: false,
                status_code: StatusCode::BAD_REQUEST.as_u16(),
                duration_ms: started_at.elapsed().as_millis() as i64,
                request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
                error_source: "proxy".to_string(),
                error_stage: "normalize_openai_image_request".to_string(),
                error_kind: "invalid_request".to_string(),
                error_message: "invalid openai image request".to_string(),
                error_detail: err.to_string(),
                ..Default::default()
            };
            request_log.apply_to_entry(&mut admin_entry);
            let response = (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"code": 400, "message": downstream_anyhow_message(&err)}})),
            )
                .into_response();
            return finalize_admin_response(&state, response, admin_entry).await;
        }
    };
    let block_cache_key = state
        .upstream_block_cache
        .as_ref()
        .map(|_| UpstreamBlockCacheKey::new(&request_path, &resolved.base_url, &normalized_body));
    if let Some(cache) = state.upstream_block_cache.as_ref()
        && let Some(key) = block_cache_key.as_ref()
        && let Some(hit) = cache.get(key).await
    {
        let mut admin_entry = block_cache_hit_entry(&request_log, &hit);
        admin_entry.created_at = created_at;
        admin_entry.method = request_method;
        admin_entry.path = request_path;
        admin_entry.query = request_query;
        admin_entry.remote_addr = remote_addr;
        admin_entry.is_stream = false;
        admin_entry.request_parse_ms = request_parse_started.elapsed().as_millis() as i64;
        admin_entry.duration_ms = started_at.elapsed().as_millis() as i64;
        let response = response_from_block_cache_hit(hit);
        return finalize_admin_response(&state, response, admin_entry).await;
    }
    let request_parse_ms = request_parse_started.elapsed().as_millis() as i64;

    match forward_openai_image_request(
        deadline,
        state.clone(),
        resolved,
        normalized_body,
        if request_query.is_empty() {
            None
        } else {
            Some(request_query.clone())
        },
        request_log.clone(),
        block_cache_key,
    )
    .await
    {
        Ok((response, mut admin_entry)) => {
            admin_entry.created_at = created_at;
            admin_entry.method = request_method;
            admin_entry.path = request_path;
            admin_entry.query = request_query;
            admin_entry.remote_addr = remote_addr;
            admin_entry.is_stream = false;
            admin_entry.request_parse_ms += request_parse_ms;
            admin_entry.duration_ms = started_at.elapsed().as_millis() as i64;
            finalize_admin_response(&state, response, admin_entry).await
        }
        Err(failure) => {
            let mut admin_entry = *failure.admin_entry;
            admin_entry.created_at = created_at;
            admin_entry.method = request_method;
            admin_entry.path = request_path;
            admin_entry.query = request_query;
            admin_entry.remote_addr = remote_addr;
            admin_entry.is_stream = false;
            admin_entry.status_code = StatusCode::BAD_GATEWAY.as_u16();
            admin_entry.request_parse_ms += request_parse_ms;
            admin_entry.duration_ms = started_at.elapsed().as_millis() as i64;
            let response = if let Some(structured) =
                classify_standard_proxy_error_detail(&failure.error)
            {
                apply_structured_proxy_error(&mut admin_entry, &structured);
                build_structured_proxy_error_response(&structured)
            } else if let Some(structured_error) = classify_standard_proxy_error(&failure.error) {
                (StatusCode::BAD_GATEWAY, Json(structured_error)).into_response()
            } else {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"code": 502, "message": MSG_PROXY_INTERNAL_ERROR}})),
                )
                    .into_response()
            };
            finalize_admin_response(&state, response, admin_entry).await
        }
    }
}

async fn model_action(
    State(state): State<AppState>,
    Path(rest): Path<String>,
    request: Request,
) -> Response {
    let started_at = Instant::now();
    let created_at = admin::now_rfc3339();
    let request_method = request.method().to_string();
    let request_path = request.uri().path().to_string();
    let request_query = request.uri().query().unwrap_or_default().to_string();
    let remote_addr = request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();

    if !rest.ends_with(":generateContent") {
        let response = (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"code": 404, "message": "接口不存在，请检查请求路径"}})),
        )
            .into_response();
        return finalize_admin_response(
            &state,
            response,
            AdminLogEntry {
                created_at,
                method: request_method,
                path: request_path,
                query: request_query,
                remote_addr,
                is_stream: false,
                status_code: StatusCode::NOT_FOUND.as_u16(),
                duration_ms: started_at.elapsed().as_millis() as i64,
                ..Default::default()
            },
        )
        .await;
    }

    let request_parse_started = Instant::now();
    let (parts, body) = request.into_parts();
    let request_body = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => {
            let (status, message, kind) = request_body_read_error_response(&err);
            let response = proxy_error_response(status, message, "read_request_body", kind);
            return finalize_admin_response(
                &state,
                response,
                AdminLogEntry {
                    created_at,
                    method: request_method,
                    path: request_path,
                    query: request_query,
                    remote_addr,
                    is_stream: false,
                    status_code: status.as_u16(),
                    duration_ms: started_at.elapsed().as_millis() as i64,
                    request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
                    error_source: "proxy".to_string(),
                    error_stage: "read_request_body".to_string(),
                    error_kind: kind.to_string(),
                    error_message: message.to_string(),
                    error_detail: err.to_string(),
                    ..Default::default()
                },
            )
            .await;
        }
    };
    let parsed = serde_json::from_slice::<Value>(&request_body);
    let request_log = RequestLogSnapshot::from_request_body(
        &request_body,
        parsed.as_ref().ok(),
        state.admin.is_some(),
    );

    let parsed_body = match parsed {
        Ok(body) => body,
        Err(err) => {
            let mut admin_entry = AdminLogEntry {
                created_at,
                method: request_method,
                path: request_path,
                query: request_query,
                remote_addr,
                is_stream: false,
                status_code: StatusCode::BAD_REQUEST.as_u16(),
                duration_ms: started_at.elapsed().as_millis() as i64,
                request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
                error_source: "proxy".to_string(),
                error_stage: "parse_request_json".to_string(),
                error_kind: "invalid_json".to_string(),
                error_message: MSG_INVALID_REQUEST_JSON.to_string(),
                error_detail: format!("{MSG_INVALID_REQUEST_JSON}: {err}"),
                ..Default::default()
            };
            request_log.apply_to_entry(&mut admin_entry);
            let response = invalid_json_response();
            return finalize_admin_response(&state, response, admin_entry).await;
        }
    };

    let resolved = match resolve_upstream_for_request_from_header_map(
        &parts.headers,
        &parsed_body,
        &state.config.upstream_base_url,
        &state.config.upstream_api_key,
    ) {
        Ok(resolved) => resolved,
        Err(err) => {
            let status = err.status_code();
            let mut admin_entry = AdminLogEntry {
                created_at,
                method: request_method,
                path: request_path,
                query: request_query,
                remote_addr,
                is_stream: false,
                status_code: status.as_u16(),
                duration_ms: started_at.elapsed().as_millis() as i64,
                request_parse_ms: request_parse_started.elapsed().as_millis() as i64,
                ..Default::default()
            };
            request_log.apply_to_entry(&mut admin_entry);
            let response = (
                status,
                Json(json!({"error": {"code": status.as_u16(), "message": err.to_string()}})),
            )
                .into_response();
            return finalize_admin_response(&state, response, admin_entry).await;
        }
    };
    if request_targets_8k(&parsed_body)
        && state
            .config
            .blocks_gemini_8k_for_upstream(&resolved.base_url)
    {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let response = proxy_error_response(
            status,
            "当前上游渠道暂不支持 8K 图片，请重试其他渠道",
            "select_upstream",
            "upstream_8k_blocked",
        );
        let mut admin_entry = request_log.base_entry();
        admin_entry.created_at = created_at;
        admin_entry.method = request_method;
        admin_entry.path = request_path;
        admin_entry.query = request_query;
        admin_entry.remote_addr = remote_addr;
        admin_entry.status_code = status.as_u16();
        admin_entry.request_parse_ms = request_parse_started.elapsed().as_millis() as i64;
        admin_entry.duration_ms = started_at.elapsed().as_millis() as i64;
        return finalize_admin_response(&state, response, admin_entry).await;
    }
    let block_cache_key = state
        .upstream_block_cache
        .as_ref()
        .map(|_| UpstreamBlockCacheKey::new(&request_path, &resolved.base_url, &parsed_body));
    if let Some(cache) = state.upstream_block_cache.as_ref()
        && let Some(key) = block_cache_key.as_ref()
        && let Some(hit) = cache.get(key).await
    {
        let mut admin_entry = block_cache_hit_entry(&request_log, &hit);
        admin_entry.created_at = created_at;
        admin_entry.method = request_method;
        admin_entry.path = request_path;
        admin_entry.query = request_query;
        admin_entry.remote_addr = remote_addr;
        admin_entry.is_stream = false;
        admin_entry.request_parse_ms = request_parse_started.elapsed().as_millis() as i64;
        admin_entry.duration_ms = started_at.elapsed().as_millis() as i64;
        let response = response_from_block_cache_hit(hit);
        return finalize_admin_response(&state, response, admin_entry).await;
    }

    let request_parse_ms = request_parse_started.elapsed().as_millis() as i64;
    let target_path = format!("/v1beta/models/{rest}");
    let provider = resolve_provider(&resolved.base_url);
    match forward_gemini_request(
        state.clone(),
        resolved,
        target_path,
        parts,
        parsed_body,
        request_log.clone(),
        block_cache_key,
    )
    .await
    {
        Ok((response, mut admin_entry)) => {
            admin_entry.created_at = created_at;
            admin_entry.method = request_method;
            admin_entry.path = request_path;
            admin_entry.query = request_query;
            admin_entry.remote_addr = remote_addr;
            admin_entry.is_stream = false;
            admin_entry.request_parse_ms = request_parse_ms;
            admin_entry.duration_ms = started_at.elapsed().as_millis() as i64;
            finalize_admin_response(&state, response, admin_entry).await
        }
        Err(failure) => {
            let mut admin_entry = *failure.admin_entry;
            admin_entry.created_at = created_at;
            admin_entry.method = request_method;
            admin_entry.path = request_path;
            admin_entry.query = request_query;
            admin_entry.remote_addr = remote_addr;
            admin_entry.is_stream = false;
            admin_entry.status_code = StatusCode::BAD_GATEWAY.as_u16();
            admin_entry.request_parse_ms = request_parse_ms;
            admin_entry.duration_ms = started_at.elapsed().as_millis() as i64;
            let response = if provider.kind() != ProviderKind::Aiapidev {
                if let Some(structured) = classify_standard_proxy_error_detail(&failure.error) {
                    apply_structured_proxy_error(&mut admin_entry, &structured);
                    build_structured_proxy_error_response(&structured)
                } else if let Some(structured_error) = classify_standard_proxy_error(&failure.error)
                {
                    (StatusCode::BAD_GATEWAY, Json(structured_error)).into_response()
                } else {
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({"error": {"code": 502, "message": MSG_PROXY_INTERNAL_ERROR}})),
                    )
                        .into_response()
                }
            } else {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"code": 502, "message": MSG_PROXY_INTERNAL_ERROR}})),
                )
                    .into_response()
            };
            finalize_admin_response(&state, response, admin_entry).await
        }
    }
}

async fn forward_gemini_request(
    state: AppState,
    resolved: ResolvedUpstream,
    target_path: String,
    parts: axum::http::request::Parts,
    body: Value,
    request_log: RequestLogSnapshot,
    block_cache_key: Option<UpstreamBlockCacheKey>,
) -> Result<(Response, AdminLogEntry), ForwardRequestFailure> {
    let content_type_header = parts.headers.get(CONTENT_TYPE).cloned();
    let accept_header = parts.headers.get(ACCEPT).cloned();
    let request_query = parts.uri.query();
    let admin_enabled = state.admin.is_some();
    let mut admin_entry = request_log.base_entry();
    let output_mode = get_output_mode(request_query, &body);
    admin_entry.output_mode = match output_mode {
        OutputMode::Base64 => "base64".to_string(),
        OutputMode::Url => "url".to_string(),
    };
    let provider = resolve_provider(&resolved.base_url);

    let admin_stats = state.admin.as_ref().map(|admin| admin.stats());
    let cache_tracking = build_request_cache_tracking(admin_stats);

    let (body, expected_upscale_images) = match provider.kind() {
        ProviderKind::Grsai => {
            return forward_grsai_gemini_request(
                state,
                &resolved,
                &target_path,
                Request::from_parts(parts, body),
                output_mode,
                admin_entry,
                block_cache_key.as_ref(),
            )
            .await;
        }
        ProviderKind::Aiapidev => {
            let external_proxy_prefix = state.config.resolved_external_image_proxy_prefix();
            let rewritten_body = rewrite_aiapidev_request_body(
                body,
                &external_proxy_prefix,
                &state.config.image_fetch_external_proxy_domains,
            );
            let target_path = rewrite_aiapidev_model_path(&target_path);
            let request_upstream =
                admin_enabled.then(|| admin::sanitize_json_value_for_log(&rewritten_body));
            let upstream_build_started = Instant::now();
            let response = handle_aiapidev_response(
                &resolved,
                &target_path,
                request_query,
                rewritten_body,
                output_mode,
                &state.upstream_client,
                &state.image_client,
                state.response_inline_data_fetch_service.as_ref(),
                state.config.as_ref(),
                state.upstream_block_cache.as_ref(),
                block_cache_key.as_ref(),
            )
            .await;
            let upstream_build_ms = upstream_build_started.elapsed().as_millis() as i64;

            admin_entry.upstream_build_ms = upstream_build_ms;
            admin_entry.request_upstream = request_upstream
                .as_ref()
                .map(|value| value.pretty.clone())
                .unwrap_or_default();
            admin_entry.request_upstream_images = request_upstream
                .as_ref()
                .map(|value| value.image_urls.clone())
                .unwrap_or_default();
            admin_entry.status_code = response.status().as_u16();
            return Ok((response, admin_entry));
        }
        ProviderKind::Transparent
            if target_path == mai_token_nb3::MODEL_PATH
                && crate::provider::is_youzan_base_url(&resolved.base_url) =>
        {
            let (body, output_mode) = match youzan::nb3(&body, output_mode) {
                Ok(prepared) => prepared,
                Err(error) => return Ok(error.response(admin_entry)),
            };
            if output_mode == OutputMode::Url {
                admin_entry.output_mode = "url".to_string();
            }
            return sync_images::forward(
                &state,
                &resolved,
                body,
                sync_images::Protocol::YouzanNb3(output_mode),
                admin_entry,
                block_cache_key.as_ref(),
            )
            .await;
        }
        ProviderKind::MaiToken if target_path == mai_token_nb3::MODEL_PATH => {
            let invalid_input = |message| {
                gemini_proxy_error_response(
                    admin_entry.clone(),
                    StatusCode::BAD_REQUEST,
                    message,
                    "validate_request",
                    "invalid_request",
                    message,
                )
            };
            let route = match mai_token_nb3::route(&body) {
                Ok(route) => route,
                Err(message) => return Ok(invalid_input(message)),
            };
            match route {
                mai_token_nb3::Route::Images => {
                    let body = match mai_token_nb3::images_request(body, output_mode) {
                        Ok(body) => body,
                        Err(message) => return Ok(invalid_input(message)),
                    };
                    return sync_images::forward(
                        &state,
                        &resolved,
                        body,
                        sync_images::Protocol::MaiTokenNb3(output_mode),
                        admin_entry,
                        block_cache_key.as_ref(),
                    )
                    .await;
                }
                mai_token_nb3::Route::Upscale => match mai_token_nb3::upscale_request(body) {
                    Ok((body, image_count)) => (body, Some(image_count)),
                    Err(message) => return Ok(invalid_input(message)),
                },
                mai_token_nb3::Route::UnsupportedTransparent8k => {
                    return Ok(reject_mai_token_nb3_transparent_8k(admin_entry));
                }
                mai_token_nb3::Route::SvgLayering => {
                    let message = "当前渠道不支持可编辑 SVG 分层";
                    return Ok(gemini_proxy_error_response(
                        admin_entry,
                        StatusCode::SERVICE_UNAVAILABLE,
                        message,
                        "select_upstream",
                        "unsupported_image_task",
                        message,
                    ));
                }
                mai_token_nb3::Route::Passthrough => (body, None),
            }
        }
        ProviderKind::MaiToken | ProviderKind::Transparent => (body, None),
    };

    let request_image_prepare_started = Instant::now();
    let request_image_materialize_started = Instant::now();
    let mut materialized = match materialize_request_images_with_services(
        body,
        state.blob_runtime.as_ref(),
        &RequestMaterializeServices {
            image_client: state.image_client.clone(),
            max_image_bytes: crate::image_io::REQUEST_MAX_IMAGE_BYTES,
            allow_private_networks: false,
            enable_webp_optimization: state.config.enable_request_image_webp_optimization,
            fetch_service: state.request_inline_data_fetch_service.clone(),
            cache_observer: cache_tracking.observer.clone(),
        },
    )
    .await
    {
        Ok(materialized) => materialized,
        Err(err) => {
            admin_entry.request_image_prepare_ms =
                request_image_prepare_started.elapsed().as_millis() as i64;
            update_request_cache_hits(&mut admin_entry, &cache_tracking);
            return request_image_error::response(
                admin_entry,
                err,
                expected_upscale_images.is_some(),
            );
        }
    };
    if expected_upscale_images.is_some() {
        let inspected =
            mai_token_nb3_upscale::validate_inputs(&mut materialized, &state.blob_runtime).await;
        match inspected {
            Ok(false) => {}
            Ok(true) => {
                admin_entry.request_image_prepare_ms =
                    request_image_prepare_started.elapsed().as_millis() as i64;
                update_request_cache_hits(&mut admin_entry, &cache_tracking);
                return Ok(reject_mai_token_nb3_transparent_8k(admin_entry));
            }
            Err(error) => {
                admin_entry.request_image_prepare_ms =
                    request_image_prepare_started.elapsed().as_millis() as i64;
                update_request_cache_hits(&mut admin_entry, &cache_tracking);
                if let Some(input) = error.downcast_ref::<StructuredProxyError>() {
                    return Ok(gemini_proxy_error_response(
                        admin_entry,
                        StatusCode::BAD_REQUEST,
                        input.message,
                        input.stage,
                        input.kind,
                        &input.detail,
                    ));
                }
                return Err(ForwardRequestFailure::new(error, admin_entry));
            }
        }
    }
    let request_image_materialize_ms =
        request_image_materialize_started.elapsed().as_millis() as i64;
    let request_upstream = admin_enabled.then(|| {
        admin::sanitize_materialized_request_for_log(
            &materialized.request,
            &materialized.replacements,
        )
    });
    let request_encode_started = Instant::now();
    let encoded = match encode_request_body(
        materialized.request,
        materialized.replacements.clone(),
        state.blob_runtime.as_ref(),
    )
    .await
    {
        Ok(encoded) => encoded,
        Err(err) => {
            admin_entry.request_image_materialize_ms = request_image_materialize_ms;
            admin_entry.request_image_fetch_work_ms = materialized.fetch_work_ms;
            admin_entry.request_image_store_work_ms = materialized.store_work_ms;
            admin_entry.request_image_prepare_ms =
                request_image_prepare_started.elapsed().as_millis() as i64;
            update_request_cache_hits(&mut admin_entry, &cache_tracking);
            return Err(ForwardRequestFailure::new(err, admin_entry));
        }
    };
    let request_encode_ms = request_encode_started.elapsed().as_millis() as i64;
    let request_image_prepare_ms = request_image_prepare_started.elapsed().as_millis() as i64;
    admin_entry.request_image_prepare_ms = request_image_prepare_ms;
    admin_entry.request_image_materialize_ms = request_image_materialize_ms;
    admin_entry.request_image_fetch_work_ms = materialized.fetch_work_ms;
    admin_entry.request_image_store_work_ms = materialized.store_work_ms;
    admin_entry.request_encode_ms = request_encode_ms;

    let upstream_build_started = Instant::now();
    for replacement in &materialized.replacements {
        if let Err(err) = state.blob_runtime.remove(&replacement.blob).await {
            update_request_cache_hits(&mut admin_entry, &cache_tracking);
            return Err(ForwardRequestFailure::new(err, admin_entry));
        }
    }
    drop(materialized.replacements);

    let upstream_url = build_upstream_url(&resolved.base_url, &target_path, request_query)
        .map_err(|err| {
            update_request_cache_hits(&mut admin_entry, &cache_tracking);
            ForwardRequestFailure::new(err, admin_entry.clone())
        })?;

    let reader = state
        .blob_runtime
        .open_reader(&encoded.body_blob)
        .await
        .map_err(|err| {
            update_request_cache_hits(&mut admin_entry, &cache_tracking);
            ForwardRequestFailure::new(err, admin_entry.clone())
        })?;
    let request_stream = ReaderStream::new(reader);
    let mut upstream_request = state
        .upstream_client
        .post(upstream_url)
        .body(reqwest::Body::wrap_stream(request_stream))
        .header("content-length", encoded.content_length.to_string());
    if let Some(value) = content_type_header {
        upstream_request = upstream_request.header(CONTENT_TYPE, value);
    }
    if let Some(value) = accept_header {
        upstream_request = upstream_request.header(ACCEPT, value);
    }
    if expected_upscale_images.is_none() {
        upstream_request = upstream_request.header("x-goog-api-key", resolved.api_key.clone());
    }
    upstream_request =
        upstream_request.header(AUTHORIZATION, format!("Bearer {}", resolved.api_key));

    let upstream_response = match upstream_request.send().await {
        Ok(response) => response,
        Err(err) => {
            if let Err(remove_err) = state.blob_runtime.remove(&encoded.body_blob).await {
                update_request_cache_hits(&mut admin_entry, &cache_tracking);
                return Err(ForwardRequestFailure::new(remove_err, admin_entry));
            }
            update_request_cache_hits(&mut admin_entry, &cache_tracking);
            return Err(ForwardRequestFailure::new(err, admin_entry));
        }
    };
    state
        .blob_runtime
        .remove(&encoded.body_blob)
        .await
        .map_err(|err| {
            update_request_cache_hits(&mut admin_entry, &cache_tracking);
            ForwardRequestFailure::new(err, admin_entry.clone())
        })?;
    drop(encoded);
    let upstream_build_ms = upstream_build_started.elapsed().as_millis() as i64;
    admin_entry.upstream_build_ms = upstream_build_ms;
    update_request_cache_hits(&mut admin_entry, &cache_tracking);
    admin_entry.request_upstream = request_upstream
        .as_ref()
        .map(|value| value.pretty.clone())
        .unwrap_or_default();
    admin_entry.request_upstream_images = request_upstream
        .as_ref()
        .map(|value| value.image_urls.clone())
        .unwrap_or_default();

    let (response, response_durations) = match handle_non_stream_response(
        &state,
        &resolved,
        upstream_response,
        output_mode,
        expected_upscale_images,
        block_cache_key.as_ref(),
    )
    .await
    {
        Ok(result) => result,
        Err(err) => return Err(ForwardRequestFailure::new(err, admin_entry)),
    };
    admin_entry.status_code = response.status().as_u16();
    admin_entry.response_process_ms = response_durations.response_process_ms;
    admin_entry.upload_ms = response_durations.upload_ms;
    Ok((response, admin_entry))
}

async fn forward_grsai_gemini_request(
    state: AppState,
    resolved: &ResolvedUpstream,
    target_path: &str,
    request: Request<Value>,
    output_mode: OutputMode,
    mut admin_entry: AdminLogEntry,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Result<(Response, AdminLogEntry), ForwardRequestFailure> {
    let raw_model = target_path
        .strip_prefix("/v1beta/models/")
        .and_then(|value| value.strip_suffix(":generateContent"))
        .unwrap_or_default();
    let query = request.uri().query();
    let params = match crate::grsai::extract_gemini_params(request.body(), raw_model, query) {
        Ok(params) => params,
        Err(err) if err.http_status == StatusCode::BAD_REQUEST => {
            return Ok(gemini_proxy_error_response(
                admin_entry,
                StatusCode::BAD_REQUEST,
                &err.message,
                "validate_request",
                "invalid_request",
                err.body_text,
            ));
        }
        Err(err) => {
            return Ok(gemini_proxy_error_response(
                admin_entry,
                err.http_status,
                downstream_grsai_error_message(&err),
                "parse_upstream_response",
                "invalid_request",
                err.message,
            ));
        }
    };
    if params.prompt.trim().is_empty() {
        return Ok(gemini_proxy_error_response(
            admin_entry,
            StatusCode::BAD_REQUEST,
            "请求内容不能为空，请检查后再试",
            "validate_request",
            "invalid_request",
            "Gemini prompt is empty",
        ));
    }

    let request_body = crate::grsai::build_grsai_request_body(&params);
    let request_upstream = state
        .admin
        .as_ref()
        .map(|_| admin::sanitize_json_value_for_log(&request_body));
    let upstream_url = build_upstream_url(
        &resolved.base_url,
        crate::grsai::IMAGE_GENERATION_PATH,
        None,
    )
    .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;

    let upstream_build_started = Instant::now();
    let upstream_response = state
        .upstream_client
        .post(upstream_url)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {}", resolved.api_key))
        .json(&request_body)
        .send()
        .await
        .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
    admin_entry.upstream_build_ms = upstream_build_started.elapsed().as_millis() as i64;
    admin_entry.request_upstream = request_upstream
        .as_ref()
        .map(|value| value.pretty.clone())
        .unwrap_or_default();
    admin_entry.request_upstream_images = request_upstream
        .as_ref()
        .map(|value| value.image_urls.clone())
        .unwrap_or_default();

    let response_started = Instant::now();
    let status = upstream_response.status();
    let body_bytes = upstream_response.bytes().await.map_err(|err| {
        ForwardRequestFailure::new(
            StructuredProxyError::new(
                MSG_READ_UPSTREAM_BODY_FAILED,
                "read_upstream_body",
                "body_truncated",
                err.to_string(),
            ),
            admin_entry.clone(),
        )
    })?;

    let parsed = crate::grsai::parse_grsai_response(status, &body_bytes);
    if let Some(response) = grsai_copyright_response(status, &parsed, &state, block_cache_key).await
    {
        admin_entry.status_code = response.status().as_u16();
        return Ok((response, admin_entry));
    }
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(err) => {
            let kind = if err.message.contains("解析上游服务响应失败") {
                "invalid_json"
            } else if err.http_status == StatusCode::UNAUTHORIZED {
                "upstream_auth_failed"
            } else if err.http_status == StatusCode::TOO_MANY_REQUESTS {
                "upstream_rate_limited"
            } else {
                "upstream_request_failed"
            };
            return Ok(gemini_proxy_error_response(
                admin_entry,
                err.http_status,
                downstream_grsai_error_message(&err),
                "parse_upstream_response",
                kind,
                err.message,
            ));
        }
    };

    if !parsed.status.eq_ignore_ascii_case("succeeded") {
        return Ok(gemini_proxy_error_response(
            admin_entry,
            StatusCode::BAD_GATEWAY,
            MSG_UPSTREAM_REQUEST_FAILED,
            "parse_upstream_response",
            "upstream_status_not_succeeded",
            format!(
                "grsai status not succeeded: status={}, failure_reason={:?}, error_detail={:?}",
                parsed.status, parsed.failure_reason, parsed.error_detail
            ),
        ));
    }
    let image_url = match parsed.image_urls.first().cloned() {
        Some(image_url) => image_url,
        None => {
            return Ok(gemini_proxy_error_response(
                admin_entry,
                StatusCode::BAD_GATEWAY,
                MSG_UPSTREAM_REQUEST_FAILED,
                "parse_upstream_response",
                "missing_image_url",
                "grsai response missing image url",
            ));
        }
    };

    let response = build_grsai_gemini_response(
        &state.image_client,
        state.response_inline_data_fetch_service.as_ref(),
        state.config.as_ref(),
        output_mode,
        &image_url,
    )
    .await
    .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
    admin_entry.status_code = response.status().as_u16();
    admin_entry.response_process_ms = response_started.elapsed().as_millis() as i64;
    Ok((response, admin_entry))
}

async fn build_grsai_gemini_response(
    image_client: &reqwest::Client,
    fetch_service: Option<&Arc<InlineDataUrlFetchService>>,
    config: &Config,
    output_mode: OutputMode,
    image_url: &str,
) -> Result<Response> {
    let (data, mime_type) = match output_mode {
        OutputMode::Url => {
            let external_proxy_prefix = config.resolved_external_image_proxy_prefix();
            let final_url =
                if config.proxy_special_upstream_urls && !external_proxy_prefix.is_empty() {
                    wrap_external_proxy_url(&external_proxy_prefix, image_url)
                } else {
                    image_url.to_string()
                };
            let mime_type = crate::image_io::normalize_image_mime_type(None, image_url);
            (final_url, mime_type)
        }
        OutputMode::Base64 => {
            let fetched =
                crate::response_rewrite::fetch_result_image(image_client, fetch_service, image_url)
                    .await?;
            (
                base64::engine::general_purpose::STANDARD.encode(fetched.bytes),
                fetched.mime_type,
            )
        }
    };

    let payload = json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{
                    "inlineData": {
                        "mimeType": mime_type,
                        "data": data
                    }
                }]
            },
            "finishReason": "STOP",
            "safetyRatings": []
        }],
        "usageMetadata": {
            "promptTokenCount": 1,
            "candidatesTokenCount": 1,
            "totalTokenCount": 2
        }
    });
    let mut response = Response::new(Body::from(serde_json::to_vec(&payload)?));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok(response)
}

async fn grsai_copyright_response(
    status: StatusCode,
    parsed: &Result<crate::grsai::GrsaiResult, crate::grsai::GrsaiError>,
    state: &AppState,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Option<Response> {
    let (status, message) = match parsed {
        Ok(task) if task.status.eq_ignore_ascii_case("failed") => (
            StatusCode::BAD_GATEWAY,
            copyright_violation_message(&task.raw_data)?,
        ),
        Err(error) if !status.is_success() || error.upstream_code.is_some_and(|code| code != 0) => {
            let message = match &error.raw_json {
                Some(value) => copyright_violation_message(value)?,
                None => error.body_text.as_str(),
            };
            let status = if status.is_success() {
                error.http_status
            } else {
                status
            };
            (status, message)
        }
        _ => return None,
    };
    if classify_blockable_upstream_error(status, message.as_bytes())
        != Some(COPYRIGHT_VIOLATION_REASON)
    {
        return None;
    }
    Some(
        upstream_block_cache_json_error_response(
            status,
            json!({"error": {"code": status.as_u16(), "message": message}}),
            state.upstream_block_cache.as_ref(),
            block_cache_key,
        )
        .await,
    )
}

fn downstream_grsai_error_message(err: &crate::grsai::GrsaiError) -> &'static str {
    if err.http_status == StatusCode::UNAUTHORIZED {
        return "上游服务鉴权失败，请检查密钥后再试";
    }
    if err.http_status == StatusCode::TOO_MANY_REQUESTS {
        return "上游服务限流，请稍后再试";
    }
    if err.message.contains("解析上游服务响应失败") {
        return MSG_PARSE_UPSTREAM_JSON_FAILED;
    }
    MSG_UPSTREAM_REQUEST_FAILED
}

fn reject_mai_token_nb3_transparent_8k(admin_entry: AdminLogEntry) -> (Response, AdminLogEntry) {
    let message = "当前上游渠道暂不支持 8K 透明图片，请重试其他渠道";
    gemini_proxy_error_response(
        admin_entry,
        StatusCode::SERVICE_UNAVAILABLE,
        message,
        "select_upstream",
        "upstream_8k_transparent_unsupported",
        message,
    )
}

fn gemini_proxy_error_response(
    mut admin_entry: AdminLogEntry,
    status: StatusCode,
    message: &str,
    stage: &'static str,
    kind: &'static str,
    detail: impl Into<String>,
) -> (Response, AdminLogEntry) {
    admin_entry.status_code = status.as_u16();
    admin_entry.error_source = "proxy".to_string();
    admin_entry.error_stage = stage.to_string();
    admin_entry.error_kind = kind.to_string();
    admin_entry.error_message = message.to_string();
    admin_entry.error_detail = detail.into();
    (
        proxy_error_response(status, message, stage, kind),
        admin_entry,
    )
}

fn grsai_openai_proxy_error_response(
    mut admin_entry: AdminLogEntry,
    status: StatusCode,
    message: &str,
    stage: &'static str,
    kind: &'static str,
    detail: impl Into<String>,
) -> (Response, AdminLogEntry) {
    admin_entry.status_code = status.as_u16();
    admin_entry.error_source = "proxy".to_string();
    admin_entry.error_stage = stage.to_string();
    admin_entry.error_kind = kind.to_string();
    admin_entry.error_message = message.to_string();
    admin_entry.error_detail = detail.into();
    let response = if stage == "parse_upstream_response"
        && matches!(
            kind,
            "upstream_auth_failed" | "upstream_rate_limited" | "upstream_request_failed"
        ) {
        openai_upstream_error_response(status, message, stage, kind)
    } else {
        proxy_error_response(status, message, stage, kind)
    };
    (response, admin_entry)
}

async fn forward_openai_image_request(
    deadline: tokio::time::Instant,
    state: AppState,
    resolved: ResolvedUpstream,
    mut request_body: Value,
    request_query: Option<String>,
    request_log: RequestLogSnapshot,
    block_cache_key: Option<UpstreamBlockCacheKey>,
) -> Result<(Response, AdminLogEntry), ForwardRequestFailure> {
    let admin_enabled = state.admin.is_some();
    let mut admin_entry = request_log.base_entry();
    admin_entry.output_mode = "url".to_string();
    let cache_tracking =
        build_request_cache_tracking(state.admin.as_ref().map(|admin| admin.stats()));
    let provider = resolve_provider(&resolved.base_url);

    if youzan::is_seedream(&resolved.base_url, &request_body) {
        let body = match youzan::seedream(&request_body) {
            Ok(body) => body,
            Err(error) => return Ok(error.response(admin_entry)),
        };
        return sync_images::forward(
            &state,
            &resolved,
            body,
            sync_images::Protocol::YouzanSeedream,
            admin_entry,
            block_cache_key.as_ref(),
        )
        .await;
    }

    let image_task_protocol = if provider.kind() == ProviderKind::MaiToken
        && crate::mai_token::is_seedream_55_office_request(&request_body)
    {
        Some(image_tasks::Protocol::MaiTokenOffice)
    } else if provider.kind() == ProviderKind::MaiToken
        && crate::mai_token::is_seedream_55_request(&request_body)
    {
        Some(image_tasks::Protocol::MaiToken)
    } else if crate::mikoto::matches(&resolved.base_url, &request_body) {
        Some(image_tasks::Protocol::Mikoto)
    } else if crate::provider::is_doudou_base_url(&resolved.base_url)
        && crate::doudou::is_seedream_55_request(&request_body)
    {
        Some(image_tasks::Protocol::DouDou)
    } else {
        None
    };
    if let Some(protocol) = image_task_protocol {
        return Ok(image_tasks::handle(
            protocol,
            &state,
            &resolved,
            request_body,
            admin_entry,
            block_cache_key.as_ref(),
            deadline,
        )
        .await);
    }

    let is_api888_seedream =
        crate::openai_image::is_api888_seedream_55_request(&resolved.base_url, &request_body);
    let is_ai666_seedream =
        crate::openai_image::is_ai666_seedream_55_request(&resolved.base_url, &request_body);
    let max_reference_images = MAX_OPENAI_REFERENCE_IMAGES;
    if openai_image_reference_image_count(&request_body) > max_reference_images {
        let error_message = format!("参考图片最多支持 {max_reference_images} 张，请减少后再试");
        admin_entry.status_code = StatusCode::BAD_REQUEST.as_u16();
        admin_entry.error_source = "proxy".to_string();
        admin_entry.error_stage = "validate_request".to_string();
        admin_entry.error_kind = "too_many_reference_images".to_string();
        admin_entry.error_message = error_message.clone();
        admin_entry.error_detail =
            format!("reference image count exceeds limit: max={max_reference_images}");
        let response = proxy_error_response(
            StatusCode::BAD_REQUEST,
            &error_message,
            "validate_request",
            "too_many_reference_images",
        );
        return Ok((response, admin_entry));
    }
    let ai666_dimensions = if is_ai666_seedream {
        crate::openai_image::ai666_seedream_2k_output_dimensions(&request_body)
    } else {
        None
    };
    if ai666_dimensions.is_some()
        && let Err(error) = state.config.validate_bucket_upload()
    {
        let message = "AI666 2K 图片交付需要配置 R2";
        admin_entry.status_code = StatusCode::SERVICE_UNAVAILABLE.as_u16();
        admin_entry.error_detail = error.to_string();
        let response = proxy_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            message,
            "ai666_validate_delivery",
            "r2_not_configured",
        );
        return Ok((response, admin_entry));
    }

    if provider.kind() == ProviderKind::MaiToken {
        crate::mai_token::upgrade_direct_office_request(&mut request_body);
    }
    let request_upstream = admin_enabled.then(|| admin::sanitize_json_value_for_log(&request_body));

    match provider.kind() {
        ProviderKind::Grsai => {
            return forward_grsai_openai_image_request(
                state,
                resolved,
                request_body,
                request_query,
                admin_entry,
                block_cache_key.as_ref(),
            )
            .await;
        }
        ProviderKind::Aiapidev => {
            let upstream_build_started = Instant::now();
            let response = handle_aiapidev_openai_image_response(
                &resolved,
                request_query.as_deref(),
                request_body,
                &state.upstream_client,
                state.config.as_ref(),
                state.upstream_block_cache.as_ref(),
                block_cache_key.as_ref(),
            )
            .await;

            admin_entry.upstream_build_ms = upstream_build_started.elapsed().as_millis() as i64;
            admin_entry.request_upstream = request_upstream
                .as_ref()
                .map(|value| value.pretty.clone())
                .unwrap_or_default();
            admin_entry.request_upstream_images = request_upstream
                .as_ref()
                .map(|value| value.image_urls.clone())
                .unwrap_or_default();
            admin_entry.status_code = response.status().as_u16();
            return Ok((response, admin_entry));
        }
        ProviderKind::MaiToken | ProviderKind::Transparent => {}
    }

    if !is_api888_seedream
        && !crate::openai_image::is_ai666_seedream_family_request(&resolved.base_url, &request_body)
        && state
            .config
            .should_use_openai_image_edits_for_upstream(&resolved.base_url)
        && openai_image_request_has_images(&request_body)
    {
        let upstream_build_started = Instant::now();
        let upstream_url = build_upstream_url(
            &resolved.base_url,
            "/v1/images/edits",
            request_query.as_deref(),
        )
        .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
        let form = match build_openai_image_edit_form(
            &state.image_client,
            state.request_inline_data_fetch_service.as_ref(),
            cache_tracking.observer.as_ref(),
            &request_body,
            &resolved.base_url,
        )
        .await
        {
            Ok(form) => form,
            Err(err) => {
                update_request_cache_hits(&mut admin_entry, &cache_tracking);
                return request_image_error::response(admin_entry, err, false);
            }
        };
        let upstream_response = state
            .upstream_client
            .post(upstream_url)
            .header(AUTHORIZATION, format!("Bearer {}", resolved.api_key))
            .multipart(form)
            .send()
            .await
            .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;

        admin_entry.upstream_build_ms = upstream_build_started.elapsed().as_millis() as i64;
        admin_entry.request_upstream = request_upstream
            .as_ref()
            .map(|value| value.pretty.clone())
            .unwrap_or_default();
        admin_entry.request_upstream_images = request_upstream
            .as_ref()
            .map(|value| value.image_urls.clone())
            .unwrap_or_default();

        let (response, response_durations) = handle_openai_image_response(
            upstream_response,
            state.uploader.as_ref(),
            state.config.as_ref(),
            state.upstream_block_cache.as_ref(),
            block_cache_key.as_ref(),
            None,
        )
        .await
        .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
        admin_entry.status_code = response.status().as_u16();
        admin_entry.response_process_ms = response_durations.response_process_ms;
        admin_entry.upload_ms = response_durations.upload_ms;
        update_request_cache_hits(&mut admin_entry, &cache_tracking);
        return Ok((response, admin_entry));
    }

    let upstream_build_started = Instant::now();
    let upstream_url = build_upstream_url(
        &resolved.base_url,
        "/v1/images/generations",
        request_query.as_deref(),
    )
    .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
    let upstream_response = state
        .upstream_client
        .post(upstream_url)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {}", resolved.api_key))
        .json(&request_body)
        .send()
        .await
        .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;

    admin_entry.upstream_build_ms = upstream_build_started.elapsed().as_millis() as i64;
    admin_entry.request_upstream = request_upstream
        .as_ref()
        .map(|value| value.pretty.clone())
        .unwrap_or_default();
    admin_entry.request_upstream_images = request_upstream
        .as_ref()
        .map(|value| value.image_urls.clone())
        .unwrap_or_default();

    let handle = handle_openai_image_response(
        upstream_response,
        state.uploader.as_ref(),
        state.config.as_ref(),
        state.upstream_block_cache.as_ref(),
        block_cache_key.as_ref(),
        ai666_dimensions,
    );
    let handled = if ai666_dimensions.is_some() {
        match tokio::time::timeout_at(deadline, handle).await {
            Ok(result) => result,
            Err(_) => {
                admin_entry.status_code = StatusCode::GATEWAY_TIMEOUT.as_u16();
                let response = proxy_error_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    "AI666 图片交付超时，请核对已生成的任务",
                    "ai666_delivery",
                    "image_delivery_timeout",
                );
                return Ok((response, admin_entry));
            }
        }
    } else {
        handle.await
    };
    let (response, response_durations) =
        handled.map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
    admin_entry.status_code = response.status().as_u16();
    admin_entry.response_process_ms = response_durations.response_process_ms;
    admin_entry.upload_ms = response_durations.upload_ms;
    Ok((response, admin_entry))
}

async fn forward_grsai_openai_image_request(
    state: AppState,
    resolved: ResolvedUpstream,
    request_body: Value,
    request_query: Option<String>,
    mut admin_entry: AdminLogEntry,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Result<(Response, AdminLogEntry), ForwardRequestFailure> {
    let params = match crate::grsai::extract_openai_params(&request_body) {
        Ok(params) => params,
        Err(err) => {
            let detail = err.message.clone();
            let (status, message, kind): (StatusCode, String, &'static str) =
                if err.http_status == StatusCode::BAD_REQUEST {
                    (StatusCode::BAD_REQUEST, detail.clone(), "invalid_request")
                } else {
                    (
                        err.http_status,
                        downstream_grsai_error_message(&err).to_string(),
                        "invalid_request",
                    )
                };
            return Ok(grsai_openai_proxy_error_response(
                admin_entry,
                status,
                &message,
                "validate_request",
                kind,
                detail,
            ));
        }
    };
    if params.prompt.trim().is_empty() {
        return Ok(grsai_openai_proxy_error_response(
            admin_entry,
            StatusCode::BAD_REQUEST,
            "请求内容不能为空，请检查后再试",
            "validate_request",
            "invalid_request",
            "OpenAI prompt is empty",
        ));
    }

    let request_body = crate::grsai::build_grsai_request_body(&params);
    let upstream_url = build_upstream_url(
        &resolved.base_url,
        crate::grsai::IMAGE_GENERATION_PATH,
        request_query.as_deref(),
    )
    .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;

    let request_upstream = state
        .admin
        .as_ref()
        .map(|_| admin::sanitize_json_value_for_log(&request_body));

    let upstream_build_started = Instant::now();
    let upstream_response = state
        .upstream_client
        .post(upstream_url)
        .header(AUTHORIZATION, format!("Bearer {}", resolved.api_key))
        .header(CONTENT_TYPE, "application/json")
        .json(&request_body)
        .send()
        .await
        .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
    admin_entry.upstream_build_ms = upstream_build_started.elapsed().as_millis() as i64;
    admin_entry.request_upstream = request_upstream
        .as_ref()
        .map(|value| value.pretty.clone())
        .unwrap_or_default();
    admin_entry.request_upstream_images = request_upstream
        .as_ref()
        .map(|value| value.image_urls.clone())
        .unwrap_or_default();

    let response_started = Instant::now();
    let status = upstream_response.status();
    let body_bytes = upstream_response.bytes().await.map_err(|err| {
        ForwardRequestFailure::new(
            StructuredProxyError::new(
                MSG_READ_UPSTREAM_BODY_FAILED,
                "read_upstream_body",
                "body_truncated",
                err.to_string(),
            ),
            admin_entry.clone(),
        )
    })?;

    let parsed = crate::grsai::parse_grsai_response(status, &body_bytes);
    if let Some(response) = grsai_copyright_response(status, &parsed, &state, block_cache_key).await
    {
        admin_entry.status_code = response.status().as_u16();
        return Ok((response, admin_entry));
    }
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(err) => {
            let kind = if err.message.contains("解析上游服务响应失败") {
                "invalid_json"
            } else if err.http_status == StatusCode::UNAUTHORIZED {
                "upstream_auth_failed"
            } else if err.http_status == StatusCode::TOO_MANY_REQUESTS {
                "upstream_rate_limited"
            } else {
                "upstream_request_failed"
            };
            return Ok(grsai_openai_proxy_error_response(
                admin_entry,
                err.http_status,
                downstream_grsai_error_message(&err),
                "parse_upstream_response",
                kind,
                err.message,
            ));
        }
    };

    if !parsed.status.eq_ignore_ascii_case("succeeded") {
        return Ok(grsai_openai_proxy_error_response(
            admin_entry,
            StatusCode::BAD_GATEWAY,
            MSG_UPSTREAM_REQUEST_FAILED,
            "parse_upstream_response",
            "upstream_status_not_succeeded",
            format!(
                "grsai status not succeeded: status={}, failure_reason={:?}, error_detail={:?}",
                parsed.status, parsed.failure_reason, parsed.error_detail
            ),
        ));
    }
    let image_url = match parsed.image_urls.first().cloned() {
        Some(image_url) => image_url,
        None => {
            return Ok(grsai_openai_proxy_error_response(
                admin_entry,
                StatusCode::BAD_GATEWAY,
                MSG_UPSTREAM_REQUEST_FAILED,
                "parse_upstream_response",
                "missing_image_url",
                "grsai response missing image url",
            ));
        }
    };

    let final_url = build_openai_image_output_url(state.config.as_ref(), "grsai", &image_url);
    let uploaded = vec![crate::openai_image::UploadedImage { url: final_url }];
    let created = parsed.end_time.or(parsed.start_time).unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    });
    let final_json = crate::openai_image::build_response_payload_from_uploaded(&uploaded, created);
    let final_body = serde_json::to_vec(&final_json)
        .map_err(|err| ForwardRequestFailure::new(err, admin_entry.clone()))?;
    let mut response = Response::new(Body::from(final_body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    admin_entry.status_code = response.status().as_u16();
    admin_entry.response_process_ms = response_started.elapsed().as_millis() as i64;
    Ok((response, admin_entry))
}

fn openai_image_request_has_images(request_body: &Value) -> bool {
    openai_image_reference_image_count(request_body) > 0
}

fn openai_image_reference_image_count(request_body: &Value) -> usize {
    OPENAI_IMAGE_REFERENCE_FIELDS
        .iter()
        .filter_map(|field| request_body.get(field).and_then(Value::as_array))
        .map(Vec::len)
        .sum()
}

async fn build_openai_image_edit_form(
    image_client: &reqwest::Client,
    fetch_service: Option<&Arc<InlineDataUrlFetchService>>,
    cache_observer: Option<&CacheObserver>,
    request_body: &Value,
    base_url: &str,
) -> Result<reqwest::multipart::Form> {
    let object = request_body
        .as_object()
        .ok_or_else(|| anyhow!("请求内容必须是 JSON 对象，请检查后再试"))?;
    let mut image_urls = Vec::new();
    for field in OPENAI_IMAGE_REFERENCE_FIELDS {
        let Some(value) = object.get(field) else {
            continue;
        };
        let array = value
            .as_array()
            .ok_or_else(|| anyhow!("{field} 必须是数组，请检查后再试"))?;
        image_urls.extend(array);
    }
    if image_urls.is_empty() {
        return Err(anyhow!("image 必须是数组，请检查后再试"));
    }

    let is_subapi = Url::parse(base_url).is_ok_and(|url| url.host_str() == Some(SUBAPI_IMAGE_HOST));
    let image_field = if is_subapi && image_urls.len() > 1 {
        "image[]"
    } else {
        "image"
    };

    let mut form = reqwest::multipart::Form::new();
    for (key, value) in object {
        if OPENAI_IMAGE_REFERENCE_FIELDS.contains(&key.as_str())
            || (is_subapi && key == "response_format")
        {
            continue;
        }
        let field_value = multipart_text_value(value)?;
        form = form.text(key.clone(), field_value);
    }

    for (index, image_url) in image_urls.into_iter().enumerate() {
        let image_url = image_url
            .as_str()
            .ok_or_else(|| anyhow!("image 中的图片地址必须是字符串"))?;
        let fetched = fetch_openai_image_edit_reference(
            image_client,
            fetch_service,
            cache_observer,
            image_url,
        )
        .await
        .map_err(|err| {
            crate::request_materialize::RequestImageFetchError::attach(err, Some(index + 1))
        })?;
        let file_name = filename_from_url(image_url).unwrap_or_else(|| "image.png".to_string());
        let part = reqwest::multipart::Part::bytes(fetched.bytes.to_vec())
            .file_name(file_name)
            .mime_str(&fetched.mime_type)?;
        form = form.part(image_field, part);
    }

    Ok(form)
}

async fn fetch_openai_image_edit_reference(
    image_client: &reqwest::Client,
    fetch_service: Option<&Arc<InlineDataUrlFetchService>>,
    cache_observer: Option<&CacheObserver>,
    image_url: &str,
) -> Result<crate::image_io::FetchedInlineData> {
    if let Some(fetch_service) = fetch_service {
        let fetched = fetch_service.fetch(image_url).await?;
        if let Some(observer) = cache_observer {
            observer(image_url, fetched.from_cache);
        }
        return Ok(crate::image_io::FetchedInlineData {
            mime_type: fetched.mime_type,
            bytes: fetched.bytes,
        });
    }

    crate::image_io::fetch_image_as_inline_data(
        image_client,
        image_url,
        crate::image_io::REQUEST_MAX_IMAGE_BYTES,
    )
    .await
}

fn multipart_text_value(value: &Value) -> Result<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(boolean) => Ok(boolean.to_string()),
        Value::Null => Ok(String::new()),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).map_err(Into::into),
    }
}

fn filename_from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let segment = parsed.path_segments()?.next_back()?.trim();
    if segment.is_empty() {
        return None;
    }
    Some(segment.to_string())
}

async fn handle_non_stream_response(
    state: &AppState,
    resolved: &ResolvedUpstream,
    upstream_response: reqwest::Response,
    output_mode: OutputMode,
    expected_upscale_images: Option<usize>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Result<(Response, ResponseStageDurations)> {
    let image_client = &state.image_client;
    let fetch_service = state.response_inline_data_fetch_service.as_ref();
    let config = state.config.as_ref();
    let response_started = Instant::now();
    let status = upstream_response.status();
    let content_type = upstream_response
        .headers()
        .get(CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let body_bytes = upstream_response
        .bytes()
        .await
        .map_err(upstream_body_read_error)?;

    if !status.is_success() {
        if expected_upscale_images.is_some() {
            let response = sync_images::upstream_failure(
                state,
                resolved,
                block_cache_key,
                status,
                &body_bytes,
            )
            .await;
            return Ok((
                response,
                ResponseStageDurations {
                    response_process_ms: response_started.elapsed().as_millis() as i64,
                    upload_ms: 0,
                },
            ));
        }
        let response_body_bytes = annotate_upstream_error_json(status, &body_bytes)
            .unwrap_or_else(|| body_bytes.to_vec());
        let upstream_status = StatusCode::from_u16(status.as_u16())?;
        let response_status = block_error_response_status(upstream_status, &response_body_bytes);
        maybe_store_upstream_block_error(
            state.upstream_block_cache.as_ref(),
            block_cache_key,
            upstream_status,
            content_type.clone(),
            &response_body_bytes,
        )
        .await;
        let response = raw_response_with_upstream_status(
            response_status,
            upstream_status,
            content_type,
            response_body_bytes,
        );
        return Ok((
            response,
            ResponseStageDurations {
                response_process_ms: response_started.elapsed().as_millis() as i64,
                upload_ms: 0,
            },
        ));
    }

    let json_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(body) => body,
        Err(err) if expected_upscale_images.is_some() => {
            return Err(StructuredProxyError::new(
                MSG_PARSE_UPSTREAM_JSON_FAILED,
                "parse_upstream_response",
                "invalid_json",
                err.to_string(),
            )
            .into());
        }
        Err(_) => {
            let mut response = Response::new(Body::from(body_bytes));
            *response.status_mut() = StatusCode::from_u16(status.as_u16())?;
            response.headers_mut().insert(CONTENT_TYPE, content_type);
            return Ok((
                response,
                ResponseStageDurations {
                    response_process_ms: response_started.elapsed().as_millis() as i64,
                    upload_ms: 0,
                },
            ));
        }
    };

    drop(body_bytes);
    let final_json = if expected_upscale_images.is_some() {
        json_body
    } else {
        normalize_special_markdown_image_response(
            json_body,
            output_mode,
            image_client,
            fetch_service,
            config,
        )
        .await?
    };
    let mut final_json = normalize_gemini_response(final_json);
    if let Some(count) = expected_upscale_images {
        mai_token_nb3_upscale::prepare_result(
            &mut final_json,
            count,
            output_mode,
            image_client,
            fetch_service,
        )
        .await?;
    }
    optimize_inline_data_images(&mut final_json, config)?;
    let mut upload_ms = 0_i64;
    if output_mode == OutputMode::Url {
        let upload_started = Instant::now();
        finalize_output_urls(
            &mut final_json,
            &state.blob_runtime,
            &state.uploader,
            config,
        )
        .await?;
        if expected_upscale_images.is_some() {
            mai_token_nb3_upscale::verify_result_urls(&final_json)?;
        }
        upload_ms = upload_started.elapsed().as_millis() as i64;
    }
    let final_body = serde_json::to_vec(&final_json)?;
    let mut response = Response::new(Body::from(final_body));
    *response.status_mut() = StatusCode::from_u16(status.as_u16())?;
    response.headers_mut().insert(CONTENT_TYPE, content_type);
    if !config.admin_password.trim().is_empty() {
        response
            .extensions_mut()
            .insert(ResponseLogSnapshot::from_value(&final_json));
    }
    let total_process_ms = response_started.elapsed().as_millis() as i64;
    Ok((
        response,
        ResponseStageDurations {
            response_process_ms: total_process_ms.saturating_sub(upload_ms),
            upload_ms,
        },
    ))
}

async fn handle_openai_image_response(
    upstream_response: reqwest::Response,
    uploader: &Uploader,
    config: &Config,
    block_cache: Option<&Arc<UpstreamBlockCache>>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
    ai666_dimensions: Option<(u32, u32)>,
) -> Result<(Response, ResponseStageDurations)> {
    let response_started = Instant::now();
    let status = upstream_response.status();
    let content_type = upstream_response
        .headers()
        .get(CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let body_bytes = upstream_response.bytes().await.map_err(|err| {
        StructuredProxyError::new(
            MSG_READ_UPSTREAM_BODY_FAILED,
            "read_upstream_body",
            "body_truncated",
            err.to_string(),
        )
    })?;

    if !status.is_success() {
        let upstream_status = StatusCode::from_u16(status.as_u16())?;
        maybe_store_upstream_block_error(
            block_cache,
            block_cache_key,
            upstream_status,
            content_type.clone(),
            &body_bytes,
        )
        .await;
        let response = raw_response_with_upstream_status(
            block_error_response_status(upstream_status, &body_bytes),
            upstream_status,
            content_type,
            body_bytes.to_vec(),
        );
        return Ok((
            response,
            ResponseStageDurations {
                response_process_ms: response_started.elapsed().as_millis() as i64,
                upload_ms: 0,
            },
        ));
    }

    let mut upstream_body: Value = serde_json::from_slice(&body_bytes).map_err(|err| {
        StructuredProxyError::new(
            MSG_PARSE_UPSTREAM_JSON_FAILED,
            "parse_upstream_response",
            "invalid_json",
            err.to_string(),
        )
    })?;
    drop(body_bytes);
    let image_items = extract_openai_image_items(&mut upstream_body)?;
    if ai666_dimensions.is_some() && image_items.len() != 1 {
        return Err(StructuredProxyError::new(
            "AI666 单图任务必须返回一张图片",
            "ai666_validate_image",
            "invalid_image_count",
            format!("expected one AI666 image, got {}", image_items.len()),
        )
        .into());
    }

    enum PreparedOpenAiImageItem {
        Decoded {
            bytes: bytes::Bytes,
            mime_type: String,
        },
        Url(String),
    }

    let multi_item = image_items.len() > 1;
    let mut prepared_items = Vec::with_capacity(image_items.len());
    for image_item in image_items {
        match image_item {
            OpenAiImageItem::B64Json(base64_image) => {
                let (bytes, detected_mime_type) =
                    crate::upload::decode_base64_image_in_place(base64_image).map_err(|err| {
                        StructuredProxyError::new(
                            MSG_DECODE_UPSTREAM_B64_FAILED,
                            "decode_b64_json",
                            "invalid_base64",
                            err.to_string(),
                        )
                    })?;
                prepared_items.push(PreparedOpenAiImageItem::Decoded {
                    bytes,
                    mime_type: detected_mime_type.unwrap_or("image/png").to_string(),
                });
                if multi_item {
                    tokio::task::yield_now().await;
                }
            }
            OpenAiImageItem::DataUrl {
                mime_type,
                data_base64,
            } => {
                let (bytes, detected_mime_type) =
                    crate::upload::decode_base64_image_in_place(data_base64).map_err(|err| {
                        StructuredProxyError::new(
                            MSG_DECODE_UPSTREAM_B64_FAILED,
                            "decode_data_url",
                            "invalid_base64",
                            err.to_string(),
                        )
                    })?;
                prepared_items.push(PreparedOpenAiImageItem::Decoded {
                    bytes,
                    mime_type: detected_mime_type.map(str::to_string).unwrap_or(mime_type),
                });
                if multi_item {
                    tokio::task::yield_now().await;
                }
            }
            OpenAiImageItem::Url(url) => {
                prepared_items.push(PreparedOpenAiImageItem::Url(url));
            }
        }
    }

    if let Some(dimensions) = ai666_dimensions {
        let prepared = prepared_items
            .pop()
            .expect("the AI666 response contains one prepared image");
        let bytes = match prepared {
            PreparedOpenAiImageItem::Decoded { bytes, .. } => bytes,
            PreparedOpenAiImageItem::Url(url) => {
                seedream_delivery::download(config, &url, AI666_SEEDREAM_ASSET_HOST)
                    .await
                    .map_err(|error| {
                        StructuredProxyError::new(
                            "下载 AI666 原图失败",
                            "ai666_fetch_result",
                            "image_delivery_failed",
                            error.to_string(),
                        )
                    })?
            }
        };
        let png = seedream_delivery::resize(bytes, dimensions)
            .await
            .map_err(|error| {
                StructuredProxyError::new(
                    "AI666 图片尺寸对齐失败",
                    "ai666_resize_result",
                    "image_delivery_failed",
                    error.to_string(),
                )
            })?;
        prepared_items.push(PreparedOpenAiImageItem::Decoded {
            bytes: png,
            mime_type: "image/png".to_string(),
        });
    }

    let upload_started = Instant::now();
    let mut uploaded = Vec::with_capacity(prepared_items.len());
    for prepared_item in prepared_items {
        match prepared_item {
            PreparedOpenAiImageItem::Decoded { bytes, mime_type } => {
                if ai666_dimensions.is_some() {
                    let image = seedream_delivery::upload(uploader, config, bytes)
                        .await
                        .map_err(|error| {
                            let (message, stage) = match config.bucket_provider() {
                                "oss" => ("AI666 图片上传 OSS 失败", "ai666_upload_oss"),
                                _ => ("AI666 图片上传 R2 失败", "ai666_upload_r2"),
                            };
                            StructuredProxyError::new(
                                message,
                                stage,
                                "image_delivery_failed",
                                error.to_string(),
                            )
                        })?;
                    uploaded.push(image);
                    continue;
                }
                let upload_result = uploader.upload_bytes(bytes, &mime_type).await?;
                let final_url = build_openai_image_output_url(
                    config,
                    &upload_result.provider,
                    &upload_result.url,
                );
                uploaded.push(crate::openai_image::UploadedImage { url: final_url });
            }
            PreparedOpenAiImageItem::Url(url) => {
                let final_url = build_openai_image_output_url(config, "direct", &url);
                uploaded.push(crate::openai_image::UploadedImage { url: final_url });
            }
        }
    }
    let upload_ms = upload_started.elapsed().as_millis() as i64;

    let fallback_created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let final_json =
        crate::openai_image::build_response_payload(upstream_body, &uploaded, fallback_created)?;
    let final_body = serde_json::to_vec(&final_json)?;
    let mut response = Response::new(Body::from(final_body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if !config.admin_password.trim().is_empty() {
        response
            .extensions_mut()
            .insert(ResponseLogSnapshot::from_value(&final_json));
    }
    let total_process_ms = response_started.elapsed().as_millis() as i64;
    Ok((
        response,
        ResponseStageDurations {
            response_process_ms: total_process_ms.saturating_sub(upload_ms),
            upload_ms,
        },
    ))
}

async fn handle_aiapidev_openai_image_response(
    resolved: &ResolvedUpstream,
    request_query: Option<&str>,
    request_body: Value,
    upstream_client: &reqwest::Client,
    config: &Config,
    block_cache: Option<&Arc<UpstreamBlockCache>>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Response {
    let upstream_url =
        match build_upstream_url(&resolved.base_url, "/v1/images/generations", request_query) {
            Ok(url) => url,
            Err(_err) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"code": 502, "message": MSG_UPSTREAM_URL_INVALID}})),
                )
                    .into_response();
            }
        };
    let create_response = upstream_client
        .post(upstream_url)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {}", resolved.api_key))
        .json(&request_body)
        .send()
        .await;

    let create_response = match create_response {
        Ok(response) => response,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"code": 502, "message": classify_reqwest_proxy_message(&err)}})),
            )
                .into_response();
        }
    };

    if !create_response.status().is_success() {
        return raw_reqwest_response(create_response, block_cache, block_cache_key).await;
    }

    let created_task: Value = match create_response.json().await {
        Ok(body) => body,
        Err(_) => {
            return proxy_error_response(
                StatusCode::BAD_GATEWAY,
                MSG_AIAPIDEV_CREATE_PARSE_FAILED,
                "aiapidev_create_task",
                "invalid_json",
            );
        }
    };
    let request_id = created_task
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned);
    let Some(request_id) = request_id else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"code": 502, "message": MSG_AIAPIDEV_MISSING_REQUEST_ID}})),
        )
            .into_response();
    };

    let task_body = match poll_aiapidev_openai_image_task(
        upstream_client,
        resolved,
        &request_id,
        block_cache,
        block_cache_key,
    )
    .await
    {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let status = task_body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    if status != "succeeded" {
        let message = task_body
            .get("errorMessage")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                task_body
                    .get("errorCode")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or(MSG_AIAPIDEV_TASK_FAILED);
        return upstream_block_cache_json_error_response(
            StatusCode::BAD_GATEWAY,
            json!({"error": {"code": 502, "message": message}}),
            block_cache,
            block_cache_key,
        )
        .await;
    }

    let image_urls = extract_aiapidev_image_urls(&task_body);
    if image_urls.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"code": 502, "message": MSG_AIAPIDEV_MISSING_IMAGE_URLS}})),
        )
            .into_response();
    }

    let external_proxy_prefix = config.resolved_external_image_proxy_prefix();
    let uploaded: Vec<_> = image_urls
        .into_iter()
        .map(|image_url| {
            let url = if config.proxy_special_upstream_urls && !external_proxy_prefix.is_empty() {
                wrap_external_proxy_url(&external_proxy_prefix, &image_url)
            } else {
                image_url
            };
            crate::openai_image::UploadedImage { url }
        })
        .collect();
    let fallback_created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let created = crate::openai_image::extract_created_timestamp(&task_body, fallback_created);
    let final_json = crate::openai_image::build_response_payload_from_uploaded(&uploaded, created);

    match serde_json::to_vec(&final_json) {
        Ok(final_body) => {
            let mut response = Response::new(Body::from(final_body));
            *response.status_mut() = StatusCode::OK;
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
        Err(_err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"code": 502, "message": MSG_PROXY_INTERNAL_ERROR}})),
        )
            .into_response(),
    }
}

fn aiapidev_poll_gateway_error(message: &str) -> Box<Response> {
    let response = (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error": {"code": 502, "message": message}})),
    )
        .into_response();
    Box::new(response)
}

async fn poll_aiapidev_openai_image_task(
    upstream_client: &reqwest::Client,
    resolved: &ResolvedUpstream,
    request_id: &str,
    block_cache: Option<&Arc<UpstreamBlockCache>>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> std::result::Result<Value, Box<Response>> {
    let deadline = Instant::now() + AIAPIDEV_MAX_POLL_TIME;
    let mut consecutive_failures = 0usize;
    loop {
        let task_path = format!("/v1/tasks/{request_id}");
        let task_url = build_upstream_url(&resolved.base_url, &task_path, None)
            .map_err(|_| aiapidev_poll_gateway_error(MSG_UPSTREAM_URL_INVALID))?;
        let response = upstream_client
            .get(task_url)
            .header(AUTHORIZATION, format!("Bearer {}", resolved.api_key))
            .send()
            .await;

        let response = match response {
            Ok(response) => response,
            Err(err) => {
                consecutive_failures += 1;
                if consecutive_failures >= AIAPIDEV_MAX_CONSECUTIVE_POLL_FAILURES {
                    let message = classify_reqwest_proxy_message(&err);
                    return Err(aiapidev_poll_gateway_error(message));
                }
                if Instant::now() >= deadline {
                    return Err(Box::new(proxy_error_response(
                        StatusCode::BAD_GATEWAY,
                        MSG_AIAPIDEV_POLL_TIMEOUT,
                        "aiapidev_poll_task",
                        "timeout",
                    )));
                }
                tokio::time::sleep(AIAPIDEV_OPENAI_IMAGE_POLL_INTERVAL).await;
                continue;
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let body_bytes = response
                .bytes()
                .await
                .map_err(|_| aiapidev_poll_gateway_error(MSG_READ_UPSTREAM_BODY_FAILED))?;
            let response_status =
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let is_blockable =
                classify_blockable_upstream_error(response_status, &body_bytes).is_some();
            maybe_store_upstream_block_error(
                block_cache,
                block_cache_key,
                response_status,
                content_type.clone(),
                &body_bytes,
            )
            .await;
            if is_blockable {
                return Err(Box::new(raw_response_with_upstream_status(
                    block_error_response_status(response_status, &body_bytes),
                    response_status,
                    content_type,
                    body_bytes.to_vec(),
                )));
            }
            if !is_aiapidev_retryable_poll_status(response_status) {
                return Err(Box::new(raw_response_with_body(
                    response_status,
                    content_type,
                    body_bytes.to_vec(),
                )));
            }
            consecutive_failures += 1;
            if consecutive_failures >= AIAPIDEV_MAX_CONSECUTIVE_POLL_FAILURES {
                maybe_store_upstream_block_error(
                    block_cache,
                    block_cache_key,
                    response_status,
                    content_type.clone(),
                    &body_bytes,
                )
                .await;
                return Err(Box::new(raw_response_with_body(
                    response_status,
                    content_type,
                    body_bytes.to_vec(),
                )));
            }
            if Instant::now() >= deadline {
                return Err(Box::new(proxy_error_response(
                    StatusCode::BAD_GATEWAY,
                    MSG_AIAPIDEV_POLL_TIMEOUT,
                    "aiapidev_poll_task",
                    "timeout",
                )));
            }
            tokio::time::sleep(AIAPIDEV_OPENAI_IMAGE_POLL_INTERVAL).await;
            continue;
        }
        consecutive_failures = 0;

        let task_body: Value = match response.json().await {
            Ok(body) => body,
            Err(_) => {
                return Err(Box::new(proxy_error_response(
                    StatusCode::BAD_GATEWAY,
                    MSG_AIAPIDEV_POLL_PARSE_FAILED,
                    "aiapidev_parse_task_response",
                    "invalid_json",
                )));
            }
        };
        let status = task_body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if is_aiapidev_terminal_status(&status) {
            return Ok(task_body);
        }
        if Instant::now() >= deadline {
            return Err(Box::new(proxy_error_response(
                StatusCode::BAD_GATEWAY,
                MSG_AIAPIDEV_POLL_TIMEOUT,
                "aiapidev_poll_task",
                "timeout",
            )));
        }
        tokio::time::sleep(AIAPIDEV_OPENAI_IMAGE_POLL_INTERVAL).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_aiapidev_response(
    resolved: &ResolvedUpstream,
    target_path: &str,
    request_query: Option<&str>,
    request_body: Value,
    output_mode: OutputMode,
    upstream_client: &reqwest::Client,
    image_client: &reqwest::Client,
    fetch_service: Option<&Arc<InlineDataUrlFetchService>>,
    config: &Config,
    block_cache: Option<&Arc<UpstreamBlockCache>>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Response {
    let upstream_url = match build_upstream_url(&resolved.base_url, target_path, request_query) {
        Ok(url) => url,
        Err(_err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"code": 502, "message": MSG_UPSTREAM_URL_INVALID}})),
            )
                .into_response();
        }
    };
    let create_response = upstream_client
        .post(upstream_url)
        .header(CONTENT_TYPE, "application/json")
        .header("x-goog-api-key", resolved.api_key.clone())
        .json(&request_body)
        .send()
        .await;

    let create_response = match create_response {
        Ok(response) => response,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"code": 502, "message": classify_reqwest_proxy_message(&err)}})),
            )
                .into_response();
        }
    };

    if !create_response.status().is_success() {
        return raw_reqwest_response(create_response, block_cache, block_cache_key).await;
    }

    let created_task: Value = match create_response.json().await {
        Ok(body) => body,
        Err(_) => {
            return proxy_error_response(
                StatusCode::BAD_GATEWAY,
                MSG_AIAPIDEV_CREATE_PARSE_FAILED,
                "aiapidev_create_task",
                "invalid_json",
            );
        }
    };
    let request_id = created_task
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned);
    let Some(request_id) = request_id else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"code": 502, "message": MSG_AIAPIDEV_MISSING_REQUEST_ID}})),
        )
            .into_response();
    };

    let task_body = match poll_aiapidev_task(
        upstream_client,
        resolved,
        &request_id,
        AIAPIDEV_POLL_INTERVAL,
        block_cache,
        block_cache_key,
    )
    .await
    {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let status = task_body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    if status != "succeeded" {
        let message = task_body
            .get("errorMessage")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                task_body
                    .get("errorCode")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or(MSG_AIAPIDEV_TASK_FAILED);
        return upstream_block_cache_json_error_response(
            StatusCode::BAD_GATEWAY,
            json!({"error": {"code": 502, "message": message}}),
            block_cache,
            block_cache_key,
        )
        .await;
    }

    let final_json = normalize_aiapidev_task_response(
        task_body,
        output_mode,
        image_client,
        fetch_service,
        config,
    )
    .await;
    let final_json = match final_json {
        Ok(body) => body,
        Err(_err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"code": 502, "message": MSG_READ_UPSTREAM_BODY_FAILED}})),
            )
                .into_response();
        }
    };
    let mut final_json = normalize_gemini_response(final_json);
    if let Err(_err) = optimize_inline_data_images(&mut final_json, config) {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"code": 502, "message": MSG_PROXY_INTERNAL_ERROR}})),
        )
            .into_response();
    }

    match serde_json::to_vec(&final_json) {
        Ok(final_body) => {
            let mut response = Response::new(Body::from(final_body));
            *response.status_mut() = StatusCode::OK;
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
        Err(_err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"code": 502, "message": MSG_PROXY_INTERNAL_ERROR}})),
        )
            .into_response(),
    }
}

async fn poll_aiapidev_task(
    upstream_client: &reqwest::Client,
    resolved: &ResolvedUpstream,
    request_id: &str,
    poll_interval: Duration,
    block_cache: Option<&Arc<UpstreamBlockCache>>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> std::result::Result<Value, Box<Response>> {
    let deadline = Instant::now() + AIAPIDEV_MAX_POLL_TIME;
    let mut consecutive_failures = 0usize;
    loop {
        let task_path = format!("/v1beta/tasks/{request_id}");
        let task_url = build_upstream_url(&resolved.base_url, &task_path, None)
            .map_err(|_| aiapidev_poll_gateway_error(MSG_UPSTREAM_URL_INVALID))?;
        let response = upstream_client
            .get(task_url)
            .header("x-goog-api-key", resolved.api_key.clone())
            .send()
            .await;

        let response = match response {
            Ok(response) => response,
            Err(err) => {
                consecutive_failures += 1;
                if consecutive_failures >= AIAPIDEV_MAX_CONSECUTIVE_POLL_FAILURES {
                    let message = classify_reqwest_proxy_message(&err);
                    return Err(aiapidev_poll_gateway_error(message));
                }
                if Instant::now() >= deadline {
                    return Err(Box::new(proxy_error_response(
                        StatusCode::BAD_GATEWAY,
                        MSG_AIAPIDEV_POLL_TIMEOUT,
                        "aiapidev_poll_task",
                        "timeout",
                    )));
                }
                tokio::time::sleep(poll_interval).await;
                continue;
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let body_bytes = response
                .bytes()
                .await
                .map_err(|_| aiapidev_poll_gateway_error(MSG_READ_UPSTREAM_BODY_FAILED))?;
            let response_status =
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let is_blockable =
                classify_blockable_upstream_error(response_status, &body_bytes).is_some();
            maybe_store_upstream_block_error(
                block_cache,
                block_cache_key,
                response_status,
                content_type.clone(),
                &body_bytes,
            )
            .await;
            if is_blockable {
                return Err(Box::new(raw_response_with_upstream_status(
                    block_error_response_status(response_status, &body_bytes),
                    response_status,
                    content_type,
                    body_bytes.to_vec(),
                )));
            }
            if !is_aiapidev_retryable_poll_status(response_status) {
                return Err(Box::new(raw_response_with_body(
                    response_status,
                    content_type,
                    body_bytes.to_vec(),
                )));
            }
            consecutive_failures += 1;
            if consecutive_failures >= AIAPIDEV_MAX_CONSECUTIVE_POLL_FAILURES {
                maybe_store_upstream_block_error(
                    block_cache,
                    block_cache_key,
                    response_status,
                    content_type.clone(),
                    &body_bytes,
                )
                .await;
                return Err(Box::new(raw_response_with_body(
                    response_status,
                    content_type,
                    body_bytes.to_vec(),
                )));
            }
            if Instant::now() >= deadline {
                return Err(Box::new(proxy_error_response(
                    StatusCode::BAD_GATEWAY,
                    MSG_AIAPIDEV_POLL_TIMEOUT,
                    "aiapidev_poll_task",
                    "timeout",
                )));
            }
            tokio::time::sleep(poll_interval).await;
            continue;
        }
        consecutive_failures = 0;

        let task_body: Value = match response.json().await {
            Ok(body) => body,
            Err(_) => {
                return Err(Box::new(proxy_error_response(
                    StatusCode::BAD_GATEWAY,
                    MSG_AIAPIDEV_POLL_PARSE_FAILED,
                    "aiapidev_parse_task_response",
                    "invalid_json",
                )));
            }
        };
        let status = task_body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if is_aiapidev_terminal_status(&status) {
            return Ok(task_body);
        }
        if Instant::now() >= deadline {
            return Err(Box::new(proxy_error_response(
                StatusCode::BAD_GATEWAY,
                MSG_AIAPIDEV_POLL_TIMEOUT,
                "aiapidev_poll_task",
                "timeout",
            )));
        }
        tokio::time::sleep(poll_interval).await;
    }
}

fn is_aiapidev_terminal_status(status: &str) -> bool {
    matches!(
        status,
        "succeeded" | "failed" | "error" | "cancelled" | "canceled" | "timeout"
    )
}

fn is_aiapidev_retryable_poll_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_EARLY
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

async fn raw_reqwest_response(
    upstream_response: reqwest::Response,
    block_cache: Option<&Arc<UpstreamBlockCache>>,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Response {
    let status = upstream_response.status();
    let content_type = upstream_response
        .headers()
        .get(CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let body_bytes = match upstream_response.bytes().await {
        Ok(body) => body,
        Err(_err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"code": 502, "message": MSG_READ_UPSTREAM_BODY_FAILED}})),
            )
                .into_response();
        }
    };

    let upstream_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    maybe_store_upstream_block_error(
        block_cache,
        block_cache_key,
        upstream_status,
        content_type.clone(),
        &body_bytes,
    )
    .await;

    raw_response_with_upstream_status(
        block_error_response_status(upstream_status, &body_bytes),
        upstream_status,
        content_type,
        body_bytes.to_vec(),
    )
}

fn block_error_response_status(status: StatusCode, body: &[u8]) -> StatusCode {
    if classify_blockable_upstream_error(status, body).is_some() {
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    } else {
        status
    }
}

fn raw_response_with_body(
    status: StatusCode,
    content_type: HeaderValue,
    body_bytes: Vec<u8>,
) -> Response {
    let mut response = Response::new(Body::from(body_bytes));
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, content_type);
    response
}

fn raw_response_with_upstream_status(
    status: StatusCode,
    upstream_status: StatusCode,
    content_type: HeaderValue,
    body_bytes: Vec<u8>,
) -> Response {
    let body_bytes = block_error_response_body(upstream_status, &body_bytes);
    let mut response = raw_response_with_body(status, content_type, body_bytes);
    response
        .extensions_mut()
        .insert(OriginalUpstreamStatus(upstream_status));
    response
}

fn response_from_block_cache_hit(hit: crate::upstream_block_cache::BlockCacheHit) -> Response {
    raw_response_with_upstream_status(
        hit.status,
        hit.upstream_status,
        hit.content_type,
        hit.body.to_vec(),
    )
}

fn block_cache_hit_entry(
    request_log: &RequestLogSnapshot,
    hit: &crate::upstream_block_cache::BlockCacheHit,
) -> AdminLogEntry {
    let mut entry = request_log.base_entry();
    entry.status_code = hit.status.as_u16();
    entry.upstream_status_code = hit.upstream_status.as_u16();
    entry.error_source = "proxy".to_string();
    entry.error_stage = "upstream_block_cache".to_string();
    entry.error_kind = "cache_hit".to_string();
    entry.error_message = "upstream block cache hit".to_string();
    entry.error_detail = format!("upstream_block_cache_hit:{}", hit.reason);
    entry
}

fn block_error_response_body(status: StatusCode, body: &[u8]) -> Vec<u8> {
    if classify_blockable_upstream_error(status, body).is_none() {
        return body.to_vec();
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return MSG_UPSTREAM_BLOCKED_INPUT.as_bytes().to_vec();
    };
    let object = if let Some(error) = value.get_mut("error").and_then(Value::as_object_mut) {
        error
    } else if let Some(object) = value.as_object_mut() {
        object
    } else {
        return MSG_UPSTREAM_BLOCKED_INPUT.as_bytes().to_vec();
    };
    object.insert(
        "message".to_string(),
        Value::String(MSG_UPSTREAM_BLOCKED_INPUT.to_string()),
    );
    serde_json::to_vec(&value).unwrap_or_else(|_| MSG_UPSTREAM_BLOCKED_INPUT.as_bytes().to_vec())
}

async fn maybe_store_upstream_block_error(
    cache: Option<&Arc<UpstreamBlockCache>>,
    key: Option<&UpstreamBlockCacheKey>,
    status: StatusCode,
    content_type: HeaderValue,
    body: &[u8],
) -> bool {
    let Some(cache) = cache else {
        return false;
    };
    let Some(key) = key else {
        return false;
    };
    if body.len() > MAX_UPSTREAM_BLOCK_CACHE_BODY_BYTES {
        return false;
    }
    let Some(reason) = classify_blockable_upstream_error(status, body) else {
        return false;
    };
    let response_status = block_error_response_status(status, body);
    let body = block_error_response_body(status, body);
    cache
        .insert(
            key.clone(),
            CachedBlockResponse {
                status: response_status,
                upstream_status: status,
                content_type,
                body: Bytes::from(body),
                reason,
            },
        )
        .await;
    true
}

async fn admin_root(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_admin(&state, &headers).await {
        return response;
    }
    let mut response = StatusCode::FOUND.into_response();
    response
        .headers_mut()
        .insert("location", "/admin/logs".parse().unwrap());
    response
}

async fn admin_logs_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    authorize_admin(&state, &headers)
        .await
        .unwrap_or_else(|| admin::admin_logs_page().into_response())
}

async fn admin_logs_api(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_admin(&state, &headers).await {
        return response;
    }
    match state.admin.as_ref() {
        Some(admin) => admin::admin_logs_response(admin).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn admin_stats_api(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_admin(&state, &headers).await {
        return response;
    }
    match state.admin.as_ref() {
        Some(admin) => admin::admin_stats_response(admin, state.blob_runtime.stats_snapshot()),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn authorize_admin(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let Some(admin) = state.admin.as_ref() else {
        return Some(StatusCode::NOT_FOUND.into_response());
    };
    if !admin.check_basic_auth(headers) {
        return Some(admin.unauthorized_response());
    }
    None
}

async fn finalize_admin_response(
    state: &AppState,
    response: Response,
    mut entry: AdminLogEntry,
) -> Response {
    log_slow_request(state.config.as_ref(), &entry);

    let Some(admin_state) = state.admin.as_ref() else {
        return response;
    };

    let (mut parts, body) = response.into_parts();
    let body_bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    if let Some(status) = parts.extensions.get::<OriginalUpstreamStatus>() {
        entry.upstream_status_code = status.0.as_u16();
    }

    if !body_bytes.is_empty() {
        let snapshot = parts
            .extensions
            .remove::<ResponseLogSnapshot>()
            .or_else(|| {
                serde_json::from_slice::<Value>(&body_bytes)
                    .ok()
                    .map(|value| ResponseLogSnapshot::from_value(&value))
            });
        let sanitized = if let Some(snapshot) = snapshot {
            entry.finish_reason = snapshot.finish_reason;
            if !preserves_admin_error_fields(&entry) {
                let upstream_status = parts
                    .extensions
                    .get::<OriginalUpstreamStatus>()
                    .map(|status| status.0)
                    .unwrap_or(parts.status);
                apply_admin_error_fields(
                    &mut entry,
                    upstream_status,
                    &json!({"error": snapshot.error}),
                    &snapshot.sanitized.pretty,
                );
            }
            snapshot.sanitized
        } else {
            admin::sanitize_json_for_log(&body_bytes)
        };
        entry.response_images = sanitized.image_urls;
        entry.response_downstream = sanitized.pretty;
    }

    entry.status_code = parts.status.as_u16();

    let stats = admin_state.stats();
    admin::apply_admin_stats(stats.as_ref(), &entry);
    admin_state.record(entry).await;

    Response::from_parts(parts, Body::from(body_bytes))
}

fn build_http_client(
    timeout: Duration,
    tls_handshake_timeout: Duration,
    insecure_skip_verify: bool,
) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(tls_handshake_timeout)
        .danger_accept_invalid_certs(insecure_skip_verify)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn log_slow_request(config: &Config, entry: &AdminLogEntry) {
    if config.slow_log_threshold.is_zero() {
        return;
    }
    if entry.duration_ms < config.slow_log_threshold.as_millis() as i64 {
        return;
    }

    tracing::warn!(
        path = entry.path,
        status_code = entry.status_code,
        duration_ms = entry.duration_ms,
        "slow request"
    );
}

fn get_output_mode(query: Option<&str>, body: &Value) -> OutputMode {
    if query_contains_output_url(query) {
        return OutputMode::Url;
    }

    if body
        .get("output")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("url"))
    {
        return OutputMode::Url;
    }

    if body
        .pointer("/generationConfig/imageConfig/output")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("url"))
    {
        return OutputMode::Url;
    }

    if body
        .pointer("/generation_config/image_config/output")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("url"))
    {
        return OutputMode::Url;
    }

    OutputMode::Base64
}

fn build_upstream_url(base_url: &str, path: &str, query: Option<&str>) -> Result<String> {
    let mut parsed = Url::parse(base_url)?;
    parsed.set_path(path);

    let filtered_query = filter_query_without_output(query);
    parsed.set_query(filtered_query.as_deref());
    Ok(parsed.to_string())
}

fn filter_query_without_output(query: Option<&str>) -> Option<String> {
    let query = query?;
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    let mut has_any = false;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key == "output" {
            continue;
        }
        serializer.append_pair(key.as_ref(), value.as_ref());
        has_any = true;
    }
    if has_any {
        Some(serializer.finish())
    } else {
        None
    }
}

fn query_contains_output_url(query: Option<&str>) -> bool {
    query
        .into_iter()
        .flat_map(|query| form_urlencoded::parse(query.as_bytes()))
        .any(|(key, value)| key == "output" && value.trim().eq_ignore_ascii_case("url"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenAiImageItem {
    B64Json(String),
    DataUrl {
        mime_type: String,
        data_base64: String,
    },
    Url(String),
}

fn extract_openai_image_items(body: &mut Value) -> Result<Vec<OpenAiImageItem>> {
    let data = body
        .get_mut("data")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            StructuredProxyError::new(
                MSG_OPENAI_IMAGE_MISSING_DATA,
                "rewrite_openai_image_response",
                "missing_data",
                "上游响应缺少 data 数组",
            )
        })?;
    if data.is_empty() {
        return Err(StructuredProxyError::new(
            MSG_OPENAI_IMAGE_MISSING_DATA,
            "rewrite_openai_image_response",
            "missing_data",
            "上游响应 data 数组为空",
        )
        .into());
    }

    data.iter_mut()
        .map(|item| {
            let key = ["b64_json", "url"]
                .into_iter()
                .find(|key| {
                    item.get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty())
                })
                .ok_or_else(|| {
                    StructuredProxyError::new(
                        MSG_OPENAI_IMAGE_MISSING_PAYLOAD,
                        "rewrite_openai_image_response",
                        "missing_image_payload",
                        "上游响应缺少 data[].b64_json 或 data[].url",
                    )
                })?;
            let Value::String(mut value) = item[key].take() else {
                unreachable!()
            };
            if key == "b64_json" {
                return Ok(OpenAiImageItem::B64Json(value));
            }
            let start = value.len() - value.trim_start().len();
            value.truncate(value.trim_end().len());
            value.drain(..start);
            if let Some(parsed) = parse_openai_image_data_url(&value) {
                let mime_type = parsed.mime_type;
                let length = parsed.data_base64.len();
                let payload_start = value.find(',').expect("parsed data URL has a comma") + 1;
                let payload = &value[payload_start..];
                let start = payload_start + payload.len() - payload.trim_start().len();
                value.truncate(start + length);
                value.drain(..start);
                Ok(OpenAiImageItem::DataUrl {
                    mime_type,
                    data_base64: value,
                })
            } else {
                Ok(OpenAiImageItem::Url(value))
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedOpenAiImageDataUrl<'a> {
    mime_type: String,
    data_base64: &'a str,
}

fn parse_openai_image_data_url(raw: &str) -> Option<ParsedOpenAiImageDataUrl<'_>> {
    let prefix = raw.get(..5)?;
    if !prefix.eq_ignore_ascii_case("data:") {
        return None;
    }
    let payload = &raw[5..];
    let (metadata, data_base64) = payload.split_once(',')?;
    let data_base64 = data_base64.trim();
    if data_base64.is_empty() {
        return None;
    }

    let mut mime_type = None;
    let mut is_base64 = false;
    for (index, segment) in metadata.split(';').enumerate() {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        if index == 0 && segment.contains('/') {
            mime_type = Some(segment.to_ascii_lowercase());
            continue;
        }
        if segment.eq_ignore_ascii_case("base64") {
            is_base64 = true;
        }
    }

    if !is_base64 {
        return None;
    }

    let mime_type = mime_type.unwrap_or_else(|| "image/png".to_string());
    if !mime_type.starts_with("image/") {
        return None;
    }

    Some(ParsedOpenAiImageDataUrl {
        mime_type,
        data_base64,
    })
}

fn build_openai_image_output_url(config: &Config, provider: &str, target_url: &str) -> String {
    if provider.eq_ignore_ascii_case("direct") {
        let openai_proxy_prefix = config.openai_image_upstream_url_proxy_prefix.trim();
        if !openai_proxy_prefix.is_empty() {
            return wrap_external_proxy_url(openai_proxy_prefix, target_url);
        }
        if config.proxy_special_upstream_urls
            && Url::parse(target_url).ok().is_some_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url
                        .host_str()
                        .is_some_and(|host| host == "tianyue.xyz" || host.ends_with(".tianyue.xyz"))
            })
        {
            let external_proxy_prefix = config.resolved_external_image_proxy_prefix();
            if !external_proxy_prefix.is_empty() {
                return wrap_external_proxy_url(&external_proxy_prefix, target_url);
            }
        }
        return target_url.to_string();
    }

    let external_proxy_prefix = config.resolved_external_image_proxy_prefix();
    if config.should_proxy_uploaded_output_url(provider) && !external_proxy_prefix.trim().is_empty()
    {
        return wrap_external_proxy_url(&external_proxy_prefix, target_url);
    }
    target_url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::extract::{Path as AxumPath, State as AxumState};
    use axum::http::Uri;
    use axum::http::header::AUTHORIZATION;
    use axum::http::header::CONTENT_TYPE;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;
    use tower::make::Shared;
    use tower::service_fn;

    #[derive(Clone, Default)]
    struct AiapidevMockState {
        create_paths: Arc<Mutex<Vec<String>>>,
        create_headers: Arc<Mutex<Vec<HeaderMap>>>,
        create_bodies: Arc<Mutex<Vec<Value>>>,
        poll_headers: Arc<Mutex<Vec<HeaderMap>>>,
        poll_responses: Arc<Mutex<VecDeque<MockPollResponse>>>,
    }

    #[derive(Clone, Default)]
    struct MultipartMockState {
        create_paths: Arc<Mutex<Vec<String>>>,
        create_headers: Arc<Mutex<Vec<HeaderMap>>>,
        create_bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    #[derive(Clone, Default)]
    struct GrsaiMockState {
        create_paths: Arc<Mutex<Vec<String>>>,
        create_headers: Arc<Mutex<Vec<HeaderMap>>>,
        create_bodies: Arc<Mutex<Vec<Value>>>,
    }

    #[derive(Clone)]
    enum MockPollResponse {
        Success(Value),
        Error(StatusCode, Value),
    }

    impl Default for MockPollResponse {
        fn default() -> Self {
            Self::Success(json!({
                "requestId": "req_demo",
                "status": "succeeded",
                "result": {
                    "items": [{
                        "url": "https://pub.example.com/result.png",
                        "type": "image"
                    }]
                }
            }))
        }
    }

    #[test]
    fn aiapidev_poll_timeout_is_450_seconds() {
        assert_eq!(AIAPIDEV_MAX_POLL_TIME, Duration::from_secs(450));
    }

    #[test]
    fn aiapidev_openai_image_poll_interval_is_10_seconds() {
        assert_eq!(AIAPIDEV_OPENAI_IMAGE_POLL_INTERVAL, Duration::from_secs(10));
    }

    #[test]
    fn proxy_error_json_contains_structured_fields() {
        let body = proxy_error_json(
            502,
            "解码上游服务响应失败，请稍后再试",
            "proxy",
            "decode_upstream_body",
            "body_decode_failed",
        );

        assert_eq!(body["error"]["code"], 502);
        assert_eq!(body["error"]["message"], "解码上游服务响应失败，请稍后再试");
        assert_eq!(body["error"]["source"], "proxy");
        assert_eq!(body["error"]["stage"], "decode_upstream_body");
        assert_eq!(body["error"]["kind"], "body_decode_failed");
    }

    #[tokio::test]
    async fn aiapidev_flow_polls_task_and_rewrites_result() {
        let state = AiapidevMockState::default();
        let app = Router::new()
            .route(
                "/v1beta/models/nanobananapro-qyj:generateContent",
                post(mock_aiapidev_create),
            )
            .route("/v1beta/tasks/{request_id}", get(mock_aiapidev_poll))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: format!("http://{address}"),
            api_key: "special-key".to_string(),
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{
                    "text": "两张图片合并"
                }]
            }]
        });

        let response = handle_aiapidev_response(
            &resolved,
            "/v1beta/models/nanobananapro-qyj:generateContent",
            Some("output=url"),
            request_body,
            OutputMode::Url,
            &reqwest::Client::new(),
            &reqwest::Client::new(),
            None,
            &crate::test_config(),
            None,
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
            "https://pub.example.com/result.png"
        );

        let create_paths = state.create_paths.lock().await.clone();
        assert_eq!(
            create_paths.as_slice(),
            ["/v1beta/models/nanobananapro-qyj:generateContent"]
        );

        let create_headers = state.create_headers.lock().await;
        assert_eq!(
            create_headers[0]
                .get("x-goog-api-key")
                .and_then(|value| value.to_str().ok()),
            Some("special-key")
        );
        assert!(create_headers[0].get(AUTHORIZATION).is_none());
        drop(create_headers);

        let poll_headers = state.poll_headers.lock().await;
        assert_eq!(
            poll_headers[0]
                .get("x-goog-api-key")
                .and_then(|value| value.to_str().ok()),
            Some("special-key")
        );
        assert!(poll_headers[0].get(AUTHORIZATION).is_none());
        drop(poll_headers);

        let create_bodies = state.create_bodies.lock().await;
        assert_eq!(
            create_bodies[0]["contents"][0]["parts"][0]["text"],
            "两张图片合并"
        );
    }

    #[tokio::test]
    async fn aiapidev_openai_image_flow_polls_task_and_returns_openai_response() {
        let state = AiapidevMockState::default();
        let app = Router::new()
            .route("/v1/images/generations", post(mock_aiapidev_create))
            .route("/v1/tasks/{request_id}", get(mock_aiapidev_poll))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: format!("http://{address}"),
            api_key: "special-key".to_string(),
        };
        let mut config = crate::test_config();
        config.public_base_url = "https://proxy.example.com/base/".to_string();
        config.proxy_special_upstream_urls = true;

        let response = handle_aiapidev_openai_image_response(
            &resolved,
            None,
            json!({
                "model": "gpt-image-2",
                "prompt": "鞋子商业拍摄",
                "image": ["https://img.example.com/demo.png"],
                "response_format": "url"
            }),
            &reqwest::Client::new(),
            &config,
            None,
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["data"][0]["url"],
            "https://proxy.example.com/base/proxy/image?url=https%3A%2F%2Fpub.example.com%2Fresult.png"
        );
        assert_eq!(json_body["usage"]["input_tokens"], 1024);
        assert_eq!(json_body["usage"]["output_tokens"], 1024);
        assert_eq!(json_body["usage"]["total_tokens"], 2048);

        let create_paths = state.create_paths.lock().await.clone();
        assert_eq!(create_paths.as_slice(), ["/v1/images/generations"]);

        let create_headers = state.create_headers.lock().await;
        assert_eq!(
            create_headers[0]
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer special-key")
        );
        assert!(create_headers[0].get("x-goog-api-key").is_none());
        drop(create_headers);

        let poll_headers = state.poll_headers.lock().await;
        assert_eq!(
            poll_headers[0]
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer special-key")
        );
        assert!(poll_headers[0].get("x-goog-api-key").is_none());
        drop(poll_headers);

        let create_bodies = state.create_bodies.lock().await;
        assert_eq!(create_bodies[0]["model"], "gpt-image-2");
        assert_eq!(create_bodies[0]["response_format"], "url");
    }

    #[tokio::test]
    async fn forward_gemini_request_rewrites_aiapidev_base64_inline_data_before_create_call() {
        let mock_state = AiapidevMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_aiapidev_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://www.aiapipro.vip".to_string(),
            api_key: "special-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let config = crate::test_config();
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };
        let request_body = bytes::Bytes::from(
            json!({
                "contents": [{
                    "role": "user",
                    "parts": [{
                        "inlineData": {
                            "data": "iVBORw0KGgoAAAANSUhEUgAAAAUA",
                            "mimeType": "image/png"
                        }
                    }]
                }]
            })
            .to_string(),
        );
        let parsed_body: Value = serde_json::from_slice(&request_body).unwrap();
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-3-pro-image-preview:generateContent?output=url")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.clone()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-3-pro-image-preview:generateContent".to_string(),
            parts,
            parsed_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        let status = response.status();
        let response_body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "unexpected body: {}",
            String::from_utf8_lossy(&response_body)
        );
        assert_eq!(admin_entry.output_mode, "url");

        let create_bodies = mock_state.create_bodies.lock().await;
        assert_eq!(
            create_bodies[0]["contents"][0]["parts"][0]["inline_data"],
            json!({
                "data": "iVBORw0KGgoAAAANSUhEUgAAAAUA",
                "mime_type": "image/png"
            })
        );
        assert!(
            create_bodies[0]["contents"][0]["parts"][0]
                .get("inlineData")
                .is_none()
        );
    }

    #[tokio::test]
    async fn forward_openai_image_request_uses_aiapidev_async_flow() {
        let mock_state = AiapidevMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_aiapidev_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://www.aiapipro.vip".to_string(),
            api_key: "special-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let mut config = crate::test_config();
        config.public_base_url = "https://proxy.example.com/base/".to_string();
        config.proxy_special_upstream_urls = true;
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "model": "gpt-image-2",
                "prompt": "鞋子商业拍摄",
                "image": ["https://img.example.com/demo.png"],
                "response_format": "url"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(admin_entry.output_mode, "url");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["created"], 1_776_959_578_i64);
        assert_eq!(
            json_body["data"][0]["url"],
            "https://proxy.example.com/base/proxy/image?url=https%3A%2F%2Fpub.example.com%2Fresult.png"
        );
        assert_eq!(json_body["usage"]["total_tokens"], 2048);

        let create_paths = mock_state.create_paths.lock().await.clone();
        assert_eq!(create_paths.as_slice(), ["/v1/images/generations"]);

        let create_headers = mock_state.create_headers.lock().await;
        assert_eq!(
            create_headers[0]
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer special-key")
        );
        assert!(create_headers[0].get("x-goog-api-key").is_none());
        drop(create_headers);

        let poll_headers = mock_state.poll_headers.lock().await;
        assert_eq!(
            poll_headers[0]
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer special-key")
        );
        assert!(poll_headers[0].get("x-goog-api-key").is_none());
        drop(poll_headers);

        let create_bodies = mock_state.create_bodies.lock().await;
        assert_eq!(create_bodies[0]["model"], "gpt-image-2");
        assert_eq!(create_bodies[0]["response_format"], "url");
    }

    #[tokio::test]
    async fn forward_openai_image_request_uses_grsai_sync_provider() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "grsai-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let mut config = crate::test_config();
        config.external_image_proxy_prefix =
            "https://proxy.example.com/base/proxy/image?url=".to_string();
        config.proxy_standard_output_urls = true;
        config.openai_image_upstream_url_proxy_prefix =
            "https://proxy.example.com/upstream/image".to_string();
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "model": "",
                "prompt": "两张图片合并",
                "images": [
                    "https://img.example.com/ref-1.png",
                    "https://img.example.com/ref-2.png"
                ],
                "aspect_ratio": "16:9",
                "imageSize": "2K",
                "response_format": "url"
            }),
            Some("unused=1".to_string()),
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(admin_entry.output_mode, "url");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["data"][0]["url"],
            "https://proxy.example.com/base/proxy/image?url=http%3A%2F%2Fpub.example.com%2Fgrsai-result.png"
        );

        let create_paths = mock_state.create_paths.lock().await.clone();
        assert_eq!(create_paths.as_slice(), ["/v1/draw/nano-banana"]);

        let create_headers = mock_state.create_headers.lock().await;
        assert_eq!(
            create_headers[0]
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer grsai-key")
        );
        assert_eq!(
            create_headers[0]
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        drop(create_headers);

        let create_bodies = mock_state.create_bodies.lock().await;
        assert_eq!(create_bodies[0]["model"], "nano-banana-fast");
        assert_eq!(create_bodies[0]["prompt"], "两张图片合并");
        assert_eq!(
            create_bodies[0]["urls"],
            json!([
                "https://img.example.com/ref-1.png",
                "https://img.example.com/ref-2.png"
            ])
        );
        assert_eq!(create_bodies[0]["aspectRatio"], "16:9");
        assert_eq!(create_bodies[0]["imageSize"], "2K");
        assert_eq!(create_bodies[0]["shutProgress"], true);
    }

    #[test]
    fn tianyue_image_output_uses_public_proxy_with_safe_domain_matching() {
        let mut config = crate::test_config();
        config.public_base_url = "https://image.xinbao-ai.cn".to_string();
        for url in [
            "https://dw2.tianyue.xyz/proxy/down_image?token=a.b_c&x=1",
            "https://tianyue.xyz/image.png",
            "https://DW2.TIANYUE.XYZ/image.png",
        ] {
            let result = build_openai_image_output_url(&config, "direct", url);
            let parsed = Url::parse(&result).unwrap();
            assert_eq!(parsed.host_str(), Some("image.xinbao-ai.cn"));
            assert_eq!(parsed.path(), "/proxy/image");
            assert_eq!(
                parsed.query_pairs().collect::<Vec<_>>(),
                vec![("url".into(), url.into())]
            );
        }
        for url in [
            "https://tianyue.xyz.evil.com/image.png",
            "https://eviltianyue.xyz/image.png",
            "https://example.com/tianyue.xyz/image.png",
            "https://example.com/image.png?url=https://dw2.tianyue.xyz",
            "ftp://dw2.tianyue.xyz/image.png",
        ] {
            assert_eq!(build_openai_image_output_url(&config, "direct", url), url);
        }
        let url = "https://dw2.tianyue.xyz/image.png";
        config.proxy_special_upstream_urls = false;
        assert_eq!(build_openai_image_output_url(&config, "direct", url), url);
        config.proxy_special_upstream_urls = true;
        config.external_image_proxy_prefix = "https://external.example/fetch?url=".to_string();
        assert_eq!(
            build_openai_image_output_url(&config, "direct", url),
            wrap_external_proxy_url(&config.external_image_proxy_prefix, url)
        );
        config.openai_image_upstream_url_proxy_prefix =
            "https://openai.example/fetch?url=".to_string();
        assert_eq!(
            build_openai_image_output_url(&config, "direct", url),
            wrap_external_proxy_url(&config.openai_image_upstream_url_proxy_prefix, url)
        );
        config.openai_image_upstream_url_proxy_prefix.clear();
        config.external_image_proxy_prefix.clear();
        config.public_base_url.clear();
        assert_eq!(build_openai_image_output_url(&config, "direct", url), url);
    }

    #[tokio::test]
    async fn tianyue_image_generations_adapts_request_and_proxies_response() {
        for (model, upstream_model, size, aspect_ratio, image_field, reference_count) in [
            (
                "seedream-5-pro",
                "seedream-5-pro-2K",
                "2k",
                "16:9",
                "image",
                2,
            ),
            ("seedream-5.5", "seedream-5.5-2K", "2K", "1:1", "image", 2),
            ("seedream-5.5", "seedream-5.5-2K", "2K", "16:9", "images", 2),
            (
                "seedream-5.5",
                "seedream-5.5-2K",
                "2K",
                "9:16",
                "reference_images",
                10,
            ),
        ] {
            let reference_urls: Vec<String> = (0..reference_count)
                .map(|index| format!("https://img.example/{index}.webp"))
                .collect();
            let expected_images = json!(reference_urls.clone());
            let upstream = Router::new().route(
                "/v1/images/generations",
                post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(headers[AUTHORIZATION], "Bearer tianyue-key");
                    assert_eq!(body["model"], upstream_model);
                    assert_eq!(body["size"], size);
                    assert_eq!(body["prompt"], "draw cat");
                    assert_eq!(body["duration"], 1);
                    assert_eq!(body["aspect_ratio"], aspect_ratio);
                    assert_eq!(body["output_resolution"], "2K");
                    assert_eq!(body["response_format"], "url");
                    assert_eq!(body["images"], expected_images);
                    assert!(body.get("image").is_none());
                    assert!(body.get("reference_images").is_none());
                    Json(json!({
                        "created": 1790729428,
                        "data": [{"url": "https://dw2.tianyue.xyz/proxy/down_image?token=a.b_c&x=1"}],
                        "usage": {"total_tokens": 20, "input_tokens": 10, "output_tokens": 10}
                    }))
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, upstream).await.unwrap();
            });
            let mut config = crate::test_config();
            config.public_base_url = "https://image.xinbao-ai.cn".to_string();
            let upstream_client = reqwest::Client::builder()
                .no_proxy()
                .resolve("api.tianyue.xyz", address)
                .build()
                .unwrap();
            let state = AppState {
                config: Arc::new(config.clone()),
                upstream_client,
                image_client: reqwest::Client::new(),
                uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
                admin: None,
                request_inline_data_fetch_service: None,
                response_inline_data_fetch_service: None,
                blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
                upstream_block_cache: None,
            };
            let request = Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .header(
                    AUTHORIZATION,
                    format!(
                        "Bearer http://api.tianyue.xyz:{}|tianyue-key",
                        address.port()
                    ),
                )
                .body(Body::from(
                    json!({
                        "model": model, "size": size, "prompt": "draw cat",
                        "duration": 1, "aspect_ratio": aspect_ratio, "output_resolution": "2K",
                        (image_field): reference_urls
                    })
                    .to_string(),
                ))
                .unwrap();
            let response = image_generations_action(State(state), request).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["created"], 1790729428_i64);
            assert_eq!(
                body["data"][0]["url"],
                "https://image.xinbao-ai.cn/proxy/image?url=https%3A%2F%2Fdw2.tianyue.xyz%2Fproxy%2Fdown_image%3Ftoken%3Da.b_c%26x%3D1"
            );
            server.abort();
        }
    }

    #[test]
    fn build_openai_image_output_url_keeps_r2_url_without_proxy_prefix_by_default() {
        let mut config = crate::test_config();
        config.external_image_proxy_prefix =
            "https://proxy.example.com/base/proxy/image?url=".to_string();
        config.proxy_standard_output_urls = true;

        let final_url =
            build_openai_image_output_url(&config, "r2", "https://img.example.com/images/demo");

        assert_eq!(final_url, "https://img.example.com/images/demo");
    }

    #[test]
    fn build_openai_image_output_url_can_proxy_r2_url_when_enabled() {
        let mut config = crate::test_config();
        config.external_image_proxy_prefix =
            "https://proxy.example.com/base/proxy/image?url=".to_string();
        config.proxy_standard_output_urls = true;
        config.proxy_r2_output_urls = true;

        let final_url =
            build_openai_image_output_url(&config, "r2", "https://img.example.com/images/demo");

        assert_eq!(
            final_url,
            "https://proxy.example.com/base/proxy/image?url=https%3A%2F%2Fimg.example.com%2Fimages%2Fdemo"
        );
    }

    #[test]
    fn build_openai_image_output_url_can_proxy_r2_when_standard_proxy_flag_is_disabled() {
        let mut config = crate::test_config();
        config.external_image_proxy_prefix =
            "https://proxy.example.com/base/proxy/image?url=".to_string();
        config.proxy_standard_output_urls = false;
        config.proxy_r2_output_urls = true;

        let final_url =
            build_openai_image_output_url(&config, "r2", "https://img.example.com/images/demo");

        assert_eq!(
            final_url,
            "https://proxy.example.com/base/proxy/image?url=https%3A%2F%2Fimg.example.com%2Fimages%2Fdemo"
        );
    }

    #[test]
    fn build_openai_image_output_url_keeps_legacy_url_when_standard_proxy_flag_is_disabled() {
        let mut config = crate::test_config();
        config.external_image_proxy_prefix =
            "https://proxy.example.com/base/proxy/image?url=".to_string();
        config.proxy_standard_output_urls = false;
        config.proxy_r2_output_urls = true;

        let final_url =
            build_openai_image_output_url(&config, "legacy", "https://img.example.com/images/demo");

        assert_eq!(final_url, "https://img.example.com/images/demo");
    }

    #[tokio::test]
    async fn forward_gemini_request_uses_grsai_sync_provider_for_output_url() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "grsai-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let mut config = crate::test_config();
        config.public_base_url = "https://proxy.example.com/base/".to_string();
        config.proxy_special_upstream_urls = true;
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [
                    {"text": "两张图片合并"},
                    {"inlineData": {"data": "https://img.example.com/ref-1.png"}},
                    {"inlineData": {"data": "https://img.example.com/ref-2.png"}}
                ]
            }],
            "generationConfig": {
                "imageConfig": {
                    "aspectRatio": "16:9",
                    "imageSize": "2K"
                }
            }
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-3-pro-image-preview:generateContent?output=url")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-3-pro-image-preview:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(admin_entry.output_mode, "url");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
            "https://proxy.example.com/base/proxy/image?url=https%3A%2F%2Fpub.example.com%2Fgrsai-result.png"
        );

        let create_paths = mock_state.create_paths.lock().await.clone();
        assert_eq!(create_paths.as_slice(), ["/v1/draw/nano-banana"]);

        let create_headers = mock_state.create_headers.lock().await;
        assert_eq!(
            create_headers[0]
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer grsai-key")
        );
        assert_eq!(
            create_headers[0]
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        drop(create_headers);

        let create_bodies = mock_state.create_bodies.lock().await;
        assert_eq!(create_bodies[0]["model"], "nano-banana-pro");
        assert_eq!(create_bodies[0]["prompt"], "两张图片合并");
        assert_eq!(
            create_bodies[0]["urls"],
            json!([
                "https://img.example.com/ref-1.png",
                "https://img.example.com/ref-2.png"
            ])
        );
        assert_eq!(create_bodies[0]["aspectRatio"], "16:9");
        assert_eq!(create_bodies[0]["imageSize"], "2K");
        assert_eq!(create_bodies[0]["shutProgress"], true);
    }

    #[tokio::test]
    async fn forward_gemini_request_uses_grsai_sync_provider_for_base64() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "grsai-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let image_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let config = crate::test_config();
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client,
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "生成香蕉海报"}]
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-2.5-flash-image:generateContent")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-2.5-flash-image:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(admin_entry.output_mode, "base64");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
            base64::engine::general_purpose::STANDARD.encode([137_u8, 80, 78, 71, 13, 10, 26, 10])
        );
        assert_eq!(
            json_body["candidates"][0]["content"]["parts"][0]["inlineData"]["mimeType"],
            "image/png"
        );

        let create_bodies = mock_state.create_bodies.lock().await;
        assert_eq!(create_bodies[0]["model"], "nano-banana-fast");
        assert_eq!(create_bodies[0]["prompt"], "生成香蕉海报");
    }

    #[tokio::test]
    async fn forward_gemini_request_grsai_auth_failure_preserves_401_status() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "bad-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(crate::test_config()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), crate::test_config())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "auth-fail"}]
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-2.5-flash-image:generateContent")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-2.5-flash-image:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(admin_entry.status_code, StatusCode::UNAUTHORIZED.as_u16());
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["code"], 401);
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "upstream_auth_failed");
    }

    #[tokio::test]
    async fn forward_gemini_request_grsai_rate_limit_preserves_429_status() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "limited-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(crate::test_config()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), crate::test_config())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "rate-limit"}]
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-2.5-flash-image:generateContent")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-2.5-flash-image:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            admin_entry.status_code,
            StatusCode::TOO_MANY_REQUESTS.as_u16()
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["code"], 429);
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "upstream_rate_limited");
    }

    #[tokio::test]
    async fn forward_gemini_request_grsai_failed_status_uses_business_error_kind() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "grsai-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(crate::test_config()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), crate::test_config())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "failed-status"}]
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-2.5-flash-image:generateContent")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, _admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-2.5-flash-image:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "upstream_status_not_succeeded");
        assert_ne!(json_body["error"]["kind"], "missing_image_url");
    }

    #[tokio::test]
    async fn forward_gemini_request_grsai_succeeded_without_results_uses_missing_image_url() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "grsai-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(crate::test_config()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), crate::test_config())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "empty-results"}]
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-2.5-flash-image:generateContent")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, _admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-2.5-flash-image:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "missing_image_url");
    }

    #[tokio::test]
    async fn forward_gemini_request_grsai_accepts_sse_final_payload() {
        let state = spawn_grsai_proxy_app_state_with_text_response(
            "data: {\"code\":0,\"msg\":\"success\",\"data\":{\"status\":\"succeeded\",\"results\":[{\"url\":\"http://api.grsai.com/img/sse.png\"}]}}\n\ndata: [DONE]\n",
        )
        .await;
        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "override-key".to_string(),
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "draw"}]
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-3-pro-image-preview:generateContent?output=url")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, _admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-3-pro-image-preview:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
            "http://api.grsai.com/img/sse.png"
        );
    }

    #[tokio::test]
    async fn forward_gemini_request_grsai_business_error_keeps_rust_error_shape() {
        let (state, _) = spawn_grsai_proxy_app_state_with_response(
            StatusCode::OK,
            json!({
                "code": 401,
                "msg": "invalid api key",
                "data": {"failure_reason": "auth"}
            }),
        )
        .await;
        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "override-key".to_string(),
        };
        let request_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "draw"}]
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("/v1beta/models/gemini-3-pro-image-preview:generateContent")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(request_body.to_string()))
            .unwrap();
        let (parts, _) = request.into_parts();

        let (response, _admin_entry) = forward_gemini_request(
            state,
            resolved,
            "/v1beta/models/gemini-3-pro-image-preview:generateContent".to_string(),
            parts,
            request_body,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert!(json_body.get("code").is_none());
        assert!(json_body.get("msg").is_none());
        assert_eq!(json_body["error"]["code"], 401);
        assert_eq!(
            json_body["error"]["message"],
            "上游服务鉴权失败，请检查密钥后再试"
        );
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "upstream_auth_failed");
    }

    #[tokio::test]
    async fn grsai_copyright_errors_return_451_and_are_cached() {
        use tower::ServiceExt;

        for (upstream_status, payload, expected) in [
            (
                StatusCode::BAD_REQUEST,
                json!({"error":{"message":"生成失败：素材版权违规"},"internal":"private"}),
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            ),
            (
                StatusCode::OK,
                json!({"code":0, "data":{"status":"failed","error_detail":"素材版权违规"}}),
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            ),
            (
                StatusCode::OK,
                json!({"code":400, "msg":"素材版权违规"}),
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            ),
            (
                StatusCode::BAD_REQUEST,
                json!({"msg":"尺寸错误","request":{"prompt":"素材版权违规"}}),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let (state, calls) =
                spawn_grsai_proxy_app_state_with_response(upstream_status, payload).await;
            let app = Router::new()
                .route("/v1beta/models/{*rest}", post(model_action))
                .route("/v1/images/generations", post(image_generations_action))
                .with_state(state);
            for (path, body) in [
                (
                    "/v1beta/models/demo:generateContent",
                    json!({"contents":[{"parts":[{"text":"draw"}]}]}),
                ),
                (
                    "/v1/images/generations",
                    json!({"model":"nano-banana-fast","prompt":"draw"}),
                ),
            ] {
                let before = calls.load(Ordering::Relaxed);
                for _ in 0..2 {
                    let request = Request::post(path)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap();
                    let response = app.clone().oneshot(request).await.unwrap();
                    assert_eq!(response.status(), expected, "{path}");
                    if expected == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
                        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                        let value: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(value["error"]["message"], MSG_UPSTREAM_BLOCKED_INPUT);
                        assert!(value.get("internal").is_none());
                    }
                }
                let attempts = if expected == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
                    1
                } else {
                    2
                };
                assert_eq!(calls.load(Ordering::Relaxed) - before, attempts, "{path}");
            }
        }
    }

    #[tokio::test]
    async fn forward_openai_image_request_grsai_missing_image_url_returns_current_proxy_error_shape()
     {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "grsai-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(crate::test_config()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), crate::test_config())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, _admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "prompt": "empty-results"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "missing_image_url");
    }

    #[tokio::test]
    async fn forward_openai_image_request_grsai_auth_failure_preserves_401_status() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "bad-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(crate::test_config()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), crate::test_config())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "prompt": "auth-fail"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(admin_entry.status_code, StatusCode::UNAUTHORIZED.as_u16());
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["code"], "auth_error");
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "upstream_auth_failed");
    }

    #[tokio::test]
    async fn forward_openai_image_request_grsai_rate_limit_preserves_429_status() {
        let mock_state = GrsaiMockState::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_grsai_proxy(state, request).await) }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://api.grsai.com".to_string(),
            api_key: "limited-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap())
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(crate::test_config()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), crate::test_config())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "prompt": "rate-limit"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            admin_entry.status_code,
            StatusCode::TOO_MANY_REQUESTS.as_u16()
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["code"], "upstream_http_429");
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "parse_upstream_response");
        assert_eq!(json_body["error"]["kind"], "upstream_rate_limited");
    }

    #[tokio::test]
    async fn openai_image_edits_multipart_matches_upstream() {
        use tower::ServiceExt;

        let image_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let image_address = image_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let service = service_fn(|_request| async move {
                Ok::<_, Infallible>(
                    (
                        [(CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                        vec![137, 80, 78, 71, 13, 10, 26, 10],
                    )
                        .into_response(),
                )
            });
            axum::serve(image_listener, Shared::new(service))
                .await
                .unwrap();
        });

        let mock_state = MultipartMockState::default();
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream_listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_happyapi_proxy(state, request).await) }
            });
            axum::serve(upstream_listener, Shared::new(service))
                .await
                .unwrap();
        });

        let upstream_client = reqwest::Client::builder()
            .proxy(
                reqwest::Proxy::http(format!("http://127.0.0.1:{}", upstream_address.port()))
                    .unwrap(),
            )
            .build()
            .unwrap();
        let config = crate::test_config();
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::builder()
                .proxy(
                    reqwest::Proxy::http(format!("http://127.0.0.1:{}", image_address.port()))
                        .unwrap(),
                )
                .build()
                .unwrap(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let app = Router::new()
            .route("/v1/images/generations", post(image_generations_action))
            .with_state(state);
        let cases = [
            ("happyapi.org", 3, "image", true),
            ("sub1.yfeng.wang", 1, "image", false),
            ("sub1.yfeng.wang", 3, "image[]", false),
        ];
        for (index, (host, image_count, image_field, has_response_format)) in
            cases.into_iter().enumerate()
        {
            let filenames = &["first.png", "second.png", "third.png"][..image_count];
            let image_urls: Vec<_> = filenames
                .iter()
                .map(|filename| format!("http://img.example.com/{filename}"))
                .collect();
            let body = json!({
                "model": "gpt-image-2",
                "prompt": "鞋子商业拍摄",
                "image": image_urls,
                "size": "2048x2048",
                "quality": "medium",
                "n": 1,
                "response_format": "url"
            });
            let request = Request::post("/v1/images/generations")
                .header(AUTHORIZATION, format!("Bearer http://{host}|edits-key"))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{host}, {image_count}");
            assert_eq!(
                mock_state.create_paths.lock().await[index],
                "/v1/images/edits"
            );

            let headers = mock_state.create_headers.lock().await;
            assert_eq!(headers[index][AUTHORIZATION], "Bearer edits-key");
            assert!(
                headers[index][CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with("multipart/form-data; boundary=")
            );
            drop(headers);

            let bodies = mock_state.create_bodies.lock().await;
            let body_text = String::from_utf8_lossy(&bodies[index]);
            assert!(body_text.contains("name=\"model\"\r\n\r\ngpt-image-2"));
            assert!(body_text.contains("name=\"prompt\"\r\n\r\n鞋子商业拍摄"));
            assert!(body_text.contains("name=\"size\"\r\n\r\n2048x2048"));
            assert!(body_text.contains("Content-Type: image/png"));
            assert_eq!(
                body_text.contains("name=\"response_format\""),
                has_response_format
            );

            let mut file_parts = body_text.lines().filter(|line| {
                line.starts_with("Content-Disposition: ") && line.contains("; filename=")
            });
            for filename in filenames {
                let expected = format!(
                    "Content-Disposition: form-data; name=\"{image_field}\"; filename=\"{filename}\""
                );
                assert_eq!(
                    file_parts.next(),
                    Some(expected.as_str()),
                    "{host}, {image_count}"
                );
            }
            assert!(file_parts.next().is_none());
        }
    }

    #[tokio::test]
    async fn forward_openai_image_request_uses_configured_edits_domain_when_images_alias_exists() {
        let image_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let image_address = image_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let service = service_fn(|_request| async move {
                Ok::<_, Infallible>(
                    (
                        [(CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                        vec![137, 80, 78, 71, 13, 10, 26, 10],
                    )
                        .into_response(),
                )
            });
            axum::serve(image_listener, Shared::new(service))
                .await
                .unwrap();
        });

        let mock_state = MultipartMockState::default();
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream_listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_happyapi_proxy(state, request).await) }
            });
            axum::serve(upstream_listener, Shared::new(service))
                .await
                .unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://edits.example.com".to_string(),
            api_key: "edits-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(
                reqwest::Proxy::http(format!("http://127.0.0.1:{}", upstream_address.port()))
                    .unwrap(),
            )
            .build()
            .unwrap();
        let mut config = crate::test_config();
        config.openai_image_edits_upstream_domains = vec!["edits.example.com".to_string()];
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::builder()
                .proxy(
                    reqwest::Proxy::http(format!("http://127.0.0.1:{}", image_address.port()))
                        .unwrap(),
                )
                .build()
                .unwrap(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, _admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "model": "gpt-image-2",
                "prompt": "鞋子商业拍摄",
                "images": ["http://img.example.com/demo.png"],
                "response_format": "url"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let paths = mock_state.create_paths.lock().await.clone();
        assert_eq!(paths.as_slice(), ["/v1/images/edits"]);
    }

    #[tokio::test]
    async fn forward_openai_image_request_rejects_more_than_ten_reference_images() {
        let resolved = ResolvedUpstream {
            base_url: "http://happyapi.org".to_string(),
            api_key: "happy-key".to_string(),
        };
        let config = crate::test_config();
        let state = test_app_state(config, None);

        let (response, _admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "model": "gpt-image-2",
                "prompt": "鞋子商业拍摄",
                "image": (1..=11)
                    .map(|index| format!("http://img.example.com/{index}.png"))
                    .collect::<Vec<_>>(),
                "response_format": "url"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["error"]["message"],
            "参考图片最多支持 10 张，请减少后再试"
        );
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["kind"], "too_many_reference_images");
    }

    #[tokio::test]
    async fn forward_openai_image_request_rejects_more_than_ten_tianyue_reference_images() {
        let resolved = ResolvedUpstream {
            base_url: "https://api.tianyue.xyz".to_string(),
            api_key: "tianyue-key".to_string(),
        };
        let config = crate::test_config();
        let state = test_app_state(config, None);

        let (response, _admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "model": "seedream-5.5",
                "prompt": "电商产品图",
                "image": (1..=11)
                    .map(|index| format!("https://img.example.com/{index}.png"))
                    .collect::<Vec<_>>(),
                "response_format": "url"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["error"]["message"],
            "参考图片最多支持 10 张，请减少后再试"
        );
        assert_eq!(json_body["error"]["kind"], "too_many_reference_images");
    }

    #[tokio::test]
    async fn forward_openai_image_request_keeps_happyapi_generations_when_images_missing() {
        let mock_state = MultipartMockState::default();
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream_listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_happyapi_proxy(state, request).await) }
            });
            axum::serve(upstream_listener, Shared::new(service))
                .await
                .unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: "http://happyapi.org".to_string(),
            api_key: "happy-key".to_string(),
        };
        let upstream_client = reqwest::Client::builder()
            .proxy(
                reqwest::Proxy::http(format!("http://127.0.0.1:{}", upstream_address.port()))
                    .unwrap(),
            )
            .build()
            .unwrap();
        let config = crate::test_config();
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, _admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            resolved,
            json!({
                "model": "gpt-image-2",
                "prompt": "鞋子商业拍摄",
                "size": "3840x2160",
                "quality": "high",
                "n": 1,
                "response_format": "url"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let paths = mock_state.create_paths.lock().await.clone();
        assert_eq!(paths.as_slice(), ["/v1/images/generations"]);

        let headers = mock_state.create_headers.lock().await;
        assert_eq!(
            headers[0]
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        drop(headers);

        let body: Value =
            serde_json::from_slice(&mock_state.create_bodies.lock().await[0]).unwrap();
        assert_eq!(body["model"], "gpt-image-2");
        assert_eq!(body.get("image"), None);
    }

    #[tokio::test]
    async fn forward_openai_image_request_reuses_request_image_cache_for_happyapi_edits() {
        let image_request_count = Arc::new(AtomicUsize::new(0));
        let image_address = spawn_image_server(Arc::clone(&image_request_count)).await;
        let image_url = format!("http://{image_address}/image.png");

        let mock_state = MultipartMockState::default();
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream_listener.local_addr().unwrap();
        let proxy_state = mock_state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = proxy_state.clone();
                async move { Ok::<_, Infallible>(mock_happyapi_proxy(state, request).await) }
            });
            axum::serve(upstream_listener, Shared::new(service))
                .await
                .unwrap();
        });

        let mut config = crate::test_config();
        config.inline_data_url_memory_cache_max_bytes = 1024;
        config.inline_data_url_background_fetch_wait_timeout = Duration::from_millis(100);
        config.inline_data_url_background_fetch_total_timeout = Duration::from_millis(500);
        let request_fetch_service = crate::cache::InlineDataUrlFetchService::from_config(
            &config,
            reqwest::Client::new(),
            crate::image_io::REQUEST_MAX_IMAGE_BYTES,
            true,
        )
        .unwrap();
        let first_fetch = request_fetch_service.fetch(&image_url).await.unwrap();
        assert!(!first_fetch.from_cache);

        let upstream_client = reqwest::Client::builder()
            .proxy(
                reqwest::Proxy::http(format!("http://127.0.0.1:{}", upstream_address.port()))
                    .unwrap(),
            )
            .build()
            .unwrap();
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client,
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config)),
            admin: None,
            request_inline_data_fetch_service: Some(request_fetch_service),
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
        };

        let (response, _admin_entry) = forward_openai_image_request(
            tokio::time::Instant::now() + state.config.upstream_timeout,
            state,
            ResolvedUpstream {
                base_url: "http://happyapi.org".to_string(),
                api_key: "happy-key".to_string(),
            },
            json!({
                "model": "gpt-image-2",
                "prompt": "鞋子商业拍摄",
                "image": [image_url],
                "response_format": "url"
            }),
            None,
            RequestLogSnapshot::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(image_request_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn request_cache_tracking_records_per_request_cache_hits() {
        let stats = Arc::new(crate::admin::AdminStats::default());
        let tracking = build_request_cache_tracking(Some(Arc::clone(&stats)));
        let observer = tracking.observer.as_ref().unwrap();

        observer("https://img.example/first.png", false);
        observer("https://img.example/first.png", true);
        observer("https://img.example/second.png", true);

        assert_eq!(
            stats.cache_hits.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        assert_eq!(
            tracking.hit_urls.lock().unwrap().clone(),
            vec![
                "https://img.example/first.png".to_string(),
                "https://img.example/second.png".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn model_action_admin_success_sanitizes_request_body_once() {
        let upstream_addr = spawn_generate_content_server(json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "text": "ok"
                    }]
                }
            }]
        }))
        .await;

        let mut config = crate::test_config();
        config.admin_password = "pw".to_string();
        config.upstream_base_url = format!("http://{upstream_addr}");
        config.upstream_api_key = "env-key".to_string();
        let admin = Arc::new(AdminState::new("pw".to_string()));
        let state = test_app_state(config.clone(), Some(Arc::clone(&admin)));

        let response = model_action(
            State(state),
            Path("demo:generateContent".to_string()),
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{
                            "parts": [{
                                "text": "hello"
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let logs = admin.snapshot_logs().await;
        assert_eq!(logs.len(), 1);
        assert!(logs[0].request_raw.contains("\"text\": \"hello\""));
    }

    #[tokio::test]
    async fn model_action_failure_preserves_request_cache_hits_in_admin_log() {
        let image_request_count = Arc::new(AtomicUsize::new(0));
        let image_addr = spawn_image_server(Arc::clone(&image_request_count)).await;
        let image_url = format!("http://{image_addr}/image.png");

        let mut config = crate::test_config();
        config.admin_password = "pw".to_string();
        config.upstream_base_url = "http://127.0.0.1:9".to_string();
        config.upstream_api_key = "env-key".to_string();
        config.inline_data_url_memory_cache_max_bytes = 1024;
        config.inline_data_url_background_fetch_wait_timeout = Duration::from_millis(100);
        config.inline_data_url_background_fetch_total_timeout = Duration::from_millis(500);
        let request_fetch_service = crate::cache::InlineDataUrlFetchService::from_config(
            &config,
            reqwest::Client::new(),
            crate::image_io::REQUEST_MAX_IMAGE_BYTES,
            true,
        )
        .unwrap();
        let first_fetch = request_fetch_service.fetch(&image_url).await.unwrap();
        assert!(!first_fetch.from_cache);

        let admin = Arc::new(AdminState::new("pw".to_string()));
        let mut state = test_app_state(config, Some(Arc::clone(&admin)));
        state.request_inline_data_fetch_service = Some(request_fetch_service);

        let response = model_action(
            State(state),
            Path("demo:generateContent".to_string()),
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{
                            "parts": [{
                                "inlineData": {
                                    "data": image_url
                                }
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let logs = admin.snapshot_logs().await;
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].request_raw_image_cache_hits, vec![image_url]);
        assert_eq!(
            admin
                .stats()
                .cache_hits
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(image_request_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn aiapidev_poll_failure_preserves_upstream_status_and_body() {
        let state = AiapidevMockState::default();
        let app = Router::new()
            .route(
                "/v1beta/models/nanobananapro-qyj:generateContent",
                post(mock_aiapidev_create),
            )
            .route(
                "/v1beta/tasks/{request_id}",
                get(mock_aiapidev_poll_rate_limited),
            )
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: format!("http://{address}"),
            api_key: "special-key".to_string(),
        };

        let response = handle_aiapidev_response(
            &resolved,
            "/v1beta/models/nanobananapro-qyj:generateContent",
            None,
            json!({"contents": []}),
            OutputMode::Url,
            &reqwest::Client::new(),
            &reqwest::Client::new(),
            None,
            &crate::test_config(),
            None,
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["message"], "rate limited");
    }

    #[tokio::test]
    async fn aiapidev_create_invalid_json_returns_structured_proxy_error() {
        let app = Router::new().route(
            "/v1beta/models/nanobananapro-qyj:generateContent",
            post(mock_aiapidev_create_invalid_json),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: format!("http://{address}"),
            api_key: "special-key".to_string(),
        };

        let response = handle_aiapidev_response(
            &resolved,
            "/v1beta/models/nanobananapro-qyj:generateContent",
            None,
            json!({"contents": []}),
            OutputMode::Url,
            &reqwest::Client::new(),
            &reqwest::Client::new(),
            None,
            &crate::test_config(),
            None,
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["error"]["message"],
            "解析任务创建响应失败，请稍后再试"
        );
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "aiapidev_create_task");
        assert_eq!(json_body["error"]["kind"], "invalid_json");
    }

    #[tokio::test]
    async fn aiapidev_poll_invalid_json_returns_structured_proxy_error() {
        let app = Router::new()
            .route(
                "/v1beta/models/nanobananapro-qyj:generateContent",
                post(mock_aiapidev_create),
            )
            .route(
                "/v1beta/tasks/{request_id}",
                get(mock_aiapidev_poll_invalid_json),
            )
            .with_state(AiapidevMockState::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: format!("http://{address}"),
            api_key: "special-key".to_string(),
        };

        let response = handle_aiapidev_response(
            &resolved,
            "/v1beta/models/nanobananapro-qyj:generateContent",
            None,
            json!({"contents": []}),
            OutputMode::Url,
            &reqwest::Client::new(),
            &reqwest::Client::new(),
            None,
            &crate::test_config(),
            None,
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["error"]["message"],
            "解析任务轮询响应失败，请稍后再试"
        );
        assert_eq!(json_body["error"]["source"], "proxy");
        assert_eq!(json_body["error"]["stage"], "aiapidev_parse_task_response");
        assert_eq!(json_body["error"]["kind"], "invalid_json");
    }

    #[tokio::test]
    async fn aiapidev_poll_retryable_failure_recovers_before_failure_limit() {
        let state = AiapidevMockState {
            poll_responses: Arc::new(Mutex::new(VecDeque::from(vec![
                MockPollResponse::Error(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({"error": {"message": "rate limited once"}}),
                ),
                MockPollResponse::Error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": {"message": "upstream busy"}}),
                ),
                MockPollResponse::default(),
            ]))),
            ..Default::default()
        };
        let app = Router::new()
            .route(
                "/v1beta/models/nanobananapro-qyj:generateContent",
                post(mock_aiapidev_create),
            )
            .route(
                "/v1beta/tasks/{request_id}",
                get(mock_aiapidev_poll_from_sequence),
            )
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: format!("http://{address}"),
            api_key: "special-key".to_string(),
        };

        let response = handle_aiapidev_response(
            &resolved,
            "/v1beta/models/nanobananapro-qyj:generateContent",
            Some("output=url"),
            json!({"contents": []}),
            OutputMode::Url,
            &reqwest::Client::new(),
            &reqwest::Client::new(),
            None,
            &crate::test_config(),
            None,
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json_body["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
            "https://pub.example.com/result.png"
        );
        assert_eq!(state.poll_headers.lock().await.len(), 3);
    }

    #[tokio::test]
    async fn aiapidev_poll_returns_last_retryable_response_after_five_failures() {
        let state = AiapidevMockState {
            poll_responses: Arc::new(Mutex::new(VecDeque::from(vec![
                MockPollResponse::Error(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({"error": {"message": "rate limited 1"}}),
                ),
                MockPollResponse::Error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": {"message": "busy 2"}}),
                ),
                MockPollResponse::Error(
                    StatusCode::BAD_GATEWAY,
                    json!({"error": {"message": "gateway 3"}}),
                ),
                MockPollResponse::Error(
                    StatusCode::GATEWAY_TIMEOUT,
                    json!({"error": {"message": "timeout 4"}}),
                ),
                MockPollResponse::Error(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({"error": {"message": "rate limited 5"}}),
                ),
            ]))),
            ..Default::default()
        };
        let app = Router::new()
            .route(
                "/v1beta/models/nanobananapro-qyj:generateContent",
                post(mock_aiapidev_create),
            )
            .route(
                "/v1beta/tasks/{request_id}",
                get(mock_aiapidev_poll_from_sequence),
            )
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let resolved = ResolvedUpstream {
            base_url: format!("http://{address}"),
            api_key: "special-key".to_string(),
        };

        let response = handle_aiapidev_response(
            &resolved,
            "/v1beta/models/nanobananapro-qyj:generateContent",
            None,
            json!({"contents": []}),
            OutputMode::Url,
            &reqwest::Client::new(),
            &reqwest::Client::new(),
            None,
            &crate::test_config(),
            None,
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["error"]["message"], "rate limited 5");
        assert_eq!(state.poll_headers.lock().await.len(), 5);
    }

    #[tokio::test]
    async fn aiapidev_gemini_poll_blockable_502_is_cached_without_retry() {
        let mock_state = AiapidevMockState {
            poll_responses: Arc::new(Mutex::new(VecDeque::from(vec![MockPollResponse::Error(
                StatusCode::BAD_GATEWAY,
                json!({"error": {"message": "content blocked: image_unsafe"}}),
            )]))),
            ..Default::default()
        };
        let state = spawn_aiapidev_proxy_app_state(mock_state.clone()).await;
        let body = json!({
            "contents": [{
                "role": "user",
                "parts": [{"text": "blocked image"}]
            }]
        })
        .to_string();

        let first = model_action(
            State(state.clone()),
            Path("gemini-3-pro-image-preview:generateContent".to_string()),
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/gemini-3-pro-image-preview:generateContent?output=url")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await;

        assert_eq!(first.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        let first_body = to_bytes(first.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&first_body).contains(MSG_UPSTREAM_BLOCKED_INPUT));
        assert_eq!(mock_state.create_paths.lock().await.len(), 1);
        assert_eq!(mock_state.poll_headers.lock().await.len(), 1);

        let second = model_action(
            State(state),
            Path("gemini-3-pro-image-preview:generateContent".to_string()),
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/gemini-3-pro-image-preview:generateContent?output=url")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;

        assert_eq!(second.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        let second_body = to_bytes(second.into_body(), usize::MAX).await.unwrap();
        assert_eq!(second_body, first_body);
        assert_eq!(mock_state.create_paths.lock().await.len(), 1);
        assert_eq!(mock_state.poll_headers.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn aiapidev_openai_image_poll_blockable_502_is_cached_without_retry() {
        let mock_state = AiapidevMockState {
            poll_responses: Arc::new(Mutex::new(VecDeque::from(vec![MockPollResponse::Error(
                StatusCode::BAD_GATEWAY,
                json!({"error": {"message": "content blocked: image_unsafe"}}),
            )]))),
            ..Default::default()
        };
        let state = spawn_aiapidev_proxy_app_state(mock_state.clone()).await;
        let body = json!({
            "model": "gpt-image-2",
            "prompt": "blocked image",
            "image": ["https://img.example.com/demo.png"],
            "response_format": "url"
        })
        .to_string();

        let first = image_generations_action(
            State(state.clone()),
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await;

        assert_eq!(first.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        let first_body = to_bytes(first.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&first_body).contains(MSG_UPSTREAM_BLOCKED_INPUT));
        assert_eq!(mock_state.create_paths.lock().await.len(), 1);
        assert_eq!(mock_state.poll_headers.lock().await.len(), 1);

        let second = image_generations_action(
            State(state),
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;

        assert_eq!(second.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        let second_body = to_bytes(second.into_body(), usize::MAX).await.unwrap();
        assert_eq!(second_body, first_body);
        assert_eq!(mock_state.create_paths.lock().await.len(), 1);
        assert_eq!(mock_state.poll_headers.lock().await.len(), 1);
    }

    async fn mock_aiapidev_create(
        AxumState(state): AxumState<AiapidevMockState>,
        headers: HeaderMap,
        request: Request,
    ) -> Json<Value> {
        let path = request.uri().path().to_string();
        let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();

        state.create_paths.lock().await.push(path);
        state.create_headers.lock().await.push(headers);
        state.create_bodies.lock().await.push(parsed);

        Json(json!({
            "requestId": "req_demo",
            "status": "created"
        }))
    }

    async fn mock_aiapidev_create_invalid_json() -> Response {
        (
            StatusCode::OK,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            "not-json",
        )
            .into_response()
    }

    async fn mock_aiapidev_poll(
        AxumState(state): AxumState<AiapidevMockState>,
        AxumPath(_request_id): AxumPath<String>,
        headers: HeaderMap,
    ) -> Json<Value> {
        state.poll_headers.lock().await.push(headers);
        Json(json!({
            "requestId": "req_demo",
            "status": "succeeded",
            "result": {
                "items": [{
                    "url": "https://pub.example.com/result.png",
                    "type": "image"
                }]
            }
        }))
    }

    async fn mock_aiapidev_poll_invalid_json(
        AxumState(state): AxumState<AiapidevMockState>,
        AxumPath(_request_id): AxumPath<String>,
        headers: HeaderMap,
    ) -> Response {
        state.poll_headers.lock().await.push(headers);
        (
            StatusCode::OK,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            "not-json",
        )
            .into_response()
    }

    async fn mock_aiapidev_poll_rate_limited(
        AxumState(state): AxumState<AiapidevMockState>,
        AxumPath(_request_id): AxumPath<String>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        state.poll_headers.lock().await.push(headers);
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": {
                    "message": "rate limited"
                }
            })),
        )
    }

    async fn mock_aiapidev_poll_from_sequence(
        AxumState(state): AxumState<AiapidevMockState>,
        AxumPath(_request_id): AxumPath<String>,
        headers: HeaderMap,
    ) -> Response {
        state.poll_headers.lock().await.push(headers);
        let next = state
            .poll_responses
            .lock()
            .await
            .pop_front()
            .unwrap_or_default();
        match next {
            MockPollResponse::Success(body) => Json(body).into_response(),
            MockPollResponse::Error(status, body) => (status, Json(body)).into_response(),
        }
    }

    async fn mock_aiapidev_proxy(state: AiapidevMockState, request: Request) -> Response {
        let path = extract_proxy_path(request.uri());
        let headers = request.headers().clone();

        if path == "/v1beta/models/nanobananapro-qyj:generateContent"
            || path == "/v1/images/generations"
        {
            let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            state.create_paths.lock().await.push(path);
            state.create_headers.lock().await.push(headers);
            state.create_bodies.lock().await.push(parsed);
            return Json(json!({
                "taskOrderId": "task_demo",
                "requestId": "req_demo",
                "status": "created",
                "createTime": "2026-04-23 15:52:08"
            }))
            .into_response();
        }

        if path == "/v1beta/tasks/req_demo" {
            state.poll_headers.lock().await.push(headers);
            return Json(json!({
                "taskOrderId": "task_demo",
                "requestId": "req_demo",
                "status": "succeeded",
                "result": {
                    "items": [{
                        "url": "https://pub.example.com/result.png",
                        "type": "image"
                    }]
                },
                "finishedTime": "2026-04-23 15:52:58",
                "createTime": "2026-04-23 15:52:08"
            }))
            .into_response();
        }

        if path == "/v1/tasks/req_demo" {
            state.poll_headers.lock().await.push(headers);
            return Json(json!({
                "taskOrderId": "task_demo",
                "requestId": "req_demo",
                "status": "succeeded",
                "result": {
                    "items": [{
                        "url": "https://pub.example.com/result.png",
                        "type": "image"
                    }]
                },
                "finishedTime": "2026-04-23 15:52:58",
                "createTime": "2026-04-23 15:52:08"
            }))
            .into_response();
        }

        StatusCode::NOT_FOUND.into_response()
    }

    async fn spawn_aiapidev_proxy_app_state(mock_state: AiapidevMockState) -> AppState {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = mock_state.clone();
                async move {
                    Ok::<_, Infallible>(mock_aiapidev_proxy_from_sequence(state, request).await)
                }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let mut config = crate::test_config();
        config.upstream_base_url = "http://www.aiapipro.vip".to_string();
        config.upstream_api_key = "special-key".to_string();
        config.public_base_url = "https://proxy.example.com/base/".to_string();
        config.proxy_special_upstream_urls = true;
        let uploader_config = config.clone();
        AppState {
            upstream_client: reqwest::Client::builder()
                .proxy(
                    reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap(),
                )
                .build()
                .unwrap(),
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), uploader_config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: UpstreamBlockCache::new(Duration::from_secs(60), 8).map(Arc::new),
            config: Arc::new(config),
        }
    }

    async fn mock_aiapidev_proxy_from_sequence(
        state: AiapidevMockState,
        request: Request,
    ) -> Response {
        let path = extract_proxy_path(request.uri());
        let headers = request.headers().clone();

        if path == "/v1beta/models/nanobananapro-qyj:generateContent"
            || path == "/v1/images/generations"
        {
            let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            state.create_paths.lock().await.push(path);
            state.create_headers.lock().await.push(headers);
            state.create_bodies.lock().await.push(parsed);
            return Json(json!({
                "requestId": "req_demo",
                "status": "created"
            }))
            .into_response();
        }

        if path == "/v1beta/tasks/req_demo" || path == "/v1/tasks/req_demo" {
            state.poll_headers.lock().await.push(headers);
            let next = state
                .poll_responses
                .lock()
                .await
                .pop_front()
                .unwrap_or_default();
            return match next {
                MockPollResponse::Success(body) => Json(body).into_response(),
                MockPollResponse::Error(status, body) => (status, Json(body)).into_response(),
            };
        }

        StatusCode::NOT_FOUND.into_response()
    }

    async fn mock_happyapi_proxy(state: MultipartMockState, request: Request) -> Response {
        let path = extract_proxy_path(request.uri());
        let headers = request.headers().clone();
        let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();

        state.create_paths.lock().await.push(path);
        state.create_headers.lock().await.push(headers);
        state.create_bodies.lock().await.push(body.to_vec());

        Json(json!({
            "created": 1_776_959_578_i64,
            "data": [{
                "url": "https://pub.example.com/result.png"
            }]
        }))
        .into_response()
    }

    async fn mock_grsai_proxy(state: GrsaiMockState, request: Request) -> Response {
        let path = extract_proxy_path(request.uri());
        let headers = request.headers().clone();

        if path == "/v1/draw/nano-banana" {
            let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let model = parsed
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let prompt = parsed
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            state.create_paths.lock().await.push(path);
            state.create_headers.lock().await.push(headers);
            state.create_bodies.lock().await.push(parsed);
            if prompt == "auth-fail" {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "code": 40101,
                        "msg": "unauthorized"
                    })),
                )
                    .into_response();
            }
            if prompt == "failed-status" {
                return Json(json!({
                    "code": 0,
                    "msg": "success",
                    "data": {
                        "status": "failed",
                        "failure_reason": "unsafe_prompt",
                        "error_detail": "blocked by provider"
                    }
                }))
                .into_response();
            }
            if prompt == "rate-limit" {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({
                        "code": 42901,
                        "msg": "rate limited"
                    })),
                )
                    .into_response();
            }
            if prompt == "empty-results" {
                return Json(json!({
                    "code": 0,
                    "msg": "success",
                    "data": {
                        "status": "succeeded",
                        "results": []
                    }
                }))
                .into_response();
            }
            let result_url = if model == "nano-banana-fast" {
                "http://pub.example.com/grsai-result.png"
            } else {
                "https://pub.example.com/grsai-result.png"
            };
            return Json(json!({
                "code": 0,
                "msg": "success",
                "data": {
                    "status": "succeeded",
                    "results": [{
                        "url": result_url
                    }]
                }
            }))
            .into_response();
        }

        if path == "/grsai-result.png" {
            return (
                StatusCode::OK,
                [(CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                vec![137, 80, 78, 71, 13, 10, 26, 10],
            )
                .into_response();
        }

        StatusCode::NOT_FOUND.into_response()
    }

    async fn spawn_grsai_proxy_app_state_with_response(
        status: StatusCode,
        response_body: Value,
    ) -> (AppState, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let upstream_calls = calls.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request: Request| {
                let response_body = response_body.clone();
                let calls = upstream_calls.clone();
                async move {
                    let path = extract_proxy_path(request.uri());
                    if path == "/v1/draw/nano-banana" {
                        calls.fetch_add(1, Ordering::Relaxed);
                        return Ok::<_, Infallible>((status, Json(response_body)).into_response());
                    }
                    Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response())
                }
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let mut config = crate::test_config();
        config.upstream_base_url = "http://api.grsai.com".to_string();
        let state = AppState {
            upstream_client: reqwest::Client::builder()
                .proxy(
                    reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap(),
                )
                .build()
                .unwrap(),
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config.clone())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: UpstreamBlockCache::new(
                config.upstream_block_cache_ttl,
                config.upstream_block_cache_max_entries,
            )
            .map(Arc::new),
            config: Arc::new(config),
        };
        (state, calls)
    }

    async fn spawn_grsai_proxy_app_state_with_text_response(
        response_body: &'static str,
    ) -> AppState {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let service = service_fn(move |request: Request| async move {
                let path = extract_proxy_path(request.uri());
                if path == "/v1/draw/nano-banana" {
                    return Ok::<_, Infallible>(
                        ([(CONTENT_TYPE, "text/event-stream")], response_body).into_response(),
                    );
                }
                Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response())
            });
            axum::serve(listener, Shared::new(service)).await.unwrap();
        });

        let config = crate::test_config();
        AppState {
            upstream_client: reqwest::Client::builder()
                .proxy(
                    reqwest::Proxy::http(format!("http://127.0.0.1:{}", address.port())).unwrap(),
                )
                .build()
                .unwrap(),
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), config.clone())),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
            config: Arc::new(config),
        }
    }

    fn extract_proxy_path(uri: &Uri) -> String {
        let raw = uri.to_string();
        if let Ok(parsed) = Url::parse(&raw) {
            return parsed.path().to_string();
        }
        uri.path().to_string()
    }

    fn test_app_state(config: Config, admin: Option<Arc<AdminState>>) -> AppState {
        let uploader_config = config.clone();
        AppState {
            upstream_client: build_upstream_client(&config),
            image_client: reqwest::Client::new(),
            uploader: Arc::new(Uploader::new(reqwest::Client::new(), uploader_config)),
            admin,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(8 * 1024 * 1024)),
            upstream_block_cache: None,
            config: Arc::new(config),
        }
    }

    async fn spawn_generate_content_server(body: Value) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let app = Router::new().route(
                "/v1beta/models/demo:generateContent",
                post(move || {
                    let body = body.clone();
                    async move { Json(body) }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });

        address
    }

    async fn spawn_image_server(request_count: Arc<AtomicUsize>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let app = Router::new().route(
                "/image.png",
                get(move || {
                    let request_count = Arc::clone(&request_count);
                    async move {
                        request_count.fetch_add(1, Ordering::Relaxed);
                        (
                            StatusCode::OK,
                            [(CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                            vec![137, 80, 78, 71, 13, 10, 26, 10],
                        )
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });

        address
    }

    #[test]
    fn extract_openai_image_items_prefers_b64_json_over_url() {
        let mut body = json!({
            "data": [{
                "b64_json": "iVBORw0KGgo=",
                "url": "https://img.example.com/direct.png"
            }]
        });

        let original = body["data"][0]["b64_json"].as_str().unwrap().as_ptr();
        let items = extract_openai_image_items(&mut body).unwrap();
        let OpenAiImageItem::B64Json(data) = &items[0] else {
            panic!("expected base64")
        };
        assert_eq!(original, data.as_ptr());

        assert_eq!(
            items,
            vec![OpenAiImageItem::B64Json("iVBORw0KGgo=".to_string())]
        );
    }

    #[test]
    fn extract_openai_image_items_accepts_url_entries() {
        let mut body = json!({
            "data": [{
                "url": "https://img.example.com/direct.png"
            }]
        });

        let items = extract_openai_image_items(&mut body).unwrap();

        assert_eq!(
            items,
            vec![OpenAiImageItem::Url(
                "https://img.example.com/direct.png".to_string()
            )]
        );
    }

    #[test]
    fn extract_openai_image_items_accepts_data_url_entries() {
        let mut body = json!({
            "data": [{
                "url": "  data:image/png;base64,  AQID  "
            }]
        });

        let items = extract_openai_image_items(&mut body).unwrap();

        assert_eq!(
            items,
            vec![OpenAiImageItem::DataUrl {
                mime_type: "image/png".to_string(),
                data_base64: "AQID".to_string(),
            }]
        );
    }

    #[test]
    fn extract_openai_image_items_rejects_entries_without_b64_json_or_url() {
        let mut body = json!({
            "data": [{}]
        });

        let err = extract_openai_image_items(&mut body).unwrap_err();
        let structured = err.downcast_ref::<StructuredProxyError>().unwrap();

        assert_eq!(structured.kind, "missing_image_payload");
        assert_eq!(
            structured.detail,
            "上游响应缺少 data[].b64_json 或 data[].url"
        );
    }

    #[test]
    fn classify_reqwest_connect_error_detail_detects_common_root_causes() {
        let cases = [
            (
                "error trying to connect: dns error: failed to lookup address information",
                "upstream_dns_failed",
                MSG_UPSTREAM_DNS_FAILED,
            ),
            (
                "error trying to connect: tcp connect error: Connection refused (os error 111)",
                "upstream_connection_refused",
                MSG_UPSTREAM_CONNECTION_REFUSED,
            ),
            (
                "error trying to connect: tcp connect error: Operation timed out (os error 60)",
                "upstream_connect_timeout",
                MSG_UPSTREAM_CONNECT_TIMEOUT,
            ),
            (
                "error trying to connect: invalid peer certificate: UnknownIssuer",
                "upstream_tls_failed",
                MSG_UPSTREAM_TLS_FAILED,
            ),
        ];

        for (detail, expected_kind, expected_message) in cases {
            let class = classify_reqwest_connect_error_detail(detail).unwrap();
            assert_eq!(class.kind, expected_kind, "detail={detail}");
            assert_eq!(class.message, expected_message, "detail={detail}");
        }
    }
}
