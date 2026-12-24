//! Headless install/cancel — the same `decanter-gog` functions the GUI's
//! install button and cancel action call, run here directly so their real
//! behavior (and any errors) can be observed independent of the GUI.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Context;

/// How often a download waiting for another decanter process says it still is.
const WAITING_NOTICE: Duration = Duration::from_secs(15);

pub struct Target<'args> {
    pub account_id: &'args str,
    pub product_id: &'args str,
    pub title: &'args str,
    pub branch: Option<&'args str>,
    pub build_id: Option<&'args str>,
    pub language: Option<&'args str>,
}

/// One download runs at a time across decanter processes (#1320): with the
/// app downloading, this waits for its turn, saying so, or with `no_wait`
/// exits at once.
pub async fn install(target: Target<'_>, no_wait: bool) -> anyhow::Result<()> {
    let Target {
        account_id,
        product_id,
        title,
        branch,
        build_id,
        language,
    } = target;
    tracing::info!(
        account_id,
        product_id,
        title,
        branch,
        build_id,
        language,
        "install started"
    );
    let library = crate::achv_try!(
        crate::core::library_for_account(account_id).map_err(|err| anyhow::anyhow!("resolving library: {err}"))
    );
    let library = match crate::core::default_install_folder_for_account(account_id) {
        Some(root) => library.targeting(&root),
        None => library,
    };
    let is_installed = library
        .read_manifest(account_id, decanter_core::Storefront::Gog, product_id)
        .is_some();
    let languages = match language {
        Some(tag) => Some(vec![decanter_gog::language::canonical(tag)]),
        None if is_installed => None,
        None => Some(crate::core::gog_languages(account_id, product_id)),
    };
    if decanter_gog::download_slot_busy(&library) {
        if no_wait {
            anyhow::bail!(
                "another Decanter process is downloading into this library; run this again once it finishes, \
                 or without --no-wait to wait for its turn"
            );
        }
        tracing::info!(
            account_id,
            product_id,
            "another Decanter process is downloading, waiting for its turn"
        );
    }
    let events = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&events);
    let install = decanter_gog::install(
        &library,
        account_id,
        product_id,
        None,
        title,
        branch,
        build_id,
        languages.as_deref(),
        move |progress| {
            let seen = counted.fetch_add(1, Ordering::Relaxed) + 1;
            if seen % 200 == 1 {
                tracing::info!(
                    file = %progress.current_file,
                    downloaded = progress.bytes_downloaded,
                    total = ?progress.total_bytes,
                    rate = progress.bytes_per_second,
                    events = seen,
                    "progress"
                );
            }
        },
    );
    tokio::pin!(install);
    let mut notice = tokio::time::interval(WAITING_NOTICE);
    notice.tick().await;
    let result = loop {
        tokio::select! {
            result = &mut install => break result.context("installing"),
            _ = notice.tick() => {
                if events.load(Ordering::Relaxed) == 0 && decanter_gog::download_slot_busy(&library) {
                    tracing::info!(account_id, product_id, "still waiting for another Decanter process's download to finish");
                }
            }
        }
    };
    match &result {
        Ok(()) => {
            tracing::info!(account_id, product_id, "install finished");
            sync_steam_shortcut_after_install(&library, account_id, product_id).await;
            crate::achv_try!(update_dlcs(&library, account_id, product_id).await);
        }
        Err(err) => tracing::error!(account_id, product_id, %err, "install failed"),
    }
    result
}

/// The installed DLC of a game that changed build, brought to that build; the first to fail ends it.
async fn update_dlcs(library: &decanter_core::Library, account_id: &str, product_id: &str) -> anyhow::Result<()> {
    let Some(game) = library.read_manifest(account_id, decanter_core::Storefront::Gog, product_id) else {
        return Ok(());
    };
    for (dlc_id, title) in decanter_gog::outdated_dlcs(&game) {
        tracing::info!(account_id, product_id, dlc_id, title, "dlc update started");
        crate::achv_try!(
            decanter_gog::install(
                library,
                account_id,
                &dlc_id,
                Some(product_id),
                &title,
                None,
                None,
                None,
                |_| {}
            )
            .await
            .inspect_err(|err| tracing::error!(account_id, product_id, dlc_id, %err, "dlc update failed"))
            .with_context(|| format!("updating the DLC {title}"))
        );
    }
    Ok(())
}

/// Best-effort, same rule as the GUI install path's own hook in
/// `ui/src/views/library/install.rs`: never fails this CLI command over
/// it, just logs and moves on.
async fn sync_steam_shortcut_after_install(library: &decanter_core::Library, account_id: &str, product_id: &str) {
    let Ok(db) = crate::core::db() else {
        return;
    };
    let Some(game) = library.read_manifest(account_id, decanter_core::Storefront::Gog, product_id) else {
        return;
    };
    let Some(command) = crate::launcher::Launcher::gog(account_id, product_id).and_then(|launcher| launcher.steam())
    else {
        return;
    };
    // No cached catalog data on this headless path — an extra fetch, but
    // this command's own doc comment already calls it a diagnostic one.
    let catalog_game = decanter_gog::find_game(library, account_id, product_id).await.ok();
    let (cover_url, background_url, icon_url) = catalog_game
        .map(|game| (game.cover_url, game.background_url, game.icon_url))
        .unwrap_or_default();

    if let Err(err) = decanter_gog::sync_steam_shortcut(
        &db,
        account_id,
        &game,
        command,
        cover_url.as_deref(),
        background_url.as_deref(),
        icon_url.as_deref(),
    )
    .await
    {
        tracing::warn!(account_id, product_id, %err, "failed to export steam shortcut");
    }
}

/// Clears out a download a client that died mid-transfer left behind, in every folder of the
/// account's library. Says whether there was one.
///
/// # Errors
/// When a living decanter process runs that download, which only that process can cancel, or what
/// it had fetched can't be deleted.
pub async fn cancel(account_id: &str, product_id: &str) -> anyhow::Result<bool> {
    tracing::info!(account_id, product_id, "cancelling install");
    let library = crate::achv_try!(
        crate::core::library_for_account(account_id).map_err(|err| anyhow::anyhow!("resolving library: {err}"))
    );
    discard_orphan(&library, account_id, product_id).await
}

async fn discard_orphan(library: &decanter_core::Library, account_id: &str, product_id: &str) -> anyhow::Result<bool> {
    decanter_gog::discard(library, account_id, product_id)
        .await
        .inspect_err(|err| tracing::error!(account_id, product_id, %err, "install not cancelled"))
        .context("nothing was cancelled; if the app is downloading it, cancel it there")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_deletes_an_orphan_and_spares_a_live_download() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("decanter-cancel-{}", std::process::id()));
        let library = decanter_core::Library::new(&root);
        let staging = root.join("downloading").join("account").join("1207658924");
        let fill = || std::fs::create_dir_all(&staging).and_then(|()| std::fs::write(staging.join("part"), "bytes"));

        fill()?;
        let orphan = discard_orphan(&library, "account", "1207658924").await;
        let is_deleted = !staging.exists();
        let nothing = discard_orphan(&library, "account", "1207658924").await;

        fill()?;
        // Held last: a child another test forks keeps the lock for a moment after it is dropped here.
        let held = decanter_runtime::journal::lock(&staging)?;
        let while_held = discard_orphan(&library, "account", "1207658924").await;
        let is_spared = staging.join("part").is_file();
        drop(held);
        std::fs::remove_dir_all(&root)?;

        assert!(orphan? && is_deleted);
        assert!(!nothing?);
        assert!(while_held.is_err() && is_spared);
        Ok(())
    }
}
