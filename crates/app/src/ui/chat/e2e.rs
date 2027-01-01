//! Whole apps chatting with each other: real windows (without a screen), real services with
//! their files in a temporary directory, real connections over loopback, real pictures and
//! videos, and files of other kinds. Everything is done as a person would: by clicking, typing and dropping files.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use call_net::Node;
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, Rect, TexturesDelta, Vec2, accesskit};
use tokio::runtime::Runtime;

use super::{fixtures, text};
use crate::attach::ImageState;
use crate::call::{Phase, Shared};
use crate::call_log::CallLogConfig;
use crate::chat::{AttachmentView, Conversation, ConversationId, Delivery, FileState, Message, MessageBody};
use crate::config::{Config, ConfigStore, Contact, ThemeMode};
use crate::ui::kit;
use crate::ui::layout_tests::{Rig, collect_texts};

const PATIENCE: Duration = Duration::from_secs(20);

/// Someone with the app open.
pub struct Person {
    pub name: &'static str,
    pub rig: Rig,
    /// The window, and how many pixels a point has.
    pub size: Vec2,
    pub scale: f32,
    /// Changes to textures nobody has drawn yet.
    pub textures: TexturesDelta,
    /// Every line of text on screen, and everything a screen reader would find there.
    texts: Vec<String>,
    nodes: Vec<(String, Rect)>,
    node: Node,
    dir: PathBuf,
}

impl Person {
    pub fn frame(&mut self, events: Vec<Event>) {
        let mut out = self.rig.pass(self.size, self.scale, events);
        self.textures.append(std::mem::take(&mut out.textures_delta));
        let mut texts = Vec::new();
        for s in &out.shapes {
            collect_texts(&s.shape, s.clip_rect, &mut texts);
        }
        self.texts = texts.into_iter().filter(|(_, r, clip)| clip.intersects(*r)).map(|(t, ..)| t).collect();
        let Some(tree) = out.platform_output.accesskit_update else { return };
        self.nodes = tree
            .nodes
            .iter()
            .filter_map(|(_, n)| {
                let b = n.bounds()?;
                let r = Rect::from_min_max(Pos2::new(b.x0 as f32, b.y0 as f32), Pos2::new(b.x1 as f32, b.y1 as f32));
                let clickable = n.supports_action(accesskit::Action::Click) || n.role() == accesskit::Role::TextInput;
                let name = [n.label(), n.value(), n.placeholder()].into_iter().flatten().find(|s| !s.is_empty())?;
                clickable.then(|| (name.to_string(), r))
            })
            .collect();
        self.nodes.sort_by(|(_, a), (_, b)| (a.top(), a.left()).partial_cmp(&(b.top(), b.left())).unwrap());
    }

    fn frames(&mut self, n: usize) {
        for _ in 0..n {
            self.frame(vec![]);
        }
    }

    fn shows(&self, line: &str) -> bool {
        self.texts.iter().any(|t| t == line)
    }

    /// Where the button or message called `label` is, or the last one with that in its name.
    fn find(&self, label: &str) -> Pos2 {
        let exact = self.nodes.iter().find(|(l, _)| l == label);
        let found = exact.or_else(|| self.nodes.iter().rev().find(|(l, _)| l.contains(label)));
        let Some((_, r)) = found else { panic!("{} has no {label:?}: {:?}", self.name, self.nodes) };
        r.center()
    }

    fn press(&mut self, label: &str, button: PointerButton) {
        self.frames(2);
        let pos = self.find(label);
        let modifiers = Modifiers::NONE;
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![Event::PointerButton { pos, button, pressed: true, modifiers }]);
        self.frame(vec![Event::PointerButton { pos, button, pressed: false, modifiers }]);
        self.frames(2);
    }

    fn click(&mut self, label: &str) {
        self.press(label, PointerButton::Primary);
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        for pressed in [true, false] {
            self.frame(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }]);
        }
        self.frames(2);
    }

    fn write(&mut self, line: &str) {
        self.frame(vec![Event::Text(line.into())]);
    }

    /// Write a message and send it.
    fn say(&mut self, line: &str) {
        self.frames(2);
        self.write(line);
        self.key(Key::Enter, Modifiers::NONE);
    }

    fn drop_files(&mut self, files: &[PathBuf]) {
        self.rig.dropped = files.iter().map(|f| Arc::new(Dropped(f.clone())) as egui::DroppedFileHandle).collect();
        self.frames(2);
    }

    fn conversation(&self, title: &str) -> Option<Arc<Conversation>> {
        self.rig.app.shared.chat.snapshot().conversations.iter().find(|c| c.title == title).cloned()
    }

    /// The last message reading `line` in the conversation called `title`.
    fn message(&self, title: &str, line: &str) -> Option<Arc<Message>> {
        let reads = |m: &&Arc<Message>| matches!(&m.body, MessageBody::User { text, .. } if text == line);
        self.conversation(title)?.messages.iter().rev().find(reads).cloned()
    }

    /// Every line of a conversation, as it's kept.
    fn history(&self, title: &str) -> Vec<String> {
        let line = |m: &Arc<Message>| match &m.body {
            MessageBody::User { text, attachments, .. } => format!("{text} [{}]", attachments.len()),
            MessageBody::System(line) => line.clone(),
        };
        self.conversation(title).map_or(Vec::new(), |c| c.messages.iter().map(line).collect())
    }

    /// The sizes of a message's pictures once all are here and decoded.
    fn pictures(&mut self, title: &str, line: &str) -> Option<Vec<(egui::TextureId, Vec2)>> {
        let msg = self.message(title, line)?;
        let MessageBody::User { attachments, .. } = &msg.body else { return None };
        attachments.iter().map(|a| self.picture(a, super::media::BUBBLE_TEX)).collect()
    }

    /// The texture and size a picture is drawn with at most `side` large, once it's decoded.
    fn picture(&mut self, a: &AttachmentView, side: u32) -> Option<(egui::TextureId, Vec2)> {
        let FileState::Ready(path) = &a.state else { return None };
        let ctx = self.rig.ctx.clone();
        match self.rig.app.chat.images.file(&ctx, &super::media::hex(&a.meta.hash), path, side) {
            ImageState::Ready { texture, size } => Some((texture, size)),
            ImageState::Loading => None,
            ImageState::Failed => panic!("{} can't show {}", self.name, a.meta.name),
        }
    }

    fn close(&self) {
        // Opening the same data again before it is all saved would miss the rest.
        let closed = self.rig.app.shared.chat.shutdown(Duration::from_secs(60));
        assert!(closed || std::thread::panicking(), "still closing");
    }
}

impl Drop for Person {
    fn drop(&mut self) {
        self.textures.clear();
    }
}

#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

pub struct World {
    pub people: Vec<Person>,
    /// Files to send.
    files: PathBuf,
    dir: PathBuf,
    rt: Runtime,
}

impl World {
    /// Everybody has everybody as a contact.
    pub fn new(names: &[&'static str], theme: ThemeMode) -> Self {
        static WORLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = WORLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("call-app-e2e-{}-{n}", std::process::id()));
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
        let nodes: Vec<(Node, String)> = rt.block_on(async {
            let mut nodes = Vec::new();
            for _ in names {
                let node = Node::bind_local(None).await.unwrap();
                let ticket = node.ticket().await.unwrap();
                nodes.push((node, ticket));
            }
            nodes
        });
        let mut people = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let others = || names.iter().zip(&nodes).filter(move |(n, _)| *n != name);
            let home = dir.join(name);
            std::fs::create_dir_all(home.join("chat")).unwrap();
            // Without a lookup service, people only find each other by ticket: one from an
            // earlier day, as far as the chat knows.
            let known: Vec<_> =
                others().map(|(_, (n, ticket))| serde_json::json!({ "id": n.id(), "ticket": ticket })).collect();
            let state = serde_json::json!({ "people": known }).to_string();
            std::fs::write(home.join("chat/state.json"), state).unwrap();
            let config = Config {
                display_name: (*name).into(),
                contacts: others().map(|(n, (node, _))| Contact { name: (*n).into(), id: node.id() }).collect(),
                close_to_tray: false,
                reduce_motion: true,
                theme,
                ..Default::default()
            };
            people.push(open(&rt, name, home, nodes[i].clone(), config));
        }
        Self { people, files, dir, rt }
    }

    /// Everyone's windows go on until `done` has something to say.
    pub fn until<T>(&mut self, what: &str, mut done: impl FnMut(&mut [Person]) -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            self.people.iter_mut().for_each(|p| p.frame(vec![]));
            if let Some(t) = done(&mut self.people) {
                return t;
            }
            if start.elapsed() > PATIENCE {
                for p in &self.people {
                    eprintln!("{} sees {:?}\nwith {:?}", p.name, p.texts, p.nodes);
                    for c in &p.rig.app.shared.chat.snapshot().conversations {
                        eprintln!("{}: {:?}", c.title, p.history(&c.title));
                    }
                }
                panic!("never happened: {what}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait(&mut self, what: &str, done: impl Fn(&[Person]) -> bool) {
        self.until(what, |p| done(p).then_some(()));
    }

    /// Close someone's app.
    fn close(&mut self, who: usize) -> (&'static str, PathBuf, Node, Config) {
        let p = self.people.remove(who);
        p.close();
        let config = p.rig.app.shared.config().clone();
        (p.name, p.dir.clone(), p.node.clone(), config)
    }

    /// Open it again, with what it left on disk.
    fn reopen(&mut self, who: usize, (name, dir, node, config): (&'static str, PathBuf, Node, Config)) {
        let ticket = self.rt.block_on(node.ticket()).unwrap();
        self.people.insert(who, open(&self.rt, name, dir, (node, ticket), config));
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for p in &self.people {
            p.close();
            self.rt.block_on(p.node.shutdown());
        }
        self.people.clear();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open(rt: &Runtime, name: &'static str, dir: PathBuf, (node, ticket): (Node, String), config: Config) -> Person {
    let log = CallLogConfig { dir: dir.join("logs"), profile: None, force_disabled: true };
    // Without `with_sounds`: nobody should hear this.
    let shared = Shared::new(config, ConfigStore::at(dir.join("config.toml")), log, Arc::new(|| {}))
        .with_chat(rt.handle(), dir.join("chat"));
    {
        let mut s = shared.state();
        s.phase = Phase::Idle;
        s.my_id = Some(node.id());
        s.ticket = Some(ticket);
    }
    shared.chat.set_node(Some(node.clone()));
    let rig = Rig::with(shared, rt.handle());
    rig.ctx.enable_accesskit();
    Person {
        name,
        rig,
        size: kit::WINDOW_SIZE,
        scale: 1.0,
        textures: Default::default(),
        texts: vec![],
        nodes: vec![],
        node,
        dir,
    }
}

const ANA: usize = 0;
const BO: usize = 1;
const CLEO: usize = 2;

/// How large the files are, and how long the video.
pub struct Files {
    pub photo: u32,
    pub video: (u32, u32, u32),
}

/// Three people get to know the chat. `look` is called at the moments worth a picture.
pub fn story(w: &mut World, files: &Files, look: &mut dyn FnMut(&mut Person, &str)) {
    // Ana starts a chat with Bo, whose app is at home.
    let first = "Are you coming on Saturday?";
    let ana = &mut w.people[ANA];
    ana.frames(2);
    ana.key(Key::T, Modifiers::COMMAND);
    ana.click("New chat");
    ana.click("Bo");
    ana.say(first);
    w.wait("Bo hears of it", |p| p[BO].shows("1 unread message — call-app"));
    w.wait("Ana's tick", |p| p[ANA].message("Bo", first).is_some_and(|m| m.delivery == Delivery::Delivered));
    let bo = &mut w.people[BO];
    bo.click("Chats");
    bo.click("Chat with Ana, online, 1 unread: Are you coming");
    w.wait("it's read", |p| p[BO].shows(first) && p[BO].rig.app.shared.chat.snapshot().unread() == 0);

    // Bo replies to it.
    let bo = &mut w.people[BO];
    bo.press(&format!(": {first}"), PointerButton::Secondary);
    bo.click("Reply");
    bo.say("Count me in");
    w.wait("the reply and its quote", |p| {
        // The message itself, and the same words quoted.
        p[ANA].shows("Count me in") && p[ANA].texts.iter().filter(|t| *t == first).count() == 2
    });
    let reply = w.people[ANA].message("Bo", "Count me in").unwrap();
    let MessageBody::User { reply_to: Some(quote), .. } = &reply.body else { panic!("{reply:?}") };
    assert_eq!(quote.id, w.people[ANA].message("Bo", first).unwrap().id);

    // Ana drops pictures on the chat: a PNG, a photo from a phone and an animation.
    let s = files.photo;
    let (wide, upright) = (fixtures::photo(1, 3 * s, 2 * s), fixtures::photo(4, 3 * s, 4 * s));
    let paths = ["lake.png", "phone.jpg", "ball.gif"].map(|n| w.files.join(n));
    fixtures::png(&paths[0], &wide);
    fixtures::phone_jpeg(&paths[1], &upright);
    fixtures::gif(&paths[2], 240, 180);
    let ana = &mut w.people[ANA];
    ana.drop_files(&paths);
    assert_eq!(ana.rig.app.draft_mut().unwrap().files, paths);
    ana.say("From last year");
    let sizes = [(3 * s, 2 * s), (3 * s, 4 * s), (240, 180)].map(|(w, h)| Vec2::new(w as f32, h as f32));
    let shown = w.until("the pictures, on both sides", |p| {
        let theirs = p[BO].pictures("Ana", "From last year")?;
        p[ANA].pictures("Bo", "From last year")?;
        Some(theirs)
    });
    assert_eq!(shown.iter().map(|p| p.1).collect::<Vec<_>>(), sizes, "upright, in their real size");
    let got = w.people[BO].message("Ana", "From last year").unwrap();
    let MessageBody::User { attachments, .. } = &got.body else { unreachable!() };
    for (a, path) in attachments.iter().zip(&paths) {
        let FileState::Ready(copy) = &a.state else { unreachable!() };
        assert_eq!(std::fs::read(copy).unwrap(), std::fs::read(path).unwrap(), "{}", a.meta.name);
        assert!(!a.meta.thumb.is_empty());
    }
    look(&mut w.people[BO], "pictures");
    // The animation goes on by itself.
    let gif = shown[2].0;
    let mut steps = 0;
    w.until("the GIF moves", |p| {
        steps += usize::from(p[BO].textures.set.remove(&gif).is_some());
        (steps >= 3).then_some(())
    });
    let bo = &mut w.people[BO];
    bo.click("Open photo");
    w.people[BO].frames(3);
    w.until("the viewer", |p| p[BO].texts.iter().any(|t| t.starts_with("1 of 3")).then_some(()));
    w.people[BO].key(Key::ArrowRight, Modifiers::NONE);
    w.until("the phone's photo", |p| {
        p[BO].picture(&attachments[1], super::viewer::VIEWER_TEX)
    });
    look(&mut w.people[BO], "phone-photo");
    w.people[BO].key(Key::Escape, Modifiers::NONE);

    // Bo answers with a video, and Ana watches it.
    let (vw, vh, secs) = files.video;
    let clip = fixtures::video(&w.files, vw, vh, secs);
    w.people[BO].drop_files(&[clip]);
    w.people[BO].say("And this one");
    let ready = |m: &Arc<Message>| matches!(&m.body, MessageBody::User { attachments, .. } if attachments.iter().all(|a| matches!(a.state, FileState::Ready(_))));
    w.wait("the video is here", |p| p[ANA].message("Bo", "And this one").is_some_and(|m| ready(&m)));
    w.people[ANA].frames(3);
    look(&mut w.people[ANA], "video-poster");
    w.people[ANA].click("Open video");
    let at = w.until("it plays", |p| {
        let viewer = &p[ANA].rig.app.chat.viewer;
        let (at, size, _) = viewer.playing()?;
        assert_eq!(size, Vec2::new(vw as f32, vh as f32));
        (at > Duration::from_millis(300)).then_some(at)
    });
    look(&mut w.people[ANA], "video-playing");
    w.wait("it goes on", |p| p[ANA].rig.app.chat.viewer.playing().is_some_and(|(now, ..)| now > at));
    w.people[ANA].key(Key::Space, Modifiers::NONE);
    assert!(w.people[ANA].rig.app.chat.viewer.playing().is_some_and(|(.., going)| !going), "Space pauses");
    w.people[ANA].key(Key::Escape, Modifiers::NONE);
    assert!(w.people[ANA].rig.app.chat.viewer.playing().is_none());

    // Files of other kinds: a document next to a photo, a name without an extension, and a
    // video that is broken.
    let bytes = |n: usize, seed: usize| (0..n).map(|i| (i * i / 7 + i * seed) as u8).collect::<Vec<u8>>();
    let sent = [
        ("Cabin booking.pdf", [b"%PDF-1.7\n".as_slice(), &bytes(300_000, 3)].concat()),
        ("lake again.png", std::fs::read(&paths[0]).unwrap()),
        (".gitignore", bytes(5_000, 5)),
        ("broken.mp4", b"\0\0\0\x18ftypisom nothing to see".to_vec()),
    ];
    let paths = sent.each_ref().map(|(name, _)| w.files.join(name));
    for (path, (_, bytes)) in paths.iter().zip(&sent) {
        std::fs::write(path, bytes).unwrap();
    }
    w.people[BO].drop_files(&paths);
    assert!(w.people[BO].shows("Cabin booking.pdf") && w.people[BO].shows("293 KB"), "{:?}", w.people[BO].texts);
    look(&mut w.people[BO], "files-chips");
    w.people[BO].say("");
    w.wait("the files, on both sides", |p| {
        [(ANA, "Bo"), (BO, "Ana")].iter().all(|&(i, title)| {
            let last = p[i].conversation(title).and_then(|c| c.messages.last().cloned());
            last.is_some_and(|m| text::attachments(&m).len() == 4 && ready(&m))
        })
    });
    w.people[ANA].frames(3);
    let got = w.people[ANA].conversation("Bo").unwrap().messages.last().unwrap().clone();
    use call_proto::chat::AttachmentKind::{File, Image};
    for (a, ((name, bytes), kind)) in text::attachments(&got).iter().zip(sent.iter().zip([File, Image, File, File])) {
        let FileState::Ready(copy) = &a.state else { unreachable!() };
        assert_eq!((a.meta.name.as_str(), a.meta.kind), (*name, kind));
        assert!(std::fs::read(copy).unwrap() == *bytes, "{name} changed on the way");
    }
    let ana = &mut w.people[ANA];
    for label in ["Save Cabin booking.pdf, 293 KB", "Save .gitignore, 5 KB", "Save broken.mp4, 1 KB"] {
        ana.find(label);
    }
    look(ana, "files");
    // The viewer passes over them: three pictures, the video and the last photo.
    ana.click("Open photo");
    ana.frames(2);
    assert!(ana.texts.iter().any(|t| t.contains(" of 5 · ")), "{:?}", ana.texts);
    ana.key(Key::Escape, Modifiers::NONE);

    // A group of three.
    let ana = &mut w.people[ANA];
    ana.click("All chats (Esc)");
    ana.click("New group");
    ana.click("Group name");
    ana.write("Board games");
    ana.click("Bo");
    ana.click("Cleo");
    ana.click("Create");
    ana.say("Friday at 8?");
    w.wait("both are told", |p| {
        // Being added counts as news too.
        [BO, CLEO].iter().all(|&i| p[i].conversation("Board games").is_some_and(|c| c.unread == 2))
            && p[ANA].message("Board games", "Friday at 8?").is_some_and(|m| m.delivery == Delivery::Delivered)
    });
    let cleo = &mut w.people[CLEO];
    cleo.click("Chats");
    cleo.click("Chat with Board games");
    cleo.say("In!");
    let bo = &mut w.people[BO];
    bo.click("All chats (Esc)");
    bo.click("Chat with Board games");
    w.wait("everyone reads it", |p| p.iter().all(|p| p.shows("In!")));
    look(&mut w.people[BO], "group");

    // Cleo leaves, and is brought back.
    let cleo = &mut w.people[CLEO];
    cleo.click("Board games, 3 people");
    cleo.click("Leave group");
    cleo.click("Leave group");
    w.wait("Cleo is out", |p| {
        p[CLEO].conversation("Board games").is_some_and(|c| c.left)
            && [ANA, BO].iter().all(|&i| p[i].conversation("Board games").is_some_and(|c| c.members.len() == 1))
    });
    w.people[CLEO].frames(2);
    assert!(w.people[CLEO].shows("You're not in this group anymore. Its messages stay here."));
    let ana = &mut w.people[ANA];
    ana.click("Board games, 2 people");
    ana.click("Add people");
    ana.click("Cleo");
    ana.click("Add");
    ana.key(Key::Escape, Modifiers::NONE);
    w.wait("Cleo is back", |p| p[CLEO].conversation("Board games").is_some_and(|c| !c.left && c.members.len() == 2));
    w.people[CLEO].say("Missed me?");
    w.wait("and heard", |p| p[ANA].shows("Missed me?") && p[BO].shows("Missed me?"));

    // While Cleo's app is closed, only Bo gets what Ana writes.
    let before = w.people[CLEO].history("Board games");
    let closed = w.close(CLEO);
    w.people[ANA].frames(1);
    w.people[ANA].say("Bring the dice");
    w.wait("half the ticks", |p| {
        let m = p[ANA].message("Board games", "Bring the dice");
        m.is_some_and(|m| m.delivery == Delivery::Partial { delivered: 1, total: 2 })
    });
    w.reopen(CLEO, closed);
    w.wait("the history is still there", |p| p[CLEO].conversation("Board games").is_some());
    assert!(w.people[CLEO].history("Board games").starts_with(&before), "{before:?}");
    w.wait("and what was missed comes", |p| {
        p[CLEO].message("Board games", "Bring the dice").is_some()
            && p[ANA].message("Board games", "Bring the dice").is_some_and(|m| m.delivery == Delivery::Delivered)
    });
    let c = w.people[CLEO].conversation("Board games").unwrap();
    assert!(matches!(c.id, ConversationId::Group(_)) && c.unread == 1, "{c:?}");
    w.people[CLEO].click("Chats");
    look(&mut w.people[CLEO], "list");
    assert!(text::preview(&c).0.contains("Bring the dice"));
}

#[test]
fn three_people_chat_for_real() {
    let mut w = World::new(&["Ana", "Bo", "Cleo"], ThemeMode::Light);
    story(&mut w, &Files { photo: 100, video: (160, 120, 2) }, &mut |_, _| {});
}
