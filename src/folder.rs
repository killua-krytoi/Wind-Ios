//! iOS folders on disk: what makes a folder ours, its icon, its settings (SPEC 3.2, 10.6, 10.7).
//! Any thread with COM.

use std::io::ErrorKind;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Foundation::ERROR_DIR_NOT_EMPTY;
use windows::Win32::Globalization::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::Shell::{SHCNE_CREATE, SHCNE_DELETE, SHCNE_MKDIR, SHCNE_RMDIR, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SIIGBF_RESIZETOFIT};
use windows::core::{PCWSTR, Result};

use crate::backdrop::{Backdrop, Backdrops};
use crate::gfx::Gfx;
use crate::place::Place;
use crate::shell::{self, change_attributes, notify, read_ini, set_folder_icon, write_ini};
use crate::store::is_shortcut;
use crate::style::Style;
use crate::system::Lock;
use crate::{tile, tiles};

/// `DirectoryClass`.
pub const CLASS: &str = "IosFolder";

/// Whether desktop.ini holds `DirectoryClass=IosFolder\r\n`.
pub fn is_ours(folder: &Path) -> bool {
    text_of(folder).is_ok_and(|text| text.contains(OURS))
}

const OURS: &str = "DirectoryClass=IosFolder\r\n";

/// The whole desktop.ini; empty if there is none. An error if somebody keeps it to himself: that says nothing about the folder.
fn text_of(folder: &Path) -> Result<String> {
    let mut tries = 0;
    let bytes = loop {
        match std::fs::read(folder.join("desktop.ini")) {
            Ok(bytes) => break bytes,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => break vec![],
            Err(e) if tries == 20 => return Err(e.into()),
            // Windows locks an ini file while it writes a value, and more than one of our processes does that.
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
        tries += 1;
    };
    Ok(match bytes.strip_prefix(&[0xFF, 0xFE]) {
        Some(wide) => String::from_utf16_lossy(&wide.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
        None => String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// Our folders right on the desktop.
pub fn on_desktop(place: &Place) -> Vec<PathBuf> {
    place.desktop_folders().into_iter().filter(|f| is_ours(f)).collect()
}

/// What is in it, neither hidden nor system, in the order the user has given it (SPEC 29).
pub fn items(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut items = vec![];
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if entry.metadata()?.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM).0 == 0 {
            items.push(entry.path());
        }
    }
    let order = if is_ours(folder) { read(folder, ORDER) } else { String::new() };
    Ok(in_order(items, &order))
}

const ORDER: &str = "Order";

/// What is not in the order comes last, sorted by name as Windows of this language does (SPEC 2).
fn in_order(mut items: Vec<PathBuf>, order: &str) -> Vec<PathBuf> {
    let order: Vec<_> = order.split('|').collect();
    items.sort_by_cached_key(|item| {
        let known = in_order_as(item);
        let name: Vec<u16> = item.file_name().unwrap_or_default().encode_wide().collect();
        (order.iter().position(|name| *name == known).unwrap_or(usize::MAX), sort_key(&name), name)
    });
    items
}

/// What an item is called there. Tiles make a `.lnk` of a `.url`, which has to stay where it was.
fn in_order_as(item: &Path) -> String {
    let name = item.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    name.strip_suffix(".url").map(|stem| format!("{stem}.lnk")).unwrap_or(name)
}

/// Writes down the order of the items. No name has a `|` in it.
pub fn set_order(folder: &Path, items: &[PathBuf]) -> Result<()> {
    let order = format!("|{}|", items.iter().map(|item| in_order_as(item)).collect::<Vec<_>>().join("|"));
    if read(folder, ORDER) == order { Ok(()) } else { write(folder, ORDER, Some(&order)) }
}

/// Bytes that compare as CompareStringEx compares the names. Not that function itself: with Japanese signs and hyphens it can say
/// a < b < c < a, and `sort` ends the program when it notices.
/// Empty if there is none; then the names themselves decide.
fn sort_key(name: &[u16]) -> Vec<u8> {
    let key = |to: Option<&mut [u16]>| unsafe { LCMapStringEx(PCWSTR::null(), LCMAP_SORTKEY | NORM_IGNORECASE.0, name, to, None, None, Default::default()) };
    let mut words = vec![0; key(None) as usize]; // the length is in bytes, so there is room to spare
    let length = key(Some(&mut words)) as usize;
    words.iter().flat_map(|w| w.to_le_bytes()).take(length).collect()
}

/// What an item is called in a panel: shortcuts without their extension.
pub fn name_of(item: &Path) -> String {
    let name = if is_shortcut(item) { item.file_stem() } else { item.file_name() };
    name.unwrap_or_default().to_string_lossy().into_owned()
}

/// Draws the icon anew if anything in it has changed. Makes an ordinary folder one of ours.
pub fn update(place: &Place, gfx: &Gfx, folder: &Path) -> Result<()> {
    let mut items = items(folder)?;
    let is_filled = items.len() > 1;
    items.truncate(9);
    let style = Style::load(place);
    let backdrop = Backdrops::load(place).of(&style, &folder.to_string_lossy());
    // Explorer caches icons by path, so every new picture needs a new file name.
    let name = format!(".icon-{}.ico", hash(place, &style, backdrop, &items));
    let icon = folder.join(&name);
    let ini = text_of(folder)?;
    if icon.exists() && ini.contains(OURS) && ini.contains(&name) {
        return note_filled(folder, is_filled); // or the watcher would hear our own change and go on for ever
    }

    // 48 pixels: for anything larger the shell pads icons that have no big picture with an empty frame.
    let plain = |item: &Path| shell::image(item, 48, SIIGBF_RESIZETOFIT).ok().map(|image| image.premultiplied());
    let pictures: Vec<_> = items.iter().map(|item| tiles::image(place, gfx, item, 64).or_else(|| plain(item))).collect();
    write_hidden(&icon, &tile::folder_icon(gfx, &pictures, &style, backdrop)?)?;
    if !text_of(folder)?.contains(OURS) {
        // Otherwise the file holds the folder's settings.
        let text = format!("\u{FEFF}[.ShellClassInfo]\r\nDirectoryClass={CLASS}\r\n");
        write_hidden(&folder.join("desktop.ini"), &text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>())?;
    }
    // Explorer reads desktop.ini only in read-only or system folders.
    change_attributes(folder, FILE_ATTRIBUTE_READONLY, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    set_folder_icon(folder, &name)?;

    for old in std::fs::read_dir(folder)?.flatten() {
        let other = old.file_name().to_string_lossy().to_lowercase();
        if other.starts_with(".icon-") && other.ends_with(".ico") && other != name {
            _ = std::fs::remove_file(old.path()); // if Explorer is reading it, the next update removes it
        }
    }
    set_order(folder, &items)?; // what comes next goes to the end
    note_filled(folder, is_filled)
}

/// A folder with one thing in it is a new one, or what is left of one that had more: only the latter goes ([`leftovers`]).
fn note_filled(folder: &Path, is_filled: bool) -> Result<()> {
    if is_filled && read(folder, "Filled") != "1" { write(folder, "Filled", Some("1")) } else { Ok(()) }
}

/// Everything the picture depends on, as 12 hex digits. The 1 is the version of the drawing: raise it to have all folder icons drawn anew.
fn hash(place: &Place, style: &Style, backdrop: Option<Backdrop>, items: &[PathBuf]) -> String {
    let tiles = if place.icons_are_on() { style.of_tiles() } else { String::new() };
    let mut key = format!("1{tiles}{}{}{}", style.of_glass(), style.bright, backdrop.map(|b| b.to_string()).unwrap_or_default());
    for item in items {
        let written = std::fs::metadata(item).map_or(0, |m| m.last_write_time());
        key += &format!("|{}{written}", item.file_name().unwrap_or_default().display());
    }
    // FNV-1a. Not the hasher of the standard library, which may change with the compiler.
    let hash = key.bytes().fold(0xCBF29CE484222325, |hash: u64, byte| (hash ^ byte as u64).wrapping_mul(0x100000001B3));
    format!("{:012x}", hash >> 16)
}

fn write_hidden(path: &Path, bytes: &[u8]) -> Result<()> {
    let hidden = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
    if path.exists() {
        // Windows refuses to overwrite such a file.
        change_attributes(path, FILE_FLAGS_AND_ATTRIBUTES(0), hidden | FILE_ATTRIBUTE_READONLY)?;
    }
    std::fs::write(path, bytes)?;
    change_attributes(path, hidden, FILE_FLAGS_AND_ATTRIBUTES(0))
}

/// `UpdateFolders` without the widgets: [`update`] and [`keep_name_hidden`] for those that are ours.
/// One that is deleted or busy is skipped; the next change tries again.
pub fn update_all(place: &Place, gfx: &Gfx, folders: &[PathBuf]) {
    for folder in folders.iter().filter(|f| is_ours(f)) {
        _ = update(place, gfx, folder).and_then(|_| keep_name_hidden(folder));
        // The program has ended while it made this one: what is in there would be lost to the user.
        if is_hidden(folder) && !is_widget(folder) {
            _ = show(folder);
        }
    }
}

/// A new one on the desktop, `Folder`, `Folder 2` and so on (SPEC 6.6). Gives its path.
pub fn create(place: &Place, gfx: &Gfx) -> Result<PathBuf> {
    let folder = new(place)?;
    update(place, gfx, &folder)?;
    Ok(folder)
}

fn new(place: &Place) -> Result<PathBuf> {
    let names = std::iter::once("Folder".to_owned()).chain((2..).map(|n| format!("Folder {n}")));
    let folder = names.map(|name| place.desktop.join(name)).find(|path| !path.exists()).expect("numbers do not end");
    std::fs::create_dir(&folder)?;
    Ok(folder)
}

const HIDDEN: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0);

pub fn is_hidden(folder: &Path) -> bool {
    std::fs::metadata(folder).is_ok_and(|m| m.file_attributes() & HIDDEN.0 == HIDDEN.0)
}

/// A new one with files from the desktops in it (SPEC 26). It stays hidden until [`show`], as Explorer would first put it anywhere.
/// `move_in` moves files as Explorer does, which may ask the user. None if it was refused.
pub fn combine(place: &Place, gfx: &Gfx, files: &[PathBuf], move_in: impl Fn(&[&Path], &Path) -> Result<()>) -> Result<Option<PathBuf>> {
    let _lock = Lock::take(tiles::LOCK)?; // a child would write its icon into a file that has just been moved, and so make another
    let folder = new(place)?;
    change_attributes(&folder, HIDDEN, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    if let Some(first) = files.first() {
        keep_look(place, &folder, first); // it comes to the same place
    }
    update(place, gfx, &folder)?; // from now on it is ours, and [`update_all`] shows it if we do not get that far
    set_order(&folder, files)?;
    // Those of all users first: they need an administrator, and if he says no the others stay where they are, too.
    let (shared, own): (Vec<_>, Vec<_>) = files.iter().map(PathBuf::as_path).partition(|file| file.starts_with(&place.public_desktop));
    for some in [shared, own] {
        if !some.is_empty() && (move_in(&some, &folder).is_err() || some.iter().any(|file| file.exists())) {
            break; // Windows has said why
        }
    }
    if items(&folder)?.is_empty() && remove_empty(&folder).is_ok() {
        return Ok(None);
    }
    _ = tiles::apply_in(place, &folder); // what fails is tried again by the next child
    update(place, gfx, &folder)?;
    Ok(Some(folder))
}

/// Glass suits the wallpaper behind it. What is new gets that of `former`, so that it does not change once more after the next measurement.
pub(crate) fn keep_look(place: &Place, new: &Path, former: &Path) {
    let mut backdrops = Backdrops::load(place);
    if backdrops.follow(new, former) {
        _ = backdrops.save(place);
    }
}

/// A new one that is hidden until [`show`].
pub fn create_hidden(place: &Place, gfx: &Gfx) -> Result<PathBuf> {
    let folder = new(place)?;
    change_attributes(&folder, HIDDEN, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    update(place, gfx, &folder)?;
    Ok(folder)
}

/// Moves files from the desktops into a folder that is there. False if none has got in.
pub fn take_in(place: &Place, gfx: &Gfx, folder: &Path, files: &[PathBuf], move_in: impl Fn(&[&Path], &Path) -> Result<()>) -> Result<bool> {
    let _lock = Lock::take(tiles::LOCK)?;
    let files: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    if is_ours(folder) {
        _ = items(folder).and_then(|items| set_order(folder, &items)); // so the new ones come last, as [`slots`] says
    }
    _ = move_in(&files, folder); // Windows has said why
    if is_ours(folder) {
        _ = tiles::apply_in(place, folder);
        update(place, gfx, folder)?;
    }
    Ok(files.iter().any(|file| !file.exists()))
}

/// Which of the first nine places on its icon these files get in a folder of ours, or in a new one, where they come in this order.
pub fn slots(folder: Option<&Path>, files: &[PathBuf]) -> Vec<(PathBuf, usize)> {
    let there = match folder {
        Some(folder) if is_ours(folder) => items(folder).unwrap_or_default(),
        Some(_) => return vec![],
        None => vec![],
    };
    let new = if folder.is_some() { in_order(files.to_vec(), "") } else { files.to_vec() };
    new.into_iter().enumerate().map(|(i, file)| (file, there.len() + i)).filter(|(_, slot)| *slot < 9).collect()
}

// ---- the last one left

/// Whether there was more in it and now only one thing is, or nothing. Not a widget, which the user has pinned, and not with hidden files
/// of the user, which would be lost to him.
fn is_leftover(folder: &Path) -> bool {
    is_ours(folder) && !is_widget(folder) && !is_hidden(folder) && read(folder, "Filled") == "1" && match items(folder) {
        Ok(items) => items.len() < 2 && files_of(folder, items.first().map(PathBuf::as_path)).is_ok(),
        Err(_) => false,
    }
}

/// `named` may name files, or things that are gone; none stands for all.
pub fn leftovers(place: &Place, named: &[PathBuf]) -> Vec<PathBuf> {
    let folders = if named.is_empty() { on_desktop(place) } else { named.to_vec() };
    folders.into_iter().filter(|folder| is_leftover(folder)).collect()
}

/// Takes the last thing out of a folder, to where the folder is, and removes that. Gives the thing, if there was one.
pub fn dissolve(place: &Place, folder: &Path) -> Result<Option<PathBuf>> {
    let _lock = Lock::take(tiles::LOCK)?;
    if !is_leftover(folder) {
        return Err(ERROR_DIR_NOT_EMPTY.into()); // something has come since
    }
    let item = items(folder)?.pop();
    let out = item.as_ref().map(|item| free_name(place, item));
    if let (Some(item), Some(out)) = (&item, &out) {
        std::fs::rename(item, out)?;
    }
    if let Err(error) = remove_empty(folder) {
        if folder.exists() && let (Some(item), Some(out)) = (&item, &out) {
            _ = std::fs::rename(out, item);
        }
        return Err(error);
    }
    notify(SHCNE_RMDIR, folder);
    if let Some(out) = &out {
        keep_look(place, out, folder);
        notify(if out.is_dir() { SHCNE_MKDIR } else { SHCNE_CREATE }, out);
    }
    Ok(out)
}

/// Moves something out of a folder of ours to the desktop, and gives its new path.
pub fn take_out(place: &Place, item: &Path) -> Result<PathBuf> {
    let _lock = Lock::take(tiles::LOCK)?;
    let out = free_name(place, item);
    std::fs::rename(item, &out)?;
    keep_look(place, &out, item);
    let (gone, new) = if out.is_dir() { (SHCNE_RMDIR, SHCNE_MKDIR) } else { (SHCNE_DELETE, SHCNE_CREATE) };
    notify(gone, item);
    notify(new, &out);
    Ok(out)
}

/// Its own on the desktop, or with a number if there is one of that name.
pub(crate) fn free_name(place: &Place, item: &Path) -> PathBuf {
    let (stem, extension) = (item.file_stem().unwrap_or_default().to_string_lossy(), item.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default());
    let names = std::iter::once(format!("{stem}{extension}")).chain((2..).map(|n| format!("{stem} ({n}){extension}")));
    names.map(|name| place.desktop.join(name)).find(|path| path.symlink_metadata().is_err()).expect("numbers do not end")
}

/// What [`update`] has made in a folder. Fails if there is anything else but `item`.
fn files_of(folder: &Path, item: Option<&Path>) -> Result<Vec<PathBuf>> {
    let mut files = std::fs::read_dir(folder)?.map(|entry| Ok(entry?.path())).collect::<Result<Vec<_>>>()?;
    files.retain(|file| Some(file.as_path()) != item);
    let is_ours = |file: &PathBuf| {
        let name = file.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        name == "desktop.ini" || name.starts_with(".icon-") && name.ends_with(".ico")
    };
    if files.iter().all(is_ours) { Ok(files) } else { Err(ERROR_DIR_NOT_EMPTY.into()) }
}

/// Fails if anything is in there that [`update`] has not made: hidden files of the user are not among the [`items`].
fn remove_empty(folder: &Path) -> Result<()> {
    // The one that makes the folder ours goes last: if another is in use for a moment, it is still one that can be tried again.
    let mut files = files_of(folder, None)?;
    files.sort_by_key(|file| file.extension().is_some_and(|e| e.eq_ignore_ascii_case("ini")));
    files.iter().try_for_each(std::fs::remove_file)?;
    change_attributes(folder, FILE_FLAGS_AND_ATTRIBUTES(0), FILE_ATTRIBUTE_READONLY)?;
    Ok(std::fs::remove_dir(folder)?)
}

/// Shows a hidden folder on the desktop.
pub fn show(folder: &Path) -> Result<()> {
    change_attributes(folder, FILE_FLAGS_AND_ATTRIBUTES(0), HIDDEN)?;
    notify(SHCNE_MKDIR, folder);
    tell_desktop(folder);
    Ok(())
}

fn tell_desktop(folder: &Path) {
    notify(SHCNE_UPDATEITEM, folder);
    folder.parent().map(|desktop| notify(SHCNE_UPDATEDIR, desktop));
}

/// The file with its icon.
pub fn icon_of(folder: &Path) -> Option<PathBuf> {
    let icon = read_ini(&folder.join("desktop.ini"), ".ShellClassInfo", "IconResource");
    let name = icon.rsplit_once(',').map_or(icon.as_str(), |i| i.0);
    (!name.is_empty()).then(|| folder.join(name))
}

fn read(folder: &Path, key: &str) -> String {
    read_ini(&folder.join("desktop.ini"), CLASS, key)
}

fn write(folder: &Path, key: &str, value: Option<&str>) -> Result<()> {
    write_ini(&folder.join("desktop.ini"), CLASS, key, value)
}

pub fn is_widget(folder: &Path) -> bool {
    read(folder, "Widget") == "1"
}

/// Also hides the folder itself, or shows it again. Hidden alone would leave a ghost for people who show hidden files.
pub fn set_widget(folder: &Path, on: bool) -> Result<()> {
    write(folder, "Widget", on.then_some("1"))?;
    if !on {
        return show(folder);
    }
    change_attributes(folder, HIDDEN, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    tell_desktop(folder);
    Ok(())
}

/// What the user chose, or else as the other labels: shown unless large icons are on.
pub fn shows_name(place: &Place, folder: &Path) -> bool {
    match read(folder, "ShowName").as_str() {
        "1" => true,
        "0" => false,
        _ => !place.large_icons_are_on(),
    }
}

/// Explorer shows a no-break space instead of the name; the folder itself is not renamed.
const NO_NAME: &str = "\u{A0}";

pub fn set_shows_name(folder: &Path, on: bool) -> Result<()> {
    write(folder, "ShowName", Some(if on { "1" } else { "0" }))?;
    let ini = folder.join("desktop.ini");
    write_ini(&ini, ".ShellClassInfo", "LocalizedResourceName", (!on).then_some(NO_NAME))?;
    // The shell notices the change when the icon is set again.
    let icon = read_ini(&ini, ".ShellClassInfo", "IconResource");
    set_folder_icon(folder, icon.rsplit_once(',').map_or(icon.as_str(), |i| i.0))
}

/// Renaming a folder in Explorer brings its label back.
pub fn keep_name_hidden(folder: &Path) -> Result<()> {
    let label = read_ini(&folder.join("desktop.ini"), ".ShellClassInfo", "LocalizedResourceName");
    if read(folder, "ShowName") == "0" && label != NO_NAME { set_shows_name(folder, false) } else { Ok(()) }
}

/// The top left corner of the widget window in units of 1/96 inch; None if it was never moved, or to nowhere on this earth.
pub fn position(folder: &Path) -> Option<(f64, f64)> {
    let text = read(folder, "Position");
    let (x, y) = text.split_once(',')?;
    let number = |n: &str| n.trim().parse().ok().filter(|n: &f64| n.abs() < 1e6); // later it is added to in whole pixels
    Some((number(x)?, number(y)?))
}

pub fn set_position(folder: &Path, x: f64, y: f64) -> Result<()> {
    write(folder, "Position", Some(&format!("{x},{y}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::Com;

    #[test]
    fn items_are_sorted_as_windows_does() {
        let folder = TestFolder::new();
        for name in ["item10", "item2", "ab", "a-b", "a b", "_x", "apple", "Zoo", "été", "Etude", "ete", "hidden"] {
            std::fs::write(folder.join(name), "").unwrap();
        }
        change_attributes(&folder.join("hidden"), FILE_ATTRIBUTE_HIDDEN, FILE_FLAGS_AND_ATTRIBUTES(0)).unwrap();
        let names: Vec<_> = items(&folder).unwrap().iter().map(|i| name_of(i)).collect();
        assert_eq!(names, ["_x", "a b", "ab", "a-b", "apple", "ete", "été", "Etude", "item10", "item2", "Zoo"]);
        assert_eq!([name_of(Path::new("a.b.LNK")), name_of(Path::new("a.txt"))], ["a.b", "a.txt"]);
    }

    #[test]
    fn a_folder_keeps_the_order_of_the_user() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        let folder = create(&place, &gfx).unwrap();
        for name in ["a.txt", "Été.url", "c d.txt"] {
            std::fs::write(folder.join(name), "").unwrap();
        }
        set_order(&folder, &["c d.txt", "Été.url", "gone", "a.txt"].map(|name| folder.join(name))).unwrap();
        std::fs::rename(folder.join("Été.url"), folder.join("Été.lnk")).unwrap(); // as tiles do
        std::fs::write(folder.join("b.txt"), "").unwrap();
        assert_eq!(names(&folder), ["c d.txt", "Été", "a.txt", "b.txt"]);
        update(&place, &gfx, &folder).unwrap();
        std::fs::write(folder.join("0.txt"), "").unwrap(); // known by now is only what was there
        assert_eq!(names(&folder), ["c d.txt", "Été", "a.txt", "b.txt", "0.txt"]);
    }

    fn names(folder: &Path) -> Vec<String> {
        items(folder).unwrap().iter().map(|i| name_of(i)).collect()
    }

    /// By the functions of Windows that move the files of the user, too.
    #[test]
    fn files_go_into_a_new_folder() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        let file = |folder: &Path, name: &str| {
            std::fs::write(folder.join(name), name).unwrap();
            folder.join(name)
        };
        let move_in = |files: &[&Path], folder: &Path| {
            assert!(is_hidden(folder) && is_ours(folder));
            crate::widget::move_into(Default::default(), files, folder, false)
        };
        let files = [file(&place.desktop, "Game, moré.txt"), file(&place.desktop, "b.txt"), file(&place.public_desktop, "b.txt")];
        let folder = combine(&place, &gfx, &files, move_in).unwrap().unwrap();
        assert_eq!(folder, place.desktop.join("Folder"));
        assert!(items(&folder).unwrap().len() == 3 && files.iter().all(|f| !f.exists())); // both of the same name
        assert!(is_hidden(&folder) && icon_of(&folder).unwrap().exists());

        // The program has ended here: the next look shows it, but not a widget.
        set_widget(&folder, true).unwrap();
        update_all(&place, &gfx, std::slice::from_ref(&folder));
        assert!(is_hidden(&folder));
        write(&folder, "Widget", None).unwrap();
        update_all(&place, &gfx, std::slice::from_ref(&folder));
        assert!(!is_hidden(&folder) && is_ours(&folder));
    }

    #[test]
    fn without_an_administrator_everything_stays() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        let files = [place.desktop.join("a.txt"), place.public_desktop.join("b.txt")];
        files.iter().for_each(|f| std::fs::write(f, "x").unwrap());
        let asked = std::cell::Cell::new(0);
        let refuse = |some: &[&Path], _: &Path| {
            asked.set(asked.get() + 1);
            assert_eq!(some, [&files[1]]);
            if asked.get() == 1 { Err(windows::Win32::Foundation::E_ACCESSDENIED.into()) } else { Ok(()) } // some refusals are no error
        };
        for _ in 0..2 {
            assert_eq!(combine(&place, &gfx, &files, refuse).unwrap(), None);
        }
        assert!(asked.get() == 2 && files.iter().all(|f| f.exists()) && names(&place.desktop) == ["a.txt"] && place.desktop_folders().is_empty());
    }

    #[test]
    fn only_what_is_left_of_a_folder_dissolves() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        let folder = create(&place, &gfx).unwrap();
        let file = |name: &str| folder.join(name);
        let look = || {
            update(&place, &gfx, &folder).unwrap();
            leftovers(&place, &[]).len()
        };
        // A new one with nothing or one thing in it is only at its beginning.
        assert_eq!(look(), 0);
        std::fs::write(file("a.b.txt"), "a").unwrap();
        assert_eq!(look(), 0);
        std::fs::write(file("b.txt"), "b").unwrap();
        assert_eq!(look(), 0);
        std::fs::remove_file(file("b.txt")).unwrap();
        assert_eq!((look(), leftovers(&place, &[folder.clone(), place.desktop.join("nothing")]).len()), (1, 1));

        // Neither a widget nor one with something in it that nobody sees.
        set_widget(&folder, true).unwrap();
        assert!(look() == 0 && dissolve(&place, &folder).is_err());
        set_widget(&folder, false).unwrap();
        std::fs::write(file("secret"), "x").unwrap();
        change_attributes(&file("secret"), FILE_ATTRIBUTE_HIDDEN, FILE_FLAGS_AND_ATTRIBUTES(0)).unwrap();
        assert!(look() == 0 && dissolve(&place, &folder).is_err() && file("a.b.txt").exists() && file("secret").exists());
        std::fs::remove_file(file("secret")).unwrap();

        // The desktop has one of this name already.
        std::fs::write(place.desktop.join("a.b.txt"), "other").unwrap();
        assert_eq!(dissolve(&place, &folder).unwrap(), Some(place.desktop.join("a.b (2).txt")));
        assert_eq!(names(&place.desktop), ["a.b (2).txt", "a.b.txt"]);
        assert_eq!(std::fs::read(place.desktop.join("a.b (2).txt")).unwrap(), b"a");

        // What is taken out by hand keeps off the others, too.
        std::fs::write(test.join("b.txt"), "b").unwrap();
        assert_eq!(take_out(&place, &test.join("b.txt")).unwrap(), place.desktop.join("b.txt"));
        std::fs::write(test.join("b.txt"), "c").unwrap();
        assert_eq!(take_out(&place, &test.join("b.txt")).unwrap(), place.desktop.join("b (2).txt"));

        // All at once: nothing is left to come out.
        let folder = create(&place, &gfx).unwrap();
        for name in ["a", "b"] {
            std::fs::write(folder.join(name), "").unwrap();
        }
        update(&place, &gfx, &folder).unwrap();
        for name in ["a", "b"] {
            std::fs::remove_file(folder.join(name)).unwrap();
        }
        assert!(dissolve(&place, &folder).unwrap().is_none() && !folder.exists());
    }

    #[test]
    fn new_items_know_their_places_on_the_icon() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        let folder = create(&place, &gfx).unwrap();
        for name in ["b", "d"] {
            std::fs::write(folder.join(name), "").unwrap();
        }
        let files = ["c", "a", "e"].map(|name| place.desktop.join(name));
        let places = |folder| slots(folder, &files).into_iter().map(|(file, i)| (name_of(&file), i)).collect::<Vec<_>>();
        assert_eq!(places(Some(&folder)), [("a".into(), 2), ("c".into(), 3), ("e".into(), 4)]);
        assert_eq!(places(None), [("c".into(), 0), ("a".into(), 1), ("e".into(), 2)]);
        assert!(places(Some(&place.desktop)).is_empty()); // its icon shows nothing of what is in it
        for name in 1..7 {
            std::fs::write(folder.join(name.to_string()), "").unwrap();
        }
        assert_eq!(places(Some(&folder)), [("a".into(), 8)]);
    }

    #[test]
    fn hidden_files_are_not_deleted_with_the_folder() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        let file = place.desktop.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        change_attributes(&file, FILE_ATTRIBUTE_HIDDEN, FILE_FLAGS_AND_ATTRIBUTES(0)).unwrap();
        let folder = combine(&place, &gfx, &[file], |files, folder| crate::widget::move_into(Default::default(), files, folder, false)).unwrap().unwrap();
        assert_eq!(std::fs::read(folder.join("a.txt")).unwrap(), b"x");
    }

    #[test]
    fn its_glass_suits_the_place_at_once() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        write_ini(&place.settings(), "Style", "Look", Some("Clear")).unwrap();
        let file = place.desktop.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        std::fs::write(place.install.join("backdrops.txt"), format!("{}|8 6 7 8\r\n", file.display())).unwrap();
        let folder = combine(&place, &gfx, &[file], |files, folder| crate::widget::move_into(Default::default(), files, folder, false)).unwrap().unwrap();
        assert_eq!(Backdrops::load(&place).of(&Style::load(&place), &folder.to_string_lossy()), Some(Backdrop([8, 6, 7, 8])));
    }

    /// What a child finds to do half a second later is seen as blinking.
    #[test]
    fn a_new_folder_is_finished_at_once() {
        let _com = Com::start().unwrap();
        let (test, gfx) = (TestFolder::new(), Gfx::new().unwrap());
        let place = test.place();
        write_ini(&place.settings(), "Style", "Look", Some("Clear")).unwrap();
        std::fs::create_dir_all(place.icons()).unwrap();
        std::fs::write(place.icons().join("on"), "").unwrap();
        let files = ["a", "b"].map(|name| {
            let file = place.desktop.join(name).with_extension("lnk");
            let link = shell::Link::new().unwrap();
            link.set_target(r"C:\Windows\regedit.exe").unwrap();
            link.save(&file).unwrap();
            file
        });
        // Dark at one place, bright at the other.
        std::fs::write(place.install.join("backdrops.txt"), format!("{}|8 8 8 8\r\n{}|0 0 0 0\r\n", files[0].display(), files[1].display())).unwrap();
        let store = crate::store::Store::own(&place);
        tiles::apply(&place, &store).unwrap();
        let folder = combine(&place, &gfx, &files, |files, folder| crate::widget::move_into(Default::default(), files, folder, false)).unwrap().unwrap();
        let icon = icon_of(&folder);
        tiles::apply(&place, &store).unwrap();
        update(&place, &gfx, &folder).unwrap();
        assert_eq!(icon_of(&folder), icon);

        // The same for one that comes later.
        let link = shell::Link::new().unwrap();
        link.set_target(r"C:\Windows\notepad.exe").unwrap();
        link.save(place.desktop.join("c.lnk")).unwrap();
        let move_in = |files: &[&Path], folder: &Path| crate::widget::move_into(Default::default(), files, folder, true);
        assert!(take_in(&place, &gfx, &folder, &[place.desktop.join("c.lnk")], move_in).unwrap());
        let icon = icon_of(&folder);
        tiles::apply(&place, &store).unwrap();
        update(&place, &gfx, &folder).unwrap();
        assert_eq!(icon_of(&folder), icon);
    }

    /// CompareStringEx goes round in circles with some names, and with a few hundred of that kind `sort` ended the program.
    #[test]
    fn names_that_windows_cannot_put_in_order_have_one() {
        let wide = |name: &str| name.encode_utf16().collect::<Vec<u16>>();
        let compare = |a: &[u16], b: &[u16]| unsafe { CompareStringEx(PCWSTR::null(), NORM_IGNORECASE, a, b, None, None, None) };
        let [a, b, c] = ["-ヽヿ-ゐヹげ--ナ-", "-ぃク", "-\u{309A}-ィ--っぃぱ-"].map(wide);
        assert_eq!([compare(&a, &b), compare(&b, &c), compare(&a, &c)], [CSTR_LESS_THAN, CSTR_LESS_THAN, CSTR_GREATER_THAN]);
        // Everywhere else the order is the same.
        let words = ["a-b", "ab", "a b", "Été", "ete", "été", "co-op", "CO-OP", "10", "2", "_", "1.2", "(é)"];
        for (a, b) in words.iter().flat_map(|a| words.map(|b| (*a, b))) {
            let (a, b) = (wide(a), wide(b));
            assert_eq!(sort_key(&a).cmp(&sort_key(&b)) as i32, compare(&a, &b).0 - 2);
        }
    }

    /// Checks 7 to 9, 11, 13 to 15, on a folder made by hand.
    #[test]
    fn settings_live_in_the_folder() {
        let _com = Com::start().unwrap();
        let test = TestFolder::new();
        let place = test.place();
        let folder = place.desktop.join("Folder");
        std::fs::create_dir(&folder).unwrap();
        assert!(!is_ours(&folder));
        let ini: Vec<u8> = "\u{FEFF}[.ShellClassInfo]\r\nDirectoryClass=IosFolder\r\nIconResource=.icon-1.ico,0\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(folder.join("desktop.ini"), ini).unwrap();
        assert!(is_ours(&folder) && on_desktop(&place) == [folder.clone()]);
        assert!(shows_name(&place, &folder) && !is_widget(&folder) && position(&folder).is_none());

        let attributes = || std::fs::metadata(&folder).unwrap().file_attributes() & 6;
        set_shows_name(&folder, false).unwrap();
        set_widget(&folder, true).unwrap();
        set_position(&folder, -120.5, 40.0).unwrap();
        assert!(!shows_name(&place, &folder) && is_widget(&folder) && position(&folder) == Some((-120.5, 40.0)) && attributes() == 6);
        let label = || read_ini(&folder.join("desktop.ini"), ".ShellClassInfo", "LocalizedResourceName");
        assert_eq!(label(), NO_NAME);
        for damaged in ["1e300,0", "0,-inf", "NaN,NaN", "1", ","] {
            write(&folder, "Position", Some(damaged)).unwrap();
            assert_eq!(position(&folder), None, "{damaged}");
        }
        write_ini(&folder.join("desktop.ini"), ".ShellClassInfo", "LocalizedResourceName", None).unwrap(); // as renaming does
        keep_name_hidden(&folder).unwrap();
        assert_eq!(label(), NO_NAME);
        set_widget(&folder, false).unwrap();
        set_shows_name(&folder, true).unwrap();
        assert!(is_ours(&folder) && attributes() == 0 && label().is_empty());

        // Somebody is writing it just now, or keeps it for longer.
        let lock = |file: &Path| { use std::os::windows::fs::OpenOptionsExt; std::fs::OpenOptions::new().write(true).share_mode(0).open(file).unwrap() };
        let held = lock(&folder.join("desktop.ini"));
        let other = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(80)); drop(held) });
        assert!(is_ours(&folder));
        other.join().unwrap();
        let held = lock(&folder.join("desktop.ini"));
        assert!(update(&place, &Gfx::new().unwrap(), &folder).is_err());
        drop(held);

        std::fs::write(place.former_layout(), "48 75 100").unwrap();
        assert!(shows_name(&place, &folder)); // chosen
        write(&folder, "ShowName", None).unwrap();
        assert!(!shows_name(&place, &folder));
        std::fs::remove_file(place.former_layout()).unwrap();
        assert!(shows_name(&place, &folder));
    }

    fn icons(folder: &Path) -> Vec<String> {
        let names = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|n| n.starts_with(".icon-")).collect()
    }

    /// As Explorer shows it.
    fn shown_name(folder: &Path) -> String {
        use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};
        unsafe {
            let item: IShellItem = SHCreateItemFromParsingName(&shell::wide(folder), None).unwrap();
            let name = item.GetDisplayName(SIGDN_NORMALDISPLAY).unwrap();
            let text = name.to_string().unwrap();
            windows::Win32::System::Com::CoTaskMemFree(Some(name.0 as _));
            text
        }
    }

    /// Checks 1 to 6, 8, 10, 12.
    #[test]
    fn a_folder_becomes_ours_and_follows_its_items() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let test = TestFolder::new();
        let place = test.place();
        let folder = place.desktop.join("Games");
        std::fs::create_dir(&folder).unwrap();
        assert!(!is_ours(&folder));
        update_all(&place, &gfx, std::slice::from_ref(&folder));
        assert!(!is_ours(&folder) && icons(&folder).is_empty()); // only those that are ours already
        update(&place, &gfx, &folder).unwrap();
        assert!(is_ours(&folder) && std::fs::metadata(&folder).unwrap().permissions().readonly());
        assert_eq!(std::fs::read(folder.join("desktop.ini")).unwrap()[..2], [0xFF, 0xFE]);
        let first = icons(&folder);
        assert!(first.len() == 1 && first[0].len() == ".icon-0123456789ab.ico".len());
        let written = || std::fs::metadata(folder.join(&icons(&folder)[0])).unwrap().last_write_time();
        let before = written();
        update(&place, &gfx, &folder).unwrap();
        assert_eq!((icons(&folder), written()), (first.clone(), before));

        for program in ["notepad.exe", "regedit.exe"] {
            std::fs::copy(Path::new(r"C:\Windows").join(program), folder.join(program)).unwrap();
        }
        update(&place, &gfx, &folder).unwrap();
        let second = icons(&folder);
        assert!(second.len() == 1 && second != first && items(&folder).unwrap().len() == 2);
        gfx.load(&folder.join(&second[0]), |sizes| { assert_eq!(sizes, crate::ico::SIZES.map(|s| (s as u32, s as u32))); 0 }).unwrap();
        assert_eq!(read_ini(&folder.join("desktop.ini"), ".ShellClassInfo", "IconResource"), format!("{},0", second[0]));

        set_shows_name(&folder, false).unwrap();
        set_widget(&folder, true).unwrap();
        set_position(&folder, -120.5, 40.0).unwrap();
        std::fs::write(folder.join("a.txt"), "").unwrap();
        update(&place, &gfx, &folder).unwrap();
        assert!(icons(&folder) != second && !shows_name(&place, &folder) && is_widget(&folder) && position(&folder) == Some((-120.5, 40.0)));
        assert_eq!(std::fs::metadata(&folder).unwrap().file_attributes() & 6, 6);
        assert_eq!(shown_name(&folder), NO_NAME);
        set_shows_name(&folder, true).unwrap();
        assert_eq!(shown_name(&folder), "Games");
    }

    #[test]
    fn a_folder_depends_on_the_style_and_only_on_nine() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let test = TestFolder::new();
        let place = test.place();
        std::fs::write(place.desktop.join("folder 2"), "").unwrap(); // a file is in the way, too
        let folder = create(&place, &gfx).unwrap();
        assert_eq!([create(&place, &gfx).unwrap(), folder.clone()], ["Folder 3", "Folder"].map(|n| place.desktop.join(n)));
        (0..9).for_each(|i| std::fs::write(folder.join(format!("{i}.txt")), "").unwrap());
        let updated = || { update(&place, &gfx, &folder).unwrap(); icons(&folder) };
        let nine = updated();
        std::fs::write(folder.join("Z.txt"), "").unwrap();
        assert_eq!(updated(), nine);
        write_ini(&place.settings(), "Style", "Look", Some("Light")).unwrap();
        assert_eq!(updated(), nine); // tiles are off, and the glass is the same
        std::fs::create_dir(place.icons()).unwrap();
        std::fs::write(place.icons().join("on"), "").unwrap();
        let tiles = updated();
        assert!(tiles != nine);
        write_ini(&place.settings(), "Style", "Density", Some("0.60")).unwrap();
        assert!(updated() != tiles && icons(&folder).len() == 1);
    }
}
