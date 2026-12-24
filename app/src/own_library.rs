//! A library of its own for a test of what goes through the active one, which is the whole process's
//! and otherwise the user's.

use std::io;
use std::path::PathBuf;
use std::process::Command;

use decanter_core::{Library, Storefront};

const ENTERED: &str = "DECANTER_TEST_ENTERED";

/// Runs the test `name` (its full path) again in a process whose active library is an empty folder.
/// `None` in the test that asked, which has nothing left to do; the library's folder in the new one.
///
/// # Errors
/// When the test fails there, with its output.
pub fn enter(name: &str) -> io::Result<Option<PathBuf>> {
    if std::env::var_os(ENTERED).is_some() {
        return Ok(std::env::var_os("DECANTER_LIBRARY").map(PathBuf::from));
    }
    let root = std::env::temp_dir().join(format!(
        "decanter-own-library-{}-{}",
        std::process::id(),
        name.replace(':', "_")
    ));
    std::fs::create_dir_all(&root)?;
    let output = Command::new(std::env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
        .env(ENTERED, "1")
        .env("DECANTER_LIBRARY", &root)
        .output()?;
    std::fs::remove_dir_all(&root)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A name that matches no test passes too, with none run.
    if output.status.success() && stdout.contains("1 passed") {
        return Ok(None);
    }
    Err(io::Error::other(format!(
        "{name} failed in its own library:\n{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// Records `id` as installed in `library` for `account`, in the folder `Game`, with `extra` in its manifest.
pub fn install(library: &Library, storefront: Storefront, account: &str, id: &str, extra: &str) -> io::Result<()> {
    let manifest = library
        .manifest_path(account, storefront, id)
        .ok_or_else(|| io::Error::other("ids"))?;
    std::fs::create_dir_all(library.common().join("Game"))?;
    std::fs::create_dir_all(manifest.parent().unwrap_or(&manifest))?;
    std::fs::write(
        &manifest,
        format!(
            r#""AppState" {{ "storefront" "{}" "accountid" "{account}" "gameid" "{id}" "installdir" "Game"
                "buildid" "A" {extra} }}"#,
            storefront.as_str_name()
        ),
    )
}
