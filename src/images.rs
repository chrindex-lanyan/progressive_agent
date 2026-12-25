//! Bounded original image inputs. Validation never rewrites, resizes or OCRs bytes.

use std::{io::Cursor, sync::Arc};

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::journal::AssetRef;

pub const MAX_IMAGE_BYTES: usize = 1024 * 1024;
pub const MAX_IMAGES: usize = 4;
pub const MAX_TOTAL_IMAGE_BYTES: usize = 4 * MAX_IMAGE_BYTES;
pub const MAX_IMAGE_SIDE: u32 = 4096;
const MAX_DECODE_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MESSAGE_FIELD: &str = "image_inputs";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct ImageSource {
    pub path: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct UploadSource {
    pub upload_id: Uuid,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(untagged)]
pub enum InputImageSource {
    Workspace(ImageSource),
    Upload(UploadSource),
}

impl From<ImageSource> for InputImageSource {
    fn from(source: ImageSource) -> Self {
        Self::Workspace(source)
    }
}

impl InputImageSource {
    pub(crate) fn upload(upload_id: Uuid) -> Self {
        Self::Upload(UploadSource { upload_id })
    }

    fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Workspace(source) => source.validate(),
            Self::Upload(source) if !source.upload_id.is_nil() => Ok(()),
            Self::Upload(_) => Err("invalid_image_upload_id"),
        }
    }
}

#[derive(Clone)]
pub(crate) struct LoadedImage {
    pub(crate) source: InputImageSource,
    pub(crate) bytes: Arc<Vec<u8>>,
    pub(crate) info: ImageInfo,
}

impl LoadedImage {
    pub(crate) fn metadata(&self) -> InputImage {
        InputImage {
            source: self.source.clone(),
            asset: reference(&self.bytes),
            media_type: self.info.media_type.into(),
            width: self.info.width,
            height: self.info.height,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InputImage {
    pub source: InputImageSource,
    #[serde(deserialize_with = "image_asset")]
    pub asset: AssetRef,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
}

/// Private frozen message content. Presentation must use InputImage metadata.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct InlineImage {
    #[serde(deserialize_with = "image_asset")]
    pub asset: AssetRef,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub data_base64: String,
}

fn image_asset<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<AssetRef, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ExactAsset {
        sha256: String,
        bytes: u64,
    }
    let asset = ExactAsset::deserialize(deserializer)?;
    Ok(AssetRef {
        sha256: asset.sha256,
        bytes: asset.bytes,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub media_type: &'static str,
    pub width: u32,
    pub height: u32,
}

impl ImageSource {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.path.is_empty()
            || self.path.len() > 4096
            || self.path.chars().any(char::is_control)
            || self.path.contains(['\\', ':'])
            || self
                .path
                .strip_prefix('/')
                .unwrap_or(&self.path)
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err("invalid_image_source_path");
        }
        Ok(())
    }
}

pub fn validate_sources(sources: &[ImageSource]) -> Result<(), &'static str> {
    validate_input_sources(
        &sources
            .iter()
            .cloned()
            .map(InputImageSource::from)
            .collect::<Vec<_>>(),
    )
}

pub(crate) fn validate_input_sources(sources: &[InputImageSource]) -> Result<(), &'static str> {
    if sources.len() > MAX_IMAGES {
        return Err("image_count_exceeded");
    }
    let mut seen = std::collections::BTreeSet::new();
    for source in sources {
        source.validate()?;
        if !seen.insert(source) {
            return Err("duplicate_image_source");
        }
    }
    Ok(())
}

pub fn validate_inputs(images: &[InputImage]) -> Result<(), &'static str> {
    validate_input_sources(
        &images
            .iter()
            .map(|image| image.source.clone())
            .collect::<Vec<_>>(),
    )?;
    let mut total = 0u64;
    for image in images {
        image.validate_metadata()?;
        total += image.asset.bytes;
    }
    if total > MAX_TOTAL_IMAGE_BYTES as u64 {
        return Err("image_total_bytes_exceeded");
    }
    Ok(())
}

fn dimensions(width: u32, height: u32) -> Result<(), &'static str> {
    if width == 0 || height == 0 || width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        return Err("image_dimensions_exceeded");
    }
    Ok(())
}

/// Decode a complete, non-animated PNG/JPEG under byte/dimension/allocation limits.
/// A successful return only describes the original input; decoded pixels are dropped.
pub fn inspect(bytes: &[u8]) -> Result<ImageInfo, &'static str> {
    decode_image(bytes, false, MAX_IMAGE_BYTES).map(|decoded| decoded.info)
}

/// Locally stored tool images use the aggregate byte budget. Large images
/// remain available for preview without raising the provider's inline limit.
pub(crate) fn inspect_artifact(bytes: &[u8]) -> Result<ImageInfo, &'static str> {
    decode_image(bytes, false, MAX_TOTAL_IMAGE_BYTES).map(|decoded| decoded.info)
}

/// Decode once and encode a private, metadata-free 8-bit RGB/RGBA PNG.
#[cfg(test)]
pub(crate) fn normalize_private(bytes: &[u8]) -> Result<(Vec<u8>, ImageInfo), &'static str> {
    let DecodedImage {
        pixels,
        mut info,
        color,
    } = decode_image(bytes, true, MAX_IMAGE_BYTES)?;
    let png = encode_private_png(&pixels, &info, color)?;
    info.media_type = "image/png";
    Ok((png, info))
}

struct DecodedImage {
    #[cfg_attr(not(test), allow(dead_code))]
    pixels: Vec<u8>,
    info: ImageInfo,
    #[cfg_attr(not(test), allow(dead_code))]
    color: png::ColorType,
}

fn decode_image(
    bytes: &[u8],
    private: bool,
    byte_limit: usize,
) -> Result<DecodedImage, &'static str> {
    if bytes.is_empty() || bytes.len() > byte_limit {
        return Err("image_bytes_exceeded");
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        static_png(bytes)?;
        // The private 8-bit frame needs at most 4096² * 4 bytes. Reserve
        // the other half for the decoder, whose limit excludes our frame.
        let budget = if private {
            MAX_DECODE_BYTES / 2
        } else {
            MAX_DECODE_BYTES
        };
        let mut decoder =
            png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: budget });
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        if private {
            decoder.set_transformations(png::Transformations::normalize_to_color8());
        }
        let mut reader = decoder.read_info().map_err(|_| "image_decode_failed")?;
        let info = reader.info();
        let (width, height) = (info.width, info.height);
        dimensions(width, height)?;
        if info.animation_control.is_some() || info.frame_control.is_some() {
            return Err("animated_image_unsupported");
        }
        let size = reader
            .output_buffer_size()
            .filter(|size| *size <= budget)
            .ok_or("image_decoded_bytes_exceeded")?;
        let mut pixels = vec![0; size];
        let frame = reader
            .next_frame(&mut pixels)
            .map_err(|_| "image_decode_failed")?;
        reader.finish().map_err(|_| "image_decode_failed")?;
        if private && (frame.bit_depth != png::BitDepth::Eight || frame.buffer_size() != size) {
            return Err("image_decode_failed");
        }
        return Ok(DecodedImage {
            pixels,
            info: ImageInfo {
                media_type: "image/png",
                width,
                height,
            },
            color: frame.color_type,
        });
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return decode_jpeg(bytes, private);
    }
    Err("image_format_unsupported")
}

fn decode_jpeg(bytes: &[u8], private: bool) -> Result<DecodedImage, &'static str> {
    // Do not accept a partial JPEG just because a tolerant decoder can show it.
    if !bytes.ends_with(&[0xff, 0xd9]) {
        return Err("image_decode_failed");
    }
    let options = zune_core::options::DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(MAX_IMAGE_SIDE as usize)
        .set_max_height(MAX_IMAGE_SIDE as usize)
        .jpeg_set_max_scans(64)
        .jpeg_set_out_colorspace(zune_core::colorspace::ColorSpace::RGB);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(
        zune_core::bytestream::ZCursor::new(bytes),
        options,
    );
    decoder
        .decode_headers()
        .map_err(|_| "image_decode_failed")?;
    let (width, height) = decoder.dimensions().ok_or("image_decode_failed")?;
    let (width, height) = (
        u32::try_from(width).map_err(|_| "image_dimensions_exceeded")?,
        u32::try_from(height).map_err(|_| "image_dimensions_exceeded")?,
    );
    dimensions(width, height)?;
    let size = decoder
        .output_buffer_size()
        .filter(|size| *size <= MAX_DECODE_BYTES)
        .ok_or("image_decoded_bytes_exceeded")?;
    if private {
        let coefficients = jpeg_coefficient_bytes(bytes, width as usize, height as usize)
            .ok_or("image_decode_failed")?;
        // zune's row, upsampling, table and metadata storage is bounded by
        // the input/side limits and its maximum of four 4x4-sampled components.
        const JPEG_WORKSPACE_BYTES: usize = 16 * 1024 * 1024;
        if size + coefficients + JPEG_WORKSPACE_BYTES > MAX_DECODE_BYTES {
            return Err("image_decoded_bytes_exceeded");
        }
    }
    let pixels = decoder.decode().map_err(|_| "image_decode_failed")?;
    if pixels.len() != size {
        return Err("image_decode_failed");
    }
    Ok(DecodedImage {
        pixels,
        info: ImageInfo {
            media_type: "image/jpeg",
            width,
            height,
        },
        color: png::ColorType::Rgb,
    })
}

// zune allocates a full i16 coefficient plane for every component in
// progressive JPEGs and sequential JPEGs with a split first scan. Walk
// framing only, both to budget that storage and to require exactly one EOI.
fn jpeg_coefficient_bytes(bytes: &[u8], width: usize, height: usize) -> Option<usize> {
    let mut rest = bytes.get(2..)?;
    let mut frame = None;
    let mut first_scan = None;
    let mut entropy = false;
    loop {
        if entropy {
            rest = &rest[rest.iter().position(|byte| *byte == 0xff)?..];
        }
        if rest.first() != Some(&0xff) {
            return None;
        }
        let marker = rest.iter().position(|byte| *byte != 0xff)?;
        let kind = rest[marker];
        rest = &rest[marker + 1..];
        match kind {
            0x00 | 0xd0..=0xd7 if entropy => continue,
            0x01 => continue,
            0xd9 if rest.is_empty() => break,
            0x00 | 0xd0..=0xd9 => return None,
            _ => {}
        }
        let len = usize::from(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?));
        let payload = rest.get(2..len)?;
        rest = rest.get(len..)?;
        entropy = kind == 0xda;
        if matches!(kind, 0xc0..=0xc2) {
            let components = usize::from(*payload.get(5)?);
            let samples = payload.get(6..)?;
            if frame.is_some() || !(1..=4).contains(&components) || samples.len() != 3 * components
            {
                return None;
            }
            let (mut h_max, mut v_max, mut blocks) = (1usize, 1usize, 0usize);
            for sample in samples.as_chunks::<3>().0 {
                let (h, v) = (usize::from(sample[1] >> 4), usize::from(sample[1] & 15));
                if !(1..=4).contains(&h) || !(1..=4).contains(&v) {
                    return None;
                }
                h_max = h_max.max(h);
                v_max = v_max.max(v);
                blocks += h * v;
            }
            frame = Some((kind == 0xc2, components, h_max, v_max, blocks));
        } else if entropy && first_scan.is_none() {
            first_scan = Some(usize::from(*payload.first()?));
        }
    }
    let (progressive, components, h, v, blocks) = frame?;
    if progressive || first_scan? != components {
        Some(width.div_ceil(8 * h) * height.div_ceil(8 * v) * blocks * 64 * size_of::<i16>())
    } else {
        Some(0)
    }
}

#[cfg(test)]
use std::io::{self, Write};

#[cfg(test)]
struct PrivatePngWriter {
    bytes: Vec<u8>,
    exceeded: bool,
}

#[cfg(test)]
impl Write for PrivatePngWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.exceeded || bytes.len() > MAX_IMAGE_BYTES - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("private PNG output limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
fn encode_private_png(
    pixels: &[u8],
    info: &ImageInfo,
    color: png::ColorType,
) -> Result<Vec<u8>, &'static str> {
    use png::ColorType::{Grayscale, GrayscaleAlpha, Indexed, Rgb, Rgba};

    let out_color = match color {
        Grayscale | Rgb => Rgb,
        GrayscaleAlpha | Rgba => Rgba,
        Indexed => return Err("image_decode_failed"),
    };
    let mut output = PrivatePngWriter {
        bytes: Vec::with_capacity(MAX_IMAGE_BYTES),
        exceeded: false,
    };
    let encoded = (|| -> Result<(), png::EncodingError> {
        // Start with an empty header. Do not propagate source ancillary chunks.
        let mut encoder = png::Encoder::new(&mut output, info.width, info.height);
        encoder.set_color(out_color);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        let mut writer = encoder.write_header()?;
        let mut stream = writer.stream_writer()?;
        if matches!(color, Grayscale | GrayscaleAlpha) {
            let width = info.width as usize;
            let samples = color.samples();
            let mut row = Vec::with_capacity(width * out_color.samples());
            for input in pixels.chunks_exact(width * samples) {
                row.clear();
                for pixel in input.chunks_exact(samples) {
                    row.extend_from_slice(&[pixel[0]; 3]);
                    if color == GrayscaleAlpha {
                        row.push(pixel[1]);
                    }
                }
                stream.write_all(&row)?;
            }
        } else {
            stream.write_all(pixels)?;
        }
        stream.finish()?;
        writer.finish()
    })();
    if output.exceeded {
        return Err("normalized_image_bytes_exceeded");
    }
    encoded.map_err(|_| "image_encode_failed")?;
    Ok(output.bytes)
}

fn static_png(bytes: &[u8]) -> Result<(), &'static str> {
    // Reject animation chunks even if a tolerant decoder would skip them after
    // the first IDAT, and do not accept a concatenated/trailing payload.
    let mut offset = 8usize;
    while offset < bytes.len() {
        let header = bytes.get(offset..offset + 8).ok_or("image_decode_failed")?;
        let length =
            u32::from_be_bytes(header[..4].try_into().map_err(|_| "image_decode_failed")?) as usize;
        let end = offset
            .checked_add(12)
            .and_then(|value| value.checked_add(length))
            .filter(|end| *end <= bytes.len())
            .ok_or("image_decode_failed")?;
        let kind = &header[4..8];
        if matches!(kind, b"acTL" | b"fcTL" | b"fdAT") {
            return Err("animated_image_unsupported");
        }
        if kind == b"IEND" {
            return if length == 0 && end == bytes.len() {
                Ok(())
            } else {
                Err("image_decode_failed")
            };
        }
        offset = end;
    }
    Err("image_decode_failed")
}

pub fn reference(bytes: &[u8]) -> AssetRef {
    AssetRef {
        sha256: format!("{:x}", Sha256::digest(bytes)),
        bytes: bytes.len() as u64,
    }
}

impl InputImage {
    pub fn validate_metadata(&self) -> Result<(), &'static str> {
        self.source.validate()?;
        validate_metadata(&self.asset, &self.media_type, self.width, self.height)
    }

    pub(crate) fn inline(&self, bytes: &[u8]) -> Result<InlineImage, &'static str> {
        self.validate_metadata()?;
        let info = inspect(bytes)?;
        if reference(bytes) != self.asset
            || info.media_type != self.media_type
            || info.width != self.width
            || info.height != self.height
        {
            return Err("image_asset_mismatch");
        }
        Ok(InlineImage {
            asset: self.asset.clone(),
            media_type: self.media_type.clone(),
            width: self.width,
            height: self.height,
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }
}

fn validate_metadata(
    asset: &AssetRef,
    media_type: &str,
    width: u32,
    height: u32,
) -> Result<(), &'static str> {
    dimensions(width, height)?;
    if !matches!(media_type, "image/png" | "image/jpeg")
        || asset.bytes == 0
        || asset.bytes > MAX_IMAGE_BYTES as u64
        || asset.sha256.len() != 64
        || !asset
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("invalid_image_metadata");
    }
    Ok(())
}

impl InlineImage {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        validate_metadata(&self.asset, &self.media_type, self.width, self.height)?;
        if self.data_base64.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err("image_bytes_exceeded");
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.data_base64)
            .map_err(|_| "invalid_image_base64")?;
        let info = inspect(&bytes)?;
        if reference(&bytes) != self.asset
            || info.media_type != self.media_type
            || info.width != self.width
            || info.height != self.height
        {
            return Err("image_asset_mismatch");
        }
        Ok(())
    }

    pub(crate) fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data_base64)
    }
}

/// Validate the private, complete image representation independently of any
/// selected adapter. Journal replay must enforce it even without a later request.
pub(crate) fn message_images(
    message: &serde_json::Value,
) -> Result<Vec<InlineImage>, &'static str> {
    let Some(value) = message.get(MESSAGE_FIELD) else {
        return Ok(Vec::new());
    };
    if message["role"] != "user" || !message["content"].is_string() {
        return Err("image_input_message_role");
    }
    let rows = value
        .as_array()
        .filter(|rows| !rows.is_empty() && rows.len() <= MAX_IMAGES)
        .ok_or("image_input_count")?;
    let mut bytes = 0u64;
    let mut images = Vec::with_capacity(rows.len());
    for row in rows {
        if row["data_base64"]
            .as_str()
            .is_none_or(|data| data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4)
        {
            return Err("image_bytes_exceeded");
        }
        let image: InlineImage =
            serde_json::from_value(row.clone()).map_err(|_| "image_input_fields")?;
        image.validate()?;
        bytes += image.asset.bytes;
        if bytes > MAX_TOTAL_IMAGE_BYTES as u64 {
            return Err("image_total_bytes_exceeded");
        }
        images.push(image);
    }
    Ok(images)
}

#[cfg(test)]
#[path = "../tests/unit/images.rs"]
pub(crate) mod tests;
