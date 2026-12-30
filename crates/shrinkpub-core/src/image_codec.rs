//! Re-encoding of the image payloads found inside an EPUB.
//!
//! Everything here is fallible-by-design: any image that cannot be decoded,
//! quantized, or re-encoded is simply kept as-is by the caller. A broken
//! image must never abort the shrink of a whole book.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::io::Cursor;

use crate::Quality;

/// Image payloads we know how to recompress, detected from the entry name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageKind {
    Jpeg,
    Png,
}

pub(crate) fn image_kind(entry_name: &str) -> Option<ImageKind> {
    let ext = entry_name.rsplit('.').next()?;
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some(ImageKind::Jpeg),
        "png" => Some(ImageKind::Png),
        _ => None,
    }
}

/// Re-encode `data` at the given tier. Returns `None` whenever the original
/// bytes should be kept instead: undecodable data, a format that does not
/// match the entry's extension (a PNG masquerading as `.jpg` would corrupt
/// the book's manifest media-types if transcoded), a truncated file the
/// decoder would tolerate by filling in the missing end, or any encode failure.
/// The caller additionally discards results that are not strictly smaller.
pub(crate) fn recompress(kind: ImageKind, data: &[u8], quality: Quality) -> Option<Vec<u8>> {
    // Decoders are deliberately forgiving of cut-off files and return a
    // partial picture. Re-encoding that would replace a broken original with
    // a different, valid-looking picture, so incomplete inputs pass through.
    if !is_complete(kind, data) {
        return None;
    }

    let mut reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let expected = match kind {
        ImageKind::Jpeg => ImageFormat::Jpeg,
        ImageKind::Png => ImageFormat::Png,
    };
    if reader.format() != Some(expected) {
        return None;
    }

    // A malformed dimension header must not be able to OOM the app.
    let mut limits = Limits::default();
    limits.max_image_width = Some(30_000);
    limits.max_image_height = Some(30_000);
    reader.limits(limits);

    let mut img = reader.decode().ok()?;
    if let Some(max_width) = quality.max_width() {
        if img.width() > max_width {
            img = img.resize(max_width, u32::MAX, FilterType::Lanczos3);
        }
    }

    match kind {
        ImageKind::Jpeg => encode_jpeg(&img, quality.jpeg_quality()),
        ImageKind::Png => encode_quantized_png(&img, quality.png_quality()),
    }
}

/// Whether the encoded stream is structurally complete enough to re-encode.
/// JPEG must reach an EOI marker after at least one scan; PNG must walk every
/// chunk to a zero-length IEND. Bytes after the end marker are ignored, since
/// cameras and scanners commonly append padding or a second block. Anything
/// broken or unusual is treated as incomplete and copied through untouched.
fn is_complete(kind: ImageKind, data: &[u8]) -> bool {
    match kind {
        ImageKind::Jpeg => jpeg_is_complete(data),
        ImageKind::Png => png_is_complete(data),
    }
}

fn jpeg_is_complete(data: &[u8]) -> bool {
    const SOI: [u8; 2] = [0xFF, 0xD8];
    if !data.starts_with(&SOI) {
        return false;
    }

    let mut offset = SOI.len();
    let mut saw_scan = false;
    loop {
        // Entropy-coded data is followed by a real marker; outside it every
        // element begins with 0xFF and may be preceded by fill bytes.
        if data.get(offset) != Some(&0xFF) {
            return false;
        }
        while data.get(offset) == Some(&0xFF) {
            offset += 1;
        }
        let Some(&marker) = data.get(offset) else {
            return false;
        };
        offset += 1;

        match marker {
            0xD9 => return saw_scan, // EOI
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            _ => {}
        }

        let Some(length_bytes) = data.get(offset..offset + 2) else {
            return false;
        };
        let length = u16::from_be_bytes(length_bytes.try_into().expect("2 bytes")) as usize;
        if length < 2 {
            return false;
        }
        let Some(segment_end) = offset.checked_add(length) else {
            return false;
        };
        if segment_end > data.len() {
            return false;
        }

        if marker == 0xDA {
            saw_scan = true;
            // Skip entropy-coded bytes: FF00 is a stuffed data byte and
            // FFD0..FFD7 are restart markers; any other marker ends the scan.
            let mut cursor = segment_end;
            loop {
                let Some(relative) = data[cursor..].iter().position(|&byte| byte == 0xFF) else {
                    return false;
                };
                cursor += relative;
                let mut next = cursor + 1;
                while data.get(next) == Some(&0xFF) {
                    next += 1;
                }
                let Some(&code) = data.get(next) else {
                    return false;
                };
                if code == 0x00 || (0xD0..=0xD7).contains(&code) {
                    cursor = next + 1;
                    continue;
                }
                offset = cursor;
                break;
            }
        } else {
            offset = segment_end;
        }
    }
}

fn png_is_complete(data: &[u8]) -> bool {
    const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if !data.starts_with(SIGNATURE) {
        return false;
    }

    let mut offset = SIGNATURE.len();
    let mut saw_ihdr = false;
    let mut saw_idat = false;
    loop {
        let Some(header) = data.get(offset..offset + 8) else {
            return false;
        };
        let length = u32::from_be_bytes(header[0..4].try_into().expect("4 bytes")) as usize;
        let chunk_type = &header[4..8];
        let Some(end) = offset
            .checked_add(12)
            .and_then(|value| value.checked_add(length))
        else {
            return false;
        };
        if end > data.len() {
            return false;
        }

        if chunk_type == b"IHDR" {
            saw_ihdr = true;
        } else if chunk_type == b"IDAT" {
            saw_idat = true;
        } else if chunk_type == b"IEND" {
            return length == 0 && saw_ihdr && saw_idat;
        }
        offset = end;
    }
}

fn encode_jpeg(img: &DynamicImage, jpeg_quality: u8) -> Option<Vec<u8>> {
    // JPEG has no alpha; to_rgb8 drops it (EPUB JPEGs never carry meaningful
    // alpha anyway). Re-encoding also strips metadata, which is intended.
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, jpeg_quality)
        .encode_image(&rgb)
        .ok()?;
    Some(out)
}

fn encode_quantized_png(img: &DynamicImage, (q_min, q_max): (u8, u8)) -> Option<Vec<u8>> {
    let rgba = img.to_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    let pixels: Vec<imagequant::RGBA> = rgba
        .pixels()
        .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3]))
        .collect();

    // A target below 100 makes imagequant *degrade toward the target*, and it
    // tightens the q_min floor 3× for images that already fit a 256-color
    // palette — so charts/line art (the common EPUB PNG) can fail the floor
    // even though they'd convert to an indexed palette losslessly. Retrying
    // at target 100 turns those into the optimal palette conversion (also the
    // smaller file: fewer colors mean more dithering noise, not fewer bytes),
    // while photos that truly can't meet the floor still fail both attempts
    // and are kept as-is by the caller.
    let (palette, indexed) = quantize(&pixels, width, height, q_min, q_max)
        .or_else(|| quantize(&pixels, width, height, q_min, 100))?;

    let mut encoder = lodepng::Encoder::new();
    encoder.set_palette(&palette).ok()?;
    encoder.encode(&indexed, width, height).ok()
}

type Quantized = (Vec<imagequant::RGBA>, Vec<u8>);

fn quantize(
    pixels: &[imagequant::RGBA],
    width: usize,
    height: usize,
    q_min: u8,
    q_max: u8,
) -> Option<Quantized> {
    let mut attr = imagequant::new();
    attr.set_quality(q_min, q_max).ok()?;
    let mut liq_img = attr.new_image(pixels, width, height, 0.0).ok()?;
    let mut quantized = attr.quantize(&mut liq_img).ok()?;
    quantized.set_dithering_level(1.0).ok()?;
    quantized.remapped(&mut liq_img).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_is_detected_from_extension_case_insensitively() {
        assert_eq!(image_kind("OEBPS/img/a.JPG"), Some(ImageKind::Jpeg));
        assert_eq!(image_kind("a.jpeg"), Some(ImageKind::Jpeg));
        assert_eq!(image_kind("cover.PNG"), Some(ImageKind::Png));
        assert_eq!(image_kind("chapter1.xhtml"), None);
        assert_eq!(image_kind("noextension"), None);
    }

    #[test]
    fn mismatched_extension_is_left_alone() {
        // PNG bytes in a file the manifest calls a JPEG: must not transcode.
        let png = {
            let img = DynamicImage::new_rgb8(8, 8);
            let mut out = Vec::new();
            img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
                .unwrap();
            out
        };
        assert!(recompress(ImageKind::Jpeg, &png, Quality::Medium).is_none());
        assert!(recompress(ImageKind::Png, &png, Quality::Medium).is_some());
    }

    #[test]
    fn garbage_is_left_alone() {
        assert!(recompress(ImageKind::Jpeg, b"not an image", Quality::Medium).is_none());
        assert!(recompress(ImageKind::Png, &[], Quality::Medium).is_none());
    }

    fn sample_jpeg() -> Vec<u8> {
        let rgb = image::RgbImage::from_fn(96, 64, |x, y| {
            image::Rgb([(x * 3) as u8, (y * 4) as u8, ((x + y) * 2) as u8])
        });
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&rgb)
            .unwrap();
        out
    }

    fn sample_png() -> Vec<u8> {
        let img = DynamicImage::new_rgb8(96, 64);
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn trailing_bytes_after_the_end_marker_are_allowed() {
        let mut jpeg = sample_jpeg();
        jpeg.extend_from_slice(b"\r\n\0camera padding or a second block");
        assert!(is_complete(ImageKind::Jpeg, &jpeg));
        assert!(recompress(ImageKind::Jpeg, &jpeg, Quality::Medium).is_some());

        let mut png = sample_png();
        png.extend_from_slice(b"trailing bytes after IEND");
        assert!(is_complete(ImageKind::Png, &png));
        assert!(recompress(ImageKind::Png, &png, Quality::Medium).is_some());
    }

    #[test]
    fn exif_thumbnail_end_marker_does_not_make_a_cut_jpeg_complete() {
        let jpeg = sample_jpeg();
        let thumbnail = b"Exif\0\0\xFF\xD8\xFF\xE0\x00\x02\xFF\xD9";
        let mut with_app1 = Vec::new();
        with_app1.extend_from_slice(&jpeg[..2]);
        with_app1.extend_from_slice(&[0xFF, 0xE1]);
        with_app1.extend_from_slice(&((thumbnail.len() + 2) as u16).to_be_bytes());
        with_app1.extend_from_slice(thumbnail);
        with_app1.extend_from_slice(&jpeg[2..]);
        assert!(is_complete(ImageKind::Jpeg, &with_app1));

        // Remove the real end of the picture; the thumbnail EOI before the
        // scan must not count as the end of the main image.
        let cut = &with_app1[..with_app1.len() - 10];
        assert!(!is_complete(ImageKind::Jpeg, cut));
    }

    #[test]
    fn cut_png_remains_incomplete() {
        let png = sample_png();
        assert!(!is_complete(ImageKind::Png, &png[..png.len() - 8]));
        assert!(is_complete(ImageKind::Png, &png));
    }
}
