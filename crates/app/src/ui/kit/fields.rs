//! Text input fields, clearable/search fields, steady-width copy buttons,
//! and accessible mute + gain volume controls.

use eframe::egui::{
    self, Align, Color32, Key, Layout, Margin, Modifiers, Response, RichText, TextStyle, Ui, Vec2,
    WidgetInfo, vec2,
};

use super::controls::{Tone, button, button_width, round};
use super::theme::Palette;
use crate::ui::widgets::{self, Icon};

/// A one-line text box with a hint. Returns the TextEdit's response.
pub fn field(
    ui: &mut Ui,
    pal: &Palette,
    text: &mut String,
    hint: &str,
    width: f32,
    mono: bool,
    name: &str,
) -> Response {
    field_limited(ui, pal, text, hint, width, mono, name, None)
}

/// Like [`field`], with an optional maximum character count enforced by egui.
#[allow(clippy::too_many_arguments)]
pub fn field_limited(
    ui: &mut Ui,
    pal: &Palette,
    text: &mut String,
    hint: &str,
    width: f32,
    mono: bool,
    name: &str,
    char_limit: Option<usize>,
) -> Response {
    let enabled = ui.is_enabled();
    let mut te = egui::TextEdit::singleline(text)
        .hint_text(RichText::new(hint).color(pal.weak))
        .desired_width(width)
        .margin(Margin::symmetric(12, 9));
    if mono {
        te = te.font(TextStyle::Monospace);
    }
    if let Some(limit) = char_limit {
        te = te.char_limit(limit);
    }
    let resp = ui.add(te);
    let value = text.clone();
    resp.widget_info(|| WidgetInfo::text_edit(enabled, &value, &value, name));
    resp
}

/// Result returned by [`clearable_field`] and [`search_field`].
pub struct ClearableFieldResponse {
    pub response: Response,
    pub cleared: bool,
    pub submitted: bool,
}

impl ClearableFieldResponse {
    /// True when the user edited the text or cleared it via Esc or the clear button.
    pub fn changed(&self) -> bool {
        self.response.changed() || self.cleared
    }
}

/// A single-line text box with an inline clear (`×`) button when non-empty, `Esc`
/// to clear, and `Enter` submit detection.
///
/// When `consume_empty_esc` is `true`, pressing `Esc` while the field is focused
/// and already empty is still consumed (e.g. Home's dial/filter boxes so `Esc`
/// doesn't leak to a toast); when `false`, `Esc` on an empty field passes through
/// so a parent sheet can close.
#[allow(clippy::too_many_arguments)]
pub fn clearable_field(
    ui: &mut Ui,
    pal: &Palette,
    text: &mut String,
    hint: &str,
    width: f32,
    mono: bool,
    name: &str,
    consume_empty_esc: bool,
) -> ClearableFieldResponse {
    clearable_field_ex(ui, pal, text, hint, width, mono, name, false, "Clear (Esc)", consume_empty_esc)
}

/// Like [`clearable_field`], with a leading search icon (`Icon::Search`) and
/// `"Clear filter (Esc)"` clear tooltip.
#[allow(clippy::too_many_arguments)]
pub fn search_field(
    ui: &mut Ui,
    pal: &Palette,
    text: &mut String,
    hint: &str,
    width: f32,
    name: &str,
    consume_empty_esc: bool,
) -> ClearableFieldResponse {
    clearable_field_ex(ui, pal, text, hint, width, false, name, true, "Clear filter (Esc)", consume_empty_esc)
}

#[allow(clippy::too_many_arguments)]
fn clearable_field_ex(
    ui: &mut Ui,
    pal: &Palette,
    text: &mut String,
    hint: &str,
    width: f32,
    mono: bool,
    name: &str,
    leading_search: bool,
    clear_tip: &str,
    consume_empty_esc: bool,
) -> ClearableFieldResponse {
    const SEARCH_ICON: f32 = 16.0;
    const CLEAR_D: f32 = 26.0;
    let enter = ui.input(|i| i.key_pressed(Key::Enter));
    let style = if mono { TextStyle::Monospace } else { TextStyle::Body };
    // Match TextEdit's single-line height (`Margin::symmetric(12, 9)` = 18 px vertical)
    // so the leading icon, text box, clear button, and neighboring buttons share one center.
    let row_h = (ui.text_style_height(&style) + 18.0).max(36.0);
    ui.allocate_ui_with_layout(
        vec2(width, row_h),
        Layout::left_to_right(Align::Center),
        |ui| {
            let sp = ui.spacing().item_spacing.x;
            let icon_reserve = if leading_search { SEARCH_ICON + sp } else { 0.0 };
            let has_text = !text.is_empty();
            let clear_reserve = if has_text { CLEAR_D + sp } else { 0.0 };
            let field_w = (width - icon_reserve - clear_reserve).max(40.0);

            if leading_search {
                widgets::icon(ui, Icon::Search, SEARCH_ICON, pal.weak);
            }
            let response = field(ui, pal, text, hint, field_w, mono, name);
            let submitted = response.lost_focus() && enter;
            let mut cleared = false;

            // egui drops focus on Esc before we see it, so check both has_focus and lost_focus.
            if (response.has_focus() || response.lost_focus())
                && (has_text || consume_empty_esc)
                && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                && has_text
            {
                text.clear();
                cleared = true;
            }

            if has_text
                && round(ui, pal, Icon::Close, Tone::Ghost, CLEAR_D, clear_tip, 0.0).clicked()
            {
                text.clear();
                cleared = true;
                response.request_focus();
            }

            ClearableFieldResponse {
                response,
                cleared,
                submitted,
            }
        },
    )
    .inner
}

/// Minimum width that fits a copy button with either `label` or `"Copied"` at `height`,
/// so the button never jumps when the confirmation flashes.
pub fn copy_button_width(ui: &Ui, label: &str, height: f32) -> f32 {
    button_width(ui, true, label, height).max(button_width(ui, true, "Copied", height))
}

/// A copy pill button that switches to a green `"Copied"` state while `copied` is true.
/// When `size.x == 0.0`, uses [`copy_button_width`] so width never jumps between `label`
/// and `"Copied"`.
pub fn copy_button(
    ui: &mut Ui,
    pal: &Palette,
    copied: bool,
    label: &str,
    size: Vec2,
) -> Response {
    let w = if size.x == 0.0 {
        copy_button_width(ui, label, size.y)
    } else {
        size.x
    };
    let (tone, icon, text) = if copied {
        (Tone::Go, Icon::Check, "Copied")
    } else {
        (Tone::Plain, Icon::Copy, label)
    };
    button(ui, pal, tone, Some(icon), text, vec2(w, size.y))
}

/// Display style for [`volume_control`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeStyle {
    /// Settings-style slider with an editable `%` value box.
    Editable,
    /// Compact popup-style slider (no value box) with a fixed-width monospace `%` readout.
    Compact,
}

/// Result returned by [`volume_control`].
pub struct VolumeControlResponse {
    pub mute_clicked: bool,
    pub slider: Response,
}

/// A mute/unmute round button (`Tone::Stop` when muted, `Tone::Ghost` otherwise) paired
/// with an accessible `0.0..=2.0` gain slider (`0–200%`).
#[allow(clippy::too_many_arguments)]
pub fn volume_control(
    ui: &mut Ui,
    pal: &Palette,
    value: &mut f32,
    name: &str,
    mute_tip: &str,
    unmute_tip: &str,
    style: VolumeStyle,
) -> VolumeControlResponse {
    ui.horizontal(|ui| {
        let muted = *value <= 0.001;
        let (icon, tone, tip) = if muted {
            (Icon::VolumeOff, Tone::Stop, unmute_tip)
        } else {
            (Icon::Volume, Tone::Ghost, mute_tip)
        };
        let diameter = match style {
            VolumeStyle::Editable => 28.0,
            VolumeStyle::Compact => 30.0,
        };
        let mute_clicked = round(ui, pal, icon, tone, diameter, tip, 0.0).clicked();
        let slider = match style {
            VolumeStyle::Editable => {
                // Fill the row, leaving room for the "200%" value box.
                let font = TextStyle::Body.resolve(ui.style());
                let text_w = ui
                    .painter()
                    .layout_no_wrap("200%".to_owned(), font, Color32::PLACEHOLDER)
                    .size()
                    .x;
                let sp = ui.spacing();
                let value_w =
                    (text_w + 2.0 * sp.button_padding.x).max(sp.interact_size.x) + sp.item_spacing.x;
                ui.spacing_mut().slider_width = (ui.available_width() - value_w - 2.0).max(60.0);
                ui.add(
                    egui::Slider::new(value, 0.0..=2.0)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                        .custom_parser(|s| {
                            s.trim()
                                .trim_end_matches('%')
                                .trim()
                                .parse::<f64>()
                                .ok()
                                .map(|v| v / 100.0)
                        }),
                )
            }
            VolumeStyle::Compact => {
                ui.spacing_mut().slider_width = (ui.available_width() - 52.0).max(60.0);
                let s = ui.add(
                    egui::Slider::new(value, 0.0..=2.0)
                        .show_value(false)
                        .trailing_fill(true),
                );
                ui.label(
                    RichText::new(format!("{:>3.0}%", *value * 100.0))
                        .monospace()
                        .size(12.0)
                        .color(pal.weak),
                );
                s
            }
        };
        let pct = (*value * 100.0).round() as f64;
        slider.widget_info(|| WidgetInfo::slider(ui.is_enabled(), pct, name));
        VolumeControlResponse {
            mute_clicked,
            slider,
        }
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::super::test_util::{headless_ctx, run_pass};
    use super::super::theme::LIGHT;
    use super::*;

    #[test]
    fn copy_button_keeps_steady_width_across_states() {
        let ctx = headless_ctx();
        let mut w_idle = 0.0;
        let mut w_copied = 0.0;
        run_pass(&ctx, egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            w_idle = copy_button(ui, &LIGHT, false, "Copy", vec2(0.0, 30.0)).rect.width();
            w_copied = copy_button(ui, &LIGHT, true, "Copy", vec2(0.0, 30.0)).rect.width();
        });
        assert!((w_idle - w_copied).abs() < 0.5, "idle={w_idle}, copied={w_copied}");
    }

    #[test]
    fn clearable_field_handles_esc_and_consume_empty_esc() {
        let ctx = headless_ctx();
        let mut text = "hello".to_string();
        let mut field_id = egui::Id::NULL;

        // Frame 1: render and focus field.
        run_pass(&ctx, egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            let r = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", false);
            field_id = r.response.id;
        });
        ctx.memory_mut(|m| m.request_focus(field_id));
        run_pass(&ctx, egui::RawInput { time: Some(1.1), ..Default::default() }, |ui| {
            let _ = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", false);
        });

        // Frame 2: Esc clears non-empty text and consumes the key.
        let mut cleared = false;
        let mut changed = false;
        let mut esc_remaining = true;
        let mut esc = egui::RawInput { time: Some(1.2), ..Default::default() };
        esc.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        run_pass(&ctx, esc, |ui| {
            let r = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", false);
            cleared = r.cleared;
            changed = r.changed();
            esc_remaining = ui.input(|i| i.key_pressed(Key::Escape));
        });
        assert!(cleared);
        assert!(changed);
        assert!(text.is_empty());
        assert!(!esc_remaining, "Esc should be consumed when clearing text");

        // Frame 3: Enter while focused sets submitted = true.
        text = "abc".to_string();
        ctx.memory_mut(|m| m.request_focus(field_id));
        run_pass(&ctx, egui::RawInput { time: Some(1.25), ..Default::default() }, |ui| {
            let _ = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", false);
        });
        let mut submitted = false;
        let mut enter = egui::RawInput { time: Some(1.28), ..Default::default() };
        enter.events.push(egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        run_pass(&ctx, enter, |ui| {
            let r = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", false);
            submitted = r.submitted;
        });
        assert!(submitted, "Enter in focused clearable_field should set submitted");
        text.clear();

        // Frame 3: Esc on empty field with consume_empty_esc=false leaves Esc unconsumed.
        ctx.memory_mut(|m| m.request_focus(field_id));
        run_pass(&ctx, egui::RawInput { time: Some(1.3), ..Default::default() }, |ui| {
            let _ = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", false);
        });
        let mut esc2 = egui::RawInput { time: Some(1.4), ..Default::default() };
        esc2.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        run_pass(&ctx, esc2, |ui| {
            let r = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", false);
            cleared = r.cleared;
            esc_remaining = ui.input(|i| i.key_pressed(Key::Escape));
        });
        assert!(!cleared);
        assert!(esc_remaining, "Esc should pass through on empty field when consume_empty_esc=false");

        // Frame 4: Esc on empty field with consume_empty_esc=true consumes Esc.
        ctx.memory_mut(|m| m.request_focus(field_id));
        run_pass(&ctx, egui::RawInput { time: Some(1.5), ..Default::default() }, |ui| {
            let _ = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", true);
        });
        let mut esc3 = egui::RawInput { time: Some(1.6), ..Default::default() };
        esc3.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        run_pass(&ctx, esc3, |ui| {
            let r = clearable_field(ui, &LIGHT, &mut text, "Hint", 200.0, false, "Test", true);
            cleared = r.cleared;
            esc_remaining = ui.input(|i| i.key_pressed(Key::Escape));
        });
        assert!(!cleared);
        assert!(!esc_remaining, "Esc should be consumed on empty field when consume_empty_esc=true");
    }

    #[test]
    fn search_field_and_volume_control_render_cleanly() {
        let ctx = headless_ctx();
        let mut q = "mon".to_string();
        let mut v1 = 1.0_f32;
        let mut v2 = 0.0_f32;
        run_pass(
            &ctx,
            egui::RawInput {
                time: Some(1.0),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))),
                ..Default::default()
            },
            |ui| {
                let mut field_cy = 0.0;
                let mut btn_cy = 0.0;
                ui.horizontal(|ui| {
                    let sf = search_field(ui, &LIGHT, &mut q, "Search", 200.0, "Search", false);
                    assert!(!sf.cleared && !sf.submitted);
                    field_cy = sf.response.rect.center().y;
                    btn_cy = button(ui, &LIGHT, Tone::Accent, None, "Go", vec2(60.0, 36.0)).rect.center().y;
                });
                assert!(
                    (field_cy - btn_cy).abs() <= 1.5,
                    "search_field ({field_cy}) and neighboring 36 px button ({btn_cy}) must align vertically"
                );
                let vc1 = volume_control(ui, &LIGHT, &mut v1, "Call volume", "Mute", "Unmute", VolumeStyle::Editable);
                assert!(!vc1.mute_clicked);
                assert!(vc1.slider.rect.width() > 60.0);
                let vc2 = volume_control(ui, &LIGHT, &mut v2, "Peer volume", "Mute", "Unmute", VolumeStyle::Compact);
                assert!(!vc2.mute_clicked);
                assert!(vc2.slider.rect.width() > 60.0);
            },
        );
    }
}
