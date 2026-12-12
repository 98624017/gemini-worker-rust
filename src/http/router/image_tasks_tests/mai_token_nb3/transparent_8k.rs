use super::*;

async fn assert_transparent_8k_rejected(h: &Harness, body: &Value) {
    let result = response(
        request(h, GEMINI, KEY, body),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let error = &result["error"];
    assert_eq!(error["source"], "proxy");
    assert_eq!(error["stage"], "select_upstream");
    assert_eq!(error["kind"], "upstream_8k_transparent_unsupported");
}

#[tokio::test]
async fn mai_token_nb3_explicit_transparent_8k_rejects_before_any_download_or_post() {
    let h = Harness::new(vec![]).await;
    let source = inline("image/png", &cdn(&h, "/source.png"));
    for body in [
        gemini(
            json!([{"text": HANDWRITTEN}]),
            json!({"imageSize": "8K", "background": "TRANSPARENT"}),
        ),
        json!({
            "contents": [{"parts": [{"text": HANDWRITTEN}, source]}],
            "generation_config": {"image_config": {"image_size": " 8k ", "background": "TrAnSpArEnT"}}
        }),
        gemini(
            json!([source]),
            json!({"task": "UPSCALE", "imageSize": "8k", "background": "transparent"}),
        ),
    ] {
        assert_transparent_8k_rejected(&h, &body).await;
        assert!(captures(&h).await.is_empty());
    }
}

#[tokio::test]
async fn mai_token_nb3_ordinary_8k_edits_with_alpha_references_use_images() {
    let png = STANDARD.encode(alpha_png());
    let source = inline("image/png", &png);
    let result = STANDARD.encode(rgba_png([255; 3]));
    let h = Harness::new(vec![images_reply(json!([{"b64_json": result}])); 3]).await;
    for background in [None, Some("AUTO"), Some("OPAQUE")] {
        let mut config = json!({"imageSize": "8K"});
        if let Some(background) = background {
            config["background"] = json!(background);
        }
        let body = gemini(json!([{"text": TRANSPARENCY}, source]), config);
        response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_paid(&sent[0], IMAGES);
        assert_eq!(sent[0].body["resolution"], "8k");
        assert_eq!(
            sent[0].body["images"],
            json!([format!("data:image/png;base64,{png}")])
        );
        assert_eq!(
            sent[0].body.get("background").and_then(Value::as_str),
            background.map(str::to_ascii_lowercase).as_deref()
        );
    }
}

#[tokio::test]
async fn mai_token_nb3_8k_upscale_rejects_a_translucent_pixel_in_the_second_inline_input() {
    let h = Harness::new(vec![]).await;
    let opaque = inline("image/png", &STANDARD.encode(rgba_png([255; 3])));
    let translucent = inline("image/png", &STANDARD.encode(rgba_png([255, 255, 254])));
    let body = gemini(
        json!([opaque, translucent]),
        json!({"task": "UPSCALE", "imageSize": "8K"}),
    );
    assert_transparent_8k_rejected(&h, &body).await;
    assert!(captures(&h).await.is_empty());
}

#[tokio::test]
async fn mai_token_nb3_damaged_8k_upscale_input_returns_a_client_error_before_submission() {
    let h = Harness::new(vec![]).await;
    let invalid = inline("image/png", &STANDARD.encode(b"\x89PNG\r\n\x1a\n"));
    let body = gemini(
        json!([invalid]),
        json!({"task": "UPSCALE", "imageSize": "8K"}),
    );
    let result = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_REQUEST).await;
    assert_eq!(result["error"]["kind"], "invalid_image");
    assert!(captures(&h).await.is_empty());
}

#[tokio::test]
async fn mai_token_nb3_8k_upscale_downloads_once_and_only_posts_the_opaque_rgba_png() {
    let opaque_bytes = rgba_png([255; 3]);
    let opaque = inline("image/png", &STANDARD.encode(&opaque_bytes));
    let h = Harness::new(vec![
        MockReply::image("image/jpeg", rgba_png([255, 255, 254])),
        MockReply::image("image/jpeg", opaque_bytes),
        native_reply(&json!([opaque])),
    ])
    .await;
    let upscale = |path: &str| {
        gemini(
            json!([inline("image/jpeg", &cdn(&h, path))]),
            json!({"task": "UPSCALE", "imageSize": "8K", "background": "OPAQUE"}),
        )
    };
    assert_transparent_8k_rejected(&h, &upscale("/source-a.jpg")).await;
    let sent = captures(&h).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "GET");
    assert_eq!(sent[0].uri, "/source-a.jpg");
    assert_no_channel_key(&sent[0]);

    let result = response(
        request(&h, GEMINI, KEY, &upscale("/source-b.jpg")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(result_parts(&result), std::slice::from_ref(&opaque));
    let sent = captures(&h).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].method, "GET");
    assert_eq!(sent[0].uri, "/source-b.jpg");
    assert_no_channel_key(&sent[0]);
    assert_paid(&sent[1], GEMINI);
    assert_pure_upscale(&sent[1].body, "8K", &[opaque]);
}
