//! The places of the desktop icons as Explorer itself keeps them, for its next start.
//!
//! A starting Explorer puts every icon where this list has its name, and all others wherever there is room. When icons are switched, dozens
//! of files get another extension; they lay all over the desktop until we had put them back. So between the end of one Explorer and the start
//! of the next the list gets the present names and places. The format is not documented. It was read from the values of a real desktop,
//! so anything that looks different is left alone: then icons are put back a moment later, as after any other start ([`crate::desk`]).

use std::collections::HashMap;
use std::path::Path;

use windows::Win32::Foundation::{POINT, SIZE};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::FWF_HIDEFILENAMES;
use windows::core::{PCWSTR, Result, w};

use crate::desk::screen;
use crate::shell::Layout;
use crate::system::registry_number;

/// Writes these places into the list. Only while no Explorer runs: it writes the list when it ends. True if that was possible.
/// `public` is the desktop of all users.
// shortcut: only grids that are in the list already. For an icon size or screen that Explorer has never started with there is none, so
// icons are put back later that one time; its own entry could be made from the spacing after `Desktop::set_icons`.
pub fn set_places(layout: &Layout, public: &Path) -> Result<bool> {
    let places = layout.items.iter().filter_map(|item| Some((name_of(&item.path, public)?, item.at))).collect();
    let Some(new) = List::parse(&read()?).and_then(|list| list.with_places(&places, screen())) else { return Ok(false) };
    write(VALUE, REG_BINARY, &new.bytes())?;
    show_names()?;
    Ok(true)
}

/// With names the cells are higher than without, and Explorer goes by the ones it finds here. The program hides names in its own way
/// (SPEC 8.3); this flag is a leftover from its earlier versions, and all icons would lie closer together.
fn show_names() -> Result<()> {
    let flags = registry_number(HKEY_CURRENT_USER, KEY_NAME, "FFlags")?.unwrap_or_default();
    let without = flags & !(FWF_HIDEFILENAMES.0 as u32);
    if flags == without { Ok(()) } else { write(w!("FFlags"), REG_DWORD, &without.to_le_bytes()) }
}

const KEY_NAME: &str = r"Software\Microsoft\Windows\Shell\Bags\1\Desktop";
const KEY: PCWSTR = w!(r"Software\Microsoft\Windows\Shell\Bags\1\Desktop");
const VALUE: PCWSTR = w!("IconLayouts");

fn read() -> Result<Vec<u8>> {
    let mut size = 0;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, KEY, VALUE, RRF_RT_REG_BINARY, None, None, Some(&mut size)).ok()? };
    let mut bytes = vec![0; size as usize];
    unsafe { RegGetValueW(HKEY_CURRENT_USER, KEY, VALUE, RRF_RT_REG_BINARY, None, Some(bytes.as_mut_ptr() as _), Some(&mut size)).ok()? };
    bytes.truncate(size as usize);
    Ok(bytes)
}

fn write(value: PCWSTR, kind: REG_VALUE_TYPE, bytes: &[u8]) -> Result<()> {
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, KEY, value, kind.0, Some(bytes.as_ptr() as _), bytes.len() as u32).ok() }
}

/// How the list names an item: the file, `>`, and whether it is a folder or lies on the desktop of all users.
fn name_of(path: &str, public: &Path) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    if path.starts_with("::") {
        return Some(format!("{path}>  \0"));
    }
    let path = Path::new(path);
    let kind = if path.is_dir() { '\\' } else { ' ' };
    let whose = if path.parent().is_some_and(|folder| crate::store::same(folder, public)) { '|' } else { ' ' };
    Some(format!("{}>{kind}{whose}\0", path.file_name()?.to_string_lossy()))
}

#[derive(Clone, Debug, PartialEq)]
struct List {
    head: [u8; 24],
    names: Vec<String>,
    grids: Vec<Grid>,
}

/// The places for one icon size and screen, in cells of the grid Explorer has there.
#[derive(Clone, Debug, PartialEq)]
struct Grid {
    /// Among other things the number of columns and rows.
    head: [u8; 44],
    /// Column, row and the number of the name.
    spots: Vec<(f32, f32, u16)>,
}

impl Grid {
    fn number(&self, at: usize) -> u32 {
        u32::from_le_bytes([self.head[at], self.head[at + 1], self.head[at + 2], self.head[at + 3]])
    }
}

struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    /// Of things that follow, each of at least `size` bytes: a damaged number must not ask for gigabytes.
    fn count(&mut self, size: usize) -> Option<usize> {
        let count = usize::try_from(u64::from_le_bytes(self.array()?)).ok()?;
        (count.checked_mul(size)? <= self.0.len()).then_some(count)
    }
}

impl List {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut rest = Bytes(bytes);
        let head: [u8; 24] = rest.array()?;
        if head[16..] != [3, 0, 1, 0, 1, 0, 1, 0] {
            return None; // another version
        }
        let mut names = vec![];
        for _ in 0..rest.count(8)? {
            let length = rest.count(2)?;
            names.push(String::from_utf16(&rest.take(length * 2)?.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).ok()?);
        }
        let mut grids = vec![];
        for _ in 0..rest.count(52)? {
            let head = rest.array()?;
            let mut spots = vec![];
            for _ in 0..rest.count(10)? {
                spots.push((f32::from_le_bytes(rest.array()?), f32::from_le_bytes(rest.array()?), u16::from_le_bytes(rest.array()?)));
            }
            if spots.iter().any(|s| s.2 as usize >= names.len()) {
                return None;
            }
            grids.push(Grid { head, spots });
        }
        let list = Self { head, names, grids };
        (rest.0.is_empty() && list.bytes() == bytes).then_some(list) // whatever is not understood completely is not changed
    }

    fn bytes(&self) -> Vec<u8> {
        let mut bytes = self.head.to_vec();
        let count = |bytes: &mut Vec<u8>, count: usize| bytes.extend((count as u64).to_le_bytes());
        count(&mut bytes, self.names.len());
        for name in &self.names {
            let text: Vec<u16> = name.encode_utf16().collect();
            count(&mut bytes, text.len());
            bytes.extend(text.iter().flat_map(|c| c.to_le_bytes()));
        }
        count(&mut bytes, self.grids.len());
        for grid in &self.grids {
            bytes.extend(grid.head);
            count(&mut bytes, grid.spots.len());
            for (x, y, name) in &grid.spots {
                bytes.extend(x.to_le_bytes().into_iter().chain(y.to_le_bytes()).chain(name.to_le_bytes()));
            }
        }
        bytes
    }

    /// The same list with these names in these places. None if nothing in it tells how its places and ours belong together.
    fn with_places(mut self, places: &HashMap<String, POINT>, screen: SIZE) -> Option<Self> {
        // A .url that has become a .lnk takes over its entry, and the other way round.
        let known: Vec<String> = self.names.clone();
        for name in self.names.iter_mut().filter(|name| !places.contains_key(*name)) {
            let other = if name.contains(".url>") { name.replace(".url>", ".lnk>") } else { name.replace(".lnk>", ".url>") };
            if places.contains_key(&other) && !known.contains(&other) {
                *name = other;
            }
        }
        for name in places.keys() {
            if !self.names.contains(name) && self.names.len() < u16::MAX as usize {
                self.names.push(name.clone());
            }
        }
        let mut any = false;
        for grid in &mut self.grids {
            let seen: Vec<_> = grid.spots.iter().filter_map(|s| Some(((s.0, s.1), *places.get(&self.names[s.2 as usize])?))).collect();
            let columns = scale(&seen.iter().map(|(cell, at)| (cell.0, at.x)).collect::<Vec<_>>());
            let rows = scale(&seen.iter().map(|(cell, at)| (cell.1, at.y)).collect::<Vec<_>>());
            let (Some(columns), Some(rows)) = (columns, rows) else { continue }; // for icons of another size
            // Icons of another size may lie in the same order, so that a scale is found all the same. But cells of that size would be more or
            // fewer than this grid has. Not to the last row: the taskbar may take some.
            let fits = |number: u32, length: i32, step: f32| (length as f32 / step).floor() - number as f32;
            if fits(grid.number(32), screen.cx, columns.0).abs() > 1.0 || !(0.0..3.0).contains(&fits(grid.number(36), screen.cy, rows.0)) {
                continue;
            }
            any = true;
            for (number, name) in self.names.iter().enumerate() {
                let Some(at) = places.get(name) else { continue };
                let cell = ((at.x as f32 - columns.1) / columns.0, (at.y as f32 - rows.1) / rows.0);
                match grid.spots.iter_mut().find(|s| s.2 as usize == number) {
                    Some(spot) => (spot.0, spot.1) = cell,
                    None => grid.spots.push((cell.0, cell.1, number as u16)),
                }
            }
        }
        any.then_some(self)
    }
}

/// Pixels in a cell and where the first one begins, if at least 40 % of these pairs of cell and pixel agree on that:
/// Explorer may have noticed new files before it ended, and has put them anywhere.
fn scale(pairs: &[(f32, i32)]) -> Option<(f32, f32)> {
    let agree = |(step, start): (f32, f32)| pairs.iter().filter(|(cell, at)| (cell * step + start - *at as f32).abs() < 1.0).count();
    let mut best: Option<(usize, (f32, f32))> = None;
    for (n, a) in pairs.iter().enumerate().take(100) {
        for b in &pairs[n + 1..] {
            let step = (b.1 - a.1) as f32 / (b.0 - a.0);
            // Other cells there cannot be, and half of all pairs lie in the same row.
            if (b.0 - a.0).abs() < 0.5 || !(20.0..1000.0).contains(&step) {
                continue;
            }
            let found = (step, a.1 as f32 - a.0 * step);
            let count = agree(found);
            if best.is_none_or(|(most, _)| count > most) {
                best = Some((count, found));
            }
        }
    }
    best.filter(|(count, _)| *count >= 3 && count * 5 >= pairs.len() * 2).map(|(_, found)| found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout;
    use crate::place::Place;

    const SCREEN: SIZE = SIZE { cx: 2560, cy: 1440 };

    fn head(columns: u32, rows: u32) -> [u8; 44] {
        let mut head = [0; 44];
        head[32..36].copy_from_slice(&columns.to_le_bytes());
        head[36..40].copy_from_slice(&rows.to_le_bytes());
        head
    }

    /// Twelve icons in the grid of our large ones, in cells of 80 pixels as Explorer has them, and in one for another size.
    fn list() -> (List, HashMap<String, POINT>) {
        let mut first = [0; 24];
        first[16..].copy_from_slice(&[3, 0, 1, 0, 1, 0, 1, 0]);
        let names: Vec<_> = (0..12).map(|n| format!("Link {n}.{}>  \0", if n % 2 == 0 { "url" } else { "lnk" })).collect();
        let at = |n: usize| POINT { x: 14 + 100 * (n as i32 / 5), y: 2 + 100 * (n as i32 % 5) };
        let spots = (0..12).map(|n| ((at(n).x - 4) as f32 / 80.0, at(n).y as f32 / 80.0, n as u16)).collect();
        // The small ones lie in the same order, 75 pixels apart, and must keep their places.
        let others = (0..12).map(|n| (n as f32 / 5.0).floor()).enumerate().map(|(n, x)| (x, (n % 5) as f32 + 0.02, n as u16)).collect();
        let places = names.iter().enumerate().map(|(n, name)| (name.replace(".url>", ".lnk>"), at(n))).collect();
        (List { head: first, names, grids: vec![Grid { head: head(34, 14), spots: others }, Grid { head: head(32, 18), spots }] }, places)
    }

    fn pixels(list: &List, name: &str) -> (i32, i32) {
        let number = list.names.iter().position(|n| n == name).unwrap();
        let spot = list.grids[1].spots.iter().find(|s| s.2 as usize == number).unwrap();
        ((spot.0 * 80.0 + 4.0).round() as i32, (spot.1 * 80.0).round() as i32)
    }

    #[test]
    fn replaced_files_take_over_their_places() {
        let (list, mut places) = list();
        assert_eq!(List::parse(&list.bytes()).unwrap(), list);
        places.insert("New.lnk>  \0".into(), POINT { x: 414, y: 302 });
        let new = list.clone().with_places(&places, SCREEN).unwrap();
        assert!(places.iter().all(|(name, at)| pixels(&new, name) == (at.x, at.y)));
        assert!(new.names.len() == 13 && new.names.iter().all(|name| !name.contains(".url")));
        assert_eq!(new.grids[0], list.grids[0]); // for another size, but it finds the new names, too
        assert_eq!(List::parse(&new.bytes()).unwrap(), new);
    }

    /// Explorer has seen some new files before it ended: they are in the list already, anywhere.
    #[test]
    fn places_explorer_has_chosen_do_not_count() {
        let (mut list, places) = list();
        for n in (0..10).step_by(2) {
            list.names[n] = list.names[n].replace(".url>", ".lnk>");
            (list.grids[1].spots[n].0, list.grids[1].spots[n].1) = (n as f32, 11.0);
        }
        let new = list.with_places(&places, SCREEN).unwrap();
        assert!(places.iter().all(|(name, at)| pixels(&new, name) == (at.x, at.y)));
    }

    #[test]
    fn what_is_not_understood_is_left_alone() {
        let (list, places) = list();
        let bytes = list.bytes();
        for length in 0..bytes.len() {
            assert!(List::parse(&bytes[..length]).is_none());
        }
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0xFF;
            _ = List::parse(&damaged).and_then(|list| list.with_places(&places, SCREEN)); // whatever comes of it, no panic
        }
        let mut version = bytes.clone();
        version[16] = 4;
        assert!(List::parse(&version).is_none() && List::parse(&[&bytes[..], &[0]].concat()).is_none());
        let strangers = HashMap::from([("a.lnk>  \0".to_owned(), POINT { x: 1, y: 1 })]);
        assert!(list.with_places(&strangers, SCREEN).is_none());
    }

    #[test]
    fn names_are_marked_as_explorer_does() {
        let public = Path::new(r"C:\Users\Public\Desktop");
        let name = |path| name_of(path, public).unwrap();
        assert_eq!(name(r"C:\Users\Public\Desktop\A.lnk"), "A.lnk> |\0");
        assert_eq!(name(r"D:\Desktop\É.url"), "É.url>  \0");
        assert_eq!(name("::{645FF040-5081-101B-9F08-00AA002F954E}"), "::{645FF040-5081-101B-9F08-00AA002F954E}>  \0");
        assert_eq!(name(r"C:\Windows"), "Windows>\\ \0");
        assert!(name_of("", public).is_none());
    }

    /// On the real list and layout: how well the two belong together. Changes nothing.
    #[test]
    #[ignore = "looks at the real desktop"]
    fn the_real_list_is_understood() {
        let place = Place::real().unwrap();
        let bytes = read().unwrap();
        let list = List::parse(&bytes).unwrap();
        let layout = Layout::read(&layout::large_file(&place, screen())).unwrap().unwrap();
        let places: HashMap<_, _> = layout.items.iter().filter_map(|item| Some((name_of(&item.path, &place.public_desktop)?, item.at))).collect();
        let new = list.clone().with_places(&places, screen()).unwrap();
        println!("{} names, now {}; {} of {} places are new names", list.names.len(), new.names.len(), places.keys().filter(|n| !list.names.contains(n)).count(), places.len());
        for (grid, new) in list.grids.iter().zip(&new.grids) {
            let moved = grid.spots.iter().filter(|s| new.spots.iter().any(|n| n.2 == s.2 && ((n.0 - s.0).abs() > 0.02 || (n.1 - s.1).abs() > 0.02))).count();
            println!("grid {}x{}: changed {}, spots {} -> {}, moved {moved}", grid.head[32], grid.head[36], grid != new, grid.spots.len(), new.spots.len());
        }
    }
}
