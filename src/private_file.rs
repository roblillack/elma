//! Files with what Elma remembers, which are nobody else's business.

use anyhow::{Context, Result};
use std::{fs, io::Write, path::Path};

/// Replace the file, which nobody but the user can read, in one go.
pub(crate) fn replace(path: &Path, text: &str) -> Result<()> {
    let folder = path.parent().context("no folder to write to")?;
    create_folder(folder)?;
    // Private from the start: that is how tempfile creates one.
    let mut temporary = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("unable to write to {}", folder.display()))?;
    temporary.write_all(text.as_bytes())?;
    temporary
        .persist(path)
        .with_context(|| format!("unable to write {}", path.display()))?;
    Ok(())
}

/// Make sure there is a `folder`.  A new one is only for the user.
pub(crate) fn create_folder(folder: &Path) -> Result<()> {
    if folder.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(folder)
        .with_context(|| format!("unable to create {}", folder.display()))
}
