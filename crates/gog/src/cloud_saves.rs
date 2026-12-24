// SPDX-License-Identifier: GPL-3.0-or-later
//! Syncing a save folder the user chose against the game's GOG cloud storage.
//!
//! GOG documents none of it; `docs/gog-cloud-saves-behaviour-spec.md` records what the service
//! does and states the design followed here (its section 4): what changed is told by comparing both
//! sides with what the last sync left alike, never by a clock, since this device's and GOG's need not
//! agree; every path is decided before anything moves, and a conflict on any path moves nothing at
//! all. Which contents were already compared is kept too, and only saves downloading them again.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use core::time::Duration;

use anyhow::Context as _;
use decanter_core::secrets::Secret;
use decanter_core::{ComparedSave, Db, Storefront, SyncedSave, SyncedSaves, platform};
use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};
use jiff::Timestamp;
use tokio::fs as async_fs;
use tokio::task::spawn_blocking;

use crate::api::client::{Bucket, CloudObject, Error, Sessionless, Token};
use crate::{depot, session};

pub type Result<T> = core::result::Result<T, anyhow::Error>;

/// What the listing holds for a file Galaxy deleted. Compared as given and never computed, since
/// how GOG produces it is unknown (spec 2.5).
const TOMBSTONE: &str = "aadd86936a80ee8a369579c3926f1b3c";

/// The location bucket names take when a game declares none.
const DEFAULT_LOCATION: &str = "__default";

/// Marks a download being written; the scan skips such files, and cloud names ending in it are
/// refused so that a synced file can never be mistaken for one.
const PARTIAL_SUFFIX: &str = ".decanter-partial";

/// The download's own cap, for every save body held in memory: read, gzipped or inflated.
const MAX_SAVE_FILE: usize = 256 << 20;

/// Level 6 with a zero header time makes the gzip of unchanged content byte-identical on every
/// upload, so that its md5 matches what the listing reports for it (spec 2.3).
const GZIP_LEVEL: u32 = 6;

/// What a download has already proved equal, by cloud name, so that it is asked for once: an object
/// Galaxy wrote never hashes like decanter's own gzip of the same content. Kept in the database
/// between runs, and only ever saves a download: without it the content is compared again.
#[derive(Default)]
struct Verified {
    known: HashMap<String, Equal>,
    /// Names proved equal since the load.
    fresh: BTreeSet<String>,
}

/// The two sides of one comparison. The listed time is part of it so that an answer never outlives
/// the upload it was read from.
struct Equal {
    cloud_hash: String,
    listed: Timestamp,
    local_hash: String,
    /// The file's own time, as the download gave it.
    modified: Option<Timestamp>,
}

impl Verified {
    /// Nothing when the library's database can't be read.
    fn load(account_id: &str, product_id: &str) -> Self {
        Db::open_active()
            .and_then(|db| Self::read(&db, account_id, product_id))
            .inspect_err(|err| {
                tracing::warn!(product_id, error = %err, "cannot read which cloud saves were compared, comparing them again");
            })
            .unwrap_or_default()
    }

    fn save(&self, account_id: &str, product_id: &str) {
        if self.fresh.is_empty() {
            return;
        }
        if let Err(err) = Db::open_active().and_then(|db| self.write(&db, account_id, product_id)) {
            tracing::warn!(product_id, error = %err, "cannot record which cloud saves were compared, the next sync compares them again");
        }
    }

    fn read(db: &Db, account_id: &str, product_id: &str) -> decanter_core::Result<Self> {
        let saves = db.compared_saves(account_id, Storefront::Gog, product_id)?;
        let mut known = HashMap::with_capacity(saves.len());
        for save in saves {
            let modified = save.file_modified.map(|time| time.parse()).transpose();
            let (Ok(listed), Ok(modified)) = (save.cloud_modified.parse(), modified) else {
                tracing::warn!(
                    product_id,
                    name = save.name,
                    "a compared cloud save has an unreadable time, ignoring it"
                );
                continue;
            };
            known.insert(
                save.name,
                Equal {
                    cloud_hash: save.cloud_hash,
                    listed,
                    local_hash: save.local_hash,
                    modified,
                },
            );
        }
        Ok(Self {
            known,
            fresh: BTreeSet::new(),
        })
    }

    fn write(&self, db: &Db, account_id: &str, product_id: &str) -> decanter_core::Result<()> {
        let saves: Vec<_> = self
            .fresh
            .iter()
            .filter_map(|name| {
                self.known.get(name).map(|equal| ComparedSave {
                    name: name.clone(),
                    cloud_hash: equal.cloud_hash.clone(),
                    cloud_modified: equal.listed.to_string(),
                    local_hash: equal.local_hash.clone(),
                    file_modified: equal.modified.map(|time| time.to_string()),
                })
            })
            .collect();
        db.record_compared_saves(account_id, Storefront::Gog, product_id, &saves)
    }

    /// The file's own time, only while neither side changed since they were compared.
    fn get(&self, remote: &Remote, local_hash: &str) -> Option<Option<Timestamp>> {
        self.known
            .get(&remote.name)
            .filter(|equal| {
                remote.hash.as_ref() == Some(&equal.cloud_hash)
                    && remote.modified == Some(equal.listed)
                    && equal.local_hash == local_hash
            })
            .map(|equal| equal.modified)
    }

    /// Not kept when the listing gave no hash or no readable time, which leave a later upload
    /// nothing to be told apart by.
    fn insert(&mut self, remote: &Remote, local_hash: String, modified: Option<Timestamp>) {
        if let (Some(cloud_hash), Some(listed)) = (remote.hash.clone(), remote.modified) {
            self.known.insert(
                remote.name.clone(),
                Equal {
                    cloud_hash,
                    listed,
                    local_hash,
                    modified,
                },
            );
            self.fresh.insert(remote.name.clone());
        }
    }
}

/// One save as a sync left it, alike on both sides.
struct Agreed {
    /// The local file's own time, in Unix seconds.
    modified: i64,
    cloud_hash: String,
    /// `None` for an upload of that same sync, whose time GOG doesn't answer with; the next sync
    /// fills it in.
    listed: Option<Timestamp>,
}

/// By path below the save folder.
type Alike = BTreeMap<String, Agreed>;

impl Agreed {
    /// `None` when the listing gave no hash, which leaves a later upload nothing to be told apart by.
    fn with(remote: &Remote, modified: i64) -> Option<Self> {
        Some(Self {
            modified,
            cloud_hash: remote.hash.clone()?,
            listed: remote.modified,
        })
    }

    fn is_cloud(&self, remote: &Remote) -> bool {
        remote.hash.as_ref() == Some(&self.cloud_hash) && (self.listed.is_none() || self.listed == remote.modified)
    }
}

/// What the two sides are compared with to tell which one changed. A save is deleted on one side only
/// when it is known here and the other side still is as it was.
enum Base {
    /// Never synced, or not with this folder: everything counts as changed.
    Unknown,
    /// The last sync was of a decanter that kept nothing but its instant, by this device's clock.
    /// That may be off from GOG's, so it can only tell a cloud save apart as the newer one.
    Instant(i64),
    Synced(Alike),
}

impl Base {
    /// [`Base::Unknown`] too when the library's database can't be read.
    fn load(account_id: &str, product_id: &str, root: &Path, last_sync: Option<i64>) -> Self {
        let Some(instant) = last_sync else {
            return Self::Unknown;
        };
        Db::open_active()
            .and_then(|db| Self::read(&db, account_id, product_id, root, instant))
            .unwrap_or_else(|err| {
                tracing::warn!(product_id, error = %err, "cannot read what the last cloud saves sync left, deleting nothing in this one");
                Self::Unknown
            })
    }

    fn read(db: &Db, account_id: &str, product_id: &str, root: &Path, instant: i64) -> decanter_core::Result<Self> {
        let Some(synced) = db.synced_saves(account_id, Storefront::Gog, product_id)? else {
            return Ok(Self::Instant(instant));
        };
        if Path::new(&synced.folder) != root {
            tracing::info!(
                product_id,
                synced = synced.folder,
                root = %root.display(),
                "the last cloud saves sync was with another folder, deleting nothing in this one"
            );
            return Ok(Self::Unknown);
        }
        let mut alike = Alike::new();
        for file in synced.files {
            let Ok(listed) = file.cloud_modified.map(|time| time.parse()).transpose() else {
                tracing::warn!(
                    product_id,
                    path = file.path,
                    "a synced cloud save has an unreadable time, ignoring it"
                );
                continue;
            };
            let agreed = Agreed {
                modified: file.local_modified,
                cloud_hash: file.cloud_hash,
                listed,
            };
            alike.insert(file.path, agreed);
        }
        Ok(Self::Synced(alike))
    }

    fn is_local_changed(&self, relative: &str, file: &LocalFile) -> bool {
        match self {
            Self::Unknown => true,
            Self::Instant(synced) => file.modified > *synced,
            Self::Synced(alike) => alike
                .get(relative)
                .is_none_or(|agreed| agreed.modified != file.modified),
        }
    }

    fn is_cloud_changed(&self, relative: &str, remote: &Remote) -> bool {
        match self {
            Self::Unknown => true,
            Self::Instant(synced) => remote.modified.is_none_or(|modified| modified.as_second() > *synced),
            Self::Synced(alike) => alike.get(relative).is_none_or(|agreed| !agreed.is_cloud(remote)),
        }
    }
}

/// Replaces what was kept of the game's last sync. Failing only leaves an older one to compare with,
/// by which more reads as changed, never less.
fn keep(db: &Db, account_id: &str, product_id: &str, root: &Path, alike: Alike) -> decanter_core::Result<()> {
    let files = alike
        .into_iter()
        .map(|(path, agreed)| SyncedSave {
            path,
            local_modified: agreed.modified,
            cloud_hash: agreed.cloud_hash,
            cloud_modified: agreed.listed.map(|time| time.to_string()),
        })
        .collect();
    let folder = root.display().to_string();
    db.record_synced_saves(account_id, Storefront::Gog, product_id, &SyncedSaves { folder, files })
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CloudFile {
    pub relative_path: String,
    pub md5: String,
    pub last_modified: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    Upload,
    Download,
    /// The two sides disagree on a path in a way the last sync cannot settle; nothing was moved.
    Conflict,
    None,
}

/// A direction the user picked to resolve a conflict. Under it nothing is deleted on either side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ForceDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SyncOutcome {
    pub action: SyncAction,
    pub uploaded: usize,
    pub downloaded: usize,
    /// Unix seconds of the sync's start, to be recorded as the game's new `last_sync`; meaningless
    /// on a conflict, which the caller must not record.
    pub last_sync: i64,
}

/// A session scoped to one game build's Galaxy client: the only one its cloud storage and stats
/// answer to.
pub(crate) struct GameToken {
    pub access_token: Secret,
    /// From the exchange's answer: the bucket's path segment.
    pub user_id: String,
    pub client_id: String,
}

/// A game build's own Galaxy client credentials, from its build manifest.
pub(crate) struct BuildClient {
    pub client_id: String,
    pub client_secret: Secret,
}

/// One game's bucket and the client that reaches it, with the product id every log line names.
struct Store<'sync> {
    http: &'sync Sessionless,
    bucket: &'sync Bucket,
    product_id: &'sync str,
}

struct LocalFile {
    path: PathBuf,
    /// Unix seconds, truncated.
    modified: i64,
}

struct Remote {
    name: String,
    hash: Option<String>,
    /// `None` when the listing's time did not parse, which reads as changed.
    modified: Option<Timestamp>,
}

/// The cloud side as the decision reads it, by path below the location name.
struct Cloud {
    files: BTreeMap<String, Remote>,
    /// Paths whose only entry is a tombstone, with that entry's name, so that an upload of them
    /// goes back under the location they came from.
    tombstoned: BTreeMap<String, String>,
    locations: BTreeSet<String>,
    /// GOG answered 404, which it was not seen to do (an empty bucket answers 200 with no
    /// entries): the absence of a file there then says nothing about a deletion.
    is_missing: bool,
}

enum Step<'cloud> {
    Upload {
        relative: String,
        name: String,
    },
    Download {
        relative: String,
        remote: &'cloud Remote,
    },
    DeleteLocal {
        relative: String,
    },
    DeleteCloud {
        relative: String,
        name: &'cloud str,
    },
    /// Equal content whose local time is set to the cloud's, so that it no longer reads as changed.
    Touch {
        relative: String,
        remote: &'cloud Remote,
        modified: SystemTime,
    },
}

enum Plan<'cloud> {
    Steps {
        steps: Vec<Step<'cloud>>,
        /// The saves found alike already, which no step touches.
        alike: Alike,
    },
    Conflict {
        relative: String,
    },
}

/// Syncs `local_root` with the cloud storage of `product_id`'s build for this platform.
///
/// With `force`, every file that differs is sent that way and nothing is deleted. Without it each
/// path goes the way that changed since the last sync with `local_root`, a path only one side still
/// has is deleted on the other when it did not change since then (never when `last_sync`, the
/// instant of that sync, is absent), and a path both sides changed, or that differs with neither having changed, makes the whole sync a
/// [`SyncAction::Conflict`] that moves nothing. The first failure aborts the sync; what already
/// moved stays moved.
///
/// # Errors
///
/// A product id that is not a positive number, the save folder unusable, no stored session or GOG
/// refusing it, GOG unreachable or answering something unreadable at any step, and a save file
/// that cannot be read or written.
#[inline]
pub async fn sync(
    account_id: &str,
    product_id: &str,
    local_root: &Path,
    linked: Option<&Path>,
    last_sync: Option<i64>,
    force: Option<ForceDirection>,
) -> Result<SyncOutcome> {
    let started = Timestamp::now().as_second();
    let game_id = product_id
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .context("GOG product_id must be a positive number")?;
    async_fs::create_dir_all(local_root)
        .await
        .with_context(|| format!("creating the save folder {}", local_root.display()))?;

    let game = game_session(account_id, product_id, game_id).await?;
    let http = Sessionless::new().context("building the GOG HTTP client")?;
    let bucket = Bucket::new(&game.user_id, &game.client_id, game.access_token)
        .map_err(|err| session::failed("GOG cloud saves session is unusable", err))?;

    let Scan { files: local, held, .. } = scan(local_root, linked).await.inspect_err(|err| {
        tracing::error!(product_id, error = %format_args!("{err:#}"), "scanning local save files failed, aborting sync");
    })?;
    let store = Store {
        http: &http,
        bucket: &bucket,
        product_id,
    };
    let mut cloud = list(&store).await?;
    cloud.files.retain(|relative, _| !held.contains(relative));

    let plan = match force {
        Some(direction) => forced(direction, &local, &cloud).await?,
        None => {
            let mut verified = Verified::load(account_id, product_id);
            let base = Base::load(account_id, product_id, local_root, last_sync);
            let plan = decided(&store, &mut verified, &local, &cloud, &base, started).await;
            // Before a failure is passed on, since what was compared until then still holds.
            verified.save(account_id, product_id);
            plan?
        }
    };
    let (steps, mut alike) = match plan {
        Plan::Steps { steps, alike } => (steps, alike),
        Plan::Conflict { relative } => {
            tracing::info!(product_id, relative, "cloud saves conflict, nothing moved");
            return Ok(SyncOutcome {
                action: SyncAction::Conflict,
                uploaded: 0,
                downloaded: 0,
                last_sync: started,
            });
        }
    };

    let moved = run(&store, local_root, steps, &mut alike).await?;
    if moved.is_cloud_changed {
        commit(&store).await;
    }
    if let Err(err) = Db::open_active().and_then(|db| keep(&db, account_id, product_id, local_root, alike)) {
        tracing::warn!(product_id, error = %err, "cannot record what this cloud saves sync left, the next one compares with an earlier one");
    }
    let action = match force {
        Some(ForceDirection::Upload) => SyncAction::Upload,
        Some(ForceDirection::Download) => SyncAction::Download,
        None if moved.is_cloud_changed => SyncAction::Upload,
        None if moved.is_local_changed => SyncAction::Download,
        None => SyncAction::None,
    };
    tracing::info!(
        product_id,
        action = ?action,
        uploaded = moved.uploaded,
        downloaded = moved.downloaded,
        "cloud saves synced"
    );
    Ok(SyncOutcome {
        action,
        uploaded: moved.uploaded,
        downloaded: moved.downloaded,
        last_sync: started,
    })
}

/// The game session for `account_id`'s stored session, held to that same account.
async fn game_session(account_id: &str, product_id: &str, game_id: i64) -> Result<GameToken> {
    let token_failed = |err: &anyhow::Error| {
        let error = format!("{err:#}");
        if err
            .chain()
            .any(|cause| matches!(cause.downcast_ref(), Some(Error::Rejected { .. })))
        {
            tracing::error!(product_id, error, "gog refused a cloud-saves session, aborting sync");
        } else {
            tracing::error!(product_id, error, "gog cloud-saves token request failed, aborting sync");
        }
    };
    let live = session::live_token(account_id).await.inspect_err(token_failed)?;
    let game = match exchange_game_token(&live, game_id).await {
        Ok(game) => game,
        Err(err) => {
            token_failed(&err);
            return Err(anyhow::anyhow!("GOG cloud saves session failed: {err:#}"));
        }
    };
    // Otherwise the bucket of another account would be synced into this one's save folder.
    if game.user_id != live.user_id {
        let err = anyhow::anyhow!("GOG exchanged a cloud saves session for another account");
        token_failed(&err);
        return Err(err);
    }
    Ok(game)
}

/// The Galaxy client of the build decanter selects for `game_id` on this platform.
///
/// # Errors
///
/// GOG listing no build, a manifest naming no client or secret, and GOG's own errors, kept typed
/// in the chain.
pub(crate) async fn resolve_build_client(access_token: &str, game_id: i64) -> Result<BuildClient> {
    let http = Sessionless::new().context("building the GOG HTTP client")?;
    let builds = depot::get_builds(&http, access_token, game_id, platform::game_system())
        .await
        .inspect_err(|err| {
            tracing::error!(game_id, error = %format_args!("{err:#}"), "gog builds lookup failed, aborting cloud saves client resolution");
        })?;
    let build = depot::select_build(&builds).context("GOG listed no build to take a cloud saves client from")?;
    let meta = http.build_meta(access_token, &build.link).await.inspect_err(|err| {
        tracing::error!(game_id, error = %err, "gog build manifest fetch failed, aborting cloud saves client resolution");
    })?;
    let client_id = meta
        .client_id
        .filter(|id| !id.is_empty())
        .context("the build manifest names no Galaxy client")?;
    let client_secret = meta
        .client_secret
        .filter(|secret| !secret.is_empty())
        .map(Secret::from)
        .context("the build manifest has no Galaxy client secret")?;
    Ok(BuildClient {
        client_id,
        client_secret,
    })
}

/// Trades `session` for one scoped to `game_id`'s build client. The account's refresh token is
/// spent without opening a new login session, and nothing of the answer but the game's access
/// token is kept, so `session` stays the one to store.
///
/// # Errors
///
/// As [`resolve_build_client`], and GOG refusing or failing the exchange; every
/// [`crate::api::client::Error`] stays typed in the chain, where callers tell a refusal from GOG
/// being unreachable.
pub(crate) async fn exchange_game_token(session: &Token, game_id: i64) -> Result<GameToken> {
    let build = resolve_build_client(session.access_token.expose(), game_id).await?;
    let http = Sessionless::new()?;
    let game = http
        .game_session(&build.client_id, &build.client_secret, &session.refresh_token)
        .await?;
    Ok(GameToken {
        access_token: game.access_token,
        user_id: game.user_id,
        client_id: build.client_id,
    })
}

/// GOG answered and turned the request down, as opposed to not answering or answering garbage.
const fn is_refusal(err: &Error) -> bool {
    matches!(err, Error::Rejected { .. } | Error::Unavailable { .. })
}

async fn list(store: &Store<'_>) -> Result<Cloud> {
    let &Store {
        http,
        bucket,
        product_id,
    } = store;
    let listing = http.cloud_objects(bucket).await.map_err(|err| {
        if is_refusal(&err) {
            tracing::error!(product_id, error = %err, "gog cloud saves listing request rejected, aborting sync");
        } else {
            tracing::error!(product_id, error = %err, "gog cloud saves listing request failed, aborting sync");
        }
        session::failed("GOG cloud saves listing failed", err)
    })?;
    let mut cloud = Cloud {
        files: BTreeMap::new(),
        tombstoned: BTreeMap::new(),
        locations: BTreeSet::new(),
        is_missing: listing.is_none(),
    };
    let mut refused = 0_usize;
    for CloudObject {
        name,
        hash,
        last_modified,
        ..
    } in listing.into_iter().flatten()
    {
        let Some((location, relative)) =
            split_name(&name).map(|(location, path)| (location.map(str::to_owned), path.to_owned()))
        else {
            refused = refused.saturating_add(1);
            tracing::warn!(product_id, name, "cloud save name is unsafe as a local path, skipped");
            continue;
        };
        cloud.locations.extend(location);
        if hash.as_deref() == Some(TOMBSTONE) {
            cloud.tombstoned.entry(relative).or_insert(name);
            continue;
        }
        if cloud.files.contains_key(&relative) {
            // The folder is synced flat by the path below the location, so two entries, under two
            // locations or one flat and one under a location, would land on one local file.
            tracing::error!(
                product_id,
                relative,
                "gog cloud saves listing request rejected, aborting sync"
            );
            anyhow::bail!("GOG cloud saves listing has {relative} more than once");
        }
        cloud.files.insert(
            relative,
            Remote {
                name,
                hash,
                modified: last_modified,
            },
        );
    }
    if refused > 0 {
        tracing::warn!(product_id, refused, "cloud saves listing has unsafe names, skipped");
    }
    tracing::debug!(
        product_id,
        files = cloud.files.len(),
        tombstones = cloud.tombstoned.len(),
        is_missing = cloud.is_missing,
        "listed cloud saves"
    );
    Ok(cloud)
}

/// A bucket name as `(location, path below it)`, both safe to become a local path, or `None`. A
/// name with no `/` has no location and is its own path: earlier decanter versions synced flat
/// paths, and live buckets hold such entries beside Galaxy's location-qualified ones (spec 6.1).
fn split_name(name: &str) -> Option<(Option<&str>, &str)> {
    let (location, relative) = match name.split_once('/') {
        Some((location, relative)) => (Some(location), relative),
        None => (None, name),
    };
    (location.is_none_or(is_safe_relative) && is_safe_relative(relative) && !relative.ends_with(PARTIAL_SUFFIX))
        .then_some((location, relative))
}

/// A `/`-separated path that stays below the folder it is joined to on every platform: no empty,
/// `.` or `..` segment, nothing absolute, no `\`, NUL or drive prefix in any segment, which Windows
/// would otherwise read as a separator or as a new root.
fn is_safe_relative(path: &str) -> bool {
    let is_drive = |segment: &str| matches!(segment.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | "..") && !is_drive(segment))
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn local_path(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    path.extend(relative.split('/'));
    path
}

struct Scan {
    files: BTreeMap<String, LocalFile>,
    skipped: usize,
    /// Links that are not followed: what they name is neither here nor deleted, so neither side of
    /// them is touched.
    held: BTreeSet<String>,
}

async fn scan(root: &Path, linked: Option<&Path>) -> Result<Scan> {
    let owned = root.to_path_buf();
    let linked = linked.map(Path::to_path_buf);
    let scanned = spawn_blocking(move || scan_blocking(&owned, linked.as_deref()))
        .await
        .context("save scan worker task panicked")?
        .context("scanning the save folder")?;
    if scanned.skipped > 0 {
        tracing::warn!(
            skipped = scanned.skipped,
            "save files whose names cannot be cloud names, skipped"
        );
    }
    if !scanned.held.is_empty() {
        tracing::warn!(
            held = scanned.held.len(),
            "links in the save folder, neither synced nor deleted"
        );
    }
    Ok(scanned)
}

/// Every save below `root` by its `/`-separated path, partial downloads left out. A link counts as
/// the file it names only when that is inside `linked`, the folder a modded game's view points into.
fn scan_blocking(root: &Path, linked: Option<&Path>) -> io::Result<Scan> {
    let linked = linked.and_then(|folder| fs::canonicalize(folder).ok());
    let mut held = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut skipped = 0_usize;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for listed in fs::read_dir(&dir)? {
            let entry = listed?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() && !kind.is_symlink() {
                continue;
            }
            let Some(relative) = relative_name(root, &path) else {
                skipped = skipped.saturating_add(1);
                continue;
            };
            if relative.ends_with(PARTIAL_SUFFIX) {
                continue;
            }
            let metadata = if kind.is_symlink() {
                let target = fs::canonicalize(&path).ok().filter(|target| {
                    linked.as_ref().is_some_and(|folder| target.starts_with(folder)) && target.is_file()
                });
                let Some(target) = target else {
                    held.insert(relative);
                    continue;
                };
                fs::metadata(target)?
            } else {
                entry.metadata()?
            };
            let modified = unix_seconds(metadata.modified()?);
            files.insert(relative, LocalFile { path, modified });
        }
    }
    Ok(Scan { files, skipped, held })
}

fn relative_name(root: &Path, path: &Path) -> Option<String> {
    let segments = path
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|component| match component {
            Component::Normal(segment) => segment.to_str(),
            Component::Prefix(_) | Component::RootDir | Component::CurDir | Component::ParentDir => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let relative = segments.join("/");
    is_safe_relative(&relative).then_some(relative)
}

/// Whole seconds, so that a time compares equal to the same time written with no fraction.
fn unix_seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_secs()).map_or(i64::MIN, |secs| 0_i64.saturating_sub(secs)),
    }
}

fn system_time(unix: i64) -> SystemTime {
    let magnitude = Duration::from_secs(unix.unsigned_abs());
    if unix >= 0 {
        UNIX_EPOCH.checked_add(magnitude)
    } else {
        UNIX_EPOCH.checked_sub(magnitude)
    }
    .unwrap_or(UNIX_EPOCH)
}

/// Every path under a forced direction: whatever differs goes that way, and nothing is deleted.
async fn forced<'cloud>(
    direction: ForceDirection,
    local: &BTreeMap<String, LocalFile>,
    cloud: &'cloud Cloud,
) -> Result<Plan<'cloud>> {
    let mut steps = Vec::new();
    let mut alike = Alike::new();
    match direction {
        ForceDirection::Upload => {
            for (relative, file) in local {
                let listed = cloud.files.get(relative);
                if let Some(remote) = listed
                    && is_same_by_hash(file, remote).await?
                {
                    alike.extend(Agreed::with(remote, file.modified).map(|agreed| (relative.clone(), agreed)));
                    continue;
                }
                steps.push(Step::Upload {
                    relative: relative.clone(),
                    name: upload_name(cloud, relative, listed)?,
                });
            }
        }
        ForceDirection::Download => {
            for (relative, remote) in &cloud.files {
                if let Some(file) = local.get(relative)
                    && is_same_by_hash(file, remote).await?
                {
                    alike.extend(Agreed::with(remote, file.modified).map(|agreed| (relative.clone(), agreed)));
                    continue;
                }
                steps.push(Step::Download {
                    relative: relative.clone(),
                    remote,
                });
            }
        }
    }
    Ok(Plan::Steps { steps, alike })
}

/// Every path decided against `base` (spec 4.3), stopping at the first conflict.
async fn decided<'cloud>(
    store: &Store<'_>,
    verified: &mut Verified,
    local: &BTreeMap<String, LocalFile>,
    cloud: &'cloud Cloud,
    base: &Base,
    started: i64,
) -> Result<Plan<'cloud>> {
    // An emptied or recreated folder (a reset prefix, a move) is not the user deleting every save.
    let base = if local.is_empty() { &Base::Unknown } else { base };
    let is_known = matches!(base, Base::Synced(_));
    let paths: BTreeSet<&String> = local.keys().chain(cloud.files.keys()).collect();
    let mut steps = Vec::new();
    let mut alike = Alike::new();
    for relative in paths {
        let step = match (local.get(relative), cloud.files.get(relative)) {
            (Some(file), None) if base.is_local_changed(relative, file) => Step::Upload {
                relative: relative.clone(),
                name: upload_name(cloud, relative, None)?,
            },
            (Some(_), None) if cloud.is_missing => {
                tracing::warn!(
                    product_id = store.product_id,
                    relative,
                    "cloud saves bucket answered 404, local save the cloud lacks kept"
                );
                continue;
            }
            (Some(_), None) if is_known => Step::DeleteLocal {
                relative: relative.clone(),
            },
            (Some(_), None) => Step::Upload {
                relative: relative.clone(),
                name: upload_name(cloud, relative, None)?,
            },
            (None, Some(remote)) if is_known && !base.is_cloud_changed(relative, remote) => Step::DeleteCloud {
                relative: relative.clone(),
                name: &remote.name,
            },
            (None, Some(remote)) => Step::Download {
                relative: relative.clone(),
                remote,
            },
            (Some(file), Some(remote)) => {
                if is_same_by_hash(file, remote).await? {
                    alike.extend(Agreed::with(remote, file.modified).map(|agreed| (relative.clone(), agreed)));
                    continue;
                }
                match (
                    base.is_local_changed(relative, file),
                    base.is_cloud_changed(relative, remote),
                ) {
                    // By the instant alone a newer cloud save can read as unchanged, and this would
                    // overwrite it.
                    (true, false) if is_known => Step::Upload {
                        relative: relative.clone(),
                        name: remote.name.clone(),
                    },
                    (false, true) => Step::Download {
                        relative: relative.clone(),
                        remote,
                    },
                    (true, true | false) | (false, false) => {
                        let Some(modified) = equal_content(verified, file, remote, download(store, remote)).await?
                        else {
                            return Ok(Plan::Conflict {
                                relative: relative.clone(),
                            });
                        };
                        // With no time from the cloud, the sync's own start keeps the file from
                        // reading as changed next time.
                        Step::Touch {
                            relative: relative.clone(),
                            remote,
                            modified: system_time(modified.map_or(started, Timestamp::as_second)),
                        }
                    }
                }
            }
            (None, None) => continue,
        };
        steps.push(step);
    }
    Ok(Plan::Steps { steps, alike })
}

/// The bucket name a local file goes up as: the name its cloud entry or tombstone already has,
/// flat ones included, else the path under the one location the bucket's qualified names use,
/// `__default` when they use none.
fn upload_name(cloud: &Cloud, relative: &str, remote: Option<&Remote>) -> Result<String> {
    if let Some(name) = remote
        .map(|listed| &listed.name)
        .or_else(|| cloud.tombstoned.get(relative))
    {
        return Ok(name.clone());
    }
    let mut locations = cloud.locations.iter();
    match (locations.next(), locations.next()) {
        (None, _) => Ok(format!("{DEFAULT_LOCATION}/{relative}")),
        (Some(location), None) => Ok(format!("{location}/{relative}")),
        (Some(_), Some(_)) => anyhow::bail!(
            "the cloud saves bucket uses several locations, so the one for the new save {relative} is unknown"
        ),
    }
}

/// Only true for an object decanter's own encoder wrote; a `false` says nothing about the content
/// (spec 2.3).
async fn is_same_by_hash(file: &LocalFile, remote: &Remote) -> Result<bool> {
    let Some(hash) = remote.hash.as_deref() else {
        return Ok(false);
    };
    let path = file.path.clone();
    let gzipped = blocking(move || {
        let (body, _) = read_local(&path)?;
        gzip(&body)
    })
        .await
        .inspect_err(|err| {
            tracing::error!(path = %file.path.display(), error = %format_args!("{err:#}"), "reading save file to upload failed, aborting sync");
        })
        .with_context(|| format!("reading the save file {}", file.path.display()))?;
    Ok(format!("{:x}", md5::compute(&gzipped)) == hash)
}

/// Compares `file` with `remote` byte for byte, running `fetch` to download it unless the same pair
/// is already in `verified`: `Some` with the cloud's recorded time (`None` when it has none) when
/// they are equal, `None` when they differ.
async fn equal_content(
    verified: &mut Verified,
    file: &LocalFile,
    remote: &Remote,
    fetch: impl Future<Output = Result<(Vec<u8>, Option<Timestamp>)>>,
) -> Result<Option<Option<Timestamp>>> {
    let path = file.path.clone();
    let (local, local_hash) = blocking(move || {
        let (body, _) = read_local(&path)?;
        let hash = format!("{:x}", md5::compute(gzip(&body)?));
        Ok((body, hash))
    })
    .await
    .inspect_err(|err| {
        tracing::error!(path = %file.path.display(), error = %format_args!("{err:#}"), "reading save file to upload failed, aborting sync");
    })
    .with_context(|| format!("reading the save file {}", file.path.display()))?;
    if let Some(known) = verified.get(remote, &local_hash) {
        return Ok(Some(known));
    }
    let (body, modified) = fetch.await?;
    if local != body {
        return Ok(None);
    }
    verified.insert(remote, local_hash, modified);
    Ok(Some(modified))
}

/// The body of `remote` with its gzip undone, and the file's own time: the uploader's header, else
/// the listing's.
async fn download(store: &Store<'_>, remote: &Remote) -> Result<(Vec<u8>, Option<Timestamp>)> {
    let &Store {
        http,
        bucket,
        product_id,
    } = store;
    let name = remote.name.as_str();
    let downloaded = http.cloud_download(bucket, name).await.map_err(|err| {
        if is_refusal(&err) {
            tracing::error!(product_id, name, error = %err, "gog rejected cloud save download, aborting sync");
        } else {
            tracing::error!(product_id, name, error = %err, "downloading cloud save failed, aborting sync");
        }
        session::failed(&format!("GOG cloud save download of {name} failed"), err)
    })?;
    let modified = downloaded.local_last_modified.or(remote.modified);
    let body = decoded(downloaded.body).map_err(|err| {
        tracing::error!(product_id, name, error = %err, "downloading cloud save failed, aborting sync");
        anyhow::anyhow!("GOG cloud save {name} is unreadable: {err}")
    })?;
    Ok((body, modified))
}

/// The stored object is gzip, and whether the HTTP layer already undid it cannot be assumed, so the
/// body's own first bytes decide.
fn decoded(body: Vec<u8>) -> io::Result<Vec<u8>> {
    if !body.starts_with(&[0x1f, 0x8b]) {
        return Ok(body);
    }
    let mut plain = Vec::new();
    let limit = u64::try_from(MAX_SAVE_FILE).unwrap_or(u64::MAX).saturating_add(1);
    GzDecoder::new(body.as_slice()).take(limit).read_to_end(&mut plain)?;
    if plain.len() > MAX_SAVE_FILE {
        return Err(io::Error::other(format!("inflates past {MAX_SAVE_FILE} bytes")));
    }
    Ok(plain)
}

/// The file's content and modification time, refused past [`MAX_SAVE_FILE`] bytes.
fn read_local(path: &Path) -> io::Result<(Vec<u8>, SystemTime)> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if length > MAX_SAVE_FILE {
        return Err(io::Error::other(format!("larger than {MAX_SAVE_FILE} bytes")));
    }
    let mut body = Vec::with_capacity(length);
    file.read_to_end(&mut body)?;
    Ok((body, metadata.modified()?))
}

fn gzip(body: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::new(GZIP_LEVEL));
    encoder.write_all(body)?;
    encoder.finish()
}

#[derive(Default)]
struct Moved {
    uploaded: usize,
    downloaded: usize,
    is_cloud_changed: bool,
    is_local_changed: bool,
}

/// Carries out `steps` in order, stopping at the first that fails, and adds each save they leave alike
/// on both sides to `alike`.
async fn run(store: &Store<'_>, root: &Path, steps: Vec<Step<'_>>, alike: &mut Alike) -> Result<Moved> {
    let &Store {
        http,
        bucket,
        product_id,
    } = store;
    let mut moved = Moved::default();
    for step in steps {
        match step {
            Step::Upload { relative, name } => {
                let uploaded = upload(store, &local_path(root, &relative), &name).await?;
                alike.insert(relative, uploaded);
                moved.uploaded = moved.uploaded.saturating_add(1);
                moved.is_cloud_changed = true;
            }
            Step::Download { relative, remote } => {
                let (body, recorded) = download(store, remote).await?;
                let modified = recorded.map_or_else(SystemTime::now, |time| system_time(time.as_second()));
                let path = written_path(local_path(root, &relative));
                let written = blocking(move || write_atomically(&path, &body, modified))
                    .await
                    .inspect_err(|err| {
                        tracing::error!(product_id, relative, error = %format_args!("{err:#}"), "downloading cloud save failed, aborting sync");
                    })
                    .with_context(|| format!("writing the downloaded save {relative}"))?;
                alike.extend(Agreed::with(remote, unix_seconds(written)).map(|agreed| (relative, agreed)));
                moved.downloaded = moved.downloaded.saturating_add(1);
                moved.is_local_changed = true;
            }
            Step::DeleteLocal { relative } => {
                let path = written_path(local_path(root, &relative));
                blocking(move || match fs::remove_file(&path) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                    removed => removed,
                })
                .await
                .inspect_err(|err| {
                    tracing::error!(product_id, relative, error = %format_args!("{err:#}"), "couldn't remove local save file the cloud no longer has");
                })
                .with_context(|| format!("removing the local save {relative} the cloud no longer has"))?;
                moved.is_local_changed = true;
            }
            Step::DeleteCloud { relative, name } => {
                http.cloud_delete(bucket, name).await.map_err(|err| {
                    if is_refusal(&err) {
                        tracing::error!(product_id, name, error = %err, "gog rejected cloud save deletion, aborting sync");
                    } else {
                        tracing::error!(product_id, name, error = %err, "deleting cloud save failed, aborting sync");
                    }
                    session::failed(&format!("GOG cloud save deletion of {relative} failed"), err)
                })?;
                moved.is_cloud_changed = true;
            }
            Step::Touch {
                relative,
                remote,
                modified,
            } => {
                let path = local_path(root, &relative);
                let written = blocking(move || {
                    let file = OpenOptions::new().write(true).open(&path)?;
                    file.set_modified(modified)?;
                    file.sync_all()?;
                    file.metadata()?.modified()
                })
                .await
                .inspect_err(|err| {
                    tracing::error!(product_id, relative, error = %format_args!("{err:#}"), "downloading cloud save failed, aborting sync");
                })
                .with_context(|| format!("setting the time of the save {relative}"))?;
                alike.extend(Agreed::with(remote, unix_seconds(written)).map(|agreed| (relative, agreed)));
            }
        }
    }
    Ok(moved)
}

/// The file a followed link names, so that a change goes to the real save folder and the link stays.
/// Held links never reach a step.
fn written_path(path: PathBuf) -> PathBuf {
    match fs::canonicalize(&path) {
        Ok(target) if path.is_symlink() => target,
        Ok(_) | Err(_) => path,
    }
}

async fn upload(store: &Store<'_>, path: &Path, name: &str) -> Result<Agreed> {
    let &Store {
        http,
        bucket,
        product_id,
    } = store;
    let owned = path.to_path_buf();
    let (gzipped, mtime) = blocking(move || {
        let (body, read_at) = read_local(&owned)?;
        Ok((gzip(&body)?, read_at))
    })
    .await
    .inspect_err(|err| {
        tracing::error!(product_id, name, error = %format_args!("{err:#}"), "reading save file to upload failed, aborting sync");
    })
    .with_context(|| format!("reading the save file {}", path.display()))?;
    let agreed = Agreed {
        modified: unix_seconds(mtime),
        cloud_hash: format!("{:x}", md5::compute(&gzipped)),
        listed: None,
    };
    let modified = Timestamp::from_second(agreed.modified)
        .ok()
        .with_context(|| format!("the save file {} has a time out of range", path.display()))?;
    http.cloud_upload(bucket, name, gzipped, modified)
        .await
        .map_err(|err| {
            if is_refusal(&err) {
                tracing::error!(product_id, name, error = %err, "gog rejected cloud save upload, aborting sync");
            } else {
                tracing::error!(product_id, name, error = %err, "uploading cloud save failed, aborting sync");
            }
            session::failed(&format!("GOG cloud save upload of {name} failed"), err)
        })?;
    Ok(agreed)
}

/// A failed commit undoes nothing already stored, so it only warns.
async fn commit(store: &Store<'_>) {
    let &Store {
        http,
        bucket,
        product_id,
    } = store;
    match http.cloud_commit(bucket).await {
        Ok(()) => tracing::debug!(product_id, "committed cloud saves"),
        Err(err) if is_refusal(&err) => {
            tracing::warn!(product_id, error = %err, "gog cloud saves commit rejected");
        }
        Err(err) => tracing::warn!(product_id, error = %err, "gog cloud saves commit request failed"),
    }
}

async fn blocking<T>(work: impl FnOnce() -> io::Result<T> + Send + 'static) -> Result<T>
where
    T: Send + 'static,
{
    Ok(spawn_blocking(work).await.context("save file worker task panicked")??)
}

/// Replaces `target` with `body` through a fsynced sibling renamed over it, its time set before the
/// rename, so that the file never exists half written or with the wrong time; a failure leaves the
/// old file as it was. Returns the time as the file system kept it, which may be coarser.
fn write_atomically(target: &Path, body: &[u8], modified: SystemTime) -> io::Result<SystemTime> {
    let (Some(dir), Some(file_name)) = (target.parent(), target.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "save path has no folder"));
    };
    fs::create_dir_all(dir)?;
    let mut partial_name = file_name.to_os_string();
    partial_name.push(PARTIAL_SUFFIX);
    let partial = dir.join(partial_name);
    match fs::remove_file(&partial) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        Ok(()) | Err(_) => {}
    }
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .and_then(|mut file| {
            file.write_all(body)?;
            file.set_modified(modified)?;
            file.sync_all()?;
            file.metadata()?.modified()
        })
        .and_then(|kept| fs::rename(&partial, target).map(|()| kept));
    let kept = match written {
        Ok(kept) => kept,
        Err(err) => {
            drop(fs::remove_file(&partial));
            return Err(err);
        }
    };
    // Windows opens no folder as a file to sync; NTFS journals the rename itself.
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_empty_save_folder_deletes_nothing_in_the_cloud() -> Result<()> {
        let http = Sessionless::new()?;
        let bucket = Bucket::new("1", "2", Secret::from("token".to_owned()))?;
        let store = Store {
            http: &http,
            bucket: &bucket,
            product_id: "3",
        };
        let cloud = Cloud {
            files: BTreeMap::from([(
                "slot.sav".to_owned(),
                Remote {
                    name: "__default/slot.sav".to_owned(),
                    hash: Some("slot.sav".to_owned()),
                    modified: Timestamp::from_second(50).ok(),
                },
            )]),
            tombstoned: BTreeMap::new(),
            locations: BTreeSet::new(),
            is_missing: false,
        };
        let plan = decided(
            &store,
            &mut Verified::default(),
            &BTreeMap::new(),
            &cloud,
            &synced(&[("slot.sav", 50, 50)]),
            200,
        )
        .await?;
        assert!(matches!(plan, Plan::Steps { steps, .. } if matches!(steps.as_slice(), [Step::Download { .. }])));
        Ok(())
    }

    #[tokio::test]
    async fn content_already_compared_is_not_downloaded_again_after_a_restart() -> Result<()> {
        let base = std::env::temp_dir().join(format!("decanter-equal-{}", std::process::id()));
        fs::create_dir_all(&base)?;
        let (path, database) = (base.join("slot.sav"), base.join("decanter.db"));
        fs::write(&path, b"save")?;
        let file = LocalFile {
            path: path.clone(),
            modified: 50,
        };
        let remote = |hash: &str, listed: &str| -> Result<Remote> {
            Ok(Remote {
                name: "__default/slot.sav".to_owned(),
                hash: Some(hash.to_owned()),
                modified: Some(listed.parse()?),
            })
        };
        let recorded = Timestamp::from_second(40).ok();
        let mut downloads = 0_usize;
        // Each pass is another run of decanter: only the database is left of the one before.
        let mut compare = async |account: &str, remote: &Remote, body: &[u8]| -> Result<_> {
            let db = Db::open(&database)?;
            let mut verified = Verified::read(&db, account, "3")?;
            let before = downloads;
            let equal = equal_content(&mut verified, &file, remote, async {
                downloads = downloads.saturating_add(1);
                Ok((body.to_vec(), recorded))
            })
            .await?;
            verified.write(&db, account, "3")?;
            Ok((equal, downloads > before))
        };

        let listed = remote("theirs", "2026-01-01T00:00:00.1Z")?;
        let first = compare("1", &listed, b"save").await?;
        let again = compare("1", &listed, b"save").await?;
        let other_account = compare("2", &listed, b"save").await?;
        let uploaded_again = compare("1", &remote("theirs", "2026-01-01T00:00:00.2Z")?, b"save").await?;
        let other_content = compare("1", &remote("newer", "2026-01-01T00:00:00.2Z")?, b"other").await?;
        fs::write(&path, b"changed")?;
        let changed_here = compare("1", &remote("theirs", "2026-01-01T00:00:00.2Z")?, b"save").await?;
        fs::remove_dir_all(&base)?;

        assert_eq!(first, (Some(recorded), true));
        assert_eq!(again, (Some(recorded), false));
        assert_eq!(other_account, (Some(recorded), true));
        assert_eq!(uploaded_again, (Some(recorded), true));
        assert_eq!(other_content, (None, true));
        assert_eq!(changed_here, (None, true));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_into_the_linked_folder_are_saves_and_others_are_held() -> io::Result<()> {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("decanter-scan-{}", std::process::id()));
        let (view, real) = (base.join("view"), base.join("real"));
        fs::create_dir_all(&view)?;
        fs::create_dir_all(&real)?;
        fs::write(real.join("slot.sav"), b"save")?;
        fs::write(base.join("secret"), b"secret")?;
        symlink(real.join("slot.sav"), view.join("slot.sav"))?;
        symlink(base.join("secret"), view.join("outside"))?;
        symlink(base.join("gone"), view.join("broken"))?;

        let followed = scan_blocking(&view, Some(&real));
        let unfollowed = scan_blocking(&view, None);
        fs::remove_dir_all(&base)?;

        let followed = followed?;
        assert_eq!(followed.files.keys().collect::<Vec<_>>(), ["slot.sav"]);
        assert_eq!(followed.held.iter().collect::<Vec<_>>(), ["broken", "outside"]);
        assert_eq!(unfollowed?.held.len(), 3);
        Ok(())
    }

    #[test]
    fn only_paths_that_stay_below_their_folder_are_safe() {
        for good in ["slot.sav", "a/b/c", "..a", "a..", "ab:c", "save 1"] {
            assert!(is_safe_relative(good), "{good:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "/",
            "/etc/passwd",
            "a/",
            "a//b",
            "./a",
            "a/./b",
            "../a",
            "a/../../b",
            "a\\b",
            "..\\a",
            "a\0b",
            "C:",
            "c:/x",
            "a/D:evil",
        ] {
            assert!(!is_safe_relative(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_bucket_name_splits_only_when_both_parts_are_safe() {
        assert_eq!(split_name("slot.sav"), Some((None, "slot.sav")));
        assert_eq!(split_name("saves/a/slot.sav"), Some((Some("saves"), "a/slot.sav")));
        for bad in [
            "",
            "/slot.sav",
            "saves/",
            "../slot.sav",
            "saves/../../slot.sav",
            "C:/slot.sav",
            "saves//etc/passwd",
            "saves\\slot.sav",
            "saves/slot.sav.decanter-partial",
        ] {
            assert_eq!(split_name(bad), None, "{bad:?}");
        }
    }

    /// Each save with its local time and the time the cloud listed it at.
    fn alike(files: &[(&str, i64, i64)]) -> Alike {
        files
            .iter()
            .map(|&(relative, modified, listed)| {
                let agreed = Agreed {
                    modified,
                    cloud_hash: relative.to_owned(),
                    listed: Timestamp::from_second(listed).ok(),
                };
                (relative.to_owned(), agreed)
            })
            .collect()
    }

    fn synced(files: &[(&str, i64, i64)]) -> Base {
        Base::Synced(alike(files))
    }

    fn cloud_of(files: &[(&str, Option<i64>)]) -> Cloud {
        Cloud {
            files: files
                .iter()
                .map(|&(relative, modified)| {
                    let remote = Remote {
                        name: format!("saves/{relative}"),
                        hash: Some(relative.to_owned()),
                        modified: modified.and_then(|second| Timestamp::from_second(second).ok()),
                    };
                    (relative.to_owned(), remote)
                })
                .collect(),
            tombstoned: BTreeMap::new(),
            locations: BTreeSet::from(["saves".to_owned()]),
            is_missing: false,
        }
    }

    #[test]
    fn a_new_save_goes_up_under_the_name_the_bucket_already_uses() -> Result<()> {
        let mut cloud = cloud_of(&[("listed", None)]);
        cloud.tombstoned.insert("gone".to_owned(), "old/gone".to_owned());
        assert_eq!(
            upload_name(&cloud, "listed", cloud.files.get("listed"))?,
            "saves/listed"
        );
        assert_eq!(upload_name(&cloud, "gone", None)?, "old/gone");
        assert_eq!(upload_name(&cloud, "new", None)?, "saves/new");
        cloud.locations.clear();
        assert_eq!(upload_name(&cloud, "new", None)?, "__default/new");
        cloud.locations = BTreeSet::from(["one".to_owned(), "two".to_owned()]);
        assert!(upload_name(&cloud, "new", None).is_err());
        Ok(())
    }

    /// The steps for local files holding their own name, whose gzip no cloud hash of these tests is of.
    async fn steps(local: &[(&str, i64)], cloud: &Cloud, base: &Base) -> Result<Vec<String>> {
        let http = Sessionless::new()?;
        let bucket = Bucket::new("1", "2", Secret::from("token".to_owned()))?;
        let store = Store {
            http: &http,
            bucket: &bucket,
            product_id: "3",
        };
        let dir = std::env::temp_dir().join(format!("decanter-steps-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir)?;
        let mut files = BTreeMap::new();
        for &(relative, modified) in local {
            let path = dir.join(relative);
            fs::write(&path, relative)?;
            files.insert(relative.to_owned(), LocalFile { path, modified });
        }
        let plan = decided(&store, &mut Verified::default(), &files, cloud, base, 200).await;
        fs::remove_dir_all(&dir)?;
        let Plan::Steps { steps, .. } = plan? else {
            anyhow::bail!("conflict");
        };
        Ok(steps
            .iter()
            .map(|step| match step {
                Step::Upload { relative, .. } => format!("upload {relative}"),
                Step::Download { relative, .. } => format!("download {relative}"),
                Step::DeleteLocal { relative } => format!("delete local {relative}"),
                Step::DeleteCloud { relative, .. } => format!("delete cloud {relative}"),
                Step::Touch { relative, .. } => format!("touch {relative}"),
            })
            .collect())
    }

    #[tokio::test]
    async fn each_path_goes_the_way_that_changed_since_the_last_sync() -> Result<()> {
        let cloud = cloud_of(&[
            ("cloud-changed", Some(150)),
            ("cloud-new", Some(150)),
            ("cloud-untimed", None),
            ("local-changed", Some(50)),
            ("local-deleted", Some(50)),
        ]);
        let local = [
            ("cloud-changed", 50),
            ("cloud-deleted", 50),
            ("local-changed", 101),
            ("local-new", 150),
        ];
        let base = synced(&[
            ("cloud-changed", 50, 50),
            ("cloud-deleted", 50, 50),
            ("cloud-untimed", 50, 50),
            ("local-changed", 50, 50),
            ("local-deleted", 50, 50),
        ]);
        assert_eq!(
            steps(&local, &cloud, &base).await?,
            [
                "download cloud-changed",
                "delete local cloud-deleted",
                "download cloud-new",
                "download cloud-untimed",
                "upload local-changed",
                "delete cloud local-deleted",
                "upload local-new",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn nothing_is_deleted_without_what_the_last_sync_left_or_a_bucket() -> Result<()> {
        let mut cloud = cloud_of(&[("cloud-only", Some(50))]);
        for base in [Base::Unknown, Base::Instant(100)] {
            assert_eq!(
                steps(&[("local-only", 50)], &cloud, &base).await?,
                ["download cloud-only", "upload local-only"]
            );
        }
        cloud.files.clear();
        cloud.is_missing = true;
        let base = synced(&[("local-only", 50, 50)]);
        assert!(steps(&[("local-only", 50)], &cloud, &base).await?.is_empty());
        Ok(())
    }

    /// The server took the last sync at 100, and this device's clock, 1000 seconds ahead, recorded 1100.
    #[tokio::test]
    async fn a_clock_off_from_the_servers_loses_no_save() -> Result<()> {
        const RECORDED: i64 = 1100;
        let base = std::env::temp_dir().join(format!("decanter-clock-{}", std::process::id()));
        fs::create_dir_all(&base)?;
        let (root, db) = (base.join("saves"), Db::open(base.join("decanter.db"))?);
        let read = |root: &Path| Base::read(&db, "1", "3", root, RECORDED);
        let unrecorded = read(&root)?;
        keep(
            &db,
            "1",
            "3",
            &root,
            alike(&[("deleted-here", 1050, 50), ("played-on", 1050, 50)]),
        )?;
        let (recorded, elsewhere) = (read(&root)?, read(&base.join("other"))?);
        fs::remove_dir_all(&base)?;

        // Another device saved at 150; the clock here was then put right and the game saved at 500.
        let cloud = cloud_of(&[("deleted-here", Some(50)), ("other-device", Some(150))]);
        let local = [("new-here", 500)];
        assert_eq!(
            steps(&local, &cloud, &recorded).await?,
            ["delete cloud deleted-here", "upload new-here", "download other-device"]
        );
        for unknown in [unrecorded, elsewhere] {
            assert_eq!(
                steps(&local, &cloud, &unknown).await?,
                ["download deleted-here", "upload new-here", "download other-device"]
            );
        }
        // Played on both devices: a conflict, not an upload over the other one's.
        let played = LocalFile {
            path: PathBuf::new(),
            modified: 1200,
        };
        let both = cloud_of(&[("played-on", Some(150))]);
        assert!(recorded.is_local_changed("played-on", &played));
        assert!(
            both.files
                .get("played-on")
                .is_some_and(|remote| recorded.is_cloud_changed("played-on", remote))
        );
        Ok(())
    }
}
