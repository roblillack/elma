//! JMAP backend built on the `jmap-client` crate.
//!
//! This implementation mirrors the asynchronous behaviour of the Gmail backend
//! while talking to FastMail (or any JMAP-compliant provider).  Mailboxes and
//! messages are synchronised over the JMAP HTTP API and background updates are
//! processed on an internal Tokio runtime so the UI thread remains responsive.

use super::web::WebAddress;
use crate::{
    backend::{
        ActionStatus, BackendEvent, FAILURES_BEFORE_REPORT, FoundMessages, LeafPart, MAX_FOUND,
        MailBackend, MailboxSnapshot, OutgoingMessage, PartRole, compose_address, content_id,
        list_post_address,
        mime::{
            build_compose_message, build_message_content as build_raw_message_content, header_line,
            looks_protected, unfinished_header,
        },
        oauth::OAuthCredential,
        retry_backoff,
    },
    cache::{AccountCache, Cache, digest},
    clock,
    compose_body::Signature,
    model::{
        Action, ActionType, Folder, MailboxKind, Message, MessageAttachment, MessageContent,
        MessageContentPart, MessageId, MessageStatus, ThreadIds,
    },
    search_query::{self, Term},
};
use anyhow::{Context, Result, anyhow};
use futures::{FutureExt, StreamExt, stream::BoxStream};
use jmap_client::{
    DataType, Method, Set as JmapSet, URI,
    client::{Client, Credentials},
    core::{
        error::MethodErrorType,
        query::{Filter, QueryResponse},
        response::{EmailSetResponse, EmailSubmissionSetResponse, TaggedMethodResponse},
        session::{Capabilities, Session},
        set::SetObject,
    },
    email::{self, Email as JmapEmail, EmailBodyPart, Property as EmailProperty},
    identity::Property as IdentityProperty,
    mailbox::{Mailbox as JmapMailbox, Property as MailboxProperty, Role as MailboxRole},
};
use lettre::{Message as LettreEmail, message::Mailbox as LettreMailbox};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        mpsc,
    },
    time::{Duration, Instant},
};
use time::OffsetDateTime;
use tokio::{runtime::Runtime, sync::Mutex as AsyncMutex, task::JoinHandle};

const INITIAL_FETCH_LIMIT: usize = 128;
const BACKFILL_BATCH_SIZE: usize = 128;
/// How many ids to ask for at a time.  The server may well give less.
const ID_PAGE_SIZE: usize = 5000;
/// How many matches of a search are fetched ahead of the backfill.
const MAX_FETCHED_AHEAD: usize = 512;
/// The same as long as all of them are in the cache, and it takes no more than
/// their ids.
const CACHED_BATCH_SIZE: usize = 4096;
/// How many emails from the cache to hold against the server if none of them is
/// on the page that is loaded.
const SAMPLE_SIZE: usize = 32;
/// How much text to take of each part of a message at first.
///
/// This asks for attached text files along with the body, as the server only
/// tells which is which in the same answer.  The limit is for them; a body
/// that turns out to be longer is loaded again in full.
const MAX_BODY_VALUE_BYTES: usize = 512 * 1024;
/// What the cache has the source of a message under.
const SOURCE: &str = "source";
/// How often the server is asked for changes when it does not announce them.
const EVENT_IDLE_POLL: Duration = Duration::from_secs(45);
/// How long an event stream is listened to before a new one takes its place.
///
/// A connection that died without a word -- as the network went away, say --
/// looks just like one with nothing to tell.  So the mailbox is refreshed over
/// a fresh connection every now and then.
const EVENT_STREAM_LIFETIME: Duration = Duration::from_secs(300);
/// A stream that ends sooner than this was no use.
const EVENT_STREAM_SETTLED: Duration = Duration::from_secs(30);
/// How long to wait for more changes after the first: they come in groups.
const EVENT_GROUPING: Duration = Duration::from_millis(500);
/// The longest it takes until a server that would not open an event stream is
/// asked for one again.
const EVENT_STREAM_MAX_RETRY: Duration = Duration::from_secs(3600);
/// How long one JMAP request may take.
///
/// `jmap-client` builds a fresh HTTP client per call and applies a single
/// timeout to all of them, defaulting to ten seconds.  That is generous for a
/// method call and much too tight for a `Blob/download`: the same limit covers
/// reading the body, so a large attachment on a slow link never finished.  A
/// minute is long enough for the attachment and short enough that a request
/// which will never answer cannot hold the background poll for a stretch the
/// user would notice.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// What the copy in Sent carries once the message is on its way: read, and no
/// longer a draft.  The compose path imports the message with `$draft` set, and
/// delivery replaces the whole set with this one.
const SENT_KEYWORDS: [&str; 1] = ["$seen"];
/// What archiving takes a message out of: the inbox, and Trash or Spam for a
/// message that is being rescued from either.  See [`archived_membership`].
const ARCHIVE_FROM: [MailboxKind; 3] = [MailboxKind::Inbox, MailboxKind::Trash, MailboxKind::Spam];
/// What moving a message back to the inbox takes it out of.
const RESTORE_FROM: [MailboxKind; 3] =
    [MailboxKind::Trash, MailboxKind::Spam, MailboxKind::Archive];
/// How many times a move reads a message's mailboxes and tries to write them
/// back before giving up on a server that keeps reporting changes in between.
const MOVE_ATTEMPTS: u32 = 3;

/// Debug builds trace the JMAP conversation into `jmap-log-<stamp>-<pid>.log`,
/// the counterpart of the IMAP trace the Gmail backend writes.
///
/// jmap-client owns the HTTP layer and offers no hook to observe it, so the
/// trace is written around the calls rather than underneath them: a `C->S` line
/// with the JMAP method and its arguments, and an `S->C` line with what came
/// back.  The credentials ride in the `Authorization` header, which never
/// reaches the trace -- headers are not logged at all.  The two ways one could
/// still slip through are covered explicitly: URLs are stripped of any userinfo
/// they carry, and the account's secret is registered with the log, so a
/// payload that contains it comes out redacted whatever produced it.
#[cfg(debug_assertions)]
mod debug_logging {
    use super::JmapError;
    use crate::backend::debug_log::{DebugLog, LogKind, REDACTED};
    use std::{fmt::Display, sync::Arc};

    /// Scope for lines that belong to the account rather than to one request.
    const SESSION_SCOPE: &str = "req#000";

    fn logger() -> Option<Arc<DebugLog>> {
        DebugLog::global(LogKind::Jmap).ok()
    }

    /// Register the account's password or token so it can never reach the
    /// trace, whichever payload it might turn up in.
    pub fn register_secret(secret: &str) {
        if let Some(logger) = logger() {
            logger.register_secret(secret);
        }
    }

    /// Note something that is not tied to a single request.
    pub fn log_session(payload: impl Display) {
        if let Some(logger) = logger() {
            logger.log_event(SESSION_SCOPE, "INFO", &payload.to_string());
        }
    }

    /// Start tracing one JMAP method call.
    pub fn request(method: &str, arguments: impl Display) -> JmapRequest {
        let logger = logger();
        let scope = match &logger {
            Some(logger) => format!("req#{:03}", logger.allocate_connection_id()),
            None => SESSION_SCOPE.to_owned(),
        };
        if let Some(logger) = &logger {
            logger.log_event(&scope, "C->S", &format!("{method} {arguments}"));
        }
        JmapRequest {
            logger,
            scope,
            method: method.to_owned(),
        }
    }

    /// A JMAP method call in flight.
    pub struct JmapRequest {
        logger: Option<Arc<DebugLog>>,
        scope: String,
        method: String,
    }

    impl JmapRequest {
        /// Record what the server made of the request, handing `result` back
        /// for the call site's usual error handling -- with the error wrapped
        /// on the way past, so the cause `jmap-client` drops on the floor
        /// survives the trip.  See [`JmapError`].
        pub fn response<T>(
            &self,
            result: Result<T, jmap_client::Error>,
            summary: impl FnOnce(&T) -> String,
        ) -> Result<T, JmapError> {
            let result = result.map_err(JmapError::from);
            if let Some(logger) = &self.logger {
                let payload = match &result {
                    Ok(value) => format!("{} -> {}", self.method, summary(value)),
                    // Flattened: the log writes a line at a time, and the cause
                    // is the half that says what actually went wrong.
                    Err(err) => format!("{} -> ERROR: {}", self.method, err.one_line()),
                };
                logger.log_event(&self.scope, "S->C", &payload);
            }
            result
        }
    }

    /// Strip the credentials a URL may carry in its userinfo
    /// (`https://user:password@host/...`) before it reaches the trace.
    pub fn redact_url(url: &str) -> String {
        let Some((scheme, rest)) = url.split_once("://") else {
            return url.to_owned();
        };
        let (authority, path) = match rest.find('/') {
            Some(index) => rest.split_at(index),
            None => (rest, ""),
        };
        match authority.rsplit_once('@') {
            Some((_, host)) => format!("{scheme}://{REDACTED}@{host}{path}"),
            None => url.to_owned(),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn redact_url_drops_userinfo() {
            assert_eq!(
                redact_url("https://user:s3cret@api.example.com/jmap/session"),
                "https://***@api.example.com/jmap/session"
            );
        }

        #[test]
        fn redact_url_keeps_urls_without_credentials() {
            let url = "https://api.fastmail.com/jmap/session";
            assert_eq!(redact_url(url), url);
        }

        #[test]
        fn redact_url_handles_userinfo_without_a_path() {
            assert_eq!(
                redact_url("https://user:s3cret@api.example.com"),
                "https://***@api.example.com"
            );
        }

        #[test]
        fn redact_url_leaves_non_urls_alone() {
            assert_eq!(redact_url("api.example.com"), "api.example.com");
        }
    }
}

#[cfg(not(debug_assertions))]
mod debug_logging {
    use super::JmapError;
    use std::fmt::Display;

    pub struct JmapRequest;

    pub fn register_secret(_secret: &str) {}

    pub fn log_session(_payload: impl Display) {}

    pub fn request(_method: &str, _arguments: impl Display) -> JmapRequest {
        JmapRequest
    }

    impl JmapRequest {
        pub fn response<T>(
            &self,
            result: Result<T, jmap_client::Error>,
            _summary: impl FnOnce(&T) -> String,
        ) -> Result<T, JmapError> {
            result.map_err(JmapError::from)
        }
    }

    pub fn redact_url(url: &str) -> String {
        url.to_owned()
    }
}

/// Authentication parameters for connecting to a JMAP server.
#[derive(Clone)]
pub enum JmapAuth {
    Basic {
        username: String,
        password: String,
    },
    Bearer {
        token: String,
    },
    /// A sign-in held outside the configuration file, which hands out access
    /// tokens and renews them as they run out.
    OAuth(Arc<OAuthCredential>),
}

impl JmapAuth {
    /// The secret to send right now.
    ///
    /// This is where an OAuth account notices its access token has aged out and
    /// trades the refresh token for a new one, so every path that reaches the
    /// server goes through here rather than around it.  `refused` says the
    /// server turned the last one down, which renews an OAuth token whatever
    /// its expiry claims; a password or API token is what it is either way.
    async fn secret_now(&self, refused: bool) -> Result<String> {
        Ok(match self {
            JmapAuth::Basic { password, .. } => password.clone(),
            JmapAuth::Bearer { token } => token.clone(),
            JmapAuth::OAuth(credential) if refused => credential.renewed_access_token().await?,
            JmapAuth::OAuth(credential) => credential.access_token().await?,
        })
    }

    /// The header for `secret`, which must have come from [`Self::secret_now`].
    fn credentials_with(&self, secret: &str) -> Credentials {
        match self {
            JmapAuth::Basic { username, .. } => Credentials::basic(username, secret),
            JmapAuth::Bearer { .. } | JmapAuth::OAuth(_) => Credentials::bearer(secret),
        }
    }

    /// What was sent, for an error message the user can act on.
    fn credential_description(&self) -> String {
        match self {
            JmapAuth::Basic { username, .. } => format!("password for {username}"),
            JmapAuth::Bearer { .. } => "API token".to_string(),
            JmapAuth::OAuth(credential) => {
                format!("access token signed in for {}", credential.username())
            }
        }
    }

    /// The other credential, in case the server wanted that one.
    fn rejection_hint(&self) -> &'static str {
        match self {
            JmapAuth::Basic { .. } => {
                "if the server expects an API token instead, configure it as `token = \"...\"`"
            }
            JmapAuth::Bearer { .. } => {
                "if the server expects a password instead, configure it as `password = \"...\"`"
            }
            JmapAuth::OAuth(_) => {
                "the sign-in may have been revoked or had its access withdrawn -- \
                 sign in again with `elma --login`"
            }
        }
    }
}

/// Written out by hand rather than derived: the derived version would put the
/// password or token into whatever is being formatted.
impl std::fmt::Debug for JmapAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JmapAuth::Basic { username, .. } => write!(f, "Basic {{ username: {username:?} }}"),
            JmapAuth::Bearer { .. } => write!(f, "Bearer"),
            JmapAuth::OAuth(credential) => {
                write!(f, "OAuth {{ username: {:?} }}", credential.username())
            }
        }
    }
}

impl std::fmt::Display for JmapAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JmapAuth::Basic { username, .. } => write!(f, "Basic ({username})"),
            JmapAuth::Bearer { .. } => write!(f, "Bearer"),
            JmapAuth::OAuth(credential) => write!(f, "OAuth ({})", credential.username()),
        }
    }
}

/// A `jmap-client` error that keeps hold of the cause it hides.
///
/// `jmap_client::Error` implements `std::error::Error` with an empty body, so
/// its `source()` is always `None` and the reqwest error behind
/// `Error::Transport` gets no further than the one line reqwest prints for
/// itself: "error sending request for url (...)".  That line reads exactly the
/// same whether the request timed out, was refused, never resolved or lost its
/// TLS handshake, which left every transport failure looking identical in the
/// log and in front of the user.  Restating the source puts the rest of the
/// chain back, so `{err:?}` says which of them it was.
#[derive(Debug)]
pub struct JmapError(jmap_client::Error);

impl JmapError {
    /// The message and everything behind it on one line, for the debug log --
    /// which writes a line at a time and has no room for anyhow's layout.
    fn one_line(&self) -> String {
        let mut text = self.to_string();
        let mut cause = std::error::Error::source(self);
        while let Some(err) = cause {
            text.push_str(&format!(": {err}"));
            cause = std::error::Error::source(err);
        }
        text
    }
}

impl std::fmt::Display for JmapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for JmapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0 {
            // One link further down than one might expect: `jmap_client::Error`
            // quotes reqwest's message inside its own, so handing back the
            // reqwest error itself would only say the same thing twice.  What
            // it has to add starts at its cause.
            jmap_client::Error::Transport(err) => std::error::Error::source(err),
            _ => None,
        }
    }
}

impl From<jmap_client::Error> for JmapError {
    fn from(err: jmap_client::Error) -> Self {
        Self(err)
    }
}

/// Say why the session could not be built, in one line.
///
/// A credential the server turns down arrives as a bare `401 Unauthorized` that
/// names neither the account nor what was sent, and the mailbox loader shows an
/// error's message rather than walking its causes -- so which credential went
/// out, and which one to reach for instead, are folded into the message itself.
fn connect_error(err: JmapError, auth: &JmapAuth, base_url: &str) -> anyhow::Error {
    let url = debug_logging::redact_url(base_url);
    match http_status(&err) {
        Some(status @ (401 | 403)) => anyhow::Error::new(CredentialRefused(format!(
            "JMAP server at {url} rejected the {credential} (HTTP {status}); {hint}",
            credential = auth.credential_description(),
            hint = auth.rejection_hint(),
        ))),
        // Flattened rather than left for anyhow to lay out: the mailbox loader
        // shows an error's message and not its causes, so a reason that stayed
        // one link down would never be seen.
        _ => anyhow!("connecting to JMAP server at {url}: {}", err.one_line()),
    }
}

/// The account the session names as primary for mail.
///
/// A session names a primary account per capability, and they need not all be
/// the same: FastMail's lists a second account next to the mail one, and the
/// mail methods turn its ID down with `accountNotSupportedByMethod`.
fn mail_account(session: &Session) -> Option<&str> {
    session
        .primary_accounts()
        .find(|(capability, _)| capability.as_str() == URI::Mail.as_ref())
        .map(|(_, account)| account.as_str())
}

/// Point the client's requests at the mail account.
///
/// Left to itself, `jmap-client` uses whichever primary account its hash map
/// yields first -- and the map is seeded afresh in every process, so with more
/// than one account on offer, where the mail methods went changed from one
/// start to the next.  A session without a mail account keeps that default,
/// for want of anything better.
fn use_mail_account(client: &mut Client) {
    let session = client.session();
    match mail_account(&session) {
        Some(account) => {
            client.set_default_account_id(account);
        }
        None => debug_logging::log_session(format_args!(
            "the session names no primary account for mail; using {}",
            client.default_account_id()
        )),
    }
}

/// How an account files its messages, going by how many mailboxes a message can
/// be in at once (`maxMailboxesPerEmail` in RFC 8621).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filing {
    /// In one mailbox at a time, so archiving is moving it to the archive.
    Folders,
    /// In several.  A message can be archived without being in the archive,
    /// since it is enough for it not to be in the inbox.
    Labels,
    /// The server does not say.
    Unknown,
}

impl Filing {
    /// `limit` is what the server says, if it does: `Some(None)` is no limit.
    fn with_limit(limit: Option<Option<usize>>) -> Self {
        match limit {
            None => Self::Unknown,
            Some(Some(1)) => Self::Folders,
            Some(_) => Self::Labels,
        }
    }

    /// See [`MailBackend::archive_view`].
    fn archive_view(self) -> MailboxKind {
        match self {
            Self::Labels => MailboxKind::AllMail,
            Self::Folders | Self::Unknown => MailboxKind::Archive,
        }
    }
}

/// The `maxMailboxesPerEmail` of `account` in the source of a session object.
/// See [`Filing::with_limit`].
fn mailbox_limit(session: &serde_json::Value, account: &str) -> Option<Option<usize>> {
    let capabilities = &session["accounts"][account]["accountCapabilities"];
    match capabilities[URI::Mail.as_ref()].get("maxMailboxesPerEmail")? {
        serde_json::Value::Null => Some(None),
        limit => Some(Some(limit.as_u64()?.try_into().ok()?)),
    }
}

/// A session fetch the server refused, already worded for the user by
/// [`connect_error`].
///
/// A type of its own, with nothing behind it, so the refusal can still be told
/// apart from other failures once it has been folded into one line -- the
/// mailbox loader prints an error's causes, and the `jmap-client` error would
/// only repeat the status code there.
#[derive(Debug)]
struct CredentialRefused(String);

impl std::fmt::Display for CredentialRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CredentialRefused {}

/// Whether `err` is the server refusing the credential rather than anything
/// else that can go wrong on the way to it.
fn credential_was_refused(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.is::<CredentialRefused>()
            || cause
                .downcast_ref::<JmapError>()
                .is_some_and(|err| matches!(http_status(err), Some(401 | 403)))
    })
}

/// The HTTP status behind a `jmap-client` error, for the errors that carry one.
fn http_status(err: &JmapError) -> Option<u16> {
    match &err.0 {
        jmap_client::Error::Transport(err) => err.status().map(|status| status.as_u16()),
        jmap_client::Error::Problem(problem) => {
            problem.status().and_then(|status| status.try_into().ok())
        }
        // A refusal that is not `application/problem+json` -- which is what a
        // reverse proxy in front of the JMAP server tends to produce -- reaches
        // us as the status line on its own, `401 Unauthorized`.
        jmap_client::Error::Server(message) => message
            .split_whitespace()
            .next()
            .and_then(|code| code.parse().ok()),
        _ => None,
    }
}

/// What put an end to a [`wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waited {
    Through,
    Cancelled,
    /// The machine was on standby, and no connection can be expected to have
    /// survived that.
    Slept,
}

/// Wait for `delay`, giving up early if the loop has been cancelled, or if the
/// machine has been on standby.
///
/// Sliced rather than slept in one go so a cancellation is picked up within the
/// second: the backoff climbs into the minutes, and a task that only looked at
/// its flag on waking would keep the folder it was polling pinned for that long
/// after the user had left it.
///
/// Timers stand still during standby on most systems, but the time of day does
/// not.  A slice that took much too long by that was interrupted by it.
async fn wait(cancel: &AtomicBool, delay: Duration) -> Waited {
    const SLICE: Duration = Duration::from_secs(1);
    /// Anything shorter may as well be a busy machine.
    const STANDBY: Duration = Duration::from_secs(10);

    let mut remaining = delay;
    let mut before = clock::now_utc();
    while !remaining.is_zero() {
        if cancel.load(AtomicOrdering::SeqCst) {
            return Waited::Cancelled;
        }
        let slice = remaining.min(SLICE);
        tokio::time::sleep(slice).await;
        remaining -= slice;
        let now = clock::now_utc();
        if now - before > slice + STANDBY && !cancel.load(AtomicOrdering::SeqCst) {
            debug_logging::log_session("back from standby");
            return Waited::Slept;
        }
        before = now;
    }
    if cancel.load(AtomicOrdering::SeqCst) {
        Waited::Cancelled
    } else {
        Waited::Through
    }
}

/// Configuration required to bootstrap the JMAP backend.
#[derive(Clone, Debug)]
pub struct JmapConfig {
    pub base_url: String,
    pub auth: JmapAuth,
    pub trusted_hosts: Vec<String>,
    /// The address the account is configured with, which decides the
    /// identity mail goes out as.  See [`choose_identity`].
    pub username: String,
    /// Where messages and folders are in the account's web interface.
    pub web: WebInterface,
}

/// The addresses of a web interface, as far as they are known.
#[derive(Clone, Debug, Default)]
pub struct WebInterface {
    pub message: Option<WebAddress>,
    pub folder: Option<WebAddress>,
}

/// The event stream of a server that has one (RFC 8620, section 7.3).
#[derive(Default)]
struct EventStream {
    /// The announcements, and since when they are listened to.
    events: Option<(BoxStream<'static, StreamEvent>, Instant)>,
    /// How many times in a row there was no use in opening one.
    failures: u32,
    /// When to try again after that.
    retry_at: Option<Instant>,
}

/// What comes out of an event stream.
#[derive(Debug, PartialEq)]
enum StreamEvent {
    Changed,
    /// Anything else the server has to say to keep the connection alive.
    Nothing,
    /// The connection is gone.
    Lost,
}

impl EventStream {
    /// Do without one for a while, longer each time.
    fn put_off(&mut self) {
        self.events = None;
        self.failures += 1;
        let delay = EVENT_IDLE_POLL
            .saturating_mul(1 << self.failures.min(16))
            .min(EVENT_STREAM_MAX_RETRY);
        self.retry_at = Some(Instant::now() + delay);
    }

    /// Wait until something has changed, or the connection is gone.  Answers
    /// which of the two it is.
    async fn changed(events: &mut BoxStream<'static, StreamEvent>) -> bool {
        loop {
            match events.next().await {
                Some(StreamEvent::Changed) => break,
                Some(StreamEvent::Nothing) => {}
                Some(StreamEvent::Lost) | None => return false,
            }
        }
        tokio::time::sleep(EVENT_GROUPING).await;
        // One refresh covers all that has come in by now.
        while let Some(Some(StreamEvent::Changed | StreamEvent::Nothing)) =
            events.next().now_or_never()
        {}
        true
    }
}

/// Production backend that communicates with FastMail (or any other JMAP
/// provider) over HTTPS.
pub struct JmapBackend {
    runtime: Arc<Runtime>,
    config: JmapConfig,
    /// Connected session, built on first use rather than at construction.
    inner: Mutex<Option<Arc<JmapInner>>>,
    /// Set when the server refused the credential on the first connection, so
    /// the next attempt renews an OAuth token instead of presenting the same
    /// one again.  Once connected, [`JmapInner`] keeps track of this itself.
    refused_before_connecting: AtomicBool,
    cache: Option<Cache>,
}

impl JmapBackend {
    /// Create a new backend instance bound to `config`.
    ///
    /// Nothing is sent over the network here: fetching the JMAP session object,
    /// the mailbox list and the identity all wait until the first call that
    /// needs them.  Constructing an account is what the startup path does before
    /// it can draw anything, so it has to stay off the network -- see
    /// [`Self::inner`].
    pub fn new(config: JmapConfig) -> Result<Self> {
        let runtime =
            Arc::new(Runtime::new().context("failed to create Tokio runtime for JMAP backend")?);

        Ok(Self {
            runtime,
            config,
            inner: Mutex::new(None),
            refused_before_connecting: AtomicBool::new(false),
            cache: None,
        })
    }

    /// Keep what is loaded from the server in `cache`.
    pub fn with_cache(mut self, cache: &Cache) -> Self {
        self.cache = Some(cache.clone());
        self
    }

    /// The connected session, connecting on the first call.
    ///
    /// Every trait method goes through here, and all of them are called from
    /// worker threads, so blocking on the connection is expected.  The lock is
    /// held across the connect so that two threads racing to be first produce
    /// one session rather than two; the loser waits and gets the same one.
    ///
    /// A session that is already up is checked for a credential that has moved
    /// on -- an OAuth access token about to run out -- and reconnected in place
    /// if so.  See [`JmapInner::ensure_authorized`].
    fn inner(&self) -> Result<Arc<JmapInner>> {
        let mut guard = self.inner.lock().unwrap();

        if let Some(inner) = guard.as_ref() {
            let inner = Arc::clone(inner);
            drop(guard);
            inner.noting_refusal(self.runtime.block_on(inner.ensure_authorized()))?;
            return Ok(inner);
        }

        let refused = self.refused_before_connecting.load(AtomicOrdering::SeqCst);
        let secret = self
            .runtime
            .block_on(self.config.auth.secret_now(refused))?;
        debug_logging::register_secret(&secret);

        // No context is added here: everything [`JmapInner::initialize`] can
        // fail at already names the server, and a wrapper would only hide the
        // rejected-credential message the status line is meant to show.
        let result = self.runtime.block_on(JmapInner::initialize(
            Arc::clone(&self.runtime),
            self.config.clone(),
            secret,
            self.cache.as_ref(),
        ));
        self.refused_before_connecting.store(
            result.as_ref().is_err_and(credential_was_refused),
            AtomicOrdering::SeqCst,
        );
        let inner = result?;
        *guard = Some(Arc::clone(&inner));
        Ok(inner)
    }

    /// How the account files its messages, as far as that is known by now.
    fn filing(&self) -> Filing {
        let guard = self.inner.try_lock().ok();
        let inner = guard.as_ref().and_then(|guard| guard.as_ref());
        inner.map_or(Filing::Unknown, |inner| inner.filing)
    }
}

impl MailBackend for JmapBackend {
    /// The configured address, and once connected every identity's.  The lock
    /// is held for as long as a connection takes, so it is only tried: a reply
    /// opened mid-connect makes do with the configured address.
    fn own_addresses(&self) -> Vec<String> {
        let mut addresses = vec![self.config.username.clone()];
        if let Ok(guard) = self.inner.try_lock()
            && let Some(inner) = guard.as_ref()
        {
            for address in &inner.own_addresses {
                if !addresses
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(address))
                {
                    addresses.push(address.clone());
                }
            }
        }
        addresses
    }

    /// Known once connected, like the addresses.
    fn signature(&self) -> Option<Signature> {
        let guard = self.inner.try_lock().ok()?;
        guard.as_ref()?.identity.signature.clone()
    }

    /// The mailboxes the account had when it connected.
    ///
    /// The same list every mailbox is opened by, so whatever is picked from it
    /// is sure to open.
    fn list_folders(&self) -> Result<Vec<MailboxKind>> {
        let inner = self.inner()?;
        Ok(inner
            .runtime
            .block_on(async { inner.mailboxes.lock().await.folders() }))
    }

    fn load_mailbox(
        &self,
        mailbox: MailboxKind,
    ) -> Result<(MailboxSnapshot, mpsc::Receiver<BackendEvent>)> {
        let (sender, receiver) = mpsc::channel();
        let inner = self.inner()?;

        let snapshot = inner.runtime.block_on(async {
            inner.set_current_mailbox(mailbox);
            inner.stop_backfill().await;

            // The new channel only goes live once the previous mailbox's
            // backfill is gone.  Installing it earlier hands that backfill's
            // in-flight batch -- fetched before it was cancelled, and carrying
            // sequence numbers from the *old* mailbox -- to the folder we are
            // switching to.
            {
                let mut guard = inner.events.lock().unwrap();
                *guard = Some(sender);
            }

            let sync = inner
                .sync_mailbox(mailbox)
                .await
                .context("loading mailbox contents")?;
            inner
                .start_event_loop()
                .await
                .context("starting JMAP event loop")?;
            inner
                .start_backfill_if_needed(mailbox)
                .await
                .context("starting JMAP backfill")?;

            Ok::<_, anyhow::Error>(MailboxSnapshot {
                total: sync.total,
                messages: sync.messages,
            })
        });
        let snapshot = inner.noting_refusal(snapshot)?;

        Ok((snapshot, receiver))
    }

    fn load_message(&self, message_id: MessageId) -> Result<MessageContent> {
        let inner = self.inner()?;
        inner.noting_refusal(inner.runtime.block_on(inner.load_message(message_id)))
    }

    fn load_raw_message(&self, message_id: MessageId) -> Result<Vec<u8>> {
        let inner = self.inner()?;
        inner.noting_refusal(inner.runtime.block_on(async {
            let jmap_id = inner.lookup_message(message_id).await?;
            if let Some(source) = inner.cached_content(&jmap_id, SOURCE) {
                return Ok(source);
            }
            let email = inner.ids_of(message_id).await?;
            let blob_id = email
                .blob_id()
                .ok_or_else(|| anyhow!("the server does not offer the source of the message"))?;
            inner.download_for(&jmap_id, SOURCE, blob_id).await
        }))
    }

    fn load_thread(&self, message_id: MessageId) -> Result<Vec<Message>> {
        let inner = self.inner()?;
        inner.noting_refusal(inner.runtime.block_on(inner.load_thread(message_id)))
    }

    fn search(&self, mailbox: MailboxKind, query: &str) -> Result<Vec<MessageId>> {
        let inner = self.inner()?;
        inner.noting_refusal(inner.runtime.block_on(inner.search(mailbox, query)))
    }

    fn searches_everywhere(&self) -> bool {
        true
    }

    fn search_everywhere(&self, query: &str) -> Result<FoundMessages> {
        let inner = self.inner()?;
        inner.noting_refusal(inner.runtime.block_on(inner.search_everywhere(query)))
    }

    fn apply_actions(&self, actions: Vec<Action>) -> Result<mpsc::Receiver<ActionStatus>> {
        let (tx, rx) = mpsc::channel();
        let inner = self.inner()?;
        let runtime = Arc::clone(&inner.runtime);

        runtime.spawn(async move {
            let mut refresh_needed = false;
            for action in actions {
                let result = inner.process_action(action.clone()).await;
                let result = inner.noting_refusal(result);
                if result.is_ok() {
                    refresh_needed = true;
                }
                if tx
                    .send(ActionStatus {
                        action,
                        result: result.map_err(|err| format!("{err:#}")),
                    })
                    .is_err()
                {
                    break;
                }
            }

            // Logged and no more: every action reported its own outcome
            // through `ActionStatus` already, and the poll behind this one
            // picks up whatever the refresh missed.
            if refresh_needed
                && let Err(err) = inner.noting_refusal(inner.refresh_current_mailbox().await)
            {
                debug_logging::log_session(format_args!("refresh after actions failed: {err:?}"));
            }
        });

        Ok(rx)
    }

    fn send_message(&self, message: OutgoingMessage) -> Result<()> {
        let inner = self.inner()?;
        let result = inner
            .runtime
            .block_on(Arc::clone(&inner).send_message(message));
        inner.noting_refusal(result)
    }

    fn save_draft(&self, message: OutgoingMessage) -> Result<()> {
        let inner = self.inner()?;
        let result = inner
            .runtime
            .block_on(Arc::clone(&inner).save_draft(message));
        inner.noting_refusal(result)
    }

    /// Known once connected, like the addresses.
    fn has_labels(&self) -> bool {
        self.filing() != Filing::Folders
    }

    /// Nothing holds on to the lock of the mailboxes while it waits for the
    /// server.
    fn stays_listed(&self, mailbox: MailboxKind, message: &Message, action: ActionType) -> bool {
        let inner = self.inner.try_lock().ok().and_then(|guard| guard.clone());
        inner.is_some_and(|inner| {
            let mailboxes = inner.mailboxes.blocking_lock();
            mailboxes.stays_listed(mailbox, message, action, inner.filing)
        })
    }

    /// Known once connected, like the addresses.
    fn archive_view(&self) -> MailboxKind {
        self.filing().archive_view()
    }

    fn create_label(&self, name: &str) -> Result<MailboxKind> {
        let inner = self.inner()?;
        inner.noting_refusal(inner.runtime.block_on(inner.create_label(name)))
    }

    fn has_web_interface(&self) -> bool {
        self.config.web.message.is_some() || self.config.web.folder.is_some()
    }

    fn web_url(&self, mailbox: MailboxKind, message: Option<MessageId>) -> Result<Option<String>> {
        let web = &self.config.web;
        let Some(address) = message.map_or(&web.folder, |_| &web.message) else {
            return Ok(None);
        };
        let inner = self.inner()?;
        // All Mail is what the archive has become there, if it is anything.
        let mailbox = match mailbox {
            MailboxKind::AllMail => MailboxKind::Archive,
            other => other,
        };
        let result = inner.runtime.block_on(async {
            let folder_id = inner.mailbox_id(mailbox).await.ok();
            let folder = match &folder_id {
                Some(id) => inner.mailboxes.lock().await.path_of(id),
                None => None,
            };
            let mut values = vec![
                ("folder", folder.as_deref()),
                ("folder_id", folder_id.as_deref()),
            ];
            let Some(message) = message else {
                return Ok(address.fill(&values));
            };
            let email = inner.ids_of(message).await?;
            values.extend([
                ("email_id", email.id()),
                ("thread_id", email.thread_id()),
                (
                    "message_id",
                    email
                        .message_id()
                        .and_then(|ids| Some(ids.first()?.as_str())),
                ),
            ]);
            Ok(address.fill(&values))
        });
        inner.noting_refusal(result)
    }

    fn fetch_attachment_blob(&self, blob_id: &str) -> Result<Vec<u8>> {
        let inner = self.inner()?;
        // See `JmapInner::load_message`.
        let (jmap_id, blob_id) = blob_id
            .split_once('/')
            .ok_or_else(|| anyhow!("{blob_id} is not an attachment of any message"))?;
        let name = digest(blob_id);
        let download = inner.download_for(jmap_id, &name, blob_id);
        inner.noting_refusal(inner.runtime.block_on(download))
    }
}

struct JmapInner {
    runtime: Arc<Runtime>,
    /// What the session was set up with, kept for connecting again.
    config: JmapConfig,
    /// The connected client.  Swapped for a new one when the credential
    /// changes, which is why it is reached through [`Self::client`]; calls
    /// already in flight finish on the one they started with.
    client: Mutex<Arc<Client>>,
    /// The secret the current client's `Authorization` header was built from.
    /// An access token that has since been refreshed no longer matches, which
    /// is how [`Self::ensure_authorized`] knows to connect again.  Held across
    /// the check and the reconnect, so one caller renews and the rest wait for
    /// what it got -- a refresh token that rotates can only be spent once.
    authorized_with: AsyncMutex<String>,
    /// Set when the server turned the current client's credential down, so the
    /// next call connects again instead of retrying with something it has
    /// stopped accepting.
    rejected: AtomicBool,
    filing: Filing,
    mailboxes: AsyncMutex<MailboxCache>,
    state: AsyncMutex<JmapState>,
    identity: IdentityInfo,
    /// Every address the account may send as, aliases included.  See
    /// [`MailBackend::own_addresses`].
    own_addresses: Vec<String>,
    events: Mutex<Option<mpsc::Sender<BackendEvent>>>,
    // Read by `emit_event` on every emission, so this is a plain mutex: the
    // async one would force `emit_event` and its callers to become async.
    current_mailbox: Mutex<MailboxKind>,
    event_handle: AsyncMutex<Option<JoinHandle<()>>>,
    event_cancel: AsyncMutex<Option<Arc<AtomicBool>>>,
    backfill_handle: AsyncMutex<Option<JoinHandle<()>>>,
    backfill_cancel: AsyncMutex<Option<Arc<AtomicBool>>>,
    /// What is kept from one run to the next.  See [`Self::catch_up`] for how it
    /// is kept in step with the server.
    cache: Option<AccountCache>,
    /// Whether the cache was held against what the server has.
    is_cache_checked: AtomicBool,
    /// Held from asking for a part of the mailbox until it is on the list, so
    /// that a change the server reports meanwhile does not get lost.
    syncing: AsyncMutex<()>,
}

impl JmapInner {
    async fn initialize(
        runtime: Arc<Runtime>,
        config: JmapConfig,
        secret: String,
        cache: Option<&Cache>,
    ) -> Result<Arc<Self>> {
        let client = Arc::new(Self::connect(&config, &secret).await?);
        let cache = cache.map(|cache| {
            let identity = ["jmap", &config.base_url, client.default_account_id()];
            cache.account(&config.username, &identity)
        });

        let (mailboxes, filing) = tokio::join!(
            Self::load_mailboxes(&client),
            Self::load_filing(&client, &config)
        );
        let mailboxes = mailboxes?;
        let (identity, own_addresses) = Self::load_identity(&client, &config.username).await?;

        Ok(Arc::new(Self {
            runtime,
            config,
            client: Mutex::new(client),
            authorized_with: AsyncMutex::new(secret),
            rejected: AtomicBool::new(false),
            filing,
            mailboxes: AsyncMutex::new(mailboxes),
            state: AsyncMutex::new(JmapState::default()),
            identity,
            own_addresses,
            events: Mutex::new(None),
            current_mailbox: Mutex::new(MailboxKind::Inbox),
            event_handle: AsyncMutex::new(None),
            event_cancel: AsyncMutex::new(None),
            backfill_handle: AsyncMutex::new(None),
            backfill_cancel: AsyncMutex::new(None),
            cache,
            is_cache_checked: AtomicBool::new(false),
            syncing: AsyncMutex::new(()),
        }))
    }

    /// Fetch the session object with `secret` in the `Authorization` header.
    async fn connect(config: &JmapConfig, secret: &str) -> Result<Client> {
        let JmapConfig {
            base_url,
            auth,
            trusted_hosts,
            ..
        } = config;

        let mut builder = Client::new()
            .credentials(auth.credentials_with(secret))
            .timeout(REQUEST_TIMEOUT);
        if !trusted_hosts.is_empty() {
            builder = builder.follow_redirects(trusted_hosts.iter().cloned());
        }

        let trace = debug_logging::request(
            "Session/get",
            format_args!("url={} auth={auth}", debug_logging::redact_url(base_url)),
        );
        let connected = builder.connect(base_url).await.map(|mut client| {
            use_mail_account(&mut client);
            client
        });
        trace
            .response(connected, |client| {
                format!(
                    "account={} api={}",
                    client.default_account_id(),
                    debug_logging::redact_url(client.session().api_url())
                )
            })
            .map_err(|err| connect_error(err, auth, base_url))
    }

    /// How the account files its messages.  Not knowing is no reason to fail.
    async fn load_filing(client: &Client, config: &JmapConfig) -> Filing {
        let session = client.session();
        let account = session.account(client.default_account_id());
        let (limit, source) = match account.and_then(|it| it.capability(URI::Mail.as_ref())) {
            None => (None, "the session, which has none"),
            Some(Capabilities::Mail(mail)) => (Some(mail.max_mailboxes_per_email()), "the session"),
            Some(_) => match Self::load_mailbox_limit(client, config).await {
                Ok(limit) => (limit, "the source of the session"),
                Err(err) => {
                    debug_logging::log_session(format_args!(
                        "reading maxMailboxesPerEmail failed: {err:#}"
                    ));
                    (None, "nowhere")
                }
            },
        };
        let filing = Filing::with_limit(limit);
        debug_logging::log_session(format_args!(
            "maxMailboxesPerEmail={} from {source}: filing={filing:?}, the archive opens {}",
            match limit {
                None => "unknown".to_string(),
                Some(None) => "null".to_string(),
                Some(Some(limit)) => limit.to_string(),
            },
            filing.archive_view()
        ));
        filing
    }

    /// Read `maxMailboxesPerEmail` from the source of the session.
    ///
    /// `jmap-client` takes `maxMailboxDepth` to be a number.  RFC 8621 allows
    /// `null` as well, and with that, nothing is left of what the server says
    /// about mail.
    async fn load_mailbox_limit(
        client: &Client,
        config: &JmapConfig,
    ) -> Result<Option<Option<usize>>> {
        // The same that the client followed to the session.
        let trusted_hosts = config.trusted_hosts.clone();
        let redirects = reqwest::redirect::Policy::custom(move |attempt| {
            let host = attempt.url().host_str();
            let is_trusted = trusted_hosts.iter().any(|it| Some(it.as_str()) == host);
            if is_trusted && attempt.previous().len() <= 5 {
                attempt.follow()
            } else {
                attempt.error("redirected to an unknown host, or too often")
            }
        });
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(redirects)
            .default_headers(client.headers().clone())
            .build()?;
        let response = http.get(client.session_url()).send().await;
        let source = async { response?.error_for_status()?.bytes().await }
            .await
            .map_err(reqwest::Error::without_url)?;
        let source: serde_json::Value = serde_json::from_slice(&source)?;
        Ok(mailbox_limit(&source, client.default_account_id()))
    }

    /// The client to send the next request with.
    fn client(&self) -> Arc<Client> {
        Arc::clone(&self.client.lock().unwrap())
    }

    /// Make sure the client carries a credential the server will take.
    ///
    /// For an OAuth account this is where an access token about to run out is
    /// traded for a new one.  `jmap-client` fixes the `Authorization` header
    /// when it connects, so a new token means connecting again -- but only the
    /// client is replaced.  The message ids the UI holds, the mailbox cache, the
    /// event channel and the tasks feeding it all belong to the account rather
    /// than to the header, and carry on as they were: throwing them away with
    /// the old client would leave the UI holding ids nothing recognises, and
    /// nothing polling for new mail until the next mailbox switch.
    ///
    /// Called before every request the UI makes and before every background
    /// poll, so a token is renewed whichever of the two comes first.
    async fn ensure_authorized(&self) -> Result<()> {
        let mut authorized_with = self.authorized_with.lock().await;

        let rejected = self.rejected.load(AtomicOrdering::SeqCst);
        let secret = self.config.auth.secret_now(rejected).await?;
        debug_logging::register_secret(&secret);
        if *authorized_with == secret && !rejected {
            return Ok(());
        }

        debug_logging::log_session("credential changed, reconnecting the JMAP session");
        let client = Self::connect(&self.config, &secret).await?;
        *self.client.lock().unwrap() = Arc::new(client);
        *authorized_with = secret;
        self.rejected.store(false, AtomicOrdering::SeqCst);
        Ok(())
    }

    /// Hand `result` back, marking the client refused if the server turned its
    /// credential down.
    ///
    /// A refused credential will not start working on a retry with the same
    /// client, so the next call -- the user's or the poll loop's -- renews it
    /// and connects again first.  See [`Self::ensure_authorized`].
    fn noting_refusal<T>(&self, result: Result<T>) -> Result<T> {
        if let Err(err) = &result
            && credential_was_refused(err)
        {
            self.rejected.store(true, AtomicOrdering::SeqCst);
            debug_logging::log_session(
                "server refused the credential; renewing it on the next attempt",
            );
        }
        result
    }

    fn set_current_mailbox(&self, mailbox: MailboxKind) {
        let mut guard = self.current_mailbox.lock().unwrap();
        *guard = mailbox;
    }

    fn current_mailbox(&self) -> MailboxKind {
        *self.current_mailbox.lock().unwrap()
    }

    async fn sync_mailbox(&self, mailbox: MailboxKind) -> Result<MailboxSync> {
        let _syncing = self.syncing.lock().await;
        let page = self.fetch_mailbox(mailbox).await?;
        let mut changed = self.fetch_changed(mailbox, &page.emails).await?;
        let FetchedMailbox {
            total,
            emails,
            has_more,
            start_position,
            was_cached,
        } = page;

        let mut state = self.state.lock().await;
        let switching = state.current_mailbox != Some(mailbox);
        if switching {
            state.current_sequence.clear();
            state.highest_received_index = 0;
            state.was_cached = was_cached;
            state.current_mailbox = Some(mailbox);
        }
        let mailbox_cache = self.mailboxes.lock().await.clone();
        let mut added_ids = Vec::new();
        let mut updated_ids = Vec::new();

        // New to this listing, not merely new to the session: a message seen
        // in another folder earlier still has to be announced when it turns up
        // here, or it never reaches the list the user is looking at.
        let listed: HashSet<MessageId> = state.current_sequence.iter().copied().collect();
        let coverage = PageCoverage::of(&emails, start_position, has_more);
        let page_end = start_position + emails.len();
        let mut page = Vec::with_capacity(emails.len());
        let mut page_ids = Vec::with_capacity(emails.len());

        for (index, data) in emails.into_iter().enumerate() {
            let (message_id, uid) = state.ensure_ids(&data.jmap_id);
            let seq = total.saturating_sub(start_position + index).max(1) as u32;
            let message =
                build_message(message_id, uid, seq, &data, &mailbox_cache, Some(mailbox))?;

            if !listed.contains(&message_id) {
                added_ids.push(message_id);
            } else if let Some(previous) = state.messages.get(&message_id)
                && flags_changed(&previous.message, &message)
            {
                updated_ids.push(message_id);
            }

            page_ids.push(message_id);
            page.push((
                message_id,
                StoredMessage {
                    message,
                    jmap_id: data.jmap_id,
                    received_at: data.received_at,
                },
            ));
        }

        let mut removed = state.apply_page(page, &coverage, page_end);
        let is_gone = |email: &Option<FetchedEmail>| {
            !email
                .as_ref()
                .is_some_and(|email| email.is_listed_in(mailbox, &mailbox_cache))
        };
        let gone = changed
            .iter()
            .filter(|(_, email)| is_gone(email))
            .map(|(id, _)| *id)
            .collect();
        removed.extend(state.remove(&gone, page_end));
        for (index, message_id) in state.current_sequence.clone().into_iter().enumerate() {
            let Some(data) = changed.remove(&message_id).flatten() else {
                continue;
            };
            let (_, uid) = state.ensure_ids(&data.jmap_id);
            let seq = total.saturating_sub(index).max(1) as u32;
            let message =
                build_message(message_id, uid, seq, &data, &mailbox_cache, Some(mailbox))?;
            let stored = StoredMessage {
                message,
                jmap_id: data.jmap_id,
                received_at: data.received_at,
            };
            if let Some(previous) = state.messages.get(&message_id)
                && flags_changed(&previous.message, &stored.message)
            {
                updated_ids.push(message_id);
            }
            state.messages.insert(message_id, stored);
        }
        // All of them are on the list as they are now.
        state.changed.clear();
        let more_available = has_more && state.highest_received_index < total;
        state.set_more_available(more_available);

        let mut new_messages = Vec::with_capacity(page_ids.len());
        for id in &page_ids {
            if let Some(stored) = state.messages.get(id) {
                new_messages.push(stored.message.clone());
            }
        }
        let mut added = Vec::with_capacity(added_ids.len());
        for id in added_ids {
            if let Some(stored) = state.messages.get(&id) {
                added.push(stored.message.clone());
            }
        }
        let mut updated = Vec::with_capacity(updated_ids.len());
        for id in updated_ids {
            if let Some(stored) = state.messages.get(&id) {
                updated.push(stored.message.clone());
            }
        }

        new_messages.sort_by_key(|msg| msg.seq);
        added.sort_by_key(|msg| msg.seq);
        updated.sort_by_key(|msg| msg.seq);

        drop(state);

        self.update_mailbox_total(mailbox, total).await;
        self.tell_cache_trouble();

        Ok(MailboxSync {
            total,
            messages: new_messages,
            added,
            updated,
            removed,
        })
    }

    async fn refresh_current_mailbox(self: &Arc<Self>) -> Result<()> {
        let mailbox = self.current_mailbox();
        self.stop_backfill().await;
        let sync = self.sync_mailbox(mailbox).await?;
        self.emit_diff(mailbox, sync);
        self.start_backfill_if_needed(mailbox).await?;
        Ok(())
    }

    async fn load_message(&self, message_id: MessageId) -> Result<MessageContent> {
        let jmap_id = {
            let state = self.state.lock().await;
            state
                .jmap_to_id
                .iter()
                .find_map(|(jid, id)| (*id == message_id).then_some(jid.clone()))
                .ok_or_else(|| anyhow!("message {message_id} not found in cache"))?
        };

        let mut loaded = self
            .fetch_body(&jmap_id, Some(MAX_BODY_VALUE_BYTES))
            .await?;
        let calendar = calendar_part(&loaded.email);
        if is_cut_off(&loaded.email) {
            loaded = self.fetch_body(&jmap_id, None).await?;
        }
        let LoadedEmail { email, headers } = loaded;

        // The server takes signed and encrypted mail apart like any other,
        // which loses what OpenPGP needs: the exact bytes a signature covers,
        // and the ciphertext as a whole.  Those are read from the raw message.
        //
        // So is a body the server cuts off all by itself.
        if (is_protected(&email) || is_cut_off(&email))
            && let Some(blob_id) = email.blob_id()
        {
            let raw = self.download_for(&jmap_id, SOURCE, blob_id).await?;
            let parsed = mailparse::parse_mail(&raw).context("parsing the raw message")?;
            return build_raw_message_content(&parsed);
        }

        let mut content = build_message_content(&email)?;
        // Added here if the body has none: the server counts it among the
        // attachments, whose content is not otherwise loaded.
        if content.calendar().is_none() {
            content.parts.extend(calendar);
        }
        content.headers = headers.iter().filter_map(RawHeader::decode).collect();
        // The cache keeps an attachment with its message, so the id has to tell
        // which one that is.  No id contains a slash (RFC 8620, section 1.2).
        for attachment in &mut content.attachments {
            if let Some(blob_id) = &mut attachment.blob_id {
                *blob_id = format!("{jmap_id}/{blob_id}");
            }
        }
        Ok(content)
    }

    /// What the cache has of the email `jmap_id` under `name`.
    ///
    /// Nothing in there ever changes with JMAP, and being on the list means that
    /// the email is still there.
    fn cached_content(&self, jmap_id: &str, name: &str) -> Option<Vec<u8>> {
        self.cache.as_ref()?.content(&[&digest(jmap_id), name])
    }

    fn cache_content(&self, jmap_id: &str, name: &str, content: &[u8]) {
        if let Some(cache) = &self.cache
            && !content.is_empty()
        {
            cache.add_content(&[&digest(jmap_id), name], content);
            self.tell_cache_trouble();
        }
    }

    /// The blob `blob_id` of the email `jmap_id`, which the cache has under
    /// `name`.
    async fn download_for(&self, jmap_id: &str, name: &str, blob_id: &str) -> Result<Vec<u8>> {
        if let Some(blob) = self.cached_content(jmap_id, name) {
            return Ok(blob);
        }
        let blob = self.download(blob_id).await?;
        self.cache_content(jmap_id, name, &blob);
        Ok(blob)
    }

    /// Let the user know if the cache is not in use.
    fn tell_cache_trouble(&self) {
        if let Some(trouble) = self.cache.as_ref().and_then(AccountCache::take_trouble) {
            self.emit_status(BackendEvent::CacheTrouble(trouble));
        }
    }

    async fn download(&self, blob_id: &str) -> Result<Vec<u8>> {
        let trace = debug_logging::request("Blob/download", format_args!("blobId={blob_id}"));
        trace
            .response(self.client().download(blob_id).await, |blob| {
                format!("bytes={}", blob.len())
            })
            .with_context(|| format!("downloading JMAP blob {blob_id}"))
    }

    /// See [`MailBackend::load_thread`].
    async fn load_thread(&self, message_id: MessageId) -> Result<Vec<Message>> {
        let jmap_id = self.lookup_message(message_id).await?;

        // Each call picks up the ids that the one before it came up with, so
        // that all of it takes a single round trip.
        let client = self.client();
        let mut request = client.build();
        let thread_id = request
            .get_email()
            .ids([jmap_id.as_str()])
            .properties([EmailProperty::ThreadId])
            .result_reference(EmailProperty::ThreadId);
        request.get_thread().ids_ref(thread_id);
        let email_ids = request.last_result_reference("/list/*/emailIds");
        request
            .get_email()
            .ids_ref(email_ids)
            .properties(listed_properties());

        let trace = debug_logging::request(
            "Email/get",
            format_args!("thread of id={jmap_id} properties=envelope"),
        );
        let (emails, left) = trace
            .response(
                request
                    .send()
                    .await
                    .and_then(|response| emails_of_thread(response.unwrap_method_responses())),
                |(emails, left)| format!("emails={} left={}", emails.len(), left.len()),
            )
            .context("fetching the thread")?;
        let mut emails: Vec<_> = emails
            .into_iter()
            .filter_map(FetchedEmail::from_email)
            .collect();
        for ids in left.chunks(self.batch_size()) {
            let mut fetched = self.fetch_emails(ids).await?;
            emails.extend(ids.iter().filter_map(|id| fetched.remove(id)));
        }

        let mailbox = self.current_mailbox();
        let mailboxes = self.mailboxes.lock().await.clone();
        let hidden = mailboxes.ids_for_kinds(&[MailboxKind::Trash, MailboxKind::Spam]);
        let mut state = self.state.lock().await;
        let mut messages = Vec::new();
        for data in emails {
            if data.mailbox_ids.iter().any(|id| hidden.contains(id)) {
                continue;
            }
            let (id, uid) = state.ensure_ids(&data.jmap_id);
            let message = build_message(id, uid, 0, &data, &mailboxes, Some(mailbox))?;
            if message.draft {
                continue;
            }
            messages.push(message.clone());
            // For what is done to it later.  What the listing knows of a
            // message stays, as that is what changes are compared to.
            state.messages.entry(id).or_insert(StoredMessage {
                message,
                jmap_id: data.jmap_id,
                received_at: data.received_at,
            });
        }
        Ok(messages)
    }

    /// See [`MailBackend::search`].
    async fn search(&self, mailbox: MailboxKind, query: &str) -> Result<Vec<MessageId>> {
        let mut conditions = search_conditions(query);
        if let Some(folder) = self.mailboxes.lock().await.filter_for(mailbox)? {
            conditions.insert(0, folder);
        }
        let filter = Filter::and(conditions);
        let mut found = Vec::new();
        loop {
            let mut page = self
                .query_emails(Some(filter.clone()), found.len(), ID_PAGE_SIZE)
                .await
                .with_context(|| format!("searching {mailbox}"))?;
            let ids = page.take_ids();
            let is_last = ids.is_empty();
            found.extend(ids);
            if is_last || page.total().is_some_and(|total| found.len() >= total) {
                break;
            }
        }

        // Without this, they turn up later.
        if let Err(err) = self.load_ahead(mailbox, &found).await {
            debug_logging::log_session(format_args!("loading matches failed: {err:?}"));
        }
        let mut state = self.state.lock().await;
        Ok(found.iter().map(|id| state.ensure_ids(id).0).collect())
    }

    /// See [`MailBackend::search_everywhere`].
    async fn search_everywhere(&self, query: &str) -> Result<FoundMessages> {
        let mailboxes = self.mailboxes.lock().await.clone();
        let mut conditions = search_conditions(query);
        conditions.extend(mailboxes.filter_for(MailboxKind::AllMail)?);
        let filter = Filter::and(conditions);
        let mut ids: Vec<String> = Vec::new();
        let mut total = 0;
        while ids.len() < MAX_FOUND {
            let mut page = self
                .query_emails(Some(filter.clone()), ids.len(), MAX_FOUND - ids.len())
                .await
                .context("searching all folders")?;
            let found = page.take_ids();
            let is_last = found.is_empty();
            ids.extend(found);
            total = page.total().unwrap_or(ids.len());
            if is_last || ids.len() >= total {
                break;
            }
        }

        let open = self.current_mailbox();
        let mut messages = Vec::new();
        for ids in ids.chunks(self.batch_size()) {
            let mut emails = self.fetch_emails(ids).await?;
            let mut state = self.state.lock().await;
            for data in ids.iter().filter_map(|id| emails.remove(id)) {
                let (id, uid) = state.ensure_ids(&data.jmap_id);
                let message = build_message(id, uid, 0, &data, &mailboxes, None)?;
                messages.push((message, mailboxes.main_folder(&data.mailbox_ids)));
                // For what is done to it later, just like the rest of a thread.
                let message = build_message(id, uid, 0, &data, &mailboxes, Some(open))?;
                state.messages.entry(id).or_insert(StoredMessage {
                    message,
                    jmap_id: data.jmap_id,
                    received_at: data.received_at,
                });
            }
        }
        messages.reverse();
        Ok(FoundMessages {
            total: total.max(messages.len()),
            messages,
        })
    }

    /// List those of `found`, latest first, that the backfill has yet to get to.
    async fn load_ahead(&self, mailbox: MailboxKind, found: &[String]) -> Result<()> {
        let (mut missing, mut position) = {
            let state = self.state.lock().await;
            if state.current_mailbox != Some(mailbox) {
                return Ok(());
            }
            let listed: HashSet<MessageId> = state.current_sequence.iter().copied().collect();
            let is_listed = |id: &String| {
                let id = state.jmap_to_id.get(id);
                id.is_some_and(|id| listed.contains(id))
            };
            let missing = found.iter().filter(|id| !is_listed(id)).cloned();
            (
                missing.take(MAX_FETCHED_AHEAD).collect::<HashSet<_>>(),
                state.next_cursor_index(),
            )
        };

        // Where they are in the mailbox, which is where they go in the list.
        // The answer to the search does not tell.
        let filter = self.mailboxes.lock().await.filter_for(mailbox)?;
        let mut places = Vec::new();
        while !missing.is_empty() {
            let page = self
                .query_emails(filter.clone().map(Filter::from), position, ID_PAGE_SIZE)
                .await?;
            let ids = page.ids();
            if ids.is_empty() {
                break;
            }
            let total = page.total().unwrap_or(position + ids.len());
            for (offset, id) in ids.iter().enumerate() {
                if missing.remove(id) {
                    let seq = total.saturating_sub(position + offset).max(1) as u32;
                    places.push((id.clone(), seq));
                }
            }
            position += ids.len();
        }

        let mailboxes = self.mailboxes.lock().await.clone();
        for places in places.chunks(self.batch_size()) {
            let ids: Vec<&str> = places.iter().map(|(id, _)| id.as_str()).collect();
            let mut emails = self.fetch_emails(&ids).await?;

            let mut state = self.state.lock().await;
            if state.current_mailbox != Some(mailbox) {
                return Ok(());
            }
            let mut entries = Vec::new();
            for (id, seq) in places {
                let Some(data) = emails.remove(id) else {
                    continue;
                };
                let (message_id, uid) = state.ensure_ids(id);
                if state.current_sequence.contains(&message_id) {
                    continue;
                }
                let message =
                    build_message(message_id, uid, *seq, &data, &mailboxes, Some(mailbox))?;
                let stored = StoredMessage {
                    message,
                    jmap_id: data.jmap_id,
                    received_at: data.received_at,
                };
                entries.push((message_id, stored));
            }
            for message in state.append_backfill(entries) {
                self.emit_event(mailbox, BackendEvent::NewMessage(message));
            }
        }
        Ok(())
    }

    /// Everything [`build_message_content`] needs: with `limit`, up to that
    /// many bytes of every text in the message, without one, all of its body.
    async fn fetch_body(&self, jmap_id: &str, limit: Option<usize>) -> Result<LoadedEmail> {
        let properties = [
            EmailProperty::Id,
            EmailProperty::BlobId,
            EmailProperty::BodyStructure,
            EmailProperty::BodyValues,
            EmailProperty::TextBody,
            EmailProperty::HtmlBody,
            EmailProperty::Attachments,
            EmailProperty::HasAttachment,
            EmailProperty::To,
            EmailProperty::Cc,
            EmailProperty::Bcc,
            EmailProperty::From,
            EmailProperty::ReplyTo,
            EmailProperty::MessageId,
            EmailProperty::InReplyTo,
            EmailProperty::References,
            EmailProperty::Header(email::Header::as_text("X-Mailer", false)),
            EmailProperty::Header(mail_followup_to_header()),
            EmailProperty::Header(list_post_header()),
            EmailProperty::Header(unfinished("To")),
            EmailProperty::Header(unfinished("Cc")),
            EmailProperty::Header(unfinished("Bcc")),
            EmailProperty::Other("headers".to_string()),
        ];
        // An answer to another question is of no use, so the question is what it
        // is kept under.
        let asked: Vec<String> = properties.iter().map(ToString::to_string).collect();
        let name = digest(&format!("{} {limit:?}", asked.join(" ")));
        if let Some(cached) = self.cached_content(jmap_id, &name)
            && let Ok(email) = serde_json::from_slice(&cached)
        {
            return Ok(email);
        }

        let client = self.client();
        let mut request = client.build();
        let get = request.get_email();
        get.ids([jmap_id]);
        get.properties(properties);
        {
            let args = get.arguments();
            match limit {
                Some(limit) => args.fetch_all_body_values(true).max_body_value_bytes(limit),
                None => args
                    .fetch_text_body_values(true)
                    .fetch_html_body_values(true),
            };
        }

        let trace = debug_logging::request(
            "Email/get",
            format_args!("id={jmap_id} properties=body maxBodyValueBytes={limit:?}"),
        );
        let response: LoadedEmails = trace
            .response(request.send_single().await, |response: &LoadedEmails| {
                format!("emails={}", response.list.len())
            })
            .context("fetching message body")?;

        let body = response
            .list
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("message body not returned by server"))?;
        let raw = serde_json::to_vec(&body)?;
        let email = LoadedEmail::try_from(body).context("reading the message body")?;
        self.cache_content(jmap_id, &name, &raw);
        Ok(email)
    }

    async fn process_action(self: &Arc<Self>, action: Action) -> Result<()> {
        match action.action_type {
            ActionType::Delete => {
                self.move_exclusively(action.message_id, MailboxKind::Trash)
                    .await
            }
            ActionType::MoveToInboxUnread => {
                self.refile(&action).await?;
                self.set_keyword(action.message_id, "$seen", false).await
            }
            ActionType::MoveToInboxRead => {
                self.refile(&action).await?;
                self.set_keyword(action.message_id, "$seen", true).await
            }
            ActionType::MarkAsRead => self.set_keyword(action.message_id, "$seen", true).await,
            ActionType::MarkAsUnread => self.set_keyword(action.message_id, "$seen", false).await,
            ActionType::MarkAsStarred => {
                self.set_keyword(action.message_id, "$flagged", true).await
            }
            ActionType::MarkAsUnstarred => {
                self.set_keyword(action.message_id, "$flagged", false).await
            }
            ActionType::MarkAsAnswered => {
                self.set_keyword(action.message_id, "$answered", true).await
            }
            ActionType::MarkAsForwarded => {
                self.set_keyword(action.message_id, "$forwarded", true)
                    .await
            }
            ActionType::MarkAsImportant => {
                self.set_keyword(action.message_id, "$important", true)
                    .await
            }
            ActionType::MarkAsUnimportant => {
                self.set_keyword(action.message_id, "$important", false)
                    .await
            }
            ActionType::MoveToSpam => {
                self.move_exclusively(action.message_id, MailboxKind::Spam)
                    .await
            }
            ActionType::Archive
            | ActionType::MoveToFolder { .. }
            | ActionType::AddLabel(_)
            | ActionType::RemoveLabel(_) => self.refile(&action).await,
        }
    }

    async fn send_message(self: Arc<Self>, outgoing: OutgoingMessage) -> Result<()> {
        let email = self
            .build_compose_email(outgoing, false)
            .context("building outgoing message")?;
        let raw = email.formatted();
        // Named explicitly: left to itself, the server takes the recipients
        // from the headers, and `Bcc` is not among them any more.
        let (mail_from, rcpt_to) = envelope_addresses(&email)?;

        let drafts_id = self
            .mailboxes
            .lock()
            .await
            .id_for_kind(MailboxKind::Drafts)
            .cloned();
        let sent_id = self
            .mailboxes
            .lock()
            .await
            .id_for_kind(MailboxKind::Sent)
            .cloned();

        let trace = debug_logging::request(
            "Email/import",
            format_args!(
                "bytes={} mailboxIds={drafts_id:?} keywords=[$draft]",
                raw.len()
            ),
        );
        let created = trace
            .response(
                self.client()
                    .email_import(raw, drafts_id, Some(["$draft"]), None)
                    .await,
                |email| format!("id={:?}", email.id()),
            )
            .context("importing message for submission")?;
        let draft_id = created
            .id()
            .map(|id| id.to_string())
            .ok_or_else(|| anyhow!("email import did not return an identifier"))?;

        let Err(error) = self
            .submit(&draft_id, mail_from, rcpt_to, sent_id.as_deref())
            .await
        else {
            return Ok(());
        };

        // Compose stays open for another attempt, which imports the message
        // again: this copy would only pile up in Drafts.
        match self.discard_unsent(&draft_id).await {
            Ok(true) => Err(error),
            Ok(false) => {
                debug_logging::log_session(format_args!(
                    "EmailSubmission/set id={draft_id} -> sent, despite: {error:#}"
                ));
                Ok(())
            }
            Err(err) => {
                debug_logging::log_session(format_args!(
                    "Email/set destroy id={draft_id} -> ERROR: {err:#}"
                ));
                Err(error)
            }
        }
    }

    /// Remove the imported message `email_id` after submitting it failed.
    ///
    /// Answers `false`, and leaves it alone, if it has been sent after all: a
    /// connection can break after the server took the message and before it
    /// could say so.  The server has filed the message under Sent then, which
    /// shows in the `$draft` keyword being gone.
    async fn discard_unsent(&self, email_id: &str) -> Result<bool> {
        let trace = debug_logging::request("Email/get", format_args!("id={email_id} [keywords]"));
        let email = trace
            .response(
                self.client()
                    .email_get(email_id, Some([EmailProperty::Keywords]))
                    .await,
                |email| format!("found={}", email.is_some()),
            )
            .context("checking on the unsent message")?;
        let Some(email) = email else {
            return Ok(true);
        };
        if !email.keywords().contains(&"$draft") {
            return Ok(false);
        }

        let trace = debug_logging::request("Email/set", format_args!("destroy id={email_id}"));
        trace
            .response(self.client().email_destroy(email_id).await, |_| {
                "destroyed".to_owned()
            })
            .context("removing the unsent message")?;
        Ok(true)
    }

    /// Hand the imported message `draft_id` over for delivery.
    async fn submit(
        &self,
        draft_id: &str,
        mail_from: String,
        rcpt_to: Vec<String>,
        sent_id: Option<&str>,
    ) -> Result<()> {
        // The submission carries the follow-up edit to the message itself:
        // `onSuccessUpdateEmail` files the copy under Sent and drops the
        // `$draft` keyword in the same request that hands the message over for
        // delivery.  Doing that in two further round trips left a window in
        // which a delivered message still looked like a draft -- and when the
        // second one failed, it stayed that way for good.
        //
        // The update replaces `keywords` wholesale rather than patching
        // `keywords/$draft` away.  RFC 8621 allows only `true` as a keyword
        // value, so dropping one means patching it to `null` -- which
        // jmap-client cannot express, its patch map being an
        // `AHashMap<String, bool>` that can only ever send `false`.  FastMail
        // rejects that with `invalidProperties`.  Replacing the set outright
        // sidesteps the patch and is what marks the sent copy read.
        let client = self.client();
        let mut request = client.build();
        let create_id = {
            let submission = request.set_email_submission();
            let create_id = submission
                .create()
                .email_id(draft_id)
                .identity_id(self.identity.id.clone())
                .envelope(mail_from, rcpt_to.iter().cloned())
                .create_id()
                .ok_or_else(|| anyhow!("email submission was built without a creation id"))?;

            describe_sent_copy(
                submission.arguments().on_success_update_email(&create_id),
                sent_id,
            );

            create_id
        };

        let trace = debug_logging::request(
            "EmailSubmission/set",
            format_args!(
                "create emailId={draft_id} identityId={} rcptTo={} onSuccessUpdateEmail mailboxIds=[{}] keywords=[{}]",
                self.identity.id,
                rcpt_to.len(),
                sent_id.unwrap_or("unchanged"),
                SENT_KEYWORDS.join(" "),
            ),
        );

        // `onSuccessUpdateEmail` makes the server answer with a second,
        // implicit `Email/set` response.  That rules out jmap-client's
        // `send_single`, which pops the *last* method response: it would hand
        // back the implicit update, and since one `SetResponse` deserialises
        // happily from another's JSON that arrives as a submission which was
        // simply never created -- a delivered message reported as a failure.
        let responses = trace
            .response(request.send().await, |response| {
                format!("responses={}", response.method_responses().len())
            })
            .context("creating JMAP email submission")?
            .unwrap_method_responses();

        let (submission, update) = split_submission_responses(responses)?;

        submission
            .ok_or_else(|| anyhow!("server did not answer the email submission"))?
            .created(&create_id)
            .context("submitting message for delivery")?;

        // Past this point the message is on its way, so a rejected update is
        // worth recording but not worth failing the send over: it leaves the
        // copy in Sent looking like a draft, and nothing more.
        if let Some(mut update) = update {
            match update.updated(draft_id) {
                Ok(_) => debug_logging::log_session(format_args!(
                    "Email/set (implicit) id={draft_id} -> updated"
                )),
                Err(err) => debug_logging::log_session(format_args!(
                    "Email/set (implicit) id={draft_id} -> ERROR: {err}"
                )),
            }
        }

        Ok(())
    }

    async fn save_draft(self: Arc<Self>, outgoing: OutgoingMessage) -> Result<()> {
        let drafts_id = self
            .mailboxes
            .lock()
            .await
            .id_for_kind(MailboxKind::Drafts)
            .cloned()
            .ok_or_else(|| anyhow!("Drafts mailbox not available on account"))?;

        let email = self
            .build_compose_email(outgoing, true)
            .context("building draft message")?;
        let raw = email.formatted();

        let trace = debug_logging::request(
            "Email/import",
            format_args!(
                "bytes={} mailboxIds=[{drafts_id}] keywords=[$draft]",
                raw.len()
            ),
        );
        trace
            .response(
                self.client()
                    .email_import(raw, [drafts_id], Some(["$draft"]), None)
                    .await,
                |email| format!("id={:?}", email.id()),
            )
            .context("importing draft message")?;

        Ok(())
    }

    async fn start_event_loop(self: &Arc<Self>) -> Result<()> {
        let mut handle_guard = self.event_handle.lock().await;
        if handle_guard.is_some() {
            return Ok(());
        }

        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut cancel_guard = self.event_cancel.lock().await;
            *cancel_guard = Some(cancel_flag.clone());
        }

        let this = Arc::clone(self);
        let handle = self.runtime.spawn(async move {
            this.event_loop(cancel_flag).await;
        });

        *handle_guard = Some(handle);
        Ok(())
    }

    /// Have the server announce changes to messages.
    async fn open_event_stream(&self) -> Result<BoxStream<'static, StreamEvent>> {
        let client = self.client();
        if client.session().event_source_url().is_empty() {
            return Err(anyhow!("the server has no event stream"));
        }
        let trace = debug_logging::request("EventSource", "types=Email");
        let opened = tokio::time::timeout(
            REQUEST_TIMEOUT,
            client.event_source(Some([DataType::Email]), false, Some(60), None),
        )
        .await
        .context("opening the event stream took too long")?;
        let events = trace.response(opened, |_| "listening".to_owned())?;
        Ok(events
            .map(|event| match event {
                Ok(_) => StreamEvent::Changed,
                // A comment, which the library takes for a broken event.
                Err(jmap_client::Error::Parse(_)) => StreamEvent::Nothing,
                Err(_) => StreamEvent::Lost,
            })
            .boxed())
    }

    /// Wait until the current mailbox is due for a refresh: when the server
    /// says so, or after a while if it does not say anything.  Returns `false`
    /// once the loop is cancelled.
    async fn wait_for_change(&self, stream: &mut EventStream, cancel: &AtomicBool) -> bool {
        loop {
            let Some((events, since)) = stream.events.as_mut() else {
                if stream.retry_at.is_some_and(|at| at > Instant::now()) {
                    return wait(cancel, EVENT_IDLE_POLL).await != Waited::Cancelled;
                }
                match self.open_event_stream().await {
                    Ok(events) => {
                        stream.events = Some((events, Instant::now()));
                        // Whatever changed until now went by unannounced.
                        return !cancel.load(AtomicOrdering::SeqCst);
                    }
                    Err(err) => {
                        debug_logging::log_session(format_args!("polling instead: {err:?}"));
                        stream.put_off();
                        continue;
                    }
                }
            };

            let since = *since;
            let changed = tokio::select! {
                changed = EventStream::changed(events) => Ok(changed),
                waited = wait(cancel, EVENT_STREAM_LIFETIME) => Err(waited),
            };
            if cancel.load(AtomicOrdering::SeqCst) {
                return false;
            }
            match changed {
                Ok(true) => {
                    stream.failures = 0;
                    return true;
                }
                // The network may take a moment to come back.  A refresh that
                // fails is soon tried again, unlike opening another stream.
                Err(Waited::Slept) => {
                    stream.events = None;
                    return true;
                }
                Ok(false) if since.elapsed() < EVENT_STREAM_SETTLED => stream.put_off(),
                Ok(false) | Err(_) => stream.events = None,
            }
        }
    }

    /// Refresh the current mailbox whenever it changes, until the loop is
    /// cancelled.
    ///
    /// The server announces changes on its event stream.  One that does not
    /// have any, or that is behind a proxy which holds it back, is polled.
    ///
    /// A refresh that fails is not news on its own.  The machine wakes from sleep,
    /// the network changes, a request times out -- and the attempt behind it
    /// succeeds.  So a failure costs a backoff (see [`retry_backoff`]) and
    /// nothing else, and only once [`FAILURES_BEFORE_REPORT`] of them have gone
    /// by in a row does the UI hear about it, once for the whole spell rather
    /// than once per attempt.
    ///
    /// None of it is printed.  The terminal belongs to the renderer, which
    /// draws by diffing against what it last put on screen: a line written
    /// behind its back lands on top of the frame, in raw mode so every newline
    /// staircases across the width, and stays there until a resize forces a
    /// repaint.  What there is to say goes to the debug log and to the status
    /// line.
    async fn event_loop(self: Arc<Self>, cancel: Arc<AtomicBool>) {
        let mut failures: u32 = 0;
        let mut reported = false;
        let mut stream = EventStream::default();

        loop {
            let goes_on = if failures == 0 {
                self.wait_for_change(&mut stream, &cancel).await
            } else {
                // Nothing to be heard over a connection that is down.
                stream = EventStream::default();
                let waited = wait(&cancel, retry_backoff(failures)).await;
                if waited == Waited::Slept {
                    // What went wrong before says nothing about now.
                    failures = 0;
                }
                waited != Waited::Cancelled
            };
            if !goes_on {
                return;
            }

            let poll = async {
                self.ensure_authorized().await?;
                self.refresh_current_mailbox().await
            };
            // A refusal still counts as a failure: if renewing the credential
            // does not help either, the status line has to say so.
            match self.noting_refusal(poll.await) {
                Ok(()) => {
                    if failures > 0 {
                        debug_logging::log_session(format_args!(
                            "background refresh recovered after {failures} failed attempt(s)"
                        ));
                    }
                    if reported {
                        self.emit_status(BackendEvent::SyncRecovered);
                    }
                    failures = 0;
                    reported = false;
                }
                Err(err) => {
                    failures += 1;
                    debug_logging::log_session(format_args!(
                        "background refresh failed ({failures} in a row): {err:?}"
                    ));
                    if failures >= FAILURES_BEFORE_REPORT && !reported {
                        reported = true;
                        self.emit_status(BackendEvent::SyncTrouble(format!(
                            "Not syncing: {}. Retrying...",
                            err.root_cause()
                        )));
                    }
                }
            }
        }
    }

    /// Tell the UI what a refresh found.
    ///
    /// Removals go first.  A new message carries the sequence number it has
    /// once they are gone, and the UI files it under that number: announced
    /// while a message that has left is still listed, it would land one row
    /// off and overwrite the message it found there.
    fn emit_diff(&self, mailbox: MailboxKind, sync: MailboxSync) {
        for id in sync.removed {
            self.emit_event(mailbox, BackendEvent::MessageDeleted(id));
        }
        for message in sync.added {
            self.emit_event(mailbox, BackendEvent::NewMessage(message));
        }
        for message in sync.updated {
            self.emit_event(mailbox, BackendEvent::MessageFlagsChanged(message));
        }
    }

    /// Hand `event` to the UI, but only while `mailbox` is still the one on
    /// screen.
    ///
    /// Every event carries the mailbox it was produced for.  Tasks outlive the
    /// folder that started them -- a backfill parked in a fetch, or the refresh
    /// `apply_actions` spawns without any cancellation at all -- and the sender
    /// is a single slot shared by all of them.  Without this check such a task
    /// delivers messages, and sequence numbers derived from the old mailbox's
    /// total, into whichever folder the user has since opened.
    fn emit_event(&self, mailbox: MailboxKind, event: BackendEvent) {
        if self.current_mailbox() != mailbox {
            return;
        }
        if let Some(sender) = self.events.lock().unwrap().as_ref() {
            let _ = sender.send(event);
        }
    }

    /// Hand `event` to the UI whichever mailbox is on screen.
    ///
    /// The check [`Self::emit_event`] makes is there to keep one folder's
    /// messages out of another's list.  How the connection is faring belongs to
    /// no folder in particular, so it goes out unfiltered -- and it has to,
    /// since a report that the account cannot be reached is worth just as much
    /// after the user has moved to another folder.
    fn emit_status(&self, event: BackendEvent) {
        if let Some(sender) = self.events.lock().unwrap().as_ref() {
            let _ = sender.send(event);
        }
    }

    /// File a message under `target` and nothing else: what deleting it and
    /// reporting it as spam do.
    ///
    /// RFC 8621 (section 2) counts a message that is in the trash and in
    /// another mailbox as being in both, and has clients show it in both.
    /// Moving a message to Trash or Spam while leaving its other mailboxes
    /// alone would keep it on display in every one of them, so these two moves
    /// replace the whole set rather than only taking it out of the folder it
    /// was in.
    async fn move_exclusively(&self, message_id: MessageId, target: MailboxKind) -> Result<()> {
        let target_id = self.mailbox_id(target).await?;
        let jmap_id = self.lookup_message(message_id).await?;

        let trace = debug_logging::request(
            "Email/set",
            format_args!("update id={jmap_id} mailboxIds=[{target_id}] ({target})"),
        );
        trace
            .response(
                self.client()
                    .email_set_mailboxes(&jmap_id, [target_id])
                    .await,
                |_| "updated".to_owned(),
            )
            .context("updating mailbox assignment")?;

        Ok(())
    }

    /// Change the mailboxes a message is in as `action` has it.  See
    /// [`MailboxCache::membership_after`].
    async fn refile(&self, action: &Action) -> Result<()> {
        let mailboxes = self.mailboxes.lock().await.clone();
        self.change_mailboxes(action.message_id, |current| {
            mailboxes.membership_after(action.action_type, current, self.filing)
        })
        .await
    }

    /// Create the mailbox at `path`, and those above it that are missing.
    async fn create_label(&self, path: &str) -> Result<MailboxKind> {
        let (mut parent, mut created, missing) = {
            let cache = self.mailboxes.lock().await;
            let (known, missing) = cache.split_path(path);
            let parent = known.map(|(id, _)| id.clone());
            let known = known.map_or("", |(_, info)| &info.path);
            (parent, known.to_string(), missing)
        };
        for name in missing {
            let trace = debug_logging::request(
                "Mailbox/set",
                format_args!("create name={name} parentId={parent:?}"),
            );
            let id = trace
                .response(
                    self.client()
                        .mailbox_create(name, parent.as_deref(), MailboxRole::None)
                        .await,
                    |mailbox| format!("created id={:?}", mailbox.id()),
                )
                .with_context(|| format!("creating {name}"))?
                .take_id();
            if !created.is_empty() {
                created.push('/');
            }
            created.push_str(name);
            let info = MailboxInfo {
                name: name.to_string(),
                path: created.clone(),
                total_emails: 0,
            };
            self.mailboxes.lock().await.by_id.insert(id.clone(), info);
            parent = Some(id);
        }
        let id = parent.ok_or_else(|| anyhow!("a label needs a name"))?;
        Ok(MailboxKind::Folder(Folder::intern(&id, &created)))
    }

    /// Have a message in the mailboxes that `change` makes of those it is in.
    ///
    /// Taking one mailbox away is a patch to `mailboxIds/<id>: null`, which
    /// jmap-client cannot send: its patch map holds booleans, and `false` is
    /// not a value RFC 8621 allows there.  So the message's mailboxes are
    /// read, adjusted and written back whole.  The write carries the state the
    /// read saw (`ifInState`), and a server that has seen any change since
    /// turns it down rather than have it undo that change; the move then reads
    /// again and retries, a few times at most.
    async fn change_mailboxes(
        &self,
        message_id: MessageId,
        change: impl Fn(&[String]) -> Result<Vec<String>>,
    ) -> Result<()> {
        let jmap_id = self.lookup_message(message_id).await?;

        let mut attempt = 1;
        loop {
            let (state, current) = self.mailbox_ids_of(&jmap_id).await?;
            let changed = change(&current)?;
            if changed.iter().collect::<HashSet<_>>() == current.iter().collect::<HashSet<_>>() {
                return Ok(());
            }

            let trace = debug_logging::request(
                "Email/set",
                format_args!(
                    "update id={jmap_id} mailboxIds=[{}] ifInState={state}",
                    changed.join(" ")
                ),
            );
            let client = self.client();
            let mut request = client.build();
            let set = request.set_email();
            set.if_in_state(state);
            set.update(jmap_id.as_str())
                .mailbox_ids(changed.iter().map(String::as_str));
            let result = trace.response(
                match request.send_single::<EmailSetResponse>().await {
                    Ok(mut response) => response.updated(&jmap_id),
                    Err(err) => Err(err),
                },
                |_| "updated".to_owned(),
            );

            match result {
                Ok(_) => return Ok(()),
                Err(err) if is_state_mismatch(&err) && attempt < MOVE_ATTEMPTS => attempt += 1,
                Err(err) => return Err(err).context("updating mailbox assignment"),
            }
        }
    }

    /// The mailboxes a message is in, with the `Email` state they were read at.
    async fn mailbox_ids_of(&self, jmap_id: &str) -> Result<(String, Vec<String>)> {
        let client = self.client();
        let mut request = client.build();
        request
            .get_email()
            .ids([jmap_id])
            .properties([EmailProperty::MailboxIds]);

        let trace = debug_logging::request(
            "Email/get",
            format_args!("id={jmap_id} properties=mailboxIds"),
        );
        let mut response = trace
            .response(request.send_get_email().await, |response| {
                format!(
                    "state={} emails={}",
                    response.state(),
                    response.list().len()
                )
            })
            .with_context(|| format!("reading mailboxes of {jmap_id}"))?;

        let state = response.state().to_owned();
        let email = response
            .take_list()
            .pop()
            .ok_or_else(|| anyhow!("message {jmap_id} not found on server"))?;
        let mailbox_ids = email.mailbox_ids().into_iter().map(str::to_owned).collect();
        Ok((state, mailbox_ids))
    }

    /// `message` with all it is known by: its id, its thread's, and the one in
    /// its header.
    async fn ids_of(&self, message: MessageId) -> Result<JmapEmail> {
        let jmap_id = {
            let state = self.state.lock().await;
            state
                .messages
                .get(&message)
                .map(|stored| stored.jmap_id.clone())
                .ok_or_else(|| anyhow!("message {message} not found in cache"))?
        };
        let trace = debug_logging::request(
            "Email/get",
            format_args!("id={jmap_id} properties=id,blobId,threadId,messageId"),
        );
        let properties = [
            EmailProperty::Id,
            EmailProperty::BlobId,
            EmailProperty::ThreadId,
            EmailProperty::MessageId,
        ];
        trace
            .response(
                self.client().email_get(&jmap_id, Some(properties)).await,
                |email| format!("found={}", email.is_some()),
            )
            .with_context(|| format!("looking up {jmap_id}"))?
            .ok_or_else(|| anyhow!("message {jmap_id} not found on server"))
    }

    async fn mailbox_id(&self, kind: MailboxKind) -> Result<String> {
        self.mailboxes
            .lock()
            .await
            .id_for_kind(kind)
            .cloned()
            .ok_or_else(|| anyhow!("mailbox {kind} is not available"))
    }

    /// Turn one keyword on or off for a message.
    ///
    /// Setting is a plain patch.  Clearing is not: RFC 8621 requires every
    /// value in `keywords` to be `true`, so a keyword is dropped by patching it
    /// to `null` -- and jmap-client models patches as `AHashMap<String, bool>`,
    /// which can only ever send `false`.  FastMail rejects that with
    /// `invalidProperties`, which is why un-starring, un-flagging and moving a
    /// message back to the inbox unread all failed against it.
    ///
    /// Clearing therefore reads the current keywords back and writes the whole
    /// set minus the one being dropped.  A keyword changed by someone else
    /// between the read and the write is lost, which is the lesser evil against
    /// the operation not working at all.
    async fn set_keyword(&self, message_id: MessageId, keyword: &str, value: bool) -> Result<()> {
        let jmap_id = self.lookup_message(message_id).await?;

        if value {
            let trace = debug_logging::request(
                "Email/set",
                format_args!("update id={jmap_id} keywords/{keyword}=true"),
            );
            trace
                .response(
                    self.client()
                        .email_set_keyword(&jmap_id, keyword, true)
                        .await,
                    |_| "updated".to_owned(),
                )
                .with_context(|| format!("setting keyword {keyword}"))?;
            return Ok(());
        }

        let remaining = self.keywords_without(&jmap_id, keyword).await?;
        let trace = debug_logging::request(
            "Email/set",
            format_args!("update id={jmap_id} keywords=[{}]", remaining.join(" ")),
        );
        trace
            .response(
                self.client()
                    .email_set_keywords(&jmap_id, remaining.iter().map(String::as_str))
                    .await,
                |_| "updated".to_owned(),
            )
            .with_context(|| format!("clearing keyword {keyword}"))?;
        Ok(())
    }

    /// The keywords the message currently carries, without `keyword`.
    async fn keywords_without(&self, jmap_id: &str, keyword: &str) -> Result<Vec<String>> {
        let trace = debug_logging::request(
            "Email/get",
            format_args!("id={jmap_id} properties=keywords"),
        );
        let email = trace
            .response(
                self.client()
                    .email_get(jmap_id, Some([EmailProperty::Keywords]))
                    .await,
                |email| match email {
                    Some(email) => format!("keywords=[{}]", email.keywords().join(" ")),
                    None => "not found".to_owned(),
                },
            )
            .with_context(|| format!("reading keywords of {jmap_id}"))?
            .ok_or_else(|| anyhow!("message {jmap_id} not found on server"))?;

        Ok(email
            .keywords()
            .into_iter()
            .filter(|existing| *existing != keyword)
            .map(str::to_owned)
            .collect())
    }

    async fn lookup_message(&self, message_id: MessageId) -> Result<String> {
        let state = self.state.lock().await;
        state
            .messages
            .get(&message_id)
            .map(|stored| stored.jmap_id.clone())
            .ok_or_else(|| anyhow!("message {message_id} not found in cache"))
    }

    async fn update_mailbox_total(&self, mailbox: MailboxKind, total: usize) {
        let mut cache = self.mailboxes.lock().await;
        cache.set_total(mailbox, total);
    }

    async fn stop_backfill(&self) {
        if let Some(cancel) = self.backfill_cancel.lock().await.take() {
            cancel.store(true, AtomicOrdering::SeqCst);
        }
        if let Some(handle) = self.backfill_handle.lock().await.take() {
            let _ = handle.await;
        }
    }

    async fn start_backfill_if_needed(self: &Arc<Self>, mailbox: MailboxKind) -> Result<()> {
        // `refresh_current_mailbox` picks its mailbox before a network round-trip
        // and cannot be cancelled, so it can arrive here after the user has moved
        // on.  Returning early keeps it from stopping the backfill the new folder
        // just started -- there is one handle slot, so that backfill would be
        // forgotten rather than paused -- and from downloading the folder we left.
        if self.current_mailbox() != mailbox {
            return Ok(());
        }

        let more_available = {
            let mut state = self.state.lock().await;
            if state.highest_received_index < state.current_sequence.len() {
                state.highest_received_index = state.current_sequence.len();
            }
            state.more_available()
        };

        if !more_available {
            self.stop_backfill().await;
            return Ok(());
        }

        self.stop_backfill().await;

        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut cancel_guard = self.backfill_cancel.lock().await;
            *cancel_guard = Some(cancel_flag.clone());
        }

        let this = Arc::clone(self);
        let handle = self.runtime.spawn(async move {
            this.backfill_loop(mailbox, cancel_flag).await;
        });

        let mut handle_guard = self.backfill_handle.lock().await;
        *handle_guard = Some(handle);

        Ok(())
    }

    async fn backfill_loop(self: Arc<Self>, mailbox: MailboxKind, cancel: Arc<AtomicBool>) {
        loop {
            let syncing = self.syncing.lock().await;
            if cancel.load(AtomicOrdering::SeqCst) {
                break;
            }

            let (cursor, batch_size) = {
                let state = self.state.lock().await;
                (state.next_cursor_index(), state.next_batch_size())
            };

            let page = match self.fetch_mailbox_page(mailbox, cursor, batch_size).await {
                Ok(page) => page,
                Err(err) => {
                    // Backfill is best-effort: the run stops here, and the next
                    // refresh starts a new one from where this got to.
                    debug_logging::log_session(format_args!("backfill fetch failed: {err:?}"));
                    break;
                }
            };

            let FetchedMailbox {
                total,
                emails,
                has_more,
                start_position,
                was_cached,
            } = page;

            // The fetch above is a network round-trip, and the cancel flag is
            // otherwise only read at the top of the loop.  Bail out here rather
            // than fold a batch belonging to the mailbox we are leaving into the
            // shared state.
            if cancel.load(AtomicOrdering::SeqCst) {
                break;
            }

            if emails.is_empty() {
                self.state.lock().await.set_more_available(false);
                break;
            }
            self.state.lock().await.was_cached = was_cached;

            self.update_mailbox_total(mailbox, total).await;

            let mailbox_cache = {
                let cache = self.mailboxes.lock().await;
                cache.clone()
            };

            let batch_len = emails.len();

            let prepared_entries = {
                let mut state = self.state.lock().await;
                let mut entries = Vec::new();
                let listed: HashSet<MessageId> = state.current_sequence.iter().copied().collect();
                for (offset, data) in emails.into_iter().enumerate() {
                    let (message_id, uid) = state.ensure_ids(&data.jmap_id);
                    if listed.contains(&message_id) {
                        continue;
                    }
                    let seq = total.saturating_sub(start_position + offset).max(1) as u32;
                    match build_message(message_id, uid, seq, &data, &mailbox_cache, Some(mailbox))
                    {
                        Ok(message) => entries.push((
                            message_id,
                            StoredMessage {
                                message,
                                jmap_id: data.jmap_id,
                                received_at: data.received_at,
                            },
                        )),
                        Err(err) => {
                            debug_logging::log_session(format_args!(
                                "backfill could not build a message: {err:?}"
                            ));
                        }
                    }
                }
                entries
            };

            if prepared_entries.is_empty() {
                let mut state = self.state.lock().await;
                let new_highest = start_position + batch_len;
                if new_highest > state.highest_received_index {
                    state.highest_received_index = new_highest;
                }
                let more_pending = has_more && state.highest_received_index < total;
                state.set_more_available(more_pending);
                if !more_pending {
                    break;
                }
                drop(state);
                drop(syncing);
                // No new entries added but server claims more data; avoid tight loop.
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }

            let (emitted, more_pending) = {
                let mut state = self.state.lock().await;
                let new_highest = start_position + batch_len;
                if new_highest > state.highest_received_index {
                    state.highest_received_index = new_highest;
                }
                let more_pending = has_more && state.highest_received_index < total;
                state.set_more_available(more_pending);
                let emitted = state.append_backfill(prepared_entries);
                (emitted, more_pending)
            };

            if emitted.is_empty() {
                if !more_pending {
                    break;
                }
                continue;
            }

            for message in emitted {
                self.emit_event(mailbox, BackendEvent::NewMessage(message));
            }

            if !more_pending {
                break;
            }
        }
        self.tell_cache_trouble();
    }

    async fn fetch_mailbox(&self, mailbox: MailboxKind) -> Result<FetchedMailbox> {
        let limit = INITIAL_FETCH_LIMIT.min(self.max_in_get());
        self.fetch_mailbox_page(mailbox, 0, limit).await
    }

    async fn fetch_mailbox_page(
        &self,
        mailbox: MailboxKind,
        position: usize,
        limit: usize,
    ) -> Result<FetchedMailbox> {
        let cache = self.mailboxes.lock().await;
        let filter = cache.filter_for(mailbox)?;
        drop(cache);

        let mut query_response = self
            .query_emails(filter.map(Filter::from), position, limit)
            .await
            .context("querying mailbox messages")?;
        let total = query_response
            .total()
            .unwrap_or(position + query_response.ids().len());
        let mut ids = query_response.take_ids();

        // The cache has to be at least as new as the query: whatever changes
        // after that is announced.  Further down, that has been taken care of
        // by the first page.
        if position == 0
            && let Some(cache) = self.header_cache()
        {
            self.catch_up(cache, &ids).await?;
        }
        if ids.is_empty() {
            return Ok(FetchedMailbox {
                total,
                emails: Vec::new(),
                has_more: false,
                start_position: position,
                was_cached: false,
            });
        }
        let found = ids.len();

        let mut email_map = HashMap::new();
        if let Some(cache) = self.header_cache() {
            email_map = cache.emails(&ids);
        }
        let mut missing: Vec<String> = ids
            .iter()
            .filter(|id| !email_map.contains_key(*id))
            .cloned()
            .collect();
        // No more at once than without a cache.
        let batch_size = self.batch_size();
        if missing.len() > batch_size {
            let end = ids.iter().position(|id| *id == missing[batch_size]);
            ids.truncate(end.unwrap_or(ids.len()));
            missing.truncate(batch_size);
        }
        let was_cached = missing.is_empty();
        if !was_cached {
            email_map.extend(self.fetch_emails(&missing).await?);
        }

        let emails: Vec<FetchedEmail> = ids
            .iter()
            .filter_map(|id| email_map.remove(id.as_str()))
            .collect();

        let has_more = if let Some(total) = query_response.total() {
            position + ids.len() < total
        } else {
            ids.len() < found || found >= limit.min(BACKFILL_BATCH_SIZE)
        };

        Ok(FetchedMailbox {
            total,
            emails,
            has_more,
            start_position: position,
            was_cached,
        })
    }

    /// The ids of the emails that match `filter`, latest first, from `position`
    /// on.
    async fn query_emails(
        &self,
        filter: Option<Filter<email::query::Filter>>,
        position: usize,
        limit: usize,
    ) -> Result<QueryResponse, JmapError> {
        let client = self.client();
        let mut request = client.build();
        let query = request.query_email();
        if let Some(filter) = filter {
            query.filter(filter);
        }
        query
            .sort([email::query::Comparator::received_at().descending()])
            .limit(limit)
            .calculate_total(true);
        if position > 0 {
            query.position(position as i32);
        }
        let trace = debug_logging::request(
            "Email/query",
            format_args!("position={position} limit={limit}"),
        );
        trace.response(request.send_query_email().await, |response| {
            format!("total={:?} ids={}", response.total(), response.ids().len())
        })
    }

    /// The cache, if it has what the message list shows.
    fn header_cache(&self) -> Option<&AccountCache> {
        self.cache.as_ref().filter(|cache| cache.keeps_headers())
    }

    /// How many emails the server lets us ask for at once (RFC 8620, section 2).
    fn max_in_get(&self) -> usize {
        let session = self.client().session();
        let core = session.core_capabilities();
        core.map_or(usize::MAX, |core| core.max_objects_in_get().max(1))
    }

    /// How many emails to ask for at once.
    fn batch_size(&self) -> usize {
        BACKFILL_BATCH_SIZE.min(self.max_in_get())
    }

    /// Fetch what the message list shows of the emails `ids`, and put it in the
    /// cache.  Emails that do not exist are left out.  There must not be more
    /// than [`Self::max_in_get`].
    async fn fetch_emails<S: AsRef<str>>(
        &self,
        ids: &[S],
    ) -> Result<HashMap<String, FetchedEmail>> {
        let cache = self.header_cache();
        let asked_at = cache.and_then(AccountCache::state);

        let client = self.client();
        let mut request = client.build();
        let get = request.get_email();
        get.ids(ids.iter().map(|id| id.as_ref()));
        get.properties(listed_properties());
        let trace = debug_logging::request(
            "Email/get",
            format_args!("ids={} properties=envelope", ids.len()),
        );
        let mut response = trace
            .response(request.send_get_email().await, |response| {
                format!("emails={}", response.list().len())
            })
            .context("fetching mailbox messages")?;

        let read_at = response.take_state();
        let emails = emails_by_id(response.take_list());
        if let Some(cache) = cache {
            if asked_at.is_none() {
                // Nothing says whether they still exist.
                cache.remove_content(&[]);
            }
            let emails: Vec<_> = emails.iter().map(|(id, it)| (id.clone(), it)).collect();
            cache.add_emails(asked_at.as_deref(), &read_at, &emails);
        }
        Ok(emails)
    }

    /// Bring `cache` up to the state that the account is in now, and add those of
    /// the emails `ids` that are not in it.
    ///
    /// Everything about an email but its keywords and mailboxes is immutable
    /// (RFC 8621, section 4.1), and the server has a name for the state that
    /// all emails of the account are in.  The cache knows which one it is in,
    /// and the server tells which emails have changed since (RFC 8620, section
    /// 5.2).  Those are forgotten.  A server that does not know that any more
    /// says so, and then everything is.
    ///
    /// The first time, the emails that are in the cache are asked for as well,
    /// or some others from it if there are none.  If they are not the same,
    /// there is no relying on the server.
    async fn catch_up(&self, cache: &AccountCache, ids: &[String]) -> Result<()> {
        let Some(mut since) = cache.state() else {
            return Ok(());
        };
        let is_check = !self.is_cache_checked.load(AtomicOrdering::SeqCst);
        let known: HashMap<String, FetchedEmail> = cache.emails(ids);
        let mut sample = Vec::new();
        if is_check && known.is_empty() {
            sample = cache.some_emails(SAMPLE_SIZE);
        }
        let unknown = ids.iter().filter(|id| is_check || !known.contains_key(*id));
        // Those that are left out are not in the cache, and are fetched later.
        let wanted: Vec<&String> = sample
            .iter()
            .chain(unknown)
            .take(self.max_in_get())
            .collect();

        let mut fetched = None;
        // Changes that may have come after what was fetched.
        let mut changed_later = HashSet::new();
        let mut is_first = true;
        loop {
            let client = self.client();
            let mut request = client.build();
            request.changes_email(&since);
            // After the changes, so that it is at least as new.
            if is_first && !wanted.is_empty() {
                let get = request.get_email();
                get.ids(wanted.iter().copied());
                get.properties(listed_properties());
            }
            let trace = debug_logging::request(
                "Email/changes",
                format_args!("sinceState={since} ids={}", wanted.len()),
            );
            let answered = request.send().await.and_then(|response| {
                let mut responses = response.unwrap_method_responses().into_iter();
                let changes = responses
                    .next()
                    .ok_or_else(|| jmap_client::Error::Internal("no answer".to_string()))?
                    .unwrap_changes_email()?;
                Ok((changes, responses.next()))
            });
            let answered = trace.response(answered, |(changes, _)| {
                format!(
                    "newState={} updated={} destroyed={}",
                    changes.new_state(),
                    changes.updated().len(),
                    changes.destroyed().len()
                )
            });
            let (changes, emails) = match answered {
                Ok(answered) => answered,
                Err(err) => {
                    if is_out_of_reach(&err) {
                        return Err(err).context("asking for changes");
                    }
                    if is_too_long_ago(&err) {
                        cache.clear();
                    } else {
                        cache.set_aside(&format!(
                            "the server does not say what has changed ({})",
                            err.one_line()
                        ));
                    }
                    self.state.lock().await.distrust_list();
                    return Ok(());
                }
            };

            let stale = [changes.created(), changes.updated(), changes.destroyed()].concat();
            if is_first {
                fetched = emails.and_then(|emails| emails.unwrap_get_email().ok());
            } else {
                changed_later.extend(stale.iter().cloned());
            }

            // First, as the server does not mention them again once the cache
            // has moved on.
            for id in changes.destroyed() {
                cache.remove_content(&[&digest(id)]);
            }
            cache.advance(&since, changes.new_state(), &stale);
            self.state.lock().await.changed.extend(stale);

            let is_stuck = changes.has_more_changes() && changes.new_state() == since;
            since = changes.new_state().to_string();
            if is_stuck {
                cache.distrust("the server does not say what has changed");
                self.state.lock().await.distrust_list();
                return Ok(());
            }
            if !changes.has_more_changes() {
                break;
            }
            is_first = false;
        }

        let Some(mut fetched) = fetched else {
            return Ok(());
        };
        let read_at = fetched.take_state();
        let emails = emails_by_id(fetched.take_list());
        // Otherwise something has changed in between.
        if is_check && read_at == since {
            let mut known: HashMap<String, FetchedEmail> = cache.emails(ids);
            known.extend(cache.emails(&sample));
            if known
                .iter()
                .any(|(id, email)| emails.get(id) != Some(email))
            {
                cache.distrust("the server does not report all changes");
                self.state.lock().await.distrust_list();
                return Ok(());
            }
            self.is_cache_checked
                .store(!known.is_empty(), AtomicOrdering::SeqCst);
        }
        let emails: Vec<_> = emails
            .into_iter()
            .filter(|(id, _)| !changed_later.contains(id))
            .collect();
        cache.add_emails(Some(&since), &read_at, &emails);
        Ok(())
    }

    /// The emails on the list of `mailbox` that the server has reported a change
    /// of, as they are now, apart from those `on_page`.  `None` if one does not
    /// exist any more.
    async fn fetch_changed(
        &self,
        mailbox: MailboxKind,
        on_page: &[FetchedEmail],
    ) -> Result<HashMap<MessageId, Option<FetchedEmail>>> {
        let mut changed: HashMap<String, MessageId> = {
            let state = self.state.lock().await;
            if state.changed.is_empty() || state.current_mailbox != Some(mailbox) {
                return Ok(HashMap::new());
            }
            state
                .current_sequence
                .iter()
                .filter_map(|id| Some((state.messages.get(id)?.jmap_id.clone(), *id)))
                .filter(|(jmap_id, _)| state.changed.contains(jmap_id))
                .collect()
        };
        for email in on_page {
            changed.remove(&email.jmap_id);
        }

        let jmap_ids: Vec<String> = changed.keys().cloned().collect();
        let mut emails = HashMap::new();
        for jmap_ids in jmap_ids.chunks(self.batch_size()) {
            emails.extend(self.fetch_emails(jmap_ids).await?);
        }
        Ok(changed
            .into_iter()
            .map(|(jmap_id, id)| (id, emails.remove(&jmap_id)))
            .collect())
    }

    async fn load_mailboxes(client: &Client) -> Result<MailboxCache> {
        let mut request = client.build();
        let get = request.get_mailbox();
        get.properties([
            MailboxProperty::Id,
            MailboxProperty::Name,
            MailboxProperty::ParentId,
            MailboxProperty::Role,
            MailboxProperty::TotalEmails,
        ]);
        let trace = debug_logging::request(
            "Mailbox/get",
            format_args!("properties=[id,name,parentId,role,totalEmails]"),
        );
        let mut response = trace
            .response(request.send_get_mailbox().await, |response| {
                format!("mailboxes={}", response.list().len())
            })
            .context("fetching available mailboxes")?;
        let mailboxes = response.take_list();
        Ok(MailboxCache::from_mailboxes(mailboxes))
    }

    /// The identity to send as, and the addresses of all of them.
    async fn load_identity(client: &Client, username: &str) -> Result<(IdentityInfo, Vec<String>)> {
        let mut request = client.build();
        request.add_capability(URI::Submission);
        let get = request.get_identity();
        get.properties([
            IdentityProperty::Id,
            IdentityProperty::Email,
            IdentityProperty::Name,
            IdentityProperty::HtmlSignature,
            IdentityProperty::TextSignature,
        ]);
        let trace = debug_logging::request(
            "Identity/get",
            format_args!("properties=[id,email,name,htmlSignature,textSignature]"),
        );
        let mut response = trace
            .response(request.send_get_identity().await, |response| {
                format!("identities={}", response.list().len())
            })
            .context("fetching account identity")?;
        // One that came back without the properties asked for cannot be sent
        // as, and is no reason to turn the account away when others can.
        let identities: Vec<IdentityInfo> = response
            .take_list()
            .into_iter()
            .filter_map(|identity| {
                Some(IdentityInfo {
                    id: identity.id()?.to_string(),
                    email: identity.email()?.to_string(),
                    name: identity.name().map(|name| name.to_string()),
                    signature: signature_from(
                        identity.html_signature().unwrap_or_default(),
                        identity.text_signature().unwrap_or_default(),
                    ),
                })
            })
            .collect();
        // A wildcard identity (`*@example.com`) lets the account send as anyone
        // at the domain; it does not make everyone there the account's owner.
        let own_addresses = identities
            .iter()
            .map(|identity| identity.email.clone())
            .filter(|email| !email.contains('*'))
            .collect();

        let session = client.session();
        let identity = match choose_identity(identities, username, session.username()) {
            Some(identity) => {
                debug_logging::log_session(format_args!(
                    "sending as {} (identity {})",
                    identity.email, identity.id
                ));
                identity
            }
            None => {
                let email = session.username().to_string();
                IdentityInfo {
                    id: email.clone(),
                    email,
                    name: None,
                    signature: None,
                }
            }
        };
        Ok((identity, own_addresses))
    }

    /// Build the message to submit or, with `draft`, the draft to store.
    fn build_compose_email(&self, outgoing: OutgoingMessage, draft: bool) -> Result<LettreEmail> {
        let from = LettreMailbox::new(
            self.identity.name.clone(),
            self.identity
                .email
                .parse()
                .with_context(|| format!("invalid identity email: {}", self.identity.email))?,
        );
        build_compose_message(from, outgoing, draft)
    }
}

#[derive(Clone, Debug)]
struct IdentityInfo {
    id: String,
    email: String,
    name: Option<String>,
    signature: Option<Signature>,
}

/// The signature of an identity, which can have one for each format.
fn signature_from(html: &str, text: &str) -> Option<Signature> {
    match Signature::from_html(html) {
        Some(signature) => Some(signature.with_text(text)),
        None => Signature::from_text(text),
    }
}

/// The identity mail goes out as: the one for the account's own address.
///
/// FastMail lists every address an account may send as -- aliases, other
/// domains -- in no promised order, so the first is not necessarily the
/// account's own.  The configured `username` is the address the user named;
/// the session's username is the server's idea of the same, for an account
/// configured with something other than an address.  Failing both, the first
/// identity is as good a guess as any.
fn choose_identity(
    mut identities: Vec<IdentityInfo>,
    username: &str,
    session_username: &str,
) -> Option<IdentityInfo> {
    let matching = [username, session_username].into_iter().find_map(|wanted| {
        identities
            .iter()
            .position(|identity| identity.email.eq_ignore_ascii_case(wanted))
    });
    match matching {
        Some(position) => Some(identities.swap_remove(position)),
        None => identities.into_iter().next(),
    }
}

#[derive(Clone)]
struct MailboxCache {
    by_id: HashMap<String, MailboxInfo>,
    by_kind: HashMap<MailboxKind, String>,
    totals_override: HashMap<MailboxKind, usize>,
}

impl MailboxCache {
    fn from_mailboxes(list: Vec<JmapMailbox>) -> Self {
        let mut by_id = HashMap::new();
        let mut by_kind = HashMap::new();
        let mut parents = HashMap::new();

        for mailbox in list {
            if let Some(id) = mailbox.id() {
                let id = id.to_string();
                let role = mailbox.role();
                let name = mailbox.name().unwrap_or(id.as_str()).to_string();
                let total = mailbox.total_emails();
                if let Some(parent) = mailbox.parent_id() {
                    parents.insert(id.clone(), parent.to_string());
                }
                by_id.insert(
                    id.clone(),
                    MailboxInfo {
                        path: name.clone(),
                        name,
                        total_emails: total,
                    },
                );
                if let Some(kind) = kind_from_role(&role) {
                    by_kind.insert(kind, id);
                }
            }
        }

        let paths: Vec<(String, String)> = by_id
            .keys()
            .map(|id| (id.clone(), mailbox_path(id, &by_id, &parents)))
            .collect();
        for (id, path) in paths {
            if let Some(info) = by_id.get_mut(&id) {
                info.path = path;
            }
        }

        Self {
            by_id,
            by_kind,
            totals_override: HashMap::new(),
        }
    }

    fn kind_of(&self, id: &str, info: &MailboxInfo) -> MailboxKind {
        let mut known = self.by_kind.iter();
        known.find(|(_, known)| *known == id).map_or_else(
            || MailboxKind::Folder(Folder::intern(id, &info.path)),
            |(kind, _)| *kind,
        )
    }

    /// The one of these mailboxes that a message counts as being in: see
    /// [`FoundMessages::messages`].
    fn main_folder(&self, ids: &[String]) -> MailboxKind {
        let kinds: Vec<MailboxKind> = ids
            .iter()
            .filter_map(|id| Some(self.kind_of(id, self.by_id.get(id)?)))
            .collect();
        [
            MailboxKind::Inbox,
            MailboxKind::Drafts,
            MailboxKind::Sent,
            MailboxKind::Archive,
        ]
        .into_iter()
        .find(|kind| kinds.contains(kind))
        .or_else(|| {
            let mut kinds = kinds.iter().copied();
            kinds.find(|kind| matches!(kind, MailboxKind::Folder(_)))
        })
        .unwrap_or(MailboxKind::Archive)
    }

    fn id_for_kind(&self, kind: MailboxKind) -> Option<&String> {
        match kind {
            MailboxKind::Folder(folder) => {
                self.by_id.contains_key(&folder.id).then_some(&folder.id)
            }
            known => self.by_kind.get(&known),
        }
    }

    /// The name of the mailbox `id`, with those it is in in front.
    fn path_of(&self, id: &str) -> Option<String> {
        self.by_id.get(id).map(|info| info.path.clone())
    }

    /// The mailbox that is there already of those `path` leads through, as far
    /// down as they go, and the names of the rest.
    fn split_path<'a>(&self, path: &'a str) -> (Option<(&String, &MailboxInfo)>, Vec<&'a str>) {
        let mut known = path;
        loop {
            if let Some(found) = self.by_id.iter().find(|(_, info)| info.path == known) {
                let rest = path[known.len()..].split('/').skip(1);
                return (Some(found), rest.collect());
            }
            match known.rfind('/') {
                Some(end) => known = &known[..end],
                None => return (None, path.split('/').collect()),
            }
        }
    }

    /// Every mailbox the account has, each as the kind that opens it.
    ///
    /// Starred, Important and All Mail come along whether or not the server has
    /// a mailbox for them: [`Self::filter_for`] finds their mail without one.
    fn folders(&self) -> Vec<MailboxKind> {
        let mut folders = vec![
            MailboxKind::Starred,
            MailboxKind::Important,
            MailboxKind::AllMail,
        ];
        for (id, info) in &self.by_id {
            let kind = self.kind_of(id, info);
            if !folders.contains(&kind) {
                folders.push(kind);
            }
        }
        folders
    }

    /// The ids of those of `kinds` the account has a mailbox for.
    fn ids_for_kinds(&self, kinds: &[MailboxKind]) -> Vec<String> {
        kinds
            .iter()
            .filter_map(|kind| self.id_for_kind(*kind).cloned())
            .collect()
    }

    /// What a message in the mailbox `id` is labelled with: the name that
    /// [`Self::folders`] lists it by, or its own name if it has a role.
    fn label_for_id(&self, id: &str) -> Option<&str> {
        let info = self.by_id.get(id)?;
        let has_role = self.by_kind.values().any(|known| known == id);
        Some(if has_role { &info.name } else { &info.path })
    }

    fn set_total(&mut self, kind: MailboxKind, total: usize) {
        if let Some(id) = self.id_for_kind(kind).cloned()
            && let Some(info) = self.by_id.get_mut(&id)
        {
            info.total_emails = total;
            return;
        }
        self.totals_override.insert(kind, total);
    }

    /// Whether a message in `mailbox_ids` is among those that
    /// [`Self::filter_for`] stands for.
    fn lists(
        &self,
        kind: MailboxKind,
        mailbox_ids: &[String],
        is_starred: bool,
        is_important: bool,
    ) -> bool {
        match (kind, self.id_for_kind(kind)) {
            (MailboxKind::Starred, _) => is_starred,
            (MailboxKind::Important, None) => is_important,
            (MailboxKind::AllMail, _) => {
                let hidden = self.hidden_ids();
                mailbox_ids.iter().any(|id| !hidden.contains(id))
            }
            (_, id) => id.is_some_and(|id| mailbox_ids.contains(id)),
        }
    }

    /// The mailboxes that `action` leaves a message in that is in `current`.
    /// Every one that the action is not about stays: a label, a project folder.
    fn membership_after(
        &self,
        action: ActionType,
        current: &[String],
        filing: Filing,
    ) -> Result<Vec<String>> {
        let id_of = |kind| {
            self.id_for_kind(kind)
                .ok_or_else(|| anyhow!("mailbox {kind} is not available"))
        };
        let archive_id = self.id_for_kind(MailboxKind::Archive).map(String::as_str);
        let (from, target) = match action {
            ActionType::Archive
            | ActionType::MoveToFolder {
                to: MailboxKind::Archive,
                ..
            } if filing != Filing::Folders => {
                let mut sources = self.ids_for_kinds(&ARCHIVE_FROM);
                if let ActionType::MoveToFolder { from, .. } = action {
                    sources.extend(self.id_for_kind(from).cloned());
                }
                return archived_membership(current, &sources, archive_id)
                    .ok_or_else(|| anyhow!("mailbox {} is not available", MailboxKind::Archive));
            }
            ActionType::RemoveLabel(label) => {
                return unlabelled_membership(current, id_of(label)?, archive_id)
                    .ok_or_else(|| anyhow!("the message is in no other folder than {label}"));
            }
            ActionType::Archive => (&ARCHIVE_FROM[..], MailboxKind::Archive),
            ActionType::MoveToInboxUnread | ActionType::MoveToInboxRead => {
                (&RESTORE_FROM[..], MailboxKind::Inbox)
            }
            ActionType::MoveToFolder { ref from, to } => (move_sources(from), to),
            ActionType::AddLabel(label) => (&[][..], label),
            ActionType::Delete => return Ok(vec![id_of(MailboxKind::Trash)?.clone()]),
            ActionType::MoveToSpam => return Ok(vec![id_of(MailboxKind::Spam)?.clone()]),
            _ => return Ok(current.to_vec()),
        };
        let target = id_of(target)?;
        if filing == Filing::Folders {
            return Ok(vec![target.clone()]);
        }
        Ok(moved_membership(current, &self.ids_for_kinds(from), target))
    }

    /// See [`MailBackend::stays_listed`].
    fn stays_listed(
        &self,
        open: MailboxKind,
        message: &Message,
        action: ActionType,
        filing: Filing,
    ) -> bool {
        // Trash and Spam are out of sight, even if it is starred.
        if matches!(action, ActionType::Delete | ActionType::MoveToSpam) {
            return false;
        }
        // It is listed with all others that it is in.
        let is_label = |id: &String| {
            let label = self.label_for_id(id);
            label.is_some_and(|label| message.labels.iter().any(|it| it == label))
        };
        let current: Vec<String> = self
            .by_id
            .keys()
            .filter(|id| Some(*id) == self.id_for_kind(open) || is_label(id))
            .cloned()
            .collect();
        self.membership_after(action, &current, filing)
            .is_ok_and(|ids| self.lists(open, &ids, message.starred, message.important))
    }

    /// The mailboxes whose messages are not in All Mail, unless they are in
    /// another one as well.
    fn hidden_ids(&self) -> Vec<String> {
        self.ids_for_kinds(&[MailboxKind::Trash, MailboxKind::Spam])
    }

    fn filter_for(&self, kind: MailboxKind) -> Result<Option<email::query::Filter>> {
        Ok(match kind {
            MailboxKind::Starred => Some(email::query::Filter::has_keyword("$flagged")),
            MailboxKind::Important => {
                if let Some(id) = self.id_for_kind(MailboxKind::Important) {
                    Some(email::query::Filter::in_mailbox(id.clone()))
                } else {
                    Some(email::query::Filter::has_keyword("$important"))
                }
            }
            MailboxKind::AllMail => {
                let hidden = self.hidden_ids();
                (!hidden.is_empty()).then(|| email::query::Filter::in_mailbox_other_than(hidden))
            }
            other => {
                let id = self
                    .id_for_kind(other)
                    .ok_or_else(|| anyhow!("mailbox {other} is not available"))?;
                Some(email::query::Filter::in_mailbox(id.clone()))
            }
        })
    }
}

#[derive(Clone)]
struct MailboxInfo {
    name: String,
    /// The name with those of the mailboxes it sits in in front of it,
    /// `Projects/Elma`, to tell apart two that share a name.
    path: String,
    total_emails: usize,
}

/// The names from the top of the tree down to the mailbox `id`, joined by `/`.
///
/// A parent the account did not list ends the path where it is, and so does a
/// loop in the tree, which a misbehaving server could otherwise send this
/// round for good.
fn mailbox_path(
    id: &str,
    by_id: &HashMap<String, MailboxInfo>,
    parents: &HashMap<String, String>,
) -> String {
    let mut names = Vec::new();
    let mut current = Some(id);
    while let Some(id) = current
        && names.len() <= by_id.len()
    {
        let Some(info) = by_id.get(id) else {
            break;
        };
        names.push(info.name.as_str());
        current = parents.get(id).map(String::as_str);
    }
    names.reverse();
    names.join("/")
}

#[derive(Default)]
struct JmapState {
    messages: HashMap<MessageId, StoredMessage>,
    jmap_to_id: HashMap<String, MessageId>,
    current_sequence: Vec<MessageId>,
    current_mailbox: Option<MailboxKind>,
    next_message_id: MessageId,
    next_uid: u32,
    more_available: bool,
    highest_received_index: usize,
    /// Whether the emails before that were in the cache, as the next ones then
    /// probably are, too.  A refresh, which is about the first ones, does not
    /// change that.
    was_cached: bool,
    /// Emails that may not be on the list as they are on the server.
    changed: HashSet<String>,
}

impl JmapState {
    /// There is no telling which messages on the list have changed.
    fn distrust_list(&mut self) {
        let listed = self.current_sequence.iter();
        let listed = listed.filter_map(|id| Some(self.messages.get(id)?.jmap_id.clone()));
        self.changed.extend(listed);
    }

    /// How many emails the backfill is to ask for next.
    fn next_batch_size(&self) -> usize {
        if self.was_cached {
            CACHED_BATCH_SIZE
        } else {
            BACKFILL_BATCH_SIZE
        }
    }

    /// Take `gone` off the list, which starts with a page of `page_end`
    /// messages.  Returns those that were on it.
    fn remove(&mut self, gone: &HashSet<MessageId>, page_end: usize) -> Vec<MessageId> {
        if gone.is_empty() {
            return Vec::new();
        }
        let (removed, left) = std::mem::take(&mut self.current_sequence)
            .into_iter()
            .partition::<Vec<_>, _>(|id| gone.contains(id));
        self.current_sequence = left;
        self.highest_received_index = self
            .highest_received_index
            .saturating_sub(removed.len())
            .max(page_end);
        removed
    }

    fn ensure_ids(&mut self, jmap_id: &str) -> (MessageId, u32) {
        if let Some(id) = self.jmap_to_id.get(jmap_id).copied() {
            let uid = self
                .messages
                .get(&id)
                .map(|stored| stored.message.uid)
                .unwrap_or_else(|| {
                    self.next_uid += 1;
                    self.next_uid - 1
                });
            (id, uid)
        } else {
            self.next_message_id = self.next_message_id.saturating_add(1).max(1);
            let id = self.next_message_id;
            self.next_uid = self.next_uid.saturating_add(1).max(1);
            let uid = self.next_uid;
            self.jmap_to_id.insert(jmap_id.to_string(), id);
            (id, uid)
        }
    }

    /// Fold a fresh look at the top of the open mailbox into its listing, and
    /// return the messages that look shows to have left.
    ///
    /// The page becomes the head of the listing.  A message listed before and
    /// missing from the page has only gone if the page would have had to show
    /// it (see [`PageCoverage`]); one further down may simply have slid past
    /// the end of the page, and stays.  Those that went leave the listing but
    /// not `messages`, so an action already queued against one still finds the
    /// email it was meant for.
    ///
    /// `page_end` is where the page stops in the mailbox.  The backfill cursor
    /// moves back a place for every message that left: each sat before it, so
    /// everything the backfill has yet to read is now that many places nearer
    /// the top, and a cursor left where it was would step over as many
    /// messages as had gone.
    fn apply_page(
        &mut self,
        page: Vec<(MessageId, StoredMessage)>,
        coverage: &PageCoverage,
        page_end: usize,
    ) -> Vec<MessageId> {
        let on_page: HashSet<MessageId> = page.iter().map(|(id, _)| *id).collect();
        let mut sequence: Vec<MessageId> = page.iter().map(|(id, _)| *id).collect();
        let mut removed = Vec::new();

        for id in std::mem::take(&mut self.current_sequence) {
            if on_page.contains(&id) {
                continue;
            }
            let received_at = self.messages.get(&id).and_then(|stored| stored.received_at);
            if coverage.covers(received_at) {
                removed.push(id);
            } else {
                sequence.push(id);
            }
        }

        for (id, stored) in page {
            self.messages.insert(id, stored);
        }
        self.current_sequence = sequence;
        self.highest_received_index = self
            .highest_received_index
            .saturating_sub(removed.len())
            .max(page_end);

        removed
    }

    fn append_backfill(&mut self, entries: Vec<(MessageId, StoredMessage)>) -> Vec<Message> {
        let mut new_ids = Vec::new();
        let mut listed: HashSet<MessageId> = self.current_sequence.iter().copied().collect();
        for (id, stored) in entries {
            self.messages.insert(id, stored);
            if listed.insert(id) {
                self.current_sequence.push(id);
                new_ids.push(id);
            }
        }
        let mut emitted = Vec::with_capacity(new_ids.len());
        for id in new_ids {
            if let Some(stored) = self.messages.get(&id) {
                emitted.push(stored.message.clone());
            }
        }
        emitted.sort_by_key(|msg| msg.seq);
        emitted
    }

    fn set_more_available(&mut self, more: bool) {
        self.more_available = more;
    }

    fn more_available(&self) -> bool {
        self.more_available
    }

    fn next_cursor_index(&self) -> usize {
        self.highest_received_index
    }
}

struct StoredMessage {
    message: Message,
    jmap_id: String,
    /// The `receivedAt` the mailbox query sorts by, for telling whether a
    /// later page would have had to show this message.
    received_at: Option<i64>,
}

/// How much of the open mailbox one page of `Email/query` results vouches for.
///
/// The query sorts newest first by `receivedAt`, so a page that starts at the
/// top holds every message that arrived after the oldest one on it.  A message
/// listed earlier and missing from such a page has left the mailbox if it
/// arrived after that oldest one -- or at any time at all, when the page runs
/// to the end of the mailbox.  One that arrived at the very moment the oldest
/// did may have been sorted just past the end of the page, so it gets the
/// benefit of the doubt, as does one whose arrival time is not known.
struct PageCoverage {
    /// The page holds the whole mailbox.
    complete: bool,
    /// When the oldest message on the page arrived, for a page that starts at
    /// the top of the mailbox.
    oldest_received_at: Option<i64>,
}

impl PageCoverage {
    fn of(emails: &[FetchedEmail], start_position: usize, has_more: bool) -> Self {
        // A page from further down says nothing about what lies above it.
        if start_position > 0 {
            return Self {
                complete: false,
                oldest_received_at: None,
            };
        }
        Self {
            complete: !has_more,
            oldest_received_at: emails.iter().filter_map(|email| email.received_at).min(),
        }
    }

    /// Whether a message that arrived at `received_at` would be on the page if
    /// it were still in the mailbox.
    fn covers(&self, received_at: Option<i64>) -> bool {
        if self.complete {
            return true;
        }
        matches!(
            (self.oldest_received_at, received_at),
            (Some(oldest), Some(received)) if received > oldest
        )
    }
}

struct MailboxSync {
    total: usize,
    messages: Vec<Message>,
    added: Vec<Message>,
    updated: Vec<Message>,
    removed: Vec<MessageId>,
}

struct FetchedMailbox {
    total: usize,
    emails: Vec<FetchedEmail>,
    has_more: bool,
    start_position: usize,
    /// Whether all of the emails were in the cache.
    was_cached: bool,
}

/// What the message list is made of, as the cache keeps it.  All but the last
/// two is immutable.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct FetchedEmail {
    jmap_id: String,
    from: Vec<String>,
    to: Vec<String>,
    subject: String,
    received_at: Option<i64>,
    sent_at: Option<i64>,
    size: usize,
    has_attachments: bool,
    thread: ThreadIds,
    list_id: Option<String>,
    mailbox_ids: Vec<String>,
    keywords: Vec<String>,
}

/// The emails in an answer.
fn emails_by_id(emails: Vec<JmapEmail>) -> HashMap<String, FetchedEmail> {
    emails
        .into_iter()
        .filter_map(FetchedEmail::from_email)
        .map(|email| (email.jmap_id.clone(), email))
        .collect()
}

impl FetchedEmail {
    fn has_keyword(&self, keyword: &str) -> bool {
        let mut keywords = self.keywords.iter();
        keywords.any(|it| it.eq_ignore_ascii_case(keyword))
    }

    fn is_listed_in(&self, mailbox: MailboxKind, cache: &MailboxCache) -> bool {
        let is_starred = self.has_keyword("$flagged");
        let is_important = self.has_keyword("$important");
        cache.lists(mailbox, &self.mailbox_ids, is_starred, is_important)
    }

    fn from_email(email: JmapEmail) -> Option<Self> {
        let jmap_id = email.id()?.to_string();
        let from = email
            .from()
            .unwrap_or_default()
            .iter()
            .map(format_address)
            .collect();
        let to = email
            .to()
            .unwrap_or_default()
            .iter()
            .map(format_address)
            .collect();
        let subject = email.subject().unwrap_or("").to_string();
        let received_at = email.received_at();
        let sent_at = email.sent_at();
        let size = email.size();
        // `jmap-client` keeps `mailboxIds` in an `AHashMap`, and hands them
        // over in that map's iteration order -- which is seeded afresh for
        // every response, so the same email comes back with its mailboxes in a
        // different order on every poll.  The order reaches the labels built
        // from these ids, and `flags_changed` compares those as a sequence, so
        // leaving it alone reports a flag change on every poll for any message
        // filed in more than one other mailbox -- and reshuffles the labels
        // under the reader while it is at it.  Sorting here is what makes both
        // stable.
        let mut mailbox_ids: Vec<String> = email
            .mailbox_ids()
            .into_iter()
            .map(|id| id.to_string())
            .collect();
        mailbox_ids.sort();
        let mut keywords: Vec<String> = email
            .keywords()
            .into_iter()
            .map(|k| k.to_string())
            .collect();
        keywords.sort();
        let has_attachments = email.has_attachment();
        let thread = ThreadIds::new(
            email.message_id().and_then(|ids| ids.first()).cloned(),
            email.references().unwrap_or_default().to_vec(),
            email.in_reply_to().unwrap_or_default().to_vec(),
        );
        let list_id = match email.header(&list_id_header()) {
            Some(email::HeaderValue::AsText(text)) => search_query::list_id(text),
            _ => None,
        };
        Some(Self {
            jmap_id,
            from,
            to,
            subject,
            received_at,
            sent_at,
            size,
            mailbox_ids,
            keywords,
            has_attachments,
            thread,
            list_id,
        })
    }
}

/// The properties that [`FetchedEmail::from_email`] reads.
fn listed_properties() -> [EmailProperty; 14] {
    [
        EmailProperty::Id,
        EmailProperty::From,
        EmailProperty::To,
        EmailProperty::Subject,
        EmailProperty::SentAt,
        EmailProperty::ReceivedAt,
        EmailProperty::Size,
        EmailProperty::MailboxIds,
        EmailProperty::Keywords,
        EmailProperty::HasAttachment,
        EmailProperty::MessageId,
        EmailProperty::InReplyTo,
        EmailProperty::References,
        EmailProperty::Header(list_id_header()),
    ]
}

/// The emails that the last of the calls in [`JmapInner::load_thread`] found.
/// If one before it failed, that is the reason to give.  If there are too many
/// for the server, their ids are returned instead, to ask for a few at a time.
fn emails_of_thread(
    responses: Vec<TaggedMethodResponse>,
) -> jmap_client::Result<(Vec<JmapEmail>, Vec<String>)> {
    let mut emails = Vec::new();
    let mut ids = Vec::new();
    for response in responses {
        if response.is_type(Method::GetThread) {
            for thread in response.unwrap_get_thread()?.take_list() {
                ids.extend(thread.email_ids().iter().cloned());
            }
            continue;
        }
        match response.unwrap_get_email() {
            Ok(mut response) => emails = response.take_list(),
            Err(jmap_client::Error::Method(err))
                if *err.error() == MethodErrorType::RequestTooLarge && !ids.is_empty() =>
            {
                return Ok((Vec::new(), ids));
            }
            Err(err) => return Err(err),
        }
    }
    Ok((emails, Vec::new()))
}

fn build_message(
    id: MessageId,
    uid: u32,
    seq: u32,
    data: &FetchedEmail,
    cache: &MailboxCache,
    mailbox: Option<MailboxKind>,
) -> Result<Message> {
    let sent = data
        .sent_at
        .or(data.received_at)
        .and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok())
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);

    let sender = data
        .from
        .first()
        .cloned()
        .unwrap_or_else(|| "Unknown sender".to_string());

    let status = determine_status(data, cache);
    let starred = data
        .keywords
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case("$flagged"));
    let important = data
        .keywords
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case("$important"));
    let answered = data
        .keywords
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case("$answered"));
    let forwarded = data
        .keywords
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case("$forwarded"));
    let draft = data
        .keywords
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case("$draft"));

    // Every message listed in a mailbox is by definition part of it, so the
    // mailbox that is currently open never earns a label of its own — only the
    // *other* mailboxes a message belongs to carry information.  Matching by id
    // rather than by name also keeps this working for servers that hand out
    // localized mailbox names.  Without one, as in the results of a search, all
    // of them do.
    //
    // Archive is where a message is that is in no other mailbox.  It does not
    // say anything about one that is, nor in All Mail, where most have been
    // archived.
    let current_mailbox_id = mailbox.and_then(|mailbox| cache.id_for_kind(mailbox));
    let archive_id = cache.id_for_kind(MailboxKind::Archive);
    let hides_archive = data.mailbox_ids.len() > 1 || mailbox == Some(MailboxKind::AllMail);
    let mut labels = Vec::new();
    for mailbox_id in &data.mailbox_ids {
        if Some(mailbox_id) == current_mailbox_id || hides_archive && Some(mailbox_id) == archive_id
        {
            continue;
        }
        if let Some(name) = cache.label_for_id(mailbox_id) {
            labels.push(name.to_string());
        }
    }
    if starred
        && mailbox != Some(MailboxKind::Starred)
        && !labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case("Starred"))
    {
        labels.push("Starred".to_string());
    }
    if important
        && mailbox != Some(MailboxKind::Important)
        && !labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case("Important"))
    {
        labels.push("Important".to_string());
    }

    Ok(Message {
        id,
        sent,
        sender,
        recipients: data.to.clone(),
        subject: data.subject.clone(),
        size: data.size,
        starred,
        important,
        answered,
        forwarded,
        draft,
        status,
        labels,
        uid,
        seq,
        has_attachments: data.has_attachments,
        thread: data.thread.clone(),
        list_id: data.list_id.clone(),
    })
}

/// The status a message is listed with.
///
/// Being in Archive is not one: that is where the message is, and saying so
/// would leave no room for whether it has been read.
fn determine_status(data: &FetchedEmail, cache: &MailboxCache) -> MessageStatus {
    let contains = |kind: MailboxKind| {
        if let Some(id) = cache.id_for_kind(kind) {
            data.mailbox_ids.iter().any(|entry| entry == id)
        } else {
            false
        }
    };

    if contains(MailboxKind::Trash) {
        MessageStatus::Deleted
    } else if contains(MailboxKind::Spam) {
        MessageStatus::Spam
    } else if data
        .keywords
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case("$seen"))
    {
        MessageStatus::Read
    } else {
        MessageStatus::New
    }
}

fn format_address(addr: &email::EmailAddress) -> String {
    match (addr.name(), addr.email()) {
        (Some(name), email) if !name.is_empty() => format!("{name} <{email}>"),
        (_, email) => email.to_string(),
    }
}

/// What moving a message listed in `from` takes it out of.
///
/// All Mail is not a place to take it out of, and neither is being starred or
/// important.  What such a message leaves is the inbox or the archive, whichever
/// it is in.
fn move_sources(from: &MailboxKind) -> &[MailboxKind] {
    match from {
        MailboxKind::Starred | MailboxKind::Important | MailboxKind::AllMail => {
            &[MailboxKind::Inbox, MailboxKind::Archive]
        }
        _ => std::slice::from_ref(from),
    }
}

/// The mailboxes a message is in once it has moved to `target`: out of every
/// mailbox in `sources`, into `target`, and still in everything else.
fn moved_membership(current: &[String], sources: &[String], target: &str) -> Vec<String> {
    let mut moved: Vec<String> = current
        .iter()
        .filter(|id| !sources.contains(id))
        .cloned()
        .collect();
    if !moved.iter().any(|id| id == target) {
        moved.push(target.to_owned());
    }
    moved
}

/// The mailboxes a message is in once it is archived: out of every mailbox in
/// `sources`, and still in everything else.
///
/// It only goes to `archive` if it would be in no mailbox otherwise, so that
/// labelling and archiving a message is the same as moving it.  `None` if there
/// is no archive then.
fn archived_membership(
    current: &[String],
    sources: &[String],
    archive: Option<&str>,
) -> Option<Vec<String>> {
    let mut left: Vec<String> = current
        .iter()
        .filter(|id| !sources.contains(id))
        .cloned()
        .collect();
    if left.is_empty() {
        left.push(archive?.to_owned());
    }
    Some(left)
}

/// The mailboxes a message is in once `label` is taken off it.
///
/// It has to be in one, so without any other it goes to the archive.  `None`
/// if there is none.
fn unlabelled_membership(
    current: &[String],
    label: &str,
    archive: Option<&str>,
) -> Option<Vec<String>> {
    let mut left: Vec<String> = current.iter().filter(|id| *id != label).cloned().collect();
    if left.is_empty() {
        left.push(archive?.to_owned());
    }
    Some(left)
}

/// Whether there is no talking to the server, rather than that it cannot do
/// what it was asked for.
fn is_out_of_reach(err: &JmapError) -> bool {
    match &err.0 {
        jmap_client::Error::Transport(_)
        | jmap_client::Error::Problem(_)
        | jmap_client::Error::Server(_) => true,
        // Not even JSON: the login page of a public network, for example.  An
        // answer that is, but not the one that was asked for, is the server's.
        jmap_client::Error::Parse(err) => !err.is_data(),
        jmap_client::Error::Method(method) => matches!(
            method.error(),
            MethodErrorType::ServerUnavailable | MethodErrorType::ServerPartialFail
        ),
        _ => false,
    }
}

/// Whether the server has forgotten about the state it was asked for the
/// changes since.
fn is_too_long_ago(err: &JmapError) -> bool {
    matches!(
        &err.0,
        jmap_client::Error::Method(method)
            if *method.error() == MethodErrorType::CannotCalculateChanges
    )
}

/// Whether the server turned a write down because what it was based on has
/// changed since (`ifInState`).
fn is_state_mismatch(err: &JmapError) -> bool {
    matches!(
        &err.0,
        jmap_client::Error::Method(method) if *method.error() == MethodErrorType::StateMismatch
    )
}

fn flags_changed(before: &Message, after: &Message) -> bool {
    before.status != after.status
        || before.starred != after.starred
        || before.important != after.important
        || before.answered != after.answered
        || before.forwarded != after.forwarded
        || before.draft != after.draft
        || before.has_attachments != after.has_attachments
        || before.labels != after.labels
}

/// Who `email` is from and everyone it goes to -- To, Cc and Bcc, each address
/// once -- for the envelope of its submission.
fn envelope_addresses(email: &LettreEmail) -> Result<(String, Vec<String>)> {
    let envelope = email.envelope();
    let from = envelope
        .from()
        .ok_or_else(|| anyhow!("the message has no sender"))?
        .to_string();
    let mut recipients: Vec<String> = Vec::new();
    for address in envelope.to() {
        let address = address.to_string();
        if !recipients.contains(&address) {
            recipients.push(address);
        }
    }
    Ok((from, recipients))
}

/// Describe what the copy of a sent message should look like once delivery has
/// been accepted: filed under Sent, read, and no longer a draft.
///
/// Both properties are written whole rather than patched.  A JMAP `PatchObject`
/// removes a member by setting it to `null`, and jmap-client's patch map is an
/// `AHashMap<String, bool>` that can only ever send `false` -- which RFC 8621
/// forbids as a keyword value and FastMail rejects with `invalidProperties`.
fn describe_sent_copy(update: &mut JmapEmail<JmapSet>, sent_id: Option<&str>) {
    if let Some(sent_id) = sent_id {
        update.mailbox_ids([sent_id]);
    }
    update.keywords(SENT_KEYWORDS);
}

/// Pick the `EmailSubmission/set` and the implicit `Email/set` out of what the
/// server answered, by type rather than by position.
///
/// `onSuccessUpdateEmail` earns a second method response, which is what rules
/// out jmap-client's `send_single`: it pops the *last* one, and a `SetResponse`
/// for one type parses happily from another's JSON, so the implicit update
/// arrives disguised as a submission that was never created.
fn split_submission_responses(
    responses: Vec<TaggedMethodResponse>,
) -> Result<(Option<EmailSubmissionSetResponse>, Option<EmailSetResponse>)> {
    let mut submission = None;
    let mut update = None;

    for response in responses {
        if response.is_type(Method::SetEmailSubmission) {
            submission = Some(
                response
                    .unwrap_set_email_submission()
                    .context("reading the email submission response")?,
            );
        } else if response.is_type(Method::SetEmail) {
            update = Some(
                response
                    .unwrap_set_email()
                    .context("reading the response to the message update")?,
            );
        }
    }

    Ok((submission, update))
}

/// Whether `email` is signed or encrypted with OpenPGP, by its structure or
/// by armor in its text.
fn is_protected(email: &JmapEmail) -> bool {
    fn types<'a>(part: &'a EmailBodyPart, out: &mut Vec<&'a str>, depth: usize) {
        if depth > 16 {
            return;
        }
        if let Some(ty) = part.content_type() {
            out.push(ty);
        }
        for sub in part.sub_parts().unwrap_or_default() {
            types(sub, out, depth + 1);
        }
    }
    let mut content_types = Vec::new();
    if let Some(structure) = email.body_structure() {
        types(structure, &mut content_types, 0);
    }
    let texts: Vec<&str> = email
        .text_body()
        .unwrap_or_default()
        .iter()
        .filter_map(|part| part.part_id())
        .filter_map(|id| email.body_value(id))
        .map(|value| value.value())
        .collect();
    looks_protected(&content_types, &texts)
}

/// The calendar event among the attachments, if it was sent along in full.
fn calendar_part(email: &JmapEmail) -> Option<MessageContentPart> {
    email
        .attachments()?
        .iter()
        .filter(|part| {
            part.content_type()
                .is_some_and(|ty| ty.eq_ignore_ascii_case("text/calendar"))
        })
        .filter_map(|part| email.body_value(part.part_id()?))
        .find(|value| !value.is_truncated())
        .map(|value| MessageContentPart {
            content_type: "text/calendar".to_string(),
            content: value.value().as_bytes().to_vec(),
            superseded: true,
        })
}

/// Whether some of the body is missing from what the server sent.
fn is_cut_off(email: &JmapEmail) -> bool {
    [email.text_body(), email.html_body()]
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|part| email.body_value(part.part_id()?))
        .any(|value| value.is_truncated())
}

/// The answer to the `Email/get` that opens a message.
#[derive(Deserialize)]
struct LoadedEmails {
    list: Vec<serde_json::Value>,
}

/// An email with all of its headers.
///
/// `jmap-client` has no field for the `headers` property, and takes it for a
/// malformed `header:...` one if it finds it in an email, so it is taken out
/// before the rest is read.
#[derive(Deserialize)]
#[serde(try_from = "serde_json::Value")]
struct LoadedEmail {
    email: JmapEmail,
    headers: Vec<RawHeader>,
}

/// A header the way it is written in the message, encoded and folded.
#[derive(Deserialize)]
struct RawHeader {
    name: String,
    value: String,
}

impl TryFrom<serde_json::Value> for LoadedEmail {
    type Error = serde_json::Error;

    fn try_from(mut value: serde_json::Value) -> Result<Self, Self::Error> {
        let headers = value
            .as_object_mut()
            .and_then(|email| email.remove("headers"))
            .and_then(|headers| serde_json::from_value(headers).ok())
            .unwrap_or_default();
        Ok(Self {
            email: serde_json::from_value(value)?,
            headers,
        })
    }
}

impl RawHeader {
    fn decode(&self) -> Option<(String, String)> {
        let line = format!("{}:{}", self.name, self.value);
        let (header, _) = mailparse::parse_header(line.as_bytes()).ok()?;
        Some(header_line(&header))
    }
}

fn build_message_content(email: &JmapEmail) -> Result<MessageContent> {
    let mailer = email
        .header(&email::Header::as_text("X-Mailer", false))
        .and_then(|value| match value {
            email::HeaderValue::AsText(text) => Some(text.clone()),
            email::HeaderValue::AsTextAll(list) => list.first().cloned(),
            _ => None,
        })
        .unwrap_or_default();

    let mut parts = Vec::new();

    // The server has settled which parts are the body, and in which order.  A
    // part without an alternative is in both lists; one that is in the text
    // body alone has an HTML version, which is the one to show.
    let html_parts = email.html_body().unwrap_or_default();
    let text_only: Vec<_> = email
        .text_body()
        .unwrap_or_default()
        .iter()
        .filter(|part| {
            !html_parts
                .iter()
                .any(|other| other.part_id() == part.part_id())
        })
        .collect();
    collect_parts(email, text_only, !html_parts.is_empty(), &mut parts);
    collect_parts(email, html_parts, false, &mut parts);

    // `attachments` is everything outside the text and HTML bodies, so it also
    // holds the images an HTML mail references as `cid:…`.  The server leaves
    // those out of `hasAttachment`, which is what the message list marker is
    // built from, so they are kept apart by their `inline` flag rather than
    // dropped: the marker ignores them, the save dialog does not.
    let attachments = email
        .attachments()
        .unwrap_or_default()
        .iter()
        .filter_map(|part| {
            let role = jmap_part_role(part);
            if role == PartRole::Body {
                return None;
            }
            Some(MessageAttachment {
                filename: part.name().map(|name| name.to_string()),
                mime_type: part
                    .content_type()
                    .unwrap_or("application/octet-stream")
                    .to_string(),
                size: part.size(),
                data: None,
                blob_id: part.blob_id().map(|id| id.to_string()),
                inline: role == PartRole::Inline,
                content_id: part.content_id().and_then(content_id),
            })
        })
        .collect();

    Ok(MessageContent {
        mailer,
        parts,
        attachments,
        to: recipients(email, "To", email.to()),
        cc: recipients(email, "Cc", email.cc()),
        bcc: recipients(email, "Bcc", email.bcc()),
        from: compose_addresses(email.from()),
        reply_to: compose_addresses(email.reply_to()),
        mail_followup_to: match email.header(&mail_followup_to_header()) {
            Some(email::HeaderValue::AsAddresses(addresses)) => compose_addresses(Some(addresses)),
            _ => Vec::new(),
        },
        message_id: email.message_id().and_then(|ids| ids.first()).cloned(),
        in_reply_to: email.in_reply_to().unwrap_or_default().to_vec(),
        references: email.references().unwrap_or_default().to_vec(),
        list_post: match email.header(&list_post_header()) {
            Some(email::HeaderValue::AsText(text)) => list_post_address(text),
            _ => None,
        },
        headers: Vec::new(),
        security: None,
    })
}

/// The recipients in `field`, with those a draft of Elma's has not finished.
fn recipients(
    email: &JmapEmail,
    field: &str,
    addresses: Option<&[email::EmailAddress]>,
) -> Vec<String> {
    let mut recipients = compose_addresses(addresses);
    if let Some(email::HeaderValue::AsText(text)) = email.header(&unfinished(field)) {
        recipients.push(text.trim().to_string());
    }
    recipients
}

/// [`unfinished_header`] in the form it is asked for and looked up by.
fn unfinished(field: &str) -> email::Header {
    email::Header::as_text(unfinished_header(field), false)
}

/// `Mail-Followup-To`, which JMAP has no property of its own for.  The request
/// and the lookup in its response have to name the same form.
fn mail_followup_to_header() -> email::Header {
    email::Header::as_addresses("Mail-Followup-To", false)
}

/// `List-Post`, raw: its `<mailto:...>` is taken apart by
/// [`list_post_address`], the same as for IMAP.
///
/// RFC 8621 allows the List-* headers only in raw form or as URLs, and a
/// server turns the whole `Email/get` down over any other -- which left every
/// message unopenable.
fn list_post_header() -> email::Header {
    email::Header::as_raw("List-Post", false)
}

/// `List-Id`, raw like [`list_post_header`].
fn list_id_header() -> email::Header {
    email::Header::as_raw("List-Id", false)
}

/// What a message has to meet for `query`.
///
/// The words are left to the server, which may support more than that.
fn search_conditions(query: &str) -> Vec<email::query::Filter> {
    let mut words = Vec::new();
    let mut conditions = Vec::new();
    for term in search_query::parse(query) {
        match term {
            Term::Text { text, is_quoted } => words.push(match is_quoted {
                true => format!("\"{text}\""),
                false => text.to_string(),
            }),
            Term::From(sender) => conditions.push(email::query::Filter::from(sender)),
            Term::List(id) => conditions.push(email::query::Filter::header("List-Id", Some(id))),
        }
    }
    if conditions.is_empty() {
        conditions.push(email::query::Filter::text(query));
    } else if !words.is_empty() {
        conditions.push(email::query::Filter::text(words.join(" ")));
    }
    conditions
}

/// Recipients as the compose fields take them, quoted where the name needs it
/// -- unlike [`format_address`], which writes them for display.
fn compose_addresses(addresses: Option<&[email::EmailAddress]>) -> Vec<String> {
    addresses
        .unwrap_or_default()
        .iter()
        .map(|addr| compose_address(addr.name(), addr.email()))
        .collect()
}

/// What a JMAP body part is, by the rule every backend shares.
///
/// JMAP hands the decision over ready-made: `type`, `disposition` and `cid` are
/// separate properties, so there is nothing to parse out of a header.
fn jmap_part_role(part: &EmailBodyPart) -> PartRole {
    let content_type = part.content_type().unwrap_or("application/octet-stream");

    LeafPart {
        major_type: content_type.split('/').next().unwrap_or_default(),
        has_filename: part.name().is_some_and(|name| !name.trim().is_empty()),
        disposition: part.content_disposition(),
        has_content_id: part.content_id().and_then(content_id).is_some(),
    }
    .role()
}

fn collect_parts<'a>(
    email: &JmapEmail,
    segments: impl IntoIterator<Item = &'a EmailBodyPart>,
    superseded: bool,
    parts: &mut Vec<MessageContentPart>,
) {
    for segment in segments {
        if let Some(part_id) = segment.part_id()
            && let Some(body) = email.body_value(part_id)
        {
            let content_type = segment.content_type().unwrap_or("text/plain").to_string();
            parts.push(MessageContentPart {
                content_type,
                content: body.value().as_bytes().to_vec(),
                superseded,
            });
        }
    }
}

fn kind_from_role(role: &MailboxRole) -> Option<MailboxKind> {
    match role {
        MailboxRole::Inbox => Some(MailboxKind::Inbox),
        MailboxRole::Archive => Some(MailboxKind::Archive),
        MailboxRole::Sent => Some(MailboxKind::Sent),
        MailboxRole::Drafts => Some(MailboxKind::Drafts),
        MailboxRole::Junk => Some(MailboxKind::Spam),
        MailboxRole::Trash => Some(MailboxKind::Trash),
        MailboxRole::Important => Some(MailboxKind::Important),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend::filing_cases, cache::ContentLimit};

    fn basic_auth() -> JmapAuth {
        JmapAuth::Basic {
            username: "rob@example.com".to_string(),
            password: "s3cret".to_string(),
        }
    }

    fn bearer_auth() -> JmapAuth {
        JmapAuth::Bearer {
            token: "an-api-token".to_string(),
        }
    }

    /// A configured password reaches the server as an HTTP Basic header, and a
    /// server that turns it down produces the message the status line shows.
    ///
    /// Driven through a socket on loopback rather than a stubbed HTTP layer:
    /// `jmap-client` assembles the `Authorization` header itself, so only the
    /// wire can show that the password goes out, and goes out intact.  Note that
    /// a debug build leaves a `jmap-log-*.log` behind for this, the same trace
    /// file a real session writes.
    #[test]
    fn a_password_is_sent_as_basic_authentication() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port to listen on");
        let port = listener
            .local_addr()
            .expect("the listener to know its address")
            .port();

        // One connection is all the session fetch makes; the 401 ends it there.
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("the client to connect");
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            (&stream)
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .ok();
            request
        });

        let backend = JmapBackend::new(JmapConfig {
            base_url: format!("http://127.0.0.1:{port}"),
            auth: basic_auth(),
            trusted_hosts: Vec::new(),
            username: "rob@example.com".to_string(),
            web: WebInterface::default(),
        })
        .expect("the backend to be constructed");
        let error = backend
            .load_mailbox(MailboxKind::Inbox)
            .expect_err("a server that answers 401 to have no mailboxes to hand over");
        let request = server.join().expect("the server thread to finish");

        let authorization = request
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
            .and_then(|line| line.split_once(':'))
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_else(|| panic!("the request should carry credentials:\n{request}"));
        assert_eq!(
            authorization, "Basic cm9iQGV4YW1wbGUuY29tOnMzY3JldA==",
            "base64 of rob@example.com:s3cret"
        );
        assert!(
            request.starts_with("GET /.well-known/jmap "),
            "the session object is what gets fetched: {request}"
        );

        let message = format!("{error:#}");
        assert!(
            message.contains("rejected the password for rob@example.com"),
            "{message}"
        );
    }

    /// The session object of a server at `base` whose mail lives in account
    /// `u1` -- and which, like FastMail, names other primary accounts besides,
    /// for capabilities that are not about mail.
    fn fake_session(base: &str) -> serde_json::Value {
        serde_json::json!({
            "capabilities": {
                "urn:ietf:params:jmap:core": {
                    "maxSizeUpload": 50_000_000,
                    "maxConcurrentUpload": 4,
                    "maxSizeRequest": 10_000_000,
                    "maxConcurrentRequests": 4,
                    "maxCallsInRequest": 16,
                    "maxObjectsInGet": 500,
                    "maxObjectsInSet": 500,
                    "collationAlgorithms": []
                },
                "urn:ietf:params:jmap:mail": {},
                "urn:ietf:params:jmap:submission": {},
                "urn:ietf:params:jmap:contacts": {},
                "urn:ietf:params:jmap:calendars": {},
                "urn:ietf:params:jmap:principals": {}
            },
            "accounts": {
                "u1": {
                    "name": "rob@example.com",
                    "isPersonal": true,
                    "isReadOnly": false,
                    "accountCapabilities": {}
                },
                "c1": {
                    "name": "rob@example.com",
                    "isPersonal": true,
                    "isReadOnly": false,
                    "accountCapabilities": {}
                }
            },
            "primaryAccounts": {
                "urn:ietf:params:jmap:contacts": "c1",
                "urn:ietf:params:jmap:calendars": "c1",
                "urn:ietf:params:jmap:principals": "c1",
                "urn:ietf:params:jmap:mail": "u1",
                "urn:ietf:params:jmap:submission": "u1"
            },
            "username": "rob@example.com",
            "apiUrl": format!("{base}/api"),
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}/{{name}}?type={{type}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}/"),
            "eventSourceUrl": format!("{base}/events?types={{types}}&closeafter={{closeafter}}&ping={{ping}}"),
            "state": "session-1"
        })
    }

    /// Requests go to the mail account, not to whichever primary account the
    /// session happens to list first.
    #[test]
    fn the_mail_account_is_the_one_requests_go_to() {
        let session: Session = serde_json::from_value(fake_session("http://127.0.0.1"))
            .expect("the session object to parse");
        assert_eq!(mail_account(&session), Some("u1"));

        let without_mail: Session = serde_json::from_value({
            let mut session = fake_session("http://127.0.0.1");
            session["primaryAccounts"]
                .as_object_mut()
                .expect("primary accounts")
                .remove("urn:ietf:params:jmap:mail");
            session
        })
        .expect("the session object to parse");
        assert_eq!(mail_account(&without_mail), None);
    }

    fn identity(id: &str, email: &str) -> IdentityInfo {
        IdentityInfo {
            id: id.to_string(),
            email: email.to_string(),
            name: None,
            signature: None,
        }
    }

    /// FastMail lists aliases and other domains next to the account's own
    /// address, and the own address need not come first.
    #[test]
    fn mail_goes_out_as_the_configured_address() {
        let identities = vec![
            identity("i1", "postmaster@lillack.net"),
            identity("i2", "Rob@Lillack.net"),
            identity("i3", "rob@example.com"),
        ];
        let chosen = choose_identity(identities, "rob@lillack.net", "rob@lillack.net")
            .expect("an identity to be chosen");
        assert_eq!(
            chosen.id, "i2",
            "the address the account is configured with, in any case"
        );
    }

    #[test]
    fn the_session_username_stands_in_for_a_username_that_is_no_address() {
        let identities = vec![
            identity("i1", "postmaster@lillack.net"),
            identity("i2", "rob@lillack.net"),
        ];
        let chosen = choose_identity(identities, "rob", "rob@lillack.net")
            .expect("an identity to be chosen");
        assert_eq!(chosen.id, "i2");
    }

    #[test]
    fn without_a_matching_identity_the_first_is_used() {
        let identities = vec![
            identity("i1", "postmaster@lillack.net"),
            identity("i2", "info@lillack.net"),
        ];
        let chosen = choose_identity(identities, "rob@lillack.net", "rob@lillack.net")
            .expect("an identity to be chosen");
        assert_eq!(chosen.id, "i1");

        assert!(choose_identity(Vec::new(), "rob@lillack.net", "rob@lillack.net").is_none());
    }

    /// One request as [`fake_jmap_server`] saw it.
    #[derive(Debug)]
    struct SeenRequest {
        /// `GET /.well-known/jmap`, `POST /api`, ...
        line: String,
        authorization: Option<String>,
        body: String,
    }

    /// A JMAP server on loopback that knows just enough to be connected to: the
    /// session object, an empty mailbox list and no identities.  It doubles as
    /// an OAuth token endpoint, handing out `token-1`, `token-2`, ... with a
    /// lifetime short enough that every one of them is due for renewal at once.
    ///
    /// Answers `requests` requests and hands back what they were.  The first
    /// `refused_sessions` fetches of the session object are answered `401`, the
    /// way a server answers a token it has withdrawn.
    ///
    /// A request that does not come within ten seconds ends the serving early,
    /// so a client that never makes it fails its test rather than hanging it.
    fn fake_jmap_server(
        requests: usize,
        refused_sessions: usize,
    ) -> (u16, std::thread::JoinHandle<Vec<SeenRequest>>) {
        fake_jmap_server_with(requests, refused_sessions, |_, _| None)
    }

    /// [`fake_jmap_server`] with more to say: `answer` gets the request line
    /// and body of every request, and what it returns is sent as it is.
    fn fake_jmap_server_with(
        requests: usize,
        refused_sessions: usize,
        mut answer: impl FnMut(&str, &str) -> Option<String> + Send + 'static,
    ) -> (u16, std::thread::JoinHandle<Vec<SeenRequest>>) {
        use std::io::{BufRead, BufReader, ErrorKind, Read, Write};

        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port to listen on");
        listener
            .set_nonblocking(true)
            .expect("a listener that can give up");
        let port = listener.local_addr().expect("an address").port();
        let base = format!("http://127.0.0.1:{port}");

        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut tokens_issued = 0;
            let mut sessions_refused = 0;
            for _ in 0..requests {
                let deadline = Instant::now() + Duration::from_secs(10);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break Some(stream),
                        Err(err)
                            if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break None,
                    }
                };
                let Some(stream) = stream else {
                    break;
                };
                // Windows hands the listener's non-blocking mode on to what it
                // accepts.
                stream
                    .set_nonblocking(false)
                    .expect("a blocking connection");
                let mut reader = BufReader::new(&stream);

                // A backend that is quitting may hang up at any point.
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut authorization = None;
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    let (name, value) = header.split_once(':').unwrap_or((&header, ""));
                    match name.to_ascii_lowercase().as_str() {
                        "authorization" => authorization = Some(value.trim().to_string()),
                        "content-length" => length = value.trim().parse().unwrap_or(0),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let body = String::from_utf8_lossy(&body).to_string();

                let refused = line.starts_with("GET /.well-known/jmap ")
                    && sessions_refused < refused_sessions;
                let payload = if refused {
                    sessions_refused += 1;
                    String::new()
                } else if let Some(payload) = answer(&line, &body) {
                    payload
                } else if line.starts_with("GET /.well-known/jmap ") {
                    fake_session(&base).to_string()
                } else if line.starts_with("POST /token ") {
                    tokens_issued += 1;
                    serde_json::json!({
                        "access_token": format!("token-{tokens_issued}"),
                        "refresh_token": format!("refresh-{tokens_issued}"),
                        "expires_in": 1
                    })
                    .to_string()
                } else {
                    let method = ["Mailbox/get", "Identity/get"]
                        .into_iter()
                        .find(|method| body.contains(method))
                        .unwrap_or_else(|| panic!("an unexpected request: {line} {body}"));
                    // Only the mail account holds mail, as on FastMail.
                    let answer = if body.contains("\"accountId\":\"u1\"") {
                        // An address, an alias and a whole domain to send as.
                        let list = if method == "Identity/get" {
                            serde_json::json!([
                                {"id": "i1", "email": "rob@example.com", "name": "Rob",
                                 "htmlSignature": "<b>Rob</b>", "textSignature": "Rob"},
                                {"id": "i2", "email": "robert@example.org", "name": "Rob"},
                                {"id": "i3", "email": "*@example.net", "name": "Rob"},
                            ])
                        } else {
                            serde_json::json!([])
                        };
                        serde_json::json!([method, {
                            "accountId": "u1",
                            "state": "1",
                            "list": list,
                            "notFound": []
                        }, "s0"])
                    } else {
                        serde_json::json!(["error", { "type": "accountNotSupportedByMethod" }, "s0"])
                    };
                    serde_json::json!({
                        "sessionState": "session-1",
                        "methodResponses": [answer]
                    })
                    .to_string()
                };

                let response = if refused {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    )
                };
                let _ = (&stream).write_all(response.as_bytes());
                seen.push(SeenRequest {
                    line: line.trim_end().to_string(),
                    authorization,
                    body,
                });
            }
            seen
        });

        (port, server)
    }

    /// An account on the fake server at `port`.
    fn backend_at(port: u16) -> JmapBackend {
        JmapBackend::new(JmapConfig {
            base_url: format!("http://127.0.0.1:{port}"),
            auth: bearer_auth(),
            trusted_hosts: Vec::new(),
            username: "rob@example.com".to_string(),
            web: WebInterface::default(),
        })
        .expect("the backend to be constructed")
    }

    /// A connection that did not survive standby does not say so.
    #[test]
    fn standby_is_noticed_right_away() {
        let (port, server) = fake_jmap_server_with(3, 0, |_, _| None);
        let backend = backend_at(port);
        let inner = backend.inner().expect("the connection to succeed");
        server.join().expect("the server thread to finish");
        let cancel = AtomicBool::new(false);
        let silence = || Some((futures::stream::pending().boxed(), Instant::now()));
        let mut stream = EventStream {
            events: silence(),
            ..EventStream::default()
        };
        let evening = OffsetDateTime::UNIX_EPOCH;
        let clock_at = |time| clock::freeze(time, Duration::ZERO);
        clock_at(evening);
        inner.runtime.block_on(async {
            let refresh = inner.wait_for_change(&mut stream, &cancel);
            let awake = tokio::time::timeout(Duration::from_millis(1500), refresh).await;
            assert!(awake.is_err(), "nothing has happened");

            let asleep = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                clock_at(evening + Duration::from_secs(8 * 60 * 60));
            };
            let refresh = inner.wait_for_change(&mut stream, &cancel);
            let refresh = tokio::time::timeout(Duration::from_secs(10), refresh);
            let (refresh, ()) = tokio::join!(refresh, asleep);
            assert_eq!(refresh, Ok(true));
        });
        assert!(stream.events.is_none(), "it is not to be relied upon");
        assert!(stream.retry_at.is_none(), "there is a new one soon");
    }

    /// jmap-client goes by the defaults of reqwest, which are up to the features
    /// it is built with.  Without the one for the system's certificates, the
    /// setting used here does not exist.
    #[test]
    fn the_http_client_is_built_to_trust_the_system() {
        reqwest::Client::builder()
            .tls_built_in_native_certs(true)
            .build()
            .expect("a client");
    }

    /// A stream that announces something is worth a refresh each time; without
    /// one, the server is polled, and asked for a stream again later.
    #[test]
    fn a_change_the_server_announces_is_not_waited_for() {
        // To connect, and for the stream.
        let (port, server) = fake_jmap_server_with(4, 0, |line, _| {
            line.starts_with("GET /events").then(|| {
                let change = "event: state\ndata: {\"@type\":\"StateChange\",\
                              \"changed\":{\"u1\":{\"Email\":\"s2\"}}}\n\n";
                format!(": hello\n\nevent: ping\ndata: {{\"interval\":60}}\n\n{change}{change}")
            })
        });
        let backend = backend_at(port);
        let inner = backend.inner().expect("the connection to succeed");
        let cancel = AtomicBool::new(false);
        let mut stream = EventStream::default();
        let waited = Instant::now();
        inner.runtime.block_on(async {
            assert!(inner.wait_for_change(&mut stream, &cancel).await);
            assert!(stream.events.is_some(), "the stream is open");
            assert!(inner.wait_for_change(&mut stream, &cancel).await);
            assert!(waited.elapsed() < EVENT_IDLE_POLL / 2);

            // The server has hung up right away, so this one waits.
            let third = inner.wait_for_change(&mut stream, &cancel);
            let third = tokio::time::timeout(Duration::from_millis(100), third).await;
            assert!(third.is_err());
            assert!(stream.events.is_none());
            assert!(stream.retry_at.is_some_and(|at| at > Instant::now()));

            cancel.store(true, AtomicOrdering::SeqCst);
            assert!(!inner.wait_for_change(&mut stream, &cancel).await);
        });
        let seen = server.join().expect("the server thread to finish");
        assert!(
            seen[3].line.contains("types=Email&closeafter=no&ping=60"),
            "{}",
            seen[3].line
        );
    }

    #[test]
    fn a_web_address_is_made_from_what_the_server_knows() {
        // Session, mailboxes and identity to connect, and the message.
        let (port, server) = fake_jmap_server_with(4, 0, |_, body| {
            if body.contains("\"Mailbox/get\"") {
                return Some(drafts_and_sent());
            }
            body.contains("\"threadId\"").then(|| {
                method_responses(&[(
                    "Email/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "2", "notFound": [],
                        "list": [{
                            "id": "M1", "threadId": "T1", "messageId": ["1@example.com"]
                        }]
                    }),
                )])
            })
        });
        let mut backend = backend_at(port);
        let sent = MailboxKind::Sent;
        assert!(!backend.has_web_interface());
        assert_eq!(backend.web_url(sent, None).unwrap(), None);

        let address = |text| Some(WebAddress::parse(text).expect("an address"));
        backend.config.web = WebInterface {
            message: address("https://example.com/{folder_id}/{thread_id}.{email_id}/{message_id}"),
            folder: address("https://example.com/{folder}/"),
        };
        assert_eq!(
            backend.web_url(sent, None).unwrap().as_deref(),
            Some("https://example.com/Sent/")
        );
        // The server has none that is starred.
        assert_eq!(backend.web_url(MailboxKind::Starred, None).unwrap(), None);

        let inner = backend.inner().expect("the connection to succeed");
        inner.runtime.block_on(async {
            let mut state = inner.state.lock().await;
            state.messages.insert(1, stored(1, fetched(1)));
        });
        assert_eq!(
            backend.web_url(sent, Some(1)).unwrap().as_deref(),
            Some("https://example.com/sent/T1.M1/1%40example.com")
        );
        server.join().expect("the server thread to finish");
    }

    /// A response carrying `answers`, each a method name and its arguments.
    fn method_responses(answers: &[(&str, serde_json::Value)]) -> String {
        let answers: Vec<_> = answers
            .iter()
            .map(|(method, arguments)| serde_json::json!([method, arguments, "s0"]))
            .collect();
        serde_json::json!({ "sessionState": "session-1", "methodResponses": answers }).to_string()
    }

    /// An account with an inbox and an archive, whose emails can change.
    #[derive(Default)]
    struct FakeMail {
        /// The number, the keyword if there is one, and the mailbox of every
        /// email.  The higher the number, the newer it is.
        emails: std::collections::BTreeMap<u32, (Option<&'static str>, &'static str)>,
        /// The emails that have changed.  Their number is the state.
        changes: Vec<u32>,
        /// Changes before that one are forgotten.
        forgotten: usize,
        /// How many changes to report at once, if that is limited.
        max_changes: Option<usize>,
        /// What to say to `Email/changes` instead of answering it.
        changes_error: Option<&'static str>,
        /// Report that there are changes, but not which.
        is_stuck: bool,
        /// Somebody else answers instead of the server when asked for changes.
        is_captive: bool,
        /// Every method that was called, with the number of ids it was given.
        calls: Vec<(String, usize)>,
        /// How many emails may be asked for at once, if that is limited, and the
        /// port the server listens on.
        max_in_get: Option<usize>,
        port: u16,
        /// How many ids every `Email/query` past the first page asked for.
        limits: Vec<u64>,
    }

    type SharedMail = Arc<Mutex<FakeMail>>;

    impl FakeMail {
        fn with(numbers: impl IntoIterator<Item = u32>) -> SharedMail {
            let emails = numbers.into_iter().map(|number| (number, (None, "inbox")));
            Arc::new(Mutex::new(Self {
                emails: emails.collect(),
                ..Self::default()
            }))
        }

        fn set(&mut self, number: u32, keyword: Option<&'static str>, mailbox: &'static str) {
            self.emails.insert(number, (keyword, mailbox));
            self.changes.push(number);
        }

        fn destroy(&mut self, number: u32) {
            self.emails.remove(&number);
            self.changes.push(number);
        }

        /// How many emails were fetched for the list since the last call.
        fn take_fetched(&mut self) -> usize {
            let calls = std::mem::take(&mut self.calls);
            let gets = calls.iter().filter(|(method, _)| method == "Email/get");
            gets.map(|(_, ids)| ids).sum()
        }

        fn call(&mut self, method: &str, arguments: &serde_json::Value) -> serde_json::Value {
            let mut ids = arguments["ids"].as_array().cloned().unwrap_or_default();
            // There is but one thread.
            if arguments["#ids"]["path"] == "/list/*/emailIds" {
                let all = self.emails.keys();
                ids = all.map(|number| format!("M{number}").into()).collect();
            }
            self.calls.push((method.to_string(), ids.len()));
            let state = self.changes.len().to_string();
            let error = |kind: &str| serde_json::json!(["error", { "type": kind }]);
            let answer = match method {
                "Mailbox/get" => serde_json::json!({
                    "accountId": "u1", "state": "1", "notFound": [],
                    "list": [
                        {"id": "inbox", "name": "Inbox", "role": "inbox"},
                        {"id": "archive", "name": "Archive", "role": "archive"},
                    ]
                }),
                "Identity/get" => serde_json::json!({
                    "accountId": "u1", "state": "1", "notFound": [],
                    "list": [{"id": "i1", "email": "rob@example.com", "name": "Rob"}]
                }),
                "Email/query" => {
                    let mailbox = arguments["filter"]["inMailbox"].as_str();
                    let matching = self.emails.iter().rev();
                    let matching: Vec<_> = matching
                        .filter(|(_, (_, it))| Some(*it) == mailbox)
                        .map(|(number, _)| format!("M{number}"))
                        .collect();
                    let position = arguments["position"].as_u64().unwrap_or(0) as usize;
                    // Servers have a limit of their own.
                    let limit = arguments["limit"].as_u64().unwrap();
                    if position > 0 {
                        self.limits.push(limit);
                    }
                    let limit = limit.min(500) as usize;
                    let ids: Vec<_> = matching.iter().skip(position).take(limit).collect();
                    serde_json::json!({
                        "accountId": "u1", "queryState": state, "canCalculateChanges": false,
                        "position": position, "total": matching.len(), "ids": ids
                    })
                }
                "Email/changes" => {
                    if let Some(kind) = self.changes_error {
                        return error(kind);
                    }
                    let since = arguments["sinceState"].as_str().unwrap();
                    let start: usize = since.parse().unwrap();
                    if start < self.forgotten {
                        return error("cannotCalculateChanges");
                    }
                    let end = self.max_changes.map_or(self.changes.len(), |max| {
                        self.changes.len().min(start + max)
                    });
                    let end = if self.is_stuck { start } else { end };
                    let changed: HashSet<u32> = self.changes[start..end].iter().copied().collect();
                    let (updated, destroyed): (Vec<_>, Vec<_>) = changed
                        .into_iter()
                        .partition(|number| self.emails.contains_key(number));
                    let ids = |numbers: Vec<u32>| -> Vec<String> {
                        numbers.iter().map(|it| format!("M{it}")).collect()
                    };
                    serde_json::json!({
                        "accountId": "u1", "oldState": since, "newState": end.to_string(),
                        "hasMoreChanges": self.is_stuck || end < self.changes.len(),
                        "created": [], "updated": ids(updated), "destroyed": ids(destroyed)
                    })
                }
                "Thread/get" => {
                    let ids = self.emails.keys().map(|number| format!("M{number}"));
                    serde_json::json!({
                        "accountId": "u1", "state": state, "notFound": [],
                        "list": [{"id": "T1", "emailIds": ids.collect::<Vec<_>>()}]
                    })
                }
                "Email/get" => {
                    if self.max_in_get.is_some_and(|max| ids.len() > max) {
                        return error("requestTooLarge");
                    }
                    let mut list = Vec::new();
                    for id in &ids {
                        let id = id.as_str().unwrap();
                        let number: u32 = id[1..].parse().unwrap();
                        let Some((keyword, mailbox)) = self.emails.get(&number) else {
                            continue;
                        };
                        let keywords: HashMap<_, _> = keyword.iter().map(|it| (it, true)).collect();
                        let mut email = serde_json::json!({
                            "id": id,
                            "blobId": format!("B{number}"),
                            "from": [{"name": "Ada", "email": "ada@example.com"}],
                            "to": [{"name": null, "email": "rob@example.com"}],
                            "subject": format!("Subject {number}"),
                            "receivedAt": format!("2026-01-01T{:02}:{:02}:{:02}Z",
                                number / 3600, number / 60 % 60, number % 60),
                            "size": 100,
                            "mailboxIds": {*mailbox: true},
                            "keywords": keywords,
                            "hasAttachment": false,
                            "bodyValues": {"1": {"value": format!("Body {number}")}},
                            "textBody": [{"partId": "1", "type": "text/plain"}],
                            "htmlBody": [{"partId": "1", "type": "text/plain"}],
                            "attachments": [{
                                "partId": "2", "blobId": format!("A{number}"), "size": 9,
                                "type": "text/plain", "name": "a.txt",
                                "disposition": "attachment"
                            }],
                        });
                        let properties = arguments["properties"].as_array().unwrap();
                        for (property, of) in [("messageId", ""), ("references", "root")] {
                            if properties.iter().any(|it| it == property) {
                                email[property] =
                                    serde_json::json!([format!("{of}{number}@example.com")]);
                            }
                        }
                        list.push(email);
                    }
                    serde_json::json!({
                        "accountId": "u1", "state": state, "list": list, "notFound": []
                    })
                }
                _ => return error("unknownMethod"),
            };
            serde_json::json!([method, answer])
        }

        fn answer(&mut self, line: &str, body: &str) -> Option<String> {
            if line.contains("/download/") {
                self.calls.push(("download".to_string(), 1));
                return Some(format!(
                    "Content of {}",
                    line.split('/').nth(3).unwrap_or("")
                ));
            }
            if line.starts_with("GET /events") {
                return Some(String::new());
            }
            if let Some(max) = self.max_in_get
                && line.starts_with("GET /.well-known/jmap ")
            {
                let mut session = fake_session(&format!("http://127.0.0.1:{}", self.port));
                session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInGet"] =
                    max.into();
                return Some(session.to_string());
            }
            if self.is_captive && body.contains("Email/changes") {
                return Some("<html><body>Welcome to our hotel!</body></html>".to_string());
            }
            let request: serde_json::Value = serde_json::from_str(body).ok()?;
            let calls = request["methodCalls"].as_array()?;
            let answers: Vec<_> = calls
                .iter()
                .map(|call| {
                    let mut answer = self.call(call[0].as_str().unwrap(), &call[1]);
                    answer.as_array_mut().unwrap().push(call[2].clone());
                    answer
                })
                .collect();
            Some(
                serde_json::json!({ "sessionState": "session-1", "methodResponses": answers })
                    .to_string(),
            )
        }
    }

    /// A server for `mail`, for as long as there is something to do.
    fn serve(mail: &SharedMail) -> u16 {
        let this = Arc::clone(mail);
        let answer = move |line: &str, body: &str| this.lock().unwrap().answer(line, body);
        let port = fake_jmap_server_with(usize::MAX, 0, answer).0;
        mail.lock().unwrap().port = port;
        port
    }

    /// Open the inbox of the account at `port` with a cache in `folder`, and
    /// wait until all of it is there.
    fn open_with_cache(
        port: u16,
        folder: &std::path::Path,
        limit: ContentLimit,
    ) -> (JmapBackend, Vec<Message>, mpsc::Receiver<BackendEvent>) {
        let cache = Cache::new(folder.to_path_buf(), true, limit);
        let backend = backend_at(port).with_cache(&cache);
        let (snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        let mut messages = snapshot.messages;
        while messages.len() < snapshot.total {
            match events.recv_timeout(Duration::from_secs(10)).expect("more") {
                BackendEvent::NewMessage(message) => messages.push(message),
                BackendEvent::CacheTrouble(trouble) => panic!("{trouble}"),
                _ => {}
            }
        }
        messages.sort_by_key(|message| message.seq);
        (backend, messages, events)
    }

    fn quit(backend: JmapBackend) {
        let inner = backend.inner().expect("a connection");
        inner.runtime.block_on(async {
            inner.stop_backfill().await;
            if let Some(cancel) = inner.event_cancel.lock().await.take() {
                cancel.store(true, AtomicOrdering::SeqCst);
            }
            if let Some(handle) = inner.event_handle.lock().await.take() {
                handle.abort();
                let _ = handle.await;
            }
        });
        inner.runtime.block_on(inner.stop_backfill());
    }

    /// Whether `messages` are the inbox of `mail`.
    fn assert_listed(mail: &SharedMail, messages: &[Message]) {
        let mail = mail.lock().unwrap();
        let expected: Vec<_> = mail
            .emails
            .iter()
            .filter(|(_, (_, mailbox))| *mailbox == "inbox")
            .zip(1..)
            .map(|((number, (keyword, _)), seq)| {
                let is_read = *keyword == Some("$seen");
                let thread = ThreadIds {
                    id: Some(format!("{number}@example.com")),
                    ancestors: vec![format!("root{number}@example.com")],
                };
                (seq, format!("Subject {number}"), is_read, thread)
            })
            .collect();
        let listed: Vec<_> = messages
            .iter()
            .map(|message| {
                assert_eq!(message.sender, "Ada <ada@example.com>");
                let is_read = message.status == MessageStatus::Read;
                let thread = message.thread.clone();
                (message.seq, message.subject.clone(), is_read, thread)
            })
            .collect();
        assert_eq!(listed, expected);
    }

    fn cache_trouble(events: &mpsc::Receiver<BackendEvent>) -> Option<String> {
        events.try_iter().find_map(|event| match event {
            BackendEvent::CacheTrouble(message) => Some(message),
            _ => None,
        })
    }

    /// Everything that can happen to a mailbox while Elma is not running.
    #[test]
    fn a_cached_mailbox_opens_as_it_is_on_the_server() {
        for max_changes in [None, Some(2)] {
            let folder = tempfile::tempdir().unwrap();
            let mail = FakeMail::with(1..=700);
            mail.lock().unwrap().max_changes = max_changes;
            let port = serve(&mail);
            let open = || {
                let (backend, messages, events) =
                    open_with_cache(port, folder.path(), ContentLimit::Nothing);
                assert_listed(&mail, &messages);
                assert_eq!(cache_trouble(&events), None);
                quit(backend);
                mail.lock().unwrap().take_fetched()
            };
            assert!(open() >= 700, "nothing is known yet");
            assert_eq!(open(), 128, "but for the check, all is known");

            {
                let mut mail = mail.lock().unwrap();
                mail.set(3, Some("$seen"), "inbox");
                mail.set(699, Some("$seen"), "inbox");
                mail.set(4, None, "archive");
                mail.set(698, None, "archive");
                mail.destroy(5);
                mail.destroy(697);
                mail.set(701, None, "inbox");
                mail.set(702, Some("$seen"), "inbox");
            }
            let fetched = open();
            assert!((128..=140).contains(&fetched), "{fetched}");
            assert_eq!(open(), 128);

            // So long that the server does not know any more.
            {
                let mut mail = mail.lock().unwrap();
                mail.set(10, Some("$seen"), "inbox");
                mail.forgotten = mail.changes.len();
            }
            assert!(open() >= 698);
            assert_eq!(open(), 128);
        }
    }

    /// It refuses to answer otherwise.
    #[test]
    fn the_server_is_not_asked_for_more_than_it_allows() {
        let folder = tempfile::tempdir().unwrap();
        let mail = FakeMail::with(1..=230);
        {
            let mut mail = mail.lock().unwrap();
            mail.max_in_get = Some(50);
            for number in 1..=60 {
                mail.set(number, None, "archive");
            }
        }
        let port = serve(&mail);
        for _ in 0..2 {
            let (backend, messages, events) =
                open_with_cache(port, folder.path(), ContentLimit::Nothing);
            assert_listed(&mail, &messages);
            assert_eq!(cache_trouble(&events), None);
            let thread = backend.load_thread(messages[0].id).expect("the thread");
            assert_eq!(thread.len(), 230);

            // Most of the list changes at once.
            for number in 61..=200 {
                mail.lock().unwrap().set(number, Some("$seen"), "inbox");
            }
            let inner = backend.inner().expect("a connection");
            let refresh = inner.refresh_current_mailbox();
            inner.runtime.block_on(refresh).expect("a refresh");
            drop(inner);
            quit(backend);
        }

        // Emails from another folder are looked at along with the first ones.
        let folder = tempfile::tempdir().unwrap();
        let (backend, ..) = open_with_cache(port, folder.path(), ContentLimit::Nothing);
        quit(backend);
        let cache = Cache::new(folder.path().to_path_buf(), true, ContentLimit::Nothing);
        let backend = backend_at(port).with_cache(&cache);
        let archive = backend.load_mailbox(MailboxKind::Archive);
        let (snapshot, events) = archive.expect("the archive");
        assert_eq!((snapshot.messages.len(), snapshot.total), (50, 60));
        assert_eq!(cache_trouble(&events), None);
        quit(backend);
    }

    #[test]
    fn many_ids_are_only_asked_for_if_the_emails_are_cached() {
        let folder = tempfile::tempdir().unwrap();
        let mail = FakeMail::with(1..=700);
        let port = serve(&mail);
        let open = || {
            let (backend, _messages, _events) =
                open_with_cache(port, folder.path(), ContentLimit::Nothing);
            quit(backend);
            std::mem::take(&mut mail.lock().unwrap().limits)
        };
        assert_eq!(open()[0], 128);
        assert_eq!(open()[0], 4096);
    }

    /// Without the cache, only the newest messages were looked at again.
    #[test]
    fn a_change_further_down_the_list_is_noticed() {
        for is_forgotten in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let mail = FakeMail::with(1..=300);
            let port = serve(&mail);
            let (backend, messages, events) =
                open_with_cache(port, folder.path(), ContentLimit::Nothing);
            let inner = backend.inner().expect("a connection");
            {
                let mut mail = mail.lock().unwrap();
                mail.set(20, Some("$seen"), "inbox");
                mail.set(30, None, "archive");
                mail.destroy(40);
                mail.set(299, Some("$seen"), "inbox");
                if is_forgotten {
                    mail.forgotten = mail.changes.len();
                }
            }
            let refreshed = inner.runtime.block_on(inner.refresh_current_mailbox());
            refreshed.expect("a refresh");

            let mut messages = messages;
            for event in events.try_iter() {
                match event {
                    BackendEvent::MessageDeleted(id) => {
                        messages.retain(|message| message.id != id);
                        for (message, seq) in messages.iter_mut().zip(1..) {
                            message.seq = seq;
                        }
                    }
                    BackendEvent::MessageFlagsChanged(changed) => {
                        let index = changed.seq as usize - 1;
                        assert_eq!(messages[index].id, changed.id);
                        messages[index] = changed;
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_listed(&mail, &messages);
            quit(backend);
        }
    }

    /// Whatever a server does wrong, the list is right, and the user is told.
    #[test]
    fn a_server_that_cannot_be_relied_upon_is_not_cached() {
        type Change = fn(&mut FakeMail);
        let cases: [(&str, bool, Change); 4] = [
            ("the server does not report all changes", true, |mail| {
                mail.emails.insert(290, (Some("$seen"), "inbox"));
            }),
            ("the server does not say what has changed", true, |mail| {
                mail.set(3, Some("$seen"), "inbox");
                mail.is_stuck = true;
            }),
            (
                "the server does not say what has changed (",
                false,
                |mail| {
                    mail.set(3, Some("$seen"), "inbox");
                    mail.changes_error = Some("unknownMethod");
                },
            ),
            (
                "the server does not say what has changed (",
                false,
                |mail| {
                    mail.set(3, Some("$seen"), "inbox");
                    mail.changes_error = Some("serverFail");
                },
            ),
        ];
        for (reason, is_emptied, change) in cases {
            let folder = tempfile::tempdir().unwrap();
            let mail = FakeMail::with(1..=300);
            let port = serve(&mail);
            quit(open_with_cache(port, folder.path(), ContentLimit::Everything).0);

            change(&mut mail.lock().unwrap());
            let cache = Cache::new(folder.path().to_path_buf(), true, ContentLimit::Everything);
            let backend = backend_at(port).with_cache(&cache);
            let (snapshot, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
            let mut messages = snapshot.messages;
            let mut troubles = Vec::new();
            while messages.len() < 300 || troubles.is_empty() {
                match events.recv_timeout(Duration::from_secs(10)).expect("more") {
                    BackendEvent::NewMessage(message) => messages.push(message),
                    BackendEvent::CacheTrouble(trouble) => troubles.push(trouble),
                    _ => {}
                }
            }
            messages.sort_by_key(|message| message.seq);
            assert_listed(&mail, &messages);
            assert!(troubles[0].contains(reason), "{troubles:?}");
            let inner = backend.inner().expect("a connection");
            let refreshed = inner.runtime.block_on(inner.refresh_current_mailbox());
            refreshed.expect("a refresh");
            assert_eq!(cache_trouble(&events), None, "once is enough");
            drop(inner);
            quit(backend);

            let account = cache.account(
                "rob@example.com",
                &["jmap", &format!("http://127.0.0.1:{port}"), "u1"],
            );
            assert_eq!(account.state().is_none(), is_emptied, "{reason}");
        }
    }

    /// However many emails are new, some that are known are looked at.
    #[test]
    fn new_mail_does_not_keep_a_server_from_being_checked() {
        let folder = tempfile::tempdir().unwrap();
        let mail = FakeMail::with(1..=100);
        let port = serve(&mail);
        quit(open_with_cache(port, folder.path(), ContentLimit::Nothing).0);
        {
            let mut mail = mail.lock().unwrap();
            for number in 101..=300 {
                mail.set(number, None, "inbox");
            }
            for (_, (keyword, _)) in mail.emails.range_mut(..=100) {
                *keyword = Some("$seen");
            }
        }
        let cache = Cache::new(folder.path().to_path_buf(), true, ContentLimit::Nothing);
        let backend = backend_at(port).with_cache(&cache);
        let (_, events) = backend.load_mailbox(MailboxKind::Inbox).expect("the inbox");
        let trouble = cache_trouble(&events).expect("the user to be told");
        assert!(
            trouble.contains("the server does not report all changes"),
            "{trouble}"
        );
        quit(backend);
    }

    /// The other mailboxes may have changed.
    #[test]
    fn an_empty_mailbox_brings_the_cache_up_to_date_as_well() {
        let folder = tempfile::tempdir().unwrap();
        let mail = FakeMail::with(1..=3);
        let port = serve(&mail);
        let open = || open_with_cache(port, folder.path(), ContentLimit::Everything);
        let (backend, messages, _events) = open();
        backend.load_message(messages[2].id).expect("a message");
        quit(backend);
        {
            let mut mail = mail.lock().unwrap();
            mail.set(1, None, "archive");
            mail.set(2, None, "archive");
            mail.destroy(3);
        }
        let (backend, messages, events) = open();
        assert!(messages.is_empty());
        assert_eq!(cache_trouble(&events), None);
        let inner = backend.inner().expect("a connection");
        let cache = inner.header_cache().expect("a cache");
        assert_eq!(cache.state().as_deref(), Some("3"));
        let accounts = std::fs::read_dir(folder.path().join("content")).unwrap();
        let left: usize = accounts
            .flatten()
            .map(|account| std::fs::read_dir(account.path()).unwrap().count())
            .sum();
        assert_eq!(left, 0);
        drop(inner);
        quit(backend);
    }

    /// That says nothing about the cache.
    #[test]
    fn a_server_that_cannot_be_reached_for_a_while_stays_cached() {
        type Change = fn(&mut FakeMail);
        let cases: [Change; 3] = [
            |mail| mail.is_captive = true,
            |mail| mail.changes_error = Some("serverUnavailable"),
            |mail| mail.changes_error = Some("serverPartialFail"),
        ];
        for change in cases {
            let folder = tempfile::tempdir().unwrap();
            let mail = FakeMail::with(1..=5);
            let port = serve(&mail);
            let (backend, _, events) =
                open_with_cache(port, folder.path(), ContentLimit::Everything);
            let inner = backend.inner().expect("a connection");
            let refresh = || inner.runtime.block_on(inner.refresh_current_mailbox());
            change(&mut mail.lock().unwrap());
            refresh().expect_err("no answer");
            {
                let mut mail = mail.lock().unwrap();
                mail.is_captive = false;
                mail.changes_error = None;
                mail.set(2, Some("$seen"), "inbox");
            }
            refresh().expect("an answer");
            assert_eq!(cache_trouble(&events), None);
            let cache = inner.header_cache().expect("a cache");
            assert_eq!(cache.state().as_deref(), Some("1"));
            assert!(cache.keeps_content());
            drop(inner);
            quit(backend);
        }
    }

    #[test]
    fn a_message_is_only_loaded_once() {
        let folder = tempfile::tempdir().unwrap();
        let mail = FakeMail::with(1..=5);
        let port = serve(&mail);
        let load = |backend: &JmapBackend, id| {
            mail.lock().unwrap().calls.clear();
            let content = backend.load_message(id).expect("a message");
            assert_eq!(content.parts[0].content, b"Body 3");
            let blob = content.attachments[0].blob_id.as_deref().expect("a blob");
            let attachment = backend.fetch_attachment_blob(blob).expect("a file");
            let source = backend.load_raw_message(id).expect("the source");
            assert_ne!(attachment, source);
            let calls = std::mem::take(&mut mail.lock().unwrap().calls);
            let calls = calls.iter().filter(|(method, ids)| {
                *ids == 1 && ["Email/get", "download"].contains(&method.as_str())
            });
            (calls.count(), attachment, source)
        };
        let (backend, messages, _events) =
            open_with_cache(port, folder.path(), ContentLimit::Everything);
        let first = load(&backend, messages[2].id);
        assert_eq!(first.0, 4, "body, attachment, and the source by its id");
        quit(backend);

        let (backend, messages, events) =
            open_with_cache(port, folder.path(), ContentLimit::Everything);
        let again = load(&backend, messages[2].id);
        assert_eq!(again, (0, first.1, first.2));
        assert_eq!(cache_trouble(&events), None);

        // Gone from the server is gone from here.
        let stored = || {
            let accounts = std::fs::read_dir(folder.path().join("content")).unwrap();
            accounts
                .flatten()
                .flat_map(|account| std::fs::read_dir(account.path()).unwrap())
                .count()
        };
        assert_eq!(stored(), 1);
        mail.lock().unwrap().destroy(3);
        let inner = backend.inner().expect("a connection");
        let refreshed = inner.runtime.block_on(inner.refresh_current_mailbox());
        refreshed.expect("a refresh");
        assert_eq!(stored(), 0);
        drop(inner);
        quit(backend);
    }

    /// The account's Drafts and Sent, as `Mailbox/get` lists them.
    fn drafts_and_sent() -> String {
        method_responses(&[(
            "Mailbox/get",
            serde_json::json!({
                "accountId": "u1",
                "state": "1",
                "list": [
                    {"id": "drafts", "name": "Drafts", "role": "drafts"},
                    {"id": "sent", "name": "Sent", "role": "sent"},
                ],
                "notFound": []
            }),
        )])
    }

    /// What the server says to an upload and to the import behind it.
    fn accept_import(line: &str, body: &str, id: &str) -> Option<String> {
        if line.starts_with("POST /upload") {
            return Some(
                serde_json::json!({
                    "accountId": "u1", "blobId": "B1", "type": "message/rfc822", "size": 1
                })
                .to_string(),
            );
        }
        body.contains("\"Email/import\"").then(|| {
            method_responses(&[(
                "Email/import",
                serde_json::json!({
                    "accountId": "u1", "newState": "2", "created": {"i0": {"id": id}}
                }),
            )])
        })
    }

    fn outgoing(to: &[&str], cc: &[&str], bcc: &[&str]) -> OutgoingMessage {
        let owned = |list: &[&str]| list.iter().map(|entry| entry.to_string()).collect();
        OutgoingMessage {
            to: owned(to),
            cc: owned(cc),
            bcc: owned(bcc),
            subject: "Subject".to_string(),
            text_body: "Text".to_string(),
            ..Default::default()
        }
    }

    /// Send a message whose submission gets the answer `submitted`, and whose
    /// copy has `keywords` afterwards.  Also answers whether the copy was
    /// destroyed.
    fn send_with_failing_submission(
        submitted: String,
        keywords: serde_json::Value,
    ) -> (Result<()>, bool) {
        let destroyed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&destroyed);
        let (port, server) = fake_jmap_server_with(8, 0, move |line, body| {
            if body.contains("\"Mailbox/get\"") {
                return Some(drafts_and_sent());
            }
            if body.contains("\"EmailSubmission/set\"") {
                return Some(submitted.clone());
            }
            if body.contains("\"Email/get\"") {
                return Some(method_responses(&[(
                    "Email/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "2", "notFound": [],
                        "list": [{"id": "M1", "keywords": keywords}]
                    }),
                )]));
            }
            if body.contains("\"destroy\":[\"M1\"]") {
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                return Some(method_responses(&[(
                    "Email/set",
                    serde_json::json!({
                        "accountId": "u1", "newState": "3", "destroyed": ["M1"]
                    }),
                )]));
            }
            accept_import(line, body, "M1")
        });
        let result = backend_at(port).send_message(outgoing(&["ada@example.com"], &[], &[]));
        // Not joined: it waits for a request that may rightly never come.
        drop(server);
        (result, destroyed.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Open a message whose body the server cuts off at first, and with
    /// `stubborn` whatever it is asked for.
    fn open_long_message(stubborn: bool) -> (MessageContent, Vec<SeenRequest>) {
        let requests = if stubborn { 6 } else { 5 };
        let (port, server) = fake_jmap_server_with(requests, 0, move |line, body| {
            if line.contains("/download/") {
                return Some(
                    "From: ada@example.com\r\nContent-Type: text/plain\r\n\r\nbeginning, end"
                        .to_string(),
                );
            }
            if !body.contains("\"Email/get\"") {
                return None;
            }
            let cut_off = stubborn || body.contains("\"maxBodyValueBytes\":524288");
            let text = if cut_off {
                "beginning"
            } else {
                "beginning, end"
            };
            Some(method_responses(&[(
                "Email/get",
                serde_json::json!({
                    "accountId": "u1", "state": "1", "notFound": [],
                    "list": [{
                        "id": "M1", "blobId": "B1",
                        "headers": [
                            {"name": "Received", "value": " from a.example.com\r\n\tby b.example.com"},
                            {"name": "Subject", "value": " =?utf-8?q?Gr=C3=BC=C3=9Fe?="},
                        ],
                        "textBody": [{"partId": "1", "type": "text/plain"}],
                        "htmlBody": [{"partId": "1", "type": "text/plain"}],
                        "bodyValues": {"1": {"value": text, "isTruncated": cut_off}}
                    }]
                }),
            )]))
        });
        let backend = backend_at(port);
        let inner = backend.inner().expect("a session");
        inner.runtime.block_on(async {
            let mut state = inner.state.lock().await;
            state.jmap_to_id.insert("M1".to_string(), 1);
        });
        let content = backend.load_message(1).expect("the message opens");
        (content, server.join().expect("the server thread to finish"))
    }

    #[test]
    fn a_long_body_is_loaded_in_full() {
        for stubborn in [false, true] {
            let (content, seen) = open_long_message(stubborn);
            let texts: Vec<_> = content
                .parts
                .iter()
                .map(|part| String::from_utf8_lossy(&part.content).trim().to_string())
                .collect();
            assert_eq!(texts, ["beginning, end"]);
            assert_eq!(
                seen.iter()
                    .any(|request| request.line.contains("/download/")),
                stubborn,
                "the raw message is only the last resort"
            );
        }
    }

    #[test]
    fn a_thread_is_found_in_a_single_request() {
        let email = |id: &str, mailbox: &str, keyword: &str| {
            serde_json::json!({
                "id": id, "messageId": [format!("{id}@example.com")],
                "references": ["M1@example.com"], "subject": "Plan",
                "mailboxIds": {mailbox: true}, "keywords": {keyword: true}, "size": 10
            })
        };
        let (port, server) = fake_jmap_server_with(4, 0, move |_, body| {
            if body.contains("Mailbox/get") {
                return Some(method_responses(&[(
                    "Mailbox/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "1", "notFound": [],
                        "list": [
                            {"id": "sent", "name": "Sent", "role": "sent"},
                            {"id": "trash", "name": "Trash", "role": "trash"}
                        ]
                    }),
                )]));
            }
            let get = |list| {
                serde_json::json!({
                    "accountId": "u1", "state": "1", "notFound": [], "list": list
                })
            };
            body.contains("Thread/get").then(|| {
                method_responses(&[
                    (
                        "Email/get",
                        get(serde_json::json!([{"id": "M1", "threadId": "T1"}])),
                    ),
                    (
                        "Thread/get",
                        get(
                            serde_json::json!([{"id": "T1", "emailIds": ["M1", "M2", "M3", "M4"]}]),
                        ),
                    ),
                    (
                        "Email/get",
                        get(serde_json::json!([
                            email("M1", "inbox", "$seen"),
                            email("M2", "sent", "$seen"),
                            email("M3", "trash", "$seen"),
                            email("M4", "sent", "$draft"),
                        ])),
                    ),
                ])
            })
        });
        let backend = backend_at(port);
        let inner = backend.inner().expect("a session");
        inner.runtime.block_on(async {
            let mut state = inner.state.lock().await;
            state.next_message_id = 1;
            state.jmap_to_id.insert("M1".to_string(), 1);
            state.messages.insert(1, stored(1, fetched(1)));
        });

        let thread = backend.load_thread(1).expect("the thread");
        let found: Vec<_> = thread
            .iter()
            .map(|message| (message.id, message.thread.id.as_deref().unwrap()))
            .collect();
        assert_eq!(found, [(1, "M1@example.com"), (2, "M2@example.com")]);
        assert_eq!(thread[1].labels, ["Sent"]);
        // What was found can be acted on, such as being marked as answered.
        let known = inner.runtime.block_on(inner.lookup_message(2));
        assert_eq!(known.expect("a known message"), "M2");

        let seen = server.join().expect("the server thread to finish");
        let request: serde_json::Value = serde_json::from_str(&seen[3].body).unwrap();
        let calls = &request["methodCalls"];
        assert_eq!(calls[1][1]["#ids"]["path"], "/list/*/threadId");
        assert_eq!(calls[2][1]["#ids"]["path"], "/list/*/emailIds");
        assert_eq!(calls[2][1]["#ids"]["resultOf"], calls[1][2]);
    }

    /// Of a mailbox with ten messages, two have been listed when a search finds
    /// one of those and two others.
    #[test]
    fn a_search_brings_up_messages_before_the_backfill_does() {
        let (port, server) = fake_jmap_server_with(6, 0, move |_, body| {
            if body.contains("Mailbox/get") {
                return Some(method_responses(&[(
                    "Mailbox/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "1", "notFound": [],
                        "list": [{"id": "inbox", "name": "Inbox", "role": "inbox"}]
                    }),
                )]));
            }
            let query = |position: usize, total: usize, ids: &[&str]| {
                let answer = serde_json::json!({
                    "accountId": "u1", "queryState": "1", "canCalculateChanges": false,
                    "position": position, "total": total, "ids": ids
                });
                Some(method_responses(&[("Email/query", answer)]))
            };
            if body.contains("\"text\"") {
                return query(0, 3, &["M2", "M5", "M9"]);
            }
            if body.contains("Email/query") {
                return query(2, 10, &["M3", "M4", "M5", "M6", "M7", "M8", "M9", "M10"]);
            }
            body.contains("Email/get").then(|| {
                let email = |id: &str| {
                    serde_json::json!({
                        "id": id, "subject": id, "mailboxIds": {"inbox": true},
                        "keywords": {}, "size": 10
                    })
                };
                let answer = serde_json::json!({
                    "accountId": "u1", "state": "1", "notFound": [],
                    "list": [email("M5"), email("M9")]
                });
                method_responses(&[("Email/get", answer)])
            })
        });
        let backend = backend_at(port);
        let inner = backend.inner().expect("a session");
        let (sender, events) = mpsc::channel();
        *inner.events.lock().unwrap() = Some(sender);
        inner.runtime.block_on(async {
            let mut state = inner.state.lock().await;
            *state = listing(&[1, 2], 2);
            state.next_message_id = 2;
            state.jmap_to_id = [("M1".to_string(), 1), ("M2".to_string(), 2)].into();
        });

        let found = backend.search(MailboxKind::Inbox, "plan");
        assert_eq!(found.expect("matches"), [2, 3, 4]);
        let announced: Vec<_> = events
            .try_iter()
            .map(|event| match event {
                BackendEvent::NewMessage(message) => (message.id, message.subject, message.seq),
                other => panic!("unexpected: {other:?}"),
            })
            .collect();
        // The latest message is the last of the ten.
        assert_eq!(
            announced,
            [(4, "M9".to_string(), 2), (3, "M5".to_string(), 6)]
        );
        let cursor = inner
            .runtime
            .block_on(async { inner.state.lock().await.next_cursor_index() });
        assert_eq!(cursor, 2, "the backfill goes on where it was");

        let seen = server.join().expect("the server thread to finish");
        let request: serde_json::Value = serde_json::from_str(&seen[3].body).unwrap();
        let conditions = &request["methodCalls"][0][1]["filter"]["conditions"];
        assert_eq!(conditions[0]["inMailbox"], "inbox");
        assert_eq!(conditions[1]["text"], "plan");
    }

    #[test]
    fn a_query_is_taken_apart_as_far_as_the_server_would_not() {
        let conditions = |query| serde_json::to_value(search_conditions(query)).unwrap();
        assert_eq!(
            conditions("plan  \"to do\""),
            serde_json::json!([{"text": "plan  \"to do\""}]),
            "as it was typed"
        );
        assert_eq!(
            conditions("plan list:dev.example.org \"to do\" from:ada"),
            serde_json::json!([
                {"header": ["List-Id", "dev.example.org"]},
                {"from": "ada"},
                {"text": "plan \"to do\""},
            ])
        );
    }

    #[test]
    fn a_listed_email_says_which_list_it_came_through() {
        let header = list_id_header().to_string();
        assert_eq!(header, "header:List-Id");
        let list_id = |value: serde_json::Value| {
            let email = serde_json::json!({"id": "M1", header.as_str(): value});
            let email = serde_json::from_value(email).expect("an email");
            FetchedEmail::from_email(email).expect("an id").list_id
        };
        assert_eq!(
            list_id(" The developers <dev.example.org>".into()).as_deref(),
            Some("dev.example.org")
        );
        assert_eq!(list_id(serde_json::Value::Null), None);
    }

    #[test]
    fn a_search_in_all_folders_says_where_the_messages_are() {
        let (port, server) = fake_jmap_server_with(5, 0, move |_, body| {
            if body.contains("Mailbox/get") {
                let mailbox = |id: &str, role: Option<&str>| serde_json::json!({"id": id, "name": id, "role": role});
                return Some(method_responses(&[(
                    "Mailbox/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "1", "notFound": [],
                        "list": [
                            mailbox("inbox", Some("inbox")), mailbox("gone", Some("trash")),
                            mailbox("junk", Some("junk")), mailbox("old", Some("archive")),
                            mailbox("work", None),
                        ]
                    }),
                )]));
            }
            if body.contains("Email/query") {
                let answer = serde_json::json!({
                    "accountId": "u1", "queryState": "1", "canCalculateChanges": false,
                    "position": 0, "total": 3, "ids": ["M3", "M2", "M1"]
                });
                return Some(method_responses(&[("Email/query", answer)]));
            }
            body.contains("Email/get").then(|| {
                let email = |id: &str, mailboxes: &[&str]| {
                    let mailboxes: HashMap<_, _> = mailboxes.iter().map(|id| (id, true)).collect();
                    serde_json::json!({
                        "id": id, "subject": id, "mailboxIds": mailboxes,
                        "keywords": {"$seen": true}, "size": 10
                    })
                };
                let answer = serde_json::json!({
                    "accountId": "u1", "state": "1", "notFound": [],
                    "list": [
                        email("M1", &["work"]), email("M2", &["work", "old"]),
                        email("M3", &["work", "inbox"]),
                    ]
                });
                method_responses(&[("Email/get", answer)])
            })
        });
        let backend = backend_at(port);
        let found = backend.search_everywhere("plan").expect("matches");
        assert_eq!(found.total, 3);
        let folders: Vec<_> = found
            .messages
            .iter()
            .map(|(message, folder)| (message.subject.as_str(), *folder))
            .collect();
        let work = MailboxKind::Folder(Folder::intern("work", "work"));
        assert_eq!(
            folders,
            [
                ("M1", work),
                ("M2", MailboxKind::Archive),
                ("M3", MailboxKind::Inbox)
            ]
        );
        // Unlike in a folder, none of them goes without saying.
        let mut labels = found.messages[2].0.labels.clone();
        labels.sort();
        assert_eq!(labels, ["inbox", "work"]);
        // They can be acted on.
        let inner = backend.inner().expect("a session");
        let id = found.messages[0].0.id;
        let known = inner.runtime.block_on(inner.lookup_message(id));
        assert_eq!(known.expect("a known message"), "M1");

        let seen = server.join().expect("the server thread to finish");
        let request: serde_json::Value = serde_json::from_str(&seen[3].body).unwrap();
        let conditions = &request["methodCalls"][0][1]["filter"]["conditions"];
        assert_eq!(conditions[0]["text"], "plan");
        let others = conditions[1]["inMailboxOtherThan"].as_array().unwrap();
        assert!(others.len() == 2 && others.contains(&"gone".into()));
    }

    #[test]
    fn the_source_of_a_message_is_downloaded_as_it_is() {
        const SOURCE: &str =
            "Subject: =?utf-8?q?Gr=C3=BC=C3=9Fe?=\r\nX-Odd:  two  blanks \r\n\r\nHi\r\n";
        let (port, server) = fake_jmap_server_with(5, 0, |line, body| {
            if line.contains("/download/") {
                assert!(line.contains("/B1/"), "{line}");
                return Some(SOURCE.to_string());
            }
            body.contains("\"Email/get\"").then(|| {
                method_responses(&[(
                    "Email/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "1", "notFound": [],
                        "list": [{"id": "M1", "blobId": "B1"}]
                    }),
                )])
            })
        });
        let backend = backend_at(port);
        let inner = backend.inner().expect("a session");
        inner.runtime.block_on(async {
            let mut state = inner.state.lock().await;
            state.messages.insert(1, stored(1, fetched(1)));
        });
        let raw = backend.load_raw_message(1).expect("the source");
        assert_eq!(raw, SOURCE.as_bytes());
        server.join().expect("the server thread to finish");
    }

    #[test]
    fn a_loaded_message_carries_all_its_headers() {
        let (content, seen) = open_long_message(false);
        assert_eq!(
            content.headers,
            [
                (
                    "Received".to_string(),
                    "from a.example.com by b.example.com".to_string()
                ),
                ("Subject".to_string(), "Grüße".to_string()),
            ]
        );
        assert!(
            seen.iter()
                .any(|request| request.body.contains("\"headers\""))
        );
    }

    #[test]
    fn a_message_that_was_not_sent_leaves_no_copy_behind() {
        let refused = method_responses(&[(
            "EmailSubmission/set",
            serde_json::json!({
                "accountId": "u1", "newState": "2",
                "notCreated": {"c0": {"type": "forbiddenToSend", "description": "Not today"}}
            }),
        )]);
        let (result, destroyed) =
            send_with_failing_submission(refused, serde_json::json!({"$draft": true}));
        let error = format!("{:#}", result.expect_err("the server refused"));
        assert!(error.contains("Not today"), "{error}");
        assert!(destroyed);
    }

    /// The answer got lost, the message did not: neither remove it from Sent
    /// nor have the user send it twice.
    #[test]
    fn a_message_sent_despite_a_broken_answer_is_kept() {
        let (result, destroyed) = send_with_failing_submission(
            "the connection broke".to_string(),
            serde_json::json!({"$seen": true}),
        );
        result.expect("it was sent");
        assert!(!destroyed);
    }

    /// The Bcc header is gone from what is sent, so the envelope is the only
    /// place left that can name those recipients to the server.
    #[test]
    fn every_recipient_is_in_the_envelope_and_bcc_stays_out_of_the_message() {
        let (port, server) = fake_jmap_server_with(6, 0, |line, body| {
            if body.contains("\"Mailbox/get\"") {
                return Some(drafts_and_sent());
            }
            if body.contains("\"EmailSubmission/set\"") {
                return Some(method_responses(&[(
                    "EmailSubmission/set",
                    serde_json::json!({
                        "accountId": "u1", "newState": "2", "created": {"c0": {"id": "S1"}}
                    }),
                )]));
            }
            accept_import(line, body, "M1")
        });

        backend_at(port)
            .send_message(outgoing(
                &["Ada <ada@example.com>"],
                &["bob@example.com", "ada@example.com"],
                &["Boss <boss@example.com>"],
            ))
            .expect("the message to be sent");
        let seen = server.join().expect("the server thread to finish");

        let upload = seen
            .iter()
            .find(|request| request.line.starts_with("POST /upload"))
            .expect("the message to be uploaded");
        assert!(upload.body.contains("ada@example.com"));
        assert!(!upload.body.contains("boss@example.com"), "{}", upload.body);

        let submission = seen
            .iter()
            .find(|request| request.body.contains("EmailSubmission/set"))
            .expect("the message to be submitted");
        let submission: serde_json::Value =
            serde_json::from_str(&submission.body).expect("a JSON request");
        let envelope = &submission["methodCalls"][0][1]["create"]["c0"]["envelope"];
        assert_eq!(envelope["mailFrom"]["email"], "rob@example.com");
        let recipients: Vec<_> = envelope["rcptTo"]
            .as_array()
            .expect("a list of recipients")
            .iter()
            .map(|address| address["email"].as_str().expect("an address"))
            .collect();
        assert_eq!(
            recipients,
            ["ada@example.com", "bob@example.com", "boss@example.com"]
        );
    }

    /// Before connecting there is only the configured address to go by; after,
    /// every identity counts -- but a wildcard does not make the whole domain
    /// the account's own.
    #[test]
    fn the_own_addresses_are_the_identities_once_connected() {
        let (port, server) = fake_jmap_server(3, 0);
        let backend = JmapBackend::new(JmapConfig {
            base_url: format!("http://127.0.0.1:{port}"),
            auth: bearer_auth(),
            trusted_hosts: Vec::new(),
            username: "rob@example.com".to_string(),
            web: WebInterface::default(),
        })
        .expect("the backend to be constructed");
        assert_eq!(backend.own_addresses(), ["rob@example.com"]);

        backend.inner().expect("the connection to succeed");
        server.join().expect("the server thread to finish");

        assert_eq!(
            backend.own_addresses(),
            ["rob@example.com", "robert@example.org"]
        );
        assert_eq!(backend.signature(), signature_from("<b>Rob</b>", "Rob"));
    }

    /// A credential the server turned down is replaced by connecting again --
    /// and only the connection is replaced.  The message ids the UI holds and
    /// the event channel belong to the account, and outlive the header.
    #[test]
    fn a_refused_credential_reconnects_without_losing_the_session() {
        // Session, mailboxes and identity to connect; the session again after.
        let (port, server) = fake_jmap_server(4, 0);
        let backend = JmapBackend::new(JmapConfig {
            base_url: format!("http://127.0.0.1:{port}"),
            auth: bearer_auth(),
            trusted_hosts: Vec::new(),
            username: "rob@example.com".to_string(),
            web: WebInterface::default(),
        })
        .expect("the backend to be constructed");

        let first = backend.inner().expect("the first connection to succeed");
        let first_client = first.client();
        first.runtime.block_on(async {
            first.state.lock().await.next_message_id = 42;
        });
        let (sender, _receiver) = mpsc::channel();
        *first.events.lock().unwrap() = Some(sender);

        // What the event loop does on a 401.
        first.rejected.store(true, AtomicOrdering::SeqCst);
        let second = backend.inner().expect("connecting again to succeed");
        let seen = server.join().expect("the server thread to finish");

        assert!(
            Arc::ptr_eq(&first, &second),
            "the session itself carries on"
        );
        assert!(
            !Arc::ptr_eq(&first_client, &second.client()),
            "the refused client is replaced"
        );
        assert!(!second.rejected.load(AtomicOrdering::SeqCst));
        assert_eq!(
            second
                .runtime
                .block_on(async { second.state.lock().await.next_message_id }),
            42,
            "the ids handed to the UI still mean what they meant"
        );
        assert!(
            second.events.lock().unwrap().is_some(),
            "the UI still hears about new mail"
        );

        let lines: Vec<_> = seen.iter().map(|request| request.line.as_str()).collect();
        assert_eq!(
            lines,
            [
                "GET /.well-known/jmap HTTP/1.1",
                "POST /api HTTP/1.1",
                "POST /api HTTP/1.1",
                "GET /.well-known/jmap HTTP/1.1",
            ],
            "connecting again fetches the session object and nothing more"
        );
    }

    /// An OAuth account signed in to [`fake_jmap_server`] on `port`, holding
    /// `token-0` until `expires_at` and `refresh-0` to renew it with.
    fn oauth_backend(port: u16, directory: &std::path::Path, expires_at: i64) -> JmapBackend {
        use crate::backend::oauth::{StoredCredential, TokenStore};

        let base_url = format!("http://127.0.0.1:{port}");
        let store = TokenStore::new(directory.join("oauth.toml"));
        store
            .save(&StoredCredential {
                endpoint: base_url.clone(),
                username: "rob@example.com".to_string(),
                issuer: base_url.clone(),
                client_id: "a-client".to_string(),
                token_endpoint: format!("{base_url}/token"),
                resource: Some(format!("{base_url}/jmap/session")),
                access_token: "token-0".to_string(),
                refresh_token: Some("refresh-0".to_string()),
                expires_at: Some(expires_at),
                scopes: Vec::new(),
            })
            .expect("the sign-in to be stored");

        JmapBackend::new(JmapConfig {
            base_url: base_url.clone(),
            auth: JmapAuth::OAuth(Arc::new(OAuthCredential::new(
                store,
                &base_url,
                "rob@example.com",
                "Work",
            ))),
            trusted_hosts: Vec::new(),
            username: "rob@example.com".to_string(),
            web: WebInterface::default(),
        })
        .expect("the backend to be constructed")
    }

    /// An OAuth access token that runs out is renewed on the next call, and the
    /// renewed one goes out on a fresh connection under the same session.
    #[test]
    fn a_renewed_access_token_reconnects_without_losing_the_session() {
        // Renewal, session, mailboxes and identity to connect; renewal and
        // session again on the next call.
        let (port, server) = fake_jmap_server(6, 0);
        let directory = tempfile::tempdir().expect("a temporary directory");
        let backend = oauth_backend(port, directory.path(), 0);

        let first = backend.inner().expect("the first connection to succeed");
        first.runtime.block_on(async {
            first.state.lock().await.next_message_id = 42;
        });
        let second = backend.inner().expect("the renewal to succeed");
        let seen = server.join().expect("the server thread to finish");

        assert!(
            Arc::ptr_eq(&first, &second),
            "the session itself carries on"
        );
        assert_eq!(
            second
                .runtime
                .block_on(async { second.state.lock().await.next_message_id }),
            42,
            "the ids handed to the UI still mean what they meant"
        );

        let lines: Vec<_> = seen.iter().map(|request| request.line.as_str()).collect();
        assert_eq!(
            lines,
            [
                "POST /token HTTP/1.1",
                "GET /.well-known/jmap HTTP/1.1",
                "POST /api HTTP/1.1",
                "POST /api HTTP/1.1",
                "POST /token HTTP/1.1",
                "GET /.well-known/jmap HTTP/1.1",
            ]
        );
        assert_eq!(seen[1].authorization.as_deref(), Some("Bearer token-1"));
        assert_eq!(
            seen[5].authorization.as_deref(),
            Some("Bearer token-2"),
            "the renewed token is the one that goes out"
        );
        assert!(
            seen[4].body.contains("refresh_token=refresh-1"),
            "the rotated refresh token is the one spent next: {}",
            seen[4].body
        );
        assert!(
            seen[4].body.contains("resource="),
            "the renewal names the endpoint it is for: {}",
            seen[4].body
        );
    }

    /// A token the server refuses mid-session is renewed on the next call, even
    /// though its expiry has not come yet -- connecting again with the same one
    /// would only meet the same refusal.
    #[test]
    fn a_token_refused_before_its_expiry_is_renewed() {
        // Session, mailboxes and identity to connect; renewal and session after
        // the refusal.
        let (port, server) = fake_jmap_server(5, 0);
        let directory = tempfile::tempdir().expect("a temporary directory");
        let backend = oauth_backend(port, directory.path(), i64::MAX);

        let inner = backend.inner().expect("the first connection to succeed");
        // What a request that met a 401 leaves behind.
        let refusal = inner.noting_refusal::<()>(Err(anyhow::Error::new(JmapError::from(
            jmap_client::Error::Server("401 Unauthorized".to_string()),
        ))));
        assert!(refusal.is_err());
        backend.inner().expect("the renewal to succeed");
        let seen = server.join().expect("the server thread to finish");

        let lines: Vec<_> = seen.iter().map(|request| request.line.as_str()).collect();
        assert_eq!(
            lines,
            [
                "GET /.well-known/jmap HTTP/1.1",
                "POST /api HTTP/1.1",
                "POST /api HTTP/1.1",
                "POST /token HTTP/1.1",
                "GET /.well-known/jmap HTTP/1.1",
            ],
            "the refused token is renewed rather than presented again"
        );
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer token-0"));
        assert_eq!(seen[4].authorization.as_deref(), Some("Bearer token-1"));
    }

    /// The same holds for the very first connection: a stored token the server
    /// has withdrawn is renewed on the next attempt, not sent again.
    #[test]
    fn a_token_refused_on_the_first_connection_is_renewed() {
        // A refused session fetch; then renewal, session, mailboxes, identity.
        let (port, server) = fake_jmap_server(5, 1);
        let directory = tempfile::tempdir().expect("a temporary directory");
        let backend = oauth_backend(port, directory.path(), i64::MAX);

        let error = backend
            .inner()
            .err()
            .expect("the withdrawn token to be refused");
        assert!(
            error.to_string().contains("rejected the access token"),
            "{error}"
        );
        backend.inner().expect("the renewed token to be accepted");
        let seen = server.join().expect("the server thread to finish");

        let lines: Vec<_> = seen.iter().map(|request| request.line.as_str()).collect();
        assert_eq!(
            lines,
            [
                "GET /.well-known/jmap HTTP/1.1",
                "POST /token HTTP/1.1",
                "GET /.well-known/jmap HTTP/1.1",
                "POST /api HTTP/1.1",
                "POST /api HTTP/1.1",
            ]
        );
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer token-0"));
        assert_eq!(seen[2].authorization.as_deref(), Some("Bearer token-1"));
    }

    /// What reaches the event loop is a `JmapError` under whatever context the
    /// call site added; the refusal has to be recognised through that.
    #[test]
    fn a_refusal_is_recognised_under_added_context() {
        let refused = anyhow::Error::new(JmapError::from(jmap_client::Error::Server(
            "401 Unauthorized".to_string(),
        )))
        .context("refreshing the mailbox");
        assert!(credential_was_refused(&refused));

        let unavailable = anyhow::Error::new(JmapError::from(jmap_client::Error::Server(
            "503 Service Unavailable".to_string(),
        )))
        .context("refreshing the mailbox");
        assert!(!credential_was_refused(&unavailable));

        // A refused session fetch, already folded into one line for the user.
        let at_connect = connect_error(
            JmapError::from(jmap_client::Error::Server("401 Unauthorized".to_string())),
            &bearer_auth(),
            "https://api.example.com/jmap/session",
        );
        assert!(credential_was_refused(&at_connect));
        assert_eq!(
            format!("{at_connect:#}"),
            at_connect.to_string(),
            "nothing behind it for the mailbox loader to repeat"
        );
    }

    #[test]
    fn status_is_read_off_a_bare_status_line() {
        let err = JmapError::from(jmap_client::Error::Server("401 Unauthorized".to_string()));
        assert_eq!(http_status(&err), Some(401));
    }

    /// The reason a transport failure carries is the half worth having, and it
    /// sits one link below the line `jmap-client` prints for itself.
    #[test]
    fn a_transport_failure_keeps_the_reason_behind_it() {
        // A port nothing is listening on: bound only to be told a free one,
        // then dropped, so the connection is refused rather than left hanging.
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            listener.local_addr().expect("local address").port()
        };

        let runtime = Runtime::new().expect("runtime");
        let err = JmapError::from(runtime.block_on(async move {
            Client::new()
                .credentials(Credentials::bearer("token"))
                .connect(&format!("http://127.0.0.1:{port}"))
                .await
                .err()
                .expect("nothing is listening on that port")
        }));

        // On its own the error names the URL and nothing one could act on ...
        assert_eq!(
            err.to_string(),
            format!(
                "Transport error: error sending request for url (http://127.0.0.1:{port}/.well-known/jmap)"
            )
        );
        // ... while the chain behind it says what actually happened.
        let detail = err.one_line().to_lowercase();
        assert!(detail.contains("refused"), "{detail}");
    }

    #[test]
    fn a_server_message_without_a_status_reads_as_none() {
        let err = JmapError::from(jmap_client::Error::Server("connection reset".to_string()));
        assert_eq!(http_status(&err), None);
    }

    #[test]
    fn a_rejected_password_names_the_account_and_offers_the_token() {
        let message = connect_error(
            JmapError::from(jmap_client::Error::Server("401 Unauthorized".to_string())),
            &basic_auth(),
            "https://mail.example.com/.well-known/jmap",
        )
        .to_string();

        assert!(
            message.contains("rejected the password for rob@example.com"),
            "{message}"
        );
        assert!(message.contains("HTTP 401"), "{message}");
        assert!(message.contains("token = "), "{message}");
        assert!(!message.contains("s3cret"), "{message}");
    }

    #[test]
    fn a_rejected_token_offers_the_password() {
        let message = connect_error(
            JmapError::from(jmap_client::Error::Server("403 Forbidden".to_string())),
            &bearer_auth(),
            "https://api.fastmail.com/jmap/session",
        )
        .to_string();

        assert!(message.contains("rejected the API token"), "{message}");
        assert!(message.contains("password = "), "{message}");
        assert!(!message.contains("an-api-token"), "{message}");
    }

    /// A failure that is not about the credentials keeps the server's own words.
    #[test]
    fn other_failures_are_reported_as_they_come() {
        let message = connect_error(
            JmapError::from(jmap_client::Error::Server(
                "503 Service Unavailable".to_string(),
            )),
            &basic_auth(),
            "https://mail.example.com",
        )
        .to_string();

        assert!(message.contains("connecting to JMAP server"), "{message}");
        assert!(message.contains("503"), "{message}");
    }

    /// Credentials a URL carries are stripped before they reach an error the UI
    /// will print.
    #[test]
    fn a_url_with_userinfo_is_redacted_in_errors() {
        let message = connect_error(
            JmapError::from(jmap_client::Error::Server("401 Unauthorized".to_string())),
            &basic_auth(),
            "https://rob:s3cret@mail.example.com/.well-known/jmap",
        )
        .to_string();

        assert!(!message.contains("s3cret"), "{message}");
    }

    /// Mailbox cache with the given `(id, name, kind)` entries; user mailboxes
    /// pass `None` as their kind.
    fn cache(entries: &[(&str, &str, Option<MailboxKind>)]) -> MailboxCache {
        let mut by_id = HashMap::new();
        let mut by_kind = HashMap::new();
        for (id, name, kind) in entries {
            by_id.insert(
                (*id).to_string(),
                MailboxInfo {
                    name: (*name).to_string(),
                    path: (*name).to_string(),
                    total_emails: 0,
                },
            );
            if let Some(kind) = kind {
                by_kind.insert(*kind, (*id).to_string());
            }
        }

        MailboxCache {
            by_id,
            by_kind,
            totals_override: HashMap::new(),
        }
    }

    fn email(mailbox_ids: &[&str], keywords: &[&str]) -> FetchedEmail {
        FetchedEmail {
            jmap_id: "M1".to_string(),
            from: vec!["someone@example.com".to_string()],
            to: vec!["me@example.com".to_string()],
            subject: "Hello".to_string(),
            received_at: Some(0),
            sent_at: Some(0),
            size: 42,
            mailbox_ids: mailbox_ids.iter().map(|id| (*id).to_string()).collect(),
            keywords: keywords.iter().map(|kw| (*kw).to_string()).collect(),
            has_attachments: false,
            thread: ThreadIds::default(),
            list_id: None,
        }
    }

    fn labels_in(mailbox: MailboxKind, data: &FetchedEmail, cache: &MailboxCache) -> Vec<String> {
        build_message(1, 1, 1, data, cache, Some(mailbox))
            .expect("message builds")
            .labels
    }

    fn standard_cache() -> MailboxCache {
        cache(&[
            ("mb-inbox", "Inbox", Some(MailboxKind::Inbox)),
            ("mb-sent", "Sent", Some(MailboxKind::Sent)),
            ("mb-archive", "Archive", Some(MailboxKind::Archive)),
            ("mb-news", "Newsletters", None),
        ])
    }

    #[test]
    fn an_archived_message_shows_whether_it_has_been_read() {
        let cache = cache(&[
            ("mb-archive", "Archive", Some(MailboxKind::Archive)),
            ("mb-trash", "Trash", Some(MailboxKind::Trash)),
        ]);
        let status = |mailbox, keywords| determine_status(&email(&[mailbox], keywords), &cache);

        assert_eq!(status("mb-archive", &[]), MessageStatus::New);
        assert_eq!(status("mb-archive", &["$seen"]), MessageStatus::Read);
        assert_eq!(status("mb-trash", &["$seen"]), MessageStatus::Deleted);
    }

    #[test]
    fn open_mailbox_is_not_repeated_as_a_label() {
        let cache = standard_cache();

        assert!(labels_in(MailboxKind::Inbox, &email(&["mb-inbox"], &[]), &cache).is_empty());
        assert!(labels_in(MailboxKind::Sent, &email(&["mb-sent"], &[]), &cache).is_empty());
    }

    #[test]
    fn other_mailboxes_stay_visible_as_labels() {
        let cache = standard_cache();
        let data = email(&["mb-inbox", "mb-news"], &[]);

        assert_eq!(
            labels_in(MailboxKind::Inbox, &data, &cache),
            vec!["Newsletters".to_string()]
        );
        // Seen from the newsletter side the inbox is the interesting part.
        assert_eq!(
            labels_in(MailboxKind::Archive, &data, &cache),
            vec!["Inbox".to_string(), "Newsletters".to_string()]
        );
    }

    /// A canned `Email/get` payload, the way a poll receives one.  Parsed
    /// afresh on every call, so each returns an independently-seeded
    /// `AHashMap` for `mailboxIds` -- which is the whole point.
    fn parse_email(mailbox_ids: &[&str]) -> FetchedEmail {
        let ids: serde_json::Map<String, serde_json::Value> = mailbox_ids
            .iter()
            .map(|id| ((*id).to_string(), serde_json::json!(true)))
            .collect();
        let email: JmapEmail = serde_json::from_value(serde_json::json!({
            "id": "M1",
            "mailboxIds": ids,
            "keywords": {"$seen": true},
            "subject": "Hello",
            "size": 42,
            "receivedAt": "2026-08-20T06:00:00Z",
            "hasAttachment": false,
        }))
        .expect("parsing the canned email");

        FetchedEmail::from_email(email).expect("an email with an id builds")
    }

    #[test]
    fn a_listed_message_says_what_it_answers() {
        let email: JmapEmail = serde_json::from_value(serde_json::json!({
            "id": "M1",
            "messageId": ["b@example.com"],
            "inReplyTo": ["a@example.com"],
            "references": ["root@example.com", "a@example.com"],
        }))
        .expect("parsing the canned email");
        let data = FetchedEmail::from_email(email).expect("an email with an id builds");
        let thread = stored(1, data).message.thread;
        assert_eq!(thread.id.as_deref(), Some("b@example.com"));
        assert_eq!(thread.ancestors, ["root@example.com", "a@example.com"]);
    }

    /// `jmap-client` holds `mailboxIds` in an `AHashMap` and hands them over in
    /// its iteration order, which is seeded per map -- so the same email arrives
    /// with its mailboxes shuffled from one poll to the next.  Sorting them on
    /// the way in is what stops that reaching the labels.
    #[test]
    fn mailbox_ids_arrive_in_a_stable_order() {
        let wire = ["mb-news", "mb-inbox", "mb-work", "mb-archive"];
        let sorted = vec![
            "mb-archive".to_string(),
            "mb-inbox".to_string(),
            "mb-news".to_string(),
            "mb-work".to_string(),
        ];

        // Four ids permute 24 ways, so an unsorted read is overwhelmingly
        // unlikely to survive this many independently-seeded maps.
        for poll in 0..64 {
            assert_eq!(parse_email(&wire).mailbox_ids, sorted, "poll {poll}");
        }
    }

    /// The leak this was found through: a message filed in more than one other
    /// mailbox reported a flag change on every background poll, because
    /// `flags_changed` compares labels as a sequence and the sequence came out
    /// of a differently-seeded hash map each time.  Nothing about the message
    /// changed, so nothing may be reported.
    #[test]
    fn an_unchanged_email_reports_no_flag_change_between_polls() {
        let cache = standard_cache();
        let wire = ["mb-inbox", "mb-news", "mb-archive", "mb-sent"];

        let first = build_message(
            1,
            1,
            1,
            &parse_email(&wire),
            &cache,
            Some(MailboxKind::Inbox),
        )
        .expect("message builds");

        for poll in 0..64 {
            let again = build_message(
                1,
                1,
                1,
                &parse_email(&wire),
                &cache,
                Some(MailboxKind::Inbox),
            )
            .expect("message builds");
            assert!(
                !flags_changed(&first, &again),
                "poll {poll} reported a change: {:?} -> {:?}",
                first.labels,
                again.labels
            );
        }
    }

    /// A reopened draft is addressed from these, so a name with a comma in it
    /// has to come out quoted: unquoted, it would split into two recipients.
    #[test]
    fn a_loaded_message_carries_its_recipients_as_addresses() {
        let email: JmapEmail = serde_json::from_value(serde_json::json!({
            "id": "M1",
            "to": [
                {"name": "Doe, John", "email": "john@example.com"},
                {"name": null, "email": "ann@example.com"},
            ],
            "cc": [{"name": "Bob", "email": "bob@example.com"}],
            "bcc": [{"name": "", "email": "boss@example.com"}],
        }))
        .expect("parsing the canned email");

        let content = build_message_content(&email).expect("content builds");
        assert_eq!(
            content.to,
            ["\"Doe, John\" <john@example.com>", "ann@example.com"]
        );
        assert_eq!(content.cc, ["Bob <bob@example.com>"]);
        assert_eq!(content.bcc, ["boss@example.com"]);
    }

    #[test]
    fn a_draft_reads_back_the_recipients_that_are_not_finished() {
        let email: JmapEmail = serde_json::from_value(serde_json::json!({
            "id": "M1",
            "to": [{"name": null, "email": "ann@example.com"}],
            "header:X-Elma-Unfinished-To:asText": "john@, bob",
            "header:X-Elma-Unfinished-Cc:asText": null,
        }))
        .expect("parsing the canned email");

        let content = build_message_content(&email).expect("content builds");
        assert_eq!(content.to, ["ann@example.com", "john@, bob"]);
        assert!(content.cc.is_empty());
    }

    /// The forms RFC 8621 (section 4.1.2) allows for each header.  A server
    /// refuses the whole body fetch over one it does not, so each is pinned.
    #[test]
    fn the_reply_headers_are_asked_for_in_forms_the_server_allows() {
        assert_eq!(list_post_header().to_string(), "header:List-Post");
        assert_eq!(
            mail_followup_to_header().to_string(),
            "header:Mail-Followup-To:asAddresses"
        );
    }

    #[test]
    fn a_loaded_message_carries_the_headers_a_reply_is_addressed_from() {
        let email: JmapEmail = serde_json::from_value(serde_json::json!({
            "id": "M1",
            "from": [{"name": "Lovelace, Ada", "email": "ada@example.com"}],
            "replyTo": [{"name": "Dev list", "email": "dev@lists.example.org"}],
            "header:Mail-Followup-To:asAddresses": [
                {"name": null, "email": "dev@lists.example.org"},
                {"name": "Bob", "email": "bob@example.com"},
            ],
            "header:List-Post": " <mailto:dev@lists.example.org>",
            "messageId": ["b@example.com"],
            "inReplyTo": ["a@example.com"],
            "references": ["root@example.com", "a@example.com"],
        }))
        .expect("parsing the canned email");

        let content = build_message_content(&email).expect("content builds");
        assert_eq!(content.from, ["\"Lovelace, Ada\" <ada@example.com>"]);
        assert_eq!(content.reply_to, ["Dev list <dev@lists.example.org>"]);
        assert_eq!(
            content.mail_followup_to,
            ["dev@lists.example.org", "Bob <bob@example.com>"]
        );
        assert_eq!(content.list_post.as_deref(), Some("dev@lists.example.org"));
        assert_eq!(content.message_id.as_deref(), Some("b@example.com"));
        assert_eq!(content.in_reply_to, ["a@example.com"]);
        assert_eq!(content.references, ["root@example.com", "a@example.com"]);
    }

    #[test]
    fn an_invitation_is_found_among_the_attachments() {
        let calendar = |truncated: bool| {
            let email: JmapEmail = serde_json::from_value(serde_json::json!({
                "id": "M1",
                "attachments": [{"partId": "3", "blobId": "B3", "type": "text/calendar"}],
                "bodyValues": {"3": {"value": "BEGIN:VCALENDAR", "isTruncated": truncated}},
            }))
            .expect("parsing the canned email");
            calendar_part(&email)
        };
        let part = calendar(false).expect("the calendar");
        assert_eq!(part.content, b"BEGIN:VCALENDAR");
        assert!(part.superseded, "it is not text to read");
        assert!(calendar(true).is_none());
    }

    #[test]
    fn a_draft_is_told_by_its_keyword_and_not_by_a_mailbox_name() {
        let cache = cache(&[("m1", "RFC drafts", None), ("m2", "Notes", None)]);
        let is_draft = |data: &FetchedEmail| {
            build_message(1, 1, 1, data, &cache, Some(MailboxKind::Inbox))
                .unwrap()
                .draft
        };

        assert!(!is_draft(&email(&["m1"], &["$seen"])));
        assert!(is_draft(&email(&["m2"], &["$draft", "$seen"])));
    }

    /// `textBody` and `htmlBody` share every part that has no alternative.
    #[test]
    fn the_whole_body_is_shown_in_order_and_each_text_once() {
        let email: JmapEmail = serde_json::from_value(serde_json::json!({
            "id": "M1",
            "textBody": [
                {"partId": "1", "type": "text/plain"},
                {"partId": "3", "type": "image/png"},
                {"partId": "4", "type": "text/plain"},
            ],
            "htmlBody": [
                {"partId": "2", "type": "text/html"},
                {"partId": "3", "type": "image/png"},
                {"partId": "4", "type": "text/plain"},
            ],
            "bodyValues": {
                "1": {"value": "plain"},
                "2": {"value": "<p>html</p>"},
                "4": {"value": "footer"},
            },
        }))
        .expect("parsing the canned email");

        let content = build_message_content(&email).expect("content builds");
        let shown: Vec<_> = content
            .body_parts()
            .map(|part| String::from_utf8_lossy(&part.content).into_owned())
            .collect();
        assert_eq!(shown, ["<p>html</p>", "footer"]);
        assert_eq!(content.parts.len(), 3, "the plain version is still there");
    }

    #[test]
    fn localized_mailbox_names_are_matched_by_id() {
        let cache = cache(&[("mb-sent", "Gesendet", Some(MailboxKind::Sent))]);

        assert!(labels_in(MailboxKind::Sent, &email(&["mb-sent"], &[]), &cache).is_empty());
    }

    #[test]
    fn starred_and_important_are_dropped_in_their_own_mailbox() {
        let cache = standard_cache();
        let data = email(&["mb-inbox"], &["$flagged", "$important"]);

        assert_eq!(
            labels_in(MailboxKind::Starred, &data, &cache),
            vec!["Inbox".to_string(), "Important".to_string()]
        );
        assert_eq!(
            labels_in(MailboxKind::Important, &data, &cache),
            vec!["Inbox".to_string(), "Starred".to_string()]
        );
    }
    /// The shape FastMail rejected: jmap-client can only put `false` in a
    /// patch, and RFC 8621 says a keyword is removed with `null` and never
    /// carries any value but `true`.  Locked down here so the send path is never
    /// "simplified" back onto `email_set_keyword(.., false)`.
    #[test]
    fn patching_a_keyword_off_produces_the_form_the_server_refuses() {
        let mut email = <JmapEmail<JmapSet> as SetObject>::new(None);
        email.keyword("$draft", false);

        let json = serde_json::to_value(&email).expect("serialising the update");

        assert_eq!(json["keywords/$draft"], serde_json::json!(false));
    }

    /// What the sent copy is described as instead: whole properties, every
    /// value `true`, and not a patch pointer in sight.
    #[test]
    fn the_sent_copy_is_described_without_patching_anything() {
        let mut email = <JmapEmail<JmapSet> as SetObject>::new(None);
        describe_sent_copy(&mut email, Some("P6F"));

        let json = serde_json::to_value(&email).expect("serialising the update");

        assert_eq!(json["mailboxIds"], serde_json::json!({"P6F": true}));
        assert_eq!(json["keywords"], serde_json::json!({"$seen": true}));
        let patched: Vec<&String> = json
            .as_object()
            .expect("the update is an object")
            .keys()
            .filter(|key| key.contains('/'))
            .collect();
        assert!(
            patched.is_empty(),
            "left a patch pointer behind: {patched:?}"
        );
    }

    /// Without a Sent mailbox there is nowhere to file the copy, but it still
    /// has to stop being a draft.
    #[test]
    fn the_sent_copy_still_drops_the_draft_keyword_without_a_sent_mailbox() {
        let mut email = <JmapEmail<JmapSet> as SetObject>::new(None);
        describe_sent_copy(&mut email, None);

        let json = serde_json::to_value(&email).expect("serialising the update");

        assert!(json.get("mailboxIds").is_none());
        assert_eq!(json["keywords"], serde_json::json!({"$seen": true}));
    }

    fn responses(body: serde_json::Value) -> Vec<TaggedMethodResponse> {
        serde_json::from_value::<jmap_client::core::response::Response<TaggedMethodResponse>>(body)
            .expect("parsing the server response")
            .unwrap_method_responses()
    }

    /// `onSuccessUpdateEmail` earns a second method response, and the
    /// submission is the *first* of the two.  Reading the last one -- which is
    /// what jmap-client's `send_single` does -- found no creation and reported
    /// a delivered message as a failed send.
    #[test]
    fn the_submission_is_found_behind_the_implicit_update() {
        let parsed = responses(serde_json::json!({
            "sessionState": "abc",
            "methodResponses": [
                ["EmailSubmission/set", {
                    "accountId": "u1",
                    "created": {"c0": {"id": "S1"}}
                }, "s0"],
                ["Email/set", {
                    "accountId": "u1",
                    "updated": {"StnBpNCKXfQ7": null}
                }, "s0"]
            ]
        }));
        assert_eq!(parsed.len(), 2);

        let (submission, update) =
            split_submission_responses(parsed).expect("both responses are readable");

        submission
            .expect("the submission response is there")
            .created("c0")
            .expect("the submission was created");
        update.expect("the implicit update response is there");
    }

    /// A server that answers the submission alone is still understood; there is
    /// simply no update to report on.
    #[test]
    fn a_lone_submission_response_is_read_on_its_own() {
        let parsed = responses(serde_json::json!({
            "sessionState": "abc",
            "methodResponses": [
                ["EmailSubmission/set", {
                    "accountId": "u1",
                    "created": {"c0": {"id": "S1"}}
                }, "s0"]
            ]
        }));

        let (submission, update) =
            split_submission_responses(parsed).expect("the response is readable");

        assert!(submission.is_some());
        assert!(update.is_none());
    }

    /// A refused submission has to stay refused: this is the one case where
    /// failing the send is the honest answer.
    #[test]
    fn a_refused_submission_is_reported_as_an_error() {
        let parsed = responses(serde_json::json!({
            "sessionState": "abc",
            "methodResponses": [
                ["EmailSubmission/set", {
                    "accountId": "u1",
                    "notCreated": {"c0": {"type": "forbiddenFrom"}}
                }, "s0"]
            ]
        }));

        let (submission, _) = split_submission_responses(parsed).expect("the response is readable");

        assert!(
            submission
                .expect("the submission response is there")
                .created("c0")
                .is_err()
        );
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_string()).collect()
    }

    #[test]
    fn a_nested_mailbox_is_named_by_its_path() {
        let mut cache = cache(&[("mb-projects", "Projects", None), ("mb-elma", "Elma", None)]);
        let parents = HashMap::from([("mb-elma".to_string(), "mb-projects".to_string())]);

        assert_eq!(
            mailbox_path("mb-elma", &cache.by_id, &parents),
            "Projects/Elma"
        );

        // A server that files two mailboxes under each other does not get the
        // client stuck walking round them.
        let looped = HashMap::from([
            ("mb-elma".to_string(), "mb-projects".to_string()),
            ("mb-projects".to_string(), "mb-elma".to_string()),
        ]);
        assert!(mailbox_path("mb-elma", &cache.by_id, &looped).len() < 100);

        cache.by_id.get_mut("mb-elma").unwrap().path = "Projects/Elma".to_string();
        assert!(
            cache
                .folders()
                .contains(&MailboxKind::Folder(Folder::intern(
                    "mb-elma",
                    "Projects/Elma"
                )))
        );
        assert_eq!(
            labels_in(
                MailboxKind::Inbox,
                &email(&["mb-inbox", "mb-elma"], &[]),
                &cache
            ),
            ["Projects/Elma"],
            "a label is called what the folder is"
        );
    }

    #[test]
    fn a_message_without_its_last_label_goes_to_the_archive() {
        let without_news =
            |current: &[&str], archive| unlabelled_membership(&ids(current), "mb-news", archive);
        assert_eq!(
            without_news(&["mb-inbox", "mb-news"], Some("mb-archive")),
            Some(ids(&["mb-inbox"]))
        );
        assert_eq!(
            without_news(&["mb-news"], Some("mb-archive")),
            Some(ids(&["mb-archive"]))
        );
        assert_eq!(without_news(&["mb-news"], None), None);
    }

    #[test]
    fn a_new_label_goes_below_what_is_there_of_its_path() {
        let cache = cache(&[
            ("mb-projects", "Projects", None),
            // A name may have a slash in it.
            ("mb-odd", "Projects/2025/Old", None),
        ]);
        let split = |path| {
            let (known, missing) = cache.split_path(path);
            (known.map(|(id, _)| id.as_str()), missing)
        };
        assert_eq!(split("News"), (None, vec!["News"]));
        assert_eq!(split("A/B"), (None, vec!["A", "B"]));
        assert_eq!(split("Projects"), (Some("mb-projects"), vec![]));
        assert_eq!(
            split("Projects/Elma/UI"),
            (Some("mb-projects"), vec!["Elma", "UI"])
        );
        assert_eq!(split("Projects/2025/Old/X"), (Some("mb-odd"), vec!["X"]));
    }

    #[test]
    fn a_new_label_is_created_as_a_mailbox() {
        let mut created = 0;
        let (port, server) = fake_jmap_server_with(5, 0, move |_, body| {
            body.contains("Mailbox/set").then(|| {
                created += 1;
                method_responses(&[(
                    "Mailbox/set",
                    serde_json::json!({
                        "accountId": "u1", "oldState": "1", "newState": "2",
                        "created": {"c0": {"id": format!("new-{created}")}}
                    }),
                )])
            })
        });
        let backend = backend_at(port);

        let label = backend.create_label("Projects/Elma").expect("the label");

        assert_eq!(
            label,
            MailboxKind::Folder(Folder::intern("new-2", "Projects/Elma"))
        );
        assert!(
            backend
                .list_folders()
                .expect("the folders")
                .contains(&label)
        );
        let seen = server.join().expect("the server thread to finish");
        let created = |request: usize| {
            let request: serde_json::Value = serde_json::from_str(&seen[request].body).unwrap();
            request["methodCalls"][0][1]["create"]["c0"].clone()
        };
        assert_eq!(created(3)["name"], "Projects");
        assert!(created(3)["parentId"].is_null());
        assert_eq!(created(4)["name"], "Elma");
        assert_eq!(created(4)["parentId"], "new-1");
    }

    /// The mailboxes that `action` has the server put a message in that is in
    /// `current`.
    fn mailboxes_set_by(action: ActionType, current: &'static [&'static str]) -> serde_json::Value {
        let (port, server) = fake_jmap_server_with(5, 0, move |_, body| {
            if body.contains("Mailbox/get") {
                return Some(method_responses(&[(
                    "Mailbox/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "1", "notFound": [],
                        "list": [
                            {"id": "inbox", "name": "Inbox", "role": "inbox"},
                            {"id": "archive", "name": "Archive", "role": "archive"},
                            {"id": "news", "name": "News"}
                        ]
                    }),
                )]));
            }
            if body.contains("Email/set") {
                return Some(method_responses(&[(
                    "Email/set",
                    serde_json::json!({
                        "accountId": "u1", "oldState": "7", "newState": "8",
                        "updated": {"M1": null}
                    }),
                )]));
            }
            let mailboxes: serde_json::Map<_, _> = current
                .iter()
                .map(|id| ((*id).to_string(), serde_json::json!(true)))
                .collect();
            body.contains("Email/get").then(|| {
                method_responses(&[(
                    "Email/get",
                    serde_json::json!({
                        "accountId": "u1", "state": "7", "notFound": [],
                        "list": [{"id": "M1", "mailboxIds": mailboxes}]
                    }),
                )])
            })
        });
        let backend = backend_at(port);
        let inner = backend.inner().expect("a session");
        inner
            .runtime
            .block_on(async {
                let message = stored(1, fetched(1));
                let mut state = inner.state.lock().await;
                state.messages.insert(
                    1,
                    StoredMessage {
                        jmap_id: "M1".to_string(),
                        ..message
                    },
                );
                drop(state);
                inner.process_action(Action::new(action, 1)).await
            })
            .expect("the action to succeed");

        let seen = server.join().expect("the server thread to finish");
        let request: serde_json::Value = serde_json::from_str(&seen[4].body).unwrap();
        let set = &request["methodCalls"][0][1];
        assert_eq!(set["ifInState"], "7");
        set["update"]["M1"]["mailboxIds"].clone()
    }

    /// The mailboxes are written back whole.
    #[test]
    fn labelling_and_archiving_a_message_is_moving_it() {
        let news = MailboxKind::Folder(Folder::intern("news", "News"));
        let inbox = MailboxKind::Inbox;
        let filed = serde_json::json!({"news": true});

        assert_eq!(
            mailboxes_set_by(ActionType::AddLabel(news), &["inbox"]),
            serde_json::json!({"inbox": true, "news": true})
        );
        assert_eq!(
            mailboxes_set_by(ActionType::Archive, &["inbox", "news"]),
            filed
        );
        let to_news = ActionType::moving(inbox, news, false);
        assert_eq!(mailboxes_set_by(to_news, &["inbox"]), filed);
        let to_archive = ActionType::moving(news, MailboxKind::Archive, false);
        assert_eq!(
            mailboxes_set_by(to_archive, &["news"]),
            serde_json::json!({"archive": true})
        );
    }

    #[test]
    fn the_folder_list_opens_role_mailboxes_by_their_role() {
        let cache = cache(&[
            ("mb-inbox", "Inbox", Some(MailboxKind::Inbox)),
            ("mb-trash", "Papierkorb", Some(MailboxKind::Trash)),
            ("mb-receipts", "Receipts", None),
        ]);
        let folders = cache.folders();
        let receipts = MailboxKind::Folder(Folder::intern("mb-receipts", "Receipts"));

        for expected in [
            MailboxKind::Inbox,
            MailboxKind::Trash,
            MailboxKind::Starred,
            MailboxKind::Important,
            MailboxKind::AllMail,
            receipts,
        ] {
            assert!(folders.contains(&expected), "{expected:?} missing");
        }
        assert_eq!(folders.len(), 6);
        assert_eq!(
            cache.id_for_kind(receipts).map(String::as_str),
            Some("mb-receipts")
        );
        assert_eq!(
            labels_in(receipts, &email(&["mb-receipts", "mb-inbox"], &[]), &cache),
            ["Inbox"],
            "the folder that is open earns no label of its own"
        );
    }

    /// Where a message filed under `current` ends up when it is moved out of
    /// `from` and into `target`, in an account with every role.
    fn moved(current: &[&str], from: &[MailboxKind], target: &str) -> Vec<String> {
        let cache = cache(&[
            ("mb-inbox", "Inbox", Some(MailboxKind::Inbox)),
            ("mb-archive", "Archive", Some(MailboxKind::Archive)),
            ("mb-trash", "Trash", Some(MailboxKind::Trash)),
            ("mb-spam", "Spam", Some(MailboxKind::Spam)),
            ("mb-sent", "Sent", Some(MailboxKind::Sent)),
            ("mb-news", "Newsletters", None),
        ]);
        moved_membership(&ids(current), &cache.ids_for_kinds(from), target)
    }

    /// Where archiving a message filed under `current` leaves it.
    fn archived(current: &[&str]) -> Vec<String> {
        let sources = ids(&["mb-inbox", "mb-trash", "mb-spam"]);
        archived_membership(&ids(current), &sources, Some("mb-archive"))
            .expect("there is an archive")
    }

    #[test]
    fn nothing_is_archived_without_an_archive() {
        let inbox = ids(&["mb-inbox"]);
        assert_eq!(archived_membership(&inbox, &inbox, None), None);
        // Unless it is somewhere else.
        let both = ids(&["mb-inbox", "mb-news"]);
        assert_eq!(
            archived_membership(&both, &inbox, None),
            Some(ids(&["mb-news"]))
        );
    }

    /// The mailboxes of [`filing_cases`], with ids of their own.
    fn filing_cache() -> MailboxCache {
        cache(&[
            ("mb-inbox", "Posteingang", Some(MailboxKind::Inbox)),
            ("mb-archive", "Archiv", Some(MailboxKind::Archive)),
            ("mb-sent", "Gesendet", Some(MailboxKind::Sent)),
            ("mb-drafts", "Entwürfe", Some(MailboxKind::Drafts)),
            ("mb-trash", "Papierkorb", Some(MailboxKind::Trash)),
            ("mb-spam", "Spam", Some(MailboxKind::Spam)),
            ("Work", "Work", None),
            ("Home", "Home", None),
        ])
    }

    fn assert_filed(cases: Vec<filing_cases::Case>, filing: Filing) {
        let cache = filing_cache();
        for case in cases {
            let ids = |kinds: &[MailboxKind]| -> HashSet<String> {
                cache.ids_for_kinds(kinds).into_iter().collect()
            };
            let before = cache.ids_for_kinds(&case.before);
            let after = cache.membership_after(case.action(), &before, filing);
            let after: HashSet<String> = after.expect("the folders exist").into_iter().collect();
            assert_eq!(after, ids(&case.after), "{case:?}");

            let before: Vec<&str> = before.iter().map(String::as_str).collect();
            let data = email(&before, &["$flagged"]);
            let message = build_message(1, 1, 1, &data, &cache, Some(case.view)).unwrap();
            let stays = cache.stays_listed(case.view, &message, case.action(), filing);
            assert_eq!(stays, case.stays, "{case:?}");
        }
    }

    #[test]
    fn messages_are_archived_and_moved_with_labels() {
        assert_filed(filing_cases::with_labels(), Filing::Labels);
        // It is not said that there are none.
        assert_filed(filing_cases::with_labels(), Filing::Unknown);
    }

    #[test]
    fn messages_are_archived_and_moved_with_folders() {
        assert_filed(filing_cases::with_folders(), Filing::Folders);
    }

    /// All Mail and Starred list a message whichever folder it is in.
    #[test]
    fn a_message_stays_in_the_views_that_are_no_folder() {
        let cache = filing_cache();
        let home = filing_cases::home();
        let data = email(&["Work"], &["$flagged"]);
        for view in [MailboxKind::AllMail, MailboxKind::Starred] {
            let message = build_message(1, 1, 1, &data, &cache, Some(view)).unwrap();
            for (to, stays) in [
                (MailboxKind::Archive, true),
                (home, true),
                (MailboxKind::Trash, false),
            ] {
                let action = ActionType::moving(view, to, false);
                let found = cache.stays_listed(view, &message, action, Filing::Folders);
                assert_eq!(found, stays, "{view} to {to}");
            }
        }
        // The archive itself is one, though.
        let message = build_message(
            1,
            1,
            1,
            &email(&["mb-archive"], &[]),
            &cache,
            Some(MailboxKind::Archive),
        )
        .unwrap();
        for filing in [Filing::Folders, Filing::Labels] {
            let action = ActionType::moving(MailboxKind::Archive, home, false);
            assert!(!cache.stays_listed(MailboxKind::Archive, &message, action, filing));
        }
    }

    #[test]
    fn the_archive_is_only_a_label_of_what_is_nowhere_else() {
        let cache = standard_cache();
        let news = MailboxKind::Folder(Folder::intern("mb-news", "Newsletters"));
        let labels = |mailbox, ids: &[&str]| labels_in(mailbox, &email(ids, &["$flagged"]), &cache);

        assert_eq!(labels(news, &["mb-archive", "mb-news"]), ["Starred"]);
        assert_eq!(labels(MailboxKind::Starred, &["mb-archive"]), ["Archive"]);
        assert_eq!(
            labels(MailboxKind::Starred, &["mb-archive", "mb-news"]),
            ["Newsletters"]
        );
        assert_eq!(labels(MailboxKind::AllMail, &["mb-archive"]), ["Starred"]);
        assert_eq!(
            labels(MailboxKind::AllMail, &["mb-inbox"]),
            ["Inbox", "Starred"]
        );
    }

    #[test]
    fn all_mail_is_everything_but_spam_and_trash() {
        let cache = cache(&[
            ("mb-inbox", "Inbox", Some(MailboxKind::Inbox)),
            ("mb-trash", "Trash", Some(MailboxKind::Trash)),
            ("mb-spam", "Spam", Some(MailboxKind::Spam)),
        ]);
        let filter = cache.filter_for(MailboxKind::AllMail).unwrap();
        assert_eq!(
            serde_json::to_value(filter).unwrap(),
            serde_json::json!({"inMailboxOtherThan": ["mb-trash", "mb-spam"]})
        );
        let lists = |ids: &[&str]| email(ids, &[]).is_listed_in(MailboxKind::AllMail, &cache);
        assert!(lists(&["mb-inbox"]));
        assert!(lists(&["mb-news", "mb-trash"]));
        assert!(!lists(&["mb-trash"]));
        assert!(!lists(&["mb-spam"]));
    }

    /// Connects to a server that says `mail` about the mail of the account,
    /// and answers with the requests it took.
    fn connect_with_capability(mail: serde_json::Value, requests: usize) -> (JmapBackend, usize) {
        let base = Arc::new(Mutex::new(String::new()));
        let known = Arc::clone(&base);
        let (port, server) = fake_jmap_server_with(requests, 0, move |line, _| {
            line.starts_with("GET /.well-known/jmap ").then(|| {
                let mut session = fake_session(&known.lock().unwrap());
                session["accounts"]["u1"]["accountCapabilities"][URI::Mail.as_ref()] = mail.clone();
                session.to_string()
            })
        });
        *base.lock().unwrap() = format!("http://127.0.0.1:{port}");
        let backend = backend_at(port);
        backend.inner().expect("the connection to succeed");
        let seen = server.join().expect("the server thread to finish");
        (backend, seen.len())
    }

    #[test]
    fn the_archive_is_all_mail_if_a_message_can_be_in_several_mailboxes() {
        let mail = |limit: Option<usize>, depth: Option<usize>| {
            serde_json::json!({
                "maxMailboxesPerEmail": limit,
                "maxMailboxDepth": depth,
                "maxSizeMailboxName": 490,
                "maxSizeAttachmentsPerEmail": 50_000_000,
                "emailQuerySortOptions": [],
                "mayCreateTopLevelMailbox": true
            })
        };
        let several = (Filing::Labels, MailboxKind::AllMail);
        let one = (Filing::Folders, MailboxKind::Archive);
        // To connect: the session, the mailboxes and the identities.  Without a
        // depth, jmap-client loses all of it, and the session is read again.
        for (mail, expected, requests) in [
            (mail(Some(1000), Some(10)), several, 3),
            (mail(None, Some(10)), several, 3),
            (mail(Some(1), Some(10)), one, 3),
            (mail(Some(1000), None), several, 4),
            (mail(None, None), several, 4),
            (mail(Some(1), None), one, 4),
            (
                serde_json::json!({}),
                (Filing::Unknown, MailboxKind::Archive),
                4,
            ),
        ] {
            let (backend, seen) = connect_with_capability(mail.clone(), requests);
            assert_eq!(seen, requests, "{mail}");
            assert_eq!(
                (backend.filing(), backend.archive_view()),
                expected,
                "{mail}"
            );
            assert_eq!(backend.has_labels(), expected.0 != Filing::Folders);
            // It is not starred, so there is nothing to keep it there.
            let message = stored(1, fetched(1)).message;
            assert!(!backend.stays_listed(MailboxKind::Starred, &message, ActionType::Archive));
        }
    }

    #[test]
    fn filing_a_message_takes_it_out_of_the_folder_it_is_listed_in() {
        let news = MailboxKind::Folder(Folder::intern("mb-news", "News"));
        assert_eq!(move_sources(&news), [news]);
        assert_eq!(move_sources(&MailboxKind::Trash), [MailboxKind::Trash]);
        assert_eq!(
            move_sources(&MailboxKind::Starred),
            [MailboxKind::Inbox, MailboxKind::Archive]
        );
    }

    /// RFC 8621 shows a message that is in the trash and somewhere else in
    /// both places, so archiving one from Trash or Spam has to take it out.
    #[test]
    fn archiving_rescues_a_message_from_trash_or_spam() {
        assert_eq!(archived(&["mb-trash"]), ids(&["mb-archive"]));
        assert_eq!(archived(&["mb-spam", "mb-news"]), ids(&["mb-news"]));
    }

    #[test]
    fn moving_back_to_the_inbox_leaves_trash_spam_and_archive() {
        assert_eq!(
            moved(&["mb-trash", "mb-news"], &RESTORE_FROM, "mb-inbox"),
            ids(&["mb-news", "mb-inbox"])
        );
        assert_eq!(
            moved(&["mb-archive", "mb-spam"], &RESTORE_FROM, "mb-inbox"),
            ids(&["mb-inbox"])
        );
    }

    /// The read/unread toggle goes through the same move, so a message filed
    /// somewhere the move does not come from -- Sent, here -- has to stay
    /// there rather than be carried off to the inbox.
    #[test]
    fn a_move_from_elsewhere_only_adds_the_target() {
        assert_eq!(
            moved(&["mb-sent"], &RESTORE_FROM, "mb-inbox"),
            ids(&["mb-sent", "mb-inbox"])
        );
    }

    #[test]
    fn a_message_already_in_the_target_is_not_filed_there_twice() {
        assert_eq!(
            moved(&["mb-inbox", "mb-news"], &RESTORE_FROM, "mb-inbox"),
            ids(&["mb-inbox", "mb-news"])
        );
    }

    /// A move only retries when the server says its read went stale; any
    /// other refusal is final.
    #[test]
    fn only_a_stale_read_counts_as_a_state_mismatch() {
        let method_error = |kind: &str| {
            let error: jmap_client::core::error::MethodError =
                serde_json::from_value(serde_json::json!({ "type": kind }))
                    .expect("parsing the method error");
            JmapError::from(jmap_client::Error::Method(error))
        };

        assert!(is_state_mismatch(&method_error("stateMismatch")));
        assert!(!is_state_mismatch(&method_error("invalidArguments")));
        assert!(!is_state_mismatch(&JmapError::from(
            jmap_client::Error::Server("503 Service Unavailable".to_string())
        )));
    }

    /// Message `id` as the mailbox query returns it, arriving at `received_at`.
    fn fetched_at(id: MessageId, received_at: i64) -> FetchedEmail {
        let mut data = email(&["mb-inbox"], &[]);
        data.jmap_id = format!("M{id}");
        data.received_at = Some(received_at);
        data
    }

    /// Message `id`, arriving an hour before message `id - 1`: the lower the
    /// id, the nearer the top of the mailbox.
    fn fetched(id: MessageId) -> FetchedEmail {
        fetched_at(id, 1_000_000 - id as i64 * 3600)
    }

    fn stored(id: MessageId, data: FetchedEmail) -> StoredMessage {
        let message = build_message(
            id,
            id as u32,
            1,
            &data,
            &standard_cache(),
            Some(MailboxKind::Inbox),
        )
        .expect("message builds");
        StoredMessage {
            message,
            jmap_id: data.jmap_id,
            received_at: data.received_at,
        }
    }

    /// The Inbox listing `ids`, with the backfill having read `read` places.
    fn listing(ids: &[MessageId], read: usize) -> JmapState {
        let mut state = JmapState {
            current_mailbox: Some(MailboxKind::Inbox),
            highest_received_index: read,
            ..JmapState::default()
        };
        for &id in ids {
            state.messages.insert(id, stored(id, fetched(id)));
            state.current_sequence.push(id);
        }
        state
    }

    /// The top of the mailbox as a refresh fetches it.
    fn first_page(
        emails: Vec<(MessageId, FetchedEmail)>,
        has_more: bool,
    ) -> (Vec<(MessageId, StoredMessage)>, PageCoverage) {
        let (ids, emails): (Vec<MessageId>, Vec<FetchedEmail>) = emails.into_iter().unzip();
        let coverage = PageCoverage::of(&emails, 0, has_more);
        let page = ids
            .into_iter()
            .zip(emails)
            .map(|(id, data)| (id, stored(id, data)))
            .collect();
        (page, coverage)
    }

    fn page_of(
        ids: &[MessageId],
        has_more: bool,
    ) -> (Vec<(MessageId, StoredMessage)>, PageCoverage) {
        first_page(ids.iter().map(|&id| (id, fetched(id))).collect(), has_more)
    }

    /// Before this, a refresh kept every message it had ever listed, so a
    /// message moved or deleted elsewhere stayed on screen for good.
    #[test]
    fn a_message_missing_from_the_top_of_the_mailbox_has_left() {
        let mut state = listing(&[1, 2, 3, 4, 5, 6], 6);
        let (page, coverage) = page_of(&[1, 3, 4], true);

        let removed = state.apply_page(page, &coverage, 3);

        assert_eq!(removed, vec![2]);
        assert_eq!(state.current_sequence, vec![1, 3, 4, 5, 6]);
        // Gone from the listing, but an action queued against it before the
        // refresh still has an email to aim at.
        assert_eq!(
            state.messages.get(&2).map(|stored| stored.jmap_id.as_str()),
            Some("M2")
        );
    }

    /// A message that is simply further down than the page reaches has not
    /// gone anywhere -- including one a new arrival has just pushed off it.
    #[test]
    fn a_message_past_the_end_of_the_page_stays() {
        let mut state = listing(&[1, 2, 3, 4, 5, 6], 6);
        let newest = fetched_at(7, 2_000_000);
        let (page, coverage) =
            first_page(vec![(7, newest), (1, fetched(1)), (2, fetched(2))], true);

        let removed = state.apply_page(page, &coverage, 3);

        assert!(removed.is_empty(), "{removed:?}");
        assert_eq!(state.current_sequence, vec![7, 1, 2, 3, 4, 5, 6]);
        assert_eq!(state.highest_received_index, 6);
    }

    /// A page that runs to the end of the mailbox leaves nowhere else for a
    /// missing message to be, however long ago it arrived.
    #[test]
    fn a_page_that_reaches_the_end_vouches_for_the_whole_mailbox() {
        let mut state = listing(&[1, 2, 3], 3);
        let (page, coverage) = page_of(&[1, 2], false);

        let removed = state.apply_page(page, &coverage, 2);

        assert_eq!(removed, vec![3]);
        assert_eq!(state.current_sequence, vec![1, 2]);
    }

    /// Messages that arrived in the same second sort in whatever order the
    /// server picks, so one missing from the page may sit just past its end.
    #[test]
    fn a_message_tied_with_the_oldest_on_the_page_stays() {
        let mut state = listing(&[1, 2, 3], 3);
        let tied = fetched(2).received_at;
        if let Some(stored) = state.messages.get_mut(&3) {
            stored.received_at = tied;
        }
        let (page, coverage) = page_of(&[1, 2], true);

        let removed = state.apply_page(page, &coverage, 2);

        assert!(removed.is_empty(), "{removed:?}");
        assert_eq!(state.current_sequence, vec![1, 2, 3]);
    }

    /// The backfill reads the mailbox by position.  Every message that leaves
    /// from above its cursor moves the rest up a place, and a cursor that
    /// stayed put would skip one message for each -- leaving it on screen as a
    /// row that never finishes loading.
    #[test]
    fn the_backfill_resumes_where_the_unread_messages_now_start() {
        // Ten messages; the first page and one backfill batch have read six.
        let mut state = listing(&[1, 2, 3, 4, 5, 6], 6);
        // Message 2 is archived, so 7 is now the sixth message in the mailbox.
        let mailbox: Vec<MessageId> = (1..=10).filter(|id| *id != 2).collect();
        let (page, coverage) = page_of(&[1, 3, 4], true);

        state.apply_page(page, &coverage, 3);

        assert_eq!(mailbox[state.next_cursor_index()], 7);
    }

    /// Only a page from the top of the mailbox says anything about what is
    /// missing from it.
    #[test]
    fn a_page_from_further_down_vouches_for_nothing() {
        let coverage = PageCoverage::of(&[fetched(5), fetched(6)], 4, false);

        assert!(!coverage.covers(fetched(1).received_at));
        assert!(!coverage.covers(fetched(9).received_at));
    }
}
