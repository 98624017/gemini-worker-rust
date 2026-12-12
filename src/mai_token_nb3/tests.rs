use super::*;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNgYAAAAAMAASsJTYQAAAAASUVORK5CYII=";
const CLEAN: &str = "https://cdn.example/clean.png?part=2&signature=a%2Fb";
const MARKED: &str = "https://cdn.example/marked.webp";

#[test]
fn only_explicit_known_tasks_change_the_route() {
    let mut body = json!({
        "contents": [{"parts": [{"text": "UPSCALE SVG_LAYERING 拆成四层"}]}],
        "generation_config": {"image_config": {"background": "AUTO"},
                              "thinking_config": {"thinking_level": "HIGH"}}
    });
    assert_eq!(route(&body).unwrap(), Route::Images);
    for (task, expected) in [
        ("UPSCALE", Route::Upscale),
        ("SVG_LAYERING", Route::SvgLayering),
        ("FUTURE_TASK", Route::Passthrough),
    ] {
        body["generation_config"]["image_config"]["task"] = task.into();
        assert_eq!(route(&body).unwrap(), expected);
    }
}

#[test]
fn ordinary_images_keep_user_prompt_and_ordered_url_or_inline_references() {
    let request = images_request(
        json!({
            "contents": [
                {"role": "user", "parts": [
                    {"text": "  按图一修改"},
                    {"inlineData": {"mimeType": "image/png", "data": CLEAN}},
                    {"text": "  保留透明底。  "}
                ]},
                {"role": "model", "parts": [{"text": "上轮回复"}]},
                {"parts": [
                    {"inline_data": {"mime_type": "image/png", "data": PNG}},
                    {"fileData": {"mimeType": "image/webp", "fileUri": MARKED}},
                    {"text": "保留图三中的边缘。"}
                ]}
            ],
            "systemInstruction": {"parts": [{"text": "系统提示"}]},
            "generationConfig": {"imageConfig": {"imageSize": "4K", "aspectRatio": "16:9",
                                                 "background": "TRANSPARENT", "output": "url"}}
        }),
        OutputMode::Url,
    )
    .unwrap();
    assert_eq!(
        request,
        json!({
            "model": "gemini-nano-banana-3", "n": 1, "size": "16:9", "resolution": "4k",
            "background": "transparent", "output_format": "png", "response_format": "url",
            "prompt": "  按图一修改\n  保留透明底。  \n保留图三中的边缘。",
            "images": [CLEAN, format!("data:image/png;base64,{PNG}"), MARKED]
        })
    );
}

#[test]
fn thinking_and_layer_fields_always_produce_one_ordinary_image() {
    for level in [None, Some("HIGH"), Some("MINIMAL")] {
        let mut body = json!({
            "contents": [{"parts": [{"text": "拆成四层"}]}],
            "generationConfig": {"imageConfig": {"background": "AUTO", "layer": true}},
            "layer": true, "layer_max_count": 4, "n": 4
        });
        if let Some(level) = level {
            body["generationConfig"]["thinkingConfig"] =
                json!({"thinkingLevel": level, "includeThoughts": true});
        }
        assert_eq!(
            images_request(body, OutputMode::Base64).unwrap(),
            json!({
                "model": "gemini-nano-banana-3", "n": 1, "size": "auto",
                "background": "auto", "prompt": "拆成四层", "response_format": "b64_json"
            })
        );
    }
}

#[test]
fn accepts_fourteen_references_and_rejects_the_fifteenth() {
    for count in [1, 2, 14, 15] {
        let mut parts = vec![json!({"text": "抠图"})];
        let urls: Vec<_> = (0..count)
            .map(|n| format!("https://cdn.example/{n}.png"))
            .collect();
        parts.extend(urls.iter().map(|url| json!({"inlineData": {"data": url}})));
        let result = images_request(json!({"contents": [{"parts": parts}]}), OutputMode::Url);
        if count == 15 {
            assert_eq!(result.unwrap_err(), "生图最多支持 14 张参考图片");
        } else {
            assert_eq!(result.unwrap()["images"], json!(urls));
        }
    }
}

#[test]
fn upscale_text_variants_and_pure_images_have_identical_native_requests() {
    let first = json!({"inlineData": {"data": CLEAN, "mimeType": "image/jpeg"}});
    let second = json!({"inline_data": {"data": PNG, "mime_type": "image/jpeg"}});
    for size in ["2K", "4K", "8K"] {
        let pure_contents = json!([{"parts": [first, second]}]);
        let variants = [
            pure_contents,
            json!([{"parts": [{"text": "根据参考图片生成图片"}, first, second]}]),
            json!([{"parts": [first, {"text": "随意手写的操作要求"}, second]}]),
            json!([{"role": "user", "parts": [{"text": "开头"}, first, {"text": "第二段"}]},
                   {"role": "model", "parts": [{"text": "历史回复"}]},
                   {"role": "user", "parts": [{"text": "第三段"}, second, {"text": "结尾"}]}]),
        ];
        for contents in variants {
            let (request, count) = upscale_request(json!({
                "contents": contents, "systemInstruction": {"parts": [{"text": "系统提示"}]},
                "generationConfig": {"responseModalities": ["TEXT", "IMAGE"],
                    "imageConfig": {"task": "UPSCALE", "imageSize": size,
                                    "aspectRatio": "1:1", "output": "url", "background": "AUTO"}}
            }))
            .unwrap();
            assert_eq!(count, 2);
            assert_eq!(
                request,
                json!({
                    "contents": [{"role": "user", "parts": [
                        {"inlineData": {"data": CLEAN}},
                        {"inlineData": {"data": PNG, "mimeType": "image/png"}}
                    ]}],
                    "generationConfig": {"responseModalities": ["IMAGE"],
                        "imageConfig": {"task": "UPSCALE", "imageSize": size}}
                })
            );
            let refs = crate::request_scan::scan_request_image_urls(&request).unwrap();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0].url, CLEAN);
            assert_eq!(refs[0].json_pointer, "/contents/0/parts/0/inlineData");
        }
    }
}

#[test]
fn rejects_missing_upscale_image_invalid_size_and_malformed_inline_data() {
    let body = json!({
        "contents": [{"parts": [{"text": "only text"}, {"inlineData": {"data": "QQ==", "mimeType": "audio/wav"}}]}],
        "systemInstruction": {"parts": [{"inlineData": {"data": CLEAN}}]}
    });
    assert_eq!(
        upscale_request(body).unwrap_err(),
        "高清放大需要至少一张图片"
    );
    let invalid_size = json!({
        "contents": [{"parts": [{"inlineData": {"data": CLEAN}}]}],
        "generationConfig": {"imageConfig": {"task": "UPSCALE", "imageSize": "1K"}}
    });
    assert!(upscale_request(invalid_size).unwrap_err().contains("2K"));
    let invalid_image = json!({"contents": [{"parts": [
        {"text": "编辑"}, {"inlineData": {"data": "!not-base64!", "mimeType": "image/jpeg"}}
    ]}]});
    assert!(
        images_request(invalid_image, OutputMode::Url)
            .unwrap_err()
            .contains("Base64")
    );
}

fn upscale_body(parts: Vec<Value>) -> Value {
    json!({
        "contents": [{"parts": parts}],
        "generationConfig": {"imageConfig": {"imageSize": "2K", "task": "UPSCALE"}}
    })
}

#[test]
fn upscale_only_counts_images_with_recognizable_signatures_for_known_formats() {
    let valid = json!({"inlineData": {"mimeType": "image/png", "data": PNG}});
    for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
        let text = json!({"inlineData": {"mimeType": mime, "data": "aGVsbG8="}});
        assert_eq!(
            upscale_request(upscale_body(vec![text.clone()])).unwrap_err(),
            "高清放大需要至少一张图片"
        );
        let (request, count) = upscale_request(upscale_body(vec![text, valid.clone()])).unwrap();
        assert_eq!(count, 1);
        assert_eq!(request["contents"][0]["parts"], json!([valid]));
    }
}

#[test]
fn upscale_accepts_ten_inline_images_and_rejects_eleven() {
    let image = json!({"inlineData": {"mimeType": "image/png", "data": PNG}});
    assert_eq!(
        upscale_request(upscale_body(vec![image.clone(); 10]))
            .unwrap()
            .1,
        10
    );
    assert_eq!(
        upscale_request(upscale_body(vec![image; 11])).unwrap_err(),
        "高清放大最多支持 10 张图片"
    );
}

#[test]
fn both_routes_reject_reference_urls_with_embedded_credentials() {
    for url in [
        "https://user@cdn.example/a.png",
        "https://:pass@cdn.example/a.png",
        "https://user:pass@cdn.example/a.png",
    ] {
        let part = json!({"inlineData": {"data": url}});
        let mut parts = vec![part];
        assert_eq!(
            upscale_request(upscale_body(parts.clone())).unwrap_err(),
            "参考图片地址不能包含用户名或密码"
        );
        parts.push(json!({"text": "编辑图片"}));
        assert_eq!(
            images_request(json!({"contents": [{"parts": parts}]}), OutputMode::Url).unwrap_err(),
            "参考图片地址不能包含用户名或密码"
        );
    }
}
