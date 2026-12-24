//! Files another program or a later run must find whole.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;

use uuid::Uuid;

/// Written aside, synced and renamed over `path`, making its folder when missing: a full disk or a
/// crash leaves the old file or the new one, never half of one.
///
/// # Errors
/// Any step up to the rename failing; `path` is then as it was.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file path"));
    };
    fs::create_dir_all(dir)?;
    // Named at random because two writers sharing one name would rename each other's half.
    let partial = dir.join(format!(".{}.{}.part", name.to_string_lossy(), Uuid::new_v4().simple()));
    let written = write_synced(&partial, path, bytes).and_then(|()| fs::rename(&partial, path));
    if let Err(err) = written {
        drop(fs::remove_file(&partial));
        return Err(err);
    }
    // Windows opens no folder as a file to sync; NTFS journals the rename itself. The new file is
    // in place by now, and some network and FUSE filesystems refuse to sync a folder.
    #[cfg(unix)]
    if let Err(err) = File::open(dir).and_then(|folder| folder.sync_all()) {
        tracing::debug!(path = %dir.display(), %err, "folder not synced after a write");
    }
    Ok(())
}

fn write_synced(partial: &Path, replaced: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file: File = OpenOptions::new().write(true).create_new(true).open(partial)?;
    // A mode the user narrowed outlives the rename; filesystems without modes refuse, harmlessly.
    #[cfg(unix)]
    if let Ok(metadata) = fs::metadata(replaced) {
        drop(file.set_permissions(metadata.permissions()));
    }
    #[cfg(not(unix))]
    let _ = replaced;
    file.write_all(bytes)?;
    file.sync_all()
}
