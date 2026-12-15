//! Installs a release file by file into decanter's own folder (decisions
//! #1797, #1801, #1807): `versions/<tag>/` holds each release's AppDir and
//! the `current` symlink names the one `hand_over` starts, so the AppImage
//! the user opened stays a launcher that is never rewritten. A file the
//! installed release already has is reused, one it holds the base of is
//! patched, and only the rest is downloaded whole; every file is checked
//! against the signed manifest before the tree is published.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use zstd::zstd_safe::{DCtx, DParameter, InBuffer, OutBuffer};

use super::manifest::{File, LAUNCHER, MAX_FILE, Manifest, Patch, Sha256Digest};
use super::{InstallError, trial, write_error};
use crate::platform;

const VERSIONS: &str = "versions";
const CURRENT: &str = "current";
const BUFFER: usize = 1024 * 1024;
/// The release patches are made with `--long=31` (scripts/release-manifest).
const WINDOW_LOG_MAX: u32 = 31;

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

/// zstd's worst case for incompressible input, with room for the frame header: what an
/// `object_size` of a manifest may claim at most.
pub(super) const fn object_limit(size: u64) -> u64 {
    size.saturating_add(size >> 8).saturating_add(128 * 1024)
}

/// The AppDir an update reuses and patches files from: the release
/// `current` holds, else the one the running AppImage mounted. Nothing read
/// from it is used before its hash matches the signed manifest.
pub(super) fn base(root: &Path) -> Option<PathBuf> {
    let current = root.join(CURRENT);
    if current.is_dir() {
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

/// Builds the release in `root/versions/<tag>` and points `current` at it,
/// returning the launcher to restart into. Until `current` is switched any
/// failure leaves everything as it was, and the caller installs the whole
/// AppImage instead; after it, old versions that can't be pruned are only
/// logged.
pub(super) async fn build(
    plan: Plan,
    root: &Path,
    mut fetch: impl AsyncFnMut(Asset<'_>) -> Result<Vec<u8>, InstallError>,
) -> Result<PathBuf, InstallError> {
    let tag = plan.manifest.tag.as_str();
    let versions = root.join(VERSIONS);
    let version = versions.join(tag);
    let previous = current_tag(root);
    if previous.as_deref() == Some(tag) {
        tracing::info!(tag, "release already installed file by file");
        return Ok(version.join(LAUNCHER));
    }
    platform::create_private_dir(&versions)
        .await
        .map_err(|err| write_error(&versions, &err))?;
    let staging = versions.join(format!(".{tag}.partial"));
    remove_entry(&staging)
        .await
        .map_err(|err| write_error(&staging, &err))?;
    let built = async {
        platform::create_private_dir(&staging)
            .await
            .map_err(|err| write_error(&staging, &err))?;
        fill(&plan, &staging, &mut fetch).await?;
        remove_entry(&version)
            .await
            .map_err(|err| write_error(&version, &err))?;
        tokio::fs::rename(&staging, &version)
            .await
            .map_err(|err| write_error(&version, &err))?;
        super::sync_dir(&versions).await;
        let (root, tag) = (root.to_owned(), tag.to_owned());
        blocking(move || switch(&root, &tag)).await
    }
    .await;
    if let Err(err) = built {
        if let Err(remove) = remove_entry(&staging).await {
            tracing::warn!(staging = %staging.display(), error = %remove, "cannot remove the partial release");
        }
        return Err(err);
    }
    tracing::info!(tag, previous = previous.as_deref(), "release installed file by file");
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
    Ok(version.join(LAUNCHER))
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

/// [`super::sync_dir`] for the callers that run before the async runtime exists.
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
    let removed = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => tokio::fs::remove_dir_all(path).await,
        Ok(_) => tokio::fs::remove_file(path).await,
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

pub(super) fn version_dir(root: &Path, tag: &str) -> PathBuf {
    root.join(VERSIONS).join(tag)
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

/// The version folder this process runs from, when it was started from one.
pub(super) fn running_version(root: &Path) -> Option<String> {
    let versions = root.join(VERSIONS).canonicalize().ok()?;
    let exe = std::env::current_exe().ok()?;
    let inside = exe.strip_prefix(&versions).ok()?;
    inside.components().next()?.as_os_str().to_str().map(str::to_owned)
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

/// A release installed file by file that is newer than the running decanter.
pub(super) struct Installed {
    pub(super) tag: String,
    pub(super) version: (u64, u64, u64),
    pub(super) launcher: PathBuf,
}

/// The launcher of the release `current` holds, when it is newer than
/// `running` and everything on the way to it is this user's alone; never
/// for a process already started from a version folder, so a release whose
/// own version reads older than its tag can't hand over to itself forever.
pub(super) fn newer(root: &Path, running: (u64, u64, u64)) -> Option<Installed> {
    if running_version(root).is_some() {
        return None;
    }
    let tag = current_tag(root)?;
    let installed = tag.strip_prefix('v').and_then(crate::releases::version)?;
    if installed <= running {
        return None;
    }
    let versions = root.join(VERSIONS);
    let version = versions.join(&tag);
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
