use anyhow::{Result, anyhow};
use serde_json::Value;

pub const MAX_INLINE_DATA_URLS: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestImageRef {
    pub json_pointer: String,
    pub url: String,
}

pub fn scan_request_image_urls(body: &Value) -> Result<Vec<RequestImageRef>> {
    Ok(scan_numbered_urls(body)?
        .into_iter()
        .map(|(_, item)| item)
        .collect())
}

pub(crate) fn scan_numbered_urls(body: &Value) -> Result<Vec<(Option<usize>, RequestImageRef)>> {
    let mut matches = Vec::new();
    let mut image_count = 0;
    walk(body, "", &mut matches, &mut image_count)?;
    Ok(matches)
}

fn walk(
    node: &Value,
    path: &str,
    matches: &mut Vec<(Option<usize>, RequestImageRef)>,
    image_count: &mut usize,
) -> Result<()> {
    match node {
        Value::Object(map) => {
            if let Some(Value::Object(inline_data)) = map.get("inlineData")
                && let Some(Value::String(data)) = inline_data.get("data")
            {
                let is_url = is_http_url(data);
                let is_image = inline_data
                    .get("mimeType")
                    .or_else(|| inline_data.get("mime_type"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|mime| !mime.is_empty())
                    .map_or(is_url, |mime| {
                        mime.split_once('/')
                            .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case("image"))
                    });
                if is_image {
                    *image_count += 1;
                }
                if is_url {
                    matches.push((
                        is_image.then_some(*image_count),
                        RequestImageRef {
                            json_pointer: format!("{path}/inlineData"),
                            url: data.clone(),
                        },
                    ));
                    if matches.len() > MAX_INLINE_DATA_URLS {
                        return Err(anyhow!("too many inlineData URLs"));
                    }
                }
            }

            for (key, child) in map {
                let child_path = format!("{path}/{}", escape_json_pointer_token(key));
                walk(child, &child_path, matches, image_count)?;
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                let child_path = format!("{path}/{index}");
                walk(child, &child_path, matches, image_count)?;
            }
        }
        _ => {}
    }

    Ok(())
}

fn escape_json_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn is_http_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}
