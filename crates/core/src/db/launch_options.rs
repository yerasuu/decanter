//! The environment variables and arguments a game starts with, as the user typed them. Keyed by
//! [`crate::game_key`] like [`super::game_options`], so one choice holds whichever account
//! launches the game.

use rusqlite::{OptionalExtension as _, params};

use super::{Db, Error, Result};

/// One game's launch options, each the line the user typed (see [`crate::launch_options`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredLaunchOptions {
    pub env: String,
    pub args: String,
}

impl Db {
    /// Empty for a game nothing was saved for.
    pub fn launch_options(&self, game_key: &str) -> Result<StoredLaunchOptions> {
        let stored = self
            .conn
            .query_row(
                "SELECT env, args FROM game_launch_options WHERE game_key = ?1",
                params![game_key],
                |row| {
                    Ok(StoredLaunchOptions {
                        env: row.get(0)?,
                        args: row.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(Error::from)?;
        Ok(stored.unwrap_or_default())
    }

    /// Both empty forgets the row, so a game with nothing set keeps no trace.
    pub fn set_launch_options(&self, game_key: &str, options: &StoredLaunchOptions) -> Result<()> {
        if options.env.trim().is_empty() && options.args.trim().is_empty() {
            self.conn
                .execute("DELETE FROM game_launch_options WHERE game_key = ?1", params![game_key])?;
        } else {
            self.conn.execute(
                "INSERT INTO game_launch_options (game_key, env, args) VALUES (?1, ?2, ?3)
                 ON CONFLICT(game_key) DO UPDATE SET env = excluded.env, args = excluded.args",
                params![game_key, options.env.trim(), options.args.trim()],
            )?;
        }
        tracing::info!(game_key, "game launch options changed");
        Ok(())
    }
}
