use anyhow::Result;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

use super::{UNSIGNED_PAYLOAD_HASH, hmac_sha256, sha256_hex};

const ALGORITHM: &str = "OSS4-HMAC-SHA256";
const SERVICE: &str = "oss";
const SCOPE_SUFFIX: &str = "aliyun_v4_request";

pub(super) fn sign_put_headers(
    bucket: &str,
    object_path: &str,
    mime_type: &str,
    region: &str,
    access_key_id: &str,
    access_key_secret: &str,
    now: OffsetDateTime,
) -> Result<HeaderMap> {
    let now = now.to_offset(UtcOffset::UTC);
    let oss_date = now.format(format_description!(
        "[year][month][day]T[hour][minute][second]Z"
    ))?;
    let date_stamp = now.format(format_description!("[year][month][day]"))?;

    // 签名使用包含桶名的规范路径，并保留空的 AdditionalHeaders 行。
    let canonical_request = format!(
        "PUT\n/{bucket}{object_path}\n\n\
         content-type:{}\n\
         x-oss-content-sha256:{UNSIGNED_PAYLOAD_HASH}\n\
         x-oss-date:{oss_date}\n\n\n{UNSIGNED_PAYLOAD_HASH}",
        mime_type.trim(),
    );
    let scope = format!("{date_stamp}/{region}/{SERVICE}/{SCOPE_SUFFIX}");
    let string_to_sign = format!(
        "{ALGORITHM}\n{oss_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes()),
    );
    let date_key = hmac_sha256(
        format!("aliyun_v4{access_key_secret}").as_bytes(),
        &date_stamp,
    )?;
    let region_key = hmac_sha256(&date_key, region)?;
    let service_key = hmac_sha256(&region_key, SERVICE)?;
    let signing_key = hmac_sha256(&service_key, SCOPE_SUFFIX)?;
    let signature = hex::encode(hmac_sha256(&signing_key, &string_to_sign)?);

    let mut authorization = HeaderValue::from_str(&format!(
        "{ALGORITHM} Credential={access_key_id}/{scope}, Signature={signature}",
    ))?;
    authorization.set_sensitive(true);

    let mut headers = HeaderMap::with_capacity(3);
    headers.insert(AUTHORIZATION, authorization);
    headers.insert("x-oss-date", HeaderValue::from_str(&oss_date)?);
    headers.insert(
        "x-oss-content-sha256",
        HeaderValue::from_static(UNSIGNED_PAYLOAD_HASH),
    );
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::sign_put_headers;
    use reqwest::header::AUTHORIZATION;
    use time::macros::datetime;

    #[test]
    fn oss_put_headers_match_v4_signature_vector() {
        let headers = sign_put_headers(
            "examplebucket",
            "/exampleobject",
            "text/plain",
            "cn-hangzhou",
            "yourAccessKeyId",
            "yourAccessKeySecret",
            datetime!(2025-04-11 06:41:24 UTC),
        )
        .unwrap();

        assert_eq!(headers["x-oss-date"], "20250411T064124Z");
        assert_eq!(headers["x-oss-content-sha256"], "UNSIGNED-PAYLOAD");
        assert_eq!(
            headers[AUTHORIZATION],
            "OSS4-HMAC-SHA256 Credential=yourAccessKeyId/20250411/cn-hangzhou/oss/aliyun_v4_request, Signature=78f2edeecf3e2ae9b8799718a92cfddc7e93b00a1593b59b81d1b8f018288fa9"
        );
        assert!(headers[AUTHORIZATION].is_sensitive());
    }
}
