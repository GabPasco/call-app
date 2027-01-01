//! The player against a made-up file, output and clock, so a minute of playback takes no
//! time and every picture's moment is known exactly; then once for real.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::*;

const MS: Duration = Duration::from_millis(1);

/// Time, and the output device that plays as it passes.
struct World {
    start: Instant,
    now: Cell<Duration>,
    queued: RefCell<VecDeque<f32>>,
    /// Left channel of everything heard since the last flush.
    heard: RefCell<Vec<f32>>,
    /// Frames heard in all.
    total: Cell<usize>,
    device_running: Cell<bool>,
    /// Outputs ask to be replaced until then.
    mismatch_until: Cell<Duration>,
    /// Attempts to open an output, and how many more of them fail.
    opened: Cell<usize>,
    failing: Cell<usize>,
    /// Outputs up to this one are dead.
    lost: Cell<usize>,
}

impl World {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            start: Instant::now(),
            now: Cell::default(),
            queued: RefCell::default(),
            heard: RefCell::default(),
            total: Cell::default(),
            device_running: Cell::default(),
            mismatch_until: Cell::default(),
            opened: Cell::default(),
            failing: Cell::default(),
            lost: Cell::default(),
        })
    }

    /// The device in use goes away. What its replacement is told stays old for a while.
    fn unplug(&self, mismatch: Duration) {
        self.lost.set(self.opened.get());
        self.device_running.set(false);
        self.mismatch_until.set(self.now.get() + mismatch);
    }

    fn instant(&self) -> Instant {
        self.start + self.now.get()
    }

    fn pass(&self, d: Duration) {
        let until = self.now.get() + d;
        if self.device_running.get() {
            let frames = |t: Duration| t.as_micros() as u64 * RATE / 1_000_000;
            for _ in frames(self.now.get())..frames(until) {
                let Some(l) = self.queued.borrow_mut().pop_front() else { break };
                self.heard.borrow_mut().push(l);
                self.total.set(self.total.get() + 1);
            }
        }
        self.now.set(until);
    }
}

/// An output, by its number.
struct FakeSound(Rc<World>, usize);

impl Sound for FakeSound {
    fn push(&self, pcm: &[f32]) -> usize {
        let mut q = self.0.queued.borrow_mut();
        let n = (24_000 - q.len()).min(pcm.len() / 2);
        q.extend(pcm.iter().step_by(2).take(n));
        n * 2
    }
    fn set_playing(&self, playing: bool) {
        self.0.device_running.set(playing && !self.is_lost());
    }
    fn set_volume(&self, _: f32) {}
    fn flush(&self) {
        self.0.queued.borrow_mut().clear();
        self.0.heard.borrow_mut().clear();
    }
    fn played(&self) -> Duration {
        Duration::from_micros(self.0.heard.borrow().len() as u64 * 1_000_000 / RATE)
    }
    fn buffered(&self) -> Duration {
        Duration::from_micros(self.0.queued.borrow().len() as u64 * 1_000_000 / RATE)
    }
    fn is_lost(&self) -> bool {
        self.1 <= self.0.lost.get()
    }
    fn needs_reopen(&self) -> bool {
        self.is_lost() || self.0.now.get() < self.0.mismatch_until.get()
    }
}

/// Pictures at the given times (ms), and blocks of sound at (ms, length in ms). Pictures
/// are numbered by their width.
struct FakeFile {
    world: Rc<World>,
    pictures: Vec<u64>,
    sound: Vec<(u64, u64)>,
    next: (usize, usize),
    decode_time: Duration,
}

impl Source for FakeFile {
    fn read_video(&mut self) -> Result<ClipRead> {
        self.world.pass(self.decode_time);
        let i = self.next.0;
        let Some(&at) = self.pictures.get(i) else { return Ok(ClipRead::End) };
        self.next.0 += 1;
        let frame = DecodedFrame { width: i as u32, height: 0, y: Vec::new(), uv: Vec::new() };
        Ok(ClipRead::Sample(ClipSample::Video { at: MS * at as u32, frame }))
    }
    fn read_audio(&mut self) -> Result<ClipRead> {
        let Some(&(at, len)) = self.sound.get(self.next.1) else { return Ok(ClipRead::End) };
        self.next.1 += 1;
        Ok(ClipRead::Sample(ClipSample::Audio { at: MS * at as u32, pcm: vec![0.5; (len * 96) as usize] }))
    }
    fn seek(&mut self, to: Duration) -> Result<()> {
        let to = to.as_millis() as u64;
        self.next.0 = self.pictures.partition_point(|&p| p <= to).saturating_sub(1);
        self.next.1 = self.sound.partition_point(|&(at, len)| at + len <= to);
        Ok(())
    }
}

type Fake = Playback<FakeFile, FakeSound>;

fn playback(world: &Rc<World>, pictures: Vec<u64>, sound: Vec<(u64, u64)>, duration: u64) -> Fake {
    let info = ClipInfo {
        width: 2,
        height: 2,
        duration: MS * duration as u32,
        has_audio: !sound.is_empty(),
    };
    let file = FakeFile { world: world.clone(), pictures, sound, next: (0, 0), decode_time: Duration::ZERO };
    let w = world.clone();
    Playback::new(
        file,
        info,
        Box::new(move || {
            w.opened.set(w.opened.get() + 1);
            if w.failing.get() > 0 {
                w.failing.set(w.failing.get() - 1);
                return None;
            }
            Some(FakeSound(w.clone(), w.opened.get()))
        }),
    )
}

/// A picture that came up, and the clip's and the world's time then, in ms.
#[derive(Debug, Clone, Copy)]
struct Seen {
    picture: u32,
    at: i64,
    real: i64,
}

/// Play until the end, something to wait for, or `until` in the world's time.
fn run<F: Source>(p: &mut Playback<F, FakeSound>, world: &World, until: Duration) -> (Vec<Seen>, Next) {
    let mut seen = Vec::new();
    for _ in 0..1_000_000 {
        let next = p.step(world.instant()).unwrap();
        if let Some(f) = p.due.take() {
            let (at, real) = (p.position(world.instant()), world.now.get());
            seen.push(Seen { picture: f.width, at: at.as_millis() as i64, real: real.as_millis() as i64 });
        }
        match next {
            Next::Again => {}
            Next::After(d) => world.pass(d),
            Next::Idle | Next::Ended => return (seen, next),
        }
        if world.now.get() >= until {
            return (seen, next);
        }
    }
    panic!("busy loop at {:?}", world.now.get());
}

fn film(seconds: u64) -> (Vec<u64>, Vec<(u64, u64)>) {
    ((0..seconds * 30).map(|i| i * 100 / 3).collect(), (0..seconds * 50).map(|i| (i * 20, 20)).collect())
}

fn on_time(seen: &[Seen], pictures: &[u64]) {
    for s in seen {
        let want = pictures[s.picture as usize] as i64;
        assert!((0..=3).contains(&(s.at - want)), "picture {} for {want} ms shown at {}", s.picture, s.at);
    }
}

#[test]
fn pictures_follow_the_sound() {
    let world = World::new();
    let (pictures, sound) = film(10);
    let mut p = playback(&world, pictures.clone(), sound, 10_000);
    let (seen, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!(next, Next::Ended);
    assert_eq!(seen.len(), pictures.len(), "every picture once");
    on_time(&seen, &pictures);
    assert_eq!(world.heard.borrow().len(), 480_000, "all of the sound");
    assert!((10_000..10_100).contains(&world.now.get().as_millis()), "{:?}", world.now.get());
}

#[test]
fn uneven_pictures_without_sound_follow_the_wall_clock() {
    let world = World::new();
    let pictures = vec![0, 50, 500, 520, 4000, 4016];
    let mut p = playback(&world, pictures.clone(), Vec::new(), 4100);
    let (seen, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!((next, world.opened.get()), (Next::Ended, 0), "no output is opened");
    assert_eq!(seen.len(), 6);
    on_time(&seen, &pictures);
    assert!((4095..4110).contains(&world.now.get().as_millis()));
}

#[test]
fn gaps_in_the_sound_are_silence_and_overlaps_are_cut() {
    let world = World::new();
    let (pictures, _) = film(2);
    // Starts late, jumps ahead, then repeats 60 ms.
    let sound = vec![(300, 200), (1000, 100), (1040, 400)];
    let mut p = playback(&world, pictures.clone(), sound, 2000);
    let (seen, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!(next, Next::Ended);
    on_time(&seen, &pictures);
    let heard = world.heard.borrow();
    let at = |ms: usize| heard[ms * 48];
    assert_eq!([at(100), at(299), at(301), at(499)], [0.0, 0.0, 0.5, 0.5]);
    assert_eq!([at(501), at(999), at(1001), at(1439)], [0.0, 0.0, 0.5, 0.5]);
    assert_eq!(heard.len(), 1440 * 48);
}

#[test]
fn either_track_may_be_shorter() {
    // Sound for one second, pictures for three.
    let world = World::new();
    let (pictures, mut sound) = film(3);
    sound.truncate(50);
    let mut p = playback(&world, pictures.clone(), sound, 3000);
    let (seen, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!((next, seen.len()), (Next::Ended, 90));
    on_time(&seen, &pictures);
    // And the other way around.
    let world = World::new();
    let (mut pictures, sound) = film(3);
    pictures.truncate(30);
    let mut p = playback(&world, pictures, sound, 3000);
    let (_, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!(next, Next::Ended);
    assert_eq!(world.heard.borrow().len(), 3 * 48_000);
}

#[test]
fn pausing_stops_and_seeking_while_paused_shows_one_picture() {
    let world = World::new();
    let (pictures, sound) = film(10);
    let mut p = playback(&world, pictures.clone(), sound, 10_000);
    run(&mut p, &world, MS * 1000);
    p.playing = false;
    assert_eq!(run(&mut p, &world, MS * 60_000).1, Next::Idle);
    let paused = p.position(world.instant());
    world.pass(MS * 5000);
    assert_eq!(p.position(world.instant()), paused);

    for to in [7010, 2005] {
        p.seek(MS * to).unwrap();
        let (seen, next) = run(&mut p, &world, MS * 60_000);
        assert_eq!((seen.len(), next), (1, Next::Idle));
        assert_eq!(pictures[seen[0].picture as usize], u64::from(to) * 3 / 100 * 100 / 3);
        assert_eq!(p.position(world.instant()), MS * to);
    }
    p.playing = true;
    let from = world.now.get();
    let (seen, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!(next, Next::Ended);
    on_time(&seen, &pictures);
    assert!(((world.now.get() - from).as_millis() as i64 - 7995).abs() < 60);
}

#[test]
fn a_slow_decoder_stays_in_sync() {
    let world = World::new();
    let (pictures, sound) = film(4);
    let mut p = playback(&world, pictures.clone(), sound, 4000);
    p.reader.decode_time = MS * 50; // 20 pictures a second of 30
    let (seen, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!(next, Next::Ended);
    for s in &seen {
        let late = s.at - pictures[s.picture as usize] as i64;
        assert!((0..=360).contains(&late), "picture {} is {late} ms late", s.picture);
    }
    // It took as long as decoding did, and no sound went missing.
    assert!((6000..7500).contains(&world.now.get().as_millis()), "{:?}", world.now.get());
    assert_eq!(world.heard.borrow().len(), 4 * 48_000);
    // Something was on screen all along.
    assert!(seen.windows(2).all(|w| w[1].real - w[0].real <= 500), "{seen:?}");
}

/// Play a ten-second film to its end after `change` happened at three seconds. Gives the
/// sound that was missing, in ms, having checked that the pictures didn't suffer.
fn sound_lost_by(change: impl FnOnce(&World)) -> (Rc<World>, i64) {
    let world = World::new();
    let (pictures, sound) = film(10);
    let mut p = playback(&world, pictures.clone(), sound, 10_000);
    run(&mut p, &world, MS * 3000);
    change(&world);
    let (seen, next) = run(&mut p, &world, MS * 60_000);
    assert_eq!(next, Next::Ended);
    // Moving to another output shows the picture at the position again.
    let fresh: Vec<_> = seen.windows(2).filter(|w| w[1].picture > w[0].picture).map(|w| w[1]).collect();
    on_time(&fresh, &pictures);
    assert_eq!(seen.last().unwrap().picture as usize, pictures.len() - 1);
    assert!((9_990..10_300).contains(&world.now.get().as_millis()), "{:?}", world.now.get());
    let missing = (480_000 - world.total.get() as i64) / 48;
    (world, missing)
}

#[test]
fn sound_moves_to_the_next_device_when_one_is_unplugged() {
    // The watcher still lists the old one for 300 ms, so the new one is told to move too.
    let (world, missing) = sound_lost_by(|w| w.unplug(MS * 300));
    assert_eq!(world.opened.get(), 2, "the one that works was kept");
    assert!(missing.abs() < 20, "{missing} ms of sound missing");
    // The same, and it is unplugged as well a moment later: silent for two seconds at most.
    let (world, missing) = sound_lost_by(|w| {
        w.unplug(MS * 300);
        w.lost.set(2);
    });
    assert_eq!(world.opened.get(), 3);
    assert!((1900..2150).contains(&missing), "{missing} ms of sound missing");
}

#[test]
fn sound_comes_back_after_outputs_fail_to_open() {
    let (world, missing) = sound_lost_by(|w| {
        w.unplug(Duration::ZERO);
        w.failing.set(1);
    });
    assert_eq!(world.opened.get(), 3);
    assert!((1900..2150).contains(&missing), "{missing} ms of sound missing");
    // With none at all the pictures go on.
    let (world, missing) = sound_lost_by(|w| {
        w.unplug(Duration::ZERO);
        w.failing.set(usize::MAX);
    });
    assert!((4..=6).contains(&world.opened.get()), "{} attempts", world.opened.get());
    assert!((6_900..7_100).contains(&missing), "{missing} ms of sound missing");
}

#[test]
fn sound_follows_a_device_that_should_be_used_instead() {
    // The system default moved: one change, and nothing is lost.
    let (world, missing) = sound_lost_by(|w| w.mismatch_until.set(w.now.get() + MS));
    assert!(world.opened.get() <= 2 && missing.abs() < 20, "{missing} ms, {} opened", world.opened.get());
    // The replacement should move too, forever: keep what works.
    let (world, missing) = sound_lost_by(|w| w.mismatch_until.set(Duration::MAX));
    assert!((4..=6).contains(&world.opened.get()), "{} attempts", world.opened.get());
    assert!(missing.abs() < 20, "{missing} ms of sound missing");
}

#[test]
fn absurd_sound_timestamps_end_the_sound() {
    for at in [u64::from(u32::MAX), 90_000_000] {
        let world = World::new();
        let (pictures, _) = film(2);
        let mut p = playback(&world, pictures.clone(), vec![(0, 500), (at, 20), (at + 20, 20)], 2000);
        let (seen, next) = run(&mut p, &world, MS * 60_000);
        assert_eq!((next, seen.len()), (Next::Ended, pictures.len()));
        on_time(&seen, &pictures);
        assert_eq!(world.total.get(), 500 * 48);
    }
}

#[test]
fn lies_about_the_duration_dont_matter() {
    for (claimed, ends) in [(36_000_000, 10_066), (0, 106), (10, 106)] {
        let world = World::new();
        let mut p = playback(&world, vec![0, 33, 66], Vec::new(), claimed);
        let (_, next) = run(&mut p, &world, MS * 60_000);
        assert_eq!(next, Next::Ended);
        let took = world.now.get().as_millis() as i64;
        assert!((took - ends).abs() <= 5, "{took} ms with {claimed} claimed");
    }
}

// ------------------------------------------------------------------ the real thing

#[path = "../../../video/src/avi_fixture.rs"]
mod avi_fixture;

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(MS * 2);
    }
}

/// A real file against the made-up clock: every picture comes up, however busy the PC is.
#[test]
#[cfg(windows)]
fn shows_every_picture_of_a_real_file() {
    for sound in [false, true] {
        let path = std::env::temp_dir().join(format!("call-app-player-{}-all-{sound}.avi", std::process::id()));
        std::fs::write(&path, avi_fixture::avi(64, 48, 20, &[[200, 30, 30]; 20], sound)).unwrap();
        let world = World::new();
        let reader = ClipReader::open(&path, MAX_SIDE).unwrap();
        let (info, w) = (reader.info(), world.clone());
        assert_eq!((info.has_audio, info.duration), (sound, MS * 1000));
        let mut p = Playback::new(reader, info, Box::new(move || Some(FakeSound(w.clone(), 1))));
        let (seen, next) = run(&mut p, &world, MS * 60_000);
        assert_eq!((seen.len(), next), (20, Next::Ended));
        for (n, s) in seen.iter().enumerate() {
            assert!((0..=3).contains(&(s.at - n as i64 * 50)), "picture {n} shown at {} ms", s.at);
        }
        drop(p);
        std::fs::remove_file(&path).unwrap();
    }
}

/// With the real clock and output. Pictures that are late get skipped, so how many show
/// depends on the PC.
#[test]
#[cfg(windows)]
fn plays_a_real_file() {
    for sound in [false, true] {
        let path = std::env::temp_dir().join(format!("call-app-player-{}-{sound}.avi", std::process::id()));
        std::fs::write(&path, avi_fixture::avi(64, 48, 20, &[[200, 30, 30]; 20], sound)).unwrap();
        let ctx = egui::Context::default();
        let p = ClipPlayer::open(&ctx, &path, None);
        p.set_volume(0.0);
        let mut frames = 0;
        wait_for("the end", || {
            frames += p.take_frame().is_some_and(|f| (f.width, f.height) == (64, 48)) as usize;
            assert_eq!(p.error(), None);
            p.ended()
        });
        assert!(frames > 0, "no pictures");
        assert!(!p.is_playing());
        assert_eq!((p.position(), p.duration()), (MS * 1000, MS * 1000));

        // Scrubbing while stopped, then again from the start.
        p.take_frame();
        p.seek(MS * 500);
        assert_eq!((p.ended(), p.position()), (false, MS * 500));
        wait_for("the picture there", || p.take_frame().is_some());
        assert_eq!(p.position(), MS * 500);
        p.seek(MS * 1000);
        p.set_playing(true);
        wait_for("the end again", || p.ended());
        p.set_playing(true);
        assert!(p.position() < MS * 1000, "starts over");
        wait_for("replaying", || p.position() > MS * 100);

        // Closing lets go of the file.
        let shared = Arc::downgrade(&p.shared);
        drop(p);
        wait_for("the thread to end", || shared.strong_count() == 0);
        std::fs::remove_file(&path).unwrap();
    }
}

#[test]
fn a_bad_file_is_an_error_not_a_panic() {
    let path = std::env::temp_dir().join(format!("call-app-player-{}-bad.mp4", std::process::id()));
    std::fs::write(&path, b"not a video at all").unwrap();
    let p = ClipPlayer::open(&egui::Context::default(), &path, None);
    wait_for("an error", || p.error().is_some());
    assert!(!p.is_playing());
    p.set_playing(true);
    assert!(!p.is_playing());
    drop(p);
    std::fs::remove_file(&path).unwrap();
}
