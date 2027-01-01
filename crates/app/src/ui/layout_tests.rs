//! Draws the real in-call screen and its sheets without a window, at the window
//! sizes people use, and checks that nothing runs off the sides.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, Pos2, Rect, Shape, Vec2, vec2};

use super::{ActiveSheet, App, chrome, chrome_extra, kit};
use crate::call::{CallInfo, ControllerHandle, Notice, NoticeKind, PeerInfo, PeerStatus, Phase, Shared};
use crate::call_log::CallLogConfig;
use crate::config::{Config, ConfigStore};
use crate::update::Updater;

/// A sheet or page to draw on top of the call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sheet {
    None,
    Share,
    Invite,
    Settings,
    Rename,
}

pub(super) struct Rig {
    pub ctx: egui::Context,
    pub app: App,
    time: f64,
    /// The window has the keyboard.
    pub focused: bool,
    /// Files let go over the window, for the next pass.
    pub dropped: Vec<egui::DroppedFileHandle>,
    _rt: Option<tokio::runtime::Runtime>,
    _dir: Option<OwnDir>,
}

/// Where one rig's settings are saved. Shared with the tests running next to it, saving
/// fails now and then, and the app says so on screen.
struct OwnDir(std::path::PathBuf);

impl OwnDir {
    fn new() -> Self {
        static MADE: AtomicU32 = AtomicU32::new(0);
        let n = MADE.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("call-app-layout-{}-{n}", std::process::id())))
    }
}

impl Drop for OwnDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What one settled pass painted.
struct Painted {
    screen: Rect,
    /// Area available to modal sheets (excluding any custom title bar).
    bounds: Rect,
    /// Outer rect of the active modal sheet, if one was drawn.
    sheet: Option<Rect>,
    /// Every line of text: `(text, where it was painted, its clip rect)`.
    texts: Vec<(String, Rect, Rect)>,
    /// The notice card, if one is up.
    toast: Option<Rect>,
    /// Centers of the filled circles of radius 12 (the toast's icon badge).
    badges: Vec<Pos2>,
}

impl Painted {
    fn find(&self, text: &str) -> Rect {
        self.texts
            .iter()
            .find(|(t, ..)| t == text)
            .unwrap_or_else(|| panic!("{text:?} not painted; got {:?}", self.texts))
            .1
    }

    /// Text cut off by the window's sides or by whatever it is drawn in.
    fn cut_off_sideways(&self) -> Vec<&(String, Rect, Rect)> {
        cut_off(&self.texts, self.screen)
    }
}

fn cut_off(texts: &[(String, Rect, Rect)], screen: Rect) -> Vec<&(String, Rect, Rect)> {
    texts
        .iter()
        .filter(|(_, r, clip)| {
            let seen = clip.intersect(screen);
            // Scrolled out of view vertically: not visible at all.
            r.bottom() > seen.top()
                && r.top() < seen.bottom()
                && (r.left() < seen.left() - 0.5 || r.right() > seen.right() + 0.5)
        })
        .collect()
}

pub(super) fn collect_texts(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect)>) {
    match shape {
        Shape::Vec(v) => v.iter().for_each(|s| collect_texts(s, clip, out)),
        Shape::Text(t) if !t.galley.text().trim().is_empty() => {
            // The line box, not the ink, so lines of different letters compare.
            let at = t.galley.rect.translate(t.pos.to_vec2());
            out.push((t.galley.text().to_string(), at, clip));
        }
        _ => {}
    }
}

impl Rig {
    pub fn new(info: CallInfo) -> Self {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let own = OwnDir::new();
        let dir = own.0.clone();
        let config = Config {
            display_name: "Probe".into(),
            // No tray icon, no animations: every pass is the settled look.
            close_to_tray: false,
            reduce_motion: true,
            ..Default::default()
        };
        let log = CallLogConfig {
            dir: dir.clone(),
            profile: None,
            force_disabled: true,
        };
        let shared = Shared::new(config, ConfigStore::at(dir.join("config.toml")), log, Arc::new(|| {}));
        {
            let mut s = shared.state();
            s.phase = Phase::InCall;
            s.my_id = Some("me".into());
            s.call = Some(info);
        }
        let mut rig = Self::with(shared, rt.handle());
        rig._rt = Some(rt);
        rig._dir = Some(own);
        rig
    }

    /// The app around `shared`.
    pub fn with(shared: Shared, rt: &tokio::runtime::Handle) -> Self {
        let ctx = egui::Context::default();
        kit::apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let updater = Updater::new(rt, shared.clone());
        let app = App::new(ControllerHandle::detached(shared), updater, &ctx, "call-app".into(), None);
        Self { ctx, app, time: 0.0, focused: true, dropped: Vec::new(), _rt: None, _dir: None }
    }

    /// One frame of the whole app, as eframe runs it, in a focused window.
    /// `content` is the window without its title bar.
    pub fn pass(&mut self, content: Vec2, scale: f32, events: Vec<egui::Event>) -> egui::FullOutput {
        use eframe::App as _;
        let screen = Rect::from_min_size(Pos2::ZERO, content + chrome_extra());
        self.time += 0.1;
        let mut input =
            egui::RawInput { time: Some(self.time), screen_rect: Some(screen), events, ..Default::default() };
        input.dropped_files = std::mem::take(&mut self.dropped);
        let window = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
        window.native_pixels_per_point = Some(scale);
        window.focused = Some(self.focused);
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        self.ctx.run_ui(input, |ui| {
            app.logic(&ui.ctx().clone(), &mut frame);
            app.ui(ui, &mut frame);
        })
    }

    /// Run the whole app for a frame with `events`, then until it settles. Returns the
    /// text on screen.
    pub fn run(&mut self, content: Vec2, events: Vec<egui::Event>) -> Vec<(String, Rect, Rect)> {
        let mut events = Some(events);
        let mut texts = Vec::new();
        for _ in 0..5 {
            let mut out = self.pass(content, 1.0, events.take().unwrap_or_default());
            out.textures_delta.clear();
            texts.clear();
            for s in &out.shapes {
                collect_texts(&s.shape, s.clip_rect, &mut texts);
            }
        }
        texts
    }

    /// Check that what is on screen asks for no frames (a text cursor must not blink). One
    /// frame can't tell: threads that finish something, such as a picture or the first look
    /// at the audio devices, ask for one whenever that is. So several in a row have to be
    /// quiet, and it has until `patience` is over, and 50 frames, to get there.
    pub fn rests(&mut self, content: Vec2, patience: Duration) -> Result<(), String> {
        let started = Instant::now();
        let (mut frames, mut quiet) = (0, 0);
        let mut causes = Vec::new();
        while quiet < 5 {
            if frames >= 50 && started.elapsed() >= patience {
                return Err(format!("still asks for frames after {frames}, last from {causes:?}"));
            }
            let mut out = self.pass(content, 1.0, vec![]);
            out.textures_delta.clear();
            let again = out.viewport_output.values().map(|v| v.repaint_delay).min().unwrap_or(Duration::MAX);
            quiet = if again > Duration::from_secs(10) { quiet + 1 } else { 0 };
            frames += 1;
            let asked = self.ctx.repaint_causes();
            if !asked.is_empty() {
                causes = asked;
            }
        }
        Ok(())
    }

    pub fn click(&mut self, pos: Pos2, button: egui::PointerButton, content: Vec2) -> Vec<(String, Rect, Rect)> {
        let modifiers = egui::Modifiers::NONE;
        self.run(content, vec![egui::Event::PointerMoved(pos)]);
        self.run(content, vec![egui::Event::PointerButton { pos, button, pressed: true, modifiers }]);
        self.run(content, vec![egui::Event::PointerButton { pos, button, pressed: false, modifiers }])
    }

    pub fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers, content: Vec2) -> Vec<(String, Rect, Rect)> {
        let event = |pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
        self.run(content, vec![egui::Event::ModifiersChanged(modifiers), event(true)]);
        let none = egui::Modifiers::NONE;
        self.run(content, vec![event(false), egui::Event::ModifiersChanged(none)])
    }

    /// Draw the call with `sheet` over it in a window with room for `content`.
    fn paint(&mut self, content: Vec2, sheet: Sheet) -> Painted {
        let screen = Rect::from_min_size(Pos2::ZERO, content + chrome_extra());
        let (mut texts, mut badges) = (Vec::new(), Vec::new());
        let mut bounds = screen;
        self.app.active_sheet = match sheet {
            Sheet::None => ActiveSheet::None,
            Sheet::Share => ActiveSheet::SharePicker,
            Sheet::Invite => ActiveSheet::Invite,
            Sheet::Settings => ActiveSheet::Settings,
            Sheet::Rename => ActiveSheet::Rename {
                id: "peer-a".into(),
                draft: "Alice".into(),
            },
        };
        // A few passes, so areas, cached footer heights and scroll views settle.
        for _ in 0..5 {
            self.time += 1.0;
            let input = egui::RawInput {
                time: Some(self.time),
                screen_rect: Some(screen),
                ..Default::default()
            };
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| {
                let ctx = ui.ctx().clone();
                let state = app.shared.snapshot();
                if chrome::CUSTOM_TITLE_BAR {
                    chrome::title_bar(ui, kit::palette(&ctx), &super::status_title("call-app", &state, 0));
                }
                bounds = kit::sheet_bounds(&ctx);
                app.in_call(ui, &state, false);
                let info = state.call.as_ref().unwrap();
                match sheet {
                    Sheet::None => {}
                    Sheet::Share => app.share_picker(&ctx, info),
                    Sheet::Invite => app.invite_sheet(&ctx, &state, info),
                    Sheet::Settings => app.settings_sheet(&ctx, &state),
                    Sheet::Rename => app.rename_sheet(&ctx),
                }
                app.toast(&ctx, &state, -92.0, true);
            });
            out.textures_delta.clear();
            texts.clear();
            badges.clear();
            for s in &out.shapes {
                if let Shape::Circle(c) = &s.shape
                    && c.radius == 12.0
                {
                    badges.push(c.center);
                }
                collect_texts(&s.shape, s.clip_rect, &mut texts);
            }
        }
        let sheet_id = match sheet {
            Sheet::None => None,
            Sheet::Share => Some("share_picker"),
            Sheet::Invite => Some("invite"),
            Sheet::Settings => Some("settings"),
            Sheet::Rename => Some("rename_contact"),
        };
        let sheet = sheet_id.and_then(|id| self.ctx.memory(|m| m.area_rect(egui::Id::unique(id))));
        let toast = self.ctx.memory(|m| m.area_rect(egui::Id::unique("toast")));
        Painted { screen, bounds, sheet, texts, toast, badges }
    }
}

fn one_to_one() -> CallInfo {
    CallInfo::new("aNi".into(), "peer-a".into(), false)
}

/// A group call with someone still being invited.
fn inviting() -> CallInfo {
    let mut c = one_to_one();
    c.peers.push(PeerInfo::new("peer-b".into(), "Ardeshir".into(), PeerStatus::Inviting));
    c
}

/// Everything at once: long names, a live share and an unhappy link.
fn crowded() -> CallInfo {
    let mut c = inviting();
    c.peers[0].name = "Maximiliana Wolfeschlegelsteinhausen".into();
    c.sharing = Some("Monitor 1 — 3840×2160 (primary)".into());
    c.sharing_resolution = Some((3840, 2160));
    c.sharing_fps = 60;
    c.sharing_audio = true;
    c.audio_error = Some("device lost".into());
    c.stats.ping_ms = Some(12_444);
    c.stats.path = call_net::PathKind::Relay;
    c
}

fn sources() -> Vec<call_video::CaptureSource> {
    let source = |id, name: &str, kind| call_video::CaptureSource { id, name: name.into(), kind };
    let mut v = vec![source(1, "Monitor 1 — 3840×2160 (primary)", call_video::SourceKind::Monitor)];
    for i in 2..9 {
        v.push(source(i, "A window with quite a long title — Some Application Name", call_video::SourceKind::Window));
    }
    v
}

#[test]
fn nothing_in_a_call_runs_off_the_sides() {
    let widths = [kit::WINDOW_MIN.x, 400.0, 433.0, kit::WINDOW_SIZE.x, 520.0, 560.0, 700.0];
    for (what, info) in [("1:1", one_to_one()), ("inviting", inviting()), ("crowded", crowded())] {
        let mut rig = Rig::new(info);
        rig.app.sources.value = Some(Ok(sources()));
        for w in widths {
            for h in [kit::WINDOW_MIN.y, kit::WINDOW_SIZE.y] {
                for sheet in [Sheet::None, Sheet::Share, Sheet::Invite, Sheet::Settings] {
                    let p = rig.paint(vec2(w, h), sheet);
                    let cut = p.cut_off_sideways();
                    assert!(cut.is_empty(), "{what}, {sheet:?} at {w}x{h}: cut off {cut:#?}");
                }
            }
        }
    }
}

#[test]
fn a_status_note_does_not_move_the_tile_it_is_on() {
    let size = vec2(kit::WINDOW_SIZE.x, kit::WINDOW_SIZE.y);
    let mut call = inviting();
    call.peers.push(PeerInfo::new("peer-c".into(), "Bo".into(), PeerStatus::Connected));
    let mut rig = Rig::new(call);
    let pending = rig.paint(size, Sheet::None);
    pending.find("Inviting…");
    // Same row: the person being invited lines up with the one already here.
    assert_eq!(pending.find("Ardeshir").center().y, pending.find("Bo").center().y);
    let before = pending.find("Ardeshir");

    rig.app.shared.state().call.as_mut().unwrap().peers[1].status = PeerStatus::Connected;
    let connected = rig.paint(size, Sheet::None);
    assert!(!connected.texts.iter().any(|(t, ..)| t == "Inviting…"));
    assert_eq!(connected.find("Ardeshir"), before, "the tile jumped when they joined");
}

#[test]
fn toast_text_and_icon_are_centered_in_the_card() {
    let long = "Couldn't reach Ardeshir. They may be offline or have the app closed.";
    let detail = "timed out\nafter 30 s";
    for (text, detail, open) in [
        ("Link copied", None, false),
        (long, None, false),
        ("Call failed", Some(detail), false),
        (long, Some(detail), false),
        (long, Some(detail), true),
    ] {
        for w in [kit::WINDOW_MIN.x, kit::WINDOW_SIZE.x, 700.0] {
            let mut rig = Rig::new(one_to_one());
            let at = Instant::now();
            rig.app.shared.state().notice = Some(Notice {
                text: text.into(),
                detail: detail.map(Into::into),
                kind: NoticeKind::Error,
                at,
            });
            rig.app.details_open = open.then_some(at);
            let p = rig.paint(vec2(w, 620.0), Sheet::None);
            let what = format!("{text:?}, detail {detail:?}, open {open}, at {w}");
            let card = p.toast.expect("toast shown");
            let mut block = p.find(text);
            if let Some(d) = detail {
                block |= p.find(if open { d } else { "Show details" });
            }
            let mid = card.center().y;
            assert!((block.center().y - mid).abs() <= 1.0, "{what}: text {block:?} in {card:?}");
            assert!(p.badges.iter().any(|b| (b.y - mid).abs() <= 1.0), "{what}: badge {:?} in {card:?}", p.badges);
            assert!(card.left() >= 0.0 && card.right() <= w, "{what}: card {card:?}");
            assert!(p.cut_off_sideways().is_empty(), "{what}");
        }
    }
}

#[test]
fn watched_share_all_settings_tabs_and_stats_stay_inside_window() {
    use super::settings::SettingsTab;
    use crate::config::{Contact, ShareCodec};

    let widths = [kit::WINDOW_MIN.x, kit::WINDOW_SIZE.x];

    // Watched share waiting stage + multi-sharer chips with 48-char wide names.
    let mut watched = crowded();
    watched.peers[0].name = "W".repeat(48);
    watched.peers[0].remote_share = Some((1920, 1080));
    watched.peers[1].name = "M".repeat(48);
    watched.peers[1].remote_share = Some((2560, 1440));
    watched.watched_share = Some(watched.peers[0].id.clone());
    let mut rig = Rig::new(watched);
    for w in widths {
        let p = rig.paint(vec2(w, kit::WINDOW_MIN.y), Sheet::None);
        let cut = p.cut_off_sideways();
        assert!(cut.is_empty(), "watched share + sharer chips at {w}: {cut:#?}");
    }

    // All four Settings tabs, stats overlay, and Invite with long names/devices.
    let mut rig = Rig::new(crowded());
    rig.app.show_stats = true;
    rig.app.shared.edit_config(|c| {
        c.share_codec = ShareCodec::Hevc;
        c.input_device = Some("Unplugged USB Studio Condenser Microphone".into());
        c.output_device = Some("Realtek High Definition Audio Speakers".into());
        c.contacts.push(Contact {
            name: "Maximiliana Wolfeschlegelsteinhausen-Bergedorf".into(),
            id: "peer-z".into(),
        });
    });
    rig.app.devices = Arc::new(call_audio::AudioDevices {
        inputs: vec!["Microphone (USB Condenser Mic Pro)".into()],
        outputs: vec!["Realtek High Definition Audio Speakers".into()],
        default_input: Some("Microphone (USB Condenser Mic Pro)".into()),
        default_output: Some("Realtek High Definition Audio Speakers".into()),
    });
    rig.app.devices_gen = 1;
    rig.app.shared.state().call.as_mut().unwrap().peers[0].decoders = vec![call_video::VideoCodec::H264];
    for w in widths {
        let p = rig.paint(vec2(w, kit::WINDOW_MIN.y), Sheet::None);
        assert!(p.cut_off_sideways().is_empty(), "stats overlay at {w}: {:#?}", p.cut_off_sideways());
        let p = rig.paint(vec2(w, kit::WINDOW_MIN.y), Sheet::Invite);
        assert!(p.cut_off_sideways().is_empty(), "invite with long contact at {w}: {:#?}", p.cut_off_sideways());
        for tab in SettingsTab::ALL {
            rig.app.settings_tab = tab;
            let p = rig.paint(vec2(w, kit::WINDOW_MIN.y), Sheet::Settings);
            assert!(p.cut_off_sideways().is_empty(), "Settings::{tab:?} at {w}: {:#?}", p.cut_off_sideways());
        }
    }
}

#[test]
fn esc_closing_contact_menu_keeps_sticky_error_toast() {
    use crate::config::Contact;

    let mut rig = Rig::new(one_to_one());
    rig.app.shared.state().phase = Phase::Idle;
    rig.app.shared.state().call = None;
    rig.app.shared.edit_config(|c| {
        c.contacts.push(Contact { name: "Bob".into(), id: "peer-bob".into() });
    });
    let at = Instant::now();
    rig.app.shared.state().notice = Some(Notice {
        text: "Couldn't reach Bob.".into(),
        detail: None,
        kind: NoticeKind::Error,
        at,
    });
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(kit::WINDOW_SIZE.x, kit::WINDOW_SIZE.y) + chrome_extra());
    let run_home = |rig: &mut Rig, events: Vec<egui::Event>| -> Vec<(String, Rect, Rect)> {
        rig.time += 0.1;
        let state = rig.app.shared.snapshot();
        let mut texts = Vec::new();
        let mut out = rig.ctx.run_ui(
            egui::RawInput { time: Some(rig.time), screen_rect: Some(screen), events, ..Default::default() },
            |ui| {
                let ctx = ui.ctx().clone();
                let esc_free = super::esc_is_free(&ctx);
                egui::CentralPanel::default().show(ui, |ui| rig.app.home(ui, &state));
                rig.app.toast(&ctx, &state, -18.0, esc_free);
            },
        );
        out.textures_delta.clear();
        for s in &out.shapes {
            collect_texts(&s.shape, s.clip_rect, &mut texts);
        }
        texts
    };
    let texts = run_home(&mut rig, Vec::new());
    let bob_pos = texts.iter().find(|(t, ..)| t == "Bob").unwrap().1.center();
    // Right-click Bob to open contact context menu.
    for pressed in [true, false] {
        run_home(&mut rig, vec![
            egui::Event::PointerMoved(bob_pos),
            egui::Event::PointerButton {
                pos: bob_pos,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
    }
    assert!(egui::Popup::is_any_open(&rig.ctx));
    let esc = || {
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]
    };
    // First Esc closes the menu only; sticky error toast stays.
    run_home(&mut rig, esc());
    assert!(!egui::Popup::is_any_open(&rig.ctx));
    assert_ne!(rig.app.dismissed_notice, Some(at));
    // Second Esc dismisses the sticky error toast.
    run_home(&mut rig, esc());
    assert_eq!(rig.app.dismissed_notice, Some(at));
}

#[test]
fn sheet_transitions_close_rename_commit_name_and_guard_incoming_enter() {
    use super::settings::SettingsTab;

    let mut rig = Rig::new(one_to_one());
    // Opening Share, Invite or Settings closes an open Rename sheet so modals never stack.
    rig.app.open_rename_contact("peer-a".into(), "Alice".into());
    rig.app.open_source_picker(&rig.ctx, None);
    assert_eq!(rig.app.active_sheet, ActiveSheet::SharePicker);
    rig.app.open_rename_contact("peer-a".into(), "Alice".into());
    rig.app.open_invite_modal();
    assert_eq!(rig.app.active_sheet, ActiveSheet::Invite);
    rig.app.toggle_settings();
    assert_eq!(rig.app.active_sheet, ActiveSheet::Settings);

    // Switching Settings tabs away from General commits an in-progress name edit.
    rig.app.active_sheet = ActiveSheet::Settings;
    rig.app.settings_tab = SettingsTab::General;
    rig.app.name_edit = "UpdatedName".into();
    let p = rig.paint(vec2(kit::WINDOW_SIZE.x, kit::WINDOW_SIZE.y), Sheet::Settings);
    let audio_pos = p.find("Audio").center();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(kit::WINDOW_SIZE.x, kit::WINDOW_SIZE.y) + chrome_extra());
    for pressed in [true, false] {
        rig.time += 0.1;
        let state = rig.app.shared.snapshot();
        let mut out = rig.ctx.run_ui(
            egui::RawInput {
                time: Some(rig.time),
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(audio_pos),
                    egui::Event::PointerButton {
                        pos: audio_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                rig.app.settings_sheet(ui.ctx(), &state);
            },
        );
        out.textures_delta.clear();
    }
    assert_eq!(rig.app.settings_tab, SettingsTab::Audio);
    assert_eq!(rig.app.shared.config().display_name, "UpdatedName");

    // Incoming Enter must NOT bypass ACCEPT_KEY_DELAY when incoming_since is None.
    rig.app.incoming_since = None;
    let mut enter_consumed = false;
    rig.time += 0.1;
    let mut out = rig.ctx.run_ui(
        egui::RawInput {
            time: Some(rig.time),
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            rig.app.incoming_keys(ui.ctx());
            enter_consumed = !ui.ctx().input(|i| i.key_pressed(egui::Key::Enter));
        },
    );
    out.textures_delta.clear();
    assert!(!enter_consumed, "Enter accepted incoming call before incoming_since was set");
}

#[test]
fn dial_box_focus_waits_for_the_sheet_over_home() {
    let mut rig = Rig::new(one_to_one());
    rig.app.shared.state().phase = Phase::Idle;
    rig.app.shared.state().call = None;
    rig.app.focus_query = true;
    rig.app.active_sheet = ActiveSheet::Settings;
    let size = vec2(kit::WINDOW_SIZE.x, kit::WINDOW_SIZE.y);
    let home_takes_focus = |rig: &mut Rig| {
        rig.time += 0.1;
        let state = rig.app.shared.snapshot();
        let mut out = rig.ctx.run_ui(
            egui::RawInput {
                time: Some(rig.time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| rig.app.home(ui, &state));
            },
        );
        out.textures_delta.clear();
        rig.ctx.memory(|m| m.focused()).is_some()
    };
    assert!(!home_takes_focus(&mut rig), "dial box took focus from Settings");
    rig.app.open_rename_contact("peer-a".into(), "Alice".into());
    assert!(!home_takes_focus(&mut rig), "dial box took focus from the rename sheet");
    rig.app.active_sheet = ActiveSheet::None;
    assert!(home_takes_focus(&mut rig), "dial box never got focus after the sheets closed");
}

#[test]
fn installing_from_settings_undoes_later_on_the_home_strip() {
    let mut rig = Rig::new(one_to_one());
    let version = semver::Version::new(99, 0, 0);
    rig.app.updater.offer(version.clone());
    rig.app.update_dismissed = Some(version);
    let mut pass = |events: Vec<egui::Event>| {
        rig.time += 0.1;
        let mut out = rig.ctx.run_ui(
            egui::RawInput {
                time: Some(rig.time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(kit::WINDOW_SIZE.x, kit::WINDOW_SIZE.y))),
                events,
                ..Default::default()
            },
            |ui| {
                let pal = kit::palette(ui.ctx());
                egui::CentralPanel::default().show(ui, |ui| rig.app.update_settings(ui, pal));
            },
        );
        out.textures_delta.clear();
        let mut texts = Vec::new();
        for s in &out.shapes {
            collect_texts(&s.shape, s.clip_rect, &mut texts);
        }
        texts
    };
    pass(Vec::new());
    let pos = pass(Vec::new()).iter().find(|(t, ..)| t == "Install update").unwrap().1.center();
    // The runtime isn't driven, so the click starts no download.
    for pressed in [true, false] {
        pass(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
    }
    assert_eq!(rig.app.update_dismissed, None);
}

#[test]
fn leaving_call_resets_relay_timer() {
    let mut rig = Rig::new(one_to_one());
    rig.app.relay_since = Some(Instant::now() - std::time::Duration::from_secs(30));
    rig.app.active_sheet = ActiveSheet::SharePicker;
    rig.app.clear_in_call_state();
    assert!(rig.app.relay_since.is_none());
    assert_eq!(rig.app.active_sheet, ActiveSheet::None);
    // Non-call sheets (Settings / Rename) stay open when a call ends.
    rig.app.active_sheet = ActiveSheet::Settings;
    rig.app.clear_in_call_state();
    assert_eq!(rig.app.active_sheet, ActiveSheet::Settings);
}

#[test]
fn sheets_shrink_to_content_on_tall_viewports() {
    use super::settings::SettingsTab;
    use crate::config::Contact;

    let mut rig = Rig::new(crowded());
    rig.app.sources.value = Some(Ok(sources()));
    rig.app.shared.state().ticket = Some("t".repeat(80));
    rig.app.shared.edit_config(|c| {
        c.contacts.push(Contact { name: "Alice".into(), id: "peer-alice".into() });
        c.contacts.push(Contact { name: "Bob".into(), id: "peer-bob".into() });
    });
    rig.app.devices = Arc::new(call_audio::AudioDevices {
        inputs: vec!["USB Microphone".into()],
        outputs: vec!["Studio Monitors".into()],
        default_input: Some("USB Microphone".into()),
        default_output: Some("Studio Monitors".into()),
    });
    rig.app.devices_gen = 1;

    for size in [vec2(468.0, 1200.0), vec2(1280.0, 1440.0)] {
        for tab in SettingsTab::ALL {
            rig.app.settings_tab = tab;
            let p = rig.paint(size, Sheet::Settings);
            let rect = p.sheet.expect("settings sheet rect");
            // Natural content height per tab (About includes 9 keyboard shortcuts, ~830 px);
            // every tab must hug its own content well below the viewport cap (`bounds - 32`).
            let tab_cap = match tab {
                SettingsTab::General => 700.0,
                SettingsTab::Audio => 760.0,
                SettingsTab::Sharing => 620.0,
                SettingsTab::About => 920.0,
            };
            assert!(
                rect.height() > 140.0 && rect.height() < tab_cap && rect.height() < p.bounds.height() - 200.0,
                "Settings::{tab:?} at {size:?} unexpected height {:.1} px (bounds {:.1} px, cap {tab_cap:.1} px)",
                rect.height(),
                p.bounds.height()
            );
            if tab == SettingsTab::General {
                let bottom_item = p.find("Keep running in the tray when closed");
                assert!(
                    bottom_item.bottom() <= rect.bottom() - 10.0,
                    "Settings::General bottom item ({bottom_item:?}) clipped on tall viewport {size:?} (sheet {rect:?})"
                );
            } else if tab == SettingsTab::Sharing {
                let bottom_item = p.find("Hide call-app from my screen share");
                assert!(
                    bottom_item.bottom() <= rect.bottom() - 10.0,
                    "Settings::Sharing bottom item ({bottom_item:?}) clipped on tall viewport {size:?} (sheet {rect:?})"
                );
            } else if tab == SettingsTab::About {
                let bottom_item = p.find("Cancel a call you're making, close a sheet, leave full screen");
                assert!(
                    bottom_item.bottom() <= rect.bottom() - 10.0,
                    "Settings::About bottom item ({bottom_item:?}) clipped on tall viewport {size:?} (sheet {rect:?})"
                );
            }
            assert!(p.cut_off_sideways().is_empty(), "Settings::{tab:?} at {size:?} cut off: {:#?}", p.cut_off_sideways());
        }

        for sheet in [Sheet::Share, Sheet::Invite, Sheet::Rename] {
            let p = rig.paint(size, sheet);
            let rect = p.sheet.unwrap_or_else(|| panic!("{sheet:?} sheet rect missing"));
            let max_h = p.bounds.height() * 0.65;
            assert!(
                rect.height() > 120.0 && rect.height() < max_h,
                "{sheet:?} at {size:?} stretched to {:.1} px (bounds {:.1} px, cap {max_h:.1} px)",
                rect.height(),
                p.bounds.height()
            );
            assert!(p.cut_off_sideways().is_empty(), "{sheet:?} at {size:?} cut off: {:#?}", p.cut_off_sideways());
        }
    }
}

#[test]
fn sheets_clamp_inside_min_viewport_and_keep_pinned_chrome_visible() {
    use super::settings::SettingsTab;
    use crate::config::Contact;

    let mut call = crowded();
    for i in 0..5 {
        call.peers.push(PeerInfo::new(
            format!("peer-extra-{i}"),
            format!("Friend Number {i} With A Long Name"),
            PeerStatus::Connected,
        ));
    }
    let mut rig = Rig::new(call);
    let mut many_sources = sources();
    for i in 9..16 {
        many_sources.push(call_video::CaptureSource {
            id: i,
            name: format!("Extra Window {i} — Long Application Document Title"),
            kind: call_video::SourceKind::Window,
        });
    }
    rig.app.sources.value = Some(Ok(many_sources));
    rig.app.shared.state().ticket = Some("t".repeat(80));
    rig.app.shared.edit_config(|c| {
        for i in 0..10 {
            c.contacts.push(Contact {
                name: format!("Saved Friend {i} With A Long Display Name"),
                id: format!("saved-peer-{i}"),
            });
        }
    });
    rig.app.devices = Arc::new(call_audio::AudioDevices {
        inputs: (0..6).map(|i| format!("Microphone Device {i} (USB Audio Interface)")).collect(),
        outputs: (0..6).map(|i| format!("Speaker Output Device {i} (High Definition Audio)")).collect(),
        default_input: Some("Microphone Device 0 (USB Audio Interface)".into()),
        default_output: Some("Speaker Output Device 0 (High Definition Audio)".into()),
    });
    rig.app.devices_gen = 1;

    let assert_clamped = |label: &str, p: &Painted| -> Rect {
        let rect = p.sheet.unwrap_or_else(|| panic!("{label}: sheet rect missing"));
        assert!(
            rect.top() >= p.bounds.top() - 0.5 && rect.bottom() <= p.bounds.bottom() + 0.5,
            "{label}: sheet {rect:?} escaped bounds {:?}",
            p.bounds
        );
        assert!(
            rect.left() >= p.bounds.left() - 0.5 && rect.right() <= p.bounds.right() + 0.5,
            "{label}: sheet {rect:?} escaped bounds horizontally {:?}",
            p.bounds
        );
        assert!(
            p.cut_off_sideways().is_empty(),
            "{label}: horizontal cut-off: {:#?}",
            p.cut_off_sideways()
        );
        rect
    };
    let assert_inside_sheet = |label: &str, p: &Painted, sheet_rect: Rect, text: &str| {
        let r = p.find(text);
        assert!(
            r.top() >= sheet_rect.top() - 0.5
                && r.bottom() <= sheet_rect.bottom() + 0.5
                && r.left() >= sheet_rect.left() - 0.5
                && r.right() <= sheet_rect.right() + 0.5,
            "{label}: pinned chrome {text:?} ({r:?}) outside sheet {sheet_rect:?}"
        );
    };

    for tab in SettingsTab::ALL {
        rig.app.settings_tab = tab;
        let p = rig.paint(kit::WINDOW_MIN, Sheet::Settings);
        let label = format!("Settings::{tab:?}");
        let rect = assert_clamped(&label, &p);
        assert_inside_sheet(&label, &p, rect, "Settings");
        for t in SettingsTab::ALL {
            assert_inside_sheet(&label, &p, rect, t.label());
        }
    }

    // Share picker while already sharing ("Switch") and when starting fresh ("Share").
    for (sharing, title, action) in [
        (true, "Switch what you share", "Switch"),
        (false, "Share your screen", "Share"),
    ] {
        rig.app.shared.state().call.as_mut().unwrap().sharing =
            sharing.then(|| "Monitor 1 — 3840×2160 (primary)".into());
        let p = rig.paint(kit::WINDOW_MIN, Sheet::Share);
        let label = format!("Share(sharing={sharing})");
        let rect = assert_clamped(&label, &p);
        assert_inside_sheet(&label, &p, rect, title);
        assert_inside_sheet(&label, &p, rect, action);
        assert_inside_sheet(&label, &p, rect, "Cancel");
    }

    let p = rig.paint(kit::WINDOW_MIN, Sheet::Invite);
    let rect = assert_clamped("Invite", &p);
    assert_inside_sheet("Invite", &p, rect, "Add people");
    assert_inside_sheet("Invite", &p, rect, "Copy my invite code");

    let p = rig.paint(kit::WINDOW_MIN, Sheet::Rename);
    let rect = assert_clamped("Rename", &p);
    assert_inside_sheet("Rename", &p, rect, "Rename contact");
    assert_inside_sheet("Rename", &p, rect, "Save");
    assert_inside_sheet("Rename", &p, rect, "Cancel");
}

/// Chats with names and words of every awkward length.
fn awkward_chats() -> crate::chat::ChatState {
    use super::chat::demo::{self, ME, Talk, file, photo, ready, video};
    use crate::chat::{ConversationId, FileState};

    let long_name = "Maximiliana Wolfeschlegelsteinhausen-Bergedorf of Somewhere";
    let mut t = Talk::new(1_700_000_000_000, 5000);
    let word = "W".repeat(400);
    let first = t.say(long_name, 1, &word);
    t.say(ME, 1, &format!("https://example.com/{}", "a/b-c_".repeat(60)));
    let q = t.quote(first);
    t.send(ME, 1, "ok", vec![], Some(q));
    let pics = (1..=8).map(|n| photo(n, 4000, 100, if n % 2 == 0 { ready() } else { FileState::Waiting })).collect();
    t.send(long_name, 1, "line one\n\nline two\n", pics, None);
    t.send(long_name, 1, "", vec![photo(9, 0, 0, FileState::Failed("no\nspace".into()))], None);
    t.send(ME, 1, "", vec![video(7, FileState::Remote)], None);
    let wide = "W".repeat(110);
    let files = vec![
        file(30, &format!("{wide}.exe"), 1, FileState::Failed("no\nspace".into())),
        file(31, &wide, u64::MAX, FileState::Downloading { received: 5 }),
        file(32, &format!("a.{wide}"), 1, FileState::Waiting),
        photo(9, 0, 0, ready()),
        file(33, "", 1, FileState::Remote),
    ];
    let listed = t.send(long_name, 1, &word, files, None);
    let q = t.quote(listed);
    t.send(ME, 1, "", vec![file(34, &format!("{wide}.pdf"), 1 << 27, ready())], Some(q));
    let named = t.say(ME, 1, "");
    let mut q = t.quote(named);
    (q.excerpt, q.attachment) = (format!("{wide}.pdf"), Some(call_proto::chat::AttachmentKind::File));
    t.send(long_name, 1, "see", vec![], Some(q));
    t.system(1, &format!("{long_name} renamed the group to \"{}\"", "long title ".repeat(20)));
    let mut group = (*t.done(ConversationId::Group(demo::GROUP), &"Long group name ".repeat(8), &[(long_name, true), ("Bo", false)], 1234)).clone();
    group.has_older = true;
    let mut state = demo::state();
    state.conversations.retain(|c| c.id != group.id);
    state.conversations.insert(0, Arc::new(group));
    state.error = Some("Couldn't save the chat history: there is not enough space on the disk. Free some and try again.".into());
    state
}

#[test]
fn nothing_in_the_chats_runs_off_the_sides() {
    use super::chat::demo;
    use crate::chat::ConversationId;
    use crate::config::Contact;

    let group = ConversationId::Group(demo::GROUP);
    for in_call in [false, true] {
        let mut rig = Rig::new(crowded());
        if !in_call {
            rig.app.shared.state().phase = Phase::Idle;
            rig.app.shared.state().call = None;
        }
        rig.app.shared.edit_config(|c| {
            for n in ["Mira", "Maximiliana Wolfeschlegelsteinhausen-Bergedorf", "Bo"] {
                c.contacts.push(Contact { name: n.into(), id: demo::peer(n) });
            }
        });
        let chats = awkward_chats();
        let conv = chats.conversations[0].clone();
        rig.app.shared.chat.set_state(chats);
        let sheets = [
            ActiveSheet::None,
            ActiveSheet::NewChat,
            ActiveSheet::NewGroup,
            ActiveSheet::GroupInfo(demo::GROUP),
            ActiveSheet::Media,
        ];
        for w in [kit::WINDOW_MIN.x, kit::WINDOW_SIZE.x, 639.0, 640.0, 760.0, 1100.0] {
            for h in [kit::WINDOW_MIN.y, kit::WINDOW_SIZE.y] {
                for sheet in &sheets {
                    for list in [false, true] {
                        rig.app.active_sheet = ActiveSheet::None;
                        rig.app.show_for_test(in_call, (!list).then(|| group.clone()), &conv);
                        rig.app.active_sheet = sheet.clone();
                        let texts = rig.run(vec2(w, h), vec![]);
                        assert_eq!(rig.app.active_sheet, *sheet);
                        let screen = Rect::from_min_size(Pos2::ZERO, vec2(w, h) + chrome_extra());
                        let mut cut = cut_off(&texts, screen);
                        if matches!(sheet, ActiveSheet::GroupInfo(_)) {
                            // The name's field scrolls long text on purpose.
                            cut.retain(|(t, ..)| t != conv.title.trim_end());
                        }
                        assert!(cut.is_empty(), "call {in_call}, {sheet:?}, list {list} at {w}x{h}: cut off {cut:#?}");
                    }
                }
            }
        }
    }
}

#[test]
fn files_in_a_chat_show_what_they_are_at_every_size() {
    use super::chat::demo;
    use crate::chat::ChatState;
    use crate::config::ThemeMode;

    for theme in [ThemeMode::Light, ThemeMode::Dark] {
        let mut rig = Rig::new(one_to_one());
        rig.app.shared.state().phase = Phase::Idle;
        rig.app.shared.state().call = None;
        rig.app.shared.edit_config(|c| c.theme = theme);
        let conv = demo::with_files();
        rig.app.shared.chat.set_state(ChatState { conversations: vec![conv.clone()], error: None });
        rig.app.show_for_test(false, None, &conv);
        rig.app.active_sheet = ActiveSheet::None;
        // Tall enough for the whole conversation.
        for size in [kit::WINDOW_MIN, kit::WINDOW_SIZE, vec2(1000.0, 700.0)] {
            rig.app.show_for_test(false, None, &conv);
            rig.app.active_sheet = ActiveSheet::None;
            let texts = rig.run(size, vec![]);
            assert!(texts.iter().any(|(t, ..)| t.starts_with("Insurance") && t.ends_with(".pdf")), "the list: {texts:?}");

            rig.app.show_for_test(false, Some(conv.id.clone()), &conv);
            rig.app.active_sheet = ActiveSheet::None;
            let size = vec2(size.x, 1700.0);
            let texts = rig.run(size, vec![]);
            let cut = cut_off(&texts, Rect::from_min_size(Pos2::ZERO, size + chrome_extra()));
            assert!(cut.is_empty(), "at {size:?}: {cut:#?}");
            let shown = |start: &str, end: &str| {
                let found = texts.iter().filter(|(t, ..)| t.starts_with(start) && t.ends_with(end)).count();
                assert!(found > 0, "no {start}…{end} at {size:?}: {texts:#?}");
                found
            };
            assert_eq!(shown("Cabin booking", ".pdf"), 2, "the file and its quote");
            shown("Packing list", ".xlsx");
            shown("holiday-photo", ".exe");
            shown("Insurance", ".pdf");
            // Ten files waiting to be sent, and the box and its buttons still in place.
            let names = (0..10).map(|n| format!("x/Report {n} with a name{}.pdf", " of some length".repeat(14)).into());
            rig.app.attach_for_test(conv.id.clone(), names.collect());
            let small = vec2(size.x, kit::WINDOW_MIN.y);
            let texts = rig.run(small, vec![]);
            let cut = cut_off(&texts, Rect::from_min_size(Pos2::ZERO, small + chrome_extra()));
            assert!(cut.is_empty(), "chips at {small:?}: {cut:#?}");
            assert!(texts.iter().any(|(t, ..)| t.starts_with("Report 0") && t.ends_with(".pdf")));
            rig.app.attach_for_test(conv.id.clone(), vec![]);
            for line in ["39% of 180 MB", "Waiting · 41.0 MB", "Failed · 3 KB", "9.0 MB"] {
                shown(line, line);
            }
        }
    }
}

#[test]
fn home_keeps_room_for_the_name_beside_the_chats_button() {
    let mut rig = Rig::new(one_to_one());
    rig.app.shared.state().phase = Phase::Idle;
    rig.app.shared.state().call = None;
    rig.app.shared.edit_config(|c| c.display_name = "Maximiliana Wolfeschlegelsteinhausen".into());
    rig.app.shared.chat.set_state(super::chat::demo::state());
    for w in [kit::WINDOW_MIN.x, 420.0, kit::WINDOW_SIZE.x, 700.0] {
        let size = vec2(w, kit::WINDOW_SIZE.y);
        let texts = rig.run(size, vec![]);
        let cut = cut_off(&texts, Rect::from_min_size(Pos2::ZERO, size + chrome_extra()));
        assert!(cut.is_empty(), "at {w}: {cut:#?}");
        let name = texts.iter().find(|(t, ..)| t.starts_with("Maximiliana")).expect("our name").1;
        let badge = texts.iter().find(|(t, ..)| t == "4").expect("unread badge").1;
        assert!(name.width() >= 60.0 && name.right() < badge.left(), "at {w}: {name:?} {badge:?}");
    }
}
