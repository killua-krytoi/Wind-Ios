//! Large icons in the running program: their layouts for each screen, and dragging (SPEC 14, 24).
//! UI thread; every question to Explorer goes through [`crate::explorer`].
//!
//! **Each operation is one single question**: read the desktop, work out, move, write the file, replace `known`. Questions keep
//! their order, so two operations never mix, and one that answers too late still leaves everything as it should be.
//! Several questions in a row with `.await` between them would let others in.

use std::collections::HashMap;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Foundation::{ERROR_INVALID_DATA, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_LBUTTON, VK_MENU, VK_RBUTTON};
use windows::Win32::UI::Shell::FWF_HIDEFILENAMES;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetParent, GetSystemMetrics, SM_CXDRAG, SM_CXVIRTUALSCREEN, SM_CYDRAG, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON};
use windows::core::Result;

use crate::combine::{self, Over, Use};
use crate::explorer::Ground;
use crate::flight::{self, Icon};
use crate::gfx::Picture;
use crate::grid::{self, Grid, Spot};
use crate::place::Place;
use crate::shell::{self, Desktop, Item, Layout, PICTURE_TOP, Pidl};
use crate::veil::{Hidden, Veil};
use crate::widget::live;
use crate::{desktop, explorer, folder, layout, ui};

/// The layout as the user left it, while large icons are on.
#[derive(Clone, Debug)]
pub struct Known {
    pub grid: Grid,
    pub icons: Vec<Spot>,
    /// `DesktopOrigin`: what to add to a place to find its picture in a capture of the desktop.
    pub origin: POINT,
}

impl Known {
    /// Where everything belongs after the chosen icons were dragged by `by` and dropped with the cursor at `at`, in the coordinates of a layout.
    /// None if that is on another icon: it is opened with them or takes them in.
    fn drag(&self, chosen: &[String], by: POINT, at: POINT, covered: &[POINT]) -> Option<Vec<Spot>> {
        if self.under(at, chosen).is_some() { None } else { Some(self.grid.outcome(&self.icons, &self.icons, chosen, by, covered)) }
    }

    /// The icon with its picture at this point, other than the chosen ones.
    fn under(&self, at: POINT, chosen: &[String]) -> Option<&Spot> {
        let size = self.grid.size;
        let is_hit = |icon: &&Spot| (icon.at.x..icon.at.x + size).contains(&at.x) && (icon.at.y + PICTURE_TOP..icon.at.y + PICTURE_TOP + size).contains(&at.y);
        self.icons.iter().filter(is_hit).find(|icon| !chosen.iter().any(|path| is_same(path, &icon.path)))
    }

    /// Its picture on the screen, if the desktop window begins at `corner`.
    fn picture_of(&self, icon: &Spot, corner: POINT) -> RECT {
        self.picture_at(icon.at, corner)
    }

    fn picture_at(&self, at: POINT, corner: POINT) -> RECT {
        let (left, top) = (corner.x + at.x, corner.y + at.y + PICTURE_TOP);
        RECT { left, top, right: left + self.grid.size, bottom: top + self.grid.size }
    }

    pub fn place_of(&self, item: &Path) -> Option<POINT> {
        self.icons.iter().find(|icon| is_same(&icon.path, &item.to_string_lossy())).map(|icon| icon.at)
    }

    /// The same without what has gone: nothing can be dropped where the grid still has an icon.
    fn without(&self, gone: &[PathBuf]) -> Self {
        let is_gone = |icon: &&Spot| gone.iter().any(|path| is_same(&path.to_string_lossy(), &icon.path));
        Self { icons: self.icons.iter().filter(|icon| !is_gone(icon)).cloned().collect(), ..self.clone() }
    }

    /// All that belongs to an icon, with its name and the space around.
    fn cell_of(&self, icon: &Spot, corner: POINT) -> RECT {
        let (step, side) = (self.grid.step, (self.grid.step.x - self.grid.size) / 2);
        let (left, top) = (corner.x + icon.at.x - side, corner.y + icon.at.y);
        RECT { left, top, right: left + step.x, bottom: top + step.y }
    }

    /// Whether one of the chosen icons was seized at this point of the screen.
    fn is_seized(&self, from: POINT, corner: POINT, chosen: &[String]) -> bool {
        self.icons.iter().filter(|icon| chosen.iter().any(|path| is_same(path, &icon.path))).any(|icon| {
            let cell = self.cell_of(icon, corner);
            (cell.left..cell.right).contains(&from.x) && (cell.top..cell.bottom).contains(&from.y)
        })
    }

    /// Hides everything that is not on the grid yet.
    fn alone(&self, veil: &Arc<Veil>) -> Hidden {
        veil.only(self.icons.iter().map(|icon| self.cell_of(icon, live::corner())).collect())
    }

    /// Where all icons belong if these cells are covered.
    fn beside(&self, covered: &[POINT]) -> Vec<Spot> {
        let under: Vec<_> = self.icons.iter().filter(|icon| covered.contains(&icon.at)).map(|icon| icon.path.clone()).collect();
        self.grid.outcome(&self.icons, &self.icons, &under, POINT::default(), covered)
    }

    /// The same with something new at `at`.
    fn with(&self, item: &Path, at: POINT) -> Self {
        let path = item.to_string_lossy().into_owned();
        let mut icons: Vec<_> = self.icons.iter().filter(|icon| icon.at != at && !is_same(&icon.path, &path)).cloned().collect();
        icons.push(Spot { path, at });
        Self { icons, ..self.clone() }
    }
}

/// What has become of a drag.
struct Dropped {
    /// The paths of the icons that were held.
    chosen: Vec<String>,
    /// Whether they were put into cells. Otherwise something else was meant, such as copying them.
    placed: bool,
    /// Something out of a folder, and where it belongs on the desktop.
    guest: Option<(PathBuf, RECT, POINT)>,
}

/// What the questions share with the UI thread. They look when their turn comes, not when they are asked: a question
/// that was given `known` along would put back what a drag before it has moved.
#[derive(Default)]
struct Shared {
    /// Replaced as a whole; those who hold the former one keep a consistent picture. Locked only to copy or replace the `Arc`.
    known: Mutex<Option<Arc<Known>>>,
    /// The icons do not lie where the user has put them: the screen has changed and Explorer has pushed them together, files were replaced,
    /// or a new Explorer has come. Nothing seen now is worth remembering. Only [`Desk::restore`] ends this.
    /// Counts how often that was said: what is said while icons are being put back holds on.
    unsettled: AtomicU32,
    /// Small icons that have to be put back where they were before Explorer was restarted, see [`Desk::put_back`].
    owed: Mutex<Option<Arc<Layout>>>,
    /// Hides icons while ours fly in their place.
    veil: Arc<Veil>,
    /// The list has let go of the mouse once more since the button went down: Explorer has begun a drag.
    let_go: AtomicBool,
    /// How many child processes are at work that may replace files on the desktop, see [`Desk::while_files_change`].
    changing: AtomicU32,
}

impl Shared {
    /// Asked at the start of remembering, and once more right before the file is written.
    fn may_remember(&self) -> bool {
        self.unsettled.load(Ordering::SeqCst) == 0 && self.changing.load(Ordering::SeqCst) == 0
    }

    fn unsettle(&self) {
        self.unsettled.fetch_add(1, Ordering::SeqCst);
    }

    /// The icons lie as they should, unless something has happened since `unsettled` was `seen`.
    fn settle(&self, seen: u32) {
        _ = self.unsettled.compare_exchange(seen, 0, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// None if the screen has another size now.
    fn known(&self) -> Option<Arc<Known>> {
        self.known.lock().unwrap().clone().filter(|k| k.grid.screen == screen())
    }

    fn set_known(&self, known: Option<Known>) {
        *self.known.lock().unwrap() = known.map(Arc::new);
    }

    fn lose(&self, gone: &[PathBuf]) {
        if let Some(known) = self.known().filter(|_| !gone.is_empty()) {
            self.set_known(Some(known.without(gone)));
        }
    }

    // ---- the questions. All of these run on Explorer's thread.

    /// `Show`.
    fn show(&self, desktop: &Desktop, layout: &Layout, screen: SIZE) -> Result<()> {
        let now = desktop.layout()?;
        // Setting the size makes all icons jump, so not if they are as they should be: a new Explorer has been told in good time.
        if now.icon_size != layout.icon_size || now.step != layout.step || now.labels || now.snaps || desktop.flags()?.0 & FWF_HIDEFILENAMES.0 != 0 {
            desktop.set_icons(layout.icon_size, false, layout.step, false)?;
            desktop.move_items(&moves(&layout.items))?;
        } else {
            let there: HashMap<_, _> = now.items.iter().map(|item| (item.path.to_lowercase(), item.at)).collect();
            let elsewhere: Vec<_> = layout.items.iter().filter(|item| there.get(&item.path.to_lowercase()).is_some_and(|at| *at != item.at)).cloned().collect();
            desktop.move_items(&moves(&elsewhere))?;
        }
        self.set_known(Some(Known { grid: grid_of(layout, screen), icons: layout.spots(), origin: desktop.origin()? }));
        Ok(())
    }

    /// Large icons in a new Explorer, as far as that is possible before it can be asked anything: names and grid. The places it knows
    /// already ([`crate::bags`]). False if there is no layout for this screen yet.
    fn dress(&self, place: &Place) -> Result<bool> {
        if !place.large_icons_are_on() {
            return Ok(true);
        }
        let screen = screen();
        let Some(layout) = Layout::read(&layout::large_file(place, screen))? else { return Ok(false) };
        let list = shell::list_window()?;
        desktop::dress(list, false, layout.step)?;
        self.set_known(Some(Known { grid: grid_of(&layout, screen), icons: layout.spots(), origin: shell::origin_of(unsafe { GetParent(list)? })? }));
        Ok(true)
    }

    fn turn_on(&self, place: &Place, covered: &[POINT]) -> Result<()> {
        if place.large_icons_are_on() {
            return Ok(()); // the former layout must not be replaced by the large one
        }
        if self.owed.lock().unwrap().is_some() {
            self.restore(place)?; // or what Explorer shows by itself would be taken for the layout of the user
        }
        let seen = self.unsettled.load(Ordering::SeqCst);
        let desktop = open()?;
        let former = desktop.layout()?;
        std::fs::create_dir_all(&place.install)?;
        former.save(&place.former_layout())?; // before anything moves
        let screen = screen();
        if let Err(error) = self.show(&desktop, &grid::spread(&former, screen.cx), screen) {
            self.unsettle(); // they are on, so restoring goes on with it
            return Err(error);
        }
        self.settle(seen); // or, right after the start, there would be no file yet and no grid for up to a minute
        _ = self.remember(place, covered); // if it does not work now, it does in a minute
        Ok(())
    }

    fn turn_off(&self, place: &Place) -> Result<()> {
        if !place.large_icons_are_on() {
            return Ok(());
        }
        let former = former_layout(place)?;
        let desktop = open()?;
        // Placed first: with the grid on, an icon cannot take a place that another one is about to leave.
        desktop.set_icons(former.icon_size, true, former.step, false)?;
        desktop.move_items(&moves(&former.items))?;
        if former.snaps {
            desktop.set_icons(former.icon_size, true, former.step, true)?;
        }
        forget(place)?;
        self.set_known(None);
        Ok(())
    }

    fn restore(&self, place: &Place) -> Result<()> {
        let seen = self.unsettled.load(Ordering::SeqCst);
        if place.large_icons_are_on() {
            self.restore_large(place)?;
        } else {
            self.set_known(None);
            let owed = self.owed.lock().unwrap().clone();
            if let Some(layout) = owed {
                open()?.move_items(&moves(&layout.items))?;
            }
        }
        *self.owed.lock().unwrap() = None; // large icons have a file of their own
        self.settle(seen);
        Ok(())
    }

    fn restore_large(&self, place: &Place) -> Result<()> {
        let screen = screen();
        let file = layout::large_file(place, screen);
        let single = place.install.join("desktop-layout-large.txt"); // from versions that knew one size only
        if single.exists() && !file.exists() {
            std::fs::rename(&single, &file)?;
        }
        let desktop = open()?;
        if let Some(layout) = Layout::read(&file)? {
            return self.show(&desktop, &layout, screen);
        }
        self.set_known(None); // a screen never seen before: the next remembering writes down what is there
        if desktop.labels()? {
            // But it refuses as long as Explorer shows the desktop in its own way, which it does after starting anew.
            if let Some(former) = Layout::read(&place.former_layout())? {
                let large = grid::spread(&former, screen.cx);
                desktop.set_icons(large.icon_size, false, large.step, false)?;
            }
        }
        Ok(())
    }

    fn remember(&self, place: &Place, covered: &[POINT]) -> Result<()> {
        if !place.large_icons_are_on() || !self.may_remember() || mouse_is_down() {
            return Ok(());
        }
        let desktop = open()?;
        let screen = screen();
        let (now, origin) = (desktop.layout()?, desktop.origin()?);
        if mouse_is_down() {
            return Ok(()); // something may be on its way since
        }
        self.write_down(place, &now, screen, origin, covered, |items| _ = desktop.move_items(items))
    }

    /// What remembering does with what it has read. `put` moves items on the desktop.
    fn write_down(&self, place: &Place, now: &Layout, screen: SIZE, origin: POINT, covered: &[POINT], put: impl FnOnce(&[(Pidl, POINT)])) -> Result<()> {
        // Not while a restarted Explorer still shows its own idea of the desktop.
        if now.labels || now.step.x != grid::step(now.icon_size) {
            return Ok(());
        }
        let grid = grid_of(now, screen);
        let known = self.known.lock().unwrap().clone();
        if known.as_ref().is_some_and(|k| k.grid.screen != screen) {
            return Ok(()); // the screen has just changed, and nobody has told us yet
        }
        let spots = now.spots();
        let known = known.as_ref().filter(|k| k.grid == grid).map(|k| &k.icons[..]);
        let settled = grid.settled(known, &spots, covered);
        put(&moves(&now.at(&grid::differences(&settled, &spots))));

        if !self.may_remember() || !place.large_icons_are_on() {
            return Ok(()); // what was read may be out of date by now
        }
        let file = layout::large_file(place, screen);
        let layout = Layout { items: now.at(&settled), ..now.clone() };
        self.set_known(Some(Known { grid, icons: settled, origin }));
        // Usually nothing has changed: then the disk may go on sleeping.
        if std::fs::read_to_string(&file).is_ok_and(|text| text == layout.format()) { Ok(()) } else { layout.save(&file) }
    }

    /// From the moment the button goes down on the list until six frames after the drop. `from` is where that was.
    /// None if it was only a click, if there is no grid (any more), or if it takes too long. `tell` hears what becomes of the held icons; with `flies` they are to be
    /// drawn by us. `guest`: not the chosen icons are held but this one, out of a folder.
    fn watch(&self, guest: Option<Icon>, from: POINT, covered: &[POINT], flies: bool, tell: impl Fn(Over)) -> Result<Option<Dropped>> {
        let end = Instant::now() + Duration::from_millis(LONGEST_DRAG as u64 - 10_000);
        let _precise = Precise::start();
        std::thread::sleep(Duration::from_millis(8)); // the list is only just beginning the drag
        // Asked while the icons are still held, so that nothing has to be asked when they are dropped.
        let desktop = open()?;
        let window = desktop.window()?;
        let selected = if guest.is_some() { vec![] } else { desktop.selected()? };
        let held: Vec<_> = selected.into_iter().map(|id| (id.path().unwrap_or_default(), id)).collect();
        let chosen: Vec<_> = held.iter().map(|(path, _)| path.clone()).filter(|path| !path.is_empty()).collect();

        let icons = match self.known() {
            Some(known) => known,
            None => {
                let (layout, screen) = (desktop.layout()?, screen());
                Arc::new(Known { grid: grid_of(&layout, screen), icons: layout.spots(), origin: POINT::default() })
            }
        };
        let files: Vec<_> = match &guest {
            Some(guest) => vec![guest.path.clone()],
            None => held.iter().map(|(path, _)| PathBuf::from(path)).collect(),
        };
        let mut corner = POINT::default();
        _ = unsafe { ClientToScreen(window, &mut corner) };
        if self.veil.is_untinted() {
            // The chosen ones may just be tinted blue, and their pictures would stay so.
            _ = desktop::hide_tint(shell::list_window()?);
        }
        // All of them at once: it takes as long as for one, and later there is no time for that.
        let areas: Vec<_> = icons.icons.iter().map(|icon| icons.picture_of(icon, corner)).collect();
        let pictures = shell::drawn_icons(&areas).unwrap_or_default();
        let seen = |path: &str| {
            let n = icons.icons.iter().position(|icon| is_same(&icon.path, path))?;
            Some(Icon { path: PathBuf::from(path), area: areas[n], picture: pictures.get(n)?.clone() })
        };
        let flying: Vec<_> = if let Some(guest) = &guest { vec![guest.clone()] } else if flies && held.len() <= flight::MOST { chosen.iter().filter_map(|path| seen(path)).collect() } else { vec![] };
        // Something else may have been chosen before, while the mouse draws a frame on the free desktop.
        if guest.is_none() && !icons.is_seized(from, corner, &chosen) {
            return Ok(None);
        }
        let flies = flies && !flying.is_empty() && flying.len() == files.len();

        // Every click comes this far. Whatever we would do now, such as laying a window over the desktop, would take the second one from Explorer.
        while guest.is_none() && !has_begun(from, cursor(), self.let_go.load(Ordering::SeqCst)) {
            if !drag_button_is_down() || Instant::now() > end {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if flies && drag_button_is_down() {
            let hidden = self.veil.hide(if guest.is_some() { vec![] } else { flying.iter().map(|icon| icon.area).collect() });
            tell(Over::Held { icons: flying, grabbed: from, hidden });
        } else {
            tell(Over::Plain);
        }

        // Over the panel it comes from it is as over nothing.
        let source = guest.as_ref().map(|_| explorer::window_at(from));
        let is_in_source = |at| source.is_some_and(|source| source == explorer::window_at(at));
        let mut cancelled = false;
        let mut spot = Spotted::Free;
        while drag_button_is_down() {
            if Instant::now() > end {
                return Ok(None);
            }
            let at = cursor();
            if !cancelled && is_down(VK_ESCAPE) {
                cancelled = true;
                tell(Over::Cancelled);
            }
            if cancelled {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            // With the keys everything stays as Windows does it.
            let is_plain = !is_down(VK_CONTROL) && !is_down(VK_MENU);
            let under = icons.under(POINT { x: at.x - corner.x, y: at.y - corner.y }, &chosen).map(|icon| Path::new(&icon.path));
            let now = match explorer::what_lies_at(at) {
                _ if !is_plain => Spotted::Elsewhere,
                Ground::Ours if is_in_source(at) => Spotted::Free,
                Ground::Ours => Spotted::Own,
                Ground::Other => Spotted::Elsewhere,
                Ground::Desktop => under.map_or(Spotted::Free, Spotted::Icon),
            };
            if now != spot {
                spot = now;
                tell(match spot {
                    Spotted::Free => Over::Free,
                    Spotted::Own => Over::Own,
                    Spotted::Elsewhere => Over::Elsewhere,
                    Spotted::Icon(target) => match (combine::use_of(&files, target), seen(&target.to_string_lossy())) {
                        (Some(Use::Refuse), _) => Over::Free, // it flies back
                        (Some(what), Some(target)) => Over::Icon { target, what, held: files.clone() },
                        _ => Over::Elsewhere,
                    },
                });
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let at = cursor();
        let Some(known) = self.known() else { return Ok(None) };

        // With these keys copies or shortcuts are made, and what is dropped on another icon or window does not move either.
        let is_plain = !cancelled && !is_down(VK_CONTROL) && !is_down(VK_MENU) && explorer::what_lies_at(at) == Ground::Desktop;
        let inside = POINT { x: at.x - corner.x, y: at.y - corner.y };
        if let Some(guest) = guest {
            let is_free = is_plain && known.under(inside, &[]).is_none();
            let near = POINT { x: guest.area.left + at.x - from.x - corner.x, y: guest.area.top + at.y - from.y - corner.y - PICTURE_TOP };
            let taken: Vec<_> = known.icons.iter().map(|icon| icon.at).chain(covered.iter().copied()).collect();
            let cell = known.grid.free(near, &taken);
            let place = known.picture_at(cell, corner);
            if is_in_source(at) {
                tell(Over::Cancelled); // back into its cell there
            }
            if is_free {
                tell(Over::Landed { places: vec![(guest.path.clone(), place)], hidden: self.veil.hide(vec![place]), wait: true });
            }
            return Ok(Some(Dropped { chosen: vec![], placed: true, guest: is_free.then_some((guest.path, place, cell)) }));
        }
        let icons = if is_plain { known.drag(&chosen, POINT { x: at.x - from.x, y: at.y - from.y }, inside, covered) } else { None };
        let Some(icons) = icons else { return Ok(Some(Dropped { chosen, placed: false, guest: None })) };

        let known = Known { icons, ..(*known).clone() };
        let wanted: Vec<_> = held.into_iter().filter_map(|(path, id)| Some((id, known.icons.iter().find(|icon| is_same(&icon.path, &path))?.at))).collect();
        if flies {
            // They are in their cells from now on, but not to be seen there before ours have come down on them.
            let places: Vec<_> = files.iter().filter_map(|file| Some((file.clone(), known.picture_at(known.place_of(file)?, corner)))).collect();
            let hidden = self.veil.hide(places.iter().map(|place| place.1).collect());
            self.veil.tell();
            tell(Over::Landed { places, hidden, wait: false });
        }
        self.set_known(Some(known)); // the next drag may begin before the last look
        desktop.move_chosen(&wanted)?;
        // In case Explorer was slower and has put them down only now.
        for _ in 0..6 {
            if mouse_is_down() {
                break;
            }
            _ = unsafe { DwmFlush() }; // waits for the next picture of the screen
            if !desktop.are_at(&wanted) {
                desktop.move_chosen(&wanted)?;
            }
        }
        Ok(Some(Dropped { chosen, placed: true, guest: None }))
    }

    /// A look after a drag. `strangers`: the icons that were held but not put into cells. Whatever is new then gets one, the others stay.
    fn look_after(&self, strangers: Option<&[String]>, covered: &[POINT]) -> Result<()> {
        let Some(known) = self.known() else { return Ok(()) };
        let desktop = open()?;
        let now = desktop.layout()?;
        if now.labels || grid_of(&now, known.grid.screen) != known.grid {
            return Ok(()); // not our grid: Explorer has started anew, say
        }
        let spots = now.spots();
        let icons = match strangers {
            Some(chosen) => known.grid.outcome(&known.icons, &spots, chosen, POINT::default(), covered),
            None => known.icons.clone(),
        };
        desktop.move_items(&moves(&now.at(&grid::differences(&icons, &spots))))?;
        self.set_known(Some(Known { icons, ..(*known).clone() }));
        Ok(())
    }
}

/// What the mouse is over while something is held.
#[derive(Clone, Copy, PartialEq)]
enum Spotted<'a> {
    Free,
    Icon(&'a Path),
    /// A window of ours.
    Own,
    Elsewhere,
}

/// The desktop to change. Not there in tests: they run on the computer of somebody who is using it.
fn open() -> Result<Desktop> {
    if cfg!(test) { Err(windows::Win32::Foundation::E_ACCESSDENIED.into()) } else { Desktop::open() }
}

fn grid_of(layout: &Layout, screen: SIZE) -> Grid {
    Grid { size: layout.icon_size, step: layout.step, screen }
}

fn moves(items: &[Item]) -> Vec<(Pidl, POINT)> {
    items.iter().map(|i| (i.id.clone(), i.at)).collect()
}

fn is_same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The layout from before large icons. If the file is damaged the places are lost, but that must not keep the icons large for ever, nor the
/// program from being uninstalled: then it is what Windows begins with.
fn former_layout(place: &Place) -> Result<Layout> {
    Layout::read(&place.former_layout())?.or_else(|| Layout::parse("48 75 100 1")).ok_or(ERROR_INVALID_DATA.into())
}

/// Deletes all layouts, the former one last: it stands for "on", so a failure on the way can be repeated.
fn forget(place: &Place) -> Result<()> {
    for file in layout::files(place, "desktop-layout-large")? {
        std::fs::remove_file(file)?;
    }
    Ok(std::fs::remove_file(place.former_layout())?)
}

// ---- the mouse. Asked of Windows, so any thread may do it.

fn cursor() -> POINT {
    let mut at = POINT::default();
    unsafe { _ = GetCursorPos(&mut at) };
    at
}

fn is_down(key: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(key.0 as i32) < 0 }
}

/// Up to 24 pixels all over a picture through which nothing can be seen, nor through those around them.
fn solid_points(picture: &Picture) -> Vec<(usize, usize)> {
    let (width, height) = (picture.width, picture.height);
    let is_solid = |x: usize, y: usize| picture.pixels[(y * width + x) * 4 + 3] >= 250;
    let inner = (1..height.saturating_sub(1)).flat_map(|y| (1..width.saturating_sub(1)).map(move |x| (x, y)));
    let solid: Vec<_> = inner.filter(|(x, y)| (y - 1..=y + 1).all(|y| (x - 1..=x + 1).all(|x| is_solid(x, y)))).collect();
    solid.iter().step_by((solid.len() / 24).max(1)).take(24).copied().collect()
}

/// Whether pixels show the same, up to what two ways of scaling make of it. Nothing is like nothing at all.
fn looks_alike(a: &[u8], b: &[u8]) -> bool {
    let off = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as usize).sum::<usize>();
    a.len() == b.len() && a.iter().any(|v| *v > 0) && off < 4 * a.len()
}

/// Whether the mouse, pressed at `from`, drags something by now. Explorer says so by letting go of it, but does that at the beginning of
/// every click, too, so it has to have moved; and if it is far away there is no doubt.
fn has_begun(from: POINT, now: POINT, let_go: bool) -> bool {
    let (x, y) = unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) };
    let is_beyond = |by: i32| (now.x - from.x).abs() >= x * by || (now.y - from.y).abs() >= y * by;
    is_beyond(1) && let_go || is_beyond(4)
}

/// Something may be on its way from one place to another.
pub fn mouse_is_down() -> bool {
    is_down(VK_LBUTTON) || is_down(VK_RBUTTON)
}

/// The button that drags. The other one opens a menu, which must find the icons as they were chosen (SPEC 24.2).
pub fn drag_button_is_down() -> bool {
    is_down(if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } == 0 { VK_LBUTTON } else { VK_RBUTTON })
}

/// While it lives, waiting for a millisecond takes about one and not sixteen.
struct Precise;

impl Precise {
    fn start() -> Self {
        unsafe { timeBeginPeriod(1) };
        Self
    }
}

impl Drop for Precise {
    fn drop(&mut self) {
        unsafe { timeEndPeriod(1) };
    }
}

pub struct Desk {
    place: Arc<Place>,
    shared: Arc<Shared>,
    /// Cells under widgets, by widget.
    covered: RefCell<Vec<(isize, Vec<POINT>)>>,
    /// From the beginning of a drag to the last look after it: remembering would settle icons that are on their way.
    dragging: Cell<bool>,
    /// A question is watching a drag right now.
    watching: Cell<bool>,
    /// The number of the last drag: a new one ends the looks after the one before.
    drags: Cell<u32>,
    /// Where the mouse button went down.
    pressed: Cell<POINT>,
    /// See [`Desk::keep`].
    kept: RefCell<Option<Arc<Layout>>>,
}

/// How long a drag is watched. The question ends itself ten seconds earlier and then moves nothing: beyond the limit its thread
/// counts as stuck, another one takes over, and icons dropped later would be moved behind its back.
pub const LONGEST_DRAG: u32 = 120_000;

impl Desk {
    pub fn new(place: Arc<Place>) -> Rc<Self> {
        Rc::new(Self {
            place, shared: Arc::default(), covered: RefCell::default(), dragging: Cell::new(false),
            watching: Cell::new(false), drags: Cell::new(0), pressed: Cell::default(), kept: RefCell::default(),
        })
    }

    // ---- for panels and widgets

    /// The grid and what lies on it; None if large icons are off, not read yet, or the screen has another size now.
    /// Widgets then stand freely.
    pub fn known(&self) -> Option<Arc<Known>> {
        self.shared.known()
    }

    /// Closes cells for icons while a widget lies on them; none opens them again. What lies there now stays until the next settling.
    /// Every widget has to open its cells on WM_NCDESTROY, whoever destroyed it, or no icon would ever lie there again.
    pub fn cover(&self, widget: HWND, cells: Vec<POINT>) {
        let mut covered = self.covered.borrow_mut();
        covered.retain(|c| c.0 != widget.0 as isize);
        if !cells.is_empty() {
            covered.push((widget.0 as isize, cells));
        }
    }

    /// All cells under widgets other than this one.
    pub fn covered(&self, except: HWND) -> Vec<POINT> {
        self.covered.borrow().iter().filter(|c| c.0 != except.0 as isize).flat_map(|c| c.1.clone()).collect()
    }

    // ---- switching. Both wait until no child process is at work any more: it writes the same files.

    /// `On`: remembers the layout, then shows the large one.
    pub async fn turn_on(self: Rc<Self>) -> Result<()> {
        self.no_child().await;
        let (shared, place, covered) = self.for_a_question();
        explorer::ask(move || shared.turn_on(&place, &covered)).await
    }

    /// `Off`. Can be repeated after a failure. Uninstalling calls it, too.
    pub async fn turn_off(self: Rc<Self>) -> Result<()> {
        self.no_child().await;
        let (shared, place, _) = self.for_a_question();
        explorer::ask(move || shared.turn_off(&place)).await
    }

    /// Waits until no child process is at work.
    pub async fn no_child(&self) {
        while self.a_child_is_at_work() {
            ui::sleep(100).await;
        }
    }

    pub fn a_child_is_at_work(&self) -> bool {
        self.shared.changing.load(Ordering::SeqCst) > 0
    }

    fn for_a_question(&self) -> (Arc<Shared>, Arc<Place>, Vec<POINT>) {
        (self.shared.clone(), self.place.clone(), self.covered(HWND::default()))
    }

    /// Hides names again and puts every icon back in its place for this screen. At the start, for a new Explorer, after a change
    /// of the screen, after files were replaced. Afterwards the desk is settled, also if large icons are off or there is no file for this
    /// screen. If the desktop does not answer it fails and the desk stays unsettled: names stay hidden when the screen changes, so nothing
    /// else would keep [`Desk::remember`] from writing down the icons as Explorer has put them. The minute timer tries again.
    pub async fn restore(self: Rc<Self>) -> Result<()> {
        self.unsettle(); // until it has worked
        let (shared, place, _) = self.for_a_question();
        explorer::ask(move || shared.restore(&place)).await
    }

    /// Writes down where the user has put the icons, and settles them on the grid. Nothing during a drag, while a mouse button is down
    /// or as long as `Shared::may_remember` says no; asks that, and whether large icons are still on, once more before writing.
    pub async fn remember(self: Rc<Self>) -> Result<()> {
        if self.dragging.get() {
            return Ok(());
        }
        let (shared, place, covered) = self.for_a_question();
        explorer::ask(move || shared.remember(&place, &covered)).await
    }

    /// Remembers nothing until [`Desk::restore`] has worked.
    pub fn unsettle(&self) {
        self.shared.unsettle();
    }

    /// Whether [`Desk::restore`] is due.
    pub fn is_unsettled(&self) -> bool {
        self.shared.unsettled.load(Ordering::SeqCst) != 0
    }

    /// For the time of a child process that may replace files on the desktop (SPEC 11.4, 24.4): Explorer puts the new ones wherever there is
    /// room, and that must not be remembered. If the child has changed the layout for this screen, all icons go back to
    /// their places there. This holds for a child that failed or was ended, too: only the file counts.
    pub async fn while_files_change<T>(self: Rc<Self>, work: impl Future<Output = T>) -> T {
        self.shared.changing.fetch_add(1, Ordering::SeqCst);
        let before = self.layout_time();
        let done = work.await;
        if self.layout_time() != before {
            self.unsettle(); // if restoring fails, nothing is remembered until it has worked
            _ = self.clone().restore().await;
        }
        self.shared.changing.fetch_sub(1, Ordering::SeqCst);
        done
    }

    fn layout_time(&self) -> Option<SystemTime> {
        std::fs::metadata(layout::large_file(&self.place, screen())).ok()?.modified().ok()
    }

    /// Whether the desktop is as the user left it, so that the wallpaper can be measured.
    pub fn is_settled(&self) -> bool {
        !self.place.large_icons_are_on() || !self.is_unsettled() && layout::large_file(&self.place, screen()).exists()
    }

    // ---- a new Explorer, by our own hand

    /// `KeepLayout`: before Explorer is restarted with small icons, too. A desktop that cannot be read is no error (SPEC 18.3).
    /// Large icons have their file. What was kept before and is not back in place yet stays: the desktop shows something else.
    pub async fn keep(self: Rc<Self>) -> Result<()> {
        if self.kept.borrow().is_some() || self.shared.owed.lock().unwrap().is_some() {
            return Ok(());
        }
        let place = self.place.clone();
        let read = explorer::ask(move || if place.large_icons_are_on() { Ok(None) } else { Ok(Some(open()?.layout()?)) }).await;
        *self.kept.borrow_mut() = read.ok().flatten().map(Arc::new);
        Ok(())
    }

    /// Right after the start of a new Explorer. The icons are not taken for settled before [`Desk::put_back`] has looked at them.
    pub async fn dress(self: Rc<Self>) -> Result<bool> {
        let (shared, place) = (self.shared.clone(), self.place.clone());
        explorer::ask(move || shared.dress(&place)).await
    }

    /// Where the icons of the next Explorer belong, if that is known.
    pub fn places(&self) -> impl FnOnce() -> Option<Layout> + Send + 'static {
        let (place, kept) = (self.place.clone(), self.kept.borrow().clone());
        move || if place.large_icons_are_on() { Layout::read(&layout::large_file(&place, screen())).ok()? } else { kept.map(|kept| (*kept).clone()) }
    }

    /// How many icons a new Explorer should show: as many as have a place to go back to.
    pub fn expected(&self) -> Option<usize> {
        let kept = self.kept.borrow().as_ref().map(|layout| layout.items.len());
        kept.or_else(|| Some(Layout::read(&layout::large_file(&self.place, screen())).ok()??.items.len()))
    }

    /// Puts what was kept back in place, once, then as [`Desk::restore`]. If the desktop does not answer, the next
    /// [`Desk::restore`] that works does it.
    pub async fn put_back(self: Rc<Self>) -> Result<()> {
        if let Some(kept) = self.kept.take() {
            *self.shared.owed.lock().unwrap() = Some(kept);
        }
        self.restore().await
    }

    // ---- events of the desktop list, already on their way from Explorer: be quick, spawn what asks it

    /// The mouse button goes down on the list: a drag may begin here. Only the button that drags counts, here and below.
    pub fn pressed(self: &Rc<Self>) {
        if drag_button_is_down() {
            self.pressed.set(cursor());
        }
    }

    /// The list lets go of the mouse. With the button still down a click or a drag begins (it does so once at every press, and again
    /// when the mouse drags something): prepare, watch and drop in one question to
    /// Explorer's thread with the limit [`LONGEST_DRAG`] (SPEC 14.4), then check after 250 ms, 1 s and 2 s. The question replaces
    /// `known` before it looks again for six frames, and ends those as soon as a mouse button is down: the next drag may begin.
    /// `dragging` is set here and now, not in the question.
    ///
    /// `tell` hears, on any thread, what the held icons are over, and at last [`Over::End`]. That goes for small icons, too.
    /// `flies` is asked only if a drag begins: whether the held icons are to be drawn by us.
    pub fn released(self: &Rc<Self>, flies: impl FnOnce() -> bool, tell: impl Fn(Over) + Clone + Send + 'static) {
        if !drag_button_is_down() {
            return;
        }
        if self.watching.get() {
            self.shared.let_go.store(true, Ordering::SeqCst);
        } else {
            self.shared.let_go.store(false, Ordering::SeqCst);
            self.begin_drag(None, self.pressed.get(), flies(), tell);
        }
    }

    /// Something out of a panel is held, seized at `from`. Dropped on the free desktop it goes to the cell there.
    pub fn carry(self: &Rc<Self>, guest: Icon, from: POINT, tell: impl Fn(Over) + Clone + Send + 'static) {
        self.begin_drag(Some(guest), from, true, tell);
    }

    /// Whether something is held right now.
    pub fn is_watching(&self) -> bool {
        self.watching.get()
    }

    fn begin_drag(self: &Rc<Self>, guest: Option<Icon>, from: POINT, flies: bool, tell: impl Fn(Over) + Clone + Send + 'static) {
        let number = self.drags.get().wrapping_add(1);
        self.drags.set(number);
        self.dragging.set(true);
        self.watching.set(true);
        self.shared.veil.set_untinted(self.place.icons_are_on());
        let desk = self.clone();
        ui::spawn(async move {
            _ = desk.clone().drag(number, guest, from, flies, tell).await; // if Explorer does not answer, that is the end of it
            if desk.drags.get() == number {
                desk.dragging.set(false);
            }
            Ok(())
        });
    }

    pub fn veil(&self) -> Arc<Veil> {
        self.shared.veil.set_untinted(self.place.icons_are_on());
        self.shared.veil.clone()
    }

    /// The cell for something new near a point of the screen, and where its picture will be. None without a grid.
    pub fn free_place(&self, near: POINT) -> Option<(POINT, RECT)> {
        let (known, corner) = (self.known()?, live::corner());
        let taken: Vec<_> = known.icons.iter().map(|icon| icon.at).chain(self.covered(HWND::default())).collect();
        let half = known.grid.size / 2;
        let at = known.grid.free(POINT { x: near.x - corner.x - half, y: near.y - corner.y - half }, &taken);
        Some((at, known.picture_at(at, corner)))
    }

    /// Where the picture of something on the desktop is, and its cell if there is a grid.
    pub async fn where_is(self: Rc<Self>, item: &Path) -> Option<(RECT, Option<POINT>)> {
        if let Some(known) = self.known() {
            let at = known.place_of(item)?;
            return Some((known.picture_at(at, live::corner()), Some(at)));
        }
        let item = item.to_owned();
        explorer::ask_within(500, move || open()?.icon(&item)).await.ok().map(|icon| (icon, None))
    }

    /// As long as this lives, nothing new is to be seen on the desktop. None without a grid.
    pub fn only_known(&self) -> Option<Hidden> {
        self.known().map(|known| known.alone(&self.shared.veil))
    }

    /// Takes what is no longer there off the grid.
    pub async fn forget(self: Rc<Self>, gone: Vec<PathBuf>) -> Result<()> {
        let shared = self.shared.clone();
        explorer::ask(move || Ok(shared.lose(&gone))).await
    }

    /// Brings something new to its place on the desktop: its picture there, and its cell in the grid. A folder that was made hidden
    /// ([`folder::combine`]) is shown. All in one question, as Explorer first puts it anywhere. `gone` is what it has come from.
    pub async fn bring(self: Rc<Self>, item: PathBuf, gone: Vec<PathBuf>, place: Option<(RECT, Option<POINT>)>) -> Result<()> {
        let shared = self.shared.clone();
        explorer::ask(move || {
            shared.lose(&gone);
            let desktop = open()?;
            // Not to be seen before it is in its place.
            let _only = shared.known().map(|known| known.alone(&shared.veil));
            shared.veil.tell();
            if folder::is_hidden(&item) {
                folder::show(&item)?;
            }
            let Some((picture, at)) = place else { return Ok(()) };
            let _precise = Precise::start();
            let until = Instant::now() + Duration::from_secs(3);
            while !desktop.put(&item, picture)? && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            // Also if it comes later: then the looks after the drag put it there.
            if let (Some(known), Some(at)) = (shared.known(), at) {
                shared.set_known(Some(known.with(&item, at)));
            }
            Ok(())
        })
        .await
    }

    /// Waits until Explorer can draw the present icon of something at this place, where it is hidden under a picture of the same: it loads new
    /// icons only when it has to draw them, and shows something else until then. So it gets to draw a few pixels of it, where the picture is
    /// solid and nobody sees what is below. Not for ever: what we expect may be wrong.
    pub async fn until_drawn(self: Rc<Self>, item: PathBuf, picture: RECT) {
        let (veil, place) = (self.shared.veil.clone(), self.place.clone());
        let wait = move || {
            open()?;
            let wanted = combine::picture_of(&place, &item, picture.right - picture.left).ok_or(ERROR_INVALID_DATA)?;
            let points = solid_points(&wanted);
            let areas: Vec<_> = points.iter().map(|(x, y)| (picture.left + *x as i32, picture.top + *y as i32)).map(|(left, top)| RECT { left, top, right: left + 1, bottom: top + 1 }).collect();
            // The outermost corner is clear in every icon of ours.
            let _peek = veil.peek(if areas.is_empty() { vec![RECT { right: picture.left + 1, bottom: picture.top + 1, ..picture }] } else { areas.clone() });
            veil.tell();
            if areas.is_empty() {
                std::thread::sleep(Duration::from_millis(250));
                return Ok(());
            }
            let wanted: Vec<_> = points.iter().flat_map(|(x, y)| wanted.pixels[(y * wanted.width + x) * 4..][..4].to_vec()).collect();
            let until = Instant::now() + Duration::from_millis(800);
            while Instant::now() < until {
                let drawn: Vec<_> = shell::drawn_icons(&areas)?.into_iter().flat_map(|pixel| pixel.pixels).collect();
                if looks_alike(&drawn, &wanted) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        };
        _ = explorer::ask(wait).await; // then it is seen a little too early
    }

    /// The icons that lie under widgets, with their pictures' places on the screen now and after [`Desk::make_room`].
    pub fn in_the_way(&self) -> Vec<(PathBuf, RECT, RECT)> {
        let Some(known) = self.known() else { return vec![] };
        let (after, corner) = (known.beside(&self.covered(HWND::default())), live::corner());
        let moved = grid::differences(&after, &known.icons).into_iter();
        moved.filter_map(|icon| Some((PathBuf::from(&icon.path), known.picture_at(known.place_of(Path::new(&icon.path))?, corner), known.picture_of(&icon, corner)))).collect()
    }

    /// Moves them to the nearest free cells.
    pub async fn make_room(self: Rc<Self>) -> Result<()> {
        let (shared, _, covered) = self.for_a_question();
        explorer::ask(move || {
            let Some(known) = shared.known() else { return Ok(()) };
            let (desktop, icons) = (open()?, known.beside(&covered));
            let now = desktop.layout()?;
            if now.labels || grid_of(&now, known.grid.screen) != known.grid {
                return Ok(()); // not our grid
            }
            let moved = grid::differences(&icons, &known.icons);
            desktop.move_items(&moves(&now.at(&moved)))?;
            shared.set_known(Some(Known { icons, ..(*known).clone() }));
            Ok(())
        })
        .await
    }

    /// Moves something out of a folder to a cell, where ours is coming down meanwhile.
    pub async fn place_guest(self: Rc<Self>, item: PathBuf, picture: RECT, at: POINT, tell: impl Fn(Over)) -> Result<()> {
        self.no_child().await;
        let _only = self.only_known(); // it is not to be seen before it is in its place
        self.veil().tell_soon();
        let place = self.place.clone();
        match self.clone().while_files_change(ui::work(move || folder::take_out(&place, &item))).await {
            Ok(out) => {
                let done = self.clone().bring(out.clone(), vec![], Some((picture, Some(at)))).await;
                tell(Over::Settled(Some((out, picture))));
                done
            }
            Err(error) => {
                tell(Over::Settled(None));
                Err(error)
            }
        }
    }

    async fn drag(self: Rc<Self>, number: u32, guest: Option<Icon>, from: POINT, flies: bool, tell: impl Fn(Over) + Clone + Send + 'static) -> Result<()> {
        let (shared, _, covered) = self.for_a_question();
        let tell_on = tell.clone();
        let dropped = explorer::ask_within(LONGEST_DRAG, move || shared.watch(guest, from, &covered, flies, tell_on)).await;
        self.watching.set(false);
        tell(Over::End); // however it has ended
        let Some(dropped) = dropped? else { return Ok(()) };
        if let Some((item, picture, at)) = dropped.guest {
            self.clone().place_guest(item, picture, at, tell).await?;
        }
        let mut strangers = (!dropped.placed).then_some(dropped.chosen);
        // Explorer may have something to add a little later.
        for pause in [250, 1000, 2000] {
            ui::sleep(pause).await;
            if self.drags.get() != number {
                return Ok(()); // the looks after the next drag see to this one, too
            }
            let ((shared, _, covered), strangers) = (self.for_a_question(), strangers.take());
            explorer::ask(move || shared.look_after(strangers.as_deref(), &covered)).await?;
        }
        Ok(())
    }
}

/// The virtual screen, all monitors together.
pub fn screen() -> SIZE {
    unsafe { SIZE { cx: GetSystemMetrics(SM_CXVIRTUALSCREEN), cy: GetSystemMetrics(SM_CYVIRTUALSCREEN) } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::Com;

    const SCREEN: SIZE = SIZE { cx: 2560, cy: 1440 };

    fn at(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    /// Large icons on their grid, each with an id and a path of its own.
    fn large(places: &[(i32, i32)]) -> Layout {
        let _com = Com::start();
        let items = places.iter().enumerate().map(|(i, p)| Item { at: at(p.0, p.1), id: Pidl::from_bytes(&[4, 0, i as u8, 1, 0, 0]).unwrap(), path: format!(r"C:\Desktop\{i}.lnk") });
        Layout { icon_size: 72, step: at(100, 100), snaps: false, labels: false, items: items.collect() }
    }

    fn known(layout: &Layout, screen: SIZE) -> Known {
        Known { grid: grid_of(layout, screen), icons: layout.spots(), origin: at(0, 5) }
    }

    fn places(icons: &[Spot]) -> Vec<(i32, i32)> {
        icons.iter().map(|i| (i.at.x, i.at.y)).collect()
    }

    /// Large icons are on.
    fn switch_on(place: &Place) {
        std::fs::write(place.former_layout(), "48 75 100 1\r\n").unwrap();
    }

    fn on_ui(task: impl Future<Output = ()> + 'static) {
        let ui = ui::Ui::start().unwrap();
        ui::spawn(async {
            task.await;
            ui::quit();
            Ok(())
        });
        ui.run();
    }

    #[test]
    fn nothing_is_remembered_while_files_are_replaced() {
        let folder = TestFolder::new();
        let desk = Desk::new(Arc::new(folder.place()));
        let may = desk.shared.clone();
        let ui = ui::Ui::start().unwrap();
        ui::spawn(async move {
            assert!(may.may_remember());
            let (inside, other) = (may.clone(), desk.clone());
            let done = desk.clone().while_files_change(async move {
                other.while_files_change(async {}).await; // one that ends earlier does not open the gate
                assert!(!inside.may_remember());
                7
            });
            assert_eq!(done.await, 7);
            assert!(may.may_remember());
            desk.unsettle();
            assert!(!may.may_remember());
            ui::quit();
            Ok(())
        });
        ui.run();
    }
    /// In tests asking for the desktop fails. So an error says that it was asked, and none that it was not.
    #[test]
    fn remembering_asks_nothing_as_long_as_it_must_not() {
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        let desk = Desk::new(place.clone());
        on_ui(async move {
            let remember = || desk.clone().remember();
            assert!(remember().await.is_ok()); // off
            switch_on(&place);
            let mut asked = false;
            for _ in 0..200 {
                // Not while whoever is using this computer holds a mouse button down.
                asked = asked || remember().await.is_err();
                if !asked {
                    ui::sleep(20).await;
                }
            }
            assert!(asked);
            desk.dragging.set(true);
            assert!(remember().await.is_ok());
            desk.dragging.set(false);
            desk.unsettle();
            assert!(remember().await.is_ok());
            desk.shared.settle(1);
            let inside = desk.clone();
            desk.clone().while_files_change(async move { assert!(inside.remember().await.is_ok()) }).await;
            assert!(layout::files(&place, "desktop-layout-large").unwrap().is_empty());
        });
    }

    #[test]
    fn what_is_remembered_is_what_was_put_in_order() {
        let folder = TestFolder::new();
        let place = folder.place();
        switch_on(&place);
        let (shared, file) = (Shared::default(), layout::large_file(&place, SCREEN));
        shared.set_known(Some(known(&large(&[(14, 2), (114, 2), (214, 2)]), SCREEN)));
        // One has moved by itself, one is new and lies between the cells.
        let now = large(&[(514, 2), (114, 2), (214, 2), (330, 9)]);
        let put = RefCell::new(vec![]);
        shared.write_down(&place, &now, SCREEN, at(0, 5), &[], |items| *put.borrow_mut() = items.iter().map(|i| (i.0.bytes()[2], i.1)).collect()).unwrap();
        assert_eq!(*put.borrow(), [(0, at(14, 2)), (3, at(314, 2))]);
        let wanted = large(&[(14, 2), (114, 2), (214, 2), (314, 2)]);
        assert!(std::fs::read_to_string(&file).unwrap() == wanted.format());
        assert_eq!(shared.known.lock().unwrap().as_ref().unwrap().icons, wanted.spots());

        // Nothing has changed: the file is not written again.
        let time = || std::fs::metadata(&file).unwrap().modified().unwrap();
        let before = time();
        shared.write_down(&place, &wanted, SCREEN, at(0, 5), &[], |items| assert!(items.is_empty())).unwrap();
        assert_eq!(time(), before);
    }

    #[test]
    fn nothing_is_written_if_something_comes_in_between() {
        let folder = TestFolder::new();
        let place = folder.place();
        let (shared, now) = (Shared::default(), large(&[(14, 2), (150, 2)]));
        let files = || layout::files(&place, "desktop-layout-large").unwrap().len();
        let write = |now: &Layout, meanwhile: &dyn Fn()| shared.write_down(&place, now, SCREEN, at(0, 5), &[], |_| meanwhile()).unwrap();
        switch_on(&place);
        // A child process begins between reading and writing; the screen changes; large icons are switched off.
        write(&now, &|| _ = shared.changing.fetch_add(1, Ordering::SeqCst));
        shared.changing.store(0, Ordering::SeqCst);
        write(&now, &|| shared.unsettle());
        shared.settle(1);
        write(&now, &|| forget(&place).unwrap());
        switch_on(&place);
        assert!(files() == 0 && shared.known.lock().unwrap().is_none());

        // Explorer shows the desktop in its own way, or the screen has another size than what is known.
        write(&Layout { labels: true, ..now.clone() }, &|| panic!("moved"));
        write(&Layout { step: at(80, 127), ..now.clone() }, &|| panic!("moved"));
        shared.set_known(Some(known(&now, SIZE { cx: 800, cy: 600 })));
        write(&now, &|| panic!("moved"));
        assert_eq!(files(), 0);
        shared.set_known(None);
        write(&now, &|| ());
        assert_eq!(files(), 1);
    }

    #[test]
    fn restoring_that_fails_leaves_the_desk_unsettled() {
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        let desk = Desk::new(place.clone());
        on_ui(async move {
            assert!(desk.is_settled() && !desk.is_unsettled());
            desk.shared.set_known(Some(known(&large(&[(14, 2)]), screen())));
            desk.unsettle();
            desk.clone().restore().await.unwrap(); // off: nothing to put back
            assert!(!desk.is_unsettled() && desk.known().is_none());

            switch_on(&place);
            std::fs::write(place.install.join("desktop-layout-large.txt"), "72 100 100 0\r\n").unwrap();
            assert!(!desk.is_settled()); // no file for this screen
            assert!(desk.clone().restore().await.is_err());
            assert!(desk.is_unsettled() && !desk.is_settled());
            let files = layout::files(&place, "desktop-layout-large").unwrap();
            assert_eq!(files, [layout::large_file(&place, screen())]); // the one of a former version belongs to this screen now
            desk.shared.settle(desk.shared.unsettled.load(Ordering::SeqCst));
            assert!(desk.is_settled());

            // Said while icons are being put back: that is not over with them.
            desk.unsettle();
            let seen = desk.shared.unsettled.load(Ordering::SeqCst);
            desk.unsettle();
            desk.shared.settle(seen);
            assert!(desk.is_unsettled());
        });
    }

    #[test]
    fn small_icons_are_owed_until_the_desktop_answers() {
        let folder = TestFolder::new();
        let desk = Desk::new(Arc::new(folder.place()));
        on_ui(async move {
            desk.clone().keep().await.unwrap(); // cannot be read here, which is no error
            assert!(desk.kept.borrow().is_none());
            desk.clone().put_back().await.unwrap();
            *desk.kept.borrow_mut() = Some(Arc::new(large(&[(14, 2)])));
            assert!(desk.clone().put_back().await.is_err());
            assert!(desk.is_unsettled() && desk.kept.borrow().is_none());
            assert!(desk.clone().restore().await.is_err()); // still asks the desktop
            // Until then nothing takes its place, neither another restart nor large icons.
            desk.clone().keep().await.unwrap();
            assert!(desk.kept.borrow().is_none() && desk.shared.owed.lock().unwrap().is_some());
            assert!(desk.clone().turn_on().await.is_err() && !desk.place.large_icons_are_on());
            assert!(desk.shared.owed.lock().unwrap().as_ref().is_some_and(|owed| owed.items.len() == 1));
            switch_on(&desk.place);
            assert!(desk.clone().restore().await.is_err());
            assert!(desk.shared.owed.lock().unwrap().is_some());
        });
    }

    #[test]
    fn switching_that_fails_can_be_repeated() {
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        let desk = Desk::new(place.clone());
        on_ui(async move {
            desk.clone().turn_off().await.unwrap(); // is off
            assert!(desk.clone().turn_on().await.is_err() && !place.large_icons_are_on());
            switch_on(&place);
            desk.clone().turn_on().await.unwrap(); // is on
            assert!(desk.clone().turn_off().await.is_err() && place.large_icons_are_on());
            std::fs::write(place.former_layout(), "damaged").unwrap();
            let former = former_layout(&place).unwrap();
            assert!(former.icon_size == 48 && former.snaps && former.items.is_empty());

            // Neither begins while a child process is at work.
            let (other, done) = (desk.clone(), Rc::new(Cell::new(false)));
            let mark = done.clone();
            desk.clone().while_files_change(async move {
                ui::spawn(async move {
                    _ = other.turn_off().await;
                    mark.set(true);
                    Ok(())
                });
                ui::sleep(250).await;
            }).await;
            assert!(!done.get());
            ui::sleep(250).await;
            assert!(done.get());
        });
    }

    #[test]
    fn forgetting_deletes_layouts_and_nothing_else() {
        let folder = TestFolder::new();
        let place = folder.place();
        for name in ["desktop-layout.txt", "desktop-layout-large.txt", "desktop-layout-large-1x1.txt", "settings.ini", "backdrops.txt"] {
            std::fs::write(place.install.join(name), "").unwrap();
        }
        forget(&place).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(&place.install).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["backdrops.txt", "settings.ini"]);
    }

    #[test]
    fn dropped_icons_go_to_cells_unless_they_are_dropped_on_another() {
        let known = known(&large(&[(14, 2), (14, 102), (114, 2)]), SCREEN);
        let chosen = [r"c:\desktop\0.lnk".to_string(), r"C:\Desktop\1.lnk".into()];
        // Held in the middle of the first one, moved two columns and a bit.
        let end = known.drag(&chosen, at(220, -10), at(270, 30), &[]).unwrap();
        assert_eq!(places(&end), [(114, 2), (214, 2), (214, 102)]);
        // The cell there is under a widget.
        let end = known.drag(&chosen, at(220, -10), at(270, 30), &[at(214, 2)]).unwrap();
        assert_eq!(places(&end), [(114, 2), (214, 102), (114, 102)]);
        // On the picture of the third: 5 px below the top of the cell, 72 px wide and high.
        for (x, y, is_free) in [(114, 7, false), (185, 78, false), (113, 7, true), (186, 78, true), (114, 6, true), (114, 79, true)] {
            assert_eq!(known.drag(&chosen, at(100, 0), at(x, y), &[]).is_some(), is_free, "{x},{y}");
        }
        // On one that is held itself: a short way.
        assert_eq!(places(&known.drag(&chosen, at(10, 60), at(40, 110), &[]).unwrap()), [(114, 2), (14, 102), (14, 202)]);
    }

    #[test]
    fn a_new_folder_takes_the_place_of_the_icon() {
        let known = known(&large(&[(14, 2), (14, 102), (114, 2)]), SCREEN);
        let paths = |known: &Known| known.icons.iter().map(|icon| (icon.path.clone(), icon.at.x, icon.at.y)).collect::<Vec<_>>();
        let target = PathBuf::from(&known.icons[1].path);
        let at = known.place_of(Path::new(&target.to_string_lossy().to_uppercase())).unwrap();
        let folder = Path::new(r"C:\Desktop\Folder");
        let (held, third) = (known.icons[0].clone(), known.icons[2].path.clone());
        let end = known.without(&[target.clone(), PathBuf::from(held.path.to_uppercase())]).with(folder, at);
        assert_eq!((end.icons.len(), end.place_of(folder), end.place_of(&target)), (2, Some(at), None));
        // The cell of the held one is free for the next drag at once.
        let next = end.drag(&[third.clone()], POINT { x: -100, y: 0 }, POINT { x: 50, y: 40 }, &[]).unwrap();
        assert_eq!(next.iter().find(|icon| icon.path == third).unwrap().at, held.at);
        // Explorer has put it somewhere else in the meantime.
        assert_eq!(paths(&end.with(folder, at)), paths(&end));
        // The looks after the drag bring it back to its cell, wherever it turns up, and leave the others alone.
        let now: Vec<_> = end.icons.iter().map(|icon| if is_same(&icon.path, &folder.to_string_lossy()) { Spot { at: POINT { x: 914, y: 702 }, ..icon.clone() } } else { icon.clone() }).collect();
        for held in [&[held.path][..], &[]] {
            let settled = Known { icons: end.grid.outcome(&end.icons, &now, held, POINT::default(), &[]), ..end.clone() };
            assert_eq!((settled.place_of(folder), settled.icons.len()), (Some(at), 2));
        }
    }

    #[test]
    fn a_new_icon_is_told_from_a_stand_in() {
        let (icon, near, other) = ([10, 200, 90, 255], [12, 198, 91, 254], [80, 200, 250, 255]);
        assert!(looks_alike(&icon, &near) && !looks_alike(&icon, &other));
        assert!(!looks_alike(&[0; 4], &[0; 4]) && !looks_alike(&icon, &[]));
        // Looked at only where nothing is to be seen of it: well inside of what is solid.
        let mut picture = Picture::new(72, 72);
        assert!(solid_points(&picture).is_empty());
        for (i, pixel) in picture.pixels.chunks_exact_mut(4).enumerate() {
            pixel[3] = if (20..40).contains(&(i % 72)) && (30..50).contains(&(i / 72)) { 255 } else { 120 };
        }
        let points = solid_points(&picture);
        assert!((12..=24).contains(&points.len()) && points.iter().all(|(x, y)| (21..39).contains(x) && (31..49).contains(y)));
    }

    #[test]
    fn a_click_is_no_drag() {
        let (x, y) = unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) };
        let from = at(500, 300);
        for let_go in [false, true] {
            assert!(!has_begun(from, from, let_go) && !has_begun(from, at(500 - x + 1, 300 + y - 1), let_go)); // a hand that trembles
            assert!(has_begun(from, at(500, 300 - 4 * y), let_go));
        }
        // A frame that is drawn on the free desktop is none either, whatever was chosen before.
        let known = known(&large(&[(14, 2), (114, 2)]), SCREEN);
        let chosen = [known.icons[0].path.to_uppercase()];
        let seized = |x, y| known.is_seized(at(x, y), at(0, 0), &chosen);
        assert!(seized(50, 40) && seized(3, 95) && !seized(150, 40) && !seized(50, 300));
        assert!(has_begun(from, at(500 + x, 300), true) && !has_begun(from, at(500 + x, 300), false));
    }

    #[test]
    fn a_drag_that_fails_ends_quietly() {
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        switch_on(&place);
        let desk = Desk::new(place);
        on_ui(async move {
            desk.shared.set_known(Some(known(&large(&[(14, 2)]), screen())));
            let told = Arc::new(AtomicU32::new(0));
            let count = told.clone();
            desk.begin_drag(None, at(0, 0), false, move |over| _ = matches!(over, Over::End).then(|| count.fetch_add(1, Ordering::SeqCst)));
            assert!(desk.dragging.get() && desk.watching.get()); // at once, not when Explorer's thread gets to it
            for _ in 0..100 {
                if desk.dragging.get() {
                    ui::sleep(20).await;
                }
            }
            assert!(!desk.dragging.get() && !desk.watching.get());
            assert_eq!(told.load(Ordering::SeqCst), 1); // or a window of ours would stay there
            assert_eq!(places(&desk.known().unwrap().icons), [(14, 2)]);
        });
    }

    #[test]
    fn icons_under_a_widget_go_to_the_nearest_free_cells() {
        let folder = TestFolder::new();
        let desk = Desk::new(Arc::new(folder.place()));
        desk.shared.set_known(Some(known(&large(&[(14, 2), (114, 2), (14, 202)]), screen())));
        assert!(desk.in_the_way().is_empty());
        desk.cover(HWND(1 as _), vec![at(14, 2), at(14, 102)]);
        let way = desk.in_the_way(); // neither under the widget nor on another icon
        assert!(way.len() == 1 && (way[0].1.left, way[0].2.left - way[0].1.left, way[0].2.top - way[0].1.top) == (live::corner().x + 14, 100, 100));
    }

    #[test]
    fn cells_under_widgets_open_again() {
        let folder = TestFolder::new();
        let desk = Desk::new(Arc::new(folder.place()));
        let (one, two) = (HWND(1 as _), HWND(2 as _));
        desk.cover(one, vec![at(14, 2)]);
        desk.cover(two, vec![at(114, 2)]);
        desk.cover(one, vec![at(14, 102)]); // moved
        assert_eq!(desk.covered(two), [at(14, 102)]);
        assert_eq!(desk.covered(HWND::default()).len(), 2);
        desk.cover(two, vec![]);
        assert_eq!(desk.covered(HWND::default()), [at(14, 102)]);
    }

    // ---- these look at the desktop and change nothing

    /// What a drag asks: which icon is under the mouse, where its picture is, how long it takes to draw it. Prints no names.
    #[test]
    #[ignore = "asks Explorer"]
    fn every_icon_is_found_under_the_mouse() {
        let _com = Com::start().unwrap();
        let desktop = Desktop::open().unwrap();
        let layout = desktop.layout().unwrap();
        let known = known(&layout, screen());
        let mut corner = POINT::default();
        _ = unsafe { ClientToScreen(desktop.window().unwrap(), &mut corner) };
        assert_eq!(corner, live::corner());
        for icon in known.icons.iter() {
            let picture = known.picture_of(icon, corner);
            let item = layout.items.iter().find(|item| item.path == icon.path).unwrap();
            assert_eq!(picture, desktop.picture(&item.id).unwrap());
            let middle = POINT { x: (picture.left + picture.right) / 2 - corner.x, y: (picture.top + picture.bottom) / 2 - corner.y };
            assert!(known.under(middle, &[]).is_some_and(|found| found.path == icon.path));
            assert!(known.under(middle, std::slice::from_ref(&icon.path)).is_none());
        }
        let areas: Vec<_> = known.icons.iter().map(|icon| known.picture_of(icon, corner)).collect();
        for _ in 0..3 {
            let begun = Instant::now();
            let pictures = shell::drawn_icons(&areas).unwrap();
            let drawn = pictures.iter().filter(|p| p.pixels.chunks_exact(4).any(|p| p[3] > 0) && p.pixels.chunks_exact(4).any(|p| p[3] < 255)).count();
            println!("{} icons, {drawn} of them pictures with clear parts, in {:?}", areas.len(), begun.elapsed());
        }
    }

    /// Checks 16 and 17, and 18 and 19 on what is really there. Prints no names.
    #[test]
    #[ignore = "asks Explorer"]
    fn the_real_desktop_can_be_read_and_spread() {
        let _com = Com::start().unwrap();
        let layout = Desktop::open().unwrap().layout().unwrap();
        assert!(layout.icon_size > 0 && !layout.items.is_empty());
        let text = layout.format();
        assert!(Layout::parse(&text).unwrap().format() == text);
        let large = grid::spread(&layout, screen().cx);
        let mut all: Vec<_> = large.items.iter().map(|i| (i.at.x, i.at.y)).collect();
        assert!(all.iter().all(|p| p.0 >= 0 && p.0 + large.icon_size <= screen().cx));
        all.sort();
        all.dedup();
        assert_eq!(all.len(), large.items.len());
    }
}
