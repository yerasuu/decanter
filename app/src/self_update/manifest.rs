//! The list of a release's files that scripts/release-manifest builds and
//! scripts/sign-release signs by hand (decision #1797). Its one signature
//! covers every file by hash, so nothing downloaded beside it needs its own;
//! nothing in it is used before the signature and every field were checked
//! here, once.

use std::collections::HashSet;
use std::fmt;

use minisign_verify::PublicKey;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::InstallError;

const FORMAT: u64 = 1;
const MAX_MANIFEST: u64 = 4 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
/// Far above the 84 MB binary, so only a hostile manifest reaches it.
pub(super) const MAX_FILE: u64 = 512 * 1024 * 1024;
const MAX_TREE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PATH: usize = 1024;
const MAX_NAME: usize = 255;
/// The file `hand_over` starts; a tree without it could never be run.
pub(super) const LAUNCHER: &str = "AppRun";

#[derive(Deserialize)]
struct Raw {
    version: u64,
    tag: String,
    arch: String,
    files: Vec<RawFile>,
    links: Vec<RawLink>,
    patches: Vec<RawPatch>,
}

#[derive(Deserialize)]
struct RawFile {
    path: String,
    mode: String,
    size: u64,
    sha256: String,
    object: String,
    object_size: u64,
}

#[derive(Deserialize)]
struct RawLink {
    path: String,
    target: String,
}

#[derive(Deserialize)]
struct RawPatch {
    path: String,
    from_sha256: String,
    to_sha256: String,
    asset: String,
    size: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub(super) const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Lowercase only, as the producer writes them, so the asset names
    /// built from a digest are the ones it uploaded.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut bytes = [0u8; 32];
        if text.len() != 64 || !text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(Self(bytes))
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// A path inside the release's AppDir: relative, `/`-separated, every
/// component a plain name, so joining it under a folder stays in that folder.
pub(super) struct TreePath(String);

impl TreePath {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        if text.is_empty() || text.len() > MAX_PATH || !text.split('/').all(is_plain_name) {
            return Err(format!("path {text:?} isn't a plain relative path"));
        }
        Ok(Self(text.to_owned()))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    fn depth(&self) -> usize {
        self.0.split('/').count()
    }
}

impl fmt::Display for TreePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-+@,=~".contains(&byte))
}

pub(super) struct Manifest {
    /// Of the signed text itself, which names every file by hash: two builds of
    /// one tag never share it.
    pub(super) digest: Sha256Digest,
    pub(super) tag: String,
    pub(super) files: Vec<File>,
    pub(super) links: Vec<Link>,
}

pub(super) struct File {
    pub(super) path: TreePath,
    /// `rwx` bits only, never group- or other-writable.
    pub(super) mode: u32,
    pub(super) size: u64,
    pub(super) sha256: Sha256Digest,
    /// Bytes of the compressed `obj-<sha256>.zst`, which is all the download of it ever reads.
    pub(super) object_size: u64,
    pub(super) patches: Vec<Patch>,
}

impl File {
    pub(super) fn object(&self) -> String {
        format!("obj-{}.zst", self.sha256)
    }
}

pub(super) struct Patch {
    pub(super) from_sha256: Sha256Digest,
    pub(super) asset: String,
    pub(super) size: u64,
}

pub(super) struct Link {
    pub(super) path: TreePath,
    /// Relative, and resolves inside the tree from the link's folder.
    pub(super) target: String,
}

/// Release `tag`'s manifest for this architecture, once its signature checks
/// out against `key` and names `tag`. `None` when the release has none (one
/// from before the manifests, or a missing architecture), so the caller
/// installs the whole AppImage instead.
pub(super) async fn fetch(
    client: &reqwest::Client,
    key: &PublicKey,
    tag: &str,
) -> Result<Option<Manifest>, InstallError> {
    let name = format!("manifest-{}.json", std::env::consts::ARCH);
    let Some(response) = super::asset(client, tag, &name).await? else {
        return Ok(None);
    };
    let text = super::body(response, MAX_MANIFEST, |_| {}).await?;
    let signature = super::signature(client, tag, &format!("{name}.minisig")).await?;
    key.verify(&text, &signature, false)
        .map_err(|err| super::signature_error(&err))?;
    let expected = format!("decanter {tag}");
    if signature.trusted_comment() != expected {
        return Err(InstallError::WrongRelease {
            expected,
            found: signature.trusted_comment().to_owned(),
        });
    }
    let raw = serde_json::from_slice(&text).map_err(|err| InstallError::BadManifest(err.to_string()))?;
    let digest = Sha256Digest::new(Sha256::digest(&text).into());
    validate(raw, tag, digest).map(Some).map_err(InstallError::BadManifest)
}

fn validate(raw: Raw, tag: &str, digest: Sha256Digest) -> Result<Manifest, String> {
    if raw.version != FORMAT {
        return Err(format!("format {} isn't {FORMAT}", raw.version));
    }
    if raw.tag != tag {
        return Err(format!("lists {:?}, not {tag}", raw.tag));
    }
    if raw.arch != std::env::consts::ARCH {
        return Err(format!("is for {:?}, not {}", raw.arch, std::env::consts::ARCH));
    }
    if raw.files.len().saturating_add(raw.links.len()) > MAX_ENTRIES {
        return Err(format!("lists more than {MAX_ENTRIES} entries"));
    }
    let mut total = 0u64;
    let mut files = Vec::with_capacity(raw.files.len());
    for file in raw.files {
        let path = TreePath::parse(&file.path)?;
        let mode = parse_mode(&file.mode).ok_or_else(|| format!("{path}: mode {:?} isn't allowed", file.mode))?;
        if file.size > MAX_FILE {
            return Err(format!("{path}: {} bytes is over {MAX_FILE}", file.size));
        }
        total = total.saturating_add(file.size);
        let sha256 = Sha256Digest::parse(&file.sha256).ok_or_else(|| format!("{path}: malformed sha256"))?;
        let parsed = File {
            path,
            mode,
            size: file.size,
            sha256,
            object_size: file.object_size,
            patches: Vec::new(),
        };
        if file.object_size == 0 || file.object_size > super::files::object_limit(file.size) {
            return Err(format!(
                "{}: an object of {} bytes for a file of {}",
                parsed.path, file.object_size, file.size
            ));
        }
        if file.object != parsed.object() {
            return Err(format!(
                "{}: object {:?} isn't named by its hash",
                parsed.path, file.object
            ));
        }
        files.push(parsed);
    }
    if total > MAX_TREE {
        return Err(format!("{total} bytes in all is over {MAX_TREE}"));
    }
    let mut links = Vec::with_capacity(raw.links.len());
    for link in raw.links {
        let path = TreePath::parse(&link.path)?;
        if !stays_inside(&link.target, path.depth().saturating_sub(1)) {
            return Err(format!("{path}: link target {:?} leaves the tree", link.target));
        }
        links.push(Link {
            path,
            target: link.target,
        });
    }
    check_layout(&files, &links)?;
    attach_patches(&mut files, raw.patches)?;
    let launches = files
        .iter()
        .any(|file| file.path.as_str() == LAUNCHER && file.mode & 0o100 != 0);
    if !launches {
        return Err(format!("no executable {LAUNCHER}"));
    }
    Ok(Manifest {
        digest,
        tag: raw.tag,
        files,
        links,
    })
}

/// `0644`/`0755`-style modes: no setuid, setgid or sticky bit, nothing
/// writable by group or others (so `hand_over` still trusts the tree), and
/// readable by its owner.
fn parse_mode(text: &str) -> Option<u32> {
    // from_str_radix takes a leading `+`.
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mode = u32::from_str_radix(text, 8).ok()?;
    (mode & !0o755 == 0 && mode & 0o400 != 0).then_some(mode)
}

/// A link target is plain names, after at most `depth` leading `..`: with no
/// `..` past a name, nothing it goes through can climb out of the tree, even
/// when that name is itself a link.
fn stays_inside(target: &str, depth: usize) -> bool {
    let mut components = target.split('/').peekable();
    let mut climbed = 0usize;
    while components.next_if_eq(&"..").is_some() {
        climbed = climbed.saturating_add(1);
    }
    let mut names = 0usize;
    for component in components {
        if !is_plain_name(component) {
            return false;
        }
        names = names.saturating_add(1);
    }
    !target.is_empty() && target.len() <= MAX_PATH && climbed <= depth && names > 0
}

/// No path listed twice, and none both an entry and a folder holding
/// another, so every folder of the tree is one the installer made itself.
fn check_layout(files: &[File], links: &[Link]) -> Result<(), String> {
    let entries = files
        .iter()
        .map(|file| &file.path)
        .chain(links.iter().map(|link| &link.path));
    let mut seen = HashSet::with_capacity(files.len().saturating_add(links.len()));
    let mut folders = HashSet::new();
    for path in entries {
        if !seen.insert(path.as_str()) {
            return Err(format!("{path} is listed twice"));
        }
        let mut end = 0;
        for name in path.as_str().split('/') {
            if end > 0 {
                folders.insert(path.as_str().get(..end).unwrap_or_default());
                end = end.saturating_add(1);
            }
            end = end.saturating_add(name.len());
        }
    }
    seen.intersection(&folders)
        .next()
        .map_or(Ok(()), |path| Err(format!("{path} is both an entry and a folder")))
}

fn attach_patches(files: &mut [File], patches: Vec<RawPatch>) -> Result<(), String> {
    for patch in patches {
        let file = files
            .iter_mut()
            .find(|file| file.path.as_str() == patch.path)
            .ok_or_else(|| format!("patch for {:?}, which isn't listed", patch.path))?;
        let from_sha256 =
            Sha256Digest::parse(&patch.from_sha256).ok_or_else(|| format!("{}: malformed patch base", file.path))?;
        if Sha256Digest::parse(&patch.to_sha256) != Some(file.sha256) || from_sha256 == file.sha256 {
            return Err(format!("{}: patch doesn't lead to the listed file", file.path));
        }
        let expected = format!(
            "patch-{}-{}.zst",
            patch.from_sha256.get(..16).unwrap_or_default(),
            patch.to_sha256.get(..16).unwrap_or_default()
        );
        if patch.asset != expected {
            return Err(format!(
                "{}: patch {:?} isn't named by its hashes",
                file.path, patch.asset
            ));
        }
        if patch.size == 0 || patch.size > MAX_FILE {
            return Err(format!("{}: patch of {} bytes", file.path, patch.size));
        }
        file.patches.push(Patch {
            from_sha256,
            asset: patch.asset,
            size: patch.size,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::{Value, json};

    const TAG: &str = "v1.2.3";

    fn digest(fill: char) -> String {
        fill.to_string().repeat(64)
    }

    fn file(path: &str, fill: char) -> Value {
        let sha256 = digest(fill);
        json!({
            "path": path,
            "mode": "755",
            "size": 10,
            "sha256": sha256,
            "object": format!("obj-{sha256}.zst"),
            "object_size": 20,
        })
    }

    fn patch(path: &str, from: char, to: char) -> Value {
        let (from, to) = (digest(from), digest(to));
        let asset = format!(
            "patch-{}-{}.zst",
            from.get(..16).unwrap_or_default(),
            to.get(..16).unwrap_or_default()
        );
        json!({"path": path, "from_sha256": from, "to_sha256": to, "asset": asset, "size": 5})
    }

    fn release() -> Value {
        json!({
            "version": FORMAT,
            "tag": TAG,
            "arch": std::env::consts::ARCH,
            "files": [file(LAUNCHER, 'a'), file("usr/bin/decanter", 'b')],
            "links": [{"path": "usr/decanter", "target": "bin/decanter"}],
            "patches": [patch("usr/bin/decanter", 'c', 'b')],
        })
    }

    fn check(manifest: Value) -> Result<Manifest, String> {
        validate(
            serde_json::from_value(manifest).map_err(|err| err.to_string())?,
            TAG,
            Sha256Digest::new([0; 32].into()),
        )
    }

    fn changed(pointer: &str, value: Value) -> Result<Value, String> {
        let mut manifest = release();
        *manifest.pointer_mut(pointer).ok_or(pointer)? = value;
        Ok(manifest)
    }

    #[test]
    fn a_well_formed_manifest_is_accepted() -> Result<(), String> {
        let manifest = check(release())?;
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(manifest.links.len(), 1);
        assert_eq!(manifest.files.iter().map(|file| file.patches.len()).sum::<usize>(), 1);
        Ok(())
    }

    #[test]
    fn every_hostile_field_refuses_the_whole_manifest() -> Result<(), String> {
        let cases = [
            ("/version", json!(FORMAT + 1)),
            ("/tag", json!("v0.0.1")),
            ("/arch", json!("sparc")),
            ("/files/1/path", json!("../../.bashrc")),
            ("/files/1/path", json!("/etc/passwd")),
            ("/files/1/path", json!(LAUNCHER)),
            ("/files/1/mode", json!("4755")),
            ("/files/1/size", json!(MAX_FILE + 1)),
            ("/files/1/size", json!(u64::MAX)),
            ("/files/1/sha256", json!(digest('B'))),
            ("/files/1/object", json!("../obj.zst")),
            ("/files/1/object_size", json!(0)),
            ("/files/1/object_size", json!(u64::MAX)),
            ("/links/0/target", json!("../../outside")),
            ("/links/0/target", json!("/etc")),
            ("/links/0/path", json!("usr/bin")),
            ("/patches/0/path", json!("usr/bin/other")),
            ("/patches/0/from_sha256", json!("zz")),
            ("/patches/0/from_sha256", json!(digest('b'))),
            ("/patches/0/to_sha256", json!(digest('d'))),
            ("/patches/0/asset", json!("../patch.zst")),
            ("/patches/0/size", json!(0)),
            ("/patches/0/size", json!(MAX_FILE + 1)),
            ("/files/0/mode", json!("644")),
            ("/files/0/path", json!("NotTheLauncher")),
        ];
        for (pointer, value) in cases {
            assert!(check(changed(pointer, value.clone())?).is_err(), "{pointer} = {value}");
        }
        Ok(())
    }

    #[test]
    fn too_many_entries_or_too_large_a_tree_are_refused() -> Result<(), String> {
        let links = vec![json!({"path": "l", "target": "AppRun"}); MAX_ENTRIES];
        assert!(check(changed("/links", json!(links))?).is_err_and(|err| err.contains("entries")));
        let files: Vec<Value> = (0..5)
            .map(|index| {
                let mut entry = file(&format!("big{index}"), 'e');
                if let Some(size) = entry.get_mut("size") {
                    *size = json!(MAX_FILE);
                }
                entry
            })
            .collect();
        assert!(check(changed("/files", json!(files))?).is_err_and(|err| err.contains("in all")));
        Ok(())
    }

    #[test]
    fn tree_paths_are_plain_and_relative() {
        for good in [LAUNCHER, "usr/lib/libstdc++.so.6", ".DirIcon", "a/b@1=2,~"] {
            assert!(TreePath::parse(good).is_ok(), "{good:?}");
        }
        let long_name = "a".repeat(MAX_NAME + 1);
        let long_path = "a/".repeat(MAX_PATH / 2) + "a";
        for bad in [
            "", ".", "..", "/a", "a/", "a//b", "a/../b", "a/./b", "a\\b", "C:", "a b", "a\nb", "a\0b", "ñ", &long_name,
            &long_path,
        ] {
            assert!(TreePath::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn link_targets_stay_inside_the_tree() {
        assert!(stays_inside("a", 0));
        assert!(stays_inside("../a", 1));
        assert!(stays_inside("../../a/b", 2));
        let long = "a/".repeat(MAX_PATH / 2) + "a";
        for (target, depth) in [
            ("", 1),
            ("..", 1),
            ("../..", 2),
            ("../a", 0),
            ("../../a", 1),
            ("a/../b", 3),
            ("/a", 3),
            ("a/", 3),
            ("./a", 3),
            ("..\\a", 3),
            (long.as_str(), 3),
        ] {
            assert!(!stays_inside(target, depth), "{target:?} at {depth}");
        }
    }

    #[test]
    fn only_plain_owner_readable_modes_parse() {
        assert_eq!(parse_mode("644"), Some(0o644));
        assert_eq!(parse_mode("0755"), Some(0o755));
        for bad in [
            "", "4755", "2755", "1755", "775", "757", "044", "000", "00644", "8", "rwx", "-644", "+755", " 644",
        ] {
            assert_eq!(parse_mode(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_path_is_listed_once_and_never_also_a_folder() -> Result<(), String> {
        let link = |path: &str| {
            Ok::<_, String>(Link {
                path: TreePath::parse(path)?,
                target: String::from("x"),
            })
        };
        check_layout(&[], &[link("a/b")?, link("a/c")?, link("ab")?])?;
        for paths in [["a", "a"], ["a", "a/b"], ["a/b/c", "a/b"]] {
            let links = [link(paths[0])?, link(paths[1])?];
            assert!(check_layout(&[], &links).is_err(), "{paths:?}");
        }
        Ok(())
    }

    #[test]
    fn a_refused_patch_leaves_an_error() -> Result<(), String> {
        let mut files = check(release())?.files;
        let raw: RawPatch = serde_json::from_value(patch("missing", 'c', 'b')).map_err(|err| err.to_string())?;
        assert!(attach_patches(&mut files, vec![raw]).is_err());
        Ok(())
    }
}
