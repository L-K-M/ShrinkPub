//! Re-encoding of the image payloads found inside an EPUB.
//!
//! Everything here is fallible-by-design: any image that cannot be decoded,
//! quantized, or re-encoded is simply kept as-is by the caller. A broken
//! image must never abort the shrink of a whole book.

use flate2::write::ZlibEncoder;
use flate2::Compression;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits};
use std::io::{Cursor, Write};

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
        ImageKind::Jpeg => {
            let luma = matches!(img, DynamicImage::ImageLuma8(_));
            let space = if luma { b"GRAY" } else { b"RGB " };
            let profile = profile_for_output(icc_profile.as_deref(), space)?;
            encode_jpeg(&img, quality.jpeg_quality(), profile)
        }
        ImageKind::Png => {
            let profile = profile_for_output(icc_profile.as_deref(), b"RGB ")?;
            encode_quantized_png(&img, quality.png_quality(), profile)
        }
    }
}

/// Pick the profile to write for an output in `output_space`. `None` means
/// the picture should be kept as it was: carrying a profile with another
/// colour space over decoded pixels would make the whole-file colours wrong.
/// `Some(None)` means the profile is the standard sRGB one readers assume, so
/// it is left out instead of adding kilobytes.
fn profile_for_output<'a>(
    profile: Option<&'a [u8]>,
    output_space: &[u8; 4],
) -> Option<Option<&'a [u8]>> {
    let Some(profile) = profile else {
        return Some(None);
    };
    if icc_color_space(profile).as_ref() != Some(output_space) {
        return None;
    }
    if is_standard_srgb(profile) {
        return Some(None);
    }
    Some(Some(profile))
}

fn icc_color_space(profile: &[u8]) -> Option<[u8; 4]> {
    profile.get(16..20)?.try_into().ok()
}

/// True only for a display profile whose primaries, white point and transfer
/// curve match plain sRGB, regardless of its name or description. Profiles
/// with other primaries (Adobe RGB), other curves (gamma 2.2) or missing tags
/// are kept.
fn is_standard_srgb(profile: &[u8]) -> bool {
    if profile.len() < 132
        || &profile[12..16] != b"mntr"
        || &profile[16..20] != b"RGB "
        || &profile[20..24] != b"XYZ "
    {
        return false;
    }

    let Some(wtpt) = icc_xyz(profile, b"wtpt") else {
        return false;
    };
    let d65 = [0.95045, 1.0, 1.08905];
    let d50 = [0.9642, 1.0, 0.8249];
    if !xyz_near(wtpt, d65, 0.01) && !xyz_near(wtpt, d50, 0.01) {
        return false;
    }

    let primaries: [(&[u8; 4], [f64; 3]); 3] = [
        (b"rXYZ", [0.43607, 0.22249, 0.01392]),
        (b"gXYZ", [0.38515, 0.71687, 0.09708]),
        (b"bXYZ", [0.14307, 0.06061, 0.71410]),
    ];
    for (signature, expected) in primaries {
        let Some(xyz) = icc_xyz(profile, signature) else {
            return false;
        };
        if !xyz_near(xyz, expected, 0.01) {
            return false;
        }
    }

    trc_is_srgb(profile, b"rTRC") && trc_is_srgb(profile, b"gTRC") && trc_is_srgb(profile, b"bTRC")
}

fn xyz_near(actual: [f64; 3], expected: [f64; 3], tolerance: f64) -> bool {
    actual
        .iter()
        .zip(expected)
        .all(|(a, b)| (a - b).abs() <= tolerance)
}

fn icc_tag<'a>(profile: &'a [u8], signature: &[u8; 4]) -> Option<&'a [u8]> {
    if profile.len() < 132 {
        return None;
    }
    let count = u32::from_be_bytes(profile[128..132].try_into().ok()?) as usize;
    if count > 512 {
        return None;
    }
    for index in 0..count {
        let entry = profile.get(132 + index * 12..144 + index * 12)?;
        if &entry[0..4] != signature {
            continue;
        }
        let offset = u32::from_be_bytes(entry[4..8].try_into().ok()?) as usize;
        let size = u32::from_be_bytes(entry[8..12].try_into().ok()?) as usize;
        if size < 8 {
            return None;
        }
        let end = offset.checked_add(size)?;
        return profile.get(offset..end);
    }
    None
}

fn icc_xyz(profile: &[u8], signature: &[u8; 4]) -> Option<[f64; 3]> {
    let data = icc_tag(profile, signature)?;
    if data.len() < 20 || &data[0..4] != b"XYZ " {
        return None;
    }
    let mut xyz = [0.0; 3];
    for (index, value) in xyz.iter_mut().enumerate() {
        let start = 8 + index * 4;
        let raw = i32::from_be_bytes(data[start..start + 4].try_into().ok()?);
        *value = f64::from(raw) / 65_536.0;
    }
    Some(xyz)
}

fn trc_is_srgb(profile: &[u8], signature: &[u8; 4]) -> bool {
    let Some(data) = icc_tag(profile, signature) else {
        return false;
    };
    if data.len() < 12 {
        return false;
    }

    match &data[0..4] {
        b"curv" => {
            let count = u32::from_be_bytes(data[8..12].try_into().unwrap()) as usize;
            if !(2..=4096).contains(&count) || data.len() < 12 + count * 2 {
                return false;
            }
            for step in 0..=64usize {
                let index = step * (count - 1) / 64;
                let x = index as f64 / (count - 1) as f64;
                let start = 12 + index * 2;
                let raw = u16::from_be_bytes(data[start..start + 2].try_into().unwrap());
                let y = f64::from(raw) / 65_535.0;
                if (y - srgb_decode(x)).abs() > 0.005 {
                    return false;
                }
            }
            true
        }
        b"para" => {
            let function = u16::from_be_bytes(data[8..10].try_into().unwrap());
            if function != 3 || data.len() < 32 {
                return false;
            }
            let mut params = [0.0f64; 5];
            for (index, value) in params.iter_mut().enumerate() {
                let start = 12 + index * 4;
                let raw = i32::from_be_bytes(data[start..start + 4].try_into().unwrap());
                *value = f64::from(raw) / 65_536.0;
            }
            let [g, a, b, c, d] = params;
            (g - 2.4).abs() < 0.02
                && (a - 0.947867).abs() < 0.002
                && (b - 0.052133).abs() < 0.002
                && (c - 0.077399).abs() < 0.002
                && (d - 0.04045).abs() < 0.002
        }
        _ => false,
    }
}

fn srgb_decode(x: f64) -> f64 {
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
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
        // With a profile attached the file must stay in RGB space; lodepng
        // would otherwise turn an all-grey palette into a GRAY PNG, which
        // does not match an RGB profile.
        encoder.set_auto_convert(false);
        encoder
            .info_png_mut()
            .create_chunk(
                lodepng::ChunkPosition::IHDR,
                b"iCCP",
                &icc_png_payload(profile)?,
            )
            .ok()?;
    }
    encoder.encode(&indexed, width, height).ok()
}

/// Build the payload of a PNG `iCCP` chunk: profile name, NUL, compression
/// method 0, then the zlib-compressed profile.
fn icc_png_payload(profile: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(b"ICC\0\0");
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(profile).ok()?;
    out.extend_from_slice(&encoder.finish().ok()?);
    Some(out)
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

    fn profile_in_space(space: &[u8; 4]) -> Vec<u8> {
        let mut profile = vec![0u8; 132];
        profile[0..4].copy_from_slice(&(132u32).to_be_bytes());
        profile[12..16].copy_from_slice(b"mntr");
        profile[16..20].copy_from_slice(space);
        profile[20..24].copy_from_slice(b"XYZ ");
        profile[36..40].copy_from_slice(b"acsp");
        profile
    }

    fn xyz_tag(values: [f64; 3]) -> Vec<u8> {
        let mut tag = vec![0u8; 20];
        tag[0..4].copy_from_slice(b"XYZ ");
        for (index, value) in values.into_iter().enumerate() {
            let raw = (value * 65_536.0).round() as i32;
            let start = 8 + index * 4;
            tag[start..start + 4].copy_from_slice(&raw.to_be_bytes());
        }
        tag
    }

    fn para_trc() -> Vec<u8> {
        let mut tag = vec![0u8; 32];
        tag[0..4].copy_from_slice(b"para");
        tag[8..10].copy_from_slice(&3u16.to_be_bytes());
        let params: [f64; 5] = [2.4, 0.947867, 0.052133, 0.077399, 0.04045];
        for (index, value) in params.iter().enumerate() {
            let raw = (value * 65_536.0_f64).round() as i32;
            let start = 12 + index * 4;
            tag[start..start + 4].copy_from_slice(&raw.to_be_bytes());
        }
        tag
    }

    fn curv_trc() -> Vec<u8> {
        let count = 1024usize;
        let mut tag = vec![0u8; 12 + count * 2];
        tag[0..4].copy_from_slice(b"curv");
        tag[8..12].copy_from_slice(&(count as u32).to_be_bytes());
        for index in 0..count {
            let x = index as f64 / (count - 1) as f64;
            let value = (srgb_decode(x) * 65_535.0).round() as u16;
            let start = 12 + index * 2;
            tag[start..start + 2].copy_from_slice(&value.to_be_bytes());
        }
        tag
    }

    fn build_srgb_profile(trc: Vec<u8>) -> Vec<u8> {
        let tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"wtpt", xyz_tag([0.95045, 1.0, 1.08905])),
            (b"rXYZ", xyz_tag([0.43607, 0.22249, 0.01392])),
            (b"gXYZ", xyz_tag([0.38515, 0.71687, 0.09708])),
            (b"bXYZ", xyz_tag([0.14307, 0.06061, 0.71410])),
            (b"rTRC", trc.clone()),
            (b"gTRC", trc.clone()),
            (b"bTRC", trc),
        ];
        let data_start = 132 + tags.len() * 12;
        let mut data = Vec::new();
        let mut table = Vec::new();
        for (signature, bytes) in &tags {
            table.extend_from_slice(*signature);
            let offset = (data_start + data.len()) as u32;
            table.extend_from_slice(&offset.to_be_bytes());
            table.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            data.extend_from_slice(bytes);
        }
        let mut profile = vec![0u8; 128];
        profile[0..4].copy_from_slice(&((data_start + data.len()) as u32).to_be_bytes());
        profile[12..16].copy_from_slice(b"mntr");
        profile[16..20].copy_from_slice(b"RGB ");
        profile[20..24].copy_from_slice(b"XYZ ");
        profile[36..40].copy_from_slice(b"acsp");
        profile.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        profile.extend_from_slice(&table);
        profile.extend_from_slice(&data);
        profile
    }

    #[test]
    fn standard_srgb_profiles_are_recognised() {
        assert!(is_standard_srgb(&build_srgb_profile(para_trc())));
        assert!(is_standard_srgb(&build_srgb_profile(curv_trc())));
        let mut other = build_srgb_profile(curv_trc());
        // Change red primary: no longer sRGB.
        other[200..204].copy_from_slice(&0x41c8_0000i32.to_be_bytes());
        assert!(!is_standard_srgb(&other));
        assert!(!is_standard_srgb(&profile_in_space(b"RGB ")));
    }

    fn jpeg_with_profile(image: &image::RgbImage, profile: &[u8]) -> Vec<u8> {
        let mut input = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut input, 95);
        encoder.set_icc_profile(profile.to_vec()).unwrap();
        encoder.encode_image(image).unwrap();
        input
    }

    fn png_with_profile(
        input: &[u8],
        profile: &[u8],
        width: u32,
        height: u32,
        color: image::ExtendedColorType,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut out);
        encoder.set_icc_profile(profile.to_vec()).unwrap();
        encoder.write_image(input, width, height, color).unwrap();
        out
    }

    fn jpeg_icc_profile(data: &[u8]) -> Option<Vec<u8>> {
        let reader = ImageReader::new(Cursor::new(data))
            .with_guessed_format()
            .unwrap();
        reader.into_decoder().unwrap().icc_profile().unwrap()
    }

    #[test]
    fn grey_jpeg_stays_one_channel_and_keeps_grey_profile() {
        let profile = profile_in_space(b"GRAY");
        let luma =
            image::GrayImage::from_fn(64, 64, |x, y| image::Luma([((x * 3 + y * 5) % 256) as u8]));
        let mut input = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut input, 95);
        encoder.set_icc_profile(profile.clone()).unwrap();
        encoder.encode_image(&luma).unwrap();

        let out = recompress(ImageKind::Jpeg, &input, Quality::Medium).unwrap();
        let reader = ImageReader::new(Cursor::new(&out))
            .with_guessed_format()
            .unwrap();
        let mut decoder = reader.into_decoder().unwrap();
        assert_eq!(decoder.color_type(), image::ColorType::L8);
        assert_eq!(decoder.icc_profile().unwrap(), Some(profile));
    }

    #[test]
    fn jpeg_keeps_a_matching_non_srgb_profile() {
        let profile = profile_in_space(b"RGB ");
        let rgb = image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8])
        });
        let input = jpeg_with_profile(&rgb, &profile);

        let out = recompress(ImageKind::Jpeg, &input, Quality::Medium).unwrap();
        assert_eq!(jpeg_icc_profile(&out), Some(profile));
    }

    #[test]
    fn standard_srgb_is_dropped_from_jpeg_and_png() {
        let profile = build_srgb_profile(para_trc());
        let rgb = image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8])
        });
        let jpeg = jpeg_with_profile(&rgb, &profile);
        let out = recompress(ImageKind::Jpeg, &jpeg, Quality::Medium).unwrap();
        assert_eq!(jpeg_icc_profile(&out), None);

        let png = png_with_profile(
            rgb.as_raw(),
            &profile,
            64,
            64,
            image::ExtendedColorType::Rgb8,
        );
        let out = recompress(ImageKind::Png, &png, Quality::Medium).unwrap();
        let mut decoder = lodepng::Decoder::new();
        decoder.remember_unknown_chunks(true);
        decoder.decode(&out).unwrap();
        assert!(decoder.get_icc().is_err(), "sRGB profile should be dropped");
    }

    #[test]
    fn png_keeps_a_matching_non_srgb_profile() {
        let mut profile = b"Adobe RGB (1998) profile test padding ".repeat(50);
        for (index, byte) in profile.iter_mut().enumerate() {
            *byte ^= (index % 7) as u8;
        }
        let profile_len = profile.len() as u32;
        profile[0..4].copy_from_slice(&profile_len.to_be_bytes());
        profile[12..16].copy_from_slice(b"mntr");
        profile[16..20].copy_from_slice(b"RGB ");
        profile[20..24].copy_from_slice(b"XYZ ");
        profile[36..40].copy_from_slice(b"acsp");
        profile[128..132].copy_from_slice(&0u32.to_be_bytes());
        let image = image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8])
        });
        let input = png_with_profile(
            image.as_raw(),
            &profile,
            64,
            64,
            image::ExtendedColorType::Rgb8,
        );

        let out = recompress(ImageKind::Png, &input, Quality::Medium).unwrap();
        let mut decoder = lodepng::Decoder::new();
        decoder.remember_unknown_chunks(true);
        decoder.decode(&out).unwrap();
        assert_eq!(decoder.get_icc().unwrap(), profile);
        let payload = icc_png_payload(&profile).unwrap();
        assert!(
            payload.len() < profile.len(),
            "profile should be compressed"
        );
    }

    #[test]
    fn grey_png_with_grey_profile_is_kept_unchanged() {
        let profile = profile_in_space(b"GRAY");
        let luma =
            image::GrayImage::from_fn(64, 64, |x, y| image::Luma([((x * 3 + y * 5) % 256) as u8]));
        let input = png_with_profile(
            luma.as_raw(),
            &profile,
            64,
            64,
            image::ExtendedColorType::L8,
        );
        assert!(recompress(ImageKind::Png, &input, Quality::Medium).is_none());
    }

    const CMYK_JPEG: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xEE, 0x00, 0x0E, 0x41, 0x64, 0x6F, 0x62, 0x65, 0x00, 0x64, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x14, 0x08, 0x00, 0x08, 0x00, 0x08, 0x04, 0x01, 0x11,
        0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0x04, 0x11, 0x01, 0xFF, 0xC4, 0x00, 0x1F, 0x00,
        0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0xFF, 0xC4,
        0x00, 0xB5, 0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04,
        0x00, 0x00, 0x01, 0x7D, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41,
        0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42,
        0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17,
        0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
        0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58,
        0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77,
        0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95,
        0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2,
        0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8,
        0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2, 0xE3, 0xE4,
        0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9,
        0xFA, 0xFF, 0xC4, 0x00, 0x1F, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
        0x08, 0x09, 0x0A, 0x0B, 0xFF, 0xC4, 0x00, 0xB5, 0x11, 0x00, 0x02, 0x01, 0x02, 0x04, 0x04,
        0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77, 0x00, 0x01, 0x02, 0x03, 0x11,
        0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81,
        0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0, 0x15, 0x62, 0x72,
        0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26, 0x27, 0x28,
        0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
        0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
        0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86,
        0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3,
        0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9,
        0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6,
        0xD7, 0xD8, 0xD9, 0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3,
        0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x1C, 0x1C, 0x1C,
        0x1C, 0x1C, 0x1C, 0x30, 0x1C, 0x1C, 0x30, 0x44, 0x30, 0x30, 0x30, 0x44, 0x5C, 0x44, 0x44,
        0x44, 0x44, 0x5C, 0x74, 0x5C, 0x5C, 0x5C, 0x5C, 0x5C, 0x74, 0x8C, 0x74, 0x74, 0x74, 0x74,
        0x74, 0x74, 0x8C, 0x8C, 0x8C, 0x8C, 0x8C, 0x8C, 0x8C, 0x8C, 0xA8, 0xA8, 0xA8, 0xA8, 0xA8,
        0xA8, 0xC4, 0xC4, 0xC4, 0xC4, 0xC4, 0xDC, 0xDC, 0xDC, 0xDC, 0xDC, 0xDC, 0xDC, 0xDC, 0xDC,
        0xDC, 0xFF, 0xDB, 0x00, 0x43, 0x01, 0x22, 0x24, 0x24, 0x38, 0x34, 0x38, 0x60, 0x34, 0x34,
        0x60, 0xE6, 0x9C, 0x80, 0x9C, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6,
        0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6,
        0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6,
        0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xE6, 0xFF, 0xDD, 0x00, 0x04, 0x00,
        0x01, 0xFF, 0xDA, 0x00, 0x0E, 0x04, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x04, 0x11, 0x00,
        0x3F, 0x00, 0xCE, 0xBB, 0xBC, 0xFB, 0x5C, 0x6B, 0x91, 0x82, 0xBD, 0x7D, 0xEB, 0xCE, 0xC4,
        0x62, 0x3D, 0xAA, 0x57, 0x5A, 0xA3, 0xCF, 0xC4, 0x62, 0x3D, 0xAA, 0x57, 0x5A, 0xA3, 0xDE,
        0x3F, 0xFF, 0xD9,
    ];

    fn with_icc_segment(jpeg: &[u8], profile: &[u8]) -> Vec<u8> {
        let payload_len = 14 + profile.len();
        let mut out = Vec::new();
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(&[0xFF, 0xE2]);
        out.extend_from_slice(&((payload_len + 2) as u16).to_be_bytes());
        out.extend_from_slice(b"ICC_PROFILE\0");
        out.push(1);
        out.push(1);
        out.extend_from_slice(profile);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn cmyk_jpeg_with_cmyk_profile_is_kept_unchanged() {
        assert_eq!(
            ImageReader::new(Cursor::new(CMYK_JPEG))
                .with_guessed_format()
                .unwrap()
                .format(),
            Some(ImageFormat::Jpeg)
        );
        assert!(recompress(ImageKind::Jpeg, CMYK_JPEG, Quality::Medium).is_some());
        let input = with_icc_segment(CMYK_JPEG, &profile_in_space(b"CMYK"));
        assert!(recompress(ImageKind::Jpeg, &input, Quality::Medium).is_none());
    }
}
