//! Perceptual luminance and value quantization.
//!
//! Everything that turns colours into grayscale steps goes through this
//! module, so the `levels` slider, the cached masks and the tests all share
//! one definition of "value".

use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::io::decode::RgbaBuffer;

/// Smallest number of quantization levels accepted by [`quantize_value_rgba`].
pub const MIN_LEVELS: u8 = 2;
/// Largest number of quantization levels accepted by [`quantize_value_rgba`].
pub const MAX_LEVELS: u8 = 15;

/// Smallest longest-edge target accepted by [`downsample_max_edge`].
pub const MIN_ANALYSIS_EDGE: u32 = 768;
/// Largest longest-edge target accepted by [`downsample_max_edge`].
pub const MAX_ANALYSIS_EDGE: u32 = 1280;
/// Default longest-edge target for the shared analysis buffer.
pub const DEFAULT_ANALYSIS_EDGE: u32 = 1024;

/// A quantized value layer.
///
/// `rgba` is a tightly packed RGBA8 buffer (four bytes per pixel, row-major,
/// `width * height * 4` bytes long). Every colour has been replaced by its
/// quantized luminance, so `r == g == b` for every pixel. The alpha byte is
/// copied from the source pixel unchanged: transparency is never flattened
/// onto a background and semi-transparent pixels are never made opaque.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Used by the public library, examples and tests.
pub struct QuantizedValue {
    pub levels: u8,
    pub rgba: Vec<u8>,
}

#[allow(dead_code)]
impl QuantizedValue {
    /// Quantizes tightly packed RGBA8 `rgba_pixels` and records the level
    /// count that was actually used, i.e. the value after clamping to
    /// [`MIN_LEVELS`]..=[`MAX_LEVELS`]. Every alpha byte is preserved.
    pub fn from_rgba_pixels(rgba_pixels: &[u8], levels: u8) -> Self {
        let levels = levels.clamp(MIN_LEVELS, MAX_LEVELS);
        Self {
            levels,
            rgba: quantize_value_rgba(rgba_pixels, levels),
        }
    }
}

/// Converts one 8-bit sRGB channel to linear light in `0.0..=1.0`.
///
/// This is the exact sRGB transfer function: a linear segment near black and
/// a `2.4` power curve above it.
#[inline]
fn srgb_channel_to_linear(channel: u8) -> f32 {
    let c = f32::from(channel) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Perceptual (relative) luminance of an sRGB colour, in `0.0..=1.0`.
///
/// The 8-bit sRGB channels are linearised first and then weighted with the
/// Rec. 709 / sRGB luminance coefficients `0.2126 R + 0.7152 G + 0.0722 B`.
/// `[0, 0, 0]` maps to `0.0` and `[255, 255, 255]` maps to `1.0`. Because the
/// weighting follows perception, pure green is far brighter than pure blue,
/// unlike a naive channel average.
#[inline]
pub fn perceived_luminance(rgb: [u8; 3]) -> f32 {
    0.2126 * srgb_channel_to_linear(rgb[0])
        + 0.7152 * srgb_channel_to_linear(rgb[1])
        + 0.0722 * srgb_channel_to_linear(rgb[2])
}

/// Maps one luminance in `0.0..=1.0` to one of `levels` evenly spaced gray
/// values spanning the full `0..=255` range.
///
/// `levels == 2` therefore yields exactly `0` (black) and `255` (white), with
/// the split at luminance `0.5`. `levels` must already be clamped.
#[inline]
fn quantize_luminance(luminance: f32, levels: u8) -> u8 {
    debug_assert!((MIN_LEVELS..=MAX_LEVELS).contains(&levels));
    let last_band = levels - 1;
    // Round to the nearest band so both endpoints (black and white) are
    // reachable; band 0 is 0 and band `levels - 1` is 1.
    let band = (luminance.clamp(0.0, 1.0) * f32::from(last_band)).round() as u16;
    // Spread the bands over the full 0..=255 gray range with round-to-nearest.
    let gray = (band * 255 + u16::from(last_band) / 2) / u16::from(last_band);
    gray as u8
}

/// Quantizes tightly packed RGBA8 pixels into a grayscale RGBA8 buffer on the
/// rayon thread pool.
///
/// * `levels` is clamped to `2..=15`; out-of-range input never panics.
/// * `levels == 2` is a black/white split (luminance below `0.5` is black,
///   everything else is white). More levels give a richer gray transition.
/// * Only `R`, `G` and `B` are read for luminance. The result holds four bytes
///   per complete input pixel: `[gray, gray, gray, source_alpha]`. Alpha is
///   copied verbatim, including `0` and semi-transparent values; the buffer is
///   never composited onto a background and no channel is forced to `255`.
/// * An empty input produces an empty output. An incomplete trailing pixel
///   (fewer than four bytes) is ignored rather than causing a panic.
///
/// The work is split across pixels with rayon and does not depend on pixel
/// order, so the buffer can be filled directly from the shared decode buffer.
#[allow(dead_code)] // Used by the public library, examples and tests.
pub fn quantize_value_rgba(rgba_pixels: &[u8], levels: u8) -> Vec<u8> {
    let levels = levels.clamp(MIN_LEVELS, MAX_LEVELS);
    let mut rgba = vec![0u8; (rgba_pixels.len() / 4) * 4];

    rgba.par_chunks_exact_mut(4)
        .zip(rgba_pixels.par_chunks_exact(4))
        .for_each(|(pixel, source)| {
            let gray = quantize_luminance(
                perceived_luminance([source[0], source[1], source[2]]),
                levels,
            );
            pixel.copy_from_slice(&[gray, gray, gray, source[3]]);
        });

    rgba
}

/// Cooperative variant of [`quantize_value_rgba`] used by the window's
/// background worker. It returns `None` if the cancellation flag is raised
/// while pixels are being processed; a cancelled result is never displayed.
pub fn quantize_value_rgba_cancellable(
    rgba_pixels: &[u8],
    levels: u8,
    cancel: &AtomicBool,
) -> Option<Vec<u8>> {
    let levels = levels.clamp(MIN_LEVELS, MAX_LEVELS);
    let mut rgba = vec![0u8; (rgba_pixels.len() / 4) * 4];

    rgba.par_chunks_exact_mut(4)
        .zip(rgba_pixels.par_chunks_exact(4))
        .try_for_each(|(pixel, source)| {
            if cancel.load(Ordering::Relaxed) {
                return Err(());
            }
            let gray = quantize_luminance(
                perceived_luminance([source[0], source[1], source[2]]),
                levels,
            );
            pixel.copy_from_slice(&[gray, gray, gray, source[3]]);
            Ok(())
        })
        .ok()?;
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    Some(rgba)
}

/// Downscales an RGBA8 image so that its longest edge is at most `max_edge`.
///
/// * `max_edge` is clamped to [`MIN_ANALYSIS_EDGE`]..=[`MAX_ANALYSIS_EDGE`]
///   (`768..=1280`); pass [`DEFAULT_ANALYSIS_EDGE`] (`1024`) for the default.
/// * The aspect ratio is preserved exactly (rounded to whole pixels) and the
///   image is never upscaled. An image whose longest edge already fits is
///   returned unchanged.
/// * Alpha is averaged over the source rectangle and written as a real alpha
///   channel. It is never dropped and never promoted to opaque. Colour is
///   averaged with the source alpha as weight, so RGB hidden under fully
///   transparent pixels cannot bleed into an edge or be composited onto a
///   background. Fully transparent source pixels contribute no colour; an
///   entirely transparent rectangle becomes `[0, 0, 0, 0]`.
/// * Empty or malformed buffers are returned unchanged instead of panicking.
pub fn downsample_max_edge(img: &RgbaBuffer, max_edge: u32) -> RgbaBuffer {
    let max_edge = max_edge.clamp(MIN_ANALYSIS_EDGE, MAX_ANALYSIS_EDGE);
    let (width, height) = (img.width, img.height);
    if width == 0 || height == 0 {
        return img.clone();
    }
    let Some(expected) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return img.clone();
    };
    if expected != img.rgba.len() {
        return img.clone();
    }

    let longest = width.max(height);
    if longest <= max_edge {
        return img.clone();
    }

    let scale = f64::from(max_edge) / f64::from(longest);
    let new_width = ((f64::from(width) * scale).round() as u32)
        .max(1)
        .min(width);
    let new_height = ((f64::from(height) * scale).round() as u32)
        .max(1)
        .min(height);

    let source_width = width as usize;
    let source_height = height as usize;
    let destination_width = new_width as usize;
    let destination_height = new_height as usize;
    let mut rgba = vec![0u8; destination_width * destination_height * 4];

    for dy in 0..destination_height {
        let y0 = dy * source_height / destination_height;
        let y1 = ((dy + 1) * source_height / destination_height).max(y0 + 1);
        for dx in 0..destination_width {
            let x0 = dx * source_width / destination_width;
            let x1 = ((dx + 1) * source_width / destination_width).max(x0 + 1);

            let mut weighted_rgb = [0u64; 3];
            let mut alpha_sum = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let source = (sy * source_width + sx) * 4;
                    let alpha = u64::from(img.rgba[source + 3]);
                    alpha_sum += alpha;
                    for channel in 0..3 {
                        weighted_rgb[channel] += u64::from(img.rgba[source + channel]) * alpha;
                    }
                    count += 1;
                }
            }

            let destination = (dy * destination_width + dx) * 4;
            for channel in 0..3 {
                let colour = if alpha_sum == 0 {
                    0
                } else {
                    ((weighted_rgb[channel] + alpha_sum / 2) / alpha_sum) as u8
                };
                rgba[destination + channel] = colour;
            }
            rgba[destination + 3] = ((alpha_sum + count / 2) / count) as u8;
        }
    }

    RgbaBuffer {
        width: new_width,
        height: new_height,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-5,
            "expected {expected}, got {actual}"
        );
    }

    fn rgba_bytes(pixels: &[[u8; 4]]) -> Vec<u8> {
        pixels
            .iter()
            .flat_map(|pixel| pixel.iter().copied())
            .collect()
    }

    #[test]
    fn luminance_endpoints_are_black_and_white() {
        assert_eq!(perceived_luminance([0, 0, 0]), 0.0);
        assert_close(perceived_luminance([255, 255, 255]), 1.0);
    }

    #[test]
    fn luminance_follows_rec709_weights_after_srgb_linearization() {
        // Pure channels: perceptual weights, so G > R > B.
        assert_close(perceived_luminance([255, 0, 0]), 0.2126);
        assert_close(perceived_luminance([0, 255, 0]), 0.7152);
        assert_close(perceived_luminance([0, 0, 255]), 0.0722);
        assert!(perceived_luminance([0, 255, 0]) > perceived_luminance([255, 0, 0]));
        assert!(perceived_luminance([255, 0, 0]) > perceived_luminance([0, 0, 255]));

        // Mid sRGB gray is much darker than 50% light: linearisation matters.
        assert_close(perceived_luminance([128, 128, 128]), 0.215_860_53);
        assert_close(perceived_luminance([10, 10, 10]), 0.003_035_5);
    }

    #[test]
    fn luminance_is_monotonic_across_gray_ramp() {
        let mut previous = -1.0_f32;
        for g in 0..=255u8 {
            let l = perceived_luminance([g, g, g]);
            assert!(l > previous);
            previous = l;
        }
    }

    #[test]
    fn two_levels_are_pure_black_and_white() {
        let pixels = [
            [0, 0, 0, 255],
            [128, 128, 128, 128],
            [188, 188, 188, 0],
            [255, 255, 255, 64],
        ];
        let out = quantize_value_rgba(&rgba_bytes(&pixels), 2);

        assert_eq!(out.len(), pixels.len() * 4);
        for px in out.chunks_exact(4) {
            assert_eq!(px[0], px[1]);
            assert_eq!(px[1], px[2]);
            assert!(px[0] == 0 || px[0] == 255, "not binary: {}", px[0]);
        }
        // Below luminance 0.5 is black, above is white.
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 128]);
        assert_eq!(&out[8..12], &[255, 255, 255, 0]);
        assert_eq!(&out[12..16], &[255, 255, 255, 64]);
    }

    #[test]
    fn levels_are_clamped_to_two_through_fifteen() {
        let pixels = rgba_bytes(&[
            [0, 0, 0, 255],
            [64, 64, 64, 255],
            [128, 128, 128, 255],
            [255, 255, 255, 255],
        ]);

        assert_eq!(
            quantize_value_rgba(&pixels, 0),
            quantize_value_rgba(&pixels, 2)
        );
        assert_eq!(
            quantize_value_rgba(&pixels, 1),
            quantize_value_rgba(&pixels, 2)
        );
        assert_eq!(
            quantize_value_rgba(&pixels, 16),
            quantize_value_rgba(&pixels, 15)
        );
        assert_eq!(
            quantize_value_rgba(&pixels, 255),
            quantize_value_rgba(&pixels, 15)
        );

        let clamped_low = QuantizedValue::from_rgba_pixels(&pixels, 0);
        assert_eq!(clamped_low.levels, 2);
        let clamped_high = QuantizedValue::from_rgba_pixels(&pixels, 99);
        assert_eq!(clamped_high.levels, 15);
    }

    #[test]
    fn richer_levels_give_more_gray_steps() {
        let ramp: Vec<u8> = (0..=255u8).flat_map(|g| [g, g, g, 255]).collect();

        let two: std::collections::BTreeSet<u8> = quantize_value_rgba(&ramp, 2)
            .chunks_exact(4)
            .map(|p| p[0])
            .collect();
        let fifteen: std::collections::BTreeSet<u8> = quantize_value_rgba(&ramp, 15)
            .chunks_exact(4)
            .map(|p| p[0])
            .collect();

        assert_eq!(two.len(), 2);
        assert_eq!(fifteen.len(), 15);
        assert_eq!(two.iter().next().copied(), Some(0));
        assert_eq!(two.iter().next_back().copied(), Some(255));
        assert_eq!(fifteen.iter().next().copied(), Some(0));
        assert_eq!(fifteen.iter().next_back().copied(), Some(255));
    }

    #[test]
    fn quantized_grays_are_monotonic_and_four_bytes_per_pixel() {
        let ramp: Vec<u8> = (0..=255u8).flat_map(|g| [g, g, g, 255]).collect();
        for levels in MIN_LEVELS..=MAX_LEVELS {
            let out = quantize_value_rgba(&ramp, levels);
            assert_eq!(out.len(), ramp.len());
            let mut previous = 0u8;
            for px in out.chunks_exact(4) {
                assert_eq!(px[0], px[1]);
                assert_eq!(px[1], px[2]);
                assert_eq!(px[3], 255);
                assert!(px[0] >= previous, "gray must not decrease along the ramp");
                previous = px[0];
            }
        }
    }

    #[test]
    fn empty_input_produces_empty_output() {
        assert!(quantize_value_rgba(&[], 8).is_empty());
        assert!(QuantizedValue::from_rgba_pixels(&[], 8).rgba.is_empty());
    }

    #[test]
    fn quantization_preserves_every_alpha_byte_without_compositing() {
        let pixels = [
            [250, 30, 40, 0],
            [250, 30, 40, 1],
            [10, 180, 220, 63],
            [10, 180, 220, 64],
            [10, 180, 220, 127],
            [10, 180, 220, 128],
            [200, 200, 200, 200],
            [200, 200, 200, 254],
            [255, 255, 255, 255],
        ];
        let input = rgba_bytes(&pixels);
        for levels in [MIN_LEVELS, 3, 7, 8, MAX_LEVELS] {
            let out = quantize_value_rgba(&input, levels);
            assert_eq!(out.len(), input.len());
            for (source, result) in input.chunks_exact(4).zip(out.chunks_exact(4)) {
                assert_eq!(result[3], source[3], "alpha must be copied verbatim");
                assert_eq!(result[0], result[1]);
                assert_eq!(result[1], result[2]);
            }
        }

        // Hidden RGB is never alpha-composited, and alpha does not alter the
        // luminance band selected for the same RGB colour.
        let out = quantize_value_rgba(&input, 8);
        assert_eq!(&out[0..3], &out[4..7]);
        assert_eq!(out[3], 0);
        assert_eq!(out[7], 1);
    }

    #[test]
    fn quantize_ignores_an_incomplete_trailing_pixel_without_panicking() {
        let out = quantize_value_rgba(&[255, 255, 255, 7, 99], 2);
        assert_eq!(out, vec![255, 255, 255, 7]);
    }

    #[test]
    fn a_cancelled_quantization_returns_none_instead_of_a_mask() {
        let pixels = rgba_bytes(&[[128u8, 128, 128, 77]; 32]);
        let cancel = AtomicBool::new(true);
        assert!(quantize_value_rgba_cancellable(&pixels, 8, &cancel).is_none());
        cancel.store(false, Ordering::Relaxed);
        assert_eq!(
            quantize_value_rgba_cancellable(&pixels, 8, &cancel),
            Some(quantize_value_rgba(&pixels, 8))
        );
    }

    fn solid_buffer(width: u32, height: u32, rgba: [u8; 4]) -> RgbaBuffer {
        RgbaBuffer {
            width,
            height,
            rgba: rgba
                .iter()
                .copied()
                .cycle()
                .take(width as usize * height as usize * 4)
                .collect(),
        }
    }

    #[test]
    fn downsample_clamps_the_target_and_preserves_the_aspect_ratio() {
        let wide = solid_buffer(2000, 1000, [10, 20, 30, 255]);
        // 100 is below the accepted 768..=1280 range, so it is clamped to 768.
        let out = downsample_max_edge(&wide, 100);
        assert_eq!((out.width, out.height), (768, 384));
        assert_eq!(out.rgba.len(), 768 * 384 * 4);
        assert!(out.rgba.chunks_exact(4).all(|p| p == [10, 20, 30, 255]));

        let tall = solid_buffer(500, 4000, [200, 100, 50, 255]);
        // 9999 is above the range, so it is clamped to 1280.
        let out = downsample_max_edge(&tall, 9999);
        assert_eq!((out.width, out.height), (160, 1280));
        assert!(out.rgba.chunks_exact(4).all(|p| p == [200, 100, 50, 255]));
    }

    #[test]
    fn downsample_uses_1024_as_the_default_edge_and_never_upscales() {
        let large = solid_buffer(2048, 1024, [1, 2, 3, 255]);
        let out = downsample_max_edge(&large, DEFAULT_ANALYSIS_EDGE);
        assert_eq!((out.width, out.height), (1024, 512));
        assert_eq!(out.rgba.len(), 1024 * 512 * 4);

        let small = solid_buffer(320, 200, [40, 50, 60, 255]);
        let out = downsample_max_edge(&small, DEFAULT_ANALYSIS_EDGE);
        assert_eq!((out.width, out.height), (320, 200));
        assert_eq!(out, small);
    }

    #[test]
    fn downsample_keeps_alpha_transparent_and_semi_transparent() {
        for alpha in [0u8, 1, 64, 127, 128, 200, 254, 255] {
            let large = solid_buffer(2048, 1024, [91, 140, 213, alpha]);
            let out = downsample_max_edge(&large, DEFAULT_ANALYSIS_EDGE);
            assert_eq!((out.width, out.height), (1024, 512));
            let expected_rgb = if alpha == 0 {
                [0, 0, 0]
            } else {
                [91, 140, 213]
            };
            assert!(
                out.rgba.chunks_exact(4).all(
                    |pixel| pixel == [expected_rgb[0], expected_rgb[1], expected_rgb[2], alpha]
                ),
                "constant alpha {alpha} must survive downsampling unchanged"
            );
        }
    }

    #[test]
    fn downsample_does_not_bleed_rgb_from_fully_transparent_pixels() {
        let width = 1536usize;
        let mut rgba = Vec::with_capacity(width * 4);
        for index in 0..width {
            if index % 2 == 0 {
                // Hidden red must not tint the neighbouring semi-transparent blue.
                rgba.extend_from_slice(&[255, 0, 0, 0]);
            } else {
                rgba.extend_from_slice(&[0, 0, 255, 128]);
            }
        }
        let image = RgbaBuffer {
            width: width as u32,
            height: 1,
            rgba,
        };
        let out = downsample_max_edge(&image, 768);
        assert_eq!((out.width, out.height), (768, 1));
        assert!(
            out.rgba
                .chunks_exact(4)
                .all(|pixel| pixel == [0, 0, 255, 64]),
            "alpha-weighted colour and averaged alpha must not pick up hidden RGB"
        );
    }

    #[test]
    fn downsample_of_a_fully_transparent_image_stays_fully_transparent() {
        let transparent = solid_buffer(1536, 1024, [200, 100, 50, 0]);
        let out = downsample_max_edge(&transparent, 768);
        assert_eq!((out.width, out.height), (768, 512));
        assert!(out.rgba.chunks_exact(4).all(|pixel| pixel == [0, 0, 0, 0]));
    }

    #[test]
    fn downsample_handles_empty_and_malformed_buffers_without_panicking() {
        let empty = RgbaBuffer {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
        assert_eq!(downsample_max_edge(&empty, 1024), empty);

        let malformed = RgbaBuffer {
            width: 4096,
            height: 4096,
            rgba: vec![0; 8],
        };
        assert_eq!(downsample_max_edge(&malformed, 1024), malformed);
    }
}
