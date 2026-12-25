//! The reports this machine has sent, in `<library>/decanter/reports/sent.jsonl`: the only place
//! the delete code of a report is kept, so the file is private to its owner where the platform
//! says so.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use decanter_core::private;

use super::send::{Error, is_hex, is_id, server_of};
use super::{Product, reports_dir};

#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub delete_code: String,
    pub url: String,
    pub fingerprint: String,
    pub product: Product,
    /// The report's own day, which with the fingerprint tells that it was sent already.
    pub day: String,
}

impl Entry {
    /// A line of a file the player could have edited or damaged: it ends up in a request header and
    /// in a link, so it is held to the shapes the server hands out.
    fn is_valid(&self) -> bool {
        is_id(&self.id)
            && self.id.starts_with(self.product.id_letter())
            && is_hex(&self.delete_code, 32)
            && is_hex(&self.fingerprint, 16)
            && server_of(&self.url, &self.id).is_some()
            && jiff::civil::Date::strptime("%Y-%m-%d", &self.day).is_ok()
    }
}

fn path() -> PathBuf {
    reports_dir().join("sent.jsonl")
}

fn failed(path: &Path, err: io::Error) -> Error {
    Error::Registry {
        path: path.to_owned(),
        err,
    }
}

/// Held while the file is read and changed, since a window and a command line may send and delete
/// at once and the later write would drop the other's delete code. A file of its own because
/// [`forget`] replaces the registry, and with it whatever lock it carried. `None` where the
/// filesystem has no locks, since not recording the report would lose its code for certain.
fn lock(path: &Path) -> Option<File> {
    private::file_options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_added_extension("lock"))
        .and_then(|file| file.lock().map(|()| file))
        .inspect_err(|err| tracing::warn!(%err, "changing sent.jsonl without its lock"))
        .ok()
}

/// `path` emptied and private to its owner before anything is written to it.
fn create_private(path: &Path) -> io::Result<File> {
    let file = private::file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    #[cfg(windows)]
    restrict_to_owner(path);
    Ok(file)
}

/// Windows has no modes, so the file's access list is cut to this user, SYSTEM and Administrators
/// with `icacls` (no `unsafe` and no crate for the Win32 security API). The well-known SIDs are
/// used for the last two because the group names are localised. `icacls` has no `--`, so the path
/// is checked instead, and the user name is held to a strict set of characters.
#[cfg(windows)]
fn restrict_to_owner(path: &Path) {
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;
    use std::sync::Once;

    /// `CREATE_NO_WINDOW`, so `icacls` doesn't flash a console over decanter.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    static WARNED: Once = Once::new();

    let user = std::env::var("USERNAME").unwrap_or_default();
    let is_user_valid = !user.is_empty()
        && user.len() <= 64
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
        && !user.starts_with([' ', '-']);
    let is_path_valid = path.is_absolute()
        && path
            .to_str()
            .is_some_and(|text| !text.starts_with('-') && !text.contains('"'));
    let restricted = is_user_valid
        && is_path_valid
        && Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("{user}:(F)"))
            .args(["*S-1-5-18:(F)", "*S-1-5-32-544:(F)"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|output| output.status.success());
    if !restricted {
        WARNED.call_once(|| tracing::warn!("could not restrict sent.jsonl to its owner; its access list is unchanged"));
    }
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        read => read,
    }
}

/// As bytes, since one damaged line must not hide the others' delete codes.
fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
}

fn parse(line: &[u8]) -> Option<Entry> {
    serde_json::from_slice::<Entry>(line).ok().filter(Entry::is_valid)
}

pub fn load() -> Result<Vec<Entry>, Error> {
    let path = path();
    load_from(&path).map_err(|err| failed(&path, err))
}

fn load_from(path: &Path) -> io::Result<Vec<Entry>> {
    Ok(lines(&read(path)?)
        .filter_map(|line| {
            parse(line).or_else(|| {
                tracing::warn!("skipped a line of sent.jsonl that is not a sent report");
                None
            })
        })
        .collect())
}

pub fn get(id: &str) -> Result<Option<Entry>, Error> {
    Ok(load()?.into_iter().find(|entry| entry.id == id))
}

pub fn find(fingerprint: &str, day: &str) -> Result<Option<Entry>, Error> {
    Ok(load()?
        .into_iter()
        .find(|entry| entry.fingerprint == fingerprint && entry.day == day))
}

pub fn record(entry: &Entry) -> Result<(), Error> {
    let path = path();
    record_in(&path, entry).map_err(|err| failed(&path, err))
}

fn record_in(path: &Path, entry: &Entry) -> io::Result<()> {
    let mut line = serde_json::to_vec(entry).map_err(io::Error::other)?;
    line.push(b'\n');
    if let Some(dir) = path.parent() {
        private::create_dir(dir)?;
    }
    let _lock = lock(path);
    let recorded = read(path)?;
    if recorded.is_empty() {
        drop(create_private(path)?);
    } else if !recorded.ends_with(b"\n") {
        // A write cut short; otherwise this report would join its line and neither would be read.
        line.insert(0, b'\n');
    }
    let mut file = OpenOptions::new().append(true).open(path)?;
    file.write_all(&line)?;
    file.sync_all()
}

/// Rewrites the file without `id`, through a private temporary file renamed over it, so a failure
/// half-way leaves the old file whole. Lines that are not a sent report stay as they are: a damaged
/// one may still hold a delete code the player can read.
pub fn forget(id: &str) -> Result<(), Error> {
    let path = path();
    forget_in(&path, id).map_err(|err| failed(&path, err))
}

fn forget_in(path: &Path, id: &str) -> io::Result<()> {
    let _lock = lock(path);
    let recorded = read(path)?;
    let mut kept = Vec::with_capacity(recorded.len());
    for line in lines(&recorded).filter(|line| parse(line).is_none_or(|entry| entry.id != id)) {
        kept.extend_from_slice(line);
        kept.push(b'\n');
    }
    let temp = path.with_added_extension("tmp");
    let mut file = create_private(&temp)?;
    file.write_all(&kept)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path)?;
    #[cfg(unix)]
    if let Some(dir) = path.parent()
        && let Err(err) = File::open(dir).and_then(|folder| folder.sync_all())
    {
        tracing::debug!(%err, "reports folder not synced after a report was forgotten");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct Registry(PathBuf);

    impl Registry {
        fn new(name: &str) -> io::Result<Self> {
            let dir = std::env::temp_dir().join(format!("decanter-sent-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        fn path(&self) -> PathBuf {
            self.0.join("sent.jsonl")
        }

        fn ids(&self) -> io::Result<Vec<String>> {
            Ok(load_from(&self.path())?.into_iter().map(|entry| entry.id).collect())
        }
    }

    impl Drop for Registry {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn entry(number: u32) -> Entry {
        let id = format!("d{number:032x}");
        Entry {
            url: format!("https://reports.example/r/{id}"),
            id,
            delete_code: format!("{number:032x}"),
            fingerprint: format!("{number:016x}"),
            product: Product::Decanter,
            day: "2026-12-25".to_owned(),
        }
    }
    #[test]
    fn forgetting_a_report_keeps_the_lines_that_do_not_parse() -> TestResult {
        let registry = Registry::new("damaged")?;
        let path = registry.path();
        record_in(&path, &entry(1))?;
        let damaged = b"{\"id\":\"d2\",\"delete_code\":\"abc\xFF".as_slice();
        let mut text = fs::read(&path)?;
        text.extend_from_slice(damaged);
        text.push(b'\n');
        fs::write(&path, text)?;
        record_in(&path, &entry(3))?;

        forget_in(&path, &entry(1).id)?;

        assert_eq!(registry.ids()?, [entry(3).id]);
        assert!(lines(&fs::read(&path)?).any(|line| line == damaged));
        Ok(())
    }

    #[test]
    fn a_report_recorded_after_a_write_cut_short_is_read() -> TestResult {
        let registry = Registry::new("cut")?;
        fs::write(registry.path(), "{\"id\":")?;
        record_in(&registry.path(), &entry(1))?;
        assert_eq!(registry.ids()?, [entry(1).id]);
        Ok(())
    }

    #[test]
    fn reports_recorded_while_others_are_forgotten_are_kept() -> TestResult {
        const REPORTS: u32 = 40;
        let registry = Registry::new("race")?;
        let path = registry.path();
        for number in 0..REPORTS {
            record_in(&path, &entry(number))?;
        }
        std::thread::scope(|scope| {
            let recording =
                scope.spawn(|| (REPORTS..2 * REPORTS).try_for_each(|number| record_in(&path, &entry(number))));
            let forgetting = scope.spawn(|| (0..REPORTS).try_for_each(|number| forget_in(&path, &entry(number).id)));
            [recording, forgetting]
                .into_iter()
                .try_for_each(|thread| thread.join().map_err(|_| io::Error::other("a writer stopped"))?)
        })?;
        assert_eq!(
            registry.ids()?,
            (REPORTS..2 * REPORTS)
                .map(|number| entry(number).id)
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_registry_is_its_owners_alone() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        let registry = Registry::new("mode")?;
        let path = registry.path();
        record_in(&path, &entry(1))?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        forget_in(&path, &entry(1).id)?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}
