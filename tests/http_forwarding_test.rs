use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tower::ServiceExt;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CapturedUpstreamRequest {
    body: Vec<u8>,
    query: String,
    api_key: String,
    authorization: String,
}

#[derive(Clone, Default)]
struct TestState {
    upstream_requests: Arc<Mutex<Vec<CapturedUpstreamRequest>>>,
    upload_count: Arc<Mutex<usize>>,
    upload_content_types: Arc<Mutex<Vec<String>>>,
    upload_user_agents: Arc<Mutex<Vec<String>>>,
}

#[tokio::test]
async fn generate_content_forwards_expected_upstream_request_and_output_url_result() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content),
        )
        .route("/uguu", post(mock_legacy_upload))
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.external_image_proxy_prefix = "https://proxy.example.com/fetch?url=".to_string();
    config.legacy_uguu_upload_url = format!("http://{server_addr}/uguu");

    let app = rust_sync_proxy::build_router(config);

    let base64_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent?lang=zh")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "output": "base64",
                        "contents": [{
                            "parts": [{
                                "text": "hello"
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(base64_response.status(), StatusCode::OK);
    let base64_body = to_bytes(base64_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let base64_json: Value = serde_json::from_slice(&base64_body).unwrap();
    assert!(base64_json.get("thoughtSignature").is_none());
    assert_eq!(
        base64_json["candidates"][0]["content"]["parts"],
        json!([
            {"text": "kept"},
            {"inlineData": {"mimeType": "image/png", "data": "AQID"}}
        ])
    );

    let url_response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent?lang=zh")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "output": "url",
                        "contents": [{
                            "parts": [{
                                "text": "hello"
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(url_response.status(), StatusCode::OK);
    let url_body = to_bytes(url_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let url_json: Value = serde_json::from_slice(&url_body).unwrap();
    assert_eq!(
        url_json["candidates"][0]["content"]["parts"],
        json!([
            {"text": "kept"},
            {
                "inlineData": {
                    "mimeType": "image/png",
                    "data": "https://proxy.example.com/fetch?url=https%3A%2F%2Fimg.example.com%2Fforwarded.png"
                }
            }
        ])
    );

    let upstream_requests = state.upstream_requests.lock().await.clone();
    assert_eq!(upstream_requests.len(), 2);
    for captured in upstream_requests {
        let upstream_json: Value = serde_json::from_slice(&captured.body).unwrap();
        assert!(upstream_json.get("output").is_none());
        assert_eq!(
            upstream_json["contents"][0]["parts"][0]["text"],
            Value::String("hello".to_string())
        );
        assert_eq!(captured.query, "lang=zh");
        assert_eq!(captured.api_key, "env-key");
        assert_eq!(captured.authorization, "Bearer env-key");
    }

    assert_eq!(*state.upload_count.lock().await, 1);
    assert!(
        state
            .upload_content_types
            .lock()
            .await
            .iter()
            .all(|value| value.starts_with("multipart/form-data; boundary="))
    );
    assert_eq!(
        state.upload_user_agents.lock().await.as_slice(),
        ["ComfyUI-Banana/1.0"]
    );
}

#[tokio::test]
async fn generate_content_filters_thought_draft_images_and_keeps_multiple_final_layers() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_multi_layer_with_thought_draft),
        )
        .route("/uguu", post(mock_legacy_upload_numbered))
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.external_image_proxy_prefix = "https://proxy.example.com/fetch?url=".to_string();
    config.legacy_uguu_upload_url = format!("http://{server_addr}/uguu");

    let app = rust_sync_proxy::build_router(config);

    let base64_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "output": "base64",
                        "contents": [{"parts": [{"text": "decompose"}]}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(base64_response.status(), StatusCode::OK);
    let base64_body = to_bytes(base64_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let base64_json: Value = serde_json::from_slice(&base64_body).unwrap();
    assert!(base64_json.get("thoughtSignature").is_none());
    assert_eq!(
        base64_json["candidates"][0]["content"]["parts"],
        json!([
            {"thought": true, "text": "planning layers"},
            {"inlineData": {"mimeType": "image/jpeg", "data": "AQID"}},
            {"inlineData": {"mimeType": "image/png", "data": "BAUG"}}
        ])
    );

    let url_response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "output": "url",
                        "contents": [{"parts": [{"text": "decompose"}]}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(url_response.status(), StatusCode::OK);
    let url_body = to_bytes(url_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let url_json: Value = serde_json::from_slice(&url_body).unwrap();
    assert_eq!(
        url_json["candidates"][0]["content"]["parts"],
        json!([
            {"thought": true, "text": "planning layers"},
            {
                "inlineData": {
                    "mimeType": "image/jpeg",
                    "data": "https://proxy.example.com/fetch?url=https%3A%2F%2Fimg.example.com%2Flayer-1.png"
                }
            },
            {
                "inlineData": {
                    "mimeType": "image/png",
                    "data": "https://proxy.example.com/fetch?url=https%3A%2F%2Fimg.example.com%2Flayer-2.png"
                }
            }
        ])
    );
    assert_eq!(*state.upload_count.lock().await, 2);
}

#[tokio::test]
async fn invalid_request_json_returns_structured_proxy_error() {
    let app = rust_sync_proxy::build_router(rust_sync_proxy::test_config());

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"contents":[{"parts":[{"text":"hello"}]}]"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["error"]["code"], 400);
    assert_eq!(
        json_body["error"]["message"],
        "请求内容不是有效的 JSON，请检查后再试"
    );
    assert_eq!(json_body["error"]["source"], "proxy");
    assert_eq!(json_body["error"]["stage"], "parse_request_json");
    assert_eq!(json_body["error"]["kind"], "invalid_json");
}

#[tokio::test]
async fn generate_content_invalid_json_is_recorded_once_in_admin_logs() {
    let mut config = rust_sync_proxy::test_config();
    config.admin_password = "pw".to_string();
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"contents":["#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("user:pw")
    );
    let logs_response = app
        .oneshot(
            Request::builder()
                .uri("/admin/api/logs")
                .header("authorization", auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logs_response.status(), StatusCode::OK);
    let body = to_bytes(logs_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["items"].as_array().unwrap().len(), 1);
    let item = &json_body["items"][0];
    assert_eq!(item["statusCode"], 400);
    assert_eq!(item["errorStage"], "parse_request_json");
    assert_eq!(item["errorKind"], "invalid_json");
    assert_eq!(
        item["errorMessage"],
        "请求内容不是有效的 JSON，请检查后再试"
    );
    assert!(item["requestParseMs"].as_i64().unwrap_or_default() >= 0);
}

#[tokio::test]
async fn image_generations_invalid_json_returns_bad_request() {
    let app = rust_sync_proxy::build_router(rust_sync_proxy::test_config());

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gpt-image-2","prompt":"cat""#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["error"]["code"], 400);
    assert_eq!(
        json_body["error"]["message"],
        "请求内容不是有效的 JSON，请检查后再试"
    );
    assert_eq!(json_body["error"]["source"], "proxy");
    assert_eq!(json_body["error"]["stage"], "parse_request_json");
    assert_eq!(json_body["error"]["kind"], "invalid_json");
}

#[tokio::test]
async fn generate_content_oversized_body_returns_payload_too_large() {
    let app = rust_sync_proxy::build_router(rust_sync_proxy::test_config());

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from("x".repeat(20 * 1024 * 1024 + 1)))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["error"]["code"], 413);
    assert_eq!(json_body["error"]["message"], "请求内容太大，请缩小后再试");
    assert_eq!(json_body["error"]["source"], "proxy");
    assert_eq!(json_body["error"]["stage"], "read_request_body");
    assert_eq!(json_body["error"]["kind"], "request_body_too_large");
}

#[tokio::test]
async fn image_generations_oversized_body_returns_payload_too_large() {
    let app = rust_sync_proxy::build_router(rust_sync_proxy::test_config());

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from("x".repeat(20 * 1024 * 1024 + 1)))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["error"]["code"], 413);
    assert_eq!(json_body["error"]["message"], "请求内容太大，请缩小后再试");
    assert_eq!(json_body["error"]["source"], "proxy");
    assert_eq!(json_body["error"]["stage"], "read_request_body");
    assert_eq!(json_body["error"]["kind"], "request_body_too_large");
}

#[tokio::test]
async fn truncated_upstream_body_returns_structured_proxy_error() {
    let server_addr = spawn_truncated_body_server().await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{
                            "parts": [{
                                "text": "hello"
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["error"]["code"], 502);
    assert_eq!(
        json_body["error"]["message"],
        "读取上游服务响应失败，请稍后再试"
    );
    assert_eq!(json_body["error"]["source"], "proxy");
    assert_eq!(json_body["error"]["stage"], "read_upstream_body");
    assert_eq!(json_body["error"]["kind"], "body_truncated");
}

#[tokio::test]
async fn upstream_json_error_preserves_message_and_adds_proxy_metadata() {
    let server = Router::new().route(
        "/v1beta/models/demo:generateContent",
        post(mock_generate_content_rate_limited_json),
    );
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{
                            "parts": [{
                                "text": "hello"
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["error"]["message"], "rate limited");
    assert_eq!(json_body["error"]["code"], 429);
    assert_eq!(json_body["error"]["source"], "upstream");
    assert_eq!(json_body["error"]["stage"], "upstream_response");
    assert_eq!(json_body["error"]["kind"], "upstream_error");
}

#[tokio::test]
async fn generate_content_reuses_cached_upstream_block_error() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_content_blocked),
        )
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "first-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    let body = json!({
        "contents": [{
            "parts": [{
                "text": "blocked prompt"
            }]
        }]
    })
    .to_string();

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let first_body = to_bytes(first.into_body(), usize::MAX).await.unwrap();

    let second = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .header("x-goog-api-key", format!("http://{server_addr}|second-key"))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let second_body = to_bytes(second.into_body(), usize::MAX).await.unwrap();

    assert_eq!(second_body, first_body);
    let upstream_requests = state.upstream_requests.lock().await.clone();
    assert_eq!(upstream_requests.len(), 1);
    assert_eq!(upstream_requests[0].api_key, "first-key");
}

#[tokio::test]
async fn policy_errors_return_451_and_are_cached() {
    let safety_error = "内容不符合安全策略，请调整提示词或参考图后重试";
    for (status, message) in [
        (StatusCode::BAD_REQUEST, safety_error),
        (StatusCode::INTERNAL_SERVER_ERROR, safety_error),
        (StatusCode::BAD_GATEWAY, safety_error),
        (
            StatusCode::BAD_REQUEST,
            concat!(
                "status_code=400, 生成失败：生成失败：素材版权违规，",
                "参考素材或生成内容可能涉及受版权保护的形象（影视动漫角色、明星肖像、品牌标识等），",
                "请检查更换参考素材后重试；提示词里如果点名了知名角色或 IP，也请一并修改",
            ),
        ),
    ] {
        let calls = Arc::new(Mutex::new(0));
        let upstream_calls = calls.clone();
        let handler = post(move || {
            let calls = upstream_calls.clone();
            async move {
                *calls.lock().await += 1;
                (status, Json(json!({"error": {"message": message}})))
            }
        });
        let server = Router::new()
            .route("/v1beta/models/demo:generateContent", handler.clone())
            .route("/v1/images/generations", handler);
        let server_addr = spawn_server(server).await;
        let mut config = rust_sync_proxy::test_config();
        config.upstream_base_url = format!("http://{server_addr}");
        config.upstream_api_key = "env-key".to_string();
        let app = rust_sync_proxy::build_router(config);

        for (path, body) in [
            (
                "/v1beta/models/demo:generateContent",
                json!({"contents": [{"parts": [{"text": "draw cat"}]}]}),
            ),
            (
                "/v1/images/generations",
                json!({"model": "gpt-image-2", "prompt": "draw cat"}),
            ),
        ] {
            let calls_before = *calls.lock().await;
            for _ in 0..2 {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(path)
                            .header(CONTENT_TYPE, "application/json")
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
                let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    body["error"]["message"],
                    "输入内容触发上游违规提示，请调整输入提示词和参考图或尝试更换模型。"
                );
            }
            assert_eq!(*calls.lock().await, calls_before + 1, "{path}");
        }
    }
}

#[tokio::test]
async fn upstream_block_cache_does_not_match_different_request_body() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_content_blocked),
        )
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    for prompt in ["blocked prompt one", "blocked prompt two"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1beta/models/demo:generateContent")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "contents": [{
                                "parts": [{
                                    "text": prompt
                                }]
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    }

    assert_eq!(state.upstream_requests.lock().await.len(), 2);
}

#[tokio::test]
async fn upstream_block_cache_does_not_match_different_upstream_base_url() {
    let first_state = TestState::default();
    let first_server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_content_blocked),
        )
        .with_state(first_state.clone());
    let first_addr = spawn_server(first_server).await;

    let second_state = TestState::default();
    let second_server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_content_blocked),
        )
        .with_state(second_state.clone());
    let second_addr = spawn_server(second_server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{first_addr}");
    config.upstream_api_key = "env-key".to_string();
    let app = rust_sync_proxy::build_router(config);
    let body = json!({
        "contents": [{
            "parts": [{
                "text": "blocked prompt"
            }]
        }]
    })
    .to_string();

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);

    let second = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .header("x-goog-api-key", format!("http://{second_addr}|other-key"))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);

    assert_eq!(first_state.upstream_requests.lock().await.len(), 1);
    assert_eq!(second_state.upstream_requests.lock().await.len(), 1);
}

#[tokio::test]
async fn upstream_block_cache_does_not_store_non_blockable_400() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_bad_request_non_blockable),
        )
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    let app = rust_sync_proxy::build_router(config);
    let body = json!({
        "contents": [{
            "parts": [{
                "text": "missing field"
            }]
        }]
    })
    .to_string();

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1beta/models/demo:generateContent")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    assert_eq!(state.upstream_requests.lock().await.len(), 2);
}

#[tokio::test]
async fn upstream_block_cache_hit_is_marked_in_admin_logs() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_content_blocked),
        )
        .with_state(state);
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.admin_password = "pw".to_string();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "first-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    let body = json!({
        "contents": [{
            "parts": [{
                "text": "blocked prompt"
            }]
        }]
    })
    .to_string();

    for api_key in [
        "first-key".to_string(),
        format!("http://{server_addr}|second-key"),
    ] {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1beta/models/demo:generateContent")
            .header(CONTENT_TYPE, "application/json");
        if api_key != "first-key" {
            builder = builder.header("x-goog-api-key", api_key);
        }
        let response = app
            .clone()
            .oneshot(builder.body(Body::from(body.clone())).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    }

    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("user:pw")
    );
    let logs_response = app
        .oneshot(
            Request::builder()
                .uri("/admin/api/logs")
                .header("authorization", auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logs_response.status(), StatusCode::OK);
    let logs_body = to_bytes(logs_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let logs_json: Value = serde_json::from_slice(&logs_body).unwrap();
    let items = logs_json["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);

    let cache_hit = &items[0];
    assert_eq!(cache_hit["errorSource"], "proxy");
    assert_eq!(cache_hit["errorStage"], "upstream_block_cache");
    assert_eq!(cache_hit["errorKind"], "cache_hit");
    assert_eq!(cache_hit["upstreamStatusCode"], 502);
    assert!(
        cache_hit["errorDetail"]
            .as_str()
            .unwrap()
            .starts_with("upstream_block_cache_hit:")
    );
}

#[tokio::test]
async fn generate_content_does_not_cache_large_block_error_body() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content_large_content_blocked),
        )
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "first-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    let body = json!({
        "contents": [{
            "parts": [{
                "text": "large blocked prompt"
            }]
        }]
    })
    .to_string();

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1beta/models/demo:generateContent")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    }

    let upstream_requests = state.upstream_requests.lock().await.clone();
    assert_eq!(upstream_requests.len(), 2);
}

#[tokio::test]
async fn dual_upstream_header_routes_4k_requests_to_second_standard_upstream() {
    let first_state = TestState::default();
    let first_server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content),
        )
        .with_state(first_state.clone());
    let first_addr = spawn_server(first_server).await;

    let second_state = TestState::default();
    let second_server = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content),
        )
        .with_state(second_state.clone());
    let second_addr = spawn_server(second_server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{first_addr}");
    config.upstream_api_key = "env-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .header(
                    "x-goog-api-key",
                    format!("http://{first_addr}|first-key,http://{second_addr}|second-key"),
                )
                .body(Body::from(
                    json!({
                        "generationConfig": {
                            "imageConfig": {
                                "imageSize": "4k"
                            }
                        },
                        "contents": [{
                            "parts": [{
                                "text": "hello"
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let first_requests = first_state.upstream_requests.lock().await.clone();
    let second_requests = second_state.upstream_requests.lock().await.clone();
    assert!(first_requests.is_empty());
    assert_eq!(second_requests.len(), 1);
    assert_eq!(second_requests[0].api_key, "second-key");
    assert_eq!(second_requests[0].authorization, "Bearer second-key");
}

#[tokio::test]
async fn generate_content_blocks_8k_only_for_selected_upstream_hosts() {
    let state = TestState::default();
    let upstream = Router::new()
        .route(
            "/v1beta/models/demo:generateContent",
            post(mock_generate_content),
        )
        .with_state(state.clone());
    let addr = spawn_server(upstream).await;
    let env = std::collections::HashMap::from([
        (
            "UPSTREAM_BASE_URL".to_string(),
            format!("http://localhost:{}", addr.port()),
        ),
        (
            "GEMINI_8K_BLOCKED_UPSTREAM_HOSTS".to_string(),
            " blocked.example, LOCALHOST ".to_string(),
        ),
    ]);
    let config = rust_sync_proxy::config::Config::from_env_map(&env).unwrap();
    let app = rust_sync_proxy::build_router(config);
    let alternate_key = format!("http://{addr}|alternate-key");
    let cases = [
        (
            json!({
                "contents": [{"parts": [{
                    "inlineData": {"mimeType": "image/png", "data": format!("http://{addr}/reference.png")}
                }]}],
                "generationConfig": {"imageConfig": {"imageSize": "8K"}}
            }),
            "default-key",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            json!({"generationConfig": {"imageConfig": {"image_size": " 8k "}}}),
            "default-key",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            json!({"generationConfig": {"imageConfig": {"imageSize": "2K"}}}),
            "default-key",
            StatusCode::OK,
        ),
        (
            json!({"generationConfig": {"imageConfig": {"imageSize": "8K"}}}),
            alternate_key.as_str(),
            StatusCode::OK,
        ),
    ];

    for (body, key, expected_status) in cases {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1beta/models/demo:generateContent")
                    .header(CONTENT_TYPE, "application/json")
                    .header("x-goog-api-key", key)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status, "{body}");
        if expected_status == StatusCode::SERVICE_UNAVAILABLE {
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["code"], 503);
            assert_eq!(body["error"]["kind"], "upstream_8k_blocked");
            assert!(body["error"]["message"].as_str().unwrap().contains("8K"));
            assert!(state.upstream_requests.lock().await.is_empty());
        }
    }

    let requests = state.upstream_requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].api_key, "default-key");
    assert_eq!(requests[1].api_key, "alternate-key");
    let forwarded_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(
        forwarded_body["generationConfig"]["imageConfig"]["imageSize"],
        "8K"
    );
}

#[tokio::test]
async fn malformed_dual_upstream_header_returns_bad_request() {
    let app = rust_sync_proxy::build_router(rust_sync_proxy::test_config());

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/demo:generateContent")
                .header(CONTENT_TYPE, "application/json")
                .header(
                    "x-goog-api-key",
                    "https://first.example|first-key,second-key-only",
                )
                .body(Body::from(
                    json!({
                        "generationConfig": {
                            "imageConfig": {
                                "imageSize": "4k"
                            }
                        },
                        "contents": [{
                            "parts": [{
                                "text": "hello"
                            }]
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json_body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("上游配置")
    );
}

#[tokio::test]
async fn image_generations_preserves_image_alias_and_returns_uploaded_urls() {
    let state = TestState::default();
    let server = Router::new()
        .route("/v1/images/generations", post(mock_openai_image_generation))
        .route("/uguu", post(mock_legacy_upload))
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.openai_image_b64_json_upstream_domains = vec!["127.0.0.1".to_string()];
    config.legacy_uguu_upload_url = format!("http://{server_addr}/uguu");
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .header(
                    AUTHORIZATION,
                    format!("Bearer http://{server_addr}|real-upstream-key"),
                )
                .body(Body::from(
                    json!({
                        "model": "gpt-image-2",
                        "prompt": "draw cat",
                        "image": ["https://img.example/a.png"],
                        "response_format": "url"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["created"], 1_776_663_103);
    assert_eq!(
        json_body["data"][0]["url"],
        "https://img.example.com/forwarded.png"
    );
    assert_eq!(json_body["usage"]["total_tokens"], 2048);

    let upstream_requests = state.upstream_requests.lock().await.clone();
    assert_eq!(upstream_requests.len(), 1);
    let upstream_json: Value = serde_json::from_slice(&upstream_requests[0].body).unwrap();
    assert_eq!(upstream_json["image"], json!(["https://img.example/a.png"]));
    assert_eq!(upstream_json["response_format"], "b64_json");
    assert!(upstream_json.get("images").is_none());
    assert!(upstream_json.get("reference_images").is_none());
    assert_eq!(upstream_requests[0].api_key, "");
    assert_eq!(
        upstream_requests[0].authorization,
        "Bearer real-upstream-key"
    );

    assert_eq!(*state.upload_count.lock().await, 1);
}

#[tokio::test]
async fn image_generations_accepts_upstream_url_payload_without_uploading() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1/images/generations",
            post(mock_openai_image_generation_direct_url),
        )
        .route("/uguu", post(mock_legacy_upload))
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.external_image_proxy_prefix = "https://proxy.example.com/fetch?url=".to_string();
    config.legacy_uguu_upload_url = format!("http://{server_addr}/uguu");
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-image-2",
                        "prompt": "draw cat",
                        "image": ["https://img.example/a.png"],
                        "response_format": "url"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["created"], 1_776_663_404);
    assert_eq!(
        json_body["data"][0]["url"],
        "https://img.example.com/direct.png"
    );
    assert_eq!(json_body["usage"]["total_tokens"], 2048);

    let upstream_requests = state.upstream_requests.lock().await.clone();
    assert_eq!(upstream_requests.len(), 1);
    let upstream_json: Value = serde_json::from_slice(&upstream_requests[0].body).unwrap();
    assert_eq!(upstream_json["image"], json!(["https://img.example/a.png"]));
    assert_eq!(upstream_json["response_format"], "url");
    assert!(upstream_json.get("images").is_none());
    assert!(upstream_json.get("reference_images").is_none());
    assert_eq!(*state.upload_count.lock().await, 0);
}

#[tokio::test]
async fn image_generations_materializes_upstream_data_url_payload() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1/images/generations",
            post(mock_openai_image_generation_data_url),
        )
        .route("/uguu", post(mock_legacy_upload))
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.external_image_proxy_prefix = "https://proxy.example.com/fetch?url=".to_string();
    config.legacy_uguu_upload_url = format!("http://{server_addr}/uguu");
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-image-2",
                        "prompt": "draw cat",
                        "image": ["https://img.example/a.png"],
                        "response_format": "url"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["created"], 1_776_663_405);
    assert_eq!(
        json_body["data"][0]["url"],
        "https://proxy.example.com/fetch?url=https%3A%2F%2Fimg.example.com%2Fforwarded.png"
    );
    assert_eq!(json_body["usage"]["total_tokens"], 2048);

    let upstream_requests = state.upstream_requests.lock().await.clone();
    assert_eq!(upstream_requests.len(), 1);
    let upstream_json: Value = serde_json::from_slice(&upstream_requests[0].body).unwrap();
    assert_eq!(upstream_json["image"], json!(["https://img.example/a.png"]));
    assert_eq!(upstream_json["response_format"], "url");
    assert!(upstream_json.get("images").is_none());
    assert!(upstream_json.get("reference_images").is_none());
    assert_eq!(*state.upload_count.lock().await, 1);
}

#[tokio::test]
async fn image_generations_can_wrap_upstream_url_payload_with_dedicated_proxy_prefix() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1/images/generations",
            post(mock_openai_image_generation_direct_url),
        )
        .route("/uguu", post(mock_legacy_upload))
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.external_image_proxy_prefix = "https://gemini-proxy.example.com/fetch?url=".to_string();
    config.openai_image_upstream_url_proxy_prefix =
        "https://openai-proxy.example.com/fetch?url=".to_string();
    config.legacy_uguu_upload_url = format!("http://{server_addr}/uguu");
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-image-2",
                        "prompt": "draw cat",
                        "image": ["https://img.example/a.png"],
                        "response_format": "url"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json_body["created"], 1_776_663_404);
    assert_eq!(
        json_body["data"][0]["url"],
        "https://openai-proxy.example.com/fetch?url=https%3A%2F%2Fimg.example.com%2Fdirect.png"
    );
    assert_eq!(json_body["usage"]["total_tokens"], 2048);

    let upstream_requests = state.upstream_requests.lock().await.clone();
    assert_eq!(upstream_requests.len(), 1);
    let upstream_json: Value = serde_json::from_slice(&upstream_requests[0].body).unwrap();
    assert_eq!(upstream_json["image"], json!(["https://img.example/a.png"]));
    assert_eq!(upstream_json["response_format"], "url");
    assert!(upstream_json.get("images").is_none());
    assert!(upstream_json.get("reference_images").is_none());
    assert_eq!(*state.upload_count.lock().await, 0);
}

#[tokio::test]
async fn image_generations_returns_bad_gateway_when_upstream_data_is_empty() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1/images/generations",
            post(mock_openai_image_generation_empty_data),
        )
        .route("/uguu", post(mock_legacy_upload))
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.legacy_uguu_upload_url = format!("http://{server_addr}/uguu");
    let app = rust_sync_proxy::build_router(config);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-image-2",
                        "prompt": "draw cat",
                        "images": ["https://img.example/a.png"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json_body["error"]["message"],
        "上游服务没有返回可用的图片数据，请稍后再试"
    );
    assert_eq!(*state.upload_count.lock().await, 0);
}

#[tokio::test]
async fn image_generations_reuses_cached_upstream_block_error() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1/images/generations",
            post(mock_openai_image_generation_image_unsafe),
        )
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    let app = rust_sync_proxy::build_router(config);

    let body = json!({
        "model": "gpt-image-2",
        "prompt": "blocked image prompt",
        "response_format": "url"
    })
    .to_string();

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let first_body = to_bytes(first.into_body(), usize::MAX).await.unwrap();
    let first_json: Value = serde_json::from_slice(&first_body).unwrap();
    assert_eq!(
        first_json["message"],
        "输入内容触发上游违规提示，请调整输入提示词和参考图或尝试更换模型。"
    );

    let second = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let second_body = to_bytes(second.into_body(), usize::MAX).await.unwrap();

    assert_eq!(second_body, first_body);
    assert_eq!(state.upstream_requests.lock().await.len(), 1);
}

#[tokio::test]
async fn upstream_block_cache_ttl_zero_disables_cache() {
    let state = TestState::default();
    let server = Router::new()
        .route(
            "/v1/images/generations",
            post(mock_openai_image_generation_image_unsafe),
        )
        .with_state(state.clone());
    let server_addr = spawn_server(server).await;

    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = format!("http://{server_addr}");
    config.upstream_api_key = "env-key".to_string();
    config.upstream_block_cache_ttl = std::time::Duration::from_millis(0);
    let app = rust_sync_proxy::build_router(config);

    let body = json!({
        "model": "gpt-image-2",
        "prompt": "blocked image prompt"
    })
    .to_string();

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/images/generations")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    }

    assert_eq!(state.upstream_requests.lock().await.len(), 2);
}

async fn mock_generate_content(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Json<Value> {
    let api_key = headers
        .get("x-goog-api-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let authorization = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();

    state
        .upstream_requests
        .lock()
        .await
        .push(CapturedUpstreamRequest {
            body: body.to_vec(),
            query: uri.query().unwrap_or_default().to_string(),
            api_key,
            authorization,
        });

    Json(json!({
        "thoughtSignature": "secret",
        "candidates": [{
            "finishReason": "STOP",
            "content": {
                "parts": [
                    {"text": "kept"},
                    {"inlineData": {"mimeType": "image/png", "data": "AQID"}}
                ]
            }
        }]
    }))
}

async fn mock_generate_content_multi_layer_with_thought_draft() -> Json<Value> {
    Json(json!({
        "thoughtSignature": "secret",
        "candidates": [{
            "finishReason": "STOP",
            "content": {
                "parts": [
                    {"thought": true, "text": "planning layers"},
                    {"thought": true, "inlineData": {"mimeType": "image/jpeg", "data": "AQIDBAUGBwgJCgsMDQ4PEA=="}},
                    {"inlineData": {"mimeType": "image/jpeg", "data": "AQID"}},
                    {"inlineData": {"mimeType": "image/png", "data": "BAUG"}}
                ]
            }
        }]
    }))
}

async fn mock_legacy_upload_numbered(State(state): State<TestState>) -> Json<Value> {
    let mut count = state.upload_count.lock().await;
    *count += 1;
    let index = *count;
    Json(json!({
        "success": true,
        "files": [{
            "url": format!("https://img.example.com/layer-{index}.png")
        }]
    }))
}

async fn mock_generate_content_content_blocked(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let _ = mock_generate_content(State(state), headers, uri, body).await;
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({
            "error": {
                "message": "content blocked: {\"error_code\":\"image_unsafe\",\"message\":\"unsafe\"}"
            }
        })),
    )
}

async fn mock_generate_content_bad_request_non_blockable(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let _ = mock_generate_content(State(state), headers, uri, body).await;
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "message": "missing required field"
            }
        })),
    )
}

async fn mock_generate_content_large_content_blocked(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let _ = mock_generate_content(State(state), headers, uri, body).await;
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({
            "error": {
                "message": "content blocked: {\"error_code\":\"image_unsafe\",\"message\":\"unsafe\"}",
                "padding": "x".repeat(70 * 1024)
            }
        })),
    )
}

async fn mock_openai_image_generation(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Json<Value> {
    let authorization = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();

    state
        .upstream_requests
        .lock()
        .await
        .push(CapturedUpstreamRequest {
            body: body.to_vec(),
            query: uri.query().unwrap_or_default().to_string(),
            api_key: headers
                .get("x-goog-api-key")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string(),
            authorization,
        });

    Json(json!({
        "created": 1_776_663_103,
        "data": [{
            "b64_json": "iVBORw0KGgo="
        }]
    }))
}

async fn mock_openai_image_generation_empty_data(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Json<Value> {
    let _ = mock_openai_image_generation(State(state), headers, uri, body).await;
    Json(json!({
        "created": 1_776_663_103,
        "data": []
    }))
}

async fn mock_openai_image_generation_image_unsafe(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let _ = mock_openai_image_generation(State(state), headers, uri, body).await;
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({
            "error_code": "image_unsafe",
            "message": "The generated images appear to be unsafe. Try modifying the prompts or the seeds."
        })),
    )
}

async fn mock_openai_image_generation_direct_url(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Json<Value> {
    let _ = mock_openai_image_generation(State(state), headers, uri, body).await;
    Json(json!({
        "created": 1_776_663_404,
        "data": [{
            "url": "https://img.example.com/direct.png"
        }]
    }))
}

async fn mock_openai_image_generation_data_url(
    State(state): State<TestState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Json<Value> {
    let _ = mock_openai_image_generation(State(state), headers, uri, body).await;
    Json(json!({
        "created": 1_776_663_405,
        "data": [{
            "url": "data:image/png;base64,AQID"
        }]
    }))
}

async fn mock_generate_content_rate_limited_json() -> (StatusCode, Json<Value>) {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": {
                "message": "rate limited"
            }
        })),
    )
}

async fn mock_legacy_upload(
    State(state): State<TestState>,
    headers: HeaderMap,
    _body: Bytes,
) -> Json<Value> {
    *state.upload_count.lock().await += 1;
    state.upload_content_types.lock().await.push(
        headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    );
    state.upload_user_agents.lock().await.push(
        headers
            .get(USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    );

    Json(json!({
        "success": true,
        "files": [{
            "url": "https://img.example.com/forwarded.png"
        }]
    }))
}

async fn spawn_server(app: Router) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    address
}

async fn spawn_truncated_body_server() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request_buf = vec![0u8; 4096];
        let _ = socket.read(&mut request_buf).await;
        let response = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: application/json\r\n",
            "Content-Length: 80\r\n",
            "Connection: close\r\n",
            "\r\n",
            "{\"candidates\":[{\"content\":{\"parts\":[]}}]}"
        );
        let _ = socket.write_all(response.as_bytes()).await;
    });
    address
}
