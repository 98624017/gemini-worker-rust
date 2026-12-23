use super::*;

mod delivery;
pub(super) use delivery::{InlineSource, parse_image_url, transfer_detail, verified_inline};

pub(super) enum Protocol {
    MaiTokenNb3(OutputMode),
    YouzanNb3(OutputMode),
    YouzanSeedream,
}

pub(super) async fn forward(
    state: &AppState,
    resolved: &ResolvedUpstream,
    body: Value,
    protocol: Protocol,
    mut admin_entry: AdminLogEntry,
    block_cache_key: Option<&UpstreamBlockCacheKey>,
) -> Result<(Response, AdminLogEntry), ForwardRequestFailure> {
    let (mode, stage) = match protocol {
        Protocol::MaiTokenNb3(_) => ("mai-token-nb3-images", "mai_token_nb3"),
        Protocol::YouzanNb3(_) => ("youzan-nb3", "youzan_nb3"),
        Protocol::YouzanSeedream => ("youzan-seedream", "youzan_seedream"),
    };
    admin_entry.upstream_mode = mode.into();
    if matches!(protocol, Protocol::YouzanNb3(OutputMode::Base64))
        && let Err(error) = delivery::validate_youzan_r2(&state.config)
    {
        admin_entry.upstream_stage = format!("{stage}_validate_delivery");
        return Ok(gemini_proxy_error_response(
            admin_entry,
            StatusCode::SERVICE_UNAVAILABLE,
            "有米图片转存需要配置 R2",
            "validate_delivery",
            "r2_not_configured",
            error.to_string(),
        ));
    }
    admin_entry.upstream_stage = format!("{stage}_submit");
    let transparent = body["background"] == "transparent";
    let url = build_upstream_url(&resolved.base_url, "/v1/images/generations", None)
        .map_err(|error| ForwardRequestFailure::new(error, admin_entry.clone()))?;
    let encoded = serde_json::to_vec(&body)
        .map_err(|error| ForwardRequestFailure::new(error, admin_entry.clone()))?;
    if state.admin.is_some() {
        record_request(&mut admin_entry, body, resolved, &state.config);
    } else {
        drop(body);
    }

    let started = Instant::now();
    // 流式正文不可重放，连接中断或渠道重定向时不会再次 POST 计费任务。
    let length = encoded.len();
    let stream = ReaderStream::new(std::io::Cursor::new(encoded));
    let upstream = state
        .upstream_client
        .post(url)
        .bearer_auth(&resolved.api_key)
        .header(CONTENT_TYPE, "application/json")
        .header("content-length", length)
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await
        .map_err(|error| ForwardRequestFailure::new(error.without_url(), admin_entry.clone()))?;
    admin_entry.upstream_build_ms = started.elapsed().as_millis() as i64;
    let started = Instant::now();
    let status = upstream.status();
    let bytes = upstream.bytes().await.map_err(|error| {
        ForwardRequestFailure::new(upstream_body_read_error(error), admin_entry.clone())
    })?;
    let response = if !status.is_success() {
        upstream_failure(state, resolved, block_cache_key, status, &bytes).await
    } else {
        let mut body: Value = serde_json::from_slice(&bytes).map_err(|error| {
            ForwardRequestFailure::new(
                StructuredProxyError::new(
                    MSG_PARSE_UPSTREAM_JSON_FAILED,
                    "parse_upstream_response",
                    "invalid_json",
                    error.to_string(),
                ),
                admin_entry.clone(),
            )
        })?;
        drop(bytes);
        admin_entry.upstream_stage = format!("{stage}_deliver");
        let response = delivery::build_response(
            state,
            &mut body,
            protocol,
            transparent,
            &mut admin_entry.upload_ms,
        )
        .await
        .map_err(|error| ForwardRequestFailure::new(error, admin_entry.clone()))?;
        admin_entry.upstream_stage = format!("{stage}_complete");
        response
    };
    admin_entry.response_process_ms =
        (started.elapsed().as_millis() as i64).saturating_sub(admin_entry.upload_ms);
    admin_entry.status_code = response.status().as_u16();
    Ok((response, admin_entry))
}

fn record_request(
    entry: &mut AdminLogEntry,
    mut body: Value,
    resolved: &ResolvedUpstream,
    config: &Config,
) {
    let field = if body.get("referenceUrls").is_some() {
        "referenceUrls"
    } else {
        "images"
    };
    if let Some(images) = body.get_mut(field).and_then(Value::as_array_mut) {
        for image in images {
            if let Some(raw) = image.as_str() {
                if raw.starts_with("data:") {
                    *image = Value::String(format!("[base64 omitted len={}]", raw.len()));
                } else {
                    entry
                        .request_upstream_images
                        .push(redact_key(raw, resolved, config));
                }
            }
        }
    }
    let logged = admin::sanitize_json_value_for_log(&body);
    entry.request_upstream = redact_key(&logged.pretty, resolved, config);
}

fn redact_key(text: &str, resolved: &ResolvedUpstream, config: &Config) -> String {
    [&resolved.api_key, &config.upstream_api_key]
        .into_iter()
        .filter(|key| !key.is_empty())
        .fold(text.to_string(), |text, key| {
            text.replace(key, "[redacted]")
        })
}

pub(super) async fn upstream_failure(
    state: &AppState,
    resolved: &ResolvedUpstream,
    cache_key: Option<&UpstreamBlockCacheKey>,
    status: StatusCode,
    bytes: &[u8],
) -> Response {
    let (kind, fallback) = match status.as_u16() {
        429 => ("upstream_rate_limited", "上游图片服务限流"),
        408 | 504 | 524 => ("upstream_timeout", MSG_UPSTREAM_TIMEOUT),
        401 | 403 => ("upstream_auth_failed", "上游图片服务鉴权失败"),
        _ => ("upstream_error", "上游图片服务拒绝请求"),
    };
    let parsed = serde_json::from_slice::<Value>(bytes).ok();
    let message = parsed
        .as_ref()
        .and_then(|body| {
            body.pointer("/error/message")
                .or_else(|| body.get("message"))
                .and_then(Value::as_str)
        })
        .filter(|message| {
            !message.trim().is_empty()
                && message.len() <= 512
                && !message.to_ascii_lowercase().contains("data:")
                && !message
                    .split(|ch: char| !(ch.is_ascii_alphanumeric() || "+/=".contains(ch)))
                    .any(|word| word.len() >= 64)
        })
        .unwrap_or(fallback);
    let mut message = redact_key(message, resolved, &state.config);
    // 渠道可回显私密正文，仅将安全的错误信息交给已有的违规过滤和负缓存。
    if let Some(reason) = classify_blockable_upstream_error(status, bytes)
        && classify_blockable_upstream_error(status, message.as_bytes()).is_none()
    {
        message = if reason == COPYRIGHT_VIOLATION_REASON {
            "版权违规"
        } else {
            "content blocked"
        }
        .into();
    }
    upstream_block_cache_json_error_response(
        status,
        proxy_error_json(
            status.as_u16(),
            &message,
            "upstream",
            "upstream_response",
            kind,
        ),
        state.upstream_block_cache.as_ref(),
        cache_key,
    )
    .await
}
