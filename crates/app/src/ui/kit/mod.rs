//! The look of the app: a warm light and a warm dark palette, the egui styles
//! built from them, and the painted widgets (pill buttons, round buttons, chips,
//! switches, strips, menus, tabs, sheets) every screen is made of.

mod avatar;
mod controls;
mod fields;
mod layout;
mod menu;
mod motion;
mod sheet;
mod strip;
mod theme;

pub use avatar::*;
pub use controls::*;
pub use fields::*;
pub use layout::*;
pub use menu::*;
pub use motion::*;
pub use sheet::*;
pub use strip::*;
pub use theme::*;

#[cfg(test)]
mod test_util {
    use eframe::egui::{self, Color32, Ui};

    pub fn lum(c: Color32) -> f32 {
        let f = |v: u8| {
            let v = v as f32 / 255.0;
            if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
    }

    pub fn contrast(a: Color32, b: Color32) -> f32 {
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// Run one headless pass, returning whether an immediate repaint was requested.
    pub fn run_pass(ctx: &egui::Context, input: egui::RawInput, f: impl FnMut(&mut Ui)) -> bool {
        let mut out = ctx.run_ui(input, f);
        out.textures_delta.clear();
        out.viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero())
    }

    /// A fresh `egui::Context` warmed up past its initial layout passes.
    pub fn headless_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        for t in [0.1, 0.2] {
            run_pass(&ctx, egui::RawInput { time: Some(t), ..Default::default() }, |_| {});
        }
        ctx
    }
}
