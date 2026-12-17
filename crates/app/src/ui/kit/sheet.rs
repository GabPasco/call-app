//! Modal sheets centered below the custom title bar, with content-shrinking
//! vertical sizing, pinned header/top/footer slots, and thin body scrollbars.

use eframe::egui::{self, Color32, CornerRadius, Margin, Rect, RichText, Stroke, Ui};

use super::controls::{Tone, round};
use super::layout::{divider, weak};
use super::motion::reveal_t;
use super::theme::Palette;
use crate::ui::widgets::Icon;

/// Padding inside a sheet's frame.
const SHEET_MARGIN: i8 = 18;
/// Vertical backdrop breathing room around a sheet (16 px top + 16 px bottom).
const SHEET_BACKDROP_Y: f32 = 32.0;
/// First-frame height estimate for a sheet footer (divider ~37 px + ~36 px action row)
/// so sheets with footers never overflow `sheet_bounds` before the footer is measured.
const DEFAULT_FOOTER_ESTIMATE: f32 = 76.0;

/// The part of the window sheets are laid out in: all of it but the custom
/// title bar, which stays above (and usable over) every sheet.
pub fn sheet_bounds(ctx: &egui::Context) -> Rect {
    let mut r = ctx.content_rect();
    r.min.y = (r.min.y + super::super::chrome::top_inset(ctx)).min(r.max.y);
    r
}

/// Sheet width for the current window: `max` at most, never past the edges.
fn sheet_width(ctx: &egui::Context, max: f32) -> f32 {
    // Leave ~20 px of backdrop each side once the frame's margins are added.
    (ctx.content_rect().width() - 40.0 - 2.0 * SHEET_MARGIN as f32).clamp(260.0, max)
}

/// Title row of a sheet with a close button. True when closed.
fn sheet_header(ui: &mut Ui, pal: &Palette, title: &str, extra: Option<&str>) -> bool {
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(18.0).strong().color(pal.text));
        if let Some(e) = extra {
            ui.label(weak(pal, e));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if round(ui, pal, Icon::Close, Tone::Ghost, 30.0, "Close (Esc)", 0.0).clicked() {
                close = true;
            }
        });
    });
    ui.add_space(4.0);
    close
}

/// A modal sheet (picker, invite, settings…) centered in [`sheet_bounds`], with
/// a subtle fade-in entrance (instant with Reduce Motion).
fn sheet<R>(
    ctx: &egui::Context,
    pal: &Palette,
    id: &str,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> egui::ModalResponse<R> {
    let modal_id = egui::Id::unique(id);
    let t = reveal_t(ctx, modal_id.with("reveal"), 0.14);
    let mut shadow = ctx.global_style().visuals.window_shadow;
    shadow.color = shadow.color.gamma_multiply(t);
    // A dark board needs a deeper dim for the sheet to stand apart.
    let backdrop = if pal.dark { 120.0 } else { 76.0 };
    // The default area is anchored at the center of its constrain rect.
    let area = egui::Modal::default_area(modal_id).constrain_to(sheet_bounds(ctx));
    egui::Modal::new(modal_id)
        .area(area)
        .frame(
            egui::Frame::new()
                .fill(pal.surface.gamma_multiply(t))
                .stroke(Stroke::new(1.0, pal.border.gamma_multiply(t)))
                .corner_radius(CornerRadius::same(pal.radius))
                .inner_margin(Margin::same(SHEET_MARGIN))
                .shadow(shadow),
        )
        .backdrop_color(Color32::from_black_alpha((backdrop * t) as u8))
        .show(ctx, |ui| {
            ui.multiply_opacity(t);
            ui.set_width(width);
            add(ui)
        })
}

/// Result returned by [`Sheet::show_sections`].
pub struct SheetResponse<R> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub inner: R,
    #[cfg_attr(not(test), allow(dead_code))]
    pub rect: Rect,
    should_close: bool,
}

impl<R> SheetResponse<R> {
    /// True when the sheet was closed via Esc, backdrop click, or the header `×` button.
    pub fn should_close(&self) -> bool {
        self.should_close
    }
}

/// Sequential section runner passed to [`Sheet::show_sections`], allowing callers
/// whose `top`, `body`, and `footer` slots all mutate `&mut self` (or shared locals)
/// to render each section in order without simultaneous mutable-borrow conflicts.
pub struct SheetSections<'a, 'b> {
    ui: &'a mut Ui,
    pal: &'b Palette,
    modal_id: egui::Id,
    scroll_salt: Option<&'b str>,
    body_spacing: f32,
    max_inner_h: f32,
    start_y: f32,
    footer_reserve: f32,
    scroll_bottom_y: f32,
    footer_rendered: bool,
}

impl<'a, 'b> SheetSections<'a, 'b> {
    /// Pinned region directly below the header and above the scrollable body (e.g. tabs).
    pub fn top<T>(&mut self, add: impl FnOnce(&mut Ui) -> T) -> T {
        let out = add(self.ui);
        self.ui.add_space(4.0);
        out
    }

    /// Scrollable body region that shrinks tightly to its content and caps inside
    /// [`sheet_bounds`], with inner breathing room so focus rings never clip.
    pub fn body<B>(&mut self, add: impl FnOnce(&mut Ui) -> B) -> B {
        let header_and_top_h = (self.ui.cursor().top() - self.start_y).max(0.0);
        let body_max_h = (self.max_inner_h - header_and_top_h - self.footer_reserve).max(80.0);
        let scroll_top_y = self.ui.cursor().top();
        let scroll_out = self.ui.scope(|ui| {
            ui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
            // egui's ScrollArea starts at `available.min(max).max(min_scrolled)` and,
            // with `auto_shrink([false, true])`, shrinks to `min(inner_size, content)`.
            // Inside an unbounded Modal Area `available.y` can be smaller than the viewport,
            // so matching `min_scrolled_height` to `body_max_h` lets the body grow smoothly
            // up to its content height and only scroll once content exceeds `body_max_h`.
            let mut sa = egui::ScrollArea::vertical()
                .max_height(body_max_h)
                .min_scrolled_height(body_max_h)
                .auto_shrink([false, true]);
            if let Some(salt) = self.scroll_salt {
                sa = sa.id_salt(salt);
            } else {
                sa = sa.id_salt(self.modal_id.with("body"));
            }
            sa.show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(5, 4))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = self.body_spacing;
                        add(ui)
                    })
                    .inner
            })
        });
        self.scroll_bottom_y = scroll_top_y + scroll_out.response.rect.height();
        scroll_out.inner.inner
    }

    /// Pinned footer region below the scrollable body, preceded by a [`divider`].
    pub fn footer<F>(&mut self, add: impl FnOnce(&mut Ui) -> F) -> F {
        self.footer_rendered = true;
        divider(self.ui, self.pal);
        let out = add(self.ui);
        let end_y = self.ui.min_rect().bottom();
        let measured = (end_y - self.scroll_bottom_y).max(0.0);
        let footer_key = self.modal_id.with("footer_h");
        let prev = self.ui.ctx().data(|d| d.get_temp::<f32>(footer_key));
        if prev.is_none_or(|p| (p - measured).abs() > 1.0)
            || (self.footer_reserve - measured).abs() > 1.0
        {
            self.ui.ctx().data_mut(|d| d.insert_temp(footer_key, measured));
            self.ui.ctx().request_repaint();
        }
        out
    }

    /// Width of the sheet's inner content area (e.g. for responsive footer layouts).
    pub fn width(&self) -> f32 {
        self.ui.max_rect().width()
    }
}

/// Unified modal sheet builder with pinned header/top/footer slots and a
/// content-shrinking scrollable body that never clips outside [`sheet_bounds`].
pub struct Sheet<'a> {
    id: &'a str,
    title: &'a str,
    subtitle: Option<&'a str>,
    max_width: f32,
    scroll_salt: Option<&'a str>,
    body_spacing: f32,
    has_footer: bool,
}

impl<'a> Sheet<'a> {
    pub fn new(id: &'a str, title: &'a str) -> Self {
        Self {
            id,
            title,
            subtitle: None,
            max_width: 460.0,
            scroll_salt: None,
            body_spacing: 8.0,
            has_footer: false,
        }
    }

    pub fn subtitle(mut self, text: &'a str) -> Self {
        self.subtitle = Some(text);
        self
    }

    pub fn max_width(mut self, max_width: f32) -> Self {
        self.max_width = max_width;
        self
    }

    pub fn scroll_salt(mut self, salt: &'a str) -> Self {
        self.scroll_salt = Some(salt);
        self
    }

    pub fn body_spacing(mut self, y: f32) -> Self {
        self.body_spacing = y;
        self
    }

    /// Hint that this sheet renders a [`SheetSections::footer`], so frame 0 reserves
    /// space for it instead of waiting one repaint for the measured footer height.
    pub fn with_footer(mut self) -> Self {
        self.has_footer = true;
        self
    }

    /// Render a sheet using sequential [`SheetSections`] calls (`s.top`, `s.body`, `s.footer`),
    /// avoiding simultaneous `&mut self` borrows across slots.
    pub fn show_sections<R>(
        self,
        ctx: &egui::Context,
        pal: &Palette,
        add: impl FnOnce(&mut SheetSections<'_, '_>) -> R,
    ) -> SheetResponse<R> {
        let bounds = sheet_bounds(ctx);
        let width = sheet_width(ctx, self.max_width);
        let max_inner_h =
            (bounds.height() - SHEET_BACKDROP_Y - 2.0 * SHEET_MARGIN as f32).max(120.0);
        let modal_id = egui::Id::unique(self.id);
        let footer_key = modal_id.with("footer_h");
        let cached_footer_h = ctx.data(|d| d.get_temp::<f32>(footer_key));
        let footer_reserve = cached_footer_h
            .unwrap_or(if self.has_footer { DEFAULT_FOOTER_ESTIMATE } else { 0.0 });

        let mut header_closed = false;
        let resp = sheet(ctx, pal, self.id, width, |ui| {
            let start_y = ui.cursor().top();
            header_closed |= sheet_header(ui, pal, self.title, self.subtitle);
            let scroll_bottom_y = ui.cursor().top();
            let mut sections = SheetSections {
                ui,
                pal,
                modal_id,
                scroll_salt: self.scroll_salt,
                body_spacing: self.body_spacing,
                max_inner_h,
                start_y,
                footer_reserve,
                scroll_bottom_y,
                footer_rendered: false,
            };
            let inner = add(&mut sections);
            if !sections.footer_rendered && cached_footer_h.is_some_and(|h| h > 1.0) {
                ctx.data_mut(|d| d.insert_temp(footer_key, 0.0_f32));
                ctx.request_repaint();
            }
            inner
        });
        let should_close = resp.should_close() || header_closed;
        let rect = resp.response.rect;
        SheetResponse {
            inner: resp.inner,
            rect,
            should_close,
        }
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::{Pos2, vec2};

    use super::super::controls::{Tone, button};
    use super::super::theme::{LIGHT, apply};
    use super::*;

    #[test]
    fn sheets_stay_below_the_custom_title_bar() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 500.0));
        let mut sheet_rect = Rect::NOTHING;
        for t in 0..4 {
            let input = egui::RawInput {
                time: Some(t as f64),
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let r = sheet(ui.ctx(), &LIGHT, "test_sheet", 300.0, |ui| ui.add_space(300.0));
                sheet_rect = r.response.rect;
            });
            out.textures_delta.clear();
        }
        let inset = crate::ui::chrome::top_inset(&ctx);
        assert_eq!(
            inset,
            if crate::ui::chrome::CUSTOM_TITLE_BAR {
                crate::ui::chrome::BAR_H
            } else {
                0.0
            }
        );
        assert!(sheet_rect.top() >= inset, "sheet {sheet_rect:?} under the bar ({inset})");
        // Centered in the room below the bar, not in the whole window.
        let mid = (inset + screen.bottom()) / 2.0;
        assert!(
            (sheet_rect.center().y - mid).abs() <= 1.0,
            "sheet {sheet_rect:?}, room center {mid}"
        );
        assert_eq!(sheet_bounds(&ctx).top(), inset);

        // Tiny / minimized window: sheet_bounds stays non-inverted.
        let mut tiny = ctx.run_ui(
            egui::RawInput {
                time: Some(5.0),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(0.0, 10.0))),
                ..Default::default()
            },
            |ui| {
                let b = sheet_bounds(ui.ctx());
                assert!(b.min.y <= b.max.y && b.height() >= 0.0, "inverted bounds {b:?}");
            },
        );
        tiny.textures_delta.clear();
    }

    #[test]
    fn unified_sheet_shrinks_to_content_on_tall_viewport() {
        let ctx = egui::Context::default();
        apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 1200.0));
        let mut sheet_rect = Rect::NOTHING;
        for t in 0..5 {
            let input = egui::RawInput {
                time: Some(t as f64),
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let r = Sheet::new("tall_test", "Compact sheet")
                    .subtitle("Short")
                    .max_width(420.0)
                    .show_sections(ui.ctx(), &LIGHT, |s| {
                        s.body(|ui| {
                            ui.allocate_exact_size(vec2(ui.available_width(), 150.0), egui::Sense::hover());
                        });
                        s.footer(|ui| {
                            let _ = button(ui, &LIGHT, Tone::Accent, None, "Done", vec2(80.0, 34.0));
                        });
                    });
                sheet_rect = r.rect;
            });
            out.textures_delta.clear();
        }
        assert!(
            sheet_rect.height() > 200.0 && sheet_rect.height() < 350.0,
            "expected compact sheet shrinking around 150 px body, got height={} ({sheet_rect:?})",
            sheet_rect.height()
        );

        // Medium-tall body (450 px) on a tall viewport must grow to fit all 450 px
        // without getting stuck at egui's small default Area height.
        let mut med_rect = Rect::NOTHING;
        for t in 5..10 {
            let input = egui::RawInput {
                time: Some(t as f64),
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let r = Sheet::new("tall_med_test", "Medium sheet")
                    .max_width(420.0)
                    .show_sections(ui.ctx(), &LIGHT, |s| {
                        s.body(|ui| {
                            ui.allocate_exact_size(vec2(ui.available_width(), 450.0), egui::Sense::hover());
                        });
                    });
                med_rect = r.rect;
            });
            out.textures_delta.clear();
        }
        assert!(
            med_rect.height() >= 500.0 && med_rect.height() < 640.0,
            "expected 450 px body to show unclipped without stretching to screen, got height={} ({med_rect:?})",
            med_rect.height()
        );
    }

    #[test]
    fn unified_sheet_caps_inside_bounds_and_keeps_header_and_footer_visible_on_short_viewport() {
        let ctx = egui::Context::default();
        apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(420.0, 480.0));
        let mut sheet_rect = Rect::NOTHING;
        let mut footer_rect = Rect::NOTHING;
        let mut bounds = Rect::NOTHING;
        for t in 0..6 {
            let input = egui::RawInput {
                time: Some(t as f64),
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                bounds = sheet_bounds(ui.ctx());
                let r = Sheet::new("short_test", "Long sheet")
                    .max_width(420.0)
                    .show_sections(ui.ctx(), &LIGHT, |s| {
                        s.body(|ui| {
                            ui.allocate_exact_size(vec2(ui.available_width(), 900.0), egui::Sense::hover());
                        });
                        s.footer(|ui| {
                            footer_rect = button(ui, &LIGHT, Tone::Accent, None, "Save", vec2(80.0, 34.0)).rect;
                        });
                    });
                sheet_rect = r.rect;
            });
            out.textures_delta.clear();
        }
        assert!(
            sheet_rect.top() >= bounds.top() + 8.0,
            "sheet top clipped: sheet={sheet_rect:?}, bounds={bounds:?}"
        );
        assert!(
            sheet_rect.bottom() <= bounds.bottom() - 8.0,
            "sheet bottom clipped: sheet={sheet_rect:?}, bounds={bounds:?}"
        );
        assert!(
            footer_rect.top() >= sheet_rect.top() && footer_rect.bottom() <= sheet_rect.bottom(),
            "footer must remain visible inside sheet: footer={footer_rect:?}, sheet={sheet_rect:?}"
        );
    }

    #[test]
    fn sheet_with_footer_fits_inside_bounds_on_first_frame() {
        let ctx = egui::Context::default();
        apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(380.0, 480.0));
        let run_once = |t: f64| -> (Rect, Rect, Rect) {
            let mut sheet_rect = Rect::NOTHING;
            let mut footer_rect = Rect::NOTHING;
            let mut bounds = Rect::NOTHING;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    bounds = sheet_bounds(ui.ctx());
                    let r = Sheet::new("first_frame_footer_test", "Share your screen")
                        .max_width(460.0)
                        .with_footer()
                        .show_sections(ui.ctx(), &LIGHT, |s| {
                            s.body(|ui| {
                                ui.allocate_exact_size(vec2(ui.available_width(), 900.0), egui::Sense::hover());
                            });
                            s.footer(|ui| {
                                footer_rect = button(ui, &LIGHT, Tone::Accent, None, "Share", vec2(108.0, 36.0)).rect;
                            });
                        });
                    sheet_rect = r.rect;
                },
            );
            out.textures_delta.clear();
            (sheet_rect, footer_rect, bounds)
        };
        // Pass 0 is egui's invisible Area sizing pass: its measured height must already fit `bounds`.
        let (sheet_rect, _, bounds) = run_once(1.0);
        assert!(
            sheet_rect.height() <= bounds.height() - 16.0,
            "sizing pass sheet height {} exceeds bounds height {}",
            sheet_rect.height(),
            bounds.height()
        );
        // Pass 1 is the first visible frame: centered cleanly with footer inside `bounds`.
        let (sheet_rect, footer_rect, bounds) = run_once(1.016);
        assert!(
            sheet_rect.top() >= bounds.top() && sheet_rect.bottom() <= bounds.bottom() + 0.5,
            "first visible frame sheet overflowed bounds: sheet={sheet_rect:?}, bounds={bounds:?}"
        );
        assert!(
            footer_rect.top() >= sheet_rect.top() && footer_rect.bottom() <= bounds.bottom() + 0.5,
            "first visible frame footer overflowed bounds: footer={footer_rect:?}, bounds={bounds:?}"
        );
    }

    #[test]
    fn unified_sheet_slots_return_inner_and_close_on_escape() {
        let ctx = egui::Context::default();
        apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(460.0, 600.0));
        let mut closed = false;
        let mut inner_val = 0;
        let mut section_w = 0.0;
        for t in 0..3 {
            let mut input = egui::RawInput {
                time: Some(t as f64),
                screen_rect: Some(screen),
                ..Default::default()
            };
            if t == 2 {
                input.events.push(egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut out = ctx.run_ui(input, |ui| {
                let r = Sheet::new("slots_test", "Settings")
                    .subtitle("Saved")
                    .scroll_salt("tab_a")
                    .body_spacing(6.0)
                    .show_sections(ui.ctx(), &LIGHT, |s| {
                        section_w = s.width();
                        s.top(|ui| {
                            ui.label("Tabs");
                        });
                        let v = s.body(|ui| {
                            ui.label("Body");
                            42
                        });
                        s.footer(|ui| {
                            ui.label("Footer");
                        });
                        v
                    });
                inner_val = r.inner;
                closed = r.should_close();
            });
            out.textures_delta.clear();
        }
        assert_eq!(inner_val, 42);
        assert!(section_w > 200.0);
        assert!(closed, "pressing Esc should set SheetResponse::should_close()");
    }
}
