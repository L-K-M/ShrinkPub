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
        ImageKind::Png => encode_quantized_png(&img, quality),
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

fn encode_quantized_png(img: &DynamicImage, quality: Quality) -> Option<Vec<u8>> {
    let rgba = img.to_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    let (base_min, base_max) = quality.png_quality();
    let limit = quality.png_error_limit();
    let mut q_min = base_min;
    let mut q_max = base_max;

    // Start at the tier's palette settings. If the measured difference against
    // the source is over the tier's limit, retry with more colours; if even the
    // retries cannot stay within the limit, keep the original bytes instead of
    // returning a visibly worse picture. Dithering is gentler than the old
    // full strength: it keeps soft gradients smooth without the noisy speckle.
    for attempt in 0..=5 {
        let quantized = quantize(&rgba, q_min, q_max, 0.25, 256)
            .or_else(|| quantize(&rgba, q_min, 100, 0.25, 256));
        let (palette, indexed) = quantized?;
        if composite_mae(&rgba, &palette, &indexed) <= limit {
            let mut encoder = lodepng::Encoder::new();
            encoder.set_palette(&palette).ok()?;
            return encoder.encode(&indexed, width, height).ok();
        }
        if attempt == 5 || q_max >= 100 {
            break;
        }
        q_min = (q_min + 5).min(95);
        q_max = (q_max + 5).min(100);
    }
    None
}

/// Mean absolute RGB difference after compositing both images over the same
/// neutral grey; transparent pixels therefore count by their visible effect
/// and ignore hidden RGB values.
fn composite_mae(rgba: &image::RgbaImage, palette: &[imagequant::RGBA], indexed: &[u8]) -> f32 {
    let mut palette_rgb = [[0i32; 3]; 256];
    for (slot, color) in palette_rgb.iter_mut().zip(palette) {
        *slot = composite_pixel([
            i32::from(color.r),
            i32::from(color.g),
            i32::from(color.b),
            i32::from(color.a),
        ]);
    }
    let mut total = 0u64;
    for (pixel, &index) in rgba.pixels().zip(indexed) {
        let original = composite_pixel([
            i32::from(pixel[0]),
            i32::from(pixel[1]),
            i32::from(pixel[2]),
            i32::from(pixel[3]),
        ]);
        let mapped = palette_rgb[usize::from(index)];
        for channel in 0..3 {
            total += u64::from((original[channel] - mapped[channel]).unsigned_abs());
        }
    }
    let pixels = rgba.width() as usize * rgba.height() as usize;
    total as f32 / (pixels * 3) as f32
}

fn composite_pixel([r, g, b, a]: [i32; 4]) -> [i32; 3] {
    let over_grey = |channel: i32| (channel * a + 128 * (255 - a) + 127) / 255;
    [over_grey(r), over_grey(g), over_grey(b)]
}

type Quantized = (Vec<imagequant::RGBA>, Vec<u8>);

fn quantize(
    rgba: &image::RgbaImage,
    q_min: u8,
    q_max: u8,
    dither: f32,
    max_colors: u32,
) -> Option<Quantized> {
    let pixels: Vec<imagequant::RGBA> = rgba
        .pixels()
        .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3]))
        .collect();
    let mut attr = imagequant::new();
    attr.set_quality(q_min, q_max).ok()?;
    attr.set_max_colors(max_colors).ok()?;
    let mut liq_img = attr
        .new_image_borrowed(&pixels, rgba.width() as usize, rgba.height() as usize, 0.0)
        .ok()?;
    let mut quantized = attr.quantize(&mut liq_img).ok()?;
    quantized.set_dithering_level(dither).ok()?;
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

    fn composite_mae_images(a: &image::RgbaImage, b: &image::RgbaImage) -> f32 {
        let mut total = 0u64;
        for (pa, pb) in a.pixels().zip(b.pixels()) {
            let ca = composite_pixel([
                i32::from(pa[0]),
                i32::from(pa[1]),
                i32::from(pa[2]),
                i32::from(pa[3]),
            ]);
            let cb = composite_pixel([
                i32::from(pb[0]),
                i32::from(pb[1]),
                i32::from(pb[2]),
                i32::from(pb[3]),
            ]);
            for channel in 0..3 {
                total += u64::from((ca[channel] - cb[channel]).unsigned_abs());
            }
        }
        let pixels = a.width() as usize * a.height() as usize;
        total as f32 / (pixels * 3) as f32
    }

    fn png_bytes(img: &DynamicImage) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn photographic_png_meets_the_difference_limit_with_more_colours() {
        // Many subtly different tones: the tier's first palette is too coarse
        // and the retry must spend more colours to meet the limit.
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(240, 160, |x, y| {
            let cell = (x / 15) + (y / 10) * 16;
            image::Rgb([
                (80 + cell) as u8,
                (90 + cell) as u8,
                (200u32.saturating_sub(cell / 2)) as u8,
            ])
        }));
        let input = png_bytes(&img);
        let before = img.to_rgba8();
        let (base_palette, base_indexed) = quantize(&before, 30, 70, 0.25, 256)
            .or_else(|| quantize(&before, 30, 100, 0.25, 256))
            .unwrap();
        let base_error = composite_mae(&before, &base_palette, &base_indexed);
        assert!(
            base_error > Quality::Medium.png_error_limit(),
            "base error {base_error} should exceed the limit so retry is exercised"
        );
        let out = recompress(ImageKind::Png, &input, Quality::Medium).unwrap();
        let decoded = lodepng::decode32(&out).unwrap();
        let bytes: Vec<u8> = decoded
            .buffer
            .into_iter()
            .flat_map(|p| [p.r, p.g, p.b, p.a])
            .collect();
        let after =
            image::RgbaImage::from_raw(decoded.width as u32, decoded.height as u32, bytes).unwrap();
        let error = composite_mae_images(&before, &after);
        assert!(
            error <= Quality::Medium.png_error_limit() + 0.05,
            "difference {error} exceeds limit"
        );
        assert!(out.len() < input.len());
    }

    #[test]
    fn png_that_is_still_visibly_worse_is_kept() {
        let mut seed = 0x9e37_79b9u32;
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(80, 80, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8])
        }));
        let input = png_bytes(&img);
        assert!(recompress(ImageKind::Png, &input, Quality::Medium).is_none());
    }

    #[test]
    fn garbage_is_left_alone() {
        assert!(recompress(ImageKind::Jpeg, b"not an image", Quality::Medium).is_none());
        assert!(recompress(ImageKind::Png, &[], Quality::Medium).is_none());
    }
}
