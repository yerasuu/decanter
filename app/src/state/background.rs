//! State written by the long-running background jobs — installs and the
//! Play/Stop watch loop. Owned by the app, not by whichever view rendered
//! the button that started the job, so the job outlives that view.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::SystemTime;

use decanter_ps::process::Job;
use gpui::{Context, Entity};

use crate::i18n::Text;

/// One download per product and account: the same game owned on two
/// accounts downloads into two staging folders, so it has two rows too.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DownloadKey {
    pub account_id: String,
    pub product_id: String,
}

impl DownloadKey {
    pub fn new(account_id: &str, product_id: &str) -> Self {
        Self {
            account_id: account_id.to_owned(),
            product_id: product_id.to_owned(),
        }
    }

    pub fn is(&self, account_id: &str, product_id: &str) -> bool {
        self.account_id == account_id && self.product_id == product_id
    }

    /// For element ids, which want one string.
    pub fn id(&self) -> String {
        format!("{}-{}", self.account_id, self.product_id)
    }
}

/// What a download is for, so Descargas can tell an update from a first
/// install of the same game.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DownloadKind {
    Install,
    Dlc,
    Update,
    BranchSwitch,
    Rollback,
    Repair,
    /// Another language's files for a game already installed.
    Language,
}

#[derive(Clone, PartialEq)]
pub struct Download {
    pub title: String,
    pub kind: DownloadKind,
    /// Which run owns the row, so a run that ends after a newer one of the
    /// same key started (which stops it) leaves the newer one's row alone.
    pub run: u64,
    pub status: InstallStatus,
    /// The library folder it downloads into, once known: Almacenamiento
    /// lists it there, and an unplugged one coming back resumes it.
    pub root: Option<PathBuf>,
    /// What GOG's new build kept of this download, when it published one while the download was
    /// stopped.
    pub reused: Option<decanter_gog::BuildSwitch>,
}

/// A finished download that had been resumed after an unclean stop, for Descargas to offer verifying
/// the files.
#[derive(Clone, PartialEq)]
pub struct VerifyOffer {
    pub key: DownloadKey,
    pub title: String,
}

#[derive(Clone, PartialEq)]
pub enum InstallStatus {
    /// Enqueued, but no bytes have moved yet — another download is ahead
    /// of this one (one runs at a time), or its depot manifest is still
    /// being resolved.
    Queued,
    Installing {
        current_file: String,
        bytes_downloaded: u64,
        total_bytes: Option<u64>,
        bytes_per_second: f64,
    },
    /// Asked to stop; the row goes once the transfer has stopped and its
    /// staging is gone. Keeps what had landed for the user to see meanwhile.
    Cancelling {
        bytes_downloaded: u64,
    },
    /// Stopped with its data kept in the library's `downloading/`; a later
    /// install of it carries on from `bytes_done`.
    Paused {
        reason: decanter_gog::PauseReason,
        /// For a full disk, how much it needed.
        room: Option<decanter_gog::Room>,
        bytes_done: u64,
        total_bytes: Option<u64>,
        /// When it stopped, for the notice on downloads left paused for long.
        since: Option<SystemTime>,
    },
    /// Another decanter process (the CLI) holds its journal and runs it;
    /// this one can only show how far it had got.
    Elsewhere {
        bytes_done: u64,
        total_bytes: u64,
    },
    Failed(Text),
}

impl InstallStatus {
    /// `0.0`–`1.0`, or `None` while the total is still unknown.
    pub fn fraction(&self) -> Option<f64> {
        match self {
            InstallStatus::Installing {
                bytes_downloaded,
                total_bytes: Some(total),
                ..
            }
            | InstallStatus::Paused {
                bytes_done: bytes_downloaded,
                total_bytes: Some(total),
                ..
            } if *total > 0 => Some((*bytes_downloaded as f64 / *total as f64).clamp(0.0, 1.0)),
            InstallStatus::Elsewhere {
                bytes_done,
                total_bytes,
            } if *total_bytes > 0 => Some((*bytes_done as f64 / *total_bytes as f64).clamp(0.0, 1.0)),
            _ => None,
        }
    }

    /// What a cancel would delete, as far as the progress reported knows.
    pub const fn bytes_downloaded(&self) -> u64 {
        match self {
            InstallStatus::Installing { bytes_downloaded, .. }
            | InstallStatus::Cancelling { bytes_downloaded }
            | InstallStatus::Paused {
                bytes_done: bytes_downloaded,
                ..
            }
            | InstallStatus::Elsewhere {
                bytes_done: bytes_downloaded,
                ..
            } => *bytes_downloaded,
            InstallStatus::Queued | InstallStatus::Failed(_) => 0,
        }
    }

    /// Queued, downloading or stopping. A failure has settled back to what
    /// was there before, and a paused download moves no bytes, so another
    /// install of it can start; nor does this process run one elsewhere.
    pub const fn is_live(&self) -> bool {
        !matches!(
            self,
            InstallStatus::Failed(_) | InstallStatus::Paused { .. } | InstallStatus::Elsewhere { .. }
        )
    }
}

#[derive(Default)]
pub struct Background {
    /// Game ids this process is running; [`Background::is_running`] is what tells whether a game
    /// is being played. By game id, not prefix: a prefix belongs to exactly one (profile, game).
    pub running: HashSet<String>,
    /// Of `running`, the Steam entries Steam was asked to start whose game
    /// has not shown up yet.
    pub starting: HashSet<String>,
    /// The games another decanter process plays (a Steam shortcut's), which
    /// [`crate::running::watch`] keeps, with whose each is: only that account's session can be stopped.
    pub elsewhere: HashSet<DownloadKey>,
    /// The latest run of each game, finished ones included, for its log.
    pub runs: HashMap<String, Entity<Job>>,
    /// Every GOG download in flight (installs, DLC, updates, branch and
    /// build switches, repairs) and the failures not yet dismissed.
    pub installing: HashMap<DownloadKey, Download>,
    /// Installed Epic DLC whose last update check found a newer build, until it is installed again
    /// or uninstalled. Kept in memory: the check is a network call the detail pane must not make.
    pub outdated_epic_dlcs: HashSet<DownloadKey>,
    /// Games whose saves exist in two versions, with and without mods, until the player chooses one in
    /// the Mods tab; found by a launch or by that tab, since comparing them reads the disk.
    pub differing_saves: HashSet<DownloadKey>,
    /// The download whose Cancelar was pressed and now waits for the user
    /// to confirm deleting what it downloaded (#1133). One at a time, and
    /// shared, so Descargas and the game's own page ask the same question.
    pub cancel_confirm: Option<DownloadKey>,
    /// Downloads resumed from a journal that ended without a pause, until they finish or are
    /// cancelled: their bytes passed through a crash, so verifying them is offered at the end.
    pub unclean_resumes: HashSet<DownloadKey>,
    pub verify_offers: Vec<VerifyOffer>,
    /// Bumped after a play session's duration is written to the playtime
    /// table, so the detail pane's stat re-reads it.
    pub playtime_generation: u32,
    /// Bumped whenever favourites or collections change. Both the sidebar
    /// shelves and the cover browser group by them, and either can be
    /// edited from the other's context menu or from the detail pane — so
    /// one shared counter, not one per view, or a star set in one place
    /// leaves the others showing stale shelves.
    pub organisation: u32,
}

impl Background {
    /// Whether any decanter process plays `game_id`, whichever account's copy it is: two may share
    /// the installed files.
    pub fn is_running(&self, game_id: &str) -> bool {
        self.running.contains(game_id) || self.elsewhere.iter().any(|key| key.product_id == game_id)
    }

    pub fn is_any_running(&self) -> bool {
        !self.running.is_empty() || !self.elsewhere.is_empty()
    }

    /// Whose session a stop of `account_id`'s `game_id` ends: another account's when only that one
    /// is played, elsewhere, since both copies then show it running.
    pub fn player(&self, account_id: &str, game_id: &str) -> Option<&str> {
        if self.running.contains(game_id) || self.elsewhere.iter().any(|key| key.is(account_id, game_id)) {
            return None;
        }
        self.elsewhere
            .iter()
            .find(|key| key.product_id == game_id)
            .map(|key| key.account_id.as_str())
    }

    pub fn status(&self, account_id: &str, product_id: &str) -> Option<&InstallStatus> {
        self.installing
            .iter()
            .find(|(key, _)| key.is(account_id, product_id))
            .map(|(_, download)| &download.status)
    }

    pub fn set_differing_saves(&mut self, account_id: &str, game_id: &str, differ: bool, cx: &mut Context<Self>) {
        let key = DownloadKey::new(account_id, game_id);
        let has_changed = if differ {
            self.differing_saves.insert(key)
        } else {
            self.differing_saves.remove(&key)
        };
        if has_changed {
            cx.notify();
        }
    }

    /// The games other decanter processes play now. One that ended there wrote its playtime, so the
    /// detail pane's stat reads it again.
    pub fn set_elsewhere(&mut self, elsewhere: HashSet<DownloadKey>, cx: &mut Context<Self>) {
        if self.elsewhere == elsewhere {
            return;
        }
        if !self.elsewhere.is_subset(&elsewhere) {
            self.playtime_generation = self.playtime_generation.wrapping_add(1);
        }
        self.elsewhere = elsewhere;
        cx.notify();
    }

    /// Nudges every view that groups by favourites or collections into
    /// re-reading them.
    pub fn bump_organisation(&mut self, cx: &mut Context<Self>) {
        self.organisation = self.organisation.wrapping_add(1);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elsewhere(account_id: &str) -> Background {
        Background {
            elsewhere: HashSet::from([DownloadKey::new(account_id, "game")]),
            ..Background::default()
        }
    }

    #[test]
    fn a_game_played_elsewhere_is_stopped_as_the_account_that_plays_it() {
        let background = elsewhere("theirs");
        assert!(background.is_running("game"));
        assert_eq!(background.player("mine", "game"), Some("theirs"));
        assert_eq!(background.player("theirs", "game"), None);
        assert_eq!(background.player("mine", "other"), None);
    }

    #[test]
    fn a_game_this_process_plays_is_stopped_before_another_accounts() {
        let mut background = elsewhere("theirs");
        background.running.insert("game".to_owned());
        assert_eq!(background.player("mine", "game"), None);
        background.running.remove("game");
        assert!(background.is_running("game"));
    }
}
