//! Re-encoding of the image payloads found inside an EPUB.
//!
//! Everything here is fallible-by-design: any image that cannot be decoded,
//! quantized, or re-encoded is simply kept as-is by the caller. A broken
//! image must never abort the shrink of a whole book.

use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use jpeg_encoder::{ChromaSubsamplingMethod, ColorType, SamplingFactor};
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
/// the book's manifest media-types if transcoded), or any encode failure.
/// The caller additionally discards results that are not strictly smaller.
pub(crate) fn recompress(kind: ImageKind, data: &[u8], quality: Quality) -> Option<Vec<u8>> {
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

fn encode_jpeg(img: &DynamicImage, jpeg_quality: u8) -> Option<Vec<u8>> {
    // JPEG has no alpha; to_rgb8 drops it (EPUB JPEGs never carry meaningful
    // alpha anyway). Re-encoding also strips metadata, which is intended.
    let rgb = img.to_rgb8();
    let width = u16::try_from(rgb.width()).ok()?;
    let height = u16::try_from(rgb.height()).ok()?;
    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, jpeg_quality);
    // Optimised tables save several percent with no visible change; see the
    // measurement in the pull request. Progressive scans made files larger in
    // this encoder and are left off.
    encoder.set_optimized_huffman_tables(true);
    encoder.set_chroma_subsampling_method(ChromaSubsamplingMethod::Average);
    if has_sharp_colour_edges(rgb.as_raw(), rgb.width(), rgb.height()) {
        encoder.set_sampling_factor(SamplingFactor::F_1_1);
    } else {
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
    }
    encoder
        .encode(rgb.as_raw(), width, height, ColorType::Rgb)
        .ok()?;
    Some(out)
}

/// Detect pictures where 4:2:0 chroma subsampling would visibly bleed colour
/// across sharp edges: red/blue lines and letters on white, screenshots and
/// flat-colour comics. Works on pixel values, not names. A 2x2 block is
/// "sharp" when its two chroma proxies (R-G and B-G) vary strongly inside the
/// block; a handful of such blocks is enough (photos have few or none).
fn has_sharp_colour_edges(rgb: &[u8], width: u32, height: u32) -> bool {
    const SHARP_BLOCKS: usize = 4;
    // A block whose total mean absolute chroma deviation exceeds 45 on the
    // 0..255 proxy scale is a saturated colour edge (white-to-red is around 100).
    const SHARP_DEVIATION_16: i32 = 45 * 16;

    let width = width as usize;
    let height = height as usize;
    if width < 2 || height < 2 {
        return false;
    }
    let row_bytes = width * 3;
    let mut sharp = 0usize;

    for y in (0..height - 1).step_by(2) {
        let row0 = &rgb[y * row_bytes..y * row_bytes + row_bytes];
        let row1 = &rgb[(y + 1) * row_bytes..(y + 1) * row_bytes + row_bytes];
        for x in (0..width - 1).step_by(2) {
            let p = x * 3;
            let (r0, g0, b0) = (
                i32::from(row0[p]),
                i32::from(row0[p + 1]),
                i32::from(row0[p + 2]),
            );
            let (r1, g1, b1) = (
                i32::from(row0[p + 3]),
                i32::from(row0[p + 4]),
                i32::from(row0[p + 5]),
            );
            let (r2, g2, b2) = (
                i32::from(row1[p]),
                i32::from(row1[p + 1]),
                i32::from(row1[p + 2]),
            );
            let (r3, g3, b3) = (
                i32::from(row1[p + 3]),
                i32::from(row1[p + 4]),
                i32::from(row1[p + 5]),
            );

            let u0 = r0 - g0;
            let u1 = r1 - g1;
            let u2 = r2 - g2;
            let u3 = r3 - g3;
            let v0 = b0 - g0;
            let v1 = b1 - g1;
            let v2 = b2 - g2;
            let v3 = b3 - g3;
            let sum_u = u0 + u1 + u2 + u3;
            let sum_v = v0 + v1 + v2 + v3;
            let deviation = (4 * u0 - sum_u).abs()
                + (4 * u1 - sum_u).abs()
                + (4 * u2 - sum_u).abs()
                + (4 * u3 - sum_u).abs()
                + (4 * v0 - sum_v).abs()
                + (4 * v1 - sum_v).abs()
                + (4 * v2 - sum_v).abs()
                + (4 * v3 - sum_v).abs();
            if deviation > SHARP_DEVIATION_16 {
                sharp += 1;
                if sharp >= SHARP_BLOCKS {
                    return true;
                }
            }
        }
    }
    false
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

    fn jpeg_sof_sampling(data: &[u8]) -> (u8, u8) {
        let sof = data
            .windows(2)
            .position(|pair| pair == [0xFF, 0xC0])
            .expect("baseline SOF");
        let sampling = data[sof + 4 + 7];
        ((sampling >> 4) & 0x0F, sampling & 0x0F)
    }

    fn encode_test_jpeg(img: &DynamicImage) -> Vec<u8> {
        encode_jpeg(img, 70).expect("encode jpeg")
    }

    #[test]
    fn sharp_colour_line_art_and_screenshots_keep_444() {
        // Red and blue lines and letters on white, like coloured diagrams/UI.
        let img = image::RgbImage::from_fn(240, 120, |x, y| {
            let red_line = x % 24 == 0 || y % 24 == 0;
            let blue_text = (40..44).contains(&x) && (20..100).contains(&y);
            if red_line {
                image::Rgb([210, 20, 20])
            } else if blue_text {
                image::Rgb([20, 40, 210])
            } else {
                image::Rgb([255, 255, 255])
            }
        });
        let out = encode_test_jpeg(&DynamicImage::ImageRgb8(img));
        assert_eq!(jpeg_sof_sampling(&out), (1, 1));

        // A flat-colour comic panel with dark outlines.
        let comic = image::RgbImage::from_fn(200, 160, |x, y| {
            if x % 40 == 0 || y % 40 == 0 {
                image::Rgb([0, 0, 0])
            } else {
                image::Rgb([220, 40, 30])
            }
        });
        let out = encode_test_jpeg(&DynamicImage::ImageRgb8(comic));
        assert_eq!(jpeg_sof_sampling(&out), (1, 1));
    }

    #[test]
    fn smooth_photo_uses_420() {
        let img = image::RgbImage::from_fn(240, 160, |x, y| {
            image::Rgb([
                (x * 255 / 240) as u8,
                (y * 255 / 160) as u8,
                ((x + y) * 255 / 400) as u8,
            ])
        });
        assert!(!has_sharp_colour_edges(
            img.as_raw(),
            img.width(),
            img.height()
        ));
        let out = encode_test_jpeg(&DynamicImage::ImageRgb8(img));
        assert_eq!(jpeg_sof_sampling(&out), (2, 2));
    }

    #[test]
    fn garbage_is_left_alone() {
        assert!(recompress(ImageKind::Jpeg, b"not an image", Quality::Medium).is_none());
        assert!(recompress(ImageKind::Png, &[], Quality::Medium).is_none());
    }
}
