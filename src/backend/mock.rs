//! Mock backend used for demo mode and manual testing.
//!
//! This implementation keeps all data in-memory and simulates asynchronous behaviour
//! by introducing small random delays when applying actions.  The goal is to exercise
//! the UI logic without relying on an external mail provider.

use crate::{
    backend::{
        ActionStatus, BackendEvent, FoundMessages, MAX_FOUND, MailBackend, MailboxSnapshot,
        OutgoingAttachment, OutgoingMessage,
        mime::{Protection, build_compose_body},
    },
    model::{
        Action, ActionType, Folder, MailboxKind, Message, MessageAttachment, MessageContent,
        MessageContentPart, MessageId, MessageStatus, ThreadIds,
    },
    search_query,
};
use anyhow::{Result, anyhow};
use lettre::message::Mailbox;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, SystemTime},
};
use time::{Duration as TimeDuration, OffsetDateTime};

const INITIAL_MESSAGE_COUNT: usize = 250;
/// How long the worker sits on an action before applying it, mimicking the
/// round trips a real backend incurs.  Tests build a backend without it.
const ACTION_DELAY_MS: (u64, u64) = (50, 500);
const MAILER_NAME: &str = "MockMailer/tdoc-demo";
const DEFAULT_SENDER: &str = "user@mock.example";
/// What some of the messages came through.
const MAILING_LIST: &str = "announce.lists.mock.example";
/// The one part that is a file without being an attachment.
const INLINE_TEMPLATE: (&str, &str) = ("signature-logo.png", "image/png");

const ATTACHMENT_TEMPLATES: &[(&str, &str)] = &[
    ("proposal.pdf", "application/pdf"),
    ("diagram.png", "image/png"),
    (
        "report.xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    ("notes.txt", "text/plain"),
    (
        "presentation.pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("archive.zip", "application/zip"),
];

/// An action paired with the channel it should report completion on.
struct WorkItem {
    action: Action,
    result_tx: Sender<ActionStatus>,
}

/// Simple in-memory backend for demos and integration tests.
///
/// Messages are generated deterministically at startup so the UI can exercise the
/// same flows as the Gmail backend without network access.
pub struct MockBackend {
    mailboxes: Arc<Mutex<HashMap<MailboxKind, Vec<MockMessage>>>>,
    contents: Arc<Mutex<HashMap<MessageId, MessageContent>>>,
    event_sender: Arc<Mutex<Option<Sender<BackendEvent>>>>,
    id_counter: Arc<AtomicU64>,
    work_queue: Arc<(Mutex<VecDeque<WorkItem>>, Condvar)>,
}

#[derive(Clone)]
struct MockMessage {
    message: Message,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::demo()
    }
}

impl MockBackend {
    /// Create a mock backend configured for the CLI demo mode.
    ///
    /// The builder loads a stock set of messages, spins up a background thread that
    /// periodically injects new mail, and returns immediately so the UI stays
    /// responsive.
    pub fn demo() -> Self {
        let mailboxes = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
            for kind in MailboxKind::ALL {
                guard.insert(kind, Vec::new());
            }
        }
        let contents = Arc::new(Mutex::new(HashMap::new()));
        let event_sender = Arc::new(Mutex::new(None));
        let id_counter = Arc::new(AtomicU64::new(0));
        let work_queue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));

        let backend = Self {
            mailboxes: Arc::clone(&mailboxes),
            contents: Arc::clone(&contents),
            event_sender: Arc::clone(&event_sender),
            id_counter: Arc::clone(&id_counter),
            work_queue: Arc::clone(&work_queue),
        };

        backend.populate_initial_mailboxes(INITIAL_MESSAGE_COUNT);
        backend.spawn_incoming_mail_generator(mailboxes, contents, event_sender, id_counter);
        backend.spawn_action_worker(work_queue, Some(ACTION_DELAY_MS));
        backend
    }

    #[cfg(test)]
    /// A backend holding no mail and making no noise: no randomised inbox, no
    /// generator thread injecting new messages, and no artificial delay before
    /// an action is applied.
    ///
    /// Everything else is what demo mode runs -- the same work queue, the same
    /// worker thread, the same action semantics -- so a test driving this is
    /// driving the real thing, just deterministically and without the wait.
    pub(crate) fn empty() -> Self {
        let mailboxes = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
            for kind in MailboxKind::ALL {
                guard.insert(kind, Vec::new());
            }
        }
        let work_queue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));

        let backend = Self {
            mailboxes,
            contents: Arc::new(Mutex::new(HashMap::new())),
            event_sender: Arc::new(Mutex::new(None)),
            id_counter: Arc::new(AtomicU64::new(0)),
            work_queue: Arc::clone(&work_queue),
        };

        backend.spawn_action_worker(work_queue, None);
        backend
    }

    #[cfg(test)]
    /// Put a message into a mailbox, for tests that need something to act on.
    pub(crate) fn insert(&self, mailbox: MailboxKind, message: Message) {
        let mut mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
        let list = mailboxes.entry(mailbox).or_default();
        list.push(MockMessage { message });
        list.sort_by_key(|mock| mock.message.sent);
    }

    #[cfg(test)]
    /// The messages a mailbox holds, in the order the UI would list them.
    pub(crate) fn messages_in(&self, mailbox: MailboxKind) -> Vec<Message> {
        self.mailboxes
            .lock()
            .expect("mailboxes mutex poisoned")
            .get(&mailbox)
            .map(|list| list.iter().map(|mock| mock.message.clone()).collect())
            .unwrap_or_default()
    }

    fn populate_initial_mailboxes(&self, inbox_count: usize) {
        let mut rng = SimpleRng::new(random_seed());
        let mut mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
        let mut contents = self.contents.lock().expect("contents mutex poisoned");

        let mut times: Vec<OffsetDateTime> = (0..inbox_count)
            .map(|_| old_random_time(&mut rng))
            .collect();
        times.sort();
        let inbox = mailboxes.entry(MailboxKind::Inbox).or_default();
        for sent in times {
            let id = self.next_id();
            let answered = pick_answered(inbox, &contents, &mut rng);
            let (message, content) = old_random_message(id, sent, answered, &mut rng);
            contents.insert(id, content);
            inbox.push(MockMessage { message });
        }

        // One of each at the end, where the list starts out.
        let mut add = |mail: Mail, minutes: i64, answered: Option<&Message>| {
            let id = self.next_id();
            let sent = OffsetDateTime::now_utc() - TimeDuration::minutes(minutes);
            let (message, content) = message_with(id, sent, answered, mail, &mut rng);
            contents.insert(id, content);
            inbox.push(MockMessage {
                message: message.clone(),
            });
            message
        };
        let answered = add(patch(), 25, None);
        add(review(), 12, Some(&answered));
        add(alert(), 4, None);

        let templates = [
            (MailboxKind::Important, 30usize, MessageStatus::Read),
            (MailboxKind::Starred, 40usize, MessageStatus::Read),
            (MailboxKind::Sent, 25usize, MessageStatus::Read),
            (MailboxKind::Drafts, 12usize, MessageStatus::New),
            (MailboxKind::Archive, 35usize, MessageStatus::Read),
            (MailboxKind::Spam, 22usize, MessageStatus::Read),
            (MailboxKind::Trash, 18usize, MessageStatus::Read),
            (demo_folder("Receipts"), 14usize, MessageStatus::Read),
            (demo_folder("Projects/Elma"), 9usize, MessageStatus::Read),
        ];

        for (kind, count, status) in templates {
            let list = mailboxes.entry(kind).or_default();
            for _ in 0..count {
                let id = self.next_id();
                let sent = OffsetDateTime::now_utc()
                    - TimeDuration::hours(rng.gen_range_usize(0..720) as i64)
                    - TimeDuration::minutes(rng.gen_range_usize(0..60) as i64);
                let (mut message, mut content) = new_random_message(id, sent, None, &mut rng);
                message.status = status;
                match kind {
                    MailboxKind::Starred => {
                        message.starred = true;
                        message.labels = vec!["Starred".to_string()];
                    }
                    MailboxKind::Important => {
                        message.important = true;
                        message.labels = vec!["Important".to_string()];
                    }
                    MailboxKind::Sent => {
                        message.labels = vec!["Sent".to_string()];
                        message.starred = false;
                    }
                    MailboxKind::Drafts => {
                        message.labels = vec!["Draft".to_string()];
                        message.starred = false;
                    }
                    MailboxKind::Archive => {
                        message.labels = vec!["Archive".to_string()];
                        message.starred = rng.one_in(5);
                        if rng.one_in(6) {
                            message.status = MessageStatus::New;
                        }
                    }
                    MailboxKind::Spam => {
                        message.labels = vec!["Spam".to_string()];
                        message.starred = false;
                        if rng.one_in(4) {
                            message.status = MessageStatus::New;
                        }
                    }
                    MailboxKind::Trash => {
                        message.labels = vec!["Trash".to_string()];
                        message.starred = false;
                        if rng.one_in(6) {
                            message.status = MessageStatus::New;
                        }
                    }
                    MailboxKind::Folder(folder) => {
                        message.labels = vec![folder.name.clone()];
                        message.starred = rng.one_in(8);
                    }
                    MailboxKind::Inbox | MailboxKind::AllMail => {}
                }
                if message.important
                    && !message
                        .labels
                        .iter()
                        .any(|label| label.eq_ignore_ascii_case("Important"))
                {
                    message.labels.push("Important".to_string());
                }
                update_mailer(&mut content, message.status);
                contents.insert(id, content);
                list.push(MockMessage { message });
            }
        }

        for list in mailboxes.values_mut() {
            list.sort_by_key(|mock| mock.message.sent);
        }
    }

    fn spawn_incoming_mail_generator(
        &self,
        mailboxes: Arc<Mutex<HashMap<MailboxKind, Vec<MockMessage>>>>,
        contents: Arc<Mutex<HashMap<MessageId, MessageContent>>>,
        event_sender: Arc<Mutex<Option<Sender<BackendEvent>>>>,
        id_counter: Arc<AtomicU64>,
    ) {
        thread::spawn(move || {
            let mut rng = SimpleRng::new(random_seed() ^ 0x9e3779b97f4a7c15);
            loop {
                let sleep_ms = rng.gen_range_usize(350..1200) as u64;
                thread::sleep(Duration::from_millis(sleep_ms));

                let id = id_counter.fetch_add(1, Ordering::SeqCst) + 1;
                let sent = OffsetDateTime::now_utc();
                let message = {
                    let mut message_lock = mailboxes.lock().expect("mailboxes mutex poisoned");
                    let mut content_lock = contents.lock().expect("contents mutex poisoned");

                    let inbox = message_lock.entry(MailboxKind::Inbox).or_default();
                    let answered = pick_answered(inbox, &content_lock, &mut rng);
                    let (message, content) = new_random_message(id, sent, answered, &mut rng);
                    content_lock.insert(id, content);
                    inbox.push(MockMessage {
                        message: message.clone(),
                    });
                    message
                };

                let sender = {
                    let guard = event_sender.lock().expect("event sender mutex poisoned");
                    guard.clone()
                };

                if let Some(sender) = sender
                    && sender.send(BackendEvent::NewMessage(message)).is_err()
                {
                    let mut guard = event_sender.lock().expect("event sender mutex poisoned");
                    *guard = None;
                }
            }
        });
    }

    fn spawn_action_worker(
        &self,
        work_queue: Arc<(Mutex<VecDeque<WorkItem>>, Condvar)>,
        delay_ms: Option<(u64, u64)>,
    ) {
        let mailboxes = Arc::clone(&self.mailboxes);
        let contents = Arc::clone(&self.contents);
        let event_sender = Arc::clone(&self.event_sender);

        thread::spawn(move || {
            let mut delay_rng = SimpleRng::new(random_seed() ^ 0xa511f93acb5d7a77);
            loop {
                let item = {
                    let (lock, cvar) = &*work_queue;
                    let mut queue = lock.lock().expect("work queue mutex poisoned");
                    while queue.is_empty() {
                        queue = cvar.wait(queue).expect("work queue condvar poisoned");
                    }
                    queue.pop_front().expect("queue was non-empty")
                };

                if let Some((low, high)) = delay_ms {
                    let delay =
                        delay_rng.gen_range_usize_inclusive(low as usize, high as usize) as u64;
                    thread::sleep(Duration::from_millis(delay));
                }

                let result = MockBackend::apply_action_now(&mailboxes, &contents, &item.action)
                    .map(|event| {
                        let sender = event_sender.lock().expect("event sender mutex poisoned");
                        if let (Some(event), Some(sender)) = (event, &*sender) {
                            let _ = sender.send(event);
                        }
                    })
                    .map_err(|err| err.to_string());
                // Receiver may have been dropped — ignore send errors.
                let _ = item.result_tx.send(ActionStatus {
                    action: item.action,
                    result,
                });
            }
        });
    }

    fn next_id(&self) -> MessageId {
        self.id_counter.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Update the mock data structures to reflect a single action.
    ///
    /// This helper runs synchronously inside the worker thread spawned by
    /// [`MailBackend::apply_actions`].  It mutates the shared message and content
    /// collections and mirrors the behaviour of the real Gmail backend closely
    /// enough for UI testing.  Answers with what there is to say about the inbox.
    fn apply_action_now(
        mailboxes: &Arc<Mutex<HashMap<MailboxKind, Vec<MockMessage>>>>,
        contents: &Arc<Mutex<HashMap<MessageId, MessageContent>>>,
        action: &Action,
    ) -> Result<Option<BackendEvent>> {
        let mut mailboxes = mailboxes.lock().expect("mailboxes mutex poisoned");
        let mut contents = contents.lock().expect("contents mutex poisoned");

        let mut removed = None;
        for (kind, list) in mailboxes.iter_mut() {
            if let Some(index) = list
                .iter()
                .position(|mock| mock.message.id == action.message_id)
            {
                let mock = list.remove(index);
                removed = Some((*kind, mock));
                break;
            }
        }

        let Some((source_kind, mut mock)) = removed else {
            return Err(anyhow!("message {} not found", action.message_id));
        };

        let mut target_kind = source_kind;
        let was_new = matches!(mock.message.status, MessageStatus::New);
        match action.action_type {
            ActionType::Archive => {
                mock.message
                    .labels
                    .retain(|label| !label.eq_ignore_ascii_case("Trash"));
                if !mock
                    .message
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case("Archive"))
                {
                    mock.message.labels.push("Archive".to_string());
                }
                mock.message.status = if was_new {
                    MessageStatus::New
                } else {
                    MessageStatus::Read
                };
                target_kind = MailboxKind::Archive;
            }
            ActionType::Delete => {
                mock.message
                    .labels
                    .retain(|label| !label.eq_ignore_ascii_case("Archive"));
                if !mock
                    .message
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case("Trash"))
                {
                    mock.message.labels.push("Trash".to_string());
                }
                mock.message.status = if was_new {
                    MessageStatus::New
                } else {
                    MessageStatus::Read
                };
                target_kind = MailboxKind::Trash;
            }
            ActionType::MoveToSpam => {
                mock.message.labels.retain(|label| {
                    !label.eq_ignore_ascii_case("Archive")
                        && !label.eq_ignore_ascii_case("Trash")
                        && !label.eq_ignore_ascii_case("Spam")
                });
                mock.message.labels.push("Spam".to_string());
                mock.message.status = if was_new {
                    MessageStatus::New
                } else {
                    MessageStatus::Read
                };
                target_kind = MailboxKind::Spam;
            }
            ActionType::MoveToFolder { to, .. } => {
                mock.message.status = if was_new {
                    MessageStatus::New
                } else {
                    MessageStatus::Read
                };
                target_kind = to;
            }
            ActionType::AddLabel(label) => mock.message.set_label(label, true),
            ActionType::RemoveLabel(label) => {
                mock.message.set_label(label, false);
                if source_kind == label {
                    target_kind = MailboxKind::Archive;
                }
            }
            ActionType::MoveToInboxUnread => {
                mock.message.status = MessageStatus::New;
                mock.message.labels.retain(|label| {
                    !label.eq_ignore_ascii_case("Archive")
                        && !label.eq_ignore_ascii_case("Trash")
                        && !label.eq_ignore_ascii_case("Spam")
                });
                target_kind = MailboxKind::Inbox;
            }
            ActionType::MoveToInboxRead => {
                mock.message.status = MessageStatus::Read;
                mock.message.labels.retain(|label| {
                    !label.eq_ignore_ascii_case("Archive")
                        && !label.eq_ignore_ascii_case("Trash")
                        && !label.eq_ignore_ascii_case("Spam")
                });
                target_kind = MailboxKind::Inbox;
            }
            ActionType::MarkAsRead => {
                mock.message.status = MessageStatus::Read;
            }
            ActionType::MarkAsUnread => {
                mock.message.status = MessageStatus::New;
            }
            ActionType::MarkAsStarred => {
                mock.message.starred = true;
                if !mock
                    .message
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case("Starred"))
                {
                    mock.message.labels.push("Starred".to_string());
                }
            }
            ActionType::MarkAsUnstarred => {
                mock.message.starred = false;
                mock.message
                    .labels
                    .retain(|label| !label.eq_ignore_ascii_case("Starred"));
            }
            ActionType::MarkAsAnswered => mock.message.answered = true,
            ActionType::MarkAsForwarded => mock.message.forwarded = true,
            ActionType::MarkAsImportant => {
                mock.message.important = true;
                if !mock
                    .message
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case("Important"))
                {
                    mock.message.labels.push("Important".to_string());
                }
            }
            ActionType::MarkAsUnimportant => {
                mock.message.important = false;
                mock.message
                    .labels
                    .retain(|label| !label.eq_ignore_ascii_case("Important"));
            }
        }

        if let Some(content) = contents.get_mut(&action.message_id) {
            if mock.message.status == MessageStatus::New {
                content.mailer = format!("{MAILER_NAME} (unread)");
            } else {
                content.mailer = MAILER_NAME.to_string();
            }
        }

        let was_in_inbox = source_kind == MailboxKind::Inbox;
        let event = match (was_in_inbox, target_kind == MailboxKind::Inbox) {
            (true, false) => Some(BackendEvent::MessageDeleted(mock.message.id)),
            (false, true) => Some(BackendEvent::NewMessage(Message {
                seq: 0,
                ..mock.message.clone()
            })),
            _ => None,
        };
        if let Some(list) = mailboxes.get_mut(&target_kind) {
            list.push(mock);
            list.sort_by_key(|entry| entry.message.sent);
        } else {
            return Err(anyhow!("mailbox {target_kind:?} not found"));
        }

        Ok(event)
    }
}

impl MockBackend {
    fn store_composed_message(
        &self,
        outgoing: OutgoingMessage,
        mailbox: MailboxKind,
        status: MessageStatus,
        label: &'static str,
    ) -> Result<()> {
        let id = self.next_id();
        let sent = OffsetDateTime::now_utc();

        let OutgoingMessage {
            to,
            cc,
            bcc,
            subject,
            text_body,
            html_body,
            attachments,
            in_reply_to,
            references,
            ..
        } = outgoing;

        let mut recipients = Vec::new();
        recipients.extend(to.iter().cloned());
        recipients.extend(cc.iter().cloned());
        recipients.extend(bcc.iter().cloned());

        let attachments_total: usize = attachments.iter().map(|att| att.size()).sum();
        let size = text_body.len()
            + html_body.as_ref().map_or(0, String::len)
            + subject.len()
            + attachments_total;
        let has_attachments = !attachments.is_empty();

        let message_id = mock_message_id(id);
        let thread = ThreadIds::new(
            Some(message_id.clone()),
            references.clone(),
            in_reply_to.clone(),
        );
        let mut message = Message {
            id,
            sent,
            sender: DEFAULT_SENDER.to_string(),
            recipients,
            subject,
            size,
            starred: false,
            important: false,
            answered: false,
            forwarded: false,
            draft: false,
            status,
            labels: Vec::new(),
            uid: id as u32,
            seq: 0,
            has_attachments,
            thread,
            list_id: None,
        };

        if !label.is_empty() {
            message.labels.push(label.to_string());
        }

        let mut content_state = MessageContent {
            mailer: format!("{MAILER_NAME} compose"),
            to,
            cc,
            bcc,
            message_id: Some(message_id),
            in_reply_to,
            references,
            ..Default::default()
        };
        content_state.parts.push(MessageContentPart {
            content_type: "text/plain".to_string(),
            content: text_body.into_bytes(),
            superseded: html_body.is_some(),
        });
        if let Some(html_body) = html_body {
            content_state.parts.push(MessageContentPart {
                content_type: "text/html".to_string(),
                content: html_body.into_bytes(),
                superseded: false,
            });
        }
        for attachment in &attachments {
            content_state.attachments.push(MessageAttachment {
                filename: Some(attachment.filename.clone()),
                mime_type: attachment.mime_type.clone(),
                size: attachment.size(),
                data: Some(attachment.data.clone()),
                blob_id: None,
                // Everything compose attaches is attached outright; nothing
                // here is referenced by the body.
                inline: false,
                content_id: None,
            });
        }

        let mut mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
        let mut contents = self.contents.lock().expect("contents mutex poisoned");
        contents.insert(id, content_state);

        let entry = mailboxes.entry(mailbox).or_default();
        entry.push(MockMessage { message });
        entry.sort_by_key(|mock| mock.message.sent);

        Ok(())
    }
}

impl MockBackend {
    /// Everything in `mailbox`, oldest first.
    fn list(&self, mailbox: MailboxKind) -> Result<Vec<Message>> {
        let mut messages = {
            let mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
            if mailbox == MailboxKind::Important {
                let mut seen = HashSet::new();
                let mut collected = Vec::new();
                for list in mailboxes.values() {
                    for mock in list {
                        if !mock.message.important {
                            continue;
                        }
                        if seen.insert(mock.message.id) {
                            collected.push(mock.message.clone());
                        }
                    }
                }
                collected
            } else if matches!(mailbox, MailboxKind::Folder(_)) {
                // Including what is somewhere else and has it as a label.
                let is_in = |kind: MailboxKind, message: &Message| {
                    let is_gone = matches!(kind, MailboxKind::Trash | MailboxKind::Spam);
                    kind == mailbox || !is_gone && message.has_label(mailbox)
                };
                mailboxes
                    .iter()
                    .flat_map(|(kind, list)| list.iter().map(|mock| (*kind, &mock.message)))
                    .filter(|(kind, message)| is_in(*kind, message))
                    .map(|(_, message)| message.clone())
                    .collect()
            } else {
                mailboxes
                    .get(&mailbox)
                    .ok_or_else(|| anyhow!("mailbox {mailbox:?} not found"))?
                    .iter()
                    .map(|mock| mock.message.clone())
                    .collect::<Vec<_>>()
            }
        };

        messages.sort_by_key(|msg| msg.sent);
        for (index, message) in messages.iter_mut().enumerate() {
            message.seq = index as u32 + 1;
        }
        Ok(messages)
    }
}

impl MockBackend {
    /// Keep what contains every word of `query`, as part of another or not.
    fn retain_matches(&self, messages: &mut Vec<Message>, query: &str) {
        let terms = search_query::parse(query);
        let contents = self.contents.lock().expect("contents mutex poisoned");
        messages.retain(|message| {
            let mut text = format!("{}\n{}\n", message.sender, message.subject);
            text.push_str(&message.recipients.join("\n"));
            for part in contents.get(&message.id).iter().flat_map(|it| &it.parts) {
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&part.content));
            }
            let text = text.to_lowercase();
            terms.iter().all(|term| term.matches(message, &text))
        });
    }
}

impl MailBackend for MockBackend {
    fn own_addresses(&self) -> Vec<String> {
        vec![DEFAULT_SENDER.to_string()]
    }

    fn has_labels(&self) -> bool {
        true
    }

    fn create_label(&self, name: &str) -> Result<MailboxKind> {
        let label = demo_folder(name);
        let mut mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
        mailboxes.entry(label).or_default();
        Ok(label)
    }

    /// The standard mailboxes and whatever folders hold mail.
    fn list_folders(&self) -> Result<Vec<MailboxKind>> {
        let mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
        let mut folders = MailboxKind::ALL.to_vec();
        folders.extend(
            mailboxes
                .keys()
                .filter(|kind| matches!(kind, MailboxKind::Folder(_))),
        );
        Ok(folders)
    }

    /// Return the current mailbox snapshot and subscribe to future events.
    fn load_mailbox(
        &self,
        mailbox: MailboxKind,
    ) -> Result<(MailboxSnapshot, Receiver<BackendEvent>)> {
        let messages = self.list(mailbox)?;
        let receiver = if mailbox == MailboxKind::Inbox {
            let (sender, receiver) = mpsc::channel();
            {
                let mut guard = self
                    .event_sender
                    .lock()
                    .expect("event sender mutex poisoned");
                *guard = Some(sender);
            }
            receiver
        } else {
            let (_sender, receiver) = mpsc::channel();
            receiver
        };

        let total = messages.len();
        Ok((MailboxSnapshot { total, messages }, receiver))
    }

    /// Fetch the MIME content for an individual message.
    fn load_message(&self, message_id: MessageId) -> Result<MessageContent> {
        let contents = self.contents.lock().expect("contents mutex poisoned");
        contents
            .get(&message_id)
            .cloned()
            .ok_or_else(|| anyhow!("message {message_id} not found"))
    }

    fn search(&self, mailbox: MailboxKind, query: &str) -> Result<Vec<MessageId>> {
        let mut messages = self.list(mailbox)?;
        self.retain_matches(&mut messages, query);
        Ok(messages.iter().map(|message| message.id).collect())
    }

    fn searches_everywhere(&self) -> bool {
        true
    }

    fn search_everywhere(&self, query: &str) -> Result<FoundMessages> {
        let folders: Vec<MailboxKind> = {
            let mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
            let folders = mailboxes.keys().copied();
            folders
                .filter(|folder| !matches!(folder, MailboxKind::Trash | MailboxKind::Spam))
                .collect()
        };
        let mut found = Vec::new();
        for folder in folders {
            let mut messages = {
                let mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
                let messages = mailboxes.get(&folder).into_iter().flatten();
                messages.map(|mock| mock.message.clone()).collect()
            };
            self.retain_matches(&mut messages, query);
            for mut message in messages {
                let is_draft = |label: &String| label == "Draft";
                if !message.has_label(folder) && !message.labels.iter().any(is_draft) {
                    message.labels.insert(0, folder.title().to_string());
                }
                found.push((message, folder));
            }
        }
        found.sort_by_key(|(message, _)| (message.sent, message.id));
        let total = found.len();
        let latest = found.split_off(total.saturating_sub(MAX_FOUND));
        Ok(FoundMessages {
            total,
            messages: latest,
        })
    }

    /// The mock's messages have no source, so this puts one together.
    fn load_raw_message(&self, message_id: MessageId) -> Result<Vec<u8>> {
        let content = self.load_message(message_id)?;
        let message = {
            let mailboxes = self.mailboxes.lock().expect("mailboxes mutex poisoned");
            mailboxes
                .values()
                .flatten()
                .find(|mock| mock.message.id == message_id)
                .map(|mock| mock.message.clone())
                .ok_or_else(|| anyhow!("message {message_id} not found"))?
        };
        source_of(message, content)
    }

    /// Queue actions for the persistent worker thread.
    ///
    /// Actions are appended to the back of the work queue so any previously
    /// submitted or immediate work runs first.  The worker adds jitter (50–500 ms) mimics the round trips that the Gmail backend incurs,
    /// giving the UI a realistic opportunity to render progress.
    fn apply_actions(&self, actions: Vec<Action>) -> Result<Receiver<ActionStatus>> {
        let (tx, rx) = mpsc::channel();
        let (lock, cvar) = &*self.work_queue;
        let mut queue = lock.lock().expect("work queue mutex poisoned");
        for action in actions {
            queue.push_back(WorkItem {
                action,
                result_tx: tx.clone(),
            });
        }
        cvar.notify_one();
        Ok(rx)
    }

    /// Queue actions at the front so they execute before pending scheduled work.
    fn apply_immediate_actions(&self, actions: Vec<Action>) -> Result<Receiver<ActionStatus>> {
        let (tx, rx) = mpsc::channel();
        let (lock, cvar) = &*self.work_queue;
        let mut queue = lock.lock().expect("work queue mutex poisoned");
        for (i, action) in actions.into_iter().enumerate() {
            queue.insert(
                i,
                WorkItem {
                    action,
                    result_tx: tx.clone(),
                },
            );
        }
        cvar.notify_one();
        Ok(rx)
    }

    fn send_message(&self, message: OutgoingMessage) -> Result<()> {
        self.store_composed_message(message, MailboxKind::Sent, MessageStatus::Read, "Sent")
    }

    fn save_draft(&self, message: OutgoingMessage) -> Result<()> {
        self.store_composed_message(message, MailboxKind::Drafts, MessageStatus::New, "Draft")
    }
}

fn source_of(message: Message, content: MessageContent) -> Result<Vec<u8>> {
    let text = |content_type: &str| {
        let part = content
            .parts
            .iter()
            .find(|part| part.content_type.starts_with(content_type))?;
        Some(String::from_utf8_lossy(&part.content).into_owned())
    };
    let (plain, html) = (text("text/plain"), text("text/html"));
    let attachments = content
        .attachments
        .into_iter()
        .map(|attachment| OutgoingAttachment {
            filename: attachment.filename.unwrap_or_default(),
            mime_type: attachment.mime_type,
            data: attachment.data.unwrap_or_default(),
        })
        .collect();

    let nobody: Mailbox = DEFAULT_SENDER.parse()?;
    let mut builder = lettre::Message::builder()
        .message_id(Some(format!("<{}@mock.example>", message.id)))
        .date(message.sent.into())
        .from(message.sender.parse().unwrap_or_else(|_| nobody.clone()))
        .subject(message.subject);
    // One is needed for the message to be built at all.
    let recipients: Vec<_> = message
        .recipients
        .iter()
        .filter_map(|recipient| recipient.parse().ok())
        .collect();
    for recipient in match recipients.is_empty() {
        true => vec![nobody],
        false => recipients,
    } {
        builder = builder.to(recipient);
    }
    let body = build_compose_body(
        plain.unwrap_or_default(),
        html,
        attachments,
        &Protection::default(),
    )?;
    Ok(body.finish(builder)?.formatted())
}

/// A folder of the demo account's own, named as it would be on a server.
fn demo_folder(name: &str) -> MailboxKind {
    MailboxKind::Folder(Folder::intern(name, name))
}

fn generate_mock_attachments(rng: &mut SimpleRng) -> Vec<MessageAttachment> {
    let mut attachments = Vec::new();

    if rng.one_in(3) {
        let count = rng.gen_range_usize_inclusive(1, 3);
        for _ in 0..count {
            let (filename, mime_type) =
                ATTACHMENT_TEMPLATES[rng.gen_range_usize(0..ATTACHMENT_TEMPLATES.len())];
            let data = mock_attachment_payload(filename, mime_type, mock_attachment_size(rng));
            attachments.push(MessageAttachment {
                filename: Some(filename.to_string()),
                mime_type: mime_type.to_string(),
                // Always the real byte count: a listed size the save dialog
                // then contradicts by writing a 90-byte file is worse demo
                // data than a small attachment.
                size: data.len(),
                data: Some(data),
                blob_id: None,
                inline: false,
                content_id: None,
            });
        }
    }

    // The signature logo an HTML mail references as `cid:…`.  It earns the
    // message no `@` in the list, but `S` still offers it -- which is the whole
    // distinction, and worth having in the demo mailbox to look at.
    if rng.one_in(3) {
        let (filename, mime_type) = INLINE_TEMPLATE;
        let data = mock_attachment_payload(filename, mime_type, mock_attachment_size(rng));
        attachments.push(MessageAttachment {
            filename: Some(filename.to_string()),
            mime_type: mime_type.to_string(),
            size: data.len(),
            data: Some(data),
            blob_id: None,
            inline: true,
            content_id: None,
        });
    }

    attachments
}

/// Sizes are deliberately modest -- every generated message is held in memory,
/// so the multi-megabyte figures the templates suggest would cost hundreds of
/// megabytes for a demo mailbox.
fn mock_attachment_size(rng: &mut SimpleRng) -> usize {
    rng.gen_range_usize(2_000..120_000)
}

/// Filler bytes of exactly `size` length, so what the UI lists is what a save
/// actually writes.
fn mock_attachment_payload(filename: &str, mime_type: &str, size: usize) -> Vec<u8> {
    const FILLER: &[u8] = b"elma mock attachment payload -- not a real file. ";

    let mut data = format!(
        "This is a placeholder payload for the mock attachment '{filename}' ({mime_type}, {size} bytes).\n"
    )
    .into_bytes();
    while data.len() < size {
        let take = (size - data.len()).min(FILLER.len());
        data.extend_from_slice(&FILLER[..take]);
    }
    // ASCII throughout, so truncating a long header cannot split a character.
    data.truncate(size);
    data
}

fn mock_message_id(id: MessageId) -> String {
    format!("{id}@example.com")
}

/// A message to be answered, and the text to quote from it.
struct Answered {
    message: Message,
    text: String,
}

/// One of the latest messages for the next one to answer, or none.
fn pick_answered(
    inbox: &[MockMessage],
    contents: &HashMap<MessageId, MessageContent>,
    rng: &mut SimpleRng,
) -> Option<Answered> {
    let recent = inbox.len().min(12);
    if recent == 0 || !rng.one_in(3) {
        return None;
    }
    let back = rng.gen_range_usize_inclusive(1, recent);
    let message = inbox[inbox.len() - back].message.clone();
    let parts = &contents.get(&message.id)?.parts;
    let plain = parts
        .iter()
        .find(|part| part.content_type == "text/plain")?;
    let text = String::from_utf8_lossy(&plain.content).into_owned();
    Some(Answered { message, text })
}

/// What a message says, and who says it.
struct Mail {
    sender: String,
    subject: String,
    plain: String,
    /// Without it, the message is plain text only.
    html: Option<String>,
}

fn patch() -> Mail {
    Mail {
        sender: person("Jordan Klein"),
        subject: "[PATCH] Only fold long threads".to_string(),
        plain: include_str!("mock/patch.txt").to_string(),
        html: None,
    }
}

/// An answer to [`patch`].
fn review() -> Mail {
    Mail {
        sender: person("Riley Nguyen"),
        subject: format!("Re: {}", patch().subject),
        plain: include_str!("mock/review.txt").to_string(),
        html: None,
    }
}

fn alert() -> Mail {
    Mail {
        sender: "Mock Monitoring <alerts@mock.example>".to_string(),
        subject: "[Alert] Disk almost full on db-2".to_string(),
        plain: include_str!("mock/alert.txt").to_string(),
        html: Some(include_str!("mock/alert.html").to_string()),
    }
}

fn random_mail(answered: Option<&Answered>, rng: &mut SimpleRng) -> Mail {
    let subject = match answered {
        Some(Answered { message, .. }) if message.subject == patch().subject => return review(),
        Some(Answered { message, .. }) if message.subject.starts_with("Re: ") => {
            message.subject.clone()
        }
        Some(Answered { message, .. }) => format!("Re: {}", message.subject),
        None if rng.one_in(25) => return patch(),
        None if rng.one_in(25) => return alert(),
        None => generate_subject(rng),
    };
    let name = generate_name(rng);
    let sender = person(&name);
    match answered {
        Some(answered) if !rng.one_in(3) => Mail {
            sender,
            subject,
            plain: random_answer(answered, &name, rng),
            html: None,
        },
        _ => {
            let (plain, html) = random_body(&name, rng);
            Mail {
                sender,
                subject,
                plain,
                html: Some(html),
            }
        }
    }
}

fn new_random_message(
    id: MessageId,
    sent: OffsetDateTime,
    answered: Option<Answered>,
    rng: &mut SimpleRng,
) -> (Message, MessageContent) {
    let mail = random_mail(answered.as_ref(), rng);
    let answered = answered.map(|answered| answered.message);
    message_with(id, sent, answered.as_ref(), mail, rng)
}

fn message_with(
    id: MessageId,
    sent: OffsetDateTime,
    answered: Option<&Message>,
    mail: Mail,
    rng: &mut SimpleRng,
) -> (Message, MessageContent) {
    let Mail {
        sender,
        subject,
        plain,
        html,
    } = mail;
    let in_reply_to: Vec<String> = answered
        .and_then(|answered| answered.thread.id.clone())
        .into_iter()
        .collect();
    let references = answered.map_or_else(Vec::new, |answered| answered.thread.ancestors.clone());
    let thread = ThreadIds::new(Some(mock_message_id(id)), references, in_reply_to.clone());
    let list_id = match answered {
        Some(answered) => answered.list_id.clone(),
        None => id.is_multiple_of(4).then(|| MAILING_LIST.to_string()),
    };
    let recipients = generate_recipients(rng);

    let mut content = MessageContent {
        to: recipients.clone(),
        message_id: thread.id.clone(),
        in_reply_to,
        references: thread.ancestors.clone(),
        ..Default::default()
    };
    let is_plain = html.is_none();
    let text_size = plain.len() + html.as_ref().map_or(0, String::len);
    if let Some(html) = html {
        content.parts.push(MessageContentPart {
            content_type: "text/html".to_string(),
            content: html.into_bytes(),
            superseded: false,
        });
    }
    content.parts.push(MessageContentPart {
        content_type: "text/plain".to_string(),
        content: plain.into_bytes(),
        superseded: !is_plain,
    });

    let attachments = match is_plain {
        true => Vec::new(),
        false => generate_mock_attachments(rng),
    };
    let attachments_bytes = attachments.iter().map(|att| att.size).sum::<usize>();
    // An embedded image is part of how the message reads, so it does not earn
    // the message a marker in the list -- see LeafPart::role.
    let has_attachments = attachments.iter().any(|attachment| !attachment.inline);
    content.attachments = attachments;

    let size = rng.gen_range_usize(500..3_000) + text_size + attachments_bytes;

    let important = rng.one_in(6);
    let mut labels = Vec::new();
    if important {
        labels.push("Important".to_string());
    }

    let message = Message {
        id,
        sent,
        sender,
        recipients,
        subject,
        size,
        starred: false,
        important,
        answered: false,
        forwarded: false,
        draft: false,
        status: MessageStatus::New,
        labels,
        uid: id as u32,
        seq: 0,
        has_attachments,
        thread,
        list_id,
    };

    update_mailer(&mut content, message.status);
    content.headers = [
        ("From", message.sender.clone()),
        ("To", content.to.join(", ")),
        ("Subject", message.subject.clone()),
        ("X-Mailer", content.mailer.clone()),
    ]
    .map(|(name, value)| (name.to_string(), value))
    .to_vec();
    if let Some(id) = &message.list_id {
        let header = ("List-Id".to_string(), format!("<{id}>"));
        content.headers.push(header);
    }
    (message, content)
}

fn old_random_time(rng: &mut SimpleRng) -> OffsetDateTime {
    OffsetDateTime::now_utc()
        - TimeDuration::hours(rng.gen_range_usize(0..1000) as i64)
        - TimeDuration::minutes(rng.gen_range_usize(0..60) as i64)
}

fn old_random_message(
    id: MessageId,
    sent: OffsetDateTime,
    answered: Option<Answered>,
    rng: &mut SimpleRng,
) -> (Message, MessageContent) {
    let (mut message, mut content) = new_random_message(id, sent, answered, rng);
    message.starred = rng.one_in(10);
    message.answered = rng.one_in(7);
    message.forwarded = rng.one_in(25);
    message.status = MessageStatus::Read;
    if rng.one_in(20) {
        message.status = MessageStatus::New;
        message.starred = false;
        message.answered = false;
        message.forwarded = false;
    }
    update_mailer(&mut content, message.status);
    (message, content)
}

fn update_mailer(content: &mut MessageContent, status: MessageStatus) {
    content.mailer = if status == MessageStatus::New {
        format!("{MAILER_NAME} (unread)")
    } else {
        MAILER_NAME.to_string()
    };
}

fn generate_name(rng: &mut SimpleRng) -> String {
    let first = rng.choose_str(FIRST_NAMES);
    let mut parts = Vec::with_capacity(3);
    parts.push(first.to_string());
    if rng.one_in(20) {
        let middle = rng.choose_str(FIRST_NAMES).chars().next().unwrap_or('A');
        parts.push(format!("{middle}."));
    }
    parts.push(rng.choose_str(LAST_NAMES).to_string());
    parts.join(" ")
}

fn generate_recipients(rng: &mut SimpleRng) -> Vec<String> {
    let count = rng.gen_range_usize_inclusive(1, 3);
    let mut recipients = Vec::with_capacity(count);
    for _ in 0..count {
        recipients.push(person(&generate_name(rng)));
    }
    recipients
}

/// `name` with an address, as the other backends have it.
fn person(name: &str) -> String {
    format!("{name} <{}>", mock_address(name))
}

/// The made-up address behind a generated name: `Sam D. Chen` is
/// `sam.d.chen@mock.example`.
fn mock_address(name: &str) -> String {
    let local: Vec<String> = name
        .split_whitespace()
        .map(|part| part.trim_matches('.').to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    format!("{}@mock.example", local.join("."))
}

fn generate_subject(rng: &mut SimpleRng) -> String {
    let mut subject = rng.choose_str(SUBJECTS).to_string();
    if rng.one_in(5) {
        subject = format!("Re: {subject}");
        if rng.one_in(2) {
            subject = format!("Re: {subject}");
        }
    }
    subject
}

/// The plain text and the HTML of a message from `name`.
fn random_body(name: &str, rng: &mut SimpleRng) -> (String, String) {
    let mut paragraphs = vec![rng.choose_str(GREETINGS)];
    for _ in 0..rng.gen_range_usize_inclusive(2, 4) {
        paragraphs.push(rng.choose_str(PARAGRAPHS));
    }
    let closing = rng.choose_str(CLOSINGS);

    let mut plain = String::new();
    let mut html = "<html><body>".to_string();
    for paragraph in paragraphs {
        plain.push_str(&format!("{}\n\n", wrap(paragraph)));
        html.push_str(&format!("<p>{paragraph}</p>"));
    }
    plain.push_str(&format!("{closing}\n{name}\n"));
    html.push_str(&format!("<p>{closing}<br/>{name}</p></body></html>"));
    (plain, html)
}

/// The plain text of an answer from `name`, below what it is about.
fn random_answer(answered: &Answered, name: &str, rng: &mut SimpleRng) -> String {
    /// What is quoted more often than this is left out.
    const MAX_DEPTH: usize = 3;

    let Answered { message, text } = answered;
    let sender = message.sender.split(" <").next().unwrap_or_default();
    let mut answer = format!("{sender} wrote:\n");
    let quoted = text
        .lines()
        .take_while(|line| *line != "-- ")
        .filter(|line| !line.starts_with(&"> ".repeat(MAX_DEPTH - 1)));
    for line in quoted.collect::<Vec<_>>().join("\n").trim_end().lines() {
        answer.push_str(match line {
            "" => ">",
            _ => "> ",
        });
        answer.push_str(line);
        answer.push('\n');
    }
    let reply = wrap(rng.choose_str(ANSWERS));
    answer.push_str(&format!("\n{reply}\n\n-- \n{name}\n"));
    answer
}

/// `text` in lines that still fit when they are quoted.
fn wrap(text: &str) -> String {
    const WIDTH: usize = 72;

    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let line = lines.last_mut().expect("there is always one");
        if line.is_empty() {
            line.push_str(word);
        } else if line.chars().count() + 1 + word.chars().count() <= WIDTH {
            line.push(' ');
            line.push_str(word);
        } else {
            lines.push(word.to_string());
        }
    }
    lines.join("\n")
}

const FIRST_NAMES: &[&str] = &[
    "Alex", "Casey", "Jordan", "Morgan", "Taylor", "Jamie", "Riley", "Sam", "Drew", "Skyler",
];

const LAST_NAMES: &[&str] = &[
    "Anderson", "Bennett", "Chen", "Diaz", "Edwards", "Fischer", "Garcia", "Hughes", "Iqbal",
    "Jensen", "Klein", "Lopez", "Miller", "Nguyen", "Ortiz",
];

const SUBJECTS: &[&str] = &[
    "Project update: timeline adjustments",
    "Reminder: submit the sprint report",
    "Lunch & learn invitation",
    "Draft agenda for tomorrow's sync",
    "Customer feedback summary",
    "Action required: security checklist",
    "Planning notes for the offsite",
    "Quick question about the release",
    "Design doc review request",
    "Thanks for the presentation yesterday",
];

const GREETINGS: &[&str] = &[
    "Hello team,",
    "Hi folks,",
    "Good afternoon,",
    "Hi there,",
    "Hello everyone,",
];

const PARAGRAPHS: &[&str] = &[
    "I wanted to share a short update on the latest mock email generated by the backend. \
     The content is designed to demonstrate how the FTML pager renders HTML documents.",
    "Please take a moment to skim the details below. The mock system rotates through a set \
     of templates so the inbox feels active while we test the UI interactions.",
    "If you spot anything that looks off in the rendered output, feel free to flag it. \
     The goal is to mirror the Go client experience as closely as possible, including colors and keybindings.",
    "This paragraph exists to stretch the pager a little further, just to make sure scrolling \
     continues to feel natural. We also want to see how long messages behave in the mock inbox.",
];

const ANSWERS: &[&str] = &[
    "Works for me, thanks!",
    "Thanks for the update. Could we talk about this on Thursday? I have a few questions, \
     but none of them are urgent.",
    "I had a look, and it all seems fine. Let's go ahead.",
    "Sorry for the late answer. I am out of the office until Monday, and will have a closer \
     look then.",
];

const CLOSINGS: &[&str] = &["Best regards,", "Cheers,", "Thanks!", "See you soon,"];

/// Tiny deterministic RNG used to keep mock timings reproducible.
struct SimpleRng(u64);

impl SimpleRng {
    /// Construct a new generator from a seed.
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Produce the next pseudo-random 32-bit value.
    fn next_u32(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 32) as u32
    }

    /// Return a value uniformly sampled from the half-open `range`.
    fn gen_range_usize(&mut self, range: Range<usize>) -> usize {
        if range.start >= range.end {
            range.start
        } else {
            let span = range.end - range.start;
            range.start + (self.next_u32() as usize % span)
        }
    }

    /// Return a value uniformly sampled from the inclusive range `[start, end]`.
    fn gen_range_usize_inclusive(&mut self, start: usize, end: usize) -> usize {
        if start >= end {
            start
        } else {
            start + (self.next_u32() as usize % (end - start + 1))
        }
    }

    /// Pick an item from `slice`, cycling uniformly.
    fn choose_str<'a>(&mut self, slice: &'a [&'a str]) -> &'a str {
        let idx = self.gen_range_usize(0..slice.len());
        slice[idx]
    }

    fn one_in(&mut self, n: usize) -> bool {
        if n == 0 {
            return true;
        }
        self.gen_range_usize(0..n) == 0
    }
}

fn random_seed() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678_9ABC_DEF0)
        ^ 0xA5A5_A5A5_F0F0_F0F0
}

#[cfg(test)]
mod tests {
    use super::*;
    use mailparse::MailHeaderMap;

    #[test]
    fn mock_attachments_advertise_the_bytes_they_carry() {
        let mut rng = SimpleRng::new(7);
        let mut seen = 0;
        for _ in 0..200 {
            for attachment in generate_mock_attachments(&mut rng) {
                let data = attachment.data.as_ref().expect("mock data is inline");
                assert_eq!(attachment.size, data.len());
                seen += 1;
            }
        }
        assert!(seen > 0, "expected the generator to produce attachments");
    }

    #[test]
    fn mock_attachment_payload_matches_the_requested_size() {
        // Longer than the header, so it pads.
        let padded = mock_attachment_payload("report.pdf", "application/pdf", 4_096);
        assert_eq!(padded.len(), 4_096);
        // Shorter than the header, so it truncates.
        let clipped = mock_attachment_payload("report.pdf", "application/pdf", 12);
        assert_eq!(clipped.len(), 12);
        assert_eq!(&clipped, b"This is a pl");
    }

    /// Drive one action through the queue and the worker, the way the app
    /// does, and wait for the worker to report back.
    fn apply(backend: &MockBackend, action_type: ActionType, message_id: MessageId) {
        let results = backend
            .apply_actions(vec![Action::new(action_type, message_id)])
            .expect("queueing the action");
        let status = results
            .recv_timeout(Duration::from_secs(5))
            .expect("the worker reports back");
        status.result.expect("the action succeeds");
    }

    fn outgoing(subject: &str) -> OutgoingMessage {
        OutgoingMessage {
            to: vec!["someone@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: subject.to_string(),
            text_body: "Body.".to_string(),
            html_body: Some("<p>Body.</p>".to_string()),
            attachments: Vec::new(),
            ..Default::default()
        }
    }

    fn message(id: MessageId) -> Message {
        Message {
            id,
            sent: OffsetDateTime::now_utc(),
            sender: "someone@example.com".to_string(),
            recipients: vec![DEFAULT_SENDER.to_string()],
            subject: "A message".to_string(),
            size: 128,
            starred: false,
            important: false,
            answered: false,
            forwarded: false,
            draft: false,
            status: MessageStatus::Read,
            labels: Vec::new(),
            uid: id as u32,
            seq: 0,
            has_attachments: false,
            thread: ThreadIds::default(),
            list_id: None,
        }
    }

    fn has_label(message: &Message, label: &str) -> bool {
        message
            .labels
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(label))
    }

    /// The end state the JMAP backend spells out as `mailboxIds=[Sent]` and
    /// `keywords=[$seen]`: filed under Sent, already read, and no longer
    /// carrying the draft label it was composed under.
    #[test]
    fn sending_files_the_copy_under_sent_as_read_and_not_a_draft() {
        let backend = MockBackend::empty();

        backend
            .send_message(outgoing("Two attachments"))
            .expect("sending succeeds");

        let sent = backend.messages_in(MailboxKind::Sent);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].subject, "Two attachments");
        assert_eq!(sent[0].status, MessageStatus::Read);
        assert!(has_label(&sent[0], "Sent"));
        assert!(
            !has_label(&sent[0], "Draft"),
            "a sent message must not still look like a draft: {:?}",
            sent[0].labels
        );
        assert!(backend.messages_in(MailboxKind::Drafts).is_empty());
    }

    #[test]
    fn saving_a_draft_files_it_under_drafts_and_leaves_sent_alone() {
        let backend = MockBackend::empty();

        backend
            .save_draft(outgoing("Still writing"))
            .expect("saving succeeds");

        let drafts = backend.messages_in(MailboxKind::Drafts);
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].status, MessageStatus::New);
        assert!(has_label(&drafts[0], "Draft"));
        assert!(backend.messages_in(MailboxKind::Sent).is_empty());
    }

    #[test]
    fn a_saved_draft_loads_with_every_recipient_where_it_was() {
        let backend = MockBackend::empty();
        let draft = OutgoingMessage {
            cc: vec!["\"Doe, Jane\" <jane@example.com>".to_string()],
            bcc: vec!["boss@example.com".to_string()],
            ..outgoing("Still writing")
        };
        backend.save_draft(draft).expect("saving succeeds");

        let id = backend.messages_in(MailboxKind::Drafts)[0].id;
        let content = backend.load_message(id).expect("the draft loads");
        assert_eq!(content.to, ["someone@example.com"]);
        assert_eq!(content.cc, ["\"Doe, Jane\" <jane@example.com>"]);
        assert_eq!(content.bcc, ["boss@example.com"]);
    }

    /// Un-starring is the action that stayed broken against FastMail for as
    /// long as the JMAP backend patched `keywords/$flagged` to `false`.
    #[test]
    fn unstarring_clears_the_star_and_drops_its_label() {
        let backend = MockBackend::empty();
        let mut starred = message(1);
        starred.starred = true;
        starred.labels = vec!["Starred".to_string()];
        backend.insert(MailboxKind::Starred, starred);

        apply(&backend, ActionType::MarkAsUnstarred, 1);

        let messages = backend.messages_in(MailboxKind::Starred);
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].starred);
        assert!(
            !has_label(&messages[0], "Starred"),
            "the label outlived the star: {:?}",
            messages[0].labels
        );
    }

    #[test]
    fn unmarking_important_clears_the_flag_and_drops_its_label() {
        let backend = MockBackend::empty();
        let mut important = message(2);
        important.important = true;
        important.labels = vec!["Important".to_string()];
        backend.insert(MailboxKind::Important, important);

        apply(&backend, ActionType::MarkAsUnimportant, 2);

        let messages = backend.messages_in(MailboxKind::Important);
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].important);
        assert!(!has_label(&messages[0], "Important"));
    }

    /// The third caller of the keyword-clearing path: back to the inbox, and
    /// unread again.
    #[test]
    fn moving_back_to_the_inbox_unread_restores_the_new_status() {
        let backend = MockBackend::empty();
        let mut archived = message(3);
        archived.labels = vec!["Archive".to_string()];
        backend.insert(MailboxKind::Archive, archived);

        apply(&backend, ActionType::MoveToInboxUnread, 3);

        assert!(backend.messages_in(MailboxKind::Archive).is_empty());
        let inbox = backend.messages_in(MailboxKind::Inbox);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].status, MessageStatus::New);
        assert!(!has_label(&inbox[0], "Archive"));
    }

    #[test]
    fn a_labelled_message_is_listed_in_both_places() {
        let backend = MockBackend::empty();
        let receipts = demo_folder("Receipts");
        backend.insert(receipts, message(1));
        backend.insert(MailboxKind::Inbox, message(2));
        let listed = || {
            let (snapshot, _events) = backend.load_mailbox(receipts).expect("the folder");
            let mut ids: Vec<_> = snapshot.messages.iter().map(|msg| msg.id).collect();
            ids.sort_unstable();
            ids
        };

        apply(&backend, ActionType::AddLabel(receipts), 2);
        assert_eq!(listed(), [1, 2]);
        let inbox = backend.messages_in(MailboxKind::Inbox);
        assert_eq!(inbox[0].labels, ["Receipts"]);

        apply(&backend, ActionType::RemoveLabel(receipts), 2);
        assert_eq!(listed(), [1]);
        let inbox = backend.messages_in(MailboxKind::Inbox);
        assert!(inbox[0].labels.is_empty());
    }

    #[test]
    fn marking_as_read_leaves_the_message_where_it_is() {
        let backend = MockBackend::empty();
        let mut unread = message(4);
        unread.status = MessageStatus::New;
        backend.insert(MailboxKind::Inbox, unread);

        apply(&backend, ActionType::MarkAsRead, 4);

        let inbox = backend.messages_in(MailboxKind::Inbox);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].status, MessageStatus::Read);
    }

    #[test]
    fn every_demo_message_has_a_source() {
        let backend = MockBackend::demo();
        for message in backend.messages_in(MailboxKind::Inbox) {
            let raw = backend.load_raw_message(message.id).expect("the source");
            let parsed = mailparse::parse_mail(&raw).expect("parsing the source");
            let subject = parsed.headers.get_first_value("Subject");
            assert_eq!(subject.as_deref(), Some(message.subject.as_str()));
            let address = message.sender.split(['<', '>']).nth(1).expect("an address");
            let sender = parsed.headers.get_first_value("From").unwrap();
            assert!(sender.contains(address), "{sender}: {}", message.sender);
        }
    }

    #[test]
    fn the_demo_has_one_of_each_kind_of_mail() {
        let backend = MockBackend::demo();
        let inbox = backend.messages_in(MailboxKind::Inbox);
        let [patch, review, alert] = [patch(), review(), alert()].map(|mail| {
            let message = inbox.iter().find(|it| it.subject == mail.subject);
            let message = message.expect("it is in the inbox");
            let content = backend.load_message(message.id).unwrap();
            assert_eq!(
                content.parts.len(),
                1 + usize::from(mail.html.is_some()),
                "{}",
                mail.subject
            );
            message
        });
        let answered = review.thread.ancestors.last();
        let answered = inbox.iter().find(|it| it.thread.id.as_ref() == answered);
        assert_eq!(answered.expect("the patch").subject, patch.subject);
        assert!(alert.thread.ancestors.is_empty());
    }

    #[test]
    fn an_answer_quotes_what_it_is_about() {
        let answered = Answered {
            message: Message {
                sender: person("Sam Chen"),
                ..message(1)
            },
            text: "Ada wrote:\n> Me too.\n> > No.\n\nYes.\n\n-- \nSam\n".to_string(),
        };
        let answer = random_answer(&answered, "Drew Diaz", &mut SimpleRng::new(1));
        let quote = "Sam Chen wrote:\n> Ada wrote:\n> > Me too.\n>\n> Yes.\n\n";
        assert!(answer.starts_with(quote), "{answer}");
        assert!(answer.ends_with("\n\n-- \nDrew Diaz\n"), "{answer}");
    }

    /// Unlike [`ActionType::MoveToInboxUnread`], which brings the message back
    /// from wherever it is.
    #[test]
    fn marking_as_unread_leaves_the_message_where_it_is() {
        let backend = MockBackend::empty();
        let mut archived = message(5);
        archived.labels = vec!["Archive".to_string()];
        backend.insert(MailboxKind::Archive, archived);

        apply(&backend, ActionType::MarkAsUnread, 5);

        assert!(backend.messages_in(MailboxKind::Inbox).is_empty());
        let archive = backend.messages_in(MailboxKind::Archive);
        assert_eq!(archive.len(), 1);
        assert_eq!(archive[0].status, MessageStatus::New);
    }

    #[test]
    fn a_search_reads_the_text_as_well() {
        let backend = MockBackend::empty();
        backend.save_draft(outgoing("Plan")).unwrap();
        backend.save_draft(outgoing("Other")).unwrap();
        let found = |query: &str| backend.search(MailboxKind::Drafts, query).unwrap().len();
        let drafts = backend.messages_in(MailboxKind::Drafts);
        let content = backend.load_message(drafts[0].id).unwrap();
        let text = String::from_utf8_lossy(&content.parts[0].content).into_owned();
        assert_eq!(found(&text), 2);
        assert_eq!(found(&format!("PLAN {text}")), 1);
        assert_eq!(found("nowhere"), 0);
        assert!(
            backend
                .search(MailboxKind::Inbox, "plan")
                .unwrap()
                .is_empty()
        );
    }
}
