//! One writer at a time over what a game's mods folder holds, since two windows on the game, a
//! launch, or a tab reading itself again while the player changes something would each write back
//! what it read before the other's change.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use decanter_core::{platform, private};
use sha2::{Digest as _, Sha256};

use crate::Result;
use crate::game::GameMods;
use crate::import::hex;

/// What a writer has for itself. Whoever needs both takes [`Self::Install`] first, and the work done
/// under one can't take it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Guarded {
    /// The accounts' sets and the mods' `mod.toml`, between reading one and writing it back.
    Records,
    /// A Steam game's install with its ledger and saved files, for a whole pass. Apart from the
    /// records because a pass may copy for minutes, which no toggle should wait for.
    Install,
    /// The game's pack files and their notes. Taken before the others, since applying a pack changes
    /// the records while it holds this.
    Packs,
}

impl Guarded {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Records => "records",
            Self::Install => "install",
            Self::Packs => "packs",
        }
    }
}

type Locks = HashMap<(PathBuf, Guarded), Arc<Mutex<()>>>;

/// Apart from the file's lock, which can't always be had.
fn in_process(dir: &Path, guarded: Guarded) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<Locks>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(locks.entry((dir.to_path_buf(), guarded)).or_default())
}

/// Outside the mods folder, which can be deleted or moved while it is held.
fn lock_path(dir: &Path, guarded: Guarded) -> Option<PathBuf> {
    let game = hex(&Sha256::digest(dir.as_os_str().as_encoded_bytes()));
    Some(platform::lock_dir()?.join(format!("decanter-mods-{game}-{}.lock", guarded.as_str())))
}

/// `None` when the lock can't be had, which guards within this process only: refusing would keep the
/// player from changing the mods at all. The system drops the lock with the process that holds it.
fn across_processes(dir: &Path, guarded: Guarded) -> Option<File> {
    let path = lock_path(dir, guarded)?;
    private::file_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .and_then(|file| file.lock().map(|()| file))
        .inspect_err(|err| tracing::warn!(path = %path.display(), %err, "cannot lock the game's mods against other decanter processes"))
        .ok()
}

fn locked<T>(dir: &Path, guarded: Guarded, work: impl FnOnce() -> T) -> T {
    let caller = in_process(dir, guarded);
    let _caller = caller.lock().unwrap_or_else(PoisonError::into_inner);
    let _process = across_processes(dir, guarded);
    work()
}

impl GameMods {
    /// Does `work` once nobody else has `guarded`, waiting for whoever has it.
    pub(crate) fn alone<T>(&self, guarded: Guarded, work: impl FnOnce() -> Result<T>) -> Result<T> {
        locked(&self.dir, guarded, work)
    }

    /// Does `work` once nobody else is writing the game's pack files, for whoever reads one and
    /// writes it back. `work` must not call this again, which would wait for itself; it may change
    /// the mods.
    #[inline]
    pub fn alone_with_packs<T>(&self, work: impl FnOnce() -> T) -> T {
        locked(&self.dir, Guarded::Packs, work)
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::sync::mpsc;

    use super::*;
    use crate::game::Store;

    #[test]
    fn a_writer_waits_for_another_process() -> core::result::Result<(), Box<dyn core::error::Error>> {
        let install = std::env::temp_dir().join(format!("{}/common/Game", uuid::Uuid::new_v4()));
        let game = GameMods::new(&install, Store::Gog, "2")?;
        let Some(path) = lock_path(&game.dir, Guarded::Records) else {
            return Ok(());
        };
        // Another handle on the file is what another process would hold.
        let other = File::create(&path)?;
        other.lock()?;
        let (done, wait) = mpsc::channel();
        let (early, late) = std::thread::scope(|scope| {
            scope.spawn(|| game.alone(Guarded::Records, || Ok(done.send(()))));
            let early = wait.recv_timeout(Duration::from_millis(200));
            drop(other);
            (early, wait.recv_timeout(Duration::from_secs(10)))
        });
        std::fs::remove_file(&path)?;
        assert!(early.is_err());
        assert!(late.is_ok());
        Ok(())
    }
}
