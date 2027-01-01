//! One decanter window per session: two of them write the same logs, database and queues. The
//! first holds an exclusive lock, which the OS drops with its process; a later one leaves a request
//! for it to show itself and exits. Headless subcommands don't take part, since a Steam shortcut
//! has to run a game while the window is open.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::App;

const LOCK: &str = "decanter-window.lock";
const SHOW: &str = "decanter-window.show";
const TICK: Duration = Duration::from_millis(300);

/// The right to be the window, held for as long as this lives.
pub struct Instance {
    _lock: File,
    show: PathBuf,
}

impl Instance {
    fn take_request(&self) -> bool {
        take(&self.show)
    }
}

pub enum Claim {
    First(Instance),
    /// Another window runs and has been asked to show itself.
    Taken,
    /// No lock to be had, so decanter starts without the guarantee rather than not at all.
    Unguarded,
}

pub fn claim() -> Claim {
    let Some(dir) = decanter_core::platform::lock_dir() else {
        tracing::warn!("no runtime folder, a second decanter window would not be noticed");
        return Claim::Unguarded;
    };
    claim_in(&dir)
}

fn claim_in(dir: &Path) -> Claim {
    let path = dir.join(LOCK);
    let show = dir.join(SHOW);
    let opened = OpenOptions::new().create(true).truncate(false).write(true).open(&path);
    let locked = opened
        .map_err(TryLockError::Error)
        .and_then(|file| file.try_lock().map(|()| file));
    match locked {
        Ok(file) => {
            // Left by a second start whose window closed before answering it.
            take(&show);
            Claim::First(Instance { _lock: file, show })
        }
        Err(TryLockError::WouldBlock) => {
            if let Err(err) = std::fs::write(&show, []) {
                tracing::warn!(path = %show.display(), %err, "cannot ask the running decanter to show its window");
            }
            Claim::Taken
        }
        Err(TryLockError::Error(err)) => {
            tracing::warn!(path = %path.display(), %err, "cannot take the window lock");
            Claim::Unguarded
        }
    }
}

fn take(request: &Path) -> bool {
    match std::fs::remove_file(request) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => {
            tracing::debug!(path = %request.display(), %err, "cannot take the request to show the window");
            false
        }
    }
}

/// Brings the window up whenever a later start asks, and holds `instance` while the app runs.
pub fn watch(instance: Instance, cx: &App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(TICK).await;
            if instance.take_request() {
                tracing::info!("another start asked for the window");
                cx.update(crate::views::show_main_window);
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> io::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("decanter-instance-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn a_second_start_asks_the_first_to_show_itself() -> io::Result<()> {
        let dir = folder("second")?;
        let Claim::First(first) = claim_in(&dir) else {
            return Err(io::Error::other("the first start was refused"));
        };
        assert!(!first.take_request());
        assert!(matches!(claim_in(&dir), Claim::Taken));
        assert!(first.take_request());
        assert!(!first.take_request());
        std::fs::remove_dir_all(&dir)
    }

    #[test]
    fn a_closed_window_leaves_its_place_and_no_request() -> io::Result<()> {
        let dir = folder("closed")?;
        let first = claim_in(&dir);
        std::fs::write(dir.join(SHOW), [])?;
        drop(first);
        let Claim::First(next) = claim_in(&dir) else {
            return Err(io::Error::other("the lock outlived its holder"));
        };
        assert!(!next.take_request());
        std::fs::remove_dir_all(&dir)
    }
}
