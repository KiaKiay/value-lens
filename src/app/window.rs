//! Borderless, always-on-top eframe window and direct-manipulation canvas.
//!
//! The window is deliberately non-preemptive: it is topmost, but it never
//! registers a global hotkey or a low-level keyboard hook, and it is created
//! without taking foreground focus. Keyboard history shortcuts such as
//! `Ctrl+Z`, `Ctrl+Y` and `Ctrl+Shift+Z` are never consumed here.
//!
//! Three coordinate/drag modes are kept separate:
//! * dragging an outer window edge/corner resizes the container through the
//!   native non-client resize loop (`BeginResize`);
//! * the wheel or a pinch gesture zooms only the image inside its existing
//!   container, anchored at the pointer;
//! * primary/middle drag pans that image within its clipped cell.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{
    self, Align2, Color32, Context, CursorIcon, Event, FontId, LayerId, PointerButton, Pos2, Rect,
    ResizeDirection, Sense, Stroke, TextureFilter, TextureHandle, TextureOptions, TouchPhase, Ui,
    Vec2,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::overlay::{self, Notice, OverlayPanel, SwitcherAction};
use crate::analysis::simplify::CacheKey;
use crate::io::decode::{self, DecodeOutcome, OpenedDocument, PdfPageRef};
use crate::{
    source_id_for_path, source_id_for_pdf_page, AnalysisRuntime, AppState, DocItem, OverlayMode,
};

const WINDOW_TITLE: &str = "Value Lens";
/// Smallest window size the borderless shell accepts, in logical points.
/// The toolbar is responsive, so this is no longer dictated by the width of
/// its buttons: the window can be shrunk to a small floating reference tile.
const MIN_WINDOW_WIDTH: f32 = 180.0;
const MIN_WINDOW_HEIGHT: f32 = 150.0;
/// Initial space reserved below the top edge for the borderless-window bar.
/// The bar is always a single row; every frame replaces this with its
/// measured height anyway, so a taller font or DPI still clears the canvas.
const CONTENT_TOP_INSET: f32 = 56.0;
/// Width of the invisible outer resize edge strip, in logical points.
const WINDOW_RESIZE_EDGE: f32 = 7.0;
/// Square corner region in which both an x and y resize direction apply.
const WINDOW_RESIZE_CORNER: f32 = 16.0;

/// Linear minification WITHOUT mipmaps turns fine photographic detail into
/// horizontal/vertical moire stripes when a large PNG is fitted into the
/// viewport. The glow backend supports trilinear mipmap sampling, so use it
/// for both the original and the analysis layer.
fn smooth_texture_options() -> TextureOptions {
    TextureOptions {
        mipmap_mode: Some(TextureFilter::Linear),
        ..TextureOptions::LINEAR
    }
}

/// Sets Windows per-monitor DPI awareness v2 before any native window exists.
///
/// winit also tries this at startup; doing it first is intentional so the
/// process context is fixed before eframe creates its HWND. A failure usually
/// means the process already has an awareness context from a manifest, which
/// is safe to ignore here.
#[cfg(windows)]
pub fn enable_per_monitor_dpi_v2() {
    use windows_sys::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };

    // SAFETY: this is the documented process-wide DPI setup call and it is
    // made on the main thread before any window is created or any UI exists.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
pub fn enable_per_monitor_dpi_v2() {}

/// Starts the borderless, always-on-top Value Lens window. Any file paths are
/// optional command-line inputs; ordinary use remains drag-and-drop.
pub fn run(initial_paths: Vec<PathBuf>) -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_decorations(false)
        .with_resizable(true)
        .with_always_on_top()
        .with_drag_and_drop(true)
        .with_inner_size([960.0, 720.0])
        // The toolbar wraps when the window is narrower than its full
        // single-row layout, so the window itself can shrink far below the
        // combined width of the buttons instead of being clamped by them.
        .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT])
        .with_taskbar(true);
    // The designed icon is embedded in the exe resources for Explorer / Start,
    // and the same artwork is supplied to the live window so the taskbar and
    // Alt+Tab entry never fall back to a generic icon either.
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let native_options = eframe::NativeOptions {
        viewport,
        persist_window: false,
        ..Default::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        native_options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            // A runtime fallback (Microsoft YaHei / SimHei / Noto on Windows)
            // covers Chinese, Japanese and Korean filenames. The executable
            // only carries the small built-in Latin/monospace fonts.
            let _fallback = overlay::install_font_fallback(&cc.egui_ctx);
            apply_topmost_style(cc);
            let mut app = ValueLensApp::new(cc);
            app.import_paths(initial_paths);
            #[cfg(debug_assertions)]
            app.apply_ui_smoke_setup();
            Ok(Box::new(app))
        }),
    )
}

/// Decodes the 256px transparent design asset for the live window icon.
fn load_window_icon() -> Option<Arc<egui::IconData>> {
    let bytes = include_bytes!("../../assets/value-lens-256.png");
    let image = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some(Arc::new(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    }))
}

/// Applies `WS_EX_TOPMOST` and then `HWND_TOPMOST` with `SWP_NOACTIVATE`.
///
/// The style bit is requested explicitly on Windows in addition to eframe's
/// portable always-on-top viewport level. `SWP_NOACTIVATE` is the important
/// non-preemptive part: becoming topmost must not take focus from the host
/// painting application.
#[cfg(windows)]
fn apply_topmost_style(handle: &impl HasWindowHandle) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, WS_EX_TOPMOST,
    };

    let Ok(window) = handle.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(win32) = window.as_raw() else {
        return false;
    };
    let hwnd = win32.hwnd.get() as isize;

    // SAFETY: `hwnd` came from the live eframe/winit window handle. All calls
    // are user32 window-style operations; no pointer is retained afterwards.
    // The final SetWindowPos uses SWP_NOACTIVATE so focus is not stolen.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_TOPMOST as isize);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        ) != 0
    }
}

#[cfg(not(windows))]
fn apply_topmost_style(_handle: &impl HasWindowHandle) -> bool {
    true
}

/// Tracks pen/touch activity so contact or hover reported as `Event::Touch`
/// cannot be mistaken for a mouse right click.
///
/// winit reports Windows pen contacts, eraser contacts and pen hover updates
/// through its pointer/touch path, which egui surfaces as `Event::Touch`.
/// The guard is intentionally conservative: any recent touch/pen event or
/// active contact suppresses the right-click parameter panel. A real mouse
/// right click after the short guard interval still works normally.
#[derive(Debug, Default)]
struct GestureGuard {
    active_touches: HashSet<u64>,
    last_touch_or_pen_event: Option<f64>,
}

impl GestureGuard {
    const TOUCH_PEN_DEBOUNCE_SECONDS: f64 = 0.25;

    fn begin_frame(&mut self, ctx: &Context) {
        let (events, now, focused) =
            ctx.input(|input| (input.events.clone(), input.time, input.focused));
        if !focused {
            // Only gestures while Value Lens has focus are observed. A focus
            // loss can omit the matching End event, so clear both the active
            // set and the debounce timestamp; a later focus gain must start
            // from a clean slate rather than a stale pen hover.
            self.active_touches.clear();
            self.last_touch_or_pen_event = None;
            return;
        }
        for event in &events {
            self.observe_event(event, now);
        }
    }

    fn observe_event(&mut self, event: &Event, now: f64) {
        let Event::Touch { id, phase, .. } = event else {
            return;
        };
        self.last_touch_or_pen_event = Some(now);
        match phase {
            TouchPhase::Start => {
                self.active_touches.insert(id.0);
            }
            TouchPhase::End | TouchPhase::Cancel => {
                self.active_touches.remove(&id.0);
            }
            TouchPhase::Move => {}
        }
    }

    fn touch_or_pen_guard_active(&self, now: f64) -> bool {
        if !self.active_touches.is_empty() {
            return true;
        }
        self.last_touch_or_pen_event.is_some_and(|last| {
            let age = now - last;
            age >= 0.0 && age < Self::TOUCH_PEN_DEBOUNCE_SECONDS
        })
    }

    /// True only for a real secondary click on the unobscured canvas while
    /// Value Lens is focused and no touch/pen activity is being guarded.
    fn secondary_click_allowed(
        &self,
        ctx: &Context,
        response: &egui::Response,
        canvas_layer: LayerId,
        canvas_rect: Rect,
    ) -> bool {
        if !response.secondary_clicked() {
            return false;
        }
        let (now, pointer, focused) =
            ctx.input(|input| (input.time, input.pointer.interact_pos(), input.focused));
        if !focused || self.touch_or_pen_guard_active(now) {
            return false;
        }
        let Some(pointer) = pointer else {
            return false;
        };
        canvas_rect.contains(pointer) && ctx.layer_id_at(pointer) == Some(canvas_layer)
    }
}

/// Drops any focused widget when the canvas is clicked, so a text field or
/// focused control cannot keep absorbing history/reply keyboard shortcuts.
/// The shortcuts themselves are simply never consumed by Value Lens.
fn clear_widget_keyboard_focus(ctx: &Context) {
    if let Some(focused) = ctx.memory(|memory| memory.focused()) {
        ctx.memory_mut(|memory| {
            memory.surrender_focus(focused);
        });
    }
}

/// GPU textures for every currently visible slot, each keyed by the same
/// complete identities used for analysis and drawing.
///
/// Original textures are shared by `source_id` because several compare slots
/// may show the same untouched file. Analysis textures are keyed by the full
/// [`CacheKey`] (including `slot_id`), so two tiles can never display one
/// another's mask even with identical parameters.
#[derive(Default)]
struct TextureSet {
    originals: HashMap<u64, TextureHandle>,
    masks: HashMap<CacheKey, TextureHandle>,
}

impl TextureSet {
    fn sync(&mut self, ctx: &Context, state: &AppState) {
        let mut wanted_originals = HashSet::new();
        let mut wanted_masks = HashSet::new();
        for index in state.visible_slot_indices() {
            let Some(slot) = state.slots.get(index) else {
                continue;
            };
            let Some(item) = state.items.get(slot.doc_idx) else {
                continue;
            };
            let Some(key) = state.key_for_slot(index) else {
                continue;
            };
            let mask_available = state.cache.contains_key(&key);
            // In-place mode hides the original as soon as an exact mask is
            // available. Mask mode always needs it. During the first
            // background computation the original is shown unchanged.
            if slot.overlay_mode == OverlayMode::Mask || !mask_available {
                wanted_originals.insert(item.source_id);
            }
            if mask_available {
                wanted_masks.insert(key);
            }
        }

        for index in state.visible_slot_indices() {
            let Some(slot) = state.slots.get(index) else {
                continue;
            };
            let Some(item) = state.items.get(slot.doc_idx) else {
                continue;
            };
            let Some(key) = state.key_for_slot(index) else {
                continue;
            };
            if wanted_originals.contains(&item.source_id)
                && !self.originals.contains_key(&item.source_id)
            {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [item.image.width as usize, item.image.height as usize],
                    &item.image.rgba,
                );
                let texture = ctx.load_texture(
                    format!("vl-original-{}", item.source_id),
                    image,
                    smooth_texture_options(),
                );
                self.originals.insert(item.source_id, texture);
            }
            if wanted_masks.contains(&key) && !self.masks.contains_key(&key) {
                let Some(rgba) = state.cache.get(&key) else {
                    continue;
                };
                if rgba.len() != item.analysis.rgba.len() {
                    // A defensive size check: a mask is only valid for the
                    // analysis buffer of its exact source and edge tier.
                    continue;
                }
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [item.analysis.width as usize, item.analysis.height as usize],
                    rgba,
                );
                let texture = ctx.load_texture(
                    format!(
                        "vl-mask-{}-{}-{}-{}-{}-{}",
                        key.slot_id,
                        key.source_id,
                        key.page,
                        key.max_edge,
                        key.levels,
                        key.abstraction_bucket
                    ),
                    image,
                    smooth_texture_options(),
                );
                self.masks.insert(key, texture);
            }
        }

        // Removed slots, document changes and parameter changes all land
        // here: any texture whose exact identity is no longer displayed is
        // released rather than left holding GPU memory.
        self.originals
            .retain(|source_id, _| wanted_originals.contains(source_id));
        self.masks.retain(|key, _| wanted_masks.contains(key));
    }

    fn original(&self, source_id: u64) -> Option<&TextureHandle> {
        self.originals.get(&source_id)
    }

    fn mask(&self, key: &CacheKey) -> Option<&TextureHandle> {
        self.masks.get(key)
    }

    /// Drops only the analysis textures so a minimised/hidden window stops
    /// holding GPU copies. The CPU cache is retained; `sync` reloads textures
    /// from it on restore, and missing results are recomputed in the worker.
    fn drop_masks(&mut self) {
        self.masks.clear();
    }

    fn clear(&mut self) {
        self.originals.clear();
        self.masks.clear();
    }
}

/// Per-slot image zoom/pan. Container size is owned by the native window and
/// is never stored here, keeping the two gestures completely independent.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ViewState {
    zoom: f32,
    pan: Vec2,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Vec2::ZERO,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PanGesture {
    slot_id: u8,
    button: PointerButton,
    start_pointer: Pos2,
    start_pan: Vec2,
}

const MIN_ZOOM: f32 = 0.05;
const MAX_ZOOM: f32 = 64.0;

/// One slot's geometry for the current frame. `cell_rect` is the whole grid
/// tile (or the single content area); drawing is clipped to `content_rect`.
#[derive(Debug, Clone, Copy)]
struct CanvasCell {
    slot_index: usize,
    slot_id: u8,
    cell_rect: Rect,
    content_rect: Rect,
    key: CacheKey,
    source_id: u64,
    base_center: Pos2,
    base_size: Vec2,
    view: ViewState,
}

impl CanvasCell {
    fn display_rect(&self) -> Rect {
        Rect::from_center_size(
            self.base_center + self.view.pan,
            self.base_size * self.view.zoom,
        )
    }
}

fn fitted_size(width: u32, height: u32, viewport: Vec2) -> Vec2 {
    let width = width.max(1) as f32;
    let height = height.max(1) as f32;
    let available = Vec2::new(viewport.x.max(1.0) * 0.94, viewport.y.max(1.0) * 0.94);
    let scale = (available.x / width)
        .min(available.y / height)
        .max(0.000_01);
    Vec2::new(width * scale, height * scale)
}

fn full_texture_uv() -> Rect {
    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
}

/// Hit-tests the outer window edges/corners for container resizing.
///
/// Corners take priority over single edges. The interior is always `None`,
/// so pointer movement/drag inside the image never starts a container resize.
fn window_resize_direction(pointer: Pos2, area: Rect) -> Option<ResizeDirection> {
    if !area.contains(pointer) {
        return None;
    }
    let from_left = pointer.x - area.left();
    let from_right = area.right() - pointer.x;
    let from_top = pointer.y - area.top();
    let from_bottom = area.bottom() - pointer.y;
    let corner = WINDOW_RESIZE_CORNER
        .min(area.width() * 0.25)
        .min(area.height() * 0.25);
    let edge = WINDOW_RESIZE_EDGE
        .min(area.width() * 0.25)
        .min(area.height() * 0.25);
    let left_corner = from_left <= corner;
    let right_corner = from_right <= corner;
    let top_corner = from_top <= corner;
    let bottom_corner = from_bottom <= corner;
    match (top_corner, bottom_corner, left_corner, right_corner) {
        (true, _, true, _) => Some(ResizeDirection::NorthWest),
        (true, _, _, true) => Some(ResizeDirection::NorthEast),
        (_, true, true, _) => Some(ResizeDirection::SouthWest),
        (_, true, _, true) => Some(ResizeDirection::SouthEast),
        _ => {
            if from_top <= edge {
                Some(ResizeDirection::North)
            } else if from_bottom <= edge {
                Some(ResizeDirection::South)
            } else if from_left <= edge {
                Some(ResizeDirection::West)
            } else if from_right <= edge {
                Some(ResizeDirection::East)
            } else {
                None
            }
        }
    }
}

fn resize_cursor(direction: ResizeDirection) -> CursorIcon {
    match direction {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::ResizeVertical,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::ResizeHorizontal,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::ResizeNeSw,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::ResizeNwSe,
    }
}

/// Zooms an image view around a pointer anchor without touching its container.
fn zoom_view_about(view: &mut ViewState, content_center: Pos2, pointer: Pos2, factor: f32) {
    if !factor.is_finite() || factor <= 0.0 {
        return;
    }
    let old_zoom = view.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    let new_zoom = (old_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
    let applied = new_zoom / old_zoom;
    let old_center = content_center + view.pan;
    view.pan = pointer - content_center - (pointer - old_center) * applied;
    view.zoom = new_zoom;
}

/// Close control of one compare tile, in the right side of its filename row.
fn compare_close_rect(cell: Rect) -> Rect {
    Rect::from_center_size(
        Pos2::new(
            cell.right() - 15.0,
            cell.top() + overlay::COMPARE_HEADER_HEIGHT * 0.5,
        ),
        Vec2::splat(20.0),
    )
}

/// A very light frame plus a bottom-right grip makes the container edge
/// discoverable without covering image pixels or adding a button.
fn paint_resize_frame(painter: &egui::Painter, frame: Rect, highlighted: bool) {
    let alpha = if highlighted { 160 } else { 48 };
    let color = Color32::from_rgba_unmultiplied(160, 177, 205, alpha);
    painter.rect_stroke(frame.shrink(0.5), 0.0, Stroke::new(1.0_f32, color));
    let grip = Color32::from_rgba_unmultiplied(180, 194, 220, if highlighted { 220 } else { 150 });
    let right = frame.right() - 3.0;
    let bottom = frame.bottom() - 3.0;
    for (dx, dy, len) in [(0.0, 0.0, 13.0), (5.0, 5.0, 8.0)] {
        painter.line_segment(
            [
                Pos2::new(right - len + dx, bottom - dy),
                Pos2::new(right + dx, bottom - dy),
            ],
            Stroke::new(1.5_f32, grip),
        );
        painter.line_segment(
            [
                Pos2::new(right - dx, bottom - len + dy),
                Pos2::new(right - dx, bottom + dy),
            ],
            Stroke::new(1.5_f32, grip),
        );
    }
}

struct ValueLensApp {
    state: AppState,
    analysis: AnalysisRuntime,
    /// Image zoom/pan per stable compare-slot id; container size is native.
    views: HashMap<u8, ViewState>,
    overlay: OverlayPanel,
    textures: TextureSet,
    notices: Vec<Notice>,
    gesture: GestureGuard,
    topmost_style_applied: bool,
    seen_recomputes: u64,
    trim_working_set_at: Option<std::time::Instant>,
    pan_gesture: Option<PanGesture>,
    /// Measured height of the foreground window bar from the top edge. The
    /// canvas and compare grid begin below this, never underneath it.
    toolbar_height: f32,
    /// Set while the primary button is held on an outer window edge/corner.
    /// The actual resize loop is native (`ViewportCommand::BeginResize`).
    container_resize_direction: Option<ResizeDirection>,
}

impl ValueLensApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let _ = cc;
        Self {
            state: AppState::new(),
            analysis: AnalysisRuntime::default(),
            views: HashMap::new(),
            overlay: OverlayPanel::default(),
            textures: TextureSet::default(),
            notices: Vec::new(),
            gesture: GestureGuard::default(),
            topmost_style_applied: false,
            seen_recomputes: 0,
            // Let the first frames settle (font atlas, GL context) and then
            // ask Windows once to trim the idle working set. This keeps the
            // empty startup residency within the memory budget without
            // trimming on every frame or while an analysis is running.
            trim_working_set_at: Some(std::time::Instant::now() + Duration::from_millis(1200)),
            pan_gesture: None,
            toolbar_height: CONTENT_TOP_INSET,
            container_resize_direction: None,
        }
    }

    /// Debug-build-only hook used by the UI smoke screenshots. It is compiled
    /// out of release binaries and never changes normal startup behaviour.
    #[cfg(debug_assertions)]
    fn apply_ui_smoke_setup(&mut self) {
        let Some(spec) = std::env::var_os("VL_UI_SMOKE") else {
            return;
        };
        let spec = spec.to_string_lossy();
        let wants = |name: &str| spec.split(',').any(|part| part.trim() == name);
        if wants("compare") {
            self.state.set_compare_mode(true);
            if wants("fill") {
                while self.state.slots.len() < 5 && self.state.add_compare_slot(None).is_some() {}
            }
            let _ = self.state.focus_slot(0);
        }
        if wants("panel") {
            self.overlay = OverlayPanel::default();
            self.overlay.open_at(Pos2::new(300.0, 170.0));
        }
    }

    /// Cancels analysis and releases every image, mask, texture, view, draft
    /// and banner. Called immediately before a user-requested close and again
    /// from `on_exit` for Alt+F4 / taskbar closes.
    fn release_resources(&mut self) {
        self.analysis.pause();
        self.state.clear_memory();
        self.textures.clear();
        self.views.clear();
        self.notices.clear();
        self.overlay = OverlayPanel::default();
        self.pan_gesture = None;
        self.container_resize_direction = None;
    }

    fn import_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut imported_any = false;
        for path in paths {
            imported_any |= import_file_path(&path, &mut self.state, &mut self.notices);
        }
        if imported_any && self.state.active_item().is_some() {
            // A slot may have been pointed at a new document while an older
            // analysis was still running; cancel it before driving the new key.
            self.analysis.pause();
            self.views.clear();
            self.pan_gesture = None;
            self.container_resize_direction = None;
        }
    }

    #[cfg(windows)]
    fn choose_files_with_dialog(&mut self, frame: &eframe::Frame) {
        let owner = frame
            .window_handle()
            .ok()
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as isize),
                _ => None,
            });
        match crate::io::file_dialog::pick_files(owner) {
            Ok(paths) => self.import_paths(paths),
            Err(message) => self.notices.push(Notice::error(message)),
        }
    }

    fn show_existing_pdf_page(&mut self, target: &PdfPageRef) -> bool {
        if let Some(index) = self.state.items.iter().position(|item| {
            item.pdf.as_ref().is_some_and(|pdf| {
                pdf.path == target.path
                    && pdf.page_index == target.page_index
                    && pdf.page_count == target.page_count
            })
        }) {
            if !self.state.focus_document(index) {
                return false;
            }
            // The focused slot now points at another document; drop any
            // in-flight analysis and view state for its previous page.
            self.analysis.pause();
            self.views.clear();
            self.pan_gesture = None;
            self.container_resize_direction = None;
            return true;
        }
        false
    }

    fn open_pdf_page(&mut self, target: &PdfPageRef) {
        if self.show_existing_pdf_page(target) {
            return;
        }
        match decode::open_pdf_page(&target.path, &target.file_name, target.page_index) {
            Ok(OpenedDocument::PdfPage { pdf, image }) => {
                let display_name = pdf.display_name();
                let source_id = crate::source_id_for_pdf_page(&pdf.path, pdf.page_index);
                self.analysis.pause();
                self.state.replace_focused_document(
                    DocItem::new(source_id, display_name, image).pdf_page(pdf),
                );
                self.views.clear();
                self.pan_gesture = None;
                self.container_resize_direction = None;
            }
            Ok(OpenedDocument::Image { .. }) => {
                self.notices.push(Notice::error(
                    "The PDF route returned an unexpected non-PDF result.".to_owned(),
                ));
            }
            Err(DecodeOutcome::Error(message)) => self.notices.push(Notice::error(message)),
            Err(DecodeOutcome::NeedsExportHint(message)) => {
                self.notices.push(Notice::export_hint(message));
            }
            Err(DecodeOutcome::Ready(_)) => {
                self.notices.push(Notice::error(
                    "The PDF route returned an unexpected outcome.".to_owned(),
                ));
            }
        }
    }

    /// Closes one comparison tile and immediately cancels the background job,
    /// releases its cached masks, GPU textures, view state and text drafts.
    fn close_slot(&mut self, index: usize) {
        let Some(slot) = self.state.slots.get(index) else {
            return;
        };
        let slot_id = slot.slot_id;
        self.analysis.discard_slot(slot_id);
        self.state.remove_slot(index);
        self.views.remove(&slot_id);
        self.pan_gesture = None;
        self.container_resize_direction = None;
        // `TextureSet::sync` at the end of this frame retains only the live
        // visible keys, dropping this slot's GPU copies immediately.
    }

    /// Drops view/pan state whose slot disappeared (for example compare mode
    /// was switched off and all but the focused tile were removed).
    fn prune_layout_state(&mut self) {
        let live: HashSet<u8> = self.state.slots.iter().map(|slot| slot.slot_id).collect();
        self.views.retain(|slot_id, _| live.contains(slot_id));
        if self
            .pan_gesture
            .as_ref()
            .is_some_and(|gesture| !live.contains(&gesture.slot_id))
        {
            self.pan_gesture = None;
        }
    }

    fn show_canvas(&mut self, ui: &mut Ui, ctx: &Context) {
        let full_area = ui.available_rect_before_wrap();
        let response = ui.allocate_rect(full_area, Sense::click_and_drag());
        let canvas_layer = ui.layer_id();
        let content_top = (full_area.top() + self.toolbar_height + 8.0)
            .min(full_area.bottom() - 1.0)
            .max(full_area.top());
        let area = Rect::from_min_max(
            Pos2::new(full_area.left(), content_top.max(full_area.top())),
            full_area.max,
        );
        let pointer_hover = ctx.input(|input| input.pointer.hover_pos());
        let pointer_interact = ctx.input(|input| input.pointer.interact_pos());
        let canvas_is_top =
            pointer_hover.and_then(|pointer| ctx.layer_id_at(pointer)) == Some(canvas_layer);

        let (
            primary_down,
            primary_pressed,
            middle_down,
            middle_pressed,
            press_origin,
            primary_clicked,
            double_clicked,
            scroll_delta,
            zoom_delta,
        ) = ctx.input(|input| {
            (
                input.pointer.button_down(PointerButton::Primary),
                input.pointer.primary_pressed(),
                input.pointer.button_down(PointerButton::Middle),
                input.pointer.button_pressed(PointerButton::Middle),
                input.pointer.press_origin(),
                input.pointer.primary_clicked(),
                input.pointer.button_double_clicked(PointerButton::Primary),
                input.smooth_scroll_delta.y,
                input.zoom_delta(),
            )
        });
        let alt_held = ctx.input(|input| input.modifiers.alt);
        let press_position = press_origin.or(pointer_interact);

        if !primary_down {
            self.container_resize_direction = None;
        }
        let resize_hover = if canvas_is_top && self.pan_gesture.is_none() {
            pointer_interact
                .or(pointer_hover)
                .and_then(|pointer| window_resize_direction(pointer, area))
        } else {
            None
        };

        // Container resize: only a primary press on an outer edge/corner
        // starts it. It uses the native non-client loop and never edits the
        // image zoom or pan. A middle press/wheel in the same region remains
        // an image gesture.
        // Alt + primary drag is a window-move gesture that works anywhere on
        // the canvas. It is checked before container resizing or image panning
        // so those gestures cannot also start. The native StartDrag loop then
        // moves the borderless window just like dragging the title bar.
        if alt_held && primary_pressed && canvas_is_top {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            self.container_resize_direction = None;
            self.pan_gesture = None;
        }

        if primary_pressed
            && canvas_is_top
            && !alt_held
            && self.container_resize_direction.is_none()
            && self.pan_gesture.is_none()
        {
            if let Some(direction) =
                press_position.and_then(|position| window_resize_direction(position, area))
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
                self.container_resize_direction = Some(direction);
                self.pan_gesture = None;
            }
        }

        // Collect the exact visible cells before any interaction mutates the
        // per-slot views. Every cell carries its own full cache key.
        let visible_indices = self.state.visible_slot_indices();
        let compare_mode = self.state.compare_mode;
        let cell_rects = if compare_mode {
            overlay::compare_grid_layout(area, visible_indices.len())
        } else {
            Vec::new()
        };
        let mut cells = Vec::with_capacity(visible_indices.len());
        for (position, slot_index) in visible_indices.into_iter().enumerate() {
            let Some(slot) = self.state.slots.get(slot_index) else {
                continue;
            };
            let Some(item) = self.state.items.get(slot.doc_idx) else {
                continue;
            };
            let Some(key) = self.state.key_for_slot(slot_index) else {
                continue;
            };
            let (cell_rect, content_rect) = if compare_mode {
                let Some(cell_rect) = cell_rects.get(position).copied() else {
                    continue;
                };
                (cell_rect, overlay::grid_cell_content(cell_rect))
            } else {
                (area, area)
            };
            let base_size = fitted_size(item.image.width, item.image.height, content_rect.size());
            let view = self.views.get(&slot.slot_id).copied().unwrap_or_default();
            cells.push(CanvasCell {
                slot_index,
                slot_id: slot.slot_id,
                cell_rect,
                content_rect,
                key,
                source_id: item.source_id,
                base_center: content_rect.center(),
                base_size,
                view,
            });
        }

        let hovered_cell = if canvas_is_top {
            pointer_interact.and_then(|pointer| {
                cells
                    .iter()
                    .position(|cell| cell.cell_rect.contains(pointer))
            })
        } else {
            None
        };
        let hovered_content = if canvas_is_top {
            pointer_interact.and_then(|pointer| {
                cells
                    .iter()
                    .position(|cell| cell.content_rect.contains(pointer))
            })
        } else {
            None
        };

        // Clicking a tile focuses it for parameter edits. The per-slot view is
        // preserved, so focusing another tile never scrambles its zoom/pan.
        if compare_mode
            && primary_pressed
            && canvas_is_top
            && self.container_resize_direction.is_none()
        {
            if let Some(cell_index) = hovered_cell {
                let cell = cells[cell_index];
                let pressed_close = press_position
                    .is_some_and(|pointer| compare_close_rect(cell.cell_rect).contains(pointer));
                if !pressed_close {
                    let _ = self.state.focus_slot(cell.slot_index);
                }
            }
        }

        // Wheel / pinch is purely image-internal zoom, anchored at the pointer
        // of the hovered tile. It does not move or resize the window.
        let raw_zoom_factor = if zoom_delta.is_finite() && zoom_delta > 0.0 {
            zoom_delta
        } else {
            1.0
        };
        let scroll_zoom_factor = if scroll_delta.is_finite() {
            (scroll_delta * 0.0015).exp()
        } else {
            1.0
        };
        let zoom_factor = raw_zoom_factor * scroll_zoom_factor;
        if canvas_is_top && (zoom_factor - 1.0).abs() > f32::EPSILON {
            if let Some(cell_index) = hovered_content.or(hovered_cell) {
                let cell = &mut cells[cell_index];
                let pointer = pointer_interact.unwrap_or(cell.content_rect.center());
                zoom_view_about(
                    &mut cell.view,
                    cell.content_rect.center(),
                    pointer,
                    zoom_factor,
                );
                self.views.insert(cell.slot_id, cell.view);
            }
        }

        // Start image panning only from the image content itself, never from
        // a header, the outer resize strip, or a foreground control.
        if self.pan_gesture.is_none() && self.container_resize_direction.is_none() && canvas_is_top
        {
            let start = if primary_down && primary_pressed && !alt_held {
                Some((PointerButton::Primary, press_position))
            } else if middle_down && middle_pressed {
                Some((PointerButton::Middle, press_position))
            } else {
                None
            };
            if let (Some((button, Some(origin))), Some(cell_index)) = (start, hovered_content) {
                let cell = cells[cell_index];
                self.pan_gesture = Some(PanGesture {
                    slot_id: cell.slot_id,
                    button,
                    start_pointer: origin,
                    start_pan: cell.view.pan,
                });
            }
        }

        if let Some(gesture) = self.pan_gesture {
            let button_down = match gesture.button {
                PointerButton::Primary => primary_down,
                PointerButton::Middle => middle_down,
                _ => false,
            };
            if button_down {
                if let Some(cell_index) = cells
                    .iter()
                    .position(|cell| cell.slot_id == gesture.slot_id)
                {
                    if let Some(pointer) = pointer_hover.or(pointer_interact) {
                        let view = &mut cells[cell_index].view;
                        view.pan = gesture.start_pan + (pointer - gesture.start_pointer);
                        self.views.insert(gesture.slot_id, *view);
                    }
                } else {
                    self.pan_gesture = None;
                }
            } else {
                self.pan_gesture = None;
            }
        }

        if double_clicked && canvas_is_top {
            if let Some(cell_index) = hovered_content.or(hovered_cell) {
                let view = ViewState::default();
                cells[cell_index].view = view;
                self.views.insert(cells[cell_index].slot_id, view);
                self.pan_gesture = None;
            }
        }

        let painter = ui.painter_at(full_area);
        if cells.is_empty() {
            overlay::paint_empty_hint(&painter, area);
        }

        // Draw every visible tile. Clipping each image to its own content
        // rectangle ensures a zoomed tile can never bleed into a neighbour.
        for cell in &cells {
            let focused = cell.slot_index == self.state.focused_slot;
            if compare_mode {
                let background = if focused {
                    Color32::from_rgb(34, 36, 43)
                } else {
                    Color32::from_rgb(27, 29, 35)
                };
                painter.rect_filled(cell.cell_rect, 5.0, background);
                let border = if focused {
                    Stroke::new(2.0_f32, Color32::from_rgb(235, 188, 96))
                } else {
                    Stroke::new(1.0_f32, Color32::from_rgb(67, 73, 88))
                };
                painter.rect_stroke(cell.cell_rect, 5.0, border);

                if let Some(slot) = self.state.slots.get(cell.slot_index) {
                    if let Some(item) = self.state.items.get(slot.doc_idx) {
                        let name = format!("{}  {}", cell.slot_index + 1, item.display_name);
                        let available = (cell.cell_rect.width() - 46.0).max(12.0);
                        let shown = overlay::fit_filename(ctx, &name, available);
                        painter.text(
                            Pos2::new(
                                cell.cell_rect.left() + 10.0,
                                cell.cell_rect.top() + overlay::COMPARE_HEADER_HEIGHT * 0.5,
                            ),
                            Align2::LEFT_CENTER,
                            shown,
                            FontId::proportional(13.5),
                            if focused {
                                Color32::from_rgb(248, 222, 172)
                            } else {
                                Color32::from_rgb(196, 203, 218)
                            },
                        );
                    }
                }

                let close = compare_close_rect(cell.cell_rect);
                let close_hovered = pointer_hover.is_some_and(|pointer| close.contains(pointer));
                if close_hovered {
                    painter.rect_filled(
                        close,
                        3.0,
                        Color32::from_rgba_unmultiplied(185, 72, 78, 110),
                    );
                }
                painter.text(
                    close.center(),
                    Align2::CENTER_CENTER,
                    "×",
                    FontId::proportional(16.0),
                    if close_hovered {
                        Color32::from_rgb(255, 241, 241)
                    } else {
                        Color32::from_rgb(170, 179, 198)
                    },
                );
            }

            let cell_painter = ui.painter_at(cell.content_rect);
            let target = cell.display_rect();
            if let Some(original) = self.textures.original(cell.source_id) {
                cell_painter.image(original.id(), target, full_texture_uv(), Color32::WHITE);
            }
            if let Some(slot) = self.state.slots.get(cell.slot_index) {
                // The CPU mask must exist for this exact key and the GPU
                // texture must have been loaded under the same key. A late or
                // older result is never painted for this tile.
                if self.state.cache.contains_key(&cell.key) {
                    if let Some(mask) = self.textures.mask(&cell.key) {
                        let opacity = match slot.overlay_mode {
                            OverlayMode::InPlace => 1.0,
                            OverlayMode::Mask => self.overlay.mask_strength,
                        };
                        overlay::paint_analysis_layer(&cell_painter, target, mask, opacity);
                    }
                }
            }
        }

        // Draw a very light outer frame/grip after painting. Container resize
        // remains a window-frame operation only; no image-corner handles or
        // wheel listeners share this state.
        paint_resize_frame(
            &painter,
            full_area,
            self.container_resize_direction.is_some() || resize_hover.is_some(),
        );

        if primary_pressed && canvas_is_top && self.container_resize_direction.is_none()
            || response.clicked()
            || response.secondary_clicked()
            || response.dragged_by(PointerButton::Middle)
            || response.dragged_by(PointerButton::Primary)
        {
            clear_widget_keyboard_focus(ctx);
        }
        // No Ctrl+Z / Ctrl+Y / Ctrl+Shift+Z consumer exists anywhere in this
        // application. Since egui only sees events while Value Lens is focused,
        // history/reply shortcuts are left completely unclaimed.

        if self
            .gesture
            .secondary_click_allowed(ctx, &response, canvas_layer, area)
        {
            if let Some(cell_index) = hovered_cell {
                let _ = self.state.focus_slot(cells[cell_index].slot_index);
            }
            if let Some(pointer) = pointer_interact {
                self.overlay.open_at(pointer);
            }
            // The right-click is handled after this frame's tiles and top bar
            // were painted. Request another frame so a newly focused tile,
            // its filename and its saved parameters are drawn immediately
            // even if the pointer does not move again.
            ctx.request_repaint();
        }

        // The per-tile × removes only that comparison slot. It is unrelated
        // to the single window Close control in the top bar.
        if compare_mode && primary_clicked && canvas_is_top {
            if let Some(pointer) = pointer_interact {
                if let Some(cell) = cells
                    .iter()
                    .find(|cell| compare_close_rect(cell.cell_rect).contains(pointer))
                {
                    self.close_slot(cell.slot_index);
                    // Closing happens after the grid was painted; rebuild it
                    // (and the top bar's slot count) on the next frame.
                    ctx.request_repaint();
                }
            }
        }

        // Cursor feedback reflects the active mode, not just pointer shape.
        if alt_held && canvas_is_top {
            ctx.set_cursor_icon(CursorIcon::Grab);
        } else if let Some(direction) = self.container_resize_direction.or(resize_hover) {
            ctx.set_cursor_icon(resize_cursor(direction));
        } else if self.pan_gesture.is_some() {
            ctx.set_cursor_icon(CursorIcon::Grabbing);
        } else if let Some(cell_index) = hovered_cell {
            let on_close = pointer_interact.is_some_and(|pointer| {
                compare_close_rect(cells[cell_index].cell_rect).contains(pointer)
            });
            if compare_mode && on_close {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            } else if hovered_content.is_some() {
                ctx.set_cursor_icon(CursorIcon::Grab);
            }
        }
    }
}

impl eframe::App for ValueLensApp {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        if !self.topmost_style_applied {
            self.topmost_style_applied = apply_topmost_style(frame);
        }

        // A minimised or hidden window is not allowed to keep the CPU/GPU busy.
        // The event loop may not call update again until restore, so cancel
        // the worker, drop analysis textures and reset transient gestures here.
        if window_is_inactive(ctx, frame) {
            self.analysis.pause();
            self.textures.drop_masks();
            self.gesture = GestureGuard::default();
            self.pan_gesture = None;
            self.container_resize_direction = None;
            return;
        }

        self.gesture.begin_frame(ctx);
        if import_dropped_files(ctx, &mut self.state, &mut self.notices) {
            self.analysis.pause();
            self.views.clear();
            self.pan_gesture = None;
            self.container_resize_direction = None;
        }

        // Poll finished work and make sure textures match the exact visible
        // keys before drawing the controls/canvas.
        self.analysis.drive(ctx, &mut self.state);
        self.textures.sync(ctx, &self.state);

        let (switcher_action, toolbar_height) = overlay::show_item_switcher(ctx, &mut self.state);
        self.toolbar_height = toolbar_height;
        match switcher_action {
            SwitcherAction::None => {}
            SwitcherAction::FocusedDocument => {
                // Same slot id, new document/page: cancel just that slot's
                // old job, keep other tiles' jobs alive and reset only its
                // image view. The old document's cache was purged by state.
                if let Some(slot) = self.state.focused_slot() {
                    self.analysis.discard_slot(slot.slot_id);
                    self.views.remove(&slot.slot_id);
                }
                self.pan_gesture = None;
            }
            SwitcherAction::FocusedSlot => {}
            SwitcherAction::CompareModeChanged => {
                self.prune_layout_state();
            }
            SwitcherAction::OpenPdfPage(pdf) => {
                self.open_pdf_page(&pdf);
            }
            SwitcherAction::Import => {
                #[cfg(windows)]
                self.choose_files_with_dialog(frame);
                #[cfg(not(windows))]
                self.notices.push(Notice::error(
                    "The native file picker is only available on Windows; drop files instead."
                        .to_owned(),
                ));
            }
            SwitcherAction::Close => {
                self.release_resources();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }

        self.analysis.drive(ctx, &mut self.state);
        self.textures.sync(ctx, &self.state);

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::from_rgb(24, 25, 28)))
            .show(ctx, |ui| self.show_canvas(ui, ctx));

        // Parameter changes, focus changes and slot closes performed by the
        // canvas/panel are driven by the same runtime again at the end of the
        // frame, so the next repaint paints only exact-key results.
        let _panel_changed = self.overlay.show(ctx, &mut self.state);
        self.prune_layout_state();
        self.analysis.drive(ctx, &mut self.state);
        self.textures.sync(ctx, &self.state);
        overlay::show_notices(ctx, &mut self.notices);

        if self.analysis.is_pending() {
            // The worker also wakes us on completion; this short timer keeps
            // the busy state responsive if a frame arrives while it runs.
            ctx.request_repaint_after(Duration::from_millis(30));
        } else {
            // The per-job analysis pool and its scratch buffers are gone now.
            // Wait briefly for slider motion to settle, then ask Windows to
            // trim the idle working set so freed scratch pages are not left
            // resident forever. This is an idle-time trim, never a per-frame
            // hack while a drag is in progress.
            let recomputes = self.state.perf.recompute_count;
            if recomputes != self.seen_recomputes {
                self.seen_recomputes = recomputes;
                self.trim_working_set_at =
                    Some(std::time::Instant::now() + Duration::from_millis(900));
            }
            if let Some(deadline) = self.trim_working_set_at {
                let now = std::time::Instant::now();
                if now >= deadline {
                    trim_process_working_set();
                    self.trim_working_set_at = None;
                } else {
                    ctx.request_repaint_after(deadline.saturating_duration_since(now));
                }
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.release_resources();
    }
}

/// Returns true when the native window is minimised or not visible. The Win32
/// checks cover hidden windows as well; the egui viewport flag is a portable
/// fallback for backends that report it directly.
fn window_is_inactive(ctx: &Context, frame: &eframe::Frame) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
        if let Ok(handle) = frame.window_handle() {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                let hwnd = win32.hwnd.get() as isize;
                // SAFETY: `hwnd` is the live eframe window handle; these
                // queries do not take focus or modify window state.
                let inactive = unsafe { IsIconic(hwnd) != 0 || IsWindowVisible(hwnd) == 0 };
                if inactive {
                    return true;
                }
            }
        }
    }
    ctx.input(|input| input.viewport().minimized.unwrap_or(false))
}

#[cfg(windows)]
fn trim_process_working_set() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    // SAFETY: the pseudo-handle is always valid for the current process. Both
    // bounds are SIZE_T::MAX, the documented "trim unused pages" mode. The
    // process keeps its committed memory and re-faults active pages on the
    // next interaction, which is preferable to leaving transient analysis
    // scratch buffers resident while idle.
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
fn trim_process_working_set() {}

/// Imports files dropped anywhere in the client area.
///
/// Each successfully decoded file is appended to the at-most-five-slot
/// comparison list and becomes active. In default single view the main slot
/// switches; in compare mode imports fill new slots until the hard limit.
/// Decode failures are placed in the non-blocking notice area and never
/// interrupt the UI.
fn import_dropped_files(ctx: &Context, state: &mut AppState, notices: &mut Vec<Notice>) -> bool {
    let dropped = ctx.input(|input| input.raw.dropped_files.clone());
    let mut switched = false;

    for file in dropped {
        let Some(path) = file.path else {
            if !file.name.is_empty() {
                notices.push(Notice::error(format!(
                    "{}: no local file path is available.",
                    file.name
                )));
            }
            continue;
        };
        switched |= import_file_path(&path, state, notices);
    }

    switched
}

/// Imports one local path (a dropped file or an optional command-line input)
/// and returns true when it became the active document.
fn import_file_path(path: &Path, state: &mut AppState, notices: &mut Vec<Notice>) -> bool {
    match decode::open_document(path) {
        Ok(OpenedDocument::Image {
            display_name,
            image,
        }) => {
            let source_id = source_id_for_path(path);
            state.import_document(DocItem::new(source_id, display_name, image));
            true
        }
        Ok(OpenedDocument::PdfPage { pdf, image }) => {
            let display_name = pdf.display_name();
            let source_id = source_id_for_pdf_page(&pdf.path, pdf.page_index);
            state.import_document(DocItem::new(source_id, display_name, image).pdf_page(pdf));
            true
        }
        Err(DecodeOutcome::Error(message)) => {
            notices.push(Notice::error(message));
            false
        }
        Err(DecodeOutcome::NeedsExportHint(message)) => {
            notices.push(Notice::export_hint(message));
            false
        }
        Err(DecodeOutcome::Ready(_)) => {
            notices.push(Notice::error(
                "The decode route returned an unexpected outcome.".to_owned(),
            ));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch_event(id: u64, phase: TouchPhase) -> Event {
        Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: Pos2::new(20.0, 30.0),
            force: Some(0.5),
        }
    }

    #[test]
    fn touch_or_pen_contact_and_its_debounce_block_right_click_panel() {
        let mut guard = GestureGuard::default();
        assert!(!guard.touch_or_pen_guard_active(1.0));

        guard.observe_event(&touch_event(7, TouchPhase::Start), 1.0);
        assert!(
            guard.touch_or_pen_guard_active(1.0),
            "an active pen/touch contact must be guarded"
        );
        guard.observe_event(&touch_event(7, TouchPhase::End), 1.05);
        assert!(
            guard.touch_or_pen_guard_active(1.10),
            "the synthetic end-of-contact click is still guarded"
        );
        assert!(!guard.touch_or_pen_guard_active(1.40));
    }

    #[test]
    fn a_pen_hover_move_without_contact_is_still_guarded() {
        let mut guard = GestureGuard::default();
        // Some backends only report pen hover as a move; it must not open the
        // right-click parameter panel either.
        guard.observe_event(&touch_event(9, TouchPhase::Move), 2.0);
        assert!(guard.touch_or_pen_guard_active(2.01));
        assert!(!guard.touch_or_pen_guard_active(2.30));
    }

    #[test]
    fn eraser_cancel_and_unfocused_frames_reset_pen_suppression() {
        let mut guard = GestureGuard::default();
        guard.observe_event(&touch_event(11, TouchPhase::Start), 1.0);
        guard.observe_event(&touch_event(11, TouchPhase::Cancel), 1.02);
        assert!(guard.touch_or_pen_guard_active(1.03));
        assert!(!guard.touch_or_pen_guard_active(1.30));

        guard.observe_event(&touch_event(12, TouchPhase::Move), 2.0);
        assert!(guard.touch_or_pen_guard_active(2.01));
        guard.active_touches.clear();
        guard.last_touch_or_pen_event = None;
        assert!(!guard.touch_or_pen_guard_active(2.01));
    }

    #[test]
    fn fitted_size_preserves_aspect_ratio_and_handles_empty_input() {
        let size = fitted_size(2000, 1000, Vec2::new(1000.0, 700.0));
        assert!((size.x / size.y - 2.0).abs() < 0.001);
        assert!(size.x <= 940.0 && size.y <= 658.0);

        let empty = fitted_size(0, 0, Vec2::ZERO);
        assert!(empty.x.is_finite() && empty.y.is_finite());
        assert!(empty.x > 0.0 && empty.y > 0.0);
    }

    #[test]
    fn textures_request_trilinear_mipmaps_to_prevent_moire_stripes() {
        let options = smooth_texture_options();
        assert_eq!(options.mipmap_mode, Some(TextureFilter::Linear));
        assert_eq!(options.magnification, TextureFilter::Linear);
        assert_eq!(options.minification, TextureFilter::Linear);
    }

    #[test]
    fn outer_edges_and_corners_resize_but_the_image_interior_does_not() {
        let area = Rect::from_min_max(Pos2::new(10.0, 86.0), Pos2::new(910.0, 686.0));
        assert_eq!(
            window_resize_direction(area.left_top() + Vec2::new(2.0, 2.0), area),
            Some(ResizeDirection::NorthWest)
        );
        assert_eq!(
            window_resize_direction(area.right_top() + Vec2::new(-2.0, 2.0), area),
            Some(ResizeDirection::NorthEast)
        );
        assert_eq!(
            window_resize_direction(area.left_bottom() + Vec2::new(2.0, -2.0), area),
            Some(ResizeDirection::SouthWest)
        );
        assert_eq!(
            window_resize_direction(area.right_bottom() + Vec2::new(-2.0, -2.0), area),
            Some(ResizeDirection::SouthEast)
        );
        assert_eq!(
            window_resize_direction(Pos2::new(area.center().x, area.top() + 2.0), area),
            Some(ResizeDirection::North)
        );
        assert_eq!(
            window_resize_direction(Pos2::new(area.center().x, area.bottom() - 2.0), area),
            Some(ResizeDirection::South)
        );
        assert_eq!(
            window_resize_direction(Pos2::new(area.left() + 2.0, area.center().y), area),
            Some(ResizeDirection::West)
        );
        assert_eq!(
            window_resize_direction(Pos2::new(area.right() - 2.0, area.center().y), area),
            Some(ResizeDirection::East)
        );
        assert_eq!(window_resize_direction(area.center(), area), None);
        assert_eq!(
            window_resize_direction(Pos2::new(area.left() + 80.0, area.bottom() - 80.0), area),
            None
        );
        assert_eq!(
            window_resize_direction(Pos2::new(area.right() + 4.0, area.center().y), area),
            None
        );
    }

    #[test]
    fn wheel_zoom_changes_only_zoom_and_pan_around_the_anchor() {
        let center = Pos2::new(300.0, 220.0);
        let pointer = Pos2::new(360.0, 270.0);
        let mut view = ViewState::default();
        let before = (pointer - (center + view.pan)) / view.zoom;
        zoom_view_about(&mut view, center, pointer, 2.0_f32);
        assert!((view.zoom - 2.0_f32).abs() < 1e-6);
        let after = (pointer - (center + view.pan)) / view.zoom;
        assert!((before.x - after.x).abs() < 1e-4);
        assert!((before.y - after.y).abs() < 1e-4);

        // A pinch-like factor clamps at the same bounds as wheel zoom.
        zoom_view_about(&mut view, center, pointer, 1e9_f32);
        assert_eq!(view.zoom, MAX_ZOOM);
        zoom_view_about(&mut view, center, pointer, 1e-9_f32);
        assert_eq!(view.zoom, MIN_ZOOM);
        let pan_before = view.pan;
        zoom_view_about(&mut view, center, pointer, f32::NAN);
        assert_eq!(view.pan, pan_before);
    }

    #[test]
    fn compare_close_buttons_sit_in_the_header_not_in_the_image_area() {
        let cell = Rect::from_min_max(Pos2::new(20.0, 100.0), Pos2::new(320.0, 380.0));
        let close = compare_close_rect(cell);
        assert!(cell.contains_rect(close));
        assert!(!overlay::grid_cell_content(cell).intersects(close));
        assert!(close.center().x > cell.center().x);
    }

    #[test]
    fn designed_window_icon_decodes_to_transparent_rgba() {
        let icon = load_window_icon().expect("the embedded design icon must decode");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        let alpha = |x: usize, y: usize| icon.rgba[(y * 256 + x) * 4 + 3];
        // The original artwork had an opaque white canvas. The shipped icon
        // has real transparency outside the rounded tile...
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(255, 0), 0);
        assert_eq!(alpha(0, 255), 0);
        assert_eq!(alpha(255, 255), 0);
        // ...while the dark tile and the white V / lens mark stay opaque.
        assert_eq!(alpha(128, 128), 255);
        assert!(icon
            .rgba
            .chunks_exact(4)
            .any(|pixel| pixel[3] == 255 && pixel[0] > 240 && pixel[1] > 240));
        assert!(icon
            .rgba
            .chunks_exact(4)
            .any(|pixel| pixel[3] == 255 && pixel[0] < 40 && pixel[1] < 40));
    }
}
