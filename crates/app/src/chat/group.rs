//! Group state and how concurrent edits merge. Pure: no I/O.
//!
//! Every member holds the group's full state; the highest [`Version`] wins everywhere, so
//! all devices converge. What an edit loses in a race is not lost for good: whoever made
//! it notices that the winner doesn't know about it and makes the edit again on top.
//!
//! Most of all, nobody who left may be pulled back in by a rename made at the same time.
//! So leaving skips ahead to the next multiple of [`LEAVE_STEP`], which outranks anything
//! made without knowing about it, other than someone else leaving too.
//!
//! Only people in the group as we know it may change it. Someone who was just added gets
//! heard once a member we know tells us about them.

use std::collections::{BTreeMap, BTreeSet};

use call_proto::chat::{GroupInfo, GroupMember, MAX_GROUP_MEMBERS, MAX_GROUP_REVISION};
use serde::{Deserialize, Serialize};

use super::logic::and_list;

/// Most of our own edits remembered for redoing.
const MAX_EDITS: usize = 16;
/// Revisions reserved between one person leaving and the next.
const LEAVE_STEP: u64 = 1 << 16;
/// Revisions run out at [`MAX_GROUP_REVISION`], and then nobody could change the group any
/// more. So no message may move one by more than this (65,536 people leaving), which takes
/// over a billion messages to get there.
const MAX_JUMP: u64 = 1 << 32;
/// Nor may a group new to us start out further than this.
const MAX_FIRST: u64 = MAX_GROUP_REVISION / 2;

/// Orders a group's states: by revision, then by who made it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Version {
    pub revision: u64,
    pub editor: String,
}

impl Version {
    pub fn of(info: &GroupInfo) -> Self {
        Self { revision: info.revision, editor: info.editor.clone() }
    }

    /// Grows by one each time someone leaves.
    fn departures(&self) -> u64 {
        self.revision / LEAVE_STEP
    }
}

/// What is kept of a group that we left and then deleted. Someone who was away meanwhile
/// may still send its old state, which must not pass for an invitation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Departed {
    pub id: [u8; 16],
    version: Version,
    /// Who was in it after us.
    members: Vec<String>,
}

impl Departed {
    /// Whether `info`, which has us in it, was made by someone who knew that we left.
    pub fn is_invitation(&self, info: &GroupInfo) -> bool {
        let new = Version::of(info);
        // Others may have left without knowing of us, which outranks our leaving. But then
        // more people are gone than have left since we did.
        let gone = self.members.iter().filter(|m| !has(info, m)).count() as u64;
        new > self.version
            && gone <= new.departures().saturating_sub(self.version.departures())
    }

    /// `info` from `peer` outranks our leaving without knowing of it, so it put us back in
    /// the others' list: the same state without us. Always the same for the same `info`.
    pub fn leave_again(&self, info: GroupInfo, peer: &str, me: &str) -> Option<GroupInfo> {
        if Version::of(&info) <= self.version || !has(&info, peer) || self.is_invitation(&info) {
            return None;
        }
        let mut group = Group {
            info,
            left: false,
            synced: BTreeMap::new(),
            dropped: BTreeSet::new(),
            edits: Vec::new(),
        };
        group.edit(Edit::Leave, me).then_some(group.info)
    }
}

/// A change we made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Edit {
    Add(Vec<GroupMember>),
    Rename { from: String, to: String },
    Leave,
}

impl Edit {
    /// Make the change if `info` lacks it. `true` if it did.
    fn apply(&self, info: &mut GroupInfo, me: &str) -> bool {
        match self {
            Edit::Add(members) => {
                let before = info.members.len();
                for m in members {
                    if !has(info, &m.id) && info.members.len() < MAX_GROUP_MEMBERS {
                        info.members.push(m.clone());
                    }
                }
                info.members.len() > before
            }
            Edit::Rename { from, to } => {
                let change = info.name == *from && from != to;
                if change {
                    info.name.clone_from(to);
                }
                change
            }
            Edit::Leave => {
                let before = info.members.len();
                info.members.retain(|m| m.id != me);
                info.members.len() < before
            }
        }
    }

    /// The revision that makes this change to one at `revision`.
    fn next(&self, revision: u64) -> u64 {
        match self {
            Edit::Leave => (revision / LEAVE_STEP + 1) * LEAVE_STEP,
            _ => revision + 1,
        }
    }

    /// Forget what someone has knowingly undone since (a person we added left).
    fn still_holds(&mut self, info: &GroupInfo) -> bool {
        match self {
            Edit::Add(members) => {
                members.retain(|m| has(info, &m.id));
                !members.is_empty()
            }
            Edit::Rename { to, .. } => info.name == *to,
            Edit::Leave => true,
        }
    }
}

/// A group as this device knows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub info: GroupInfo,
    /// We are no longer in it.
    pub left: bool,
    /// The latest version each other member is known to have.
    pub synced: BTreeMap<String, Version>,
    /// People a newer version left out without their doing (added in a change that lost
    /// to another). They still think they are in, until they are told.
    #[serde(default)]
    dropped: BTreeSet<String>,
    /// Our edits, with the version each one made.
    edits: Vec<(Version, Edit)>,
}

/// What came of a [`GroupInfo`] someone sent us.
#[derive(Debug, PartialEq)]
pub enum Receipt {
    /// They have no say in this group. Don't answer.
    Refused,
    /// We have exactly this.
    Known,
    /// Ours is newer; they should get it.
    Outdated,
    /// Stored. `old` is what we had while in the group (`None`: we were just added).
    Updated { old: Option<GroupInfo> },
}

pub fn has(info: &GroupInfo, id: &str) -> bool {
    info.members.iter().any(|m| m.id == id)
}

impl Group {
    /// A new group made by us. `members` includes us.
    pub fn create(id: [u8; 16], name: String, members: Vec<GroupMember>, me: &str) -> Self {
        Self {
            info: GroupInfo { id, name, members, revision: 1, editor: me.to_string() },
            left: false,
            synced: BTreeMap::new(),
            dropped: BTreeSet::new(),
            edits: Vec::new(),
        }
    }

    pub fn version(&self) -> Version {
        Version::of(&self.info)
    }

    /// What to remember once this is deleted.
    pub fn departed(&self) -> Departed {
        let members = self.info.members.iter().map(|m| m.id.clone()).collect();
        Departed { id: self.info.id, version: self.version(), members }
    }

    /// `peer` is known to have our current version (or a newer one).
    pub fn is_synced(&self, peer: &str) -> bool {
        self.synced.get(peer).is_some_and(|v| *v >= self.version())
    }

    /// `peer` holds `version`.
    pub fn mark_synced(&mut self, peer: &str, version: Version) {
        let known = self.synced.entry(peer.to_string()).or_insert_with(|| version.clone());
        if *known < version {
            *known = version;
        }
        if self.is_synced(peer) {
            self.dropped.remove(peer);
        }
    }

    /// Whether `peer` should get this state: they are in the group, or think so.
    pub fn concerns(&self, peer: &str) -> bool {
        has(&self.info, peer) || self.dropped.contains(peer)
    }

    /// Everyone else in the group.
    pub fn others<'a>(&'a self, me: &'a str) -> impl Iterator<Item = &'a str> {
        self.info.members.iter().map(|m| m.id.as_str()).filter(move |id| *id != me)
    }

    /// No revision is left for another change.
    pub fn is_exhausted(&self) -> bool {
        self.info.revision > MAX_GROUP_REVISION - LEAVE_STEP
    }

    /// Change the group ourselves. `false` if that changes nothing, or can't.
    pub fn edit(&mut self, edit: Edit, me: &str) -> bool {
        if self.is_exhausted() || !edit.apply(&mut self.info, me) {
            return false;
        }
        self.info.revision = edit.next(self.info.revision);
        self.info.editor = me.to_string();
        self.left = !has(&self.info, me);
        self.edits.push((self.version(), edit));
        if self.edits.len() > MAX_EDITS {
            self.edits.remove(0);
        }
        true
    }

    /// Replace our state with a newer one from `from`, who was known to have `known`, then
    /// make again what it was made without. Returns the old state.
    fn take_over(
        &mut self,
        info: GroupInfo,
        from: &str,
        known: Option<&Version>,
        me: &str,
    ) -> GroupInfo {
        let old = std::mem::replace(&mut self.info, info);
        self.redo(from, known, &old, me);
        self.left = !has(&self.info, me);
        let editor = &self.info.editor;
        self.dropped.extend(old.members.iter().map(|m| &m.id).filter(|id| *id != editor).cloned());
        self.dropped.retain(|id| !has(&self.info, id) && id != me);
        old
    }

    /// Put back what the state just taken over from `from` was made without. `known` is
    /// what `from` was known to have before, `old` what we had.
    fn redo(&mut self, from: &str, known: Option<&Version>, old: &GroupInfo, me: &str) {
        let new = self.version();
        let by_editor = match new.editor.as_str() {
            e if e == from => known,
            e => self.synced.get(e),
        };
        // People only leave by themselves. If more are gone than left, someone got lost.
        let gone = old.members.iter().filter(|m| !has(&self.info, &m.id)).count() as u64;
        let lost = gone > new.departures().saturating_sub(Version::of(old).departures());
        let missing: Vec<Edit> = self
            .edits
            .iter()
            .filter(|(made, edit)| {
                let knew = |v: Option<&Version>| v.is_some_and(|v| v >= made);
                match edit {
                    Edit::Add(_) => lost,
                    // Leaving outranks renames without knowing of them, so after one even
                    // people who knew may have had to drop ours.
                    Edit::Rename { .. } if new.departures() > made.departures() => true,
                    Edit::Rename { .. } | Edit::Leave => !knew(known) || !knew(by_editor),
                }
            })
            .map(|(_, e)| e.clone())
            .collect();
        for e in &missing {
            if !self.is_exhausted() && e.apply(&mut self.info, me) {
                self.info.revision = e.next(self.info.revision);
                self.info.editor = me.to_string();
            }
        }
        let version = self.version();
        if version != new {
            for (made, e) in &mut self.edits {
                if missing.contains(e) {
                    made.clone_from(&version);
                }
            }
        }
        let info = &self.info;
        self.edits.retain_mut(|(_, e)| e.still_holds(info));
    }

    /// We left, and `info` (newer than that) has us in it: whether someone added us again,
    /// rather than not knowing that we left.
    fn added_again(&self, info: &GroupInfo) -> bool {
        let Some((left_at, _)) = self.edits.iter().find(|(_, e)| *e == Edit::Leave) else {
            return true;
        };
        // Only a version by someone who left at the same time outranks our leaving without
        // knowing of it, and then that person is gone too.
        self.info.members.iter().all(|m| has(info, &m.id))
            || self.synced.get(&info.editor).is_some_and(|v| v >= left_at)
    }
}

/// Take in a group state sent by `from`, whose claims are already checked for form.
/// `may_add`: they may add us to groups.
pub fn receive(
    slot: &mut Option<Group>,
    info: GroupInfo,
    from: &str,
    me: &str,
    may_add: bool,
) -> Receipt {
    let version = Version::of(&info);
    let group = match slot {
        Some(g) if has(&g.info, from) => g,
        // They left and told us so before: our answer got lost.
        Some(g)
            if !g.left
                && !has(&info, from)
                && g.synced.get(from).is_some_and(|known| *known >= version) =>
        {
            return Receipt::Known;
        }
        // New to us, or a group we left that lives on with people we don't know.
        Some(Group { left: false, .. }) => return Receipt::Refused,
        slot => {
            if !may_add || !has(&info, from) || !has(&info, me) || version.revision > MAX_FIRST {
                return Receipt::Refused;
            }
            if let Some(g) = slot.as_ref().filter(|g| g.version() >= version) {
                // An old state from before we left: nothing to learn.
                debug_assert!(g.left);
                return Receipt::Refused;
            }
            let mut synced = BTreeMap::new();
            synced.insert(from.to_string(), version);
            *slot = Some(Group { info, left: false, synced, dropped: BTreeSet::new(), edits: Vec::new() });
            return Receipt::Updated { old: None };
        }
    };

    let known = group.synced.get(from).cloned();
    let ours = group.version();
    if version.revision.saturating_sub(ours.revision) > MAX_JUMP {
        return Receipt::Refused;
    }
    let added_again = version > ours && group.left && group.added_again(&info);
    group.mark_synced(from, version.clone());
    if version == ours {
        return Receipt::Known;
    }
    if version < ours {
        return Receipt::Outdated;
    }
    if group.left {
        if !has(&info, me) {
            // Life goes on without us. Thanks for telling.
            return Receipt::Known;
        }
        if !added_again {
            // Leave again, on top of it.
            group.take_over(info, from, known.as_ref(), me);
            return Receipt::Outdated;
        }
        if !may_add {
            return Receipt::Refused;
        }
        let mut synced = BTreeMap::new();
        synced.insert(from.to_string(), version);
        *group = Group { info, left: false, synced, dropped: BTreeSet::new(), edits: Vec::new() };
        return Receipt::Updated { old: None };
    }
    let old = group.take_over(info, from, known.as_ref(), me);
    Receipt::Updated { old: Some(old) }
}

/// The change from `old` to `new` in words, one line each. `name` gives a person's name,
/// or `None` for ourselves.
pub fn describe(
    old: &GroupInfo,
    new: &GroupInfo,
    name: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let subject = |id: &str| name(id).unwrap_or_else(|| "You".into());
    let object = |id: &str| name(id).unwrap_or_else(|| "you".into());
    let editor = subject(&new.editor);
    let mut lines = Vec::new();
    let added: Vec<String> = new
        .members
        .iter()
        .filter(|m| !has(old, &m.id))
        .map(|m| object(&m.id))
        .collect();
    if !added.is_empty() {
        lines.push(format!("{editor} added {}", and_list(&added)));
    }
    for m in old.members.iter().filter(|m| !has(new, &m.id)) {
        lines.push(format!("{} left", subject(&m.id)));
    }
    if old.name != new.name {
        lines.push(format!("{editor} renamed the group to “{}”", new.name));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: &str) -> GroupMember {
        GroupMember { id: id.into(), name: id.to_uppercase(), ticket: None }
    }

    fn add(ids: &[&str]) -> Edit {
        Edit::Add(ids.iter().map(|i| member(i)).collect())
    }

    fn rename(g: &Group, to: &str) -> Edit {
        Edit::Rename { from: g.info.name.clone(), to: to.into() }
    }

    /// People with their copy of one group.
    struct Net(BTreeMap<String, Option<Group>>);

    impl Net {
        fn new(people: &[&str], members: &[&str]) -> Self {
            let mut net = Self(people.iter().map(|p| (p.to_string(), None)).collect());
            let all = members.iter().map(|m| member(m)).collect();
            let g = Group::create([1; 16], "Team".into(), all, members[0]);
            net.0.insert(members[0].into(), Some(g));
            net.settle();
            net
        }

        fn group(&mut self, who: &str) -> &mut Group {
            self.0.get_mut(who).unwrap().as_mut().unwrap()
        }

        fn edit(&mut self, who: &str, edit: Edit) {
            self.group(who).edit(edit, who);
        }

        /// `from` sends its state to `to` if `to` is in it; `to` answers.
        fn send(&mut self, from: &str, to: &str) -> Option<Receipt> {
            let g = self.0[from].as_ref()?;
            if !g.concerns(to) || g.is_synced(to) {
                return None;
            }
            let info = g.info.clone();
            let version = Version::of(&info);
            let r = receive(self.0.get_mut(to).unwrap(), info, from, to, true);
            if matches!(r, Receipt::Known | Receipt::Updated { .. }) {
                self.group(from).mark_synced(to, version);
            }
            Some(r)
        }

        /// Everyone is online and talks until nothing changes.
        fn settle(&mut self) {
            let ids: Vec<String> = self.0.keys().cloned().collect();
            for _ in 0..40 {
                let before = format!("{:?}", self.0);
                for a in &ids {
                    for b in ids.iter().filter(|b| *b != a) {
                        self.send(a, b);
                    }
                }
                if format!("{:?}", self.0) == before {
                    return;
                }
            }
            panic!("the group never settles");
        }

        /// The one state everyone in the group agrees on.
        fn agreed(&self) -> GroupInfo {
            let mut active = self.0.values().flatten().filter(|g| !g.left);
            let first = active.next().expect("somebody is left").info.clone();
            for g in active {
                assert_eq!(g.info, first);
            }
            first
        }

        fn ids(&self) -> Vec<String> {
            let mut ids: Vec<String> = self.agreed().members.into_iter().map(|m| m.id).collect();
            ids.sort();
            ids
        }
    }

    #[test]
    fn a_new_group_reaches_its_members() {
        let net = Net::new(&["a", "b", "c", "x"], &["a", "b", "c"]);
        assert_eq!(net.ids(), ["a", "b", "c"]);
        assert!(net.0["x"].is_none());
    }

    #[test]
    fn concurrent_edits_all_survive() {
        let mut net = Net::new(&["a", "b", "c", "d", "e"], &["a", "b", "c"]);
        net.edit("a", add(&["d"]));
        net.edit("b", add(&["e"]));
        let r = rename(net.group("c"), "Friends");
        net.edit("c", r);
        net.settle();
        assert_eq!(net.ids(), ["a", "b", "c", "d", "e"]);
        assert_eq!(net.agreed().name, "Friends");
    }

    #[test]
    fn leaving_beats_a_rename_made_at_the_same_time() {
        for renames in 1..4 {
            let mut net = Net::new(&["a", "b", "c"], &["a", "b", "c"]);
            net.edit("a", Edit::Leave);
            for i in 0..renames {
                let r = rename(net.group("c"), &format!("Name {i}"));
                net.edit("c", r);
            }
            net.settle();
            assert_eq!(net.ids(), ["b", "c"]);
            assert!(net.group("a").left);
        }
    }

    #[test]
    fn two_people_can_leave_at_once() {
        let mut net = Net::new(&["a", "b", "c"], &["a", "b", "c"]);
        net.edit("a", Edit::Leave);
        net.edit("c", Edit::Leave);
        net.settle();
        assert_eq!(net.ids(), ["b"]);
        assert!(net.group("a").left && net.group("c").left);
    }

    #[test]
    fn an_addition_lost_to_someone_leaving_is_made_again() {
        let mut net = Net::new(&["a", "b", "c", "d"], &["a", "b", "c"]);
        net.edit("a", add(&["d"]));
        net.send("a", "b");
        net.edit("c", Edit::Leave);
        net.send("c", "b");
        // `a` hears of it from `b`, who knew of the addition.
        net.send("b", "a");
        net.settle();
        assert_eq!(net.ids(), ["a", "b", "d"]);
    }

    #[test]
    fn a_rename_lost_to_someone_leaving_is_made_again() {
        let mut net = Net::new(&["a", "b", "c", "d"], &["a", "b", "c"]);
        net.edit("a", add(&["d"]));
        let r = rename(net.group("b"), "Friends");
        net.edit("b", r);
        net.edit("c", Edit::Leave);
        net.send("b", "a");
        net.send("c", "a");
        // `b` hears of it from `a`, who knew of the rename.
        net.send("a", "b");
        net.settle();
        assert_eq!(net.ids(), ["a", "b", "d"]);
        assert_eq!(net.agreed().name, "Friends");
    }

    #[test]
    fn a_rename_can_be_undone_by_someone_else() {
        let mut net = Net::new(&["a", "b", "c"], &["a", "b", "c"]);
        let r = rename(net.group("b"), "Friends");
        net.edit("b", r);
        net.settle();
        let r = rename(net.group("a"), "Team");
        net.edit("a", r);
        net.settle();
        net.edit("c", Edit::Leave);
        net.settle();
        assert_eq!(net.agreed().name, "Team");
    }

    #[test]
    fn someone_whose_addition_was_lost_is_told() {
        let mut net = Net::new(&["a", "b", "c", "d"], &["a", "b", "c"]);
        // `a` adds `d` and is gone for good; only `b` hears of it, and then that `c` left.
        net.edit("a", add(&["d"]));
        net.send("a", "d");
        net.send("a", "b");
        net.0.insert("a".into(), None);
        net.edit("c", Edit::Leave);
        net.send("c", "b");
        assert!(!net.group("d").left);
        net.send("b", "d");
        assert!(net.group("d").left);
    }

    #[test]
    fn being_added_again_works_through_someone_we_never_told() {
        let mut net = Net::new(&["a", "b", "c"], &["a", "b", "c"]);
        net.edit("c", Edit::Leave);
        net.send("c", "b");
        net.send("b", "a");
        net.edit("a", add(&["c"]));
        net.send("a", "c");
        assert!(!net.group("c").left);
        net.settle();
        assert_eq!(net.ids(), ["a", "b", "c"]);
    }

    #[test]
    fn someone_who_left_can_be_added_again() {
        let mut net = Net::new(&["a", "b"], &["a", "b"]);
        net.edit("b", Edit::Leave);
        net.settle();
        assert_eq!(net.ids(), ["a"]);
        net.edit("a", add(&["b"]));
        net.settle();
        assert_eq!(net.ids(), ["a", "b"]);
        assert!(!net.group("b").left);
    }

    #[test]
    fn a_forgotten_group_only_comes_back_by_invitation() {
        // `a` left and forgot the group. What the others may send `a` after that:
        let forgotten = |net: &mut Net| {
            net.edit("a", Edit::Leave);
            net.send("a", "b");
            net.group("a").departed()
        };
        let team = ["a", "b", "c", "d"];
        // The state from before.
        let mut net = Net::new(&team, &team);
        let departed = forgotten(&mut net);
        assert!(!departed.is_invitation(&net.group("c").info));
        // Changed without knowing, up to people leaving at the same time.
        let r = rename(net.group("c"), "Friends");
        net.edit("c", r);
        assert!(!departed.is_invitation(&net.group("c").info));
        net.edit("d", Edit::Leave);
        net.send("d", "c");
        assert!(has(&net.group("c").info, "a"));
        assert!(!departed.is_invitation(&net.group("c").info));
        net.edit("c", add(&["e"]));
        assert!(!departed.is_invitation(&net.group("c").info));
        // That one needs an answer, which outranks it; the state from before doesn't.
        let info = net.group("c").info.clone();
        let answer = departed.leave_again(info.clone(), "c", "a").unwrap();
        assert!(!has(&answer, "a") && Version::of(&answer) > Version::of(&info));
        assert_eq!(departed.leave_again(answer, "c", "a"), None);
        assert_eq!(departed.leave_again(info, "x", "a"), None);
        assert_eq!(departed.leave_again(Net::new(&team, &team).agreed(), "c", "a"), None);
        // Added again by someone who knew, also after others left.
        let mut net = Net::new(&team, &team);
        let departed = forgotten(&mut net);
        net.edit("b", add(&["a"]));
        assert!(departed.is_invitation(&net.group("b").info));
        let mut net = Net::new(&team, &team);
        let departed = forgotten(&mut net);
        net.send("b", "c");
        net.edit("c", Edit::Leave);
        net.send("c", "b");
        net.edit("b", add(&["a"]));
        assert!(departed.is_invitation(&net.group("b").info));
    }

    #[test]
    fn a_person_who_left_is_not_added_back_by_whoever_added_them() {
        let mut net = Net::new(&["a", "b", "c", "d"], &["a", "b", "c"]);
        // `a` adds `d` while `c` is away; `d` leaves and tells `a` and `c`.
        net.edit("a", add(&["d"]));
        net.send("a", "d");
        net.send("a", "b");
        net.edit("d", Edit::Leave);
        net.send("d", "a");
        net.send("b", "c");
        net.send("d", "c");
        // `c`, who never heard of it from `a`, renames and tells `a`.
        let r = rename(net.group("c"), "Three");
        net.edit("c", r);
        net.send("c", "a");
        net.settle();
        assert_eq!(net.ids(), ["a", "b", "c"]);
        assert_eq!(net.agreed().name, "Three");
    }

    #[test]
    fn someone_who_left_is_answered_again() {
        let mut net = Net::new(&["a", "b", "c", "x"], &["a", "b", "c"]);
        net.edit("b", Edit::Leave);
        let left = net.group("b").info.clone();
        assert!(matches!(net.send("b", "a"), Some(Receipt::Updated { .. })));
        let now = net.0["a"].clone();
        let mut say = |info: &GroupInfo, from: &str| {
            let r = receive(net.0.get_mut("a").unwrap(), info.clone(), from, "a", true);
            assert_eq!(net.0["a"], now);
            r
        };
        // The answer was lost, so they say it again.
        assert_eq!(say(&left, "b"), Receipt::Known);
        // Nothing else they say counts any more, nor does it from someone never in it.
        let renamed = GroupInfo { name: "Mine".into(), revision: left.revision + 1, ..left.clone() };
        assert_eq!(say(&renamed, "b"), Receipt::Refused);
        let mut back = left.clone();
        back.members.push(member("b"));
        assert_eq!(say(&back, "b"), Receipt::Refused);
        assert_eq!(say(&left, "x"), Receipt::Refused);
    }

    #[test]
    fn outsiders_cannot_touch_the_group() {
        let mut net = Net::new(&["a", "b", "x"], &["a", "b"]);
        let mut forged = net.agreed();
        forged.members.push(member("x"));
        forged.revision = 99;
        let before = net.group("b").clone();
        let mut slot = Some(before.clone());
        assert_eq!(receive(&mut slot, forged.clone(), "x", "b", true), Receipt::Refused);
        assert_eq!(slot, Some(before));
        // Nor add us to a group they aren't in, or one without us, or against our wishes.
        let mut none = None;
        let without_x = net.agreed();
        assert_eq!(receive(&mut none, without_x, "x", "b", true), Receipt::Refused);
        assert_eq!(receive(&mut none, forged.clone(), "x", "y", true), Receipt::Refused);
        assert_eq!(receive(&mut none, forged.clone(), "x", "b", false), Receipt::Refused);
        assert!(none.is_none());
        // Having left, an outsider can't bring us back without that permission either.
        net.edit("b", Edit::Leave);
        let mut slot = Some(net.group("b").clone());
        assert_eq!(receive(&mut slot, forged, "x", "b", false), Receipt::Refused);
        assert!(slot.unwrap().left);
    }

    #[test]
    fn nobody_can_use_up_the_revisions() {
        let mut net = Net::new(&["a", "b"], &["a", "b"]);
        let jump = |by: u64| {
            let mut info = net.agreed();
            info.revision += by;
            (info.editor, info.name) = ("b".into(), "Frozen".into());
            info
        };
        let (far, near) = (jump(MAX_GROUP_REVISION - 1), jump(MAX_JUMP));
        let mut slot = net.0["a"].clone();
        assert_eq!(receive(&mut slot, far.clone(), "b", "a", true), Receipt::Refused);
        assert_eq!(slot, net.0["a"]);
        assert!(matches!(receive(&mut slot, near, "b", "a", true), Receipt::Updated { .. }));
        assert!(slot.unwrap().edit(Edit::Leave, "a"));
        // Nor for someone who doesn't know the group yet.
        assert_eq!(receive(&mut None, far, "b", "a", true), Receipt::Refused);
        // Should they run out after all, nothing changes that nobody could be told about.
        let g = net.group("a");
        g.info.revision = MAX_GROUP_REVISION - 1;
        let before = g.clone();
        assert!(g.is_exhausted() && !g.edit(Edit::Leave, "a"));
        assert_eq!(*g, before);
    }

    #[test]
    fn a_new_member_is_heard_once_a_known_member_vouches() {
        let mut net = Net::new(&["a", "b", "d"], &["a", "b"]);
        net.edit("a", add(&["d"]));
        net.send("a", "d");
        assert_eq!(net.send("d", "b"), Some(Receipt::Refused));
        net.send("a", "b");
        assert_eq!(net.send("d", "b"), Some(Receipt::Known));
    }

    #[test]
    fn the_size_limit_holds() {
        let mut g = Group::create([1; 16], "Big".into(), vec![member("a")], "a");
        let many: Vec<GroupMember> = (0..50).map(|i| member(&format!("m{i}"))).collect();
        assert!(g.edit(Edit::Add(many), "a"));
        assert_eq!(g.info.members.len(), MAX_GROUP_MEMBERS);
        assert!(!g.edit(add(&["zz"]), "a"));
    }

    #[test]
    fn changes_read_well() {
        let name = |id: &str| (id != "me").then(|| id.to_uppercase());
        let mut g = Group::create([1; 16], "Team".into(), vec![member("me"), member("a")], "me");
        let old = g.info.clone();
        g.edit(add(&["b", "c"]), "me");
        assert_eq!(describe(&old, &g.info, name), ["You added B and C"]);
        let old = g.info.clone();
        let r = rename(&g, "Friends");
        g.edit(r, "a");
        assert_eq!(describe(&old, &g.info, name), ["A renamed the group to “Friends”"]);
        let old = g.info.clone();
        g.edit(Edit::Leave, "me");
        assert_eq!(describe(&old, &g.info, name), ["You left"]);
    }

    /// Random edits and random deliveries: everyone in the group always ends up with the
    /// same state, whoever left stays out, and whoever was added is in.
    #[test]
    fn random_histories_converge() {
        let people = ["a", "b", "c", "d", "e"];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut random = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for round in 0..2000 {
            let mut net = Net::new(&people, &["a", "b", "c", "d"]);
            let (mut left, mut added) = (Vec::new(), false);
            // Several people leaving while others edit can't always be told apart from
            // someone being added again; then they only have to agree.
            let leavers = 1 + round % 2;
            for step in 0..20 {
                let who = people[random(people.len())];
                let active = net.0[who].as_ref().is_some_and(|g| !g.left);
                match random(8) {
                    0 if active => {
                        let r = rename(net.group(who), &format!("{round}-{step}"));
                        net.edit(who, r);
                    }
                    1 if active && !left.contains(&"e") => {
                        net.edit(who, add(&["e"]));
                        added = true;
                    }
                    2 if active && left.len() < leavers => {
                        net.edit(who, Edit::Leave);
                        left.push(who);
                    }
                    _ => {
                        let to = people[random(people.len())];
                        if who != to {
                            net.send(who, to);
                        }
                    }
                }
            }
            net.settle();
            let ids = net.ids();
            if leavers == 1 {
                let in_it = |who: &str| ids.iter().any(|i| i == who);
                assert!(left.iter().all(|l| !in_it(l)), "{left:?} back in round {round}: {ids:?}");
                let stays = added && !left.contains(&"e");
                assert!(!stays || in_it("e"), "e is missing in round {round}: {ids:?}, {left:?}");
            }
        }
    }
}
