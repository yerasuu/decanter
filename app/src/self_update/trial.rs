//! A release installed file by file is trusted only once it has started
//! (task #1813; decision 3 of docs/autoupdate-design.md, with the previous
//! version folder as the `.prev`): the process that hands over to it writes
//! `trial` beside `current`, naming the release, the one to go back to and
//! itself, and the release clears it once its main window is open. A trial
//! whose every start is gone means none got that far, so `current` goes back
//! and the release is listed in `bad`, which the updater won't install again.
//!
//! These files steer what decanter runs, so they are only read when they and
//! decanter's folder are this user's alone, and only read or written under a
//! lock on that folder, so two decanters starting at once see one state.

use std::fmt;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use super::files;
use crate::platform;

const TRIAL: &str = "trial";
/// The release that last opened its window: what a trial goes back to.
const GOOD: &str = "good";
const BAD: &str = "bad";
/// Larger than any of these files gets, so a garbled one is read no further.
const MAX_STATE: u64 = 4096;
/// Starts of one release at once that a trial follows; one more joining
/// forgets the oldest, which only delays a rollback, never forces one.
const MAX_ATTEMPTS: usize = 8;
const MAX_BAD: usize = 32;

/// One process, told apart from a later one given the same pid by when it started.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Attempt {
    pid: u32,
    start: u64,
}

impl Attempt {
    /// This process, which keeps its pid and start time through the `exec`
    /// into the release, so it names the release's process.
    fn this_process() -> Option<Self> {
        let pid = std::process::id();
        platform::process_start(pid).map(|start| Self { pid, start })
    }

    fn is_alive(self) -> bool {
        platform::process_start(self.pid) == Some(self.start)
    }
}

struct Trial {
    tag: String,
    previous: Option<String>,
    attempts: Vec<Attempt>,
}

impl Trial {
    /// Strict, since anything this module didn't write is not acted on.
    fn parse(text: &str) -> Option<Self> {
        let (mut tag, mut previous, mut attempts) = (None, None, Vec::new());
        for line in text.lines() {
            let mut words = line.split_ascii_whitespace();
            match (words.next(), words.next(), words.next(), words.next()) {
                (Some("tag"), Some(value), None, None) if tag.is_none() && files::is_tag(value) => {
                    tag = Some(value.to_owned());
                }
                (Some("previous"), Some(value), None, None) if previous.is_none() && files::is_tag(value) => {
                    previous = Some(value.to_owned());
                }
                (Some("attempt"), Some(pid), Some(start), None) if attempts.len() < MAX_ATTEMPTS => {
                    attempts.push(Attempt {
                        pid: pid.parse().ok()?,
                        start: start.parse().ok()?,
                    });
                }
                _ => return None,
            }
        }
        Some(Self {
            tag: tag?,
            previous,
            attempts,
        })
    }
}

impl fmt::Display for Trial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "tag {}", self.tag)?;
        if let Some(previous) = &self.previous {
            writeln!(f, "previous {previous}")?;
        }
        for attempt in &self.attempts {
            writeln!(f, "attempt {} {}", attempt.pid, attempt.start)?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Over: its release is trusted already, or gone.
    Settled,
    /// A start of it still runs, or none has been made yet.
    Open,
    /// Every start of it ended before its window opened.
    Failed,
}

fn judge(trial: &Trial, good: Option<&str>, is_installed: bool, is_alive: impl Fn(Attempt) -> bool) -> Verdict {
    if good == Some(trial.tag.as_str()) || !is_installed {
        Verdict::Settled
    } else if trial.attempts.is_empty() || trial.attempts.iter().any(|attempt| is_alive(*attempt)) {
        Verdict::Open
    } else {
        Verdict::Failed
    }
}

/// The trial `me` writes before it starts release `tag`: none when `tag`
/// already opened its window, and otherwise the open one of `tag` joined, so
/// a second decanter started while the first is still loading doesn't count
/// the first's start as failed nor drop it.
fn opened(
    existing: Option<Trial>,
    tag: &str,
    good: Option<&str>,
    previous: Option<&str>,
    me: Attempt,
    is_alive: impl Fn(Attempt) -> bool,
) -> Option<Trial> {
    if good == Some(tag) {
        return None;
    }
    let mut trial = existing.filter(|trial| trial.tag == tag).unwrap_or_else(|| Trial {
        tag: tag.to_owned(),
        previous: previous.map(str::to_owned),
        attempts: Vec::with_capacity(1),
    });
    trial.attempts.retain(|attempt| *attempt != me && is_alive(*attempt));
    let joined = trial.attempts.len().saturating_add(1);
    trial.attempts.drain(..joined.saturating_sub(MAX_ATTEMPTS));
    trial.attempts.push(me);
    Some(trial)
}

/// The file `name` in `root`, when it is this user's alone; `None` quietly
/// when there's none.
fn read(root: &Path, name: &str) -> Option<String> {
    let path = root.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && platform::is_owner_only(&path) => {}
        Ok(_) => {
            tracing::warn!(path = %path.display(), "update state file isn't this user's alone, ignoring it");
            return None;
        }
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), %err, "cannot read the update state");
            }
            return None;
        }
    }
    let mut text = String::with_capacity(256);
    match File::open(&path).and_then(|file| file.take(MAX_STATE).read_to_string(&mut text)) {
        Ok(_) => Some(text),
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "cannot read the update state");
            None
        }
    }
}

fn read_tag(root: &Path, name: &str) -> Option<String> {
    read(root, name)
        .map(|text| text.trim().to_owned())
        .filter(|tag| files::is_tag(tag))
}

fn read_bad(root: &Path) -> Vec<String> {
    read(root, BAD).map_or_else(Vec::new, |text| {
        text.lines()
            .filter(|tag| files::is_tag(tag))
            .map(str::to_owned)
            .collect()
    })
}

/// Written aside, owner-only and synced, then renamed into place, so a crash
/// leaves the old state or the new one, never half of either.
fn write(root: &Path, name: &str, text: &str) -> io::Result<()> {
    let partial = root.join(format!(".{name}.{}.part", std::process::id()));
    if let Err(err) = write_partial(&partial, text).and_then(|()| std::fs::rename(&partial, root.join(name))) {
        if let Err(remove) = std::fs::remove_file(&partial)
            && remove.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(partial = %partial.display(), error = %remove, "cannot remove the partial update state");
        }
        return Err(err);
    }
    files::flush_dir(root);
    Ok(())
}

fn write_partial(partial: &Path, text: &str) -> io::Result<()> {
    let mut file = File::create(partial)?;
    // Before any byte: `root` is the user's alone, so nobody opened it meanwhile.
    if let Some(permissions) = decanter_core::platform::mode_permissions(0o600) {
        file.set_permissions(permissions)?;
    }
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn remove(root: &Path, name: &str) {
    let path = root.join(name);
    match std::fs::remove_file(&path) {
        Ok(()) => files::flush_dir(root),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(path = %path.display(), %err, "cannot remove the update state"),
    }
}

/// Whether release `tag` failed to start here before, and so isn't installed again.
pub(super) fn is_bad(root: &Path, tag: &str) -> bool {
    platform::is_owner_only(root) && read_bad(root).iter().any(|bad| bad == tag)
}

/// The releases a prune must keep besides the ones it knows: the last one
/// that opened its window, and the release on trial with the one it goes back to.
pub(super) fn kept(root: &Path) -> [Option<String>; 3] {
    let trial = read(root, TRIAL).and_then(|text| Trial::parse(&text));
    let (on_trial, previous) = trial.map_or((None, None), |trial| (Some(trial.tag), trial.previous));
    [read_tag(root, GOOD), on_trial, previous]
}

/// decanter's folder, locked until this is dropped or the process is
/// replaced: the descriptor is close-on-exec, so the release started doesn't
/// hold it.
pub(super) struct State<'root> {
    root: &'root Path,
    _lock: File,
}

impl<'root> State<'root> {
    /// `None` when the folder isn't this user's alone, or can't be locked;
    /// then nothing here is read or written.
    pub(super) fn lock(root: &'root Path) -> Option<Self> {
        if !platform::is_owner_only(root) {
            return None;
        }
        let lock = File::open(root)
            .and_then(|folder| folder.lock().map(|()| folder))
            .inspect_err(
                |err| tracing::warn!(root = %root.display(), %err, "cannot lock decanter's folder, no update trial"),
            )
            .ok()?;
        Some(Self { root, _lock: lock })
    }

    fn trial(&self) -> Option<Trial> {
        let text = read(self.root, TRIAL)?;
        let trial = Trial::parse(&text);
        if trial.is_none() {
            tracing::warn!(root = %self.root.display(), "the update trial file is garbled, ignoring it");
        }
        trial
    }

    /// Before deciding what to start: a release whose trial failed is
    /// rolled back, and a trial that is over is removed.
    pub(super) fn recover(&self) {
        let Some(trial) = self.trial() else {
            return;
        };
        let good = read_tag(self.root, GOOD);
        let is_installed = files::version_dir(self.root, &trial.tag).is_dir();
        match judge(&trial, good.as_deref(), is_installed, Attempt::is_alive) {
            Verdict::Open => tracing::info!(
                tag = trial.tag,
                attempts = trial.attempts.len(),
                "release on trial is still starting, or not started yet"
            ),
            Verdict::Settled => {
                tracing::info!(tag = trial.tag, is_installed, "trial of the release is over");
                remove(self.root, TRIAL);
            }
            Verdict::Failed => self.roll_back(&trial),
        }
    }

    /// Marked bad first, so a crash halfway still keeps the release from
    /// being installed again; then `current`, then the trial, so whatever is
    /// left is finished by the next start.
    fn roll_back(&self, trial: &Trial) {
        tracing::error!(
            tag = trial.tag,
            previous = trial.previous,
            "the release never opened its window, going back to the previous one"
        );
        if let Err(err) = self.mark_bad(&trial.tag) {
            tracing::error!(tag = trial.tag, %err, "cannot record the release as failed, it may be offered again");
        }
        if files::current_tag(self.root).as_deref() == Some(trial.tag.as_str()) {
            let previous = trial
                .previous
                .as_deref()
                .filter(|previous| *previous != trial.tag && files::version_dir(self.root, previous).is_dir());
            let restored = previous.map_or_else(
                || files::unset(self.root),
                |previous| files::switch(self.root, previous),
            );
            if let Err(err) = restored {
                tracing::error!(tag = trial.tag, previous, %err, "cannot roll the release back");
                return;
            }
            tracing::info!(tag = trial.tag, previous, "rolled back");
        }
        remove(self.root, TRIAL);
    }

    fn mark_bad(&self, tag: &str) -> io::Result<()> {
        let mut bad = read_bad(self.root);
        if bad.iter().any(|listed| listed == tag) {
            return Ok(());
        }
        bad.push(tag.to_owned());
        let start = bad.len().saturating_sub(MAX_BAD);
        let text = bad
            .get(start..)
            .unwrap_or_default()
            .iter()
            .fold(String::new(), |mut text, tag| {
                text.push_str(tag);
                text.push('\n');
                text
            });
        write(self.root, BAD, &text)
    }

    /// Whether release `tag` may be started; logged when it may not.
    pub(super) fn allows(&self, tag: &str) -> bool {
        let is_bad = read_bad(self.root).iter().any(|bad| bad == tag);
        if is_bad {
            tracing::warn!(tag, "the release failed to start before, not starting it");
        }
        !is_bad
    }

    /// Right before this process becomes release `tag`'s.
    pub(super) fn begin(&self, tag: &str) {
        let Some(me) = Attempt::this_process() else {
            tracing::warn!(
                tag,
                "cannot tell this process apart, starting the release with no trial"
            );
            return;
        };
        let good = read_tag(self.root, GOOD);
        let previous = good
            .as_deref()
            .filter(|good| files::version_dir(self.root, good).is_dir());
        let Some(trial) = opened(self.trial(), tag, good.as_deref(), previous, me, Attempt::is_alive) else {
            return;
        };
        match write(self.root, TRIAL, &trial.to_string()) {
            Ok(()) => tracing::info!(
                tag,
                previous = trial.previous,
                attempts = trial.attempts.len(),
                "release on trial until its window opens"
            ),
            Err(err) => tracing::warn!(tag, %err, "cannot record the trial, starting the release without one"),
        }
    }

    /// Release `tag`, which this process runs, has opened its window.
    pub(super) fn confirm(&self, tag: &str) {
        if read_tag(self.root, GOOD).as_deref() != Some(tag)
            && let Err(err) = write(self.root, GOOD, &format!("{tag}\n"))
        {
            tracing::warn!(tag, %err, "cannot record the release as started");
        }
        if self.trial().is_some_and(|trial| trial.tag == tag) {
            remove(self.root, TRIAL);
            tracing::info!(tag, "release opened its window, trusted from now on");
        }
    }

    /// Release `tag`, which this process runs, won't open a window this time,
    /// so its start no longer counts for or against it.
    pub(super) fn withdraw(&self, tag: &str) {
        let (Some(mut trial), Some(me)) = (self.trial().filter(|trial| trial.tag == tag), Attempt::this_process())
        else {
            return;
        };
        let attempts = trial.attempts.len();
        trial.attempts.retain(|attempt| *attempt != me);
        if trial.attempts.len() == attempts {
            return;
        }
        match write(self.root, TRIAL, &trial.to_string()) {
            Ok(()) => tracing::info!(tag, "a start with no window leaves the trial to the next one"),
            Err(err) => tracing::warn!(tag, %err, "cannot leave the trial, the next start may roll the release back"),
        }
    }
}
