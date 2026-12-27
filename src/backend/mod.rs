//! Backend integration layer.
//!
//! The backend module defines the abstraction that the TUI uses to communicate with
//! different mail providers.  Backends expose a push-based event stream for mailbox
//! updates and a pull-based channel for action completion status.  The contract is
//! intentionally asynchronous so the UI thread never blocks on network or disk I/O.
//! See [`MailBackend`] for details about the required behaviour.

use crate::compose_body::Signature;
use crate::model::{Action, ActionType, MailboxKind, Message, MessageContent, MessageId};
use anyhow::Result;
use lettre::{
    Address as LettreAddress,
    message::{
        Mailbox as LettreMailbox, header::HeaderName as LettreHeaderName,
        header::HeaderValue as LettreHeaderValue,
    },
};
use std::{sync::mpsc::Receiver, time::Duration};

#[cfg(debug_assertions)]
mod debug_log;
#[cfg(test)]
mod filing_cases;
pub mod imap;
pub mod jmap;
pub(crate) mod mime;
pub mod mock;
pub mod oauth;
pub mod unavailable;
pub mod web;

/// A message has been sent, but there is no copy of it in the Sent folder.
#[derive(Debug)]
pub struct NotStored(pub String);

impl std::fmt::Display for NotStored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not saved to Sent: {}", self.0)
    }
}

impl std::error::Error for NotStored {}

/// Notifications that backends emit when something about the mailbox changes.
///
/// The UI subscribes to the channel returned by [`MailBackend::load_mailbox`] and keeps
/// its local state in sync with the events that arrive.
#[derive(Clone, Debug)]
pub enum BackendEvent {
    NewMessage(Message),
    MessageFlagsChanged(Message),
    MessageDeleted(MessageId),
    /// Background synchronisation has been failing long enough to be worth
    /// saying so, with a line for the status bar.
    ///
    /// Sent once per spell of trouble rather than once per failure.  A poll
    /// that fails because the machine is waking up or the network is changing
    /// is ordinary, and the retry behind it usually settles the matter before
    /// the user could have finished reading about it -- so backends absorb
    /// [`FAILURES_BEFORE_REPORT`] of them before this goes out.
    SyncTrouble(String),
    /// Background synchronisation is working again, after a
    /// [`BackendEvent::SyncTrouble`] said it was not.
    SyncRecovered,
    /// The cache is not in use, with a line for the status bar.  Everything
    /// works as it does without one.
    CacheTrouble(String),
}

/// How many consecutive failures a backend absorbs before it reports the
/// trouble through [`BackendEvent::SyncTrouble`].
///
/// With [`retry_backoff`] behind it the third failure lands some thirty
/// seconds after the first, plus whatever the attempts themselves took: long
/// enough that this is no longer a hiccup, short enough that the user has not
/// yet started wondering why no mail is arriving.
pub const FAILURES_BEFORE_REPORT: u32 = 3;

/// How long to wait before retrying background work that has failed `failures`
/// times in a row: ten seconds, then twenty, forty, and so on to a ceiling of
/// five minutes.
///
/// A fixed delay has to choose between hammering a server that is down and
/// taking its time over a hiccup that is already over.  Doubling serves both
/// ends: the first retry is quick enough that a poll dropped across a sleeping
/// network is picked straight back up, while an outage that lasts settles at
/// one attempt every five minutes instead of one every ten seconds for as long
/// as the client is running.
pub fn retry_backoff(failures: u32) -> Duration {
    const BASE: Duration = Duration::from_secs(10);
    const CEILING: Duration = Duration::from_secs(5 * 60);

    // Capped before the shift rather than after: `1 << 32` is undefined, and a
    // backend that has been failing for a day would otherwise reach it.
    let doublings = failures.saturating_sub(1).min(16);
    BASE.saturating_mul(1 << doublings).min(CEILING)
}

/// Result information for a committed action.
///
/// Backends must send one result per action passed to [`MailBackend::apply_actions`].
/// Successful operations report `Ok(())`; failures should capture the backend-specific
/// error text so the UI can surface it to the user.
#[derive(Clone, Debug)]
pub struct ActionStatus {
    pub action: Action,
    pub result: std::result::Result<(), String>,
}

/// Snapshot of a mailbox returned by [`MailBackend::load_mailbox`].
#[derive(Clone, Debug)]
pub struct MailboxSnapshot {
    /// Total number of messages currently present in the mailbox.
    pub total: usize,
    /// Messages that have been populated so far. Implementations may return a
    /// partial slice so the UI can start rendering immediately.
    pub messages: Vec<Message>,
}

/// How many matches of a search in all folders to list at most.
pub(crate) const MAX_FOUND: usize = 500;

/// What [`MailBackend::search_everywhere`] came up with.
#[derive(Clone, Debug, Default)]
pub struct FoundMessages {
    /// How many matches there are, of which `messages` may only be the latest.
    pub total: usize,
    /// The messages in the order a mailbox lists them, oldest first, each with
    /// the folder it is in.  Of several, that is the one that says most about
    /// what can be done to it: the inbox before the archive, and any of the
    /// standard ones before the account's own.
    pub messages: Vec<(Message, MailboxKind)>,
}

/// Data associated with an outgoing message created from the compose view.
#[derive(Clone, Debug, Default)]
pub struct OutgoingMessage {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub text_body: String,
    /// The same body as HTML, sent as the alternative to `text_body`.  `None`
    /// sends the plain text alone, for a recipient that wants no HTML -- a
    /// mailing list, most of all.
    pub html_body: Option<String>,
    pub attachments: Vec<OutgoingAttachment>,
    /// The messages this one answers, by their `Message-ID` without angle
    /// brackets, and the thread that led there, oldest first.
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    /// Sign with the sender's OpenPGP key.
    pub sign: bool,
    /// Encrypt to every recipient's OpenPGP key (and the sender's).
    pub encrypt: bool,
}

impl OutgoingMessage {
    /// How to protect this message on its way out from `from`, or into the
    /// Drafts folder with `draft`.
    pub(crate) fn protection(&self, from: &str, draft: bool) -> mime::Protection {
        mime::Protection {
            sign: self.sign,
            encrypt: self.encrypt,
            from: from.to_string(),
            recipients: self
                .to
                .iter()
                .chain(&self.cc)
                .chain(&self.bcc)
                .map(|addr| {
                    addr.parse::<LettreMailbox>()
                        .map(|mailbox| mailbox.email.to_string())
                        .unwrap_or_else(|_| addr.trim().to_string())
                })
                .collect(),
            draft,
        }
    }
}

/// A file attached to an outgoing message.
#[derive(Clone, Debug)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

impl OutgoingAttachment {
    pub fn size(&self) -> usize {
        self.data.len()
    }
}

/// What outgoing messages name as their mailer.
const MAILER: &str = concat!("Elma ", env!("CARGO_PKG_VERSION"));

/// The `X-Mailer` every backend stamps on what it sends.
///
/// Leaving the header off does not mean the message goes out without one: a
/// JMAP server is free to fill the gap with its own name, and FastMail files
/// everything submitted through its API as `MessagingEngine.com Webmail
/// Interface` -- so a message written in Elma arrived claiming to come from a
/// webmail nobody had opened.  Naming ourselves keeps the two send paths
/// saying the same thing, since SMTP added no header at all.
pub(crate) fn mailer_header() -> LettreHeaderValue {
    LettreHeaderValue::new(
        LettreHeaderName::new_from_ascii_str("X-Mailer"),
        MAILER.to_string(),
    )
}

/// Write a recipient the way the compose fields read it back: as one mailbox
/// lettre can parse, for [`MessageContent::to`] and its siblings.
///
/// A display name holding anything an atom may not -- a comma, above all --
/// comes out quoted, so `Doe, John` stays one recipient rather than two.  An
/// address lettre cannot parse is passed on bare, as received: a recipient the
/// user can see and correct beats one that silently disappears.
pub(crate) fn compose_address(name: Option<&str>, email: &str) -> String {
    let Ok(address) = email.trim().parse::<LettreAddress>() else {
        return email.trim().to_string();
    };
    // A line break cannot be quoted, and lettre fails to format one rather than
    // write it out -- folded header text has no business in a name anyway.
    let name = name
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|name| !name.is_empty());
    LettreMailbox::new(name, address).to_string()
}

/// The posting address in a `List-Post` header (RFC 2369), the first `mailto:`
/// URL in it.
///
/// A list that takes no posts says `NO`, and a URL other than `mailto:` names
/// a web form; neither is something to reply to, so both give `None`.
pub(crate) fn list_post_address(header: &str) -> Option<String> {
    header.split('<').skip(1).find_map(|rest| {
        let url = rest.split('>').next()?.trim();
        let (scheme, target) = url.split_once(':')?;
        if !scheme.eq_ignore_ascii_case("mailto") {
            return None;
        }
        let address = target.split('?').next()?.trim();
        address.parse::<LettreAddress>().ok()?;
        Some(address.to_string())
    })
}

/// The id in a `Content-ID` header, as the body refers to it.
pub(crate) fn content_id(header: &str) -> Option<String> {
    let id = header.trim().trim_start_matches('<').trim_end_matches('>');
    (!id.is_empty()).then(|| id.to_string())
}

/// The MIME headers of a leaf body part that decide how to treat it.
///
/// Filled in from whatever the backend has at hand: an IMAP `BODYSTRUCTURE`,
/// a parsed MIME tree, or a JMAP `EmailBodyPart`.
pub(crate) struct LeafPart<'a> {
    /// Major type only — `text`, `image`, `application`, …
    pub(crate) major_type: &'a str,
    /// Whether the part names a file, in the disposition or the content type.
    pub(crate) has_filename: bool,
    /// `Content-Disposition`, without its parameters.
    pub(crate) disposition: Option<&'a str>,
    /// Whether the part carries a `Content-ID` the body could point at.
    pub(crate) has_content_id: bool,
}

/// What a leaf part is to the reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartRole {
    /// Body text or markup: the viewer renders it, and there is nothing here to
    /// save that the reader is not already looking at.
    Body,
    /// Content the body points at with `cid:…`, an embedded image being the
    /// usual case. Part of how the message reads rather than something the
    /// sender attached — but still a file, and still worth being able to keep.
    Inline,
    /// A file the sender attached.
    Attachment,
}

impl LeafPart<'_> {
    /// What this part is, by the one rule every backend follows.
    ///
    /// Each backend asks twice: once for the message list, from what the server
    /// says about a message it has not fetched yet, and once for the opened
    /// message, from the parts it actually got. If the two disagree the `@`
    /// marker in the list flips as soon as the user opens the message, so the
    /// rule lives here rather than being written out per backend.
    pub(crate) fn role(&self) -> PartRole {
        // An explicit `attachment` disposition settles it, even for parts that
        // also carry a Content-ID.
        if self
            .disposition
            .is_some_and(|value| value.eq_ignore_ascii_case("attachment"))
        {
            return PartRole::Attachment;
        }

        let is_text = self.major_type.eq_ignore_ascii_case("text");

        // A Content-ID on text without a file name is not there for the body to
        // point at: the part is the body, named as the root of a
        // `multipart/related`.
        if self.has_content_id && is_text && !self.has_filename {
            return PartRole::Body;
        }

        // A Content-ID on a part the sender did not mark as an attachment is
        // there for the body to reference as `cid:…` — the logo in an HTML
        // mail. Whether the body *does* reference it cannot be checked from the
        // message list, where there is no body yet, so anything that could be
        // referenced counts as inline and the marker stays put on open.
        if self.has_content_id
            && self
                .disposition
                .is_none_or(|value| value.eq_ignore_ascii_case("inline"))
        {
            return PartRole::Inline;
        }

        if self.has_filename {
            return PartRole::Attachment;
        }

        // What is left is either body text or something the reader cannot see
        // any other way.
        if is_text || self.major_type.eq_ignore_ascii_case("multipart") {
            PartRole::Body
        } else {
            PartRole::Attachment
        }
    }

    /// Whether this part earns the message an attachment marker in the list.
    ///
    /// Deliberately narrower than "is a file": a signature logo would otherwise
    /// mark every newsletter as carrying an attachment.
    pub(crate) fn is_attachment(&self) -> bool {
        matches!(self.role(), PartRole::Attachment)
    }
}

/// Abstraction over a mail provider implementation.
///
/// The trait is purposely synchronous from the caller's perspective while the
/// implementation is free to spawn its own async tasks.  `apply_actions` returns an
/// `mpsc::Receiver` for streaming status updates; the UI polls that receiver every
/// frame so the terminal stays responsive during long-running commits.
///
/// # Design Notes
///
/// * `load_mailbox` produces both the initial message list and a channel that streams
///   [`BackendEvent`] updates.  This ensures there is a single source of truth for
///   mailbox mutations.  It is called from a worker thread and may block for as
///   long as connecting and authenticating take.
/// * `load_message`, `send_message`, `save_draft` and `fetch_attachment_blob` are
///   blocking calls that the UI always makes from a worker thread, never from the
///   event loop.  They may take as long as the network does, and two of them (or
///   one of them plus an `apply_actions` batch) can be in flight at the same time,
///   so implementations have to serialise their own connection state.
/// * `apply_actions` accepts the full action batch and must never block the caller.
///   Implementations should spawn work (e.g. on a thread or async runtime) and send
///   [`ActionStatus`] entries as each action completes.
///
/// # Examples
///
/// ```
/// use elma_rs::backend::{ActionStatus, MailBackend, MailboxSnapshot};
/// use elma_rs::model::{Action, ActionType, MessageId};
/// # struct DemoBackend;
/// # impl MailBackend for DemoBackend {
/// #     fn load_mailbox(&self, _kind: elma_rs::model::MailboxKind) -> anyhow::Result<(MailboxSnapshot, std::sync::mpsc::Receiver<_>)> {
/// #         unimplemented!()
/// #     }
/// #     fn load_message(&self, _id: MessageId) -> anyhow::Result<_> { unimplemented!() }
/// #     fn apply_actions(&self, actions: Vec<Action>) -> anyhow::Result<std::sync::mpsc::Receiver<ActionStatus>> {
/// #         // start background work here
/// #         unimplemented!()
/// #     }
/// # }
/// let backend = DemoBackend;
/// let statuses = backend.apply_actions(vec![Action::new(ActionType::Archive, MessageId(42))])?;
/// // UI polls `statuses` until every ActionStatus has been received.
/// # Ok::<_, anyhow::Error>(())
/// ```
pub trait MailBackend: Send + Sync {
    /// Load `mailbox` and return a channel that streams [`BackendEvent`] updates.
    fn load_mailbox(
        &self,
        mailbox: MailboxKind,
    ) -> Result<(MailboxSnapshot, Receiver<BackendEvent>)>;

    /// Load the full content for a single message.
    ///
    /// Called from a worker thread, so blocking here is expected.
    fn load_message(&self, message_id: MessageId) -> Result<MessageContent>;
    /// Load the source of a message: the bytes the server has, headers and all,
    /// with nothing changed.
    ///
    /// Called from a worker thread, like [`load_message`](MailBackend::load_message).
    fn load_raw_message(&self, _message_id: MessageId) -> Result<Vec<u8>> {
        Err(anyhow::anyhow!(
            "this backend does not have the source of its messages"
        ))
    }
    /// Every message in the thread of `message_id`, whatever folder it is in,
    /// except for drafts, spam and what is in the trash.  Those in the open
    /// mailbox may be among them.  [`load_message`](MailBackend::load_message)
    /// takes the ids of all of them.
    ///
    /// Empty if the server has no quick way to tell.
    ///
    /// Called from a worker thread, so blocking here is expected.
    fn load_thread(&self, _message_id: MessageId) -> Result<Vec<Message>> {
        Ok(Vec::new())
    }
    /// Search the text and the headers of everything in `mailbox`, the open one,
    /// and answer with what matches.  See [`crate::search_query`] for what a
    /// query can say at least.
    ///
    /// Matches that have not been listed yet are announced as
    /// [`BackendEvent::NewMessage`], the latest of them right away and the rest
    /// as the mailbox goes on loading.
    ///
    /// Called from a worker thread, so blocking here is expected.
    fn search(&self, _mailbox: MailboxKind, _query: &str) -> Result<Vec<MessageId>> {
        Err(anyhow::anyhow!("this account cannot be searched"))
    }
    /// Whether [`search_everywhere`](MailBackend::search_everywhere) works, as
    /// far as is known by now.
    ///
    /// Called on the UI thread, just like [`Self::own_addresses`].
    fn searches_everywhere(&self) -> bool {
        false
    }
    /// Search the text and the headers of everything in the account, except for
    /// spam and what is in the trash.
    ///
    /// Everything that takes the id of a message takes those of the matches,
    /// whichever mailbox is open.
    ///
    /// Called from a worker thread, so blocking here is expected.
    fn search_everywhere(&self, _query: &str) -> Result<FoundMessages> {
        Err(anyhow::anyhow!(
            "this account can only be searched folder by folder"
        ))
    }
    /// Begin processing a batch of actions and return a channel with completion updates.
    fn apply_actions(&self, actions: Vec<Action>) -> Result<Receiver<ActionStatus>>;
    /// Submit actions that should be executed ahead of any pending queued work.
    ///
    /// Backends with an internal work queue should insert these at the front.
    /// The default implementation simply delegates to [`apply_actions`](MailBackend::apply_actions).
    fn apply_immediate_actions(&self, actions: Vec<Action>) -> Result<Receiver<ActionStatus>> {
        self.apply_actions(actions)
    }
    /// Whether a message can have several of the account's own folders as its
    /// labels, for [`ActionType::AddLabel`](crate::model::ActionType::AddLabel)
    /// and its opposite.  [`Message::labels`] has them by their titles.
    ///
    /// Called on the UI thread, just like [`Self::own_addresses`].
    fn has_labels(&self) -> bool {
        false
    }
    /// Whether `message`, which is listed in `mailbox`, will still be there after
    /// `action`.  If not, it is taken off the list right away.
    ///
    /// Called on the UI thread, just like [`Self::own_addresses`].
    fn stays_listed(&self, _mailbox: MailboxKind, _message: &Message, _action: ActionType) -> bool {
        false
    }
    /// What to open for the archive: the folder, or everything if messages do
    /// not have to be in that folder to be archived.
    ///
    /// Called on the UI thread, just like [`Self::own_addresses`].
    fn archive_view(&self) -> MailboxKind {
        MailboxKind::Archive
    }
    /// Make a new label, and answer with the folder it is.  A `/` in `name`
    /// puts it below another one, which is made as well if need be.
    ///
    /// Called from a worker thread, so blocking here is expected.
    fn create_label(&self, _name: &str) -> Result<MailboxKind> {
        Err(anyhow::anyhow!("this account has no labels"))
    }
    /// Whether [`web_url`](MailBackend::web_url) has anything to offer.
    fn has_web_interface(&self) -> bool {
        false
    }
    /// The address of `message`, or else of `mailbox`, in the web interface of
    /// the account.  None if it has no address there.
    ///
    /// Called from a worker thread, so it may go to the server.
    fn web_url(
        &self,
        _mailbox: MailboxKind,
        _message: Option<MessageId>,
    ) -> Result<Option<String>> {
        Ok(None)
    }
    /// Send a fully composed message.
    ///
    /// Fails with [`NotStored`] if it went out all the same.
    ///
    /// Called from a worker thread; uploading megabytes of attachments here is
    /// expected and does not stall the UI.
    fn send_message(&self, message: OutgoingMessage) -> Result<()>;
    /// Store a draft message.
    ///
    /// Called from a worker thread, like [`send_message`](MailBackend::send_message).
    fn save_draft(&self, message: OutgoingMessage) -> Result<()>;
    /// Download the raw bytes for an attachment identified by its backend blob id.
    ///
    /// Called from a worker thread, once per attachment that needs it.
    /// Backends that deliver the full message payload up-front populate
    /// [`MessageAttachment::data`](crate::model::MessageAttachment::data) directly
    /// and can leave this method unimplemented.  Backends that only return a
    /// pointer (for example JMAP) must override this to issue the blob download.
    /// The addresses this account sends as, so a reply can recognise the
    /// account's own mail and leave it out of the recipients.
    ///
    /// Called on the UI thread when a message or a reply opens: answer from what is already
    /// known, without blocking or touching the network.
    fn own_addresses(&self) -> Vec<String> {
        Vec::new()
    }
    /// The signature the server has for the account, if it is known by now.
    ///
    /// Called on the UI thread, just like [`Self::own_addresses`].
    fn signature(&self) -> Option<Signature> {
        None
    }
    /// Every mailbox the account can open, for the user to pick one from.
    ///
    /// A folder that plays one of the roles Elma knows -- the Trash, the Sent
    /// folder -- comes back as that [`MailboxKind`], so opening it from the
    /// list behaves exactly as opening it by its own shortcut does; anything
    /// else comes back as a [`MailboxKind::Folder`].  The order is of no
    /// consequence, the caller sorts.
    ///
    /// Called from a worker thread, so it may go to the server.
    fn list_folders(&self) -> Result<Vec<MailboxKind>> {
        Ok(MailboxKind::ALL.to_vec())
    }
    fn fetch_attachment_blob(&self, _blob_id: &str) -> Result<Vec<u8>> {
        Err(anyhow::anyhow!(
            "this backend does not support on-demand attachment download"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Duration, LeafPart, LettreMailbox, OutgoingAttachment, PartRole, compose_address,
        list_post_address, mailer_header,
        mime::{Protection, build_compose_body},
        retry_backoff,
    };
    use lettre::Message as LettreEmail;

    /// The message `build_compose_body` makes of these bodies, as it goes out.
    fn composed(html: Option<&str>, attachments: Vec<OutgoingAttachment>) -> String {
        let builder = LettreEmail::builder()
            .from("me@example.com".parse().unwrap())
            .to("dev@lists.example.org".parse().unwrap())
            .subject("Patch");
        let body = build_compose_body(
            "Looks good.".to_string(),
            html.map(str::to_string),
            attachments,
            &Protection::default(),
        )
        .expect("the body builds");
        let message = body.finish(builder).expect("the message builds");
        String::from_utf8(message.formatted()).expect("the message is text")
    }

    #[test]
    fn plain_text_alone_goes_out_as_a_single_text_part() {
        let message = composed(None, Vec::new());
        assert!(message.contains("Content-Type: text/plain"), "{message}");
        assert!(!message.contains("multipart/"), "{message}");
        assert!(!message.contains("text/html"), "{message}");
        assert!(message.contains("Looks good."), "{message}");
    }

    #[test]
    fn plain_text_with_an_attachment_has_no_html_alternative() {
        let attachment = OutgoingAttachment {
            filename: "fix.patch".to_string(),
            mime_type: "text/x-diff".to_string(),
            data: b"--- a\n+++ b\n".to_vec(),
        };
        let message = composed(None, vec![attachment]);
        assert!(message.contains("multipart/mixed"), "{message}");
        assert!(!message.contains("multipart/alternative"), "{message}");
        assert!(!message.contains("text/html"), "{message}");
        assert!(message.contains("fix.patch"), "{message}");
    }

    #[test]
    fn an_html_body_goes_out_as_the_alternative_to_the_plain_text() {
        let message = composed(Some("<p>Looks good.</p>"), Vec::new());
        assert!(message.contains("multipart/alternative"), "{message}");
        assert!(message.contains("Content-Type: text/plain"), "{message}");
        assert!(message.contains("Content-Type: text/html"), "{message}");
    }

    #[test]
    fn list_post_names_the_first_mailto_address() {
        assert_eq!(
            list_post_address(" <mailto:dev@lists.example.org>").as_deref(),
            Some("dev@lists.example.org")
        );
        assert_eq!(
            list_post_address(
                "<https://example.org/post>, <MAILTO:dev@lists.example.org?subject=x>"
            )
            .as_deref(),
            Some("dev@lists.example.org")
        );
    }

    #[test]
    fn a_list_that_takes_no_posts_has_no_list_post_address() {
        assert_eq!(list_post_address("NO (posting not allowed)"), None);
        assert_eq!(list_post_address("<https://example.org/post>"), None);
        assert_eq!(list_post_address("<mailto:>"), None);
    }

    /// What a reopened draft puts in its compose fields has to be what goes out
    /// again when it is sent: the same name, the same address, one recipient.
    #[test]
    fn a_compose_address_parses_back_as_the_mailbox_it_came_from() {
        for name in [
            "Doe, John",
            "Jane \"JJ\" Doe",
            "Jörg Müller",
            "Ann; Bob",
            "Plain",
        ] {
            let written = compose_address(Some(name), "someone@example.com");
            let parsed: LettreMailbox = written
                .parse()
                .unwrap_or_else(|err| panic!("{written:?} does not parse: {err}"));
            assert_eq!(parsed.name.as_deref(), Some(name), "{written:?}");
            assert_eq!(parsed.email.to_string(), "someone@example.com");
        }

        assert_eq!(
            compose_address(Some("Doe, John"), "john@example.com"),
            "\"Doe, John\" <john@example.com>"
        );
        assert_eq!(compose_address(None, "a@example.com"), "a@example.com");
        assert_eq!(compose_address(Some(" "), "a@example.com"), "a@example.com");
        // A name that arrived folded must not make formatting fail.
        assert_eq!(
            compose_address(Some("Ann\r\n Smith"), "a@example.com"),
            "Ann Smith <a@example.com>"
        );
        // Nothing lettre can parse: kept as it came, not dropped.
        assert_eq!(compose_address(Some("X"), "undisclosed"), "undisclosed");
    }

    /// A message that names no mailer is one the server is free to name: it is
    /// FastMail's stamp, not ours, that reached recipients before this header
    /// existed.
    #[test]
    fn an_outgoing_message_names_elma_as_its_mailer() {
        let message = lettre::Message::builder()
            .from("her@example.com".parse().expect("the sender parses"))
            .to("him@example.com".parse().expect("the recipient parses"))
            .subject("Lunch?")
            .raw_header(mailer_header())
            .body(String::from("Half twelve?"))
            .expect("the message builds");

        let formatted = String::from_utf8(message.formatted()).expect("the message is text");
        assert!(
            formatted.contains(&format!("X-Mailer: Elma {}\r\n", env!("CARGO_PKG_VERSION"))),
            "{formatted}"
        );
    }

    fn part(major_type: &str, has_filename: bool) -> LeafPart<'_> {
        LeafPart {
            major_type,
            has_filename,
            disposition: None,
            has_content_id: false,
        }
    }

    #[test]
    fn body_text_is_not_an_attachment() {
        assert!(!part("text", false).is_attachment());
        assert!(!part("multipart", false).is_attachment());
    }

    #[test]
    fn a_named_part_is_an_attachment_whatever_its_type() {
        // Older mailers send `text/csv; name="report.csv"` with no
        // Content-Disposition at all.
        assert!(part("text", true).is_attachment());
        assert!(part("application", true).is_attachment());
    }

    #[test]
    fn a_part_the_reader_cannot_see_otherwise_is_an_attachment() {
        // No name, no disposition — but a PDF is not something the body pane
        // can render, so it has to be offered for download.
        assert!(part("application", false).is_attachment());
        assert!(part("image", false).is_attachment());
    }

    /// The three roles are distinct: body text has nothing to save, an embedded
    /// image has, and only the third earns a marker.
    #[test]
    fn a_part_the_body_references_is_a_file_without_being_an_attachment() {
        let referenced = LeafPart {
            major_type: "image",
            has_filename: true,
            disposition: Some("inline"),
            has_content_id: true,
        };

        assert_eq!(referenced.role(), PartRole::Inline);
        assert_eq!(part("text", false).role(), PartRole::Body);
        assert_eq!(part("application", true).role(), PartRole::Attachment);
    }

    #[test]
    fn an_image_the_body_can_reference_is_not_an_attachment() {
        // The logo in an HTML mail: the body points at it as `cid:…`, so it is
        // part of the message, not something to save.  Senders write this both
        // with an explicit `inline` disposition and with none at all.
        let referenced = LeafPart {
            major_type: "image",
            has_filename: true,
            disposition: Some("inline"),
            has_content_id: true,
        };
        assert!(!referenced.is_attachment());
        assert!(
            !LeafPart {
                disposition: None,
                ..referenced
            }
            .is_attachment()
        );

        // Without a Content-ID nothing can reference it, so it stays an
        // attachment however the sender labelled it.
        assert!(
            LeafPart {
                has_content_id: false,
                ..referenced
            }
            .is_attachment()
        );

        // And a sender who says `attachment` outright is taken at their word,
        // Content-ID or not.
        assert!(
            LeafPart {
                disposition: Some("attachment"),
                ..referenced
            }
            .is_attachment()
        );
    }

    #[test]
    fn retry_backoff_doubles_up_to_the_ceiling() {
        assert_eq!(retry_backoff(1), Duration::from_secs(10));
        assert_eq!(retry_backoff(2), Duration::from_secs(20));
        assert_eq!(retry_backoff(3), Duration::from_secs(40));
        assert_eq!(retry_backoff(6), Duration::from_secs(300));

        // However long the trouble has lasted, the wait stops at the ceiling
        // rather than overflowing the shift behind it.
        assert_eq!(retry_backoff(u32::MAX), Duration::from_secs(300));
    }
}
