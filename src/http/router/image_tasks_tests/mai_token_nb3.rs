use super::*;
use base64::engine::general_purpose::STANDARD;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use std::io::Cursor;

mod errors;
mod input_validation;
mod transparent_8k;

const MODEL: &str = "gemini-nano-banana-3";
const GEMINI: &str = "/v1beta/models/gemini-nano-banana-3:generateContent";
const IMAGES: &str = "/v1/images/generations";
const KEY: &str = "nb3-selected-key";
const HANDWRITTEN: &str = "只保留蓝色车身，换成旧式轮胎。";
const TRANSPARENCY: &str = "背景透明，保留半透明边缘。";

fn encode(image: DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

fn rgba_png(alpha: [u8; 3]) -> Vec<u8> {
    let pixels = RgbaImage::from_fn(3, 1, |x, _| Rgba([20, 60, 90, alpha[x as usize]]));
    encode(DynamicImage::ImageRgba8(pixels), ImageFormat::Png)
}

fn alpha_png() -> Vec<u8> {
    rgba_png([0, 127, 255])
}

fn assert_alpha_png(bytes: &[u8]) {
    let pixels = image::load_from_memory_with_format(bytes, ImageFormat::Png)
        .unwrap()
        .to_rgba8();
    assert!(pixels.pixels().any(|p| p[3] == 0));
    assert!(pixels.pixels().any(|p| (1..255).contains(&p[3])));
}

fn inline(mime: &str, data: &str) -> Value {
    json!({"inlineData": {"mimeType": mime, "data": data}})
}

fn gemini(parts: Value, image_config: Value) -> Value {
    json!({
        "contents": [{"role": "user", "parts": parts}],
        "generationConfig": {"responseModalities": ["IMAGE"], "imageConfig": image_config}
    })
}

fn native_reply(parts: &Value) -> MockReply {
    MockReply::json(json!({
        "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 8, "totalTokenCount": 13}
    }))
}

fn images_reply(data: Value) -> MockReply {
    MockReply::json(json!({"data": data}))
}

fn request(h: &Harness, path: &str, key: &str, body: &Value) -> reqwest::RequestBuilder {
    h.client
        .post(format!("{}{path}", h.base_url))
        .header("x-goog-api-key", key)
        .json(body)
}

async fn response(request: reqwest::RequestBuilder, expected: StatusCode) -> Value {
    let res = request.send().await.unwrap();
    let status = res.status();
    let body: Value = res.json().await.unwrap();
    assert_eq!(status, expected, "{body}");
    body
}

async fn captures(h: &Harness) -> Vec<CapturedRequest> {
    std::mem::take(&mut *h.mock.requests.lock().await)
}

fn assert_paid(request: &CapturedRequest, path: &str) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.uri, path);
    assert_eq!(request.headers[AUTHORIZATION], format!("Bearer {KEY}"));
}

fn assert_no_channel_key(request: &CapturedRequest) {
    assert!(!request.headers.contains_key(AUTHORIZATION));
    assert!(!request.headers.contains_key("x-goog-api-key"));
}

fn cdn(h: &Harness, path: &str) -> String {
    format!("http://{TEST_CDN_HOST}:{}{path}", h.upstream_port)
}

fn result_parts(body: &Value) -> &[Value] {
    body["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap()
}

#[tokio::test]
async fn mai_token_nb3_transparent_4k_uses_images_and_delivers_a_fetchable_url() {
    let h = Harness::with_config(vec![], |config| config.proxy_special_upstream_urls = false).await;
    let url = cdn(&h, "/render-4k.png?signature=a%2Bb");
    h.mock.replies.lock().await.extend([
        MockReply::json(json!({
            "data": [{"url": url}],
            "usage": {"input_tokens": 17, "output_tokens": 5, "total_tokens": 22}
        })),
        MockReply::image("image/png", alpha_png()),
    ]);
    let body = gemini(
        json!([{"text": HANDWRITTEN}, {"text": TRANSPARENCY}]),
        json!({"imageSize": "4K", "aspectRatio": "16:9", "background": "TRANSPARENT", "output": "url"}),
    );
    let result = response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
    assert_eq!(result_parts(&result), &[inline("image/png", &url)]);
    let usage = &result["usageMetadata"];
    assert_eq!(usage["promptTokenCount"], 17);
    assert_eq!(usage["candidatesTokenCount"], 5);
    assert_eq!(usage["totalTokenCount"], 22);

    let sent = captures(&h).await;
    assert_eq!(sent.len(), 1);
    assert_paid(&sent[0], IMAGES);
    let outbound = &sent[0].body;
    let prompt = outbound["prompt"].as_str().unwrap();
    assert!(prompt.find(HANDWRITTEN).unwrap() < prompt.find(TRANSPARENCY).unwrap());
    assert_eq!(outbound["model"], MODEL);
    assert_eq!(outbound["n"], 1);
    assert_eq!(outbound["resolution"], "4k");
    assert_eq!(outbound["size"], "16:9");
    assert_eq!(outbound["background"], "transparent");
    assert_eq!(outbound["output_format"], "png");
    assert_eq!(outbound["response_format"], "url");
    assert!(
        outbound
            .get("images")
            .is_none_or(|images| images == &json!([]))
    );

    let delivered = result_parts(&result)[0]["inlineData"]["data"]
        .as_str()
        .unwrap();
    let asset = h
        .client
        .get(delivered)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_alpha_png(&asset.bytes().await.unwrap());
    let download = captures(&h).await;
    assert_eq!(download.len(), 1);
    assert_eq!(download[0].method, "GET");
    assert_eq!(download[0].uri, "/render-4k.png?signature=a%2Bb");
}

#[tokio::test]
async fn mai_token_nb3_edit_and_mask_preserve_references_alpha_and_log_privacy() {
    let png = STANDARD.encode(alpha_png());
    let h = Harness::new(vec![images_reply(json!([{"b64_json": png}])); 2]).await;
    let original = cdn(&h, "/original.png?variant=one");
    let source = inline("image/png", &original);
    let mask = inline("image/png", &png);
    for (parts, prompt, images, size) in [
        (
            json!([{"text": HANDWRITTEN}, source]),
            HANDWRITTEN,
            json!([original]),
            "1K",
        ),
        (
            json!([{"text": "按第二张圈选区域提取第一张素材"}, source, mask]),
            "按第二张圈选区域提取第一张素材",
            json!([original, format!("data:image/png;base64,{png}")]),
            "2K",
        ),
    ] {
        let body = gemini(
            parts,
            json!({"imageSize": size, "background": "TRANSPARENT"}),
        );
        let result = response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
        let data = &result_parts(&result)[0]["inlineData"];
        assert_eq!(data["mimeType"], "image/png");
        assert_alpha_png(&STANDARD.decode(data["data"].as_str().unwrap()).unwrap());
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_paid(&sent[0], IMAGES);
        assert_eq!(sent[0].body["images"], images);
        assert_eq!(sent[0].body["prompt"], prompt);
        assert_eq!(sent[0].body["resolution"], size.to_ascii_lowercase());
        assert_eq!(sent[0].body["background"], "transparent");
        assert_eq!(sent[0].body["output_format"], "png");
        assert_eq!(sent[0].body["response_format"], "b64_json");
    }
    let logs = response(
        h.client
            .get(format!("{}/admin/api/logs", h.base_url))
            .basic_auth("user", Some("admin-test")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(logs["items"].as_array().unwrap().len(), 2);
    let logged = logs.to_string();
    assert!(!logged.contains(KEY));
    assert!(!logged.contains(&png[..32]));
}

#[tokio::test]
async fn mai_token_nb3_thinking_and_layer_prompts_still_submit_one_ordinary_image() {
    let image_url = "https://example.test/render.png";
    let h = Harness::new(vec![images_reply(json!([{"url": image_url}])); 3]).await;
    let layer_prompt = "请把海报拆成四层，依次输出背景、标题、人像和前景。";
    for (level, background, size) in [
        (None, None, "8K"),
        (Some("HIGH"), Some("AUTO"), "1K"),
        (Some("MINIMAL"), Some("OPAQUE"), "1K"),
    ] {
        let mut body = gemini(
            json!([{"text": layer_prompt}]),
            json!({"imageSize": size, "output": "url"}),
        );
        if let Some(level) = level {
            body["generationConfig"]["thinkingConfig"] =
                json!({"thinkingLevel": level, "includeThoughts": true});
        }
        if let Some(background) = background {
            body["generationConfig"]["imageConfig"]["background"] = json!(background);
        }
        let result = response(request(&h, GEMINI, KEY, &body), StatusCode::OK).await;
        let wrapped = format!(
            "{EXTERNAL_PROXY_PREFIX}{}",
            url::form_urlencoded::byte_serialize(image_url.as_bytes()).collect::<String>()
        );
        assert_eq!(result_parts(&result), &[inline("image/png", &wrapped)]);
        assert!(result["usageMetadata"]["totalTokenCount"].as_u64().unwrap() > 0);
        let sent = captures(&h).await;
        assert_eq!(sent.len(), 1);
        assert_paid(&sent[0], IMAGES);
        let outbound = &sent[0].body;
        assert_eq!(outbound["prompt"], layer_prompt);
        assert_eq!(outbound["n"], 1);
        assert_eq!(outbound["resolution"], size.to_ascii_lowercase());
        assert_eq!(outbound["size"].as_str().unwrap_or("auto"), "auto");
        assert_eq!(
            outbound
                .get("background")
                .and_then(Value::as_str)
                .map(str::to_owned),
            background.map(str::to_ascii_lowercase)
        );
        for name in [
            "thinkingConfig",
            "thinkingLevel",
            "includeThoughts",
            "layer",
            "layer_max_count",
        ] {
            assert!(!outbound.to_string().contains(name), "{outbound}");
        }
    }
}

#[tokio::test]
async fn mai_token_nb3_accepts_fourteen_references_and_rejects_fifteen_before_billing() {
    let h = Harness::new(vec![images_reply(
        json!([{"url": "https://images.test/result.png"}]),
    )])
    .await;
    let urls: Vec<_> = (0..15).map(|n| cdn(&h, &format!("/ref-{n}.png"))).collect();
    for (count, status) in [(14, StatusCode::OK), (15, StatusCode::BAD_REQUEST)] {
        let mut parts = vec![json!({"text": HANDWRITTEN})];
        parts.extend(urls[..count].iter().map(|url| inline("image/png", url)));
        let body = gemini(json!(parts), json!({"imageSize": "1K", "output": "url"}));
        response(request(&h, GEMINI, KEY, &body), status).await;
        let sent = captures(&h).await;
        if count == 14 {
            assert_eq!(sent.len(), 1);
            assert_paid(&sent[0], IMAGES);
            assert_eq!(sent[0].body["images"], json!(urls[..14]));
        } else {
            assert!(sent.is_empty());
        }
    }
}

fn assert_pure_upscale(body: &Value, size: &str, images: &[Value]) {
    assert_eq!(
        body.as_object().unwrap().len(),
        2,
        "unexpected top-level fields"
    );
    assert_eq!(
        body["generationConfig"],
        json!({
            "responseModalities": ["IMAGE"], "imageConfig": {"task": "UPSCALE", "imageSize": size}
        })
    );
    let parts: Vec<_> = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().unwrap())
        .cloned()
        .collect();
    assert_eq!(parts, images);
}

fn upscale_contents(first: &Value, second: &Value) -> [Value; 4] {
    [
        json!([{"parts": [first, second]}]),
        json!([{"parts": [{"text": "根据参考图片生成图片"}, first, second]}]),
        json!([{"parts": [first, {"text": HANDWRITTEN}, second]}]),
        json!([
            {"role": "user", "parts": [{"text": "开头"}, first, {"text": HANDWRITTEN}]},
            {"role": "model", "parts": [{"text": "跨消息提示"}]},
            {"role": "user", "parts": [second, {"text": "末尾"}]}
        ]),
    ]
}

#[tokio::test]
async fn mai_token_nb3_upscale_discards_every_kind_of_prompt_and_keeps_order_and_alpha() {
    let h = Harness::new(vec![]).await;
    let png = alpha_png();
    let jpeg = encode(DynamicImage::new_rgb8(2, 2), ImageFormat::Jpeg);
    let first = inline("image/jpeg", &cdn(&h, "/source.jpg"));
    let second = inline("image/jpeg", &STANDARD.encode(jpeg));
    let actual_images = [inline("image/png", &STANDARD.encode(&png)), second.clone()];
    let reply = native_reply(&json!(actual_images));
    let variants = upscale_contents(&first, &second);
    for size in ["2K", "4K"] {
        let mut control = None;
        for (index, contents) in variants.iter().enumerate() {
            h.mock
                .replies
                .lock()
                .await
                .extend([MockReply::image("image/jpeg", png.clone()), reply.clone()]);
            let mut body = json!({
                "contents": contents,
                "generationConfig": {
                    "imageConfig": {"task": "UPSCALE", "imageSize": size, "aspectRatio": "16:9", "output": "base64"},
                    "responseModalities": ["TEXT", "IMAGE"],
                    "thinkingConfig": {"thinkingLevel": "HIGH"}
                }
            });
            if index == 3 {
                body["systemInstruction"] = json!({"parts": [{"text": "system-only instruction"}]});
                body["generationConfig"]["imageConfig"]["background"] = json!("TRANSPARENT");
            }
            let result = response(
                request(&h, &format!("{GEMINI}?output=base64"), KEY, &body),
                StatusCode::OK,
            )
            .await;
            assert_eq!(result_parts(&result), &actual_images);
            assert_eq!(result["usageMetadata"]["totalTokenCount"], 13);
            let data = result_parts(&result)[0]["inlineData"]["data"]
                .as_str()
                .unwrap();
            assert_alpha_png(&STANDARD.decode(data).unwrap());
            let captured = captures(&h).await;
            assert_eq!(captured.len(), 2);
            assert_eq!(captured[0].method, "GET");
            assert_eq!(captured[0].uri, "/source.jpg");
            assert_no_channel_key(&captured[0]);
            assert_paid(&captured[1], GEMINI);
            assert!(!captured[1].headers.contains_key("x-goog-api-key"));
            let sent = &captured[1].body;
            if let Some(control) = &control {
                assert_eq!(
                    sent, control,
                    "mixed input {index} changed the upstream request"
                );
            } else {
                assert_pure_upscale(sent, size, &actual_images);
                control = Some(sent.clone());
            }
        }
    }
}

#[tokio::test]
async fn mai_token_nb3_upscale_8k_submits_once_for_eligible_input_and_returns_small_input_rejection()
 {
    let large = encode(DynamicImage::new_luma8(3072, 2048), ImageFormat::Png);
    let large = inline("image/png", &STANDARD.encode(large));
    let small = inline("image/png", &STANDARD.encode(rgba_png([255; 3])));
    let rejected = StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS;
    let h = Harness::new(vec![
        native_reply(&json!([small])),
        MockReply::status(
            rejected,
            json!({"error": {"message": "input too small for 8K"}}),
        ),
    ])
    .await;
    for (source, status) in [(large, StatusCode::OK), (small, rejected)] {
        let body = gemini(
            json!([source]),
            json!({"task": "UPSCALE", "imageSize": "8K"}),
        );
        let result = response(request(&h, GEMINI, KEY, &body), status).await;
        if status == rejected {
            assert_eq!(result["error"]["message"], "input too small for 8K");
            assert_eq!(result["error"]["source"], "upstream");
        }
        let captured = captures(&h).await;
        assert_eq!(captured.len(), 1);
        assert_paid(&captured[0], GEMINI);
        assert_pure_upscale(&captured[0].body, "8K", &[source]);
    }
}

#[tokio::test]
async fn mai_token_nb3_unsupported_svg_empty_upscale_and_blocked_8k_are_free() {
    let h = Harness::new(vec![]).await;
    for (task, status, message) in [
        (
            "SVG_LAYERING",
            StatusCode::SERVICE_UNAVAILABLE,
            "当前渠道不支持可编辑 SVG 分层",
        ),
        (
            "UPSCALE",
            StatusCode::BAD_REQUEST,
            "高清放大需要至少一张图片",
        ),
    ] {
        let mut body = gemini(
            json!([{"text": HANDWRITTEN}]),
            json!({"task": task, "imageSize": "2K"}),
        );
        body["systemInstruction"] = json!({"parts": [{"text": "系统文本"}]});
        let error = response(request(&h, GEMINI, KEY, &body), status).await;
        assert_eq!(error["error"]["message"], message);
    }
    assert!(captures(&h).await.is_empty());

    let h = Harness::with_config(vec![], |cfg| {
        *cfg = Config::from_env_map(&std::collections::HashMap::from([
            ("UPSTREAM_BASE_URL".into(), cfg.upstream_base_url.clone()),
            (
                "GEMINI_8K_BLOCKED_UPSTREAM_HOSTS".into(),
                "api.mai-token.com".into(),
            ),
        ]))
        .unwrap();
    })
    .await;
    for config in [
        json!({"imageSize": "8K"}),
        json!({"imageSize": "2K", "image_size": " 8k "}),
        json!({"imageSize": "8K", "task": "UPSCALE"}),
        json!({"image_size": "8k", "background": "TrAnSpArEnT"}),
        json!({"imageSize": "8K", "task": "UPSCALE", "background": "TRANSPARENT"}),
    ] {
        let body = gemini(
            json!([{"text": HANDWRITTEN}, inline("image/png", &cdn(&h, "/blocked.png"))]),
            config,
        );
        let error = response(
            request(&h, GEMINI, KEY, &body),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        assert_eq!(error["error"]["kind"], "upstream_8k_blocked");
    }
    for body in [
        json!({
            "contents": [{"parts": [{"text": HANDWRITTEN}]}],
            "generation_config": {"image_config": {"image_size": "2K", "imageSize": "8K"}}
        }),
        json!({
            "contents": [{"parts": [inline("image/png", &cdn(&h, "/blocked.png"))]}],
            "generationConfig": {"imageConfig": {"task": "UPSCALE", "image_size": "8K"}},
            "generation_config": {"image_config": {"image_size": "2K"}}
        }),
    ] {
        let error = response(
            request(&h, GEMINI, KEY, &body),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        assert_eq!(error["error"]["kind"], "upstream_8k_blocked");
    }
    assert!(captures(&h).await.is_empty());
}

#[tokio::test]
async fn mai_token_nb3_similar_hosts_models_unknown_tasks_and_seedream_keep_their_routes() {
    let reply = native_reply(&json!([{"text": "transparent passthrough"}]));
    let mut replies = vec![reply; 5];
    replies.push(completed_reply("https://images.test/seedream.png"));
    let h = Harness::new(replies).await;
    let other_key = h.other_host_token();
    let similar_model = "/v1beta/models/gemini-nano-banana-3-preview:generateContent";
    let source = inline("image/png", &STANDARD.encode(alpha_png()));
    for (path, key, task) in [
        (similar_model, KEY, Some("SVG_LAYERING")),
        (GEMINI, other_key.as_str(), Some("SVG_LAYERING")),
        (similar_model, KEY, None),
        (GEMINI, other_key.as_str(), Some("UPSCALE")),
        (GEMINI, KEY, Some("FUTURE_IMAGE_TASK")),
    ] {
        let mut config = json!({"imageSize": "8K", "background": "TRANSPARENT"});
        if let Some(task) = task {
            config["task"] = json!(task);
        }
        let body = gemini(json!([{"text": HANDWRITTEN}, source]), config);
        let result = response(request(&h, path, key, &body), StatusCode::OK).await;
        assert_eq!(
            result_parts(&result),
            &[json!({"text": "transparent passthrough"})]
        );
        let captured = captures(&h).await;
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].uri, path);
        assert_eq!(captured[0].body, body);
    }
    response(
        h.request(generation_body()).bearer_auth(KEY),
        StatusCode::OK,
    )
    .await;
    let captured = captures(&h).await;
    assert_eq!(captured.len(), 1);
    assert_paid(&captured[0], "/v1/videos");
    assert_eq!(captured[0].body["model"], "seedream-5.5");
}

#[tokio::test]
async fn mai_token_nb3_images_errors_and_empty_or_malformed_results_do_not_resubmit() {
    let body = gemini(
        json!([{"text": HANDWRITTEN}]),
        json!({"imageSize": "1K", "output": "url"}),
    );
    let timeout = StatusCode::from_u16(524).unwrap();
    for (reply, status, kind) in [
        (
            MockReply::status(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error": {"message": "busy"}}),
            ),
            StatusCode::TOO_MANY_REQUESTS,
            "upstream_rate_limited",
        ),
        (
            MockReply::status(timeout, json!({"error": {"message": "timed out"}})),
            timeout,
            "upstream_timeout",
        ),
        (
            images_reply(json!([])),
            StatusCode::BAD_GATEWAY,
            "missing_data",
        ),
        (
            MockReply::json(json!([])),
            StatusCode::BAD_GATEWAY,
            "missing_data",
        ),
        (
            images_reply(json!([{}])),
            StatusCode::BAD_GATEWAY,
            "missing_image_payload",
        ),
        (
            MockReply::raw(StatusCode::OK, "{"),
            StatusCode::BAD_GATEWAY,
            "invalid_json",
        ),
        (
            images_reply(
                json!([{"b64_json": STANDARD.encode(alpha_png())}, {"b64_json": "not!base64"}]),
            ),
            StatusCode::BAD_GATEWAY,
            "invalid_base64",
        ),
    ] {
        let h = Harness::new(vec![reply]).await;
        let result = response(request(&h, GEMINI, KEY, &body), status).await;
        assert_eq!(result["error"]["kind"], kind);
        assert!(result["error"]["stage"].is_string());
        let captured = captures(&h).await;
        assert_eq!(captured.len(), 1);
        assert_paid(&captured[0], IMAGES);
    }
}

#[tokio::test]
async fn mai_token_nb3_cdn_fallback_preserves_order_and_reports_download_failure_without_rebilling()
{
    let h = Harness::new(vec![]).await;
    let jpeg = STANDARD.encode(encode(DynamicImage::new_rgb8(2, 1), ImageFormat::Jpeg));
    let png = alpha_png();
    let cdn_url = cdn(&h, "/result.png");
    let reply = images_reply(json!([{"b64_json": jpeg}, {"url": cdn_url}]));
    h.mock.replies.lock().await.extend([
        reply.clone(),
        MockReply::image("image/png", png.clone()),
        reply,
        MockReply::status(StatusCode::GONE, json!({})),
    ]);
    let body = gemini(json!([{"text": HANDWRITTEN}]), json!({"imageSize": "2K"}));
    for status in [StatusCode::OK, StatusCode::BAD_GATEWAY] {
        let result = response(request(&h, GEMINI, KEY, &body), status).await;
        if status.is_success() {
            assert_eq!(
                result_parts(&result),
                &[
                    inline("image/jpeg", &jpeg),
                    inline("image/png", &STANDARD.encode(&png))
                ]
            );
        } else {
            assert_eq!(result["error"]["kind"], "image_download_failed");
        }
        let captured = captures(&h).await;
        assert_eq!(captured.len(), 2);
        assert_paid(&captured[0], IMAGES);
        assert_eq!(captured[1].method, "GET");
        assert_eq!(captured[1].uri, "/result.png");
        assert_no_channel_key(&captured[1]);
    }
}

#[tokio::test]
async fn mai_token_nb3_native_url_delivery_requires_a_working_upload_and_complete_results() {
    let h = Harness::with_config(vec![], |config| config.proxy_standard_output_urls = false).await;
    let url = cdn(&h, "/uploaded.png");
    let png = alpha_png();
    let input = inline("image/png", &STANDARD.encode(&png));
    let reply = native_reply(&json!([input]));
    let failed = MockReply::status(StatusCode::SERVICE_UNAVAILABLE, json!({"success": false}));
    h.mock.replies.lock().await.extend([
        reply.clone(),
        MockReply::json(json!({"success": true, "files": [{"url": url}]})),
        MockReply::image("image/png", png),
        reply,
        failed.clone(),
        failed,
        native_reply(&json!([])),
    ]);
    let body = gemini(
        json!([input]),
        json!({"imageSize": "2K", "task": "UPSCALE", "output": "url"}),
    );
    let result = response(
        request(&h, &format!("{GEMINI}?output=url"), KEY, &body),
        StatusCode::OK,
    )
    .await;
    assert_eq!(result_parts(&result), &[inline("image/png", &url)]);
    let issued_url = result_parts(&result)[0]["inlineData"]["data"]
        .as_str()
        .unwrap();
    let bytes = h
        .client
        .get(issued_url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_alpha_png(&bytes);
    let captured = captures(&h).await;
    assert_eq!(captured.len(), 3);
    assert_paid(&captured[0], GEMINI);
    assert_pure_upscale(&captured[0].body, "2K", &[input]);
    assert_eq!(captured[1].uri, "/upload/uguu");
    assert_no_channel_key(&captured[1]);
    assert_eq!(captured[2].uri, "/uploaded.png");

    let result = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_GATEWAY).await;
    assert_eq!(result["error"]["kind"], "image_delivery_failed");
    assert!(result.get("candidates").is_none());
    let captured = captures(&h).await;
    assert_paid(&captured[0], GEMINI);
    assert!(captured.len() > 1);
    for upload in &captured[1..] {
        assert!(upload.uri.starts_with("/upload/"));
        assert_no_channel_key(upload);
    }

    let result = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_GATEWAY).await;
    assert_eq!(result["error"]["kind"], "image_count_mismatch");
    let captured = captures(&h).await;
    assert_eq!(captured.len(), 1);
    assert_paid(&captured[0], GEMINI);
}

#[tokio::test]
async fn mai_token_nb3_native_validates_image_bytes_and_sanitizes_channel_errors() {
    let source = inline("image/png", &STANDARD.encode(alpha_png()));
    let header_only = inline("image/png", &STANDARD.encode(b"\x89PNG\r\n\x1a\n"));
    let h = Harness::new(vec![
        native_reply(&json!([header_only])),
        MockReply::status(StatusCode::TOO_MANY_REQUESTS, json!({
            "error": {"message": format!("busy {KEY}"), "private_context": "data:image/png;base64,unused"}
        })),
    ]).await;
    let body = gemini(
        json!([source]),
        json!({"task": "UPSCALE", "imageSize": "2K"}),
    );
    let broken = response(request(&h, GEMINI, KEY, &body), StatusCode::BAD_GATEWAY).await;
    assert_eq!(broken["error"]["kind"], "invalid_image");
    let busy = response(
        request(&h, GEMINI, KEY, &body),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert_eq!(busy["error"]["source"], "upstream");
    assert!(!busy.to_string().contains(KEY));
    assert!(!busy.to_string().contains("data:image"));
    assert_eq!(captures(&h).await.len(), 2);
}
