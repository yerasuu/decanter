//! Once at startup: whether decanter can write in its config folder and in the
//! library, since otherwise it only shows as saves and installs failing one by one.

use std::path::{Path, PathBuf};

use gpui::{App, AppContext as _, Global};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Folder {
    Config,
    Library,
}

/// The folders found read-only that the user hasn't dismissed yet.
#[derive(Default)]
pub struct ReadOnly(pub Vec<(Folder, PathBuf)>);

impl Global for ReadOnly {}

pub fn check_at_startup(cx: &mut App) {
    // A network or sleeping disk can take seconds to answer.
    let checked = cx.background_spawn(async {
        let config = decanter_core::bootstrap::config_path().and_then(|path| path.parent().map(Path::to_path_buf));
        read_only(config, decanter_core::bootstrap::active_root())
    });
    cx.spawn(async move |cx| {
        let folders = checked.await;
        cx.update(|cx| {
            cx.set_global(ReadOnly(folders));
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Those of the two that can't be written in; `None`, a folder there is none of yet, is left out.
fn read_only(config: Option<PathBuf>, library: Option<PathBuf>) -> Vec<(Folder, PathBuf)> {
    [(Folder::Config, config), (Folder::Library, library)]
        .into_iter()
        .filter_map(|(folder, path)| path.map(|path| (folder, path)))
        .filter(|(folder, path)| {
            decanter_core::check_writable(path)
                .inspect_err(|err| tracing::warn!(?folder, path = %path.display(), %err, "cannot write in the folder"))
                .is_err()
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::{fs, io};

    use super::*;

    #[test]
    fn only_the_folder_that_cannot_be_written_in_is_named() -> io::Result<()> {
        let base = std::env::temp_dir().join(format!("decanter-writability-{}", std::process::id()));
        let (open, locked) = (base.join("open"), base.join("locked"));
        fs::create_dir_all(&open)?;
        fs::create_dir_all(&locked)?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))?;

        let found = read_only(Some(open.clone()), Some(locked.clone()));
        let not_made = read_only(Some(locked.join("decanter")), None);

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;
        let left = fs::read_dir(&open)?.count();
        fs::remove_dir_all(&base)?;
        assert_eq!(found, [(Folder::Library, locked.clone())]);
        assert_eq!(not_made, [(Folder::Config, locked.join("decanter"))]);
        assert_eq!(left, 0);
        Ok(())
    }
}
