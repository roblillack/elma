//! The messages themselves, each in a file of its own.
//!
//! Every file begins with a checksum over its place and its content, so one
//! that was cut off, damaged or moved is as good as none.  Files are put in
//! place whole and never changed, so any number of Elmas can share them.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

/// The length of a checksum.
const CHECKSUM: usize = 32;

/// How often to try to write a file whose folder another Elma keeps deleting.
const MAX_ATTEMPTS: u64 = 10;

/// For so long after a file was read, there is no need to note it again.
const JUST_NOW: Duration = Duration::from_secs(5 * 60);

/// Where files are until they are complete.
const INCOMPLETE: &str = ".tmp";

/// A file that is still incomplete after this long never will be complete.
const ABANDONED_AFTER: Duration = Duration::from_secs(60 * 60);

pub(super) struct ContentStore {
    folder: PathBuf,
    /// How many bytes the files may take up, if there is a limit.
    limit: Option<u64>,
    /// How many they do take up, once they have been counted.  Held by whoever
    /// adds or deletes files.
    used: Mutex<Option<u64>>,
}

impl ContentStore {
    pub(super) fn new(folder: PathBuf, limit: Option<u64>) -> Self {
        Self {
            folder,
            limit,
            used: Mutex::new(None),
        }
    }

    fn path(&self, parts: &[&str]) -> PathBuf {
        debug_assert!(
            parts.iter().all(|part| !part.is_empty()
                && !part.starts_with('.')
                && !part.contains(['/', '\\']))
        );
        self.folder.join(parts.iter().collect::<PathBuf>())
    }

    pub(super) fn get(&self, parts: &[&str]) -> io::Result<Option<Vec<u8>>> {
        let path = self.path(parts);
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let metadata = file.metadata()?;
        let mut expected = Vec::with_capacity(CHECKSUM);
        let mut content = Vec::with_capacity(metadata.len() as usize);
        (&mut file)
            .take(CHECKSUM as u64)
            .read_to_end(&mut expected)?;
        file.read_to_end(&mut content)?;
        drop(file);
        if expected != checksum(parts, &content) {
            let _ = fs::remove_file(&path);
            return Ok(None);
        }
        let last_read = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let since = SystemTime::now().duration_since(last_read);
        if self.limit.is_some() && since.is_ok_and(|since| since > JUST_NOW) {
            // What was read last is the last to go.
            let _ = fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(SystemTime::now()));
        }
        Ok(Some(content))
    }

    pub(super) fn put(&self, parts: &[&str], content: &[u8]) -> io::Result<()> {
        self.put_by(parts, content, Self::write)
    }

    fn put_by(
        &self,
        parts: &[&str],
        content: &[u8],
        write: impl Fn(&Self, &Path, &[&[u8]]) -> io::Result<()>,
    ) -> io::Result<()> {
        let size = (CHECKSUM + content.len()) as u64;
        // Everything else would have to go for it.
        if self.limit.is_some_and(|limit| size > limit) {
            return Ok(());
        }
        let path = self.path(parts);
        let checksum = checksum(parts, content);
        let mut used = self.lock();
        let replaced = fs::metadata(&path).map_or(0, |metadata| metadata.len());
        let mut attempts = 1;
        let mut has_made_room = false;
        loop {
            match write(self, &path, &[&checksum, content]) {
                // Another Elma has removed the folder, as it was still empty,
                // if only right after it had created it itself.  macOS calls it
                // an invalid argument while the folder is being removed.
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::AlreadyExists
                            | io::ErrorKind::InvalidInput
                    ) && attempts < MAX_ATTEMPTS =>
                {
                    // It may not be through with that yet.
                    std::thread::sleep(Duration::from_millis(attempts));
                    attempts += 1;
                }
                Err(err) if is_disk_full(&err) && !has_made_room => {
                    *used = Some(self.free(2 * size));
                    has_made_room = true;
                }
                result => break result?,
            }
        }

        let Some(limit) = self.limit else {
            return Ok(());
        };
        let total = used.map(|used| used.saturating_sub(replaced) + size);
        *used = match total {
            Some(total) if total <= limit => Some(total),
            _ => Some(self.shrink(limit, Some((&path, size)))),
        };
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Option<u64>> {
        self.used.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn write(&self, path: &Path, parts: &[&[u8]]) -> io::Result<()> {
        let incomplete = self.folder.join(INCOMPLETE);
        create_folder(&incomplete)?;
        // Private from the start: that is how tempfile creates one.
        let mut file = tempfile::Builder::new()
            .prefix(".")
            .tempfile_in(incomplete)?;
        for part in parts {
            file.write_all(part)?;
        }
        // Not any sooner: while it is empty, another Elma may remove it.
        create_folder(path.parent().unwrap_or(&self.folder))?;
        file.persist(path).map_err(|err| err.error)?;
        Ok(())
    }

    /// Delete what an Elma that was killed has left behind.
    pub(super) fn remove_abandoned(&self) {
        for file in files(&self.folder.join(INCOMPLETE)) {
            let _ = fs::remove_file(file.path);
        }
    }

    /// Delete as much as is over the limit.
    pub(super) fn enforce_limit(&self) {
        if let Some(limit) = self.limit {
            let mut used = self.lock();
            *used = Some(self.shrink(limit, None));
        }
    }

    /// Delete enough to get below `limit`, but not the file `new` of the given
    /// size.  Returns what is left.
    fn shrink(&self, limit: u64, new: Option<(&Path, u64)>) -> u64 {
        let files = files(&self.folder);
        let total: u64 = files.iter().map(|file| file.size).sum();
        if total <= limit {
            return total;
        }
        // Some more than needed, so that not every message has to do this.
        // Unless that takes everything but the new file.
        let mut target = limit - limit / 10;
        if new.is_some_and(|(_, size)| size > target) {
            target = limit;
        }
        self.evict(files, target, new.map(|(path, _)| path))
    }

    /// Delete at least `size` bytes, as far as there are that many.  Returns
    /// what is left.
    fn free(&self, size: u64) -> u64 {
        let files = files(&self.folder);
        let total: u64 = files.iter().map(|file| file.size).sum();
        self.evict(files, total.saturating_sub(size.max(total / 10)), None)
    }

    /// Delete what was not read for the longest time, until no more than
    /// `target` bytes of `files` are left, but not `new`.  Returns how many are.
    fn evict(&self, mut files: Vec<StoredFile>, target: u64, new: Option<&Path>) -> u64 {
        let mut total: u64 = files.iter().map(|file| file.size).sum();
        files.sort_by_key(|file| file.read);
        for file in files {
            if total <= target {
                break;
            }
            if new == Some(file.path.as_path()) {
                continue;
            }
            if fs::remove_file(&file.path).is_ok() {
                total -= file.size;
                // Works for as long as there is nothing in them.
                let mut folder = file.path.parent();
                while let Some(empty) = folder
                    && empty != self.folder
                    && fs::remove_dir(empty).is_ok()
                {
                    folder = empty.parent();
                }
            }
        }
        total
    }

    pub(super) fn remove(&self, parts: &[&str]) -> io::Result<()> {
        self.delete(&self.path(parts))
    }

    pub(super) fn retain(&self, parts: &[&str], keep: impl Fn(&str) -> bool) -> io::Result<()> {
        let entries = match fs::read_dir(self.path(parts)) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            // One that begins with a dot is being written.
            if !name
                .to_str()
                .is_some_and(|name| name.starts_with('.') || keep(name))
            {
                self.delete(&entry.path())?;
            }
        }
        Ok(())
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        let mut used = self.lock();
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let size = match *used {
            Some(_) if metadata.is_dir() => files(path).iter().map(|file| file.size).sum(),
            _ => metadata.len(),
        };
        let deleted = if metadata.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        match deleted {
            Ok(()) => {
                *used = used.map(|used| used.saturating_sub(size));
                Ok(())
            }
            Err(err) => {
                // Counted again when the next message comes in.
                *used = None;
                match err.kind() {
                    io::ErrorKind::NotFound => Ok(()),
                    _ => Err(err),
                }
            }
        }
    }
}

fn create_folder(folder: &Path) -> io::Result<()> {
    crate::private_file::create_folder(folder).map_err(|err| {
        let cause = err.downcast_ref::<io::Error>();
        let kind = cause.map_or(io::ErrorKind::Other, io::Error::kind);
        io::Error::new(kind, format!("{err:#}"))
    })
}

fn is_disk_full(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

fn checksum(parts: &[&str], content: &[u8]) -> [u8; CHECKSUM] {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    context.update(parts.join("/").as_bytes());
    context.update(b"\0");
    context.update(content);
    let mut checksum = [0; CHECKSUM];
    checksum.copy_from_slice(context.finish().as_ref());
    checksum
}

struct StoredFile {
    path: PathBuf,
    size: u64,
    read: SystemTime,
}

impl StoredFile {
    /// Whether nobody can be writing it any more.
    fn is_abandoned(&self) -> bool {
        let age = SystemTime::now().duration_since(self.read);
        age.is_ok_and(|age| age > ABANDONED_AFTER)
    }
}

/// When a file in `folder` was last written, or read if that is noted.
pub(super) fn last_used(folder: &Path) -> Option<SystemTime> {
    files(folder).into_iter().map(|file| file.read).max()
}

/// Every file in `folder`, those that are left from an Elma that was killed
/// included, but not those that are being written.
fn files(folder: &Path) -> Vec<StoredFile> {
    let mut found = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                folders.push(entry.path());
                continue;
            }
            let file = StoredFile {
                path: entry.path(),
                size: metadata.len(),
                read: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            };
            let is_incomplete = entry.file_name().as_encoded_bytes().starts_with(b".");
            if !is_incomplete || file.is_abandoned() {
                found.push(file);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn store(limit: Option<u64>) -> (tempfile::TempDir, ContentStore) {
        let folder = tempfile::tempdir().unwrap();
        let store = ContentStore::new(folder.path().join("content"), limit);
        (folder, store)
    }

    #[test]
    fn what_goes_in_comes_out_unless_it_was_tampered_with() {
        let (_folder, store) = store(None);
        assert_eq!(store.get(&["a", "1"]).unwrap(), None);
        store.put(&["a", "1"], b"one").unwrap();
        store.put(&["a", "2"], b"").unwrap();
        assert_eq!(store.get(&["a", "1"]).unwrap().unwrap(), b"one");
        assert_eq!(store.get(&["a", "2"]).unwrap().unwrap(), b"");

        let one = store.path(&["a", "1"]);
        // The content of another message.
        fs::copy(store.path(&["a", "2"]), &one).unwrap();
        assert_eq!(store.get(&["a", "1"]).unwrap(), None);
        assert!(!one.exists());
        store.put(&["a", "1"], b"one").unwrap();
        fs::File::options()
            .write(true)
            .open(&one)
            .unwrap()
            .set_len(34)
            .unwrap();
        assert_eq!(store.get(&["a", "1"]).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn nobody_else_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let (_folder, store) = store(None);
        store.put(&["a", "1"], b"one").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.path(&["a", "1"])), 0o600);
        assert_eq!(mode(&store.folder), 0o700);
    }

    #[test]
    fn the_limit_holds_and_what_was_read_last_stays() {
        let size = (CHECKSUM + 100) as u64;
        let (_folder, store) = store(Some(size * 10));
        let names: Vec<String> = (0..10).map(|n| n.to_string()).collect();
        for (age, name) in names.iter().enumerate() {
            store.put(&["a", name], &[b'x'; 100]).unwrap();
            let file = fs::File::options()
                .write(true)
                .open(store.path(&["a", name]))
                .unwrap();
            let written = SystemTime::now() - Duration::from_secs(1000 - age as u64);
            file.set_modified(written).unwrap();
        }
        // The oldest is read once more.
        assert!(store.get(&["a", "0"]).unwrap().is_some());
        store.put(&["b", "new"], &[b'x'; 100]).unwrap();
        let left: u64 = files(&store.folder).iter().map(|file| file.size).sum();
        assert_eq!(left, size * 9);
        assert!(store.get(&["a", "0"]).unwrap().is_some());
        assert!(store.get(&["a", "1"]).unwrap().is_none());
        assert!(store.get(&["a", "2"]).unwrap().is_none());
        assert!(store.get(&["a", "3"]).unwrap().is_some());
        assert!(store.get(&["b", "new"]).unwrap().is_some());

        // Too large to be worth it.
        store.put(&["a", "huge"], &[b'x'; 5000]).unwrap();
        assert!(store.get(&["a", "huge"]).unwrap().is_none());
        assert!(store.get(&["a", "3"]).unwrap().is_some());

        let lower = ContentStore::new(store.folder.clone(), Some(size));
        lower.enforce_limit();
        assert!(files(&store.folder).len() <= 1);
    }

    /// A file between what is left after a cleanup and the limit.
    #[test]
    fn a_new_file_only_takes_the_room_it_needs() {
        let (_folder, store) = store(Some(1000));
        for name in ["1", "2", "3"] {
            store.put(&["a", name], &[b'x'; 8]).unwrap();
            let file = fs::File::options()
                .write(true)
                .open(store.path(&["a", name]))
                .unwrap();
            let age = 10 - name.parse::<u64>().unwrap();
            let written = SystemTime::now() - Duration::from_secs(age);
            file.set_modified(written).unwrap();
        }
        let large = vec![b'x'; 920 - CHECKSUM];
        store.put(&["b", "large"], &large).unwrap();
        assert!(store.get(&["b", "large"]).unwrap().is_some());
        assert!(store.get(&["a", "1"]).unwrap().is_none());
        assert!(store.get(&["a", "2"]).unwrap().is_some());
        assert!(store.get(&["a", "3"]).unwrap().is_some());
    }

    /// Two Elmas, each with several accounts, that all have to make room.
    #[test]
    fn a_cleanup_does_not_get_in_the_way_of_new_files() {
        let (_folder, store) = store(Some(400));
        let other = ContentStore::new(store.folder.clone(), store.limit);
        std::thread::scope(|scope| {
            for (thread, store) in [&store, &store, &other, &other].into_iter().enumerate() {
                scope.spawn(move || {
                    for n in 0..500 {
                        let (folder, name) = ((n % 3).to_string(), format!("{thread}-{n}"));
                        let parts = ["account", folder.as_str(), name.as_str()];
                        store.put(&parts, &[b'x'; 100]).expect("a new file");
                    }
                });
            }
        });
    }

    #[test]
    fn a_file_that_is_being_written_is_left_alone() {
        let (_folder, store) = store(Some(100));
        store.put(&["a", "1"], b"x").unwrap();
        let [new, left_behind] = [".new", ".old"].map(|name| store.folder.join("a").join(name));
        fs::write(&new, [b'x'; 200]).unwrap();
        fs::write(&left_behind, [b'x'; 200]).unwrap();
        let yesterday = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
        let file = fs::File::options().write(true).open(&left_behind).unwrap();
        file.set_modified(yesterday).unwrap();
        store.enforce_limit();
        assert!(new.exists());
        assert!(!left_behind.exists());
        assert!(store.get(&["a", "1"]).unwrap().is_some());
    }

    #[test]
    fn a_message_that_was_just_read_is_not_marked_again() {
        let (_folder, store) = store(Some(1000));
        store.put(&["a", "1"], b"one").unwrap();
        let path = store.path(&["a", "1"]);
        for (age, is_marked) in [(60, false), (60 * 60, true)] {
            let before = SystemTime::now() - Duration::from_secs(age);
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(before).unwrap();
            let before = fs::metadata(&path).unwrap().modified().unwrap();
            assert_eq!(store.get(&["a", "1"]).unwrap().unwrap(), b"one");
            let after = fs::metadata(&path).unwrap().modified().unwrap();
            assert_eq!(after != before, is_marked);
        }
    }

    /// It may well be the messages that have filled it up.
    #[test]
    fn a_full_disk_costs_the_oldest_messages() {
        for limit in [None, Some(1_000_000)] {
            let (_folder, store) = store(limit);
            for name in 1..=9 {
                let parts = ["a", &name.to_string()];
                store.put(&parts, &[b'x'; 100]).unwrap();
                let path = store.path(&parts);
                let file = fs::File::options().write(true).open(path).unwrap();
                let written = SystemTime::now() - Duration::from_secs(1000 - name);
                file.set_modified(written).unwrap();
            }
            let count = || files(&store.folder).len();
            let write = |store: &ContentStore, path: &Path, parts: &[&[u8]]| match count() {
                ..=7 => store.write(path, parts),
                _ => Err(io::ErrorKind::StorageFull.into()),
            };
            store.put_by(&["a", "new"], &[b'x'; 100], write).unwrap();
            assert!(store.get(&["a", "new"]).unwrap().is_some());
            assert!(store.get(&["a", "1"]).unwrap().is_none());
            assert!(store.get(&["a", "9"]).unwrap().is_some());
            assert!(count() >= 5, "no more than it takes");

            // There is no end to deleting if that does not help.
            let write = |_: &ContentStore, _: &Path, _: &[&[u8]]| {
                Err(io::Error::from(io::ErrorKind::StorageFull))
            };
            let result = store.put_by(&["a", "newer"], &[b'x'; 100], write);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::StorageFull);
            assert!(store.get(&["a", "9"]).unwrap().is_some());
        }
    }

    /// Counting takes a look at every single file.
    #[test]
    fn deleting_messages_does_not_make_it_count_again() {
        let size = (CHECKSUM + 1) as u64;
        let (_folder, store) = store(Some(100 * size));
        for path in [["a", "1"], ["a", "2"], ["b", "1"], ["b", "2"], ["c", "1"]] {
            store.put(&path, b"x").unwrap();
        }
        let used = || *store.used.lock().unwrap();
        assert_eq!(used(), Some(5 * size));
        store.remove(&["never", "there"]).unwrap();
        assert_eq!(used(), Some(5 * size));
        store.remove(&["a"]).unwrap();
        assert_eq!(used(), Some(3 * size));
        store.retain(&["b"], |name| name == "2").unwrap();
        assert_eq!(used(), Some(2 * size));
        // Nor does loading one again.
        store.put(&["b", "2"], b"x").unwrap();
        assert_eq!(used(), Some(2 * size));
    }

    #[test]
    fn what_is_gone_from_the_server_is_deleted() {
        let (_folder, store) = store(None);
        for path in [["a", "1"], ["a", "2"], ["b", "1"]] {
            store.put(&path, b"x").unwrap();
        }
        store.retain(&["a"], |name| name == "2").unwrap();
        assert!(store.get(&["a", "1"]).unwrap().is_none());
        assert!(store.get(&["a", "2"]).unwrap().is_some());
        store.remove(&["a"]).unwrap();
        store.remove(&["never", "there"]).unwrap();
        store.retain(&["neither"], |_| false).unwrap();
        assert!(store.get(&["a", "2"]).unwrap().is_none());
        assert!(store.get(&["b", "1"]).unwrap().is_some());
    }
}
