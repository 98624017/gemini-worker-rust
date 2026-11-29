use bytes::Bytes;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder};
use rand::{RngCore, SeedableRng, rngs::StdRng};

pub fn png(size: usize) -> Bytes {
    assert!(size >= 256, "fixture must have space for PNG headers");
    let pixel_budget = size - size / 64 - 128;
    let width = pixel_budget.isqrt();
    let height = pixel_budget / width;
    let mut rng = StdRng::seed_from_u64(42);
    let mut pixels = vec![0; width * height];
    rng.fill_bytes(&mut pixels);

    let mut encoded = Vec::with_capacity(size);
    PngEncoder::new_with_quality(&mut encoded, CompressionType::Fast, FilterType::NoFilter)
        .write_image(&pixels, width as u32, height as u32, ExtendedColorType::L8)
        .expect("encode benchmark PNG");

    // 在 IEND 前插入私有辅助块，精确控制分片边界，同时保持整张 PNG 可解码。
    let padding = size
        .checked_sub(encoded.len() + 12)
        .expect("padding budget");
    let iend = encoded.split_off(encoded.len() - 12);
    assert_eq!(&iend[4..8], b"IEND");
    encoded.extend_from_slice(&u32::try_from(padding).unwrap().to_be_bytes());
    let chunk_start = encoded.len();
    encoded.extend_from_slice(b"beNc");
    let data_start = encoded.len();
    encoded.resize(data_start + padding, 0);
    rng.fill_bytes(&mut encoded[data_start..]);

    let mut crc = u32::MAX;
    for &byte in &encoded[chunk_start..] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0xedb8_8320
            };
        }
    }
    encoded.extend_from_slice(&(!crc).to_be_bytes());
    encoded.extend_from_slice(&iend);
    assert_eq!(encoded.len(), size);
    let decoded = image::load_from_memory(&encoded).expect("decode benchmark PNG");
    assert!(
        decoded.as_bytes() == pixels.as_slice(),
        "PNG pixels changed"
    );
    Bytes::from(encoded)
}
