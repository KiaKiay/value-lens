#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Value Lens desktop entry point.
//!
//! The binary owns the single-main-document application state, the cache and
//! the background analysis worker. Window bootstrap and widgets live in
//! `app`, while file decoding and pixel analysis are shared with the library.

mod analysis;
mod app;
mod io;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use analysis::simplify::{simplify_regions_cancellable, CacheKey};
use analysis::value::{
    downsample_max_edge, quantize_value_rgba_cancellable, DEFAULT_ANALYSIS_EDGE, MAX_LEVELS,
    MIN_LEVELS,
};
use eframe::egui;
use io::decode::{PdfPageRef, RgbaBuffer};

/// Number of buckets used to quantise the continuous abstraction slider. The
/// bucket, never the unquantised float, is both part of [`CacheKey`] and the
/// value fed to the simplifier, so a cached mask always matches its key.
pub const ABSTRACTION_BUCKETS: u8 = 63;
/// Maximum number of analysis masks kept in memory.
pub const CACHE_MAX_ENTRIES: usize = 6;
/// Byte budget for cached masks. An analysis mask is at most 1280x1280 RGBA
/// (6.55 MB), so this caps the cache at roughly 32 MB while still keeping a
/// handful of recently visited slider positions for instant recall.
pub const CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// One loaded document in the lightweight switching list.
#[derive(Debug, Clone)]
pub struct DocItem {
    /// Stable identity of the source file (including its modification stamp).
    pub source_id: u64,
    /// File name shown in the switching list and notice banners.
    pub display_name: String,
    /// Full-resolution decoded image used for the original view.
    pub image: RgbaBuffer,
    /// Shared, aspect-preserving analysis buffer (longest edge at most 1024).
    pub analysis: RgbaBuffer,
    /// Longest-edge tier of `analysis`, stored directly in [`CacheKey`].
    pub max_edge: u16,
    /// Present only when this item is one rasterised page of a PDF.
    pub pdf: Option<PdfPageRef>,
}

impl DocItem {
    /// Builds a document and its single shared analysis buffer.
    pub fn new(source_id: u64, display_name: impl Into<String>, image: RgbaBuffer) -> Self {
        let analysis = downsample_max_edge(&image, DEFAULT_ANALYSIS_EDGE);
        let max_edge = analysis.width.max(analysis.height).min(u32::from(u16::MAX)) as u16;
        Self {
            source_id,
            display_name: display_name.into(),
            image,
            analysis,
            max_edge,
            pdf: None,
        }
    }

    /// Builds one PDF page item. The page number is carried explicitly in
    /// [`CacheKey::page`] and is also kept unique in `source_id`.
    pub fn pdf_page(mut self, pdf: PdfPageRef) -> Self {
        self.pdf = Some(pdf);
        self
    }
}

/// How the analysed value layer is compared with the original.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayMode {
    /// Replace the original in place with the quantised/simplified result.
    #[default]
    InPlace,
    /// Keep the original visible and blend the analysed layer over it.
    Mask,
}

/// Bounded, allocation-light timing history shown in the floating panel.
///
/// The first value is always the latest recompute / cache-hit duration. The
/// fixed-capacity queues are used to compute P95 without retaining unbounded
/// data while the user drags a slider.
#[derive(Debug, Clone)]
pub struct PerformanceStats {
    pub last_recompute_ms: Option<f32>,
    pub last_cache_hit_ms: Option<f32>,
    pub recompute_count: u64,
    pub cache_hit_count: u64,
    recompute_samples: VecDeque<f32>,
    cache_hit_samples: VecDeque<f32>,
}

impl Default for PerformanceStats {
    fn default() -> Self {
        Self {
            last_recompute_ms: None,
            last_cache_hit_ms: None,
            recompute_count: 0,
            cache_hit_count: 0,
            recompute_samples: VecDeque::with_capacity(256),
            cache_hit_samples: VecDeque::with_capacity(256),
        }
    }
}

impl PerformanceStats {
    const SAMPLE_CAPACITY: usize = 256;

    fn push_sample(queue: &mut VecDeque<f32>, value: f32) {
        if queue.len() == Self::SAMPLE_CAPACITY {
            queue.pop_front();
        }
        queue.push_back(value);
    }

    fn percentile(queue: &VecDeque<f32>, percentile: f32) -> Option<f32> {
        if queue.is_empty() {
            return None;
        }
        let mut sorted: Vec<f32> = queue.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        // Nearest-rank percentile: P95 of 1..=100 is 95, not 96.
        let rank = ((sorted.len() as f32 * percentile).ceil() as usize).saturating_sub(1);
        Some(sorted[rank.min(sorted.len() - 1)])
    }

    pub fn record_recompute(&mut self, elapsed: Duration) {
        let millis = elapsed.as_secs_f32() * 1000.0;
        self.last_recompute_ms = Some(millis);
        self.recompute_count = self.recompute_count.saturating_add(1);
        Self::push_sample(&mut self.recompute_samples, millis);
    }

    pub fn record_cache_hit(&mut self, elapsed: Duration) {
        let millis = elapsed.as_secs_f32() * 1000.0;
        self.last_cache_hit_ms = Some(millis);
        self.cache_hit_count = self.cache_hit_count.saturating_add(1);
        Self::push_sample(&mut self.cache_hit_samples, millis);
    }

    pub fn recompute_p95_ms(&self) -> Option<f32> {
        Self::percentile(&self.recompute_samples, 0.95)
    }

    pub fn cache_hit_p95_ms(&self) -> Option<f32> {
        Self::percentile(&self.cache_hit_samples, 0.95)
    }
}

/// Hard upper bound of side-by-side comparison slots.
///
/// The default view is a single main image; the user has to enable compare
/// mode manually before a grid of at most this many slots is shown.
pub const MAX_COMPARE_SLOTS: usize = 5;
/// Quantisation levels of a freshly opened slot.
pub const DEFAULT_LEVELS: u8 = 8;
/// Shape-abstraction value of a freshly opened slot.
pub const DEFAULT_ABSTRACTION: f32 = 0.35;

/// State of one comparison slot.
///
/// Every slot keeps its own quantisation levels, shape abstraction and overlay
/// mode, so adjusting one slot never mutates another. `slot_id` is the stable
/// identity written into [`CacheKey::slot_id`]; `doc_idx` points into
/// [`AppState::items`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompareSlot {
    pub slot_id: u8,
    pub doc_idx: usize,
    pub levels: u8,
    pub abstraction: f32,
    pub overlay_mode: OverlayMode,
}

impl CompareSlot {
    /// A new slot with the default parameters of the single main view.
    pub fn new(slot_id: u8, doc_idx: usize) -> Self {
        Self {
            slot_id,
            doc_idx,
            levels: DEFAULT_LEVELS,
            abstraction: DEFAULT_ABSTRACTION,
            overlay_mode: OverlayMode::InPlace,
        }
    }
}

/// Application state shared by the window and overlay code.
///
/// `slots` is empty only before the first document arrives or after every
/// slot has been closed. `focused_slot` is an index into `slots`; `active_idx`
/// is the index into `items` of the document shown by the focused slot and is
/// kept in sync by every mutating method below.
#[derive(Debug)]
pub struct AppState {
    pub items: Vec<DocItem>,
    pub active_idx: usize,
    pub compare_mode: bool,
    pub slots: Vec<CompareSlot>,
    pub focused_slot: usize,
    pub cache: HashMap<CacheKey, Vec<u8>>,
    /// Access/insertion order for the bounded mask cache.
    cache_order: VecDeque<CacheKey>,
    cache_bytes: usize,
    /// Next candidate for a stable `slot_id`; ids are never reused by a live slot.
    next_slot_id: u8,
    /// Built-in timing marks for recomputation and cache hits.
    pub perf: PerformanceStats,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            active_idx: 0,
            compare_mode: false,
            slots: Vec::new(),
            focused_slot: 0,
            cache: HashMap::new(),
            cache_order: VecDeque::with_capacity(CACHE_MAX_ENTRIES),
            cache_bytes: 0,
            next_slot_id: 1,
            perf: PerformanceStats::default(),
        }
    }
}

impl AppState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The focused slot, or `None` before the first import / after all slots
    /// were closed.
    pub fn focused_slot(&self) -> Option<&CompareSlot> {
        self.slots.get(self.focused_slot)
    }

    /// Mutable access to the focused slot for the parameter controls.
    pub fn focused_slot_mut(&mut self) -> Option<&mut CompareSlot> {
        self.slots.get_mut(self.focused_slot)
    }

    /// The document shown by the focused slot, or `None` before the first
    /// successful import.
    pub fn active_item(&self) -> Option<&DocItem> {
        self.focused_slot()
            .and_then(|slot| self.items.get(slot.doc_idx))
    }

    /// Indices of the slots the current view actually displays.
    ///
    /// The default single-main view never draws a second slot. Compare mode
    /// is the only layout that shows all live slots side by side.
    pub fn visible_slot_indices(&self) -> Vec<usize> {
        if self.compare_mode {
            (0..self.slots.len()).collect()
        } else if self.focused_slot < self.slots.len() {
            vec![self.focused_slot]
        } else {
            Vec::new()
        }
    }

    /// Complete cache key of the slot at `index`, if its document is loaded.
    pub fn key_for_slot(&self, index: usize) -> Option<CacheKey> {
        let slot = self.slots.get(index)?;
        let item = self.items.get(slot.doc_idx)?;
        Some(cache_key_for(item, slot))
    }

    /// Keys that the current layout is displaying. The cached masks behind
    /// these keys are kept when the bounded cache has to evict an entry, so
    /// dragging in one tile cannot make another visible tile recompute in a
    /// loop.
    fn protected_display_keys(&self) -> Vec<CacheKey> {
        self.visible_slot_indices()
            .into_iter()
            .filter_map(|index| self.key_for_slot(index))
            .collect()
    }

    /// Allocates a slot id that no live slot currently uses.
    fn allocate_slot_id(&mut self) -> u8 {
        for _ in 0..=u8::MAX {
            let candidate = self.next_slot_id.max(1);
            self.next_slot_id = if candidate == u8::MAX {
                1
            } else {
                candidate + 1
            };
            if self.slots.iter().all(|slot| slot.slot_id != candidate) {
                return candidate;
            }
        }
        // At most five slots exist, so the loop above always finds a free id.
        1
    }

    /// Appends a slot for `doc_idx` at the end and focuses it. Used only for
    /// the first document and while the grid is below its hard limit.
    fn push_slot_for(&mut self, doc_idx: usize) -> usize {
        let slot_id = self.allocate_slot_id();
        self.slots.push(CompareSlot::new(slot_id, doc_idx));
        self.focused_slot = self.slots.len() - 1;
        self.active_idx = doc_idx;
        self.focused_slot
    }

    /// Points the focused slot at another already decoded document.
    ///
    /// Masks cached under this slot's old `slot_id` are purged immediately:
    /// changing the source document invalidates everything the slot owned.
    pub fn assign_focused_document(&mut self, doc_idx: usize) -> bool {
        if doc_idx >= self.items.len() {
            return false;
        }
        if self.slots.is_empty() {
            self.push_slot_for(doc_idx);
            return true;
        }
        if self.focused_slot >= self.slots.len() {
            self.focused_slot = self.slots.len() - 1;
        }
        let slot_id = self.slots[self.focused_slot].slot_id;
        self.slots[self.focused_slot].doc_idx = doc_idx;
        self.purge_slot_cache(slot_id);
        self.active_idx = doc_idx;
        true
    }

    /// Adds a freshly decoded document (dropped file, dialog import or page 1
    /// of a PDF) and returns its index in `items`.
    ///
    /// * Default single view: the one main slot switches to the new document.
    /// * Compare mode below the limit of five: the document gets its own new
    ///   slot with independent default parameters.
    /// * Compare mode with five slots already open: the focused slot switches
    ///   to the new document and its old cache entries are reclaimed.
    pub fn import_document(&mut self, item: DocItem) -> usize {
        let doc_idx = self.items.len();
        self.items.push(item);
        if self.slots.is_empty() {
            self.push_slot_for(doc_idx);
        } else if self.compare_mode && self.slots.len() < MAX_COMPARE_SLOTS {
            let slot_id = self.allocate_slot_id();
            self.slots.push(CompareSlot::new(slot_id, doc_idx));
            self.focused_slot = self.slots.len() - 1;
            self.active_idx = doc_idx;
        } else {
            self.assign_focused_document(doc_idx);
        }
        doc_idx
    }

    /// Adds a document that continues the focused slot's current work, such as
    /// the next page of a PDF. Unlike a new drop it never opens a new slot.
    pub fn replace_focused_document(&mut self, item: DocItem) -> usize {
        let doc_idx = self.items.len();
        self.items.push(item);
        if self.slots.is_empty() {
            self.push_slot_for(doc_idx);
        } else {
            self.assign_focused_document(doc_idx);
        }
        doc_idx
    }

    /// Shows an already imported document in the focused slot.
    pub fn focus_document(&mut self, doc_idx: usize) -> bool {
        if doc_idx >= self.items.len() {
            return false;
        }
        if self.slots.is_empty() {
            self.push_slot_for(doc_idx);
            return true;
        }
        self.assign_focused_document(doc_idx)
    }

    /// Moves focus to the slot at `index` (the compare grid's clicked cell).
    pub fn focus_slot(&mut self, index: usize) -> bool {
        let Some(slot) = self.slots.get(index) else {
            return false;
        };
        self.focused_slot = index;
        self.active_idx = slot.doc_idx;
        true
    }

    /// Manual comparison-mode switch.
    ///
    /// Enabling keeps the main slot and lets callers add up to five slots with
    /// [`AppState::add_compare_slot`]. Disabling collapses the grid back to
    /// the focused slot as the single main view and immediately reclaims the
    /// cache entries owned by every other slot id.
    pub fn set_compare_mode(&mut self, enabled: bool) {
        if self.compare_mode == enabled {
            return;
        }
        if enabled {
            self.compare_mode = true;
            if self.slots.is_empty() && !self.items.is_empty() {
                let doc_idx = self.active_idx.min(self.items.len() - 1);
                self.push_slot_for(doc_idx);
            }
            return;
        }

        self.compare_mode = false;
        if self.slots.is_empty() {
            return;
        }
        let keep_index = self.focused_slot.min(self.slots.len() - 1);
        let keep = self.slots[keep_index].clone();
        let kept_id = keep.slot_id;
        let removed_ids: Vec<u8> = self
            .slots
            .iter()
            .filter(|slot| slot.slot_id != kept_id)
            .map(|slot| slot.slot_id)
            .collect();
        for slot_id in removed_ids {
            self.purge_slot_cache(slot_id);
        }
        self.slots.clear();
        self.slots.push(keep);
        self.focused_slot = 0;
        self.active_idx = self.slots[0].doc_idx;
    }

    /// Adds one more side-by-side slot while compare mode is on.
    ///
    /// Returns the new slot's index, or `None` when compare mode is off, no
    /// document is loaded or the hard limit of [`MAX_COMPARE_SLOTS`] has been
    /// reached. With `doc_idx == None` the first document not already shown in
    /// a slot is chosen (falling back to the focused document).
    pub fn add_compare_slot(&mut self, doc_idx: Option<usize>) -> Option<usize> {
        if !self.compare_mode || self.slots.len() >= MAX_COMPARE_SLOTS || self.items.is_empty() {
            return None;
        }
        let doc_idx = match doc_idx {
            Some(index) if index < self.items.len() => index,
            _ => (0..self.items.len())
                .find(|index| self.slots.iter().all(|slot| slot.doc_idx != *index))
                .unwrap_or(self.active_idx.min(self.items.len() - 1)),
        };
        let slot_id = self.allocate_slot_id();
        self.slots.push(CompareSlot::new(slot_id, doc_idx));
        self.focused_slot = self.slots.len() - 1;
        self.active_idx = doc_idx;
        Some(self.focused_slot)
    }

    /// Closes/removes the slot at `index`.
    ///
    /// Every cache entry whose [`CacheKey::slot_id`] belongs to the removed
    /// slot is dropped immediately, together with its byte accounting. No
    /// other slot's cache is touched. Focus moves to the nearest remaining
    /// slot; the decoded document list is kept for the previous/next controls.
    pub fn remove_slot(&mut self, index: usize) -> bool {
        if index >= self.slots.len() {
            return false;
        }
        let removed = self.slots.remove(index);
        self.purge_slot_cache(removed.slot_id);
        if self.slots.is_empty() {
            self.focused_slot = 0;
            self.active_idx = 0;
        } else {
            if index < self.focused_slot {
                self.focused_slot -= 1;
            } else if index == self.focused_slot {
                self.focused_slot = self.focused_slot.min(self.slots.len() - 1);
            }
            self.active_idx = self.slots[self.focused_slot].doc_idx;
        }
        true
    }

    /// Removes every cached mask owned by `slot_id` and returns how many
    /// entries were reclaimed. `cache_bytes` is recomputed from the survivors.
    pub fn purge_slot_cache(&mut self, slot_id: u8) -> usize {
        let before = self.cache.len();
        self.cache.retain(|key, _| key.slot_id != slot_id);
        let cache = &self.cache;
        self.cache_order.retain(|key| cache.contains_key(key));
        self.cache_bytes = self.cache.values().map(Vec::len).sum();
        before - self.cache.len()
    }

    /// Cache key for the focused slot's document and parameters.
    pub fn current_key(&self) -> Option<CacheKey> {
        let slot = self.focused_slot()?;
        let item = self.items.get(slot.doc_idx)?;
        Some(cache_key_for(item, slot))
    }

    /// Whether the exact current key is present; callers still index the map
    /// with that same key, never with an older key.
    pub fn current_mask_is_cached(&self) -> bool {
        self.current_key()
            .is_some_and(|key| self.cache.contains_key(&key))
    }

    /// Inserts a freshly computed mask under its complete key and evicts the
    /// oldest entries to keep both the entry count and byte budget bounded.
    /// Every key currently displayed by the layout (all grid tiles in compare
    /// mode) is protected. Entries for older parameters of those same slots
    /// remain evictable, so dragging still cannot grow the cache unboundedly.
    pub fn cache_insert(&mut self, key: CacheKey, mask: Vec<u8>) {
        let mask_len = mask.len();
        if let Some(previous) = self.cache.insert(key, mask) {
            self.cache_bytes = self.cache_bytes.saturating_sub(previous.len());
        }
        self.cache_bytes = self.cache_bytes.saturating_add(mask_len);
        self.cache_order.retain(|existing| *existing != key);
        self.cache_order.push_back(key);

        let protected = self.protected_display_keys();
        while self.cache.len() > 1
            && (self.cache_order.len() > CACHE_MAX_ENTRIES || self.cache_bytes > CACHE_MAX_BYTES)
        {
            let Some(victim) = self
                .cache_order
                .iter()
                .copied()
                .find(|candidate| !protected.contains(candidate))
            else {
                break;
            };
            self.cache_order.retain(|candidate| *candidate != victim);
            if let Some(removed) = self.cache.remove(&victim) {
                self.cache_bytes = self.cache_bytes.saturating_sub(removed.len());
            }
        }
    }

    /// Drops decoded images, analysis buffers, every slot, cached masks and
    /// timing history. Called when the window is about to close.
    pub fn clear_memory(&mut self) {
        self.cache.clear();
        self.cache_order.clear();
        self.cache_bytes = 0;
        self.items.clear();
        self.slots.clear();
        self.compare_mode = false;
        self.focused_slot = 0;
        self.active_idx = 0;
        self.next_slot_id = 1;
        self.perf = PerformanceStats::default();
    }
}

/// Quantises the continuous abstraction slider into a stable cache bucket.
pub fn abstraction_bucket(abstraction: f32) -> u8 {
    let abstraction = if abstraction.is_nan() {
        0.0
    } else {
        abstraction.clamp(0.0, 1.0)
    };
    ((abstraction * f32::from(ABSTRACTION_BUCKETS)).round() as u8).min(ABSTRACTION_BUCKETS)
}

/// The exact abstraction value belonging to a cache bucket.
pub fn abstraction_for_bucket(bucket: u8) -> f32 {
    f32::from(bucket.min(ABSTRACTION_BUCKETS)) / f32::from(ABSTRACTION_BUCKETS)
}

/// Builds the complete cache key for one document and one comparison slot.
///
/// All six dimensions are part of the key: the slot identity, the document,
/// the PDF page, the analysis-buffer edge tier, the clamped quantisation
/// levels and the bucketed abstraction. Only an exact key match may reuse a
/// mask, which is what keeps independently adjusted slots isolated.
pub fn cache_key_for(item: &DocItem, slot: &CompareSlot) -> CacheKey {
    CacheKey::new(
        slot.slot_id,
        item.source_id,
        item.pdf.as_ref().map_or(0, |pdf| pdf.page_index),
        item.max_edge,
        slot.levels.clamp(MIN_LEVELS, MAX_LEVELS),
        abstraction_bucket(slot.abstraction),
    )
}

/// Deterministic FNV-1a identity for a dropped file.
///
/// The path plus length and modification time make a re-import after an
/// on-disk edit a new cache identity, while an unchanged file keeps its id.
pub fn source_id_for_path(path: &Path) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    fn mix(hash: &mut u64, bytes: &[u8]) {
        for &byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(FNV_PRIME);
        }
    }

    let mut hash = FNV_OFFSET;
    mix(&mut hash, path.to_string_lossy().as_bytes());
    if let Ok(metadata) = std::fs::metadata(path) {
        mix(&mut hash, &metadata.len().to_le_bytes());
        if let Ok(modified) = metadata.modified() {
            let stamp = modified
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            mix(&mut hash, &stamp.to_le_bytes());
        }
    }
    hash
}

/// Deterministic cache identity for one PDF page. The page index is mixed
/// into the same path/length/modification hash used for images, so every
/// page has a distinct `source_id` and a re-import after a file change gets a
/// fresh identity as well.
pub fn source_id_for_pdf_page(path: &Path, page_index: u32) -> u64 {
    let mut hash = source_id_for_path(path);
    for &byte in b"pdf-page" {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for &byte in &page_index.to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[derive(Debug)]
struct AnalysisInput {
    key: CacheKey,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    levels: u8,
    abstraction: f32,
}

#[derive(Debug)]
struct AnalysisResult {
    key: CacheKey,
    rgba: Vec<u8>,
    elapsed: Duration,
}

#[derive(Debug)]
struct AnalysisJob {
    key: CacheKey,
    receiver: Receiver<AnalysisResult>,
    cancel: Arc<AtomicBool>,
}

/// Owns the one background analysis job and at most one queued next request.
///
/// The runtime drives every slot the layout shows: the focused tile first,
/// then the other visible tiles. A result is addressed by its full
/// [`CacheKey`] and is placed in the cache only when the worker finishes. A
/// cached mask is read by a tile only for that tile's exact key, so a mask for
/// an older document, level count, abstraction bucket or another `slot_id` is
/// never displayed there.
#[derive(Debug, Default)]
pub struct AnalysisRuntime {
    in_flight: Option<AnalysisJob>,
    queued: Option<AnalysisInput>,
    /// Visible keys whose initial cache lookup / completed recompute has
    /// already been accounted in [`PerformanceStats`]. This keeps a cached
    /// tile from being counted again on every repaint.
    observed_keys: HashSet<CacheKey>,
}

impl AnalysisRuntime {
    /// True while an analysis is running or waiting for the worker slot.
    pub fn is_pending(&self) -> bool {
        self.in_flight.is_some() || self.queued.is_some()
    }

    /// Cancels the in-flight job and drops any queued request. The worker is
    /// cooperative and checks the flag inside quantization and simplification.
    /// Dropping the receiver also guarantees a late result cannot enter the
    /// cache. Called when the window is minimised or hidden.
    pub fn pause(&mut self) {
        if let Some(job) = self.in_flight.take() {
            job.cancel.store(true, Ordering::Release);
            drop(job.receiver);
        }
        self.queued = None;
        self.observed_keys.clear();
    }

    /// Cancels and forgets all work owned by one slot id.
    ///
    /// Called when a slot is closed/removed or when its document changes, so
    /// a late result can never put a mask back into the cache after the slot's
    /// entries were reclaimed.
    pub fn discard_slot(&mut self, slot_id: u8) {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|job| job.key.slot_id == slot_id)
        {
            if let Some(job) = self.in_flight.take() {
                job.cancel.store(true, Ordering::Release);
                drop(job.receiver);
            }
        }
        if self
            .queued
            .as_ref()
            .is_some_and(|queued| queued.key.slot_id == slot_id)
        {
            self.queued = None;
        }
        self.observed_keys.retain(|key| key.slot_id != slot_id);
    }

    /// Polls the worker, serves exact cache hits and starts the newest needed
    /// job for the focused tile (or the next visible tile when the focused
    /// one is already cached).
    ///
    /// Only one analysis runs at a time and one newer request may wait. If a
    /// slider moves while a job runs, its superseded in-flight request is
    /// cancelled and the intermediate queued request is replaced by the latest
    /// exact key. Other visible tiles keep their own keys in the target set,
    /// so their cached masks stay usable and missing ones are scheduled after
    /// the focused tile without spawning a thread per tile per frame.
    pub fn drive(&mut self, ctx: &egui::Context, state: &mut AppState) {
        self.poll_finished(state);

        let targets = visible_target_keys(state);
        if targets.is_empty() {
            if let Some(job) = self.in_flight.take() {
                job.cancel.store(true, Ordering::Release);
            }
            self.queued = None;
            self.observed_keys.clear();
            return;
        }
        let target_set: HashSet<CacheKey> = targets.iter().copied().collect();
        self.observed_keys.retain(|key| target_set.contains(key));

        // A job for a key that is no longer displayed (changed slider, closed
        // slot, re-pointed document) cannot contribute to the current view.
        // Cancel it cooperatively so the newest needed tile starts promptly.
        if self
            .in_flight
            .as_ref()
            .is_some_and(|job| !target_set.contains(&job.key))
        {
            if let Some(job) = self.in_flight.take() {
                job.cancel.store(true, Ordering::Release);
            }
        }
        if self
            .queued
            .as_ref()
            .is_some_and(|queued| !target_set.contains(&queued.key))
        {
            self.queued = None;
        }

        // Account for an exact cache hit once per continuous display of that
        // key. A mask is only ever looked up with the complete CacheKey.
        let mut missing: Vec<CacheKey> = Vec::new();
        for key in &targets {
            if state.cache.contains_key(key) {
                if self.observed_keys.insert(*key) {
                    let lookup_start = Instant::now();
                    let still_present = state.cache.contains_key(key);
                    if still_present {
                        state.perf.record_cache_hit(lookup_start.elapsed());
                    }
                }
            } else {
                missing.push(*key);
            }
        }

        if missing.is_empty() {
            self.queued = None;
            return;
        }

        // If the queued request just became cached or is no longer missing,
        // let the selection below choose a fresh one.
        if self
            .queued
            .as_ref()
            .is_some_and(|queued| !missing.contains(&queued.key))
        {
            self.queued = None;
        }

        let next_key = missing[0];
        if let Some(running_key) = self.in_flight.as_ref().map(|job| job.key) {
            if running_key == next_key {
                // The focused/first missing tile is already running. Queue at
                // most one other missing tile so the grid fills in while the
                // user is not moving a slider.
                if let Some(other) = missing.iter().copied().find(|key| *key != running_key) {
                    self.queue_for_key(state, other);
                } else {
                    self.queued = None;
                }
            } else {
                // The focused tile moved or its parameters changed. Replace
                // the queued intermediate request with the newest key.
                if self.queued.as_ref().map(|queued| queued.key) != Some(next_key) {
                    self.queued = None;
                }
                if self.queued.is_none() {
                    self.queue_for_key(state, next_key);
                }
            }
            return;
        }

        // No job is running: start the focused missing key immediately.
        if let Some(input) = analysis_input_for_key(state, next_key) {
            self.queued = None;
            self.spawn(input, ctx.clone());
        }
    }

    /// Clones the shared analysis buffer only when a new queued request is
    /// actually needed, not on every drag frame.
    fn queue_for_key(&mut self, state: &AppState, key: CacheKey) {
        if self.in_flight.as_ref().is_some_and(|job| job.key == key)
            || self.queued.as_ref().is_some_and(|queued| queued.key == key)
        {
            return;
        }
        if let Some(input) = analysis_input_for_key(state, key) {
            self.queued = Some(input);
        }
    }

    fn poll_finished(&mut self, state: &mut AppState) {
        let Some(job) = self.in_flight.as_ref() else {
            return;
        };

        let finished = match job.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.in_flight = None;
                return;
            }
        };

        if let Some(result) = finished {
            if let Some(job) = self.in_flight.take() {
                if job.cancel.load(Ordering::Acquire) {
                    return;
                }
                // A slot may have been removed or re-pointed at another
                // document while this job was running. Its result is still
                // addressed by the complete old key, but the slot no longer
                // owns that source, so it must not re-enter the cache.
                if !key_belongs_to_live_slot(state, result.key) {
                    return;
                }
                // The key is complete and was produced by the exact bucket
                // value stored alongside it.
                state.perf.record_recompute(result.elapsed);
                state.cache_insert(result.key, result.rgba);
                // The completed recompute is the accounting event for this
                // key; the following drive must not count it as a cache hit.
                self.observed_keys.insert(result.key);
            }
        }
    }

    fn spawn(&mut self, input: AnalysisInput, ctx: egui::Context) {
        let (sender, receiver) = mpsc::channel();
        let key = input.key;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker = move || {
            let started = Instant::now();
            let Some(rgba) = analyze_cancellable(&input, &worker_cancel) else {
                // A paused/minimised window must not be woken by cancelled work.
                return;
            };
            if worker_cancel.load(Ordering::Acquire) {
                return;
            }
            let _ = sender.send(AnalysisResult {
                key,
                rgba,
                elapsed: started.elapsed(),
            });
            // Wake the UI thread even when it is otherwise idle.
            ctx.request_repaint();
        };

        match thread::Builder::new()
            .name("value-lens-analysis".to_owned())
            .spawn(worker)
        {
            Ok(_) => {
                self.in_flight = Some(AnalysisJob {
                    key,
                    receiver,
                    cancel,
                });
            }
            Err(_) => {
                // A thread could not be started. Leave the key uncached; the
                // next frame will retry rather than showing a stale mask.
                self.in_flight = None;
            }
        }
    }
}

/// Builds the ordered target list for the current layout.
///
/// The focused tile comes first so its feedback stays immediate. Remaining
/// visible tiles follow in grid order. Only slots that the layout actually
/// draws are included, which is what prevents hidden compact-mode slots from
/// consuming CPU or GPU time.
fn visible_target_keys(state: &AppState) -> Vec<CacheKey> {
    let mut indices = state.visible_slot_indices();
    indices.sort_by_key(|index| usize::from(*index != state.focused_slot));
    indices
        .into_iter()
        .filter_map(|index| state.key_for_slot(index))
        .collect()
}

/// Captures everything a worker needs for one complete key. The source buffer
/// is the document's one shared analysis buffer, already downsampled with its
/// alpha channel intact.
fn analysis_input_for_key(state: &AppState, key: CacheKey) -> Option<AnalysisInput> {
    let item = state.slots.iter().find_map(|slot| {
        (slot.slot_id == key.slot_id)
            .then(|| state.items.get(slot.doc_idx))
            .flatten()
    })?;
    Some(AnalysisInput {
        key,
        width: item.analysis.width,
        height: item.analysis.height,
        rgba: item.analysis.rgba.clone(),
        levels: key.levels,
        abstraction: abstraction_for_bucket(key.abstraction_bucket),
    })
}

/// Whether `key` still describes a document owned by a live slot.
///
/// The parameters (`levels`, `abstraction_bucket`) are intentionally not
/// compared with the slot's current values: a completed mask for an earlier
/// slider position is still a valid cache entry for the same slot/document.
/// The slot id, source document, page and analysis edge must all still belong
/// together, which rejects results for removed or re-pointed slots.
fn key_belongs_to_live_slot(state: &AppState, key: CacheKey) -> bool {
    state.slots.iter().any(|slot| {
        slot.slot_id == key.slot_id
            && state.items.get(slot.doc_idx).is_some_and(|item| {
                item.source_id == key.source_id
                    && item.pdf.as_ref().map_or(0, |pdf| pdf.page_index) == key.page
                    && item.max_edge == key.max_edge
            })
    })
}

/// Runs both analysis stages on the already downsampled shared buffer and
/// stops cooperatively whenever a newer request supersedes this one.
fn analyze_cancellable(input: &AnalysisInput, cancel: &AtomicBool) -> Option<Vec<u8>> {
    let quantized = quantize_value_rgba_cancellable(&input.rgba, input.levels, cancel)?;
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    simplify_regions_cancellable(
        &quantized,
        input.width,
        input.height,
        input.abstraction,
        cancel,
    )
}

fn main() -> eframe::Result<()> {
    // Keep the analysis pool deliberately small (at most four threads). This
    // avoids rayon's default per-core resident threads and is still well
    // inside the P95 budget on the 1024px buffer. `build_global` is called
    // once; if another library already initialised rayon we keep its pool.
    let workers = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .clamp(1, 4);
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|index| format!("value-lens-analysis-{index}"))
        .build_global();

    // Must happen before eframe/winit creates its first HWND.
    app::window::enable_per_monitor_dpi_v2();
    let initial_paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    app::window::run(initial_paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_document(width: u32, height: u32) -> DocItem {
        let rgba = vec![128u8; width as usize * height as usize * 4];
        DocItem::new(
            41,
            "solid.png",
            RgbaBuffer {
                width,
                height,
                rgba,
            },
        )
    }

    fn document_with_id(source_id: u64, width: u32, height: u32) -> DocItem {
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
            pixel[0] = (index % 251) as u8;
            pixel[1] = (index % 17) as u8;
            pixel[2] = (source_id % 251) as u8;
            pixel[3] = if index % 5 == 0 {
                0
            } else {
                (index % 256) as u8
            };
        }
        DocItem::new(
            source_id,
            format!("doc-{source_id}.png"),
            RgbaBuffer {
                width,
                height,
                rgba,
            },
        )
    }

    #[test]
    fn abstraction_buckets_cover_the_full_range_and_round_trip() {
        assert_eq!(abstraction_bucket(f32::NAN), 0);
        assert_eq!(abstraction_bucket(-1.0), 0);
        assert_eq!(abstraction_bucket(2.0), ABSTRACTION_BUCKETS);
        assert_eq!(
            abstraction_bucket(abstraction_for_bucket(23)),
            23,
            "a cached bucket must map back to itself"
        );
        for bucket in 0..=ABSTRACTION_BUCKETS {
            let value = abstraction_for_bucket(bucket);
            assert!((0.0..=1.0).contains(&value));
            assert_eq!(abstraction_bucket(value), bucket);
        }
    }

    #[test]
    fn cache_keys_change_with_document_slot_and_every_control() {
        let document = solid_document(80, 60);
        let other = DocItem::new(
            42,
            "other.png",
            RgbaBuffer {
                width: 80,
                height: 60,
                rgba: vec![10u8; 80 * 60 * 4],
            },
        );

        let slot = CompareSlot::new(3, 0);
        let base = cache_key_for(&document, &slot);
        assert_eq!(base, cache_key_for(&document, &slot));
        assert_eq!(base.slot_id, 3);
        assert_ne!(base, cache_key_for(&other, &slot));

        let mut changed = slot.clone();
        changed.slot_id = 4;
        assert_ne!(base, cache_key_for(&document, &changed), "slot isolation");
        changed = slot.clone();
        changed.levels = 9;
        assert_ne!(base, cache_key_for(&document, &changed));
        changed = slot.clone();
        changed.abstraction = 0.9;
        assert_ne!(base, cache_key_for(&document, &changed));

        let mut page_two = document.clone();
        page_two.pdf = Some(PdfPageRef {
            path: PathBuf::from("paged.pdf"),
            page_index: 1,
            page_count: 2,
            file_name: "paged.pdf".to_owned(),
        });
        assert_ne!(base, cache_key_for(&page_two, &slot), "page isolation");
        assert_eq!(cache_key_for(&page_two, &slot).page, 1);
    }

    #[test]
    fn app_state_exposes_the_slot_model_with_a_fixed_limit_of_five() {
        let state = AppState::new();
        assert!(!state.compare_mode);
        assert!(state.slots.is_empty());
        assert_eq!(state.focused_slot, 0);
        assert_eq!(state.active_idx, 0);
        assert!(state.cache.is_empty());
        assert_eq!(MAX_COMPARE_SLOTS, 5);

        let slot = CompareSlot {
            slot_id: 1,
            doc_idx: 2,
            levels: 9,
            abstraction: 0.5,
            overlay_mode: OverlayMode::Mask,
        };
        assert_eq!(slot.levels, 9);
        assert_eq!(slot.doc_idx, 2);
        assert_eq!(slot.overlay_mode, OverlayMode::Mask);
        let fresh = CompareSlot::new(1, 2);
        assert_eq!(fresh.levels, DEFAULT_LEVELS);
        assert_eq!(fresh.abstraction, DEFAULT_ABSTRACTION);
        assert_eq!(fresh.overlay_mode, OverlayMode::InPlace);
    }

    #[test]
    fn the_single_main_slot_switches_documents_and_purges_its_stale_cache() {
        let mut state = AppState::new();
        assert!(state.import_document(document_with_id(41, 64, 64)) == 0);
        assert_eq!(state.slots.len(), 1);
        assert_eq!(state.focused_slot, 0);
        assert_eq!(state.active_idx, 0);
        assert!(!state.compare_mode);

        let slot_id = state.slots[0].slot_id;
        let old_key = state.current_key().unwrap();
        assert_eq!(old_key.slot_id, slot_id);
        state.cache_insert(old_key, vec![1; 128]);
        assert!(state.current_mask_is_cached());

        let second = state.import_document(document_with_id(42, 64, 64));
        assert_eq!(second, 1);
        assert_eq!(state.slots.len(), 1, "single view never grows a grid");
        assert_eq!(state.slots[0].doc_idx, 1);
        assert_eq!(state.focused_slot, 0);
        assert_eq!(state.active_idx, 1);
        assert_eq!(state.current_key().unwrap().source_id, 42);
        assert!(!state.cache.contains_key(&old_key));
        assert_eq!(state.cache_bytes, 0);
        assert!(state.cache_order.is_empty());
    }

    #[test]
    fn compare_mode_needs_a_manual_switch_and_never_exceeds_five_slots() {
        let mut state = AppState::new();
        assert_eq!(state.add_compare_slot(None), None);
        for index in 0..MAX_COMPARE_SLOTS {
            state.import_document(document_with_id(100 + index as u64, 32, 32));
        }
        assert_eq!(state.slots.len(), 1);
        assert!(!state.compare_mode);
        assert_eq!(state.add_compare_slot(None), None);

        state.set_compare_mode(true);
        assert!(state.compare_mode);
        assert_eq!(state.slots.len(), 1);
        for expected in 1..MAX_COMPARE_SLOTS {
            assert_eq!(state.add_compare_slot(None), Some(expected));
            assert_eq!(state.focused_slot, expected);
        }
        assert_eq!(state.slots.len(), MAX_COMPARE_SLOTS);
        assert_eq!(
            state.add_compare_slot(None),
            None,
            "a sixth slot must be rejected"
        );
        assert_eq!(state.slots.len(), 5);

        // The new slots picked the previously unused documents.
        let mut doc_indices: Vec<usize> = state.slots.iter().map(|slot| slot.doc_idx).collect();
        doc_indices.sort_unstable();
        doc_indices.dedup();
        assert_eq!(doc_indices.len(), 5);

        // Each slot owns its parameters: changing one leaves the others alone.
        let original: Vec<CompareSlot> = state.slots.clone();
        for (index, slot) in state.slots.iter_mut().enumerate() {
            slot.levels = 2 + index as u8 * 3;
            slot.abstraction = index as f32 / 10.0;
            slot.overlay_mode = if index % 2 == 0 {
                OverlayMode::InPlace
            } else {
                OverlayMode::Mask
            };
        }
        state.focus_slot(2);
        state.focused_slot_mut().unwrap().levels = 15;
        assert_eq!(state.slots[0].levels, 2);
        assert_eq!(state.slots[1].levels, 5);
        assert_eq!(state.slots[2].levels, 15);
        assert_eq!(state.slots[3].levels, 11);
        assert!((state.slots[3].abstraction - 0.3).abs() < 1e-6);
        assert_eq!(state.slots[3].overlay_mode, OverlayMode::Mask);
        assert_eq!(state.slots[3].slot_id, original[3].slot_id);
        assert_eq!(state.slots[3].doc_idx, original[3].doc_idx);
        assert_eq!(state.slots[0].abstraction, 0.0);
        assert_ne!(state.slots[0], state.slots[1]);

        // The complete key follows the focused slot only.
        let focused = state.slots[2].clone();
        let key = state.current_key().unwrap();
        assert_eq!(key.slot_id, focused.slot_id);
        assert_eq!(key.levels, 15);
        assert_eq!(key.abstraction_bucket, abstraction_bucket(0.2));
        state.focus_slot(0);
        let other_key = state.current_key().unwrap();
        assert_eq!(other_key.slot_id, state.slots[0].slot_id);
        assert_ne!(key, other_key);
    }

    #[test]
    fn identical_parameters_in_two_slots_still_never_share_a_mask() {
        let mut state = AppState::new();
        state.import_document(document_with_id(201, 64, 64));
        state.import_document(document_with_id(202, 64, 64));
        state.set_compare_mode(true);
        state.add_compare_slot(None).unwrap();
        assert_eq!(state.slots.len(), 2);

        // Make both slots show the same document with identical parameters so
        // that slot_id is the only differing component of the key.
        for slot in &mut state.slots {
            slot.doc_idx = 0;
            slot.levels = 11;
            slot.abstraction = 0.45;
        }
        state.focus_slot(0);
        let key_zero = state.current_key().unwrap();
        state.focus_slot(1);
        let key_one = state.current_key().unwrap();
        assert_eq!(key_zero.source_id, key_one.source_id);
        assert_eq!(key_zero.levels, key_one.levels);
        assert_eq!(key_zero.abstraction_bucket, key_one.abstraction_bucket);
        assert_ne!(key_zero.slot_id, key_one.slot_id);
        assert_ne!(key_zero, key_one);

        state.cache_insert(key_zero, vec![1; 16]);
        assert!(
            !state.current_mask_is_cached(),
            "slot 1 must not reuse the mask cached for slot 0"
        );
        state.focus_slot(0);
        assert!(state.current_mask_is_cached());

        state.cache_insert(key_one, vec![2; 16]);
        state.focus_slot(1);
        assert!(state.current_mask_is_cached());
        state.focused_slot_mut().unwrap().levels = 15;
        assert!(
            !state.current_mask_is_cached(),
            "a parameter change only invalidates its own slot's key"
        );
        assert_eq!(state.current_key().unwrap().levels, 15);
        assert_eq!(state.slots[0].levels, 11);
        assert!(state.cache.contains_key(&key_zero));
        assert!(state.cache.contains_key(&key_one));
    }

    #[test]
    fn importing_in_compare_mode_fills_new_slots_until_five_then_repoints_the_focused_one() {
        let mut state = AppState::new();
        state.import_document(document_with_id(300, 32, 32));
        state.set_compare_mode(true);
        for index in 1..MAX_COMPARE_SLOTS {
            state.import_document(document_with_id(300 + index as u64, 32, 32));
            assert_eq!(state.slots.len(), index + 1);
            assert_eq!(state.focused_slot, index);
            assert_eq!(state.active_idx, index);
            assert_eq!(state.slots[index].doc_idx, index);
        }

        let focused_id = state.slots[4].slot_id;
        let old_key = state.current_key().unwrap();
        state.cache_insert(old_key, vec![9; 64]);
        let doc_idx = state.import_document(document_with_id(900, 32, 32));
        assert_eq!(doc_idx, 5);
        assert_eq!(state.slots.len(), MAX_COMPARE_SLOTS);
        assert_eq!(state.slots[4].slot_id, focused_id);
        assert_eq!(state.slots[4].doc_idx, 5);
        assert_eq!(state.active_idx, 5);
        assert!(!state.cache.contains_key(&old_key));
        assert_eq!(state.cache_bytes, 0);
    }

    #[test]
    fn removing_a_slot_purges_only_its_cache_and_reclaims_bytes() {
        let mut state = AppState::new();
        for index in 0..3 {
            state.import_document(document_with_id(400 + index as u64, 32, 32));
        }
        state.set_compare_mode(true);
        state.add_compare_slot(None).unwrap();
        state.add_compare_slot(None).unwrap();
        assert_eq!(state.slots.len(), 3);
        let ids: Vec<u8> = state.slots.iter().map(|slot| slot.slot_id).collect();
        for (index, slot_id) in ids.iter().enumerate() {
            let key = CacheKey::new(*slot_id, 1, 0, 32, 8, index as u8);
            state.cache_insert(key, vec![index as u8; 100 * (index + 1)]);
        }
        assert_eq!(state.cache_bytes, 600);

        state.focus_slot(1);
        let removed_id = state.slots[1].slot_id;
        assert!(state.remove_slot(1));
        assert_eq!(state.slots.len(), 2);
        assert!(state.cache.keys().all(|key| key.slot_id != removed_id));
        assert!(state.cache.keys().any(|key| key.slot_id == ids[0]));
        assert!(state.cache.keys().any(|key| key.slot_id == ids[2]));
        assert_eq!(state.cache_bytes, 400);
        assert!(state
            .cache_order
            .iter()
            .all(|key| key.slot_id != removed_id));
        assert_eq!(
            state.focused_slot, 1,
            "focus lands on the slot that followed the removed one"
        );
        assert_eq!(state.active_idx, state.slots[1].doc_idx);
        assert!(!state.remove_slot(99));

        // Removing the focused last slot moves focus to the previous slot.
        let last_id = state.slots[1].slot_id;
        assert!(state.remove_slot(1));
        assert_eq!(state.focused_slot, 0);
        assert_eq!(state.active_idx, state.slots[0].doc_idx);
        assert!(state.cache.keys().all(|key| key.slot_id != last_id));
        assert_eq!(state.cache_bytes, 100);

        // Removing the final slot leaves an empty state with no leaked cache.
        assert!(state.remove_slot(0));
        assert!(state.slots.is_empty());
        assert!(state.current_key().is_none());
        assert!(state.active_item().is_none());
        assert!(state.cache.is_empty());
        assert!(state.cache_order.is_empty());
        assert_eq!(state.cache_bytes, 0);
    }

    #[test]
    fn turning_compare_mode_off_keeps_only_the_focused_slot_and_its_cache() {
        let mut state = AppState::new();
        for index in 0..3 {
            state.import_document(document_with_id(500 + index as u64, 32, 32));
        }
        state.set_compare_mode(true);
        state.add_compare_slot(None).unwrap();
        state.add_compare_slot(None).unwrap();
        state.focus_slot(1);
        let kept = state.slots[1].clone();
        let kept_key = state.current_key().unwrap();
        state.cache_insert(kept_key, vec![5; 128]);
        for slot in state.slots.clone() {
            if slot.slot_id != kept.slot_id {
                state.cache_insert(CacheKey::new(slot.slot_id, 1, 0, 32, 8, 0), vec![1; 64]);
            }
        }
        assert_eq!(state.cache.len(), 3);

        state.set_compare_mode(false);
        assert!(!state.compare_mode);
        assert_eq!(state.slots, vec![kept.clone()]);
        assert_eq!(state.focused_slot, 0);
        assert_eq!(state.active_idx, kept.doc_idx);
        assert_eq!(state.cache.len(), 1);
        assert!(state.cache.contains_key(&kept_key));
        assert!(state.cache.keys().all(|key| key.slot_id == kept.slot_id));
        assert_eq!(state.cache_bytes, 128);
    }

    #[test]
    fn a_late_result_only_belongs_to_a_live_slot_with_the_same_document() {
        let mut state = AppState::new();
        state.import_document(document_with_id(600, 32, 32));
        state.import_document(document_with_id(601, 32, 32));
        state.set_compare_mode(true);
        state.add_compare_slot(None).unwrap();
        state.focus_slot(1);
        let removed_slot_key = state.current_key().unwrap();
        assert!(key_belongs_to_live_slot(&state, removed_slot_key));
        assert!(state.remove_slot(1));
        assert!(!key_belongs_to_live_slot(&state, removed_slot_key));

        state.focus_slot(0);
        let old_document_key = state.current_key().unwrap();
        assert!(key_belongs_to_live_slot(&state, old_document_key));
        assert!(state.assign_focused_document(0));
        assert!(!key_belongs_to_live_slot(&state, old_document_key));
        let new_document_key = state.current_key().unwrap();
        assert_ne!(old_document_key, new_document_key);
        assert!(key_belongs_to_live_slot(&state, new_document_key));
    }

    #[test]
    fn a_document_owns_one_downsampled_analysis_buffer() {
        let document = solid_document(2048, 1024);
        assert_eq!((document.image.width, document.image.height), (2048, 1024));
        assert_eq!(
            (document.analysis.width, document.analysis.height),
            (1024, 512)
        );
        assert_eq!(document.max_edge, 1024);
        assert!(document.analysis.is_well_formed());
    }

    #[test]
    fn an_uncached_key_is_background_work_not_a_cache_hit() {
        let mut state = AppState::new();
        state.import_document(solid_document(64, 64));
        let key = state.current_key().unwrap();

        assert!(!state.current_mask_is_cached());
        state.cache_insert(key, vec![0; 64 * 64 * 4]);
        assert!(state.current_mask_is_cached());

        // A different key must not be served by the previous mask.
        state.focused_slot_mut().unwrap().levels = 9;
        assert!(!state.current_mask_is_cached());
        assert!(state.cache.contains_key(&key));
    }

    #[test]
    fn the_mask_cache_is_bounded_and_keeps_the_current_key() {
        let mut state = AppState::new();
        state.import_document(solid_document(64, 64));
        let current = state.current_key().unwrap();
        state.cache_insert(current, vec![0; 128]);
        for index in 0u32..12 {
            let key = CacheKey::new(0, 90 + index as u64, 0, 1024, 8, index as u8);
            state.cache_insert(key, vec![index as u8; 1024]);
        }
        assert!(state.cache.len() <= CACHE_MAX_ENTRIES);
        assert!(
            state.cache.contains_key(&current),
            "the displayed key survives"
        );

        // The byte budget evicts even when the entry count is still small.
        let mut state = AppState::new();
        state.import_document(solid_document(64, 64));
        let current = state.current_key().unwrap();
        state.cache_insert(current, vec![0; 128]);
        for index in 0u32..5 {
            let key = CacheKey::new(0, 500 + index as u64, 0, 1024, 8, index as u8);
            state.cache_insert(key, vec![0; 8 * 1024 * 1024]);
        }
        assert!(state.cache_bytes <= CACHE_MAX_BYTES);
        assert!(state.cache.contains_key(&current));
        assert!(state
            .cache_order
            .iter()
            .all(|key| state.cache.contains_key(key)));
    }

    #[test]
    fn visible_work_targets_follow_the_layout_and_prioritise_the_focused_tile() {
        let mut state = AppState::new();
        state.import_document(document_with_id(700, 32, 32));
        state.set_compare_mode(true);
        for index in 1..MAX_COMPARE_SLOTS {
            state.import_document(document_with_id(700 + index as u64, 32, 32));
            assert_eq!(state.slots.len(), index + 1);
        }
        state.focus_slot(2);

        let focused_key = state.key_for_slot(2).unwrap();
        let targets = visible_target_keys(&state);
        assert_eq!(targets.len(), MAX_COMPARE_SLOTS);
        assert_eq!(targets[0], focused_key, "focused tile is scheduled first");
        for index in [0usize, 1, 3, 4] {
            assert!(targets.contains(&state.key_for_slot(index).unwrap()));
        }
        for key in &targets {
            assert!(analysis_input_for_key(&state, *key).is_some());
        }

        // Turning compare mode off leaves only the kept focused slot visible.
        // Hidden former tiles must not be scheduled or consume worker time.
        let kept_id = focused_key.slot_id;
        state.set_compare_mode(false);
        let targets = visible_target_keys(&state);
        assert_eq!(targets, vec![state.current_key().unwrap()]);
        assert_eq!(targets[0].slot_id, kept_id);
        assert_eq!(targets.len(), 1);
    }

    #[test]
    fn a_visible_grid_key_survives_while_older_masks_are_evicted() {
        let mut state = AppState::new();
        state.import_document(document_with_id(800, 32, 32));
        state.set_compare_mode(true);
        for index in 1..MAX_COMPARE_SLOTS {
            state.import_document(document_with_id(800 + index as u64, 32, 32));
        }
        assert_eq!(state.slots.len(), MAX_COMPARE_SLOTS);
        let visible: Vec<CacheKey> = (0..MAX_COMPARE_SLOTS)
            .map(|index| state.key_for_slot(index).unwrap())
            .collect();
        for key in &visible {
            state.cache_insert(*key, vec![7; 128]);
        }
        let slot_id = state.slots[0].slot_id;

        // Simulate a slider drag on the focused slot: every intermediate key
        // is valid history but no longer displayed. Only those old masks may
        // be evicted; all five currently visible tile keys must survive.
        for bucket in 0..20u8 {
            let old = CacheKey::new(
                slot_id,
                state.slots[0].doc_idx as u64 + 1,
                0,
                1024,
                8,
                bucket,
            );
            state.cache_insert(old, vec![1; 128]);
            for key in &visible {
                assert!(
                    state.cache.contains_key(key),
                    "visible tile mask was evicted during a drag"
                );
            }
            assert!(state.cache.len() <= CACHE_MAX_ENTRIES);
        }
        assert_eq!(state.cache.len(), CACHE_MAX_ENTRIES);
        assert!(state
            .cache_order
            .iter()
            .all(|key| state.cache.contains_key(key)));
        assert_eq!(
            state.cache_bytes,
            state.cache.values().map(Vec::len).sum::<usize>()
        );
    }

    #[test]
    fn timing_marks_record_latest_values_and_p95() {
        let mut stats = PerformanceStats::default();
        for millis in 1..=100u64 {
            stats.record_recompute(Duration::from_millis(millis));
        }
        stats.record_cache_hit(Duration::from_micros(250));
        assert_eq!(stats.recompute_count, 100);
        assert_eq!(stats.cache_hit_count, 1);
        assert!((stats.last_recompute_ms.unwrap() - 100.0).abs() < 0.01);
        assert!((stats.last_cache_hit_ms.unwrap() - 0.25).abs() < 0.001);
        let p95 = stats.recompute_p95_ms().unwrap();
        assert!((94.0..=95.0).contains(&p95), "unexpected P95: {p95}");
    }

    #[test]
    fn closing_clears_images_masks_and_timings() {
        let mut state = AppState::new();
        state.import_document(solid_document(64, 64));
        state.set_compare_mode(true);
        state.add_compare_slot(None).unwrap();
        assert_eq!(state.slots.len(), 2);
        let key = state.current_key().unwrap();
        state.cache_insert(key, vec![0; 64 * 64 * 4]);
        state.perf.record_recompute(Duration::from_millis(4));
        state.clear_memory();
        assert!(state.items.is_empty());
        assert!(state.slots.is_empty());
        assert!(!state.compare_mode);
        assert_eq!(state.focused_slot, 0);
        assert_eq!(state.active_idx, 0);
        assert!(state.cache.is_empty());
        assert!(state.cache_order.is_empty());
        assert_eq!(state.cache_bytes, 0);
        assert_eq!(state.next_slot_id, 1);
        assert_eq!(state.perf.recompute_count, 0);
    }
}
