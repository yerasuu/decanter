//! Global key/value settings and the typed accessors built on them.

use rusqlite::{OptionalExtension as _, params};

use super::{Db, Error, Result};

/// What decanter does about its own new releases while it runs; the check button in Ajustes works
/// in every mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UpdateMode {
    /// No request to GitHub unless the user asks.
    Off,
    /// Looks in the background and says when a signed release is out.
    #[default]
    Notify,
    /// Also installs it, where this build can install releases at all; the restart stays the user's.
    Auto,
}

impl UpdateMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Notify, Self::Auto];

    /// What the settings table stores.
    #[must_use]
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Auto => "auto",
        }
    }

    #[must_use]
    #[inline]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "notify" => Some(Self::Notify),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

impl Db {
    /// Whether closing the main window should hide it behind a tray icon
    /// instead of quitting — read once at launch (see `ui`'s `main.rs`),
    /// so this is a single global setting, not per-account.
    pub fn close_to_tray(&self) -> Result<bool> {
        let close_to_tray = self.setting("close_to_tray")?.as_deref() == Some("1");
        tracing::debug!(close_to_tray, "read close_to_tray setting");
        Ok(close_to_tray)
    }

    pub fn set_close_to_tray(&self, close_to_tray: bool) -> Result<()> {
        self.set_setting("close_to_tray", if close_to_tray { "1" } else { "0" })
    }

    /// Whether an install/uninstall should also write a real Steam
    /// `shortcuts.vdf` entry for the game — on by default, since that's
    /// the whole point of the feature, but this writes into the actual
    /// Steam user's own config files, so it stays easy to turn off. The stored sub-switch alone:
    /// what is automatic also needs the Steam compatibility one, see [`Db::steam_automatic`].
    pub fn steam_export_enabled(&self) -> Result<bool> {
        let enabled = self.setting("steam_export_enabled")?.as_deref() != Some("0");
        tracing::debug!(enabled, "read steam_export_enabled setting");
        Ok(enabled)
    }

    pub fn set_steam_export_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("steam_export_enabled", if enabled { "1" } else { "0" })
    }

    /// A value this build doesn't know (written by a newer decanter) reads as the default, so the
    /// library still opens and checks as it would without the setting.
    pub fn update_mode(&self) -> Result<UpdateMode> {
        let stored = self.setting("updates_mode")?;
        let mode = stored.as_deref().map_or(UpdateMode::default(), |name| {
            UpdateMode::from_name(name).unwrap_or_else(|| {
                tracing::warn!(stored = name, "unknown updates_mode setting, using the default");
                UpdateMode::default()
            })
        });
        tracing::debug!(mode = mode.name(), "read updates_mode setting");
        Ok(mode)
    }

    pub fn set_update_mode(&self, mode: UpdateMode) -> Result<()> {
        self.set_setting("updates_mode", mode.name())
    }

    /// Whether a held controller chord or the global shortcut closes the
    /// game decanter started — on by default, since nothing else gets a
    /// player out of a fullscreen game without a mouse.
    pub fn close_game_shortcut_enabled(&self) -> Result<bool> {
        let enabled = self.setting("close_game_shortcut")?.as_deref() != Some("0");
        tracing::debug!(enabled, "read close_game_shortcut setting");
        Ok(enabled)
    }

    pub fn set_close_game_shortcut_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("close_game_shortcut", if enabled { "1" } else { "0" })
    }

    /// Whether the options for hiding games, collections and library folders are offered — off by
    /// default; what was hidden stays hidden while it is off.
    pub fn hiding_enabled(&self) -> Result<bool> {
        let enabled = self.setting("hiding_enabled")?.as_deref() == Some("1");
        tracing::debug!(enabled, "read hiding_enabled setting");
        Ok(enabled)
    }

    pub fn set_hiding_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("hiding_enabled", if enabled { "1" } else { "0" })
    }

    /// Whether downloads that decanter's closing or a crash stopped carry on
    /// by themselves at the next start — on by default (#1281); off is for a
    /// metered link. A download the user paused never does.
    pub fn resume_downloads_on_start(&self) -> Result<bool> {
        let enabled = self.setting("resume_downloads_on_start")?.as_deref() != Some("0");
        tracing::debug!(enabled, "read resume_downloads_on_start setting");
        Ok(enabled)
    }

    pub fn set_resume_downloads_on_start(&self, enabled: bool) -> Result<()> {
        self.set_setting("resume_downloads_on_start", if enabled { "1" } else { "0" })
    }

    /// Whether a GOG game built with Galaxy gets decanter's local Galaxy service while it runs —
    /// on by default, since it is what records its achievements and stats; off is the kill
    /// switch for a game the service breaks, or for a real Galaxy client on the same machine.
    pub fn galaxy_service_enabled(&self) -> Result<bool> {
        let enabled = self.setting("galaxy_service_enabled")?.as_deref() != Some("0");
        tracing::debug!(enabled, "read galaxy_service_enabled setting");
        Ok(enabled)
    }

    pub fn set_galaxy_service_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("galaxy_service_enabled", if enabled { "1" } else { "0" })
    }

    /// Whether local achievements and stats are meant to be uploaded to GOG — off by default,
    /// since an unlock made public cannot be taken back. Nothing reads it yet (decision #1512):
    /// the upload does not exist.
    pub fn galaxy_upload_enabled(&self) -> Result<bool> {
        let enabled = self.setting("galaxy_upload_enabled")?.as_deref() == Some("1");
        tracing::debug!(enabled, "read galaxy_upload_enabled setting");
        Ok(enabled)
    }

    pub fn set_galaxy_upload_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("galaxy_upload_enabled", if enabled { "1" } else { "0" })
    }

    /// Whether the person behind `profile_id` accepted the risk notice that comes before the first
    /// Amazon Games login. Per profile because the login that would give an account id comes after it.
    pub fn amazon_consent(&self, profile_id: &str) -> Result<bool> {
        Ok(self.setting(&amazon_consent_key(profile_id))?.as_deref() == Some("1"))
    }

    pub fn set_amazon_consent(&self, profile_id: &str, accepted: bool) -> Result<()> {
        let key = amazon_consent_key(profile_id);
        if accepted {
            self.set_setting(&key, "1")
        } else {
            self.delete_setting(&key)
        }
    }

    /// Whether the person behind `profile_id` accepted the risk notice that comes before the first
    /// Epic Games login, per profile for the same reason as [`Db::amazon_consent`].
    pub fn epic_consent(&self, profile_id: &str) -> Result<bool> {
        Ok(self.setting(&epic_consent_key(profile_id))?.as_deref() == Some("1"))
    }

    pub fn set_epic_consent(&self, profile_id: &str, accepted: bool) -> Result<()> {
        let key = epic_consent_key(profile_id);
        if accepted {
            self.set_setting(&key, "1")
        } else {
            self.delete_setting(&key)
        }
    }

    /// The Proton build to launch with when a game has no per-game choice
    /// of its own — a bare name from `decanter_runtime::runner::status`, or
    /// `None` for `decanter_runtime::Proton::Latest`.
    pub fn default_proton(&self) -> Result<Option<String>> {
        let proton = self.setting("default_proton")?;
        tracing::debug!(proton = proton.as_deref(), "read default_proton setting");
        Ok(proton)
    }

    pub fn set_default_proton(&self, proton: Option<&str>) -> Result<()> {
        match proton {
            Some(name) => self.set_setting("default_proton", name),
            None => self.delete_setting("default_proton"),
        }
    }

    /// Whether this library's psport follows every master commit, built
    /// locally, rather than the tagged releases its CI publishes prebuilt —
    /// off by default, since a release is the build upstream vouches for.
    pub fn psport_testing(&self) -> Result<bool> {
        let testing = self.setting("psport_channel")?.as_deref() == Some("testing");
        tracing::debug!(testing, "read psport_channel setting");
        Ok(testing)
    }

    pub fn set_psport_testing(&self, testing: bool) -> Result<()> {
        self.set_setting("psport_channel", if testing { "testing" } else { "release" })
    }

    /// Whether the Raven section is shown — off by default, since Raven is an
    /// experimental runtime that the player builds here only after asking for it.
    pub fn raven_enabled(&self) -> Result<bool> {
        let enabled = self.setting("raven_enabled")?.as_deref() == Some("1");
        tracing::debug!(enabled, "read raven_enabled setting");
        Ok(enabled)
    }

    pub fn set_raven_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("raven_enabled", if enabled { "1" } else { "0" })
    }

    /// Whether this library's Raven is built here from a commit of its main
    /// branch, rather than the nightly its project publishes prebuilt — off
    /// by default, since the nightly needs no toolchain and no compilation.
    pub fn raven_testing(&self) -> Result<bool> {
        let testing = self.setting("raven_channel")?.as_deref() == Some("testing");
        tracing::debug!(testing, "read raven_channel setting");
        Ok(testing)
    }

    pub fn set_raven_testing(&self, testing: bool) -> Result<()> {
        self.set_setting("raven_channel", if testing { "testing" } else { "release" })
    }

    /// Whether decanter and psport gather their logs in the debug log folder.
    /// The app's own session log follows it from the next start, since the
    /// log is set up before the window.
    pub fn debug_mode(&self) -> Result<bool> {
        let enabled = self.setting("debug_mode")?.as_deref() == Some("1");
        tracing::debug!(enabled, "read debug_mode setting");
        Ok(enabled)
    }

    pub fn set_debug_mode(&self, enabled: bool) -> Result<()> {
        self.set_setting("debug_mode", if enabled { "1" } else { "0" })
    }

    /// The folder debug logs go to, already checked when it was picked; `None`
    /// for the default inside the library.
    pub fn debug_log_dir(&self) -> Result<Option<String>> {
        let dir = self.setting("debug_log_dir")?;
        tracing::debug!(dir = dir.as_deref(), "read debug_log_dir setting");
        Ok(dir)
    }

    pub fn set_debug_log_dir(&self, dir: Option<&str>) -> Result<()> {
        match dir {
            Some(path) => self.set_setting("debug_log_dir", path),
            None => self.delete_setting("debug_log_dir"),
        }
    }

    /// The UI language's code (`es`, `en`), or `None` to follow the system
    /// locale.
    pub fn language(&self) -> Result<Option<String>> {
        let language = self.setting("language")?;
        tracing::debug!(language = language.as_deref(), "read language setting");
        Ok(language)
    }

    pub fn set_language(&self, language: Option<&str>) -> Result<()> {
        match language {
            Some(code) => self.set_setting("language", code),
            None => self.delete_setting("language"),
        }
    }

    /// The uuid gpui reports for the display decanter's windows open on, or
    /// `None` to let the system place them.
    pub fn window_display(&self) -> Result<Option<String>> {
        let uuid = self.setting("window_display")?;
        tracing::debug!(uuid = uuid.as_deref(), "read window_display setting");
        Ok(uuid)
    }

    pub fn set_window_display(&self, display: Option<&str>) -> Result<()> {
        match display {
            Some(uuid) => self.set_setting("window_display", uuid),
            None => self.delete_setting("window_display"),
        }
    }

    /// The connector name (`DP-3`) of the output KWin opens decanter's
    /// windows on in a KDE Wayland session, where gpui can't pick one, or
    /// `None` to leave them where KWin puts them.
    pub fn window_output(&self) -> Result<Option<String>> {
        let output = self.setting("window_output")?;
        tracing::debug!(output = output.as_deref(), "read window_output setting");
        Ok(output)
    }

    pub fn set_window_output(&self, output: Option<&str>) -> Result<()> {
        match output {
            Some(name) => self.set_setting("window_output", name),
            None => self.delete_setting("window_output"),
        }
    }

    /// Arbitrary key/value storage — one-off flags and view state that
    /// don't warrant a table of their own (see [`crate::adopt`] and
    /// [`crate::profiles`] for two callers).
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        // Called from several other Db methods on essentially every
        // operation (active profile, close_to_tray, default_proton, ...),
        // so this alone would flood debug level — trace instead.
        let value = self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", params![key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(Error::from)?;
        tracing::trace!(key, found = value.is_some(), "read setting");
        Ok(value)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        tracing::debug!(key, value, "set setting");
        Ok(())
    }

    /// Reverts a setting to unset, distinct from setting it to an empty
    /// string — needed wherever `None` means "use the built-in default"
    /// rather than "the empty string".
    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        tracing::debug!(key, "deleted setting");
        Ok(())
    }
}

fn amazon_consent_key(profile_id: &str) -> String {
    format!("amazon_consent:{profile_id}")
}

fn epic_consent_key(profile_id: &str) -> String {
    format!("epic_consent:{profile_id}")
}
