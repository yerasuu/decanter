//! Downloads artwork and hands it, along with a launch spec, to
//! `decanter_core::steam` — the only networked half of exporting an
//! installed game as a real Steam shortcut. See that module for the
//! actual `shortcuts.vdf`/grid-artwork writing; this file only fetches
//! bytes and calls it.
//!
//! Best-effort throughout: a missing Steam install, an unresolvable local
//! user, or a failed image download each cost artwork or the export
//! itself, never the install/uninstall that triggered this — none of
//! this ever propagates as a reason for that to fail.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use decanter_core::{Db, InstalledGame, Storefront};

/// For one image as a whole, because the install that exports the game waits for it and a server
/// can trickle bytes forever.
const ARTWORK_TIMEOUT: Duration = Duration::from_secs(30);

/// Downloads whatever artwork URLs are `Some`, then writes or updates this
/// game's Steam shortcut to start `command` and persists the assigned appid.
/// `command` must start this game through decanter: Steam can't run a
/// Windows executable in its prefix by itself. A shortcut recorded under
/// another appid (the command or the name changed, and the appid hashes
/// both) is removed with its art.
///
/// # Errors
/// Fails if the appid can't be persisted to `db` after a successful
/// write — the shortcut itself would then exist with no recorded way to
/// find it again for removal.
pub async fn sync_steam_shortcut(
    db: &Db,
    account_id: &str,
    game: &InstalledGame,
    command: decanter_core::steam::Command,
    cover_url: Option<&str>,
    background_url: Option<&str>,
    icon_url: Option<&str>,
) -> anyhow::Result<()> {
    let Some(steam_root) = decanter_core::steam::steam_root() else {
        tracing::debug!(product_id = %game.game_id, "no Steam installation found, skipping Steam export");
        return Ok(());
    };
    let Some(user_id) = decanter_core::steam::local_user_id(&steam_root) else {
        tracing::warn!(
            product_id = %game.game_id,
            "Steam is installed but no local user could be resolved, skipping Steam export"
        );
        return Ok(());
    };
    if game.launch_executable.is_none() {
        tracing::debug!(product_id = %game.game_id, "no launch executable recorded, skipping Steam export");
        return Ok(());
    }
    let earlier = crate::achv_try!(
        db.steam_shortcut_appid(account_id, Storefront::Gog, &game.game_id)
            .context("reading steam shortcut appid")
    );

    let temp_dir = match decanter_core::temp::private_temp_dir("steam-artwork") {
        Ok(dir) => dir,
        Err(err) => {
            tracing::warn!(%err, "could not create a temp dir for artwork downloads, skipping Steam export");
            return Ok(());
        }
    };

    let icon = download_artwork(icon_url, &temp_dir, "icon").await;
    // `cover_url` is GOG's portrait crop (see `decanter_gog::library::enrich`)
    // — there is no separate landscape capsule or logo source, so only the
    // portrait grid slot is filled; the wide capsule slot is simply left
    // blank rather than stretching a portrait image into it.
    let portrait = download_artwork(cover_url, &temp_dir, "portrait").await;
    let hero = download_artwork(background_url, &temp_dir, "hero").await;

    let name = game.name.clone();
    let artwork = decanter_core::steam::Artwork {
        icon,
        capsule: None,
        portrait,
        hero,
        logo: None,
    };

    let appid = crate::achv_try!(
        crate::achv_try!(
            tokio::task::spawn_blocking(move || {
                let spec = decanter_core::steam::ShortcutSpec {
                    name: &name,
                    command: &command,
                };
                let appid = decanter_core::steam::sync(&steam_root, &user_id, &spec, &artwork)?;
                if let Some(earlier) = earlier.filter(|earlier| *earlier != appid) {
                    decanter_core::steam::remove(&steam_root, &user_id, earlier)?;
                }
                Ok::<_, std::io::Error>(appid)
            })
            .await
            .context("steam shortcut sync worker task panicked")
        )
        .context("writing steam shortcut")
    );

    if let Err(err) = tokio::fs::remove_dir_all(&temp_dir).await {
        tracing::debug!(path = %temp_dir.display(), %err, "could not clean up artwork temp dir");
    }

    crate::achv_try!(
        db.set_steam_shortcut_appid(account_id, Storefront::Gog, &game.game_id, appid)
            .context("persisting steam shortcut appid")
    );
    tracing::info!(account_id, product_id = %game.game_id, appid, "synced steam shortcut");
    Ok(())
}

/// Removes this game's Steam shortcut and grid artwork, if one was ever
/// recorded — a no-op otherwise (nothing to remove, or Steam/the appid
/// mapping no longer resolve, which is harmless: the row is simply left
/// behind rather than failing an uninstall over it).
///
/// # Errors
/// Fails if the recorded appid can't be read from `db`, or the shortcut
/// removal itself fails.
pub async fn remove_steam_shortcut(db: &Db, account_id: &str, product_id: &str) -> anyhow::Result<()> {
    let Some(appid) = crate::achv_try!(
        db.steam_shortcut_appid(account_id, Storefront::Gog, product_id)
            .context("reading steam shortcut appid")
    ) else {
        tracing::debug!(account_id, product_id, "no steam shortcut recorded, nothing to remove");
        return Ok(());
    };
    let Some(steam_root) = decanter_core::steam::steam_root() else {
        tracing::debug!(
            account_id,
            product_id,
            "no Steam installation found, leaving the appid record in place"
        );
        return Ok(());
    };
    let Some(user_id) = decanter_core::steam::local_user_id(&steam_root) else {
        tracing::debug!(
            account_id,
            product_id,
            "no local Steam user resolved, leaving the appid record in place"
        );
        return Ok(());
    };

    crate::achv_try!(
        crate::achv_try!(
            tokio::task::spawn_blocking(move || decanter_core::steam::remove(&steam_root, &user_id, appid))
                .await
                .context("steam shortcut removal worker task panicked")
        )
        .context("removing steam shortcut")
    );

    crate::achv_try!(
        db.remove_steam_shortcut_appid(account_id, Storefront::Gog, product_id)
            .context("clearing steam shortcut appid record")
    );
    tracing::info!(account_id, product_id, appid, "removed steam shortcut");
    Ok(())
}

/// Downloads `url` (if `Some`) into `{temp_dir}/{filename_stem}.<ext>`,
/// `<ext>` sniffed from the URL itself. `None` in (no URL) or any failure
/// along the way both come back as `None` — an artwork slot decanter
/// simply doesn't fill this time, not a reason to abort the sync.
async fn download_artwork(url: Option<&str>, temp_dir: &Path, filename_stem: &str) -> Option<PathBuf> {
    let Some(url) = url else {
        return None;
    };
    let bytes = match tokio::time::timeout(ARTWORK_TIMEOUT, decanter_runtime::artwork::download(url)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err)) => {
            tracing::debug!(url, %err, "artwork download failed");
            return None;
        }
        Err(_) => {
            tracing::debug!(url, "artwork download took too long");
            return None;
        }
    };

    let path = temp_dir.join(format!("{filename_stem}.{}", extension_from_url(url)));
    match tokio::fs::write(&path, &bytes).await {
        Ok(()) => Some(path),
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "failed to write downloaded artwork to a temp file");
            None
        }
    }
}

/// GOG serves mostly `.jpg`, occasionally `.png` (see
/// `library::enrich::image_url`'s own extension check) — sniffed from the
/// URL rather than the response, since GOG's CDN doesn't reliably set
/// `Content-Type` for these.
fn extension_from_url(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".png") {
        "png"
    } else if path.ends_with(".jpeg") {
        "jpeg"
    } else {
        "jpg"
    }
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn artwork_on_this_machine_is_never_requested() -> anyhow::Result<()> {
        let dir = decanter_core::temp::private_temp_dir("steam-export-test")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let server = std::thread::spawn(move || -> std::io::Result<bool> {
            listener.set_nonblocking(true)?;
            for _ in 0..100 {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let _ = stream.read(&mut [0; 1024])?;
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nart")?;
                        return Ok(true);
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(false)
        });
        let mut written = Vec::new();
        for link in [
            format!("http://127.0.0.1:{port}/a.png"),
            format!("https://localhost:{port}/a.png"),
            format!("https://[::ffff:127.0.0.1]:{port}/a.png"),
            "file:///etc/hostname".to_owned(),
            "not a link".to_owned(),
        ] {
            written.extend(download_artwork(Some(&link), &dir, "icon").await);
        }
        let was_reached = server.join().map_err(|_| anyhow::anyhow!("the server panicked"))??;
        let left = std::fs::read_dir(&dir)?.count();
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(written, Vec::<PathBuf>::new());
        assert_eq!(left, 0);
        assert!(!was_reached);
        Ok(())
    }
}
