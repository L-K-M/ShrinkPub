//! Re-encoding of the image payloads found inside an EPUB.
//!
//! Everything here is fallible-by-design: any image that cannot be decoded,
//! quantized, or re-encoded is simply kept as-is by the caller. A broken
//! image must never abort the shrink of a whole book.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits};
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
    reader.limits(limits.clone());

    let mut decoder = reader.into_decoder().ok()?;
    limits.reserve(decoder.total_bytes()).ok()?;
    decoder.set_limits(limits).ok()?;
    // Keep the colour profile so colour-managed readers show the same colours
    // after re-encoding; the profile is metadata, not pixels.
    let icc_profile = decoder.icc_profile().ok().flatten();
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(max_width) = quality.max_width() {
        if img.width() > max_width {
            img = img.resize(max_width, u32::MAX, FilterType::Lanczos3);
        }
    }

    match kind {
        ImageKind::Jpeg => encode_jpeg(&img, quality.jpeg_quality(), icc_profile.as_deref()),
        ImageKind::Png => encode_quantized_png(&img, quality.png_quality(), icc_profile.as_deref()),
    }
}

fn encode_jpeg(
    img: &DynamicImage,
    jpeg_quality: u8,
    icc_profile: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, jpeg_quality);
    if let Some(profile) = icc_profile {
        encoder.set_icc_profile(profile.to_vec()).ok()?;
    }
    // JPEG has no alpha. Keep one-channel greyscale images one channel instead
    // of expanding them to RGB; to_rgb8 drops alpha for the rest (EPUB JPEGs
    // never carry meaningful alpha anyway). Re-encoding also strips metadata,
    // which is intended.
    match img {
        DynamicImage::ImageLuma8(luma) => encoder.encode_image(luma).ok()?,
        _ => {
            let rgb = img.to_rgb8();
            encoder.encode_image(&rgb).ok()?;
        }
    }
    Some(out)
}

fn encode_quantized_png(
    img: &DynamicImage,
    (q_min, q_max): (u8, u8),
    icc_profile: Option<&[u8]>,
) -> Option<Vec<u8>> {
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
    if let Some(profile) = icc_profile {
        encoder
            .info_png_mut()
            .create_chunk(
                lodepng::ChunkPosition::IHDR,
                b"iCCP",
                &icc_png_payload(profile),
            )
            .ok()?;
    }
    encoder.encode(&indexed, width, height).ok()
}

/// Build the payload of a PNG `iCCP` chunk: profile name, NUL, compression
/// method 0, then the profile as a zlib stream. The zlib stream uses stored
/// blocks: profiles are a few hundred bytes, and this avoids pulling in a
/// compressor for one metadata chunk while staying fully valid zlib.
fn icc_png_payload(profile: &[u8]) -> Vec<u8> {
    let chunks = profile.len().div_ceil(u16::MAX as usize).max(1);
    let mut out = Vec::with_capacity(profile.len() + chunks * 5 + 16);
    out.extend_from_slice(b"ICC\0\0");
    // zlib header: deflate, 32K window, fastest level, check bits valid.
    out.extend_from_slice(&[0x78, 0x01]);
    if profile.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    } else {
        for (index, chunk) in profile.chunks(u16::MAX as usize).enumerate() {
            let final_block = (index + 1) * (u16::MAX as usize) >= profile.len();
            out.push(u8::from(final_block));
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&adler32(profile).to_be_bytes());
    out
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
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

    fn sample_icc_profile() -> Vec<u8> {
        let mut profile = vec![0u8; 132];
        profile[0..4].copy_from_slice(&(132u32).to_be_bytes());
        profile[36..40].copy_from_slice(b"acsp");
        profile[128..132].copy_from_slice(b"test");
        profile
    }

    #[test]
    fn grey_jpeg_stays_one_channel() {
        let luma =
            image::GrayImage::from_fn(64, 64, |x, y| image::Luma([((x * 3 + y * 5) % 256) as u8]));
        let mut input = Vec::new();
        JpegEncoder::new_with_quality(&mut input, 95)
            .encode_image(&luma)
            .unwrap();

        let out = recompress(ImageKind::Jpeg, &input, Quality::Medium).unwrap();
        let reader = ImageReader::new(Cursor::new(&out))
            .with_guessed_format()
            .unwrap();
        assert_eq!(
            reader.into_decoder().unwrap().color_type(),
            image::ColorType::L8
        );
    }

    #[test]
    fn jpeg_keeps_its_icc_profile() {
        let profile = sample_icc_profile();
        let rgb = image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8])
        });
        let mut input = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut input, 95);
        encoder.set_icc_profile(profile.clone()).unwrap();
        encoder.encode_image(&rgb).unwrap();

        let out = recompress(ImageKind::Jpeg, &input, Quality::Medium).unwrap();
        let reader = ImageReader::new(Cursor::new(&out))
            .with_guessed_format()
            .unwrap();
        let mut decoder = reader.into_decoder().unwrap();
        assert_eq!(decoder.icc_profile().unwrap(), Some(profile));
    }

    #[test]
    fn png_keeps_its_icc_profile() {
        let profile = sample_icc_profile();
        let image = DynamicImage::new_rgb8(64, 64);
        let mut input = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut input);
        encoder.set_icc_profile(profile.clone()).unwrap();
        encoder
            .write_image(image.as_bytes(), 64, 64, image::ExtendedColorType::Rgb8)
            .unwrap();

        let out = recompress(ImageKind::Png, &input, Quality::Medium).unwrap();
        let mut decoder = lodepng::Decoder::new();
        decoder.remember_unknown_chunks(true);
        decoder.decode(&out).unwrap();
        assert_eq!(decoder.get_icc().unwrap(), profile);
    }
}
