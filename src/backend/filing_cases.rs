//! What becomes of a message that is archived or moved, for every backend to be
//! held against.  `docs/reading.md` has the same as a table.

use crate::model::{ActionType, Folder, MailboxKind};
use MailboxKind::{AllMail, Archive, Drafts, Inbox, Sent, Spam, Starred, Trash};

/// Two folders of the user's own.
pub(super) fn work() -> MailboxKind {
    MailboxKind::Folder(Folder::intern("Work", "Work"))
}

pub(super) fn home() -> MailboxKind {
    MailboxKind::Folder(Folder::intern("Home", "Home"))
}

/// What the user does with a message.
#[derive(Clone, Copy, Debug)]
pub(super) enum Key {
    /// `y`
    Archive,
    /// `m`
    Move(MailboxKind),
    /// `l`, to remove the label of the open folder
    Unlabel,
}

#[derive(Debug)]
pub(super) struct Case {
    pub(super) key: Key,
    /// The folder that is open.
    pub(super) view: MailboxKind,
    /// The folders the message is in.  With labels, `Archive` stands for being
    /// in no other.
    pub(super) before: Vec<MailboxKind>,
    pub(super) after: Vec<MailboxKind>,
    /// Whether the message is still listed in `view`.
    pub(super) stays: bool,
}

impl Case {
    pub(super) fn action(&self) -> ActionType {
        match self.key {
            Key::Archive => ActionType::Archive,
            Key::Move(to) => ActionType::moving(self.view, to, false),
            Key::Unlabel => ActionType::RemoveLabel(self.view),
        }
    }
}

const STAYS: bool = true;
const LEAVES: bool = false;

fn case(
    key: Key,
    view: MailboxKind,
    before: &[MailboxKind],
    after: &[MailboxKind],
    stays: bool,
) -> Case {
    Case {
        key,
        view,
        before: before.to_vec(),
        after: after.to_vec(),
        stays,
    }
}

/// A message can be in several folders.
pub(super) fn with_labels() -> Vec<Case> {
    let (work, home) = (work(), home());
    let archive =
        |view, before: &[_], after: &[_], stays| case(Key::Archive, view, before, after, stays);
    let to = |target, view, before: &[_], after: &[_], stays| {
        case(Key::Move(target), view, before, after, stays)
    };
    vec![
        // Archiving is about the inbox, and nothing else.
        archive(Inbox, &[Inbox], &[Archive], LEAVES),
        archive(Inbox, &[Inbox, work], &[work], LEAVES),
        archive(work, &[Inbox, work], &[work], STAYS),
        archive(work, &[work], &[work], STAYS),
        archive(Sent, &[Inbox, Sent], &[Sent], STAYS),
        archive(Sent, &[Sent], &[Sent], STAYS),
        archive(Starred, &[Inbox], &[Archive], STAYS),
        archive(AllMail, &[Inbox], &[Archive], STAYS),
        archive(AllMail, &[Inbox, work], &[work], STAYS),
        archive(Trash, &[Trash], &[Archive], LEAVES),
        archive(Spam, &[Spam], &[Archive], LEAVES),
        // Moving takes the label of the view away.
        to(home, Inbox, &[Inbox], &[home], LEAVES),
        to(home, Inbox, &[Inbox, work], &[work, home], LEAVES),
        to(home, work, &[work], &[home], LEAVES),
        to(home, work, &[Inbox, work], &[Inbox, home], LEAVES),
        to(home, Sent, &[Sent], &[home], LEAVES),
        to(home, Trash, &[Trash], &[home], LEAVES),
        to(home, Spam, &[Spam], &[home], LEAVES),
        // These are no label, so it is the inbox that the message leaves.
        to(home, AllMail, &[Archive], &[home], STAYS),
        to(home, AllMail, &[work], &[work, home], STAYS),
        to(home, AllMail, &[Sent], &[Sent, home], STAYS),
        to(home, AllMail, &[Inbox, work], &[work, home], STAYS),
        to(home, Starred, &[Inbox, work], &[work, home], STAYS),
        // The same goes for the folders that have a key.
        to(Inbox, work, &[work], &[Inbox], LEAVES),
        to(Inbox, Sent, &[Sent], &[Inbox], LEAVES),
        to(Inbox, AllMail, &[work], &[Inbox, work], STAYS),
        to(Inbox, AllMail, &[Archive], &[Inbox], STAYS),
        to(Inbox, Trash, &[Trash], &[Inbox], LEAVES),
        to(Archive, work, &[work], &[Archive], LEAVES),
        to(Archive, work, &[work, home], &[home], LEAVES),
        to(Archive, work, &[Inbox, work], &[Archive], LEAVES),
        to(Archive, Inbox, &[Inbox, work], &[work], LEAVES),
        // Removing the label of the open folder is about nothing else.
        case(Key::Unlabel, work, &[work], &[Archive], LEAVES),
        case(Key::Unlabel, work, &[work, home], &[home], LEAVES),
        case(Key::Unlabel, work, &[Inbox, work], &[Inbox], LEAVES),
        // Trash and Spam have a message to themselves.
        to(Trash, work, &[Inbox, work], &[Trash], LEAVES),
        to(Trash, AllMail, &[work], &[Trash], LEAVES),
        to(Spam, Inbox, &[Inbox, work], &[Spam], LEAVES),
    ]
}

/// A message is in one folder at a time, and always goes to another.
pub(super) fn with_folders() -> Vec<Case> {
    let (work, home) = (work(), home());
    let mut cases = Vec::new();
    for view in [Inbox, work, Sent, Drafts, Trash, Spam] {
        cases.push(case(Key::Archive, view, &[view], &[Archive], LEAVES));
    }
    for view in [Inbox, work, Sent, Drafts, Archive, Trash, Spam] {
        for target in [Inbox, home, Archive, Trash, Spam] {
            if target != view {
                cases.push(case(Key::Move(target), view, &[view], &[target], LEAVES));
            }
        }
    }
    cases
}
