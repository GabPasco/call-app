//! The egui front end. It never blocks: it sends [`Command`]s to the controller,
//! reads the shared [`UiState`] snapshot each frame, and does slow lookups
//! (device and capture-source lists) on background threads.

mod call_view;
mod home;
mod icon;
mod self_capture;
mod theme;
mod update_view;
mod video;
mod widgets;

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use eframe::egui::{
    self, Align2, CornerRadius, Key, KeyboardShortcut, Margin, Modifiers, RichText, Role, Sense,
    Stroke, TextureHandle, Vec2, WidgetInfo,
};

use crate::call::{Command, ControllerHandle, NoticeKind, Phase, Shared, UiState, lock};
use crate::desktop::{self, tray};
use crate::update::Updater;
use widgets::{Icon, Kind};

/// How long a notice stays on screen; hovering keeps it open. Errors that land
/// outside a call stay until dismissed or replaced, since they need action.
const NOTICE_TTL: Duration = Duration::from_secs(6);
const ERROR_TTL: Duration = Duration::from_secs(12);

/// The last person we dialed or talked to, for "Call again" after a failure.
struct LastPeer {
    target: String,
    label: String,
    since: Instant,
}

/// Keyboard shortcuts. Shown in tooltips and on the settings page.
pub mod keys {
    use eframe::egui::{Key, KeyboardShortcut, Modifiers};

    pub const MUTE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::M);
    pub const DEAFEN: KeyboardShortcut =
        KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::D);
    pub const SHARE: KeyboardShortcut =
        KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::E);
    pub const HANG_UP: KeyboardShortcut =
        KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::H);
    pub const STATS: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::I);
    pub const SETTINGS: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Comma);
    pub const FULLSCREEN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::NONE, Key::F11);
}

/// "Ctrl+M" style text for a shortcut.
pub fn shortcut_text(ctx: &egui::Context, s: &KeyboardShortcut) -> String {
    ctx.format_shortcut(s)
}

pub fn run(
    ctl: ControllerHandle,
    updater: Updater,
    ctx_slot: Arc<OnceLock<egui::Context>>,
    title: &str,
    start_hidden: bool,
) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_app_id("call-app")
            .with_inner_size([1000.0, 720.0])
            .with_min_inner_size([620.0, 540.0])
            .with_active(!start_hidden)
            .with_icon(icon::icon_data()),
        ..Default::default()
    };
    let base_title = title.to_string();
    eframe::run_native(
        "call-app",
        options,
        Box::new(move |cc| {
            let _ = ctx_slot.set(cc.egui_ctx.clone());
            theme::apply(&cc.egui_ctx);
            let mut app = App::new(
                ctl,
                updater,
                &cc.egui_ctx,
                base_title,
                cc.wgpu_render_state.clone(),
            );
            // Start in the tray only if there is one to come back from. Cloak
            // on Windows so eframe's first-frame `ShowWindow` doesn't flash a
            // blank window before `Visible(false)` hides it.
            if desktop::window::init(&cc.egui_ctx, start_hidden && app.tray.is_some()) {
                desktop::window::set_cloaked(cc, true);
                app.cloaked = true;
            }
            Ok(Box::new(app))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallSettingsTab {
    Audio,
    Share,
    Call,
}

/// Uncommitted screen-sharing preferences edited inside the source picker modal.
/// Committed to config only when the user presses Share/Switch; discarded on Cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PickerDraft {
    pub resolution: crate::config::ShareResolution,
    pub fps: u32,
    pub max_bitrate_kbps: Option<u32>,
    pub codec: crate::config::ShareCodec,
    pub audio: bool,
}

impl PickerDraft {
    pub(super) fn from_config(c: &crate::config::Config) -> Self {
        Self {
            resolution: c.share_max_resolution,
            fps: c.share_fps,
            max_bitrate_kbps: c.share_max_bitrate_kbps,
            codec: c.share_codec,
            audio: c.share_audio,
        }
    }

    pub(super) fn apply_to(self, c: &mut crate::config::Config) {
        c.share_max_resolution = self.resolution;
        c.share_fps = self.fps;
        c.share_max_bitrate_kbps = self.max_bitrate_kbps;
        c.share_codec = self.codec;
        c.share_audio = self.audio;
    }
}

/// Brief "Copied ✓" / "Saved ✓" confirmations, keyed by what was done.
#[derive(Default)]
pub struct Flash {
    what: Option<(&'static str, Instant)>,
}

impl Flash {
    const SHOW_FOR: Duration = Duration::from_millis(1800);

    pub fn set(&mut self, what: &'static str) {
        self.what = Some((what, Instant::now()));
    }

    /// True while `what` was flashed recently. Schedules the repaint that hides it.
    pub fn active(&self, ctx: &egui::Context, what: &str) -> bool {
        match self.what {
            Some((w, at)) if w == what && at.elapsed() < Self::SHOW_FOR => {
                ctx.request_repaint_after(Self::SHOW_FOR.saturating_sub(at.elapsed()));
                true
            }
            _ => false,
        }
    }
}

pub struct App {
    ctl: ControllerHandle,
    shared: Shared,
    updater: Updater,
    /// The update version whose home banner was closed with "Later".
    update_dismissed: Option<semver::Version>,
    tab: Tab,
    base_title: String,
    last_title: String,
    flash: Flash,
    // Home
    name_edit: String,
    join_input: String,
    join_error: Option<String>,
    confirm_remove: Option<String>,
    /// Contact currently being renamed on Home: `(id, draft)`.
    rename_contact: Option<(String, String)>,
    rename_focus: bool,
    contact_filter: String,
    // Settings
    /// Audio devices as last published by call-audio's device watcher.
    devices: Arc<call_audio::AudioDevices>,
    /// Watcher generation of `devices` (0 = no scan finished yet).
    devices_gen: u64,
    // Calls
    incoming_since: Option<Instant>,
    sources: Loader<Vec<call_video::CaptureSource>>,
    picker_open: bool,
    /// The source highlighted in the picker, shared on "Share".
    picker_selected: Option<call_video::CaptureSource>,
    /// Draft quality/audio settings while the source picker is open.
    picker_draft: PickerDraft,
    /// Filter query inside the source picker modal.
    source_filter: String,
    /// In-call "+ Add" invite modal.
    invite_open: bool,
    invite_input: String,
    invite_error: Option<String>,
    /// Last non-zero per-peer volume, for one-click mute/unmute toggles.
    saved_peer_volumes: HashMap<String, f32>,
    /// Tabbed in-call settings panel (Audio, Screen share, Call).
    call_settings_open: bool,
    call_settings_tab: CallSettingsTab,
    call_settings_rect: Option<egui::Rect>,
    settings_btn_rect: Option<egui::Rect>,
    /// Keep the call window floating above other apps.
    always_on_top: bool,
    /// The always-on-top level currently applied to the viewport.
    always_on_top_applied: Option<bool>,
    /// Last non-zero volumes for one-click mute/unmute toggles.
    saved_voice_volume: f32,
    saved_share_volume: f32,
    /// Inline contact rename draft `(peer_id, name)` in the in-call settings panel.
    contact_name_edit: Option<(String, String)>,
    /// Where the full-screen controls and status bar were last drawn; hovering there keeps them up.
    fs_controls_rect: Option<egui::Rect>,
    fs_status_rect: Option<egui::Rect>,
    show_stats: bool,
    /// Since when the call has gone through a relay (`None` while direct or unknown).
    relay_since: Option<Instant>,
    /// Windows Firewall status for this exe, read once per relayed stretch.
    firewall_check: Loader<crate::firewall::Status>,
    /// The elevated "Allow in firewall" fix, while it runs and after.
    firewall_fix: Loader<crate::firewall::FixOutcome>,
    /// The firewall hint was closed; stays hidden until the app restarts.
    firewall_dismissed: bool,
    remote_video: video::RemoteVideo,
    /// Which peer owns the frame currently uploaded into `remote_video`.
    remote_video_peer: Option<String>,
    // Notices
    dismissed_notice: Option<Instant>,
    /// (notice id, when it hides).
    notice_deadline: Option<(Instant, Instant)>,
    last_peer: Option<LastPeer>,
    /// The notice (by time) whose technical details are expanded.
    details_open: Option<Instant>,
    /// Last keyboard input, which wakes the full-screen controls.
    key_activity: Instant,
    /// The reduce-motion setting currently applied to the style.
    motion_applied: Option<bool>,
    icon_tex: Option<TextureHandle>,
    /// Present while `close_to_tray` is on (and the OS has a tray).
    tray: Option<tray::Tray>,
    /// Creating the tray failed; don't retry every frame.
    tray_failed: bool,
    /// The window is being hidden this pass: still draw it, so the last frame
    /// on screen (and in the hide animation) isn't blank.
    hiding: bool,
    /// DWM-cloaked during `--background` startup; uncloaked before showing.
    cloaked: bool,
}

impl App {
    fn new(
        ctl: ControllerHandle,
        updater: Updater,
        ctx: &egui::Context,
        base_title: String,
        render_state: Option<eframe::egui_wgpu::RenderState>,
    ) -> Self {
        let shared = ctl.shared.clone();
        let (name_edit, always_on_top, show_stats, picker_draft) = {
            let c = shared.config();
            (
                c.display_name.clone(),
                c.always_on_top,
                c.show_stats,
                PickerDraft::from_config(&c),
            )
        };
        let mut app = Self {
            ctl,
            shared,
            updater,
            update_dismissed: None,
            tab: Tab::Home,
            last_title: base_title.clone(),
            base_title,
            flash: Flash::default(),
            name_edit,
            join_input: String::new(),
            join_error: None,
            confirm_remove: None,
            rename_contact: None,
            rename_focus: false,
            contact_filter: String::new(),
            devices: Arc::default(),
            devices_gen: 0,
            incoming_since: None,
            sources: Loader::default(),
            picker_open: false,
            picker_selected: None,
            picker_draft,
            source_filter: String::new(),
            invite_open: false,
            invite_input: String::new(),
            invite_error: None,
            saved_peer_volumes: HashMap::new(),
            call_settings_open: false,
            call_settings_tab: CallSettingsTab::Audio,
            call_settings_rect: None,
            settings_btn_rect: None,
            always_on_top,
            always_on_top_applied: None,
            saved_voice_volume: 1.0,
            saved_share_volume: 1.0,
            contact_name_edit: None,
            fs_controls_rect: None,
            fs_status_rect: None,
            show_stats,
            relay_since: None,
            firewall_check: Loader::default(),
            firewall_fix: Loader::default(),
            firewall_dismissed: false,
            remote_video: video::RemoteVideo::new(render_state),
            remote_video_peer: None,
            dismissed_notice: None,
            notice_deadline: None,
            last_peer: None,
            details_open: None,
            key_activity: Instant::now(),
            motion_applied: None,
            icon_tex: None,
            tray: None,
            tray_failed: false,
            hiding: false,
            cloaked: false,
        };
        app.sync_tray();
        // Hot-plug: the watcher thread rescans on device changes; repaint to show them.
        let repaint = ctx.clone();
        call_audio::on_audio_devices_changed(move || {
            if !desktop::window::is_hidden() {
                repaint.request_repaint();
            }
        });
        call_audio::watch_audio_devices();
        app
    }

    /// Create or remove the tray icon to match `close_to_tray`, and keep its
    /// tooltip and call entries current. Cheap when nothing changed.
    fn sync_tray(&mut self) {
        let want = self.shared.config().close_to_tray;
        if !want {
            if self.tray.take().is_some() && desktop::window::is_hidden() {
                // Never leave the window unreachable.
                desktop::window::show_main_window();
            }
            self.tray_failed = false;
            return;
        }
        if self.tray.is_none() && !self.tray_failed {
            let ctl = self.ctl.clone();
            match tray::Tray::new(icon::rgba(TRAY_ICON_SIZE), TRAY_ICON_SIZE, move |a| {
                tray_action(&ctl, a)
            }) {
                Ok(t) => self.tray = Some(t),
                Err(e) => {
                    tracing::warn!("no tray icon, closing the window will quit: {e:#}");
                    self.tray_failed = true;
                }
            }
        }
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        let status = {
            let s = self.shared.state();
            tray::Status {
                tooltip: status_title(&self.base_title, &s),
                call: s
                    .call
                    .as_ref()
                    .filter(|_| s.phase.is_in_call())
                    .map(|c| c.muted),
            }
        };
        tray.set_status(&status);
    }

    fn send(&self, cmd: Command) {
        self.ctl.send(cmd);
    }

    /// Start a call, remembering the peer so a failure can offer "Call again".
    fn dial(&mut self, target: String, label: String) {
        // A fresh attempt replaces whatever the last one reported.
        self.dismissed_notice = self.shared.snapshot().notice.map(|n| n.at);
        self.last_peer = Some(LastPeer {
            target: target.clone(),
            label: label.clone(),
            since: Instant::now(),
        });
        self.send(Command::Dial { target, label });
    }

    fn reduce_motion(&self) -> bool {
        self.shared.config().reduce_motion
    }

    fn hide_self(&self) -> bool {
        self.shared.config().hide_self_from_share
    }

    /// Ask the device watcher for an immediate rescan (it also rescans on its own).
    pub fn refresh_devices(&self) {
        call_audio::refresh_audio_devices();
    }

    /// Pick up a new device snapshot if the watcher published one. One atomic load.
    fn poll_devices(&mut self) {
        let generation = call_audio::audio_devices_generation();
        if generation != self.devices_gen {
            self.devices_gen = generation;
            self.devices = call_audio::audio_devices();
        }
    }

    pub fn refresh_sources(&mut self, ctx: &egui::Context) {
        self.sources.start(ctx, || {
            let mut list = call_video::list_sources().map_err(|e| format!("{e:#}"))?;
            // Monitors first, then windows; stable within each group.
            list.sort_by_key(|s| s.kind != call_video::SourceKind::Monitor);
            Ok(list)
        });
    }

    pub fn open_source_picker(
        &mut self,
        ctx: &egui::Context,
        preselect: Option<call_video::CaptureSource>,
    ) {
        self.call_settings_open = false;
        self.invite_open = false;
        self.picker_open = true;
        self.picker_selected = preselect;
        self.picker_draft = PickerDraft::from_config(&self.shared.config());
        self.source_filter.clear();
        self.sources.value = None;
        self.refresh_sources(ctx);
    }

    pub fn open_invite_modal(&mut self) {
        self.call_settings_open = false;
        self.picker_open = false;
        self.invite_open = true;
        self.invite_error = None;
    }

    pub fn set_always_on_top(&mut self, ctx: &egui::Context, on: bool) {
        self.always_on_top = on;
        self.always_on_top_applied = Some(on);
        self.shared.edit_config(|c| c.always_on_top = on);
        let level = if on {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
    }

    pub fn set_show_stats(&mut self, on: bool) {
        self.show_stats = on;
        self.shared.edit_config(|c| c.show_stats = on);
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, state: &UiState) {
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::hover());
            let tex = self.icon_texture(ui.ctx()).id();
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().image(tex, r, uv, egui::Color32::WHITE);
            ui.label(
                RichText::new("call-app")
                    .size(17.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.add_space(16.0);

            let busy = state.phase.is_in_call() || matches!(state.phase, Phase::Outgoing { .. });
            if !busy {
                for (tab, label) in [(Tab::Home, "Home"), (Tab::Settings, "Settings")] {
                    if tab_button(ui, label, self.tab == tab).clicked() {
                        self.tab = tab;
                    }
                }
            }

            if busy {
                // The call header shows the connection to the peer instead.
                return;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (color, text, tip) = match &state.phase {
                    Phase::Starting => (
                        theme::AMBER,
                        "Connecting…",
                        "Joining the peer-to-peer network.",
                    ),
                    Phase::Failed { .. } => (
                        theme::RED,
                        "Offline",
                        "Couldn't reach the network. See Home to retry.",
                    ),
                    Phase::Reconnecting { .. } => (
                        theme::AMBER,
                        "Reconnecting…",
                        "The connection to your friend dropped. Trying to restore it.",
                    ),
                    _ => (
                        theme::GREEN_TEXT,
                        "Online",
                        "Ready. Friends with your invite code or id can call you.",
                    ),
                };
                widgets::pill(ui, color, text).on_hover_text(tip);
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

    /// The latest notice as a toast at the bottom of the window. Hover keeps it open.
    fn notice_toast(&mut self, ctx: &egui::Context, state: &UiState) {
        let Some(n) = &state.notice else { return };
        let busy = state.phase.is_in_call()
            || matches!(state.phase, Phase::Outgoing { .. } | Phase::Incoming { .. });
        let sticky = n.kind == NoticeKind::Error && !busy;
        let ttl = match n.kind {
            NoticeKind::Info => NOTICE_TTL,
            NoticeKind::Error => ERROR_TTL,
        };
        // Each notice gets a deadline when first shown; hovering pushes it back.
        let deadline = match self.notice_deadline {
            Some((at, d)) if at == n.at => d,
            _ => Instant::now() + ttl,
        };
        if (!sticky && Instant::now() > deadline) || self.dismissed_notice == Some(n.at) {
            return;
        }
        // A failed or dropped call to someone we know how to reach: offer to retry.
        let redial = match (&self.last_peer, &state.phase) {
            (Some(p), Phase::Idle)
                if n.kind == NoticeKind::Error && n.at >= p.since && n.text.contains(&p.label) =>
            {
                Some((p.target.clone(), p.label.clone()))
            }
            _ => None,
        };
        ctx.request_repaint_after(Duration::from_millis(500));
        let (accent, icon) = match n.kind {
            NoticeKind::Info => (theme::ACCENT_HI, Icon::Info),
            NoticeKind::Error => (theme::RED_TEXT, Icon::Warning),
        };
        let in_call = state.phase.is_in_call();
        let lift = if in_call { -104.0 } else { -24.0 };
        let mut focus_inside = false;
        let area = egui::Area::new(egui::Id::unique("notice"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, lift))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE_HI)
                    .stroke(Stroke::new(1.0, theme::BORDER_HI))
                    .corner_radius(CornerRadius::same(theme::RADIUS))
                    .inner_margin(Margin {
                        left: 14,
                        right: 8,
                        top: 8,
                        bottom: 8,
                    })
                    .shadow(ui.visuals().popup_shadow)
                    .show(ui, |ui| {
                        // Never wider than the window: at small sizes "Call again"
                        // moves under the message instead of pushing past the edge.
                        let max_w = (ctx.content_rect().width() - 32.0).clamp(240.0, 560.0);
                        let redial_below = redial.is_some() && max_w < 480.0;
                        let reserved = 18.0 // icon
                            + 36.0 // dismiss
                            + 3.0 * ui.spacing().item_spacing.x
                            + if redial.is_some() && !redial_below { 124.0 } else { 0.0 };
                        ui.set_max_width(max_w);
                        ui.horizontal(|ui| {
                            widgets::icon(ui, icon, 18.0, accent);
                            ui.vertical(|ui| {
                                ui.set_max_width((max_w - reserved).max(120.0));
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let label = ui.add(
                                    egui::Label::new(RichText::new(&n.text).color(theme::TEXT))
                                        .wrap(),
                                );
                                label.widget_info(|| {
                                    WidgetInfo::labeled(
                                        Role::Label,
                                        true,
                                        format!("Notification: {}", n.text),
                                    )
                                });
                                if let Some(detail) = &n.detail {
                                    let open = self.details_open == Some(n.at);
                                    ui.horizontal(|ui| {
                                        let toggle = ui.link(
                                            RichText::new(if open {
                                                "Hide details"
                                            } else {
                                                "Show details"
                                            })
                                            .size(theme::SIZE_SMALL),
                                        );
                                        toggle.widget_info(|| {
                                            WidgetInfo::selected(
                                                Role::Button,
                                                true,
                                                open,
                                                "Technical details",
                                            )
                                        });
                                        focus_inside |= toggle.has_focus();
                                        if toggle.clicked() {
                                            self.details_open =
                                                if open { None } else { Some(n.at) };
                                        }
                                        if open {
                                            let copied =
                                                self.flash.active(ui.ctx(), "notice-detail");
                                            let copy = ui.link(
                                                RichText::new(if copied {
                                                    "Copied"
                                                } else {
                                                    "Copy"
                                                })
                                                .size(theme::SIZE_SMALL),
                                            );
                                            focus_inside |= copy.has_focus();
                                            if copy.clicked() {
                                                ui.ctx().copy_text(detail.clone());
                                                self.flash.set("notice-detail");
                                            }
                                        }
                                    });
                                    if open {
                                        egui::ScrollArea::vertical().max_height(120.0).show(
                                            ui,
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(detail.as_str())
                                                            .monospace()
                                                            .size(11.5)
                                                            .color(theme::TEXT_WEAK),
                                                    )
                                                    .wrap()
                                                    .selectable(true),
                                                );
                                            },
                                        );
                                    }
                                }
                                if redial_below && let Some((target, label)) = &redial {
                                    ui.add_space(4.0);
                                    let again = widgets::btn(
                                        ui,
                                        Kind::Secondary,
                                        Some(Icon::Phone),
                                        "Call again",
                                    )
                                    .on_hover_text(format!("Call {label} again"));
                                    focus_inside |= again.has_focus();
                                    if again.clicked() {
                                        self.dial(target.clone(), label.clone());
                                    }
                                }
                            });
                            if !redial_below && let Some((target, label)) = &redial {
                                let again = widgets::btn(
                                    ui,
                                    Kind::Secondary,
                                    Some(Icon::Phone),
                                    "Call again",
                                )
                                .on_hover_text(format!("Call {label} again"));
                                focus_inside |= again.has_focus();
                                if again.clicked() {
                                    self.dial(target.clone(), label.clone());
                                }
                            }
                            let close = if sticky { "Dismiss (Esc)" } else { "Dismiss" };
                            let dismiss = widgets::icon_btn(ui, Kind::Ghost, Icon::Close, close);
                            focus_inside |= dismiss.has_focus();
                            if dismiss.clicked() {
                                self.dismissed_notice = Some(n.at);
                            }
                        });
                    });
            });
        // Esc dismisses a sticky error when nothing else wants the key.
        if sticky
            && self.dismissed_notice != Some(n.at)
            && ctx.memory(|m| m.focused().is_none())
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.dismissed_notice = Some(n.at);
        }
        let deadline = if area.response.contains_pointer() || focus_inside {
            deadline.max(Instant::now() + Duration::from_secs(3))
        } else {
            deadline
        };
        self.notice_deadline = Some((n.at, deadline));
    }

    fn shortcuts(&mut self, ctx: &egui::Context, state: &UiState) {
        let pressed = |s: &KeyboardShortcut| ctx.input_mut(|i| i.consume_shortcut(s));

        if let Some(call) = &state.call
            && state.phase.is_in_call()
        {
            if pressed(&keys::MUTE) {
                self.send(Command::SetMuted(!call.muted));
            }
            if pressed(&keys::DEAFEN) {
                self.send(Command::SetDeafened(!call.deafened));
            }
            if pressed(&keys::HANG_UP) {
                self.send(Command::HangUp);
            }
            if pressed(&keys::STATS) {
                self.set_show_stats(!self.show_stats);
            }
            if pressed(&keys::SETTINGS) {
                self.call_settings_open = !self.call_settings_open;
                if self.call_settings_open {
                    self.picker_open = false;
                    self.invite_open = false;
                }
            }
            if pressed(&keys::SHARE) {
                if call.sharing.is_some() {
                    self.send(Command::StopShare);
                } else if state.phase == Phase::InCall && !call.share_starting && !self.picker_open
                {
                    self.open_source_picker(ctx, None);
                }
            }
        }

        // Esc closes the in-call settings panel before exiting full screen.
        if self.call_settings_open
            && !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.call_settings_open = false;
        }

        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        if pressed(&keys::FULLSCREEN) && state.phase.is_in_call() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        // Esc leaves full screen (unless a dialog wants Esc to close itself).
        if fullscreen
            && !self.picker_open
            && !self.invite_open
            && !self.call_settings_open
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if !state.phase.is_in_call() && fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }

        match &state.phase {
            Phase::Outgoing { .. } => {
                if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                    self.send(Command::Cancel);
                }
            }
            Phase::Idle | Phase::Starting | Phase::Failed { .. } if pressed(&keys::SETTINGS) => {
                self.tab = if self.tab == Tab::Settings {
                    Tab::Home
                } else {
                    Tab::Settings
                };
            }
            _ => {}
        }
    }

    /// Ask for attention when a call comes in, and keep the window title in sync
    /// so the taskbar shows what's going on. Runs from `App::logic` so minimized
    /// windows still flash and update their title.
    fn window_status(&mut self, ctx: &egui::Context, incoming: bool, title: String) {
        if incoming {
            if !desktop::window::is_hidden() && self.incoming_since.is_none() {
                self.incoming_since = Some(Instant::now());
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Critical,
                ));
            }
        } else if self.incoming_since.take().is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Reset,
            ));
        }

        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }
}

/// Size of the RGBA image handed to the tray; Windows scales it to the small
/// icon size (16 px at 100 %, 32 px at 200 %).
const TRAY_ICON_SIZE: u32 = 32;

/// The window title, also used as the tray tooltip: what's going on, then the app.
fn status_title(base: &str, state: &UiState) -> String {
    let call_title = state
        .call
        .as_ref()
        .map(crate::call::CallInfo::title)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "your friend".into());
    match &state.phase {
        Phase::Incoming {
            peer_name,
            room_peers,
            ..
        } if !room_peers.is_empty() => {
            format!("{peer_name} is inviting you to a call — {base}")
        }
        Phase::Incoming { peer_name, .. } => format!("{peer_name} is calling — {base}"),
        Phase::Outgoing { peer_label, .. } => format!("Calling {peer_label}… — {base}"),
        Phase::InCall => format!("In call with {call_title} — {base}"),
        Phase::Reconnecting { .. } => format!("Reconnecting to {call_title}… — {base}"),
        _ => base.to_string(),
    }
}

/// Runs on the main thread when the user clicks the tray icon or picks a menu
/// entry; must not block.
fn tray_action(ctl: &ControllerHandle, action: tray::Action) {
    match action {
        tray::Action::Open => desktop::window::show_main_window(),
        tray::Action::ToggleMute => {
            let muted = {
                let s = ctl.shared.state();
                s.call
                    .as_ref()
                    .filter(|_| s.phase.is_in_call())
                    .map(|c| c.muted)
            };
            if let Some(muted) = muted {
                ctl.send(Command::SetMuted(!muted));
            }
        }
        tray::Action::HangUp => ctl.send(Command::HangUp),
        tray::Action::Quit => desktop::window::request_quit(),
    }
}

/// A top-bar tab: text with an accent underline when selected.
fn tab_button(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(14.5),
        egui::Color32::PLACEHOLDER,
    );
    let size = Vec2::new(galley.size().x + 24.0, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, label));
    let p = ui.painter();
    if resp.hovered() && !selected {
        p.rect_filled(
            rect,
            CornerRadius::same(theme::RADIUS_SM),
            theme::SURFACE_HI,
        );
    }
    let color = if selected || resp.hovered() {
        theme::TEXT
    } else {
        theme::TEXT_WEAK
    };
    p.galley(
        rect.center() - galley.size() / 2.0 - Vec2::new(0.0, 1.0),
        galley,
        color,
    );
    if selected {
        let bar = egui::Rect::from_center_size(
            egui::pos2(rect.center().x, rect.bottom() - 1.5),
            Vec2::new(rect.width() - 16.0, 3.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), theme::ACCENT_HI);
    }
    if resp.has_focus() {
        widgets::focus_ring(ui, rect, CornerRadius::same(theme::RADIUS_SM));
    }
    resp
}

impl eframe::App for App {
    /// Runs before every `ui`, and also while the window is minimized (eframe
    /// then skips `ui`), so closing, the tray, and taskbar status are handled here.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Close to tray: the title-bar X, Alt+F4 and the taskbar's "Close
        // window" hide the window and keep the app (and any call) running.
        // Quit (tray menu) and "Restart now" (update) close for real.
        //
        // Sign-out / shutdown is never blocked by this: Windows doesn't send
        // WM_CLOSE then, but WM_QUERYENDSESSION / WM_ENDSESSION, which winit
        // 0.30 leaves to DefWindowProc (allow, then the process is ended), so no
        // close request reaches egui and nothing here can cancel it.
        if ctx.input(|i| i.viewport().close_requested())
            && self.tray.is_some()
            && !desktop::window::quitting()
            && !self.updater.restart_requested()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            desktop::window::hide_main_window();
            self.hiding = true;
        }
        self.sync_tray();
        if self.cloaked && !desktop::window::is_hidden() {
            desktop::window::set_cloaked(frame, false);
            self.cloaked = false;
        }
        let (in_call, incoming, title) = {
            let s = self.shared.state();
            (
                s.phase.is_in_call(),
                matches!(s.phase, Phase::Incoming { .. }),
                status_title(&self.base_title, &s),
            )
        };
        if !in_call {
            self.picker_open = false;
            self.invite_open = false;
            self.invite_input.clear();
            self.invite_error = None;
            self.saved_peer_volumes.clear();
            self.call_settings_open = false;
            self.contact_name_edit = None;
            self.fs_status_rect = None;
            self.remote_video.clear();
            self.remote_video_peer = None;
        }
        self.window_status(ctx, incoming, title);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Hidden in the tray: on Windows eframe still runs (and paints) a pass
        // per repaint request, since egui can't tell the window is hidden.
        // Draw nothing and schedule nothing, so the call view's animation timers
        // and video uploads stop until the window is shown again.
        if desktop::window::is_hidden() && !std::mem::take(&mut self.hiding) {
            return;
        }
        let ctx = ui.ctx().clone();
        let state = self.shared.snapshot();
        self.poll_devices();
        self.sources.poll();
        self.shortcuts(&ctx, &state);

        let reduce = self.reduce_motion();
        if self.motion_applied != Some(reduce) {
            ctx.all_styles_mut(|s| s.animation_time = if reduce { 0.0 } else { 1.0 / 12.0 });
            self.motion_applied = Some(reduce);
        }
        if self.always_on_top_applied != Some(self.always_on_top) {
            let level = if self.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
            self.always_on_top_applied = Some(self.always_on_top);
        }
        if ctx.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::Key { pressed: true, .. }))
        }) {
            self.key_activity = Instant::now();
        }
        if let Some(call) = &state.call
            && state.phase.is_in_call()
            && !call.is_group()
            && let Some(peer) = call.peers.first()
            && self
                .last_peer
                .as_ref()
                .is_none_or(|p| p.target != peer.id || p.label != peer.name)
        {
            self.last_peer = Some(LastPeer {
                target: peer.id.clone(),
                label: peer.name.clone(),
                since: Instant::now(),
            });
        }

        self_capture::sync(self_capture::wanted(
            self.hide_self(),
            state.phase.is_in_call(),
            state.call.as_ref(),
        ));
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        if !(fullscreen && state.phase.is_in_call()) {
            egui::Panel::top("top_bar")
                .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 12,
                    bottom: 8,
                }))
                .show_separator_line(false)
                .show(ui, |ui| self.top_bar(ui, &state));
        }

        match &state.phase {
            Phase::InCall | Phase::Reconnecting { .. } => self.in_call(ui, &state, fullscreen),
            Phase::Outgoing {
                peer_label,
                peer_id,
                ringing,
                since,
            } => {
                let (label, id, ringing, since) =
                    (peer_label.clone(), peer_id.clone(), *ringing, *since);
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG)
                            .inner_margin(Margin::same(24)),
                    )
                    .show(ui, |ui| self.outgoing(ui, &label, &id, ringing, since));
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

        if let Phase::Incoming {
            peer_name,
            peer_id,
            room_peers,
        } = &state.phase
        {
            self.incoming_modal(&ctx, peer_name, peer_id, room_peers);
        }
        self.notice_toast(&ctx, &state);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }
}
