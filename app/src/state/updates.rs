//! decanter's own new release, as the background check ([`crate::update_check`]) and Ajustes'
//! install left it: the shell's notice and Ajustes both read it.

use std::path::PathBuf;

use crate::releases::Release;

#[derive(Default)]
pub struct Updates {
    /// A signed release newer than this build.
    pub available: Option<Release>,
    /// Installed, waiting for decanter to restart into it.
    pub ready: Option<Ready>,
    /// The notice is up; closing it hides it until something new is found or installed.
    pub is_noticed: bool,
    /// One install at a time, from Ajustes or the background, since both write the same files.
    pub is_installing: bool,
}

pub struct Ready {
    pub tag: String,
    /// What to start in this process's place: the AppImage, or the launcher of a release installed
    /// file by file.
    pub restart: PathBuf,
}
