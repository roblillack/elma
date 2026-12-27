use crate::clock;
use serde::{Deserialize, Serialize};
use std::{fmt, sync::Mutex};
use time::{Month, OffsetDateTime};

pub type MessageId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageStatus {
    /// Scheduled to be moved to a folder.
    Moved,
    Read,
    New,
    Deleted,
    Archived,
    PendingInbox,
    Spam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MailboxKind {
    Inbox,
    Starred,
    Important,
    Sent,
    Drafts,
    Archive,
    Spam,
    Trash,
    /// Everything but spam and what is in the trash, whichever folders it is
    /// in.  Only some backends list it, so it is not in [`Self::ALL`].
    AllMail,
    /// Any other folder or label on the account, picked by name.
    Folder(&'static Folder),
}

/// A folder or label of the user's own, one Elma knows by name rather than
/// by the role it plays.
///
/// Interned, so that [`MailboxKind`] stays `Copy`: a mailbox is passed around
/// and compared all over the client, and a `String` in one of its variants
/// would turn every one of those places into a clone.  An account has a
/// handful of folders and lists the same ones every time it is asked, so the
/// names kept alive for the rest of the process are bounded by what the user
/// actually has.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Folder {
    /// What the backend calls the folder: an IMAP name, a JMAP mailbox id.
    pub id: String,
    /// What the user calls it.
    pub name: String,
    /// Where the folder sits in the interner, for a backend that has to turn
    /// it into a number and back again.
    index: usize,
}

/// Every folder interned so far, in the order they were first seen.
static FOLDERS: Mutex<Vec<&'static Folder>> = Mutex::new(Vec::new());

impl Folder {
    /// The one folder with this `id` and `name`, made on first use.
    pub fn intern(id: &str, name: &str) -> &'static Folder {
        let mut folders = FOLDERS.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(folder) = folders
            .iter()
            .find(|folder| folder.id == id && folder.name == name)
        {
            return folder;
        }
        let folder: &'static Folder = Box::leak(Box::new(Folder {
            id: id.to_string(),
            name: name.to_string(),
            index: folders.len(),
        }));
        folders.push(folder);
        folder
    }

    /// A small number standing for this folder for as long as the process
    /// runs; [`Folder::by_index`] turns it back.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The folder [`Folder::index`] gave `index` for.
    pub fn by_index(index: usize) -> Option<&'static Folder> {
        FOLDERS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(index)
            .copied()
    }
}

impl MailboxKind {
    pub const ALL: [MailboxKind; 8] = [
        MailboxKind::Inbox,
        MailboxKind::Starred,
        MailboxKind::Important,
        MailboxKind::Sent,
        MailboxKind::Drafts,
        MailboxKind::Archive,
        MailboxKind::Spam,
        MailboxKind::Trash,
    ];

    /// User-visible name for the mailbox.
    pub fn title(self) -> &'static str {
        match self {
            MailboxKind::Inbox => "Inbox",
            MailboxKind::Starred => "Starred",
            MailboxKind::Important => "Important",
            MailboxKind::Sent => "Sent",
            MailboxKind::Drafts => "Drafts",
            MailboxKind::Archive => "Archive",
            MailboxKind::Spam => "Spam",
            MailboxKind::Trash => "Trash",
            MailboxKind::AllMail => "All Mail",
            MailboxKind::Folder(folder) => &folder.name,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: MessageId,
    pub sent: OffsetDateTime,
    pub sender: String,
    pub recipients: Vec<String>,
    pub subject: String,
    pub size: usize,
    pub starred: bool,
    pub important: bool,
    pub answered: bool,
    pub forwarded: bool,
    /// Whether the server has it down as a draft: `\Draft` over IMAP, `$draft`
    /// over JMAP.
    pub draft: bool,
    pub status: MessageStatus,
    pub labels: Vec<String>,
    pub uid: u32,
    pub seq: u32,
    pub has_attachments: bool,
    pub thread: ThreadIds,
    /// The mailing list it came through, from `List-Id` without the angle
    /// brackets.
    pub list_id: Option<String>,
}

/// Where a message belongs in a thread, by `Message-ID` without the angle
/// brackets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadIds {
    /// The message itself.
    pub id: Option<String>,
    /// The messages that led to it, ending with the one it answers.
    pub ancestors: Vec<String>,
}

impl ThreadIds {
    /// More than this many ancestors are not worth keeping: the first one and
    /// the latest place the message just as well.
    const MAX_ANCESTORS: usize = 100;

    /// From what the headers `Message-ID`, `References` and `In-Reply-To` say.
    pub fn new(id: Option<String>, references: Vec<String>, in_reply_to: Vec<String>) -> Self {
        let mut ancestors = references;
        if let Some(answered) = in_reply_to.into_iter().next()
            && !ancestors.contains(&answered)
        {
            ancestors.push(answered);
        }
        if ancestors.len() > Self::MAX_ANCESTORS {
            ancestors.drain(1..=ancestors.len() - Self::MAX_ANCESTORS);
        }
        Self { id, ancestors }
    }
}

impl Message {
    pub fn flag_string(&self) -> String {
        if self.is_placeholder() {
            return "    ".to_string();
        }

        let mut flags = [' ', ' ', ' ', ' '];

        flags[0] = match self.status {
            MessageStatus::Archived => 'A',
            MessageStatus::Deleted => 'D',
            MessageStatus::New => 'N',
            MessageStatus::Read => ' ',
            MessageStatus::PendingInbox => 'I',
            MessageStatus::Moved => 'M',
            MessageStatus::Spam => '!',
        };

        flags[1] = match (self.important, self.starred) {
            (false, false) => ' ',
            (false, true) => '*',
            (true, false) => '○',
            (true, true) => '⊛',
        };

        flags[2] = match (self.forwarded, self.answered) {
            (true, true) => '⇄',
            (true, false) => '→',
            (false, true) => '↩',
            (false, false) => ' ',
        };

        flags[3] = if self.has_attachments { '@' } else { ' ' };

        flags.into_iter().collect()
    }

    /// When the message was sent, in local time and without what goes without
    /// saying `now`.
    pub fn formatted_received(&self, now: OffsetDateTime) -> String {
        let sent = clock::to_local(self.sent);
        let month = short_month(sent.month());
        let day = sent.day();
        if sent.year() == clock::to_local(now).year() {
            let hour = sent.hour();
            let minute = sent.minute();
            format!("[{month} {day:02} {hour:02}:{minute:02}]")
        } else {
            let year = sent.year();
            format!("[{month} {day:02}, {year}]")
        }
    }

    pub fn recipients_display(&self) -> String {
        if self.recipients.is_empty() {
            "Unknown recipient".to_string()
        } else {
            self.recipients.join(", ")
        }
    }

    /// Whether it is labelled as being in the inbox, which Gmail calls `\Inbox`.
    pub fn is_in_inbox(&self) -> bool {
        self.labels
            .iter()
            .any(|name| name.trim_start_matches('\\') == MailboxKind::Inbox.title())
    }

    pub fn has_label(&self, label: MailboxKind) -> bool {
        self.labels.iter().any(|name| name == label.title())
    }

    /// Add `label` to what is listed as the labels of the message, or take it
    /// off there.
    pub fn set_label(&mut self, label: MailboxKind, is_set: bool) {
        if !is_set {
            self.labels.retain(|name| name != label.title());
        } else if !self.has_label(label) {
            self.labels.push(label.title().to_string());
        }
    }

    pub fn is_placeholder(&self) -> bool {
        self.uid == 0
    }
}

#[derive(Clone, Debug, Default)]
pub struct MessageContent {
    pub mailer: String,
    /// The body text, in the order of the message.  Attached files are not in
    /// here.
    pub parts: Vec<MessageContentPart>,
    pub attachments: Vec<MessageAttachment>,
    /// Recipients as addresses, each written so it parses back as a single
    /// mailbox: reopening a draft puts them straight into the compose fields.
    ///
    /// [`Message::recipients`] is for display and may hold nothing but a name;
    /// these are what the message is actually addressed to.
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    /// The headers a reply is addressed from, written like `to` above.
    ///
    /// `from` is here as well because [`Message::sender`] is for display, too.
    /// Each is empty when the message does not carry the header.
    pub from: Vec<String>,
    pub reply_to: Vec<String>,
    /// Where a list member asked follow-ups to go (`Mail-Followup-To`).  A
    /// reply-all goes to exactly these.
    pub mail_followup_to: Vec<String>,
    /// What the message is known by across all mailboxes, and what it answers:
    /// `Message-ID`, `In-Reply-To` and `References`, without angle brackets.
    /// A reply is threaded by these.
    pub message_id: Option<String>,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    /// The list's posting address, from `List-Post: <mailto:...>`.
    pub list_post: Option<String>,
    /// Every header as name and value, in the order of the message.  Values
    /// are decoded and on a single line.  Empty where they are not known.
    pub headers: Vec<(String, String)>,
    /// What OpenPGP had to say about the message, if it was signed or
    /// encrypted.  `None` for ordinary mail.
    pub security: Option<SecurityInfo>,
}

/// The outcome of decrypting and verifying a message, for the message view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecurityInfo {
    pub encryption: Option<EncryptionState>,
    pub signatures: Vec<SignatureState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncryptionState {
    /// Encrypted, and decrypted for display.
    Decrypted,
    /// Decrypted, but encrypted the way OpenPGP did before integrity
    /// protection: it could have been changed on the way without that
    /// showing.
    Unprotected,
    /// Encrypted, and could not be decrypted.
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureState {
    pub verdict: SignatureVerdict,
    /// The signer's user ID, when the key is known.
    pub signer: Option<String>,
    /// Fingerprint of the signing key, or its key ID when that is all the
    /// signature names.
    pub key: String,
    /// Whether the signing certificate carries the address the message claims
    /// to be from.  A good signature from somebody else's key is worth little.
    pub matches_sender: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignatureVerdict {
    Good,
    /// The signature does not match the content: tampered with, or broken in
    /// transit.
    Bad(String),
    /// Nobody in the keyring made this signature.
    UnknownKey,
    /// The key is known but can no longer vouch for anything.
    Unusable(String),
}

/// How a [`SecurityInfo`] should be presented, from reassuring to alarming.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SecurityLevel {
    Good,
    Uncertain,
    Bad,
}

impl SecurityInfo {
    pub fn is_empty(&self) -> bool {
        self.encryption.is_none() && self.signatures.is_empty()
    }

    pub fn was_encrypted(&self) -> bool {
        self.encryption.is_some()
    }

    pub fn level(&self) -> SecurityLevel {
        let encryption = match &self.encryption {
            Some(EncryptionState::Failed(_)) => SecurityLevel::Bad,
            Some(EncryptionState::Unprotected) => SecurityLevel::Uncertain,
            _ => SecurityLevel::Good,
        };
        self.signatures
            .iter()
            .map(SignatureState::level)
            .chain(std::iter::once(encryption))
            .max()
            .unwrap_or(SecurityLevel::Good)
    }

    /// One line for the message header.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        match &self.encryption {
            Some(EncryptionState::Decrypted) => parts.push("Encrypted".to_string()),
            Some(EncryptionState::Unprotected) => {
                parts.push("Encrypted in the old format without integrity protection".to_string())
            }
            Some(EncryptionState::Failed(reason)) => {
                parts.push(format!("Encrypted, cannot decrypt: {reason}"))
            }
            None => {}
        }
        parts.extend(self.signatures.iter().map(SignatureState::summary));
        if self.encryption.is_some() && self.signatures.is_empty() {
            parts.push("not signed".to_string());
        }
        parts.join("; ")
    }
}

impl SignatureState {
    pub fn level(&self) -> SecurityLevel {
        match self.verdict {
            SignatureVerdict::Good if self.matches_sender => SecurityLevel::Good,
            SignatureVerdict::Good | SignatureVerdict::UnknownKey => SecurityLevel::Uncertain,
            SignatureVerdict::Bad(_) | SignatureVerdict::Unusable(_) => SecurityLevel::Bad,
        }
    }

    pub fn summary(&self) -> String {
        let who = self.signer.as_deref().unwrap_or("unknown signer");
        let key = short_key(&self.key);
        match &self.verdict {
            SignatureVerdict::Good if self.matches_sender => {
                format!("Good signature from {who} ({key})")
            }
            SignatureVerdict::Good => {
                format!("Good signature from {who} ({key}), who is not the sender")
            }
            SignatureVerdict::Bad(reason) => format!("BAD signature by {who} ({key}): {reason}"),
            SignatureVerdict::UnknownKey => format!("Signed by unknown key {key}"),
            SignatureVerdict::Unusable(reason) => {
                format!("Signature by {who} ({key}) cannot be trusted: {reason}")
            }
        }
    }
}

/// The last sixteen hex digits of a fingerprint: the long key ID, which is
/// what people recognise and what fits in a header line.
fn short_key(key: &str) -> &str {
    let start = key.len().saturating_sub(16);
    key.get(start..).unwrap_or(key)
}

impl MessageContent {
    /// The first part of a type.
    #[cfg(test)]
    pub fn part(&self, content_type: &str) -> Option<&MessageContentPart> {
        self.parts
            .iter()
            .find(|part| part.content_type.eq_ignore_ascii_case(content_type))
    }

    /// The source of the calendar event the message comes with, if any.
    ///
    /// Mostly this is another version of the body, but some mailers attach it.
    pub fn calendar(&self) -> Option<&[u8]> {
        let in_parts = self
            .calendar_part()
            .map(|index| self.parts[index].content.as_slice());
        in_parts.or_else(|| {
            self.attachments
                .iter()
                .filter(|attachment| is_calendar(&attachment.mime_type))
                .find_map(|attachment| attachment.data.as_deref())
        })
    }

    /// Which of the parts the calendar event is, unless it is attached.
    pub fn calendar_part(&self) -> Option<usize> {
        self.parts
            .iter()
            .position(|part| is_calendar(&part.content_type))
    }

    /// The parts that make up the message as it is read, in order.
    pub fn body_parts(&self) -> impl Iterator<Item = &MessageContentPart> {
        self.parts.iter().filter(|part| !part.superseded)
    }
}

fn is_calendar(mime_type: &str) -> bool {
    let mime_type = mime_type.split(';').next().unwrap_or_default().trim();
    mime_type.eq_ignore_ascii_case("text/calendar")
        || mime_type.eq_ignore_ascii_case("application/ics")
}

#[derive(Clone, Debug)]
pub struct MessageAttachment {
    pub filename: Option<String>,
    pub mime_type: String,
    pub size: usize,
    /// Raw bytes of the attachment, if already fetched.
    ///
    /// Backends that deliver the full MIME payload up-front populate this.
    /// JMAP leaves it empty and exposes `blob_id` instead so callers can
    /// download the body on demand.
    pub data: Option<Vec<u8>>,
    /// Opaque backend identifier for fetching the attachment body later.
    pub blob_id: Option<String>,
    /// Whether the body displays this part itself, referencing it as `cid:…`.
    ///
    /// An embedded image is part of how the message reads, so it earns no
    /// attachment marker in the list and is not carried into a forward — but it
    /// is still a file, and the save dialog offers it like any other.
    pub inline: bool,
    /// What the body calls this part in a `cid:…`: its `Content-ID`, without
    /// angle brackets.
    pub content_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MessageContentPart {
    pub content_type: String,
    pub content: Vec<u8>,
    /// Whether another version of the same text is shown in its place: the
    /// plain text next to the HTML in a `multipart/alternative`.
    pub superseded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionType {
    Delete,
    Archive,
    /// Move from the mailbox the message is listed in to another one, which
    /// has no action of its own.
    MoveToFolder {
        from: MailboxKind,
        to: MailboxKind,
    },
    MoveToInboxUnread,
    MoveToInboxRead,
    MarkAsStarred,
    MarkAsUnstarred,
    MarkAsImportant,
    MarkAsRead,
    MarkAsUnread,
    MarkAsUnimportant,
    MarkAsAnswered,
    MarkAsForwarded,
    MoveToSpam,
    /// Put a label on the message, which stays where it is.
    AddLabel(MailboxKind),
    RemoveLabel(MailboxKind),
}

impl ActionType {
    /// What moves a message to `to` with the mailbox `view` open.
    ///
    /// It leaves the folder that is open.  In views that are no folder, such as
    /// All Mail, that is up to the backend.
    pub fn moving(view: MailboxKind, to: MailboxKind, is_unread: bool) -> Self {
        let is_left = matches!(
            view,
            MailboxKind::Folder(_) | MailboxKind::Sent | MailboxKind::Drafts
        );
        match to {
            MailboxKind::Trash => Self::Delete,
            MailboxKind::Spam => Self::MoveToSpam,
            MailboxKind::Archive if !is_left => Self::Archive,
            MailboxKind::Inbox if !is_left && is_unread => Self::MoveToInboxUnread,
            MailboxKind::Inbox if !is_left => Self::MoveToInboxRead,
            _ => Self::MoveToFolder { from: view, to },
        }
    }
}

#[derive(Clone, Debug)]
pub struct Action {
    pub action_type: ActionType,
    pub message_id: MessageId,
    pub original_status: Option<MessageStatus>,
}

impl Action {
    pub fn new(action_type: ActionType, message_id: MessageId) -> Self {
        Self {
            action_type,
            message_id,
            original_status: None,
        }
    }

    pub fn with_original_status(
        action_type: ActionType,
        message_id: MessageId,
        original_status: MessageStatus,
    ) -> Self {
        Self {
            action_type,
            message_id,
            original_status: Some(original_status),
        }
    }
}

pub fn format_size(bytes: usize) -> String {
    if bytes < 1000 {
        return format!("{:>3}B", bytes);
    }

    let mut value = bytes;
    for unit in ['K', 'M', 'G', 'T'] {
        if value < 10 * 1000 {
            let as_float = value as f64 / 1000.0;
            return format!("{:.1}{unit}", as_float);
        }
        value /= 1000;
        if value < 1000 {
            return format!("{:>3}{unit}", value);
        }
    }

    "????".to_string()
}

/// `sender` in as few letters as still tell people apart: `Ada L.` for
/// `Ada Lovelace <ada@example.com>`, and `ada` where there is no name.
pub fn short_sender(sender: &str) -> String {
    const MAX_WIDTH: usize = 16;
    let (name, address) = match sender.split_once('<') {
        Some((name, address)) => (name.trim().trim_matches('"').trim(), address),
        None if sender.contains('@') => ("", sender),
        None => (sender.trim(), ""),
    };
    let local_part = address.split(['@', '>']).next().unwrap_or_default().trim();
    // Some are listed as `Lovelace, Ada`.
    let (first, last) = match name.split_once(',') {
        Some((last, first)) => (first.trim(), last.trim()),
        None => match name.rsplit_once(' ') {
            Some((first, last)) => (first, last),
            None => (name, ""),
        },
    };
    let first = first.split_whitespace().next().unwrap_or(last);
    let initial = last
        .chars()
        .find(|ch| ch.is_alphanumeric())
        .filter(|ch| !ch.is_lowercase());
    let short = match initial {
        _ if name.is_empty() => local_part.to_string(),
        Some(initial) if first != last => format!("{first} {initial}."),
        _ => first.to_string(),
    };
    if short.chars().count() > MAX_WIDTH {
        return short.chars().take(MAX_WIDTH - 1).chain(['…']).collect();
    }
    short
}

pub fn padded_sender(sender: &str) -> String {
    let mut truncated = sender.chars().take(20).collect::<String>();
    let len = truncated.chars().count();
    for _ in len..20 {
        truncated.push(' ');
    }
    truncated
}

impl fmt::Display for MessageStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            MessageStatus::Read => "Read",
            MessageStatus::New => "New",
            MessageStatus::Deleted => "Deleted",
            MessageStatus::Archived => "Archived",
            MessageStatus::PendingInbox => "Pending inbox",
            MessageStatus::Moved => "Moved",
            MessageStatus::Spam => "Spam",
        };
        f.write_str(text)
    }
}

impl fmt::Display for MailboxKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.title())
    }
}

fn short_month(month: Month) -> &'static str {
    match month {
        Month::January => "Jan",
        Month::February => "Feb",
        Month::March => "Mar",
        Month::April => "Apr",
        Month::May => "May",
        Month::June => "Jun",
        Month::July => "Jul",
        Month::August => "Aug",
        Month::September => "Sep",
        Month::October => "Oct",
        Month::November => "Nov",
        Month::December => "Dec",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn senders_are_shortened() {
        for (sender, short) in [
            ("Ada Lovelace <ada@example.com>", "Ada L."),
            ("\"Lovelace, Ada\" <ada@example.com>", "Ada L."),
            ("Ada Maria Lovelace", "Ada L."),
            ("Ada <ada@example.com>", "Ada"),
            ("<ada@example.com>", "ada"),
            ("mira.tomassi@example.org", "mira.tomassi"),
            ("a.very.long.address@example.org", "a.very.long.add…"),
            ("Unknown sender", "Unknown"),
        ] {
            assert_eq!(short_sender(sender), short, "{sender}");
        }
    }

    #[test]
    fn what_a_message_answers_is_its_last_ancestor() {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let ancestors = |references: &[&str], in_reply_to: &[&str]| {
            ThreadIds::new(None, ids(references), ids(in_reply_to)).ancestors
        };
        assert_eq!(ancestors(&["a", "b"], &["b"]), ["a", "b"]);
        assert_eq!(ancestors(&["a"], &["b", "c"]), ["a", "b"]);
        assert_eq!(ancestors(&[], &["b"]), ["b"]);

        let many: Vec<String> = (0..1000).map(|id| id.to_string()).collect();
        let kept = ThreadIds::new(None, many, Vec::new()).ancestors;
        assert_eq!(kept.len(), 100);
        assert_eq!((kept[0].as_str(), kept[1].as_str()), ("0", "901"));
        assert_eq!(kept[99], "999");
    }

    #[test]
    fn a_folder_is_interned_once_per_id_and_name() {
        let first = Folder::intern("model-test-id", "Receipts");
        let again = Folder::intern("model-test-id", "Receipts");
        let renamed = Folder::intern("model-test-id", "Bills");

        assert!(std::ptr::eq(first, again));
        assert_ne!(first, renamed);
        assert!(std::ptr::eq(
            Folder::by_index(first.index()).unwrap(),
            first
        ));
        assert_eq!(MailboxKind::Folder(first).title(), "Receipts");
    }
}
