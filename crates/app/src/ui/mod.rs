//! The egui front end. It never blocks: it sends [`Command`]s to the controller,
//! reads the shared [`UiState`] snapshot each frame, and does slow lookups
//! (device and capture-source lists) on background threads.

mod call_view;
mod home;
mod icon;
mod kit;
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
use crate::desktop::{self, tray};
use crate::update::Updater;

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
            .with_inner_size(kit::WINDOW_SIZE)
            .with_min_inner_size(kit::WINDOW_MIN)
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
            kit::apply(&cc.egui_ctx, &kit::PAL);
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
    /// Contact being renamed in the rename sheet: `(id, draft)`.
    rename_contact: Option<(String, String)>,
    rename_focus: bool,
    contact_filter: String,
    // Settings
    /// The settings sheet is open (any phase).
    settings_open: bool,
    /// `settings_open` as of the last frame (see `sync_settings_name`).
    settings_shown: bool,
    /// The settings tab last shown (kept while the app runs).
    settings_tab: settings::SettingsTab,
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
            rename_contact: None,
            rename_focus: false,
            contact_filter: String::new(),
            settings_open: false,
            settings_shown: false,
            settings_tab: settings::SettingsTab::default(),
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
            always_on_top,
            always_on_top_applied: None,
            saved_voice_volume: 1.0,
            saved_share_volume: 1.0,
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
            last_peer: None,
            details_open: None,
            key_activity: Instant::now(),
            motion_applied: None,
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
        self.settings_open = false;
        self.invite_open = false;
        self.picker_open = true;
        self.picker_selected = preselect;
        self.picker_draft = PickerDraft::from_config(&self.shared.config());
        self.source_filter.clear();
        self.sources.value = None;
        self.refresh_sources(ctx);
    }

    pub fn open_invite_modal(&mut self) {
        self.settings_open = false;
        self.picker_open = false;
        self.invite_open = true;
        self.invite_error = None;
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
                } else if state.phase == Phase::InCall && !call.share_starting && !self.picker_open
                {
                    self.open_source_picker(ctx, None);
                }
            }
        }

        // Settings open over any screen; ringing calls keep the screen to themselves.
        if pressed(&keys::SETTINGS) && !matches!(state.phase, Phase::Incoming { .. }) {
            self.toggle_settings();
        }
        // Esc closes the settings sheet before anything behind it reacts.
        if self.settings_open
            && !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.settings_open = false;
        }

        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        if pressed(&keys::FULLSCREEN) && state.phase.is_in_call() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        // Esc leaves full screen (unless a dialog wants Esc to close itself).
        if fullscreen
            && !self.picker_open
            && !self.invite_open
            && !self.settings_open
            && self.rename_contact.is_none()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if !state.phase.is_in_call() && fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }

        if matches!(state.phase, Phase::Outgoing { .. })
            && self.rename_contact.is_none()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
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
            self.fs_controls_rect = None;
            self.remote_video.clear();
            self.remote_video_peer = None;
        }
        // A call coming in takes the whole window: close sheets that would cover it.
        if incoming {
            self.settings_open = false;
            self.rename_contact = None;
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

        let page = egui::Frame::new()
            .fill(kit::PAL.bg)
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
            _ => {
                egui::CentralPanel::default()
                    .frame(page)
                    .show(ui, |ui| self.home(ui, &state));
            }
        }

        if in_call && let Some(info) = &state.call {
            if self.picker_open {
                self.share_picker(&ctx, info);
            }
            if self.invite_open {
                self.invite_sheet(&ctx, &state, info);
            }
        }
        if self.rename_contact.is_some() {
            self.rename_sheet(&ctx);
        }
        self.sync_settings_name();
        if self.settings_open {
            self.settings_sheet(&ctx, &state);
        }
        let lift = if in_call && !fullscreen { -92.0 } else { -18.0 };
        self.toast(&ctx, &state, lift);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        kit::PAL.bg.to_normalized_gamma_f32()
    }
}
