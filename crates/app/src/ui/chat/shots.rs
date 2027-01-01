//! Draws the chat screens into files to look at. Not part of the normal test run:
//!
//! `cargo test -p call-app shots -- --ignored` writes BMPs into `CHAT_SHOTS_DIR`
//! (default: `chat-shots` at the top of the repository).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use call_net::PathKind;
use eframe::egui::{self, TextureHandle, Vec2, vec2};
use eframe::egui::epaint::text::{FallbackRequest, FontData, FontInsert, FontPriority, InsertFontFamily};
use eframe::egui_wgpu::{self, Renderer, wgpu};

use super::{demo, e2e};
use crate::call::{CallInfo, PeerInfo, PeerStatus, Phase};
use crate::chat::{ChatState, ConversationId};
use crate::config::{Contact, ThemeMode};
use crate::ui::layout_tests::Rig;
use crate::ui::{ActiveSheet, chrome_extra, kit};

const SCALE: f32 = 2.0;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

struct Camera {
    device: wgpu::Device,
    queue: wgpu::Queue,
    dir: PathBuf,
}

impl Camera {
    async fn new() -> Self {
        let instance = wgpu::Instance::default();
        let adapter = instance.request_adapter(&wgpu::RequestAdapterOptions::default()).await.expect("a GPU adapter");
        let (device, queue) = adapter.request_device(&wgpu::DeviceDescriptor::default()).await.expect("a GPU device");
        let dir = std::env::var_os("CHAT_SHOTS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../chat-shots"));
        std::fs::create_dir_all(&dir).unwrap();
        Self { device, queue, dir }
    }

    fn upload(&self, renderer: &mut Renderer, textures: &mut egui::TexturesDelta) {
        for (id, deltas) in &textures.set {
            for delta in deltas {
                renderer.update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        textures.clear();
    }

    /// Settle the whole app at `content`, draw it and save it as `name`.
    fn shoot(&self, rig: &mut Rig, renderer: &mut Renderer, content: Vec2, name: &str) {
        let size = content + chrome_extra();
        let px = [(size.x * SCALE) as u32, (size.y * SCALE) as u32];
        let screen = egui_wgpu::ScreenDescriptor { size_in_pixels: px, pixels_per_point: SCALE };
        let mut last = None;
        for _ in 0..6 {
            let mut out = rig.pass(content, SCALE, Vec::new());
            self.upload(renderer, &mut out.textures_delta);
            last = Some(out);
        }
        let out = last.unwrap();
        let jobs = rig.ctx.tessellate(out.shapes, out.pixels_per_point);
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: px[0], height: px[1], depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        let mut enc = self.device.create_command_encoder(&Default::default());
        renderer.update_buffers(&self.device, &self.queue, &mut enc, &jobs, &screen);
        {
            let pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            renderer.render(&mut pass.forget_lifetime(), &jobs, &screen);
        }
        let stride = (px[0] * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (stride * px[1]) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: None },
            },
            target.size(),
        );
        self.queue.submit([enc.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
        self.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let data = buffer.slice(..).get_mapped_range().unwrap();
        let rows: Vec<&[u8]> = data.chunks(stride as usize).map(|r| &r[..px[0] as usize * 4]).collect();
        std::fs::write(self.dir.join(format!("{name}.bmp")), bmp(px, &rows)).unwrap();
    }
}

/// An uncompressed 32-bit BMP of RGBA rows.
fn bmp([w, h]: [u32; 2], rows: &[&[u8]]) -> Vec<u8> {
    let bytes = w * h * 4;
    let mut out = b"BM".to_vec();
    for v in [54 + bytes, 0, 54, 40, w, h, 1 | 32 << 16, 0, bytes, 2835, 2835, 0, 0] {
        out.extend(v.to_le_bytes());
    }
    for row in rows.iter().rev() {
        out.extend(row.chunks(4).flat_map(|p| [p[2], p[1], p[0], 255]));
    }
    out
}

fn stage(theme: ThemeMode, in_call: bool) -> (Rig, Vec<TextureHandle>) {
    let mut call = CallInfo::new("Mira".into(), demo::peer("Mira"), false);
    call.peers.push(PeerInfo::new(demo::peer("Theo"), "Theo".into(), PeerStatus::Connected));
    call.stats.ping_ms = Some(24);
    let mut rig = Rig::new(call);
    rig.app.shared.edit_config(|c| {
        c.theme = theme;
        c.display_name = "Alex".into();
        c.contacts = ["Mira", "Theo", "Priya", "Jonas", "Sam"]
            .map(|n| Contact { name: n.into(), id: demo::peer(n) })
            .to_vec();
    });
    {
        let mut s = rig.app.shared.state();
        s.my_id = Some(demo::ME.into());
        s.ticket = Some("t".repeat(80));
        if !in_call {
            s.phase = Phase::Idle;
            s.call = None;
        }
    }
    rig.app.shared.chat.set_state(demo::state());
    // eframe looks up missing glyphs in the system's fonts; here emoji are enough.
    rig.ctx.add_font_provider(Arc::new(|request: &FallbackRequest<'_>| {
        let data = std::fs::read("C:/Windows/Fonts/seguiemj.ttf").ok()?;
        let family = InsertFontFamily { family: request.family.clone(), priority: FontPriority::Lowest };
        Some(FontInsert::new("emoji", FontData::from_owned(data), vec![family]))
    }));
    let pictures = demo::pictures(&rig.ctx.clone(), &mut rig.app);
    (rig, pictures)
}

/// The same story the end-to-end test tells, with files as large as people's.
#[test]
#[ignore = "writes screenshots to look at"]
fn real_shots() {
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let cam = rt.block_on(Camera::new());
    for (theme, t) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
        let mut world = e2e::World::new(&["Ana", "Bo", "Cleo"], theme);
        world.people.iter_mut().for_each(|p| p.scale = SCALE);
        let mut renderers = HashMap::new();
        let files = e2e::Files { photo: 700, video: (1280, 720, 5) };
        e2e::story(&mut world, &files, &mut |p, moment| {
            // Someone who opened the app again starts over with the textures too.
            let renderer = renderers
                .entry((p.name, moment == "list"))
                .or_insert_with(|| Renderer::new(&cam.device, FORMAT, Default::default()));
            cam.upload(renderer, &mut p.textures);
            cam.shoot(&mut p.rig, renderer, p.size, &format!("real-{moment}-{t}"));
        });
    }
}

#[test]
#[ignore = "writes screenshots to look at"]
fn shots() {
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let cam = rt.block_on(Camera::new());
    let normal = kit::WINDOW_SIZE;
    let min = kit::WINDOW_MIN;
    let wide = vec2(980.0, 640.0);
    let group = ConversationId::Group(demo::GROUP);
    for (theme, t) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
        let (mut rig, _keep) = stage(theme, false);
        // Textures are sent once, so each app needs a renderer that lives as long.
        let renderer = || RefCell::new(Renderer::new(&cam.device, FORMAT, Default::default()));
        let textures = renderer();
        let shoot = |rig: &mut Rig, size: Vec2, name: &str| {
            let s = match size {
                s if s == min => "-min",
                s if s == wide => "-wide",
                _ => "",
            };
            cam.shoot(rig, &mut textures.borrow_mut(), size, &format!("{name}{s}-{t}"));
        };
        for size in [normal, min] {
            shoot(&mut rig, size, "home");
        }
        rig.app.chat.open = true;
        for size in [normal, min] {
            shoot(&mut rig, size, "list");
        }
        rig.app.open_chat(false, demo::direct("Mira"));
        for size in [normal, min, wide] {
            shoot(&mut rig, size, "direct");
        }
        rig.app.open_chat(false, group.clone());
        for size in [normal, min, wide] {
            shoot(&mut rig, size, "group");
        }
        // The photo album, with the pointer on a message, then its menu.
        rig.app.chat.thread.jump_to(&demo::group().messages[2].id);
        shoot(&mut rig, normal, "group-photos");
        rig.click(egui::pos2(150.0, 330.0), egui::PointerButton::Secondary, normal);
        shoot(&mut rig, normal, "message-menu");
        rig.click(egui::pos2(440.0, 560.0), egui::PointerButton::Primary, normal);
        rig.app.chat.thread.jump_to_bottom();

        // Files of every kind and state, the menu of one, and some about to be sent.
        let priya = demo::direct("Priya");
        let mut state = demo::state();
        state.conversations.retain(|c| c.id != priya);
        state.conversations.insert(0, demo::with_files());
        rig.app.shared.chat.set_state(state);
        rig.app.chat.current = None;
        shoot(&mut rig, normal, "files-list");
        rig.app.open_chat(false, priya.clone());
        for size in [vec2(normal.x, 1480.0), vec2(min.x, 1480.0), normal, min, wide] {
            let name = if size.y > 1000.0 { format!("files-all-{}", size.x) } else { "files".into() };
            shoot(&mut rig, size, &name);
        }
        rig.click(egui::pos2(150.0, 440.0), egui::PointerButton::Secondary, normal);
        shoot(&mut rig, normal, "files-menu");
        rig.click(egui::pos2(440.0, 560.0), egui::PointerButton::Primary, normal);
        let long = format!("a/Packing list and shared costs {}final version.xlsx", "for the trip ".repeat(12));
        let paths = [long.as_str(), "b/sunrise.jpg", "c/.gitignore", "d/boat.mp4", "e/setup.exe"];
        let mut draft = super::composer::Draft { files: paths.map(PathBuf::from).to_vec(), ..Default::default() };
        draft.reply_to = Some(demo::with_files().messages[0].id);
        for (name, more) in [("files-chips", 0), ("files-chips-full", 5)] {
            draft.files.extend((0..more).map(|n| PathBuf::from(format!("f/part-{n}.zip"))));
            rig.app.chat.drafts.insert(priya.clone(), draft.clone());
            for size in [normal, min] {
                shoot(&mut rig, size, name);
            }
        }
        rig.app.chat.drafts.clear();
        rig.app.shared.chat.set_state(demo::state());
        rig.app.open_chat(false, group.clone());

        // Replying with files, and a longer text.
        let quoted = demo::group().messages[4].id;
        let draft = super::composer::Draft {
            text: "I have a few more from the same day.\nThe light was perfect".into(),
            files: vec!["a/sunrise.jpg".into(), "b/boat.mp4".into()],
            reply_to: Some(quoted),
        };
        rig.app.chat.drafts.insert(group.clone(), draft);
        for size in [normal, min] {
            shoot(&mut rig, size, "composer");
        }
        rig.app.chat.drafts.clear();

        let conv = demo::group();
        rig.app.open_group_info(demo::GROUP, &conv);
        for size in [normal, min] {
            shoot(&mut rig, size, "sheet-group");
        }
        rig.app.open_new_group();
        rig.app.chat.group_name = "Board games".into();
        rig.app.chat.people.picked = ["Theo", "Priya"]
            .map(|n| super::group::Person { id: demo::peer(n), name: n.into() })
            .to_vec();
        for size in [normal, min] {
            shoot(&mut rig, size, "sheet-new-group");
        }
        rig.app.chat.people = Default::default();
        rig.app.active_sheet = ActiveSheet::NewChat;
        shoot(&mut rig, normal, "sheet-new-chat");

        rig.app.active_sheet = ActiveSheet::Media;
        rig.app.chat.viewer.show(group.clone(), demo::group().messages[2].id, 1);
        for size in [normal, min, wide] {
            shoot(&mut rig, size, "viewer-photo");
        }
        rig.app.chat.viewer.show(demo::direct("Mira"), demo::with_mira().messages[6].id, 0);
        for size in [normal, min] {
            shoot(&mut rig, size, "viewer-video");
        }
        rig.app.active_sheet = ActiveSheet::None;
        // Scrolled up with the pointer on a message, something new below and an error.
        let mut state = demo::state();
        rig.app.open_chat(false, demo::direct("Mira"));
        rig.app.chat.drafts.clear();
        // Every pass goes through the camera, which has to see all the font's letters.
        shoot(&mut rig, normal, "scrolled-up");
        rig.app.chat.thread.jump_to(&demo::with_mira().messages[1].id);
        shoot(&mut rig, normal, "scrolled-up");
        let mut talk = demo::Talk::new(crate::ui::chat::text::now_ms(), 900);
        talk.say("Mira", 0, "Just booked the cabin!");
        let mut conv = (*state.conversations[0]).clone();
        conv.messages.extend(talk.done(demo::direct("Mira"), "", &[], 0).messages.clone());
        state.conversations[0] = Arc::new(conv);
        state.error = Some("Couldn't save the chat history: the disk is full.".into());
        rig.app.shared.chat.set_state(state.clone());
        rig.run(normal, vec![egui::Event::PointerMoved(egui::pos2(300.0, 255.0))]);
        shoot(&mut rig, normal, "scrolled-up");
        // Files on their way out.
        let mut conv = (*demo::with_mira()).clone();
        conv.preparing = 2;
        rig.app.shared.chat.set_state(ChatState { conversations: vec![Arc::new(conv)], error: None });
        rig.app.chat.thread.jump_to_bottom();
        for size in [normal, min] {
            shoot(&mut rig, size, "preparing");
        }
        // A group we left.
        let mut conv = (*state.conversations[1]).clone();
        conv.left = true;
        state.conversations[1] = Arc::new(conv);
        rig.app.shared.chat.set_state(state);
        rig.app.open_chat(false, group.clone());
        shoot(&mut rig, normal, "left-group");
        rig.app.chat.current = None;
        rig.app.shared.chat.set_state(Default::default());
        shoot(&mut rig, normal, "empty");

        let (mut rig, _keep) = stage(theme, true);
        *textures.borrow_mut() = renderer().into_inner();
        for size in [normal, min] {
            shoot(&mut rig, size, "call");
        }
        rig.app.open_chat(true, group.clone());
        for size in [normal, min, wide] {
            shoot(&mut rig, size, "call-chat");
        }
        if let Some(call) = rig.app.shared.state().call.as_mut() {
            call.peers[0].remote_share = Some((1920, 1080));
            call.watched_share = Some(call.peers[0].id.clone());
        }
        shoot(&mut rig, vec2(468.0, 820.0), "call-chat-share");

        // The call itself, as the README shows it.
        let (mut rig, _keep) = stage(theme, true);
        *textures.borrow_mut() = renderer().into_inner();
        if let Some(call) = rig.app.shared.state().call.as_mut() {
            call.started -= Duration::from_secs(14 * 60 + 32);
            call.stats.ping_ms = Some(18);
            call.stats.path = PathKind::Direct;
            call.peers.push(PeerInfo::new(demo::peer("Priya"), "Priya".into(), PeerStatus::Connected));
            call.peers[0].audio_level = 0.5;
            call.peers[0].remote_share = Some((2560, 1440));
            call.peers[2].muted = true;
        }
        shoot(&mut rig, normal, "call-board");
        if let Some(call) = rig.app.shared.state().call.as_mut() {
            call.peers[1].remote_share = Some((1920, 1080));
            call.watched_share = Some(call.peers[0].id.clone());
        }
        rig.run(normal, vec![]);
        rig.app.remote_video.update(&rig.ctx, &demo::screen());
        shoot(&mut rig, vec2(740.0, 560.0), "call-share");
    }
}
