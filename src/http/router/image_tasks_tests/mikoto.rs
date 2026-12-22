use super::*;

fn custom_body(size: &str) -> Value {
    json!({"model": "seedream-5.5-office-size", "prompt": "  全景长图  ", "size": size})
}

fn token(h: &Harness, host: &str) -> String {
    format!("http://{host}:{}/v1/|mikoto-key", h.upstream_port)
}

#[tokio::test]
async fn custom_pixels_submit_once_and_poll_the_same_channel() {
    let image = "https://oss.mikoto.vip/i/example.png";
    let h = Harness::new(vec![
        MockReply::status(
            StatusCode::ACCEPTED,
            json!({
                "task_id": "imgtask_123", "status": "processing",
                "poll_url": "https://other.example/ignore"
            }),
        ),
        MockReply::json(json!({"status": "processing"})),
        MockReply::json(json!({
            "status": "completed", "created_at": 100,
            "result": {"created": 123, "data": [{"url": image}]}
        })),
    ])
    .await;
    let mut body = custom_body("750x8000");
    body["model"] = json!("seedream-5.5-c");
    let references = vec!["https://img.example/source.jpg"; 6];
    body["image"] = json!(references);
    let request = h.request(body).bearer_auth(token(&h, "api.mikoto.vip"));
    let task = tokio::spawn(async move { request.send().await.unwrap() });
    h.wait_for_requests(1).await;
    tokio::time::pause();
    for count in 2..=3 {
        tokio::time::advance(Duration::from_secs(5) + TIMER_TICK).await;
        h.wait_for_requests(count).await;
    }
    let response = task.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["created"], 123);
    assert_eq!(body["data"], json!([{"url": proxy_url(image)}]));
    let requests = h.mock.requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].uri, "/v1/images/generations/async");
    assert_eq!(
        requests[0].body,
        json!({
            "model": "seedream-5.5-c", "prompt": "全景长图", "size": "750x8000",
            "response_format": "url", "n": 1, "watermark": false, "image": references
        })
    );
    for request in requests.iter() {
        assert_eq!(request.headers[AUTHORIZATION], "Bearer mikoto-key");
    }
    for request in &requests[1..] {
        assert_eq!(request.method, "GET");
        assert_eq!(request.uri, "/v1/images/tasks/imgtask_123");
    }
}

#[tokio::test]
async fn forwards_newapi_model_and_converts_all_client_2k_ratios_to_pixels() {
    let cases = [
        ("seedream-5.5-b", "1:1", "2048x2048"),
        ("seedream-5.5-b", "3:4", "1728x2304"),
        ("seedream-5.5-c", "16:9", "2560x1440"),
        ("seedream-5.5-d", "4:3", "2304x1728"),
        ("seedream-5.5-preview-v2", "9:16", "1440x2560"),
        ("seedream-5.5-b", "2:3", "1664x2496"),
        ("seedream-5.5-b", "3:2", "2496x1664"),
        ("seedream-5.5-b", "21:9", "3024x1296"),
    ];
    let reply = MockReply::json(json!({"data": [{"url": "https://oss.mikoto.vip/i/res.png"}]}));
    let h = Harness::new(vec![reply; cases.len()]).await;
    for (model, ratio, size) in cases {
        let mut body = json!({
            "model": model, "prompt": format!("产品摄影,{ratio}"), "n": 1,
            "size": "2K", "aspect_ratio": ratio, "watermark": false, "response_format": "url"
        });
        if ratio == "16:9" {
            body["image"] = json!(["https://img.example/reference.png"]);
        }
        let response = h
            .request(body.clone())
            .bearer_auth(token(&h, "api.mikoto.vip"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let requests = h.mock.requests.lock().await;
        let request = requests.last().unwrap();
        assert_eq!(request.uri, "/v1/images/generations/async");
        body.as_object_mut().unwrap().remove("aspect_ratio");
        body["size"] = json!(size);
        assert_eq!(request.body, body);
    }
    assert_eq!(h.mock.requests.lock().await.len(), cases.len());
}

#[tokio::test]
async fn plain_model_checks_storage_before_billing_but_b_keeps_its_url() {
    let image = "https://oss.mikoto.vip/i/long.png";
    let h = Harness::new(vec![MockReply::json(json!({"data": [{"url":image}]}))]).await;
    for body in [
        json!({"model": "seedream-5.5", "prompt":"p", "size":"2K", "aspect_ratio":"16:9"}),
        json!({"model": "seedream-5.5", "prompt":"p", "size":"8192x512"}),
    ] {
        let response = h
            .request(body)
            .bearer_auth(token(&h, "api.mikoto.vip"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let error = response.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["stage"], "mikoto_validate_delivery");
        assert_eq!(error["error"]["kind"], "r2_not_configured");
    }
    assert!(h.mock.requests.lock().await.is_empty());
    let response = h
        .request(json!({"model":"seedream-5.5-b","prompt":"p","size":"8192x512"}))
        .bearer_auth(token(&h, "api.mikoto.vip"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["data"][0]["url"],
        proxy_url(image)
    );
}

#[tokio::test]
async fn plain_model_rejects_untrusted_assets_and_keeps_the_task_id() {
    let h = Harness::with_config(
        vec![MockReply::json(json!({
            "task_id":"imgtask_done", "status":"completed",
            "result":{"data":[{"url":"https://oss.mikoto.vip.example/i/a.png?sig=secret"}]}
        }))],
        |config| {
            config.r2_endpoint = "http://127.0.0.1:1".into();
            config.r2_bucket = "test-bucket".into();
            config.r2_access_key_id = "test-key".into();
            config.r2_secret_access_key = "test-secret".into();
            config.r2_public_base_url = "https://img.example".into();
        },
    )
    .await;
    let response = h
        .request(json!({"model":"seedream-5.5","prompt":"p","size":"750x8000"}))
        .bearer_auth(token(&h, "api.mikoto.vip"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["kind"], "image_delivery_failed");
    assert_eq!(body["error"]["stage"], "mikoto_fetch_result");
    assert_eq!(body["error"]["upstream_task_id"], "imgtask_done");
    assert!(!body.to_string().contains("sig=secret"));
    let requests = h.mock.requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["size"], "750x8000");
    assert_eq!(requests[0].body["model"], "seedream-5.5");
}

#[tokio::test]
async fn distinguishes_native_ratio_only_from_2k_without_a_ratio() {
    let reply = MockReply::json(json!({"data": [{"url": "https://oss.mikoto.vip/i/res.png"}]}));
    let h = Harness::new(vec![reply; 2]).await;
    let model = "seedream-5.5-c";
    for body in [
        json!({"model": model, "prompt": "p", "aspect_ratio": "16:1"}),
        json!({"model": model, "prompt": "p", "size": "2k"}),
    ] {
        let response = h
            .request(body)
            .bearer_auth(token(&h, "api.mikoto.vip"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let requests = h.mock.requests.lock().await;
    assert_eq!(requests[0].uri, "/v1/images/generations");
    assert_eq!(requests[0].body["aspect_ratio"], "16:1");
    assert!(requests[0].body.get("size").is_none());
    assert_eq!(requests[1].uri, "/v1/images/generations/async");
    assert_eq!(requests[1].body["size"], "2048x2048");
}

#[tokio::test]
async fn rejects_invalid_requests_before_submission() {
    let h = Harness::new(vec![]).await;
    let mut invalid = [
        "2K",
        "16:9",
        "0x2048",
        "8193x512",
        "512x8192x1",
        "8192x511",
        "1279x720",
        "2881x2880",
        "3072x3072",
    ]
    .map(custom_body)
    .to_vec();
    invalid.push(json!({"model": "seedream-5.5-office-size", "prompt": "p"}));
    for (field, value) in [
        ("n", json!(2)),
        ("prompt", json!("中".repeat(5001))),
        ("aspect_ratio", json!("1:1")),
        ("resolution", json!("2K")),
        ("image", json!(vec!["https://img.example/reference.png"; 7])),
        ("image", json!(["file:///abc.png"])),
        ("watermark", json!("true")),
        ("stream", json!(true)),
    ] {
        let mut body = custom_body("2048x2048");
        body[field] = value;
        invalid.push(body);
    }
    for (model, size, ratio) in [
        ("seedream-5.5-office-size", "2K", "1:1"),
        ("seedream-5.5", "2K", "9:21"),
        ("seedream-5.5-c", "2K", "auto"),
        ("seedream-5.5-d", "3K", "1:1"),
        ("seedream-5.5-b", "750x8000", "3:4"),
    ] {
        invalid.push(json!({"model": model, "prompt": "p", "size": size, "aspect_ratio": ratio}));
    }
    for body in invalid {
        let response = h
            .request(body)
            .bearer_auth(token(&h, "api.mikoto.vip"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(h.mock.requests.lock().await.is_empty());
}

#[tokio::test]
async fn custom_pixels_require_both_host_and_model_and_allow_inclusive_limits() {
    let url = "https://oss.mikoto.vip/i/example.png";
    let reply = MockReply::json(json!({"data": [{"url": url}]}));
    let sizes = ["1280x720", "2880x2880", "8192x512", "512x8192"];
    let transparent = [
        ("api.mikoto.vip.evil.example", "seedream-5.5-office-size"),
        ("api.mikoto.vip.evil.example", "seedream-5.5-c"),
        ("api.mikoto.vip", "seedream-5.5-office"),
        ("api.mikoto.vip", "seedream-5.50"),
        ("api.mikoto.vip", "seedream-5.0-pro"),
    ];
    let h = Harness::new(vec![reply; sizes.len() + transparent.len()]).await;
    for size in sizes {
        let response = h
            .request(custom_body(size))
            .bearer_auth(token(&h, "api.mikoto.vip"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    for (host, model) in transparent {
        let mut body = custom_body("2048x2048");
        body["model"] = json!(model);
        let response = h
            .request(body)
            .bearer_auth(token(&h, host))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let requests = h.mock.requests.lock().await;
    for (request, size) in requests.iter().zip(sizes) {
        assert_eq!(request.uri, "/v1/images/generations/async");
        assert_eq!(request.body["model"], "seedream-5.5-office-size");
        assert_eq!(request.body["size"], size);
        assert!(request.body.get("image").is_none());
    }
    for (request, (_, model)) in requests[sizes.len()..].iter().zip(transparent) {
        assert_eq!(request.uri, "/v1/images/generations");
        assert_eq!(request.body["model"], model);
    }
}

#[tokio::test]
async fn failed_or_malformed_response_never_resubmits_or_polls_an_unsafe_id() {
    let h = Harness::new(vec![
        MockReply::json(json!({"status": "processing", "task_id": "../other"})),
        MockReply::json(json!({"status": "completed", "image_url": "file:///secret"})),
        MockReply::json(json!({
            "status": "failed", "id": "imgtask_failed", "http_status": 400,
            "error": {"message": "invalid size for mikoto-key"}
        })),
        MockReply::json(json!({
            "status": "completed", "image_url": "https://oss.mikoto.vip/i/res.png"
        })),
    ])
    .await;
    for kind in [
        "invalid_task_response",
        "invalid_task_response",
        "upstream_task_failed",
    ] {
        let response = h
            .request(custom_body("2048x2048"))
            .bearer_auth(token(&h, "api.mikoto.vip"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["kind"], kind);
        assert!(!body.to_string().contains("mikoto-key"));
        if kind == "upstream_task_failed" {
            assert_eq!(body["error"]["upstream_task_id"], "imgtask_failed");
        }
    }
    let response = h
        .request(custom_body("2048x2048"))
        .bearer_auth(token(&h, "api.mikoto.vip"))
        .send()
        .await
        .unwrap();
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["data"][0]["url"],
        proxy_url("https://oss.mikoto.vip/i/res.png")
    );
    assert_eq!(h.mock.requests.lock().await.len(), 4);
}
