//! Where Elma keeps its files.
//!
//! That is where the [XDG Base Directory Specification][xdg] wants them, on
//! macOS as well, and in the folders Windows has for it over there.  Up to
//! version 0.4 it was `~/.elmarc` and `~/.elma`.  A file that is there is used
//! for as long as there is none in the new place.  It is not moved: it may well
//! be managed by something else, or shared with an older Elma.
//!
//! [xdg]: https://specifications.freedesktop.org/basedir-spec/latest/

use etcetera::{BaseStrategy, choose_base_strategy};
use std::path::PathBuf;

/// What the configuration file is called in Elma's folder.
pub(crate) const CONFIG_FILE: &str = "config.toml";

/// What the user has written: the configuration.
pub(crate) fn config_file() -> Option<PathBuf> {
    let folders = choose_base_strategy().ok()?;
    let new = folders.config_dir().join("elma").join(CONFIG_FILE);
    Some(in_use(new, folders.home_dir().join(".elmarc")))
}

/// What Elma remembers by itself: `name` in the folder for state.
pub(crate) fn state_file(name: &str) -> Option<PathBuf> {
    let folders = choose_base_strategy().ok()?;
    // Windows has none for state.  This is its folder for all that stays on the
    // computer, and not just for caches.
    let state = folders.state_dir().unwrap_or_else(|| folders.cache_dir());
    let old = folders.home_dir().join(".elma").join(name);
    Some(in_use(state.join("elma").join(name), old))
}

/// What Elma can load again: the folder for the cache.
pub(crate) fn cache_dir() -> Option<PathBuf> {
    let folders = choose_base_strategy().ok()?;
    let cache = folders.cache_dir().join("elma");
    // Where that is the folder for state as well, the two are kept apart.
    Some(match folders.state_dir() {
        Some(_) => cache,
        None => cache.join("cache"),
    })
}

/// The `new` file, unless there is only the `old` one.
fn in_use(new: PathBuf, old: PathBuf) -> PathBuf {
    if old.exists() && !new.exists() {
        old
    } else {
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_file_in_the_old_place_is_used_until_there_is_a_new_one() {
        let home = tempfile::tempdir().unwrap();
        let (new, old) = (home.path().join("new"), home.path().join("old"));
        let used = || in_use(new.clone(), old.clone());
        assert_eq!(used(), new);
        fs::write(&old, "").unwrap();
        assert_eq!(used(), old);
        fs::write(&new, "").unwrap();
        assert_eq!(used(), new);
    }
}
