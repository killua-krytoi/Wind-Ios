//! Desktop layouts as files (SPEC 3.4).
//!
//! They hold shell ids, and those hold file names: never print them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows::Win32::Foundation::{POINT, SIZE};
use windows::core::Result;

use crate::grid::Spot;
use crate::place::Place;
use crate::shell::{Item, Layout, Pidl};

impl Layout {
    /// None if the first line is not one. Damaged items are left out. `labels` is not in the files; it is true here.
    pub fn parse(text: &str) -> Option<Self> {
        let mut lines = text.trim_start_matches('\u{feff}').split(['\r', '\n']).filter(|line| !line.is_empty());
        let head = lines.next()?.split(' ').map(|n| n.parse().ok()).collect::<Option<Vec<i32>>>()?;
        let [icon_size, x, y, ref rest @ ..] = head[..] else { return None };
        // The limits of Windows, and more than any grid has: a widget as large as some cells of a damaged file would end the program.
        if !(16..=256).contains(&icon_size) || !(16..=2000).contains(&x) || !(16..=2000).contains(&y) {
            return None;
        }
        let snaps = rest.first().is_none_or(|s| *s == 1); // Windows has it on by default
        Some(Self { icon_size, step: POINT { x, y }, snaps, labels: true, items: lines.filter_map(item).collect() })
    }

    pub fn format(&self) -> String {
        let mut text = format!("{} {} {} {}\r\n", self.icon_size, self.step.x, self.step.y, self.snaps as i32);
        for item in &self.items {
            _ = write!(text, "{} {} {}\r\n", item.at.x, item.at.y, base64(item.id.bytes()));
        }
        text
    }

    /// None if there is no such file, or none that makes sense: a new one may take its place.
    /// One that only cannot be read at the moment is an error.
    pub(crate) fn read(file: &Path) -> Result<Option<Self>> {
        match std::fs::read(file) {
            Ok(bytes) => Ok(Self::parse(&String::from_utf8_lossy(&bytes))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Whole or not at all: written beside it and renamed, as this is the only copy of the user's desktop.
    pub fn save(&self, file: &Path) -> Result<()> {
        let new = file.with_extension("new");
        let written = std::fs::File::create(&new).and_then(|mut f| {
            f.write_all(self.format().as_bytes())?;
            f.sync_all() // or the name could be on the disk before the content when the power goes
        });
        let saved = written.and_then(|()| std::fs::rename(&new, file));
        if saved.is_err() {
            _ = std::fs::remove_file(&new);
        }
        Ok(saved?)
    }

    /// Where everything lies, without the ids.
    pub(crate) fn spots(&self) -> Vec<Spot> {
        self.items.iter().map(|i| Spot { path: i.path.clone(), at: i.at }).collect()
    }

    /// The items at these spots, in their order; those that are not in this layout are left out.
    pub(crate) fn at(&self, spots: &[Spot]) -> Vec<Item> {
        let mut items = HashMap::new();
        for item in &self.items {
            items.entry(item.path.to_lowercase()).or_insert(item); // of several with one path the first counts
        }
        spots.iter().filter_map(|s| Some(Item { at: s.at, ..(*items.get(&s.path.to_lowercase())?).clone() })).collect()
    }
}

fn item(line: &str) -> Option<Item> {
    let mut parts = line.split(' ');
    let at = POINT { x: parts.next()?.parse().ok()?, y: parts.next()?.parse().ok()? };
    let id = Pidl::from_bytes(&from_base64(parts.next()?)?).ok()?;
    Some(Item { at, path: id.path().unwrap_or_default(), id })
}

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut text = String::new();
    for part in bytes.chunks(3) {
        let bits = part.iter().fold(0, |bits, b| bits << 8 | *b as usize) << (8 * (3 - part.len()));
        for i in 0..4 {
            text.push(if i <= part.len() { DIGITS[bits >> (18 - 6 * i) & 63] as char } else { '=' });
        }
    }
    text
}

fn from_base64(text: &str) -> Option<Vec<u8>> {
    let digits = text.trim_end_matches('=');
    if text.len() % 4 != 0 || text.len() - digits.len() > 2 {
        return None;
    }
    let mut bytes = vec![];
    for part in digits.as_bytes().chunks(4) {
        let mut bits = 0;
        for digit in part {
            bits = bits << 6 | DIGITS.iter().position(|d| d == digit)? as u32;
        }
        bits <<= 6 * (4 - part.len()); // now 24 of them
        bytes.extend(&bits.to_be_bytes()[1..part.len()]);
    }
    Some(bytes)
}

/// `desktop-layout-large-<W>x<H>.txt`.
pub fn large_file(place: &Place, screen: SIZE) -> PathBuf {
    place.install.join(format!("desktop-layout-large-{}x{}.txt", screen.cx, screen.cy))
}

/// All `<start>*.txt` of the installation.
pub(crate) fn files(place: &Place, start: &str) -> Result<Vec<PathBuf>> {
    let mut found = vec![];
    for entry in std::fs::read_dir(&place.install)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with(start) && name.ends_with(".txt") {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Puts a shortcut in the place of the one it replaces, in every layout there is (SPEC 11.4). Called in the child process;
/// the resident writes none of these files meanwhile, and sees by the time of the file that something was replaced
/// (`Desk::while_files_change`). So write only those in which the old one was found.
///
/// Only for the user's own desktop: the last part of an id, which is what a layout holds, means a file there and not one on the public desktop.
/// The ids may be complete or relative to the desktop. The old file need not exist any more.
pub fn exchange(place: &Place, old: &Pidl, new: &Pidl) -> Result<()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(()); // each reads the files, changes a line and writes them
    let _turn = ONE_AT_A_TIME.lock().unwrap();
    let (old, new) = (old.path()?.to_lowercase(), new.child()?);
    for file in files(place, "desktop-layout")? {
        let Some(mut layout) = Layout::read(&file)? else { continue };
        let Some(item) = layout.items.iter_mut().find(|i| i.path.to_lowercase() == old) else { continue };
        item.id = new.clone();
        layout.save(&file)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::Com;
    use std::os::windows::fs::OpenOptionsExt;

    const BIN: &str = "FAAfeEDwX2SBUBsQnwgAqgAvlU4AAA==";

    #[test]
    fn base64_is_the_usual_one() {
        for (bytes, text) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg==")] {
            assert_eq!(base64(bytes.as_bytes()), text);
            assert_eq!(from_base64(text).unwrap(), bytes.as_bytes());
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(from_base64(&base64(&all)).unwrap(), all);
        for damaged in ["Zg", "Zg=", "Z===", "====", "Zm9*", "Zm 9", "Zg==Zg=="] {
            assert!(from_base64(damaged).is_none(), "{damaged}");
        }
    }

    #[test]
    fn a_file_from_the_former_version_stays_as_it_is() {
        let _com = Com::start().unwrap();
        let text = format!("48 75 100 1\r\n14 102 {BIN}\r\n-1214 -2 {BIN}\r\n");
        let layout = Layout::parse(&text).unwrap();
        assert_eq!((layout.icon_size, layout.step, layout.snaps), (48, POINT { x: 75, y: 100 }, true));
        assert_eq!(layout.items[0].at, POINT { x: 14, y: 102 });
        assert_eq!(layout.items[1].at, POINT { x: -1214, y: -2 });
        assert_eq!(layout.items[0].path, "::{645FF040-5081-101B-9F08-00AA002F954E}");
        assert_eq!(layout.format(), text);
        assert_eq!(Layout::parse(&layout.format()).unwrap().format(), text);
        // The same with other ends of lines, and from a file with a mark at its start.
        for end in ["\n", "\r"] {
            assert_eq!(Layout::parse(&format!("\u{feff}{}", text.replace("\r\n", end))).unwrap().format(), text);
        }
        assert!(Layout::parse("48 75 100").unwrap().snaps && !Layout::parse("48 75 100 0").unwrap().snaps);
    }

    #[test]
    fn damaged_lines_are_left_out() {
        let _com = Com::start().unwrap();
        let items = format!("1 2 {BIN}\nx 2 {BIN}\n1 2\n\n1 2 FAAf\n1 2 %\n1\n3 4 {BIN}\n5 6 FAAfeEDw");
        let layout = Layout::parse(&format!("48 75 100 1\n{items}")).unwrap();
        assert_eq!(layout.items.iter().map(|i| i.at.x).collect::<Vec<_>>(), [1, 3]);
        for head in ["", "48 75", "a 75 100 1", "48  100 1", "0 75 100 1", "48 0 100 1", "48 75 -1 1", "72 2000000000 100 0", "72 100 1 0", "100000 100 100"] {
            assert!(Layout::parse(&format!("{head}\n{items}")).is_none(), "{head}");
        }
    }

    #[test]
    fn saving_leaves_the_former_file_if_it_fails() {
        let _com = Com::start().unwrap();
        let folder = TestFolder::new();
        let (file, new) = (folder.join("desktop-layout.txt"), folder.join("desktop-layout.new"));
        let layout = Layout::parse(&format!("48 75 100 1\n1 2 {BIN}")).unwrap();
        assert!(Layout::read(&file).unwrap().is_none());
        layout.save(&file).unwrap();
        layout.save(&file).unwrap(); // over the former one
        assert_eq!(std::fs::read_to_string(&file).unwrap(), layout.format());
        assert!(!new.exists());

        let other = Layout { icon_size: 72, ..layout.clone() };
        std::fs::create_dir(&new).unwrap(); // in its way
        assert!(other.save(&file).is_err());
        assert_eq!(Layout::read(&file).unwrap().unwrap().icon_size, 48);
        std::fs::remove_dir(&new).unwrap();
        let open = std::fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap(); // may be read, not replaced
        assert!(other.save(&file).is_err());
        assert!(!new.exists() && Layout::read(&file).unwrap().unwrap().icon_size == 48);
        drop(open);
        other.save(&file).unwrap();
        assert_eq!(Layout::read(&file).unwrap().unwrap().icon_size, 72);
        let _open = std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
        assert!(Layout::read(&file).is_err()); // there, but not to be read now
    }

    #[test]
    fn a_replaced_file_keeps_its_place_in_every_layout() {
        let _com = Com::start().unwrap();
        let folder = TestFolder::new();
        let place = folder.place();
        let id = |name: &str| {
            std::fs::write(place.desktop.join(name), "").unwrap();
            Pidl::of(place.desktop.join(name)).unwrap()
        };
        let (old, new, other) = (id("wi-test old.url"), id("wi-test old.lnk"), id("wi-test other.lnk"));
        let line = |id: &Pidl| base64(id.child().unwrap().bytes());
        let write = |name: &str, text: String| std::fs::write(place.install.join(name), text).unwrap();
        let read = |name: &str| std::fs::read_to_string(place.install.join(name)).unwrap();
        for name in ["desktop-layout.txt", "desktop-layout-large-100x100.txt", "desktop-layout-large.txt", "other.txt"] {
            write(name, format!("48 75 100 1\r\n1 2 {}\r\n3 4 {}\r\n", line(&other), line(&old)));
        }
        let untouched = format!("48 75 100\n1 2 {}", line(&other)); // would be formatted anew
        write("desktop-layout-large-2x2.txt", untouched.clone());
        write("desktop-layout-large-3x3.txt", "damaged".into());

        std::fs::remove_file(place.desktop.join("wi-test old.url")).unwrap();
        // Relative ids, which lead to the real desktop: this one is not it.
        exchange(&place, &old.child().unwrap(), &new).unwrap();
        for name in ["desktop-layout.txt", "desktop-layout-large-100x100.txt", "desktop-layout-large.txt"] {
            assert!(read(name) == format!("48 75 100 1\r\n1 2 {}\r\n3 4 {}\r\n", line(&other), line(&new)));
        }
        assert!(read("other.txt").contains(&line(&old)) && read("desktop-layout-large-2x2.txt") == untouched);
        assert_eq!(read("desktop-layout-large-3x3.txt"), "damaged");
        exchange(&place, &old, &new).unwrap(); // a file of that name elsewhere
        assert!(read("desktop-layout.txt").contains(&line(&new)));
    }

    /// Everything on the desktop as this process sees it, without asking Explorer: its ids are the ones in our files.
    /// Prints nothing, as these are file names.
    #[test]
    #[ignore = "looks at the desktop"]
    fn ids_of_the_real_desktop_lead_to_their_files_and_back() {
        use windows::Win32::UI::Shell::{SHCONTF_FOLDERS, SHCONTF_NONFOLDERS, SHGetDesktopFolder};
        let _com = Com::start().unwrap();
        let mut items = vec![];
        unsafe {
            let mut all = None;
            SHGetDesktopFolder().unwrap().EnumObjects(Default::default(), (SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0) as u32, &mut all).unwrap();
            let all = all.unwrap();
            let mut next = [std::ptr::null_mut()];
            while all.Next(&mut next, None).is_ok() && !next[0].is_null() {
                let id = Pidl::from_bytes(std::slice::from_raw_parts(next[0] as *const u8, windows::Win32::UI::Shell::ILGetSize(Some(next[0])) as usize)).unwrap();
                windows::Win32::System::Com::CoTaskMemFree(Some(next[0] as _));
                next[0] = std::ptr::null_mut();
                items.push(Item { at: POINT { x: items.len() as i32, y: 2 }, path: id.path().unwrap_or_default(), id });
            }
        }
        let layout = Layout { icon_size: 48, step: POINT { x: 75, y: 100 }, snaps: true, labels: true, items };
        let again = Layout::parse(&layout.format()).unwrap();
        assert!(again.format() == layout.format() && again.spots() == layout.spots());
        let desktop = crate::shell::known_folder(&windows::Win32::UI::Shell::FOLDERID_Desktop).unwrap();
        let files: Vec<_> = layout.items.iter().filter(|i| Path::new(&i.path).parent() == Some(Path::new(&desktop))).collect();
        let found = files.iter().filter(|i| Pidl::of(&i.path).and_then(|p| p.child()?.path()).is_ok_and(|p| p == i.path)).count();
        println!("{} items, {} of them files of the user, {found} found again by their last part", layout.items.len(), files.len());
        assert!(!files.is_empty() && found == files.len());
    }
}
