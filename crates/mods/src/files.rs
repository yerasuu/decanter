//! The TOML files decanter keeps beside the mods, read with a size cap and replaced in one rename
//! so a crash mid-write never leaves half a file behind.

use std::fs;
use std::io::{self, Read as _};
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Error, Result};

/// A `mod.toml` listing 200 000 files stays under this; anything larger was not written by decanter.
const MAX_TOML_BYTES: u64 = 64 << 20;

/// `None` when the file does not exist.
pub(crate) fn read<T>(path: &Path) -> Result<Option<T>>
where
    T: DeserializeOwned,
{
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::io(path)(err)),
    };
    let mut text = String::new();
    let read = file.take(MAX_TOML_BYTES.saturating_add(1)).read_to_string(&mut text);
    match read {
        Ok(count) if u64::try_from(count).unwrap_or(u64::MAX) > MAX_TOML_BYTES => {
            Err(Error::malformed(path, &"larger than decanter writes"))
        }
        Ok(_) => toml::from_str(decanter_core::bom::strip_str(&text, path))
            .map(Some)
            .map_err(|err| Error::malformed(path, &err)),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => Err(Error::malformed(path, &"not UTF-8")),
        Err(err) => Err(Error::io(path)(err)),
    }
}

pub(crate) fn write<T>(path: &Path, value: &T) -> Result<()>
where
    T: Serialize,
{
    let text = toml::to_string(value).map_err(|err| Error::malformed(path, &err))?;
    decanter_core::atomic::write(path, text.as_bytes()).map_err(Error::io(path))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn two_writers_of_a_record_never_fail_each_other() -> core::result::Result<(), Box<dyn core::error::Error>> {
        let dir = std::env::temp_dir().join(format!("decanter-mods-file-{}", uuid::Uuid::new_v4()));
        let path = dir.join("mod.toml");
        let value = BTreeMap::from([("name".to_owned(), "x".repeat(4096))]);
        let refused = std::thread::scope(|scope| {
            [(); 4]
                .map(|()| scope.spawn(|| (0..100).filter(|_| write(&path, &value).is_err()).count()))
                .into_iter()
                .map(|writer| writer.join().unwrap_or(usize::MAX))
                .fold(0, usize::saturating_add)
        });
        let left = fs::read_dir(&dir)?.count();
        let kept = read(&path);
        fs::remove_dir_all(&dir)?;
        assert_eq!((refused, left), (0, 1));
        assert_eq!(kept?, Some(value));
        Ok(())
    }
}
