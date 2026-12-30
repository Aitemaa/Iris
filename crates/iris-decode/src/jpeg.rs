//! Pure-Rust JPEG decoder using `zune-jpeg` + `kamadak-exif` EXIF orientation.
//! On non-Windows, oversized fit requests use `jpeg-decoder`'s reduced-IDCT scaling.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use iris_core::{DecodedImage, Frame, ImageFormat};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::DecodeError;
use crate::orient::read_exif_orientation;
use crate::scale::{downscale_bgra, fit_dimensions};

const MAX_JPEG_AXIS: usize = u16::MAX as usize;
const HUGE_JPEG_PIXELS: u64 = 64_000_000;
#[cfg(not(windows))]
const SCALED_DECODE_MIN_AXIS: u32 = 16_384;
/// `jpeg-decoder` has no scan limit, and even an empty scan costs a pass over every block.
#[cfg(not(windows))]
const MAX_SCALED_DECODE_SCANS: usize = 32;
const MAX_OUTPUT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_COEFFICIENT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn lifted_limits(options: DecoderOptions) -> DecoderOptions {
    options
        .set_max_width(MAX_JPEG_AXIS)
        .set_max_height(MAX_JPEG_AXIS)
}

fn jpeg_options(out_colorspace: ColorSpace) -> DecoderOptions {
    lifted_limits(DecoderOptions::new_fast().jpeg_set_out_colorspace(out_colorspace))
}

fn pixel_count(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height)
}

fn check_output_size(width: u32, height: u32) -> Result<(), DecodeError> {
    if pixel_count(width, height) * 4 > MAX_OUTPUT_BYTES {
        return Err(DecodeError::TooLarge { width, height });
    }
    Ok(())
}

/// Upper bound for decoders that hold every `i16` coefficient of the frame in memory.
fn check_coefficient_size(width: u32, height: u32, components: u8) -> Result<(), DecodeError> {
    if pixel_count(width, height) * u64::from(components) * 2 > MAX_COEFFICIENT_BYTES {
        return Err(DecodeError::TooLarge { width, height });
    }
    Ok(())
}

/// Every 8x8 block needs at least one entropy-coded bit, so a smaller file cannot be genuine.
fn is_too_short_for_dimensions(len: usize, width: u32, height: u32) -> bool {
    let pixels = pixel_count(width, height);
    pixels > HUGE_JPEG_PIXELS && (len as u64) < pixels / 512
}

/// Component count of the scan header that ends at `end`, the position where zune stopped reading.
fn first_scan_components(bytes: &[u8], end: usize) -> Option<u8> {
    (1..=4u8).find(|&n| {
        let len = 6 + 2 * n;
        end.checked_sub(usize::from(len) + 2)
            .and_then(|start| bytes.get(start..start + 5))
            .is_some_and(|header| header == [0xFF, 0xDA, 0, len, n])
    })
}

/// Upper bound on the number of scans: `FF DA` never occurs inside entropy-coded data.
#[cfg(not(windows))]
fn max_scan_count(bytes: &[u8]) -> usize {
    bytes.windows(2).filter(|w| *w == [0xFF, 0xDA]).count()
}

/// True if `header` begins with a JPEG SOI + marker prefix (`FF D8 FF`).
pub fn is_jpeg_magic(header: &[u8]) -> bool {
    header.len() >= 3 && header[0] == 0xFF && header[1] == 0xD8 && header[2] == 0xFF
}

/// Cheaply read raw (pre-orientation) JPEG dimensions from file headers without decoding pixels.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn probe_jpeg_dimensions(path: &Path) -> Option<(u32, u32)> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut decoder =
        JpegDecoder::new_with_options(reader, lifted_limits(DecoderOptions::new_fast()));
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    Some((u32::from(info.width), u32::from(info.height)))
}

/// Decode a JPEG file via `zune-jpeg`, applying EXIF orientation and optional aspect-preserving
/// downscaling. Output is tightly-packed BGRA8 (premultiplied; alpha = 255).
pub fn decode_jpeg_file(
    path: &Path,
    max_size: Option<(u32, u32)>,
) -> Result<DecodedImage, DecodeError> {
    let bytes = std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => DecodeError::NotFound,
        _ => DecodeError::Io(e.to_string()),
    })?;
    decode_jpeg_bytes(&bytes, max_size)
}

/// Decode in-memory JPEG bytes into a display-ready BGRA8 `DecodedImage`.
pub fn decode_jpeg_bytes(
    bytes: &[u8],
    max_size: Option<(u32, u32)>,
) -> Result<DecodedImage, DecodeError> {
    let orientation = read_exif_orientation(bytes);

    // Construct with BGRA options BEFORE decode_headers() because zune-jpeg selects its
    // color-conversion kernel inside decode_headers() rather than in set_options().
    let bgra_opts = jpeg_options(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), bgra_opts);
    decoder
        .decode_headers()
        .map_err(|e| DecodeError::Corrupt(format!("JPEG header error: {e}")))?;

    let info = decoder
        .info()
        .ok_or_else(|| DecodeError::Corrupt("missing JPEG dimensions".into()))?;
    let raw_w = u32::from(info.width);
    let raw_h = u32::from(info.height);
    if raw_w == 0 || raw_h == 0 {
        return Err(DecodeError::Corrupt("JPEG has zero dimensions".into()));
    }

    if is_too_short_for_dimensions(bytes.len(), raw_w, raw_h) {
        return Err(DecodeError::Corrupt(
            "JPEG data is too short for its dimensions".into(),
        ));
    }

    let components = info.components;
    let sequential = info.sof.is_sequential_dct();
    let scan_header_end = decoder
        .inner_reader()
        .position()
        .ok()
        .and_then(|pos| usize::try_from(pos).ok());
    let full_first_scan =
        scan_header_end.and_then(|end| first_scan_components(bytes, end)) == Some(components);
    let is_rgb = components == 3 && decoder.input_colorspace() == Some(ColorSpace::RGB);

    #[cfg(not(windows))]
    if let Some((max_w, max_h)) = max_size
        && wants_scaled_decode(raw_w, raw_h)
        && max_scan_count(bytes) <= MAX_SCALED_DECODE_SCANS
    {
        if !sequential {
            check_coefficient_size(raw_w, raw_h, components)?;
        }
        if let Some(img) =
            decode_scaled_for_fit(bytes, orientation, is_rgb, raw_w, raw_h, max_w, max_h)
        {
            return Ok(img);
        }
    }

    check_output_size(raw_w, raw_h)?;
    if !sequential || !full_first_scan {
        check_coefficient_size(raw_w, raw_h, components)?;
    }

    // zune-jpeg supports YCbCr -> BGRA directly, while Luma/CMYK/YCCK only support RGBA.
    let (mut pixels, need_rb_swap) = match decoder.input_colorspace() {
        _ if is_rgb => {
            let mut dec =
                JpegDecoder::new_with_options(ZCursor::new(bytes), jpeg_options(ColorSpace::RGB));
            let px = dec
                .decode()
                .map_err(|e| DecodeError::Corrupt(format!("JPEG decode error: {e}")))?;
            (rgb_to_bgra(&px), false)
        }
        Some(ColorSpace::Luma) => {
            // Grayscale RGBA has R == G == B, so it is already valid BGRA without swizzling.
            let rgba_opts = jpeg_options(ColorSpace::RGBA);
            let mut dec = JpegDecoder::new_with_options(ZCursor::new(bytes), rgba_opts);
            let px = dec
                .decode()
                .map_err(|e| DecodeError::Corrupt(format!("JPEG decode error: {e}")))?;
            (px, false)
        }
        Some(ColorSpace::CMYK | ColorSpace::YCCK) => {
            let rgba_opts = jpeg_options(ColorSpace::RGBA);
            let mut dec = JpegDecoder::new_with_options(ZCursor::new(bytes), rgba_opts);
            let px = dec
                .decode()
                .map_err(|e| DecodeError::Corrupt(format!("JPEG decode error: {e}")))?;
            (px, true)
        }
        _ => {
            let px = decoder
                .decode()
                .map_err(|e| DecodeError::Corrupt(format!("JPEG decode error: {e}")))?;
            (px, false)
        }
    };

    let expected_len = (raw_w as usize)
        .checked_mul(raw_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| DecodeError::Corrupt("JPEG dimensions overflow".into()))?;
    if pixels.len() != expected_len {
        return Err(DecodeError::Corrupt(format!(
            "unexpected JPEG buffer size: got {}, expected {expected_len}",
            pixels.len()
        )));
    }

    if need_rb_swap {
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
    }

    // Source dimensions are post-orientation (matching DecodedImage contract).
    let (source_width, source_height) = orientation.dimensions(raw_w, raw_h);

    // Downscale BEFORE orientation so rotation touches far fewer pixels when shrinking.
    let (target_w, target_h) = match max_size {
        Some((mw, mh)) => fit_dimensions(source_width, source_height, mw, mh),
        None => (source_width, source_height),
    };
    let (raw_target_w, raw_target_h) = orientation.dimensions(target_w, target_h);

    let (scaled_pixels, cur_w, cur_h) = if raw_target_w < raw_w || raw_target_h < raw_h {
        let scaled = downscale_bgra(&pixels, raw_w, raw_h, raw_target_w, raw_target_h);
        (scaled, raw_target_w, raw_target_h)
    } else {
        (pixels, raw_w, raw_h)
    };

    let (final_pixels, width, height) = orientation.apply_bgra(scaled_pixels, cur_w, cur_h);

    Ok(DecodedImage {
        width,
        height,
        source_width,
        source_height,
        format: ImageFormat::Jpeg,
        frames: vec![Frame {
            pixels: final_pixels,
            delay_ms: 0,
        }],
        loop_count: 0,
    })
}

fn rgb_to_bgra(rgb: &[u8]) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(rgb.len() / 3 * 4);
    for px in rgb.as_chunks::<3>().0 {
        bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    bgra
}

#[cfg(not(windows))]
fn wants_scaled_decode(raw_w: u32, raw_h: u32) -> bool {
    pixel_count(raw_w, raw_h) > HUGE_JPEG_PIXELS
        || raw_w > SCALED_DECODE_MIN_AXIS
        || raw_h > SCALED_DECODE_MIN_AXIS
}

/// Size to request so `jpeg-decoder` picks the smallest scale that covers the target on both axes.
#[cfg(not(windows))]
fn scale_request(raw_w: u32, raw_h: u32, target_w: u32, target_h: u32) -> Option<(u16, u16)> {
    let scaled = |len: u32, eighths: u32| (len * eighths).div_ceil(8);
    let eighths = [1, 2, 4]
        .into_iter()
        .find(|&n| scaled(raw_w, n) >= target_w && scaled(raw_h, n) >= target_h)?;
    // `scale()` accepts a match on either axis, so make the short axis impossible to satisfy.
    if raw_w >= raw_h {
        Some((u16::try_from(scaled(raw_w, eighths)).ok()?, u16::MAX))
    } else {
        Some((u16::MAX, u16::try_from(scaled(raw_h, eighths)).ok()?))
    }
}

/// Reduced-IDCT decode for fit requests; `None` means the caller should use the full decode.
#[cfg(not(windows))]
fn decode_scaled_for_fit(
    bytes: &[u8],
    orientation: crate::orient::Orientation,
    is_rgb: bool,
    raw_w: u32,
    raw_h: u32,
    max_w: u32,
    max_h: u32,
) -> Option<DecodedImage> {
    use jpeg_decoder::{CodingProcess, ColorTransform, Decoder as ScaledDecoder, PixelFormat};

    let (source_width, source_height) = orientation.dimensions(raw_w, raw_h);
    let (target_w, target_h) = fit_dimensions(source_width, source_height, max_w, max_h);
    let (raw_target_w, raw_target_h) = orientation.dimensions(target_w, target_h);
    let (req_w, req_h) = scale_request(raw_w, raw_h, raw_target_w, raw_target_h)?;

    let mut dec = ScaledDecoder::new(bytes);
    dec.read_info().ok()?;
    let info = dec.info()?;
    if info.coding_process == CodingProcess::Lossless
        || (u32::from(info.width), u32::from(info.height)) != (raw_w, raw_h)
    {
        return None;
    }
    if info.pixel_format == PixelFormat::RGB24 {
        dec.set_color_transform(if is_rgb {
            ColorTransform::RGB
        } else {
            ColorTransform::YCbCr
        });
    }

    let (scaled_w, scaled_h) = dec.scale(req_w, req_h).ok()?;
    let pixels = dec.decode().ok()?;
    let expected_pixels = usize::from(scaled_w) * usize::from(scaled_h);
    let bgra = match info.pixel_format {
        PixelFormat::RGB24 if pixels.len() == expected_pixels * 3 => rgb_to_bgra(&pixels),
        PixelFormat::L8 if pixels.len() == expected_pixels => {
            pixels.iter().flat_map(|&v| [v, v, v, 255]).collect()
        }
        _ => return None,
    };
    drop(pixels);

    let (scaled_w, scaled_h) = (u32::from(scaled_w), u32::from(scaled_h));
    let fitted = if (raw_target_w, raw_target_h) == (scaled_w, scaled_h) {
        bgra
    } else {
        downscale_bgra(&bgra, scaled_w, scaled_h, raw_target_w, raw_target_h)
    };
    let (final_pixels, width, height) = orientation.apply_bgra(fitted, raw_target_w, raw_target_h);

    Some(DecodedImage {
        width,
        height,
        source_width,
        source_height,
        format: ImageFormat::Jpeg,
        frames: vec![Frame {
            pixels: final_pixels,
            delay_ms: 0,
        }],
        loop_count: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Header-only JPEG: SOI, one SOF, one SOS, no usable image data.
    fn header_only_jpeg(sof: u8, width: u16, height: u16, first_scan_components: u8) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x43, 0x00];
        out.extend_from_slice(&[1; 64]);
        out.extend_from_slice(&[0xFF, sof, 0x00, 17, 8]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.push(3);
        for id in 1..=3 {
            out.extend_from_slice(&[id, 0x11, 0]);
        }
        let len = 6 + 2 * u16::from(first_scan_components);
        out.extend_from_slice(&[0xFF, 0xDA]);
        out.extend_from_slice(&len.to_be_bytes());
        out.push(first_scan_components);
        for id in 1..=first_scan_components {
            out.extend_from_slice(&[id, 0]);
        }
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    #[test]
    fn output_guard_allows_324mp_and_rejects_65535_square() {
        assert!(check_output_size(13_504, 24_000).is_ok());
        assert!(matches!(
            check_output_size(65_535, 65_535),
            Err(DecodeError::TooLarge {
                width: 65_535,
                height: 65_535
            })
        ));
    }

    #[test]
    fn coefficient_guard_allows_324mp_and_everything_under_the_old_axis_limit() {
        assert!(check_coefficient_size(13_504, 24_000, 3).is_ok());
        assert!(check_coefficient_size(16_384, 16_384, 4).is_ok());
        assert!(check_coefficient_size(65_535, 65_535, 1).is_err());
    }

    #[test]
    fn first_scan_components_reads_the_header_where_decoding_stopped() {
        for n in 1..=4 {
            let mut bytes = vec![0xAB, 0xFF, 0xDA, 0, 6 + 2 * n, n];
            bytes.resize(bytes.len() + 2 * usize::from(n) + 3, 0);
            let end = bytes.len();
            bytes.extend_from_slice(&[0x12, 0x34]);
            assert_eq!(first_scan_components(&bytes, end), Some(n));
            assert_eq!(first_scan_components(&bytes, end + 1), None);
        }
        assert_eq!(first_scan_components(&[0xFF, 0xDA], 2), None);
        assert_eq!(first_scan_components(&[], 40), None);
    }

    #[test]
    fn headers_hidden_from_the_decoder_do_not_bypass_the_memory_limit() {
        let decoy = header_only_jpeg(0xC0, 23_000, 23_000, 3);
        let decoy = &decoy[2..decoy.len() - 2];
        let mut hidden = vec![0xFF, 0xD0];
        hidden.extend_from_slice(&u16::try_from(decoy.len() + 2).unwrap().to_be_bytes());
        hidden.extend_from_slice(decoy);

        let mut bomb = header_only_jpeg(0xC2, 23_000, 23_000, 3);
        bomb.splice(2..2, hidden);
        bomb.resize(2 * 1024 * 1024, 0);
        assert!(matches!(
            decode_jpeg_bytes(&bomb, None),
            Err(DecodeError::TooLarge { .. })
        ));
    }

    #[test]
    fn tiny_files_with_huge_dimensions_are_rejected_before_decoding() {
        for (sof, w, h) in [
            (0xC2, 65_535, 65_535),
            (0xC2, 13_504, 24_000),
            (0xC0, 13_504, 24_000),
        ] {
            let mut bomb = header_only_jpeg(sof, w, h, 3);
            for max_size in [Some((1920, 1080)), None] {
                assert!(decode_jpeg_bytes(&bomb, max_size).is_err());
            }
            // Padding past the plausibility check must still hit the memory limits.
            if w == 65_535 {
                bomb.resize(9 * 1024 * 1024, 0);
                for max_size in [Some((1920, 1080)), None] {
                    assert!(matches!(
                        decode_jpeg_bytes(&bomb, max_size),
                        Err(DecodeError::TooLarge { .. })
                    ));
                }
            }
        }
    }

    #[cfg(not(windows))]
    mod scaled {
        use super::*;
        use crate::orient::Orientation;
        use jpeg_encoder::{ColorType, Encoder};

        const RGB: [u8; 3] = [40, 120, 200];
        const BGRA: [u8; 4] = [200, 120, 40, 255];

        fn encode_solid(width: u16, height: u16, progressive: bool) -> Vec<u8> {
            let data = RGB.repeat(usize::from(width) * usize::from(height));
            let mut out = Vec::new();
            let mut enc = Encoder::new(&mut out, 85);
            enc.set_progressive(progressive);
            enc.encode(&data, width, height, ColorType::Rgb)
                .expect("encode test jpeg");
            out
        }

        /// Store RGB samples untransformed, with component ids 1-3 and an Adobe marker saying so.
        fn encode_solid_adobe_rgb(width: u16, height: u16) -> Vec<u8> {
            let data = RGB.repeat(usize::from(width) * usize::from(height));
            let mut out = Vec::new();
            Encoder::new(&mut out, 95)
                .encode(&data, width, height, ColorType::Ycbcr)
                .expect("encode test jpeg");
            let app0_len = usize::from(u16::from_be_bytes([out[4], out[5]]));
            let mut adobe = vec![0xFF, 0xEE, 0x00, 14];
            adobe.extend_from_slice(b"Adobe");
            adobe.extend_from_slice(&[0, 100, 0, 0, 0, 0, 0]);
            out.splice(2..4 + app0_len, adobe);
            out
        }

        fn assert_solid(img: &DecodedImage) {
            for px in img.frames[0].pixels.as_chunks::<4>().0 {
                for (got, want) in px.iter().zip(BGRA) {
                    assert!((i32::from(*got) - i32::from(want)).abs() <= 6, "px={px:?}");
                }
            }
        }

        #[test]
        fn normal_jpegs_stay_far_below_the_scan_limit() {
            assert_eq!(max_scan_count(&encode_solid(64, 64, false)), 1);
            let progressive = max_scan_count(&encode_solid(64, 64, true));
            assert!((2..=MAX_SCALED_DECODE_SCANS / 2).contains(&progressive));
        }

        #[test]
        fn repeated_empty_scans_skip_the_scaled_decode() {
            let mut jpeg = encode_solid(16_400, 64, true);
            let sos = jpeg.windows(2).rposition(|w| w == [0xFF, 0xDA]).unwrap();
            let len = usize::from(jpeg[sos + 3]);
            let scan = jpeg[sos..sos + 2 + len].to_vec();
            jpeg.truncate(jpeg.len() - 2);
            jpeg.extend(scan.repeat(200_000));
            jpeg.extend_from_slice(&[0xFF, 0xD9]);
            let start = std::time::Instant::now();
            let _ = decode_jpeg_bytes(&jpeg, Some((1920, 1080)));
            assert!(start.elapsed() < std::time::Duration::from_secs(20));
        }

        #[test]
        fn tall_jpeg_fits_through_scaled_decode_and_opens_in_full() {
            for progressive in [false, true] {
                let jpeg = encode_solid(16, 24_000, progressive);
                let scaled =
                    decode_scaled_for_fit(&jpeg, Orientation::Normal, false, 16, 24_000, 16, 16)
                        .expect("scaled path handles RGB24");
                assert_eq!((scaled.width, scaled.height), (1, 16));
                assert_eq!((scaled.source_width, scaled.source_height), (16, 24_000));
                assert_solid(&scaled);

                let full = decode_jpeg_bytes(&jpeg, None).expect("full decode");
                assert_eq!((full.width, full.height), (16, 24_000));
                assert_solid(&full);
            }
        }

        #[test]
        fn thin_jpeg_is_never_smaller_than_the_fit_size() {
            for (w, h) in [(20, 16_400), (16_400, 20)] {
                let jpeg = encode_solid(w, h, false);
                let fit = decode_jpeg_bytes(&jpeg, Some((3840, 2160))).expect("fit decode");
                assert_eq!(
                    (fit.width, fit.height),
                    fit_dimensions(u32::from(w), u32::from(h), 3840, 2160)
                );
            }
        }

        #[test]
        fn truncated_large_jpeg_still_opens_at_fit_size() {
            let jpeg = encode_solid(16, 24_000, false);
            for len in [jpeg.len() - 2, jpeg.len() * 7 / 10] {
                let fit = decode_jpeg_bytes(&jpeg[..len], Some((1920, 1080)))
                    .expect("falls back to the tolerant decoder");
                assert_eq!(fit.height, 1080);
            }
        }

        #[test]
        fn adobe_rgb_jpeg_keeps_its_colours_at_fit_and_full_size() {
            let jpeg = encode_solid_adobe_rgb(16, 24_000);
            let fit = decode_scaled_for_fit(&jpeg, Orientation::Normal, true, 16, 24_000, 16, 16)
                .expect("scaled decode");
            assert_solid(&fit);
            assert_solid(&decode_jpeg_bytes(&jpeg, Some((16, 16))).expect("fit decode"));
            assert_solid(&decode_jpeg_bytes(&jpeg, None).expect("full decode"));
        }
    }
}
