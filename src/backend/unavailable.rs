//! What stands in for an account that cannot be used the way it is configured.

use std::sync::mpsc::Receiver;

use anyhow::{Result, anyhow};

use crate::model::{Action, MailboxKind, MessageContent, MessageId};

use super::{ActionStatus, BackendEvent, MailBackend, MailboxSnapshot, OutgoingMessage};

/// An account that answers everything with the reason it does not work.
///
/// That way it is listed next to the others, and opening it tells what to do
/// about it, in place of its mail.
pub struct UnavailableBackend {
    reason: String,
}

impl UnavailableBackend {
    pub fn new(reason: String) -> Self {
        Self { reason }
    }

    fn refuse<T>(&self) -> Result<T> {
        Err(anyhow!("{}", self.reason))
    }
}

impl MailBackend for UnavailableBackend {
    fn load_mailbox(
        &self,
        _mailbox: MailboxKind,
    ) -> Result<(MailboxSnapshot, Receiver<BackendEvent>)> {
        self.refuse()
    }

    fn load_message(&self, _message_id: MessageId) -> Result<MessageContent> {
        self.refuse()
    }

    fn load_raw_message(&self, _message_id: MessageId) -> Result<Vec<u8>> {
        self.refuse()
    }

    fn search(&self, _mailbox: MailboxKind, _query: &str) -> Result<Vec<MessageId>> {
        self.refuse()
    }

    fn apply_actions(&self, _actions: Vec<Action>) -> Result<Receiver<ActionStatus>> {
        self.refuse()
    }

    fn send_message(&self, _message: OutgoingMessage) -> Result<()> {
        self.refuse()
    }

    fn save_draft(&self, _message: OutgoingMessage) -> Result<()> {
        self.refuse()
    }

    fn list_folders(&self) -> Result<Vec<MailboxKind>> {
        self.refuse()
    }
}
