use super::super::seedream_delivery;
use super::*;
use crate::openai_image::UploadedImage;

const ASSET_HOST: &str = "api.7887.mom";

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
        let processing_started = Instant::now();
        let image = seedream_delivery::download(&state.config, source, ASSET_HOST).await?;
        entry.upstream_stage = "doudou_resize_result".into();
        let png = seedream_delivery::resize(image, dimensions).await?;
        entry.response_process_ms = processing_started.elapsed().as_millis() as i64;

        entry.upstream_stage = format!("doudou_upload_{}", state.config.bucket_provider());
        let upload_started = Instant::now();
        let uploaded = seedream_delivery::upload(&state.uploader, &state.config, png).await;
        entry.upload_ms = upload_started.elapsed().as_millis() as i64;
        uploaded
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

#[cfg(test)]
mod tests;
