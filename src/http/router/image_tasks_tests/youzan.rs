use super::*;

const GEMINI: &str = "/v1beta/models/gemini-nano-banana-3:generateContent";
const IMAGES: &str = "/v1/images/generations";
const URL: &str = "https://cdn.example/output.png?sig=a%2Bb&expires=123";
const KEY: &str = "selected-youzan-key";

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

fn assert_submit(sent: &CapturedRequest, expected: Value) {
    assert_eq!(sent.method, "POST");
    assert_eq!(sent.uri, IMAGES);
    assert_eq!(sent.headers[AUTHORIZATION], format!("Bearer {KEY}"));
    assert!(!sent.headers.contains_key("x-goog-api-key"));
    assert_eq!(sent.body, expected);
}

#[tokio::test]
async fn seedream_rewrites_client_request_and_returns_openai_url() {
    let h = Harness::new(vec![success()]).await;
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
    assert_eq!(result["data"], json!([{"url": proxy_url(URL)}]), "{result}");
    assert_eq!(result["created"], 123);
    assert_eq!(result["usage"]["total_tokens"], 2048);
    let sent = h.mock.requests.lock().await;
    assert_eq!(sent.len(), 1);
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
    let h = Harness::with_config(vec![], |cfg| cfg.proxy_special_upstream_urls = false).await;
    let url = format!(
        "http://{TEST_CDN_HOST}:{}/output.png?sig=a%2Bb",
        h.upstream_port
    );
    h.mock
        .replies
        .lock()
        .await
        .extend(vec![MockReply::json(json!({"data": [{"url": url}]})); 3]);
    let refs = ["https://img.example/2.png", "https://img.example/1.png"];
    for (size, generation_key, image_key) in [
        ("1K", "generationConfig", "imageConfig"),
        ("2K", "generationConfig", "image_config"),
        ("4K", "generation_config", "imageConfig"),
    ] {
        let mut body = json!({
            "contents": [{"role": "user", "parts": [{"text": "产品摄影"}]}],
            (generation_key): {"responseModalities": ["IMAGE"],
                (image_key): {"imageSize": size, "aspectRatio": "4:5", "output": "url"}}
        });
        let mut outbound = json!({
            "model": "o-nano-banana-3", "prompt": "产品摄影", "n": 1,
            "quality": size, "aspectRatio": "4:5", "response_format": "url"
        });
        if size == "4K" {
            let parts = body["contents"][0]["parts"].as_array_mut().unwrap();
            for url in refs {
                parts.push(json!({"inlineData": {"mimeType": "image/png", "data": url}}));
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
        assert_eq!(
            candidate["content"]["parts"][0]["inlineData"],
            json!({"mimeType": "image/png", "data": url})
        );
        assert!(result["usageMetadata"]["totalTokenCount"].as_u64().unwrap() > 0);
        let sent = std::mem::take(&mut *h.mock.requests.lock().await);
        assert_eq!(sent.len(), 1);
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
    let h = Harness::new(vec![success(); 4]).await;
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
        let response = request(&h, path, body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let sent = std::mem::take(&mut *h.mock.requests.lock().await);
        assert_eq!(sent.len(), 1);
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
    let h = Harness::new(vec![success(); 2]).await;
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
                assert_eq!(req.send().await.unwrap().status(), StatusCode::OK);
                let sent = std::mem::take(&mut *h.mock.requests.lock().await);
                assert_eq!(sent.len(), 1);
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
        json!({"thinkingConfig": {"thinkingLevel": "HIGH"}}),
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
    let h = Harness::new(vec![
        MockReply::json(json!({"data": [{"url": "file:///untrusted.png"}]})),
        MockReply::json(json!({"data": [{"url": URL}, {"url": URL}]})),
        MockReply::status(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error":{"message": format!("busy {KEY}")}}),
        ),
    ])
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
    for req in [
        request(&h, GEMINI, invalid_count),
        request(&h, GEMINI, invalid_modalities),
        request(&h, GEMINI, invalid_modality_item),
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
