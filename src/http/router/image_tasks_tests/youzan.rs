use super::*;
use base64::Engine as _;

const GEMINI: &str = "/v1beta/models/gemini-nano-banana-3:generateContent";
const IMAGES: &str = "/v1/images/generations";
const URL: &str = "https://cdn.example/output.png?sig=a%2Bb&expires=123";
const KEY: &str = "selected-youzan-key";
const RESULT_PATH: &str = "/output.jpg?sig=private%2Bsignature";
const R2_BASE_URL: &str = "https://bucket.images.test";

fn request(h: &Harness, path: &str, body: Value) -> reqwest::RequestBuilder {
    let token = format!("http://api.youzan666.vip:{}/v1/|{KEY}", h.upstream_port);
    let req = h.client.post(format!("{}{path}", h.base_url)).json(&body);
    if path == GEMINI {
        req.header("x-goog-api-key", token)
    } else {
        req.bearer_auth(token)
    }
}

fn gemini(config: Value) -> Value {
    json!({
        "contents": [{"role": "user", "parts": [{"text": "产品摄影"}]}],
        "generationConfig": {"responseModalities": ["IMAGE"], "imageConfig": config}
    })
}

fn success() -> MockReply {
    MockReply::json(json!({"created": 123, "data": [{"url": URL}]}))
}

fn configure_r2(cfg: &mut Config) {
    cfg.r2_endpoint = cfg
        .legacy_uguu_upload_url
        .strip_suffix("/upload/uguu")
        .unwrap()
        .into();
    cfg.r2_bucket = "youzan-results".into();
    cfg.r2_access_key_id = "mock-r2-key".into();
    cfg.r2_secret_access_key = "mock-r2-secret".into();
    cfg.r2_public_base_url = R2_BASE_URL.into();
    cfg.proxy_r2_output_urls = false;
}

fn result_png() -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

async fn mock_transfer(h: &Harness, upload: MockReply) -> String {
    let url = format!("http://{TEST_CDN_HOST}:{}{RESULT_PATH}", h.upstream_port);
    h.mock.replies.lock().await.extend([
        MockReply::json(json!({"created": 123, "data": [{"url": url}]})),
        MockReply::image("image/jpeg", result_png()),
        upload,
    ]);
    url
}

fn assert_submit(sent: &CapturedRequest, expected: Value) {
    assert_eq!(sent.method, "POST");
    assert_eq!(sent.uri, IMAGES);
    assert_eq!(sent.headers[AUTHORIZATION], format!("Bearer {KEY}"));
    assert!(!sent.headers.contains_key("x-goog-api-key"));
    assert_eq!(sent.body, expected);
}

fn assert_bucket_transfer(sent: &[CapturedRequest]) -> String {
    let [submit, download, upload] = sent else {
        panic!("expected one generation, download and upload, got {sent:?}");
    };
    assert_eq!(submit.method, "POST");
    assert_eq!(submit.uri, IMAGES);
    assert_eq!(download.method, "GET");
    assert_eq!(download.uri, RESULT_PATH);
    assert!(!download.headers.contains_key(AUTHORIZATION));
    assert!(!download.headers.contains_key("x-goog-api-key"));
    assert_eq!(upload.method, "PUT");
    assert_eq!(upload.headers[CONTENT_TYPE], "image/png");
    assert!(
        upload.headers[AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 Credential=mock-r2-key/")
    );
    assert_eq!(upload.put_body.as_deref(), Some(result_png().as_slice()));
    let key = upload.uri.strip_prefix("/youzan-results/").unwrap();
    assert!(key.ends_with(".png"), "{key}");
    format!("{R2_BASE_URL}/{key}")
}

#[tokio::test]
async fn seedream_rewrites_client_request_and_returns_openai_url() {
    let h = Harness::with_config(vec![], |cfg| {
        configure_r2(cfg);
        cfg.proxy_r2_output_urls = true;
    })
    .await;
    mock_transfer(&h, MockReply::json(json!({}))).await;
    let refs = [
        "https://img.example/a.png?a=1%2B2",
        "https://img.example/b.jpg",
    ];
    let body = json!({
        "model": "seedream-5.5", "prompt": "产品摄影,9:16", "response_format": "url",
        "n": 1, "watermark": false, "image": refs, "size": "2K", "aspect_ratio": "9:16"
    });
    let result: Value = request(&h, IMAGES, body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sent = h.mock.requests.lock().await;
    let url = assert_bucket_transfer(&sent);
    let url = crate::upload::wrap_external_proxy_url(EXTERNAL_PROXY_PREFIX, &url);
    assert_eq!(result["data"], json!([{"url": url}]), "{result}");
    assert_eq!(result["created"], 123);
    assert_eq!(result["usage"]["total_tokens"], 2048);
    assert_submit(
        &sent[0],
        json!({
            "model": "o-seedream-5.5", "prompt": "产品摄影,9:16", "n": 1, "response_format": "url",
            "quality": "2K", "aspectRatio": "9:16", "referenceUrls": refs
        }),
    );
}

#[tokio::test]
async fn nb3_rewrites_all_tiers_and_returns_gemini_url() {
    let h = Harness::with_config(vec![], configure_r2).await;
    let refs = [
        "https://img.example/2.jpg?sig=a%2Bb",
        "https://img.example/1.jpg?sig=c%2Bd",
    ];
    for (size, generation_key, image_key) in [
        ("1K", "generationConfig", "imageConfig"),
        ("2K", "generationConfig", "image_config"),
        ("4K", "generation_config", "imageConfig"),
    ] {
        mock_transfer(&h, MockReply::json(json!({}))).await;
        let mut body = json!({
            "contents": [{"role": "user", "parts": [{"text": "产品摄影"}]}],
            (generation_key): {"responseModalities": ["IMAGE"],
                (image_key): {"imageSize": size, "aspectRatio": "4:5", "output": "url"}}
        });
        let mut outbound = json!({
            "model": "o-nano-banana-3", "prompt": "产品摄影", "n": 1,
            "quality": size, "aspectRatio": "4:5", "response_format": "url"
        });
        if size == "2K" {
            body[generation_key]["thinking_config"] = json!({"thinking_level": "HIGH"});
        }
        if size == "4K" {
            body[generation_key]["thinkingConfig"] = json!({"thinkingLevel": "MEDIUM"});
            body[generation_key][image_key]["background"] = json!("AUTO");
            let parts = body["contents"][0]["parts"].as_array_mut().unwrap();
            for url in refs {
                parts.push(json!({"inlineData": {"mimeType": "image/jpeg", "data": url}}));
            }
            outbound["referenceUrls"] = json!(refs);
        }
        let result: Value = request(&h, GEMINI, body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let candidate = &result["candidates"][0];
        assert_eq!(candidate["finishReason"], "STOP", "{result}");
        let sent = std::mem::take(&mut *h.mock.requests.lock().await);
        let url = assert_bucket_transfer(&sent);
        assert_eq!(
            candidate["content"]["parts"][0]["inlineData"],
            json!({"mimeType": "image/png", "data": url})
        );
        assert!(result["usageMetadata"]["totalTokenCount"].as_u64().unwrap() > 0);
        assert_submit(&sent[0], outbound);
    }
    let logs: Value = h
        .client
        .get(format!("{}/admin/api/logs", h.base_url))
        .basic_auth("user", Some("admin-test"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = logs["items"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert!(entries.iter().all(|entry| entry["outputMode"] == "url"));
}

#[tokio::test]
async fn client_defaults_are_removed_before_the_single_image_submit() {
    let h = Harness::with_config(vec![], configure_r2).await;
    let seedream = json!({
        "model": "seedream-5.5", "prompt": "产品摄影", "size": "2K",
        "n": "1", "watermark": "false", "stream": 0
    });
    let mut nb3 = gemini(json!({"imageSize": "2K", "output": "url"}));
    nb3["generationConfig"]["candidateCount"] = json!("1");
    let mut snake = gemini(json!({"imageSize": "2K", "output": "url"}));
    snake["generationConfig"]["candidate_count"] = json!("1");
    let mut alternate = seedream.clone();
    alternate["watermark"] = json!(0);
    alternate["stream"] = json!("0");
    for (path, body, model) in [
        (IMAGES, seedream, "o-seedream-5.5"),
        (IMAGES, alternate, "o-seedream-5.5"),
        (GEMINI, nb3, "o-nano-banana-3"),
        (GEMINI, snake, "o-nano-banana-3"),
    ] {
        mock_transfer(&h, MockReply::json(json!({}))).await;
        let response = request(&h, path, body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let sent = std::mem::take(&mut *h.mock.requests.lock().await);
        assert_bucket_transfer(&sent);
        assert_submit(
            &sent[0],
            json!({
                "model": model, "prompt": "产品摄影", "quality": "2K", "aspectRatio": "1:1",
                "n": 1, "response_format": "url"
            }),
        );
    }
}

#[tokio::test]
async fn unsupported_combinations_are_retryable_before_any_io() {
    let h = Harness::new(vec![]).await;
    for cfg in [
        json!({"imageSize": "8K"}),
        json!({"imageSize": "3K"}),
        json!({"imageSize": "2K", "aspectRatio": "2:1"}),
        json!({"imageSize": "4K", "background": "TRANSPARENT"}),
        json!({"imageSize": "2K", "task": "UPSCALE"}),
        json!({"task": "SVG_LAYERING"}),
        json!({"task": "FUTURE_TASK"}),
    ] {
        assert_retry(request(&h, GEMINI, gemini(cfg))).await;
    }
    for extra in [
        json!({"size": "4K"}),
        json!({"aspect_ratio": "4:5"}),
        json!({"size": "750x8000"}),
        json!({"n": 2}),
        json!({"n": "2"}),
        json!({"seed": 0}),
        json!({"watermark": true}),
        json!({"watermark": "true"}),
        json!({"image": ["http://example.org/ref.png"]}),
        json!({"image": [URL, URL]}),
        json!({"image": ["https://127.0.0.1/img.png"]}),
        json!({"image": ["https://[::1]/img.png"]}),
        json!({"image": [format!("https://img.example/{}", "a".repeat(2048))]}),
        json!({"prompt": "图".repeat(20_001)}),
        json!({"response_format": "b64_json"}),
        json!({"stream": true}),
        json!({"stream": 1}),
    ] {
        let mut body = json!({"model": "seedream-5.5", "prompt": "产品摄影"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert_retry(request(&h, IMAGES, body)).await;
    }
    assert!(h.mock.requests.lock().await.is_empty());
}

#[tokio::test]
async fn reference_limits_are_inclusive_and_all_references_are_checked_before_submit() {
    let h = Harness::with_config(vec![], configure_r2).await;
    let urls: Vec<_> = (0..15)
        .map(|i| format!("https://img.example/{i}.jpg"))
        .collect();
    for (path, limit) in [(IMAGES, 10), (GEMINI, 14)] {
        for count in [limit, limit + 1] {
            let body = if path == IMAGES {
                json!({"model": "seedream-5.5", "prompt": "照片", "size": "1k",
                    "reference_images": urls[..2], "images": urls[2..4], "image": urls[4..count]})
            } else {
                let mut parts = vec![json!({"text": "照片"})];
                parts.extend(
                    urls[..count]
                        .iter()
                        .map(|url| json!({"inline_data": {"data": url}})),
                );
                json!({"contents": [{"parts": parts}], "generation_config": {
                    "image_config": {"image_size": " 1k ", "aspect_ratio": "8:1", "output": "url"}}})
            };
            let req = request(&h, path, body);
            if count > limit {
                assert_retry(req).await;
            } else {
                mock_transfer(&h, MockReply::json(json!({}))).await;
                assert_eq!(req.send().await.unwrap().status(), StatusCode::OK);
                let sent = std::mem::take(&mut *h.mock.requests.lock().await);
                assert_bucket_transfer(&sent);
                assert_eq!(sent[0].body["referenceUrls"], json!(urls[..limit]));
                assert_eq!(sent[0].body["quality"], "1K");
                assert_eq!(
                    sent[0].body["aspectRatio"],
                    if path == IMAGES { "1:1" } else { "8:1" }
                );
            }
            assert!(h.mock.requests.lock().await.is_empty());
        }
    }
}

#[tokio::test]
async fn nb3_must_not_drop_unsupported_options_or_non_image_inputs() {
    let h = Harness::new(vec![]).await;
    for field in [
        json!({"candidateCount": 2}),
        json!({"candidate_count": "2"}),
        json!({"thinkingConfig": {"thinkingLevel": "HIGH", "includeThoughts": true}}),
        json!({"responseModalities": ["TEXT"]}),
        json!({"seed": 0}),
    ] {
        let mut body = gemini(json!({"imageSize": "1K"}));
        body["generationConfig"]
            .as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        assert_retry(request(&h, GEMINI, body)).await;
    }
    for image in [
        json!({"mimeType": "audio/wav", "data": URL}),
        json!({"mimeType": "image/png", "data": "iVBORw0KGgo="}),
        json!({"data": "https://user:pass@img.example/ref.png"}),
    ] {
        let mut body = gemini(json!({"imageSize": "1K"}));
        body["contents"][0]["parts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"inlineData": image}));
        assert_retry(request(&h, GEMINI, body)).await;
    }
    assert!(h.mock.requests.lock().await.is_empty());
}

async fn assert_retry(req: reqwest::RequestBuilder) {
    let response = req.send().await.unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], 503);
    assert_eq!(body["error"]["source"], "proxy");
    assert_eq!(body["error"]["stage"], "select_upstream");
    assert!(!body["error"]["message"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn failed_delivery_and_upstream_errors_never_rebill_or_leak_the_token() {
    let h = Harness::with_config(
        vec![
            MockReply::json(json!({"data": [{"url": "file:///untrusted.png"}]})),
            MockReply::json(json!({"data": [{"url": URL}, {"url": URL}]})),
            MockReply::status(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error":{"message": format!("busy {KEY}")}}),
            ),
        ],
        configure_r2,
    )
    .await;
    for (path, status) in [
        (IMAGES, StatusCode::BAD_GATEWAY),
        (GEMINI, StatusCode::BAD_GATEWAY),
        (IMAGES, StatusCode::TOO_MANY_REQUESTS),
    ] {
        let body = if path == IMAGES {
            json!({"model":"seedream-5.5", "prompt":"玻璃杯"})
        } else {
            gemini(json!({"output":"url", "imageSize":"2K"}))
        };
        let response = request(&h, path, body).send().await.unwrap();
        assert_eq!(response.status(), status);
        let error: Value = response.json().await.unwrap();
        assert!(!error.to_string().contains(KEY));
        assert_eq!(
            error["error"]["kind"],
            if status == StatusCode::BAD_GATEWAY {
                "invalid_image_url"
            } else {
                "upstream_rate_limited"
            }
        );
    }
    let url = format!(
        "http://{TEST_CDN_HOST}:{}/unavailable.png?sig=private",
        h.upstream_port
    );
    h.mock.replies.lock().await.extend([
        MockReply::json(json!({"data": [{"url": url}]})),
        MockReply::status(StatusCode::GONE, json!({})),
    ]);
    let res = request(&h, GEMINI, gemini(json!({"imageSize":"2K"})))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    let error: Value = res.json().await.unwrap();
    assert_eq!(error["error"]["stage"], "youzan_nb3_deliver");
    assert_eq!(error["error"]["kind"], "image_download_failed");
    assert!(!error.to_string().contains("sig=private"));
    let sent = h.mock.requests.lock().await;
    assert_eq!(sent.len(), 5);
    assert!(
        sent[..4]
            .iter()
            .all(|request| request.uri == IMAGES && request.method == "POST")
    );
    assert_eq!(sent[4].method, "GET");
    assert!(!sent[4].headers.contains_key(AUTHORIZATION));
    assert!(!sent[4].headers.contains_key("x-goog-api-key"));
}

#[tokio::test]
async fn nb3_stores_the_image_even_when_returning_base64() {
    let h = Harness::with_config(vec![], configure_r2).await;
    mock_transfer(&h, MockReply::json(json!({}))).await;
    let result: Value = request(&h, GEMINI, gemini(json!({})))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(result_png());
    assert_eq!(
        result["candidates"][0]["content"]["parts"][0]["inlineData"],
        json!({"mimeType": "image/png", "data": encoded})
    );
    assert_bucket_transfer(&h.mock.requests.lock().await);
}

#[tokio::test]
async fn missing_r2_config_only_blocks_base64_delivery() {
    let h = Harness::new(vec![success(); 2]).await;
    for (path, body, result_path) in [
        (
            IMAGES,
            json!({"model": "seedream-5.5", "prompt": "产品摄影"}),
            "/data/0/url",
        ),
        (
            GEMINI,
            gemini(json!({"output": "url"})),
            "/candidates/0/content/parts/0/inlineData/data",
        ),
    ] {
        let response = request(&h, path, body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let result: Value = response.json().await.unwrap();
        assert_eq!(
            result.pointer(result_path).and_then(Value::as_str),
            Some(URL)
        );
    }
    let response = request(&h, GEMINI, gemini(json!({}))).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["error"]["kind"], "r2_not_configured");
    let sent = h.mock.requests.lock().await;
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter()
            .all(|req| req.method == "POST" && req.uri == IMAGES)
    );
}

#[tokio::test]
async fn r2_failure_returns_original_url_and_keeps_base64_delivery_strict() {
    let h = Harness::with_config(vec![], configure_r2).await;
    for (path, body, expected_status) in [
        (
            IMAGES,
            json!({"model": "seedream-5.5", "prompt": "产品摄影"}),
            StatusCode::OK,
        ),
        (GEMINI, gemini(json!({"output": "url"})), StatusCode::OK),
        (GEMINI, gemini(json!({})), StatusCode::BAD_GATEWAY),
    ] {
        let original_url = mock_transfer(
            &h,
            MockReply::status(
                StatusCode::FORBIDDEN,
                json!({"error": format!("{KEY} {RESULT_PATH}")}),
            ),
        )
        .await;
        let response = request(&h, path, body).send().await.unwrap();
        assert_eq!(response.status(), expected_status);
        let result: Value = response.json().await.unwrap();
        if path == IMAGES {
            assert_eq!(result["data"][0]["url"], original_url);
        } else if expected_status == StatusCode::OK {
            assert_eq!(
                result["candidates"][0]["content"]["parts"][0]["inlineData"],
                json!({"mimeType": "image/png", "data": original_url})
            );
        } else {
            assert_eq!(result["error"]["stage"], "youzan_nb3_deliver");
            assert_eq!(result["error"]["kind"], "image_upload_failed");
            let raw = result.to_string();
            assert!(!raw.contains(KEY));
            assert!(!raw.contains("private%2Bsignature"));
        }
        let sent = std::mem::take(&mut *h.mock.requests.lock().await);
        assert_bucket_transfer(&sent);
    }
}

#[tokio::test]
async fn nb3_returns_original_url_when_the_download_times_out() {
    let h = Harness::with_config(vec![], |cfg| {
        configure_r2(cfg);
        cfg.image_fetch_timeout = Duration::from_millis(250);
    })
    .await;
    let original_url = format!("http://{TEST_CDN_HOST}:{}{RESULT_PATH}", h.upstream_port);
    h.mock.replies.lock().await.extend([
        MockReply::json(json!({"data": [{"url": original_url}]})),
        MockReply {
            status: StatusCode::OK,
            content_type: "image/png",
            body: None,
        },
    ]);
    let response = request(&h, GEMINI, gemini(json!({"output": "url"})))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value = response.json().await.unwrap();
    assert_eq!(
        result["candidates"][0]["content"]["parts"][0]["inlineData"],
        json!({"mimeType": "image/jpeg", "data": original_url})
    );
    let sent = h.mock.requests.lock().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].method, "POST");
    assert_eq!(sent[0].uri, IMAGES);
    assert_eq!(sent[1].method, "GET");
    assert_eq!(sent[1].uri, RESULT_PATH);
}

#[tokio::test]
async fn nb3_transfer_deadline_cancels_download_retry_in_both_output_modes() {
    for (config, expected_status) in [
        (json!({"output": "url"}), StatusCode::OK),
        (json!({}), StatusCode::BAD_GATEWAY),
    ] {
        let h = Harness::with_config(vec![], |cfg| {
            configure_r2(cfg);
            cfg.inline_data_url_background_fetch_total_timeout = Duration::from_secs(2);
            cfg.youzan_image_transfer_timeout = Duration::from_millis(400);
        })
        .await;
        let original_url = format!("http://{TEST_CDN_HOST}:{}{RESULT_PATH}", h.upstream_port);
        h.mock.replies.lock().await.extend([
            MockReply::json(json!({"data": [{"url": original_url}]})),
            MockReply::status(StatusCode::SERVICE_UNAVAILABLE, json!({})),
            MockReply::image("image/png", result_png()),
            MockReply::json(json!({})),
        ]);
        let response = request(&h, GEMINI, gemini(config))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status);
        let result: Value = response.json().await.unwrap();
        if expected_status == StatusCode::OK {
            assert_eq!(
                result["candidates"][0]["content"]["parts"][0]["inlineData"]["data"],
                original_url
            );
        } else {
            assert_eq!(result["error"]["stage"], "youzan_nb3_deliver");
            assert_eq!(result["error"]["kind"], "image_transfer_timeout");
        }
        let sent = h.mock.requests.lock().await;
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].method, "POST");
        assert_eq!(sent[0].uri, IMAGES);
        assert_eq!(sent[1].method, "GET");
        assert_eq!(sent[1].uri, RESULT_PATH);
    }
}

#[tokio::test]
async fn only_the_exact_host_and_model_use_youzan() {
    let h = Harness::new(vec![success(); 4]).await;
    let other = format!(
        "http://api.youzan666.vip.evil.example:{}/|test-key",
        h.upstream_port
    );
    let seedream = json!({"model": "seedream-5.5", "size": "4K", "prompt":"静物"});
    let nb3 = gemini(json!({"imageSize":"8K", "output":"url"}));
    let vip = "/v1beta/models/gemini-nano-banana-3-vip:generateContent";
    for req in [
        h.request(seedream).bearer_auth(&other),
        h.client
            .post(format!("{}{GEMINI}", h.base_url))
            .header("x-goog-api-key", &other)
            .json(&nb3),
        request(
            &h,
            IMAGES,
            json!({"model":"seedream-5.5-office", "prompt":"静物","size":"3K"}),
        ),
        request(&h, vip, nb3),
    ] {
        assert_eq!(req.send().await.unwrap().status(), StatusCode::OK);
    }
    let sent = h.mock.requests.lock().await;
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[0].body["model"], "seedream-5.5");
    assert_eq!(sent[1].uri, GEMINI);
    assert_eq!(sent[2].body["model"], "seedream-5.5-office");
    assert_eq!(sent[3].uri, vip);
}

#[tokio::test]
async fn malformed_client_requests_are_not_channel_retries() {
    let h = Harness::new(vec![]).await;
    let mut invalid_count = gemini(json!({"imageSize": "2K"}));
    invalid_count["generationConfig"]["candidateCount"] = json!(false);
    let mut invalid_modalities = gemini(json!({}));
    invalid_modalities["generationConfig"]["responseModalities"] = json!("IMAGE");
    let mut invalid_modality_item = invalid_modalities.clone();
    invalid_modality_item["generationConfig"]["responseModalities"] = json!(["IMAGE", 1]);
    let mut invalid_thinking = gemini(json!({}));
    invalid_thinking["generationConfig"]["thinkingConfig"] = json!(false);
    for req in [
        request(&h, GEMINI, invalid_count),
        request(&h, GEMINI, invalid_modalities),
        request(&h, GEMINI, invalid_modality_item),
        request(&h, GEMINI, invalid_thinking),
        request(
            &h,
            IMAGES,
            json!({"model":"seedream-5.5", "prompt":"静物", "stream":"invalid"}),
        ),
        request(
            &h,
            IMAGES,
            json!({"model":"seedream-5.5", "prompt":"静物", "n":[] }),
        ),
        request(&h, IMAGES, json!({"model":"seedream-5.5", "prompt":"   "})),
        request(&h, GEMINI, gemini(json!({"imageSize": 2048}))),
        request(
            &h,
            GEMINI,
            gemini(json!({"imageSize":"1K", "image_size":"4K"})),
        ),
    ] {
        let response = req.send().await.unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["kind"], "invalid_request");
    }
    assert!(h.mock.requests.lock().await.is_empty());
}
