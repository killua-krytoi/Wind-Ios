//! What happens on the desktop while icons are held and dropped, as on iOS (SPEC 26, 27): they fly, one dropped on another makes a folder of
//! both, a folder takes them in, and one with a single thing left turns into that.
//!
//! Explorer would start the program that something is dropped on, and draws its own pale picture at the mouse. So a window of ours, not to be
//! seen, lies over the whole desktop as long as icons are held, and another one on the icon under the mouse. What the mouse is over tells the
//! question that watches the drag ([`crate::desk`]). UI thread.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{COLORREF, HWND, POINT, POINTL, RECT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IDataObject};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{CLSID_DragDropHelper, IDropTargetHelper, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Ref, Result, implement};

use crate::backdrop::Backdrops;
use crate::desk::Desk;
use crate::flight::{Flight, HandingOver, Icon, MOST, rect};
use crate::gfx::{Canvas, Dib, Gfx, Picture, Rect, Sprite};
use crate::place::Place;
use crate::store::same;
use crate::style::Style;
use crate::ui::{self, Handler, Message, Spring};
use crate::veil::{Hidden, cloak};
use crate::widget::{self, live};
use crate::{explorer, folder, shell, tile, tiles};

/// What dropping something on an icon does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Use {
    /// Both go into a new folder.
    Make,
    /// It is a folder and takes them in.
    TakeIn,
    /// Nothing: an iOS folder does not go into another. Explorer would open the program with it.
    Refuse,
}

/// None leaves it to Explorer. The recycle bin has no path. Explorer would open what is held with a program it is dropped on, and still
/// does that with Ctrl.
pub fn use_of(held: &[PathBuf], target: &Path) -> Option<Use> {
    let is_file = |path: &Path| path.is_absolute() && path.is_file();
    if held.is_empty() || !held.iter().all(|path| path.is_absolute() && path.exists()) {
        return None;
    }
    if held.iter().any(|path| folder::is_ours(path)) {
        return is_file(target).then_some(Use::Refuse);
    }
    if target.is_absolute() && target.is_dir() {
        let is_there = held.iter().any(|path| same(path, target) || path.parent().is_some_and(|folder| same(folder, target)));
        return (!is_there).then_some(Use::TakeIn);
    }
    is_file(target).then_some(Use::Make)
}

/// What a drag has come to.
pub enum Over {
    /// These are held, seized at this point; `hidden` hides them on the desktop.
    Held { icons: Vec<Icon>, grabbed: POINT, hidden: Hidden },
    /// There is nothing to fly: Explorer draws them as ever.
    Plain,
    /// An icon that has a use for them.
    Icon { target: Icon, what: Use, held: Vec<PathBuf> },
    /// The free desktop.
    Free,
    /// A window of ours, such as a widget.
    Own,
    /// Something that sees to it by itself: a program, the recycle bin.
    Elsewhere,
    /// The user has thought better of it.
    Cancelled,
    /// Dropped on the free desktop; these are their places now. `wait`: the files are not there yet, that comes with `Settled`.
    Landed { places: Vec<(PathBuf, RECT)>, hidden: Hidden, wait: bool },
    /// What was waited for lies in its place, or it did not work.
    Settled(Option<(PathBuf, RECT)>),
    /// The button is up.
    End,
}

/// So long, in seconds, something may be held over an icon without anything to be seen: it only passes.
const PASSING: f32 = 0.08;

/// How much wider the glass gets than the icon, on each side.
const WIDER: f32 = 0.11;

fn margin(icon: RECT) -> i32 {
    ((icon.right - icon.left) as f32 * WIDER * 1.3) as i32 + 2 // the spring goes a little beyond
}

/// The window, on the screen.
fn around(icon: RECT) -> RECT {
    let by = margin(icon);
    RECT { left: icon.left - by, top: icon.top - by, right: icon.right + by, bottom: icon.bottom + by }
}

/// The windows that lie over the desktop while icons are held. What is under them counts, not they.
static COVERS: Mutex<Vec<isize>> = Mutex::new(vec![]);

pub fn is_cover(window: HWND) -> bool {
    COVERS.lock().unwrap().contains(&(window.0 as isize))
}

fn no_longer_covers(window: HWND) {
    COVERS.lock().unwrap().retain(|cover| *cover != window.0 as isize);
}

thread_local!(static COMBINER: RefCell<Weak<Combiner>> = const { RefCell::new(Weak::new()) });

/// Keeps Explorer from knowing that something is held over its desktop. What is dropped on it is seen to by the desk.
struct Cover(HWND);

impl Handler for Cover {
    fn message(&self, message: &Message) -> Option<isize> {
        if message.kind == WM_DESTROY {
            unsafe { _ = RevokeDragDrop(self.0) };
            no_longer_covers(self.0);
        }
        None
    }
}

impl Cover {
    fn new() -> Result<Rc<Self>> {
        let corner = live::corner();
        let size = crate::desk::screen();
        let area = RECT { left: corner.x, top: corner.y, right: corner.x + size.cx, bottom: corner.y + size.cy };
        let look = ui::Look { style: WS_POPUP, extended: WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, owner: live::owner()?, area, ..Default::default() };
        let cover = ui::window(&look, |window| Ok(Self(window)))?;
        let target: IDropTarget = Target { overlay: Weak::new(), cover: Rc::downgrade(&cover), helper: None }.into();
        // Not to be seen, but there for the mouse.
        if let Err(error) = unsafe { SetLayeredWindowAttributes(cover.0, COLORREF(0), 1, LWA_ALPHA).and_then(|_| RegisterDragDrop(cover.0, &target)) } {
            cover.close();
            return Err(error);
        }
        COVERS.lock().unwrap().push(cover.0.0 as isize);
        live::show(cover.0, false); // under the widgets, which take things in by themselves
        Ok(cover)
    }

    fn show(&self, on: bool) {
        if on { live::show(self.0, false) } else { unsafe { _ = ShowWindow(self.0, SW_HIDE) } }
    }

    fn close(&self) {
        unsafe { _ = DestroyWindow(self.0) };
    }
}

pub struct Combiner {
    place: Arc<Place>,
    gfx: Rc<Gfx>,
    desk: Rc<Desk>,
    cover: RefCell<Weak<Cover>>,
    /// What is held, or was a moment ago.
    flight: RefCell<Option<Rc<Flight>>>,
    /// The mouse is over a window of ours that is no overlay: a widget.
    is_own: Cell<bool>,
    /// Where in a panel what is held would go, on the screen. The panel lets the icons go when it draws them itself.
    host: RefCell<Vec<RECT>>,
    /// Over the icon under the mouse.
    current: RefCell<Weak<Overlay>>,
    /// Folders on their way to becoming what is left in them.
    dissolving: RefCell<Vec<PathBuf>>,
}

impl Combiner {
    pub fn new(place: Arc<Place>, gfx: Rc<Gfx>, desk: Rc<Desk>) -> Rc<Self> {
        let combiner = Rc::new(Self { place, gfx, desk, cover: RefCell::default(), flight: RefCell::default(), is_own: Cell::default(), host: RefCell::default(), current: RefCell::default(), dissolving: RefCell::default() });
        COMBINER.set(Rc::downgrade(&combiner));
        combiner
    }

    /// Passes on, from any thread, what a drag comes to.
    pub fn listener() -> impl Fn(Over) + Clone + Send + 'static {
        let remote = ui::remote();
        move |over| {
            remote.post(move || {
                let combiner = COMBINER.with_borrow(Weak::upgrade);
                _ = combiner.map(|combiner| combiner.over(over));
            })
        }
    }

    /// Whether held icons will fly: only in our own grid, as nobody but Explorer knows where it puts small ones. Asked at every click,
    /// so nothing begins before [`Over::Held`].
    pub fn can_fly(&self) -> bool {
        ui::animations_are_on() && self.desk.known().is_some()
    }

    fn cover(&self) -> Result<()> {
        self.uncover();
        self.cover.replace(Rc::downgrade(&Cover::new()?));
        Ok(())
    }

    fn uncover(&self) {
        let cover = self.cover.borrow().upgrade();
        _ = cover.map(|cover| cover.close());
    }

    /// The button is up, but Windows tells the window under the mouse only now. If that were gone, Explorer would get the drop.
    fn uncover_soon(&self) {
        let cover = self.cover.borrow().clone();
        ui::spawn(async move {
            ui::sleep(300).await;
            Ok(_ = cover.upgrade().map(|cover| cover.close()))
        });
    }

    fn uncover_for(&self, others: bool) {
        let cover = self.cover.borrow().upgrade();
        _ = cover.map(|cover| cover.show(!others));
    }

    /// Whether an icon may be hidden on the desktop.
    pub fn is_at_work(&self) -> bool {
        let veil = self.desk.veil();
        !veil.is_whole() || !veil.is_told(veil.now())
    }

    /// Icons under a widget that has grown fly to the nearest free cells.
    pub async fn make_room(self: Rc<Self>) {
        let way = self.desk.in_the_way();
        if way.is_empty() {
            return;
        }
        let flight = if ui::animations_are_on() && way.len() <= MOST { self.send(&way).await } else { None };
        _ = self.desk.clone().make_room().await; // if it does not work the next remembering does it
        if let Some(flight) = flight {
            flight.until_it_has_arrived().await;
            flight.may_go();
        }
    }

    /// Lets pictures of icons set off, and hides the icons themselves here and there.
    async fn send(&self, way: &[(PathBuf, RECT, RECT)]) -> Option<Rc<Flight>> {
        let areas: Vec<_> = way.iter().map(|icon| icon.1).collect();
        let (asked, veil) = (areas.clone(), self.desk.veil());
        let pictures = explorer::ask(move || shell::drawn_icons(&asked)).await.ok()?;
        let icons = way.iter().zip(pictures).map(|(icon, picture)| Icon { path: icon.0.clone(), area: icon.1, picture }).collect();
        let flight = Flight::take_up(&self.gfx, icons, POINT::default(), veil.hide(areas), veil.clone()).ok()?;
        let places: Vec<_> = way.iter().map(|icon| (icon.0.clone(), icon.2)).collect();
        flight.land(&places, veil.hide(places.iter().map(|place| place.1).collect()), true);
        for _ in 0..30 {
            ui::sleep(10).await;
            if veil.is_told(veil.now()) {
                break;
            }
        }
        Some(flight)
    }

    pub fn flight(&self) -> Option<Rc<Flight>> {
        self.flight.borrow().clone()
    }

    /// A panel says where what is held goes if it is let go now; nowhere if there are none.
    pub fn set_host(&self, places: Vec<RECT>) {
        self.host.replace(places);
    }

    /// Lets held icons go there. Not for ever, if the panel is gone.
    fn go_to_host(&self, held: Rc<Flight>, places: Vec<RECT>) {
        held.go_to(&places);
        ui::spawn(async move {
            ui::sleep(5000).await;
            held.finish();
            Ok(())
        });
    }

    pub fn over(self: &Rc<Self>, over: Over) {
        let (flight, current) = (self.flight(), self.current.borrow().upgrade());
        let held = flight.clone().filter(|flight| flight.is_held());
        if !matches!(over, Over::Held { .. } | Over::Plain) {
            _ = current.map(|overlay| overlay.leave());
        }
        let is_welcome = matches!(over, Over::Icon { .. } | Over::Own);
        let was_own = self.is_own.replace(matches!(over, Over::Own));
        if let Some(held) = held.as_ref().filter(|_| matches!(over, Over::Icon { .. } | Over::Free | Over::Own | Over::Elsewhere)) {
            held.surround(matches!(over, Over::Elsewhere), is_welcome);
        }
        match over {
            Over::Held { icons, grabbed, hidden } => {
                if self.cover().is_err() {
                    return;
                }
                let veil = self.desk.veil();
                match Flight::take_up(&self.gfx, icons, grabbed, hidden, veil) {
                    Ok(flight) => _ = self.flight.replace(Some(flight)),
                    Err(_) => self.uncover(),
                }
            }
            Over::Plain => self.uncover(),
            Over::Icon { target, what, held } => {
                let kind = if what == Use::Make { Kind::Make } else { Kind::TakeIn };
                // Without the window nobody or Explorer gets the drop, as before there was this.
                if let Ok(overlay) = self.overlay(target.path, target.area, kind, held, None, Some(target.picture)) {
                    self.current.replace(Rc::downgrade(&overlay));
                }
                self.uncover_for(false); // last: whoever is put at the bottom last lies lowest
            }
            Over::Free | Over::Own => self.uncover_for(false),
            Over::Elsewhere => self.uncover_for(true),
            Over::Cancelled => {
                self.uncover_soon();
                let host = self.host.take();
                match held {
                    Some(held) if !host.is_empty() => self.go_to_host(held, host),
                    held => _ = held.map(|held| held.go_home()),
                }
            }
            Over::Landed { places, hidden, wait } => {
                self.uncover_soon();
                _ = held.map(|held| held.land(&places, hidden, wait));
            }
            Over::Settled(landed) => {
                let (Some(flight), desk) = (flight, self.desk.clone()) else { return };
                ui::spawn(async move {
                    if let Some((item, picture)) = landed {
                        flight.until_it_has_arrived().await; // it covers what Explorer draws meanwhile
                        desk.until_drawn(item, picture).await;
                    }
                    flight.may_go();
                    Ok(())
                });
            }
            Over::End => {
                self.uncover_soon();
                let Some(held) = held else { return };
                if held.is_elsewhere() {
                    held.finish();
                    return;
                }
                if was_own {
                    let host = self.host.take();
                    if host.is_empty() { held.sink() } else { self.go_to_host(held, host) }
                    return;
                }
                let combiner = Rc::downgrade(self);
                ui::spawn(async move {
                    // The drop on a window of ours is on its way.
                    ui::sleep(300).await;
                    let is_mine = combiner.upgrade().and_then(|combiner| combiner.flight()).is_some_and(|flight| Rc::ptr_eq(&flight, &held));
                    if is_mine && held.is_held() {
                        held.go_home();
                    }
                    Ok(())
                });
            }
        }
    }

    /// As if something in a folder were seized at `from` and dropped on the free cell with this picture.
    #[cfg(feature = "demo")]
    pub async fn take_out_now(self: Rc<Self>, item: PathBuf, from: RECT, to: (RECT, POINT)) -> Result<()> {
        let picture = picture_of(&self.place, &item, from.right - from.left).ok_or(windows::Win32::Foundation::ERROR_INVALID_DATA)?;
        let grabbed = POINT { x: from.left + 36, y: from.top + 36 };
        self.over(Over::Held { icons: vec![Icon { path: item.clone(), area: from, picture }], grabbed, hidden: self.desk.veil().hide(vec![]) });
        ui::sleep(400).await;
        self.over(Over::Landed { places: vec![(item.clone(), to.0)], hidden: self.desk.veil().hide(vec![to.0]), wait: true });
        self.over(Over::End);
        let me = self.clone();
        self.desk.clone().place_guest(item, to.0, to.1, move |over| me.over(over)).await
    }

    /// As if something were let go in the middle of the icon under the mouse.
    #[cfg(feature = "demo")]
    pub fn drop_now(&self) {
        let overlay = self.current.borrow().upgrade();
        if let Some(overlay) = overlay {
            let at = POINTL { x: (overlay.icon.left + overlay.icon.right) / 2, y: (overlay.icon.top + overlay.icon.bottom) / 2 };
            overlay.dropped(&at);
        }
    }

    /// The glass of an empty folder where the icon of something is.
    fn plate(&self, target: &Path, icon: RECT) -> impl Future<Output = Option<Picture>> + use<> {
        let (place, target) = (self.place.clone(), target.to_owned());
        ui::work(move || {
            let style = Style::load(&place);
            let backdrop = Backdrops::load(&place).of(&style, &target.to_string_lossy());
            tile::folder(&Gfx::new().ok()?, larger(icon), &[], style.density as f32, style.dark_glass(), backdrop).ok()
        })
    }

    /// A window of ours over an icon. It takes drops at once, but nothing changes to the eye for those that only pass.
    fn overlay(self: &Rc<Self>, target: PathBuf, icon: RECT, kind: Kind, held: Vec<PathBuf>, plate: Option<Picture>, sign: Option<Picture>) -> Result<Rc<Overlay>> {
        let area = around(icon);
        let takes = matches!(kind, Kind::Make | Kind::TakeIn);
        let mut extended = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        if !takes {
            extended |= WS_EX_TRANSPARENT;
        }
        let mut dib = Dib::new((area.right - area.left) as usize, (area.bottom - area.top) as usize)?;
        let mut drawing = Drawing::new(&self.gfx, kind, icon, plate, sign)?;
        let (at, state) = (self.desk.known().and_then(|known| known.place_of(&target)), Cell::new(if takes { State::Hovered } else { State::Dropped }));
        let look = ui::Look { style: WS_POPUP, extended, owner: live::owner()?, area, ..Default::default() };
        // What is to be seen is in a window of its own: that comes and goes with the icon, the other one takes drops all the time.
        let shown = ui::window(&ui::Look { extended: extended | WS_EX_TRANSPARENT, ..look }, |window| Ok(Shown(window)))?;
        cloak(shown.0, true);
        let overlay = ui::window(&look, |window| {
            Ok(Overlay { window, shown: shown.0, rests: Cell::default(), is_seen: Cell::default(), kind, icon, target, held, at, combiner: Rc::downgrade(self), state, slot: Cell::default(), plate: Cell::default(), folder: Cell::default(), flight: RefCell::default() })
        })?;
        let mut motion = Motion::new(kind);
        let mut begin = || {
            drawing.show(&mut dib, overlay.window, area, takes)?; // empty, and stays so
            drawing.show(&mut dib, overlay.shown, area, false)?;
            if !takes {
                return Ok(());
            }
            COVERS.lock().unwrap().push(overlay.window.0 as isize);
            // Explorer's picture at the mouse, if there is none of ours.
            let helper = if self.flight().is_some_and(|flight| flight.is_held()) { None } else { unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }.ok() };
            let target: IDropTarget = Target { overlay: Rc::downgrade(&overlay), cover: Weak::new(), helper }.into();
            unsafe { RegisterDragDrop(overlay.window, &target) }
        };
        if let Err(error) = begin() {
            overlay.close();
            return Err(error);
        }
        live::show(overlay.window, false);
        live::show(overlay.shown, false);
        let (weak, veil, combiner) = (Rc::downgrade(&overlay), self.desk.veil(), Rc::downgrade(self));
        let (mut waited, mut frames, mut leaving) = (0.0, 0, None::<HandingOver>);
        let (mut hidden, mut begun) = (None, None);
        ui::every_frame(move |seconds| {
            let Some(overlay) = weak.upgrade() else { return false }; // closed by whoever it was
            waited += seconds;
            if frames == 0 {
                if takes && !(waited > PASSING && overlay.state.get() == State::Hovered) && overlay.state.get() != State::Dropped {
                    motion.step(overlay.state.get(), seconds, true);
                    if motion.is_over(overlay.state.get()) {
                        overlay.close();
                        return false;
                    }
                    return true;
                }
                motion = Motion::new(kind);
                if kind == Kind::Make && let Some(combiner) = combiner.upgrade() {
                    let (plate, overlay) = (combiner.plate(&overlay.target, icon), weak.clone());
                    ui::spawn(async move {
                        let plate = plate.await;
                        Ok(_ = overlay.upgrade().map(|overlay| overlay.plate.set(plate)))
                    });
                }
            }
            frames += 1;
            if frames == 2 {
                hidden = Some(veil.stand_in(icon, overlay.shown));
                begun = Some((veil.now(), waited));
            }
            if let Some((change, since)) = begun
                && !overlay.is_seen.get()
            {
                overlay.is_seen.set(veil.is_told(change) || waited - since > 0.5);
            }
            if let Some(leaving) = &mut leaving {
                let is_over = leaving.step(seconds);
                if is_over {
                    overlay.close();
                }
                return !is_over;
            }
            if let Some(plate) = overlay.plate.take() {
                drawing.plate = drawing.canvas.sprite(plate).ok();
            }
            if let Some(folder) = overlay.folder.take() {
                drawing.folder = drawing.canvas.sprite(folder).ok();
            }
            let has_arrived = overlay.flight.borrow().as_ref().is_none_or(|flight| flight.has_arrived());
            let given = overlay.flight.borrow().as_ref().map(|flight| flight.give()).unwrap_or_default();
            let is_new = !given.is_empty();
            for (picture, at) in given {
                if let Ok(sprite) = drawing.canvas.sprite(picture) {
                    drawing.inside.push((sprite, at.offset(-area.left as f32, -area.top as f32)));
                }
            }
            if overlay.state.get() == State::Leaving {
                drawing.inside.clear(); // refused: they fly home by themselves
            }
            // Under its cloak it must not move on from the picture that is there already, and Explorer may be slow to lift that.
            let seconds = if overlay.is_seen.get() { seconds } else { 0.0 };
            if motion.step(overlay.state.get(), seconds, has_arrived) || is_new {
                _ = drawing.draw(&motion, overlay.slot.get()).and_then(|_| drawing.show(&mut dib, overlay.shown, area, false));
            }
            overlay.rests.set(motion.rests());
            if motion.is_over(overlay.state.get()) {
                _ = overlay.flight.take().map(|flight| flight.finish());
                veil.hand_over(hidden.take().into_iter().collect(), [overlay.shown]); // the desktop draws its own again
                leaving = Some(HandingOver::new(veil.clone()));
            }
            true
        });
        Ok(overlay)
    }

    /// What was let go on an overlay goes into a folder, and the icon becomes that.
    async fn combine(self: Rc<Self>, overlay: Rc<Overlay>) -> Result<()> {
        let flight = self.flight.take().filter(|flight| flight.is_held());
        let (kind, target, held) = (overlay.kind, overlay.target.clone(), overlay.held.clone());
        let size = overlay.icon.right - overlay.icon.left;
        // At once: the way there takes as long as the files do.
        let slots = {
            let (target, held) = (target.clone(), held.clone());
            ui::work(move || folder::slots(if kind == Kind::Make { None } else { Some(&target) }, &if kind == Kind::Make { [vec![target.clone()], held].concat() } else { held })).await
        };
        let slot = |path: &Path| slots.iter().find(|slot| same(&slot.0, path)).map(|slot| tile::slot(size as usize, slot.1));
        overlay.slot.set(slot(&target).unwrap_or_default());
        if let Some(flight) = &flight {
            let (x, y) = (overlay.icon.left as f32, overlay.icon.top as f32);
            flight.go_into(|path| slot(path).map(|slot| slot.offset(x, y)), rect(overlay.icon).center());
        }
        overlay.flight.replace(flight.clone());

        self.desk.no_child().await; // it may be about to replace one of them
        let place = self.place.clone();
        let (into, files) = (target.clone(), held.clone());
        let made = ui::work(move || {
            let gfx = Gfx::new()?;
            // Windows may ask for an administrator. Our window is no owner for that: it lies below all others.
            let folder = match kind {
                Kind::Make => folder::combine(&place, &gfx, &[vec![into], files].concat(), |items, folder| widget::move_into(HWND::default(), items, folder, false))?,
                _ => folder::take_in(&place, &gfx, &into, &files, |items, folder| widget::move_into(HWND::default(), items, folder, true))?.then_some(into),
            };
            Ok(folder.map(|folder| {
                let picture = if folder::is_ours(&folder) { picture_of(&place, &folder, size) } else { None };
                (folder, picture)
            }))
        });
        // Meanwhile nothing is remembered and no child draws the half-made folder.
        let made: Result<_> = self.desk.clone().while_files_change(made).await;
        let Ok(Some((folder, picture))) = made else {
            overlay.flight.take();
            _ = flight.map(|flight| flight.go_home());
            overlay.state.set(State::Leaving);
            return made.map(|_| ());
        };
        overlay.folder.set(picture);
        overlay.state.set(State::Made);
        let gone = std::iter::once(&target).chain(&held).filter(|file| !file.exists()).cloned().collect();
        // If the first one was refused it still lies there. A folder that takes something in stays where it is.
        let place = (kind == Kind::Make && !target.exists()).then_some((overlay.icon, overlay.at));
        let done = self.desk.clone().bring(folder.clone(), gone, place).await;
        overlay.until_it_rests().await;
        self.desk.clone().until_drawn(folder.clone(), overlay.icon).await;
        overlay.state.set(State::Placed);
        // Explorer does not answer, but the folder must not stay hidden.
        if done.is_err() && kind == Kind::Make { ui::work(move || folder::show(&folder)).await } else { Ok(()) }
    }

    /// A new, empty folder at a point of the screen, or `None` if there is no grid to put it into.
    pub async fn create(self: Rc<Self>, near: POINT) -> Result<Option<PathBuf>> {
        let Some((at, icon)) = self.desk.free_place(near) else { return Ok(None) };
        let (place, size) = (self.place.clone(), icon.right - icon.left);
        let (folder, picture) = ui::work(move || -> Result<_> {
            let gfx = Gfx::new()?;
            let folder = folder::create_hidden(&place, &gfx)?;
            let picture = picture_of(&place, &folder, size);
            Ok((folder, picture))
        })
        .await?;
        let overlay = self.overlay(folder.clone(), icon, Kind::Appear, vec![], None, picture).ok().filter(|_| ui::animations_are_on());
        let done = self.desk.clone().bring(folder.clone(), vec![], Some((icon, Some(at)))).await;
        if let Some(overlay) = &overlay {
            overlay.until_it_rests().await;
            self.desk.clone().until_drawn(folder.clone(), icon).await;
        }
        _ = overlay.map(|overlay| overlay.state.set(State::Placed));
        if done.is_err() {
            let folder = folder.clone();
            ui::work(move || folder::show(&folder)).await?;
        }
        Ok(Some(folder))
    }

    /// Folders in which there was more and only one thing or none is left become that thing, or go. `named` as for `App::update_folders`.
    /// Each waits until `is_busy` says no: it may be open, or something is held.
    ///
    /// Gives those that are at it now: their icons need no child to draw them once more.
    pub async fn dissolve_leftovers(self: Rc<Self>, named: Vec<PathBuf>, is_busy: impl Fn(&Path) -> bool + Clone + 'static) -> Vec<PathBuf> {
        let place = self.place.clone();
        for folder in ui::work(move || folder::leftovers(&place, &named)).await {
            if self.dissolving.borrow().iter().any(|other| same(other, &folder)) {
                continue;
            }
            self.dissolving.borrow_mut().push(folder.clone());
            let (combiner, is_busy) = (self.clone(), is_busy.clone());
            ui::spawn(async move {
                // One thing after the other: what was taken out may still be on its way down.
                while is_busy(&folder) || combiner.flight().is_some_and(|flight| !flight.is_over()) {
                    ui::sleep(60).await;
                }
                _ = combiner.dissolve(&folder).await; // the next change in it tries again
                combiner.dissolving.borrow_mut().retain(|other| !same(other, &folder));
                Ok(())
            });
        }
        self.dissolving.borrow().clone()
    }

    async fn dissolve(self: &Rc<Self>, folder: &Path) -> Result<()> {
        self.desk.no_child().await;
        let spot = self.desk.clone().where_is(folder).await;
        let overlay = match spot {
            Some((icon, _)) if ui::animations_are_on() => {
                let (place, asked, size) = (self.place.clone(), folder.to_owned(), icon.right - icon.left);
                let (sign, whole) = ui::work(move || {
                    let item = folder::items(&asked).ok().and_then(|mut items| items.pop());
                    (item.and_then(|item| picture_of(&place, &item, size)), picture_of(&place, &asked, size))
                })
                .await;
                let plate = self.plate(folder, icon).await;
                let overlay = self.overlay(folder.to_owned(), icon, Kind::Split, vec![], plate, sign).ok();
                _ = overlay.as_ref().map(|overlay| overlay.folder.set(whole));
                overlay
            }
            _ => None,
        };
        // What comes out is not to be seen before it is in its place.
        let only = self.desk.only_known();
        if let Some(overlay) = &overlay {
            overlay.until(|overlay| overlay.is_seen.get()).await; // Explorer is slow to do anything while it hears of files
        }
        let (place, asked) = (self.place.clone(), folder.to_owned());
        let left = self.desk.clone().while_files_change(ui::work(move || folder::dissolve(&place, &asked))).await;
        if let Ok(left) = &left {
            let done = match left {
                Some(item) => {
                    let done = self.desk.clone().bring(item.clone(), vec![folder.to_owned()], spot).await;
                    if let (Some((icon, _)), Some(overlay)) = (spot, &overlay) {
                        overlay.until_it_rests().await;
                        self.desk.clone().until_drawn(item.clone(), icon).await;
                    }
                    done
                }
                None => self.desk.clone().forget(vec![folder.to_owned()]).await,
            };
            _ = done; // it lies on the desktop in any case
        }
        drop(only);
        _ = overlay.map(|overlay| overlay.state.set(if left.is_ok() { State::Placed } else { State::Leaving }));
        left.map(|_| ())
    }
}

/// The icon of something exactly as the desktop will draw it. Icons of ours are asked for by their file: of the thing itself the shell may still
/// know the former one. Loaded and scaled by ourselves they are a little different, which shows when one takes the place of the other.
pub fn picture_of(place: &Place, path: &Path, size: i32) -> Option<Picture> {
    let ours = if folder::is_ours(path) { folder::icon_of(path) } else { tiles::file_of(place, path) };
    let icon = ours.and_then(|file| shell::image(file, size, SIIGBF_ICONONLY).ok());
    icon.or_else(|| shell::image(path, size, SIIGBF_RESIZETOFIT).ok()).map(|image| image.premultiplied())
}

/// Pictures are drawn as large as they get.
fn larger(icon: RECT) -> usize {
    ((icon.right - icon.left).max(16) as f32 * (1.0 + 2.0 * WIDER)) as usize
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// An icon that becomes a folder.
    Make,
    TakeIn,
    /// A folder that becomes the one thing in it.
    Split,
    /// A new folder.
    Appear,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Hovered,
    Leaving,
    /// Let go here; the files are on their way.
    Dropped,
    Made,
    /// The desktop has it in its place.
    Placed,
}

/// The window over an icon.
struct Overlay {
    window: HWND,
    /// Lies on the same place and shows what becomes of the icon.
    shown: HWND,
    /// Nothing moves in it for the moment.
    rests: Cell<bool>,
    /// It is on the screen, instead of the icon.
    is_seen: Cell<bool>,
    kind: Kind,
    icon: RECT,
    target: PathBuf,
    held: Vec<PathBuf>,
    /// The place of the icon in the grid of large icons.
    at: Option<POINT>,
    combiner: Weak<Combiner>,
    state: Cell<State>,
    /// Where the icon goes in the new folder, counted from its own corner.
    slot: Cell<Rect>,
    /// The glass and the finished folder, until the next frame takes them.
    plate: Cell<Option<Picture>>,
    folder: Cell<Option<Picture>>,
    /// What was dropped here.
    flight: RefCell<Option<Rc<Flight>>>,
}

impl Overlay {
    /// The button may already be up and the drop on its way, so the window stays for a moment: [`Motion::is_over`].
    fn leave(&self) {
        if self.state.get() == State::Hovered {
            self.state.set(State::Leaving);
        }
    }

    fn dropped(self: Rc<Self>, at: &POINTL) {
        let is_inside = (self.icon.left..self.icon.right).contains(&at.x) && (self.icon.top..self.icon.bottom).contains(&at.y);
        if let Some(combiner) = self.combiner.upgrade()
            && is_inside
            && matches!(self.state.get(), State::Hovered | State::Leaving)
        {
            self.state.set(State::Dropped);
            ui::spawn(combiner.combine(self));
        }
    }

    fn close(&self) {
        unsafe { _ = DestroyWindow(self.window) };
    }

    /// Until the picture is that of the new icon. Not for ever.
    async fn until_it_rests(&self) {
        self.until(|overlay| overlay.rests.get()).await;
    }

    async fn until(&self, is_so: impl Fn(&Self) -> bool) {
        for _ in 0..60 {
            if is_so(self) {
                return;
            }
            ui::sleep(16).await;
        }
    }
}

struct Shown(HWND);

impl Handler for Shown {
    fn message(&self, _message: &Message) -> Option<isize> {
        None
    }
}

impl Handler for Overlay {
    fn message(&self, message: &Message) -> Option<isize> {
        if message.kind == WM_DESTROY {
            unsafe {
                _ = RevokeDragDrop(self.window);
                _ = DestroyWindow(self.shown);
            }
            no_longer_covers(self.window);
        }
        None
    }
}

/// Takes what is let go on the window. Not agile: COM brings every call to the UI thread.
#[implement(IDropTarget, Agile = false)]
struct Target {
    /// What it belongs to: one of the two.
    overlay: Weak<Overlay>,
    cover: Weak<Cover>,
    /// Draws the held icons at the mouse, which every window has to see to by itself.
    helper: Option<IDropTargetHelper>,
}

// SAFETY: it is made on the UI thread, called there, and let go there by RevokeDragDrop.
unsafe impl Send for Target {}
unsafe impl Sync for Target {}

fn point(at: &POINTL) -> POINT {
    POINT { x: at.x, y: at.y }
}

/// Explorer waits in each of these calls, so nothing here may take time.
impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // SAFETY: OLE gives a place for the answer, here and below.
        let effect = unsafe { &mut *effect };
        *effect &= DROPEFFECT_MOVE;
        if let (Some(helper), Some(overlay)) = (&self.helper, self.overlay.upgrade()) {
            unsafe { _ = helper.DragEnter(overlay.window, data.as_ref(), &point(at), *effect) };
        }
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let effect = unsafe { &mut *effect };
        *effect &= DROPEFFECT_MOVE;
        if let Some(helper) = &self.helper {
            unsafe { _ = helper.DragOver(&point(at), *effect) };
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        if let Some(helper) = &self.helper {
            unsafe { _ = helper.DragLeave() };
        }
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // "Moved" would tell Explorer to delete the files.
        unsafe { *effect = DROPEFFECT_NONE };
        if let Some(helper) = &self.helper {
            unsafe { _ = helper.Drop(data.as_ref(), &point(at), DROPEFFECT_MOVE) };
        }
        if let Some(overlay) = self.overlay.upgrade() {
            overlay.dropped(at);
        }
        let cover = self.cover.clone();
        ui::spawn(async move { Ok(_ = cover.upgrade().map(|cover| cover.close())) }); // its work is done, but not before Windows has its answer
        Ok(())
    }
}

// ---- how it looks

/// Each part on its own spring, from 0 to 1.
struct Motion {
    kind: Kind,
    /// How far the glass stands out.
    glass: Spring,
    /// How much of the icon has given way to the glass.
    small: Spring,
    /// How far the icon is on its way into the folder.
    tuck: Spring,
    /// How much of the finished folder is to be seen.
    folder: f32,
    /// How long it has been in this state, in seconds.
    state: Option<State>,
    age: f32,
}

impl Motion {
    fn new(kind: Kind) -> Self {
        let at = |at| Spring { at, speed: 0.0 };
        let (small, tuck) = match kind {
            Kind::Split => (1.0, 1.0),
            Kind::Appear => (1.0, 0.0),
            _ => (0.0, 0.0),
        };
        // A folder that dissolves begins as its own icon to the pixel, and only then as the parts of it.
        let folder = if kind == Kind::Split { 1.0 } else { 0.0 };
        Self { kind, glass: at(0.0), small: at(small), tuck: at(tuck), folder, state: None, age: 0.0 }
    }

    /// One frame; whether anything has moved. `has_arrived`: what was dropped here lies in the folder.
    fn step(&mut self, state: State, seconds: f32, has_arrived: bool) -> bool {
        const TURN: f32 = std::f32::consts::TAU;
        self.age = if self.state == Some(state) { self.age + seconds } else { 0.0 };
        self.state = Some(state);
        let before = (self.glass.at, self.small.at, self.tuck.at, self.folder);
        let (glass, small, tuck) = match (self.kind, state) {
            (Kind::Split | Kind::Appear, _) | (_, State::Leaving) => (0.0, 0.0, 0.0),
            (_, State::Hovered) => (1.0, 1.0, 0.0),
            (Kind::TakeIn, State::Dropped) => (1.0, 1.0, 1.0),
            (_, State::Dropped) => (0.35, 1.0, 1.0),
            (_, State::Made | State::Placed) => (if has_arrived { 0.0 } else { 0.35 }, 1.0, 1.0),
        };
        let shows_folder = matches!(self.kind, Kind::Make | Kind::TakeIn) && matches!(state, State::Made | State::Placed);
        if ui::animations_are_on() {
            self.glass.step(glass, TURN / 0.42, 0.7, seconds);
            self.small.step(small, TURN / 0.4, 0.9, seconds);
            self.tuck.step(tuck, TURN / 0.42, 0.9, seconds);
            for (spring, to) in [(&mut self.glass, glass), (&mut self.small, small), (&mut self.tuck, tuck)] {
                if (spring.at - to).abs() < 0.003 && spring.speed.abs() < 0.04 {
                    *spring = Spring { at: to, speed: 0.0 }; // pixel for pixel in the end, as the desktop draws it
                }
            }
            if shows_folder && has_arrived {
                self.folder = (self.folder + seconds / 0.16).min(1.0);
            } else if self.kind == Kind::Split {
                self.folder = (self.folder - seconds / 0.14).max(0.0);
            }
        } else {
            (self.glass.at, self.small.at, self.tuck.at) = (glass, small, tuck);
            self.folder = shows_folder as u8 as f32;
        }
        let apart = |a: f32, b: f32| (a - b).abs() > 0.0002;
        self.age == 0.0 || apart(self.glass.at, before.0) || apart(self.small.at, before.1) || apart(self.tuck.at, before.2) || apart(self.folder, before.3)
    }

    /// Whether it shows what will be there in the end.
    fn rests(&self) -> bool {
        let still = |spring: &Spring, at: f32| (spring.at - at).abs() < 0.004 && spring.speed.abs() < 0.05;
        match self.kind {
            Kind::Make | Kind::TakeIn => self.folder == 1.0 && still(&self.glass, 0.0),
            Kind::Split | Kind::Appear => self.folder == 0.0 && still(&self.small, 0.0) && still(&self.tuck, 0.0),
        }
    }

    /// Whether the window can go. Under it the desktop looks the same by then.
    fn is_over(&self, state: State) -> bool {
        let rests = |spring: &Spring| spring.at.abs() < 0.004 && spring.speed.abs() < 0.05;
        match (state, self.kind) {
            (State::Leaving, _) => self.age > 0.4 && rests(&self.glass) && rests(&self.small),
            (State::Placed, _) => self.rests(),
            _ => false,
        }
    }
}

struct Drawing {
    kind: Kind,
    /// What has come into the folder, in the window.
    inside: Vec<(Sprite, Rect)>,
    canvas: Canvas,
    plate: Option<Sprite>,
    sign: Option<Sprite>,
    folder: Option<Sprite>,
    icon: Rect,
}

impl Drawing {
    fn new(gfx: &Gfx, kind: Kind, icon: RECT, plate: Option<Picture>, sign: Option<Picture>) -> Result<Self> {
        let (area, by) = (around(icon), margin(icon));
        let canvas = gfx.canvas((area.right - area.left) as usize, (area.bottom - area.top) as usize)?;
        let sprite = |picture: Option<Picture>| picture.map(|picture| canvas.sprite(picture)).transpose();
        let icon = Rect::new(by as f32, by as f32, (icon.right - icon.left) as f32, (icon.bottom - icon.top) as f32);
        Ok(Self { kind, inside: vec![], plate: sprite(plate)?, sign: sprite(sign)?, folder: None, canvas, icon })
    }

    /// `slot`: where the icon ends in the folder, from the corner of the folder.
    fn draw(&self, motion: &Motion, slot: Rect) -> Result<()> {
        let (icon, small) = (self.icon, motion.small.at);
        let glass = icon.inflate(icon.w * WIDER * motion.glass.at);
        let slot = if self.kind == Kind::Split { tile::slot(icon.w as usize, 0) } else { slot };
        let sign = match self.kind {
            Kind::TakeIn => glass,
            Kind::Appear => icon.inflate(-icon.w * 0.3 * small),
            _ => icon.inflate(-icon.w * 0.16 * small).between(slot.offset(icon.x, icon.y), motion.tuck.at),
        };
        let shown = if self.kind == Kind::Appear { (1.0 - small).clamp(0.0, 1.0) } else { 1.0 };
        // Without a picture of the finished one nothing changes: a plain folder looks the same afterwards.
        let part = if self.folder.is_some() { motion.folder } else { 0.0 };
        let former = || self.canvas.draw(|canvas| {
            if let Some(plate) = &self.plate {
                canvas.image(plate, glass, small.clamp(0.0, 1.0))?;
            }
            if let Some(picture) = &self.sign {
                canvas.image(picture, sign, shown)?;
            }
            self.inside.iter().try_for_each(|(picture, at)| canvas.image(picture, *at, 1.0))
        });
        let finished = || self.canvas.draw(|canvas| self.folder.as_ref().map_or(Ok(()), |sprite| canvas.image(sprite, glass, 1.0)));
        if part == 0.0 || part == 1.0 {
            return if part == 0.0 { former() } else { finished() };
        }
        // Mixed pixel by pixel: one fading in over another that fades out lets the wallpaper through half way, which looks like blinking.
        former()?;
        let mut mixed = self.canvas.picture()?;
        finished()?;
        for (value, to) in mixed.pixels.iter_mut().zip(self.canvas.picture()?.pixels) {
            *value = (*value as f32 + (to as f32 - *value as f32) * part + 0.5) as u8;
        }
        self.canvas.draw(|canvas| canvas.place(&mixed))
    }

    fn show(&self, dib: &mut Dib, window: HWND, at: RECT, is_solid: bool) -> Result<()> {
        self.canvas.copy_to(dib)?;
        if is_solid {
            // Windows lets the mouse through where there is nothing at all.
            dib.pixels().chunks_exact_mut(4).filter(|pixel| pixel[3] == 0).for_each(|pixel| pixel[3] = 1);
        }
        dib.show(window, at.left, at.top, 1.0)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::tests::{keep, scene};
    use crate::place::TestFolder;
    use crate::shell::{Com, Link};

    const ICON: RECT = RECT { left: 300, top: 200, right: 372, bottom: 272 };

    fn link(path: PathBuf) -> PathBuf {
        let link = Link::new().unwrap();
        link.set_target(r"C:\Windows\regedit.exe").unwrap();
        link.save(&path).unwrap();
        path
    }

    #[test]
    fn files_and_plain_folders_go_into_ios_folders() {
        let _com = Com::start().unwrap();
        let folder = TestFolder::new();
        let (a, b) = (link(folder.join("a.lnk")), link(folder.join("b.lnk")));
        let [text, other] = ["c.txt", "d.ini"].map(|name| folder.join(name));
        std::fs::write(&text, "x").unwrap();
        std::fs::write(&other, "x").unwrap();
        let bin = PathBuf::from("::{645FF040-5081-101B-9F08-00AA002F954E}");
        let (plain, ours) = (folder.join("plain"), folder.join("ours"));
        [&plain, &ours].into_iter().for_each(|path| std::fs::create_dir(path).unwrap());
        folder::update(&folder.place(), &Gfx::new().unwrap(), &ours).unwrap();
        let what = |held: &[&PathBuf], target: &Path| use_of(&held.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>(), target);
        let makes = |held: &[&PathBuf], target: &Path| what(held, target) == Some(Use::Make);
        let other_folder = folder.join("other");
        std::fs::create_dir(&other_folder).unwrap();
        assert!(what(&[&a, &text], &other_folder) == Some(Use::TakeIn) && what(&[&a], &folder).is_none()); // it lies in there already
        assert!(what(&[&folder.to_path_buf()], &folder).is_none() && what(&[&bin], &folder).is_none());
        assert!(makes(&[&a], &b) && makes(&[&a], &text) && makes(&[&text], &other) && makes(&[&a, &text], &other));
        assert!(makes(&[&text], &a) && makes(&[&a, &text], &b)); // not opened with the program
        assert!(!makes(&[&a], &folder) && !makes(&[&a], &bin) && !makes(&[&bin], &a));
        assert!(makes(&[&plain], &a) && makes(&[&plain, &b], &text) && what(&[&plain], &ours) == Some(Use::TakeIn) && what(&[&plain], &plain).is_none());
        assert!(what(&[&ours], &a) == Some(Use::Refuse) && what(&[&b, &ours], &a) == Some(Use::Refuse) && what(&[&ours], &plain).is_none());
        assert!(!makes(&[], &a) && !makes(&[&a], &folder.join("gone.lnk")));
    }

    fn icon(path: &Path) -> Icon {
        Icon { path: path.to_owned(), area: ICON, picture: scene(72, 72, 0xF0) }
    }

    fn drop_at(target: &IDropTarget, x: i32, y: i32) {
        let mut effect = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        unsafe {
            target.DragEnter(None, Default::default(), POINTL { x, y }, &mut effect).unwrap();
            assert_eq!(effect, DROPEFFECT_MOVE);
            target.Drop(None, Default::default(), POINTL { x, y }, &mut effect).unwrap();
        }
        assert_eq!(effect, DROPEFFECT_NONE); // or Explorer would delete the files
    }

    async fn gone(overlay: &Weak<Overlay>) -> bool {
        for _ in 0..60 {
            if overlay.strong_count() == 0 {
                return true;
            }
            ui::sleep(50).await;
        }
        false
    }

    /// Whoever takes the drops has to lie above what covers everything. Two windows that nobody sees, for a moment and without the mouse.
    #[test]
    #[ignore = "shows windows on the desktop"]
    fn the_window_over_an_icon_lies_above_the_cover() {
        let window = |size: i32| unsafe {
            let extended = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let owner = shell::desktop_window().unwrap();
            let window = CreateWindowExW(extended, windows::core::w!("Static"), None, WS_POPUP, 0, 0, size, size, Some(owner), None, None, None).unwrap();
            SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA).unwrap();
            window
        };
        // As `live::show` does it, which shows nothing in tests.
        let show = |window| unsafe { SetWindowPos(window, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW).unwrap() };
        let above = |a: HWND, b: HWND| unsafe {
            let mut next = a;
            while let Ok(window) = GetWindow(next, GW_HWNDNEXT) {
                if window == b {
                    return true;
                }
                next = window;
            }
            false
        };
        let (cover, overlay) = (window(60), window(30));
        let desktop = shell::desktop_window().unwrap();
        show(cover);
        show(overlay);
        show(cover); // once more, as in `Combiner::over`
        assert!(above(overlay, cover) && above(cover, desktop));
        for window in [cover, overlay] {
            unsafe { DestroyWindow(window).unwrap() };
        }
    }

    #[test]
    #[ignore = "measures"]
    fn how_long_passing_an_icon_takes() {
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        ui::tests::run(async move {
            let a = link(place.desktop.join("a.lnk"));
            let combiner = Combiner::new(place.clone(), Rc::new(Gfx::new()?), Desk::new(place.clone()));
            for _ in 0..4 {
                let begun = std::time::Instant::now();
                combiner.over(Over::Icon { target: icon(&a), what: Use::Make, held: vec![] });
                println!("frame: an icon is passed in {:?}", begun.elapsed());
                ui::sleep(30).await;
            }
            Ok(())
        });
    }

    /// Drops as Explorer makes them, without a mouse and on windows that are never shown.
    #[test]
    fn a_drop_makes_a_folder_and_another_goes_into_it() {
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        ui::tests::run(async move {
            let (a, b, c) = (link(place.desktop.join("a.lnk")), link(place.desktop.join("b.lnk")), link(place.desktop.join("c.lnk")));
            let desk = Desk::new(place.clone());
            let combiner = Combiner::new(place.clone(), Rc::new(Gfx::new()?), desk.clone());
            let hold = |path: &Path| {
                combiner.over(Over::Held { icons: vec![icon(path)], grabbed: POINT { x: 310, y: 210 }, hidden: desk.veil().hide(vec![ICON]) });
                combiner.flight().unwrap()
            };
            let over = |target: &Path, what: Use, held: &[&PathBuf]| {
                combiner.over(Over::Icon { target: icon(target), what, held: held.iter().map(|p| p.to_path_buf()).collect() });
                let overlay = combiner.current.borrow().upgrade().unwrap();
                (IDropTarget::from(Target { overlay: Rc::downgrade(&overlay), cover: Weak::new(), helper: None }), Rc::downgrade(&overlay))
            };

            // On the free desktop the first window is there until Windows has said so.
            let cover = Cover::new()?;
            let target = IDropTarget::from(Target { overlay: Weak::new(), cover: Rc::downgrade(&cover), helper: None });
            assert!(is_cover(cover.0));
            let cover = Rc::downgrade(&{ cover });
            drop_at(&target, 5, 5);
            ui::sleep(50).await;
            assert!(cover.strong_count() == 0 && COVERS.lock().unwrap().is_empty());

            // Beside the icon, and never dropped: nothing happens, the windows go and the icon flies home.
            for is_dropped in [true, false] {
                let flight = hold(&b);
                let (target, overlay) = over(&a, Use::Make, &[&b]);
                if is_dropped {
                    drop_at(&target, ICON.left - 2, ICON.top + 5);
                }
                combiner.over(Over::End);
                assert!(gone(&overlay).await && COVERS.lock().unwrap().len() < 2 && place.desktop_folders().is_empty() && a.exists() && b.exists());
                ui::sleep(1200).await;
                assert!(!flight.is_held() && Rc::strong_count(&flight) == 2 && desk.veil().is_whole()); // ours and that of `combiner`
            }

            // The end of the drag is heard of first.
            hold(&b);
            let (target, overlay) = over(&a, Use::Make, &[&b]);
            combiner.over(Over::End);
            drop_at(&target, 310, 210); // long before the glass begins to grow
            drop_at(&target, 310, 210); // only once
            assert!(gone(&overlay).await && desk.veil().is_whole());
            let folders = place.desktop_folders();
            assert_eq!(folders, [place.desktop.join("Folder")]);
            assert!(folder::items(&folders[0])?.len() == 2 && !a.exists() && !b.exists());
            folder::show(&folders[0])?; // Explorer does not answer in the tests

            // One more, by hand and without wings.
            let (target, overlay) = over(&folders[0], Use::TakeIn, &[&c]);
            drop_at(&target, 310, 210);
            assert!(gone(&overlay).await && folder::items(&folders[0])?.len() == 3 && !c.exists() && desk.veil().is_whole());

            // Two go again: the last one takes the place of the folder, once nobody is at it any more.
            for name in ["a.lnk", "c.lnk"] {
                std::fs::rename(folders[0].join(name), place.desktop.join(name))?;
            }
            let is_busy = Rc::new(Cell::new(true));
            let busy = is_busy.clone();
            for _ in 0..2 {
                let busy = busy.clone();
                combiner.clone().dissolve_leftovers(vec![], move |_| busy.get()).await;
            }
            ui::sleep(200).await;
            assert!(folders[0].exists() && combiner.dissolving.borrow().len() == 1);
            is_busy.set(false);
            for _ in 0..60 {
                if !combiner.dissolving.borrow().is_empty() {
                    ui::sleep(50).await;
                }
            }
            assert!(!folders[0].exists() && [a, b, c].iter().all(|f| f.exists()) && desk.veil().is_whole());
            Ok(())
        });
    }

    #[test]
    fn the_glass_grows_and_becomes_the_folder() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let picture = shell::image(r"C:\Windows\regedit.exe", 72, SIIGBF_RESIZETOFIT).unwrap().premultiplied();
        let folder = |items: &[Option<Picture>]| tile::folder(&gfx, larger(ICON), items, 0.0, true, None).unwrap();
        for kind in [Kind::Make, Kind::TakeIn, Kind::Split, Kind::Appear] {
            let plate = matches!(kind, Kind::Make | Kind::Split).then(|| folder(&[]));
            let whole = tile::folder(&gfx, 72, &[Some(picture.clone())], 0.0, true, None).unwrap();
            let sign = if matches!(kind, Kind::Make | Kind::Split) { picture.clone() } else { folder(&[Some(picture.clone())]) };
            let mut drawing = Drawing::new(&gfx, kind, ICON, plate, Some(sign)).unwrap();
            if kind == Kind::Split {
                drawing.folder = drawing.canvas.sprite(whole.clone()).ok();
            }
            let mut motion = Motion::new(kind);
            let is_exactly = |drawn: &Picture, wanted: &Picture| {
                let by = margin(ICON) as usize;
                let row = |y: usize| &drawn.pixels[((y + by) * drawn.width + by) * 4..][..72 * 4];
                (0..72).all(|y| row(y).iter().zip(&wanted.pixels[y * 288..]).all(|(a, b)| a.abs_diff(*b) < 2))
            };
            let mut play = |state, seconds: f32, folder: Option<Picture>| {
                if let Some(folder) = folder {
                    drawing.folder = drawing.canvas.sprite(folder).ok();
                }
                let (mut moved, mut before) = (true, motion.glass.at);
                for _ in 0..(seconds * 180.0) as usize {
                    moved = motion.step(state, 1.0 / 180.0, true);
                    // It never leaves the window, and never jumps.
                    assert!(72.0 * WIDER * motion.glass.at <= margin(ICON) as f32 && (motion.glass.at - before).abs() < 0.09);
                    before = motion.glass.at;
                }
                drawing.draw(&motion, tile::slot(72, 0)).unwrap();
                let picture = drawing.canvas.picture().unwrap();
                keep(&gfx, &format!("combine-{kind:?}-{state:?}-{seconds}"), &picture);
                (moved, motion.is_over(state), picture)
            };
            match kind {
                Kind::Make | Kind::TakeIn => {
                    let begin = play(State::Hovered, 0.02, None).2;
                    let (moved, is_over, hovered) = play(State::Hovered, 2.0, None);
                    assert!(!moved && !is_over && hovered != begin);
                    assert!(!play(State::Dropped, 1.5, None).1);
                    let full = tile::folder(&gfx, 72, &[Some(picture.clone()), Some(picture.clone())], 0.0, true, None).unwrap();
                    assert!(!play(State::Made, 1.5, Some(full.clone())).1);
                    let (_, is_over, end) = play(State::Placed, 0.8, None);
                    // In the end it is the picture of the desktop itself, untouched.
                    assert!(is_over && is_exactly(&end, &full));
                    assert!(play(State::Leaving, 1.5, None).1);
                }
                _ => {
                    let begin = play(State::Dropped, 0.0, None).2;
                    let (moved, is_over, end) = play(State::Dropped, 1.5, None);
                    assert!(!moved && !is_over && begin != end && play(State::Placed, 0.1, None).1);
                    if kind == Kind::Split {
                        assert!(is_exactly(&begin, &whole) && is_exactly(&end, &picture));
                    }
                }
            }
        }
    }
}
