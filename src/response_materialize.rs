use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use crate::blob_runtime::BlobRuntime;
use crate::config::Config;
use crate::upload::{Uploader, wrap_external_proxy_url};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct InlineDataEntry {
    mime_type: String,
    data: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct InlineDataUploadKey {
    mime_type: String,
    data: Arc<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum JsonPathStep {
    Key(String),
    Index(usize),
}

struct ExtractedInlineDataSlot {
    path: Vec<JsonPathStep>,
    mime_type: String,
    data: Arc<String>,
}

struct InlineDataUploadGroup {
    mime_type: String,
    data: Arc<String>,
    paths: Vec<Vec<JsonPathStep>>,
}

struct SingleSlotRestoreGuard<'a> {
    body: &'a mut Value,
    slot: Option<ExtractedInlineDataSlot>,
}

impl Drop for SingleSlotRestoreGuard<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            set_value_at_path(
                self.body,
                &slot.path,
                Value::String(Arc::unwrap_or_clone(slot.data)),
            );
        }
    }
}

struct MultiGroupRestoreGuard<'a> {
    body: &'a mut Value,
    pending: VecDeque<InlineDataUploadGroup>,
}

impl Drop for MultiGroupRestoreGuard<'_> {
    fn drop(&mut self) {
        for group in self.pending.drain(..) {
            restore_base64_to_paths(self.body, &group.paths, group.data);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InlineDataReplacement {
    mime_type: String,
    data: Option<String>,
}

pub fn optimize_inline_data_images(body: &mut Value, config: &Config) -> Result<()> {
    optimize_inline_data_images_with_options(
        body,
        config.enable_image_compression,
        crate::image_io::PNG_COMPRESSION_THRESHOLD_BYTES,
        config.image_compression_jpeg_quality,
    )
}

pub async fn finalize_output_urls(
    body: &mut Value,
    _runtime: &BlobRuntime,
    uploader: &Uploader,
    config: &Config,
) -> Result<()> {
    let mut slots = extract_inline_data_slots(body);
    if slots.is_empty() {
        return Ok(());
    }

    let external_proxy_prefix = config.resolved_external_image_proxy_prefix();
    if slots.len() == 1 {
        let slot = slots.pop().expect("single slot must exist");
        let mut guard = SingleSlotRestoreGuard {
            body,
            slot: Some(slot),
        };
        let upload_result = {
            let slot = guard.slot.as_ref().expect("single slot must exist");
            uploader
                .upload_shared_owned_base64(Arc::clone(&slot.data), &slot.mime_type)
                .await
        };
        let slot = guard.slot.take().expect("single slot must exist");
        match upload_result {
            Ok(upload_result) => {
                let final_url =
                    resolve_final_output_url(config, &external_proxy_prefix, &upload_result);
                set_value_at_path(guard.body, &slot.path, Value::String(final_url));
            }
            Err(_) => {
                set_value_at_path(
                    guard.body,
                    &slot.path,
                    Value::String(Arc::unwrap_or_clone(slot.data)),
                );
            }
        }
        return Ok(());
    }

    let mut groups: Vec<InlineDataUploadGroup> = Vec::with_capacity(slots.len());
    let mut key_to_group: HashMap<InlineDataUploadKey, usize> = HashMap::with_capacity(slots.len());
    for slot in slots {
        let key = InlineDataUploadKey {
            mime_type: slot.mime_type.clone(),
            data: Arc::clone(&slot.data),
        };
        if let Some(&group_index) = key_to_group.get(&key) {
            groups[group_index].paths.push(slot.path);
        } else {
            let group_index = groups.len();
            key_to_group.insert(key, group_index);
            groups.push(InlineDataUploadGroup {
                mime_type: slot.mime_type,
                data: slot.data,
                paths: vec![slot.path],
            });
        }
    }
    // 提前释放去重表对 Arc<String> 的引用，确保唯一图失败恢复时优先零拷贝取回原 String。
    drop(key_to_group);

    let mut guard = MultiGroupRestoreGuard {
        body,
        pending: VecDeque::from(groups),
    };
    loop {
        let upload_result = {
            let Some(group) = guard.pending.front() else {
                break;
            };
            uploader
                .upload_shared_owned_base64(Arc::clone(&group.data), &group.mime_type)
                .await
        };
        let group = guard.pending.pop_front().expect("front group must exist");
        match upload_result {
            Ok(upload_result) => {
                let final_url =
                    resolve_final_output_url(config, &external_proxy_prefix, &upload_result);
                write_string_to_paths(guard.body, &group.paths, final_url);
            }
            Err(_) => {
                restore_base64_to_paths(guard.body, &group.paths, group.data);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
fn optimize_inline_data_images_with_threshold(
    body: &mut Value,
    enabled: bool,
    threshold_bytes: usize,
) -> Result<()> {
    optimize_inline_data_images_with_options(
        body,
        enabled,
        threshold_bytes,
        crate::image_io::DEFAULT_JPEG_QUALITY,
    )
}

fn optimize_inline_data_images_with_options(
    body: &mut Value,
    enabled: bool,
    threshold_bytes: usize,
    jpeg_quality: u8,
) -> Result<()> {
    if !enabled {
        return Ok(());
    }

    let entries = scan_inline_data_base64_entries(body);
    let mut replacements = HashMap::new();

    for entry in entries {
        let Ok(image_bytes) = STANDARD.decode(entry.data.as_bytes()) else {
            continue;
        };

        let optimized = crate::image_io::maybe_compress_png_bytes_result(
            &image_bytes,
            &entry.mime_type,
            enabled,
            threshold_bytes,
            jpeg_quality,
        )?;
        let replacement = match optimized {
            crate::image_io::ImageOptimizationResult::Unchanged { mime_type } => {
                if mime_type == entry.mime_type {
                    continue;
                }
                InlineDataReplacement {
                    mime_type,
                    data: None,
                }
            }
            crate::image_io::ImageOptimizationResult::Reencoded { mime_type, bytes } => {
                InlineDataReplacement {
                    mime_type,
                    data: Some(STANDARD.encode(bytes)),
                }
            }
        };

        replacements.insert(entry, replacement);
    }

    patch_inline_data_base64(body, &replacements);
    Ok(())
}

fn scan_inline_data_base64_entries(node: &Value) -> Vec<InlineDataEntry> {
    let mut entries = Vec::new();

    fn walk(node: &Value, entries: &mut Vec<InlineDataEntry>) {
        match node {
            Value::Object(map) => {
                if let Some(Value::Object(inline_data)) = map.get("inlineData")
                    && let (Some(Value::String(data)), Some(Value::String(mime_type))) =
                        (inline_data.get("data"), inline_data.get("mimeType"))
                    && !is_url_like(data)
                {
                    let entry = InlineDataEntry {
                        mime_type: mime_type.clone(),
                        data: Arc::from(data.as_str()),
                    };
                    if !entries.contains(&entry) {
                        entries.push(entry);
                    }
                }

                for child in map.values() {
                    walk(child, entries);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, entries);
                }
            }
            _ => {}
        }
    }

    walk(node, &mut entries);
    entries
}

fn extract_inline_data_slots(node: &mut Value) -> Vec<ExtractedInlineDataSlot> {
    fn walk(
        node: &mut Value,
        current_path: &mut Vec<JsonPathStep>,
        slots: &mut Vec<ExtractedInlineDataSlot>,
    ) {
        match node {
            Value::Object(map) => {
                if let Some(Value::Object(inline_data)) = map.get_mut("inlineData") {
                    let mime_type = inline_data
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let should_extract = mime_type.is_some()
                        && inline_data
                            .get("data")
                            .and_then(Value::as_str)
                            .is_some_and(|data| !is_url_like(data));
                    if should_extract {
                        let taken = match inline_data.get_mut("data").map(std::mem::take) {
                            Some(Value::String(data)) => data,
                            _ => unreachable!("checked inlineData.data is string"),
                        };
                        let mut slot_path = Vec::with_capacity(current_path.len() + 2);
                        slot_path.extend(current_path.iter().cloned());
                        slot_path.push(JsonPathStep::Key("inlineData".to_string()));
                        slot_path.push(JsonPathStep::Key("data".to_string()));
                        slots.push(ExtractedInlineDataSlot {
                            path: slot_path,
                            mime_type: mime_type.expect("checked mimeType exists"),
                            data: Arc::new(taken),
                        });
                    }
                }

                for (key, child) in map.iter_mut() {
                    current_path.push(JsonPathStep::Key(key.clone()));
                    walk(child, current_path, slots);
                    current_path.pop();
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter_mut().enumerate() {
                    current_path.push(JsonPathStep::Index(index));
                    walk(child, current_path, slots);
                    current_path.pop();
                }
            }
            _ => {}
        }
    }

    let mut current_path = Vec::new();
    let mut slots = Vec::new();
    walk(node, &mut current_path, &mut slots);
    slots
}

fn set_value_at_path(root: &mut Value, path: &[JsonPathStep], value: Value) {
    let mut current = root;
    for step in path {
        current = match (current, step) {
            (Value::Object(map), JsonPathStep::Key(key)) => match map.get_mut(key) {
                Some(next) => next,
                None => return,
            },
            (Value::Array(items), JsonPathStep::Index(index)) => match items.get_mut(*index) {
                Some(next) => next,
                None => return,
            },
            _ => return,
        };
    }
    *current = value;
}

fn write_string_to_paths(root: &mut Value, paths: &[Vec<JsonPathStep>], value: String) {
    let Some((last, rest)) = paths.split_last() else {
        return;
    };
    for path in rest {
        set_value_at_path(root, path, Value::String(value.clone()));
    }
    set_value_at_path(root, last, Value::String(value));
}

fn restore_base64_to_paths(root: &mut Value, paths: &[Vec<JsonPathStep>], data: Arc<String>) {
    let Some((last, rest)) = paths.split_last() else {
        return;
    };
    for path in rest {
        set_value_at_path(root, path, Value::String((*data).clone()));
    }
    set_value_at_path(root, last, Value::String(Arc::unwrap_or_clone(data)));
}

fn resolve_final_output_url(
    config: &Config,
    external_proxy_prefix: &str,
    upload_result: &crate::upload::UploadResult,
) -> String {
    if !should_proxy_standard_output_url(config, &upload_result.provider)
        || external_proxy_prefix.trim().is_empty()
    {
        upload_result.url.clone()
    } else {
        wrap_external_proxy_url(external_proxy_prefix, &upload_result.url)
    }
}

fn patch_inline_data_base64(
    node: &mut Value,
    replacements: &HashMap<InlineDataEntry, InlineDataReplacement>,
) {
    match node {
        Value::Object(map) => {
            if let Some(Value::Object(inline_data)) = map.get_mut("inlineData")
                && let (Some(Value::String(data)), Some(Value::String(mime_type))) =
                    (inline_data.get("data"), inline_data.get("mimeType"))
            {
                let entry = InlineDataEntry {
                    mime_type: mime_type.clone(),
                    data: Arc::from(data.as_str()),
                };
                if let Some(replacement) = replacements.get(&entry) {
                    inline_data.insert(
                        "mimeType".to_string(),
                        Value::String(replacement.mime_type.clone()),
                    );
                    if let Some(data) = &replacement.data {
                        inline_data.insert("data".to_string(), Value::String(data.clone()));
                    }
                }
            }

            for child in map.values_mut() {
                patch_inline_data_base64(child, replacements);
            }
        }
        Value::Array(items) => {
            for child in items {
                patch_inline_data_base64(child, replacements);
            }
        }
        _ => {}
    }
}

fn is_url_like(value: &str) -> bool {
    value.starts_with("http://")
        || value.starts_with("https://")
        || value.starts_with("/proxy/image")
}

fn should_proxy_standard_output_url(config: &Config, provider: &str) -> bool {
    config.should_proxy_uploaded_output_url(provider)
}

#[cfg(test)]
mod tests {
    use super::optimize_inline_data_images_with_threshold;
    use base64::Engine;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn optimize_inline_data_images_reencodes_large_png_base64_entries() {
        let image = image::RgbImage::from_fn(128, 128, |x, y| {
            image::Rgb([
                ((x * 31 + y * 17) % 255) as u8,
                ((x * 13 + y * 29) % 255) as u8,
                ((x * 7 + y * 47) % 255) as u8,
            ])
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let png_base64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let mut body = json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "inlineData": {
                            "mimeType": "image/png",
                            "data": png_base64
                        }
                    }]
                }
            }]
        });

        optimize_inline_data_images_with_threshold(&mut body, true, 1).unwrap();

        let inline_data = &body["candidates"][0]["content"]["parts"][0]["inlineData"];
        assert_eq!(inline_data["mimeType"], "image/jpeg");
        assert_ne!(inline_data["data"], png_base64);
    }

    #[test]
    fn optimize_inline_data_images_normalizes_mime_without_reencoding_unchanged_data() {
        let png_base64 =
            base64::engine::general_purpose::STANDARD.encode([137_u8, 80, 78, 71, 13, 10, 26, 10]);
        let mut body = json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "inlineData": {
                            "mimeType": " IMAGE/PNG ",
                            "data": png_base64
                        }
                    }]
                }
            }]
        });

        optimize_inline_data_images_with_threshold(&mut body, true, 1024).unwrap();

        let inline_data = &body["candidates"][0]["content"]["parts"][0]["inlineData"];
        assert_eq!(inline_data["mimeType"], "image/png");
        assert_eq!(inline_data["data"], png_base64);
    }

    #[test]
    fn optimize_inline_data_images_preserves_transparent_png_alongside_opaque_png() {
        let opaque = image::RgbImage::from_fn(128, 128, |x, y| {
            image::Rgb([
                ((x * 31 + y * 17) % 255) as u8,
                ((x * 13 + y * 29) % 255) as u8,
                ((x * 7 + y * 47) % 255) as u8,
            ])
        });
        let mut opaque_png = Vec::new();
        image::DynamicImage::ImageRgb8(opaque)
            .write_to(&mut Cursor::new(&mut opaque_png), image::ImageFormat::Png)
            .unwrap();
        let opaque_b64 = base64::engine::general_purpose::STANDARD.encode(&opaque_png);

        let transparent = image::RgbaImage::from_fn(128, 128, |x, y| {
            let alpha = if x < 32 { 0 } else { 255 };
            image::Rgba([
                ((x * 31 + y * 17) % 255) as u8,
                ((x * 13 + y * 29) % 255) as u8,
                ((x * 7 + y * 47) % 255) as u8,
                alpha,
            ])
        });
        let mut transparent_png = Vec::new();
        image::DynamicImage::ImageRgba8(transparent)
            .write_to(
                &mut Cursor::new(&mut transparent_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        let transparent_b64 = base64::engine::general_purpose::STANDARD.encode(&transparent_png);

        let mut body = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        {
                            "inlineData": {
                                "mimeType": "image/png",
                                "data": opaque_b64
                            }
                        },
                        {
                            "inlineData": {
                                "mimeType": "image/png",
                                "data": transparent_b64
                            }
                        }
                    ]
                }
            }]
        });

        optimize_inline_data_images_with_threshold(&mut body, true, 1).unwrap();

        let parts = body["candidates"][0]["content"]["parts"]
            .as_array()
            .unwrap();
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/jpeg");
        assert_ne!(parts[0]["inlineData"]["data"], opaque_b64);
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["inlineData"]["data"], transparent_b64);
    }
}
