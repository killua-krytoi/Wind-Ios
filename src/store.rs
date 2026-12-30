//! Tiles on disk: their notes, and the icons of the things that have them (SPEC 3.3, 11.1, 11.4, 11.5).
//!
//! A tile has an id, which is kept as a path without extension: `<id>.ico` is the picture, `<id>.png` what it was drawn from,
//! `<id>.txt` the notes, `<id>.bak` the shortcut before. An item is recognised by the icon it points at, so it can be renamed.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{E_INVALIDARG, ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
use windows::Win32::Globalization::{CP_ACP, WideCharToMultiByte};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::Registry::{HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER};
use windows::Win32::UI::Shell::{FOLDERID_Desktop, SIIGBF_THUMBNAILONLY};
use windows::Win32::UI::WindowsAndMessaging::{HICON, PrivateExtractIconsW};
use windows::core::{Error, GUID, Owned, Result};

use crate::backdrop::Backdrop;
use crate::folder;
use crate::gfx::Gfx;
use crate::place::Place;
use crate::shell::{self, Image, Link, change_attributes, known_folder, read_ini, set_folder_icon, wide};
use crate::system::{delete_registry_tree, delete_registry_value, registry_string, set_registry_string};

const NONE: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(0);

// ---- notes

/// `<id>.txt`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Note {
    /// The icon before, as `file,index`; empty if the item had none of its own.
    pub former: String,
    /// [`crate::style::Style::of_tiles`] of the style it was drawn in. None: the work was interrupted, the tile is not done.
    pub style: Option<String>,
    /// `type:<ProgID>`, `bin:empty`, `bin:full` or empty.
    pub registry: String,
    /// The shortcut was a .url before.
    pub url: bool,
    /// The source was found by the present way of searching (line 5 is `2`).
    pub searched: bool,
    pub backdrop: Option<Backdrop>,
}

impl Note {
    /// Takes notes of older versions, which have fewer lines.
    pub fn parse(text: &str) -> Self {
        let mut lines = text.trim_start_matches('\u{FEFF}').lines().map(str::to_owned);
        let mut next = || lines.next();
        Self {
            former: next().unwrap_or_default(),
            style: next(),
            registry: next().unwrap_or_default(),
            url: next().is_some_and(|l| l == "url"),
            searched: next().is_some_and(|l| l == "2"),
            backdrop: next().and_then(|l| l.parse().ok()),
        }
    }

    /// Six lines, or only the first while the tile is not done.
    pub fn format(&self) -> String {
        let Some(style) = &self.style else { return self.former.clone() };
        let (url, searched) = (if self.url { "url" } else { "" }, if self.searched { "2" } else { "" });
        let backdrop = self.backdrop.map(|b| b.to_string()).unwrap_or_default();
        [&self.former, style, &self.registry, url, searched, &backdrop].join("\n")
    }

    pub fn load(id: &Path) -> Result<Self> {
        Ok(Self::parse(&String::from_utf8_lossy(&std::fs::read(id.with_extension("txt"))?)))
    }

    pub fn save(&self, id: &Path) -> Result<()> {
        write_over(&id.with_extension("txt"), self.format().as_bytes())
    }
}

/// In one write, and never empty in between: this process may be ended at any moment, and the first line of a note is the only way back.
pub fn write_over(file: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create(true).truncate(false).open(file)?;
    file.write_all(bytes)?;
    Ok(file.set_len(bytes.len() as u64)?)
}

// ---- stores

/// A folder with tiles and the desktop they belong to.
#[derive(Clone, Debug)]
pub struct Store {
    pub folder: PathBuf,
    pub desktop: PathBuf,
    /// HKCU for the user's own store, which also holds tiles of file types and of the recycle bin; tests pass a registry of their own.
    pub registry: Option<HKEY>,
}

// SAFETY: a registry key may be used by any thread.
unsafe impl Sync for Store {}

impl Store {
    /// The user's desktop.
    pub fn own(place: &Place) -> Self {
        Self { folder: place.icons(), desktop: place.desktop.clone(), registry: is_live(place).then_some(HKEY_CURRENT_USER) }
    }

    /// The desktop of all users.
    pub fn shared(place: &Place) -> Self {
        Self { folder: place.shared.clone(), desktop: place.public_desktop.clone(), registry: None }
    }

    /// The tile an icon belongs to, if it is one of this store.
    pub fn tile_of(&self, icon: &str) -> Option<PathBuf> {
        id_in(icon, &self.folder)
    }

    /// The id for a new tile.
    pub fn new_id(&self) -> Result<PathBuf> {
        let id = GUID::new()?;
        Ok(self.folder.join(format!("{:08x}{:04x}", id.data1, id.data2)))
    }
}

/// Whether this is the desktop that Explorer shows. A place of tests is not: it must reach neither the icons on the screen,
/// which Explorer finds by their name alone, nor the registry of the user.
pub fn is_live(place: &Place) -> bool {
    known_folder(&FOLDERID_Desktop).is_ok_and(|desktop| same(Path::new(&desktop), &place.desktop))
}

pub fn same(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Only for pictures right in the folder: files of this name are deleted and opened to the user later.
fn id_in(icon: &str, folder: &Path) -> Option<PathBuf> {
    let file = Path::new(split(icon).0);
    (has_extension(file, "ico") && same(file.parent()?, folder)).then(|| file.with_extension(""))
}

/// The tile an icon belongs to, whichever of our stores it is in.
pub fn tile_of(place: &Place, icon: &str) -> Option<PathBuf> {
    id_in(icon, &place.icons()).or_else(|| id_in(icon, &place.shared))
}

/// `file,index`; the index counts as 0 if there is none.
pub fn split(icon: &str) -> (&str, i32) {
    let parts = icon.rsplit_once(',').and_then(|(file, index)| Some((file, if index.is_empty() { 0 } else { index.trim().parse().ok()? })));
    parts.unwrap_or((icon, 0))
}

pub fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

// ---- items

/// Something that can have a tile.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// .lnk or .url.
    Shortcut(PathBuf),
    Folder(PathBuf),
    /// A ProgID.
    Type(String),
    Bin { full: bool },
}

/// The path, `type:<ProgID>`, `bin:empty` or `bin:full`.
impl fmt::Display for Item {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Shortcut(path) | Self::Folder(path) => write!(f, "{}", path.display()),
            Self::Type(name) => write!(f, "type:{name}"),
            Self::Bin { full } => write!(f, "bin:{}", state(*full)),
        }
    }
}

const BIN: &str = "{645FF040-5081-101B-9F08-00AA002F954E}";

/// The name of the registry value for a state of the recycle bin.
fn state(full: bool) -> &'static str {
    if full { "full" } else { "empty" }
}

fn bin_key() -> String {
    format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{BIN}\DefaultIcon")
}

fn type_key(name: &str) -> String {
    format!(r"Software\Classes\{name}\DefaultIcon")
}

impl Item {
    /// Whatever lies in a panel. A plain file shows the icon of its type.
    pub fn at(path: &Path) -> Self {
        if is_shortcut(path) {
            Self::Shortcut(path.to_owned())
        } else if path.is_dir() {
            Self::Folder(path.to_owned())
        } else {
            Self::Type(shell::type_of(path))
        }
    }

    /// From line 3 of a note.
    fn noted(line: &str) -> Option<Self> {
        match line {
            "bin:empty" => Some(Self::Bin { full: false }),
            "bin:full" => Some(Self::Bin { full: true }),
            _ => line.strip_prefix("type:").filter(|name| !name.is_empty()).map(|name| Self::Type(name.to_owned())),
        }
    }

    pub fn is_in_registry(&self) -> bool {
        matches!(self, Self::Type(_) | Self::Bin { .. })
    }

    /// The icon it shows now, as `file,index`; empty if it has none of its own. An error if that cannot be told: taken for "none",
    /// our own tile would be written down as the icon before, or the only copy of that be deleted.
    pub fn icon(&self, store: &Store) -> Result<String> {
        let read = |key: &str, name| Ok(match store.registry {
            Some(root) => registry_string(root, key, name)?.unwrap_or_default(),
            None => String::new(),
        });
        match self {
            Self::Type(name) if name.is_empty() => Ok(String::new()),
            Self::Type(name) => read(&type_key(name), ""),
            Self::Bin { full } => read(&bin_key(), state(*full)),
            Self::Folder(path) => {
                let ini = path.join("desktop.ini");
                check_readable(&ini)?;
                Ok(read_ini(&ini, ".ShellClassInfo", "IconResource"))
            }
            Self::Shortcut(path) if has_extension(path, "url") => {
                check_readable(path)?;
                let file = read_ini(path, "InternetShortcut", "IconFile");
                Ok(if file.is_empty() { file } else { format!("{file},{}", read_ini(path, "InternetShortcut", "IconIndex")) })
            }
            Self::Shortcut(path) => Link::open(path)?.icon(),
        }
    }

    /// Empty takes it away (SPEC 4.2, 11.5).
    pub fn set_icon(&self, store: &Store, icon: &str) -> Result<()> {
        let (file, index) = split(icon);
        match self {
            Self::Type(name) => {
                let root = store.registry.ok_or(E_INVALIDARG)?;
                if icon.is_empty() { delete_registry_tree(root, &type_key(name)) } else { set_registry_string(root, &type_key(name), "", icon) }
            }
            Self::Bin { full } => {
                let (root, key) = (store.registry.ok_or(E_INVALIDARG)?, bin_key());
                let set = |name| if icon.is_empty() { delete_registry_value(root, &key, name) } else { set_registry_string(root, &key, name, icon) };
                // The default value is the state the bin is in now; Explorer switches it when that changes.
                let is_now = registry_string(root, &key, "")? == registry_string(root, &key, state(*full))?;
                set(state(*full))?;
                if is_now { set("") } else { Ok(()) }
            }
            Self::Folder(path) if icon.is_empty() => {
                // Only folders without a desktop.ini get a tile, so the file is ours.
                let ini = path.join("desktop.ini");
                if ini.exists() {
                    change_attributes(&ini, NONE, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_READONLY)?;
                    std::fs::remove_file(&ini)?;
                }
                change_attributes(path, NONE, FILE_ATTRIBUTE_READONLY)
            }
            Self::Folder(path) => {
                change_attributes(path, FILE_ATTRIBUTE_READONLY, NONE)?; // or Explorer does not read its desktop.ini
                set_folder_icon(path, file)
            }
            // In one write: Explorer reads the file as soon as it changes and would remember a half-changed icon.
            Self::Shortcut(path) if has_extension(path, "url") => {
                let icon = (!file.is_empty()).then_some((Path::new(file), index));
                write_over(path, &url_with_icon(&std::fs::read(path)?, icon)?)
            }
            Self::Shortcut(path) => {
                let link = Link::open(path)?;
                link.set_icon(file, index)?;
                link.save(path)
            }
        }
    }

    /// Fails without the right to change a file or folder, or while somebody else has it for himself.
    pub fn check_writable(&self) -> Result<()> {
        if let Self::Shortcut(path) | Self::Folder(path) = self {
            // The flag lets folders be opened; "write data" means "add a file" for them.
            OpenOptions::new().access_mode((FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES).0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(path)?;
        }
        Ok(())
    }
}

/// The functions of Windows for ini files say "empty" when somebody has the file for himself. Fine if there is no file.
fn check_readable(ini: &Path) -> Result<()> {
    match std::fs::read(ini) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Whether somebody has a file for himself right now.
pub fn is_in_use(file: &Path) -> bool {
    let violations = [ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION].map(|e| Some(e.0 as i32));
    std::fs::read(file).is_err_and(|error| violations.contains(&error.raw_os_error()))
}

pub fn is_shortcut(path: &Path) -> bool {
    has_extension(path, "lnk") || has_extension(path, "url")
}

/// `Candidates` (SPEC 11.1).
pub fn candidates(store: &Store) -> Vec<Item> {
    let mut found = on_desktop(store);
    if store.registry.is_some() {
        found.extend(types_on(&store.desktop).into_iter().map(|(name, _)| Item::Type(name)));
        found.extend([Item::Bin { full: false }, Item::Bin { full: true }]);
        // Those changed earlier count even when the last file of the kind is gone.
        for file in files_in(&store.folder).filter(|f| has_extension(f, "txt")) {
            let noted = Note::load(&file).ok().and_then(|note| Item::noted(&note.registry));
            found.extend(noted.filter(|item| !found.contains(item)));
        }
    }
    found
}

/// Shortcuts and plain folders without an icon of their own, on the desktop and inside iOS folders.
pub fn on_desktop(store: &Store) -> Vec<Item> {
    let mut found = vec![];
    let mut look = |folder: &Path, is_desktop: bool| {
        let mut ours = vec![];
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            // By the attribute, as in `Place::desktop_folders`.
            if entry.metadata().is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 == 0) {
                found.extend(is_shortcut(&path).then_some(Item::Shortcut(path)));
            } else if folder::is_ours(&path) {
                ours.extend(is_desktop.then_some(path));
            } else {
                let item = Item::Folder(path.clone());
                if !path.join("desktop.ini").exists() || item.icon(store).map_or(true, |icon| store.tile_of(&icon).is_some()) {
                    found.push(item);
                }
            }
        }
        ours
    };
    for folder in look(&store.desktop, true) {
        look(&folder, false);
    }
    found
}

/// Empty if the folder cannot be read.
fn files_in(folder: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file())
}

/// ProgIDs of files on the desktop whose icon comes from their type, each with its first file. Not pictures, which show themselves,
/// or programs, which bring their own.
pub fn types_on(desktop: &Path) -> Vec<(String, PathBuf)> {
    let mut types: Vec<(String, PathBuf)> = vec![];
    for file in folder::items(desktop).unwrap_or_default() {
        if is_shortcut(&file) || !file.is_file() {
            continue;
        }
        let name = shell::type_of(&file);
        if name.is_empty() || types.iter().any(|t| t.0.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let icon = registry_string(HKEY_CLASSES_ROOT, &format!(r"{name}\DefaultIcon"), "").ok().flatten();
        if icon.is_some_and(|icon| !icon.contains("%1")) && shell::image(&file, 48, SIIGBF_THUMBNAILONLY).is_err() {
            types.push((name, file));
        }
    }
    types
}

// ---- icons

/// A .url file with another icon, everything else in it byte for byte the same. Fails without `[InternetShortcut]`.
pub fn url_with_icon(file: &[u8], icon: Option<(&Path, i32)>) -> Result<Vec<u8>> {
    let lines: Vec<&[u8]> = file.split_inclusive(|b| *b == b'\n').collect();
    let header = lines.iter().position(|l| l.trim_ascii().eq_ignore_ascii_case(b"[InternetShortcut]")).ok_or(ERROR_INVALID_DATA)?;
    let mut result = lines[..=header].concat();
    if let Some((file, index)) = icon {
        if !result.ends_with(b"\n") {
            result.extend(b"\r\n");
        }
        result.extend(b"IconFile=");
        result.extend(ansi(file)?);
        result.extend(format!("\r\nIconIndex={index}\r\n").as_bytes());
    }
    let mut in_section = true;
    for line in &lines[header + 1..] {
        in_section &= !line.starts_with(b"[");
        let is = |key: &[u8]| line.get(..key.len()).is_some_and(|start| start.eq_ignore_ascii_case(key));
        if !in_section || !is(b"IconFile=") && !is(b"IconIndex=") {
            result.extend(*line);
        }
    }
    Ok(result)
}

/// In the code page of this Windows, which is how the shell reads a .url file.
fn ansi(path: &Path) -> Result<Vec<u8>> {
    let path = wide(path);
    let mut bytes = vec![0; path.len() * 4];
    let length = unsafe { WideCharToMultiByte(CP_ACP, 0, &path, Some(&mut bytes), None, None) };
    if length == 0 {
        return Err(Error::from_thread());
    }
    bytes.truncate(length as usize);
    Ok(bytes)
}

/// With its %variables% filled in.
pub fn expand(text: &str) -> String {
    let text = wide(text);
    unsafe {
        let mut result = vec![0; ExpandEnvironmentStringsW(&text, None) as usize];
        let length = ExpandEnvironmentStringsW(&text, Some(&mut result)) as usize;
        String::from_utf16_lossy(&result[..length.min(result.len()).saturating_sub(1)]) // it counts the zero at the end
    }
}

/// An icon from the registry, `file,index` with `%variables%` (SPEC 8.10).
pub fn load_icon(gfx: &Gfx, icon: &str, size: i32) -> Result<Image> {
    let (file, index) = split(icon);
    let mut name = [0; 260];
    let file = wide(expand(file));
    if file.len() >= name.len() {
        return Err(E_INVALIDARG.into());
    }
    name[..file.len()].copy_from_slice(&file);
    unsafe {
        let mut found = [HICON::default()];
        // Gives 0xFFFFFFFF if there is no such file, so only the icon tells.
        PrivateExtractIconsW(&name, index, size, size, Some(&mut found), None, 0);
        if found[0].is_invalid() {
            return Err(ERROR_FILE_NOT_FOUND.into());
        }
        let bitmap = gfx.wic.CreateBitmapFromHICON(*Owned::new(found[0]))?;
        let (mut width, mut height) = (0, 0);
        bitmap.GetSize(&mut width, &mut height)?;
        let mut pixels = vec![0; (width * height * 4) as usize];
        bitmap.CopyPixels(std::ptr::null(), width * 4, &mut pixels)?;
        Ok(Image { width: width as usize, height: height as usize, pixels })
    }
}

/// What a tile of the recycle bin is drawn from.
pub fn bin_icon(gfx: &Gfx, full: bool) -> Result<Image> {
    let icon = registry_string(HKEY_CLASSES_ROOT, &format!(r"CLSID\{BIN}\DefaultIcon"), state(full))?;
    load_icon(gfx, &icon.unwrap_or_default(), 256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::Com;
    use crate::system::TestRegistry;

    #[test]
    fn notes_there_and_back() {
        let full = "C:\\Windows\\regedit.exe,0\n6 Clear False False 0.50 \ntype:txtfilelegacy\nurl\n2\n8 8 6 7";
        let note = Note::parse(full);
        assert_eq!(note, Note {
            former: r"C:\Windows\regedit.exe,0".into(),
            style: Some("6 Clear False False 0.50 ".into()),
            registry: "type:txtfilelegacy".into(),
            url: true,
            searched: true,
            backdrop: Some(Backdrop([8, 8, 6, 7])),
        });
        assert_eq!(note.format(), full);
        for text in ["", "a.ico,0", "\n6 Dark False  \n\n\n2\n", "a.ico,0\n5 Dark False  \nbin:full\n\n\n"] {
            assert_eq!(Note::parse(text).format(), text);
        }
        assert_eq!(Note::parse("\u{FEFF}a,1\r\n5 Dark \r\n\r\nurl\r\n2"), Note { former: "a,1".into(), style: Some("5 Dark ".into()), url: true, searched: true, ..Default::default() });
        assert_eq!(Note::parse("a,1"), Note { former: "a,1".into(), ..Default::default() });

        let folder = TestFolder::new();
        let id = folder.join("0123456789ab");
        note.save(&id).unwrap();
        Note::parse("a").save(&id).unwrap(); // shorter
        assert_eq!((std::fs::read(folder.join("0123456789ab.txt")).unwrap(), Note::load(&id).unwrap()), (b"a".to_vec(), Note::parse("a")));
    }

    #[test]
    fn a_url_keeps_everything_else() {
        let icon = Some((Path::new(r"C:\Icon.ico"), 2));
        let mut line = b"IconFile=".to_vec();
        line.extend(ansi(Path::new(r"C:\Icon.ico")).unwrap());
        line.extend(b"\r\nIconIndex=2\r\n");
        let with = |before: &[u8], after: &[u8]| [before, &line, after].concat();

        let other = b"\xCF\xF0\xE8=\xFF\x81\x98\r\nURL=https://example.com/?a=[b]\nIDList=\r\n[Other]\r\nIconFile=kept\r\niconindex=9\r\n\r\nend";
        let header = b"[{x}]\r\nProp3=19,2\r\n [internetshortcut] \r\n";
        let file = [&header[..], b"iconfile=C:\\old.ico\r\n", other].concat();
        let changed = url_with_icon(&file, icon).unwrap();
        assert_eq!(changed, with(header, other));
        assert_eq!(url_with_icon(&changed, icon).unwrap(), changed);
        assert_eq!(url_with_icon(&changed, None).unwrap(), [&header[..], other].concat());
        assert_eq!(url_with_icon(b"[InternetShortcut]", icon).unwrap(), with(b"[InternetShortcut]\r\n", b""));
        for wrong in [&b""[..], b"URL=a", b"[InternetShortcut.A]\r\nURL=a"] {
            assert!(url_with_icon(wrong, icon).is_err());
        }

        let folder = TestFolder::new();
        let url = folder.join("a.url");
        let address = "a".repeat(2000);
        std::fs::write(&url, format!("[InternetShortcut]\r\nURL={address}\r\n")).unwrap();
        let (item, store) = (Item::Shortcut(url.clone()), Store::own(&folder.place()));
        item.set_icon(&store, r"C:\a, b\c.ico,-3").unwrap();
        assert_eq!((item.icon(&store).unwrap().as_str(), read_ini(&url, "InternetShortcut", "URL")), (r"C:\a, b\c.ico,-3", address));
        // Somebody has it for himself: that does not mean that it has no icon.
        let held = OpenOptions::new().read(true).share_mode(0).open(&url).unwrap();
        assert!(read_ini(&url, "InternetShortcut", "IconFile").is_empty() && item.icon(&store).is_err());
        drop(held);
        item.set_icon(&store, "").unwrap();
        assert_eq!(item.icon(&store).unwrap(), "");
    }

    #[test]
    fn only_files_right_in_the_store_are_tiles() {
        assert_eq!([split("a,b.ico,-3"), split("a.ico,"), split("a,b.ico"), split("")], [("a,b.ico", -3), ("a.ico", 0), ("a,b.ico", 0), ("", 0)]);
        let store = Path::new(r"C:\Icons");
        assert_eq!(id_in(r"c:\ICONS\0123456789ab.ICO,0", store), Some(r"c:\ICONS\0123456789ab".into()));
        assert_eq!(id_in(r"C:\Icons\empty.ico", store), Some(r"C:\Icons\empty".into()));
        for other in ["", r"C:\Icons", r"C:\Icons2\a.ico,0", r"C:\Icons\..\a.ico,0", r"C:\Icons\a\b.ico,0", r"C:\Icons\a.dll,0"] {
            assert_eq!(id_in(other, store), None, "{other}");
        }
    }

    #[test]
    fn who_can_have_a_tile() {
        let _com = Com::start().unwrap();
        let folder = TestFolder::new();
        let place = folder.place();
        assert!(!is_live(&place) && Store::own(&place).registry.is_none());
        std::fs::create_dir(place.icons()).unwrap();
        let file = |name: &str, text: &str| std::fs::write(place.desktop.join(name), text).unwrap();
        for name in ["plain", "own icon", "tile", "ours"] {
            std::fs::create_dir(place.desktop.join(name)).unwrap();
        }
        file(r"own icon\desktop.ini", "[.ShellClassInfo]\r\nIconResource=C:\\a.ico,0\r\n");
        file(r"tile\desktop.ini", &format!("[.ShellClassInfo]\r\nIconResource={}\\a.ico,0\r\n", place.icons().display()));
        file(r"ours\desktop.ini", "[.ShellClassInfo]\r\nDirectoryClass=IosFolder\r\n");
        for name in ["a.lnk", "b.URL", "c.txt", "d.ini", "e.ini", "f.exe", r"ours\g.lnk", r"ours\h.ini", r"plain\i.lnk"] {
            file(name, "");
        }
        change_attributes(&place.desktop.join("a.lnk"), FILE_ATTRIBUTE_HIDDEN, NONE).unwrap();
        for (name, text) in [("1.txt", "\n6\ntype:gone\n\n2\n"), ("2.txt", "\n6\nbin:full\n\n2\n"), ("3.txt", ""), ("4.ico", "")] {
            std::fs::write(place.icons().join(name), text).unwrap();
        }

        let shortcuts = |names: &[&str]| names.iter().map(|n| Item::Shortcut(place.desktop.join(n)).to_string()).collect::<Vec<_>>();
        std::fs::create_dir(place.desktop.join(r"ours\inside")).unwrap();
        let folders = ["plain", "tile", r"ours\inside"].map(|n| Item::Folder(place.desktop.join(n)).to_string());
        let all = |store: &Store| { let mut all: Vec<_> = candidates(store).iter().map(|i| i.to_string()).collect(); all.sort(); all };
        let mut expected = [&shortcuts(&["a.lnk", "b.URL", r"ours\g.lnk"])[..], &folders].concat();
        expected.sort();
        assert_eq!(all(&Store::own(&place)), expected);

        let registry = TestRegistry::new();
        let store = Store { registry: Some(*registry.root), ..Store::own(&place) };
        let found = candidates(&store);
        let count = |item: Item| found.iter().filter(|i| **i == item).count();
        let kind = shell::type_of(Path::new("d.ini"));
        assert_eq!([Item::Type(kind.clone()), Item::Type("gone".into()), Item::Bin { full: false }, Item::Bin { full: true }].map(count), [1; 4]);
        assert!(!types_on(&place.desktop).iter().any(|t| t.0 == "exefile"));
        assert_eq!(types_on(&place.desktop).iter().find(|t| t.0 == kind).unwrap().1, place.desktop.join("d.ini"));
    }

    #[test]
    fn icons_of_the_registry() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        for icon in [r"%SystemRoot%\regedit.exe,0", r"%SystemRoot%\System32\imageres.dll,-55"] {
            let image = load_icon(&gfx, icon, 48).unwrap();
            assert_eq!((image.width, image.height), (48, 48));
            assert!(image.pixels.chunks(4).any(|p| p[3] == 0) && image.pixels.chunks(4).any(|p| p[3] == 255));
        }
        assert!(bin_icon(&gfx, true).unwrap().width == 256 && bin_icon(&gfx, false).is_ok());
        assert!(load_icon(&gfx, r"C:\none.dll,0", 48).is_err() && load_icon(&gfx, "", 48).is_err());
        assert_eq!(expand(r"%SystemDrive%\é").to_lowercase(), r"c:\é");
    }
}
