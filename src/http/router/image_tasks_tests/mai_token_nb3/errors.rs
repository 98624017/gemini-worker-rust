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
