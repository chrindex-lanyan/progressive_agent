use super::*;

pub(crate) fn png_bytes(width: u32, height: u32, animated: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    if animated {
        encoder.set_animated(2, 0).unwrap();
    }
    let mut writer = encoder.write_header().unwrap();
    let data = vec![120; width as usize * height as usize * 3];
    writer.write_image_data(&data).unwrap();
    if animated {
        writer.write_image_data(&data).unwrap();
    }
    writer.finish().unwrap();
    bytes
}

pub(crate) fn jpeg_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut bytes)
        .encode(&[180; 2 * 3 * 3], 2, 3, image::ExtendedColorType::Rgb8)
        .unwrap();
    bytes
}

#[test]
fn png_rejects_trailing_payload_and_late_animation_chunks() {
    let bytes = png_bytes(2, 3, false);
    let mut trailing = bytes.clone();
    trailing.extend_from_slice(b"extra payload");
    assert!(inspect(&trailing).is_err());
    for kind in [b"acTL", b"fcTL", b"fdAT"] {
        let mut changed = bytes[..bytes.len() - 12].to_vec();
        // Framing alone is enough to reject an animation marker, independent
        // of decoder tolerance or the following CRC/payload validation.
        changed.extend_from_slice(&0u32.to_be_bytes());
        changed.extend_from_slice(kind);
        changed.extend_from_slice(&0u32.to_be_bytes());
        changed.extend_from_slice(&bytes[bytes.len() - 12..]);
        assert_eq!(inspect(&changed).unwrap_err(), "animated_image_unsupported");
    }
}

#[test]
fn image_original_bytes_metadata_and_inline_projection_are_bound() {
    for (bytes, media_type) in [
        (png_bytes(2, 3, false), "image/png"),
        (jpeg_bytes(), "image/jpeg"),
    ] {
        let before = bytes.clone();
        let info = inspect(&bytes).unwrap();
        assert_eq!(
            info,
            ImageInfo {
                media_type,
                width: 2,
                height: 3
            }
        );
        let input = InputImage {
            source: ImageSource {
                path: "图片/source.bin".into(),
            }
            .into(),
            asset: reference(&bytes),
            media_type: media_type.into(),
            width: 2,
            height: 3,
        };
        let inline = input.inline(&bytes).unwrap();
        inline.validate().unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&inline.data_base64)
                .unwrap(),
            bytes
        );
        assert!(
            inline
                .data_url()
                .starts_with(&format!("data:{media_type};base64,"))
        );
        assert_eq!(bytes, before);
        let original = serde_json::to_value(&inline).unwrap();
        let mut nested = original.clone();
        nested["asset"]["url"] = serde_json::json!("https://example.invalid/original.png");
        assert!(serde_json::from_value::<InlineImage>(nested).is_err());
        let mut nested = serde_json::to_value(&input).unwrap();
        nested["asset"]["unknown"] = serde_json::json!(true);
        assert!(serde_json::from_value::<InputImage>(nested).is_err());
        for (key, value) in [
            ("width", serde_json::json!(3)),
            ("height", serde_json::json!(4)),
            (
                "media_type",
                serde_json::json!(if media_type == "image/png" {
                    "image/jpeg"
                } else {
                    "image/png"
                }),
            ),
            ("data_base64", serde_json::json!("data:invalid")),
            (
                "asset",
                serde_json::json!({"sha256":"0".repeat(64),"bytes":bytes.len()}),
            ),
        ] {
            let mut tampered = original.clone();
            tampered[key] = value;
            assert!(
                serde_json::from_value::<InlineImage>(tampered)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let mut unknown = original;
        unknown["url"] = serde_json::json!("https://example.invalid/private");
        assert!(serde_json::from_value::<InlineImage>(unknown).is_err());
    }
}

#[test]
fn image_decoder_rejects_truncation_animation_bad_crc_limits_and_other_formats() {
    let png = png_bytes(2, 3, false);
    let jpeg = jpeg_bytes();
    for bytes in [&png, &jpeg] {
        for end in [1, 8, bytes.len() / 2, bytes.len() - 2] {
            assert!(inspect(&bytes[..end]).is_err(), "truncated at {end}");
        }
    }
    let mut corrupt = png;
    let index = corrupt.windows(4).position(|part| part == b"IDAT").unwrap();
    corrupt[index + 5] ^= 1;
    assert!(inspect(&corrupt).is_err());
    assert_eq!(
        inspect(&png_bytes(2, 3, true)).unwrap_err(),
        "animated_image_unsupported"
    );
    assert_eq!(
        inspect(&png_bytes(MAX_IMAGE_SIDE + 1, 1, false)).unwrap_err(),
        "image_dimensions_exceeded"
    );
    assert_eq!(
        inspect(&vec![0; MAX_IMAGE_BYTES + 1]).unwrap_err(),
        "image_bytes_exceeded"
    );
    for bytes in [
        b"GIF89a".as_slice(),
        b"<svg xmlns='http://www.w3.org/2000/svg'/>",
        b"%PDF-1.7",
    ] {
        assert_eq!(inspect(bytes).unwrap_err(), "image_format_unsupported");
    }
}

#[test]
fn image_source_is_an_explicit_portable_relative_or_absolute_path() {
    for path in ["images/a.png", "图片/a.jpeg", "a photo.png", "/a.png"] {
        ImageSource { path: path.into() }.validate().unwrap();
    }
    for path in [
        "", "../a.png", "a/../b", "./a.png", "a//b", "C:/a.png", "a\\b", "a\nb", "a/", "/",
        "//a.png",
    ] {
        assert!(ImageSource { path: path.into() }.validate().is_err());
    }
    assert!(
        serde_json::from_value::<ImageSource>(
            serde_json::json!({"path":"a.png","url":"https://example.invalid/"})
        )
        .is_err()
    );
}

#[test]
fn durable_image_sources_keep_legacy_paths_and_reject_ambiguous_uploads() {
    let path = serde_json::json!({"path":"old/image.png"});
    let old = serde_json::from_value::<InputImageSource>(path.clone()).unwrap();
    assert_eq!(serde_json::to_value(old).unwrap(), path);
    let id = uuid::Uuid::new_v4();
    let upload = serde_json::json!({"upload_id":id});
    let source = serde_json::from_value::<InputImageSource>(upload.clone()).unwrap();
    assert_eq!(serde_json::to_value(source.clone()).unwrap(), upload);
    assert!(validate_input_sources(&[source.clone(), source]).is_err());
    for invalid in [
        serde_json::json!({"path":"old/image.png","upload_id":id}),
        serde_json::json!({"upload_id":id,"sha256":"a".repeat(64)}),
        serde_json::json!({"upload_id":null}),
    ] {
        assert!(serde_json::from_value::<InputImageSource>(invalid).is_err());
    }
}

fn private_png_fixture(info: png::Info<'_>, pixels: &[u8], text: Option<&str>) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::with_info(&mut bytes, info).unwrap();
    if let Some(text) = text {
        encoder
            .add_text_chunk("Comment".into(), text.into())
            .unwrap();
    }
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(pixels).unwrap();
    writer.finish().unwrap();
    bytes
}

fn private_png_pixels(bytes: &[u8], width: u32, height: u32, color: png::ColorType) -> Vec<u8> {
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let mut chunks = &bytes[8..];
    let mut idat = false;
    loop {
        let size = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        match &chunks[4..8] {
            b"IHDR" => {}
            b"IDAT" => idat = true,
            b"IEND" => {
                assert!(idat);
                assert_eq!(size, 0);
                assert_eq!(chunks.len(), 12);
                break;
            }
            kind => panic!("unexpected normalized PNG chunk: {kind:?}"),
        }
        chunks = &chunks[12 + size..];
    }
    let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut pixels).unwrap();
    reader.finish().unwrap();
    assert_eq!((frame.width, frame.height), (width, height));
    assert_eq!(
        (frame.color_type, frame.bit_depth),
        (color, png::BitDepth::Eight)
    );
    pixels
}

#[test]
fn private_png_preserves_pixels_and_strips_text_icc_and_exif() {
    let mut info = png::Info::with_size(2, 1);
    info.color_type = png::ColorType::Rgba;
    info.icc_profile = Some(b"private ICC payload".as_slice().into());
    info.exif_metadata = Some(EXIF_ORIENTATION.as_slice().into());
    let pixels = [1, 2, 3, 0, 41, 42, 43, 128];
    let source = private_png_fixture(info, &pixels, Some("private text"));
    for chunk in [b"iCCP", b"eXIf", b"tEXt"] {
        assert!(source.windows(4).any(|part| part == chunk));
    }
    let before = source.clone();
    let (normalized, info) = normalize_private(&source).unwrap();
    assert_eq!(
        (info.media_type, info.width, info.height),
        ("image/png", 2, 1)
    );
    assert_eq!(
        private_png_pixels(&normalized, 2, 1, png::ColorType::Rgba),
        pixels
    );
    assert_eq!(
        normalize_private(&source).unwrap(),
        (normalized, info.clone())
    );
    assert_eq!(inspect(&source).unwrap(), info);
    assert_eq!(source, before);
}

#[test]
fn private_png_expands_palette_low_bit_grayscale_and_sixteen_bit_samples() {
    use png::{BitDepth, ColorType};

    let mut indexed = png::Info::with_size(3, 1);
    indexed.color_type = ColorType::Indexed;
    indexed.bit_depth = BitDepth::Two;
    indexed.palette = Some(vec![10, 20, 30, 40, 50, 60, 70, 80, 90].into());
    indexed.trns = Some(vec![0, 127].into());
    let bytes = private_png_fixture(indexed, &[0b00_01_10_00], None);
    let (normalized, _) = normalize_private(&bytes).unwrap();
    assert_eq!(
        private_png_pixels(&normalized, 3, 1, ColorType::Rgba),
        [10, 20, 30, 0, 40, 50, 60, 127, 70, 80, 90, 255]
    );

    let mut gray = png::Info::with_size(4, 1);
    gray.color_type = ColorType::Grayscale;
    gray.bit_depth = BitDepth::Two;
    let bytes = private_png_fixture(gray, &[0b00_01_10_11], None);
    let (normalized, _) = normalize_private(&bytes).unwrap();
    assert_eq!(
        private_png_pixels(&normalized, 4, 1, ColorType::Rgb),
        [0, 0, 0, 85, 85, 85, 170, 170, 170, 255, 255, 255]
    );

    let mut gray_alpha = png::Info::with_size(2, 1);
    gray_alpha.color_type = ColorType::GrayscaleAlpha;
    gray_alpha.bit_depth = BitDepth::Sixteen;
    let bytes = private_png_fixture(
        gray_alpha,
        &[0x42, 0xff, 0x11, 0xff, 0x87, 0, 0x65, 0],
        None,
    );
    let (normalized, _) = normalize_private(&bytes).unwrap();
    assert_eq!(
        private_png_pixels(&normalized, 2, 1, ColorType::Rgba),
        [0x42, 0x42, 0x42, 0x11, 0x87, 0x87, 0x87, 0x65]
    );

    let mut rgba = png::Info::with_size(1, 1);
    rgba.color_type = ColorType::Rgba;
    rgba.bit_depth = BitDepth::Sixteen;
    let bytes = private_png_fixture(
        rgba,
        &[0x10, 0xff, 0x20, 0xff, 0x30, 0xff, 0x40, 0xff],
        None,
    );
    let (normalized, _) = normalize_private(&bytes).unwrap();
    assert_eq!(
        private_png_pixels(&normalized, 1, 1, ColorType::Rgba),
        [0x10, 0x20, 0x30, 0x40]
    );
}

// A little-endian TIFF IFD with Orientation = 6 (rotate 90 degrees for display).
const EXIF_ORIENTATION: [u8; 26] = [
    0x49, 0x49, 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
];

#[test]
fn private_jpeg_preserves_pixel_grid_and_ignores_exif_orientation_and_icc() {
    use image::ImageEncoder as _;

    let mut source = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut source, 95);
    encoder
        .set_exif_metadata(EXIF_ORIENTATION.to_vec())
        .unwrap();
    encoder
        .set_icc_profile(b"private JPEG ICC profile".to_vec())
        .unwrap();
    let mut rgb = [60; 8 * 16 * 3];
    rgb[8 * 8 * 3..].fill(180);
    encoder
        .encode(&rgb, 8, 16, image::ExtendedColorType::Rgb8)
        .unwrap();
    assert!(source.windows(6).any(|part| part == b"Exif\0\0"));
    assert!(source.windows(12).any(|part| part == b"ICC_PROFILE\0"));
    let original = source.clone();
    let (normalized, info) = normalize_private(&source).unwrap();
    assert_eq!(
        (info.media_type, info.width, info.height),
        ("image/png", 8, 16)
    );
    assert_eq!(inspect(&source).unwrap().media_type, "image/jpeg");
    assert_eq!(source, original);
    let pixels = private_png_pixels(&normalized, 8, 16, png::ColorType::Rgb);
    assert!(
        pixels
            .iter()
            .zip(rgb)
            .all(|(decoded, expected)| decoded.abs_diff(expected) <= 2)
    );
    assert_eq!(normalize_private(&source).unwrap(), (normalized, info));
}

#[test]
fn private_normalization_rejects_malformed_animated_and_oversized_images() {
    let png = png_bytes(2, 3, false);
    let jpeg = jpeg_bytes();
    for bytes in [&png, &jpeg] {
        assert!(normalize_private(&bytes[..bytes.len() - 2]).is_err());
        let mut trailing = bytes.clone();
        trailing.extend_from_slice(bytes);
        assert_eq!(
            normalize_private(&trailing).unwrap_err(),
            "image_decode_failed"
        );
    }
    let mut corrupt = png;
    let idat = corrupt.windows(4).position(|part| part == b"IDAT").unwrap();
    corrupt[idat + 5] ^= 1;
    assert_eq!(
        normalize_private(&corrupt).unwrap_err(),
        "image_decode_failed"
    );
    assert_eq!(
        normalize_private(&png_bytes(2, 3, true)).unwrap_err(),
        "animated_image_unsupported"
    );
    assert_eq!(
        normalize_private(&png_bytes(MAX_IMAGE_SIDE + 1, 1, false)).unwrap_err(),
        "image_dimensions_exceeded"
    );
    assert_eq!(
        normalize_private(&vec![0; MAX_IMAGE_BYTES + 1]).unwrap_err(),
        "image_bytes_exceeded"
    );
    assert_eq!(
        normalize_private(b"GIF89a").unwrap_err(),
        "image_format_unsupported"
    );
}

#[test]
fn private_jpeg_budgets_full_frame_coefficients_before_decode() {
    let mut source = jpeg_bytes();
    let frame = source
        .windows(2)
        .position(|part| part == [0xff, 0xc0])
        .unwrap();
    source[frame + 1] = 0xc2;
    let side = (MAX_IMAGE_SIDE as u16).to_be_bytes();
    source[frame + 5..frame + 7].copy_from_slice(&side);
    source[frame + 7..frame + 9].copy_from_slice(&side);
    assert_eq!(source[frame + 9], 3);
    for component in 0..3 {
        source[frame + 11 + 3 * component] = 0x11;
    }
    let side = MAX_IMAGE_SIDE as usize;
    assert_eq!(
        jpeg_coefficient_bytes(&source, side, side),
        Some(side * side * 6)
    );
    assert_eq!(
        normalize_private(&source).unwrap_err(),
        "image_decoded_bytes_exceeded"
    );
}

#[test]
fn private_png_enforces_the_encoded_limit_while_streaming() {
    let (width, height) = (1900, 1024);
    let mut info = png::Info::with_size(width, height);
    info.color_type = png::ColorType::Indexed;
    info.bit_depth = png::BitDepth::Four;
    let mut random = 0x5e13_97acu32;
    let mut next = || {
        random ^= random << 13;
        random ^= random >> 17;
        random ^= random << 5;
        random.to_be_bytes()[0]
    };
    info.palette = Some((0..16 * 3).map(|_| next()).collect::<Vec<_>>().into());
    let packed: Vec<_> = (0..width / 2 * height).map(|_| next()).collect();
    let source = private_png_fixture(info, &packed, None);
    assert!(source.len() <= MAX_IMAGE_BYTES);
    assert_eq!(inspect(&source).unwrap().media_type, "image/png");
    assert_eq!(
        normalize_private(&source).unwrap_err(),
        "normalized_image_bytes_exceeded"
    );

    let mut sink = PrivatePngWriter {
        bytes: Vec::with_capacity(MAX_IMAGE_BYTES),
        exceeded: false,
    };
    sink.write_all(&vec![0; MAX_IMAGE_BYTES]).unwrap();
    assert!(sink.write_all(&[0]).is_err());
    assert_eq!(sink.bytes.len(), MAX_IMAGE_BYTES);
    assert!(sink.exceeded);
}
