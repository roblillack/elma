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
use std::ffi::OsString;
use std::path::PathBuf;

/// What the configuration file is called in Elma's folder.
pub(crate) const CONFIG_FILE: &str = "config.toml";

/// What the user has written: the configuration.
pub(crate) fn config_file() -> Option<PathBuf> {
    let folders = choose_base_strategy().ok()?;
    let new = folders.config_dir().join("elma").join(CONFIG_FILE);
    Some(in_use(new, folders.home_dir().join(".elmarc")))
}

/// The folders to look for themes in: the user's own comes first, then those for the
/// whole system.
pub(crate) fn theme_dirs() -> Vec<PathBuf> {
    let own = choose_base_strategy()
        .ok()
        .map(|folders| folders.config_dir());
    // What was installed along with this very Elma may be in neither of the usual
    // places, as with Homebrew and Nix.
    let installed = std::env::current_exe()
        .and_then(|program| program.canonicalize())
        .ok()
        .and_then(|program| Some(program.parent()?.parent()?.join("share")));

    let mut folders = Vec::new();
    for folder in own.into_iter().chain(system_dirs()).chain(installed) {
        let folder = folder.join("elma").join("themes");
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

#[cfg(not(windows))]
fn system_dirs() -> Vec<PathBuf> {
    data_dirs(std::env::var_os("XDG_DATA_DIRS"))
}

#[cfg(windows)]
fn system_dirs() -> Vec<PathBuf> {
    absolute_dirs(&std::env::var_os("PROGRAMDATA").unwrap_or_default())
}

/// The folders in `$XDG_DATA_DIRS`, or the ones to use without it.
#[cfg(not(windows))]
fn data_dirs(value: Option<OsString>) -> Vec<PathBuf> {
    let value = value.filter(|value| !value.is_empty());
    absolute_dirs(&value.unwrap_or_else(|| "/usr/local/share:/usr/share".into()))
}

/// Relative ones are to be ignored.
fn absolute_dirs(value: &OsString) -> Vec<PathBuf> {
    std::env::split_paths(value)
        .filter(|folder| folder.is_absolute())
        .collect()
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

    #[cfg(not(windows))]
    #[test]
    fn system_wide_folders_are_those_for_data() {
        let usual = ["/usr/local/share", "/usr/share"].map(PathBuf::from);
        assert_eq!(data_dirs(None), usual);
        assert_eq!(data_dirs(Some("".into())), usual);
        let folders = data_dirs(Some("/opt/share:relative::/usr/share".into()));
        assert_eq!(folders, ["/opt/share", "/usr/share"].map(PathBuf::from));
    }

    #[test]
    fn a_theme_of_the_user_comes_before_those_of_the_system() {
        let folders = theme_dirs();
        let own = config_file_dir();
        assert_eq!(folders[0], own.join("themes"));
        assert!(folders.len() > 1);
    }

    fn config_file_dir() -> PathBuf {
        choose_base_strategy().unwrap().config_dir().join("elma")
    }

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
