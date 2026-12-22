use super::super::seedream_delivery;
use super::*;
use crate::openai_image::UploadedImage;

pub(super) async fn materialize(
    state: &AppState,
    urls: &[String],
    target: Delivery,
    entry: &mut AdminLogEntry,
    deadline: tokio::time::Instant,
) -> std::result::Result<Vec<UploadedImage>, Box<Response>> {
    let channel = target.channel;
    entry.upstream_stage = format!("{}_fetch_result", entry.upstream_mode);
    let result = tokio::time::timeout_at(deadline, async {
        let [source] = urls else {
            return Err(anyhow!("{channel} 单图任务必须返回一张图片"));
        };
        let processing_started = Instant::now();
        let image = seedream_delivery::download(&state.config, source, target.asset_host).await?;
        entry.upstream_stage = format!("{}_resize_result", entry.upstream_mode);
        let png = seedream_delivery::resize(image, target.dimensions).await?;
        entry.response_process_ms = processing_started.elapsed().as_millis() as i64;

        entry.upstream_stage = format!(
            "{}_upload_{}",
            entry.upstream_mode,
            state.config.bucket_provider()
        );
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
                &format!("{channel} 图片交付失败，请核对已生成的任务"),
            )))
        }
        Err(_) => Err(Box::new(error_response(
            entry,
            StatusCode::GATEWAY_TIMEOUT,
            "proxy",
            "image_delivery_timeout",
            &format!("{channel} 图片交付超时，请查询已有任务"),
        ))),
    }
}

#[cfg(test)]
mod tests;
