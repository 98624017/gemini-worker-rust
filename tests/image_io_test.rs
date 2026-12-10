use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header::CONTENT_TYPE};
use axum::routing::get;
use bytes::Bytes as RawBytes;
use futures_util::stream;
use image::ColorType;
use image::ImageEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use tokio::net::TcpListener;
use tokio::time::Duration;

#[tokio::test]
async fn rejects_images_over_max_size() {
    let result =
        rust_sync_proxy::image_io::enforce_max_size(35 * 1024 * 1024 + 1, 35 * 1024 * 1024);
    assert!(result.is_err());
}

#[tokio::test]
async fn fetch_image_rejects_when_content_length_exceeds_limit() {
    let app = Router::new().route("/image.png", get(serve_small_png));
    let address = spawn_server(app).await;

    let err = rust_sync_proxy::image_io::fetch_image_as_inline_data_with_options(
        &reqwest::Client::new(),
        &format!("http://{address}/image.png"),
        3,
        true,
    )
    .await
    .unwrap_err();

    let err_text = err.to_string();
    assert!(err_text.contains("image too large:"), "{err_text}");
    assert!(err_text.contains("> 3"), "{err_text}");
}

#[tokio::test]
async fn fetch_image_rejects_stream_when_size_exceeds_limit_without_content_length() {
    let request_count = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/stream.png", get(serve_chunked_png))
        .with_state(request_count.clone());
    let address = spawn_server(app).await;

    let err = rust_sync_proxy::image_io::fetch_image_as_inline_data_with_options(
        &reqwest::Client::new(),
        &format!("http://{address}/stream.png"),
        5,
        true,
    )
    .await
    .unwrap_err();

    let err_text = err.to_string();
    assert!(err_text.contains("image too large:"), "{err_text}");
    assert!(err_text.contains("> 5"), "{err_text}");
    assert_eq!(request_count.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn png_to_webp_failure_falls_back_to_original_bytes() {
    let original = vec![7_u8; rust_sync_proxy::image_io::REQUEST_PNG_WEBP_THRESHOLD_BYTES + 1];
    let fetched = rust_sync_proxy::image_io::FetchedInlineData {
        mime_type: "image/png".to_string(),
        bytes: RawBytes::from(original.clone()),
    };

    let optimized = rust_sync_proxy::image_io::maybe_convert_large_png_to_lossless_webp(fetched)
        .await
        .unwrap();

    assert_eq!(optimized.mime_type, "image/png");
    assert_eq!(optimized.bytes, RawBytes::from(original));
}

#[tokio::test]
async fn png_to_webp_timeout_falls_back_to_original_bytes() {
    let original = noisy_png_bytes(2048, 1536);
    let fetched = rust_sync_proxy::image_io::FetchedInlineData {
        mime_type: "image/png".to_string(),
        bytes: RawBytes::from(original.clone()),
    };

    let optimized =
        rust_sync_proxy::image_io::maybe_convert_large_png_to_lossless_webp_with_timeout(
            fetched,
            Duration::from_nanos(1),
        )
        .await
        .unwrap();

    assert_eq!(optimized.mime_type, "image/png");
    assert_eq!(optimized.bytes, RawBytes::from(original));
}

#[test]
fn compression_result_marks_disabled_optimization_as_unchanged() {
    let original = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let optimized = rust_sync_proxy::image_io::maybe_compress_png_bytes_result(
        &original,
        "image/png",
        false,
        1,
        97,
    )
    .unwrap();

    assert!(optimized.is_unchanged());
    assert_eq!(optimized.mime_type(), "image/png");
}

#[test]
fn compression_result_marks_non_png_as_unchanged() {
    let original = b"jpeg bytes";
    let optimized = rust_sync_proxy::image_io::maybe_compress_png_bytes_result(
        original,
        "image/jpeg",
        true,
        1,
        97,
    )
    .unwrap();

    assert!(optimized.is_unchanged());
    assert_eq!(optimized.mime_type(), "image/jpeg");
}

#[test]
fn compression_result_marks_small_png_as_unchanged() {
    let original = small_png_bytes();
    let optimized = rust_sync_proxy::image_io::maybe_compress_png_bytes_result(
        &original,
        " image/png ",
        true,
        original.len(),
        97,
    )
    .unwrap();

    assert!(optimized.is_unchanged());
    assert_eq!(optimized.mime_type(), "image/png");
}

#[test]
fn compression_result_marks_png_as_unchanged_when_jpeg_is_not_smaller() {
    let original = small_png_bytes();
    let optimized = rust_sync_proxy::image_io::maybe_compress_png_bytes_result(
        &original,
        "image/png",
        true,
        1,
        97,
    )
    .unwrap();

    assert!(optimized.is_unchanged());
    assert_eq!(optimized.mime_type(), "image/png");
}

#[test]
fn compression_only_reencodes_opaque_png() {
    use rust_sync_proxy::image_io::maybe_compress_png_bytes_with_threshold;

    let translucent_alpha_16 = (u16::MAX - 1).to_ne_bytes();
    for (color, translucent_alpha) in [
        (ColorType::Rgba8, &[254][..]),
        (ColorType::La8, &[254]),
        (ColorType::Rgba16, &translucent_alpha_16),
        (ColorType::La16, &translucent_alpha_16),
    ] {
        let mut opaque_pixel = vec![0; usize::from(color.bytes_per_pixel())];
        let alpha_start = opaque_pixel.len() - translucent_alpha.len();
        opaque_pixel[alpha_start..].fill(255);

        for (alpha, expected_mime) in [
            (&opaque_pixel[alpha_start..], "image/jpeg"),
            (translucent_alpha, "image/png"),
        ] {
            let mut pixels = opaque_pixel.repeat(32 * 32);
            let last_alpha_start = pixels.len() - alpha.len();
            pixels[last_alpha_start..].copy_from_slice(alpha);
            let mut png = Vec::new();
            PngEncoder::new_with_quality(
                &mut png,
                CompressionType::Uncompressed,
                FilterType::NoFilter,
            )
            .write_image(&pixels, 32, 32, color.into())
            .unwrap();

            let optimized =
                maybe_compress_png_bytes_with_threshold(&png, "image/png", true, 1).unwrap();
            assert_eq!(
                optimized.mime_type, expected_mime,
                "{color:?}, alpha {alpha:?}"
            );
            if expected_mime == "image/png" {
                assert_eq!(optimized.bytes.as_ref(), png.as_slice());
            }
        }
    }
}

async fn serve_small_png() -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
    (
        StatusCode::OK,
        headers,
        vec![137, 80, 78, 71, 13, 10, 26, 10],
    )
}

async fn serve_chunked_png(
    State(request_count): State<Arc<AtomicUsize>>,
) -> (StatusCode, HeaderMap, Body) {
    request_count.fetch_add(1, Ordering::Relaxed);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
    let chunks = vec![
        Ok::<Bytes, Infallible>(Bytes::from_static(&[137, 80, 78, 71])),
        Ok::<Bytes, Infallible>(Bytes::from_static(&[13, 10, 26, 10])),
    ];
    (
        StatusCode::OK,
        headers,
        Body::from_stream(stream::iter(chunks)),
    )
}

async fn spawn_server(app: Router) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    address
}

fn small_png_bytes() -> Vec<u8> {
    let rgba = [255_u8, 0, 0, 255];
    let mut encoded = Vec::new();
    PngEncoder::new(&mut encoded)
        .write_image(&rgba, 1, 1, ColorType::Rgba8.into())
        .unwrap();
    encoded
}

fn noisy_png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut rgba = vec![0_u8; (width as usize) * (height as usize) * 4];
    for (index, byte) in rgba.iter_mut().enumerate() {
        *byte = ((index * 31 + 17) % 251) as u8;
    }

    let mut encoded = Vec::new();
    PngEncoder::new_with_quality(&mut encoded, CompressionType::Fast, FilterType::NoFilter)
        .write_image(&rgba, width, height, ColorType::Rgba8.into())
        .unwrap();
    assert!(
        encoded.len() > rust_sync_proxy::image_io::REQUEST_PNG_WEBP_THRESHOLD_BYTES,
        "png too small: {}",
        encoded.len()
    );
    encoded
}
