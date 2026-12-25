//! How much room is left on the filesystem a path lives on.
//!
//! For the storage screen: knowing every game's own `size_on_disk` (from
//! its manifest) isn't enough to say whether another install will fit —
//! that also needs how much of the disk they're all sitting on is still
//! free.

#![expect(
    clippy::implicit_return,
    reason = "directly contradicts needless_return from clippy::all, also enabled"
)]

use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;

use crate::platform;

/// `(free bytes, total bytes)` for the filesystem containing `path`.
///
/// `None` if the path doesn't exist yet or the syscall fails — the
/// storage screen just omits the free-space figure in that case rather
/// than guessing.
#[must_use]
#[inline]
pub fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    let (free_bytes, total_bytes) = match platform::disk_space(path) {
        Ok(space) => space,
        Err(err) => {
            // Previously discarded via `.ok()?`; kept as a warn rather than
            // debug since the caller silently loses the free-space figure.
            tracing::warn!(path = %path.display(), error = %err, "cannot read free space, omitting it");
            return None;
        }
    };
    tracing::debug!(path = %path.display(), free_bytes, total_bytes, "read disk usage");
    Some((free_bytes, total_bytes))
}

/// `path`, or the closest folder above it that is there: what a folder not made yet would be made in.
fn nearest_existing(path: &Path) -> Option<&Path> {
    path.ancestors().find(|ancestor| ancestor.exists())
}

/// Free bytes of the filesystem `path` is on, or would be made on.
#[must_use]
#[inline]
pub fn free_space_for(path: &Path) -> Option<u64> {
    nearest_existing(path).and_then(disk_usage).map(|(free, _)| free)
}

/// Whether a file can be made in `dir`, or, while it isn't there, in the folder it would be made
/// in. The file made to find out is removed again.
///
/// # Errors
/// Why it couldn't be made.
#[inline]
pub fn check_writable(dir: &Path) -> io::Result<()> {
    let existing = nearest_existing(dir).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let probe = existing.join(format!(".decanter-write-check-{}", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {}
        // Left by a run killed between making and removing it: removing it answers the same.
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    fs::remove_file(&probe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_not_made_yet_has_the_free_space_of_its_disk() {
        let missing = std::env::temp_dir().join("decanter-not-made").join("steamapps");
        assert!(!missing.exists());
        assert!(free_space_for(&missing).is_some());
        assert_eq!(free_space_for(Path::new("decanter-not-made")), None);
    }
}
