//! Deploying decanter's own achievement-tracking proxy DLL
//! (`decanter-hook`, built as `Galaxy64.dll` -- see that crate's own doc
//! for why it exists at all) into an installed game, and reading back
//! what it recorded after a session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use decanter_core::capabilities::Feature;
use decanter_core::platform;
use decanter_core::{Db, HookDiagnostic, Storefront};
use decanter_core::{Library, bootstrap};
use tokio::io::AsyncReadExt as _;

/// A session's log is a few lines; the cap only stops a runaway one from being read whole.
const MAX_LOG_BYTES: u64 = 4 << 20;

/// The proxy DLL, cross-compiled from `crates/hook` by this crate's own
/// `build.rs`. Embedded rather than fetched: it's decanter's own small
/// artifact, version-locked to this exact build, not a third-party tool
/// worth keeping independently up to date the way `decanter-runtime`
/// fetches `umu-run`.
///
/// Built where games run (`cfg(galaxy_hook)`, set by `build.rs`): Linux,
/// under Proton, and `x86_64` Windows, natively. Elsewhere installs leave a
/// game's own `Galaxy64.dll` in place.
#[cfg(galaxy_hook)]
static GALAXY64_DLL: Option<&[u8]> = Some(include_bytes!(env!("GALAXY64_DLL_PATH")));
#[cfg(not(galaxy_hook))]
static GALAXY64_DLL: Option<&[u8]> = None;

/// What `decanter-hook` renames the real DLL to before dropping its own
/// proxy in as `Galaxy64.dll`. Duplicated as a literal, kept in sync by
/// hand with that crate's own `REAL_DLL` constant: it builds a Windows
/// cdylib, not a Rust library, so nothing here can depend on it.
/// `install::verify` reuses this same constant, rather than a second
/// copy, for the one other place in this crate that has to know it.
pub(crate) const REAL_DLL_BACKUP: &str = "Galaxy64.orig.dll";

/// Finds `Galaxy64.dll` among `relative_paths` (an install's own file
/// list -- the same one [`super::install::program`]'s launch-executable
/// search reads) and swaps decanter's achievement-tracking proxy in for
/// it, if it isn't already there.
///
/// Best-effort about there being nothing to do: most GOG games ship no
/// Galaxy integration at all, and this runs after every install
/// regardless of that.
///
/// # Errors
/// Fails if a `Galaxy64.dll` was found but renaming or writing over it
/// failed. Unlike "no Galaxy64.dll at all", that's worth surfacing: a
/// half-completed swap (the real DLL renamed aside, the proxy never
/// written) would leave the game unable to start at all.
pub async fn deploy(install_root: &Path, relative_paths: &[String]) -> anyhow::Result<bool> {
    let Some(relative) = relative_paths.iter().find(|path| {
        Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("Galaxy64.dll"))
    }) else {
        return Ok(false);
    };
    let real_dll = install_root.join(relative);
    let (Some(proxy), true) = (GALAXY64_DLL, platform::support(Feature::GalaxyHook).is_offered()) else {
        tracing::info!(path = %real_dll.display(), "no achievement hook on this system, not deploying it");
        return Ok(false);
    };
    swap_in(&real_dll, proxy).await?;
    Ok(true)
}

/// The proxy loads the real DLL by this name and Galaxy's own never mentions it, so it tells any
/// version of decanter's proxy from a DLL an update or a repair brought.
fn is_proxy(dll: &[u8]) -> bool {
    dll.windows(REAL_DLL_BACKUP.len())
        .any(|window| window == REAL_DLL_BACKUP.as_bytes())
}

async fn swap_in(real_dll: &Path, proxy: &[u8]) -> anyhow::Result<()> {
    let backup = real_dll.with_file_name(REAL_DLL_BACKUP);
    if backup.is_file() {
        let current = tokio::fs::read(real_dll)
            .await
            .with_context(|| format!("reading {}", real_dll.display()))?;
        if current == proxy {
            return Ok(());
        }
        if is_proxy(&current) {
            tokio::fs::write(real_dll, proxy)
                .await
                .context("updating decanter's achievement-hook proxy")?;
            return Ok(());
        }
    }
    tokio::fs::rename(real_dll, &backup)
        .await
        .with_context(|| format!("renaming the real {} aside", real_dll.display()))?;
    if let Err(err) = tokio::fs::write(real_dll, proxy).await {
        // Best-effort recovery: put the real DLL back rather than leave
        // the game with neither the original nor the proxy in place.
        let _ = tokio::fs::rename(&backup, real_dll).await;
        return Err(err).context("writing decanter's achievement-hook proxy");
    }
    tracing::info!(path = %real_dll.display(), "deployed the achievement hook");
    Ok(())
}

/// Where decanter tells a running game's hook to write its own log --
/// see `decanter_hook::log`'s own doc for the line format. Beside the
/// prefix rather than the install directory: the install directory is
/// shared across every account that owns the game (see
/// `decanter_core::Library`'s own doc), but the prefix, and so this log,
/// already isn't.
#[must_use]
pub fn achievement_log_in_prefix(prefix: &decanter_runtime::Prefix) -> PathBuf {
    prefix.path().join("decanter-hook.jsonl")
}

/// Where decanter tells a running game's hook to write its own log when
/// the game runs as itself, on Windows.
///
/// There is no prefix then, so it goes in decanter's folder in the
/// library, one file per account and game since the install directory is
/// shared across accounts. `None` for ids that can't be part of a file name.
#[must_use]
#[inline]
pub fn achievement_log_path(library: &Library, account_id: &str, product_id: &str) -> Option<PathBuf> {
    let is_plain_id = |id: &str| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric());
    if !is_plain_id(account_id) || !is_plain_id(product_id) {
        tracing::warn!(
            account_id,
            product_id,
            "ids unusable in a file name, no achievement hook log"
        );
        return None;
    }
    Some(bootstrap::library_data_dir(library.root()).join(format!("decanter-hook-{account_id}-{product_id}.jsonl")))
}

/// Applies whatever `path` accumulated during one session: every unlock
/// goes into `db`'s local achievement cache (see
/// [`decanter_core::Db::mark_local_unlock`] for why that's the only way
/// this game's own unlock ever gets recorded anywhere, under Wine), and
/// every hook-installation failure goes into `db`'s own diagnostics
/// table for later review.
///
/// Only the unlocks that couldn't be applied stay in the file, once each,
/// so that the next pass retries them: an achievement not cached yet, or
/// the database refusing the write. Everything else goes, since leaving it
/// would re-record every past diagnostic once per session, forever.
///
/// Returns how many unlocks were actually applied. Best-effort about the
/// file itself: no log at all just means nothing was hooked, or nothing
/// ran, and the same missing file also means "no diagnostics either".
pub async fn process_log(db: &Db, account_id: &str, product_id: &str, path: &Path) -> usize {
    let Ok(file) = tokio::fs::File::open(path).await else {
        return 0;
    };
    let mut bytes = Vec::new();
    if let Err(err) = file.take(MAX_LOG_BYTES.saturating_add(1)).read_to_end(&mut bytes).await {
        tracing::warn!(account_id, product_id, path = %path.display(), %err, "couldn't read decanter-hook's log");
        return 0;
    }
    if u64::try_from(bytes.len()).is_ok_and(|length| length > MAX_LOG_BYTES) {
        tracing::warn!(account_id, product_id, path = %path.display(), "decanter-hook's log is oversized, its tail is dropped");
        bytes.pop();
    }
    let contents = String::from_utf8_lossy(&bytes);

    let mut applied = 0;
    let mut pending = BTreeMap::new();
    for line in contents.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            tracing::debug!(
                account_id,
                product_id,
                line,
                "unreadable line in decanter-hook's log, skipping"
            );
            continue;
        };
        match entry.get("kind").and_then(serde_json::Value::as_str) {
            Some("unlock") => match apply_unlock(db, account_id, product_id, &entry) {
                Unlock::Applied => applied += 1,
                Unlock::Pending(achievement_key) => {
                    pending.entry(achievement_key).or_insert(line);
                }
                Unlock::Settled => {}
            },
            Some("hook_diagnostic") => record_diagnostic(db, account_id, product_id, &entry),
            // "trace" and anything else this version doesn't know about
            // yet: decanter-hook's own breadcrumb trail, not decanter's
            // concern.
            _ => {}
        }
    }

    if let Err(err) = keep_lines(path, pending.values().copied()).await {
        tracing::warn!(account_id, product_id, path = %path.display(), %err, "couldn't rewrite decanter-hook's log after reading it");
    }
    applied
}

/// Replaces the log with `lines` alone, or removes it when there are none.
async fn keep_lines<'line>(path: &Path, lines: impl Iterator<Item = &'line str>) -> std::io::Result<()> {
    let kept: String = lines.flat_map(|line| [line, "\n"]).collect();
    if kept.is_empty() {
        return tokio::fs::remove_file(path).await;
    }
    let partial = path.with_extension("part");
    tokio::fs::write(&partial, kept).await?;
    tokio::fs::rename(&partial, path).await
}

enum Unlock {
    Applied,
    /// Nothing left to do: already unlocked, or a line that names no unlock.
    Settled,
    /// To be tried again, keyed by the achievement so that it is kept once.
    Pending(String),
}

fn apply_unlock(db: &Db, account_id: &str, product_id: &str, entry: &serde_json::Value) -> Unlock {
    let (Some(achievement_key), Some(at)) = (
        entry.get("achievement").and_then(serde_json::Value::as_str),
        entry.get("at").and_then(serde_json::Value::as_i64),
    ) else {
        return Unlock::Settled;
    };
    let unlocked_at = format_unlocked_at(at);
    let marked = db
        .mark_local_unlock(account_id, Storefront::Gog, product_id, achievement_key, &unlocked_at)
        .and_then(|is_marked| {
            if is_marked {
                return Ok(Unlock::Applied);
            }
            let cached = db.list_achievements(account_id, Storefront::Gog, product_id)?;
            Ok(if cached.iter().any(|known| known.achievement_key == achievement_key) {
                Unlock::Settled
            } else {
                Unlock::Pending(achievement_key.to_owned())
            })
        });
    match marked {
        Ok(unlock) => {
            match unlock {
                Unlock::Applied => tracing::info!(
                    account_id,
                    product_id,
                    achievement_key,
                    "applied a hook-reported achievement unlock"
                ),
                Unlock::Pending(_) => tracing::debug!(
                    account_id,
                    product_id,
                    achievement_key,
                    "hook reported an unlock for an achievement not yet cached"
                ),
                Unlock::Settled => {}
            }
            unlock
        }
        Err(err) => {
            tracing::warn!(account_id, product_id, achievement_key, %err, "failed to apply a hook-reported unlock");
            Unlock::Pending(achievement_key.to_owned())
        }
    }
}

fn record_diagnostic(db: &Db, account_id: &str, product_id: &str, entry: &serde_json::Value) {
    let (Some(stage), Some(detail), Some(at)) = (
        entry.get("stage").and_then(serde_json::Value::as_str),
        entry.get("detail").and_then(serde_json::Value::as_str),
        entry.get("at").and_then(serde_json::Value::as_i64),
    ) else {
        return;
    };
    let diagnostic = HookDiagnostic {
        recorded_at: at,
        stage: stage.to_string(),
        detail: detail.to_string(),
    };
    if let Err(err) = db.record_hook_diagnostic(account_id, Storefront::Gog, product_id, &diagnostic) {
        tracing::warn!(account_id, product_id, %err, "failed to record a hook diagnostic");
    }
}

/// RFC 3339, the nearest standard shape to GOG's own `unlocked_at`
/// (`+0000` offsets); the UI parses both (see
/// `app/src/views/library/data.rs`).
fn format_unlocked_at(unix_seconds: i64) -> String {
    jiff::Timestamp::from_second(unix_seconds)
        .unwrap_or_default()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

#[cfg(test)]
mod tests {
    use decanter_core::CachedAchievement;

    use super::*;

    #[tokio::test]
    async fn an_update_gets_the_hook_back() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("decanter-hook-swap-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let (dll, backup) = (dir.join("Galaxy64.dll"), dir.join(REAL_DLL_BACKUP));
        let proxy = b"proxy forwarding to Galaxy64.orig.dll";
        let newer = b"newer proxy forwarding to Galaxy64.orig.dll";

        std::fs::write(&dll, b"sdk v1")?;
        swap_in(&dll, proxy).await?;
        std::fs::write(&dll, b"sdk v2")?;
        swap_in(&dll, proxy).await?;
        let after_update = (std::fs::read(&dll)?, std::fs::read(&backup)?);
        swap_in(&dll, newer).await?;
        let after_new_proxy = (std::fs::read(&dll)?, std::fs::read(&backup)?);
        std::fs::remove_dir_all(&dir)?;

        assert_eq!(after_update, (proxy.to_vec(), b"sdk v2".to_vec()));
        assert_eq!(after_new_proxy, (newer.to_vec(), b"sdk v2".to_vec()));
        Ok(())
    }

    #[test]
    fn the_built_proxy_is_recognised() {
        assert!(GALAXY64_DLL.is_none_or(is_proxy));
    }

    #[tokio::test]
    async fn an_unlock_not_yet_cached_is_applied_by_a_later_pass() -> anyhow::Result<()> {
        let base = std::env::temp_dir().join(format!("decanter-hook-log-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let log = base.join("decanter-hook.jsonl");
        let line = r#"{"kind":"unlock","at":1,"achievement":"first"}"#;
        std::fs::write(
            &log,
            format!("{{\"kind\":\"trace\",\"at\":1,\"note\":\"x\"}}\n{line}\n{line}\n"),
        )?;
        let mut db = Db::open(base.join("db.sqlite"))?;

        assert_eq!(process_log(&db, "1", "2", &log).await, 0);
        assert_eq!(std::fs::read_to_string(&log)?, format!("{line}\n"));

        let cached = CachedAchievement {
            achievement_key: "first".to_owned(),
            name: "First".to_owned(),
            description: None,
            icon_unlocked_url: None,
            icon_locked_url: None,
            unlocked: false,
            unlocked_at: None,
            achievement_id: None,
            visible_while_locked: None,
            rarity: None,
            rarity_level_description: None,
            rarity_level_slug: None,
            mode: None,
        };
        db.upsert_achievements("1", Storefront::Gog, "2", &[cached])?;
        assert_eq!(process_log(&db, "1", "2", &log).await, 1);
        assert!(!log.exists());
        std::fs::remove_dir_all(&base)?;
        Ok(())
    }
}
