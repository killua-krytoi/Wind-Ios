//! The grid of large icons: only numbers, no Explorer (SPEC 14.2, 14.3, 14.5).

use std::collections::{BTreeSet, HashMap, HashSet};

use windows::Win32::Foundation::{POINT, SIZE};

use crate::shell::{Item, Layout};

/// The first row begins this far below the edge.
const TOP: i32 = 2;

/// Cells of `step`, icons of `size` in them, on a virtual screen. All in pixels, counted from its corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub size: i32,
    pub step: POINT,
    pub screen: SIZE,
}

/// Where something lies on the desktop.
#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    /// See [`crate::shell::Item::path`]; ones without a path take no part.
    pub path: String,
    pub at: POINT,
}

impl Grid {
    /// Never 0, whatever Explorer or a damaged file says, as we divide by it, nor less than the smallest icon: that would make millions of cells.
    fn step(&self) -> POINT {
        POINT { x: self.step.x.max(16), y: self.step.y.max(16) }
    }

    fn left(&self) -> i32 {
        (self.step().x - self.size) / 2
    }

    /// `Cells`: all places for an icon, the nearest first.
    pub fn cells(&self, near: POINT) -> Vec<POINT> {
        let (left, step) = (self.left(), self.step());
        let columns = ((self.screen.cx - left - self.size) / step.x + 1).max(1);
        let rows = ((self.screen.cy - TOP - self.size) / step.y + 1).max(1);
        let mut cells: Vec<_> = (0..columns).flat_map(|c| (0..rows).map(move |r| POINT { x: left + c * step.x, y: TOP + r * step.y })).collect();
        cells.sort_by_key(|c| c.x.abs_diff(near.x) as u64 + c.y.abs_diff(near.y) as u64);
        cells
    }

    /// The nearest that is not taken; the place itself if all are.
    pub fn free(&self, near: POINT, taken: &[POINT]) -> POINT {
        self.cells(near).into_iter().find(|c| !taken.contains(c)).unwrap_or(near)
    }

    /// Whether a place is in line with the cells. It may lie outside of the screen: whoever has put it there may keep it there.
    pub fn holds(&self, at: POINT) -> bool {
        let step = self.step();
        (at.x - self.left()) % step.x == 0 && (at.y - TOP) % step.y == 0
    }

    /// `Outcome`: where everything belongs after the chosen icons were moved by `by`. `covered` are cells under widgets.
    pub fn outcome(&self, before: &[Spot], now: &[Spot], chosen: &[String], by: POINT, covered: &[POINT]) -> Vec<Spot> {
        let old: HashMap<_, _> = distinct(before).map(|(path, spot)| (path, spot.at)).collect();
        let chosen: HashSet<_> = chosen.iter().map(|path| path.to_lowercase()).collect();
        let (mut moving, resting): (Vec<_>, Vec<_>) = distinct(now).partition(|(path, _)| chosen.contains(path) || !old.contains_key(path));

        let mut end: Vec<_> = resting.into_iter().map(|(path, spot)| Spot { at: old[&path], ..spot.clone() }).collect();
        let mut taken: Vec<_> = end.iter().map(|spot| spot.at).chain(covered.iter().copied()).collect();
        let step = self.step();
        let (across, down) = (round(by.x, step.x) * step.x, round(by.y, step.y) * step.y);
        // First the dragged ones, from the top, then what has come from elsewhere.
        moving.sort_by_key(|(path, _)| old.get(path).map_or(i32::MAX, |at| at.y));
        for (path, spot) in moving {
            let near = old.get(&path).map_or(spot.at, |at| POINT { x: at.x + across, y: at.y + down });
            let at = self.free(near, &taken);
            taken.push(at);
            end.push(Spot { at, ..spot.clone() });
        }
        end
    }

    /// `Settle`: puts back what has moved by itself and moves to a cell what is off the grid or under a widget.
    pub fn settled(&self, known: Option<&[Spot]>, now: &[Spot], covered: &[POINT]) -> Vec<Spot> {
        let mut now = now.to_vec();
        let moved = known.map_or(vec![], |known| differences(known, &now));
        // If most of them have moved, it looks like the user's doing, such as sorting.
        if moved.len() * 10 < now.len() * 6 {
            let back: HashMap<_, _> = moved.iter().map(|spot| (spot.path.to_lowercase(), spot.at)).collect();
            for spot in &mut now {
                spot.at = back.get(&spot.path.to_lowercase()).copied().unwrap_or(spot.at);
            }
        }
        // Something new lies where it fell, or where Explorer has put it, which knows nothing of the widgets.
        let loose: Vec<_> = now.iter().filter(|spot| !self.holds(spot.at) || covered.contains(&spot.at)).map(|spot| spot.path.clone()).collect();
        self.outcome(&now, &now, &loose, POINT::default(), covered)
    }
}

/// Those with a path, with what to compare it by; of several with one path the first counts.
fn distinct(spots: &[Spot]) -> impl Iterator<Item = (String, &Spot)> {
    let mut seen = HashSet::new();
    spots.iter().filter(|spot| !spot.path.is_empty()).map(|spot| (spot.path.to_lowercase(), spot)).filter(move |(path, _)| seen.insert(path.clone()))
}

/// As .NET does it: halves go to the even neighbour.
fn round(length: i32, step: i32) -> i32 {
    (length as f64 / step as f64).round_ties_even() as i32
}

/// `Differences`: what lies elsewhere than wanted, with the wanted place.
pub fn differences(wanted: &[Spot], now: &[Spot]) -> Vec<Spot> {
    let live: HashMap<_, _> = distinct(now).map(|(path, spot)| (path, spot.at)).collect();
    distinct(wanted).filter(|(path, spot)| live.get(path).is_some_and(|at| *at != spot.at)).map(|(_, spot)| spot.clone()).collect()
}

/// `Step`: the distance of cells for icons of a size.
pub fn step(size: i32) -> i32 {
    size * 7 / 5
}

/// The same rows and columns with larger icons.
// shortcut: several monitors count as one wide desktop, so a column can land on a screen edge; split by screen if someone needs it.
pub fn spread(layout: &Layout, width: i32) -> Layout {
    let size = (layout.icon_size.clamp(16, 256) * 3 / 2).min(256);
    let grid = Grid { size, step: POINT { x: step(size), y: layout.step.y.max(step(size)) }, screen: SIZE::default() };
    let columns = assign(layout.items.iter().map(|i| i.at.x), grid.step.x, width / grid.step.x);
    let rows = assign(layout.items.iter().map(|i| i.at.y), grid.step.y, i32::MAX);
    let at = |old: POINT| POINT { x: grid.left() + columns[&old.x] * grid.step.x, y: TOP + rows[&old.y] * grid.step.y };
    let items = layout.items.iter().map(|i| Item { at: at(i.at), ..i.clone() }).collect();
    Layout { icon_size: size, step: grid.step, snaps: false, labels: false, items }
}

/// Gives every old coordinate a cell of its own, in the same order.
fn assign(places: impl Iterator<Item = i32>, step: i32, count: i32) -> HashMap<i32, i32> {
    let places: Vec<_> = places.collect::<BTreeSet<_>>().into_iter().collect();
    let mut cells: Vec<i32> = vec![];
    for place in &places {
        cells.push(round(*place, step).max(cells.last().map_or(0, |last| last + 1)));
    }
    // Whatever was pushed over the far edge moves back, and its neighbours with it.
    let mut end = count;
    for cell in cells.iter_mut().rev() {
        end = (*cell).min(end - 1).max(0);
        *cell = end;
    }
    places.into_iter().zip(cells).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{Com, Pidl};

    const LARGE: Grid = Grid { size: 72, step: POINT { x: 100, y: 100 }, screen: SIZE { cx: 2560, cy: 1440 } };

    fn at(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    fn spots(places: &[(i32, i32)]) -> Vec<Spot> {
        places.iter().enumerate().map(|(i, p)| Spot { path: format!(r"C:\Desktop\{i}.lnk"), at: at(p.0, p.1) }).collect()
    }

    fn places(spots: &[Spot]) -> Vec<(i32, i32)> {
        spots.iter().map(|s| (s.at.x, s.at.y)).collect()
    }

    /// Ten chosen icons in a column and a bystander.
    fn column() -> (Vec<Spot>, Vec<String>) {
        let mut all: Vec<_> = (0..10).map(|i| (314, 402 + 100 * i)).collect();
        all.push((14, 1202));
        let all = spots(&all);
        let chosen = all[..10].iter().map(|s| s.path.clone()).collect();
        (all, chosen)
    }

    /// Check 29.
    #[test]
    fn a_dragged_column_stays_a_column() {
        let (before, chosen) = column();
        let mut now = vec![(314, 302), (314, 402)];
        now.extend((0..8).map(|i| (714 + 100 * i, 802)));
        now.push((1014, 802));
        let end = LARGE.outcome(&before, &spots(&now), &chosen, at(-8, -93), &[]);
        let mut wanted = vec![(14, 1202)];
        wanted.extend((0..10).map(|i| (314, 302 + 100 * i)));
        assert_eq!(places(&end), wanted);
    }

    /// Check 32.
    #[test]
    fn nothing_is_dropped_under_a_widget() {
        let (all, _) = column();
        let widget: Vec<_> = (0..3).flat_map(|c| (0..3).map(move |r| at(614 + 100 * c, 402 + 100 * r))).collect();
        let onto = widget[4];
        let end = LARGE.outcome(&all, &all, &[all[10].path.clone()], at(onto.x - 14, onto.y - 1202), &widget);
        let last = end.last().unwrap();
        assert!(last.path == all[10].path && !widget.contains(&last.at) && LARGE.holds(last.at));
        assert_eq!(places(&end[..10]), places(&all[..10]));
    }

    #[test]
    fn dragged_icons_go_around_others_and_new_ones_come_last() {
        let mut now = spots(&[(14, 2), (114, 2), (214, 2)]);
        let before = now.clone();
        now.push(Spot { path: "new".into(), at: at(130, 20) });
        now.push(Spot { path: String::new(), at: at(500, 500) }); // takes no part
        now.push(Spot { path: "NEW".into(), at: at(700, 700) }); // the same once more
        // The first one onto the second; the path in another case. (14, 2) is as near as (114, 102), and columns count first.
        let end = LARGE.outcome(&before, &now, &[r"c:\desktop\0.LNK".into()], at(96, 4), &[]);
        assert_eq!(places(&end), [(114, 2), (214, 2), (14, 2), (114, 102)]);
        assert_eq!(end[3].path, "new");
        // What is gone from the desktop is gone from the outcome, too.
        assert_eq!(LARGE.outcome(&before, &now[1..2], &[], at(0, 0), &[]).len(), 1);
    }

    #[test]
    fn halves_are_rounded_to_the_even_cell() {
        let one = spots(&[(514, 502)]);
        let drag = |x, y| places(&LARGE.outcome(&one, &one, &[one[0].path.clone()], at(x, y), &[]))[0];
        assert_eq!(drag(50, 150), (514, 702));
        assert_eq!(drag(-150, -50), (314, 502));
        assert_eq!(drag(51, 49), (614, 502));
    }

    #[test]
    fn cells_begin_with_the_nearest() {
        let small = Grid { screen: SIZE { cx: 300, cy: 200 }, ..LARGE };
        let cells = small.cells(at(120, 100));
        assert_eq!((cells.len(), cells[0], cells[1]), (6, at(114, 102), at(214, 102)));
        // The same distance: column by column, then row by row.
        assert_eq!(small.cells(at(64, 52))[..4], [at(14, 2), at(14, 102), at(114, 2), at(114, 102)]);
        assert_eq!(small.free(at(120, 100), &cells[..5]), cells[5]);
        assert_eq!(small.free(at(120, 100), &cells), at(120, 100));
        // A screen that is too small for anything still has one cell, and a step of 0 or a place from a damaged file is no disaster.
        assert_eq!(Grid { screen: SIZE { cx: 1, cy: 1 }, ..LARGE }.cells(at(i32::MIN, i32::MAX)), [at(14, 2)]);
        let damaged = Grid { size: 16, step: at(0, 1), ..LARGE };
        assert!(damaged.holds(at(16, 18)) && damaged.cells(at(0, 0)).len() < 20_000);
    }

    #[test]
    fn a_single_icon_that_has_moved_by_itself_goes_back() {
        let known = spots(&[(14, 2), (14, 102), (14, 202), (14, 302), (14, 402)]);
        let mut now = known.clone();
        now[1].at = at(514, 502);
        now.push(Spot { path: "new".into(), at: at(30, 110) }); // off the grid, near the one that goes back
        let end = LARGE.settled(Some(&known), &now, &[]);
        assert_eq!(places(&end), [(14, 2), (14, 102), (14, 202), (14, 302), (14, 402), (114, 102)]);
        assert_eq!(LARGE.settled(Some(&end), &end, &[]), end); // nothing more to do
    }

    #[test]
    fn if_most_have_moved_it_was_the_user() {
        let known = spots(&[(14, 2), (14, 102), (14, 202), (14, 302), (14, 402)]);
        let sorted = |count: usize| {
            let mut now = known.clone();
            now[..count].iter_mut().for_each(|s| s.at.x += 100);
            LARGE.settled(Some(&known), &now, &[]).iter().filter(|s| s.at.x == 114).count()
        };
        assert_eq!((sorted(2), sorted(3), sorted(5)), (0, 3, 5)); // 60 % is most
        // Without anything known it stays, too, if it lies on the grid.
        assert_eq!(LARGE.settled(None, &known, &[]), known);
    }

    #[test]
    fn icons_under_a_new_widget_make_room() {
        let known = spots(&[(14, 2), (114, 2)]);
        let end = LARGE.settled(Some(&known), &known, &[at(14, 2), at(14, 102)]);
        assert_eq!(places(&end), [(114, 2), (14, 202)]);
        assert_eq!(end[1].path, known[0].path);
    }

    #[test]
    fn differences_have_the_wanted_place() {
        let (wanted, mut now) = (spots(&[(14, 2), (114, 2), (214, 2)]), spots(&[(14, 2), (314, 2)]));
        now[1].path = now[1].path.to_uppercase();
        assert_eq!(places(&differences(&wanted, &now)), [(114, 2)]); // the third is gone
    }

    fn layout(size: i32, step: (i32, i32), places: &[(i32, i32)]) -> Layout {
        let id = Pidl::from_bytes(&[4, 0, 1, 2, 0, 0]).unwrap();
        let items = places.iter().map(|p| Item { at: at(p.0, p.1), id: id.clone(), path: String::new() }).collect();
        Layout { icon_size: size, step: at(step.0, step.1), snaps: true, labels: true, items }
    }

    /// Checks 18 and 19.
    #[test]
    fn large_icons_keep_their_rows_and_columns() {
        let _com = Com::start().unwrap();
        let check = |former: &Layout, width: i32| {
            let large = spread(former, width);
            let all: Vec<_> = large.items.iter().map(|i| (i.at.x, i.at.y)).collect();
            assert_eq!(all.iter().collect::<HashSet<_>>().len(), all.len(), "two share a place");
            assert!(all.iter().all(|p| p.0 >= 0 && p.0 + large.icon_size <= width), "{all:?}");
            for (i, a) in former.items.iter().enumerate() {
                for (j, b) in former.items.iter().enumerate() {
                    assert_eq!((a.at.x.cmp(&b.at.x), a.at.y.cmp(&b.at.y)), (all[i].0.cmp(&all[j].0), all[i].1.cmp(&all[j].1)));
                }
            }
            (large.icon_size, large.step, all)
        };
        let (size, step, all) = check(&layout(48, (75, 100), &[(14, 2), (14, 102), (89, 2), (164, 2), (1514, 902)]), 2560);
        assert_eq!((size, step), (72, at(100, 100)));
        assert_eq!(all, [(14, 2), (14, 102), (114, 2), (214, 2), (1514, 902)]);
        // As many columns as there is room for, on a screen full of small icons; those on the right move back.
        let full: Vec<_> = (0..25).flat_map(|c| (0..14).map(move |r| (1500 + 14 + 40 * c, 2 + 100 * r))).collect();
        let (_, _, all) = check(&layout(48, (75, 100), &full), 2560);
        assert_eq!((all[0].0, all.last().unwrap().0), (14, 2414));
        check(&layout(96, (140, 160), &[(22, 2), (162, 2), (22, 162), (2402, 1282)]), 2560);
        assert_eq!(spread(&layout(256, (400, 300), &[]), 2560).icon_size, 256);
    }

    #[test]
    fn columns_pushed_over_the_edge_take_their_neighbours_along() {
        let cells = |places: &[i32], count| {
            let cells = assign(places.iter().copied(), 100, count);
            places.iter().map(|p| cells[p]).collect::<Vec<_>>()
        };
        assert_eq!(cells(&[10, 20, 30, 900], 10), [0, 1, 2, 9]); // move right to make room
        assert_eq!(cells(&[900, 880, 700, 10, 860], 10), [9, 8, 6, 0, 7]);
        assert_eq!(cells(&[1200, 700, 690], 8), [7, 6, 5]);
        assert_eq!(cells(&[-300, 50, 150], i32::MAX), [0, 1, 2]);
        assert!(cells(&[], 5).is_empty());
    }
}
