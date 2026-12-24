//! decanter's side of third-party mods (`decanter_mods`): which folder a game's mods are in, and
//! the play tree a launch starts the game from.

use std::path::{Path, PathBuf};

use decanter_core::{InstalledGame, Storefront};
use decanter_mods::{GameMods, Prepared, Store};
use rust_i18n::t;

/// Where pressure-vessel shares the host's files with the game by default, per Valve's
/// [Steam Linux Runtime known issues](https://github.com/ValveSoftware/steam-runtime/blob/master/doc/steamlinuxruntime-known-issues.md).
const SHARED_BY_DEFAULT: [&str; 6] = ["/home", "/media", "/mnt", "/run/media", "/opt", "/srv"];
const SHARE_VARIABLE: &str = "PRESSURE_VESSEL_FILESYSTEMS_RW";

/// The mods folder of an installed GOG, Amazon Games or Epic Games game, all of which install
/// under `common/<InstallDir>` with a manifest of their own, or of a Steam entry Steam has
/// installed. External games get mods later (design, open question 6), so they have none.
pub fn for_game(game: &InstalledGame) -> Option<GameMods> {
    let store = match game.storefront {
        Storefront::Gog => Store::Gog,
        Storefront::AmazonGames => Store::Amazon,
        Storefront::EpicGames => Store::Epic,
        Storefront::Steam => return for_steam(game),
        _ => return None,
    };
    let library = match crate::core::library_for_account(&game.account_id) {
        Ok(library) => library,
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "no library, no mods folder");
            return None;
        }
    };
    let install = library.install_dir(&game.install_dir)?;
    GameMods::new(&install, store, &game.game_id)
        .inspect_err(|err| tracing::warn!(game_id = %game.game_id, %err, "no mods folder for the game"))
        .ok()
}

/// A Steam entry's mods, kept in the decanter library root that files the entry since the Steam
/// library is Steam's, and copied into the folder Steam installed the game in (decision #1725);
/// `None` while Steam has it uninstalled or its disk is unplugged.
fn for_steam(game: &InstalledGame) -> Option<GameMods> {
    let install = crate::external::steam::entries::install_folder(game)?;
    let library = match crate::core::library_for_profile(&game.account_id) {
        Ok(library) => library,
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "no library, no mods folder for the steam game");
            return None;
        }
    };
    let root = library
        .root_of(&game.account_id, &game.game_id)
        .unwrap_or_else(|| library.root().to_path_buf());
    GameMods::steam(&install, &root, &game.game_id)
        .inspect_err(|err| tracing::warn!(game_id = %game.game_id, %err, "no mods folder for the steam game"))
        .ok()
}

/// The DLL overrides the account's enabled mods give Wine, as `dll=mode (mod)` for Compatibilidad,
/// which shows everything that changes how Wine loads the game; `None` when there are none. With
/// the game's mods switched off it says they are not applied, since the launch leaves them out.
pub async fn override_summary(account_id: &str, game: &InstalledGame) -> Option<String> {
    let mods = for_game(game)?;
    let account = account_id.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        let names = mods.list()?;
        let overrides = mods.dll_overrides(&account)?;
        let lines = overrides
            .iter()
            .map(|wanted| {
                let name = names
                    .iter()
                    .find(|manifest| manifest.id == wanted.from)
                    .map_or_else(|| wanted.from.to_string(), |manifest| manifest.name.clone());
                format!("{}={} ({name})", wanted.dll, wanted.mode)
            })
            .collect::<Vec<_>>();
        Ok::<_, decanter_mods::Error>((lines, mods.is_active(&account)?))
    })
    .await;
    match read {
        Ok(Ok((lines, _))) if lines.is_empty() => None,
        Ok(Ok((lines, true))) => Some(lines.join(", ")),
        Ok(Ok((lines, false))) => Some(t!("mods.toggles.compat_off", overrides = lines.join(", ")).into_owned()),
        Ok(Err(err)) => {
            tracing::warn!(game_id = %game.game_id, %err, "the mods' dll overrides could not be read");
            None
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "reading the mods' dll overrides stopped");
            None
        }
    }
}

/// Whether the account switched the game's mods off, for the Mods tab's label; a set file that
/// can't be read counts as on, since the Mods tab then says why.
pub fn is_switched_off(game: &InstalledGame) -> bool {
    for_game(game).is_some_and(|mods| {
        mods.is_active(&game.account_id)
            .inspect_err(|err| tracing::warn!(game_id = %game.game_id, %err, "the mods switch could not be read"))
            .is_ok_and(|active| !active)
    })
}

/// How many of the account's enabled mods an update of the game changed a file under, which are
/// left out of the play tree until the Mods tab keeps or disables them; checked right after the
/// update so the Updates tab can say so once.
pub async fn check_after_update(account_id: &str, game: &InstalledGame) -> usize {
    let Some(mods) = for_game(game) else {
        return 0;
    };
    let account = account_id.to_owned();
    let build_id = game.build_id.clone();
    match tokio::task::spawn_blocking(move || mods.needing_attention(&account, &build_id)).await {
        Ok(Ok(attention)) => {
            if !attention.is_empty() {
                tracing::warn!(game_id = %game.game_id, mods = attention.len(), "the update changed game files that mods replace");
            }
            attention.len()
        }
        Ok(Err(err)) => {
            tracing::warn!(game_id = %game.game_id, %err, "mods not checked after the update");
            0
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "checking the mods after the update stopped");
            0
        }
    }
}

/// What uninstalling a game removes of its mods, for the confirmation (decision #1133: say what
/// goes and how big it is).
#[derive(Clone, Copy)]
pub struct UninstallMods {
    /// What the game wrote into this account's play tree, which goes with the prefix.
    pub play_bytes: u64,
    pub mods: usize,
    pub mods_bytes: u64,
    /// Only when no other account still has the game installed, since its set may use them.
    pub can_remove_mods: bool,
}

/// Whether an uninstall also deletes the game's mods: off unless ticked (design, open question 9).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OnUninstall {
    KeepMods,
    RemoveMods,
}

/// `None` when the game has no mods folder.
pub async fn uninstall_summary(account_id: &str, game: &InstalledGame) -> Option<UninstallMods> {
    let mods = for_game(game)?;
    if !mods.dir().exists() {
        return None;
    }
    // Without the library, taken as shared so that nothing another account may use is offered.
    let shared = crate::core::library_for_account(account_id).map_or(true, |library| {
        library.install_dir_is_shared(&game.install_dir, account_id, &game.game_id)
    });
    let account = account_id.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        let all = mods.list()?;
        let play_bytes = mods.play_size(&account)?;
        Ok::<_, decanter_mods::Error>(UninstallMods {
            play_bytes,
            mods: all.len(),
            mods_bytes: all.iter().map(decanter_mods::ModManifest::size).sum(),
            can_remove_mods: !shared,
        })
    })
    .await;
    match read {
        Ok(Ok(summary)) => Some(summary),
        Ok(Err(err)) => {
            tracing::warn!(game_id = %game.game_id, %err, "the game's mods could not be measured for the uninstall");
            None
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "measuring the game's mods stopped");
            None
        }
    }
}

/// After the game's own uninstall: its play tree for the account goes, and its mods when asked.
pub async fn after_uninstall(account_id: &str, mods: Option<GameMods>, choice: OnUninstall) -> Result<(), String> {
    let Some(mods) = mods else {
        return Ok(());
    };
    let account = account_id.to_owned();
    tokio::task::spawn_blocking(move || {
        mods.remove_play(&account)?;
        if choice == OnUninstall::RemoveMods {
            mods.remove_all()?;
        }
        Ok::<_, decanter_mods::Error>(())
    })
    .await
    .map_err(|err| format!("removing the game's mods stopped: {err}"))?
    .map_err(|err| format!("the game is uninstalled, but its mods could not be removed: {err}"))
}

/// A launch from a play tree instead of the install.
pub struct Play {
    install: PathBuf,
    prepared: Prepared,
}

/// Brings the account's play tree up to date; `None` when the game starts from its install as it
/// always did. Blocking work, run off the UI.
pub async fn prepare(account_id: &str, game: &InstalledGame) -> Result<Option<Play>, String> {
    let Some(mods) = for_game(game) else {
        return Ok(None);
    };
    let account = account_id.to_owned();
    let build_id = game.build_id.clone();
    let install = mods.install().to_path_buf();
    let prepared = tokio::task::spawn_blocking(move || mods.prepare(&account, &build_id))
        .await
        .map_err(|err| format!("the play tree's preparation stopped: {err}"))?
        .map_err(|err| format!("the game's mods could not be applied: {err}"))?;
    Ok(prepared.map(|prepared| Play { install, prepared }))
}

/// `path`, inside `install`, at the same place in the play tree at `root`.
fn rebased(install: &Path, root: &Path, path: &Path) -> Option<PathBuf> {
    path.strip_prefix(install).ok().map(|relative| root.join(relative))
}

fn with_saves_in(install: &Path, root: &Path, game: &InstalledGame) -> Option<InstalledGame> {
    let folder = game.cloud_save_path.as_deref()?;
    let moved = rebased(install, root, Path::new(folder))?;
    let mut view = game.clone();
    view.cloud_save_path = Some(moved.display().to_string());
    Some(view)
}

/// [`Play::saves_view`] for a sync asked for outside a launch: `None` when the game keeps its saves in
/// the folder it names, as one with no play tree does. The tree is brought up to date first, since a
/// save not linked in it yet would read as deleted, unless the game is running from it.
pub async fn saves_view(account_id: &str, game: &InstalledGame) -> Result<Option<InstalledGame>, String> {
    let Some(mods) = for_game(game) else {
        return Ok(None);
    };
    let (account, game) = (account_id.to_owned(), game.clone());
    tokio::task::spawn_blocking(move || {
        let claim = crate::running::claim(crate::running::Game::pc(&account, &game.game_id));
        let tree = if claim.is_ok() { Tree::Idle } else { Tree::InUse };
        saves_view_of(&mods, &account, &game, tree)
    })
    .await
    .map_err(|err| format!("the play tree's preparation stopped: {err}"))?
    .map_err(|err| format!("the game's mods could not be applied: {err}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tree {
    Idle,
    /// Its links may be open, so they stay as the launch left them.
    InUse,
}

fn saves_view_of(
    mods: &GameMods,
    account: &str,
    game: &InstalledGame,
    tree: Tree,
) -> decanter_mods::Result<Option<InstalledGame>> {
    let Some(root) = mods.play_root(account)? else {
        return Ok(None);
    };
    let view = with_saves_in(mods.install(), &root, game);
    if view.is_some() && tree == Tree::Idle {
        mods.prepare(account, &game.build_id)?;
    }
    Ok(view)
}

impl Play {
    /// `path` inside the install, at the same place in the play tree.
    pub fn rebase(&self, path: &Path) -> Option<PathBuf> {
        rebased(&self.install, &self.prepared.root, path)
    }

    pub fn facts(&self) -> [(&'static str, String); 5] {
        let names = self
            .prepared
            .mods
            .iter()
            .map(|(id, name)| format!("{name} ({id})"))
            .collect::<Vec<_>>()
            .join(", ");
        let left_out = self
            .prepared
            .left_out
            .iter()
            .map(|(id, name)| format!("{name} ({id}), an update changed a game file it replaces"))
            .collect::<Vec<_>>()
            .join(", ");
        let left_out = if left_out.is_empty() {
            "none".to_owned()
        } else {
            left_out
        };
        let overrides = self
            .prepared
            .dll_overrides
            .iter()
            .map(|wanted| format!("{}={}", wanted.dll, wanted.mode))
            .collect::<Vec<_>>()
            .join(";");
        [
            ("mods", if names.is_empty() { "none".to_owned() } else { names }),
            ("play_root", self.prepared.root.display().to_string()),
            (
                "mod_dll_overrides",
                if overrides.is_empty() {
                    "none".to_owned()
                } else {
                    overrides
                },
            ),
            ("mods_left_out", left_out),
            (
                "mods_active",
                if self.prepared.is_active {
                    "yes"
                } else {
                    "no, switched off in the Mods tab"
                }
                .to_owned(),
            ),
        ]
    }

    /// The enabled mods' DLL overrides as `Launch::dll_overrides` takes them, after the launch's own
    /// so that a mod's proxy wins.
    pub fn dll_overrides(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.prepared
            .dll_overrides
            .iter()
            .map(|wanted| (wanted.dll.clone(), wanted.mode.as_str().to_owned()))
    }

    /// `game` with its cloud save folder moved into the play tree when it was inside the install,
    /// since the game now writes its saves there; `None` when nothing moves.
    pub fn saves_view(&self, game: &InstalledGame) -> Option<InstalledGame> {
        with_saves_in(&self.install, &self.prepared.root, game)
    }

    /// Shares the library with pressure-vessel's container when it is outside the folders shared
    /// by default, since a link whose target the container can't see is a missing file to the game.
    pub fn share_env(&self) -> Option<(String, String)> {
        let root = self.install.parent().and_then(Path::parent)?;
        let home = dirs::home_dir();
        let shared = SHARED_BY_DEFAULT
            .iter()
            .map(Path::new)
            .chain(home.as_deref())
            .any(|base| root.starts_with(base));
        if shared {
            return None;
        }
        let root = root.display().to_string();
        let value = match std::env::var(SHARE_VARIABLE) {
            Ok(existing) if !existing.is_empty() => format!("{existing}:{root}"),
            Ok(_) | Err(_) => root,
        };
        Some((SHARE_VARIABLE.to_owned(), value))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn saves_are_synced_where_the_modded_game_keeps_them() -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-played-saves-{}", std::process::id()));
        let (install, added) = (base.join("common/Game"), base.join("added"));
        let saves = install.join("Saves");
        std::fs::create_dir_all(&saves)?;
        std::fs::create_dir_all(&added)?;
        std::fs::write(install.join("game.exe"), b"game")?;
        std::fs::write(saves.join("before.sav"), b"save")?;
        std::fs::write(added.join("mod.txt"), b"mod")?;
        let library = decanter_core::Library::new(&base);
        let manifest = library.manifest_path("1", Storefront::Gog, "2").ok_or("ids")?;
        std::fs::create_dir_all(manifest.parent().ok_or("parent")?)?;
        std::fs::write(
            &manifest,
            format!(
                r#""AppState" {{ "storefront" "STOREFRONT_GOG" "accountid" "1" "gameid" "2" "installdir" "Game"
                    "buildid" "A" "CloudSavePath" "{}" }}"#,
                saves.display()
            ),
        )?;
        let game = library.read_manifest("1", Storefront::Gog, "2").ok_or("manifest")?;
        let mods = GameMods::new(&install, Store::Gog, "2")?;
        let folder = |tree| {
            saves_view_of(&mods, "1", &game, tree)
                .map(|view| view.and_then(|view| view.cloud_save_path).map(PathBuf::from))
        };

        let unmodded = folder(Tree::Idle)?;
        mods.import_folder(&added, "1", true)?;
        let not_played_yet = folder(Tree::Idle)?;
        let played = mods.prepare("1", "A")?.ok_or("no play tree")?.root.join("Saves");
        std::fs::write(played.join("new.sav"), b"save")?;
        std::fs::write(saves.join("restored.sav"), b"save")?;
        let running = folder(Tree::InUse)?;
        let is_untouched = !played.join("restored.sav").exists();
        let idle = folder(Tree::Idle)?;
        let found = ["before.sav", "new.sav", "restored.sav"].map(|name| played.join(name).is_file());
        std::fs::remove_dir_all(&base)?;

        assert_eq!(unmodded, None);
        assert_eq!(not_played_yet, None);
        assert_eq!(running.as_ref(), Some(&played));
        assert!(is_untouched);
        assert_eq!(idle.as_ref(), Some(&played));
        assert_eq!(found, [true; 3]);
        Ok(())
    }
}
