//! What the message list shows, in a database per account.
//!
//! The database is transactional, so what is in it is always one state the
//! cache has been in, however Elma ended.  It is checked as a whole when it is
//! opened, and a damaged one is replaced by an empty one.

use anyhow::{Context, Result, anyhow};
use redb::{
    CommitError, CompactionMode, Database, DatabaseError, ReadableDatabase, ReadableTable,
    StorageError, TableDefinition, TableError, TransactionError,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
};

/// The layout of the tables and of what is in them.  Has to change with either,
/// and whenever headers are read differently.  A cache with another one is
/// thrown away, so there is nothing to migrate.
const FORMAT: &str = "5";

/// Memory for pages.  Everything is read once and then only written to.
const MEMORY: usize = 8 * 1024 * 1024;

/// A smaller file is not worth the trouble of making it even smaller.
const WORTH_COMPACTING: u64 = 4 * 1024 * 1024;

const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
/// The folders of an IMAP account: `UIDVALIDITY`, and the two parts of a
/// [`Position`].
const FOLDERS: TableDefinition<&str, (u32, Option<u64>, &str)> = TableDefinition::new("folders");
/// The messages in them, by the name of the folder and the UID.
const MESSAGES: TableDefinition<(&str, u32), &[u8]> = TableDefinition::new("messages");
/// The messages of a JMAP account, all of which are in the state in [`META`].
const EMAILS: TableDefinition<&str, &[u8]> = TableDefinition::new("emails");

const FORMAT_KEY: &str = "format";
const STATE_KEY: &str = "state";

/// Up to where everything that may change about the messages of an IMAP folder is
/// known.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Position {
    /// If the server has any such thing.
    pub(crate) mod_seq: Option<u64>,
    /// Which labels there were, in whatever form.
    pub(crate) label_names: String,
}

impl Position {
    /// The entry in [`FOLDERS`].
    fn of(&self, uid_validity: u32) -> (u32, Option<u64>, &str) {
        (uid_validity, self.mod_seq, &self.label_names)
    }
}

/// What is known of an IMAP folder.
#[derive(Debug, PartialEq)]
pub(crate) struct Folder<T> {
    pub(crate) position: Position,
    /// By UID.
    pub(crate) messages: HashMap<u32, T>,
}

pub(super) struct HeaderStore {
    database: Database,
    path: PathBuf,
}

impl HeaderStore {
    /// Open or create the file at `path`.  `None` if it is in use.
    pub(super) fn open(path: &Path) -> Result<Option<Self>> {
        if let Some(folder) = path.parent() {
            crate::private_file::create_folder(folder)?;
        }
        let context = || format!("unable to open {}", path.display());
        let is_damaged = |opened: &Result<_>| opened.as_ref().is_err_and(is_unreadable);
        let mut opened = Self::open_unless_in_use(path);
        if is_damaged(&opened) {
            // Another Elma may have found out as well, and have replaced the file
            // by now.
            let _lock = lock_for_replacing(path);
            opened = Self::open_unless_in_use(path);
            if is_damaged(&opened) {
                // Nothing in it that could not be loaded again.
                fs::remove_file(path).with_context(context)?;
                opened = Self::open_unless_in_use(path);
            }
        }
        opened.with_context(context)
    }

    fn open_unless_in_use(path: &Path) -> Result<Option<Self>> {
        match Self::open_compact(path) {
            Err(err) if is_in_use(&err) => Ok(None),
            opened => opened.map(Some),
        }
    }

    /// Whether somebody has the file at `path` open.
    pub(super) fn is_in_use(path: &Path) -> bool {
        let opened = guarded(|| Ok(Database::builder().set_cache_size(MEMORY).open(path)?));
        opened.is_err_and(|err| is_in_use(&err))
    }

    fn open_compact(path: &Path) -> Result<Self> {
        let mut store = guarded(|| Self::open_as_it_is(path))?;
        if store.compact().is_err() {
            // As when the disk is full.  The file is as good as it was, but the
            // database does not go on after an error.
            drop(store);
            store = Self::open_as_it_is(path)?;
        }
        Ok(store)
    }

    /// Give back what is left from deleted messages, if it is most of the file.
    /// That does not happen by itself.
    fn compact(&mut self) -> Result<()> {
        let size = fs::metadata(&self.path)?.len();
        if size < WORTH_COMPACTING {
            return Ok(());
        }
        let transaction = self.database.begin_write()?;
        let stats = transaction.stats()?;
        transaction.abort()?;
        if stats.allocated_pages() * (stats.page_size() as u64) < size / 2 {
            self.database.compact(CompactionMode::default())?;
        }
        Ok(())
    }

    fn open_as_it_is(path: &Path) -> Result<Self> {
        let database = Database::builder()
            .set_cache_size(MEMORY)
            .set_check_integrity_on_open(true)
            .create(path)?;
        let store = Self {
            database,
            path: path.to_path_buf(),
        };
        match store.format()?.as_deref() {
            Some(FORMAT) => return Ok(store),
            Some(_) => return Err(OtherFormat.into()),
            None => {}
        }
        let transaction = store.database.begin_write()?;
        {
            transaction.open_table(META)?.insert(FORMAT_KEY, FORMAT)?;
            // So that they are there to be read.
            transaction.open_table(FOLDERS)?;
            transaction.open_table(MESSAGES)?;
            transaction.open_table(EMAILS)?;
        }
        transaction.commit()?;
        Ok(store)
    }

    /// The format of the file, or `None` for a new one.  All tables come with it.
    fn format(&self) -> Result<Option<String>> {
        let transaction = self.database.begin_read()?;
        let meta = match transaction.open_table(META) {
            Ok(meta) => meta,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let format = meta.get(FORMAT_KEY)?.map(|it| it.value().to_string());
        Ok(format)
    }

    /// Delete the file, whose path is returned.  The store is of no use after
    /// that.
    ///
    /// Deleting what is in it instead would need room for a copy of what is
    /// left, which is not there on a full disk, and would not make it smaller.
    pub(super) fn delete(&self) -> Result<PathBuf> {
        if fs::remove_file(&self.path).is_err() {
            self.clear()?;
        }
        Ok(self.path.clone())
    }

    /// Delete everything, now and not at some later point.
    fn clear(&self) -> Result<()> {
        let transaction = self.database.begin_write()?;
        transaction.open_table(META)?.remove(STATE_KEY)?;
        transaction.open_table(FOLDERS)?.retain(|_, _| false)?;
        transaction.open_table(MESSAGES)?.retain(|_, _| false)?;
        transaction.open_table(EMAILS)?.retain(|_, _| false)?;
        Ok(transaction.commit()?)
    }

    pub(super) fn folder<T: DeserializeOwned>(
        &self,
        name: &str,
        uid_validity: u32,
    ) -> Result<Option<Folder<T>>> {
        let transaction = self.database.begin_read()?;
        let folders = transaction.open_table(FOLDERS)?;
        let Some(known) = folders.get(name)? else {
            return Ok(None);
        };
        let (known_validity, mod_seq, label_names) = known.value();
        if known_validity != uid_validity {
            return Ok(None);
        }
        let position = Position {
            mod_seq,
            label_names: label_names.to_string(),
        };
        let mut messages = HashMap::new();
        for entry in transaction
            .open_table(MESSAGES)?
            .range((name, 0)..=(name, u32::MAX))?
        {
            let (key, value) = entry?;
            messages.insert(key.value().1, decode(value.value())?);
        }
        Ok(Some(Folder { position, messages }))
    }

    pub(super) fn begin_folder(
        &self,
        name: &str,
        uid_validity: u32,
        position: &Position,
    ) -> Result<()> {
        let transaction = self.database.begin_write()?;
        transaction
            .open_table(MESSAGES)?
            .retain_in((name, 0)..=(name, u32::MAX), |_, _| false)?;
        transaction
            .open_table(FOLDERS)?
            .insert(name, position.of(uid_validity))?;
        Ok(transaction.commit()?)
    }

    pub(super) fn update_folder<T: Serialize>(
        &self,
        name: &str,
        uid_validity: u32,
        position: &Position,
        gone: &[u32],
        changed: &[(u32, T)],
    ) -> Result<()> {
        let transaction = self.database.begin_write()?;
        {
            let mut folders = transaction.open_table(FOLDERS)?;
            let is_there = match folders.get(name)? {
                Some(known) if known.value().0 == uid_validity => {
                    known.value() == position.of(uid_validity)
                }
                _ => return Ok(()),
            };
            if is_there && gone.is_empty() && changed.is_empty() {
                return Ok(());
            }
            folders.insert(name, position.of(uid_validity))?;
            let mut messages = transaction.open_table(MESSAGES)?;
            for uid in gone {
                messages.remove((name, *uid))?;
            }
            for (uid, message) in changed {
                messages.insert((name, *uid), encode(message)?.as_slice())?;
            }
        }
        Ok(transaction.commit()?)
    }

    pub(super) fn add_messages<T: Serialize>(
        &self,
        name: &str,
        uid_validity: u32,
        messages: &[(u32, T)],
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let transaction = self.database.begin_write()?;
        {
            let folders = transaction.open_table(FOLDERS)?;
            let known = folders.get(name)?.map(|it| it.value().0);
            if known != Some(uid_validity) {
                return Ok(());
            }
            let mut table = transaction.open_table(MESSAGES)?;
            for (uid, message) in messages {
                table.insert((name, *uid), encode(message)?.as_slice())?;
            }
        }
        Ok(transaction.commit()?)
    }

    pub(super) fn retain_folders(&self, names: &HashSet<String>) -> Result<()> {
        let mut gone = Vec::new();
        for entry in self.database.begin_read()?.open_table(FOLDERS)?.range(..)? {
            let name = entry?.0.value().to_string();
            if !names.contains(&name) {
                gone.push(name);
            }
        }
        if gone.is_empty() {
            return Ok(());
        }
        let transaction = self.database.begin_write()?;
        {
            let mut folders = transaction.open_table(FOLDERS)?;
            let mut messages = transaction.open_table(MESSAGES)?;
            for name in &gone {
                let name = name.as_str();
                folders.remove(name)?;
                messages.retain_in((name, 0)..=(name, u32::MAX), |_, _| false)?;
            }
        }
        Ok(transaction.commit()?)
    }

    pub(super) fn state(&self) -> Result<Option<String>> {
        let transaction = self.database.begin_read()?;
        let meta = transaction.open_table(META)?;
        let state = meta.get(STATE_KEY)?.map(|it| it.value().to_string());
        Ok(state)
    }

    pub(super) fn advance(&self, from: &str, to: &str, stale: &[String]) -> Result<()> {
        if from == to && stale.is_empty() {
            return Ok(());
        }
        let transaction = self.database.begin_write()?;
        {
            let mut meta = transaction.open_table(META)?;
            let state = meta.get(STATE_KEY)?.map(|it| it.value().to_string());
            if state.as_deref() != Some(from) {
                return Err(anyhow!("it was changed by something else"));
            }
            meta.insert(STATE_KEY, to)?;
            let mut emails = transaction.open_table(EMAILS)?;
            for id in stale {
                emails.remove(id.as_str())?;
            }
        }
        Ok(transaction.commit()?)
    }

    pub(super) fn emails<T: DeserializeOwned>(&self, ids: &[String]) -> Result<HashMap<String, T>> {
        let transaction = self.database.begin_read()?;
        let emails = transaction.open_table(EMAILS)?;
        let mut found = HashMap::new();
        for id in ids {
            if let Some(email) = emails.get(id.as_str())? {
                found.insert(id.clone(), decode(email.value())?);
            }
        }
        Ok(found)
    }

    pub(super) fn some_emails(&self, count: usize) -> Result<Vec<String>> {
        let emails = self.database.begin_read()?.open_table(EMAILS)?;
        let ids = emails.range(..)?.take(count);
        ids.map(|entry| Ok(entry?.0.value().to_string())).collect()
    }

    pub(super) fn add_emails<T: Serialize>(
        &self,
        asked_at: Option<&str>,
        read_at: &str,
        emails: &[(String, T)],
    ) -> Result<()> {
        if emails.is_empty() {
            return Ok(());
        }
        let transaction = self.database.begin_write()?;
        {
            let mut meta = transaction.open_table(META)?;
            let state = meta.get(STATE_KEY)?.map(|it| it.value().to_string());
            if state.as_deref() != asked_at {
                return Ok(());
            }
            if state.is_none() {
                meta.insert(STATE_KEY, read_at)?;
            }
            let mut table = transaction.open_table(EMAILS)?;
            for (id, email) in emails {
                table.insert(id.as_str(), encode(email)?.as_slice())?;
            }
        }
        Ok(transaction.commit()?)
    }
}

/// Wait until no other Elma is about to replace a file next to `path`, and keep
/// them from it until the result is dropped.  Where files cannot be locked, it
/// has to do without.
fn lock_for_replacing(path: &Path) -> Option<File> {
    let options = File::options().create(true).append(true).clone();
    let file = options.open(path.with_file_name("replacing.lock")).ok()?;
    file.lock().ok()?;
    Some(file)
}

/// The result of `f`, or an error if it panics, as a database might over a file
/// that makes no sense.
pub(super) fn guarded<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    panic::catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(Panicked.into()))
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(value)?)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).context("there is something in it that does not belong there")
}

/// The file is from another version of Elma.
#[derive(Debug)]
struct OtherFormat;

impl std::fmt::Display for OtherFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file has another format")
    }
}

impl std::error::Error for OtherFormat {}

/// Something is so wrong with the file that nobody was prepared for it.
#[derive(Debug)]
struct Panicked;

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file makes no sense")
    }
}

impl std::error::Error for Panicked {}

fn is_in_use(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<DatabaseError>(),
        Some(DatabaseError::DatabaseAlreadyOpen | DatabaseError::LockProtocolMismatch)
    )
}

/// Whether the file is the problem, and not getting at it.
pub(super) fn is_unreadable(err: &anyhow::Error) -> bool {
    match storage_error(err) {
        Some(StorageError::Corrupted(_)) => true,
        Some(StorageError::Io(err)) => matches!(
            err.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
        ),
        Some(_) => false,
        None => {
            matches!(
                err.downcast_ref::<DatabaseError>(),
                Some(DatabaseError::UpgradeRequired(_) | DatabaseError::RepairAborted)
            ) || err.is::<TableError>()
                || err.is::<serde_json::Error>()
                || err.is::<OtherFormat>()
                || err.is::<Panicked>()
        }
    }
}

/// What went wrong below the database, whatever it was doing.
fn storage_error(err: &anyhow::Error) -> Option<&StorageError> {
    if let Some(DatabaseError::Storage(storage)) = err.downcast_ref() {
        return Some(storage);
    }
    if let Some(TransactionError::Storage(storage)) = err.downcast_ref() {
        return Some(storage);
    }
    if let Some(TableError::Storage(storage)) = err.downcast_ref() {
        return Some(storage);
    }
    if let Some(CommitError::Storage(storage)) = err.downcast_ref() {
        return Some(storage);
    }
    err.downcast_ref()
}

#[cfg(test)]
impl HeaderStore {
    /// Add a message that cannot be read.
    pub(super) fn add_nonsense(&self, name: &str, uid: u32) -> Result<()> {
        let transaction = self.database.begin_write()?;
        transaction
            .open_table(MESSAGES)?
            .insert((name, uid), b"{".as_slice())?;
        Ok(transaction.commit()?)
    }

    pub(super) fn panic_while_writing(&self) -> ! {
        let transaction = self.database.begin_write().unwrap();
        let mut messages = transaction.open_table(MESSAGES).unwrap();
        messages.insert(("INBOX", 1), b"{".as_slice()).unwrap();
        panic!("this is part of a test")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    fn store() -> (tempfile::TempDir, HeaderStore) {
        let folder = tempfile::tempdir().unwrap();
        let store = HeaderStore::open(&folder.path().join("a/b.redb"))
            .unwrap()
            .expect("nobody else has it");
        (folder, store)
    }

    fn uids(store: &HeaderStore, name: &str, validity: u32) -> Option<Vec<u32>> {
        let folder = store.folder::<String>(name, validity).unwrap()?;
        let mut uids: Vec<u32> = folder.messages.into_keys().collect();
        uids.sort_unstable();
        Some(uids)
    }

    fn at(mod_seq: u64) -> Position {
        Position {
            mod_seq: Some(mod_seq),
            label_names: "all of them".to_string(),
        }
    }

    #[test]
    fn a_folder_is_only_good_under_its_uidvalidity() {
        let (_folder, store) = store();
        store.begin_folder("INBOX", 7, &at(40)).unwrap();
        store
            .add_messages("INBOX", 7, &[(1, "one"), (u32::MAX, "last")])
            .unwrap();
        // Of a neighbour, and read before the folder was replaced.
        store
            .begin_folder("INBOX2", 7, &Position::default())
            .unwrap();
        store.add_messages("INBOX2", 7, &[(3, "three")]).unwrap();
        store.add_messages("INBOX", 6, &[(2, "two")]).unwrap();

        let inbox = store.folder::<String>("INBOX", 7).unwrap().unwrap();
        assert_eq!(inbox.position, at(40));
        assert_eq!(inbox.messages[&1], "one");
        assert_eq!(uids(&store, "INBOX", 7), Some(vec![1, u32::MAX]));
        assert_eq!(uids(&store, "INBOX", 8), None);

        store
            .begin_folder("INBOX", 8, &Position::default())
            .unwrap();
        assert_eq!(uids(&store, "INBOX", 8), Some(vec![]));
        assert_eq!(uids(&store, "INBOX2", 7), Some(vec![3]));
    }

    #[test]
    fn a_folder_moves_on_as_a_whole() {
        let (_folder, store) = store();
        store.begin_folder("INBOX", 1, &at(10)).unwrap();
        store
            .add_messages("INBOX", 1, &[(1, "a"), (2, "b"), (3, "c")])
            .unwrap();
        store
            .update_folder("INBOX", 1, &at(20), &[1], &[(3, "changed")])
            .unwrap();
        // About a folder that is not there any more.
        store
            .update_folder("INBOX", 2, &at(30), &[2], &[(3, "no")])
            .unwrap();
        let inbox = store.folder::<String>("INBOX", 1).unwrap().unwrap();
        assert_eq!(inbox.position, at(20));
        assert_eq!(
            inbox.messages,
            HashMap::from([(2, "b".to_string()), (3, "changed".to_string())])
        );

        store
            .retain_folders(&HashSet::from(["Other".to_string()]))
            .unwrap();
        assert_eq!(uids(&store, "INBOX", 1), None);
    }

    #[test]
    fn emails_are_only_added_to_the_state_they_were_asked_for_in() {
        let (_folder, store) = store();
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let known = |store: &HeaderStore| {
            let found = store.emails::<String>(&ids(&["a", "b", "c"])).unwrap();
            let mut found: Vec<_> = found.into_keys().collect();
            found.sort();
            found.concat()
        };
        assert_eq!(store.state().unwrap(), None);
        store
            .add_emails(
                None,
                "s1",
                &[("a".to_string(), "A"), ("b".to_string(), "B")],
            )
            .unwrap();
        assert_eq!(store.state().unwrap().as_deref(), Some("s1"));

        // `b` changes while `c` is on its way.
        store.advance("s1", "s2", &ids(&["b", "x"])).unwrap();
        store
            .add_emails(Some("s1"), "s1", &[("c".to_string(), "C")])
            .unwrap();
        store
            .add_emails(None, "s1", &[("c".to_string(), "C")])
            .unwrap();
        assert_eq!(known(&store), "a");
        store
            .add_emails(Some("s2"), "s3", &[("c".to_string(), "C")])
            .unwrap();
        assert_eq!(known(&store), "ac");
        // What was read in `s3` is as good in `s2`: going on from there says
        // again what has changed.
        assert_eq!(store.state().unwrap().as_deref(), Some("s2"));
        assert!(store.advance("s1", "s4", &[]).is_err());

        store.clear().unwrap();
        assert_eq!(store.state().unwrap(), None);
        assert_eq!(known(&store), "");
    }

    /// Apart from its first page, where the database notes that it is open.
    #[cfg(unix)]
    #[test]
    fn opening_a_file_does_not_write_to_it() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cache.redb");
        let content = || fs::read(&path).unwrap().split_off(4096);
        let store = HeaderStore::open(&path).unwrap().unwrap();
        store
            .begin_folder("INBOX", 1, &Position::default())
            .unwrap();
        drop(store);
        let before = content();
        let store = HeaderStore::open(&path).unwrap().unwrap();
        assert!(content() == before);
        assert_eq!(uids(&store, "INBOX", 1), Some(vec![]));
    }

    #[test]
    fn damage_is_recognised_wherever_it_shows() {
        let damage = || StorageError::Corrupted("so it is".to_string());
        let full = || StorageError::Io(io::ErrorKind::StorageFull.into());
        for (storage, expected) in [(damage as fn() -> _, true), (full as fn() -> _, false)] {
            for err in [
                anyhow::Error::from(storage()),
                redb::DatabaseError::Storage(storage()).into(),
                redb::TransactionError::Storage(storage()).into(),
                redb::TableError::Storage(storage()).into(),
                redb::CommitError::Storage(storage()).into(),
            ] {
                assert_eq!(is_unreadable(&err), expected, "{err:?}");
            }
        }
    }

    /// Whatever is wrong with the file, there is a cache afterwards.
    #[test]
    fn damage_anywhere_is_survived() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cache.redb");
        let store = HeaderStore::open(&path).unwrap().unwrap();
        store
            .begin_folder("INBOX", 1, &Position::default())
            .unwrap();
        store.add_messages("INBOX", 1, &[(1, "one")]).unwrap();
        drop(store);
        let whole = fs::read(&path).unwrap();
        // The header, and the pages that are in use.
        let places = (0..whole.len()).filter(|at| *at < 320 || whole[*at] != 0);
        let places: Vec<usize> = places.collect();
        for at in places.iter().copied().step_by(places.len() / 60) {
            let mut damaged = whole.clone();
            damaged[at] ^= 0xff;
            fs::write(&path, damaged).unwrap();
            let store = HeaderStore::open(&path);
            let store = store.unwrap_or_else(|err| panic!("{at}: {err:?}"));
            store.expect("nobody else has it").state().unwrap();
        }
    }

    /// Not that the database is known to do that.
    #[test]
    fn a_panic_over_a_file_is_the_fault_of_the_file() {
        let err = guarded::<()>(|| panic!("this is part of a test")).unwrap_err();
        assert!(is_unreadable(&err));
    }

    /// All but one of them do without.
    #[test]
    fn a_damaged_file_is_only_replaced_once() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cache.redb");
        for round in 0..50 {
            fs::write(&path, "this is not a database, and never was one").unwrap();
            let start = Barrier::new(4);
            let open = || {
                start.wait();
                HeaderStore::open(&path).unwrap()
            };
            let stores: Vec<_> = thread::scope(|scope| {
                let threads = [(); 4].map(|()| scope.spawn(open));
                let stores = threads.into_iter().map(|it| it.join().unwrap());
                stores.collect()
            });
            let stores: Vec<_> = stores.into_iter().flatten().collect();
            assert_eq!(stores.len(), 1, "in round {round}");
            stores[0]
                .begin_folder("INBOX", 1, &Position::default())
                .unwrap();
            drop(stores);
            let store = HeaderStore::open(&path).unwrap().unwrap();
            assert_eq!(uids(&store, "INBOX", 1), Some(vec![]), "in round {round}");
        }
    }

    #[test]
    fn a_file_that_is_mostly_empty_shrinks() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cache.redb");
        let open = || HeaderStore::open(&path).unwrap().unwrap();
        let store = open();
        for (name, count) in [("Large", 2000), ("Small", 10)] {
            store.begin_folder(name, 1, &Position::default()).unwrap();
            let rows: Vec<_> = (1..=count).map(|uid| (uid, "x".repeat(10_000))).collect();
            store.add_messages(name, 1, &rows).unwrap();
        }
        store
            .retain_folders(&HashSet::from(["Small".to_string()]))
            .unwrap();
        drop(store);
        let store = open();
        assert_eq!(uids(&store, "Small", 1), Some((1..=10).collect()));
        let size = fs::metadata(&path).unwrap().len();
        assert!(size < 10_000_000, "{size}");
    }

    #[test]
    fn a_damaged_file_is_replaced() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cache.redb");
        let fill = || {
            let store = HeaderStore::open(&path).unwrap().unwrap();
            assert_eq!(uids(&store, "INBOX", 1), None, "it starts out empty");
            store
                .begin_folder("INBOX", 1, &Position::default())
                .unwrap();
            let rows: Vec<_> = (1..500).map(|uid| (uid, "x".repeat(100))).collect();
            store.add_messages("INBOX", 1, &rows).unwrap();
        };
        fill();
        let whole = fs::read(&path).unwrap();
        fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        fill();
        fs::write(&path, "this is not a database, and never was one").unwrap();
        fill();
        let mut whole = fs::read(&path).unwrap();
        let from = whole.windows(8).position(|it| it == b"xxxxxxxx").unwrap();
        whole[from] = b'y';
        fs::write(&path, whole).unwrap();
        fill();
        // From another version.
        {
            let store = HeaderStore::open(&path).unwrap().unwrap();
            let transaction = store.database.begin_write().unwrap();
            let mut meta = transaction.open_table(META).unwrap();
            meta.insert(FORMAT_KEY, "0").unwrap();
            drop(meta);
            transaction.commit().unwrap();
        }
        fill();
    }
}
