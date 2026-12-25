//! Keeps the art cache's folder within [`BUDGET`], dropping what was drawn longest ago. A file's
//! modification time is when it was last used, because libraries are often on `noatime` mounts.

use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Measured on a 1900-game library at scale 1: a game takes about 25 KB for its icon and covers, and
/// 220 KB more once its page has drawn the hero. That is some 8000 games with every page opened, and
/// still a few thousand at scale 2.
const BUDGET: u64 = 2 << 30;

/// Written between two sweeps, and so how far past [`BUDGET`] the folder may go.
const SWEEP_EVERY: u64 = 32 << 20;

/// Starts full so that the first file a session stores also trims what earlier ones left.
static UNSWEPT: AtomicU64 = AtomicU64::new(SWEEP_EVERY);

/// Coarse, to avoid a write each time an image is drawn.
const USE_GRANULARITY: Duration = Duration::from_secs(60 * 60);

/// Past this a `.part` belongs to a download that died, not to one still being written.
const PARTIAL_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Counts a file of `bytes` just stored in `dir`, and sweeps the folder on a blocking thread when
/// enough has been written. Must be called within the tokio runtime.
pub fn stored(dir: &Path, bytes: usize) {
    let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
    let earlier = UNSWEPT.fetch_add(bytes, Ordering::Relaxed);
    if earlier.saturating_add(bytes) < SWEEP_EVERY {
        return;
    }
    UNSWEPT.store(0, Ordering::Relaxed);
    let dir = dir.to_path_buf();
    drop(tokio::task::spawn_blocking(move || match sweep(&dir, BUDGET) {
        Ok(0) => {}
        Ok(freed) => tracing::info!(dir = %dir.display(), freed, "dropped the least recently used artwork"),
        Err(err) => tracing::warn!(dir = %dir.display(), %err, "could not trim the art cache"),
    }));
}

/// Marks a cached file as just used. Blocking.
pub fn touch(path: &Path) {
    if let Err(err) = try_touch(path, SystemTime::now()) {
        tracing::debug!(path = %path.display(), %err, "could not mark artwork as used");
    }
}

fn try_touch(path: &Path, now: SystemTime) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    // A time in the future, from a clock since corrected, is put right too.
    let is_recent = now
        .duration_since(metadata.modified()?)
        .is_ok_and(|age| age < USE_GRANULARITY);
    if !metadata.is_file() || is_recent {
        return Ok(());
    }
    File::options()
        .write(true)
        .open(path)?
        .set_times(FileTimes::new().set_modified(now))
}

struct Entry {
    used: SystemTime,
    bytes: u64,
    path: PathBuf,
}

/// Deletes the least recently used art in `dir` until the rest fits in `budget`, returning the bytes
/// freed. Only regular files under a name [`super::cache_path`] makes are counted or deleted.
fn sweep(dir: &Path, budget: u64) -> io::Result<u64> {
    // A link could point the sweep at a folder that isn't the cache's.
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "the art cache is not a folder",
        ));
    }
    let now = SystemTime::now();
    let mut entries = Vec::new();
    let mut total = 0_u64;
    let mut freed = 0_u64;
    for found in fs::read_dir(dir)? {
        let found = found?;
        let name = found.file_name();
        let Some(kind) = name.to_str().and_then(Kind::of) else {
            continue;
        };
        // `DirEntry::metadata` describes a link itself, never its target.
        let Ok(metadata) = found.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let entry = Entry {
            used: metadata.modified()?,
            bytes: metadata.len(),
            path: found.path(),
        };
        match kind {
            Kind::Art => {
                total = total.saturating_add(entry.bytes);
                entries.push(entry);
            }
            Kind::Partial => {
                let is_abandoned = now.duration_since(entry.used).is_ok_and(|age| age > PARTIAL_MAX_AGE);
                if is_abandoned && remove(&entry.path) {
                    freed = freed.saturating_add(entry.bytes);
                }
            }
        }
    }
    entries.sort_unstable_by_key(|entry| entry.used);
    for entry in entries {
        if total <= budget {
            break;
        }
        if remove(&entry.path) {
            total = total.saturating_sub(entry.bytes);
            freed = freed.saturating_add(entry.bytes);
        }
    }
    Ok(freed)
}

fn remove(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        // Another decanter on the same library got to it first.
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "could not drop cached artwork");
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Art,
    Partial,
}

impl Kind {
    /// `None` for any name but the ones the cache gives: `<md5>-<width>x<height>`, and `.part` after
    /// it while it is written.
    fn of(name: &str) -> Option<Self> {
        let (stem, kind) = name
            .strip_suffix(".part")
            .map_or((name, Self::Art), |stem| (stem, Self::Partial));
        let (hash, size) = stem.split_once('-')?;
        let (width, height) = size.split_once('x')?;
        let is_hash = hash.len() == 32 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let is_side = |side: &str| (1..=10).contains(&side.len()) && side.bytes().all(|b| b.is_ascii_digit());
        (is_hash && is_side(width) && is_side(height)).then_some(kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> io::Result<Self> {
            let dir = std::env::temp_dir().join(format!("decanter-art-disk-{name}-{}", std::process::id()));
            drop(fs::remove_dir_all(&dir));
            fs::create_dir_all(dir.join("art"))?;
            Ok(Self(dir))
        }

        fn art(&self) -> PathBuf {
            self.0.join("art")
        }

        fn file(&self, name: &str, bytes: u64, age: Duration) -> io::Result<PathBuf> {
            let path = self.art().join(name);
            write(&path, bytes, age)?;
            Ok(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn write(path: &Path, bytes: u64, age: Duration) -> io::Result<()> {
        let file = File::create(path)?;
        file.set_len(bytes)?;
        file.set_modified(SystemTime::now().checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH))
    }

    fn name(id: u8) -> String {
        format!("{:x}-26x26", md5::compute([id]))
    }

    #[test]
    fn the_least_recently_used_go_first() -> io::Result<()> {
        let scratch = Scratch::new("lru")?;
        let oldest = scratch.file(&name(0), 100, HOUR * 9)?;
        let used = scratch.file(&name(1), 100, HOUR * 8)?;
        let middle = scratch.file(&name(2), 100, HOUR * 7)?;
        let newest = scratch.file(&name(3), 100, HOUR)?;
        touch(&used);

        assert_eq!(sweep(&scratch.art(), 200)?, 200);
        assert!(!oldest.exists() && !middle.exists());
        assert!(used.exists() && newest.exists());
        assert_eq!(sweep(&scratch.art(), 200)?, 0);
        Ok(())
    }

    #[test]
    fn only_the_caches_own_files_are_deleted() -> io::Result<()> {
        let scratch = Scratch::new("foreign")?;
        let hash = format!("{:x}", md5::compute([0]));
        for foreign in [
            "holiday.jpg".to_owned(),
            hash.clone(),
            format!("{hash}-26x26.jpg"),
            format!("{hash}-26x"),
            format!("{hash}-+6x26"),
            format!("{hash}-26x26x26"),
            format!("{}-26x26", hash.to_uppercase()),
            format!("{}-26x26", &hash[1..]),
            "notes.part".to_owned(),
        ] {
            scratch.file(&foreign, 100, HOUR * 1000)?;
        }
        let folder = scratch.art().join(name(1));
        fs::create_dir(&folder)?;
        write(&folder.join(name(2)), 100, HOUR * 1000)?;
        let before = fs::read_dir(scratch.art())?.count();

        assert_eq!(sweep(&scratch.art(), 0)?, 0);
        assert_eq!(fs::read_dir(scratch.art())?.count(), before);
        assert!(folder.join(name(2)).exists());
        Ok(())
    }

    #[test]
    fn a_part_is_deleted_only_once_abandoned() -> io::Result<()> {
        let scratch = Scratch::new("part")?;
        let writing = scratch.file(&format!("{}.part", name(0)), 100, HOUR)?;
        let abandoned = scratch.file(&format!("{}.part", name(1)), 100, HOUR * 48)?;
        assert_eq!(sweep(&scratch.art(), 0)?, 100);
        assert!(writing.exists() && !abandoned.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_are_neither_followed_nor_deleted() -> io::Result<()> {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new("links")?;
        let outside = scratch.0.join("save.dat");
        write(&outside, 100, HOUR * 1000)?;
        let written = fs::metadata(&outside)?.modified()?;
        let link = scratch.art().join(name(0));
        symlink(&outside, &link)?;
        touch(&link);
        assert_eq!(sweep(&scratch.art(), 0)?, 0);
        assert!(fs::symlink_metadata(&link)?.is_symlink());
        assert_eq!(fs::metadata(&outside)?.modified()?, written);

        let art = scratch.file(&name(1), 100, HOUR * 1000)?;
        let linked_dir = scratch.0.join("linked");
        symlink(scratch.art(), &linked_dir)?;
        assert!(sweep(&linked_dir, 0).is_err());
        assert!(art.exists());
        Ok(())
    }
}
