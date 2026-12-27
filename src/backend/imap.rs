//! Backend for mail servers that speak IMAP and SMTP, Gmail among them.
//!
//! The implementation shares the same public contract as the mock backend but runs
//! all network I/O on an internal Tokio runtime.  Actions are processed asynchronously
//! so the terminal UI never blocks while the server applies flag and mailbox updates.
//!
//! What only some servers can do -- Gmail's labels, `MOVE`, `IDLE` -- is in
//! [`Features`], and everything else gets by without.

use super::web::percent_encode;
use crate::{
    backend::{
        ActionStatus, BackendEvent, FAILURES_BEFORE_REPORT, FoundMessages, LeafPart, MAX_FOUND,
        MailBackend, MailboxSnapshot, NotStored, OutgoingMessage,
        mime::{build_compose_message, build_message_content, message_ids},
        retry_backoff,
    },
    cache::{AccountCache, Cache, Position, digest},
    model::{
        Action, ActionType, Folder, MailboxKind, Message, MessageContent, MessageId, MessageStatus,
        ThreadIds,
    },
    search_query::{self, Term},
};
use anyhow::{Context, Result, anyhow};
use async_imap::{
    Session,
    extensions::idle::{Handle as IdleHandle, IdleResponse},
    types::UnsolicitedResponse,
};
use futures::TryStreamExt;
use imap_proto::{
    AttributeValue, BodyContentCommon, BodyContentSinglePart, BodyParams, BodyStructure,
    MailboxDatum, NameAttribute, Response, ResponseCode, Status,
};
use lettre::{
    Message as LettreEmail, SmtpTransport, Transport,
    message::{
        Mailbox as LettreMailbox, Mailboxes as LettreMailboxes,
        header::{Bcc, Headers as LettreHeaders},
    },
    transport::smtp::authentication::Credentials,
};
use mailparse::{self, MailHeaderMap};
use rustls_platform_verifier::ConfigVerifierExt;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ops::RangeBounds,
    pin::Pin,
    str,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use time::OffsetDateTime;
use tokio::time as tokio_time;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    runtime::Runtime,
    sync::{Mutex as AsyncMutex, oneshot},
    task::JoinHandle,
};
use tokio_rustls::TlsConnector;

#[cfg(debug_assertions)]
mod debug_logging {
    use crate::backend::debug_log::{DebugLog, LogKind, REDACTED};
    use std::{
        borrow::Cow,
        io::{self, IoSlice},
        pin::Pin,
        sync::Arc,
        task::{Context, Poll},
    };

    use super::ImapStream;
    use anyhow::Result;
    use tokio::io::ReadBuf;

    /// How many bytes one direction may buffer before an unterminated line is
    /// written out anyway.  Only a server that never sends a newline gets near
    /// this; the cap is here to keep the buffer bounded.
    const MAX_PENDING_BYTES: usize = 64 * 1024;

    fn logger() -> Result<Arc<DebugLog>> {
        DebugLog::global(LogKind::Imap)
    }

    /// Register the account password so it can never reach the trace, no matter
    /// which shape the protocol gives it.
    pub fn register_secret(secret: &str) {
        if let Ok(logger) = logger() {
            logger.register_secret(secret);
        }
    }

    pub fn log_backend_event(label: &str, payload: &str) {
        if let Ok(logger) = logger() {
            logger.log_event("conn#00", label, payload);
        }
    }

    fn log_line(
        logger: &DebugLog,
        connection_id: usize,
        direction: &str,
        line: &str,
        terminated: bool,
    ) {
        let scope = format!("conn#{connection_id:02}");
        if terminated {
            logger.log_event(&scope, direction, &format!("{line} <CRLF>"));
        } else {
            logger.log_event(&scope, direction, line);
        }
    }

    /// Reassembles the byte chunks of one direction into protocol lines.
    ///
    /// A single write is not a protocol line: async-imap sends a command as
    /// several writes -- the tag, a space, the command, the terminating CRLF --
    /// and incoming TLS records break wherever they like.  Redaction that
    /// inspects one chunk in isolation therefore never sees a complete `LOGIN`
    /// command, which is exactly how passwords used to reach the trace in
    /// clear text.  Buffering until the newline arrives hands the redactor
    /// whole lines, and makes the log easier to read as a bonus.
    #[derive(Debug, Default)]
    struct LineAssembler {
        pending: Vec<u8>,
    }

    impl LineAssembler {
        /// Feed `data`, invoking `sink` once per line that is now complete.
        fn push(&mut self, data: &[u8], mut sink: impl FnMut(&str, bool)) {
            self.pending.extend_from_slice(data);
            while let Some(index) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=index).collect();
                let text = String::from_utf8_lossy(&line);
                sink(text.trim_end_matches(['\r', '\n']), true);
            }
            if self.pending.len() >= MAX_PENDING_BYTES {
                self.flush(sink);
            }
        }

        /// Write out whatever is buffered, e.g. when the connection is closing.
        fn flush(&mut self, mut sink: impl FnMut(&str, bool)) {
            if self.pending.is_empty() {
                return;
            }
            let line = std::mem::take(&mut self.pending);
            sink(&String::from_utf8_lossy(&line), false);
        }
    }

    /// Tracks which parts of the IMAP conversation carry credentials.
    ///
    /// Mostly that is a per-line decision, but both ways of authenticating
    /// spill onto the lines that follow: a `LOGIN` argument may be sent as a
    /// literal, so its value arrives on the next line, and `AUTHENTICATE`
    /// starts a SASL exchange in which the client's responses are bare base64
    /// lines.
    #[derive(Debug, Default)]
    struct ImapRedactor {
        /// Client lines still to be swallowed whole because a `LOGIN` literal
        /// announced them.
        pending_literal_lines: usize,
        /// A SASL exchange is in progress: everything the client sends until
        /// the server's tagged response is credential material.
        sasl_active: bool,
    }

    impl ImapRedactor {
        /// Redact one line the client sent.
        fn client_line<'a>(&mut self, line: &'a str) -> Cow<'a, str> {
            if self.pending_literal_lines > 0 {
                self.pending_literal_lines -= 1;
                // The continuation may end in another literal: `LOGIN {5+}`
                // puts the user name on the next line, and the password can
                // follow it as a second literal.
                if ends_with_literal(line) {
                    self.pending_literal_lines += 1;
                }
                return Cow::Borrowed(REDACTED);
            }

            if self.sasl_active {
                // "*" aborts the exchange; anything else is a SASL response.
                return if line.trim() == "*" {
                    Cow::Borrowed(line)
                } else {
                    Cow::Borrowed(REDACTED)
                };
            }

            match split_command(line) {
                Some((command, args_start)) if command.eq_ignore_ascii_case("LOGIN") => {
                    Cow::Owned(self.redact_login(line, args_start))
                }
                Some((command, args_start)) if command.eq_ignore_ascii_case("AUTHENTICATE") => {
                    self.sasl_active = true;
                    Cow::Owned(redact_authenticate(line, args_start))
                }
                _ => Cow::Borrowed(line),
            }
        }

        /// Follow the server side; only the end of a SASL exchange matters.
        fn server_line(&mut self, line: &str) {
            // A continuation ("+ ...") keeps the exchange going, every other
            // response ends it.
            if self.sasl_active && !line.starts_with('+') {
                self.sasl_active = false;
            }
        }

        /// Redact the arguments of `<tag> LOGIN <user> <password>`.
        fn redact_login(&mut self, line: &str, args_start: usize) -> String {
            let args = &line[args_start..];
            // A literal moves the value onto the following line, so hide the
            // rest of this one and swallow that line whole.
            if ends_with_literal(args) {
                self.pending_literal_lines = 1;
                return format!("{}{REDACTED}", &line[..args_start]);
            }
            match skip_imap_token(args) {
                // Everything after the user name is the password.
                Some(password_start) => {
                    format!("{}\"{REDACTED}\"", &line[..args_start + password_start])
                }
                // Unparseable arguments: drop all of them rather than gamble on
                // where the password starts.
                None => format!("{}{REDACTED}", &line[..args_start]),
            }
        }
    }

    /// Split `<tag> <command> <arguments>` into the command and the offset its
    /// arguments start at.
    fn split_command(line: &str) -> Option<(&str, usize)> {
        let tag_end = line.find(' ')?;
        let rest = &line[tag_end + 1..];
        let command_end = rest.find(' ')?;
        Some((&rest[..command_end], tag_end + 1 + command_end + 1))
    }

    /// `<tag> AUTHENTICATE <mechanism> [<initial response>]`: keep the
    /// mechanism, drop the credentials that may ride along with it.
    fn redact_authenticate(line: &str, args_start: usize) -> String {
        let args = &line[args_start..];
        match args.find(' ') {
            Some(mechanism_end) => {
                format!("{}{REDACTED}", &line[..args_start + mechanism_end + 1])
            }
            None => line.to_owned(),
        }
    }

    /// Does the line end in a literal announcement (`{42}` or `{42+}`), meaning
    /// the value itself arrives on the next line?
    fn ends_with_literal(line: &str) -> bool {
        let trimmed = line.trim_end();
        let Some(inner) = trimmed.strip_suffix('}') else {
            return false;
        };
        let Some(brace) = inner.rfind('{') else {
            return false;
        };
        let digits = inner[brace + 1..].trim_end_matches('+');
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    }

    /// Skip one IMAP token (quoted string or atom) and trailing whitespace.
    /// Returns the byte offset where the next token begins.
    fn skip_imap_token(s: &str) -> Option<usize> {
        let trimmed = s.trim_start();
        let leading = s.len() - trimmed.len();
        if let Some(inner) = trimmed.strip_prefix('"') {
            // Quoted string: find the closing quote (skipping escaped chars).
            let mut chars = inner.char_indices();
            loop {
                match chars.next() {
                    Some((_, '\\')) => {
                        chars.next();
                    }
                    Some((i, '"')) => {
                        let token_end = 1 + i + 1;
                        let trailing =
                            trimmed[token_end..].len() - trimmed[token_end..].trim_start().len();
                        return Some(leading + token_end + trailing);
                    }
                    Some(_) => {}
                    None => return None,
                }
            }
        } else {
            // Atom: run until whitespace.
            let end = trimmed.find(' ')?;
            let trailing = trimmed[end..].len() - trimmed[end..].trim_start().len();
            Some(leading + end + trailing)
        }
    }

    #[derive(Debug)]
    pub struct LoggedTlsStream {
        inner: Box<dyn ImapStream>,
        logger: Arc<DebugLog>,
        connection_id: usize,
        outgoing: LineAssembler,
        incoming: LineAssembler,
        redactor: ImapRedactor,
    }

    impl LoggedTlsStream {
        pub fn new(inner: Box<dyn ImapStream>) -> Result<Self> {
            let logger = logger()?;
            let connection_id = logger.allocate_connection_id();
            logger.log_event(
                &format!("conn#{connection_id:02}"),
                "INFO",
                "IMAP connection established",
            );

            Ok(Self {
                inner,
                logger,
                connection_id,
                outgoing: LineAssembler::default(),
                incoming: LineAssembler::default(),
                redactor: ImapRedactor::default(),
            })
        }

        fn log_outgoing(&mut self, data: &[u8]) {
            let Self {
                logger,
                connection_id,
                outgoing,
                redactor,
                ..
            } = self;
            outgoing.push(data, |line, terminated| {
                let line = redactor.client_line(line);
                log_line(logger, *connection_id, "C->S", &line, terminated);
            });
        }

        fn log_incoming(&mut self, data: &[u8]) {
            let Self {
                logger,
                connection_id,
                incoming,
                redactor,
                ..
            } = self;
            incoming.push(data, |line, terminated| {
                redactor.server_line(line);
                log_line(logger, *connection_id, "S->C", line, terminated);
            });
        }
    }

    impl Unpin for LoggedTlsStream {}

    impl Drop for LoggedTlsStream {
        fn drop(&mut self) {
            let Self {
                logger,
                connection_id,
                outgoing,
                incoming,
                redactor,
                ..
            } = self;
            outgoing.flush(|line, terminated| {
                let line = redactor.client_line(line);
                log_line(logger, *connection_id, "C->S", &line, terminated);
            });
            incoming.flush(|line, terminated| {
                log_line(logger, *connection_id, "S->C", line, terminated);
            });
            logger.log_event(
                &format!("conn#{connection_id:02}"),
                "INFO",
                "IMAP connection closed",
            );
        }
    }

    impl tokio::io::AsyncRead for LoggedTlsStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            let before = buf.filled().len();
            match Pin::new(&mut this.inner).poll_read(cx, buf) {
                Poll::Ready(Ok(())) => {
                    let after = buf.filled().len();
                    if after > before {
                        this.log_incoming(&buf.filled()[before..after]);
                    }
                    Poll::Ready(Ok(()))
                }
                other => other,
            }
        }
    }

    impl tokio::io::AsyncWrite for LoggedTlsStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            match Pin::new(&mut this.inner).poll_write(cx, buf) {
                Poll::Ready(Ok(written)) => {
                    if written > 0 {
                        this.log_outgoing(&buf[..written]);
                    }
                    Poll::Ready(Ok(written))
                }
                other => other,
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().inner).poll_flush(cx)
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            match Pin::new(&mut this.inner).poll_write_vectored(cx, bufs) {
                Poll::Ready(Ok(written)) => {
                    if written > 0 {
                        let mut remaining = written;
                        let mut aggregated = Vec::with_capacity(written);
                        for slice in bufs {
                            if remaining == 0 {
                                break;
                            }
                            let take = remaining.min(slice.len());
                            aggregated.extend_from_slice(&slice[..take]);
                            remaining -= take;
                        }
                        this.log_outgoing(&aggregated);
                    }
                    Poll::Ready(Ok(written))
                }
                other => other,
            }
        }

        fn is_write_vectored(&self) -> bool {
            self.inner.is_write_vectored()
        }
    }

    pub fn wrap_stream(stream: Box<dyn ImapStream>) -> Result<LoggedTlsStream> {
        LoggedTlsStream::new(stream)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Push `writes` through the same assemble-then-redact pipeline
        /// `log_outgoing` uses, and collect what would reach the log.
        fn trace_client(writes: &[&str]) -> Vec<String> {
            let mut assembler = LineAssembler::default();
            let mut redactor = ImapRedactor::default();
            let mut logged = Vec::new();
            for write in writes {
                assembler.push(write.as_bytes(), |line, _| {
                    logged.push(redactor.client_line(line).into_owned());
                });
            }
            assembler.flush(|line, _| logged.push(redactor.client_line(line).into_owned()));
            logged
        }

        /// Split `data` into lines the way the logger does.
        fn assemble(chunks: &[&str]) -> Vec<(String, bool)> {
            let mut assembler = LineAssembler::default();
            let mut lines = Vec::new();
            for chunk in chunks {
                assembler.push(chunk.as_bytes(), |line, terminated| {
                    lines.push((line.to_owned(), terminated));
                });
            }
            assembler.flush(|line, terminated| lines.push((line.to_owned(), terminated)));
            lines
        }

        #[test]
        fn redact_login_quoted() {
            let logged = trace_client(&["A001 LOGIN \"user@example.com\" \"s3cret\"\r\n"]);
            assert_eq!(logged[0], r#"A001 LOGIN "user@example.com" "***""#);
        }

        #[test]
        fn redact_login_unquoted() {
            let logged = trace_client(&["A001 LOGIN user@example.com mypassword\r\n"]);
            assert_eq!(logged[0], r#"A001 LOGIN user@example.com "***""#);
            assert!(!logged[0].contains("mypassword"));
        }

        #[test]
        fn redact_login_case_insensitive() {
            let logged = trace_client(&["tag login \"USER\" \"PASS\"\r\n"]);
            assert_eq!(logged[0], r#"tag login "USER" "***""#);
        }

        #[test]
        fn redact_ignores_non_login() {
            assert_eq!(
                trace_client(&["A002 SELECT INBOX\r\n"])[0],
                "A002 SELECT INBOX"
            );
        }

        #[test]
        fn redact_login_with_escaped_quotes_in_username() {
            let logged = trace_client(&["A001 LOGIN \"user\\\"name\" \"pass\"\r\n"]);
            assert!(logged[0].contains(r#""***""#));
            assert!(!logged[0].contains(r#""pass""#));
        }

        #[test]
        fn redact_login_split_across_writes() {
            // This is how the password used to reach the log: async-imap writes
            // the tag, the separator, the command and the trailing CRLF
            // separately, and no single write looks like a LOGIN command.
            let logged = trace_client(&["A0001", " ", r#"LOGIN "user" "s3cret""#, " \r\n"]);

            assert_eq!(logged.len(), 1);
            assert_eq!(logged[0], r#"A0001 LOGIN "user" "***""#);
            assert!(!logged[0].contains("s3cret"));
        }

        #[test]
        fn redact_login_sent_as_literal() {
            // `LOGIN {4+}` announces the arguments on the next line.
            let logged = trace_client(&[
                "A001 LOGIN {4+}\r\n",
                "user \"s3cret\"\r\n",
                "A002 NOOP\r\n",
            ]);
            assert_eq!(logged, vec!["A001 LOGIN ***", "***", "A002 NOOP"]);
        }

        #[test]
        fn redact_login_with_password_as_second_literal() {
            let logged = trace_client(&[
                "A001 LOGIN {4+}\r\n",
                "user {6+}\r\n",
                "s3cret\r\n",
                "A002 NOOP\r\n",
            ]);
            assert!(logged[..3].iter().all(|line| !line.contains("s3cret")));
            assert_eq!(logged[3], "A002 NOOP");
        }

        #[test]
        fn redact_authenticate_initial_response() {
            let logged = trace_client(&["A001 AUTHENTICATE PLAIN AHVzZXIAcGFzc3dvcmQ=\r\n"]);
            assert_eq!(logged[0], "A001 AUTHENTICATE PLAIN ***");
        }

        #[test]
        fn redact_sasl_continuation_lines() {
            let mut redactor = ImapRedactor::default();
            assert_eq!(
                redactor.client_line("A001 AUTHENTICATE XOAUTH2"),
                "A001 AUTHENTICATE XOAUTH2"
            );
            // Everything the client sends now is credential material, until the
            // server answers with something other than a continuation.
            redactor.server_line("+");
            assert_eq!(redactor.client_line("dXNlcj1yb2JAZXhhbXBsZS5jb20B"), "***");
            redactor.server_line("A001 OK user authenticated");
            assert_eq!(
                redactor.client_line("A002 SELECT INBOX"),
                "A002 SELECT INBOX"
            );
        }

        #[test]
        fn assembler_keeps_lines_whole_and_marks_terminators() {
            let lines = assemble(&["* OK Gimap ready\r\n* CAPABILITY IMAP", "4rev1\r\npartial"]);
            assert_eq!(
                lines,
                vec![
                    ("* OK Gimap ready".to_owned(), true),
                    ("* CAPABILITY IMAP4rev1".to_owned(), true),
                    ("partial".to_owned(), false),
                ]
            );
        }
    }
}

#[cfg(not(debug_assertions))]
mod debug_logging {
    use super::ImapStream;

    pub type LoggedTlsStream = Box<dyn ImapStream>;

    pub fn wrap_stream(stream: Box<dyn ImapStream>) -> anyhow::Result<LoggedTlsStream> {
        Ok(stream)
    }

    pub fn log_backend_event(_label: &str, _payload: &str) {}

    pub fn register_secret(_secret: &str) {}
}

use debug_logging::{LoggedTlsStream, log_backend_event, register_secret, wrap_stream};

/// What an IMAP session runs over: TLS, or a bare connection.
trait ImapStream:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + std::fmt::Debug + Send + Unpin
{
}

impl<T> ImapStream for T where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + std::fmt::Debug + Send + Unpin
{
}

type AsyncSession = Session<LoggedTlsStream>;
type AsyncIdleHandle = IdleHandle<LoggedTlsStream>;

const DEFAULT_STARRED_LABEL: &str = "[Gmail]/Starred";
const DEFAULT_IMPORTANT_LABEL: &str = "[Gmail]/Important";
const DEFAULT_ARCHIVE_LABEL: &str = "[Gmail]/All Mail";
const DEFAULT_SPAM_LABEL: &str = "[Gmail]/Spam";
const DEFAULT_SENT_LABEL: &str = "[Gmail]/Sent Mail";
const DEFAULT_DRAFTS_LABEL: &str = "[Gmail]/Drafts";
const DEFAULT_TRASH_LABEL: &str = "[Gmail]/Trash";
const INITIAL_FETCH_LIMIT: u32 = 100;
const BACKFILL_BATCH_SIZE: u32 = 100;
/// How many messages to refresh the flags of at once.  Whoever wants to use the
/// connection meanwhile has to wait for that long.
const REFRESH_BATCH_SIZE: u32 = 500;
const FETCH_MESSAGE_QUERY: &str = "(FLAGS INTERNALDATE RFC822.SIZE ENVELOPE UID BODYSTRUCTURE \
     BODY.PEEK[HEADER.FIELDS (REFERENCES LIST-ID)])";
/// The same for messages that are in the cache.  All that is asked for is what
/// may have changed, which is a tenth of the whole.
const CONFIRM_BATCH_SIZE: u32 = 1000;
/// How often the UIDs of a mailbox are listed until no message is removed in
/// the meantime.
const MAX_LISTING_ATTEMPTS: usize = 5;
/// [`FETCH_MESSAGE_QUERY`] for a message whose BODYSTRUCTURE the parser
/// cannot read.  The message is listed without an attachment marker, and its
/// place in a thread comes from the ENVELOPE alone.
const FETCH_MESSAGE_QUERY_WITHOUT_STRUCTURE: &str = "(FLAGS INTERNALDATE RFC822.SIZE ENVELOPE UID)";
/// What there is to know about a message in the thread of another.  Without
/// its BODYSTRUCTURE, as a single one that the parser cannot read would cost
/// the whole thread.
const FETCH_THREAD_QUERY: &str = "(FLAGS INTERNALDATE RFC822.SIZE ENVELOPE UID X-GM-LABELS \
     BODY.PEEK[HEADER.FIELDS (REFERENCES LIST-ID)])";
/// What there is to know about a match of a search, until the backfill gets to
/// it.  Without its BODYSTRUCTURE, for the same reason.
const FETCH_AHEAD_QUERY: &str = "(FLAGS INTERNALDATE RFC822.SIZE ENVELOPE UID \
     BODY.PEEK[HEADER.FIELDS (REFERENCES LIST-ID)])";
/// How many matches of a search are fetched ahead of the backfill.
const MAX_FETCHED_AHEAD: usize = 500;
/// How many messages are moved with one command.  Whoever wants to use the
/// connection meanwhile has to wait for that long, and so does the progress bar.
const MAX_MOVED_AT_ONCE: usize = 100;
/// Format of the IMAP `INTERNALDATE` attribute (RFC 3501 section 2.3.3).
const INTERNAL_DATE_FORMAT: &str = "%d-%b-%Y %H:%M:%S %z";
/// How many times [`ImapInner::drain_exists`] re-enters
/// [`ImapInner::handle_exists`] before leaving the rest to the IDLE loop.
const MAX_EXISTS_DRAIN_ROUNDS: usize = 4;
/// How many times a backfill run redials *without a batch succeeding in
/// between* before leaving the rest of the mailbox to the next attempt.
const MAX_BACKFILL_RECONNECTS: u32 = 3;
/// How long a backfill run may go without asking the server whether new mail
/// has arrived.  Bounds how late a message shows up while backfill has IDLE
/// switched off.
const NEW_MAIL_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How long dialling, TLS and logging in may take together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the server may leave a command unanswered.
///
/// A connection can stay open while nothing comes back over it -- a network
/// that went away under a sleeping laptop, a captive portal -- and without a
/// limit the command waiting on it holds the session, and everything queued
/// behind the session, for good.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// The same for a search: without an index, the server reads the whole mailbox.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// The slowest a message body may download, or a draft upload, before it
/// counts as stalled: 8 kbit/s.  See [`transfer_timeout`].
const MIN_TRANSFER_RATE: usize = 1024;
/// How long [`ImapInner::pause_idle`] waits for the IDLE task to hand the
/// session back before giving up on it.
const IDLE_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the connection for lookups may go unused before it is not worth
/// trying anymore.  It may well be dead by then, which only a timeout tells.
const LOOKUP_MAX_IDLE: Duration = Duration::from_secs(5 * 60);

/// How often a server without IDLE is asked for news.
const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How the connection to a server is protected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    /// TLS from the first byte.
    Tls,
    /// TLS after asking for it, and no login without.
    StartTls,
    /// Nothing at all: the password can be read along the way.
    None,
}

/// Where a server listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub security: Security,
}

/// An account on an IMAP and an SMTP server.
pub struct ImapConfig {
    /// The address mail is sent from.
    pub email: String,
    /// What recipients see next to the address.
    pub display_name: Option<String>,
    pub imap: Server,
    pub username: String,
    pub password: String,
    pub smtp: Server,
    pub smtp_username: String,
    pub smtp_password: String,
}

/// Where Gmail's mail is, for Google Workspace accounts as well.
const GMAIL_HOST: &str = "imap.gmail.com";

/// The page `view` of the Gmail account `email`.
fn gmail_url(email: &str, view: &str) -> String {
    let account = percent_encode(email);
    format!("https://mail.google.com/mail/?authuser={account}#{view}")
}

/// What Gmail's web interface calls `mailbox`.
fn gmail_folder(mailbox: MailboxKind) -> String {
    let name = match mailbox {
        MailboxKind::Inbox => "inbox",
        MailboxKind::Starred => "starred",
        MailboxKind::Important => "imp",
        MailboxKind::Sent => "sent",
        MailboxKind::Drafts => "drafts",
        MailboxKind::Archive | MailboxKind::AllMail => "all",
        MailboxKind::Spam => "spam",
        MailboxKind::Trash => "trash",
        MailboxKind::Folder(folder) => {
            let label = percent_encode(&folder.name).replace("%20", "+");
            return format!("label/{label}");
        }
    };
    name.to_string()
}

/// What a server can do beyond plain IMAP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Features {
    /// Gmail's extensions, and all that comes with them: folders are labels,
    /// and what is sent is stored by the server.
    gmail: bool,
    /// `UID MOVE` (RFC 6851).
    moves: bool,
    /// `IDLE` (RFC 2177).
    idle: bool,
    /// `UID EXPUNGE` (RFC 4315).
    uid_expunge: bool,
    /// Folders are marked with what they are for (RFC 6154).
    special_use: bool,
    /// The server can tell which flags have changed since the last time
    /// (RFC 7162).  Gmail does so for labels as well, but does not say that it
    /// does.  See [`ImapInner::catch_up`].
    mod_seq: bool,
}

impl Features {
    const GMAIL: Self = Self {
        gmail: true,
        moves: true,
        idle: true,
        uid_expunge: true,
        special_use: true,
        mod_seq: true,
    };
}

/// Ask for TLS on `stream`, up to where the handshake begins.
///
/// This reads a byte at a time.  Whatever someone slips in after the answer
/// goes to the handshake, which fails on it, and never passes for something
/// the server said under encryption.
async fn request_tls(stream: &mut TcpStream) -> Result<()> {
    async fn read_line(stream: &mut TcpStream) -> Result<String> {
        let mut line = Vec::new();
        while !line.ends_with(b"\n") {
            if line.len() > 8192 {
                return Err(anyhow!("the server does not speak IMAP"));
            }
            line.push(stream.read_u8().await?);
        }
        Ok(String::from_utf8_lossy(&line).trim_end().to_string())
    }

    let greeting = read_line(stream).await.context("reading IMAP greeting")?;
    if !greeting.to_ascii_uppercase().starts_with("* OK") {
        return Err(anyhow!("unexpected IMAP greeting: {greeting}"));
    }
    stream.write_all(b"TLS STARTTLS\r\n").await?;
    loop {
        let line = read_line(stream).await?;
        if let Some(answer) = line.strip_prefix("TLS ") {
            if answer.to_ascii_uppercase().starts_with("OK") {
                return Ok(());
            }
            return Err(anyhow!("the server refuses STARTTLS: {answer}"));
        }
    }
}

/// TLS settings shared by every connection.
///
/// Certificates are checked against the operating system's trust store, so a CA
/// the machine has been told to trust — a corporate TLS-inspecting proxy, an
/// internal CA — works here, and one the machine has revoked stops working.
///
/// Built once. The trust store does not change between connections, and a
/// dropped IDLE session reconnects often enough that loading it each time is
/// pure waste. A failure is not cached: only a successful config is stored, so a
/// platform that was briefly unable to answer gets asked again.
fn tls_config() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();

    if let Some(config) = CONFIG.get() {
        return Ok(Arc::clone(config));
    }

    let config = Arc::new(
        rustls::ClientConfig::with_platform_verifier()
            .context("loading the platform certificate store")?,
    );
    Ok(Arc::clone(CONFIG.get_or_init(|| config)))
}

/// Production backend that communicates with a server over IMAP.
///
/// A small Tokio runtime is embedded inside the struct so the rest of the
/// application can stay synchronous.  All long-running work (IDLE loop, action
/// commits, message downloads) is scheduled onto that runtime.
pub struct ImapBackend {
    inner: Arc<ImapInner>,
}

/// Shared state for the IMAP backend.
///
/// `ImapInner` owns the runtime, caches, and mutable data structures so tasks can
/// coordinate through `Arc` and async locks.
struct ImapInner {
    account: ImapConfig,
    /// What is kept from one run to the next.  See [`ImapInner::recall`] for
    /// how it is kept in step with the server.
    cache: Option<AccountCache>,
    /// What the server said it can do when last connected.
    features: Mutex<Features>,
    runtime: Arc<Runtime>,
    session: AsyncMutex<Option<AsyncSession>>,
    /// See [`Self::look_up`].
    lookup: AsyncMutex<Option<LookupSession>>,
    state: AsyncMutex<SharedState>,
    labels: AsyncMutex<SpecialMailboxes>,
    /// Stands for the names of all of Gmail's labels.  Renaming one changes what
    /// is known of every message that has it.
    label_names: Mutex<String>,
    /// Every folder the account offers, from the same `LIST` that finds the
    /// special ones.  See [`MailBackend::list_folders`].
    folders: AsyncMutex<Vec<MailboxKind>>,
    current_mailbox: AsyncMutex<MailboxKind>,
    events: Mutex<Option<mpsc::Sender<BackendEvent>>>,
    idle_stop: AsyncMutex<Option<oneshot::Sender<()>>>,
    idle_handle: AsyncMutex<Option<JoinHandle<()>>>,
    backfill_handle: AsyncMutex<Option<JoinHandle<()>>>,
    backfill_cancel: AsyncMutex<Option<Arc<AtomicBool>>>,
    /// Set while a backfill run owns the IMAP session.
    ///
    /// Backfill holds IDLE down for its whole run rather than cycling it per
    /// batch, so anything that would ordinarily restart IDLE afterwards -- an
    /// action, say -- has to leave it alone until the run is done.  Without
    /// this the next batch would find the session taken by a fresh IDLE task.
    backfill_active: AtomicBool,
    /// Set once the UI has been told the connection is in trouble, cleared
    /// once it has been told otherwise.
    ///
    /// Shared rather than kept on the IDLE task's stack, because that task does
    /// not outlive the trouble: every action stops it and starts another, and a
    /// replacement holding its own idea of what had been reported would connect
    /// happily and leave the warning standing on screen for good.
    sync_trouble_reported: AtomicBool,
    /// Serialises action processing so that only one [`process_actions`] step
    /// runs at a time.  Without this, concurrent batches (e.g. an immediate
    /// flag-change batch and a regular move batch) can race: one task's
    /// [`start_idle_loop`] may re-take the IMAP session before the other
    /// task's [`apply_action_internal`] can use it.
    action_lock: AsyncMutex<()>,
    /// The `Message-ID` of each result of the last search in all folders.
    found: AsyncMutex<HashMap<MessageId, Option<String>>>,
}

/// Cached view of the open mailbox.
#[derive(Default)]
struct SharedState {
    messages: HashMap<MessageId, StoredMessage>,
    seq_to_id: BTreeMap<u32, MessageId>,
    uid_to_id: HashMap<u32, MessageId>,
    expected_exists: u32,
    /// The messages a search has turned up before the backfill got to them.
    ahead: HashSet<MessageId>,
    /// The mailbox all of this is about, once its first messages are in.
    /// `None` while one is being opened, when there is nothing to reconcile.
    mailbox: Option<MailboxKind>,
    /// The `UIDVALIDITY` the UIDs were handed out under.
    uid_validity: Option<u32>,
    /// Set when a reconnect has left older messages to load or to refresh, for
    /// the next IDLE to start a backfill.
    backfill_due: bool,
    /// When to do so, if not right away.
    backfill_not_before: Option<tokio_time::Instant>,
    /// How many backfills in a row have been given up without getting anywhere.
    failed_backfills: u32,
    /// Messages from this sequence number on have been asked for.  Any that is
    /// missing nevertheless is one the server does not come up with.
    backfill_below: Option<u32>,
    /// Whether the server has refused to hand out some of them, which it may
    /// not do the next time.
    was_refused: bool,
    /// The flags of the messages below this sequence number may have changed
    /// while there was no connection.
    refresh_below: Option<u32>,
    /// Where the list is at once those have been refreshed.
    refreshed_to: Option<Position>,
    /// What all flags and labels in here are at least as new as.
    position: Position,
    /// The name of the mailbox, if it may be cached.
    cached_as: Option<String>,
    /// Messages from the cache by UID, which the server has not confirmed yet.
    /// They are not shown before it has.
    unconfirmed: HashMap<u32, CachedMessage>,
    /// Where the cache is at once the server has confirmed all of them.
    confirmed_to: Option<Position>,
    /// Every UID in the mailbox by sequence number, for as long as there is
    /// anything unconfirmed.
    uids: Vec<u32>,
}

/// What [`SharedState::reconcile`] found to have changed.
#[derive(Debug, Default, PartialEq)]
struct Reconciled {
    /// The messages that are gone.
    removed: Vec<MessageId>,
    /// Whether any message left has a different sequence number now.
    renumbered: bool,
    /// Whether none of the messages is the one it was, whatever its UID.
    starts_over: bool,
}

/// A session with the current mailbox open, and how that mailbox compares to
/// what was known of it.
struct OpenedSession {
    session: AsyncSession,
    /// Its UIDs by sequence number, unless there was nothing to compare.
    uids: Option<Vec<u32>>,
    renumbered: bool,
}

/// A second connection, for looking at folders other than the open one.
struct LookupSession {
    session: AsyncSession,
    last_used: Instant,
}

/// Metadata we retain for every message the server reports.
struct StoredMessage {
    message: Message,
    seq: u32,
    uid: u32,
    /// When the message arrived on the server, as a Unix timestamp.
    arrived: Option<i64>,
}

/// What a server says about a mailbox when it opens it.
#[derive(Debug, Default)]
struct SelectedMailbox {
    exists: u32,
    uid_validity: Option<u32>,
    uid_next: Option<u32>,
    highest_mod_seq: Option<u64>,
    /// Whether the UIDs are only good until the mailbox is closed.
    has_temporary_uids: bool,
}

impl SelectedMailbox {
    /// Whether the server was restored from a backup since it had a message
    /// with the UID `newest` and was at `mod_seq`.
    ///
    /// Numbers only ever go up, unless that happens.  Then they are given out a
    /// second time.
    fn is_restored(&self, newest: u32, mod_seq: Option<u64>) -> bool {
        self.uid_next.is_some_and(|next| next <= newest)
            || matches!((mod_seq, self.highest_mod_seq), (Some(then), Some(now)) if now < then)
    }
}

/// The messages in a mailbox.
struct Listing {
    /// Their UIDs, in the order of the sequence numbers.
    uids: Vec<u32>,
    /// How many there are.  Those that are not in `uids` have arrived since.
    count: u32,
}

/// What can be changed about a message, going by its flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Flags {
    read: bool,
    starred: bool,
    answered: bool,
    forwarded: bool,
    important: bool,
    draft: bool,
}

impl Flags {
    fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let (status, starred, answered, forwarded, important, draft) =
            summarize_flags_from_names(names);
        Self {
            read: status == MessageStatus::Read,
            starred,
            answered,
            forwarded,
            important,
            draft,
        }
    }
}

/// A message as it is kept in the cache.
///
/// Everything but the flags and labels is what RFC 3501 says never changes for a UID.
/// `size` and `arrived` are there to notice if it does.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedMessage {
    sent: i64,
    sender: String,
    recipients: Vec<String>,
    subject: String,
    size: usize,
    has_attachments: bool,
    thread: ThreadIds,
    list_id: Option<String>,
    arrived: Option<i64>,
    flags: Flags,
    /// Only Gmail has any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    labels: Vec<String>,
}

impl CachedMessage {
    fn of(stored: &StoredMessage) -> Self {
        let message = &stored.message;
        Self {
            sent: message.sent.unix_timestamp(),
            sender: message.sender.clone(),
            recipients: message.recipients.clone(),
            subject: message.subject.clone(),
            size: message.size,
            has_attachments: message.has_attachments,
            thread: message.thread.clone(),
            list_id: message.list_id.clone(),
            arrived: stored.arrived,
            flags: Flags {
                read: message.status == MessageStatus::Read,
                starred: message.starred,
                answered: message.answered,
                forwarded: message.forwarded,
                important: message.important,
                draft: message.draft,
            },
            labels: message.labels.clone(),
        }
    }

    /// Take over the flags and labels in `summary`.  Returns whether that makes
    /// any difference.
    fn update(&mut self, summary: &Summary, gmail: bool) -> bool {
        let mut is_changed = false;
        if let Some(labels) = &summary.labels
            && !is_same_set(&self.labels, labels)
        {
            self.labels.clone_from(labels);
            is_changed = true;
        }
        let mut flags = summary.flags.unwrap_or(self.flags);
        if gmail {
            // It is a label there, and never a flag.
            flags.important = has_important_label(&self.labels);
        }
        is_changed |= self.flags != flags;
        self.flags = flags;
        is_changed
    }

    fn into_stored(self, mailbox: MailboxKind, uid: u32, seq: u32) -> StoredMessage {
        StoredMessage {
            message: Message {
                id: message_id(mailbox, uid),
                sent: OffsetDateTime::from_unix_timestamp(self.sent)
                    .unwrap_or(OffsetDateTime::UNIX_EPOCH),
                sender: self.sender,
                recipients: self.recipients,
                subject: self.subject,
                size: self.size,
                starred: self.flags.starred,
                important: self.flags.important,
                answered: self.flags.answered,
                forwarded: self.flags.forwarded,
                draft: self.flags.draft,
                status: if self.flags.read {
                    MessageStatus::Read
                } else {
                    MessageStatus::New
                },
                labels: self.labels,
                uid,
                seq,
                has_attachments: self.has_attachments,
                thread: self.thread,
                list_id: self.list_id,
            },
            seq,
            uid,
            arrived: self.arrived,
        }
    }

    /// Whether this is the message that `summary` is about.  Fails if there is
    /// another one under its UID.
    fn is_same(&self, summary: &Summary) -> Result<bool> {
        if let (Some(known), Some(now)) = (self.arrived, summary.arrived)
            && known != now
        {
            return Err(Unreliable("gives the number of one message to another").into());
        }
        Ok(self.arrived == summary.arrived && Some(self.size) == summary.size)
    }
}

/// What a `FETCH` for less than a whole message comes up with.
#[derive(Debug, Default)]
struct Summary {
    seq: u32,
    uid: Option<u32>,
    flags: Option<Flags>,
    labels: Option<Vec<String>>,
    arrived: Option<i64>,
    size: Option<usize>,
    mod_seq: Option<u64>,
}

/// The server does something it must not, for the cache to be of any use.
#[derive(Debug)]
struct Unreliable(&'static str);

impl std::fmt::Display for Unreliable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server {}", self.0)
    }
}

impl std::error::Error for Unreliable {}

/// A line of `LIST` output.
struct ListedMailbox {
    name: String,
    delimiter: Option<String>,
    attributes: Vec<NameAttribute<'static>>,
}

impl ListedMailbox {
    /// What the server says the mailbox is for.
    fn role(&self, gmail: bool) -> Option<MailboxKind> {
        if has_important_attribute(&self.attributes) {
            return Some(MailboxKind::Important);
        }
        self.attributes
            .iter()
            .find_map(|attribute| match attribute {
                // Everywhere else, this one is a view of all folders, and nothing
                // can be moved into it.
                NameAttribute::All if gmail => Some(MailboxKind::Archive),
                NameAttribute::Archive => Some(MailboxKind::Archive),
                NameAttribute::Trash => Some(MailboxKind::Trash),
                NameAttribute::Junk => Some(MailboxKind::Spam),
                NameAttribute::Flagged => Some(MailboxKind::Starred),
                NameAttribute::Sent => Some(MailboxKind::Sent),
                NameAttribute::Drafts => Some(MailboxKind::Drafts),
                _ => None,
            })
    }

    /// What the mailbox is for going by its name, where the server does not
    /// say.
    fn role_by_name(&self, gmail: bool) -> Option<MailboxKind> {
        let name = self.name.to_ascii_lowercase();
        if gmail {
            // Only correct for English-locale accounts.
            return (name == "important" || name.ends_with("/important"))
                .then_some(MailboxKind::Important);
        }
        if !is_selectable(&self.attributes) {
            return None;
        }
        // Some servers keep every folder below the Inbox.
        let delimiter = self.delimiter.as_deref().unwrap_or("/");
        let name = name
            .strip_prefix("inbox")
            .and_then(|rest| rest.strip_prefix(delimiter))
            .unwrap_or(&name);
        match name {
            "sent" | "sent items" | "sent messages" | "sent mail" => Some(MailboxKind::Sent),
            "drafts" | "draft" => Some(MailboxKind::Drafts),
            "trash" | "deleted items" | "deleted messages" | "bin" => Some(MailboxKind::Trash),
            "junk" | "spam" | "junk e-mail" | "junk email" | "junk mail" => Some(MailboxKind::Spam),
            "archive" | "archives" => Some(MailboxKind::Archive),
            _ => None,
        }
    }
}

/// The names of the account's folders for archive, trash and so on, as far as
/// it has them.
#[derive(Clone, Default)]
struct SpecialMailboxes {
    starred: Option<String>,
    important: Option<String>,
    archive: Option<String>,
    spam: Option<String>,
    sent: Option<String>,
    drafts: Option<String>,
    trash: Option<String>,
}

impl SpecialMailboxes {
    /// The IMAP name of `mailbox`.
    fn name(&self, mailbox: MailboxKind) -> Result<String> {
        let name = match mailbox {
            MailboxKind::Inbox => return Ok("INBOX".to_string()),
            MailboxKind::Folder(folder) => return Ok(folder.id.clone()),
            MailboxKind::Starred => &self.starred,
            MailboxKind::Important => &self.important,
            MailboxKind::Sent => &self.sent,
            MailboxKind::Drafts => &self.drafts,
            MailboxKind::Archive | MailboxKind::AllMail => &self.archive,
            MailboxKind::Spam => &self.spam,
            MailboxKind::Trash => &self.trash,
        };
        name.clone()
            .ok_or_else(|| anyhow!("there is no {mailbox} folder on this account"))
    }

    /// What Gmail calls them in English.
    fn gmail() -> Self {
        let name = |name: &str| Some(name.to_string());
        Self {
            starred: name(DEFAULT_STARRED_LABEL),
            important: name(DEFAULT_IMPORTANT_LABEL),
            archive: name(DEFAULT_ARCHIVE_LABEL),
            spam: name(DEFAULT_SPAM_LABEL),
            sent: name(DEFAULT_SENT_LABEL),
            drafts: name(DEFAULT_DRAFTS_LABEL),
            trash: name(DEFAULT_TRASH_LABEL),
        }
    }

    /// Find them among `listed`: by what the server says they are for, and
    /// for the rest, by the names other programs give them.
    fn find(listed: &[ListedMailbox], gmail: bool) -> Self {
        let mut found = Self::default();
        let by_role = listed.iter().map(|entry| (entry, entry.role(gmail)));
        let by_name = listed
            .iter()
            .map(|entry| (entry, entry.role_by_name(gmail)));
        for (entry, role) in by_role.chain(by_name) {
            let slot = match role {
                Some(MailboxKind::Starred) => &mut found.starred,
                Some(MailboxKind::Important) => &mut found.important,
                Some(MailboxKind::Sent) => &mut found.sent,
                Some(MailboxKind::Drafts) => &mut found.drafts,
                Some(MailboxKind::Archive) => &mut found.archive,
                Some(MailboxKind::Spam) => &mut found.spam,
                Some(MailboxKind::Trash) => &mut found.trash,
                _ => continue,
            };
            slot.get_or_insert_with(|| entry.name.clone());
        }
        if !gmail {
            return found;
        }
        let usual = Self::gmail();
        Self {
            starred: found.starred.or(usual.starred),
            important: found.important.or(usual.important),
            archive: found.archive.or(usual.archive),
            spam: found.spam.or(usual.spam),
            sent: found.sent.or(usual.sent),
            drafts: found.drafts.or(usual.drafts),
            trash: found.trash.or(usual.trash),
        }
    }
}

impl ImapBackend {
    /// Create a backend for a Gmail account.
    pub fn gmail<E, P>(email: E, password: P) -> Result<Self>
    where
        E: Into<String>,
        P: Into<String>,
    {
        let email = email.into();
        let password = password.into();
        let server = |host: &str, port| Server {
            host: host.to_string(),
            port,
            security: Security::Tls,
        };
        Self::with_features(
            ImapConfig {
                imap: server(GMAIL_HOST, 993),
                smtp: server("smtp.gmail.com", 465),
                username: email.clone(),
                password: password.clone(),
                smtp_username: email.clone(),
                smtp_password: password,
                email,
                display_name: None,
            },
            Features::GMAIL,
        )
    }

    /// Create a backend for an account on any server.
    pub fn new(account: ImapConfig) -> Result<Self> {
        Self::with_features(account, Features::default())
    }

    /// A dedicated Tokio runtime is created up front so subsequent operations can
    /// spawn tasks without blocking the caller.
    fn with_features(account: ImapConfig, features: Features) -> Result<Self> {
        let runtime =
            Arc::new(Runtime::new().context("failed to create Tokio runtime for IMAP backend")?);
        let labels = if features.gmail {
            SpecialMailboxes::gmail()
        } else {
            SpecialMailboxes::default()
        };

        Ok(Self {
            inner: Arc::new(ImapInner {
                account,
                cache: None,
                features: Mutex::new(features),
                runtime,
                session: AsyncMutex::new(None),
                lookup: AsyncMutex::new(None),
                state: AsyncMutex::new(SharedState::default()),
                labels: AsyncMutex::new(labels),
                label_names: Mutex::new(String::new()),
                folders: AsyncMutex::new(Vec::new()),
                current_mailbox: AsyncMutex::new(MailboxKind::Inbox),
                events: Mutex::new(None),
                idle_stop: AsyncMutex::new(None),
                idle_handle: AsyncMutex::new(None),
                backfill_handle: AsyncMutex::new(None),
                backfill_cancel: AsyncMutex::new(None),
                backfill_active: AtomicBool::new(false),
                sync_trouble_reported: AtomicBool::new(false),
                action_lock: AsyncMutex::new(()),
                found: AsyncMutex::new(HashMap::new()),
            }),
        })
    }
}

impl ImapBackend {
    /// Send mail as `name <address>`.
    pub fn with_display_name(mut self, name: &str) -> Self {
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        let inner = Arc::get_mut(&mut self.inner).expect("nothing runs yet");
        inner.account.display_name = (!name.is_empty()).then_some(name);
        self
    }

    /// Keep what is loaded from the server in `cache`.
    pub fn with_cache(mut self, cache: &Cache) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("nothing runs yet");
        let Server { host, port, .. } = &inner.account.imap;
        let identity = ["imap", host, &port.to_string()];
        inner.cache = Some(cache.account(&inner.account.username, &identity));
        self
    }
}

impl MailBackend for ImapBackend {
    fn own_addresses(&self) -> Vec<String> {
        vec![self.inner.account.email.clone()]
    }

    /// The folders the last connect listed.
    ///
    /// Asking the server again would mean stopping IDLE for a list that
    /// changes about as often as the user creates a label.
    fn list_folders(&self) -> Result<Vec<MailboxKind>> {
        let folders = self
            .inner
            .runtime
            .block_on(async { self.inner.folders.lock().await.clone() });
        if folders.is_empty() {
            return Err(anyhow!(
                "the folders are not known until the account has connected"
            ));
        }
        Ok(folders)
    }

    fn has_labels(&self) -> bool {
        self.inner.features().gmail
    }

    /// Only being moved takes a message out of a folder.
    fn stays_listed(&self, mailbox: MailboxKind, message: &Message, action: ActionType) -> bool {
        if message_location(message.id).is_none_or(|(folder, _)| folder != mailbox) {
            return false;
        }
        let labels = self.inner.labels.blocking_lock();
        ActionCommand::for_action(action, mailbox, &labels, self.inner.features().gmail)
            .is_ok_and(|commands| !ActionCommand::is_moving(&commands))
    }

    fn create_label(&self, name: &str) -> Result<MailboxKind> {
        if !self.has_labels() {
            return Err(anyhow!("this account has no labels"));
        }
        self.inner.runtime.block_on(self.inner.create_label(name))
    }

    fn has_web_interface(&self) -> bool {
        self.inner
            .account
            .imap
            .host
            .eq_ignore_ascii_case(GMAIL_HOST)
    }

    fn web_url(&self, mailbox: MailboxKind, message: Option<MessageId>) -> Result<Option<String>> {
        if !self.has_web_interface() {
            return Ok(None);
        }
        let email = &self.inner.account.email;
        let Some(message) = message else {
            return Ok(Some(gmail_url(email, &gmail_folder(mailbox))));
        };
        let header_id = self.inner.runtime.block_on(async {
            let listed = {
                let state = self.inner.state.lock().await;
                let stored = state.messages.get(&message);
                stored.map(|stored| stored.message.thread.id.clone())
            };
            match listed {
                Some(header_id) => header_id,
                None => self.inner.found.lock().await.get(&message)?.clone(),
            }
        });
        Ok(header_id.map(|id| {
            // A search leaves out Spam and Trash, unless told otherwise.
            let query = percent_encode(&format!("in:anywhere rfc822msgid:{id}"));
            gmail_url(email, &format!("search/{}", query.replace("%20", "+")))
        }))
    }

    /// Fetch `mailbox` and subscribe to the server's notifications for it.
    fn load_mailbox(
        &self,
        mailbox: MailboxKind,
    ) -> Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
        let (sender, receiver) = mpsc::channel();

        let snapshot = self.inner.runtime.block_on(async {
            // Held while the new folder is opened and cached, so an action
            // still queued from the old folder runs either before the switch or
            // after it, never halfway through.  Taken before IDLE is paused:
            // an action restarts IDLE as it finishes.
            let _actions = self.inner.action_lock.lock().await;
            self.inner.stop_backfill_task().await;
            self.inner.pause_idle().await?;
            // The old folder's list is about to be replaced, so a new
            // connection need not bring it up to date.
            self.inner.state.lock().await.mailbox = None;
            // Only now: while IDLE runs it has the session, and connecting
            // would open a second one next to it.
            self.inner.ensure_connected().await?;

            // Install the new event sender only after the old backfill and idle
            // tasks have fully stopped, so their final events go to the old
            // (now-discarded) channel instead of this new one.
            {
                let mut guard = self.inner.events.lock().unwrap();
                *guard = Some(sender);
            }
            let selected = self.inner.select_mailbox(mailbox).await?;
            let messages = self.inner.refresh_selected_mailbox(&selected).await?;
            // Backfill first: when it has work it claims the session, and
            // `start_idle_loop` then declines rather than starting an IDLE the
            // backfill would immediately have to stop.
            self.inner.start_backfill_if_needed().await?;
            self.inner.start_idle_loop().await?;

            let exists = self.inner.state.lock().await.expected_exists();
            Ok::<_, anyhow::Error>(MailboxSnapshot {
                total: exists as usize,
                messages,
            })
        })?;

        Ok((snapshot, receiver))
    }

    fn load_message(&self, message_id: MessageId) -> Result<MessageContent> {
        let raw = self.load_raw_message(message_id)?;
        let parsed = mailparse::parse_mail(&raw).context("parsing message MIME structure")?;
        build_message_content(&parsed)
    }

    /// Download all of `message_id`.
    fn load_raw_message(&self, message_id: MessageId) -> Result<Vec<u8>> {
        self.inner.runtime.block_on(async {
            // A load that outlived a folder switch.  The UI has stopped waiting
            // for it, so there is no point in interrupting IDLE to fetch it.
            let open = *self.inner.current_mailbox.lock().await;
            let location = message_location(message_id);
            // Unless it is from Gmail's All Mail, where the threads are, and the
            // results of a search.
            if let Some((MailboxKind::Archive, uid)) = location
                && self.inner.features().gmail
                && !(open == MailboxKind::Archive && self.inner.is_listed(message_id).await)
            {
                return self.inner.fetch_archived(uid).await;
            }
            if location.map(|(folder, _)| folder) != Some(open) {
                return Err(anyhow!("message {message_id} is not in {open}"));
            }
            // Being on the list means that the server has it, and what it has
            // under a UID never changes.
            if let Some(raw) = self.inner.cached_content(message_id).await {
                return Ok(raw);
            }

            // Actions pause and restart IDLE as well; one doing so halfway
            // through would take the session away from under the fetch.
            let _actions = self.inner.action_lock.lock().await;
            self.inner.stop_backfill_task().await;
            let raw = async {
                self.inner.pause_idle().await?;
                let fetched = self.inner.fetch_raw(message_id).await;
                match &fetched {
                    // A connection that died unnoticed, as it does while the
                    // machine sleeps, only shows once it is used.
                    Err(err) if is_connection_lost(err) => {
                        log_backend_event(
                            "BACKEND",
                            &format!("opening a message lost the connection; retrying: {err:?}"),
                        );
                        self.inner.fetch_raw(message_id).await
                    }
                    _ => fetched,
                }
            }
            .await;
            if let Ok(raw) = &raw {
                self.inner.cache_content(message_id, raw).await;
            }

            // Whatever came of it, syncing goes on where it was interrupted.
            self.inner.start_backfill_if_needed().await?;
            self.inner.start_idle_loop().await?;
            raw
        })
    }

    /// Gmail knows which messages belong together.  Any other server would have
    /// to search one folder after the other.
    fn load_thread(&self, message_id: MessageId) -> Result<Vec<Message>> {
        if !self.inner.features().gmail {
            return Ok(Vec::new());
        }
        self.inner
            .runtime
            .block_on(self.inner.fetch_thread(message_id))
    }

    fn search(&self, mailbox: MailboxKind, query: &str) -> Result<Vec<MessageId>> {
        self.inner
            .runtime
            .block_on(self.inner.search(mailbox, query))
    }

    /// Any other server searches one folder at a time.
    fn searches_everywhere(&self) -> bool {
        self.inner.features().gmail
    }

    fn search_everywhere(&self, query: &str) -> Result<FoundMessages> {
        self.inner
            .runtime
            .block_on(self.inner.search_everywhere(query))
    }

    /// Schedule a batch of actions on the internal runtime.
    ///
    /// The returned channel yields an [`ActionStatus`] per action,
    /// mirroring the contract defined in [`MailBackend`].
    fn apply_actions(&self, actions: Vec<Action>) -> Result<mpsc::Receiver<ActionStatus>> {
        let (tx, rx) = mpsc::channel();
        let inner = Arc::clone(&self.inner);
        self.inner.runtime.spawn(inner.process_actions(actions, tx));
        Ok(rx)
    }

    fn send_message(&self, message: OutgoingMessage) -> Result<()> {
        let runtime = Arc::clone(&self.inner.runtime);
        let inner = Arc::clone(&self.inner);
        runtime.block_on(async move { inner.send_via_smtp(message).await })
    }

    fn save_draft(&self, message: OutgoingMessage) -> Result<()> {
        let runtime = Arc::clone(&self.inner.runtime);
        let inner = Arc::clone(&self.inner);
        runtime.block_on(async move { inner.save_draft(message).await })
    }
}

impl ImapInner {
    /// Fetch all of `message_id`, connecting first if need be.
    ///
    /// The caller has paused IDLE and backfill.
    async fn fetch_raw(&self, message_id: MessageId) -> Result<Vec<u8>> {
        self.ensure_connected().await?;
        let (uid, size) = {
            let state = self.state.lock().await;
            state
                .messages
                .get(&message_id)
                .map(|stored| (stored.uid, stored.message.size))
                .ok_or_else(|| anyhow!("message {message_id} not found in cache"))?
        };

        let mut session_guard = self.session.lock().await;
        let session = session_guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;

        let loaded = async {
            let raw = fetch_source(session, uid, size).await?;

            let (label_exists, _) = self
                .fetch_labels(session, &format!("UID FETCH {uid}"))
                .await?;
            self.drain_exists(session, label_exists).await?;
            Ok::<_, anyhow::Error>(raw)
        }
        .await;

        retire_if_lost(&mut session_guard, loaded)?
            .ok_or_else(|| anyhow!("message body not returned by server"))
    }

    /// Fetch all of the message with `uid` in All Mail, whatever folder is
    /// open.
    async fn fetch_archived(&self, uid: u32) -> Result<Vec<u8>> {
        let all_mail = self.mailbox_name(MailboxKind::Archive).await?;
        let cache = self.cache.as_ref().filter(|cache| cache.keeps_content());
        let raw = self
            .look_up(async |session| {
                let uid_validity = examine(session, &all_mail).await?;
                let command = format!("UID FETCH {uid} (INTERNALDATE RFC822.SIZE)");
                let found = fetch_each(session, &command, |attrs| {
                    let mut summary = Summary::default();
                    summary.read(attrs);
                    summary.size.map(|size| (summary.arrived, size))
                })
                .await?;
                let (arrived, size) = found.first().copied().unwrap_or_default();
                let kept_at = match (cache, uid_validity, arrived) {
                    (Some(cache), Some(uid_validity), Some(arrived)) => {
                        let path = content_path(&all_mail, uid_validity, uid, arrived, size);
                        Some((cache, path))
                    }
                    _ => None,
                };
                if let Some((cache, path)) = &kept_at
                    && let Some(raw) = cache.content(&path.each_ref().map(String::as_str))
                {
                    return Ok(Some(raw));
                }
                let raw = fetch_source(session, uid, size).await?;
                if let Some((cache, path)) = &kept_at
                    && let Some(raw) = raw.as_ref().filter(|raw| !raw.is_empty())
                {
                    cache.add_content(&path.each_ref().map(String::as_str), raw);
                }
                Ok(raw)
            })
            .await?;
        self.tell_cache_trouble();
        raw.ok_or_else(|| anyhow!("message body not returned by server"))
    }

    /// Everything in the thread of `message_id` that Gmail has in All Mail,
    /// which is all but spam and trash.
    async fn fetch_thread(&self, message_id: MessageId) -> Result<Vec<Message>> {
        let (folder, uid) = message_location(message_id)
            .ok_or_else(|| anyhow!("message {message_id} names no folder"))?;
        // Gmail lets its users hide it from other programs.
        if !self.folders.lock().await.contains(&MailboxKind::Archive) {
            return Ok(Vec::new());
        }
        let folder = self.mailbox_name(folder).await?;
        let all_mail = self.mailbox_name(MailboxKind::Archive).await?;

        let mut messages = self
            .look_up(async |session| {
                examine(session, &folder).await?;
                let command = format!("UID FETCH {uid} (X-GM-THRID)");
                let thread = fetch_each(session, &command, |attrs| {
                    attrs.iter().find_map(|attr| match attr {
                        AttributeValue::GmailThrId(id) => Some(*id),
                        _ => None,
                    })
                })
                .await?;
                let Some(thread) = thread.first() else {
                    return Ok(Vec::new());
                };
                if folder != all_mail {
                    examine(session, &all_mail).await?;
                }
                let uids = bounded(session.uid_search(format!("X-GM-THRID {thread}")))
                    .await
                    .context("searching for the thread")?;
                if uids.is_empty() {
                    return Ok(Vec::new());
                }
                let uids: Vec<u32> = uids.into_iter().collect();
                fetch_from_all_mail(session, &uids).await
            })
            .await?;
        messages.retain(|message| !message.draft);
        messages.sort_by_key(|message| message.uid);
        Ok(messages)
    }

    /// See [`MailBackend::search`].
    ///
    /// The search has a connection of its own, as it can take a while, and
    /// messages can be opened in the meantime.
    async fn search(self: &Arc<Self>, mailbox: MailboxKind, query: &str) -> Result<Vec<MessageId>> {
        let Some(command) = search_command(query, self.features().gmail) else {
            return Ok(Vec::new());
        };
        let name = self.mailbox_name(mailbox).await?;
        let mut uids = self
            .look_up(async |session| {
                examine(session, &name).await?;
                bounded_by(SEARCH_TIMEOUT, run_search(session, &command))
                    .await
                    .with_context(|| format!("searching {mailbox}"))
            })
            .await?;
        uids.sort_unstable_by(|a, b| b.cmp(a));

        // Without this, they turn up later.
        if let Err(err) = self.load_ahead(mailbox, &uids).await {
            log_backend_event("BACKEND", &format!("loading matches failed: {err:?}"));
        }
        Ok(uids.iter().map(|uid| message_id(mailbox, *uid)).collect())
    }

    /// See [`MailBackend::search_everywhere`].
    ///
    /// Gmail has everything but spam and trash in All Mail.
    async fn search_everywhere(&self, query: &str) -> Result<FoundMessages> {
        if !self.features().gmail {
            return Err(anyhow!("this server searches one folder at a time"));
        }
        // Gmail lets its users hide it from other programs.
        if !self.folders.lock().await.contains(&MailboxKind::Archive) {
            return Err(anyhow!(
                "All Mail is hidden, see \"Show in IMAP\" in the label settings of Gmail"
            ));
        }
        let Some(command) = search_command(query, true) else {
            return Ok(FoundMessages::default());
        };
        let all_mail = self.mailbox_name(MailboxKind::Archive).await?;
        let (total, mut messages) = self
            .look_up(async |session| {
                examine(session, &all_mail).await?;
                let mut uids = bounded_by(SEARCH_TIMEOUT, run_search(session, &command))
                    .await
                    .context("searching all folders")?;
                uids.sort_unstable_by(|a, b| b.cmp(a));
                let total = uids.len();
                uids.truncate(MAX_FOUND);
                let mut messages = Vec::new();
                for uids in uids.chunks(BACKFILL_BATCH_SIZE as usize) {
                    messages.extend(fetch_from_all_mail(session, uids).await?);
                }
                Ok((total, messages))
            })
            .await?;
        messages.sort_by_key(|message| message.uid);

        let header_ids = messages.iter().map(|it| (it.id, it.thread.id.clone()));
        *self.found.lock().await = header_ids.collect();
        Ok(FoundMessages {
            total,
            messages: messages
                .into_iter()
                .map(|message| {
                    let folder = main_folder(&message);
                    (message, folder)
                })
                .collect(),
        })
    }

    /// Whether `message_id` is among what is known of the open folder.
    async fn is_listed(&self, message_id: MessageId) -> bool {
        self.state.lock().await.messages.contains_key(&message_id)
    }

    /// List those of `uids`, latest first, that the backfill has yet to get to.
    async fn load_ahead(self: &Arc<Self>, mailbox: MailboxKind, uids: &[u32]) -> Result<()> {
        let _actions = self.action_lock.lock().await;
        let mut missing = {
            let state = self.state.lock().await;
            if state.mailbox != Some(mailbox) {
                return Ok(());
            }
            state.missing_among(uids)
        };
        missing.truncate(MAX_FETCHED_AHEAD);
        if missing.is_empty() {
            return Ok(());
        }

        self.stop_backfill_task().await;
        let loaded = async {
            self.pause_idle().await?;
            self.ensure_connected().await?;
            for uids in missing.chunks(BACKFILL_BATCH_SIZE as usize) {
                self.fetch_ahead(uids).await?;
            }
            Ok(())
        }
        .await;

        self.start_backfill_if_needed().await?;
        self.start_idle_loop().await?;
        loaded
    }

    async fn fetch_ahead(&self, uids: &[u32]) -> Result<()> {
        let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
        let command = format!("UID FETCH {}", uids.join(","));

        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        let fetched = async {
            let mut collected = Vec::new();
            let query = format!("{command} {FETCH_AHEAD_QUERY}");
            let exists = self.fetch_messages(session, &query, &mut collected).await?;
            let ids: Vec<MessageId> = collected.iter().map(|it| it.message.id).collect();
            {
                let mut state = self.state.lock().await;
                for stored in collected {
                    state.insert_ahead(stored);
                }
            }
            let (label_exists, _) = self.fetch_labels(session, &command).await?;
            self.drain_exists(session, max_exists(exists, label_exists))
                .await?;
            Ok(ids)
        }
        .await;
        let ids = retire_if_lost(&mut guard, fetched)?;

        let state = self.state.lock().await;
        for stored in ids.iter().filter_map(|id| state.messages.get(id)) {
            self.emit_event(BackendEvent::NewMessage(stored.message.clone()));
        }
        Ok(())
    }

    /// Labels are folders to Gmail, and any connection will do to make one.
    async fn create_label(&self, name: &str) -> Result<MailboxKind> {
        let id = encode_mailbox_name(name);
        self.look_up(async |session| {
            bounded(session.create(&id))
                .await
                .with_context(|| format!("creating {name}"))
        })
        .await?;
        let label = MailboxKind::Folder(Folder::intern(&id, name));
        self.folders.lock().await.push(label);
        Ok(label)
    }

    /// Run `work` on a connection of its own, which opens folders read-only.
    ///
    /// The main one stays where it is, in the open folder: going elsewhere for
    /// every message that is read would interrupt IDLE and backfill, and take
    /// catching up with the open folder each time.
    ///
    /// The connection is kept for the next time.  If it turns out to have been
    /// lost since, `work` runs again on a new one.
    async fn look_up<T>(&self, work: impl AsyncFn(&mut AsyncSession) -> Result<T>) -> Result<T> {
        let mut slot = self.lookup.lock().await;
        if slot
            .as_ref()
            .is_some_and(|lookup| lookup.last_used.elapsed() > LOOKUP_MAX_IDLE)
        {
            *slot = None;
        }
        loop {
            let (mut lookup, is_new) = match slot.take() {
                Some(lookup) => (lookup, false),
                None => {
                    let session = self.log_in().await?;
                    let last_used = Instant::now();
                    (LookupSession { session, last_used }, true)
                }
            };
            let result = work(&mut lookup.session).await;
            match result {
                Err(err) if is_connection_lost(&err) => {
                    if is_new {
                        return Err(err);
                    }
                }
                result => {
                    // Nobody reads these, and there is only so much room.
                    while lookup.session.unsolicited_responses.try_recv().is_ok() {}
                    lookup.last_used = Instant::now();
                    *slot = Some(lookup);
                    return result;
                }
            }
        }
    }

    /// Ensure we have an authenticated IMAP session ready to use.
    async fn ensure_connected(&self) -> Result<()> {
        let mut guard = self.session.lock().await;
        if guard.is_some() {
            return Ok(());
        }

        // The session is readied while the lock is still held, and only then
        // put where others can take it.  Handed over straight after LOGIN, it
        // went to whoever asked first -- an action, say, while a backfill was
        // reconnecting -- and that one sent its UID STORE to a session that
        // had no mailbox open yet, which Gmail answers with "BAD … not allowed
        // now".  A session that fails on the way is dropped rather than kept
        // half ready; the next caller dials afresh.
        let OpenedSession {
            mut session, uids, ..
        } = self.open_session().await?;
        if let Some(uids) = uids {
            let missed = self
                .drain_exists(&mut session, Some(uids.len() as u32))
                .await;
            tolerate("fetching mail missed while disconnected", missed)?;
        }
        *guard = Some(session);
        Ok(())
    }

    /// Bring the cached list in line with the open mailbox, which may have
    /// changed in any way since the list was last known to be right.
    ///
    /// Messages that are gone are reported as deleted, and the rest take the
    /// sequence numbers the server counts them by now.  New messages are left
    /// to the caller to fetch, with [`Self::drain_exists`] and the length of
    /// the returned list, which is every UID in the mailbox in order.
    async fn reconcile(
        &self,
        session: &mut AsyncSession,
        selected: &SelectedMailbox,
    ) -> Result<Option<(Vec<u32>, Reconciled)>> {
        let open = *self.current_mailbox.lock().await;
        if self.state.lock().await.mailbox != Some(open) {
            return Ok(None);
        }

        let mut listing = Listing {
            uids: Vec::new(),
            count: selected.exists,
        };
        self.list_uids(session, &mut listing).await?;
        let Listing { uids, count } = listing;
        if uids.is_empty() && count > 0 {
            return Err(anyhow!("the server lists no messages in {open}"));
        }

        let now = self.position_of(selected);
        let (reconciled, recent, since) = {
            let mut state = self.state.lock().await;
            let reconciled = state.reconcile(&uids, selected);
            if reconciled.starts_over {
                state.position = now.clone();
            }
            if reconciled.starts_over
                && let Some(cache) = &self.cache
                && let (Some(name), Some(uid_validity)) = (&state.cached_as, state.uid_validity)
            {
                cache.remove_content(&[&digest(name)]);
                cache.begin_folder(name, uid_validity, &now);
            }
            let end = state.expected_exists();
            let known = state.messages.len() as u32;
            let start = end + 1 - known.min(INITIAL_FETCH_LIMIT).min(end);
            let oldest = state.loaded(..).next();
            let recent = oldest.map(|oldest| (oldest, start, end));
            let position = &state.position;
            let since = position
                .mod_seq
                .filter(|_| position.label_names == now.label_names);
            (reconciled, recent, since)
        };
        log_backend_event(
            "BACKEND",
            &format!(
                "reconciled {open}: {} messages, {} removed",
                uids.len(),
                reconciled.removed.len()
            ),
        );
        for id in &reconciled.removed {
            self.emit_event(BackendEvent::MessageDeleted(*id));
        }

        // Flags and labels as well: for the messages most likely to be looked
        // at, and for all others if the server knows which have changed.  If it
        // does not, the backfill asks for those, as that may take a while.
        if let Some((oldest, start, end)) = recent {
            let mut is_complete = start <= oldest;
            if let Some(since) = since
                && !is_complete
            {
                let labels = self.labels_item();
                let command = format!("FETCH 1:{end} (UID FLAGS{labels}) (CHANGEDSINCE {since})");
                let refreshed = self.run_for_outcome(session, &command).await;
                let refreshed = refreshed.and_then(|(_, outcome)| outcome);
                is_complete = refreshed.is_ok();
                tolerate("refreshing changed flags", refreshed)?;
            }
            {
                let mut state = self.state.lock().await;
                state.refresh_below = (!is_complete).then_some(start);
                state.backfill_due |= !is_complete;
            }
            let refreshed = self.refresh_flags(session, start, end).await;
            let refreshed = refreshed.and_then(|(_, outcome)| outcome);
            if refreshed.is_ok() {
                let mut state = self.state.lock().await;
                if is_complete {
                    state.position = now;
                } else {
                    state.refreshed_to = Some(now);
                }
            }
            tolerate("refreshing flags", refreshed)?;
        }

        Ok(Some((uids, reconciled)))
    }

    /// Where the mailbox `selected` is at.
    fn position_of(&self, selected: &SelectedMailbox) -> Position {
        Position {
            mod_seq: selected.highest_mod_seq,
            label_names: self.label_names.lock().unwrap().clone(),
        }
    }

    /// What to add to a `FETCH` for flags to get the labels as well.
    fn labels_item(&self) -> &'static str {
        if self.features().gmail {
            " X-GM-LABELS"
        } else {
            ""
        }
    }

    /// What the server can do, as far as it has said so.
    fn features(&self) -> Features {
        *self.features.lock().unwrap()
    }

    /// Ask what the server can do.  Gmail's answer is known.
    async fn determine_features(&self, session: &mut AsyncSession) -> Result<()> {
        if self.features() == Features::GMAIL {
            return Ok(());
        }
        let offered = bounded(session.capabilities())
            .await
            .context("asking what the server can do")?;
        let features = if offered.has_str("X-GM-EXT-1") {
            Features::GMAIL
        } else {
            Features {
                gmail: false,
                moves: offered.has_str("MOVE"),
                idle: offered.has_str("IDLE"),
                uid_expunge: offered.has_str("UIDPLUS"),
                special_use: offered.has_str("SPECIAL-USE"),
                mod_seq: offered.has_str("CONDSTORE") || offered.has_str("QRESYNC"),
            }
        };
        log_backend_event("BACKEND", &format!("server offers {features:?}"));
        *self.features.lock().unwrap() = features;
        Ok(())
    }

    /// A connection to the server that is as private as it is going to be, and
    /// whether the server's greeting is still to come.
    async fn dial(&self) -> Result<(Box<dyn ImapStream>, bool)> {
        let Server {
            host,
            port,
            security,
        } = &self.account.imap;
        let mut tcp = TcpStream::connect((host.as_str(), *port))
            .await
            .with_context(|| format!("connecting to {host}"))?;
        match security {
            Security::None => return Ok((Box::new(tcp), true)),
            Security::StartTls => request_tls(&mut tcp).await?,
            Security::Tls => {}
        }

        let connector = TlsConnector::from(tls_config()?);
        let server_name = rustls::pki_types::ServerName::try_from(host.as_str())
            .context("invalid TLS server name")?
            .to_owned();
        let stream = connector
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("starting TLS handshake with {host}"))?;
        Ok((Box::new(stream), *security == Security::Tls))
    }

    /// Dial the server and log in.
    async fn log_in(&self) -> Result<AsyncSession> {
        // Registered before the connection exists, so the debug log can scrub
        // the password out of everything it writes -- whichever way the
        // protocol, or a future version of async-imap, happens to frame it.
        register_secret(&self.account.password);

        bounded_by(CONNECT_TIMEOUT, async {
            let (stream, greets) = self.dial().await?;
            let stream = wrap_stream(stream).context("enabling IMAP debug logging")?;
            let mut client = async_imap::Client::new(stream);
            if greets {
                client
                    .read_response()
                    .await
                    .context("reading IMAP greeting")?
                    .ok_or_else(|| anyhow!("connection closed before IMAP greeting"))?;
            }
            client
                .login(&self.account.username, &self.account.password)
                .await
                .map_err(|(err, _)| err)
                .with_context(|| format!("logging in to {}", self.account.imap.host))
        })
        .await
    }

    /// Dial the server, log in, and open the current mailbox: a session ready for
    /// UID commands, which nobody else has seen yet.
    ///
    /// The cached list is brought up to date on the way, except for new mail.
    async fn open_session(&self) -> Result<OpenedSession> {
        let mut session = self.log_in().await?;

        self.determine_features(&mut session).await?;
        self.determine_special_mailboxes(&mut session).await?;

        // Re-select the current mailbox so the session is ready for UID
        // commands: a fresh one sits in the "authenticated" state, where Gmail
        // rejects UID MOVE / UID STORE.
        let mailbox = *self.current_mailbox.lock().await;
        let name = self.mailbox_name(mailbox).await?;
        let selected = self.select(&mut session, &name).await?;

        let (uids, renumbered) = match self.reconcile(&mut session, &selected).await? {
            Some((uids, reconciled)) => (Some(uids), reconciled.renumbered),
            None => (None, false),
        };
        Ok(OpenedSession {
            session,
            uids,
            renumbered,
        })
    }

    async fn stop_backfill_task(&self) {
        if let Some(cancel) = self.backfill_cancel.lock().await.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        // Cleared here too, not just where the run ends: the task may never
        // have been spawned, and a stale flag would keep IDLE off for good.
        self.backfill_active.store(false, Ordering::SeqCst);
        let handle = {
            let mut guard = self.backfill_handle.lock().await;
            guard.take()
        };
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    /// [`Self::start_backfill_if_needed`] for the IDLE task, which the backfill
    /// in turn starts: with a boxed future, their types do not contain each
    /// other.
    fn resume_backfill(self: &Arc<Self>) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(self.start_backfill_if_needed())
    }

    async fn start_backfill_if_needed(self: &Arc<Self>) -> Result<()> {
        let has_work = {
            let mut state = self.state.lock().await;
            state.backfill_due = false;
            state.backfill_not_before = None;
            if std::mem::take(&mut state.was_refused) {
                state.backfill_below = Some(state.expected_exists() + 1);
            }
            state.next_refresh_range().is_some()
                || state
                    .next_backfill_range(BACKFILL_BATCH_SIZE as usize)
                    .is_some()
        };

        if !has_work {
            self.stop_backfill_task().await;
            return Ok(());
        }

        self.stop_backfill_task().await;

        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut cancel_guard = self.backfill_cancel.lock().await;
            *cancel_guard = Some(Arc::clone(&cancel_flag));
        }

        // Set before spawning, so a `start_idle_loop` racing the new task
        // cannot slip a fresh IDLE in ahead of it.
        self.backfill_active.store(true, Ordering::SeqCst);

        let this = Arc::clone(self);
        let handle = self.runtime.spawn(async move {
            this.backfill_loop(cancel_flag).await;
        });

        let mut handle_guard = self.backfill_handle.lock().await;
        *handle_guard = Some(handle);

        Ok(())
    }

    /// Work backwards through the mailbox, a batch at a time: once to refresh the
    /// flags of what is on the list, if need be, and then to load what is not.
    ///
    /// IDLE is stopped once for the whole run instead of around every batch.
    /// Cycling it per batch cost an IDLE/DONE round trip and roughly 340ms of
    /// dead time per 100 messages -- on a 16k mailbox that was about half of
    /// all commands sent, and a fair bet for what provoked Gmail's `* BYE
    /// System Error`.
    ///
    /// Staying out of IDLE means new mail has to be asked for: Gmail does not
    /// volunteer EXISTS during a FETCH.  See [`Self::poll_for_new_mail`].
    async fn backfill_loop(self: Arc<Self>, cancel: Arc<AtomicBool>) {
        if let Err(err) = self.pause_idle().await {
            log_backend_event(
                "BACKEND",
                &format!("backfill could not pause IDLE: {err:?}"),
            );
        }

        self.run_backfill_batches(&cancel).await;

        // Before restarting IDLE, or `start_idle_loop` will decline.
        self.backfill_active.store(false, Ordering::SeqCst);
        if let Err(err) = self.start_idle_loop().await {
            log_backend_event("BACKEND", &format!("idle could not be restarted: {err:?}"));
        }
    }

    /// Ask the server whether anything has arrived.
    ///
    /// Gmail does not volunteer EXISTS during a FETCH.  Across a full backfill
    /// it stayed silent for 76 seconds and some 320 commands with a message
    /// already waiting, then reported it 264ms after the client entered IDLE
    /// -- entering IDLE is what flushes the announcement, not time spent
    /// listening.  So while backfill keeps IDLE off, new mail has to be asked
    /// for.  NOOP is what RFC 3501 offers (section 6.4.1): "a periodic poll
    /// for new messages or message status updates during a period of
    /// inactivity".
    async fn poll_for_new_mail(&self) -> Result<()> {
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;

        let polled = async {
            bounded(session.noop())
                .await
                .context("polling for new mail with NOOP")?;

            // `noop` answers through async-imap's own command path, which parks
            // the untagged EXISTS in the unsolicited-response channel rather
            // than handing it back; `drain_exists` reads it out of there.
            self.drain_exists(session, None).await
        }
        .await;
        retire_if_lost(&mut guard, polled)
    }

    async fn run_backfill_batches(self: &Arc<Self>, cancel: &Arc<AtomicBool>) {
        // Counted consecutively and reset by every batch that lands, so the cap
        // catches a connection that will not stay up rather than a long run
        // that got unlucky a few times.
        let mut failed_reconnects = 0;
        let mut last_poll = tokio_time::Instant::now();

        loop {
            if cancel.load(Ordering::SeqCst) {
                return;
            }

            if last_poll.elapsed() >= NEW_MAIL_POLL_INTERVAL {
                last_poll = tokio_time::Instant::now();
                if let Err(err) = self.poll_for_new_mail().await {
                    // Left for the next batch to trip over and reconnect on.
                    log_backend_event("BACKEND", &format!("new-mail poll failed: {err:?}"));
                }
            }

            let (stale, missing) = {
                let state = self.state.lock().await;
                (
                    state.next_refresh_range(),
                    state.next_backfill_range(BACKFILL_BATCH_SIZE as usize),
                )
            };

            let done = match (stale, missing) {
                (Some((start, end)), _) => self.refresh_batch(start, end).await,
                (None, Some((start, end))) => self.load_backfill_batch(start, end, cancel).await,
                (None, None) => return,
            };
            let err = match done {
                Ok(()) => {
                    failed_reconnects = 0;
                    self.state.lock().await.failed_backfills = 0;
                    continue;
                }
                Err(err) => err,
            };

            log_backend_event("BACKEND", &format!("backfill batch failed: {err:?}"));

            // Gmail hangs up on long backfills often enough that giving up on
            // the first one would leave most of the mailbox unread.  Dial
            // again and retry the same range -- `ensure_connected` re-selects
            // the mailbox, so the sequence numbers still line up.
            if !is_connection_lost(&err) {
                return;
            }
            if failed_reconnects >= MAX_BACKFILL_RECONNECTS {
                // Reconnecting works, so nothing else would start another one.
                self.state.lock().await.postpone_backfill();
                return;
            }

            failed_reconnects += 1;
            log_backend_event(
                "BACKEND",
                &format!("backfill reconnecting ({failed_reconnects}/{MAX_BACKFILL_RECONNECTS})"),
            );
            if let Err(err) = self.ensure_connected().await {
                log_backend_event("BACKEND", &format!("backfill could not reconnect: {err:?}"));
                // The IDLE task tries for as long as it takes, and starts
                // another backfill once it gets through.
                self.state.lock().await.backfill_due = true;
                return;
            }
        }
    }

    /// Bring the flags and labels of the messages `start..=end` up to date.
    async fn refresh_batch(&self, start: u32, end: u32) -> Result<()> {
        let mut session_guard = self.session.lock().await;
        let session = session_guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        // Before asking, so that it moves along if messages are removed
        // meanwhile.  Should the connection fail, all of this starts over.
        self.state.lock().await.refresh_below = Some(start);
        let refreshed = async {
            let (exists, outcome) = self.refresh_flags(session, start, end).await?;
            {
                let mut state = self.state.lock().await;
                if outcome.is_err() {
                    state.refreshed_to = None;
                } else if state.next_refresh_range().is_none()
                    && let Some(position) = state.refreshed_to.take()
                {
                    state.position = position;
                }
            }
            tolerate("refreshing flags", outcome)?;
            self.drain_exists(session, exists).await
        }
        .await;
        retire_if_lost(&mut session_guard, refreshed)
    }

    /// Ask for the flags and labels of the messages `start..=end`.
    async fn refresh_flags(
        &self,
        session: &mut AsyncSession,
        start: u32,
        end: u32,
    ) -> Result<(Option<u32>, Result<()>)> {
        let labels = self.labels_item();
        let range = sequence_range(start, end);
        let command = format!("FETCH {range} (UID FLAGS{labels})");
        self.run_for_outcome(session, &command).await
    }

    async fn load_backfill_batch(
        self: &Arc<Self>,
        start: u32,
        end: u32,
        cancel: &Arc<AtomicBool>,
    ) -> Result<()> {
        if cancel.load(Ordering::SeqCst) {
            return Ok(());
        }

        let mut session_guard = self.session.lock().await;
        let session = session_guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;

        // Catch up on anything announced while the session was elsewhere before
        // reaching further back.  Backfill runs continuously, so this is the
        // last line of defence for every path that still loses an EXISTS to
        // async-imap's unsolicited-response channel.
        if let Err(err) = self.drain_exists(session, None).await {
            log_backend_event(
                "BACKEND",
                &format!("backfill EXISTS handling failed: {err:?}"),
            );
            if is_connection_lost(&err) {
                *session_guard = None;
                return Err(err);
            }
        }

        let (to_emit_ids, exists) = match self
            .load_range(session, start, end)
            .await
            .with_context(|| format!("fetching backfill range {start}:{end}"))
        {
            Ok(result) => result,
            Err(err) => {
                // Retired under the same hold of the lock that saw it fail:
                // let go first, and an action waiting for the session gets
                // this one, dead, before it can be thrown away.
                return retire_if_lost(&mut session_guard, Err(err));
            }
        };

        // Process any EXISTS notifications observed during the FETCH commands.
        if let Err(err) = self.drain_exists(session, exists).await {
            log_backend_event(
                "BACKEND",
                &format!("backfill EXISTS handling failed: {err:?}"),
            );
            if is_connection_lost(&err) {
                *session_guard = None;
                return Err(err);
            }
        }

        drop(session_guard);

        // Re-read messages from state after labels have been applied,
        // so NewMessage events carry up-to-date importance and label data.
        {
            let state = self.state.lock().await;
            for id in to_emit_ids {
                if let Some(stored) = state.messages.get(&id) {
                    self.emit_event(BackendEvent::NewMessage(stored.message.clone()));
                }
            }
        }
        self.tell_cache_trouble();

        Ok(())
    }

    /// Put the messages `start..=end`, none of which is on the list yet, on it:
    /// from the cache, if they are there and still the same, and otherwise from
    /// the server.  Returns those that were found, plus the highest EXISTS seen
    /// on the way.
    async fn load_range(
        &self,
        session: &mut AsyncSession,
        start: u32,
        end: u32,
    ) -> Result<(Vec<MessageId>, Option<u32>)> {
        let mut loaded = Vec::new();
        let mut highest_exists = None;
        if self.state.lock().await.is_unconfirmed(end) {
            match self.confirm_range(session, start, end).await {
                Ok((confirmed, exists)) => {
                    loaded = confirmed;
                    highest_exists = exists;
                }
                Err(err) => self.give_up_cache(err).await?,
            }
        }

        let missing = self.state.lock().await.missing_ranges(start, end);
        for (start, end) in missing {
            let (stored_messages, exists) = self.fetch_message_range(session, start, end).await?;
            highest_exists = max_exists(highest_exists, exists);
            let mut fetched = Vec::with_capacity(stored_messages.len());
            {
                let mut state = self.state.lock().await;
                for stored in stored_messages {
                    fetched.push(stored.message.id);
                    state.insert(stored);
                }
            }
            if fetched.is_empty() {
                continue;
            }
            // Labels are optional; a dead connection is not.
            let command = format!("FETCH {}", sequence_range(start, end));
            let labelled = self.fetch_labels(session, &command).await;
            let labelled = labelled.and_then(|(exists, outcome)| {
                highest_exists = max_exists(highest_exists, exists);
                outcome
            });
            if labelled.is_ok() {
                self.remember(&fetched).await;
            } else {
                // Nobody would ask for the labels again.  What there is in the
                // cache instead may be another message.
                self.state.lock().await.confirmed_to = None;
            }
            tolerate("fetching labels", labelled)?;
            loaded.extend(fetched);
        }
        // Asked for once.  What did not come now would not the next time.
        self.state.lock().await.backfill_below = Some(start);
        self.finish_confirming().await;
        Ok((loaded, highest_exists))
    }

    /// If the server has confirmed everything there is in the cache, only what
    /// changes from then on is of interest the next time.
    async fn finish_confirming(&self) {
        let mut state = self.state.lock().await;
        let mut uids = state.uids.iter();
        if uids.any(|uid| state.unconfirmed.contains_key(uid)) {
            return;
        }
        let Some(position) = state.confirmed_to.take() else {
            return;
        };
        state.position = position.clone();
        if let Some(cache) = &self.cache
            && let (Some(name), Some(uid_validity)) = (&state.cached_as, state.uid_validity)
        {
            cache.update_folder::<CachedMessage>(name, uid_validity, &position, &[], &[]);
        }
    }

    /// Ask the server for everything that may have changed about the messages
    /// `start..=end`, and put those on the list that are in the cache.
    async fn confirm_range(
        &self,
        session: &mut AsyncSession,
        start: u32,
        end: u32,
    ) -> Result<(Vec<MessageId>, Option<u32>)> {
        let labels = self.labels_item();
        let range = sequence_range(start, end);
        let command = format!("FETCH {range} (UID FLAGS INTERNALDATE RFC822.SIZE{labels})");
        let (summaries, exists) = self.fetch_summaries(session, &command, None).await?;

        let gmail = self.features().gmail;
        let mailbox = *self.current_mailbox.lock().await;
        let mut state = self.state.lock().await;
        // All of them before any is put on the list: one that is not what it
        // was speaks against the others as well.
        let mut same = Vec::with_capacity(summaries.len());
        let mut changed = Vec::new();
        for summary in summaries {
            let (Some(uid), Some(_)) = (summary.uid, summary.flags) else {
                continue;
            };
            let Some(mut message) = state.unconfirmed.remove(&uid) else {
                continue;
            };
            if message.is_same(&summary)? {
                let is_changed = message.update(&summary, gmail);
                let stored = message.into_stored(mailbox, uid, summary.seq);
                if is_changed {
                    changed.push(stored.message.id);
                }
                same.push(stored);
            }
        }
        let mut confirmed = Vec::with_capacity(same.len());
        for stored in same {
            confirmed.push(stored.message.id);
            state.insert(stored);
        }
        // Otherwise, all of this is asked for again the next time anyway.
        let is_worth_it = state.confirmed_to.is_some() && !changed.is_empty();
        drop(state);
        if is_worth_it {
            self.remember(&changed).await;
        }
        Ok((confirmed, exists))
    }

    /// Run `command`, a `FETCH`, and return what it says about each message,
    /// plus the highest EXISTS seen.
    ///
    /// What else changes in the mailbox meanwhile is applied to `listing`, or
    /// without one to the list that is shown.
    async fn fetch_summaries(
        &self,
        session: &mut AsyncSession,
        command: &str,
        mut listing: Option<&mut Listing>,
    ) -> Result<(Vec<Summary>, Option<u32>)> {
        let tag = bounded(session.run_command(command))
            .await
            .with_context(|| format!("issuing command `{command}`"))?;
        let mut found: BTreeMap<u32, Summary> = BTreeMap::new();
        let mut highest_exists = None;
        loop {
            let Some(response) = bounded(session.read_response())
                .await
                .with_context(|| format!("reading the response to `{command}`"))?
            else {
                return Err(ConnectionLost.into());
            };
            match response.parsed() {
                Response::Fetch(seq, attrs) => {
                    // A flag that changes meanwhile comes as another response
                    // about the same message.
                    let summary = found.entry(*seq).or_default();
                    summary.seq = *seq;
                    summary.read(attrs);
                    if let Some(listing) = &listing
                        && summary.uid.is_none()
                    {
                        let index = (*seq as usize).checked_sub(1);
                        summary.uid = index.and_then(|it| listing.uids.get(it)).copied();
                    } else if summary.uid.is_none() {
                        found.remove(seq);
                        self.handle_fetch_update(*seq, attrs).await?;
                    }
                }
                // Not allowed here, but there is no harm in being prepared.
                Response::Expunge(seq) => {
                    match &mut listing {
                        Some(listing) => listing.expunge(*seq),
                        None => self.handle_expunge(*seq).await,
                    }
                    let after = found.split_off(seq);
                    found.extend(after.into_values().filter(|it| it.seq != *seq).map(
                        |mut summary| {
                            summary.seq -= 1;
                            (summary.seq, summary)
                        },
                    ));
                    highest_exists = highest_exists.map(|count: u32| count.saturating_sub(1));
                }
                Response::MailboxData(MailboxDatum::Exists(count)) => {
                    highest_exists = max_exists(highest_exists, Some(*count));
                    if let Some(listing) = &mut listing {
                        listing.count = *count;
                    }
                }
                Response::Done {
                    tag: done,
                    status,
                    outcome,
                } if *done == tag => {
                    check_outcome(status, outcome.information.as_deref())?;
                    return Ok((found.into_values().collect(), highest_exists));
                }
                Response::Data {
                    status: Status::Bye,
                    ..
                } => return Err(ConnectionLost.into()),
                _ => {}
            }
        }
    }

    /// Fill in the UIDs of the open mailbox.  What changes on the way is in the
    /// count even if this fails.
    async fn list_uids(&self, session: &mut AsyncSession, listing: &mut Listing) -> Result<()> {
        if listing.count == 0 {
            return Ok(());
        }
        for _ in 0..MAX_LISTING_ATTEMPTS {
            let mut uids = Vec::new();
            // The answer may come before or after a message is removed, and
            // does not say which.
            let mut has_shrunk = false;
            // Nor does it have to include one that arrives in the meantime.
            let mut has_grown = false;
            let tag = bounded(session.run_command("UID SEARCH ALL")).await?;
            loop {
                let Some(response) = bounded(session.read_response())
                    .await
                    .context("listing the messages in the mailbox")?
                else {
                    return Err(ConnectionLost.into());
                };
                match response.parsed() {
                    Response::MailboxData(MailboxDatum::Search(found)) => uids.extend(found),
                    Response::MailboxData(MailboxDatum::Exists(exists)) => {
                        listing.count = *exists;
                        has_grown = true;
                    }
                    Response::Expunge(_) => {
                        listing.count = listing.count.saturating_sub(1);
                        has_shrunk = true;
                    }
                    Response::Done {
                        tag: done,
                        status,
                        outcome,
                    } if *done == tag => {
                        check_outcome(status, outcome.information.as_deref())
                            .context("listing the messages in the mailbox")?;
                        break;
                    }
                    Response::Data {
                        status: Status::Bye,
                        ..
                    } => return Err(ConnectionLost.into()),
                    _ => {}
                }
            }
            // Within a mailbox UIDs and sequence numbers ascend together
            // (RFC 3501 section 2.3.1.1), so sorting puts each at its sequence
            // number.
            uids.sort_unstable();
            uids.dedup();
            let is_behind = has_grown && uids.len() < listing.count as usize;
            if !has_shrunk && !is_behind {
                listing.uids = uids;
                return Ok(());
            }
        }
        Err(anyhow!("the mailbox does not stop changing"))
    }

    /// The list of a mailbox that has just been opened, as far as it is in the
    /// cache.
    ///
    /// What IMAP guarantees is that a UID stands for the same message, with the
    /// same content, for as long as the `UIDVALIDITY` is the same.  So that is
    /// what the cache holds messages by, and it depends on nothing else:
    ///
    /// * Which messages there are, the server is asked every time.
    /// * Their flags are asked for as well: all of them, or if the server keeps
    ///   track of when they change, those that are newer than the cache.  The
    ///   same goes for Gmail's labels.
    /// * Nothing is shown before its flags are known.
    ///
    /// And because servers have bugs, and are restored from backups, the
    /// answers are held against what the server has said before.
    ///
    /// Also returns the number of messages, if more have arrived since the
    /// mailbox was opened than are accounted for.
    async fn recall(
        &self,
        session: &mut AsyncSession,
        mailbox: MailboxKind,
        selected: &SelectedMailbox,
    ) -> Result<(SharedState, Option<u32>)> {
        let mut state = SharedState {
            uid_validity: selected.uid_validity,
            position: self.position_of(selected),
            ..SharedState::default()
        };
        state.start_at(selected.exists);

        let Some(cache) = &self.cache else {
            return Ok((state, None));
        };
        if !cache.keeps_headers() && !cache.keeps_content() {
            return Ok((state, None));
        }
        let name = self.mailbox_name(mailbox).await?;
        let Some(uid_validity) = selected.uid_validity else {
            cache.report("the server does not number its messages for good");
            return Ok((state, None));
        };
        if selected.has_temporary_uids {
            cache.report(&format!(
                "the server numbers the messages in {mailbox} anew each time"
            ));
            return Ok((state, None));
        }

        let mut listing = Listing {
            uids: Vec::new(),
            count: selected.exists,
        };
        let recalled = self
            .recall_messages(session, cache, &name, uid_validity, selected, &mut listing)
            .await;
        match recalled {
            Ok(Some(recalled)) => state = recalled,
            Ok(None) => {}
            Err(err) => {
                self.give_up_cache(err).await?;
                state.start_at(listing.count);
                return Ok((state, None));
            }
        }
        state.cached_as = Some(name);
        let grown = Some(listing.count).filter(|count| *count > state.expected_exists());
        Ok((state, grown))
    }

    /// The messages of the mailbox `name` that are in the cache.  `None` if
    /// there are none, or none that are of any use.  `listing` follows the
    /// mailbox, whatever comes of it.
    async fn recall_messages(
        &self,
        session: &mut AsyncSession,
        cache: &AccountCache,
        name: &str,
        uid_validity: u32,
        selected: &SelectedMailbox,
        listing: &mut Listing,
    ) -> Result<Option<SharedState>> {
        // Messages with another one are other messages.
        let folder = digest(name);
        let version = uid_validity.to_string();
        cache.retain_content(&[&folder], |other| other == version && selected.exists > 0);

        let now = self.position_of(selected);
        let known = cache.folder::<CachedMessage>(name, uid_validity);
        let Some(mut known) = known.filter(|known| !known.messages.is_empty()) else {
            cache.begin_folder(name, uid_validity, &now);
            return Ok(None);
        };

        let newest = known.messages.keys().max().copied().unwrap_or(0);
        let is_restored = selected.is_restored(newest, known.position.mod_seq);
        // The flags are of no particular time if there was no telling it.
        let is_undated = known.position.mod_seq.is_none() && now.mod_seq.is_some();
        if is_restored || is_undated {
            if is_restored {
                cache.remove_content(&[&folder]);
            }
            cache.begin_folder(name, uid_validity, &now);
            return Ok(None);
        }

        self.list_uids(session, listing).await?;
        let uids = &listing.uids;
        if uids.len() < listing.count as usize {
            return Err(Unreliable("does not list all of its messages").into());
        }
        let is_listed = |uid: &u32| uids.binary_search(uid).is_ok();
        cache.retain_content(&[&folder, &version], |name| {
            let uid = name.split('-').next().unwrap_or(name);
            uid.parse().is_ok_and(|uid| is_listed(&uid))
        });
        let gone: Vec<u32> = known
            .messages
            .keys()
            .filter(|uid| !is_listed(uid))
            .copied()
            .collect();
        for uid in &gone {
            known.messages.remove(uid);
        }

        let mailbox = *self.current_mailbox.lock().await;
        let mut state = SharedState {
            mailbox: Some(mailbox),
            uid_validity: Some(uid_validity),
            ..SharedState::default()
        };

        let mut changed = Vec::new();
        if let (Some(then), Some(until)) = (known.position.mod_seq, now.mod_seq) {
            let mut is_complete = false;
            // Whether a message has changed if one of its labels is renamed,
            // Gmail does not say.
            if known.position.label_names == now.label_names {
                (changed, is_complete) = self
                    .catch_up(session, &mut known.messages, listing, then, until)
                    .await?;
            }
            if is_complete {
                cache.update_folder(name, uid_validity, &now, &gone, &changed);
                state.start_at(listing.uids.len() as u32);
                for (seq, uid) in (1..).zip(&listing.uids) {
                    if let Some(message) = known.messages.remove(uid) {
                        state.insert(message.into_stored(mailbox, *uid, seq));
                    }
                }
                state.position = now;
                return Ok(Some(state));
            }
            state.confirmed_to = Some(now);
        }

        cache.update_folder(name, uid_validity, &known.position, &gone, &changed);
        state.start_at(listing.uids.len() as u32);
        state.unconfirmed = known.messages;
        state.uids = listing.uids.clone();
        Ok(Some(state))
    }

    /// Bring the flags and labels of `messages` from the mod-sequence `then` to
    /// `now`, where the mailbox was when it was opened.  Returns the messages
    /// that have changed, and whether those are all.
    ///
    /// The newest of them are asked for in any case.  If one has changed without
    /// the server having said so, there is no relying on it for the others.
    /// Gmail gets away with that, as it has not promised anything about labels:
    /// it is asked for everything then.
    async fn catch_up(
        &self,
        session: &mut AsyncSession,
        messages: &mut HashMap<u32, CachedMessage>,
        listing: &mut Listing,
        then: u64,
        now: u64,
    ) -> Result<(Vec<(u32, CachedMessage)>, bool)> {
        let gmail = self.features().gmail;
        let labels = self.labels_item();
        let mut changed = HashSet::new();
        let mut is_complete = true;
        let end = listing.uids.len();
        if now > then && end > 0 {
            let command = format!("FETCH 1:{end} (UID FLAGS{labels}) (CHANGEDSINCE {then})");
            let fetched = self.fetch_summaries(session, &command, Some(&mut *listing));
            for summary in fetched.await?.0 {
                if let Some(uid) = summary.uid
                    && let Some(message) = messages.get_mut(&uid)
                    && message.update(&summary, gmail)
                {
                    changed.insert(uid);
                }
            }
        }

        let known = (1..).zip(&listing.uids);
        let known: Vec<u32> = known
            .filter(|(_, uid)| messages.contains_key(uid))
            .map(|(seq, _)| seq)
            .collect();
        let newest = known.len().saturating_sub(INITIAL_FETCH_LIMIT as usize);
        if known.is_empty() {
            return Ok((Vec::new(), true));
        }
        let ranges = sequence_ranges(&known[newest..]);
        let command = format!("FETCH {ranges} (UID FLAGS{labels} INTERNALDATE RFC822.SIZE MODSEQ)");
        let fetched = self.fetch_summaries(session, &command, Some(listing));
        for summary in fetched.await?.0 {
            let Some(uid) = summary.uid else {
                continue;
            };
            let Some(message) = messages.get_mut(&uid) else {
                continue;
            };
            // News of a message that was not asked about.
            if summary.size.is_none() && summary.flags.is_some() {
                message.update(&summary, gmail);
                changed.insert(uid);
                continue;
            }
            let (Some(_), Some(mod_seq)) = (summary.flags, summary.mod_seq) else {
                is_complete = false;
                continue;
            };
            if !message.is_same(&summary)? {
                messages.remove(&uid);
                continue;
            }
            if message.update(&summary, gmail) {
                changed.insert(uid);
                if mod_seq > now {
                    continue;
                }
                if !gmail {
                    return Err(Unreliable("does not report all changes of flags").into());
                }
                log_backend_event("BACKEND", &format!("no word of a change to UID {uid}"));
                is_complete = false;
            }
        }
        let changed = changed
            .into_iter()
            .filter_map(|uid| Some((uid, messages.get(&uid)?.clone())))
            .collect();
        Ok((changed, is_complete))
    }

    /// Go on without the cache because of `err`, unless that is about the
    /// connection.
    async fn give_up_cache(&self, err: anyhow::Error) -> Result<()> {
        if is_connection_lost(&err) {
            return Err(err);
        }
        log_backend_event("BACKEND", &format!("not using the cache: {err:?}"));
        if let Some(cache) = &self.cache {
            let reason = format!("{err:#}");
            if err.is::<Unreliable>() {
                cache.distrust(&reason);
            } else {
                cache.set_aside(&reason);
            }
        }
        let mut state = self.state.lock().await;
        state.cached_as = None;
        state.unconfirmed.clear();
        state.confirmed_to = None;
        state.uids.clear();
        Ok(())
    }

    /// Put messages of the open mailbox in the cache.
    async fn remember(&self, ids: &[MessageId]) {
        let Some(cache) = &self.cache else {
            return;
        };
        let state = self.state.lock().await;
        let (Some(name), Some(uid_validity)) = (&state.cached_as, state.uid_validity) else {
            return;
        };
        let messages: Vec<_> = ids
            .iter()
            .filter_map(|id| state.messages.get(id))
            .map(|stored| (stored.uid, CachedMessage::of(stored)))
            .collect();
        let name = name.clone();
        drop(state);
        cache.add_messages(&name, uid_validity, &messages);
    }

    /// Where the content of a message on the list is in the cache.
    async fn content_path(&self, id: MessageId) -> Option<[String; 3]> {
        let state = self.state.lock().await;
        let stored = state.messages.get(&id)?;
        Some(content_path(
            state.cached_as.as_ref()?,
            state.uid_validity?,
            stored.uid,
            stored.arrived?,
            stored.message.size,
        ))
    }

    async fn cached_content(&self, id: MessageId) -> Option<Vec<u8>> {
        let cache = self.cache.as_ref().filter(|cache| cache.keeps_content())?;
        let path = self.content_path(id).await?;
        cache.content(&path.each_ref().map(String::as_str))
    }

    async fn cache_content(&self, id: MessageId, raw: &[u8]) {
        if let Some(cache) = self.cache.as_ref().filter(|cache| cache.keeps_content())
            && !raw.is_empty()
            && let Some(path) = self.content_path(id).await
        {
            cache.add_content(&path.each_ref().map(String::as_str), raw);
            self.tell_cache_trouble();
        }
    }

    /// Let the user know if the cache is not in use.
    fn tell_cache_trouble(&self) {
        if let Some(trouble) = self.cache.as_ref().and_then(AccountCache::take_trouble) {
            self.emit_event(BackendEvent::CacheTrouble(trouble));
        }
    }

    /// Resolve the IMAP mailbox name for `mailbox`.
    async fn mailbox_name(&self, mailbox: MailboxKind) -> Result<String> {
        self.labels.lock().await.name(mailbox)
    }

    /// Select the given mailbox so subsequent fetches operate on the right context.
    async fn select_mailbox(&self, mailbox: MailboxKind) -> Result<SelectedMailbox> {
        let name = self.mailbox_name(mailbox).await?;
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        let selected = self.select(session, &name).await;
        let mailbox_info = retire_if_lost(&mut guard, selected)?;
        // Recorded before the session is released, so whoever holds it next
        // sees the folder that is actually open -- even if fetching its
        // contents goes on to fail.
        *self.current_mailbox.lock().await = mailbox;
        Ok(mailbox_info)
    }

    /// Open the mailbox `name` on `session`.
    ///
    /// async-imap has this as well, but takes a warning for a failure, and what
    /// it says about UIDs is one.
    async fn select(&self, session: &mut AsyncSession, name: &str) -> Result<SelectedMailbox> {
        let has_mod_seq = self.features().mod_seq;
        let selected = bounded(async {
            // From now on, the server has to keep track of changes.
            let parameter = if has_mod_seq { " (CONDSTORE)" } else { "" };
            let command = format!("SELECT {}{parameter}", quoted(name)?);
            let tag = session.run_command(command).await?;
            let mut selected = SelectedMailbox::default();
            loop {
                let Some(response) = session.read_response().await? else {
                    return Err(anyhow::Error::new(ConnectionLost));
                };
                match response.parsed() {
                    Response::MailboxData(MailboxDatum::Exists(count)) => selected.exists = *count,
                    Response::Data {
                        status: Status::Bye,
                        ..
                    } => return Err(ConnectionLost.into()),
                    Response::Data { outcome, .. } => match outcome.code {
                        Some(ResponseCode::UidValidity(value)) => {
                            selected.uid_validity = Some(value);
                        }
                        Some(ResponseCode::UidNext(value)) => selected.uid_next = Some(value),
                        Some(ResponseCode::HighestModSeq(value)) => {
                            selected.highest_mod_seq =
                                Some(value).filter(|value| has_mod_seq && *value > 0);
                        }
                        Some(ResponseCode::UidNotSticky) => selected.has_temporary_uids = true,
                        _ => {}
                    },
                    Response::Done {
                        tag: done,
                        status,
                        outcome,
                    } if *done == tag => {
                        check_outcome(status, outcome.information.as_deref())?;
                        return Ok(selected);
                    }
                    _ => {}
                }
            }
        })
        .await
        .with_context(|| format!("selecting mailbox {name}"))?;
        // Whatever is still there is about the mailbox that was open before.
        while session.unsolicited_responses.try_recv().is_ok() {}
        Ok(selected)
    }

    /// Load the newest messages of the currently selected mailbox, plus all
    /// others the cache can vouch for.
    async fn refresh_selected_mailbox(&self, selected: &SelectedMailbox) -> Result<Vec<Message>> {
        let mailbox = *self.current_mailbox.lock().await;
        {
            let mut session_guard = self.session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| anyhow!("IMAP session is not available"))?;

            let refreshed = async {
                // What the server says from here on is not about the messages
                // of the mailbox that was open before.
                *self.state.lock().await = SharedState::default();
                let (recalled, mut highest_exists) =
                    self.recall(session, mailbox, selected).await?;
                let newest = recalled
                    .expected_exists()
                    .saturating_sub(INITIAL_FETCH_LIMIT);
                *self.state.lock().await = recalled;

                loop {
                    let range = {
                        let state = self.state.lock().await;
                        state.next_backfill_range(BACKFILL_BATCH_SIZE as usize)
                    };
                    let Some((start, end)) = range.filter(|(_, end)| *end > newest) else {
                        break;
                    };
                    let (_, exists) = self
                        .load_range(session, start, end)
                        .await
                        .context("fetching initial mailbox slice")?;
                    highest_exists = max_exists(highest_exists, exists);
                }
                self.state.lock().await.mailbox = Some(mailbox);

                // Mail that landed while we were reading the initial slice sits
                // above `exists` and would otherwise stay invisible until the
                // next reconnect.
                self.drain_exists(session, highest_exists).await
            }
            .await;
            retire_if_lost(&mut session_guard, refreshed)?;
        }
        self.tell_cache_trouble();

        let state = self.state.lock().await;
        let mut messages: Vec<Message> = state
            .messages
            .values()
            .map(|stored| stored.message.clone())
            .collect();
        messages.sort_by_key(|msg| msg.seq);
        Ok(messages)
    }

    /// Fetch the messages `start..=end` in the open mailbox, plus the highest
    /// EXISTS seen while doing so.
    ///
    /// Gmail describes some messages with a BODYSTRUCTURE the parser rejects --
    /// `.mhtml` attachments come out as a multipart with no parts at all, which
    /// RFC 3501 does not allow.  The parser cannot step over a response it
    /// does not understand, so the connection is lost with it, and retrying the
    /// range only loses the next one the same way.  Instead, what arrived
    /// before is kept, the message that broke it is fetched on a fresh session
    /// without its BODYSTRUCTURE, and the rest of the range after it.  The
    /// fresh session replaces `session` in place.
    async fn fetch_message_range(
        &self,
        session: &mut AsyncSession,
        start: u32,
        end: u32,
    ) -> Result<(Vec<StoredMessage>, Option<u32>)> {
        let mut collected = Vec::new();
        let mut highest_exists = None;
        let mut next = start;

        while next <= end {
            let fetched = self
                .fetch_messages(
                    session,
                    &format!("FETCH {} {FETCH_MESSAGE_QUERY}", sequence_range(next, end)),
                    &mut collected,
                )
                .await;
            let err = match fetched {
                Ok(exists) => {
                    highest_exists = max_exists(highest_exists, exists);
                    break;
                }
                Err(err) if is_unparseable_response(&err) => err,
                Err(err) => return Err(err),
            };

            // Gmail answers in ascending order, so the response that broke the
            // parser belongs to the first message that did not arrive.
            let Some(broken) = first_missing_seq(&collected, next, end) else {
                // Everything arrived; what failed came after the last message.
                highest_exists = max_exists(
                    highest_exists,
                    self.replace_session(session, &collected).await?,
                );
                break;
            };
            log_backend_event(
                "BACKEND",
                &format!(
                    "message {broken} cannot be parsed; fetching it without BODYSTRUCTURE: {err:?}"
                ),
            );

            highest_exists = max_exists(
                highest_exists,
                self.replace_session(session, &collected).await?,
            );
            let exists = self
                .fetch_messages(
                    session,
                    &format!("FETCH {broken} {FETCH_MESSAGE_QUERY_WITHOUT_STRUCTURE}"),
                    &mut collected,
                )
                .await
                .with_context(|| format!("fetching message {broken} without BODYSTRUCTURE"))?;
            highest_exists = max_exists(highest_exists, exists);
            next = broken + 1;
        }

        collected.sort_by_key(|stored| stored.seq);
        Ok((collected, highest_exists))
    }

    /// Put a fresh session in the place of one an unparseable response broke,
    /// in the middle of fetching a range of sequence numbers.  Returns how many
    /// messages the mailbox has, if that is known.
    ///
    /// Should the mailbox have changed so that the numbers no longer mean what
    /// they did, the range is given up on as if the connection had been lost:
    /// the caller then works out a new one.
    async fn replace_session(
        &self,
        session: &mut AsyncSession,
        collected: &[StoredMessage],
    ) -> Result<Option<u32>> {
        let opened = self
            .open_session()
            .await
            .context("reconnecting after an unparseable FETCH response")?;
        *session = opened.session;
        let Some(uids) = opened.uids else {
            return Ok(None);
        };
        let moved = |stored: &StoredMessage| {
            uids.get((stored.seq as usize).wrapping_sub(1)) != Some(&stored.uid)
        };
        if opened.renumbered || collected.iter().any(moved) {
            return Err(anyhow::Error::from(ConnectionLost)
                .context("the mailbox changed while its messages were being fetched"));
        }
        Ok(Some(uids.len() as u32))
    }

    /// Run `command`, some form of `FETCH`, and add each message it returns to
    /// `collected`, unless one with the same sequence number is already there.
    /// Returns the highest EXISTS seen.
    ///
    /// Messages go into `collected` as they arrive, so a FETCH that breaks off
    /// halfway leaves the ones before the break behind for the caller.
    async fn fetch_messages(
        &self,
        session: &mut AsyncSession,
        command: &str,
        collected: &mut Vec<StoredMessage>,
    ) -> Result<Option<u32>> {
        let mailbox = *self.current_mailbox.lock().await;
        let tag = bounded(session.run_command(command))
            .await
            .with_context(|| format!("issuing command `{command}`"))?;

        let mut highest_exists: Option<u32> = None;

        loop {
            // Each response in turn, not the whole range: a long one is fine
            // as long as it keeps coming.
            let Some(response) = bounded(session.read_response())
                .await
                .context("reading FETCH response")?
            else {
                return Err(ConnectionLost.into());
            };

            let parsed = response.parsed();
            match parsed {
                Response::Fetch(seq, attrs) => {
                    match build_message_from_attrs(mailbox, *seq, attrs)? {
                        Some(stored) => {
                            if !collected.iter().any(|known| known.seq == stored.seq) {
                                collected.push(stored);
                            }
                        }
                        None => {
                            let _ = self.handle_fetch_update(*seq, attrs).await?;
                        }
                    }
                }
                Response::Expunge(seq) => {
                    self.handle_expunge(*seq).await;
                    // Allowed in the middle of a `UID FETCH`.
                    collected.retain(|stored| stored.seq != *seq);
                    for stored in collected.iter_mut().filter(|stored| stored.seq > *seq) {
                        stored.seq -= 1;
                    }
                }
                Response::MailboxData(MailboxDatum::Exists(count)) => {
                    highest_exists =
                        Some(highest_exists.map_or(*count, |prev: u32| prev.max(*count)));
                }
                Response::Done {
                    tag: done_tag,
                    status,
                    ..
                } if done_tag == &tag => {
                    self.state.lock().await.was_refused |= !matches!(status, Status::Ok);
                    break;
                }
                Response::Data {
                    status: Status::Bye,
                    ..
                } => return Err(ConnectionLost.into()),
                _ => {}
            }
        }

        Ok(highest_exists)
    }

    /// Every mailbox `command`, some form of `LIST`, comes up with.
    async fn list_mailboxes(
        &self,
        session: &mut AsyncSession,
        command: &str,
    ) -> Result<Vec<ListedMailbox>> {
        bounded(async {
            let tag = session.run_command(command).await?;
            let mut listed = Vec::new();
            loop {
                let Some(response) = session.read_response().await? else {
                    return Err(anyhow::Error::new(ConnectionLost));
                };
                match response.parsed() {
                    Response::MailboxData(MailboxDatum::List(entry)) => {
                        let entry = entry.clone().into_owned();
                        listed.push(ListedMailbox {
                            name: unescape(&entry.name),
                            delimiter: entry.delimiter.map(Cow::into_owned),
                            attributes: entry.name_attributes,
                        });
                    }
                    Response::Done {
                        tag: done,
                        status,
                        outcome,
                    } if *done == tag => {
                        return match status {
                            Status::Ok => Ok(listed),
                            _ => Err(anyhow!(
                                "the server refuses: {}",
                                outcome.information.as_deref().unwrap_or("no reason given")
                            )),
                        };
                    }
                    Response::Data {
                        status: Status::Bye,
                        ..
                    } => return Err(ConnectionLost.into()),
                    _ => {}
                }
            }
        })
        .await
        .context("listing mailboxes")
    }

    /// Discover the archive, the trash and so on, so we can move messages later.
    async fn determine_special_mailboxes(&self, session: &mut AsyncSession) -> Result<()> {
        let features = self.features();
        let mut listed = self.list_mailboxes(session, "LIST \"\" \"*\"").await?;

        // Some servers only say what a folder is for when asked.
        let unmarked = listed
            .iter()
            .all(|entry| entry.role(features.gmail).is_none());
        if features.special_use && !features.gmail && unmarked {
            match self
                .list_mailboxes(session, "LIST (SPECIAL-USE) \"\" \"*\"")
                .await
            {
                Ok(marked) => {
                    for entry in marked {
                        match listed.iter_mut().find(|other| other.name == entry.name) {
                            Some(known) => known.attributes.extend(entry.attributes),
                            None => listed.push(entry),
                        }
                    }
                }
                Err(err) => tolerate("finding special folders", Err(err))?,
            }
        }

        let labels = SpecialMailboxes::find(&listed, features.gmail);
        *self.folders.lock().await = listed
            .iter()
            .filter_map(|entry| folder_for_listing(&entry.name, &entry.attributes, &labels))
            .collect();
        *self.labels.lock().await = labels;
        if features.gmail {
            let mut names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
            names.sort_unstable();
            *self.label_names.lock().unwrap() = digest(&names.join("\n"));
        }

        if let Some(cache) = &self.cache {
            let mut names: HashSet<String> = listed.into_iter().map(|entry| entry.name).collect();
            // Whichever way the server writes it.
            names.insert("INBOX".to_string());
            cache.retain_folders(&names);
        }
        Ok(())
    }

    /// Fetch the labels of the messages that `command`, a `FETCH` without its
    /// query, is about.  Without Gmail there are none.
    ///
    /// Returns what [`Self::run_for_outcome`] does.
    async fn fetch_labels(
        &self,
        session: &mut AsyncSession,
        command: &str,
    ) -> Result<(Option<u32>, Result<()>)> {
        if !self.features().gmail {
            return Ok((None, Ok(())));
        }
        self.run_for_outcome(session, &format!("{command} (UID X-GM-LABELS)"))
            .await
    }

    /// Ask a server without IDLE for what has changed in the open mailbox.
    async fn poll_changes(&self) -> Result<()> {
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        let polled = async {
            let exists = self.run_reading_updates(session, "NOOP").await?;
            self.drain_exists(session, exists).await
        }
        .await;
        retire_if_lost(&mut guard, polled)
    }

    /// Run `command` and apply every change it brings news of to the cached
    /// list.  Returns the number of messages, if that was among them.
    async fn run_reading_updates(
        &self,
        session: &mut AsyncSession,
        command: &str,
    ) -> Result<Option<u32>> {
        let (exists, _) = self.run_for_outcome(session, command).await?;
        Ok(exists)
    }

    /// [`Self::run_reading_updates`] for when it matters whether the server did
    /// what it was told.
    async fn run_for_outcome(
        &self,
        session: &mut AsyncSession,
        command: &str,
    ) -> Result<(Option<u32>, Result<()>)> {
        let command_text = command.to_string();
        let tag = bounded(session.run_command(&command_text))
            .await
            .with_context(|| format!("issuing command `{command_text}`"))?;

        let mut highest_exists: Option<u32> = None;

        loop {
            let Some(response) = bounded(session.read_response())
                .await
                .with_context(|| format!("reading the response to `{command_text}`"))?
            else {
                return Err(ConnectionLost.into());
            };

            let parsed = response.parsed();
            match parsed {
                Response::Fetch(seq, attrs) => {
                    let _ = self.handle_fetch_update(*seq, attrs).await?;
                }
                Response::Done {
                    tag: done,
                    status,
                    outcome,
                } if *done == tag => {
                    let outcome = check_outcome(status, outcome.information.as_deref());
                    return Ok((highest_exists, outcome));
                }
                Response::Expunge(seq) => {
                    self.handle_expunge(*seq).await;
                    // Counted before the message went away.
                    highest_exists = highest_exists.map(|count| count.saturating_sub(1));
                }
                Response::MailboxData(MailboxDatum::Exists(count)) => {
                    highest_exists =
                        Some(highest_exists.map_or(*count, |prev: u32| prev.max(*count)));
                }
                Response::Data {
                    status: Status::Bye,
                    ..
                } => return Err(ConnectionLost.into()),
                _ => {}
            }
        }
    }

    async fn send_via_smtp(self: Arc<Self>, outgoing: OutgoingMessage) -> Result<()> {
        let hidden: LettreMailboxes = outgoing
            .bcc
            .iter()
            .filter_map(|address| address.parse::<LettreMailbox>().ok())
            .collect();
        let email = self
            .build_compose_email(outgoing, false)
            .context("building SMTP message")?;
        // As sent, except that it says who got a blind copy: the one place where
        // the user can look that up.
        let mut stored = Vec::new();
        if hidden.iter().next().is_some() {
            let mut headers = LettreHeaders::new();
            headers.set(Bcc::from(hidden));
            stored.extend(headers.to_string().into_bytes());
        }
        stored.extend(email.formatted());

        let creds = Credentials::new(
            self.account.smtp_username.clone(),
            self.account.smtp_password.clone(),
        );
        let Server {
            host,
            port,
            security,
        } = self.account.smtp.clone();

        tokio::task::spawn_blocking(move || -> Result<()> {
            let transport = match security {
                Security::Tls => SmtpTransport::relay(&host),
                Security::StartTls => SmtpTransport::starttls_relay(&host),
                Security::None => Ok(SmtpTransport::builder_dangerous(&host)),
            }
            .with_context(|| format!("configuring SMTP for {host}"))?
            .port(port)
            .credentials(creds)
            .build();
            transport
                .send(&email)
                .map_err(|err| anyhow!("SMTP send failed: {err}"))?;
            Ok(())
        })
        .await
        .context("joining SMTP sender task")??;

        // It is on its way now, so whatever goes wrong from here on must not
        // look as if it were not.
        self.store_sent(&stored)
            .await
            .map_err(|err| NotStored(format!("{err:#}")).into())
    }

    /// Put a message that has been sent into the Sent folder, unless the
    /// server does that itself.
    async fn store_sent(self: &Arc<Self>, raw: &[u8]) -> Result<()> {
        if self.features().gmail {
            return Ok(());
        }
        self.pause_idle().await?;
        let stored = async {
            self.ensure_connected().await?;
            // A server says so only once it has been connected to.
            if self.features().gmail {
                return Ok(());
            }
            self.append_raw_message(MailboxKind::Sent, raw, &["\\Seen"])
                .await
        }
        .await;
        self.start_idle_loop().await?;
        stored
    }

    async fn save_draft(self: Arc<Self>, outgoing: OutgoingMessage) -> Result<()> {
        let email = self
            .build_compose_email(outgoing, true)
            .context("building draft message")?;
        let raw = email.formatted();

        self.pause_idle().await?;
        let append_result = self
            .append_raw_message(MailboxKind::Drafts, &raw, &["\\Draft"])
            .await;
        let restart_result = self.start_idle_loop().await;
        append_result?;
        restart_result?;
        Ok(())
    }

    /// Build the message to send or, with `draft`, the draft to store.
    fn build_compose_email(&self, outgoing: OutgoingMessage, draft: bool) -> Result<LettreEmail> {
        let ImapConfig {
            email,
            display_name,
            ..
        } = &self.account;
        let address = email
            .parse()
            .with_context(|| format!("invalid address: {email}"))?;
        let from = LettreMailbox::new(display_name.clone(), address);
        build_compose_message(from, outgoing, draft)
    }

    async fn append_raw_message(
        &self,
        mailbox: MailboxKind,
        raw: &[u8],
        flags: &[&str],
    ) -> Result<()> {
        self.ensure_connected().await?;
        let name = self.mailbox_name(mailbox).await?;
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        let flags_literal = if flags.is_empty() {
            None
        } else {
            Some(format!("({})", flags.join(" ")))
        };
        let appended = bounded_by(
            transfer_timeout(raw.len()),
            session.append(&name, flags_literal.as_deref(), None, raw),
        )
        .await;
        retire_if_lost(&mut guard, appended).context("appending message to mailbox")?;
        Ok(())
    }

    /// Spawn the IDLE task that listens for new events.
    async fn start_idle_loop(self: &Arc<Self>) -> Result<()> {
        // A backfill run owns the session until it finishes and restarts IDLE
        // itself.  Starting one here would take the session out from under the
        // next batch.
        if self.backfill_active.load(Ordering::SeqCst) {
            return Ok(());
        }

        let mut handle_guard = self.idle_handle.lock().await;
        if handle_guard.is_some() {
            return Ok(());
        }

        let (tx, rx) = oneshot::channel();
        {
            let mut stop_guard = self.idle_stop.lock().await;
            *stop_guard = Some(tx);
        }

        let this = Arc::clone(self);
        let join = self.runtime.spawn(async move {
            this.idle_task(rx).await;
        });

        *handle_guard = Some(join);
        Ok(())
    }

    /// Tear down the IDLE loop so another task can operate on the IMAP session.
    ///
    /// Locks `idle_handle` first, then `idle_stop` — matching the order used by
    /// [`start_idle_loop`] — so that a concurrent start cannot insert a new
    /// (stop_tx, handle) pair between our two reads.
    ///
    /// The task only notices the stop between commands.  If it is stuck in one
    /// for longer than [`IDLE_STOP_TIMEOUT`], it is cut off, and the session
    /// with it, rather than left to hold up whoever is waiting here.
    async fn pause_idle(&self) -> Result<()> {
        let mut handle_guard = self.idle_handle.lock().await;
        let stop = {
            let mut guard = self.idle_stop.lock().await;
            guard.take()
        };
        if let Some(stop_tx) = stop {
            let _ = stop_tx.send(());
        }
        if let Some(mut handle) = handle_guard.take()
            && tokio_time::timeout(IDLE_STOP_TIMEOUT, &mut handle)
                .await
                .is_err()
        {
            log_backend_event("BACKEND", "idle did not stop in time; abandoning it");
            handle.abort();
            let _ = handle.await;
            // Whatever the task was in the middle of may still be answered,
            // and the next command would read that answer as its own.
            self.discard_session().await;
        }

        Ok(())
    }

    /// Apply `actions` in order, those that amount to the same move with a
    /// single command.
    ///
    /// IDLE stays off until all of them are through: starting and stopping it
    /// takes as long as a move does.  Others who need the connection get their
    /// turn between two commands.
    async fn process_actions(
        self: Arc<Self>,
        actions: Vec<Action>,
        statuses: mpsc::Sender<ActionStatus>,
    ) {
        let mut pending = VecDeque::from(actions);
        // How many of those at the front have been refused as a group.
        let mut refused = 0usize;

        while !pending.is_empty() {
            let _guard = self.action_lock.lock().await;
            // A backfill that lost its connection retires the session and dials
            // again on its own schedule.  An action landing in between finds no
            // session at all, so it dials itself rather than failing.
            let ready = async {
                self.pause_idle().await?;
                self.ensure_connected().await
            }
            .await;
            let count = if ready.is_err() || refused > 0 {
                1
            } else {
                self.count_movable_together(pending.make_contiguous()).await
            };
            refused = refused.saturating_sub(1);
            let group: Vec<Action> = pending.drain(..count).collect();
            let listed = self.listed_among(&group).await;

            let result = async {
                ready?;
                match group.as_slice() {
                    [action] => self.apply_action_internal(action).await,
                    _ => self.move_together(&group).await,
                }
            }
            .await
            .with_context(|| format!("applying action {:?}", group[0].action_type));

            // Part of a group may have moved all the same.
            let left = match &result {
                Err(_) if group.len() > 1 => self.listed_among(&group).await,
                _ => HashSet::new(),
            };
            let has_moved = |action: &Action| {
                listed.contains(&action.message_id) && !left.contains(&action.message_id)
            };
            let (done, failed): (Vec<_>, Vec<_>) = match &result {
                Err(_) if group.len() > 1 => group.into_iter().partition(has_moved),
                Err(_) => (Vec::new(), group),
                Ok(()) => (group, Vec::new()),
            };

            let mut reports: Vec<_> = done.into_iter().map(|action| (action, Ok(()))).collect();
            if let Err(err) = result {
                if count > 1 && !is_connection_lost(&err) {
                    // One message is enough for all of them to be refused.  On
                    // their own, the others go through.
                    log_backend_event("BACKEND", &format!("moving one by one: {err:?}"));
                    refused = failed.len();
                    for action in failed.into_iter().rev() {
                        pending.push_front(action);
                    }
                } else {
                    let reason = format!("{err:#}");
                    reports.extend(failed.into_iter().map(|it| (it, Err(reason.clone()))));
                }
            }
            for (action, result) in reports {
                if statuses.send(ActionStatus { action, result }).is_err() {
                    pending.clear();
                    break;
                }
            }

            if pending.is_empty()
                && let Err(err) = self.start_idle_loop().await
            {
                log_backend_event("BACKEND", &format!("idle not restarted: {err:?}"));
            }
        }
    }

    /// Those of the messages behind `actions` that are known in the open folder.
    async fn listed_among(&self, actions: &[Action]) -> HashSet<MessageId> {
        let state = self.state.lock().await;
        let ids = actions.iter().map(|action| action.message_id);
        ids.filter(|id| state.messages.contains_key(id)).collect()
    }

    /// How many of `actions`, from the first one on, a single `UID MOVE` can
    /// take care of.  At least one, which need not be a move at all.
    async fn count_movable_together(&self, actions: &[Action]) -> usize {
        let folder_of = |action: &Action| message_location(action.message_id).map(|(it, _)| it);
        let Some((first, folder)) = actions
            .first()
            .and_then(|first| Some((first, folder_of(first)?)))
        else {
            return 1;
        };
        // Without MOVE, it takes several commands that can fail halfway.
        let is_move = self.features().moves
            && matches!(
                self.commands_for(first.action_type, folder)
                    .await
                    .as_deref(),
                Ok([ActionCommand::Move(_)])
            );
        if !is_move {
            return 1;
        }

        let state = self.state.lock().await;
        // The others are moved without touching the list.
        let is_listed = |action: &Action| state.messages.contains_key(&action.message_id);
        actions
            .iter()
            .take(MAX_MOVED_AT_ONCE)
            .take_while(|action| {
                action.action_type == first.action_type
                    && folder_of(action) == Some(folder)
                    && is_listed(action) == is_listed(first)
            })
            .count()
    }

    /// Long-lived task that keeps notifications flowing via the IDLE extension,
    /// or by asking for them where the server does not have it.
    ///
    /// Everything that can go wrong here is a connection that will not stay up,
    /// which is ordinary: Gmail hangs up on long sessions, and the machine the
    /// client runs on sleeps.  So a failure costs a backoff and nothing else,
    /// and the user hears about it only once a run of them has gone by --
    /// through the status line, never through stderr, which in a terminal the
    /// renderer owns would land on top of the frame and stay there.  See
    /// [`Self::idle_setback`].
    async fn idle_task(self: Arc<Self>, mut stop_rx: oneshot::Receiver<()>) {
        let mut failures: u32 = 0;

        loop {
            if let Err(err) = self.ensure_connected().await {
                if !self
                    .idle_setback("idle reconnect", &err, &mut failures, &mut stop_rx)
                    .await
                {
                    return;
                }
                continue;
            }

            // Reconnecting may have found a mailbox to load from scratch, or the
            // last backfill did not get to the end.  The next one stops this task
            // and starts another when it is through.
            let backfill_in = self.state.lock().await.backfill_in();
            if backfill_in == Some(Duration::ZERO)
                && let Err(err) = self.resume_backfill().await
            {
                log_backend_event("BACKEND", &format!("backfill not started: {err:?}"));
            }
            let until_backfill = backfill_in
                .filter(|wait| !wait.is_zero())
                .unwrap_or(Duration::MAX);

            if !self.features().idle {
                self.note_synced(&mut failures);
                tokio::select! {
                    _ = &mut stop_rx => return,
                    _ = tokio_time::sleep(self.poll_interval().min(until_backfill)) => {}
                }
                if let Err(err) = self.poll_changes().await
                    && !self
                        .idle_setback("polling", &err, &mut failures, &mut stop_rx)
                        .await
                {
                    return;
                }
                continue;
            }

            let session = {
                let mut guard = self.session.lock().await;
                guard.take()
            };

            let session = match session {
                Some(session) => session,
                None => continue,
            };

            let mut idle_handle = session.idle();
            if let Err(err) = bounded(idle_handle.init()).await {
                if !self
                    .idle_setback("idle init", &err, &mut failures, &mut stop_rx)
                    .await
                {
                    return;
                }
                continue;
            }

            self.note_synced(&mut failures);

            let timeout = Duration::from_secs(300).min(until_backfill);
            let (wait_fut, stopper) = idle_handle.wait_with_timeout(timeout);
            let result = tokio::select! {
                _ = &mut stop_rx => {
                    drop(stopper);

                    // A notification may already have arrived: the server can
                    // send EXISTS between `+ idling` and the stop signal, and
                    // during backfill `pause_idle` fires on every batch, so the
                    // two race constantly.  `select!` picks a ready branch at
                    // random, so roughly half of those races land here.
                    //
                    // Whatever is pending has to be collected *now*.
                    // `Handle::done` reads through to the tagged OK and hands
                    // everything it passes to async-imap's unsolicited-response
                    // channel, which nothing drains -- so an EXISTS left for
                    // `done` to find is gone, and the mail it announced stays
                    // invisible until the next reconnect.
                    let mut exists = Vec::new();
                    let mut label_refresh = Vec::new();
                    self.collect_pending_idle(&mut idle_handle, &mut exists, &mut label_refresh)
                        .await;

                    if let Ok(mut sess) = bounded(idle_handle.done()).await {
                        let applied =
                            self.apply_idle_updates(&mut sess, exists, label_refresh).await;
                        self.reinsert_unless_lost(sess, applied).await;
                    }
                    break;
                }
                wait_result = wait_fut => wait_result,
            };

            match result {
                Ok(IdleResponse::Timeout) | Ok(IdleResponse::ManualInterrupt) => {
                    if let Ok(mut sess) = bounded(idle_handle.done()).await {
                        let polled = match bounded(sess.noop()).await {
                            Err(err) if is_connection_lost(&err) => Err(err),
                            // NOOP is how the server reports anything it has
                            // been holding back, but async-imap answers it
                            // through `run_command_and_check_ok`, which parks
                            // untagged responses out of reach.  Pick them up.
                            _ => self.drain_exists(&mut sess, None).await,
                        };
                        self.reinsert_unless_lost(sess, polled).await;
                    }
                }
                Ok(IdleResponse::NewData(resp)) => {
                    drop(stopper);

                    let mut exists = Vec::new();
                    let mut label_refresh = Vec::new();
                    if let Err(err) = self
                        .process_idle_response(resp.parsed(), &mut exists, &mut label_refresh)
                        .await
                    {
                        log_backend_event("BACKEND", &format!("idle processing failed: {err:?}"));
                    }

                    self.collect_pending_idle(&mut idle_handle, &mut exists, &mut label_refresh)
                        .await;

                    if exists.is_empty() && label_refresh.is_empty() {
                        continue;
                    }

                    match bounded(idle_handle.done()).await {
                        Ok(mut sess) => {
                            let applied = self
                                .apply_idle_updates(&mut sess, exists, label_refresh)
                                .await;
                            self.reinsert_unless_lost(sess, applied).await;
                        }
                        Err(err) => {
                            log_backend_event(
                                "BACKEND",
                                &format!("idle could not be completed: {err:?}"),
                            );
                        }
                    }
                }
                Err(err) => {
                    if let Ok(sess) = bounded(idle_handle.done()).await {
                        self.reinsert_session(sess).await;
                    }
                    if !self
                        .idle_setback(
                            "idle wait",
                            &anyhow::Error::new(err),
                            &mut failures,
                            &mut stop_rx,
                        )
                        .await
                    {
                        return;
                    }
                }
            }
        }
    }

    fn poll_interval(&self) -> Duration {
        if cfg!(test) {
            Duration::from_millis(20)
        } else {
            POLL_INTERVAL
        }
    }

    /// Note that the connection is up and listening, which is as close to "it
    /// is fine" as [`Self::idle_task`] gets to know.
    fn note_synced(&self, failures: &mut u32) {
        if *failures > 0 {
            log_backend_event(
                "BACKEND",
                &format!("idle recovered after {failures} failed attempt(s)"),
            );
            *failures = 0;
        }
        if self.sync_trouble_reported.swap(false, Ordering::SeqCst) {
            self.emit_event(BackendEvent::SyncRecovered);
        }
    }

    /// Note that the IDLE session could not be kept up, and wait before trying
    /// again.  Answers whether the loop should carry on.
    ///
    /// The wait is abandoned the moment the loop is asked to stop.  Every
    /// action pauses IDLE and blocks until this task has noticed, so a wait
    /// that ran to its end regardless would hold up the client for as long as
    /// the backoff had grown to.
    async fn idle_setback(
        &self,
        what: &str,
        err: &anyhow::Error,
        failures: &mut u32,
        stop_rx: &mut oneshot::Receiver<()>,
    ) -> bool {
        *failures += 1;
        log_backend_event(
            "BACKEND",
            &format!("{what} failed ({failures} in a row): {err:?}"),
        );

        if *failures >= FAILURES_BEFORE_REPORT
            && !self.sync_trouble_reported.swap(true, Ordering::SeqCst)
        {
            self.emit_event(BackendEvent::SyncTrouble(format!(
                "Not syncing: {}. Retrying...",
                err.root_cause()
            )));
        }

        tokio::select! {
            _ = &mut *stop_rx => false,
            _ = tokio_time::sleep(retry_backoff(*failures)) => true,
        }
    }

    /// Pick up IDLE notifications that have already arrived, without waiting
    /// for new ones.
    async fn collect_pending_idle(
        &self,
        idle_handle: &mut AsyncIdleHandle,
        exists: &mut Vec<u32>,
        label_refresh: &mut Vec<u32>,
    ) {
        loop {
            let (next_wait, next_stopper) = idle_handle.wait_with_timeout(Duration::from_millis(0));
            let outcome = next_wait.await;
            drop(next_stopper);

            match outcome {
                Ok(IdleResponse::NewData(resp)) => {
                    if let Err(err) = self
                        .process_idle_response(resp.parsed(), exists, label_refresh)
                        .await
                    {
                        log_backend_event("BACKEND", &format!("idle processing failed: {err:?}"));
                    }
                }
                Ok(IdleResponse::Timeout) | Ok(IdleResponse::ManualInterrupt) => break,
                Err(err) => {
                    log_backend_event("BACKEND", &format!("idle follow-up wait failed: {err:?}"));
                    break;
                }
            }
        }
    }

    /// Act on the notifications gathered while IDLE was running, now that the
    /// session is usable again.
    ///
    /// Fails only if the connection is lost along the way.
    async fn apply_idle_updates(
        &self,
        session: &mut AsyncSession,
        exists: Vec<u32>,
        mut label_refresh: Vec<u32>,
    ) -> Result<()> {
        for count in exists {
            tolerate(
                "idle EXISTS handling",
                self.drain_exists(session, Some(count)).await,
            )?;
        }

        if label_refresh.is_empty() {
            return Ok(());
        }

        label_refresh.sort_unstable();
        label_refresh.dedup();
        let uid_set = label_refresh
            .iter()
            .map(|uid| uid.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let command = format!("UID FETCH {uid_set}");
        let refreshed = async {
            let (label_exists, _) = self.fetch_labels(session, &command).await?;
            self.drain_exists(session, label_exists).await
        }
        .await;
        tolerate("label refresh", refreshed)
    }

    /// Hand an IDLE session back for others to use -- unless `outcome` says
    /// the connection behind it is gone, in which case it is dropped and the
    /// next user connects afresh.
    async fn reinsert_unless_lost(&self, session: AsyncSession, outcome: Result<()>) {
        match tolerate("idle follow-up", outcome) {
            Ok(()) => self.reinsert_session(session).await,
            Err(err) => log_backend_event("BACKEND", &format!("idle session lost: {err:?}")),
        }
    }

    async fn process_idle_response(
        &self,
        response: &Response<'_>,
        pending_exists: &mut Vec<u32>,
        pending_labels: &mut Vec<u32>,
    ) -> Result<()> {
        match response {
            Response::Expunge(seq) => {
                log_backend_event("BACKEND", &format!("processing EXPUNGE for seq {seq}"));
                self.handle_expunge(*seq).await;
            }
            Response::MailboxData(MailboxDatum::Exists(count)) => {
                log_backend_event("BACKEND", &format!("queueing EXISTS with count {count}"));
                pending_exists.push(*count);
            }
            Response::Fetch(seq, attrs) => {
                log_backend_event("BACKEND", &format!("processing FETCH update for seq {seq}"));
                if let Some(uid) = self.handle_fetch_update(*seq, attrs).await? {
                    log_backend_event("BACKEND", &format!("queueing label refresh for uid {uid}"));
                    pending_labels.push(uid);
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// Fetch the messages announced by `initial`, then keep going for as long
    /// as doing so turns up further announcements.
    ///
    /// Every FETCH issued along the way can itself carry an untagged EXISTS, so
    /// one pass is not enough on a busy mailbox.  The round cap stops a server
    /// that announces another message on every pass from pinning us here; what
    /// is left over is picked up by the next IDLE cycle.
    async fn drain_exists(&self, session: &mut AsyncSession, initial: Option<u32>) -> Result<()> {
        let mut pending = max_exists(initial, take_unsolicited_exists(session));
        for _ in 0..MAX_EXISTS_DRAIN_ROUNDS {
            let Some(count) = pending else {
                break;
            };
            pending = self.handle_exists(session, count).await?;
        }
        Ok(())
    }

    /// Returns the highest EXISTS observed while fetching, if any.
    async fn handle_exists(
        &self,
        session: &mut AsyncSession,
        remote_count: u32,
    ) -> Result<Option<u32>> {
        let (range, fetch_exists) = self.collect_new_messages(session, remote_count).await?;
        let Some(range) = range else {
            return Ok(fetch_exists);
        };

        let (label_exists, _) = self
            .fetch_labels(session, &format!("FETCH {range}"))
            .await?;
        Ok(max_exists(fetch_exists, label_exists))
    }

    /// Returns the range that was fetched, plus the highest EXISTS seen while
    /// fetching it.
    async fn collect_new_messages(
        &self,
        session: &mut AsyncSession,
        remote_count: u32,
    ) -> Result<(Option<String>, Option<u32>)> {
        let start = {
            let mut state = self.state.lock().await;
            let expected = state.expected_exists();
            if remote_count <= expected {
                state.set_expected_exists(remote_count);
                return Ok((None, None));
            }
            let start = expected + 1;
            state.set_expected_exists(remote_count);
            start
        };

        if start > remote_count {
            return Ok((None, None));
        }

        let range = sequence_range(start, remote_count);

        let (stored_messages, fetch_exists) = self
            .fetch_message_range(session, start, remote_count)
            .await
            .with_context(|| format!("fetching new message range {range}"))?;

        if stored_messages.is_empty() {
            return Ok((None, fetch_exists));
        }

        let mut to_emit = Vec::with_capacity(stored_messages.len());
        {
            let mut state = self.state.lock().await;
            for stored in stored_messages {
                let message = stored.message.clone();
                state.insert(stored);
                to_emit.push(message);
            }
            // A session replaced on the way has set the count back to what was
            // in the list before these.
            let newest = state.seq_to_id.keys().next_back().copied().unwrap_or(0);
            let expected = state.expected_exists().max(newest);
            state.set_expected_exists(expected);
        }

        let ids: Vec<MessageId> = to_emit.iter().map(|message| message.id).collect();
        // Without their labels so far.  They are newer than all the cache is
        // known to be up to date with, so those are asked for the next time.
        self.remember(&ids).await;
        for message in to_emit {
            self.emit_event(BackendEvent::NewMessage(message));
        }
        self.tell_cache_trouble();

        Ok((Some(range), fetch_exists))
    }

    async fn handle_fetch_update(
        &self,
        seq: u32,
        attrs: &[AttributeValue<'_>],
    ) -> Result<Option<u32>> {
        let mut flags: Option<Vec<String>> = None;
        let labels = gmail_labels(attrs);
        let mut uid = None;

        for attr in attrs {
            match attr {
                AttributeValue::Flags(list) => {
                    let snapshot = list.iter().map(|flag| flag.as_ref().to_string()).collect();
                    flags = Some(snapshot);
                }
                AttributeValue::Uid(value) => uid = Some(*value),
                _ => {}
            }
        }

        // A server that reports a change on its own need not say the UID.
        let uid = match uid {
            Some(uid) => uid,
            None => {
                let state = self.state.lock().await;
                let known = state.seq_to_id.get(&seq);
                match known.and_then(|id| state.messages.get(id)) {
                    Some(stored) => stored.uid,
                    None => return Ok(None),
                }
            }
        };

        let mut updated_message = None;
        if flags.is_some() || labels.is_some() {
            let mut state = self.state.lock().await;
            let mut changed = false;

            let mut importance = None;
            if let Some(flag_list) = flags {
                let (status, starred, answered, forwarded, important, draft) =
                    summarize_flags_from_names(flag_list.iter().map(|s| s.as_str()));
                importance = (!self.features().gmail).then_some(important);
                if state
                    .apply_flag_values(uid, status, starred, answered, forwarded, draft)
                    .is_some()
                {
                    changed = true;
                }
            }

            if let Some(important) = importance
                && state.apply_importance(uid, important).is_some()
            {
                changed = true;
            }

            if let Some(label_list) = labels
                && state.update_labels(uid, label_list).is_some()
            {
                changed = true;
            }

            if changed
                && let Some(id) = state.uid_to_id.get(&uid).copied()
                && let Some(stored) = state.messages.get(&id)
            {
                updated_message = Some(stored.message.clone());
            }
        }

        if let Some(message) = updated_message {
            self.emit_event(BackendEvent::MessageFlagsChanged(message));
        }

        Ok(Some(uid))
    }

    async fn handle_expunge(&self, seq: u32) {
        let removed = {
            let mut state = self.state.lock().await;
            state.expunge(seq)
        };

        if let Some(msg) = removed {
            log_backend_event(
                "BACKEND",
                &format!("emitting MessageDeleted for id {} (seq {seq})", msg.id),
            );
            self.emit_event(BackendEvent::MessageDeleted(msg.id));
        }
    }

    async fn apply_action_internal(&self, action: &Action) -> Result<()> {
        let id = action.message_id;
        let (folder, uid) =
            message_location(id).ok_or_else(|| anyhow!("message {id} names no folder"))?;
        let commands = self.commands_for(action.action_type, folder).await?;

        let open = *self.current_mailbox.lock().await;
        // A search can be ahead of the backfill.
        if folder != open || !self.is_listed(id).await {
            return self.apply_in_folder(folder, open, &[uid], &commands).await;
        }

        for command in commands {
            match command {
                ActionCommand::Move(target) => self.move_message(id, &target).await?,
                ActionCommand::Flags(query) => self.update_flags(id, query).await?,
                ActionCommand::Labels(query) => self.update_gmail_labels(id, &query).await?,
            }
        }
        Ok(())
    }

    async fn commands_for(
        &self,
        action_type: ActionType,
        folder: MailboxKind,
    ) -> Result<Vec<ActionCommand>> {
        let labels = self.labels.lock().await;
        ActionCommand::for_action(action_type, folder, &labels, self.features().gmail)
    }

    /// Apply `actions`, which [`Self::count_movable_together`] has found to be
    /// one and the same move.
    async fn move_together(&self, actions: &[Action]) -> Result<()> {
        let ids: Vec<MessageId> = actions.iter().map(|action| action.message_id).collect();
        let first = &actions[0];
        let (folder, _) = message_location(first.message_id)
            .ok_or_else(|| anyhow!("message {} names no folder", first.message_id))?;
        let commands = self.commands_for(first.action_type, folder).await?;

        let open = *self.current_mailbox.lock().await;
        if folder == open
            && let [ActionCommand::Move(target)] = commands.as_slice()
            && self.is_listed(first.message_id).await
        {
            return self.move_messages(&ids, target).await;
        }
        let locations = ids.iter().filter_map(|id| message_location(*id));
        let uids: Vec<u32> = locations.map(|(_, uid)| uid).collect();
        self.apply_in_folder(folder, open, &uids, &commands).await
    }

    /// Run `commands` on `uids` in `folder`, which is not the folder the session
    /// has open.
    ///
    /// The UI goes on committing a batch after the user has moved to another
    /// folder, and a UID means nothing outside its own folder.  So the command
    /// runs where the message was listed: select that folder, act, and select
    /// the open one again, all under one hold of the session so that nothing
    /// else issues a command in between.  The cache describes the open folder
    /// only and is left alone.
    async fn apply_in_folder(
        &self,
        folder: MailboxKind,
        open: MailboxKind,
        uids: &[u32],
        commands: &[ActionCommand],
    ) -> Result<()> {
        let folder_name = self.mailbox_name(folder).await?;
        let open_name = self.mailbox_name(open).await?;
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;

        let result = async {
            self.select(session, &folder_name).await?;
            let set = uid_set(uids);
            for command in commands {
                match command {
                    ActionCommand::Move(target) => self.move_uids(session, uids, target).await,
                    ActionCommand::Flags(query) => {
                        let command = format!("UID STORE {set} {query}");
                        bounded(session.run_command_and_check_ok(command)).await
                    }
                    ActionCommand::Labels(query) => {
                        let command = format!("UID STORE {set} {query}");
                        bounded(session.run_command_and_check_ok(command)).await
                    }
                }
                .with_context(|| format!("applying the action in {folder_name}"))?;
            }
            Ok(())
        }
        .await;

        // On a connection that has stopped answering, selecting the open
        // folder again would only sit out another timeout.  Without a session
        // the next IDLE dials afresh and opens the right folder anyway.
        if result.as_ref().is_err_and(is_connection_lost) {
            *guard = None;
            return result;
        }

        match self.select(session, &open_name).await {
            // Messages may have come and gone while the other folder was open.
            // Without its list in order the session is no good.
            Ok(mailbox) => {
                let caught_up = async {
                    let count = match self.reconcile(session, &mailbox).await? {
                        Some((uids, _)) => uids.len() as u32,
                        None => mailbox.exists,
                    };
                    tolerate(
                        "EXISTS handling",
                        self.drain_exists(session, Some(count)).await,
                    )
                }
                .await;
                if let Err(err) = caught_up {
                    log_backend_event(
                        "BACKEND",
                        &format!("catching up with {open_name} failed: {err:?}"),
                    );
                    *guard = None;
                }
            }
            // Kept, the session would carry on in the wrong folder.  Without
            // one, the next IDLE dials afresh and opens the right one.
            Err(err) => {
                log_backend_event(
                    "BACKEND",
                    &format!("reselecting {open_name} failed: {err:?}"),
                );
                *guard = None;
            }
        }

        result
    }

    /// Move the messages with `uids` out of the open mailbox to `target`.
    async fn move_uids(
        &self,
        session: &mut AsyncSession,
        uids: &[u32],
        target: &str,
    ) -> Result<()> {
        let features = self.features();
        let set = uid_set(uids);
        if features.moves {
            return bounded(session.uid_mv(&set, target)).await;
        }

        bounded(session.uid_copy(&set, target)).await?;
        let mark =
            |uids: &str, sign: char| format!("UID STORE {uids} {sign}FLAGS.SILENT (\\Deleted)");
        bounded(session.run_command_and_check_ok(mark(&set, '+'))).await?;
        if features.uid_expunge {
            return bounded(session.run_command_and_check_ok(format!("UID EXPUNGE {set}"))).await;
        }

        // EXPUNGE takes everything that is marked, and what another program
        // marked is not ours to remove.  So those lose the mark for as long as
        // it takes.
        let others = bounded(session.uid_search("DELETED"))
            .await?
            .into_iter()
            .filter(|other| !uids.contains(other))
            .map(|other| other.to_string())
            .collect::<Vec<_>>()
            .join(",");
        if others.is_empty() {
            return bounded(session.run_command_and_check_ok("EXPUNGE")).await;
        }
        bounded(session.run_command_and_check_ok(mark(&others, '-'))).await?;
        let expunged = bounded(session.run_command_and_check_ok("EXPUNGE")).await;
        let marked = bounded(session.run_command_and_check_ok(mark(&others, '+'))).await;
        expunged.and(marked)
    }

    async fn move_message(&self, message_id: MessageId, target: &str) -> Result<()> {
        let (uid, seq) = {
            let state = self.state.lock().await;
            let stored = state
                .messages
                .get(&message_id)
                .ok_or_else(|| anyhow!("message {message_id} not found"))?;
            (stored.uid, stored.seq)
        };

        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        let moved = self.move_uids(session, &[uid], target).await;
        retire_if_lost(&mut guard, moved)
            .with_context(|| format!("moving message {message_id} to {target}"))?;

        {
            let mut state = self.state.lock().await;
            state.expunge(seq);
        }
        self.emit_event(BackendEvent::MessageDeleted(message_id));

        // The server answers a MOVE with an EXPUNGE and the EXISTS that
        // follows from it, and async-imap parks both.  Read them now, while
        // they still describe the mailbox as it is: left to pile up across a
        // batch of moves, they fill async-imap's channel -- which then drops
        // whatever comes after -- and the next look at it takes an EXISTS from
        // a thousand messages ago for new mail.  The move itself is done
        // either way, so trouble here is logged, not reported as its failure.
        let Some(session) = guard.as_mut() else {
            return Ok(());
        };
        let drained = self.drain_exists(session, None).await;
        if let Err(err) = retire_if_lost(&mut guard, drained) {
            log_backend_event(
                "BACKEND",
                &format!("EXISTS handling after a move failed: {err:?}"),
            );
        }
        Ok(())
    }

    /// Move all of `ids`, which are in the open folder, with a single command.
    ///
    /// If that fails, those that have moved anyway are off the list.
    async fn move_messages(&self, ids: &[MessageId], target: &str) -> Result<()> {
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        let uids: Vec<u32> = {
            let state = self.state.lock().await;
            let listed = ids.iter().filter_map(|id| state.messages.get(id));
            listed.map(|stored| stored.uid).collect()
        };
        // Someone else has removed them in the meantime.
        if uids.is_empty() {
            return Ok(());
        }

        // Every EXPUNGE counts from where the one before it left off, so they
        // are applied as they come in.
        let command = format!("UID MOVE {} {}", uid_set(&uids), quoted(target)?);
        let answered = self.run_for_outcome(session, &command).await;
        let (exists, outcome) = retire_if_lost(&mut guard, answered)
            .with_context(|| format!("moving {} messages to {target}", uids.len()))?;

        if outcome.is_ok() {
            // Those the server has not said a word about.
            for id in ids {
                let seq = {
                    let state = self.state.lock().await;
                    state.messages.get(id).map(|stored| stored.seq)
                };
                if let Some(seq) = seq {
                    self.handle_expunge(seq).await;
                }
            }
        }

        // The move is over either way, so trouble here is only logged.
        if let Some(session) = guard.as_mut() {
            let drained = self.drain_exists(session, exists).await;
            if let Err(err) = retire_if_lost(&mut guard, drained) {
                log_backend_event(
                    "BACKEND",
                    &format!("EXISTS handling after a move failed: {err:?}"),
                );
            }
        }
        outcome.with_context(|| format!("moving {} messages to {target}", uids.len()))
    }

    async fn update_flags(&self, message_id: MessageId, query: &str) -> Result<()> {
        let uid = {
            let state = self.state.lock().await;
            state
                .messages
                .get(&message_id)
                .map(|stored| stored.uid)
                .ok_or_else(|| anyhow!("message {message_id} not found"))?
        };

        let command = format!("UID STORE {uid} {query}");
        let mut guard = self.session.lock().await;
        let session = guard
            .as_mut()
            .ok_or_else(|| anyhow!("IMAP session is not available"))?;
        let stored = async {
            let (exists, outcome) = self.run_for_outcome(session, &command).await?;
            outcome?;
            tolerate(
                "EXISTS handling after a flag change",
                self.drain_exists(session, exists).await,
            )
        }
        .await;
        retire_if_lost(&mut guard, stored)
    }

    /// Update Gmail labels via the X-GM-LABELS extension.
    ///
    /// The label response goes through `handle_fetch_update`, which updates both
    /// `message.labels` and `message.important`.
    async fn update_gmail_labels(&self, message_id: MessageId, query: &str) -> Result<()> {
        let uid = {
            let state = self.state.lock().await;
            state
                .messages
                .get(&message_id)
                .map(|stored| stored.uid)
                .ok_or_else(|| anyhow!("message {message_id} not found"))?
        };

        let command = format!("UID STORE {uid} {query}");
        {
            let mut guard = self.session.lock().await;
            let session = guard
                .as_mut()
                .ok_or_else(|| anyhow!("IMAP session is not available"))?;
            let updated = async {
                let label_exists = self.run_reading_updates(session, &command).await?;
                self.drain_exists(session, label_exists).await
            }
            .await;
            retire_if_lost(&mut guard, updated)?;
        }

        Ok(())
    }

    /// Retire a session the server has hung up on.
    ///
    /// Leaving it in place is worse than having none: `ensure_connected` only
    /// dials when the slot is empty, so the next task to pick the session up
    /// sends its command into a closed socket, fails, and only reconnects
    /// after that -- five seconds and two confusing errors later.
    async fn discard_session(&self) {
        let mut guard = self.session.lock().await;
        *guard = None;
    }

    async fn reinsert_session(&self, session: AsyncSession) {
        let mut guard = self.session.lock().await;
        *guard = Some(session);
    }

    fn emit_event(&self, event: BackendEvent) {
        if let Some(sender) = self.events.lock().unwrap().as_ref() {
            let _ = sender.send(event);
        }
    }
}

impl Listing {
    fn expunge(&mut self, seq: u32) {
        self.count = self.count.saturating_sub(1);
        if (1..=self.uids.len()).contains(&(seq as usize)) {
            self.uids.remove(seq as usize - 1);
        }
    }
}

impl SharedState {
    /// None of the `count` messages of the mailbox is loaded yet.
    fn start_at(&mut self, count: u32) {
        self.set_expected_exists(count);
        self.backfill_below = Some(count + 1);
    }

    fn set_expected_exists(&mut self, count: u32) {
        self.expected_exists = count;
    }

    fn expected_exists(&self) -> u32 {
        self.expected_exists
    }

    /// Have another backfill started, but not at once: the last one lost every
    /// connection it was given, and the next may do so, too.
    fn postpone_backfill(&mut self) {
        self.failed_backfills += 1;
        let wait = if cfg!(test) {
            Duration::from_millis(20)
        } else {
            retry_backoff(self.failed_backfills)
        };
        self.backfill_due = true;
        self.backfill_not_before = Some(tokio_time::Instant::now() + wait);
    }

    /// How long to wait before starting a backfill, if one is due.
    fn backfill_in(&self) -> Option<Duration> {
        let now = tokio_time::Instant::now();
        let wait = self
            .backfill_not_before
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
        self.backfill_due.then_some(wait)
    }

    /// Those of `uids` that the backfill is going to come across.  New mail is
    /// not among them, as the server has yet to announce it.
    fn missing_among(&self, uids: &[u32]) -> Vec<u32> {
        let newest = self.uid_to_id.keys().max().copied().unwrap_or(0);
        uids.iter()
            .copied()
            .filter(|uid| *uid < newest && !self.uid_to_id.contains_key(uid))
            .collect()
    }

    /// The messages in `range` that are on the list with all there is to know.
    /// Those that a search was ahead with have yet to be loaded.
    fn loaded(&self, range: impl RangeBounds<u32>) -> impl DoubleEndedIterator<Item = u32> {
        let listed = self.seq_to_id.range(range);
        listed
            .filter(|(_, id)| !self.ahead.contains(id))
            .map(|(seq, _)| *seq)
    }

    /// The next messages to load, working backwards: a range of which none is on
    /// the list, and either all or none can be [confirmed](Self::unconfirmed).
    fn next_backfill_range(&self, batch_size: usize) -> Option<(u32, u32)> {
        let below = match self.backfill_below {
            Some(below) => below,
            None => self.seq_to_id.keys().next_back().copied()? + 1,
        };
        let mut end = below.checked_sub(1)?;
        let mut loaded = self.loaded(..below).rev();
        let mut next_loaded = loaded.next();
        while next_loaded == Some(end) && end > 0 {
            end -= 1;
            next_loaded = loaded.next();
        }
        if end == 0 {
            return None;
        }
        let is_unconfirmed = self.is_unconfirmed(end);
        let size = if is_unconfirmed {
            CONFIRM_BATCH_SIZE
        } else {
            batch_size as u32
        };
        let lowest = (end + 1)
            .saturating_sub(size)
            .max(next_loaded.map_or(1, |seq| seq + 1));
        let start = (lowest..end)
            .rev()
            .take_while(|seq| self.is_unconfirmed(*seq) == is_unconfirmed)
            .last()
            .unwrap_or(end);
        Some((start, end))
    }

    /// The next messages to refresh the flags of, working backwards.
    fn next_refresh_range(&self) -> Option<(u32, u32)> {
        let below = self.refresh_below?;
        let oldest = self.loaded(..).next()?;
        let start = oldest.max(below.saturating_sub(REFRESH_BATCH_SIZE));
        (oldest < below).then_some((start, below - 1))
    }

    /// Whether the message `seq` is in the cache, but not on the list yet.
    fn is_unconfirmed(&self, seq: u32) -> bool {
        (seq as usize)
            .checked_sub(1)
            .and_then(|index| self.uids.get(index))
            .is_some_and(|uid| self.unconfirmed.contains_key(uid))
    }

    /// The parts of `start..=end` that are not on the list.
    fn missing_ranges(&self, start: u32, end: u32) -> Vec<(u32, u32)> {
        let mut missing = Vec::new();
        let mut next = start;
        for seq in self.loaded(start..=end) {
            if seq > next {
                missing.push((next, seq - 1));
            }
            next = seq + 1;
        }
        if next <= end {
            missing.push((next, end));
        }
        missing
    }

    fn expunge(&mut self, seq: u32) -> Option<Message> {
        if self.expected_exists > 0 {
            self.expected_exists -= 1;
        }
        if (1..=self.uids.len()).contains(&(seq as usize)) {
            self.uids.remove(seq as usize - 1);
        }
        for below in [&mut self.backfill_below, &mut self.refresh_below] {
            if let Some(below) = below
                && seq < *below
            {
                *below -= 1;
            }
        }
        self.remove_by_seq(seq)
    }

    /// Match the cache against `uids`, every UID in the mailbox in the order of
    /// their sequence numbers.
    ///
    /// Afterwards `expected_exists` counts the messages up to where unknown new
    /// ones begin, so that going on from there fetches exactly those.
    fn reconcile(&mut self, uids: &[u32], selected: &SelectedMailbox) -> Reconciled {
        // Under a new UIDVALIDITY the old UIDs say nothing: one that is in use
        // again belongs to some other message.
        let uid_validity = selected.uid_validity;
        let newest = self.uid_to_id.keys().chain(self.unconfirmed.keys()).max();
        let reset = matches!((self.uid_validity, uid_validity), (Some(old), Some(new)) if old != new)
            || selected.is_restored(newest.copied().unwrap_or(0), self.position.mod_seq);
        self.uid_validity = uid_validity.or(self.uid_validity);
        self.backfill_below = None;
        self.refresh_below = None;
        self.refreshed_to = None;
        if reset {
            self.unconfirmed.clear();
            self.confirmed_to = None;
        }
        self.uids = if self.unconfirmed.is_empty() {
            Vec::new()
        } else {
            uids.to_vec()
        };

        let newest_known = if reset {
            0
        } else {
            self.uid_to_id.keys().max().copied().unwrap_or(0)
        };
        let known = std::mem::take(&mut self.seq_to_id);
        let mut result = Reconciled {
            starts_over: reset,
            ..Reconciled::default()
        };
        for (old_seq, id) in known {
            let Some(stored) = self.messages.get_mut(&id) else {
                continue;
            };
            match uids.binary_search(&stored.uid) {
                Ok(index) if !reset => {
                    let seq = index as u32 + 1;
                    result.renumbered |= seq != old_seq;
                    stored.seq = seq;
                    stored.message.seq = seq;
                    self.seq_to_id.insert(seq, id);
                }
                _ => {
                    self.uid_to_id.remove(&stored.uid);
                    self.messages.remove(&id);
                    self.ahead.remove(&id);
                    result.removed.push(id);
                }
            }
        }

        let count = uids.len();
        let mut unseen = count - uids.partition_point(|uid| *uid <= newest_known);
        if self.messages.is_empty() && count > 0 {
            // Nothing left to work backwards from: start over with the latest,
            // the way the mailbox is loaded when it is opened.
            unseen = count.min(INITIAL_FETCH_LIMIT as usize);
            self.backfill_due = unseen < count;
        }
        self.set_expected_exists((count - unseen) as u32);
        result
    }

    /// Insert a message out of turn, which leaves the backfill where it is.
    fn insert_ahead(&mut self, stored: StoredMessage) {
        let id = stored.message.id;
        if !self.messages.contains_key(&id) {
            self.insert(stored);
            self.ahead.insert(id);
        }
    }

    fn insert(&mut self, mut stored: StoredMessage) {
        stored.message.seq = stored.seq;
        self.ahead.remove(&stored.message.id);
        self.seq_to_id.insert(stored.seq, stored.message.id);
        self.uid_to_id.insert(stored.uid, stored.message.id);
        self.messages.insert(stored.message.id, stored);
    }

    fn remove_by_seq(&mut self, seq: u32) -> Option<Message> {
        let removed = self.seq_to_id.remove(&seq).and_then(|id| {
            let stored = self.messages.remove(&id)?;
            self.uid_to_id.remove(&stored.uid);
            self.ahead.remove(&id);
            Some(stored.message)
        });

        let updates: Vec<(u32, MessageId)> = self
            .seq_to_id
            .range((seq + 1)..)
            .map(|(old_seq, msg_id)| (*old_seq, *msg_id))
            .collect();

        for (old_seq, msg_id) in updates {
            if let Some(entry) = self.messages.get_mut(&msg_id) {
                self.seq_to_id.remove(&old_seq);
                let new_seq = old_seq.saturating_sub(1);
                self.seq_to_id.insert(new_seq, msg_id);
                entry.seq = new_seq;
                entry.message.seq = new_seq;
            }
        }

        removed
    }

    fn apply_flag_values(
        &mut self,
        uid: u32,
        status: MessageStatus,
        starred: bool,
        answered: bool,
        forwarded: bool,
        draft: bool,
    ) -> Option<Message> {
        let id = *self.uid_to_id.get(&uid)?;
        let stored = self.messages.get_mut(&id)?;
        let mut updated = stored.message.clone();

        // Note: `important` is intentionally NOT updated here.  Gmail does not
        // include `\Important` in standard IMAP FLAGS — it only appears in
        // X-GM-LABELS, which is handled by `update_labels`.  For everyone
        // else there is `apply_importance`.
        let changed = status != updated.status
            || starred != updated.starred
            || answered != updated.answered
            || forwarded != updated.forwarded
            || draft != updated.draft;

        updated.status = status;
        updated.starred = starred;
        updated.answered = answered;
        updated.forwarded = forwarded;
        updated.draft = draft;

        if changed {
            stored.message = updated.clone();
            Some(updated)
        } else {
            None
        }
    }

    /// Note whether a message has the `$Important` keyword.
    fn apply_importance(&mut self, uid: u32, important: bool) -> Option<Message> {
        let id = self.uid_to_id.get(&uid)?;
        let message = &mut self.messages.get_mut(id)?.message;
        if message.important == important {
            return None;
        }
        message.important = important;
        Some(message.clone())
    }

    fn update_labels(&mut self, uid: u32, labels: Vec<String>) -> Option<Message> {
        let id = *self.uid_to_id.get(&uid)?;
        let stored = self.messages.get_mut(&id)?;
        let important = has_important_label(&labels);
        if stored.message.labels == labels && stored.message.important == important {
            return None;
        }
        stored.message.labels = labels;
        stored.message.important = important;
        Some(stored.message.clone())
    }
}

/// What a quoted string says, which the parser leaves as it was sent.
fn unescape(quoted: &str) -> String {
    let mut text = String::with_capacity(quoted.len());
    let mut chars = quoted.chars().peekable();
    while let Some(ch) = chars.next() {
        // Flags such as `\Inbox` are not quoted, and keep their backslash.
        match chars.next_if(|next| ch == '\\' && matches!(next, '\\' | '"')) {
            Some(escaped) => text.push(escaped),
            None => text.push(ch),
        }
    }
    text
}

/// The labels in the answer to a `FETCH` that asked for them, named like the
/// folders they are listed as.
fn gmail_labels(attrs: &[AttributeValue<'_>]) -> Option<Vec<String>> {
    attrs.iter().find_map(|attr| match attr {
        AttributeValue::GmailLabels(labels) => {
            let name = |label: &Cow<'_, str>| decode_mailbox_name(&unescape(label));
            Some(labels.iter().map(name).collect())
        }
        _ => None,
    })
}

/// Whether both are the same labels, in whatever order.
fn is_same_set(some: &[String], others: &[String]) -> bool {
    some == others
        || some.len() == others.len()
            && some.iter().collect::<HashSet<_>>() == others.iter().collect::<HashSet<_>>()
}

fn has_important_label(labels: &[String]) -> bool {
    // Gmail may send \Important as either a flag atom (`\Important`,
    // one backslash) or a quoted string (`"\\Important"`, which the IMAP
    // parser keeps as two backslashes since nom's `escaped` does not
    // unescape).  Match both representations.
    labels.iter().any(|label| {
        label.eq_ignore_ascii_case("\\Important") || label.eq_ignore_ascii_case("\\\\Important")
    })
}

/// Where the content of a message is in the cache: by folder, `UIDVALIDITY` and
/// UID.
///
/// When it arrived and its size are part of the name, so that no other message
/// is ever taken for it, even if the server confuses the two.
fn content_path(
    folder: &str,
    uid_validity: u32,
    uid: u32,
    arrived: i64,
    size: usize,
) -> [String; 3] {
    [
        digest(folder),
        uid_validity.to_string(),
        format!("{uid}-{arrived}-{size}"),
    ]
}

/// Open the folder `name` without changing anything in it.  Returns its
/// `UIDVALIDITY`.
async fn examine(session: &mut AsyncSession, name: &str) -> Result<Option<u32>> {
    let mailbox = bounded(session.examine(name))
        .await
        .with_context(|| format!("opening mailbox {name}"))?;
    Ok(mailbox.uid_validity)
}

/// What there is to list of these messages.  All Mail has to be open.
async fn fetch_from_all_mail(session: &mut AsyncSession, uids: &[u32]) -> Result<Vec<Message>> {
    let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
    let command = format!("UID FETCH {} {FETCH_THREAD_QUERY}", uids.join(","));
    fetch_each(session, &command, |attrs| {
        build_message_from_attrs(MailboxKind::Archive, 0, attrs)
            .transpose()
            .map(|stored| {
                let mut message = stored?.message;
                message.labels = gmail_labels(attrs).unwrap_or_default();
                message.important = has_important_label(&message.labels);
                Ok(message)
            })
    })
    .await?
    .into_iter()
    .collect()
}

/// The folder a message from All Mail counts as being in: see
/// [`FoundMessages::messages`].
fn main_folder(message: &Message) -> MailboxKind {
    // See `has_important_label` for the backslashes.
    let is_in = |name: &str| {
        let mut labels = message.labels.iter();
        labels.any(|label| label.starts_with('\\') && label.trim_start_matches('\\') == name)
    };
    if is_in("Inbox") {
        MailboxKind::Inbox
    } else if message.draft {
        MailboxKind::Drafts
    } else if is_in("Sent") {
        MailboxKind::Sent
    } else {
        MailboxKind::Archive
    }
}

/// The command that searches the open folder for `query`, in the pieces to send
/// it in: the server has to ask for what comes after each but the last.  None
/// if there is nothing to search for.
///
/// Gmail understands all that its own search field does.  For any other server,
/// this is where the query is taken apart.
fn search_command(query: &str, gmail: bool) -> Option<Vec<String>> {
    let query = query.replace(char::is_control, " ");
    let terms = if gmail {
        vec![("X-GM-RAW", query.trim())]
    } else {
        let terms = search_query::parse(&query).into_iter();
        terms
            .map(|term| match term {
                Term::Text { text, .. } => ("TEXT", text),
                Term::From(sender) => ("FROM", sender),
                Term::List(id) => ("HEADER \"List-Id\"", id),
            })
            .collect()
    };

    let mut pieces = Vec::new();
    let mut piece = "UID SEARCH".to_string();
    if !query.is_ascii() {
        piece.push_str(" CHARSET UTF-8");
    }
    let mut is_empty = true;
    for (key, term) in terms.into_iter().filter(|(_, term)| !term.is_empty()) {
        is_empty = false;
        if term.is_ascii() {
            let term = term.replace('\\', "\\\\").replace('"', "\\\"");
            piece.push_str(&format!(" {key} \"{term}\""));
        } else {
            // Quotes are for ASCII only.
            piece.push_str(&format!(" {key} {{{}}}", term.len()));
            pieces.push(std::mem::replace(&mut piece, term.to_string()));
        }
    }
    pieces.push(piece);
    (!is_empty).then_some(pieces)
}

/// Run a [`search_command`] and collect the UIDs it finds.
///
/// `Session::uid_search` takes a refusal for an answer without matches.
async fn run_search(session: &mut AsyncSession, command: &[String]) -> Result<Vec<u32>> {
    let (first, rest) = command.split_first().context("an empty command")?;
    let mut rest = rest.iter();
    let tag = session.run_command(first).await?;
    let mut uids = Vec::new();
    loop {
        let Some(response) = session.read_response().await? else {
            return Err(ConnectionLost.into());
        };
        match response.parsed() {
            Response::Continue { .. } => {
                let piece = rest.next().context("the server expects more")?;
                session.run_command_untagged(piece).await?;
            }
            Response::MailboxData(MailboxDatum::Search(found)) => uids.extend(found),
            Response::Done {
                tag: done,
                status,
                outcome,
            } if *done == tag => {
                return match status {
                    Status::Ok => Ok(uids),
                    _ => Err(anyhow!(
                        "the server refuses: {}",
                        outcome.information.as_deref().unwrap_or("no reason given")
                    )),
                };
            }
            Response::Data {
                status: Status::Bye,
                ..
            } => return Err(ConnectionLost.into()),
            _ => {}
        }
    }
}

/// Run `command`, some form of `FETCH`, and collect what `read` makes of the
/// answers.
async fn fetch_each<T>(
    session: &mut AsyncSession,
    command: &str,
    read: impl Fn(&[AttributeValue<'_>]) -> Option<T>,
) -> Result<Vec<T>> {
    let tag = bounded(session.run_command(command))
        .await
        .with_context(|| format!("issuing command `{command}`"))?;
    let mut found = Vec::new();
    loop {
        let Some(response) = bounded(session.read_response())
            .await
            .with_context(|| format!("reading the response to `{command}`"))?
        else {
            return Err(ConnectionLost.into());
        };
        match response.parsed() {
            Response::Fetch(_, attrs) => found.extend(read(attrs)),
            Response::Done {
                tag: done_tag,
                status,
                ..
            } if done_tag == &tag => {
                return match status {
                    Status::Ok => Ok(found),
                    _ => Err(anyhow!("the server refused `{command}`")),
                };
            }
            Response::Data {
                status: Status::Bye,
                ..
            } => return Err(ConnectionLost.into()),
            _ => {}
        }
    }
}

/// All of the message with `uid` in the folder that `session` has open.
async fn fetch_source(
    session: &mut AsyncSession,
    uid: u32,
    size: usize,
) -> Result<Option<Vec<u8>>> {
    // It arrives as a single response, so its limit grows with the message
    // instead of allowing one round trip.
    bounded_by(transfer_timeout(size), async {
        let mut raw = None;
        let mut fetches = session
            .uid_fetch(uid.to_string(), "(BODY.PEEK[])")
            .await
            .context("fetching full message")?;

        while let Some(fetch) = fetches.try_next().await? {
            if let Some(body) = fetch.body() {
                raw = Some(body.to_vec());
            }
        }
        Ok::<_, anyhow::Error>(raw)
    })
    .await
}

/// Does this LIST entry carry Gmail's `\Important` special-use attribute?
///
/// `\Important` (RFC 8457) is not one of the RFC 6154 attributes the IMAP
/// parser knows, so it arrives as `NameAttribute::Extension("\\Important")`.
/// Detecting it is the only locale-independent way to find the mailbox: Gmail
/// localises the name itself (`[Gmail]/Important`, `[Gmail]/Wichtig`, …).
fn has_important_attribute(attrs: &[NameAttribute<'_>]) -> bool {
    attrs.iter().any(|attr| match attr {
        NameAttribute::Extension(name) => {
            let trimmed = name.trim_start_matches('\\');
            trimmed.eq_ignore_ascii_case("Important")
        }
        _ => false,
    })
}

/// The id of the message with `uid` in `mailbox`.
///
/// UIDs count per folder, so UID 7 in the Inbox and UID 7 in the Archive
/// are as a rule two different messages.  The folder goes into the upper
/// half of the id, which keeps ids apart across folders and lets an action
/// find its way back to the folder the message was listed in.
///
/// A folder of the user's own is numbered after the ones Elma knows, by its
/// place in the [`Folder`] interner.
fn message_id(mailbox: MailboxKind, uid: u32) -> MessageId {
    let folder = match mailbox {
        MailboxKind::Folder(folder) => MailboxKind::ALL.len() + folder.index(),
        known => MailboxKind::ALL
            .iter()
            .position(|kind| *kind == known)
            .unwrap_or_default(),
    } as MessageId;
    ((folder + 1) << 32) | MessageId::from(uid)
}

/// The folder and UID a [`message_id`] was made from.
fn message_location(id: MessageId) -> Option<(MailboxKind, u32)> {
    let folder = usize::try_from(id >> 32).ok()?.checked_sub(1)?;
    let mailbox = match MailboxKind::ALL.get(folder) {
        Some(known) => *known,
        None => MailboxKind::Folder(Folder::by_index(folder - MailboxKind::ALL.len())?),
    };
    Some((mailbox, id as u32))
}

/// Whether a line of `LIST` output is about a mailbox that can be opened.
fn is_selectable(attrs: &[NameAttribute<'_>]) -> bool {
    !attrs.iter().any(|attr| match attr {
        NameAttribute::NoSelect => true,
        // RFC 5258's, which the parser does not know by name.
        NameAttribute::Extension(name) => name
            .trim_start_matches('\\')
            .eq_ignore_ascii_case("NonExistent"),
        _ => false,
    })
}

/// The messages `start` to `end`, the way IMAP writes it.
fn sequence_range(start: u32, end: u32) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}:{end}")
    }
}

/// The sequence set for `numbers`, which ascend.
fn sequence_ranges(numbers: &[u32]) -> String {
    let ranges = numbers.chunk_by(|a, b| a + 1 == *b);
    let ranges: Vec<_> = ranges
        .map(|range| sequence_range(range[0], range[range.len() - 1]))
        .collect();
    ranges.join(",")
}

/// The mailbox a line of `LIST` output opens, or `None` for one that cannot
/// be opened -- a parent like `[Gmail]` that only holds other folders.
///
/// A folder `labels` names for a role comes back as that role, so a folder
/// picked from the list is the very one its shortcut opens.
fn folder_for_listing(
    name: &str,
    attrs: &[NameAttribute<'_>],
    labels: &SpecialMailboxes,
) -> Option<MailboxKind> {
    if !is_selectable(attrs) {
        return None;
    }
    if name.eq_ignore_ascii_case("INBOX") {
        return Some(MailboxKind::Inbox);
    }
    let known = [
        (&labels.archive, MailboxKind::Archive),
        (&labels.trash, MailboxKind::Trash),
        (&labels.spam, MailboxKind::Spam),
        (&labels.starred, MailboxKind::Starred),
        (&labels.important, MailboxKind::Important),
        (&labels.sent, MailboxKind::Sent),
        (&labels.drafts, MailboxKind::Drafts),
    ];
    Some(
        known
            .into_iter()
            .find(|(label, _)| label.as_deref() == Some(name))
            .map(|(_, kind)| kind)
            .unwrap_or_else(|| {
                MailboxKind::Folder(Folder::intern(name, &decode_mailbox_name(name)))
            }),
    )
}

/// A mailbox name as the user wrote it, from the modified UTF-7 IMAP sends it
/// in (RFC 3501, section 5.1.3): `Entw&APw-rfe` is `Entwürfe`.
///
/// Anything that does not decode is left as it came, which is still more
/// useful in a list than nothing.
fn decode_mailbox_name(name: &str) -> String {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD_NO_PAD;

    let mut decoded = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(start) = rest.find('&') {
        decoded.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('-') else {
            return name.to_string();
        };
        let encoded = &after[..end];
        if encoded.is_empty() {
            decoded.push('&');
        } else {
            let Ok(bytes) = STANDARD_NO_PAD.decode(encoded.replace(',', "/")) else {
                return name.to_string();
            };
            let (pairs, odd) = bytes.as_chunks::<2>();
            if !odd.is_empty() {
                return name.to_string();
            }
            let units = pairs.iter().map(|pair| u16::from_be_bytes(*pair));
            match char::decode_utf16(units).collect::<Result<String, _>>() {
                Ok(text) => decoded.push_str(&text),
                Err(_) => return name.to_string(),
            }
        }
        rest = &after[end + 1..];
    }
    decoded.push_str(rest);
    decoded
}

/// The opposite of [`decode_mailbox_name`].
fn encode_mailbox_name(name: &str) -> String {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD_NO_PAD;

    let mut encoded = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(first) = rest.chars().next() {
        let is_plain = |ch: char| matches!(ch, ' '..='~');
        let end = rest
            .find(|ch| is_plain(ch) != is_plain(first))
            .unwrap_or(rest.len());
        let (run, after) = rest.split_at(end);
        if is_plain(first) {
            encoded.push_str(&run.replace('&', "&-"));
        } else {
            let bytes: Vec<u8> = run.encode_utf16().flat_map(u16::to_be_bytes).collect();
            let run = STANDARD_NO_PAD.encode(bytes).replace('/', ",");
            encoded.push_str(&format!("&{run}-"));
        }
        rest = after;
    }
    encoded
}

/// The IMAP command behind an action, whichever folder it runs in.
enum ActionCommand {
    /// `UID MOVE` to the named mailbox.
    Move(String),
    /// `UID STORE` of standard flags.
    Flags(&'static str),
    /// `UID STORE` of Gmail labels.
    Labels(Cow<'static, str>),
}

impl ActionCommand {
    /// The commands behind an action on a message listed in `folder`, in the
    /// order they have to run.
    fn for_action(
        action_type: ActionType,
        folder: MailboxKind,
        labels: &SpecialMailboxes,
        gmail: bool,
    ) -> Result<Vec<Self>> {
        let move_to = |mailbox| labels.name(mailbox).map(|name| vec![Self::Move(name)]);
        // What archiving a message takes it out of.
        let is_place = matches!(
            folder,
            MailboxKind::Inbox | MailboxKind::Trash | MailboxKind::Spam
        );
        Ok(match action_type {
            // It is in All Mail as it is, and keeps the label of the folder.
            ActionType::Archive if gmail && !is_place => {
                vec![Self::Labels("-X-GM-LABELS (\\Inbox)".into())]
            }
            ActionType::Archive => move_to(MailboxKind::Archive)?,
            ActionType::Delete => move_to(MailboxKind::Trash)?,
            ActionType::MoveToSpam => move_to(MailboxKind::Spam)?,
            // Out of the inbox as well: that is what being archived means.
            ActionType::MoveToFolder {
                to: MailboxKind::Archive,
                ..
            } if gmail => {
                let mut commands = vec![Self::Labels("-X-GM-LABELS (\\Inbox)".into())];
                if matches!(folder, MailboxKind::Folder(_)) {
                    commands.extend(move_to(MailboxKind::Archive)?);
                }
                commands
            }
            ActionType::MoveToFolder {
                to: MailboxKind::Inbox,
                ..
            } if gmail && !is_place && !matches!(folder, MailboxKind::Folder(_)) => {
                vec![Self::Labels("+X-GM-LABELS (\\Inbox)".into())]
            }
            ActionType::MoveToFolder { to, .. } if gmail => Self::file(labels.name(to)?, folder),
            ActionType::MoveToFolder { to, .. } => move_to(to)?,
            ActionType::MoveToInboxUnread => Self::restore("-FLAGS.SILENT (\\Seen)", folder, gmail),
            ActionType::MoveToInboxRead => Self::restore("+FLAGS.SILENT (\\Seen)", folder, gmail),
            ActionType::MarkAsRead => vec![Self::Flags("+FLAGS.SILENT (\\Seen)")],
            ActionType::MarkAsUnread => vec![Self::Flags("-FLAGS.SILENT (\\Seen)")],
            ActionType::MarkAsStarred => vec![Self::Flags("+FLAGS.SILENT (\\Flagged)")],
            ActionType::MarkAsUnstarred => vec![Self::Flags("-FLAGS.SILENT (\\Flagged)")],
            ActionType::MarkAsAnswered => vec![Self::Flags("+FLAGS.SILENT (\\Answered)")],
            ActionType::MarkAsForwarded => vec![Self::Flags("+FLAGS.SILENT ($Forwarded)")],
            ActionType::MarkAsImportant if gmail => {
                vec![Self::Labels("+X-GM-LABELS (\\Important)".into())]
            }
            ActionType::MarkAsUnimportant if gmail => {
                vec![Self::Labels("-X-GM-LABELS (\\Important)".into())]
            }
            ActionType::AddLabel(label) if gmail => vec![Self::label('+', &labels.name(label)?)],
            // Out of the open folder, which its messages are not labelled with.
            // They are in All Mail already, so that is all it does.
            ActionType::RemoveLabel(label) if gmail && label == folder => {
                move_to(MailboxKind::Archive)?
            }
            ActionType::RemoveLabel(label) if gmail => {
                vec![Self::label('-', &labels.name(label)?)]
            }
            ActionType::AddLabel(_) | ActionType::RemoveLabel(_) => {
                return Err(anyhow!("this account has no labels"));
            }
            // The keyword RFC 8457 has for it.
            ActionType::MarkAsImportant => vec![Self::Flags("+FLAGS.SILENT ($Important)")],
            ActionType::MarkAsUnimportant => vec![Self::Flags("-FLAGS.SILENT ($Important)")],
        })
    }

    /// Whether `commands` take the message out of the folder it is listed in.
    fn is_moving(commands: &[Self]) -> bool {
        commands.iter().any(|it| matches!(it, Self::Move(_)))
    }

    /// Add the label `name` with `+`, or remove it with `-`.
    fn label(change: char, name: &str) -> Self {
        let name = name.replace('\\', "\\\\").replace('"', "\\\"");
        Self::Labels(format!("{change}X-GM-LABELS (\"{name}\")").into())
    }

    /// Move a message listed in `folder` to the mailbox `target`, on Gmail.
    ///
    /// Where the message only shows up for being starred or sent, say, moving
    /// it would undo that, and moving it out of All Mail would take all of its
    /// labels away.  There, it is relabelled instead.
    fn file(target: String, folder: MailboxKind) -> Vec<Self> {
        match folder {
            MailboxKind::Inbox
            | MailboxKind::Trash
            | MailboxKind::Spam
            | MailboxKind::Folder(_) => vec![Self::Move(target)],
            _ => vec![
                Self::label('+', &target),
                Self::Labels("-X-GM-LABELS (\\Inbox)".into()),
            ],
        }
    }

    /// Bring a message listed in `folder` back to the Inbox, setting `\Seen`
    /// as `seen` says.
    ///
    /// Out of Trash and Spam the message has to move, and without Gmail out of
    /// every folder.  Everywhere else on Gmail it is
    /// still in All Mail, and the Inbox is just a label to add back: moving it
    /// would expunge it from the folder, and expunging from All Mail is how
    /// Gmail sends a message to the Trash.  The flag goes first, since once
    /// the message has moved its UID in `folder` no longer names it.
    fn restore(seen: &'static str, folder: MailboxKind, gmail: bool) -> Vec<Self> {
        let back = match folder {
            MailboxKind::Inbox if !gmail => return vec![Self::Flags(seen)],
            _ if !gmail => Self::Move("INBOX".to_string()),
            MailboxKind::Trash | MailboxKind::Spam => Self::Move("INBOX".to_string()),
            _ => Self::Labels("+X-GM-LABELS (\\Inbox)".into()),
        };
        vec![Self::Flags(seen), back]
    }
}

fn build_message_from_attrs(
    mailbox: MailboxKind,
    seq: u32,
    attrs: &[AttributeValue<'_>],
) -> Result<Option<StoredMessage>> {
    let mut uid = None;
    let mut envelope = None;
    let mut flags_raw: Option<&Vec<Cow<'_, str>>> = None;
    let mut internal_date_str: Option<&str> = None;
    let mut size = 0u32;
    let mut body_structure: Option<&BodyStructure<'_>> = None;
    let mut headers: Option<&[u8]> = None;

    for attr in attrs {
        match attr {
            AttributeValue::Uid(u) => uid = Some(*u),
            AttributeValue::Envelope(env) => envelope = Some(env.as_ref()),
            AttributeValue::Flags(f) => flags_raw = Some(f),
            AttributeValue::InternalDate(d) => internal_date_str = Some(d.as_ref()),
            AttributeValue::Rfc822Size(s) => size = *s,
            AttributeValue::BodyStructure(bs) => body_structure = Some(bs),
            // The headers that are asked for.
            AttributeValue::BodySection { data, .. } => headers = data.as_deref(),
            _ => {}
        }
    }

    // An unsolicited FETCH announcing a flag change carries neither ENVELOPE
    // nor UID (`* 5 FETCH (FLAGS (\Seen))`).  Report it as "not a message" so
    // the caller can route it to `handle_fetch_update` instead of failing the
    // whole command.
    let (Some(uid), Some(envelope)) = (uid, envelope) else {
        return Ok(None);
    };

    let sent = parse_envelope_date(envelope)
        .or_else(|| internal_date_str.and_then(parse_internal_date))
        .unwrap_or_else(OffsetDateTime::now_utc);

    let sender = extract_sender(envelope);
    let recipients = extract_recipients(envelope);
    let subject = decode_header(envelope.subject.as_ref(), "Subject");

    let (status, starred, answered, forwarded, important, draft) = match flags_raw {
        Some(flags) => summarize_flags_from_names(flags.iter().map(|s| s.as_ref())),
        None => (MessageStatus::New, false, false, false, false, false),
    };

    let has_attachments = body_structure
        .map(body_contains_attachment)
        .unwrap_or(false);

    let header_id = envelope
        .message_id
        .as_ref()
        .map(|id| String::from_utf8_lossy(id))
        .map(|id| id.trim().trim_matches(['<', '>']).to_string())
        .filter(|id| !id.is_empty());
    let headers = mailparse::parse_headers(headers.unwrap_or_default());
    let headers = headers.map_or_else(|_| Vec::new(), |(headers, _)| headers);
    let references = headers.get_first_value("References").unwrap_or_default();
    let in_reply_to = envelope.in_reply_to.as_deref().unwrap_or_default();
    let thread = ThreadIds::new(
        header_id,
        message_ids(&references),
        message_ids(&String::from_utf8_lossy(in_reply_to)),
    );
    let list_id = headers
        .get_first_value("List-Id")
        .and_then(|header| search_query::list_id(&header));

    let message = Message {
        id: message_id(mailbox, uid),
        sent,
        sender,
        recipients,
        subject,
        size: size as usize,
        starred,
        important,
        answered,
        forwarded,
        draft,
        status,
        labels: Vec::new(),
        uid,
        seq,
        has_attachments,
        thread,
        list_id,
    };

    let arrived = internal_date_str
        .and_then(parse_internal_date)
        .map(OffsetDateTime::unix_timestamp);

    Ok(Some(StoredMessage {
        message,
        seq,
        uid,
        arrived,
    }))
}

impl Summary {
    /// Add what a response says about the message.
    fn read(&mut self, attrs: &[AttributeValue<'_>]) {
        if let Some(labels) = gmail_labels(attrs) {
            self.labels = Some(labels);
        }
        for attr in attrs {
            match attr {
                AttributeValue::Uid(uid) => self.uid = Some(*uid),
                AttributeValue::Flags(flags) => {
                    self.flags = Some(Flags::from_names(flags.iter().map(|flag| flag.as_ref())));
                }
                AttributeValue::InternalDate(date) => {
                    self.arrived = parse_internal_date(date).map(OffsetDateTime::unix_timestamp);
                }
                AttributeValue::Rfc822Size(size) => self.size = Some(*size as usize),
                AttributeValue::ModSeq(mod_seq) => self.mod_seq = Some(*mod_seq),
                _ => {}
            }
        }
    }
}

/// Whether the message described by this BODYSTRUCTURE carries an attachment.
///
/// This is what the message list marker is built from, long before the body
/// itself is fetched; [`build_message_content`] has to reach the same verdict from the
/// parsed message, which is why both go through [`LeafPart::is_attachment`].
fn body_contains_attachment(structure: &BodyStructure<'_>) -> bool {
    match structure {
        BodyStructure::Multipart { common, bodies, .. } => {
            let subtype = common.ty.subtype.as_ref();
            if subtype.eq_ignore_ascii_case("signed") {
                // The second part is the signature: not something the sender
                // attached.
                bodies.first().is_some_and(body_contains_attachment)
            } else if subtype.eq_ignore_ascii_case("encrypted") {
                // Whatever is attached is inside; opening the message tells.
                false
            } else {
                bodies.iter().any(body_contains_attachment)
            }
        }
        BodyStructure::Message {
            common,
            other,
            body,
            ..
        } => body_part_is_attachment(common, other) || body_contains_attachment(body),
        BodyStructure::Text { common, other, .. } | BodyStructure::Basic { common, other, .. } => {
            body_part_is_attachment(common, other)
        }
    }
}

fn body_part_is_attachment(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
) -> bool {
    let has_filename = common.disposition.as_ref().is_some_and(|disposition| {
        body_params_contains(&disposition.params, "filename")
            || body_params_contains(&disposition.params, "name")
    }) || body_params_contains(&common.ty.params, "name");

    LeafPart {
        major_type: common.ty.ty.as_ref(),
        has_filename,
        disposition: common
            .disposition
            .as_ref()
            .map(|disposition| disposition.ty.as_ref()),
        // `other.id` is the part's Content-ID.
        has_content_id: other.id.as_ref().is_some_and(|id| !id.trim().is_empty()),
    }
    .is_attachment()
}

fn body_params_contains(params: &BodyParams<'_>, name: &str) -> bool {
    params
        .as_ref()
        .and_then(|pairs| {
            pairs
                .iter()
                .find(|(key, _)| key.as_ref().eq_ignore_ascii_case(name))
        })
        .map(|(_, value)| !value.as_ref().is_empty())
        .unwrap_or(false)
}

fn parse_envelope_date(envelope: &imap_proto::Envelope<'_>) -> Option<OffsetDateTime> {
    envelope.date.as_ref().and_then(|raw| {
        let text = str::from_utf8(raw.as_ref()).ok()?;
        let ts = mailparse::dateparse(text).ok()?;
        OffsetDateTime::from_unix_timestamp(ts).ok()
    })
}

/// The server hung up on us -- it sent `* BYE`, or the socket closed.
///
/// Carried as its own error type so callers can tell "this session is dead"
/// apart from "this command failed", and retire the session rather than hand
/// the corpse to the next task.
#[derive(Debug)]
struct ConnectionLost;

impl std::fmt::Display for ConnectionLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the IMAP server closed the connection")
    }
}

impl std::error::Error for ConnectionLost {}

/// The server stopped answering: the connection is still open, but nothing
/// comes back over it.  As good as lost, and treated that way.
#[derive(Debug)]
struct TimedOut;

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the IMAP server stopped answering")
    }
}

impl std::error::Error for TimedOut {}

/// Does this error mean the session is gone rather than the command failed?
fn is_connection_lost(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.is::<ConnectionLost>()
            || cause.is::<TimedOut>()
            || cause.downcast_ref::<std::io::Error>().is_some()
    })
}

/// Did the parser give up on a response, rather than the connection fail?
///
/// async-imap reports that as an `io::Error` of kind `Other` carrying the
/// unparsed input, and leaves the input where it was: the session is lost
/// either way, but only a parse failure says something about the message.
fn is_unparseable_response(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            io.kind() == std::io::ErrorKind::Other && io.to_string().contains(" during parsing of ")
        })
    })
}

/// The lowest sequence number in `start..=end` that `collected` lacks.
fn first_missing_seq(collected: &[StoredMessage], start: u32, end: u32) -> Option<u32> {
    (start..=end).find(|seq| !collected.iter().any(|stored| stored.seq == *seq))
}

/// Whether the server did what it was told.
fn check_outcome(status: &Status, information: Option<&str>) -> Result<()> {
    match status {
        Status::Ok => Ok(()),
        _ => Err(anyhow!(
            "the server refuses: {}",
            information.unwrap_or("no reason given")
        )),
    }
}

/// `uids` the way a command takes them.
fn uid_set(uids: &[u32]) -> String {
    let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
    uids.join(",")
}

/// `name` the way a command takes it.
fn quoted(name: &str) -> Result<String> {
    if name.contains(['\r', '\n', '\0']) {
        return Err(anyhow!("there is a line break in the name {name:?}"));
    }
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

/// Give one IMAP round trip [`COMMAND_TIMEOUT`] to complete.
async fn bounded<T, E>(future: impl Future<Output = std::result::Result<T, E>>) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    bounded_by(COMMAND_TIMEOUT, future).await
}

/// [`bounded`], with a limit of the caller's choosing.  Running out of time is
/// a [`TimedOut`] error, and so counts as a lost connection.
async fn bounded_by<T, E>(
    limit: Duration,
    future: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    match tokio_time::timeout(limit, future).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err(TimedOut.into()),
    }
}

/// The limit for a command that moves `bytes` over the connection: the usual
/// allowance, plus however long the transfer takes at [`MIN_TRANSFER_RATE`].
/// A flat limit would cut off a large attachment on a slow line.
fn transfer_timeout(bytes: usize) -> Duration {
    COMMAND_TIMEOUT + Duration::from_secs((bytes / MIN_TRANSFER_RATE) as u64)
}

/// Pass `result` on, emptying `slot` first if it says the connection is gone.
///
/// A command that timed out may still be answered later, and the next one
/// would read that answer as its own.  So the session goes, and whoever needs
/// one next connects afresh.
fn retire_if_lost<S, T>(slot: &mut Option<S>, result: Result<T>) -> Result<T> {
    if let Err(err) = &result
        && is_connection_lost(err)
    {
        *slot = None;
    }
    result
}

/// Log a failure of `what` that leaves the session usable, and carry on; pass
/// a lost connection back up.
fn tolerate(what: &str, result: Result<()>) -> Result<()> {
    match result {
        Err(err) if !is_connection_lost(&err) => {
            log_backend_event("BACKEND", &format!("{what} failed: {err:?}"));
            Ok(())
        }
        other => other,
    }
}

/// Take any EXISTS async-imap parked in its unsolicited-response channel.
///
/// Several async-imap entry points -- `Handle::done`, `noop`, the `fetch` and
/// `list` streams -- do not surface untagged responses they were not asked
/// for.  They push them into `Session::unsolicited_responses` instead, a
/// bounded channel nothing in this backend reads, so an EXISTS that lands
/// there is dropped and the mail it announces stays invisible until the next
/// reconnect.  This is the backstop for the paths that still go through those
/// entry points.
///
/// Only EXISTS is replayed.  An EXPUNGE arriving this way has lost its
/// position relative to the FETCH responses it came in with, and applying it
/// out of order would renumber the wrong messages -- worse than missing it.
///
/// The channel holds responses in the order they arrived, so the last EXISTS
/// is the mailbox as it is now.  The highest one is not: once messages have
/// been expunged in between, it counts messages that are gone, and anything
/// that arrives later and stays below it is not seen as new.
fn take_unsolicited_exists(session: &AsyncSession) -> Option<u32> {
    latest_exists(std::iter::from_fn(|| {
        session.unsolicited_responses.try_recv().ok()
    }))
}

/// The last EXISTS among `responses`, which are consumed in full.
fn latest_exists(responses: impl Iterator<Item = UnsolicitedResponse>) -> Option<u32> {
    responses.fold(None, |latest, response| match response {
        UnsolicitedResponse::Exists(count) => Some(count),
        _ => latest,
    })
}

/// The higher of two observed EXISTS counts, if either is present.
fn max_exists(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Parse an IMAP `INTERNALDATE` such as `25-Feb-2026 06:52:06 +0100`.
///
/// This is *not* an RFC 2822 date — the day and month are joined by dashes and
/// there is no weekday — so `mailparse::dateparse`, which handles the envelope
/// `Date:` header in [`parse_envelope_date`], rejects it outright.  Use the
/// same format string async-imap applies in `Fetch::internal_date`.
fn parse_internal_date(raw: &str) -> Option<OffsetDateTime> {
    let parsed = chrono::DateTime::parse_from_str(raw, INTERNAL_DATE_FORMAT).ok()?;
    OffsetDateTime::from_unix_timestamp(parsed.timestamp()).ok()
}

fn decode_header(value: Option<&Cow<'_, [u8]>>, field_name: &str) -> String {
    let Some(raw) = value else {
        return String::new();
    };

    if raw.is_empty() {
        return String::new();
    }

    // Use mailparse's header parser so RFC 2047 encoded words are decoded
    // consistently with full message parsing.
    let mut header_bytes = Vec::with_capacity(field_name.len() + 4 + raw.len());
    header_bytes.extend_from_slice(field_name.as_bytes());
    header_bytes.extend_from_slice(b": ");
    header_bytes.extend_from_slice(raw.as_ref());
    header_bytes.extend_from_slice(b"\r\n");

    match mailparse::parse_header(&header_bytes) {
        Ok((parsed, _)) => parsed.get_value(),
        Err(_) => String::from_utf8_lossy(raw.as_ref()).into_owned(),
    }
}

fn extract_sender(envelope: &imap_proto::Envelope<'_>) -> String {
    envelope
        .from
        .as_ref()
        .and_then(|addresses| addresses.first())
        .and_then(|address| decode_envelope_address(address, "From"))
        .unwrap_or_else(|| "Unknown sender".to_string())
}

fn extract_recipients(envelope: &imap_proto::Envelope<'_>) -> Vec<String> {
    envelope
        .to
        .as_ref()
        .map(|addresses| {
            addresses
                .iter()
                .filter_map(|address| decode_envelope_address(address, "To"))
                .collect()
        })
        .unwrap_or_default()
}

/// One envelope address as `Name <user@host>`, or just the address when it
/// carries no name -- the form the JMAP backend uses as well.
///
/// The same text is what the list shows and what compose puts into To and Cc
/// when replying, so it cannot be the name alone: `Ada` is not something a
/// reply can be sent to.
fn decode_envelope_address(address: &imap_proto::Address<'_>, field_name: &str) -> Option<String> {
    let name = address
        .name
        .as_ref()
        .map(|name| decode_header(Some(name), field_name))
        .filter(|name| !name.trim().is_empty());

    let mailbox = address
        .mailbox
        .as_ref()
        .and_then(|m| str::from_utf8(m.as_ref()).ok());
    let host = address
        .host
        .as_ref()
        .and_then(|h| str::from_utf8(h.as_ref()).ok());
    let email = match (mailbox, host) {
        (Some(mailbox), Some(host)) => Some(format!("{mailbox}@{host}")),
        (Some(mailbox), None) => Some(mailbox.to_string()),
        _ => None,
    };

    match (name, email) {
        (Some(name), Some(email)) => Some(format_mailbox(name.trim(), &email)),
        (None, email) => email,
        (name, None) => name,
    }
}

/// `name <email>`, with the name quoted only where it would otherwise not
/// read back as one -- a comma would split it into two recipients.  Left
/// unquoted otherwise, since this is also what the message list shows.
fn format_mailbox(name: &str, email: &str) -> String {
    const SPECIALS: &[char] = &['"', '\\', ',', ';', ':', '<', '>', '@', '(', ')', '[', ']'];
    if name.contains(SPECIALS) {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\" <{email}>")
    } else {
        format!("{name} <{email}>")
    }
}

fn summarize_flags_from_names<'a, I>(flags: I) -> (MessageStatus, bool, bool, bool, bool, bool)
where
    I: IntoIterator<Item = &'a str>,
{
    let mut seen = false;
    let mut starred = false;
    let mut answered = false;
    let mut forwarded = false;
    let mut important = false;
    let mut draft = false;

    for flag in flags {
        match flag {
            "\\Seen" => seen = true,
            "\\Flagged" => starred = true,
            "\\Answered" => answered = true,
            "\\Important" | "$Important" => important = true,
            "\\Draft" => draft = true,
            value
                if value.eq_ignore_ascii_case("\\Forwarded")
                    || value.eq_ignore_ascii_case("$Forwarded") =>
            {
                forwarded = true
            }
            _ => {}
        }
    }

    let status = if seen {
        MessageStatus::Read
    } else {
        MessageStatus::New
    };

    (status, starred, answered, forwarded, important, draft)
}

/// An account on loopback, scripted just far enough to run the backend
/// against: one mailbox, whose content a test changes behind the client's back.
#[cfg(test)]
mod fake_server {
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader, ErrorKind, Read, Write},
        net::{Shutdown, TcpListener, TcpStream},
        sync::{Arc, Mutex, MutexGuard},
        time::Duration,
    };

    type Happening = fn(&mut Account) -> String;

    #[derive(Default)]
    pub(super) struct Account {
        pub(super) uid_validity: u32,
        /// The messages, in the order of their sequence numbers.
        pub(super) uids: Vec<u32>,
        /// UIDs of the messages that are read.
        pub(super) seen: Vec<u32>,
        /// UIDs of the messages marked for `EXPUNGE`.
        pub(super) deleted: Vec<u32>,
        /// What the server says it can do.
        pub(super) capabilities: &'static str,
        /// What `LIST` comes up with besides the Inbox, and what it says when
        /// asked for special folders.
        pub(super) folders: &'static str,
        pub(super) special_folders: &'static str,
        /// What has been stored with `APPEND`.
        pub(super) appended: Vec<String>,
        /// Refuse to hand out message bodies.
        pub(super) refuse_bodies: bool,
        /// The UIDs every search but one for a thread comes up with.  Without
        /// any, it is refused.
        pub(super) matches: Vec<u32>,
        /// Hand out nothing but the latest messages of the mailbox.
        pub(super) refuse_backfill: bool,
        /// Refuse to log anyone in.
        pub(super) refuse_logins: bool,
        /// Refuse to do so once.
        pub(super) refuse_next_login: bool,
        /// What Gmail has in All Mail, all of it one thread: the UID there,
        /// the number in the Message-ID, and that of the message it answers.
        pub(super) all_mail: Vec<(u32, u32, u32)>,
        /// What `SELECT` has to say besides the usual.
        pub(super) on_select: String,
        /// When messages have arrived, unless it was at ten.
        pub(super) arrivals: HashMap<u32, &'static str>,
        /// The mod-sequence of the last change, if there is any such thing, and
        /// of the last change to each message.
        pub(super) highest_mod_seq: Option<u64>,
        pub(super) mod_seqs: HashMap<u32, u64>,
        /// The labels of the messages that have any, the way Gmail puts them.
        pub(super) labels: HashMap<u32, &'static str>,
        /// Commands that begin like this are refused.
        pub(super) refuse: Option<&'static str>,
        /// `UID MOVE` gets no further than this message.
        pub(super) immovable: Option<u32>,
        /// Messages to remove while their UIDs are being listed.
        pub(super) removed_while_listing: Vec<u32>,
        /// Messages that arrive right after their UIDs have been listed, the
        /// last one first.
        pub(super) arriving_while_listing: Vec<u32>,
        /// What happens, once, during a `FETCH` that contains the text, and what
        /// the server says about it before it is done.
        pub(super) meanwhile: Option<(&'static str, Happening)>,
        /// How many times that was to hang up.
        pub(super) lost_connections: u32,
        /// A message that is there, but not listed.
        pub(super) unlisted: Option<u32>,
        /// Every command received, without its tag.
        pub(super) commands: Vec<String>,
        connections: Vec<TcpStream>,
    }

    #[derive(Clone)]
    pub(super) struct FakeServer {
        account: Arc<Mutex<Account>>,
        pub(super) port: u16,
    }

    impl Account {
        pub(super) fn hang_up(&mut self) {
            for connection in self.connections.drain(..) {
                let _ = connection.shutdown(Shutdown::Both);
            }
        }

        /// Change whether `uid` is read, and take note of that.
        pub(super) fn mark(&mut self, uid: u32, is_read: bool) {
            self.seen.retain(|seen| *seen != uid);
            if is_read {
                self.seen.push(uid);
            }
            if let Some(highest) = self.highest_mod_seq.as_mut() {
                *highest += 1;
                self.mod_seqs.insert(uid, *highest);
            }
        }

        /// Give `uid` other labels, and take note of that.
        pub(super) fn label(&mut self, uid: u32, labels: &'static str) {
            self.labels.insert(uid, labels);
            let is_read = self.seen.contains(&uid);
            self.mark(uid, is_read);
        }

        /// What was fetched since the last time this was asked: the UIDs that
        /// came with their headers, and the number of all others.
        pub(super) fn take_fetched(&mut self) -> (Vec<String>, usize) {
            let commands = std::mem::take(&mut self.commands);
            let fetches = commands
                .iter()
                .filter_map(|command| command.strip_prefix("FETCH "));
            let (whole, other): (Vec<_>, Vec<_>) =
                fetches.partition(|fetch| fetch.contains("ENVELOPE"));
            let whole = whole
                .iter()
                .filter_map(|fetch| Some(fetch.split_once(' ')?.0.to_string()))
                .collect();
            (whole, other.len())
        }
    }

    impl FakeServer {
        pub(super) fn start(uids: impl IntoIterator<Item = u32>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
            let server = Self {
                account: Arc::new(Mutex::new(Account {
                    uid_validity: 1,
                    uids: uids.into_iter().collect(),
                    ..Account::default()
                })),
                port: listener.local_addr().expect("an address").port(),
            };
            let this = server.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let this = this.clone();
                    let kept = stream.try_clone().expect("a second handle");
                    this.account().connections.push(kept);
                    std::thread::spawn(move || this.serve(stream));
                }
            });
            server
        }

        /// Where to connect to.
        pub(super) fn address(&self) -> super::Server {
            super::Server {
                host: "127.0.0.1".to_string(),
                port: self.port,
                security: super::Security::None,
            }
        }

        pub(super) fn account(&self) -> MutexGuard<'_, Account> {
            self.account.lock().expect("the account")
        }

        /// Hang up on everyone, after `change` has been made to the account.
        pub(super) fn disconnect(&self, change: impl FnOnce(&mut Account)) {
            let mut account = self.account();
            change(&mut account);
            account.hang_up();
        }

        /// Wait until the client has nothing left to do but listen.
        pub(super) fn wait_for_idle(&self) {
            for _ in 0..1000 {
                if self
                    .account()
                    .commands
                    .last()
                    .is_some_and(|last| last == "IDLE")
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the client never went idle");
        }

        /// Answer one connection until either side has had enough.
        fn serve(&self, stream: TcpStream) -> Option<()> {
            stream.set_nodelay(true).ok()?;
            let mut reader = BufReader::new(stream.try_clone().ok()?);
            let mut out = &stream;
            out.write_all(b"* OK ready\r\n").ok()?;
            // How many messages the client has been told of.
            let mut announced = 0;
            let mut is_lookup = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).ok()? == 0 {
                    return None;
                }
                while line.starts_with(|ch: char| ch.is_ascii_alphanumeric())
                    && line.contains("UID SEARCH")
                    && line.ends_with("}\r\n")
                {
                    out.write_all(b"+ go on\r\n").ok()?;
                    line.truncate(line.len() - 2);
                    line.push(' ');
                    reader.read_line(&mut line).ok()?;
                }
                let (tag, command) = line.trim_end().split_once(' ')?;
                self.account().commands.push(command.to_string());
                if command == "IDLE" {
                    self.idle(&stream, &mut reader, &mut announced)?;
                    out.write_all(format!("{tag} OK done\r\n").as_bytes())
                        .ok()?;
                    continue;
                }
                if command.starts_with("APPEND") {
                    let size = command.rsplit_once('{')?.1.trim_end_matches('}');
                    // With the line break that ends the command.
                    let mut message = vec![0; size.parse::<usize>().ok()? + 2];
                    out.write_all(b"+ go on\r\n").ok()?;
                    reader.read_exact(&mut message).ok()?;
                    let message = String::from_utf8(message).ok()?;
                    self.account().appended.push(message);
                }
                if command == "NOOP" {
                    // What `IDLE` would have said.
                    let count = self.account().uids.len();
                    if count > announced {
                        announced = count;
                        out.write_all(format!("* {count} EXISTS\r\n").as_bytes())
                            .ok()?;
                    }
                    let read = self.account().seen.first().copied();
                    if let Some(read) = read {
                        // Without saying which UID that is.
                        let seq = self.account().uids.iter().position(|uid| *uid == read)? + 1;
                        out.write_all(
                            format!("* {seq} FETCH (FLAGS (\\Seen $Important))\r\n").as_bytes(),
                        )
                        .ok()?;
                    }
                }
                is_lookup |= command.starts_with("EXAMINE");
                if is_lookup {
                    let answer = self.answer_lookup(tag, command);
                    out.write_all(answer.as_bytes()).ok()?;
                    continue;
                }
                if command.starts_with("SELECT") {
                    announced = self.account().uids.len();
                }
                out.write_all(self.answer(tag, command).as_bytes()).ok()?;
            }
        }

        /// Announce what arrives until the client says DONE.
        fn idle(
            &self,
            mut stream: &TcpStream,
            reader: &mut BufReader<TcpStream>,
            announced: &mut usize,
        ) -> Option<()> {
            stream.write_all(b"+ idling\r\n").ok()?;
            stream
                .set_read_timeout(Some(Duration::from_millis(10)))
                .ok()?;
            let mut line = String::new();
            loop {
                match reader.read_line(&mut line) {
                    Ok(0) => return None,
                    Ok(_) if line.trim_end() == "DONE" => break,
                    Ok(_) => return None,
                    Err(err)
                        if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(_) => return None,
                }
                let count = self.account().uids.len();
                if count > *announced {
                    *announced = count;
                    stream
                        .write_all(format!("* {count} EXISTS\r\n").as_bytes())
                        .ok()?;
                }
            }
            stream.set_read_timeout(None).ok()
        }

        /// What there is to say on a connection that only looks around.
        fn answer_lookup(&self, tag: &str, command: &str) -> String {
            let account = self.account();
            let ok = format!("{tag} OK done\r\n");
            if command.starts_with("EXAMINE") {
                return format!("* 3 EXISTS\r\n* OK [UIDVALIDITY 1] valid\r\n{ok}");
            }
            if command.contains("(X-GM-THRID)") {
                return format!("* 1 FETCH (X-GM-THRID 1278455344230334865 UID 5)\r\n{ok}");
            }
            if command == "UID SEARCH X-GM-THRID 1278455344230334865" {
                let uids = account.all_mail.iter().map(|(uid, ..)| format!(" {uid}"));
                return format!("* SEARCH{}\r\n{ok}", uids.collect::<String>());
            }
            if command.starts_with("UID SEARCH") {
                if account.matches.is_empty() {
                    return format!("{tag} NO not like this\r\n");
                }
                let uids = account.matches.iter().map(|uid| format!(" {uid}"));
                return format!("* SEARCH{}\r\n{ok}", uids.collect::<String>());
            }
            let mut out = String::new();
            let uids = command.split(' ').nth(2).expect("UIDs");
            for uid in uids.split(',').map(|uid| uid.parse::<u32>().unwrap()) {
                let mut known = account.all_mail.iter();
                let (_, number, parent) = known.find(|(known, ..)| *known == uid).unwrap();
                if command.contains("BODY.PEEK[]") {
                    let body = format!("Content-Type: text/plain\r\n\r\nArchived {uid}");
                    let size = body.len();
                    out += &format!("* 1 FETCH (UID {uid} BODY[] {{{size}}}\r\n{body})\r\n");
                } else if command.contains("ENVELOPE") {
                    let references = format!("References: <{parent}@example.com>\r\n\r\n");
                    let flags = if *number == 99 { "\\Draft" } else { "\\Seen" };
                    out += &format!(
                        "* 1 FETCH (FLAGS ({flags}) X-GM-LABELS (\"\\\\Sent\" Work) UID {uid} \
                         INTERNALDATE \"01-Jan-2026 10:00:00 +0000\" RFC822.SIZE 100 \
                         ENVELOPE (\"Thu, 1 Jan 2026 10:00:00 +0000\" \"Subject\" \
                         ((\"Ada\" NIL \"ada\" \"example.com\")) NIL NIL NIL NIL NIL NIL \
                         \"<{number}@example.com>\") \
                         BODY[HEADER.FIELDS (REFERENCES LIST-ID)] {{{}}}\r\n{references})\r\n",
                        references.len()
                    );
                } else {
                    let arrived = " INTERNALDATE \"01-Jan-2026 10:00:00 +0000\"";
                    let arrived = command.contains("INTERNALDATE").then_some(arrived);
                    out += &format!(
                        "* 1 FETCH (UID {uid} RFC822.SIZE 100{})\r\n",
                        arrived.unwrap_or_default()
                    );
                }
            }
            out + &ok
        }

        fn answer(&self, tag: &str, command: &str) -> String {
            let mut account = self.account();
            let count = account.uids.len();
            let ok = format!("{tag} OK done\r\n");
            if command.starts_with("LOGIN")
                && (account.refuse_logins | std::mem::take(&mut account.refuse_next_login))
            {
                return format!("{tag} NO try again later\r\n");
            }
            if account
                .refuse
                .is_some_and(|refused| command.starts_with(refused))
            {
                return format!("{tag} NO certainly not\r\n");
            }
            if command == "STARTTLS" {
                return format!("{tag} NO not here\r\n");
            }
            if command == "CAPABILITY" {
                return format!("* CAPABILITY IMAP4rev1 {}\r\n{ok}", account.capabilities);
            }
            if command.starts_with("LIST (SPECIAL-USE)") {
                return format!("{}{ok}", account.special_folders);
            }
            if command.starts_with("LIST") {
                return format!(
                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{}{ok}",
                    account.folders
                );
            }
            if command.contains("FLAGS.SILENT (\\Deleted)") {
                let uids = command.split(' ').nth(2).expect("UIDs");
                for uid in uids.split(',').map(|uid| uid.parse().expect("a UID")) {
                    account.deleted.retain(|deleted| *deleted != uid);
                    if command.contains("+FLAGS") {
                        account.deleted.push(uid);
                    }
                }
                return ok;
            }
            if let Some(only) = command
                .strip_prefix("UID EXPUNGE ")
                .or((command == "EXPUNGE").then_some(""))
            {
                let mut out = String::new();
                for uid in std::mem::take(&mut account.deleted) {
                    if !only.is_empty() && only != uid.to_string() {
                        account.deleted.push(uid);
                        continue;
                    }
                    let seq = account.uids.iter().position(|known| *known == uid);
                    let seq = seq.expect("a message");
                    account.uids.remove(seq);
                    out.push_str(&format!("* {} EXPUNGE\r\n", seq + 1));
                }
                return out + &ok;
            }
            if let Some(rest) = command.strip_prefix("UID MOVE ") {
                let (uids, _) = rest.split_once(' ').expect("a mailbox");
                let mut out = String::new();
                for uid in uids.split(',').map(|uid| uid.parse().expect("a UID")) {
                    if account.immovable == Some(uid) {
                        return format!("{out}{tag} NO not this one\r\n");
                    }
                    if let Some(seq) = account.uids.iter().position(|known| *known == uid) {
                        account.uids.remove(seq);
                        let count = account.uids.len();
                        out.push_str(&format!("* {} EXPUNGE\r\n* {count} EXISTS\r\n", seq + 1));
                    }
                }
                return out + &ok;
            }
            if command == "UID SEARCH DELETED" {
                let uids = account.deleted.iter().map(|uid| format!(" {uid}"));
                return format!("* SEARCH{}\r\n{ok}", uids.collect::<String>());
            }
            if command.starts_with("SELECT") {
                return format!(
                    "* FLAGS (\\Seen)\r\n* {count} EXISTS\r\n* 0 RECENT\r\n\
                     * OK [UIDVALIDITY {}] valid\r\n{}{}{ok}",
                    account.uid_validity,
                    account
                        .highest_mod_seq
                        .map(|highest| format!("* OK [HIGHESTMODSEQ {highest}] yes\r\n"))
                        .unwrap_or_default(),
                    account.on_select,
                );
            }
            if command.starts_with("UID SEARCH") {
                let listed = account.uids.iter();
                let listed = listed.filter(|uid| account.unlisted != Some(**uid));
                let uids: String = listed.map(|uid| format!(" {uid}")).collect();
                let mut removed = String::new();
                if let Some(uid) = account.removed_while_listing.pop()
                    && let Some(seq) = account.uids.iter().position(|known| *known == uid)
                {
                    account.uids.remove(seq);
                    removed = format!("* {} EXPUNGE\r\n", seq + 1);
                }
                let mut arrived = String::new();
                if let Some(uid) = account.arriving_while_listing.pop() {
                    account.uids.push(uid);
                    arrived = format!("* {} EXISTS\r\n", account.uids.len());
                }
                return format!("* SEARCH{uids}\r\n{removed}{arrived}{ok}");
            }
            if command.contains("BODY.PEEK[]") {
                if account.refuse_bodies {
                    return format!("{tag} NO not now\r\n");
                }
                let uid: u32 = command.split(' ').nth(2).unwrap().parse().unwrap();
                let Some(seq) = account.uids.iter().position(|known| *known == uid) else {
                    return ok;
                };
                let body = format!("Content-Type: text/plain\r\n\r\nBody {uid}");
                return format!(
                    "* {} FETCH (UID {uid} BODY[] {{{}}}\r\n{body})\r\n{ok}",
                    seq + 1,
                    body.len()
                );
            }
            let by_uid = command.strip_prefix("UID FETCH ");
            if let Some(rest) = by_uid.or(command.strip_prefix("FETCH ")) {
                let (ranges, query) = rest.split_once(' ').expect("a query");
                let mut wanted: Vec<usize> = ranges
                    .split(',')
                    .flat_map(|range| {
                        let (start, end) = range.split_once(':').unwrap_or((range, range));
                        start.parse().unwrap()..=end.parse().unwrap()
                    })
                    .collect();
                if by_uid.is_some() {
                    let uids = wanted.into_iter();
                    wanted = uids
                        .filter_map(|uid| account.uids.iter().position(|it| *it as usize == uid))
                        .map(|index| index + 1)
                        .collect();
                } else if account.refuse_backfill && wanted.last().is_some_and(|end| *end < count) {
                    return format!("{tag} NO not now\r\n");
                }
                wanted.retain(|seq| *seq <= count);
                wanted.sort_unstable();
                let since = query.split_once("(CHANGEDSINCE ").map(|(_, since)| {
                    let since = since.trim_end_matches(')').parse::<u64>();
                    since.expect("a mod-sequence")
                });
                let mut out = String::new();
                for seq in wanted {
                    let uid = account.uids[seq - 1];
                    let mod_seq = account.mod_seqs.get(&uid).copied().unwrap_or(1);
                    if since.is_some_and(|since| mod_seq <= since) {
                        continue;
                    }
                    let mut items = format!("UID {uid}");
                    if query.contains("MODSEQ") || since.is_some() {
                        items.push_str(&format!(" MODSEQ ({mod_seq})"));
                    }
                    if query.contains("INTERNALDATE") {
                        let arrived = account.arrivals.get(&uid);
                        items.push_str(&format!(
                            " INTERNALDATE \"{}\" RFC822.SIZE 100",
                            arrived.unwrap_or(&"01-Jan-2026 10:00:00 +0000")
                        ));
                    }
                    if query.contains("FLAGS") {
                        let seen = account.seen.contains(&uid);
                        items.push_str(if seen { " FLAGS (\\Seen)" } else { " FLAGS ()" });
                    }
                    if query.contains("X-GM-LABELS") {
                        let labels = account.labels.get(&uid).unwrap_or(&"");
                        items.push_str(&format!(" X-GM-LABELS ({labels})"));
                    }
                    if query.contains("ENVELOPE") {
                        items.push_str(&format!(
                            " ENVELOPE (\"Thu, 1 Jan 2026 10:00:00 +0000\" \"Subject {uid}\" \
                             ((\"Ada\" NIL \"ada\" \"example.com\")) NIL NIL NIL NIL NIL NIL \
                             \"<{uid}@example.com>\") \
                             BODYSTRUCTURE (\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 10 1)"
                        ));
                    }
                    if query.contains("REFERENCES") {
                        let header = format!("References: <root{uid}@example.com>\r\n\r\n");
                        items.push_str(&format!(
                            " BODY[HEADER.FIELDS (REFERENCES LIST-ID)] {{{}}}\r\n{header}",
                            header.len()
                        ));
                    }
                    out.push_str(&format!("* {seq} FETCH ({items})\r\n"));
                }
                if let Some((_, happen)) = account
                    .meanwhile
                    .take_if(|(during, _)| command.contains(*during))
                {
                    out.push_str(&happen(&mut account));
                }
                return out + &ok;
            }
            ok
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        fake_server::{Account, FakeServer},
        *,
    };
    use crate::{backend::filing_cases, cache::ContentLimit};
    use imap_proto::{ContentDisposition, ContentEncoding, ContentType};
    use std::sync::mpsc::Receiver;

    /// Nothing else in the suite opens a TLS connection, so a dependency that
    /// quietly switches on a second rustls crypto provider would otherwise get
    /// past CI and panic on the first handshake instead.
    ///
    /// The `Err` is ignored on purpose. A machine with no CA certificates
    /// installed says nothing about this code, and the bug being guarded against
    /// is a panic rather than a returned error.
    #[test]
    fn the_tls_settings_name_exactly_one_crypto_provider() {
        let _ = tls_config();
    }

    fn make_message(id: u64, seq: u32) -> StoredMessage {
        let message = Message {
            id,
            sent: OffsetDateTime::UNIX_EPOCH,
            sender: format!("sender{id}"),
            recipients: Vec::new(),
            subject: format!("subject{id}"),
            size: 0,
            starred: false,
            important: false,
            answered: false,
            forwarded: false,
            draft: false,
            status: MessageStatus::New,
            labels: Vec::new(),
            uid: id as u32,
            seq,
            has_attachments: false,
            thread: ThreadIds::default(),
            list_id: None,
        };

        StoredMessage {
            message,
            seq,
            uid: id as u32,
            arrived: None,
        }
    }

    fn make_message_with_uid(id: u64, seq: u32, uid: u32) -> StoredMessage {
        let message = Message {
            id,
            sent: OffsetDateTime::UNIX_EPOCH,
            sender: format!("sender{id}"),
            recipients: Vec::new(),
            subject: format!("subject{id}"),
            size: 0,
            starred: false,
            important: false,
            answered: false,
            forwarded: false,
            draft: false,
            status: MessageStatus::New,
            labels: Vec::new(),
            uid,
            seq,
            has_attachments: false,
            thread: ThreadIds::default(),
            list_id: None,
        };

        StoredMessage {
            message,
            seq,
            uid,
            arrived: None,
        }
    }

    // ---------------------------------------------------------------
    //  Attachment detection
    // ---------------------------------------------------------------

    fn body_params(pairs: &[(&str, &str)]) -> BodyParams<'static> {
        if pairs.is_empty() {
            return None;
        }
        Some(
            pairs
                .iter()
                .map(|(key, value)| (Cow::from(key.to_string()), Cow::from(value.to_string())))
                .collect(),
        )
    }

    /// A leaf part as the server describes it in a BODYSTRUCTURE.
    fn body_part(
        mime_type: &str,
        ctype_params: &[(&str, &str)],
        disposition: Option<(&str, &[(&str, &str)])>,
        content_id: Option<&str>,
    ) -> BodyStructure<'static> {
        let (ty, subtype) = mime_type.split_once('/').expect("major/minor type");
        let common = BodyContentCommon {
            ty: ContentType {
                ty: Cow::from(ty.to_string()),
                subtype: Cow::from(subtype.to_string()),
                params: body_params(ctype_params),
            },
            disposition: disposition.map(|(ty, params)| ContentDisposition {
                ty: Cow::from(ty.to_string()),
                params: body_params(params),
            }),
            language: None,
            location: None,
        };
        let other = BodyContentSinglePart {
            id: content_id.map(|id| Cow::from(id.to_string())),
            md5: None,
            description: None,
            transfer_encoding: ContentEncoding::SevenBit,
            octets: 42,
        };

        if ty.eq_ignore_ascii_case("text") {
            BodyStructure::Text {
                common,
                other,
                lines: 3,
                extension: None,
            }
        } else {
            BodyStructure::Basic {
                common,
                other,
                extension: None,
            }
        }
    }

    fn multipart(subtype: &str, bodies: Vec<BodyStructure<'static>>) -> BodyStructure<'static> {
        BodyStructure::Multipart {
            common: BodyContentCommon {
                ty: ContentType {
                    ty: Cow::from("multipart".to_string()),
                    subtype: Cow::from(subtype.to_string()),
                    params: None,
                },
                disposition: None,
                language: None,
                location: None,
            },
            bodies,
            extension: None,
        }
    }

    #[test]
    fn the_list_marker_follows_the_body_structure() {
        // A plain message, and the usual text+html pair: nothing to offer.
        assert!(!body_contains_attachment(&body_part(
            "text/plain",
            &[],
            None,
            None
        )));
        assert!(!body_contains_attachment(&multipart(
            "alternative",
            vec![
                body_part("text/plain", &[], None, None),
                body_part("text/html", &[], None, None),
            ]
        )));

        // An attached PDF lights up the marker.
        assert!(body_contains_attachment(&multipart(
            "mixed",
            vec![
                body_part("text/plain", &[], None, None),
                body_part(
                    "application/pdf",
                    &[],
                    Some(("attachment", &[("filename", "invoice.pdf")])),
                    None
                ),
            ]
        )));

        // An image with no Content-ID cannot be shown in the body, so it is
        // offered for download however the sender labelled it.
        assert!(body_contains_attachment(&multipart(
            "related",
            vec![
                body_part("text/html", &[], None, None),
                body_part(
                    "image/png",
                    &[("name", "logo.png")],
                    Some(("inline", &[])),
                    None
                ),
            ]
        )));
    }

    #[test]
    fn headers_are_decoded_onto_one_line_without_control_characters() {
        let raw = b"Received: from a.example.com\r\n\tby b.example.com\r\n\
            Subject: =?utf-8?q?Gr=C3=BC=C3=9Fe?=\r\n\
            X-Odd: a\x1b[31mb\r\n\
            Subject: again\r\n\r\nHello";
        let parsed = mailparse::parse_mail(raw).expect("the message parses");
        let content = build_message_content(&parsed).expect("building content");
        let headers: Vec<_> = content
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            headers,
            [
                ("Received", "from a.example.com by b.example.com"),
                ("Subject", "Grüße"),
                ("X-Odd", "a [31mb"),
                ("Subject", "again"),
            ]
        );
    }

    #[test]
    fn a_logo_the_html_body_references_is_savable_but_earns_no_marker() {
        // The signature logo of an HTML mail: `multipart/related` with a
        // Content-ID the body points at as `cid:…`.  Marking it as an
        // attachment would put an `@` on half the newsletters in the mailbox.
        let structure = multipart(
            "related",
            vec![
                body_part("text/html", &[], None, None),
                body_part(
                    "image/png",
                    &[("name", "logo.png")],
                    Some(("inline", &[("filename", "logo.png")])),
                    Some("<logo@example.com>"),
                ),
            ],
        );
        assert!(!body_contains_attachment(&structure));

        let raw = concat!(
            "Content-Type: multipart/related; boundary=\"b\"\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: text/html\r\n",
            "\r\n",
            "<p>hi <img src=\"cid:logo@example.com\"></p>\r\n",
            "--b\r\n",
            "Content-Type: image/png; name=\"logo.png\"\r\n",
            "Content-Disposition: inline; filename=\"logo.png\"\r\n",
            "Content-ID: <logo@example.com>\r\n",
            "\r\n",
            "PNG\r\n",
            "--b--\r\n",
        );
        let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
        let content = build_message_content(&parsed).expect("building content");

        // Listed, so the save dialog can offer it -- but flagged, so nothing
        // reads it as the message carrying an attachment.
        assert_eq!(content.attachments.len(), 1, "{:?}", content.attachments);
        let logo = &content.attachments[0];
        assert_eq!(logo.filename.as_deref(), Some("logo.png"));
        assert!(
            logo.inline,
            "the opened message has to agree with the list about the marker"
        );
        assert_eq!(
            logo.data.as_deref(),
            Some(&b"PNG"[..]),
            "the bytes have to come with it, or there is nothing to save"
        );
        assert!(
            content.part("image/png").is_none(),
            "an image is no part of the body text"
        );
        assert!(content.part("text/html").is_some());
    }

    /// An attached file is not the body, even when it is of a type the body
    /// could be.
    #[test]
    fn an_attached_html_file_is_not_taken_for_the_body() {
        for headers in [
            "Content-Type: text/html\r\nContent-Disposition: attachment; filename=\"r.html\"\r\n",
            "Content-Type: text/html; name=\"r.html\"\r\n",
            "Content-Type: text/html\r\nContent-Disposition: inline; filename=\"r.html\"\r\n",
        ] {
            let raw = format!(
                "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                 --b\r\nContent-Type: text/plain\r\n\r\nThe report is attached.\r\n\
                 --b\r\n{headers}\r\n<h1>Report</h1>\r\n--b--\r\n"
            );
            let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
            let content = build_message_content(&parsed).expect("building content");

            assert_eq!(content.parts.len(), 1, "{headers}");
            assert_eq!(content.parts[0].content_type, "text/plain");
            assert_eq!(content.attachments.len(), 1, "{headers}");
            assert_eq!(content.attachments[0].filename.as_deref(), Some("r.html"));
        }
    }

    /// The body as it is shown, part by part.
    fn shown_body(raw: &str) -> Vec<String> {
        let raw = raw.replace('\n', "\r\n");
        let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
        build_message_content(&parsed)
            .expect("building content")
            .body_parts()
            .map(|part| String::from_utf8_lossy(&part.content).trim().to_string())
            .collect()
    }

    #[test]
    fn text_around_an_attachment_is_all_part_of_the_body() {
        let shown = shown_body(
            "Content-Type: multipart/mixed; boundary=\"b\"\n\n\
             --b\nContent-Type: text/plain\n\nbefore\n\
             --b\nContent-Type: image/png; name=\"a.png\"\n\nPNG\n\
             --b\nContent-Type: text/html\n\n<p>after</p>\n\
             --b\nContent-Type: text/plain\n\nfooter\n--b--\n",
        );
        assert_eq!(shown, ["before", "<p>after</p>", "footer"]);
    }

    #[test]
    fn one_version_is_picked_among_alternatives_and_only_there() {
        let shown = shown_body(
            "Content-Type: multipart/mixed; boundary=\"m\"\n\n\
             --m\nContent-Type: multipart/alternative; boundary=\"a\"\n\n\
             --a\nContent-Type: text/plain\n\nplain\n\
             --a\nContent-Type: text/html\n\n<p>html</p>\n\
             --a\nContent-Type: text/calendar\n\nBEGIN:VCALENDAR\n--a--\n\
             --m\nContent-Type: text/plain\n\nfooter\n--m--\n",
        );
        assert_eq!(shown, ["<p>html</p>", "footer"]);
    }

    /// Apple Mail's way: HTML, a file and more HTML as one of the versions.
    #[test]
    fn an_alternative_of_several_parts_is_shown_whole() {
        let shown = shown_body(
            "Content-Type: multipart/alternative; boundary=\"a\"\n\n\
             --a\nContent-Type: text/plain\n\nplain\n\
             --a\nContent-Type: multipart/mixed; boundary=\"m\"\n\n\
             --m\nContent-Type: text/html\n\n<p>one</p>\n\
             --m\nContent-Type: application/pdf; name=\"a.pdf\"\n\nPDF\n\
             --m\nContent-Type: text/html\n\n<p>two</p>\n--m--\n--a--\n",
        );
        assert_eq!(shown, ["<p>one</p>", "<p>two</p>"]);
    }

    #[test]
    fn body_text_stays_the_body_when_its_mailer_names_it() {
        // The root of a `multipart/related`, which carries a Content-ID.
        let raw = "Content-Type: multipart/related; boundary=\"b\"\r\n\r\n\
                   --b\r\nContent-Type: text/html\r\nContent-ID: <root@example.com>\r\n\r\n\
                   <p>Hello</p>\r\n--b--\r\n";
        let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
        let content = build_message_content(&parsed).expect("building content");
        assert!(content.part("text/html").is_some());
        assert!(content.attachments.is_empty());

        // A message that is one part with a file name.
        let raw = "Content-Type: text/plain; name=\"message.txt\"\r\n\r\nHello\r\n";
        let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
        let content = build_message_content(&parsed).expect("building content");
        assert!(content.part("text/plain").is_some());
    }

    #[test]
    fn a_named_text_part_is_an_attachment_before_and_after_opening() {
        // Older mailers attach a CSV as `text/csv; name=...` with no
        // Content-Disposition at all.  The list used to read that as "no
        // attachment" while the parsed message listed one, so the marker
        // appeared out of nowhere the moment the message was opened.
        assert!(body_contains_attachment(&multipart(
            "mixed",
            vec![
                body_part("text/plain", &[], None, None),
                body_part("text/csv", &[("name", "report.csv")], None, None),
            ]
        )));

        let raw = concat!(
            "Content-Type: multipart/mixed; boundary=\"b\"\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hello\r\n",
            "--b\r\n",
            "Content-Type: text/csv; name=\"report.csv\"\r\n",
            "\r\n",
            "a,b\r\n",
            "--b--\r\n",
        );
        let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
        let content = build_message_content(&parsed).expect("building content");

        assert_eq!(content.attachments.len(), 1);
        assert_eq!(
            content.attachments[0].filename.as_deref(),
            Some("report.csv")
        );
    }

    /// The envelope the list is built from names people, not addresses; a
    /// reopened draft has to be addressed from the headers themselves.
    #[test]
    fn a_message_reads_its_recipients_from_the_headers() {
        let raw = concat!(
            "To: =?UTF-8?Q?J=C3=B6rg?= <joerg@example.com>, \"Doe, John\" <john@example.com>\r\n",
            "Cc: team: ann@example.com, Bob <bob@example.com>;\r\n",
            "Bcc: boss@example.com\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hello\r\n",
        );
        let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
        let content = build_message_content(&parsed).expect("building content");

        assert_eq!(
            content.to,
            [
                "Jörg <joerg@example.com>",
                "\"Doe, John\" <john@example.com>"
            ]
        );
        assert_eq!(content.cc, ["ann@example.com", "Bob <bob@example.com>"]);
        assert_eq!(content.bcc, ["boss@example.com"]);
    }

    #[test]
    fn a_loaded_message_carries_the_headers_a_reply_is_addressed_from() {
        let raw = concat!(
            "From: \"Lovelace, Ada\" <ada@example.com>\r\n",
            "Reply-To: Dev list <dev@lists.example.org>\r\n",
            "Mail-Followup-To: dev@lists.example.org, Bob <bob@example.com>\r\n",
            "List-Post: <mailto:dev@lists.example.org>\r\n",
            "To: dev@lists.example.org\r\n",
            "Subject: Hello\r\n",
            "\r\n",
            "Hi.\r\n",
        );
        let parsed = mailparse::parse_mail(raw.as_bytes()).expect("parsing the fixture");
        let content = build_message_content(&parsed).expect("building content");

        assert_eq!(content.from, ["\"Lovelace, Ada\" <ada@example.com>"]);
        assert_eq!(content.reply_to, ["Dev list <dev@lists.example.org>"]);
        assert_eq!(
            content.mail_followup_to,
            ["dev@lists.example.org", "Bob <bob@example.com>"]
        );
        assert_eq!(content.list_post.as_deref(), Some("dev@lists.example.org"));
    }

    fn outgoing_with_bcc() -> OutgoingMessage {
        OutgoingMessage {
            to: vec!["\"Doe, John\" <john@example.com>".to_string()],
            cc: vec!["ann@example.com".to_string()],
            bcc: vec!["boss@example.com".to_string()],
            subject: "Lunch".to_string(),
            text_body: "Thursday?".to_string(),
            html_body: Some("<p>Thursday?</p>".to_string()),
            attachments: Vec::new(),
            ..Default::default()
        }
    }

    /// A saved draft has to come back with every recipient it went in with,
    /// Bcc included -- while what is sent must still not show its Bcc.
    #[test]
    fn a_saved_draft_keeps_its_bcc_and_a_sent_message_does_not() {
        let backend = ImapBackend::gmail("rob@example.com", "unused").expect("backend builds");

        let draft = backend
            .inner
            .build_compose_email(outgoing_with_bcc(), true)
            .expect("the draft builds")
            .formatted();
        let parsed = mailparse::parse_mail(&draft).expect("parsing the draft");
        let content = build_message_content(&parsed).expect("building content");
        assert_eq!(content.to, ["\"Doe, John\" <john@example.com>"]);
        assert_eq!(content.cc, ["ann@example.com"]);
        assert_eq!(content.bcc, ["boss@example.com"]);

        let sent = backend
            .inner
            .build_compose_email(outgoing_with_bcc(), false)
            .expect("the message builds")
            .formatted();
        let parsed = mailparse::parse_mail(&sent).expect("parsing the message");
        assert!(parsed.headers.get_first_header("Bcc").is_none());
    }

    #[test]
    fn mail_goes_out_under_the_display_name() {
        for (name, from) in [
            (None, "rob@example.com"),
            (Some("  "), "rob@example.com"),
            (Some("Rob Example"), "Rob Example <rob@example.com>"),
            (Some("Example,\n Röb"), "\"Example, Röb\" <rob@example.com>"),
        ] {
            let mut backend = ImapBackend::gmail("rob@example.com", "unused").expect("a backend");
            if let Some(name) = name {
                backend = backend.with_display_name(name);
            }
            let sent = backend
                .inner
                .build_compose_email(outgoing_with_bcc(), false)
                .expect("the message builds")
                .formatted();
            let parsed = mailparse::parse_mail(&sent).expect("parsing the message");
            let content = build_message_content(&parsed).expect("building content");
            assert_eq!(content.from, [from]);
        }
    }

    fn populate_state(count: u32) -> SharedState {
        let mut state = SharedState::default();
        for seq in 1..=count {
            state.insert(make_message(seq as u64, seq));
        }
        state.set_expected_exists(count);
        state
    }

    // ---------------------------------------------------------------
    //  remove_by_seq
    // ---------------------------------------------------------------

    #[test]
    fn remove_by_seq_handles_repeated_sequence_numbers() {
        let mut state = SharedState::default();
        for seq in 1..=5 {
            let stored = make_message(seq as u64, seq);
            state.insert(stored);
        }

        assert_eq!(state.messages.len(), 5);

        let first = state.remove_by_seq(3).expect("first removal");
        assert_eq!(first.id, 3);
        assert_eq!(first.seq, 3);
        let second = state.remove_by_seq(3).expect("second removal");
        assert_eq!(second.id, 4);
        assert_eq!(second.seq, 3);
        let third = state.remove_by_seq(3).expect("third removal");
        assert_eq!(third.id, 5);
        assert_eq!(third.seq, 3);
        assert!(state.remove_by_seq(3).is_none());

        assert_eq!(state.messages.len(), 2);
        assert!(state.seq_to_id.contains_key(&1));
        assert!(state.seq_to_id.contains_key(&2));
    }

    #[test]
    fn remove_lowest_seq_shifts_everything_down() {
        let mut state = populate_state(4);

        state.remove_by_seq(1).expect("remove seq 1");
        assert_eq!(state.messages.len(), 3);

        // Original seqs 2,3,4 should now be 1,2,3.
        for (expected_seq, expected_id) in [(1, 2), (2, 3), (3, 4)] {
            let stored = state.messages.get(&expected_id).unwrap();
            assert_eq!(stored.seq, expected_seq);
            assert_eq!(*state.seq_to_id.get(&expected_seq).unwrap(), expected_id);
        }
    }

    #[test]
    fn remove_highest_seq_leaves_others_unchanged() {
        let mut state = populate_state(4);

        state.remove_by_seq(4).expect("remove seq 4");
        assert_eq!(state.messages.len(), 3);

        for seq in 1..=3 {
            let stored = state.messages.get(&(seq as u64)).unwrap();
            assert_eq!(stored.seq, seq);
        }
    }

    #[test]
    fn remove_nonexistent_seq_returns_none() {
        let mut state = populate_state(3);
        assert!(state.remove_by_seq(99).is_none());
        assert_eq!(state.messages.len(), 3);
    }

    // ---------------------------------------------------------------
    //  Batch archive: simulate sequential move_message calls
    // ---------------------------------------------------------------

    /// Simulate the state mutations a batch of `move_message` calls performs:
    /// each one reads (uid, seq) from state, then calls remove_by_seq.
    /// After every removal the remaining seq numbers shift down.
    #[test]
    fn batch_archive_sequential_removes() {
        let mut state = populate_state(10);

        // Archive messages 3, 5, 7 (by id).  Their initial seqs are 3, 5, 7.
        // After removing seq 3, message 5 shifts to seq 4, message 7 to seq 6.
        // After removing seq 4 (was msg 5), message 7 shifts to seq 5.
        // After removing seq 5 (was msg 7), done.
        let ids_to_archive: Vec<u64> = vec![3, 5, 7];
        for id in &ids_to_archive {
            let seq = state.messages.get(id).expect("message exists").seq;
            state.remove_by_seq(seq).expect("removal succeeds");
        }

        assert_eq!(state.messages.len(), 7);
        for id in &ids_to_archive {
            assert!(!state.messages.contains_key(id));
        }

        // All remaining messages should have contiguous seqs 1..=7.
        let mut seqs: Vec<u32> = state.seq_to_id.keys().copied().collect();
        seqs.sort();
        assert_eq!(seqs, (1..=7).collect::<Vec<_>>());
    }

    /// A large batch archive that removes every other message, simulating a
    /// user selecting many messages and committing all at once.
    #[test]
    fn batch_archive_every_other_message() {
        let mut state = populate_state(20);
        let ids_to_archive: Vec<u64> = (1..=20).filter(|id| id % 2 == 0).collect();

        for id in &ids_to_archive {
            let seq = state.messages.get(id).expect("message exists").seq;
            state.remove_by_seq(seq).expect("removal succeeds");
        }

        assert_eq!(state.messages.len(), 10);
        let mut seqs: Vec<u32> = state.seq_to_id.keys().copied().collect();
        seqs.sort();
        assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
    }

    // ---------------------------------------------------------------
    //  Flag updates interleaved with moves (the bug scenario)
    // ---------------------------------------------------------------

    /// Simulate the state-level effect of interleaved flag changes and
    /// moves: an immediate batch marks messages as read, while a regular
    /// batch archives other messages.  After both complete, only the
    /// flag-changed messages should remain.
    #[test]
    fn interleaved_flag_change_and_move() {
        let mut state = populate_state(5);

        // Immediate batch: mark message 2 as read (flag change, stays in state).
        let uid = state.messages.get(&2).unwrap().uid;
        state.apply_flag_values(uid, MessageStatus::Read, false, false, false, false);
        let msg2 = &state.messages.get(&2).unwrap().message;
        assert_eq!(msg2.status, MessageStatus::Read);

        // Regular batch: archive messages 1, 3, 4, 5.
        for id in [1, 3, 4, 5] {
            let seq = state.messages.get(&id).expect("exists").seq;
            state.remove_by_seq(seq).expect("removal succeeds");
        }

        // Only message 2 should remain, at seq 1.
        assert_eq!(state.messages.len(), 1);
        let stored = state.messages.get(&2).unwrap();
        assert_eq!(stored.seq, 1);
        assert_eq!(stored.message.status, MessageStatus::Read);
    }

    /// Flag change followed by move of the SAME message (e.g. mark-as-read
    /// then archive): the flag change is a no-op on state structure, then
    /// the move removes it.
    #[test]
    fn flag_then_move_same_message() {
        let mut state = populate_state(3);

        // Flag change on message 2.
        let uid = state.messages.get(&2).unwrap().uid;
        state.apply_flag_values(uid, MessageStatus::Read, true, false, false, false);
        assert!(state.messages.contains_key(&2));

        // Now move (archive) message 2.
        let seq = state.messages.get(&2).unwrap().seq;
        state.remove_by_seq(seq).expect("remove msg 2");

        assert_eq!(state.messages.len(), 2);
        assert!(!state.messages.contains_key(&2));

        // Messages 1 and 3 remain with contiguous seqs.
        let mut seqs: Vec<u32> = state.seq_to_id.keys().copied().collect();
        seqs.sort();
        assert_eq!(seqs, vec![1, 2]);
    }

    // ---------------------------------------------------------------
    //  Lookup after removal (the "message not found" error path)
    // ---------------------------------------------------------------

    #[test]
    fn lookup_removed_message_returns_none() {
        let mut state = populate_state(3);

        state.remove_by_seq(2).expect("remove msg 2");

        // By message id.
        assert!(!state.messages.contains_key(&2));
        // By uid.
        assert!(!state.uid_to_id.contains_key(&2));
    }

    // ---------------------------------------------------------------
    //  expunge
    // ---------------------------------------------------------------

    #[test]
    fn expunge_decrements_expected_exists() {
        let mut state = populate_state(5);
        assert_eq!(state.expected_exists(), 5);

        state.expunge(3);
        assert_eq!(state.expected_exists(), 4);
        assert_eq!(state.messages.len(), 4);

        state.expunge(1);
        assert_eq!(state.expected_exists(), 3);
        assert_eq!(state.messages.len(), 3);
    }

    #[test]
    fn expunge_unknown_seq_decrements_exists_but_returns_none() {
        let mut state = populate_state(5);
        let result = state.expunge(99);
        assert!(result.is_none());
        assert_eq!(state.expected_exists(), 4);
        assert_eq!(state.messages.len(), 5);
    }

    // ---------------------------------------------------------------
    //  insert
    // ---------------------------------------------------------------

    #[test]
    fn insert_updates_all_indices() {
        let mut state = SharedState::default();
        state.insert(make_message_with_uid(42, 10, 500));

        assert!(state.messages.contains_key(&42));
        assert_eq!(*state.seq_to_id.get(&10).unwrap(), 42);
        assert_eq!(*state.uid_to_id.get(&500).unwrap(), 42);
    }

    #[test]
    fn insert_overwrites_existing_message_id() {
        let mut state = SharedState::default();
        state.insert(make_message(1, 1));

        // Re-insert the same id with a different seq.
        let mut replacement = make_message(1, 5);
        replacement.message.subject = "updated".to_string();
        state.insert(replacement);

        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages.get(&1).unwrap().seq, 5);
        assert_eq!(state.messages.get(&1).unwrap().message.subject, "updated");
    }

    // ---------------------------------------------------------------
    //  apply_flag_values
    // ---------------------------------------------------------------

    #[test]
    fn apply_flag_values_returns_none_when_unchanged() {
        let mut state = populate_state(1);
        // Message defaults: status=New, starred=false, answered=false, forwarded=false
        let result = state.apply_flag_values(1, MessageStatus::New, false, false, false, false);
        assert!(result.is_none());
    }

    #[test]
    fn apply_flag_values_updates_and_returns_message() {
        let mut state = populate_state(1);
        let result = state.apply_flag_values(1, MessageStatus::Read, true, false, false, false);
        let updated = result.expect("should return updated message");
        assert_eq!(updated.status, MessageStatus::Read);
        assert!(updated.starred);

        // State should reflect the change.
        let stored = &state.messages.get(&1).unwrap().message;
        assert_eq!(stored.status, MessageStatus::Read);
        assert!(stored.starred);
    }

    #[test]
    fn the_draft_flag_is_followed_both_ways() {
        let mut state = populate_state(1);
        let read = |flags: &[&'static str]| summarize_flags_from_names(flags.iter().copied()).5;
        assert!(read(&["\\Seen", "\\Draft"]));
        assert!(!read(&["\\Seen"]));

        let updated = state.apply_flag_values(1, MessageStatus::New, false, false, false, true);
        assert!(updated.expect("a change").draft);
        let updated = state.apply_flag_values(1, MessageStatus::New, false, false, false, false);
        assert!(!updated.expect("a change").draft);
    }

    /// An account on `server`, with its inbox open.
    fn open_inbox(server: &FakeServer) -> (ImapBackend, MailboxSnapshot, Receiver<BackendEvent>) {
        let mut backend = ImapBackend::gmail("rob@example.com", "secret").expect("a backend");
        Arc::get_mut(&mut backend.inner)
            .expect("nobody else has it yet")
            .account
            .imap = server.address();
        let (snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        (backend, snapshot, events)
    }

    /// The next event `pick` has a use for.
    fn wait_for<T>(events: &Receiver<BackendEvent>, pick: impl Fn(BackendEvent) -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let event = events.recv_timeout(left).expect("the event to come");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    }

    fn new_uid(event: BackendEvent) -> Option<u32> {
        match event {
            BackendEvent::NewMessage(message) => Some(message.uid),
            _ => None,
        }
    }

    /// An account on `server` that is not Gmail's.
    fn plain_account(server: &FakeServer, smtp: Server) -> ImapBackend {
        ImapBackend::new(ImapConfig {
            email: "rob@example.com".to_string(),
            display_name: Some("Rob".to_string()),
            imap: server.address(),
            username: "rob".to_string(),
            password: "secret".to_string(),
            smtp,
            smtp_username: "rob-smtp".to_string(),
            smtp_password: "secret-smtp".to_string(),
        })
        .expect("a backend")
    }

    const PLAIN_FOLDERS: &str = "* LIST () \".\" \"INBOX.Sent\"\r\n\
         * LIST () \".\" \"INBOX.Trash\"\r\n* LIST () \".\" \"Receipts\"\r\n";

    fn apply(backend: &ImapBackend, action: Action) -> Result<(), String> {
        backend
            .apply_actions(vec![action])
            .expect("the action to be taken")
            .recv_timeout(Duration::from_secs(10))
            .expect("the action to finish")
            .result
    }

    #[test]
    fn messages_and_folders_have_an_address_at_gmail() {
        let server = FakeServer::start([5]);
        let backend = plain_account(&server, server.address());
        let (snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        let message = Some(snapshot.messages[0].id);
        assert_eq!(backend.web_url(MailboxKind::Inbox, message).unwrap(), None);

        let gmail = ImapBackend::gmail("ada+x@gmail.com", "secret").expect("a backend");
        let folder = |kind| gmail.web_url(kind, None).unwrap().expect("an address");
        assert_eq!(
            folder(MailboxKind::Trash),
            "https://mail.google.com/mail/?authuser=ada%2Bx%40gmail.com#trash"
        );
        let label = MailboxKind::Folder(Folder::intern("Jobs/New ones", "Jobs/New ones"));
        assert!(folder(label).ends_with("#label/Jobs%2FNew+ones"));

        // As if the message had come from there.
        let messages = backend.inner.runtime.block_on(async {
            let mut state = backend.inner.state.lock().await;
            std::mem::take(&mut state.messages)
        });
        gmail.inner.runtime.block_on(async {
            gmail.inner.state.lock().await.messages = messages;
        });
        assert_eq!(
            gmail
                .web_url(MailboxKind::Inbox, message)
                .unwrap()
                .as_deref(),
            Some(
                "https://mail.google.com/mail/?authuser=ada%2Bx%40gmail.com\
                 #search/in%3Aanywhere+rfc822msgid%3A5%40example.com"
            )
        );
    }

    const GMAIL_FOLDERS: &str = "* LIST (\\All) \"/\" \"[Gmail]/All Mail\"\r\n";

    #[test]
    fn gmail_finds_the_thread_in_all_mail() {
        let server = FakeServer::start([5, 6]);
        {
            let mut account = server.account();
            account.capabilities = "X-GM-EXT-1 IDLE";
            account.folders = GMAIL_FOLDERS;
            account.all_mail = vec![(40, 5, 1), (41, 77, 5), (42, 99, 77)];
        }
        let backend = plain_account(&server, server.address());
        let (snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        server.wait_for_idle();
        server.account().commands.clear();

        let thread = backend
            .load_thread(snapshot.messages[0].id)
            .expect("the thread");
        // All but the draft.
        let ids: Vec<_> = thread.iter().map(|found| found.thread.clone()).collect();
        let ids_of = |id: u32, parent: u32| ThreadIds {
            id: Some(format!("{id}@example.com")),
            ancestors: vec![format!("{parent}@example.com")],
        };
        assert_eq!(ids, [ids_of(5, 1), ids_of(77, 5)]);
        assert_eq!(thread[1].status, MessageStatus::Read);
        assert_eq!(thread[1].labels.len(), 2);

        let text = |id| {
            let content = backend.load_message(id).expect("the message");
            String::from_utf8_lossy(&content.parts[0].content).into_owned()
        };
        assert!(text(thread[1].id).contains("Archived 41"));
        let raw = backend.load_raw_message(thread[1].id).expect("the source");
        assert!(raw.starts_with(b"Content-Type: text/plain\r\n"));
        // From there, it is the same thread.
        assert_eq!(backend.load_thread(thread[1].id).unwrap().len(), 2);

        let commands = std::mem::take(&mut server.account().commands);
        let count = |start: &str| commands.iter().filter(|it| it.starts_with(start)).count();
        assert_eq!(
            count("LOGIN"),
            1,
            "one more connection does for all: {commands:?}"
        );
        assert_eq!(count("SELECT"), 0, "the open folder is left alone");
        assert_eq!(count("DONE"), 0);

        // A connection that died in the meantime is replaced.
        server.disconnect(|_| {});
        assert!(text(thread[1].id).contains("Archived 41"));
        // Messages of the open folder still come from there.
        assert!(text(snapshot.messages[0].id).contains("Body 5"));
    }

    /// The rest of a thread is no different from the messages in the folder.
    #[test]
    fn a_message_in_all_mail_is_only_loaded_once() {
        let folder = tempfile::tempdir().unwrap();
        let server = FakeServer::start([5, 6]);
        {
            let mut account = server.account();
            account.capabilities = "X-GM-EXT-1 IDLE";
            account.folders = GMAIL_FOLDERS;
            account.all_mail = vec![(40, 5, 1), (41, 77, 5)];
        }
        let loads = || {
            let commands = std::mem::take(&mut server.account().commands);
            let loads = commands.iter().filter(|it| it.contains("BODY.PEEK[]"));
            loads.count()
        };
        for expected in [1, 0] {
            let (backend, snapshot, events) =
                open_with_cache(&server, folder.path(), ContentLimit::Everything);
            let thread = backend.load_thread(snapshot.messages[0].id).unwrap();
            for _ in 0..2 {
                let raw = backend.load_raw_message(thread[1].id).expect("the source");
                assert!(raw.ends_with(b"Archived 41"));
            }
            assert_eq!(loads(), expected);
            assert_eq!(cache_trouble(&events), None);
            quit(backend);
        }
    }

    #[test]
    fn gmail_searches_all_folders_in_all_mail() {
        let server = FakeServer::start([5, 6]);
        {
            let mut account = server.account();
            account.capabilities = "X-GM-EXT-1 IDLE";
            account.folders = GMAIL_FOLDERS;
            account.all_mail = vec![(40, 5, 1), (41, 77, 5), (42, 99, 77)];
            account.matches = vec![42, 40];
        }
        let backend = plain_account(&server, server.address());
        assert!(!backend.searches_everywhere(), "not that it was known");
        let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        server.wait_for_idle();
        assert!(backend.searches_everywhere());
        server.account().commands.clear();

        let found = backend
            .search_everywhere("has:attachment")
            .expect("matches");
        let id = |uid| message_id(MailboxKind::Archive, uid);
        let folders: Vec<_> = found.messages.iter().map(|(it, at)| (it.id, *at)).collect();
        assert_eq!(
            folders,
            [(id(40), MailboxKind::Sent), (id(42), MailboxKind::Drafts)]
        );
        assert_eq!(found.total, 2);
        {
            let commands = &server.account().commands;
            assert!(commands.contains(&r#"UID SEARCH X-GM-RAW "has:attachment""#.to_string()));
            assert!(
                !commands
                    .iter()
                    .any(|it| it == "DONE" || it.starts_with("SELECT"))
            );
        }

        // They work without being in the open folder, even if that is All Mail
        // and the backfill has not got to them.
        for folder in [MailboxKind::Inbox, MailboxKind::Archive] {
            let (_snapshot, _events) = backend.load_mailbox(folder).expect("the folder");
            let content = backend.load_message(id(40)).expect("the message");
            assert!(String::from_utf8_lossy(&content.parts[0].content).contains("Archived 40"));
            server.account().commands.clear();
            apply(&backend, Action::new(ActionType::Archive, id(40))).expect("the action");
            let commands = &server.account().commands;
            let store = commands.iter().position(|it| it.starts_with("UID STORE"));
            let store = store.expect("a change");
            assert_eq!(commands[store], r"UID STORE 40 -X-GM-LABELS (\Inbox)");
            assert!(commands[store - 1].contains("All Mail"), "{commands:?}");
        }
        let header_id = backend.inner.runtime.block_on(async {
            let found = backend.inner.found.lock().await;
            found[&id(40)].clone()
        });
        assert_eq!(header_id.as_deref(), Some("5@example.com"));
    }

    #[test]
    fn the_main_folder_of_a_message_is_the_one_to_act_on() {
        let server = FakeServer::start([5]);
        let backend = plain_account(&server, server.address());
        let (snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        let mut message = snapshot.messages[0].clone();
        let mut folder = |labels: &[&str]| {
            message.labels = labels.iter().map(|label| label.to_string()).collect();
            main_folder(&message)
        };
        assert_eq!(folder(&["Work", r"\\Sent", r"\\Inbox"]), MailboxKind::Inbox);
        assert_eq!(folder(&[r"\Sent"]), MailboxKind::Sent);
        assert_eq!(folder(&["Work", "Sent"]), MailboxKind::Archive);
    }

    #[test]
    fn only_gmail_searches_all_folders() {
        for (capabilities, folders) in [("IDLE", GMAIL_FOLDERS), ("X-GM-EXT-1 IDLE", "")] {
            let server = FakeServer::start([5]);
            server.account().capabilities = capabilities;
            server.account().folders = folders;
            let backend = plain_account(&server, server.address());
            let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
            assert_eq!(backend.searches_everywhere(), folders.is_empty());
            assert!(backend.search_everywhere("plan").is_err());
        }
    }

    #[test]
    fn a_search_brings_up_messages_before_the_backfill_does() {
        let server = FakeServer::start(1001..=1250);
        {
            let mut account = server.account();
            account.capabilities = "X-GM-EXT-1 IDLE";
            account.refuse_backfill = true;
            account.matches = vec![1003, 1040, 1240];
        }
        let backend = plain_account(&server, server.address());
        let (snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        assert_eq!(snapshot.messages[0].uid, 1151);

        let found = backend
            .search(MailboxKind::Inbox, "from:ada \"to do\"")
            .expect("matches");
        let id = |uid| message_id(MailboxKind::Inbox, uid);
        assert_eq!(found, [id(1240), id(1040), id(1003)]);
        // Announced by the time the search is done, and where they belong.
        let announced: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                BackendEvent::NewMessage(message) => Some((message.uid, message.seq)),
                _ => None,
            })
            .collect();
        assert_eq!(announced, [(1003, 3), (1040, 40)]);
        {
            let commands = &server.account().commands;
            let sent = |command: &str| commands.iter().any(|it| it.starts_with(command));
            assert!(sent(r#"UID SEARCH X-GM-RAW "from:ada \"to do\"""#));
            assert!(sent("UID FETCH 1040,1003 (FLAGS"), "{commands:?}");
        }

        // They can be used like any other, and the backfill leaves nothing out.
        apply(&backend, Action::new(ActionType::MarkAsRead, id(1003))).expect("the action");
        server.account().refuse_backfill = false;
        backend.load_message(id(1003)).expect("the message");
        let mut missing: HashSet<u32> = (1001..=1150).collect();
        while !missing.is_empty() {
            missing.remove(&wait_for(&events, new_uid));
        }
        let state = backend.inner.runtime.block_on(backend.inner.state.lock());
        assert_eq!(state.messages.len(), 250);
        assert!(state.ahead.is_empty());
    }

    #[test]
    fn a_refused_search_is_not_one_without_matches() {
        let server = FakeServer::start([5]);
        let backend = plain_account(&server, server.address());
        let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        let refusal = backend.search(MailboxKind::Inbox, "plan").unwrap_err();
        assert!(format!("{refusal:#}").contains("not like this"));

        server.account().matches = vec![5];
        let found = backend.search(MailboxKind::Inbox, "grüße \"to do\" an");
        assert_eq!(found.unwrap(), [message_id(MailboxKind::Inbox, 5)]);
        let commands = &server.account().commands;
        let search = commands
            .iter()
            .rfind(|command| command.starts_with("UID SEARCH"));
        assert_eq!(
            search.unwrap(),
            r#"UID SEARCH CHARSET UTF-8 TEXT {7} grüße TEXT "to do" TEXT "an""#
        );
    }

    #[test]
    fn a_query_cannot_break_out_of_the_search_command() {
        let command = |query, gmail| search_command(query, gmail).map(|it| it.join("|"));
        assert_eq!(
            command("a\r\nb \\", false).as_deref(),
            Some(r#"UID SEARCH TEXT "a" TEXT "b" TEXT "\\""#)
        );
        assert_eq!(
            command("ü \"a b\"", true).as_deref(),
            Some("UID SEARCH CHARSET UTF-8 X-GM-RAW {8}|ü \"a b\"")
        );
        assert_eq!(
            command("from:\"a b\" list:a.b\\ c", false).as_deref(),
            Some(r#"UID SEARCH FROM "a b" HEADER "List-Id" "a.b\\" TEXT "c""#)
        );
        assert_eq!(
            command("list:a.b from:ada", true).as_deref(),
            Some(r#"UID SEARCH X-GM-RAW "list:a.b from:ada""#)
        );
        assert_eq!(command("from:", false), None);
        assert_eq!(command(" \"\" ", false), None);
        assert_eq!(command(" ", true), None);
    }

    #[test]
    fn threads_are_not_looked_up_without_gmail_or_all_mail() {
        for (capabilities, folders) in [("IDLE", GMAIL_FOLDERS), ("X-GM-EXT-1 IDLE", "")] {
            let server = FakeServer::start([5]);
            server.account().capabilities = capabilities;
            server.account().folders = folders;
            let backend = plain_account(&server, server.address());
            let (snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
            assert!(
                backend
                    .load_thread(snapshot.messages[0].id)
                    .expect("no thread")
                    .is_empty()
            );
            let account = server.account();
            let logins = account.commands.iter().filter(|it| it.starts_with("LOGIN"));
            assert_eq!(logins.count(), 1);
        }
    }

    /// No IDLE, no MOVE, nothing said about folders, and no labels to ask for.
    #[test]
    fn a_server_with_nothing_but_the_basics_will_do() {
        let server = FakeServer::start([5, 6, 7]);
        server.account().folders = PLAIN_FOLDERS;
        // Another program is not done with this one.
        server.account().deleted = vec![6];
        let backend = plain_account(&server, server.address());
        let (snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        assert_eq!(snapshot.messages.len(), 3);
        assert_eq!(
            backend.list_folders().expect("folders"),
            [
                MailboxKind::Inbox,
                MailboxKind::Sent,
                MailboxKind::Trash,
                MailboxKind::Folder(Folder::intern("Receipts", "Receipts")),
            ]
        );

        server.account().uids.push(8);
        assert_eq!(wait_for(&events, new_uid), 8);

        server.account().seen.push(7);
        let changed = wait_for(&events, |event| match event {
            BackendEvent::MessageFlagsChanged(message) => Some(message),
            _ => None,
        });
        assert_eq!(changed.uid, 7);
        assert_eq!(changed.status, MessageStatus::Read);
        assert!(changed.important);
        server.account().seen.clear();

        let id = snapshot.messages[0].id;
        apply(&backend, Action::new(ActionType::Delete, id)).expect("deleted");
        {
            let account = server.account();
            assert_eq!(account.uids, [6, 7, 8]);
            assert_eq!(account.deleted, [6], "still marked, and still there");
            assert!(
                account
                    .commands
                    .iter()
                    .any(|command| command == "UID COPY 5 \"INBOX.Trash\"")
            );
            assert!(!account.commands.iter().any(|command| {
                command.contains("X-GM")
                    || command == "IDLE"
                    || command.starts_with("UID MOVE")
                    || command.starts_with("LIST (")
            }));
        }

        let id = snapshot.messages[2].id;
        let error = apply(&backend, Action::new(ActionType::Archive, id)).unwrap_err();
        assert!(
            error.contains("there is no Archive folder on this account"),
            "{error}"
        );
        // Neither copied nor marked.
        assert_eq!(server.account().uids, [6, 7, 8]);
        apply(&backend, Action::new(ActionType::MarkAsImportant, id)).expect("a keyword");
        assert!(
            server
                .account()
                .commands
                .contains(&"UID STORE 7 +FLAGS.SILENT ($Important)".to_string())
        );
    }

    #[test]
    fn a_server_that_can_do_more_is_asked_to() {
        let server = FakeServer::start([5, 6]);
        {
            let mut account = server.account();
            account.capabilities = "IDLE UIDPLUS SPECIAL-USE";
            account.folders = PLAIN_FOLDERS;
            account.special_folders = "* LIST (\\Trash) \".\" \"Receipts\"\r\n";
            account.deleted = vec![6];
        }
        let backend = plain_account(&server, server.address());
        let (snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        server.wait_for_idle();

        let id = snapshot.messages[0].id;
        apply(&backend, Action::new(ActionType::Delete, id)).expect("deleted");
        let account = server.account();
        assert_eq!(account.uids, [6]);
        let command = |text: &str| account.commands.iter().any(|command| command == text);
        // Over the one that is only called like it.
        assert!(command("UID COPY 5 \"Receipts\""));
        assert!(command("UID EXPUNGE 5"));
    }

    /// The outcome of each of `actions`, by UID.
    fn apply_all(backend: &ImapBackend, actions: Vec<Action>) -> Vec<(u32, bool)> {
        let count = actions.len();
        let statuses = backend.apply_actions(actions).expect("taken");
        let status = |_| statuses.recv_timeout(Duration::from_secs(10));
        let statuses = (0..count).map(status).map(|it| it.expect("a status"));
        statuses
            .map(|it| (it.action.message_id as u32, it.result.is_ok()))
            .collect()
    }

    /// What has been sent since the last time, except for the listing of
    /// messages.
    fn take_changes(server: &FakeServer) -> Vec<String> {
        let mut commands = std::mem::take(&mut server.account().commands);
        commands.retain(|it| !it.contains("FETCH") && !it.contains("SEARCH"));
        commands
    }

    fn server_that_moves(uids: impl IntoIterator<Item = u32>) -> FakeServer {
        let server = FakeServer::start(uids);
        server.account().capabilities = "IDLE MOVE";
        server.account().folders = PLAIN_FOLDERS;
        server
    }

    #[test]
    fn messages_are_moved_together() {
        let server = server_that_moves(1..=9);
        let backend = plain_account(&server, server.address());
        let (_snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        server.wait_for_idle();
        server.account().commands.clear();

        let action = |kind, uid| Action::new(kind, message_id(MailboxKind::Inbox, uid));
        let file = ActionType::MoveToFolder {
            from: MailboxKind::Inbox,
            to: MailboxKind::Sent,
        };
        let actions = vec![
            action(ActionType::Delete, 7),
            action(ActionType::Delete, 2),
            action(ActionType::Delete, 5),
            action(file, 1),
            action(file, 9),
            action(ActionType::MarkAsRead, 3),
        ];
        let expected = [7, 2, 5, 1, 9, 3].map(|uid| (uid, true));
        assert_eq!(apply_all(&backend, actions), expected);
        server.wait_for_idle();
        assert_eq!(
            take_changes(&server),
            [
                "UID MOVE 7,2,5 \"INBOX.Trash\"",
                "UID MOVE 1,9 \"INBOX.Sent\"",
                "UID STORE 3 +FLAGS.SILENT (\\Seen)",
                "IDLE",
            ]
        );

        let removed: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                BackendEvent::MessageDeleted(id) => Some(id as u32),
                _ => None,
            })
            .collect();
        assert_eq!(removed, [7, 2, 5, 1, 9]);
        let state = backend.inner.runtime.block_on(backend.inner.state.lock());
        let uids: Vec<_> = state
            .seq_to_id
            .iter()
            .map(|(seq, id)| (*seq, *id as u32))
            .collect();
        assert_eq!(uids, [(1, 3), (2, 4), (3, 6), (4, 8)]);
        assert_eq!(state.expected_exists(), 4);
    }

    #[test]
    fn a_message_that_cannot_be_moved_does_not_hold_up_the_others() {
        let server = server_that_moves(1..=6);
        server.account().immovable = Some(3);
        let backend = plain_account(&server, server.address());
        let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        server.wait_for_idle();
        server.account().commands.clear();

        let delete = |uid| Action::new(ActionType::Delete, message_id(MailboxKind::Inbox, uid));
        let outcome = apply_all(&backend, (2..=5).map(delete).collect());
        assert_eq!(outcome, [(2, true), (3, false), (4, true), (5, true)]);
        server.wait_for_idle();
        // What has moved before the refusal is not moved again.
        assert_eq!(
            take_changes(&server),
            [
                "UID MOVE 2,3,4,5 \"INBOX.Trash\"",
                "UID MOVE 3 \"INBOX.Trash\"",
                "UID MOVE 4 \"INBOX.Trash\"",
                "UID MOVE 5 \"INBOX.Trash\"",
                "IDLE",
            ]
        );
        assert_eq!(server.account().uids, [1, 3, 6]);
    }

    #[test]
    fn messages_are_moved_together_out_of_a_folder_that_is_not_open() {
        let server = server_that_moves(1..=4);
        let backend = plain_account(&server, server.address());
        let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Sent).expect("the folder");
        server.wait_for_idle();
        server.account().commands.clear();

        let delete = |uid| Action::new(ActionType::Delete, message_id(MailboxKind::Inbox, uid));
        let outcome = apply_all(&backend, (1..=3).map(delete).collect());
        assert_eq!(outcome, [(1, true), (2, true), (3, true)]);
        server.wait_for_idle();
        assert_eq!(
            take_changes(&server),
            [
                "SELECT \"INBOX\"",
                "UID MOVE 1,2,3 \"INBOX.Trash\"",
                "SELECT \"INBOX.Sent\"",
                "IDLE",
            ]
        );
    }

    #[test]
    fn a_large_batch_is_moved_in_parts() {
        let count = MAX_MOVED_AT_ONCE as u32 + 50;
        let server = server_that_moves(1..=count);
        let backend = plain_account(&server, server.address());
        let (snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        for _ in snapshot.messages.len()..count as usize {
            wait_for(&events, new_uid);
        }
        server.wait_for_idle();
        server.account().commands.clear();

        let delete = |uid| Action::new(ActionType::Delete, message_id(MailboxKind::Inbox, uid));
        let outcome = apply_all(&backend, (1..=count).map(delete).collect());
        assert!(outcome.iter().all(|(_, is_done)| *is_done));
        assert!(server.account().uids.is_empty());
        let moved = take_changes(&server).into_iter();
        let moved: Vec<_> = moved
            .filter(|command| command.starts_with("UID MOVE"))
            .map(|command| command.split(',').count())
            .collect();
        assert_eq!(moved, [MAX_MOVED_AT_ONCE, 50]);
    }

    #[test]
    fn no_password_goes_to_a_server_that_refuses_to_encrypt() {
        let server = FakeServer::start([5]);
        let mut backend = plain_account(&server, server.address());
        Arc::get_mut(&mut backend.inner)
            .expect("nobody else has it yet")
            .account
            .imap
            .security = Security::StartTls;
        let error = backend.load_mailbox(MailboxKind::Inbox).err();
        let error = format!("{:#}", error.expect("no connection"));
        assert!(error.contains("refuses STARTTLS"), "{error}");
        assert_eq!(server.account().commands, ["STARTTLS"]);
    }

    /// Take one message over SMTP, and return what the client had to say.
    fn smtp_server() -> (Server, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let address = Server {
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().expect("an address").port(),
            security: Security::None,
        };
        let heard = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("a client");
            let mut out = stream.try_clone().expect("a second handle");
            out.write_all(b"220 ready\r\n").expect("written");
            let mut heard = String::new();
            let mut in_message = false;
            for line in BufReader::new(stream).lines() {
                let line = line.expect("a line");
                let answer = match line.as_str() {
                    "." => "250 taken\r\n",
                    _ if in_message => "",
                    "DATA" => "354 go on\r\n",
                    "QUIT" => "221 bye\r\n",
                    line if line.starts_with("EHLO") => "250-here\r\n250 AUTH PLAIN\r\n",
                    line if line.starts_with("AUTH") => "235 fine\r\n",
                    _ => "250 fine\r\n",
                };
                in_message = (in_message || line == "DATA") && line != ".";
                heard.push_str(&line);
                heard.push('\n');
                out.write_all(answer.as_bytes()).expect("written");
                if line == "." {
                    break;
                }
            }
            heard
        });
        (address, heard)
    }

    #[test]
    fn a_sent_message_is_stored_with_its_blind_copies() {
        let server = FakeServer::start([5]);
        server.account().folders = PLAIN_FOLDERS;
        let (smtp, heard) = smtp_server();
        let backend = plain_account(&server, smtp);
        backend
            .send_message(outgoing_with_bcc())
            .expect("the message to go out");

        let heard = heard.join().expect("the server to finish");
        assert!(heard.contains("RCPT TO:<boss@example.com>"));
        assert!(heard.contains("From: Rob <rob@example.com>") || heard.contains("From: \"Rob\""));
        assert!(!heard.contains("Bcc:"));

        let account = server.account();
        let [stored] = &account.appended[..] else {
            panic!("one copy");
        };
        assert!(stored.starts_with("Bcc: boss@example.com\r\n"));
        let id = |text: &str| {
            let line = text.lines().find(|line| line.starts_with("Message-ID:"));
            line.expect("a Message-ID").to_string()
        };
        assert_eq!(id(stored), id(&heard));
        assert!(
            account
                .commands
                .iter()
                .any(|command| command.starts_with("APPEND \"INBOX.Sent\" (\\Seen)"))
        );
    }

    #[test]
    fn a_message_that_could_not_be_stored_was_sent_nevertheless() {
        let server = FakeServer::start([5]);
        let (smtp, heard) = smtp_server();
        let backend = plain_account(&server, smtp);
        let error = backend.send_message(outgoing_with_bcc()).unwrap_err();
        assert!(error.is::<NotStored>(), "{error:#}");
        assert_eq!(
            error.to_string(),
            "not saved to Sent: there is no Sent folder on this account"
        );
        heard.join().expect("the server to finish");
    }

    #[test]
    fn every_outgoing_message_has_an_id_of_its_own() {
        let backend = ImapBackend::gmail("rob@example.com", "secret").expect("a backend");
        let id = || {
            let raw = backend
                .inner
                .build_compose_email(outgoing_with_bcc(), false)
                .expect("the message builds")
                .formatted();
            let parsed = mailparse::parse_mail(&raw).expect("parsing the message");
            assert_eq!(parsed.headers.get_first_value("In-Reply-To"), None);
            assert_eq!(parsed.headers.get_first_value("References"), None);
            build_message_content(&parsed)
                .expect("building content")
                .message_id
                .expect("a Message-ID")
        };
        let first = id();
        assert!(first.ends_with("@example.com"), "{first}");
        assert_ne!(first, id());
    }

    /// A draft takes whatever is in the recipient fields and gives it back; to
    /// be sent, a message needs addresses.
    #[test]
    fn a_draft_needs_no_finished_recipients() {
        let backend = ImapBackend::gmail("rob@example.com", "secret").expect("a backend");
        let build = |outgoing: &OutgoingMessage, draft| {
            backend
                .inner
                .build_compose_email(outgoing.clone(), draft)
                .map(|email| email.formatted())
        };
        let list = |entries: &[&str]| entries.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        let nobody = OutgoingMessage {
            text_body: "To be continued".to_string(),
            ..Default::default()
        };
        let unfinished = OutgoingMessage {
            to: list(&["Ann <ann@example.com>", "john@", "Jörg"]),
            cc: list(&["bob"]),
            bcc: list(&["boss@example.com", "\"Doe, J"]),
            ..nobody.clone()
        };

        for (outgoing, to, cc, bcc) in [
            (&nobody, vec![], vec![], vec![]),
            (
                &unfinished,
                vec!["Ann <ann@example.com>", "john@, Jörg"],
                vec!["bob"],
                vec!["boss@example.com", "\"Doe, J"],
            ),
        ] {
            assert!(build(outgoing, false).is_err(), "that cannot be sent");
            let raw = build(outgoing, true).expect("the draft builds");
            let parsed = mailparse::parse_mail(&raw).expect("parsing the draft");
            let content = build_message_content(&parsed).expect("building content");
            assert_eq!(content.to, to);
            assert_eq!(content.cc, cc);
            assert_eq!(content.bcc, bcc);
        }

        let error = build(&unfinished, false).unwrap_err();
        assert_eq!(format!("{error}"), "invalid To address: john@");
    }

    /// Written into a draft and read back from it, a thread is the same -- one
    /// too long for a line, too.
    #[test]
    fn a_draft_keeps_the_thread_it_belongs_to() {
        let backend = ImapBackend::gmail("rob@example.com", "secret").expect("a backend");
        let references: Vec<String> = (0..40)
            .map(|n| {
                format!(
                    "CAF+message-number-{n:04}_{}@mail.example.com",
                    "x".repeat(40)
                )
            })
            .collect();
        let outgoing = OutgoingMessage {
            in_reply_to: vec![references[39].clone(), "in>jec\r\nted: x".to_string()],
            references: references.clone(),
            ..outgoing_with_bcc()
        };
        let raw = backend
            .inner
            .build_compose_email(outgoing, true)
            .expect("the draft builds")
            .formatted();
        assert!(
            raw.split(|byte| *byte == b'\n')
                .all(|line| line.len() <= 998),
            "RFC 5322 allows no longer lines"
        );
        let parsed = mailparse::parse_mail(&raw).expect("parsing the draft");
        let content = build_message_content(&parsed).expect("building content");
        assert_eq!(content.in_reply_to, references[39..]);
        assert_eq!(content.references, references);
    }

    #[test]
    fn opening_a_message_connects_again_if_the_connection_is_gone() {
        let server = FakeServer::start([5, 6]);
        let (backend, snapshot, _events) = open_inbox(&server);
        let id = snapshot.messages[0].id;

        server.wait_for_idle();
        server.disconnect(|_| {});
        for _ in 0..2 {
            let content = backend.load_message(id).expect("the message to open");
            assert_eq!(content.parts[0].content, b"Body 5");
        }
        assert_eq!(
            backend.load_raw_message(id).expect("the source"),
            b"Content-Type: text/plain\r\n\r\nBody 5"
        );
    }

    /// New mail keeps coming in after an attempt to open a message has failed,
    /// and the next attempt works.
    #[test]
    fn a_failed_open_does_not_stop_syncing() {
        let server = FakeServer::start([5, 6]);
        let (backend, snapshot, events) = open_inbox(&server);
        let id = snapshot.messages[0].id;

        // The server says no.
        server.account().refuse_bodies = true;
        assert!(backend.load_message(id).is_err());
        server.account().uids.push(7);
        assert_eq!(wait_for(&events, new_uid), 7);

        // There is no server to ask.
        server.wait_for_idle();
        server.disconnect(|account| account.refuse_logins = true);
        assert!(backend.load_message(id).is_err());
        {
            let mut account = server.account();
            account.refuse_logins = false;
            account.refuse_bodies = false;
        }
        backend.load_message(id).expect("the message to open");
        server.account().uids.push(8);
        assert_eq!(wait_for(&events, new_uid), 8);
    }

    /// The seq and UID of every cached message, in order.
    async fn cached(backend: &ImapBackend) -> Vec<(u32, u32)> {
        let state = backend.inner.state.lock().await;
        state
            .seq_to_id
            .iter()
            .map(|(seq, id)| {
                let stored = &state.messages[id];
                assert_eq!((stored.seq, stored.message.seq), (*seq, *seq));
                (*seq, stored.uid)
            })
            .collect()
    }

    /// The events that come in until the UID `last` is announced.
    fn events_until(events: &Receiver<BackendEvent>, last: u32) -> Vec<String> {
        let mut seen = Vec::new();
        loop {
            let (text, done) = wait_for(events, |event| match event {
                BackendEvent::NewMessage(message) => {
                    Some((format!("new {}", message.uid), message.uid == last))
                }
                BackendEvent::MessageDeleted(id) => Some((format!("gone {}", id as u32), false)),
                BackendEvent::MessageFlagsChanged(message) => {
                    Some((format!("{:?} {}", message.status, message.uid), false))
                }
                _ => None,
            });
            seen.push(text);
            if done {
                return seen;
            }
        }
    }

    /// An account on `server` that keeps its cache in `folder`, with its inbox
    /// open.  Gmail's, if the server says so.
    fn open_with_cache(
        server: &FakeServer,
        folder: &std::path::Path,
        limit: ContentLimit,
    ) -> (ImapBackend, MailboxSnapshot, Receiver<BackendEvent>) {
        server.account().commands.clear();
        let cache = Cache::new(folder.to_path_buf(), true, limit);
        let backend = plain_account(server, server.address()).with_cache(&cache);
        let (snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        (backend, snapshot, events)
    }

    /// Where the message with `uid` belongs.
    fn thread_of(uid: u32) -> ThreadIds {
        ThreadIds {
            id: Some(format!("{uid}@example.com")),
            ancestors: vec![format!("root{uid}@example.com")],
        }
    }

    /// The UIDs in `snapshot`, and those of the messages that are read.  Every
    /// message has to be where the server has it.
    fn listed(server: &FakeServer, snapshot: &MailboxSnapshot) -> (Vec<u32>, Vec<u32>) {
        for message in &snapshot.messages {
            let uid = server.account().uids[message.seq as usize - 1];
            assert_eq!(message.uid, uid);
            assert_eq!(message.subject, format!("Subject {uid}"));
            assert_eq!(message.sender, "Ada <ada@example.com>");
            assert_eq!(message.sent.unix_timestamp(), 1_767_261_600);
            assert_eq!(message.size, 100);
            assert_eq!(message.thread, thread_of(uid));
        }
        let uids = snapshot.messages.iter().map(|message| message.uid);
        let read = snapshot
            .messages
            .iter()
            .filter(|message| message.status == MessageStatus::Read)
            .map(|message| message.uid);
        (uids.collect(), read.collect())
    }

    /// Wait until the whole mailbox is on the list and in the cache.
    fn wait_for_backfill(server: &FakeServer, backend: &ImapBackend) {
        for _ in 0..1000 {
            let count = server.account().uids.len();
            let is_done = backend.inner.runtime.block_on(async {
                backend.inner.state.lock().await.messages.len() == count
                    && !backend.inner.backfill_active.load(Ordering::SeqCst)
            });
            if is_done {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the mailbox was never loaded");
    }

    /// End Elma.  Its tasks would otherwise go on, and keep the cache open.
    fn quit(backend: ImapBackend) {
        // More than once, as one that is about to end may start another: an
        // action is reported as done before IDLE goes on.
        while Arc::strong_count(&backend.inner) > 1 {
            backend.inner.runtime.block_on(async {
                backend.inner.stop_backfill_task().await;
                backend.inner.pause_idle().await.expect("an end to IDLE");
            });
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Which servers can say what has changed, and which cannot.
    const WITH_AND_WITHOUT_MOD_SEQ: [Option<u64>; 2] = [None, Some(10)];

    fn cached_account(uids: impl IntoIterator<Item = u32>, mod_seq: Option<u64>) -> FakeServer {
        let server = FakeServer::start(uids);
        {
            let mut account = server.account();
            account.capabilities = "IDLE CONDSTORE";
            account.highest_mod_seq = mod_seq;
        }
        server
    }

    /// Everything that can happen to a mailbox while Elma is not running.
    #[test]
    fn a_cached_mailbox_opens_as_it_is_on_the_server() {
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=250, mod_seq);
            server.account().mark(3, true);
            let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);

            let (backend, snapshot, _events) = open();
            assert_eq!(snapshot.messages.len(), 100, "nothing is known yet");
            wait_for_backfill(&server, &backend);
            assert_eq!(
                server.account().take_fetched().0,
                ["151:250", "51:150", "1:50"]
            );
            quit(backend);

            // Nothing.
            let (backend, snapshot, _events) = open();
            assert_eq!(snapshot.total, 250);
            assert_eq!(listed(&server, &snapshot), ((1..=250).collect(), vec![3]));
            assert_eq!(server.account().take_fetched(), (vec![], 1));
            quit(backend);

            // Old and new messages are read or not any more, some are gone, and
            // others are new.
            {
                let mut account = server.account();
                account.mark(3, false);
                account.mark(4, true);
                account.mark(249, true);
                account.uids.retain(|uid| ![1, 100, 250].contains(uid));
                account.uids.extend([251, 252]);
                account.mark(252, true);
            }
            let (backend, snapshot, _events) = open();
            assert_eq!(snapshot.total, 249);
            let uids = server.account().uids.clone();
            assert_eq!(listed(&server, &snapshot), (uids, vec![4, 249, 252]));
            assert_eq!(server.account().take_fetched().0, ["248:249"]);
            quit(backend);

            // And it is remembered like that.
            let (backend, snapshot, _events) = open();
            let uids = server.account().uids.clone();
            assert_eq!(listed(&server, &snapshot), (uids, vec![4, 249, 252]));
            assert_eq!(server.account().take_fetched().0, Vec::<String>::new());
            quit(backend);

            // All of it.
            server.account().uids.clear();
            let (backend, snapshot, _events) = open();
            assert_eq!(snapshot.total, 0);
            assert!(snapshot.messages.is_empty());
            quit(backend);
        }
    }

    /// Put the messages `uids` in the cache, the way they were at first.
    fn fill_cache(
        server: &FakeServer,
        folder: &std::path::Path,
        uids: impl IntoIterator<Item = u32>,
    ) {
        let cache = Cache::new(folder.to_path_buf(), true, ContentLimit::Nothing);
        let account = cache.account("rob", &["imap", "127.0.0.1", &server.port.to_string()]);
        let position = Position {
            mod_seq: server.account().highest_mod_seq,
            ..Position::default()
        };
        account.begin_folder("INBOX", 1, &position);
        let messages = uids.into_iter().map(|uid| {
            let message = CachedMessage {
                sent: 1_767_261_600,
                sender: "Ada <ada@example.com>".to_string(),
                recipients: Vec::new(),
                subject: format!("Subject {uid}"),
                size: 100,
                has_attachments: false,
                thread: thread_of(uid),
                list_id: None,
                arrived: Some(1_767_261_600),
                flags: Flags::default(),
                labels: Vec::new(),
            };
            (uid, message)
        });
        account.add_messages("INBOX", 1, &messages.collect::<Vec<_>>());
    }

    /// Quitting before all of a mailbox is loaded leaves holes in the cache once
    /// there is new mail.
    #[test]
    fn holes_in_the_cache_are_filled() {
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=1500, mod_seq);
            // As if it had been left at various points.
            let known = [1..=50, 700..=900, 1200..=1390].into_iter().flatten();
            fill_cache(&server, folder.path(), known);
            server.account().mark(20, true);
            server.account().mark(60, true);
            server.account().mark(1300, true);

            let (backend, snapshot, events) =
                open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            assert_eq!(snapshot.total, 1500);
            let (_, read) = listed(&server, &snapshot);
            wait_for_backfill(&server, &backend);
            let mut all = snapshot;
            all.messages
                .extend(events.try_iter().map(|event| match event {
                    BackendEvent::NewMessage(message) => message,
                    other => panic!("{other:?}"),
                }));
            all.messages.sort_by_key(|message| message.seq);
            assert_eq!(
                listed(&server, &all),
                ((1..=1500).collect(), vec![20, 60, 1300])
            );
            assert!(mod_seq.is_none() || read == [20, 1300]);
            let fetched: u32 = server
                .account()
                .take_fetched()
                .0
                .iter()
                .map(|range| {
                    let (start, end) = range.split_once(':').unwrap_or((range, range));
                    end.parse::<u32>().unwrap() + 1 - start.parse::<u32>().unwrap()
                })
                .sum();
            assert_eq!(fetched, 1500 - 50 - 201 - 191, "none is loaded twice");
        }
    }

    /// A new `UIDVALIDITY` makes everything that is known worthless.  So does a
    /// server that has been set back, only that it does not say so.
    #[test]
    fn a_mailbox_that_starts_over_is_loaded_again() {
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            for is_restored in [false, true] {
                let folder = tempfile::tempdir().unwrap();
                let server = cached_account(1..=20, mod_seq);
                let open = || open_with_cache(&server, folder.path(), ContentLimit::Everything);
                let (backend, snapshot, _events) = open();
                backend
                    .load_message(snapshot.messages[4].id)
                    .expect("a message");
                quit(backend);

                {
                    let mut account = server.account();
                    account.uids.truncate(10);
                    account.mark(5, true);
                    if is_restored {
                        account.on_select = "* OK [UIDNEXT 11] next\r\n".to_string();
                    } else {
                        account.uid_validity = 2;
                    }
                }
                let (backend, snapshot, events) = open();
                assert_eq!(listed(&server, &snapshot), ((1..=10).collect(), vec![5]));
                assert_eq!(server.account().take_fetched().0, ["1:10"]);
                backend
                    .load_message(snapshot.messages[4].id)
                    .expect("a message");
                assert!(
                    server
                        .account()
                        .commands
                        .iter()
                        .any(|command| command.contains("BODY.PEEK[]")),
                    "it is not the one from before"
                );
                assert!(events.try_iter().next().is_none(), "nothing to report");
            }
        }
    }

    #[test]
    fn a_message_removed_while_its_mailbox_is_opened_shifts_the_others() {
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=20, mod_seq);
            let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            quit(open().0);
            server.account().removed_while_listing = vec![7, 3];
            let (_backend, snapshot, _events) = open();
            let uids: Vec<u32> = (1..=20).filter(|uid| ![3, 7].contains(uid)).collect();
            assert_eq!(snapshot.total, 18);
            assert_eq!(listed(&server, &snapshot), (uids, vec![]));
            assert_eq!(server.account().take_fetched().0, Vec::<String>::new());
        }
    }

    /// The server has already put together the list when the message arrives,
    /// but announces it before it is done.
    #[test]
    fn mail_that_arrives_while_a_mailbox_is_opened_is_no_reason_for_distrust() {
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=20, mod_seq);
            let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            quit(open().0);
            server.account().arriving_while_listing = vec![22, 21];
            let (_backend, snapshot, events) = open();
            assert_eq!(cache_trouble(&events), None);
            assert_eq!(snapshot.total, 22);
            assert_eq!(listed(&server, &snapshot), ((1..=22).collect(), vec![]));
            assert_eq!(server.account().take_fetched().0, ["21:22"]);
        }
    }

    /// The commands that bring the flags in the cache up to date.
    const CATCHING_UP: [&str; 2] = ["CHANGEDSINCE", "SIZE MODSEQ"];

    /// 3 is removed, 5 is read, and 21 and 22 arrive.
    fn change_a_lot(account: &mut fake_server::Account) -> String {
        account.uids.retain(|uid| *uid != 3);
        account.uids.extend([21, 22]);
        account.mark(5, true);
        let mod_seq = account.highest_mod_seq.unwrap();
        format!("* 3 EXPUNGE\r\n* 21 EXISTS\r\n* 4 FETCH (FLAGS (\\Seen) MODSEQ ({mod_seq}))\r\n")
    }

    #[test]
    fn what_happens_while_catching_up_is_not_missed() {
        for during in CATCHING_UP {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=20, Some(10));
            let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            quit(open().0);
            server.account().mark(7, true);
            server.account().meanwhile = Some((during, change_a_lot));
            let (backend, snapshot, events) = open();
            assert_eq!(cache_trouble(&events), None);
            let uids = server.account().uids.clone();
            assert_eq!(snapshot.total, 21);
            assert_eq!(listed(&server, &snapshot), (uids, vec![5, 7]), "{during}");
            quit(backend);

            let (_backend, snapshot, events) = open();
            assert_eq!(cache_trouble(&events), None);
            assert_eq!(listed(&server, &snapshot).1, [5, 7]);
            assert_eq!(server.account().take_fetched().0, Vec::<String>::new());
        }
    }

    /// Nor if that is where the server is found out.
    #[test]
    fn what_happens_before_the_cache_is_given_up_is_not_missed() {
        for during in CATCHING_UP {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=20, Some(10));
            let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            quit(open().0);
            {
                let mut account = server.account();
                account.mark(7, true);
                account.arrivals.insert(9, "02-Jan-2026 10:00:00 +0000");
                account.meanwhile = Some((during, change_a_lot));
            }
            let (_backend, snapshot, events) = open();
            assert!(cache_trouble(&events).is_some());
            let uids = server.account().uids.clone();
            assert_eq!(snapshot.total, 21);
            assert_eq!(listed(&server, &snapshot), (uids, vec![5, 7]), "{during}");
            assert_eq!(server.account().take_fetched().0, ["1:21"]);
        }
    }

    /// The numbers of messages in one mailbox mean nothing in the next.
    #[test]
    fn opening_a_mailbox_does_not_change_the_one_before() {
        for during in CATCHING_UP {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=20, Some(10));
            server.account().folders = PLAIN_FOLDERS;
            let (backend, _, _) = open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            backend.load_mailbox(MailboxKind::Sent).expect("sent");
            backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
            server.account().mark(7, true);
            server.account().meanwhile = Some((during, change_a_lot));
            let (_, events) = backend.load_mailbox(MailboxKind::Sent).expect("sent");
            for event in events.try_iter() {
                let id = match event {
                    BackendEvent::NewMessage(message)
                    | BackendEvent::MessageFlagsChanged(message) => message.id,
                    BackendEvent::MessageDeleted(id) => id,
                    other => panic!("{other:?}"),
                };
                let folder = message_location(id).map(|(folder, _)| folder);
                assert_eq!(folder, Some(MailboxKind::Sent), "{during}");
            }
        }
    }

    fn cache_trouble(events: &Receiver<BackendEvent>) -> Option<String> {
        events.try_iter().find_map(|event| match event {
            BackendEvent::CacheTrouble(message) => Some(message),
            _ => None,
        })
    }

    /// Whatever a server does wrong, the list is right, the user is told, and
    /// nothing of what the cache is wrong about survives.
    #[test]
    fn a_server_that_cannot_be_relied_upon_is_not_cached() {
        type Change = fn(&mut fake_server::Account);
        let cases: [(&str, Option<u64>, Change); 7] = [
            (
                "the server numbers the messages in Inbox anew each time",
                None,
                |account| {
                    account.on_select = "* NO [UIDNOTSTICKY] sorry\r\n".to_string();
                },
            ),
            (
                "the server gives the number of one message to another",
                None,
                |account| {
                    account.arrivals.insert(5, "02-Jan-2026 10:00:00 +0000");
                },
            ),
            (
                "the server gives the number of one message to another",
                Some(10),
                |account| {
                    account.arrivals.insert(5, "02-Jan-2026 10:00:00 +0000");
                },
            ),
            (
                "the server does not report all changes of flags",
                Some(10),
                |account| account.seen.push(5),
            ),
            (
                "the server does not report all changes of flags",
                Some(10),
                |account| {
                    account.mark(7, true);
                    account.seen.push(5);
                },
            ),
            (
                "the server does not list all of its messages",
                None,
                |account| account.unlisted = Some(5),
            ),
            ("the server refuses: certainly not", None, |account| {
                account.refuse = Some("UID SEARCH");
            }),
        ];
        for (reason, mod_seq, change) in cases {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=20, mod_seq);
            let open = || open_with_cache(&server, folder.path(), ContentLimit::Everything);
            let (backend, snapshot, events) = open();
            assert_eq!(cache_trouble(&events), None);
            let id = snapshot.messages[4].id;
            backend.load_message(id).expect("a message");
            quit(backend);

            change(&mut server.account());
            let (backend, snapshot, events) = open();
            let trouble = cache_trouble(&events).expect("the user to be told");
            assert!(
                trouble.starts_with("Not using the cache: ") && trouble.contains(reason),
                "{trouble}"
            );
            let seen = server.account().seen.clone();
            let (uids, mut read) = listed(&server, &snapshot);
            assert_eq!(uids, (1..=20).collect::<Vec<_>>());
            read.sort_by_key(|uid| seen.iter().position(|seen| seen == uid));
            assert_eq!(read, seen, "{reason}");
            // The message is loaded, and so is it the second time.
            for _ in 0..2 {
                server.account().commands.clear();
                backend.load_message(id).expect("a message");
                assert!(!server.account().commands.is_empty(), "{reason}");
            }
        }
    }

    /// The messages that were confirmed before the server was found out are not
    /// to be trusted, either, and must not be missing from the list.
    #[test]
    fn a_server_found_out_halfway_through_leaves_nothing_behind() {
        let folder = tempfile::tempdir().unwrap();
        let server = cached_account(1..=1300, None);
        fill_cache(&server, folder.path(), 1..=1300);
        // Too far down to be among what is confirmed at first.
        server
            .account()
            .arrivals
            .insert(200, "02-Jan-2026 10:00:00 +0000");

        let (backend, snapshot, events) =
            open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        assert_eq!(snapshot.messages.len(), 1000);
        wait_for_backfill(&server, &backend);
        let mut all = snapshot;
        let mut trouble = Vec::new();
        for event in events.try_iter() {
            match event {
                BackendEvent::NewMessage(message) => all.messages.push(message),
                BackendEvent::CacheTrouble(message) => trouble.push(message),
                other => panic!("{other:?}"),
            }
        }
        all.messages.sort_by_key(|message| message.seq);
        assert_eq!(listed(&server, &all), ((1..=1300).collect(), vec![]));
        assert_eq!(trouble.len(), 1, "{trouble:?}");
        // All of them came from the server.
        assert_eq!(server.account().take_fetched().0, ["1:300"]);
    }

    /// However many messages are new, some that are known are looked at.
    #[test]
    fn new_mail_does_not_keep_a_server_from_being_checked() {
        let folder = tempfile::tempdir().unwrap();
        let server = cached_account(1..=20, Some(10));
        let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        quit(open().0);
        {
            let mut account = server.account();
            account.uids.retain(|uid| *uid != 8);
            account.uids.extend(21..=140);
            account.seen.push(5);
        }
        let (_backend, _snapshot, events) = open();
        let trouble = cache_trouble(&events).expect("the user to be told");
        assert!(
            trouble.contains("does not report all changes of flags"),
            "{trouble}"
        );
    }

    /// Once the server has said that a message is there, it need not be asked
    /// for the content again, nor be there at all.
    #[test]
    fn a_message_is_only_loaded_once() {
        let folder = tempfile::tempdir().unwrap();
        let server = cached_account(1..=5, Some(1));
        let open = |limit| open_with_cache(&server, folder.path(), limit);
        let loads = || {
            let mut account = server.account();
            let commands = std::mem::take(&mut account.commands);
            commands
                .iter()
                .filter(|command| command.contains("BODY.PEEK[]"))
                .count()
        };

        let (backend, snapshot, _events) = open(ContentLimit::Everything);
        let id = snapshot.messages[2].id;
        let first = backend.load_raw_message(id).expect("a message");
        assert_eq!(backend.load_raw_message(id).expect("a message"), first);
        assert_eq!(loads(), 1);
        quit(backend);

        let (backend, _snapshot, _events) = open(ContentLimit::Everything);
        server.wait_for_idle();
        server.disconnect(|account| account.refuse_logins = true);
        let content = backend.load_message(id).expect("a message");
        assert_eq!(content.parts[0].content, b"Body 3");
        assert_eq!(loads(), 0);
        server.account().refuse_logins = false;
        quit(backend);

        // Gone from the server is gone from here.
        server.account().uids.retain(|uid| *uid != 3);
        let stored = || walk(&folder.path().join("content"));
        assert_eq!(stored(), 1);
        quit(open(ContentLimit::Everything).0);
        assert_eq!(stored(), 0);

        // Not to be kept.
        let (backend, snapshot, _events) = open(ContentLimit::Nothing);
        for _ in 0..2 {
            backend
                .load_raw_message(snapshot.messages[0].id)
                .expect("a message");
        }
        assert_eq!(loads(), 2);
        assert!(!folder.path().join("content").exists());
    }

    /// Without the headers, there is no telling which messages are gone.
    #[test]
    fn nothing_is_left_of_the_messages_in_an_empty_mailbox() {
        let folder = tempfile::tempdir().unwrap();
        let server = cached_account(1..=5, Some(1));
        let open = || open_with_cache(&server, folder.path(), ContentLimit::Everything);
        let (backend, snapshot, _events) = open();
        let id = snapshot.messages[2].id;
        backend.load_message(id).expect("a message");
        quit(backend);
        let stored = || walk(&folder.path().join("content"));
        assert_eq!(stored(), 1);
        std::fs::remove_dir_all(folder.path().join("headers")).unwrap();
        server.account().uids.clear();
        quit(open().0);
        assert_eq!(stored(), 0);
    }

    /// The number of files in `folder`.
    fn walk(folder: &std::path::Path) -> usize {
        let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
        entries
            .map(|entry| match entry.path() {
                path if path.is_dir() => walk(&path),
                _ => 1,
            })
            .sum()
    }

    /// A flag that is changed in Elma is as good as any other change.
    #[test]
    fn a_flag_changed_here_is_not_lost_on_the_cache() {
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=5, mod_seq);
            let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            let (backend, snapshot, _events) = open();
            let action = Action::new(ActionType::MarkAsRead, snapshot.messages[1].id);
            apply(&backend, action).expect("marked");
            server.account().mark(2, true);
            quit(backend);
            let (backend, snapshot, events) = open();
            assert_eq!(listed(&server, &snapshot).1, [2]);
            assert_eq!(cache_trouble(&events), None);

            server.account().refuse = Some("UID STORE");
            let action = Action::new(ActionType::MarkAsUnread, snapshot.messages[1].id);
            let error = apply(&backend, action).expect_err("a refusal");
            assert!(error.contains("certainly not"), "{error}");
        }
    }

    /// After a reconnect, too, flags are as they are on the server, however far
    /// down the message is.
    #[test]
    fn a_reconnect_finds_every_flag_that_has_changed() {
        let folder = tempfile::tempdir().unwrap();
        let server = cached_account(1..=250, Some(10));
        let (backend, _snapshot, events) =
            open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        wait_for_backfill(&server, &backend);
        server.wait_for_idle();
        while events.try_recv().is_ok() {}
        server.disconnect(|account| {
            account.mark(2, true);
            account.mark(240, true);
        });
        let expect_read = |uid| {
            let changed = wait_for(&events, |event| match event {
                BackendEvent::MessageFlagsChanged(message) => Some(message),
                _ => None,
            });
            assert_eq!((changed.uid, changed.status), (uid, MessageStatus::Read));
        };
        expect_read(2);
        expect_read(240);

        // The next time, only what has changed since is of interest.
        server.wait_for_idle();
        server.disconnect(|account| account.mark(3, true));
        expect_read(3);
        let account = server.account();
        let asked = account.commands.iter();
        let asked: Vec<_> = asked
            .filter_map(|command| command.split_once("CHANGEDSINCE "))
            .map(|(_, since)| since)
            .collect();
        assert_eq!(asked, ["10)", "12)"]);
    }

    /// Also from a server that cannot say which have changed, or will not.
    #[test]
    fn a_reconnect_asks_for_all_flags_if_it_has_to() {
        let cases = [
            ("IDLE", None, None),
            ("IDLE X-GM-EXT-1", None, None),
            (
                "IDLE CONDSTORE",
                Some(10),
                Some("FETCH 1:250 (UID FLAGS) (CHANGEDSINCE"),
            ),
        ];
        for (capabilities, mod_seq, refuse) in cases {
            let folder = tempfile::tempdir().unwrap();
            let server = cached_account(1..=250, mod_seq);
            server.account().capabilities = capabilities;
            let (backend, _snapshot, events) =
                open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            wait_for_backfill(&server, &backend);
            server.wait_for_idle();
            while events.try_recv().is_ok() {}
            server.disconnect(|account| {
                account.refuse = refuse;
                account.mark(2, true);
                account.mark(240, true);
            });
            for uid in [240, 2] {
                let changed = wait_for(&events, |event| match event {
                    BackendEvent::MessageFlagsChanged(message) => Some(message),
                    _ => None,
                });
                assert_eq!(
                    (changed.uid, changed.status),
                    (uid, MessageStatus::Read),
                    "{capabilities}"
                );
            }
        }
    }

    /// Nobody wants to wait for the flags of a large mailbox to read a message.
    #[test]
    fn all_flags_are_refreshed_a_few_at_a_time() {
        let folder = tempfile::tempdir().unwrap();
        let server = cached_account(1..=1800, None);
        fill_cache(&server, folder.path(), 1..=1800);
        let (backend, snapshot, events) =
            open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        wait_for_backfill(&server, &backend);
        server.wait_for_idle();
        while events.try_recv().is_ok() {}
        server.disconnect(|account| {
            account.commands.clear();
            account.mark(2, true);
        });
        let id = snapshot.messages.last().expect("a message").id;
        backend.load_raw_message(id).expect("a message");
        wait_for(&events, |event| match event {
            BackendEvent::MessageFlagsChanged(message) => (message.uid == 2).then_some(()),
            _ => None,
        });
        let account = server.account();
        let mut refreshed = vec![0; 1801];
        for command in &account.commands {
            let Some(range) = command
                .strip_prefix("FETCH ")
                .and_then(|command| command.strip_suffix(" (UID FLAGS)"))
            else {
                continue;
            };
            let (start, end) = range.split_once(':').unwrap_or((range, range));
            let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
            assert!(end - start < 500, "{range}");
            refreshed[start..=end].iter_mut().for_each(|it| *it += 1);
        }
        assert!(refreshed[1..].iter().all(|count| *count > 0));
    }

    /// The mailbox may also start over while it is open.
    #[test]
    fn a_mailbox_that_starts_over_during_a_reconnect_is_loaded_again() {
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            for is_restored in [false, true] {
                let folder = tempfile::tempdir().unwrap();
                let server = cached_account(1..=20, mod_seq);
                let open = || open_with_cache(&server, folder.path(), ContentLimit::Everything);
                let (backend, snapshot, events) = open();
                backend
                    .load_message(snapshot.messages[4].id)
                    .expect("a message");
                let stored = || walk(&folder.path().join("content"));
                assert_eq!(stored(), 1);
                server.wait_for_idle();
                server.disconnect(|account| {
                    account.uids.truncate(10);
                    account.mark(5, true);
                    if is_restored {
                        account.on_select = "* OK [UIDNEXT 11] next\r\n".to_string();
                    } else {
                        account.uid_validity = 2;
                    }
                });
                let seen = events_until(&events, 10);
                let gone = seen.iter().filter(|event| event.starts_with("gone"));
                assert_eq!(gone.count(), 20, "{seen:?}");
                server.wait_for_idle();
                assert_eq!(stored(), 0, "it was another message");
                quit(backend);

                // What was loaded after that is in the cache.
                let (_backend, snapshot, events) = open();
                assert_eq!(cache_trouble(&events), None);
                assert_eq!(listed(&server, &snapshot), ((1..=10).collect(), vec![5]));
                assert_eq!(server.account().take_fetched().0, Vec::<String>::new());
            }
        }
    }

    const FAMILY_LABEL: &str = "* LIST () \"/\" \"Family\"\r\n";
    const RENAMED_LABEL: &str = "* LIST () \"/\" \"Relatives\"\r\n";

    /// Gmail with `uids`, one old and one new message of which have a label, and
    /// another one of each is important.
    fn labelled_account(uids: impl IntoIterator<Item = u32>) -> FakeServer {
        let server = cached_account(uids, Some(10));
        {
            let mut account = server.account();
            account.capabilities = "IDLE CONDSTORE X-GM-EXT-1";
            account.folders = FAMILY_LABEL;
            account.label(3, "Family");
            account.label(4, r#""\\Important""#);
            account.label(240, r#"Family "Entw&APw-rfe""#);
            account.label(241, r#""\\Important" "\\Starred""#);
        }
        server
    }

    /// What `backend` shows has to be what `server` has, labels included.
    fn assert_labels(server: &FakeServer, backend: &ImapBackend) {
        let state = backend.inner.runtime.block_on(backend.inner.state.lock());
        let account = server.account();
        assert_eq!(state.messages.len(), account.uids.len());
        for stored in state.messages.values() {
            let uid = stored.uid;
            let labels = account.labels.get(&uid).copied().unwrap_or_default();
            let labels = labels.split_whitespace();
            let mut labels: Vec<_> = labels
                .map(|it| decode_mailbox_name(&unescape(it.trim_matches('"'))))
                .collect();
            labels.sort_unstable();
            let mut shown = stored.message.labels.clone();
            shown.sort_unstable();
            assert_eq!(shown, labels, "{uid}");
            let is_important = labels.iter().any(|it| it.ends_with("Important"));
            assert_eq!(stored.message.important, is_important, "{uid}");
            let is_read = stored.message.status == MessageStatus::Read;
            assert_eq!(is_read, account.seen.contains(&uid), "{uid}");
        }
    }

    /// Whether the server has been asked about every message again.
    fn has_confirmed_all(server: &FakeServer) -> bool {
        let account = server.account();
        let mut commands = account.commands.iter();
        commands.any(|it| it.contains("RFC822.SIZE X-GM-LABELS)"))
    }

    /// Labels are part of what may have changed.
    #[test]
    fn gmail_only_says_which_flags_and_labels_have_changed() {
        let folder = tempfile::tempdir().unwrap();
        let server = labelled_account(1..=250);
        let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        let (backend, _snapshot, events) = open();
        wait_for_backfill(&server, &backend);
        assert_labels(&server, &backend);
        // New mail comes with labels as well.
        server.wait_for_idle();
        while events.try_recv().is_ok() {}
        server.account().label(251, "Work");
        server.account().uids.push(251);
        wait_for(&events, |event| match event {
            BackendEvent::MessageFlagsChanged(message) => (message.uid == 251).then_some(()),
            _ => None,
        });
        quit(backend);

        let changes: [fn(&mut Account); 3] = [
            |_| {},
            |account| {
                account.label(3, "");
                account.label(4, "Work");
                account.label(5, r#""\\Important""#);
                account.label(240, "Work");
                account.mark(6, true);
                account.mark(241, true);
            },
            // The same ones.
            |account| {
                account.labels.insert(241, r#""\\Starred" "\\Important""#);
            },
        ];
        for change in changes {
            change(&mut server.account());
            let (backend, snapshot, events) = open();
            assert_eq!(snapshot.messages.len(), 251, "all at once");
            assert_labels(&server, &backend);
            assert_eq!(cache_trouble(&events), None);
            assert!(!has_confirmed_all(&server));
            assert_eq!(server.account().take_fetched().0, Vec::<String>::new());
            quit(backend);
        }
    }

    /// Nobody knows whether Gmail takes that for a change of the messages.
    #[test]
    fn a_label_that_is_renamed_is_so_for_all_messages() {
        let folder = tempfile::tempdir().unwrap();
        let server = labelled_account(1..=250);
        let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        let (backend, _snapshot, _events) = open();
        wait_for_backfill(&server, &backend);
        quit(backend);
        {
            let mut account = server.account();
            account.folders = RENAMED_LABEL;
            account.labels.insert(3, "Relatives");
            // Elma ends before it gets to all of them.
            account.refuse = Some("FETCH 1:250 (UID FLAGS INTERNALDATE");
        }
        let (backend, _snapshot, _events) = open();
        wait_for_backfill(&server, &backend);
        quit(backend);
        server.account().refuse = None;

        for is_known in [false, true] {
            let (backend, _snapshot, events) = open();
            wait_for_backfill(&server, &backend);
            assert_labels(&server, &backend);
            assert_eq!(cache_trouble(&events), None);
            assert_eq!(has_confirmed_all(&server), !is_known);
            assert_eq!(server.account().take_fetched().0, Vec::<String>::new());
            quit(backend);
        }
    }

    /// A search lists messages without everything there is to know about them.
    #[test]
    fn what_a_search_was_ahead_with_ends_up_in_the_cache_as_well() {
        let folder = tempfile::tempdir().unwrap();
        let server = labelled_account(1..=250);
        server.account().refuse_backfill = true;
        server.account().matches = vec![3, 40];
        let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        let (backend, _snapshot, _events) = open();
        let found = backend.search(MailboxKind::Inbox, "plan").expect("matches");
        assert_eq!(found.len(), 2);
        let state = || backend.inner.runtime.block_on(backend.inner.state.lock());
        assert_eq!(state().messages.len(), 102);
        assert_eq!(state().ahead.len(), 2);

        server.account().refuse_backfill = false;
        backend.load_message(found[0]).expect("a message");
        wait_for_backfill(&server, &backend);
        assert!(state().ahead.is_empty());
        assert_labels(&server, &backend);
        quit(backend);

        let (backend, snapshot, events) = open();
        assert_eq!(snapshot.messages.len(), 250);
        assert_labels(&server, &backend);
        assert_eq!(cache_trouble(&events), None);
        assert_eq!(server.account().take_fetched().0, Vec::<String>::new());
        quit(backend);
    }

    /// If Gmail does not say so about one message, others may have changed, too.
    #[test]
    fn labels_that_change_in_silence_are_noticed() {
        let folder = tempfile::tempdir().unwrap();
        let server = labelled_account(1..=250);
        let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        let (backend, _snapshot, _events) = open();
        wait_for_backfill(&server, &backend);
        quit(backend);
        server.account().labels.insert(3, "Work");
        server.account().labels.insert(240, "Work");
        server.account().mark(7, true);
        for is_known in [false, true] {
            let (backend, _snapshot, events) = open();
            wait_for_backfill(&server, &backend);
            assert_labels(&server, &backend);
            assert_eq!(cache_trouble(&events), None);
            assert_eq!(has_confirmed_all(&server), !is_known);
            quit(backend);
        }
    }

    /// Without its labels, a message is not what it is on the server.
    #[test]
    fn messages_are_not_kept_without_their_labels() {
        let folder = tempfile::tempdir().unwrap();
        let server = labelled_account(1..=250);
        let open = || open_with_cache(&server, folder.path(), ContentLimit::Nothing);
        server.account().refuse = Some("FETCH 1:50 (UID X-GM-LABELS)");
        let (backend, _snapshot, _events) = open();
        wait_for_backfill(&server, &backend);
        quit(backend);
        server.account().refuse = None;
        let (backend, _snapshot, _events) = open();
        wait_for_backfill(&server, &backend);
        assert_labels(&server, &backend);
        assert_eq!(server.account().take_fetched().0, ["1:50"]);
    }

    #[test]
    fn a_reconnect_catches_up_with_labels() {
        for is_renamed in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let server = labelled_account(1..=250);
            let (backend, _snapshot, events) =
                open_with_cache(&server, folder.path(), ContentLimit::Nothing);
            wait_for_backfill(&server, &backend);
            // The second time, there is nothing left of the first.
            for round in 0..2 {
                server.wait_for_idle();
                while events.try_recv().is_ok() {}
                let is_renamed = is_renamed && round == 0;
                let uid = 3 + round;
                server.disconnect(|account| {
                    account.commands.clear();
                    if is_renamed {
                        account.folders = RENAMED_LABEL;
                        account.labels.insert(uid, "Relatives");
                    } else {
                        account.label(uid, "Work");
                    }
                });
                wait_for(&events, |event| match event {
                    BackendEvent::MessageFlagsChanged(message) => {
                        (message.uid == uid).then_some(())
                    }
                    _ => None,
                });
                server.wait_for_idle();
                assert_labels(&server, &backend);
                let account = server.account();
                let mut asked = account.commands.iter();
                assert_eq!(asked.any(|it| it.contains("CHANGEDSINCE")), !is_renamed);
            }
        }
    }

    #[test]
    fn the_backfill_works_around_what_is_there() {
        let mut state = SharedState {
            uids: (1..=20).collect(),
            backfill_below: Some(21),
            ..SharedState::default()
        };
        for seq in [20, 19, 12, 3] {
            state.insert(make_message(u64::from(seq), seq));
        }
        let cached = CachedMessage::of(&make_message(1, 1));
        for uid in [18, 17, 8, 7, 6, 5] {
            state.unconfirmed.insert(uid, cached.clone());
        }
        let mut ranges = Vec::new();
        while let Some((start, end)) = state.next_backfill_range(3) {
            assert_eq!(state.missing_ranges(start, end), [(start, end)]);
            ranges.push((start, end));
            state.backfill_below = Some(start);
        }
        assert_eq!(
            ranges,
            [
                (17, 18),
                (14, 16),
                (13, 13),
                (9, 11),
                (5, 8),
                (4, 4),
                (1, 2)
            ]
        );
        assert_eq!(state.missing_ranges(2, 13), [(2, 2), (4, 11), (13, 13)]);

        // Everything moves down by one.
        state.backfill_below = Some(9);
        state.expunge(2);
        assert_eq!(state.next_backfill_range(3), Some((4, 7)));
    }

    /// What happened while the connection was down shows once it is back.
    #[test]
    fn a_reconnect_catches_up_with_the_mailbox() {
        let server = FakeServer::start([5, 6, 7, 8]);
        let (backend, _snapshot, events) = open_inbox(&server);

        // Asleep: 5 and 7 are deleted, 6 is read, 9 and 10 arrive.
        server.wait_for_idle();
        server.disconnect(|account| {
            account.uids = vec![6, 8, 9, 10];
            account.seen = vec![6];
        });

        assert_eq!(
            events_until(&events, 10),
            ["gone 5", "gone 7", "Read 6", "new 9", "new 10"]
        );
        let cached = backend.inner.runtime.block_on(cached(&backend));
        assert_eq!(cached, [(1, 6), (2, 8), (3, 9), (4, 10)]);

        // And carries on from there.
        server.account().uids.push(11);
        assert_eq!(events_until(&events, 11), ["new 11"]);
    }

    /// The machine goes to sleep with only part of the mailbox loaded.
    #[test]
    fn loading_a_mailbox_goes_on_once_the_connection_is_back() {
        let server = cached_account(1..=450, None);
        server.account().meanwhile = Some(("FETCH 151:250 ", |account| {
            account.refuse_next_login = true;
            account.hang_up();
            String::new()
        }));
        let backend = plain_account(&server, server.address());
        let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        wait_for_backfill(&server, &backend);
    }

    /// The server lets the client back in every time, only to hang up again.
    #[test]
    fn loading_a_mailbox_goes_on_after_several_connections_are_lost() {
        fn hang_up_again(account: &mut Account) -> String {
            account.lost_connections += 1;
            if account.lost_connections < 10 {
                account.meanwhile = Some(("FETCH 151:250 ", hang_up_again));
            }
            account.hang_up();
            String::new()
        }
        for mod_seq in WITH_AND_WITHOUT_MOD_SEQ {
            let server = cached_account(1..=450, mod_seq);
            server.account().meanwhile = Some(("FETCH 151:250 ", hang_up_again));
            let backend = plain_account(&server, server.address());
            let (_snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
            wait_for_backfill(&server, &backend);
            assert_eq!(server.account().lost_connections, 10);
        }
    }

    /// The same number of messages as before is no sign of nothing having
    /// happened.
    #[test]
    fn a_removal_and_an_arrival_do_not_cancel_out() {
        let server = FakeServer::start([5, 6]);
        let (_backend, _snapshot, events) = open_inbox(&server);

        server.wait_for_idle();
        server.disconnect(|account| account.uids = vec![6, 7]);
        assert_eq!(events_until(&events, 7), ["gone 5", "new 7"]);
    }

    /// With a new UIDVALIDITY every message is another one, whatever its UID,
    /// and the mailbox is loaded from scratch -- older messages included.
    #[test]
    fn a_new_uidvalidity_loads_the_mailbox_again() {
        let server = FakeServer::start([1, 2]);
        let (backend, _snapshot, events) = open_inbox(&server);

        server.wait_for_idle();
        server.disconnect(|account| {
            account.uid_validity = 2;
            account.uids = (1..=150).collect();
        });
        let first = events_until(&events, 150);
        assert_eq!(first[..3], ["gone 1", "gone 2", "new 51"]);
        let rest = events_until(&events, 50);
        assert_eq!(rest.len(), 50);
        let cached = backend.inner.runtime.block_on(cached(&backend));
        assert_eq!(cached, (1..=150).map(|n| (n, n)).collect::<Vec<_>>());
    }

    #[test]
    fn reconciling_an_unchanged_mailbox_changes_nothing() {
        let mut state = SharedState::default();
        for seq in 3..=5 {
            state.insert(make_message(u64::from(seq), seq));
        }
        state.set_expected_exists(5);
        let uids: Vec<u32> = (1..=5).collect();
        let selected = SelectedMailbox {
            uid_validity: Some(1),
            ..SelectedMailbox::default()
        };
        assert_eq!(state.reconcile(&uids, &selected), Reconciled::default());
        assert_eq!(state.expected_exists(), 5);
        assert_eq!(state.next_backfill_range(100), Some((1, 2)));

        // One of the two that were never loaded is gone.
        let changes = state.reconcile(&uids[1..], &selected);
        assert!(changes.removed.is_empty());
        assert!(changes.renumbered);
        assert_eq!(state.expected_exists(), 4);
        assert_eq!(state.next_backfill_range(100), Some((1, 1)));
    }

    #[test]
    fn apply_flag_values_unknown_uid_returns_none() {
        let mut state = populate_state(1);
        let result = state.apply_flag_values(999, MessageStatus::Read, false, false, false, false);
        assert!(result.is_none());
    }

    // ---------------------------------------------------------------
    //  update_labels
    // ---------------------------------------------------------------

    #[test]
    fn update_labels_sets_important_flag() {
        let mut state = populate_state(1);

        let result = state.update_labels(1, vec!["\\Important".to_string()]);
        let updated = result.expect("labels changed");
        assert!(updated.important);
        assert_eq!(updated.labels, vec!["\\Important"]);
    }

    #[test]
    fn update_labels_handles_escaped_important() {
        let mut state = populate_state(1);

        // Gmail sometimes sends \\Important (double backslash from IMAP parser).
        let result = state.update_labels(1, vec!["\\\\Important".to_string()]);
        let updated = result.expect("labels changed");
        assert!(updated.important);
    }

    // ---------------------------------------------------------------
    //  has_important_attribute
    // ---------------------------------------------------------------

    #[test]
    fn important_attribute_detected_regardless_of_locale() {
        // Both an English and a German account list the same `\Important`
        // attribute, only the mailbox name differs.
        let attrs = vec![
            NameAttribute::NoInferiors,
            NameAttribute::Extension("\\Important".into()),
        ];
        assert!(has_important_attribute(&attrs));
    }

    #[test]
    fn important_attribute_absent_on_other_mailboxes() {
        let attrs = vec![NameAttribute::NoInferiors, NameAttribute::Flagged];
        assert!(!has_important_attribute(&attrs));

        let attrs = vec![NameAttribute::Extension("\\Foobar".into())];
        assert!(!has_important_attribute(&attrs));
    }

    #[test]
    fn update_labels_returns_none_when_unchanged() {
        let mut state = populate_state(1);
        state.update_labels(1, vec!["Foo".to_string()]);

        let result = state.update_labels(1, vec!["Foo".to_string()]);
        assert!(result.is_none());
    }

    // ---------------------------------------------------------------
    //  Seq renumbering consistency under various removal patterns
    // ---------------------------------------------------------------

    /// Verify the three index maps stay consistent after a complex
    /// sequence of inserts and removals.
    #[test]
    fn indices_stay_consistent_after_mixed_operations() {
        let mut state = populate_state(8);

        // Remove from the middle, then both ends.
        state.remove_by_seq(4);
        state.remove_by_seq(1);
        state.remove_by_seq(6); // shifted seq of original msg 8

        assert_eq!(state.messages.len(), 5);
        assert_eq!(state.seq_to_id.len(), 5);
        assert_eq!(state.uid_to_id.len(), 5);

        // Every seq_to_id entry must point to a message whose stored seq
        // matches the key, and whose uid is in uid_to_id.
        for (&seq, &id) in &state.seq_to_id {
            let stored = state.messages.get(&id).unwrap();
            assert_eq!(stored.seq, seq, "seq mismatch for message {id}");
            assert_eq!(
                *state.uid_to_id.get(&stored.uid).unwrap(),
                id,
                "uid_to_id mismatch for message {id}"
            );
        }
    }

    /// Removing all messages one-by-one from the front should leave
    /// an empty, consistent state.
    #[test]
    fn remove_all_from_front() {
        let mut state = populate_state(5);
        for _ in 0..5 {
            state.remove_by_seq(1).expect("still messages left");
        }
        assert!(state.messages.is_empty());
        assert!(state.seq_to_id.is_empty());
        assert!(state.uid_to_id.is_empty());
    }

    /// Removing all messages one-by-one from the back should leave
    /// an empty, consistent state.
    #[test]
    fn remove_all_from_back() {
        let mut state = populate_state(5);
        for seq in (1..=5).rev() {
            state.remove_by_seq(seq).expect("still messages left");
        }
        assert!(state.messages.is_empty());
        assert!(state.seq_to_id.is_empty());
        assert!(state.uid_to_id.is_empty());
    }

    // ---------------------------------------------------------------
    //  Backfill range
    // ---------------------------------------------------------------

    #[test]
    fn next_backfill_range_returns_none_when_at_seq_1() {
        let mut state = SharedState::default();
        state.insert(make_message(1, 1));
        assert!(state.next_backfill_range(100).is_none());
    }

    #[test]
    fn next_backfill_range_returns_chunk_below_lowest() {
        let mut state = SharedState::default();
        state.insert(make_message(100, 50));
        let (start, end) = state.next_backfill_range(10).unwrap();
        assert_eq!(end, 49);
        assert_eq!(start, 40);
    }

    // ---------------------------------------------------------------
    //  Message ids
    // ---------------------------------------------------------------

    /// Gmail numbers each folder on its own, so one UID turns up in several
    /// folders as different messages.  An action committed in the Inbox and
    /// run after the user had opened All Mail used to land on whatever All
    /// Mail had under that UID.
    #[test]
    fn the_same_uid_in_different_folders_gets_different_ids() {
        let ids: std::collections::HashSet<MessageId> = MailboxKind::ALL
            .iter()
            .map(|kind| message_id(*kind, 7))
            .collect();
        assert_eq!(ids.len(), MailboxKind::ALL.len());
    }

    #[test]
    fn an_id_leads_back_to_its_folder_and_uid() {
        for mailbox in MailboxKind::ALL {
            for uid in [1, 7, u32::MAX] {
                assert_eq!(
                    message_location(message_id(mailbox, uid)),
                    Some((mailbox, uid))
                );
            }
        }
    }

    #[test]
    fn ids_stay_clear_of_the_placeholders() {
        // The UI numbers the rows it has no message for yet down from the top
        // of the range: `u64::MAX - seq`.
        let highest = MailboxKind::ALL
            .iter()
            .map(|kind| message_id(*kind, u32::MAX))
            .max()
            .unwrap();
        assert!(highest < u64::MAX - u64::from(u32::MAX));
        assert_eq!(message_location(u64::MAX - 1), None);
    }

    #[test]
    fn a_folder_of_the_users_own_gets_ids_of_its_own() {
        let receipts = MailboxKind::Folder(Folder::intern("Receipts", "Receipts"));
        let travel = MailboxKind::Folder(Folder::intern("Travel", "Travel"));

        assert_eq!(
            message_location(message_id(receipts, 7)),
            Some((receipts, 7))
        );
        assert_eq!(message_location(message_id(travel, 7)), Some((travel, 7)));
        assert!(
            MailboxKind::ALL
                .iter()
                .all(|known| message_id(*known, 7) != message_id(receipts, 7))
        );
    }

    // ---------------------------------------------------------------
    //  Listing folders
    // ---------------------------------------------------------------

    #[test]
    fn mailbox_names_are_decoded_from_modified_utf7() {
        assert_eq!(decode_mailbox_name("Receipts"), "Receipts");
        assert_eq!(
            decode_mailbox_name("[Gmail]/Entw&APw-rfe"),
            "[Gmail]/Entwürfe"
        );
        assert_eq!(decode_mailbox_name("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_mailbox_name("&ZeVnLIqe-"), "日本語");
        // Not modified UTF-7 after all: shown as it came.
        assert_eq!(decode_mailbox_name("Q&A"), "Q&A");
    }

    #[test]
    fn a_listed_folder_with_a_role_opens_as_that_role() {
        let labels = SpecialMailboxes::gmail();

        assert_eq!(
            folder_for_listing("INBOX", &[], &labels),
            Some(MailboxKind::Inbox)
        );
        assert_eq!(
            folder_for_listing(DEFAULT_TRASH_LABEL, &[NameAttribute::Trash], &labels),
            Some(MailboxKind::Trash)
        );
        assert_eq!(
            folder_for_listing("Entw&APw-rfe", &[], &labels),
            Some(MailboxKind::Folder(Folder::intern(
                "Entw&APw-rfe",
                "Entwürfe"
            )))
        );
    }

    #[test]
    fn a_folder_that_cannot_be_opened_is_not_listed() {
        let labels = SpecialMailboxes::gmail();

        assert_eq!(
            folder_for_listing("[Gmail]", &[NameAttribute::NoSelect], &labels),
            None
        );
        assert_eq!(
            folder_for_listing(
                "Gone",
                &[NameAttribute::Extension("\\NonExistent".into())],
                &labels
            ),
            None
        );
    }

    #[test]
    fn a_message_is_filed_without_losing_what_else_is_known_about_it() {
        let labels = SpecialMailboxes::gmail();
        let to = MailboxKind::Folder(Folder::intern("Bills \"old\"", "Bills \"old\""));
        for from in [
            MailboxKind::Inbox,
            MailboxKind::Trash,
            MailboxKind::Spam,
            MailboxKind::Folder(Folder::intern("Receipts", "Receipts")),
        ] {
            let steps = ActionCommand::for_action(
                ActionType::MoveToFolder { from, to },
                from,
                &labels,
                true,
            )
            .expect("the folders exist");
            assert!(
                matches!(&steps[..], [ActionCommand::Move(target)] if target == "Bills \"old\""),
                "{from}"
            );
        }
        for from in [
            MailboxKind::Archive,
            MailboxKind::Starred,
            MailboxKind::Sent,
        ] {
            let steps = ActionCommand::for_action(
                ActionType::MoveToFolder { from, to },
                from,
                &labels,
                true,
            )
            .expect("the folders exist");
            let [ActionCommand::Labels(add), ActionCommand::Labels(remove)] = &steps[..] else {
                panic!("{from}: two label changes");
            };
            assert_eq!(add, r#"+X-GM-LABELS ("Bills \"old\"")"#);
            assert_eq!(remove, r"-X-GM-LABELS (\Inbox)");
        }
    }

    /// The folders a message that is listed in `view` is in after `commands`.
    /// On Gmail, all but one of them are labels.
    fn run_on_folders(
        commands: &[ActionCommand],
        before: &[MailboxKind],
        view: MailboxKind,
        names: &SpecialMailboxes,
        gmail: bool,
    ) -> HashSet<String> {
        let name = |kind| names.name(kind).expect("the folder exists");
        // Those that are nowhere else, or cannot be.
        let archive = name(MailboxKind::Archive);
        let alone = [name(MailboxKind::Trash), name(MailboxKind::Spam)];
        let mut folders: HashSet<String> = before.iter().map(|kind| name(*kind)).collect();
        for command in commands {
            match command {
                ActionCommand::Move(target) => {
                    folders.remove(&name(view));
                    if !gmail || alone.contains(target) {
                        folders.clear();
                    }
                    folders.insert(target.clone());
                }
                ActionCommand::Labels(query) => {
                    assert!(gmail, "{query}");
                    let (change, label) = query.split_once("X-GM-LABELS (").expect("labels");
                    let label = label.trim_end_matches(')').trim_matches('"');
                    let label = label.replace("\\Inbox", "INBOX");
                    if change == "+" {
                        folders.insert(label);
                    } else {
                        folders.remove(&label);
                    }
                }
                ActionCommand::Flags(_) => {}
            }
        }
        if gmail && folders.len() > 1 {
            folders.remove(&archive);
        } else if folders.is_empty() {
            folders.insert(archive);
        }
        folders
    }

    #[test]
    fn gmail_archives_and_moves_like_any_account_with_labels() {
        let names = SpecialMailboxes::gmail();
        for mut case in filing_cases::with_labels() {
            // What has been sent stays in Sent, whatever is done to it.
            let is_away = matches!(case.after[..], [MailboxKind::Trash | MailboxKind::Spam]);
            if case.view == MailboxKind::Sent && !is_away {
                case.stays = true;
                case.after.push(MailboxKind::Sent);
                case.after.retain(|kind| *kind != MailboxKind::Archive);
            }
            // The archive is All Mail.
            let action = case.action();
            let view = match case.view {
                MailboxKind::AllMail => MailboxKind::Archive,
                other => other,
            };
            let commands =
                ActionCommand::for_action(action, view, &names, true).expect("the folders exist");
            let after = run_on_folders(&commands, &case.before, view, &names, true);
            let expected = case.after.iter().map(|kind| names.name(*kind).unwrap());
            assert_eq!(after, expected.collect(), "{case:?}");
            assert_eq!(!ActionCommand::is_moving(&commands), case.stays, "{case:?}");
        }
    }

    #[test]
    fn plain_imap_archives_and_moves_from_folder_to_folder() {
        let name = |name: &str| Some(name.to_string());
        let names = SpecialMailboxes {
            sent: name("Sent"),
            drafts: name("Drafts"),
            archive: name("Archive"),
            spam: name("Junk"),
            trash: name("Trash"),
            ..SpecialMailboxes::default()
        };
        for case in filing_cases::with_folders() {
            let commands = ActionCommand::for_action(case.action(), case.view, &names, false)
                .expect("the folders exist");
            let after = run_on_folders(&commands, &case.before, case.view, &names, false);
            let expected = case.after.iter().map(|kind| names.name(*kind).unwrap());
            assert_eq!(after, expected.collect(), "{case:?}");
            assert_eq!(!ActionCommand::is_moving(&commands), case.stays, "{case:?}");
        }
    }

    #[test]
    fn labels_are_named_like_their_folders() {
        let sent = [
            r"\Inbox",
            r"\\Important",
            "Entw&APw-rfe",
            r#"Bills \"old\""#,
        ];
        let attrs = [AttributeValue::GmailLabels(
            sent.into_iter().map(Cow::Borrowed).collect(),
        )];

        let labels = gmail_labels(&attrs).expect("labels");

        assert_eq!(
            labels,
            [r"\Inbox", r"\Important", "Entwürfe", r#"Bills "old""#]
        );
        assert!(has_important_label(&labels));
    }

    #[test]
    fn a_label_is_added_and_removed_where_the_message_is() {
        let server = FakeServer::start([5]);
        {
            let mut account = server.account();
            account.capabilities = "X-GM-EXT-1 IDLE";
            account.folders = "* LIST () \"/\" \"Entw&APw-rfe \\\"alt\\\"\"\r\n";
        }
        let backend = plain_account(&server, server.address());
        let (snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        server.wait_for_idle();
        assert!(backend.has_labels());
        let mut folders = backend.list_folders().expect("the folders").into_iter();
        let label = folders
            .find(|folder| folder.title() == "Entwürfe \"alt\"")
            .expect("the label");

        let id = snapshot.messages[0].id;
        apply(&backend, Action::new(ActionType::AddLabel(label), id)).expect("added");
        apply(&backend, Action::new(ActionType::RemoveLabel(label), id)).expect("removed");

        let account = server.account();
        let stored: Vec<_> = account
            .commands
            .iter()
            .filter(|command| command.starts_with("UID STORE"))
            .collect();
        assert_eq!(
            stored,
            [
                r#"UID STORE 5 +X-GM-LABELS ("Entw&APw-rfe \"alt\"")"#,
                r#"UID STORE 5 -X-GM-LABELS ("Entw&APw-rfe \"alt\"")"#,
            ]
        );
    }

    /// Archiving a labelled message is about the inbox alone, so the folder that
    /// is open still has it.
    #[test]
    fn archiving_on_gmail_leaves_the_label_that_is_open() {
        let server = FakeServer::start([5]);
        {
            let mut account = server.account();
            account.capabilities = "X-GM-EXT-1 MOVE IDLE";
            account.folders = "* LIST () \"/\" \"Work\"\r\n";
        }
        let backend = plain_account(&server, server.address());
        let work = filing_cases::work();
        let (snapshot, _events) = backend.load_mailbox(work).expect("the folder");
        server.wait_for_idle();
        let message = &snapshot.messages[0];

        assert!(backend.stays_listed(work, message, ActionType::Archive));
        let to_inbox = ActionType::moving(work, MailboxKind::Inbox, false);
        assert!(!backend.stays_listed(work, message, to_inbox));
        // It is another one in every folder.
        assert!(!backend.stays_listed(MailboxKind::Sent, message, ActionType::Archive));

        apply(&backend, Action::new(ActionType::Archive, message.id)).expect("archived");
        let account = server.account();
        let changes: Vec<_> = account
            .commands
            .iter()
            .filter(|it| it.starts_with("UID STORE") || it.starts_with("UID MOVE"))
            .collect();
        assert_eq!(changes, [r"UID STORE 5 -X-GM-LABELS (\Inbox)"]);
    }

    #[test]
    fn mailbox_names_are_encoded_the_way_they_are_decoded() {
        for (name, encoded) in [
            ("Receipts/2026", "Receipts/2026"),
            ("Entwürfe", "Entw&APw-rfe"),
            ("R&D", "R&-D"),
            ("Tom & 台北", "Tom &- &U,BTFw-"),
            ("🎉", "&2DzfiQ-"),
        ] {
            assert_eq!(encode_mailbox_name(name), encoded);
            assert_eq!(decode_mailbox_name(encoded), name);
        }
    }

    #[test]
    fn a_new_label_is_created_as_a_folder() {
        let server = FakeServer::start([5]);
        server.account().capabilities = "X-GM-EXT-1 IDLE";
        let backend = plain_account(&server, server.address());
        let _inbox = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        server.wait_for_idle();
        server.account().commands.clear();

        let label = backend.create_label("Entwürfe").expect("the label");

        assert_eq!(label.title(), "Entwürfe");
        assert!(backend.list_folders().unwrap().contains(&label));
        let commands = server.account().commands.clone();
        assert!(commands.contains(&r#"CREATE "Entw&APw-rfe""#.to_string()));
        assert!(!commands.iter().any(|command| command.starts_with("SELECT")));
    }

    #[test]
    fn without_gmail_there_are_no_labels() {
        let server = FakeServer::start([5]);
        server.account().folders = PLAIN_FOLDERS;
        let backend = plain_account(&server, server.address());
        let (snapshot, _events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        assert!(!backend.has_labels());

        let label = MailboxKind::Folder(Folder::intern("Receipts", "Receipts"));
        let action = Action::new(ActionType::AddLabel(label), snapshot.messages[0].id);
        let err = apply(&backend, action).expect_err("a refusal");
        assert!(err.contains("no labels"), "{err}");
        assert!(backend.create_label("Work").is_err());
    }

    /// Restoring is decided by the folder the message was listed in, which
    /// the id carries -- not by whichever folder is open when the action runs.
    #[test]
    fn a_restore_moves_out_of_trash_and_spam_and_relabels_elsewhere() {
        let labels = SpecialMailboxes::gmail();

        for folder in [MailboxKind::Trash, MailboxKind::Spam] {
            let steps =
                ActionCommand::for_action(ActionType::MoveToInboxUnread, folder, &labels, true)
                    .expect("the folders exist");
            assert!(
                matches!(
                    steps.as_slice(),
                    [
                        ActionCommand::Flags("-FLAGS.SILENT (\\Seen)"),
                        ActionCommand::Move(target),
                    ] if target == "INBOX"
                ),
                "out of {folder}: flag first, then move"
            );
        }

        for folder in [MailboxKind::Archive, MailboxKind::Starred] {
            let steps =
                ActionCommand::for_action(ActionType::MoveToInboxRead, folder, &labels, true)
                    .expect("the folders exist");
            assert!(
                matches!(
                    steps.as_slice(),
                    [
                        ActionCommand::Flags("+FLAGS.SILENT (\\Seen)"),
                        ActionCommand::Labels(query),
                    ] if query == "+X-GM-LABELS (\\Inbox)"
                ),
                "from {folder}: the Inbox label goes back on, nothing is expunged"
            );
        }

        // Marking unread is a flag and nothing more, wherever the message is.
        let steps =
            ActionCommand::for_action(ActionType::MarkAsUnread, MailboxKind::Sent, &labels, true)
                .expect("the folders exist");
        assert!(matches!(
            steps.as_slice(),
            [ActionCommand::Flags("-FLAGS.SILENT (\\Seen)")]
        ));
    }

    #[test]
    fn a_bare_uid_names_no_folder() {
        assert_eq!(message_location(7), None);
    }

    // ---------------------------------------------------------------
    //  EXISTS bookkeeping
    // ---------------------------------------------------------------

    // ---------------------------------------------------------------
    //  Connection loss
    // ---------------------------------------------------------------

    #[test]
    fn a_bye_is_recognised_through_the_context_chain() {
        // The read loops return `ConnectionLost` bare, but every caller adds
        // context on the way up, so the check has to walk the chain.
        let err = anyhow::Error::from(ConnectionLost)
            .context("reading Gmail label response")
            .context("fetching backfill range 100:200");

        assert!(is_connection_lost(&err));
    }

    #[test]
    fn a_socket_error_counts_as_connection_loss() {
        // What a mid-command hangup actually looks like: rustls reports the
        // missing close_notify as an io::Error.
        let io = std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "peer closed connection without sending TLS close_notify",
        );
        let err = anyhow::Error::from(io).context("reading FETCH response");

        assert!(is_connection_lost(&err));
    }

    #[test]
    fn an_ordinary_failure_is_not_connection_loss() {
        // A command the server rejected must not cost us the session.
        let err = anyhow!("missing UID in fetch response").context("fetching backfill range 1:100");

        assert!(!is_connection_lost(&err));
    }

    /// What a run of moves leaves parked: each one an EXPUNGE and the count
    /// that follows from it, with a newly arrived message at the end.
    #[test]
    fn the_last_parked_exists_is_the_one_that_counts() {
        let parked = vec![
            UnsolicitedResponse::Expunge(40),
            UnsolicitedResponse::Exists(99),
            UnsolicitedResponse::Expunge(12),
            UnsolicitedResponse::Exists(98),
            UnsolicitedResponse::Exists(99),
            UnsolicitedResponse::Expunge(3),
        ];
        assert_eq!(latest_exists(parked.into_iter()), Some(99));

        let shrinking = vec![
            UnsolicitedResponse::Exists(20298),
            UnsolicitedResponse::Exists(20297),
            UnsolicitedResponse::Exists(19665),
        ];
        assert_eq!(latest_exists(shrinking.into_iter()), Some(19665));

        assert_eq!(latest_exists(std::iter::empty()), None);
    }

    #[test]
    fn max_exists_keeps_the_higher_announcement() {
        assert_eq!(max_exists(None, None), None);
        assert_eq!(max_exists(Some(7), None), Some(7));
        assert_eq!(max_exists(None, Some(7)), Some(7));
        assert_eq!(max_exists(Some(4), Some(9)), Some(9));
        assert_eq!(max_exists(Some(9), Some(4)), Some(9));
    }

    // ---------------------------------------------------------------
    //  Timeouts
    // ---------------------------------------------------------------

    /// A connection that stays open with nobody answering at the other end:
    /// before the limit, the command waiting on it never came back.
    #[tokio::test(start_paused = true)]
    async fn a_command_that_gets_no_answer_times_out() {
        let started = tokio_time::Instant::now();

        let err = bounded(std::future::pending::<Result<()>>())
            .await
            .expect_err("nothing ever answers");

        assert!(started.elapsed() >= COMMAND_TIMEOUT);
        assert!(err.is::<TimedOut>());
        // So every path that already retires a dead session retires this one.
        assert!(is_connection_lost(
            &err.context("moving message 7 to Trash")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn an_answered_command_passes_through_untouched() {
        let value = bounded(async { Ok::<_, std::io::Error>(7) })
            .await
            .expect("an answer in time");
        assert_eq!(value, 7);

        let err = bounded(async { Err::<(), _>(anyhow!("NO [CANNOT] not now")) })
            .await
            .expect_err("the server said no");
        assert!(!is_connection_lost(&err), "a refusal is not a dead line");
    }

    /// Written against [`MIN_TRANSFER_RATE`] rather than a figure, so tuning
    /// the rate does not mean rewriting the test.
    #[test]
    fn a_large_transfer_gets_time_in_proportion() {
        // Less than a second's worth at the slowest rate adds nothing.
        assert_eq!(transfer_timeout(0), COMMAND_TIMEOUT);
        assert_eq!(transfer_timeout(MIN_TRANSFER_RATE - 1), COMMAND_TIMEOUT);
        assert_eq!(
            transfer_timeout(MIN_TRANSFER_RATE),
            COMMAND_TIMEOUT + Duration::from_secs(1)
        );

        // A second per MIN_TRANSFER_RATE bytes on top of the command limit...
        assert_eq!(
            transfer_timeout(100 * MIN_TRANSFER_RATE),
            COMMAND_TIMEOUT + Duration::from_secs(100)
        );

        // ...so a 25 MiB attachment crawling along at exactly the minimum
        // rate still makes it.
        let attachment = 25 * 1024 * 1024;
        let at_minimum_rate = Duration::from_secs_f64(attachment as f64 / MIN_TRANSFER_RATE as f64);
        assert!(transfer_timeout(attachment) >= at_minimum_rate);
    }

    #[test]
    fn only_a_lost_connection_retires_the_session() {
        let mut slot = Some("session");
        let _ = retire_if_lost(&mut slot, Err::<(), _>(anyhow!("NO [CANNOT] not now")));
        assert!(
            slot.is_some(),
            "a refused command leaves the session usable"
        );

        let _ = retire_if_lost(&mut slot, Ok(()));
        assert!(slot.is_some());

        let timed_out = anyhow::Error::from(TimedOut).context("selecting mailbox INBOX");
        assert!(retire_if_lost(&mut slot, Err::<(), _>(timed_out)).is_err());
        assert!(
            slot.is_none(),
            "a session that stopped answering is dropped"
        );
    }

    /// The IDLE task notices a stop only between commands, so one stuck on a
    /// silent connection used to hold up every action behind `pause_idle`.
    #[test]
    fn an_idle_task_that_will_not_stop_is_abandoned() {
        let backend = ImapBackend::gmail("user@example.com", "secret").expect("the backend");
        // Its own runtime, with time paused, so the limit passes at once.  Not
        // the backend's: that one must not be dropped from inside a runtime.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a test runtime");
        let held = Arc::new(());

        runtime.block_on(async {
            let in_task = Arc::clone(&held);
            let stuck = tokio::spawn(async move {
                let _held = in_task;
                std::future::pending::<()>().await;
            });
            *backend.inner.idle_handle.lock().await = Some(stuck);

            backend.inner.pause_idle().await.expect("pausing IDLE");

            assert!(backend.inner.idle_handle.lock().await.is_none());
            assert!(backend.inner.session.lock().await.is_none());
        });

        assert_eq!(Arc::strong_count(&held), 1, "the stuck task was dropped");
    }

    // ---------------------------------------------------------------
    //  build_message_from_attrs
    // ---------------------------------------------------------------

    /// Parse one untagged FETCH line the way the session loop sees it.
    fn fetch_line(line: &[u8]) -> (u32, Vec<AttributeValue<'_>>) {
        let (rest, response) = Response::parse(line).expect("the fixture has to parse");
        assert!(rest.is_empty(), "the whole line has to be consumed");
        match response {
            Response::Fetch(seq, attrs) => (seq, attrs),
            other => panic!("expected a FETCH response, got {other:?}"),
        }
    }

    /// A full FETCH response to [`FETCH_MESSAGE_QUERY`].  `date` goes into the
    /// ENVELOPE's date field verbatim, so a test can pass `NIL` to drop it.
    fn message_fetch_line(date: &str) -> Vec<u8> {
        format!(
            concat!(
                r#"* 3 FETCH (FLAGS (\Seen) INTERNALDATE "25-Feb-2026 06:52:06 +0100" "#,
                "RFC822.SIZE 4242 ENVELOPE ({date} \"Hello there\" ",
                "((\"Ada\" NIL \"ada\" \"example.com\")) NIL NIL ",
                "((\"Bob\" NIL \"bob\" \"example.org\")) NIL NIL NIL ",
                "\"<id@example.com>\") UID 77 ",
                "BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 12 1))",
                "\r\n"
            ),
            date = date
        )
        .into_bytes()
    }

    #[test]
    fn a_full_fetch_response_becomes_a_message() {
        let line = message_fetch_line("\"Wed, 25 Feb 2026 07:00:00 +0000\"");
        let (seq, attrs) = fetch_line(&line);

        let stored = build_message_from_attrs(MailboxKind::Archive, seq, &attrs)
            .expect("building the message")
            .expect("a full FETCH response is a message");

        assert_eq!(stored.uid, 77);
        assert_eq!(stored.seq, 3);
        assert_eq!(stored.message.uid, 77);
        assert_eq!(
            message_location(stored.message.id),
            Some((MailboxKind::Archive, 77))
        );
        assert_eq!(stored.message.subject, "Hello there");
        assert_eq!(stored.message.sender, "Ada <ada@example.com>");
        assert_eq!(stored.message.recipients, vec!["Bob <bob@example.org>"]);
        assert_eq!(stored.message.size, 4242);
        assert_eq!(stored.message.status, MessageStatus::Read);
        assert!(!stored.message.starred);
        assert!(!stored.message.has_attachments);
        // The envelope's own Date header wins over INTERNALDATE.
        assert_eq!(stored.message.sent.unix_timestamp(), 1_772_002_800);
    }

    /// A reply addresses whatever the list holds for the sender, so that has
    /// to read back as a mailbox -- name, quoting and all.
    #[test]
    fn listed_addresses_parse_back_as_mailboxes() {
        for (name, email) in [
            ("Ada", "ada@example.com"),
            ("Ada Lovelace", "ada@example.com"),
            ("Doe, John", "john@example.com"),
            ("Sam D. Chen", "sam@example.com"),
            ("Jürgen Müller", "j@example.de"),
            ("O'Brien", "ob@example.ie"),
            ("Say \"hi\"", "hi@example.com"),
        ] {
            let formatted = format_mailbox(name, email);
            let parsed: LettreMailbox = formatted
                .parse()
                .unwrap_or_else(|err| panic!("{formatted:?} does not parse: {err}"));
            assert_eq!(parsed.email.to_string(), email, "{formatted:?}");
            assert_eq!(parsed.name.as_deref(), Some(name), "{formatted:?}");
        }

        // Only a name that needs it is quoted; the list shows this text too.
        assert_eq!(
            format_mailbox("Ada Lovelace", "ada@example.com"),
            "Ada Lovelace <ada@example.com>"
        );
        assert_eq!(
            format_mailbox("Doe, John", "john@example.com"),
            "\"Doe, John\" <john@example.com>"
        );
    }

    #[test]
    fn an_address_without_a_name_is_listed_bare() {
        let line = b"* 3 FETCH (UID 9 ENVELOPE (NIL \"Hi\" ((NIL NIL \"ada\" \"example.com\")) NIL NIL ((NIL NIL \"bob\" \"example.org\")) NIL NIL NIL NIL))\r\n";
        let (seq, attrs) = fetch_line(line);

        let stored = build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
            .expect("building the message")
            .expect("a FETCH with UID and ENVELOPE is a message");

        assert_eq!(stored.message.sender, "ada@example.com");
        assert_eq!(stored.message.recipients, vec!["bob@example.org"]);
    }

    #[test]
    fn a_missing_envelope_date_falls_back_to_internaldate() {
        // INTERNALDATE is `25-Feb-2026 06:52:06 +0100`, which is not an RFC 2822
        // date: dashes join the day and month and there is no weekday.  Parsing
        // it with mailparse fails, which silently backdated every such message
        // to "now" instead.
        let line = message_fetch_line("NIL");
        let (seq, attrs) = fetch_line(&line);

        let stored = build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
            .expect("building the message")
            .expect("a full FETCH response is a message");

        assert_eq!(stored.message.sent.unix_timestamp(), 1_771_998_726);
    }

    #[test]
    fn parse_internal_date_reads_the_imap_format() {
        assert_eq!(
            parse_internal_date("25-Feb-2026 06:52:06 +0100").map(|d| d.unix_timestamp()),
            Some(1_771_998_726)
        );
        assert_eq!(parse_internal_date("Wed, 25 Feb 2026 06:52:06 +0100"), None);
        assert_eq!(parse_internal_date("nonsense"), None);
    }

    #[test]
    fn a_fetch_response_says_what_the_message_answers() {
        // Servers write the name of the section with and without quotes.
        for section in [
            "HEADER.FIELDS (REFERENCES LIST-ID)",
            "HEADER.FIELDS (\"REFERENCES\" \"LIST-ID\")",
        ] {
            let header = "List-ID: The developers\r\n <dev.example.org>\r\n\
                          References: <root@example.com>\r\n <a@example.com>\r\n\r\n";
            let line = format!(
                "* 3 FETCH (UID 9 ENVELOPE (NIL \"Re: Hi\" NIL NIL NIL NIL NIL NIL \
                 \"<a@example.com>\" \"<b@example.com>\") BODY[{section}] {{{}}}\r\n{header})\r\n",
                header.len()
            );
            let (seq, attrs) = fetch_line(line.as_bytes());
            let stored = build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
                .expect("building the message")
                .expect("a FETCH with UID and ENVELOPE is a message");
            assert_eq!(stored.message.thread.id.as_deref(), Some("b@example.com"));
            assert_eq!(
                stored.message.thread.ancestors,
                ["root@example.com", "a@example.com"]
            );
            assert_eq!(stored.message.list_id.as_deref(), Some("dev.example.org"));
        }

        // Without the header, In-Reply-To has to do.
        let line = b"* 3 FETCH (UID 9 ENVELOPE (NIL \"Re: Hi\" NIL NIL NIL NIL NIL NIL \"<a@example.com>\" \"<b@example.com>\") BODY[HEADER.FIELDS (REFERENCES LIST-ID)] {2}\r\n\r\n)\r\n";
        let (seq, attrs) = fetch_line(line);
        let stored = build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
            .expect("building the message")
            .expect("a FETCH with UID and ENVELOPE is a message");
        assert_eq!(stored.message.thread.ancestors, ["a@example.com"]);
        assert_eq!(stored.message.list_id, None);
    }

    #[test]
    fn an_unsolicited_flag_update_is_not_a_message() {
        // Gmail may announce a flag change at any point during a FETCH.  Such a
        // response carries neither UID nor ENVELOPE, and treating the missing
        // UID as an error used to abort the whole backfill batch.
        let line = b"* 5 FETCH (FLAGS (\\Seen))\r\n";
        let (seq, attrs) = fetch_line(line);

        assert!(
            build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
                .expect("a flag update is not an error")
                .is_none()
        );
    }

    #[test]
    fn a_fetch_response_without_an_envelope_is_not_a_message() {
        let line = b"* 5 FETCH (UID 77 FLAGS (\\Seen))\r\n";
        let (seq, attrs) = fetch_line(line);

        assert!(
            build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
                .expect("a flag update is not an error")
                .is_none()
        );
    }

    #[test]
    fn an_attachment_in_the_bodystructure_reaches_the_message() {
        let line = concat!(
            r#"* 3 FETCH (FLAGS () INTERNALDATE "25-Feb-2026 06:52:06 +0100" "#,
            "RFC822.SIZE 4242 ENVELOPE (NIL \"Hello there\" ",
            "((\"Ada\" NIL \"ada\" \"example.com\")) NIL NIL ",
            "((\"Bob\" NIL \"bob\" \"example.org\")) NIL NIL NIL ",
            "\"<id@example.com>\") UID 77 BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" ",
            "(\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 12 1)(\"APPLICATION\" \"PDF\" ",
            "(\"NAME\" \"report.pdf\") NIL NIL \"BASE64\" 5000) \"MIXED\"))",
            "\r\n"
        )
        .as_bytes();
        let (seq, attrs) = fetch_line(line);

        let stored = build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
            .expect("building the message")
            .expect("a full FETCH response is a message");

        assert!(stored.message.has_attachments);
        assert_eq!(stored.message.status, MessageStatus::New);
    }

    /// What Gmail sends for a message with `.mhtml` attachments: each one is
    /// described as a multipart with no parts, `("RELATED" (params) (disposition)
    /// NIL)`, which RFC 3501 does not allow.  `structure` picks whether the
    /// response carries the BODYSTRUCTURE at all.
    fn gmail_mhtml_fetch_line(structure: bool) -> Vec<u8> {
        let mut line = String::from(concat!(
            r#"* 18306 FETCH (UID 146127 RFC822.SIZE 12392598 "#,
            r#"INTERNALDATE "01-Oct-2026 08:26:27 +0000" FLAGS (\Answered \Seen) "#,
            r#"ENVELOPE ("Thu, 1 Oct 2026 10:18:12 +0200" "Design templates" "#,
            r#"(("Ada" NIL "ada" "example.com")) (("Ada" NIL "ada" "example.com")) "#,
            r#"(("Ada" NIL "ada" "example.com")) ((NIL NIL "bob" "example.org")) "#,
            r#"NIL NIL NIL "<id@example.com>")"#,
        ));
        if structure {
            line.push_str(concat!(
                r#" BODYSTRUCTURE ((("TEXT" "PLAIN" ("CHARSET" "utf-8") NIL NIL "#,
                r#""QUOTED-PRINTABLE" 1562 32 NIL NIL NIL)("TEXT" "HTML" ("CHARSET" "utf-8") "#,
                r#"NIL NIL "QUOTED-PRINTABLE" 10320 207 NIL NIL NIL) "ALTERNATIVE" "#,
                r#"("BOUNDARY" "a") NIL NIL)("RELATED" ("NAME" "Colours.mhtml") "#,
                r#"("ATTACHMENT" ("FILENAME" "Colours.mhtml")) NIL) "MIXED" "#,
                r#"("BOUNDARY" "b") NIL NIL)"#,
            ));
        }
        line.push_str(")\r\n");
        line.into_bytes()
    }

    /// The reason [`ImapInner::fetch_message_range`] has to step around such
    /// a message.  Should imap-proto learn to read it, this fails, and the
    /// detour can go.
    #[test]
    fn the_parser_rejects_gmails_partless_multipart() {
        let line = gmail_mhtml_fetch_line(true);
        // Rejected outright, not merely waiting for more input.
        let err = Response::parse(&line).expect_err("the parser accepted the line");
        assert!(!err.is_incomplete());
    }

    #[test]
    fn without_its_bodystructure_the_message_still_parses() {
        let line = gmail_mhtml_fetch_line(false);
        let (seq, attrs) = fetch_line(&line);

        let stored = build_message_from_attrs(MailboxKind::Inbox, seq, &attrs)
            .expect("building the message")
            .expect("a FETCH response without BODYSTRUCTURE is still a message");

        assert_eq!((stored.seq, stored.uid), (18306, 146127));
        assert_eq!(stored.message.subject, "Design templates");
        assert!(!stored.message.has_attachments);
    }

    /// The wording is async-imap's (`ImapStream::decode`); this checks the
    /// match against it, and that a failing connection does not look the same.
    #[test]
    fn a_parse_failure_is_told_apart_from_a_lost_connection() {
        let parse = anyhow::Error::new(std::io::Error::other(
            "Error(Error { input: [42], code: Tag }) during parsing of \"* 1 FETCH\"",
        ))
        .context("reading FETCH response");
        assert!(is_unparseable_response(&parse));

        let reset = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
            .context("reading FETCH response");
        assert!(!is_unparseable_response(&reset));
        assert!(!is_unparseable_response(&anyhow::Error::new(TimedOut)));
    }

    #[test]
    fn the_first_missing_message_is_the_one_after_the_last_that_arrived() {
        let collected = vec![
            make_message(1, 10),
            make_message(2, 11),
            make_message(3, 13),
        ];
        assert_eq!(first_missing_seq(&collected, 10, 15), Some(12));
        assert_eq!(first_missing_seq(&collected, 13, 13), None);
        assert_eq!(first_missing_seq(&[], 7, 9), Some(7));
    }
}
