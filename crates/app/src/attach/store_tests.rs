//! The image store against a headless egui.

use image::codecs::gif::GifEncoder;
use image::{Delay, ImageFormat, Rgba};

use super::*;
use crate::attach::tests::{Dir, bomb, encoded, jpeg_turned, two_halves};

/// Draw one frame with `f`.
fn pass<T>(ctx: &egui::Context, mut f: impl FnMut(&egui::Context) -> T) -> T {
    let mut out = None;
    let input = egui::RawInput { max_texture_side: Some(2048), ..Default::default() };
    // egui insists on its texture uploads being handled.
    ctx.run_ui(input, |ui| out = Some(f(ui.ctx()))).textures_delta.clear();
    out.unwrap()
}

/// Draw until the image is no longer loading.
fn settle(ctx: &egui::Context, store: &mut ImageStore, key: &str, source: &ImageSource, side: u32) -> ImageState {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        match pass(ctx, |c| store.get(c, key, source, side)) {
            ImageState::Loading => assert!(Instant::now() < end, "never ready"),
            s => return s,
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn texture_size(ctx: &egui::Context, id: egui::TextureId) -> [usize; 2] {
    ctx.tex_manager().read().meta(id).unwrap().size
}

fn bytes(v: Vec<u8>) -> ImageSource {
    ImageSource::Bytes(v.into())
}

fn gif(frames: &[[u8; 4]], delay_ms: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = GifEncoder::new(&mut out);
    for c in frames {
        let image = RgbaImage::from_pixel(20, 10, Rgba(*c));
        e.encode_frame(image::Frame::from_parts(image, 0, 0, Delay::from_numer_denom_ms(delay_ms, 1))).unwrap();
    }
    drop(e);
    out
}

#[test]
fn shows_images_at_their_size_within_the_texture_limit() {
    let d = Dir::new("store-show");
    let ctx = egui::Context::default();
    let mut store = ImageStore::default();
    let wide = ImageSource::File(d.file("wide", &encoded(two_halves(5000, 1000), ImageFormat::Png)));
    for (key, side, want) in [("full", 10_000, [2048, 409]), ("small", 300, [300, 60])] {
        let ImageState::Ready { texture, size } = settle(&ctx, &mut store, key, &wide, side) else { panic!() };
        assert_eq!(size, egui::vec2(5000.0, 1000.0));
        assert_eq!(texture_size(&ctx, texture), want);
    }
    // Turned by EXIF, and never scaled up.
    let photo = bytes(jpeg_turned(two_halves(60, 20), 8));
    let ImageState::Ready { texture, size } = settle(&ctx, &mut store, "photo", &photo, 500) else { panic!() };
    assert_eq!((size, texture_size(&ctx, texture)), (egui::vec2(20.0, 60.0), [20, 60]));
}

#[test]
fn hostile_images_fail_and_the_next_one_loads() {
    let d = Dir::new("store-hostile");
    let ctx = egui::Context::default();
    let mut store = ImageStore::default();
    let png = encoded(two_halves(300, 300), ImageFormat::Png);
    for (key, source) in [
        ("nothing", bytes(Vec::new())),
        ("text", bytes(b"hello".to_vec())),
        ("cut", bytes(png[..png.len() / 2].to_vec())),
        ("gone", ImageSource::File(d.0.join("gone.png"))),
        ("bomb", ImageSource::File(d.file("bomb", &bomb(50_000, 50_000)))),
        // Previews have a tighter limit.
        ("preview", bytes(encoded(two_halves(1100, 2), ImageFormat::Png))),
        ("gif", bytes([b"GIF89a".as_slice(), &[0xFF; 7]].concat())),
    ] {
        assert!(matches!(settle(&ctx, &mut store, key, &source, 300), ImageState::Failed), "{key}");
        assert!(matches!(settle(&ctx, &mut store, key, &source, 300), ImageState::Failed), "{key}: stays so");
    }
    assert!(matches!(settle(&ctx, &mut store, "ok", &bytes(png), 300), ImageState::Ready { .. }));
}

#[test]
fn least_recently_drawn_images_make_room() {
    let ctx = egui::Context::default();
    let before = ctx.tex_manager().read().num_allocated();
    // Room for three of 100×100.
    let mut store = ImageStore { budget: 3 * 40_000 + 1000, ..Default::default() };
    let source = bytes(encoded(two_halves(100, 100), ImageFormat::Png));
    for key in ["a", "b", "c", "a", "d"] {
        settle(&ctx, &mut store, key, &source, 100);
    }
    pass(&ctx, |c| store.get(c, "d", &source, 100));
    let mut kept: Vec<_> = store.entries.keys().cloned().collect();
    kept.sort();
    assert_eq!(kept, ["a", "c", "d"], "b was drawn longest ago");
    assert_eq!(ctx.tex_manager().read().num_allocated() - before, 3);

    // What is on screen stays, however much it is.
    let keys = ["a", "b", "c", "d", "e"];
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let states = pass(&ctx, |c| keys.map(|k| store.get(c, k, &source, 100)));
        if states.iter().all(|s| matches!(s, ImageState::Ready { .. })) {
            break;
        }
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(2));
    }
    for _ in 0..5 {
        pass(&ctx, |c| keys.map(|k| store.get(c, k, &source, 100)));
    }
    assert_eq!(store.entries.len(), 5);

    store.clear();
    pass(&ctx, |_| ());
    assert_eq!(ctx.tex_manager().read().num_allocated(), before, "no texture leaks");
}

#[test]
fn images_scrolled_past_are_not_decoded() {
    let queue = Queue::default();
    let load = |id| Job::Load { id, source: bytes(Vec::new()), max_side: 1 };
    for id in 1..=4 {
        queue.push(load(id));
    }
    queue.push(Job::NextFrame(9));
    assert_eq!(queue.cancel(|id| id == 2 || id == 9), [2]);
    // Animations first, then the newest.
    assert!(matches!(queue.pop(), Some(Job::NextFrame(9))));
    for want in [4, 3, 1] {
        assert!(matches!(queue.pop(), Some(Job::Load { id, .. }) if id == want));
    }
    queue.close();
    assert!(queue.pop().is_none());
}

#[test]
fn gifs_play_in_a_loop_only_while_drawn() {
    const COLORS: [[u8; 4]; 3] = [[250, 0, 0, 255], [0, 250, 0, 255], [0, 0, 250, 255]];
    let ctx = egui::Context::default();
    let mut store = ImageStore::default();
    let source = bytes(gif(&COLORS, 30));
    let textures = ctx.tex_manager().read().num_allocated();
    let ImageState::Ready { texture, size } = settle(&ctx, &mut store, "gif", &source, 100) else { panic!() };
    assert_eq!(size, egui::vec2(20.0, 10.0));

    // Every new frame is uploaded to the same texture: watch the uploads.
    let mut seen = Vec::new();
    let end = Instant::now() + Duration::from_secs(20);
    while seen.len() < 7 {
        assert!(Instant::now() < end, "stopped after {seen:?}");
        let input = egui::RawInput { max_texture_side: Some(2048), ..Default::default() };
        let mut out = ctx.run_ui(input, |ui| {
            store.get(ui.ctx(), "gif", &source, 100);
        });
        for (_, deltas) in out.textures_delta.set.iter().filter(|(id, _)| **id == texture) {
            for delta in deltas {
                let egui::ImageData::Color(i) = &delta.image;
                seen.push(i.pixels[0].to_array());
            }
        }
        out.textures_delta.clear();
        std::thread::sleep(Duration::from_millis(3));
    }
    let first = COLORS.iter().position(|c| *c == seen[0]).unwrap();
    for (i, got) in seen.iter().enumerate() {
        assert_eq!(*got, COLORS[(first + i) % 3], "{seen:?}");
    }
    assert_eq!(ctx.tex_manager().read().num_allocated(), textures + 1);

    // Out of sight nothing is decoded or uploaded, however long it takes.
    std::thread::sleep(Duration::from_millis(40));
    for _ in 0..5 {
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| ());
        assert!(out.textures_delta.set.iter().all(|(id, _)| *id != texture));
        out.textures_delta.clear();
        std::thread::sleep(Duration::from_millis(20));
    }
    let worker = store.worker.as_ref().unwrap();
    assert!(lock(&worker.queue.jobs).0.is_empty());
    assert!(worker.done.len() <= 1);
}

#[test]
fn a_gif_of_one_frame_is_a_picture_and_a_cut_one_still_shows() {
    let ctx = egui::Context::default();
    let mut store = ImageStore::default();
    settle(&ctx, &mut store, "one", &bytes(gif(&[[9, 9, 9, 255]], 50)), 100);
    let whole = gif(&[[250, 0, 0, 255], [0, 250, 0, 255], [0, 0, 250, 255]], 50);
    let cut = bytes(whole[..whole.len() - 30].to_vec());
    settle(&ctx, &mut store, "cut", &cut, 100);
    let animated = |key| match &store.entries[key].state {
        State::Ready { animation, .. } => animation.is_some(),
        _ => panic!("{key} isn't shown"),
    };
    assert!(!animated("one") && animated("cut"));
}

#[test]
fn clearing_ends_the_thread() {
    let ctx = egui::Context::default();
    let mut store = ImageStore::default();
    let source = bytes(encoded(two_halves(10, 10), ImageFormat::Png));
    settle(&ctx, &mut store, "a", &source, 100);
    let queue = Arc::downgrade(&store.worker.as_ref().unwrap().queue);
    store.clear();
    let end = Instant::now() + Duration::from_secs(5);
    while queue.strong_count() > 0 {
        assert!(Instant::now() < end, "the thread is still there");
        std::thread::sleep(Duration::from_millis(2));
    }
    // And it can be used again.
    assert!(matches!(settle(&ctx, &mut store, "a", &source, 100), ImageState::Ready { .. }));
}
