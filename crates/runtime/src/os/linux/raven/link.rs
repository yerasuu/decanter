//! The path a Raven program is started through. Raven grants a program started from the host the
//! folder of the path it was given, read and write, unless that folder is inside the prefix, and
//! does not resolve symlinks to find it (`native/main.cpp` at [`RAVEN_COMMIT`]); so a symlink in
//! the prefix that points at the executable starts the same program with nothing of its folder.
//!
//! [`RAVEN_COMMIT`]: crate::runner::RAVEN_COMMIT

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};

/// Under the prefix; the guest sees it as `C:\launch`.
const FOLDER: [&str; 2] = ["drive_c", "launch"];

/// `<prefix>/drive_c/launch/<file name>` pointing at `executable`, made anew before each start. The
/// program may write anything in its prefix, so neither folder on the way may be a symlink, and
/// nothing but a symlink at that name is ever removed. `prefix` must exist.
pub(super) async fn place(prefix: &Path, executable: &Path) -> anyhow::Result<PathBuf> {
    let name = file_name(executable)?;
    let mut folder = prefix.to_owned();
    for part in FOLDER {
        folder.push(part);
        match tokio::fs::create_dir(&folder).await {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).with_context(|| format!("creating {}", folder.display())),
        }
        let metadata = tokio::fs::symlink_metadata(&folder)
            .await
            .with_context(|| format!("reading {}", folder.display()))?;
        if !metadata.is_dir() {
            bail!(
                "{} is not a folder; the Raven program cannot be started",
                folder.display()
            );
        }
    }
    let link = folder.join(name);
    match tokio::fs::symlink_metadata(&link).await {
        Ok(metadata) if metadata.is_symlink() => tokio::fs::remove_file(&link)
            .await
            .with_context(|| format!("removing the old link {}", link.display()))?,
        Ok(_) => bail!(
            "{} is no link decanter made; it is left as it is and the program is not started",
            link.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("reading {}", link.display())),
    }
    tokio::fs::symlink(executable, &link)
        .await
        .with_context(|| format!("linking {} to {}", link.display(), executable.display()))?;
    tracing::debug!(link = %link.display(), executable = %executable.display(), "Raven program linked into its prefix");
    Ok(link)
}

/// A plain file name, since it names the link inside the prefix; and an absolute target, since a
/// relative one would be read from the link's folder.
fn file_name(executable: &Path) -> anyhow::Result<&OsStr> {
    if !executable.is_absolute() {
        bail!("{} is not an absolute path", executable.display());
    }
    let Some(name) = executable.file_name() else {
        bail!("{} names no file", executable.display());
    };
    let is_plain = name != "."
        && name != ".."
        && !name
            .as_encoded_bytes()
            .iter()
            .any(|byte| matches!(byte, b'/' | b'\\' | b'\0'));
    if !is_plain {
        bail!("{} is not a plain file name", name.display());
    }
    Ok(name)
}
