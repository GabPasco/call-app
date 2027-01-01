//! Which messages of a conversation are on screen and where. Only those are laid
//! out: the others keep the height they last had, or a guess until they are first
//! seen. The scroll position is tied to a message rather than to a number of pixels,
//! so corrected guesses, older messages loading in and window resizes don't move
//! what you're reading.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use call_proto::chat::MessageId;

use super::text;
use crate::chat::{Conversation, Message, MessageBody};

/// Messages of one person this close together are drawn as one group.
const GROUP_WITHIN_MS: i64 = 5 * 60 * 1000;
/// This close to the end counts as being there.
const BOTTOM_SLACK: f32 = 4.0;
/// Height of the "loading older" line over the first message.
pub const OLDER_H: f32 = 34.0;

/// How a message is drawn given its neighbors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Index into the conversation's messages.
    pub msg: usize,
    /// The day, when this is its first message.
    pub day: Option<String>,
    /// First / last of a run by the same author.
    pub first: bool,
    pub last: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Anchor {
    /// At the newest message; new ones scroll in.
    Bottom,
    /// The top of the view is `dy` below the top of this message.
    Message { id: MessageId, dy: f32 },
    /// This message in the middle of the view (from a jump).
    Centered(MessageId),
}

pub struct Thread {
    conv: Option<Arc<Conversation>>,
    rows: Vec<Row>,
    /// Top of each row, then the total height.
    tops: Vec<f32>,
    index: HashMap<MessageId, usize>,
    /// Real heights of the messages seen so far, at `width`.
    heights: HashMap<MessageId, f32>,
    width: f32,
    today: i64,
    anchor: Anchor,
    /// The newest message when the end was last on screen.
    seen: Option<MessageId>,
    /// Older messages were asked for since the conversation last changed.
    older_asked: bool,
}

impl Default for Thread {
    fn default() -> Self {
        Self {
            conv: None,
            rows: Vec::new(),
            tops: vec![0.0],
            index: HashMap::new(),
            heights: HashMap::new(),
            width: 0.0,
            today: 0,
            anchor: Anchor::Bottom,
            seen: None,
            older_asked: false,
        }
    }
}

impl Thread {
    /// Show `conv` at `width` from now on. Cheap when nothing changed.
    pub fn update(&mut self, conv: &Arc<Conversation>, width: f32, today: i64) {
        if self.conv.as_ref().is_some_and(|c| c.id != conv.id) {
            *self = Self::default();
        }
        let same_width = (self.width - width).abs() < 0.5;
        let same_conv = self.conv.as_ref().is_some_and(|c| Arc::ptr_eq(c, conv));
        if same_width && self.today == today && same_conv {
            return;
        }
        // Ask again: what came may not have been enough, or what we had was deleted.
        self.older_asked &= same_conv;
        if !same_width {
            self.heights.clear();
            self.width = width;
        }
        self.today = today;
        self.rows = rows(&conv.messages, today);
        self.index = conv.messages.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
        // Whatever we were looking at is gone (deleted): stay near by going to the end.
        if let Anchor::Message { id, .. } | Anchor::Centered(id) = self.anchor
            && !self.index.contains_key(&id)
        {
            self.anchor = Anchor::Bottom;
        }
        self.conv = Some(conv.clone());
        self.reflow();
    }

    fn messages(&self) -> &[Arc<Message>] {
        self.conv.as_ref().map_or(&[], |c| &c.messages)
    }

    pub fn row(&self, i: usize) -> &Row {
        &self.rows[i]
    }

    pub fn top(&self, i: usize) -> f32 {
        self.tops[i]
    }

    pub fn total(&self) -> f32 {
        *self.tops.last().unwrap_or(&0.0)
    }

    pub fn has(&self, id: &MessageId) -> bool {
        self.index.contains_key(id)
    }

    fn height(&self, i: usize) -> f32 {
        let msg = &self.messages()[self.rows[i].msg];
        self.heights.get(&msg.id).copied().unwrap_or_else(|| guess(msg, &self.rows[i], self.width))
    }

    fn reflow(&mut self) {
        let mut y = if self.conv.as_ref().is_some_and(|c| c.has_older) { OLDER_H } else { 0.0 };
        let mut tops = Vec::with_capacity(self.rows.len() + 1);
        for i in 0..self.rows.len() {
            tops.push(y);
            y += self.height(i);
        }
        tops.push(y);
        self.tops = tops;
    }

    /// The scroll offset the anchor stands for in a view `view_h` tall.
    fn offset(&self, view_h: f32) -> f32 {
        let max = (self.total() - view_h).max(0.0);
        let at = |id: &MessageId| self.index.get(id).map(|&i| (self.tops[i], self.tops[i + 1]));
        let y = match &self.anchor {
            Anchor::Bottom => max,
            Anchor::Message { id, dy } => at(id).map_or(max, |(top, _)| top + dy),
            Anchor::Centered(id) => at(id).map_or(max, |(top, bottom)| (top + bottom - view_h) / 2.0),
        };
        y.clamp(0.0, max)
    }

    /// Rows that show between `offset` and `offset + view_h`.
    pub fn visible(&self, offset: f32, view_h: f32) -> Range<usize> {
        let n = self.rows.len();
        let start = self.tops[1..].partition_point(|&bottom| bottom <= offset).min(n);
        let end = self.tops[..n].partition_point(|&top| top < offset + view_h).max(start);
        start..end
    }

    /// Measure the rows about to be shown that weren't yet, and return the offset to
    /// show them at.
    pub fn settle(&mut self, view_h: f32, mut measure: impl FnMut(&Message, &Row) -> f32) -> f32 {
        loop {
            let offset = self.offset(view_h);
            let mut measured = false;
            for i in self.visible(offset, view_h) {
                let msg = self.messages()[self.rows[i].msg].clone();
                if !self.heights.contains_key(&msg.id) {
                    let h = measure(&msg, &self.rows[i]);
                    self.heights.insert(msg.id, h);
                    measured = true;
                }
            }
            // Each round measures at least one more row, so this ends.
            if !measured {
                return offset;
            }
            self.reflow();
        }
    }

    /// A row turned out `h` tall when it was drawn. True if that changes the layout.
    pub fn correct(&mut self, i: usize, h: f32) -> bool {
        let id = self.messages()[self.rows[i].msg].id;
        let changed = self.heights.get(&id).is_none_or(|old| (old - h).abs() > 0.5);
        if changed {
            self.heights.insert(id, h);
            self.reflow();
        }
        changed
    }

    /// Where the view ended up after the user's scrolling.
    pub fn scrolled_to(&mut self, offset: f32, view_h: f32) {
        // A jump holds until the user scrolls, however the guesses above it change.
        if (self.offset(view_h) - offset).abs() > 0.5 || matches!(self.anchor, Anchor::Bottom) {
            self.anchor = if offset >= self.total() - view_h - BOTTOM_SLACK || self.rows.is_empty() {
                Anchor::Bottom
            } else {
                let i = self.visible(offset, view_h).start.min(self.rows.len() - 1);
                Anchor::Message { id: self.messages()[self.rows[i].msg].id, dy: offset - self.tops[i] }
            };
        }
        if self.at_bottom(offset, view_h) {
            self.seen = self.messages().last().map(|m| m.id);
        }
    }

    pub fn at_bottom(&self, offset: f32, view_h: f32) -> bool {
        offset >= self.total() - view_h - BOTTOM_SLACK
    }

    pub fn jump_to_bottom(&mut self) {
        self.anchor = Anchor::Bottom;
    }

    /// Bring a message to the middle of the view. False if it isn't loaded.
    pub fn jump_to(&mut self, id: &MessageId) -> bool {
        let found = self.has(id);
        if found {
            self.anchor = Anchor::Centered(*id);
        }
        found
    }

    /// Messages from others that came in below the view.
    pub fn new_below(&self) -> usize {
        let Some(seen) = self.seen.and_then(|id| self.index.get(&id).copied()) else {
            return 0;
        };
        self.messages()[seen + 1..]
            .iter()
            .filter(|m| !m.mine && matches!(m.body, MessageBody::User { .. }))
            .count()
    }

    /// True when the view is near the top of what's loaded, once per change of the
    /// conversation.
    pub fn wants_older(&mut self, offset: f32, view_h: f32) -> bool {
        let more = self.conv.as_ref().is_some_and(|c| c.has_older);
        let ask = more && offset <= OLDER_H + view_h && !self.older_asked;
        self.older_asked |= ask;
        ask
    }
}

fn rows(messages: &[Arc<Message>], today: i64) -> Vec<Row> {
    let days: Vec<i64> = messages.iter().map(|m| text::local_day(m.sent_at_ms)).collect();
    let joined = |a: usize, b: usize| {
        let (x, y) = (&messages[a], &messages[b]);
        x.author == y.author
            && x.mine == y.mine
            && days[a] == days[b]
            && matches!((&x.body, &y.body), (MessageBody::User { .. }, MessageBody::User { .. }))
            && y.sent_at_ms.saturating_sub(x.sent_at_ms).saturating_abs() < GROUP_WITHIN_MS
    };
    (0..messages.len())
        .map(|i| Row {
            msg: i,
            day: (i == 0 || days[i] != days[i - 1]).then(|| text::day_label(days[i], today)),
            first: i == 0 || !joined(i - 1, i),
            last: i + 1 == messages.len() || !joined(i, i + 1),
        })
        .collect()
}

/// About how tall a message will be, without laying it out. Being off only makes the
/// scroll bar approximate until the message is seen.
fn guess(msg: &Message, row: &Row, width: f32) -> f32 {
    let day = if row.day.is_some() { 36.0 } else { 0.0 };
    let MessageBody::User { text, attachments, reply_to } = &msg.body else {
        return day + 30.0;
    };
    let per_line = ((width * 0.7).min(400.0) / 7.0).max(10.0) as usize;
    let lines: usize = text.lines().map(|l| l.len() / per_line + 1).sum();
    let media = if attachments.is_empty() { 0.0 } else { 200.0 };
    let quote = if reply_to.is_some() { 46.0 } else { 0.0 };
    let gap = if row.first { 10.0 } else { 3.0 };
    day + gap + 14.0 + media + quote + lines as f32 * 18.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ConversationId, Delivery};

    fn id(n: usize) -> MessageId {
        let mut id = [0; 16];
        id[..8].copy_from_slice(&(n as u64).to_le_bytes());
        id
    }

    fn message(n: usize, author: &str, at_ms: i64) -> Arc<Message> {
        Arc::new(Message {
            id: id(n),
            author: author.into(),
            author_name: author.into(),
            mine: author == "me",
            sent_at_ms: at_ms,
            body: MessageBody::User { text: format!("message {n}"), attachments: vec![], reply_to: None },
            delivery: Delivery::Delivered,
        })
    }

    fn conversation(ids: Range<usize>, has_older: bool) -> Arc<Conversation> {
        Arc::new(Conversation {
            id: ConversationId::Direct("bob".into()),
            title: "Bob".into(),
            members: vec![],
            messages: ids.map(|n| message(n, if n % 3 == 0 { "me" } else { "bob" }, n as i64 * 1000)).collect(),
            has_older,
            unread: 0,
            preparing: 0,
            last_activity_ms: 0,
            left: false,
        })
    }

    /// Real heights that the guess gets wrong, different for every message.
    fn real(m: &Message, _: &Row) -> f32 {
        20.0 + (m.id[0] % 7) as f32 * 30.0
    }

    const VIEW: f32 = 400.0;

    #[test]
    fn rows_group_by_author_time_and_day() {
        let day = 86_400_000;
        let noon = 20_000 * day + day / 2;
        let msgs = [
            message(0, "a", noon),
            message(1, "a", noon + 1000),
            message(2, "b", noon + 2000),
            message(3, "b", noon + 2000 + GROUP_WITHIN_MS),
            message(4, "b", noon + 3 * day),
        ];
        let r = rows(&msgs, text::local_day(noon + 3 * day));
        let flags: Vec<_> = r.iter().map(|r| (r.first, r.last)).collect();
        assert_eq!(flags, [(true, false), (false, true), (true, true), (true, true), (true, true)]);
        assert!(r[0].day.is_some() && r[1].day.is_none());
        assert_eq!(r[4].day.as_deref(), Some("Today"));
    }

    #[test]
    fn only_what_is_shown_gets_measured() {
        let mut t = Thread::default();
        t.update(&conversation(0..5000, false), 400.0, 0);
        let mut measured = 0;
        let offset = t.settle(VIEW, |m, r| {
            measured += 1;
            real(m, r)
        });
        assert!(measured < 40, "{measured} of 5000 laid out");
        assert!((offset - (t.total() - VIEW)).abs() < 0.5, "opens at the newest message");
        // Nothing left to do at the same place.
        t.settle(VIEW, |_, _| panic!("already measured"));
    }

    #[test]
    fn older_messages_load_in_above_without_moving_the_view() {
        let mut t = Thread::default();
        t.update(&conversation(100..200, true), 400.0, 0);
        t.settle(VIEW, real);
        t.scrolled_to(50.0, VIEW);
        let offset = t.settle(VIEW, real);
        let first = t.visible(offset, VIEW).start;
        let (msg, on_screen) = (t.messages()[first].id, t.top(first) - offset);
        assert!(t.wants_older(offset, VIEW));
        assert!(!t.wants_older(offset, VIEW), "asked once");

        t.update(&conversation(0..200, false), 400.0, 0);
        let offset = t.settle(VIEW, real);
        let first = t.visible(offset, VIEW).start;
        assert_eq!(t.messages()[first].id, msg);
        assert!((t.top(first) - offset - on_screen).abs() < 0.5);
    }

    #[test]
    fn older_messages_are_asked_for_until_some_show() {
        let mut t = Thread::default();
        // Everything loaded was deleted.
        t.update(&conversation(0..0, true), 400.0, 0);
        assert!(t.wants_older(0.0, VIEW));
        assert!(!t.wants_older(0.0, VIEW), "asked once");
        // A page without anything to show; then a resize, which is no answer.
        t.update(&conversation(0..0, true), 400.0, 0);
        assert!(t.wants_older(0.0, VIEW));
        let conv = conversation(5..6, true);
        t.update(&conv, 400.0, 0);
        assert!(t.wants_older(0.0, VIEW));
        t.update(&conv, 300.0, 0);
        assert!(!t.wants_older(0.0, VIEW));
        t.update(&conversation(0..6, false), 300.0, 0);
        assert!(!t.wants_older(0.0, VIEW), "that's all there is");
    }

    #[test]
    fn stays_at_the_end_or_counts_what_is_new() {
        let mut t = Thread::default();
        t.update(&conversation(0..50, false), 400.0, 0);
        let offset = t.settle(VIEW, real);
        t.scrolled_to(offset, VIEW);
        t.update(&conversation(0..51, false), 400.0, 0);
        let offset = t.settle(VIEW, real);
        assert!(t.at_bottom(offset, VIEW));
        t.scrolled_to(offset, VIEW);

        t.scrolled_to(offset - 300.0, VIEW);
        t.update(&conversation(0..56, false), 400.0, 0);
        let after = t.settle(VIEW, real);
        assert!(!t.at_bottom(after, VIEW));
        // 51..56 without ours (51 and 54).
        assert_eq!(t.new_below(), 3);
        t.jump_to_bottom();
        let end = t.settle(VIEW, real);
        t.scrolled_to(end, VIEW);
        assert_eq!(t.new_below(), 0);
    }

    #[test]
    fn jumping_centers_a_message_far_away() {
        let mut t = Thread::default();
        t.update(&conversation(0..5000, false), 400.0, 0);
        t.settle(VIEW, real);
        assert!(t.jump_to(&id(1234)));
        let offset = t.settle(VIEW, real);
        t.scrolled_to(offset, VIEW);
        let i = 1234;
        let middle = (t.top(i) + t.top(i + 1)) / 2.0 - offset;
        assert!((middle - VIEW / 2.0).abs() < 1.0, "at {middle}");
        assert!(!t.jump_to(&id(9999)));
    }

    #[test]
    fn resizing_keeps_the_message_being_read() {
        let mut t = Thread::default();
        t.update(&conversation(0..500, false), 400.0, 0);
        t.settle(VIEW, real);
        t.jump_to(&id(200));
        let o = t.settle(VIEW, real);
        t.scrolled_to(o + 40.0, VIEW);
        let o = t.settle(VIEW, real);
        let reading = t.visible(o, VIEW).start;
        t.update(&conversation(0..500, false), 300.0, 0);
        let o = t.settle(VIEW, |m, r| real(m, r) * 1.5);
        assert_eq!(t.visible(o, VIEW).start, reading);
    }

    #[test]
    fn empty_and_short_conversations_work() {
        let mut t = Thread::default();
        t.update(&conversation(0..0, false), 400.0, 0);
        assert_eq!(t.settle(VIEW, real), 0.0);
        t.scrolled_to(0.0, VIEW);
        assert_eq!(t.visible(0.0, VIEW), 0..0);
        assert!(!t.wants_older(0.0, VIEW));
        t.update(&conversation(0..1, false), 400.0, 0);
        assert_eq!(t.settle(VIEW, real), 0.0);
        assert_eq!(t.visible(0.0, VIEW), 0..1);
    }

    #[test]
    fn deleting_the_message_being_read_is_harmless() {
        let mut t = Thread::default();
        t.update(&conversation(0..100, false), 400.0, 0);
        t.settle(VIEW, real);
        t.jump_to(&id(50));
        t.update(&conversation(60..100, false), 400.0, 0);
        let o = t.settle(VIEW, real);
        assert!(o <= t.total());
    }
}
