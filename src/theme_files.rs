//! Themes in files of their own, which the configuration picks by name.

use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use toml::Table;

/// All that a theme can set.  It may come from anywhere, so it has no say in the
/// rest of the configuration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFile {
    colors: Table,
}

/// A theme that was found.
#[derive(Debug)]
pub(crate) struct NamedTheme {
    pub(crate) path: PathBuf,
    /// Its `[colors]` section.
    pub(crate) colors: Table,
}

/// Read the theme called `name` from the first of the `folders` that has it.
pub(crate) fn load(name: &str, folders: &[PathBuf]) -> Result<NamedTheme> {
    let mut parts = Path::new(name).components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(part)), None) if part == name
    ) {
        bail!("\"{name}\" is not the name of a theme");
    }

    let file = format!("{name}.toml");
    let Some(path) = folders
        .iter()
        .map(|folder| folder.join(&file))
        .find(|path| path.exists())
    else {
        let folders: Vec<_> = folders
            .iter()
            .map(|folder| folder.display().to_string())
            .collect();
        bail!(
            "expected \"dark\", \"light\", \"mono\", \"auto\", or the name of a theme, \
             but there is no {file} in {}",
            folders.join(", ")
        );
    };

    let raw = fs::read_to_string(&path)
        .with_context(|| format!("unable to read theme {}", path.display()))?;
    let ThemeFile { colors } = toml::from_str(&raw)
        .with_context(|| format!("unable to parse theme {}", path.display()))?;
    Ok(NamedTheme { path, colors })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two folders, the first of them empty, and the second with `theme.toml`.
    fn folders(theme: &str) -> (tempfile::TempDir, [PathBuf; 2]) {
        let root = tempfile::tempdir().unwrap();
        let folders = ["user", "system"].map(|name| root.path().join(name));
        for folder in &folders {
            fs::create_dir(folder).unwrap();
        }
        fs::write(folders[1].join("theme.toml"), theme).unwrap();
        (root, folders)
    }

    #[test]
    fn the_first_folder_with_the_theme_decides() {
        let (_root, folders) = folders("[colors.dark]\nunread = \"red\"");
        let theme = load("theme", &folders).unwrap();
        assert_eq!(theme.path, folders[1].join("theme.toml"));
        assert_eq!(theme.colors["dark"]["unread"].as_str(), Some("red"));

        let own = "[colors.dark]\nunread = \"blue\"";
        fs::write(folders[0].join("theme.toml"), own).unwrap();
        let theme = load("theme", &folders).unwrap();
        assert_eq!(theme.colors["dark"]["unread"].as_str(), Some("blue"));
    }

    #[test]
    fn a_missing_theme_is_reported_with_where_it_could_be() {
        let (_root, folders) = folders("");
        let error = load("drak", &folders).unwrap_err().to_string();
        assert!(error.contains("no drak.toml"), "{error}");
        for folder in &folders {
            assert!(error.contains(folder.to_str().unwrap()), "{error}");
        }
    }

    #[test]
    fn a_name_is_no_path() {
        let (_root, folders) = folders("[colors.dark]");
        for name in ["../system/theme", "/theme", "..", ".", "theme/", "./theme"] {
            let error = load(name, &folders).unwrap_err().to_string();
            assert!(error.contains("not the name"), "{name}: {error}");
        }
    }

    #[test]
    fn a_theme_sets_nothing_but_colors() {
        for source in ["editor = \"sh\"\n[colors.dark]", "", "colors = 1", "["] {
            let (_root, folders) = folders(source);
            let error = load("theme", &folders).unwrap_err().to_string();
            assert!(error.contains("theme.toml"), "{source}: {error}");
        }
    }
}
