//! Shape simplification for quantized value layers.
//!
//! [`simplify_regions`] works on the same tightly packed RGBA8 analysis buffer
//! that [`crate::analysis::value::quantize_value_rgba`] produces. Its polarity
//! is conventional: a higher `abstraction` yields fewer, larger colour blocks,
//! while a lower `abstraction` preserves more detail.
//!
//! The implementation is a morphological mode (majority) filter whose square
//! kernel radius grows with `abstraction`, followed by a region merge for
//! connected components that are too small OR too thin. The thin-component
//! rule is important: linework-like remnants can have a large pixel area even
//! though their minor bounding-box axis is only a few pixels wide. Without it
//! a mode filter can preserve those stripes at low abstraction levels.
//!
//! RGB colours are treated as region labels while alpha is a separate,
//! per-pixel channel. The simplified RGB is written back over the original
//! alpha byte of that same pixel, so opaque, semi-transparent and fully
//! transparent pixels never change their coverage. Fully transparent pixels
//! are excluded from region voting and merging, so they cannot pull visible
//! colours across a transparent boundary or inject hidden RGB banding. All RGB
//! values in the output come from the input palette.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;

/// Cache key for one analysis result.
///
/// Every field participates in equality and hashing, so changing the source
/// slot, the source document, its page, the longest-edge tier, the
/// quantization level count or the abstraction bucket invalidates a cached
/// mask. In particular, two comparison slots never share a result merely
/// because they display the same document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// Comparison slot that owns this mask. This isolates independently
    /// adjusted slots from each other.
    pub slot_id: u8,
    /// Stable identifier of the source document (and page, when applicable).
    pub source_id: u64,
    /// Zero-based page number within a paginated document; `0` for a
    /// single-image source.
    pub page: u32,
    /// Longest-edge tier of the shared downsampled analysis buffer.
    pub max_edge: u16,
    /// Number of quantization levels, normally `2..=15`.
    pub levels: u8,
    /// Bucketed abstraction slider value, normally `0..=255`.
    pub abstraction_bucket: u8,
}

impl CacheKey {
    /// Builds a cache key from its six independent parts.
    pub const fn new(
        slot_id: u8,
        source_id: u64,
        page: u32,
        max_edge: u16,
        levels: u8,
        abstraction_bucket: u8,
    ) -> Self {
        Self {
            slot_id,
            source_id,
            page,
            max_edge,
            levels,
            abstraction_bucket,
        }
    }
}

/// Images whose shorter side is below this many pixels skip the merging
/// branch entirely. A shorter side of two or fewer pixels is the minimum
/// guard named by the specification.
///
/// Extremely wide or tall images (for example `1 x 4096` or `2 x 100000`)
/// would otherwise produce an empty kernel or divide by a zero short side.
/// They are returned unchanged, which is always a non-empty, valid buffer for
/// a non-empty input.
pub const MIN_MERGE_SHORT_SIDE: u32 = 3;

/// Images whose longer side is more than this multiple of the shorter side
/// skip the merging branch. The aspect ratio is strictly greater-than, so an
/// exact `20:1` image still uses the normal branch.
pub const MAX_MERGE_ASPECT_RATIO: u32 = 20;

/// Above this many distinct colours the quadratic-per-colour mode filter is
/// skipped and only the (palette independent) small-region merge is applied.
const MAX_MODE_PALETTE: usize = 64;

/// Label reserved for fully transparent pixels. It is not a palette index:
/// the mode filter and region merge never treat it as a visible colour.
const TRANSPARENT_LABEL: u32 = u32::MAX;

/// Returns `width * height * 4` without overflowing `usize`, or `None`.
#[inline]
fn rgba_len(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
}

/// Whether shape merging must be skipped because the image is too thin in
/// absolute terms (`short_side <= 2`) or has an extreme aspect ratio
/// (`long_side / short_side > 20`).
///
/// Both dimensions are integer pixel counts, so the ratio comparison is done
/// in `u64` without floating-point rounding or overflow.
#[inline]
fn skip_merge_for_extreme_shape(width: u32, height: u32) -> bool {
    let short_side = width.min(height);
    let long_side = width.max(height);
    short_side < MIN_MERGE_SHORT_SIDE
        || u64::from(long_side) > u64::from(short_side) * u64::from(MAX_MERGE_ASPECT_RATIO)
}

/// Simplifies a quantized RGBA8 layer into fewer, larger flat regions.
///
/// * `rgba` is a tightly packed, row-major RGBA8 buffer of `width * height`
///   pixels, as produced by
///   [`crate::analysis::value::quantize_value_rgba`].
/// * `abstraction` is clamped to `0.0..=1.0` (NaN is treated as `0.0`).
///   `0.0` returns the input unchanged. As the value grows the kernel radius
///   and the minimum region area grow, so `0.9` is coarser than `0.1`.
/// * The output has exactly `width * height * 4` bytes and its RGB values
///   come from the input RGB palette.
/// * Alpha is a separate per-pixel channel: `out[i].a == in[i].a` for every
///   pixel, including `0` and semi-transparent values. RGB is simplified
///   without compositing and then written back over that original alpha.
///   Fully transparent pixels are excluded from region voting and merging;
///   their RGB is normalised to the first transparent input colour, which
///   keeps hidden colour noise from fragmenting regions or producing bands.
/// * Zero-sized images and buffers shorter than `width * height * 4` produce
///   an empty buffer. Images whose shorter side is below
///   [`MIN_MERGE_SHORT_SIDE`] or whose long/short ratio exceeds
///   [`MAX_MERGE_ASPECT_RATIO`] skip merging and are returned unchanged, so
///   extreme aspect ratios never panic or yield an empty contour.
#[allow(dead_code)] // Used by the public library, examples and tests.
pub fn simplify_regions(rgba: &[u8], width: u32, height: u32, abstraction: f32) -> Vec<u8> {
    simplify_regions_until(rgba, width, height, abstraction, None).unwrap_or_default()
}

/// Cooperative variant used by the window's background worker. Returning
/// `None` means the request was superseded (window minimised or the slider
/// moved again) and must not replace the displayed mask.
pub fn simplify_regions_cancellable(
    rgba: &[u8],
    width: u32,
    height: u32,
    abstraction: f32,
    cancel: &AtomicBool,
) -> Option<Vec<u8>> {
    simplify_regions_until(rgba, width, height, abstraction, Some(cancel))
}

#[inline]
fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn simplify_regions_until(
    rgba: &[u8],
    width: u32,
    height: u32,
    abstraction: f32,
    cancel: Option<&AtomicBool>,
) -> Option<Vec<u8>> {
    let Some(expected) = rgba_len(width, height) else {
        return Some(Vec::new());
    };
    if expected == 0 || rgba.len() < expected {
        return Some(Vec::new());
    }
    if cancelled(cancel) {
        return None;
    }
    let input = &rgba[..expected];

    let abstraction = if abstraction.is_nan() {
        0.0
    } else {
        abstraction.clamp(0.0, 1.0)
    };
    if abstraction <= 0.0 {
        return Some(input.to_vec());
    }

    // Extreme aspect ratio guard: without a usable short side, or when the
    // ratio is too extreme for a meaningful isotropic kernel, skip merging.
    let short_side = width.min(height);
    if skip_merge_for_extreme_shape(width, height) {
        return Some(input.to_vec());
    }

    let w = width as usize;
    let h = height as usize;
    let pixel_count = w * h;

    // Opaque and semi-transparent RGB colours become palette labels in
    // deterministic first-seen order. Fully transparent pixels get a reserved
    // sentinel label instead: their hidden RGB must not enlarge the palette,
    // vote in a visible neighbourhood, or survive region merging.
    let mut color_to_label: HashMap<[u8; 3], u32> = HashMap::new();
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut labels: Vec<u32> = Vec::with_capacity(pixel_count);
    let mut transparent_rgb: Option<[u8; 3]> = None;
    for (index, pixel) in input.chunks_exact(4).enumerate() {
        if index % 4096 == 0 && cancelled(cancel) {
            return None;
        }
        let rgb = [pixel[0], pixel[1], pixel[2]];
        if pixel[3] == 0 {
            transparent_rgb.get_or_insert(rgb);
            labels.push(TRANSPARENT_LABEL);
            continue;
        }
        let label = *color_to_label.entry(rgb).or_insert_with(|| {
            let id = palette.len() as u32;
            palette.push(rgb);
            id
        });
        labels.push(label);
    }

    // Larger abstraction -> larger square kernel. The radius is relative to
    // the shorter side so the same slider value behaves similarly on every
    // downsampled buffer size.
    let short = short_side as f32;
    let max_radius = (short_side / 8).max(1) as f32;
    // On a real analysis buffer (>= 512px) keep a modest smoothing floor even
    // at the low end of the slider. The floor leaves fewer thin hairline
    // spurs attached to large regions, while the slope still preserves the
    // conventional polarity: every increase of abstraction grows the kernel.
    // Tiny buffers used by unit tests keep the pure abstraction mapping.
    let radius_factor = if short_side >= 512 {
        0.25 + 0.75 * abstraction
    } else {
        abstraction
    };
    let radius = ((radius_factor * max_radius).round() as usize)
        .max(1)
        .min(short_side as usize);

    let mode_filtered = if palette.len() <= MAX_MODE_PALETTE {
        Some(mode_filter(&labels, palette.len(), w, h, radius, cancel)?)
    } else {
        None
    };
    if cancelled(cancel) {
        return None;
    }
    let labels: &[u32] = mode_filtered.as_deref().unwrap_or(&labels);

    // Regions smaller than this area are merged into their strongest
    // neighbour. The threshold grows quadratically with the shorter side and
    // linearly with abstraction.
    let min_area = (abstraction * short * short / 400.0).round() as usize;
    // Thin linework/aliasing remnants may have a large area (a long 4px-wide
    // stripe easily exceeds the area threshold), so a second criterion looks
    // at the minor axis of each component's bounding box. At most `short/128`
    // pixels (8px on a 1024px buffer) is treated as a removable sliver.
    let thin_limit = (short_side as f32 / 128.0).round().max(2.0) as usize;
    let merged = merge_small_regions(labels, w, h, min_area, thin_limit, cancel)?;

    let mut out = vec![0u8; expected];
    for (index, ((dst, &label), source)) in out
        .chunks_exact_mut(4)
        .zip(merged.iter())
        .zip(input.chunks_exact(4))
        .enumerate()
    {
        if index % 4096 == 0 && cancelled(cancel) {
            return None;
        }
        // A fully transparent pixel always keeps its transparent coverage and
        // the single canonical transparent RGB. Visible pixels can only carry
        // a visible palette label: TRANSPARENT_LABEL is never a merge target,
        // and the source RGB fallback keeps this guarantee defensive.
        let rgb = if source[3] == 0 {
            transparent_rgb.unwrap_or([0, 0, 0])
        } else {
            palette
                .get(label as usize)
                .copied()
                .unwrap_or([source[0], source[1], source[2]])
        };
        let [red, green, blue] = rgb;
        dst.copy_from_slice(&[red, green, blue, source[3]]);
    }
    Some(out)
}

/// Morphological mode filter over a `(2 * radius + 1)` square kernel.
///
/// Every pixel is replaced by the most frequent visible label inside its
/// clipped kernel window. Fully transparent pixels have [`TRANSPARENT_LABEL`],
/// which is outside `0..palette_len` and therefore never votes; their output
/// RGB is replaced with their canonical transparent colour later. For at most
/// [`MAX_MODE_PALETTE`] labels the window counts are computed from one integral
/// image per label, so the cost is independent of the kernel radius. Ties keep
/// the label with the lowest palette index so the result is deterministic.
fn mode_filter(
    labels: &[u32],
    palette_len: usize,
    width: usize,
    height: usize,
    radius: usize,
    cancel: Option<&AtomicBool>,
) -> Option<Vec<u32>> {
    let stride = width + 1;
    let mut prefix = vec![0u32; stride * (height + 1)];
    let mut best_count = vec![0u32; width * height];
    let mut out = labels.to_vec();

    for color in 0..palette_len as u32 {
        if cancelled(cancel) {
            return None;
        }
        // Integral image (prefix sum) of pixels carrying `color`.
        for y in 0..height {
            if y % 16 == 0 && cancelled(cancel) {
                return None;
            }
            let mut row_sum = 0u32;
            let row = y * width;
            let current = (y + 1) * stride;
            let previous = y * stride;
            for x in 0..width {
                if labels[row + x] == color {
                    row_sum += 1;
                }
                prefix[current + x + 1] = prefix[previous + x + 1] + row_sum;
            }
        }

        // The counting pass is independent per row: each row writes only its
        // own `best_count` and `out` slice, so the most expensive part of the
        // mode filter can use the rayon pool without changing tie-breaking.
        best_count
            .par_chunks_mut(width)
            .zip(out.par_chunks_mut(width))
            .enumerate()
            .try_for_each(|(y, (best_row, out_row))| {
                if y % 16 == 0 && cancelled(cancel) {
                    return Err(());
                }
                let y0 = y.saturating_sub(radius);
                let y1 = (y + radius + 1).min(height);
                let top = y0 * stride;
                let bottom = y1 * stride;
                for x in 0..width {
                    if x % 4096 == 0 && cancelled(cancel) {
                        return Err(());
                    }
                    let x0 = x.saturating_sub(radius);
                    let x1 = (x + radius + 1).min(width);
                    // Sum over [y0, y1) x [x0, x1).
                    let count = prefix[bottom + x1] + prefix[top + x0]
                        - prefix[top + x1]
                        - prefix[bottom + x0];
                    // Transparent pixels keep their sentinel through the mode
                    // filter as well. They must remain barriers for the later
                    // region merge, not become bridges under a visible label.
                    if count > best_row[x] && out_row[x] != TRANSPARENT_LABEL {
                        best_row[x] = count;
                        out_row[x] = color;
                    }
                }
                Ok(())
            })
            .ok()?;
    }
    Some(out)
}

/// Merges every visible 4-connected component whose area is below `min_area`,
/// or whose bounding box is thinner than `thin_limit` pixels on either axis,
/// into the neighbouring visible component with which it shares the longest
/// border. Components of [`TRANSPARENT_LABEL`] are barriers: transparent
/// pixels neither merge into visible regions nor absorb visible regions.
///
/// Regions are processed in ascending area order, and union-find keeps the
/// result stable when a chain of tiny regions points at each other.
fn merge_small_regions(
    labels: &[u32],
    width: usize,
    height: usize,
    min_area: usize,
    thin_limit: usize,
    cancel: Option<&AtomicBool>,
) -> Option<Vec<u32>> {
    let pixel_count = width * height;
    if pixel_count == 0 {
        return Some(labels.to_vec());
    }

    // 4-connected component labelling.
    let mut comp_of = vec![u32::MAX; pixel_count];
    let mut areas: Vec<usize> = Vec::new();
    let mut min_xs: Vec<usize> = Vec::new();
    let mut max_xs: Vec<usize> = Vec::new();
    let mut min_ys: Vec<usize> = Vec::new();
    let mut max_ys: Vec<usize> = Vec::new();
    let mut component_labels: Vec<u32> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for start in 0..pixel_count {
        if start % 4096 == 0 && cancelled(cancel) {
            return None;
        }
        if comp_of[start] != u32::MAX {
            continue;
        }
        let id = areas.len() as u32;
        let label = labels[start];
        let mut area = 0usize;
        let start_x = start % width;
        let start_y = start / width;
        let mut min_x = start_x;
        let mut max_x = start_x;
        let mut min_y = start_y;
        let mut max_y = start_y;
        comp_of[start] = id;
        stack.push(start);
        let mut popped = 0usize;
        while let Some(pixel) = stack.pop() {
            popped += 1;
            if popped % 4096 == 0 && cancelled(cancel) {
                return None;
            }
            area += 1;
            let x = pixel % width;
            let y = pixel / width;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            let mut visit = |neighbor: usize| {
                if comp_of[neighbor] == u32::MAX && labels[neighbor] == label {
                    comp_of[neighbor] = id;
                    stack.push(neighbor);
                }
            };
            if x > 0 {
                visit(pixel - 1);
            }
            if x + 1 < width {
                visit(pixel + 1);
            }
            if y > 0 {
                visit(pixel - width);
            }
            if y + 1 < height {
                visit(pixel + width);
            }
        }
        areas.push(area);
        min_xs.push(min_x);
        max_xs.push(max_x);
        min_ys.push(min_y);
        max_ys.push(max_y);
        component_labels.push(label);
    }
    let component_count = areas.len();
    if component_count <= 1 {
        return Some(labels.to_vec());
    }

    // Collect one entry per shared pixel edge between two different
    // components, then sort and count equal pairs.
    let mut edges: Vec<(u32, u32)> = Vec::new();
    for y in 0..height {
        if y % 16 == 0 && cancelled(cancel) {
            return None;
        }
        for x in 0..width {
            if x % 4096 == 0 && cancelled(cancel) {
                return None;
            }
            let pixel = y * width + x;
            let a = comp_of[pixel];
            let a_is_barrier = component_labels[a as usize] == TRANSPARENT_LABEL;
            if x + 1 < width {
                let b = comp_of[pixel + 1];
                if a != b && !a_is_barrier && component_labels[b as usize] != TRANSPARENT_LABEL {
                    edges.push(if a < b { (a, b) } else { (b, a) });
                }
            }
            if y + 1 < height {
                let b = comp_of[pixel + width];
                if a != b && !a_is_barrier && component_labels[b as usize] != TRANSPARENT_LABEL {
                    edges.push(if a < b { (a, b) } else { (b, a) });
                }
            }
        }
    }
    edges.sort_unstable();

    let mut best_neighbor = vec![u32::MAX; component_count];
    let mut best_boundary = vec![0usize; component_count];
    let mut i = 0;
    while i < edges.len() {
        let (a, b) = edges[i];
        let mut j = i + 1;
        while j < edges.len() && edges[j] == (a, b) {
            j += 1;
        }
        let boundary = j - i;
        let a_index = a as usize;
        let b_index = b as usize;
        if boundary > best_boundary[a_index] {
            best_boundary[a_index] = boundary;
            best_neighbor[a_index] = b;
        }
        if boundary > best_boundary[b_index] {
            best_boundary[b_index] = boundary;
            best_neighbor[b_index] = a;
        }
        i = j;
    }

    // Union-find: merge each undersized or thin region into its strongest
    // neighbour. Processing by ascending area keeps stable, deterministic
    // priority when chains of small regions point at each other.
    let mut parent: Vec<u32> = (0..component_count as u32).collect();
    let mut sizes: Vec<u64> = areas.iter().map(|&area| area as u64).collect();
    let mut order: Vec<u32> = (0..component_count as u32)
        .filter(|&id| {
            let index = id as usize;
            let box_width = max_xs[index] - min_xs[index] + 1;
            let box_height = max_ys[index] - min_ys[index] + 1;
            component_labels[index] != TRANSPARENT_LABEL
                && (areas[index] < min_area || box_width.min(box_height) <= thin_limit)
        })
        .collect();
    order.sort_unstable_by_key(|&id| (areas[id as usize], id));

    for id in order {
        if id % 256 == 0 && cancelled(cancel) {
            return None;
        }
        let root = dsu_find(&mut parent, id);
        let neighbor = best_neighbor[id as usize];
        if neighbor == u32::MAX {
            continue;
        }
        let neighbor_root = dsu_find(&mut parent, neighbor);
        if neighbor_root == root {
            continue;
        }
        let root_index = root as usize;
        let neighbor_index = neighbor_root as usize;
        let (small, large) = if sizes[root_index] < sizes[neighbor_index] {
            (root_index, neighbor_index)
        } else {
            (neighbor_index, root_index)
        };
        parent[small] = large as u32;
        sizes[large] += sizes[small];
    }

    let mut out = vec![0u32; pixel_count];
    for (pixel, &component) in comp_of.iter().enumerate() {
        if pixel % 4096 == 0 && cancelled(cancel) {
            return None;
        }
        let root = dsu_find(&mut parent, component) as usize;
        // Use the label of the *surviving root component*, not the label of
        // the first pixel visited in raster order. The latter belonged to the
        // absorbed tiny/stripe region and could recolour an entire large
        // block with the stripe value (the horizontal/vertical band artifact).
        out[pixel] = component_labels[root];
    }
    Some(out)
}

/// Finds the root of `node` with path compression.
fn dsu_find(parent: &mut [u32], mut node: u32) -> u32 {
    let mut root = node;
    while parent[root as usize] != root {
        root = parent[root as usize];
    }
    while parent[node as usize] != root {
        let next = parent[node as usize];
        parent[node as usize] = root;
        node = next;
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::value::quantize_value_rgba;
    use std::collections::HashSet;

    /// Counts 4-connected groups of identical RGBA pixels.
    fn count_regions(rgba: &[u8], width: usize, height: usize) -> usize {
        let mut visited = vec![false; width * height];
        let mut stack = Vec::new();
        let mut regions = 0;
        for start in 0..width * height {
            if visited[start] {
                continue;
            }
            regions += 1;
            visited[start] = true;
            stack.push(start);
            while let Some(pixel) = stack.pop() {
                let x = pixel % width;
                let y = pixel / width;
                let color = &rgba[pixel * 4..pixel * 4 + 4];
                let mut visit = |neighbor: usize| {
                    if !visited[neighbor] && &rgba[neighbor * 4..neighbor * 4 + 4] == color {
                        visited[neighbor] = true;
                        stack.push(neighbor);
                    }
                };
                if x > 0 {
                    visit(pixel - 1);
                }
                if x + 1 < width {
                    visit(pixel + 1);
                }
                if y > 0 {
                    visit(pixel - width);
                }
                if y + 1 < height {
                    visit(pixel + width);
                }
            }
        }
        regions
    }

    /// A noisy field of small, isolated squares: many details at low
    /// abstraction, a handful of blocks (or one) at high abstraction.
    fn detail_field(width: usize, height: usize) -> Vec<u8> {
        let mut rgba = vec![0u8; width * height * 4];
        let background = [128u8, 128, 128, 255];
        for y in 0..height {
            for x in 0..width {
                let cell = (x / 8, y / 8);
                let in_square = (x % 8) >= 2 && (x % 8) < 6 && (y % 8) >= 2 && (y % 8) < 6;
                let color = if in_square {
                    if (cell.0 + cell.1) % 2 == 0 {
                        [32u8, 32, 32, 255]
                    } else {
                        [224u8, 224, 224, 255]
                    }
                } else {
                    background
                };
                let offset = (y * width + x) * 4;
                rgba[offset..offset + 4].copy_from_slice(&color);
            }
        }
        rgba
    }

    #[test]
    fn cache_key_changes_invalidate_and_equal_keys_are_hash_equal() {
        let base = CacheKey::new(3, 7, 2, 1024, 8, 4);
        assert_eq!(
            base,
            CacheKey {
                slot_id: 3,
                source_id: 7,
                page: 2,
                max_edge: 1024,
                levels: 8,
                abstraction_bucket: 4,
            }
        );

        let variants = [
            CacheKey::new(4, 7, 2, 1024, 8, 4), // slot isolation
            CacheKey::new(3, 8, 2, 1024, 8, 4), // source identity
            CacheKey::new(3, 7, 3, 1024, 8, 4), // page
            CacheKey::new(3, 7, 2, 1280, 8, 4), // longest-edge tier
            CacheKey::new(3, 7, 2, 1024, 9, 4), // quantization levels
            CacheKey::new(3, 7, 2, 1024, 8, 5), // abstraction bucket
        ];
        for variant in variants {
            assert_ne!(base, variant, "every field must participate in equality");
        }

        let unique: HashSet<CacheKey> = std::iter::once(base)
            .chain(variants.iter().copied())
            .collect();
        assert_eq!(
            unique.len(),
            7,
            "each field change must yield a distinct key"
        );

        let mut duplicates = HashSet::new();
        duplicates.insert(base);
        duplicates.insert(CacheKey::new(3, 7, 2, 1024, 8, 4));
        assert_eq!(duplicates.len(), 1);
    }

    #[test]
    fn two_level_layers_stay_black_and_white_after_simplification() {
        let width = 32usize;
        let height = 24usize;
        let alpha_pattern = [0u8, 1, 63, 64, 127, 128, 200, 255];
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|i| {
                let gray = if (i * 7 + (i / width) * 13) % 23 < 11 {
                    32u8
                } else {
                    224u8
                };
                [gray, gray, gray, alpha_pattern[i % alpha_pattern.len()]]
            })
            .collect();

        // levels = 2 is a pure black/white RGB split; each pixel keeps its
        // original alpha through both quantization and simplification.
        let quantized = quantize_value_rgba(&rgba, 2);
        assert!(quantized
            .chunks_exact(4)
            .zip(rgba.chunks_exact(4))
            .all(|(pixel, source)| {
                pixel[3] == source[3]
                    && pixel[0] == pixel[1]
                    && pixel[1] == pixel[2]
                    && (pixel[0] == 0 || pixel[0] == 255)
            }));

        for abstraction in [0.0_f32, 0.25, 0.5, 0.9, 1.0] {
            let out = simplify_regions(&quantized, width as u32, height as u32, abstraction);
            assert_eq!(out.len(), quantized.len());
            for (pixel, source) in out.chunks_exact(4).zip(rgba.chunks_exact(4)) {
                assert_eq!(pixel[3], source[3]);
                assert_eq!(pixel[0], pixel[1]);
                assert_eq!(pixel[1], pixel[2]);
                assert!(
                    pixel[0] == 0 || pixel[0] == 255,
                    "abstraction {abstraction} produced a non-binary value {}",
                    pixel[0]
                );
            }
        }
    }

    #[test]
    fn higher_abstraction_yields_fewer_regions() {
        let width = 96usize;
        let height = 96usize;
        let input = detail_field(width, height);

        let detailed = simplify_regions(&input, width as u32, height as u32, 0.1);
        let simple = simplify_regions(&input, width as u32, height as u32, 0.9);
        assert_eq!(detailed.len(), input.len());
        assert_eq!(simple.len(), input.len());

        let detailed_regions = count_regions(&detailed, width, height);
        let simple_regions = count_regions(&simple, width, height);
        assert!(
            detailed_regions > 20,
            "0.1 should preserve many details, got {detailed_regions} regions"
        );
        assert!(
            simple_regions < detailed_regions,
            "0.9 ({simple_regions}) must have fewer regions than 0.1 ({detailed_regions})"
        );
    }

    #[test]
    fn thin_vertical_and_horizontal_remnants_are_absorbed_at_low_abstraction() {
        let width = 128usize;
        let height = 128usize;
        for vertical in [true, false] {
            let mut rgba = vec![0u8; width * height * 4];
            for y in 0..height {
                for x in 0..width {
                    // A plain mid-gray field with two-pixel-wide linework in
                    // one direction. At 5% abstraction the mode filter can
                    // keep the narrow cores alive, but they must not survive
                    // as stripes after the thin-component merge.
                    let on_line = if vertical { x % 16 < 2 } else { y % 16 < 2 };
                    let gray = if on_line { 32u8 } else { 200u8 };
                    let offset = (y * width + x) * 4;
                    rgba[offset..offset + 4].copy_from_slice(&[gray, gray, gray, 255]);
                }
            }
            let out = simplify_regions(&rgba, width as u32, height as u32, 0.05);
            let colors: HashSet<[u8; 4]> = out
                .chunks_exact(4)
                .map(|pixel| [pixel[0], pixel[1], pixel[2], pixel[3]])
                .collect();
            let bad: Vec<(usize, usize)> = out
                .chunks_exact(4)
                .enumerate()
                .filter(|(_, pixel)| pixel[0] != 200)
                .map(|(index, _)| (index % width, index / width))
                .collect();
            let bad_summary = (
                bad.len(),
                bad.iter().map(|p| p.0).min(),
                bad.iter().map(|p| p.0).max(),
                bad.iter().map(|p| p.1).min(),
                bad.iter().map(|p| p.1).max(),
            );
            assert_eq!(
                count_regions(&out, width, height),
                1,
                "thin {} stripes must collapse into the surrounding block; colors={colors:?} bad={bad_summary:?}",
                if vertical { "vertical" } else { "horizontal" },
            );
            assert!(out.chunks_exact(4).all(|pixel| pixel[0] == 200));
        }
    }

    #[test]
    fn extreme_aspect_ratios_do_not_panic_and_keep_a_valid_buffer() {
        // The guard is inclusive at a usable short side of 3 and at ratio 20,
        // and strictly rejects a short side <= 2 or a ratio above 20.
        assert!(skip_merge_for_extreme_shape(2, 40));
        assert!(!skip_merge_for_extreme_shape(3, 60));
        assert!(skip_merge_for_extreme_shape(3, 61));
        assert!(!skip_merge_for_extreme_shape(60, 3));
        assert!(skip_merge_for_extreme_shape(61, 3));
        assert!(!skip_merge_for_extreme_shape(4, 80));
        assert!(skip_merge_for_extreme_shape(4, 81));

        let cases: [(u32, u32); 14] = [
            (1, 4096),
            (4096, 1),
            (2, 100_000),
            (100_000, 2),
            (3, 61),
            (61, 3),
            (4, 81),
            (81, 4),
            (3, 60),
            (60, 3),
            (4, 80),
            (80, 4),
            (3, 3),
            (4, 4),
        ];
        for (width, height) in cases {
            let len = width as usize * height as usize * 4;
            let mut rgba = vec![0u8; len];
            for (i, pixel) in rgba.chunks_exact_mut(4).enumerate() {
                let value = if i % 2 == 0 { 0 } else { 255 };
                let alpha = match i % 4 {
                    0 => 0,
                    1 => 63,
                    2 => 128,
                    _ => 255,
                };
                pixel.copy_from_slice(&[value, value, value, alpha]);
            }
            for abstraction in [0.0_f32, 0.1, 0.5, 0.9, 1.0] {
                let out = simplify_regions(&rgba, width, height, abstraction);
                assert_eq!(out.len(), len, "{width}x{height} at {abstraction}");
                assert!(
                    out.chunks_exact(4)
                        .zip(rgba.chunks_exact(4))
                        .all(|(result, source)| result[3] == source[3]),
                    "{width}x{height} at {abstraction} must keep every alpha byte"
                );
            }
            if skip_merge_for_extreme_shape(width, height) {
                assert_eq!(
                    simplify_regions(&rgba, width, height, 1.0),
                    rgba,
                    "{width}x{height} must skip the merge branch unchanged"
                );
            }
        }

        // Zero dimensions return early instead of entering the merge branch.
        for (width, height) in [(0, 0), (0, 32), (32, 0)] {
            assert!(simplify_regions(&[], width, height, 0.5).is_empty());
        }
        // Malformed buffers must not panic either.
        assert!(simplify_regions(&[0, 0, 0, 255], 10, 10, 0.5).is_empty());
    }

    #[test]
    fn zero_abstraction_returns_the_input_unchanged() {
        let width = 32usize;
        let height = 24usize;
        let input = detail_field(width, height);
        assert_eq!(
            simplify_regions(&input, width as u32, height as u32, 0.0),
            input
        );
        // Out-of-range and NaN abstraction values are clamped, never panic.
        assert_eq!(
            simplify_regions(&input, width as u32, height as u32, -2.0),
            input
        );
        assert_eq!(
            simplify_regions(&input, width as u32, height as u32, f32::NAN),
            input
        );
        let _ = simplify_regions(&input, width as u32, height as u32, 9.0);
    }

    #[test]
    fn a_cancelled_simplification_returns_none_and_never_a_partial_mask() {
        let width = 48usize;
        let height = 48usize;
        let input = detail_field(width, height);
        let cancel = AtomicBool::new(true);
        assert!(
            simplify_regions_cancellable(&input, width as u32, height as u32, 0.5, &cancel)
                .is_none()
        );
        cancel.store(false, Ordering::Relaxed);
        assert_eq!(
            simplify_regions_cancellable(&input, width as u32, height as u32, 0.5, &cancel),
            Some(simplify_regions(&input, width as u32, height as u32, 0.5))
        );
    }

    #[test]
    fn simplification_only_uses_input_colours_and_preserves_alpha() {
        let width = 40usize;
        let height = 30usize;
        let palette_rgb = [[10u8, 20, 30], [200u8, 150, 100], [250u8, 250, 250]];
        let mut input = vec![0u8; width * height * 4];
        let mut present_rgb = HashSet::new();
        for y in 0..height {
            for x in 0..width {
                let rgb = if (x / 5 + y / 5) % 5 == 0 {
                    palette_rgb[1]
                } else if (x * 3 + y) % 7 == 0 {
                    palette_rgb[2]
                } else {
                    palette_rgb[0]
                };
                let alpha = match (x + y * 3) % 6 {
                    0 => 0,
                    1 => 1,
                    2 => 64,
                    3 => 127,
                    4 => 200,
                    _ => 255,
                };
                present_rgb.insert(rgb);
                let offset = (y * width + x) * 4;
                input[offset..offset + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
            }
        }

        for abstraction in [0.1_f32, 0.5, 0.9, 1.0] {
            let out = simplify_regions(&input, width as u32, height as u32, abstraction);
            assert_eq!(out.len(), input.len());
            for (pixel, source) in out.chunks_exact(4).zip(input.chunks_exact(4)) {
                let rgb = [pixel[0], pixel[1], pixel[2]];
                assert!(present_rgb.contains(&rgb), "unexpected RGB {rgb:?}");
                assert_eq!(
                    pixel[3], source[3],
                    "abstraction {abstraction} changed a pixel's alpha"
                );
            }
        }
    }

    #[test]
    fn fully_transparent_pixels_keep_alpha_zero_and_share_one_hidden_rgb() {
        let width = 96usize;
        let height = 64usize;
        let mut input = vec![0u8; width * height * 4];
        let mut expected_transparent_rgb = None;
        for y in 0..height {
            for x in 0..width {
                let offset = (y * width + x) * 4;
                let pixel = if x < width / 2 {
                    // Hidden red/green/blue stripes under alpha zero must not
                    // survive as palette fragmentation or visible bands.
                    let rgb = match (x + y / 3) % 3 {
                        0 => [255, 0, 0],
                        1 => [0, 255, 0],
                        _ => [0, 0, 255],
                    };
                    let _ = expected_transparent_rgb.get_or_insert(rgb);
                    [rgb[0], rgb[1], rgb[2], 0]
                } else {
                    // A visible checker of opaque black/white plus a
                    // semi-transparent gray row.
                    let value = if (x / 4 + y / 4) % 2 == 0 { 0 } else { 255 };
                    let alpha = if y < 8 { 128 } else { 255 };
                    [value, value, value, alpha]
                };
                input[offset..offset + 4].copy_from_slice(&pixel);
            }
        }

        for abstraction in [0.05_f32, 0.5, 1.0] {
            let out = simplify_regions(&input, width as u32, height as u32, abstraction);
            assert_eq!(out.len(), input.len());
            for (index, (pixel, source)) in
                out.chunks_exact(4).zip(input.chunks_exact(4)).enumerate()
            {
                assert_eq!(
                    pixel[3], source[3],
                    "pixel {index}, abstraction {abstraction}: alpha changed"
                );
                if source[3] == 0 {
                    assert_eq!(
                        [pixel[0], pixel[1], pixel[2]],
                        expected_transparent_rgb.unwrap(),
                        "the transparent region must have one uniform hidden RGB"
                    );
                } else {
                    assert_eq!(pixel[0], pixel[1]);
                    assert_eq!(pixel[1], pixel[2]);
                    assert!(pixel[0] == 0 || pixel[0] == 255);
                }
            }
        }
    }
}
