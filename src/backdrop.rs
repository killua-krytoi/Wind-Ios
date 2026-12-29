//! How bright the wallpaper is under each icon, so that glass can be darker where white signs would vanish (SPEC 13.1).
//!
//! Measured only in the child process of [`crate::bulk`]; the resident reads the file.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use windows::Win32::Foundation::{FILETIME, POINT, RECT};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};
use windows::core::{Owned, Result};

use crate::gfx::Picture;
use crate::place::Place;
use crate::shell::{Desktop, capture, type_of};
use crate::sign::luminance;
use crate::style::{Look, Style};

/// At the corners of an icon: top left, top right, bottom left, bottom right; 0 is black, 8 white.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backdrop(pub [u8; 4]);

impl Backdrop {
    /// The same everywhere, from a brightness of 0..1: for the preview in the settings.
    pub fn even(brightness: f32) -> Self {
        Self([(brightness * 8.0).round_ties_even() as u8; 4])
    }

    /// 0..1.
    pub fn average(self) -> f32 {
        self.0.iter().map(|&c| c as f32).sum::<f32>() / 32.0
    }

    /// Brightness at a point of the tile, 0..1 from the left and from the top.
    pub fn at(self, x: f32, y: f32) -> f32 {
        let c = self.0.map(|c| c as f32);
        ((c[0] * (1.0 - x) + c[1] * x) * (1.0 - y) + (c[2] * (1.0 - x) + c[3] * x) * y) / 8.0
    }
}

/// `2 4 6 8`, as in the notes of tiles and in backdrops.txt.
impl fmt::Display for Backdrop {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a} {b} {c} {d}")
    }
}

impl FromStr for Backdrop {
    type Err = ();

    fn from_str(text: &str) -> std::result::Result<Self, ()> {
        let corners = text.split(' ').map(|c| c.parse().ok().filter(|c| *c <= 8)).collect::<Option<Vec<u8>>>().ok_or(())?;
        corners.try_into().map(Self).map_err(|_| ())
    }
}

/// backdrops.txt (SPEC 3.5): what was measured last, path by path.
#[derive(Default)]
pub struct Backdrops {
    known: Vec<Known>,
}

#[derive(Clone, Debug, PartialEq)]
struct Known {
    path: String,
    corners: Backdrop,
    /// Where the icon was then, if it was measured itself.
    at: Option<(i32, i32)>,
}

/// An icon, the wallpaper at its corners in steps of 0..8 with fractions, and its place.
pub type Measured = (String, [f32; 4], Option<(i32, i32)>);

impl Backdrops {
    /// Empty if there is no such file.
    pub fn load(place: &Place) -> Self {
        let text = std::fs::read_to_string(place.install.join("backdrops.txt")).unwrap_or_default();
        let known = text.lines().filter_map(|line| match line.split('|').collect::<Vec<_>>()[..] {
            [path, corners, ref place @ ..] if place.len() < 2 => {
                let at = place.first().and_then(|at| at.split_once(' ')).and_then(|(x, y)| Some((x.parse().ok()?, y.parse().ok()?)));
                Some(Known { path: path.to_owned(), corners: corners.parse().ok()?, at })
            }
            _ => None,
        });
        Self { known: known.collect() }
    }

    /// For a desktop item, something inside a desktop folder, `type:<ProgID>` or `bin:empty|full`.
    /// None unless the look is Clear: the others are opaque.
    pub fn of(&self, style: &Style, item: &str) -> Option<Backdrop> {
        if style.look != Look::Clear {
            return None;
        }
        if item.starts_with("bin:") {
            return self.find("::{645FF040-5081-101B-9F08-00AA002F954E}"); // the recycle bin
        }
        if let Some(kind) = item.strip_prefix("type:") {
            // One picture for all files of a kind, so it has to suit all their places.
            let places: Vec<_> = self.known.iter().filter(|known| type_of(Path::new(&known.path)) == kind).map(|known| known.corners.0).collect();
            let mean = |corner: usize| places.iter().map(|b| b[corner] as f32).sum::<f32>() / places.len() as f32;
            return (!places.is_empty()).then(|| Backdrop([0, 1, 2, 3].map(|c| mean(c).round_ties_even() as u8)));
        }
        self.find(item).or_else(|| self.find(Path::new(item).parent()?.to_str()?))
    }

    fn find(&self, path: &str) -> Option<Backdrop> {
        self.position(path).map(|i| self.known[i].corners)
    }

    fn position(&self, path: &str) -> Option<usize> {
        let path = path.to_lowercase();
        self.known.iter().position(|known| known.path.to_lowercase() == path)
    }

    /// Takes over new measurements of icons. True if there is anything to write down.
    ///
    /// An icon at another place counts if a corner is off by 1.3 steps or more, one that has not moved only by 2.6: a live wallpaper is a little
    /// different each time, and every change of a tile is seen. With `only_new` none that is known counts at all.
    pub fn update(&mut self, measured: &[Measured], only_new: bool) -> bool {
        let mut changed = false;
        for (path, now, at) in measured {
            let rounded = Backdrop(now.map(|c| c.round_ties_even() as u8));
            let Some(i) = self.position(path) else {
                self.known.push(Known { path: path.clone(), corners: rounded, at: *at });
                changed = true;
                continue;
            };
            if only_new {
                continue;
            }
            let known = &mut self.known[i];
            let limit = if known.at.is_some() && known.at != *at { 1.3 } else { 2.6 };
            if !now.iter().zip(known.corners.0).all(|(now, before)| (now - before as f32).abs() < limit) {
                known.corners = rounded;
                changed = true;
            }
            changed |= known.at != *at;
            known.at = *at;
        }
        changed
    }

    /// Something new is to look like something else until it is measured: it takes over its place, or comes from there.
    pub fn follow(&mut self, new: &Path, former: &Path) -> bool {
        let there = |path: &Path| self.find(&path.to_string_lossy());
        let Some(corners) = there(former).or_else(|| there(former.parent()?)) else { return false };
        let path = new.to_string_lossy().into_owned();
        self.known.retain(|known| known.path.to_lowercase() != path.to_lowercase());
        self.known.push(Known { path, corners, at: None });
        true
    }

    /// The former file stays whole until the new one is: this process may be ended at any moment, and others may be reading.
    pub fn save(&self, place: &Place) -> Result<()> {
        let text: String = self.known.iter().map(|known| match known.at {
            Some((x, y)) => format!("{}|{}|{x} {y}\r\n", known.path, known.corners),
            None => format!("{}|{}\r\n", known.path, known.corners),
        }).collect();
        let (file, new) = (place.install.join("backdrops.txt"), place.install.join("backdrops.new"));
        std::fs::create_dir_all(&place.install)?;
        std::fs::write(&new, text)?;
        Ok(std::fs::rename(new, file)?)
    }
}

/// The wallpaper at the corners of each icon, in steps of 0..8 with fractions, without what the icons themselves cover
/// (SPEC 13.1, steps 3 to 5).
pub fn corners(desktop: &Picture, icons: &[RECT]) -> Vec<[f32; 4]> {
    const CELL: i32 = 6; // pixels
    const REACH: i32 = 10; // cells
    let (columns, rows) = (desktop.width as i32 / CELL, desktop.height as i32 / CELL);
    // Every second pixel both ways is enough.
    let light = |x: i32, y: i32| {
        let nine = (0..CELL).step_by(2).flat_map(|j| (0..CELL).step_by(2).map(move |i| ((y * CELL + j) as usize, (x * CELL + i) as usize)));
        nine.map(|(row, column)| luminance(desktop.pixels[(row * desktop.width + column) * 4..][..3].try_into().unwrap())).sum::<f32>() / 9.0 / 255.0
    };
    let mut cells: Vec<Option<f32>> = (0..rows).flat_map(|y| (0..columns).map(move |x| (x, y))).map(|(x, y)| Some(light(x, y))).collect();
    let at = |x: i32, y: i32| (y * columns + x) as usize;
    for icon in icons {
        for y in (icon.top / CELL).max(0)..=(icon.bottom / CELL).min(rows - 1) {
            for x in (icon.left / CELL).max(0)..=(icon.right / CELL).min(columns - 1) {
                cells[at(x, y)] = None;
            }
        }
    }
    let near = |x: i32, y: i32| {
        let (cx, cy) = (x / CELL, y / CELL);
        let (mut sum, mut weights) = (0.0, 0.0);
        for y in (cy - REACH).max(0)..=(cy + REACH).min(rows - 1) {
            for x in (cx - REACH).max(0)..=(cx + REACH).min(columns - 1) {
                let Some(light) = cells[at(x, y)] else { continue };
                let weight = (-((x - cx).pow(2) + (y - cy).pow(2)) as f32 / 50.0).exp();
                sum += weight * light;
                weights += weight;
            }
        }
        if weights == 0.0 { 0.0 } else { sum / weights * 8.0 }
    };
    icons.iter().map(|r| [near(r.left, r.top), near(r.right, r.top), near(r.left, r.bottom), near(r.right, r.bottom)]).collect()
}

/// Looks at the live desktop and writes down what has changed. Only for the look Clear, and not in the first 20 seconds of
/// Explorer (the process of `GetShellWindow`; this one has only just begun) if anything is known: the wallpaper may not be there yet.
/// A desktop that cannot be read changes nothing.
///
/// `only_new`: something small has happened, which is no reason to look at all the others.
///
/// For the child process only: takes a picture of the whole desktop.
pub fn measure(place: &Place, style: &Style, only_new: bool) -> Result<()> {
    if style.look != Look::Clear {
        return Ok(());
    }
    let mut backdrops = Backdrops::load(place);
    if !backdrops.known.is_empty() && explorer_age().unwrap_or(0.0) < 20.0 {
        return Ok(());
    }
    let Ok(measured) = look() else { return Ok(()) };
    if backdrops.update(&measured, only_new) { backdrops.save(place) } else { Ok(()) }
}

/// Every desktop item with a path, and the wallpaper at its corners.
fn look() -> Result<Vec<Measured>> {
    let desktop = Desktop::open()?;
    let (layout, origin) = (desktop.layout()?, desktop.origin()?);
    let rect = |at: POINT| {
        let (left, top) = (at.x + origin.x, at.y + origin.y);
        RECT { left, top, right: left + layout.icon_size, bottom: top + layout.icon_size }
    };
    let icons: Vec<RECT> = layout.items.iter().map(|item| rect(item.at)).collect();
    let measured = corners(&capture(None)?, &icons);
    Ok(layout.items.into_iter().zip(measured).filter(|(item, _)| !item.path.is_empty()).map(|(item, now)| (item.path, now, Some((item.at.x, item.at.y)))).collect())
}

/// For how many seconds Explorer has been running.
fn explorer_age() -> Result<f64> {
    let seconds = |time: FILETIME| ((time.dwHighDateTime as u64) << 32 | time.dwLowDateTime as u64) as f64 / 1e7;
    let (mut id, mut began) = (0, FILETIME::default());
    let [mut ended, mut kernel, mut user] = [FILETIME::default(); 3];
    unsafe {
        GetWindowThreadProcessId(GetShellWindow(), Some(&mut id));
        let process = Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id)?);
        GetProcessTimes(*process, &mut began, &mut ended, &mut kernel, &mut user)?;
        Ok(seconds(GetSystemTimeAsFileTime()) - seconds(began))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_numbers() {
        assert_eq!("8 8 6 7".parse(), Ok(Backdrop([8, 8, 6, 7])));
        assert_eq!(Backdrop([1, 0, 2, 8]).to_string(), "1 0 2 8");
        for wrong in ["", "1 2 3", "1 2 3 9", "1 2 3 4 5", "a b c d"] {
            assert!(wrong.parse::<Backdrop>().is_err());
        }
        assert_eq!((Backdrop([0, 8, 0, 8]).at(0.25, 0.7), Backdrop([2, 4, 6, 8]).average()), (0.25, 0.625));
    }
    fn clear() -> Style {
        Style { look: Look::Clear, ..Style::default() }
    }

    fn known(items: &[(&str, [u8; 4])]) -> Backdrops {
        Backdrops { known: items.iter().map(|(path, corners)| Known { path: path.to_string(), corners: Backdrop(*corners), at: None }).collect() }
    }

    #[test]
    fn every_kind_of_item_finds_its_place() {
        let backdrops = known(&[
            (r"C:\Desk\Folder", [1, 2, 3, 4]),
            ("::{645FF040-5081-101B-9F08-00AA002F954E}", [0, 0, 1, 0]),
            (r"C:\Desk\a.txt", [0, 1, 2, 8]),
            (r"C:\Desk\b.TXT", [1, 2, 2, 8]),
            (r"C:\Desk\c.exe", [8, 8, 8, 8]),
        ]);
        let of = |item: &str| backdrops.of(&clear(), item).map(|b| b.0);
        assert_eq!(of(r"c:\desk\FOLDER"), Some([1, 2, 3, 4]));
        assert_eq!(of(r"C:\Desk\folder\x.lnk"), Some([1, 2, 3, 4]));
        assert_eq!((of("bin:empty"), of("bin:full")), (Some([0, 0, 1, 0]), Some([0, 0, 1, 0])));
        let kind = type_of(Path::new("a.txt"));
        assert!(!kind.is_empty());
        assert_eq!(of(&format!("type:{kind}")), Some([0, 2, 2, 8])); // halves go to the even step
        for unknown in [r"C:\Desk\new.lnk", r"C:\Desk\Folder\x\y.lnk", "type:none", ""] {
            assert_eq!(of(unknown), None, "{unknown}");
        }
        for look in [Look::Light, Look::Dark, Look::Tinted] {
            assert_eq!(backdrops.of(&Style { look, ..Style::default() }, r"C:\Desk\Folder"), None);
        }
        assert_eq!(Backdrops::default().of(&clear(), "bin:empty"), None);
    }

    #[test]
    fn small_changes_do_not_count() {
        let mut backdrops = known(&[("a", [2, 4, 6, 8])]);
        let of = |backdrops: &Backdrops, path| backdrops.find(path).map(|b| b.0);
        let (here, there) = (Some((14, 2)), Some((114, 2)));
        // Its place is written down, but the live wallpaper is only as it always is.
        assert!(backdrops.update(&[("a".into(), [4.5, 2.0, 6.0, 6.0], here)], false) && of(&backdrops, "a") == Some([2, 4, 6, 8]));
        assert!(!backdrops.update(&[("A".into(), [4.5, 2.0, 6.0, 6.0], here)], false));
        assert!(backdrops.update(&[("a".into(), [4.7, 4.0, 6.0, 8.0], here)], false) && of(&backdrops, "a") == Some([5, 4, 6, 8]));
        // At another place less is enough, but not anything.
        assert!(backdrops.update(&[("a".into(), [6.2, 4.0, 6.0, 8.0], there)], false) && of(&backdrops, "a") == Some([5, 4, 6, 8]));
        assert!(backdrops.update(&[("a".into(), [6.4, 4.0, 6.0, 8.0], here)], false) && of(&backdrops, "a") == Some([6, 4, 6, 8]));
        // What is new counts in any case, and nothing else if only that was asked for.
        assert!(backdrops.update(&[("a".into(), [0.0; 4], there), ("b".into(), [0.5, 1.5, 0.0, 8.0], here)], true));
        assert_eq!((of(&backdrops, "a"), of(&backdrops, "b")), (Some([6, 4, 6, 8]), Some([0, 2, 0, 8])));
        assert!(!backdrops.update(&[], false));
        // Something takes the place of another, or comes out of a folder.
        assert!(backdrops.follow(Path::new("B"), Path::new("a")) && of(&backdrops, "b") == Some([6, 4, 6, 8]));
        assert!(backdrops.follow(Path::new("c"), Path::new(r"a\x")) && of(&backdrops, "c") == Some([6, 4, 6, 8]) && !backdrops.follow(Path::new("d"), Path::new("none")));
    }

    #[test]
    fn the_file_is_as_before() {
        let folder = crate::place::TestFolder::new();
        let place = Place { install: folder.join("new"), ..folder.place() };
        assert!(Backdrops::load(&place).known.is_empty());
        let mut backdrops = known(&[(r"C:\Desk\a.lnk", [1, 1, 0, 2]), ("::{645FF040-5081-101B-9F08-00AA002F954E}", [0, 0, 1, 0])]);
        backdrops.known[1].at = Some((-14, 102));
        for _ in 0..2 {
            backdrops.save(&place).unwrap(); // also over a file that is there
        }
        let file = place.install.join("backdrops.txt");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "C:\\Desk\\a.lnk|1 1 0 2\r\n::{645FF040-5081-101B-9F08-00AA002F954E}|0 0 1 0|-14 102\r\n");
        assert_eq!(std::fs::read_dir(&place.install).unwrap().count(), 1);
        assert_eq!(Backdrops::load(&place).known, backdrops.known);
        std::fs::write(&file, "x|1 2 3\ny\na|b|1 1 1 1\na|1 1 1 1|2 3|4\nz|1 2 3 4").unwrap();
        assert_eq!(Backdrops::load(&place).known, known(&[("z", [1, 2, 3, 4])]).known);
        measure(&place, &Style::default(), false).unwrap(); // the other looks need no measuring
    }

    /// The numbers were worked out by another program, written after the text of the SPEC.
    #[test]
    fn wallpaper_is_seen_between_the_icons() {
        let (width, height) = (600, 300);
        let icon = |left: i32, top: i32| RECT { left, top, right: left + 72, bottom: top + 72 };
        let icons = [icon(100, 100), icon(-20, 250), icon(560, 10), icon(2000, 2000)];
        // Brighter to the right; the icons are white.
        let desktop = |ground: &dyn Fn(usize) -> u8| {
            let mut picture = Picture::new(width, height);
            for (i, pixel) in picture.pixels.chunks_exact_mut(4).enumerate() {
                let (x, y) = (i % width, i / width);
                let covered = icons.iter().any(|r| (r.left..r.right).contains(&(x as i32)) && (r.top..r.bottom).contains(&(y as i32)));
                pixel.fill(if covered { 255 } else { ground(x) });
            }
            picture
        };
        let close = |found: Vec<[f32; 4]>, expected: [[f32; 4]; 4]| {
            assert!(found.as_flattened().iter().zip(expected.as_flattened()).all(|(a, b)| (a - b).abs() < 0.002), "{found:?}");
        };
        // Nothing but icons around one corner of the second, and nothing at all around the last.
        close(corners(&desktop(&|_| 51), &icons), [[1.6; 4], [1.6, 1.6, 0.0, 1.6], [1.6; 4], [0.0; 4]]);
        close(corners(&desktop(&|x| (x * 255 / width) as u8), &icons), [
            [1.18, 2.364, 1.18, 2.364],
            [0.196, 0.776, 0.0, 0.97],
            [7.192, 7.82, 7.297, 7.82],
            [0.0, 0.0, 0.0, 0.0],
        ]);
        assert!(corners(&Picture::new(1, 1), &icons) == [[0.0; 4]; 4]);
    }

    #[test]
    #[ignore = "looks at the running Explorer"]
    fn explorer_has_an_age() {
        let age = explorer_age().unwrap();
        assert!(age > 0.0 && age < 1e8, "{age}");
    }

    #[test]
    #[ignore = "takes a picture of the desktop"]
    fn the_live_desktop_is_measured() {
        let _com = crate::shell::Com::start().unwrap();
        let folder = crate::place::TestFolder::new();
        let place = folder.place();
        measure(&place, &clear(), false).unwrap();
        let first = Backdrops::load(&place).known;
        assert!(!first.is_empty());
        measure(&place, &clear(), false).unwrap();
        assert_eq!(first.len(), Backdrops::load(&place).known.len());
    }
}
