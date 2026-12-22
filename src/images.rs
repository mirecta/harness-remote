use std::io::Cursor;

use anyhow::Result;
use image::{GenericImageView, ImageFormat};

/// Prepares an image for an agent: scaled so the long side is at most `max_px`,
/// re-encoded as PNG (if it has transparency or is small) or JPEG.
pub fn for_agent(bytes: &[u8], max_px: u32) -> Result<(Vec<u8>, &'static str)> {
    let img = match image::load_from_memory(bytes) {
        Ok(i) => i,
        // Unknown format (e.g. SVG): hand it over untouched if it is small.
        Err(e) => anyhow::bail!("cannot decode image: {e}"),
    };
    let (w, h) = img.dimensions();
    let img = if w.max(h) > max_px { img.resize(max_px, max_px, image::imageops::FilterType::Lanczos3) } else { img };
    let mut out = Vec::new();
    if img.color().has_alpha() || bytes.len() < 300 * 1024 {
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
        if out.len() < 3 * 1024 * 1024 {
            return Ok((out, "image/png"));
        }
        out.clear();
    }
    let rgb = image::DynamicImage::ImageRgb8(img.to_rgb8());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    enc.encode_image(&rgb)?;
    Ok((out, "image/jpeg"))
}

/// Preview for the board and task pages: long side at most `max_px`, JPEG (PNG when transparent).
/// None when the original is already small or cannot be decoded.
pub fn thumbnail(bytes: &[u8], max_px: u32) -> Option<(Vec<u8>, &'static str)> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = img.dimensions();
    if w.max(h) <= max_px && bytes.len() < 300 * 1024 {
        return None;
    }
    let img = if w.max(h) > max_px { img.resize(max_px, max_px, image::imageops::FilterType::Triangle) } else { img };
    let mut out = Vec::new();
    if img.color().has_alpha() {
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).ok()?;
        return (out.len() < bytes.len()).then_some((out, "image/png"));
    }
    let rgb = image::DynamicImage::ImageRgb8(img.to_rgb8());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82).encode_image(&rgb).ok()?;
    Some((out, "image/jpeg"))
}
