//! The Proton a collection gives its games, and which collection each game inherits it from. The
//! choice is kept here rather than beside the game's own pin in its manifest because a collection
//! also holds games that aren't installed, which have none.

use rusqlite::{OptionalExtension as _, params};

use super::{Db, Error, Result};
use crate::catalog::Storefront;
use crate::collections::Collection;

/// One account's copy of a game. An external game's account is its profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameCopy<'a> {
    pub account_id: &'a str,
    pub storefront: Storefront,
    pub product_id: &'a str,
}

impl Db {
    /// Sets the Proton a collection's games can inherit. Taking it away also forgets which games
    /// inherited it, since otherwise they would silently change Proton again when it gets another.
    pub fn set_collection_proton(&self, collection_id: &str, proton: Option<&str>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE collections SET proton = ?1 WHERE id = ?2",
            params![proton, collection_id],
        )?;
        if proton.is_none() {
            tx.execute(
                "DELETE FROM runner_collections WHERE collection_id = ?1",
                params![collection_id],
            )?;
        }
        tx.commit()?;
        tracing::debug!(collection_id, proton, "set collection proton");
        Ok(())
    }

    /// Whether games added to the collection from now on inherit its Proton by themselves (see
    /// [`Db::set_collection_member`]).
    pub fn set_collection_proton_for_new(&self, collection_id: &str, is_for_new: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE collections SET proton_for_new = ?1 WHERE id = ?2",
            params![is_for_new, collection_id],
        )?;
        tracing::debug!(
            collection_id,
            is_for_new,
            "set whether new games inherit the collection's proton"
        );
        Ok(())
    }

    /// Makes every account's copy of a game just added to `collection_id` inherit its Proton, where
    /// the collection does that, and returns those accounts. A copy that already inherits from
    /// another collection keeps that choice, and Steam's entries are left out since Steam starts them.
    pub(crate) fn inherit_as_new(
        &self,
        collection_id: &str,
        storefront: Storefront,
        product_id: &str,
    ) -> Result<Vec<String>> {
        if storefront == Storefront::Steam {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare(
            "WITH added_to AS (
                 SELECT profile_id FROM collections
                 WHERE id = ?1 AND proton IS NOT NULL AND proton_for_new != 0 AND filter IS NULL)
             SELECT id FROM accounts WHERE storefront = ?2 AND profile_id IN (SELECT profile_id FROM added_to)
             UNION ALL SELECT profile_id FROM added_to WHERE ?2 = ?3",
        )?;
        let accounts = statement
            .query_map(
                params![collection_id, storefront as i32, Storefront::Unspecified as i32],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        let mut inheriting = Vec::with_capacity(accounts.len());
        for account_id in accounts {
            let game = GameCopy {
                account_id: &account_id,
                storefront,
                product_id,
            };
            if self.runner_collection(game)?.is_none() {
                self.store_choice(collection_id, game)?;
                inheriting.push(account_id);
            }
        }
        Ok(inheriting)
    }

    fn store_choice(&self, collection_id: &str, game: GameCopy<'_>) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO runner_collections (account_id, storefront, product_id, collection_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![game.account_id, game.storefront as i32, game.product_id, collection_id],
        )?;
        tracing::trace!(collection_id, ?game, "game inherits the collection's proton");
        Ok(())
    }

    /// Makes `game` inherit the Proton of `collection_id`, or of none. The choice comes before the
    /// pin in the game's manifest, which the caller must clear so that losing the collection leaves
    /// the game on the default rather than on an old pin.
    pub fn set_runner_collection(&self, game: GameCopy<'_>, collection_id: Option<&str>) -> Result<()> {
        match collection_id {
            Some(collection_id) => self.inherit_runner(collection_id, [game]),
            None => {
                self.conn.execute(
                    "DELETE FROM runner_collections WHERE account_id = ?1 AND storefront = ?2 AND product_id = ?3",
                    params![game.account_id, game.storefront as i32, game.product_id],
                )?;
                tracing::debug!(?game, "game no longer inherits a collection's proton");
                Ok(())
            }
        }
    }

    /// [`Db::set_runner_collection`] for many games at once: all of them or, on an error, none.
    pub fn inherit_runner<'a>(&self, collection_id: &str, games: impl IntoIterator<Item = GameCopy<'a>>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for game in games {
            self.store_choice(collection_id, game)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The collection `game` inherits its Proton from; `None` once the choice no longer holds
    /// because the collection is gone, has no Proton, belongs to another profile than the account
    /// or doesn't hold the game. Whether a dynamic collection holds it is the caller's to check,
    /// since only the app can evaluate its filter.
    pub fn runner_collection(&self, game: GameCopy<'_>) -> Result<Option<Collection>> {
        self.conn
            .query_row(
                "SELECT collections.id, collections.name, collections.filter, collections.proton,
                     collections.proton_for_new
                 FROM runner_collections AS choice
                 JOIN collections ON collections.id = choice.collection_id
                 WHERE choice.account_id = ?1 AND choice.storefront = ?2 AND choice.product_id = ?3
                     AND collections.proton IS NOT NULL
                     AND collections.profile_id = COALESCE(
                         (SELECT profile_id FROM accounts
                          WHERE accounts.id = choice.account_id AND accounts.storefront = choice.storefront),
                         choice.account_id)
                     AND (collections.filter IS NOT NULL OR EXISTS (
                         SELECT 1 FROM collection_members AS member
                         WHERE member.collection_id = choice.collection_id
                             AND member.storefront = choice.storefront
                             AND member.product_id = choice.product_id))",
                params![game.account_id, game.storefront as i32, game.product_id],
                Collection::from_row,
            )
            .optional()
            .map_err(Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{has_column, table_exists};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    const GAME: GameCopy<'_> = GameCopy {
        account_id: "account",
        storefront: Storefront::Gog,
        product_id: "game",
    };

    /// A database whose profile holds `GAME`'s account.
    fn with_db(name: &str, check: impl FnOnce(&Db) -> TestResult) -> TestResult {
        let base = std::env::temp_dir().join(format!("decanter-runners-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let db = Db::open(base.join("decanter.db"))?;
        db.upsert_profile("profile", "Profile", 0)?;
        db.upsert_account("account", Storefront::Gog, "profile", "Name", 0)?;
        let checked = check(&db);
        drop(db);
        std::fs::remove_dir_all(&base)?;
        checked
    }

    /// A collection of `profile` with `GAME` in it and `proton` as its own.
    fn collection(db: &Db, name: &str, proton: &str) -> Result<String> {
        let id = db.create_collection("profile", name)?.id;
        db.set_collection_member(&id, GAME.storefront, GAME.product_id, true)?;
        db.set_collection_proton(&id, Some(proton))?;
        Ok(id)
    }

    fn inherited(db: &Db, game: GameCopy<'_>) -> Result<Option<String>> {
        Ok(db.runner_collection(game)?.and_then(|collection| collection.proton))
    }

    #[test]
    fn a_game_inherits_from_the_collection_chosen_among_several() -> TestResult {
        with_db("chosen", |db| {
            let first = collection(db, "First", "GE-Proton1")?;
            let second = collection(db, "Second", "GE-Proton2")?;
            assert_eq!(inherited(db, GAME)?, None);
            db.set_runner_collection(GAME, Some(&second))?;
            assert_eq!(inherited(db, GAME)?.as_deref(), Some("GE-Proton2"));
            db.set_runner_collection(GAME, Some(&first))?;
            assert_eq!(inherited(db, GAME)?.as_deref(), Some("GE-Proton1"));
            // A new Proton for the collection reaches the games that inherit it.
            db.set_collection_proton(&first, Some("GE-Proton3"))?;
            assert_eq!(inherited(db, GAME)?.as_deref(), Some("GE-Proton3"));
            db.set_runner_collection(GAME, None)?;
            assert_eq!(inherited(db, GAME)?, None);
            Ok(())
        })
    }

    #[test]
    fn a_choice_that_no_longer_holds_is_forgotten() -> TestResult {
        with_db("fallback", |db| {
            let id = collection(db, "Left", "GE-Proton1")?;
            db.set_runner_collection(GAME, Some(&id))?;
            db.set_collection_member(&id, GAME.storefront, GAME.product_id, false)?;
            assert_eq!(inherited(db, GAME)?, None);
            db.set_collection_member(&id, GAME.storefront, GAME.product_id, true)?;
            assert_eq!(inherited(db, GAME)?, None);

            db.set_runner_collection(GAME, Some(&id))?;
            db.set_collection_proton(&id, None)?;
            assert_eq!(inherited(db, GAME)?, None);
            db.set_collection_proton(&id, Some("GE-Proton2"))?;
            assert_eq!(inherited(db, GAME)?, None);

            db.set_runner_collection(GAME, Some(&id))?;
            db.delete_collection(&id)?;
            assert_eq!(inherited(db, GAME)?, None);
            let left: i64 = db
                .conn
                .query_row("SELECT COUNT(*) FROM runner_collections", [], |row| row.get(0))?;
            assert_eq!(left, 0);
            Ok(())
        })
    }

    #[test]
    fn another_profile_s_collection_or_one_without_the_game_gives_nothing() -> TestResult {
        with_db("foreign", |db| {
            let id = collection(db, "Mine", "GE-Proton1")?;
            let other = GameCopy {
                product_id: "other",
                ..GAME
            };
            db.inherit_runner(&id, [GAME, other])?;
            assert_eq!(inherited(db, GAME)?.as_deref(), Some("GE-Proton1"));
            assert_eq!(inherited(db, other)?, None);
            db.upsert_profile("second", "Second", 0)?;
            db.upsert_account("account", Storefront::Gog, "second", "Name", 0)?;
            assert_eq!(inherited(db, GAME)?, None);
            Ok(())
        })
    }

    #[test]
    fn an_external_game_inherits_under_its_profile() -> TestResult {
        with_db("external", |db| {
            let game = GameCopy {
                account_id: "profile",
                storefront: Storefront::Unspecified,
                product_id: "uuid",
            };
            let id = db.create_collection("profile", "External")?.id;
            db.set_collection_member(&id, game.storefront, game.product_id, true)?;
            db.set_collection_proton(&id, Some("GE-Proton1"))?;
            db.set_runner_collection(game, Some(&id))?;
            assert_eq!(inherited(db, game)?.as_deref(), Some("GE-Proton1"));
            db.forget_product(game.account_id, game.storefront, game.product_id)?;
            db.set_collection_member(&id, game.storefront, game.product_id, true)?;
            assert_eq!(inherited(db, game)?, None);
            Ok(())
        })
    }

    #[test]
    fn a_game_added_to_a_collection_that_asks_for_it_inherits() -> TestResult {
        with_db("new", |db| {
            let id = collection(db, "New", "GE-Proton1")?;
            assert_eq!(inherited(db, GAME)?, None, "off by default");
            db.set_collection_proton_for_new(&id, true)?;
            // Already in it, so nothing is added.
            assert!(
                db.set_collection_member(&id, GAME.storefront, GAME.product_id, true)?
                    .is_empty()
            );
            assert_eq!(inherited(db, GAME)?, None);
            db.set_collection_member(&id, GAME.storefront, GAME.product_id, false)?;
            assert_eq!(
                db.set_collection_member(&id, GAME.storefront, GAME.product_id, true)?,
                ["account"]
            );
            assert_eq!(inherited(db, GAME)?.as_deref(), Some("GE-Proton1"));
            assert_eq!(
                db.set_collection_member(&id, Storefront::Unspecified, "uuid", true)?,
                ["profile"]
            );
            assert!(db.set_collection_member(&id, Storefront::Steam, "10", true)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn a_game_added_keeps_the_collection_it_inherits_from() -> TestResult {
        with_db("keeps", |db| {
            let first = collection(db, "First", "GE-Proton1")?;
            db.set_runner_collection(GAME, Some(&first))?;
            let second = db.create_collection("profile", "Second")?.id;
            db.set_collection_proton(&second, Some("GE-Proton2"))?;
            db.set_collection_proton_for_new(&second, true)?;
            assert!(
                db.set_collection_member(&second, GAME.storefront, GAME.product_id, true)?
                    .is_empty()
            );
            assert_eq!(inherited(db, GAME)?.as_deref(), Some("GE-Proton1"));

            // Without a Proton the setting does nothing, though it stays on for the next one.
            db.set_collection_proton(&second, None)?;
            assert!(
                db.set_collection_member(&second, GAME.storefront, "other", true)?
                    .is_empty()
            );
            assert!(
                db.list_collections("profile")?
                    .iter()
                    .any(|kept| kept.is_proton_for_new)
            );
            Ok(())
        })
    }

    #[test]
    fn a_version_19_database_keeps_its_collection_protons() -> TestResult {
        let base = std::env::temp_dir().join(format!("decanter-runners-v19-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let path = base.join("decanter.db");
        let db = Db::open(&path)?;
        db.upsert_profile("profile", "Profile", 0)?;
        db.upsert_account("account", Storefront::Gog, "profile", "Name", 0)?;
        let id = collection(&db, "Kept", "GE-Proton1")?;
        db.set_runner_collection(GAME, Some(&id))?;
        db.conn.execute_batch(
            "ALTER TABLE collections DROP COLUMN proton_for_new;
             PRAGMA user_version = 19;",
        )?;
        drop(db);
        let migrated = Db::open(&path)?;
        let kept = migrated.runner_collection(GAME)?;
        drop(migrated);
        std::fs::remove_dir_all(&base)?;
        let kept = kept.ok_or("the choice is gone")?;
        assert_eq!(kept.proton.as_deref(), Some("GE-Proton1"));
        assert!(!kept.is_proton_for_new);
        Ok(())
    }

    #[test]
    fn a_database_from_before_collection_runners_keeps_its_collections() -> TestResult {
        let base = std::env::temp_dir().join(format!("decanter-runners-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let path = base.join("decanter.db");
        let db = Db::open(&path)?;
        db.create_collection("profile", "Kept")?;
        db.conn.execute_batch(
            "ALTER TABLE collections DROP COLUMN proton;
             ALTER TABLE collections DROP COLUMN proton_for_new;
             DROP TABLE runner_collections;
             PRAGMA user_version = 18;",
        )?;
        drop(db);
        let migrated = Db::open(&path)?;
        let kept = migrated.list_collections("profile")?;
        let has_schema =
            has_column(&migrated.conn, "collections", "proton")? && table_exists(&migrated.conn, "runner_collections")?;
        drop(migrated);
        std::fs::remove_dir_all(&base)?;
        assert!(has_schema);
        assert_eq!(
            kept.iter()
                .map(|collection| (collection.name.as_str(), collection.proton.as_deref()))
                .collect::<Vec<_>>(),
            [("Kept", None)]
        );
        Ok(())
    }
}
