//! Threads: the messages of a mailbox, arranged by which one answers which.
//!
//! This is the algorithm of <https://www.jwz.org/doc/threading.html>, without
//! the step that guesses by subject: only `References` and `In-Reply-To` count.
//! A message that is referred to but not in the mailbox still holds the answers
//! to it together.  The tree is drawn the way Mutt does it.

use crate::model::Message;
use std::collections::HashMap;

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

/// How the message list deals with threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadSettings {
    /// Whether the list shows threads, rather than messages as they arrived.
    pub enabled: bool,
    pub order: ThreadOrder,
    /// Whether threads start out folded.
    pub folded: bool,
}

impl Default for ThreadSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            order: ThreadOrder::default(),
            folded: false,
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

/// Fold the threads that `is_folded` into their first row.
pub(crate) fn fold(rows: &[ListRow], is_folded: impl Fn(&[ListRow]) -> bool) -> Vec<ListRow> {
    let mut result = Vec::with_capacity(rows.len());
    for thread in rows.chunk_by(|a, b| a.thread == b.thread) {
        if thread.len() > 1 && is_folded(thread) {
            result.push(ListRow {
                index: thread[0].index,
                thread: thread[0].thread,
                folded: thread[1..].iter().map(|row| row.index).collect(),
                ..ListRow::default()
            });
        } else {
            result.extend_from_slice(thread);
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
    /// The message, by its place in the mailbox.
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
}

/// The places in `thread` of a message and those right around it: what it
/// answers, the answers to it and the other answers next to it, starting with
/// what matters most.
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
        assert_eq!((folded[0].index, &folded[0].folded[..]), (0, &[1][..]));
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
