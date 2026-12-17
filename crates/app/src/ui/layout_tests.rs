//! Draws the real in-call screen and its sheets without a window, at the window
//! sizes people use, and checks that nothing runs off the sides.

use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, Pos2, Rect, Shape, Vec2, vec2};

use super::{App, chrome, chrome_extra, kit};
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
}

struct Rig {
    ctx: egui::Context,
    app: App,
    time: f64,
    _rt: tokio::runtime::Runtime,
}

/// What one settled pass painted.
struct Painted {
    screen: Rect,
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
        self.texts
            .iter()
            .filter(|(_, r, clip)| {
                let seen = clip.intersect(self.screen);
                // Scrolled out of view vertically: not visible at all.
                r.bottom() > seen.top()
                    && r.top() < seen.bottom()
                    && (r.left() < seen.left() - 0.5 || r.right() > seen.right() + 0.5)
            })
            .collect()
    }
}

fn collect_texts(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect)>) {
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
    fn new(info: CallInfo) -> Self {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let dir = std::env::temp_dir().join("call-app-layout-tests");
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
        let ctx = egui::Context::default();
        kit::apply(&ctx);
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        let updater = Updater::new(rt.handle(), shared.clone());
        let app = App::new(ControllerHandle::detached(shared), updater, &ctx, "call-app".into(), None);
        Self { ctx, app, time: 0.0, _rt: rt }
    }

    /// Draw the call with `sheet` over it in a window with room for `content`.
    fn paint(&mut self, content: Vec2, sheet: Sheet) -> Painted {
        let screen = Rect::from_min_size(Pos2::ZERO, content + chrome_extra());
        let (mut texts, mut badges) = (Vec::new(), Vec::new());
        self.app.picker_open = sheet == Sheet::Share;
        self.app.invite_open = sheet == Sheet::Invite;
        // A few passes, so areas and scroll views know their size.
        for _ in 0..4 {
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
                    chrome::title_bar(ui, kit::palette(&ctx), &super::status_title("call-app", &state));
                }
                app.in_call(ui, &state, false);
                let info = state.call.as_ref().unwrap();
                match sheet {
                    Sheet::None => {}
                    Sheet::Share => app.share_picker(&ctx, info),
                    Sheet::Invite => app.invite_sheet(&ctx, &state, info),
                    Sheet::Settings => app.settings_sheet(&ctx, &state),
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
        let toast = self.ctx.memory(|m| m.area_rect(egui::Id::unique("toast")));
        Painted { screen, texts, toast, badges }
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
    c.stats.ping_ms = Some(1444);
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
    // Opening Share or Invite closes an open Rename sheet so modals never stack.
    rig.app.rename_contact = Some(("peer-a".into(), "Alice".into()));
    rig.app.open_source_picker(&rig.ctx, None);
    assert!(rig.app.rename_contact.is_none() && rig.app.picker_open);
    rig.app.rename_contact = Some(("peer-a".into(), "Alice".into()));
    rig.app.open_invite_modal();
    assert!(rig.app.rename_contact.is_none() && rig.app.invite_open);

    // Switching Settings tabs away from General commits an in-progress name edit.
    rig.app.settings_open = true;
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
    rig.app.settings_open = true;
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
    rig.app.settings_open = false;
    rig.app.rename_contact = Some(("peer-a".into(), "Alice".into()));
    assert!(!home_takes_focus(&mut rig), "dial box took focus from the rename sheet");
    rig.app.rename_contact = None;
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
    rig.app.clear_in_call_state();
    assert!(rig.app.relay_since.is_none());
}
