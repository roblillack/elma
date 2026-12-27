//! What Elma keeps of the mail on a server, so as not to load it again.
//!
//! There are two caches: one for what the message list shows, and one for the
//! messages themselves.  Neither is ever a source of truth.  The rules that
//! keep them from getting out of step with the server:
//!
//! * Only what a server promises never to change is taken from here without
//!   asking: the headers and the content of a message that is known to exist.
//!   *Which* messages exist always comes from the server.
//! * What can change -- flags, keywords, folders -- is stored together with the
//!   server's own mark for the state it was read at, and used again only after
//!   the server has said what has changed since.
//! * That mark and the data it stands for are written in one transaction.
//! * A server that breaks one of the promises this depends on is not given the
//!   benefit of the doubt: the cache is emptied, set aside for the rest of the
//!   run, and the user is told.
//! * No failure in here is a failure to show mail.  It is as if there were no
//!   cache.
//!
//! How the promises are checked is up to the backends, as it depends on the
//! protocol.

mod content;
mod headers;

use anyhow::Result;
use content::ContentStore;
use headers::HeaderStore;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};
use tokio::runtime::{Handle, RuntimeFlavor};

pub(crate) use headers::{Folder, Position};

/// What is left of an account that is not configured any more is deleted after
/// this long.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How much of the messages themselves to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentLimit {
    Nothing,
    /// In all accounts together.
    Bytes(u64),
    Everything,
}

/// The caches of all accounts.
#[derive(Clone)]
pub struct Cache {
    folder: PathBuf,
    /// Whether to keep what the message list shows.
    keeps_headers: bool,
    content: Option<Arc<ContentStore>>,
    in_use: Arc<InUse>,
}

/// Keeps other Elmas from deleting what this one keeps, for as long as it is
/// around.
struct InUse {
    _locks: Vec<File>,
}

impl Cache {
    /// The caches in `folder`.  What is there from a time when more was to be
    /// kept is deleted, unless another Elma still keeps it.
    pub fn new(folder: PathBuf, keeps_headers: bool, content: ContentLimit) -> Self {
        let content_folder = folder.join("content");
        let header_folder = folder.join("headers");
        let limit = match content {
            ContentLimit::Nothing => None,
            ContentLimit::Bytes(limit) => Some(Some(limit)),
            ContentLimit::Everything => Some(None),
        };
        let mut locks = Vec::new();
        for (folder, is_kept) in [
            (&header_folder, keeps_headers),
            (&content_folder, limit.is_some()),
        ] {
            if is_kept {
                locks.extend(claim(folder));
            } else {
                remove_unclaimed(folder);
            }
        }
        let content = limit.map(|limit| Arc::new(ContentStore::new(content_folder, limit)));
        if let Some(store) = &content {
            // The limit may be a lower one than the last time.
            let store = Arc::clone(store);
            std::thread::spawn(move || {
                store.remove_abandoned();
                store.enforce_limit();
            });
        }
        Self {
            folder,
            keeps_headers,
            content,
            in_use: Arc::new(InUse { _locks: locks }),
        }
    }

    /// Delete what is left of accounts that are not among those of `users`, once
    /// nobody has used it for some time.  They may be in the configuration of
    /// another Elma.
    ///
    /// It does not matter which server an account is on: that of a JMAP account
    /// has to be asked before the name of its files is known.
    pub fn remove_forgotten(&self, users: &[String]) {
        let content_folder = self.folder.join("content");
        let header_folder = self.folder.join("headers");
        let mut names = HashSet::new();
        for folder in [&content_folder, &header_folder] {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                if let Ok(name) = entry.file_name().into_string() {
                    names.insert(name.strip_suffix(".redb").unwrap_or(&name).to_string());
                }
            }
        }
        let users: HashSet<String> = users.iter().map(|user| readable_name(user)).collect();
        for name in names {
            if user_of(&name).is_none_or(|user| users.contains(user)) {
                continue;
            }
            let headers = header_folder.join(format!("{name}.redb"));
            let is_recent = |time: SystemTime| {
                let age = SystemTime::now().duration_since(time);
                // It is an error for it to be in the future.
                age.map_or(true, |age| age < FORGOTTEN_AFTER)
            };
            let last_opened = fs::metadata(&headers).and_then(|file| file.modified());
            if last_opened.is_ok_and(is_recent)
                || content::last_used(&content_folder.join(&name)).is_some_and(is_recent)
                || HeaderStore::is_in_use(&headers)
            {
                continue;
            }
            if let Some(content) = &self.content {
                let _ = content.remove(&[&name]);
            }
            let _ = fs::remove_file(headers);
        }
    }

    /// The cache of the account that `user` and all of `identity` stand for.
    /// Nothing is read before it is first used.
    pub fn account(&self, user: &str, identity: &[&str]) -> AccountCache {
        let name = account_name(user, identity);
        let headers = if self.keeps_headers {
            let path = self.folder.join("headers").join(format!("{name}.redb"));
            Headers::Unopened(path)
        } else {
            Headers::Closed
        };
        AccountCache {
            headers: Mutex::new(headers),
            content: Mutex::new(self.content.clone()),
            name,
            trouble: Mutex::new(None),
            reported: Mutex::default(),
            _in_use: Arc::clone(&self.in_use),
        }
    }
}

/// The file that is locked by every Elma that has a use for `folder`.
fn open_lock(folder: &Path) -> io::Result<File> {
    let options = File::options().create(true).append(true).clone();
    options.open(folder.with_extension("lock"))
}

/// Have `folder` left alone by others until the result is dropped.  Where files
/// cannot be locked, it has to do without.
fn claim(folder: &Path) -> Option<File> {
    crate::private_file::create_folder(folder.parent()?).ok()?;
    let file = open_lock(folder).ok()?;
    file.try_lock_shared().ok()?;
    Some(file)
}

/// Delete `folder`, unless somebody else has [claimed](claim) it.
fn remove_unclaimed(folder: &Path) {
    if !folder.exists() {
        return;
    }
    let lock = open_lock(folder);
    if let Ok(file) = &lock
        && let Err(TryLockError::WouldBlock) = file.try_lock()
    {
        return;
    }
    if let Err(err) = fs::remove_dir_all(folder)
        && err.kind() != io::ErrorKind::NotFound
    {
        eprintln!("Warning: unable to remove {}: {err}", folder.display());
    }
}

/// The user in the name of an account's files.  `None` if it is the name of
/// something else.
fn user_of(account_name: &str) -> Option<&str> {
    let (user, digest) = account_name.rsplit_once('-')?;
    let is_digest = digest.len() == 32 && digest.bytes().all(|it| it.is_ascii_hexdigit());
    is_digest.then_some(user)
}

/// What the files of an account are called: something the user recognises, and
/// something no other account has.
fn account_name(user: &str, identity: &[&str]) -> String {
    let mut whole = vec![user];
    whole.extend(identity);
    // No part can contain the separator, so no two lists read the same.
    let digest = digest(&whole.join("\0"));
    format!("{}-{digest}", readable_name(user))
}

/// As much of `user` as can be in the name of a file.
fn readable_name(user: &str) -> String {
    let readable: String = user
        .chars()
        .take(40)
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '@' | '.' | '-' | '_' => c,
            _ => '_',
        })
        .collect();
    readable.trim_start_matches('.').to_string()
}

/// A name for `text` that can be used for a file.
pub(crate) fn digest(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

enum Headers {
    /// The file is there, or will be.
    Unopened(PathBuf),
    Open(HeaderStore),
    /// Not to be used in this run.
    Closed,
}

/// The cache of one account.
///
/// Nothing in here returns an error.  If the cache cannot be used, there is
/// nothing in it, and [`Self::take_trouble`] says why.
pub struct AccountCache {
    headers: Mutex<Headers>,
    content: Mutex<Option<Arc<ContentStore>>>,
    /// Its folder among the content.
    name: String,
    /// Something the user has not been told yet.
    trouble: Mutex<Option<String>>,
    /// All they were to be told.
    reported: Mutex<HashSet<String>>,
    _in_use: Arc<InUse>,
}

impl AccountCache {
    /// Why the cache is not in use, the first time this is asked.
    pub(crate) fn take_trouble(&self) -> Option<String> {
        lock(&self.trouble).take()
    }

    /// Whether what the message list shows is kept.  Opens the file.
    pub(crate) fn keeps_headers(&self) -> bool {
        self.with_headers(|_| Ok(())).is_some()
    }

    /// Do not use the cache any more, as the server cannot be relied upon for
    /// `reason`.  Nothing it is responsible for is kept.
    pub(crate) fn distrust(&self, reason: &str) {
        // The headers go last: without them, nobody knows what else there is
        // to delete, should this be interrupted.
        if let Some(content) = lock(&self.content).take() {
            // What cannot be deleted is not going to be read, either.
            let _ = content.remove(&[&self.name]);
        }
        self.with_headers(HeaderStore::delete);
        *lock(&self.headers) = Headers::Closed;
        self.report(reason);
    }

    /// Do not use the cache any more in this run, for `reason`.  There is
    /// nothing wrong with what is in it.
    pub(crate) fn set_aside(&self, reason: &str) {
        *lock(&self.headers) = Headers::Closed;
        *lock(&self.content) = None;
        self.report(reason);
    }

    /// Have the user told that something is not cached, unless they have been.
    pub(crate) fn report(&self, reason: &str) {
        let trouble = format!("Not using the cache: {reason}.");
        if lock(&self.reported).insert(trouble.clone()) {
            *lock(&self.trouble) = Some(trouble);
        }
    }

    /// Run `f` on the open file, if it can be used.  It is not used again once
    /// something has gone wrong.
    fn with_headers<T>(&self, f: impl FnOnce(&HeaderStore) -> Result<T>) -> Option<T> {
        blocking(|| self.with_headers_here(f))
    }

    fn with_headers_here<T>(&self, f: impl FnOnce(&HeaderStore) -> Result<T>) -> Option<T> {
        let mut headers = lock(&self.headers);
        if let Headers::Unopened(path) = &*headers {
            *headers = match HeaderStore::open(path) {
                Ok(Some(store)) => Headers::Open(store),
                // Another Elma has it.  Two that share it could overwrite what
                // the other one knows better, and the second is rarely there
                // for longer than it takes to write a message.
                Ok(None) => Headers::Closed,
                Err(err) => {
                    self.report(&format!("{err:#}"));
                    Headers::Closed
                }
            };
        }
        let Headers::Open(store) = &*headers else {
            return None;
        };
        match headers::guarded(|| f(store)) {
            Ok(value) => Some(value),
            Err(err) => {
                self.report(&format!("{err:#}"));
                if headers::is_unreadable(&err) {
                    // Or it would be the same the next time.
                    let _ = headers::guarded(|| store.delete());
                }
                let failed = std::mem::replace(&mut *headers, Headers::Closed);
                // After a panic, closing it may well be the next one.
                let _ = headers::guarded(|| {
                    drop(failed);
                    Ok(())
                });
                None
            }
        }
    }

    /// What is known of the folder `name` under `uid_validity`.  Whatever is
    /// there from another one is about other messages, and is dropped.
    pub(crate) fn folder<T: DeserializeOwned>(
        &self,
        name: &str,
        uid_validity: u32,
    ) -> Option<Folder<T>> {
        self.with_headers(|store| store.folder(name, uid_validity))
            .flatten()
    }

    /// Start over with the folder `name`: nothing is known of it but where it
    /// is at.
    pub(crate) fn begin_folder(&self, name: &str, uid_validity: u32, position: &Position) {
        self.with_headers(|store| store.begin_folder(name, uid_validity, position));
    }

    /// Bring the folder `name` up to `position`: without the messages `gone`,
    /// and with those in `changed` as they are now.
    pub(crate) fn update_folder<T: Serialize>(
        &self,
        name: &str,
        uid_validity: u32,
        position: &Position,
        gone: &[u32],
        changed: &[(u32, T)],
    ) {
        self.with_headers(|store| store.update_folder(name, uid_validity, position, gone, changed));
    }

    /// Add messages to the folder `name`, if it is still the one with
    /// `uid_validity`.
    pub(crate) fn add_messages<T: Serialize>(
        &self,
        name: &str,
        uid_validity: u32,
        messages: &[(u32, T)],
    ) {
        self.with_headers(|store| store.add_messages(name, uid_validity, messages));
    }

    /// Forget every folder that is not among `names`.
    pub(crate) fn retain_folders(&self, names: &HashSet<String>) {
        self.with_headers(|store| store.retain_folders(names));
        let folders: HashSet<String> = names.iter().map(|name| digest(name)).collect();
        self.retain_content(&[], |folder| folders.contains(folder));
    }

    /// The state of the account that the emails in here are known to be in.
    pub(crate) fn state(&self) -> Option<String> {
        self.with_headers(HeaderStore::state).flatten()
    }

    /// Go from the state `from` to `to`, in which nothing is known about the
    /// emails in `stale` any more.
    pub(crate) fn advance(&self, from: &str, to: &str, stale: &[String]) {
        self.with_headers(|store| store.advance(from, to, stale));
    }

    /// Those of the emails `ids` that are in here.
    pub(crate) fn emails<T: DeserializeOwned>(&self, ids: &[String]) -> HashMap<String, T> {
        self.with_headers(|store| store.emails(ids))
            .unwrap_or_default()
    }

    /// The ids of up to `count` of the emails that are in here.
    pub(crate) fn some_emails(&self, count: usize) -> Vec<String> {
        self.with_headers(|store| store.some_emails(count))
            .unwrap_or_default()
    }

    /// Add emails that were read in the state `read_at`, after the cache had
    /// been in the state `asked_at`.
    ///
    /// If it has moved on from there, one of them may have changed in between.
    /// As there is no telling which, none is added.
    pub(crate) fn add_emails<T: Serialize>(
        &self,
        asked_at: Option<&str>,
        read_at: &str,
        emails: &[(String, T)],
    ) {
        self.with_headers(|store| store.add_emails(asked_at, read_at, emails));
    }

    /// Forget everything about the account, to start over.
    pub(crate) fn clear(&self) {
        self.remove_content(&[]);
        if let Some(path) = self.with_headers(HeaderStore::delete) {
            let mut headers = lock(&self.headers);
            // Lets go of the old file before there is a new one.
            *headers = Headers::Closed;
            *headers = Headers::Unopened(path);
        }
    }

    /// Whether the messages themselves are kept.
    pub(crate) fn keeps_content(&self) -> bool {
        lock(&self.content).is_some()
    }

    fn with_content<T>(&self, f: impl FnOnce(&ContentStore) -> io::Result<T>) -> Option<T> {
        let store = lock(&self.content).clone()?;
        match blocking(|| f(&store)) {
            Ok(value) => Some(value),
            Err(err) => {
                self.report(&format!("messages cannot be kept: {err}"));
                *lock(&self.content) = None;
                None
            }
        }
    }

    /// The path of something in the account.
    fn at<'a>(&'a self, path: &[&'a str]) -> Vec<&'a str> {
        let mut whole = vec![self.name.as_str()];
        whole.extend(path);
        whole
    }

    /// What is stored at `path`, each part of which has to be good for the name
    /// of a file.
    pub(crate) fn content(&self, path: &[&str]) -> Option<Vec<u8>> {
        self.with_content(|store| store.get(&self.at(path)))
            .flatten()
    }

    pub(crate) fn add_content(&self, path: &[&str], content: &[u8]) {
        self.with_content(|store| store.put(&self.at(path), content));
    }

    /// Delete `path` and all that is below it.
    pub(crate) fn remove_content(&self, path: &[&str]) {
        self.with_content(|store| store.remove(&self.at(path)));
    }

    /// Delete everything right below `path` whose name `keep` has no use for.
    pub(crate) fn retain_content(&self, path: &[&str], keep: impl Fn(&str) -> bool) {
        self.with_content(|store| store.retain(&self.at(path), keep));
    }
}

/// Run `f`, which may take its time with the disk, without holding up what else
/// is to run on this thread.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    let is_shared = Handle::try_current()
        .is_ok_and(|runtime| runtime.runtime_flavor() == RuntimeFlavor::MultiThread);
    if is_shared {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// The lock, whatever became of whoever held it last: everything behind one is
/// replaced in one go.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(folder: &std::path::Path) -> Cache {
        Cache::new(folder.to_path_buf(), true, ContentLimit::Everything)
    }

    #[test]
    fn accounts_are_told_apart() {
        let names = [
            account_name("rob@example.com", &["imap", "a"]),
            account_name("rob@example.com", &["imap", "b"]),
            account_name("rob@example.com", &["imapa"]),
            account_name("rob_example.com", &["imap", "a"]),
        ];
        let distinct: HashSet<_> = names.iter().collect();
        assert_eq!(distinct.len(), names.len());
        assert!(names[0].starts_with("rob@example.com-"));
        assert!(!account_name("../x", &[]).contains('/'));
        assert!(!account_name("../x", &[]).starts_with('.'));
    }

    #[test]
    fn a_distrusted_cache_is_emptied_and_says_so_once() {
        let folder = tempfile::tempdir().unwrap();
        let caches = cache(folder.path());
        let account = caches.account("rob", &[]);
        account.begin_folder("INBOX", 1, &Position::default());
        account.add_messages("INBOX", 1, &[(1, "one")]);
        account.add_content(&["a", "1"], b"one");
        assert_eq!(account.content(&["a", "1"]).unwrap(), b"one");

        account.distrust("the server lies");
        assert_eq!(
            account.take_trouble().as_deref(),
            Some("Not using the cache: the server lies.")
        );
        assert_eq!(account.take_trouble(), None);
        account.add_messages("INBOX", 1, &[(1, "one")]);
        account.add_content(&["a", "1"], b"one");
        assert!(account.folder::<String>("INBOX", 1).is_none());
        assert!(account.content(&["a", "1"]).is_none());
        drop(account);

        let again = caches.account("rob", &[]);
        assert!(again.folder::<String>("INBOX", 1).is_none());
        assert!(again.content(&["a", "1"]).is_none());
        assert_eq!(again.take_trouble(), None);
    }

    /// Emptying a database takes room, of all things, and gives none back.
    #[test]
    fn what_is_forgotten_takes_up_no_room() {
        let folder = tempfile::tempdir().unwrap();
        let account = cache(folder.path()).account("rob", &[]);
        let path = folder
            .path()
            .join(format!("headers/{}.redb", account_name("rob", &[])));
        let size = || fs::metadata(&path).map_or(0, |metadata| metadata.len());
        let emails = [("a".to_string(), "x".repeat(20_000_000))];
        account.add_emails(None, "s1", &emails);
        assert!(size() > 20_000_000);

        account.clear();
        assert_eq!(account.state(), None);
        assert!(size() < 10_000_000, "{}", size());
        account.add_emails(None, "s2", &[("a".to_string(), "A")]);
        assert_eq!(account.state().as_deref(), Some("s2"), "it goes on");
        assert_eq!(account.take_trouble(), None);

        account.distrust("the server lies");
        assert!(!path.exists());
    }

    /// The database is in order, but what is in it is not.
    #[test]
    fn nonsense_in_the_cache_is_only_found_once() {
        let folder = tempfile::tempdir().unwrap();
        let open = || cache(folder.path()).account("rob", &[]);
        let account = open();
        account.begin_folder("INBOX", 1, &Position::default());
        account.with_headers(|store| store.add_nonsense("INBOX", 5));
        assert_eq!(account.folder::<String>("INBOX", 1), None);
        assert!(account.take_trouble().is_some());
        assert!(!account.keeps_headers());
        drop(account);

        let account = open();
        assert_eq!(account.folder::<String>("INBOX", 1), None);
        account.begin_folder("INBOX", 1, &Position::default());
        assert!(account.folder::<String>("INBOX", 1).is_some());
        assert_eq!(account.take_trouble(), None);
    }

    /// Even in the middle of a change.
    #[test]
    fn a_panic_of_the_database_is_survived() {
        let folder = tempfile::tempdir().unwrap();
        let open = || cache(folder.path()).account("rob", &[]);
        for is_writing in [false, true] {
            let account = open();
            account.begin_folder("INBOX", 1, &Position::default());
            let result = account.with_headers(|store| -> Result<()> {
                if is_writing {
                    store.panic_while_writing();
                }
                panic!("this is part of a test")
            });
            assert_eq!(result, None);
            assert_eq!(
                account.take_trouble().as_deref(),
                Some("Not using the cache: the file makes no sense.")
            );
            assert!(!account.keeps_headers());
            drop(account);

            let account = open();
            assert_eq!(account.folder::<String>("INBOX", 1), None);
            assert!(account.keeps_headers());
            assert_eq!(account.take_trouble(), None);
        }
    }

    /// A second Elma does without, and leaves the first one's alone.
    #[test]
    fn only_one_at_a_time_has_the_headers() {
        let folder = tempfile::tempdir().unwrap();
        let caches = cache(folder.path());
        let first = caches.account("rob", &[]);
        first.begin_folder("INBOX", 1, &Position::default());
        let second = caches.account("rob", &[]);
        assert!(!second.keeps_headers());
        assert_eq!(second.take_trouble(), None, "which is nothing to report");
        assert!(first.keeps_headers());
        drop((first, second));
        assert!(caches.account("rob", &[]).keeps_headers());
    }

    #[test]
    fn what_is_not_to_be_kept_any_more_is_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let account = cache(folder.path()).account("rob", &[]);
        account.begin_folder("INBOX", 1, &Position::default());
        account.add_content(&["1"], b"one");
        drop(account);
        assert!(folder.path().join("content").exists());

        let account = Cache::new(folder.path().to_path_buf(), true, ContentLimit::Nothing)
            .account("rob", &[]);
        assert!(!folder.path().join("content").exists());
        assert!(account.keeps_headers());
        assert!(!account.keeps_content());
        drop(account);

        let none = Cache::new(folder.path().to_path_buf(), false, ContentLimit::Nothing);
        assert!(!folder.path().join("headers").exists());
        assert!(!none.account("rob", &[]).keeps_headers());
        assert!(!folder.path().join("headers").exists());
    }

    /// The backends share a few threads among all that they do at once.
    #[test]
    fn a_slow_disk_does_not_hold_up_anything_else() {
        let folder = tempfile::tempdir().unwrap();
        let account = Arc::new(cache(folder.path()).account("rob", &[]));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        for is_header in [true, false] {
            let (sender, receiver) = std::sync::mpsc::channel();
            let account = Arc::clone(&account);
            let slow = runtime.spawn(async move {
                tokio::spawn(async move { sender.send(()) });
                let wait = || receiver.recv_timeout(Duration::from_secs(2)).is_ok();
                if is_header {
                    account.with_headers(|_| Ok(wait()))
                } else {
                    account.with_content(|_| Ok(wait()))
                }
            });
            assert_eq!(runtime.block_on(slow).unwrap(), Some(true));
        }
    }

    /// An Elma that was killed leaves files behind that it was still writing.
    #[test]
    fn files_that_were_never_finished_are_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let unfinished = folder.path().join("content/.tmp");
        fs::create_dir_all(&unfinished).unwrap();
        let [recent, old] = ["recent", "old"].map(|name| unfinished.join(format!(".{name}")));
        fs::write(&recent, "x").unwrap();
        fs::write(&old, "x").unwrap();
        let yesterday = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
        let file = File::options().write(true).open(&old).unwrap();
        file.set_modified(yesterday).unwrap();
        let _cache = cache(folder.path());
        for _ in 0..500 {
            if !old.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!old.exists());
        assert!(recent.exists());
    }

    /// Another Elma may be running with other settings.
    #[test]
    fn what_another_one_keeps_is_not_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let first = cache(folder.path()).account("rob", &[]);
        first.begin_folder("INBOX", 1, &Position::default());
        first.add_content(&["1"], b"one");
        let without = || Cache::new(folder.path().to_path_buf(), false, ContentLimit::Nothing);

        let second = without().account("rob", &[]);
        assert!(!second.keeps_headers() && !second.keeps_content());
        assert_eq!(first.content(&["1"]).unwrap(), b"one");
        assert_eq!(first.take_trouble(), None);
        drop((first, second));
        let first = cache(folder.path()).account("rob", &[]);
        assert!(first.folder::<String>("INBOX", 1).is_some());
        assert_eq!(first.content(&["1"]).unwrap(), b"one");
        drop(first);

        // Nobody has a use for it any more.
        without();
        assert!(!folder.path().join("headers").exists());
        assert!(!folder.path().join("content").exists());
    }

    /// The files of accounts that are not in the configuration any more.
    #[test]
    fn what_is_left_of_an_account_is_deleted_after_30_days() {
        let folder = tempfile::tempdir().unwrap();
        let of = |user: &str, part: &str, extension: &str| {
            let name = account_name(user, &["imap"]);
            folder.path().join(part).join(name + extension)
        };
        let headers_of = |user: &str| of(user, "headers", ".redb");
        let content_of = |user: &str| of(user, "content", "").join("1");
        let set_age = |path: &Path, days: u64| {
            let time = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };
        let fill = |user: &str| {
            let account = cache(folder.path()).account(user, &["imap"]);
            account.begin_folder("INBOX", 1, &Position::default());
            account.add_content(&["1"], b"one");
            account
        };
        for (user, headers, content) in [
            ("rob@example.com", 60, 60),
            ("gone@example.com", 31, 31),
            ("recent@example.com", 29, 31),
            ("read@example.com", 31, 29),
            ("orphan@example.com", 31, 31),
        ] {
            drop(fill(user));
            set_age(&headers_of(user), headers);
            set_age(&content_of(user), content);
        }
        fs::remove_file(headers_of("orphan@example.com")).unwrap();
        // By an Elma with another configuration, where nothing ever happens.
        let _open = fill("open@example.com");
        set_age(&headers_of("open@example.com"), 31);
        set_age(&content_of("open@example.com"), 31);
        // Not from here.
        let other = folder.path().join("headers").join("notes-2026.txt");
        fs::write(&other, "x").unwrap();
        set_age(&other, 60);

        // Whatever has become of its server.
        cache(folder.path()).remove_forgotten(&["rob@example.com".to_string()]);

        for (user, has_headers, has_content) in [
            ("rob@example.com", true, true),
            ("gone@example.com", false, false),
            ("recent@example.com", true, true),
            ("read@example.com", true, true),
            ("orphan@example.com", false, false),
            ("open@example.com", true, true),
        ] {
            assert_eq!(headers_of(user).exists(), has_headers, "{user}");
            let content = content_of(user);
            assert_eq!(content.exists(), has_content, "{user}");
            assert_eq!(content.parent().unwrap().exists(), has_content, "{user}");
        }
        assert!(other.exists());
    }

    #[test]
    fn a_folder_that_cannot_be_written_to_is_reported() {
        let folder = tempfile::tempdir().unwrap();
        let blocked = folder.path().join("file");
        fs::write(&blocked, "").unwrap();
        let account = cache(&blocked).account("rob", &[]);
        assert!(!account.keeps_headers());
        let trouble = account.take_trouble().expect("something to say");
        assert!(trouble.starts_with("Not using the cache: "), "{trouble}");
        account.add_content(&["1"], b"one");
        assert!(account.take_trouble().is_some());
        assert!(!account.keeps_content());
    }
}
