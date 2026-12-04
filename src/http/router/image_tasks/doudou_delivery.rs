use std::sync::LazyLock;

use super::*;
use crate::image_io::{DEFAULT_MAX_IMAGE_BYTES, fetch_image_as_inline_data, resize_to_png};
use crate::openai_image::UploadedImage;

const ASSET_HOST: &str = "api.7887.mom";
static ASSET_CLIENT: LazyLock<reqwest::Result<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
});

pub(super) async fn materialize(
    state: &AppState,
    urls: &[String],
    dimensions: (u32, u32),
    entry: &mut AdminLogEntry,
    deadline: tokio::time::Instant,
) -> std::result::Result<Vec<UploadedImage>, Box<Response>> {
    entry.upstream_stage = "doudou_fetch_result".into();
    let result = tokio::time::timeout_at(deadline, async {
        let [source] = urls else {
            return Err(anyhow!("DouDou 单图任务必须返回一张图片"));
        };
        let source = parse_asset_url(source)?;
        let client = ASSET_CLIENT.as_ref().map_err(|error| anyhow!("{error}"))?;
        fetch_and_upload(
            client,
            &state.uploader,
            &state.config,
            source,
            dimensions,
            entry,
        )
        .await
    })
    .await;
    match result {
        Ok(Ok(image)) => Ok(vec![image]),
        Ok(Err(error)) => {
            entry.error_detail = error.to_string();
            Err(Box::new(error_response(
                entry,
                StatusCode::BAD_GATEWAY,
                "proxy",
                "image_delivery_failed",
                "DouDou 图片交付失败，请核对已生成的任务",
            )))
        }
        Err(_) => Err(Box::new(error_response(
            entry,
            StatusCode::GATEWAY_TIMEOUT,
            "proxy",
            "image_delivery_timeout",
            "DouDou 图片交付超时，请查询已有任务",
        ))),
    }
}

fn parse_asset_url(source: &str) -> Result<Url> {
    let url = Url::parse(source)?;
    if url.scheme() != "https"
        || url.host_str() != Some(ASSET_HOST)
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(anyhow!("DouDou 成品地址须使用指定的 HTTPS 下载域名"));
    }
    Ok(url)
}

async fn fetch_and_upload(
    client: &reqwest::Client,
    uploader: &Uploader,
    config: &Config,
    source: Url,
    (width, height): (u32, u32),
    entry: &mut AdminLogEntry,
) -> Result<UploadedImage> {
    let processing_started = Instant::now();
    let image = tokio::time::timeout(
        config.image_fetch_timeout,
        fetch_image_as_inline_data(client, source.as_str(), DEFAULT_MAX_IMAGE_BYTES),
    )
    .await
    .map_err(|_| anyhow!("DouDou 原图下载超时"))?
    .map_err(without_request_url)?;
    entry.upstream_stage = "doudou_resize_result".into();
    let png =
        tokio::task::spawn_blocking(move || resize_to_png(image.bytes, width, height)).await??;
    entry.response_process_ms = processing_started.elapsed().as_millis() as i64;

    entry.upstream_stage = "doudou_upload_r2".into();
    let upload_started = Instant::now();
    let uploaded = uploader.upload_r2_bytes(png, "image/png").await;
    entry.upload_ms = upload_started.elapsed().as_millis() as i64;
    let uploaded = uploaded.map_err(r2_diagnostic)?;
    Ok(UploadedImage {
        url: build_openai_image_output_url(config, &uploaded.provider, &uploaded.url),
    })
}

fn without_request_url(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<reqwest::Error>() {
        Ok(error) => error.without_url().into(),
        Err(error) => error,
    }
}

fn r2_diagnostic(error: anyhow::Error) -> anyhow::Error {
    if error.is::<reqwest::Error>() {
        return without_request_url(error);
    }
    if let Some(error) = error.downcast_ref::<crate::upload::R2PutStatusError>() {
        anyhow!("R2 拒绝写入图片，HTTP {}", error.status)
    } else {
        anyhow!("R2 图片上传失败")
    }
}

#[cfg(test)]
mod tests;
