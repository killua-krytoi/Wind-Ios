//! Where everything lies (SPEC 3). Passed along instead of being global, so that tests run in a folder of their own.

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::UI::Shell::*;
use windows::core::Result;

use crate::shell::known_folder;

#[derive(Clone, Debug)]
pub struct Place {
    /// `%LOCALAPPDATA%\Programs\IosFolders`: the program, its settings, the user's tiles, the layouts.
    pub install: PathBuf,
    /// `%ProgramData%\IosFolders\icons`: tiles of the public desktop.
    pub shared: PathBuf,
    /// The user's desktop.
    pub desktop: PathBuf,
    /// The desktop of all users.
    pub public_desktop: PathBuf,
}

impl Place {
    /// Needs no COM, but loads the shell, which a process that only hands over its command should not do.
    pub fn real() -> Result<Self> {
        let folder = |id| known_folder(id).map(PathBuf::from);
        Ok(Self {
            install: folder(&FOLDERID_LocalAppData)?.join(r"Programs\IosFolders"),
            shared: folder(&FOLDERID_ProgramData)?.join(r"IosFolders\icons"),
            desktop: folder(&FOLDERID_Desktop)?,
            public_desktop: folder(&FOLDERID_PublicDesktop)?,
        })
    }

    /// The program itself.
    pub fn exe(&self) -> PathBuf {
        self.install.join("IosFolders.exe")
    }

    pub fn settings(&self) -> PathBuf {
        self.install.join("settings.ini")
    }

    /// Tiles of the user's desktop.
    pub fn icons(&self) -> PathBuf {
        self.install.join("icons")
    }

    /// Whether iOS icons are switched on.
    pub fn icons_are_on(&self) -> bool {
        self.icons().join("on").exists()
    }

    /// The layout from before large icons, which are on while it exists.
    pub fn former_layout(&self) -> PathBuf {
        self.install.join("desktop-layout.txt")
    }

    pub fn large_icons_are_on(&self) -> bool {
        self.former_layout().exists()
    }

    /// The folders right on the user's desktop.
    pub fn desktop_folders(&self) -> Vec<PathBuf> {
        folders_in(&self.desktop)
    }
}

/// Empty if the folder cannot be read.
fn folders_in(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    // By the attribute, as .NET did: `is_dir` says no to a folder that is a link to another one.
    let is_folder = |e: &std::fs::DirEntry| e.metadata().is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 != 0);
    entries.filter(is_folder).map(|e| e.path()).collect()
}

/// A folder for one test, deleted afterwards.
#[cfg(test)]
pub struct TestFolder(PathBuf);

#[cfg(test)]
impl TestFolder {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let folder = std::env::temp_dir().join(format!("wi-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    /// An empty installation and two empty desktops in it.
    pub fn place(&self) -> Place {
        let place = Place { install: self.join("install"), shared: self.join("shared"), desktop: self.join("desktop"), public_desktop: self.join("public") };
        for folder in [&place.install, &place.desktop, &place.public_desktop] {
            std::fs::create_dir(folder).unwrap();
        }
        place
    }
}

#[cfg(test)]
impl std::ops::Deref for TestFolder {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TestFolder {
    fn drop(&mut self) {
        _ = std::fs::remove_dir_all(&self.0);
    }
}
