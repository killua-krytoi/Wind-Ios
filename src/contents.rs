//! What is in a panel and where: numbers only, no window (SPEC 15.2 to 15.4).

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::Shell::SIIGBF_RESIZETOFIT;
use windows::core::Result;

use crate::backdrop::Backdrops;
use crate::desk::Known;
use crate::folder;
use crate::gfx::{Gfx, Picture, Rect};
use crate::grid::Grid;
use crate::place::Place;
use crate::shell;
use crate::style::Style;
use crate::tiles;

/// Around the glass, for its shadow and the overshoot of the spring. Lengths here are in units of 1/96 inch unless they say pixels.
pub const SPACE: f32 = 24.0;
/// Between the glass and the edge of its cells in the grid.
pub const GAP: f32 = 3.0;
pub const RADIUS: f32 = 32.0;
/// Between a panel that is not in the grid and the edge of the working area.
const SPARE: f32 = 8.0;

/// One icon of a panel.
#[derive(Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    /// None if Windows has no picture for it.
    pub picture: Option<Picture>,
    /// One of our folders: it opens as a panel, so nothing grows out of its icon.
    pub ours: bool,
}

/// What a folder shows. Made by [`load`] on a worker thread, handed over as a whole.
#[derive(Clone)]
pub struct Contents {
    pub folder: PathBuf,
    /// None if its name is hidden.
    pub title: Option<String>,
    pub entries: Vec<Entry>,
    pub large_icons: bool,
    /// An empty one asks for drops with other words.
    pub widget: bool,
    /// Of the glass, see [`Style::density`].
    pub density: f64,
    /// Everything the picture depends on (SPEC 15.9): a widget with the same signature is left alone.
    pub signature: String,
}

impl Contents {
    /// The name of the folder, shown or not.
    pub fn name(&self) -> String {
        self.folder.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }
}

/// Reads the folder and loads the pictures, in the size they are drawn in. Slow: only with `ui::work`.
pub fn load(place: &Place, gfx: &Gfx, folder: &Path, widget: bool, grid: Option<Grid>, scale: f32) -> Result<Contents> {
    let large_icons = place.large_icons_are_on();
    let style = Style::load(place);
    let items = folder::items(folder)?;
    // Before the pictures: what changes while they are being loaded makes it outdated.
    let signature = sign(place, folder, grid, &style, &items);
    let pixels = icon_size(large_icons, grid, scale);
    let picture = |path: &Path| {
        let tile = tiles::image(place, gfx, path, pixels as usize);
        // What has just come may still be in use for a moment, and nobody looks a second time.
        tile.or_else(|| (0..3).find_map(|tries| {
            std::thread::sleep(std::time::Duration::from_millis(tries * 60));
            Some(shell::image(path, pixels, SIIGBF_RESIZETOFIT).ok()?.premultiplied())
        }))
    };
    let entries = items.iter().map(|path| Entry { path: path.clone(), name: folder::name_of(path), picture: picture(path), ours: folder::is_ours(path) }).collect();
    let mut contents = Contents { folder: folder.into(), title: None, entries, large_icons, widget, density: style.density, signature };
    contents.title = folder::shows_name(place, folder).then(|| contents.name());
    Ok(contents)
}

/// The signature alone, without loading pictures.
pub fn signature(place: &Place, folder: &Path, grid: Option<Grid>) -> Result<String> {
    Ok(sign(place, folder, grid, &Style::load(place), &folder::items(folder)?))
}

fn sign(place: &Place, folder: &Path, grid: Option<Grid>, style: &Style, items: &[PathBuf]) -> String {
    let backdrop = Backdrops::load(place).of(style, &folder.to_string_lossy());
    let changed = |path: &PathBuf| std::fs::symlink_metadata(path).and_then(|m| m.modified()).ok();
    let items: Vec<_> = items.iter().map(|path| (path, changed(path))).collect();
    let (large, tiles, named) = (place.large_icons_are_on(), place.icons_are_on(), folder::shows_name(place, folder));
    format!("{large}|{grid:?}|{tiles}{}|{}|{named}|{backdrop:?}|{items:?}", style.of_tiles(), style.of_glass())
}

/// In pixels. In the grid they are as large as the icons beside them, at any scale.
fn icon_size(large_icons: bool, grid: Option<Grid>, scale: f32) -> i32 {
    grid.map_or(((if large_icons { 72.0 } else { 48.0 }) * scale) as i32, |g| g.size)
}

fn columns(count: usize) -> usize {
    ((count as f32).sqrt().ceil() as usize).clamp(3, 5)
}

/// How wide the text of an empty folder may be, in pixels. The cells of the grid do not grow with the scale, texts do.
pub fn empty_width(count: usize, grid: Option<Grid>, scale: f32) -> f32 {
    let room = grid.map_or(f32::MAX, |g| columns(count) as f32 * g.step.x as f32 - 4.0 * GAP * scale);
    (264.0 * scale).min(room)
}

/// Sizes and places inside the window, in pixels, counted from its corner.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub width: i32,
    pub height: i32,
    pub glass: Rect,
    pub title: Rect,
    /// Text of an empty folder.
    pub empty: Rect,
    /// The part of the grid that is seen; the rest is scrolled. Its lower edge is that of the contents, also if there are no cells.
    pub shown: Rect,
    /// One for each entry, not scrolled.
    pub cells: Vec<Rect>,
    /// Inside a cell.
    pub icon: Rect,
    pub label: Option<Rect>,
    pub columns: usize,
}

impl Plan {
    /// The two heights are what DirectWrite measured, in pixels. The window keeps room for the title even if it is hidden.
    pub fn new(contents: &Contents, grid: Option<Grid>, title_height: f32, empty_height: f32, scale: f32) -> Self {
        let px = |units: f32| (units * scale).round();
        let count = contents.entries.len();
        let columns = columns(count);
        let rows = count.div_ceil(columns);
        let (cell_w, cell_h) = grid.map_or((px(88.0), px(96.0)), |g| (g.step.x as f32, g.step.y as f32));
        // In the grid the items lie exactly as the icons beside the widget do, so the glass covers whole cells.
        let (left, top, above) = if grid.is_some() { (px(SPACE - GAP), px(SPACE - GAP), 12.0) } else { (px(40.0), px(38.0), 0.0) };
        let most_rows = if grid.is_some() { 5.0 * cell_h } else { px(424.0) }; // four rows and the top of the fifth, which shows there is more
        let title_block = px(above) + title_height.ceil() + px(10.0);
        let body = if count == 0 { px(20.0) + empty_height.ceil() + px(30.0) } else { (rows as f32 * cell_h).min(most_rows) };
        let least = if grid.is_some() { cell_h } else { 0.0 };

        let width = 2.0 * left + columns as f32 * cell_w;
        let height = |title: f32| 2.0 * top + (title + body).max(least);
        let title = if contents.title.is_some() { title_block } else { 0.0 };
        let start = top + title;
        let icon = icon_size(contents.large_icons, grid, scale) as f32;
        let icon = Rect::new(((cell_w - icon) / 2.0).floor(), if grid.is_some() { ((cell_h - icon) / 2.0).floor() } else { px(8.0) }, icon, icon);
        let space = SPACE * scale;
        let empty = empty_width(count, grid, scale);
        let title_width = empty - 4.0 * scale;
        Self {
            width: width as i32,
            height: height(title_block) as i32,
            glass: Rect::new(space, space, width - 2.0 * space, height(title) - 2.0 * space),
            title: Rect::new((width - title_width) / 2.0, top + px(above), title_width, title_height),
            empty: Rect::new((width - empty) / 2.0, start + px(20.0), empty, empty_height),
            shown: Rect::new(left, start, columns as f32 * cell_w, height(title) - top - start),
            cells: (0..count).map(|i| Rect::new(left + (i % columns) as f32 * cell_w, start + (i / columns) as f32 * cell_h, cell_w, cell_h)).collect(),
            icon,
            label: (!contents.large_icons).then(|| Rect::new(4.0 * scale, icon.y + icon.h + 4.0 * scale, cell_w - 8.0 * scale, 32.0 * scale)),
            columns,
        }
    }

    /// The entry at a point of the window.
    pub fn hit(&self, point: POINT, scrolled: f32) -> Option<usize> {
        let (x, y) = (point.x as f32, point.y as f32);
        let holds = |r: &Rect, y: f32| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y);
        if holds(&self.shown, y) { self.cells.iter().position(|c| holds(c, y + scrolled)) } else { None }
    }

    /// The number of the cell nearest to a point of the window, whether there is an entry in it or not.
    pub fn nearest(&self, point: POINT, scrolled: f32) -> usize {
        let Some(cell) = self.cells.first() else { return 0 };
        let (x, y) = (point.x as f32 - self.shown.x, (point.y as f32).min(self.shown.y + self.shown.h - 1.0) + scrolled - self.shown.y);
        let column = ((x / cell.w).max(0.0) as usize).min(self.columns - 1);
        (y / cell.h).max(0.0) as usize * self.columns + column
    }

    /// The entry whose picture or name is there. The rest of a cell belongs to the widget, which is seized by it.
    pub fn hit_closely(&self, point: POINT, scrolled: f32) -> Option<usize> {
        let entry = self.hit(point, scrolled)?;
        let cell = self.cells[entry];
        let (x, y) = (point.x as f32 - cell.x, point.y as f32 + scrolled - cell.y);
        let holds = |r: Rect| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y);
        (holds(self.icon) || self.label.is_some_and(holds)).then_some(entry)
    }

    /// How far the grid can be scrolled.
    pub fn most_scrolled(&self) -> f32 {
        self.cells.last().map_or(0.0, |c| (c.y + c.h - self.shown.y - self.shown.h).max(0.0))
    }

    /// The same in a larger window: `at` is where its corner is on the screen, `window` where that one lies.
    pub fn within(&self, at: POINT, window: RECT) -> Self {
        let by = |r: Rect| r.offset((at.x - window.left) as f32, (at.y - window.top) as f32);
        Self {
            width: window.right - window.left,
            height: window.bottom - window.top,
            glass: by(self.glass),
            title: by(self.title),
            empty: by(self.empty),
            shown: by(self.shown),
            cells: self.cells.iter().copied().map(by).collect(),
            ..self.clone()
        }
    }

    /// The glass of a window at a place of the screen.
    pub fn glass_at(&self, at: POINT) -> RECT {
        on_screen(self.glass, at)
    }
}

/// From the window to the screen, for a window with its corner at `at`.
pub fn on_screen(r: Rect, at: POINT) -> RECT {
    let (left, top) = (at.x + r.x as i32, at.y + r.y as i32);
    RECT { left, top, right: left + r.w as i32, bottom: top + r.h as i32 }
}

/// The glass inside the working area with 8 units to spare; if it is too large, its left and upper edges count. For every panel
/// that is not in the grid (SPEC 15.4). Takes and gives the corner of the window.
pub fn keep_inside(plan: &Plan, at: POINT, work: RECT, scale: f32) -> POINT {
    let spare = (SPARE * scale).round() as i32;
    let glass = plan.glass_at(at);
    let keep = |from: i32, to: i32, least: i32, most: i32| from.min(most - spare - (to - from)).max(least + spare) - from;
    POINT { x: at.x + keep(glass.left, glass.right, work.left, work.right), y: at.y + keep(glass.top, glass.bottom, work.top, work.bottom) }
}

/// Where an opened folder goes: over its icon, then [`keep_inside`]. Gives the corner of the window.
pub fn over_icon(plan: &Plan, icon: RECT, work: RECT, scale: f32) -> POINT {
    let (x, y) = plan.glass.center();
    let at = POINT { x: (icon.left + icon.right) / 2 - x as i32, y: (icon.top + icon.bottom) / 2 - y as i32 };
    keep_inside(plan, at, work, scale)
}

/// `SnapToCells`: the nearest place on the grid without icons and other widgets. Gives the corner of the window and the cells
/// under the glass; None if there is no room. `virtual_corner` is that of the virtual screen, `work` the working areas of all monitors.
/// The plan has to be made for this grid.
pub fn snap(plan: &Plan, at: POINT, known: &Known, covered: &[POINT], virtual_corner: POINT, work: &[RECT]) -> Option<(POINT, Vec<POINT>)> {
    let grid = known.grid;
    let step = POINT { x: grid.step.x.max(1), y: grid.step.y.max(1) };
    // What leads from a place in the layout to the corner of its cell on the screen.
    let origin = POINT { x: known.origin.x + virtual_corner.x - (step.x - grid.size) / 2, y: known.origin.y + virtual_corner.y - (step.y - grid.size) / 2 };
    let columns = (plan.glass.w / step.x as f32).ceil() as i32;
    let rows = (plan.glass.h / step.y as f32).ceil() as i32;
    // The lower edge counts: with a title on top the glass ends within a cell.
    let (left, bottom) = (plan.shown.x as i32, (plan.shown.y + plan.shown.h) as i32);
    let near = POINT { x: at.x + left - origin.x, y: at.y + bottom - rows * step.y - origin.y };
    grid.cells(near).into_iter().find_map(|cell| {
        let cells: Vec<_> = (0..columns).flat_map(|c| (0..rows).map(move |r| POINT { x: cell.x + c * step.x, y: cell.y + r * step.y })).collect();
        if cells.iter().any(|c| covered.contains(c) || known.icons.iter().any(|i| i.at == *c)) {
            return None;
        }
        let at = POINT { x: cell.x + origin.x - left, y: cell.y + origin.y + rows * step.y - bottom };
        let glass = plan.glass_at(at);
        let inside = |w: &RECT| w.left <= glass.left && w.top <= glass.top && glass.right <= w.right && glass.bottom <= w.bottom;
        work.iter().any(inside).then_some((at, cells))
    })
}

/// Contents without files behind them.
#[cfg(test)]
pub(crate) fn made_up(count: usize, title: bool, large_icons: bool) -> Contents {
    let entry = |i| Entry { path: format!("{i}.txt").into(), name: format!("{i}"), picture: None, ours: false };
    Contents { folder: "Folder".into(), title: title.then(|| "Folder".into()), entries: (0..count).map(entry).collect(), large_icons, widget: false, density: 0.5, signature: String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::Spot;
    use crate::place::TestFolder;
    use crate::shell::Com;
    use windows::Win32::Foundation::SIZE;

    const GRID: Grid = Grid { size: 72, step: POINT { x: 100, y: 100 }, screen: SIZE { cx: 2560, cy: 1440 } };

    /// 22.6 and 34.6 is what the title and two lines of the empty folder measure.
    fn plan(count: usize, title: bool, grid: Option<Grid>, scale: f32) -> Plan {
        Plan::new(&made_up(count, title, grid.is_some()), grid, 22.6 * scale, 34.6 * scale, scale)
    }

    /// Taken from the C# program: window and height of the glass with the title shown and hidden, height of the scrolling part.
    #[test]
    fn sizes_are_those_of_the_former_version() {
        let sizes = [
            (None, 0, 344, 194, 146, 113), (None, 1, 344, 205, 157, 124), (None, 9, 344, 397, 349, 316), (None, 10, 432, 397, 349, 316), (None, 30, 520, 533, 485, 452),
            (Some(GRID), 0, 342, 172, 124, 94), (Some(GRID), 1, 342, 187, 139, 94), (Some(GRID), 9, 342, 387, 339, 294), (Some(GRID), 10, 442, 387, 339, 294), (Some(GRID), 30, 542, 587, 539, 494),
        ];
        for (grid, count, width, height, with, without) in sizes {
            for (title, glass) in [(true, with), (false, without)] {
                let p = plan(count, title, grid, 1.0);
                assert_eq!((p.width, p.height, p.glass), (width, height, Rect::new(24.0, 24.0, width as f32 - 48.0, glass as f32)), "{count} {title} {grid:?}");
            }
        }
        let p = plan(30, true, None, 1.0);
        assert_eq!((p.columns, p.cells.len(), p.shown.h, p.most_scrolled()), (5, 30, 424.0, 6.0 * 96.0 - 424.0));
        assert_eq!((p.icon, p.label), (Rect::new(20.0, 8.0, 48.0, 48.0), Some(Rect::new(4.0, 60.0, 80.0, 32.0))));
        let p = plan(30, false, Some(GRID), 1.0);
        assert_eq!((p.icon, p.label, p.most_scrolled()), (Rect::new(14.0, 14.0, 72.0, 72.0), None, 100.0));
    }

    #[test]
    fn everything_lies_on_whole_pixels_inside_the_glass() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for count in [0, 1, 9, 10, 30] {
                for (grid, title) in [(None, true), (None, false), (Some(GRID), true), (Some(GRID), false)] {
                    let p = plan(count, title, grid, scale);
                    let inside = |r: Rect| r.x >= p.glass.x && r.y >= p.glass.y && r.x + r.w <= p.glass.x + p.glass.w && r.y + r.h <= p.glass.y + p.glass.h;
                    let near = |r: Rect| if grid.is_some() { r.inflate(-GAP * scale - 1.0) } else { r }; // cells reach beyond the glass
                    assert!(inside(near(p.shown)) && (!title || inside(p.title)) && (count > 0 || inside(p.empty)), "{scale} {count} {p:?}");
                    assert!(p.cells.iter().chain([&p.icon, &p.shown]).all(|r| [r.x, r.y, r.w, r.h].iter().all(|v| v.fract() == 0.0)));
                    assert!(p.cells.windows(2).all(|c| c[0].x < c[1].x || c[0].y < c[1].y) && p.columns >= 3);
                    assert_eq!(p.cells.len(), count);
                }
            }
        }
    }

    #[test]
    fn a_point_hits_what_is_seen_there() {
        let p = plan(30, true, None, 1.0);
        let at = |x, y, scrolled| p.hit(POINT { x, y }, scrolled);
        // Closely: the picture and the name, not the room between them and the edge of the cell, scrolled or not.
        let (cell, icon, label) = (p.cells[8], p.icon, p.label.unwrap());
        let closely = |x: f32, y: f32, scrolled| p.hit_closely(POINT { x: (cell.x + x) as i32, y: (cell.y + y - scrolled) as i32 }, scrolled);
        for scrolled in [0.0, 20.0] {
            assert_eq!([closely(icon.x + 1.0, icon.y + 1.0, scrolled), closely(label.x + 5.0, label.y + 5.0, scrolled)], [Some(8); 2]); // in the second row
            assert_eq!([closely(icon.x - 2.0, icon.y + 5.0, scrolled), closely(icon.x + icon.w + 1.0, icon.y + 5.0, scrolled)], [None; 2]);
        }
        let (left, top) = (p.shown.x as i32, p.shown.y as i32);
        assert_eq!([at(left, top, 0.0), at(left + 88, top, 0.0), at(left, top + 96, 0.0), at(left - 1, top, 0.0), at(left, top - 1, 0.0)], [Some(0), Some(1), Some(5), None, None]);
        assert_eq!([at(left, top, 96.0), at(left, top + 95, 1.0), at(left, top + 423, 152.0)], [Some(5), Some(5), Some(25)]);
        assert_eq!(at(left, top + 424, 0.0), None); // hidden below the edge
        assert_eq!(plan(4, true, None, 1.0).hit(POINT { x: left + 88, y: top + 96 }, 0.0), None); // an empty cell
    }

    #[test]
    fn an_opened_folder_stays_on_its_monitor() {
        let p = plan(9, true, None, 1.0);
        let work = RECT { left: -1920, top: 0, right: 0, bottom: 1040 };
        let icon = |x, y| RECT { left: x, top: y, right: x + 48, bottom: y + 48 };
        let glass = |x, y| p.glass_at(over_icon(&p, icon(x, y), work, 1.0));
        assert_eq!(glass(-1000, 500), RECT { left: -1124, top: 350, right: -828, bottom: 699 });
        assert_eq!(glass(-1910, 10), RECT { left: -1912, top: 8, right: -1616, bottom: 357 });
        assert_eq!(glass(-50, 1000), RECT { left: -304, top: 683, right: -8, bottom: 1032 });
        let low = RECT { bottom: 200, ..work };
        assert_eq!(p.glass_at(over_icon(&p, icon(-1000, 100), low, 1.0)).top, 8);
    }

    /// Checks 30 and 31 with the data of check 29, and what the grid does at the other scales.
    #[test]
    fn a_widget_takes_whole_free_cells() {
        let column = (1..=10).map(|i| POINT { x: 314, y: 302 + 100 * i }).chain([POINT { x: 14, y: 1202 }]);
        let known = Known { grid: GRID, icons: column.map(|at| Spot { path: format!("{at:?}"), at }).collect(), origin: POINT { x: 0, y: 5 } };
        let work = [RECT { left: 0, top: 0, right: 2560, bottom: 1392 }];
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for (count, title, corner) in [(2, false, 0), (2, true, 0), (9, true, 0), (0, true, 0), (2, false, -2560)] {
                let p = plan(count, title, Some(GRID), scale);
                let corner = POINT { x: corner, y: 0 };
                let work = work.map(|w| RECT { left: w.left + corner.x, right: w.right + corner.x, ..w });
                let (at, cells) = snap(&p, POINT { x: 250 + corner.x, y: 640 }, &known, &[], corner, &work).unwrap();
                assert!(cells.len() >= if title && scale > 1.0 && count == 0 { 3 } else { 3.max(count) } && !cells.iter().any(|c| known.icons.iter().any(|i| i.at == *c)), "{cells:?}");
                let origin = POINT { x: known.origin.x + corner.x, y: known.origin.y };
                for (i, cell) in p.cells.iter().enumerate() {
                    let icon = POINT { x: at.x + (cell.x + p.icon.x) as i32 - origin.x, y: at.y + (cell.y + p.icon.y) as i32 - origin.y };
                    assert!(cells.contains(&icon), "icon {i} at {icon:?} is not in {cells:?}");
                }
                let glass = p.glass_at(at);
                assert!(glass.left >= work[0].left && glass.right <= work[0].right && glass.bottom <= work[0].bottom);
            }
        }
        let p = plan(2, false, Some(GRID), 1.0);
        let find = |covered: &[POINT], work: &[RECT]| snap(&p, POINT { x: 250, y: 640 }, &known, covered, POINT::default(), work);
        let (_, first) = find(&[], &work).unwrap();
        let (_, second) = find(&first, &work).unwrap(); // another widget lies there
        assert!(!second.iter().any(|c| first.contains(c)));
        assert!(find(&GRID.cells(POINT::default()), &work).is_none() && find(&[], &[RECT { left: 0, top: 0, right: 200, bottom: 200 }]).is_none());
        assert!(find(&[], &[]).is_none());
    }

    #[test]
    fn a_folder_is_loaded_and_its_signature_tells_what_changes_it() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let test = TestFolder::new();
        let place = test.place();
        let folder = place.desktop.join("Games");
        std::fs::create_dir(&folder).unwrap();
        std::fs::copy(r"C:\Windows\regedit.exe", folder.join("regedit.exe")).unwrap();
        std::fs::write(folder.join("b.txt"), "x").unwrap();
        let read = |grid| load(&place, &gfx, &folder, false, grid, 1.5).unwrap();
        let contents = read(None);
        assert_eq!((contents.title.as_deref(), contents.name().as_str(), contents.large_icons), (Some("Games"), "Games", false));
        assert_eq!(contents.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["b.txt", "regedit.exe"]);
        assert!(contents.entries.iter().all(|e| !e.ours && e.picture.as_ref().is_some_and(|p| p.width == 72)));

        let now = |grid| signature(&place, &folder, grid).unwrap();
        let first = now(None);
        assert!(first == contents.signature && first == now(None) && first != now(Some(GRID)));
        // Another screen with the same cells: a widget made for the former one would no longer find its place in them.
        assert!(now(Some(GRID)) != now(Some(Grid { screen: SIZE { cx: 1920, cy: 1080 }, ..GRID })));
        std::fs::write(folder.join("c.txt"), "x").unwrap();
        let second = now(None);
        std::fs::write(place.former_layout(), "48 75 100").unwrap();
        let third = now(None);
        folder::set_shows_name(&folder, true).unwrap();
        assert!(first != second && second != third && third != now(None));
        assert_eq!(read(Some(GRID)).entries[1].picture.as_ref().map(|p| p.width), Some(72));
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(load(&place, &gfx, &folder, false, None, 1.0).is_err());
    }
}
