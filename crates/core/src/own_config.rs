//! A home of its own for a test of what goes through `libraries.toml`, the default library or the
//! keyring, which are the whole process's and otherwise the user's.

use std::io;
use std::path::PathBuf;
use std::process::Command;

const ENTERED: &str = "DECANTER_TEST_HOME";

/// Runs the test `name` (its full path) again in a process whose home, config and runtime folders
/// are in an empty one, with no session bus to find a keyring on. `None` in the test that asked,
/// which has nothing left to do; that folder in the new one.
///
/// # Errors
/// When the test fails there, with its output.
pub(crate) fn enter(name: &str) -> io::Result<Option<PathBuf>> {
    if let Some(home) = std::env::var_os(ENTERED) {
        return Ok(Some(PathBuf::from(home)));
    }
    let home = std::env::temp_dir().join(format!(
        "decanter-own-config-{}-{}",
        std::process::id(),
        name.replace(':', "_")
    ));
    std::fs::create_dir_all(&home)?;
    let output = Command::new(std::env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
        .env(ENTERED, &home)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_RUNTIME_DIR", &home)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", home.join("no-bus").display()),
        )
        .env_remove("DECANTER_LIBRARY")
        .output()?;
    std::fs::remove_dir_all(&home)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A name that matches no test passes too, with none run.
    if output.status.success() && stdout.contains("1 passed") {
        return Ok(None);
    }
    Err(io::Error::other(format!(
        "{name} failed in its own home:\n{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    )))
}
