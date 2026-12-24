use std::io;
use std::path::{Path, PathBuf};

use crate::{MAX_ENTRIES, MAX_MOD_BYTES, MAX_MOD_FILES, MAX_RATIO};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: {reason}", path.display())]
    Malformed { path: PathBuf, reason: String },
    #[error("{0:?} is not a path a mod may use")]
    InvalidPath(String),
    #[error("{0:?} is not a mod id")]
    InvalidId(String),
    #[error("{0:?} can't name a folder")]
    InvalidName(String),
    #[error("{0} is not inside a library's common folder")]
    NotAnInstall(String),
    #[error("{0:?} is kept for decanter's Galaxy hook and can't come from a mod")]
    Reserved(String),
    #[error("{first:?} and {second:?} are the same file for a Windows game")]
    Collision { first: String, second: String },
    #[error("{}: only files and folders can be part of a mod, not links or devices", .0.display())]
    NotAFile(PathBuf),
    #[error("{}: points outside its mod", .0.display())]
    Escapes(PathBuf),
    #[error("the folder holds no files")]
    Empty,
    #[error("a mod holds at most {MAX_MOD_FILES} files")]
    TooManyFiles,
    #[error("a mod holds at most {} GiB", MAX_MOD_BYTES >> 30)]
    TooLarge,
    #[error("the mod needs {needed} bytes and the library's disk has {free} free")]
    NoSpace { needed: u64, free: u64 },
    #[error("the folder is inside the game's own mods folder")]
    SourceInsideMods,
    #[error("no mod {0} for this game")]
    UnknownMod(String),
    #[error("slot {slot} is past the end of a load order of {count} mods")]
    InvalidSlot { slot: usize, count: usize },
    #[error("decanter reads zip, 7z and RAR archives, and this file is none of them")]
    UnknownFormat,
    #[error(
        "the archive is one part of a multi-volume set, which decanter doesn't open: extract the set and add the folder"
    )]
    MultiVolume,
    #[error("the archive is encrypted, which decanter doesn't open")]
    Encrypted,
    #[error("the archive can't be read: {0}")]
    Archive(String),
    #[error("{0:?} is a link or a device in the archive; only files and folders can be part of a mod")]
    LinkEntry(String),
    #[error("an archive holds at most {MAX_ENTRIES} entries")]
    TooManyEntries,
    #[error("{0:?} expands more than {MAX_RATIO} times its compressed size")]
    Ratio(String),
    #[error("{0:?} holds more data than the archive says")]
    Oversized(String),
    #[error("the archive needs {0} MiB of memory to decompress, more than decanter allows")]
    Memory(u64),
    #[error("the archive changed since it was read; add it again")]
    SourceChanged,
    #[error("cancelled")]
    Cancelled,
    #[error("{0:?} is not a DLL override decanter writes")]
    InvalidOverride(String),
    #[error("{0:?} can't be part of a mod's origin")]
    InvalidOrigin(String),
    #[error("the game's folder still holds files of its mods; turn them off so decanter puts its files back first")]
    Deployed,
    #[error("with mods on the game keeps its saves in a folder of its own, so its mods' saves can't be copied")]
    SavesNotLinked,
    #[error("{source}; the saves replaced before that are kept in {}", kept.display())]
    SavesInterrupted { kept: PathBuf, source: Box<Self> },
}

impl Error {
    pub(crate) fn io(path: &Path) -> impl FnOnce(io::Error) -> Self + '_ {
        move |source| Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }

    pub(crate) fn malformed(path: &Path, reason: &dyn core::fmt::Display) -> Self {
        Self::Malformed {
            path: path.to_path_buf(),
            reason: reason.to_string(),
        }
    }
}
