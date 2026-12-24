//! Bringing a whole prefix across safely: never a half-written prefix
//! where the game will look for one.
//!
//! The bytes land in a `.<name>.partial` directory beside the destination
//! and it only takes the destination's name, in one rename, once all of
//! them are there. rsync does the copying when it's installed — it checks
//! every file against a checksum as it writes it, keeps links, hard links,
//! permissions and times, and a retry of the same import picks up where
//! an interrupted one stopped. Without it, decanter's own copy fills the
//! same staging directory from scratch.
//!
//! A staging directory only lives as long as the form that could retry
//! into it: leaving the form, or opening the page afresh, deletes any. A
//! copy the user cancels deletes its own at once, since there is nothing
//! left to retry.

use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use decanter_core::MoveProgress;

use crate::i18n::Text;

/// Where rsync keeps a file it was interrupted on, inside the staging directory.
const PARTIAL_DIR: &str = ".rsync-partial";

/// How far a copy has got, written from the import's blocking thread and
/// read by the UI on its own timer —
/// an import's, or a game moving between library folders. Stays at zero for a same-disk move,
/// which is a rename with nothing to count.
#[derive(Default)]
pub struct Progress {
    copied: AtomicU64,
    total: AtomicU64,
    stop: AtomicBool,
}

impl Progress {
    /// `(copied, total)` bytes, or `None` before the total is known — the
    /// size walk of a big prefix alone takes a while.
    pub fn snapshot(&self) -> Option<(u64, u64)> {
        let total = self.total.load(Ordering::Relaxed);
        (total > 0).then(|| (self.copied.load(Ordering::Relaxed), total))
    }

    pub fn record(&self, progress: MoveProgress) {
        self.total.store(progress.total_bytes, Ordering::Relaxed);
        self.copied.store(progress.bytes_copied, Ordering::Relaxed);
    }

    /// Asks the copy reporting here to stop; [`bring`] then ends with
    /// [`Error::Cancelled`] and nothing left at the destination.
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// The flag [`bring`] watches for [`Self::cancel`].
    pub const fn stop_flag(&self) -> &AtomicBool {
        &self.stop
    }
}

/// Why a prefix could not be brought across: logged as it is, worded for the UI by
/// [`Error::localized`], which is also what it becomes as a view's [`Text`] error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{} is not empty: {err}", path.display())]
    NotEmpty { path: PathBuf, err: io::Error },
    #[error("rename into place failed: {0}")]
    Place(io::Error),
    #[error("measuring {} failed: {err}", path.display())]
    Measure { path: PathBuf, err: io::Error },
    #[error("removing {} failed: {err}", path.display())]
    Clean { path: PathBuf, err: io::Error },
    #[error("copy failed: {0}")]
    Copy(io::Error),
    #[error("rsync failed: {0}")]
    Rsync(String),
    #[error("the copy holds {found} bytes of {expected}")]
    Verify { expected: u64, found: u64 },
    #[error("cancelled")]
    Cancelled,
}

impl Error {
    pub fn localized(&self) -> Text {
        match self {
            Self::NotEmpty { path, err } => Text::new("external.transfer.errors.not_empty")
                .arg("path", path.display())
                .arg("error", err),
            Self::Place(err) => Text::new("external.transfer.errors.place").arg("error", err),
            Self::Measure { path, err } => Text::new("external.transfer.errors.measure")
                .arg("path", path.display())
                .arg("error", err),
            Self::Clean { path, err } => Text::new("external.transfer.errors.clean")
                .arg("path", path.display())
                .arg("error", err),
            Self::Copy(err) => Text::new("external.transfer.errors.copy").arg("error", err),
            Self::Rsync(err) => Text::new("external.transfer.errors.rsync").arg("error", err),
            Self::Verify { expected, found } => Text::new("external.transfer.errors.verify")
                .arg("found", crate::format::bytes(*found))
                .arg("expected", crate::format::bytes(*expected)),
            Self::Cancelled => Text::new("external.transfer.errors.cancelled"),
        }
    }
}

impl From<Error> for Text {
    fn from(err: Error) -> Self {
        err.localized()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Only an imported prefix is ever copied.
    Copy,
    Move,
}

/// Brings `src` to `dst`, which must not exist yet (or be empty).
///
/// A move on one filesystem is a rename; anything else is a copy, and for a
/// move `src` is removed only once the copy is whole and its size checked
/// against the original. `stop` turning ends a copy with
/// [`Error::Cancelled`], its staging directory removed and `src` untouched;
/// a rename is never stopped.
pub fn bring(
    src: &Path,
    dst: &Path,
    mode: Mode,
    stop: &AtomicBool,
    on_progress: impl FnMut(MoveProgress),
) -> Result<(), Error> {
    if dst.is_dir() {
        // Left by an installer run that wrote nothing; it would block the
        // rename below.
        crate::achv_try!(std::fs::remove_dir(dst).map_err(|err| Error::NotEmpty {
            path: dst.to_owned(),
            err
        }));
    }
    if mode == Mode::Move && std::fs::rename(src, dst).is_ok() {
        tracing::info!(from = %src.display(), to = %dst.display(), "prefix moved (rename)");
        return Ok(());
    }
    let staging = staging_for(dst);
    let total_bytes = match copy(src, &staging, stop, on_progress) {
        Ok(total_bytes) => total_bytes,
        Err(Error::Cancelled) => {
            tracing::info!(from = %src.display(), to = %dst.display(), "copy cancelled");
            if let Err(err) = std::fs::remove_dir_all(&staging)
                && err.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(dir = %staging.display(), %err, "could not remove a cancelled copy");
            }
            return Err(Error::Cancelled);
        }
        Err(err) => return Err(err),
    };
    if mode == Mode::Move {
        // The original goes next, so whatever went missing on the way
        // would be gone for good.
        let found = crate::achv_try!(decanter_core::directory_size(&staging).map_err(|err| Error::Measure {
            path: staging.clone(),
            err
        }));
        if found != total_bytes {
            tracing::error!(from = %src.display(), staging = %staging.display(), total_bytes, found, "copy is incomplete, keeping the original");
            return Err(Error::Verify {
                expected: total_bytes,
                found,
            });
        }
    }
    crate::achv_try!(std::fs::rename(&staging, dst).map_err(Error::Place));
    if mode == Mode::Move
        && let Err(err) = std::fs::remove_dir_all(src)
    {
        // The game is already whole at `dst`; this only leaves the old copy
        // taking space.
        tracing::warn!(dir = %src.display(), %err, "copied the prefix but could not remove the original");
    }
    tracing::info!(from = %src.display(), to = %dst.display(), moved = mode == Mode::Move, "prefix brought over (copy)");
    Ok(())
}

/// Deletes `dst`'s staging directory, if an import left one behind — off
/// the calling thread, since it can be tens of GB.
pub fn discard_staging(dst: &Path) {
    let staging = staging_for(dst);
    if staging.exists() {
        remove_in_background(staging);
    }
}

/// Deletes every staging directory directly under `dir` — a profile's
/// `compatdata`, where only an import still being set up could use one.
pub fn discard_all_staging(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with('.') && name.ends_with(".partial")
        })
        .for_each(|entry| remove_in_background(entry.path()));
}

fn remove_in_background(staging: PathBuf) {
    std::thread::spawn(move || match std::fs::remove_dir_all(&staging) {
        Ok(()) => tracing::info!(dir = %staging.display(), "removed an abandoned prefix copy"),
        Err(err) => tracing::warn!(dir = %staging.display(), %err, "could not remove an abandoned prefix copy"),
    });
}

fn staging_for(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .map_or_else(Default::default, |name| name.to_string_lossy().into_owned());
    dst.with_file_name(format!(".{name}.partial"))
}

/// Fills `staging` with `src`'s files; the total it measured on the way.
fn copy(
    src: &Path,
    staging: &Path,
    stop: &AtomicBool,
    mut on_progress: impl FnMut(MoveProgress),
) -> Result<u64, Error> {
    let total_bytes = crate::achv_try!(decanter_core::directory_size(src).map_err(|err| Error::Measure {
        path: src.to_owned(),
        err
    }));
    on_progress(MoveProgress {
        bytes_copied: 0,
        total_bytes,
    });
    match rsync(src, staging, total_bytes, stop, &mut on_progress) {
        Err(RsyncError::Missing) => {
            tracing::info!("rsync not installed, copying the prefix with the built-in copy");
            // The built-in copy can't resume: whatever an earlier attempt
            // left would only collide with it.
            if staging.exists() {
                crate::achv_try!(std::fs::remove_dir_all(staging).map_err(|err| Error::Clean {
                    path: staging.to_owned(),
                    err
                }));
            }
            match decanter_core::copy_dir(src, staging, stop, on_progress) {
                Ok(()) => Ok(total_bytes),
                Err(_) if stop.load(Ordering::Relaxed) => Err(Error::Cancelled),
                Err(err) => Err(Error::Copy(err)),
            }
        }
        Err(RsyncError::Failed(err)) => Err(Error::Rsync(err)),
        Err(RsyncError::Stopped) => Err(Error::Cancelled),
        Ok(()) => {
            crate::achv_try!(discard_partials(staging).map_err(|err| Error::Clean {
                path: staging.to_owned(),
                err
            }));
            Ok(total_bytes)
        }
    }
}

/// `--delete` spares rsync's partial folders, so one left for a file the source no longer has would
/// be counted as part of the copy.
fn discard_partials(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if entry.file_name() == PARTIAL_DIR {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            discard_partials(&entry.path())?;
        }
    }
    Ok(())
}

enum RsyncError {
    /// Not installed: the built-in copy takes over.
    Missing,
    Failed(String),
    Stopped,
}

fn rsync(
    src: &Path,
    staging: &Path,
    total_bytes: u64,
    stop: &AtomicBool,
    on_progress: &mut impl FnMut(MoveProgress),
) -> Result<(), RsyncError> {
    // Trailing slashes: copy the contents of `src` into `staging`, not
    // `src` itself as a subdirectory.
    let contents_of = |dir: &Path| {
        let mut argument = OsString::from(dir);
        argument.push("/");
        argument
    };
    let (from, to) = (contents_of(src), contents_of(staging));
    let mut child = match Command::new("rsync")
        // -a keeps links as links, permissions, times; -H hard links; -S
        // sparse files. --partial-dir keeps an interrupted file for the
        // next attempt to resume instead of starting it over. --delete
        // because a resumed staging directory may hold files the source no
        // longer does, which would fail the size check for good.
        .args(["-aHS", "--delete", "--no-inc-recursive", "--info=progress2"])
        .arg(format!("--partial-dir={PARTIAL_DIR}"))
        .arg("--")
        .arg(&from)
        .arg(&to)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(RsyncError::Missing),
        Err(err) => return Err(RsyncError::Failed(err.to_string())),
    };
    tracing::info!(from = %src.display(), to = %staging.display(), "copying prefix with rsync");
    // Drained on its own thread: a full stderr pipe would stall rsync
    // while this one is still reading stdout.
    let stderr = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        })
    });
    // Read on its own thread too, so that a cancel is seen while rsync
    // prints nothing (a large file between two progress updates).
    let (sender, updates) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            // progress2 rewrites one line with `\r`: "  1,234,567  12%  ...".
            for chunk in BufReader::new(stdout).split(b'\r').map_while(Result::ok) {
                if let Some(bytes_copied) = transferred(&chunk)
                    && sender.send(bytes_copied).is_err()
                {
                    return;
                }
            }
        });
    } else {
        drop(sender);
    }
    loop {
        match updates.recv_timeout(Duration::from_millis(200)) {
            Ok(bytes_copied) => on_progress(MoveProgress {
                bytes_copied: bytes_copied.min(total_bytes),
                total_bytes,
            }),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if stop.load(Ordering::Relaxed) {
            if let Err(err) = child.kill().and_then(|()| child.wait().map(drop)) {
                tracing::warn!(%err, "could not stop rsync");
            }
            tracing::info!(to = %staging.display(), "rsync stopped");
            return Err(RsyncError::Stopped);
        }
    }
    let status = child.wait().map_err(|err| RsyncError::Failed(err.to_string()))?;
    let stderr = stderr.and_then(|thread| thread.join().ok()).unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    tracing::error!(%status, stderr = stderr.trim(), "rsync failed");
    let last = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    Err(RsyncError::Failed(format!("{status}: {}", last.trim())))
}

/// The byte count leading one progress2 update.
fn transferred(chunk: &[u8]) -> Option<u64> {
    let line = std::str::from_utf8(chunk).ok()?;
    let first = line.split_whitespace().next()?;
    first.replace(',', "").parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("decanter-transfer-{name}-{}", std::process::id()))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copies_a_prefix_whose_path_is_not_utf8() -> anyhow::Result<()> {
        use std::os::unix::ffi::OsStrExt as _;

        let base = scratch("bytes");
        let src = base.join(std::ffi::OsStr::from_bytes(b"pre\xfffix"));
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("system.reg"), b"registry")?;
        let dst = base.join("copy");

        bring(&src, &dst, Mode::Copy, &AtomicBool::new(false), |_| {})?;
        assert_eq!(std::fs::read(dst.join("system.reg"))?, b"registry");
        std::fs::remove_dir_all(&base)?;
        Ok(())
    }

    #[test]
    fn a_resumed_copy_drops_what_the_source_no_longer_has() -> anyhow::Result<()> {
        let base = scratch("leftovers");
        let src = base.join("src");
        std::fs::create_dir_all(src.join("drive_c"))?;
        std::fs::write(src.join("drive_c").join("save"), b"save")?;
        let staging = base.join(".dst.partial");
        let partials = staging.join("drive_c").join(PARTIAL_DIR);
        std::fs::create_dir_all(&partials)?;
        std::fs::write(partials.join("gone"), b"half a file")?;
        std::fs::write(staging.join("stale"), b"since deleted")?;

        let total = copy(&src, &staging, &AtomicBool::new(false), |_| {})?;
        assert_eq!(decanter_core::directory_size(&staging)?, total);
        std::fs::remove_dir_all(&base)?;
        Ok(())
    }
}
