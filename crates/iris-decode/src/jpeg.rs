//! Pure-Rust JPEG decoder using `zune-jpeg` + `kamadak-exif` EXIF orientation.
//!
//! On non-Windows, oversized JPEGs requested at a fit size use `jpeg-decoder`'s reduced-IDCT
//! scaling (1/8, 1/4, 1/2) so a 324 MP image is not fully decoded into BGRA just to fill a
//! ~1080p viewport. Full-resolution requests (zoom/export) still use the fast `zune-jpeg` path.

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

/// JPEG frame dimensions are u16, and `zune-core` defaults both limits to 16384. Lift the gate
/// to the format maximum so legitimate tall/wide images (e.g. 13504x24000) can be decoded.
const MAX_JPEG_AXIS: usize = u16::MAX as usize;
/// Above this raw pixel count, non-Windows fit decodes use reduced-IDCT scaling.
#[cfg(not(windows))]
const SCALED_DECODE_MIN_PIXELS: u64 = 64_000_000;
/// Also use reduced-IDCT scaling when either raw axis exceeds zune's old default limit.
#[cfg(not(windows))]
const SCALED_DECODE_MIN_AXIS: u32 = 16_384;
/// Hard cap for full-resolution decodes (BGRA bytes) so a 65535x65535 decompression bomb
/// cannot attempt a ~17 GiB allocation.
const MAX_FULL_DECODE_BYTES: usize = 2 * 1024 * 1024 * 1024;

fn lifted_limits(options: DecoderOptions) -> DecoderOptions {
    options
        .set_max_width(MAX_JPEG_AXIS)
        .set_max_height(MAX_JPEG_AXIS)
}

fn jpeg_options(out_colorspace: ColorSpace) -> DecoderOptions {
    lifted_limits(DecoderOptions::new_fast().jpeg_set_out_colorspace(out_colorspace))
}

fn check_full_decode_size(width: u32, height: u32) -> Result<(), DecodeError> {
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4));
    match bytes {
        Some(n) if n <= MAX_FULL_DECODE_BYTES => Ok(()),
        _ => Err(DecodeError::TooLarge { width, height }),
    }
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

    #[cfg(not(windows))]
    if let Some((max_w, max_h)) = max_size
        && wants_scaled_decode(raw_w, raw_h)
        && let Some(img) = decode_scaled_for_fit(bytes, orientation, raw_w, raw_h, max_w, max_h)?
    {
        return Ok(img);
    }

    // The paths below decode the full frame; keep a generous but finite allocation guard.
    check_full_decode_size(raw_w, raw_h)?;

    // zune-jpeg supports YCbCr -> BGRA directly, while Luma/CMYK/YCCK only support RGBA.
    let (mut pixels, need_rb_swap) = match decoder.input_colorspace() {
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

/// True for images large enough that a full BGRA decode before fitting is wasteful.
#[cfg(not(windows))]
fn wants_scaled_decode(raw_w: u32, raw_h: u32) -> bool {
    let pixels = u64::from(raw_w) * u64::from(raw_h);
    pixels > SCALED_DECODE_MIN_PIXELS
        || raw_w > SCALED_DECODE_MIN_AXIS
        || raw_h > SCALED_DECODE_MIN_AXIS
}

/// Decode a huge JPEG via `jpeg-decoder`'s reduced-IDCT scaling for a fit-sized request.
///
/// Returns `Ok(None)` when the JPEG uses a pixel format this path doesn't handle (CMYK/16-bit)
/// or when no downscaling is required, so the caller can fall back to the full zune decode.
#[cfg(not(windows))]
fn decode_scaled_for_fit(
    bytes: &[u8],
    orientation: crate::orient::Orientation,
    raw_w: u32,
    raw_h: u32,
    max_w: u32,
    max_h: u32,
) -> Result<Option<DecodedImage>, DecodeError> {
    use jpeg_decoder::{Decoder as ScaledDecoder, PixelFormat};

    let (source_width, source_height) = orientation.dimensions(raw_w, raw_h);
    let (target_w, target_h) = fit_dimensions(source_width, source_height, max_w, max_h);
    let (raw_target_w, raw_target_h) = orientation.dimensions(target_w, target_h);
    if raw_target_w >= raw_w && raw_target_h >= raw_h {
        return Ok(None);
    }

    let mut dec = ScaledDecoder::new(bytes);
    dec.read_info()
        .map_err(|e| DecodeError::Corrupt(format!("JPEG header error: {e}")))?;
    let info = dec
        .info()
        .ok_or_else(|| DecodeError::Corrupt("missing JPEG dimensions".into()))?;
    let pixel_format = info.pixel_format;
    let bpp = match pixel_format {
        PixelFormat::RGB24 => 3usize,
        PixelFormat::L8 => 1usize,
        PixelFormat::L16 | PixelFormat::CMYK32 => return Ok(None),
    };

    let req_w = u16::try_from(raw_target_w)
        .map_err(|_| DecodeError::Corrupt("JPEG target width overflow".into()))?;
    let req_h = u16::try_from(raw_target_h)
        .map_err(|_| DecodeError::Corrupt("JPEG target height overflow".into()))?;
    let (scaled_w, scaled_h) = dec
        .scale(req_w, req_h)
        .map_err(|e| DecodeError::Corrupt(format!("JPEG scale error: {e}")))?;
    let pixels = dec
        .decode()
        .map_err(|e| DecodeError::Corrupt(format!("JPEG decode error: {e}")))?;

    let sw = usize::from(scaled_w);
    let sh = usize::from(scaled_h);
    let expected_len = sw
        .checked_mul(sh)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or_else(|| DecodeError::Corrupt("JPEG dimensions overflow".into()))?;
    if pixels.len() != expected_len {
        return Err(DecodeError::Corrupt(format!(
            "unexpected JPEG buffer size: got {}, expected {expected_len}",
            pixels.len()
        )));
    }

    let bgra_len = sw
        .checked_mul(sh)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| DecodeError::Corrupt("JPEG dimensions overflow".into()))?;
    let mut bgra = Vec::with_capacity(bgra_len);
    match pixel_format {
        PixelFormat::RGB24 => {
            for px in pixels.as_chunks::<3>().0 {
                bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        PixelFormat::L8 => {
            for &v in &pixels {
                bgra.extend_from_slice(&[v, v, v, 255]);
            }
        }
        PixelFormat::L16 | PixelFormat::CMYK32 => return Ok(None),
    }
    drop(pixels);

    let scaled_w_u32 = u32::from(scaled_w);
    let scaled_h_u32 = u32::from(scaled_h);
    let dst_w = raw_target_w.min(scaled_w_u32);
    let dst_h = raw_target_h.min(scaled_h_u32);
    let (scaled_pixels, cur_w, cur_h) = if dst_w < scaled_w_u32 || dst_h < scaled_h_u32 {
        (
            downscale_bgra(&bgra, scaled_w_u32, scaled_h_u32, dst_w, dst_h),
            dst_w,
            dst_h,
        )
    } else {
        (bgra, scaled_w_u32, scaled_h_u32)
    };

    let (final_pixels, width, height) = orientation.apply_bgra(scaled_pixels, cur_w, cur_h);

    Ok(Some(DecodedImage {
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
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_decode_guard_allows_324mp_and_rejects_bombs() {
        assert!(check_full_decode_size(13_504, 24_000).is_ok());
        assert!(matches!(
            check_full_decode_size(65_535, 65_535),
            Err(DecodeError::TooLarge {
                width: 65_535,
                height: 65_535
            })
        ));
    }

    #[cfg(not(windows))]
    fn encode_solid_tall_jpeg(width: u16, height: u16, rgb: [u8; 3]) -> Vec<u8> {
        let mut data = Vec::with_capacity(width as usize * height as usize * 3);
        for _ in 0..(width as usize * height as usize) {
            data.extend_from_slice(&rgb);
        }
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 85)
            .encode(&data, width, height, jpeg_encoder::ColorType::Rgb)
            .expect("encode test jpeg");
        out
    }

    #[cfg(not(windows))]
    #[test]
    fn tall_jpeg_fit_uses_scaled_decode_and_full_uses_zune() {
        let jpeg = encode_solid_tall_jpeg(16, 24_000, [40, 120, 200]);

        let orientation = crate::orient::Orientation::Normal;
        let scaled = decode_scaled_for_fit(&jpeg, orientation, 16, 24_000, 16, 16)
            .expect("scaled decode")
            .expect("RGB24 is supported by the scaled path");
        assert_eq!((scaled.source_width, scaled.source_height), (16, 24_000));
        assert_eq!((scaled.width, scaled.height), (1, 16));
        let px = &scaled.frames[0].pixels[..4];
        assert_eq!(px[3], 255, "px={px:?}");
        assert!((i32::from(px[0]) - 200).abs() <= 4, "px={px:?}");
        assert!((i32::from(px[1]) - 120).abs() <= 4, "px={px:?}");
        assert!((i32::from(px[2]) - 40).abs() <= 4, "px={px:?}");

        let fit = decode_jpeg_bytes(&jpeg, Some((16, 16))).expect("fit decode");
        assert_eq!((fit.width, fit.height), (1, 16));

        let full = decode_jpeg_bytes(&jpeg, None).expect("full decode");
        assert_eq!((full.width, full.height), (16, 24_000));
    }
}
