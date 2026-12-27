//! Threads: the messages of a mailbox, arranged by which one answers which.
//!
//! This is the algorithm of <https://www.jwz.org/doc/threading.html>, without
//! the step that guesses by subject: only `References` and `In-Reply-To` count.
//! A message that is referred to but not in the mailbox still holds the answers
//! to it together.  The tree is drawn the way Mutt does it.

use crate::model::{Message, MessageId};
use std::collections::{HashMap, HashSet};

/// What decides where in the list a thread goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadOrder {
    /// Its newest message: an answer brings the whole thread back up.
    #[default]
    Latest,
    /// Its first message: a thread stays where it is.
    First,
}

/// How threads are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadSettings {
    /// Whether the list shows threads, rather than messages as they arrived.
    pub enabled: bool,
    pub order: ThreadOrder,
    /// Whether threads start out folded.
    pub folded: bool,
    /// Whether an open message shows a map of its thread, which does not depend
    /// on what the list shows.
    pub map: bool,
}

impl Default for ThreadSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            order: ThreadOrder::default(),
            folded: false,
            map: true,
        }
    }
}

/// A row of the message list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ListRow {
    /// The message, by its place in the mailbox.
    pub(crate) index: usize,
    /// Counts the threads in the list.
    pub(crate) thread: usize,
    /// The message above it in the thread, by its place in the mailbox.
    pub(crate) parent: Option<usize>,
    /// The branch that leads to the message.
    pub(crate) tree: String,
    /// Whether the subject is that of the row above, in the same thread.
    pub(crate) same_subject: bool,
    /// The rest of the thread, if it is folded into this row.
    pub(crate) folded: Vec<usize>,
}

/// The messages in `shown` as rows, without threads.
pub(crate) fn flat(shown: Vec<usize>) -> Vec<ListRow> {
    shown
        .into_iter()
        .enumerate()
        .map(|(thread, index)| ListRow {
            index,
            thread,
            ..ListRow::default()
        })
        .collect()
}

/// The messages in `shown`, which are in the order of the mailbox, as threads.
pub(crate) fn arrange(messages: &[Message], shown: &[usize], order: ThreadOrder) -> Vec<ListRow> {
    let mut nodes = Nodes::default();
    let own: Vec<usize> = shown
        .iter()
        .enumerate()
        .map(|(position, &index)| nodes.add_message(position, messages[index].thread.id.as_deref()))
        .collect();
    for (&index, &node) in shown.iter().zip(&own) {
        let mut parent = None;
        for id in &messages[index].thread.ancestors {
            let ancestor = nodes.with_id(id);
            // What others say about a message does not overrule what it says.
            if let Some(parent) = parent
                && nodes.parents[ancestor].is_none()
            {
                nodes.link(ancestor, parent);
            }
            parent = Some(ancestor);
        }
        if let Some(parent) = parent {
            nodes.link(node, parent);
        }
    }

    // From here on, a message is its position in `shown`.
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); shown.len()];
    let mut parents: Vec<Option<usize>> = Vec::with_capacity(shown.len());
    let mut threads: Vec<Thread> = Vec::new();
    let mut thread_of_top: HashMap<usize, usize> = HashMap::new();
    for (position, &node) in own.iter().enumerate() {
        let mut parent = None;
        let mut top = node;
        while let Some(above) = nodes.parents[top] {
            top = above;
            parent = parent.or(nodes.messages[top]);
        }
        let thread = *thread_of_top.entry(top).or_insert_with(|| {
            threads.push(Thread::default());
            threads.len() - 1
        });
        threads[thread].last = position;
        parents.push(parent.map(|parent| shown[parent]));
        match parent {
            Some(parent) => children[parent].push(position),
            None => threads[thread].tops.push(position),
        }
    }
    if order == ThreadOrder::Latest {
        threads.sort_by_key(|thread| thread.last);
    }

    let mut rows = Vec::with_capacity(shown.len());
    for (thread, Thread { tops, .. }) in threads.into_iter().enumerate() {
        let mut above: Option<&str> = None;
        // Each message with its branch, and what the ones below it start with.
        let mut next: Vec<(usize, String, String)> = if let [top] = tops[..] {
            vec![(top, String::new(), String::new())]
        } else {
            let mut branches = branches("", &tops);
            // Nothing is above the first one.
            if let Some((_, tree, _)) = branches.last_mut() {
                *tree = "┌─>".to_string();
            }
            branches
        };
        while let Some((position, tree, indent)) = next.pop() {
            let index = shown[position];
            let subject = base_subject(&messages[index].subject);
            rows.push(ListRow {
                index,
                thread,
                parent: parents[position],
                tree,
                same_subject: above.is_some_and(|above| above.eq_ignore_ascii_case(subject)),
                folded: Vec::new(),
            });
            above = Some(subject);
            next.extend(branches(&indent, &children[position]));
        }
    }
    rows
}

/// Fold the threads that `is_folded` into a row for their latest message.
pub(crate) fn fold(rows: &[ListRow], is_folded: impl Fn(&[ListRow]) -> bool) -> Vec<ListRow> {
    let mut result = Vec::with_capacity(rows.len());
    for thread in rows.chunk_by(|a, b| a.thread == b.thread) {
        // They are in the mailbox in the order they arrived.
        let latest = thread.iter().map(|row| row.index).max();
        match latest {
            Some(latest) if thread.len() > 1 && is_folded(thread) => {
                let all = thread.iter().map(|row| row.index);
                result.push(ListRow {
                    index: latest,
                    thread: thread[0].thread,
                    folded: all.filter(|index| *index != latest).collect(),
                    ..ListRow::default()
                });
            }
            _ => result.extend_from_slice(thread),
        }
    }
    result
}

/// Whether `rows` are nothing but the mailbox as it is.
pub(crate) fn is_plain(rows: &[ListRow]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(at, row)| row.index == at && row.tree.is_empty() && row.folded.is_empty())
}

#[derive(Default)]
struct Thread {
    /// The messages that answer none of the others.
    tops: Vec<usize>,
    last: usize,
}

/// The thread of the open message, with what is in other folders.
#[derive(Default)]
pub(crate) struct WholeThread {
    pub(crate) messages: Vec<Message>,
    /// Which of `messages` the open mailbox lists.
    pub(crate) listed: Vec<bool>,
    /// The thread, with `index` being the place in `messages`.
    rows: Vec<ListRow>,
}

impl WholeThread {
    /// The thread of the message `open`, out of the messages in a mailbox, whose
    /// threads are `threads`, and those `found` elsewhere.
    ///
    /// What is in both is taken from the mailbox.
    pub(crate) fn new(
        mailbox: &[Message],
        threads: &[ListRow],
        found: &[Message],
        open: MessageId,
        order: ThreadOrder,
    ) -> Self {
        let found_ids: HashSet<MessageId> = found.iter().map(|message| message.id).collect();
        // Those found, and those they answer.
        let found_headers: HashSet<&str> = found
            .iter()
            .flat_map(|message| message.thread.id.iter().chain(&message.thread.ancestors))
            .map(String::as_str)
            .collect();
        let belongs = |row: &ListRow| {
            let Message { id, thread, .. } = &mailbox[row.index];
            *id == open
                || found_ids.contains(id)
                || (thread.id.iter().chain(&thread.ancestors))
                    .any(|id| found_headers.contains(id.as_str()))
        };
        // Threads that are apart in the mailbox can be one with what was found.
        let mut here: Vec<usize> = threads
            .chunk_by(|a, b| a.thread == b.thread)
            .filter(|thread| thread.iter().any(belongs))
            .flatten()
            .map(|row| row.index)
            .collect();
        here.sort_unstable();

        let mut messages: Vec<Message> = here.iter().map(|&at| mailbox[at].clone()).collect();
        let listed_count = messages.len();
        for message in found {
            if !messages.iter().any(|known| is_copy(known, message)) {
                messages.push(message.clone());
            }
        }
        let mut entries: Vec<(Message, bool)> = messages
            .into_iter()
            .enumerate()
            .map(|(at, message)| (message, at < listed_count))
            .collect();
        // The mailbox has an order of its own, which says nothing about the
        // messages that are not in it.
        if entries.len() > listed_count {
            entries.sort_by_key(|(message, _)| message.sent);
        }
        let (messages, listed): (Vec<_>, Vec<_>) = entries.into_iter().unzip();

        let everything: Vec<usize> = (0..messages.len()).collect();
        let rows = arrange(&messages, &everything, order)
            .chunk_by(|a, b| a.thread == b.thread)
            .find(|thread| thread.iter().any(|row| messages[row.index].id == open))
            .map(<[ListRow]>::to_vec)
            .unwrap_or_default();
        Self {
            messages,
            listed,
            rows,
        }
    }

    /// The part of it around the message `open`, in `max_rows` or less.
    pub(crate) fn map(&self, open: MessageId, max_rows: usize) -> Option<ThreadMap> {
        let row = self.rows.get(self.position(open)?)?;
        ThreadMap::new(&self.rows, row.index, max_rows)
    }

    /// The message `offset` further on than the message `from`.
    pub(crate) fn beside(&self, from: MessageId, offset: isize) -> Option<MessageId> {
        let at = self.position(from)?.checked_add_signed(offset)?;
        Some(self.messages[self.rows.get(at)?.index].id)
    }

    /// The first message that the open mailbox lists.
    pub(crate) fn first_listed(&self) -> Option<MessageId> {
        let mut places = self.rows.iter().map(|row| row.index);
        let first = places.find(|&at| self.listed[at])?;
        Some(self.messages[first].id)
    }

    fn position(&self, id: MessageId) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| self.messages[row.index].id == id)
    }
}

/// Whether both are the same message, if maybe in different folders.
fn is_copy(a: &Message, b: &Message) -> bool {
    a.id == b.id
        || match (&a.thread.id, &b.thread.id) {
            (None, None) => a.sent == b.sent && a.size == b.size,
            (a, b) => a == b,
        }
}

/// The open message with what is around it in its thread.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ThreadMap {
    /// Where in the thread the message is, counting from one.
    pub(crate) place: usize,
    pub(crate) count: usize,
    pub(crate) rows: Vec<MapRow>,
    /// How many messages before the open one are left out, and how many after.
    pub(crate) more_before: usize,
    pub(crate) more_after: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MapRow {
    pub(crate) tree: String,
    /// The message, by its place in what the thread was made from.
    pub(crate) index: usize,
    /// Whether it is the open one.
    pub(crate) open: bool,
}

impl ThreadMap {
    /// The map for the message `index` in its `thread`, in `max_rows` or less.
    /// There is none for a message on its own, or without room for another.
    pub(crate) fn new(thread: &[ListRow], index: usize, max_rows: usize) -> Option<Self> {
        let place = thread.iter().position(|row| row.index == index)?;
        let count = thread.len();
        if count < 2 || max_rows < 2 {
            return None;
        }
        let mut shown: Vec<usize> = if count <= max_rows {
            (0..count).collect()
        } else {
            let mut nearest = nearest(thread, place);
            nearest.truncate(max_rows);
            nearest
        };
        shown.sort_unstable();

        // What all of them are indented by says nothing here, and neither does
        // the branch to a message that has the others below it.
        let depth = |place: usize| thread[place].tree.chars().count() / 2;
        let top = shown.iter().map(|&place| depth(place)).min().unwrap_or(0);
        let is_alone = shown.iter().filter(|&&place| depth(place) == top).count() == 1;
        let indent = if is_alone { top } else { top.saturating_sub(1) } * 2;
        let rows = shown
            .iter()
            .map(|&at| MapRow {
                tree: if is_alone && depth(at) == top {
                    String::new()
                } else {
                    thread[at].tree.chars().skip(indent).collect()
                },
                index: thread[at].index,
                open: at == place,
            })
            .collect();
        Some(Self {
            place: place + 1,
            count,
            rows,
            more_before: place - shown.iter().filter(|&&at| at < place).count(),
            more_after: count - place - shown.iter().filter(|&&at| at >= place).count(),
        })
    }

    /// Make the tree narrower, if any row has more of it than `room` says, which
    /// has the columns for each of them.
    ///
    /// All rows change in the same way, as the lines between them have to meet.
    pub(crate) fn fit(&mut self, room: &[usize]) {
        let width = |row: &MapRow| row.tree.chars().count();
        let fits = |rows: &[MapRow]| rows.iter().zip(room).all(|(row, &room)| width(row) <= room);
        if fits(&self.rows) {
            return;
        }
        // One column for each level instead of two: `└>`.
        for row in &mut self.rows {
            row.tree = row.tree.chars().step_by(2).collect();
        }
        if fits(&self.rows) {
            return;
        }

        // Still too deep, so leave out levels on the left, but not so many that
        // the open message loses what is above it, and then on the right.
        let room = room.iter().copied().min().unwrap_or(0);
        let widest = self.rows.iter().map(width).max().unwrap_or(0);
        let open = self.rows.iter().find(|row| row.open).map_or(0, width);
        let cut = (widest - room).min(open.saturating_sub(room / 2 + 1));
        for row in &mut self.rows {
            let width = width(row);
            if cut > 0 && width <= cut + 1 {
                row.tree = "…".to_string();
            } else if width - cut > room {
                let start = row.tree.chars().skip(cut);
                row.tree = start.take(room.saturating_sub(1)).chain(['…']).collect();
            } else {
                row.tree = row.tree.chars().skip(cut).collect();
            }
        }
    }
}

/// The places in `thread` of a message and those right around it: what it
/// answers, the answers to it and the other answers next to it, starting with
/// what matters most.  The rest of the thread comes after that, from near to far.
fn nearest(thread: &[ListRow], place: usize) -> Vec<usize> {
    let row = &thread[place];
    let parent_of = |row: &ListRow| {
        let parent = row.parent?;
        thread.iter().position(|row| row.index == parent)
    };
    let parent = parent_of(row);
    let grandparent = parent.and_then(|parent| parent_of(&thread[parent]));
    let mut children = (0..thread.len()).filter(|&at| thread[at].parent == Some(row.index));
    let is_sibling = |at: &usize| thread[*at].parent == row.parent;
    let mut after = (place + 1..thread.len()).filter(is_sibling);
    let mut before = (0..place).rev().filter(is_sibling);

    let mut found = vec![place];
    found.extend(parent);
    let mut grandparent = grandparent;
    loop {
        let round = [children.next(), after.next(), before.next()];
        if round.iter().all(Option::is_none) {
            break;
        }
        found.extend(round.into_iter().flatten());
        found.extend(grandparent.take());
    }
    found.extend(grandparent);

    let mut rest: Vec<usize> = (0..thread.len()).filter(|at| !found.contains(at)).collect();
    // Of two that are just as far away, the later one.
    rest.sort_by_key(|&at| (at.abs_diff(place), at < place));
    found.extend(rest);
    found
}

/// `siblings` with their branches, the last one first.
fn branches(indent: &str, siblings: &[usize]) -> Vec<(usize, String, String)> {
    siblings
        .iter()
        .rev()
        .enumerate()
        .map(|(after, &position)| {
            let (corner, below) = if after == 0 {
                ("└─>", "  ")
            } else {
                ("├─>", "│ ")
            };
            (
                position,
                format!("{indent}{corner}"),
                format!("{indent}{below}"),
            )
        })
        .collect()
}

/// Everything that has a `Message-ID`, whether the message is there or not.
#[derive(Default)]
struct Nodes<'a> {
    by_id: HashMap<&'a str, usize>,
    messages: Vec<Option<usize>>,
    parents: Vec<Option<usize>>,
}

impl<'a> Nodes<'a> {
    fn add(&mut self, message: Option<usize>) -> usize {
        self.messages.push(message);
        self.parents.push(None);
        self.messages.len() - 1
    }

    fn add_message(&mut self, position: usize, id: Option<&'a str>) -> usize {
        let node = self.add(Some(position));
        if let Some(id) = id {
            // Of two copies, the first one gets the answers.
            self.by_id.entry(id).or_insert(node);
        }
        node
    }

    fn with_id(&mut self, id: &'a str) -> usize {
        if let Some(&node) = self.by_id.get(id) {
            return node;
        }
        let node = self.add(None);
        self.by_id.insert(id, node);
        node
    }

    /// Put `child` below `parent`, unless that would make a circle.
    fn link(&mut self, child: usize, parent: usize) {
        let mut above = Some(parent);
        while let Some(node) = above {
            if node == child {
                return;
            }
            above = self.parents[node];
        }
        self.parents[child] = Some(parent);
    }
}

/// `subject` without the prefixes that mark an answer.
fn base_subject(subject: &str) -> &str {
    let mut rest = subject.trim();
    while let Some(shorter) = without_reply_prefix(rest) {
        rest = shorter;
    }
    rest
}

fn without_reply_prefix(subject: &str) -> Option<&str> {
    let (prefix, rest) = subject.split_once(':')?;
    // Some count: `Re[2]:`.
    let word = match prefix.split_once('[') {
        Some((word, count)) => {
            let count = count.strip_suffix(']')?;
            count
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then_some(word)?
        }
        None => prefix,
    };
    ["re", "aw", "sv", "antw"]
        .iter()
        .any(|known| word.trim().eq_ignore_ascii_case(known))
        .then(|| rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MessageStatus, ThreadIds};
    use time::OffsetDateTime;

    /// A message called `id` that comes after `ancestors`.
    fn message(id: &str, ancestors: &[&str], subject: &str) -> Message {
        Message {
            id: 0,
            sent: OffsetDateTime::UNIX_EPOCH,
            sender: String::new(),
            recipients: Vec::new(),
            subject: subject.to_string(),
            size: 0,
            starred: false,
            important: false,
            answered: false,
            forwarded: false,
            draft: false,
            status: MessageStatus::Read,
            labels: Vec::new(),
            uid: 1,
            seq: 0,
            has_attachments: false,
            thread: ThreadIds::new(
                Some(id.to_string()).filter(|id| !id.is_empty()),
                ancestors.iter().map(|id| id.to_string()).collect(),
                Vec::new(),
            ),
            list_id: None,
        }
    }

    /// The list, as the tree and the ID of each message.
    fn drawn(messages: &[Message], order: ThreadOrder) -> Vec<String> {
        let shown: Vec<usize> = (0..messages.len()).collect();
        arrange(messages, &shown, order)
            .iter()
            .map(|row| {
                let id = messages[row.index].thread.id.as_deref().unwrap_or("?");
                format!("{}{id}", row.tree)
            })
            .collect()
    }

    #[test]
    fn answers_go_below_what_they_answer() {
        let messages = [
            message("a", &[], "Plan"),
            message("b", &["a"], "Re: Plan"),
            message("x", &[], "Other"),
            message("c", &["a", "b"], "Re: Plan"),
            message("d", &["a"], "Re: Plan"),
            message("e", &["a", "b"], "Re: Plan"),
        ];
        assert_eq!(
            drawn(&messages, ThreadOrder::Latest),
            ["x", "a", "├─>b", "│ ├─>c", "│ └─>e", "└─>d"]
        );
        assert_eq!(
            drawn(&messages, ThreadOrder::First),
            ["a", "├─>b", "│ ├─>c", "│ └─>e", "└─>d", "x"]
        );
    }

    #[test]
    fn a_missing_message_holds_its_answers_together() {
        let siblings = [
            message("b", &["gone"], "Re: Plan"),
            message("x", &[], "Other"),
            message("c", &["gone", "b"], "Re: Plan"),
            message("d", &["gone", "also gone"], "Re: Plan"),
        ];
        assert_eq!(
            drawn(&siblings, ThreadOrder::Latest),
            ["x", "┌─>b", "│ └─>c", "└─>d"]
        );

        // One in the middle is skipped, and a lone answer is just a message.
        let gap = [
            message("a", &[], "Plan"),
            message("c", &["a", "gone"], "Re: Plan"),
            message("z", &["unknown"], "Re: Else"),
        ];
        assert_eq!(drawn(&gap, ThreadOrder::Latest), ["a", "└─>c", "z"]);
    }

    #[test]
    fn answers_may_arrive_first() {
        let messages = [message("b", &["a"], "Re: Plan"), message("a", &[], "Plan")];
        assert_eq!(drawn(&messages, ThreadOrder::Latest), ["a", "└─>b"]);
    }

    #[test]
    fn nonsense_does_not_lose_messages() {
        let circle = [
            message("a", &["b"], "A"),
            message("b", &["a"], "B"),
            message("c", &["c"], "C"),
        ];
        assert_eq!(drawn(&circle, ThreadOrder::Latest).len(), 3);

        // Neither do two copies of a message, or several without an ID.
        let copies = [
            message("a", &[], "A"),
            message("a", &[], "A"),
            message("b", &["a"], "Re: A"),
            message("", &[], "A"),
            message("", &[], "A"),
        ];
        assert_eq!(
            drawn(&copies, ThreadOrder::First),
            ["a", "└─>b", "a", "?", "?"]
        );
    }

    #[test]
    fn a_long_thread_is_arranged_in_reasonable_time() {
        let ids: Vec<String> = (0..500).map(|id| id.to_string()).collect();
        let messages: Vec<Message> = (0..ids.len())
            .map(|at| {
                let ancestors: Vec<&str> = ids[..at].iter().map(String::as_str).collect();
                message(&ids[at], &ancestors, "Long")
            })
            .collect();
        let rows = drawn(&messages, ThreadOrder::Latest);
        assert_eq!(rows.len(), 500);
        assert!(rows[499].ends_with("└─>499"));
    }

    #[test]
    fn a_subject_is_shown_where_it_changes() {
        let messages = [
            message("a", &[], "Plan"),
            message("b", &["a"], "RE: Re[2]: plan"),
            message("c", &["a", "b"], "New plan (was: Plan)"),
            message("d", &["a", "b", "c"], "AW: New plan (was: Plan)"),
            message("x", &[], "New plan (was: Plan)"),
        ];
        let rows = arrange(&messages, &[0, 1, 2, 3, 4], ThreadOrder::Latest);
        let same: Vec<bool> = rows.iter().map(|row| row.same_subject).collect();
        assert_eq!(same, [false, true, false, true, false]);
    }

    /// The map for `id`, a line for each row.
    fn map(messages: &[Message], id: &str, max_rows: usize) -> Vec<String> {
        let shown: Vec<usize> = (0..messages.len()).collect();
        let rows = arrange(messages, &shown, ThreadOrder::Latest);
        let name = |index: usize| messages[index].thread.id.clone().unwrap();
        let index = shown.iter().position(|&index| name(index) == id).unwrap();
        let thread = rows
            .chunk_by(|a, b| a.thread == b.thread)
            .find(|thread| thread.iter().any(|row| row.index == index))
            .unwrap();
        let Some(map) = ThreadMap::new(thread, index, max_rows) else {
            return Vec::new();
        };
        let mut lines: Vec<String> = map
            .rows
            .iter()
            .map(|row| {
                let name = name(row.index);
                let name = if row.open { format!("[{name}]") } else { name };
                format!("{}{name}", row.tree)
            })
            .collect();
        assert!(lines.len() <= max_rows);
        lines.push(format!("+{} +{}", map.more_before, map.more_after));
        lines
    }

    #[test]
    fn the_map_shows_what_is_around_a_message() {
        let messages = [
            message("a", &[], "A"),
            message("b", &["a"], "A"),
            message("c", &["b"], "A"),
            message("d1", &["c"], "A"),
            message("d2", &["c"], "A"),
            message("d3", &["c"], "A"),
            message("e1", &["d2"], "A"),
            message("e2", &["d2"], "A"),
            message("f", &["e1"], "A"),
        ];
        // All of it, if there is room.
        assert_eq!(map(&messages, "d2", 9).len(), 10);
        assert_eq!(map(&messages, "d2", 9)[9], "+0 +0");
        assert_eq!(
            map(&messages, "d2", 7),
            [
                "b",
                "└─>c",
                "  ├─>d1",
                "  ├─>[d2]",
                "  │ ├─>e1",
                "  │ └─>e2",
                "  └─>d3",
                "+1 +1"
            ]
        );
        assert_eq!(
            map(&messages, "d2", 5),
            ["c", "├─>d1", "├─>[d2]", "│ ├─>e1", "└─>d3", "+2 +2"]
        );
        assert_eq!(
            map(&messages, "d2", 3),
            ["c", "├─>[d2]", "│ ├─>e1", "+3 +3"]
        );
        assert_eq!(map(&messages, "d2", 2), ["c", "├─>[d2]", "+3 +4"]);
        assert!(map(&messages, "d2", 1).is_empty());
        assert_eq!(map(&messages, "a", 2), ["[a]", "└─>b", "+0 +7"]);
        assert_eq!(map(&messages, "f", 3), ["d2", "├─>e1", "│ └─>[f]", "+4 +2"]);
    }

    #[test]
    fn the_map_of_a_long_thread_is_full() {
        let messages = [
            message("a", &[], "A"),
            message("b", &["a"], "A"),
            message("c", &["b"], "A"),
            message("d", &["c"], "A"),
            message("e", &["d"], "A"),
            message("f", &["e"], "A"),
        ];
        assert_eq!(
            map(&messages, "a", 4),
            ["[a]", "└─>b", "  └─>c", "    └─>d", "+0 +2"]
        );
        assert_eq!(
            map(&messages, "f", 4),
            ["c", "└─>d", "  └─>e", "    └─>[f]", "+2 +0"]
        );
        assert_eq!(
            map(&messages, "c", 5),
            ["a", "└─>b", "  └─>[c]", "    └─>d", "      └─>e", "+0 +1"]
        );
    }

    #[test]
    fn the_lines_of_a_narrow_map_still_meet() {
        let messages = [
            message("a", &[], "A"),
            message("b", &["a"], "A"),
            message("c", &["b"], "A"),
            message("d1", &["c"], "A"),
            message("e", &["d1"], "A"),
            message("f", &["e"], "A"),
            message("g", &["f"], "A"),
            message("d2", &["c"], "A"),
        ];
        let shown: Vec<usize> = (0..messages.len()).collect();
        let thread = arrange(&messages, &shown, ThreadOrder::Latest);
        let fitted = |open: usize, room: &[usize]| -> Vec<String> {
            let mut map = ThreadMap::new(&thread, open, 9).unwrap();
            map.fit(room);
            let name = |row: &MapRow| messages[row.index].thread.id.clone().unwrap();
            let rows = map.rows.iter();
            rows.map(|row| format!("{}{}", row.tree, name(row)))
                .collect()
        };

        let wide = [
            "a",
            "└─>b",
            "  └─>c",
            "    ├─>d1",
            "    │ └─>e",
            "    │   └─>f",
            "    │     └─>g",
            "    └─>d2",
        ];
        assert_eq!(fitted(0, &[13; 8]), wide);
        let narrow = [
            "a",
            "└>b",
            " └>c",
            "  ├>d1",
            "  │└>e",
            "  │ └>f",
            "  │  └>g",
            "  └>d2",
        ];
        assert_eq!(fitted(0, &[12; 8]), narrow);
        assert_eq!(fitted(0, &[7; 8]), narrow);
        // A single row without the room is enough.
        assert_eq!(fitted(0, &[13, 13, 13, 6, 13, 13, 13, 13]), narrow);

        // Without the levels that are too far away from the open message.
        assert_eq!(
            fitted(0, &[4; 8]),
            [
                "a",
                "└>b",
                " └>c",
                "  ├>d1",
                "  │…e",
                "  │…f",
                "  │…g",
                "  └>d2"
            ]
        );
        assert_eq!(
            fitted(6, &[4; 8]),
            ["…a", "…b", "…c", "…d1", "└>e", " └>f", "  └>g", "…d2"]
        );
        assert_eq!(
            fitted(4, &[4; 8]),
            ["…a", "…b", "…c", "├>d1", "│└>e", "│ └>f", "│  …g", "└>d2"]
        );
    }

    #[test]
    fn the_map_does_without_the_first_message() {
        let messages = [
            message("x", &["gone"], "A"),
            message("y", &["gone"], "A"),
            message("z", &["gone"], "A"),
            message("alone", &[], "B"),
        ];
        assert_eq!(map(&messages, "y", 3), ["┌─>x", "├─>[y]", "└─>z", "+0 +0"]);
        assert_eq!(map(&messages, "y", 2), ["├─>[y]", "└─>z", "+1 +0"]);
        assert!(map(&messages, "alone", 9).is_empty());
        assert_eq!(map(&messages[..2], "y", 2), ["┌─>x", "└─>[y]", "+0 +0"]);
    }

    #[test]
    fn a_thread_is_whole_with_what_is_in_other_folders() {
        let at = |minute: i64, message: Message| Message {
            id: minute as MessageId + 1,
            sent: OffsetDateTime::UNIX_EPOCH + time::Duration::minutes(minute),
            ..message
        };
        let root = at(0, message("root", &[], "A"));
        let first = at(1, message("first", &["root"], "A"));
        let mine = at(2, message("mine", &["root"], "A"));
        let reply = at(3, message("reply", &["mine"], "A"));
        let other = at(4, message("other", &[], "B"));
        // The answer to `mine` says nothing about `root`, so in the mailbox it
        // is a thread of its own.
        let mailbox = [first.clone(), reply.clone(), other.clone()];
        let threads = arrange(&mailbox, &[0, 1, 2], ThreadOrder::Latest);
        let whole = |found: &[Message], open: &Message| {
            let whole = WholeThread::new(&mailbox, &threads, found, open.id, ThreadOrder::Latest);
            let rows = whole.rows.iter().map(|row| {
                let name = whole.messages[row.index].thread.id.as_deref().unwrap();
                let mark = if whole.listed[row.index] { "" } else { "*" };
                format!("{}{name}{mark}", row.tree)
            });
            (rows.collect::<Vec<_>>(), whole)
        };

        assert_eq!(whole(&[], &reply).0, ["reply"]);
        // The copy of `first` has another id, being in another folder.
        let copy = Message {
            id: 99,
            ..first.clone()
        };
        let found = [root.clone(), copy, mine.clone(), reply.clone()];
        for open in [&first, &reply, &mine] {
            let (rows, whole) = whole(&found, open);
            assert_eq!(rows, ["root*", "├─>first", "└─>mine*", "  └─>reply"]);
            assert_eq!(whole.first_listed(), Some(first.id));
            assert_eq!(whole.beside(root.id, 1), Some(first.id));
            assert_eq!(whole.beside(reply.id, 1), None);
            assert_eq!(whole.beside(root.id, -1), None);
            assert_eq!(whole.map(open.id, 9).unwrap().count, 4);
        }
        assert_eq!(whole(&found, &other).0, ["other"]);
    }

    #[test]
    fn a_folded_thread_is_one_row() {
        let messages = [
            message("a", &[], "Plan"),
            message("b", &["a"], "Re: Plan"),
            message("x", &[], "Other"),
        ];
        let rows = arrange(&messages, &[0, 1, 2], ThreadOrder::Latest);
        assert!(!is_plain(&rows));
        let folded = fold(&rows, |_| true);
        assert_eq!(folded.len(), 2);
        assert_eq!((folded[0].index, &folded[0].folded[..]), (1, &[0][..]));
        assert!(folded[1].folded.is_empty(), "there is nothing to fold");
        assert_eq!(fold(&rows, |_| false), rows);

        let rows = arrange(&messages, &[0, 2], ThreadOrder::Latest);
        assert_eq!(rows.iter().map(|row| row.index).collect::<Vec<_>>(), [0, 2]);
        assert!(is_plain(&arrange(
            &messages[..1],
            &[0],
            ThreadOrder::Latest
        )));
    }
}
