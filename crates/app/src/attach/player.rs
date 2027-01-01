//! Playing a video file with sound: a thread that reads, decodes and times pictures
//! against the sound actually heard (or the wall clock when there is none).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use call_audio::clip::ClipOutput;
use call_video::DecodedFrame;
use call_video::clip::{ClipInfo, ClipRead, ClipReader, ClipSample};
use eframe::egui;

use crate::call::lock;

/// Pictures are scaled down to this: enough for a full-HD window.
const MAX_SIDE: u32 = 1920;
/// Pictures decoded ahead.
const FRAMES_AHEAD: usize = 4;
/// Sound kept queued: refilled below the first, started with (and never short of) the second.
const SOUND_AHEAD: Duration = Duration::from_millis(300);
const SOUND_LOW: Duration = Duration::from_millis(150);
/// When decoding falls this far behind, everything waits for it: in sync beats smooth.
const MAX_LAG: Duration = Duration::from_millis(300);
/// Sound whose timestamps are off by less than this is played on without a correction.
const SOUND_SLACK: Duration = Duration::from_millis(40);
/// Longest sleep while playing, so the clock is looked at now and then.
const MAX_WAIT: Duration = Duration::from_millis(100);
/// How long the last picture stays when the file doesn't say, and at most.
const LAST_PICTURE: Duration = Duration::from_millis(40);
const MAX_LAST_PICTURE: Duration = Duration::from_secs(10);
/// Outputs are opened no more often than this. Right after a change, what Windows says
/// about the devices is still old.
const REOPEN_AGAIN: Duration = Duration::from_secs(2);
/// Latest moment in a clip that sound is played at: one further on is a broken timestamp.
const LONGEST: Duration = Duration::from_secs(24 * 3600);

/// Interleaved 48 kHz stereo.
const RATE: u64 = 48_000;

/// Plays one video file with sound, on its own thread. Dropping it stops playback.
pub struct ClipPlayer {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<Shown>,
    /// Something in `state` changed that the thread should act on.
    changed: Condvar,
}

/// What the UI asked for, and what it gets to see.
struct Shown {
    stop: bool,
    playing: bool,
    /// Newest position asked for and not handled yet.
    seek: Option<Duration>,
    volume: f32,
    ended: bool,
    position: Duration,
    duration: Duration,
    error: Option<String>,
    frame: Option<DecodedFrame>,
}

impl Default for Shown {
    fn default() -> Self {
        Self {
            stop: false,
            playing: true,
            seek: None,
            volume: 1.0,
            ended: false,
            position: Duration::ZERO,
            duration: Duration::ZERO,
            error: None,
            frame: None,
        }
    }
}

impl ClipPlayer {
    /// Starts playing at once. Problems show up in [`ClipPlayer::error`].
    pub fn open(ctx: &egui::Context, path: &Path, output_device: Option<String>) -> Self {
        let shared = Arc::new(Shared::default());
        let (theirs, ctx, path) = (shared.clone(), ctx.clone(), path.to_path_buf());
        let spawned = std::thread::Builder::new().name("clip-player".into()).spawn(move || {
            let result = super::guarded(|| play(&theirs, &ctx, &path, output_device));
            if let Err(e) = result {
                tracing::warn!("playing a video: {e:#}");
                theirs.fail(e.to_string());
                ctx.request_repaint();
            }
        });
        if let Err(e) = spawned {
            shared.fail(format!("Can't play the video: {e}"));
        }
        Self { shared }
    }

    fn change(&self, f: impl FnOnce(&mut Shown)) {
        f(&mut lock(&self.shared.state));
        self.shared.changed.notify_one();
    }

    pub fn set_playing(&self, playing: bool) {
        self.change(|s| {
            if s.error.is_some() {
                return;
            }
            s.playing = playing;
            if playing && s.ended {
                s.ended = false;
                s.seek = Some(Duration::ZERO);
                s.position = Duration::ZERO;
            }
        });
    }

    pub fn is_playing(&self) -> bool {
        lock(&self.shared.state).playing
    }

    /// Reached the end (playing again starts over).
    pub fn ended(&self) -> bool {
        lock(&self.shared.state).ended
    }

    pub fn seek(&self, to: Duration) {
        self.change(|s| {
            let to = if s.duration.is_zero() { to } else { to.min(s.duration) };
            s.seek = Some(to);
            s.position = to;
            s.ended = false;
        });
    }

    /// 0.0 to 1.0.
    pub fn set_volume(&self, volume: f32) {
        self.change(|s| s.volume = volume);
    }

    pub fn position(&self) -> Duration {
        lock(&self.shared.state).position
    }

    /// Zero until the file is open.
    pub fn duration(&self) -> Duration {
        lock(&self.shared.state).duration
    }

    /// The newest frame due, once. Show it with `ui::video::RemoteVideo::update`.
    pub fn take_frame(&self) -> Option<DecodedFrame> {
        lock(&self.shared.state).frame.take()
    }

    pub fn error(&self) -> Option<String> {
        lock(&self.shared.state).error.clone()
    }
}

impl Drop for ClipPlayer {
    fn drop(&mut self) {
        // Not joined: the thread may be in the middle of a picture, or stuck in a driver.
        self.change(|s| s.stop = true);
    }
}

impl Shared {
    fn fail(&self, error: String) {
        let mut s = lock(&self.state);
        s.error = Some(error);
        s.playing = false;
    }
}

/// The player thread.
fn play(shared: &Shared, ctx: &egui::Context, path: &PathBuf, device: Option<String>) -> Result<()> {
    let reader = ClipReader::open(path, MAX_SIDE)?;
    let info = reader.info();
    lock(&shared.state).duration = info.duration;
    let open_sound = Box::new(move || match ClipOutput::open(device.as_deref()) {
        Ok(o) => Some(o),
        Err(e) => {
            tracing::info!("playing a video without sound: {e:#}");
            None
        }
    });
    let mut playback = Playback::new(reader, info, open_sound);
    loop {
        let seek = {
            let mut s = lock(&shared.state);
            if s.stop {
                return Ok(());
            }
            playback.set_volume(s.volume);
            playback.playing = s.playing;
            s.seek.take()
        };
        if let Some(to) = seek {
            playback.seek(to)?;
        }
        let next = playback.step(Instant::now())?;

        let mut s = lock(&shared.state);
        let mut repaint = false;
        // A seek that came meanwhile already moved the position.
        if s.seek.is_none() {
            s.position = playback.shown_position(Instant::now());
            if matches!(next, Next::Ended) && s.playing {
                s.playing = false;
                s.ended = true;
                repaint = true;
            }
        }
        if let Some(frame) = playback.due.take() {
            // If the last one wasn't picked up, nobody is looking (the window is hidden):
            // don't keep waking the UI. Any repaint picks up the newest.
            repaint |= s.frame.replace(frame).is_none();
        }
        if repaint {
            // Never while holding the lock: egui takes its own, which the UI may hold while
            // it waits for ours.
            drop(s);
            ctx.request_repaint();
            s = lock(&shared.state);
        }
        let wait = match next {
            Next::Again => continue,
            Next::After(d) => d,
            Next::Ended | Next::Idle => {
                // Paused: cost nothing until told something.
                while !s.stop && s.seek.is_none() && s.playing == playback.playing && s.volume == playback.volume {
                    if s.playing && !matches!(next, Next::Idle) {
                        break;
                    }
                    s = shared.changed.wait(s).unwrap_or_else(|e| e.into_inner());
                }
                continue;
            }
        };
        // Told something during the step, when nobody was waiting to hear it.
        if s.stop || s.seek.is_some() || s.playing != playback.playing {
            continue;
        }
        // Condition variables wake on Windows' coarse 15.6 ms timer, sleeps don't: wait
        // the last bit asleep, or pictures at 60 fps would bunch up.
        const COARSE: Duration = Duration::from_millis(16);
        if wait > COARSE {
            drop(shared.changed.wait_timeout(s, wait - COARSE));
        } else {
            drop(s);
            std::thread::sleep(wait);
        }
    }
}

/// Where pictures and sound come from; [`ClipReader`], or a fake in tests.
trait Source {
    fn read_video(&mut self) -> Result<ClipRead>;
    fn read_audio(&mut self) -> Result<ClipRead>;
    fn seek(&mut self, to: Duration) -> Result<()>;
}

impl Source for ClipReader {
    fn read_video(&mut self) -> Result<ClipRead> {
        ClipReader::read_video(self)
    }
    fn read_audio(&mut self) -> Result<ClipRead> {
        ClipReader::read_audio(self)
    }
    fn seek(&mut self, to: Duration) -> Result<()> {
        ClipReader::seek(self, to)
    }
}

/// Where sound goes; [`ClipOutput`], or a fake in tests.
trait Sound {
    fn push(&self, pcm: &[f32]) -> usize;
    fn set_playing(&self, playing: bool);
    fn set_volume(&self, volume: f32);
    fn flush(&self);
    fn played(&self) -> Duration;
    fn buffered(&self) -> Duration;
    fn is_lost(&self) -> bool;
    fn needs_reopen(&self) -> bool;
}

impl Sound for ClipOutput {
    fn push(&self, pcm: &[f32]) -> usize {
        ClipOutput::push(self, pcm)
    }
    fn set_playing(&self, playing: bool) {
        ClipOutput::set_playing(self, playing);
    }
    fn set_volume(&self, volume: f32) {
        ClipOutput::set_volume(self, volume);
    }
    fn flush(&self) {
        ClipOutput::flush(self);
    }
    fn played(&self) -> Duration {
        ClipOutput::played(self)
    }
    fn buffered(&self) -> Duration {
        ClipOutput::buffered(self)
    }
    fn is_lost(&self) -> bool {
        ClipOutput::is_lost(self)
    }
    fn needs_reopen(&self) -> bool {
        ClipOutput::needs_reopen(self)
    }
}

/// When to call [`Playback::step`] again.
#[derive(Debug, PartialEq)]
enum Next {
    /// There is more to do right away.
    Again,
    After(Duration),
    /// Nothing to do until something changes.
    Idle,
    /// Everything was shown and heard.
    Ended,
}

/// What time it is in the clip.
enum Clock {
    /// `from` plus the sound heard since.
    Sound { from: Duration },
    /// `at` plus the time since (`None`: stopped).
    Wall { at: Duration, since: Option<Instant> },
}

/// Reads, buffers and times one clip. Does one small thing per [`step`](Self::step), and
/// takes the time from outside, so it can be tested without waiting.
struct Playback<R, S> {
    reader: R,
    info: ClipInfo,
    open_sound: Box<dyn FnMut() -> Option<S>>,
    sound: Option<S>,
    /// When an output was last opened to replace another, or tried to be.
    reopened: Option<Instant>,
    /// Wanted by the user.
    playing: bool,
    volume: f32,
    clock: Clock,
    /// The clock runs. Not while paused, filling the buffers, or waiting for a decoder
    /// that is behind.
    running: bool,
    /// Decoded pictures, in order.
    frames: VecDeque<(Duration, DecodedFrame)>,
    video_end: bool,
    last_picture: Duration,
    /// Show the first picture whatever the time is (after opening or seeking).
    show_first: bool,
    /// The picture to show now, for the caller to take.
    due: Option<DecodedFrame>,
    /// Decoded sound the output had no room for, after this many frames of silence.
    pcm: Vec<f32>,
    silence: u64,
    /// Frames of sound given to the output (or waiting in `pcm`) since the last flush.
    sound_len: u64,
    sound_end: bool,
}

impl<R: Source, S: Sound> Playback<R, S> {
    fn new(reader: R, info: ClipInfo, mut open_sound: Box<dyn FnMut() -> Option<S>>) -> Self {
        let sound = if info.has_audio { open_sound() } else { None };
        let mut p = Self {
            reader,
            info,
            open_sound,
            sound,
            reopened: None,
            playing: true,
            volume: 1.0,
            clock: Clock::Wall { at: Duration::ZERO, since: None },
            running: false,
            frames: VecDeque::new(),
            video_end: false,
            last_picture: Duration::ZERO,
            show_first: true,
            due: None,
            pcm: Vec::new(),
            silence: 0,
            sound_len: 0,
            sound_end: false,
        };
        p.restart_from(Duration::ZERO);
        p
    }

    /// Empty the buffers and set the clock, stopped, to `at`.
    fn restart_from(&mut self, at: Duration) {
        self.frames.clear();
        self.pcm.clear();
        self.silence = 0;
        self.sound_len = 0;
        self.video_end = false;
        self.last_picture = at;
        self.show_first = true;
        self.running = false;
        self.sound_end = self.sound.is_none();
        self.clock = match &self.sound {
            Some(s) => {
                s.set_playing(false);
                s.flush();
                Clock::Sound { from: at }
            }
            None => Clock::Wall { at, since: None },
        };
    }

    fn seek(&mut self, to: Duration) -> Result<()> {
        self.reader.seek(to)?;
        self.restart_from(to);
        Ok(())
    }

    fn set_volume(&mut self, volume: f32) {
        if self.volume != volume {
            self.volume = volume;
            if let Some(s) = &self.sound {
                s.set_volume(volume);
            }
        }
    }

    fn position(&self, now: Instant) -> Duration {
        match (&self.clock, &self.sound) {
            (Clock::Sound { from }, Some(s)) => *from + s.played(),
            (Clock::Sound { from }, None) => *from,
            (Clock::Wall { at, since }, _) => *at + since.map_or(Duration::ZERO, |s| now.saturating_duration_since(s)),
        }
    }

    /// The position for the UI: never past the end.
    fn shown_position(&self, now: Instant) -> Duration {
        let p = self.position(now);
        if self.info.duration.is_zero() { p } else { p.min(self.info.duration) }
    }

    fn set_running(&mut self, running: bool, now: Instant) {
        if self.running == running {
            return;
        }
        let position = self.position(now);
        self.running = running;
        if let Clock::Wall { at, since } = &mut self.clock {
            (*at, *since) = (position, running.then_some(now));
        }
        if let Some(s) = &self.sound {
            s.set_playing(running);
        }
    }

    fn step(&mut self, now: Instant) -> Result<Next> {
        if !self.playing {
            self.set_running(false, now);
            // Paused, maybe right after a seek: get the picture at the new position.
            return if self.show_first && !self.video_end { self.fill(now) } else { Ok(Next::Idle) };
        }
        self.follow_device(now)?;
        if self.fill(now)? == Next::Again {
            // Keep time while the buffers fill, or a slow decoder would stall the sound.
            self.keep_time(now);
            return Ok(Next::Again);
        }
        self.keep_time(now);
        Ok(self.wait(now))
    }

    /// The output device went away, came back, or another should be used: continue there.
    fn follow_device(&mut self, now: Instant) -> Result<()> {
        if !self.info.has_audio {
            return Ok(());
        }
        let lost = self.sound.as_ref().is_some_and(Sound::is_lost);
        if self.sound.is_none() && self.reopened.is_none() {
            // Opening failed from the start: try again in a while.
            self.reopened = Some(now);
        }
        // One that works is kept until then, even if it isn't the right one.
        let may_open = self.reopened.is_none_or(|t| now.saturating_duration_since(t) >= REOPEN_AGAIN);
        if may_open && self.sound.as_ref().is_none_or(Sound::needs_reopen) {
            self.reopened = Some(now);
            let new = (self.open_sound)();
            // One that should move on just the same is no better than one that works.
            if let Some(s) = new.filter(|s| self.sound.is_none() || lost || !s.needs_reopen()) {
                let at = self.position(now);
                s.set_volume(self.volume);
                self.sound = Some(s);
                return self.seek(at);
            }
        }
        if lost {
            // The pictures go on by themselves until there is an output again.
            self.clock = Clock::Wall { at: self.position(now), since: self.running.then_some(now) };
            self.sound = None;
            self.sound_end = true;
            self.pcm.clear();
            self.silence = 0;
        }
        Ok(())
    }

    /// Read or move one piece into the buffers. `Again` if it did something.
    fn fill(&mut self, now: Instant) -> Result<Next> {
        let mut sound_low = false;
        if let Some(s) = &self.sound
            && matches!(self.clock, Clock::Sound { .. })
        {
            // What is waiting goes first; whole frames, silence before sound.
            if self.silence > 0 {
                let n = (self.silence * 2).min(1920) as usize;
                let taken = s.push(&[0.0; 1920][..n]) / 2;
                self.silence -= taken as u64;
                if taken > 0 {
                    return Ok(Next::Again);
                }
            } else if !self.pcm.is_empty() {
                let taken = s.push(&self.pcm);
                self.pcm.drain(..taken);
                if taken > 0 {
                    return Ok(Next::Again);
                }
            } else if !self.sound_end {
                let buffered = s.buffered();
                sound_low = buffered < SOUND_LOW;
                if sound_low || (buffered < SOUND_AHEAD && !self.wants_video()) {
                    self.read_sound()?;
                    return Ok(Next::Again);
                }
            }
        }
        if !sound_low && self.wants_video() {
            match self.reader.read_video()? {
                ClipRead::Sample(ClipSample::Video { at, frame }) => {
                    self.last_picture = self.last_picture.max(at);
                    self.frames.push_back((at, frame));
                }
                ClipRead::Sample(_) | ClipRead::Skipped => {}
                ClipRead::End => self.video_end = true,
            }
            self.show_due(now);
            return Ok(Next::Again);
        }
        Ok(Next::Idle)
    }

    fn wants_video(&self) -> bool {
        !self.video_end && self.frames.len() < FRAMES_AHEAD
    }

    /// Read sound and line it up with what was already given to the output, so that
    /// time heard is time in the clip: gaps become silence, overlaps are cut.
    fn read_sound(&mut self) -> Result<()> {
        let Clock::Sound { from } = self.clock else { return Ok(()) };
        match self.reader.read_audio()? {
            ClipRead::Sample(ClipSample::Audio { at, .. }) if at > LONGEST => self.sound_end = true,
            ClipRead::Sample(ClipSample::Audio { at, mut pcm }) => {
                let expected = from + Duration::from_micros(self.sound_len * 1_000_000 / RATE);
                let frames = |d: Duration| (d.as_micros() as u64).saturating_mul(RATE) / 1_000_000;
                if at > expected + SOUND_SLACK {
                    self.silence = frames(at - expected);
                } else if expected > at + SOUND_SLACK {
                    let cut = frames(expected - at).min(pcm.len() as u64 / 2) as usize;
                    pcm.drain(..cut * 2);
                }
                self.sound_len += self.silence + pcm.len() as u64 / 2;
                self.pcm = pcm;
            }
            ClipRead::Sample(_) | ClipRead::Skipped => {}
            ClipRead::End => self.sound_end = true,
        }
        Ok(())
    }

    /// Everything of the sound was given to the output and heard.
    fn sound_done(&self) -> bool {
        let heard = |s: &S| s.buffered() < Duration::from_millis(5);
        self.sound_end
            && (matches!(self.clock, Clock::Wall { .. })
                || (self.pcm.is_empty() && self.silence == 0 && self.sound.as_ref().is_none_or(heard)))
    }

    /// Start, hold or hand over the clock, and show what is due.
    fn keep_time(&mut self, now: Instant) {
        if self.sound_done()
            && let Clock::Sound { .. } = self.clock
        {
            // The sound is shorter than the pictures: go on without it.
            self.clock = Clock::Wall { at: self.position(now), since: self.running.then_some(now) };
        }
        let position = self.position(now);
        if self.running {
            let late = position.saturating_sub(self.last_picture) > MAX_LAG;
            if late && self.frames.is_empty() && !self.video_end {
                self.set_running(false, now);
            }
        } else {
            let picture = self.video_end || self.frames.back().is_some_and(|(at, _)| *at >= position);
            let sound = match (&self.clock, &self.sound) {
                (Clock::Sound { .. }, Some(s)) => {
                    // Anything still waiting means the output is full.
                    self.sound_end || !self.pcm.is_empty() || self.silence > 0 || s.buffered() >= SOUND_LOW
                }
                _ => true,
            };
            if picture && sound {
                self.set_running(true, now);
            }
        }
        self.show_due(now);
    }

    fn show_due(&mut self, now: Instant) {
        let position = self.position(now);
        while let Some((at, _)) = self.frames.front() {
            if *at > position && !self.show_first {
                return;
            }
            self.show_first = false;
            self.due = self.frames.pop_front().map(|(_, f)| f);
        }
    }

    /// With the buffers full: how long nothing needs doing.
    fn wait(&self, now: Instant) -> Next {
        if !self.running {
            return Next::After(Duration::from_millis(5));
        }
        let position = self.position(now);
        let mut wait = MAX_WAIT;
        if let Some((at, _)) = self.frames.front() {
            wait = wait.min(at.saturating_sub(position));
        } else if self.video_end && self.sound_done() {
            let end = self.end();
            if position >= end {
                return Next::Ended;
            }
            wait = wait.min(end - position);
        }
        if let (Clock::Sound { .. }, Some(s)) = (&self.clock, &self.sound) {
            let buffered = s.buffered();
            wait = wait.min(if self.sound_end { buffered } else { buffered.saturating_sub(SOUND_LOW) });
        }
        Next::After(wait.max(Duration::from_millis(1)))
    }

    /// When the last picture has shown long enough. The container's word for the duration
    /// counts only if it is close to what was really in the file.
    fn end(&self) -> Duration {
        self.info.duration.clamp(self.last_picture + LAST_PICTURE, self.last_picture + MAX_LAST_PICTURE)
    }
}

#[cfg(test)]
#[path = "player_tests.rs"]
mod tests;
