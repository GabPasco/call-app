//! The chat's decisions, free of I/O so they can be tested on their own: who may reach
//! us, which of two links survives, what of a peer's message we keep, and when to retry.

use std::time::Duration;

use call_proto::chat::{
    Attachment, AttachmentKind, GroupInfo, GroupMember, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS,
    MAX_CHAT_TEXT_LEN, MAX_GROUP_MEMBERS, MAX_GROUP_NAME_LEN, MAX_REPLY_EXCERPT_LEN,
    MAX_THUMB_LEN, ReplyRef, WireMessage,
};

use crate::attach::{IMAGE_EXTENSIONS, VIDEO_EXTENSIONS};
use crate::call::UiState;
use crate::call::logic::{clean_name, clean_ticket_for, is_valid_peer_id};

/// Attachments up to this size are fetched without asking; larger ones on Download.
pub const AUTO_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;
/// Attachment traffic allowed during a voice call.
pub const CALL_TRANSFER_KBPS: u32 = 300;
/// Our own limit on one dial. Shorter than [`GLARE_WINDOW`].
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Two links that come up within this time were dialed by both sides at once. A longer
/// standing one that gets a rival is dead at the other end: nobody dials over a live link.
pub const GLARE_WINDOW: Duration = Duration::from_secs(30);
/// A peer's timestamps from before this are nonsense (2024-01-01).
const EARLIEST_MS: i64 = 1_704_067_200_000;
/// Longest attachment name kept.
const MAX_FILE_NAME_CHARS: usize = 200;
/// Largest image or video side believed.
const MAX_SIDE: u32 = 32_768;
/// Group revisions above this are refused, so there is always room for another one.
const MAX_REVISION: u64 = u64::MAX / 2;

/// How long to wait before dialing a peer again after `failures` failed tries.
pub fn dial_backoff(failures: u32) -> Duration {
    let secs = 3u64.saturating_mul(3u64.saturating_pow(failures.min(10)));
    Duration::from_secs(secs.min(600))
}

/// What to dial: their ticket when we know one, but every other try the bare id, which
/// finds their current address when the ticket went stale.
pub fn dial_target<'a>(id: &'a str, ticket: Option<&'a str>, failures: u32) -> &'a str {
    match ticket {
        Some(t) if failures.is_multiple_of(2) => t,
        _ => id,
    }
}

/// A second link to a peer came up: whether it replaces the one we have. Both ends reach
/// the same answer, so exactly one link survives.
pub fn prefer_new_link(
    me: &str,
    peer: &str,
    old_dialed_by_us: bool,
    new_dialed_by_us: bool,
    old_age: Duration,
) -> bool {
    if old_dialed_by_us == new_dialed_by_us || old_age > GLARE_WINDOW {
        // The side that dialed (again) has lost the old link.
        return true;
    }
    // Both dialed at once: the smaller id's link stays.
    new_dialed_by_us == (me < peer)
}

/// Whether someone may write to us directly or add us to a group. `wrote` means we
/// wrote to them first.
pub fn may_contact(only_contacts: bool, is_contact: bool, wrote: bool) -> bool {
    !only_contacts || is_contact || wrote
}

/// Attachment traffic limit for the state of the call, as
/// [`call_net::Node::set_chat_transfer_limit`] takes it.
pub fn transfer_limit(s: &UiState) -> Option<u32> {
    let call = s.call.as_ref().filter(|_| s.phase.is_in_call())?;
    let screen = call.sharing.is_some() || call.share_starting || call.watched().is_some();
    Some(if screen { 0 } else { CALL_TRANSFER_KBPS })
}

/// Where a received message goes in time (our clock). `offset_ms` is how far ahead our
/// clock is of its author's. Never later than now, nor before `after_ms`: the author's
/// previous message and the one it replies to.
pub fn place_message(sent_ms: i64, offset_ms: i64, now_ms: i64, after_ms: Option<i64>) -> i64 {
    let sent = sent_ms.saturating_add(offset_ms);
    let at = if sent < EARLIEST_MS { now_ms } else { sent.min(now_ms) };
    at.max(after_ms.unwrap_or(i64::MIN))
}

/// The start of `s`, at most `max` bytes, cut between characters.
pub fn truncate(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max)]
}

/// Split a text that is too long for one message.
pub fn split_text(mut text: &str) -> Vec<String> {
    let mut out = Vec::new();
    while text.len() > MAX_CHAT_TEXT_LEN {
        let head = truncate(text, MAX_CHAT_TEXT_LEN);
        // Prefer a line or word break, unless that wastes most of the message.
        let cut = head
            .rfind('\n')
            .or_else(|| head.rfind(' '))
            .filter(|&i| i > MAX_CHAT_TEXT_LEN / 2)
            .map_or(head.len(), |i| i + 1);
        out.push(text[..cut].trim_end().to_string());
        text = &text[cut..];
    }
    out.push(text.to_string());
    out
}

/// Text without control characters (other than line breaks and tabs) and without the
/// marks that reorder text around them.
fn clean_text(text: &str) -> String {
    text.chars()
        .filter(|&c| match c {
            '\n' | '\t' => true,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}' => false,
            c => !c.is_control(),
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// What we keep of a peer's message, or `None` if it breaks the rules.
pub fn clean_message(m: WireMessage) -> Option<WireMessage> {
    if m.text.len() > MAX_CHAT_TEXT_LEN || m.attachments.len() > MAX_ATTACHMENTS {
        return None;
    }
    let text = clean_text(&m.text);
    let attachments = m
        .attachments
        .into_iter()
        .map(clean_attachment)
        .collect::<Option<Vec<_>>>()?;
    if text.is_empty() && attachments.is_empty() {
        return None;
    }
    let reply_to = m.reply_to.filter(|r| is_valid_peer_id(&r.author)).map(|r| ReplyRef {
        excerpt: truncate(&clean_text(&r.excerpt), MAX_REPLY_EXCERPT_LEN).to_string(),
        ..r
    });
    Some(WireMessage { text, attachments, reply_to, ..m })
}

fn clean_attachment(a: Attachment) -> Option<Attachment> {
    if a.size == 0 || a.size > MAX_ATTACHMENT_BYTES {
        return None;
    }
    let name: String = clean_text(&a.name).chars().take(MAX_FILE_NAME_CHARS).collect();
    Some(Attachment {
        name: name.replace(['\n', '\t'], " "),
        width: a.width.clamp(1, MAX_SIDE),
        height: a.height.clamp(1, MAX_SIDE),
        thumb: if a.thumb.len() > MAX_THUMB_LEN { Vec::new() } else { a.thumb },
        ..a
    })
}

/// A group as a peer describes it, or `None` if it breaks the rules.
pub fn clean_group(g: GroupInfo, allow_local: bool) -> Option<GroupInfo> {
    if g.members.len() > MAX_GROUP_MEMBERS
        || g.revision == 0
        || g.revision > MAX_REVISION
        || !is_valid_peer_id(&g.editor)
    {
        return None;
    }
    let mut members: Vec<GroupMember> = Vec::with_capacity(g.members.len());
    for m in g.members {
        if !is_valid_peer_id(&m.id) || members.iter().any(|o| o.id == m.id) {
            return None;
        }
        members.push(GroupMember {
            name: clean_name(&m.name),
            ticket: clean_ticket_for(&m.id, m.ticket, allow_local),
            id: m.id,
        });
    }
    Some(GroupInfo { name: group_name(&g.name), members, ..g })
}

/// A group name that is safe to show and fits the wire.
pub fn group_name(name: &str) -> String {
    let name = clean_name(name);
    let name = truncate(&name, MAX_GROUP_NAME_LEN).trim_end();
    if name.is_empty() { "Group".into() } else { name.to_string() }
}

/// File extension for an attachment in our storage. The peer's file name only picks one
/// of the image and video types we know; it never reaches the disk.
pub fn file_extension(name: &str, kind: AttachmentKind) -> &'static str {
    let (known, default) = match kind {
        AttachmentKind::Image => (IMAGE_EXTENSIONS, "png"),
        AttachmentKind::Video => (VIDEO_EXTENSIONS, "mp4"),
    };
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    known.iter().find(|k| **k == ext).copied().unwrap_or(default)
}

/// "You", "Ana and Bob", "You, Ana and Bob".
pub fn and_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::call::{CallInfo, Phase};
    use call_proto::chat::ChatTarget;

    /// Real endpoint ids, in ascending order.
    pub const IDS: [&str; 4] = [
        "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29",
        "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394",
        "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
        "ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1",
    ];

    fn message(text: &str) -> WireMessage {
        WireMessage {
            id: [1; 16],
            target: ChatTarget::Direct,
            sent_at_ms: 0,
            text: text.into(),
            attachments: vec![],
            reply_to: None,
        }
    }

    pub fn attachment(kind: AttachmentKind, size: u64) -> Attachment {
        Attachment {
            kind,
            hash: [7; 32],
            size,
            name: "cat.png".into(),
            width: 40,
            height: 30,
            duration_ms: 0,
            thumb: vec![1, 2, 3],
        }
    }

    #[test]
    fn test_ids_are_valid_and_sorted() {
        assert!(IDS.iter().all(|id| is_valid_peer_id(id)));
        assert!(IDS.is_sorted());
    }

    #[test]
    fn backoff_grows_and_stays_bounded() {
        assert_eq!(dial_backoff(0), Duration::from_secs(3));
        assert_eq!(dial_backoff(1), Duration::from_secs(9));
        assert_eq!(dial_backoff(50), Duration::from_secs(600));
        assert_eq!(dial_target("id", Some("ticket"), 0), "ticket");
        assert_eq!(dial_target("id", Some("ticket"), 1), "id");
        assert_eq!(dial_target("id", None, 0), "id");
    }

    #[test]
    fn both_ends_keep_the_same_link() {
        let now = Duration::from_secs(1);
        // `a` < `b` dialed link 1, `b` dialed link 2; they come up in either order.
        for (me, peer) in [("a", "b"), ("b", "a")] {
            let ours_is_1 = me == "a";
            // Link 1 first, then 2: 2 must not replace it.
            assert!(!prefer_new_link(me, peer, ours_is_1, !ours_is_1, now));
            // Link 2 first, then 1: 1 replaces it.
            assert!(prefer_new_link(me, peer, !ours_is_1, ours_is_1, now));
        }
        // Dialed again by the same side, or over a link long thought alive.
        assert!(prefer_new_link("a", "b", false, false, now));
        assert!(prefer_new_link("a", "b", true, false, Duration::from_secs(31)));
    }

    #[test]
    fn strangers_are_kept_out_only_when_asked() {
        assert!(may_contact(false, false, false));
        assert!(!may_contact(true, false, false));
        assert!(may_contact(true, true, false));
        assert!(may_contact(true, false, true));
    }

    #[test]
    fn transfers_yield_to_the_call() {
        let mut s = UiState::default();
        assert_eq!(transfer_limit(&s), None);
        s.call = Some(CallInfo::new("Bob".into(), IDS[0].into(), false));
        // The call is over; its summary is still on screen.
        s.phase = Phase::Idle;
        assert_eq!(transfer_limit(&s), None);
        s.phase = Phase::InCall;
        assert_eq!(transfer_limit(&s), Some(CALL_TRANSFER_KBPS));
        s.call.as_mut().unwrap().sharing = Some("Screen 1".into());
        assert_eq!(transfer_limit(&s), Some(0));
        let call = s.call.as_mut().unwrap();
        call.sharing = None;
        call.peers[0].remote_share = Some((1920, 1080));
        // They share, we don't watch.
        assert_eq!(transfer_limit(&s), Some(CALL_TRANSFER_KBPS));
        s.call.as_mut().unwrap().watched_share = Some(IDS[0].into());
        assert_eq!(transfer_limit(&s), Some(0));
    }

    #[test]
    fn messages_are_placed_by_corrected_time() {
        let now = EARLIEST_MS + 1_000_000;
        // Sent a while ago, clocks agree.
        assert_eq!(place_message(now - 500, 0, now, None), now - 500);
        // Their clock is an hour ahead: never in the future.
        assert_eq!(place_message(now + 3_600_000, 0, now, None), now);
        // An hour behind, and we know it.
        assert_eq!(place_message(now - 3_600_000 - 200, 3_600_000, now, None), now - 200);
        // Their clock was reset between two messages: order is kept.
        assert_eq!(place_message(now - 900, 0, now, Some(now - 300)), now - 300);
        // Nonsense.
        assert_eq!(place_message(0, 0, now, None), now);
        assert_eq!(place_message(i64::MIN, i64::MIN, now, None), now);
        assert_eq!(place_message(i64::MAX, i64::MAX, now, None), now);
    }

    #[test]
    fn hostile_messages_are_refused_or_trimmed() {
        assert!(clean_message(message("  \u{202E}\0 ")).is_none());
        assert!(clean_message(message(&"x".repeat(MAX_CHAT_TEXT_LEN + 1))).is_none());
        let ok = clean_message(message(" hi\r\n\u{202E}there\u{7} ")).unwrap();
        assert_eq!(ok.text, "hi\nthere");

        let image = || attachment(AttachmentKind::Image, 10);
        let mut m = message("");
        m.attachments = vec![image(); MAX_ATTACHMENTS + 1];
        assert!(clean_message(m).is_none());
        for size in [0, MAX_ATTACHMENT_BYTES + 1, u64::MAX] {
            let mut m = message("x");
            m.attachments = vec![Attachment { size, ..image() }];
            assert!(clean_message(m).is_none());
        }
        let mut m = message("");
        m.attachments = vec![Attachment {
            name: "a\n".repeat(5000),
            width: 0,
            height: u32::MAX,
            thumb: vec![0; MAX_THUMB_LEN + 1],
            ..image()
        }];
        m.reply_to = Some(ReplyRef {
            id: [2; 16],
            author: "not an id".into(),
            excerpt: String::new(),
            attachment: None,
        });
        let m = clean_message(m).unwrap();
        assert!(m.reply_to.is_none());
        let a = &m.attachments[0];
        assert_eq!((a.width, a.height), (1, MAX_SIDE));
        assert!(a.thumb.is_empty() && a.name.chars().count() == MAX_FILE_NAME_CHARS);
        assert!(!a.name.contains('\n'));
    }

    #[test]
    fn hostile_groups_are_refused() {
        let member = |id: &str| GroupMember { id: id.into(), name: "x".into(), ticket: None };
        let group = |members: Vec<GroupMember>| GroupInfo {
            id: [1; 16],
            name: "Team".into(),
            members,
            revision: 1,
            editor: IDS[0].into(),
        };
        assert!(clean_group(group(vec![member(IDS[0]), member(IDS[1])]), false).is_some());
        assert!(clean_group(group(vec![member(IDS[0]), member(IDS[0])]), false).is_none());
        assert!(clean_group(group(vec![member("../../etc")]), false).is_none());
        assert!(clean_group(group(vec![member(IDS[0]); MAX_GROUP_MEMBERS + 1]), false).is_none());
        for revision in [0, u64::MAX] {
            assert!(clean_group(GroupInfo { revision, ..group(vec![]) }, false).is_none());
        }
        let g = GroupInfo { name: "\u{202E}".into(), ..group(vec![]) };
        assert_eq!(clean_group(g, false).unwrap().name, "Group");
        assert!(group_name(&"é".repeat(500)).len() <= MAX_GROUP_NAME_LEN);
    }

    #[test]
    fn file_names_only_choose_a_known_extension() {
        use AttachmentKind::*;
        assert_eq!(file_extension("Cat.JPG", Image), "jpg");
        assert_eq!(file_extension("clip.mov", Video), "mov");
        assert_eq!(file_extension("evil.exe", Image), "png");
        assert_eq!(file_extension("evil.exe", Video), "mp4");
        assert_eq!(file_extension("../../a.png/b", Image), "png");
        // A video can't pose as an image, nor the other way around.
        assert_eq!(file_extension("clip.mp4", Image), "png");
        assert_eq!(file_extension("", Video), "mp4");
    }

    #[test]
    fn long_texts_are_split_between_characters() {
        assert_eq!(split_text("hi"), ["hi"]);
        assert_eq!(split_text(""), [""]);
        let long = "é".repeat(MAX_CHAT_TEXT_LEN);
        let parts = split_text(&long);
        assert!(parts.iter().all(|p| p.len() <= MAX_CHAT_TEXT_LEN));
        assert_eq!(parts.concat(), long);
        let words = "word ".repeat(MAX_CHAT_TEXT_LEN / 4);
        let parts = split_text(&words);
        assert!(parts.len() == 2 && parts[0].ends_with("word"));
    }

    #[test]
    fn lists_read_naturally() {
        let l = |n: &[&str]| and_list(&n.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(l(&["Ana"]), "Ana");
        assert_eq!(l(&["Ana", "Bob"]), "Ana and Bob");
        assert_eq!(l(&["you", "Ana", "Bob"]), "you, Ana and Bob");
    }
}
