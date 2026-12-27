//! Local cache, all of it keyed by `(account_id, storefront, product_id)`
//! — achievements and library metadata both belong to the storefront
//! account that owns them, not to any particular install and not
//! directly to the [`crate::profiles`] a person switches between (a
//! profile groups several accounts, see [`crate::accounts`]). Where a
//! game is installed on disk is [`crate::library`]'s concern, read
//! straight off its manifests — this store never duplicates it.

mod achievements;
mod collection_runners;
mod compared_saves;
mod dismissed_folders;
mod dump_sizes;
mod favorites;
mod game_language;
mod game_options;
mod games;
mod hidden_folders;
mod launch_options;
mod library_caches;
mod moved_folders;
mod playtime;
mod settings;
mod steam_compat;
mod steam_shortcuts;
mod synced_saves;
mod user_stats;

use std::path::{Path, PathBuf};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::bootstrap::{self, ConfigError, Location};

pub use self::{
    achievements::{CachedAchievement, HookDiagnostic},
    collection_runners::GameCopy,
    compared_saves::ComparedSave,
    games::CachedGame,
    launch_options::StoredLaunchOptions,
    playtime::Playtime,
    settings::UpdateMode,
    steam_compat::{SteamAutomatic, SteamMark},
    synced_saves::{SyncedSave, SyncedSaves},
    user_stats::{StatDefinition, StatKind, StatValue, UserStat},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("the library at {} isn't there", .0.display())]
    LibraryUnavailable(PathBuf),
    #[error("no library has been set up yet")]
    NoLibrary,
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Never migrated nor written: what the newer decanter added would be lost or misread.
    #[error(
        "the database at {} was written by a newer decanter (its version is {found}, this one opens up to \
         {SCHEMA_VERSION}): update decanter to use it",
        path.display()
    )]
    Newer { path: PathBuf, found: i64 },
}

pub type Result<T> = std::result::Result<T, Error>;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS games_cache (
    account_id      TEXT NOT NULL,
    storefront      INTEGER NOT NULL,
    product_id      TEXT NOT NULL,
    title           TEXT NOT NULL,
    icon_url        TEXT,
    cover_url       TEXT,
    background_url  TEXT,
    kind            TEXT NOT NULL DEFAULT 'game',
    purchased_at    INTEGER,
    release_date    INTEGER,
    rating          TEXT,
    genres          TEXT,
    library_rank    INTEGER,
    parent_id       TEXT,
    installable     INTEGER NOT NULL DEFAULT 1,
    has_macos_build INTEGER,
    entitlement_id  TEXT,
    product_sku     TEXT,
    namespace       TEXT,
    catalog_item_id TEXT,
    can_run_offline INTEGER,
    ownership_token INTEGER,
    additional_command_line TEXT,
    cloud_save_folder TEXT,
    cloud_include_list TEXT,
    cloud_exclude_list TEXT,
    store_slug      TEXT,
    first_seen      INTEGER NOT NULL DEFAULT 0,
    updated_at      INTEGER NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS achievement_cache (
    account_id        TEXT NOT NULL,
    storefront        INTEGER NOT NULL,
    product_id        TEXT NOT NULL,
    achievement_key   TEXT NOT NULL,
    name              TEXT NOT NULL,
    description       TEXT,
    icon_unlocked_url TEXT,
    icon_locked_url   TEXT,
    unlocked          INTEGER NOT NULL DEFAULT 0,
    unlocked_at       TEXT,
    achievement_id    INTEGER,
    visible_while_locked INTEGER,
    rarity            REAL,
    rarity_level_description TEXT,
    rarity_level_slug TEXT,
    mode              TEXT,
    changed           INTEGER NOT NULL DEFAULT 0,
    changed_at        INTEGER,
    PRIMARY KEY (account_id, storefront, product_id, achievement_key)
);

CREATE TABLE IF NOT EXISTS hook_diagnostics (
    account_id  TEXT NOT NULL,
    storefront  INTEGER NOT NULL,
    product_id  TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    stage       TEXT NOT NULL,
    detail      TEXT NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id, recorded_at, stage)
);

CREATE TABLE IF NOT EXISTS favorites (
    account_id  TEXT NOT NULL,
    storefront  INTEGER NOT NULL,
    product_id  TEXT NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS profiles (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS accounts (
    id          TEXT NOT NULL,
    storefront  INTEGER NOT NULL,
    profile_id  TEXT NOT NULL,
    name        TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (id, storefront)
);

CREATE TABLE IF NOT EXISTS playtime (
    account_id      TEXT NOT NULL,
    storefront      INTEGER NOT NULL,
    product_id      TEXT NOT NULL,
    seconds_total   INTEGER NOT NULL DEFAULT 0,
    last_played_at  INTEGER,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS collections (
    id          TEXT PRIMARY KEY,
    profile_id  TEXT NOT NULL,
    name        TEXT NOT NULL,
    filter      TEXT,
    position    INTEGER NOT NULL,
    proton      TEXT,
    proton_for_new INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS collection_members (
    collection_id  TEXT NOT NULL,
    storefront     INTEGER NOT NULL,
    product_id     TEXT NOT NULL,
    PRIMARY KEY (collection_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS runner_collections (
    account_id     TEXT NOT NULL,
    storefront     INTEGER NOT NULL,
    product_id     TEXT NOT NULL,
    collection_id  TEXT NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS hidden (
    account_id  TEXT NOT NULL,
    storefront  INTEGER NOT NULL,
    product_id  TEXT NOT NULL,
    origin      TEXT,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS profile_libraries (
    profile_id  TEXT NOT NULL,
    path        TEXT NOT NULL,
    added_at    INTEGER NOT NULL,
    PRIMARY KEY (profile_id, path)
);

CREATE TABLE IF NOT EXISTS steam_shortcuts (
    account_id  TEXT NOT NULL,
    storefront  INTEGER NOT NULL,
    product_id  TEXT NOT NULL,
    appid       INTEGER NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS steam_library_folders (
    path  TEXT PRIMARY KEY
);

CREATE TABLE IF NOT EXISTS steam_marks (
    profile_id  TEXT NOT NULL,
    kind        TEXT NOT NULL,
    item        TEXT NOT NULL,
    PRIMARY KEY (profile_id, kind, item)
);

CREATE TABLE IF NOT EXISTS game_options (
    game_key  TEXT NOT NULL,
    option    TEXT NOT NULL,
    enabled   INTEGER NOT NULL,
    PRIMARY KEY (game_key, option)
);

CREATE TABLE IF NOT EXISTS game_launch_options (
    game_key  TEXT PRIMARY KEY,
    env       TEXT NOT NULL,
    args      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS dump_sizes (
    dir          TEXT PRIMARY KEY,
    size         INTEGER NOT NULL,
    fingerprint  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS library_caches (
    folder      TEXT PRIMARY KEY,
    cache_path  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS hidden_folders (
    profile_id  TEXT NOT NULL,
    folder      TEXT NOT NULL,
    PRIMARY KEY (profile_id, folder)
);

CREATE TABLE IF NOT EXISTS shown_in_hidden_folders (
    account_id  TEXT NOT NULL,
    storefront  INTEGER NOT NULL,
    product_id  TEXT NOT NULL,
    folder      TEXT NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS game_language (
    account_id  TEXT NOT NULL,
    storefront  INTEGER NOT NULL,
    product_id  TEXT NOT NULL,
    language    TEXT NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS dismissed_folders (
    profile_id  TEXT NOT NULL,
    path        TEXT NOT NULL,
    PRIMARY KEY (profile_id, path)
);

CREATE TABLE IF NOT EXISTS compared_saves (
    account_id      TEXT NOT NULL,
    storefront      INTEGER NOT NULL,
    product_id      TEXT NOT NULL,
    name            TEXT NOT NULL,
    cloud_hash      TEXT NOT NULL,
    cloud_modified  TEXT NOT NULL,
    local_hash      TEXT NOT NULL,
    file_modified   TEXT,
    PRIMARY KEY (account_id, storefront, product_id, name)
);

CREATE TABLE IF NOT EXISTS save_syncs (
    account_id      TEXT NOT NULL,
    storefront      INTEGER NOT NULL,
    product_id      TEXT NOT NULL,
    folder          TEXT NOT NULL,
    PRIMARY KEY (account_id, storefront, product_id)
);

CREATE TABLE IF NOT EXISTS synced_saves (
    account_id      TEXT NOT NULL,
    storefront      INTEGER NOT NULL,
    product_id      TEXT NOT NULL,
    path            TEXT NOT NULL,
    local_modified  INTEGER NOT NULL,
    cloud_hash      TEXT NOT NULL,
    cloud_modified  TEXT,
    PRIMARY KEY (account_id, storefront, product_id, path)
);

DROP TABLE IF EXISTS ps_scan_dirs;
DROP TABLE IF EXISTS game_links;
";

/// Stamped in `PRAGMA user_version` once [`Db::open`] has migrated a file, so the next open of
/// the same file skips the migration. Bump it whenever `SCHEMA` or a migration below changes,
/// otherwise existing databases never run the new step.
const SCHEMA_VERSION: i64 = 20;

pub struct Db {
    pub(crate) conn: Connection,
}

/// Guards the one-time reset in [`Db::reset_unbacked_first_seen`].
const FIRST_SEEN_MIGRATION_SETTING: &str = "first_seen_migration_v1";

/// Whether `table` has been created yet — `pragma_table_info` alone can't
/// tell a genuinely missing table from one that's just missing a column,
/// since both return zero rows.
pub(crate) fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Whether `table` has a column named `column`. Only meaningful once
/// [`table_exists`] has confirmed the table is actually there.
pub(crate) fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
        [column],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn newer(path: &Path, found: i64) -> Error {
    Error::Newer {
        path: path.to_path_buf(),
        found,
    }
}

impl Db {
    /// The active library's database (see [`crate::bootstrap`]).
    pub fn open_active() -> Result<Self> {
        match bootstrap::active_db_path() {
            Some(path) => Self::open(path),
            None => Err(match bootstrap::location() {
                Location::Library(root) => Error::LibraryUnavailable(root),
                Location::Unknown(err) => Error::Config(err),
                Location::Legacy(_) | Location::Unconfigured => Error::NoLibrary,
            }),
        }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        tracing::debug!(path = %path.display(), "opening db");
        // SQLite gives its journals the database's mode, so the file is made owner-only first.
        crate::private::create_file(path);
        let conn = Connection::open(path)?;
        // The app opens the database for nearly every read; the migration below takes the write
        // lock and ran on every one of them, which is what surfaced as "database is locked".
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == SCHEMA_VERSION {
            return Ok(Self { conn });
        }
        if version > SCHEMA_VERSION {
            // Closing the last connection to a database in WAL mode, which a newer decanter may use,
            // would write its log into it.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            return Err(newer(path, version));
        }
        let db = Self { conn };
        // Its rollback on drop also keeps a failed migration from leaving half of itself behind.
        let migration = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
        // Another process may have migrated the file while this one waited for the write lock.
        let version: i64 = migration.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == SCHEMA_VERSION {
            drop(migration);
            return Ok(db);
        }
        if version > SCHEMA_VERSION {
            return Err(newer(path, version));
        }
        // `achievement_cache` used to be keyed by program_id, and
        // `games_cache` had no catalog metadata columns; `CREATE TABLE IF
        // NOT EXISTS` leaves an old-shaped table alone, so a real
        // incompatible schema change needs an explicit drop first. Local
        // single-user cache — safe to just rebuild rather than migrate rows.
        // Gated on the table actually existing first: `pragma_table_info`
        // on a table that was never created also returns zero rows, same
        // as one that's missing the column — without the gate, a brand
        // new db logged (and "rebuilt") tables that were never there to
        // begin with.
        if table_exists(&migration, "achievement_cache")? && !has_column(&migration, "achievement_cache", "account_id")?
        {
            tracing::info!(
                table = "achievement_cache",
                "old-shaped table found, dropping and rebuilding"
            );
            migration.execute_batch("DROP TABLE IF EXISTS achievement_cache;")?;
        }
        if table_exists(&migration, "games_cache")? && !has_column(&migration, "games_cache", "kind")? {
            tracing::info!(table = "games_cache", "old-shaped table found, dropping and rebuilding");
            migration.execute_batch("DROP TABLE IF EXISTS games_cache;")?;
        }
        // `background_url` was added after `games_cache` shipped — a table
        // this misses it on was created before, and never got the hero art
        // column at all, so the detail pane fell back to `cover_url` (or
        // nothing) for every cached row until the next live fetch overwrote
        // it. Same drop-and-rebuild as above, not a row migration.
        if table_exists(&migration, "games_cache")? && !has_column(&migration, "games_cache", "background_url")? {
            tracing::info!(
                table = "games_cache",
                "table missing background_url column, dropping and rebuilding"
            );
            migration.execute_batch("DROP TABLE IF EXISTS games_cache;")?;
        }
        // These four used to be keyed by `profile_id`, back when a profile
        // and a storefront account were the same thing — now a profile can
        // group several accounts, so the cache has to key by account
        // instead. Same drop-and-rebuild as above, not a row migration.
        for table in ["games_cache", "favorites", "playtime", "hidden"] {
            if table_exists(&migration, table)? && !has_column(&migration, table, "account_id")? {
                tracing::info!(table, "table missing account_id column, dropping and rebuilding");
                migration.execute_batch(&format!("DROP TABLE IF EXISTS {table};"))?;
            }
        }

        migration.execute_batch(SCHEMA)?;
        migration.execute_batch(user_stats::SCHEMA)?;
        tracing::debug!("applied schema");

        // Additive, unlike the drop-and-rebuild migrations above: `profiles`
        // holds real user data (which accounts are grouped where), not a
        // cache, so a missing column gets a column, never a dropped table.
        let profiles_has_library_path: i64 = migration.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('profiles') WHERE name = 'library_path'",
            [],
            |row| row.get(0),
        )?;
        if profiles_has_library_path == 0 {
            tracing::info!(table = "profiles", "adding library_path column");
            migration.execute_batch("ALTER TABLE profiles ADD COLUMN library_path TEXT;")?;
        }

        // Additive, so a database an older decanter still opens keeps its
        // cached library: that one names its columns and never reads this.
        if !has_column(&migration, "games_cache", "has_macos_build")? {
            tracing::info!(table = "games_cache", "adding has_macos_build column");
            migration.execute_batch("ALTER TABLE games_cache ADD COLUMN has_macos_build INTEGER;")?;
        }
        if !has_column(&migration, "games_cache", "entitlement_id")? {
            tracing::info!(table = "games_cache", "adding entitlement_id column");
            migration.execute_batch("ALTER TABLE games_cache ADD COLUMN entitlement_id TEXT;")?;
        }
        if !has_column(&migration, "games_cache", "product_sku")? {
            tracing::info!(table = "games_cache", "adding product_sku column");
            migration.execute_batch("ALTER TABLE games_cache ADD COLUMN product_sku TEXT;")?;
        }
        for (column, ty) in [
            ("namespace", "TEXT"),
            ("catalog_item_id", "TEXT"),
            ("can_run_offline", "INTEGER"),
            ("ownership_token", "INTEGER"),
            ("additional_command_line", "TEXT"),
            ("cloud_save_folder", "TEXT"),
            ("cloud_include_list", "TEXT"),
            ("cloud_exclude_list", "TEXT"),
            ("store_slug", "TEXT"),
        ] {
            if !has_column(&migration, "games_cache", column)? {
                tracing::info!(table = "games_cache", column, "adding column");
                migration.execute_batch(&format!("ALTER TABLE games_cache ADD COLUMN {column} {ty};"))?;
            }
        }

        // Additive: rows an older decanter wrote stay readable and get filled by the next
        // achievements sync, and `changed` defaults to 0 so they sync exactly as before.
        for (column, ty) in [
            ("achievement_id", "INTEGER"),
            ("visible_while_locked", "INTEGER"),
            ("rarity", "REAL"),
            ("rarity_level_description", "TEXT"),
            ("rarity_level_slug", "TEXT"),
            ("mode", "TEXT"),
            ("changed", "INTEGER NOT NULL DEFAULT 0"),
            ("changed_at", "INTEGER"),
        ] {
            if !has_column(&migration, "achievement_cache", column)? {
                tracing::info!(table = "achievement_cache", column, "adding column");
                migration.execute_batch(&format!("ALTER TABLE achievement_cache ADD COLUMN {column} {ty};"))?;
            }
        }

        // Additive: a NULL origin is the user's own mark, which every row from before folder marks is.
        if !has_column(&migration, "hidden", "origin")? {
            tracing::info!(table = "hidden", column = "origin", "adding column");
            migration.execute_batch("ALTER TABLE hidden ADD COLUMN origin TEXT;")?;
        }

        if !has_column(&migration, "collections", "proton")? {
            tracing::info!(table = "collections", column = "proton", "adding column");
            migration.execute_batch("ALTER TABLE collections ADD COLUMN proton TEXT;")?;
        }
        if !has_column(&migration, "collections", "proton_for_new")? {
            tracing::info!(table = "collections", column = "proton_for_new", "adding column");
            migration.execute_batch("ALTER TABLE collections ADD COLUMN proton_for_new INTEGER NOT NULL DEFAULT 0;")?;
        }

        db.reset_unbacked_first_seen()?;
        migration.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        migration.commit()?;
        tracing::debug!(path = %path.display(), "db opened");
        Ok(db)
    }

    /// Another library's database, for reading only: its schema is never
    /// touched, since a decanter that has it as its active library may be
    /// using it.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self { conn })
    }

    /// One-time cleanup for `first_seen` values a version before
    /// `confirmed_new` existed stamped indiscriminately. Once, because
    /// after this a legitimately-stamped row (no purchase or release date,
    /// `first_seen` from a real confirmed-new insert) is indistinguishable
    /// from a stale one — running this more than once would erase those too.
    fn reset_unbacked_first_seen(&self) -> Result<()> {
        if self.setting(FIRST_SEEN_MIGRATION_SETTING)?.is_some() {
            return Ok(());
        }
        let rows_reset = self.conn.execute(
            "UPDATE games_cache SET first_seen = 0
             WHERE first_seen != 0 AND purchased_at IS NULL AND release_date IS NULL",
            [],
        )?;
        tracing::info!(rows_reset, "reset unbacked first_seen stamps (one-time migration)");
        self.set_setting(FIRST_SEEN_MIGRATION_SETTING, "1")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    const OPENERS: usize = 8;

    /// Every file in `dir` with its content, but SQLite's own index of a log, which any reader makes.
    fn contents(dir: &Path) -> std::io::Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if !path.to_string_lossy().ends_with("-shm") {
                found.push((path.clone(), std::fs::read(&path)?));
            }
        }
        found.sort();
        Ok(found)
    }

    #[test]
    fn a_newer_database_is_refused_untouched() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-newer-{}", std::process::id()));
        let mut kept = Vec::new();
        for (name, version, journal) in [
            ("next", SCHEMA_VERSION + 1, "DELETE"),
            ("far", i64::from(i32::MAX), "DELETE"),
            ("wal", SCHEMA_VERSION + 1, "WAL"),
        ] {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir)?;
            let path = dir.join("decanter.db");
            // What a newer schema may well look like to this one: a table it would drop and rebuild.
            let newer = Db::open(&path)?;
            newer.conn.execute_batch(&format!(
                "PRAGMA journal_mode = {journal};
                 DROP TABLE favorites;
                 CREATE TABLE favorites (owner TEXT NOT NULL);
                 INSERT INTO favorites VALUES ('kept');
                 PRAGMA user_version = {version};"
            ))?;
            newer
                .conn
                .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            drop(newer);
            let before = contents(&dir)?;
            for _ in 0..2 {
                let refused = Db::open(&path).err();
                assert!(
                    matches!(&refused, Some(Error::Newer { path: at, found }) if *at == path && *found == version),
                    "{name}: {refused:?}"
                );
                assert!(refused.is_some_and(|err| err.to_string().contains("update decanter")));
            }
            kept.push(contents(&dir)? == before);
        }
        // The one this decanter writes still opens.
        let own = base.join("own.db");
        drop(Db::open(&own)?);
        let reopened = Db::open(&own).is_ok();
        std::fs::remove_dir_all(&base)?;
        assert_eq!(kept, [true; 3]);
        assert!(reopened);
        Ok(())
    }

    /// Each connection takes SQLite's locks as another process's would.
    #[test]
    fn an_old_database_migrates_under_simultaneous_opens() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let mut failures = Vec::new();
        for round in 0..10 {
            let path = base.join(format!("{round}.db"));
            Db::open(&path)?.conn.execute_batch(
                "ALTER TABLE games_cache DROP COLUMN has_macos_build;
                 ALTER TABLE games_cache DROP COLUMN store_slug;
                 ALTER TABLE hidden DROP COLUMN origin;
                 DROP TABLE compared_saves;
                 DROP TABLE save_syncs;
                 DROP TABLE synced_saves;
                 PRAGMA user_version = 1;",
            )?;
            let start = Barrier::new(OPENERS);
            std::thread::scope(|scope| {
                let openers: Vec<_> = (0..OPENERS)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            Db::open(&path).err().map(|err| err.to_string())
                        })
                    })
                    .collect();
                for opener in openers {
                    failures.extend(opener.join().unwrap_or_else(|_| Some("opener panicked".to_owned())));
                }
            });
            let migrated = Db::open(&path)?;
            assert!(has_column(&migrated.conn, "games_cache", "store_slug")?);
            assert!(has_column(&migrated.conn, "hidden", "origin")?);
            assert!(table_exists(&migrated.conn, "compared_saves")?);
            assert!(table_exists(&migrated.conn, "save_syncs")?);
            assert!(table_exists(&migrated.conn, "synced_saves")?);
        }
        std::fs::remove_dir_all(&base)?;
        assert_eq!(failures, Vec::<String>::new());
        Ok(())
    }
}
