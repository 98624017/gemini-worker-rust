use super::*;

fn doudou_token(harness: &Harness, host: &str) -> String {
    format!("http://{host}:{}/v1/|dou-key", harness.upstream_port)
}

#[tokio::test]
async fn doudou_rewrites_requests_and_polls_auto_ratio_until_image_is_ready() {
    let image_url = "https://api.7887.mom/download?token=signed";
    let harness = Harness::new(vec![
        create_reply("dou_img_123"),
        MockReply::json(json!({"status": "in_progress", "progress": 100})),
        MockReply::json(json!({
            "status": "completed",
            "created_at": 1796191764,
            "data": [{"url": image_url}],
            "metadata": {"content_url": "/v1/images/img_123/content"}
        })),
    ])
    .await;
    let mut body = generation_body();
    body["aspect_ratio"] = json!("auto");
    body["prompt"] = json!("draw a glass house");
    body.as_object_mut().unwrap().remove("seed");
    let request = harness
        .request(body)
        .bearer_auth(doudou_token(&harness, "dou.7887.mom"));
    let task = tokio::spawn(async move { request.send().await.unwrap() });

    harness.wait_for_requests(1).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5) + TIMER_TICK).await;
    harness.wait_for_requests(2).await;
    assert!(!task.is_finished());
    tokio::time::advance(Duration::from_secs(5) + TIMER_TICK).await;
    harness.wait_for_requests(3).await;

    let response = task.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"], json!([{"url": proxy_url(image_url)}]));
    assert_eq!(body["created"], 1796191764);
    assert_eq!(body["usage"]["total_tokens"], 2048);

    let requests = harness.mock.requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].uri, "/v1/images/generations");
    assert_eq!(
        requests[0].body,
        json!({
            "model": "seedream-5.5",
            "prompt": "draw a glass house",
            "quality": "2K",
            "aspect_ratio": "auto",
            "images": ["https://img.example/image.png"],
            "n": 1
        })
    );
    for request in &requests[1..] {
        assert_eq!(request.method, "GET");
        assert_eq!(request.uri, "/v1/images/dou_img_123");
    }
    for request in requests.iter() {
        assert_eq!(request.headers[AUTHORIZATION], "Bearer dou-key");
    }
}

#[tokio::test]
async fn doudou_supports_synchronous_text_results_and_matches_exact_host_and_model() {
    let image = json!({"url": "https://img.example/result.png"});
    let reply = MockReply::json(json!({"data": [image]}));
    let harness = Harness::new(vec![reply.clone(), reply.clone(), reply]).await;
    let body = json!({
        "model": "seedream-5.5", "prompt": "a glass house", "size": "2K", "aspect_ratio": "auto"
    });
    for (host, request_body) in [
        ("dou.7887.mom", body.clone()),
        ("dou.7887.mom.evil.example", body),
        (
            "dou.7887.mom",
            json!({"model": "seedream-5.0-flash", "prompt": "a glass house", "size": "2K"}),
        ),
    ] {
        let response = harness
            .request(request_body)
            .bearer_auth(doudou_token(&harness, host))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body["data"],
            json!([{"url": proxy_url("https://img.example/result.png")}])
        );
    }
    let requests = harness.mock.requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].body,
        json!({
            "model": "seedream-5.5", "prompt": "a glass house",
            "quality": "2K", "aspect_ratio": "auto", "n": 1,
        })
    );
    assert_eq!(requests[1].body["size"], "2K");
    assert_eq!(requests[2].body["model"], "seedream-5.0-flash");
    assert!(
        requests[1..]
            .iter()
            .all(|r| r.body.get("quality").is_none())
    );
}

#[tokio::test]
async fn doudou_fixed_ratio_checks_r2_before_submitting_a_billable_task() {
    let harness = Harness::new(vec![]).await;
    for ratio in [None, Some("3:2"), Some("21:9")] {
        let mut body = json!({"model": "seedream-5.5", "prompt": "a glass house", "size": "2K"});
        if let Some(ratio) = ratio {
            body["aspect_ratio"] = json!(ratio);
        }
        let response = harness
            .request(body)
            .bearer_auth(doudou_token(&harness, "dou.7887.mom"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["kind"], "r2_not_configured");
    }
    assert!(harness.mock.requests.lock().await.is_empty());
}

#[tokio::test]
async fn doudou_delivery_error_returns_the_completed_task_id() {
    let harness = Harness::with_config(
        vec![MockReply::json(json!({
            "id": "dou_img_bad_source",
            "status": "completed",
            "data": [{"url": "https://api.7887.mom.example/image.png?sig=secret"}]
        }))],
        |config| {
            config.r2_endpoint = "http://127.0.0.1:1".into();
            config.r2_bucket = "test-bucket".into();
            config.r2_access_key_id = "test-access-key".into();
            config.r2_secret_access_key = "test-secret-key".into();
            config.r2_public_base_url = "https://img.example".into();
        },
    )
    .await;
    let mut body = generation_body();
    body["aspect_ratio"] = json!("3:2");
    let response = harness
        .request(body)
        .bearer_auth(doudou_token(&harness, "dou.7887.mom"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["kind"], "image_delivery_failed");
    assert_eq!(body["error"]["upstream_task_id"], "dou_img_bad_source");
    assert!(!body.to_string().contains("sig=secret"));
    assert_eq!(harness.mock.requests.lock().await.len(), 1);
}
