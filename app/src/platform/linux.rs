mod kwin;
mod notice;
mod pads;
mod shortcut;
mod tray;

use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, LazyLock};

pub use kwin::{is_kde_wayland, kwin_outputs, place_windows_on, stop_placing_windows};
use nix::unistd::{AccessFlags, access, getuid};
pub use tray::{refresh_tray, spawn_tray};

/// What Ajustes says the switch for closing a game listens to: the pads
/// and the Plasma shortcut.
pub const CLOSE_GAME_LABEL: &str = "settings.general.close_game.enabled";
pub const CLOSE_GAME_HINT: &str = "settings.general.close_game.hint";

/// What a running game can be asked to close from, and where the notice
/// about it shows: the session bus (notifications, the Plasma shortcut)
/// and the gamepads' evdev nodes.
pub struct CloseWatch {
    bus: Option<zbus::Connection>,
    shortcut: Option<shortcut::Shortcut>,
    pads: pads::Pads,
}

impl CloseWatch {
    pub async fn open(_cx: &gpui::AsyncApp) -> Self {
        let bus = zbus::Connection::session()
            .await
            .inspect_err(|err| tracing::warn!(error = %err, "no session bus, closing a game has no shortcut or notice"))
            .ok();
        let shortcut = match &bus {
            Some(bus) => shortcut::Shortcut::register(bus).await,
            None => None,
        };
        Self {
            bus,
            shortcut,
            pads: pads::Pads::new(),
        }
    }

    /// Where the request came from, once one comes. Cancel-safe.
    pub async fn asked(&mut self) -> &'static str {
        tokio::select! {
            () = self.pads.chord() => "gamepad",
            () = shortcut::pressed(self.shortcut.as_mut()) => "keyboard",
        }
    }

    /// Borrows only what the notice needs, so its futures stay `Send`
    /// while the pads, which aren't `Sync`, sit out.
    pub const fn notices(&self) -> Notices<'_> {
        Notices {
            bus: self.bus.as_ref(),
            has_shortcut: self.shortcut.is_some(),
        }
    }

    pub async fn release(self) {
        if let Some(shortcut) = self.shortcut {
            shortcut.release().await;
        }
    }
}

#[derive(Clone, Copy)]
pub struct Notices<'watch> {
    bus: Option<&'watch zbus::Connection>,
    has_shortcut: bool,
}

impl Notices<'_> {
    pub async fn closing(self, name: &str) -> Option<u32> {
        notice::closing(self.bus, name, self.has_shortcut).await
    }

    pub async fn cancelled(self, replaces: Option<u32>, name: &str) {
        notice::cancelled(self.bus, replaces, name).await;
    }

    pub async fn close(self, id: Option<u32>) {
        notice::close(self.bus, id).await;
    }
}

/// Whether a tray is there to show decanter's icon: a `StatusNotifierHost`
/// registered with the watcher, which Plasma has and GNOME only with an
/// extension.
pub async fn status_notifier_host() -> bool {
    match host_registered().await {
        Ok(registered) => {
            tracing::info!(registered, "asked the StatusNotifier watcher for a tray host");
            registered
        }
        Err(err) => {
            tracing::info!(error = %err, "no StatusNotifier watcher to ask, so no tray host");
            false
        }
    }
}

async fn host_registered() -> zbus::Result<bool> {
    let bus = zbus::Connection::session().await?;
    let reply = bus
        .call_method(
            Some("org.kde.StatusNotifierWatcher"),
            "/StatusNotifierWatcher",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.kde.StatusNotifierWatcher", "IsStatusNotifierHostRegistered"),
        )
        .await?;
    let value: zbus::OwnedVariant = reply.body().deserialize()?;
    Ok(bool::try_from(value)?)
}

/// # Errors
/// Why `dir` can't be written to by this process.
pub fn check_writable(dir: &Path) -> io::Result<()> {
    access(dir, AccessFlags::W_OK).map_err(io::Error::from)
}

/// The kernel's host name, as `hostname` prints it.
pub fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .inspect_err(|err| tracing::warn!(%err, "could not read the host name"))
        .ok()
}

pub fn restrict_to_owner(options: &mut tokio::fs::OpenOptions) {
    options.mode(0o600);
}

/// Creates `dir` and its missing parents, `dir` itself kept to this user
/// even when it already existed with wider permissions.
pub async fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir).await?;
    tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await
}

/// Whether only this user can change `path`: theirs, not writable by group
/// or others, and not a symlink, whose target anyone could swap.
pub fn is_owner_only(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| {
        !metadata.file_type().is_symlink() && metadata.uid() == getuid().as_raw() && metadata.mode() & 0o022 == 0
    })
}

/// When process `pid` started, in clock ticks since boot, read from
/// `/proc/<pid>/stat`: with the pid it names one process, since a pid is
/// reused once its process is gone. `None` when no such process runs.
pub fn process_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name, field 2, may hold spaces and parentheses itself.
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_ascii_whitespace().nth(19)?.parse().ok()
}

/// The process that started this one, or the one that adopted it since, with
/// its [`process_start`].
pub fn parent_process() -> Option<(u32, u64)> {
    let pid = std::os::unix::process::parent_id();
    process_start(pid).map(|start| (pid, start))
}

/// A console program opens no window of its own here.
pub const fn without_console(_command: &mut tokio::process::Command) {}

/// So the opened app doesn't share decanter's terminal signals.
pub fn own_process_group(command: &mut Command) {
    command.process_group(0);
}

/// Only returns when `command` couldn't take this process's place.
pub fn replace_process(command: &mut Command) -> io::Error {
    command.exec()
}

/// Resolves once SIGTERM, SIGINT or SIGHUP came, or `false` at once when
/// they can't be watched. SIGHUP too because a terminal or a session
/// closing sends it, and its default would end decanter with the games it
/// started still running.
pub async fn exit_signal() -> bool {
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(err) => {
            tracing::warn!(signal = "SIGTERM", %err, "cannot watch for the signal");
            return false;
        }
    };
    let mut interrupt = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) {
        Ok(signal) => signal,
        Err(err) => {
            tracing::warn!(signal = "SIGINT", %err, "cannot watch for the signal");
            return false;
        }
    };
    let mut hangup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(signal) => signal,
        Err(err) => {
            tracing::warn!(signal = "SIGHUP", %err, "cannot watch for the signal");
            return false;
        }
    };

    tokio::select! {
        _ = term.recv() => tracing::info!("received sigterm, stopping games before exit"),
        _ = interrupt.recv() => tracing::info!("received sigint, stopping games before exit"),
        _ = hangup.recv() => tracing::info!("received sighup, stopping games before exit"),
    }
    true
}

/// Left alone: the task bar matches the windows' `app_id` to decanter's
/// desktop entry, and GPUI would only rename its notifications.
pub const fn set_app_identity(_cx: &gpui::App) {}

/// The close notices go over the session bus here, not through GPUI.
pub const fn keep_platform(_platform: &std::rc::Rc<dyn gpui::Platform>, _cx: &mut gpui::App) {}

/// The window icon, for X11 only: Wayland has no per-window icon, and takes
/// it from the `.desktop` file matching the `app_id` instead.
static WINDOW_ICON: LazyLock<Option<Arc<image::RgbaImage>>> = LazyLock::new(|| {
    image::load_from_memory(include_bytes!("../../assets/favicon.ico"))
        .inspect_err(|err| tracing::warn!(%err, "could not decode the window icon"))
        .ok()
        .map(|icon| Arc::new(icon.into_rgba8()))
});

pub fn with_window_icon(options: gpui::WindowOptions) -> gpui::WindowOptions {
    gpui::WindowOptions {
        icon: WINDOW_ICON.clone(),
        ..options
    }
}

/// The compositor leaves a client-decorated window's moves, resizes and
/// buttons to the window's own handlers.
pub const NATIVE_FRAME_CONTROLS: bool = false;
