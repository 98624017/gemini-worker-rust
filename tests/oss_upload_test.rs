use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::OriginalUri;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::put;
use base64::{Engine, engine::general_purpose::STANDARD};
use rust_sync_proxy::{BlobRuntime, BlobRuntimeConfig, config::Config, upload::Uploader};
use tokio::{net::TcpListener, sync::mpsc};

const REGIONAL_HOST: &str = "oss-cn-hangzhou.example.test";
const BUCKET_HOST: &str = "images.oss-cn-hangzhou.example.test";
const PUBLIC_BASE: &str = "https://img.example.test/media";

fn oss_env(endpoint: &str) -> HashMap<String, String> {
    HashMap::from(
        [
            ("IMAGE_HOST_MODE", "bucket"),
            ("OBJECT_STORAGE_PROVIDER", "oss"),
            ("OSS_ENDPOINT", endpoint),
            ("OSS_BUCKET", "images"),
            ("OSS_REGION", "cn-hangzhou"),
            ("OSS_ACCESS_KEY_ID", "oss-test-key"),
            ("OSS_ACCESS_KEY_SECRET", "oss-test-secret"),
            ("OSS_PUBLIC_BASE_URL", PUBLIC_BASE),
            ("OSS_OBJECT_PREFIX", "transfers/示例 +~"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    )
}

#[tokio::test]
async fn shared_bucket_upload_sends_bytes_base64_and_spilled_blobs_to_oss() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (captured, mut requests) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/{*key}",
        put(
            move |OriginalUri(uri): OriginalUri, headers: HeaderMap, body: Bytes| {
                let captured = captured.clone();
                async move {
                    captured.send((uri, headers, body)).unwrap();
                    StatusCode::OK
                }
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let config =
        Config::from_env_map(&oss_env(&format!("http://{REGIONAL_HOST}:{}", addr.port()))).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(BUCKET_HOST, addr)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let uploader = Uploader::new(client, config);
    let mime = "image/png";

    let bytes = b"bytes transfer";
    let byte_result = uploader.upload_image(bytes, mime).await.unwrap();
    let decoded = [b"decode and stream".as_slice(), &[7; 32 * 1024]].concat();
    let base64_result = uploader
        .upload_inline_data_base64(STANDARD.encode(&decoded).into(), mime)
        .await
        .unwrap();
    let spill_dir = tempfile::tempdir().unwrap();
    let runtime = BlobRuntime::new(BlobRuntimeConfig {
        inline_max_bytes: 1,
        request_hot_budget_bytes: 1,
        global_hot_budget_bytes: 1,
        spill_dir: spill_dir.path().to_owned(),
    });
    let spilled = b"spilled blob transfer";
    let blob = runtime
        .store_bytes(spilled.to_vec(), mime.to_owned())
        .await
        .unwrap();
    assert!(runtime.is_spilled(&blob).await);
    let blob_result = uploader.upload_blob(&runtime, &blob, mime).await.unwrap();
    runtime.remove(&blob).await.unwrap();

    for (result, expected) in [
        (byte_result, bytes.as_slice()),
        (base64_result, decoded.as_slice()),
        (blob_result, spilled.as_slice()),
    ] {
        let (uri, headers, body) = requests.try_recv().unwrap();
        let path = uri.path();
        assert!(
            path.starts_with("/transfers/%E7%A4%BA%E4%BE%8B%20%2B~/"),
            "unexpected path {path}"
        );
        assert!(path.ends_with(".png"));
        assert_eq!(
            headers[header::HOST],
            format!("{BUCKET_HOST}:{}", addr.port())
        );
        assert_eq!(headers[header::CONTENT_TYPE], mime);
        assert_eq!(
            headers[header::CONTENT_LENGTH].to_str().unwrap(),
            expected.len().to_string()
        );
        assert_eq!(body.as_ref(), expected);
        assert_eq!(headers["x-oss-content-sha256"], "UNSIGNED-PAYLOAD");
        let date = headers["x-oss-date"].to_str().unwrap();
        let auth = headers[header::AUTHORIZATION].to_str().unwrap();
        assert!(auth.starts_with(&format!(
            "OSS4-HMAC-SHA256 Credential=oss-test-key/{}/cn-hangzhou/oss/aliyun_v4_request,",
            &date[..8]
        )));
        assert_eq!(result.provider, "oss");
        assert_eq!(result.url, format!("{PUBLIC_BASE}{path}"));
    }
    assert!(requests.try_recv().is_err());

    server.abort();
    let _ = server.await;
}

#[test]
fn oss_bucket_requires_a_signing_region() {
    let mut env = oss_env("https://oss-cn-hangzhou.aliyuncs.com");
    env.remove("OSS_REGION");

    let error = Config::from_env_map(&env).unwrap_err();
    assert!(error.to_string().contains("OSS_REGION"));
}

#[test]
fn oss_rejects_dot_segments_in_normalized_prefix() {
    let mut env = oss_env("https://oss-cn-hangzhou.aliyuncs.com");
    env.insert("OSS_OBJECT_PREFIX".into(), "/ ..".into());

    let error = Config::from_env_map(&env).unwrap_err();
    assert!(error.to_string().contains("OSS_OBJECT_PREFIX"));
}

#[test]
fn invalid_object_storage_provider_is_rejected() {
    let mut env = oss_env("https://oss-cn-hangzhou.aliyuncs.com");
    env.insert("OBJECT_STORAGE_PROVIDER".into(), "unknown".into());

    let error = Config::from_env_map(&env).unwrap_err();
    assert!(error.to_string().contains("OBJECT_STORAGE_PROVIDER"));
}
