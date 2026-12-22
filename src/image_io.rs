use std::io::Cursor;
use std::net::IpAddr;

use anyhow::{Result, anyhow, ensure};
use bytes::{Bytes, BytesMut};
use image::DynamicImage;
use image::ExtendedColorType;
use image::ImageDecoder;
use image::ImageEncoder;
use image::ImageFormat;
use image::ImageReader;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use jpeg_encoder::{ColorType as JpegColorType, Encoder as JpegEncoder, SamplingFactor};
use reqwest::header::CONTENT_TYPE;
use url::Url;

use crate::blob_runtime::{BlobHandle, BlobRuntime};

pub const DEFAULT_MAX_IMAGE_BYTES: usize = 35 * 1024 * 1024;
pub const REQUEST_MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const REQUEST_PNG_WEBP_THRESHOLD_BYTES: usize = 10 * 1024 * 1024;
pub const REQUEST_PNG_WEBP_OPTIMIZATION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(15);
pub const PNG_COMPRESSION_THRESHOLD_BYTES: usize = 15 * 1024 * 1024;
pub const DEFAULT_JPEG_QUALITY: u8 = 97;

const MAX_RESIZE_EDGE: u32 = 8192;
// 允许长图单边达到 8192，保留原 4096 方图的输出像素预算。
const MAX_RESIZE_TARGET_PIXELS: u32 = 4096 * 4096;
const MAX_RESIZE_DECODE_BYTES: u64 = 128 * 1024 * 1024;
const NB3_MAX_INPUT_PIXELS: u64 = 67_108_864;

#[derive(Clone, Debug)]
pub struct FetchedInlineData {
    pub mime_type: String,
    pub bytes: Bytes,
}

#[derive(Clone, Debug)]
pub struct OptimizedImage {
    pub mime_type: String,
    pub bytes: Bytes,
}

#[derive(Clone, Debug)]
pub enum ImageOptimizationResult {
    Unchanged { mime_type: String },
    Reencoded { mime_type: String, bytes: Bytes },
}

impl ImageOptimizationResult {
    pub fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged { .. })
    }

    pub fn mime_type(&self) -> &str {
        match self {
            Self::Unchanged { mime_type } | Self::Reencoded { mime_type, .. } => mime_type,
        }
    }

    pub fn into_optimized_image(self, original: &[u8]) -> OptimizedImage {
        match self {
            Self::Unchanged { mime_type } => OptimizedImage {
                mime_type,
                bytes: Bytes::copy_from_slice(original),
            },
            Self::Reencoded { mime_type, bytes } => OptimizedImage { mime_type, bytes },
        }
    }
}

#[derive(Clone, Debug)]
pub struct FetchedBlob {
    pub mime_type: String,
    pub blob: BlobHandle,
}

#[derive(Clone, Debug)]
pub(crate) enum ImageFetchError {
    Status(reqwest::StatusCode),
    InvalidUrl,
    TooLarge { actual: u64, limit: usize },
    Timeout,
    Other,
}

impl ImageFetchError {
    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        if let Some(cause) = error.downcast_ref::<Self>() {
            cause.clone()
        } else if error.is::<url::ParseError>() {
            Self::InvalidUrl
        } else if error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_timeout())
        {
            Self::Timeout
        } else {
            Self::Other
        }
    }
}

impl std::fmt::Display for ImageFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(status) => write!(f, "image fetch failed with status {status}"),
            Self::InvalidUrl => f.write_str("invalid image url"),
            Self::TooLarge { actual, limit } => write!(f, "image too large: {actual} > {limit}"),
            Self::Timeout => f.write_str("inlineData 图片抓取超时"),
            Self::Other => f.write_str("image download failed"),
        }
    }
}

impl std::error::Error for ImageFetchError {}

pub fn enforce_max_size(actual: usize, limit: usize) -> Result<()> {
    enforce_max_size_u64(actual as u64, limit)
}

pub async fn fetch_image_as_inline_data(
    client: &reqwest::Client,
    raw_url: &str,
    max_image_bytes: usize,
) -> Result<FetchedInlineData> {
    fetch_image_as_inline_data_with_options(client, raw_url, max_image_bytes, false).await
}

pub async fn fetch_image_as_inline_data_with_options(
    client: &reqwest::Client,
    raw_url: &str,
    max_image_bytes: usize,
    allow_private_networks: bool,
) -> Result<FetchedInlineData> {
    let parsed = Url::parse(raw_url)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().unwrap_or_default().is_empty()
    {
        return Err(ImageFetchError::InvalidUrl.into());
    }
    if !allow_private_networks && is_forbidden_fetch_target(&parsed) {
        return Err(ImageFetchError::InvalidUrl.into());
    }

    let response = client.get(parsed).send().await?;
    if !response.status().is_success() {
        return Err(ImageFetchError::Status(response.status()).into());
    }
    if let Some(content_length) = response.content_length() {
        enforce_max_size_u64(content_length, max_image_bytes)?;
    }

    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut total_bytes = 0_usize;
    let mut bytes = BytesMut::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await? {
        total_bytes += chunk.len();
        enforce_max_size(total_bytes, max_image_bytes)?;
        bytes.extend_from_slice(&chunk);
    }

    Ok(FetchedInlineData {
        mime_type: normalize_image_mime_type(content_type.as_deref(), raw_url),
        bytes: bytes.freeze(),
    })
}

pub async fn fetch_image_into_blob(
    client: &reqwest::Client,
    runtime: &BlobRuntime,
    raw_url: &str,
    max_image_bytes: usize,
    allow_private_networks: bool,
) -> Result<FetchedBlob> {
    let fetched = fetch_image_as_inline_data_with_options(
        client,
        raw_url,
        max_image_bytes,
        allow_private_networks,
    )
    .await?;
    let fetched = maybe_convert_large_png_to_lossless_webp_with_timeout(
        fetched,
        REQUEST_PNG_WEBP_OPTIMIZATION_TIMEOUT,
    )
    .await?;
    let FetchedInlineData { mime_type, bytes } = fetched;
    let blob = runtime.store_shared_bytes(bytes, mime_type.clone()).await?;

    Ok(FetchedBlob { mime_type, blob })
}

pub async fn maybe_convert_large_png_to_lossless_webp_with_timeout(
    fetched: FetchedInlineData,
    timeout: std::time::Duration,
) -> Result<FetchedInlineData> {
    if timeout.is_zero() {
        return maybe_convert_large_png_to_lossless_webp(fetched).await;
    }

    let fallback = fetched.clone();
    match tokio::time::timeout(timeout, maybe_convert_large_png_to_lossless_webp(fetched)).await {
        Ok(result) => result,
        Err(_) => Ok(fallback),
    }
}

pub async fn maybe_convert_large_png_to_lossless_webp(
    fetched: FetchedInlineData,
) -> Result<FetchedInlineData> {
    let fallback = fetched.clone();
    tokio::task::spawn_blocking(move || maybe_convert_large_png_to_lossless_webp_sync(fetched))
        .await
        .map_err(|err| anyhow!("request image optimization task failed: {err}"))
        .map(|optimized| optimized.unwrap_or(fallback))
}

fn maybe_convert_large_png_to_lossless_webp_sync(
    fetched: FetchedInlineData,
) -> Result<FetchedInlineData> {
    let optimized = maybe_convert_png_bytes_to_lossless_webp_with_threshold(
        &fetched.bytes,
        &fetched.mime_type,
        REQUEST_PNG_WEBP_THRESHOLD_BYTES,
    )?;

    Ok(FetchedInlineData {
        mime_type: optimized.mime_type,
        bytes: optimized.bytes,
    })
}

pub fn hostname_matches_domain_patterns(hostname: &str, patterns: &[String]) -> bool {
    let hostname = hostname.trim().to_ascii_lowercase();
    if hostname.is_empty() {
        return false;
    }

    patterns.iter().any(|pattern| {
        let pattern = pattern.trim().to_ascii_lowercase();
        if pattern.is_empty() {
            return false;
        }

        if let Some(suffix) = pattern.strip_prefix('.') {
            hostname == suffix || hostname.ends_with(&pattern)
        } else {
            hostname == pattern
        }
    })
}

pub fn is_forbidden_fetch_target(url: &Url) -> bool {
    let hostname = url.host_str().unwrap_or_default().trim_end_matches('.');
    if hostname.eq_ignore_ascii_case("localhost") {
        return true;
    }

    // URL 中的 IPv6 带方括号，映射的 IPv4 地址也需要按原地址检查。
    match hostname
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .map(|ip| ip.to_canonical())
    {
        Ok(IpAddr::V4(ip)) => {
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()
        }
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
        }
        Err(_) => false,
    }
}

pub fn normalize_image_mime_type(content_type: Option<&str>, raw_url: &str) -> String {
    let normalized = content_type
        .unwrap_or("image/png")
        .split(';')
        .next()
        .unwrap_or("image/png")
        .trim()
        .to_ascii_lowercase();

    if normalized == "application/octet-stream" || normalized.is_empty() {
        return guess_image_mime_type_from_url(raw_url);
    }
    normalized
}

pub fn sniff_image_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    None
}

pub(crate) fn resize_to_png(input: Bytes, width: u32, height: u32) -> Result<Bytes> {
    ensure!(
        (1..=MAX_RESIZE_EDGE).contains(&width)
            && (1..=MAX_RESIZE_EDGE).contains(&height)
            && width * height <= MAX_RESIZE_TARGET_PIXELS,
        "invalid output image dimensions"
    );
    let format = image::guess_format(&input)?;
    ensure!(
        matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
        ),
        "unsupported image format"
    );
    let mut reader = ImageReader::with_format(Cursor::new(&input), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_RESIZE_EDGE);
    limits.max_image_height = Some(MAX_RESIZE_EDGE);
    limits.max_alloc = Some(MAX_RESIZE_DECODE_BYTES);
    reader.limits(limits);
    let mut image = reader.decode()?;
    let (source_width, source_height) = (image.width(), image.height());
    if (source_width, source_height) == (width, height) && format == ImageFormat::Png {
        return Ok(input);
    }
    drop(input);

    if (source_width, source_height) != (width, height) {
        // 先裁切，避免极端长宽比产生过大的缩放中间图。
        let scaled_edge = |edge: u32, numerator: u32, denominator: u32| {
            let denominator = u64::from(denominator);
            (u64::from(edge) * u64::from(numerator) + denominator / 2) / denominator
        };
        let crop_width =
            scaled_edge(source_height, width, height).clamp(1, u64::from(source_width)) as u32;
        let crop_height =
            scaled_edge(source_width, height, width).clamp(1, u64::from(source_height)) as u32;
        if (crop_width, crop_height) != (source_width, source_height) {
            image = image.crop_imm(
                (source_width - crop_width) / 2,
                (source_height - crop_height) / 2,
                crop_width,
                crop_height,
            );
        }
        if (crop_width, crop_height) != (width, height) {
            image = image.resize_exact(width, height, FilterType::Lanczos3);
        }
    }

    let mut encoded = Vec::new();
    image.write_with_encoder(PngEncoder::new(&mut encoded))?;
    Ok(Bytes::from(encoded))
}

pub fn maybe_compress_png_bytes(
    bytes: &[u8],
    mime_type: &str,
    enabled: bool,
) -> Result<OptimizedImage> {
    maybe_compress_png_bytes_with_options(
        bytes,
        mime_type,
        enabled,
        PNG_COMPRESSION_THRESHOLD_BYTES,
        DEFAULT_JPEG_QUALITY,
    )
}

pub fn maybe_compress_png_bytes_with_threshold(
    bytes: &[u8],
    mime_type: &str,
    enabled: bool,
    threshold_bytes: usize,
) -> Result<OptimizedImage> {
    maybe_compress_png_bytes_with_options(
        bytes,
        mime_type,
        enabled,
        threshold_bytes,
        DEFAULT_JPEG_QUALITY,
    )
}

pub fn maybe_compress_png_bytes_with_options(
    bytes: &[u8],
    mime_type: &str,
    enabled: bool,
    threshold_bytes: usize,
    jpeg_quality: u8,
) -> Result<OptimizedImage> {
    maybe_compress_png_bytes_result(bytes, mime_type, enabled, threshold_bytes, jpeg_quality)
        .map(|result| result.into_optimized_image(bytes))
}

fn has_nonopaque_alpha<T: PartialEq>(
    samples: &[T],
    pixel_stride: usize,
    alpha_width: usize,
    opaque: T,
) -> bool {
    samples.chunks_exact(pixel_stride).any(|pixel| {
        pixel[pixel_stride - alpha_width..]
            .iter()
            .any(|value| *value != opaque)
    })
}

fn has_transparent_pixels(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageLumaA8(image) => has_nonopaque_alpha(image.as_raw(), 2, 1, u8::MAX),
        DynamicImage::ImageRgba8(image) => has_nonopaque_alpha(image.as_raw(), 4, 1, u8::MAX),
        DynamicImage::ImageLumaA16(image) => has_nonopaque_alpha(image.as_raw(), 2, 1, u16::MAX),
        DynamicImage::ImageRgba16(image) => has_nonopaque_alpha(image.as_raw(), 4, 1, u16::MAX),
        _ => false,
    }
}

fn check_nb3_pixel_count(width: u32, height: u32) -> Result<()> {
    ensure!(
        u64::from(width) * u64::from(height) <= NB3_MAX_INPUT_PIXELS,
        "upscale reference exceeds {NB3_MAX_INPUT_PIXELS} pixels"
    );
    Ok(())
}

fn inspect_upscale_png(bytes: &[u8], check_alpha: bool) -> Result<bool> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    if check_alpha {
        decoder.set_transformations(png::Transformations::EXPAND);
    }
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let mut reader = decoder.read_info()?;
    let (color, depth) = reader.output_color_type();
    let scan_alpha =
        check_alpha && matches!(color, png::ColorType::GrayscaleAlpha | png::ColorType::Rgba);
    check_nb3_pixel_count(reader.info().width, reader.info().height)?;
    let sample_bytes = if depth == png::BitDepth::Sixteen {
        2
    } else {
        1
    };
    let pixel_bytes = color.samples() * sample_bytes;
    let mut transparent = false;
    // 所有档位都读完像素和结束块，Adam7 也无需拼回完整画布。
    while let Some(row) = reader.next_interlaced_row()? {
        if scan_alpha && !transparent {
            transparent = has_nonopaque_alpha(row.data(), pixel_bytes, sample_bytes, u8::MAX);
        }
    }
    reader.finish()?;
    Ok(transparent)
}

pub(crate) fn upscale_image_format(mime: &str) -> Option<ImageFormat> {
    match mime {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::WebP),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

pub(crate) fn inspect_upscale_reference(
    bytes: &[u8],
    format: ImageFormat,
    check_alpha: bool,
) -> Result<bool> {
    if format == ImageFormat::Png {
        return inspect_upscale_png(bytes, check_alpha);
    }
    // JPEG 解码器对丢失结尾的文件容错，超分提交前还要确认图像已经结束。
    if format == ImageFormat::Jpeg {
        ensure!(
            bytes.windows(2).rev().any(|pair| pair == [0xff, 0xd9]),
            "incomplete JPEG"
        );
    }
    let decoder = ImageReader::with_format(Cursor::new(bytes), format).into_decoder()?;
    let (width, height) = decoder.dimensions();
    check_nb3_pixel_count(width, height)?;
    let image = DynamicImage::from_decoder(decoder)?;
    Ok(check_alpha && format == ImageFormat::WebP && has_transparent_pixels(&image))
}

pub fn maybe_compress_png_bytes_result(
    bytes: &[u8],
    mime_type: &str,
    enabled: bool,
    threshold_bytes: usize,
    jpeg_quality: u8,
) -> Result<ImageOptimizationResult> {
    let normalized_mime = mime_type.trim().to_ascii_lowercase();
    if !enabled || normalized_mime != "image/png" || bytes.len() <= threshold_bytes {
        return Ok(ImageOptimizationResult::Unchanged {
            mime_type: normalized_mime,
        });
    }

    let dynamic = image::load_from_memory_with_format(bytes, ImageFormat::Png)?;
    if has_transparent_pixels(&dynamic) {
        return Ok(ImageOptimizationResult::Unchanged {
            mime_type: normalized_mime,
        });
    }

    let rgb = dynamic.to_rgb8();
    let width = u16::try_from(rgb.width()).map_err(|_| anyhow!("image width too large"))?;
    let height = u16::try_from(rgb.height()).map_err(|_| anyhow!("image height too large"))?;

    let mut encoded = Vec::new();
    let mut encoder = JpegEncoder::new(&mut encoded, jpeg_quality);
    encoder.set_sampling_factor(SamplingFactor::R_4_4_4);
    encoder.encode(rgb.as_raw(), width, height, JpegColorType::Rgb)?;

    if encoded.len() >= bytes.len() {
        return Ok(ImageOptimizationResult::Unchanged {
            mime_type: normalized_mime,
        });
    }

    Ok(ImageOptimizationResult::Reencoded {
        mime_type: "image/jpeg".to_string(),
        bytes: Bytes::from(encoded),
    })
}

pub fn maybe_convert_png_bytes_to_lossless_webp_with_threshold(
    bytes: &[u8],
    mime_type: &str,
    threshold_bytes: usize,
) -> Result<OptimizedImage> {
    let normalized_mime = mime_type.trim().to_ascii_lowercase();
    if normalized_mime != "image/png" || bytes.len() <= threshold_bytes {
        return Ok(OptimizedImage {
            mime_type: normalized_mime,
            bytes: Bytes::copy_from_slice(bytes),
        });
    }

    let dynamic = image::load_from_memory_with_format(bytes, ImageFormat::Png)?;
    // WebP 的 8 位 Alpha 会把部分接近满值的 16 位透明像素舍入为不透明。
    if matches!(
        &dynamic,
        DynamicImage::ImageLumaA16(_) | DynamicImage::ImageRgba16(_)
    ) && has_transparent_pixels(&dynamic)
    {
        return Ok(OptimizedImage {
            mime_type: normalized_mime,
            bytes: Bytes::copy_from_slice(bytes),
        });
    }
    let rgba = dynamic.to_rgba8();
    let mut encoded = Vec::new();
    WebPEncoder::new_lossless(&mut encoded).write_image(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
        ExtendedColorType::Rgba8,
    )?;

    if encoded.len() >= bytes.len() {
        return Ok(OptimizedImage {
            mime_type: normalized_mime,
            bytes: Bytes::copy_from_slice(bytes),
        });
    }

    Ok(OptimizedImage {
        mime_type: "image/webp".to_string(),
        bytes: Bytes::from(encoded),
    })
}

fn guess_image_mime_type_from_url(raw_url: &str) -> String {
    let lower = raw_url.to_ascii_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        return "image/jpeg".to_string();
    }
    if lower.ends_with(".webp") {
        return "image/webp".to_string();
    }
    if lower.ends_with(".gif") {
        return "image/gif".to_string();
    }
    "image/png".to_string()
}

fn enforce_max_size_u64(actual: u64, limit: usize) -> Result<()> {
    if actual > limit as u64 {
        return Err(ImageFetchError::TooLarge { actual, limit }.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use bytes::Bytes;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, Rgb, RgbImage};

    use super::{
        DEFAULT_JPEG_QUALITY, inspect_upscale_reference, maybe_compress_png_bytes_with_options,
        maybe_compress_png_bytes_with_threshold,
        maybe_convert_png_bytes_to_lossless_webp_with_threshold, resize_to_png,
    };

    #[test]
    fn mai_token_nb3_upscale_detects_real_alpha_in_png_and_webp() {
        for format in [ImageFormat::Png, ImageFormat::WebP] {
            for alpha in [u8::MAX, u8::MAX - 1] {
                let image = image::RgbaImage::from_fn(2, 1, |x, _| {
                    image::Rgba([1, 2, 3, if x == 0 { u8::MAX } else { alpha }])
                });
                let mut encoded = Vec::new();
                image
                    .write_to(&mut Cursor::new(&mut encoded), format)
                    .unwrap();
                assert_eq!(
                    inspect_upscale_reference(&encoded, format, true).unwrap(),
                    alpha < u8::MAX
                );
            }
        }
    }

    #[test]
    fn mai_token_nb3_upscale_accepts_opaque_png_above_128_mib_decoded() {
        let (width, height) = (8192, 4097);
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, width, height);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::One);
            encoder.set_palette([10, 20, 30, 40, 50, 60].as_slice());
            encoder.set_trns([255, 0].as_slice());
            let mut writer = encoder.write_header().unwrap();
            // 只用了不透明色，位图本身占 4 MiB，展开 RGBA 超过 128 MiB。
            writer
                .write_image_data(&vec![0; (width / 8 * height) as usize])
                .unwrap();
        }
        assert!(!inspect_upscale_reference(&encoded, ImageFormat::Png, true).unwrap());
    }

    #[test]
    fn mai_token_nb3_upscale_preserves_nearly_opaque_16bit_png_during_materialization() {
        let rgba = image::ImageBuffer::from_pixel(128, 128, image::Rgba([1, 2, 3, u16::MAX - 1]));
        let gray = image::ImageBuffer::from_pixel(128, 128, image::LumaA([1, u16::MAX - 1]));
        for image in [
            DynamicImage::ImageRgba16(rgba),
            DynamicImage::ImageLumaA16(gray),
        ] {
            let mut encoded = Vec::new();
            image
                .write_to(&mut Cursor::new(&mut encoded), ImageFormat::Png)
                .unwrap();
            let optimized =
                maybe_convert_png_bytes_to_lossless_webp_with_threshold(&encoded, "image/png", 1)
                    .unwrap();
            assert_eq!(optimized.mime_type, "image/png");
            assert!(inspect_upscale_reference(&optimized.bytes, ImageFormat::Png, true).unwrap());
        }
    }

    #[test]
    fn mai_token_nb3_upscale_rejects_damaged_alpha_inputs_and_invalid_jpeg_headers() {
        for (format, header) in [
            (ImageFormat::Png, b"\x89PNG\r\n\x1a\n".as_slice()),
            (ImageFormat::WebP, b"RIFF\x00\x00\x00\x00WEBP"),
            (ImageFormat::Jpeg, b"\xff\xd8\xff"),
        ] {
            assert!(inspect_upscale_reference(header, format, true).is_err());
        }
    }

    #[test]
    fn resize_to_png_center_crops_supported_formats_to_exact_size() {
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(120, 60, |x, _| {
            Rgb(match x {
                0..24 => [255, 0, 0],
                24..96 => [0, 255, 0],
                _ => [0, 0, 255],
            })
        }));
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let mut input = Vec::new();
            image.write_to(Cursor::new(&mut input), format).unwrap();

            let output = resize_to_png(Bytes::from(input), 30, 30).unwrap();
            let decoded = image::load_from_memory_with_format(&output, ImageFormat::Png)
                .unwrap()
                .into_rgb8();
            assert_eq!(decoded.dimensions(), (30, 30));
            assert!(
                decoded
                    .pixels()
                    .all(|pixel| pixel[0] < 64 && pixel[1] > 200 && pixel[2] < 64),
                "uncropped edges from {format:?}"
            );
        }
    }

    #[test]
    fn resize_to_png_keeps_matching_png_bytes() {
        let mut input = Vec::new();
        PngEncoder::new_with_quality(&mut input, CompressionType::Best, FilterType::NoFilter)
            .write_image(&[255; 12], 2, 2, ExtendedColorType::Rgb8)
            .unwrap();
        let input = Bytes::from(input);

        assert_eq!(resize_to_png(input.clone(), 2, 2).unwrap(), input);
    }

    #[test]
    fn resize_to_png_rejects_invalid_or_oversized_images() {
        let png_signature = Bytes::from_static(b"\x89PNG\r\n\x1a\n");
        assert!(resize_to_png(png_signature, 2, 2).is_err());

        let mut input = Vec::new();
        let image = image::GrayImage::new(8193, 1);
        image
            .write_to(&mut Cursor::new(&mut input), ImageFormat::Png)
            .unwrap();
        assert!(resize_to_png(Bytes::from(input), 2, 2).is_err());
    }

    #[test]
    fn resize_to_png_allows_long_edges_without_increasing_pixel_budget() {
        let mut input = Vec::new();
        DynamicImage::new_rgb8(32, 2)
            .write_to(&mut Cursor::new(&mut input), ImageFormat::Png)
            .unwrap();
        let input = Bytes::from(input);
        for (w, h) in [(8192, 1), (1, 8192)] {
            let output = resize_to_png(input.clone(), w, h).unwrap();
            let image = image::load_from_memory(&output).unwrap();
            assert_eq!((image.width(), image.height()), (w, h));
        }
        assert!(resize_to_png(input.clone(), 8193, 1).is_err());
        assert!(resize_to_png(input, 8192, 2049).is_err());
    }

    #[test]
    fn large_png_can_be_reencoded_to_jpeg_when_compression_enabled() {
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

        let optimized =
            maybe_compress_png_bytes_with_threshold(&png, "image/png", true, 1).unwrap();

        assert_eq!(optimized.mime_type, "image/jpeg");
        assert!(optimized.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    }

    #[test]
    fn higher_jpeg_quality_produces_larger_reencoded_output() {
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

        let lower_quality =
            maybe_compress_png_bytes_with_options(&png, "image/png", true, 1, 90).unwrap();
        let default_quality =
            maybe_compress_png_bytes_with_options(&png, "image/png", true, 1, DEFAULT_JPEG_QUALITY)
                .unwrap();

        assert_eq!(lower_quality.mime_type, "image/jpeg");
        assert_eq!(default_quality.mime_type, "image/jpeg");
        assert!(default_quality.bytes.len() > lower_quality.bytes.len());
    }
}
