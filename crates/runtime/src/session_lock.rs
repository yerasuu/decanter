//! Who may read, renew and store an account's store session: one caller at a time, across every
//! decanter process of this user.
//!
//! GOG rotates the refresh token on use and Epic may: whichever of two concurrent renewals of the
//! *same* session comes second spends an already-spent refresh token, which the store then reports
//! as revoked — not a real logout, just two callers racing (the library's own fetch and the
//! settings screen's session check after a login, or the window and a game started from Steam).
//! Unrelated accounts still run concurrently.

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use decanter_core::{platform, private};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::Instant;

const RETRY_EVERY: Duration = Duration::from_millis(50);
/// Longer than a renewal's 30 s request timeout with its keyring round trips, so only a stuck
/// process outlasts it.
const GIVE_UP_AFTER: Duration = Duration::from_secs(45);

/// Held from reading the stored session until its renewal is stored.
#[must_use]
pub struct SessionGuard {
    // Dropped before `_caller`, so that this process's next caller finds the file free.
    _process: Option<File>,
    _caller: OwnedMutexGuard<()>,
}

/// Waits for the session of `account_id` at `store` (`gog`, `epic`, `amazon`) to be free.
#[inline]
pub async fn hold(store: &'static str, account_id: &str) -> SessionGuard {
    let caller = in_process(store, account_id).lock_owned().await;
    // The id names a file, and one that could leave the folder names no keyring entry either.
    let is_file_name = account_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
    let process = match platform::lock_dir() {
        Some(dir) if is_file_name => across_processes(&dir, store, account_id).await,
        _ => None,
    };
    SessionGuard {
        _process: process,
        _caller: caller,
    }
}

type Locks = HashMap<(&'static str, String), Arc<AsyncMutex<()>>>;

/// One lock per account, handed out from a registry guarded by a plain `Mutex` (held only long
/// enough to look up or insert the entry, never across an `.await`).
fn in_process(store: &'static str, account_id: &str) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<Locks>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        locks
            .entry((store, account_id.to_owned()))
            .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
    )
}

/// `None` when the lock can't be had, which leaves the session guarded within this process only:
/// a lost race is a login to repeat, while refusing would keep the account from being used at all.
/// The system drops the lock with the process that holds it.
async fn across_processes(dir: &Path, store: &str, account_id: &str) -> Option<File> {
    let path = dir.join(format!("decanter-{store}-{account_id}.lock"));
    let file = private::file_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .inspect_err(|err| tracing::warn!(path = %path.display(), %err, "cannot open a store session's lock"))
        .ok()?;
    let deadline = Instant::now() + GIVE_UP_AFTER;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => tokio::time::sleep(RETRY_EVERY).await,
            Err(TryLockError::WouldBlock) => {
                tracing::warn!(
                    store,
                    account_id,
                    "another decanter process keeps a store session's lock, going on without it"
                );
                return None;
            }
            Err(TryLockError::Error(err)) => {
                tracing::warn!(path = %path.display(), %err, "cannot take a store session's lock");
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GOG's side of a renewal: only the newest refresh token is accepted, once.
    async fn renew(newest: &AsyncMutex<u32>, spent: u32) -> Option<u32> {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut newest = newest.lock().await;
        (*newest == spent).then(|| {
            *newest += 1;
            *newest
        })
    }

    /// What a store's renewal does, in a process of its own: a second open
    /// of the lock file conflicts with the first as another process's does.
    async fn process(dir: &Path, gog: &AsyncMutex<u32>, keyring: &AsyncMutex<u32>) -> Option<u32> {
        let _guard = across_processes(dir, "gog", "1").await;
        let stored = *keyring.lock().await;
        let renewed = renew(gog, stored).await?;
        *keyring.lock().await = renewed;
        Some(renewed)
    }

    #[tokio::test]
    async fn two_processes_renewing_at_once_are_both_accepted() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!("decanter-session-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let (gog, keyring) = (AsyncMutex::new(0), AsyncMutex::new(0));
        let (first, second) = tokio::join!(process(&dir, &gog, &keyring), process(&dir, &gog, &keyring));
        std::fs::remove_dir_all(&dir)?;
        assert!(
            first.is_some() && second.is_some(),
            "a renewal was refused: {first:?} {second:?}"
        );
        assert_eq!(*keyring.lock().await, 2);
        Ok(())
    }
}
