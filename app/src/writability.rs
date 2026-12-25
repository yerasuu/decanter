//! At startup and on a profile switch: whether decanter can write in its config folder, in the libraries and in its own
//! folder inside them, since otherwise it only shows as saves and installs failing one by one.

use std::path::{Path, PathBuf};

use decanter_core::bootstrap;
use gpui::{App, AppContext as _, Global};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Folder {
    Config,
    /// decanter's own, inside a library.
    Data,
    Library,
}

/// The folders found read-only that the user hasn't dismissed yet.
#[derive(Default)]
pub struct ReadOnly(pub Vec<(Folder, PathBuf)>);

impl Global for ReadOnly {}

pub fn check(cx: &mut App) {
    cx.set_global(ReadOnly::default());
    cx.spawn(async move |cx| {
        // The profile's folders apart, since one on a network or sleeping disk can take long to
        // answer and would hold back what is already known of the main ones.
        for folders in [main_folders, profile_folders] {
            let found = cx.background_spawn(async move { read_only(folders()) }).await;
            if found.is_empty() {
                continue;
            }
            cx.update(|cx| {
                let shown = &mut cx.default_global::<ReadOnly>().0;
                for folder in found {
                    // A check still running from before the switch may answer too.
                    if !shown.contains(&folder) {
                        shown.push(folder);
                    }
                }
                cx.refresh_windows();
            });
        }
    })
    .detach();
}

fn main_folders() -> Vec<(Folder, PathBuf)> {
    let config = bootstrap::config_path().and_then(|path| path.parent().map(Path::to_path_buf));
    [
        (Folder::Config, config),
        (Folder::Library, bootstrap::active_root()),
        (Folder::Data, bootstrap::data_dir()),
    ]
    .into_iter()
    .filter_map(|(folder, path)| path.map(|path| (folder, path)))
    .collect()
}

/// The other libraries the active profile keeps games in, those whose disk is there.
fn profile_folders() -> Vec<(Folder, PathBuf)> {
    let main = bootstrap::active_root();
    crate::core::active_profile_roots()
        .into_iter()
        .filter(|root| Some(root) != main.as_ref() && root.is_dir())
        .flat_map(|root| {
            let data = bootstrap::library_data_dir(&root);
            [(Folder::Library, root), (Folder::Data, data)]
        })
        .collect()
}

/// Those that can't be written in, without the ones inside another of them: they are the same problem.
fn read_only(folders: Vec<(Folder, PathBuf)>) -> Vec<(Folder, PathBuf)> {
    let mut found = folders;
    found.retain(|(folder, path)| {
        decanter_core::check_writable(path)
            .inspect_err(|err| tracing::warn!(?folder, path = %path.display(), %err, "cannot write in the folder"))
            .is_err()
    });
    let paths: Vec<PathBuf> = found.iter().map(|(_, path)| path.clone()).collect();
    found.retain(|(_, path)| !paths.iter().any(|outer| outer != path && path.starts_with(outer)));
    found
}

#[cfg(all(test, unix))]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use decanter_core::Db;

    use super::*;

    fn set_mode(folder: &Path, mode: u32) -> std::io::Result<()> {
        fs::set_permissions(folder, fs::Permissions::from_mode(mode))
    }

    fn entries(folder: &Path) -> std::io::Result<usize> {
        fs::read_dir(folder).map(Iterator::count)
    }

    #[test]
    fn only_the_folder_that_cannot_be_written_in_is_named() -> Result<(), Box<dyn Error>> {
        let base = std::env::temp_dir().join(format!("decanter-writability-{}", std::process::id()));
        let (open, locked) = (base.join("open"), base.join("locked"));
        fs::create_dir_all(&open)?;
        fs::create_dir_all(&locked)?;
        set_mode(&locked, 0o500)?;

        let found = read_only(vec![(Folder::Config, open.clone()), (Folder::Library, locked.clone())]);
        let not_made = read_only(vec![(Folder::Config, locked.join("decanter"))]);
        let nested = read_only(vec![
            (Folder::Library, locked.clone()),
            (Folder::Data, locked.join("decanter")),
        ]);

        set_mode(&locked, 0o700)?;
        let left = entries(&open)?;
        fs::remove_dir_all(&base)?;
        assert_eq!(found, [(Folder::Library, locked.clone())]);
        assert_eq!(not_made, [(Folder::Config, locked.join("decanter"))]);
        assert_eq!(nested, [(Folder::Library, locked)]);
        assert_eq!(left, 0);
        Ok(())
    }

    #[test]
    fn the_data_folder_and_the_profile_s_libraries_are_checked() -> Result<(), Box<dyn Error>> {
        let name = "writability::tests::the_data_folder_and_the_profile_s_libraries_are_checked";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        let folder = |name: &str| base.join(name);
        let (own, extra, inner, open) = (folder("own"), folder("extra"), folder("inner"), folder("open"));
        for made in [&own, &extra, &bootstrap::library_data_dir(&inner), &open] {
            fs::create_dir_all(made)?;
        }
        let db = Db::open_active()?;
        db.upsert_profile("profile", "Profile", 0)?;
        db.set_active_profile("profile")?;
        db.set_profile_library_path("profile", own.to_str())?;
        for root in [&extra, &inner, &open, &folder("unplugged")] {
            db.add_profile_library("profile", &root.to_string_lossy(), 0)?;
        }
        drop(db);
        let data = bootstrap::data_dir().ok_or("no data folder")?;
        let inner_data = bootstrap::library_data_dir(&inner);
        let locked = [&data, &own, &extra, &inner_data];
        let before = entries(&data)?;
        for folder in locked {
            set_mode(folder, 0o500)?;
        }

        // Without the config folder, which is the user's own here.
        let mut main = main_folders();
        main.retain(|(folder, _)| *folder != Folder::Config);
        let main = read_only(main);
        let profile = read_only(profile_folders());

        for folder in locked {
            set_mode(folder, 0o700)?;
        }
        assert_eq!(main, [(Folder::Data, data.clone())]);
        assert_eq!(
            profile,
            [
                (Folder::Library, own.clone()),
                (Folder::Library, extra.clone()),
                (Folder::Data, inner_data.clone()),
            ]
        );
        assert_eq!(entries(&data)?, before);
        for folder in [&own, &extra, &inner_data, &open] {
            assert_eq!(entries(folder)?, 0);
        }
        assert!(!folder("unplugged").exists());
        Ok(())
    }
}
