//! Files with what Elma remembers, which are nobody else's business.

use anyhow::{Context, Result};
use std::{fs, io::Write, path::Path};

/// Replace the file, which nobody but the user can read, in one go.
pub(crate) fn replace(path: &Path, text: &str) -> Result<()> {
    let folder = path.parent().context("no folder to write to")?;
    if !folder.is_dir() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(folder)
            .with_context(|| format!("unable to create {}", folder.display()))?;
    }
    // Private from the start: that is how tempfile creates one.
    let mut temporary = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("unable to write to {}", folder.display()))?;
    temporary.write_all(text.as_bytes())?;
    temporary
        .persist(path)
        .with_context(|| format!("unable to write {}", path.display()))?;
    Ok(())
}
