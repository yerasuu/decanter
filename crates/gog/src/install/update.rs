//! What installing over a game already on disk leaves alone and what it takes away: files of the new
//! build that are there already aren't downloaded again, and files only the installed build shipped go.
//!
//! A file goes only when the build recorded as installed lists it, no depot of the new build and none
//! of another installed product does, and its bytes are still the ones that build shipped: one the
//! game or a mod changed since is theirs. When any of those lists can't be read, nothing goes.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context as _;
use decanter_core::{InstalledGame, Library, Storefront, platform};
use decanter_runtime::install::files::{has_size, inside};
use decanter_runtime::install::path::ManifestPath;

use super::download::PlannedDownload;
use super::journal::{KeptFile, Request};
use super::language::is_kept_regardless;
use super::plan::{MAX_CHUNK_SIZE, Plan, manifest_relative_path, parse_md5};
use crate::api::client::{BuildMeta, DepotFile, Sessionless};

/// A plan measured against what is on disk.
pub(super) struct Update {
    pub(super) downloads: Vec<PlannedDownload>,
    pub(super) kept: Vec<KeptFile>,
    /// `None` when the product isn't installed yet, or when its build's lists can't be read.
    pub(super) installed: Option<Installed>,
}

/// Each chunk's inflated size and MD5, in order.
type Chunks = Vec<(usize, [u8; 16])>;

/// What the depots say of a product being installed over.
pub(super) struct Installed {
    /// The build the lists below were compared with.
    pub(super) build_id: String,
    obsolete: Vec<(ManifestPath, Chunks)>,
    /// Every path the new build or another installed product lists, in any language.
    listed: Vec<ManifestPath>,
}

/// Tells the blocking hash loop to end when the plan it works for is dropped by a pause or a cancel.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(super) async fn prepare(library: &Library, request: &Request, plan: &Plan) -> anyhow::Result<Update> {
    let owner = request.parent_id.as_deref().unwrap_or(&request.product_id);
    let install_dir = library
        .read_manifest(&request.account_id, Storefront::Gog, owner)
        .filter(|_| request.parent_id.is_some())
        .map_or_else(|| plan.install_directory.clone(), |game| game.install_dir);
    let (downloads, kept) = match library.install_dir(&install_dir) {
        Some(install_root) => crate::achv_try!(split(install_root, plan.downloads()).await),
        None => (plan.downloads(), Vec::new()),
    };
    tracing::info!(
        product_id = request.product_id,
        kept_files = kept.len(),
        download_files = downloads.len(),
        "compared the plan with the files on disk"
    );
    Ok(Update {
        downloads,
        kept,
        installed: installed(library, request, &plan.version).await,
    })
}

/// The files of `downloads` still to fetch, and those `install_root` already holds byte for byte.
async fn split(
    install_root: PathBuf,
    downloads: Vec<PlannedDownload>,
) -> anyhow::Result<(Vec<PlannedDownload>, Vec<KeptFile>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = StopOnDrop(Arc::clone(&stop));
    tokio::task::spawn_blocking(move || {
        let mut missing = Vec::with_capacity(downloads.len());
        let mut kept = Vec::new();
        for (position, download) in downloads.into_iter().enumerate() {
            if is_on_disk(&install_root, &download, &stop) {
                kept.push(KeptFile {
                    position,
                    size: download.size(),
                    path: download.relative_path,
                });
            } else {
                missing.push(download);
            }
        }
        (missing, kept)
    })
    .await
    .context("installed files check worker panicked")
}

fn is_on_disk(install_root: &Path, download: &PlannedDownload, stop: &AtomicBool) -> bool {
    let Ok(relative) = ManifestPath::parse(&download.relative_path) else {
        return false;
    };
    let chunks: Chunks = download.chunks.iter().map(|chunk| (chunk.size, chunk.md5)).collect();
    let checked = inside(install_root, &relative).and_then(|path| {
        if !crate::achv_try!(holds(&path, &chunks, stop)) {
            return Ok(false);
        }
        // Downloaded again rather than given its mode here, since the library isn't touched before the move.
        let mode = platform::file_mode(&crate::achv_try!(std::fs::metadata(&path)));
        Ok(!download.is_executable || mode.is_none_or(|bits| bits & 0o100 != 0))
    });
    checked.unwrap_or_else(|err| {
        tracing::warn!(path = download.relative_path, error = %err, "couldn't check an installed file, downloading it");
        false
    })
}

/// Whether `path` is a regular file holding exactly `chunks`; false too once `stop` is set.
fn holds(path: &Path, chunks: &[(usize, [u8; 16])], stop: &AtomicBool) -> io::Result<bool> {
    let size = chunks
        .iter()
        .map(|&(size, _)| u64::try_from(size).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add);
    if !crate::achv_try!(has_size(path, size)) {
        return Ok(false);
    }
    let mut file = crate::achv_try!(std::fs::File::open(path));
    let mut buffer = Vec::new();
    for &(size, md5) in chunks {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        buffer.resize(size, 0);
        crate::achv_try!(file.read_exact(&mut buffer));
        if md5::compute(&buffer).0 != md5 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Compares the build `request`'s product is recorded at with `build_id`, the one replacing it.
pub(super) async fn installed(library: &Library, request: &Request, build_id: &str) -> Option<Installed> {
    let owner = request.parent_id.as_deref().unwrap_or(&request.product_id);
    let game = library.read_manifest(&request.account_id, Storefront::Gog, owner)?;
    let recorded = match &request.parent_id {
        Some(_) => game.dlcs.get(&request.product_id)?.build_id.clone(),
        None => game.build_id.clone(),
    };
    match read_lists(request, &game, &recorded, build_id).await {
        Ok(installed) => Some(installed),
        Err(err) => {
            tracing::warn!(
                product_id = request.product_id,
                installed_build = recorded,
                build_id,
                error = %format_args!("{err:#}"),
                "couldn't read what the installed build shipped, leaving its obsolete files"
            );
            None
        }
    }
}

async fn read_lists(
    request: &Request,
    game: &InstalledGame,
    recorded: &str,
    build_id: &str,
) -> anyhow::Result<Installed> {
    let numeric = |id: &str| id.parse::<i64>().context("GOG product id must be numeric");
    let owner = crate::achv_try!(numeric(&game.game_id));
    let content = crate::achv_try!(numeric(&request.product_id));
    let token = crate::achv_try!(super::live_token(&request.account_id).await);
    let http = crate::achv_try!(Sessionless::new().context("building the GOG HTTP client"));
    let system = platform::game_system();
    let builds = crate::achv_try!(crate::depot::get_builds(&http, token.expose(), owner, system).await);

    // The new build first: the installed products are compared with it as well as with their own.
    let mut products = vec![(owner, game.build_id.as_str())];
    for (id, dlc) in &game.dlcs {
        products.push((crate::achv_try!(numeric(id)), dlc.build_id.as_str()));
    }
    let mut metas: HashMap<&str, BuildMeta> = HashMap::new();
    for id in [build_id, recorded]
        .into_iter()
        .chain(products.iter().map(|&(_, build)| build))
    {
        if metas.contains_key(id) {
            continue;
        }
        let build = crate::achv_try!(
            crate::depot::select_build_by_id(&builds, id).with_context(|| format!("GOG no longer offers build {id}"))
        );
        let meta = crate::achv_try!(http.build_meta(token.expose(), &build.link).await);
        metas.insert(id, meta);
    }
    let meta_of = |id: &str| metas.get(id).with_context(|| format!("build {id} wasn't read"));

    let wanted = game.language.clone().map(|tag| vec![tag]);
    let before = crate::depot::select_depots(crate::achv_try!(meta_of(recorded)), content, system, wanted.as_deref());
    let mut shipped = Vec::new();
    for depot in before.depots {
        shipped.extend(crate::achv_try!(http.depot_files(&depot.manifest).await));
    }

    // In every language: a language the game no longer uses is removed only when the user asks (#1133).
    let mut manifests = HashSet::new();
    let mut listed = Vec::new();
    let others = products.iter().copied().filter(|&(product, _)| product != content);
    let current = products
        .iter()
        .map(|&(product, _)| product)
        .chain([content])
        .map(|product| (product, build_id));
    for (product, build) in others.chain(current) {
        for depot in crate::depot::product_depots(crate::achv_try!(meta_of(build)), product, system) {
            if manifests.insert(depot.manifest.as_str()) {
                listed.extend(crate::achv_try!(http.depot_files(&depot.manifest).await));
            }
        }
    }
    Ok(Installed::new(build_id, shipped, listed))
}

fn manifest_path(file: &DepotFile) -> Option<ManifestPath> {
    let relative = manifest_relative_path(&file.path)?;
    ManifestPath::parse(&relative.to_string_lossy()).ok()
}

impl Installed {
    /// `shipped` is what the installed build put there, `listed` what has to stay. Compared ignoring
    /// case, since on a file system that does both names are one file.
    fn new(build_id: &str, shipped: Vec<DepotFile>, listed: Vec<DepotFile>) -> Self {
        let listed: HashMap<String, ManifestPath> = listed
            .iter()
            .filter_map(manifest_path)
            .map(|path| (path.folded(), path))
            .collect();
        // Two depots can ship one path, and the later one is what was installed.
        let shipped: HashMap<String, (ManifestPath, Chunks)> = shipped
            .iter()
            .filter_map(|file| {
                let path = manifest_path(file)?;
                let chunks = file
                    .chunks
                    .iter()
                    .map(|chunk| {
                        let size = usize::try_from(chunk.size)
                            .ok()
                            .filter(|&size| size <= MAX_CHUNK_SIZE)?;
                        Some((size, parse_md5(&chunk.md5)?))
                    })
                    .collect::<Option<Chunks>>()?;
                Some((path.folded(), (path, chunks)))
            })
            .collect();
        Self {
            build_id: build_id.to_owned(),
            obsolete: shipped
                .into_iter()
                .filter(|(folded, (path, _))| !listed.contains_key(folded) && !is_kept_regardless(path.as_str()))
                .map(|(_, file)| file)
                .collect(),
            listed: listed.into_values().collect(),
        }
    }

    /// Deletes the obsolete files still as they were shipped. Best-effort: one that can't be read or
    /// deleted stays, and the update stands.
    pub(super) async fn remove_obsolete(&mut self, install_root: &Path, product_id: &str) {
        let obsolete = std::mem::take(&mut self.obsolete);
        if obsolete.is_empty() {
            return;
        }
        let install_root = install_root.to_path_buf();
        let removed = tokio::task::spawn_blocking(move || {
            let (mut removed, mut left) = (0usize, 0usize);
            for (relative, chunks) in &obsolete {
                match remove_shipped(&install_root, relative, chunks) {
                    Ok(true) => removed += 1,
                    Ok(false) => left += 1,
                    Err(err) => {
                        left += 1;
                        tracing::warn!(path = relative.as_str(), error = %err, "couldn't remove an obsolete file");
                    }
                }
            }
            (removed, left)
        })
        .await;
        match removed {
            Ok((removed, left)) => {
                tracing::info!(
                    product_id,
                    removed,
                    left,
                    "removed the files the new build no longer ships"
                );
            }
            Err(err) => tracing::warn!(product_id, error = %err, "obsolete files worker panicked"),
        }
    }

    /// The bytes on disk of every file the installed products list; `None` when they can't be measured.
    pub(super) async fn size_on_disk(self, install_root: &Path) -> Option<u64> {
        let install_root = install_root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            self.listed
                .iter()
                .filter_map(|path| std::fs::symlink_metadata(install_root.join(path.as_path())).ok())
                .filter(std::fs::Metadata::is_file)
                .map(|meta| meta.len())
                .fold(0, u64::saturating_add)
        })
        .await
        .inspect_err(|err| tracing::warn!(error = %err, "installed size worker panicked"))
        .ok()
    }
}

/// `false` when the file is gone already or no longer holds what was shipped.
fn remove_shipped(install_root: &Path, relative: &ManifestPath, chunks: &[(usize, [u8; 16])]) -> io::Result<bool> {
    let path = crate::achv_try!(inside(install_root, relative));
    if !crate::achv_try!(holds(&path, chunks, &AtomicBool::new(false))) {
        tracing::debug!(
            path = relative.as_str(),
            "obsolete file missing or changed since, leaving it"
        );
        return Ok(false);
    }
    crate::achv_try!(std::fs::remove_file(&path));
    tracing::debug!(path = relative.as_str(), "removed an obsolete file");
    Ok(true)
}

/// How many of the files a plan left where they were are no longer there: another profile's uninstall
/// can delete the folder while this one downloads.
pub(super) async fn count_missing(install_root: &Path, kept: &[KeptFile]) -> usize {
    let mut missing = 0;
    for file in kept {
        let is_there = tokio::fs::symlink_metadata(install_root.join(&file.path))
            .await
            .is_ok_and(|meta| meta.is_file() && meta.len() == file.size);
        if !is_there {
            missing += 1;
        }
    }
    missing
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::api::client::DepotChunk;

    fn depot(files: &[(&str, &str)]) -> Vec<DepotFile> {
        files
            .iter()
            .map(|(path, content)| DepotFile {
                path: path.replace('/', "\\"),
                chunks: vec![DepotChunk {
                    compressed_md5: String::new(),
                    md5: format!("{:x}", md5::compute(content)),
                    size: u64::try_from(content.len()).unwrap_or_default(),
                }],
                flags: Vec::new(),
            })
            .collect()
    }

    pub(in crate::install) fn installed(
        build_id: &str,
        shipped: &[(&str, &str)],
        listed: &[(&str, &str)],
    ) -> Installed {
        Installed::new(build_id, depot(shipped), depot(listed))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_obsolete_file_behind_a_linked_folder_stays() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("decanter-obsolete-link-{}", std::process::id()));
        let (game, elsewhere) = (root.join("game"), root.join("elsewhere"));
        std::fs::create_dir_all(&game)?;
        std::fs::create_dir_all(&elsewhere)?;
        std::fs::write(elsewhere.join("b"), "shipped")?;
        std::os::unix::fs::symlink(&elsewhere, game.join("data"))?;
        installed("B", &[("data/b", "shipped")], &[])
            .remove_obsolete(&game, "2")
            .await;
        let kept = elsewhere.join("b").exists();
        std::fs::remove_dir_all(&root)?;

        assert!(kept);
        Ok(())
    }

    #[test]
    fn the_paths_of_a_build_keep_its_order() -> anyhow::Result<()> {
        let download = |path: &str| PlannedDownload {
            relative_path: path.to_owned(),
            chunks: Vec::new(),
            is_executable: false,
            owner: None,
        };
        let request: Request = serde_json::from_str(
            r#"{"kind":"install","account_id":"1","product_id":"2","parent_id":null,"title":"","branch":null,"build_id":null}"#,
        )?;
        let mut header = super::super::journal::Header::new(
            request,
            "B".to_owned(),
            "Game".to_owned(),
            None,
            &[download("b"), download("d")],
        )?;
        let kept = |position, path: &str| KeptFile {
            position,
            path: path.to_owned(),
            size: 0,
        };
        header.kept = vec![kept(0, "a"), kept(2, "c"), kept(4, "e")];
        assert_eq!(header.paths(), ["a", "b", "c", "d", "e"]);
        Ok(())
    }
}
