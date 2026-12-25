//! Which games are being played, whichever decanter process started them: the window's Play, or
//! the CLI a Steam shortcut or a task bar entry runs. Each session holds an exclusive lock on a
//! file of its own beside the database (`running/<key>.lock`) for as long as it lasts, with who
//! holds it in `<key>.json`, apart since a Windows lock also bars reading the locked file. The OS
//! drops a lock with its process ([`File::try_lock`]), so a holder that crashed never reads as
//! running, and a second start of the same game finds the lock taken and refuses.
//!
//! A session lasts until its cloud saves are synced, past the game's own exit: whatever changes the
//! save folder claims the game first, since a sync that found it half changed would take the saves
//! missing from it for ones the player deleted, and delete them in the cloud.
//!
//! The lock files are left in place once released: removing one would let a process that opened
//! it just before lock the removed file while a third one creates and locks a new one.
//!
//! [`File::try_lock`]: https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock

use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use gpui::{AsyncApp, WeakEntity};
use serde::{Deserialize, Serialize};

use crate::i18n::Text;
use crate::state::{Background, DownloadKey};

/// How often the window looks for games another decanter process started or ended.
const TICK: Duration = Duration::from_secs(2);
/// How often [`claim_when_free`] tries again.
const RETRY: Duration = Duration::from_millis(500);
/// How long [`take`] waits out windows probing the lock, which each hold it for microseconds.
const PROBED: Duration = Duration::from_millis(250);

/// The game a session is of, as each section finds it again.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Game {
    Pc {
        account_id: String,
        game_id: String,
    },
    /// Claimed by title, since two dumps of one title share its saves.
    Ps {
        title_id: String,
        dir: PathBuf,
    },
}

impl Game {
    pub fn pc(account_id: &str, game_id: &str) -> Self {
        Self::Pc {
            account_id: account_id.to_owned(),
            game_id: game_id.to_owned(),
        }
    }

    pub fn ps(title_id: &str, dir: &Path) -> Self {
        Self::Ps {
            title_id: title_id.to_owned(),
            dir: dir.to_owned(),
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Pc { account_id, game_id } => format!(
                "pc.{}.{}",
                decanter_core::game_key(account_id),
                decanter_core::game_key(game_id)
            ),
            Self::Ps { title_id, .. } => format!("ps.{}", decanter_core::game_key(title_id)),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Holder {
    pid: u32,
    /// Seconds since the Unix epoch.
    started: u64,
    game: Game,
}

/// A game's session, held until dropped.
#[must_use = "the game reads as not running as soon as this is dropped"]
pub struct Claim {
    _lock: File,
    holder: PathBuf,
}

impl Drop for Claim {
    fn drop(&mut self) {
        remove_record(&self.holder);
    }
}

fn remove_record(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %err, "could not remove the running game's record");
    }
}

/// The game's session is held, by this process or another one: it is being played, or its saves are syncing.
#[derive(Debug, thiserror::Error)]
#[error("the game is running or its saves are syncing (decanter process {})", pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string()))]
pub struct Busy {
    pub pid: Option<u32>,
}

impl Busy {
    pub fn localized(&self) -> Text {
        if self.pid == Some(std::process::id()) {
            Text::new("common.game_busy")
        } else {
            Text::new("common.busy_elsewhere")
        }
    }
}

fn dir() -> Option<PathBuf> {
    decanter_core::bootstrap::active_db_path()?
        .parent()
        .map(|data| data.join("running"))
}

fn paths(dir: &Path, key: &str) -> (PathBuf, PathBuf) {
    (dir.join(format!("{key}.lock")), dir.join(format!("{key}.json")))
}

/// Claims `game`'s session for this process. `Ok(None)` when it can't be recorded (no library, a
/// folder that can't be written): the game still starts, only other processes won't see it.
///
/// # Errors
/// [`Busy`] while any process, this one included, holds the game's session.
pub fn claim(game: Game) -> Result<Option<Claim>, Busy> {
    let Some(dir) = dir() else {
        tracing::warn!("no library to record the running game in, other decanter processes won't see it");
        return Ok(None);
    };
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!(dir = %dir.display(), %err, "could not create the running games' folder, other decanter processes won't see the game");
        return Ok(None);
    }
    let key = game.key();
    let (lock_path, holder_path) = paths(&dir, &key);
    let file = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(path = %lock_path.display(), %err, "could not open the running game's lock, other decanter processes won't see the game");
            return Ok(None);
        }
    };
    match take(&file) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let pid = read_holder(&holder_path).map(|holder| holder.pid);
            tracing::info!(key, pid, "the game's session is already held");
            return Err(Busy { pid });
        }
        Err(TryLockError::Error(err)) => {
            tracing::warn!(path = %lock_path.display(), %err, "could not lock the running game's record, other decanter processes won't see the game");
            return Ok(None);
        }
    }
    // A session that crashed left its own, whose pid would pass for this one's if the write below fails.
    remove_record(&holder_path);
    let holder = Holder {
        pid: std::process::id(),
        started: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
        game,
    };
    let written = serde_json::to_vec(&holder)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&holder_path, bytes));
    if let Err(err) = written {
        tracing::warn!(path = %holder_path.display(), %err, "could not record who runs the game, other decanter processes can't show it running or stop it");
    }
    tracing::debug!(key, pid = holder.pid, "game session claimed");
    Ok(Some(Claim {
        _lock: file,
        holder: holder_path,
    }))
}

/// Locks a session's `file`. A window looking for running games shares the lock for an instant
/// ([`live_holder`]), which would refuse a launch as if the game were running: whoever plays it holds the
/// lock alone, so one that can still be shared is only being probed and is tried again.
fn take(file: &File) -> Result<(), TryLockError> {
    let asked = Instant::now();
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) if asked.elapsed() < PROBED => {}
            outcome => return outcome,
        }
        file.try_lock_shared()?;
        file.unlock().map_err(TryLockError::Error)?;
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// [`claim`], waiting up to `limit` for a session that is ending to sync its saves.
///
/// # Errors
/// [`Busy`] when the game's session is still held after `limit`.
pub async fn claim_when_free(game: Game, limit: Duration) -> Result<Option<Claim>, Busy> {
    let asked = Instant::now();
    loop {
        match claim(game.clone()) {
            Err(_) if asked.elapsed() < limit => tokio::time::sleep(RETRY).await,
            outcome => return outcome,
        }
    }
}

fn read_holder(path: &Path) -> Option<Holder> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes)
        .inspect_err(|err| tracing::warn!(path = %path.display(), %err, "unreadable running game record"))
        .ok()
}

/// Who holds the session at `lock_path` now, `None` once nobody does.
fn live_holder(lock_path: &Path, holder_path: &Path) -> Option<Holder> {
    let file = File::open(lock_path).ok()?;
    match file.try_lock_shared() {
        Ok(()) => None,
        Err(TryLockError::WouldBlock) => read_holder(holder_path),
        Err(TryLockError::Error(err)) => {
            tracing::debug!(path = %lock_path.display(), %err, "could not probe a running game's lock");
            None
        }
    }
}

/// The games other decanter processes are playing now. Blocking: a folder read and a lock probe
/// per game ever played.
fn others() -> Vec<Game> {
    let Some(dir) = dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let own = std::process::id();
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let lock_path = entry.path();
            let key = lock_path.file_name()?.to_str()?.strip_suffix(".lock")?.to_owned();
            let (_, holder_path) = paths(&dir, &key);
            live_holder(&lock_path, &holder_path)
        })
        .filter(|holder| holder.pid != own)
        .map(|holder| holder.game)
        .collect()
}

/// Asks the decanter process playing `game` to stop it, as Steam's Stop asks it: that process
/// stops the game and keeps its books (playtime, cloud saves, the run's log and failures). The
/// holder is read again here and must have the session's lock open, so a process that ended since
/// the window last looked, or one a crash left recorded, is never signalled under a reused pid.
pub fn stop(game: &Game) {
    let Some(dir) = dir() else {
        return;
    };
    let key = game.key();
    let (lock_path, holder_path) = paths(&dir, &key);
    let Some(holder) = live_holder(&lock_path, &holder_path) else {
        tracing::info!(key, "the game another decanter process played has ended already");
        return;
    };
    if holder.pid == std::process::id() {
        return;
    }
    signal_stop(&key, holder.pid, &lock_path);
}

#[cfg(target_os = "linux")]
fn signal_stop(key: &str, pid: u32, lock_path: &Path) {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    // 0 and 1 would signal a process group or init (POSIX `kill`), never a decanter process.
    let Some(raw) = i32::try_from(pid).ok().filter(|raw| *raw > 1) else {
        tracing::warn!(key, pid, "unusable pid in the running game's record, not signalled");
        return;
    };
    if !has_open(pid, lock_path) {
        tracing::warn!(
            key,
            pid,
            "the running game's record names a process that doesn't hold its session, not signalled"
        );
        return;
    }
    match kill(Pid::from_raw(raw), Signal::SIGTERM) {
        Ok(()) => tracing::info!(key, pid, "asked the decanter process playing the game to stop it"),
        Err(err) => tracing::warn!(key, pid, %err, "could not ask the decanter process playing the game to stop it"),
    }
}

/// Whether `pid` has the file at `path` open, from its `/proc/<pid>/fd`
/// ([proc_pid_fd(5)](https://man7.org/linux/man-pages/man5/proc_pid_fd.5.html)).
#[cfg(target_os = "linux")]
fn has_open(pid: u32, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(wanted) = std::fs::metadata(path) else {
        return false;
    };
    std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|open| {
        open.filter_map(|entry| std::fs::metadata(entry.ok()?.path()).ok())
            .any(|file| (file.dev(), file.ino()) == (wanted.dev(), wanted.ino()))
    })
}

#[cfg(not(target_os = "linux"))]
fn signal_stop(key: &str, pid: u32, _lock_path: &Path) {
    tracing::warn!(
        key,
        pid,
        "stopping a game another decanter process plays is not supported on this system"
    );
}

/// Shows in the window what other decanter processes are playing, as running and stoppable, and
/// takes it off once they end.
pub async fn watch(background: WeakEntity<Background>, cx: &mut AsyncApp) {
    loop {
        cx.background_executor().timer(TICK).await;
        let games = cx.background_executor().spawn(async { others() }).await;
        let mut pc = HashSet::new();
        let mut ps = HashSet::new();
        for game in games {
            match game {
                Game::Pc { account_id, game_id } => {
                    pc.insert(DownloadKey::new(&account_id, &game_id));
                }
                Game::Ps { dir, .. } => {
                    ps.insert(dir);
                }
            }
        }
        if background
            .update(cx, |background, cx| background.set_elsewhere(pc, cx))
            .is_err()
        {
            return;
        }
        cx.update(|cx| crate::state::Ps::set_elsewhere(ps, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_game_reads_as_running_or_syncing_whoever_holds_it() {
        let own = std::process::id();
        let texts = [Some(own), Some(own.wrapping_add(1)), None].map(|pid| Busy { pid }.localized());
        let expected = ["common.game_busy", "common.busy_elsewhere", "common.busy_elsewhere"].map(Text::new);
        assert_eq!(texts, expected);
    }
    #[test]
    fn a_claim_replaces_the_record_a_crash_left() -> Result<(), Box<dyn std::error::Error>> {
        if crate::own_library::enter("running::tests::a_claim_replaces_the_record_a_crash_left")?.is_none() {
            return Ok(());
        }
        let game = Game::pc("1", "2");
        let (_, record) = paths(&dir().ok_or("no library")?, &game.key());
        std::fs::create_dir_all(record.parent().ok_or("no folder")?)?;
        let left = Holder {
            pid: std::process::id().wrapping_add(1),
            started: 0,
            game: game.clone(),
        };
        std::fs::write(&record, serde_json::to_vec(&left)?)?;
        // One that can't be written over, which leaves the crashed process's pid in it.
        let mut permissions = std::fs::metadata(&record)?.permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&record, permissions)?;

        let _session = claim(game)?;

        assert_eq!(read_holder(&record).map(|holder| holder.pid), Some(std::process::id()));
        Ok(())
    }

    #[test]
    fn a_launch_waits_out_a_window_probing_the_session() -> Result<(), Box<dyn std::error::Error>> {
        if crate::own_library::enter("running::tests::a_launch_waits_out_a_window_probing_the_session")?.is_none() {
            return Ok(());
        }
        let game = Game::pc("1", "2");
        drop(claim(game.clone())?);
        let (lock, _) = paths(&dir().ok_or("no library")?, &game.key());
        let probe = File::open(&lock)?;
        probe.try_lock_shared()?;
        let probing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(probe);
        });

        let session = claim(game);

        assert!(probing.join().is_ok());
        assert!(session?.is_some());
        Ok(())
    }

    #[test]
    fn a_played_game_is_refused_at_once() -> Result<(), Box<dyn std::error::Error>> {
        if crate::own_library::enter("running::tests::a_played_game_is_refused_at_once")?.is_none() {
            return Ok(());
        }
        let game = Game::pc("1", "2");
        let _session = claim(game.clone())?;
        let asked = Instant::now();
        assert!(claim(game).is_err());
        assert!(asked.elapsed() < PROBED);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_does_not_hold_the_session_is_not_signalled() -> Result<(), Box<dyn std::error::Error>> {
        let name = "running::tests::a_process_that_does_not_hold_the_session_is_not_signalled";
        if crate::own_library::enter(name)?.is_none() {
            return Ok(());
        }
        let game = Game::pc("1", "2");
        let _session = claim(game.clone())?;
        let (lock, record) = paths(&dir().ok_or("no library")?, &game.key());
        assert!(has_open(std::process::id(), &lock));
        let mut bystander = std::process::Command::new("sleep").arg("60").spawn()?;
        let stale = Holder {
            pid: bystander.id(),
            started: 0,
            game: game.clone(),
        };
        std::fs::write(&record, serde_json::to_vec(&stale)?)?;

        stop(&game);

        std::thread::sleep(Duration::from_millis(200));
        let ended = bystander.try_wait()?;
        bystander.kill()?;
        bystander.wait()?;
        assert!(ended.is_none(), "{ended:?}");
        Ok(())
    }
}
