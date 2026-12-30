//! OOM-bounded pure-Rust image header inspection and Telegram Photo downscale/JPEG transcoding.
//!
//! Telegram Bot API restricts inline `Photo` (`sendPhoto` / `InputMediaPhoto`) uploads to:
//! - `<= 10 MiB` file size,
//! - `width + height <= 10_000`, AND
//! - aspect ratio `<= 20:1`.
//!
//! When an image attachment downloaded in Telegram `MediaMode` exceeds the `10 MiB` byte cap or
//! the `width + height <= 10_000` sum (common on Pixiv `img-original` PNGs and high-DPI artwork):
//! - Static images with normal aspect ratio (`<= 20:1`) are proportionally downscaled (if needed)
//!   and re-encoded to high-quality RGB JPEG (`<= 10 MiB`, alpha composited onto white) inside a
//!   bounded `spawn_blocking` worker gated by a single-permit semaphore and strict `image::Limits`
//!   (`<= 16_384` px, `<= 256 MiB` decode allocation) so they remain inside the inline `Photo` album.
//! - Ultra-long strips (`aspect_ratio > 20:1`), animated images `> 10 MiB`, or images that exceed
//!   safe decode limits fall back cleanly to lossless `Document` attachments (`<= 50 MiB`).

use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use bytes::Bytes;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage};
use tokio::sync::Semaphore;

use crate::channels::media_spool::MediaPayload;

/// Maximum Telegram Bot API `Photo` payload size (`10 MiB`).
pub const TELEGRAM_PHOTO_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Maximum Telegram Bot API `Document` / general media payload size (`50 MiB`).
pub const TELEGRAM_MEDIA_MAX_BYTES: usize = 50 * 1024 * 1024;

/// Telegram Bot API hard limit on `width + height` for `Photo` attachments.
pub const TELEGRAM_PHOTO_MAX_DIM_SUM: u32 = 10_000;

/// Conservative target `width + height` when proportionally downscaling oversized images.
const TELEGRAM_PHOTO_TARGET_DIM_SUM: u32 = 9_600;

/// Telegram Bot API hard maximum aspect ratio (`max(w, h) / min(w, h) <= 20`) for `Photo`.
pub const TELEGRAM_PHOTO_MAX_ASPECT_RATIO: u64 = 20;

/// Maximum single-axis pixel dimension allowed during in-memory image decoding (OOM guard).
const MAX_TRANSCODE_IMAGE_DIM: u32 = 16_384;

/// Maximum decoded pixel-buffer allocation allowed inside `image::Limits` (`256 MiB`).
const MAX_TRANSCODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

/// Process-wide single-permit gate serializing heavy in-memory pixel decodes so concurrent media
/// downloads never overlap multi-hundred-MiB RGBA spikes.
static IMAGE_TRANSCODE_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// Fast, zero-pixel-decode header metadata extracted from PNG/JPEG/WebP/GIF bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageHeaderInfo {
    pub width: u32,
    pub height: u32,
    pub is_animated: bool,
}

impl ImageHeaderInfo {
    /// Returns `true` when `width + height > 10_000`.
    pub fn exceeds_telegram_dim_sum(self) -> bool {
        self.width.saturating_add(self.height) > TELEGRAM_PHOTO_MAX_DIM_SUM
    }

    /// Returns `true` when the aspect ratio strictly exceeds Telegram's `20:1` photo limit
    /// (or either axis is zero).
    pub fn exceeds_telegram_aspect_ratio(self) -> bool {
        let min_side = u64::from(self.width.min(self.height));
        let max_side = u64::from(self.width.max(self.height));
        min_side == 0 || max_side > min_side.saturating_mul(TELEGRAM_PHOTO_MAX_ASPECT_RATIO)
    }
}

/// Disposition produced after inspecting (and optionally downscaling/transcoding) a downloaded image.
#[derive(Debug, Clone)]
pub enum ImageUploadDisposition {
    /// Ready for inline Telegram `Photo` (`sendPhoto` / `InputMediaPhoto`) upload (`<= 10 MiB`,
    /// `w + h <= 10_000`, `ratio <= 20:1`).
    Photo {
        bytes: Bytes,
        mime_type: String,
        filename: String,
        transcoded: bool,
    },
    /// Valid image (`<= 50 MiB`) that cannot be sent as a Telegram `Photo` (e.g. `> 20:1` long
    /// strip, animated image `> 10 MiB`, or transcode fallback) and should be uploaded as a
    /// lossless `Document`.
    Document {
        bytes: Bytes,
        mime_type: String,
        filename: String,
        reason: String,
    },
    /// Payload exceeded `10 MiB` and did not carry a recognized image header (e.g. corrupt/non-image
    /// body); degrade to a link instead of uploading bogus bytes.
    DegradeToLink { reason: String },
}

/// Hybrid memory/disk disposition produced by [`prepare_telegram_image_payload_for_upload`].
#[derive(Debug, Clone)]
pub enum ImagePayloadDisposition {
    /// Ready for inline Telegram `Photo` (`<= 10 MiB`, `w + h <= 10_000`, `ratio <= 20:1`).
    Photo {
        payload: MediaPayload,
        mime_type: String,
        filename: String,
        transcoded: bool,
    },
    /// Valid image (`<= 50 MiB` standard or `<= 2000 MiB` on `--local`) that should be uploaded as
    /// a lossless `Document` (e.g. `> 20:1` long strip, animated image `> 10 MiB`, or transcode
    /// fallback), preserving disk spooling without copying multi-hundred-MiB payloads into RAM.
    Document {
        payload: MediaPayload,
        mime_type: String,
        filename: String,
        reason: String,
    },
    /// Payload exceeded `10 MiB` and did not carry a recognized image header.
    DegradeToLink { reason: String },
}

/// Inspect image dimensions and animation status without decoding pixel data.
pub fn inspect_image_header(bytes: &[u8]) -> Option<ImageHeaderInfo> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return inspect_png_header(bytes);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return inspect_gif_header(bytes);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return inspect_webp_header(bytes);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let dims = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg)
            .into_dimensions()
            .ok()?;
        return Some(ImageHeaderInfo {
            width: dims.0,
            height: dims.1,
            is_animated: false,
        });
    }
    None
}

fn inspect_png_header(bytes: &[u8]) -> Option<ImageHeaderInfo> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    let mut is_animated = false;

    // Walk up to 64 PNG chunks prior to `IDAT` looking for APNG's `acTL` chunk.
    let mut offset = 8usize;
    for _ in 0..64 {
        if offset.checked_add(12)? > bytes.len() {
            break;
        }
        let chunk_len = u32::from_be_bytes(bytes[offset..offset + 4].try_into().ok()?) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        if chunk_type == b"acTL" {
            is_animated = true;
            break;
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            break;
        }
        let Some(next) = offset
            .checked_add(12)
            .and_then(|v| v.checked_add(chunk_len))
        else {
            break;
        };
        if next > bytes.len() {
            break;
        }
        offset = next;
    }

    Some(ImageHeaderInfo {
        width,
        height,
        is_animated,
    })
}

fn inspect_gif_header(bytes: &[u8]) -> Option<ImageHeaderInfo> {
    if bytes.len() < 13 {
        return None;
    }
    let width = u32::from(u16::from_le_bytes(bytes[6..8].try_into().ok()?));
    let height = u32::from(u16::from_le_bytes(bytes[8..10].try_into().ok()?));
    let is_animated = gif_has_multiple_frames(bytes);
    Some(ImageHeaderInfo {
        width,
        height,
        is_animated,
    })
}

/// Fast zero-allocation GIF block walker returning `true` as soon as a second image descriptor
/// (`0x2C`) is encountered.
fn gif_has_multiple_frames(bytes: &[u8]) -> bool {
    if bytes.len() < 13 {
        return false;
    }
    let packed = bytes[10];
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_entries = 1usize << ((packed & 0x07) + 1);
        let Some(after_gct) = pos.checked_add(gct_entries * 3) else {
            return false;
        };
        pos = after_gct;
    }

    let mut image_frames = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            0x3B => break, // Trailer
            0x2C => {
                // Image Descriptor (10 bytes: introducer + 9 header bytes)
                image_frames += 1;
                if image_frames >= 2 {
                    return true;
                }
                if pos.checked_add(10).is_none_or(|end| end > bytes.len()) {
                    break;
                }
                let img_packed = bytes[pos + 9];
                pos += 10;
                if (img_packed & 0x80) != 0 {
                    let lct_entries = 1usize << ((img_packed & 0x07) + 1);
                    let Some(after_lct) = pos.checked_add(lct_entries * 3) else {
                        break;
                    };
                    pos = after_lct;
                }
                // LZW minimum code size byte
                if pos >= bytes.len() {
                    break;
                }
                pos += 1;
                // Skip data sub-blocks
                pos = skip_gif_sub_blocks(bytes, pos);
            }
            0x21 => {
                // Extension introducer + label
                if pos.checked_add(2).is_none_or(|end| end > bytes.len()) {
                    break;
                }
                pos += 2;
                pos = skip_gif_sub_blocks(bytes, pos);
            }
            _ => break,
        }
    }
    false
}

fn skip_gif_sub_blocks(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() {
        let block_len = usize::from(bytes[pos]);
        pos += 1;
        if block_len == 0 {
            return pos;
        }
        let Some(next) = pos.checked_add(block_len) else {
            return bytes.len();
        };
        if next > bytes.len() {
            return bytes.len();
        }
        pos = next;
    }
    bytes.len()
}

fn inspect_webp_header(bytes: &[u8]) -> Option<ImageHeaderInfo> {
    let dims = ImageReader::with_format(Cursor::new(bytes), ImageFormat::WebP)
        .into_dimensions()
        .ok()?;
    // Extended WebP (`VP8X` chunk at offset 12): bit 1 of flags byte (`bytes[20]`) indicates ANIM.
    let is_animated = bytes.len() >= 21 && &bytes[12..16] == b"VP8X" && (bytes[20] & 0x02) != 0;
    Some(ImageHeaderInfo {
        width: dims.0,
        height: dims.1,
        is_animated,
    })
}

/// Prepare a downloaded image (`bytes.len() <= TELEGRAM_MEDIA_MAX_BYTES`) for Telegram upload:
/// - Images already meeting all Telegram `Photo` requirements (`<= 10 MiB`, `w + h <= 10_000`,
///   `ratio <= 20:1`) pass through untouched with zero pixel decoding.
/// - Extreme-aspect-ratio images (`ratio > 20:1`, e.g. vertical long comic strips) and animated
///   images `> 10 MiB` are promoted cleanly to lossless `Document`.
/// - Static images with `ratio <= 20:1` exceeding `10 MiB` or `w + h > 10_000` are proportionally
///   downscaled (if needed) and transcoded in memory to high-quality JPEG (`<= 10 MiB`) so they
///   remain inline inside Telegram `Photo` albums; if decoding hits safety limits or fails, falls
///   back gracefully to lossless `Document`.
pub async fn prepare_telegram_image_for_upload(
    bytes: Bytes,
    mime_type: String,
    filename: String,
) -> ImageUploadDisposition {
    let header = inspect_image_header(&bytes);
    let over_photo_bytes = bytes.len() > TELEGRAM_PHOTO_MAX_BYTES;

    if let Some(info) = header {
        if info.is_animated {
            if over_photo_bytes {
                return ImageUploadDisposition::Document {
                    bytes,
                    mime_type,
                    filename,
                    reason: "animated image exceeded 10 MiB photo cap; sent as document".to_owned(),
                };
            }
            return ImageUploadDisposition::Photo {
                bytes,
                mime_type,
                filename,
                transcoded: false,
            };
        }

        if info.exceeds_telegram_aspect_ratio() {
            return ImageUploadDisposition::Document {
                bytes,
                mime_type,
                filename,
                reason: format!(
                    "image dimensions {}x{} exceed Telegram 20:1 photo aspect ratio; sent as document",
                    info.width, info.height
                ),
            };
        }

        if !over_photo_bytes && !info.exceeds_telegram_dim_sum() {
            return ImageUploadDisposition::Photo {
                bytes,
                mime_type,
                filename,
                transcoded: false,
            };
        }
    } else if !over_photo_bytes {
        // Unknown/uninspectable header within 10 MiB: preserve original pass-through behavior.
        return ImageUploadDisposition::Photo {
            bytes,
            mime_type,
            filename,
            transcoded: false,
        };
    } else {
        return ImageUploadDisposition::DegradeToLink {
            reason: format!(
                "unrecognized image payload ({} bytes) exceeded 10 MiB photo cap",
                bytes.len()
            ),
        };
    }

    // Static image exceeding 10 MiB or `w + h > 10_000` (with aspect ratio <= 20:1):
    // serialize pixel decode/transcode behind the 1-permit semaphore on the blocking pool.
    let permit = IMAGE_TRANSCODE_SEMAPHORE
        .acquire()
        .await
        .expect("image transcode semaphore is never closed");
    let raw_for_worker = bytes.clone();
    let transcode_result = tokio::task::spawn_blocking(move || {
        transcode_static_image_to_telegram_jpeg(&raw_for_worker)
    })
    .await;
    drop(permit);

    match transcode_result {
        Ok(Ok(jpeg_bytes)) if jpeg_bytes.len() <= TELEGRAM_PHOTO_MAX_BYTES => {
            let jpg_name = replace_filename_extension(&filename, "jpg");
            ImageUploadDisposition::Photo {
                bytes: Bytes::from(jpeg_bytes),
                mime_type: "image/jpeg".to_owned(),
                filename: jpg_name,
                transcoded: true,
            }
        }
        Ok(Ok(_)) => ImageUploadDisposition::Document {
            bytes,
            mime_type,
            filename,
            reason: "transcoded JPEG still exceeded 10 MiB photo cap; sent as lossless document"
                .to_owned(),
        },
        Ok(Err(reason)) => {
            tracing::warn!(
                filename = %filename,
                bytes = bytes.len(),
                error = %reason,
                "in-memory image transcode skipped/failed; falling back to Telegram document upload"
            );
            ImageUploadDisposition::Document {
                bytes,
                mime_type,
                filename,
                reason: format!("image transcode failed ({reason}); sent as document"),
            }
        }
        Err(join_err) => {
            tracing::warn!(
                filename = %filename,
                error = %join_err,
                "blocking image transcode task panicked; falling back to Telegram document upload"
            );
            ImageUploadDisposition::Document {
                bytes,
                mime_type,
                filename,
                reason: "image transcode task aborted; sent as lossless document".to_owned(),
            }
        }
    }
}

/// Prepare a hybrid memory/disk [`MediaPayload`] for Telegram upload:
/// - In-memory payloads (`<= 16 MiB`) delegate directly to [`prepare_telegram_image_for_upload`].
/// - Disk-spooled payloads (`> 16 MiB`, guaranteed `> 10 MiB`):
///   - Animated GIF/APNG/WebP, `> 20:1` long strips, and images larger than
///     `max_transcode_source_bytes` (e.g. `> 200 MiB` on `--local`) are promoted directly to
///     lossless `Document` **without reading the file into RAM**.
///   - Static images with `ratio <= 20:1` and `len <= max_transcode_source_bytes` are decoded
///     directly from disk via `ImageReader::open` behind `IMAGE_TRANSCODE_SEMAPHORE` +
///     `image::Limits` (`<= 16_384` px, `<= 256 MiB` decode allocation) and encoded to a
///     `<= 10 MiB` RGB JPEG `Photo` (falling back to streaming `Document` on decode limit errors).
pub async fn prepare_telegram_image_payload_for_upload(
    payload: MediaPayload,
    mime_type: String,
    filename: String,
    max_transcode_source_bytes: u64,
) -> ImagePayloadDisposition {
    match payload {
        MediaPayload::Memory(bytes) => {
            match prepare_telegram_image_for_upload(bytes, mime_type, filename).await {
                ImageUploadDisposition::Photo {
                    bytes,
                    mime_type,
                    filename,
                    transcoded,
                } => ImagePayloadDisposition::Photo {
                    payload: MediaPayload::Memory(bytes),
                    mime_type,
                    filename,
                    transcoded,
                },
                ImageUploadDisposition::Document {
                    bytes,
                    mime_type,
                    filename,
                    reason,
                } => ImagePayloadDisposition::Document {
                    payload: MediaPayload::Memory(bytes),
                    mime_type,
                    filename,
                    reason,
                },
                ImageUploadDisposition::DegradeToLink { reason } => {
                    ImagePayloadDisposition::DegradeToLink { reason }
                }
            }
        }
        MediaPayload::Spooled {
            file,
            len,
            head_sniff,
        } => {
            let path_for_header = file.path().to_path_buf();
            let head_for_header = head_sniff.clone();
            let header = tokio::task::spawn_blocking(move || {
                inspect_image_header_spooled(&head_for_header, &path_for_header)
            })
            .await
            .ok()
            .flatten();

            let Some(info) = header else {
                return ImagePayloadDisposition::DegradeToLink {
                    reason: format!(
                        "unrecognized spooled image payload ({len} bytes) exceeded 10 MiB photo cap"
                    ),
                };
            };

            if info.is_animated {
                return ImagePayloadDisposition::Document {
                    payload: MediaPayload::Spooled {
                        file,
                        len,
                        head_sniff,
                    },
                    mime_type,
                    filename,
                    reason: "animated image exceeded 10 MiB photo cap; sent as lossless document"
                        .to_owned(),
                };
            }

            if info.exceeds_telegram_aspect_ratio() {
                return ImagePayloadDisposition::Document {
                    payload: MediaPayload::Spooled {
                        file,
                        len,
                        head_sniff,
                    },
                    mime_type,
                    filename,
                    reason: format!(
                        "image dimensions {}x{} exceed Telegram 20:1 photo aspect ratio; sent as lossless document",
                        info.width, info.height
                    ),
                };
            }

            if len > max_transcode_source_bytes {
                return ImagePayloadDisposition::Document {
                    payload: MediaPayload::Spooled {
                        file,
                        len,
                        head_sniff,
                    },
                    mime_type,
                    filename,
                    reason: format!(
                        "high-resolution image ({len} bytes) exceeds {} MiB transcode ceiling; sent as lossless document",
                        max_transcode_source_bytes / (1024 * 1024)
                    ),
                };
            }

            let permit = IMAGE_TRANSCODE_SEMAPHORE
                .acquire()
                .await
                .expect("image transcode semaphore is never closed");
            let path_for_transcode = file.path().to_path_buf();
            let transcode_result = tokio::task::spawn_blocking(move || {
                transcode_static_image_file_to_telegram_jpeg(&path_for_transcode)
            })
            .await;
            drop(permit);

            match transcode_result {
                Ok(Ok(jpeg_bytes)) if jpeg_bytes.len() <= TELEGRAM_PHOTO_MAX_BYTES => {
                    let jpg_name = replace_filename_extension(&filename, "jpg");
                    ImagePayloadDisposition::Photo {
                        payload: MediaPayload::Memory(Bytes::from(jpeg_bytes)),
                        mime_type: "image/jpeg".to_owned(),
                        filename: jpg_name,
                        transcoded: true,
                    }
                }
                Ok(Ok(_)) => ImagePayloadDisposition::Document {
                    payload: MediaPayload::Spooled {
                        file,
                        len,
                        head_sniff,
                    },
                    mime_type,
                    filename,
                    reason:
                        "transcoded JPEG still exceeded 10 MiB photo cap; sent as lossless document"
                            .to_owned(),
                },
                Ok(Err(reason)) => {
                    tracing::warn!(
                        filename = %filename,
                        bytes = len,
                        error = %reason,
                        "disk-spooled image transcode skipped/failed; falling back to Telegram document upload"
                    );
                    ImagePayloadDisposition::Document {
                        payload: MediaPayload::Spooled {
                            file,
                            len,
                            head_sniff,
                        },
                        mime_type,
                        filename,
                        reason: format!("image transcode failed ({reason}); sent as document"),
                    }
                }
                Err(join_err) => {
                    tracing::warn!(
                        filename = %filename,
                        error = %join_err,
                        "blocking spooled image transcode panicked; falling back to Telegram document upload"
                    );
                    ImagePayloadDisposition::Document {
                        payload: MediaPayload::Spooled {
                            file,
                            len,
                            head_sniff,
                        },
                        mime_type,
                        filename,
                        reason: "image transcode task aborted; sent as lossless document"
                            .to_owned(),
                    }
                }
            }
        }
    }
}

fn inspect_image_header_spooled(head_sniff: &[u8], path: &Path) -> Option<ImageHeaderInfo> {
    // For GIFs larger than `head_sniff`, inspect via buffered file read if frame 2 wasn't seen in
    // the leading 64 KiB (a >16 MiB GIF is almost always animated!).
    if head_sniff.starts_with(b"GIF87a") || head_sniff.starts_with(b"GIF89a") {
        if let Some(info) = inspect_gif_header(head_sniff)
            && info.is_animated
        {
            return Some(info);
        }
        if let Ok(reader) = ImageReader::open(path).and_then(|r| r.with_guessed_format())
            && let Ok((w, h)) = reader.into_dimensions()
        {
            // A >16 MiB GIF is treated as animated/lossless Document to preserve frames without
            // loading the whole GIF into memory.
            return Some(ImageHeaderInfo {
                width: w,
                height: h,
                is_animated: true,
            });
        }
    }

    if let Some(info) = inspect_image_header(head_sniff) {
        return Some(info);
    }

    // Large JPEGs with oversized EXIF/ICC/XMP headers may place SOF0 past 64 KiB; `ImageReader::open`
    // streams markers directly from disk without decoding pixel buffers.
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let format = reader.format()?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif
    ) {
        return None;
    }
    let (width, height) = reader.into_dimensions().ok()?;
    Some(ImageHeaderInfo {
        width,
        height,
        is_animated: format == ImageFormat::Gif,
    })
}

/// Synchronously decode a disk-spooled image file, orient, proportionally downscale, flatten alpha
/// onto white, and encode as high-quality JPEG fitting within `TELEGRAM_PHOTO_MAX_BYTES`.
pub fn transcode_static_image_file_to_telegram_jpeg(path: &Path) -> Result<Vec<u8>, String> {
    let reader = ImageReader::open(path)
        .map_err(|err| format!("failed to open spooled image file: {err}"))?
        .with_guessed_format()
        .map_err(|err| format!("failed to probe spooled image format: {err}"))?;
    decode_and_transcode_reader(reader)
}

/// Synchronously decode, orient, proportionally downscale (when `w + h > 9_600`), flatten alpha
/// onto white, and encode as high-quality JPEG fitting within `TELEGRAM_PHOTO_MAX_BYTES`.
pub fn transcode_static_image_to_telegram_jpeg(raw: &[u8]) -> Result<Vec<u8>, String> {
    let reader = ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .map_err(|err| format!("failed to probe image format: {err}"))?;
    decode_and_transcode_reader(reader)
}

fn decode_and_transcode_reader<R: std::io::BufRead + std::io::Seek>(
    mut reader: ImageReader<R>,
) -> Result<Vec<u8>, String> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_TRANSCODE_IMAGE_DIM);
    limits.max_image_height = Some(MAX_TRANSCODE_IMAGE_DIM);
    limits.max_alloc = Some(MAX_TRANSCODE_ALLOC_BYTES);
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|err| format!("failed to initialize image decoder: {err}"))?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder)
        .map_err(|err| format!("failed to decode image pixels: {err}"))?;
    img.apply_orientation(orientation);

    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err("image has zero width or height".to_owned());
    }
    let min_side = u64::from(w.min(h));
    let max_side = u64::from(w.max(h));
    if max_side > min_side.saturating_mul(TELEGRAM_PHOTO_MAX_ASPECT_RATIO) {
        return Err(format!(
            "decoded dimensions {w}x{h} exceed 20:1 photo aspect ratio"
        ));
    }

    if w.saturating_add(h) > TELEGRAM_PHOTO_MAX_DIM_SUM {
        let (new_w, new_h) = compute_scaled_dimensions(w, h, TELEGRAM_PHOTO_TARGET_DIM_SUM);
        img = img.resize_exact(new_w, new_h, FilterType::CatmullRom);
    }

    let mut rgb = flatten_to_rgb_on_white(&img);
    drop(img);

    for quality in [90u8, 82, 74, 65] {
        let encoded = encode_rgb_jpeg(&rgb, quality)?;
        if encoded.len() <= TELEGRAM_PHOTO_MAX_BYTES {
            return Ok(encoded);
        }
    }

    // One additional 0.8x proportional shrink if even Q65 exceeded 10 MiB (ultra-high-frequency noise).
    let (rw, rh) = (
        ((rgb.width() as f64) * 0.8).floor().max(1.0) as u32,
        ((rgb.height() as f64) * 0.8).floor().max(1.0) as u32,
    );
    rgb = image::imageops::resize(&rgb, rw, rh, FilterType::CatmullRom);
    for quality in [78u8, 68] {
        let encoded = encode_rgb_jpeg(&rgb, quality)?;
        if encoded.len() <= TELEGRAM_PHOTO_MAX_BYTES {
            return Ok(encoded);
        }
    }

    Err("transcoded JPEG exceeded 10 MiB after quality and dimension step-down".to_owned())
}

fn compute_scaled_dimensions(w: u32, h: u32, target_sum: u32) -> (u32, u32) {
    let sum = f64::from(w) + f64::from(h);
    let scale = f64::from(target_sum) / sum;
    let mut new_w = ((f64::from(w) * scale).floor() as u32).max(1);
    let mut new_h = ((f64::from(h) * scale).floor() as u32).max(1);
    while new_w.saturating_add(new_h) > TELEGRAM_PHOTO_MAX_DIM_SUM {
        if new_w >= new_h && new_w > 1 {
            new_w -= 1;
        } else if new_h > 1 {
            new_h -= 1;
        } else {
            break;
        }
    }
    (new_w, new_h)
}

fn flatten_to_rgb_on_white(img: &DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        if a == 255 {
            rgb.put_pixel(x, y, Rgb([r, g, b]));
        } else if a == 0 {
            rgb.put_pixel(x, y, Rgb([255, 255, 255]));
        } else {
            let alpha = u16::from(a);
            let inv = 255u16 - alpha;
            let blend = |c: u8| -> u8 { ((u16::from(c) * alpha + 255u16 * inv + 127) / 255) as u8 };
            rgb.put_pixel(x, y, Rgb([blend(r), blend(g), blend(b)]));
        }
    }
    rgb
}

fn encode_rgb_jpeg(rgb: &RgbImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(256 * 1024);
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|err| format!("JPEG encode failed: {err}"))?;
    Ok(out)
}

/// Default maximum blob size for plugin image uploads (`976_562` bytes, safely under Bluesky's
/// `1,000,000` byte `uploadBlob` ceiling).
pub const PLUGIN_UPLOAD_DEFAULT_MAX_BYTES: usize = 976_562;

/// Default maximum width or height for plugin image uploads (`2048` px).
pub const PLUGIN_UPLOAD_DEFAULT_MAX_DIM: u32 = 2048;

/// Prepared image ready for JS channel plugin binary upload (`fc.fetchImageForUpload`), carrying
/// exact pixel dimensions for platforms like Bluesky `aspectRatio`.
#[derive(Debug, Clone)]
pub struct PreparedPluginImage {
    pub bytes: Bytes,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
}

/// Inspect and (if needed) downscale/re-encode a downloaded image so it fits within `max_bytes`
/// and `max_dimension` while preserving aspect ratio, EXIF orientation, and OOM bounds.
pub async fn prepare_plugin_image_for_upload(
    bytes: Bytes,
    mime_type: String,
    max_bytes: usize,
    max_dimension: u32,
) -> Result<PreparedPluginImage, String> {
    let clamped_max_bytes = max_bytes.clamp(16 * 1024, TELEGRAM_PHOTO_MAX_BYTES);
    let clamped_max_dim = max_dimension.clamp(64, 4096);

    let Some(header) = inspect_image_header(&bytes) else {
        return Err(
            "downloaded payload is not a supported PNG, JPEG, WebP, or GIF image".to_owned(),
        );
    };
    if header.width == 0 || header.height == 0 {
        return Err("image has zero width or height".to_owned());
    }

    let norm_mime = mime_type.trim().to_ascii_lowercase();
    let is_passthrough_mime = matches!(
        norm_mime.as_str(),
        "image/jpeg" | "image/png" | "image/webp"
    );
    if !header.is_animated
        && is_passthrough_mime
        && bytes.len() <= clamped_max_bytes
        && header.width <= clamped_max_dim
        && header.height <= clamped_max_dim
    {
        return Ok(PreparedPluginImage {
            bytes,
            mime_type: norm_mime,
            width: header.width,
            height: header.height,
        });
    }

    let permit = IMAGE_TRANSCODE_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| "image transcode gate closed".to_owned())?;
    let res = tokio::task::spawn_blocking(move || {
        transcode_image_for_plugin_budget(&bytes, clamped_max_bytes, clamped_max_dim)
    })
    .await;
    drop(permit);

    match res {
        Ok(Ok(prepared)) => Ok(prepared),
        Ok(Err(err)) => Err(err),
        Err(join_err) => Err(format!("image transcode task panicked: {join_err}")),
    }
}

fn transcode_image_for_plugin_budget(
    bytes: &[u8],
    max_bytes: usize,
    max_dimension: u32,
) -> Result<PreparedPluginImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| format!("failed to probe image format: {err}"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_TRANSCODE_IMAGE_DIM);
    limits.max_image_height = Some(MAX_TRANSCODE_IMAGE_DIM);
    limits.max_alloc = Some(MAX_TRANSCODE_ALLOC_BYTES);
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|err| format!("failed to open image decoder: {err}"))?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder)
        .map_err(|err| format!("failed to decode image: {err}"))?;
    img.apply_orientation(orientation);

    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err("decoded image has zero dimensions".to_owned());
    }

    let mut rgb = flatten_to_rgb_on_white(&img);
    drop(img);

    if w > max_dimension || h > max_dimension {
        let scale = f64::from(max_dimension) / f64::from(w.max(h));
        let nw = ((f64::from(w) * scale).round() as u32).max(1);
        let nh = ((f64::from(h) * scale).round() as u32).max(1);
        rgb = image::imageops::resize(&rgb, nw, nh, FilterType::CatmullRom);
    }

    for quality in [85u8, 78, 70, 62, 52] {
        let encoded = encode_rgb_jpeg(&rgb, quality)?;
        if encoded.len() <= max_bytes {
            return Ok(PreparedPluginImage {
                bytes: Bytes::from(encoded),
                mime_type: "image/jpeg".to_owned(),
                width: rgb.width(),
                height: rgb.height(),
            });
        }
    }

    // Progressive dimension step-downs if image is still above `max_bytes`.
    for _ in 0..3 {
        let nw = ((u64::from(rgb.width()) * 3) / 4).max(64) as u32;
        let nh = ((u64::from(rgb.height()) * 3) / 4).max(64) as u32;
        rgb = image::imageops::resize(&rgb, nw, nh, FilterType::CatmullRom);
        for quality in [74u8, 62, 50] {
            let encoded = encode_rgb_jpeg(&rgb, quality)?;
            if encoded.len() <= max_bytes {
                return Ok(PreparedPluginImage {
                    bytes: Bytes::from(encoded),
                    mime_type: "image/jpeg".to_owned(),
                    width: rgb.width(),
                    height: rgb.height(),
                });
            }
        }
    }

    Err(format!(
        "transcoded JPEG still exceeded {max_bytes} byte upload budget after quality and dimension step-down"
    ))
}

fn replace_filename_extension(raw_filename: &str, new_ext: &str) -> String {
    let stem = raw_filename
        .rsplit_once('.')
        .map(|(base, _)| base)
        .filter(|base| !base.is_empty())
        .unwrap_or(raw_filename);
    let clean_stem = if stem.is_empty() { "image" } else { stem };
    format!("{clean_stem}.{new_ext}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    fn make_png_bytes(width: u32, height: u32, with_alpha: bool) -> Bytes {
        let mut buf = Vec::new();
        if with_alpha {
            let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
                ImageBuffer::from_fn(width, height, |x, y| {
                    if (x + y) % 2 == 0 {
                        Rgba([220, 40, 80, 0])
                    } else {
                        Rgba([40, 120, 220, 255])
                    }
                });
            DynamicImage::ImageRgba8(img)
                .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
                .expect("encode rgba png");
        } else {
            let img: RgbImage = ImageBuffer::from_fn(width, height, |x, y| {
                Rgb([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8])
            });
            DynamicImage::ImageRgb8(img)
                .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
                .expect("encode rgb png");
        }
        Bytes::from(buf)
    }

    #[tokio::test]
    async fn small_normal_png_passes_through_without_transcode() {
        let png = make_png_bytes(1215, 2000, false);
        assert!(png.len() <= TELEGRAM_PHOTO_MAX_BYTES);

        let prepared = prepare_telegram_image_for_upload(
            png.clone(),
            "image/png".to_owned(),
            "121555597_p0.png".to_owned(),
        )
        .await;

        match prepared {
            ImageUploadDisposition::Photo {
                bytes,
                mime_type,
                filename,
                transcoded,
            } => {
                assert!(!transcoded);
                assert_eq!(mime_type, "image/png");
                assert_eq!(filename, "121555597_p0.png");
                assert_eq!(bytes, png);
            }
            other => panic!("expected Photo pass-through, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn oversized_dimension_sum_png_downscales_and_transcodes_to_jpeg_photo() {
        // 600 x 9600 => w + h = 10_200 (> 10_000 Telegram photo limit), ratio = 16:1 (<= 20:1).
        let png = make_png_bytes(600, 9600, true);
        let hdr = inspect_image_header(&png).expect("png header");
        assert_eq!((hdr.width, hdr.height), (600, 9600));
        assert!(hdr.exceeds_telegram_dim_sum());
        assert!(!hdr.exceeds_telegram_aspect_ratio());

        let prepared = prepare_telegram_image_for_upload(
            png,
            "image/png".to_owned(),
            "pixiv_huge.png".to_owned(),
        )
        .await;

        match prepared {
            ImageUploadDisposition::Photo {
                bytes,
                mime_type,
                filename,
                transcoded,
            } => {
                assert!(transcoded);
                assert_eq!(mime_type, "image/jpeg");
                assert_eq!(filename, "pixiv_huge.jpg");
                assert!(bytes.len() <= TELEGRAM_PHOTO_MAX_BYTES);

                let out_hdr = inspect_image_header(&bytes).expect("jpeg header");
                assert!(!out_hdr.exceeds_telegram_dim_sum());
                assert!(!out_hdr.exceeds_telegram_aspect_ratio());
                assert!(out_hdr.width < 600 && out_hdr.height < 9600);
            }
            other => panic!("expected transcoded Photo, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn extreme_aspect_ratio_long_strip_promotes_to_lossless_document() {
        // 300 x 7000 => ratio = 23.3:1 (> 20:1 Telegram photo cap).
        let png = make_png_bytes(300, 7000, false);
        let hdr = inspect_image_header(&png).expect("png header");
        assert!(hdr.exceeds_telegram_aspect_ratio());

        let prepared = prepare_telegram_image_for_upload(
            png.clone(),
            "image/png".to_owned(),
            "long_comic.png".to_owned(),
        )
        .await;

        match prepared {
            ImageUploadDisposition::Document {
                bytes,
                mime_type,
                filename,
                reason,
            } => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(filename, "long_comic.png");
                assert_eq!(bytes, png);
                assert!(reason.contains("20:1"));
            }
            other => panic!("expected Document promotion, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn huge_header_decompression_bomb_falls_back_safely_to_document_without_oom() {
        // Synthetic PNG header claiming 50_000 x 50_000 (well above MAX_TRANSCODE_IMAGE_DIM = 16_384).
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&50_000u32.to_be_bytes());
        fake_png.extend_from_slice(&50_000u32.to_be_bytes());
        fake_png.extend_from_slice(&[8, 6, 0, 0, 0]); // bit depth, RGBA, compression, filter, interlace
        fake_png.extend_from_slice(&[0u8; 4]); // dummy CRC

        let prepared = prepare_telegram_image_for_upload(
            Bytes::from(fake_png),
            "image/png".to_owned(),
            "bomb.png".to_owned(),
        )
        .await;

        assert!(matches!(prepared, ImageUploadDisposition::Document { .. }));
    }

    #[tokio::test]
    async fn unrecognized_oversized_bytes_degrade_to_link_instead_of_document() {
        let bogus = Bytes::from(vec![b'X'; TELEGRAM_PHOTO_MAX_BYTES + 1024]);
        let prepared = prepare_telegram_image_for_upload(
            bogus,
            "image/jpeg".to_owned(),
            "bogus.jpg".to_owned(),
        )
        .await;
        assert!(matches!(
            prepared,
            ImageUploadDisposition::DegradeToLink { .. }
        ));
    }

    #[test]
    fn detects_animated_gif_and_static_gif_without_decoding() {
        // Minimal 2-frame GIF89a header + two 0x2C image descriptors.
        let mut animated_gif = Vec::new();
        animated_gif.extend_from_slice(b"GIF89a");
        animated_gif.extend_from_slice(&10u16.to_le_bytes());
        animated_gif.extend_from_slice(&10u16.to_le_bytes());
        animated_gif.extend_from_slice(&[0x00, 0x00, 0x00]); // no GCT
        // Frame 1
        animated_gif.push(0x2C);
        animated_gif.extend_from_slice(&[0; 9]);
        animated_gif.extend_from_slice(&[2, 0]); // LZW min code size + empty sub-block terminator
        // Frame 2
        animated_gif.push(0x2C);
        animated_gif.extend_from_slice(&[0; 9]);
        animated_gif.extend_from_slice(&[2, 0]);
        animated_gif.push(0x3B);

        let info = inspect_image_header(&animated_gif).expect("animated gif header");
        assert_eq!((info.width, info.height), (10, 10));
        assert!(info.is_animated);

        // Minimal 1-frame GIF89a.
        let mut static_gif = Vec::new();
        static_gif.extend_from_slice(b"GIF89a");
        static_gif.extend_from_slice(&16u16.to_le_bytes());
        static_gif.extend_from_slice(&12u16.to_le_bytes());
        static_gif.extend_from_slice(&[0x00, 0x00, 0x00]);
        static_gif.push(0x2C);
        static_gif.extend_from_slice(&[0; 9]);
        static_gif.extend_from_slice(&[2, 0]);
        static_gif.push(0x3B);

        let s_info = inspect_image_header(&static_gif).expect("static gif header");
        assert_eq!((s_info.width, s_info.height), (16, 12));
        assert!(!s_info.is_animated);
    }
}
