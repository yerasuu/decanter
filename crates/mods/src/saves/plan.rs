//! What linking a save folder would do to the play tree's own, read without changing anything.

use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use super::{Spot, names_below, variants};
use crate::game::GameMods;
use crate::path::ModPath;
use crate::tree::{self, Record};
use crate::{Error, Result};

const COMPARE_BUFFER: usize = 1 << 16;

/// A play tree's own save folders, file by file.
#[derive(Default)]
pub(super) struct Plan {
    /// Links decanter placed, and files the install has the same.
    pub(super) redundant: Vec<PathBuf>,
    pub(super) moves: Vec<(PathBuf, PathBuf)>,
    pub(super) differing: Vec<Differing>,
    /// Parents before their children.
    pub(super) folders: Vec<PathBuf>,
}

pub(super) struct Differing {
    pub(super) relative: PathBuf,
    pub(super) played: PathBuf,
    /// What the install has in its place; `None` for a link or device, which can't be a save of the
    /// install whatever it has.
    pub(super) real: Option<PathBuf>,
}

enum Occupant {
    Free(PathBuf),
    /// Already there under that name, or a file where one of its folders goes.
    Taken(PathBuf),
}

pub(super) fn plan(game: &GameMods, play: &Path, spot: &Spot, record: &Record) -> Result<Plan> {
    let mut plan = Plan::default();
    let Some(parent) = spot.play.parent() else {
        return Ok(plan);
    };
    for ancestor in parent.ancestors().take_while(|ancestor| ancestor.starts_with(play)) {
        match ancestor.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(Error::Escapes(ancestor.to_path_buf())),
            Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
            Err(err) => return Err(Error::io(ancestor)(err)),
        }
    }
    let ours = Ours {
        play,
        record,
        roots: [&game.install, &game.dir]
            .into_iter()
            .filter_map(|root| root.canonicalize().ok())
            .collect(),
    };
    let mut moving = HashMap::new();
    for name in variants(parent, spot.path.file_name())? {
        let folder = parent.join(name);
        let metadata = folder.symlink_metadata().map_err(Error::io(&folder))?;
        if metadata.is_dir() {
            plan.add_folder(&folder, &spot.real, &ours, &mut moving)?;
        } else if ours.placed(&folder, &metadata)? {
            plan.redundant.push(folder);
        } else {
            return Err(Error::NotAFile(folder));
        }
    }
    Ok(plan)
}

impl Plan {
    /// `moving` holds what is to be moved already, by its folded path, since two folders of the play
    /// tree may differ only in case.
    fn add_folder(
        &mut self,
        root: &Path,
        real: &Path,
        ours: &Ours<'_>,
        moving: &mut HashMap<String, PathBuf>,
    ) -> Result<()> {
        let mut pending = vec![(root.to_path_buf(), PathBuf::new())];
        while let Some((dir, below)) = pending.pop() {
            for entry in fs::read_dir(&dir).map_err(Error::io(&dir))? {
                let entry = entry.map_err(Error::io(&dir))?;
                let (at, relative) = (entry.path(), below.join(entry.file_name()));
                let metadata = at.symlink_metadata().map_err(Error::io(&at))?;
                if metadata.is_dir() {
                    pending.push((at, relative));
                } else if ours.placed(&at, &metadata)? {
                    self.redundant.push(at);
                } else if metadata.is_file() {
                    self.add_file(at, relative, real, moving)?;
                } else {
                    self.differing.push(Differing {
                        relative,
                        played: at,
                        real: None,
                    });
                }
            }
            self.folders.push(dir);
        }
        Ok(())
    }

    fn add_file(
        &mut self,
        at: PathBuf,
        relative: PathBuf,
        real: &Path,
        moving: &mut HashMap<String, PathBuf>,
    ) -> Result<()> {
        let folded = relative.to_string_lossy().to_lowercase();
        let taken = match moving.get(&folded) {
            Some(first) => Some((first.clone(), None)),
            None => match occupant(real, &relative)? {
                Occupant::Taken(other) => Some((other.clone(), Some(other))),
                Occupant::Free(to) => {
                    moving.insert(folded, at.clone());
                    self.moves.push((at.clone(), to));
                    None
                }
            },
        };
        match taken {
            None => {}
            Some((other, _)) if has_same_contents(&at, &other)? => self.redundant.push(at),
            Some((_, real)) => self.differing.push(Differing {
                relative,
                played: at,
                real,
            }),
        }
        Ok(())
    }
}

/// Tells what decanter placed in a play tree from what the game wrote there.
struct Ours<'tree> {
    play: &'tree Path,
    record: &'tree Record,
    /// A link into these holds nothing of its own, whoever made it.
    roots: Vec<PathBuf>,
}

impl Ours<'_> {
    fn placed(&self, at: &Path, metadata: &Metadata) -> Result<bool> {
        let path = names_below(self.play, at)
            .and_then(|names| ModPath::from_components(names.iter().map(String::as_str)).ok());
        if let Some(placed) = path.and_then(|path| self.record.links.get(&path))
            && tree::is_placed(at, placed)?
        {
            return Ok(true);
        }
        Ok(metadata.file_type().is_symlink()
            && at
                .canonicalize()
                .is_ok_and(|target| self.roots.iter().any(|root| target.starts_with(root))))
    }
}

/// What a Windows game would find in `real` at `relative`.
fn occupant(real: &Path, relative: &Path) -> Result<Occupant> {
    let mut at = real.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let name = component.as_os_str();
        let known = match name.to_str() {
            Some(name) if at.join(name).symlink_metadata().is_err() => {
                variants(&at, name)?.into_iter().next().map(Into::into)
            }
            Some(_) | None => None,
        };
        at.push(known.unwrap_or_else(|| name.to_owned()));
        match at.metadata() {
            Ok(metadata) if metadata.is_dir() && components.peek().is_some() => {}
            Ok(_) => return Ok(Occupant::Taken(at)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if at.symlink_metadata().is_ok() {
                    return Ok(Occupant::Taken(at));
                }
                at.extend(components);
                return Ok(Occupant::Free(at));
            }
            Err(err) => return Err(Error::io(&at)(err)),
        }
    }
    Ok(Occupant::Taken(at))
}

pub(super) fn has_same_contents(one: &Path, other: &Path) -> Result<bool> {
    let (one_metadata, other_metadata) = (one.metadata(), other.metadata());
    let (Ok(one_metadata), Ok(other_metadata)) = (one_metadata, other_metadata) else {
        return Ok(false);
    };
    if !one_metadata.is_file() || !other_metadata.is_file() || one_metadata.len() != other_metadata.len() {
        return Ok(false);
    }
    let mut one_file = File::open(one).map_err(Error::io(one))?;
    let mut other_file = File::open(other).map_err(Error::io(other))?;
    let mut one_chunk = Vec::with_capacity(COMPARE_BUFFER);
    let mut other_chunk = Vec::with_capacity(COMPARE_BUFFER);
    let limit = u64::try_from(COMPARE_BUFFER).unwrap_or(u64::MAX);
    loop {
        one_chunk.clear();
        other_chunk.clear();
        one_file
            .by_ref()
            .take(limit)
            .read_to_end(&mut one_chunk)
            .map_err(Error::io(one))?;
        other_file
            .by_ref()
            .take(limit)
            .read_to_end(&mut other_chunk)
            .map_err(Error::io(other))?;
        if one_chunk != other_chunk {
            return Ok(false);
        }
        if one_chunk.is_empty() {
            return Ok(true);
        }
    }
}
