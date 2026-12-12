use super::*;

#[tokio::test]
async fn downloaded_gif_and_inline_webp_use_their_actual_mime_types() {
    let gif = encode(DynamicImage::new_rgba8(4, 4), ImageFormat::Gif);
    let webp = encode(DynamicImage::new_rgb8(4, 4), ImageFormat::WebP);
    let expected = [
        inline("image/gif", &STANDARD.encode(&gif)),
        inline("image/webp", &STANDARD.encode(&webp)),
    ];
    let h = Harness::new(vec![
        MockReply::image("image/jpeg", gif),
        native_reply(&json!(expected)),
    ])
    .await;
    let body = gemini(
        json!([
            inline("image/jpeg", &cdn(&h, "/source.jpg")),
            inline("image/png", &STANDARD.encode(webp)),
        ]),
        json!({"task": "UPSCALE", "imageSize": "4K"}),
    );
    response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
    let sent = captures(&h).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].method, "GET");
    assert_paid(&sent[1], GEMINI);
    assert_pure_upscale(&sent[1].body, "4K", &expected);
}

#[tokio::test]
async fn every_upscale_size_rejects_truncated_bytes_before_the_paid_post() {
    let mut png = encode(DynamicImage::new_rgb8(16, 16), ImageFormat::Png);
    png.truncate(png.len() - 16);
    for size in ["2K", "4K", "8K"] {
        let h = Harness::new(vec![MockReply::image("image/png", png.clone())]).await;
        for bytes in [
            b"\x89PNG\r\n\x1a\n".as_slice(),
            b"\xff\xd8\xff",
            b"RIFF\x00\x00\x00\x00WEBP",
            b"GIF89a",
        ] {
            let part = inline("image/png", &STANDARD.encode(bytes));
            let body = gemini(json!([part]), json!({"task":"UPSCALE", "imageSize":size}));
            let result = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_REQUEST).await;
            assert_eq!(result["error"]["kind"], "invalid_image");
            assert!(captures(&h).await.is_empty());
        }
        let valid = inline("image/png", &STANDARD.encode(rgba_png([255; 3])));
        let url = inline("image/png", &cdn(&h, "/truncated.png"));
        let body = gemini(
            json!([valid, url]),
            json!({"task":"UPSCALE", "imageSize":size}),
        );
        let result = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_REQUEST).await;
        assert_eq!(result["error"]["kind"], "invalid_image");
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "GET");
    }
}

#[tokio::test]
async fn conflicting_sizes_fail_before_download_but_equivalent_aliases_are_accepted() {
    let h = Harness::new(vec![images_reply(
        json!([{"url": "https://images.test/result.png"}]),
    )])
    .await;
    let parts = json!([{"text": HANDWRITTEN}, inline("image/png", &cdn(&h, "/ref.png"))]);
    for config in [
        json!({"imageSize": "8K", "image_size": "2K"}),
        json!({"imageSize": "2K", "image_size": "8K", "background": "TRANSPARENT"}),
        json!({"task": "UPSCALE", "imageSize": "4K", "image_size": "2K"}),
    ] {
        let mut body = gemini(parts.clone(), config);
        body["output"] = json!("url");
        let error = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_REQUEST).await;
        assert_eq!(error["error"]["stage"], "validate_request");
        assert!(captures(&h).await.is_empty());
    }
    let body = gemini(
        parts,
        json!({"imageSize": "2K", "image_size": " 2k ", "output": "url"}),
    );
    response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
    let sent = captures(&h).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["resolution"], "2k");
}

#[tokio::test]
async fn upscale_limits_url_and_mixed_references_before_fetching() {
    let h = Harness::new(vec![]).await;
    let url = inline("image/png", &cdn(&h, "/source.png"));
    let png = inline("image/png", &STANDARD.encode(alpha_png()));
    let config = json!({"task":"UPSCALE", "imageSize":"2K"});
    for last in [&url, &png] {
        let mut parts = vec![url.clone(); 10];
        parts.push(last.clone());
        let body = gemini(Value::Array(parts), config.clone());
        let error = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_REQUEST).await;
        assert_eq!(error["error"]["stage"], "validate_request");
        assert_eq!(error["error"]["message"], "高清放大最多支持 10 张图片");
        assert!(captures(&h).await.is_empty());
    }
    let expected = vec![png; 10];
    h.mock.replies.lock().await.extend([
        MockReply::image("image/png", alpha_png()),
        native_reply(&json!(expected)),
    ]);
    let body = gemini(Value::Array(vec![url; 10]), config);
    response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
    let sent = captures(&h).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].method, "GET");
    assert_paid(&sent[1], GEMINI);
    assert_pure_upscale(&sent[1].body, "2K", &expected);
}

#[tokio::test]
async fn eligible_8k_upscale_removes_prompts_without_changing_the_paid_request() {
    let images = [(3072, 2048), (2048, 3072)].map(|(w, h)| {
        let bytes = encode(DynamicImage::new_luma8(w, h), ImageFormat::Png);
        inline("image/png", &STANDARD.encode(bytes))
    });
    let variants = upscale_contents(&images[0], &images[1]);
    let h = Harness::new(vec![native_reply(&json!(images)); variants.len()]).await;
    let mut control = None;
    for (index, contents) in variants.into_iter().enumerate() {
        let mut body = json!({
            "contents": contents,
            "generationConfig": {"imageConfig": {
                "task": "UPSCALE", "imageSize": "8K", "aspectRatio": "1:1", "output": "base64"
            }}
        });
        if index == 3 {
            body["systemInstruction"] = json!({"parts": [{"text": "system-only instruction"}]});
        }
        let result = response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
        assert_eq!(result_parts(&result), &images);
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_paid(&sent[0], GEMINI);
        if let Some(control) = &control {
            assert_eq!(&sent[0].body, control);
        } else {
            assert_pure_upscale(&sent[0].body, "8K", &images);
            control = Some(sent[0].body.clone());
        }
    }
}
