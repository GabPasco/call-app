//! The egui front end. It never blocks: it sends [`Command`]s to the controller,
//! reads the shared [`UiState`] snapshot each frame, and does slow lookups
//! (device and capture-source lists) on background threads.

mod call_view;
mod chat;
mod chrome;
mod home;
mod icon;
mod kit;
#[cfg(test)]
mod layout_tests;
mod self_capture;
mod settings;
mod sheets;
mod update_view;
mod video;
mod widgets;

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use eframe::egui::{self, Key, KeyboardShortcut, Margin, Modifiers};

use crate::call::{Command, ControllerHandle, Phase, Shared, UiState, lock};
use crate::desktop::{self, taskbar, tray};
use crate::update::Updater;

/// How long a notice stays on screen; hovering keeps it open. Errors that land
/// outside a call stay until dismissed or replaced, since they need action.
const NOTICE_TTL: Duration = Duration::from_secs(6);
const ERROR_TTL: Duration = Duration::from_secs(12);

/// The last person we dialed or talked to, for "Again" after a failure.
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
    pub const CHATS: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::T);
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
            // The custom title bar sits inside the window, so grow it by the
            // bar to keep the same room for content as under an OS title bar.
            .with_decorations(!chrome::CUSTOM_TITLE_BAR)
            .with_inner_size(kit::WINDOW_SIZE + chrome_extra())
            .with_min_inner_size(kit::WINDOW_MIN + chrome_extra())
            .with_active(!start_hidden)
            .with_icon(initial_window_icon()),
        wgpu_options: desktop::gpu::wgpu_options(),
        ..Default::default()
    };
    let base_title = title.to_string();
    eframe::run_native(
        "call-app",
        options,
        Box::new(move |cc| {
            let _ = ctx_slot.set(cc.egui_ctx.clone());
            kit::apply(&cc.egui_ctx);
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
            if chrome::CUSTOM_TITLE_BAR {
                desktop::window::style_frameless(cc);
            }
            if desktop::window::init(&cc.egui_ctx, start_hidden && app.tray.is_some()) {
                desktop::window::set_cloaked(cc, true);
                app.cloaked = true;
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow!("could not open the window: {e}"))
}

/// The icon eframe gives the window. None on Windows, where
/// `App::sync_window_icon` sets it: eframe would scale one bitmap to both sizes
/// and couldn't change the taskbar's afterwards.
fn initial_window_icon() -> egui::IconData {
    if cfg!(windows) {
        return egui::IconData::default();
    }
    const SIZE: u32 = 128;
    egui::IconData {
        rgba: icon::rgba(SIZE, false),
        width: SIZE,
        height: SIZE,
    }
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
        self.progress(ctx, what).is_some()
    }

    /// Elapsed fraction (`0.0..1.0`) while `what` is flashing, else `None`.
    pub fn progress(&self, ctx: &egui::Context, what: &str) -> Option<f32> {
        let (w, at) = self.what?;
        if w != what {
            return None;
        }
        let elapsed = at.elapsed();
        if elapsed < Self::SHOW_FOR {
            ctx.request_repaint_after(Self::SHOW_FOR.saturating_sub(elapsed));
            Some((elapsed.as_secs_f32() / Self::SHOW_FOR.as_secs_f32()).clamp(0.0, 1.0))
        } else {
            None
        }
    }
}

/// The single modal sheet currently open over the app, if any.
/// Keeping every sheet in one enum enforces mutual exclusion automatically.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum ActiveSheet {
    #[default]
    None,
    Settings,
    SharePicker,
    Invite,
    Rename { id: String, draft: String },
    NewChat,
    NewGroup,
    GroupInfo(call_proto::chat::GroupId),
    /// A photo or video of a chat, over the whole window.
    Media,
}

impl ActiveSheet {
    pub(super) fn is_open(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub(super) fn is_settings(&self) -> bool {
        matches!(self, Self::Settings)
    }

    pub(super) fn is_share_picker(&self) -> bool {
        matches!(self, Self::SharePicker)
    }
}

pub struct App {
    ctl: ControllerHandle,
    shared: Shared,
    updater: Updater,
    /// The update version whose home banner was closed with "Later".
    update_dismissed: Option<semver::Version>,
    base_title: String,
    last_title: String,
    flash: Flash,
    // Home
    name_edit: String,
    /// The name on the home screen is being edited.
    editing_name: bool,
    /// Focus the name box on the next frame.
    focus_name: bool,
    join_input: String,
    join_error: Option<String>,
    /// Focus the dial box on the next frame.
    focus_query: bool,
    /// A call was ringing or running last frame (to refocus the dial box after).
    was_busy: bool,
    confirm_remove: Option<String>,
    /// The modal sheet currently open (Settings, SharePicker, Invite, or Rename).
    active_sheet: ActiveSheet,
    rename_focus: bool,
    contact_filter: String,
    // Settings
    /// `active_sheet.is_settings()` as of the last frame (see `sync_settings_name`).
    settings_shown: bool,
    /// The settings tab last shown (kept while the app runs).
    settings_tab: settings::SettingsTab,
    /// egui frame time when the user switched tabs inside an already-open settings sheet.
    settings_tab_switched_at: Option<f64>,
    /// Audio devices as last published by call-audio's device watcher.
    devices: Arc<call_audio::AudioDevices>,
    /// Watcher generation of `devices` (0 = no scan finished yet).
    devices_gen: u64,
    // Calls
    incoming_since: Option<Instant>,
    /// When something was last typed, anywhere in the app.
    typed_at: Option<Instant>,
    sources: Loader<Vec<call_video::CaptureSource>>,
    /// The source highlighted in the picker, shared on "Share".
    picker_selected: Option<call_video::CaptureSource>,
    /// Draft quality/audio settings while the source picker is open.
    picker_draft: PickerDraft,
    /// Filter query inside the source picker modal.
    source_filter: String,
    invite_focus: bool,
    invite_input: String,
    invite_error: Option<String>,
    /// Last non-zero per-peer volume, for one-click mute/unmute toggles.
    saved_peer_volumes: HashMap<String, f32>,
    chat: chat::ChatUi,
    /// Keep the call window floating above other apps.
    always_on_top: bool,
    /// The always-on-top level currently applied to the viewport.
    always_on_top_applied: Option<bool>,
    /// Last non-zero volumes for one-click mute/unmute toggles.
    saved_voice_volume: f32,
    saved_share_volume: f32,
    /// Where the full-screen controls were last drawn; hovering there keeps them up.
    fs_controls_rect: Option<egui::Rect>,
    show_stats: bool,
    /// Since when the call has gone through a relay (`None` while direct or unknown).
    relay_since: Option<Instant>,
    /// Windows Firewall status for this exe, read once per relayed stretch.
    firewall_check: Loader<crate::firewall::Status>,
    /// The elevated firewall fix ("Allow"), while it runs and after.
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
    /// O(1) toast exit-opacity smoother: `(notice_at, vis, last_frame)`.
    toast_exit_state: Option<(Instant, f32, Instant)>,
    last_peer: Option<LastPeer>,
    /// The notice (by time) whose technical details are expanded.
    details_open: Option<Instant>,
    /// Last keyboard input, which wakes the full-screen controls.
    key_activity: Instant,
    /// The reduce-motion setting currently applied to the style.
    motion_applied: Option<bool>,
    /// The theme preference currently handed to egui.
    theme_applied: Option<crate::config::ThemeMode>,
    /// The tooltip wrap width currently applied to the style.
    tooltip_w_applied: f32,
    /// Window content size seen by the previous pass, to notice resizes.
    last_content_size: Option<egui::Vec2>,
    /// Present while `close_to_tray` is on (and the OS has a tray).
    tray: Option<tray::Tray>,
    /// Creating the tray failed; don't retry every frame.
    tray_failed: bool,
    /// The tray icon on screen is the light one.
    tray_icon_light: bool,
    /// Theme (light?) and scale the window's icon was made for.
    window_icon_applied: Option<(bool, f32)>,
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
        let (name_edit, always_on_top, show_stats, picker_draft, saved_voice_volume, saved_share_volume) = {
            let c = shared.config();
            (
                c.display_name.clone(),
                c.always_on_top,
                c.show_stats,
                PickerDraft::from_config(&c),
                if c.output_volume > 0.01 { c.output_volume } else { 1.0 },
                if c.share_volume > 0.01 { c.share_volume } else { 1.0 },
            )
        };
        let mut app = Self {
            ctl,
            shared,
            updater,
            update_dismissed: None,
            last_title: base_title.clone(),
            base_title,
            flash: Flash::default(),
            name_edit,
            editing_name: false,
            focus_name: false,
            join_input: String::new(),
            join_error: None,
            focus_query: false,
            was_busy: false,
            confirm_remove: None,
            active_sheet: ActiveSheet::None,
            rename_focus: false,
            contact_filter: String::new(),
            settings_shown: false,
            settings_tab: settings::SettingsTab::default(),
            settings_tab_switched_at: None,
            devices: Arc::default(),
            devices_gen: 0,
            incoming_since: None,
            typed_at: None,
            sources: Loader::default(),
            picker_selected: None,
            picker_draft,
            source_filter: String::new(),
            invite_focus: false,
            invite_input: String::new(),
            invite_error: None,
            saved_peer_volumes: HashMap::new(),
            chat: chat::ChatUi::new(render_state.clone()),
            always_on_top,
            always_on_top_applied: None,
            saved_voice_volume,
            saved_share_volume,
            fs_controls_rect: None,
            show_stats,
            relay_since: None,
            firewall_check: Loader::default(),
            firewall_fix: Loader::default(),
            firewall_dismissed: false,
            remote_video: video::RemoteVideo::new(render_state),
            remote_video_peer: None,
            dismissed_notice: None,
            notice_deadline: None,
            toast_exit_state: None,
            last_peer: None,
            details_open: None,
            key_activity: Instant::now(),
            motion_applied: None,
            theme_applied: None,
            tooltip_w_applied: 0.0,
            last_content_size: None,
            tray: None,
            tray_failed: false,
            tray_icon_light: false,
            window_icon_applied: None,
            hiding: false,
            cloaked: false,
        };
        app.sync_tray(ctx);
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
    /// picture, tooltip and call entries current. Cheap when nothing changed.
    fn sync_tray(&mut self, ctx: &egui::Context) {
        let want = self.shared.config().close_to_tray;
        if !want {
            if self.tray.take().is_some() && desktop::window::is_hidden() {
                // Never leave the window unreachable.
                desktop::window::show_main_window();
            }
            self.tray_failed = false;
            return;
        }
        let light = self.light_icon(ctx);
        if self.tray.is_none() && !self.tray_failed {
            let ctl = self.ctl.clone();
            let size = taskbar::small_icon_size();
            match tray::Tray::new(icon::rgba(size, light), size, move |a| tray_action(&ctl, a)) {
                Ok(t) => {
                    self.tray = Some(t);
                    self.tray_icon_light = light;
                }
                Err(e) => {
                    tracing::warn!("no tray icon, closing the window will quit: {e:#}");
                    self.tray_failed = true;
                }
            }
        }
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        if self.tray_icon_light != light {
            let size = taskbar::small_icon_size();
            match tray.set_icon(icon::rgba(size, light), size) {
                Ok(()) => self.tray_icon_light = light,
                // E.g. Explorer restarting: the next pass tries again.
                Err(e) => tracing::debug!("tray icon: {e:#}"),
            }
        }
        let unread = self.shared.chat.snapshot().unread();
        let status = {
            let s = self.shared.state();
            tray::Status {
                tooltip: status_title(&self.base_title, &s, unread),
                call: s
                    .call
                    .as_ref()
                    .filter(|_| s.phase.is_in_call())
                    .map(|c| c.muted),
            }
        };
        tray.set_status(&status);
    }

    /// The icons follow the app's theme. Read from the setting rather than from
    /// the style on screen, which isn't applied while hidden in the tray.
    fn light_icon(&self, ctx: &egui::Context) -> bool {
        kit::resolve_theme(ctx, self.shared.config().theme) == egui::Theme::Light
    }

    /// Keep the window's icon (taskbar, Alt+Tab) matching the app's theme and the
    /// monitor's scale. Cheap when nothing changed.
    fn sync_window_icon(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let scale = ctx.input(|i| i.viewport().native_pixels_per_point).unwrap_or(1.0);
        let want = (self.light_icon(ctx), scale);
        if self.window_icon_applied != Some(want) {
            taskbar::set_window_icon(frame, scale, |size| icon::rgba(size, want.0));
            self.window_icon_applied = Some(want);
        }
    }

    /// Clear per-call UI state once no call is active.
    pub(super) fn clear_in_call_state(&mut self) {
        if matches!(self.active_sheet, ActiveSheet::SharePicker | ActiveSheet::Invite) {
            self.active_sheet = ActiveSheet::None;
        }
        self.invite_input.clear();
        self.invite_error = None;
        self.saved_peer_volumes.clear();
        self.fs_controls_rect = None;
        self.relay_since = None;
        self.remote_video.clear();
        self.remote_video_peer = None;
        self.leave_call_chat();
    }

    fn send(&self, cmd: Command) {
        self.ctl.send(cmd);
    }

    /// Start a call, remembering the peer so a failure can offer "Again".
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
        self.active_sheet = ActiveSheet::SharePicker;
        self.picker_selected = preselect;
        self.picker_draft = PickerDraft::from_config(&self.shared.config());
        self.source_filter.clear();
        self.sources.value = None;
        self.refresh_sources(ctx);
    }

    pub fn open_invite_modal(&mut self) {
        self.active_sheet = ActiveSheet::Invite;
        self.invite_focus = true;
        self.invite_error = None;
    }

    pub(super) fn open_rename_contact(&mut self, id: String, name: String) {
        self.active_sheet = ActiveSheet::Rename { id, draft: name };
        self.rename_focus = true;
    }

    /// The pin button next to Settings: keep the window above other windows.
    pub(super) fn pin_button(&mut self, ui: &mut egui::Ui, pal: &kit::Palette, d: f32) {
        let (tone, tip) = if self.always_on_top {
            (kit::Tone::Accent, "Stop keeping the window on top")
        } else {
            (kit::Tone::Ghost, "Keep the window on top")
        };
        if kit::round(ui, pal, widgets::Icon::Pin, tone, d, tip, 0.0).clicked() {
            let ctx = ui.ctx().clone();
            self.set_always_on_top(&ctx, !self.always_on_top);
        }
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
            if pressed(&keys::SHARE) {
                if call.sharing.is_some() {
                    self.send(Command::StopShare);
                } else if state.phase == Phase::InCall
                    && !call.share_starting
                    && !self.active_sheet.is_share_picker()
                {
                    self.open_source_picker(ctx, None);
                }
            }
        }

        // Settings open over any screen; ringing calls keep the screen to themselves.
        // (`egui::Modal::should_close()` handles Esc for the settings sheet after
        // open popups and text fields inside it get first crack at the key.)
        if pressed(&keys::SETTINGS) && !matches!(state.phase, Phase::Incoming { .. }) {
            self.toggle_settings();
        }
        let ringing = matches!(state.phase, Phase::Incoming { .. } | Phase::Outgoing { .. });
        if pressed(&keys::CHATS) && !ringing && !self.active_sheet.is_open() {
            self.toggle_chats(state);
        }

        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        if pressed(&keys::FULLSCREEN) && state.phase.is_in_call() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        // Esc leaves full screen (unless a dialog or popup wants Esc to close itself).
        if can_escape_fullscreen(
            fullscreen,
            self.active_sheet.is_open(),
            egui::Popup::is_any_open(ctx),
        ) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if !state.phase.is_in_call() && fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }

        if can_escape_outgoing(
            &state.phase,
            self.active_sheet.is_open(),
            egui::Popup::is_any_open(ctx),
        ) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.send(Command::Cancel);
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

/// Writing text, as opposed to shortcuts and moving around.
fn is_typing(event: &egui::Event) -> bool {
    match event {
        egui::Event::Text(_) | egui::Event::Ime(_) => true,
        egui::Event::Key { key, pressed, .. } => *pressed && *key == Key::Backspace,
        _ => false,
    }
}

/// True when Esc has nothing else to close: no focused widget, no open menu. Read
/// it before the screens run, since egui's menus close on Esc without consuming it.
fn esc_is_free(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.focused()).is_none() && !egui::Popup::is_any_open(ctx)
}

/// True when pressing `Esc` should exit full screen rather than closing an overlay.
fn can_escape_fullscreen(fullscreen: bool, sheet_open: bool, popup_open: bool) -> bool {
    fullscreen && !sheet_open && !popup_open
}

/// True when pressing `Esc` should cancel an outgoing call rather than closing a sheet/popup.
fn can_escape_outgoing(phase: &Phase, sheet_open: bool, popup_open: bool) -> bool {
    matches!(phase, Phase::Outgoing { .. }) && !sheet_open && !popup_open
}

/// The window title, also used as the tray tooltip: what's going on (a call, else
/// unread messages), then the app.
fn status_title(base: &str, state: &UiState, unread: usize) -> String {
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
        _ => match unread {
            0 => base.to_string(),
            1 => format!("1 unread message — {base}"),
            n => format!("{n} unread messages — {base}"),
        },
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
        self.sync_tray(ctx);
        self.sync_window_icon(ctx, frame);
        if self.cloaked && !desktop::window::is_hidden() {
            desktop::window::set_cloaked(frame, false);
            self.cloaked = false;
        }
        let ringing = matches!(self.shared.state().phase, Phase::Incoming { .. });
        let unread = self.notice_unread(ctx, ringing);
        let (in_call, incoming, busy, title) = {
            let s = self.shared.state();
            (
                s.phase.is_in_call(),
                matches!(s.phase, Phase::Incoming { .. }),
                s.phase.is_in_call() || matches!(s.phase, Phase::Outgoing { .. } | Phase::Incoming { .. }),
                status_title(&self.base_title, &s, unread),
            )
        };
        if !in_call {
            self.clear_in_call_state();
        }
        // Leaving the home screen cancels inline name editing so it can't get stuck
        // unfocused when returning to Home after a call.
        if busy && self.editing_name {
            self.editing_name = false;
            self.focus_name = false;
            self.name_edit = self.shared.config().display_name.clone();
        }
        // A call coming in takes the whole window: close sheets that would cover it.
        if incoming {
            self.active_sheet = ActiveSheet::None;
        }
        self.window_status(ctx, incoming, title);
        // `ui` doesn't run for a minimized window, and draws nothing in the tray.
        self.sync_viewing(ctx);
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
        if ctx.input(|i| i.events.iter().any(is_typing)) {
            self.typed_at = Some(Instant::now());
        }
        self.shortcuts(&ctx, &state);
        self.begin_chat();

        let mut style_changed = false;
        let reduce = self.reduce_motion();
        if self.motion_applied != Some(reduce) {
            ctx.all_styles_mut(|s| s.animation_time = if reduce { 0.0 } else { 1.0 / 12.0 });
            self.motion_applied = Some(reduce);
            style_changed = true;
        }
        // Both styles are built once at startup; this only flips egui's
        // preference when the setting changes. Under "System", egui follows the
        // OS theme itself (winit reports changes), so nothing runs per frame.
        let theme = self.shared.config().theme;
        style_changed |= kit::sync_theme(&ctx, theme, &mut self.theme_applied);
        // eframe paints once per resize event and then waits for the next event.
        // On Windows the frame presented for the final size of a drag is
        // occasionally not the one the compositor shows, leaving the window at
        // its old size with a black band along the edge until something else
        // repaints. One extra pass after the size stops changing fixes that; it
        // costs a single frame per resize and never repaints an idle window.
        settle_after_resize(&ctx, &mut self.last_content_size);
        let tip_w = kit::tooltip_width(ctx.content_rect().width());
        if (tip_w - self.tooltip_w_applied).abs() > 1.0 {
            ctx.all_styles_mut(|s| s.spacing.tooltip_width = tip_w);
            self.tooltip_w_applied = tip_w;
            style_changed = true;
        }
        if style_changed {
            // This pass's root Ui was made with the previous style: restyle it so
            // the switch frame isn't half old style, half new.
            ui.set_style(ctx.global_style());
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
        let in_call = state.phase.is_in_call();
        // Back home after a call: ready to dial again from the keyboard.
        let busy = in_call || matches!(state.phase, Phase::Outgoing { .. } | Phase::Incoming { .. });
        if self.was_busy && !busy {
            self.focus_query = true;
        }
        self.was_busy = busy;
        if matches!(state.phase, Phase::Incoming { .. }) {
            self.incoming_keys(&ctx);
        }

        let esc_free = esc_is_free(&ctx);
        let video_fullscreen = fullscreen
            && state.call.as_ref().is_some_and(|c| c.watched().is_some())
            && self.remote_video.texture().is_some();
        if chrome::CUSTOM_TITLE_BAR && !fullscreen {
            chrome::title_bar(ui, kit::palette(&ctx), &self.last_title);
        }
        let page = egui::Frame::new()
            .fill(kit::palette(&ctx).bg)
            .inner_margin(Margin::symmetric(18, 14));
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
                    .frame(page)
                    .show(ui, |ui| self.outgoing(ui, &label, &id, ringing, since));
            }
            Phase::Incoming {
                peer_name,
                peer_id,
                room_peers,
            } => {
                let (name, id, room) = (peer_name.clone(), peer_id.clone(), room_peers.clone());
                egui::CentralPanel::default()
                    .frame(page)
                    .show(ui, |ui| self.incoming(ui, &name, &id, &room));
            }
            _ if self.chat.open => {
                egui::CentralPanel::default()
                    .frame(page.inner_margin(Margin::ZERO))
                    .show(ui, |ui| self.chat_page(ui, &state));
            }
            _ => {
                egui::CentralPanel::default()
                    .frame(page)
                    .show(ui, |ui| self.home(ui, &state));
            }
        }

        self.sync_settings_name();
        match self.active_sheet {
            ActiveSheet::None => {}
            ActiveSheet::SharePicker => {
                if in_call && let Some(info) = &state.call {
                    self.share_picker(&ctx, info);
                }
            }
            ActiveSheet::Invite => {
                if in_call && let Some(info) = &state.call {
                    self.invite_sheet(&ctx, &state, info);
                }
            }
            ActiveSheet::Rename { .. } => self.rename_sheet(&ctx),
            ActiveSheet::Settings => self.settings_sheet(&ctx, &state),
            _ => self.chat_sheets(&ctx, &state),
        }
        self.sync_viewing(&ctx);
        let lift = toast_lift(in_call, video_fullscreen, self.fs_controls_rect.is_some());
        self.toast(&ctx, &state, lift - self.chat_lift(), esc_free);
        self.chat_esc(&ctx, &state, esc_free);
        if chrome::CUSTOM_TITLE_BAR {
            chrome::resize_edges(&ctx);
        }
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        // eframe passes the visuals of the theme in effect.
        visuals.panel_fill.to_normalized_gamma_f32()
    }
}

/// Extra window height taken by the custom title bar, if any.
fn chrome_extra() -> egui::Vec2 {
    egui::vec2(0.0, if chrome::CUSTOM_TITLE_BAR { chrome::BAR_H } else { 0.0 })
}

/// How long after the last resize to paint once more (see `App::ui`).
const RESIZE_SETTLE_REPAINT: Duration = Duration::from_millis(100);

/// True when the window content changed size since the previous pass.
fn resized_since(prev: Option<egui::Vec2>, now: egui::Vec2) -> bool {
    prev.is_some_and(|p| (p - now).abs().max_elem() >= 0.5)
}

/// Schedule one repaint [`RESIZE_SETTLE_REPAINT`] after the window size changes.
fn settle_after_resize(ctx: &egui::Context, last: &mut Option<egui::Vec2>) {
    let size = ctx.content_rect().size();
    if resized_since(*last, size) {
        ctx.request_repaint_after(RESIZE_SETTLE_REPAINT);
    }
    *last = Some(size);
}

fn toast_lift(in_call: bool, video_fullscreen: bool, fs_controls_visible: bool) -> f32 {
    if in_call && (!video_fullscreen || fs_controls_visible) {
        -92.0
    } else {
        -18.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_settle_repaint_only_follows_a_size_change() {
        let a = egui::vec2(468.0, 640.0);
        // First pass has nothing to compare against.
        assert!(!resized_since(None, a));
        // Idle passes at the same size schedule nothing (no repaint loop).
        assert!(!resized_since(Some(a), a));
        assert!(!resized_since(Some(a), a + egui::vec2(0.2, 0.0)));
        // Any real change, vertical or horizontal, schedules one settle pass.
        assert!(resized_since(Some(a), egui::vec2(468.0, 700.0)));
        assert!(resized_since(Some(a), egui::vec2(380.0, 640.0)));
    }

    #[test]
    fn resize_settle_repaint_is_requested_once_per_resize() {
        let ctx = egui::Context::default();
        let mut last = None;
        // Returns the repaint delay the pass asked for (`None`: sleep until input).
        let mut pass = |size: egui::Vec2| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| settle_after_resize(ui.ctx(), &mut last));
            out.textures_delta.clear();
            out.viewport_output
                .values()
                .map(|v| v.repaint_delay)
                .min()
                .filter(|d| *d < Duration::from_secs(60))
        };
        let a = egui::vec2(468.0, 640.0);
        let b = egui::vec2(468.0, 760.0);
        // The first passes of a fresh context settle egui itself; skip them.
        pass(a);
        pass(a);
        assert_eq!(pass(a), None, "idle at a steady size: no repaint scheduled");
        assert_eq!(pass(b), Some(RESIZE_SETTLE_REPAINT), "a resize schedules a settle pass");
        assert_eq!(pass(b), None, "the settle pass itself schedules nothing more");
        assert_eq!(pass(b), None);
    }

    #[test]
    fn flash_progress_tracks_key_and_expiry() {
        let ctx = egui::Context::default();
        let mut f = Flash::default();
        assert!(!f.active(&ctx, "ticket"));
        assert_eq!(f.progress(&ctx, "ticket"), None);

        f.set("ticket");
        let p = f.progress(&ctx, "ticket").expect("active right after set");
        assert!((0.0..1.0).contains(&p));
        assert!(f.active(&ctx, "ticket"));
        assert!(!f.active(&ctx, "other"));

        // Expired flash returns None.
        f.what = Some(("ticket", Instant::now() - Flash::SHOW_FOR - Duration::from_millis(10)));
        assert_eq!(f.progress(&ctx, "ticket"), None);
        assert!(!f.active(&ctx, "ticket"));
    }

    #[test]
    fn esc_precedence_yields_to_open_popups_and_settings() {
        let outgoing = Phase::Outgoing {
            peer_label: "Bob".into(),
            peer_id: "bob".into(),
            ringing: true,
            since: Instant::now(),
        };
        assert!(can_escape_fullscreen(true, false, false));
        // Open right-click menu or sheet in fullscreen absorbs Esc instead of exiting fullscreen.
        assert!(!can_escape_fullscreen(true, false, true));
        assert!(!can_escape_fullscreen(true, true, false));

        assert!(can_escape_outgoing(&outgoing, false, false));
        // Open sheet or dropdown inside settings must not cancel the outgoing call.
        assert!(!can_escape_outgoing(&outgoing, true, false));
        assert!(!can_escape_outgoing(&outgoing, false, true));
        assert!(!can_escape_outgoing(&outgoing, true, true));
    }

    #[test]
    fn toast_lift_clears_control_pill_and_visible_fullscreen_controls() {
        // Home / ringing: low near bottom edge.
        assert_eq!(toast_lift(false, false, false), -18.0);
        // Normal call (and F11 voice call without watched video): clears control_pill.
        assert_eq!(toast_lift(true, false, false), -92.0);
        // Video fullscreen with controls shown: clears fs_controls.
        assert_eq!(toast_lift(true, true, true), -92.0);
        // Video fullscreen with controls auto-hidden: low near bottom edge.
        assert_eq!(toast_lift(true, true, false), -18.0);
    }
}
