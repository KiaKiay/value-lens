//! Reproducible release-mode timing probe for the analysis pipeline.
//!
//! Run from the crate root:
//! `cargo run --release --offline --example benchmark`
//! The timings can be compared directly with the thresholds in spec.md on a
//! given machine.

use std::collections::HashMap;
use std::time::Instant;

use value_lens::analysis::simplify::{simplify_regions, CacheKey};
use value_lens::analysis::value::{downsample_max_edge, quantize_value_rgba};
use value_lens::io::decode::RgbaBuffer;

fn synthetic_painting(width: u32, height: u32) -> RgbaBuffer {
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    let mut noise = 0x1234_5678u32;
    for y in 0..height {
        for x in 0..width {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            let fx = x as f32 / width as f32;
            let fy = y as f32 / height as f32;
            let shapes = ((fx * 23.0).sin() * (fy * 17.0).cos()).mul_add(38.0, 128.0);
            let stripes = if ((x / 13 + y / 19) % 7) < 3 {
                28.0
            } else {
                -16.0
            };
            let grain = (noise & 0xff) as f32 / 255.0 * 14.0 - 7.0;
            let luma = (shapes + stripes + grain).clamp(0.0, 255.0) as u8;
            rgba.extend_from_slice(&[luma, luma.saturating_add((fx * 30.0) as u8), luma / 2, 255]);
        }
    }
    RgbaBuffer {
        width,
        height,
        rgba,
    }
}

fn percentile(values: &mut [f64], percentile: f64) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let rank = ((values.len() as f64 * percentile).ceil() as usize).saturating_sub(1);
    values[rank.min(values.len() - 1)]
}

/// Mirrors the app worker: luminance quantization followed by shape
/// simplification on the shared downsampled buffer.
fn analyze_once(rgba: &[u8], width: u32, height: u32, levels: u8, abstraction: f32) -> Vec<u8> {
    let quantized = quantize_value_rgba(rgba, levels);
    simplify_regions(&quantized, width, height, abstraction)
}

fn main() {
    // The app configures a four-thread global pool before its first analysis.
    let workers = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .clamp(1, 4);
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build_global();

    // A square source yields the full 1024x1024 default analysis buffer.
    let original = synthetic_painting(2048, 2048);
    let downsample_start = Instant::now();
    let analysis = downsample_max_edge(&original, 1024);
    println!(
        "source={}x{} analysis={}x{} downsample_ms={:.2}",
        original.width,
        original.height,
        analysis.width,
        analysis.height,
        downsample_start.elapsed().as_secs_f64() * 1000.0
    );

    let mut all = Vec::new();
    let mut masks = Vec::new();
    for levels in [2u8, 8, 15] {
        for (bucket, abstraction) in [0.10f32, 0.35, 0.65, 0.90].into_iter().enumerate() {
            let mut group = Vec::new();
            for _ in 0..3 {
                let start = Instant::now();
                let mask = analyze_once(
                    &analysis.rgba,
                    analysis.width,
                    analysis.height,
                    levels,
                    abstraction,
                );
                let millis = start.elapsed().as_secs_f64() * 1000.0;
                all.push(millis);
                group.push(millis);
                masks.push((CacheKey::new(0, 1, 0, 1024, levels, bucket as u8), mask));
            }
            println!(
                "  levels={levels:2} abstraction={abstraction:.2} avg_ms={:.2}",
                group.iter().sum::<f64>() / group.len() as f64
            );
        }
    }

    // A hit is a complete-key lookup; the GPU upload is intentionally outside
    // this measurement and is covered by the interactive profiler instead.
    let cache: HashMap<CacheKey, Vec<u8>> = masks.into_iter().collect();
    let key = CacheKey::new(0, 1, 0, 1024, 8, 1);
    let mut hit_samples = Vec::new();
    for _ in 0..10_000 {
        let start = Instant::now();
        let found = cache.get(&key).map(Vec::as_slice);
        assert!(found.is_some());
        hit_samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }

    let mut samples = all;
    let average = samples.iter().sum::<f64>() / samples.len() as f64;
    println!(
        "recompute samples={} avg_ms={:.2} p95_ms={:.2} max_ms={:.2}",
        samples.len(),
        average,
        percentile(&mut samples, 0.95),
        samples.iter().copied().fold(0.0_f64, f64::max)
    );
    println!(
        "cache_hit samples={} p95_ms={:.4} max_ms={:.4}",
        hit_samples.len(),
        percentile(&mut hit_samples, 0.95),
        hit_samples.iter().copied().fold(0.0_f64, f64::max)
    );
}
