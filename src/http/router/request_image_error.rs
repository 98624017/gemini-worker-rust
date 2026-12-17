use super::{
    AdminLogEntry, ForwardRequestFailure, Response, StatusCode, gemini_proxy_error_response,
    mai_token_nb3_images,
};
use crate::cache::BackgroundFetchWaitTimeoutError;
use crate::image_io::ImageFetchError;
use crate::request_materialize::RequestImageFetchError;

pub(super) fn response(
    entry: AdminLogEntry,
    error: anyhow::Error,
    upscale: bool,
) -> Result<(Response, AdminLogEntry), ForwardRequestFailure> {
    let Some(fetch) = error.downcast_ref::<RequestImageFetchError>() else {
        return Err(ForwardRequestFailure::new(error, entry));
    };
    let error = crate::cache::fetch_error_cause(&error);
    let background = error.downcast_ref::<BackgroundFetchWaitTimeoutError>();
    let cause = if background.is_some() {
        ImageFetchError::Timeout
    } else {
        ImageFetchError::from_error(error)
    };
    let (kind, advice) = match &cause {
        ImageFetchError::Status(status) => status_advice(*status),
        ImageFetchError::TooLarge { limit, .. } => (
            "image_too_large",
            format!("超过 {} MiB，请压缩图片后重新上传", limit / (1024 * 1024)),
        ),
        ImageFetchError::InvalidUrl => (
            "image_url_invalid",
            "链接无效或无法从公网访问，请提供可公开访问的图片直链或重新上传图片".to_string(),
        ),
        ImageFetchError::Timeout => ("image_download_timeout", "下载超时，请稍后重试".to_string()),
        ImageFetchError::Other => (
            "image_download_failed",
            "下载失败，请检查图片链接是否可访问，或稍后重试".to_string(),
        ),
    };
    let detail = match (background, &cause) {
        (Some(timeout), _) => timeout.to_string(),
        (_, ImageFetchError::Other) => {
            mai_token_nb3_images::transfer_detail(error, "image download failed")
        }
        _ => cause.to_string(),
    };
    let (message, detail) = match fetch.image_number {
        Some(number) => (
            format!("第 {number} 张参考图{advice}"),
            format!("reference image {number}: {detail}"),
        ),
        None => (
            format!("参考文件{}", advice.replace("图片", "文件")),
            format!("reference file: {detail}"),
        ),
    };
    // 高清放大已有客户端依赖的错误类型。
    let kind = if upscale {
        "image_download_failed"
    } else {
        kind
    };
    Ok(gemini_proxy_error_response(
        entry,
        StatusCode::BAD_GATEWAY,
        &message,
        "fetch_request_image",
        kind,
        detail,
    ))
}

fn status_advice(status: StatusCode) -> (&'static str, String) {
    let (kind, reason, action) = match status {
        StatusCode::NOT_FOUND | StatusCode::GONE => (
            "image_not_found",
            "不存在或链接已失效",
            "请重新上传图片后再试",
        ),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => (
            "image_access_denied",
            "访问被拒绝",
            "请检查链接的访问权限或重新上传图片",
        ),
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
            ("image_download_timeout", "下载超时", "请稍后重试")
        }
        StatusCode::TOO_MANY_REQUESTS => ("image_rate_limited", "下载次数受限", "请稍后重试"),
        s if s.is_server_error() || s == StatusCode::TOO_EARLY => {
            ("image_service_unavailable", "暂时无法下载", "请稍后重试")
        }
        _ => (
            "image_download_failed",
            "下载失败",
            "请检查图片链接或重新上传图片",
        ),
    };
    (
        kind,
        format!("{reason}（HTTP {}），{action}", status.as_u16()),
    )
}
