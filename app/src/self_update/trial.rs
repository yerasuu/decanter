//! A release installed file by file is trusted only once it has started
//! (task #1813; decision 3 of docs/concepts/autoupdate-design.md, with the previous
//! version folder as the `.prev`): the process that hands over to it writes
//! `trial` beside `current`, naming the release, the one to go back to and
//! itself, and the release clears it once its main window is open. A start that
//! is gone before that failed, which a power cut or a closed session also looks
//! like, so the release is tried again until [`MAX_FAILURES`] of them; then
//! `current` goes back and the build is listed in `bad`, which the updater
//! won't install again.
//!
//! `bad` holds build digests (`files::build_of`) and never tags, so a release
//! published again under the same number is another build with a clean record.
//! Tags an older decanter listed there veto nothing.
//!
//! These files steer what decanter runs, so they are only read when they and
//! decanter's folder are this user's alone, and only read or written under a
//! lock on that folder, so two decanters starting at once see one state.

use std::fmt;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use super::files;
use super::manifest::Sha256Digest;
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
/// Starts in a row that end before the window opens and make a build bad.
const MAX_FAILURES: u32 = 3;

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

    /// The process that started this one: a release installed as a whole
    /// AppImage runs as a child of its runtime, which is the one that kept the
    /// pid and start time of the trial.
    fn parent_process() -> Option<Self> {
        platform::parent_process().map(|(pid, start)| Self { pid, start })
    }

    fn is_alive(self) -> bool {
        platform::process_start(self.pid) == Some(self.start)
    }
}

struct Trial {
    tag: String,
    previous: Option<String>,
    /// Starts that ended before the window opened.
    failures: u32,
    attempts: Vec<Attempt>,
}

impl Trial {
    /// Turns the starts that are gone into failures, returning whether any was.
    fn count_ended(&mut self, is_alive: impl Fn(Attempt) -> bool) -> bool {
        let started = self.attempts.len();
        self.attempts.retain(|attempt| is_alive(*attempt));
        let ended = started.saturating_sub(self.attempts.len());
        self.failures = self.failures.saturating_add(u32::try_from(ended).unwrap_or(u32::MAX));
        ended > 0
    }

    /// Strict, since anything this module didn't write is not acted on.
    fn parse(text: &str) -> Option<Self> {
        let (mut tag, mut previous, mut failures, mut attempts) = (None, None, None, Vec::new());
        for line in text.lines() {
            let mut words = line.split_ascii_whitespace();
            match (words.next(), words.next(), words.next(), words.next()) {
                (Some("tag"), Some(value), None, None) if tag.is_none() && files::is_tag(value) => {
                    tag = Some(value.to_owned());
                }
                (Some("previous"), Some(value), None, None) if previous.is_none() && files::is_tag(value) => {
                    previous = Some(value.to_owned());
                }
                (Some("failures"), Some(value), None, None) if failures.is_none() => {
                    failures = Some(value.parse().ok()?);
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
            failures: failures.unwrap_or(0),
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
        // Left out at none, so an older AppImage still reads a trial with no failure yet.
        if self.failures > 0 {
            writeln!(f, "failures {}", self.failures)?;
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
    /// A start of it still runs, or it has starts left.
    Open,
    /// Out of starts, and none of them opened its window.
    Failed,
}

/// For a `trial` whose ended starts are already counted.
fn judge(trial: &Trial, good: Option<&str>, is_installed: bool) -> Verdict {
    if good == Some(trial.tag.as_str()) || !is_installed {
        Verdict::Settled
    } else if trial.attempts.is_empty() && trial.failures >= MAX_FAILURES {
        Verdict::Failed
    } else {
        Verdict::Open
    }
}

/// The trial `me` writes before it starts release `tag`: none when `tag`
/// already opened its window, and otherwise the open one of `tag` joined, so
/// its failures add up, and a second decanter started while the first is still
/// loading doesn't count the first's start as failed nor drop it.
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
        failures: 0,
        attempts: Vec::with_capacity(1),
    });
    trial.attempts.retain(|attempt| *attempt != me);
    trial.count_ended(is_alive);
    let joined = trial.attempts.len().saturating_add(1);
    trial.attempts.drain(..joined.saturating_sub(MAX_ATTEMPTS));
    trial.attempts.push(me);
    Some(trial)
}

/// The file `name` in `root`, when it is this user's alone; `None` quietly
/// when there's none.
pub(super) fn read(root: &Path, name: &str) -> Option<String> {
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

fn read_bad(root: &Path) -> Vec<Sha256Digest> {
    read(root, BAD).map_or_else(Vec::new, |text| text.lines().filter_map(Sha256Digest::parse).collect())
}

/// Written aside, owner-only and synced, then renamed into place, so a crash
/// leaves the old state or the new one, never half of either.
fn write(root: &Path, name: &str, text: &str) -> io::Result<()> {
    let partial = root.join(format!(".{name}.{}.part", std::process::id()));
    if let Err(err) = write_private(&partial, text).and_then(|()| std::fs::rename(&partial, root.join(name))) {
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

/// A file only this user can read or write, in a folder that is already theirs alone.
pub(super) fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut file = File::create(path)?;
    // Before any byte: the folder is the user's alone, so nobody opened it meanwhile.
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

/// Whether `build` failed to start here before, and so isn't installed again.
pub(super) fn is_bad(root: &Path, build: Sha256Digest) -> bool {
    platform::is_owner_only(root) && read_bad(root).contains(&build)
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
        let Some(mut trial) = self.trial() else {
            return;
        };
        let has_ended = trial.count_ended(Attempt::is_alive);
        let good = read_tag(self.root, GOOD);
        let is_installed = files::version_dir(self.root, &trial.tag).is_dir();
        match judge(&trial, good.as_deref(), is_installed) {
            Verdict::Open => {
                if has_ended && let Err(err) = write(self.root, TRIAL, &trial.to_string()) {
                    tracing::warn!(tag = trial.tag, %err, "cannot record a failed start, the next one counts it again");
                }
                tracing::info!(
                    tag = trial.tag,
                    attempts = trial.attempts.len(),
                    failures = trial.failures,
                    "release on trial has starts left"
                );
            }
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
            failures = trial.failures,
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
        let Some(build) = files::build_of(self.root, tag) else {
            return Err(io::Error::other(
                "an older decanter installed it, with no record of its build",
            ));
        };
        let mut bad = read_bad(self.root);
        if bad.contains(&build) {
            return Ok(());
        }
        bad.push(build);
        let start = bad.len().saturating_sub(MAX_BAD);
        let text = bad
            .get(start..)
            .unwrap_or_default()
            .iter()
            .fold(String::new(), |mut text, build| {
                text.push_str(&build.to_string());
                text.push('\n');
                text
            });
        write(self.root, BAD, &text)
    }

    /// Before another build takes `versions/<tag>`: `good` and `trial` name
    /// releases by tag, and what the build it replaces earned, trust or failed
    /// starts, isn't the new one's.
    pub(super) fn renew(&self, tag: &str) {
        if read_tag(self.root, GOOD).as_deref() == Some(tag) {
            remove(self.root, GOOD);
        }
        if self.trial().is_some_and(|trial| trial.tag == tag) {
            remove(self.root, TRIAL);
        }
    }

    /// Whether the build installed as release `tag` may be started; logged when it may not.
    pub(super) fn allows(&self, tag: &str) -> bool {
        let is_bad = files::build_of(self.root, tag).is_some_and(|build| read_bad(self.root).contains(&build));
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
                failures = trial.failures,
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
        let Some(mut trial) = self.trial().filter(|trial| trial.tag == tag) else {
            return;
        };
        let mine = [Attempt::this_process(), Attempt::parent_process()];
        let attempts = trial.attempts.len();
        trial.attempts.retain(|attempt| !mine.contains(&Some(*attempt)));
        if trial.attempts.len() == attempts {
            return;
        }
        match write(self.root, TRIAL, &trial.to_string()) {
            Ok(()) => tracing::info!(tag, "a start with no window leaves the trial to the next one"),
            Err(err) => tracing::warn!(tag, %err, "cannot leave the trial, this start will count as failed"),
        }
    }
}

/// A start of release `tag` that is gone before its window opened, and the next
/// decanter looking at it.
#[cfg(test)]
pub(super) fn fail_start(root: &Path, tag: &str) {
    let gone = Attempt {
        pid: u32::MAX,
        start: 1,
    };
    let Some(state) = State::lock(root) else {
        return;
    };
    let good = read_tag(root, GOOD);
    if let Some(trial) = opened(state.trial(), tag, good.as_deref(), None, gone, Attempt::is_alive)
        && write(root, TRIAL, &trial.to_string()).is_ok()
    {
        state.recover();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const TAG: &str = "v9.0.0";

    fn installed(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!("decanter-trial-{name}-{}", std::process::id()));
        let version = files::version_dir(&root, TAG);
        std::fs::create_dir_all(&version)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&version, std::fs::Permissions::from_mode(0o700))?;
        write_private(&version.join(".decanter-build"), &"ab".repeat(32))?;
        files::switch(&root, TAG)?;
        Ok(root)
    }

    #[test]
    fn a_release_is_bad_only_after_three_failed_starts() -> Result<(), Box<dyn std::error::Error>> {
        let root = installed("three")?;
        let current = [(); 3].map(|()| {
            fail_start(&root, TAG);
            files::current_tag(&root)
        });
        let bad = read_bad(&root);
        std::fs::remove_dir_all(&root)?;

        assert_eq!(current, [Some(TAG.to_owned()), Some(TAG.to_owned()), None]);
        assert_eq!(bad.len(), 1);
        Ok(())
    }

    #[test]
    fn a_start_that_opens_its_window_clears_the_failures() -> Result<(), Box<dyn std::error::Error>> {
        let root = installed("clears")?;
        fail_start(&root, TAG);
        fail_start(&root, TAG);
        let state = State::lock(&root).ok_or("not locked")?;
        let failures = state.trial().map(|trial| trial.failures);
        state.begin(TAG);
        state.recover();
        let alive = state.trial().map(|trial| trial.attempts.len());
        state.confirm(TAG);
        let is_over = state.trial().is_none();
        drop(state);
        std::fs::remove_dir_all(&root)?;

        assert_eq!(failures, Some(2));
        assert_eq!(alive, Some(1));
        assert!(is_over);
        Ok(())
    }

    #[test]
    fn a_command_line_run_under_the_appimage_runtime_leaves_the_trial() -> Result<(), Box<dyn std::error::Error>> {
        let root = installed("runtime")?;
        let state = State::lock(&root).ok_or("not locked")?;
        let runtime = Attempt::parent_process().ok_or("no parent")?;
        let trial = opened(None, TAG, None, None, runtime, Attempt::is_alive).ok_or("no trial")?;
        write(&root, TRIAL, &trial.to_string())?;
        state.withdraw(TAG);
        let attempts = state.trial().map(|trial| trial.attempts.len());
        drop(state);
        std::fs::remove_dir_all(&root)?;

        assert_eq!(attempts, Some(0));
        Ok(())
    }

    #[test]
    fn tags_an_older_decanter_listed_as_bad_veto_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let root = installed("old")?;
        write(&root, BAD, &format!("{TAG}\nv8.0.0\n"))?;
        let allows = |root: &Path| State::lock(root).is_some_and(|state| state.allows(TAG));
        let before = allows(&root);
        for _ in 0..3 {
            fail_start(&root, TAG);
        }
        let after = allows(&root);
        std::fs::remove_dir_all(&root)?;

        assert!(before);
        assert!(!after);
        Ok(())
    }
}
