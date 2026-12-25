// SPDX-License-Identifier: GPL-3.0-or-later
//! A game's packs live beside its mods, in `<game mods dir>/packs/` (design, section 3): the recipe
//! as `<pack id>.toml` and this machine's notes as `<pack id>.local.toml`. Both are read with the
//! pack's size cap and replaced in one rename, so a crash mid-write never leaves half a file.

use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::{Error, MAX_PACK_BYTES, PackId, Result};

const PACKS: &str = "packs";

/// `game_dir` is the game's mods folder, `GameMods::dir`.
#[must_use]
#[inline]
pub fn pack_file(game_dir: &Path, id: &PackId) -> PathBuf {
    game_dir.join(PACKS).join(format!("{id}.toml"))
}

#[must_use]
#[inline]
pub fn local_file(game_dir: &Path, id: &PackId) -> PathBuf {
    game_dir.join(PACKS).join(format!("{id}.local.toml"))
}

/// `None` when the file does not exist.
pub(crate) fn read_capped(path: &Path) -> Result<Option<Vec<u8>>> {
    let io_error = |source| Error::Io {
        path: path.to_path_buf(),
        source,
    };
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error(err)),
    };
    let cap = u64::try_from(MAX_PACK_BYTES).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes).map_err(io_error)?;
    if bytes.len() > MAX_PACK_BYTES {
        return Err(Error::TooLarge);
    }
    Ok(Some(bytes))
}

pub(crate) fn write_replacing(path: &Path, text: &str) -> Result<()> {
    decanter_core::atomic::write(path, text.as_bytes()).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_writers_of_a_pack_never_fail_each_other() -> core::result::Result<(), Box<dyn core::error::Error>> {
        let dir = std::env::temp_dir().join(format!("decanter-modpack-file-{}", uuid::Uuid::new_v4()));
        let path = dir.join("pack.toml");
        let text = "x".repeat(4096);
        let refused = std::thread::scope(|scope| {
            [(); 4]
                .map(|()| scope.spawn(|| (0..100).filter(|_| write_replacing(&path, &text).is_err()).count()))
                .into_iter()
                .map(|writer| writer.join().unwrap_or(usize::MAX))
                .fold(0, usize::saturating_add)
        });
        let left = fs::read_dir(&dir)?.count();
        let kept = read_capped(&path);
        fs::remove_dir_all(&dir)?;
        assert_eq!((refused, left), (0, 1));
        assert_eq!(kept?, Some(text.into_bytes()));
        Ok(())
    }
}
