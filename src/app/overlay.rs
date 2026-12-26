//! Floating controls, the borderless-window bar, the compare grid and
//! non-blocking notices.
//!
//! All controls are ordinary egui widgets inside the application window.
//! Nothing here opens a native modal dialog or registers a system hotkey.

use std::path::PathBuf;

use eframe::egui::{
    self, Align, Align2, Color32, Context, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Id, Key, Layout, Order, Painter, Pos2, Rect, RichText, Sense, Slider, TextEdit, TextureHandle,
    Ui, Vec2,
};

use crate::analysis::value::{MAX_LEVELS, MIN_LEVELS};
use crate::io::decode::{drop_hint, PdfPageRef};
use crate::{AppState, OverlayMode, MAX_COMPARE_SLOTS};

/// What the user activated in the top bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitcherAction {
    None,
    /// Previous/next (or another document choice) re-pointed the focused
    /// slot at another already decoded document.
    FocusedDocument,
    /// A compare-grid cell became the focused slot. Its document did not
    /// change, only which tile receives parameter edits and is highlighted.
    FocusedSlot,
    /// The manual compare-mode switch was toggled.
    CompareModeChanged,
    /// A previous/next page of the active PDF should be displayed.
    OpenPdfPage(PdfPageRef),
    /// The user clicked the single Import control.
    Import,
    /// The user clicked the single window Close control.
    Close,
}

/// A text draft for one directly editable numeric parameter.
///
/// `dirty` is deliberately separate from the slot value: typing does not
/// change analysis until Enter or focus loss. Slider drags write the slot
/// immediately and replace the draft, so a stale blur commit cannot overwrite
/// a newer slider position.
#[derive(Debug, Clone)]
struct NumberDraft {
    slot_id: u8,
    text: String,
    dirty: bool,
}

impl NumberDraft {
    fn new(slot_id: u8, text: String) -> Self {
        Self {
            slot_id,
            text,
            dirty: false,
        }
    }
}

/// State of the right-click parameter panel.
#[derive(Debug, Clone)]
pub struct OverlayPanel {
    pub open: bool,
    /// Last known top-left position, updated after the user drags the panel.
    pub position: Option<Pos2>,
    /// Opacity of the analysed layer in [`OverlayMode::Mask`].
    pub mask_strength: f32,
    levels_draft: Option<NumberDraft>,
    abstraction_draft: Option<NumberDraft>,
    mask_draft: Option<NumberDraft>,
}

impl Default for OverlayPanel {
    fn default() -> Self {
        Self {
            open: false,
            position: None,
            mask_strength: 0.55,
            levels_draft: None,
            abstraction_draft: None,
            mask_draft: None,
        }
    }
}

/// Width of every directly editable numeric field in the parameter panel.
/// All fields share this width and are right-aligned inside it, so the digits
/// of Levels, Abstraction and Mask strength end on the same vertical line.
const PARAM_FIELD_WIDTH: f32 = 56.0;

/// Toolbar width at which the full single-row layout is kept unchanged.
/// It corresponds to the old 680-point minimum window (680 - 24 margin).
/// Narrower windows get the wrapped toolbar instead of clamping the window.
const TOOLBAR_SINGLE_ROW_MIN_WIDTH: f32 = 656.0;
/// Below this compact width the filename gets no line of its own, keeping
/// the wrapped toolbar shallow enough to leave canvas visible at the
/// smallest supported window height.
const TOOLBAR_COMPACT_FILENAME_MIN_WIDTH: f32 = 300.0;

/// Renders one parameter row: a left-aligned label (with optional short hint)
/// and a right-aligned control anchored to the panel's right edge. Every row
/// uses the same layout, which keeps all numeric fields in one column even
/// when labels and hints have different lengths.
fn parameter_row(
    ui: &mut egui::Ui,
    label: &str,
    hint: Option<&str>,
    add_control: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> egui::Response {
    let row_height = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), row_height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(label);
            if let Some(hint) = hint {
                ui.label(RichText::new(hint).small().weak());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| add_control(ui))
                .inner
        },
    )
    .inner
}

/// Parses a directly entered value-layer count.
///
/// Decimal input is rounded to the nearest integer, finite values outside
/// `2..=15` are clamped, and non-numeric / NaN input leaves the current
/// committed value untouched. Empty input is therefore a cancel-on-blur, not
/// an accidental switch to a different value.
pub fn parse_levels_input(text: &str, current: u8) -> u8 {
    match text.trim().parse::<f32>() {
        Ok(value) if !value.is_nan() => {
            (value.round() as i32).clamp(i32::from(MIN_LEVELS), i32::from(MAX_LEVELS)) as u8
        }
        _ => current.clamp(MIN_LEVELS, MAX_LEVELS),
    }
}

/// Clamps and rounds an abstraction value to the millesimal precision shown
/// in the direct input. The slider uses hundredths; both commit to the same
/// slot field and therefore to the same cache-bucket calculation.
pub fn normalize_abstraction(value: f32) -> f32 {
    let clamped = value.clamp(0.0, 1.0);
    let rounded = ((f64::from(clamped) * 1000.0).round() / 1000.0) as f32;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Parses a directly entered shape-abstraction value in `0.0..=1.0`.
///
/// Out-of-range finite values and infinities clamp to the nearest endpoint.
/// NaN and malformed text keep the last committed value.
pub fn parse_abstraction_input(text: &str, current: f32) -> f32 {
    match text.trim().parse::<f32>() {
        Ok(value) if !value.is_nan() => normalize_abstraction(value),
        _ => normalize_abstraction(current),
    }
}

/// Canonical text for a committed abstraction value (up to three decimals,
/// without insignificant trailing zeros). Keeping this identical to what the
/// direct input accepts is what lets a slider drag and a later blur agree.
pub fn format_abstraction(value: f32) -> String {
    let text = format!("{:.3}", normalize_abstraction(value));
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

impl OverlayPanel {
    /// Opens the panel at the right-click position.
    pub fn open_at(&mut self, position: Pos2) {
        self.open = true;
        self.position = Some(position);
    }

    /// Commits a dirty draft if its field is being hidden or the window lost
    /// focus. Normal in-panel blur is handled while the widget is rendered.
    fn settle_hidden_drafts(&mut self, state: &mut AppState, window_focused: bool) -> bool {
        let focused_id = state.focused_slot().map(|slot| slot.slot_id);
        let force = !self.open || !window_focused;
        let mut changed = false;

        let levels_id = self.levels_draft.as_ref().map(|draft| draft.slot_id);
        if let Some(slot_id) = levels_id {
            if force || Some(slot_id) != focused_id {
                if let Some(draft) = self.levels_draft.as_mut() {
                    if draft.dirty {
                        if let Some(slot) = state.slots.iter_mut().find(|s| s.slot_id == slot_id) {
                            let value = parse_levels_input(&draft.text, slot.levels);
                            if value != slot.levels {
                                slot.levels = value;
                                changed = true;
                            }
                        }
                    }
                }
                // The next frame starts from the committed slot value; a
                // removed slot simply drops its draft.
                self.levels_draft = None;
            }
        }

        let abstraction_id = self.abstraction_draft.as_ref().map(|draft| draft.slot_id);
        if let Some(slot_id) = abstraction_id {
            if force || Some(slot_id) != focused_id {
                if let Some(draft) = self.abstraction_draft.as_mut() {
                    if draft.dirty {
                        if let Some(slot) = state.slots.iter_mut().find(|s| s.slot_id == slot_id) {
                            let value = parse_abstraction_input(&draft.text, slot.abstraction);
                            if value.to_bits() != slot.abstraction.to_bits() {
                                slot.abstraction = value;
                                changed = true;
                            }
                        }
                    }
                }
                self.abstraction_draft = None;
            }
        }

        // Mask strength belongs to the floating panel itself rather than to
        // a slot, so it only settles when the panel/window is hidden. Its
        // text is kept in sync with the slider in the same way as the two
        // slot parameters above.
        if force {
            if let Some(mut draft) = self.mask_draft.take() {
                if draft.dirty {
                    let value = parse_abstraction_input(&draft.text, self.mask_strength);
                    if value.to_bits() != self.mask_strength.to_bits() {
                        self.mask_strength = value;
                        changed = true;
                    }
                }
                draft.text = format_abstraction(self.mask_strength);
                draft.dirty = false;
                self.mask_draft = Some(draft);
            }
        }

        changed
    }

    /// Draws the floating parameter panel. Returns whether a control changed.
    pub fn show(&mut self, ctx: &Context, state: &mut AppState) -> bool {
        let window_focused = ctx.input(|input| input.focused);
        let mut changed = self.settle_hidden_drafts(state, window_focused);
        if !self.open {
            return changed;
        }

        let screen = ctx.screen_rect();
        let panel_width = 304.0;
        let panel_height = 388.0;
        let max_x = (screen.right() - panel_width).max(screen.left());
        let max_y = (screen.bottom() - panel_height).max(screen.top());
        let requested = self.position.unwrap_or_else(|| screen.center());
        let position = Pos2::new(
            requested.x.clamp(screen.left(), max_x),
            requested.y.clamp(screen.top(), max_y),
        );

        let mut open = self.open;
        let response = egui::Window::new("Value Lens - Parameters")
            .id(Id::new("vl-parameter-panel"))
            .open(&mut open)
            .current_pos(position)
            .collapsible(false)
            .resizable(false)
            .default_width(panel_width)
            .constrain(true)
            .show(ctx, |ui| {
                // Every slider spans the panel's full inner width and shows
                // its value only in the aligned numeric field above it. The
                // old inline knob value / trailing text labels made the
                // numbers appear at different x positions on each row.
                let panel_inner = ui.available_width().max(160.0);
                ui.spacing_mut().slider_width = (panel_inner - 2.0).max(80.0);
                if let Some(slot) = state.focused_slot_mut() {
                    let slot_id = slot.slot_id;

                    ui.label(RichText::new("Value layers").strong());
                    if self
                        .levels_draft
                        .as_ref()
                        .is_none_or(|draft| draft.slot_id != slot_id)
                    {
                        self.levels_draft =
                            Some(NumberDraft::new(slot_id, slot.levels.to_string()));
                    }
                    let mut levels_draft = self.levels_draft.take().expect("draft was ensured");
                    let levels_text_response = parameter_row(
                        ui,
                        "Levels",
                        Some("2 = black / white"),
                        |ui| {
                            ui.add(
                                TextEdit::singleline(&mut levels_draft.text)
                                    .id(Id::new("vl-levels-input"))
                                    .font(egui::TextStyle::Monospace)
                                    .horizontal_align(Align::RIGHT)
                                    .desired_width(PARAM_FIELD_WIDTH)
                                    .char_limit(10),
                            )
                        },
                    );

                    let mut levels_slider_value = slot.levels;
                    let levels_slider_changed = ui
                        .add(
                            Slider::new(&mut levels_slider_value, MIN_LEVELS..=MAX_LEVELS)
                                .integer()
                                .show_value(false),
                        )
                        .changed();
                    if !levels_slider_changed && levels_text_response.changed() {
                        levels_draft.dirty = true;
                    }
                    if levels_slider_changed {
                        // Slider interaction wins over a simultaneous blur of
                        // the text field: no old text may overwrite this value.
                        slot.levels = levels_slider_value.clamp(MIN_LEVELS, MAX_LEVELS);
                        levels_draft.text = slot.levels.to_string();
                        levels_draft.dirty = false;
                        changed = true;
                    } else if levels_draft.dirty
                        && (!levels_text_response.has_focus() || !window_focused)
                    {
                        // Enter in a single-line TextEdit removes focus, and
                        // clicking elsewhere / leaving the window also lands
                        // here. Typing alone never reaches this branch.
                        let value = parse_levels_input(&levels_draft.text, slot.levels);
                        if value != slot.levels {
                            slot.levels = value;
                            changed = true;
                        }
                        levels_draft.text = slot.levels.to_string();
                        levels_draft.dirty = false;
                    }
                    self.levels_draft = Some(levels_draft);

                    ui.add_space(6.0);
                    ui.label(RichText::new("Shape simplification").strong());
                    if self
                        .abstraction_draft
                        .as_ref()
                        .is_none_or(|draft| draft.slot_id != slot_id)
                    {
                        self.abstraction_draft = Some(NumberDraft::new(
                            slot_id,
                            format_abstraction(slot.abstraction),
                        ));
                    }
                    let mut abstraction_draft =
                        self.abstraction_draft.take().expect("draft was ensured");
                    let abstraction_text_response = parameter_row(
                        ui,
                        "Abstraction",
                        Some("higher = simpler"),
                        |ui| {
                            ui.add(
                                TextEdit::singleline(&mut abstraction_draft.text)
                                    .id(Id::new("vl-abstraction-input"))
                                    .font(egui::TextStyle::Monospace)
                                    .horizontal_align(Align::RIGHT)
                                    .desired_width(PARAM_FIELD_WIDTH)
                                    .char_limit(12),
                            )
                        },
                    );

                    let mut abstraction_slider_value = slot.abstraction;
                    let abstraction_slider_changed = ui
                        .add(
                            Slider::new(&mut abstraction_slider_value, 0.0..=1.0)
                                .step_by(0.01)
                                .fixed_decimals(2)
                                .show_value(false),
                        )
                        .changed();
                    if !abstraction_slider_changed && abstraction_text_response.changed() {
                        abstraction_draft.dirty = true;
                    }
                    if abstraction_slider_changed {
                        let value = normalize_abstraction(abstraction_slider_value);
                        // The slider is a hundredth-step control; do not let
                        // f32 noise create a different displayed value.
                        let value = (value * 100.0).round() / 100.0;
                        slot.abstraction = value.clamp(0.0, 1.0);
                        abstraction_draft.text = format_abstraction(slot.abstraction);
                        abstraction_draft.dirty = false;
                        changed = true;
                    } else if abstraction_draft.dirty
                        && (!abstraction_text_response.has_focus() || !window_focused)
                    {
                        let value =
                            parse_abstraction_input(&abstraction_draft.text, slot.abstraction);
                        if value.to_bits() != slot.abstraction.to_bits() {
                            slot.abstraction = value;
                            changed = true;
                        }
                        abstraction_draft.text = format_abstraction(slot.abstraction);
                        abstraction_draft.dirty = false;
                    }
                    self.abstraction_draft = Some(abstraction_draft);

                    ui.separator();
                    ui.label(RichText::new("Compare").strong());
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_label(slot.overlay_mode == OverlayMode::InPlace, "In place")
                            .clicked()
                        {
                            slot.overlay_mode = OverlayMode::InPlace;
                            changed = true;
                        }
                        if ui
                            .selectable_label(slot.overlay_mode == OverlayMode::Mask, "Mask overlay")
                            .clicked()
                        {
                            slot.overlay_mode = OverlayMode::Mask;
                            changed = true;
                        }
                    });

                    let mask_enabled = slot.overlay_mode == OverlayMode::Mask;
                    let mut mask_draft = self.mask_draft.take().unwrap_or_else(|| {
                        NumberDraft::new(slot_id, format_abstraction(self.mask_strength))
                    });
                    let mask_text_response = parameter_row(ui, "Mask strength", None, |ui| {
                        ui.add_enabled(
                            mask_enabled,
                            TextEdit::singleline(&mut mask_draft.text)
                                .id(Id::new("vl-mask-input"))
                                .font(egui::TextStyle::Monospace)
                                .horizontal_align(Align::RIGHT)
                                .desired_width(PARAM_FIELD_WIDTH)
                                .char_limit(10),
                        )
                    });
                    let mut mask_slider_value = self.mask_strength;
                    let mask_slider_changed = ui
                        .add_enabled(
                            mask_enabled,
                            Slider::new(&mut mask_slider_value, 0.0..=1.0)
                                .step_by(0.01)
                                .fixed_decimals(2)
                                .show_value(false),
                        )
                        .changed();
                    if !mask_slider_changed && mask_text_response.changed() {
                        mask_draft.dirty = true;
                    }
                    if mask_slider_changed {
                        // Match the hundredth-step slider precision without
                        // introducing f32 noise into the displayed text.
                        let value = normalize_abstraction(mask_slider_value);
                        self.mask_strength = ((value * 100.0).round() / 100.0).clamp(0.0, 1.0);
                        mask_draft.text = format_abstraction(self.mask_strength);
                        mask_draft.dirty = false;
                        changed = true;
                    } else if mask_draft.dirty
                        && (!mask_text_response.has_focus() || !window_focused)
                    {
                        let value =
                            parse_abstraction_input(&mask_draft.text, self.mask_strength);
                        if value.to_bits() != self.mask_strength.to_bits() {
                            self.mask_strength = value;
                            changed = true;
                        }
                        mask_draft.text = format_abstraction(self.mask_strength);
                        mask_draft.dirty = false;
                    }
                    self.mask_draft = Some(mask_draft);
                } else {
                    ui.label(
                        RichText::new("Import an image to adjust value layers.")
                            .weak(),
                    );
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Drag image: move. Wheel / pinch: zoom. Drag window edges or corners: resize window. Double-click: fit. Right-click: controls.",
                    )
                    .small()
                    .weak(),
                );

                let mut timing = String::new();
                if let Some(ms) = state.perf.last_recompute_ms {
                    timing.push_str(&format!("Recompute {ms:.1} ms"));
                    if let Some(p95) = state.perf.recompute_p95_ms() {
                        timing.push_str(&format!(" (P95 {p95:.1} ms)"));
                    }
                } else {
                    timing.push_str("Recompute --");
                }
                timing.push_str("  |  ");
                if let Some(ms) = state.perf.last_cache_hit_ms {
                    timing.push_str(&format!("Cache hit {ms:.2} ms"));
                } else {
                    timing.push_str("Cache hit --");
                }
                ui.label(RichText::new(timing).small().weak());
            });

        self.open = open;
        if let Some(response) = response {
            // The window is movable; remember where the user left it.
            self.position = Some(response.response.rect.min);
        }
        changed
    }
}

/// A non-blocking status message shown in the banner area.
#[derive(Debug, Clone)]
pub struct Notice {
    pub kind: NoticeKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Error,
    ExportHint,
}

impl Notice {
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Error,
            message: message.into(),
        }
    }

    pub fn export_hint(message: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::ExportHint,
            message: message.into(),
        }
    }
}

/// Renders all current notices as dismissible banners, never as modal dialogs.
pub fn show_notices(ctx: &Context, notices: &mut Vec<Notice>) {
    if notices.is_empty() {
        return;
    }

    let mut dismiss = None;
    egui::Area::new(Id::new("vl-notice-banners"))
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 58.0))
        .order(Order::Foreground)
        .movable(false)
        .show(ctx, |ui| {
            Frame::window(ui.style())
                .fill(Color32::from_rgba_unmultiplied(34, 34, 38, 242))
                .show(ui, |ui| {
                    ui.set_max_width(680.0);
                    for (index, notice) in notices.iter().enumerate() {
                        ui.horizontal_wrapped(|ui| {
                            let (label, color) = match notice.kind {
                                NoticeKind::Error => ("Error", Color32::from_rgb(255, 130, 130)),
                                NoticeKind::ExportHint => {
                                    ("Export hint", Color32::from_rgb(255, 200, 110))
                                }
                            };
                            ui.colored_label(color, label);
                            ui.add(egui::Label::new(notice.message.as_str()).wrap());
                            if ui.small_button("Dismiss").clicked() {
                                dismiss = Some(index);
                            }
                        });
                    }
                });
        });

    if let Some(index) = dismiss {
        notices.remove(index);
    }
}

/// UTF-8-safe character truncation used when a measured font is not
/// available (for example in a headless unit test).
pub fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut shortened: String = text.chars().take(max_chars - 1).collect();
    shortened.push('…');
    shortened
}

/// Fits a filename into a measured pixel width by shortening on Unicode
/// scalar boundaries and appending a single ellipsis. The full name remains
/// available as the label's hover tooltip.
pub fn fit_filename(ctx: &Context, name: &str, max_width: f32) -> String {
    // A filename is one line even if an unusual source carried control marks.
    let single_line: String = name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if max_width <= 0.0 {
        return String::new();
    }
    let font = FontId::proportional(14.0);
    let width = |text: &str| {
        ctx.fonts(|fonts| {
            fonts
                .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
                .size()
                .x
        })
    };
    if width(&single_line) <= max_width {
        return single_line;
    }
    if width("…") > max_width {
        return truncate_with_ellipsis(&single_line, 1);
    }
    let chars: Vec<char> = single_line.chars().collect();
    let (mut low, mut high) = (0usize, chars.len());
    while low < high {
        let mid = (low + high + 1) / 2;
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        if width(&candidate) <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut fitted: String = chars[..low].iter().collect();
    fitted.push('…');
    fitted
}

/// Installs a runtime font fallback for CJK and other glyphs missing from
/// egui's built-in Latin font. Windows ships these fonts; no network access or
/// bundled font asset is required. Returns the loaded path for diagnostics.
pub fn install_font_fallback(ctx: &Context) -> Option<PathBuf> {
    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let font_dir = windir.join("Fonts");
    let candidates = [
        "msyh.ttc",
        "msyh.ttf",
        "simhei.ttf",
        "NotoSansSC-VF.ttf",
        "NotoSansCJK-Regular.ttc",
        "simsun.ttc",
        "segoeui.ttf",
    ];
    let mut loaded = None;
    let mut definitions = FontDefinitions::default();
    for candidate in candidates {
        let path = font_dir.join(candidate);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.len() < 1024 {
            continue;
        }
        definitions
            .font_data
            .insert("vl-cjk-fallback".to_owned(), FontData::from_owned(bytes));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            definitions
                .families
                .entry(family)
                .or_default()
                .push("vl-cjk-fallback".to_owned());
        }
        loaded = Some(path);
        break;
    }
    if loaded.is_some() {
        ctx.set_fonts(definitions);
    }
    loaded
}

/// A compare-grid cell rectangle. `rect` includes the filename header;
/// [`grid_cell_content`] is the clipped image area beneath it.
pub const COMPARE_HEADER_HEIGHT: f32 = 26.0;

/// Computes an equal-cell responsive grid for 1..=5 slots.
///
/// Wide windows use up to three columns (1 / 2 / 3×3 / 2×2 / 3+2); narrow
/// windows fall back to two columns for three or more tiles. All rectangles are
/// non-overlapping, inside `area`, and ordered like `state.slots`.
pub fn compare_grid_layout(area: Rect, count: usize) -> Vec<Rect> {
    let count = count.min(MAX_COMPARE_SLOTS);
    if count == 0 || area.width() <= 0.0 || area.height() <= 0.0 {
        return Vec::new();
    }
    let content = area.shrink(10.0);
    let columns = match count {
        1 => 1,
        2 => 2,
        3 => {
            if content.width() < 560.0 {
                2
            } else {
                3
            }
        }
        4 => 2,
        _ => {
            if content.width() < 700.0 {
                2
            } else {
                3
            }
        }
    };
    let rows = (count + columns - 1) / columns;
    let gap = 8.0;
    let cell_width =
        ((content.width() - gap * (columns.saturating_sub(1)) as f32) / columns as f32).max(1.0);
    let cell_height =
        ((content.height() - gap * (rows.saturating_sub(1)) as f32) / rows as f32).max(1.0);
    (0..count)
        .map(|index| {
            let column = index % columns;
            let row = index / columns;
            let min = Pos2::new(
                content.left() + column as f32 * (cell_width + gap),
                content.top() + row as f32 * (cell_height + gap),
            );
            Rect::from_min_size(min, Vec2::new(cell_width, cell_height))
        })
        .collect()
}

/// The inset image rectangle below a compare cell's filename header.
pub fn grid_cell_content(cell: Rect) -> Rect {
    let left = cell.left() + 4.0;
    let right = (cell.right() - 4.0).max(left + 1.0);
    let top = cell.top() + COMPARE_HEADER_HEIGHT;
    let bottom = (cell.bottom() - 4.0).max(top + 1.0);
    Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, bottom))
}

/// Maps Left/Right to the previous/next imported item, stopping at the ends
/// just like the two toolbar arrow buttons.
fn arrow_navigation_target(
    active_idx: usize,
    item_count: usize,
    arrow_left: bool,
    arrow_right: bool,
) -> Option<usize> {
    if item_count == 0 || active_idx >= item_count {
        return None;
    }
    if arrow_left {
        return active_idx.checked_sub(1);
    }
    if arrow_right {
        let next = active_idx + 1;
        return (next < item_count).then_some(next);
    }
    None
}

/// Clicks collected from the toolbar widgets for this frame.
#[derive(Debug, Default)]
struct ToolbarClicks {
    navigate: Option<usize>,
    toggle_compare: Option<bool>,
    add_slot: bool,
    pdf_page: Option<u32>,
    import: bool,
    close: bool,
}

/// Draws the navigation, Compare / + Slot, Import and PDF pager controls.
///
/// The same widgets are used by the full single-row toolbar and by the
/// wrapped narrow-window toolbar. `separators` is false in the compact layout
/// so a line break never leaves a separator dangling at the start of a row.
#[allow(clippy::too_many_arguments)]
fn draw_toolbar_controls(
    ui: &mut Ui,
    active_idx: usize,
    item_count: usize,
    compare_mode: bool,
    slot_count: usize,
    active_pdf: Option<&PdfPageRef>,
    separators: bool,
    clicks: &mut ToolbarClicks,
) {
    if ui
        .add_enabled(active_idx > 0 && item_count > 0, egui::Button::new("◀"))
        .on_hover_text("Previous image (Left arrow)")
        .clicked()
    {
        clicks.navigate = Some(active_idx - 1);
    }
    if ui
        .add_enabled(active_idx + 1 < item_count, egui::Button::new("▶"))
        .on_hover_text("Next image (Right arrow)")
        .clicked()
    {
        clicks.navigate = Some(active_idx + 1);
    }
    if item_count > 0 {
        ui.label(
            RichText::new(format!("{} / {}", active_idx + 1, item_count))
                .small()
                .weak(),
        );
    }
    if separators {
        ui.separator();
    }

    let compare_label = if compare_mode {
        "Compare ON"
    } else {
        "Compare"
    };
    if ui
        .add_enabled(
            item_count > 0,
            egui::Button::new(compare_label).selected(compare_mode),
        )
        .on_hover_text("Manual switch: show up to five independently adjustable slots side by side")
        .clicked()
    {
        clicks.toggle_compare = Some(!compare_mode);
    }
    if compare_mode
        && slot_count < MAX_COMPARE_SLOTS
        && item_count > 0
        && ui
            .button("+ Slot")
            .on_hover_text("Add another comparison slot (maximum 5)")
            .clicked()
    {
        clicks.add_slot = true;
    }
    if separators {
        ui.separator();
    }

    if ui
        .button("Import")
        .on_hover_text("Click to choose files, or drop them anywhere on the canvas")
        .clicked()
    {
        clicks.import = true;
    }

    // A multi-page PDF keeps its pager beside the other controls instead of
    // occupying a second toolbar line of its own.
    if let Some(pdf) = active_pdf {
        if pdf.page_count > 1 {
            if separators {
                ui.separator();
            }
            if ui
                .add_enabled(pdf.previous().is_some(), egui::Button::new("PDF ◀"))
                .on_hover_text("Previous PDF page")
                .clicked()
            {
                clicks.pdf_page = pdf.previous();
            }
            ui.label(
                RichText::new(format!("{}/{}", pdf.page_index + 1, pdf.page_count))
                    .small()
                    .weak(),
            )
            .on_hover_text("PDF page");
            if ui
                .add_enabled(pdf.next().is_some(), egui::Button::new("PDF ▶"))
                .on_hover_text("Next PDF page")
                .clicked()
            {
                clicks.pdf_page = pdf.next();
            }
        }
    }
}

/// Draws the borderless-window bar and returns its action and measured height.
///
/// Returns the activated [`SwitcherAction`] together with the bar's measured
/// height above the screen top. The canvas uses that height as its top inset,
/// so the bar (including a multi-page PDF pager) never sits on top of a
/// compare tile or the single image.
/// At normal widths it is one vertically centred row: title/drag handle,
/// previous/next arrows with the counter, Compare switch, Add slot, single
/// Import button, optional PDF pager, measured filename and the single Close
/// button. Below the single-row width the controls wrap instead of imposing a
/// minimum window size; the header always keeps the drag handle and Close.
/// There is deliberately no Drop and no Min button.
pub fn show_item_switcher(ctx: &Context, state: &mut AppState) -> (SwitcherAction, f32) {
    // Arrow keys are the keyboard equivalent of the toolbar's previous/next
    // buttons. They only act while Value Lens is focused and no widget owns
    // keyboard focus, so Left/Right can still edit a numeric field or move a
    // focused slider. There is no global hotkey and nothing is claimed from
    // the painting application behind this window.
    let keyboard_navigate =
        if ctx.wants_keyboard_input() || ctx.memory(|memory| memory.focused().is_some()) {
            None
        } else {
            ctx.input(|input| {
                arrow_navigation_target(
                    state.active_idx,
                    state.items.len(),
                    input.key_pressed(Key::ArrowLeft),
                    input.key_pressed(Key::ArrowRight),
                )
            })
        };
    let mut clicks = ToolbarClicks {
        navigate: keyboard_navigate,
        ..ToolbarClicks::default()
    };
    let active_pdf = state.active_item().and_then(|item| item.pdf.clone());
    let active_name = state
        .active_item()
        .map(|item| item.display_name.clone())
        .unwrap_or_else(|| "No image".to_owned());
    let active_idx = state.active_idx;
    let item_count = state.items.len();
    let compare_mode = state.compare_mode;
    let slot_count = state.slots.len();
    // The bar always stays inside the window. Its content does not impose a
    // minimum window width: below the single-row threshold the controls wrap.
    let panel_width = (ctx.screen_rect().width() - 24.0).clamp(120.0, 720.0);
    let single_row = panel_width >= TOOLBAR_SINGLE_ROW_MIN_WIDTH;
    let bar = egui::Area::new(Id::new("vl-document-switcher"))
        .anchor(Align2::LEFT_TOP, Vec2::new(12.0, 12.0))
        .order(Order::Foreground)
        .movable(false)
        .show(ctx, |ui| {
            Frame::window(ui.style())
                .fill(Color32::from_rgba_unmultiplied(28, 29, 32, 238))
                .show(ui, |ui| {
                    ui.set_width(panel_width);
                    // Empty toolbar space is a window drag handle too. It is
                    // registered before the buttons, so those controls remain
                    // clickable while the surrounding bar moves the window.
                    let strip = Rect::from_min_size(
                        ui.cursor().min,
                        Vec2::new(ui.available_width(), ui.spacing().interact_size.y),
                    );
                    let drag_strip = ui
                        .interact(
                            strip,
                            Id::new("vl-toolbar-drag-background"),
                            Sense::click_and_drag(),
                        )
                        .on_hover_text(
                            "Drag the title bar, or hold Alt and drag the canvas, to move the window",
                        );
                    if drag_strip.drag_started() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    if single_row {
                        // Normal sizes keep the familiar single vertically
                        // centred row: title/drag handle, navigation, Compare
                        // / + Slot, Import, optional PDF pager, filename, Close.
                        ui.horizontal(|ui| {
                            let title = ui
                                .add(
                                    egui::Label::new(RichText::new("≡ Value Lens").strong())
                                        .sense(Sense::click_and_drag()),
                                )
                                .on_hover_text("Drag to move the window (or hold Alt and drag the canvas)");
                            if title.drag_started() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                            }
                            ui.separator();
                            draw_toolbar_controls(
                                ui,
                                active_idx,
                                item_count,
                                compare_mode,
                                slot_count,
                                active_pdf.as_ref(),
                                true,
                                &mut clicks,
                            );
                            ui.separator();

                            // The filename takes the remaining width and is
                            // measured/ellipsized on a Unicode boundary. Room
                            // for the single Close button at the far right is
                            // reserved before measuring it.
                            let close_reserve = 52.0;
                            let filename_width = (ui.available_width() - close_reserve).max(0.0);
                            let shown_name = fit_filename(ctx, &active_name, filename_width);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(shown_name)
                                        .strong()
                                        .color(Color32::from_rgb(224, 230, 240)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&active_name);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button("Close").clicked() {
                                    clicks.close = true;
                                }
                            });
                        });
                    } else {
                        // Narrow window: the buttons no longer dictate a
                        // minimum width. A short header always keeps the
                        // drag handle and Close visible; the remaining
                        // controls flow onto as many wrapped rows as needed.
                        ui.horizontal(|ui| {
                            let title_text = if panel_width >= 260.0 {
                                "≡ Value Lens"
                            } else {
                                "≡"
                            };
                            let title = ui
                                .add(
                                    egui::Label::new(RichText::new(title_text).strong())
                                        .sense(Sense::click_and_drag()),
                                )
                                .on_hover_text(
                                    "Drag to move the window (or hold Alt and drag the canvas)",
                                );
                            if title.drag_started() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button("Close").clicked() {
                                    clicks.close = true;
                                }
                            });
                        });
                        ui.horizontal_wrapped(|ui| {
                            draw_toolbar_controls(
                                ui,
                                active_idx,
                                item_count,
                                compare_mode,
                                slot_count,
                                active_pdf.as_ref(),
                                false,
                                &mut clicks,
                            );
                        });
                        // At the very smallest widths the filename line is
                        // dropped so the wrapped buttons still leave room for
                        // the canvas; the active counter stays visible above.
                        if panel_width >= TOOLBAR_COMPACT_FILENAME_MIN_WIDTH {
                            let filename_width = ui.available_width();
                            let shown_name = fit_filename(ctx, &active_name, filename_width);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(shown_name)
                                        .strong()
                                        .color(Color32::from_rgb(224, 230, 240)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&active_name);
                        }
                    }
                });
        });

    let bar_height = (bar.response.rect.bottom() - ctx.screen_rect().top()).max(1.0);
    let action = if clicks.close {
        SwitcherAction::Close
    } else if clicks.import {
        SwitcherAction::Import
    } else if let (Some(page), Some(mut pdf)) = (clicks.pdf_page, active_pdf) {
        pdf.page_index = page;
        SwitcherAction::OpenPdfPage(pdf)
    } else if let Some(enabled) = clicks.toggle_compare {
        state.set_compare_mode(enabled);
        SwitcherAction::CompareModeChanged
    } else if clicks.add_slot && state.add_compare_slot(None).is_some() {
        SwitcherAction::FocusedSlot
    } else if let Some(index) = clicks.navigate {
        if index < state.items.len() && index != active_idx && state.focus_document(index) {
            SwitcherAction::FocusedDocument
        } else {
            SwitcherAction::None
        }
    } else {
        SwitcherAction::None
    };
    (action, bar_height)
}

/// Non-blocking empty-state hint. It replaces the old clickable Drop button;
/// importing itself stays on the single Import control or a file drop.
pub fn paint_empty_hint(painter: &Painter, area: Rect) {
    let center = area.center();
    painter.text(
        Pos2::new(center.x, center.y - 18.0),
        Align2::CENTER_CENTER,
        "Drop images here, or click Import",
        FontId::proportional(18.0),
        Color32::from_rgb(170, 178, 192),
    );
    let painter_clip = painter.with_clip_rect(area);
    let galley = painter_clip.layout(
        drop_hint().to_owned(),
        FontId::proportional(13.0),
        Color32::from_rgb(112, 120, 136),
        (area.width() - 40.0).max(120.0),
    );
    let hint_pos = Pos2::new(center.x - galley.size().x * 0.5, center.y + 8.0);
    painter_clip.galley(hint_pos, galley, Color32::from_rgb(112, 120, 136));
    painter.text(
        Pos2::new(center.x, center.y + 42.0),
        Align2::CENTER_CENTER,
        "Move the window: drag ≡ Value Lens or hold Alt and drag the canvas",
        FontId::proportional(12.5),
        Color32::from_rgb(128, 138, 156),
    );
}

fn full_texture_uv() -> Rect {
    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
}

/// Paints a downsampled analysis texture onto the current viewport rectangle.
///
/// `target` has the source image's displayed aspect ratio and zoom/pan
/// transform. The texture's full UV range is mapped to that rectangle, so a
/// 1024px (or smaller) analysis buffer is scaled proportionally into the
/// current viewport instead of being drawn at its analysis pixel size.
pub fn paint_analysis_layer(
    painter: &Painter,
    target: Rect,
    analysis_texture: &TextureHandle,
    opacity: f32,
) {
    let opacity = if opacity.is_nan() {
        0.0
    } else {
        opacity.clamp(0.0, 1.0)
    };
    if opacity <= 0.0 {
        return;
    }

    let tint = if opacity >= 1.0 {
        Color32::WHITE
    } else {
        let alpha = (opacity * 255.0).round() as u8;
        Color32::from_rgba_unmultiplied(255, 255, 255, alpha)
    };
    painter.image(analysis_texture.id(), target, full_texture_uv(), tint);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_input_rounds_clamps_and_rejects_garbage() {
        assert_eq!(parse_levels_input("2", 8), 2);
        assert_eq!(parse_levels_input("15", 8), 15);
        assert_eq!(parse_levels_input(" 9 ", 8), 9);
        assert_eq!(parse_levels_input("7.6", 8), 8);
        assert_eq!(parse_levels_input("0", 8), 2);
        assert_eq!(parse_levels_input("-99", 8), 2);
        assert_eq!(parse_levels_input("99", 8), 15);
        assert_eq!(parse_levels_input("inf", 8), 15);
        assert_eq!(parse_levels_input("not a number", 8), 8);
        assert_eq!(parse_levels_input("", 8), 8);
        assert_eq!(parse_levels_input("NaN", 8), 8);
    }

    #[test]
    fn abstraction_input_clamps_and_round_trips_through_canonical_text() {
        assert_eq!(parse_abstraction_input("0", 0.35), 0.0);
        assert_eq!(parse_abstraction_input("1", 0.35), 1.0);
        assert_eq!(parse_abstraction_input("1.5", 0.35), 1.0);
        assert_eq!(parse_abstraction_input("-0.5", 0.35), 0.0);
        assert_eq!(parse_abstraction_input("inf", 0.35), 1.0);
        assert_eq!(parse_abstraction_input("-inf", 0.35), 0.0);
        assert_eq!(parse_abstraction_input("0.333", 0.35), 0.333);
        assert_eq!(format_abstraction(0.333), "0.333");
        assert_eq!(format_abstraction(0.350), "0.35");
        assert_eq!(format_abstraction(1.0), "1");
        assert_eq!(parse_abstraction_input("garbage", 0.35), 0.35);
        assert_eq!(parse_abstraction_input("NaN", 0.35), 0.35);
        assert_eq!(parse_abstraction_input("", 0.35), 0.35);
        for milli in 0..=1000 {
            let value = parse_abstraction_input(&format!("{:.3}", milli as f32 / 1000.0), 0.0);
            assert!((0.0..=1.0).contains(&value));
            assert_eq!(
                parse_abstraction_input(&format_abstraction(value), 0.0),
                value
            );
        }
    }

    #[test]
    fn unicode_filename_truncation_uses_char_boundaries_and_one_ellipsis() {
        assert_eq!(truncate_with_ellipsis("short.png", 20), "short.png");
        assert_eq!(
            truncate_with_ellipsis("参考图_最终版.psd", 20),
            "参考图_最终版.psd"
        );
        assert_eq!(truncate_with_ellipsis("参考图_最终版.psd", 6), "参考图_最…");
        assert_eq!(
            "参考图_最终版.psd".chars().count().saturating_sub(
                truncate_with_ellipsis("参考图_最终版.psd", 6)
                    .chars()
                    .count()
            ),
            5
        );
        assert_eq!(
            truncate_with_ellipsis("supercalifragilistic.png", 8),
            "superca…"
        );
        assert_eq!(truncate_with_ellipsis("abc", 1), "…");
        assert_eq!(truncate_with_ellipsis("abc", 0), "");
        assert_eq!(truncate_with_ellipsis("😀😀😀😀", 3), "😀😀…");
    }

    #[test]
    fn long_cjk_and_emoji_names_fit_measured_width_with_ellipsis() {
        let ctx = Context::default();
        // A font atlas is created by the first frame; measuring before any
        // frame would ask egui for fonts that do not exist yet.
        let _ = ctx.run(Default::default(), |_| {});
        let text = "超长文件名_参考图_练习稿_最终修订版本_another_really_long_name.png";
        let fitted = fit_filename(&ctx, text, 180.0);
        assert!(fitted.ends_with('…'));
        assert!(!fitted.contains('\n'));
        assert!(fitted.chars().count() < text.chars().count());
        assert!(
            ctx.fonts(|fonts| fonts
                .layout_no_wrap(fitted.clone(), FontId::proportional(14.0), Color32::WHITE)
                .size()
                .x)
                <= 180.0
        );
        let narrow = fit_filename(&ctx, text, 8.0);
        assert_eq!(narrow.chars().count(), 1);
        assert_eq!(narrow, "…");
        let mapped = fit_filename(&ctx, "bad\nname\u{7}.png", 500.0);
        assert!(!mapped.contains('\n'));
        assert!(!mapped.contains('\u{7}'));
    }

    #[test]
    fn compare_grid_has_at_most_five_non_overlapping_cells_inside_the_area() {
        let area = Rect::from_min_size(Pos2::new(10.0, 80.0), Vec2::new(940.0, 620.0));
        for count in 0..=8 {
            let cells = compare_grid_layout(area, count);
            assert_eq!(cells.len(), count.min(MAX_COMPARE_SLOTS));
            for (index, cell) in cells.iter().enumerate() {
                assert!(cell.width() > 0.0 && cell.height() > 0.0);
                assert!(area.expand(0.01).contains_rect(*cell));
                let content = grid_cell_content(*cell);
                assert!(content.width() > 0.0 && content.height() > 0.0);
                assert!(cell.contains_rect(content));
                for other in cells.iter().skip(index + 1) {
                    assert!(
                        !cell.intersects(*other),
                        "cells {index} and {index}+ overlap"
                    );
                }
            }
        }
        assert_eq!(
            compare_grid_layout(area, 3)[0].width(),
            compare_grid_layout(area, 3)[1].width()
        );
        assert_eq!(
            compare_grid_layout(area, 5)[0].width(),
            compare_grid_layout(area, 5)[4].width()
        );
    }

    #[test]
    fn narrow_compare_grid_still_keeps_every_cell_readable() {
        let area = Rect::from_min_size(Pos2::new(0.0, 80.0), Vec2::new(360.0, 300.0));
        let cells = compare_grid_layout(area, 5);
        assert_eq!(cells.len(), 5);
        for cell in &cells {
            let content = grid_cell_content(*cell);
            assert!(content.width() >= 100.0);
            assert!(content.height() >= 10.0);
        }
    }

    fn headless_input(width: f32, height: f32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height))),
            ..Default::default()
        }
    }

    fn key_press(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn state_with_three_images() -> AppState {
        let mut state = AppState::new();
        for index in 0..3u8 {
            state.import_document(crate::DocItem::new(
                u64::from(index) + 1,
                format!("image-{index}.png"),
                crate::io::decode::RgbaBuffer {
                    width: 2,
                    height: 2,
                    rgba: vec![128; 16],
                },
            ));
        }
        // Importing switches to the newest document; start at the first.
        assert!(state.focus_document(0));
        state
    }

    #[test]
    fn left_and_right_arrows_step_between_images_and_stop_at_the_ends() {
        assert_eq!(arrow_navigation_target(0, 3, false, true), Some(1));
        assert_eq!(arrow_navigation_target(1, 3, true, false), Some(0));
        assert_eq!(arrow_navigation_target(2, 3, false, true), None);
        assert_eq!(arrow_navigation_target(0, 3, true, false), None);
        assert_eq!(arrow_navigation_target(0, 0, false, true), None);
    }

    #[test]
    fn arrow_key_events_switch_the_focused_document_in_the_toolbar() {
        let ctx = Context::default();
        let mut state = state_with_three_images();
        let mut action = SwitcherAction::None;

        let mut right = headless_input(960.0, 720.0);
        right.events.push(key_press(Key::ArrowRight));
        let _ = ctx.run(right, |ctx| {
            (action, _) = show_item_switcher(ctx, &mut state);
        });
        assert_eq!(action, SwitcherAction::FocusedDocument);
        assert_eq!(state.active_idx, 1);

        let mut left = headless_input(960.0, 720.0);
        left.events.push(key_press(Key::ArrowLeft));
        let _ = ctx.run(left, |ctx| {
            (action, _) = show_item_switcher(ctx, &mut state);
        });
        assert_eq!(action, SwitcherAction::FocusedDocument);
        assert_eq!(state.active_idx, 0);
    }

    #[test]
    fn arrows_do_not_navigate_while_a_text_field_owns_the_keyboard() {
        let ctx = Context::default();
        let mut state = state_with_three_images();
        let mut action = SwitcherAction::None;
        let mut raw = headless_input(960.0, 720.0);
        raw.events.push(key_press(Key::ArrowRight));
        let _ = ctx.run(raw, |ctx| {
            egui::Area::new(Id::new("vl-test-focus-stealer")).show(ctx, |ui| {
                let mut text = "12".to_owned();
                ui.text_edit_singleline(&mut text).request_focus();
            });
            (action, _) = show_item_switcher(ctx, &mut state);
        });
        assert_eq!(action, SwitcherAction::None);
        assert_eq!(state.active_idx, 0);
    }

    #[test]
    fn dragging_the_title_handle_requests_a_native_window_move() {
        let ctx = Context::default();
        let mut state = state_with_three_images();
        // First frame in a fresh context builds the toolbar geometry; the
        // second starts a primary-button drag on the title and moves it.
        let _ = ctx.run(headless_input(960.0, 720.0), |ctx| {
            let _ = show_item_switcher(ctx, &mut state);
        });
        let press_position = Pos2::new(40.0, 27.0);
        let mut hover = headless_input(960.0, 720.0);
        hover.time = Some(0.1);
        hover.events.push(egui::Event::PointerMoved(press_position));
        let _ = ctx.run(hover, |ctx| {
            let _ = show_item_switcher(ctx, &mut state);
        });
        let mut press = headless_input(960.0, 720.0);
        press.time = Some(0.2);
        press.events.push(egui::Event::PointerButton {
            pos: press_position,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(press, |ctx| {
            let _ = show_item_switcher(ctx, &mut state);
        });
        let mut drag = headless_input(960.0, 720.0);
        drag.time = Some(0.4);
        drag.events
            .push(egui::Event::PointerMoved(Pos2::new(78.0, 92.0)));
        let output = ctx.run(drag, |ctx| {
            let _ = show_item_switcher(ctx, &mut state);
        });
        let requested_move = output
            .viewport_output
            .values()
            .flat_map(|viewport| viewport.commands.iter())
            .any(|command| matches!(command, egui::ViewportCommand::StartDrag));
        assert!(
            requested_move,
            "dragging the Value Lens title must start the native window-move loop"
        );
    }

    #[test]
    fn main_toolbar_is_one_measured_row() {
        let ctx = Context::default();
        let mut state = AppState::new();
        state.import_document(crate::DocItem::new(
            1,
            "sample.png",
            crate::io::decode::RgbaBuffer {
                width: 4,
                height: 4,
                rgba: vec![128; 64],
            },
        ));
        let mut measured = 0.0;
        let _ = ctx.run(headless_input(960.0, 720.0), |ctx| {
            let (_action, height) = show_item_switcher(ctx, &mut state);
            measured = height;
        });
        // A wrapped toolbar used to be two rows (~86 px including the top
        // offset). The single row stays well below that even with margins.
        assert!(measured > 0.0);
        assert!(
            measured <= 70.0,
            "main toolbar should be a single row, measured {measured} px"
        );
    }

    /// Longest toolbar state: compare mode ON with room for "+ Slot" and a
    /// multi-page PDF pager, which used to force the 680-point minimum width.
    fn state_with_longest_toolbar() -> AppState {
        let mut state = AppState::new();
        for index in 0..3u32 {
            let pdf = PdfPageRef {
                path: PathBuf::from(format!("C:/fixtures/very-long-reference-name-{index}.pdf")),
                page_index: 1,
                page_count: 5,
                file_name: format!("very-long-reference-name-{index}.pdf"),
            };
            state.import_document(
                crate::DocItem::new(
                    u64::from(index) + 10,
                    format!("超长文件名_参考图_{index}.pdf"),
                    crate::io::decode::RgbaBuffer {
                        width: 2,
                        height: 2,
                        rgba: vec![128; 16],
                    },
                )
                .pdf_page(pdf),
            );
        }
        assert!(state.focus_document(1));
        state.set_compare_mode(true);
        assert!(state.add_compare_slot(None).is_some());
        assert!(state.compare_mode && state.slots.len() == 2);
        assert!(state
            .active_item()
            .and_then(|item| item.pdf.as_ref())
            .is_some());
        state
    }

    #[test]
    fn toolbar_fits_and_leaves_canvas_at_every_supported_window_size() {
        // Includes the smallest supported window, the widths where the
        // wrapped toolbar changes shape, and the old 680-point boundary.
        for (width, height) in [
            (180.0, 150.0),
            (200.0, 150.0),
            (260.0, 150.0),
            (299.0, 150.0),
            (300.0, 150.0),
            (420.0, 170.0),
            (560.0, 220.0),
            (679.0, 240.0),
            (680.0, 240.0),
            (960.0, 720.0),
        ] {
            let ctx = Context::default();
            let mut state = state_with_longest_toolbar();
            let mut measured = 0.0;
            // A fresh egui context settles an area's position/size over the
            // first couple of frames; measure the steady-state layout.
            for _ in 0..3 {
                let _ = ctx.run(headless_input(width, height), |ctx| {
                    let (_action, bar_height) = show_item_switcher(ctx, &mut state);
                    measured = bar_height;
                });
            }
            let bar = ctx
                .memory(|memory| memory.area_rect(Id::new("vl-document-switcher")))
                .expect("toolbar area must be laid out");
            println!("window {width}x{height}: toolbar rect {bar:?}, measured height {measured}");
            assert!(
                bar.left() >= 0.0 && bar.top() >= 0.0 && bar.right() <= width + 0.01,
                "toolbar {bar:?} must stay inside a {width}px wide window"
            );
            assert!(
                bar.bottom() <= height - 16.0,
                "toolbar {bar:?} must leave visible canvas in a {height}px tall window"
            );
            assert!((measured - bar.bottom()).abs() < 0.02);
        }
    }

    #[test]
    fn parameter_numeric_fields_share_one_right_aligned_column() {
        let ctx = Context::default();
        let mut rects = Vec::new();
        let _ = ctx.run(headless_input(800.0, 600.0), |ctx| {
            egui::Area::new(Id::new("vl-test-parameter-column")).show(ctx, |ui| {
                ui.set_min_width(280.0);
                for (label, hint) in [
                    ("Levels", Some("2 = black / white")),
                    ("Abstraction", Some("higher = simpler")),
                    ("Mask strength", None),
                ] {
                    let mut text = "0.35".to_owned();
                    let response = parameter_row(ui, label, hint, |ui| {
                        ui.add(
                            TextEdit::singleline(&mut text)
                                .id(Id::new(label))
                                .font(egui::TextStyle::Monospace)
                                .horizontal_align(Align::RIGHT)
                                .desired_width(PARAM_FIELD_WIDTH)
                                .char_limit(10),
                        )
                    });
                    rects.push(response.rect);
                }
            });
        });
        assert_eq!(rects.len(), 3);
        let first = rects[0];
        for rect in &rects {
            assert!(
                (rect.right() - first.right()).abs() < 0.01,
                "numeric fields must share one right edge: {rects:?}"
            );
            assert!(
                (rect.width() - first.width()).abs() < 0.01,
                "numeric fields must share one width: {rects:?}"
            );
            assert!(rect.width() >= PARAM_FIELD_WIDTH);
        }
    }
}
