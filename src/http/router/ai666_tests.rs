use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc};
use tower::ServiceExt;

use super::{AppState, image_generations_action};
use crate::upload::Uploader;

#[tokio::test]
async fn ai666_seedream_preserves_the_sync_image_contract() {
    let mut png = Cursor::new(Vec::new());
    DynamicImage::new_rgb8(4, 4)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    let png = Bytes::from(png.into_inner());
    let encoded_png = STANDARD.encode(&png);
    let generated_url = "https://images.example/generated.png?token=a&part=b";

    let captured = Arc::new(Mutex::new(Vec::new()));
    let (record_edit, mut edits) = mpsc::unbounded_channel();
    let (record_upload, mut uploads) = mpsc::unbounded_channel();
    let upstream = Router::new()
        .route(
            "/v1/images/generations",
            post({
                let captured = captured.clone();
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    let data = if body["resolution"] == "2K" {
                        json!({"b64_json": encoded_png})
                    } else {
                        json!({"url": generated_url})
                    };
                    captured.lock().await.push((headers, body));
                    Json(json!({
                        "created": 1790729428_i64,
                        "data": [data],
                        "usage": {"total_tokens": 20}
                    }))
                }
            }),
        )
        .route(
            "/v1/images/edits",
            post(move |headers: HeaderMap, body: Bytes| async move {
                record_edit.send((headers, body)).unwrap();
                Json(json!({
                    "created": 1790729428_i64,
                    "data": [{"url": generated_url}]
                }))
            }),
        )
        .route(
            "/reference.png",
            get(move || async move { ([(CONTENT_TYPE, "image/png")], png) }),
        )
        .route(
            "/ai666-results/{*key}",
            put(
                move |uri: Uri, headers: HeaderMap, body: Bytes| async move {
                    record_upload.send((uri, headers, body)).unwrap();
                    StatusCode::OK
                },
            ),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve("us.ai666.live", address)
        .resolve("images.example", address)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let app_for_config = |config: crate::config::Config| {
        let state = AppState {
            config: Arc::new(config.clone()),
            upstream_client: client.clone(),
            image_client: client.clone(),
            uploader: Arc::new(Uploader::new(client.clone(), config)),
            admin: None,
            request_inline_data_fetch_service: None,
            response_inline_data_fetch_service: None,
            blob_runtime: Arc::new(crate::test_blob_runtime(1024)),
            upstream_block_cache: None,
        };
        Router::new()
            .route("/v1/images/generations", post(image_generations_action))
            .with_state(state)
    };
    let mut config = crate::test_config();
    config.openai_image_upstream_url_proxy_prefix = "https://proxy.example/image?url=".to_string();
    config.openai_image_edits_upstream_domains = vec!["us.ai666.live".to_string()];
    config.openai_image_b64_json_upstream_domains = vec!["us.ai666.live".to_string()];
    config.legacy_uguu_upload_url = format!("http://{address}/legacy");
    config.legacy_kefan_upload_url = config.legacy_uguu_upload_url.clone();
    let app_without_r2 = app_for_config(config.clone());
    config.r2_endpoint = format!("http://{address}");
    config.r2_bucket = "ai666-results".to_string();
    config.r2_access_key_id = "ai666-r2-key".to_string();
    config.r2_secret_access_key = "ai666-r2-secret".to_string();
    config.r2_public_base_url = format!("http://{address}/ai666-results");
    let app = app_for_config(config);

    let post_image = |app: &Router, body: Value| {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .header(
                    AUTHORIZATION,
                    format!(
                        "Bearer http://us.ai666.live:{}/v1/|ai666-test-key",
                        address.port()
                    ),
                )
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let prompt = "poster with a geometric pattern";
    let text = json!({"model": "seedream-5.5", "prompt": prompt, "size": "1K"});
    let images: Vec<_> = (0..11)
        .map(|index| format!("https://images.example/ref-{index}.png"))
        .collect();
    let mut reference = json!({
        "model": "seedream-5.5", "prompt": prompt, "size": "2k", "aspect_ratio": "3:2",
        "reference_images": images[..3], "images": images[3..7], "image": images[7..10],
        "response_format": "url"
    });
    let reference_url = format!("http://images.example:{}/reference.png", address.port());
    let reference_1k = json!({
        "model": "seedream-5.5", "prompt": prompt, "size": "1K", "aspect_ratio": "3:2",
        "image": [reference_url], "response_format": "url"
    });
    let seedream_pro = json!({
        "model": "seedream-5-pro", "prompt": prompt, "size": "1K",
        "image": [reference_url], "response_format": "url"
    });
    let gpt_image = json!({
        "model": "gpt-image-2", "prompt": prompt,
        "image": [reference_url], "response_format": "url"
    });

    let passthrough_url = "https://proxy.example/image?url=https%3A%2F%2Fimages.example%2Fgenerated.png%3Ftoken%3Da%26part%3Db";
    for (app, request, expected_url) in [
        (&app_without_r2, text, Some(passthrough_url)),
        (&app, reference.clone(), None),
        (&app_without_r2, reference_1k, Some(passthrough_url)),
        (&app_without_r2, seedream_pro, Some(passthrough_url)),
        (&app_without_r2, gpt_image, Some(passthrough_url)),
    ] {
        let response = post_image(app, request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let url = match expected_url {
            Some(url) => url.to_string(),
            None => {
                let (uri, headers, png) = uploads.try_recv().unwrap();
                assert_eq!(headers[CONTENT_TYPE], "image/png");
                let authorization = headers[AUTHORIZATION].to_str().unwrap();
                assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=ai666-r2-key/"));
                assert!(authorization.contains(", Signature="));
                let image = image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap();
                assert_eq!((image.width(), image.height()), (2496, 1664));
                assert!(uri.path().ends_with(".png"));
                format!("http://{address}{}", uri.path())
            }
        };
        assert_eq!(body["created"], 1790729428_i64);
        assert_eq!(body["data"], json!([{"url": url}]));
        assert_eq!(body["usage"]["total_tokens"], 2048);
    }

    let response = post_image(&app_without_r2, reference.clone())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["kind"], "r2_not_configured");

    reference["image"] = json!(images[7..]);
    assert_eq!(
        post_image(&app, reference).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );

    assert!(uploads.try_recv().is_err());
    let captured = captured.lock().await;
    assert_eq!(captured.len(), 4);
    for (headers, body) in captured.iter() {
        assert_eq!(headers[AUTHORIZATION], "Bearer ai666-test-key");
        assert_eq!(headers[CONTENT_TYPE], "application/json");
        assert_eq!(body["prompt"], prompt);
        assert_eq!(body["response_format"], "url");
    }
    for (_, body) in &captured[..3] {
        assert_eq!(body["model"], "seedream-5.5");
        for removed in ["image", "reference_images"] {
            assert!(body.get(removed).is_none(), "unexpected field {removed}");
        }
    }
    let text_body = &captured[0].1;
    assert_eq!(text_body["resolution"], "1K");
    assert!(text_body.get("size").is_none());
    assert!(text_body.get("images").is_none());
    let reference_body = &captured[1].1;
    assert_eq!(reference_body["resolution"], "2K");
    assert_eq!(reference_body["size"], "2496x1664");
    assert_eq!(reference_body["aspect_ratio"], "3:2");
    assert_eq!(reference_body["images"], json!(images[..10]));
    let reference_1k_body = &captured[2].1;
    assert_eq!(reference_1k_body["resolution"], "1K");
    assert_eq!(reference_1k_body["aspect_ratio"], "3:2");
    assert_eq!(reference_1k_body["images"], json!([reference_url]));
    let seedream_pro_body = &captured[3].1;
    assert_eq!(seedream_pro_body["model"], "seedream-5-pro");
    assert_eq!(seedream_pro_body["size"], "1K");
    assert_eq!(seedream_pro_body["image"], json!([reference_url]));

    let (headers, body) = edits.try_recv().unwrap();
    assert_eq!(headers[AUTHORIZATION], "Bearer ai666-test-key");
    assert!(
        headers[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data; boundary=")
    );
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("name=\"model\"\r\n\r\ngpt-image-2\r\n"));
    assert!(body.contains("name=\"response_format\"\r\n\r\nb64_json\r\n"));
    assert!(body.contains("name=\"image\"; filename=\"reference.png\""));
    assert!(edits.try_recv().is_err());
    server.abort();
}
