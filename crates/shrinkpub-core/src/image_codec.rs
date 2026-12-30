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
    let pixels: Vec<imagequant::RGBA> = rgba
        .pixels()
        .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3]))
        .collect();
    let target = quality.png_ssim_target();
    let (q_min, q_max) = quality.png_quality();

    // First palette at the tier's own settings. If its measured structure is
    // below the tier's target, grow the palette in coarse steps until it is
    // reached. If even 256 colours are below the decent floor, keep the
    // original bytes rather than ship a visibly worse picture.
    let mut best: Option<(Vec<imagequant::RGBA>, Vec<u8>, f32)> = None;
    let base = quantize(&pixels, width, height, q_min, q_max, 0.25, 256)
        .or_else(|| quantize(&pixels, width, height, q_min, 100, 0.25, 256));
    if let Some((palette, indexed)) = base {
        let score = mean_ssim(&rgba, &palette, &indexed);
        if score >= target {
            return encode_palette(&palette, &indexed, width, height);
        }
        best = Some((palette, indexed, score));
    }

    let base_colours = best
        .as_ref()
        .map_or(0, |(palette, _, _)| palette.len() as u32);
    for colours in [32u32, 64, 128, 256] {
        if colours <= base_colours {
            continue;
        }
        let Some((palette, indexed)) = quantize(&pixels, width, height, 0, 100, 0.25, colours)
        else {
            continue;
        };
        let score = mean_ssim(&rgba, &palette, &indexed);
        let better = best
            .as_ref()
            .is_none_or(|(_, _, best_score)| score > *best_score);
        if score >= target {
            return encode_palette(&palette, &indexed, width, height);
        }
        if better {
            best = Some((palette, indexed, score));
        }
    }

    match best {
        Some((palette, indexed, score)) if acceptable_score(score, quality) => {
            encode_palette(&palette, &indexed, width, height)
        }
        _ => None,
    }
}

fn acceptable_score(score: f32, quality: Quality) -> bool {
    score >= quality.png_ssim_floor()
}

/// Mean SSIM of brightness over non-overlapping 8x8 windows, matching the
/// image comparison metric: composite over neutral grey, convert to brightness
/// with BT.601 rounding, then average the window SSIM scores.
fn mean_ssim(rgba: &image::RgbaImage, palette: &[imagequant::RGBA], indexed: &[u8]) -> f32 {
    let mut palette_luma = [0f64; 256];
    for (slot, color) in palette_luma.iter_mut().zip(palette) {
        let rgb = composite_pixel([
            i32::from(color.r),
            i32::from(color.g),
            i32::from(color.b),
            i32::from(color.a),
        ]);
        *slot = luma(rgb);
    }

    let width = rgba.width() as usize;
    let height = rgba.height() as usize;
    let usable_width = width / 8 * 8;
    let usable_height = height / 8 * 8;
    if usable_width == 0 || usable_height == 0 {
        return 1.0;
    }
    let raw = rgba.as_raw();
    let mut total = 0f64;
    let mut blocks = 0u64;

    for by in (0..usable_height).step_by(8) {
        for bx in (0..usable_width).step_by(8) {
            let mut xs = [0f64; 64];
            let mut ys = [0f64; 64];
            let mut sum_x = 0f64;
            let mut sum_y = 0f64;
            for j in 0..8 {
                let row = by + j;
                for i in 0..8 {
                    let index = row * width + bx + i;
                    let p = index * 4;
                    let rgb = composite_pixel([
                        i32::from(raw[p]),
                        i32::from(raw[p + 1]),
                        i32::from(raw[p + 2]),
                        i32::from(raw[p + 3]),
                    ]);
                    let x = luma(rgb);
                    let y = palette_luma[usize::from(indexed[index])];
                    let slot = j * 8 + i;
                    xs[slot] = x;
                    ys[slot] = y;
                    sum_x += x;
                    sum_y += y;
                }
            }
            let mean_x = sum_x / 64.0;
            let mean_y = sum_y / 64.0;
            let mut var_x = 0f64;
            let mut var_y = 0f64;
            let mut covariance = 0f64;
            for slot in 0..64 {
                let dx = xs[slot] - mean_x;
                let dy = ys[slot] - mean_y;
                var_x += dx * dx;
                var_y += dy * dy;
                covariance += dx * dy;
            }
            var_x /= 64.0;
            var_y /= 64.0;
            covariance /= 64.0;
            const C1: f64 = 6.5025;
            const C2: f64 = 58.5225;
            let score = ((2.0 * mean_x * mean_y + C1) * (2.0 * covariance + C2))
                / ((mean_x * mean_x + mean_y * mean_y + C1) * (var_x + var_y + C2));
            total += score;
            blocks += 1;
        }
    }
    (total / blocks as f64) as f32
}

fn composite_pixel([r, g, b, a]: [i32; 4]) -> [i32; 3] {
    let over_grey = |channel: i32| (channel * a + 128 * (255 - a) + 127) / 255;
    [over_grey(r), over_grey(g), over_grey(b)]
}

fn luma([r, g, b]: [i32; 3]) -> f64 {
    f64::from((299 * r + 587 * g + 114 * b + 500) / 1000)
}

fn encode_palette(
    palette: &[imagequant::RGBA],
    indexed: &[u8],
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let mut encoder = lodepng::Encoder::new();
    encoder.set_palette(palette).ok()?;
    encoder.encode(indexed, width, height).ok()
}

type Quantized = (Vec<imagequant::RGBA>, Vec<u8>);

fn quantize(
    pixels: &[imagequant::RGBA],
    width: usize,
    height: usize,
    q_min: u8,
    q_max: u8,
    dither: f32,
    max_colors: u32,
) -> Option<Quantized> {
    let mut attr = imagequant::new();
    attr.set_quality(q_min, q_max).ok()?;
    attr.set_max_colors(max_colors).ok()?;
    let mut liq_img = attr.new_image_borrowed(pixels, width, height, 0.0).ok()?;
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

    fn mean_ssim_images(a: &image::RgbaImage, b: &image::RgbaImage) -> f32 {
        let width = a.width() as usize;
        let height = a.height() as usize;
        let usable_width = width / 8 * 8;
        let usable_height = height / 8 * 8;
        let mut total = 0f64;
        let mut blocks = 0u64;
        for by in (0..usable_height).step_by(8) {
            for bx in (0..usable_width).step_by(8) {
                let mut xs = [0f64; 64];
                let mut ys = [0f64; 64];
                let mut sx = 0f64;
                let mut sy = 0f64;
                for j in 0..8 {
                    for i in 0..8 {
                        let pa = a.get_pixel((bx + i) as u32, (by + j) as u32);
                        let pb = b.get_pixel((bx + i) as u32, (by + j) as u32);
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
                        let slot = j * 8 + i;
                        xs[slot] = luma(ca);
                        ys[slot] = luma(cb);
                        sx += xs[slot];
                        sy += ys[slot];
                    }
                }
                let mx = sx / 64.0;
                let my = sy / 64.0;
                let (mut vx, mut vy, mut cov) = (0f64, 0f64, 0f64);
                for slot in 0..64 {
                    let dx = xs[slot] - mx;
                    let dy = ys[slot] - my;
                    vx += dx * dx;
                    vy += dy * dy;
                    cov += dx * dy;
                }
                vx /= 64.0;
                vy /= 64.0;
                cov /= 64.0;
                total += ((2.0 * mx * my + 6.5025) * (2.0 * cov + 58.5225))
                    / ((mx * mx + my * my + 6.5025) * (vx + vy + 58.5225));
                blocks += 1;
            }
        }
        (total / blocks as f64) as f32
    }

    fn png_bytes(img: &DynamicImage) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn photographic_png_reaches_the_ssim_target_with_more_colours() {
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
        let pixels: Vec<imagequant::RGBA> = before
            .pixels()
            .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3]))
            .collect();
        let (base_palette, base_indexed) = quantize(
            &pixels,
            before.width() as usize,
            before.height() as usize,
            30,
            70,
            0.25,
            256,
        )
        .or_else(|| {
            quantize(
                &pixels,
                before.width() as usize,
                before.height() as usize,
                30,
                100,
                0.25,
                256,
            )
        })
        .unwrap();
        let base_ssim = mean_ssim(&before, &base_palette, &base_indexed);
        assert!(
            base_ssim < Quality::Medium.png_ssim_target(),
            "base ssim {base_ssim} should be below target so retry is exercised"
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
        let score = mean_ssim_images(&before, &after);
        assert!(
            score >= Quality::Medium.png_ssim_target() - 0.002,
            "ssim {score} below target"
        );
        assert!(out.len() < input.len());
    }

    #[test]
    fn low_ssim_is_rejected() {
        let img = image::RgbaImage::from_fn(32, 32, |x, y| {
            if (x + y) % 2 == 0 {
                image::Rgba([255, 255, 255, 255])
            } else {
                image::Rgba([0, 0, 0, 255])
            }
        });
        let palette = [imagequant::RGBA::new(128, 128, 128, 255)];
        let indexed = vec![0u8; 32 * 32];
        let score = mean_ssim(&img, &palette, &indexed);
        assert!(score < Quality::Medium.png_ssim_floor(), "score {score}");
        assert!(!acceptable_score(score, Quality::Medium));
        assert!(acceptable_score(score + 1.0, Quality::Medium));
    }

    #[test]
    fn picture_between_tier_floors_is_kept_at_very_high_and_replaced_at_medium() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(256, 256, |x, y| {
            let x = f64::from(x);
            let y = f64::from(y);
            image::Rgb([
                ((x * 0.13).sin() * 127.0 + 128.0) as u8,
                ((y * 0.17).cos() * 127.0 + 128.0) as u8,
                (((x + y) * 0.11).sin() * 127.0 + 128.0) as u8,
            ])
        }));
        let input = png_bytes(&img);
        let before = img.to_rgba8();
        let pixels: Vec<imagequant::RGBA> = before
            .pixels()
            .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3]))
            .collect();
        let (palette, indexed) = quantize(&pixels, 256, 256, 0, 100, 0.25, 256).unwrap();
        let score = mean_ssim(&before, &palette, &indexed);
        assert!(
            score >= Quality::High.png_ssim_floor() && score < Quality::VeryHigh.png_ssim_floor(),
            "score {score} should sit between the High and Very High floors"
        );
        assert!(
            recompress(ImageKind::Png, &input, Quality::VeryHigh).is_none(),
            "Very High should keep the original below its floor"
        );
        assert!(
            recompress(ImageKind::Png, &input, Quality::Medium).is_some(),
            "Medium should replace it above its floor"
        );
    }

    #[test]
    fn garbage_is_left_alone() {
        assert!(recompress(ImageKind::Jpeg, b"not an image", Quality::Medium).is_none());
        assert!(recompress(ImageKind::Png, &[], Quality::Medium).is_none());
    }
}
