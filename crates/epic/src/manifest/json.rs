// SPDX-License-Identifier: GPL-3.0-or-later
//! The JSON manifest of older builds (spec, 6.5). Its numbers are "blobs": strings of three decimal
//! digits per byte, least-significant byte first. Its GUIDs are 32 hex digits read as four
//! big-endian words, and every chunk's window is 1 MiB. Members decanter does not read are counted
//! and logged, never an error.
//!
//! It is read straight into what decanter keeps rather than through a `serde_json::Value`, which takes
//! 32 bytes for an element two or three bytes long: a hostile manifest under the download cap would take
//! over a gigabyte. A list stops being kept one past its cap, so its excess is counted and never held.

use core::fmt;
use core::marker::PhantomData;
use std::collections::HashMap;

use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::{
    Chunk, Guid, MAX_CHUNKS, MAX_FILES, MAX_PARTS, MAX_TAGS_PER_FILE, MAX_VERSION, MAX_WINDOW, ManifestError, Parsed,
    RawFile, RawPart, Sha1Digest,
};

/// `ManifestFileVersion` when a manifest leaves it out (spec, 6.5).
const DEFAULT_VERSION: u64 = 13;
/// A blob of a SHA-1 is the longest one read.
const MAX_BLOB_BYTES: usize = 20;

/// Members the spec names and decanter has no use for.
const UNUSED_MEMBERS: [&str; 7] = [
    "AppID",
    "PrereqIds",
    "PrereqName",
    "PrereqPath",
    "PrereqArgs",
    "ChunkFilesizeList",
    "CustomFields",
];

pub(super) fn parse(raw: &[u8]) -> Result<Parsed, ManifestError> {
    let root: Root = serde_json::from_slice(raw).map_err(|err| {
        tracing::warn!(%err, "epic JSON manifest could not be read");
        ManifestError::Malformed("the JSON manifest does not parse")
    })?;
    if root.unknown > 0 {
        tracing::info!(
            unknown = root.unknown,
            "epic JSON manifest has members decanter does not read"
        );
    }
    let version = root.version.map_or(DEFAULT_VERSION, |version| version.0);
    let feature_level = u32::try_from(version)
        .ok()
        .filter(|level| *level <= MAX_VERSION)
        .ok_or_else(|| ManifestError::UnsupportedVersion(u32::try_from(version).unwrap_or(u32::MAX)))?;
    if root.is_file_data {
        return Err(ManifestError::FileData);
    }
    let hashes = root
        .hashes
        .ok_or(ManifestError::Malformed("the JSON manifest has no chunk list"))?;
    let chunks = chunks(hashes, &root.groups.unwrap_or_default(), &root.shas.unwrap_or_default())?;
    let files = files(
        root.files
            .ok_or(ManifestError::Malformed("the JSON manifest has no file list"))?,
    )?;
    Ok(Parsed {
        feature_level,
        app_name: root.app_name.unwrap_or_default(),
        build_version: root.build_version.unwrap_or_default(),
        launch_exe: root.launch_exe.unwrap_or_default(),
        launch_command: root.launch_command.unwrap_or_default(),
        chunks,
        files,
    })
}

#[derive(Default)]
struct Root {
    version: Option<Number>,
    is_file_data: bool,
    app_name: Option<String>,
    build_version: Option<String>,
    launch_exe: Option<String>,
    launch_command: Option<String>,
    hashes: Option<Keyed<Number>>,
    shas: Option<Keyed<HexSha>>,
    groups: Option<Keyed<Number>>,
    files: Option<Files>,
    unknown: usize,
}

impl<'de> Deserialize<'de> for Root {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(RootVisitor)
    }
}

struct RootVisitor;

impl<'de> Visitor<'de> for RootVisitor {
    type Value = Root;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON manifest")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Root, A::Error> {
        let mut root = Root::default();
        while let Some(member) = map.next_key::<String>()? {
            match member.as_str() {
                "ManifestFileVersion" => root.version = Some(map.next_value()?),
                "bIsFileData" => root.is_file_data = map.next_value()?,
                "AppNameString" => root.app_name = map.next_value()?,
                "BuildVersionString" => root.build_version = map.next_value()?,
                "LaunchExeString" => root.launch_exe = map.next_value()?,
                "LaunchCommand" => root.launch_command = map.next_value()?,
                "ChunkHashList" => root.hashes = Some(map.next_value()?),
                "ChunkShaList" => root.shas = Some(map.next_value()?),
                "DataGroupList" => root.groups = Some(map.next_value()?),
                "FileManifestList" => root.files = Some(map.next_value()?),
                other => {
                    if !UNUSED_MEMBERS.contains(&other) {
                        root.unknown = root.unknown.saturating_add(1);
                    }
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(root)
    }
}

/// A member that maps chunk GUIDs to values, kept up to one past [`MAX_CHUNKS`].
struct Keyed<T>(HashMap<Guid, T>);

impl<T> Default for Keyed<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Keyed<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(KeyedVisitor(PhantomData))
    }
}

struct KeyedVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for KeyedVisitor<T> {
    type Value = Keyed<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object keyed by chunk GUID")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Keyed<T>, A::Error> {
        let mut kept = HashMap::new();
        while kept.len() <= MAX_CHUNKS {
            let Some((HexGuid(guid), value)) = map.next_entry()? else {
                return Ok(Keyed(kept));
            };
            kept.insert(guid, value);
        }
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Keyed(kept))
    }
}

/// `FileManifestList`, kept up to one past [`MAX_FILES`].
struct Files(Vec<File>);

impl<'de> Deserialize<'de> for Files {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(FilesVisitor)
    }
}

struct FilesVisitor;

impl<'de> Visitor<'de> for FilesVisitor {
    type Value = Files;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of files")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Files, A::Error> {
        let mut kept = Vec::new();
        while kept.len() <= MAX_FILES {
            let Some(file) = seq.next_element()? else {
                return Ok(Files(kept));
            };
            kept.push(file);
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Files(kept))
    }
}

#[derive(Deserialize)]
struct File {
    #[serde(rename = "Filename")]
    name: String,
    #[serde(rename = "FileHash")]
    hash: BlobSha,
    #[serde(rename = "InstallTags", default)]
    install_tags: Count,
    #[serde(rename = "FileChunkParts", default)]
    parts: Vec<Part>,
}

/// A list only its length is wanted of.
#[derive(Default)]
struct Count(usize);

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(CountVisitor)
    }
}

struct CountVisitor;

impl<'de> Visitor<'de> for CountVisitor {
    type Value = Count;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Count, A::Error> {
        let mut count = 0_usize;
        while seq.next_element::<IgnoredAny>()?.is_some() {
            count = count.saturating_add(1);
        }
        Ok(Count(count))
    }
}

#[derive(Deserialize)]
struct Part {
    #[serde(rename = "Guid")]
    guid: HexGuid,
    #[serde(rename = "Offset")]
    offset: Narrow,
    #[serde(rename = "Size")]
    size: Narrow,
}

/// The chunks `ChunkHashList` names, with their group and SHA-1 from the lists beside it.
fn chunks(hashes: Keyed<Number>, groups: &Keyed<Number>, shas: &Keyed<HexSha>) -> Result<Vec<Chunk>, ManifestError> {
    if [hashes.0.len(), groups.0.len(), shas.0.len()]
        .iter()
        .any(|count| *count > MAX_CHUNKS)
    {
        return Err(ManifestError::TooMany {
            what: "chunks",
            limit: MAX_CHUNKS,
        });
    }
    let mut chunks = Vec::with_capacity(hashes.0.len());
    for (guid, hash) in hashes.0 {
        let group = groups.0.get(&guid).ok_or(ManifestError::Malformed(
            "a chunk of the JSON manifest has no data group",
        ))?;
        chunks.push(Chunk {
            guid,
            rolling_hash: hash.0,
            sha1: shas.0.get(&guid).map(|sha1| sha1.0),
            group: u8::try_from(group.0).map_err(|_| ManifestError::Malformed("a chunk's data group is past 255"))?,
            window_size: MAX_WINDOW,
            secret: Guid([0; 4]),
        });
    }
    Ok(chunks)
}

fn files(Files(list): Files) -> Result<Vec<RawFile>, ManifestError> {
    if list.len() > MAX_FILES {
        return Err(ManifestError::TooMany {
            what: "files",
            limit: MAX_FILES,
        });
    }
    if list.iter().any(|file| file.install_tags.0 > MAX_TAGS_PER_FILE) {
        return Err(ManifestError::TooMany {
            what: "install tags of a file",
            limit: MAX_TAGS_PER_FILE,
        });
    }
    let parts = list
        .iter()
        .fold(0_usize, |sum, file| sum.saturating_add(file.parts.len()));
    if parts > MAX_PARTS {
        return Err(ManifestError::TooMany {
            what: "chunk parts",
            limit: MAX_PARTS,
        });
    }
    Ok(list
        .into_iter()
        .map(|file| RawFile {
            name: file.name,
            symlink_target: String::new(),
            sha1: file.hash.0,
            parts: file
                .parts
                .into_iter()
                .map(|part| RawPart {
                    guid: part.guid.0,
                    offset: part.offset.0,
                    size: part.size.0,
                })
                .collect(),
            install_tags: file.install_tags.0,
        })
        .collect())
}

/// A blob's bytes, in the order it lists them.
fn blob(text: &str) -> Result<Vec<u8>, ManifestError> {
    let digits = text.as_bytes();
    if digits.len() % 3 != 0 || digits.len() > MAX_BLOB_BYTES * 3 || !digits.iter().all(u8::is_ascii_digit) {
        return Err(ManifestError::Malformed(
            "a JSON manifest number is not decimal triplets",
        ));
    }
    digits
        .chunks_exact(3)
        .map(|triplet| {
            let byte = triplet
                .iter()
                .fold(0_u32, |sum, digit| sum * 10 + u32::from(digit - b'0'));
            u8::try_from(byte).map_err(|_| ManifestError::Malformed("a JSON manifest number has a triplet past 255"))
        })
        .collect()
}

/// A blob read as a little-endian number; bytes past the eighth must be zero.
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct Number(u64);

impl TryFrom<String> for Number {
    type Error = ManifestError;

    fn try_from(text: String) -> Result<Self, ManifestError> {
        let bytes = blob(&text)?;
        if bytes.iter().skip(8).any(|byte| *byte != 0) {
            return Err(ManifestError::Malformed("a JSON manifest number does not fit 64 bits"));
        }
        Ok(Self(
            bytes
                .iter()
                .take(8)
                .rev()
                .fold(0_u64, |sum, byte| (sum << 8) | u64::from(*byte)),
        ))
    }
}

/// A chunk part's offset or size.
#[derive(Deserialize)]
#[serde(try_from = "Number")]
struct Narrow(u32);

impl TryFrom<Number> for Narrow {
    type Error = ManifestError;

    fn try_from(Number(value): Number) -> Result<Self, ManifestError> {
        u32::try_from(value)
            .map(Self)
            .map_err(|_| ManifestError::Malformed("a chunk part is past 4 GiB"))
    }
}

/// A file's SHA-1, which this form writes as a blob.
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct BlobSha(Sha1Digest);

impl TryFrom<String> for BlobSha {
    type Error = ManifestError;

    fn try_from(text: String) -> Result<Self, ManifestError> {
        blob(&text)?
            .try_into()
            .map(|bytes| Self(Sha1Digest(bytes)))
            .map_err(|_| ManifestError::Malformed("a JSON manifest file hash is not 20 bytes"))
    }
}

/// 32 hex digits as four big-endian words, the JSON form's reading (spec, 6.5).
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct HexGuid(Guid);

impl TryFrom<String> for HexGuid {
    type Error = ManifestError;

    fn try_from(text: String) -> Result<Self, ManifestError> {
        guid_hex(&text).map(Self)
    }
}

/// A chunk's SHA-1, which this form writes as 40 hex digits.
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct HexSha(Sha1Digest);

impl TryFrom<String> for HexSha {
    type Error = ManifestError;

    fn try_from(text: String) -> Result<Self, ManifestError> {
        sha_hex(&text).map(Self)
    }
}

fn guid_hex(text: &str) -> Result<Guid, ManifestError> {
    let malformed = || ManifestError::Malformed("a JSON manifest GUID is not 32 hex digits");
    if text.len() != 32 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(malformed());
    }
    let mut words = [0_u32; 4];
    for (index, word) in words.iter_mut().enumerate() {
        let digits = text.get(index * 8..index * 8 + 8).ok_or_else(malformed)?;
        *word = u32::from_str_radix(digits, 16).map_err(|_| malformed())?;
    }
    Ok(Guid(words))
}

fn sha_hex(text: &str) -> Result<Sha1Digest, ManifestError> {
    let malformed = || ManifestError::Malformed("a JSON manifest chunk SHA-1 is not 40 hex digits");
    if text.len() != 40 || !text.is_ascii() {
        return Err(malformed());
    }
    let mut out = [0_u8; 20];
    for (index, byte) in out.iter_mut().enumerate() {
        let digits = text.get(index * 2..index * 2 + 2).ok_or_else(malformed)?;
        *byte = u8::from_str_radix(digits, 16).map_err(|_| malformed())?;
    }
    Ok(Sha1Digest(out))
}

#[cfg(test)]
mod tests {
    use super::super::{MAX_TAGS_PER_FILE, Manifest, ManifestError, parse_manifest};

    const GUID: &str = "0123456789ABCDEF0123456789ABCDEF";
    const SHA_HEX: &str = "000102030405060708090a0b0c0d0e0f10111213";

    fn sha_blob() -> String {
        (0..20).map(|byte| format!("{byte:03}")).collect()
    }

    fn file(more: &str) -> String {
        format!(r#"{{"Filename":"bin/game.exe","FileHash":"{}"{more}}}"#, sha_blob())
    }

    /// The chunk lists come after the files and the groups after the hashes, since JSON has no order.
    fn manifest(files: &str, more: &str) -> String {
        format!(
            r#"{{"ManifestFileVersion":"013000000000","bIsFileData":false,"AppNameString":"App",
            "BuildVersionString":"1.0","LaunchExeString":"bin/game.exe","LaunchCommand":null,
            "FileManifestList":[{files}],"ChunkHashList":{{"{GUID}":"001002000000000000000000"}},
            "ChunkShaList":{{"{GUID}":"{SHA_HEX}"}},"DataGroupList":{{"{GUID}":"007"}}{more}}}"#
        )
    }

    fn part(offset: &str, size: &str) -> String {
        file(&format!(
            r#","FileChunkParts":[{{"Guid":"{GUID}","Offset":"{offset}","Size":"{size}"}}]"#
        ))
    }

    fn read(text: &str) -> Result<Manifest, ManifestError> {
        parse_manifest(text.as_bytes())
    }

    #[test]
    fn a_manifest_is_read_whole() -> Result<(), ManifestError> {
        let read = read(&manifest(
            &part("000001000000", "010000000000"),
            r#","CustomFields":{"a":"b"},"Unknown":[[1,{"x":null}]]"#,
        ))?;
        assert_eq!(read.feature_level(), 13);
        assert_eq!(
            [
                read.app_name(),
                read.build_version(),
                read.launch_exe(),
                read.launch_command()
            ],
            ["App", "1.0", "bin/game.exe", ""]
        );
        let chunks: Vec<_> = read
            .chunks()
            .iter()
            .map(|chunk| {
                (
                    chunk.guid.to_string(),
                    chunk.rolling_hash,
                    chunk.group,
                    chunk.sha1.map(|sha1| sha1.to_string()),
                )
            })
            .collect();
        assert_eq!(chunks, [(GUID.to_owned(), 513, 7, Some(SHA_HEX.to_owned()))]);
        let files: Vec<_> = read
            .files()
            .iter()
            .map(|file| (file.path().as_str(), file.sha1().to_string(), file.size()))
            .collect();
        assert_eq!(files, [("bin/game.exe", SHA_HEX.to_owned(), 10)]);
        let offsets: Vec<_> = read
            .files()
            .iter()
            .flat_map(|file| file.parts())
            .map(|part| part.offset)
            .collect();
        assert_eq!(offsets, [256]);
        Ok(())
    }

    #[test]
    fn a_manifest_with_a_bad_value_is_refused_whole() {
        for bad in [
            manifest(&part("256", "001"), ""),
            manifest(&part("01", "001"), ""),
            manifest(&part("000000000000001", "001"), ""),
            manifest(&part("000", "000").replace("Offset", "Elsewhere"), ""),
            manifest(&file("").replace("Filename", "Name"), ""),
            manifest(&file("").replace("019\"", "\""), ""),
            manifest(&file(r#","FileChunkParts":null"#), ""),
            manifest("", "").replace("\"007\"", "7"),
            manifest("", "").replace(GUID, "0123"),
            manifest("", "").replace(SHA_HEX, "zz"),
            manifest("", "").replace("DataGroupList", "Groups"),
            manifest("", "").replace("ChunkHashList", "Hashes"),
            manifest("", "").replace("FileManifestList", "Files"),
            manifest("", "") + "x",
            "{".to_owned(),
        ] {
            assert!(matches!(read(&bad), Err(ManifestError::Malformed(_))), "{bad}");
        }
    }

    #[test]
    fn what_decanter_does_not_install_is_named() {
        assert!(matches!(
            read(&manifest("", "").replace("false", "true")),
            Err(ManifestError::FileData)
        ));
        assert!(matches!(
            read(&manifest("", "").replace("013000000000", "025000000000")),
            Err(ManifestError::UnsupportedVersion(25))
        ));
        let tags = vec!["\"t\""; MAX_TAGS_PER_FILE + 1].join(",");
        assert!(matches!(
            read(&manifest(&file(&format!(r#","InstallTags":[{tags}]"#)), "")),
            Err(ManifestError::TooMany {
                limit: MAX_TAGS_PER_FILE,
                ..
            })
        ));
    }

    #[test]
    fn a_list_past_its_cap_is_refused_by_count() {
        let files = vec![file(""); super::MAX_FILES + 2].join(",");
        assert!(matches!(
            read(&manifest(&files, "")),
            Err(ManifestError::TooMany { what: "files", .. })
        ));
    }
}
