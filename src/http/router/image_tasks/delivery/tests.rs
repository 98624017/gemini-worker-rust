use std::io::Cursor;

use axum::http::Uri;
use axum::routing::put;
use image::{DynamicImage, ImageFormat};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::*;

#[test]
fn mikoto_delivers_the_same_dimensions_it_requests() {
    for (size, ratio, dimensions) in [
        ("2K", Some("16:9"), (2560, 1440)),
        ("2k", None, (2048, 2048)),
        ("750X8000", None, (750, 8000)),
        ("8192x512", None, (8192, 512)),
        ("512x8192", None, (512, 8192)),
    ] {
        let mut body = json!({"model":"seedream-5.5","prompt":"p","size":size});
        if let Some(ratio) = ratio {
            body["aspect_ratio"] = json!(ratio);
        }
        let (payload, target) = Protocol::Mikoto.prepare(&body).unwrap();
        let target = target.unwrap();
        assert_eq!(target.asset_host, "oss.mikoto.vip");
        assert_eq!(target.dimensions, dimensions);
        assert_eq!(
            payload["size"],
            format!("{}x{}", dimensions.0, dimensions.1)
        );
    }
}

#[tokio::test]
async fn resized_seedream_png_is_uploaded_to_configured_bucket_in_legacy_host_mode() {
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
            "/{*key}",
            put(move |uri: Uri, headers: HeaderMap, body: Bytes| {
                let record_upload = record_upload.clone();
                async move {
                    record_upload.send((uri, headers, body)).unwrap();
                    StatusCode::OK
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut r2_config = crate::test_config();
    r2_config.r2_endpoint = format!("http://{addr}");
    r2_config.r2_bucket = "doudou-results".to_string();
    r2_config.r2_access_key_id = "test-key".to_string();
    r2_config.r2_secret_access_key = "test-secret".to_string();
    r2_config.r2_public_base_url = "https://images.example.test".to_string();
    let oss_config = Config::from_env_map(
        &[
            ("OBJECT_STORAGE_PROVIDER", "oss".to_string()),
            (
                "OSS_ENDPOINT",
                format!("http://oss-cn-hangzhou.example.test:{}", addr.port()),
            ),
            ("OSS_BUCKET", "doudou-results".to_string()),
            ("OSS_REGION", "cn-hangzhou".to_string()),
            ("OSS_ACCESS_KEY_ID", "test-key".to_string()),
            ("OSS_ACCESS_KEY_SECRET", "test-secret".to_string()),
            (
                "OSS_PUBLIC_BASE_URL",
                "https://images.example.test".to_string(),
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect(),
    )
    .unwrap();

    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve("asset.example.test", addr)
        .resolve("doudou-results.oss-cn-hangzhou.example.test", addr)
        .timeout(r2_config.upload_timeout)
        .build()
        .unwrap();
    let source = Url::parse(&format!(
        "http://asset.example.test:{}/source.png",
        addr.port()
    ))
    .unwrap();
    let downloaded = seedream_delivery::download_with_client(&client, &r2_config, source)
        .await
        .unwrap();
    let resized = seedream_delivery::resize(
        downloaded,
        crate::openai_image::seedream_2k_dimensions("3:2").unwrap(),
    )
    .await
    .unwrap();
    for (mut config, path_prefix, auth_prefix) in [
        (
            r2_config,
            "/doudou-results/",
            "AWS4-HMAC-SHA256 Credential=test-key/",
        ),
        (oss_config, "/", "OSS4-HMAC-SHA256 Credential=test-key/"),
    ] {
        assert_eq!(config.image_host_mode, "legacy");
        config.validate_bucket_upload().unwrap();
        config.legacy_uguu_upload_url = format!("http://{addr}/legacy");
        config.legacy_kefan_upload_url = config.legacy_uguu_upload_url.clone();
        let uploader = Uploader::new(client.clone(), config.clone());
        let result = seedream_delivery::upload(&uploader, &config, resized.clone())
            .await
            .unwrap();

        let (uri, headers, body) = uploads.try_recv().unwrap();
        assert_eq!(headers[CONTENT_TYPE], "image/png");
        let authorization = headers[AUTHORIZATION].to_str().unwrap();
        assert!(authorization.starts_with(auth_prefix));
        assert!(authorization.contains(", Signature="));
        let image = image::load_from_memory_with_format(&body, ImageFormat::Png).unwrap();
        assert_eq!((image.width(), image.height()), (2496, 1664));

        let key = uri.path().strip_prefix(path_prefix).unwrap();
        assert!(key.starts_with("images/") && key.ends_with(".png"));
        assert_eq!(result.url, format!("https://images.example.test/{key}"));
    }
    server.abort();
}
