//! Synthetic, deterministic screen content for quality measurements.
//!
//! Real screen shares are mostly text and flat UI with sharp, anti-aliased edges,
//! changing in bursts (a slide flips, a page scrolls, someone types), sometimes with
//! a video playing in one window. These scenes reproduce that: a procedural font
//! (anti-aliased strokes at the density of real UI text), a dark code editor with
//! syntax colors, a light document, scrolling, typing with a blinking cursor, and a
//! window of natural-looking motion. Everything is seeded, so runs are comparable.

/// A BGRA picture.
#[derive(Clone)]
pub(crate) struct Canvas {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

type Rgb = [u8; 3];

impl Canvas {
    pub(crate) fn new(w: u32, h: u32, c: Rgb) -> Self {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            px.extend_from_slice(&[c[2], c[1], c[0], 255]);
        }
        Self { w, h, px }
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.w as i32), (y + h).min(self.h as i32));
        for yy in y0..y1 {
            for xx in x0..x1 {
                let i = ((yy as u32 * self.w + xx as u32) * 4) as usize;
                self.px[i..i + 3].copy_from_slice(&[c[2], c[1], c[0]]);
            }
        }
    }

    /// Blend `c` over the picture with a coverage mask (`mw × mh`, 0–255).
    fn blend_mask(&mut self, x: i32, y: i32, mask: &[u8], mw: u32, mh: u32, c: Rgb) {
        for my in 0..mh as i32 {
            let yy = y + my;
            if yy < 0 || yy >= self.h as i32 {
                continue;
            }
            for mx in 0..mw as i32 {
                let xx = x + mx;
                if xx < 0 || xx >= self.w as i32 {
                    continue;
                }
                let a = u32::from(mask[(my as u32 * mw + mx as u32) as usize]);
                if a == 0 {
                    continue;
                }
                let i = ((yy as u32 * self.w + xx as u32) * 4) as usize;
                for (k, ch) in [c[2], c[1], c[0]].into_iter().enumerate() {
                    let d = u32::from(self.px[i + k]);
                    self.px[i + k] = ((u32::from(ch) * a + d * (255 - a) + 127) / 255) as u8;
                }
            }
        }
    }

    /// Copy rows `sy..sy + self.h` of `src` (same width) into this picture.
    fn copy_rows_from(&mut self, src: &Canvas, sy: u32) {
        let row = (self.w * 4) as usize;
        let start = sy as usize * row;
        self.px.copy_from_slice(&src.px[start..start + row * self.h as usize]);
    }
}

/// splitmix64: small, deterministic, good enough for layout.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n.max(1))) as u32
    }
}

const GLYPHS: usize = 64;
const GW: usize = 5;
const GH: usize = 9;

/// A procedural font: 64 glyphs drawn from strokes on a 5×9 grid (x-height glyphs,
/// ascenders and descenders), rendered anti-aliased into `cw × ch` cells.
struct Font {
    cw: u32,
    ch: u32,
    masks: Vec<Vec<u8>>,
}

impl Font {
    fn new(ch: u32) -> Self {
        let ch = ch.max(8);
        let cw = (ch / 2).max(4);
        let mut rng = Rng(0x5eed_f0e7);
        let mut masks = Vec::with_capacity(GLYPHS);
        for g in 0..GLYPHS {
            let mut grid = [[false; GW]; GH];
            // Rows 2..=6 are the x-height; some glyphs reach up (ascender) or down.
            let (top, bottom) = match g % 5 {
                0 => (0, 6),
                1 => (2, 8),
                _ => (2, 6),
            };
            let strokes = 2 + rng.below(3);
            for _ in 0..strokes {
                match rng.below(4) {
                    0 | 1 => {
                        let c = [0, 2, 4][rng.below(3) as usize];
                        for row in grid.iter_mut().take(bottom + 1).skip(top) {
                            row[c] = true;
                        }
                    }
                    2 => {
                        let r = [top, (top + bottom) / 2, bottom][rng.below(3) as usize];
                        for v in grid[r].iter_mut() {
                            *v = true;
                        }
                    }
                    _ => {
                        for (i, row) in grid.iter_mut().take(bottom + 1).skip(top).enumerate() {
                            row[(i * (GW - 1)) / (bottom - top).max(1)] = true;
                        }
                    }
                }
            }
            masks.push(Self::rasterize(&grid, cw, ch));
        }
        Self { cw, ch, masks }
    }

    /// 4×4 supersampled coverage of the grid inside a cell with a 1-column gap
    /// and top/bottom padding, like real UI text.
    fn rasterize(grid: &[[bool; GW]; GH], cw: u32, ch: u32) -> Vec<u8> {
        const SS: u32 = 4;
        let gw = cw.saturating_sub((cw / 5).max(1)).max(1); // glyph box width
        let pad_top = ch / 8;
        let gh = (ch - 2 * pad_top).max(1);
        let mut mask = vec![0u8; (cw * ch) as usize];
        for y in 0..ch {
            for x in 0..cw {
                let mut hits = 0;
                for sy in 0..SS {
                    for sx in 0..SS {
                        let fx = (x * SS + sx) as f32 / SS as f32;
                        let fy = (y * SS + sy) as f32 / SS as f32 - pad_top as f32;
                        if fx < 0.0 || fx >= gw as f32 || fy < 0.0 || fy >= gh as f32 {
                            continue;
                        }
                        let gx = (fx / gw as f32 * GW as f32) as usize;
                        let gy = (fy / gh as f32 * GH as f32) as usize;
                        if grid[gy.min(GH - 1)][gx.min(GW - 1)] {
                            hits += 1;
                        }
                    }
                }
                mask[(y * cw + x) as usize] = (hits * 255 / (SS * SS)) as u8;
            }
        }
        mask
    }

    fn draw(&self, c: &mut Canvas, x: i32, y: i32, glyph: usize, color: Rgb) {
        c.blend_mask(x, y, &self.masks[glyph % GLYPHS], self.cw, self.ch, color);
    }

    /// Draw `n` pseudo-random glyphs starting at `(x, y)`.
    fn draw_word(&self, c: &mut Canvas, x: i32, y: i32, n: u32, rng: &mut Rng, color: Rgb) -> i32 {
        for i in 0..n {
            self.draw(c, x + (i * self.cw) as i32, y, rng.below(GLYPHS as u32) as usize, color);
        }
        x + (n * self.cw) as i32
    }
}

const EDITOR_BG: Rgb = [30, 30, 30];
const GUTTER_BG: Rgb = [37, 37, 38];
const SIDEBAR_BG: Rgb = [37, 37, 38];
const TITLE_BG: Rgb = [60, 60, 60];
const STATUS_BG: Rgb = [0, 122, 204];
const LINE_NO: Rgb = [133, 133, 133];
const SYNTAX: [Rgb; 6] = [
    [212, 212, 212], // default
    [86, 156, 214],  // keyword
    [206, 145, 120], // string
    [106, 153, 85],  // comment
    [220, 220, 170], // function
    [78, 201, 176],  // type
];

/// Lays out the editor window chrome; returns the text area origin and size.
struct Layout {
    cell_h: u32,
    title_h: i32,
    status_h: i32,
    sidebar_w: i32,
    gutter_w: i32,
}

impl Layout {
    fn new(w: u32, h: u32) -> Self {
        let cell_h = (h / 60).max(10);
        Self {
            cell_h,
            title_h: (cell_h * 2) as i32,
            status_h: (cell_h + cell_h / 3) as i32,
            sidebar_w: (w / 7) as i32,
            gutter_w: (cell_h * 3) as i32,
        }
    }
}

/// A dark code editor page: title bar, file tree, line numbers, syntax-colored code,
/// status bar. Different seeds give different code.
fn editor_page(w: u32, h: u32, font: &Font, seed: u64) -> Canvas {
    let l = Layout::new(w, h);
    let mut c = Canvas::new(w, h, EDITOR_BG);
    let mut rng = Rng(seed);
    c.fill(0, 0, w as i32, l.title_h, TITLE_BG);
    font.draw_word(&mut c, l.cell_h as i32, (l.title_h - font.ch as i32) / 2, 18, &mut rng, [204, 204, 204]);
    c.fill(0, l.title_h, l.sidebar_w, h as i32, SIDEBAR_BG);
    let mut y = l.title_h + l.cell_h as i32 / 2;
    while y + (font.ch as i32) < h as i32 - l.status_h {
        let indent = (rng.below(3) * font.cw) as i32 + font.cw as i32;
        font.draw_word(&mut c, indent, y, 4 + rng.below(10), &mut rng, [204, 204, 204]);
        y += font.ch as i32 + font.ch as i32 / 4;
    }
    let x0 = l.sidebar_w;
    c.fill(x0, l.title_h, l.gutter_w, h as i32, GUTTER_BG);
    let mut line = 0;
    let mut y = l.title_h + 4;
    while y + (font.ch as i32) < h as i32 - l.status_h {
        line += 1;
        // Line number, right-aligned in the gutter.
        let digits = if line >= 100 { 3 } else if line >= 10 { 2 } else { 1 };
        let mut lr = Rng(line);
        font.draw_word(&mut c, x0 + l.gutter_w - ((digits + 1) * font.cw) as i32, y, digits, &mut lr, LINE_NO);
        if rng.below(7) != 0 {
            let mut x = x0 + l.gutter_w + font.cw as i32 + (rng.below(4) * 4 * font.cw) as i32;
            let words = 1 + rng.below(8);
            let comment = rng.below(6) == 0;
            for _ in 0..words {
                let color = if comment { SYNTAX[3] } else { SYNTAX[rng.below(6) as usize] };
                x = font.draw_word(&mut c, x, y, 2 + rng.below(9), &mut rng, color) + font.cw as i32;
                if x > w as i32 - 20 * font.cw as i32 {
                    break;
                }
            }
        }
        y += font.ch as i32 + font.ch as i32 / 5;
    }
    c.fill(0, h as i32 - l.status_h, w as i32, l.status_h, STATUS_BG);
    font.draw_word(&mut c, font.cw as i32, h as i32 - l.status_h + (l.status_h - font.ch as i32) / 2, 24, &mut rng, [255, 255, 255]);
    c
}

/// A light document: gray backdrop, white page, headings and justified paragraphs.
/// `pages` stacks that many screens vertically (for scrolling).
fn document(w: u32, h: u32, font: &Font, big: &Font, seed: u64, pages: u32) -> Canvas {
    let total_h = h * pages;
    let mut c = Canvas::new(w, total_h, [230, 230, 230]);
    let mut rng = Rng(seed);
    let margin = (w / 6) as i32;
    c.fill(margin, 0, w as i32 - 2 * margin, total_h as i32, [255, 255, 255]);
    let text_x = margin + (font.cw * 6) as i32;
    let text_w = w as i32 - 2 * text_x;
    let cols = (text_w / font.cw as i32).max(10) as u32;
    let mut y = font.ch as i32 * 2;
    while y + (big.ch as i32) < total_h as i32 - font.ch as i32 {
        if rng.below(5) == 0 {
            big.draw_word(&mut c, text_x, y, 8 + rng.below(14), &mut rng, [20, 20, 20]);
            y += big.ch as i32 + font.ch as i32 / 2;
        }
        let lines = 3 + rng.below(6);
        for li in 0..lines {
            let mut col = 0;
            let last = li == lines - 1;
            let limit = if last { cols / 3 + rng.below(cols / 2) } else { cols };
            while col + 3 < limit {
                let n = (2 + rng.below(8)).min(limit - col);
                font.draw_word(&mut c, text_x + (col * font.cw) as i32, y, n, &mut rng, [33, 33, 33]);
                col += n + 1;
            }
            y += font.ch as i32 + font.ch as i32 / 3;
        }
        y += font.ch as i32;
    }
    c
}

/// Which content a scene shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SceneKind {
    /// Dark code editor; the whole page changes every 2.5 s (switching files).
    EditorPages,
    /// Light document; flips to the next page every 2.5 s (a slide deck / PDF).
    DocumentPages,
    /// Someone types a line of code at ~9 characters a second; the cursor blinks.
    Typing,
    /// A document scrolls for 3 s, then stops.
    Scroll,
    /// A video plays in a window over the editor (natural motion at 30 fps).
    Video,
}

impl SceneKind {
    pub(crate) const ALL: [SceneKind; 5] =
        [Self::EditorPages, Self::DocumentPages, Self::Typing, Self::Scroll, Self::Video];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::EditorPages => "editor-pages",
            Self::DocumentPages => "document-pages",
            Self::Typing => "typing",
            Self::Scroll => "scroll",
            Self::Video => "video",
        }
    }
}

const PAGE_MS: u64 = 2500;
const TYPE_START_MS: u64 = 500;
const TYPE_EVERY_MS: u64 = 110;
const TYPE_END_MS: u64 = 5500;
const BLINK_MS: u64 = 530;
const SCROLL_START_MS: u64 = 1000;
const SCROLL_END_MS: u64 = 4000;
const VIDEO_FPS: u64 = 30;

/// A scene at one resolution: pre-rendered pages plus what animates on top.
pub(crate) struct Scene {
    pub kind: SceneKind,
    pub w: u32,
    pub h: u32,
    pages: Vec<Canvas>,
    font: Font,
    /// Typing position and the video window, in pixels.
    anchor: (i32, i32),
    video_rect: (i32, i32, u32, u32),
    video_tex: Vec<u8>,
    scroll_px_per_s: f64,
}

impl Scene {
    pub(crate) fn new(kind: SceneKind, w: u32, h: u32) -> Self {
        let l = Layout::new(w, h);
        let font = Font::new(l.cell_h);
        let big = Font::new(l.cell_h * 3 / 2);
        let pages = match kind {
            SceneKind::EditorPages => (0..3).map(|i| editor_page(w, h, &font, 11 + i)).collect(),
            SceneKind::DocumentPages => {
                (0..3).map(|i| document(w, h, &font, &big, 21 + i, 1)).collect()
            }
            SceneKind::Typing | SceneKind::Video => vec![editor_page(w, h, &font, 31)],
            SceneKind::Scroll => vec![document(w, h, &font, &big, 41, 3)],
        };
        let anchor = (l.sidebar_w + l.gutter_w + (font.cw * 5) as i32, (h / 2) as i32);
        let vw = (w * 2 / 5) & !1;
        let vh = (vw * 9 / 16) & !1;
        let video_rect = ((w - vw - w / 20) as i32, (h / 5) as i32, vw, vh);
        Self {
            kind,
            w,
            h,
            pages,
            font,
            anchor,
            video_rect,
            video_tex: video_texture(vw * 2, vh * 2),
            // A third of the screen height per second, at any resolution.
            scroll_px_per_s: f64::from(h) / 3.0,
        }
    }

    pub(crate) fn duration_ms(&self) -> u64 {
        match self.kind {
            SceneKind::EditorPages | SceneKind::DocumentPages => 3 * PAGE_MS,
            SceneKind::Typing => 7000,
            SceneKind::Scroll => 6500,
            SceneKind::Video => 6000,
        }
    }

    /// Times after which the content holds still for a while: the moments a viewer
    /// waits for the picture to get sharp.
    pub(crate) fn settle_points(&self) -> Vec<u64> {
        match self.kind {
            SceneKind::EditorPages | SceneKind::DocumentPages => vec![0, PAGE_MS, 2 * PAGE_MS],
            SceneKind::Typing => vec![0, TYPE_END_MS],
            SceneKind::Scroll => vec![0, SCROLL_END_MS],
            SceneKind::Video => vec![],
        }
    }

    /// Changes whenever the picture changes; capture delivers a frame for each.
    pub(crate) fn version_at(&self, t: u64) -> u64 {
        match self.kind {
            SceneKind::EditorPages | SceneKind::DocumentPages => (t / PAGE_MS).min(2),
            SceneKind::Typing => {
                let typed = t.clamp(TYPE_START_MS, TYPE_END_MS).saturating_sub(TYPE_START_MS) / TYPE_EVERY_MS;
                typed * 1000 + t / BLINK_MS
            }
            SceneKind::Scroll => self.scroll_offset(t) as u64,
            SceneKind::Video => t * VIDEO_FPS / 1000,
        }
    }

    fn scroll_offset(&self, t: u64) -> u32 {
        let moving = t.clamp(SCROLL_START_MS, SCROLL_END_MS) - SCROLL_START_MS;
        (moving as f64 / 1000.0 * self.scroll_px_per_s) as u32
    }

    /// Render the picture at `t` ms into `out` (must be `w × h`).
    pub(crate) fn render(&self, t: u64, out: &mut Canvas) {
        assert_eq!((out.w, out.h), (self.w, self.h));
        match self.kind {
            SceneKind::EditorPages | SceneKind::DocumentPages => {
                out.px.copy_from_slice(&self.pages[self.version_at(t) as usize].px);
            }
            SceneKind::Typing => {
                out.px.copy_from_slice(&self.pages[0].px);
                let (x0, y0) = self.anchor;
                let typed = t.clamp(TYPE_START_MS, TYPE_END_MS).saturating_sub(TYPE_START_MS) / TYPE_EVERY_MS;
                // Clear the line being typed into, then draw what has been typed.
                out.fill(x0 - self.font.cw as i32, y0, (self.w as i32) - x0, self.font.ch as i32, EDITOR_BG);
                let mut rng = Rng(77);
                let mut x = x0;
                for i in 0..typed {
                    if rng.below(6) == 0 {
                        x += self.font.cw as i32; // a space
                    } else {
                        let color = SYNTAX[(i / 7 % 6) as usize];
                        self.font.draw(out, x, y0, rng.below(GLYPHS as u32) as usize, color);
                        x += self.font.cw as i32;
                    }
                }
                if (t / BLINK_MS).is_multiple_of(2) {
                    out.fill(x, y0, (self.font.cw / 6).max(2) as i32, self.font.ch as i32, [174, 175, 173]);
                }
            }
            SceneKind::Scroll => out.copy_rows_from(&self.pages[0], self.scroll_offset(t)),
            SceneKind::Video => {
                out.px.copy_from_slice(&self.pages[0].px);
                self.render_video(self.version_at(t), out);
            }
        }
    }

    /// Natural-looking motion: a textured backdrop panning diagonally, lit by two
    /// drifting soft lights, with a bright disc crossing the frame.
    fn render_video(&self, frame: u64, out: &mut Canvas) {
        let (vx, vy, vw, vh) = self.video_rect;
        let tw = vw * 2;
        let f = frame as f64;
        let pan_x = ((f * 3.0) as u32) % vw;
        let pan_y = ((f * 1.5) as u32) % vh;
        let lights = [
            (0.5 + 0.35 * (f * 0.07).sin(), 0.5 + 0.3 * (f * 0.05).cos()),
            (0.5 + 0.3 * (f * 0.045 + 2.0).cos(), 0.5 + 0.35 * (f * 0.06 + 1.0).sin()),
        ];
        let disc = ((f * 0.012).fract(), 0.6 + 0.2 * (f * 0.1).sin());
        for y in 0..vh {
            let ny = f64::from(y) / f64::from(vh);
            let trow = ((y + pan_y) * tw) as usize;
            let orow = ((vy as u32 + y) * out.w + vx as u32) as usize * 4;
            for x in 0..vw {
                let nx = f64::from(x) / f64::from(vw);
                let mut light = 0.25;
                for (lx, ly) in lights {
                    let d = (nx - lx).powi(2) + (ny - ly).powi(2);
                    light += 0.9 * (-d * 9.0).exp();
                }
                let dd = (nx - disc.0).powi(2) + (ny - disc.1).powi(2);
                let tex = f64::from(self.video_tex[trow + (x + pan_x) as usize]);
                let mut v = tex * light.min(1.3);
                if dd < 0.004 {
                    v = 250.0;
                }
                let v = v.clamp(0.0, 255.0);
                let o = orow + x as usize * 4;
                out.px[o] = (v * 0.8) as u8;
                out.px[o + 1] = (v * 0.95) as u8;
                out.px[o + 2] = v as u8;
            }
        }
    }
}

/// Smoothed noise with some sharper detail, like foliage or film grain.
fn video_texture(w: u32, h: u32) -> Vec<u8> {
    let mut rng = Rng(99);
    let raw: Vec<u16> = (0..w * h).map(|_| rng.below(256) as u16).collect();
    let mut out = vec![0u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            // 3×3 box blur of the noise plus a quarter of the unblurred detail.
            let mut s = 0u32;
            for dy in [h - 1, 0, 1] {
                for dx in [w - 1, 0, 1] {
                    s += u32::from(raw[(((y + dy) % h) * w + (x + dx) % w) as usize]);
                }
            }
            let blurred = s / 9;
            let detail = u32::from(raw[(y * w + x) as usize]);
            out[(y * w + x) as usize] = ((blurred * 3 + detail) / 4) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenes_render_and_change_when_expected() {
        for kind in SceneKind::ALL {
            let s = Scene::new(kind, 640, 360);
            let mut a = Canvas::new(640, 360, [0, 0, 0]);
            let mut b = a.clone();
            s.render(0, &mut a);
            s.render(s.duration_ms() - 1, &mut b);
            assert_ne!(a.px, b.px, "{kind:?} should change over time");
            // Same version → same picture (capture only delivers on change).
            let t = s.duration_ms() / 2;
            let mut c = a.clone();
            s.render(t, &mut c);
            let mut d = a.clone();
            let mut t2 = t;
            while s.version_at(t2 + 1) == s.version_at(t) && t2 < t + 5 {
                t2 += 1;
            }
            s.render(t2, &mut d);
            assert_eq!(c.px, d.px, "{kind:?}: same version must render the same picture");
        }
    }

    #[test]
    fn text_is_dense_and_sharp() {
        // Text-like content: lots of high-contrast edges.
        let s = Scene::new(SceneKind::EditorPages, 1280, 720);
        let mut c = Canvas::new(1280, 720, [0, 0, 0]);
        s.render(0, &mut c);
        let edges = c
            .px
            .chunks_exact(4)
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|p| p[0][1].abs_diff(p[1][1]) > 60)
            .count();
        assert!(edges > 20_000, "only {edges} sharp edges");
    }
}
