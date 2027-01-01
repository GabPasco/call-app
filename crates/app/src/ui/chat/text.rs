//! Words for the chat screens: links, dates, sizes, previews and limits. No UI here.

use std::borrow::Cow;
use std::ops::Range;
use std::time::Duration;

use call_proto::chat::AttachmentKind;

use crate::call::logic::format_duration;
use crate::chat::{AttachmentView, Conversation, Delivery, Message, MessageBody};
use crate::desktop::local_time::local_secs;

const DAY_SECS: i64 = 86_400;

/// Byte ranges of the web links in `text`. Only `http://` and `https://` count, and
/// a link is always shown exactly as written, so what you read is where it goes.
pub fn find_links(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let starts = |i: usize, scheme: &str| {
        bytes.len() >= i + scheme.len() && bytes[i..i + scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
    };
    let mut links = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let scheme = ["https://", "http://"].into_iter().find(|s| starts(i, s));
        let after_word = text[..i].chars().next_back().is_some_and(char::is_alphanumeric);
        let Some(scheme) = scheme.filter(|_| !after_word) else {
            // To the next char boundary.
            i += text[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        let body = i + scheme.len();
        let end = text[body..]
            .find(|c: char| c.is_whitespace() || is_hidden(c) || matches!(c, '<' | '>' | '"'))
            .map_or(text.len(), |n| body + n);
        let end = i + trim_link_end(&text[i..end]).len();
        if text.get(body..end).and_then(|t| t.chars().next()).is_some_and(|c| c.is_alphanumeric() || c == '[') {
            links.push(i..end);
        }
        i = end.max(body);
    }
    links
}

/// Without the punctuation of the sentence around the link; a closing bracket stays
/// when the link opened it.
fn trim_link_end(link: &str) -> &str {
    let mut s = link;
    // How many more brackets close than open. Counted once: a message can be a link
    // with thousands of brackets at its end.
    let extra = |open: char, close: char| {
        s.chars().map(|c| i32::from(c == close) - i32::from(c == open)).sum::<i32>()
    };
    let (mut round, mut square) = (extra('(', ')'), extra('[', ']'));
    while let Some(c) = s.chars().next_back() {
        let drop = match c {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '…' => true,
            ')' if round > 0 => {
                round -= 1;
                true
            }
            ']' if square > 0 => {
                square -= 1;
                true
            }
            _ => false,
        };
        if !drop {
            break;
        }
        s = &s[..s.len() - c.len_utf8()];
    }
    s
}

/// Characters that change how others read without being seen: controls, and the
/// marks that reorder or hide text.
fn is_hidden(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// `text` without characters that hide or reorder it.
pub fn clean(text: &str) -> Cow<'_, str> {
    if text.contains(is_hidden) {
        Cow::Owned(text.chars().filter(|&c| !is_hidden(c)).collect())
    } else {
        Cow::Borrowed(text)
    }
}

/// `text` on one line, for previews.
pub fn one_liner(text: &str) -> String {
    const MAX_CHARS: usize = 160;
    let mut out = String::new();
    let mut chars = 0;
    for word in clean(text).split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().take(MAX_CHARS));
        chars += word.chars().count() + 1;
        if chars > MAX_CHARS {
            break;
        }
    }
    out
}

/// Cut `s` to at most `max` bytes, on a char boundary.
pub fn truncate_bytes(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

pub fn now_ms() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

/// Days since 1970 on the wall clock here.
pub fn local_day(ms: i64) -> i64 {
    local_secs(ms.div_euclid(1000)).div_euclid(DAY_SECS)
}

/// "14:05" here.
pub fn time_of_day(ms: i64) -> String {
    let s = local_secs(ms.div_euclid(1000)).rem_euclid(DAY_SECS);
    format!("{:02}:{:02}", s / 3600, s / 60 % 60)
}

/// "Today", "Yesterday", "Monday", "12 March" or "12 March 2025".
pub fn day_label(day: i64, today: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Thursday", "Friday", "Saturday", "Sunday", "Monday", "Tuesday", "Wednesday"];
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
        "December",
    ];
    match today - day {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => WEEKDAYS[day.rem_euclid(7) as usize].into(),
        _ => {
            let (y, m, d) = civil(day);
            let month = MONTHS[(m - 1) as usize];
            if civil(today).0 == y { format!("{d} {month}") } else { format!("{d} {month} {y}") }
        }
    }
}

/// When, in as little room as possible: "14:05", "Yesterday", "Mon", "12 Mar", "12 Mar 2025".
pub fn short_when(ms: i64, now_ms: i64) -> String {
    let (day, today) = (local_day(ms), local_day(now_ms));
    if day == today {
        return time_of_day(ms);
    }
    let label = day_label(day, today);
    if label == "Yesterday" {
        return label;
    }
    label
        .split(' ')
        .map(|w| if w.chars().all(char::is_alphabetic) { w.chars().take(3).collect() } else { w.to_string() })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Howard Hinnant's algorithm: days since 1970-01-01 to `(year, month, day)`.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, doy - (153 * mp + 2) / 5 + 1)
}

/// "820 KB", "2.4 MB".
pub fn file_size(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 100.0 {
        format!("{mb:.0} MB")
    } else if mb >= 1.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{} KB", bytes.div_ceil(1024).max(1))
    }
}

pub fn clip_length(ms: u64) -> String {
    format_duration(Duration::from_millis(ms))
}

pub fn kind_word(kind: AttachmentKind) -> &'static str {
    match kind {
        AttachmentKind::Image => "Photo",
        AttachmentKind::Video => "Video",
        AttachmentKind::File => "File",
    }
}

/// `name` and its extension with the dot, which is empty if there is none worth keeping in
/// sight.
pub fn split_extension(name: &str) -> (&str, &str) {
    /// Longer than any that Windows knows what to do with.
    const LONGEST: usize = 24;
    match name.rfind('.') {
        Some(i) if (2..=LONGEST).contains(&(name.len() - i)) && !name[i..].contains(char::is_whitespace) => {
            name.split_at(i)
        }
        _ => (name, ""),
    }
}

/// "Photo", "3 videos", "4 files", or the name of a single file: what a message without
/// text says.
pub fn attachments_label(attachments: &[AttachmentView]) -> String {
    match attachments {
        [] => String::new(),
        [one] if one.meta.kind == AttachmentKind::File => super::file::shown_name(&one.meta),
        [one] => kind_word(one.meta.kind).into(),
        [first, rest @ ..] if rest.iter().all(|a| a.meta.kind == first.meta.kind) => {
            format!("{} {}s", attachments.len(), kind_word(first.meta.kind).to_lowercase())
        }
        _ => format!("{} files", attachments.len()),
    }
}

pub fn attachments(msg: &Message) -> &[AttachmentView] {
    match &msg.body {
        MessageBody::User { attachments, .. } => attachments,
        MessageBody::System(_) => &[],
    }
}

/// The last message as one line for the conversation list, and its first
/// attachment's kind for an icon.
pub fn preview(conv: &Conversation) -> (String, Option<AttachmentKind>) {
    let Some(msg) = conv.messages.last() else {
        return ("No messages yet".into(), None);
    };
    let MessageBody::User { text, .. } = &msg.body else {
        let MessageBody::System(line) = &msg.body else { unreachable!() };
        return (one_liner(line), None);
    };
    let files = attachments(msg);
    let what = if text.trim().is_empty() { attachments_label(files) } else { one_liner(text) };
    let who = if msg.mine {
        "You: ".to_string()
    } else if matches!(conv.id, crate::chat::ConversationId::Group(_)) {
        format!("{}: ", one_liner(&msg.author_name))
    } else {
        String::new()
    };
    (format!("{who}{what}"), files.first().map(|a| a.meta.kind))
}

/// Hover text for how far our message got.
pub fn delivery_tip(delivery: Delivery, conv: &Conversation) -> String {
    let direct = match conv.members.as_slice() {
        [one] => Some(one.name.as_str()),
        _ => None,
    };
    match (delivery, direct) {
        (Delivery::Waiting, Some(name)) => {
            format!("Waiting for {name} to be online. It's sent as long as call-app is running here.")
        }
        (Delivery::Waiting, None) => {
            "Waiting for someone in the group to be online. It's sent as long as call-app is running here.".into()
        }
        (Delivery::Partial { delivered, total }, _) => {
            format!("Delivered to {delivered} of {total} people. The others get it when they're online.")
        }
        (Delivery::Delivered, Some(name)) => format!("Delivered to {name}"),
        (Delivery::Delivered, None) => "Delivered to everyone".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links(text: &str) -> Vec<&str> {
        find_links(text).into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn links_are_http_only_and_lose_sentence_punctuation() {
        assert_eq!(links("see https://iroh.computer/docs, ok?"), ["https://iroh.computer/docs"]);
        assert_eq!(links("(http://a.b/c)"), ["http://a.b/c"]);
        assert_eq!(links("https://en.wikipedia.org/wiki/Rust_(film)."), ["https://en.wikipedia.org/wiki/Rust_(film)"]);
        assert_eq!(links("HTTPS://A.B and http://c.d!"), ["HTTPS://A.B", "http://c.d"]);
        assert_eq!(links("çé https://ünï.de/ß… fim"), ["https://ünï.de/ß"]);
        for none in ["ftp://a.b", "javascript:alert(1)", "file:///c:/x", "https://", "http://.", "xhttps://a.b", "www.a.b"] {
            assert!(links(none).is_empty(), "{none}");
        }
    }

    #[test]
    fn a_link_with_a_tail_of_brackets_is_quick() {
        use call_proto::chat::MAX_CHAT_TEXT_LEN;
        let fill = |start: &str, tail: &str| {
            let mut s = start.to_string();
            s.extend(tail.chars().cycle().take(MAX_CHAT_TEXT_LEN - start.len()));
            s
        };
        let started = std::time::Instant::now();
        assert_eq!(links(&fill("https://a", ")")), ["https://a"]);
        assert_eq!(links(&fill("https://a", ")].")), ["https://a"]);
        let open = format!("https://a{}", "(".repeat(8000));
        let closed = fill(&open, ")");
        assert_eq!(links(&closed), [&closed[..open.len() + 8000]]);
        links(&fill("", "https://a)"));
        // Counting again for every bracket took seconds here.
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
    }

    #[test]
    fn a_link_ends_where_text_is_hidden() {
        assert_eq!(links("https://good.com/\u{202e}moc.live"), ["https://good.com/"]);
        assert_eq!(clean("a\u{202e}b\u{200b}c\nd"), "abc\nd");
        assert!(matches!(clean("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn days_read_naturally() {
        let today = 20_454; // 2026-01-01, a Thursday
        assert_eq!(civil(today), (2026, 1, 1));
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(day_label(today - 1, today), "Yesterday");
        assert_eq!(day_label(today - 3, today), "Monday");
        assert_eq!(day_label(today - 8, today), "24 December 2025");
        assert_eq!(day_label(today + 9, today + 30), "10 January");
        // A peer's clock in the future.
        assert_eq!(day_label(today + 2, today), "3 January");
    }

    #[test]
    fn absurd_dates_from_a_peer_are_harmless() {
        for ms in [i64::MIN, -1, i64::MAX] {
            time_of_day(ms);
            short_when(ms, now_ms());
            day_label(local_day(ms), local_day(now_ms()));
        }
    }

    #[test]
    fn sizes_and_labels() {
        assert_eq!(file_size(0), "1 KB");
        assert_eq!(file_size(900 * 1024), "900 KB");
        assert_eq!(file_size(5 * 1024 * 1024 / 2), "2.5 MB");
        assert_eq!(file_size(200 * 1024 * 1024), "200 MB");
        use crate::ui::chat::demo::{file, photo, ready, video};
        let (photo, video, file) = (photo(1, 4, 3, ready()), video(2, ready()), file(3, " my\nnotes.pdf ", 9, ready()));
        assert_eq!(attachments_label(std::slice::from_ref(&photo)), "Photo");
        assert_eq!(attachments_label(&[video.clone(), video.clone()]), "2 videos");
        assert_eq!(attachments_label(&[video, photo.clone(), photo.clone()]), "3 files");
        assert_eq!(attachments_label(std::slice::from_ref(&file)), "my notes.pdf");
        assert_eq!(attachments_label(&[file.clone(), file.clone()]), "2 files");
        assert_eq!(attachments_label(&[photo, file]), "2 files");
        assert_eq!(split_extension("a.b.pdf"), ("a.b", ".pdf"));
        for none in ["", "Makefile", "ends.", "Dr. Who", "a.jpg...........................x y"] {
            assert_eq!(split_extension(none), (none, ""));
        }
    }

    #[test]
    fn truncation_keeps_whole_characters() {
        let mut s = "aéb".to_string();
        truncate_bytes(&mut s, 2);
        assert_eq!(s, "a");
        let long = "x".repeat(10_000);
        assert!(one_liner(&long).len() <= 200);
        assert_eq!(one_liner(" a\n\n b  c "), "a b c");
    }
}
