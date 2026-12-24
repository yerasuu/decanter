//! Installs a release file by file into decanter's own folder (decisions
//! #1797, #1801, #1807): `versions/<tag>/` holds each release's AppDir and
//! the `current` symlink names the one `hand_over` starts, so the AppImage
//! the user opened stays a launcher that is never rewritten. A file the
//! installed release already has is reused, one it holds the base of is
//! patched, and only the rest is downloaded whole; every file is checked
//! against the signed manifest before the tree is published. A release that
//! can't be installed that way is its whole signed AppImage, kept as that
//! folder's launcher.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use zstd::zstd_safe::{DCtx, DParameter, InBuffer, OutBuffer};

use super::manifest::{File, LAUNCHER, MAX_FILE, Manifest, Patch, Sha256Digest};
use super::{InstallError, trial, write_error};
use crate::platform;

const VERSIONS: &str = "versions";
const CURRENT: &str = "current";
/// In each version folder: the digest that tells one build of a tag from another.
const BUILD: &str = ".decanter-build";
/// In a version folder installed over an AppImage of its own version: which one, since the number no
/// longer says that the installed build is the later of the two.
const REPLACES: &str = ".decanter-replaces";
const BUFFER: usize = 1024 * 1024;
/// The release patches are made with `--long=31` (scripts/release-manifest).
const WINDOW_LOG_MAX: u32 = 31;
const CLAIM_POLL: Duration = Duration::from_millis(200);

/// The versions folder, this decanter's to install into until dropped: a second one would delete the
/// staging folder, or prune the release, the first is still building. Not the lock of decanter's own
/// folder (`trial::State`), which every start waits for.
pub(super) struct Claim {
    _lock: std::fs::File,
}

impl Claim {
    /// Waits while another decanter installs. Taken before planning, since what that one installs
    /// changes the files a plan reuses.
    pub(super) async fn take(root: &Path) -> Result<Self, InstallError> {
        let versions = root.join(VERSIONS);
        platform::create_private_dir(&versions)
            .await
            .map_err(|err| write_error(&versions, &err))?;
        let lock = std::fs::File::open(&versions).map_err(|err| write_error(&versions, &err))?;
        let mut is_waiting = false;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(Self { _lock: lock }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if !is_waiting {
                        is_waiting = true;
                        tracing::info!(versions = %versions.display(), "another decanter is installing a release, waiting for it");
                    }
                    // Polled, since a thread blocked on the lock would keep decanter from quitting.
                    tokio::time::sleep(CLAIM_POLL).await;
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(write_error(&versions, &err)),
            }
        }
    }
}

/// One release asset the build needs. `is_planned` when [`Plan::download`]
/// counted it at `limit` bytes; a fallback after a failed patch wasn't.
pub(super) struct Asset<'name> {
    pub(super) name: &'name str,
    /// More than this is never read: the manifest's size of the patch or of the object.
    pub(super) limit: u64,
    pub(super) is_planned: bool,
}

enum Source {
    Reuse(PathBuf),
    Patch { base: PathBuf, patch: usize },
    Object,
}

pub(super) struct Plan {
    manifest: Manifest,
    sources: Vec<Source>,
}

impl Plan {
    /// What the build downloads: the exact size of every patch and object it fetches.
    pub(super) fn download(&self) -> u64 {
        self.manifest
            .files
            .iter()
            .zip(&self.sources)
            .map(|(file, source)| match source {
                Source::Reuse(_) => 0,
                Source::Patch { patch, .. } => file.patches.get(*patch).map_or(0, |patch| patch.size),
                Source::Object => file.object_size,
            })
            .fold(0, u64::saturating_add)
    }
}

/// Whether `dir`, an installed release's AppDir, holds the build of `manifest`; blocking. One that an
/// older decanter installed recorded no digest, so its files are compared instead.
pub(super) fn is_build(dir: &Path, manifest: Manifest) -> bool {
    match recorded_build(dir) {
        Some(build) => build == manifest.digest,
        None => plan(manifest, Some(dir))
            .sources
            .iter()
            .all(|source| matches!(source, Source::Reuse(_))),
    }
}

/// zstd's worst case for incompressible input, with room for the frame header: what an
/// `object_size` of a manifest may claim at most.
pub(super) const fn object_limit(size: u64) -> u64 {
    size.saturating_add(size >> 8).saturating_add(128 * 1024)
}

/// The AppDir an update reuses and patches files from: the release
/// `current` holds, else the one the running AppImage mounted, also when
/// `current` is a whole AppImage and so has no files to offer. Nothing read from
/// it is used before its hash matches the signed manifest.
pub(super) fn base(root: &Path) -> Option<PathBuf> {
    let current = root.join(CURRENT);
    if current.join("usr").is_dir() {
        return Some(current);
    }
    std::env::var_os("APPDIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
}

/// Hashes what `base` holds at each of the manifest's paths; blocking.
pub(super) fn plan(manifest: Manifest, base: Option<&Path>) -> Plan {
    let sources = manifest
        .files
        .iter()
        .map(|file| base.map_or(Source::Object, |base| source(file, base)))
        .collect();
    Plan { manifest, sources }
}

fn source(file: &File, base: &Path) -> Source {
    let path = base.join(file.path.as_str());
    let len = match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => return Source::Object,
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                tracing::debug!(path = %path.display(), %err, "cannot read the installed file");
            }
            return Source::Object;
        }
    };
    if (len != file.size && file.patches.is_empty()) || len > MAX_FILE {
        return Source::Object;
    }
    let digest = match digest_of(&path) {
        Ok(digest) => digest,
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "cannot hash the installed file");
            return Source::Object;
        }
    };
    if digest == file.sha256 {
        return Source::Reuse(path);
    }
    file.patches
        .iter()
        .position(|patch| patch.from_sha256 == digest)
        .map_or(Source::Object, |patch| Source::Patch { base: path, patch })
}

/// Builds the release of `plan` in `root/versions/<tag>` ([`install_tree`]),
/// returning the launcher to restart into. `claim` must be of the same `root`.
pub(super) async fn build(
    plan: Plan,
    root: &Path,
    claim: &Claim,
    mut fetch: impl AsyncFnMut(Asset<'_>) -> Result<Vec<u8>, InstallError>,
) -> Result<PathBuf, InstallError> {
    let digest = plan.manifest.digest;
    install_tree(root, &plan.manifest.tag, Some(digest), claim, async |staging| {
        fill(&plan, staging, &mut fetch).await?;
        Ok(digest)
    })
    .await
}

/// Publishes what `fill` writes into an empty folder as `root/versions/<tag>`
/// and points `current` at it, returning its launcher. `fill` must have checked
/// everything it wrote against a release signature, and returns the build's
/// digest: a release published again under `tag` replaces the build installed
/// from it, one that was rolled back here is refused, and only the very same
/// build counts as already installed. `known` is that digest when it is known
/// beforehand, which saves filling the folder for nothing.
///
/// Until `current` is switched any failure leaves everything as it was; after
/// it, old versions that can't be pruned are only logged. `_claim` must be of
/// the same `root`.
pub(super) async fn install_tree(
    root: &Path,
    tag: &str,
    known: Option<Sha256Digest>,
    _claim: &Claim,
    fill: impl AsyncFnOnce(&Path) -> Result<Sha256Digest, InstallError>,
) -> Result<PathBuf, InstallError> {
    let versions = root.join(VERSIONS);
    let launcher = versions.join(tag).join(LAUNCHER);
    let previous = current_tag(root);
    if let Some(build) = known
        && is_installed(root, tag, build)?
    {
        tracing::info!(tag, %build, "release already installed");
        return Ok(launcher);
    }
    let staging = versions.join(format!(".{tag}.partial"));
    remove_entry(&staging)
        .await
        .map_err(|err| write_error(&staging, &err))?;
    let built = async {
        platform::create_private_dir(&staging)
            .await
            .map_err(|err| write_error(&staging, &err))?;
        let build = fill(&staging).await?;
        if known.is_none() && is_installed(root, tag, build)? {
            return Ok((build, false));
        }
        let (root, tag, staging) = (root.to_owned(), tag.to_owned(), staging.clone());
        blocking(move || publish(&root, &tag, build, &staging)).await?;
        Ok((build, true))
    }
    .await;
    if !matches!(built, Ok((_, true)))
        && let Err(remove) = remove_entry(&staging).await
    {
        tracing::warn!(staging = %staging.display(), error = %remove, "cannot remove the partial release");
    }
    let (build, is_new) = built?;
    if !is_new {
        tracing::info!(tag, %build, "release already installed");
        return Ok(launcher);
    }
    tracing::info!(tag, %build, previous = previous.as_deref(), "release installed in decanter's own folder");
    let running = running_version(root);
    let [trusted, on_trial, before_trial] = trial::kept(root);
    let keep = [
        Some(tag),
        previous.as_deref(),
        running.as_deref(),
        trusted.as_deref(),
        on_trial.as_deref(),
        before_trial.as_deref(),
    ];
    prune(&versions, &keep).await;
    Ok(launcher)
}

/// Whether `current` is this very `build` of release `tag`.
fn is_installed(root: &Path, tag: &str, build: Sha256Digest) -> Result<bool, InstallError> {
    if trial::is_bad(root, build) {
        tracing::warn!(tag, %build, "this build was rolled back after it failed to start, not installing it again");
        return Err(InstallError::RolledBack(tag.to_owned()));
    }
    Ok(current_tag(root).as_deref() == Some(tag) && build_of(root, tag) == Some(build))
}

/// Moves `staging` to `versions/<tag>` and switches `current` to it; blocking.
/// Under the trial's lock, so no start sees one build's folder with the other's
/// record. A build it replaces is moved aside whole, for the prune to remove.
fn publish(root: &Path, tag: &str, build: Sha256Digest, staging: &Path) -> Result<(), InstallError> {
    let record = staging.join(BUILD);
    trial::write_private(&record, &format!("{build}\n")).map_err(|err| write_error(&record, &err))?;
    let version = version_dir(root, tag);
    let replaced = root.join(VERSIONS).join(format!(".{tag}.replaced"));
    remove_now(&replaced).map_err(|err| write_error(&replaced, &err))?;
    let state = trial::State::lock(root);
    if let Some(state) = &state
        && build_of(root, tag) != Some(build)
    {
        state.renew(tag);
    }
    match std::fs::rename(&version, &replaced) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(write_error(&version, &err)),
        Ok(()) | Err(_) => {}
    }
    if let Err(err) = std::fs::rename(staging, &version) {
        if let Err(restore) = std::fs::rename(&replaced, &version)
            && restore.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(version = %version.display(), error = %restore, "cannot put the replaced build back");
        }
        return Err(write_error(&version, &err));
    }
    flush_dir(&root.join(VERSIONS));
    switch(root, tag)
}

/// The digest of the build installed as `versions/<tag>`: of its signed
/// manifest, or of its AppImage when it was installed whole. `None` for one
/// that an older decanter installed, which recorded none.
pub(super) fn build_of(root: &Path, tag: &str) -> Option<Sha256Digest> {
    recorded_build(&version_dir(root, tag))
}

fn recorded_build(dir: &Path) -> Option<Sha256Digest> {
    trial::read(dir, BUILD).and_then(|text| Sha256Digest::parse(text.trim()))
}

/// Tells the AppImage at `path` from another one put in its place, without reading it whole at
/// every start.
fn stamp(path: &Path) -> io::Result<String> {
    let metadata = std::fs::metadata(path)?;
    let modified = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?;
    Ok(format!("{} {}\n", metadata.len(), modified.as_nanos()))
}

/// Records that release `tag`, installed in `root`, takes over from `opened`, an AppImage of that same
/// version; blocking.
pub(super) fn take_over(root: &Path, tag: &str, opened: &Path) -> io::Result<()> {
    trial::write_private(&version_dir(root, tag).join(REPLACES), &stamp(opened)?)
}

fn takes_over(version: &Path, opened: &Path) -> bool {
    trial::read(version, REPLACES).is_some_and(|recorded| stamp(opened).is_ok_and(|now| now == recorded))
}

async fn fill(
    plan: &Plan,
    staging: &Path,
    fetch: &mut impl AsyncFnMut(Asset<'_>) -> Result<Vec<u8>, InstallError>,
) -> Result<(), InstallError> {
    let (mut reused, mut patched, mut downloaded) = (0usize, 0usize, 0usize);
    for (file, source) in plan.manifest.files.iter().zip(&plan.sources) {
        let out = staging.join(file.path.as_str());
        if let Some(parent) = out.parent() {
            platform::create_private_dir(parent)
                .await
                .map_err(|err| write_error(parent, &err))?;
        }
        match source {
            Source::Reuse(base) => {
                reuse(file, base, &out).await?;
                reused = reused.saturating_add(1);
            }
            Source::Patch { base, patch } => {
                let applied = match file.patches.get(*patch) {
                    Some(patch) => apply_patch(file, patch, base, &out, fetch).await,
                    None => Err(InstallError::BadManifest(format!("{}: no patch {patch}", file.path))),
                };
                match applied {
                    Ok(()) => patched = patched.saturating_add(1),
                    Err(err) => {
                        tracing::warn!(path = %file.path, error = %err, "patch failed, downloading the whole file");
                        remove_entry(&out).await.map_err(|remove| write_error(&out, &remove))?;
                        download(file, &out, false, fetch).await?;
                        downloaded = downloaded.saturating_add(1);
                    }
                }
            }
            Source::Object => {
                download(file, &out, true, fetch).await?;
                downloaded = downloaded.saturating_add(1);
            }
        }
        if let Some(permissions) = decanter_core::platform::mode_permissions(file.mode) {
            tokio::fs::set_permissions(&out, permissions)
                .await
                .map_err(|err| write_error(&out, &err))?;
        }
    }
    for link in &plan.manifest.links {
        let path = staging.join(link.path.as_str());
        if let Some(parent) = path.parent() {
            platform::create_private_dir(parent)
                .await
                .map_err(|err| write_error(parent, &err))?;
        }
        decanter_core::platform::symlink_file(Path::new(&link.target), &path)
            .map_err(|err| write_error(&path, &err))?;
    }
    tracing::info!(
        reused,
        patched,
        downloaded,
        links = plan.manifest.links.len(),
        "release files ready"
    );
    Ok(())
}

/// A hard link when the installed file is this user's alone, already has
/// the manifest's mode and sits on the same filesystem; a copy otherwise.
async fn reuse(file: &File, base: &Path, out: &Path) -> Result<(), InstallError> {
    let (base, out, mode, expected) = (base.to_owned(), out.to_owned(), file.mode, file.sha256);
    blocking(move || {
        let same_mode = std::fs::metadata(&base)
            .ok()
            .and_then(|metadata| decanter_core::platform::file_mode(&metadata))
            == Some(mode);
        let linked = same_mode
            && platform::is_owner_only(&base)
            && std::fs::hard_link(&base, &out)
                .inspect_err(|err| tracing::debug!(base = %base.display(), %err, "cannot hard link, copying"))
                .is_ok();
        if !linked {
            std::fs::copy(&base, &out).map_err(|err| write_error(&out, &err))?;
            std::fs::File::open(&out)
                .and_then(|copy| copy.sync_all())
                .map_err(|err| write_error(&out, &err))?;
        }
        let digest = digest_of(&out).map_err(|err| write_error(&out, &err))?;
        check(&out, digest, expected)
    })
    .await
}

async fn apply_patch(
    file: &File,
    patch: &Patch,
    base: &Path,
    out: &Path,
    fetch: &mut impl AsyncFnMut(Asset<'_>) -> Result<Vec<u8>, InstallError>,
) -> Result<(), InstallError> {
    let packed = fetch(Asset {
        name: &patch.asset,
        limit: patch.size,
        is_planned: true,
    })
    .await?;
    let (base, out, from, size, expected) = (
        base.to_owned(),
        out.to_owned(),
        patch.from_sha256,
        file.size,
        file.sha256,
    );
    blocking(move || {
        let mut old = Vec::new();
        std::fs::File::open(&base)
            .and_then(|handle| handle.take(MAX_FILE).read_to_end(&mut old))
            .map_err(|err| write_error(&base, &err))?;
        // Hashed again because the file may have changed since it was planned.
        check(&base, Sha256Digest::new(Sha256::digest(&old).into()), from)?;
        let digest = decode(&packed, Some(&old), size, &out)?;
        check(&out, digest, expected)
    })
    .await
}

async fn download(
    file: &File,
    out: &Path,
    is_planned: bool,
    fetch: &mut impl AsyncFnMut(Asset<'_>) -> Result<Vec<u8>, InstallError>,
) -> Result<(), InstallError> {
    let name = file.object();
    let packed = fetch(Asset {
        name: &name,
        limit: file.object_size,
        is_planned,
    })
    .await?;
    let (out, size, expected) = (out.to_owned(), file.size, file.sha256);
    blocking(move || {
        let digest = decode(&packed, None, size, &out)?;
        check(&out, digest, expected)
    })
    .await
}

async fn blocking(work: impl FnOnce() -> Result<(), InstallError> + Send + 'static) -> Result<(), InstallError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| InstallError::Io {
            path: String::from("update worker"),
            error: err.to_string(),
        })?
}

fn check(path: &Path, digest: Sha256Digest, expected: Sha256Digest) -> Result<(), InstallError> {
    if digest == expected {
        return Ok(());
    }
    Err(InstallError::Corrupt {
        path: path.display().to_string(),
        detail: format!("sha256 {digest}, the manifest lists {expected}"),
    })
}

fn digest_of(path: &Path) -> io::Result<Sha256Digest> {
    let mut reader = std::fs::File::open(path)?.take(MAX_FILE.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; BUFFER];
    loop {
        let read = reader.read(&mut buffer)?;
        let Some(chunk) = buffer.get(..read).filter(|chunk| !chunk.is_empty()) else {
            break;
        };
        hasher.update(chunk);
    }
    Ok(Sha256Digest::new(hasher.finalize().into()))
}

/// Decompresses one zstd frame, `packed`, into a new file `out`, with
/// `prefix` as the old file a `--patch-from` patch was made against. Writes
/// at most `size` + 1 bytes, so a hostile stream can't fill the disk, and
/// fails unless it is exactly `size` long.
fn decode(packed: &[u8], prefix: Option<&[u8]>, size: u64, out: &Path) -> Result<Sha256Digest, InstallError> {
    let corrupt = |detail: String| InstallError::Corrupt {
        path: out.display().to_string(),
        detail,
    };
    let zstd_error = |code| corrupt(zstd::zstd_safe::get_error_name(code).to_owned());
    let mut context = DCtx::try_create().ok_or_else(|| corrupt(String::from("no memory for a zstd context")))?;
    context
        .set_parameter(DParameter::WindowLogMax(WINDOW_LOG_MAX))
        .map_err(zstd_error)?;
    if let Some(prefix) = prefix {
        context.ref_prefix(prefix).map_err(zstd_error)?;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .map_err(|err| write_error(out, &err))?;
    let mut writer = io::BufWriter::with_capacity(BUFFER, file);
    let mut hasher = Sha256::new();
    let mut input = InBuffer::around(packed);
    let mut buffer = vec![0u8; DCtx::out_size()];
    let mut written = 0u64;
    loop {
        let room = usize::try_from(size.saturating_add(1).saturating_sub(written))
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let mut output = OutBuffer::around(buffer.get_mut(..room).unwrap_or_default());
        let hint = context.decompress_stream(&mut output, &mut input).map_err(zstd_error)?;
        let produced = output.pos();
        let chunk = buffer.get(..produced).unwrap_or_default();
        written = written.saturating_add(u64::try_from(produced).unwrap_or(u64::MAX));
        if written > size {
            return Err(corrupt(format!("longer than the {size} bytes listed")));
        }
        hasher.update(chunk);
        writer.write_all(chunk).map_err(|err| write_error(out, &err))?;
        if hint == 0 {
            break;
        }
        if produced == 0 && input.pos() == packed.len() {
            return Err(corrupt(String::from("the stream ends mid-frame")));
        }
    }
    if input.pos() != packed.len() {
        return Err(corrupt(String::from("data after the frame")));
    }
    if written != size {
        return Err(corrupt(format!("{written} bytes, the manifest lists {size}")));
    }
    writer
        .into_inner()
        .map_err(|err| write_error(out, err.error()))?
        .sync_all()
        .map_err(|err| write_error(out, &err))?;
    Ok(Sha256Digest::new(hasher.finalize().into()))
}

/// `current` is created aside and renamed over the old link, so a start in
/// between finds either release whole, never neither, and two decanters
/// switching to the same release at once both leave it there; blocking.
pub(super) fn switch(root: &Path, tag: &str) -> Result<(), InstallError> {
    let aside = root.join(format!(".{CURRENT}.{}", std::process::id()));
    let current = root.join(CURRENT);
    remove_link(&aside).map_err(|err| write_error(&aside, &err))?;
    decanter_core::platform::symlink_dir(&Path::new(VERSIONS).join(tag), &aside)
        .map_err(|err| write_error(&aside, &err))?;
    if let Err(err) = std::fs::rename(&aside, &current) {
        if let Err(remove) = std::fs::remove_file(&aside) {
            tracing::warn!(link = %aside.display(), error = %remove, "cannot remove the new current link");
        }
        return Err(write_error(&current, &err));
    }
    flush_dir(root);
    Ok(())
}

/// Drops `current`, so the AppImage runs itself again; blocking.
pub(super) fn unset(root: &Path) -> Result<(), InstallError> {
    let current = root.join(CURRENT);
    remove_link(&current).map_err(|err| write_error(&current, &err))?;
    flush_dir(root);
    Ok(())
}

fn remove_link(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// A rename only survives a crash once the folder's own entry is on disk; blocking.
pub(super) fn flush_dir(dir: &Path) {
    if let Err(err) = std::fs::File::open(dir).and_then(|folder| folder.sync_all()) {
        tracing::warn!(dir = %dir.display(), %err, "cannot sync the folder");
    }
}

/// Keeps the versions named in `keep` (the new one, the one it replaced, the
/// one this process runs from, the last one that started and those of an
/// open trial, which it may roll back to) and anything else goes, leftovers
/// of an interrupted install among them.
async fn prune(versions: &Path, keep: &[Option<&str>]) {
    let mut entries = match tokio::fs::read_dir(versions).await {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(versions = %versions.display(), %err, "cannot list old releases");
            return;
        }
    };
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(err) => {
                tracing::warn!(versions = %versions.display(), %err, "cannot list old releases");
                return;
            }
        };
        let name = entry.file_name();
        if keep.iter().flatten().any(|kept| name == **kept) {
            continue;
        }
        let path = entry.path();
        match remove_entry(&path).await {
            Ok(()) => tracing::info!(path = %path.display(), "removed an old release"),
            Err(err) => tracing::warn!(path = %path.display(), %err, "cannot remove an old release"),
        }
    }
}

/// Removes a file, link or whole folder, never following a link; `Ok` when
/// nothing is there.
async fn remove_entry(path: &Path) -> io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || remove_now(&path))
        .await
        .map_err(io::Error::other)?
}

/// [`remove_entry`], blocking.
fn remove_now(path: &Path) -> io::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) => Err(err),
    };
    match removed {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

pub(super) fn is_tag(tag: &str) -> bool {
    tag.strip_prefix('v').and_then(crate::releases::version).is_some()
}

pub(super) fn versions_dir(root: &Path) -> PathBuf {
    root.join(VERSIONS)
}

pub(super) fn version_dir(root: &Path, tag: &str) -> PathBuf {
    versions_dir(root).join(tag)
}

/// The tag `current` names, when it is the `versions/vX.Y.Z` link this
/// module writes.
pub(super) fn current_tag(root: &Path) -> Option<String> {
    let target = std::fs::read_link(root.join(CURRENT)).ok()?;
    let mut components = target.components();
    let (Some(versions), Some(tag), None) = (components.next(), components.next(), components.next()) else {
        return None;
    };
    let tag = tag.as_os_str().to_str()?;
    (versions.as_os_str() == VERSIONS && is_tag(tag)).then(|| tag.to_owned())
}

/// The version folder this process runs from, when it was started from one. A
/// whole AppImage runs from its own mount, and only `$APPIMAGE` says where it is.
pub(super) fn running_version(root: &Path) -> Option<String> {
    let versions = root.join(VERSIONS).canonicalize().ok()?;
    let version_of = |path: PathBuf| {
        let inside = path.strip_prefix(&versions).ok()?;
        inside.components().next()?.as_os_str().to_str().map(str::to_owned)
    };
    std::env::current_exe().ok().and_then(version_of).or_else(|| {
        let appimage = PathBuf::from(std::env::var_os("APPIMAGE")?);
        appimage.canonicalize().ok().and_then(version_of)
    })
}

/// The release whose launcher `launcher` is, as [`build`] returns it.
pub(super) fn launcher_tag(root: &Path, launcher: &Path) -> Option<String> {
    let inside = launcher.strip_prefix(root.join(VERSIONS)).ok()?;
    let mut components = inside.components();
    let (Some(tag), Some(file), None) = (components.next(), components.next(), components.next()) else {
        return None;
    };
    let tag = tag.as_os_str().to_str()?;
    (file.as_os_str() == LAUNCHER && is_tag(tag)).then(|| tag.to_owned())
}

/// A release in decanter's own folder to start instead of the running decanter.
pub(super) struct Installed {
    pub(super) tag: String,
    pub(super) version: (u64, u64, u64),
    pub(super) launcher: PathBuf,
}

/// The launcher of the release `current` holds, when it is newer than
/// `running`, the version of the AppImage `opened`, or another build of that
/// version installed over it ([`take_over`]), and everything on the way to it is this user's alone; never
/// for a process already started from a version folder, so a release whose
/// own version reads older than its tag can't hand over to itself forever.
pub(super) fn newer(root: &Path, running: (u64, u64, u64), opened: &Path) -> Option<Installed> {
    if running_version(root).is_some() {
        return None;
    }
    let tag = current_tag(root)?;
    let installed = tag.strip_prefix('v').and_then(crate::releases::version)?;
    let versions = root.join(VERSIONS);
    let version = versions.join(&tag);
    if installed < running || (installed == running && !takes_over(&version, opened)) {
        return None;
    }
    let launcher = version.join(LAUNCHER);
    let trusted = [root, versions.as_path(), version.as_path(), launcher.as_path()]
        .into_iter()
        .all(platform::is_owner_only)
        && launcher.is_file();
    if !trusted {
        tracing::warn!(version = %version.display(), "decanter's installed release isn't this user's alone, not using it");
        return None;
    }
    Some(Installed {
        tag,
        version: installed,
        launcher,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::manifest::TreePath;
    use super::*;

    const TAG: &str = "v9.0.0";
    const CONTENT: &[u8] = b"#!/bin/sh\n";

    fn manifest(tag: &str, content: &[u8], packed: &[u8]) -> Result<Manifest, InstallError> {
        Ok(Manifest {
            digest: Sha256Digest::new(Sha256::digest([tag.as_bytes(), content].concat()).into()),
            tag: tag.to_owned(),
            files: vec![File {
                path: TreePath::parse(LAUNCHER).map_err(InstallError::BadManifest)?,
                mode: 0o755,
                size: u64::try_from(content.len()).unwrap_or_default(),
                sha256: Sha256Digest::new(Sha256::digest(content).into()),
                object_size: u64::try_from(packed.len()).unwrap_or_default(),
                patches: Vec::new(),
            }],
            links: Vec::new(),
        })
    }

    async fn install(root: &Path, tag: &str, content: &[u8]) -> Result<PathBuf, InstallError> {
        let claim = Claim::take(root).await?;
        let packed = zstd::encode_all(content, 1).map_err(|err| write_error(root, &err))?;
        let fetch = async |_: Asset<'_>| {
            // Long enough for the other install to reach its own staging.
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(packed.clone())
        };
        let plan = plan(manifest(tag, content, &packed)?, Some(&root.join(CURRENT)));
        build(plan, root, &claim, fetch).await
    }

    async fn temp_root(name: &str) -> Result<PathBuf, InstallError> {
        let root = std::env::temp_dir().join(format!("decanter-{name}-{}", std::process::id()));
        platform::create_private_dir(&root)
            .await
            .map_err(|err| write_error(&root, &err))?;
        Ok(root)
    }

    fn started(root: &Path) -> Option<Vec<u8>> {
        newer(root, (0, 0, 1), Path::new("")).and_then(|installed| std::fs::read(installed.launcher).ok())
    }

    #[tokio::test]
    async fn two_decanters_installing_at_once_both_finish() -> Result<(), InstallError> {
        // The last case is a release published again between the two.
        for (name, tags, second_build) in [
            ("same", [TAG, TAG], b"one"),
            ("other", [TAG, "v9.0.1"], b"one"),
            ("again", [TAG, TAG], b"two"),
        ] {
            let root = temp_root(&format!("claim-{name}")).await?;
            let (first, second) = tokio::join!(install(&root, tags[0], b"one"), async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                install(&root, tags[1], second_build).await
            });
            let content = started(&root);
            let is_clean = !root.join(VERSIONS).join(format!(".{TAG}.replaced")).exists();
            remove_entry(&root).await.map_err(|err| write_error(&root, &err))?;

            first?;
            second?;
            assert_eq!(content.as_deref(), Some(second_build.as_slice()), "{name}");
            assert!(is_clean);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_build_is_told_apart_by_its_digest_or_else_by_its_files() -> Result<(), InstallError> {
        let root = temp_root("told-apart").await?;
        install(&root, TAG, b"one").await?;
        let dir = version_dir(&root, TAG);
        let (one, two) = (manifest(TAG, b"one", b"packed")?, manifest(TAG, b"two", b"packed")?);
        let by_digest = [is_build(&dir, one), is_build(&dir, two)];
        let record = dir.join(BUILD);
        std::fs::remove_file(&record).map_err(|err| write_error(&record, &err))?;
        let (one, two) = (manifest(TAG, b"one", b"packed")?, manifest(TAG, b"two", b"packed")?);
        let by_files = [is_build(&dir, one), is_build(&dir, two)];
        remove_entry(&root).await.map_err(|err| write_error(&root, &err))?;

        assert_eq!(by_digest, [true, false]);
        assert_eq!(by_files, [true, false]);
        Ok(())
    }

    fn decoded(packed: &[u8], prefix: Option<&[u8]>, size: usize) -> Result<Vec<u8>, InstallError> {
        let out = std::env::temp_dir().join(format!("decanter-decode-{}", uuid::Uuid::new_v4().simple()));
        let size = u64::try_from(size).unwrap_or(u64::MAX);
        let digest = decode(packed, prefix, size, &out);
        let written = std::fs::read(&out);
        drop(std::fs::remove_file(&out));
        let digest = digest?;
        let written = written.map_err(|err| write_error(&out, &err))?;
        check(&out, digest, Sha256Digest::new(Sha256::digest(&written).into()))?;
        Ok(written)
    }

    #[test]
    fn only_a_single_frame_of_the_listed_size_decodes() -> Result<(), InstallError> {
        let packed = zstd::encode_all(CONTENT, 1).map_err(|err| write_error(Path::new("packed"), &err))?;
        assert_eq!(decoded(&packed, None, CONTENT.len())?, CONTENT);

        let truncated = packed.get(..packed.len() - 1).unwrap_or_default();
        let followed = [packed.as_slice(), b"x"].concat();
        let doubled = [packed.as_slice(), packed.as_slice()].concat();
        // A frame header asking for a 4 GiB window.
        let huge_window = [0x28, 0xB5, 0x2F, 0xFD, 0x00, 0xB0, 0x01, 0x00, 0x00];
        for (name, bytes, size) in [
            ("longer than listed", packed.as_slice(), CONTENT.len() - 1),
            ("shorter than listed", packed.as_slice(), CONTENT.len() + 1),
            ("truncated", truncated, CONTENT.len()),
            ("empty", &[], CONTENT.len()),
            ("not zstd", CONTENT, CONTENT.len()),
            ("data after the frame", followed.as_slice(), CONTENT.len()),
            ("a second frame", doubled.as_slice(), CONTENT.len() * 2),
            ("window too large", &huge_window, 0),
        ] {
            assert!(decoded(bytes, None, size).is_err(), "{name}");
        }
        Ok(())
    }

    #[test]
    fn a_patch_rebuilds_the_file_only_against_its_own_base() -> Result<(), InstallError> {
        let zstd_error = |err: io::Error| write_error(Path::new("patch"), &err);
        let old: Vec<u8> = (0..=u8::MAX).cycle().take(4096).collect();
        let new = [old.as_slice(), b"new"].concat();
        let mut encoder = zstd::Encoder::with_ref_prefix(Vec::new(), 1, &old).map_err(zstd_error)?;
        encoder.write_all(&new).map_err(zstd_error)?;
        let packed = encoder.finish().map_err(zstd_error)?;

        assert_eq!(decoded(&packed, Some(&old), new.len())?, new);
        assert!(!decoded(&packed, None, new.len()).is_ok_and(|built| built == new));
        Ok(())
    }

    #[test]
    fn an_existing_file_is_never_written_over() -> Result<(), InstallError> {
        let out = std::env::temp_dir().join(format!("decanter-decode-kept-{}", std::process::id()));
        std::fs::write(&out, b"kept").map_err(|err| write_error(&out, &err))?;
        let packed = zstd::encode_all(CONTENT, 1).map_err(|err| write_error(&out, &err))?;
        let result = decode(&packed, None, u64::try_from(CONTENT.len()).unwrap_or_default(), &out);
        let kept = std::fs::read(&out).map_err(|err| write_error(&out, &err))?;
        std::fs::remove_file(&out).map_err(|err| write_error(&out, &err))?;
        assert!(result.is_err());
        assert_eq!(kept, b"kept");
        Ok(())
    }

    #[tokio::test]
    async fn a_release_published_again_under_the_same_tag_replaces_the_bad_build() -> Result<(), InstallError> {
        let root = temp_root("again").await?;
        let updated = async {
            install(&root, TAG, b"bad").await?;
            for _ in 0..3 {
                trial::fail_start(&root, TAG);
            }
            let rolled_back = (current_tag(&root), version_dir(&root, TAG).is_dir());
            let same = install(&root, TAG, b"bad").await;
            install(&root, TAG, b"fixed").await?;
            let fixed = started(&root);
            let is_allowed = trial::State::lock(&root).is_some_and(|state| state.allows(TAG));
            // The bad build's failures aren't the fixed one's.
            trial::fail_start(&root, TAG);
            trial::fail_start(&root, TAG);
            let survives = current_tag(&root);
            Ok::<_, InstallError>((rolled_back, same, fixed, is_allowed, survives))
        }
        .await;
        remove_entry(&root).await.map_err(|err| write_error(&root, &err))?;

        let (rolled_back, same, fixed, is_allowed, survives) = updated?;
        assert_eq!(rolled_back, (None, true));
        assert!(matches!(same, Err(InstallError::RolledBack(tag)) if tag == TAG));
        assert_eq!(fixed.as_deref(), Some(b"fixed".as_slice()));
        assert!(is_allowed);
        assert_eq!(survives.as_deref(), Some(TAG));
        Ok(())
    }

    #[tokio::test]
    async fn a_build_replaced_while_on_trial_or_trusted_leaves_nothing_to_the_next() -> Result<(), InstallError> {
        let root = temp_root("renew").await?;
        let updated = async {
            install(&root, TAG, b"bad").await?;
            trial::fail_start(&root, TAG);
            trial::fail_start(&root, TAG);
            install(&root, TAG, b"second").await?;
            trial::fail_start(&root, TAG);
            let after_trial = started(&root);
            if let Some(state) = trial::State::lock(&root) {
                state.confirm(TAG);
            }
            install(&root, TAG, b"third").await?;
            for _ in 0..3 {
                trial::fail_start(&root, TAG);
            }
            Ok::<_, InstallError>((after_trial, current_tag(&root)))
        }
        .await;
        remove_entry(&root).await.map_err(|err| write_error(&root, &err))?;

        let (after_trial, after_trusted) = updated?;
        assert_eq!(after_trial.as_deref(), Some(b"second".as_slice()));
        assert_eq!(after_trusted, None);
        Ok(())
    }
}
