//! The egui front end. It never blocks: it sends [`Command`]s to the controller,
//! reads the shared [`UiState`] snapshot each frame, and does slow lookups
//! (device and capture-source lists) on background threads.

mod call_view;
mod home;
mod icon;
mod theme;
mod widgets;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use eframe::egui::{
    self, Align2, CornerRadius, Key, KeyboardShortcut, Margin, Modifiers, RichText, Stroke,
    TextureHandle, Vec2,
};

use crate::call::{Command, ControllerHandle, NoticeKind, Phase, Shared, UiState, lock};

/// How long a notice stays on screen.
const NOTICE_TTL: Duration = Duration::from_secs(8);

pub fn run(
    ctl: ControllerHandle,
    ctx_slot: Arc<OnceLock<egui::Context>>,
    title: &str,
) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_app_id("call-app")
            .with_inner_size([980.0, 700.0])
            .with_min_inner_size([600.0, 520.0])
            .with_icon(icon::icon_data()),
        ..Default::default()
    };
    eframe::run_native(
        "call-app",
        options,
        Box::new(move |cc| {
            let _ = ctx_slot.set(cc.egui_ctx.clone());
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(App::new(ctl, &cc.egui_ctx)))
        }),
    )
    .map_err(|e| anyhow!("could not open the window: {e}"))
}

/// Result of a background lookup, polled by the UI.
pub struct Loader<T> {
    slot: Arc<Mutex<Option<Result<T, String>>>>,
    pub value: Option<Result<T, String>>,
    pub loading: bool,
}

impl<T> Default for Loader<T> {
    fn default() -> Self {
        Self {
            slot: Arc::default(),
            value: None,
            loading: false,
        }
    }
}

impl<T: Send + 'static> Loader<T> {
    pub fn start(
        &mut self,
        ctx: &egui::Context,
        f: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) {
        if self.loading {
            return;
        }
        self.loading = true;
        let slot = self.slot.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = catch_unwind(AssertUnwindSafe(f))
                .unwrap_or_else(|_| Err("lookup crashed".to_string()));
            *lock(&slot) = Some(res);
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self) {
        if let Some(r) = lock(&self.slot).take() {
            self.value = Some(r);
            self.loading = false;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Home,
    Settings,
}

pub struct Devices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

pub struct App {
    ctl: ControllerHandle,
    shared: Shared,
    tab: Tab,
    // Home
    name_edit: String,
    join_input: String,
    join_error: Option<String>,
    copied_at: Option<Instant>,
    confirm_remove: Option<String>,
    // Settings
    devices: Loader<Devices>,
    // In call
    sources: Loader<Vec<call_video::CaptureSource>>,
    picker_open: bool,
    show_stats: bool,
    remote_tex: Option<TextureHandle>,
    dismissed_notice: Option<Instant>,
    icon_tex: Option<TextureHandle>,
}

impl App {
    fn new(ctl: ControllerHandle, ctx: &egui::Context) -> Self {
        let shared = ctl.shared.clone();
        let name_edit = shared.config().display_name.clone();
        let mut app = Self {
            ctl,
            shared,
            tab: Tab::Home,
            name_edit,
            join_input: String::new(),
            join_error: None,
            copied_at: None,
            confirm_remove: None,
            devices: Loader::default(),
            sources: Loader::default(),
            picker_open: false,
            show_stats: false,
            remote_tex: None,
            dismissed_notice: None,
            icon_tex: None,
        };
        app.refresh_devices(ctx);
        app
    }

    fn send(&self, cmd: Command) {
        self.ctl.send(cmd);
    }

    pub fn refresh_devices(&mut self, ctx: &egui::Context) {
        self.devices.start(ctx, || {
            Ok(Devices {
                inputs: call_audio::input_devices(),
                outputs: call_audio::output_devices(),
            })
        });
    }

    pub fn refresh_sources(&mut self, ctx: &egui::Context) {
        self.sources.start(ctx, || {
            let mut list = call_video::list_sources().map_err(|e| format!("{e:#}"))?;
            // Monitors first, then windows; stable within each group.
            list.sort_by_key(|s| s.kind != call_video::SourceKind::Monitor);
            Ok(list)
        });
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, state: &UiState) {
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::hover());
            let tex = self.icon_texture(ui.ctx()).id();
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().image(tex, r, uv, egui::Color32::WHITE);
            ui.label(
                RichText::new("call-app")
                    .size(17.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.add_space(12.0);

            let in_call = state.phase.is_in_call() || matches!(state.phase, Phase::Outgoing { .. });
            if !in_call {
                for (tab, label) in [(Tab::Home, "Home"), (Tab::Settings, "Settings")] {
                    let selected = self.tab == tab;
                    let text = RichText::new(label).color(if selected {
                        theme::TEXT
                    } else {
                        theme::TEXT_WEAK
                    });
                    if ui
                        .add(
                            egui::Button::selectable(selected, text).min_size(Vec2::new(0.0, 28.0)),
                        )
                        .clicked()
                    {
                        self.tab = tab;
                    }
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (color, text) = match &state.phase {
                    Phase::Starting => (theme::AMBER, "Connecting…".to_string()),
                    Phase::Failed { .. } => (theme::RED, "Offline".to_string()),
                    Phase::Reconnecting { .. } => (theme::AMBER, "Reconnecting…".to_string()),
                    _ => (theme::GREEN, "Online".to_string()),
                };
                widgets::pill(ui, color, &text);
            });
        });
    }

    fn icon_texture(&mut self, ctx: &egui::Context) -> &TextureHandle {
        self.icon_tex.get_or_insert_with(|| {
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [icon::SIZE as usize; 2],
                &icon::rgba(icon::SIZE),
            );
            ctx.load_texture("app-icon", img, egui::TextureOptions::LINEAR)
        })
    }

    /// The latest notice as a toast at the bottom of the window.
    fn notice_toast(&mut self, ctx: &egui::Context, state: &UiState) {
        let Some(n) = &state.notice else { return };
        if n.at.elapsed() > NOTICE_TTL || self.dismissed_notice == Some(n.at) {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        let color = match n.kind {
            NoticeKind::Info => theme::ACCENT,
            NoticeKind::Error => theme::RED,
        };
        egui::Area::new(egui::Id::unique("notice"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -86.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE_HI)
                    .stroke(Stroke::new(1.0, color))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(14, 10))
                    .shadow(ui.visuals().popup_shadow)
                    .show(ui, |ui| {
                        ui.set_max_width(520.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&n.text).color(theme::TEXT));
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("✕").color(theme::TEXT_WEAK))
                                        .frame(false),
                                )
                                .clicked()
                            {
                                self.dismissed_notice = Some(n.at);
                            }
                        });
                    });
            });
    }

    fn shortcuts(&mut self, ctx: &egui::Context, state: &UiState) {
        let mute = KeyboardShortcut::new(Modifiers::COMMAND, Key::M);
        if let Some(call) = &state.call
            && state.phase == Phase::InCall
            && ctx.input_mut(|i| i.consume_shortcut(&mute))
        {
            self.send(Command::SetMuted(!call.muted));
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let state = self.shared.snapshot();
        self.devices.poll();
        self.sources.poll();
        self.shortcuts(&ctx, &state);

        if !state.phase.is_in_call() {
            self.picker_open = false;
            self.remote_tex = None;
        }

        egui::Panel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(16, 10)),
            )
            .show_separator_line(false)
            .show(ui, |ui| self.top_bar(ui, &state));

        match &state.phase {
            Phase::InCall | Phase::Reconnecting { .. } => self.in_call(ui, &state),
            Phase::Outgoing {
                peer_label,
                ringing,
                since,
            } => {
                let (label, ringing, since) = (peer_label.clone(), *ringing, *since);
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG)
                            .inner_margin(Margin::same(24)),
                    )
                    .show(ui, |ui| self.outgoing(ui, &label, ringing, since));
            }
            _ => {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG)
                            .inner_margin(Margin::symmetric(24, 8)),
                    )
                    .show(ui, |ui| match self.tab {
                        Tab::Home => self.home(ui, &state),
                        Tab::Settings => self.settings(ui, &state),
                    });
            }
        }

        if let Phase::Incoming { peer_name, peer_id } = &state.phase {
            self.incoming_modal(&ctx, peer_name, peer_id);
        }
        self.notice_toast(&ctx, &state);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }
}
