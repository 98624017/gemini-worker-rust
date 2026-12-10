use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use bytes::Bytes;
use url::Url;

use super::build_openai_image_output_url;
use crate::config::Config;
use crate::image_io::{DEFAULT_MAX_IMAGE_BYTES, fetch_image_as_inline_data, resize_to_png};
use crate::openai_image::UploadedImage;
use crate::upload::{BucketPutStatusError, Uploader};

static ASSET_CLIENT: LazyLock<reqwest::Result<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
});

pub(super) async fn download(config: &Config, source: &str, host: &str) -> Result<Bytes> {
    let source = parse_asset_url(source, host)?;
    let client = ASSET_CLIENT.as_ref().map_err(|error| anyhow!("{error}"))?;
    download_with_client(client, config, source).await
}

pub(super) async fn resize(bytes: Bytes, (width, height): (u32, u32)) -> Result<Bytes> {
    tokio::task::spawn_blocking(move || resize_to_png(bytes, width, height)).await?
}

pub(super) async fn upload(
    uploader: &Uploader,
    config: &Config,
    png: Bytes,
) -> Result<UploadedImage> {
    let uploaded = uploader
        .upload_bucket_bytes(png, "image/png")
        .await
        .map_err(|error| bucket_diagnostic(error, config.bucket_provider()))?;
    Ok(UploadedImage {
        url: build_openai_image_output_url(config, &uploaded.provider, &uploaded.url),
    })
}

fn parse_asset_url(source: &str, host: &str) -> Result<Url> {
    let url = Url::parse(source)?;
    if url.scheme() != "https"
        || url.host_str() != Some(host)
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(anyhow!("原图地址须使用指定的 HTTPS 下载域名"));
    }
    Ok(url)
}

pub(super) async fn download_with_client(
    client: &reqwest::Client,
    config: &Config,
    source: Url,
) -> Result<Bytes> {
    let image = tokio::time::timeout(
        config.image_fetch_timeout,
        fetch_image_as_inline_data(client, source.as_str(), DEFAULT_MAX_IMAGE_BYTES),
    )
    .await
    .map_err(|_| anyhow!("原图下载超时"))?
    .map_err(without_request_url)?;
    Ok(image.bytes)
}

fn without_request_url(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<reqwest::Error>() {
        Ok(error) => error.without_url().into(),
        Err(error) => error,
    }
}

fn bucket_diagnostic(error: anyhow::Error, provider: &str) -> anyhow::Error {
    if error.is::<reqwest::Error>() {
        return without_request_url(error);
    }
    let provider = provider.to_ascii_uppercase();
    if let Some(error) = error.downcast_ref::<BucketPutStatusError>() {
        anyhow!("{provider} 拒绝写入图片，HTTP {}", error.status)
    } else {
        anyhow!("{provider} 图片上传失败")
    }
}

#[cfg(test)]
mod tests {
    use super::parse_asset_url;

    #[test]
    fn asset_url_requires_the_configured_https_origin() {
        const HOST: &str = "asset.example.test";
        assert!(parse_asset_url("https://asset.example.test:443/source.png", HOST).is_ok());
        for source in [
            "http://asset.example.test/source.png",
            "https://asset.example.test.other.test/source.png",
            "https://asset.example.test:8443/source.png",
            "https://user@asset.example.test/source.png",
        ] {
            assert!(parse_asset_url(source, HOST).is_err(), "accepted {source}");
        }
    }
}
