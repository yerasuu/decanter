//! Release archives unpacked into the library (GE-Proton's, Raven's nightly), checked before and
//! after the host's `tar` extracts one into a staging folder: before, every name it lists must sit
//! where [`Layout::top`] says, with no `.`, `..`, empty or control-character component; after, the
//! staging folder must hold only that, of plain files, folders and links that resolve to something
//! inside it, within the archive's caps. Nothing from the archive runs here.
//!
//! An install holds its folder's [`lock`] while it runs, so whatever else in that folder is named
//! with a leading `.` is what an install a crash cut short left behind.

use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context as _, bail};
use tokio::process::Command;

const LOCK: &str = ".lock";

/// What an archive holds and where, sized for each archive from what it is known to hold.
pub(super) struct Layout<'name> {
    /// Named in errors and the log.
    pub what: &'static str,
    /// The one folder every name sits in, or `None` for names at the archive's top.
    pub top: Option<&'name str>,
    pub caps: Caps,
}

#[derive(Clone, Copy)]
pub(super) struct Caps {
    pub entries: usize,
    pub unpacked_bytes: u64,
    pub file_bytes: u64,
}

/// Unpacks the gzip `archive` into `staging`, made afresh, and returns the folder its files are in.
pub(super) async fn unpack(archive: &Path, staging: &Path, layout: &Layout<'_>) -> anyhow::Result<PathBuf> {
    let what = layout.what;
    let listing = tar(&[
        OsStr::new("--list"),
        OsStr::new("--gzip"),
        OsStr::new("--file"),
        archive.as_os_str(),
    ])
    .await
    .with_context(|| format!("listing {what}'s archive"))?;
    if let Err(why) = check_listing(&listing, layout) {
        bail!("{what}'s archive holds {why}");
    }
    if let Err(err) = tokio::fs::remove_dir_all(staging).await
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err).with_context(|| format!("clearing {what}'s staging folder"));
    }
    tokio::fs::create_dir_all(staging)
        .await
        .with_context(|| format!("creating {what}'s staging folder"))?;
    tar(&[
        OsStr::new("--extract"),
        OsStr::new("--gzip"),
        OsStr::new("--no-same-owner"),
        OsStr::new("--file"),
        archive.as_os_str(),
        OsStr::new("--directory"),
        staging.as_os_str(),
    ])
    .await
    .with_context(|| format!("extracting {what}'s archive"))?;
    let top = layout.top.map_or_else(|| staging.to_owned(), |top| staging.join(top));
    let checked = {
        let (staging, top, caps) = (staging.to_owned(), top.clone(), layout.caps);
        tokio::task::spawn_blocking(move || check_tree(&staging, &top, caps)).await
    };
    match checked {
        Ok(Ok(())) => Ok(top),
        Ok(Err(why)) => bail!("{what}'s archive holds {why}"),
        Err(err) => Err(err).with_context(|| format!("checking {what}'s files")),
    }
}

/// The host's `tar`, as `umu-run`'s install uses it, rather than an archive crate for one archive
/// per release. Its output as text; nothing it reads is ever run.
async fn tar(args: &[&OsStr]) -> anyhow::Result<String> {
    let mut command = Command::new("tar");
    command
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    decanter_core::strip_launcher_env(command.as_std_mut());
    let output = command.output().await.context("spawning tar")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("tar: {}", stderr.lines().last().unwrap_or("failed"));
    }
    String::from_utf8(output.stdout).context("tar listed names that aren't UTF-8")
}

/// Every name `tar --list` printed sits in [`Layout::top`] and is made of [`plain_name`]s. `tar`
/// prints a name with a byte it can't show escaped by a backslash, which [`plain_name`] refuses.
fn check_listing(listing: &str, layout: &Layout<'_>) -> Result<(), String> {
    let max = layout.caps.entries;
    let mut entries: usize = 0;
    for name in listing.lines() {
        entries += 1;
        if entries > max {
            return Err(format!("more than {max} entries"));
        }
        let shown: String = name.chars().take(200).collect();
        let mut components = name.strip_suffix('/').unwrap_or(name).split('/');
        if let Some(top) = layout.top
            && components.next() != Some(top)
        {
            return Err(format!("{shown} outside its {top} folder"));
        }
        if !components.all(plain_name) {
            return Err(format!("the name {shown}"));
        }
    }
    if entries == 0 {
        return Err("nothing".to_owned());
    }
    Ok(())
}

fn plain_name(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && name != "."
        && name != ".."
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
}

/// `staging` holds `top` alone (or is it), and `top` only folders, plain files and links that
/// resolve to something inside it, within `caps`. Blocking file I/O.
fn check_tree(staging: &Path, top: &Path, caps: Caps) -> Result<(), String> {
    let shown = |path: &Path| path.strip_prefix(staging).unwrap_or(path).display().to_string();
    if staging != top {
        for read in std::fs::read_dir(staging).map_err(|err| err.to_string())? {
            let entry = read.map_err(|err| err.to_string())?;
            if entry.path() != top {
                return Err(format!("{} beside its folder", shown(&entry.path())));
            }
        }
    }
    let real_top = std::fs::canonicalize(top).map_err(|err| format!("no folder: {err}"))?;
    let mut count: usize = 0;
    let mut unpacked: u64 = 0;
    let mut pending = vec![top.to_owned()];
    while let Some(dir) = pending.pop() {
        for read in std::fs::read_dir(&dir).map_err(|err| err.to_string())? {
            let entry = read.map_err(|err| err.to_string())?;
            count += 1;
            if count > caps.entries {
                return Err(format!("more than {} entries", caps.entries));
            }
            // Not followed: a link is the entry itself.
            let kind = entry.file_type().map_err(|err| err.to_string())?;
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_symlink() {
                // Resolved in full, since a link through another link can leave by `..` what each
                // link's own text keeps inside.
                let inside = std::fs::canonicalize(&path).is_ok_and(|real| real.starts_with(&real_top));
                if !inside {
                    return Err(format!("a link leaving its folder: {}", shown(&path)));
                }
            } else if kind.is_file() {
                let size = entry.metadata().map_err(|err| err.to_string())?.len();
                unpacked = unpacked.saturating_add(size);
                if size > caps.file_bytes || unpacked > caps.unpacked_bytes {
                    return Err(format!("{}, too large unpacked ({size} bytes)", shown(&path)));
                }
            } else {
                return Err(format!("a special file: {}", shown(&path)));
            }
        }
    }
    Ok(())
}

/// Takes `folder`'s install lock, then removes what installs cut short by a crash left behind.
pub(super) async fn lock(folder: &Path, what: &'static str) -> anyhow::Result<File> {
    let folder = folder.to_owned();
    let locked = tokio::task::spawn_blocking(move || {
        let lock = File::create(folder.join(LOCK))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("another decanter process is installing {what}"),
                ));
            }
            Err(TryLockError::Error(err)) => return Err(err),
        }
        sweep_stale(&folder, what);
        Ok(lock)
    })
    .await
    .with_context(|| format!("locking the {what} folder"))?;
    locked.with_context(|| format!("locking the {what} folder"))
}

/// Best effort, said in the log. Blocking file I/O.
fn sweep_stale(folder: &Path, what: &str) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == LOCK || !name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Ok(()) => tracing::info!(path = %path.display(), what, "interrupted install removed"),
            Err(err) => tracing::warn!(path = %path.display(), what, %err, "cannot remove an interrupted install"),
        }
    }
}

/// The archive and staging folder of an install that ends early, a cancel dropping its future
/// included, removed on a thread of their own since a staging folder can hold over a gigabyte.
pub(super) struct Leftovers {
    pub what: &'static str,
    pub paths: Vec<PathBuf>,
}

impl Drop for Leftovers {
    fn drop(&mut self) {
        let (what, paths) = (self.what, std::mem::take(&mut self.paths));
        let spawned = std::thread::Builder::new()
            .name("install-cleanup".to_owned())
            .spawn(move || {
                for path in paths {
                    let removed = if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                    if let Err(err) = removed
                        && err.kind() != io::ErrorKind::NotFound
                    {
                        tracing::warn!(path = %path.display(), what, %err, "cannot remove what an install left");
                    }
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(what, %err, "cannot start removing what an install left");
        }
    }
}
