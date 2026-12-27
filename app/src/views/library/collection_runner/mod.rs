//! The Proton a collection gives its games: which games inherit it, and the dialog that sets it.
//!
//! What is stored, and when a stored choice stops holding, is `decanter_core`'s
//! ([`decanter_core::Db::runner_collection`]). This adds what only the app knows, whether a
//! dynamic collection's filter lets a game in right now.

mod dialog;

use std::collections::HashSet;

use decanter_core::{Collection, Db, GameCopy, Storefront};
use decanter_gog::LibraryEntry;

pub(super) use dialog::{Dialog, modal};

use super::data::{self, Collections, LibraryStats};
use super::filters::SavedFilter;
use crate::core::StoreError;
use crate::i18n::Text;

/// The library a dynamic collection's filter is evaluated against, read from disk so that the
/// window and `decanter launch` answer the same.
struct Shown {
    entries: Vec<LibraryEntry>,
    favorites: HashSet<String>,
    stats: LibraryStats,
    collections: Collections,
}

impl Shown {
    fn load(profile_id: &str) -> Self {
        Self {
            entries: crate::state::gog_library::cached_library(profile_id),
            favorites: data::favorite_ids_in_profile(profile_id),
            stats: data::library_stats(profile_id),
            collections: data::load_collections(profile_id),
        }
    }

    /// Nothing for a filter that no longer parses, as on its shelf.
    fn matching(&self, filter: &str) -> impl Iterator<Item = &LibraryEntry> {
        let saved = SavedFilter::decode(filter);
        self.entries.iter().filter(move |entry| {
            saved.as_ref().is_some_and(|saved| {
                saved.accepts(entry, &self.favorites, &self.stats, &self.collections, &HashSet::new())
            })
        })
    }

    fn lets_in(&self, filter: &str, game: GameCopy<'_>) -> bool {
        self.matching(filter).any(|entry| {
            entry.game.id == game.product_id
                && entry.game.storefront == game.storefront
                && entry.is_owned_by(game.account_id)
        })
    }
}

/// The collection `game` inherits its Proton from, while that choice holds. Anything that can't be
/// read counts as none, so the game still starts, on its own pin or the default.
pub(crate) fn inherited(game: GameCopy<'_>) -> Option<Collection> {
    let collection = crate::core::db()
        .ok()?
        .runner_collection(game)
        .inspect_err(|err| tracing::warn!(?game, %err, "failed to read the collection a game inherits its Proton from"))
        .ok()??;
    let holds = match &collection.filter {
        None => true,
        Some(filter) => profile_of(game).is_some_and(|profile_id| Shown::load(&profile_id).lets_in(filter, game)),
    };
    if !holds {
        tracing::debug!(?game, collection_id = %collection.id, "the dynamic collection no longer holds the game");
    }
    holds.then_some(collection)
}

/// The collections with a Proton that hold `game`, in display order.
pub(super) fn offered(game: GameCopy<'_>) -> Vec<Collection> {
    let Some(profile_id) = profile_of(game) else {
        return Vec::new();
    };
    read_offered(&profile_id, game)
        .inspect_err(|err| tracing::warn!(?game, %err, "failed to read the collections with a Proton"))
        .unwrap_or_default()
}

fn read_offered(profile_id: &str, game: GameCopy<'_>) -> Result<Vec<Collection>, StoreError> {
    let db = crate::core::db()?;
    let mut collections = db.list_collections(profile_id).map_err(StoreError::Query)?;
    let members = db
        .collection_members(profile_id, game.storefront)
        .map_err(StoreError::Query)?;
    let mut shown = None;
    collections.retain(|collection| {
        collection.proton.is_some()
            && match &collection.filter {
                None => members
                    .get(&collection.id)
                    .is_some_and(|ids| ids.contains(game.product_id)),
                Some(filter) => shown
                    .get_or_insert_with(|| Shown::load(profile_id))
                    .lets_in(filter, game),
            }
    });
    Ok(collections)
}

/// Makes `game` inherit the Proton of `collection_id`, or of no collection.
pub(super) fn inherit(game: GameCopy<'_>, collection_id: Option<&str>) -> Result<(), Text> {
    crate::core::db()?
        .set_runner_collection(game, collection_id)
        .inspect(|()| tracing::info!(?game, collection_id, "inherited Proton changed"))
        .inspect_err(|err| tracing::error!(?game, collection_id, %err, "failed to save the inherited Proton"))
        .map_err(|err| StoreError::Query(err).localized())
}

/// Which games a collection's Proton reaches when it is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reach {
    /// Those that already inherit it; the rest are only offered to.
    Inheriting,
    /// Every game the collection holds now, those with a Proton of their own included.
    Everyone,
}

/// What a collection's dialog sets, besides which of its games it reaches now.
#[derive(Debug, Clone, Copy)]
pub(super) struct Chosen<'a> {
    pub proton: Option<&'a str>,
    /// Whether games added to the collection later inherit it by themselves.
    pub is_for_new: bool,
}

/// Sets the Proton of `collection`, one of `profile_id`'s, for `reach`.
pub(super) fn save(profile_id: &str, collection: &Collection, chosen: Chosen<'_>, reach: Reach) -> Result<(), Text> {
    store(profile_id, collection, chosen, reach)
        .inspect(|()| tracing::info!(collection_id = %collection.id, ?chosen, ?reach, "collection Proton changed"))
        .inspect_err(
            |err| tracing::error!(collection_id = %collection.id, ?chosen, ?reach, %err, "failed to save the collection's Proton"),
        )
        .map_err(|err| err.localized())
}

fn store(profile_id: &str, collection: &Collection, chosen: Chosen<'_>, reach: Reach) -> Result<(), StoreError> {
    let db = crate::core::db()?;
    db.set_collection_proton_for_new(&collection.id, chosen.is_for_new)
        .map_err(StoreError::Query)?;
    db.set_collection_proton(&collection.id, chosen.proton)
        .map_err(StoreError::Query)?;
    if chosen.proton.is_none() || reach == Reach::Inheriting {
        return Ok(());
    }
    let held = held_copies(&db, profile_id, collection)?;
    let copies = held.iter().map(|(account_id, storefront, product_id)| GameCopy {
        account_id,
        storefront: *storefront,
        product_id,
    });
    db.inherit_runner(&collection.id, copies.clone())
        .map_err(StoreError::Query)?;
    copies.into_iter().try_for_each(unpin)
}

/// Every account's copy of the games `collection` holds, installed or not, so that one installed
/// later inherits too. Steam's entries are left out, since Steam starts them.
fn held_copies(
    db: &Db,
    profile_id: &str,
    collection: &Collection,
) -> Result<Vec<(String, Storefront, String)>, StoreError> {
    let mut held = Vec::new();
    if let Some(filter) = &collection.filter {
        for entry in Shown::load(profile_id).matching(filter) {
            let game = &entry.game;
            if game.storefront != Storefront::Steam {
                held.extend(
                    std::iter::once(&game.account_id)
                        .chain(&entry.other_owners)
                        .map(|account_id| (account_id.clone(), game.storefront, game.id.clone())),
                );
            }
        }
        return Ok(held);
    }
    for (account_id, storefront) in data::owners(profile_id) {
        if storefront == Storefront::Steam {
            continue;
        }
        let ids = db
            .collection_members(profile_id, storefront)
            .map_err(StoreError::Query)?
            .remove(&collection.id)
            .unwrap_or_default();
        held.extend(ids.into_iter().map(|id| (account_id.clone(), storefront, id)));
    }
    Ok(held)
}

/// Clears the game's own Proton, which it would otherwise go back to once the collection no longer
/// gives it one.
fn unpin(game: GameCopy<'_>) -> Result<(), StoreError> {
    let library = crate::core::library_for_account(game.account_id)?;
    match library.read_manifest(game.account_id, game.storefront, game.product_id) {
        Some(mut installed) if installed.proton.is_some() => {
            installed.proton = None;
            library.write_manifest(&installed).map_err(StoreError::Manifest)
        }
        _ => Ok(()),
    }
}

/// [`unpin`] for the copies of a game that adding it to a collection made inherit. A pin that can't
/// be cleared is only logged, since the collection's Proton comes before it.
pub(super) fn unpin_added(accounts: &[String], storefront: Storefront, product_id: &str) {
    for account_id in accounts {
        let game = GameCopy {
            account_id,
            storefront,
            product_id,
        };
        if let Err(err) = unpin(game) {
            tracing::warn!(?game, %err, "could not clear the own Proton of a game that now inherits its collection's");
        }
    }
}

fn profile_of(game: GameCopy<'_>) -> Option<String> {
    crate::core::profile_for_account(game.account_id)
        .inspect_err(|err| tracing::warn!(?game, %err, "no profile to look for the game's collections in"))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use decanter_core::{CachedGame, Library};
    use decanter_runtime::Proton;

    use super::*;
    use crate::own_library::{enter, install};
    use crate::views::library::filters::Filters;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const STORES: [(&str, Storefront); 4] = [
        ("gog", Storefront::Gog),
        ("amazon", Storefront::AmazonGames),
        ("epic", Storefront::EpicGames),
        ("profile", Storefront::Unspecified),
    ];

    fn open() -> Result<Db, Box<dyn std::error::Error>> {
        let db = Db::open_active()?;
        db.upsert_profile("profile", "Profile", 0)?;
        for (account_id, storefront) in STORES {
            if storefront != Storefront::Unspecified {
                db.upsert_account(account_id, storefront, "profile", "Name", 0)?;
            }
        }
        Ok(db)
    }

    fn copy<'a>(account_id: &'a str, storefront: Storefront, product_id: &'a str) -> GameCopy<'a> {
        GameCopy {
            account_id,
            storefront,
            product_id,
        }
    }

    /// What launching the installed `game` runs on.
    fn launched(library: &Library, game: GameCopy<'_>) -> Result<Proton, Box<dyn std::error::Error>> {
        let installed = library
            .read_manifest(game.account_id, game.storefront, game.product_id)
            .ok_or("manifest")?;
        Ok(crate::core::proton_for(&installed))
    }

    fn named(name: &str) -> Proton {
        Proton::Named(name.to_owned())
    }

    const fn proton(name: &str) -> Chosen<'_> {
        Chosen {
            proton: Some(name),
            is_for_new: false,
        }
    }

    fn ids(collections: &[Collection]) -> Vec<&str> {
        collections.iter().map(|collection| collection.id.as_str()).collect()
    }

    #[test]
    fn applying_to_the_whole_collection_reaches_every_store() -> TestResult {
        let name = "views::library::collection_runner::tests::applying_to_the_whole_collection_reaches_every_store";
        let Some(base) = enter(name)? else {
            return Ok(());
        };
        let (db, library) = (open()?, Library::new(&base));
        db.set_default_proton(Some("Default"))?;
        let collection = db.create_collection("profile", "All")?;
        for (account_id, storefront) in STORES {
            install(&library, storefront, account_id, "1", r#""Proton" "Own""#)?;
            db.set_collection_member(&collection.id, storefront, "1", true)?;
        }
        let games = STORES.map(|(account_id, storefront)| copy(account_id, storefront, "1"));

        save("profile", &collection, proton("Missing"), Reach::Inheriting).map_err(|err| err.to_string())?;
        for game in games {
            assert_eq!(launched(&library, game)?, named("Own"), "{game:?}");
            assert_eq!(ids(&offered(game)), [collection.id.as_str()], "{game:?}");
        }

        // A build that isn't installed is passed on, as a game's own pin is.
        save("profile", &collection, proton("Missing"), Reach::Everyone).map_err(|err| err.to_string())?;
        for game in games {
            assert_eq!(launched(&library, game)?, named("Missing"), "{game:?}");
        }

        // One that comes in later keeps what it has, though it is offered.
        install(&library, Storefront::Gog, "gog", "2", r#""Proton" "Own""#)?;
        db.set_collection_member(&collection.id, Storefront::Gog, "2", true)?;
        let later = copy("gog", Storefront::Gog, "2");
        assert_eq!(launched(&library, later)?, named("Own"));
        assert_eq!(offered(later).len(), 1);

        db.delete_collection(&collection.id)?;
        for game in games {
            assert_eq!(launched(&library, game)?, named("Default"), "{game:?}");
            assert_eq!(offered(game), []);
        }
        Ok(())
    }

    #[test]
    fn a_game_not_installed_yet_inherits_once_it_is() -> TestResult {
        let name = "views::library::collection_runner::tests::a_game_not_installed_yet_inherits_once_it_is";
        let Some(base) = enter(name)? else {
            return Ok(());
        };
        let db = open()?;
        let collection = db.create_collection("profile", "All")?;
        db.set_collection_member(&collection.id, Storefront::Gog, "1", true)?;
        save("profile", &collection, proton("Shared"), Reach::Everyone).map_err(|err| err.to_string())?;
        let library = Library::new(&base);
        install(&library, Storefront::Gog, "gog", "1", "")?;
        let game = copy("gog", Storefront::Gog, "1");
        assert_eq!(launched(&library, game)?, named("Shared"));

        inherit(game, None).map_err(|err| err.to_string())?;
        assert_eq!(launched(&library, game)?, Proton::Latest);
        Ok(())
    }

    #[test]
    fn a_game_added_later_inherits_when_the_collection_asks_for_it() -> TestResult {
        let name =
            "views::library::collection_runner::tests::a_game_added_later_inherits_when_the_collection_asks_for_it";
        let Some(base) = enter(name)? else {
            return Ok(());
        };
        let (db, library) = (open()?, Library::new(&base));
        let collection = db.create_collection("profile", "All")?;
        for (account_id, storefront) in STORES {
            for id in ["1", "2"] {
                install(&library, storefront, account_id, id, r#""Proton" "Own""#)?;
            }
            data::set_collection_member(&collection.id, storefront, "1", true);
        }
        let chosen = Chosen {
            is_for_new: true,
            ..proton("Shared")
        };
        save("profile", &collection, chosen, Reach::Inheriting).map_err(|err| err.to_string())?;
        for (account_id, storefront) in STORES {
            data::set_collection_member(&collection.id, storefront, "2", true);
            // The ones already in it are "apply to the whole collection"'s.
            assert_eq!(launched(&library, copy(account_id, storefront, "1"))?, named("Own"));
            let added = copy(account_id, storefront, "2");
            assert_eq!(launched(&library, added)?, named("Shared"), "{added:?}");
            // Its own Proton is gone, so leaving goes to the default.
            data::set_collection_member(&collection.id, storefront, "2", false);
            assert_eq!(launched(&library, added)?, Proton::Latest, "{added:?}");
        }
        Ok(())
    }

    #[test]
    fn a_dynamic_collection_gives_its_proton_while_its_filter_matches() -> TestResult {
        let name =
            "views::library::collection_runner::tests::a_dynamic_collection_gives_its_proton_while_its_filter_matches";
        let Some(base) = enter(name)? else {
            return Ok(());
        };
        let (db, library) = (open()?, Library::new(&base));
        let cached = |id: &str, genre: &str| CachedGame {
            storefront: Storefront::Gog,
            product_id: id.to_owned(),
            title: id.to_owned(),
            kind: "game".to_owned(),
            genres: vec![genre.to_owned()],
            installable: true,
            icon_url: None,
            cover_url: None,
            background_url: None,
            purchased_at: None,
            release_date: None,
            rating: None,
            library_rank: None,
            parent_id: None,
            has_macos_build: None,
            entitlement_id: None,
            product_sku: None,
            namespace: None,
            catalog_item_id: None,
            can_run_offline: None,
            ownership_token: None,
            additional_command_line: None,
            cloud_save_folder: None,
            cloud_include_list: None,
            cloud_exclude_list: None,
            store_slug: None,
        };
        for (id, genre) in [("1", "RPG"), ("2", "Racing")] {
            db.upsert_game("gog", &cached(id, genre), false)?;
            install(&library, Storefront::Gog, "gog", id, "")?;
        }
        let id = db.create_collection("profile", "RPGs")?.id;
        let filter = SavedFilter {
            filters: Filters {
                genres: HashSet::from(["RPG".to_owned()]),
                ..Filters::default()
            },
            ..SavedFilter::default()
        };
        db.set_collection_filter(&id, filter.encode().as_deref())?;
        let collection = db.list_collections("profile")?.pop().ok_or("collection")?;
        save("profile", &collection, proton("Shared"), Reach::Everyone).map_err(|err| err.to_string())?;

        let (matching, other) = (copy("gog", Storefront::Gog, "1"), copy("gog", Storefront::Gog, "2"));
        assert_eq!(launched(&library, matching)?, named("Shared"));
        assert_eq!(ids(&offered(matching)), [id.as_str()]);
        assert_eq!(launched(&library, other)?, Proton::Latest);
        assert_eq!(offered(other), []);

        db.upsert_game("gog", &cached("1", "Racing"), false)?;
        assert_eq!(launched(&library, matching)?, Proton::Latest);
        assert_eq!(offered(matching), []);
        Ok(())
    }
}
