//! Pictures on screen: decoded on one worker thread, kept as textures within a memory
//! budget, animated only while drawn.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::RgbaImage;

use super::picture::{self, Animation, Frame};
use crate::call::lock;

/// Memory for textures (4 bytes per pixel) and what animations need to go on. What is on
/// screen is kept even beyond it.
const BUDGET: usize = 128 * 1024 * 1024;
/// How soon to look again for an animation frame that should be there but isn't.
const LATE_FRAME: Duration = Duration::from_millis(15);

/// An animation frame shows for at least this many times what the next took to decode, so
/// a heavy one plays slower instead of taking the thread for itself.
const REST: u32 = 2;

/// Where an image's bytes are.
#[derive(Clone)]
pub enum ImageSource {
    /// A thumbnail from an [`Attachment`](call_proto::chat::Attachment).
    Bytes(Arc<[u8]>),
    File(PathBuf),
}

/// What [`ImageStore::get`] knows about an image right now.
#[derive(Clone)]
pub enum ImageState {
    Loading,
    /// The texture (current frame, for an animated GIF) and the image's size in pixels
    /// (its own, upright; the texture may be smaller).
    Ready { texture: egui::TextureId, size: egui::Vec2 },
    Failed,
}

/// Decodes images on a worker thread and keeps their textures within a memory budget
/// (least recently drawn go first). Owned by the UI.
pub struct ImageStore {
    entries: HashMap<String, Entry>,
    worker: Option<Worker>,
    last_id: u64,
    /// egui pass of the last [`get`](Self::get).
    pass: u64,
    budget: usize,
}

struct Entry {
    /// Tells a result for this entry from one for an earlier entry with the same key.
    id: u64,
    /// egui pass it was last asked for in.
    drawn: u64,
    state: State,
}

enum State {
    Loading,
    Ready { texture: TextureHandle, size: egui::Vec2, animation: Option<Playing> },
    Failed,
}

/// An animation on screen.
struct Playing {
    /// When the frame on screen has shown long enough.
    due: Instant,
    /// The one after it, decoded ahead.
    next: Option<(ColorImage, Duration)>,
    /// Memory its decoder holds on the worker.
    canvas: usize,
}

impl Default for ImageStore {
    fn default() -> Self {
        Self { entries: HashMap::new(), worker: None, last_id: 0, pass: 0, budget: BUDGET }
    }
}

impl ImageStore {
    /// Call every frame the image is visible. `key` names the image (e.g. hash + size
    /// class); `max_side` bounds the texture. Never blocks; requests a repaint when ready.
    pub fn get(&mut self, ctx: &egui::Context, key: &str, source: &ImageSource, max_side: u32) -> ImageState {
        let pass = ctx.cumulative_pass_nr();
        if pass != self.pass {
            self.pass = pass;
            self.start_pass(ctx);
        }
        if let Some(e) = self.entries.get_mut(key) {
            e.drawn = pass;
            return match &mut e.state {
                State::Loading => ImageState::Loading,
                State::Failed => ImageState::Failed,
                State::Ready { texture, size, animation } => {
                    if let Some(playing) = animation
                        && playing.advance(ctx, texture, Instant::now())
                        && let Some(w) = &self.worker
                    {
                        w.queue.push(Job::NextFrame(e.id));
                    }
                    ImageState::Ready { texture: texture.id(), size: *size }
                }
            };
        }
        let worker = match &mut self.worker {
            Some(w) => w,
            none => match Worker::start(ctx.clone()) {
                Ok(w) => none.insert(w),
                Err(e) => {
                    tracing::warn!("could not start the image thread: {e:#}");
                    return ImageState::Failed;
                }
            },
        };
        self.last_id += 1;
        let largest = ctx.input(|i| i.max_texture_side) as u32;
        worker.queue.push(Job::Load {
            id: self.last_id,
            source: source.clone(),
            max_side: max_side.min(largest).max(1),
        });
        self.entries.insert(key.to_string(), Entry { id: self.last_id, drawn: pass, state: State::Loading });
        ImageState::Loading
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.worker.is_none()
    }

    /// Free everything (leaving the chat).
    pub fn clear(&mut self) {
        self.entries.clear();
        // Ends the thread too; anything it is still decoding goes nowhere.
        self.worker = None;
    }

    /// Take in what the worker finished, then make room.
    fn start_pass(&mut self, ctx: &egui::Context) {
        let Some(worker) = &self.worker else { return };
        while let Ok(done) = worker.done.try_recv() {
            let id = match &done {
                Done::Loaded { id, .. } | Done::NextFrame { id, .. } => *id,
            };
            // The image may have been dropped meanwhile.
            let Some((key, entry)) = self.entries.iter_mut().find(|(_, e)| e.id == id) else {
                worker.queue.push(Job::Forget(id));
                continue;
            };
            match (done, &mut entry.state) {
                (Done::Loaded { loaded: None, .. }, state) => *state = State::Failed,
                (Done::Loaded { loaded: Some(l), .. }, state) => {
                    *state = State::Ready {
                        texture: ctx.load_texture(format!("chat image {key}"), l.image, TextureOptions::LINEAR),
                        size: l.size,
                        animation: l.animation.map(|a| Playing {
                            due: Instant::now() + a.lasts,
                            next: Some(a.next),
                            canvas: a.canvas,
                        }),
                    };
                }
                (Done::NextFrame { frame, .. }, State::Ready { animation, .. }) => match (frame, &mut *animation) {
                    (Some(f), Some(playing)) => playing.next = Some(f),
                    // It can't be read again: stay on the frame shown.
                    _ => *animation = None,
                },
                _ => {}
            }
        }

        // What was neither drawn in this pass nor in the one before is off screen.
        let pass = self.pass;
        let visible = |e: &Entry| e.drawn + 1 >= pass;
        // Scrolled past before its turn came: if it comes back, it is asked for again.
        let skipped = worker.queue.cancel(|id| !self.entries.values().any(|e| e.id == id && visible(e)));
        self.entries.retain(|_, e| !skipped.contains(&e.id));

        let mut used: usize = self.entries.values().map(Entry::bytes).sum();
        while used > self.budget {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, e)| !visible(e) && e.bytes() > 0)
                .min_by_key(|(_, e)| e.drawn)
                .map(|(k, _)| k.clone());
            let Some(e) = oldest.and_then(|k| self.entries.remove(&k)) else { break };
            used -= e.bytes();
            worker.queue.push(Job::Forget(e.id));
        }
    }
}

impl Entry {
    fn bytes(&self) -> usize {
        match &self.state {
            State::Ready { texture, animation, .. } => {
                let playing = animation.as_ref().map_or(0, |a| {
                    a.canvas + a.next.as_ref().map_or(0, |(i, _)| i.pixels.len() * 4)
                });
                texture.byte_size() + playing
            }
            _ => 0,
        }
    }
}

impl Playing {
    /// Show the next frame if it is time, and wake up for the one after. `true` when
    /// another should be decoded.
    fn advance(&mut self, ctx: &egui::Context, texture: &mut TextureHandle, now: Instant) -> bool {
        if now < self.due {
            ctx.request_repaint_after(self.due - now);
            return false;
        }
        let Some((image, lasts)) = self.next.take() else {
            ctx.request_repaint_after(LATE_FRAME);
            return false;
        };
        texture.set(image, TextureOptions::LINEAR);
        // Keep the rhythm, unless it was out of sight (or too slow) for longer than a frame.
        self.due = if now - self.due < lasts { self.due + lasts } else { now + lasts };
        ctx.request_repaint_after(self.due - now);
        true
    }
}

// ------------------------------------------------------------------ worker

enum Job {
    Load { id: u64, source: ImageSource, max_side: u32 },
    NextFrame(u64),
    /// Stop keeping an animation ready.
    Forget(u64),
}

enum Done {
    Loaded { id: u64, loaded: Option<Loaded> },
    NextFrame { id: u64, frame: Option<(ColorImage, Duration)> },
}

struct Loaded {
    image: ColorImage,
    size: egui::Vec2,
    animation: Option<Animated>,
}

struct Animated {
    /// How long the first frame shows, and the one after it.
    lasts: Duration,
    next: (ColorImage, Duration),
    canvas: usize,
}

/// Jobs in the order they come.
#[derive(Default)]
struct Queue {
    jobs: Mutex<Jobs>,
    ready: Condvar,
    /// Animations the worker has open.
    #[cfg(test)]
    open: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct Jobs {
    waiting: Vec<Job>,
    /// The last one taken was an animation's frame.
    frame_was_last: bool,
    /// The store went away.
    closed: bool,
}

impl Queue {
    fn push(&self, job: Job) {
        lock(&self.jobs).waiting.push(job);
        self.ready.notify_one();
    }

    fn close(&self) {
        lock(&self.jobs).closed = true;
        self.ready.notify_one();
    }

    /// Take out the loads `unwanted` picks; their ids.
    fn cancel(&self, unwanted: impl Fn(u64) -> bool) -> Vec<u64> {
        let mut out = Vec::new();
        lock(&self.jobs).waiting.retain(|j| match j {
            Job::Load { id, .. } if unwanted(*id) => {
                out.push(*id);
                false
            }
            _ => true,
        });
        out
    }

    /// Wait for a job; `None` once closed. Freeing memory goes first. Then animations (they
    /// are quick, and late frames show) take turns with loading, so that neither can hold up
    /// the other. Of the images to load, the newest: that's the one being looked at after
    /// scrolling.
    fn pop(&self) -> Option<Job> {
        let mut jobs = lock(&self.jobs);
        loop {
            if jobs.closed {
                return None;
            }
            let first = |is: fn(&Job) -> bool| jobs.waiting.iter().position(is);
            let frame = first(|j| matches!(j, Job::NextFrame(_)));
            let load = jobs.waiting.iter().rposition(|j| matches!(j, Job::Load { .. }));
            let turn = if jobs.frame_was_last { load.or(frame) } else { frame.or(load) };
            if let Some(i) = first(|j| matches!(j, Job::Forget(_))).or(turn) {
                let job = jobs.waiting.remove(i);
                match job {
                    Job::Forget(_) => {}
                    Job::NextFrame(_) => jobs.frame_was_last = true,
                    Job::Load { .. } => jobs.frame_was_last = false,
                }
                return Some(job);
            }
            jobs = self.ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Worker {
    queue: Arc<Queue>,
    done: Receiver<Done>,
}

impl Worker {
    fn start(ctx: egui::Context) -> Result<Self> {
        let queue = Arc::new(Queue::default());
        let (tx, done) = unbounded();
        let jobs = queue.clone();
        std::thread::Builder::new()
            .name("chat-images".into())
            .spawn(move || work(&jobs, &tx, &ctx))
            .context("spawning a thread")?;
        Ok(Self { queue, done })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.queue.close();
    }
}

fn work(queue: &Queue, tx: &Sender<Done>, ctx: &egui::Context) {
    let mut animations: HashMap<u64, Animation> = HashMap::new();
    loop {
        #[cfg(test)]
        queue.open.store(animations.len(), std::sync::atomic::Ordering::Relaxed);
        let Some(job) = queue.pop() else { return };
        let done = match job {
            Job::Forget(id) => {
                animations.remove(&id);
                continue;
            }
            Job::Load { id, source, max_side } => {
                let loaded = super::guarded(|| load(&source, max_side));
                let loaded = match loaded {
                    Ok((loaded, animation)) => {
                        if let Some(a) = animation {
                            animations.insert(id, a);
                        }
                        Some(loaded)
                    }
                    Err(e) => {
                        tracing::info!("could not show an image: {e:#}");
                        None
                    }
                };
                Done::Loaded { id, loaded }
            }
            Job::NextFrame(id) => {
                let Some(a) = animations.get_mut(&id) else { continue };
                let started = Instant::now();
                let frame = super::guarded(|| Ok(a.next_looping())).ok().flatten();
                let rest = started.elapsed() * REST;
                let frame = frame.map(|(image, lasts)| (image, lasts.max(rest)));
                if frame.is_none() {
                    animations.remove(&id);
                }
                // No repaint: the store asks for one when this frame is due.
                let _ = tx.send(Done::NextFrame { id, frame: frame.map(to_egui) });
                continue;
            }
        };
        if tx.send(done).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn load(source: &ImageSource, max_side: u32) -> Result<(Loaded, Option<Animation>)> {
    let mut head = Vec::new();
    match source {
        ImageSource::Bytes(b) => head.extend(b.iter().take(64)),
        ImageSource::File(p) => {
            use std::io::Read as _;
            std::fs::File::open(p)?.take(64).read_to_end(&mut head)?;
        }
    }
    let format = picture::format_of(&head).context("not an image")?;
    // An animation whose first frame can't be had may still do as a picture.
    if let Some(mut a) = Animation::open(source, format, max_side)?
        && let Some(first) = a.next()
    {
        let size = egui::vec2(a.size().0 as f32, a.size().1 as f32);
        // One frame is just a picture.
        let Some(second) = a.next() else {
            return Ok((Loaded { image: to_egui(first).0, size, animation: None }, None));
        };
        let (image, lasts) = to_egui(first);
        let animation = Animated { lasts, next: to_egui(second), canvas: a.canvas_bytes() };
        return Ok((Loaded { image, size, animation: Some(animation) }, Some(a)));
    }
    let picture = picture::load(source, format)?;
    let (w, h) = picture.size();
    let image = color_image(&picture.fit(max_side));
    Ok((Loaded { image, size: egui::vec2(w as f32, h as f32), animation: None }, None))
}

fn to_egui((image, lasts): Frame) -> (ColorImage, Duration) {
    (color_image(&image), lasts)
}

fn color_image(i: &RgbaImage) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([i.width() as usize, i.height() as usize], i.as_raw())
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
