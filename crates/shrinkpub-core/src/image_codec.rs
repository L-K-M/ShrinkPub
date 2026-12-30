//! Re-encoding of the image payloads found inside an EPUB.
//!
//! Everything here is fallible-by-design: any image that cannot be decoded,
//! quantized, or re-encoded is simply kept as-is by the caller. A broken
//! image must never abort the shrink of a whole book.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::collections::HashMap;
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
    let (q_min, q_max) = quality.png_quality();

    // Screenshots, diagrams and line art usually fit a 256-color palette
    // exactly. Build that palette without touching the lossy quantizer: pixels
    // stay identical, no dithering noise is added, and large flat images skip
    // imagequant's much heavier allocations. Below Medium the lossy palette is
    // much smaller, so keep the exact one only when it is not noticeably
    // larger than the lossy result.
    let eight_bit = matches!(
        img,
        DynamicImage::ImageLuma8(_)
            | DynamicImage::ImageLumaA8(_)
            | DynamicImage::ImageRgb8(_)
            | DynamicImage::ImageRgba8(_)
    );
    let exact = if eight_bit {
        exact_palette(&rgba)
            .and_then(|(palette, indexed)| encode_palette(&palette, &indexed, width, height))
    } else {
        None
    };

    if matches!(quality, Quality::VeryHigh | Quality::High | Quality::Medium) {
        if exact.is_some() {
            return exact;
        }
    } else if let Some(exact) = exact {
        if let Some(lossy) = encode_lossy_png(&rgba, width, height, q_min, q_max) {
            if exact.len() * 100 > lossy.len() * 105 {
                return Some(lossy);
            }
        }
        return Some(exact);
    }

    encode_lossy_png(&rgba, width, height, q_min, q_max)
}

fn encode_lossy_png(
    rgba: &image::RgbaImage,
    width: usize,
    height: usize,
    q_min: u8,
    q_max: u8,
) -> Option<Vec<u8>> {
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
    encode_palette(&palette, &indexed, width, height)
}

fn encode_palette(
    palette: &[imagequant::RGBA],
    indexed: &[u8],
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let encode_one = |filtered: bool| -> Option<Vec<u8>> {
        let mut encoder = lodepng::Encoder::new();
        encoder.set_palette(palette).ok()?;
        if filtered {
            // The library's default skips PNG row filters for every palette
            // image. An 8-bit index row can still compress better with filters
            // on large flat artwork, though some screenshots prefer no filter.
            encoder.set_filter_strategy(lodepng::FilterStrategy::MINSUM, false);
        }
        encoder.encode(indexed, width, height).ok()
    };

    let plain = encode_one(false)?;
    // Only 8-bit palettes (more than 16 colors) have byte-aligned indices where
    // row filters can win, and only large images repay the second encode; small
    // screenshots and low-bitdepth indices stay on the default zero filter.
    if palette.len() > 16 && width * height >= 1_000_000 {
        if let Some(filtered) = encode_one(true) {
            if filtered.len() < plain.len() {
                return Some(filtered);
            }
        }
    }
    Some(plain)
}

/// Index an RGBA image into its exact palette when it has at most 256 distinct
/// colors. Returns `None` as soon as a 257th color appears so photographic
/// images fall through to the quantizer.
fn exact_palette(rgba: &image::RgbaImage) -> Option<Quantized> {
    let mut lookup: HashMap<[u8; 4], u8> = HashMap::with_capacity(256);
    let mut palette: Vec<imagequant::RGBA> = Vec::with_capacity(256);
    let mut indexed = Vec::with_capacity(rgba.as_raw().len() / 4);
    let mut last_key = [0u8; 4];
    let mut last_index = 0u8;
    let mut have_last = false;

    for pixel in rgba.as_raw().as_chunks::<4>().0 {
        let key = *pixel;
        // Flat artwork has long runs of the same colour; skip the hash lookup
        // for repeats of the previous pixel.
        if have_last && key == last_key {
            indexed.push(last_index);
            continue;
        }
        let index = match lookup.get(&key) {
            Some(&index) => index,
            None => {
                if palette.len() == 256 {
                    return None;
                }
                let index = palette.len() as u8;
                lookup.insert(key, index);
                palette.push(imagequant::RGBA::new(key[0], key[1], key[2], key[3]));
                index
            }
        };
        last_key = key;
        last_index = index;
        have_last = true;
        indexed.push(index);
    }

    Some((palette, indexed))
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
    fn exact_palette_is_used_above_medium_and_checked_below() {
        let img = image::RgbImage::from_fn(128, 128, |x, y| {
            let cell = ((x / 8) + (y / 8) * 16) as u8;
            image::Rgb([100 + cell / 16, 100 + (cell % 16), 200])
        });
        let mut input = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut input), ImageFormat::Png)
            .unwrap();
        let before = lodepng::decode32(&input).unwrap();

        let high = recompress(ImageKind::Png, &input, Quality::High).unwrap();
        let after_high = lodepng::decode32(&high).unwrap();
        assert!(after_high.buffer == before.buffer, "High must stay exact");

        let low = recompress(ImageKind::Png, &input, Quality::Low).unwrap();
        let after_low = lodepng::decode32(&low).unwrap();
        assert!(
            after_low.buffer != before.buffer,
            "Low chose exact: low {} high {} input {}",
            low.len(),
            high.len(),
            input.len()
        );
        assert!(
            low.len() * 100 <= high.len() * 105,
            "low {} vs exact {}",
            low.len(),
            high.len()
        );
    }

    #[test]
    fn garbage_is_left_alone() {
        assert!(recompress(ImageKind::Jpeg, b"not an image", Quality::Medium).is_none());
        assert!(recompress(ImageKind::Png, &[], Quality::Medium).is_none());
    }

    #[test]
    fn flat_screenshots_stay_pixel_exact() {
        let img = image::RgbImage::from_fn(250, 100, |x, y| {
            let cell = (x / 10) + (y / 10) * 25;
            image::Rgb([cell as u8, (255 - cell) as u8, ((cell * 37) % 256) as u8])
        });
        let mut input = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut input), ImageFormat::Png)
            .unwrap();

        let out = recompress(ImageKind::Png, &input, Quality::Medium).unwrap();
        let before = lodepng::decode32(&input).unwrap();
        let after = lodepng::decode32(&out).unwrap();
        assert_eq!(after.width, before.width);
        assert_eq!(after.height, before.height);
        if after.buffer != before.buffer {
            let at = after
                .buffer
                .iter()
                .zip(&before.buffer)
                .position(|(a, b)| a != b)
                .unwrap();
            panic!(
                "pixel byte {at} changed: {} -> {}",
                before.buffer[at], after.buffer[at]
            );
        }
    }
}
