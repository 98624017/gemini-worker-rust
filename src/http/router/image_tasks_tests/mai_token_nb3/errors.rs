use super::*;

async fn latest_log(h: &Harness) -> Value {
    let mut logs = response(
        h.client
            .get(format!("{}/admin/api/logs", h.base_url))
            .basic_auth("user", Some("admin-test")),
        StatusCode::OK,
    )
    .await;
    logs["items"][0].take()
}

#[tokio::test]
async fn only_upstream_errors_set_admin_upstream_status() {
    let h = Harness::new(vec![
        images_reply(json!([{"url": "https://images.test/image.png"}])),
        images_reply(json!([])),
        MockReply::status(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error": {"message":"busy"}}),
        ),
    ])
    .await;
    let body = gemini(json!([{"text": HANDWRITTEN}]), json!({"output": "url"}));
    for (status, source, upstream_status) in [
        (StatusCode::OK, "", 0),
        (StatusCode::BAD_GATEWAY, "proxy", 0),
        (StatusCode::TOO_MANY_REQUESTS, "upstream", 429),
    ] {
        response(request(&h, GEMINI, KEY, &body), status).await;
        let log = latest_log(&h).await;
        assert_eq!(log["errorSource"], source);
        assert_eq!(log["upstreamStatusCode"], upstream_status);
        assert_eq!(
            log["upstreamErrorBody"].as_str().unwrap().is_empty(),
            upstream_status == 0
        );
    }
}

#[tokio::test]
async fn missing_request_image_reports_its_position_and_action_with_and_without_cache() {
    for cache in [false, true] {
        let h = Harness::with_config(
            vec![MockReply::status(StatusCode::NOT_FOUND, json!({}))],
            |cfg| {
                if cache {
                    cfg.inline_data_url_memory_cache_max_bytes = 1024;
                    cfg.inline_data_url_background_fetch_total_timeout = Duration::from_secs(2);
                }
            },
        )
        .await;
        let path = "/v1beta/models/demo:generateContent";
        let first = inline("image/png", &STANDARD.encode(alpha_png()));
        let missing = inline("image/png", &cdn(&h, "/missing.png?signature=private"));
        let parts = json!([{"text":"draw"}, first, missing, missing]);
        let body = gemini(parts, json!({"output":"url"}));
        let result = response(request(&h, path, KEY, &body), StatusCode::BAD_GATEWAY).await;
        assert_eq!(
            result["error"],
            json!({
                "code": 502, "source": "proxy", "stage": "fetch_request_image",
                "kind": "image_not_found",
                "message": "第 2 张参考图不存在或链接已失效（HTTP 404），请重新上传图片后再试"
            })
        );
        let log = latest_log(&h).await;
        assert_eq!(log["errorKind"], "image_not_found");
        assert_eq!(log["upstreamStatusCode"], 0);
        let detail = log["errorDetail"].as_str().unwrap();
        assert!(detail.contains("404") && !detail.contains("signature"));
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "GET");
    }
}

#[tokio::test]
async fn openai_edits_report_the_missing_reference_before_sending_the_form() {
    let h = Harness::with_config(
        vec![
            MockReply::image("image/png", alpha_png()),
            MockReply::status(StatusCode::NOT_FOUND, json!({})),
        ],
        |cfg| {
            cfg.openai_image_edits_upstream_domains = vec!["other.example".to_string()];
            cfg.inline_data_url_memory_cache_max_bytes = 1024;
            cfg.inline_data_url_background_fetch_total_timeout = Duration::from_secs(3);
        },
    )
    .await;
    let body = json!({"model":"gpt-image-1", "prompt":"draw", "image":[cdn(&h, "/first.png"), cdn(&h, "/second.png?signature=private")]});
    let token = format!("http://other.example:{}|edits-key", h.upstream_port);
    let result = response(h.request(body).bearer_auth(token), StatusCode::BAD_GATEWAY).await;
    assert_eq!(result["error"]["stage"], "fetch_request_image");
    assert_eq!(result["error"]["kind"], "image_not_found");
    assert_eq!(
        result["error"]["message"],
        "第 2 张参考图不存在或链接已失效（HTTP 404），请重新上传图片后再试"
    );
    let log = latest_log(&h).await;
    assert_eq!(log["errorKind"], "image_not_found");
    assert!(!log["errorDetail"].as_str().unwrap().contains("signature"));
    let sent = captures(&h).await;
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|request| request.method == "GET"));
}

#[tokio::test]
async fn audio_urls_do_not_shift_image_numbers() {
    let h = Harness::new(vec![MockReply::image("audio/wav", vec![0])]).await;
    let audio = inline("audio/wav", &cdn(&h, "/clip.wav"));
    let image = inline("image/png", "http://");
    let body = gemini(json!([audio, image]), json!({}));
    let result = response(
        request(&h, "/v1beta/models/demo:generateContent", KEY, &body),
        StatusCode::BAD_GATEWAY,
    )
    .await;
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("第 1 张参考图")
    );
}

#[tokio::test]
async fn background_wait_timing_stays_in_admin_details() {
    let stalled = MockReply {
        status: StatusCode::OK,
        content_type: "image/png",
        body: None,
    };
    let h = Harness::with_config(vec![stalled], |cfg| {
        cfg.inline_data_url_background_fetch_wait_timeout = Duration::from_millis(80);
        cfg.inline_data_url_background_fetch_total_timeout = Duration::from_secs(3);
    })
    .await;
    let image = inline("image/png", &cdn(&h, "/slow.png?signature=private"));
    let body = gemini(json!([image]), json!({}));
    let result = response(
        request(&h, "/v1beta/models/demo:generateContent", KEY, &body),
        StatusCode::BAD_GATEWAY,
    )
    .await;
    assert_eq!(result["error"]["kind"], "image_download_timeout");
    assert_eq!(
        result["error"]["message"],
        "第 1 张参考图下载超时，请稍后重试"
    );
    let log = latest_log(&h).await;
    let detail = log["errorDetail"].as_str().unwrap();
    assert!(
        detail.contains("后台") && detail.contains("wait=80ms total=3s"),
        "{detail}"
    );
    assert!(!detail.contains("signature"));
}

#[tokio::test]
async fn cached_network_error_keeps_the_cause_without_the_signed_url() {
    let h = Harness::with_config(vec![], |cfg| {
        cfg.inline_data_url_background_fetch_total_timeout = Duration::from_secs(5);
    })
    .await;
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://{TEST_CDN_HOST}:{port}/secret.png?signature=private");
    let body = gemini(json!([inline("image/png", &url)]), json!({}));
    let result = response(
        request(&h, "/v1beta/models/demo:generateContent", KEY, &body),
        StatusCode::BAD_GATEWAY,
    )
    .await;
    assert_eq!(result["error"]["kind"], "image_download_failed");
    assert!(!result.to_string().contains("secret.png"));
    let log = latest_log(&h).await;
    let detail = log["errorDetail"].as_str().unwrap();
    assert!(detail.contains("connection_refused"), "{detail}");
    assert!(!detail.contains("signature") && !detail.contains("secret.png"));
}

#[tokio::test]
async fn request_image_failures_suggest_an_action_for_the_cause() {
    for (status, kind, advice) in [
        (StatusCode::GONE, "image_not_found", "重新上传图片"),
        (StatusCode::FORBIDDEN, "image_access_denied", "访问权限"),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "image_rate_limited",
            "稍后重试",
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "image_service_unavailable",
            "稍后重试",
        ),
        (
            StatusCode::GATEWAY_TIMEOUT,
            "image_download_timeout",
            "稍后重试",
        ),
    ] {
        let h = Harness::new(vec![MockReply::status(status, json!({}))]).await;
        let image = inline("image/png", &cdn(&h, "/reference.png"));
        let body = gemini(json!([image]), json!({}));
        let path = "/v1beta/models/demo:generateContent";
        let result = response(request(&h, path, KEY, &body), StatusCode::BAD_GATEWAY).await;
        assert_eq!(result["error"]["kind"], kind);
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains(advice) && message.contains(&status.as_u16().to_string()));
    }
}

#[tokio::test]
async fn invalid_and_oversized_request_images_explain_how_to_fix_the_input() {
    let oversized = vec![0; crate::image_io::REQUEST_MAX_IMAGE_BYTES + 1];
    let h = Harness::new(vec![MockReply::image("image/png", oversized)]).await;
    let path = "/v1beta/models/demo:generateContent";
    for (url, kind, advice) in [
        ("http://".to_string(), "image_url_invalid", "公开访问"),
        (
            cdn(&h, "/large.png"),
            "image_too_large",
            "20 MiB，请压缩图片后重新上传",
        ),
    ] {
        let body = gemini(json!([inline("image/png", &url)]), json!({}));
        let result = response(request(&h, path, KEY, &body), StatusCode::BAD_GATEWAY).await;
        assert_eq!(result["error"]["kind"], kind);
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(advice)
        );
    }
    assert_eq!(captures(&h).await.len(), 1);
}

#[tokio::test]
async fn missing_upscale_reference_is_a_download_failure_with_and_without_cache() {
    for cache in [false, true] {
        let h = Harness::with_config(
            vec![MockReply::status(StatusCode::NOT_FOUND, json!({}))],
            |cfg| {
                if cache {
                    cfg.inline_data_url_memory_cache_max_bytes = 1024;
                    cfg.inline_data_url_background_fetch_total_timeout = Duration::from_secs(2);
                }
            },
        )
        .await;
        let image = inline("image/png", &cdn(&h, "/missing.png?signature=private"));
        let body = gemini(json!([image]), json!({"task":"UPSCALE","imageSize":"2K"}));
        let result = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_GATEWAY).await;
        assert_eq!(result["error"]["source"], "proxy");
        assert_eq!(result["error"]["stage"], "fetch_request_image");
        assert_eq!(result["error"]["kind"], "image_download_failed");
        let log = latest_log(&h).await;
        assert_eq!(log["errorKind"], "image_download_failed");
        assert!(!log["errorDetail"].as_str().unwrap().contains("signature"));
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "GET");
        assert_no_channel_key(&sent[0]);
    }
}

#[tokio::test]
async fn stalled_body_is_a_read_timeout_for_both_nb3_routes() {
    let stalled = MockReply {
        status: StatusCode::OK,
        content_type: "application/json",
        body: None,
    };
    let h = Harness::with_config(vec![stalled; 2], |cfg| {
        cfg.upstream_timeout = Duration::from_millis(300);
    })
    .await;
    let image = inline("image/png", &STANDARD.encode(alpha_png()));
    for (config, path) in [
        (json!({"imageSize": "2K"}), IMAGES),
        (json!({"imageSize": "2K", "task": "UPSCALE"}), GEMINI),
    ] {
        let body = gemini(json!([{"text": HANDWRITTEN}, image]), config);
        let result = response(
            request(&h, GEMINI, KEY, &body).timeout(Duration::from_secs(3)),
            StatusCode::BAD_GATEWAY,
        )
        .await;
        assert_eq!(result["error"]["stage"], "read_upstream_body");
        assert_eq!(result["error"]["kind"], "upstream_timeout");
        assert_eq!(latest_log(&h).await["errorKind"], "upstream_timeout");
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_paid(&sent[0], path);
    }
}
