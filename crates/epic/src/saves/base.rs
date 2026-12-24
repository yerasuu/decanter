// SPDX-License-Identifier: GPL-3.0-or-later
//! What the last sync left on each side, which is all that tells which one changed since: a snapshot is
//! named by the clock of the device that uploaded it and a local file is timed by this one's, and the
//! two need not agree.

use std::collections::BTreeMap;
use std::path::Path;

use decanter_core::{Db, Storefront, SyncedSave, SyncedSaves};

use super::folder::Scan;
use super::remote::SnapshotEntry;
use super::{SaveTarget, SaveVerdict};

/// The time of each file the catalog's filters keep, by its path below the save folder.
pub(super) type LocalState = BTreeMap<String, i64>;

pub(super) enum Base {
    /// Never synced, or not with this folder: everything counts as changed.
    Unknown,
    /// The last sync was of a decanter that kept nothing but its instant, by this device's clock. That
    /// may be off from the one a snapshot is named by, so it only tells a snapshot apart as the newer.
    Instant(i64),
    Synced {
        snapshot: String,
        local: LocalState,
    },
}

impl Base {
    /// [`Base::Unknown`] too when the library's database can't be read.
    pub(super) fn load(target: SaveTarget<'_>, last_sync: Option<i64>) -> Self {
        let Some(instant) = last_sync else {
            return Self::Unknown;
        };
        Db::open_active()
            .and_then(|db| Self::read(&db, target, instant))
            .unwrap_or_else(|err| {
                tracing::warn!(app_name = target.app_name, error = %err, "cannot read what the last epic cloud saves sync left, taking both sides as changed");
                Self::Unknown
            })
    }

    fn read(db: &Db, target: SaveTarget<'_>, instant: i64) -> decanter_core::Result<Self> {
        let Some(synced) = db.synced_saves(target.account_id, Storefront::EpicGames, target.app_name)? else {
            return Ok(Self::Instant(instant));
        };
        if Path::new(&synced.folder) != target.folder.path() {
            tracing::info!(
                app_name = target.app_name,
                synced = synced.folder,
                folder = %target.folder.path().display(),
                "the last epic cloud saves sync was with another folder"
            );
            return Ok(Self::Unknown);
        }
        let Some(snapshot) = synced.files.first().map(|file| file.cloud_hash.clone()) else {
            return Ok(Self::Unknown);
        };
        let local = synced
            .files
            .into_iter()
            .map(|file| (file.path, file.local_modified))
            .collect();
        Ok(Self::Synced { snapshot, local })
    }

    /// Which side changed since the last sync. [`SaveVerdict::Conflict`] also stands for not knowing,
    /// which only comparing the contents settles.
    pub(super) fn verdict(&self, newest: Option<&SnapshotEntry>, scan: &Scan) -> SaveVerdict {
        let (newest, local_newest) = match (newest, scan.newest) {
            (None, None) => return SaveVerdict::NoSaves,
            (Some(_), None) => return SaveVerdict::RemoteOnly,
            (None, Some(_)) => return SaveVerdict::LocalOnly,
            (Some(newest), Some(local_newest)) => (newest, local_newest),
        };
        match self {
            Self::Instant(synced) if newest.time > *synced && local_newest <= *synced => SaveVerdict::RemoteNewer,
            Self::Unknown | Self::Instant(_) => SaveVerdict::Conflict,
            Self::Synced { snapshot, local } => match (*snapshot != newest.name, *local != scan.state()) {
                (false, false) => SaveVerdict::SameAge,
                (true, false) => SaveVerdict::RemoteNewer,
                (false, true) => SaveVerdict::LocalNewer,
                (true, true) => SaveVerdict::Conflict,
            },
        }
    }
}

/// Replaces what was kept of the game's last sync. Failing only leaves an older one to compare with, by
/// which more reads as changed, never less.
pub(super) fn keep(target: SaveTarget<'_>, snapshot: &str, local: LocalState) {
    if let Err(err) = Db::open_active().and_then(|db| write(&db, target, snapshot, local)) {
        tracing::warn!(app_name = target.app_name, error = %err, "cannot record what this epic cloud saves sync left, the next one compares with an earlier one");
    }
}

fn write(db: &Db, target: SaveTarget<'_>, snapshot: &str, local: LocalState) -> decanter_core::Result<()> {
    let files = local
        .into_iter()
        .map(|(path, local_modified)| SyncedSave {
            path,
            local_modified,
            cloud_hash: snapshot.to_owned(),
            cloud_modified: None,
        })
        .collect();
    let folder = target.folder.path().display().to_string();
    db.record_synced_saves(
        target.account_id,
        Storefront::EpicGames,
        target.app_name,
        &SyncedSaves { folder, files },
    )
}

#[cfg(test)]
mod tests {
    use super::super::folder::tests::{folder, scan_of};
    use super::*;

    fn snapshot(time: i64) -> SnapshotEntry {
        SnapshotEntry {
            name: format!("{time}.manifest"),
            prefix: "a/b/App".to_owned(),
            time,
            uploaded: None,
            link: None,
        }
    }

    /// The last sync was at 100 by the clock snapshots are named by, and this device's, 1000 seconds
    /// ahead, recorded 1100.
    #[test]
    fn a_clock_off_from_another_devices_supersedes_no_save() -> anyhow::Result<()> {
        const RECORDED: i64 = 1100;
        let base = std::env::temp_dir().join(format!("decanter-epic-clock-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let db = Db::open(base.join("decanter.db"))?;
        let (synced_folder, other_folder) = (folder(&base.join("saves")), folder(&base.join("other")));
        let target = SaveTarget::new("1", "App", &synced_folder)?;
        let elsewhere = SaveTarget::new("1", "App", &other_folder)?;
        let before = scan_of(&[("slot.sav", 1050)]);
        let unrecorded = Base::read(&db, target, RECORDED)?;
        write(&db, target, "100.manifest", before.state())?;
        let recorded = Base::read(&db, target, RECORDED)?;
        let moved = Base::read(&db, elsewhere, RECORDED)?;
        std::fs::remove_dir_all(&base)?;

        let (own, others) = (snapshot(100), snapshot(150));
        let played = scan_of(&[("slot.sav", 1200)]);
        // Another device uploaded at 150, which the instant alone reads as before the last sync.
        assert_eq!(recorded.verdict(Some(&others), &played), SaveVerdict::Conflict);
        assert_eq!(recorded.verdict(Some(&others), &before), SaveVerdict::RemoteNewer);
        // The clock was put right before playing, so the save's time is before the last sync's.
        let put_right = scan_of(&[("slot.sav", 500)]);
        assert_eq!(recorded.verdict(Some(&own), &put_right), SaveVerdict::LocalNewer);
        assert_eq!(recorded.verdict(Some(&own), &before), SaveVerdict::SameAge);
        for unknown in [unrecorded, moved] {
            for snapshot in [&own, &others] {
                assert_eq!(unknown.verdict(Some(snapshot), &played), SaveVerdict::Conflict);
            }
        }
        Ok(())
    }

    #[test]
    fn a_side_with_no_save_loses_nothing_to_the_other() {
        let (some, none) = (scan_of(&[("slot.sav", 10)]), scan_of(&[]));
        for base in [Base::Unknown, Base::Instant(100)] {
            assert_eq!(base.verdict(None, &none), SaveVerdict::NoSaves);
            assert_eq!(base.verdict(None, &some), SaveVerdict::LocalOnly);
            assert_eq!(base.verdict(Some(&snapshot(10)), &none), SaveVerdict::RemoteOnly);
        }
        assert_eq!(
            Base::Instant(100).verdict(Some(&snapshot(200)), &some),
            SaveVerdict::RemoteNewer
        );
    }
}
