use std::io::Cursor;

use axum::http::Uri;
use axum::routing::put;
use image::{DynamicImage, ImageFormat};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::*;

#[tokio::test]
async fn resized_png_is_uploaded_to_r2_in_legacy_host_mode() {
    let mut png = Cursor::new(Vec::new());
    DynamicImage::new_rgb8(4, 4)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    let png = Bytes::from(png.into_inner());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (record_upload, mut uploads) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/source.png",
            get(move || async move { ([(CONTENT_TYPE, "image/png")], png) }),
        )
        .route(
            "/doudou-results/{*key}",
            put(move |uri: Uri, headers: HeaderMap, body: Bytes| {
                let record_upload = record_upload.clone();
                async move {
                    record_upload.send((uri, headers, body)).unwrap();
                    StatusCode::OK
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut config = crate::test_config();
    assert_eq!(config.image_host_mode, "legacy");
    config.r2_endpoint = format!("http://{addr}");
    config.r2_bucket = "doudou-results".to_string();
    config.r2_access_key_id = "test-key".to_string();
    config.r2_secret_access_key = "test-secret".to_string();
    config.r2_public_base_url = "https://images.example.test".to_string();
    config.legacy_uguu_upload_url = format!("http://{addr}/legacy");
    config.legacy_kefan_upload_url = config.legacy_uguu_upload_url.clone();

    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve("asset.example.test", addr)
        .timeout(config.upload_timeout)
        .build()
        .unwrap();
    let source = Url::parse(&format!(
        "http://asset.example.test:{}/source.png",
        addr.port()
    ))
    .unwrap();
    let uploader = Uploader::new(client.clone(), config.clone());
    let result = fetch_and_upload(
        &client,
        &uploader,
        &config,
        source,
        crate::openai_image::seedream_2k_dimensions("3:2").unwrap(),
        &mut AdminLogEntry::default(),
    )
    .await;
    server.abort();
    let result = result.unwrap();

    let (uri, headers, body) = uploads.try_recv().unwrap();
    assert_eq!(headers[CONTENT_TYPE], "image/png");
    let authorization = headers[AUTHORIZATION].to_str().unwrap();
    assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=test-key/"));
    assert!(authorization.contains(", Signature="));
    let image = image::load_from_memory_with_format(&body, ImageFormat::Png).unwrap();
    assert_eq!((image.width(), image.height()), (2496, 1664));

    let key = uri.path().strip_prefix("/doudou-results/").unwrap();
    assert!(key.ends_with(".png"));
    assert_eq!(result.url, format!("https://images.example.test/{key}"));
}

#[test]
fn asset_url_requires_the_doudou_https_host() {
    assert!(parse_asset_url("https://api.7887.mom/source.png").is_ok());
    for source in [
        "http://api.7887.mom/source.png",
        "https://api.7887.mom.example.test/source.png",
        "https://api.7887.mom:8443/source.png",
        "https://user@api.7887.mom/source.png",
    ] {
        assert!(parse_asset_url(source).is_err(), "accepted {source}");
    }
}
