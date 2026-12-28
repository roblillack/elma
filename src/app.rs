//! Core application state and controller logic.
//!
//! [`App`] encapsulates all user interface state (selected message, scheduled
//! actions, progress indicators) and synchronises with the configured backend.
//! The type is intentionally synchronous from the TUI's perspective yet internally
//! manages asynchronous commit results via channels so the UI thread never blocks.

use crate::action_bar::Flash;
use crate::action_menu::{ActionItem, ActionMenu, MenuCommand, Trigger};
use crate::backend::{
    ActionStatus, BackendEvent, FoundMessages, MailBackend, NotStored, OutgoingAttachment,
    OutgoingMessage,
};
use crate::browser_page;
use crate::calendar::{self, Invitation};
use crate::clipboard::{self, Clipboard};
use crate::clock;
use crate::command_history::{CommandHistory, Recall};
use crate::compose_body::{Body, Quoted, Signature};
use crate::contacts::{self, AddressBook, Contact};
use crate::help::{HelpScreen, HelpTopic};
use crate::links::{Link, LinkPicker, Links, without_repetitions};
use crate::mailto::{Mailto, percent_decode};
use crate::model::{
    Action, ActionType, MailboxKind, Message, MessageAttachment, MessageContent,
    MessageContentPart, MessageId, MessageStatus, SecurityInfo, ThreadIds, format_size,
    padded_sender,
};
use crate::mouse::{CaptureMouse, Click, Clicks, ReleaseMouse, WHEEL_STEP};
use crate::openpgp::prompt::{PassphraseQueue, PassphraseRequest, PendingPassphrase};
use crate::scroll::Scroll;
use crate::search_query;
use crate::shell::{self, Outcome};
use crate::signatures;
use crate::threads::{self, ListRow, MapRow, ThreadMap, ThreadSettings, WholeThread};
use crate::unsubscribe::{self, Unsubscribe};
use anyhow::{Context, Result, anyhow};
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use pulldown_cmark::{Event, Options, Parser};
use shell_words::split as shell_split;
use std::{
    borrow::Cow,
    cmp::{max, min},
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env,
    ffi::OsStr,
    fs,
    io::{self, Cursor, Write},
    ops::{Deref, DerefMut, Range},
    path::PathBuf,
    process::{Command, ExitStatus},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
    thread,
    time::Instant,
};
use tdoc::{
    Document, Paragraph, Span,
    formatter::{Formatter, FormattingStyle},
    html, markdown,
};
use tempfile::{NamedTempFile, TempDir};
use time::{OffsetDateTime, format_description::well_known::Rfc2822};
use unicode_width::UnicodeWidthChar;
use url::Url;
use zeroize::Zeroizing;

/// How far `Page Up` and `Page Down` move in the [`FolderPicker`].
const PICKER_PAGE: isize = 5;
/// How many rows of the page before stay in view when moving by a page.
const PAGE_OVERLAP: usize = 2;
const PROGRESS_SEGMENTS: usize = 5;

/// A file this size or larger is worth asking about before it is attached.
///
/// Reading a file attaches its whole content to the message in memory, and
/// providers reject what they consider too big only after the upload finishes
/// -- Gmail's ceiling is 25 MB of *encoded* message.  Anything under this is
/// small enough that asking would only be in the way.
const LARGE_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;

/// Whether the progress indicator represents a read (loading) or write (committing) operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressMode {
    /// Loading data from the backend (red text on gray background).
    Read,
    /// Committing changes to the backend (white text on red background).
    Write,
}
const ACCOUNT_SHORTCUT_KEYS: [char; 36] = [
    '1', '2', '3', '4', '5', '6', '7', '8', '9', '0', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i',
    'j', 'k', 'l', 'm', 'n', 'o', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
];

fn placeholder_id(seq: u32) -> MessageId {
    u64::MAX - seq as u64
}

fn placeholder_message(seq: u32) -> Message {
    Message {
        id: placeholder_id(seq),
        sent: OffsetDateTime::UNIX_EPOCH,
        sender: String::new(),
        recipients: Vec::new(),
        subject: String::new(),
        size: 0,
        starred: false,
        important: false,
        answered: false,
        forwarded: false,
        draft: false,
        status: MessageStatus::Read,
        labels: Vec::new(),
        uid: 0,
        seq,
        has_attachments: false,
        thread: ThreadIds::default(),
        list_id: None,
    }
}

fn loaded_message_count(messages: &[Message]) -> usize {
    messages.iter().filter(|msg| !msg.is_placeholder()).count()
}

fn ensure_placeholder_capacity(messages: &mut Vec<Message>, len: usize) {
    let mut current_len = messages.len();
    if current_len >= len {
        return;
    }
    while current_len < len {
        let seq = current_len as u32 + 1;
        messages.push(placeholder_message(seq));
        current_len += 1;
    }
}

fn last_loaded_index(messages: &[Message]) -> Option<usize> {
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, msg)| (!msg.is_placeholder()).then_some(idx))
}

/// Whether these are the same message, going by its `Message-ID` if they are
/// from different folders.
fn is_same_message(a: &Message, b: &Message) -> bool {
    a.id == b.id || a.thread.id.is_some() && a.thread.id == b.thread.id
}

/// Mark `to` the way `from` is, leaving alone what is scheduled for either.
fn copy_flags(from: &Message, to: &mut Message) {
    let is_settled = |status| matches!(status, MessageStatus::New | MessageStatus::Read);
    if is_settled(from.status) && is_settled(to.status) {
        to.status = from.status;
    }
    to.starred = from.starred;
    to.important = from.important;
    to.answered = from.answered;
    to.forwarded = from.forwarded;
}

/// Take the backend's latest word on a message the list already shows.
///
/// Two things stay as the list has them: a status the user scheduled locally
/// (Deleted, Archived, …), which the backend does not know about yet, and the
/// row's position, which is the list's to number.
fn merge_backend_update(existing: &mut Message, update: Message) {
    let local_status = existing.status;
    let local_seq = existing.seq;
    *existing = update;
    existing.seq = local_seq;
    match local_status {
        MessageStatus::Deleted
        | MessageStatus::Archived
        | MessageStatus::PendingInbox
        | MessageStatus::Moved
        | MessageStatus::Spam => {
            existing.status = local_status;
        }
        _ => {}
    }
}

fn resequence_messages(messages: &mut [Message]) {
    for (index, message) in messages.iter_mut().enumerate() {
        let new_seq = index as u32 + 1;
        message.seq = new_seq;
        if message.is_placeholder() {
            message.id = placeholder_id(new_seq);
        }
    }
}

/// How many rows to move by for a page in a view `height` rows high.
pub(crate) fn page_rows(height: usize) -> usize {
    height.saturating_sub(PAGE_OVERLAP).max(1)
}

/// Put `message` back into the list it was taken out of, where it was.
///
/// `order` is that list as it was, by id.  Messages have come and gone since,
/// so what counts is the nearest neighbour that is still there.
fn reinsert_message(messages: &mut Vec<Message>, order: &[MessageId], message: Message) {
    let mut listed = messages.iter_mut();
    if let Some(existing) = listed.find(|existing| existing.id == message.id) {
        existing.status = message.status;
        return;
    }
    let present: HashMap<MessageId, usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| !message.is_placeholder())
        .map(|(index, message)| (message.id, index))
        .collect();
    let index = order
        .iter()
        .position(|id| *id == message.id)
        .and_then(|at| {
            let before = (0..at)
                .rev()
                .find_map(|i| present.get(&order[i]).map(|index| (at - i, index + 1)));
            let after = (at + 1..order.len())
                .find_map(|i| present.get(&order[i]).map(|index| (i - at, *index)));
            before
                .into_iter()
                .chain(after)
                .min_by_key(|(distance, _)| *distance)
        })
        .map_or(0, |(_, index)| index);
    messages.insert(index, message);
}

/// Why the actions in `failed` did, for the status line.
fn failure_reason(failed: &[(Action, String)]) -> String {
    let Some((_, first)) = failed.first() else {
        return String::new();
    };
    if failed.iter().any(|(_, error)| error != first) {
        format!("{first} (and other errors)")
    } else {
        first.clone()
    }
}

/// Data required to bootstrap an account within the application.
pub struct AccountDescriptor {
    pub name: String,
    pub backend: Arc<dyn MailBackend>,
    /// Used instead of the one the backend knows.
    pub signature: Option<Signature>,
}

/// What a message is written in, see [`EditorSettings`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditorFormat {
    #[default]
    Markdown,
    Html,
}

/// The editor messages are written in.
#[derive(Clone, Debug, Default)]
pub struct EditorSettings {
    /// Goes before `$VISUAL` and `$EDITOR`.
    pub command: Option<String>,
    pub format: EditorFormat,
}

impl AccountDescriptor {
    pub fn new<S: Into<String>>(name: S, backend: Arc<dyn MailBackend>) -> Self {
        Self {
            name: name.into(),
            backend,
            signature: None,
        }
    }
}

/// Tracks the lifecycle of a batch currently being committed.
struct CommitBatchState {
    actions: Vec<Action>,
    receiver: Receiver<ActionStatus>,
    completed: usize,
    failed: Vec<(Action, String)>,
    finished: bool,
    /// When true this batch contains flag-only changes (star, important,
    /// read/unread) that were applied immediately.  Finalisation must NOT
    /// remove messages from the mailbox view for these batches.
    immediate: bool,
    /// Messages that were optimistically removed from the mailbox view when
    /// this batch was committed.  Stored so they can be re-inserted if the
    /// backend reports a failure.
    removed_messages: Vec<Message>,
    /// The ids of the whole list, in order, from before they were removed: what
    /// tells where they belong.
    order: Vec<MessageId>,
    /// What the list was called that the batch was committed in, and which one
    /// it was ([`MailboxState::generation`]).  A failure is only folded back
    /// into the list if that list is still there.
    listing: String,
    generation: u64,
}

impl CommitBatchState {
    /// Create a new batch around `actions` with progress updates streaming from `receiver`.
    fn new(
        actions: Vec<Action>,
        receiver: Receiver<ActionStatus>,
        listing: String,
        generation: u64,
    ) -> Self {
        Self {
            actions,
            receiver,
            completed: 0,
            failed: Vec::new(),
            finished: false,
            immediate: false,
            removed_messages: Vec::new(),
            order: Vec::new(),
            listing,
            generation,
        }
    }

    fn new_immediate(
        actions: Vec<Action>,
        receiver: Receiver<ActionStatus>,
        listing: String,
        generation: u64,
    ) -> Self {
        Self {
            immediate: true,
            ..Self::new(actions, receiver, listing, generation)
        }
    }

    /// Number of actions contained in the batch.
    fn len(&self) -> usize {
        self.actions.len()
    }
}

/// Aggregate progress across all active batches.
#[derive(Debug)]
struct CommitProgress {
    total: usize,
    completed: usize,
}

enum MailboxLoadUpdate {
    Started {
        total: usize,
    },
    Batch(Vec<Message>),
    Finished {
        events: Receiver<BackendEvent>,
        status: Option<String>,
    },
    Failed(String),
}

struct MailboxLoaderState {
    receiver: Receiver<MailboxLoadUpdate>,
}

/// How far along a background mailbox load is, in the terms the overlay uses.
///
/// Deliberately coarser than what the backend knows: everything from opening
/// the socket to receiving the first batch of headers is one wait as far as the
/// user is concerned, because [`MailBackend::load_mailbox`] does not report back
/// until it has all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LoadPhase {
    /// First contact with this account: opening a socket, authenticating and
    /// asking for the mailbox. On a cold start this is nearly all of the wait.
    Connecting,
    /// A folder being opened on an account that is already up.  Distinct from
    /// [`Self::Connecting`] because saying "connecting" on every folder switch
    /// reads as though the session were being dropped and rebuilt each time,
    /// which is not what happens: the socket stays put and only the mailbox
    /// changes.  True whether or not the backend has to quietly re-establish a
    /// stale session underneath, because it describes the request, not the
    /// transport.
    Opening,
    /// The mailbox size is known and headers are arriving.
    Receiving { loaded: usize, total: usize },
    /// The load ended without producing anything; the message is the reason.
    Failed(String),
}

/// A mailbox load the user is waiting on, described well enough to explain the
/// wait while the message list is still empty.
pub(crate) struct LoadingState {
    pub(crate) phase: LoadPhase,
    started: Instant,
}

impl LoadingState {
    pub(crate) fn in_phase(phase: LoadPhase) -> Self {
        Self {
            phase,
            started: Instant::now(),
        }
    }

    pub(crate) fn elapsed(&self) -> std::time::Duration {
        clock::elapsed(self.started)
    }
}

/// Who a reply goes to.  Compose switches between them with Ctrl+R.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyKind {
    /// The author: Reply-To, or From when there is none.
    Author,
    /// The author and everyone else the message went to.
    All,
    /// The mailing list the message came through, named by its List-Post.
    List,
}

impl ReplyKind {
    /// The name compose goes by while replying this way.
    fn title(self) -> &'static str {
        match self {
            Self::Author => "Reply",
            Self::All => "Reply All",
            Self::List => "Reply to List",
        }
    }
}

/// What the UI does with a message body once the worker delivers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageLoadPurpose {
    /// Show it in the message viewer.
    View,
    Reply(ReplyKind),
    Forward,
    /// Reopen it in compose for further editing.
    Draft,
}

impl MessageLoadPurpose {
    /// Whether compose needs the attachment bytes, which may mean a download.
    fn needs_attachments(self) -> bool {
        matches!(self, Self::Forward | Self::Draft)
    }
}

/// Everything a single background message load produces.
struct LoadedMessage {
    content: MessageContent,
    /// Attachments rebuilt for compose; empty unless the load feeds compose.
    attachments: Vec<OutgoingAttachment>,
    /// How many attachments could not be recovered at all.
    unavailable: usize,
}

/// A message body being fetched on a worker thread.
struct MessageLoadOperation {
    /// The list entry the load started from; headers are taken from here.
    message: Message,
    purpose: MessageLoadPurpose,
    receiver: Receiver<Result<LoadedMessage, String>>,
    started: Instant,
    /// What the progress indicator says while this runs.
    label: String,
}

/// Whether an in-flight submission is a send or a draft save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutgoingKind {
    Send,
    Draft,
}

impl OutgoingKind {
    fn label(self) -> &'static str {
        match self {
            Self::Send => "Sending message",
            Self::Draft => "Saving draft",
        }
    }
}

/// A composed message handed to the backend on a worker thread.
///
/// Compose stays open and locked until the worker reports back: on success it
/// closes, on failure the text is still there to retry with.
struct OutgoingOperation {
    kind: OutgoingKind,
    /// Draft this submission replaces; deleted once the backend accepts it.
    draft_id: Option<MessageId>,
    /// See [`ComposeState::when_sent`].
    when_sent: Option<Action>,
    receiver: Receiver<Result<Option<String>, String>>,
    started: Instant,
}

struct SearchState {
    input: TextFieldState,
    focused: bool,
    pre_search_selected: Option<MessageId>,
    scope: SearchScope,
    /// The last search of the open folder on the server.
    server: Option<ServerSearch>,
}

impl SearchState {
    /// The search on the server that belongs to the query as it is now, and is
    /// to be shown.
    fn current_server_search(&self) -> Option<&ServerSearch> {
        self.server.as_ref().filter(|server| {
            self.scope == SearchScope::Folder && server.query == self.input.value.trim()
        })
    }

    #[cfg(any(test, feature = "recorder"))]
    fn is_running(&self) -> bool {
        self.server
            .as_ref()
            .is_some_and(|server| matches!(server.progress, ServerSearchProgress::Running { .. }))
    }
}

/// What a search goes through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SearchScope {
    /// What the list has loaded of the open folder.
    #[default]
    Loaded,
    /// All of the open folder, on the server.
    Folder,
    /// All folders, on the server.  The list shows [`SearchResults`] then.
    Everywhere,
}

/// The results of a search in all folders, listed in place of the open one.
struct SearchResults {
    query: String,
    /// The list of the open folder, which is kept up to date in the meantime.
    folder: MailboxState,
    /// Where each of the messages is.
    locations: HashMap<MessageId, MailboxKind>,
    /// How many matches there are on the server, listed or not.
    total: usize,
    /// The message to select once they are there.
    reselect: Option<MessageId>,
    progress: ResultsProgress,
}

enum ResultsProgress {
    Running {
        receiver: Receiver<Result<FoundMessages, String>>,
        started: Instant,
    },
    Done,
    Failed(String),
}

struct ServerSearch {
    query: String,
    progress: ServerSearchProgress,
}

enum ServerSearchProgress {
    Running {
        receiver: Receiver<Result<Vec<MessageId>, String>>,
        started: Instant,
    },
    Done {
        found: HashSet<MessageId>,
        /// Those that are not in the list yet.
        missing: HashSet<MessageId>,
    },
    Failed(String),
}

/// Where the messages come from that the list shows during a search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchSource<'a> {
    /// What is loaded, by sender, recipients and subject.
    Loaded,
    /// The same, until the server answers, or nothing yet if it is looking in
    /// all folders.
    Waiting(std::time::Duration),
    Server,
    /// What there was while waiting, as the server did not search, for this
    /// reason.
    Failed(&'a str),
}

/// Said when a key needs threads to be shown.
const THREADS_ARE_OFF: &str = "Threads are not shown. t shows them.";

fn compute_filtered_indices(messages: &[Message], query: &str) -> Vec<usize> {
    let terms = search_query::parse(query);
    if terms.is_empty() {
        return (0..messages.len()).collect();
    }
    messages
        .iter()
        .enumerate()
        .filter(|(_, msg)| {
            if msg.is_placeholder() {
                return false;
            }
            // Nothing that is typed goes across lines.
            let text = format!(
                "{}\n{}\n{}",
                msg.sender,
                msg.subject,
                msg.recipients.join("\n")
            );
            let text = text.to_lowercase();
            terms.iter().all(|term| term.matches(msg, &text))
        })
        .map(|(idx, _)| idx)
        .collect()
}

/// Per-account state tracked by the UI.
pub struct AccountState {
    name: String,
    backend: Arc<dyn MailBackend>,
    signature: Option<Signature>,
    mailbox: MailboxState,
    message_view: Option<MessageViewState>,
    commit_batches: VecDeque<CommitBatchState>,
    commit_progress: Option<CommitProgress>,
    mailbox_loader: Option<MailboxLoaderState>,
    mailbox_load_progress: Option<CommitProgress>,
    /// What the in-flight load is doing, for the overlay that explains the wait.
    /// Outlives `mailbox_loader` on failure so the reason stays on screen.
    loading: Option<LoadingState>,
    /// Whether a load has ever populated this account, so switching to one that
    /// failed on startup can retry rather than showing a permanently empty list.
    loaded: bool,
    /// The message to come back to once the mailbox has been loaded again.
    reselect: Option<MessageId>,
    /// Whether the backend has ever answered for this account, which is the
    /// point from which there is a session to reuse.  Earlier than `loaded`:
    /// that one waits for the whole mailbox, this one only for the first sign
    /// the server is there, which is what decides whether the next load is a
    /// connect or just a folder change.
    connected: bool,
    /// Message body being fetched for this account, if any.
    message_loader: Option<MessageLoadOperation>,
    /// The thread of the open message.
    open_thread: OpenThread,
    /// A label being created for a message.
    label_creation: Option<LabelCreation>,
    scheduled_actions: Vec<Action>,
    /// Said once in the status line, when the mailbox has loaded.
    notice: Option<String>,
    current_mailbox: MailboxKind,
    /// The last [`MailboxState::generation`] given out.
    mailbox_generation: u64,
    search: Option<SearchState>,
    /// What the list shows in place of the open folder, if it does.
    results: Option<SearchResults>,
}

/// A label on its way into existence, to be added to `message_id`.
struct LabelCreation {
    name: String,
    message_id: MessageId,
    receiver: Receiver<Result<MailboxKind, String>>,
}

/// The thread of the open message, as far as it is known.
#[derive(Default)]
struct OpenThread {
    /// What the backend came up with, in the open mailbox or any other.
    found: Vec<Message>,
    /// The backend looking for that.
    lookup: Option<Receiver<Result<Vec<Message>, String>>>,
    /// That together with what is in the mailbox.
    whole: WholeThread,
}

/// Which screen the UI is currently rendering.
pub enum ActiveView {
    Mailbox,
    Message,
    Compose,
}

/// Result of attempting to schedule a move/delete action.
#[derive(Debug, PartialEq, Eq)]
enum ScheduleOutcome {
    /// New action was added to the queue.
    Added,
    /// An existing action for the same message was replaced with this one.
    Replaced,
    /// The same action was already scheduled; no change made.
    AlreadyScheduled,
}

#[derive(Clone, Copy)]
enum NavigationTarget {
    Mailbox(MailboxKind),
    Account(usize),
    /// The mailbox that is open, loaded again.
    Refresh,
    /// The results of a search in all folders.
    SearchResults,
    /// From there back to the open folder, with what the filter leaves of it.
    FilteredFolder,
    /// The same, with all of it.
    WholeFolder,
}

impl NavigationTarget {
    /// Whether the open folder stays as it is, listed or not.
    fn keeps_folder(self) -> bool {
        matches!(
            self,
            Self::SearchResults | Self::FilteredFolder | Self::WholeFolder
        )
    }
}

#[derive(Clone, Copy)]
struct PendingNavigation {
    target: NavigationTarget,
}

/// Central controller that wires backend state into the TUI.
///
/// `App` owns the inbox cache, scheduled actions, and message viewer.  It reacts
/// to backend events every tick, meaning the UI can remain event-driven without
/// juggling shared mutable state.
///
/// # Examples
///
/// ```
/// # use elma_rs::app::App;
/// # use elma_rs::backend::mock::MockBackend;
/// # fn demo() -> anyhow::Result<()> {
/// let backend = Box::new(MockBackend::default());
/// let mut app = App::new(backend)?;
/// // Drive a single key press; normally the main loop handles this.
/// use crossterm::event::{KeyCode, KeyEvent};
/// app.handle_key(KeyEvent::from(KeyCode::Char('$')))?;
/// # Ok(()) }
/// ```
pub struct App {
    accounts: Vec<AccountState>,
    active_account: usize,
    compose: Option<ComposeState>,
    should_quit: bool,
    pending_shortcut: Option<ShortcutMenuState>,
    pending_navigation: Option<PendingNavigation>,
    folder_picker: Option<FolderPicker>,
    /// Whether clicks and the wheel are taken from the terminal.
    mouse: bool,
    clicks: Clicks,
    /// The entry of the action bar that was used last.
    flash: Option<Flash>,
    /// The menu of what to do with a message, while it is open.
    action_menu: Option<ActionMenu>,
    help: Option<HelpScreen>,
    save_attachment: Option<SaveAttachmentDialog>,
    message_prompt: Option<MessagePrompt>,
    /// The commands messages were piped to.
    command_history: CommandHistory,
    link_picker: Option<LinkPicker>,
    /// The file a message is being saved to, once it is there.
    saving_message: Option<Receiver<Result<PathBuf, String>>>,
    piped_message: Option<PipedMessage>,
    /// The page a message is being turned into, for the browser.
    browser_page: Option<BrowserPage>,
    /// Send or draft-save running on a worker thread.
    outgoing: Option<OutgoingOperation>,
    unsubscribing: Option<UnsubscribeOperation>,
    /// The address of what is to be opened in the browser, being looked up.
    web_lookup: Option<Receiver<Result<Option<String>, String>>>,
    /// Set when something took the screen away from the renderer, so the next
    /// frame has to be painted in full rather than diffed against a screen that
    /// no longer holds what the renderer last drew.
    needs_full_redraw: bool,
    /// A yes/no question the next key answers, asked before something the
    /// user wrote or asked for would be thrown away.
    confirmation: Option<PendingConfirmation>,
    /// Oldest first.  They wait until no typing is interrupted.
    failures: Vec<Failure>,
    /// A worker waiting for the passphrase to an OpenPGP key.
    passphrase: Option<PassphrasePrompt>,
    /// Where those workers' questions arrive.
    passphrase_queue: Option<PassphraseQueue>,
    /// Where mail goes as plain text alone unless the user says otherwise.
    plain_text_lists: PlainTextLists,
    editor: EditorSettings,
    threads: ThreadSettings,
    /// For accounts that have no signature of their own.
    default_signature: Option<Signature>,
    /// The people the user has written to.
    address_book: AddressBook,
    /// The number of rows the message list was last drawn in.
    list_height: usize,
    clipboard: Clipboard,
    /// Whether what is being copied is known to have arrived, once that is
    /// known.
    copying: Option<(Receiver<bool>, String)>,
    /// Hands a file or an address to whatever the system opens it with.
    opener: Opener,
    /// Where attachments go that are opened rather than saved.  Removed, with
    /// everything in it, when Elma exits.
    opened_files: Option<TempDir>,
}

/// Opens a file or a URL outside of Elma.
pub(crate) type Opener = Box<dyn Fn(&OsStr) -> io::Result<()>>;

struct BrowserPage {
    receiver: Receiver<Result<PathBuf, String>>,
    has_remote_content: bool,
}

/// A request to leave a mailing list, on its way.
struct UnsubscribeOperation {
    receiver: Receiver<Result<(), String>>,
    started: Instant,
}

/// The passphrase being typed for a worker that is waiting on it.
pub(crate) struct PassphrasePrompt {
    pending: PendingPassphrase,
    input: Zeroizing<String>,
}

impl PassphrasePrompt {
    pub(crate) fn request(&self) -> &PassphraseRequest {
        &self.pending.request
    }

    /// How many characters have been typed: the prompt shows a mask, never
    /// the passphrase.
    pub(crate) fn typed(&self) -> usize {
        self.input.chars().count()
    }
}

/// What a `y` to the pending question goes ahead with.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Confirmation {
    DiscardCompose,
    Quit,
    /// Open the file at this path, although it is a program.
    OpenAttachment(PathBuf),
    Unsubscribe(Unsubscribe),
    /// View this message in the browser, with everything it loads from others.
    LoadRemoteContent(MessageId),
}

impl Confirmation {
    /// What going ahead and backing out are called.
    fn answers(&self) -> (&'static str, &'static str) {
        match self {
            Self::DiscardCompose => ("Discard", "Keep writing"),
            Self::Quit => ("Quit", "Stay"),
            Self::OpenAttachment(_) => ("Open", "Don't open"),
            Self::Unsubscribe(Unsubscribe::Web(_)) => ("Open the page", "Cancel"),
            Self::Unsubscribe(_) => ("Unsubscribe", "Stay subscribed"),
            Self::LoadRemoteContent(_) => ("Load", "Don't load"),
        }
    }
}

struct PendingConfirmation {
    kind: Confirmation,
    question: String,
}

/// Something that went wrong in the background, for the user to know about.
#[derive(Debug)]
struct Failure {
    kind: FailureKind,
    text: String,
}

#[derive(Debug)]
enum FailureKind {
    /// The message is still open for another try.
    Outgoing(OutgoingKind),
    /// The actions on `messages` are scheduled again.
    Scheduled {
        account: usize,
        messages: HashSet<MessageId>,
    },
    /// The list that the actions were for is gone, and they are with it.
    Dropped { account: usize },
}

/// Something the user has to decide before anything else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Question {
    pub(crate) text: String,
    /// The keys that answer it, and what each of them does.
    pub(crate) answers: Vec<(KeyCode, &'static str)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveAttachmentFocus {
    Folder,
    List,
}

pub(crate) struct SaveAttachmentDialog {
    folder: TextFieldState,
    selected: usize,
    focus: SaveAttachmentFocus,
    status: Option<String>,
    operation: Option<SaveAttachmentOperation>,
}

/// What an attachment is written to disk for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttachmentUse {
    Save,
    Open,
}

/// An attachment once it is on disk.
struct WrittenAttachment {
    path: PathBuf,
    /// Whether opening it would run it.
    is_program: bool,
}

struct SaveAttachmentOperation {
    purpose: AttachmentUse,
    receiver: Receiver<Result<WrittenAttachment, String>>,
    started: Instant,
    filename: String,
    /// Set when the user dismisses the dialog so the worker stops before it
    /// writes anything to disk.
    cancel: Arc<AtomicBool>,
}

impl SaveAttachmentDialog {
    fn new(folder: String) -> Self {
        Self {
            folder: TextFieldState::with_value(folder),
            selected: 0,
            focus: SaveAttachmentFocus::List,
            status: None,
            operation: None,
        }
    }

    /// Folder value and cursor position, shaped like
    /// [`ComposeState::field_data`] so both feed the same field renderer.
    pub(crate) fn folder_data(&self) -> (&str, usize) {
        (&self.folder.value[..], self.folder.cursor)
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn focus(&self) -> SaveAttachmentFocus {
        self.focus
    }

    pub(crate) fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub(crate) fn active_operation(&self) -> Option<(AttachmentUse, &str, std::time::Duration)> {
        self.operation
            .as_ref()
            .map(|op| (op.purpose, op.filename.as_str(), clock::elapsed(op.started)))
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.operation.is_some()
    }

    fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            SaveAttachmentFocus::Folder => SaveAttachmentFocus::List,
            SaveAttachmentFocus::List => SaveAttachmentFocus::Folder,
        };
    }

    fn set_status<S: Into<String>>(&mut self, status: S) {
        self.status = Some(status.into());
    }

    fn clear_status(&mut self) {
        self.status = None;
    }

    /// Ask the running save operation to stop before it touches the disk.
    ///
    /// The download itself cannot be interrupted, but the worker checks this
    /// flag before writing, so dismissing the dialog leaves no partial file
    /// behind.
    fn cancel_operation(&mut self) {
        if let Some(op) = self.operation.as_ref() {
            op.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// A line of text asked for before something is done with a message.
pub(crate) struct MessagePrompt {
    purpose: PromptPurpose,
    message: Message,
    input: TextFieldState,
    /// What `Up` and `Down` put in the field.
    recall: Recall,
}

/// What the text of a [`MessagePrompt`] is for.
enum PromptPurpose {
    /// The file to save the message to, called `file_name` if the text is just
    /// a folder.
    Save { file_name: String },
    /// The command that gets the message or, if `decoded`, its text.
    Pipe { decoded: bool },
}

impl MessagePrompt {
    pub(crate) fn title(&self) -> &'static str {
        match self.purpose {
            PromptPurpose::Save { .. } => "Save message",
            PromptPurpose::Pipe { .. } => "Pipe message",
        }
    }

    pub(crate) fn label(&self) -> &'static str {
        match self.purpose {
            PromptPurpose::Save { .. } => "File: ",
            PromptPurpose::Pipe { .. } => "Command: ",
        }
    }

    pub(crate) fn hints(&self) -> &'static [(&'static str, &'static str)] {
        match self.purpose {
            PromptPurpose::Save { .. } => &[("Enter", "Save"), ("Esc", "Cancel")],
            PromptPurpose::Pipe { decoded: false } => &[
                ("Enter", "Run"),
                ("Tab", "Decoded text"),
                ("Esc", "Cancel"),
                ("Up/Down", "History"),
            ],
            PromptPurpose::Pipe { decoded: true } => &[
                ("Enter", "Run"),
                ("Tab", "Original message"),
                ("Esc", "Cancel"),
                ("Up/Down", "History"),
            ],
        }
    }

    /// What there is to know before pressing `Enter`.
    pub(crate) fn note(&self) -> &'static str {
        match self.purpose {
            PromptPurpose::Save { .. } => "",
            PromptPurpose::Pipe { decoded: false } => "It gets the original message.",
            PromptPurpose::Pipe { decoded: true } => "It gets the decoded text of the message.",
        }
    }

    /// The text and the position of the cursor in it.
    pub(crate) fn input(&self) -> (&str, usize) {
        (&self.input.value, self.input.cursor)
    }
}

/// A message that is being handed to a command, and what came of it.
pub(crate) struct PipedMessage {
    command: String,
    state: PipeState,
    pub(crate) scroll: Scroll,
}

pub(crate) enum PipeState {
    Running {
        receiver: Receiver<Result<Outcome, String>>,
        started: Instant,
        /// Set to have the command ended.
        stop: Arc<AtomicBool>,
    },
    Done(Outcome),
}

impl PipedMessage {
    pub(crate) fn command(&self) -> &str {
        &self.command
    }

    pub(crate) fn state(&self) -> &PipeState {
        &self.state
    }
}

/// Cached inbox view derived from backend events.
struct MailboxState {
    messages: Vec<Message>,
    /// The rows of the list, if they are anything but `messages` one by one:
    /// matches of a search, or threads.
    rows: Option<Vec<ListRow>>,
    /// All of the mailbox in threads, whatever the list shows.
    threads: Vec<ListRow>,
    /// Whether threads are folded, and the messages of those that are not as
    /// the others.
    fold_all: bool,
    fold_exceptions: HashSet<MessageId>,
    /// The selected row.
    selected: Option<usize>,
    events: Receiver<BackendEvent>,
    event_count: usize,
    status_line: Option<String>,
    scroll_top: usize,
    /// Whether the backend has told us it cannot reach the server.  Kept so
    /// the recovery that follows only overwrites a status line this put there,
    /// and not whatever the user has done since.
    sync_trouble: bool,
    /// Different for every list, so that work started against one can tell
    /// whether it is still there.
    generation: u64,
}

impl MailboxState {
    /// An empty list that nothing happens in.
    fn new() -> Self {
        let (_sender, events) = std::sync::mpsc::channel();
        Self {
            messages: Vec::new(),
            rows: None,
            threads: Vec::new(),
            fold_all: false,
            fold_exceptions: HashSet::new(),
            selected: None,
            events,
            event_count: 0,
            status_line: None,
            scroll_top: 0,
            sync_trouble: false,
            generation: 0,
        }
    }
}

impl MessageViewState {
    /// Where the highlighted link leads.
    pub(crate) fn selected_link(&self) -> Option<&Url> {
        self.link_targets.get(self.selected_link?)
    }

    pub(crate) fn is_link_selected(&self, link: usize) -> bool {
        self.selected_link == Some(link)
    }

    /// Take note of where each link that is shown leads, and of the rows it was drawn
    /// in, by its number.
    pub(crate) fn set_shown_links(
        &mut self,
        targets: Vec<Url>,
        rows: BTreeMap<usize, Range<usize>>,
    ) {
        self.link_targets = targets;
        self.link_rows = rows;
    }

    /// Highlight the next or the previous link, going around at the ends.  With
    /// none on the screen highlighted, that is the first or the last one there.
    fn select_link(&mut self, forward: bool) {
        let shown: Vec<_> = self.link_rows.iter().collect();
        let Some(last) = shown.len().checked_sub(1) else {
            self.info_line = Some(if self.links.is_empty() {
                "There are no links in this message".to_string()
            } else {
                "There are no links to go to in this view. L lists them.".to_string()
            });
            return;
        };
        let top = usize::from(self.scroll);
        let bottom = top + usize::from(self.height);
        let current = shown.iter().position(|(link, rows)| {
            self.is_link_selected(**link) && rows.start < bottom && rows.end > top
        });
        let next = match (current, forward) {
            (Some(current), true) if current == last => 0,
            (Some(current), true) => current + 1,
            (Some(current), false) => current.checked_sub(1).unwrap_or(last),
            (None, true) => {
                let below = shown.iter().position(|(_, rows)| rows.end > top);
                below.unwrap_or(0)
            }
            (None, false) => {
                let above = shown.iter().rposition(|(_, rows)| rows.start < bottom);
                above.unwrap_or(last)
            }
        };
        let (link, rows) = shown[next];
        let rows = rows.clone();
        self.selected_link = Some(*link);
        self.scroll_to(rows);
    }

    /// Scroll no further than it takes to show `rows`, with a line around them.
    fn scroll_to(&mut self, rows: Range<usize>) {
        let top = usize::from(self.scroll);
        let height = usize::from(self.height);
        let target = if rows.start < top {
            rows.start.saturating_sub(1)
        } else if rows.end > top + height {
            (rows.end + 1).saturating_sub(height).min(rows.start)
        } else {
            return;
        };
        let target = u16::try_from(target).unwrap_or(u16::MAX);
        self.scroll = target.min(self.max_scroll);
        self.position = None;
    }

    /// Scroll by `delta` lines, no further than to the end of the message.
    fn scroll_by(&mut self, delta: i16) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.max_scroll);
        self.position = None;
    }

    /// Switch between all headers and the usual few, which are at the top.
    fn toggle_headers(&mut self) {
        let info = if self.content.headers.is_empty() {
            "The headers of this message are not known"
        } else {
            self.all_headers = !self.all_headers;
            self.scroll = 0;
            self.position = None;
            if self.all_headers {
                "Showing all headers"
            } else {
                "Showing the usual headers"
            }
        };
        self.info_line = Some(info.to_string());
    }

    /// Which part comes after the one that is shown on its own, if any.  `None`
    /// is the message as usual, which is what it starts with and ends with.
    fn next_part(&self) -> Option<usize> {
        let parts = &self.content.parts;
        // A part that is all there is to the usual view is not worth a second
        // look.
        let mut usual = (0..parts.len()).filter(|&index| !parts[index].superseded);
        let whole = usual.next().filter(|index| {
            usual.next().is_none()
                && (self.invitation.is_none() || self.content.calendar_part() == Some(*index))
        });
        let start = self.only_part.map_or(0, |part| part + 1);
        (start..parts.len()).find(|index| Some(*index) != whole)
    }

    /// Go through the parts of the message one by one, also those that another
    /// one is shown in place of.
    fn show_next_part(&mut self) {
        let next = self.next_part();
        let info = match next {
            Some(part) => format!(
                "Showing only part {} of {}",
                part + 1,
                self.content.parts.len()
            ),
            None if self.only_part.is_some() => "Showing the message as usual".to_string(),
            None => "There is no other part to show".to_string(),
        };
        self.info_line = Some(info);
        if next != self.only_part {
            self.only_part = next;
            (self.body, self.links) = sections_to_read(&self.content, next);
            // There are other links on the screen now.
            self.selected_link = None;
            self.scroll = 0;
            self.position = None;
        }
    }

    /// The invitation, if it is to be shown in place of its source.
    pub(crate) fn shown_invitation(&self) -> Option<&Invitation> {
        let is_shown = !self.unformatted
            && (self.only_part.is_none() || self.only_part == self.content.calendar_part());
        self.invitation.as_ref().filter(|_| is_shown)
    }

    fn scroll_pages(&mut self, pages: i16) {
        let page = i16::try_from(page_rows(self.height as usize)).unwrap_or(i16::MAX);
        self.scroll_by(page.saturating_mul(pages));
    }

    /// Take note of how far down the text goes when laid out as `layout` in an
    /// area `height` rows high, and stay within that.
    pub(crate) fn set_extent(&mut self, rows: usize, layout: MessageLayout, height: u16) {
        self.height = height;
        self.rows = rows;
        let below = rows.saturating_sub(height as usize);
        self.max_scroll = u16::try_from(below).unwrap_or(u16::MAX);
        let shown = self.scroll.min(self.max_scroll);
        // Stopped short by the end of the text, the same place still belongs
        // at the top once there is room again.
        if let Some((_, scroll)) = self.position.as_mut()
            && *scroll == self.scroll
        {
            *scroll = shown;
        }
        self.scroll = shown;
        self.layout = Some(layout);
    }

    /// Which rows of the text are on screen, as of the last time it was drawn.
    pub(crate) fn position_text(&self) -> String {
        let scroll = usize::from(self.scroll);
        let last = (scroll + usize::from(self.height)).min(self.rows);
        let first = (scroll + 1).min(last);
        let percent = (scroll * 100)
            .checked_div(usize::from(self.max_scroll))
            .unwrap_or(100);
        format!("Line {first}-{last}/{} ({percent}%)", self.rows)
    }

    /// If the message was last drawn with another layout than `layout`: what
    /// part of the text belongs at the top, if that is known already, and that
    /// other layout.
    ///
    /// `None` as well at the very beginning, which is where it stays.
    pub(crate) fn position_before_resize(
        &self,
        layout: MessageLayout,
    ) -> Option<(Option<usize>, MessageLayout)> {
        let before = self.layout.filter(|before| *before != layout)?;
        let position = self
            .position
            .filter(|(_, scroll)| *scroll == self.scroll)
            .map(|(position, _)| position);
        (self.scroll > 0 || position.is_some()).then_some((position, before))
    }

    /// Show `position` at the top, which now is in `row`.
    pub(crate) fn restore_position(&mut self, position: usize, row: usize) {
        self.scroll = u16::try_from(row).unwrap_or(u16::MAX);
        self.position = Some((position, self.scroll));
    }
}

/// What decides which row of an open message is at which scroll position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MessageLayout {
    pub(crate) width: u16,
    /// Whether the headers stay in place above the text, rather than scroll
    /// along with it.
    pub(crate) fixed_headers: bool,
}

/// Snapshot of the currently opened message.
pub(crate) struct MessageViewState {
    pub(crate) message_id: MessageId,
    /// Its place in the mailbox.  `None` for a message of the thread that is
    /// in another folder, which can be read and answered, but no more.
    pub(crate) message_index: Option<usize>,
    pub(crate) message: Message,
    pub(crate) content: MessageContent,
    /// What is shown of it.
    pub(crate) body: Vec<BodySection>,
    /// The part that is shown on its own, rather than the message as usual.
    only_part: Option<usize>,
    /// Everything in the text that leads somewhere, in order.
    links: Vec<Link>,
    /// Where the links lead that were shown when it was last drawn.
    link_targets: Vec<Url>,
    /// The number of the highlighted one of these.
    selected_link: Option<usize>,
    /// The rows of the text they were in, by their number.  Those that cannot be
    /// seen are missing.
    link_rows: BTreeMap<usize, Range<usize>>,
    pub(crate) scroll: u16,
    /// The last scroll position with a full screen of text, as of the last
    /// time it was drawn.
    max_scroll: u16,
    /// How it was last laid out.
    layout: Option<MessageLayout>,
    /// The number of rows the part that scrolls was last drawn in.
    height: u16,
    /// How many rows there are to scroll through, as of then.
    rows: usize,
    /// What part of the text belongs at the top of the screen, and the scroll
    /// position that shows it.  Kept over any number of resizes, for as long
    /// as nothing scrolls: worked out anew each time, it would creep away.
    position: Option<(usize, u16)>,
    /// The event the message is an invitation to.
    pub(crate) invitation: Option<Invitation>,
    /// The way off the mailing list the message came over.
    pub(crate) unsubscribe: Option<Unsubscribe>,
    pub(crate) unformatted: bool,
    /// Whether all headers are shown, rather than the usual few.
    pub(crate) all_headers: bool,
    pub(crate) info_line: Option<String>,
    pub(crate) read_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposeField {
    To,
    Cc,
    Bcc,
    Subject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposeButton {
    Attach,
    Cancel,
    Edit,
    Draft,
    Send,
}

/// The two OpenPGP switches in the compose dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SecurityToggle {
    Sign,
    Encrypt,
}

/// Whether the message being composed is to be signed and encrypted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PgpChoice {
    pub(crate) sign: bool,
    pub(crate) encrypt: bool,
}

impl PgpChoice {
    /// What a new message starts with, or `None` when OpenPGP is off and the
    /// dialog has no switches to show.
    fn for_new_message() -> Option<Self> {
        crate::openpgp::context().map(|crypto| PgpChoice {
            sign: crypto.settings().sign_by_default,
            encrypt: crypto.settings().encrypt_by_default,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposeFocus {
    Field(ComposeField),
    Security(SecurityToggle),
    Attachments,
    Body,
    Button(ComposeButton),
}

#[derive(Default)]
struct TextFieldState {
    value: String,
    cursor: usize,
}

/// One attach request -- a path from the prompt, or a whole terminal drop --
/// working its way into the message.
///
/// A drop can hold several files and any of them may be big enough to ask
/// about, so the request cannot be finished in one go: it parks in `asking`
/// until the user answers, and the tallies survive that wait so the closing
/// summary can still say what the whole request did.
#[derive(Default)]
struct AttachBatch {
    /// Paths not looked at yet.
    queue: VecDeque<String>,
    /// The oversized file waiting for a yes or no, with its size on disk.
    asking: Option<(String, u64)>,
    attached: usize,
    /// Bytes attached so far, for the summary.
    bytes: usize,
    declined: usize,
}

pub(crate) struct ComposeState {
    to: TextFieldState,
    cc: TextFieldState,
    bcc: TextFieldState,
    subject: TextFieldState,
    attachments: Vec<OutgoingAttachment>,
    attachment_selected: usize,
    attachment_prompt: Option<TextFieldState>,
    attach: AttachBatch,
    body: Body,
    /// What the body says, for the preview.
    body_text: Document,
    /// [`Self::body`] as the plain text that goes alongside the HTML, rendered
    /// whenever the body changes; `None` if it could not be.
    ///
    /// Serializing renders the whole document, and the compose dialog redraws
    /// on every tick, so neither the text nor the size can be worked out where
    /// it is displayed.
    body_plain: Option<String>,
    /// The same, wrapped for sending as plain text alone.  Kept next to the
    /// other because which of the two goes out can change with every
    /// recipient typed in.
    body_plain_only: Option<String>,
    /// Serialized size of [`Self::body`] as HTML, measured with `body_plain`.
    body_html_bytes: usize,
    /// Whether to send the plain text alone, as the user -- or the draft being
    /// edited -- chose.  `None` leaves it to [`Self::plain_text_lists`].
    plain_text: Option<bool>,
    plain_text_lists: PlainTextLists,
    draft_id: Option<MessageId>,
    /// Set while composing a reply, so it can be readdressed.
    reply: Option<ReplyContext>,
    /// Where in a conversation the message goes, for a reply and the draft of
    /// one.
    thread: Thread,
    /// What to do to the message this one replies to or forwards, once it has
    /// been sent.
    when_sent: Option<Action>,
    focus: ComposeFocus,
    status: Option<String>,
    body_scroll: usize,
    body_view_height: usize,
    /// Sign and encrypt, when OpenPGP is available at all.
    pgp: Option<PgpChoice>,
    /// Everyone there is to suggest, collected when it is first needed.
    contacts: Option<Vec<Contact>>,
    suggestions: Suggestions,
}

/// Recipients that may complete what is being typed.
#[derive(Default)]
struct Suggestions {
    recipients: Vec<String>,
    /// The highlighted one.  None is at first, so that a recipient nobody
    /// suggested can be typed in without a fight.
    selected: Option<usize>,
}

/// Send `message`.  Returns what went wrong once it was out, if anything did.
fn send(backend: &dyn MailBackend, message: OutgoingMessage) -> Result<Option<String>> {
    match backend.send_message(message) {
        Ok(()) => Ok(None),
        Err(err) => match err.downcast::<NotStored>() {
            Ok(note) => Ok(Some(note.to_string())),
            Err(err) => Err(err),
        },
    }
}

/// Where in `value` the recipient at `cursor` begins and ends, in characters.
fn recipient_at(value: &str, cursor: usize) -> std::ops::Range<usize> {
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    let mut end = 0;
    for (index, ch) in value.chars().enumerate() {
        end = index + 1;
        match ch {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' | ';' if !quoted => {
                if index >= cursor {
                    return start..index;
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    start..end
}

/// The recipients mail goes to as plain text alone unless the user says
/// otherwise: mailing lists that turn HTML away, or archive it as noise.
///
/// Each entry is an address, matched as a whole, or `@domain` for every address
/// at that domain -- the way a host such as `lists.debian.org` or
/// `vger.kernel.org` keeps all its lists.  Case does not matter.
#[derive(Clone, Debug, Default)]
pub struct PlainTextLists(Arc<[String]>);

impl PlainTextLists {
    /// Read the entries of the configuration file, saying which one is not an
    /// address or `@domain`.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self> {
        let patterns = entries
            .iter()
            .map(|entry| {
                let entry = entry.as_ref().trim();
                let pattern = entry.strip_prefix('*').unwrap_or(entry).to_lowercase();
                match pattern.split_once('@') {
                    Some((_, domain)) if !domain.is_empty() && !domain.contains('@') => Ok(pattern),
                    _ => Err(anyhow!("{entry:?} is neither an address nor `@domain`")),
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self(patterns.into()))
    }

    /// The first of `recipients` that is one of the lists, as its bare address.
    fn first_match<'a>(&self, recipients: impl IntoIterator<Item = &'a str>) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        recipients
            .into_iter()
            .map(address_key)
            .find(|address| self.matches(address))
    }

    fn matches(&self, address: &str) -> bool {
        self.0.iter().any(|pattern| {
            if pattern.starts_with('@') {
                address.ends_with(pattern.as_str())
            } else {
                address == pattern
            }
        })
    }
}

/// The messages a reply goes under, by their `Message-ID`.
#[derive(Clone, Debug, Default, PartialEq)]
struct Thread {
    in_reply_to: Vec<String>,
    references: Vec<String>,
}

impl Thread {
    /// Where a reply to `original` goes (RFC 5322, section 3.6.4).
    fn answering(original: &MessageContent) -> Self {
        let mut references = original.references.clone();
        // A message may name its parent in In-Reply-To alone.  More than one
        // there says nothing about their order.
        if references.is_empty() && original.in_reply_to.len() == 1 {
            references = original.in_reply_to.clone();
        }
        references.extend(original.message_id.clone());
        Self {
            in_reply_to: original.message_id.iter().cloned().collect(),
            references,
        }
    }
}

/// What a reply was made from, kept so compose can switch who it goes to.
struct ReplyContext {
    message: Message,
    /// The loaded message, for its headers; the body is not kept.
    headers: MessageContent,
    own_addresses: Vec<String>,
    kind: ReplyKind,
    /// What `kind` put into To and Cc, to tell it apart from what the user has
    /// typed there since.
    addressing: ReplyAddressing,
}

impl ReplyContext {
    fn new(
        message: &Message,
        content: &MessageContent,
        own_addresses: Vec<String>,
        kind: ReplyKind,
    ) -> Self {
        let headers = MessageContent {
            parts: Vec::new(),
            attachments: Vec::new(),
            ..content.clone()
        };
        let addressing = reply_addressing(message, &headers, &own_addresses, kind);
        Self {
            message: message.clone(),
            headers,
            own_addresses,
            kind,
            addressing,
        }
    }

    /// The kind Ctrl+R moves on to: replying to the list is only on offer for
    /// a message that names one.
    fn next_kind(&self) -> ReplyKind {
        match self.kind {
            ReplyKind::Author => ReplyKind::All,
            ReplyKind::All if self.headers.list_post.is_some() => ReplyKind::List,
            ReplyKind::All | ReplyKind::List => ReplyKind::Author,
        }
    }

    /// What the status line says about where the reply goes, if anything.
    fn status(&self) -> Option<String> {
        self.addressing
            .private_to_list
            .as_ref()
            .map(|list| format!("To the author only, not to {list}. ^R switches."))
    }
}

impl Default for ComposeState {
    fn default() -> Self {
        Self {
            to: TextFieldState::default(),
            cc: TextFieldState::default(),
            bcc: TextFieldState::default(),
            subject: TextFieldState::default(),
            attachments: Vec::new(),
            attachment_selected: 0,
            attachment_prompt: None,
            attach: AttachBatch::default(),
            body: Body::default(),
            body_text: Document::new(),
            body_plain: Some(String::new()),
            body_plain_only: Some(String::new()),
            body_html_bytes: 0,
            plain_text: None,
            plain_text_lists: PlainTextLists::default(),
            draft_id: None,
            thread: Thread::default(),
            when_sent: None,
            reply: None,
            focus: ComposeFocus::Field(ComposeField::To),
            status: None,
            body_scroll: 0,
            body_view_height: 0,
            pgp: PgpChoice::for_new_message(),
            contacts: None,
            suggestions: Suggestions::default(),
        }
    }
}

const COMPOSE_BUTTON_SEQUENCE: [ComposeButton; 5] = [
    ComposeButton::Attach,
    ComposeButton::Cancel,
    ComposeButton::Edit,
    ComposeButton::Draft,
    ComposeButton::Send,
];

impl ComposeState {
    fn from_draft(
        draft_id: MessageId,
        to: String,
        cc: String,
        bcc: String,
        subject: String,
        body: Body,
    ) -> Self {
        let mut state = Self {
            draft_id: Some(draft_id),
            ..Default::default()
        };
        state.to.value = to;
        state.to.cursor = text_len(&state.to.value);
        state.cc.value = cc;
        state.cc.cursor = text_len(&state.cc.value);
        state.bcc.value = bcc;
        state.bcc.cursor = text_len(&state.bcc.value);
        state.subject.value = subject;
        state.subject.cursor = text_len(&state.subject.value);
        state.assign_body(body);
        state.body_scroll = 0;
        state.body_view_height = 0;
        state.focus = ComposeFocus::Body;
        state
    }

    pub(crate) fn focus(&self) -> ComposeFocus {
        self.focus
    }

    fn reply_kind(&self) -> Option<ReplyKind> {
        self.reply.as_ref().map(|reply| reply.kind)
    }

    /// Make this a reply, addressed as `reply` says.
    fn start_reply(&mut self, reply: ReplyContext) {
        self.set_field_text(ComposeField::To, reply.addressing.to.join(", "));
        self.set_field_text(ComposeField::Cc, reply.addressing.cc.join(", "));
        self.status = reply.status();
        self.thread = Thread::answering(&reply.headers);
        self.reply = Some(reply);
    }

    /// Readdress the reply to the next kind, returning it; `None` when this is
    /// not a reply.
    ///
    /// Only what the previous kind put into To and Cc is replaced: a recipient
    /// the user typed in stays where it was put.
    fn switch_reply_kind(&mut self) -> Option<ReplyKind> {
        let reply = self.reply.as_mut()?;
        let kind = reply.next_kind();
        let addressing =
            reply_addressing(&reply.message, &reply.headers, &reply.own_addresses, kind);

        let generated: Vec<String> = reply
            .addressing
            .to
            .iter()
            .chain(&reply.addressing.cc)
            .map(|recipient| address_key(recipient))
            .collect();
        let typed = |value: &str| -> Vec<String> {
            split_addresses(value)
                .into_iter()
                .filter(|recipient| !generated.contains(&address_key(recipient)))
                .collect()
        };
        let typed_to = typed(&self.to.value);
        let typed_cc = typed(&self.cc.value);

        let to = deduplicated(addressing.to.iter().cloned().chain(typed_to).collect(), &[]);
        let cc = deduplicated(addressing.cc.iter().cloned().chain(typed_cc).collect(), &to);

        reply.kind = kind;
        reply.addressing = addressing;
        self.status = reply.status();
        self.set_field_text(ComposeField::To, to.join(", "));
        self.set_field_text(ComposeField::Cc, cc.join(", "));
        Some(kind)
    }

    fn set_focus(&mut self, focus: ComposeFocus) {
        self.focus = focus;
    }

    fn focus_sequence(&self) -> Vec<ComposeFocus> {
        let mut sequence = vec![
            ComposeFocus::Field(ComposeField::To),
            ComposeFocus::Field(ComposeField::Cc),
            ComposeFocus::Field(ComposeField::Bcc),
            ComposeFocus::Field(ComposeField::Subject),
        ];
        if self.pgp.is_some() {
            sequence.push(ComposeFocus::Security(SecurityToggle::Sign));
            sequence.push(ComposeFocus::Security(SecurityToggle::Encrypt));
        }
        if !self.attachments.is_empty() {
            sequence.push(ComposeFocus::Attachments);
        }
        sequence.push(ComposeFocus::Body);
        for button in COMPOSE_BUTTON_SEQUENCE {
            sequence.push(ComposeFocus::Button(button));
        }
        sequence
    }

    fn focus_next(&mut self) {
        let sequence = self.focus_sequence();
        let current_idx = sequence
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0);
        let next = (current_idx + 1) % sequence.len();
        self.focus = sequence[next];
    }

    fn focus_prev(&mut self) {
        let sequence = self.focus_sequence();
        let current_idx = sequence
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0);
        let prev = if current_idx == 0 {
            sequence.len() - 1
        } else {
            current_idx - 1
        };
        self.focus = sequence[prev];
    }

    fn focus_button_next(&mut self) {
        let next = match self.focus {
            ComposeFocus::Button(current) => {
                let index = COMPOSE_BUTTON_SEQUENCE
                    .iter()
                    .position(|button| *button == current)
                    .unwrap_or(0);
                COMPOSE_BUTTON_SEQUENCE[(index + 1) % COMPOSE_BUTTON_SEQUENCE.len()]
            }
            _ => COMPOSE_BUTTON_SEQUENCE[0],
        };
        self.focus = ComposeFocus::Button(next);
    }

    fn focus_button_prev(&mut self) {
        let prev = match self.focus {
            ComposeFocus::Button(current) => {
                let index = COMPOSE_BUTTON_SEQUENCE
                    .iter()
                    .position(|button| *button == current)
                    .unwrap_or(0);
                if index == 0 {
                    *COMPOSE_BUTTON_SEQUENCE.last().unwrap()
                } else {
                    COMPOSE_BUTTON_SEQUENCE[index - 1]
                }
            }
            _ => *COMPOSE_BUTTON_SEQUENCE.last().unwrap(),
        };
        self.focus = ComposeFocus::Button(prev);
    }

    fn clear_status(&mut self) {
        self.status = None;
    }

    fn set_status<S: Into<String>>(&mut self, status: S) {
        self.status = Some(status.into());
    }

    pub(crate) fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub(crate) fn draft_id(&self) -> Option<MessageId> {
        self.draft_id
    }

    /// The OpenPGP switches, if the dialog shows them.
    pub(crate) fn pgp(&self) -> Option<PgpChoice> {
        self.pgp
    }

    /// Show the OpenPGP switches, as an installed context would.  The context
    /// is process-wide, so tests cannot install one without every other test
    /// seeing it too.
    #[cfg(test)]
    pub(crate) fn offer_pgp(&mut self, choice: PgpChoice) {
        self.pgp = Some(choice);
    }

    /// Set the OpenPGP switches, where the dialog has them.
    pub(crate) fn set_pgp(&mut self, choice: PgpChoice) {
        if self.pgp.is_some() {
            self.pgp = Some(choice);
        }
    }

    fn toggle_security(&mut self, toggle: SecurityToggle) {
        let Some(choice) = self.pgp.as_mut() else {
            return;
        };
        let (name, on) = match toggle {
            SecurityToggle::Sign => {
                choice.sign = !choice.sign;
                ("Signing", choice.sign)
            }
            SecurityToggle::Encrypt => {
                choice.encrypt = !choice.encrypt;
                ("Encryption", choice.encrypt)
            }
        };
        let state = if on { "on" } else { "off" };
        let mut status = format!("{name} {state}.");

        // Better to hear about a missing key now than from a failed send.
        if toggle == SecurityToggle::Encrypt
            && on
            && let Some(crypto) = crate::openpgp::context()
        {
            let recipients: Vec<String> = [&self.to, &self.cc, &self.bcc]
                .iter()
                .flat_map(|field| split_addresses(&field.value))
                .collect();
            let missing = crypto.missing_keys(&recipients);
            if !missing.is_empty() {
                status.push_str(&format!(" No key for {}.", missing.join(", ")));
            }
        }
        self.set_status(status);
    }

    pub(crate) fn is_editing_draft(&self) -> bool {
        self.draft_id.is_some()
    }

    /// Whether closing compose now would throw away anything: a field, the
    /// body or an attachment.  A blank message closes without asking.
    fn has_content(&self) -> bool {
        [&self.to, &self.cc, &self.bcc, &self.subject]
            .iter()
            .any(|field| !field.value.trim().is_empty())
            || !self.attachments.is_empty()
            || !self.body.is_blank()
    }

    pub(crate) fn field_data(&self, field: ComposeField) -> (&str, usize) {
        match field {
            ComposeField::To => (&self.to.value[..], self.to.cursor),
            ComposeField::Cc => (&self.cc.value[..], self.cc.cursor),
            ComposeField::Bcc => (&self.bcc.value[..], self.bcc.cursor),
            ComposeField::Subject => (&self.subject.value[..], self.subject.cursor),
        }
    }

    /// The recipient field being typed into, with its value and cursor.
    fn recipient_input(&self) -> Option<(ComposeField, String, usize)> {
        match self.focus {
            ComposeFocus::Field(ComposeField::Subject) => None,
            ComposeFocus::Field(field) => {
                let (value, cursor) = self.field_data(field);
                Some((field, value.to_string(), cursor))
            }
            _ => None,
        }
    }

    /// Suggest recipients for what is in front of the cursor.
    fn update_suggestions(&mut self) {
        self.suggestions = Suggestions::default();
        let Some((_, value, cursor)) = self.recipient_input() else {
            return;
        };
        let range = recipient_at(&value, cursor);
        let typed: String = value.chars().take(cursor).skip(range.start).collect();
        let present: Vec<String> = [&self.to, &self.cc, &self.bcc]
            .into_iter()
            .flat_map(|field| split_addresses(&field.value))
            .collect();
        if let Some(contacts) = &self.contacts {
            self.suggestions.recipients = contacts::suggest(contacts, &typed, &present);
        }
    }

    /// Put the highlighted suggestion in place of what has been typed.
    fn accept_suggestion(&mut self) -> bool {
        let suggestions = std::mem::take(&mut self.suggestions);
        let Some(recipient) = suggestions
            .selected
            .and_then(|index| suggestions.recipients.into_iter().nth(index))
        else {
            return false;
        };
        let Some((field, value, cursor)) = self.recipient_input() else {
            return false;
        };
        let range = recipient_at(&value, cursor);
        let before: String = value.chars().take(range.start).collect();
        let after: String = value.chars().skip(range.end).collect();
        let space = if before.is_empty() { "" } else { " " };
        // With the comma that whoever comes next needs, unless it is there.
        let separator = if after.is_empty() { ", " } else { "" };
        let head = format!("{before}{space}{recipient}{separator}");
        let state = self.field_state_mut(field);
        state.cursor = text_len(&head);
        state.value = head + &after;
        true
    }

    /// What is suggested, and which of it is highlighted.
    pub(crate) fn suggestions(&self) -> (&[String], Option<usize>) {
        (&self.suggestions.recipients, self.suggestions.selected)
    }

    pub(crate) fn is_field_focused(&self, field: ComposeField) -> bool {
        matches!(self.focus, ComposeFocus::Field(active) if active == field)
    }

    fn field_state_mut(&mut self, field: ComposeField) -> &mut TextFieldState {
        match field {
            ComposeField::To => &mut self.to,
            ComposeField::Cc => &mut self.cc,
            ComposeField::Bcc => &mut self.bcc,
            ComposeField::Subject => &mut self.subject,
        }
    }

    /// The plain text that goes out with the message as it stands.
    fn serialize_body_plain(&self) -> Result<String> {
        self.body_as_plain_text(self.plain_text_width())
    }

    fn body_as_plain_text(&self, width: usize) -> Result<String> {
        self.body
            .to_plain_text(|document| document_to_plain_text(document, width))
    }

    fn plain_text_width(&self) -> usize {
        if self.is_plain_text() {
            PLAIN_TEXT_ONLY_WIDTH
        } else {
            PLAIN_TEXT_WIDTH
        }
    }

    fn serialize_body_html(&self) -> Result<String> {
        self.body.to_html()
    }

    pub(crate) fn to_outgoing(&self) -> Result<OutgoingMessage> {
        let text_body = self.serialize_body_plain()?;
        let html_body = if self.is_plain_text() {
            None
        } else {
            Some(self.serialize_body_html()?)
        };
        Ok(OutgoingMessage {
            to: split_addresses(&self.to.value),
            cc: split_addresses(&self.cc.value),
            bcc: split_addresses(&self.bcc.value),
            subject: self.subject.value.clone(),
            text_body,
            html_body,
            attachments: self.attachments.clone(),
            in_reply_to: self.thread.in_reply_to.clone(),
            references: self.thread.references.clone(),
            sign: self.pgp.is_some_and(|choice| choice.sign),
            encrypt: self.pgp.is_some_and(|choice| choice.encrypt),
        })
    }

    /// The message to store as a draft, which has more in it than one that is
    /// sent: what it takes to go on writing.
    fn to_draft(&self) -> Result<OutgoingMessage> {
        let mut message = self.to_outgoing()?;
        if message.html_body.is_some() {
            message.html_body = Some(self.body.to_draft_html()?);
        }
        Ok(message)
    }

    pub(crate) fn attachments(&self) -> &[OutgoingAttachment] {
        &self.attachments
    }

    /// Whether the message goes out as plain text alone, without the HTML
    /// alternative.
    pub(crate) fn is_plain_text(&self) -> bool {
        self.plain_text
            .unwrap_or_else(|| self.plain_text_list().is_some())
    }

    /// The configured list among the recipients that, left to itself, makes
    /// this message plain text.
    fn plain_text_list(&self) -> Option<String> {
        let to = split_addresses(&self.to.value);
        let cc = split_addresses(&self.cc.value);
        let bcc = split_addresses(&self.bcc.value);
        self.plain_text_lists
            .first_match(to.iter().chain(&cc).chain(&bcc).map(String::as_str))
    }

    /// The list that decides the format, when the user has not: what the
    /// dialog says about why HTML is left out.
    pub(crate) fn plain_text_reason(&self) -> Option<String> {
        if self.plain_text.is_some() {
            return None;
        }
        self.plain_text_list()
    }

    /// Switch between plain text alone and plain text with HTML, returning
    /// whether the message is now plain text.  The choice holds whoever the
    /// message is addressed to afterwards.
    fn toggle_plain_text(&mut self) -> bool {
        let plain = !self.is_plain_text();
        self.plain_text = Some(plain);
        plain
    }

    /// Keep the format a draft was saved in, where the recipients alone would
    /// pick the other one.
    fn keep_draft_format(&mut self, had_html: bool) {
        if self.plain_text_list().is_some() == had_html {
            self.plain_text = Some(!had_html);
        }
    }

    /// The body as it goes out in plain text, for the preview.
    pub(crate) fn body_plain(&self) -> Option<&str> {
        if self.is_plain_text() {
            self.body_plain_only.as_deref()
        } else {
            self.body_plain.as_deref()
        }
    }

    /// Rough size of the message as it will go on the wire.
    ///
    /// Attachments are base64-encoded when the MIME body is built, and the
    /// encoded figure is the one a provider measures against its limit, so
    /// showing what the files take on disk would understate the message by a
    /// third.  Headers and MIME boundaries are left out: they are noise next to
    /// anything worth watching the size of.
    pub(crate) fn message_size(&self) -> usize {
        let attachments: usize = self
            .attachments
            .iter()
            .map(|attachment| base64_size(attachment.size()))
            .sum();
        let plain = self.body_plain().map_or(0, str::len);
        let html = if self.is_plain_text() {
            0
        } else {
            self.body_html_bytes
        };
        plain + html + attachments
    }

    /// The oversized file waiting for an answer: its name, its size on disk,
    /// and what the message would weigh once it is in.
    pub(crate) fn large_attachment_question(&self) -> Option<(String, usize, usize)> {
        self.attach.asking.as_ref().map(|(path, size)| {
            let size = *size as usize;
            let expanded = expand_user_path(path);
            let name = expanded
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            (name, size, self.message_size() + base64_size(size))
        })
    }

    fn is_asking_about_large_attachment(&self) -> bool {
        self.attach.asking.is_some()
    }

    pub(crate) fn is_attachments_focused(&self) -> bool {
        matches!(self.focus, ComposeFocus::Attachments)
    }

    pub(crate) fn attachment_selected(&self) -> Option<usize> {
        if self.attachments.is_empty() {
            None
        } else {
            Some(self.attachment_selected.min(self.attachments.len() - 1))
        }
    }

    pub(crate) fn attachment_prompt(&self) -> Option<(&str, usize)> {
        self.attachment_prompt
            .as_ref()
            .map(|state| (state.value.as_str(), state.cursor))
    }

    pub(crate) fn is_attachment_prompt_active(&self) -> bool {
        self.attachment_prompt.is_some()
    }

    fn attachment_prompt_mut(&mut self) -> Option<&mut TextFieldState> {
        self.attachment_prompt.as_mut()
    }

    fn open_attachment_prompt(&mut self) {
        self.attachment_prompt = Some(TextFieldState::default());
    }

    fn close_attachment_prompt(&mut self) {
        self.attachment_prompt = None;
    }

    fn add_attachment(&mut self, attachment: OutgoingAttachment) {
        self.attachments.push(attachment);
        self.attachment_selected = self.attachments.len() - 1;
    }

    /// Replace the attachment list, used when seeding compose from an existing
    /// message (reopening a draft, forwarding).
    fn set_attachments(&mut self, attachments: Vec<OutgoingAttachment>) {
        self.attachments = attachments;
        self.attachment_selected = 0;
    }

    fn remove_selected_attachment(&mut self) -> Option<OutgoingAttachment> {
        if self.attachments.is_empty() {
            return None;
        }
        let idx = self.attachment_selected.min(self.attachments.len() - 1);
        let removed = self.attachments.remove(idx);
        if self.attachments.is_empty() {
            self.attachment_selected = 0;
            if matches!(self.focus, ComposeFocus::Attachments) {
                self.focus = ComposeFocus::Body;
            }
        } else if self.attachment_selected >= self.attachments.len() {
            self.attachment_selected = self.attachments.len() - 1;
        }
        Some(removed)
    }

    fn select_attachment_next(&mut self) -> bool {
        if self.attachments.is_empty() {
            return false;
        }
        if self.attachment_selected + 1 < self.attachments.len() {
            self.attachment_selected += 1;
            true
        } else {
            false
        }
    }

    fn select_attachment_prev(&mut self) -> bool {
        if self.attachments.is_empty() {
            return false;
        }
        if self.attachment_selected > 0 {
            self.attachment_selected -= 1;
            true
        } else {
            false
        }
    }

    fn select_attachment_first(&mut self) {
        self.attachment_selected = 0;
    }

    fn select_attachment_last(&mut self) {
        if !self.attachments.is_empty() {
            self.attachment_selected = self.attachments.len() - 1;
        }
    }

    pub(crate) fn body_text(&self) -> &Document {
        &self.body_text
    }

    pub(crate) fn set_body(&mut self, body: Body) {
        self.assign_body(body);
        self.body_scroll = 0;
        self.body_view_height = 0;
    }

    /// Replace the body, keeping its measured size in step.
    ///
    /// The one place the document is assigned, so the plain texts and
    /// [`Self::body_html_bytes`] cannot drift away from what they describe.  A
    /// body that fails to serialize counts as nothing rather than aborting the
    /// edit -- all three are display aids, and [`Self::to_outgoing`] reports
    /// the real failure when the message is actually sent.
    fn assign_body(&mut self, body: Body) {
        self.body = body;
        self.body_plain = self.body_as_plain_text(PLAIN_TEXT_WIDTH).ok();
        self.body_plain_only = self.body_as_plain_text(PLAIN_TEXT_ONLY_WIDTH).ok();
        self.body_text = self.body.to_text_document();
        self.body_html_bytes = self.serialize_body_html().map_or(0, |text| text.len());
    }

    pub(crate) fn set_field_text<S: Into<String>>(&mut self, field: ComposeField, value: S) {
        let text = value.into();
        let state = self.field_state_mut(field);
        state.value = text;
        state.cursor = text_len(&state.value);
    }

    pub(crate) fn is_body_focused(&self) -> bool {
        matches!(self.focus, ComposeFocus::Body)
    }

    /// The body in the format the editor wants.
    fn text_to_edit(&self, format: EditorFormat) -> Result<String> {
        match format {
            EditorFormat::Markdown => self.body.to_markdown(),
            EditorFormat::Html => self.body.to_html_page(),
        }
    }

    fn update_body(&mut self, source: &str, format: EditorFormat) -> Result<()> {
        let mut body = self.body.clone();
        match format {
            EditorFormat::Markdown => body.update_from_markdown(source)?,
            EditorFormat::Html => body.update_from_html(source)?,
        }
        self.assign_body(body);
        self.body_scroll = 0;
        Ok(())
    }

    pub(crate) fn body_scroll(&self) -> usize {
        self.body_scroll
    }

    pub(crate) fn set_body_scroll(&mut self, value: usize) {
        self.body_scroll = value;
    }

    pub(crate) fn set_body_view_height(&mut self, height: usize) {
        self.body_view_height = height;
        if height == 0 {
            self.body_scroll = 0;
        }
    }

    pub(crate) fn scroll_body_lines(&mut self, delta: isize) {
        let current = self.body_scroll as isize;
        let next = (current + delta).max(0);
        self.body_scroll = next as usize;
    }

    pub(crate) fn scroll_body_pages(&mut self, pages: isize) {
        let page = self.body_view_height.max(1) as isize;
        let delta = page.saturating_mul(pages);
        self.scroll_body_lines(delta);
    }
}

impl TextFieldState {
    /// `value` with the cursor behind it.
    fn with_value(value: String) -> Self {
        let cursor = text_len(&value);
        Self { value, cursor }
    }

    /// Do what `key` does in any field.  Whether it was one for a field.
    fn handle_key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Left => {
                self.move_left();
            }
            KeyCode::Right => {
                self.move_right();
            }
            KeyCode::Home => {
                self.move_home();
            }
            KeyCode::End => {
                self.move_end();
            }
            KeyCode::Backspace => {
                self.backspace();
            }
            KeyCode::Delete => {
                self.delete();
            }
            KeyCode::Char(ch) if !is_modified_char(key) => {
                self.insert(ch);
            }
            _ => return false,
        }
        true
    }

    /// Put the cursor in front of the character shown `column` columns into
    /// the field, when `first` is the first character shown.
    fn move_to_column(&mut self, first: usize, column: u16) {
        let mut columns = 0;
        let before = self
            .value
            .chars()
            .skip(first)
            .take_while(|ch| {
                columns += ch.width().unwrap_or(0);
                columns <= usize::from(column)
            })
            .count();
        self.cursor = first + before;
    }

    fn insert(&mut self, ch: char) -> bool {
        if ch == '\n' {
            return false;
        }
        insert_char_at(&mut self.value, &mut self.cursor, ch);
        true
    }

    /// Insert pasted text at the cursor.
    ///
    /// These are single-line fields, so newlines become spaces (pasting a
    /// two-line address block should not glue the lines together) and other
    /// control characters are dropped. Enclosing line breaks are stripped --
    /// terminals routinely append one to a paste -- but spaces are kept, since
    /// a trailing space in a pasted `"addr, "` is deliberate.
    fn insert_str(&mut self, text: &str) -> bool {
        let mut inserted = false;
        let mut pending_space = false;
        for ch in text.trim_matches(['\r', '\n']).chars() {
            let ch = if ch == '\n' || ch == '\r' || ch == '\t' {
                // Collapse runs of line breaks into a single space.
                if pending_space {
                    continue;
                }
                pending_space = true;
                ' '
            } else if ch.is_control() {
                continue;
            } else {
                pending_space = false;
                ch
            };

            if self.insert(ch) {
                inserted = true;
            }
        }
        inserted
    }

    fn backspace(&mut self) -> bool {
        remove_char_before(&mut self.value, &mut self.cursor)
    }

    fn delete(&mut self) -> bool {
        remove_char_at(&mut self.value, &mut self.cursor)
    }

    fn move_left(&mut self) -> bool {
        move_cursor_left(&mut self.cursor)
    }

    fn move_right(&mut self) -> bool {
        let mut cursor = self.cursor;
        let moved = move_cursor_right(&self.value, &mut cursor);
        if moved {
            self.cursor = cursor;
        }
        moved
    }

    fn move_home(&mut self) -> bool {
        move_cursor_home(&mut self.cursor)
    }

    fn move_end(&mut self) -> bool {
        let mut cursor = self.cursor;
        let moved = move_cursor_end(&self.value, &mut cursor);
        if moved {
            self.cursor = cursor;
        }
        moved
    }
}

/// One part of the body, ready to be shown.
pub(crate) struct BodySection {
    /// Which of the parts of the message it is.
    pub(crate) part: usize,
    /// The part as it was sent.
    pub(crate) source: String,
    /// What the part says, if it is HTML.  Plain text is shown as it is.
    pub(crate) document: Option<Document>,
    pub(crate) is_calendar: bool,
}

/// The body of a message to be shown, or just one part of it, with the signatures
/// marked and all addresses turned into links, and the links.
fn sections_to_read(
    content: &MessageContent,
    only_part: Option<usize>,
) -> (Vec<BodySection>, Vec<Link>) {
    let mut links = Links::default();
    let mut sections = match only_part {
        Some(index) => vec![body_section(index, &content.parts[index])],
        None => body_sections(content),
    };
    for section in &mut sections {
        if section.document.is_some()
            && let Cow::Owned(marked) = signatures::mark_in_html(&section.source)
            && let Ok(document) = html::parse(Cursor::new(marked))
        {
            section.document = Some(document);
        }
        match &mut section.document {
            Some(document) => links.add_document(document),
            None if section.is_calendar => {}
            None => links.add_text(&section.source),
        }
    }
    (sections, links.into_vec())
}

/// The body of a message as it is read: every part of it, in order.
fn body_sections(content: &MessageContent) -> Vec<BodySection> {
    content
        .parts
        .iter()
        .enumerate()
        .filter(|(_, part)| !part.superseded)
        .map(|(index, part)| body_section(index, part))
        .collect()
}

fn body_section(index: usize, part: &MessageContentPart) -> BodySection {
    let source = String::from_utf8_lossy(&part.content).into_owned();
    let document = mime_type_matches(part, "text/html")
        .then(|| html::parse(Cursor::new(source.as_str())).ok())
        .flatten();
    BodySection {
        part: index,
        source,
        document,
        is_calendar: mime_type_matches(part, "text/calendar"),
    }
}

/// The body of a stored draft, for writing on.
fn body_from_draft(content: &MessageContent, signature: Option<Signature>) -> Body {
    let sections = body_sections(content);
    if let [section] = sections.as_slice() {
        if section.document.is_none() && !section.is_calendar {
            return Body::from_draft_text(&section.source, signature, draft_paragraphs);
        }
        if section.document.is_some()
            && let Ok(mut body) = Body::from_draft_html(&section.source)
        {
            body.allow_signature(signature);
            return body;
        }
    }
    Body::new(document_from_sections(sections, draft_paragraphs))
}

/// The body of a message as a quote below the lines of `introduction`.
fn quote_message(
    introduction: &[String],
    content: &MessageContent,
    signature: Option<Signature>,
) -> Body {
    let sections = body_sections(content);
    let parts: Vec<_> = sections
        .iter()
        .map(|section| match section.document {
            Some(_) => Quoted::Html(section.source.clone()),
            None => Quoted::Text(literal_paragraphs(&section.source)),
        })
        .collect();
    let document = document_from_sections(sections, literal_paragraphs);
    Body::quoting(introduction, &parts, document, signature)
}

fn document_from_sections(
    sections: Vec<BodySection>,
    plain_text: fn(&str) -> Vec<Paragraph>,
) -> Document {
    let mut document = Document::new();
    for section in sections {
        document.paragraphs.extend(match section.document {
            Some(html) => html.paragraphs,
            None => plain_text(&section.source),
        });
    }
    document
}

/// Plain text exactly as it was written, line by line.
///
/// Nothing in it is markup: a diff, a list or a line that opens with a year
/// has to come out the way it went in.  A blank line starts a new paragraph;
/// further ones are kept as line breaks in front of the text that follows.
fn literal_paragraphs(text: &str) -> Vec<Paragraph> {
    let mut paragraphs = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut blank = 0;
    for line in text.lines() {
        let line = expand_tabs(line.trim_end());
        if line.is_empty() {
            blank += 1;
            continue;
        }
        if blank > 0 && !lines.is_empty() {
            paragraphs.push(text_paragraph(lines.join("\n")));
            lines = vec![String::new(); blank - 1];
        }
        blank = 0;
        lines.push(line);
    }
    if !lines.is_empty() {
        paragraphs.push(text_paragraph(lines.join("\n")));
    }
    paragraphs
}

/// `line` with its tabs written out as spaces, which survive where a tab is
/// taken for any other white space.
pub(crate) fn expand_tabs(line: &str) -> String {
    const TAB_WIDTH: usize = 8;
    let mut out = String::with_capacity(line.len());
    let mut column = 0;
    for ch in line.chars() {
        if ch == '\t' {
            let width = TAB_WIDTH - column % TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', width));
            column += width;
        } else {
            out.push(ch);
            column += 1;
        }
    }
    out
}

/// A draft that was stored as plain text: what the user wrote, which is
/// Markdown, around quotes, which are other people's text and are taken
/// literally.
fn draft_paragraphs(text: &str) -> Vec<Paragraph> {
    let mut paragraphs = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    for block in lines.chunk_by(|a, b| a.starts_with('>') == b.starts_with('>')) {
        if block[0].starts_with('>') {
            let quoted: Vec<&str> = block
                .iter()
                .map(|line| line[1..].strip_prefix(' ').unwrap_or(&line[1..]))
                .collect();
            paragraphs
                .push(Paragraph::new_quote().with_children(literal_paragraphs(&quoted.join("\n"))));
            continue;
        }
        // Blank lines next to a quote are what an empty paragraph looks like
        // there, one for every two beyond the first.  Markdown reads them that
        // way between two blocks, but here it sees only one side of the gap.
        let empty = |blank: usize| vec![Paragraph::new_text(); blank.saturating_sub(1) / 2];
        let is_blank = |line: &&&str| line.trim().is_empty();
        let leading = block.iter().take_while(is_blank).count();
        let trailing = block[leading..].iter().rev().take_while(is_blank).count();
        if !paragraphs.is_empty() {
            paragraphs.extend(empty(leading));
        }
        let written = block[leading..].join("\n");
        match markdown::parse(Cursor::new(written.as_str())) {
            Ok(document) => paragraphs.extend(document.paragraphs),
            Err(_) => paragraphs.extend(literal_paragraphs(&written)),
        }
        paragraphs.extend(empty(trailing));
    }
    paragraphs
}

/// Where the plain text that goes alongside HTML is wrapped.
const PLAIN_TEXT_WIDTH: usize = 80;

/// Where plain text sent alone is wrapped: narrower, the way mailing lists
/// ask for it, so a line still fits once it has been quoted a few times.
const PLAIN_TEXT_ONLY_WIDTH: usize = 72;

fn document_to_plain_text(document: &Document, width: usize) -> Result<String> {
    let mut buffer = Vec::new();
    {
        let mut formatter = Formatter::new_ascii(&mut buffer);
        formatter.style = plain_text_style(width);
        formatter
            .write_document(document)
            .context("failed to render FTML document as plain text")?;
    }
    String::from_utf8(buffer).context("plain text serialization produced invalid UTF-8")
}

fn plain_text_style(width: usize) -> FormattingStyle {
    let mut style = FormattingStyle::ascii();
    // Quoted the way mail is: what a list reader expects, and what is read
    // back as a quote when a draft stored as plain text alone is reopened.
    style.quote_prefix = "> ".to_string();
    style.wrap_width = width;
    style.enable_osc8_hyperlinks = false;
    style
}

fn mime_type_matches(part: &MessageContentPart, expected: &str) -> bool {
    part.content_type
        .split(';')
        .next()
        .map(|value| value.trim())
        .is_some_and(|value| value.eq_ignore_ascii_case(expected))
}

fn prefix_subject(subject: &str, prefix: &str) -> String {
    let trimmed = subject.trim();
    if trimmed.is_empty() {
        return prefix.trim_end().to_string();
    }

    let prefix_lower = prefix.to_ascii_lowercase();
    let subject_lower = trimmed.to_ascii_lowercase();
    if subject_lower.starts_with(&prefix_lower) {
        trimmed.to_string()
    } else {
        format!("{} {}", prefix.trim_end(), trimmed)
    }
}

fn text_paragraph(content: impl Into<String>) -> Paragraph {
    Paragraph::new_text().with_content(vec![Span::new_text(content.into())])
}

/// What the status bar says while composing a reply of `kind`.
fn reply_status_line(kind: ReplyKind, subject: &str) -> String {
    match kind {
        ReplyKind::Author => format!("Replying to '{subject}'."),
        ReplyKind::All => format!("Reply all to '{subject}'."),
        ReplyKind::List => format!("Replying to the list about '{subject}'."),
    }
}

/// The recipients of a reply, worked out from the message being answered.
#[derive(Debug, Default, PartialEq)]
struct ReplyAddressing {
    to: Vec<String>,
    cc: Vec<String>,
    /// The list a plain reply to a list message leaves out, so the status line
    /// can say the reply goes to the author alone.
    private_to_list: Option<String>,
}

/// Address a reply the way Mutt and Gmail do.
///
/// - A reply goes to Reply-To when the message has one, otherwise to From.
/// - A reply-all puts the same in To, and everyone else the message went to in
///   the Cc -- unless the message names a Mail-Followup-To, which is where its
///   author asked every follow-up to go, and which a reply-all then goes to
///   alone.
/// - Answering one's own mail follows up to whom it was sent, not to oneself.
/// - The account's own addresses never land in the Cc.
/// - A reply to the list goes to its List-Post address alone; without one it is
///   a plain reply.
///
/// `content` is the loaded message; when it carries no addresses at all -- a
/// backend that does not fill them in -- the list entry stands in for it.
fn reply_addressing(
    message: &Message,
    content: &MessageContent,
    own_addresses: &[String],
    kind: ReplyKind,
) -> ReplyAddressing {
    if kind == ReplyKind::List
        && let Some(list) = &content.list_post
    {
        return ReplyAddressing {
            to: vec![list.clone()],
            ..ReplyAddressing::default()
        };
    }
    let reply_all = kind == ReplyKind::All;

    let own: Vec<String> = own_addresses.iter().map(|own| address_key(own)).collect();
    let is_own = |recipient: &String| own.contains(&address_key(recipient));

    let from = if content.from.is_empty() {
        cleaned(std::slice::from_ref(&message.sender))
    } else {
        cleaned(&content.from)
    };
    let (original_to, original_cc) = if content.to.is_empty() && content.cc.is_empty() {
        (cleaned(&message.recipients), Vec::new())
    } else {
        (cleaned(&content.to), cleaned(&content.cc))
    };
    let sent_by_me = !from.is_empty() && from.iter().all(is_own);

    if reply_all {
        let followup: Vec<String> = cleaned(&content.mail_followup_to)
            .into_iter()
            .filter(|recipient| !is_own(recipient))
            .collect();
        if !followup.is_empty() {
            return ReplyAddressing {
                to: deduplicated(followup, &[]),
                ..ReplyAddressing::default()
            };
        }
    }

    let reply_to = cleaned(&content.reply_to);
    let mut to = if sent_by_me {
        original_to.clone()
    } else if !reply_to.is_empty() {
        reply_to
    } else {
        from
    };
    if to.is_empty() {
        to.extend(original_to.first().cloned());
    }
    let to = deduplicated(to, &[]);

    let cc = if reply_all {
        let others = if sent_by_me {
            original_cc
        } else {
            original_to.into_iter().chain(original_cc).collect()
        };
        let others = others.into_iter().filter(|recipient| !is_own(recipient));
        deduplicated(others.collect(), &to)
    } else {
        Vec::new()
    };

    let private_to_list = content.list_post.clone().filter(|list| {
        let list = address_key(list);
        !reply_all && !to.iter().any(|recipient| address_key(recipient) == list)
    });

    ReplyAddressing {
        to,
        cc,
        private_to_list,
    }
}

/// `recipients` trimmed, without the empty ones.
fn cleaned(recipients: &[String]) -> Vec<String> {
    recipients
        .iter()
        .map(|recipient| recipient.trim())
        .filter(|recipient| !recipient.is_empty())
        .map(str::to_string)
        .collect()
}

/// `recipients` with each mailbox kept once, and none that is in `already`.
fn deduplicated(recipients: Vec<String>, already: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = already.iter().map(|r| address_key(r)).collect();
    recipients
        .into_iter()
        .filter(|recipient| {
            let key = address_key(recipient);
            let new = !seen.contains(&key);
            seen.push(key);
            new
        })
        .collect()
}

/// The `user@host` of a recipient, lowercased, so `Ada <ADA@example.com>` and
/// `ada@example.com` are recognised as the same mailbox.
fn address_key(recipient: &str) -> String {
    let recipient = recipient.trim();
    let bare = match (recipient.rfind('<'), recipient.rfind('>')) {
        (Some(open), Some(close)) if open < close => &recipient[open + 1..close],
        _ => recipient,
    };
    bare.trim().to_lowercase()
}

fn build_reply_body(
    content: &MessageContent,
    sender: &str,
    sent: OffsetDateTime,
    signature: Option<Signature>,
) -> Body {
    let date_str = sent.format(&Rfc2822).unwrap_or_else(|_| sent.to_string());
    let header = if sender.trim().is_empty() {
        format!("On {date_str}, the sender wrote:")
    } else {
        format!("On {date_str}, {sender} wrote:")
    };

    quote_message(&[header], content, signature)
}

fn build_forward_body(
    content: &MessageContent,
    message: &Message,
    signature: Option<Signature>,
) -> Body {
    let mut introduction = vec!["---------- Forwarded message ---------".to_string()];

    if !message.sender.trim().is_empty() {
        introduction.push(format!("From: {}", message.sender.trim()));
    }

    let date_str = message
        .sent
        .format(&Rfc2822)
        .unwrap_or_else(|_| message.sent.to_string());
    introduction.push(format!("Date: {date_str}"));

    if !message.recipients.is_empty() {
        introduction.push(format!("To: {}", message.recipients.join(", ")));
    }

    if !message.subject.trim().is_empty() {
        introduction.push(format!("Subject: {}", message.subject.trim()));
    }

    quote_message(&introduction, content, signature)
}

/// Split a recipient field at `,` and `;` -- but not inside a quoted name,
/// where a comma is part of the name: `"Doe, John" <john@example.com>` is one
/// recipient, and it is how a reopened draft writes him back.
fn split_addresses(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (idx, c) in input.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' | ';' if !quoted => {
                parts.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);

    parts
        .into_iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .map(|part| part.to_string())
        .collect()
}

/// Whether `key` goes to the next thread, or to the previous one.
fn thread_direction(key: &KeyEvent) -> Option<bool> {
    if key.modifiers != KeyModifiers::CONTROL {
        return None;
    }
    match key.code {
        KeyCode::Char('n') => Some(true),
        KeyCode::Char('p') => Some(false),
        _ => None,
    }
}

/// Whether `key` is a character held down with Ctrl or Alt.  That is another
/// key than the character alone, and none of the single-letter shortcuts.
fn is_modified_char(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

fn text_len(text: &str) -> usize {
    text.chars().count()
}

pub(crate) fn byte_index_for(text: &str, char_index: usize) -> usize {
    if char_index == 0 {
        return 0;
    }

    for (count, (idx, _)) in text.char_indices().enumerate() {
        if count == char_index {
            return idx;
        }
    }

    text.len()
}

fn insert_char_at(text: &mut String, cursor: &mut usize, ch: char) {
    let idx = byte_index_for(text, *cursor);
    text.insert(idx, ch);
    *cursor += 1;
}

fn remove_char_before(text: &mut String, cursor: &mut usize) -> bool {
    if *cursor == 0 {
        return false;
    }
    let start_idx = byte_index_for(text, *cursor - 1);
    let end_idx = byte_index_for(text, *cursor);
    if start_idx < end_idx {
        text.drain(start_idx..end_idx);
        *cursor -= 1;
        true
    } else {
        false
    }
}

fn remove_char_at(text: &mut String, cursor: &mut usize) -> bool {
    let len = text_len(text);
    if *cursor >= len {
        return false;
    }
    let start_idx = byte_index_for(text, *cursor);
    let end_idx = byte_index_for(text, *cursor + 1);
    if start_idx < end_idx {
        text.drain(start_idx..end_idx);
        true
    } else {
        false
    }
}

fn move_cursor_left(cursor: &mut usize) -> bool {
    if *cursor == 0 {
        false
    } else {
        *cursor -= 1;
        true
    }
}

fn move_cursor_right(text: &str, cursor: &mut usize) -> bool {
    let len = text_len(text);
    if *cursor >= len {
        false
    } else {
        *cursor += 1;
        true
    }
}

fn move_cursor_home(cursor: &mut usize) -> bool {
    if *cursor == 0 {
        false
    } else {
        *cursor = 0;
        true
    }
}

fn move_cursor_end(text: &str, cursor: &mut usize) -> bool {
    let len = text_len(text);
    if *cursor == len {
        false
    } else {
        *cursor = len;
        true
    }
}

struct ShortcutMenuState {
    menu: ShortcutMenu,
}

pub(crate) struct ShortcutMenu {
    title: &'static str,
    items: Vec<ShortcutItem>,
}

#[derive(Clone)]
struct ShortcutItem {
    key: char,
    description: String,
    action: ShortcutAction,
}

#[derive(Clone, Copy)]
enum ShortcutAction {
    SwitchMailbox(MailboxKind),
    SwitchAccount(usize),
    /// Open the [`FolderPicker`], for a mailbox that has no key of its own.
    PickFolder,
}

/// What messages can have in common.
#[derive(Clone, Copy)]
enum InCommon {
    Sender,
    List,
}

pub(crate) struct ShortcutEntry<'a> {
    pub(crate) key: char,
    pub(crate) description: &'a str,
}

impl ShortcutMenuState {
    /// `archive` is what the key for the archive opens.
    fn mailbox_menu(archive: MailboxKind) -> Self {
        let items = vec![
            ShortcutItem::mailbox('i', "Inbox", MailboxKind::Inbox),
            ShortcutItem::mailbox('s', "Starred", MailboxKind::Starred),
            ShortcutItem::mailbox('I', "Important", MailboxKind::Important),
            ShortcutItem::mailbox('t', "Sent", MailboxKind::Sent),
            ShortcutItem::mailbox('d', "Drafts", MailboxKind::Drafts),
            ShortcutItem::mailbox('a', archive.title(), archive),
            ShortcutItem::mailbox('S', "Spam", MailboxKind::Spam),
            ShortcutItem::mailbox('T', "Trash", MailboxKind::Trash),
            ShortcutItem {
                key: 'f',
                description: "Folder...".to_string(),
                action: ShortcutAction::PickFolder,
            },
        ];

        Self {
            menu: ShortcutMenu {
                title: "Go to",
                items,
            },
        }
    }

    fn account_menu(items: Vec<ShortcutItem>) -> Self {
        Self {
            menu: ShortcutMenu {
                title: "Go to account",
                items,
            },
        }
    }

    fn menu(&self) -> &ShortcutMenu {
        &self.menu
    }

    fn action_for(&self, key: char) -> Option<ShortcutAction> {
        self.menu
            .items
            .iter()
            .find(|item| item.matches(key))
            .map(|item| item.action)
    }
}

impl ShortcutMenu {
    pub(crate) fn title(&self) -> &'static str {
        self.title
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = ShortcutEntry<'_>> + '_ {
        self.items.iter().map(|item| ShortcutEntry {
            key: item.key(),
            description: item.description(),
        })
    }
}

impl ShortcutItem {
    fn mailbox(key: char, description: &'static str, mailbox: MailboxKind) -> Self {
        Self {
            key,
            description: description.to_string(),
            action: ShortcutAction::SwitchMailbox(mailbox),
        }
    }

    fn matches(&self, key: char) -> bool {
        self.key == key
    }

    fn key(&self) -> char {
        self.key
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn account(key: char, description: String, index: usize) -> Self {
        Self {
            key,
            description,
            action: ShortcutAction::SwitchAccount(index),
        }
    }
}

/// Every folder of the account in one list, narrowed down as the user types
/// until the one they want is highlighted.
///
/// Opened from the `g` menu, for the folders and labels that have no key
/// of their own there.  The list comes from the backend on a worker thread,
/// so the dialog is up -- and taking keys -- before the answer is in.
pub(crate) struct FolderPicker {
    query: TextFieldState,
    /// The account's folders in the order they are listed, once known.
    folders: Option<Vec<MailboxKind>>,
    loader: Option<Receiver<Result<Vec<MailboxKind>, String>>>,
    error: Option<String>,
    /// The names of all folders there are, whether listed here or not.
    taken: Vec<String>,
    /// Indices into `folders` of the ones `query` matches.
    matches: Vec<usize>,
    /// Position in `matches` of the highlighted folder, or right behind them
    /// for the [`Self::new_label`].
    selected: usize,
    /// The folder already open, marked as such in the list.
    current: MailboxKind,
    purpose: FolderPurpose,
    started: Instant,
}

/// How the [`FolderPicker`]'s list is getting on, for the renderer.
pub(crate) enum FolderListState<'a> {
    Loading(std::time::Duration),
    Failed(&'a str),
    Ready,
}

/// What a folder is picked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderPurpose {
    Open,
    /// To move the open or selected message there.
    Move,
    /// To add it to this message as a label, or to remove it.
    Label(MessageId),
}

impl FolderPurpose {
    /// Whether `folder` is one to pick for this, with `current` open.
    ///
    /// Nothing is moved to where it already is, nor to the folders that list
    /// what is starred, important, sent, a draft, or anything at all.  Labels
    /// are the folders of the user's own, including the open one.
    fn allows(self, folder: MailboxKind, current: MailboxKind) -> bool {
        match self {
            Self::Open => true,
            Self::Move => {
                folder != current
                    && !matches!(
                        folder,
                        MailboxKind::Starred
                            | MailboxKind::Important
                            | MailboxKind::Sent
                            | MailboxKind::Drafts
                            | MailboxKind::AllMail
                    )
            }
            Self::Label(_) => matches!(folder, MailboxKind::Folder(_)),
        }
    }
}

impl FolderPicker {
    fn new(
        purpose: FolderPurpose,
        current: MailboxKind,
        loader: Receiver<Result<Vec<MailboxKind>, String>>,
    ) -> Self {
        Self {
            query: TextFieldState::default(),
            folders: None,
            loader: Some(loader),
            error: None,
            taken: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            current,
            purpose,
            started: Instant::now(),
        }
    }

    pub(crate) fn purpose(&self) -> FolderPurpose {
        self.purpose
    }

    /// Take the list once the backend has sent it.
    fn poll(&mut self) {
        let Some(receiver) = self.loader.as_ref() else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("the folder list never arrived".to_string()),
        };
        self.loader = None;
        match result {
            Ok(mut folders) => {
                self.taken = folders.iter().map(|it| it.title().to_string()).collect();
                folders.retain(|folder| self.purpose.allows(*folder, self.current));
                self.folders = Some(sorted_folders(folders));
                self.refilter();
            }
            Err(err) => self.error = Some(err),
        }
    }

    /// Match the list against the query again, keeping the highlight on the
    /// folder it was on if that one still matches.
    fn refilter(&mut self) {
        let Some(folders) = self.folders.as_ref() else {
            return;
        };
        let highlighted = self.matches.get(self.selected).copied();
        let terms: Vec<String> = self
            .query
            .value
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.matches = folders
            .iter()
            .enumerate()
            .filter(|(_, folder)| {
                let title = folder.title().to_lowercase();
                terms.iter().all(|term| title.contains(term.as_str()))
            })
            .map(|(index, _)| index)
            .collect();
        self.selected = highlighted
            .and_then(|index| self.matches.iter().position(|found| *found == index))
            .unwrap_or(0);
    }

    /// The label that can be created: what has been typed, unless there is one
    /// of that name.
    pub(crate) fn new_label(&self) -> Option<String> {
        if self.folders.is_none() || !matches!(self.purpose, FolderPurpose::Label(_)) {
            return None;
        }
        let parts: Vec<&str> = self.query.value.split('/').map(str::trim).collect();
        let name = parts.join("/");
        let lower = name.to_lowercase();
        let is_taken = self.taken.iter().any(|taken| taken.to_lowercase() == lower);
        (!is_taken && parts.iter().all(|part| !part.is_empty())).then_some(name)
    }

    /// List a label that has just been created, and highlight it.
    fn add_label(&mut self, label: MailboxKind) {
        let Some(mut folders) = self.folders.take() else {
            return;
        };
        self.taken.push(label.title().to_string());
        folders.push(label);
        let folders = self.folders.insert(sorted_folders(folders));
        let index = folders.iter().position(|folder| *folder == label);
        self.refilter();
        let row = self.matches.iter().position(|found| Some(*found) == index);
        self.selected = row.unwrap_or(0);
    }

    fn move_selection(&mut self, delta: isize) {
        let rows = self.matches.len() + usize::from(self.new_label().is_some());
        let Some(last) = rows.checked_sub(1) else {
            return;
        };
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    /// The highlighted folder, if anything matches.
    fn chosen(&self) -> Option<MailboxKind> {
        let folders = self.folders.as_ref()?;
        let index = *self.matches.get(self.selected)?;
        folders.get(index).copied()
    }

    /// The query and the cursor in it, shaped like
    /// [`SaveAttachmentDialog::folder_data`] for the same field renderer.
    pub(crate) fn query(&self) -> (&str, usize) {
        (&self.query.value, self.query.cursor)
    }

    pub(crate) fn state(&self) -> FolderListState<'_> {
        if let Some(error) = self.error.as_deref() {
            FolderListState::Failed(error)
        } else if self.folders.is_none() {
            FolderListState::Loading(clock::elapsed(self.started))
        } else {
            FolderListState::Ready
        }
    }

    /// How many folders the account has, matching or not: the dialog is
    /// sized by this, so it holds still while the list narrows.
    pub(crate) fn folder_count(&self) -> usize {
        self.folders.as_ref().map_or(0, Vec::len)
    }

    /// The matching folders' names, each with whether it is the one open.
    pub(crate) fn matches(&self) -> impl Iterator<Item = (&str, bool)> + '_ {
        let folders = self.folders.as_deref().unwrap_or_default();
        self.matches.iter().filter_map(move |index| {
            let folder = folders.get(*index)?;
            Some((folder.title(), *folder == self.current))
        })
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }
}

/// `folders` in the order the picker lists them: the mailboxes the `g` menu
/// has keys for first, as it lists them, then the account's own folders by
/// name.
fn sorted_folders(mut folders: Vec<MailboxKind>) -> Vec<MailboxKind> {
    let rank = |kind: &MailboxKind| {
        MailboxKind::ALL
            .iter()
            .position(|known| known == kind)
            .unwrap_or_else(|| {
                let is_own = matches!(kind, MailboxKind::Folder(_));
                MailboxKind::ALL.len() + usize::from(is_own)
            })
    };
    folders.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.title().to_lowercase().cmp(&b.title().to_lowercase()))
            .then_with(|| a.title().cmp(b.title()))
    });
    folders.dedup();
    folders
}

impl App {
    /// Build the application state around the configured accounts.
    /// Build the application state and start loading every account.
    ///
    /// Nothing here touches the network.  Each account begins empty with its
    /// inbox load already running on its own thread, so the caller can put a
    /// frame on screen immediately and the accounts connect in parallel instead
    /// of one after another.  Until a load reports back, the account shows the
    /// overlay from [`Self::loading_overlay`] rather than an empty list.
    pub fn new(descriptors: Vec<AccountDescriptor>) -> Result<Self> {
        if descriptors.is_empty() {
            return Err(anyhow!("no accounts configured"));
        }

        let accounts = descriptors
            .into_iter()
            .map(|descriptor| {
                // Replaced by the loader's channel once the mailbox is up; until
                // then a disconnected receiver just yields no events.
                AccountState {
                    name: descriptor.name,
                    backend: descriptor.backend,
                    signature: descriptor.signature,
                    mailbox: MailboxState::new(),
                    message_view: None,
                    commit_batches: VecDeque::new(),
                    commit_progress: None,
                    mailbox_loader: None,
                    mailbox_load_progress: None,
                    loading: None,
                    loaded: false,
                    reselect: None,
                    connected: false,
                    message_loader: None,
                    open_thread: OpenThread::default(),
                    label_creation: None,
                    scheduled_actions: Vec::new(),
                    notice: None,
                    current_mailbox: MailboxKind::Inbox,
                    mailbox_generation: 0,
                    search: None,
                    results: None,
                }
            })
            .collect::<Vec<_>>();

        let mut app = Self {
            accounts,
            active_account: 0,
            compose: None,
            should_quit: false,
            pending_shortcut: None,
            pending_navigation: None,
            folder_picker: None,
            help: None,
            action_menu: None,
            mouse: false,
            clicks: Clicks::default(),
            flash: None,
            save_attachment: None,
            message_prompt: None,
            command_history: CommandHistory::default(),
            link_picker: None,
            saving_message: None,
            piped_message: None,
            browser_page: None,
            outgoing: None,
            unsubscribing: None,
            web_lookup: None,
            needs_full_redraw: false,
            confirmation: None,
            failures: Vec::new(),
            passphrase: None,
            passphrase_queue: None,
            plain_text_lists: PlainTextLists::default(),
            editor: EditorSettings::default(),
            threads: ThreadSettings::default(),
            default_signature: None,
            address_book: AddressBook::default(),
            list_height: 0,
            clipboard: Box::new(clipboard::copy),
            copying: None,
            opener: Box::new(|target| open::that_detached(target)),
            opened_files: None,
        };

        for index in 0..app.accounts.len() {
            app.begin_mailbox_load_for(index, MailboxKind::Inbox, None)?;
        }

        Ok(app)
    }

    /// Have the account at `index` on screen first.
    pub fn start_with_account(&mut self, index: usize) {
        if index < self.accounts.len() {
            self.active_account = index;
        }
    }

    /// Say `notice` in the status line once the mailbox has loaded, until
    /// something else takes its place.
    pub fn set_startup_notice(&mut self, notice: String) {
        self.current_account_mut().notice = Some(notice);
    }

    /// Send mail to these lists as plain text alone, unless the user switches
    /// a message back.
    pub fn set_plain_text_lists(&mut self, lists: PlainTextLists) {
        self.plain_text_lists = lists;
    }

    /// Write messages in this editor.
    pub fn set_editor(&mut self, editor: EditorSettings) {
        self.editor = editor;
    }

    /// Show threads the way `settings` say.
    pub fn set_threads(&mut self, settings: ThreadSettings) {
        self.threads = settings;
        for index in 0..self.accounts.len() {
            self.accounts[index].mailbox.fold_all = settings.folded;
            self.with_account(index, Self::rearrange);
        }
    }

    /// Use `signature` for accounts that don't have one.
    pub fn set_default_signature(&mut self, signature: Option<Signature>) {
        self.default_signature = signature;
    }

    /// The signature of the account on screen, if there is one.  The server may
    /// only be able to say so once it is connected.
    fn signature(&self) -> Option<Signature> {
        let configured = self.current_account().signature.clone();
        configured
            .or_else(|| self.backend.signature())
            .or_else(|| self.default_signature.clone())
    }

    /// Suggest the people in `book` as recipients, and add to it whoever the
    /// user writes to.
    pub(crate) fn set_address_book(&mut self, book: AddressBook) {
        self.address_book = book;
    }

    /// An empty message, which knows which recipients want plain text.
    fn new_compose(&self) -> ComposeState {
        ComposeState {
            plain_text_lists: self.plain_text_lists.clone(),
            ..ComposeState::default()
        }
    }

    /// Whether the screen has to be repainted from scratch, clearing the request.
    ///
    /// The renderer only writes the cells that changed since the last frame, so
    /// anything that hands the terminal to another program -- the editor -- has
    /// to say so, or the first frame back paints a diff against a screen that
    /// was wiped meanwhile.
    pub fn take_full_redraw(&mut self) -> bool {
        std::mem::take(&mut self.needs_full_redraw)
    }

    fn current_account(&self) -> &AccountState {
        &self.accounts[self.active_account]
    }

    fn current_account_mut(&mut self) -> &mut AccountState {
        &mut self.accounts[self.active_account]
    }

    fn mailbox_mut(&mut self) -> &mut MailboxState {
        &mut self.current_account_mut().mailbox
    }

    fn set_message_view(&mut self, view: Option<MessageViewState>) {
        self.current_account_mut().message_view = view;
    }

    /// Whether the main loop should terminate.
    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Determine which view should be rendered by the UI.
    pub fn active_view(&self) -> ActiveView {
        if self.compose.is_some() {
            ActiveView::Compose
        } else if self.current_account().message_view.is_some() {
            ActiveView::Message
        } else {
            ActiveView::Mailbox
        }
    }

    /// Entry point for keyboard handling used by the main event loop.
    ///
    /// Deliberately does not poll the backend first.  The main loop polls right
    /// before every frame, so the key acts on exactly the list the user saw
    /// when they pressed it; polling here would let a batch of headers or a
    /// removed message shift the selection between that frame and the key.
    pub fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        // Windows reports releasing a key as an event of its own, which would
        // otherwise act on every keystroke a second time.
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }

        // A worker is blocked on this; nothing else gets a key until it has
        // its answer.
        if self.passphrase.is_some() {
            self.handle_passphrase_key(key);
            return Ok(());
        }

        // A pending question takes the key, whatever view is up: `y` goes
        // ahead, anything else backs out.
        if let Some(pending) = self.confirmation.take() {
            if matches!(key.code, KeyCode::Char('y' | 'Y')) && !is_modified_char(&key) {
                match pending.kind {
                    Confirmation::DiscardCompose => self.cancel_compose(),
                    Confirmation::Quit => self.should_quit = true,
                    Confirmation::OpenAttachment(path) => self.open_written_attachment(&path),
                    Confirmation::Unsubscribe(way) => self.unsubscribe(way),
                    Confirmation::LoadRemoteContent(id) => self.view_in_browser(id, true),
                }
            }
            return Ok(());
        }

        if self.process_pending_navigation(key)? {
            return Ok(());
        }

        if let Some(index) = self.failure_at_hand() {
            return self.handle_failure_key(index, key);
        }

        if self.help.is_some() {
            self.handle_help_key(key);
            return Ok(());
        }

        if self.action_menu.is_some() {
            return self.handle_action_menu_key(key);
        }

        if self.folder_picker.is_some() {
            return self.handle_folder_picker_key(key);
        }

        if self.save_attachment.is_some() {
            return self.handle_save_attachment_key(key);
        }

        if self.message_prompt.is_some() {
            self.handle_message_prompt_key(key);
            return Ok(());
        }

        if self.link_picker.is_some() {
            return self.handle_link_picker_key(key);
        }

        if self.piped_message.is_some() {
            self.handle_piped_message_key(key);
            return Ok(());
        }

        let active_view = self.active_view();
        if matches!(active_view, ActiveView::Compose) {
            return self.handle_compose_key(key);
        }

        // What was said about the last key has been read by now.
        if let Some(view) = self.message_view.as_mut() {
            view.info_line = None;
        }

        // Route keys to the focused search input before anything else.
        if matches!(active_view, ActiveView::Mailbox)
            && self.search.as_ref().is_some_and(|s| s.focused)
        {
            return self.handle_search_key(key);
        }

        if self.process_pending_shortcut(key)? {
            return Ok(());
        }

        self.flash_action_bar(&key);

        if self.pending_shortcut.is_none()
            && self.compose.is_none()
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
        {
            match key.code {
                KeyCode::Char('g') => {
                    self.open_mailbox_menu();
                    return Ok(());
                }
                KeyCode::Char('G') => {
                    self.open_account_menu();
                    return Ok(());
                }
                KeyCode::Char('?') | KeyCode::F(1) => {
                    self.open_help();
                    return Ok(());
                }
                KeyCode::Char('.') => {
                    self.open_action_menu();
                    return Ok(());
                }
                KeyCode::Char('o') => {
                    if let Some(message) = self.message_at_hand() {
                        self.view_in_browser(message.id, false);
                    }
                    return Ok(());
                }
                KeyCode::Char('O') => {
                    self.open_in_web();
                    return Ok(());
                }
                KeyCode::Char('|') => {
                    self.ask_where_to_pipe_message();
                    return Ok(());
                }
                _ => {}
            }
        }

        match self.active_view() {
            ActiveView::Mailbox => self.handle_mailbox_key(key),
            ActiveView::Message => self.handle_message_key(key),
            ActiveView::Compose => self.handle_compose_key(key),
        }
    }

    /// Highlight the entry of the action bar that `key` is about to act on.
    fn flash_action_bar(&mut self, key: &KeyEvent) {
        self.flash = match self.message_view.as_ref() {
            // Never the star that `s` is for: without attachments to save,
            // the bar has no entry for this.
            Some(view) if key.code == KeyCode::Char('S') && view.content.attachments.is_empty() => {
                None
            }
            // It does not close the message then, and `Right` opens no link.
            Some(view)
                if view.selected_link.is_some()
                    && matches!(key.code, KeyCode::Esc | KeyCode::Right) =>
            {
                None
            }
            Some(view) => Flash::new(key, self.message_action_bar(view)),
            None => Flash::new(key, self.inbox_action_bar()),
        };
    }

    /// The entry of the action bar to highlight, if one was used just now.
    pub(crate) fn action_bar_flash(&self) -> Option<&Flash> {
        self.flash
            .as_ref()
            .filter(|flash| flash.remaining().is_some())
    }

    /// Say whether clicks and the wheel are taken from the terminal.
    pub fn set_mouse(&mut self, mouse: bool) {
        self.mouse = mouse;
    }

    /// Where the renderer notes what can be clicked.
    pub(crate) fn clicks(&self) -> &Clicks {
        &self.clicks
    }

    /// Entry point for the mouse.
    pub fn handle_mouse(&mut self, event: MouseEvent) -> Result<()> {
        if self.passphrase.is_some() {
            return Ok(());
        }
        let click = self.clicks.at((event.column, event.row).into());
        // A question is only answered by its menu, not by a click that was
        // meant for something else, and a message on its way stays as it is.
        if self.question().is_some() {
            if event.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(Click::Answer(key)) = click
            {
                return self.handle_key(key.into());
            }
            return Ok(());
        }
        if self.compose.is_some() && self.outgoing.is_some() {
            return Ok(());
        }
        match (event.kind, click) {
            (MouseEventKind::ScrollUp, _) => self.scroll_wheel(-WHEEL_STEP),
            (MouseEventKind::ScrollDown, _) => self.scroll_wheel(WHEEL_STEP),
            (MouseEventKind::Down(MouseButton::Left), Some(click)) => {
                return self.handle_click(click, event.column);
            }
            (MouseEventKind::Down(MouseButton::Right), Some(Click::Message(index))) => {
                self.leave_search_field()?;
                self.mailbox.selected = Some(index);
                self.open_action_menu();
            }
            (MouseEventKind::Down(MouseButton::Right), Some(Click::MessageText)) => {
                self.open_action_menu();
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_click(&mut self, click: Click, column: u16) -> Result<()> {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        match click {
            Click::Key(key) => return self.handle_key(key),
            Click::Dismiss => {
                return self.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
            // Answers only count while there is a question.
            Click::Nothing | Click::MessageText | Click::Answer(_) => {}
            Click::InThread(id) => self.open_thread_message(id),
            Click::Message(index) => {
                self.leave_search_field()?;
                if self.mailbox.selected == Some(index) {
                    return self.open_selected_entry();
                }
                self.mailbox.selected = Some(index);
            }
            Click::Action(index) => {
                if let Some(menu) = self.action_menu.as_mut() {
                    menu.select(index);
                    return self.handle_action_menu_key(enter);
                }
            }
            Click::Folder(index) => {
                if let Some(picker) = self.folder_picker.as_mut() {
                    picker.selected = index;
                    let key = match picker.purpose {
                        FolderPurpose::Label(_) => KeyCode::Tab.into(),
                        _ => enter,
                    };
                    return self.handle_folder_picker_key(key);
                }
            }
            Click::Link(index) => {
                if let Some(picker) = self.link_picker.as_mut() {
                    // Not opened right away: its address is yet to be seen.
                    if picker.selected() == index {
                        return self.handle_link_picker_key(enter);
                    }
                    picker.select(index);
                }
            }
            Click::SaveFolder => {
                if let Some(dialog) = self.save_attachment.as_mut() {
                    dialog.focus = SaveAttachmentFocus::Folder;
                }
            }
            Click::SaveAttachment(index) => {
                if let Some(dialog) = self.save_attachment.as_mut() {
                    dialog.focus = SaveAttachmentFocus::List;
                    dialog.selected = index;
                }
            }
            Click::Field { .. }
            | Click::Suggestion(_)
            | Click::Security(_)
            | Click::Attachment(_)
            | Click::ComposeText
            | Click::Button(_) => return self.handle_compose_click(click, column),
        }
        Ok(())
    }

    fn handle_compose_click(&mut self, click: Click, column: u16) -> Result<()> {
        let Some(compose) = self.compose.as_mut() else {
            return Ok(());
        };
        if let Click::Suggestion(index) = click {
            compose.suggestions.selected = Some(index);
            compose.accept_suggestion();
            return Ok(());
        }
        compose.suggestions = Suggestions::default();
        match click {
            Click::Field { field, left, first } => {
                compose.set_focus(ComposeFocus::Field(field));
                compose
                    .field_state_mut(field)
                    .move_to_column(first, column.saturating_sub(left));
            }
            Click::Security(toggle) => {
                compose.set_focus(ComposeFocus::Security(toggle));
                compose.toggle_security(toggle);
            }
            Click::Attachment(index) => {
                compose.set_focus(ComposeFocus::Attachments);
                compose.attachment_selected = index;
            }
            Click::ComposeText => compose.set_focus(ComposeFocus::Body),
            Click::Button(button) => {
                compose.set_focus(ComposeFocus::Button(button));
                return self.activate_compose_button(button);
            }
            _ => {}
        }
        Ok(())
    }

    /// Scroll whatever is on top.
    fn scroll_wheel(&mut self, rows: isize) {
        if let Some(help) = self.help.as_mut() {
            help.scroll.by(rows);
        } else if let Some(piped) = self.piped_message.as_mut() {
            piped.scroll.by(rows);
        } else if let Some(picker) = self.link_picker.as_mut() {
            picker.move_by(rows.signum());
        } else if let Some(menu) = self.action_menu.as_mut() {
            let next = menu.selected().saturating_add_signed(rows.signum());
            menu.select(next);
        } else if let Some(picker) = self.folder_picker.as_mut() {
            picker.move_selection(rows.signum());
        } else if self.save_attachment.is_some()
            || self.message_prompt.is_some()
            || self.pending_shortcut.is_some()
        {
            // Short enough to be there as a whole.
        } else if let Some(compose) = self.compose.as_mut() {
            compose.scroll_body_lines(rows);
        } else if let Some(view) = self.message_view.as_mut() {
            view.info_line = None;
            view.scroll_by(rows as i16);
        } else {
            self.scroll_list(rows);
        }
    }

    /// Scroll the message list, with the selection staying where it is for as
    /// long as that can be seen.
    fn scroll_list(&mut self, rows: isize) {
        let height = self.list_height;
        let last_top = self.visible_message_count().saturating_sub(height);
        let top = self.mailbox.scroll_top.saturating_add_signed(rows);
        let top = top.min(last_top);
        self.mailbox.scroll_top = top;
        if height > 0
            && let Some(selected) = self.mailbox.selected
        {
            self.mailbox.selected = Some(selected.clamp(top, top + height - 1));
        }
    }

    /// Done typing a query, if one was being typed.
    ///
    /// Only `Enter` has all folders searched: that would replace the list, and
    /// what is about to happen is meant for the one on screen.
    fn leave_search_field(&mut self) -> Result<()> {
        let account = self.current_account_mut();
        if let Some(search) = account.search.as_mut().filter(|search| search.focused) {
            if let Some(results) = &account.results {
                search.input = TextFieldState::default();
                for ch in results.query.chars() {
                    search.input.insert(ch);
                }
                search.focused = false;
                return Ok(());
            }
            if search.scope == SearchScope::Everywhere {
                search.scope = SearchScope::Loaded;
            }
        }
        if self.search.as_ref().is_some_and(|search| search.focused) {
            self.handle_search_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))?;
        }
        Ok(())
    }

    fn handle_passphrase_key(&mut self, key: KeyEvent) {
        let Some(prompt) = self.passphrase.as_mut() else {
            return;
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => {
                let PassphrasePrompt { pending, input } =
                    self.passphrase.take().expect("checked above");
                pending.answer(Some(input));
            }
            KeyCode::Esc => {
                let prompt = self.passphrase.take().expect("checked above");
                prompt.pending.answer(None);
            }
            KeyCode::Char('c') if control => {
                let prompt = self.passphrase.take().expect("checked above");
                prompt.pending.answer(None);
            }
            KeyCode::Char('u') if control => prompt.input.clear(),
            KeyCode::Backspace => {
                prompt.input.pop();
            }
            KeyCode::Char(ch) if !control => prompt.input.push(ch),
            _ => {}
        }
    }

    /// Take the passphrase questions OpenPGP's workers ask.
    pub fn listen_for_passphrases(&mut self, queue: PassphraseQueue) {
        self.passphrase_queue = Some(queue);
    }

    pub(crate) fn passphrase_prompt(&self) -> Option<&PassphrasePrompt> {
        self.passphrase.as_ref()
    }

    fn process_pending_shortcut(&mut self, key: KeyEvent) -> Result<bool> {
        let Some(state) = self.pending_shortcut.as_ref() else {
            return Ok(false);
        };

        match key.code {
            KeyCode::Esc => {
                self.pending_shortcut = None;
                self.current_account_mut().mailbox.status_line =
                    Some("Shortcut cancelled.".to_string());
                Ok(true)
            }
            KeyCode::Char(ch) if !is_modified_char(&key) => {
                let action = state.action_for(ch);
                self.pending_shortcut = None;
                match action {
                    Some(ShortcutAction::SwitchMailbox(target)) => {
                        self.begin_navigation(NavigationTarget::Mailbox(target))?;
                    }
                    Some(ShortcutAction::SwitchAccount(index)) => {
                        self.begin_navigation(NavigationTarget::Account(index))?;
                    }
                    Some(ShortcutAction::PickFolder) => {
                        self.open_folder_picker(FolderPurpose::Open)
                    }
                    None => {
                        self.current_account_mut().mailbox.status_line =
                            Some(format!("Unknown go to target: {ch}"));
                    }
                }
                Ok(true)
            }
            _ => {
                self.pending_shortcut = None;
                Ok(true)
            }
        }
    }

    fn open_mailbox_menu(&mut self) {
        let archive = self.backend.archive_view();
        self.pending_shortcut = Some(ShortcutMenuState::mailbox_menu(archive));
        self.current_account_mut().mailbox.status_line =
            Some("Go to: press the highlighted key.".to_string());
    }

    /// The term that finds what has the same sender or list as the open or
    /// selected message.  Says why if there is none.
    fn term_in_common(&mut self, what: InCommon) -> Option<String> {
        let message = self.message_at_hand()?;
        match what {
            InCommon::Sender => Some(search_query::same_sender(&message)),
            InCommon::List => {
                let term = search_query::same_list(&message);
                if term.is_none() {
                    self.report("This message did not come through a mailing list.".to_string());
                }
                term
            }
        }
    }

    /// Add the sender or list of the selected message to the query being typed.
    fn narrow_search(&mut self, what: InCommon) {
        let Some(term) = self.term_in_common(what) else {
            return;
        };
        if let Some(search) = self.search.as_mut() {
            let query = search_query::narrowed(&search.input.value, &term);
            search.input = TextFieldState::default();
            search.input.insert_str(&query);
        }
        self.mailbox.status_line = None;
        self.rearrange();
    }

    /// Close the open message and search for what has the same sender or list,
    /// in place of any other search but in the same scope.
    fn show_only(&mut self, what: InCommon) -> Result<()> {
        let Some(message) = self.message_at_hand() else {
            return Ok(());
        };
        let Some(query) = self.term_in_common(what) else {
            return Ok(());
        };
        self.open_search();
        if let Some(search) = self.search.as_mut() {
            search.input = TextFieldState::default();
            search.input.insert_str(&query);
        }
        self.message_view = None;
        self.mailbox.status_line = None;
        // The results of a search in all folders are replaced, unless the user
        // decides against it.  The field keeps the focus then, as what is in it
        // is not what they are for.
        self.submit_search()?;
        if self.results.is_none() {
            self.rearrange_keeping(Some(message.id));
        }
        Ok(())
    }

    /// Pick the folder to move the open or selected message to.
    fn open_move_picker(&mut self) {
        if self.message_view.is_none() && self.mailbox.selected.is_none() {
            return;
        }
        if self.target_message().is_none() {
            self.explain_missing_target();
            return;
        }
        self.open_folder_picker(FolderPurpose::Move);
    }

    /// Pick the labels to add to the open or selected message, or to remove.
    fn open_label_picker(&mut self) {
        if self.message_view.is_none() && self.mailbox.selected.is_none() {
            return;
        }
        if !self.backend.has_labels() {
            self.report("This account has no labels.".to_string());
            return;
        }
        let Some(message) = self.target_message() else {
            self.explain_missing_target();
            return;
        };
        self.open_folder_picker(FolderPurpose::Label(message.id));
    }

    /// Put up the [`FolderPicker`] and ask the backend for the folders to go
    /// in it.
    fn open_folder_picker(&mut self, purpose: FolderPurpose) {
        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(backend.list_folders().map_err(|err| format!("{err:#}")));
        });
        let current = match purpose {
            FolderPurpose::Open => self.current_mailbox,
            FolderPurpose::Move => self.target_folder(),
            FolderPurpose::Label(_) => self.open_view(),
        };
        self.folder_picker = Some(FolderPicker::new(purpose, current, receiver));
        let what = match purpose {
            FolderPurpose::Open => "Go to folder",
            FolderPurpose::Move => "Move to folder",
            FolderPurpose::Label(_) => "Add or remove a label",
        };
        self.mailbox.status_line = Some(format!("{what}: type part of its name."));
    }

    fn handle_folder_picker_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(picker) = self.folder_picker.as_mut() else {
            return Ok(());
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);

        match key.code {
            KeyCode::Char('q') if control => self.request_quit(),
            KeyCode::Esc => {
                let is_for_labels = matches!(picker.purpose, FolderPurpose::Label(_));
                self.folder_picker = None;
                // Labels are added and removed one by one, so there is nothing
                // to cancel.
                self.mailbox.status_line =
                    (!is_for_labels).then(|| "Folder selection cancelled.".to_string());
            }
            KeyCode::Tab => {
                if let FolderPurpose::Label(message_id) = picker.purpose {
                    if let Some(label) = picker.chosen() {
                        self.toggle_label(message_id, label);
                    } else if let Some(name) = picker.new_label() {
                        self.create_label(message_id, name);
                    }
                }
            }
            KeyCode::Enter => match picker.chosen() {
                Some(target) => {
                    let purpose = picker.purpose;
                    self.folder_picker = None;
                    match purpose {
                        FolderPurpose::Open => {
                            self.begin_navigation(NavigationTarget::Mailbox(target))?;
                        }
                        FolderPurpose::Move => self.schedule_move(target),
                        FolderPurpose::Label(message_id) => self.toggle_label(message_id, target),
                    }
                }
                None if let FolderPurpose::Label(message_id) = picker.purpose
                    && let Some(name) = picker.new_label() =>
                {
                    self.folder_picker = None;
                    self.create_label(message_id, name);
                }
                None if picker.folders.is_some() => {
                    let what = match picker.purpose {
                        FolderPurpose::Label(_) => "label",
                        _ => "folder",
                    };
                    self.mailbox.status_line = Some(format!("No {what} matches."));
                }
                None => {}
            },
            KeyCode::Up => picker.move_selection(-1),
            KeyCode::Down => picker.move_selection(1),
            KeyCode::Char('p') if control => picker.move_selection(-1),
            KeyCode::Char('n') if control => picker.move_selection(1),
            KeyCode::PageUp => picker.move_selection(-PICKER_PAGE),
            KeyCode::PageDown => picker.move_selection(PICKER_PAGE),
            KeyCode::Left => {
                picker.query.move_left();
            }
            KeyCode::Right => {
                picker.query.move_right();
            }
            KeyCode::Home => {
                picker.query.move_home();
            }
            KeyCode::End => {
                picker.query.move_end();
            }
            KeyCode::Backspace => {
                picker.query.backspace();
                picker.refilter();
            }
            KeyCode::Delete => {
                picker.query.delete();
                picker.refilter();
            }
            KeyCode::Char('u') if control => {
                picker.query = TextFieldState::default();
                picker.refilter();
            }
            KeyCode::Char(ch) if !control => {
                picker.query.insert(ch);
                picker.refilter();
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn folder_picker(&self) -> Option<&FolderPicker> {
        self.folder_picker.as_ref()
    }

    /// The labels of the message that some are being picked for.
    ///
    /// The messages in a folder are not labelled with it, so that one is added
    /// here, unless the message is about to lose it.
    pub(crate) fn picker_labels(&self) -> Vec<String> {
        let Some(FolderPurpose::Label(id)) = self.folder_picker.as_ref().map(|it| it.purpose)
        else {
            return Vec::new();
        };
        let mut messages = self.mailbox.messages.iter();
        let Some(message) = messages.find(|message| message.id == id) else {
            return Vec::new();
        };
        let open = self.open_view();
        let mut labels = message.labels.clone();
        if matches!(open, MailboxKind::Folder(_)) {
            labels.retain(|label| label != open.title());
            if !self.is_scheduled(id, ActionType::RemoveLabel(open)) {
                labels.push(open.title().to_string());
            }
        }
        labels
    }

    fn is_scheduled(&self, id: MessageId, action_type: ActionType) -> bool {
        let mut actions = self.scheduled_actions.iter();
        actions.any(|action| action.message_id == id && action.action_type == action_type)
    }

    fn open_help(&mut self) {
        let topic = match self.active_view() {
            ActiveView::Mailbox => HelpTopic::MessageList,
            ActiveView::Message => HelpTopic::MessageView,
            ActiveView::Compose => HelpTopic::Compose,
        };
        self.help = Some(HelpScreen::new(topic));
    }

    pub(crate) fn action_menu(&self) -> Option<&ActionMenu> {
        self.action_menu.as_ref()
    }

    /// Open the menu of what can be done with the open or selected message.
    fn open_action_menu(&mut self) {
        let items = self.message_actions();
        if items.is_empty() {
            self.mailbox.status_line = Some(if self.mailbox.selected.is_some() {
                "Message is still loading.".to_string()
            } else {
                "No message selected.".to_string()
            });
            return;
        }
        self.action_menu = Some(ActionMenu::new(items));
    }

    /// Everything there is to do with the open or selected message, as things
    /// stand.
    fn message_actions(&self) -> Vec<ActionItem> {
        let Some(message) = self.message_to_read() else {
            return Vec::new();
        };
        let view = self.message_view.as_ref();
        let is_listed = view.is_none_or(|view| view.message_index.is_some());
        let status = message.status;
        let scheduled = self
            .scheduled_actions
            .iter()
            .any(|action| action.message_id == message.id);
        let back = "Move back to the Inbox";

        let mut items = Vec::new();
        let mut add = |key: KeyCode, label| items.push(ActionItem::new(key, label));
        if view.is_none() {
            add(
                KeyCode::Enter,
                if message.draft { "Edit draft" } else { "Open" },
            );
        }
        add(KeyCode::Char('r'), "Reply");
        add(KeyCode::Char('a'), "Reply to all");
        add(KeyCode::Char('f'), "Forward");

        if is_listed {
            add(
                KeyCode::Char('s'),
                if message.starred { "Unstar" } else { "Star" },
            );
            if message.important {
                add(KeyCode::Char('-'), "Mark as not important");
            } else {
                add(KeyCode::Char('+'), "Mark as important");
            }
        }
        if view.is_none()
            && self.threads.enabled
            && self.search_query().is_none()
            && let Some(index) = self.real_selected_index()
            && self.thread_of(index).len() > 1
        {
            let folded = self.is_thread_folded(index);
            if folded {
                add(KeyCode::Char(';'), "Unfold the thread");
            } else {
                add(KeyCode::Char(':'), "Fold the thread");
            }
        }
        if view.is_none() {
            let label = match status {
                _ if scheduled => "Take back what is scheduled",
                MessageStatus::New => "Mark as read",
                MessageStatus::Read => "Mark as unread",
                _ => back,
            };
            add(KeyCode::Char('u'), label);
        }

        if is_listed {
            // What is scheduled already does not need to be offered.
            let folder = self.folder_of(message.id);
            let coming_back = status == MessageStatus::PendingInbox;
            match folder {
                MailboxKind::Archive if coming_back => {}
                MailboxKind::Archive => add(KeyCode::Char('y'), back),
                _ if status == MessageStatus::Archived => {}
                _ => add(KeyCode::Char('y'), "Archive"),
            }
            match folder {
                MailboxKind::Trash if coming_back => {}
                MailboxKind::Trash => add(KeyCode::Char('d'), back),
                _ if status == MessageStatus::Deleted => {}
                _ => add(KeyCode::Char('d'), "Delete"),
            }
            match folder {
                MailboxKind::Spam if coming_back => {}
                MailboxKind::Spam => add(KeyCode::Char('!'), "Not spam"),
                _ if status == MessageStatus::Spam => add(KeyCode::Char('!'), "Not spam"),
                _ => add(KeyCode::Char('!'), "Move to Spam"),
            }
            add(KeyCode::Char('m'), "Move to a folder...");
            if self.backend.has_labels() {
                add(KeyCode::Char('l'), "Add or remove labels...");
            }
        }
        let may_have_html = view.is_none_or(|view| {
            let mut parts = view.content.body_parts();
            parts.any(|part| mime_type_matches(part, "text/html"))
        });
        if may_have_html {
            add(KeyCode::Char('o'), "View in the browser");
        }
        if self.backend.has_web_interface() {
            add(KeyCode::Char('O'), "Open in the web interface");
        }
        add(KeyCode::Char('|'), "Pipe to a command...");
        let thread = self.shown_thread();
        if self.threads.enabled && thread.len() > 1 {
            let is_scheduled = |index: &usize| {
                let id = self.mailbox.messages[*index].id;
                self.scheduled_actions
                    .iter()
                    .any(|action| action.message_id == id)
            };
            let is_unread =
                |index: &usize| self.mailbox.messages[*index].status == MessageStatus::New;
            let archive = match self.is_thread_in(&thread, MailboxKind::Archive) {
                true => "Move the thread back to the Inbox",
                false => "Archive the thread",
            };
            let delete = match self.is_thread_in(&thread, MailboxKind::Trash) {
                true => "Move the thread back to the Inbox",
                false => "Delete the thread",
            };
            let undo = if thread.iter().any(is_scheduled) {
                "Take back what is scheduled for the thread"
            } else if thread.iter().any(is_unread) {
                "Mark the thread as read"
            } else {
                "Mark the thread as unread"
            };
            items.push(ActionItem::control('y', archive));
            items.push(ActionItem::control('d', delete));
            items.push(ActionItem::control('u', undo));
        }
        let mut add = |key: KeyCode, label| items.push(ActionItem::new(key, label));
        if !self.scheduled_actions.is_empty() {
            add(KeyCode::Char('$'), "Commit everything scheduled");
        }

        if let Some(view) = view {
            if !view.links.is_empty() {
                add(KeyCode::Char('L'), "Open or copy a link...");
            }
            if !view.content.attachments.is_empty() {
                add(KeyCode::Char('S'), "Save or open attachments...");
            }
            if view.unsubscribe.is_some() {
                add(KeyCode::Char('U'), "Unsubscribe...");
            }
            add(
                KeyCode::Char('h'),
                if view.all_headers {
                    "Show the usual headers"
                } else {
                    "Show all headers"
                },
            );
            add(
                KeyCode::Char('u'),
                if view.unformatted {
                    "Show formatted text"
                } else {
                    "Show raw HTML"
                },
            );
            if view.next_part().is_some() {
                add(KeyCode::Char('v'), "Show the next part alone");
            } else if view.only_part.is_some() {
                add(KeyCode::Char('v'), "Show the message as usual");
            }
            if self.message_beside(view, 1).is_some() {
                add(KeyCode::Char('j'), "Next message");
            }
            if self.message_beside(view, -1).is_some() {
                add(KeyCode::Char('k'), "Previous message");
            }
            if self.beside_in_thread(1).is_some() {
                add(KeyCode::Char('n'), "Next in thread");
            }
            if self.beside_in_thread(-1).is_some() {
                add(KeyCode::Char('p'), "Previous in thread");
            }
            add(KeyCode::Char('q'), "Close");
        }

        // Without a key, these are quickest to get to at the end, by going up.
        if view.is_some() {
            items.push(ActionItem::without_key(
                MenuCommand::ShowSender,
                "Show only this sender",
            ));
            if message.list_id.is_some() {
                items.push(ActionItem::without_key(
                    MenuCommand::ShowList,
                    "Show only this mailing list",
                ));
            }
        }
        if may_have_html {
            items.push(ActionItem::without_key(
                MenuCommand::LoadRemoteContent,
                "View with remote content...",
            ));
        }
        if view.is_some() {
            items.push(ActionItem::without_key(
                MenuCommand::CopyAsMarkdown,
                "Copy as Markdown",
            ));
        }
        items.push(ActionItem::without_key(
            MenuCommand::SaveMessage,
            "Save as an .eml file...",
        ));
        items
    }

    fn handle_action_menu_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(menu) = self.action_menu.as_mut() else {
            return Ok(());
        };
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.action_menu = None;
            self.request_quit();
            return Ok(());
        }
        // A key does what it says in the menu before it does anything else.
        let is_control = key.modifiers == KeyModifiers::CONTROL;
        if (is_control || !is_modified_char(&key))
            && let Some(item) = menu.chosen(&key)
        {
            let trigger = item.trigger();
            self.action_menu = None;
            match trigger {
                Trigger::Key(key) => return self.handle_key(key),
                Trigger::Command(MenuCommand::CopyAsMarkdown) => self.copy_as_markdown(),
                Trigger::Command(MenuCommand::LoadRemoteContent) => {
                    self.ask_to_load_remote_content()
                }
                Trigger::Command(MenuCommand::SaveMessage) => self.ask_where_to_save_message(),
                Trigger::Command(MenuCommand::ShowSender) => {
                    return self.show_only(InCommon::Sender);
                }
                Trigger::Command(MenuCommand::ShowList) => {
                    return self.show_only(InCommon::List);
                }
            }
            return Ok(());
        }
        if is_modified_char(&key) {
            return Ok(());
        }
        match key.code {
            KeyCode::Up => menu.move_by(-1),
            KeyCode::Down => menu.move_by(1),
            KeyCode::Home | KeyCode::PageUp => menu.select(0),
            KeyCode::End | KeyCode::PageDown => menu.select(usize::MAX),
            KeyCode::Esc | KeyCode::Char('.' | 'q') => self.action_menu = None,
            _ => {}
        }
        Ok(())
    }

    fn handle_help_key(&mut self, key: KeyEvent) {
        let Some(help) = self.help.as_mut() else {
            return;
        };
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            // Closed first, so that the question it may lead to can be seen.
            self.help = None;
            self.request_quit();
            return;
        }
        if is_modified_char(&key) {
            return;
        }

        if help.scroll.handle_key(&key) {
            return;
        }
        if let KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | '?') | KeyCode::F(1) = key.code {
            self.help = None;
        }
    }

    pub(crate) fn help_screen(&self) -> Option<&HelpScreen> {
        self.help.as_ref()
    }

    pub(crate) fn help_screen_mut(&mut self) -> Option<&mut HelpScreen> {
        self.help.as_mut()
    }

    fn open_account_menu(&mut self) {
        let items: Vec<ShortcutItem> = self
            .accounts
            .iter()
            .enumerate()
            .zip(ACCOUNT_SHORTCUT_KEYS.iter())
            .map(|((idx, account), key)| {
                let mut description = account.name.clone();
                if idx == self.active_account {
                    description.push_str(" (current)");
                }
                ShortcutItem::account(*key, description, idx)
            })
            .collect();

        if items.is_empty() {
            self.current_account_mut().mailbox.status_line =
                Some("No accounts configured.".to_string());
            return;
        }

        if self.accounts.len() > ACCOUNT_SHORTCUT_KEYS.len() {
            self.current_account_mut().mailbox.status_line = Some(format!(
                "Showing first {} accounts. Press highlighted key.",
                ACCOUNT_SHORTCUT_KEYS.len()
            ));
        } else {
            self.current_account_mut().mailbox.status_line =
                Some("Switch account: press the highlighted key.".to_string());
        }

        self.pending_shortcut = Some(ShortcutMenuState::account_menu(items));
    }

    fn process_pending_navigation(&mut self, key: KeyEvent) -> Result<bool> {
        let Some(pending) = self.pending_navigation else {
            return Ok(false);
        };

        if self.scheduled_actions.is_empty() {
            self.pending_navigation = None;
            self.execute_navigation(pending.target)?;
            return Ok(true);
        }

        match key.code {
            KeyCode::Esc => {
                self.pending_navigation = None;
                self.mailbox.status_line = Some("Switch cancelled.".to_string());
                Ok(true)
            }
            KeyCode::Char('y' | 'Y') if !is_modified_char(&key) => {
                let queued = self.scheduled_actions.len();
                self.pending_navigation = None;
                if !self.commit_scheduled(|_| true) {
                    return Ok(true);
                }
                self.execute_navigation(pending.target)?;
                if queued > 0 {
                    let outcome = self.navigation_outcome(pending.target);
                    self.mailbox.status_line = Some(format!("Queued {queued} actions; {outcome}."));
                }
                Ok(true)
            }
            KeyCode::Char('n' | 'N') if !is_modified_char(&key) => {
                let target = pending.target;
                let discarded = self.discard_scheduled_actions(target)?;
                self.pending_navigation = None;
                self.execute_navigation(target)?;
                if discarded > 0 {
                    let outcome = self.navigation_outcome(target);
                    self.mailbox.status_line = Some(format!(
                        "Discarded {discarded} scheduled actions; {outcome}."
                    ));
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    /// What to say once `target` is on screen.
    fn navigation_outcome(&self, target: NavigationTarget) -> String {
        match target {
            NavigationTarget::Mailbox(kind) => format!("opened {kind}"),
            NavigationTarget::Account(_) => format!("switched to {}", self.name),
            NavigationTarget::Refresh => "refreshing".to_string(),
            NavigationTarget::SearchResults => "searching all folders".to_string(),
            NavigationTarget::FilteredFolder | NavigationTarget::WholeFolder => {
                format!("back in {}", self.current_mailbox)
            }
        }
    }

    fn begin_navigation(&mut self, target: NavigationTarget) -> Result<()> {
        if self.scheduled_actions.is_empty() {
            return self.execute_navigation(target);
        }

        self.pending_navigation = Some(PendingNavigation { target });
        // It may still say which keys the menu before this one takes.
        self.mailbox.status_line = None;
        Ok(())
    }

    fn execute_navigation(&mut self, target: NavigationTarget) -> Result<()> {
        match target {
            NavigationTarget::Mailbox(kind) => self.switch_mailbox(kind),
            NavigationTarget::Account(index) => self.switch_account(index),
            NavigationTarget::Refresh => self.refresh_mailbox(),
            NavigationTarget::SearchResults => {
                self.begin_search_everywhere(None);
                Ok(())
            }
            NavigationTarget::FilteredFolder => {
                self.leave_results();
                if let Some(search) = self.search.as_mut() {
                    search.scope = SearchScope::Loaded;
                }
                self.rearrange();
                Ok(())
            }
            NavigationTarget::WholeFolder => {
                self.close_search();
                Ok(())
            }
        }
    }

    /// Run `f` with `index` as the active account, restoring it afterwards.
    ///
    /// The mailbox helpers all reach their state through `Deref`, which resolves
    /// to whichever account is active.  Pointing that at a background account
    /// for the duration of an update reuses them as they are, rather than
    /// growing an index-taking twin of each one that could drift.
    fn with_account<T>(&mut self, index: usize, f: impl FnOnce(&mut Self) -> T) -> T {
        let previous = self.active_account;
        self.active_account = index;
        let result = f(self);
        self.active_account = previous;
        result
    }

    fn begin_mailbox_load(&mut self, target: MailboxKind, status: Option<String>) -> Result<()> {
        self.begin_mailbox_load_for(self.active_account, target, status)
    }

    /// Start loading `target` for the account at `index` on a worker thread.
    fn begin_mailbox_load_for(
        &mut self,
        index: usize,
        target: MailboxKind,
        status: Option<String>,
    ) -> Result<()> {
        let backend = Arc::clone(&self.accounts[index].backend);
        let status_for_finish = status.clone();
        let (sender, receiver) = std::sync::mpsc::channel();

        thread::spawn(move || match backend.load_mailbox(target) {
            Ok((mut snapshot, events)) => {
                snapshot.messages.sort_by_key(|msg| msg.seq);
                let total = snapshot.total;
                if sender.send(MailboxLoadUpdate::Started { total }).is_err() {
                    return;
                }
                if !snapshot.messages.is_empty()
                    && sender
                        .send(MailboxLoadUpdate::Batch(snapshot.messages))
                        .is_err()
                {
                    return;
                }
                let _ = sender.send(MailboxLoadUpdate::Finished {
                    events,
                    status: status_for_finish,
                });
            }
            Err(err) => {
                // `{:#}` rather than `{}`: the causes are where a failed login
                // says what the server made of the credentials, and dropping
                // them leaves the status line with only "connecting to ...".
                let _ = sender.send(MailboxLoadUpdate::Failed(format!("{err:#}")));
            }
        });

        {
            let account = &mut self.accounts[index];
            account.mailbox_loader = Some(MailboxLoaderState { receiver });
            account.mailbox_load_progress = Some(CommitProgress {
                total: PROGRESS_SEGMENTS,
                completed: 0,
            });
            // An account the backend has already answered for is connected, so
            // this is a folder being opened rather than a session being built.
            let phase = if account.connected {
                LoadPhase::Opening
            } else {
                LoadPhase::Connecting
            };
            account.loading = Some(LoadingState::in_phase(phase));
            // A body still arriving for the mailbox we are leaving is of no use.
            account.message_loader = None;
            account.message_view = None;
            account.open_thread = OpenThread::default();
            account.search = None;
            if account.current_mailbox != target {
                account.mailbox.fold_all = self.threads.folded;
                account.mailbox.fold_exceptions.clear();
            }
            account.current_mailbox = target;
            account.results = None;
            account.mailbox_generation += 1;
            account.mailbox.generation = account.mailbox_generation;
            account.mailbox.messages.clear();
            account.mailbox.rows = None;
            account.mailbox.threads.clear();
            account.mailbox.selected = None;
            account.reselect = None;
            account.mailbox.scroll_top = 0;
            account.mailbox.event_count = 0;
            let (_tx, placeholder_rx) = std::sync::mpsc::channel();
            account.mailbox.events = placeholder_rx;
            account.mailbox.status_line = Some(format!("Loading {target}..."));
        }

        Ok(())
    }

    fn switch_mailbox(&mut self, target: MailboxKind) -> Result<()> {
        if target == self.current_mailbox {
            let was_elsewhere = self.results.is_some();
            if was_elsewhere {
                self.close_search();
            }
            if self.mailbox_load_failed() {
                return self.refresh_mailbox();
            }
            self.mailbox.status_line = Some(match was_elsewhere {
                true => format!("Back in {target}."),
                false => format!("Already viewing {target}."),
            });
            return Ok(());
        }

        self.begin_mailbox_load(target, Some(format!("Opened {target}.")))
    }

    fn mailbox_load_failed(&self) -> bool {
        self.loading
            .as_ref()
            .is_some_and(|loading| matches!(loading.phase, LoadPhase::Failed(_)))
    }

    /// Load the open mailbox again, whether or not it loaded the last time, or
    /// search again if that is what the list shows.
    fn refresh_mailbox(&mut self) -> Result<()> {
        if let Some(results) = &self.results {
            if !matches!(results.progress, ResultsProgress::Running { .. }) {
                self.begin_search_everywhere(self.selected_message_id());
            }
            return Ok(());
        }
        // It is being loaded as it is.
        if self.mailbox_loader.is_some() {
            return Ok(());
        }
        self.reload_current_mailbox()
    }

    fn reload_current_mailbox(&mut self) -> Result<()> {
        let target = self.current_mailbox;
        let selected = self.selected_message_id();
        self.begin_mailbox_load(target, None)?;
        self.current_account_mut().reselect = selected;
        Ok(())
    }

    fn switch_account(&mut self, index: usize) -> Result<()> {
        if index >= self.accounts.len() {
            self.mailbox.status_line = Some("Unknown account.".to_string());
            return Ok(());
        }

        if index == self.active_account {
            let name = self.accounts[index].name.clone();
            self.mailbox.status_line = Some(format!("Already viewing {name}."));
            return Ok(());
        }

        self.active_account = index;
        self.normalize_scroll();
        self.sync_message_view_state();
        let name = self.name.clone();
        let mailbox = self.current_mailbox;
        let listing = self.listing();
        self.mailbox.status_line = Some(format!("Switched to {name} ({listing})."));

        // An account whose startup load failed would otherwise stay empty for
        // the rest of the session; arriving on it is the natural cue to retry.
        if !self.loaded && self.mailbox_loader.is_none() {
            self.begin_mailbox_load(mailbox, None)?;
        }

        Ok(())
    }

    fn discard_scheduled_actions(&mut self, target: NavigationTarget) -> Result<usize> {
        let count = self.scheduled_actions.len();
        if count == 0 {
            return Ok(0);
        }

        let actions = std::mem::take(&mut self.scheduled_actions);
        if target.keeps_folder() || self.results.is_some() {
            for action in actions {
                let mut messages = self.mailbox.messages.iter_mut();
                if let Some(message) = messages.find(|it| it.id == action.message_id) {
                    message.status = action.original_status.unwrap_or(MessageStatus::Read);
                }
            }
        } else {
            self.reload_current_mailbox()?;
        }
        Ok(count)
    }

    pub(crate) fn shortcut_menu(&self) -> Option<&ShortcutMenu> {
        self.pending_shortcut.as_ref().map(|state| state.menu())
    }

    fn remove_message_from_mailbox(&mut self, id: MessageId) -> bool {
        let position = {
            let mailbox = self.mailbox_mut();
            match mailbox.messages.iter().position(|msg| msg.id == id) {
                Some(pos) => pos,
                None => return false,
            }
        };

        // Read before the list shifts: with a search open or with threads, the
        // selection is a row and is rebuilt around this id below.
        let selected_id = self.selected_message_id();
        let by_row = self.mailbox.rows.is_some();

        let removed_id;
        {
            let mailbox = self.mailbox_mut();
            let removed = mailbox.messages.remove(position);
            removed_id = removed.id;
            resequence_messages(&mut mailbox.messages);

            if !by_row && let Some(selected) = mailbox.selected {
                if mailbox.messages.is_empty() {
                    mailbox.selected = None;
                } else if selected >= mailbox.messages.len() {
                    mailbox.selected = Some(mailbox.messages.len() - 1);
                } else if position <= selected && selected > 0 {
                    mailbox.selected = Some(selected.saturating_sub(1));
                }
            }
        }

        let should_close = self
            .current_account()
            .message_view
            .as_ref()
            .map(|view| view.message_id == removed_id)
            .unwrap_or(false);
        if should_close {
            self.set_message_view(None);
        }

        if by_row {
            self.rearrange_keeping(selected_id);
        } else {
            self.rearrange();
        }
        self.normalize_scroll();
        true
    }

    /// Fire the delayed mark-as-read action when the timer expires.
    fn check_read_timer(&mut self) {
        let deadline = match self.message_view.as_ref().and_then(|v| v.read_at) {
            Some(d) => d,
            None => return,
        };
        if Instant::now() < deadline {
            return;
        }

        let view = self.message_view.as_mut().unwrap();
        view.read_at = None;
        let message_id = view.message_id;
        view.message.status = MessageStatus::Read;

        if let Some(slot) = self.target_message_mut() {
            slot.status = MessageStatus::Read;
        }

        let action = Action::new(ActionType::MarkAsRead, message_id);
        self.show_in_folder(&action);
        let _ = self.submit_immediate_actions(vec![action]);
    }

    /// Drain backend event channels and merge them into local state.
    pub fn poll_backend_events(&mut self) {
        if self.passphrase.is_none()
            && let Some(pending) = self
                .passphrase_queue
                .as_ref()
                .and_then(PassphraseQueue::next_pending)
        {
            self.passphrase = Some(PassphrasePrompt {
                pending,
                input: Zeroizing::new(String::new()),
            });
        }
        self.check_read_timer();
        if let Some(picker) = self.folder_picker.as_mut() {
            picker.poll();
        }
        self.poll_mailbox_loader();
        self.poll_message_loader();
        self.poll_thread_lookup();
        // Every account's batches, not just the visible one's: a commit made
        // right before switching accounts settles in the account it was made
        // in, instead of waiting for the user to come back to it.
        for index in 0..self.accounts.len() {
            self.with_account(index, Self::poll_server_search);
            self.with_account(index, Self::poll_search_everywhere);
            self.with_account(index, |app| app.poll_commit_updates());
            let is_shown = index == self.active_account;
            self.with_account(index, |app| app.poll_label_creation(is_shown));
        }
        self.poll_save_attachment_operation();
        self.poll_outgoing_operation();
        self.poll_unsubscribe_operation();
        self.poll_web_lookup();
        self.poll_saved_message();
        self.poll_piped_message();
        self.poll_browser_page();
        self.poll_copying();

        // Every account, not just the visible one -- for the same reason
        // `poll_mailbox_loader` does it: a background account has to stay
        // current so that switching to it lands on a ready mailbox.  The
        // channel is the other half of that.  Its backend goes on watching the
        // server whether or not anyone is looking, and an account nobody drains
        // is an `mpsc` queue with nothing at the far end of it: every event it
        // ever produced is still in there, and the process grows by the size of
        // the mail it was told about until it is restarted.
        for index in 0..self.accounts.len() {
            self.with_account(index, |app| app.drain_backend_events());
        }

        let mut failures = std::mem::take(&mut self.failures);
        failures.retain(|failure| self.is_current(failure));
        self.failures = failures;
    }

    /// Run `f` with the open folder as the list, in case that shows the results
    /// of a search instead.
    fn with_folder<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let Some(mut results) = self.results.take() else {
            return f(self);
        };
        std::mem::swap(&mut self.mailbox, &mut results.folder);
        let search = self.search.take();
        let view = self.message_view.take();
        let thread = std::mem::take(&mut self.open_thread);
        let answer = f(self);
        self.open_thread = thread;
        self.message_view = view;
        self.search = search;
        std::mem::swap(&mut self.mailbox, &mut results.folder);
        self.results = Some(results);
        answer
    }

    /// Merge the events waiting for the account currently selected.
    ///
    /// They are about the open folder.  The results of a search are what the
    /// server found at the time, and only take over how messages are marked.
    fn drain_backend_events(&mut self) {
        let Some(results) = &self.results else {
            self.merge_backend_events();
            return;
        };
        let had_trouble = results.folder.sync_trouble;
        let (changed, trouble) = self.with_folder(|app| {
            let changed = app.merge_backend_events();
            let has_changed = app.mailbox.sync_trouble != had_trouble;
            let status = app.mailbox.status_line.clone().filter(|_| has_changed);
            (changed, status)
        });
        if trouble.is_some() {
            self.mailbox.status_line = trouble;
        }
        if changed.is_empty() {
            return;
        }
        for message in &mut self.mailbox.messages {
            if let Some(update) = changed.iter().find(|it| is_same_message(it, message)) {
                copy_flags(update, message);
            }
        }
        self.sync_message_view_state();
    }

    /// Merge the events waiting for the open folder, which is the list, and
    /// answer with the messages whose flags have changed.
    ///
    /// Written against the active account throughout -- `mailbox_mut`,
    /// `message_view`, the search filter -- so `with_account` is what aims it
    /// at a background one.
    fn merge_backend_events(&mut self) -> Vec<Message> {
        let mut changed = Vec::new();
        let mut refresh = false;
        // Where each message is.  There can be thousands of them at once, too
        // many to look through the list for every one.
        let mut positions: Option<HashMap<MessageId, usize>> = None;
        let current_id = self
            .current_account()
            .message_view
            .as_ref()
            .filter(|view| view.message_index.is_some())
            .map(|view| view.message_id);

        loop {
            let event = {
                let mailbox = self.mailbox_mut();
                mailbox.events.try_recv()
            };

            match event {
                Ok(BackendEvent::NewMessage(message)) => {
                    let mailbox = self.mailbox_mut();
                    mailbox.event_count += 1;
                    let index = if message.seq == 0 {
                        mailbox.messages.len()
                    } else {
                        message.seq.saturating_sub(1) as usize
                    };
                    let positions = positions.get_or_insert_with(|| {
                        let messages = mailbox.messages.iter().enumerate();
                        messages
                            .map(|(index, message)| (message.id, index))
                            .collect()
                    });
                    if let Some(known) = positions.get(&message.id) {
                        // Announced again: one row per message.
                        merge_backend_update(&mut mailbox.messages[*known], message);
                    } else if index >= mailbox.messages.len()
                        || !mailbox.messages[index].is_placeholder()
                    {
                        // The backend's numbering no longer matches the list --
                        // a commit renumbered it locally, or the backend missed
                        // a removal.  Writing into the slot would make the
                        // message shown there vanish, and a slot past the end
                        // would be reached through placeholders for messages
                        // the list has already let go of, which nothing would
                        // ever fill.  So the newcomer goes to the end, where
                        // new mail belongs.
                        positions.insert(message.id, mailbox.messages.len());
                        mailbox.messages.push(message);
                        resequence_messages(&mut mailbox.messages);
                    } else {
                        positions.insert(message.id, index);
                        mailbox.messages[index] = message;
                    }
                    refresh = true;
                }
                Ok(BackendEvent::MessageFlagsChanged(message)) => {
                    let mailbox = self.mailbox_mut();
                    if let Some(existing) =
                        mailbox.messages.iter_mut().find(|msg| msg.id == message.id)
                    {
                        merge_backend_update(existing, message);
                        changed.push(existing.clone());
                        mailbox.event_count += 1;
                        refresh = true;
                    }
                }
                Ok(BackendEvent::MessageDeleted(id)) => {
                    positions = None;
                    if self.remove_message_from_mailbox(id) {
                        let mailbox = self.mailbox_mut();
                        mailbox.event_count += 1;
                        refresh = true;
                    }
                }
                Ok(BackendEvent::SyncTrouble(message)) => {
                    let mailbox = self.mailbox_mut();
                    mailbox.sync_trouble = true;
                    mailbox.status_line = Some(message);
                }
                Ok(BackendEvent::CacheTrouble(message)) => {
                    self.mailbox_mut().status_line = Some(message);
                }
                Ok(BackendEvent::SyncRecovered) => {
                    let mailbox = self.mailbox_mut();
                    if mailbox.sync_trouble {
                        mailbox.sync_trouble = false;
                        mailbox.status_line = Some("Syncing again.".to_string());
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }

        if refresh {
            self.update_selection_after_refresh(current_id);
        }

        // Update backfill read-progress: if placeholders remain, keep the
        // indicator alive; otherwise clear it once the mailbox is fully loaded.
        if self.mailbox_load_progress.is_some() {
            let total = self.mailbox.messages.len();
            let loaded = loaded_message_count(&self.mailbox.messages);
            if loaded >= total {
                self.mailbox_load_progress = None;
            } else if let Some(progress) = self.mailbox_load_progress.as_mut() {
                progress.total = total;
                progress.completed = loaded;
            }
        }
        changed
    }

    /// Drain loader updates for every account, not just the visible one.
    ///
    /// All accounts load at once on startup, and the ones in the background have
    /// to finish on their own so that switching to them lands on a ready mailbox.
    fn poll_mailbox_loader(&mut self) {
        for index in 0..self.accounts.len() {
            if self.accounts[index].mailbox_loader.is_none() {
                continue;
            }
            self.with_account(index, |app| {
                app.with_folder(Self::poll_active_mailbox_loader)
            });
        }
    }

    fn poll_active_mailbox_loader(&mut self) {
        loop {
            let update = {
                let Some(loader) = self.mailbox_loader.as_mut() else {
                    return;
                };
                match loader.receiver.try_recv() {
                    Ok(update) => Some(update),
                    Err(TryRecvError::Empty) => return,
                    Err(TryRecvError::Disconnected) => {
                        self.mailbox_loader = None;
                        self.mailbox_load_progress = None;
                        // The worker died without reporting; say so in the
                        // overlay too, or an empty list is all that is left.
                        if let Some(loading) = self.loading.as_mut() {
                            loading.phase =
                                LoadPhase::Failed("the loader stopped unexpectedly".to_string());
                        }
                        self.mailbox
                            .status_line
                            .get_or_insert_with(|| "Mailbox load interrupted.".to_string());
                        return;
                    }
                }
            };

            if let Some(update) = update {
                self.apply_mailbox_loader_update(update);
            }
        }
    }

    fn apply_mailbox_loader_update(&mut self, update: MailboxLoadUpdate) {
        match update {
            MailboxLoadUpdate::Started { total } => {
                let current = self.current_mailbox;
                // The backend got far enough to answer, so there is a session
                // from here on and the next folder change is not a reconnect.
                self.connected = true;
                self.mailbox.messages.clear();
                self.mailbox.rows = None;
                if total > 0 {
                    ensure_placeholder_capacity(&mut self.mailbox.messages, total);
                    self.mailbox.selected = Some(total.saturating_sub(1));
                } else {
                    self.mailbox.selected = None;
                }
                self.normalize_scroll();

                let completed = loaded_message_count(&self.mailbox.messages);
                let progress = self
                    .mailbox_load_progress
                    .get_or_insert(CommitProgress { total, completed });
                progress.total = total;
                progress.completed = completed;
                if let Some(loading) = self.loading.as_mut() {
                    loading.phase = LoadPhase::Receiving {
                        loaded: completed,
                        total,
                    };
                }
                self.mailbox.status_line =
                    Some(format!("Loading {current}: {completed}/{total} messages"));
            }
            MailboxLoadUpdate::Batch(messages) => {
                let current = self.current_mailbox;
                for message in messages {
                    if message.seq == 0 {
                        continue;
                    }
                    let index = message.seq.saturating_sub(1) as usize;
                    ensure_placeholder_capacity(&mut self.mailbox.messages, index + 1);
                    self.mailbox.messages[index] = message;
                }

                let total_len = self.mailbox.messages.len();
                let completed = loaded_message_count(&self.mailbox.messages);

                if let Some(progress) = self.mailbox_load_progress.as_mut() {
                    if progress.total < total_len {
                        progress.total = total_len;
                    }
                    progress.completed = completed;
                }
                if let Some(loading) = self.loading.as_mut() {
                    loading.phase = LoadPhase::Receiving {
                        loaded: completed,
                        total: total_len,
                    };
                }

                // A search opened while the list fills in keeps its own
                // selection; the filter below is rebuilt around it.
                if self.search.is_none()
                    && let Some(last_loaded) = last_loaded_index(&self.mailbox.messages)
                {
                    self.select_message_at(last_loaded);
                }

                if let Some(progress) = self.mailbox_load_progress.as_ref()
                    && progress.total > 0
                {
                    self.mailbox.status_line = Some(format!(
                        "Loading {current}: {}/{} messages",
                        completed, progress.total
                    ));
                }
            }
            MailboxLoadUpdate::Finished { events, status } => {
                self.mailbox.events = events;
                self.mailbox_loader = None;
                self.loading = None;
                self.loaded = true;
                let loaded = loaded_message_count(&self.mailbox.messages);
                let total = self.mailbox.messages.len();
                if loaded < total {
                    self.mailbox_load_progress = Some(CommitProgress {
                        total,
                        completed: loaded,
                    });
                } else {
                    self.mailbox_load_progress = None;
                }
                self.mailbox.status_line = status.or_else(|| self.notice.take()).or_else(|| {
                    Some(format!(
                        "Loaded {loaded}/{total} messages in {}.",
                        self.current_mailbox
                    ))
                });
                let reselect = self.current_account_mut().reselect.take();
                // Same as for a batch: an open search keeps its selection.
                if self.search.is_none() {
                    let previous = reselect.and_then(|id| {
                        self.mailbox
                            .messages
                            .iter()
                            .position(|message| message.id == id)
                    });
                    let index = previous
                        .or_else(|| last_loaded_index(&self.mailbox.messages))
                        .or_else(|| total.checked_sub(1));
                    if let Some(index) = index {
                        self.select_message_at(index);
                    }
                }
            }
            MailboxLoadUpdate::Failed(message) => {
                let target = self.current_mailbox;
                self.mailbox_loader = None;
                self.mailbox_load_progress = None;
                // Kept rather than cleared: with no messages to fall back on,
                // the overlay is the only place the reason is readable in full.
                if let Some(loading) = self.loading.as_mut() {
                    loading.phase = LoadPhase::Failed(message.clone());
                }
                self.mailbox.status_line = Some(format!("Failed to load {target}: {message}"));
            }
        }
        if self.search.is_some() {
            self.rearrange();
        }
    }

    /// Poll every active commit batch for recently completed actions.
    fn poll_commit_updates(&mut self) {
        if self.commit_batches.is_empty() {
            return;
        }

        let len = self.commit_batches.len();
        for index in 0..len {
            let mut delta_completed = 0usize;
            {
                let batch = self
                    .commit_batches
                    .get_mut(index)
                    .expect("commit batch index out of bounds");

                loop {
                    match batch.receiver.try_recv() {
                        Ok(status) => {
                            delta_completed = delta_completed.saturating_add(1);
                            batch.completed = batch.completed.saturating_add(1);
                            if let Err(error) = status.result {
                                batch.failed.push((status.action, error));
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            batch.finished = true;
                            break;
                        }
                    }
                }
            }

            if delta_completed > 0
                && let Some(progress) = self.commit_progress.as_mut()
            {
                progress.completed = progress
                    .completed
                    .saturating_add(delta_completed)
                    .min(progress.total);
            }
        }

        self.finalize_commit_batches();
    }

    /// Integrate any finished batches back into the inbox state.
    fn finalize_commit_batches(&mut self) {
        loop {
            let ready = matches!(self.commit_batches.front(), Some(batch) if batch.completed >= batch.len() || batch.finished);

            if !ready {
                break;
            }

            let Some(mut batch) = self.commit_batches.pop_front() else {
                break;
            };

            if batch.completed < batch.len() {
                let missing = batch.len().saturating_sub(batch.completed);
                let message = format!("Commit interrupted ({missing} actions pending).");
                let total_actions = batch.actions.len();
                let skip = total_actions.saturating_sub(missing);
                for action in batch.actions.drain(skip..) {
                    batch.failed.push((action, message.clone()));
                }
            }

            if batch.generation != self.mailbox.generation {
                // The list this batch acted on has been replaced since -- the
                // user opened another mailbox or reloaded this one.  Folding a
                // failure back in would put its messages into a list they do
                // not belong to (or into this one twice), and re-queue actions
                // for rows nobody can see.  On the server they are still where
                // they were, so saying what failed is all there is to do.
                if !batch.failed.is_empty() {
                    let text = format!(
                        "Failed to apply {} action(s) in {}: {}",
                        batch.failed.len(),
                        batch.listing,
                        failure_reason(&batch.failed)
                    );
                    self.mailbox.status_line = Some(text.clone());
                    // A star or the like is not worth an interruption.
                    if !batch.immediate {
                        let account = self.active_account;
                        self.failures.push(Failure {
                            kind: FailureKind::Dropped { account },
                            text,
                        });
                    }
                    // Unless it is the folder that the results of a search
                    // cover, which has to be right when it comes back.
                    self.with_folder(|app| app.undo_failed(batch));
                } else if !batch.immediate {
                    self.mailbox.status_line = Some("Actions committed.".to_string());
                }
            } else if batch.immediate {
                // Immediate batches: never remove messages from the view.
                // On failure, revert the local flag change.
                if !batch.failed.is_empty() {
                    for (action, _error) in &batch.failed {
                        self.revert_flag(action);
                        self.show_in_folder(action);
                    }
                    let summary = format!(
                        "Failed to apply {} action(s): {}",
                        batch.failed.len(),
                        failure_reason(&batch.failed)
                    );
                    self.mailbox.status_line = Some(summary.clone());
                    self.report(summary);
                }
            } else {
                // Messages were already optimistically removed in
                // commit_scheduled().  Those whose action failed go back to
                // where they were, still marked with it: it stays scheduled,
                // and the next commit tries again.
                if batch.failed.is_empty() {
                    self.mailbox.status_line = Some("Actions committed.".to_string());
                } else {
                    let failed_ids: HashSet<MessageId> = batch
                        .failed
                        .iter()
                        .map(|(action, _)| action.message_id)
                        .collect();

                    let selected_id = self.selected_message_id();
                    for msg in batch.removed_messages {
                        if failed_ids.contains(&msg.id) {
                            reinsert_message(&mut self.mailbox.messages, &batch.order, msg);
                        }
                    }
                    resequence_messages(&mut self.mailbox.messages);
                    self.rearrange_keeping(selected_id);
                    if self.mailbox.selected.is_none()
                        && self.search.is_none()
                        && let Some(index) = last_loaded_index(&self.mailbox.messages)
                    {
                        self.select_message_at(index);
                    }

                    self.report_still_scheduled(failed_ids, &failure_reason(&batch.failed));
                    self.scheduled_actions
                        .extend(batch.failed.into_iter().map(|(action, _error)| action));
                }
            }

            self.sync_message_view_state();
            if self.search.is_some() {
                self.rearrange();
            }
            if let Some(idx) = self.mailbox.selected
                && idx >= self.visible_message_count()
                && self.visible_message_count() > 0
            {
                self.mailbox.selected = Some(self.visible_message_count() - 1);
            }

            if self.visible_message_count() == 0 {
                self.mailbox.selected = None;
                if self.search.is_none() {
                    self.message_view = None;
                }
            }

            self.normalize_scroll();
        }

        if self.commit_batches.is_empty() {
            self.commit_progress = None;
        }
    }

    /// Have the list show that `batch` has failed, without scheduling any of it
    /// again.
    fn undo_failed(&mut self, batch: CommitBatchState) {
        // What has been scheduled does not show before it is done.
        if batch.immediate {
            for (action, _) in &batch.failed {
                self.revert_flag(action);
            }
        }
        if batch.generation != self.mailbox.generation {
            return;
        }
        let selected = self.selected_message_id();
        for mut message in batch.removed_messages {
            let mut failed = batch.failed.iter().map(|(action, _)| action);
            if let Some(action) = failed.find(|action| action.message_id == message.id) {
                message.status = action.original_status.unwrap_or(MessageStatus::Read);
                reinsert_message(&mut self.mailbox.messages, &batch.order, message);
            }
        }
        resequence_messages(&mut self.mailbox.messages);
        self.rearrange_keeping(selected);
    }

    /// How many rows the list has.
    pub(crate) fn visible_message_count(&self) -> usize {
        match &self.mailbox.rows {
            Some(rows) => rows.len(),
            None => self.mailbox.messages.len(),
        }
    }

    /// What the list shows in `row`.
    pub(crate) fn message_row(&self, row: usize, now: OffsetDateTime) -> Option<MessageRow> {
        let Some(rows) = &self.mailbox.rows else {
            let message = self.mailbox.messages.get(row)?;
            return Some(self.formatted_message_row(message, now));
        };
        let row = rows.get(row)?;
        let message = self.mailbox.messages.get(row.index)?;
        let mut formatted = self.formatted_message_row(message, now);
        formatted.tree = row.tree.clone();
        formatted.same_subject = row.same_subject;
        formatted.folded = row.folded.len();
        let has_unread = row.folded.iter().any(|&index| {
            let message = self.mailbox.messages.get(index);
            message.is_some_and(|message| message.status == MessageStatus::New)
        });
        if has_unread && message.status == MessageStatus::Read {
            formatted.flags.replace_range(..1, "n");
            formatted.status = MessageStatus::New;
        }
        Some(formatted)
    }

    /// Map the selected row to the index in `mailbox.messages`.
    fn real_selected_index(&self) -> Option<usize> {
        self.message_in_row(self.mailbox.selected?)
    }

    fn message_in_row(&self, row: usize) -> Option<usize> {
        match &self.mailbox.rows {
            Some(rows) => rows.get(row).map(|row| row.index),
            None => (row < self.mailbox.messages.len()).then_some(row),
        }
    }

    /// The row that shows a message, or that it is folded into.
    fn row_of(&self, index: usize) -> Option<usize> {
        match &self.mailbox.rows {
            Some(rows) => rows
                .iter()
                .position(|row| row.index == index || row.folded.contains(&index)),
            None => (index < self.mailbox.messages.len()).then_some(index),
        }
    }

    fn select_message_at(&mut self, index: usize) {
        let id = self.mailbox.messages.get(index).map(|message| message.id);
        self.rearrange_keeping(id);
    }

    pub(crate) fn inbox_selected(&self) -> Option<usize> {
        self.mailbox.selected
    }

    pub(crate) fn search_state(&self) -> Option<(&str, usize, bool)> {
        self.search
            .as_ref()
            .map(|s| (s.input.value.as_str(), s.input.cursor, s.focused))
    }

    pub(crate) fn search_scope(&self) -> SearchScope {
        self.search
            .as_ref()
            .map_or_else(SearchScope::default, |search| search.scope)
    }

    /// What `Tab` has the search go through next.
    pub(crate) fn next_search_scope(&self) -> SearchScope {
        match self.search_scope() {
            SearchScope::Loaded => SearchScope::Folder,
            SearchScope::Folder if self.backend.searches_everywhere() => SearchScope::Everywhere,
            SearchScope::Folder | SearchScope::Everywhere => SearchScope::Loaded,
        }
    }

    /// What the list is called.
    fn listing(&self) -> String {
        match &self.results {
            Some(results) => format!("Search: {}", results.query),
            None => self.current_mailbox.to_string(),
        }
    }

    /// The folder a listed message is in, which is what decides what its keys
    /// do.  In the results of a search and in All Mail, that is not the same for
    /// all of them.
    fn folder_of(&self, id: MessageId) -> MailboxKind {
        let results = self.results.as_ref();
        if let Some(folder) = results.and_then(|results| results.locations.get(&id)) {
            return *folder;
        }
        // The latter is the archive on Gmail.
        if !matches!(
            self.current_mailbox,
            MailboxKind::AllMail | MailboxKind::Archive
        ) {
            return self.current_mailbox;
        }
        let mut messages = self.mailbox.messages.iter();
        let message = messages.find(|message| message.id == id);
        if message.is_some_and(Message::is_in_inbox) {
            return MailboxKind::Inbox;
        }
        if self.current_mailbox == MailboxKind::Archive {
            return MailboxKind::Archive;
        }
        // What is in none of these has been archived, with or without a label.
        [MailboxKind::Drafts, MailboxKind::Sent]
            .into_iter()
            .find(|folder| message.is_some_and(|message| message.has_label(*folder)))
            .unwrap_or(MailboxKind::Archive)
    }

    /// What the list shows: the open folder, or messages from all of them.
    fn open_view(&self) -> MailboxKind {
        match self.results {
            Some(_) => MailboxKind::AllMail,
            None => self.current_mailbox,
        }
    }

    /// The folder of [`Self::target_message`].
    fn target_folder(&self) -> MailboxKind {
        self.target_message()
            .map_or(self.current_mailbox, |message| self.folder_of(message.id))
    }

    pub(crate) fn search_source(&self) -> SearchSource<'_> {
        if let Some(results) = &self.results {
            return match &results.progress {
                ResultsProgress::Running { started, .. } => {
                    SearchSource::Waiting(clock::elapsed(*started))
                }
                ResultsProgress::Done => SearchSource::Server,
                ResultsProgress::Failed(reason) => SearchSource::Failed(reason),
            };
        }
        let search = self.search.as_ref();
        match search.and_then(SearchState::current_server_search) {
            None => SearchSource::Loaded,
            Some(server) => match &server.progress {
                ServerSearchProgress::Running { started, .. } => {
                    SearchSource::Waiting(clock::elapsed(*started))
                }
                ServerSearchProgress::Done { .. } => SearchSource::Server,
                ServerSearchProgress::Failed(reason) => SearchSource::Failed(reason),
            },
        }
    }

    /// The id of the selected message, read through the rows of the list.
    ///
    /// Only meaningful while the rows still match the messages, so
    /// anything that is about to reshuffle the list asks before it does.
    fn selected_message_id(&self) -> Option<MessageId> {
        self.real_selected_index()
            .and_then(|idx| self.mailbox.messages.get(idx))
            .map(|msg| msg.id)
    }

    fn rearrange(&mut self) {
        let keep = self.selected_message_id();
        self.rearrange_keeping(keep);
    }

    /// Rebuild the rows of the list and select the one with `keep`.
    ///
    /// With a search open or with threads, `selected` counts rows rather than
    /// messages.  Once the messages have changed underneath, the old position
    /// no longer says which message it was, so callers that reshuffle them
    /// pass the id they read before they did.
    fn rearrange_keeping(&mut self, keep: Option<MessageId>) {
        let ThreadSettings { enabled, order, .. } = self.threads;
        let matches = self.matching_indices();

        let mailbox = &mut self.mailbox;
        let everything: Vec<usize> = (0..mailbox.messages.len()).collect();
        mailbox.threads = threads::arrange(&mailbox.messages, &everything, order);
        mailbox.rows = match matches {
            Some(matches) if enabled => Some(threads::arrange(&mailbox.messages, &matches, order)),
            Some(matches) => Some(threads::flat(matches)),
            None if enabled => {
                let rows = threads::fold(&mailbox.threads, |thread| {
                    mailbox.fold_all
                        != thread.iter().any(|row| {
                            let id = mailbox.messages[row.index].id;
                            mailbox.fold_exceptions.contains(&id)
                        })
                });
                (!threads::is_plain(&rows)).then_some(rows)
            }
            None => None,
        };

        let kept = keep
            .and_then(|id| self.mailbox.messages.iter().position(|msg| msg.id == id))
            .and_then(|index| self.row_of(index));
        let last = self.visible_message_count().checked_sub(1);
        self.mailbox.selected = kept.or_else(|| {
            let previous = self.mailbox.selected.or(self.search.as_ref().map(|_| 0))?;
            Some(previous.min(last?))
        });
        self.normalize_scroll();
        self.refresh_open_thread();
    }

    /// The messages that a search leaves in the list, if there is one.
    fn matching_indices(&mut self) -> Option<Vec<usize>> {
        let account = self.current_account_mut();
        if account.results.is_some() {
            return None;
        }
        let messages = &account.mailbox.messages;
        if let Some(search) = account.search.as_mut()
            && search.current_server_search().is_some()
            && let Some(server) = search.server.as_mut()
            && let ServerSearchProgress::Done { found, missing } = &mut server.progress
        {
            let mut indices = Vec::new();
            for (index, message) in messages.iter().enumerate() {
                if !message.is_placeholder() && found.contains(&message.id) {
                    missing.remove(&message.id);
                    indices.push(index);
                }
            }
            return Some(indices);
        }
        self.search_query()
            .map(|query| compute_filtered_indices(&self.mailbox.messages, query))
    }

    /// What the list is searched for, once there is something.  The results of
    /// a search in all folders are a list of their own.
    fn search_query(&self) -> Option<&str> {
        self.search
            .as_ref()
            .filter(|_| self.results.is_none())
            .map(|search| search.input.value.as_str())
            .filter(|query| !query.trim().is_empty())
    }

    /// Switch between threads and messages in the order they arrived.
    fn toggle_threads(&mut self) {
        self.threads.enabled = !self.threads.enabled;
        for index in 0..self.accounts.len() {
            self.with_account(index, Self::rearrange);
        }
        self.mailbox.status_line = Some(if self.threads.enabled {
            "Showing threads.".to_string()
        } else {
            "Showing messages in the order they arrived.".to_string()
        });
    }

    /// The rows in `mailbox.threads` that make up the thread of a message.
    fn thread_of(&self, index: usize) -> &[ListRow] {
        self.mailbox
            .threads
            .chunk_by(|a, b| a.thread == b.thread)
            .find(|thread| thread.iter().any(|row| row.index == index))
            .unwrap_or_default()
    }

    /// The message `offset` further on in the thread of the open one.
    fn beside_in_thread(&self, offset: isize) -> Option<MessageId> {
        let open = self.message_view.as_ref()?.message_id;
        self.open_thread.whole.beside(open, offset)
    }

    /// The first row of the thread after the one in `row`, or of the one
    /// before it.
    fn adjacent_thread(&self, row: usize, forward: bool) -> Option<usize> {
        let Some(rows) = &self.mailbox.rows else {
            let next = row.checked_add_signed(if forward { 1 } else { -1 })?;
            return (next < self.mailbox.messages.len()).then_some(next);
        };
        let current = rows.get(row)?.thread;
        let wanted = current.checked_add_signed(if forward { 1 } else { -1 })?;
        rows.iter().position(|row| row.thread == wanted)
    }

    fn select_adjacent_thread(&mut self, forward: bool) {
        if !self.threads.enabled {
            self.mailbox.status_line = Some(THREADS_ARE_OFF.to_string());
        } else if let Some(selected) = self.mailbox.selected
            && let Some(row) = self.adjacent_thread(selected, forward)
        {
            self.mailbox.selected = Some(row);
        }
    }

    /// Whether threads can be folded as things stand.  Says why not.
    fn can_fold(&mut self) -> bool {
        let reason = if !self.threads.enabled {
            THREADS_ARE_OFF
        } else if self.search_query().is_some() {
            "Threads cannot be folded while searching."
        } else {
            return true;
        };
        self.mailbox.status_line = Some(reason.to_string());
        false
    }

    fn set_thread_folded(&mut self, index: usize, folded: bool) {
        let ids: Vec<MessageId> = self
            .thread_of(index)
            .iter()
            .map(|row| self.mailbox.messages[row.index].id)
            .collect();
        let is_exception = folded != self.mailbox.fold_all;
        for id in ids {
            if is_exception {
                self.mailbox.fold_exceptions.insert(id);
            } else {
                self.mailbox.fold_exceptions.remove(&id);
            }
        }
        self.rearrange();
    }

    /// Whether the thread of a message is folded.
    fn is_thread_folded(&self, index: usize) -> bool {
        self.row_of(index)
            .and_then(|row| self.mailbox.rows.as_ref()?.get(row))
            .is_some_and(|row| !row.folded.is_empty())
    }

    /// Fold the selected thread or, if not `folded`, unfold it.
    fn fold_selected_thread(&mut self, folded: bool) {
        if !self.can_fold() {
            return;
        }
        let Some(index) = self.real_selected_index() else {
            return;
        };
        if self.thread_of(index).len() < 2 {
            self.mailbox.status_line = Some("There is nothing to fold.".to_string());
            return;
        }
        self.set_thread_folded(index, folded);
    }

    fn selected_loaded_message(&self) -> Option<&Message> {
        self.real_selected_index()
            .and_then(|idx| self.mailbox.messages.get(idx))
            .filter(|msg| !msg.is_placeholder())
    }

    fn selected_loaded_message_mut(&mut self) -> Option<&mut Message> {
        let idx = self.real_selected_index()?;
        self.mailbox
            .messages
            .get_mut(idx)
            .filter(|msg| !msg.is_placeholder())
    }

    /// The message a key acts on: the one in the viewer while it is open,
    /// otherwise the one selected in the list.
    ///
    /// The two are not always the same.  Opening a message only moves the
    /// viewer once its body has arrived, and the selection is free to move in
    /// the meantime -- `j`/`k` move it before the next body is even fetched.
    fn target_message(&self) -> Option<&Message> {
        match self.message_view.as_ref() {
            Some(view) => self
                .mailbox
                .messages
                .iter()
                .find(|msg| msg.id == view.message_id),
            None => self.selected_loaded_message(),
        }
    }

    /// The message to answer or to look at: the one a key acts on, or else the
    /// open one, wherever that is.
    fn message_to_read(&self) -> Option<&Message> {
        match self.message_view.as_ref() {
            Some(view) if view.message_index.is_none() => Some(&view.message),
            _ => self.target_message(),
        }
    }

    /// Say why there is no [`Self::target_message`].
    fn explain_missing_target(&mut self) {
        let is_elsewhere = |view: &MessageViewState| view.message_index.is_none();
        if self.message_view.as_ref().is_some_and(is_elsewhere) {
            self.report(self.not_listed());
        } else {
            self.mailbox
                .status_line
                .get_or_insert_with(|| "Message is still loading.".to_string());
        }
    }

    /// Where the open message is in the list, for the status bar.
    pub(crate) fn place_in_list(&self, view: &MessageViewState) -> String {
        let row = view.message_index.and_then(|index| self.row_of(index));
        match row {
            Some(row) => {
                let is_search = self.results.is_some() || self.search.is_some();
                let list = match is_search {
                    true => "Match",
                    false => self.current_mailbox.title(),
                };
                format!("{list} {}/{}", row + 1, self.visible_message_count())
            }
            None => self.current_mailbox.to_string(),
        }
    }

    /// The same for one that is in another folder, and what that means.
    pub(crate) fn place_elsewhere(&self) -> String {
        match self.results {
            Some(_) => "Not among the results, read only".to_string(),
            None => format!("Not listed in {}, read only", self.current_mailbox),
        }
    }

    pub(crate) fn scheduled_count(&self) -> usize {
        self.scheduled_actions.len()
    }

    /// What there is to say about a message from another folder.
    fn not_listed(&self) -> String {
        let place = match self.results {
            Some(_) => "not among the results".to_string(),
            None => format!("not listed in {}", self.current_mailbox),
        };
        format!("This message is {place}. It can only be read and answered here.")
    }

    fn target_message_mut(&mut self) -> Option<&mut Message> {
        match self.message_view.as_ref().map(|view| view.message_id) {
            Some(id) => self.mailbox.messages.iter_mut().find(|msg| msg.id == id),
            None => self.selected_loaded_message_mut(),
        }
    }

    fn has_scheduled_actions(&self) -> bool {
        !self.scheduled_actions.is_empty()
    }

    /// What `y`, `d` and `!` do to the open message.
    fn viewer_schedule_actions(&self, message: &Message) -> String {
        let folder = self.folder_of(message.id);
        let archive = if folder == MailboxKind::Archive {
            "Unarchive"
        } else {
            "Archive"
        };
        let delete = if folder == MailboxKind::Trash {
            "Undelete"
        } else {
            "Delete"
        };
        let spam = if folder == MailboxKind::Spam || message.status == MessageStatus::Spam {
            "NoSpam"
        } else {
            "Spam"
        };
        format!("y:{archive} d:{delete} !:{spam} m:Move")
    }

    pub(crate) fn inbox_action_bar(&self) -> String {
        let mut text = String::from("^Q:Quit g:GoToMailbox G:Accounts c:Compose");

        if let Some(real_idx) = self.real_selected_index()
            && let Some(msg) = self.mailbox.messages.get(real_idx)
        {
            if msg.is_placeholder() {
                text.push_str(" Loading message...");
                return text;
            }
            text.push_str(" Enter:Open");
            if msg.starred {
                text.push_str(" s:Unstar");
            } else {
                text.push_str(" s:Star");
            }
            if msg.important {
                text.push_str(" -:NotImportant");
            } else {
                text.push_str(" +/=:Important");
            }

            let current_mailbox = self.folder_of(msg.id);
            let in_archive = current_mailbox == MailboxKind::Archive;
            let in_trash = current_mailbox == MailboxKind::Trash;
            let in_spam = current_mailbox == MailboxKind::Spam;

            match msg.status {
                MessageStatus::New | MessageStatus::Read => {
                    text.push_str(if in_archive {
                        " r:Reply y:Unarchive d:Delete"
                    } else {
                        " r:Reply y:Archive d:Delete"
                    });
                }
                MessageStatus::Deleted => {
                    if in_trash {
                        text.push_str(" r:Reply y:Archive d:Undelete");
                    } else {
                        text.push_str(" r:Reply y:Archive u:Undelete");
                    }
                }
                MessageStatus::Archived => {
                    if in_archive {
                        text.push_str(" r:Reply y:Unarchive d:Delete");
                    } else {
                        text.push_str(" r:Reply u:Unarchive d:Delete");
                    }
                }
                MessageStatus::PendingInbox => {
                    if in_trash {
                        text.push_str(" r:Reply u:KeepDeleted");
                    } else if in_archive {
                        text.push_str(" r:Reply u:KeepArchived");
                    } else if in_spam {
                        text.push_str(" r:Reply u:KeepSpam");
                    } else {
                        text.push_str(" r:Reply");
                    }
                }
                MessageStatus::Spam => {
                    text.push_str(" r:Reply y:Archive d:Delete");
                }
                MessageStatus::Moved => {
                    text.push_str(" r:Reply u:DontMove y:Archive d:Delete");
                }
            }
            text.push_str(" m:Move");

            if msg.status != MessageStatus::PendingInbox {
                if matches!(msg.status, MessageStatus::Spam) || in_spam {
                    text.push_str(" !:NoSpam");
                } else {
                    text.push_str(" !:Spam");
                }
            }
        }

        if !self.scheduled_actions.is_empty() {
            text.push_str(" $:Commit");
        }

        if self.search.is_none() {
            text.push_str(" /:Search");
        }

        text
    }

    pub(crate) fn message_action_bar(&self, view: &MessageViewState) -> String {
        let mut text = String::from("q:Close");
        if view.selected_link.is_some() {
            text.push_str(" Enter:OpenLink c:CopyLink");
        }
        if self.has_scheduled_actions() {
            text.push_str(" $:Commit");
        }
        let is_listed = view.message_index.is_some();
        if is_listed {
            text.push_str(" s:Star");
        }
        if !view.content.attachments.is_empty() {
            text.push_str(" S:SaveAttachment");
        }
        if view.unsubscribe.is_some() {
            text.push_str(" U:Unsubscribe");
        }
        if is_listed {
            text.push_str(" +/=:Important -:NotImportant");
        }
        text.push_str(" r:Reply f:Forward");
        if is_listed {
            text.push(' ');
            text.push_str(&self.viewer_schedule_actions(&view.message));
        }
        text.push_str(" Up/Down/Space:Scroll");

        let mut entries = Vec::new();
        if self.message_beside(view, 1).is_some() {
            entries.push("j:Next");
        }
        if self.message_beside(view, -1).is_some() {
            entries.push("k:Prev");
        }

        if !entries.is_empty() {
            text.push_str(" — ");
            text.push_str(&entries.join(" "));
        }

        text
    }

    /// Renderable text indicator reflecting aggregate commit progress.
    ///
    /// Write operations (committing actions) take precedence over read operations
    /// (loading mailbox data) when both are active simultaneously.
    pub(crate) fn commit_indicator(&self) -> Option<(String, ProgressMode)> {
        if let Some(progress) = &self.commit_progress
            && let Some(mut text) = Self::format_progress(progress)
        {
            // With as few segments as there are, a large batch would look stuck.
            if progress.total > 1 {
                let completed = progress.completed.min(progress.total);
                text.push_str(&format!(" {completed}/{}", progress.total));
            }
            return Some((text, ProgressMode::Write));
        }

        let read = self
            .mailbox_load_progress
            .as_ref()
            .and_then(Self::format_progress);
        read.map(|text| (text, ProgressMode::Read))
    }

    fn format_progress(progress: &CommitProgress) -> Option<String> {
        if progress.total == 0 {
            return None;
        }

        let capped_completed = progress.completed.min(progress.total);
        let filled = (capped_completed * PROGRESS_SEGMENTS).div_ceil(progress.total);

        let mut indicator = String::from("[");
        for idx in 0..PROGRESS_SEGMENTS {
            if idx < filled {
                indicator.push('#');
            } else {
                indicator.push(' ');
            }
        }
        indicator.push(']');

        Some(indicator)
    }

    pub(crate) fn inbox_info_bar(&self) -> String {
        let total = self.mailbox.messages.len();
        let visible = self.visible_message_count();
        let selected = self
            .mailbox
            .selected
            .map(|idx| format!("{}", idx + 1))
            .unwrap_or_else(|| "-".to_string());
        if let Some(results) = &self.results {
            let of_all = match results.total {
                total if total > results.locations.len() => {
                    format!(
                        "the latest {} of {total} matches, ",
                        results.locations.len()
                    )
                }
                _ => String::new(),
            };
            format!(
                "{} • {} — {of_all}message {selected}/{visible}, {} scheduled",
                self.name,
                self.listing(),
                self.scheduled_actions.len(),
            )
        } else if let Some(search) = &self.search {
            let missing = match search.current_server_search().map(|it| &it.progress) {
                Some(ServerSearchProgress::Done { missing, .. }) => missing.len(),
                _ => 0,
            };
            let loading = match missing {
                0 => String::new(),
                missing => format!(" ({missing} more loading)"),
            };
            format!(
                "{} • {} — {visible} matches{loading} of {total} messages, message {selected}/{visible}, {} scheduled",
                self.name,
                self.current_mailbox,
                self.scheduled_actions.len(),
            )
        } else {
            format!(
                "{} • {} — message {selected}/{visible}, {} scheduled actions, got {} events",
                self.name,
                self.current_mailbox,
                self.scheduled_actions.len(),
                self.mailbox.event_count
            )
        }
    }

    pub(crate) fn inbox_status_line(&self) -> Option<&str> {
        self.mailbox.status_line.as_deref()
    }

    pub(crate) fn inbox_scroll_top(&self) -> usize {
        self.mailbox.scroll_top
    }

    /// Take note of what the message list shows: `height` rows, from `top` on.
    pub(crate) fn set_inbox_viewport(&mut self, top: usize, height: usize) {
        self.mailbox.scroll_top = top;
        self.list_height = height;
    }

    fn list_page(&self) -> isize {
        page_rows(self.list_height) as isize
    }

    pub(crate) fn message_view_mut(&mut self) -> Option<&mut MessageViewState> {
        self.message_view.as_mut()
    }

    pub(crate) fn message_view(&self) -> Option<&MessageViewState> {
        self.message_view.as_ref()
    }

    pub(crate) fn compose_state(&self) -> Option<&ComposeState> {
        self.compose.as_ref()
    }

    pub(crate) fn compose_state_mut(&mut self) -> Option<&mut ComposeState> {
        self.compose.as_mut()
    }

    /// What the compose dialog is called, for the top of its frame: what is
    /// being written, and whether it goes out as plain text alone.
    pub(crate) fn compose_title(&self) -> String {
        let Some(compose) = self.compose.as_ref() else {
            return "Compose".to_string();
        };
        let title = match (compose.reply_kind(), compose.draft_id()) {
            (Some(kind), _) => kind.title(),
            (None, Some(_)) => "Edit Draft",
            (None, None) => "Compose",
        };
        if compose.is_plain_text() {
            format!("{title} (Plain Text)")
        } else {
            title.to_string()
        }
    }

    /// The keys compose takes, for the bottom of its frame.
    ///
    /// Empty while the backend has the message: every key is locked out until
    /// the send comes back, and the wait is what the status line is saying.
    ///
    /// `^T` is named after what it switches to, since the title already says
    /// what the message is now.
    pub(crate) fn compose_keys(&self) -> Vec<(&'static str, &'static str)> {
        let Some(compose) = self.compose.as_ref() else {
            return Vec::new();
        };
        if self.pending_outgoing().is_some() {
            return Vec::new();
        }
        let mut keys = vec![
            ("Tab", "Next"),
            ("Esc", "Cancel"),
            ("Enter", "Activate"),
            ("^X", "Send"),
            ("F1", "Help"),
        ];
        if compose.reply_kind().is_some() {
            keys.push(("^R", "Reply type"));
        }
        keys.push((
            "^T",
            if compose.is_plain_text() {
                "HTML"
            } else {
                "Plain"
            },
        ));
        keys
    }

    pub(crate) fn compose_status_line(&self) -> Option<&str> {
        self.compose.as_ref().and_then(|state| state.status())
    }

    /// Why the message leaves its HTML behind, for the line under the buttons
    /// when nothing more pressing is on it.
    pub(crate) fn compose_format_note(&self) -> Option<String> {
        let list = self.compose.as_ref()?.plain_text_reason()?;
        Some(format!("Plain text only, for {list}. ^T adds HTML."))
    }

    /// The load the user is waiting on, while there is nothing else to look at.
    ///
    /// Returns `None` the moment the list has a real message in it: once the
    /// mailbox is readable, the remaining progress belongs in the status bar
    /// rather than over the top of what the user came to read.  This covers the
    /// cold start, switching accounts and switching mailboxes alike, because all
    /// three go through [`Self::begin_mailbox_load_for`].
    pub(crate) fn loading_overlay(&self) -> Option<(&str, MailboxKind, &LoadingState)> {
        let loading = self.loading.as_ref()?;
        if self.results.is_some() {
            return None;
        }
        if self
            .mailbox
            .messages
            .iter()
            .any(|msg| !msg.is_placeholder())
        {
            return None;
        }
        Some((self.name.as_str(), self.current_mailbox, loading))
    }

    /// Label and elapsed time of the message body loading in the background.
    pub(crate) fn pending_message_load(&self) -> Option<(&str, std::time::Duration)> {
        self.message_loader
            .as_ref()
            .map(|op| (op.label.as_str(), clock::elapsed(op.started)))
    }

    /// Elapsed time of the request to leave a mailing list in flight.
    pub(crate) fn pending_unsubscribe(&self) -> Option<std::time::Duration> {
        self.unsubscribing
            .as_ref()
            .map(|op| clock::elapsed(op.started))
    }

    /// Label and elapsed time of the send or draft save in flight.
    pub(crate) fn pending_outgoing(&self) -> Option<(&str, std::time::Duration)> {
        self.outgoing
            .as_ref()
            .map(|op| (op.kind.label(), clock::elapsed(op.started)))
    }

    fn open_search(&mut self) {
        if let Some(search) = self.search.as_mut() {
            // Re-focus existing search panel.
            search.focused = true;
            search.input.cursor = text_len(&search.input.value);
            return;
        }
        let pre_search_selected = self
            .real_selected_index()
            .and_then(|idx| self.mailbox.messages.get(idx))
            .map(|msg| msg.id);
        self.search = Some(SearchState {
            input: TextFieldState::default(),
            focused: true,
            pre_search_selected,
            scope: SearchScope::default(),
            server: None,
        });
    }

    /// Have the list show the open folder again, after the results of a search.
    fn leave_results(&mut self) {
        let account = self.current_account_mut();
        let Some(results) = account.results.take() else {
            return;
        };
        account.mailbox = results.folder;
        account.mailbox.status_line = None;
        account.message_view = None;
        account.message_loader = None;
        account.open_thread = OpenThread::default();
    }

    /// End the search, asking first if that takes the user somewhere else.
    fn request_close_search(&mut self) -> Result<()> {
        if self.results.is_some() {
            return self.begin_navigation(NavigationTarget::WholeFolder);
        }
        self.close_search();
        Ok(())
    }

    fn close_search(&mut self) {
        self.leave_results();
        let pre_search_id = self.search.as_ref().and_then(|s| s.pre_search_selected);
        self.search = None;
        // Restore selection to the pre-search message.
        self.rearrange_keeping(pre_search_id);
    }

    /// Go from filtering what is loaded to having the server search the open
    /// folder, from there to all folders if it can do that, and back.
    ///
    /// While the query is being typed, the server is only asked on `Enter`.
    fn change_search_scope(&mut self) -> Result<()> {
        if self.results.is_some() {
            return self.begin_navigation(NavigationTarget::FilteredFolder);
        }
        let next = self.next_search_scope();
        let Some(search) = self.search.as_mut() else {
            return Ok(());
        };
        if next == SearchScope::Everywhere && !search.focused {
            return self.begin_navigation(NavigationTarget::SearchResults);
        }
        search.scope = next;
        let is_known = search
            .current_server_search()
            .is_some_and(|server| !matches!(server.progress, ServerSearchProgress::Failed(_)));
        if next == SearchScope::Folder && !search.focused && !is_known {
            self.begin_server_search();
        }
        self.rearrange();
        Ok(())
    }

    /// Have the server search all folders for the query, and list what it finds
    /// in place of the open one.  `reselect` is the message to select then.
    fn begin_search_everywhere(&mut self, reselect: Option<MessageId>) {
        let fold_all = self.threads.folded;
        let backend = Arc::clone(&self.backend);
        let account = self.current_account_mut();
        let Some(search) = account.search.as_mut() else {
            return;
        };
        search.scope = SearchScope::Everywhere;
        search.focused = false;
        let query = search.input.value.trim().to_string();

        account.mailbox_generation += 1;
        let list = MailboxState {
            fold_all,
            generation: account.mailbox_generation,
            ..MailboxState::new()
        };
        let before = std::mem::replace(&mut account.mailbox, list);
        let folder = match account.results.take() {
            Some(results) => results.folder,
            None => before,
        };
        account.message_view = None;
        account.message_loader = None;
        account.open_thread = OpenThread::default();

        let (sender, receiver) = std::sync::mpsc::channel();
        account.results = Some(SearchResults {
            query: query.clone(),
            folder,
            locations: HashMap::new(),
            total: 0,
            reselect,
            progress: ResultsProgress::Running {
                receiver,
                started: Instant::now(),
            },
        });
        thread::spawn(move || {
            let found = backend.search_everywhere(&query);
            let _ = sender.send(found.map_err(|err| format!("{err:#}")));
        });
    }

    fn poll_search_everywhere(&mut self) {
        let account = self.current_account_mut();
        let Some(results) = account.results.as_mut() else {
            return;
        };
        let ResultsProgress::Running { receiver, .. } = &results.progress else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        let found = match result {
            Ok(found) => found,
            Err(err) => {
                results.progress = ResultsProgress::Failed(err);
                return;
            }
        };
        results.progress = ResultsProgress::Done;
        results.total = found.total;
        let reselect = results.reselect.take();
        for (message, folder) in found.messages {
            results.locations.insert(message.id, folder);
            account.mailbox.messages.push(message);
        }
        resequence_messages(&mut account.mailbox.messages);

        let messages = &self.mailbox.messages;
        let previous = messages.iter().position(|it| Some(it.id) == reselect);
        if let Some(index) = previous.or_else(|| messages.len().checked_sub(1)) {
            self.select_message_at(index);
        }
    }

    fn begin_server_search(&mut self) {
        let mailbox = self.current_mailbox;
        let backend = Arc::clone(&self.backend);
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let query = search.input.value.trim().to_string();
        let (sender, receiver) = std::sync::mpsc::channel();
        search.server = Some(ServerSearch {
            query: query.clone(),
            progress: ServerSearchProgress::Running {
                receiver,
                started: Instant::now(),
            },
        });
        thread::spawn(move || {
            let found = backend.search(mailbox, &query);
            let _ = sender.send(found.map_err(|err| format!("{err:#}")));
        });
    }

    fn poll_server_search(&mut self) {
        let Some(server) = self.search.as_mut().and_then(|it| it.server.as_mut()) else {
            return;
        };
        let ServerSearchProgress::Running { receiver, .. } = &server.progress else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        match result {
            Ok(ids) => {
                let found: HashSet<MessageId> = ids.into_iter().collect();
                server.progress = ServerSearchProgress::Done {
                    missing: found.clone(),
                    found,
                };
            }
            Err(err) => {
                server.progress = ServerSearchProgress::Failed(err);
            }
        }
        let had_selection = self.mailbox.selected.is_some();
        // What was loaded ahead for this has been announced by now.
        self.drain_backend_events();
        self.rearrange();
        if !had_selection {
            self.select_last();
        }
    }

    /// `Enter` in the search field.
    fn submit_search(&mut self) -> Result<()> {
        let listed = self.results.as_ref().and_then(|results| {
            let has_failed = matches!(results.progress, ResultsProgress::Failed(_));
            (!has_failed).then(|| results.query.clone())
        });
        let Some(search) = self.search.as_mut() else {
            return Ok(());
        };
        let query = search.input.value.trim();
        if query.is_empty() {
            return self.request_close_search();
        }
        if search.scope == SearchScope::Everywhere && listed.as_deref() != Some(query) {
            return self.begin_navigation(NavigationTarget::SearchResults);
        }
        search.focused = false;
        if search.scope == SearchScope::Folder {
            self.begin_server_search();
            self.rearrange();
        }
        Ok(())
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> Result<()> {
        // Allow Ctrl+Q even in search mode.
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return Ok(());
        }

        match key.code {
            KeyCode::Esc => return self.request_close_search(),
            KeyCode::Enter => return self.submit_search(),
            KeyCode::Tab => return self.change_search_scope(),
            KeyCode::Backspace => {
                if let Some(search) = self.search.as_mut() {
                    search.input.backspace();
                }
                self.rearrange();
            }
            KeyCode::Left => {
                if let Some(search) = self.search.as_mut() {
                    search.input.move_left();
                }
            }
            KeyCode::Right => {
                if let Some(search) = self.search.as_mut() {
                    search.input.move_right();
                }
            }
            KeyCode::Home => {
                if let Some(search) = self.search.as_mut() {
                    search.input.move_home();
                }
            }
            KeyCode::End => {
                if let Some(search) = self.search.as_mut() {
                    search.input.move_end();
                }
            }
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.narrow_search(InCommon::Sender);
            }
            KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.narrow_search(InCommon::List);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(search) = self.search.as_mut() {
                    search.input.value.clear();
                    search.input.cursor = 0;
                }
                self.rearrange();
            }
            KeyCode::Char(ch) => {
                if let Some(search) = self.search.as_mut() {
                    search.input.insert(ch);
                }
                self.rearrange();
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_mailbox_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return Ok(());
        }
        if key.code == KeyCode::F(5)
            || (key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return self.begin_navigation(NavigationTarget::Refresh);
        }
        if let Some(forward) = thread_direction(&key) {
            self.select_adjacent_thread(forward);
            return Ok(());
        }
        if self.handle_thread_action(&key)? {
            return Ok(());
        }
        if is_modified_char(&key) {
            return Ok(());
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k' | 'K') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j' | 'J') => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-self.list_page()),
            KeyCode::PageDown => self.move_selection(self.list_page()),
            KeyCode::Home => self.select_first(),
            KeyCode::End => self.select_last(),
            KeyCode::Char('s') | KeyCode::Char('S') => self.toggle_star(),
            KeyCode::Char('+') | KeyCode::Char('=') => self.mark_selected_important(true),
            KeyCode::Char('-') => self.mark_selected_important(false),
            KeyCode::Char('y') | KeyCode::Char('Y') => self.schedule_archive(),
            KeyCode::Char('u') | KeyCode::Char('U') => self.toggle_unread(),
            KeyCode::Char('c') | KeyCode::Char('C') => self.open_compose(),
            KeyCode::Char('r') | KeyCode::Char('R') => self.open_reply(ReplyKind::Author)?,
            KeyCode::Char('a') | KeyCode::Char('A') => self.open_reply(ReplyKind::All)?,
            KeyCode::Char('f') | KeyCode::Char('F') => self.open_forward()?,
            KeyCode::Char('!') => self.schedule_spam(),
            KeyCode::Char('m' | 'M') => self.open_move_picker(),
            KeyCode::Char('l') => self.open_label_picker(),
            KeyCode::Char('$') => {
                self.commit_scheduled(|_| true);
            }
            KeyCode::Enter => self.open_selected_entry()?,
            KeyCode::Right => self.open_selected_message()?,
            KeyCode::Char('d') | KeyCode::Char('D') => self.schedule_delete(),
            KeyCode::Char('#') => self.schedule_delete(),
            KeyCode::Backspace | KeyCode::Delete => self.schedule_delete(),
            KeyCode::Char('/') => self.open_search(),
            KeyCode::Char('t' | 'T') => self.toggle_threads(),
            KeyCode::Char(';') => self.fold_selected_thread(false),
            KeyCode::Char(':') => self.fold_selected_thread(true),
            KeyCode::Tab if self.search.is_some() => return self.change_search_scope(),
            KeyCode::Esc if self.search.is_some() => return self.request_close_search(),
            _ => {}
        }

        Ok(())
    }

    fn handle_message_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return Ok(());
        }

        if let Some(forward) = thread_direction(&key) {
            return self.open_adjacent_thread(forward);
        }
        if self.handle_thread_action(&key)? {
            return Ok(());
        }

        if is_modified_char(&key) {
            return Ok(());
        }

        let view = self.message_view.as_ref();
        let selected_link = view.and_then(|view| Some(view.selected_link()?.to_string()));
        if let Some(url) = selected_link {
            match key.code {
                KeyCode::Enter => return self.open_link(&url),
                KeyCode::Char('c' | 'C') => {
                    self.copy_link(url);
                    return Ok(());
                }
                KeyCode::Esc => {
                    if let Some(view) = self.message_view.as_mut() {
                        view.selected_link = None;
                    }
                    return Ok(());
                }
                _ => {}
            }
        }

        // What the message list does with these, done to the open message.
        match key.code {
            KeyCode::Char('y' | 'Y') => {
                self.schedule_archive();
                return Ok(());
            }
            KeyCode::Char('d' | 'D' | '#') | KeyCode::Delete | KeyCode::Backspace => {
                self.schedule_delete();
                return Ok(());
            }
            KeyCode::Char('!') => {
                self.schedule_spam();
                return Ok(());
            }
            KeyCode::Char('m' | 'M') => {
                self.open_move_picker();
                return Ok(());
            }
            KeyCode::Char('l') => {
                self.open_label_picker();
                return Ok(());
            }
            KeyCode::Char('$') => {
                self.commit_scheduled(|_| true);
                return Ok(());
            }
            _ => {}
        }

        if matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            self.open_compose();
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('r') | KeyCode::Char('R')) {
            self.open_reply(ReplyKind::Author)?;
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('a') | KeyCode::Char('A')) {
            self.open_reply(ReplyKind::All)?;
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('f') | KeyCode::Char('F')) {
            self.open_forward()?;
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('s')) {
            let current_id = self.message_view.as_ref().map(|view| view.message_id);
            self.toggle_star();
            if let Some(id) = current_id {
                let starred = self
                    .mailbox
                    .messages
                    .iter()
                    .find(|message| message.id == id)
                    .map(|msg| msg.starred);

                if let Some(starred) = starred
                    && let Some(view) = self.message_view.as_mut()
                    && view.message_id == id
                {
                    view.message.starred = starred;
                }
            }
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('S')) {
            self.open_save_attachment_dialog();
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('U')) {
            self.request_unsubscribe();
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('L')) {
            self.open_link_picker();
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('+') | KeyCode::Char('=')) {
            let current_id = self.message_view.as_ref().map(|view| view.message_id);
            self.mark_selected_important(true);
            if let Some(id) = current_id {
                let important = self
                    .mailbox
                    .messages
                    .iter()
                    .find(|message| message.id == id)
                    .map(|msg| msg.important);

                if let Some(important) = important
                    && let Some(view) = self.message_view.as_mut()
                    && view.message_id == id
                {
                    view.message.important = important;
                }
            }
            return Ok(());
        }

        if matches!(key.code, KeyCode::Char('-')) {
            let current_id = self.message_view.as_ref().map(|view| view.message_id);
            self.mark_selected_important(false);
            if let Some(id) = current_id {
                let important = self
                    .mailbox
                    .messages
                    .iter()
                    .find(|message| message.id == id)
                    .map(|msg| msg.important);

                if let Some(important) = important
                    && let Some(view) = self.message_view.as_mut()
                    && view.message_id == id
                {
                    view.message.important = important;
                }
            }
            return Ok(());
        }

        let Some(view) = self.message_view.as_mut() else {
            return Ok(());
        };

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left => {
                self.message_view = None;
            }
            KeyCode::Char('j') | KeyCode::Char('J') => {
                self.open_adjacent_message(1)?;
            }
            KeyCode::Char('k') | KeyCode::Char('K') => {
                self.open_adjacent_message(-1)?;
            }
            KeyCode::Char('n' | 'N') => self.open_in_thread(1),
            KeyCode::Char('p' | 'P') => self.open_in_thread(-1),
            KeyCode::Tab => view.select_link(!key.modifiers.contains(KeyModifiers::SHIFT)),
            KeyCode::BackTab => view.select_link(false),
            KeyCode::Down => {
                view.scroll_by(1);
            }
            KeyCode::Up => {
                view.scroll_by(-1);
            }
            KeyCode::Char(' ') => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    view.scroll_pages(-1);
                } else {
                    view.scroll_pages(1);
                }
            }
            KeyCode::PageDown => {
                view.scroll_pages(1);
            }
            KeyCode::PageUp => {
                view.scroll_pages(-1);
            }
            KeyCode::Char('h' | 'H') => view.toggle_headers(),
            KeyCode::Char('v') => view.show_next_part(),
            KeyCode::Char('u') => {
                view.unformatted = !view.unformatted;
                view.position = None;
                view.selected_link = None;
            }
            _ => {}
        }

        Ok(())
    }

    fn open_compose(&mut self) {
        // A reply/forward/draft body still on its way would replace this blank
        // message -- and anything typed into it -- the moment it lands.
        self.cancel_compose_bound_load();
        let mut compose = self.new_compose();
        let mut body = Body::default();
        body.offer_signature(self.signature());
        compose.set_body(body);
        self.compose = Some(compose);
        self.message_view = None;
        self.mailbox.status_line = Some("Compose mode active.".to_string());
    }

    /// Open a message with what `mail` says filled in, and `attachments`.
    /// Sending it is up to the user.
    pub(crate) fn compose_message(&mut self, mail: Mailto, attachments: Vec<String>) -> Result<()> {
        self.open_compose();
        let signature = self.signature();
        let Some(compose) = self.compose.as_mut() else {
            return Ok(());
        };
        for (field, text) in [
            (ComposeField::To, mail.to.join(", ")),
            (ComposeField::Cc, mail.cc.join(", ")),
            (ComposeField::Bcc, mail.bcc.join(", ")),
            (ComposeField::Subject, mail.subject),
        ] {
            compose.set_field_text(field, text);
        }
        if !mail.body.is_empty() {
            let paragraphs = draft_paragraphs(&mail.body);
            let mut body = Body::new(Document::new().with_paragraphs(paragraphs));
            body.append_signature(signature);
            compose.set_body(body);
        }
        compose.focus = if compose.to.value.is_empty() {
            ComposeFocus::Field(ComposeField::To)
        } else if compose.subject.value.is_empty() {
            ComposeFocus::Field(ComposeField::Subject)
        } else {
            ComposeFocus::Body
        };
        if attachments.is_empty() {
            return Ok(());
        }
        self.attach_paths(attachments)
    }

    /// Drop a pending load whose result would open the compose view.
    fn cancel_compose_bound_load(&mut self) {
        if self
            .message_loader
            .as_ref()
            .is_some_and(|op| op.purpose != MessageLoadPurpose::View)
        {
            self.current_account_mut().message_loader = None;
        }
    }

    pub(crate) fn save_attachment_dialog(&self) -> Option<&SaveAttachmentDialog> {
        self.save_attachment.as_ref()
    }

    pub(crate) fn save_attachment_attachments(&self) -> &[MessageAttachment] {
        self.message_view
            .as_ref()
            .map(|view| view.content.attachments.as_slice())
            .unwrap_or(&[])
    }

    fn open_save_attachment_dialog(&mut self) {
        let attachments_empty = self
            .message_view
            .as_ref()
            .is_none_or(|view| view.content.attachments.is_empty());
        if attachments_empty {
            if let Some(view) = self.message_view.as_mut() {
                view.info_line = Some("This message has no attachments.".to_string());
            }
            return;
        }

        let folder = default_download_dir().to_string_lossy().into_owned();
        self.save_attachment = Some(SaveAttachmentDialog::new(folder));
    }

    fn close_save_attachment_dialog(&mut self) {
        self.save_attachment = None;
    }

    fn handle_save_attachment_key(&mut self, key: KeyEvent) -> Result<()> {
        let total = self.save_attachment_attachments().len();
        let Some(dialog) = self.save_attachment.as_mut() else {
            return Ok(());
        };

        if dialog.is_busy() {
            if matches!(key.code, KeyCode::Esc) {
                dialog.cancel_operation();
                self.close_save_attachment_dialog();
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Esc => {
                self.close_save_attachment_dialog();
                return Ok(());
            }
            KeyCode::Tab | KeyCode::BackTab => {
                dialog.toggle_focus();
                return Ok(());
            }
            KeyCode::Enter => {
                return self.write_attachment(AttachmentUse::Save);
            }
            KeyCode::Char('o' | 'O')
                if dialog.focus == SaveAttachmentFocus::List && !is_modified_char(&key) =>
            {
                return self.write_attachment(AttachmentUse::Open);
            }
            _ => {}
        }

        match dialog.focus {
            SaveAttachmentFocus::Folder => match key.code {
                KeyCode::Left => {
                    dialog.folder.move_left();
                }
                KeyCode::Right => {
                    dialog.folder.move_right();
                }
                KeyCode::Home => {
                    dialog.folder.move_home();
                }
                KeyCode::End => {
                    dialog.folder.move_end();
                }
                KeyCode::Backspace if dialog.folder.backspace() => {
                    dialog.clear_status();
                }
                KeyCode::Backspace => {}
                KeyCode::Delete if dialog.folder.delete() => {
                    dialog.clear_status();
                }
                KeyCode::Delete => {}
                KeyCode::Up => {
                    dialog.focus = SaveAttachmentFocus::List;
                }
                KeyCode::Down => {
                    dialog.focus = SaveAttachmentFocus::List;
                }
                KeyCode::Char(ch) => {
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        || key.modifiers.contains(KeyModifiers::ALT)
                    {
                        return Ok(());
                    }
                    if dialog.folder.insert(ch) {
                        dialog.clear_status();
                    }
                }
                _ => {}
            },
            SaveAttachmentFocus::List => match key.code {
                KeyCode::Up => {
                    if dialog.selected > 0 {
                        dialog.selected -= 1;
                        dialog.clear_status();
                    } else {
                        dialog.focus = SaveAttachmentFocus::Folder;
                    }
                }
                KeyCode::Down => {
                    if dialog.selected + 1 < total {
                        dialog.selected += 1;
                        dialog.clear_status();
                    } else {
                        dialog.focus = SaveAttachmentFocus::Folder;
                    }
                }
                KeyCode::Home => {
                    dialog.selected = 0;
                }
                KeyCode::End => {
                    dialog.selected = total.saturating_sub(1);
                }
                _ => {}
            },
        }

        Ok(())
    }

    /// Write the selected attachment to the folder in the dialog or, to open
    /// it, to a private one of Elma's own.
    fn write_attachment(&mut self, purpose: AttachmentUse) -> Result<()> {
        if self
            .save_attachment
            .as_ref()
            .is_some_and(|dialog| dialog.is_busy())
        {
            return Ok(());
        }

        let (folder_text, selected) = match self.save_attachment.as_ref() {
            Some(dialog) => (dialog.folder.value.clone(), dialog.selected),
            None => return Ok(()),
        };

        // Clone only the attachment we are about to write; cloning the whole
        // vector would copy every other attachment's bytes as well.
        let selected_attachment = self.message_view.as_ref().and_then(|view| {
            let attachments = &view.content.attachments;
            let idx = selected.min(attachments.len().saturating_sub(1));
            attachments.get(idx).map(|att| (idx, att.clone()))
        });

        let Some((idx, attachment)) = selected_attachment else {
            self.close_save_attachment_dialog();
            return Ok(());
        };

        let folder = match purpose {
            AttachmentUse::Save => expand_user_path(&folder_text),
            AttachmentUse::Open => match self.opened_files_folder() {
                Ok(folder) => folder,
                Err(err) => {
                    if let Some(dialog) = self.save_attachment.as_mut() {
                        dialog.set_status(format!("Cannot create a temporary folder: {err}"));
                    }
                    return Ok(());
                }
            },
        };
        let base_name = attachment
            .filename
            .as_deref()
            .map(sanitize_filename)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| fallback_attachment_name(idx, &attachment.mime_type));

        let backend = Arc::clone(&self.backend);
        let (tx, rx) = std::sync::mpsc::channel::<Result<WrittenAttachment, String>>();
        let cancel = Arc::new(AtomicBool::new(false));

        let filename_for_op = base_name.clone();
        let worker_cancel = Arc::clone(&cancel);
        thread::spawn(move || {
            let result = (|| -> Result<WrittenAttachment, String> {
                let bytes = match attachment.data {
                    Some(bytes) => bytes,
                    None => match attachment.blob_id.as_deref() {
                        Some(blob_id) => backend
                            .fetch_attachment_blob(blob_id)
                            .map_err(|err| format!("Failed to download attachment: {err:#}"))?,
                        None => {
                            return Err("Attachment content is not available.".to_string());
                        }
                    },
                };

                // Last chance to bail out: the download may have taken a while
                // and the user may have dismissed the dialog meanwhile.
                if worker_cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled.".to_string());
                }

                fs::create_dir_all(&folder)
                    .map_err(|err| format!("Cannot create folder '{}': {err}", folder.display()))?;

                let target = unique_path_in(&folder, &base_name);
                match purpose {
                    AttachmentUse::Save => fs::write(&target, &bytes),
                    AttachmentUse::Open => write_private_file(&target, &bytes),
                }
                .map_err(|err| format!("Failed to write '{}': {err}", target.display()))?;
                Ok(WrittenAttachment {
                    is_program: is_program(&target, &attachment.mime_type, &bytes),
                    path: target,
                })
            })();
            let _ = tx.send(result);
        });

        if let Some(dialog) = self.save_attachment.as_mut() {
            dialog.clear_status();
            dialog.operation = Some(SaveAttachmentOperation {
                purpose,
                receiver: rx,
                started: Instant::now(),
                filename: filename_for_op,
                cancel,
            });
        }

        Ok(())
    }

    /// The folder for attachments that are opened, created on first use.
    fn opened_files_folder(&mut self) -> io::Result<PathBuf> {
        if let Some(folder) = &self.opened_files {
            return Ok(folder.path().to_path_buf());
        }
        let folder = private_temp_dir()?;
        let path = folder.path().to_path_buf();
        self.opened_files = Some(folder);
        Ok(path)
    }

    fn open_written_attachment(&mut self, path: &std::path::Path) {
        let name = file_name_of(path);
        let status = match (self.opener)(path.as_os_str()) {
            Ok(()) => format!("Opened {name}"),
            Err(err) => format!("Cannot open {name}: {err}"),
        };
        if let Some(dialog) = self.save_attachment.as_mut() {
            dialog.set_status(status);
        }
    }

    /// Have `opener` open files and addresses, instead of the system.
    ///
    /// For the test harness, which the demo example compiles into itself.
    #[cfg(any(test, feature = "recorder"))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_opener(&mut self, opener: Opener) {
        self.opener = opener;
    }

    /// Have `clipboard` take what is copied, for the test harness as well.
    #[cfg(any(test, feature = "recorder"))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_clipboard(&mut self, clipboard: Clipboard) {
        self.clipboard = clipboard;
    }

    fn poll_save_attachment_operation(&mut self) {
        let Some(dialog) = self.save_attachment.as_mut() else {
            return;
        };
        let Some(op) = dialog.operation.as_ref() else {
            return;
        };

        let purpose = op.purpose;
        match op.receiver.try_recv() {
            Ok(Ok(written)) => {
                dialog.operation = None;
                match purpose {
                    AttachmentUse::Save => {
                        dialog.set_status(format!("Saved to {}", written.path.display()));
                    }
                    AttachmentUse::Open if written.is_program => {
                        let name = shortened(&file_name_of(&written.path), 35);
                        self.confirmation = Some(PendingConfirmation {
                            kind: Confirmation::OpenAttachment(written.path),
                            question: format!("'{name}' is a program. Open it anyway?"),
                        });
                    }
                    AttachmentUse::Open => self.open_written_attachment(&written.path),
                }
            }
            Ok(Err(err)) => {
                dialog.operation = None;
                dialog.set_status(err);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                dialog.operation = None;
                dialog.set_status("Download worker exited unexpectedly.");
            }
        }
    }

    /// Start a background load of `message`'s body.
    ///
    /// Nothing here touches the network on the UI thread: the worker fetches the
    /// body and, for compose-bound loads, the attachment bytes that backends
    /// like JMAP only hand out as blob pointers.  [`Self::poll_message_loader`]
    /// picks the result up on a later tick.
    ///
    /// Moving on to another message supersedes the request, but the worker
    /// cannot be cancelled -- it runs to completion and its result is dropped
    /// when the channel goes away.  Backends serialise their own I/O, so this
    /// costs at most one redundant fetch.
    fn begin_message_load(
        &mut self,
        message: Message,
        purpose: MessageLoadPurpose,
        mut cached: Option<MessageContent>,
    ) {
        // Repeating the keystroke that started a load should not start a second.
        if self
            .message_loader
            .as_ref()
            .is_some_and(|op| op.message.id == message.id && op.purpose == purpose)
        {
            return;
        }

        let needs_attachments = purpose.needs_attachments();

        // With the body already in hand and no attachment bytes to fetch there
        // is nothing to wait for.  Replying to the message on screen is the
        // common case and should not cost a tick of latency.
        if !needs_attachments && let Some(content) = cached.take() {
            self.deliver_loaded_message(
                message,
                purpose,
                LoadedMessage {
                    content,
                    attachments: Vec::new(),
                    unavailable: 0,
                },
            );
            return;
        }

        let backend = Arc::clone(&self.backend);
        let message_id = message.id;
        let (sender, receiver) = std::sync::mpsc::channel();

        thread::spawn(move || {
            let result = (|| -> Result<LoadedMessage, String> {
                let content = match cached {
                    Some(content) => content,
                    None => backend
                        .load_message(message_id)
                        .map_err(|err| format!("{err:#}"))?,
                };
                let (attachments, unavailable) = if needs_attachments {
                    restore_compose_attachments(backend.as_ref(), &content)
                } else {
                    (Vec::new(), 0)
                };
                Ok(LoadedMessage {
                    content,
                    attachments,
                    unavailable,
                })
            })();
            let _ = sender.send(result);
        });

        let label = message_load_label(purpose, &message);
        self.current_account_mut().message_loader = Some(MessageLoadOperation {
            message,
            purpose,
            receiver,
            started: Instant::now(),
            label,
        });
    }

    fn poll_message_loader(&mut self) {
        let result = {
            let Some(op) = self.message_loader.as_ref() else {
                return;
            };
            match op.receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    Err("the loader thread exited unexpectedly".to_string())
                }
            }
        };

        let Some(op) = self.current_account_mut().message_loader.take() else {
            return;
        };
        self.finish_message_load(op, result);
    }

    fn finish_message_load(
        &mut self,
        op: MessageLoadOperation,
        result: Result<LoadedMessage, String>,
    ) {
        let loaded = match result {
            Ok(loaded) => loaded,
            Err(err) => {
                let text = format!("Failed to load message: {err}");
                if let Some(view) = self.message_view.as_mut() {
                    view.info_line = Some(text.clone());
                }
                self.mailbox.status_line = Some(text);
                return;
            }
        };

        self.deliver_loaded_message(op.message, op.purpose, loaded);
    }

    /// Hand a loaded body to whatever asked for it.
    fn deliver_loaded_message(
        &mut self,
        message: Message,
        purpose: MessageLoadPurpose,
        loaded: LoadedMessage,
    ) {
        self.sync_attachment_indicator(message.id, marks_as_having_attachments(&loaded.content));

        if purpose == MessageLoadPurpose::View {
            self.show_loaded_message(message.id, loaded.content);
            return;
        }

        let security = loaded.content.security.clone();

        match purpose {
            MessageLoadPurpose::View => unreachable!("handled above"),
            MessageLoadPurpose::Reply(kind) => {
                self.show_reply_compose(&message, &loaded.content, kind);
            }
            MessageLoadPurpose::Forward => {
                self.show_forward_compose(&message, loaded);
            }
            MessageLoadPurpose::Draft => {
                self.show_draft_compose(&message, loaded);
            }
        }
        self.inherit_protection(security.as_ref(), purpose == MessageLoadPurpose::Draft);
    }

    /// Start a reply, forward or reopened draft protected the way the message
    /// it comes from was.
    ///
    /// Text that arrived encrypted goes back out encrypted -- quoting it in
    /// the clear would undo what the sender did -- and a signed message is
    /// answered signed.  A draft is encrypted exactly when it was stored
    /// encrypted, which is when it was meant to go out that way.
    fn inherit_protection(&mut self, security: Option<&SecurityInfo>, draft: bool) {
        let Some(compose) = self.compose.as_mut() else {
            return;
        };
        let Some(mut choice) = compose.pgp() else {
            return;
        };
        let encrypted = security.is_some_and(SecurityInfo::was_encrypted);
        let signed = security.is_some_and(|info| !info.signatures.is_empty());
        if draft {
            choice.encrypt = encrypted;
        } else {
            choice.encrypt |= encrypted;
            choice.sign |= signed;
        }
        compose.set_pgp(choice);
    }

    /// Start loading the message on screen -- the selected one, outside the
    /// viewer -- so compose can be seeded from it.
    fn begin_compose_from_selected(&mut self, purpose: MessageLoadPurpose) {
        let Some(message) = self.message_to_read().cloned() else {
            self.explain_missing_target();
            return;
        };

        // The open viewer already holds the body, so reuse it; only blob-backed
        // attachments then still need the network.
        let cached = self
            .message_view
            .as_ref()
            .filter(|view| view.message_id == message.id)
            .map(|view| view.content.clone());

        self.begin_message_load(message, purpose, cached);
    }

    fn open_reply(&mut self, kind: ReplyKind) -> Result<()> {
        self.begin_compose_from_selected(MessageLoadPurpose::Reply(kind));
        Ok(())
    }

    fn show_reply_compose(&mut self, message: &Message, content: &MessageContent, kind: ReplyKind) {
        let mut compose = self.new_compose();
        compose.when_sent = Some(Action::new(ActionType::MarkAsAnswered, message.id));
        let subject = prefix_subject(&message.subject, "Re:");
        compose.set_field_text(ComposeField::Subject, subject);

        let signature = self.signature();
        let reply_body = build_reply_body(content, &message.sender, message.sent, signature);
        compose.set_body(reply_body);
        compose.set_focus(ComposeFocus::Body);
        compose.start_reply(ReplyContext::new(
            message,
            content,
            self.backend.own_addresses(),
            kind,
        ));

        self.compose = Some(compose);
        self.message_view = None;
        self.mailbox.status_line = Some(reply_status_line(kind, &message.subject));
    }

    /// Ctrl+R in compose: readdress the reply to the next kind.
    fn switch_reply_kind(&mut self) {
        let Some(compose) = self.compose.as_mut() else {
            return;
        };
        let Some(kind) = compose.switch_reply_kind() else {
            return;
        };
        if let Some(reply) = compose.reply.as_ref() {
            self.mailbox.status_line = Some(reply_status_line(kind, &reply.message.subject));
        }
    }

    fn open_forward(&mut self) -> Result<()> {
        self.begin_compose_from_selected(MessageLoadPurpose::Forward);
        Ok(())
    }

    fn show_forward_compose(&mut self, message: &Message, loaded: LoadedMessage) {
        let mut compose = self.new_compose();
        compose.when_sent = Some(Action::new(ActionType::MarkAsForwarded, message.id));
        let subject = prefix_subject(&message.subject, "Fwd:");
        compose.set_field_text(ComposeField::Subject, subject);
        compose.set_body(build_forward_body(
            &loaded.content,
            message,
            self.signature(),
        ));
        compose.set_attachments(loaded.attachments);
        compose.set_focus(ComposeFocus::Body);

        self.compose = Some(compose);
        self.message_view = None;
        self.mailbox.status_line = Some(draft_status_line(
            &format!("Forwarding '{}'.", message.subject),
            loaded.unavailable,
        ));
    }

    fn handle_compose_key(&mut self, key: KeyEvent) -> Result<()> {
        if self.handle_suggestion_key(&key) {
            return Ok(());
        }
        let input = |app: &Self| app.compose.as_ref().and_then(ComposeState::recipient_input);
        let before = input(self);
        self.handle_compose_view_key(key)?;

        let after = input(self);
        if before == after {
            return Ok(());
        }
        let text = |input: Option<(ComposeField, String, usize)>| input.map(|(_, text, _)| text);
        let edited = before.as_ref().map(|input| input.0) == after.as_ref().map(|input| input.0)
            && text(before) != text(after);
        let contacts = self
            .compose
            .as_ref()
            .is_some_and(|compose| edited && compose.contacts.is_none())
            .then(|| self.contacts());
        if let Some(compose) = self.compose.as_mut() {
            if contacts.is_some() {
                compose.contacts = contacts;
            }
            if edited {
                compose.update_suggestions();
            } else {
                compose.suggestions = Suggestions::default();
            }
        }
        Ok(())
    }

    /// Everyone there is to suggest as a recipient.
    fn contacts(&self) -> Vec<Contact> {
        let people = self
            .accounts
            .iter()
            .flat_map(|account| &account.mailbox.messages)
            .flat_map(|message| std::iter::once(&message.sender).chain(&message.recipients))
            .map(String::as_str);
        self.address_book.contacts(people)
    }

    /// Whether `key` was meant for the suggested recipients.
    fn handle_suggestion_key(&mut self, key: &KeyEvent) -> bool {
        if self.outgoing.is_some() {
            return false;
        }
        let Some(compose) = self.compose.as_mut() else {
            return false;
        };
        let suggestions = &mut compose.suggestions;
        let count = suggestions.recipients.len();
        if count == 0 {
            return false;
        }
        match key.code {
            KeyCode::Down => {
                let next = suggestions.selected.map_or(0, |selected| selected + 1);
                suggestions.selected = Some(next.min(count - 1));
                true
            }
            KeyCode::Up => {
                suggestions.selected = suggestions
                    .selected
                    .and_then(|selected| selected.checked_sub(1));
                true
            }
            KeyCode::Enter | KeyCode::Tab => compose.accept_suggestion(),
            KeyCode::Esc => {
                *suggestions = Suggestions::default();
                true
            }
            _ => false,
        }
    }

    fn handle_compose_view_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return Ok(());
        }

        // The backend already has this message: editing it now would change
        // something in flight, and cancelling would throw away text that is
        // still needed if the submission fails.  The progress line explains the
        // wait; every other key is ignored until the worker reports back.
        if self.outgoing.is_some() {
            return Ok(());
        }

        let Some(compose) = self.compose.as_mut() else {
            return Ok(());
        };

        if compose.is_asking_about_large_attachment() {
            return self.handle_large_attachment_key(key);
        }

        if compose.is_attachment_prompt_active() {
            return self.handle_attachment_prompt_key(key);
        }

        match key.code {
            KeyCode::Esc => {
                self.request_cancel_compose();
                return Ok(());
            }
            KeyCode::Char('r' | 'R') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.switch_reply_kind();
                return Ok(());
            }
            KeyCode::Char('x' | 'X') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return self.submit_outgoing(OutgoingKind::Send);
            }
            KeyCode::Char('t' | 'T') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let plain = compose.toggle_plain_text();
                compose.set_status(if plain {
                    "Sending plain text only."
                } else {
                    "Sending HTML along with the plain text."
                });
                return Ok(());
            }
            KeyCode::Tab => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    compose.focus_prev();
                } else {
                    compose.focus_next();
                }
                return Ok(());
            }
            KeyCode::BackTab => {
                compose.focus_prev();
                return Ok(());
            }
            KeyCode::F(1) => {
                self.open_help();
                return Ok(());
            }
            // Text, where there is a field to type it into.
            KeyCode::Char('?')
                if !is_modified_char(&key)
                    && !matches!(compose.focus(), ComposeFocus::Field(_)) =>
            {
                self.open_help();
                return Ok(());
            }
            _ => {}
        }

        match compose.focus() {
            ComposeFocus::Field(field) => match key.code {
                KeyCode::Up => {
                    compose.focus_prev();
                    return Ok(());
                }
                KeyCode::Down => {
                    compose.focus_next();
                    return Ok(());
                }
                KeyCode::Enter => {
                    compose.focus_next();
                    return Ok(());
                }
                KeyCode::Left => {
                    let _ = compose.field_state_mut(field).move_left();
                    return Ok(());
                }
                KeyCode::Right => {
                    let _ = compose.field_state_mut(field).move_right();
                    return Ok(());
                }
                KeyCode::Home => {
                    let _ = compose.field_state_mut(field).move_home();
                    return Ok(());
                }
                KeyCode::End => {
                    let _ = compose.field_state_mut(field).move_end();
                    return Ok(());
                }
                KeyCode::Backspace => {
                    if compose.field_state_mut(field).backspace() {
                        compose.clear_status();
                    }
                    return Ok(());
                }
                KeyCode::Delete => {
                    if compose.field_state_mut(field).delete() {
                        compose.clear_status();
                    }
                    return Ok(());
                }
                KeyCode::Char(ch) => {
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        || key.modifiers.contains(KeyModifiers::ALT)
                    {
                        return Ok(());
                    }

                    if compose.field_state_mut(field).insert(ch) {
                        compose.clear_status();
                    }
                    return Ok(());
                }
                _ => {}
            },
            ComposeFocus::Security(toggle) => match key.code {
                KeyCode::Up => {
                    compose.set_focus(ComposeFocus::Field(ComposeField::Subject));
                    return Ok(());
                }
                KeyCode::Down => {
                    compose.focus = ComposeFocus::Security(SecurityToggle::Encrypt);
                    compose.focus_next();
                    return Ok(());
                }
                KeyCode::Left => {
                    compose.set_focus(ComposeFocus::Security(SecurityToggle::Sign));
                    return Ok(());
                }
                KeyCode::Right => {
                    compose.set_focus(ComposeFocus::Security(SecurityToggle::Encrypt));
                    return Ok(());
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    compose.toggle_security(toggle);
                    return Ok(());
                }
                KeyCode::Char('s' | 'S') => {
                    compose.set_focus(ComposeFocus::Security(SecurityToggle::Sign));
                    compose.toggle_security(SecurityToggle::Sign);
                    return Ok(());
                }
                KeyCode::Char('e' | 'E') => {
                    compose.set_focus(ComposeFocus::Security(SecurityToggle::Encrypt));
                    compose.toggle_security(SecurityToggle::Encrypt);
                    return Ok(());
                }
                _ => {}
            },
            ComposeFocus::Attachments => match key.code {
                KeyCode::Up => {
                    if !compose.select_attachment_prev() {
                        compose.focus_prev();
                    }
                    return Ok(());
                }
                KeyCode::Down => {
                    if !compose.select_attachment_next() {
                        compose.focus_next();
                    }
                    return Ok(());
                }
                KeyCode::Home => {
                    compose.select_attachment_first();
                    return Ok(());
                }
                KeyCode::End => {
                    compose.select_attachment_last();
                    return Ok(());
                }
                KeyCode::Delete | KeyCode::Backspace => {
                    if let Some(removed) = compose.remove_selected_attachment() {
                        compose.set_status(format!("Removed attachment '{}'.", removed.filename));
                    }
                    return Ok(());
                }
                _ => {}
            },
            ComposeFocus::Body => match key.code {
                KeyCode::Up => {
                    compose.focus_prev();
                    return Ok(());
                }
                KeyCode::Down => {
                    compose.focus_next();
                    return Ok(());
                }
                KeyCode::PageDown => {
                    compose.scroll_body_pages(1);
                    return Ok(());
                }
                KeyCode::PageUp => {
                    compose.scroll_body_pages(-1);
                    return Ok(());
                }
                KeyCode::Enter => {
                    return self.edit_compose_body();
                }
                KeyCode::Char('e' | 'E') => {
                    return self.edit_compose_body();
                }
                _ => {}
            },
            ComposeFocus::Button(button) => match key.code {
                KeyCode::Left => {
                    compose.focus_button_prev();
                    return Ok(());
                }
                KeyCode::Right => {
                    compose.focus_button_next();
                    return Ok(());
                }
                KeyCode::Up => {
                    compose.set_focus(ComposeFocus::Body);
                    return Ok(());
                }
                KeyCode::Down => {
                    return Ok(());
                }
                KeyCode::Enter => {
                    return self.activate_compose_button(button);
                }
                KeyCode::Char(ch) => {
                    let target = match ch {
                        'a' | 'A' => Some(ComposeButton::Attach),
                        'c' | 'C' => Some(ComposeButton::Cancel),
                        'e' | 'E' => Some(ComposeButton::Edit),
                        'd' | 'D' => Some(ComposeButton::Draft),
                        's' | 'S' => Some(ComposeButton::Send),
                        _ => None,
                    };
                    if let Some(target) = target {
                        return self.activate_compose_button(target);
                    }
                }
                _ => {}
            },
        }

        Ok(())
    }

    fn activate_compose_button(&mut self, button: ComposeButton) -> Result<()> {
        match button {
            ComposeButton::Attach => {
                self.open_attach_prompt();
                Ok(())
            }
            ComposeButton::Cancel => {
                self.request_cancel_compose();
                Ok(())
            }
            ComposeButton::Edit => self.edit_compose_body(),
            ComposeButton::Draft => self.submit_outgoing(OutgoingKind::Draft),
            ComposeButton::Send => self.submit_outgoing(OutgoingKind::Send),
        }
    }

    fn open_attach_prompt(&mut self) {
        if let Some(compose) = self.compose.as_mut() {
            compose.clear_status();
            compose.open_attachment_prompt();
        }
    }

    /// Answer the question about an oversized file.
    ///
    /// Nothing else in compose responds until it is answered: attaching reads
    /// the whole file into the message, which is exactly the decision being
    /// asked about.  Keys that mean neither yes nor no are ignored rather than
    /// guessed at.
    fn handle_large_attachment_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y' | 'Y') => self.answer_large_attachment(true),
            KeyCode::Esc | KeyCode::Char('n' | 'N') => self.answer_large_attachment(false),
            _ => Ok(()),
        }
    }

    fn handle_attachment_prompt_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(compose) = self.compose.as_mut() else {
            return Ok(());
        };

        match key.code {
            KeyCode::Esc => {
                compose.close_attachment_prompt();
                return Ok(());
            }
            KeyCode::Enter => {
                let path_text = compose
                    .attachment_prompt()
                    .map(|(value, _)| value.trim().to_string())
                    .unwrap_or_default();
                if path_text.is_empty() {
                    compose.close_attachment_prompt();
                    return Ok(());
                }
                compose.close_attachment_prompt();
                return self.attach_paths(vec![path_text]);
            }
            KeyCode::Left => {
                if let Some(state) = compose.attachment_prompt_mut() {
                    state.move_left();
                }
                return Ok(());
            }
            KeyCode::Right => {
                if let Some(state) = compose.attachment_prompt_mut() {
                    state.move_right();
                }
                return Ok(());
            }
            KeyCode::Home => {
                if let Some(state) = compose.attachment_prompt_mut() {
                    state.move_home();
                }
                return Ok(());
            }
            KeyCode::End => {
                if let Some(state) = compose.attachment_prompt_mut() {
                    state.move_end();
                }
                return Ok(());
            }
            KeyCode::Backspace => {
                if let Some(state) = compose.attachment_prompt_mut() {
                    state.backspace();
                }
                return Ok(());
            }
            KeyCode::Delete => {
                if let Some(state) = compose.attachment_prompt_mut() {
                    state.delete();
                }
                return Ok(());
            }
            KeyCode::Char(ch) => {
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT)
                {
                    return Ok(());
                }
                if let Some(state) = compose.attachment_prompt_mut() {
                    state.insert(ch);
                }
                return Ok(());
            }
            _ => {}
        }

        Ok(())
    }

    /// Attach every path in `paths`, asking about the large ones on the way.
    ///
    /// The single entry point for attaching, whether the paths came from the
    /// prompt or from a terminal drop.
    fn attach_paths(&mut self, paths: Vec<String>) -> Result<()> {
        if let Some(compose) = self.compose.as_mut() {
            // Dropping onto the open prompt answers the question it was asking.
            compose.close_attachment_prompt();
            compose.attach = AttachBatch {
                queue: paths.into(),
                ..AttachBatch::default()
            };
        }
        self.drain_attach_queue()
    }

    /// Attach queued files until one needs the user's say-so, or the batch ends.
    fn drain_attach_queue(&mut self) -> Result<()> {
        while let Some(path) = self
            .compose
            .as_mut()
            .and_then(|compose| compose.attach.queue.pop_front())
        {
            // A file that cannot be measured is left to the read below, which
            // reports why in the status line instead of guessing here.
            let size = fs::metadata(expand_user_path(&path)).map_or(0, |meta| meta.len());
            if size >= LARGE_ATTACHMENT_BYTES {
                if let Some(compose) = self.compose.as_mut() {
                    compose.attach.asking = Some((path, size));
                }
                return Ok(());
            }

            self.attach_file_from_path(&path)?;
        }

        self.finish_attach_batch();
        Ok(())
    }

    /// Take the answer to the question [`Self::drain_attach_queue`] parked on,
    /// then carry on with the rest of the batch.
    fn answer_large_attachment(&mut self, attach: bool) -> Result<()> {
        let Some((path, size)) = self
            .compose
            .as_mut()
            .and_then(|compose| compose.attach.asking.take())
        else {
            return Ok(());
        };

        if attach {
            self.attach_file_from_path(&path)?;
        } else if let Some(compose) = self.compose.as_mut() {
            let name = expand_user_path(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or(path);
            compose.attach.declined += 1;
            compose.set_status(format!(
                "Skipped '{name}' ({}).",
                format_size(size as usize).trim()
            ));
        }

        self.drain_attach_queue()
    }

    /// Report what a batch did, once nothing is left to ask about.
    ///
    /// A batch that handled a single file has already said so in its own words,
    /// naming the file; only a drop of several needs summarising.
    fn finish_attach_batch(&mut self) {
        let Some(compose) = self.compose.as_mut() else {
            return;
        };
        let batch = std::mem::take(&mut compose.attach);
        if batch.attached + batch.declined < 2 {
            return;
        }

        let mut status = match batch.attached {
            0 => String::new(),
            n => format!("Attached {n} files ({}).", format_size(batch.bytes).trim()),
        };
        if batch.declined > 0 {
            if !status.is_empty() {
                status.push(' ');
            }
            status.push_str(&format!("Skipped {}.", batch.declined));
        }
        compose.set_status(status);
    }

    /// Read `path_text` and add it to the compose attachment list.
    ///
    /// Returns whether an attachment was added; failures are reported in the
    /// compose status line.
    fn attach_file_from_path(&mut self, path_text: &str) -> Result<bool> {
        let Some(compose) = self.compose.as_mut() else {
            return Ok(false);
        };

        let path = expand_user_path(path_text);
        let data = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                compose.set_status(format!("Failed to attach '{}': {err}", path.display()));
                return Ok(false);
            }
        };

        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let mime_type = guess_mime_type(&path);
        let size = data.len();

        let attachment = OutgoingAttachment {
            filename: filename.clone(),
            mime_type,
            data,
        };
        compose.add_attachment(attachment);
        compose.attach.attached += 1;
        compose.attach.bytes += size;
        compose.set_status(format!(
            "Attached '{filename}' ({}).",
            format_size(size).trim()
        ));
        Ok(true)
    }

    /// Handle a bracketed-paste payload.
    ///
    /// A paste that is really a drag-and-drop of files becomes attachments;
    /// anything else is typed into whichever text input currently has focus.
    /// Bracketed paste is enabled terminal-wide, so this is the *only* path by
    /// which pasted text reaches any field -- dropping it here means the paste
    /// silently disappears.
    pub(crate) fn handle_paste_text(&mut self, text: &str) -> Result<()> {
        // A passphrase pasted from a password manager goes to the prompt,
        // and nowhere else.
        if let Some(prompt) = self.passphrase.as_mut() {
            prompt.input.push_str(text.trim_end_matches(['\r', '\n']));
            return Ok(());
        }

        // Compose is locked while the backend has the message; see handle_compose_key.
        if self.outgoing.is_some() || self.help.is_some() || self.piped_message.is_some() {
            return Ok(());
        }

        // A question about an oversized file owns the compose view until it is
        // answered; a paste arriving now has nowhere to go.
        if self
            .compose
            .as_ref()
            .is_some_and(|compose| compose.is_asking_about_large_attachment())
        {
            return Ok(());
        }

        if self.compose.is_some()
            && self.save_attachment.is_none()
            && let Some(paths) = dropped_file_paths(text)
        {
            return self.attach_paths(paths);
        }

        if let Some(picker) = self.folder_picker.as_mut() {
            if picker.query.insert_str(text) {
                picker.refilter();
            }
            return Ok(());
        }

        if let Some(prompt) = self.message_prompt.as_mut() {
            prompt.input.insert_str(text);
            return Ok(());
        }

        if let Some(dialog) = self.save_attachment.as_mut() {
            if !dialog.is_busy()
                && matches!(dialog.focus, SaveAttachmentFocus::Folder)
                && dialog.folder.insert_str(text)
            {
                dialog.clear_status();
            }
            return Ok(());
        }

        if let Some(compose) = self.compose.as_mut() {
            compose.suggestions = Suggestions::default();
            if let Some(prompt) = compose.attachment_prompt_mut() {
                prompt.insert_str(text);
                return Ok(());
            }

            match compose.focus() {
                ComposeFocus::Field(field) => {
                    if compose.field_state_mut(field).insert_str(text) {
                        compose.clear_status();
                    }
                }
                _ => {
                    compose.set_status(
                        "Pasted text goes into the header fields; press Enter on the body to edit it in your editor."
                            .to_string(),
                    );
                }
            }
            return Ok(());
        }

        if self.search.as_ref().is_some_and(|search| search.focused) {
            if let Some(search) = self.search.as_mut() {
                search.input.insert_str(text);
            }
            self.rearrange();
        }

        Ok(())
    }

    fn edit_compose_body(&mut self) -> Result<()> {
        // A draft may have none, and for others it may not have been known yet.
        let signature = self.signature();
        if let Some(compose) = self.compose.as_mut() {
            let mut body = compose.body.clone();
            if compose.is_editing_draft() {
                body.allow_signature(signature);
            } else {
                body.offer_signature(signature);
            }
            compose.assign_body(body);
        }

        let format = self.editor.format;
        let source = match self.compose.as_ref() {
            Some(compose) => match compose.text_to_edit(format) {
                Ok(content) => content,
                Err(err) => {
                    if let Some(compose) = self.compose.as_mut() {
                        compose.set_status(format!("Failed to prepare editor content: {err}"));
                    }
                    return Ok(());
                }
            },
            None => return Ok(()),
        };

        let editor_command = editor_command([
            self.editor.command.clone(),
            env::var("VISUAL").ok(),
            env::var("EDITOR").ok(),
        ]);
        let mut argv =
            shell_split(&editor_command).unwrap_or_else(|_| vec![editor_command.clone()]);
        if argv.is_empty() {
            argv.push(editor_command);
        }

        let mut temp_file = match editor_temp_file(format) {
            Ok(file) => file,
            Err(err) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.set_status(format!("Failed to create temp file: {err}"));
                }
                return Ok(());
            }
        };

        if let Err(err) = temp_file.write_all(source.as_bytes()) {
            if let Some(compose) = self.compose.as_mut() {
                compose.set_status(format!("Failed to write temp file: {err}"));
            }
            return Ok(());
        }

        if let Err(err) = temp_file.flush() {
            if let Some(compose) = self.compose.as_mut() {
                compose.set_status(format!("Failed to flush temp file: {err}"));
            }
            return Ok(());
        }

        let temp_path: PathBuf = temp_file.path().to_path_buf();

        let mut command = match argv.split_first() {
            Some((program, args)) => {
                let mut command = Command::new(program);
                command.args(args);
                command
            }
            None => Command::new("vi"),
        };
        command.arg(&temp_path);

        let editor_status = self.run_editor_command(&mut io::stdout(), &mut command);

        let status = match editor_status {
            Ok(status) => status,
            Err(err) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.set_status(format!("Failed to launch editor: {err}"));
                }
                return Ok(());
            }
        };

        if !status.success() {
            if let Some(compose) = self.compose.as_mut() {
                compose.set_status("Editor cancelled message update.");
            }
            return Ok(());
        }

        let edited = match fs::read_to_string(&temp_path) {
            Ok(contents) => contents,
            Err(err) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.set_status(format!("Failed to read editor output: {err}"));
                }
                return Ok(());
            }
        };

        if let Some(compose) = self.compose.as_mut() {
            match compose.update_body(&edited, format) {
                Ok(()) => {
                    compose.clear_status();
                    compose.set_status("Message updated.");
                    compose.set_focus(ComposeFocus::Body);
                }
                Err(err) => {
                    compose.set_status(format!("{err}"));
                }
            }
        }

        Ok(())
    }

    /// Run the editor with the terminal handed over to it, then take it back.
    ///
    /// The renderer owns modes the editor cannot be expected to leave the
    /// way it found them: raw mode, the alternate screen, bracketed
    /// paste, and the mouse unless that is turned off.
    /// The editor needs a cooked terminal on the main screen to be usable at
    /// all, and it draws over whatever the renderer had put there.  Bracketed
    /// paste is the subtle one -- it is a terminal mode rather than a termios
    /// flag, so restoring raw mode does not bring it back, and vim, neovim and
    /// emacs all emit the disable sequence when they exit whether or not they
    /// turned it on themselves.  Losing it means
    /// [`Event::Paste`](crossterm::event::Event::Paste) never arrives again,
    /// and [`Self::handle_paste_text`] is the only route by which a terminal
    /// file drop becomes an attachment.
    ///
    /// Every mode has to be restored on every path out, including a child that
    /// exits non-zero and an editor that never launches at all.  Failures to
    /// restore go unreported on purpose: the terminal they would be reported on
    /// is the one that just failed.
    fn run_editor_command<W: Write>(
        &mut self,
        terminal: &mut W,
        command: &mut Command,
    ) -> io::Result<ExitStatus> {
        // Hand over a terminal in the state a child expects to find one:
        // cooked, on the main screen, with a cursor it can see.
        let _ = disable_raw_mode();
        if self.mouse {
            let _ = execute!(terminal, ReleaseMouse);
        }
        let _ = execute!(terminal, DisableBracketedPaste, LeaveAlternateScreen, Show);

        let status = command.status();

        let _ = enable_raw_mode();
        let _ = execute!(terminal, EnterAlternateScreen, EnableBracketedPaste);
        if self.mouse {
            let _ = execute!(terminal, CaptureMouse);
        }

        // Re-entering the alternate screen clears it, so the renderer's record
        // of what is on screen is now wrong in every cell.
        self.needs_full_redraw = true;

        status
    }

    /// Close compose, asking first if that would throw away anything written.
    fn request_cancel_compose(&mut self) {
        let Some(compose) = self.compose.as_ref() else {
            return;
        };
        if !compose.has_content() {
            self.cancel_compose();
            return;
        }
        let question = if compose.is_editing_draft() {
            "Discard your changes to this draft?"
        } else {
            "Discard this message?"
        };
        self.confirmation = Some(PendingConfirmation {
            kind: Confirmation::DiscardCompose,
            question: question.to_string(),
        });
    }

    /// Quit, asking first if that would throw something away.
    fn request_quit(&mut self) {
        match self.quit_question() {
            Some(question) => {
                self.confirmation = Some(PendingConfirmation {
                    kind: Confirmation::Quit,
                    question,
                });
            }
            None => self.should_quit = true,
        }
    }

    /// What to ask before quitting, if quitting now would lose anything.
    ///
    /// Quitting ends the process, worker threads included: a send in flight
    /// may or may not reach the server, and anything not yet handed to the
    /// backend is simply gone.
    fn quit_question(&self) -> Option<String> {
        if let Some(op) = self.outgoing.as_ref() {
            let what = match op.kind {
                OutgoingKind::Send => "The message is still being sent",
                OutgoingKind::Draft => "The draft is still being saved",
            };
            return Some(format!("{what}. Quit anyway?"));
        }
        if self
            .compose
            .as_ref()
            .is_some_and(|compose| compose.has_content())
        {
            return Some("Quit and discard the message you are writing?".to_string());
        }
        if self.unsubscribing.is_some() {
            return Some("You are still being unsubscribed. Quit anyway?".to_string());
        }
        if self
            .accounts
            .iter()
            .any(|account| !account.commit_batches.is_empty() || account.label_creation.is_some())
        {
            return Some("Changes are still being applied. Quit anyway?".to_string());
        }
        let scheduled: usize = self
            .accounts
            .iter()
            .map(|account| account.scheduled_actions.len())
            .sum();
        if scheduled > 0 {
            return Some(format!(
                "Quit without applying {scheduled} scheduled action(s)?"
            ));
        }
        None
    }

    /// The question that takes the next key, if there is one.
    pub(crate) fn question(&self) -> Option<Question> {
        if let Some(pending) = &self.confirmation {
            let (yes, no) = pending.kind.answers();
            return Some(Question {
                text: pending.question.clone(),
                answers: vec![(KeyCode::Char('y'), yes), (KeyCode::Char('n'), no)],
            });
        }
        if self.pending_navigation.is_some() {
            return Some(Question {
                text: format!(
                    "{} scheduled action(s). Apply now?",
                    self.scheduled_actions.len()
                ),
                answers: vec![
                    (KeyCode::Char('y'), "Apply"),
                    (KeyCode::Char('n'), "Discard"),
                    (KeyCode::Esc, "Cancel"),
                ],
            });
        }
        let failure = &self.failures[self.failure_at_hand()?];
        let text = match failure.kind {
            FailureKind::Scheduled { account, .. } | FailureKind::Dropped { account }
                if account != self.active_account =>
            {
                format!("{}: {}", self.accounts[account].name, failure.text)
            }
            _ => failure.text.clone(),
        };
        let try_again = (KeyCode::Char('r'), "Try again");
        let answers = match failure.kind {
            FailureKind::Outgoing(_) => vec![try_again, (KeyCode::Esc, "Keep editing")],
            FailureKind::Scheduled { .. } => vec![try_again, (KeyCode::Esc, "Keep scheduled")],
            FailureKind::Dropped { .. } => vec![(KeyCode::Esc, "Close")],
        };
        Some(Question { text, answers })
    }

    /// Whether there is still something to be done about `failure`.
    fn is_current(&self, failure: &Failure) -> bool {
        match &failure.kind {
            FailureKind::Outgoing(_) => self.compose.is_some() && self.outgoing.is_none(),
            FailureKind::Scheduled { account, messages } => self.accounts[*account]
                .scheduled_actions
                .iter()
                .any(|action| messages.contains(&action.message_id)),
            FailureKind::Dropped { .. } => true,
        }
    }

    /// The failure to tell the user about now.  The next key must not be one
    /// that was meant for a text field or another menu.
    fn failure_at_hand(&self) -> Option<usize> {
        let is_free = self.compose.is_none()
            && self.pending_shortcut.is_none()
            && self.help.is_none()
            && self.action_menu.is_none()
            && self.folder_picker.is_none()
            && self.save_attachment.is_none()
            && self.message_prompt.is_none()
            && self.link_picker.is_none()
            && self.piped_message.is_none()
            && !self.search.as_ref().is_some_and(|search| search.focused);
        self.failures.iter().position(|failure| {
            let is_in_place = is_free || matches!(failure.kind, FailureKind::Outgoing(_));
            is_in_place && self.is_current(failure)
        })
    }

    /// Unlike for a question the user has brought up, other keys do nothing:
    /// they were most likely pressed before the failure was seen.
    fn handle_failure_key(&mut self, index: usize, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.request_quit();
            }
            KeyCode::Esc => {
                self.failures.remove(index);
            }
            KeyCode::Char('r' | 'R') if !is_modified_char(&key) => {
                if matches!(self.failures[index].kind, FailureKind::Dropped { .. }) {
                    return Ok(());
                }
                match self.failures.remove(index).kind {
                    FailureKind::Outgoing(kind) => self.submit_outgoing(kind)?,
                    FailureKind::Scheduled { account, messages } => {
                        // Not what was scheduled since: that is yet to be reviewed.
                        self.with_account(account, |app| {
                            app.commit_scheduled(|action| messages.contains(&action.message_id))
                        });
                    }
                    FailureKind::Dropped { .. } => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Say that the actions on `messages` have failed, and offer another try.
    fn report_still_scheduled(&mut self, messages: HashSet<MessageId>, reason: &str) {
        let count = messages.len();
        self.mailbox.status_line = Some(format!(
            "Failed to apply {count} action(s), still scheduled: {reason}"
        ));
        let account = self.active_account;
        self.failures.push(Failure {
            kind: FailureKind::Scheduled { account, messages },
            text: format!("Failed to apply {count} action(s): {reason}"),
        });
    }

    /// Ask whether to leave the mailing list the open message came over.
    fn request_unsubscribe(&mut self) {
        // The status line already shows the one on its way.
        if self.unsubscribing.is_some() {
            return;
        }
        let Some(view) = self.message_view.as_mut() else {
            return;
        };
        match view.unsubscribe.clone() {
            Some(way) => {
                self.confirmation = Some(PendingConfirmation {
                    question: way.question(),
                    kind: Confirmation::Unsubscribe(way),
                });
            }
            None => {
                view.info_line = Some("This message does not say how to unsubscribe".to_string());
            }
        }
    }

    fn unsubscribe(&mut self, way: Unsubscribe) {
        if let Unsubscribe::Web(url) = &way {
            let status = match (self.opener)(OsStr::new(url.as_str())) {
                Ok(()) => "Opened the page to unsubscribe".to_string(),
                Err(err) => format!("Cannot open {url}: {err}"),
            };
            self.report(status);
            return;
        }

        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let result = match way {
                Unsubscribe::Mail { to, subject, body } => send(
                    backend.as_ref(),
                    OutgoingMessage {
                        to: vec![to],
                        subject,
                        text_body: body,
                        ..Default::default()
                    },
                )
                .map(|_| ()),
                Unsubscribe::OneClick(url) | Unsubscribe::Web(url) => unsubscribe::request(&url),
            };
            let _ = sender.send(result.map_err(|err| format!("{err:#}")));
        });
        self.unsubscribing = Some(UnsubscribeOperation {
            receiver,
            started: Instant::now(),
        });
    }

    fn poll_unsubscribe_operation(&mut self) {
        let Some(op) = self.unsubscribing.as_ref() else {
            return;
        };
        let result = match op.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        self.unsubscribing = None;
        self.report(match result {
            Ok(()) => "Asked to be unsubscribed".to_string(),
            Err(err) => format!("Failed to unsubscribe: {err}"),
        });
    }

    /// Open the message at hand in the web interface of the account, or the
    /// folder if there is none.
    fn open_in_web(&mut self) {
        if self.web_lookup.is_some() {
            return;
        }
        if !self.backend.has_web_interface() {
            self.report("There is no web interface known for this account".to_string());
            return;
        }
        let is_there = self.message_view.is_some() || self.mailbox.selected.is_some();
        let message = if is_there {
            let Some(id) = self.message_to_read().map(|message| message.id) else {
                self.report("Message is still loading.".to_string());
                return;
            };
            Some(id)
        } else {
            None
        };
        let mailbox = message.map_or(self.current_mailbox, |id| self.folder_of(id));
        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let url = backend.web_url(mailbox, message);
            let _ = sender.send(url.map_err(|err| format!("{err:#}")));
        });
        self.web_lookup = Some(receiver);
        self.report("Opening the web interface...".to_string());
    }

    fn poll_web_lookup(&mut self) {
        let Some(receiver) = self.web_lookup.as_ref() else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        self.web_lookup = None;
        self.report(match result {
            Ok(Some(url)) => match (self.opener)(OsStr::new(&url)) {
                Ok(()) => "Opened in the web interface".to_string(),
                Err(err) => format!("Cannot open {url}: {err}"),
            },
            Ok(None) => "This has no address in the web interface".to_string(),
            Err(err) => format!("Cannot open the web interface: {err}"),
        });
    }

    pub(crate) fn message_prompt(&self) -> Option<&MessagePrompt> {
        self.message_prompt.as_ref()
    }

    /// The open or selected message, or `None` after saying that there is none.
    fn message_at_hand(&mut self) -> Option<Message> {
        let message = self.message_to_read().cloned();
        if message.is_none() {
            let is_there = self.message_view.is_some() || self.mailbox.selected.is_some();
            self.report(match is_there {
                true => "Message is still loading.".to_string(),
                false => "No message selected.".to_string(),
            });
        }
        message
    }

    fn ask_where_to_save_message(&mut self) {
        if self.saving_message.is_some() {
            self.report("Still saving a message...".to_string());
            return;
        }
        let Some(message) = self.message_at_hand() else {
            return;
        };
        let file_name = eml_file_name(&message.subject);
        let path = default_download_dir().join(&file_name);
        self.message_prompt = Some(MessagePrompt {
            purpose: PromptPurpose::Save { file_name },
            message,
            input: TextFieldState::with_value(path.to_string_lossy().into_owned()),
            recall: Recall::default(),
        });
    }

    pub(crate) fn set_command_history(&mut self, history: CommandHistory) {
        self.command_history = history;
    }

    fn ask_where_to_pipe_message(&mut self) {
        if let Some(message) = self.message_at_hand() {
            self.message_prompt = Some(MessagePrompt {
                purpose: PromptPurpose::Pipe { decoded: false },
                message,
                input: TextFieldState::default(),
                recall: self.command_history.recall(),
            });
        }
    }

    fn handle_message_prompt_key(&mut self, key: KeyEvent) {
        let Some(prompt) = self.message_prompt.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.message_prompt = None,
            KeyCode::Tab | KeyCode::BackTab => {
                if let PromptPurpose::Pipe { decoded } = &mut prompt.purpose {
                    *decoded = !*decoded;
                }
            }
            KeyCode::Up | KeyCode::Down => {
                let command = match key.code {
                    KeyCode::Up => prompt.recall.older(&prompt.input.value),
                    _ => prompt.recall.newer(),
                };
                if let Some(command) = command {
                    prompt.input = TextFieldState::with_value(command.to_string());
                }
            }
            KeyCode::Enter if prompt.input.value.trim().is_empty() => {}
            KeyCode::Enter => {
                if let Some(MessagePrompt {
                    purpose,
                    message,
                    input,
                    ..
                }) = self.message_prompt.take()
                {
                    match purpose {
                        PromptPurpose::Save { file_name } => {
                            self.save_message(message.id, input.value, file_name);
                        }
                        PromptPurpose::Pipe { decoded } => {
                            if let Err(err) = self.command_history.remember(&input.value) {
                                self.report(format!("Cannot remember the command: {err:#}"));
                            }
                            self.pipe_message(message, input.value, decoded);
                        }
                    }
                }
            }
            _ => {
                prompt.input.handle_key(&key);
            }
        }
    }

    /// Save the source of a message in the file or folder at `path`.
    fn save_message(&mut self, message_id: MessageId, path: String, file_name: String) {
        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let result = backend
                .load_raw_message(message_id)
                .and_then(|raw| write_message(&path, &file_name, &raw));
            let _ = sender.send(result.map_err(|err| format!("{err:#}")));
        });
        self.saving_message = Some(receiver);
        self.report("Saving the message...".to_string());
    }

    /// Run `command` with the source of `message` as its input or, if `decoded`,
    /// the text of it.
    fn pipe_message(&mut self, message: Message, command: String, decoded: bool) {
        let backend = Arc::clone(&self.backend);
        let shown = self
            .message_view
            .as_ref()
            .filter(|view| decoded && view.message_id == message.id)
            .map(|view| view.content.clone());
        let source = command.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let is_stopped = Arc::clone(&stop);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let result = (|| {
                let input = if decoded {
                    let content = match shown {
                        Some(content) => content,
                        None => backend.load_message(message.id)?,
                    };
                    readable_text(&message, &content)?.into_bytes()
                } else {
                    backend.load_raw_message(message.id)?
                };
                // Loading may have taken longer than the user cared to wait.
                if is_stopped.load(Ordering::Relaxed) {
                    return Err(anyhow!("stopped"));
                }
                shell::pipe(&source, input, &is_stopped)
            })();
            let _ = sender.send(result.map_err(|err| format!("{err:#}")));
        });
        self.piped_message = Some(PipedMessage {
            command,
            state: PipeState::Running {
                receiver,
                started: Instant::now(),
                stop,
            },
            scroll: Scroll::default(),
        });
    }

    pub(crate) fn piped_message_mut(&mut self) -> Option<&mut PipedMessage> {
        self.piped_message.as_mut()
    }

    fn ask_to_load_remote_content(&mut self) {
        if let Some(message) = self.message_at_hand() {
            self.confirmation = Some(PendingConfirmation {
                kind: Confirmation::LoadRemoteContent(message.id),
                question: "Load remote content? The sender may see that you read this.".to_string(),
            });
        }
    }

    /// Open the HTML of a message in the browser.
    fn view_in_browser(&mut self, message_id: MessageId, is_remote_allowed: bool) {
        if self.browser_page.is_some() {
            return;
        }
        let mut known = (self.mailbox.messages.iter()).chain(&self.open_thread.found);
        let Some(message) = known.find(|it| it.id == message_id) else {
            return;
        };
        let subject = message.subject.clone();
        let folder = match self.opened_files_folder() {
            Ok(folder) => folder,
            Err(err) => {
                self.report(format!("Cannot create a temporary folder: {err}"));
                return;
            }
        };
        let shown = self
            .message_view
            .as_ref()
            .filter(|view| view.message_id == message_id)
            .map(|view| view.content.clone());
        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let result = (|| {
                let content = match shown {
                    Some(content) => content,
                    None => backend.load_message(message_id)?,
                };
                let page =
                    browser_page::build(&subject, &content, backend.as_ref(), is_remote_allowed)
                        .context("there is no HTML in it")?;
                let path = unique_path_in(&folder, "message.html");
                write_private_file(&path, page.as_bytes())
                    .with_context(|| format!("cannot write '{}'", path.display()))?;
                Ok::<_, anyhow::Error>(path)
            })();
            let _ = sender.send(result.map_err(|err| format!("{err:#}")));
        });
        self.browser_page = Some(BrowserPage {
            receiver,
            has_remote_content: is_remote_allowed,
        });
        self.report("Opening the browser...".to_string());
    }

    fn open_link_picker(&mut self) {
        let Some(view) = self.message_view.as_ref() else {
            return;
        };
        self.link_picker = LinkPicker::new(without_repetitions(&view.links));
        if self.link_picker.is_none() {
            self.report("There are no links in this message".to_string());
        }
    }

    pub(crate) fn link_picker(&self) -> Option<&LinkPicker> {
        self.link_picker.as_ref()
    }

    fn handle_link_picker_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(picker) = self.link_picker.as_mut() else {
            return Ok(());
        };
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.link_picker = None;
            self.request_quit();
            return Ok(());
        }
        if is_modified_char(&key) {
            return Ok(());
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => picker.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => picker.move_by(1),
            KeyCode::PageUp => picker.move_by(-PICKER_PAGE),
            KeyCode::PageDown => picker.move_by(PICKER_PAGE),
            KeyCode::Home => picker.select(0),
            KeyCode::End => picker.select(usize::MAX),
            KeyCode::Esc | KeyCode::Char('q' | 'L') => self.link_picker = None,
            KeyCode::Enter => {
                let url = picker.selected_link().url.clone();
                self.link_picker = None;
                return self.open_link(url.as_str());
            }
            KeyCode::Char('c') => {
                let url = picker.selected_link().url.to_string();
                self.link_picker = None;
                self.copy_link(url);
            }
            _ => {}
        }
        Ok(())
    }

    /// Open a page in the browser, or write to an address.
    fn open_link(&mut self, url: &str) -> Result<()> {
        if let Some(mail) = Mailto::parse(url) {
            return self.compose_message(mail, Vec::new());
        }
        let status = match (self.opener)(OsStr::new(url)) {
            Ok(()) => format!("Opened {url}"),
            Err(err) => format!("Cannot open {url}: {err}"),
        };
        self.report(status);
        Ok(())
    }

    fn copy_link(&mut self, url: String) {
        match (self.clipboard)(url.clone()) {
            Ok(receiver) => self.copying = Some((receiver, url)),
            Err(err) => self.report(format!("Cannot copy the link: {err}")),
        }
    }

    /// Copy the text of the open message to the clipboard.
    fn copy_as_markdown(&mut self) {
        let Some(view) = self.message_view.as_ref() else {
            return;
        };
        let copied = message_as_markdown(&view.content).and_then(|text| {
            if text.is_empty() {
                return Err(anyhow!("there is no text in it"));
            }
            Ok((self.clipboard)(text)?)
        });
        match copied {
            Ok(receiver) => self.copying = Some((receiver, "the message as Markdown".to_string())),
            Err(err) => self.report(format!("Cannot copy the message: {err:#}")),
        }
    }

    fn poll_copying(&mut self) {
        let Some((receiver, what)) = self.copying.as_ref() else {
            return;
        };
        let is_copied = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return,
            result => result.unwrap_or(false),
        };
        let status = match is_copied {
            true => format!("Copied {what}"),
            // Terminals do not answer.
            false => format!("Asked the terminal to copy {what}"),
        };
        self.copying = None;
        self.report(status);
    }

    fn poll_browser_page(&mut self) {
        let Some(page) = self.browser_page.as_ref() else {
            return;
        };
        let result = match page.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        let has_remote_content = page.has_remote_content;
        self.browser_page = None;
        let opened =
            result.and_then(|path| (self.opener)(path.as_os_str()).map_err(|err| err.to_string()));
        self.report(match opened {
            Ok(()) if has_remote_content => "Opened in the browser".to_string(),
            Ok(()) => "Opened in the browser without remote content (. to load it)".to_string(),
            Err(err) => format!("Cannot view the message in the browser: {err}"),
        });
    }

    fn poll_piped_message(&mut self) {
        let Some(piped) = self.piped_message.as_mut() else {
            return;
        };
        let PipeState::Running { receiver, .. } = &piped.state else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        match result {
            Ok(outcome) => piped.state = PipeState::Done(outcome),
            Err(err) => {
                self.piped_message = None;
                self.report(format!("Cannot pipe the message: {err}"));
            }
        }
    }

    fn handle_piped_message_key(&mut self, key: KeyEvent) {
        let Some(piped) = self.piped_message.as_mut() else {
            return;
        };
        match &piped.state {
            PipeState::Running { stop, .. } => {
                if key.code == KeyCode::Esc {
                    stop.store(true, Ordering::Relaxed);
                    self.piped_message = None;
                    self.report("Stopped the command".to_string());
                }
            }
            PipeState::Done(_) => {
                if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.piped_message = None;
                    self.request_quit();
                } else if !is_modified_char(&key)
                    && !piped.scroll.handle_key(&key)
                    && let KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') = key.code
                {
                    self.piped_message = None;
                }
            }
        }
    }

    fn poll_saved_message(&mut self) {
        let Some(receiver) = self.saving_message.as_ref() else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        self.saving_message = None;
        self.report(match result {
            Ok(path) => format!("Saved to {}", path.display()),
            Err(err) => format!("Cannot save the message: {err}"),
        });
    }

    /// Show `status` at the bottom of the open message, or of the list.
    fn report(&mut self, status: String) {
        match self.message_view.as_mut() {
            Some(view) => view.info_line = Some(status),
            None => self.mailbox.status_line = Some(status),
        }
    }

    fn cancel_compose(&mut self) {
        if let Some(state) = self.compose.take() {
            let message = if state.is_editing_draft() {
                "Draft edit cancelled."
            } else {
                "Compose cancelled."
            };
            self.mailbox.status_line = Some(message.to_string());
        }
    }

    /// Hand the composed message to the backend on a worker thread.
    ///
    /// Uploading a message with attachments can take minutes, which is why this
    /// never calls into the backend directly: the UI keeps redrawing (and the
    /// progress line keeps ticking) while the worker runs, and
    /// [`Self::poll_outgoing_operation`] applies the outcome.
    fn submit_outgoing(&mut self, kind: OutgoingKind) -> Result<()> {
        if self.outgoing.is_some() {
            return Ok(());
        }

        let (draft_id, message) = match self.compose.as_ref() {
            Some(compose) => {
                let draft_id = compose.draft_id();
                let message = match kind {
                    OutgoingKind::Send => compose.to_outgoing(),
                    OutgoingKind::Draft => compose.to_draft(),
                };
                match message {
                    Ok(message) => (draft_id, message),
                    Err(err) => {
                        if let Some(compose) = self.compose.as_mut() {
                            let what = match kind {
                                OutgoingKind::Send => "message",
                                OutgoingKind::Draft => "draft",
                            };
                            compose.set_status(format!("Failed to prepare {what}: {err}"));
                        }
                        return Ok(());
                    }
                }
            }
            None => return Ok(()),
        };

        if kind == OutgoingKind::Send
            && message.to.is_empty()
            && message.cc.is_empty()
            && message.bcc.is_empty()
        {
            if let Some(compose) = self.compose.as_mut() {
                compose.set_status("Add at least one recipient.");
            }
            return Ok(());
        }

        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();

        thread::spawn(move || {
            let result = match kind {
                OutgoingKind::Send => send(backend.as_ref(), message),
                OutgoingKind::Draft => backend.save_draft(message).map(|()| None),
            };
            // The alternate form keeps the cause: "building SMTP message" alone
            // says nothing about the key that was missing.
            let _ = sender.send(result.map_err(|err| format!("{err:#}")));
        });

        if let Some(compose) = self.compose.as_mut() {
            compose.clear_status();
            compose.suggestions = Suggestions::default();
        }
        self.outgoing = Some(OutgoingOperation {
            kind,
            draft_id,
            when_sent: self
                .compose
                .as_ref()
                .and_then(|compose| compose.when_sent.clone()),
            receiver,
            started: Instant::now(),
        });

        Ok(())
    }

    fn poll_outgoing_operation(&mut self) {
        let result = {
            let Some(op) = self.outgoing.as_ref() else {
                return;
            };
            match op.receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    Err("the worker thread exited unexpectedly".to_string())
                }
            }
        };

        let Some(op) = self.outgoing.take() else {
            return;
        };
        self.finish_outgoing(op, result);
    }

    fn finish_outgoing(&mut self, op: OutgoingOperation, result: Result<Option<String>, String>) {
        match result {
            Ok(note) => {
                let mut status = match (op.kind, op.draft_id.is_some()) {
                    (OutgoingKind::Send, _) => match note {
                        Some(note) => format!("Message sent, but {note}"),
                        None => "Message sent.".to_string(),
                    },
                    (OutgoingKind::Draft, true) => "Draft updated.".to_string(),
                    (OutgoingKind::Draft, false) => "Draft saved.".to_string(),
                };

                // The stored copy this replaces is only safe to delete now that
                // the backend has accepted the new one.
                if let Some(id) = op.draft_id {
                    self.remove_message_from_mailbox(id);
                    if let Err(err) = self.submit_actions(vec![Action::new(ActionType::Delete, id)])
                    {
                        status = match op.kind {
                            OutgoingKind::Send => {
                                format!("Message sent but failed to remove draft: {err:#}")
                            }
                            OutgoingKind::Draft => {
                                format!("Draft saved but failed to remove previous copy: {err:#}")
                            }
                        };
                    }
                }

                if op.kind == OutgoingKind::Send
                    && let Some(action) = op.when_sent
                    && let Err(err) = self.mark_original(action)
                {
                    status = format!("Message sent but failed to mark the original: {err:#}");
                }

                if op.kind == OutgoingKind::Send
                    && let Some(compose) = self.compose.as_ref()
                {
                    let recipients: Vec<_> = [&compose.to, &compose.cc, &compose.bcc]
                        .into_iter()
                        .flat_map(|field| split_addresses(&field.value))
                        .collect();
                    let remembered = self
                        .address_book
                        .remember(recipients.iter().map(String::as_str));
                    if let Err(err) = remembered {
                        status =
                            format!("Message sent but failed to remember its recipients: {err:#}");
                    }
                }

                self.compose = None;
                self.mailbox.status_line = Some(status);
            }
            Err(err) => {
                let text = match op.kind {
                    OutgoingKind::Send => format!("Failed to send: {err}"),
                    OutgoingKind::Draft => format!("Failed to save draft: {err}"),
                };
                // Keep the message: compose is still open for a retry.
                match self.compose.as_mut() {
                    Some(compose) => {
                        compose.set_status(text.clone());
                        self.failures.push(Failure {
                            kind: FailureKind::Outgoing(op.kind),
                            text,
                        });
                    }
                    None => self.mailbox.status_line = Some(text),
                }
            }
        }
    }

    fn open_selected_entry(&mut self) -> Result<()> {
        if !self.try_open_selected_draft()? {
            self.open_selected_message()?;
        }
        Ok(())
    }

    /// Which message to open for the selected row: the one it shows, unless a
    /// thread is folded into it that has unread ones.  Then it is the first of
    /// those.
    fn index_to_open(&self) -> Option<usize> {
        let shown = self.real_selected_index()?;
        if !self.is_thread_folded(shown) {
            return Some(shown);
        }
        let mut thread = self.thread_of(shown).iter().map(|row| row.index);
        let unread = thread.find(|index| {
            let message = &self.mailbox.messages[*index];
            message.status == MessageStatus::New && !message.is_placeholder()
        });
        Some(unread.unwrap_or(shown))
    }

    fn try_open_selected_draft(&mut self) -> Result<bool> {
        let Some(idx) = self.index_to_open() else {
            return Ok(false);
        };

        let Some(message) = self.mailbox.messages.get(idx).cloned() else {
            return Ok(false);
        };

        if !self.is_draft_message(&message) {
            return Ok(false);
        }

        self.begin_message_load(message, MessageLoadPurpose::Draft, None);
        Ok(true)
    }

    fn show_draft_compose(&mut self, message: &Message, loaded: LoadedMessage) {
        // The recipients come from the draft itself, not from the list: the
        // list has no Cc or Bcc, and may name people rather than addresses.
        // Re-saving replaces the old draft, so whatever is left out here is
        // gone for good.
        let content = &loaded.content;
        let named = !(content.to.is_empty() && content.cc.is_empty() && content.bcc.is_empty());
        let to = if !named {
            &message.recipients
        } else {
            &content.to
        };
        let mut compose = ComposeState::from_draft(
            message.id,
            to.join(", "),
            content.cc.join(", "),
            content.bcc.join(", "),
            message.subject.clone(),
            body_from_draft(content, self.signature()),
        );
        compose.thread = Thread {
            in_reply_to: content.in_reply_to.clone(),
            references: content.references.clone(),
        };
        compose.plain_text_lists = self.plain_text_lists.clone();
        compose.keep_draft_format(
            content
                .parts
                .iter()
                .any(|part| mime_type_matches(part, "text/html")),
        );

        // Without this the attachments are dropped on the floor and re-saving
        // the draft silently discards them.
        compose.set_attachments(loaded.attachments);

        self.compose = Some(compose);
        self.message_view = None;
        self.mailbox.status_line = Some(draft_status_line("Editing draft.", loaded.unavailable));
    }

    /// Whether `message` is one of the user's own drafts.
    ///
    /// Sending or saving a draft deletes the stored copy, so this goes by what
    /// the server says and never by what a label happens to be called.
    fn is_draft_message(&self, message: &Message) -> bool {
        self.folder_of(message.id) == MailboxKind::Drafts || message.draft
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.visible_message_count();
        if len == 0 {
            self.mailbox.selected = None;
            return;
        }
        let current = self.mailbox.selected.unwrap_or(len.saturating_sub(1)) as isize;
        let max_index = len as isize - 1;
        let next = min(max(0, current + delta), max_index) as usize;
        self.mailbox.selected = Some(next);
    }

    fn select_first(&mut self) {
        if self.visible_message_count() == 0 {
            self.mailbox.selected = None;
        } else {
            self.mailbox.selected = Some(0);
        }
    }

    fn select_last(&mut self) {
        let len = self.visible_message_count();
        if len == 0 {
            self.mailbox.selected = None;
        } else {
            self.mailbox.selected = Some(len - 1);
        }
    }

    /// Schedule a move/delete action with dedup logic.
    ///
    /// - Same action type for the same message already exists → no-op, return `AlreadyScheduled`.
    /// - Different move action for same message exists → replace in-place, return `Replaced`.
    /// - No existing action → push new action, return `Added`.
    fn schedule_action(
        &mut self,
        action_type: ActionType,
        message_id: MessageId,
        current_status: MessageStatus,
    ) -> ScheduleOutcome {
        if let Some(pos) = self
            .scheduled_actions
            .iter()
            .position(|a| a.message_id == message_id)
        {
            if self.scheduled_actions[pos].action_type == action_type {
                // Same action already scheduled — keep it (idempotent).
                // Use 'u' to explicitly undo a scheduled action.
                return ScheduleOutcome::AlreadyScheduled;
            }
            // Different action → replace, keep original_status from first scheduling
            let original = self.scheduled_actions[pos].original_status;
            self.scheduled_actions[pos].action_type = action_type;
            self.scheduled_actions[pos].original_status = original.or(Some(current_status));
            return ScheduleOutcome::Replaced;
        }

        self.scheduled_actions.push(Action::with_original_status(
            action_type,
            message_id,
            current_status,
        ));
        ScheduleOutcome::Added
    }

    /// Mark the message just replied to or forwarded as such.
    fn mark_original(&mut self, action: Action) -> Result<()> {
        let original = self
            .mailbox
            .messages
            .iter_mut()
            .find(|message| message.id == action.message_id);
        if let Some(message) = original {
            let mark = match action.action_type {
                ActionType::MarkAsForwarded => &mut message.forwarded,
                _ => &mut message.answered,
            };
            if *mark {
                return Ok(());
            }
            *mark = true;
        }

        self.submit_flag(action)
    }

    /// Send off a flag change the list already shows, or take it back if that
    /// fails.
    fn submit_flag(&mut self, action: Action) -> Result<()> {
        let result = self.submit_immediate_actions(vec![action.clone()]);
        if result.is_err() {
            self.revert_flag(&action);
        }
        self.show_in_folder(&action);
        self.sync_message_view_state();
        result
    }

    /// The same, with the status line saying what became of it.
    fn change_flag(&mut self, action: Action) {
        self.mailbox.status_line = self
            .submit_flag(action)
            .err()
            .map(|err| format!("Failed to apply 1 action(s): {err:#}"));
    }

    /// Have the open folder show what became of the message of `action`, if the
    /// list is the results of a search and it is in both.
    fn show_in_folder(&mut self, action: &Action) {
        let account = self.current_account_mut();
        let Some(results) = account.results.as_mut() else {
            return;
        };
        let mut messages = account.mailbox.messages.iter();
        let Some(message) = messages.find(|it| it.id == action.message_id) else {
            return;
        };
        let messages = results.folder.messages.iter_mut();
        for same in messages.filter(|it| is_same_message(it, message)) {
            copy_flags(message, same);
            if let ActionType::AddLabel(label) | ActionType::RemoveLabel(label) = action.action_type
                && label != account.current_mailbox
            {
                same.set_label(label, message.has_label(label));
            }
        }
    }

    /// Show the flag `action` was to change as it was before.
    fn revert_flag(&mut self, action: &Action) {
        let Some(message) = self
            .mailbox
            .messages
            .iter_mut()
            .find(|message| message.id == action.message_id)
        else {
            return;
        };
        match action.action_type {
            ActionType::MarkAsStarred => message.starred = false,
            ActionType::MarkAsUnstarred => message.starred = true,
            ActionType::MarkAsImportant => message.important = false,
            ActionType::MarkAsUnimportant => message.important = true,
            ActionType::MarkAsRead => message.status = MessageStatus::New,
            ActionType::MarkAsUnread => message.status = MessageStatus::Read,
            ActionType::MarkAsAnswered => message.answered = false,
            ActionType::MarkAsForwarded => message.forwarded = false,
            ActionType::AddLabel(label) => message.set_label(label, false),
            ActionType::RemoveLabel(label) => message.set_label(label, true),
            ActionType::Delete
            | ActionType::Archive
            | ActionType::MoveToSpam
            | ActionType::MoveToFolder { .. }
            | ActionType::MoveToInboxUnread
            | ActionType::MoveToInboxRead => {}
        }
    }

    fn toggle_star(&mut self) {
        if self.message_view.is_none() && self.mailbox.selected.is_none() {
            return;
        }

        let Some(msg) = self.target_message_mut() else {
            self.explain_missing_target();
            return;
        };

        msg.starred = !msg.starred;
        let action_type = if msg.starred {
            ActionType::MarkAsStarred
        } else {
            ActionType::MarkAsUnstarred
        };
        let message_id = msg.id;

        self.change_flag(Action::new(action_type, message_id));
    }

    fn mark_selected_important(&mut self, important: bool) {
        if self.message_view.is_none() && self.mailbox.selected.is_none() {
            return;
        }

        let Some(msg) = self.target_message_mut() else {
            self.explain_missing_target();
            return;
        };

        if msg.important == important {
            return;
        }

        msg.important = important;
        let action_type = if important {
            ActionType::MarkAsImportant
        } else {
            ActionType::MarkAsUnimportant
        };
        let message_id = msg.id;

        self.change_flag(Action::new(action_type, message_id));
    }

    /// Add `label` to a message, or remove it if the message has it.
    fn toggle_label(&mut self, message_id: MessageId, label: MailboxKind) {
        if label == self.open_view() {
            self.toggle_open_label(message_id, label);
            return;
        }
        let mut messages = self.mailbox.messages.iter();
        let Some(message) = messages.find(|message| message.id == message_id) else {
            self.report("The message is not in the list anymore.".to_string());
            return;
        };
        let is_set = !message.has_label(label);
        self.change_label(message_id, label, is_set);
    }

    /// Schedule a message to lose the label of the open folder, or take that
    /// back.  The message leaves the list, so this waits like any other move.
    fn toggle_open_label(&mut self, message_id: MessageId, label: MailboxKind) {
        let mut messages = self.mailbox.messages.iter();
        let Some(index) = messages.position(|message| message.id == message_id) else {
            self.report("The message is not in the list anymore.".to_string());
            return;
        };
        let action_type = ActionType::RemoveLabel(label);
        let mut actions = self.scheduled_actions.iter();
        let scheduled = actions.position(|action| {
            action.message_id == message_id && action.action_type == action_type
        });
        let status = if let Some(position) = scheduled {
            let action = self.scheduled_actions.remove(position);
            self.mailbox.messages[index].status =
                action.original_status.unwrap_or(MessageStatus::Read);
            format!("Will stay in {label}.")
        } else {
            let current = self.mailbox.messages[index].status;
            self.schedule_action(action_type, message_id, current);
            self.mailbox.messages[index].status = MessageStatus::Moved;
            format!("Will be taken out of {label}. $ commits.")
        };
        self.sync_message_view_state();
        self.report(status);
    }

    /// Create the label `name`, and add it to a message once that is done.
    fn create_label(&mut self, message_id: MessageId, name: String) {
        if let Some(creation) = &self.label_creation {
            let status = format!("Still creating {}.", creation.name);
            self.report(status);
            return;
        }
        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();
        let new_name = name.clone();
        thread::spawn(move || {
            let label = backend.create_label(&new_name);
            let _ = sender.send(label.map_err(|err| format!("{err:#}")));
        });
        self.report(format!("Creating {name}..."));
        self.label_creation = Some(LabelCreation {
            name,
            message_id,
            receiver,
        });
    }

    /// Add a label that has been created to its message.  `is_shown` says
    /// whether this is the account on screen.
    fn poll_label_creation(&mut self, is_shown: bool) {
        let Some(creation) = &self.label_creation else {
            return;
        };
        let result = match creation.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        let message_id = creation.message_id;
        let name = creation.name.clone();
        self.label_creation = None;
        match result {
            Ok(label) => {
                if is_shown
                    && let Some(picker) = self.folder_picker.as_mut()
                    && matches!(picker.purpose, FolderPurpose::Label(_))
                {
                    picker.add_label(label);
                }
                self.change_label(message_id, label, true);
            }
            Err(err) => self.report(format!("Could not create {name}: {err}")),
        }
    }

    /// Add `label` to a message, or remove it.  The message need not be in the
    /// open mailbox anymore.
    fn change_label(&mut self, message_id: MessageId, label: MailboxKind, is_set: bool) {
        let mut messages = self.mailbox.messages.iter_mut();
        if let Some(message) = messages.find(|message| message.id == message_id) {
            message.set_label(label, is_set);
        }
        let (action_type, status) = if is_set {
            (ActionType::AddLabel(label), format!("Added {label}."))
        } else {
            (ActionType::RemoveLabel(label), format!("Removed {label}."))
        };

        self.change_flag(Action::new(action_type, message_id));
        let failure = self.mailbox.status_line.clone();
        self.report(failure.unwrap_or(status));
    }

    fn schedule_archive(&mut self) {
        if self.target_folder() == MailboxKind::Archive {
            self.schedule_move_to_inbox();
        } else {
            self.schedule_on_target(ActionType::Archive, MessageStatus::Archived);
        }
    }

    fn schedule_delete(&mut self) {
        if self.target_folder() == MailboxKind::Trash {
            self.schedule_move_to_inbox();
        } else {
            self.schedule_on_target(ActionType::Delete, MessageStatus::Deleted);
        }
    }

    /// Schedule the message to go to Spam, or out of it if that is where it is
    /// or was going to be.
    fn schedule_spam(&mut self) {
        let is_spam = self
            .target_message()
            .is_some_and(|message| message.status == MessageStatus::Spam);
        if self.target_folder() == MailboxKind::Spam || is_spam {
            self.schedule_move_to_inbox();
        } else if self.schedule_on_target(ActionType::MoveToSpam, MessageStatus::Spam) {
            self.mailbox.status_line = None;
        }
    }

    /// Schedule the message to go to `target`, out of the folder that is open.
    fn schedule_move(&mut self, target: MailboxKind) {
        let view = self.open_view();
        let message = self.target_message();
        let is_unread = message.is_some_and(|message| message.status == MessageStatus::New);
        let action_type = ActionType::moving(view, target, is_unread);
        let status = match action_type {
            ActionType::Archive => MessageStatus::Archived,
            ActionType::Delete => MessageStatus::Deleted,
            ActionType::MoveToSpam => MessageStatus::Spam,
            ActionType::MoveToInboxUnread | ActionType::MoveToInboxRead => {
                MessageStatus::PendingInbox
            }
            _ => MessageStatus::Moved,
        };
        if self.schedule_on_target(action_type, status) {
            let is_marked_alike = status == MessageStatus::Moved;
            self.mailbox.status_line =
                is_marked_alike.then(|| format!("Will be moved to {target}."));
        }
    }

    fn schedule_move_to_inbox(&mut self) {
        let unread = self
            .target_message()
            .is_some_and(|message| message.status == MessageStatus::New);
        let action_type = if unread {
            ActionType::MoveToInboxUnread
        } else {
            ActionType::MoveToInboxRead
        };
        if self.schedule_on_target(action_type, MessageStatus::PendingInbox) {
            self.mailbox.status_line = None;
        }
    }

    /// Schedule `action_type` for the open message, or else the selected one,
    /// mark it with `status` and move on to the next.  Answers whether there
    /// was a message to do that with.
    fn schedule_on_target(&mut self, action_type: ActionType, status: MessageStatus) -> bool {
        if self.message_view.is_none() && self.mailbox.selected.is_none() {
            return false;
        }
        let Some(message) = self.target_message() else {
            self.explain_missing_target();
            return false;
        };
        let (message_id, current_status) = (message.id, message.status);

        match self.schedule_action(action_type, message_id, current_status) {
            ScheduleOutcome::AlreadyScheduled => {}
            ScheduleOutcome::Added | ScheduleOutcome::Replaced => {
                if let Some(message) = self.target_message_mut() {
                    message.status = status;
                }
            }
        }
        self.sync_message_view_state();

        if self.message_view.is_some() {
            self.advance_viewer_after_action(action_type);
        } else if let Some(selected) = self.mailbox.selected {
            self.advance_selection_after_action(selected);
        }
        true
    }

    /// Everything in the thread of the open or selected message, as far as the
    /// list shows it: folded messages count, those that are no match of a
    /// search do not.  Neither does what is in other folders.
    fn shown_thread(&self) -> Vec<usize> {
        let index = match &self.message_view {
            Some(view) => view.message_index.or_else(|| {
                let id = self.open_thread.whole.first_listed()?;
                let messages = &self.mailbox.messages;
                messages.iter().position(|message| message.id == id)
            }),
            None => self.real_selected_index(),
        };
        let Some(index) = index.filter(|index| {
            let message = self.mailbox.messages.get(*index);
            message.is_some_and(|message| !message.is_placeholder())
        }) else {
            return Vec::new();
        };
        let row = self.row_of(index);
        let (Some(rows), Some(row)) = (&self.mailbox.rows, row) else {
            return vec![index];
        };
        let thread = rows[row].thread;
        rows.iter()
            .filter(|row| row.thread == thread)
            .flat_map(|row| std::iter::once(row.index).chain(row.folded.iter().copied()))
            .collect()
    }

    /// The keys that do to a whole thread what the same letter does to a
    /// message.  Answers whether `key` is one of them.
    fn handle_thread_action(&mut self, key: &KeyEvent) -> Result<bool> {
        let KeyCode::Char(letter @ ('d' | 'u' | 'y')) = key.code else {
            return Ok(false);
        };
        if key.modifiers != KeyModifiers::CONTROL {
            return Ok(false);
        }
        let thread = self.shown_thread();
        if !self.threads.enabled {
            self.report(THREADS_ARE_OFF.to_string());
        } else if thread.is_empty() {
            self.explain_missing_target();
        } else {
            match letter {
                'd' => self.schedule_thread(&thread, MailboxKind::Trash)?,
                'y' => self.schedule_thread(&thread, MailboxKind::Archive)?,
                _ => self.toggle_thread_unread(&thread),
            }
        }
        Ok(true)
    }

    /// Whether `target` is where all of `thread` is.
    fn is_thread_in(&self, thread: &[usize], target: MailboxKind) -> bool {
        let mut ids = thread.iter().map(|&index| self.mailbox.messages[index].id);
        ids.all(|id| self.folder_of(id) == target)
    }

    /// What of `thread` there is to move to `target`.
    ///
    /// The results of a search have a thread from several folders in one piece.
    /// What is there already stays, and archiving is not about what the user
    /// has sent.
    fn movable(&self, thread: &[usize], target: MailboxKind) -> Vec<usize> {
        let stays = |index: &usize| {
            let folder = self.folder_of(self.mailbox.messages[*index].id);
            folder == target
                || target == MailboxKind::Archive
                    && matches!(folder, MailboxKind::Sent | MailboxKind::Drafts)
        };
        if thread.iter().all(stays) {
            return thread.to_vec();
        }
        let mut movable = thread.to_vec();
        movable.retain(|index| !stays(index));
        movable
    }

    /// Schedule all of `thread` to go to `target`, or back to the inbox if that
    /// is where it is, and move on to the next thread.
    fn schedule_thread(&mut self, thread: &[usize], target: MailboxKind) -> Result<()> {
        let is_there = self.is_thread_in(thread, target);
        let thread = self.movable(thread, target);
        for &index in &thread {
            let message = &self.mailbox.messages[index];
            let (id, current) = (message.id, message.status);
            let (action_type, status) = match target {
                _ if is_there && current == MessageStatus::New => {
                    (ActionType::MoveToInboxUnread, MessageStatus::PendingInbox)
                }
                // It is on its way already, read or not.
                _ if is_there && current == MessageStatus::PendingInbox => continue,
                _ if is_there => (ActionType::MoveToInboxRead, MessageStatus::PendingInbox),
                MailboxKind::Archive => (ActionType::Archive, MessageStatus::Archived),
                _ => (ActionType::Delete, MessageStatus::Deleted),
            };
            if self.schedule_action(action_type, id, current) != ScheduleOutcome::AlreadyScheduled {
                self.mailbox.messages[index].status = status;
            }
        }
        self.sync_message_view_state();

        let what = match target {
            _ if is_there => "moved to the inbox",
            MailboxKind::Archive => "archived",
            _ => "deleted",
        };
        let status = match thread.len() {
            1 => format!("1 message will be {what}. $ commits."),
            count => format!("{count} messages will be {what}. $ commits."),
        };
        self.mailbox.status_line = Some(status.clone());

        let row = match &self.message_view {
            Some(view) => self.row_of_view(view),
            None => self.mailbox.selected,
        };
        let next = row.and_then(|row| self.adjacent_thread(row, true));
        if let Some(next) = next {
            self.mailbox.selected = Some(next);
        }
        if let Some(view) = self.message_view.as_mut() {
            // Reading it any longer does not change what is going to happen.
            view.read_at = None;
            view.info_line = Some(status);
            if next.is_some() {
                self.open_selected_message()?;
            }
        }
        Ok(())
    }

    /// Take back what is scheduled for `thread`.  If nothing is, mark all of
    /// it as read or, if it is, as unread.
    fn toggle_thread_unread(&mut self, thread: &[usize]) {
        let mut taken_back = 0;
        for &index in thread {
            let id = self.mailbox.messages[index].id;
            let position = self
                .scheduled_actions
                .iter()
                .position(|action| action.message_id == id);
            if let Some(position) = position {
                let action = self.scheduled_actions.remove(position);
                self.mailbox.messages[index].status =
                    action.original_status.unwrap_or(MessageStatus::Read);
                taken_back += 1;
            }
        }
        let status = if taken_back > 0 {
            "Took back what was scheduled for the thread."
        } else {
            let has = |app: &Self, status| {
                let mut messages = thread.iter().map(|&index| &app.mailbox.messages[index]);
                messages.any(|message| message.status == status)
            };
            let (from, to, action_type, status) = if has(self, MessageStatus::New) {
                (
                    MessageStatus::New,
                    MessageStatus::Read,
                    ActionType::MarkAsRead,
                    "Marked the thread as read.",
                )
            } else {
                (
                    MessageStatus::Read,
                    MessageStatus::New,
                    ActionType::MarkAsUnread,
                    "Marked the thread as unread.",
                )
            };
            if let Some(view) = self.message_view.as_mut() {
                view.read_at = None;
            }
            for &index in thread {
                let message = &mut self.mailbox.messages[index];
                if message.status == from {
                    message.status = to;
                    let id = message.id;
                    self.change_flag(Action::new(action_type, id));
                    if self.mailbox.status_line.is_some() {
                        // It says what went wrong.
                        self.sync_message_view_state();
                        return;
                    }
                }
            }
            status
        };
        self.sync_message_view_state();
        self.report(status.to_string());
    }

    /// Open the message after the one just scheduled for `action_type`, the way the
    /// cursor moves on in the list.  Behind the last one there is nowhere to
    /// go, so that one stays and says what is going to happen to it.
    fn advance_viewer_after_action(&mut self, action_type: ActionType) {
        let before = self.mailbox.selected;
        if let Err(err) = self.open_adjacent_message(1) {
            self.mailbox.status_line = Some(format!("Failed to open the next message: {err:#}"));
        }
        if self.message_loader.is_some() && self.mailbox.selected != before {
            return;
        }
        let what = match action_type {
            ActionType::Archive => "archived".to_string(),
            ActionType::Delete => "deleted".to_string(),
            ActionType::MoveToSpam => "moved to spam".to_string(),
            ActionType::MoveToFolder { to, .. } => format!("moved to {to}"),
            _ => "moved to the inbox".to_string(),
        };
        if let Some(view) = self.message_view.as_mut() {
            view.info_line = Some(format!("Scheduled to be {what}. $ commits."));
        }
    }

    fn toggle_unread(&mut self) {
        if self.mailbox.selected.is_none() {
            return;
        }

        let Some(msg) = self.selected_loaded_message_mut() else {
            self.mailbox
                .status_line
                .get_or_insert_with(|| "Message is still loading.".to_string());
            return;
        };

        match msg.status {
            MessageStatus::New | MessageStatus::Read => {
                // Immediate flag flip — apply right away
                let new_status = if msg.status == MessageStatus::New {
                    MessageStatus::Read
                } else {
                    MessageStatus::New
                };
                msg.status = new_status;
                // Only the flag: the message stays in whatever folder it is in.
                let action_type = if new_status == MessageStatus::New {
                    ActionType::MarkAsUnread
                } else {
                    ActionType::MarkAsRead
                };
                let message_id = msg.id;
                self.change_flag(Action::new(action_type, message_id));
                return;
            }
            MessageStatus::Deleted
            | MessageStatus::Archived
            | MessageStatus::Spam
            | MessageStatus::Moved => {
                let message_id = msg.id;
                let current_status = msg.status;
                let idx = self.mailbox.selected.unwrap();

                // If there's a scheduled action for this message, undo it.
                if let Some(pos) = self
                    .scheduled_actions
                    .iter()
                    .position(|a| a.message_id == message_id)
                {
                    let removed = self.scheduled_actions.remove(pos);
                    let original_status = removed.original_status.unwrap_or(current_status);
                    if let Some(msg) = self
                        .mailbox
                        .messages
                        .iter_mut()
                        .find(|m| m.id == message_id)
                    {
                        msg.status = original_status;
                    }
                } else {
                    // Genuinely deleted/archived on server — rescue via scheduled action
                    match self.schedule_action(
                        ActionType::MoveToInboxRead,
                        message_id,
                        current_status,
                    ) {
                        ScheduleOutcome::AlreadyScheduled => {}
                        ScheduleOutcome::Added | ScheduleOutcome::Replaced => {
                            if let Some(msg) = self
                                .mailbox
                                .messages
                                .iter_mut()
                                .find(|m| m.id == message_id)
                            {
                                msg.status = MessageStatus::PendingInbox;
                            }
                        }
                    }
                }
                self.advance_selection_after_action(idx);
            }
            MessageStatus::PendingInbox => {
                let message_id = msg.id;
                let idx = self.mailbox.selected.unwrap();
                if let Some(pos) = self
                    .scheduled_actions
                    .iter()
                    .position(|a| a.message_id == message_id)
                {
                    let removed = self.scheduled_actions.remove(pos);
                    let original_status = removed.original_status.unwrap_or(MessageStatus::Read);
                    if let Some(msg) = self
                        .mailbox
                        .messages
                        .iter_mut()
                        .find(|m| m.id == message_id)
                    {
                        msg.status = original_status;
                    }
                }
                self.advance_selection_after_action(idx);
            }
        }
        self.mailbox.status_line = None;
        self.sync_message_view_state();
    }

    fn advance_selection_after_action(&mut self, current_idx: usize) {
        let len = self.visible_message_count();
        if len == 0 {
            self.mailbox.selected = None;
            return;
        }
        let next_idx = if current_idx + 1 >= len {
            len.saturating_sub(1)
        } else {
            current_idx + 1
        };
        self.mailbox.selected = Some(next_idx.min(len.saturating_sub(1)));
    }

    /// Submit immediate actions (star, important, read/unread) to the backend
    /// with priority and track them as an immediate batch.  Finalisation will
    /// NOT remove messages from the mailbox view for these batches.
    fn submit_immediate_actions(&mut self, actions: Vec<Action>) -> Result<()> {
        if actions.is_empty() {
            return Ok(());
        }

        let action_count = actions.len();
        if let Some(progress) = self.commit_progress.as_mut() {
            progress.total += action_count;
        } else {
            self.commit_progress = Some(CommitProgress {
                total: action_count,
                completed: 0,
            });
        }

        let receiver = match self.backend.apply_immediate_actions(actions.clone()) {
            Ok(receiver) => receiver,
            Err(err) => {
                if let Some(progress) = self.commit_progress.as_mut() {
                    progress.total = progress.total.saturating_sub(action_count);
                    progress.completed = progress.completed.min(progress.total);
                    if progress.total == 0 {
                        self.commit_progress = None;
                    }
                }
                return Err(err);
            }
        };

        let (listing, generation) = (self.listing(), self.mailbox.generation);
        self.commit_batches
            .push_back(CommitBatchState::new_immediate(
                actions, receiver, listing, generation,
            ));

        Ok(())
    }

    /// Hand the current batch of scheduled actions to the backend.
    ///
    /// The backend responds via the channel returned from
    /// [`MailBackend::apply_actions`]; until those updates arrive the UI can
    /// continue scheduling new work.
    fn submit_actions(&mut self, actions: Vec<Action>) -> Result<()> {
        if actions.is_empty() {
            return Ok(());
        }

        let action_count = actions.len();
        if let Some(progress) = self.commit_progress.as_mut() {
            progress.total += action_count;
        } else {
            self.commit_progress = Some(CommitProgress {
                total: action_count,
                completed: 0,
            });
        }

        let receiver = match self.backend.apply_actions(actions.clone()) {
            Ok(receiver) => receiver,
            Err(err) => {
                if let Some(progress) = self.commit_progress.as_mut() {
                    progress.total = progress.total.saturating_sub(action_count);
                    progress.completed = progress.completed.min(progress.total);
                    if progress.total == 0 {
                        self.commit_progress = None;
                    }
                }

                return Err(err);
            }
        };

        let (listing, generation) = (self.listing(), self.mailbox.generation);
        self.commit_batches.push_back(CommitBatchState::new(
            actions, receiver, listing, generation,
        ));

        Ok(())
    }

    /// Apply the scheduled actions that are `wanted`, returning whether the
    /// backend has taken them.  If it has not, they stay scheduled.
    fn commit_scheduled(&mut self, wanted: impl Fn(&Action) -> bool) -> bool {
        let (actions, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.scheduled_actions)
            .into_iter()
            .partition(wanted);
        self.scheduled_actions = others;
        if actions.is_empty() {
            return true;
        }

        if let Err(err) = self.submit_actions(actions.clone()) {
            let messages = actions.iter().map(|action| action.message_id).collect();
            self.scheduled_actions.extend(actions);
            self.report_still_scheduled(messages, &format!("{err:#}"));
            return false;
        }

        // Optimistically remove committed messages from the mailbox view.  Those
        // that stay are as they were before, until the backend has news.
        let committed: HashMap<MessageId, &Action> = actions
            .iter()
            .map(|action| (action.message_id, action))
            .collect();
        // What is done with the results of a search is not looked for again.
        let folder = self.results.is_none().then_some(self.current_mailbox);
        let backend = Arc::clone(&self.backend);
        let stays = |message: &Message, action: &Action| {
            folder.is_some_and(|it| backend.stays_listed(it, message, action.action_type))
        };

        // Remember which message the cursor is on so we can restore it.
        // Use real_selected_index() to map through filtered indices when
        // search is active.
        let selected_id = self.selected_message_id();

        let order = self.mailbox.messages.iter().map(|msg| msg.id).collect();
        let mut removed = Vec::new();
        let mut kept = Vec::new();
        for msg in self.mailbox.messages.drain(..) {
            match committed.get(&msg.id) {
                Some(action) => {
                    if stays(&msg, action) {
                        let mut settled = msg.clone();
                        settled.status = action.original_status.unwrap_or(MessageStatus::Read);
                        kept.push(settled);
                    }
                    removed.push(msg);
                }
                None => kept.push(msg),
            }
        }
        self.mailbox.messages = kept;

        if let Some(batch) = self.commit_batches.back_mut() {
            batch.removed_messages = removed;
            batch.order = order;
        }

        resequence_messages(&mut self.mailbox.messages);

        // Restore selection: find the previously selected message in the
        // remaining list.  If it was removed, clamp the index.
        if self.mailbox.messages.is_empty() {
            self.mailbox.selected = None;
            self.message_view = None;
            self.rearrange_keeping(None);
        } else {
            // The old rows are stale now; rebuild them around the message the
            // cursor was on.  If that one was removed, the cursor keeps its
            // position, clamped.
            self.rearrange_keeping(selected_id);
        }

        self.sync_message_view_state();
        self.normalize_scroll();

        true
    }

    fn open_selected_message(&mut self) -> Result<()> {
        if self.mailbox.selected.is_none() {
            return Ok(());
        }

        let message = self
            .index_to_open()
            .and_then(|index| self.mailbox.messages.get(index))
            .filter(|message| !message.is_placeholder());
        let Some(message) = message.cloned() else {
            self.mailbox
                .status_line
                .get_or_insert_with(|| "Message is still loading.".to_string());
            return Ok(());
        };

        self.begin_message_load(message, MessageLoadPurpose::View, None);
        Ok(())
    }

    /// Correct the message list's attachment marker from a body we just parsed.
    ///
    /// Until a message is opened the marker comes from a backend guess — the
    /// IMAP BODYSTRUCTURE or JMAP's `hasAttachment` — which can disagree with
    /// what the parsed MIME tree yields. Every load runs through here, so
    /// replying to, forwarding, or reopening a draft corrects the list as
    /// well, not just opening the message.
    fn sync_attachment_indicator(&mut self, message_id: MessageId, has_attachments: bool) {
        if let Some(slot) = self
            .mailbox
            .messages
            .iter_mut()
            .find(|message| message.id == message_id)
        {
            slot.has_attachments = has_attachments;
        }

        if let Some(view) = self.message_view.as_mut()
            && view.message_id == message_id
        {
            view.message.has_attachments = has_attachments;
        }
    }

    /// Install a body that finished loading in the message viewer.
    ///
    /// The mailbox may have moved on while the load ran, so the list entry is
    /// looked up again by id rather than trusting the index we started with.
    pub(crate) fn show_loaded_message(&mut self, message_id: MessageId, content: MessageContent) {
        let found = self
            .mailbox
            .messages
            .iter()
            .enumerate()
            .find(|(_, msg)| msg.id == message_id)
            .map(|(idx, msg)| (Some(idx), msg.clone()))
            .or_else(|| {
                let mut elsewhere = self.open_thread.found.iter();
                let message = elsewhere.find(|msg| msg.id == message_id)?;
                Some((None, message.clone()))
            });

        let Some((message_index, mut message)) = found else {
            self.mailbox.status_line = Some("Message is no longer in this mailbox.".to_string());
            return;
        };

        let has_attachments = marks_as_having_attachments(&content);
        message.has_attachments = has_attachments;
        self.sync_attachment_indicator(message_id, has_attachments);

        let (body, links) = sections_to_read(&content, None);
        let unsubscribe = Unsubscribe::from_headers(&content.headers);
        let invitation = content.calendar().and_then(|source| {
            calendar::parse(
                &String::from_utf8_lossy(source),
                &self.backend.own_addresses(),
            )
        });

        // Schedule mark-as-read after 3 seconds if the message is unread.
        let read_at = if message.status == MessageStatus::New && message_index.is_some() {
            Some(Instant::now() + std::time::Duration::from_secs(3))
        } else {
            None
        };

        // Defocus search when opening a message so mailbox keys work on return.
        if let Some(search) = self.search.as_mut() {
            search.focused = false;
        }

        // The selection may have moved on while the body loaded; bring it back
        // to the message the viewer is about to show, so the two agree.
        // Reading a folded thread unfolds it, so that the next message is the
        // next one in it.
        if let Some(index) = message_index {
            if self.is_thread_folded(index) {
                self.set_thread_folded(index, false);
            }
            if let Some(row) = self.row_of(index) {
                self.mailbox.selected = Some(row);
            }
        }

        // Going from message to message in a thread, it stays known.
        let is_known = self.message_view.is_some()
            && self
                .open_thread
                .whole
                .messages
                .iter()
                .any(|known| known.id == message_id);

        self.message_view = Some(MessageViewState {
            message_id: message.id,
            message_index,
            message,
            content,
            body,
            only_part: None,
            links,
            link_targets: Vec::new(),
            selected_link: None,
            link_rows: BTreeMap::new(),
            scroll: 0,
            max_scroll: 0,
            layout: None,
            height: 0,
            rows: 0,
            position: None,
            invitation,
            unsubscribe,
            unformatted: false,
            all_headers: false,
            info_line: None,
            read_at,
        });
        if !is_known {
            self.begin_thread_lookup(message_id);
        }
        self.refresh_open_thread();
    }

    /// Ask the backend for the rest of the thread of a message, which can be in
    /// other folders.
    fn begin_thread_lookup(&mut self, message_id: MessageId) {
        let backend = Arc::clone(&self.backend);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let found = backend.load_thread(message_id);
            let _ = sender.send(found.map_err(|err| format!("{err:#}")));
        });
        self.open_thread = OpenThread {
            lookup: Some(receiver),
            ..OpenThread::default()
        };
    }

    fn poll_thread_lookup(&mut self) {
        let Some(lookup) = self.open_thread.lookup.as_ref() else {
            return;
        };
        let result = match lookup.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("the worker thread exited unexpectedly".to_string())
            }
        };
        self.open_thread.lookup = None;
        let Some(view) = self.message_view.as_mut() else {
            return;
        };
        match result {
            Ok(found) => {
                self.open_thread.found = found;
                self.refresh_open_thread();
            }
            Err(err) => {
                view.info_line.get_or_insert_with(|| {
                    format!("Failed to look up the rest of the thread: {err}")
                });
            }
        }
    }

    /// Put the thread of the open message together again, after any of its
    /// messages has changed.
    fn refresh_open_thread(&mut self) {
        let whole = match &self.message_view {
            Some(view) => WholeThread::new(
                &self.mailbox.messages,
                &self.mailbox.threads,
                &self.open_thread.found,
                view.message_id,
                self.threads.order,
            ),
            None => WholeThread::default(),
        };
        self.open_thread.whole = whole;
    }

    fn open_adjacent_message(&mut self, offset: isize) -> Result<()> {
        let next = self
            .message_view
            .as_ref()
            .and_then(|view| self.message_beside(view, offset));
        let Some(next) = next else {
            return Ok(());
        };
        self.mailbox.selected = Some(next);
        self.open_selected_message()
    }

    /// The row of the open message.  One the list does not show, because it is
    /// no match of the search or in another folder, counts as where the
    /// selection is.
    fn row_of_view(&self, view: &MessageViewState) -> Option<usize> {
        view.message_index
            .and_then(|index| self.row_of(index))
            .or(self.mailbox.selected)
    }

    /// The row `offset` below the one of the open message.
    fn message_beside(&self, view: &MessageViewState, offset: isize) -> Option<usize> {
        self.row_of_view(view)?
            .checked_add_signed(offset)
            .filter(|row| *row < self.visible_message_count())
    }

    /// Open the first message of the next or previous thread.
    fn open_adjacent_thread(&mut self, forward: bool) -> Result<()> {
        let next = self
            .message_view
            .as_ref()
            .and_then(|view| self.row_of_view(view))
            .and_then(|row| self.adjacent_thread(row, forward));
        let info = match next {
            _ if !self.threads.enabled => "Threads are not shown in the message list.",
            Some(row) => {
                self.mailbox.selected = Some(row);
                return self.open_selected_message();
            }
            None if forward => "This is the last thread.",
            None => "This is the first thread.",
        };
        if let Some(view) = self.message_view.as_mut() {
            view.info_line = Some(info.to_string());
        }
        Ok(())
    }

    /// Open a message in the thread of the open one, whether or not the list
    /// shows it.
    fn open_thread_message(&mut self, id: MessageId) {
        let mut messages = self.open_thread.whole.messages.iter();
        let Some(message) = messages.find(|message| message.id == id).cloned() else {
            return;
        };
        let index = self.mailbox.messages.iter().position(|msg| msg.id == id);
        if let Some(row) = index.and_then(|index| self.row_of(index)) {
            self.mailbox.selected = Some(row);
        }
        self.begin_message_load(message, MessageLoadPurpose::View, None);
    }

    /// What is around the open message in its thread, in `max_rows` or less.
    /// `None` as well if the user does not want to see it.
    pub(crate) fn thread_map(&self, max_rows: usize) -> Option<ThreadMap> {
        if !self.threads.map {
            return None;
        }
        let open = self.message_view.as_ref()?.message_id;
        self.open_thread.whole.map(open, max_rows)
    }

    /// The message in a row of the map, and whether the mailbox lists it.
    pub(crate) fn map_entry(&self, row: &MapRow) -> (&Message, bool) {
        let whole = &self.open_thread.whole;
        (&whole.messages[row.index], whole.listed[row.index])
    }

    /// Open the message `offset` further on in the thread of the open one,
    /// whether or not the list shows threads, or that message.
    fn open_in_thread(&mut self, offset: isize) {
        let is_looking = self.open_thread.lookup.is_some();
        if let Some(id) = self.beside_in_thread(offset) {
            self.open_thread_message(id);
        } else if let Some(view) = self.message_view.as_mut() {
            view.info_line = Some(if is_looking {
                "Still looking for the rest of the thread.".to_string()
            } else if offset > 0 {
                "This is the last message in the thread.".to_string()
            } else {
                "This is the first message in the thread.".to_string()
            });
        }
    }

    fn sync_message_view_state(&mut self) {
        let message_id = match self.message_view.as_ref().map(|view| view.message_id) {
            Some(id) => id,
            None => return,
        };

        let update = self
            .mailbox
            .messages
            .iter()
            .enumerate()
            .find(|(_, msg)| msg.id == message_id)
            .map(|(idx, msg)| (idx, msg.clone()));

        match update {
            Some((idx, message)) => {
                if let Some(view) = self.message_view.as_mut() {
                    view.message_index = Some(idx);
                    view.message = message;
                }
            }
            // It never was in the list.
            None if self
                .message_view
                .as_ref()
                .is_some_and(|view| view.message_index.is_none()) => {}
            None => {
                self.message_view = None;
            }
        }
        self.refresh_open_thread();
    }

    fn update_selection_after_refresh(&mut self, current_id: Option<MessageId>) {
        if self.mailbox.messages.is_empty() {
            self.mailbox.selected = None;
            self.message_view = None;
            self.mailbox.scroll_top = 0;
            self.rearrange_keeping(None);
            return;
        }

        let before = self.mailbox.selected;
        let keep = current_id.or_else(|| self.selected_message_id());
        self.rearrange_keeping(keep);
        if self.search.is_none() {
            match (before, self.mailbox.selected) {
                (_, None) => {
                    let last = last_loaded_index(&self.mailbox.messages);
                    self.select_message_at(last.unwrap_or(self.mailbox.messages.len() - 1));
                }
                // A thread that moved past the selection takes it along on the
                // screen, rather than pulling the list away under it.
                (Some(before), Some(after)) if self.mailbox.rows.is_some() => {
                    let moved = after as isize - before as isize;
                    self.mailbox.scroll_top = self.mailbox.scroll_top.saturating_add_signed(moved);
                }
                _ => {}
            }
        }

        self.sync_message_view_state();
        self.normalize_scroll();
    }

    pub(crate) fn formatted_message_row(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> MessageRow {
        if message.is_placeholder() {
            return MessageRow {
                flags: "    ".to_string(),
                date: "Loading".to_string(),
                sender: padded_sender("Loading"),
                size: String::new(),
                subject: "Loading message...".to_string(),
                labels: Vec::new(),
                status: MessageStatus::Read,
                starred: false,
                tree: String::new(),
                same_subject: false,
                folded: 0,
            };
        }

        let lists_recipients = matches!(
            self.current_mailbox,
            MailboxKind::Sent | MailboxKind::Drafts
        );
        let display_name = if lists_recipients && self.results.is_none() {
            message.recipients_display()
        } else {
            message.sender.clone()
        };

        MessageRow {
            flags: message.flag_string(),
            date: message.formatted_received(now),
            sender: padded_sender(&display_name),
            size: format_size(message.size),
            subject: message.subject.clone(),
            labels: message.labels.clone(),
            status: message.status,
            starred: message.starred,
            tree: String::new(),
            same_subject: false,
            folded: 0,
        }
    }
}

pub(crate) struct MessageRow {
    pub(crate) flags: String,
    pub(crate) date: String,
    pub(crate) sender: String,
    pub(crate) size: String,
    pub(crate) subject: String,
    pub(crate) labels: Vec<String>,
    pub(crate) status: MessageStatus,
    pub(crate) starred: bool,
    /// The branch that leads to the message in its thread.
    pub(crate) tree: String,
    /// Whether the row above has the subject already.
    pub(crate) same_subject: bool,
    /// How many messages are folded into the row.
    pub(crate) folded: usize,
}

impl App {
    fn normalize_scroll(&mut self) {
        let len = self.visible_message_count();
        if len == 0 {
            self.mailbox.scroll_top = 0;
        } else {
            let max_top = len.saturating_sub(1);
            if self.mailbox.scroll_top > max_top {
                self.mailbox.scroll_top = max_top;
            }
        }
    }
}

/// Whether a loaded body earns its message the `@` marker in the list.
///
/// Inline parts are listed among the attachments so the save dialog can offer
/// them, but they are not what the marker means: an embedded signature logo
/// would otherwise mark half the newsletters in a mailbox, and only from the
/// moment each one was opened. Both places that correct the marker after a load
/// ask here, so the two cannot drift apart.
fn marks_as_having_attachments(content: &MessageContent) -> bool {
    content
        .attachments
        .iter()
        .any(|attachment| !attachment.inline)
}

/// What base64 turns `raw` bytes into: four characters per three bytes, plus
/// the line break MIME requires every 76 characters.
fn base64_size(raw: usize) -> usize {
    let encoded = raw.div_ceil(3) * 4;
    encoded + encoded.div_ceil(76) * 2
}

fn default_download_dir() -> PathBuf {
    if let Some(value) = env::var_os("XDG_DOWNLOAD_DIR") {
        let path = PathBuf::from(&value);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Some(mut path) = env::home_dir() {
        path.push("Downloads");
        return path;
    }
    PathBuf::from("Downloads")
}

fn sanitize_filename(name: &str) -> String {
    let trimmed = name.trim().trim_matches(['/', '\\']);
    let cleaned: String = trimmed
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '\0' => '_',
            _ => ch,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        String::new()
    } else {
        cleaned
    }
}

/// The body of a message as Markdown.  Plain text is left as it is: a patch or
/// a log would only suffer from being escaped.
fn message_as_markdown(content: &MessageContent) -> Result<String> {
    let mut texts = Vec::new();
    for section in body_sections(content) {
        // The source of an invitation is of no use to anybody.
        if section.is_calendar {
            continue;
        }
        let text = match &section.document {
            Some(document) => {
                let mut buffer = Vec::new();
                markdown::write(&mut buffer, document)?;
                without_soft_breaks(&String::from_utf8(buffer)?)
            }
            None => section.source.replace("\r\n", "\n"),
        };
        let text = text.trim_end().trim_start_matches('\n');
        if !text.is_empty() {
            texts.push(format!("{text}\n"));
        }
    }
    Ok(texts.join("\n"))
}

/// `source`, which is Markdown, with every paragraph on a single line.
///
/// tdoc wraps what it writes, and many of the places Markdown is pasted to take
/// that for line breaks.
fn without_soft_breaks(source: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_DEFINITION_LIST
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut text = String::with_capacity(source.len());
    let mut copied = 0;
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        if !matches!(event, Event::SoftBreak | Event::Code(_)) {
            continue;
        }
        for (at, _) in source[range.clone()].match_indices('\n') {
            let at = range.start + at;
            text.push_str(&source[copied..at]);
            text.push(' ');
            // The next line starts with what it is inside of: lists and quotes.
            // A `>` of the text itself would be escaped.
            let next = source[at + 1..].trim_start_matches([' ', '\t', '>']);
            copied = source.len() - next.len();
        }
    }
    text + &source[copied..]
}

/// A message as text: the headers that matter, and the body.
fn readable_text(message: &Message, content: &MessageContent) -> Result<String> {
    let one_or = |addresses: &[String], fallback: &str| match addresses {
        [] => fallback.to_string(),
        _ => addresses.join(", "),
    };
    let date = message.sent.format(&Rfc2822);
    let headers = [
        ("From", one_or(&content.from, &message.sender)),
        ("To", one_or(&content.to, &message.recipients.join(", "))),
        ("Cc", content.cc.join(", ")),
        ("Subject", message.subject.clone()),
        ("Date", date.unwrap_or_else(|_| message.sent.to_string())),
    ];
    let mut text = String::new();
    for (name, value) in headers {
        // Not even a strange subject gets to look like another header.
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
        if !value.is_empty() {
            text.push_str(&format!("{name}: {value}\n"));
        }
    }
    for section in body_sections(content) {
        let body = match &section.document {
            Some(document) => document_to_plain_text(document, PLAIN_TEXT_WIDTH)?,
            None => section.source.replace("\r\n", "\n"),
        };
        text.push('\n');
        text.push_str(body.trim_end_matches('\n'));
        text.push('\n');
    }
    Ok(text)
}

/// What to call the file a message with this subject is saved to.
fn eml_file_name(subject: &str) -> String {
    const MAX_CHARS: usize = 80;
    // More than Unix has a problem with: the file may end up elsewhere.
    let name: String = subject
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ if ch.is_control() => ' ',
            _ => ch,
        })
        .collect();
    let words = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = words
        .trim_start_matches(['.', ' '])
        .chars()
        .take(MAX_CHARS)
        .collect();
    match name.trim_end_matches(['.', ' ']) {
        "" => "message.eml".to_string(),
        name => format!("{name}.eml"),
    }
}

/// Write `raw` to the file the user asked for or, if that is a folder, to
/// `file_name` in there.  A file that exists already is left alone, and the
/// new one gets a number.
fn write_message(typed: &str, file_name: &str, raw: &[u8]) -> Result<PathBuf> {
    let path = expand_user_path(typed);
    let is_folder = typed.trim_end().ends_with(std::path::is_separator) || path.is_dir();
    let (folder, name) = if is_folder {
        (path.as_path(), file_name.to_string())
    } else {
        let name = path.file_name().context("that is not a file name")?;
        let folder = path.parent().unwrap_or(std::path::Path::new(""));
        (folder, name.to_string_lossy().into_owned())
    };
    fs::create_dir_all(folder)
        .with_context(|| format!("cannot create folder '{}'", folder.display()))?;
    let target = unique_path_in(folder, &name);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .and_then(|mut file| file.write_all(raw))
        .with_context(|| format!("cannot write '{}'", target.display()))?;
    Ok(target)
}

/// Rebuild compose attachments from a stored message's MIME parts.
///
/// Returns the attachments plus the number that could not be recovered.
/// Backends that hand out blob pointers instead of bytes (JMAP) are downloaded
/// here, one round trip per attachment, so this belongs on a worker thread --
/// [`App::begin_message_load`] is the only caller outside tests.
fn restore_compose_attachments(
    backend: &dyn MailBackend,
    content: &MessageContent,
) -> (Vec<OutgoingAttachment>, usize) {
    let mut restored = Vec::new();
    let mut unavailable = 0usize;

    // Inline parts stay behind. A forward quotes the body as text, so the
    // `cid:` references that put them there are gone -- carrying them over
    // would turn every signature logo into a file attached to the forward.
    for (idx, attachment) in content
        .attachments
        .iter()
        .filter(|attachment| !attachment.inline)
        .enumerate()
    {
        let data = match attachment.data.clone() {
            Some(data) => Some(data),
            None => match attachment.blob_id.as_deref() {
                Some(blob_id) => backend.fetch_attachment_blob(blob_id).ok(),
                None => None,
            },
        };

        match data {
            Some(data) => restored.push(OutgoingAttachment {
                filename: attachment
                    .filename
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| fallback_attachment_name(idx, &attachment.mime_type)),
                mime_type: attachment.mime_type.clone(),
                data,
            }),
            None => unavailable += 1,
        }
    }

    (restored, unavailable)
}

/// Progress-indicator text for a message load in flight.
fn message_load_label(purpose: MessageLoadPurpose, message: &Message) -> String {
    let subject = truncate_label(message.subject.trim(), 40);
    match purpose {
        MessageLoadPurpose::View => format!("Loading '{subject}'"),
        MessageLoadPurpose::Reply(ReplyKind::Author) => format!("Loading '{subject}' to reply"),
        MessageLoadPurpose::Reply(ReplyKind::All) => {
            format!("Loading '{subject}' to reply to all")
        }
        MessageLoadPurpose::Reply(ReplyKind::List) => {
            format!("Loading '{subject}' to reply to the list")
        }
        MessageLoadPurpose::Forward => format!("Loading '{subject}' to forward"),
        MessageLoadPurpose::Draft => format!("Opening draft '{subject}'"),
    }
}

fn truncate_label(value: &str, max_chars: usize) -> String {
    if value.is_empty() {
        return "(no subject)".to_string();
    }
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut truncated: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

/// The editor to hand a message to: the configured one, `$VISUAL`, which by
/// convention names the full-screen editor, then `$EDITOR`, then `vi`.  What is
/// set to nothing counts as unset.
fn editor_command(candidates: [Option<String>; 3]) -> String {
    candidates
        .into_iter()
        .flatten()
        .find(|command| !command.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string())
}

/// The file a message is edited in.  The suffix tells the editor the format.
fn editor_temp_file(format: EditorFormat) -> io::Result<NamedTempFile> {
    let suffix = match format {
        EditorFormat::Markdown => ".md",
        EditorFormat::Html => ".html",
    };
    tempfile::Builder::new().suffix(suffix).tempfile()
}

/// Append a warning to `base` when attachments could not be carried over.
///
/// Losing an attachment has to be visible: silently dropping it is how a draft
/// gets sent without the file it was about.
fn draft_status_line(base: &str, unavailable: usize) -> String {
    match unavailable {
        0 => base.to_string(),
        1 => format!("{base} 1 attachment could not be loaded and will not be sent."),
        n => format!("{base} {n} attachments could not be loaded and will not be sent."),
    }
}

/// Name to save an attachment under when the MIME part carries no filename.
///
/// Inline parts of `multipart/related` messages (embedded images, mostly) have
/// no filename, so the extension has to come from the content type instead --
/// saving them all as `.bin` would hide what they actually are.
fn fallback_attachment_name(index: usize, mime_type: &str) -> String {
    format!(
        "attachment-{}.{}",
        index + 1,
        extension_for_mime_type(mime_type)
    )
}

/// Best-effort file extension for a MIME type, mirroring [`guess_mime_type`].
///
/// Deliberately not `mime_guess`'s reverse mapping: that returns every
/// extension registered for a type in alphabetical order, so the first entry is
/// arbitrary (`application/octet-stream` starts at `aaf`, `video/x-matroska` at
/// `mk3d`).  A short table of the types that actually turn up, plus the subtype
/// when it already reads like an extension, does better.
fn extension_for_mime_type(mime_type: &str) -> String {
    let essence = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    let mapped = match essence.as_str() {
        "text/plain" => Some("txt"),
        "text/html" => Some("html"),
        "text/calendar" => Some("ics"),
        "application/json" => Some("json"),
        "application/xml" | "text/xml" => Some("xml"),
        "application/pdf" => Some("pdf"),
        "application/zip" => Some("zip"),
        "application/gzip" => Some("gz"),
        "application/x-tar" => Some("tar"),
        "application/x-7z-compressed" => Some("7z"),
        "application/x-xz" => Some("xz"),
        "application/x-rar-compressed" | "application/vnd.rar" => Some("rar"),
        "application/rtf" => Some("rtf"),
        "application/msword" => Some("doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.ms-powerpoint" => Some("ppt"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "image/jpeg" => Some("jpg"),
        "image/svg+xml" => Some("svg"),
        "image/tiff" => Some("tiff"),
        "audio/mpeg" => Some("mp3"),
        "audio/m4a" | "audio/mp4" => Some("m4a"),
        "video/quicktime" => Some("mov"),
        "video/x-matroska" => Some("mkv"),
        "message/rfc822" => Some("eml"),
        _ => None,
    };

    if let Some(ext) = mapped {
        return ext.to_string();
    }

    // Fall back to the subtype when it reads like an extension already
    // (image/png, audio/flac, image/webp, ...).
    let subtype = essence.split('/').nth(1).unwrap_or_default();
    if !subtype.is_empty()
        && subtype.len() <= 5
        && subtype.chars().all(|ch| ch.is_ascii_alphanumeric())
    {
        return subtype.to_string();
    }

    "bin".to_string()
}

fn file_name_of(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// `text` cut off after `max` characters.
fn shortened(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut short: String = text.chars().take(max.saturating_sub(1)).collect();
    short.push('…');
    short
}

/// A new temporary folder nobody else on this machine can look into.
fn private_temp_dir() -> io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("elma-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

/// Write a file only the user can read.  Nobody can write to it, so that an
/// application says right away that changes to it are not going to last.
fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o400);
    }
    options.open(path)?.write_all(bytes)
}

/// Whether opening this file would run it, or have something else run it, on
/// some system or other.
fn is_program(path: &std::path::Path, mime_type: &str, bytes: &[u8]) -> bool {
    const EXTENSIONS: &[&str] = &[
        "action",
        "app",
        "appimage",
        "apk",
        "appref-ms",
        "bash",
        "bat",
        "chm",
        "cmd",
        "com",
        "command",
        "cpl",
        "csh",
        "deb",
        "desktop",
        "dmg",
        "exe",
        "fish",
        "gadget",
        "hta",
        "inf",
        "ins",
        "iso",
        "jar",
        "jnlp",
        "js",
        "jse",
        "ksh",
        "lnk",
        "msc",
        "msh",
        "msi",
        "msix",
        "msp",
        "mst",
        "pif",
        "pkg",
        "pl",
        "ps1",
        "psm1",
        "py",
        "pyw",
        "rb",
        "reg",
        "rpm",
        "run",
        "scf",
        "scr",
        "sct",
        "sh",
        "shb",
        "shs",
        "terminal",
        "tool",
        "url",
        "vb",
        "vbe",
        "vbs",
        "vhd",
        "vhdx",
        "webloc",
        "workflow",
        "ws",
        "wsc",
        "wsf",
        "wsh",
        "xll",
        "zsh",
    ];
    const MIME_TYPES: &[&str] = &[
        "application/java-archive",
        "application/javascript",
        "application/vnd.microsoft.portable-executable",
        "application/x-desktop",
        "application/x-dosexec",
        "application/x-executable",
        "application/x-ms-shortcut",
        "application/x-msdos-program",
        "application/x-msdownload",
        "application/x-sh",
        "application/x-shellscript",
        "text/javascript",
        "text/x-shellscript",
    ];
    const MAGIC: &[&[u8]] = &[
        b"\x7fELF",
        b"MZ",
        b"#!",
        b"[Desktop Entry]",
        b"\xca\xfe\xba\xbe",
        b"\xfe\xed\xfa\xce",
        b"\xfe\xed\xfa\xcf",
        b"\xce\xfa\xed\xfe",
        b"\xcf\xfa\xed\xfe",
    ];

    // Windows disregards dots and spaces at the end of a name.
    let name = file_name_of(path);
    let extension = name
        .trim_end_matches(['.', ' '])
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    let mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    EXTENSIONS.contains(&extension.as_str())
        || MIME_TYPES.contains(&mime_type.as_str())
        || MAGIC.iter().any(|magic| bytes.starts_with(magic))
}

fn unique_path_in(folder: &std::path::Path, name: &str) -> PathBuf {
    let candidate = folder.join(name);
    if !candidate.exists() {
        return candidate;
    }

    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), Some(ext.to_string())),
        _ => (name.to_string(), None),
    };

    for counter in 1..=1_000_000 {
        let candidate_name = match ext.as_deref() {
            Some(ext) => format!("{stem} ({counter}).{ext}"),
            None => format!("{stem} ({counter})"),
        };
        let candidate = folder.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    folder.join(name)
}

/// Normalise a path as typed by the user or delivered by a terminal drop.
///
/// Handles surrounding quotes, `file://` URLs (percent-encoded), backslash
/// escapes, and `~`. Unescaping happens *before* tilde expansion so that
/// `~/My\ File.pdf` resolves -- doing it the other way round leaves the
/// backslash in the file name.
fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let unquoted = if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };

    // A `file://` URL is percent-encoded; a plain path is not and must be left
    // alone, or a file literally named "100%20" would break.
    let normalised = match unquoted.strip_prefix("file://") {
        Some(rest) => {
            // An empty or `localhost` authority both mean the local machine.
            let path = rest.strip_prefix("localhost").unwrap_or(rest);
            percent_decode(path)
        }
        None => unescape_path_chars(unquoted),
    };

    if let Some(rest) = normalised.strip_prefix("~/")
        && let Some(mut home) = env::home_dir()
    {
        home.push(rest);
        return home;
    }

    if normalised == "~"
        && let Some(home) = env::home_dir()
    {
        return home;
    }

    PathBuf::from(normalised)
}

/// Strip the backslash escapes terminals add when a dropped path contains
/// characters the shell would otherwise split on.
fn unescape_path_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.peek()
            && matches!(next, ' ' | '\t' | '\\' | '\'' | '"' | '(' | ')')
        {
            out.push(*next);
            chars.next();
            continue;
        }
        out.push(ch);
    }
    out
}

/// Content type to send an attached file as, derived from its extension.
///
/// `mime_guess` carries the full extension table -- a hand-written one always
/// misses whatever the user actually attaches (`.rs`, `.toml`, `.heic`, ...).
/// Unknown extensions become `application/octet-stream`.  Text types get an
/// explicit `charset=utf-8`, without which recipients are free to render the
/// part as Latin-1.
fn guess_mime_type(path: &std::path::Path) -> String {
    let guess = mime_guess::from_path(path).first_or_octet_stream();
    if guess.type_() == mime_guess::mime::TEXT
        && guess.get_param(mime_guess::mime::CHARSET).is_none()
    {
        format!("{}; charset=utf-8", guess.essence_str())
    } else {
        guess.essence_str().to_string()
    }
}

/// Recognise a paste that is really a drag-and-drop of files.
///
/// Terminals deliver dropped files as absolute paths, optionally as `file://`
/// URLs, quoted, or backslash-escaped. Requiring *every* candidate to be an
/// absolute path that exists keeps ordinary text pastes out of the attachment
/// path -- including a paste that happens to name a file in the current
/// directory, which is why relative paths are rejected here.
fn dropped_file_paths(text: &str) -> Option<Vec<String>> {
    let candidates = parse_paste_paths(text);
    if candidates.is_empty() {
        return None;
    }

    let all_files = candidates.iter().all(|candidate| {
        let path = expand_user_path(candidate);
        path.is_absolute() && path.is_file()
    });

    if all_files { Some(candidates) } else { None }
}

/// Split pasted text into candidate file paths.
///
/// Terminals that translate drag-and-drop into a paste may deliver one or
/// multiple paths separated by whitespace, quoted to protect embedded spaces,
/// or with literal backslash escapes. This helper returns candidates that
/// [`expand_user_path`] can subsequently normalise.
fn parse_paste_paths(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    // Fast path: multiple paths separated by newlines.
    let lines: Vec<&str> = trimmed
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    if lines.len() > 1 {
        return lines.into_iter().map(str::to_string).collect();
    }

    // Single-line: shell-split to find the token boundaries of a multi-file
    // drop. A single token is returned raw so that [`expand_user_path`] stays
    // the only place that unescapes -- otherwise a path typed as
    // `/tmp/a\ b.txt` would be unescaped twice, and a path typed with literal
    // spaces would be split into pieces.
    match shell_split(trimmed) {
        Ok(parts) if parts.len() > 1 => parts,
        _ => vec![trimmed.to_string()],
    }
}

/// What the snapshot harness needs and the main loop does not.  See
/// [`crate::test_harness`].
///
/// A `recorder` build of the binary compiles this without using it -- the
/// harness that calls it lives in the demo example, which is its own crate --
/// so dead code is expected there and only there.
#[cfg(any(test, feature = "recorder"))]
#[cfg_attr(not(test), allow(dead_code))]
impl App {
    /// Act as if the backend had found `messages` in the open thread.
    pub(crate) fn add_to_open_thread(&mut self, messages: Vec<Message>) {
        self.open_thread.found = messages;
        self.refresh_open_thread();
    }

    /// Whether any worker thread still owes an answer that would change the
    /// screen.  The harness drives [`Self::poll_backend_events`] until this is
    /// false, the way the main loop polls every frame.
    pub(crate) fn has_work_in_flight(&self) -> bool {
        self.accounts.iter().any(|account| {
            account.mailbox_loader.is_some()
                || account.message_loader.is_some()
                || account.open_thread.lookup.is_some()
                || account.search.as_ref().is_some_and(SearchState::is_running)
                || account
                    .results
                    .as_ref()
                    .is_some_and(|it| matches!(it.progress, ResultsProgress::Running { .. }))
                || !account.commit_batches.is_empty()
                || account.label_creation.is_some()
        }) || self.outgoing.is_some()
            || self.unsubscribing.is_some()
            || self.web_lookup.is_some()
            || self.saving_message.is_some()
            || self.browser_page.is_some()
            || self.copying.is_some()
            || self
                .piped_message
                .as_ref()
                .is_some_and(|piped| matches!(piped.state, PipeState::Running { .. }))
            || self
                .folder_picker
                .as_ref()
                .is_some_and(|picker| picker.loader.is_some())
            || self
                .save_attachment
                .as_ref()
                .is_some_and(|dialog| dialog.is_busy())
    }
}

/// Reaching a phase of a mailbox load that is over too quickly to catch.
#[cfg(test)]
impl App {
    /// Put the visible account's running load into `phase`.
    ///
    /// The overlay's whole content is the phase it shows, but only the first
    /// and the last -- connecting, and failing -- stay up long enough for a
    /// test to catch: the moment the header count in `Receiving` is known, the
    /// same poll delivers the messages that replace the overlay.  Setting the
    /// phase is the only way to see what it looks like on the way past.
    pub(crate) fn set_load_phase(&mut self, phase: LoadPhase) {
        if let Some(loading) = self.current_account_mut().loading.as_mut() {
            loading.phase = phase;
        }
    }
}

impl Deref for App {
    type Target = AccountState;

    fn deref(&self) -> &Self::Target {
        &self.accounts[self.active_account]
    }
}

impl DerefMut for App {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.accounts[self.active_account]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        ActionStatus, BackendEvent, FoundMessages, MailBackend, MailboxSnapshot, OutgoingMessage,
    };
    use crate::model::{Action, ActionType, Message, MessageId, MessageStatus, ThreadIds};
    use std::sync::{Mutex, mpsc};
    use time::OffsetDateTime;

    // -- Test infrastructure --------------------------------------------------

    struct NoopBackend;

    impl MailBackend for NoopBackend {
        fn load_mailbox(
            &self,
            _mailbox: MailboxKind,
        ) -> anyhow::Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
            let (_tx, rx) = mpsc::channel();
            Ok((
                MailboxSnapshot {
                    total: 0,
                    messages: vec![],
                },
                rx,
            ))
        }

        fn load_message(&self, _message_id: MessageId) -> anyhow::Result<MessageContent> {
            Ok(MessageContent::default())
        }

        fn apply_actions(
            &self,
            actions: Vec<Action>,
        ) -> anyhow::Result<mpsc::Receiver<ActionStatus>> {
            let (tx, rx) = mpsc::channel();
            for action in actions {
                let _ = tx.send(ActionStatus {
                    action,
                    result: Ok(()),
                });
            }
            Ok(rx)
        }

        fn send_message(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }

        fn save_draft(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }

        fn own_addresses(&self) -> Vec<String> {
            vec![ME.to_string()]
        }
    }

    /// The address [`NoopBackend`] sends as.
    const ME: &str = "Rob <me@example.com>";

    fn make_message(id: MessageId, status: MessageStatus) -> Message {
        Message {
            id,
            sent: OffsetDateTime::UNIX_EPOCH,
            sender: format!("sender-{id}"),
            recipients: vec![],
            subject: format!("Subject {id}"),
            size: 100,
            starred: false,
            important: false,
            answered: false,
            forwarded: false,
            draft: false,
            status,
            labels: vec![],
            uid: id as u32,
            seq: id as u32,
            has_attachments: false,
            thread: ThreadIds::default(),
            list_id: None,
        }
    }

    /// Backend that captures submitted actions without completing them.
    /// The test drives completion by draining `pending_senders`.
    struct DeferredBackend {
        /// Each `apply_actions` call pushes `(actions, sender)` here.
        pending: Mutex<Vec<(Vec<Action>, mpsc::Sender<ActionStatus>)>>,
        /// Take no actions at all.
        refuse: AtomicBool,
    }

    impl DeferredBackend {
        fn new() -> Self {
            Self {
                pending: Mutex::new(Vec::new()),
                refuse: AtomicBool::new(false),
            }
        }

        /// Complete all pending batches successfully.
        fn complete_all(&self) {
            let batches: Vec<_> = {
                let mut guard = self.pending.lock().unwrap();
                std::mem::take(&mut *guard)
            };
            for (actions, tx) in batches {
                for action in actions {
                    let _ = tx.send(ActionStatus {
                        action,
                        result: Ok(()),
                    });
                }
            }
        }

        /// Complete all pending batches, failing actions whose message ID is
        /// in `fail_ids`.
        fn complete_with_failures(&self, fail_ids: &HashSet<MessageId>) {
            let batches: Vec<_> = {
                let mut guard = self.pending.lock().unwrap();
                std::mem::take(&mut *guard)
            };
            for (actions, tx) in batches {
                for action in actions {
                    let result = if fail_ids.contains(&action.message_id) {
                        Err("simulated failure".to_string())
                    } else {
                        Ok(())
                    };
                    let _ = tx.send(ActionStatus { action, result });
                }
            }
        }
    }

    impl MailBackend for DeferredBackend {
        /// The way it is with labels.
        fn stays_listed(
            &self,
            mailbox: MailboxKind,
            message: &Message,
            action: ActionType,
        ) -> bool {
            match (mailbox, action) {
                (_, ActionType::Delete) => false,
                (MailboxKind::AllMail, _) => true,
                (MailboxKind::Folder(_), ActionType::Archive) => {
                    message.has_label(MailboxKind::Inbox)
                }
                _ => false,
            }
        }

        fn has_labels(&self) -> bool {
            true
        }

        fn list_folders(&self) -> anyhow::Result<Vec<MailboxKind>> {
            let mut folders = MailboxKind::ALL.to_vec();
            folders.extend([folder("Work"), folder("Receipts")]);
            Ok(folders)
        }

        fn create_label(&self, name: &str) -> anyhow::Result<MailboxKind> {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("not connected");
            }
            Ok(folder(name))
        }

        fn load_mailbox(
            &self,
            _mailbox: MailboxKind,
        ) -> anyhow::Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
            let (_tx, rx) = mpsc::channel();
            Ok((
                MailboxSnapshot {
                    total: 0,
                    messages: vec![],
                },
                rx,
            ))
        }

        fn load_message(&self, _message_id: MessageId) -> anyhow::Result<MessageContent> {
            Ok(MessageContent::default())
        }

        fn apply_actions(
            &self,
            actions: Vec<Action>,
        ) -> anyhow::Result<mpsc::Receiver<ActionStatus>> {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("not connected");
            }
            let (tx, rx) = mpsc::channel();
            self.pending.lock().unwrap().push((actions, tx));
            Ok(rx)
        }

        fn send_message(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }

        fn save_draft(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn test_app_with_backend(messages: Vec<Message>, backend: Arc<dyn MailBackend>) -> App {
        let (_tx, events) = mpsc::channel();
        let selected = if messages.is_empty() { None } else { Some(0) };
        let account = AccountState {
            name: "test".to_string(),
            backend,
            signature: None,
            mailbox: MailboxState {
                messages,
                selected,
                events,
                ..MailboxState::new()
            },
            message_view: None,
            commit_batches: VecDeque::new(),
            commit_progress: None,
            mailbox_loader: None,
            mailbox_load_progress: None,
            loading: None,
            loaded: true,
            reselect: None,
            connected: true,
            message_loader: None,
            open_thread: OpenThread::default(),
            label_creation: None,
            scheduled_actions: vec![],
            notice: None,
            current_mailbox: MailboxKind::Inbox,
            mailbox_generation: 0,
            search: None,
            results: None,
        };

        App {
            accounts: vec![account],
            active_account: 0,
            compose: None,
            should_quit: false,

            pending_shortcut: None,
            pending_navigation: None,
            folder_picker: None,
            help: None,
            action_menu: None,
            mouse: false,
            clicks: Clicks::default(),
            flash: None,
            save_attachment: None,
            message_prompt: None,
            command_history: CommandHistory::default(),
            link_picker: None,
            saving_message: None,
            piped_message: None,
            browser_page: None,
            outgoing: None,
            unsubscribing: None,
            web_lookup: None,
            needs_full_redraw: false,
            confirmation: None,
            failures: Vec::new(),
            passphrase: None,
            passphrase_queue: None,
            plain_text_lists: PlainTextLists::default(),
            editor: EditorSettings::default(),
            threads: ThreadSettings::default(),
            default_signature: None,
            address_book: AddressBook::default(),
            list_height: 0,
            clipboard: Box::new(|_| Err(io::Error::other("no clipboard"))),
            copying: None,
            opener: Box::new(|_| Ok(())),
            opened_files: None,
        }
    }

    fn test_app(messages: Vec<Message>) -> App {
        test_app_with_backend(messages, Arc::new(NoopBackend))
    }

    /// Hand `app` an event channel of our own, so a test can play the part of
    /// a backend.
    fn subscribe(app: &mut App) -> mpsc::Sender<BackendEvent> {
        subscribe_to(app, app.active_account)
    }

    /// [`subscribe`], but for whichever account the test names rather than the
    /// one on screen.
    fn subscribe_to(app: &mut App, index: usize) -> mpsc::Sender<BackendEvent> {
        let (tx, rx) = mpsc::channel();
        app.accounts[index].mailbox.events = rx;
        tx
    }

    /// A two-account app, both mailboxes loaded, showing the first.
    fn test_app_with_two_accounts(first: Vec<Message>, second: Vec<Message>) -> App {
        let mut app = test_app(first);
        let other = test_app(second);
        app.accounts.extend(other.accounts);
        app.accounts[1].name = "second".to_string();
        app
    }

    /// The channel half of a background account: its backend goes on watching
    /// the server while the user is looking at another account, and if nobody
    /// receives from it the queue is unbounded -- which is how a long-running
    /// client ends up holding every event it was ever sent.  So the events have
    /// to be merged into the account they belong to, seen or not.
    #[test]
    fn a_background_accounts_events_are_drained_into_it() {
        let mut app = test_app_with_two_accounts(
            vec![make_message(1, MessageStatus::Read)],
            vec![make_message(1, MessageStatus::Read)],
        );
        let background = subscribe_to(&mut app, 1);
        assert_eq!(
            app.active_account, 0,
            "the first account is the visible one"
        );

        background
            .send(BackendEvent::NewMessage(make_message(
                2,
                MessageStatus::New,
            )))
            .expect("the app still holds the receiver");
        app.poll_backend_events();

        // Merged into the account it was addressed to ...
        assert_eq!(app.accounts[1].mailbox.messages.len(), 2);
        assert_eq!(app.accounts[1].mailbox.messages[1].id, 2);
        // ... and not into the one on screen.
        assert_eq!(app.accounts[0].mailbox.messages.len(), 1);
        // Nothing left behind in the queue to accumulate.
        assert!(matches!(
            app.accounts[1].mailbox.events.try_recv(),
            Err(TryRecvError::Empty)
        ));
    }

    /// Draining a background account must not move the selection or the status
    /// line of the one being looked at.
    #[test]
    fn draining_a_background_account_leaves_the_visible_one_alone() {
        let mut app = test_app_with_two_accounts(
            vec![
                make_message(1, MessageStatus::Read),
                make_message(2, MessageStatus::Read),
            ],
            vec![make_message(1, MessageStatus::Read)],
        );
        let background = subscribe_to(&mut app, 1);
        app.accounts[0].mailbox.selected = Some(1);
        app.accounts[0].mailbox.status_line = Some("Deleted 1 message.".to_string());

        background
            .send(BackendEvent::SyncTrouble("Not syncing.".to_string()))
            .expect("the app still holds the receiver");
        app.poll_backend_events();

        assert_eq!(app.accounts[0].mailbox.selected, Some(1));
        assert_eq!(
            app.accounts[0].mailbox.status_line.as_deref(),
            Some("Deleted 1 message.")
        );
        // The trouble is recorded against the account that reported it.
        assert_eq!(
            app.accounts[1].mailbox.status_line.as_deref(),
            Some("Not syncing.")
        );
        assert!(app.accounts[1].mailbox.sync_trouble);
    }

    #[test]
    fn sync_trouble_reaches_the_status_line() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        let events = subscribe(&mut app);

        events
            .send(BackendEvent::SyncTrouble(
                "Not syncing: operation timed out. Retrying...".to_string(),
            ))
            .unwrap();
        app.poll_backend_events();
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Not syncing: operation timed out. Retrying...")
        );

        events.send(BackendEvent::SyncRecovered).unwrap();
        app.poll_backend_events();
        assert_eq!(app.mailbox.status_line.as_deref(), Some("Syncing again."));
    }

    /// A backend that recovers from trouble it never reported has nothing to
    /// take back, and must not talk over whatever the user is being told.
    #[test]
    fn recovery_without_trouble_leaves_the_status_line_alone() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        let events = subscribe(&mut app);
        app.mailbox.status_line = Some("Deleted 1 message.".to_string());

        events.send(BackendEvent::SyncRecovered).unwrap();
        app.poll_backend_events();

        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Deleted 1 message.")
        );
    }

    // -- New mail never replaces a message on screen ---------------------------

    fn listed_ids(app: &App) -> Vec<MessageId> {
        app.mailbox.messages.iter().map(|msg| msg.id).collect()
    }

    /// A commit renumbers the list locally, and a backend that missed a
    /// removal counts differently, so the position a new message claims can
    /// belong to a message the user is looking at.
    #[test]
    fn new_mail_claiming_an_occupied_row_is_added_rather_than_written_over_it() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
            make_message(3, MessageStatus::Read),
        ]);
        let events = subscribe(&mut app);

        let mut arriving = make_message(9, MessageStatus::New);
        arriving.seq = 2;
        events.send(BackendEvent::NewMessage(arriving)).unwrap();
        app.poll_backend_events();

        assert_eq!(listed_ids(&app), vec![1, 2, 3, 9]);
        let seqs: Vec<u32> = app.mailbox.messages.iter().map(|msg| msg.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4]);
    }

    /// While a commit is still being carried out, the list has dropped
    /// messages the server still counts, so new mail claims a row past the
    /// end.  Padding up to it showed a "Loading" row for every message still
    /// waiting to be moved, and nothing ever filled them in.
    #[test]
    fn new_mail_claiming_a_row_past_the_end_is_added_without_placeholders() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
        ]);
        let events = subscribe(&mut app);

        let mut arriving = make_message(9, MessageStatus::New);
        arriving.seq = 6;
        events.send(BackendEvent::NewMessage(arriving)).unwrap();
        app.poll_backend_events();

        assert_eq!(listed_ids(&app), vec![1, 2, 9]);
        assert!(app.mailbox.messages.iter().all(|msg| !msg.is_placeholder()));
        assert_eq!(app.mailbox.messages[2].seq, 3);
    }

    #[test]
    fn a_message_announced_twice_keeps_a_single_row() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
            make_message(3, MessageStatus::Read),
        ]);
        let events = subscribe(&mut app);

        let mut again = make_message(2, MessageStatus::Read);
        again.seq = 3;
        again.starred = true;
        events.send(BackendEvent::NewMessage(again)).unwrap();
        app.poll_backend_events();

        assert_eq!(listed_ids(&app), vec![1, 2, 3]);
        assert!(app.mailbox.messages[1].starred, "the update still lands");
        assert_eq!(app.mailbox.messages[1].seq, 2);
    }

    #[test]
    fn backfill_still_fills_in_placeholders() {
        let mut app = test_app(vec![
            placeholder_message(1),
            make_message(2, MessageStatus::Read),
        ]);
        let events = subscribe(&mut app);

        let mut older = make_message(7, MessageStatus::Read);
        older.seq = 1;
        events.send(BackendEvent::NewMessage(older)).unwrap();
        app.poll_backend_events();

        assert_eq!(listed_ids(&app), vec![7, 2]);
    }

    // -- schedule_action basics -----------------------------------------------

    #[test]
    fn schedule_adds_new_action() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        let outcome = app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        assert_eq!(outcome, ScheduleOutcome::Added);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Delete);
    }

    #[test]
    fn schedule_toggles_off_same_action() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        let outcome = app.schedule_action(ActionType::Delete, 1, MessageStatus::Deleted);
        assert_eq!(outcome, ScheduleOutcome::AlreadyScheduled);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Delete);
    }

    // -- Move-group replacement -----------------------------------------------

    #[test]
    fn schedule_replaces_delete_with_archive() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        let outcome = app.schedule_action(ActionType::Archive, 1, MessageStatus::Deleted);
        assert_eq!(outcome, ScheduleOutcome::Replaced);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Archive);
    }

    #[test]
    fn schedule_replaces_archive_with_delete() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.schedule_action(ActionType::Archive, 1, MessageStatus::Read);
        let outcome = app.schedule_action(ActionType::Delete, 1, MessageStatus::Archived);
        assert_eq!(outcome, ScheduleOutcome::Replaced);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Delete);
    }

    #[test]
    fn schedule_replaces_with_spam() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        let outcome = app.schedule_action(ActionType::MoveToSpam, 1, MessageStatus::Deleted);
        assert_eq!(outcome, ScheduleOutcome::Replaced);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::MoveToSpam);
    }

    #[test]
    fn schedule_replaces_move_to_inbox_variants() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Deleted)]);
        app.schedule_action(ActionType::MoveToInboxRead, 1, MessageStatus::Deleted);
        let outcome = app.schedule_action(
            ActionType::MoveToInboxUnread,
            1,
            MessageStatus::PendingInbox,
        );
        assert_eq!(outcome, ScheduleOutcome::Replaced);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(
            app.scheduled_actions[0].action_type,
            ActionType::MoveToInboxUnread
        );
    }

    #[test]
    fn replace_preserves_original_status() {
        let mut app = test_app(vec![make_message(1, MessageStatus::New)]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::New);
        app.schedule_action(ActionType::Archive, 1, MessageStatus::Deleted);
        // The original_status should still be New (from the first scheduling)
        assert_eq!(
            app.scheduled_actions[0].original_status,
            Some(MessageStatus::New)
        );
    }

    // -- Multi-message independence -------------------------------------------

    #[test]
    fn different_messages_are_independent() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
        ]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        app.schedule_action(ActionType::Delete, 2, MessageStatus::Read);
        assert_eq!(app.scheduled_actions.len(), 2);
    }

    #[test]
    fn replace_only_affects_target_message() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
        ]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        app.schedule_action(ActionType::Delete, 2, MessageStatus::Read);
        // Replace msg 1 with archive
        app.schedule_action(ActionType::Archive, 1, MessageStatus::Deleted);
        assert_eq!(app.scheduled_actions.len(), 2);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Archive);
        assert_eq!(app.scheduled_actions[0].message_id, 1);
        assert_eq!(app.scheduled_actions[1].action_type, ActionType::Delete);
        assert_eq!(app.scheduled_actions[1].message_id, 2);
    }

    #[test]
    fn same_action_again_is_idempotent_per_message() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
        ]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        app.schedule_action(ActionType::Delete, 2, MessageStatus::Read);
        // Same action on msg 1 again — no-op
        let outcome = app.schedule_action(ActionType::Delete, 1, MessageStatus::Deleted);
        assert_eq!(outcome, ScheduleOutcome::AlreadyScheduled);
        assert_eq!(app.scheduled_actions.len(), 2);
        assert_eq!(app.scheduled_actions[0].message_id, 1);
        assert_eq!(app.scheduled_actions[1].message_id, 2);
    }

    // -- Complex sequences ----------------------------------------------------

    #[test]
    fn same_action_stays_then_different_replaces() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        // Delete
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        // Same action — no-op
        let outcome = app.schedule_action(ActionType::Delete, 1, MessageStatus::Deleted);
        assert_eq!(outcome, ScheduleOutcome::AlreadyScheduled);
        assert_eq!(app.scheduled_actions.len(), 1);
        // Different action replaces
        let outcome = app.schedule_action(ActionType::Archive, 1, MessageStatus::Deleted);
        assert_eq!(outcome, ScheduleOutcome::Replaced);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Archive);
    }

    #[test]
    fn replace_then_same_action_is_idempotent() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        // Delete
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        // Replace with archive
        app.schedule_action(ActionType::Archive, 1, MessageStatus::Deleted);
        assert_eq!(app.scheduled_actions.len(), 1);
        // Same action again — stays scheduled
        let outcome = app.schedule_action(ActionType::Archive, 1, MessageStatus::Archived);
        assert_eq!(outcome, ScheduleOutcome::AlreadyScheduled);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Archive);
    }

    #[test]
    fn multiple_messages_interleaved_actions() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::New),
            make_message(3, MessageStatus::Read),
        ]);

        // Delete msg 1
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        // Archive msg 2
        app.schedule_action(ActionType::Archive, 2, MessageStatus::New);
        // Spam msg 3
        app.schedule_action(ActionType::MoveToSpam, 3, MessageStatus::Read);
        assert_eq!(app.scheduled_actions.len(), 3);

        // Replace msg 1 delete with archive
        app.schedule_action(ActionType::Archive, 1, MessageStatus::Deleted);
        assert_eq!(app.scheduled_actions.len(), 3);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Archive);

        // Same action on msg 2 — no-op
        let outcome = app.schedule_action(ActionType::Archive, 2, MessageStatus::Archived);
        assert_eq!(outcome, ScheduleOutcome::AlreadyScheduled);
        assert_eq!(app.scheduled_actions.len(), 3);

        // Verify final state: msg 1 archive, msg 2 archive, msg 3 spam
        assert_eq!(app.scheduled_actions[0].message_id, 1);
        assert_eq!(app.scheduled_actions[0].action_type, ActionType::Archive);
        assert_eq!(app.scheduled_actions[1].message_id, 2);
        assert_eq!(app.scheduled_actions[1].action_type, ActionType::Archive);
        assert_eq!(app.scheduled_actions[2].message_id, 3);
        assert_eq!(app.scheduled_actions[2].action_type, ActionType::MoveToSpam);
    }

    // -- Stress / invariant checking ------------------------------------------

    #[test]
    fn random_action_sequences_preserve_invariants() {
        let action_types = [
            ActionType::Delete,
            ActionType::Archive,
            ActionType::MoveToSpam,
            ActionType::MoveToInboxRead,
            ActionType::MoveToInboxUnread,
        ];
        let message_ids: Vec<MessageId> = (1..=5).collect();
        let messages: Vec<Message> = message_ids
            .iter()
            .map(|&id| make_message(id, MessageStatus::Read))
            .collect();
        let mut app = test_app(messages);

        // Apply 100 random-ish actions using a simple deterministic sequence
        for i in 0..100 {
            let msg_id = message_ids[i % message_ids.len()];
            let action_type = action_types[(i * 7 + i / 3) % action_types.len()];
            app.schedule_action(action_type, msg_id, MessageStatus::Read);

            // Invariant: at most one action per message
            let mut seen_ids: Vec<MessageId> =
                app.scheduled_actions.iter().map(|a| a.message_id).collect();
            seen_ids.sort();
            seen_ids.dedup();
            assert_eq!(
                seen_ids.len(),
                app.scheduled_actions.len(),
                "duplicate message_id in scheduled_actions at iteration {i}"
            );
        }
    }

    #[test]
    fn repeated_same_action_stays_scheduled() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.schedule_action(ActionType::Delete, 1, MessageStatus::Read);
        assert_eq!(app.scheduled_actions.len(), 1);
        // Pressing delete 50 more times keeps it scheduled
        for _ in 0..50 {
            let outcome = app.schedule_action(ActionType::Delete, 1, MessageStatus::Deleted);
            assert_eq!(outcome, ScheduleOutcome::AlreadyScheduled);
            assert_eq!(app.scheduled_actions.len(), 1);
        }
    }

    // -- Read/unread toggle ---------------------------------------------------

    /// The actions `backend` has been handed so far, oldest first.
    fn submitted(backend: &DeferredBackend) -> Vec<ActionType> {
        backend
            .pending
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(actions, _)| actions.iter().map(|action| action.action_type))
            .collect()
    }

    /// `u` flips the flag and nothing else.  It used to send the restore
    /// actions, which on a backend that honours them pulled the message into
    /// the Inbox from whatever folder it was read in.
    #[test]
    fn toggling_unread_only_changes_the_flag() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![make_message(1, MessageStatus::Read)],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );

        app.toggle_unread();
        assert_eq!(app.mailbox.messages[0].status, MessageStatus::New);
        app.toggle_unread();
        assert_eq!(app.mailbox.messages[0].status, MessageStatus::Read);

        assert_eq!(
            submitted(&backend),
            vec![ActionType::MarkAsUnread, ActionType::MarkAsRead]
        );
        assert!(app.scheduled_actions.is_empty());
    }

    #[test]
    fn a_failed_unread_toggle_puts_the_flag_back() {
        for (before, after) in [
            (MessageStatus::Read, MessageStatus::New),
            (MessageStatus::New, MessageStatus::Read),
        ] {
            let backend = Arc::new(DeferredBackend::new());
            let mut app = test_app_with_backend(
                vec![make_message(1, before)],
                Arc::clone(&backend) as Arc<dyn MailBackend>,
            );

            app.toggle_unread();
            assert_eq!(app.mailbox.messages[0].status, after);

            backend.complete_with_failures(&[1].into_iter().collect());
            app.poll_commit_updates();

            assert_eq!(app.mailbox.messages.len(), 1, "the message stays listed");
            assert_eq!(app.mailbox.messages[0].status, before);
        }
    }

    #[test]
    fn the_commit_indicator_counts_the_actions_of_a_batch() {
        let backend = Arc::new(DeferredBackend::new());
        let messages = (1..=12)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        let mut app = test_app_with_backend(messages, Arc::clone(&backend) as Arc<dyn MailBackend>);
        let indicator = |app: &App| app.commit_indicator().map(|(text, _)| text);

        app.toggle_unread();
        assert_eq!(indicator(&app).as_deref(), Some("[     ]"));
        backend.complete_all();
        app.poll_commit_updates();
        assert_eq!(indicator(&app), None);

        for id in 1..=10 {
            app.schedule_action(ActionType::Delete, id, MessageStatus::Read);
        }
        assert!(app.commit_scheduled(|_| true));
        assert_eq!(indicator(&app).as_deref(), Some("[     ] 0/10"));
        app.commit_progress.as_mut().unwrap().completed = 3;
        assert_eq!(indicator(&app).as_deref(), Some("[##   ] 3/10"));
    }

    // -- Concurrent staging while committing ----------------------------------

    #[test]
    fn staging_while_committing_does_not_remove_new_staged_messages() {
        let backend = Arc::new(DeferredBackend::new());
        let messages: Vec<Message> = (1..=1000)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        let mut app = test_app_with_backend(messages, Arc::clone(&backend) as Arc<dyn MailBackend>);

        assert_eq!(app.mailbox.messages.len(), 1000);

        // Stage 100 deletions (messages 1..=100).
        for id in 1..=100u64 {
            app.schedule_action(ActionType::Delete, id, MessageStatus::Read);
            // Mark the message status locally as the real schedule_delete would.
            if let Some(msg) = app.mailbox.messages.iter_mut().find(|m| m.id == id) {
                msg.status = MessageStatus::Deleted;
            }
        }
        assert_eq!(app.scheduled_actions.len(), 100);

        // Commit ($) — sends the 100 deletions to the backend.
        assert!(app.commit_scheduled(|_| true));
        assert!(
            app.scheduled_actions.is_empty(),
            "scheduled_actions should be drained after commit"
        );
        assert_eq!(app.commit_batches.len(), 1, "one batch in flight");

        // Messages are optimistically removed at commit time.
        assert_eq!(
            app.mailbox.messages.len(),
            900,
            "deleted messages removed immediately on commit"
        );

        // WHILE the delete batch is in flight, stage 100 archival actions
        // (messages 101..=200).
        for id in 101..=200u64 {
            app.schedule_action(ActionType::Archive, id, MessageStatus::Read);
            if let Some(msg) = app.mailbox.messages.iter_mut().find(|m| m.id == id) {
                msg.status = MessageStatus::Archived;
            }
        }
        assert_eq!(
            app.scheduled_actions.len(),
            100,
            "100 archive actions staged"
        );

        // Now complete the delete batch in the backend.
        backend.complete_all();

        // Poll so the app sees the completions and finalizes.
        app.poll_commit_updates();

        // Still 900 — no further removal needed since messages were already gone.
        assert_eq!(
            app.mailbox.messages.len(),
            900,
            "900 messages remain after deletes finalized"
        );

        // The 100 archive actions should still be staged (not committed).
        assert_eq!(
            app.scheduled_actions.len(),
            100,
            "archive actions still in staging"
        );

        // None of the archived messages should have been removed.
        let archived_count = app
            .mailbox
            .messages
            .iter()
            .filter(|m| m.status == MessageStatus::Archived)
            .count();
        assert_eq!(
            archived_count, 100,
            "all 100 archived messages still present"
        );

        // Verify the deleted messages are gone.
        let deleted_present = app
            .mailbox
            .messages
            .iter()
            .any(|m| m.id >= 1 && m.id <= 100);
        assert!(
            !deleted_present,
            "deleted messages should have been removed"
        );
    }

    #[test]
    fn failed_actions_put_messages_back_where_they_were_and_stay_scheduled() {
        let backend = Arc::new(DeferredBackend::new());
        let messages: Vec<Message> = (1..=10)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        let mut app = test_app_with_backend(messages, Arc::clone(&backend) as Arc<dyn MailBackend>);

        assert_eq!(app.mailbox.messages.len(), 10);

        // Stage deletions for messages 1..=5.
        for id in 1..=5u64 {
            app.schedule_action(ActionType::Delete, id, MessageStatus::Read);
            if let Some(msg) = app.mailbox.messages.iter_mut().find(|m| m.id == id) {
                msg.status = MessageStatus::Deleted;
            }
        }
        assert_eq!(app.scheduled_actions.len(), 5);

        // Commit — messages should be optimistically removed.
        assert!(app.commit_scheduled(|_| true));
        assert_eq!(
            app.mailbox.messages.len(),
            5,
            "5 messages removed on commit"
        );
        assert!(app.scheduled_actions.is_empty());

        // Complete the batch with failures for messages 2 and 4.
        let fail_ids: HashSet<MessageId> = [2, 4].iter().copied().collect();
        backend.complete_with_failures(&fail_ids);

        // New mail in the meantime goes to the end.
        app.mailbox
            .messages
            .push(make_message(11, MessageStatus::New));
        app.mailbox.selected = Some(1);

        // Poll and finalize.
        app.poll_commit_updates();

        let ids: Vec<_> = app.mailbox.messages.iter().map(|m| m.id).collect();
        assert_eq!(ids, [2, 4, 6, 7, 8, 9, 10, 11], "back in their places");
        assert_eq!(
            app.selected_message_id(),
            Some(7),
            "the cursor stays where it was"
        );
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Failed to apply 2 action(s), still scheduled: simulated failure")
        );

        for id in [2, 4] {
            let msg = app
                .mailbox
                .messages
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("message {id} should have been re-inserted"));
            assert_eq!(
                msg.status,
                MessageStatus::Deleted,
                "message {id} should show what is still scheduled for it"
            );
        }

        // Successfully deleted messages (1, 3, 5) should still be gone.
        for id in [1, 3, 5] {
            assert!(
                !app.mailbox.messages.iter().any(|m| m.id == id),
                "message {id} should remain removed (succeeded)"
            );
        }

        // Failed actions should be re-queued in scheduled_actions.
        assert_eq!(app.scheduled_actions.len(), 2, "2 failed actions re-queued");
        let requeued_ids: HashSet<MessageId> =
            app.scheduled_actions.iter().map(|a| a.message_id).collect();
        assert!(requeued_ids.contains(&2));
        assert!(requeued_ids.contains(&4));

        // Undoing one of them brings its own status back.
        app.mailbox.selected = Some(0);
        app.toggle_unread();
        assert_eq!(app.mailbox.messages[0].status, MessageStatus::Read);
        assert_eq!(app.scheduled_actions.len(), 1);
    }

    /// An app in which archiving message 1 has failed.
    fn app_with_failed_action(backend: &Arc<DeferredBackend>) -> App {
        let messages = (1..=3)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        let backend_of_app = Arc::clone(backend) as Arc<dyn MailBackend>;
        let mut app = test_app_with_backend(messages, backend_of_app);
        app.schedule_action(ActionType::Archive, 1, MessageStatus::Read);
        assert!(app.commit_scheduled(|_| true));
        backend.complete_with_failures(&HashSet::from([1]));
        app
    }

    #[test]
    fn only_the_actions_that_failed_are_tried_again() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_with_failed_action(&backend);
        app.schedule_action(ActionType::Delete, 2, MessageStatus::Read);
        app.poll_backend_events();
        assert_eq!(
            app.question().map(|question| question.text).as_deref(),
            Some("Failed to apply 1 action(s): simulated failure")
        );

        press(&mut app, KeyCode::Char('r'));
        assert!(app.question().is_none());
        let submitted: Vec<_> = (backend.pending.lock().unwrap().iter())
            .flat_map(|(actions, _)| actions.iter().map(|action| action.message_id))
            .collect();
        assert_eq!(submitted, [1]);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].message_id, 2);

        backend.complete_all();
        app.poll_backend_events();
        assert!(app.question().is_none());
        let ids: Vec<_> = app.mailbox.messages.iter().map(|m| m.id).collect();
        assert_eq!(ids, [2, 3]);
    }

    #[test]
    fn failed_actions_can_be_left_scheduled() {
        let mut app = app_with_failed_action(&Arc::new(DeferredBackend::new()));
        app.poll_backend_events();
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(app.scheduled_actions.len(), 1, "not taken as a command");
        assert!(app.question().is_some());

        // Quitting has a question of its own.
        ctrl_q(&mut app);
        let text = app.question().map(|question| question.text).unwrap();
        assert!(text.starts_with("Quit without"), "{text}");
        press(&mut app, KeyCode::Char('n'));

        press(&mut app, KeyCode::Esc);
        app.poll_backend_events();
        assert!(app.question().is_none());
        assert_eq!(app.scheduled_actions.len(), 1);
    }

    #[test]
    fn a_failure_waits_until_no_typing_is_interrupted() {
        let mut app = app_with_failed_action(&Arc::new(DeferredBackend::new()));
        app.open_compose();
        app.poll_backend_events();
        assert!(app.question().is_none());
        press(&mut app, KeyCode::Char('r'));
        let compose = app.compose.as_ref().expect("compose is open");
        assert_eq!(compose.field_data(ComposeField::To).0, "r");

        app.compose = None;
        app.open_search();
        assert!(app.question().is_none());
        app.search = None;
        assert!(app.question().is_some());

        // There is nothing to try again once the action is taken back.
        app.scheduled_actions.clear();
        app.poll_backend_events();
        assert!(app.question().is_none());
        assert!(app.failures.is_empty());
    }

    #[test]
    fn a_failure_in_another_account_is_tried_again_there() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_two_accounts(vec![], vec![]);
        app.accounts[1].backend = Arc::clone(&backend) as Arc<dyn MailBackend>;
        app.accounts[1].mailbox.messages = vec![make_message(1, MessageStatus::Read)];
        app.with_account(1, |app| {
            app.schedule_action(ActionType::Archive, 1, MessageStatus::Read);
            assert!(app.commit_scheduled(|_| true));
        });
        backend.complete_with_failures(&HashSet::from([1]));
        app.poll_backend_events();

        let text = app.question().map(|question| question.text).unwrap();
        let name = app.accounts[1].name.clone();
        assert!(
            text.starts_with(&format!("{name}: Failed to apply")),
            "{text}"
        );
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(backend.pending.lock().unwrap().len(), 1);
        assert_eq!(app.active_account, 0);
    }

    #[test]
    fn a_commit_that_is_refused_loses_nothing() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![make_message(1, MessageStatus::Read)],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        app.schedule_action(ActionType::Archive, 1, MessageStatus::Read);
        backend
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);

        press(&mut app, KeyCode::Char('$'));
        let expected = "Failed to apply 1 action(s): not connected";
        let text = |app: &App| app.question().map(|question| question.text);
        assert_eq!(text(&app).as_deref(), Some(expected));
        press(&mut app, KeyCode::Esc);

        // Nor does it go elsewhere without them.
        let archive = NavigationTarget::Mailbox(MailboxKind::Archive);
        app.begin_navigation(archive).unwrap();
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(text(&app).as_deref(), Some(expected));
        assert_eq!(app.current_mailbox, MailboxKind::Inbox);
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.mailbox.messages.len(), 1);

        backend
            .refuse
            .store(false, std::sync::atomic::Ordering::SeqCst);
        press(&mut app, KeyCode::Char('r'));
        assert!(app.question().is_none());
        assert_eq!(backend.pending.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_message_goes_back_next_to_its_nearest_neighbour() {
        let put_back = |present: &[MessageId], order: &[MessageId], id| {
            let mut messages: Vec<_> = present
                .iter()
                .map(|id| make_message(*id, MessageStatus::Read))
                .collect();
            reinsert_message(&mut messages, order, make_message(id, MessageStatus::Read));
            messages.iter().map(|m| m.id).collect::<Vec<_>>()
        };
        assert_eq!(put_back(&[1, 2, 4], &[1, 2, 3, 4], 3), [1, 2, 3, 4]);
        assert_eq!(put_back(&[1, 5], &[1, 2, 3, 4, 5], 4), [1, 4, 5]);
        assert_eq!(put_back(&[2, 9], &[1, 2], 1), [1, 2, 9]);
        assert_eq!(put_back(&[1, 9], &[1, 2], 2), [1, 2, 9]);
        assert_eq!(put_back(&[9], &[1, 2], 2), [2, 9]);
        assert_eq!(put_back(&[1, 2], &[1, 2], 2), [1, 2], "already back");
    }

    // -- Commits settle where they were made -----------------------------------

    /// Answering `y` to "Apply now?" commits and opens the next mailbox at
    /// once, so a failure arrives while another list is on screen.
    #[test]
    fn a_failure_after_switching_mailbox_is_reported_not_folded_into_the_new_list() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![
                make_message(1, MessageStatus::Read),
                make_message(2, MessageStatus::Read),
            ],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        app.scheduled_actions.push(Action::with_original_status(
            ActionType::Archive,
            1,
            MessageStatus::Read,
        ));
        assert!(app.commit_scheduled(|_| true));

        app.switch_mailbox(MailboxKind::Archive).unwrap();
        pump_until(&mut app, "the archive to load", |app| {
            app.mailbox_loader.is_none()
        });

        backend.complete_with_failures(&std::collections::HashSet::from([1]));
        app.poll_backend_events();

        assert!(
            app.mailbox.messages.is_empty(),
            "the Inbox message must not turn up in Archive"
        );
        assert!(app.scheduled_actions.is_empty());
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Failed to apply 1 action(s) in Inbox: simulated failure")
        );
        let question = app.question().expect("the user is told");
        assert_eq!(question.answers, [(KeyCode::Esc, "Close")]);
        press(&mut app, KeyCode::Char('r'));
        assert!(app.question().is_some());
        press(&mut app, KeyCode::Esc);
        assert!(app.question().is_none());
    }

    #[test]
    fn a_commit_settles_in_its_account_while_another_is_on_screen() {
        let mut app =
            test_app_with_two_accounts(vec![make_message(1, MessageStatus::Read)], vec![]);
        app.scheduled_actions.push(Action::with_original_status(
            ActionType::Archive,
            1,
            MessageStatus::Read,
        ));
        assert!(app.commit_scheduled(|_| true));
        app.active_account = 1;

        app.poll_backend_events();

        assert!(app.accounts[0].commit_batches.is_empty());
        assert_eq!(
            app.accounts[0].mailbox.status_line.as_deref(),
            Some("Actions committed.")
        );
    }

    // -- Attachment paths -----------------------------------------------------

    #[test]
    fn expand_user_path_unescapes_before_expanding_tilde() {
        let Some(home) = env::home_dir() else {
            return;
        };
        // Escapes have to be stripped first, or the file name keeps the
        // backslash and the read fails.
        assert_eq!(
            expand_user_path("~/My\\ File.pdf"),
            home.join("My File.pdf")
        );
    }

    #[test]
    fn expand_user_path_decodes_file_urls() {
        assert_eq!(
            expand_user_path("file:///tmp/My%20File.pdf"),
            PathBuf::from("/tmp/My File.pdf")
        );
        assert_eq!(
            expand_user_path("file://localhost/tmp/report.pdf"),
            PathBuf::from("/tmp/report.pdf")
        );
    }

    #[test]
    fn expand_user_path_leaves_plain_paths_percent_encoded() {
        // Only `file://` URLs are percent-encoded; a real file may be named
        // "100%20done".
        assert_eq!(
            expand_user_path("/tmp/100%20done.txt"),
            PathBuf::from("/tmp/100%20done.txt")
        );
    }

    #[test]
    fn expand_user_path_strips_quotes() {
        assert_eq!(
            expand_user_path("\"/tmp/my file.txt\""),
            PathBuf::from("/tmp/my file.txt")
        );
        assert_eq!(
            expand_user_path("'/tmp/my file.txt'"),
            PathBuf::from("/tmp/my file.txt")
        );
    }

    #[test]
    fn parse_paste_paths_keeps_single_path_raw() {
        // A single token stays escaped so expand_user_path is the only place
        // that unescapes -- otherwise the value is unescaped twice.
        assert_eq!(
            parse_paste_paths("/tmp/a\\ b.txt"),
            vec!["/tmp/a\\ b.txt".to_string()]
        );
        assert_eq!(
            expand_user_path(&parse_paste_paths("/tmp/a\\ b.txt")[0]),
            PathBuf::from("/tmp/a b.txt")
        );
    }

    #[test]
    fn unescaped_spaces_in_a_pasted_path_are_not_a_drop() {
        // Terminals escape or quote spaces when they deliver a drop, so an
        // unescaped space means this is text: it splits into tokens that are
        // not all files, and therefore gets typed instead of attached.
        // (A path typed into the attach prompt never comes through here -- the
        // prompt hands its raw value straight to attach_file_from_path.)
        assert!(parse_paste_paths("/tmp/my file.txt").len() > 1);
        assert_eq!(dropped_file_paths("/tmp/my file.txt"), None);
    }

    #[test]
    fn parse_paste_paths_splits_multi_file_drops() {
        assert_eq!(
            parse_paste_paths("/tmp/a.txt\n/tmp/b.txt"),
            vec!["/tmp/a.txt".to_string(), "/tmp/b.txt".to_string()]
        );
        assert_eq!(
            parse_paste_paths("'/tmp/a b.txt' '/tmp/c.txt'"),
            vec!["/tmp/a b.txt".to_string(), "/tmp/c.txt".to_string()]
        );
    }

    #[test]
    fn dropped_file_paths_accepts_existing_absolute_paths() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        let path = file.path().to_string_lossy().into_owned();
        assert_eq!(dropped_file_paths(&path), Some(vec![path.clone()]));
    }

    #[test]
    fn dropped_file_paths_rejects_ordinary_text() {
        assert_eq!(dropped_file_paths("Hello there, please review"), None);
        assert_eq!(dropped_file_paths(""), None);
        // Relative paths are rejected even when they exist, so pasting a word
        // that happens to name a file in the cwd still types as text.
        assert_eq!(dropped_file_paths("Cargo.toml"), None);
    }

    #[test]
    fn dropped_file_paths_requires_every_candidate_to_exist() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        let existing = file.path().to_string_lossy().into_owned();
        let text = format!("{existing}\n/tmp/definitely-not-here-9d3f1a.txt");
        assert_eq!(dropped_file_paths(&text), None);
    }

    #[test]
    fn fallback_attachment_name_uses_mime_extension() {
        assert_eq!(fallback_attachment_name(0, "image/png"), "attachment-1.png");
        assert_eq!(
            fallback_attachment_name(2, "application/pdf"),
            "attachment-3.pdf"
        );
        assert_eq!(
            fallback_attachment_name(0, "image/jpeg; name=x"),
            "attachment-1.jpg"
        );
        assert_eq!(
            fallback_attachment_name(0, "application/octet-stream"),
            "attachment-1.bin"
        );
        assert_eq!(
            fallback_attachment_name(0, "text/plain"),
            "attachment-1.txt"
        );
    }

    #[test]
    fn guess_mime_type_covers_common_extensions() {
        let guess = |name: &str| guess_mime_type(std::path::Path::new(name));

        assert_eq!(guess("/tmp/report.pdf"), "application/pdf");
        assert_eq!(guess("/tmp/photo.HEIC"), "image/heic");
        assert_eq!(guess("/tmp/clip.mkv"), "video/x-matroska");
        assert_eq!(guess("/tmp/archive.7z"), "application/x-7z-compressed");
        assert_eq!(guess("/tmp/song.flac"), "audio/flac");
        assert_eq!(guess("/tmp/no-extension"), "application/octet-stream");
        assert_eq!(guess("/tmp/unknown.qqq"), "application/octet-stream");
    }

    #[test]
    fn guess_mime_type_marks_text_as_utf8() {
        let guess = |name: &str| guess_mime_type(std::path::Path::new(name));

        // Without the charset a recipient may decode these as Latin-1.
        assert_eq!(guess("/tmp/notes.txt"), "text/plain; charset=utf-8");
        assert_eq!(guess("/tmp/main.rs"), "text/x-rust; charset=utf-8");
        assert_eq!(guess("/tmp/config.toml"), "text/x-toml; charset=utf-8");
        assert_eq!(guess("/tmp/data.csv"), "text/csv; charset=utf-8");
        // Binary types are left alone.
        assert_eq!(guess("/tmp/logo.png"), "image/png");
    }

    #[test]
    fn extension_for_mime_type_prefers_the_explicit_table() {
        // Ambiguous types come from the table.
        assert_eq!(extension_for_mime_type("text/plain"), "txt");
        assert_eq!(extension_for_mime_type("text/plain; charset=utf-8"), "txt");
        assert_eq!(extension_for_mime_type("image/jpeg"), "jpg");
        // Prefixed subtypes have no usable subtype, so they are listed too.
        assert_eq!(extension_for_mime_type("video/x-matroska"), "mkv");
        assert_eq!(extension_for_mime_type("application/x-7z-compressed"), "7z");
        // Subtypes that already read like an extension need no entry.
        assert_eq!(extension_for_mime_type("image/heic"), "heic");
        assert_eq!(extension_for_mime_type("audio/flac"), "flac");
        // Unknown types stay generic rather than guessing.
        assert_eq!(extension_for_mime_type("application/x-made-up"), "bin");
        assert_eq!(extension_for_mime_type("application/octet-stream"), "bin");
    }

    #[test]
    fn sanitize_filename_cannot_escape_the_target_folder() {
        // A MIME filename is attacker-controlled, so every separator has to
        // become part of the name instead of a directory step.
        assert_eq!(sanitize_filename("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(sanitize_filename("/etc/passwd"), "etc_passwd");
        assert_eq!(
            sanitize_filename("nested/dir/report.pdf"),
            "nested_dir_report.pdf"
        );
        assert_eq!(sanitize_filename("C:\\Windows\\hosts"), "C:_Windows_hosts");
        assert_eq!(sanitize_filename("evil\0.txt"), "evil_.txt");
    }

    #[test]
    fn sanitize_filename_rejects_names_that_carry_no_content() {
        // The caller falls back to `attachment-N.ext` on an empty result, so
        // "." and ".." must not survive as usable names.
        assert_eq!(sanitize_filename(".."), "");
        assert_eq!(sanitize_filename("."), "");
        assert_eq!(sanitize_filename("   "), "");
        assert_eq!(sanitize_filename("/"), "");
        assert_eq!(sanitize_filename(""), "");
        // Leading dots are only a problem on their own.
        assert_eq!(sanitize_filename("..invoice.pdf"), "..invoice.pdf");
        assert_eq!(sanitize_filename("  report.pdf  "), "report.pdf");
    }

    #[test]
    fn unique_path_in_never_overwrites_an_existing_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let folder = dir.path();

        // Nothing there yet: the name is used as is.
        assert_eq!(
            unique_path_in(folder, "report.pdf"),
            folder.join("report.pdf")
        );

        // The counter goes before the extension, not after it.
        fs::write(folder.join("report.pdf"), b"first").expect("write");
        assert_eq!(
            unique_path_in(folder, "report.pdf"),
            folder.join("report (1).pdf")
        );

        // And it keeps counting rather than reusing " (1)".
        fs::write(folder.join("report (1).pdf"), b"second").expect("write");
        assert_eq!(
            unique_path_in(folder, "report.pdf"),
            folder.join("report (2).pdf")
        );
    }

    #[test]
    fn unique_path_in_handles_names_without_an_extension() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let folder = dir.path();

        fs::write(folder.join("notes"), b"first").expect("write");
        assert_eq!(unique_path_in(folder, "notes"), folder.join("notes (1)"));

        // A dotfile has no stem, so the leading dot is not an extension either.
        fs::write(folder.join(".gitignore"), b"first").expect("write");
        assert_eq!(
            unique_path_in(folder, ".gitignore"),
            folder.join(".gitignore (1)")
        );
    }

    // -- Compose focus order --------------------------------------------------

    fn outgoing_attachment(filename: &str) -> OutgoingAttachment {
        OutgoingAttachment {
            filename: filename.to_string(),
            mime_type: "application/pdf".to_string(),
            data: b"%PDF-1.7".to_vec(),
        }
    }

    #[test]
    fn focus_sequence_skips_the_attachment_list_when_there_is_none() {
        let mut compose = ComposeState::default();
        assert_eq!(
            compose.focus_sequence(),
            vec![
                ComposeFocus::Field(ComposeField::To),
                ComposeFocus::Field(ComposeField::Cc),
                ComposeFocus::Field(ComposeField::Bcc),
                ComposeFocus::Field(ComposeField::Subject),
                ComposeFocus::Body,
                ComposeFocus::Button(ComposeButton::Attach),
                ComposeFocus::Button(ComposeButton::Cancel),
                ComposeFocus::Button(ComposeButton::Edit),
                ComposeFocus::Button(ComposeButton::Draft),
                ComposeFocus::Button(ComposeButton::Send),
            ]
        );

        // Tab from the last header lands on the body, not on an empty list.
        compose.set_focus(ComposeFocus::Field(ComposeField::Subject));
        compose.focus_next();
        assert_eq!(compose.focus(), ComposeFocus::Body);

        // And Shift+Tab from the first field wraps to the last button.
        compose.set_focus(ComposeFocus::Field(ComposeField::To));
        compose.focus_prev();
        assert_eq!(compose.focus(), ComposeFocus::Button(ComposeButton::Send));
    }

    #[test]
    fn focus_sequence_includes_the_attachment_list_once_a_file_is_attached() {
        let mut compose = ComposeState::default();
        compose.add_attachment(outgoing_attachment("invoice.pdf"));

        assert_eq!(
            compose.focus_sequence(),
            vec![
                ComposeFocus::Field(ComposeField::To),
                ComposeFocus::Field(ComposeField::Cc),
                ComposeFocus::Field(ComposeField::Bcc),
                ComposeFocus::Field(ComposeField::Subject),
                ComposeFocus::Attachments,
                ComposeFocus::Body,
                ComposeFocus::Button(ComposeButton::Attach),
                ComposeFocus::Button(ComposeButton::Cancel),
                ComposeFocus::Button(ComposeButton::Edit),
                ComposeFocus::Button(ComposeButton::Draft),
                ComposeFocus::Button(ComposeButton::Send),
            ]
        );

        // The list sits between the headers and the body in both directions.
        compose.set_focus(ComposeFocus::Field(ComposeField::Subject));
        compose.focus_next();
        assert_eq!(compose.focus(), ComposeFocus::Attachments);
        compose.focus_next();
        assert_eq!(compose.focus(), ComposeFocus::Body);
        compose.focus_prev();
        assert_eq!(compose.focus(), ComposeFocus::Attachments);
    }

    // -- Attachment indicator -------------------------------------------------

    #[test]
    fn the_message_list_marks_messages_that_carry_attachments() {
        let mut message = make_message(1, MessageStatus::Read);
        let app = test_app(vec![message.clone()]);

        assert_eq!(
            app.formatted_message_row(&message, OffsetDateTime::UNIX_EPOCH)
                .flags,
            "    ",
            "no attachments, no marker"
        );

        message.has_attachments = true;
        assert_eq!(
            app.formatted_message_row(&message, OffsetDateTime::UNIX_EPOCH)
                .flags,
            "   @"
        );

        // The marker has its own column, so it survives the other flags.
        message.status = MessageStatus::New;
        message.starred = true;
        message.answered = true;
        assert_eq!(
            app.formatted_message_row(&message, OffsetDateTime::UNIX_EPOCH)
                .flags,
            "N*↩@"
        );
    }

    #[test]
    fn opening_a_message_corrects_the_attachment_indicator() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app(vec![message]);

        // The list said "no attachments" -- the parsed message says otherwise.
        app.show_loaded_message(
            1,
            MessageContent {
                attachments: vec![attachment(
                    Some("invoice.pdf"),
                    "application/pdf",
                    Some(b"%PDF-1.7"),
                    None,
                )],
                ..Default::default()
            },
        );

        assert!(app.mailbox.messages[0].has_attachments);
        assert!(
            app.message_view
                .as_ref()
                .is_some_and(|view| view.message.has_attachments),
            "the open viewer has to agree with the list"
        );

        // And the correction works the other way round, too.
        app.mailbox.messages[0].has_attachments = true;
        app.show_loaded_message(1, MessageContent::default());
        assert!(!app.mailbox.messages[0].has_attachments);
    }

    #[test]
    fn forwarding_a_message_corrects_the_attachment_indicator_too() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app(vec![message.clone()]);

        // No viewer is involved here: the body was fetched to seed compose.
        // The list still has to learn what the fetch found.
        app.deliver_loaded_message(
            message,
            MessageLoadPurpose::Forward,
            LoadedMessage {
                content: MessageContent {
                    attachments: vec![attachment(
                        Some("invoice.pdf"),
                        "application/pdf",
                        Some(b"%PDF-1.7"),
                        None,
                    )],
                    ..Default::default()
                },
                attachments: Vec::new(),
                unavailable: 0,
            },
        );

        assert!(app.compose.is_some(), "forwarding opens compose");
        assert!(app.mailbox.messages[0].has_attachments);
    }

    /// Draw the whole UI into a test terminal and return it line by line.
    fn rendered_screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        use ratatui::{Terminal, backend::TestBackend};

        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::render(frame, app, crate::ui::ThemeKind::Dark.into()))
            .expect("draw");

        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn the_attachment_marker_reaches_the_screen() {
        let mut with = make_message(1, MessageStatus::Read);
        with.has_attachments = true;
        with.subject = "Has an attachment".to_string();
        let mut without = make_message(2, MessageStatus::Read);
        without.subject = "Plain text only".to_string();

        let mut app = test_app(vec![with, without]);
        let screen = rendered_screen(&mut app, 100, 12);

        let marked = screen
            .iter()
            .find(|line| line.contains("Has an attachment"))
            .expect("the message list shows the first message");
        assert!(
            marked.contains('@'),
            "the attachment marker has to be drawn, got {marked:?}"
        );

        let unmarked = screen
            .iter()
            .find(|line| line.contains("Plain text only"))
            .expect("the message list shows the second message");
        assert!(
            !unmarked.contains('@'),
            "a message without attachments stays unmarked, got {unmarked:?}"
        );
    }

    #[test]
    fn text_field_insert_str_flattens_pasted_text() {
        let mut field = TextFieldState::default();
        // Enclosing line breaks (the terminal's) go away; the inner one becomes
        // a separator rather than gluing the addresses together.
        assert!(field.insert_str("first@example.com\nsecond@example.com\n"));
        assert_eq!(field.value, "first@example.com second@example.com");
        assert_eq!(field.cursor, text_len(&field.value));

        // Inserts at the cursor rather than appending, and keeps a deliberate
        // trailing space.
        field.move_home();
        field.insert_str("zero@example.com, ");
        assert_eq!(
            field.value,
            "zero@example.com, first@example.com second@example.com"
        );
        assert_eq!(field.cursor, text_len("zero@example.com, "));
    }

    #[test]
    fn draft_status_line_reports_lost_attachments() {
        assert_eq!(draft_status_line("Editing draft.", 0), "Editing draft.");
        assert!(draft_status_line("Editing draft.", 1).contains("1 attachment"));
        assert!(draft_status_line("Editing draft.", 3).contains("3 attachments"));
    }

    /// A reopened draft is addressed from the draft itself: the list knows
    /// nothing of Cc and Bcc, and re-saving deletes the old copy, so whatever
    /// is not restored here is gone for good.
    #[test]
    fn reopening_a_draft_restores_to_cc_and_bcc() {
        let mut message = make_message(1, MessageStatus::Read);
        // What a Gmail envelope gives the list: a name, which will not send.
        message.recipients = vec!["Doe, John".to_string()];
        let mut app = test_app(vec![message.clone()]);

        app.deliver_loaded_message(
            message,
            MessageLoadPurpose::Draft,
            LoadedMessage {
                content: MessageContent {
                    to: vec!["\"Doe, John\" <john@example.com>".to_string()],
                    cc: vec!["ann@example.com".to_string(), "bob@example.com".to_string()],
                    bcc: vec!["boss@example.com".to_string()],
                    ..Default::default()
                },
                attachments: Vec::new(),
                unavailable: 0,
            },
        );

        let compose = app.compose.as_ref().expect("the draft opens in compose");
        assert_eq!(
            compose.field_data(ComposeField::To).0,
            "\"Doe, John\" <john@example.com>"
        );
        assert_eq!(
            compose.field_data(ComposeField::Cc).0,
            "ann@example.com, bob@example.com"
        );
        assert_eq!(compose.field_data(ComposeField::Bcc).0, "boss@example.com");

        // And saving it again writes back what was there.
        let outgoing = compose.to_outgoing().expect("the draft serialises");
        assert_eq!(outgoing.to, ["\"Doe, John\" <john@example.com>"]);
        assert_eq!(outgoing.cc, ["ann@example.com", "bob@example.com"]);
        assert_eq!(outgoing.bcc, ["boss@example.com"]);
    }

    /// A received message filed under "RFC drafts" is mail to read: opened for
    /// editing, it would be deleted once sent.
    #[test]
    fn only_a_draft_opens_for_editing_whatever_the_labels_say() {
        let mut received = make_message(1, MessageStatus::Read);
        received.labels = vec!["RFC drafts".to_string()];
        let mut draft = make_message(2, MessageStatus::Read);
        draft.draft = true;
        let mut app = test_app(vec![received, draft]);

        press(&mut app, KeyCode::Enter);
        pump_until(&mut app, "the message to open", |app| {
            app.message_loader.is_none()
        });
        assert!(app.message_view.is_some());
        assert!(app.compose.is_none());

        press(&mut app, KeyCode::Esc);
        app.mailbox.selected = Some(1);
        press(&mut app, KeyCode::Enter);
        pump_until(&mut app, "the draft to open", |app| {
            app.message_loader.is_none()
        });
        let compose = app.compose.as_ref().expect("the draft opens in compose");
        assert_eq!(compose.draft_id(), Some(2));

        app.compose = None;
        app.current_mailbox = MailboxKind::Drafts;
        app.mailbox.selected = Some(0);
        press(&mut app, KeyCode::Enter);
        pump_until(&mut app, "the draft to open", |app| {
            app.message_loader.is_none()
        });
        assert!(app.compose.is_some(), "everything in Drafts is a draft");
    }

    #[test]
    fn a_reply_continues_the_thread_and_its_draft_does_too() {
        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let original = MessageContent {
            message_id: Some("b@example.com".to_string()),
            in_reply_to: ids(&["a@example.com"]),
            references: ids(&["root@example.com", "a@example.com"]),
            ..Default::default()
        };
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app(vec![message.clone()]);
        app.show_reply_compose(&message, &original, ReplyKind::Author);
        let reply = app.compose.as_ref().unwrap().to_outgoing().unwrap();
        assert_eq!(reply.in_reply_to, ["b@example.com"]);
        assert_eq!(
            reply.references,
            ["root@example.com", "a@example.com", "b@example.com"]
        );

        // Saved as a draft and opened again.
        let content = MessageContent {
            message_id: Some("draft@example.com".to_string()),
            in_reply_to: reply.in_reply_to.clone(),
            references: reply.references.clone(),
            ..Default::default()
        };
        app.show_draft_compose(
            &message,
            LoadedMessage {
                content,
                attachments: Vec::new(),
                unavailable: 0,
            },
        );
        let reopened = app.compose.as_ref().unwrap().to_outgoing().unwrap();
        assert_eq!(reopened.in_reply_to, reply.in_reply_to);
        assert_eq!(reopened.references, reply.references);

        // The original names only what it answers.
        let original = MessageContent {
            references: Vec::new(),
            ..original
        };
        assert_eq!(
            Thread::answering(&original).references,
            ["a@example.com", "b@example.com"]
        );
    }

    fn viewing(app: &mut App, id: MessageId) {
        pump_until(app, "the message to open", |app| {
            app.message_view
                .as_ref()
                .is_some_and(|view| view.message_id == id)
        });
    }

    #[test]
    fn the_viewer_schedules_like_the_list_and_moves_on() {
        let messages = (1..=4)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        let mut app = test_app(messages);
        press(&mut app, KeyCode::Enter);
        viewing(&mut app, 1);

        press(&mut app, KeyCode::Char('d'));
        // Pressed again before the next one is there, it is still about this
        // one.
        press(&mut app, KeyCode::Char('d'));
        viewing(&mut app, 2);
        press(&mut app, KeyCode::Char('y'));
        viewing(&mut app, 3);
        press(&mut app, KeyCode::Char('!'));
        viewing(&mut app, 4);
        press(&mut app, KeyCode::Char('d'));

        let statuses: Vec<_> = app.mailbox.messages.iter().map(|m| m.status).collect();
        assert_eq!(
            statuses,
            [
                MessageStatus::Deleted,
                MessageStatus::Archived,
                MessageStatus::Spam,
                MessageStatus::Deleted,
            ]
        );
        assert_eq!(app.scheduled_actions.len(), 4);
        let view = app.message_view.as_ref().expect("the last one stays open");
        assert_eq!(
            view.info_line.as_deref(),
            Some("Scheduled to be deleted. $ commits.")
        );
        assert_eq!(view.message.status, MessageStatus::Deleted);

        press(&mut app, KeyCode::Char('$'));
        assert!(app.scheduled_actions.is_empty());
        assert!(app.mailbox.messages.is_empty());
        assert!(app.message_view.is_none(), "the open message is gone");
    }

    /// Committing leaves a message that was not scheduled open.
    #[test]
    fn committing_from_the_viewer_keeps_an_unaffected_message_open() {
        let messages = (1..=2)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        let mut app = test_app(messages);
        press(&mut app, KeyCode::Enter);
        viewing(&mut app, 1);
        press(&mut app, KeyCode::Char('d'));
        viewing(&mut app, 2);
        press(&mut app, KeyCode::Char('$'));
        assert_eq!(app.mailbox.messages.len(), 1);
        assert_eq!(app.message_view.as_ref().map(|v| v.message_id), Some(2));
        assert_eq!(
            app.message_view.as_ref().map(|v| v.message_index),
            Some(Some(0))
        );
    }

    #[test]
    fn j_and_k_move_the_selection_in_the_list() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
            make_message(3, MessageStatus::Read),
        ]);
        for (key, selected) in [('j', 1), ('j', 2), ('j', 2), ('k', 1), ('k', 0), ('k', 0)] {
            press(&mut app, KeyCode::Char(key));
            assert_eq!(app.mailbox.selected, Some(selected), "after {key}");
        }
    }

    #[test]
    fn a_letter_with_ctrl_or_alt_is_no_shortcut() {
        let press_modified = |app: &mut App| {
            for modifiers in [
                KeyModifiers::CONTROL,
                KeyModifiers::ALT,
                KeyModifiers::ALT | KeyModifiers::SHIFT,
            ] {
                for ch in "sSyYuUcCaAfFdD#!$+=-/.jJkKgG ".chars() {
                    // These are for the whole thread.
                    if modifiers == KeyModifiers::CONTROL && "duy".contains(ch) {
                        continue;
                    }
                    app.handle_key(KeyEvent::new(KeyCode::Char(ch), modifiers))
                        .unwrap();
                }
            }
        };
        let messages = (1..=3)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        let mut app = test_app(messages);

        press_modified(&mut app);
        let unchanged = |app: &App| {
            assert!(app.scheduled_actions.is_empty());
            assert!(app.commit_batches.is_empty());
            assert!(app.compose.is_none() && app.search.is_none());
            assert!(app.message_loader.is_none() && app.pending_shortcut.is_none());
            assert_eq!(app.mailbox.selected, Some(0));
        };
        unchanged(&app);

        press(&mut app, KeyCode::Enter);
        viewing(&mut app, 1);
        press_modified(&mut app);
        unchanged(&app);
        let view = app.message_view.as_ref().expect("still open");
        assert!(!view.unformatted);
        assert_eq!(view.scroll, 0);

        // Shift alone is how some of them are typed.
        app.handle_key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT))
            .unwrap();
        assert_eq!(app.scheduled_actions.len(), 1);
    }

    /// A backend that does not even take the action, let alone carry it out.
    #[test]
    fn a_flag_change_that_cannot_be_submitted_is_reported_and_taken_back() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![make_message(1, MessageStatus::Read)],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        backend
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let flags = |app: &App| {
            let message = &app.mailbox.messages[0];
            (message.starred, message.important, message.status)
        };
        let before = flags(&app);

        for key in ['s', '+', 'u'] {
            app.mailbox.status_line = None;
            press(&mut app, KeyCode::Char(key));
            assert_eq!(
                app.mailbox.status_line.as_deref(),
                Some("Failed to apply 1 action(s): not connected"),
                "after {key}"
            );
            assert_eq!(flags(&app), before, "after {key}");
        }

        backend
            .refuse
            .store(false, std::sync::atomic::Ordering::SeqCst);
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.mailbox.status_line, None);
        assert!(app.mailbox.messages[0].starred);
    }

    #[test]
    fn sending_a_reply_or_forward_marks_the_original() {
        let send = |app: &mut App, kind| {
            app.compose
                .as_mut()
                .expect("compose is open")
                .set_field_text(ComposeField::To, "bob@example.com");
            app.submit_outgoing(kind).unwrap();
            pump_until(app, "the message to go out", |app| app.outgoing.is_none());
            assert!(app.compose.is_none());
        };
        let marks = |app: &App| {
            let message = &app.mailbox.messages[0];
            (message.answered, message.forwarded)
        };
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![make_message(1, MessageStatus::Read)],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        let open = |app: &mut App, key| {
            press(app, KeyCode::Char(key));
            pump_until(app, "compose to open", |app| app.compose.is_some());
        };

        open(&mut app, 'r');
        send(&mut app, OutgoingKind::Draft);
        assert_eq!(marks(&app), (false, false), "nothing has been sent yet");

        open(&mut app, 'r');
        send(&mut app, OutgoingKind::Send);
        assert_eq!(marks(&app), (true, false));
        assert_eq!(app.mailbox.status_line.as_deref(), Some("Message sent."));

        open(&mut app, 'f');
        send(&mut app, OutgoingKind::Send);
        assert_eq!(marks(&app), (true, true));

        let submitted: Vec<_> = backend
            .pending
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(actions, _)| actions)
            .map(|action| (action.action_type, action.message_id))
            .collect();
        assert_eq!(
            submitted,
            [
                (ActionType::MarkAsAnswered, 1),
                (ActionType::MarkAsForwarded, 1)
            ]
        );

        backend.complete_with_failures(&[1].into_iter().collect());
        app.poll_commit_updates();
        assert_eq!(marks(&app), (false, false), "the server has neither");
    }

    /// Only what goes to Trash or Spam leaves All Mail, and what the keys do
    /// there depends on where the message is.
    #[test]
    fn archiving_in_all_mail_keeps_the_message_listed() {
        let backend = Arc::new(DeferredBackend::new());
        let mut messages: Vec<_> = (1..=4)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        messages[0].labels = vec!["Inbox".to_string(), "Work".to_string()];
        messages[1].labels = vec!["Work".to_string()];
        messages[3].labels = vec!["Inbox".to_string()];
        let mut app = test_app_with_backend(messages, Arc::clone(&backend) as Arc<dyn MailBackend>);
        app.current_mailbox = MailboxKind::AllMail;
        app.mailbox.selected = Some(0);

        assert!(app.inbox_action_bar().contains("y:Archive"));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.inbox_action_bar().contains("y:Unarchive"));
        press(&mut app, KeyCode::Char('y'));
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Char('y'));
        let scheduled: Vec<_> = app
            .scheduled_actions
            .iter()
            .map(|action| action.action_type)
            .collect();
        assert_eq!(
            scheduled,
            [
                ActionType::Archive,
                ActionType::MoveToInboxRead,
                ActionType::Delete,
                ActionType::Archive
            ]
        );

        let listed = |app: &App| -> Vec<_> {
            let messages = app.mailbox.messages.iter();
            messages.map(|it| (it.id, it.status)).collect()
        };
        assert!(app.commit_scheduled(|_| true));
        let read = MessageStatus::Read;
        assert_eq!(listed(&app), [(1, read), (2, read), (4, read)]);

        // What has failed is marked again.
        backend.complete_with_failures(&[3, 4].into_iter().collect());
        app.poll_commit_updates();
        assert_eq!(
            listed(&app),
            [
                (1, read),
                (2, read),
                (3, MessageStatus::Deleted),
                (4, MessageStatus::Archived)
            ]
        );
        assert_eq!(app.scheduled_actions.len(), 2);
    }

    #[test]
    fn archiving_from_a_folder_keeps_what_is_still_in_it() {
        let backend = Arc::new(DeferredBackend::new());
        let mut messages: Vec<_> = (1..=3)
            .map(|id| make_message(id, MessageStatus::New))
            .collect();
        messages[0].labels = vec!["Inbox".to_string()];
        let mut app = test_app_with_backend(messages, Arc::clone(&backend) as Arc<dyn MailBackend>);
        app.current_mailbox = folder("Work");
        app.mailbox.selected = Some(0);
        press(&mut app, KeyCode::Char('y'));
        press(&mut app, KeyCode::Char('y'));

        assert!(app.commit_scheduled(|_| true));
        backend.complete_with_failures(&HashSet::new());
        app.poll_commit_updates();
        let messages = app.mailbox.messages.iter();
        let listed: Vec<_> = messages.map(|it| (it.id, it.status)).collect();
        assert_eq!(listed, [(1, MessageStatus::New), (3, MessageStatus::New)]);
    }

    /// All Mail is the archive on Gmail, which has its own name for the inbox.
    #[test]
    fn what_is_in_the_inbox_can_be_archived_from_the_archive() {
        let mut messages: Vec<_> = (1..=2)
            .map(|id| make_message(id, MessageStatus::Read))
            .collect();
        messages[0].labels = vec![r"\Inbox".to_string()];
        let mut app = test_app(messages);
        app.current_mailbox = MailboxKind::Archive;
        app.mailbox.selected = Some(0);
        press(&mut app, KeyCode::Char('y'));
        press(&mut app, KeyCode::Char('y'));
        let scheduled: Vec<_> = app
            .scheduled_actions
            .iter()
            .map(|action| action.action_type)
            .collect();
        assert_eq!(
            scheduled,
            [ActionType::Archive, ActionType::MoveToInboxRead]
        );
    }

    /// A message leaves the folder that is open, wherever it is moved to.
    #[test]
    fn moving_is_out_of_the_folder_that_is_open() {
        let work = folder("Work");
        let leaving = |to| ActionType::MoveToFolder { from: work, to };
        for (view, to, action, status) in [
            (
                work,
                MailboxKind::Inbox,
                leaving(MailboxKind::Inbox),
                MessageStatus::Moved,
            ),
            (
                work,
                MailboxKind::Archive,
                leaving(MailboxKind::Archive),
                MessageStatus::Moved,
            ),
            (
                work,
                MailboxKind::Trash,
                ActionType::Delete,
                MessageStatus::Deleted,
            ),
            (
                work,
                MailboxKind::Spam,
                ActionType::MoveToSpam,
                MessageStatus::Spam,
            ),
            (
                MailboxKind::Inbox,
                MailboxKind::Archive,
                ActionType::Archive,
                MessageStatus::Archived,
            ),
            (
                MailboxKind::AllMail,
                MailboxKind::Inbox,
                ActionType::MoveToInboxUnread,
                MessageStatus::PendingInbox,
            ),
        ] {
            let mut app = test_app(vec![make_message(1, MessageStatus::New)]);
            app.current_mailbox = view;
            app.mailbox.selected = Some(0);
            app.schedule_move(to);
            assert_eq!(app.scheduled_actions[0].action_type, action);
            assert_eq!(app.mailbox.messages[0].status, status);
        }
    }

    #[test]
    fn the_key_for_the_archive_opens_what_the_backend_has_for_it() {
        for (archive, description) in [
            (MailboxKind::Archive, "Archive"),
            (MailboxKind::AllMail, "All Mail"),
        ] {
            let menu = ShortcutMenuState::mailbox_menu(archive);
            let mut entries = menu.menu().entries();
            let entry = entries.find(|entry| entry.key == 'a').expect("a key");
            assert_eq!(entry.description, description);
            assert!(matches!(
                menu.action_for('a'),
                Some(ShortcutAction::SwitchMailbox(mailbox)) if mailbox == archive
            ));
        }
    }

    #[test]
    fn u_toggles_unread_in_the_archive() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![make_message(1, MessageStatus::New)],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        app.current_mailbox = MailboxKind::Archive;
        assert!(app.inbox_action_bar().contains("y:Unarchive"));

        for (status, action) in [
            (MessageStatus::Read, ActionType::MarkAsRead),
            (MessageStatus::New, ActionType::MarkAsUnread),
        ] {
            press(&mut app, KeyCode::Char('u'));
            assert_eq!(app.mailbox.messages[0].status, status);
            assert!(app.scheduled_actions.is_empty());
            let pending = backend.pending.lock().unwrap();
            let (actions, _) = pending.last().expect("a submitted action");
            assert_eq!(actions[0].action_type, action);
        }

        // Unread mail returns to the Inbox unread.
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(
            app.scheduled_actions[0].action_type,
            ActionType::MoveToInboxUnread
        );
    }

    #[test]
    fn ctrl_q_quits_from_the_viewer() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        press(&mut app, KeyCode::Enter);
        viewing(&mut app, 1);
        ctrl_q(&mut app);
        assert!(app.should_quit);
    }

    #[test]
    fn a_draft_that_names_no_recipients_falls_back_to_the_list() {
        let mut message = make_message(1, MessageStatus::Read);
        message.recipients = vec!["anna@example.com".to_string()];
        let mut app = test_app(vec![message.clone()]);

        app.deliver_loaded_message(
            message,
            MessageLoadPurpose::Draft,
            LoadedMessage {
                content: MessageContent::default(),
                attachments: Vec::new(),
                unavailable: 0,
            },
        );

        let compose = app.compose.as_ref().expect("the draft opens in compose");
        assert_eq!(compose.field_data(ComposeField::To).0, "anna@example.com");
        assert_eq!(compose.field_data(ComposeField::Cc).0, "");
        assert_eq!(compose.field_data(ComposeField::Bcc).0, "");
    }

    #[test]
    fn a_comma_in_a_quoted_name_does_not_split_the_recipient() {
        assert_eq!(
            split_addresses(
                r#""Doe, John" <john@example.com>, ann@example.com; "A \"B; C\"" <bc@example.com>"#
            ),
            [
                r#""Doe, John" <john@example.com>"#,
                "ann@example.com",
                r#""A \"B; C\"" <bc@example.com>"#,
            ]
        );
        assert_eq!(
            split_addresses(" a@example.com ;b@example.com,, "),
            ["a@example.com", "b@example.com"]
        );
    }

    // -- A search keeps the cursor on its message ------------------------------

    /// Seven messages, of which a search for "lunch" matches ids 2, 4 and 6.
    fn searching_app() -> App {
        let messages = (1..=7)
            .map(|id| {
                let mut message = make_message(id, MessageStatus::Read);
                if id % 2 == 0 {
                    message.subject = format!("lunch {id}");
                }
                message
            })
            .collect();
        let mut app = test_app(messages);
        app.open_search();
        app.search.as_mut().unwrap().input.value = "lunch".to_string();
        app.rearrange();
        app
    }

    fn select_match(app: &mut App, id: MessageId) {
        let real = app
            .mailbox
            .messages
            .iter()
            .position(|msg| msg.id == id)
            .unwrap();
        let visible = app.row_of(real).unwrap();
        app.mailbox.selected = Some(visible);
    }

    #[test]
    fn an_event_keeps_the_viewer_on_its_match() {
        let mut app = searching_app();
        select_match(&mut app, 4);
        app.show_loaded_message(4, MessageContent::default());
        let events = subscribe(&mut app);

        let mut changed = make_message(1, MessageStatus::Read);
        changed.starred = true;
        events
            .send(BackendEvent::MessageFlagsChanged(changed))
            .unwrap();
        app.poll_backend_events();

        assert_eq!(app.selected_message_id(), Some(4));
    }

    #[test]
    fn a_deleted_message_does_not_move_the_cursor_off_its_match() {
        let mut app = searching_app();
        select_match(&mut app, 6);
        let events = subscribe(&mut app);

        events.send(BackendEvent::MessageDeleted(1)).unwrap();
        app.poll_backend_events();

        assert_eq!(app.selected_message_id(), Some(6));
    }

    #[test]
    fn committing_with_a_search_open_keeps_the_cursor_on_its_match() {
        let mut app = searching_app();
        select_match(&mut app, 4);
        app.scheduled_actions.push(Action::with_original_status(
            ActionType::Delete,
            1,
            MessageStatus::Read,
        ));

        assert!(app.commit_scheduled(|_| true));

        assert_eq!(app.selected_message_id(), Some(4));
    }

    #[test]
    fn messages_arriving_during_a_search_leave_the_cursor_alone() {
        let mut app = searching_app();
        select_match(&mut app, 2);

        app.apply_mailbox_loader_update(MailboxLoadUpdate::Batch(vec![make_message(
            8,
            MessageStatus::New,
        )]));

        assert_eq!(app.selected_message_id(), Some(2));
    }

    // -- Searching on the server -----------------------------------------------

    /// Answers searches with what the test sends.
    struct SearchBackend(Mutex<mpsc::Receiver<anyhow::Result<Vec<MessageId>>>>);

    impl MailBackend for SearchBackend {
        fn load_mailbox(
            &self,
            mailbox: MailboxKind,
        ) -> anyhow::Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
            NoopBackend.load_mailbox(mailbox)
        }

        fn load_message(&self, id: MessageId) -> anyhow::Result<MessageContent> {
            NoopBackend.load_message(id)
        }

        fn search(&self, _: MailboxKind, _: &str) -> anyhow::Result<Vec<MessageId>> {
            self.0.lock().unwrap().recv().expect("an answer")
        }

        fn apply_actions(
            &self,
            actions: Vec<Action>,
        ) -> anyhow::Result<mpsc::Receiver<ActionStatus>> {
            NoopBackend.apply_actions(actions)
        }

        fn send_message(&self, message: OutgoingMessage) -> anyhow::Result<()> {
            NoopBackend.send_message(message)
        }

        fn save_draft(&self, message: OutgoingMessage) -> anyhow::Result<()> {
            NoopBackend.save_draft(message)
        }
    }

    /// Five messages, of which the first has yet to be loaded, and a search for
    /// "3" just sent to the server.
    fn app_searching_the_server() -> (App, mpsc::Sender<anyhow::Result<Vec<MessageId>>>) {
        let (answers, receiver) = mpsc::channel();
        let mut messages = vec![placeholder_message(1)];
        messages.extend((2..=5).map(|id| make_message(id, MessageStatus::Read)));
        resequence_messages(&mut messages);
        let backend = Arc::new(SearchBackend(Mutex::new(receiver)));
        let mut app = test_app_with_backend(messages, backend);
        app.mailbox.selected = Some(4);
        for code in [KeyCode::Char('/'), KeyCode::Tab, KeyCode::Char('3')] {
            press(&mut app, code);
        }
        assert!(!app.has_work_in_flight(), "nothing is sent while typing");
        press(&mut app, KeyCode::Enter);
        (app, answers)
    }

    fn settle_search(app: &mut App) {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while app.has_work_in_flight() {
            assert!(Instant::now() < deadline, "the search never finished");
            thread::sleep(std::time::Duration::from_millis(1));
            app.poll_backend_events();
        }
    }

    fn shown_ids(app: &App) -> Vec<MessageId> {
        (0..app.visible_message_count())
            .map(|row| app.mailbox.messages[app.message_in_row(row).unwrap()].id)
            .collect()
    }

    #[test]
    fn the_server_replaces_what_the_filter_found() {
        let (mut app, answers) = app_searching_the_server();
        assert!(matches!(app.search_source(), SearchSource::Waiting(_)));
        assert_eq!(shown_ids(&app), [3], "the filter fills in until then");

        answers.send(Ok(vec![5, 2, 1])).unwrap();
        settle_search(&mut app);
        assert_eq!(app.search_source(), SearchSource::Server);
        assert_eq!(shown_ids(&app), [2, 5]);
        assert!(app.inbox_info_bar().contains("2 matches (1 more loading)"));

        let events = subscribe(&mut app);
        let mut late = make_message(1, MessageStatus::Read);
        late.seq = 1;
        events.send(BackendEvent::NewMessage(late)).unwrap();
        app.poll_backend_events();
        assert_eq!(shown_ids(&app), [1, 2, 5]);
        assert!(app.inbox_info_bar().contains("3 matches of"));
    }

    #[test]
    fn the_latest_match_is_selected_if_nothing_was() {
        let (mut app, answers) = app_searching_the_server();
        app.mailbox.messages.remove(2);
        app.rearrange();
        assert_eq!(app.mailbox.selected, None);

        let events = subscribe(&mut app);
        let mail = make_message(6, MessageStatus::New);
        events.send(BackendEvent::NewMessage(mail)).unwrap();
        answers.send(Ok(vec![2, 5])).unwrap();
        settle_search(&mut app);
        assert_eq!(app.selected_message_id(), Some(5));
    }

    #[test]
    fn tab_switches_between_the_filter_and_the_server() {
        let (mut app, answers) = app_searching_the_server();
        answers.send(Ok(vec![5])).unwrap();
        settle_search(&mut app);

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.search_source(), SearchSource::Loaded);
        assert_eq!(shown_ids(&app), [3]);

        press(&mut app, KeyCode::Tab);
        assert!(!app.has_work_in_flight(), "the answer is known");
        assert_eq!(shown_ids(&app), [5]);

        // Another query is another search, once it is complete.
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(shown_ids(&app), [2]);
        assert!(!app.has_work_in_flight());
        press(&mut app, KeyCode::Enter);
        answers.send(Ok(vec![4])).unwrap();
        settle_search(&mut app);
        assert_eq!(shown_ids(&app), [4]);
    }

    /// [`DeferredBackend`] for an account that can be searched as a whole.
    struct WholeAccountBackend {
        answers: Mutex<mpsc::Receiver<anyhow::Result<FoundMessages>>>,
        actions: Arc<DeferredBackend>,
    }

    impl MailBackend for WholeAccountBackend {
        fn load_mailbox(
            &self,
            mailbox: MailboxKind,
        ) -> anyhow::Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
            NoopBackend.load_mailbox(mailbox)
        }

        fn load_message(&self, id: MessageId) -> anyhow::Result<MessageContent> {
            NoopBackend.load_message(id)
        }

        fn searches_everywhere(&self) -> bool {
            true
        }

        fn search_everywhere(&self, _: &str) -> anyhow::Result<FoundMessages> {
            self.answers.lock().unwrap().recv().expect("an answer")
        }

        fn apply_actions(
            &self,
            actions: Vec<Action>,
        ) -> anyhow::Result<mpsc::Receiver<ActionStatus>> {
            self.actions.apply_actions(actions)
        }

        fn send_message(&self, message: OutgoingMessage) -> anyhow::Result<()> {
            NoopBackend.send_message(message)
        }

        fn save_draft(&self, message: OutgoingMessage) -> anyhow::Result<()> {
            NoopBackend.save_draft(message)
        }
    }

    struct WholeAccount {
        app: App,
        answers: mpsc::Sender<anyhow::Result<FoundMessages>>,
        actions: Arc<DeferredBackend>,
    }

    impl WholeAccount {
        /// An inbox with the messages 1 to 5, the second of them selected.
        fn new() -> Self {
            let (answers, receiver) = mpsc::channel();
            let actions = Arc::new(DeferredBackend::new());
            let backend = Arc::new(WholeAccountBackend {
                answers: Mutex::new(receiver),
                actions: Arc::clone(&actions),
            });
            let mut messages: Vec<_> = (1..=5)
                .map(|id| make_message(id, MessageStatus::Read))
                .collect();
            resequence_messages(&mut messages);
            let mut app = test_app_with_backend(messages, backend);
            app.mailbox.selected = Some(1);
            Self {
                app,
                answers,
                actions,
            }
        }

        fn type_query(&mut self) {
            for code in [KeyCode::Char('/'), KeyCode::Tab, KeyCode::Tab] {
                press(&mut self.app, code);
            }
            press(&mut self.app, KeyCode::Char('x'));
        }

        fn answer(&mut self, messages: Vec<(Message, MailboxKind)>) {
            let total = messages.len();
            let found = FoundMessages { total, messages };
            self.answers.send(Ok(found)).unwrap();
            pump_until(&mut self.app, "the results", |app| {
                app.search_source() == SearchSource::Server
            });
        }

        /// Message 3 of the inbox, 10 from the archive and 11 from a folder.
        fn search(&mut self) {
            self.type_query();
            press(&mut self.app, KeyCode::Enter);
            let found = |id, folder| (make_message(id, MessageStatus::Read), folder);
            self.answer(vec![
                found(10, MailboxKind::Archive),
                found(3, MailboxKind::Inbox),
                found(11, folder("Work")),
            ]);
        }

        /// What has been sent to the server since the last time.
        fn sent(&self) -> Vec<(MessageId, ActionType)> {
            let pending = self.actions.pending.lock().unwrap();
            let actions = pending.iter().flat_map(|(actions, _)| actions);
            actions.map(|it| (it.message_id, it.action_type)).collect()
        }

        fn fail_everything(&mut self) {
            for (actions, sender) in self.actions.pending.lock().unwrap().drain(..) {
                for action in actions {
                    let result = Err("no".to_string());
                    sender.send(ActionStatus { action, result }).unwrap();
                }
            }
            pump_until(&mut self.app, "the failure", |app| {
                app.commit_batches.is_empty()
            });
        }
    }

    #[test]
    fn the_results_of_all_folders_take_the_place_of_the_open_one() {
        let mut account = WholeAccount::new();
        let events = subscribe(&mut account.app);
        account.type_query();
        assert!(account.app.results.is_none(), "nothing is sent yet");
        press(&mut account.app, KeyCode::Enter);
        assert!(matches!(
            account.app.search_source(),
            SearchSource::Waiting(_)
        ));
        assert!(shown_ids(&account.app).is_empty());

        let found = |id| (make_message(id, MessageStatus::Read), MailboxKind::Archive);
        account.answer(vec![found(10), found(11)]);
        let app = &mut account.app;
        assert_eq!(shown_ids(app), [10, 11]);
        assert_eq!(app.selected_message_id(), Some(11), "the latest one");
        assert!(app.inbox_info_bar().contains("Search: x — message 2/2"));

        // The folder goes on without being seen.
        let mail = make_message(6, MessageStatus::New);
        events.send(BackendEvent::NewMessage(mail)).unwrap();
        events.send(BackendEvent::MessageDeleted(1)).unwrap();
        app.poll_backend_events();
        assert_eq!(shown_ids(app), [10, 11]);

        press(app, KeyCode::Esc);
        assert_eq!(shown_ids(app), [2, 3, 4, 5, 6]);
        assert_eq!(app.selected_message_id(), Some(2), "where it was");
        assert!(app.search.is_none());
    }

    #[test]
    fn tab_goes_from_the_filter_to_the_folder_to_all_folders_and_back() {
        let mut account = WholeAccount::new();
        press(&mut account.app, KeyCode::Char('/'));
        press(&mut account.app, KeyCode::Char('3'));
        press(&mut account.app, KeyCode::Enter);
        press(&mut account.app, KeyCode::Tab);
        assert_eq!(account.app.search_scope(), SearchScope::Folder);
        settle_search(&mut account.app);

        press(&mut account.app, KeyCode::Tab);
        assert_eq!(account.app.search_scope(), SearchScope::Everywhere);
        account.answer(vec![]);
        assert!(shown_ids(&account.app).is_empty());
        // There is nothing to do these to.
        for code in [KeyCode::Char('y'), KeyCode::Enter, KeyCode::Char('j')] {
            press(&mut account.app, code);
        }

        press(&mut account.app, KeyCode::Tab);
        assert_eq!(account.app.search_scope(), SearchScope::Loaded);
        assert_eq!(shown_ids(&account.app), [3]);
    }

    /// Messages 1 to 5, the odd ones from Ada and the first two through a list,
    /// with the third selected.
    fn mail_from_ada() -> Vec<Message> {
        let mail = (1..=5).map(|id| {
            let mut message = make_message(id, MessageStatus::Read);
            message.sender = match id % 2 {
                1 => "Ada <ada@example.com>".to_string(),
                _ => "Hada <hada@example.com>".to_string(),
            };
            message.list_id = (id <= 2).then(|| "dev.example.org".to_string());
            message
        });
        mail.collect()
    }

    fn press_control(app: &mut App, letter: char) {
        let key = KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL);
        app.handle_key(key).unwrap();
    }

    fn query(app: &App) -> &str {
        app.search_state().expect("a search").0
    }

    #[test]
    fn a_search_is_narrowed_to_the_sender_or_the_list() {
        let mut app = test_app(mail_from_ada());
        app.mailbox.selected = Some(2);
        press(&mut app, KeyCode::Char('/'));
        press_control(&mut app, 'l');
        assert_eq!(query(&app), "", "there is no list");
        let status = app.inbox_status_line().unwrap();
        assert!(status.contains("mailing list"), "{status}");

        press_control(&mut app, 'f');
        assert_eq!(query(&app), "from:ada@example.com");
        assert_eq!(app.inbox_status_line(), None);
        assert_eq!(shown_ids(&app), [1, 3, 5]);
        assert_eq!(app.selected_message_id(), Some(3));

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char('/'));
        press_control(&mut app, 'l');
        assert_eq!(query(&app), "from:ada@example.com list:dev.example.org");
        assert_eq!(shown_ids(&app), [1]);

        press(&mut app, KeyCode::Esc);
        assert_eq!(shown_ids(&app), [1, 2, 3, 4, 5]);
        assert_eq!(app.selected_message_id(), Some(3), "where it was");
    }

    #[test]
    fn the_sender_is_added_to_the_words_of_a_search() {
        let mut app = test_app(mail_from_ada());
        app.mailbox.selected = Some(2);
        for ch in "/hada".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        // Of the message that is selected by now.
        assert_eq!(shown_ids(&app), [2, 4]);
        press_control(&mut app, 'f');
        press_control(&mut app, 'f');
        assert_eq!(query(&app), "hada from:hada@example.com");
        assert_eq!(shown_ids(&app), [2, 4]);

        // Without any match, there is nobody to go by.
        press_control(&mut app, 'u');
        press(&mut app, KeyCode::Char('?'));
        press_control(&mut app, 'f');
        assert_eq!(query(&app), "?");
    }

    #[test]
    fn the_menu_of_a_message_lists_those_of_its_sender_or_list() {
        for (row, label, expected) in [
            (2, "Show only this sender", vec![1, 3, 5]),
            (1, "Show only this mailing list", vec![1, 2]),
        ] {
            let mut app = test_app(mail_from_ada());
            app.mailbox.selected = Some(row);
            press(&mut app, KeyCode::Enter);
            pump_until(&mut app, "the message", |app| app.message_view.is_some());
            let items = app.message_actions();
            let has_list = items.iter().any(|it| it.label.ends_with("mailing list"));
            assert_eq!(has_list, row == 1);

            choose(&mut app, label);
            assert!(app.message_view.is_none());
            assert_eq!(shown_ids(&app), expected);
            assert_eq!(app.selected_message_id(), Some(row as MessageId + 1));
        }
    }

    #[test]
    fn a_search_on_the_server_is_narrowed_there() {
        let (mut app, answers) = app_searching_the_server();
        answers.send(Ok(vec![5])).unwrap();
        settle_search(&mut app);
        press(&mut app, KeyCode::Enter);
        pump_until(&mut app, "the message", |app| app.message_view.is_some());
        choose(&mut app, "Show only this sender");
        assert!(matches!(app.search_source(), SearchSource::Waiting(_)));
        answers.send(Ok(vec![2, 5])).unwrap();
        settle_search(&mut app);
        assert_eq!(shown_ids(&app), [2, 5]);
        assert_eq!(app.selected_message_id(), Some(5));
    }

    #[test]
    fn the_results_of_all_folders_are_narrowed_in_all_folders() {
        let mut account = WholeAccount::new();
        account.search();
        let app = &mut account.app;
        app.mailbox.selected = Some(0);
        press(app, KeyCode::Char('y'));
        app.mailbox.selected = Some(0);
        press(app, KeyCode::Enter);
        pump_until(app, "the message", |app| app.message_view.is_some());

        // What is scheduled comes first, and the user may think again.
        choose(app, "Show only this sender");
        press(app, KeyCode::Esc);
        assert_eq!(shown_ids(app), [10, 3, 11]);
        assert_eq!(app.search_state().unwrap(), ("from:sender-10", 14, true));

        press(app, KeyCode::Enter);
        press(app, KeyCode::Char('n'));
        let found = make_message(10, MessageStatus::Read);
        account.answer(vec![(found, MailboxKind::Archive)]);
        let app = &account.app;
        assert_eq!(shown_ids(app), [10]);
        assert!(app.inbox_info_bar().contains("Search: from:sender-10"));
    }

    #[test]
    fn what_a_key_does_to_a_result_depends_on_its_folder() {
        let mut account = WholeAccount::new();
        account.search();
        let app = &mut account.app;
        app.mailbox.selected = Some(0);
        assert!(app.inbox_action_bar().contains("y:Unarchive"));
        press(app, KeyCode::Char('y'));
        assert!(app.inbox_action_bar().contains("y:Archive"));
        press(app, KeyCode::Char('y'));
        app.schedule_move(folder("Play"));

        press(app, KeyCode::Char('$'));
        assert!(shown_ids(app).is_empty());
        let to = folder("Play");
        // The results are not a folder to leave.
        let from = MailboxKind::AllMail;
        assert_eq!(
            account.sent(),
            [
                (10, ActionType::MoveToInboxRead),
                (3, ActionType::Archive),
                (11, ActionType::MoveToFolder { from, to }),
            ]
        );

        account.fail_everything();
        assert_eq!(shown_ids(&account.app), [10, 3, 11], "back where they were");
        assert_eq!(account.app.scheduled_actions.len(), 3);
    }

    #[test]
    fn a_thread_from_several_folders_is_archived_as_far_as_it_is_not() {
        let mut account = WholeAccount::new();
        account.type_query();
        press(&mut account.app, KeyCode::Enter);
        let folders = [
            MailboxKind::Archive,
            MailboxKind::Sent,
            MailboxKind::Inbox,
            folder("Work"),
        ];
        let found = folders.into_iter().zip(10..).map(|(folder, id)| {
            let mut message = make_message(id, MessageStatus::Read);
            message.thread = ThreadIds::new(Some(format!("{id}@x")), vec!["10@x".into()], vec![]);
            (message, folder)
        });
        account.answer(found.collect());
        let app = &mut account.app;
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL))
            .unwrap();
        let scheduled: Vec<_> = app
            .scheduled_actions
            .iter()
            .map(|it| it.message_id)
            .collect();
        assert_eq!(scheduled, [12, 13]);
        assert!(app.inbox_status_line().unwrap().starts_with("2 messages"));
    }

    #[test]
    fn scheduled_actions_are_settled_before_the_list_changes() {
        let mut account = WholeAccount::new();
        press(&mut account.app, KeyCode::Char('y'));
        account.type_query();
        press(&mut account.app, KeyCode::Enter);
        assert!(account.app.results.is_none(), "it asks first");
        press(&mut account.app, KeyCode::Char('n'));
        assert!(account.app.results.is_some());
        let found = make_message(10, MessageStatus::New);
        account.answer(vec![(found, MailboxKind::Archive)]);

        press(&mut account.app, KeyCode::Char('d'));
        press(&mut account.app, KeyCode::Esc);
        assert!(account.app.results.is_some(), "it asks first");
        press(&mut account.app, KeyCode::Esc);
        assert_eq!(account.app.scheduled_actions.len(), 1);
        press(&mut account.app, KeyCode::Esc);
        press(&mut account.app, KeyCode::Char('y'));
        assert_eq!(account.sent(), [(10, ActionType::Delete)]);

        let app = &account.app;
        assert_eq!(shown_ids(app), [1, 2, 3, 4, 5], "without loading it again");
        let mut messages = app.mailbox.messages.iter();
        assert!(messages.all(|message| message.status == MessageStatus::Read));
        assert!(app.scheduled_actions.is_empty());
    }

    #[test]
    fn a_result_and_the_message_in_the_folder_are_marked_alike() {
        let mut account = WholeAccount::new();
        let events = subscribe(&mut account.app);
        // As on Gmail, where it has another id in All Mail.
        account.app.mailbox.messages[2].thread.id = Some("a@x".to_string());
        account.type_query();
        press(&mut account.app, KeyCode::Enter);
        let mut found = make_message(20, MessageStatus::Read);
        found.thread.id = Some("a@x".to_string());
        account.answer(vec![(found, MailboxKind::Inbox)]);

        press(&mut account.app, KeyCode::Char('u'));
        press(&mut account.app, KeyCode::Char('s'));
        let folder = |app: &App| app.results.as_ref().unwrap().folder.messages[2].clone();
        let message = folder(&account.app);
        assert_eq!((message.id, message.starred), (3, true));
        assert_eq!(message.status, MessageStatus::New);

        account.fail_everything();
        let message = folder(&account.app);
        assert_eq!(
            (message.starred, message.status),
            (false, MessageStatus::Read)
        );

        let mut update = message;
        update.answered = true;
        events
            .send(BackendEvent::MessageFlagsChanged(update))
            .unwrap();
        account.app.poll_backend_events();
        assert!(account.app.mailbox.messages[0].answered);
        assert_eq!(shown_ids(&account.app), [20]);
    }

    #[test]
    fn what_fails_in_the_folder_is_undone_behind_the_results() {
        let mut account = WholeAccount::new();
        press(&mut account.app, KeyCode::Char('y'));
        press(&mut account.app, KeyCode::Char('$'));
        assert_eq!(shown_ids(&account.app), [1, 3, 4, 5]);
        account.search();
        account.fail_everything();
        let status = account.app.inbox_status_line().unwrap();
        assert!(status.contains("in Inbox: no"), "{status}");
        assert_eq!(shown_ids(&account.app), [10, 3, 11]);
        assert!(account.app.scheduled_actions.is_empty());

        // The failure, and then the search.
        press(&mut account.app, KeyCode::Esc);
        press(&mut account.app, KeyCode::Esc);
        assert_eq!(shown_ids(&account.app), [1, 2, 3, 4, 5]);
        assert_eq!(account.app.mailbox.messages[1].status, MessageStatus::Read);
    }

    #[test]
    fn archiving_a_result_takes_it_out_of_the_folder_as_well() {
        let backend = crate::backend::mock::MockBackend::empty();
        for id in 1..=3 {
            let mut message = make_message(id, MessageStatus::Read);
            message.subject = "Plan x".to_string();
            backend.insert(MailboxKind::Inbox, message);
        }
        let mut app = test_app_with_backend(vec![], Arc::new(backend));
        app.begin_mailbox_load(MailboxKind::Inbox, None).unwrap();
        pump_until(&mut app, "the inbox", |app| app.mailbox_loader.is_none());
        assert_eq!(shown_ids(&app), [1, 2, 3]);

        for code in [KeyCode::Char('/'), KeyCode::Tab, KeyCode::Tab] {
            press(&mut app, code);
        }
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Enter);
        settle_search(&mut app);
        assert_eq!(shown_ids(&app), [1, 2, 3]);
        press(&mut app, KeyCode::Char('y'));
        press(&mut app, KeyCode::Char('$'));
        assert_eq!(shown_ids(&app), [1, 2]);
        settle_search(&mut app);
        press(&mut app, KeyCode::Esc);
        assert_eq!(shown_ids(&app), [1, 2]);
    }

    #[test]
    fn refreshing_the_results_searches_again() {
        let mut account = WholeAccount::new();
        account.search();
        account.app.mailbox.selected = Some(1);
        press(&mut account.app, KeyCode::F(5));
        assert!(shown_ids(&account.app).is_empty());
        let found = |id| (make_message(id, MessageStatus::Read), MailboxKind::Inbox);
        account.answer(vec![found(3), found(12)]);
        assert_eq!(account.app.selected_message_id(), Some(3));

        // So does another query, but not the same one.
        press(&mut account.app, KeyCode::Char('/'));
        press(&mut account.app, KeyCode::Enter);
        assert_eq!(shown_ids(&account.app), [3, 12]);
        press(&mut account.app, KeyCode::Char('/'));
        press(&mut account.app, KeyCode::Char('y'));
        assert_eq!(shown_ids(&account.app), [3, 12], "until it is complete");
        press(&mut account.app, KeyCode::Enter);
        account.answers.send(Err(anyhow!("no index"))).unwrap();
        settle_search(&mut account.app);
        assert_eq!(
            account.app.search_source(),
            SearchSource::Failed("no index")
        );
        assert!(account.app.inbox_info_bar().contains("Search: xy"));

        press(&mut account.app, KeyCode::Esc);
        assert_eq!(shown_ids(&account.app), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn leaving_the_search_field_does_not_replace_the_results() {
        let mut account = WholeAccount::new();
        account.search();
        press(&mut account.app, KeyCode::Char('/'));
        press(&mut account.app, KeyCode::Char('y'));
        account.app.handle_click(Click::Message(0), 0).unwrap();
        assert_eq!(account.app.search_state(), Some(("x", 1, false)));
        assert_eq!(account.app.selected_message_id(), Some(10));
        assert!(!account.app.has_work_in_flight());
    }

    #[test]
    fn a_folder_goes_on_loading_behind_the_results() {
        let mut account = WholeAccount::new();
        let app = &mut account.app;
        app.begin_mailbox_load(MailboxKind::Trash, None).unwrap();
        let (sender, receiver) = mpsc::channel();
        app.mailbox_loader = Some(MailboxLoaderState { receiver });
        account.search();

        let mut message = make_message(30, MessageStatus::Read);
        message.seq = 1;
        let (_events, events) = mpsc::channel();
        let status = None;
        for update in [
            MailboxLoadUpdate::Started { total: 1 },
            MailboxLoadUpdate::Batch(vec![message]),
            MailboxLoadUpdate::Finished { events, status },
        ] {
            sender.send(update).unwrap();
        }
        let app = &mut account.app;
        pump_until(app, "the folder to load", |app| {
            app.mailbox_loader.is_none()
        });
        assert_eq!(shown_ids(app), [10, 3, 11]);
        press(app, KeyCode::Esc);
        assert_eq!(shown_ids(app), [30]);

        // Going to another folder leaves nothing behind.
        account.search();
        account.app.switch_mailbox(MailboxKind::Inbox).unwrap();
        assert!(account.app.results.is_none() && account.app.search.is_none());
    }

    #[test]
    fn tab_searches_the_server_for_what_was_filtered_by() {
        let (mut app, answers) = app_searching_the_server();
        press(&mut app, KeyCode::Esc);
        assert!(!app.has_work_in_flight(), "nobody waits for it anymore");
        answers.send(Ok(vec![5])).unwrap();

        for code in [KeyCode::Char('/'), KeyCode::Char('3'), KeyCode::Enter] {
            press(&mut app, code);
        }
        assert!(!app.has_work_in_flight());
        press(&mut app, KeyCode::Tab);
        assert!(app.has_work_in_flight());
        answers.send(Ok(vec![5])).unwrap();
        settle_search(&mut app);
        assert_eq!(shown_ids(&app), [5]);
    }

    #[test]
    fn a_failed_search_leaves_the_filter_and_can_be_repeated() {
        let (mut app, answers) = app_searching_the_server();
        answers.send(Err(anyhow::anyhow!("no index"))).unwrap();
        settle_search(&mut app);
        assert_eq!(app.search_source(), SearchSource::Failed("no index"));
        assert_eq!(shown_ids(&app), [3]);

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        answers.send(Ok(vec![2, 5])).unwrap();
        settle_search(&mut app);
        assert_eq!(shown_ids(&app), [2, 5]);
    }

    // -- Paste routing --------------------------------------------------------

    #[test]
    fn pasted_text_reaches_the_focused_compose_field() {
        let mut app = test_app(vec![]);
        app.open_compose();

        app.handle_paste_text("someone@example.com").expect("paste");

        let compose = app.compose.as_ref().expect("compose open");
        assert_eq!(
            compose.field_data(ComposeField::To).0,
            "someone@example.com",
            "bracketed paste is the only route into the field; dropping it loses the paste"
        );
        assert!(compose.attachments().is_empty());
    }

    #[test]
    fn pasted_text_reaches_the_search_input() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.open_search();

        app.handle_paste_text("invoice").expect("paste");

        assert_eq!(
            app.search.as_ref().expect("search open").input.value,
            "invoice"
        );
    }

    #[test]
    fn pasted_text_reaches_the_save_attachment_folder_field() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app(vec![message.clone()]);
        app.save_attachment = Some(SaveAttachmentDialog::new(String::new()));
        if let Some(dialog) = app.save_attachment.as_mut() {
            dialog.focus = SaveAttachmentFocus::Folder;
        }

        app.handle_paste_text("/tmp/target-dir").expect("paste");

        let dialog = app.save_attachment.as_ref().expect("dialog open");
        assert_eq!(dialog.folder_data().0, "/tmp/target-dir");
    }

    #[test]
    fn dropping_a_file_while_composing_attaches_it() {
        use std::io::Write as _;

        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        file.write_all(b"payload").expect("write");
        let path = file.path().to_string_lossy().into_owned();

        let mut app = test_app(vec![]);
        app.open_compose();

        app.handle_paste_text(&path).expect("paste");

        let compose = app.compose.as_ref().expect("compose open");
        assert_eq!(compose.attachments().len(), 1);
        assert_eq!(compose.attachments()[0].data, b"payload");
        assert_eq!(
            compose.field_data(ComposeField::To).0,
            "",
            "a drop must not also type the path into the focused field"
        );
    }

    // -- Asking before attaching something big --------------------------------

    /// A file over the threshold, made sparse: the guard reads the length from
    /// the filesystem, so there is no reason to write ten megabytes to test it.
    fn oversized_file() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        file.as_file()
            .set_len(LARGE_ATTACHMENT_BYTES + 1)
            .expect("grow file");
        file
    }

    fn drop_file(app: &mut App, file: &tempfile::NamedTempFile) {
        let path = file.path().to_string_lossy().into_owned();
        app.handle_paste_text(&path).expect("drop");
    }

    #[test]
    fn a_large_file_is_not_read_until_the_user_approves_it() {
        let file = oversized_file();
        let mut app = test_app(vec![]);
        app.open_compose();

        drop_file(&mut app, &file);

        let compose = app.compose.as_ref().expect("compose open");
        assert!(
            compose.attachments().is_empty(),
            "the file must not be in the message before the question is answered"
        );
        let (name, size, projected) = compose
            .large_attachment_question()
            .expect("the user has to be asked");
        assert_eq!(name, file.path().file_name().unwrap().to_string_lossy());
        assert_eq!(size as u64, LARGE_ATTACHMENT_BYTES + 1);
        assert!(
            projected > size,
            "the projected message counts the base64 encoding, not the bytes on disk"
        );
    }

    #[test]
    fn approving_a_large_file_attaches_it() {
        let file = oversized_file();
        let mut app = test_app(vec![]);
        app.open_compose();
        drop_file(&mut app, &file);

        app.handle_key(KeyEvent::from(KeyCode::Char('y')))
            .expect("approve");

        let compose = app.compose.as_ref().expect("compose open");
        assert_eq!(compose.attachments().len(), 1);
        assert_eq!(
            compose.attachments()[0].size() as u64,
            LARGE_ATTACHMENT_BYTES + 1
        );
        assert!(compose.large_attachment_question().is_none());
    }

    #[test]
    fn declining_a_large_file_leaves_the_message_alone() {
        let file = oversized_file();
        let mut app = test_app(vec![]);
        app.open_compose();
        drop_file(&mut app, &file);

        app.handle_key(KeyEvent::from(KeyCode::Esc)).expect("skip");

        let compose = app
            .compose
            .as_ref()
            .expect("Esc answers the question, it does not cancel compose");
        assert!(compose.attachments().is_empty());
        assert!(compose.large_attachment_question().is_none());
        assert!(
            compose
                .status()
                .is_some_and(|line| line.starts_with("Skipped")),
            "a file left out has to say so: {:?}",
            compose.status()
        );
    }

    /// The question interrupts a drop part-way through, so the files behind it
    /// have to survive the wait and still be attached afterwards.
    #[test]
    fn a_drop_carries_on_after_the_question_is_answered() {
        use std::io::Write as _;

        let mut small = tempfile::NamedTempFile::new().expect("temp file");
        small.write_all(b"first").expect("write");
        let large = oversized_file();
        let mut last = tempfile::NamedTempFile::new().expect("temp file");
        last.write_all(b"third").expect("write");

        let mut app = test_app(vec![]);
        app.open_compose();
        app.handle_paste_text(&format!(
            "{}\n{}\n{}",
            small.path().display(),
            large.path().display(),
            last.path().display()
        ))
        .expect("drop");

        {
            let compose = app.compose.as_ref().expect("compose open");
            assert_eq!(
                compose.attachments().len(),
                1,
                "the drop stops at the file it has to ask about"
            );
            assert!(compose.large_attachment_question().is_some());
        }

        app.handle_key(KeyEvent::from(KeyCode::Char('n')))
            .expect("skip the big one");

        let compose = app.compose.as_ref().expect("compose open");
        let names: Vec<&str> = compose
            .attachments()
            .iter()
            .map(|attachment| attachment.filename.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                small.path().file_name().unwrap().to_str().unwrap(),
                last.path().file_name().unwrap().to_str().unwrap()
            ],
            "the file behind the question still gets attached"
        );
        assert_eq!(
            compose.status(),
            Some("Attached 2 files (10B). Skipped 1."),
            "the summary covers the whole drop, not just the part after the answer"
        );
    }

    #[test]
    fn the_message_size_counts_the_body_and_the_encoded_attachments() {
        use std::io::Write as _;

        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        file.write_all(&[0u8; 3000]).expect("write");

        let mut app = test_app(vec![]);
        app.open_compose();
        let body_only = app.compose.as_ref().expect("compose").message_size();

        drop_file(&mut app, &file);

        let compose = app.compose.as_ref().expect("compose open");
        assert_eq!(compose.message_size(), body_only + base64_size(3000));
        assert!(
            compose.message_size() > body_only + 3000,
            "base64 costs a third on top of the bytes on disk"
        );
    }

    #[test]
    fn base64_size_counts_the_padding_and_the_line_breaks() {
        assert_eq!(base64_size(0), 0);
        // Three bytes are one full quantum: four characters, one line, one CRLF.
        assert_eq!(base64_size(3), 4 + 2);
        // One byte still costs a padded quantum.
        assert_eq!(base64_size(1), 4 + 2);
        // 57 bytes is exactly one 76-character line.
        assert_eq!(base64_size(57), 76 + 2);
        assert_eq!(base64_size(58), 80 + 4);
    }

    // -- Handing the terminal to the editor and getting it back ---------------

    // These are Unix-only because crossterm may drive a Windows console through
    // the API instead of writing escape sequences, leaving the sink they assert
    // on empty.  The behaviour under test is the same on both.

    /// What the editor is given: a cooked terminal on the main screen with a
    /// visible cursor.  Raw mode is a termios call, so it leaves no bytes here.
    #[cfg(unix)]
    const RELEASED: &str = concat!(
        "\u{1b}[?2004l", // DisableBracketedPaste
        "\u{1b}[?1049l", // LeaveAlternateScreen
        "\u{1b}[?25h",   // Show cursor
    );

    /// What the app takes back once the editor exits.
    #[cfg(unix)]
    const RESTORED: &str = concat!(
        "\u{1b}[?1049h", // EnterAlternateScreen
        "\u{1b}[?2004h", // EnableBracketedPaste
    );

    #[test]
    fn a_startup_notice_is_shown_once_the_mailbox_has_loaded() {
        let mut app = test_app(vec![]);
        app.set_startup_notice("Mind the gap.".to_string());
        let mut finish_loading = || {
            app.apply_mailbox_loader_update(MailboxLoadUpdate::Finished {
                events: mpsc::channel().1,
                status: None,
            });
            app.mailbox.status_line.clone().expect("a status")
        };

        assert_eq!(finish_loading(), "Mind the gap.");
        assert!(finish_loading().starts_with("Loaded"));
    }

    #[test]
    fn visual_is_tried_before_editor() {
        let set = |command: &str| Some(command.to_string());
        assert_eq!(editor_command([None, set("nvim"), set("ed")]), "nvim");
        assert_eq!(editor_command([None, None, set("ed")]), "ed");
        assert_eq!(editor_command([None, set(""), set("ed")]), "ed");
        assert_eq!(
            editor_command([None, set("code --wait"), None]),
            "code --wait"
        );
        assert_eq!(editor_command([None, None, None]), "vi");
        assert_eq!(editor_command([set("pure"), set("nvim"), None]), "pure");
    }

    #[test]
    fn the_editor_can_tell_the_format_by_the_file() {
        for (format, expected) in [(EditorFormat::Markdown, "md"), (EditorFormat::Html, "html")] {
            let file = editor_temp_file(format).expect("temp file");
            assert_eq!(
                file.path().extension().and_then(|suffix| suffix.to_str()),
                Some(expected)
            );
        }
    }

    /// Drive the editor helper the way [`App::edit_compose_body`] does.
    ///
    /// Raw mode is process-wide and `cargo test` runs with the developer's
    /// terminal attached, so this puts it back the way it was found before any
    /// assertion can panic -- leaving it raw would wreck the shell that ran the
    /// tests.
    #[cfg(unix)]
    fn run_editor_in_test(
        app: &mut App,
        sink: &mut Vec<u8>,
        program: &str,
    ) -> std::io::Result<ExitStatus> {
        let was_raw = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
        let status = app.run_editor_command(sink, &mut Command::new(program));
        if !was_raw {
            let _ = crossterm::terminal::disable_raw_mode();
        }
        status
    }

    /// The drop-to-attach path above works only while bracketed paste is on,
    /// and every editor worth the name turns it off on its way out.
    #[cfg(unix)]
    #[test]
    fn the_editor_gets_the_terminal_and_gives_it_back() {
        let mut app = test_app(vec![]);
        let mut terminal = Vec::new();
        let status = run_editor_in_test(&mut app, &mut terminal, "true").expect("run");

        assert!(status.success());
        assert_eq!(
            String::from_utf8(terminal).expect("utf-8"),
            format!("{RELEASED}{RESTORED}"),
            "the modes are released for the editor and taken back once it exits"
        );
        assert!(
            app.take_full_redraw(),
            "re-entering the alternate screen clears it, so the next frame cannot be a diff"
        );
        assert!(!app.take_full_redraw(), "the request is taken, not latched");
    }

    #[cfg(unix)]
    #[test]
    fn the_editor_gets_the_mouse_as_well() {
        let mut app = test_app(vec![]);
        app.set_mouse(true);
        let mut terminal = Vec::new();
        run_editor_in_test(&mut app, &mut terminal, "true").expect("run");
        assert_eq!(
            String::from_utf8(terminal).expect("utf-8"),
            format!("\u{1b}[?1006l\u{1b}[?1000l{RELEASED}{RESTORED}\u{1b}[?1000h\u{1b}[?1006h")
        );
    }

    /// An editor the user quit without saving exits non-zero -- but it still had
    /// the terminal, so the restore is just as necessary.
    #[cfg(unix)]
    #[test]
    fn the_terminal_comes_back_from_an_editor_that_failed() {
        let mut app = test_app(vec![]);
        let mut terminal = Vec::new();
        let status = run_editor_in_test(&mut app, &mut terminal, "false").expect("run");

        assert!(!status.success());
        assert_eq!(
            String::from_utf8(terminal).expect("utf-8"),
            format!("{RELEASED}{RESTORED}")
        );
        assert!(app.take_full_redraw());
    }

    #[cfg(unix)]
    #[test]
    fn the_terminal_comes_back_from_an_editor_that_never_launches() {
        let mut app = test_app(vec![]);
        let mut terminal = Vec::new();
        let result = run_editor_in_test(&mut app, &mut terminal, "elma-no-such-editor");

        assert!(result.is_err(), "a missing editor has to be reported");
        assert_eq!(
            String::from_utf8(terminal).expect("utf-8"),
            format!("{RELEASED}{RESTORED}"),
            "the early return out of edit_compose_body still leaves a usable terminal"
        );
        assert!(app.take_full_redraw());
    }

    // -- Carrying attachments into compose ------------------------------------

    /// Backend that serves blob downloads, like JMAP does, and has a web
    /// interface.
    struct BlobBackend;

    /// With all that would not survive being read as text.
    const RAW_MESSAGE: &[u8] = b"Subject: x\r\nX-Odd:  \xff \r\n\r\nline\nline\r\n\r\n";

    impl MailBackend for BlobBackend {
        fn has_web_interface(&self) -> bool {
            true
        }

        fn web_url(
            &self,
            mailbox: MailboxKind,
            message: Option<MessageId>,
        ) -> anyhow::Result<Option<String>> {
            Ok(match message {
                Some(id) => Some(format!("https://example.com/{id}")),
                None if mailbox == MailboxKind::Inbox => Some("https://example.com/".to_string()),
                None => None,
            })
        }

        fn load_mailbox(
            &self,
            _mailbox: MailboxKind,
        ) -> anyhow::Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
            let (_tx, rx) = mpsc::channel();
            Ok((
                MailboxSnapshot {
                    total: 0,
                    messages: vec![],
                },
                rx,
            ))
        }

        fn load_message(&self, _message_id: MessageId) -> anyhow::Result<MessageContent> {
            Ok(MessageContent::default())
        }

        fn load_raw_message(&self, message_id: MessageId) -> anyhow::Result<Vec<u8>> {
            if message_id == 404 {
                anyhow::bail!("it is gone");
            }
            Ok(RAW_MESSAGE.to_vec())
        }

        fn apply_actions(
            &self,
            _actions: Vec<Action>,
        ) -> anyhow::Result<mpsc::Receiver<ActionStatus>> {
            let (_tx, rx) = mpsc::channel();
            Ok(rx)
        }

        fn send_message(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }

        fn save_draft(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }

        fn fetch_attachment_blob(&self, blob_id: &str) -> anyhow::Result<Vec<u8>> {
            if blob_id == "missing" {
                anyhow::bail!("no such blob");
            }
            Ok(format!("blob:{blob_id}").into_bytes())
        }
    }

    fn attachment(
        filename: Option<&str>,
        mime_type: &str,
        data: Option<&[u8]>,
        blob_id: Option<&str>,
    ) -> MessageAttachment {
        MessageAttachment {
            filename: filename.map(str::to_string),
            mime_type: mime_type.to_string(),
            size: data.map_or(0, |d| d.len()),
            data: data.map(<[u8]>::to_vec),
            blob_id: blob_id.map(str::to_string),
            inline: false,
            content_id: None,
        }
    }

    /// The same, but a part the body references as `cid:…`.
    fn inline_attachment(filename: &str, data: &[u8]) -> MessageAttachment {
        MessageAttachment {
            inline: true,
            ..attachment(Some(filename), "image/png", Some(data), None)
        }
    }

    #[test]
    fn restore_compose_attachments_keeps_inline_bytes() {
        let app = test_app(vec![]);
        let content = MessageContent {
            mailer: String::new(),
            parts: vec![],
            attachments: vec![attachment(
                Some("report.pdf"),
                "application/pdf",
                Some(b"%PDF-1.7"),
                None,
            )],
            ..Default::default()
        };

        let (restored, unavailable) = restore_compose_attachments(app.backend.as_ref(), &content);
        assert_eq!(unavailable, 0);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].filename, "report.pdf");
        assert_eq!(restored[0].mime_type, "application/pdf");
        assert_eq!(restored[0].data, b"%PDF-1.7");
    }

    #[test]
    fn restore_compose_attachments_downloads_blobs() {
        let app = test_app_with_backend(vec![], Arc::new(BlobBackend));
        let content = MessageContent {
            mailer: String::new(),
            parts: vec![],
            attachments: vec![
                attachment(Some("sheet.xlsx"), "application/pdf", None, Some("b1")),
                // No filename: the name has to come from the content type.
                attachment(None, "image/png", None, Some("b2")),
            ],
            ..Default::default()
        };

        let (restored, unavailable) = restore_compose_attachments(app.backend.as_ref(), &content);
        assert_eq!(unavailable, 0);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].data, b"blob:b1");
        assert_eq!(restored[1].filename, "attachment-2.png");
        assert_eq!(restored[1].data, b"blob:b2");
    }

    #[test]
    fn restore_compose_attachments_counts_unavailable() {
        let app = test_app_with_backend(vec![], Arc::new(BlobBackend));
        let content = MessageContent {
            mailer: String::new(),
            parts: vec![],
            attachments: vec![
                attachment(Some("ok.txt"), "text/plain", Some(b"hi"), None),
                // Download fails.
                attachment(Some("bad.txt"), "text/plain", None, Some("missing")),
                // Neither bytes nor a blob to fetch.
                attachment(Some("gone.txt"), "text/plain", None, None),
            ],
            ..Default::default()
        };

        let (restored, unavailable) = restore_compose_attachments(app.backend.as_ref(), &content);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].filename, "ok.txt");
        assert_eq!(
            unavailable, 2,
            "attachments that cannot be recovered must be counted, not dropped silently"
        );
    }

    /// An embedded image is a file, but it is not something the sender
    /// attached: a forward quotes the body as text, so carrying the logo over
    /// would attach it to a message that no longer references it.
    #[test]
    fn restore_compose_attachments_leaves_inline_parts_behind() {
        let app = test_app(vec![]);
        let content = MessageContent {
            mailer: String::new(),
            parts: vec![],
            attachments: vec![
                inline_attachment("signature-logo.png", b"PNG"),
                attachment(Some("report.pdf"), "application/pdf", Some(b"%PDF"), None),
            ],
            ..Default::default()
        };

        let (restored, unavailable) = restore_compose_attachments(app.backend.as_ref(), &content);
        assert_eq!(unavailable, 0, "a part left out on purpose is not a loss");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].filename, "report.pdf");
    }

    /// The save dialog is the one place inline parts are offered, so the guard
    /// that refuses to open it has to count them.
    #[test]
    fn a_message_with_only_an_inline_image_can_still_be_saved_from() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app(vec![message]);
        app.show_loaded_message(
            1,
            MessageContent {
                mailer: String::new(),
                parts: vec![],
                attachments: vec![inline_attachment("signature-logo.png", b"PNG")],
                ..Default::default()
            },
        );

        app.handle_key(KeyEvent::from(KeyCode::Char('S')))
            .expect("open the save dialog");

        assert!(
            app.save_attachment.is_some(),
            "an embedded image is still a file the reader can keep"
        );
        assert_eq!(app.save_attachment_attachments().len(), 1);
    }

    /// Pick the item with this label from the menu.
    fn choose(app: &mut App, label: &str) {
        press(app, KeyCode::Char('.'));
        let menu = app.action_menu.as_mut().expect("the menu");
        let index = menu.items().iter().position(|item| item.label == label);
        menu.select(index.expect("an item with this label"));
        press(app, KeyCode::Enter);
    }

    /// Have the message that is at hand in `app` saved at `path`, and return what
    /// is said about it.
    fn save_message_at(app: &mut App, path: &std::path::Path) -> String {
        choose(app, "Save as an .eml file...");
        app.message_prompt.as_mut().expect("the prompt").input = TextFieldState::default();
        app.handle_paste_text(&path.to_string_lossy()).unwrap();
        press(app, KeyCode::Enter);
        assert!(app.message_prompt.is_none());
        pump_until(app, "the message to be saved", |app| {
            app.saving_message.is_none()
        });
        match app.message_view.as_ref() {
            Some(view) => view.info_line.clone(),
            None => app.mailbox.status_line.clone(),
        }
        .expect("a status")
    }

    #[test]
    fn a_message_is_saved_byte_for_byte() {
        let folder = tempfile::tempdir().unwrap();
        let mut message = make_message(1, MessageStatus::Read);
        message.subject = "[PATCH 1/2] fix: it".to_string();
        let mut app = test_app_with_backend(vec![message], Arc::new(BlobBackend));

        // To a file from the list, in a folder that is yet to be created.
        let file = folder.path().join("new").join("a.eml");
        let status = save_message_at(&mut app, &file);
        assert_eq!(status, format!("Saved to {}", file.display()));
        assert_eq!(fs::read(&file).unwrap(), RAW_MESSAGE);

        // To a folder from the viewer, twice.
        app.show_loaded_message(1, MessageContent::default());
        for name in ["[PATCH 1_2] fix_ it.eml", "[PATCH 1_2] fix_ it (1).eml"] {
            let status = save_message_at(&mut app, folder.path());
            let file = folder.path().join(name);
            assert_eq!(status, format!("Saved to {}", file.display()));
            assert_eq!(fs::read(&file).unwrap(), RAW_MESSAGE);
        }
    }

    #[test]
    fn a_message_that_cannot_be_saved_is_reported() {
        let folder = tempfile::tempdir().unwrap();
        let message = make_message(404, MessageStatus::Read);
        let mut app = test_app_with_backend(vec![message], Arc::new(BlobBackend));
        let status = save_message_at(&mut app, &folder.path().join("a.eml"));
        assert_eq!(status, "Cannot save the message: it is gone");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);

        let mut app = test_app(Vec::new());
        app.ask_where_to_save_message();
        assert!(app.message_prompt.is_none());
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("No message selected.")
        );
    }

    /// Pipe the message at hand to `command`, and wait for it to finish.
    #[cfg(unix)]
    fn pipe_to(app: &mut App, command: &str, decoded: bool) -> (String, String) {
        press(app, KeyCode::Char('|'));
        if decoded {
            press(app, KeyCode::Tab);
        }
        app.handle_paste_text(command).unwrap();
        press(app, KeyCode::Enter);
        pump_until(app, "the command to finish", |app| {
            !app.has_work_in_flight()
        });
        let piped = app.piped_message.as_ref().expect("the outcome is shown");
        let PipeState::Done(outcome) = &piped.state else {
            panic!("the command is still running");
        };
        (outcome.output.clone(), outcome.status.clone())
    }

    #[cfg(unix)]
    #[test]
    fn commands_can_be_run_again() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app_with_backend(vec![message], Arc::new(BlobBackend));
        for command in ["echo one", "echo two"] {
            pipe_to(&mut app, command, false);
            press(&mut app, KeyCode::Esc);
        }
        press(&mut app, KeyCode::Char('|'));
        app.handle_paste_text("typed").unwrap();
        for (key, command) in [
            (KeyCode::Down, "typed"),
            (KeyCode::Up, "echo two"),
            (KeyCode::Up, "echo one"),
            (KeyCode::Up, "echo one"),
            (KeyCode::Down, "echo two"),
            (KeyCode::Down, "typed"),
        ] {
            press(&mut app, key);
            let input = app.message_prompt.as_ref().expect("the prompt").input();
            assert_eq!(input, (command, command.len()));
        }
        press(&mut app, KeyCode::Esc);

        // There is no such thing for files.
        app.ask_where_to_save_message();
        let file = app.message_prompt.as_ref().unwrap().input.value.clone();
        press(&mut app, KeyCode::Up);
        assert_eq!(app.message_prompt.as_ref().unwrap().input.value, file);
    }

    #[cfg(unix)]
    #[test]
    fn a_message_is_piped_as_it_is_or_as_text() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("raw");
        let mut message = make_message(1, MessageStatus::Read);
        message.subject = "Lunch\nBcc: x".to_string();
        let mut app = test_app_with_backend(vec![message], Arc::new(BlobBackend));

        let command = format!("cat > '{}'; echo done; exit 4", file.display());
        let (output, status) = pipe_to(&mut app, &command, false);
        assert_eq!(
            (output.as_str(), status.as_str()),
            ("done", "Exit status 4")
        );
        assert_eq!(fs::read(&file).unwrap(), RAW_MESSAGE);
        press(&mut app, KeyCode::Esc);
        assert!(app.piped_message.is_none());

        app.show_loaded_message(
            1,
            MessageContent {
                from: vec!["Ann <ann@example.com>".to_string()],
                parts: vec![MessageContentPart {
                    content_type: "text/html".to_string(),
                    content: b"<p>At <b>noon</b>?</p>".to_vec(),
                    superseded: false,
                }],
                ..Default::default()
            },
        );
        let (output, _) = pipe_to(&mut app, "cat", true);
        assert!(
            output.starts_with("From: Ann <ann@example.com>\n"),
            "{output}"
        );
        assert!(output.contains("\nSubject: Lunch Bcc: x\n"), "{output}");
        assert!(output.ends_with("\n\nAt noon?"), "{output}");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_hangs_can_be_stopped() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app_with_backend(vec![message], Arc::new(BlobBackend));
        press(&mut app, KeyCode::Char('|'));
        app.handle_paste_text("sleep 20").unwrap();
        press(&mut app, KeyCode::Enter);
        // Nothing else gets a key meanwhile.
        press(&mut app, KeyCode::Char('d'));
        assert!(app.piped_message.is_some());
        press(&mut app, KeyCode::Esc);
        assert!(app.piped_message.is_none());
        assert!(app.scheduled_actions.is_empty());
    }

    fn part(content_type: &str, content: &str) -> MessageContentPart {
        MessageContentPart {
            content_type: content_type.to_string(),
            content: content.as_bytes().to_vec(),
            superseded: false,
        }
    }

    #[test]
    fn a_message_is_copied_as_markdown() {
        let long = "word ".repeat(60);
        let content = MessageContent {
            parts: vec![
                part(
                    "text/html",
                    &format!(
                        "<h1>Hi</h1><p>A <b>bold</b> <a href=\"https://example.com/\">link</a></p>\
                         <ul><li>one<li>two</ul><p>{long}</p>"
                    ),
                ),
                part("text/calendar", "BEGIN:VCALENDAR"),
                part("text/plain", "\r\n- * a_b_c\r\n  <x>\r\n\r\n"),
            ],
            ..Default::default()
        };
        assert_eq!(
            message_as_markdown(&content).unwrap(),
            format!(
                "# Hi\n\nA **bold** [link](https://example.com/)\n\n- one\n- two\n\n{}\n\n\
                 - * a_b_c\n  <x>\n",
                long.trim_end()
            )
        );
    }

    #[test]
    fn a_link_is_opened_once_its_address_was_shown() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = std::rc::Rc::clone(&opened);
        app.set_opener(Box::new(move |target| {
            log.borrow_mut().push(target.to_string_lossy().into_owned());
            Ok(())
        }));
        let show = |app: &mut App, text: &str| {
            let content = MessageContent {
                parts: vec![part("text/plain", text)],
                ..Default::default()
            };
            app.show_loaded_message(1, content);
            press(app, KeyCode::Char('L'));
        };

        show(&mut app, "nothing here");
        assert!(app.link_picker.is_none());
        let view = app.message_view.as_ref().unwrap();
        assert_eq!(
            view.info_line.as_deref(),
            Some("There are no links in this message")
        );

        let text = "https://a.example/ https://b.example/ mailto:ann@example.com?subject=Hi";
        show(&mut app, text);
        press(&mut app, KeyCode::Down);
        assert!(opened.borrow().is_empty());
        press(&mut app, KeyCode::Enter);
        assert_eq!(*opened.borrow(), ["https://b.example/"]);
        assert!(app.link_picker.is_none());

        // An address is written to right here.
        press(&mut app, KeyCode::Char('L'));
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Enter);
        let compose = app.compose.as_ref().expect("a new message");
        assert_eq!(compose.to.value, "ann@example.com");
        assert_eq!(compose.subject.value, "Hi");
        assert_eq!(opened.borrow().len(), 1);
    }

    #[test]
    fn a_link_is_copied_from_the_list() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        let copied = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = std::rc::Rc::clone(&copied);
        app.set_clipboard(Box::new(move |text| {
            let (sender, receiver) = mpsc::channel();
            let _ = sender.send(true);
            log.borrow_mut().push(text);
            Ok(receiver)
        }));
        let text = "https://a.example/ https://b.example/ https://a.example/";
        let content = MessageContent {
            parts: vec![part("text/plain", text)],
            ..Default::default()
        };
        app.show_loaded_message(1, content);
        press(&mut app, KeyCode::Char('L'));
        assert_eq!(app.link_picker.as_ref().unwrap().links().len(), 2);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('c'));
        app.poll_copying();
        assert_eq!(*copied.borrow(), ["https://b.example/"]);
        assert!(app.link_picker.is_none());
        let view = app.message_view.as_ref().unwrap();
        assert_eq!(view.info_line.as_deref(), Some("Copied https://b.example/"));
    }

    /// All that is lost on the way are the line breaks nobody asked for.
    #[test]
    fn copied_paragraphs_are_not_wrapped() {
        let long = "a > b - 1. *c* # d ".repeat(12);
        let html = format!(
            "<p>{long}</p><p>one<br>two</p><ul><li>{long}<ul><li>{long}</ul></ul>\
             <blockquote><p>{long}<p>{long}</blockquote>\
             <p><b>{long}</b> and <code>{long}</code></p><pre>x\n  y\n</pre>\
             <table><tr><th>a<td>b<tr><td>{long}<td>c</table>"
        );
        let content = MessageContent {
            parts: vec![part("text/html", &html)],
            ..Default::default()
        };
        let text = message_as_markdown(&content).unwrap();
        assert_eq!(text.matches("one\\\ntwo").count(), 1, "{text}");
        assert!(text.contains("x\n  y\n"), "{text}");
        for line in text.lines().filter(|line| line.contains("d a")) {
            assert_eq!(line.matches("# d").count() % 12, 0, "{line}");
        }

        let mut wrapped = Vec::new();
        let document = html::parse(Cursor::new(html)).unwrap();
        markdown::write(&mut wrapped, &document).unwrap();
        assert_eq!(
            markdown::parse(Cursor::new(text)).unwrap(),
            markdown::parse(Cursor::new(wrapped)).unwrap()
        );
    }

    #[test]
    fn copying_says_how_it_went() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        let copied = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = std::rc::Rc::clone(&copied);
        app.set_clipboard(Box::new(move |text| {
            let (sender, receiver) = mpsc::channel();
            let _ = sender.send(text.contains("sure"));
            log.borrow_mut().push(text);
            Ok(receiver)
        }));
        for (text, status) in [
            ("sure", "Copied the message as Markdown"),
            (
                "maybe",
                "Asked the terminal to copy the message as Markdown",
            ),
            (" ", "Cannot copy the message: there is no text in it"),
        ] {
            app.show_loaded_message(
                1,
                MessageContent {
                    parts: vec![part("text/plain", text)],
                    ..Default::default()
                },
            );
            choose(&mut app, "Copy as Markdown");
            app.poll_backend_events();
            let view = app.message_view.as_ref().expect("the message is open");
            assert_eq!(view.info_line.as_deref(), Some(status));
        }
        assert_eq!(*copied.borrow(), ["sure\n", "maybe\n"]);
    }

    #[test]
    fn a_message_is_viewed_in_the_browser() {
        let (mut app, opened) = app_opening(vec![MessageAttachment {
            content_id: Some("logo".to_string()),
            ..attachment(None, "image/png", Some(b"png"), None)
        }]);
        press(&mut app, KeyCode::Esc);
        let view = |app: &mut App| {
            pump_until(app, "the page", |app| app.browser_page.is_none());
            app.message_view
                .as_ref()
                .unwrap()
                .info_line
                .clone()
                .unwrap()
        };

        press(&mut app, KeyCode::Char('o'));
        assert_eq!(
            view(&mut app),
            "Cannot view the message in the browser: there is no HTML in it"
        );
        assert!(opened.borrow().is_empty());

        let view_state = app.message_view.as_ref().unwrap();
        let (id, mut content) = (view_state.message_id, view_state.content.clone());
        content.parts.push(MessageContentPart {
            content_type: "text/html".to_string(),
            content: b"<img src=\"cid:logo\"><img src=\"https://example.com/\">".to_vec(),
            superseded: false,
        });
        app.show_loaded_message(id, content);
        press(&mut app, KeyCode::Char('o'));
        assert!(view(&mut app).contains("without remote content"));

        // Remote content takes a yes.
        choose(&mut app, "View with remote content...");
        press(&mut app, KeyCode::Char('n'));
        assert!(app.browser_page.is_none());
        choose(&mut app, "View with remote content...");
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(view(&mut app), "Opened in the browser");

        let opened = opened.borrow().clone();
        assert_eq!(opened.len(), 2);
        let pages: Vec<_> = opened
            .iter()
            .map(|path| fs::read_to_string(path).expect("the page"))
            .collect();
        assert!(pages[0].contains("img-src data:;"), "{}", pages[0]);
        assert!(
            pages[1].contains("img-src data: https: http:;"),
            "{}",
            pages[1]
        );
        assert!(pages[0].contains("<img src=\"data:image/png;base64,cG5n\">"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&opened[0]).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o400);
        }
        drop(app);
        assert!(!opened[0].exists());
    }

    #[test]
    fn a_saved_message_is_named_after_its_subject() {
        for (subject, name) in [
            ("Lunch?", "Lunch_.eml"),
            ("../../etc/passwd", "_.._etc_passwd.eml"),
            (" .\r\n ", "message.eml"),
            ("Grüße  aus\tKöln.", "Grüße aus Köln.eml"),
        ] {
            assert_eq!(eml_file_name(subject), name);
        }
        assert_eq!(eml_file_name(&"ü".repeat(300)).chars().count(), 84);
    }

    /// An app with the attachments dialog open, and what it has been opening.
    fn app_opening(
        attachments: Vec<MessageAttachment>,
    ) -> (App, std::rc::Rc<std::cell::RefCell<Vec<PathBuf>>>) {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = std::rc::Rc::clone(&opened);
        app.set_opener(Box::new(move |target| {
            log.borrow_mut().push(PathBuf::from(target));
            Ok(())
        }));
        app.show_loaded_message(
            1,
            MessageContent {
                attachments,
                ..Default::default()
            },
        );
        press(&mut app, KeyCode::Char('S'));
        (app, opened)
    }

    fn wait_for_attachment(app: &mut App) {
        pump_until(app, "the attachment to be written", |app| {
            app.save_attachment
                .as_ref()
                .is_some_and(|dialog| !dialog.is_busy())
        });
    }

    #[test]
    fn an_attachment_is_opened_from_a_private_copy() {
        let (mut app, opened) = app_opening(vec![attachment(
            Some("report.pdf"),
            "application/pdf",
            Some(b"%PDF"),
            None,
        )]);
        for _ in 0..2 {
            press(&mut app, KeyCode::Char('o'));
            wait_for_attachment(&mut app);
        }

        let opened = opened.borrow().clone();
        assert_eq!(opened.len(), 2);
        assert_eq!(fs::read(&opened[0]).expect("the copy"), b"%PDF");
        assert_eq!(file_name_of(&opened[0]), "report.pdf");
        assert_eq!(file_name_of(&opened[1]), "report (1).pdf");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &std::path::Path| {
                fs::metadata(path).expect("metadata").permissions().mode() & 0o777
            };
            assert_eq!(mode(&opened[0]), 0o400);
            assert_eq!(mode(opened[0].parent().expect("a folder")), 0o700);
        }

        drop(app);
        assert!(!opened[0].parent().expect("a folder").exists());
    }

    #[test]
    fn a_program_is_only_opened_after_a_yes() {
        for (name, mime_type, bytes) in [
            ("setup.exe", "application/octet-stream", &b"data"[..]),
            ("holiday.jpg", "image/jpeg", &b"\x7fELF\x02"[..]),
            ("notes", "text/x-shellscript; charset=utf-8", &b"echo"[..]),
            ("invoice.pdf.LNK. ", "application/pdf", &b"L"[..]),
        ] {
            let (mut app, opened) =
                app_opening(vec![attachment(Some(name), mime_type, Some(bytes), None)]);
            press(&mut app, KeyCode::Char('o'));
            wait_for_attachment(&mut app);
            assert!(
                app.question()
                    .is_some_and(|question| question.text.contains("is a program")),
                "{name}"
            );
            press(&mut app, KeyCode::Enter);
            assert!(opened.borrow().is_empty(), "{name}");

            press(&mut app, KeyCode::Char('o'));
            wait_for_attachment(&mut app);
            press(&mut app, KeyCode::Char('y'));
            assert_eq!(opened.borrow().len(), 1, "{name}");
        }
    }

    #[test]
    fn a_failure_to_open_an_attachment_is_reported() {
        let (mut app, _) = app_opening(vec![attachment(
            Some("report.pdf"),
            "application/pdf",
            Some(b"%PDF"),
            None,
        )]);
        app.set_opener(Box::new(|_| Err(io::Error::other("no application"))));
        press(&mut app, KeyCode::Char('o'));
        wait_for_attachment(&mut app);
        let dialog = app.save_attachment_dialog().expect("the dialog is open");
        assert_eq!(
            dialog.status(),
            Some("Cannot open report.pdf: no application")
        );
    }

    /// An app showing a message from a list with this `List-Unsubscribe`.
    fn app_reading_list_mail(backend: Arc<dyn MailBackend>, unsubscribe: &str) -> App {
        let mut app = test_app_with_backend(vec![make_message(1, MessageStatus::Read)], backend);
        app.show_loaded_message(
            1,
            MessageContent {
                headers: vec![("List-Unsubscribe".to_string(), unsubscribe.to_string())],
                ..Default::default()
            },
        );
        app
    }

    #[test]
    fn unsubscribing_by_mail_takes_a_yes() {
        let (backend, release) = GatedBackend::new(false);
        let mut app =
            app_reading_list_mail(backend.clone(), "<mailto:leave@example.com?subject=out>");
        press(&mut app, KeyCode::Char('U'));
        assert_eq!(
            app.question().map(|question| question.text).as_deref(),
            Some("Unsubscribe with an email to leave@example.com?")
        );
        press(&mut app, KeyCode::Char('n'));
        assert!(app.unsubscribing.is_none());

        press(&mut app, KeyCode::Char('U'));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.unsubscribing.is_some());
        release.send(()).expect("release the backend");
        pump_until(&mut app, "the mail to be sent", |app| {
            app.unsubscribing.is_none()
        });

        let sent = backend.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, ["leave@example.com"]);
        assert_eq!(sent[0].subject, "out");
        let info = app.message_view().and_then(|view| view.info_line.clone());
        assert_eq!(info.as_deref(), Some("Asked to be unsubscribed"));
    }

    #[test]
    fn a_failure_to_unsubscribe_is_reported() {
        let (backend, release) = GatedBackend::new(true);
        let mut app = app_reading_list_mail(backend, "<mailto:leave@example.com>");
        press(&mut app, KeyCode::Char('U'));
        press(&mut app, KeyCode::Char('y'));
        press(&mut app, KeyCode::Esc);
        release.send(()).expect("release the backend");
        pump_until(&mut app, "the mail to fail", |app| {
            app.unsubscribing.is_none()
        });
        let status = app.mailbox.status_line.clone().unwrap_or_default();
        assert!(
            status.starts_with("Failed to unsubscribe: "),
            "the list says so once the message is closed: {status}"
        );
    }

    #[test]
    fn a_page_to_unsubscribe_opens_outside() {
        let mut app =
            app_reading_list_mail(Arc::new(NoopBackend), "<https://example.com/leave?id=1>");
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = std::rc::Rc::clone(&opened);
        app.set_opener(Box::new(move |target| {
            log.borrow_mut().push(target.to_os_string());
            Ok(())
        }));
        press(&mut app, KeyCode::Char('U'));
        assert_eq!(
            app.question().map(|question| question.text).as_deref(),
            Some("Open the page to unsubscribe at example.com?")
        );
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(*opened.borrow(), ["https://example.com/leave?id=1"]);
    }

    #[test]
    fn a_message_from_no_list_cannot_be_unsubscribed_from() {
        let mut app = app_reading_list_mail(Arc::new(NoopBackend), "NO");
        press(&mut app, KeyCode::Char('U'));
        assert!(app.question().is_none());
    }

    /// The whole point of the flag: listed for saving, ignored by the marker.
    #[test]
    fn opening_a_message_with_an_inline_image_leaves_the_marker_alone() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app(vec![message.clone()]);
        assert!(!app.mailbox.messages[0].has_attachments);

        app.deliver_loaded_message(
            message,
            MessageLoadPurpose::View,
            LoadedMessage {
                content: MessageContent {
                    mailer: String::new(),
                    parts: vec![],
                    attachments: vec![inline_attachment("signature-logo.png", b"PNG")],
                    ..Default::default()
                },
                attachments: Vec::new(),
                unavailable: 0,
            },
        );

        assert!(
            !app.mailbox.messages[0].has_attachments,
            "an `@` must not appear on a newsletter just because it was opened"
        );
    }

    /// Text that Markdown would have made something else of.
    const LITERAL: &str = "Hi,\nsee below.\n\n- old line\n+ new *line*\n   indented   text\n\
                           # not a heading\n1986. was a year\n> > quoted <before>\n\tby a tab\n\n\n\
                           The end";

    fn quote(text: &str) -> String {
        text.lines()
            .map(|line| format!("> {}\n", line.replace('\t', "        ")))
            .collect()
    }

    #[test]
    fn plain_text_is_quoted_literally() {
        let content = MessageContent {
            parts: vec![MessageContentPart {
                content_type: "text/plain".to_string(),
                content: LITERAL.replace('\n', "\r\n").into_bytes(),
                superseded: false,
            }],
            ..Default::default()
        };
        let mut reply = build_reply_body(&content, "Ada", OffsetDateTime::UNIX_EPOCH, None);
        let expected = quote(LITERAL);
        let text = reply.to_text_document();
        let text = document_to_plain_text(&text, PLAIN_TEXT_ONLY_WIDTH).unwrap();
        assert!(text.ends_with(&expected), "{text}");

        // The editor is handed the body as Markdown and it comes back the same.
        let edited = format!("Hello\n{}", reply.to_markdown().unwrap());
        reply.update_from_markdown(&edited).unwrap();
        let text = reply.to_text_document();
        let text = document_to_plain_text(&text, PLAIN_TEXT_ONLY_WIDTH).unwrap();
        assert!(text.starts_with("Hello\n"), "{text}");
        assert!(text.ends_with(&expected), "{text}");
    }

    /// A draft stored as plain text keeps its quotes, and still reads what the
    /// user wrote as the Markdown it is.
    #[test]
    fn a_reopened_plain_text_draft_keeps_its_quotes_literal() {
        let stored = format!(
            "My answer, *finally*,\nin two lines.\n\n{}\nBye",
            quote(LITERAL)
        );
        let draft = Document::new().with_paragraphs(draft_paragraphs(&stored));
        let text = document_to_plain_text(&draft, PLAIN_TEXT_ONLY_WIDTH).unwrap();
        assert_eq!(
            text,
            format!(
                "My answer, finally, in two lines.\n\n{}\nBye\n",
                quote(LITERAL)
            )
        );
    }

    #[test]
    fn every_part_of_the_body_is_shown_and_quoted_in_order() {
        let part = |content_type: &str, content: &str, superseded| MessageContentPart {
            content_type: content_type.to_string(),
            content: content.as_bytes().to_vec(),
            superseded,
        };
        let content = MessageContent {
            parts: vec![
                part("text/plain", "before", false),
                part("text/plain", "not shown", true),
                part("text/html", "<p>in <b>between</b></p>", false),
                part("text/plain", "after", false),
            ],
            ..Default::default()
        };

        let sections = body_sections(&content);
        let html: Vec<_> = sections.iter().map(|s| s.document.is_some()).collect();
        assert_eq!(html, [false, true, false]);

        let quoted = build_reply_body(&content, "Ada", OffsetDateTime::UNIX_EPOCH, None);
        let text = document_to_plain_text(&quoted.to_text_document(), PLAIN_TEXT_WIDTH).unwrap();
        assert!(
            text.ends_with("> before\n> \n> in between\n> \n> after\n"),
            "{text}"
        );
    }

    #[test]
    fn forwarding_carries_the_original_attachments() {
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app_with_backend(vec![message.clone()], Arc::new(BlobBackend));

        app.message_view = Some(MessageViewState {
            message_id: message.id,
            message_index: Some(0),
            message: message.clone(),
            content: MessageContent {
                mailer: String::new(),
                parts: vec![MessageContentPart {
                    content_type: "text/plain".to_string(),
                    content: b"original body".to_vec(),
                    superseded: false,
                }],
                attachments: vec![attachment(
                    Some("invoice.pdf"),
                    "application/pdf",
                    Some(b"%PDF-1.7"),
                    None,
                )],
                ..Default::default()
            },
            body: Vec::new(),
            only_part: None,
            links: Vec::new(),
            link_targets: Vec::new(),
            selected_link: None,
            link_rows: BTreeMap::new(),
            scroll: 0,
            max_scroll: 0,
            layout: None,
            height: 0,
            rows: 0,
            position: None,
            invitation: None,
            unsubscribe: None,
            unformatted: false,
            all_headers: false,
            info_line: None,
            read_at: None,
        });

        app.open_forward().expect("forward should start loading");
        pump_until(&mut app, "compose to open", |app| app.compose.is_some());

        let compose = app.compose.as_ref().expect("compose should be open");
        assert_eq!(
            compose.attachments().len(),
            1,
            "forwarding must not drop the original attachment"
        );
        assert_eq!(compose.attachments()[0].filename, "invoice.pdf");
        assert_eq!(compose.attachments()[0].data, b"%PDF-1.7");
    }

    // -- Keeping the UI thread free -------------------------------------------

    /// Drive the event loop until `predicate` holds, then return.
    ///
    /// Panics rather than hanging when the background work never lands.
    fn pump_until(app: &mut App, what: &str, mut predicate: impl FnMut(&App) -> bool) {
        for _ in 0..400 {
            app.poll_backend_events();
            if predicate(app) {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}");
    }

    /// Backend whose calls block until the test releases them.
    ///
    /// Every method the UI must not wait on parks on `gate`, so a test can
    /// observe the state the UI is left in *while* the backend is busy.
    struct GatedBackend {
        gate: Mutex<mpsc::Receiver<()>>,
        loads: Mutex<usize>,
        sent: Mutex<Vec<OutgoingMessage>>,
        drafts: Mutex<Vec<OutgoingMessage>>,
        fail: bool,
    }

    impl GatedBackend {
        /// Returns the backend plus the handle that unblocks it.
        fn new(fail: bool) -> (Arc<Self>, mpsc::Sender<()>) {
            let (tx, rx) = mpsc::channel();
            let backend = Arc::new(Self {
                gate: Mutex::new(rx),
                loads: Mutex::new(0),
                sent: Mutex::new(Vec::new()),
                drafts: Mutex::new(Vec::new()),
                fail,
            });
            (backend, tx)
        }

        fn wait(&self) {
            let _ = self.gate.lock().unwrap().recv();
        }

        fn result(&self) -> anyhow::Result<()> {
            if self.fail {
                // Shaped like a real failure: the server's reason, wrapped in
                // what the backend was doing at the time.
                return Err(anyhow!("Invalid arguments").context("fetching message body"));
            }
            Ok(())
        }
    }

    impl MailBackend for GatedBackend {
        fn load_mailbox(
            &self,
            _mailbox: MailboxKind,
        ) -> anyhow::Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
            let (_tx, rx) = mpsc::channel();
            Ok((
                MailboxSnapshot {
                    total: 0,
                    messages: vec![],
                },
                rx,
            ))
        }

        fn load_message(&self, _message_id: MessageId) -> anyhow::Result<MessageContent> {
            *self.loads.lock().unwrap() += 1;
            self.wait();
            self.result()?;
            Ok(MessageContent {
                mailer: String::new(),
                parts: vec![MessageContentPart {
                    content_type: "text/plain".to_string(),
                    content: b"loaded body".to_vec(),
                    superseded: false,
                }],
                attachments: vec![],
                ..Default::default()
            })
        }

        fn apply_actions(
            &self,
            actions: Vec<Action>,
        ) -> anyhow::Result<mpsc::Receiver<ActionStatus>> {
            let (tx, rx) = mpsc::channel();
            for action in actions {
                let _ = tx.send(ActionStatus {
                    action,
                    result: Ok(()),
                });
            }
            Ok(rx)
        }

        fn send_message(&self, message: OutgoingMessage) -> anyhow::Result<()> {
            self.wait();
            self.result()?;
            self.sent.lock().unwrap().push(message);
            Ok(())
        }

        fn save_draft(&self, message: OutgoingMessage) -> anyhow::Result<()> {
            self.wait();
            self.result()?;
            self.drafts.lock().unwrap().push(message);
            Ok(())
        }
    }

    fn compose_with_recipient(app: &mut App) {
        let mut compose = ComposeState::default();
        compose.set_field_text(ComposeField::To, "someone@example.com");
        compose.set_field_text(ComposeField::Subject, "Hello");
        app.compose = Some(compose);
    }

    #[test]
    fn sending_does_not_block_the_ui_thread() {
        let (backend, release) = GatedBackend::new(false);
        let mut app = test_app_with_backend(vec![], backend.clone());
        compose_with_recipient(&mut app);

        // Returns while the backend is still parked inside send_message.
        app.submit_outgoing(OutgoingKind::Send).expect("submit");

        assert!(
            app.pending_outgoing().is_some(),
            "the send must be reported as in flight"
        );
        assert!(
            app.compose.is_some(),
            "compose stays open until the backend confirms"
        );
        assert_eq!(
            app.pending_outgoing().map(|(operation, _)| operation),
            Some("Sending message"),
            "the status line has to say what the wait is for"
        );
        assert!(
            app.compose_keys().is_empty(),
            "no key works while the backend has the message, so none is offered"
        );

        release.send(()).expect("release the backend");
        pump_until(&mut app, "the send to finish", |app| app.compose.is_none());

        assert_eq!(backend.sent.lock().unwrap().len(), 1);
        assert_eq!(app.mailbox.status_line.as_deref(), Some("Message sent."));
        assert!(app.pending_outgoing().is_none());
    }

    #[test]
    fn ctrl_x_sends_from_any_field() {
        let (backend, release) = GatedBackend::new(false);
        let mut app = test_app_with_backend(vec![], backend.clone());
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);

        app.open_compose();
        app.handle_key(ctrl_x).expect("ctrl+x");
        assert!(
            app.pending_outgoing().is_none(),
            "there is nobody to send to"
        );

        for focus in [
            ComposeFocus::Field(ComposeField::To),
            ComposeFocus::Body,
            ComposeFocus::Button(ComposeButton::Attach),
        ] {
            compose_with_recipient(&mut app);
            app.compose
                .as_mut()
                .expect("compose is open")
                .set_focus(focus);
            app.handle_key(ctrl_x).expect("ctrl+x");
            release.send(()).expect("release the backend");
            pump_until(&mut app, "the send to finish", |app| app.compose.is_none());
        }
        assert_eq!(backend.sent.lock().unwrap().len(), 3);
    }

    #[test]
    fn the_menu_offers_what_applies_and_does_it() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::New),
            make_message(2, MessageStatus::Read),
        ]);
        let labels = |app: &App| {
            let menu = app.action_menu().expect("the menu is open");
            menu.items()
                .iter()
                .map(|item| item.label)
                .collect::<Vec<_>>()
        };
        app.mailbox.selected = Some(0);
        press(&mut app, KeyCode::Char('.'));
        assert!(labels(&app).contains(&"Mark as read"));
        assert!(!labels(&app).contains(&"Commit everything scheduled"));

        // By its key, and what it does goes for the message.
        press(&mut app, KeyCode::Char('s'));
        assert!(app.action_menu().is_none());
        assert!(app.mailbox.messages[0].starred);

        press(&mut app, KeyCode::Char('.'));
        assert!(labels(&app).contains(&"Unstar"));
        // By going there.
        let delete = labels(&app)
            .iter()
            .position(|label| *label == "Delete")
            .expect("it can be deleted");
        for _ in 0..delete {
            press(&mut app, KeyCode::Down);
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mailbox.messages[0].status, MessageStatus::Deleted);

        app.mailbox.selected = Some(0);
        press(&mut app, KeyCode::Char('.'));
        let offered = labels(&app);
        assert!(offered.contains(&"Take back what is scheduled"));
        assert!(offered.contains(&"Commit everything scheduled"));
        assert!(!offered.contains(&"Delete"));
        press(&mut app, KeyCode::Esc);
        assert!(app.action_menu().is_none());
        assert_eq!(app.scheduled_actions.len(), 1);
    }

    #[test]
    fn messages_and_folders_are_opened_in_the_web_interface() {
        let messages = vec![make_message(7, MessageStatus::Read)];
        let mut app = test_app_with_backend(messages, Arc::new(BlobBackend));
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = std::rc::Rc::clone(&opened);
        app.set_opener(Box::new(move |target| {
            log.borrow_mut().push(target.to_string_lossy().into_owned());
            Ok(())
        }));
        let open = |app: &mut App, key| {
            press(app, KeyCode::Char(key));
            pump_until(app, "the address", |app| app.web_lookup.is_none());
            opened.borrow_mut().pop()
        };
        let message = Some("https://example.com/7".to_string());
        let folder = Some("https://example.com/".to_string());
        assert_eq!(open(&mut app, 'O'), message);
        app.show_loaded_message(7, MessageContent::default());
        assert_eq!(open(&mut app, 'O'), message);
        press(&mut app, KeyCode::Char('.'));
        assert_eq!(open(&mut app, 'O'), message);

        // Without a message, there is still the folder.
        app.message_view = None;
        app.mailbox.selected = None;
        assert_eq!(open(&mut app, 'O'), folder);
        app.current_mailbox = MailboxKind::Starred;
        assert_eq!(open(&mut app, 'O'), None);
        let status = app.mailbox.status_line.clone();
        assert_eq!(
            status.as_deref(),
            Some("This has no address in the web interface")
        );
    }

    #[test]
    fn nothing_is_opened_without_a_web_interface() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.set_opener(Box::new(|target| panic!("opened {target:?}")));
        press(&mut app, KeyCode::Char('O'));
        assert!(app.web_lookup.is_none());
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("There is no web interface known for this account")
        );
    }

    #[test]
    fn there_is_no_menu_without_a_message() {
        let mut app = test_app(vec![]);
        press(&mut app, KeyCode::Char('.'));
        assert!(app.action_menu().is_none());
    }

    #[test]
    fn a_message_started_outside_is_filled_in_and_not_sent() {
        let folder = tempfile::tempdir().expect("a folder");
        let file = folder.path().join("notes.txt");
        fs::write(&file, "notes").expect("written");
        let mut app = test_app(vec![]);
        app.compose_message(
            Mailto {
                to: vec!["ada@example.com".to_string(), "bob@example.com".to_string()],
                subject: "Hello".to_string(),
                body: "First\n\nSecond".to_string(),
                ..Mailto::default()
            },
            vec![file.to_str().expect("a path").to_string()],
        )
        .expect("a message");

        let compose = app.compose.as_ref().expect("compose is open");
        assert!(matches!(compose.focus, ComposeFocus::Body));
        let message = compose.to_outgoing().expect("a message");
        assert_eq!(message.to, ["ada@example.com", "bob@example.com"]);
        assert_eq!(message.subject, "Hello");
        assert_eq!(message.text_body.trim_end(), "First\n\nSecond");
        assert_eq!(message.attachments.len(), 1);
        assert!(app.outgoing.is_none());
    }

    #[test]
    fn a_suggested_recipient_replaces_what_was_typed() {
        let mut message = make_message(1, MessageStatus::Read);
        message.sender = "Lovelace, Ada <ada@example.com>".to_string();
        message.recipients = vec!["adam@example.com".to_string()];
        let mut app = test_app(vec![message]);
        app.open_compose();
        let to = |app: &App| {
            let compose = app.compose.as_ref().expect("compose is open");
            compose.field_data(ComposeField::To).0.to_string()
        };
        let suggested = |app: &App| {
            let compose = app.compose.as_ref().expect("compose is open");
            compose.suggestions().0.to_vec()
        };

        for ch in "x@y.z,ad".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        assert_eq!(
            suggested(&app),
            ["\"Lovelace, Ada\" <ada@example.com>", "adam@example.com"]
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert_eq!(to(&app), "x@y.z, \"Lovelace, Ada\" <ada@example.com>, ");
        assert!(suggested(&app).is_empty());

        // Whoever is in there already is not suggested again.
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(suggested(&app), ["adam@example.com"]);

        // The list goes away first, and compose only then.
        press(&mut app, KeyCode::Esc);
        assert!(suggested(&app).is_empty());
        assert!(app.question().is_none());

        // Without a choice made, Tab goes to the next field.
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Tab);
        assert!(suggested(&app).is_empty());
        assert!(to(&app).ends_with(">, ad"));
    }

    #[test]
    fn the_recipient_at_the_cursor_is_told_from_its_neighbours() {
        for (value, cursor, range) in [
            ("", 0, 0..0),
            ("abc", 1, 0..3),
            ("abc,def", 3, 0..3),
            ("abc,def", 4, 4..7),
            ("\"a, b\" <c>; d", 4, 0..10),
            ("ä,ö,ü", 3, 2..3),
        ] {
            assert_eq!(recipient_at(value, cursor), range, "{value} at {cursor}");
        }
    }

    #[test]
    fn whoever_got_a_message_is_suggested_next_time() {
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("recipients.toml");
        let (backend, release) = GatedBackend::new(false);
        let mut app = test_app_with_backend(vec![], backend);
        app.set_address_book(AddressBook::new(&path));
        compose_with_recipient(&mut app);
        let recipient = app
            .compose
            .as_ref()
            .expect("compose is open")
            .field_data(ComposeField::To)
            .0
            .to_string();
        app.submit_outgoing(OutgoingKind::Send).expect("submit");
        release.send(()).expect("release the backend");
        pump_until(&mut app, "the send to finish", |app| app.compose.is_none());

        app.open_compose();
        press(
            &mut app,
            KeyCode::Char(recipient.chars().next().expect("a letter")),
        );
        let compose = app.compose.as_ref().expect("compose is open");
        assert_eq!(compose.suggestions().0, [recipient]);
    }

    /// Windows follows every key press with a release event; acting on that as
    /// well would close the menu `g` just opened.
    #[test]
    fn key_releases_are_ignored() {
        let mut app = test_app(vec![]);
        let press = KeyEvent::from(KeyCode::Char('g'));
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('g'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );

        app.handle_key(press).expect("press");
        app.handle_key(release).expect("release");

        assert!(
            app.shortcut_menu().is_some(),
            "releasing `g` must leave the menu it opened"
        );
    }

    #[test]
    fn keys_are_ignored_while_a_send_is_in_flight() {
        let (backend, _release) = GatedBackend::new(false);
        let mut app = test_app_with_backend(vec![], backend);
        compose_with_recipient(&mut app);
        app.submit_outgoing(OutgoingKind::Send).expect("submit");

        app.handle_key(KeyEvent::from(KeyCode::Esc)).expect("esc");
        app.handle_key(KeyEvent::from(KeyCode::Char('x')))
            .expect("typing");
        app.handle_paste_text("pasted").expect("paste");

        let compose = app
            .compose
            .as_ref()
            .expect("Esc must not discard a message the backend already has");
        assert_eq!(
            compose.field_data(ComposeField::Subject).0,
            "Hello",
            "the message must not change while it is being sent"
        );
    }

    #[test]
    fn a_failed_send_keeps_the_message_in_compose() {
        let (backend, release) = GatedBackend::new(true);
        let mut app = test_app_with_backend(vec![], backend);
        compose_with_recipient(&mut app);
        app.submit_outgoing(OutgoingKind::Send).expect("submit");
        release.send(()).expect("release the backend");

        pump_until(&mut app, "the failure to surface", |app| {
            app.compose_status_line().is_some()
        });

        let compose = app.compose.as_ref().expect("compose must stay open");
        assert_eq!(
            compose.field_data(ComposeField::To).0,
            "someone@example.com",
            "a failed send must not lose the message"
        );
        assert!(
            app.compose_status_line()
                .is_some_and(|status| status.starts_with("Failed to send:")),
            "got {:?}",
            app.compose_status_line()
        );
        assert!(app.pending_outgoing().is_none(), "the operation is over");
    }

    #[test]
    fn a_failed_send_or_draft_can_be_tried_again() {
        for kind in [OutgoingKind::Send, OutgoingKind::Draft] {
            let (backend, release) = GatedBackend::new(true);
            let mut app = test_app_with_backend(vec![], backend);
            compose_with_recipient(&mut app);
            app.submit_outgoing(kind).expect("submit");
            release.send(()).expect("release the backend");
            pump_until(&mut app, "the failure", |app| app.question().is_some());
            let text = app.question().map(|question| question.text).unwrap();
            assert!(text.ends_with("Invalid arguments"), "{text}");

            // Whatever was typed before the failure was seen is no answer.
            press(&mut app, KeyCode::Char('y'));
            press(&mut app, KeyCode::Enter);
            assert!(app.question().is_some());

            press(&mut app, KeyCode::Char('r'));
            assert_eq!(app.outgoing.as_ref().map(|op| op.kind), Some(kind));
            assert!(app.question().is_none());
            release.send(()).expect("release the backend");
            pump_until(&mut app, "the next one", |app| app.question().is_some());

            press(&mut app, KeyCode::Esc);
            assert!(app.question().is_none());
            assert!(app.outgoing.is_none());
            assert!(app.compose.is_some());
            let status = app.compose_status_line().unwrap_or_default();
            assert!(status.starts_with("Failed to"), "{status}");
        }
    }

    #[test]
    fn saving_a_draft_runs_in_the_background() {
        let (backend, release) = GatedBackend::new(false);
        let mut app = test_app_with_backend(vec![], backend.clone());
        compose_with_recipient(&mut app);

        app.submit_outgoing(OutgoingKind::Draft).expect("submit");
        assert!(app.pending_outgoing().is_some());

        release.send(()).expect("release the backend");
        pump_until(&mut app, "the draft to be stored", |app| {
            app.compose.is_none()
        });

        assert_eq!(backend.drafts.lock().unwrap().len(), 1);
        assert_eq!(app.mailbox.status_line.as_deref(), Some("Draft saved."));
    }

    #[test]
    fn opening_a_message_loads_it_in_the_background() {
        let (backend, release) = GatedBackend::new(false);
        let message = make_message(1, MessageStatus::New);
        let mut app = test_app_with_backend(vec![message], backend);

        app.handle_key(KeyEvent::from(KeyCode::Enter))
            .expect("enter");

        assert!(
            app.message_view.is_none(),
            "the viewer must not open before the body arrives"
        );
        let (label, _) = app
            .pending_message_load()
            .expect("the load must be reported as in flight");
        assert!(label.contains("Subject 1"), "got {label:?}");

        release.send(()).expect("release the backend");
        pump_until(&mut app, "the body to arrive", |app| {
            app.message_view.is_some()
        });

        let view = app.message_view.as_ref().expect("viewer open");
        assert_eq!(view.message_id, 1);
        assert!(app.pending_message_load().is_none());
    }

    #[test]
    fn repeating_the_open_key_does_not_start_a_second_load() {
        let (backend, release) = GatedBackend::new(false);
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app_with_backend(vec![message], backend.clone());

        app.handle_key(KeyEvent::from(KeyCode::Enter))
            .expect("enter");
        // Wait for the worker to reach the backend, so a second fetch would show up.
        for _ in 0..400 {
            if *backend.loads.lock().unwrap() > 0 {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }

        app.handle_key(KeyEvent::from(KeyCode::Enter))
            .expect("enter again");
        thread::sleep(std::time::Duration::from_millis(50));

        assert_eq!(
            *backend.loads.lock().unwrap(),
            1,
            "a second keypress must not fetch the same body twice"
        );

        release.send(()).expect("release the backend");
        pump_until(&mut app, "the body to arrive", |app| {
            app.message_view.is_some()
        });
    }

    #[test]
    fn a_failed_load_reports_instead_of_aborting() {
        let (backend, release) = GatedBackend::new(true);
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app_with_backend(vec![message], backend);

        app.handle_key(KeyEvent::from(KeyCode::Enter))
            .expect("enter");
        release.send(()).expect("release the backend");

        pump_until(&mut app, "the failure to surface", |app| {
            app.mailbox.status_line.is_some()
        });

        assert!(
            app.mailbox
                .status_line
                .as_deref()
                .is_some_and(|status| status
                    == "Failed to load message: fetching message body: Invalid arguments"),
            "the server's reason has to come through, got {:?}",
            app.mailbox.status_line
        );
        assert!(app.message_view.is_none());
    }

    #[test]
    fn forwarding_downloads_blobs_off_the_ui_thread() {
        let (backend, release) = GatedBackend::new(false);
        let message = make_message(1, MessageStatus::Read);
        let mut app = test_app_with_backend(vec![message], backend);

        app.open_forward().expect("forward should start loading");

        assert!(
            app.compose.is_none(),
            "compose must wait for the attachments instead of freezing the UI"
        );
        assert!(app.pending_message_load().is_some());

        release.send(()).expect("release the backend");
        pump_until(&mut app, "compose to open", |app| app.compose.is_some());
    }

    /// Backend whose mailbox load parks until the test releases it.
    ///
    /// Stands in for the real cost of connecting and authenticating, which is
    /// what startup used to wait for one account at a time.
    struct SlowLoadBackend {
        gate: Mutex<mpsc::Receiver<()>>,
        started: Arc<std::sync::atomic::AtomicUsize>,
        fail: bool,
    }

    impl SlowLoadBackend {
        fn new(fail: bool) -> (Arc<Self>, mpsc::Sender<()>) {
            let (tx, rx) = mpsc::channel();
            let backend = Arc::new(Self {
                gate: Mutex::new(rx),
                started: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                fail,
            });
            (backend, tx)
        }

        /// How many loads have entered the backend, released or not.
        fn started(&self) -> usize {
            self.started.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl MailBackend for SlowLoadBackend {
        fn load_mailbox(
            &self,
            _mailbox: MailboxKind,
        ) -> anyhow::Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
            self.started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = self.gate.lock().unwrap().recv();
            if self.fail {
                anyhow::bail!("could not reach the server");
            }
            let (_tx, rx) = mpsc::channel();
            Ok((
                MailboxSnapshot {
                    total: 1,
                    messages: vec![make_message(1, MessageStatus::New)],
                },
                rx,
            ))
        }

        fn load_message(&self, _message_id: MessageId) -> anyhow::Result<MessageContent> {
            unimplemented!()
        }

        fn apply_actions(
            &self,
            _actions: Vec<Action>,
        ) -> anyhow::Result<mpsc::Receiver<ActionStatus>> {
            let (_tx, rx) = mpsc::channel();
            Ok(rx)
        }

        fn send_message(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }

        fn save_draft(&self, _message: OutgoingMessage) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Spin until `predicate` holds, without pumping the app.
    fn spin_until(what: &str, mut predicate: impl FnMut() -> bool) {
        for _ in 0..400 {
            if predicate() {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn startup_does_not_wait_for_the_accounts_to_connect() {
        let (backend, release) = SlowLoadBackend::new(false);
        // Returns while the backend is still parked inside load_mailbox: the
        // terminal can be set up and a first frame drawn before any account is
        // reachable.
        let app = App::new(vec![AccountDescriptor::new("Work", backend.clone())]).expect("app");

        let (name, mailbox, state) = app
            .loading_overlay()
            .expect("an account that has not connected yet must explain itself");
        assert_eq!(name, "Work");
        assert_eq!(mailbox, MailboxKind::Inbox);
        assert_eq!(state.phase, LoadPhase::Connecting);

        release.send(()).expect("release the backend");
    }

    #[test]
    fn every_account_connects_at_once() {
        let (first, release_first) = SlowLoadBackend::new(false);
        let (second, release_second) = SlowLoadBackend::new(false);

        let app = App::new(vec![
            AccountDescriptor::new("First", first.clone()),
            AccountDescriptor::new("Second", second.clone()),
        ])
        .expect("app");

        // Both are inside load_mailbox while neither has been released, so the
        // second account did not have to wait out the first.
        spin_until("both accounts to start loading", || {
            first.started() == 1 && second.started() == 1
        });
        assert!(app.loading_overlay().is_some());

        release_first.send(()).expect("release first");
        release_second.send(()).expect("release second");
    }

    #[test]
    fn the_overlay_gives_way_to_the_first_messages() {
        let (backend, release) = SlowLoadBackend::new(false);
        let mut app = App::new(vec![AccountDescriptor::new("Work", backend.clone())]).expect("app");

        release.send(()).expect("release the backend");
        pump_until(&mut app, "the inbox to arrive", |app| {
            app.loading_overlay().is_none()
        });

        // The overlay lifts on the first batch of messages rather than on the
        // end of the load, so the list is readable while the rest arrives.
        assert!(
            app.mailbox.messages.iter().any(|msg| !msg.is_placeholder()),
            "the overlay may only go once there is something to read"
        );

        pump_until(&mut app, "the load to finish", |app| app.loaded);
        assert!(
            app.loading.is_none(),
            "a finished load leaves nothing behind"
        );
    }

    #[test]
    fn a_background_account_finishes_without_being_looked_at() {
        let (visible, release_visible) = SlowLoadBackend::new(false);
        let (background, release_background) = SlowLoadBackend::new(false);

        let mut app = App::new(vec![
            AccountDescriptor::new("Visible", visible.clone()),
            AccountDescriptor::new("Background", background.clone()),
        ])
        .expect("app");

        release_visible.send(()).expect("release visible");
        release_background.send(()).expect("release background");

        // The second account is never selected, so only a poll that covers every
        // account will ever complete it.
        pump_until(&mut app, "the background account to load", |app| {
            app.accounts[1].loaded
        });
        assert!(
            app.accounts[1]
                .mailbox
                .messages
                .iter()
                .any(|msg| !msg.is_placeholder()),
            "switching to it later must land on a ready mailbox"
        );
    }

    #[test]
    fn switching_to_an_account_that_is_still_loading_explains_the_wait() {
        let (ready, release_ready) = SlowLoadBackend::new(false);
        let (slow, release_slow) = SlowLoadBackend::new(false);

        let mut app = App::new(vec![
            AccountDescriptor::new("Ready", ready.clone()),
            AccountDescriptor::new("Slow", slow.clone()),
        ])
        .expect("app");

        release_ready.send(()).expect("release ready");
        pump_until(&mut app, "the first account to load", |app| {
            app.loading_overlay().is_none()
        });

        app.switch_account(1).expect("switch");

        let (name, _, state) = app
            .loading_overlay()
            .expect("landing on an account that is still connecting must say so");
        assert_eq!(name, "Slow");
        assert_eq!(state.phase, LoadPhase::Connecting);

        release_slow.send(()).expect("release slow");
        pump_until(&mut app, "the second account to load", |app| {
            app.loading_overlay().is_none()
        });
    }

    #[test]
    fn switching_mailbox_explains_the_wait_until_messages_arrive() {
        let (backend, release) = SlowLoadBackend::new(false);
        let mut app = App::new(vec![AccountDescriptor::new("Work", backend.clone())]).expect("app");

        release.send(()).expect("release the inbox load");
        pump_until(&mut app, "the inbox to arrive", |app| {
            app.loading_overlay().is_none()
        });

        // The backend gates every load, so this one parks the same way.
        app.switch_mailbox(MailboxKind::Archive).expect("switch");

        let (_, mailbox, state) = app
            .loading_overlay()
            .expect("an empty list mid-switch must explain itself");
        assert_eq!(mailbox, MailboxKind::Archive);
        // Not `Connecting`: the session from the inbox load is still up, and
        // claiming otherwise reads as though every folder switch reconnected.
        assert_eq!(state.phase, LoadPhase::Opening);

        release.send(()).expect("release the archive load");
        pump_until(&mut app, "the archive to arrive", |app| {
            app.loading_overlay().is_none()
        });
    }

    #[test]
    fn a_failed_load_says_why_where_there_is_room_to_read_it() {
        let (backend, release) = SlowLoadBackend::new(true);
        let mut app = App::new(vec![AccountDescriptor::new("Work", backend.clone())]).expect("app");

        release.send(()).expect("release the backend");
        pump_until(&mut app, "the load to fail", |app| {
            matches!(
                app.loading_overlay().map(|(_, _, state)| &state.phase),
                Some(LoadPhase::Failed(_))
            )
        });

        let (_, _, state) = app
            .loading_overlay()
            .expect("the reason must stay on screen");
        let LoadPhase::Failed(reason) = &state.phase else {
            panic!("expected a failure phase");
        };
        assert!(
            reason.contains("could not reach the server"),
            "the overlay has to carry the backend's reason, got {reason:?}"
        );
        assert!(!app.loaded, "a failed load must not count as loaded");
    }

    #[test]
    fn choosing_the_open_mailbox_again_retries_a_failed_load() {
        let (backend, release) = SlowLoadBackend::new(true);
        let mut app = App::new(vec![AccountDescriptor::new("Work", backend.clone())]).expect("app");
        for attempt in 1..=3 {
            release.send(()).expect("release the backend");
            pump_until(&mut app, "the load to fail", |app| {
                app.mailbox_loader.is_none() && app.mailbox_load_failed()
            });
            assert_eq!(backend.started(), attempt);
            if attempt == 1 {
                press(&mut app, KeyCode::Char('g'));
                press(&mut app, KeyCode::Char('i'));
            } else {
                press(&mut app, KeyCode::F(5));
            }
            assert!(!app.mailbox_load_failed(), "trying again");
        }
    }

    /// Refreshing stays on the message it was on, and asks about actions that
    /// are still waiting the way leaving the mailbox does.
    #[test]
    fn refreshing_keeps_the_place_and_asks_about_scheduled_actions() {
        let mut app = App::new(vec![AccountDescriptor::new(
            "Personal",
            Arc::new(crate::test_harness::FixtureBackend::new()),
        )])
        .expect("app");
        let loaded = |app: &App| app.mailbox_loader.is_none();
        pump_until(&mut app, "the inbox to load", loaded);

        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        let selected = app.selected_message_id();
        let generation = app.mailbox_generation;
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .unwrap();
        assert!(app.compose.is_none(), "that was not the reply key");
        assert_eq!(app.mailbox_generation, generation + 1);
        pump_until(&mut app, "the inbox to load again", loaded);
        assert_eq!(app.selected_message_id(), selected);

        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('i'));
        assert_eq!(app.mailbox_generation, generation + 1, "nothing to retry");

        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::F(5));
        assert_eq!(app.mailbox_generation, generation + 1, "asks first");
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.mailbox_generation, generation + 2);
        assert!(app.scheduled_actions.is_empty());
    }

    // -- Asking before throwing work away ---------------------------------------

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::from(code)).unwrap();
    }

    fn ctrl_q(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL))
            .unwrap();
    }

    #[test]
    fn esc_asks_before_discarding_a_message() {
        let mut app = test_app(vec![]);
        app.open_compose();
        app.compose
            .as_mut()
            .unwrap()
            .set_field_text(ComposeField::To, "ada@example.com");

        press(&mut app, KeyCode::Esc);
        assert!(app.compose.is_some(), "one key must not lose the message");
        assert_eq!(
            app.question().map(|question| question.text).as_deref(),
            Some("Discard this message?")
        );

        press(&mut app, KeyCode::Char('n'));
        assert!(app.compose.is_some());
        assert_eq!(app.question(), None);

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('y'));
        assert!(app.compose.is_none());
    }

    #[test]
    fn a_blank_message_closes_without_asking() {
        let mut app = test_app(vec![]);
        app.open_compose();

        press(&mut app, KeyCode::Esc);

        assert!(app.compose.is_none());
        assert_eq!(app.question(), None);
    }

    #[test]
    fn quitting_asks_while_a_message_is_being_sent() {
        let mut app = test_app(vec![]);
        app.open_compose();
        let (_sender, receiver) = mpsc::channel();
        app.outgoing = Some(OutgoingOperation {
            kind: OutgoingKind::Send,
            draft_id: None,
            when_sent: None,
            receiver,
            started: Instant::now(),
        });

        ctrl_q(&mut app);
        assert!(!app.should_quit());
        assert_eq!(
            app.question().map(|question| question.text).as_deref(),
            Some("The message is still being sent. Quit anyway?")
        );

        press(&mut app, KeyCode::Char('y'));
        assert!(app.should_quit());
    }

    #[test]
    fn quitting_asks_before_dropping_scheduled_actions() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        press(&mut app, KeyCode::Char('d'));

        ctrl_q(&mut app);
        assert!(!app.should_quit());
        assert_eq!(
            app.question().map(|question| question.text).as_deref(),
            Some("Quit without applying 1 scheduled action(s)?")
        );

        // Anything but `y` backs out, and is not taken as a command as well.
        press(&mut app, KeyCode::Char('$'));
        assert!(!app.should_quit());
        assert_eq!(app.scheduled_actions.len(), 1);
    }

    #[test]
    fn quitting_with_nothing_to_lose_does_not_ask() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);

        ctrl_q(&mut app);

        assert!(app.should_quit());
    }

    /// The main loop polls the backend right before each frame.  Anything
    /// arriving after that waits for the next frame, rather than changing what
    /// the key the user is pressing applies to.
    #[test]
    fn a_key_acts_on_the_list_as_it_was_drawn() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![
                make_message(1, MessageStatus::Read),
                make_message(2, MessageStatus::Read),
            ],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        let events = subscribe(&mut app);
        events.send(BackendEvent::MessageDeleted(1)).unwrap();

        app.handle_key(KeyEvent::from(KeyCode::Char('s'))).unwrap();

        let starred: Vec<MessageId> = backend
            .pending
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(actions, _)| actions.iter().map(|action| action.message_id))
            .collect();
        assert_eq!(
            starred,
            vec![1],
            "the star belongs to the message on screen"
        );

        // The removal is still applied, just on the next poll.
        app.poll_backend_events();
        assert_eq!(app.mailbox.messages.len(), 1);
    }

    // -- The viewer acts on the message it shows -------------------------------

    /// The ids of the actions handed to the backend, in submission order.
    fn submitted_ids(backend: &DeferredBackend) -> Vec<MessageId> {
        backend
            .pending
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(actions, _)| actions.iter().map(|action| action.message_id))
            .collect()
    }

    /// `j`/`k` move the list selection before the next body has arrived, so
    /// for that long the viewer shows one message and the list another.  A key
    /// pressed in the viewer belongs to the one on screen.
    #[test]
    fn keys_in_the_viewer_act_on_the_message_it_shows() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![
                make_message(1, MessageStatus::Read),
                make_message(2, MessageStatus::Read),
            ],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        app.show_loaded_message(1, MessageContent::default());
        app.mailbox.selected = Some(1);

        app.handle_key(KeyEvent::from(KeyCode::Char('s'))).unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Char('+'))).unwrap();

        assert!(app.mailbox.messages[0].starred && app.mailbox.messages[0].important);
        assert!(!app.mailbox.messages[1].starred && !app.mailbox.messages[1].important);
        assert_eq!(submitted_ids(&backend), vec![1, 1]);
    }

    #[test]
    fn replying_from_the_viewer_answers_the_message_it_shows() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
        ]);
        app.show_loaded_message(1, MessageContent::default());
        app.mailbox.selected = Some(1);

        app.handle_key(KeyEvent::from(KeyCode::Char('r'))).unwrap();

        let compose = app.compose.as_ref().expect("the reply opens compose");
        assert_eq!(compose.field_data(ComposeField::To).0, "sender-1");
    }

    /// A message Ada sent to a list, Bob and the account.
    fn list_message() -> (Message, MessageContent) {
        let message = Message {
            sender: "Ada".to_string(),
            recipients: vec!["Dev list".to_string()],
            ..make_message(1, MessageStatus::Read)
        };
        let content = MessageContent {
            from: vec!["Ada <ada@example.com>".to_string()],
            to: vec!["Dev list <dev@lists.example.org>".to_string()],
            cc: vec!["\"Doe, Bob\" <bob@example.com>".to_string(), ME.to_string()],
            ..MessageContent::default()
        };
        (message, content)
    }

    fn addressing(content: &MessageContent, reply_all: bool) -> (Vec<String>, Vec<String>) {
        let (message, _) = list_message();
        let kind = if reply_all {
            ReplyKind::All
        } else {
            ReplyKind::Author
        };
        let addressing = reply_addressing(&message, content, &[ME.to_string()], kind);
        (addressing.to, addressing.cc)
    }

    #[test]
    fn a_reply_goes_to_the_sender_by_its_address() {
        let (_, content) = list_message();
        let (to, cc) = addressing(&content, false);
        assert_eq!(to, ["Ada <ada@example.com>"]);
        assert!(cc.is_empty());
    }

    #[test]
    fn a_reply_all_copies_to_and_cc_but_not_the_account_itself() {
        let (_, content) = list_message();
        let (to, cc) = addressing(&content, true);
        assert_eq!(to, ["Ada <ada@example.com>"]);
        assert_eq!(
            cc,
            [
                "Dev list <dev@lists.example.org>",
                "\"Doe, Bob\" <bob@example.com>"
            ]
        );
    }

    #[test]
    fn the_account_is_recognised_whatever_name_and_case_it_comes_with() {
        let (_, mut content) = list_message();
        content.cc = vec!["ME@Example.com".to_string()];
        let (_, cc) = addressing(&content, true);
        assert_eq!(cc, ["Dev list <dev@lists.example.org>"]);
    }

    #[test]
    fn a_reply_goes_to_reply_to_rather_than_the_sender() {
        let (_, mut content) = list_message();
        content.reply_to = vec!["Dev list <dev@lists.example.org>".to_string()];
        let (to, cc) = addressing(&content, false);
        assert_eq!(to, ["Dev list <dev@lists.example.org>"]);
        assert!(cc.is_empty());
    }

    #[test]
    fn a_reply_all_puts_reply_to_in_place_of_the_sender_and_out_of_the_cc() {
        let (_, mut content) = list_message();
        content.reply_to = vec!["dev@lists.example.org".to_string()];
        let (to, cc) = addressing(&content, true);
        assert_eq!(to, ["dev@lists.example.org"]);
        assert_eq!(cc, ["\"Doe, Bob\" <bob@example.com>"]);
    }

    #[test]
    fn a_reply_all_goes_to_mail_followup_to_alone() {
        let (_, mut content) = list_message();
        content.reply_to = vec!["ada@example.com".to_string()];
        content.mail_followup_to = vec!["dev@lists.example.org".to_string(), ME.to_string()];
        let (to, cc) = addressing(&content, true);
        assert_eq!(to, ["dev@lists.example.org"]);
        assert!(cc.is_empty());
    }

    #[test]
    fn a_plain_reply_ignores_mail_followup_to() {
        let (_, mut content) = list_message();
        content.mail_followup_to = vec!["dev@lists.example.org".to_string()];
        let (to, _) = addressing(&content, false);
        assert_eq!(to, ["Ada <ada@example.com>"]);
    }

    #[test]
    fn answering_ones_own_mail_follows_up_to_its_recipients() {
        let content = MessageContent {
            from: vec![ME.to_string()],
            to: vec!["ada@example.com".to_string()],
            cc: vec!["bob@example.com".to_string()],
            ..MessageContent::default()
        };
        assert_eq!(
            addressing(&content, false),
            (vec!["ada@example.com".to_string()], vec![])
        );
        assert_eq!(
            addressing(&content, true),
            (
                vec!["ada@example.com".to_string()],
                vec!["bob@example.com".to_string()]
            )
        );
    }

    #[test]
    fn without_addresses_in_the_content_the_list_entry_stands_in() {
        let (message, _) = list_message();
        let addressing =
            reply_addressing(&message, &MessageContent::default(), &[], ReplyKind::All);
        assert_eq!(addressing.to, ["Ada"]);
        assert_eq!(addressing.cc, ["Dev list"]);
    }

    #[test]
    fn a_plain_reply_to_a_list_message_says_it_leaves_the_list_out() {
        let (message, mut content) = list_message();
        content.list_post = Some("dev@lists.example.org".to_string());

        let private = reply_addressing(&message, &content, &[], ReplyKind::Author);
        assert_eq!(
            private.private_to_list.as_deref(),
            Some("dev@lists.example.org")
        );

        let reply_all = reply_addressing(&message, &content, &[], ReplyKind::All);
        assert_eq!(reply_all.private_to_list, None);

        content.reply_to = vec!["Dev list <DEV@lists.example.org>".to_string()];
        let to_the_list = reply_addressing(&message, &content, &[], ReplyKind::Author);
        assert_eq!(to_the_list.private_to_list, None);
    }

    #[test]
    fn a_reply_to_the_list_goes_to_its_posting_address_alone() {
        let (message, mut content) = list_message();
        content.list_post = Some("dev@lists.example.org".to_string());
        content.reply_to = vec!["ada@example.com".to_string()];

        let list = reply_addressing(&message, &content, &[], ReplyKind::List);
        assert_eq!(list.to, ["dev@lists.example.org"]);
        assert!(list.cc.is_empty());
        assert_eq!(list.private_to_list, None);

        // Without a list to go to, it is a plain reply.
        content.list_post = None;
        let plain = reply_addressing(&message, &content, &[], ReplyKind::List);
        assert_eq!(plain.to, ["ada@example.com"]);
    }

    #[test]
    fn reply_all_from_the_app_leaves_the_backends_own_address_out() {
        let (message, mut content) = list_message();
        content.list_post = Some("dev@lists.example.org".to_string());
        let mut app = test_app(vec![message]);
        app.show_loaded_message(1, content);
        app.mailbox.selected = Some(0);

        app.handle_key(KeyEvent::from(KeyCode::Char('a'))).unwrap();

        let compose = app.compose.as_ref().expect("the reply opens compose");
        assert_eq!(
            compose.field_data(ComposeField::To).0,
            "Ada <ada@example.com>"
        );
        assert_eq!(
            compose.field_data(ComposeField::Cc).0,
            "Dev list <dev@lists.example.org>, \"Doe, Bob\" <bob@example.com>"
        );
    }

    /// An app replying to `content` with `key`.
    fn replying(content: MessageContent, key: char) -> App {
        let (message, _) = list_message();
        let mut app = test_app(vec![message]);
        app.show_loaded_message(1, content);
        app.mailbox.selected = Some(0);
        app.handle_key(KeyEvent::from(KeyCode::Char(key))).unwrap();
        assert!(app.compose.is_some(), "the reply opens compose");
        app
    }

    fn switch_reply_type(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .unwrap();
    }

    fn to_and_cc(app: &App) -> (String, String) {
        let compose = app.compose.as_ref().expect("compose is open");
        (
            compose.field_data(ComposeField::To).0.to_string(),
            compose.field_data(ComposeField::Cc).0.to_string(),
        )
    }

    #[test]
    fn a_plain_reply_from_the_app_says_when_it_leaves_the_list_out() {
        let (_, mut content) = list_message();
        content.list_post = Some("dev@lists.example.org".to_string());
        let app = replying(content, 'r');

        assert_eq!(app.compose_title(), "Reply");
        assert_eq!(
            app.compose_status_line(),
            Some("To the author only, not to dev@lists.example.org. ^R switches.")
        );
    }

    #[test]
    fn ctrl_r_cycles_through_the_reply_types() {
        let (_, mut content) = list_message();
        content.list_post = Some("dev@lists.example.org".to_string());
        let mut app = replying(content, 'r');
        assert_eq!(
            to_and_cc(&app),
            ("Ada <ada@example.com>".to_string(), String::new())
        );

        switch_reply_type(&mut app);
        assert_eq!(app.compose_title(), "Reply All");
        assert_eq!(
            to_and_cc(&app),
            (
                "Ada <ada@example.com>".to_string(),
                "Dev list <dev@lists.example.org>, \"Doe, Bob\" <bob@example.com>".to_string()
            )
        );
        assert_eq!(app.compose_status_line(), None);
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Reply all to 'Subject 1'.")
        );

        switch_reply_type(&mut app);
        assert_eq!(app.compose_title(), "Reply to List");
        assert_eq!(
            to_and_cc(&app),
            ("dev@lists.example.org".to_string(), String::new())
        );

        switch_reply_type(&mut app);
        assert_eq!(app.compose_title(), "Reply");
        assert_eq!(
            to_and_cc(&app),
            ("Ada <ada@example.com>".to_string(), String::new())
        );
    }

    #[test]
    fn without_a_list_ctrl_r_switches_between_reply_and_reply_all() {
        let (_, content) = list_message();
        let mut app = replying(content, 'a');
        assert_eq!(app.compose_title(), "Reply All");

        switch_reply_type(&mut app);
        assert_eq!(app.compose_title(), "Reply");
        switch_reply_type(&mut app);
        assert_eq!(app.compose_title(), "Reply All");
    }

    #[test]
    fn plain_text_lists_name_addresses_and_whole_domains() {
        let lists = PlainTextLists::parse(&[
            "Dev@Lists.Example.org",
            "@vger.kernel.org",
            "*@lists.debian.org",
        ])
        .expect("the entries parse");
        let matching = |recipient: &str| lists.first_match([recipient]);

        assert_eq!(
            matching("Dev list <dev@lists.example.org>").as_deref(),
            Some("dev@lists.example.org")
        );
        assert_eq!(
            matching("linux-kernel@VGER.kernel.org").as_deref(),
            Some("linux-kernel@vger.kernel.org")
        );
        assert!(matching("debian-devel@lists.debian.org").is_some());
        assert!(matching("ops@lists.example.org").is_none());
        // A domain is matched whole, not as the end of a longer one.
        assert!(matching("someone@notvger.kernel.org").is_none());

        for entry in ["dev", "dev@", "@", "a@b@c"] {
            assert!(
                PlainTextLists::parse(&[entry]).is_err(),
                "{entry:?} should be refused"
            );
        }
    }

    fn switch_format(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
            .unwrap();
    }

    fn sends_html(app: &App) -> bool {
        app.compose
            .as_ref()
            .expect("compose is open")
            .to_outgoing()
            .expect("the message serialises")
            .html_body
            .is_some()
    }

    #[test]
    fn ctrl_t_sends_the_plain_text_alone() {
        let (_, content) = list_message();
        let mut app = replying(content, 'r');
        assert!(sends_html(&app));
        assert_eq!(app.compose_title(), "Reply");

        switch_format(&mut app);
        assert!(!sends_html(&app));
        assert_eq!(app.compose_title(), "Reply (Plain Text)");
        assert_eq!(app.compose_status_line(), Some("Sending plain text only."));
        assert!(app.compose_keys().contains(&("^T", "HTML")));

        switch_format(&mut app);
        assert!(sends_html(&app));
        assert_eq!(app.compose_title(), "Reply");
        assert!(app.compose_keys().contains(&("^T", "Plain")));
    }

    #[test]
    fn plain_text_alone_is_wrapped_at_72_columns() {
        let longest_line = |app: &App| {
            app.compose
                .as_ref()
                .unwrap()
                .to_outgoing()
                .unwrap()
                .text_body
                .lines()
                .map(|line| line.chars().count())
                .max()
                .unwrap_or(0)
        };
        let mut paragraph = Paragraph::new_text();
        paragraph.content_mut().push(Span::new_text(
            "The patch looks good to me, but the second hunk changes the \
             locking order, and I would like to see a test that takes both \
             locks at once before this goes in."
                .repeat(3),
        ));
        let (_, content) = list_message();
        let mut app = replying(content, 'r');
        app.compose
            .as_mut()
            .unwrap()
            .set_body(Body::new(Document::new().with_paragraphs(vec![paragraph])));

        let with_html = longest_line(&app);
        assert!(with_html > 72 && with_html <= 80, "{with_html}");

        switch_format(&mut app);
        let alone = longest_line(&app);
        assert!(alone > 60 && alone <= 72, "{alone}");
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(
            compose.body_plain(),
            Some(compose.to_outgoing().unwrap().text_body.as_str())
        );
    }

    #[test]
    fn mail_to_a_configured_list_is_plain_text_unless_switched_back() {
        let (message, mut content) = list_message();
        content.list_post = Some("dev@lists.example.org".to_string());
        let mut app = test_app(vec![message]);
        app.set_plain_text_lists(PlainTextLists::parse(&["dev@lists.example.org"]).unwrap());
        app.show_loaded_message(1, content);
        app.mailbox.selected = Some(0);
        app.handle_key(KeyEvent::from(KeyCode::Char('r'))).unwrap();

        // To the author alone, the list's preference does not come into it.
        assert!(sends_html(&app));
        assert_eq!(app.compose_format_note(), None);

        // Reply-all copies the list, and with it goes the HTML.
        switch_reply_type(&mut app);
        assert!(!sends_html(&app));
        assert_eq!(app.compose_title(), "Reply All (Plain Text)");
        assert_eq!(
            app.compose_format_note().as_deref(),
            Some("Plain text only, for dev@lists.example.org. ^T adds HTML.")
        );

        // The user's say holds, wherever the reply goes next.
        switch_format(&mut app);
        assert!(sends_html(&app));
        assert_eq!(app.compose_format_note(), None);
        switch_reply_type(&mut app);
        assert_eq!(app.compose_title(), "Reply to List");
        assert!(sends_html(&app));
    }

    #[test]
    fn a_new_message_turns_plain_text_once_a_list_is_typed_in() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.set_plain_text_lists(PlainTextLists::parse(&["@lists.example.org"]).unwrap());
        app.handle_key(KeyEvent::from(KeyCode::Char('c'))).unwrap();
        assert!(sends_html(&app));

        let compose = app.compose.as_mut().unwrap();
        compose.set_field_text(ComposeField::Bcc, "dev@lists.example.org");
        assert!(!sends_html(&app));
    }

    #[test]
    fn a_reopened_draft_keeps_the_format_it_was_saved_in() {
        let lists = PlainTextLists::parse(&["dev@lists.example.org"]).unwrap();
        let draft = |to: &str, had_html: bool| {
            let mut compose = ComposeState {
                plain_text_lists: lists.clone(),
                ..ComposeState::default()
            };
            compose.set_field_text(ComposeField::To, to);
            compose.keep_draft_format(had_html);
            compose
        };

        assert!(!draft("ada@example.com", true).is_plain_text());
        assert!(draft("ada@example.com", false).is_plain_text());
        assert!(draft("dev@lists.example.org", false).is_plain_text());
        // Switched to HTML for the list before it was saved.
        assert!(!draft("dev@lists.example.org", true).is_plain_text());

        // A draft that followed the list still does: dropping the list brings
        // the HTML back.
        let mut followed = draft("dev@lists.example.org", false);
        followed.set_field_text(ComposeField::To, "ada@example.com");
        assert!(!followed.is_plain_text());
    }

    /// A draft saved as plain text alone comes back from its text: the quote
    /// in a reply has to still be a quote, and not grow a level, each time.
    #[test]
    fn a_plain_text_reply_reads_back_as_the_same_text() {
        let (message, _) = list_message();
        let original = html_content("<p>Shall we meet on Thursday?</p>");
        let reply = build_reply_body(&original, &message.sender, message.sent, None);
        let text =
            document_to_plain_text(&reply.to_text_document(), PLAIN_TEXT_ONLY_WIDTH).unwrap();
        assert!(text.contains("> Shall we meet on Thursday?"), "{text}");

        // Markdown has no blank paragraph, so the empty line left to write in
        // above the quote is all that does not come back.
        let reread = Document::new().with_paragraphs(draft_paragraphs(&text));
        assert_eq!(
            document_to_plain_text(&reread, PLAIN_TEXT_ONLY_WIDTH).unwrap(),
            text.trim_start_matches('\n')
        );
    }

    fn html_content(page: &str) -> MessageContent {
        MessageContent {
            parts: vec![MessageContentPart {
                content_type: "text/html; charset=utf-8".to_string(),
                content: page.as_bytes().to_vec(),
                superseded: false,
            }],
            ..Default::default()
        }
    }

    /// The markers Elma finds the signature and the quote by are for the draft;
    /// nobody else gets to see them.
    #[test]
    fn a_reply_keeps_signature_and_quote_as_html_and_so_does_its_draft() {
        let (message, _) = list_message();
        let mut app = test_app(vec![message.clone()]);
        app.current_account_mut().signature = Signature::from_html("<b class=me>Rob</b>");
        let original = html_content("<p class=\"a\">Shall <u class=b>we</u> meet?</p>");
        app.show_reply_compose(&message, &original, ReplyKind::Author);

        let compose = app.compose.as_mut().unwrap();
        let text = compose.text_to_edit(EditorFormat::Markdown).unwrap();
        compose
            .update_body(&format!("Yes.\n{text}"), EditorFormat::Markdown)
            .unwrap();
        let sent = compose.to_outgoing().unwrap();
        let html = sent.html_body.unwrap();
        assert!(html.starts_with("<p>Yes.</p>"), "{html}");
        assert!(html.contains("<b class=me>Rob</b>"), "{html}");
        assert!(html.contains("<p class=\"a\">Shall <u class=b>we</u> meet?</p>"));
        assert!(!html.contains("data-elma") && !html.contains("contenteditable"));
        assert!(
            sent.text_body.starts_with("Yes.\n\n-- \nRob\n\nOn "),
            "{}",
            sent.text_body
        );
        assert!(!sent.text_body.contains('<'), "{}", sent.text_body);

        let draft = compose.to_draft().unwrap().html_body.unwrap();
        assert!(draft.contains("data-elma=\"signature\""), "{draft}");
        app.show_draft_compose(
            &message,
            LoadedMessage {
                content: html_content(&draft),
                attachments: Vec::new(),
                unavailable: 0,
            },
        );
        let reopened = app.compose.as_ref().unwrap();
        assert_eq!(reopened.to_outgoing().unwrap().html_body.unwrap(), html);
        let text = reopened.text_to_edit(EditorFormat::Markdown).unwrap();
        assert!(text.contains("<!-- signature -->"), "{text}");
    }

    #[test]
    fn the_default_signature_is_for_accounts_without_one() {
        let mut app = test_app(Vec::new());
        let default = Signature::from_text("Default");
        app.set_default_signature(default.clone());
        assert_eq!(app.signature(), default);
        let own = Signature::from_text("Own");
        app.current_account_mut().signature = own.clone();
        assert_eq!(app.signature(), own);
    }

    #[test]
    fn a_new_message_with_only_the_signature_closes_without_asking() {
        let mut app = test_app(Vec::new());
        app.current_account_mut().signature = Signature::from_text("Rob");
        app.open_compose();
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.body_plain().unwrap().trim(), "-- \nRob");
        assert!(!compose.has_content());

        let mail = Mailto {
            body: "Hello".to_string(),
            ..Default::default()
        };
        app.compose_message(mail, Vec::new()).unwrap();
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.body_plain().unwrap(), "Hello\n\n-- \nRob\n");
        assert!(compose.has_content());
    }

    #[test]
    fn switching_the_reply_type_keeps_the_recipients_typed_in() {
        let (_, content) = list_message();
        let mut app = replying(content, 'a');
        let compose = app.compose.as_mut().unwrap();
        compose.set_field_text(
            ComposeField::To,
            "Ada <ada@example.com>, carol@example.com".to_string(),
        );
        compose.set_field_text(
            ComposeField::Cc,
            "Dev list <dev@lists.example.org>, dave@example.com".to_string(),
        );

        switch_reply_type(&mut app);

        // Bob's address came from the reply-all and goes with it; the two
        // typed in stay where they were put.
        assert_eq!(
            to_and_cc(&app),
            (
                "Ada <ada@example.com>, carol@example.com".to_string(),
                "dave@example.com".to_string()
            )
        );
    }

    #[test]
    fn ctrl_r_leaves_a_message_that_is_not_a_reply_alone() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        app.handle_key(KeyEvent::from(KeyCode::Char('c'))).unwrap();
        let compose = app.compose.as_mut().expect("compose opens");
        compose.set_field_text(ComposeField::To, "ada@example.com".to_string());

        switch_reply_type(&mut app);

        assert_eq!(app.compose_title(), "Compose");
        assert_eq!(to_and_cc(&app).0, "ada@example.com");
    }

    #[test]
    fn the_read_timer_marks_the_message_it_was_started_for() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = test_app_with_backend(
            vec![
                make_message(1, MessageStatus::New),
                make_message(2, MessageStatus::New),
            ],
            Arc::clone(&backend) as Arc<dyn MailBackend>,
        );
        app.show_loaded_message(1, MessageContent::default());
        app.mailbox.selected = Some(1);
        app.message_view.as_mut().unwrap().read_at = Some(Instant::now());

        app.poll_backend_events();

        assert_eq!(app.mailbox.messages[0].status, MessageStatus::Read);
        assert_eq!(app.mailbox.messages[1].status, MessageStatus::New);
        assert_eq!(submitted_ids(&backend), vec![1]);
    }

    #[test]
    fn the_selection_follows_the_message_the_viewer_shows() {
        let mut app = test_app(vec![
            make_message(1, MessageStatus::Read),
            make_message(2, MessageStatus::Read),
        ]);
        // Enter on the first message, then a step down while it loads.
        app.mailbox.selected = Some(1);

        app.show_loaded_message(1, MessageContent::default());

        assert_eq!(app.mailbox.selected, Some(0));
    }

    // -- Picking a folder by name --------------------------------------------

    fn folder(name: &str) -> MailboxKind {
        MailboxKind::Folder(crate::model::Folder::intern(name, name))
    }

    /// A picker that already has `folders`, as the backend would hand them over.
    fn picker_with(folders: Vec<MailboxKind>) -> FolderPicker {
        let (sender, receiver) = mpsc::channel();
        sender.send(Ok(folders)).unwrap();
        let mut picker = FolderPicker::new(FolderPurpose::Open, MailboxKind::Inbox, receiver);
        picker.poll();
        picker
    }

    fn listed(picker: &FolderPicker) -> Vec<&str> {
        picker.matches().map(|(name, _)| name).collect()
    }

    fn type_into(picker: &mut FolderPicker, text: &str) {
        for ch in text.chars() {
            picker.query.insert(ch);
        }
        picker.refilter();
    }

    #[test]
    fn the_picker_lists_the_known_mailboxes_first_then_the_rest_by_name() {
        let picker = picker_with(vec![
            folder("receipts"),
            MailboxKind::Trash,
            folder("Projects"),
            MailboxKind::Inbox,
            MailboxKind::Trash,
        ]);

        assert_eq!(listed(&picker), ["Inbox", "Trash", "Projects", "receipts"]);
    }

    #[test]
    fn typing_narrows_the_list_to_names_holding_every_word() {
        let mut picker = picker_with(vec![
            folder("Projects/Elma"),
            folder("Projects/Website"),
            folder("Receipts"),
            MailboxKind::Sent,
        ]);

        type_into(&mut picker, "PROJ web");

        assert_eq!(listed(&picker), ["Projects/Website"]);
        assert_eq!(picker.chosen(), Some(folder("Projects/Website")));
    }

    #[test]
    fn the_highlight_stays_on_its_folder_while_the_list_narrows() {
        let mut picker = picker_with(vec![
            folder("Projects/Elma"),
            folder("Projects/Website"),
            folder("Receipts"),
        ]);
        picker.move_selection(1);
        assert_eq!(picker.chosen(), Some(folder("Projects/Website")));

        type_into(&mut picker, "s");

        assert_eq!(picker.chosen(), Some(folder("Projects/Website")));
    }

    #[test]
    fn the_highlight_stops_at_either_end_of_the_list() {
        let mut picker = picker_with(vec![MailboxKind::Inbox, MailboxKind::Sent]);

        picker.move_selection(-1);
        assert_eq!(picker.chosen(), Some(MailboxKind::Inbox));
        picker.move_selection(PICKER_PAGE);
        assert_eq!(picker.chosen(), Some(MailboxKind::Sent));
    }

    #[test]
    fn a_folder_list_that_fails_says_why() {
        let (sender, receiver) = mpsc::channel();
        sender.send(Err("server said no".to_string())).unwrap();
        let mut picker = FolderPicker::new(FolderPurpose::Open, MailboxKind::Inbox, receiver);
        picker.poll();

        assert!(matches!(
            picker.state(),
            FolderListState::Failed("server said no")
        ));
        assert_eq!(picker.chosen(), None);
    }

    #[test]
    fn esc_closes_the_picker_without_going_anywhere() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('f'));
        assert!(app.folder_picker().is_some());

        press(&mut app, KeyCode::Esc);

        assert!(app.folder_picker().is_none());
        assert_eq!(app.current_mailbox, MailboxKind::Inbox);
    }

    #[test]
    fn enter_opens_the_highlighted_folder() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('f'));
        pump_until(&mut app, "the folder list", |app| {
            app.folder_picker()
                .is_some_and(|picker| picker.folders.is_some())
        });
        for ch in "tra".chars() {
            press(&mut app, KeyCode::Char(ch));
        }

        press(&mut app, KeyCode::Enter);

        assert!(app.folder_picker().is_none());
        assert_eq!(app.current_mailbox, MailboxKind::Trash);
    }

    #[test]
    fn enter_on_a_query_matching_nothing_keeps_the_picker_open() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('f'));
        pump_until(&mut app, "the folder list", |app| {
            app.folder_picker()
                .is_some_and(|picker| picker.folders.is_some())
        });
        for ch in "nothing like it".chars() {
            press(&mut app, KeyCode::Char(ch));
        }

        press(&mut app, KeyCode::Enter);

        assert!(app.folder_picker().is_some());
        assert_eq!(app.current_mailbox, MailboxKind::Inbox);
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("No folder matches.")
        );
    }

    #[test]
    fn keys_typed_into_the_picker_do_not_act_on_the_list() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('f'));

        // `d` deletes and `y` archives in the list; here they are letters.
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Char('y'));

        assert!(app.scheduled_actions.is_empty());
        assert_eq!(
            app.folder_picker().map(|picker| picker.query().0),
            Some("dy")
        );
    }

    // -- Labels ---------------------------------------------------------------

    /// Press `l` on a message labelled `Receipts`, in an account that also has
    /// `Work`, and wait for the labels to be listed.
    fn app_picking_labels(backend: Arc<dyn MailBackend>) -> App {
        let mut message = make_message(1, MessageStatus::Read);
        message.labels = vec!["Receipts".to_string()];
        let mut app = test_app_with_backend(vec![message], backend);
        press(&mut app, KeyCode::Char('l'));
        pump_until(&mut app, "the labels", |app| {
            app.folder_picker()
                .is_some_and(|picker| picker.folders.is_some())
        });
        app
    }

    #[test]
    fn labels_are_added_and_removed_right_away() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_picking_labels(backend.clone());
        let picker = app.folder_picker().unwrap();
        assert_eq!(listed(picker), ["Receipts", "Work"], "no other folders");

        press(&mut app, KeyCode::Tab);
        assert!(app.picker_labels().is_empty());
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Removed Receipts.")
        );
        for ch in "work".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        assert!(app.folder_picker().is_none());
        assert_eq!(app.mailbox.messages[0].labels, ["Work"]);
        assert!(app.scheduled_actions.is_empty());
        let pending = backend.pending.lock().unwrap();
        let sent: Vec<_> = pending
            .iter()
            .flat_map(|(actions, _)| actions.iter().map(|action| action.action_type))
            .collect();
        assert_eq!(
            sent,
            [
                ActionType::RemoveLabel(folder("Receipts")),
                ActionType::AddLabel(folder("Work")),
            ]
        );
    }

    #[test]
    fn the_label_of_the_open_folder_is_removed_on_commit() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_picking_labels(backend.clone());
        press(&mut app, KeyCode::Esc);
        app.current_mailbox = folder("Work");
        let pick = |app: &mut App| {
            press(app, KeyCode::Char('l'));
            pump_until(app, "the labels", |app| {
                app.folder_picker()
                    .is_some_and(|picker| picker.folders.is_some())
            });
            press(app, KeyCode::Down);
            assert_eq!(app.folder_picker().unwrap().chosen(), Some(folder("Work")));
        };
        pick(&mut app);
        assert_eq!(app.picker_labels(), ["Receipts", "Work"]);

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.picker_labels(), ["Receipts"]);
        assert_eq!(app.mailbox.messages[0].status, MessageStatus::Moved);
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Will be taken out of Work. $ commits.")
        );
        // Once more, and it stays.
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.picker_labels(), ["Receipts", "Work"]);
        assert_eq!(app.mailbox.messages[0].status, MessageStatus::Read);
        assert!(app.scheduled_actions.is_empty());

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('u'));
        assert!(app.scheduled_actions.is_empty(), "taken back like a move");
        assert_eq!(app.mailbox.messages[0].status, MessageStatus::Read);

        pick(&mut app);
        press(&mut app, KeyCode::Enter);
        assert!(backend.pending.lock().unwrap().is_empty());
        press(&mut app, KeyCode::Char('$'));
        assert!(app.mailbox.messages.is_empty());
        let removal = ActionType::RemoveLabel(folder("Work"));
        assert_eq!(backend.pending.lock().unwrap()[0].0[0].action_type, removal);

        // It is still in the folder if that fails, and not labelled with it.
        backend.complete_with_failures(&HashSet::from([1]));
        app.poll_backend_events();
        assert_eq!(app.mailbox.messages[0].labels, ["Receipts"]);
        assert!(app.is_scheduled(1, removal));
    }

    #[test]
    fn search_results_lose_any_label_right_away() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_picking_labels(backend.clone());
        press(&mut app, KeyCode::Esc);
        app.current_mailbox = folder("Receipts");
        app.results = Some(SearchResults {
            query: String::new(),
            folder: MailboxState::new(),
            locations: HashMap::from([(1, folder("Receipts"))]),
            total: 1,
            reselect: None,
            progress: ResultsProgress::Done,
        });
        press(&mut app, KeyCode::Char('l'));
        pump_until(&mut app, "the labels", |app| {
            app.folder_picker()
                .is_some_and(|picker| picker.folders.is_some())
        });
        assert_eq!(app.picker_labels(), ["Receipts"]);

        press(&mut app, KeyCode::Enter);

        assert!(app.mailbox.messages[0].labels.is_empty());
        assert!(app.scheduled_actions.is_empty());
    }

    #[test]
    fn a_label_change_that_fails_is_taken_back() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_picking_labels(backend.clone());
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        app.show_loaded_message(1, MessageContent::default());
        assert_eq!(app.mailbox.messages[0].labels, ["Work"]);

        backend.complete_with_failures(&HashSet::from([1]));
        app.poll_backend_events();

        assert_eq!(app.mailbox.messages[0].labels, ["Receipts"]);
        let view = app.message_view.as_ref().unwrap();
        assert_eq!(view.message.labels, ["Receipts"]);
        let info = view.info_line.as_deref().unwrap();
        assert!(info.contains("simulated failure"), "{info}");
    }

    #[test]
    fn a_label_change_that_is_refused_says_so() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_picking_labels(backend.clone());
        backend
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);

        press(&mut app, KeyCode::Enter);

        assert_eq!(app.mailbox.messages[0].labels, ["Receipts"]);
        let status = app.mailbox.status_line.as_deref().unwrap();
        assert!(status.contains("not connected"), "{status}");
    }

    #[test]
    fn a_label_that_does_not_exist_can_be_created() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_picking_labels(backend.clone());
        let offered = |app: &mut App, name: &str| {
            let picker = app.folder_picker.as_mut().unwrap();
            picker.query = TextFieldState::with_value(name.to_string());
            picker.refilter();
            picker.new_label()
        };
        for taken in ["", "work", "Inbox", "Work/", " / "] {
            assert_eq!(offered(&mut app, taken), None, "{taken:?}");
        }
        let nested = offered(&mut app, " Work / New ");
        assert_eq!(nested.as_deref(), Some("Work/New"));

        // `Work` matches as well, and comes first.
        assert_eq!(offered(&mut app, "wor").as_deref(), Some("wor"));
        let picker = app.folder_picker().unwrap();
        assert_eq!(picker.chosen(), Some(folder("Work")));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Tab);
        pump_until(&mut app, "the label", |app| app.label_creation.is_none());

        let picker = app.folder_picker().expect("the list stays open");
        assert_eq!(listed(picker), ["wor", "Work"]);
        assert_eq!(picker.chosen(), Some(folder("wor")));
        assert_eq!(app.picker_labels(), ["Receipts", "wor"]);
        assert_eq!(app.mailbox.status_line.as_deref(), Some("Added wor."));
        let pending = backend.pending.lock().unwrap();
        assert_eq!(
            pending[0].0[0].action_type,
            ActionType::AddLabel(folder("wor"))
        );
    }

    #[test]
    fn a_label_that_cannot_be_created_says_why() {
        let backend = Arc::new(DeferredBackend::new());
        let mut app = app_picking_labels(backend.clone());
        backend
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for ch in "new".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        assert!(app.folder_picker().is_none());
        assert!(app.quit_question().is_some());
        pump_until(&mut app, "the refusal", |app| app.label_creation.is_none());

        assert_eq!(app.mailbox.messages[0].labels, ["Receipts"]);
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("Could not create new: not connected")
        );
    }

    #[test]
    fn an_account_without_labels_offers_none() {
        let mut app = test_app(vec![make_message(1, MessageStatus::Read)]);

        press(&mut app, KeyCode::Char('l'));

        assert!(app.folder_picker().is_none());
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("This account has no labels.")
        );
        press(&mut app, KeyCode::Char('.'));
        let items = app.action_menu.as_ref().unwrap().items();
        assert!(!items.iter().any(|item| item.label.contains("label")));
    }

    // -- Threads --------------------------------------------------------------

    /// A message whose `Message-ID` is its number, as the answer to others.
    fn answer(id: MessageId, ancestors: &[MessageId]) -> Message {
        let mut message = make_message(id, MessageStatus::Read);
        message.thread = ThreadIds::new(
            Some(id.to_string()),
            ancestors.iter().map(|id| id.to_string()).collect(),
            Vec::new(),
        );
        message
    }

    /// Rows: 2, 5, then the thread 1, 3, 4 with its latest message last.
    fn threaded_app() -> App {
        let mut app = test_app(vec![
            answer(1, &[]),
            answer(2, &[]),
            answer(3, &[1]),
            answer(5, &[]),
            answer(4, &[1, 3]),
        ]);
        app.set_threads(ThreadSettings::default());
        app
    }

    fn rows_shown(app: &App) -> Vec<MessageId> {
        (0..app.visible_message_count())
            .map(|row| app.mailbox.messages[app.message_in_row(row).unwrap()].id)
            .collect()
    }

    fn ctrl(app: &mut App, ch: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
            .unwrap();
    }

    fn select_id(app: &mut App, id: MessageId) {
        app.rearrange_keeping(Some(id));
        assert_eq!(app.selected_message_id(), Some(id));
    }

    fn view(app: &mut App, id: MessageId) {
        app.show_loaded_message(id, MessageContent::default());
        assert_eq!(app.message_view.as_ref().unwrap().message_id, id);
        // This backend has nothing to add to the thread.
        app.open_thread.lookup = None;
    }

    #[test]
    fn a_message_from_another_folder_stays_out_of_the_list() {
        let mut app = threaded_app();
        view(&mut app, 3);
        let selected = app.mailbox.selected;
        app.open_thread.found = vec![answer(9, &[1, 3])];
        app.refresh_open_thread();
        view(&mut app, 9);
        assert_eq!(app.mailbox.messages.len(), 5);
        assert_eq!(app.mailbox.selected, selected);
        let is_open = |app: &App| {
            let view = app.message_view.as_ref();
            view.is_some_and(|view| view.message_id == 9 && view.message_index.is_none())
        };

        // It stays open whatever happens to the list.
        app.update_selection_after_refresh(None);
        app.sync_message_view_state();
        assert!(is_open(&app));

        // What only reads a message works wherever it is.
        assert_eq!(app.message_at_hand().map(|message| message.id), Some(9));
        app.view_in_browser(9, false);
        assert!(app.browser_page.is_some());

        // Only what the list has goes with the thread.
        ctrl(&mut app, 'y');
        let mut scheduled: Vec<_> = app.scheduled_actions.iter().collect();
        scheduled.sort_by_key(|action| action.message_id);
        let ids: Vec<_> = scheduled.iter().map(|action| action.message_id).collect();
        assert_eq!(ids, [1, 3, 4]);
    }

    /// The message that a key in the viewer started to load.
    fn loading_id(app: &App) -> Option<MessageId> {
        app.message_loader.as_ref().map(|load| load.message.id)
    }

    #[test]
    fn the_list_shows_threads_and_keeps_the_selection() {
        let mut app = threaded_app();
        assert_eq!(rows_shown(&app), [2, 5, 1, 3, 4]);
        assert_eq!(app.selected_message_id(), Some(1), "it was on the first");

        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected_message_id(), Some(3));
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(rows_shown(&app), [1, 2, 3, 5, 4]);
        assert_eq!(app.selected_message_id(), Some(3));
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(rows_shown(&app), [2, 5, 1, 3, 4]);
        assert_eq!(app.selected_message_id(), Some(3));

        app.set_threads(ThreadSettings {
            order: threads::ThreadOrder::First,
            ..ThreadSettings::default()
        });
        assert_eq!(rows_shown(&app), [1, 3, 4, 2, 5]);
    }

    #[test]
    fn control_n_and_p_go_from_thread_to_thread() {
        let mut app = threaded_app();
        select_id(&mut app, 2);
        ctrl(&mut app, 'n');
        ctrl(&mut app, 'n');
        assert_eq!(app.selected_message_id(), Some(1));
        ctrl(&mut app, 'n');
        assert_eq!(app.selected_message_id(), Some(1), "it is the last one");
        select_id(&mut app, 4);
        ctrl(&mut app, 'p');
        assert_eq!(app.selected_message_id(), Some(5));
        ctrl(&mut app, 'p');
        ctrl(&mut app, 'p');
        assert_eq!(app.selected_message_id(), Some(2));

        press(&mut app, KeyCode::Char('t'));
        ctrl(&mut app, 'n');
        assert_eq!(app.mailbox.status_line.as_deref(), Some(THREADS_ARE_OFF));

        // Without any answers, each message is a thread.
        let mut app = test_app(vec![answer(1, &[]), answer(2, &[])]);
        ctrl(&mut app, 'n');
        assert_eq!(app.selected_message_id(), Some(2));
    }

    #[test]
    fn the_viewer_walks_the_thread() {
        let mut app = threaded_app();
        view(&mut app, 1);
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(loading_id(&app), Some(3));
        assert_eq!(app.selected_message_id(), Some(3));

        view(&mut app, 4);
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(loading_id(&app), Some(3));
        app.message_loader = None;
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(loading_id(&app), None);
        let info = app.message_view.as_ref().unwrap().info_line.as_deref();
        assert_eq!(info, Some("This is the last message in the thread."));

        ctrl(&mut app, 'p');
        assert_eq!(loading_id(&app), Some(5));

        // The thread is there in the flat list as well.
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Char('t'));
        view(&mut app, 1);
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(loading_id(&app), Some(3));
        assert_eq!(app.selected_message_id(), Some(3));
    }

    #[test]
    fn the_viewer_follows_the_rows_of_the_list() {
        let mut app = threaded_app();
        view(&mut app, 5);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(loading_id(&app), Some(1));
        // Deleting goes on to the row below, too.
        view(&mut app, 1);
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(loading_id(&app), Some(3));
        view(&mut app, 4);
        assert!(
            !app.message_action_bar(app.message_view().unwrap())
                .contains("j:Next")
        );
    }

    #[test]
    fn a_thread_is_folded_into_its_latest_message() {
        let mut app = threaded_app();
        app.mailbox.messages[2].status = MessageStatus::New;
        select_id(&mut app, 1);
        press(&mut app, KeyCode::Char(';'));
        assert_eq!(rows_shown(&app), [2, 5, 1, 3, 4], "not folded yet");
        press(&mut app, KeyCode::Char(':'));
        assert_eq!(rows_shown(&app), [2, 5, 4]);
        press(&mut app, KeyCode::Char(':'));
        assert_eq!(rows_shown(&app), [2, 5, 4], "folded already");
        assert_eq!(app.selected_message_id(), Some(4));
        let row = app.message_row(2, OffsetDateTime::UNIX_EPOCH).unwrap();
        assert_eq!(row.folded, 2);
        assert!(
            row.flags.starts_with('n'),
            "there is something unread in it"
        );

        // Only what is shown is acted upon.
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(app.scheduled_actions.len(), 1);
        assert_eq!(app.scheduled_actions[0].message_id, 4);
        press(&mut app, KeyCode::Char('u'));

        press(&mut app, KeyCode::Char(';'));
        assert_eq!(rows_shown(&app), [2, 5, 1, 3, 4]);
        assert_eq!(app.selected_message_id(), Some(4));
        select_id(&mut app, 2);
        press(&mut app, KeyCode::Char(':'));
        assert_eq!(rows_shown(&app).len(), 5);
        assert_eq!(
            app.mailbox.status_line.as_deref(),
            Some("There is nothing to fold.")
        );
    }

    #[test]
    fn a_folded_thread_opens_at_its_first_unread_message_or_the_latest() {
        // What `key` opens with the thread of messages 1, 3 and 4 folded.
        let opened = |unread: &[MessageId], key| {
            let mut app = threaded_app();
            for message in &mut app.mailbox.messages {
                message.status = match unread.contains(&message.id) {
                    true => MessageStatus::New,
                    false => MessageStatus::Read,
                };
            }
            select_id(&mut app, 1);
            press(&mut app, KeyCode::Char(':'));
            press(&mut app, key);
            let id = loading_id(&app).unwrap();
            view(&mut app, id);
            assert_eq!(rows_shown(&app), [2, 5, 1, 3, 4], "it is unfolded");
            assert_eq!(app.selected_message_id(), Some(id));
            id
        };
        for key in [KeyCode::Enter, KeyCode::Right] {
            assert_eq!(opened(&[3, 4], key), 3);
            assert_eq!(opened(&[4], key), 4);
            assert_eq!(opened(&[1, 4], key), 1);
            // With all of them read, it is the latest.
            assert_eq!(opened(&[], key), 4);
            // Those of other threads do not matter.
            assert_eq!(opened(&[2, 5], key), 4);
        }

        // The latest one is not always at the end of the thread.
        let mut app = threaded_app();
        app.mailbox.messages.push(answer(6, &[1]));
        app.mailbox.messages.push(answer(7, &[1, 3]));
        for message in &mut app.mailbox.messages {
            message.status = MessageStatus::Read;
        }
        app.rearrange();
        assert_eq!(rows_shown(&app), [2, 5, 1, 3, 4, 7, 6]);
        select_id(&mut app, 1);
        press(&mut app, KeyCode::Char(':'));
        assert_eq!(rows_shown(&app), [2, 5, 7]);
        press(&mut app, KeyCode::Enter);
        assert_eq!(loading_id(&app), Some(7));

        // Without folding, it is the selected one.
        let mut app = threaded_app();
        app.mailbox.messages[2].status = MessageStatus::New;
        select_id(&mut app, 1);
        press(&mut app, KeyCode::Enter);
        assert_eq!(loading_id(&app), Some(1));

        // The same goes for getting there from another message.
        let mut app = threaded_app();
        app.mailbox.messages[2].status = MessageStatus::New;
        select_id(&mut app, 1);
        press(&mut app, KeyCode::Char(':'));
        view(&mut app, 5);
        ctrl(&mut app, 'n');
        assert_eq!(loading_id(&app), Some(3));
    }

    #[test]
    fn all_threads_are_folded_and_reading_unfolds_one() {
        let mut app = threaded_app();
        app.mailbox.messages.push(answer(6, &[2]));
        app.set_threads(ThreadSettings {
            folded: true,
            ..ThreadSettings::default()
        });
        assert_eq!(rows_shown(&app), [5, 4, 6]);
        view(&mut app, 1);
        assert_eq!(rows_shown(&app), [5, 1, 3, 4, 6]);
        assert_eq!(app.selected_message_id(), Some(1));

        // An answer that arrives does not fold it again.
        let events = subscribe(&mut app);
        events
            .send(BackendEvent::NewMessage(answer(7, &[1, 3, 4])))
            .unwrap();
        app.poll_backend_events();
        assert_eq!(rows_shown(&app), [5, 6, 1, 3, 4, 7]);

        press(&mut app, KeyCode::Char('q'));
        select_id(&mut app, 6);
        press(&mut app, KeyCode::Char(';'));
        assert_eq!(rows_shown(&app).len(), 7);
    }

    #[test]
    fn an_answer_brings_its_thread_to_the_end_without_moving_the_selection() {
        let mut app = threaded_app();
        let events = subscribe(&mut app);
        select_id(&mut app, 5);
        app.mailbox.scroll_top = 1;
        events
            .send(BackendEvent::NewMessage(answer(6, &[2])))
            .unwrap();
        app.poll_backend_events();
        assert_eq!(rows_shown(&app), [5, 1, 3, 4, 2, 6]);
        assert_eq!(app.selected_message_id(), Some(5));
        assert_eq!(app.mailbox.scroll_top, 0, "the list stays put around it");

        events.send(BackendEvent::MessageDeleted(1)).unwrap();
        app.poll_backend_events();
        assert_eq!(rows_shown(&app), [5, 3, 4, 2, 6]);
        assert_eq!(app.selected_message_id(), Some(5));
    }

    #[test]
    fn committing_takes_messages_out_of_their_threads() {
        let mut app = threaded_app();
        select_id(&mut app, 1);
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.selected_message_id(), Some(3));
        press(&mut app, KeyCode::Char('$'));
        assert_eq!(rows_shown(&app), [2, 5, 3, 4]);
        assert_eq!(app.selected_message_id(), Some(3));
    }

    #[test]
    fn a_search_keeps_its_matches_in_threads() {
        let mut app = threaded_app();
        for index in [0, 1, 4] {
            app.mailbox.messages[index].subject = "lunch".to_string();
        }
        press(&mut app, KeyCode::Char('/'));
        for ch in "lunch".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(rows_shown(&app), [2, 1, 4]);
        let row = app.message_row(2, OffsetDateTime::UNIX_EPOCH).unwrap();
        assert_eq!(row.tree, "└─>");
        press(&mut app, KeyCode::Char(':'));
        assert_eq!(rows_shown(&app).len(), 3, "there is no folding here");

        // The rest of the thread can be read, though it does not match, and
        // the list goes on from where it was.
        view(&mut app, 1);
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(loading_id(&app), Some(3));
        view(&mut app, 3);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(loading_id(&app), Some(4));

        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Esc);
        assert_eq!(rows_shown(&app), [2, 5, 1, 3, 4]);
    }

    fn statuses(app: &App) -> Vec<MessageStatus> {
        let messages = app.mailbox.messages.iter();
        messages.map(|message| message.status).collect()
    }

    #[test]
    fn a_thread_is_deleted_and_taken_back_as_a_whole() {
        use MessageStatus::{Archived, Deleted, New, Read};
        let mut app = threaded_app();
        app.mailbox.messages[2].status = New;
        select_id(&mut app, 5);
        press(&mut app, KeyCode::Up);
        ctrl(&mut app, 'y');
        assert_eq!(app.selected_message_id(), Some(5), "on to the next thread");
        // From anywhere in the thread, folded or not.
        select_id(&mut app, 3);
        ctrl(&mut app, 'd');
        assert_eq!(statuses(&app), [Deleted, Archived, Deleted, Read, Deleted]);
        assert_eq!(app.scheduled_actions.len(), 4);
        press(&mut app, KeyCode::Char(':'));
        ctrl(&mut app, 'u');
        assert_eq!(statuses(&app), [Read, Archived, New, Read, Read]);
        assert_eq!(app.scheduled_actions.len(), 1);

        ctrl(&mut app, 'd');
        press(&mut app, KeyCode::Char('$'));
        assert_eq!(rows_shown(&app), [5]);
    }

    #[test]
    fn a_thread_is_marked_as_read_or_unread() {
        use MessageStatus::{New, Read};
        let mut app = threaded_app();
        app.mailbox.messages[2].status = New;
        select_id(&mut app, 4);
        ctrl(&mut app, 'u');
        assert_eq!(statuses(&app), [Read; 5]);
        ctrl(&mut app, 'u');
        assert_eq!(statuses(&app), [New, Read, New, Read, New]);
        assert!(app.scheduled_actions.is_empty());
    }

    #[test]
    fn deleting_the_thread_in_the_viewer_opens_the_next_one() {
        let mut app = threaded_app();
        view(&mut app, 5);
        ctrl(&mut app, 'd');
        assert_eq!(loading_id(&app), Some(1));
        assert_eq!(app.scheduled_actions.len(), 1);

        app.message_loader = None;
        view(&mut app, 3);
        ctrl(&mut app, 'd');
        assert_eq!(loading_id(&app), None);
        assert_eq!(app.scheduled_actions.len(), 4);
        let info = app.message_view.as_ref().unwrap().info_line.as_deref();
        assert_eq!(info, Some("3 messages will be deleted. $ commits."));
    }

    #[test]
    fn thread_actions_leave_alone_what_is_not_shown() {
        let mut app = threaded_app();
        press(&mut app, KeyCode::Char('t'));
        ctrl(&mut app, 'd');
        assert!(app.scheduled_actions.is_empty());
        assert_eq!(app.mailbox.status_line.as_deref(), Some(THREADS_ARE_OFF));
        press(&mut app, KeyCode::Char('t'));

        app.mailbox.messages[4].subject = "lunch".to_string();
        press(&mut app, KeyCode::Char('/'));
        for ch in "lunch".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'd');
        let scheduled: Vec<_> = app.scheduled_actions.iter().map(|a| a.message_id).collect();
        assert_eq!(scheduled, [4]);
    }

    #[test]
    fn a_thread_in_the_trash_is_moved_back() {
        let mut app = threaded_app();
        app.accounts[0].current_mailbox = MailboxKind::Trash;
        app.mailbox.messages[2].status = MessageStatus::New;
        select_id(&mut app, 1);
        for _ in 0..2 {
            ctrl(&mut app, 'd');
            let actions: Vec<_> = app
                .scheduled_actions
                .iter()
                .map(|a| a.action_type)
                .collect();
            assert_eq!(
                actions,
                [
                    ActionType::MoveToInboxRead,
                    ActionType::MoveToInboxUnread,
                    ActionType::MoveToInboxRead
                ]
            );
        }
    }

    #[test]
    fn the_menu_offers_what_can_be_done_with_the_thread() {
        let mut app = threaded_app();
        select_id(&mut app, 3);
        press(&mut app, KeyCode::Char('.'));
        ctrl(&mut app, 'd');
        assert!(app.action_menu().is_none());
        assert_eq!(app.scheduled_actions.len(), 3);
    }
}
