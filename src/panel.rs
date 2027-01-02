//! Folders on the screen: the opened one, and the widgets (SPEC 15).
//!
//! What a window shows is kept apart from the window: when Explorer ends, widgets are orphans that nobody else closes, and they are
//! made anew from the settings of their folders. See DESIGN.md, "Explorer goes and comes back".

use std::cell::{Cell, OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::Ole::{RegisterDragDrop, RevokeDragDrop};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::access::{self, Accessible, Part, Role};
use crate::combine::{Combiner, picture_of};
use crate::contents::{self, Contents, Entry, Plan, keep_inside, on_screen, over_icon, snap};
use crate::desk::{Desk, Known, drag_button_is_down};
use crate::{explorer, folder};
use crate::frames::{self, Former, PanelFrames, Touch, View};
use crate::flight::Icon;
use crate::gfx::{Gfx, Picture, Rect};
use crate::glass;
use crate::grid::Grid;
use crate::launch::Launcher;
use crate::menu::{self, Row};
use crate::place::Place;
use crate::player;
use crate::shell::Desktop;
use crate::store::{is_shortcut, same};
use crate::ui::{self, Handler, Look, Message, Spring, Timer};
use crate::widget::{self, Guests, Tip, live};

/// The opened folder and all widgets.
pub struct Panels {
    pub(crate) place: Arc<Place>,
    pub(crate) gfx: Rc<Gfx>,
    pub(crate) desk: Rc<Desk>,
    pub(crate) launcher: Rc<Launcher>,
    pub(crate) combiner: Rc<Combiner>,
    /// Closed by the next one.
    pub(crate) opened: RefCell<Weak<Panel>>,
    /// Counts the calls of [`Panels::open`]: only the last one may show its folder.
    asked: Cell<u32>,
    /// By folder, ignoring case. A widget takes itself off the list on WM_NCDESTROY, whoever destroyed it.
    pub(crate) widgets: RefCell<Vec<(PathBuf, Weak<Panel>)>>,
    /// See [`Panels::suspend`].
    suspended: Cell<bool>,
    /// Widgets are being synced, pinned or unpinned: one after the other, or a folder could get two of them, or lose its only one.
    working: Cell<bool>,
    /// Syncing was asked for meanwhile.
    again: Cell<bool>,
    /// The second look at the desktop, 1.5 s after a change.
    later: Timer,
    /// How often that has not been enough: a widget is still missing because Explorer does not answer.
    tries: Cell<u32>,
}

/// Set back whatever happens, also if the task is dropped half way.
struct Working<'a>(&'a Cell<bool>);

impl Drop for Working<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn next(count: &Cell<u32>) -> u32 {
    count.set(count.get().wrapping_add(1));
    count.get()
}

impl Panels {
    pub fn new(place: Arc<Place>, gfx: Rc<Gfx>, desk: Rc<Desk>, launcher: Rc<Launcher>, combiner: Rc<Combiner>) -> Rc<Self> {
        Rc::new_cyclic(|me: &Weak<Self>| {
            let me = me.clone();
            let later = Timer::new(move || {
                if let Some(panels) = me.upgrade() {
                    ui::spawn(panels.look_again());
                }
            });
            Self {
                place, gfx, desk, launcher, combiner, later, opened: RefCell::default(), asked: Cell::default(), widgets: RefCell::default(),
                suspended: Cell::default(), working: Cell::default(), again: Cell::default(), tries: Cell::default(),
            }
        })
    }

    /// Explorer is going or has just come, or all icons are being switched: closes all widgets, and none is made until
    /// [`Panels::resume`] (SPEC 24.3).
    ///
    /// Everything that makes a widget (syncing, pinning) asks [`Panels::is_suspended`] right before it makes the window,
    /// after its last `.await`.
    pub fn suspend(&self) {
        self.suspended.set(true);
        self.close_widgets();
    }

    /// The caller syncs the widgets afterwards.
    pub fn resume(&self) {
        self.suspended.set(false);
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended.get()
    }

    /// None if there is no such folder.
    fn load(&self, folder: PathBuf, widget: bool, grid: Option<Grid>) -> impl Future<Output = Result<Option<Contents>>> + use<> {
        let (place, scale) = (self.place.clone(), ui::scale());
        ui::work(move || if folder.is_dir() { contents::load(&place, &Gfx::new()?, &folder, widget, grid, scale).map(Some) } else { Ok(None) })
    }

    /// Opens a folder out of its desktop icon, or out of the cursor if the desktop is not in front or does not answer within
    /// 300 ms. `menu` opens its menu, too, at the cursor and without an entry to delete. Whether the folder exists is asked on the
    /// worker thread that loads it: nothing happens if it does not.
    pub async fn open(self: Rc<Self>, folder: PathBuf, cursor: POINT, menu: bool) -> Result<()> {
        let ticket = next(&self.asked);
        self.close_opened();
        let loading = self.load(folder.clone(), false, None); // at work already
        let on_desktop = live::icon(folder).await;
        let Some(contents) = loading.await? else { return Ok(()) };
        if self.asked.get() != ticket {
            return Ok(());
        }
        let scale = ui::scale();
        let px = |units: f32| (units * scale).round() as i32;
        let icon = on_desktop.unwrap_or(RECT { left: cursor.x - px(24.0), top: cursor.y - px(24.0), right: cursor.x + px(24.0), bottom: cursor.y + px(24.0) });
        let shown = Shown::new(&self.gfx, contents, None, scale)?;
        let at = over_icon(&shown.plan, icon, live::work_area(icon), scale);
        let mut behind = live::screen(at, shown.plan.width, shown.plan.height)?;
        if on_desktop.is_some() {
            // The icon turns into the panel, so it must not show through the glass. Covers its label and selection frame too.
            let area = RECT { left: icon.left - at.x - px(13.0), top: icon.top - at.y - px(5.0), right: icon.right - at.x + px(13.0), bottom: icon.bottom - at.y + px(44.0) };
            glass::erase(&mut behind.pixels, behind.width, behind.height, area);
        }
        let panel = Panel::new(&self, shown, at, None)?;
        let icon = Rect::new((icon.left - at.x) as f32, (icon.top - at.y) as f32, (icon.right - icon.left) as f32, (icon.bottom - icon.top) as f32);
        panel.icon.set(icon.inflate(-icon.w * 0.04)); // the plate is a little smaller than the picture
        if ui::animations_are_on() {
            panel.spring.set(Spring::default());
        }
        self.opened.replace(Rc::downgrade(&panel));
        if on_desktop.is_some() && self.place.icons_are_on() {
            // Or the icon would flash up in blue when the desktop gets the keys back.
            ui::spawn(async { Ok(_ = explorer::ask(|| Desktop::open()?.choose_nothing()).await) });
        }
        if let Err(error) = panel.glaze(behind).and_then(|_| panel.draw()) {
            panel.destroy();
            return Err(error);
        }
        if menu { panel.menu(cursor, None).await } else { Ok(()) }
    }

    /// Whether this folder is opened, or on its way back into its icon.
    pub fn is_open(&self, folder: &Path) -> bool {
        self.opened.borrow().upgrade().is_some_and(|panel| !panel.gone.get() && same(&panel.folder, folder))
    }

    fn close_opened(&self) {
        let opened = self.opened.borrow().upgrade();
        if let Some(panel) = opened {
            panel.destroy();
        }
    }

    // ---- widgets

    /// All of them, held for the moment: those who go through them may close some.
    fn widgets(&self) -> Vec<Rc<Panel>> {
        self.widgets.borrow().iter().filter_map(|w| w.1.upgrade()).collect()
    }

    fn widget_of(&self, folder: &Path) -> Option<Rc<Panel>> {
        self.widgets().into_iter().find(|w| !w.closing.get() && same(&w.folder, folder))
    }

    /// Makes the widgets on the screen those that the folders ask for; reloads only what has changed.
    /// Nothing while suspended or while the desktop is not ready. Called again while it is still at work, it goes round once more afterwards
    /// instead of twice at a time, or a folder could get two widgets.
    ///
    /// If there are any afterwards, [`Panels::refresh_widgets`] follows 1.5 s later, as after pinning: Explorer still has to take
    /// away or draw icons (SPEC 15.9). Nobody else sees to that.
    pub async fn sync_widgets(self: Rc<Self>) -> Result<()> {
        self.again.set(true);
        if self.working.get() {
            return Ok(());
        }
        let mut done = Ok(());
        while self.again.replace(false) {
            let _working = self.begin();
            done = self.sync().await;
        }
        done
    }

    fn begin(&self) -> Working<'_> {
        self.working.set(true);
        Working(&self.working)
    }

    /// Something else that changes which widgets there are. Syncs afterwards, however it went.
    async fn alone(self: Rc<Self>, work: impl Future<Output = Result<()>>) -> Result<()> {
        while self.working.get() {
            ui::sleep(20).await;
        }
        let done = {
            let _working = self.begin();
            work.await
        };
        self.sync_widgets().await?;
        done
    }

    async fn sync(self: &Rc<Self>) -> Result<()> {
        if self.is_suspended() {
            return Ok(());
        }
        let mut missing = false;
        let mut done = self.sync_folders(&mut missing).await;
        // It needs no folder, and none of them waits for it.
        if !self.is_suspended() {
            match player::sync(self).await {
                Ok(made) => missing |= !made,
                Err(error) => done = Err(error),
            }
        }
        if !self.is_suspended() {
            self.look_later(missing, !self.widgets().is_empty() || player::shown().is_some());
        }
        done
    }

    async fn sync_folders(self: &Rc<Self>, missing: &mut bool) -> Result<()> {
        let place = self.place.clone();
        let wanted = ui::work(move || -> Result<Vec<_>> {
            std::fs::read_dir(&place.desktop)?; // otherwise no folder would be left, and all widgets closed
            Ok(folder::on_desktop(&place).into_iter().filter(|f| folder::is_widget(f)).collect())
        })
        .await?;
        for widget in self.widgets() {
            if !widget.closing.get() && !wanted.iter().any(|f| same(f, &widget.folder)) {
                widget.destroy();
            }
        }
        let mut done = Ok(());
        for folder in wanted {
            match self.widget_of(&folder) {
                Some(widget) => widget.update(false).await,
                None => match self.make_widget(folder).await {
                    Ok(made) => *missing |= !made,
                    Err(error) => done = Err(error), // the others come all the same
                },
            }
            if self.is_suspended() {
                return Ok(());
            }
        }
        done
    }

    /// False if the desktop is not ready, or not ready to have widgets.
    async fn make_widget(self: &Rc<Self>, folder: PathBuf) -> Result<bool> {
        let grid = self.desk.known().map(|k| k.grid);
        let Some(contents) = self.load(folder.clone(), true, grid).await? else { return Ok(true) }; // gone since
        let wanted = folder.clone();
        let position = ui::work(move || folder::position(&wanted)).await;
        let shown = Shown::new(&self.gfx, contents, grid, ui::scale())?;
        if !live::is_ready().await || self.is_suspended() {
            return Ok(false);
        }
        let panel = Panel::new(self, shown, POINT::default(), live::owner()?)?;
        self.widgets.borrow_mut().push((folder.clone(), Rc::downgrade(&panel)));
        panel.position.set(position);
        panel.settle(panel.saved_place());
        panel.accept_drops();
        panel.look_behind().await; // shows it; if there is no answer it is tried again later
        Ok(true)
    }

    /// Starts the timer: for a widget Explorer still has to take away or draw icons. What is missing for want of an answer
    /// is tried again for a minute; then the next event has to come.
    fn look_later(&self, missing: bool, changed: bool) {
        let missing = missing || self.widgets().iter().any(|w| !w.visible.get());
        self.tries.set(if missing { self.tries.get() + 1 } else { 0 });
        if missing && self.tries.get() <= 40 || changed && !missing {
            self.later.start(1500);
        }
    }

    async fn look_again(self: Rc<Self>) -> Result<()> {
        if self.tries.get() > 0 {
            _ = self.clone().sync_widgets().await; // a folder that is gone or in use: the next change tries again
        }
        self.refresh_widgets().await
    }

    /// The screen, the wallpaper or the working area has changed: every widget back to its saved place, with a new picture
    /// of what is behind it.
    pub async fn refresh_widgets(self: Rc<Self>) -> Result<()> {
        for widget in self.widgets() {
            if self.is_suspended() {
                break;
            }
            widget.update(true).await;
        }
        if let Some(player) = player::shown().filter(|_| !self.is_suspended()) {
            player.refresh().await;
        }
        Ok(())
    }

    /// Destroys the windows of all widgets at once and forgets them; the folders stay widgets.
    /// Before Explorer is restarted, when a new one has come, and at the end.
    pub fn close_widgets(&self) {
        self.widgets().iter().for_each(|w| w.destroy()); // each takes itself off the list
        _ = player::shown().map(|player| player.destroy());
        self.later.stop();
        self.tries.set(0);
    }

    /// Everything, for the end of the program.
    pub fn close_all(&self) {
        next(&self.asked); // one that is being loaded comes too late
        self.suspend();
        self.close_opened();
    }
}

/// Contents and where they are, replaced together.
struct Shown {
    contents: Rc<Contents>,
    plan: Rc<Plan>,
    grid: Option<Grid>,
}

impl Shown {
    fn new(gfx: &Gfx, contents: Contents, grid: Option<Grid>, scale: f32) -> Result<Self> {
        let plan = frames::plan(gfx, &contents, grid, scale)?;
        Ok(Self { contents: Rc::new(contents), plan: Rc::new(plan), grid })
    }
}

/// A panel between two sizes or orders. Its window reaches over both, and what is behind it was looked at once.
struct Change {
    from: Former,
    /// In the window, and that on the screen.
    to: Rc<Plan>,
    window: RECT,
    /// From 0 to 1.
    spring: Spring,
    /// It only makes room for what is held over it, and goes back when that has gone.
    stays: bool,
}

/// The left button is down.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Press {
    #[default]
    None,
    /// On an entry, at a point of the window.
    Entry(usize, POINT),
    /// On a free part of a widget, which follows the mouse: the point of the window that stays under the cursor.
    Carry(POINT),
}

/// One folder on the screen. Its window owns it, see [`crate::ui::window`].
///
/// - An opened folder closes when it is deactivated, but not in favour of its own menu, nor while an item is dragged out or a message
///   box of ours is open. When the menu is gone it closes if another window is in front by then.
/// - Loading pictures, `explorer::ask` and captures are awaited: afterwards look whether the window is still there and still wanted,
///   and drop what came too late (moving on while a picture of an earlier place arrives).
/// - On WM_DESTROY a widget gives back its drop target, on WM_NCDESTROY it opens its cells: `desk.cover(window, vec![])`.
pub struct Panel {
    panels: Weak<Panels>,
    me: OnceCell<Weak<Panel>>,
    window: HWND,
    folder: PathBuf,
    widget: bool,
    scale: f32,
    shown: RefCell<Rc<Shown>>,
    /// The corner of the window. Its picture follows with the next frame.
    at: Cell<POINT>,
    /// How far from there it still is: a widget that was let go slides into its cells.
    slide: Cell<(Spring, Spring)>,
    /// It is getting another size. Meanwhile the mouse does nothing here.
    change: RefCell<Option<Change>>,
    /// So many things are held over the widget, or were let go on it and are not in it yet.
    guests: Cell<usize>,
    /// They do not only pass.
    welcome: Cell<bool>,
    /// Where the mouse holds something, on the screen.
    mouse: Cell<POINT>,
    /// An item of its own that is held.
    own: RefCell<Option<PathBuf>>,
    /// The cell that is free for what is held.
    hole: Cell<Option<usize>>,
    /// The window is about to become larger.
    arranging: Cell<bool>,
    /// [`Panel::with_more`] for these contents and so many guests.
    #[allow(clippy::type_complexity)]
    roomy: RefCell<Option<(Rc<Contents>, usize, Option<(Rc<Plan>, POINT)>)>>,
    /// Of a widget: as in its folder, in units of 1/96 inch.
    position: Cell<Option<(f64, f64)>>,
    /// Taken out while it draws. A widget has none while the mouse is elsewhere.
    frames: RefCell<Option<PanelFrames>>,
    /// Icon (0) or panel (1).
    spring: Cell<Spring>,
    /// Where the motion starts and ends, in the window.
    icon: Cell<Rect>,

    /// The frame clock runs.
    moving: Cell<bool>,
    /// Shown once at least.
    visible: Cell<bool>,
    closing: Cell<bool>,
    /// The window is destroyed. Tasks may hold this for a while yet.
    gone: Cell<bool>,
    /// A menu, a drag or a question of Explorer's about deleting is under way: losing the activation does not count.
    busy: Cell<u32>,

    /// The mouse is over the window.
    inside: Cell<bool>,
    hovered: Cell<Option<usize>>,
    press: Cell<Press>,
    touches: RefCell<Vec<Touch>>,
    focus: Cell<Option<usize>>,
    scrolled: Cell<f32>,
    tip: OnceCell<Option<Tip>>,
    launched: RefCell<Option<(PathBuf, Instant)>>,
    /// All of the desktop, while the widget is carried over it.
    desktop: RefCell<Option<Rc<Picture>>>,
    /// An item is being dragged out.
    dragging: Cell<bool>,
    /// These are not to be seen here: that one, or what is still flying here.
    away: RefCell<Vec<PathBuf>>,
    /// An item has been dragged out of the opened folder, which gets out of the way: 1 is there, 0 is gone.
    veil: Cell<f32>,
    carried_out: Cell<bool>,

    /// Counts loads and looks at the desktop: only the last one of each counts.
    loads: Cell<u32>,
    looks: Cell<u32>,
    /// The name is being switched on or off, and to what in the end.
    naming: Cell<bool>,
    named: Cell<bool>,
}

impl Handler for Panel {
    fn message(&self, message: &Message) -> Option<isize> {
        match message.kind {
            WM_WINDOWPOSCHANGING if self.widget => {
                // SAFETY: Windows passes a WINDOWPOS that we may change. Under all other windows, whoever wants what.
                unsafe { (*(message.l.0 as *mut WINDOWPOS)).hwndInsertAfter = HWND_BOTTOM };
                return None;
            }
            WM_ACTIVATE if !self.widget && message.w.0 & 0xFFFF == WA_INACTIVE as usize => {
                if self.busy.get() == 0 {
                    self.collapse();
                }
                return None;
            }
            WM_CLOSE => {
                if !self.widget {
                    self.collapse();
                }
            }
            WM_MOUSEMOVE => self.moved(message.point()),
            WM_MOUSELEAVE => {
                self.inside.set(false);
                self.hover(None);
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => self.pressed(message.point()),
            WM_LBUTTONUP => self.released(message.point()),
            WM_CAPTURECHANGED if message.l.0 != self.window.0 as isize => self.let_go(),
            WM_MOUSEWHEEL => {
                self.scroll_by(-((message.w.0 >> 16) as i16 as f32) / 120.0 * 48.0 * self.scale);
                self.hover(self.hit_on_screen(message.point()));
            }
            WM_KEYDOWN if !self.key(VIRTUAL_KEY(message.w.0 as u16)) => return None,
            WM_KEYDOWN => {}
            WM_CONTEXTMENU => {
                let by_key = message.l.0 as i32 == -1;
                let entry = if by_key { self.focus.get() } else { self.hit_on_screen(message.point()) };
                let at = if by_key { self.menu_place(entry) } else { message.point() };
                self.start(move |panel| panel.menu(at, entry));
            }
            WM_DESTROY if self.widget => {
                unsafe { _ = RevokeDragDrop(self.window) };
                return None;
            }
            WM_NCDESTROY => {
                self.gone.set(true);
                self.closing.set(true);
                self.press.set(Press::None);
                let (frames, desktop) = (self.frames.take(), self.desktop.take());
                drop((frames, desktop, self.change.take())); // tasks may hold the rest for a while yet
                if let Some(panels) = self.panels.upgrade() {
                    panels.desk.cover(self.window, vec![]);
                    panels.widgets.borrow_mut().retain(|w| w.1.as_ptr() != self as *const _);
                }
                return None;
            }
            _ => return None,
        }
        Some(0)
    }

    fn accessible(&self) -> Option<&dyn Accessible> {
        Some(self)
    }
}

impl Accessible for Panel {
    fn name(&self) -> String {
        self.shown().contents.name()
    }

    fn parts(&self) -> Vec<Part> {
        let (shown, at, scrolled) = (self.shown(), self.at.get(), self.scrolled.get());
        if shown.contents.entries.is_empty() {
            let (name, area) = (frames::empty_words(self.widget).into(), on_screen(shown.plan.empty, at));
            return vec![Part { role: Role::Text, name, value: String::new(), checked: false, enabled: true, area }];
        }
        let part = |(entry, cell): (&Entry, &Rect)| Part { role: Role::Icon, name: entry.name.clone(), value: String::new(), checked: false, enabled: true, area: on_screen(cell.offset(0.0, -scrolled), at) };
        shown.contents.entries.iter().zip(&shown.plan.cells).map(part).collect()
    }

    fn focus(&self) -> Option<usize> {
        self.focus.get()
    }

    fn act(&self, part: usize) {
        self.launch(part);
    }
}

// ---- the window and its picture

impl Panel {
    /// A window that is not shown yet: that comes with the first picture.
    fn new(panels: &Rc<Panels>, shown: Shown, at: POINT, owner: Option<HWND>) -> Result<Rc<Self>> {
        let widget = shown.contents.widget;
        // The opened one needs no hidden owner: tool windows have no button on the taskbar.
        let kind = if widget { WS_EX_NOACTIVATE } else { WS_EX_TOPMOST };
        let area = RECT { left: at.x, top: at.y, right: at.x + shown.plan.width, bottom: at.y + shown.plan.height };
        let name = shown.contents.name();
        let look = Look { title: &name, style: WS_POPUP, extended: WS_EX_LAYERED | WS_EX_TOOLWINDOW | kind, owner, area };
        let panel = ui::window(&look, |window| {
            Ok(Self {
                panels: Rc::downgrade(panels), me: OnceCell::new(), window, folder: shown.contents.folder.clone(), widget, scale: ui::scale(),
                named: Cell::new(shown.contents.title.is_some()), shown: RefCell::new(Rc::new(shown)), at: Cell::new(at), slide: Cell::default(), change: RefCell::default(), guests: Cell::default(), welcome: Cell::default(), mouse: Cell::default(), own: RefCell::default(), hole: Cell::default(), arranging: Cell::default(), roomy: RefCell::default(), position: Cell::default(),
                frames: RefCell::default(), spring: Cell::new(Spring { at: 1.0, speed: 0.0 }), icon: Cell::default(), moving: Cell::default(),
                visible: Cell::default(), closing: Cell::default(), gone: Cell::default(), busy: Cell::default(), inside: Cell::default(),
                hovered: Cell::default(), press: Cell::default(), touches: RefCell::default(), focus: Cell::default(), scrolled: Cell::default(),
                tip: OnceCell::new(), launched: RefCell::default(), desktop: RefCell::default(), dragging: Cell::default(), away: RefCell::default(), veil: Cell::new(1.0), carried_out: Cell::default(),
                loads: Cell::default(), looks: Cell::default(), naming: Cell::default(),
            })
        })?;
        _ = panel.me.set(Rc::downgrade(&panel));
        Ok(panel)
    }

    fn shown(&self) -> Rc<Shown> {
        self.shown.borrow().clone()
    }

    /// Runs a task of this panel, unless its window is already gone.
    fn start<T: Future<Output = Result<()>> + 'static>(&self, task: impl FnOnce(Rc<Self>) -> T) {
        if let Some(me) = self.me.get().and_then(Weak::upgrade) {
            ui::spawn(task(me));
        }
    }

    fn destroy(&self) {
        self.closing.set(true); // destroying deactivates the window, which must not start the motion again
        if !self.gone.get() {
            unsafe { _ = DestroyWindow(self.window) };
        }
    }

    /// Back into the icon, then away.
    fn collapse(&self) {
        if !self.closing.replace(true) {
            if let Some(panels) = self.panels.upgrade() {
                panels.desk.cover(self.window, vec![]);
            }
            if ui::animations_are_on() && self.frames.borrow().is_some() { self.animate() } else { self.destroy() }
        }
    }

    /// Puts a picture of what is behind the window under its glass, and draws it with the next frame.
    fn glaze(&self, behind: Picture) -> Result<()> {
        let shown = self.shown();
        let former = self.frames.take();
        let frames = match former {
            Some(mut frames) if frames.are_of(&shown.contents, &shown.plan) => {
                frames.set_behind(behind);
                frames
            }
            _ => {
                let gfx = self.panels.upgrade().ok_or(windows::core::Error::empty())?.gfx.clone();
                PanelFrames::new(gfx, shown.contents.clone(), shown.plan.clone(), behind, self.scale)?
            }
        };
        self.frames.replace(Some(frames));
        self.animate();
        Ok(())
    }

    /// One frame. Nothing without [`Panel::glaze`].
    fn draw(&self) -> Result<()> {
        // Taken out: showing it may let messages through.
        let taken = self.frames.take();
        let Some(mut frames) = taken else { return Ok(()) };
        let progress = self.spring.get().at;
        let view = View { progress, icon: self.icon.get(), scrolled: self.scrolled.get(), touches: self.touches.borrow().clone(), focus: self.focus.get(), away: self.away(), change: self.change.borrow().as_ref().map_or(1.0, |change| change.spring.at) };
        let at = self.seen_at();
        let done = frames.frame(&view).and_then(|dib| dib.show(self.window, at.x, at.y, frames::opacity(progress) * self.veil.get()));
        if !self.gone.get() {
            self.frames.replace(Some(frames));
        }
        done?;
        if !self.visible.replace(true) {
            live::show(self.window, !self.widget);
        }
        Ok(())
    }

    /// Draws frame after frame until nothing moves any more.
    fn animate(&self) {
        if self.gone.get() || self.moving.replace(true) {
            return;
        }
        let me = self.me.get().cloned().unwrap_or_default();
        ui::every_frame(move |seconds| me.upgrade().is_some_and(|panel| panel.step(seconds)));
    }

    /// One frame of everything that moves; false when it is at rest.
    fn step(&self, seconds: f32) -> bool {
        if self.gone.get() {
            return false;
        }
        let seconds = if ui::animations_are_on() { seconds } else { 1000.0 }; // everything arrives at once
        let mut more = false;

        let (closing, mut spring) = (self.closing.get(), self.spring.get());
        let target = if closing { 0.0 } else { 1.0 };
        if seconds > 1.0 {
            spring = Spring { at: target, speed: 0.0 };
        } else if closing {
            spring.step(target, std::f32::consts::TAU / 0.28, 1.0, seconds);
        } else {
            spring.step(target, std::f32::consts::TAU / 0.42, 0.78, seconds);
        }
        if closing && spring.at < 0.01 {
            if self.dragging.get() {
                unsafe { _ = ShowWindow(self.window, SW_HIDE) }; // the drag still needs it
                self.moving.set(false);
            } else {
                self.destroy();
            }
            return false;
        }
        if !closing && (1.0 - spring.at).abs() <= 0.0005 && spring.speed.abs() <= 0.01 {
            spring = Spring { at: 1.0, speed: 0.0 };
        } else {
            more = true;
        }
        self.spring.set(spring);

        if self.carried_out.get() && !closing {
            self.veil.set((self.veil.get() - seconds / 0.12).max(0.0));
            more |= self.veil.get() > 0.0;
        }

        let hovered = self.hovered.get().filter(|_| !closing);
        let pressed = match self.press.get() {
            Press::Entry(entry, _) => hovered.filter(|h| *h == entry),
            _ => None,
        };
        let drawn = self.frames.borrow().is_some();
        self.touches.borrow_mut().retain_mut(|touch| {
            if !drawn {
                return hovered == Some(touch.entry); // it begins when it can be seen
            }
            let moves = touch.step(hovered == Some(touch.entry), pressed == Some(touch.entry), seconds);
            more |= moves;
            moves || !touch.is_over()
        });

        more |= self.slide(seconds) | self.grow(seconds);
        self.follow();
        _ = self.draw(); // a picture that fails is left out until something changes
        self.moving.set(more);
        if !more && self.is_at_rest() {
            let frames = self.frames.take(); // Windows keeps what is on the screen
            drop(frames);
        }
        more
    }

    /// Nothing to draw before the mouse comes back or the desktop changes, and then there is a new picture of it anyway.
    fn is_at_rest(&self) -> bool {
        self.widget && self.visible.get() && self.change.borrow().is_none() && self.away.borrow().is_empty() && !self.inside.get() && self.busy.get() == 0 && self.press.get() == Press::None && !self.closing.get()
    }

    // ---- places

    /// Puts the widget into cells of the grid, or where it is on the screen, and tells the desk. The window follows with the next picture.
    fn settle(&self, at: POINT) {
        let Some(panels) = self.panels.upgrade() else { return };
        if self.gone.get() || self.closing.get() {
            return;
        }
        let (at, cells) = self.place(&panels, &self.shown(), at, false);
        panels.desk.cover(self.window, cells);
        self.at.set(at);
    }

    /// Where it would come to lie near `at`, and the cells under it. `pushes`: icons there make room.
    fn place(&self, panels: &Panels, shown: &Shown, at: POINT, pushes: bool) -> (POINT, Vec<POINT>) {
        let known = panels.desk.known().filter(|k| Some(k.grid) == shown.grid);
        let known = known.map(|k| if pushes { Arc::new(Known { icons: vec![], ..(*k).clone() }) } else { k });
        let covered = panels.desk.covered(self.window);
        let place = known.and_then(|k| snap(&shown.plan, at, &k, &covered, live::corner(), &live::work_areas()));
        place.unwrap_or_else(|| (keep_inside(&shown.plan, at, live::work_area(shown.plan.glass_at(at)), self.scale), vec![]))
    }

    /// The same for another size: it stays where it is, and icons make room.
    fn place_grown(&self, panels: &Panels, shown: &Shown) -> (POINT, Vec<POINT>) {
        // Counted from where the user has left it, or at the edge of the screen it would not go back to there.
        let saved = self.saved_place();
        let is_there = self.place(panels, &self.shown(), saved, true).0 == self.at.get();
        self.place(panels, shown, if is_there { saved } else { self.at.get() }, true)
    }

    /// Where the user has left the widget, or the middle of the screen.
    fn saved_place(&self) -> POINT {
        if let Some((x, y)) = self.position.get() {
            let px = |units: f64| (units * self.scale as f64).round() as i32;
            return POINT { x: px(x), y: px(y) };
        }
        let (work, shown) = (live::primary_work_area(), self.shown());
        POINT { x: (work.left + work.right - shown.plan.width) / 2, y: (work.top + work.bottom - shown.plan.height) / 2 }
    }

    /// The place of the window as it is written into the folder.
    fn units(&self) -> (f64, f64) {
        let at = self.at.get();
        (at.x as f64 / self.scale as f64, at.y as f64 / self.scale as f64)
    }

    fn area(&self) -> RECT {
        area_of(&self.shown().plan, self.at.get())
    }

    /// Whether the picture of a widget may be renewed; not while it is being moved or something is being dragged out of it.
    fn is_calm(&self) -> bool {
        !self.closing.get() && self.press.get() == Press::None && !self.dragging.get() && self.desktop.borrow().is_none()
    }

    /// Gets a new picture of the desktop under the widget and draws it. What comes too late, for another place or other
    /// contents, is dropped: whoever has changed that looks again. Without an answer the old picture stays.
    async fn look_behind(self: &Rc<Self>) {
        if self.change.borrow().is_some() {
            return; // it has a picture of more than that, and looks again at the end
        }
        let ticket = next(&self.looks);
        let (area, shown) = (self.area(), self.shown());
        let Ok(behind) = live::desktop(Some(area)).await else { return };
        if self.looks.get() == ticket && self.is_calm() && self.change.borrow().is_none() && self.area() == area && Rc::ptr_eq(&shown, &self.shown()) {
            _ = self.glaze(behind);
            if !self.visible.get() {
                _ = self.draw(); // not with the next frame: whoever has made it hides the icon now
            }
        }
    }

    /// Reloads a widget if anything has changed. `always`: in any case puts it back in its place, with a new picture of the desktop.
    /// If that fails, the folder is about to go, or Explorer does not answer; the next event tries again.
    async fn update(self: &Rc<Self>, always: bool) {
        let Some(panels) = self.panels.upgrade() else { return };
        if self.dragging.get() {
            return; // looks again when that is over
        }
        let ticket = next(&self.loads);
        let (place, folder, grid) = (panels.place.clone(), self.folder.clone(), panels.desk.known().map(|k| k.grid));
        let signature = ui::work(move || contents::signature(&place, &folder, grid)).await;
        if signature.is_ok_and(|s| s != self.shown().contents.signature) {
            let Ok(Some(contents)) = panels.load(self.folder.clone(), true, grid).await else { return };
            if self.loads.get() != ticket || self.closing.get() {
                return; // another one is at it
            }
            let Ok(shown) = Shown::new(&panels.gfx, contents, grid, self.scale) else { return };
            let Some(shown) = self.change_to(&panels, shown, ticket).await else { return };
            if self.change.take().is_some() {
                self.frames.take(); // they were for the former contents
            }
            self.replace(shown);
        } else if !always && self.visible.get() {
            return;
        }
        if self.loads.get() == ticket && self.is_calm() && self.change.borrow().is_none() {
            self.settle(self.saved_place());
            self.look_behind().await;
        }
    }

    // ---- another size and another order (SPEC 28, 29)

    fn guests(&self, guests: Guests) {
        match guests {
            Guests::Over(count, at) => {
                self.guests.set(count);
                self.mouse.set(at);
                self.welcome.set(false);
                if count > 0 {
                    self.start(|me| async move {
                        ui::sleep(120).await; // they may only pass
                        me.welcome.set(true);
                        me.arrange();
                        Ok(())
                    });
                }
            }
            Guests::At(at) => {
                if self.mouse.replace(at) != at && self.guests.get() > 0 {
                    self.arrange();
                }
            }
            Guests::Gone => self.no_guests(),
            Guests::Dropped if self.guests.get() == 0 => {}
            Guests::Dropped => {
                self.welcome.set(true);
                self.arrange();
                let (count, last) = (self.guests.get(), self.shown().contents.entries.len());
                let hole = self.hole.get().unwrap_or(last);
                self.start(move |me| me.take_in(count, hole));
            }
        }
    }

    fn no_guests(&self) {
        self.guests.set(0);
        self.roomy.take();
        self.arrange();
    }

    /// What was let go here gets its place among the others as soon as it is there. Not for ever: the user may have thought better of it.
    async fn take_in(self: Rc<Self>, count: usize, hole: usize) -> Result<()> {
        let Some(panels) = self.panels.upgrade() else { return Ok(()) };
        let flight = panels.combiner.flight().filter(|flight| !flight.is_over());
        let mut order: Vec<_> = self.shown().contents.entries.iter().map(|entry| entry.path.clone()).collect();
        let until = Instant::now() + Duration::from_millis(2500);
        let mut new = vec![];
        while new.len() < count && !self.gone.get() && Instant::now() < until {
            ui::sleep(40).await;
            let folder = self.folder.clone();
            new = ui::work(move || folder::items(&folder)).await.unwrap_or_default();
            new.retain(|item| !order.iter().any(|other| same(other, item)));
        }
        self.guests.set(0);
        self.roomy.take();
        panels.combiner.set_host(vec![]);
        if new.is_empty() {
            self.arrange();
            _ = flight.map(|flight| flight.go_home());
            return Ok(());
        }
        // Where they were on the desktop there is room now, not only after the next remembering.
        let desktops = [&panels.place.desktop, &panels.place.public_desktop];
        let left: Vec<_> = new.iter().filter_map(|item| item.file_name()).flat_map(|name| desktops.map(|desktop| desktop.join(name))).collect();
        let desk = panels.desk.clone();
        ui::spawn(async move {
            let gone = ui::work(move || left.into_iter().filter(|path| path.symlink_metadata().is_err()).collect()).await;
            desk.forget(gone).await
        });
        // As the icons lie that are about to land there.
        let held = flight.as_ref().map(|flight| flight.paths()).unwrap_or_default();
        new.sort_by_key(|item| held.iter().position(|path| path.file_name() == item.file_name()).unwrap_or(usize::MAX));
        let hole = hole.min(order.len());
        order.splice(hole..hole, new.iter().cloned());
        if flight.is_some() {
            self.away.replace(new.clone()); // until they have landed
        }
        let folder = self.folder.clone();
        ui::work(move || folder::set_order(&folder, &order)).await?;
        for _ in 0..20 {
            self.update(false).await;
            if self.gone.get() || new.iter().all(|item| self.shown().contents.entries.iter().any(|entry| same(&entry.path, item))) {
                break;
            }
            ui::sleep(50).await; // somebody else was just loading
        }
        self.arrange();
        self.receive(new).await
    }

    /// Draws items that are flying here once they have arrived, in the moment their pictures go.
    async fn receive(self: Rc<Self>, items: Vec<PathBuf>) -> Result<()> {
        let flight = self.panels.upgrade().and_then(|panels| panels.combiner.flight()).filter(|flight| !flight.is_over());
        if let Some(flight) = &flight {
            flight.go_to(&self.places_of(&items));
            flight.until_it_has_arrived().await;
        }
        if self.frames.borrow().is_none() && self.widget {
            self.look_behind().await; // at rest it has no picture to draw with
        }
        self.away.borrow_mut().retain(|path| !items.contains(path));
        _ = self.draw();
        _ = flight.map(|flight| flight.vanish());
        self.animate();
        Ok(())
    }

    /// Where the pictures of items are on the screen.
    fn places_of(&self, items: &[PathBuf]) -> Vec<RECT> {
        let shown = self.shown();
        let cells = items.iter().filter_map(|item| shown.contents.entries.iter().position(|entry| same(&entry.path, item))).filter_map(|n| shown.plan.cells.get(n));
        cells.map(|cell| on_screen(shown.plan.icon.offset(cell.x, cell.y - self.scrolled.get()), self.at.get())).collect()
    }

    /// The size and the place it has with some more things in it. None if it had to go elsewhere for that, from under the mouse.
    fn with_more(&self, panels: &Panels, count: usize) -> Option<(Rc<Plan>, POINT)> {
        let shown = self.shown();
        if let Some((contents, guests, room)) = &*self.roomy.borrow()
            && Rc::ptr_eq(contents, &shown.contents)
            && *guests == count
        {
            return room.clone();
        }
        let mut contents = (*shown.contents).clone();
        let new = Entry { path: PathBuf::new(), name: String::new(), picture: None, ours: false };
        contents.entries.extend(std::iter::repeat_n(new, count.min(30))); // more are not seen at once
        let room = Shown::new(&panels.gfx, contents, shown.grid, self.scale).ok().and_then(|more| {
            let is_same = (more.plan.width, more.plan.height) == (shown.plan.width, shown.plan.height);
            let at = if is_same { self.at.get() } else { self.place_grown(panels, &more).0 };
            let (small, large) = (shown.plan.glass_at(self.at.get()), more.plan.glass_at(at));
            (union(small, large) == large).then(|| (more.plan.clone(), at))
        });
        self.roomy.replace(Some((shown.contents.clone(), count, room.clone())));
        room
    }

    /// How the entries should lie now: the plan and its place, the cell of each, and which one is left free for what is held.
    fn wish(&self, panels: &Panels) -> (Rc<Plan>, POINT, Vec<usize>, Option<usize>) {
        let (shown, mouse) = (self.shown(), self.mouse.get());
        let count = shown.contents.entries.len();
        let under = |plan: &Plan, at: POINT, most: usize| plan.nearest(POINT { x: mouse.x - at.x, y: mouse.y - at.y }, self.scrolled.get()).min(most);
        let own = self.own.borrow().as_ref().and_then(|own| shown.contents.entries.iter().position(|entry| entry.path == *own));
        let (guests, glass) = (if self.welcome.get() { self.guests.get() } else { 0 }, shown.plan.glass_at(self.at.get()));
        if let Some(own) = own {
            if (glass.left..glass.right).contains(&mouse.x) && (glass.top..glass.bottom).contains(&mouse.y) {
                let hole = under(&shown.plan, self.at.get(), count - 1);
                let mut order: Vec<_> = (0..count).filter(|n| *n != own).collect();
                order.insert(hole, own);
                let mut cells = vec![0; count];
                order.into_iter().enumerate().for_each(|(cell, entry)| cells[entry] = cell);
                return (shown.plan.clone(), self.at.get(), cells, Some(hole));
            }
        } else if guests > 0
            && let Some((plan, at)) = self.with_more(panels, guests)
        {
            let hole = under(&plan, at, count);
            let cells = (0..count).map(|n| if n < hole { n } else { n + plan.cells.len() - count }).collect();
            return (plan, at, cells, Some(hole));
        }
        (shown.plan.clone(), self.at.get(), (0..count).collect(), None)
    }

    /// Lets everything go to where it should lie, from where it is now. The window becomes larger first if it has to.
    fn arrange(&self) {
        let Some(panels) = self.panels.upgrade() else { return };
        if self.gone.get() || self.closing.get() || self.arranging.get() || !self.visible.get() {
            return;
        }
        let (plan, at, cells, hole) = self.wish(&panels);
        if self.hole.replace(hole) != hole || hole.is_some() {
            let first = hole.unwrap_or_default();
            let count = if self.own.borrow().is_some() { 1 } else { self.guests.get() };
            let places = plan.cells.iter().skip(first).take(if hole.is_some() { count } else { 0 });
            panels.combiner.set_host(places.map(|cell| on_screen(plan.icon.offset(cell.x, cell.y - self.scrolled.get()), at)).collect());
        }
        let is_calm = matches!(self.press.get(), Press::None) && self.desktop.borrow().is_none();
        let is_still = self.change.borrow().is_none();
        let is_as_it_is = Rc::ptr_eq(&plan, &self.shown().plan) || *plan == *self.shown().plan;
        let (size, moves) = ((plan.width, plan.height), cells.iter().enumerate().any(|(n, cell)| n != *cell));
        let own_size = (self.shown().plan.width, self.shown().plan.height);
        if !is_calm || is_still && !moves && (is_as_it_is || size == own_size) {
            return;
        }
        let plan = Plan { cells: cells.iter().map(|n| plan.cells[*n]).collect(), ..(*plan).clone() };
        let window = self.change.borrow().as_ref().map_or(self.area(), |change| change.window);
        let whole = union(window, area_of(&plan, at));
        if whole == window && self.frames.borrow().is_some() {
            let to = Rc::new(plan.within(at, window));
            if let Some(change) = self.change.borrow_mut().as_mut()
                && *change.to == *to
            {
                change.stays = hole.is_some();
                self.animate();
                return;
            }
            let from = self.seen(&self.shown().contents, window);
            if let Some(frames) = self.frames.borrow_mut().as_mut() {
                frames.change(from.clone(), to.clone());
            }
            self.change.replace(Some(Change { from, to, window, spring: Spring::default(), stays: hole.is_some() }));
            self.animate();
            return;
        }
        self.arranging.set(true);
        self.start(move |me| async move {
            let shown = me.shown();
            let behind = live::desktop_during_a_drag(whole).await;
            me.arranging.set(false);
            let is_there = me.at.get() == POINT { x: me.area().left, y: me.area().top } && Rc::ptr_eq(&shown, &me.shown()) && !me.gone.get();
            let now = me.change.borrow().as_ref().map_or(me.area(), |change| change.window);
            if is_there && now == window && matches!(me.press.get(), Press::None) && me.desktop.borrow().is_none() {
                me.widen(whole, behind?)?;
                me.arrange(); // as it should be by now
            } else if me.hole.get().is_some() {
                me.arrange();
            }
            Ok(())
        });
    }

    /// The same picture in a larger window.
    fn widen(&self, window: RECT, behind: Picture) -> Result<()> {
        let Some(panels) = self.panels.upgrade() else { return Ok(()) };
        let shown = self.shown();
        let from = self.seen(&shown.contents, window);
        let to = match &*self.change.borrow() {
            Some(change) => change.to.within(POINT { x: change.window.left, y: change.window.top }, window),
            None => shown.plan.within(self.at.get(), window),
        };
        self.begin(&panels, from, Rc::new(to), window, behind)
    }

    /// How it is seen now, in a window that reaches over `window`, for these contents.
    fn seen(&self, contents: &Contents, window: RECT) -> Former {
        let shown = self.shown();
        let change = self.change.borrow();
        let still = || Former { glass: shown.plan.glass, shown: shown.plan.shown, title: shown.plan.title, titled: true, cells: shown.plan.cells.iter().copied().map(Some).collect() };
        let (now, at) = change.as_ref().map_or_else(|| (still(), self.at.get()), |change| (change.from.toward(&change.to, change.spring.at), POINT { x: change.window.left, y: change.window.top }));
        let by = |r: Rect| r.offset((at.x - window.left) as f32, (at.y - window.top) as f32);
        let place = |entry: &Entry| shown.contents.entries.iter().position(|former| same(&former.path, &entry.path)).and_then(|n| now.cells.get(n).copied().flatten()).map(by);
        Former { glass: by(now.glass), shown: by(now.shown), title: by(now.title), titled: shown.contents.title.is_some() || contents.title.is_none(), cells: contents.entries.iter().map(place).collect() }
    }

    /// Lets the picture go from one look to another. New frames, for other contents or another window.
    fn begin(&self, panels: &Panels, from: Former, to: Rc<Plan>, window: RECT, behind: Picture) -> Result<()> {
        let mut frames = PanelFrames::new(panels.gfx.clone(), self.shown().contents.clone(), to.clone(), behind, self.scale)?;
        frames.change(from.clone(), to.clone());
        self.frames.replace(Some(frames));
        self.change.replace(Some(Change { from, to, window, spring: Spring::default(), stays: false }));
        self.animate();
        Ok(())
    }

    /// Other contents: goes over to them softly if that can be seen, and icons under the new size make room. Gives them back if not.
    async fn change_to(self: &Rc<Self>, panels: &Rc<Panels>, new: Shown, ticket: u32) -> Option<Shown> {
        let shown = self.shown();
        let paths = |shown: &Shown| shown.contents.entries.iter().map(|entry| entry.path.clone()).collect::<Vec<_>>();
        if !self.visible.get() || !self.is_calm() || new.grid != shown.grid || !ui::animations_are_on() {
            return Some(new);
        }
        let (at, cells) = self.place_grown(panels, &new);
        if self.change.borrow().is_none() && *new.plan == *shown.plan && at == self.at.get() && paths(&new) == paths(&shown) {
            return Some(new);
        }
        let seen = self.change.borrow().as_ref().map_or(self.area(), |change| change.window);
        let window = union(seen, area_of(&new.plan, at));
        let Ok(behind) = live::desktop(Some(window)).await else { return Some(new) };
        if self.loads.get() != ticket || self.closing.get() {
            return None;
        }
        let is_inside = self.change.borrow().as_ref().is_none_or(|change| union(change.window, window) == window);
        if !self.is_calm() || !is_inside {
            return Some(new);
        }
        let mut former = self.seen(&new.contents, window);
        let to = Rc::new(new.plan.within(at, window));
        for (n, entry) in new.contents.entries.iter().enumerate() {
            if self.away.borrow().contains(&entry.path) {
                former.cells[n] = Some(to.cells[n]); // it lands there, and is there at once
            }
        }
        self.replace(new);
        self.at.set(at);
        panels.desk.cover(self.window, cells);
        _ = self.begin(panels, former, to, window, behind);
        let combiner = panels.combiner.clone();
        self.start(|me| async move {
            combiner.make_room().await;
            me.look_behind().await; // without them
            Ok(())
        });
        None
    }

    /// One frame of that; whether there is more to come.
    fn grow(&self, seconds: f32) -> bool {
        {
            let mut change = self.change.borrow_mut();
            let Some(change) = change.as_mut() else { return false };
            let spring = &mut change.spring;
            if seconds <= 1.0 {
                spring.step(1.0, std::f32::consts::TAU / 0.42, 0.86, seconds);
                if (spring.at - 1.0).abs() > 0.002 || spring.speed.abs() > 0.02 {
                    return true;
                }
            }
            *spring = Spring { at: 1.0, speed: 0.0 };
            if change.stays {
                return false; // as long as something is held over it
            }
        }
        // From now on in a window of its true size, with what is behind that.
        let (change, frames) = (self.change.take(), self.frames.take());
        if let (Some(change), Some(frames)) = (change, frames) {
            _ = self.glaze(piece(&frames.into_behind(), self.area(), POINT { x: change.window.left, y: change.window.top }));
        }
        self.start(|me| async move {
            if me.widget {
                me.look_behind().await;
            }
            if me.guests.get() > 0 || me.own.borrow().is_some() {
                me.arrange();
            }
            Ok(())
        });
        false
    }

    /// While an item of its own is held the others make room for it where the mouse is.
    async fn follow_own(self: Rc<Self>) -> Result<()> {
        while self.dragging.get() && !self.gone.get() {
            let mut at = POINT::default();
            unsafe { _ = GetCursorPos(&mut at) };
            if self.mouse.replace(at) != at {
                self.arrange();
            }
            ui::sleep(8).await;
        }
        Ok(())
    }

    /// An item of its own was let go over the hole, or the drag was cancelled.
    async fn put_down(self: Rc<Self>, item: PathBuf, hole: Option<usize>) -> Result<()> {
        let shown = self.shown();
        let mut order: Vec<_> = shown.contents.entries.iter().map(|entry| entry.path.clone()).collect();
        let place = order.iter().position(|path| *path == item);
        if let (Some(hole), Some(place)) = (hole, place)
            && hole != place
        {
            order.remove(place);
            order.insert(hole, item.clone());
            let (folder, wanted) = (self.folder.clone(), order.clone());
            ui::work(move || folder::set_order(&folder, &wanted)).await?;
            if self.widget {
                self.update(false).await;
            } else if Rc::ptr_eq(&shown, &self.shown()) && !self.closing.get() {
                let mut contents = (*shown.contents).clone();
                contents.entries.sort_by_key(|entry| order.iter().position(|path| *path == entry.path));
                self.refit(contents)?;
            }
        }
        self.arrange();
        self.receive(vec![item]).await
    }

    fn replace(&self, shown: Shown) {
        let most = shown.plan.most_scrolled();
        let count = shown.contents.entries.len();
        self.scrolled.set(self.scrolled.get().min(most));
        self.focus.set(self.focus.get().filter(|f| *f < count));
        if matches!(self.press.get(), Press::Entry(..)) {
            self.press.set(Press::None); // it may be another one now
        }
        self.touches.borrow_mut().clear();
        if !self.naming.get() {
            self.named.set(shown.contents.title.is_some()); // the settings switch it, too
        }
        self.shown.replace(Rc::new(shown));
        self.hover(None);
    }

    /// Other contents in the window of the opened folder. They never need more room, so the window keeps its size,
    /// and the picture of the screen that it has is enough.
    fn refit(&self, contents: Contents) -> Result<()> {
        let Some(panels) = self.panels.upgrade() else { return Ok(()) };
        let former = self.shown().plan.clone();
        let mut shown = Shown::new(&panels.gfx, contents, None, self.scale)?;
        let plan = Rc::make_mut(&mut shown.plan);
        // The left edge of the glass stays, and the title over its middle.
        (plan.width, plan.height) = (former.width, former.height);
        self.change.take(); // the opened folder has the same window all the time
        self.replace(shown);
        let frames = self.frames.take();
        match frames {
            Some(frames) => self.glaze(frames.into_behind()),
            None => Ok(()),
        }
    }
}

// ---- mouse and keyboard

impl Panel {
    fn hit(&self, point: POINT) -> Option<usize> {
        if self.change.borrow().is_some() {
            return None;
        }
        let (plan, scrolled) = (self.shown().plan.clone(), self.scrolled.get());
        if self.widget { plan.hit_closely(point, scrolled) } else { plan.hit(point, scrolled) }
    }

    fn hit_on_screen(&self, mut point: POINT) -> Option<usize> {
        unsafe { _ = ScreenToClient(self.window, &mut point) };
        self.hit(point)
    }

    fn hover(&self, entry: Option<usize>) {
        let entry = entry.filter(|_| !self.closing.get());
        if self.hovered.replace(entry) == entry {
            return;
        }
        if let Some(entry) = entry {
            let mut touches = self.touches.borrow_mut();
            if !touches.iter().any(|t| t.entry == entry) {
                touches.push(Touch::new(entry));
            }
        }
        self.show_tip(entry);
        self.animate();
    }

    fn show_tip(&self, entry: Option<usize>) {
        if cfg!(test) || self.gone.get() || entry.is_none() && self.tip.get().is_none() {
            return;
        }
        if let Some(tip) = self.tip.get_or_init(|| Tip::new(self.window).ok()) {
            let shown = self.shown();
            tip.show(entry.and_then(|i| {
                let area = on_screen(shown.plan.cells.get(i)?.offset(0.0, -self.scrolled.get()), POINT::default());
                Some((shown.contents.entries.get(i)?.name.as_str(), area))
            }));
        }
    }

    fn moved(&self, point: POINT) {
        if !self.inside.replace(true) {
            live::watch_leaving(self.window);
            // Icons under the widget may have moved since the last look.
            if self.widget && self.is_calm() {
                self.start(|me| async move { Ok(me.look_behind().await) });
            }
        }
        let far = |from: POINT| unsafe { (point.x - from.x).abs() >= GetSystemMetrics(SM_CXDRAG) || (point.y - from.y).abs() >= GetSystemMetrics(SM_CYDRAG) };
        match self.press.get() {
            Press::Carry(held) => {
                // Where the window is, not where it will be with the next frame: Windows has counted the point from there.
                let mut cursor = point;
                unsafe { _ = ClientToScreen(self.window, &mut cursor) };
                let at = POINT { x: cursor.x - held.x, y: cursor.y - held.y };
                if self.at.replace(at) != at {
                    self.animate();
                }
            }
            Press::Entry(entry, from) if far(from) && !self.closing.get() => {
                self.press.set(Press::None);
                unsafe { _ = ReleaseCapture() };
                self.drag(entry, from);
            }
            _ => self.hover(self.hit(point)),
        }
    }

    fn pressed(&self, point: POINT) {
        if self.closing.get() || self.dragging.get() || self.change.borrow().is_some() {
            return;
        }
        match self.hit(point) {
            Some(entry) => {
                self.press.set(Press::Entry(entry, point));
                self.hover(Some(entry));
                self.animate();
            }
            None if self.widget => {
                self.slide.take();
                self.desktop.take();
                self.press.set(Press::Carry(point));
                self.start(Self::fetch_desktop);
            }
            None => return,
        }
        unsafe { SetCapture(self.window) };
    }

    /// One picture of the whole desktop for all places the widget is carried over.
    async fn fetch_desktop(self: Rc<Self>) -> Result<()> {
        let ticket = next(&self.looks);
        if let Ok(desktop) = live::desktop(None).await {
            if self.looks.get() == ticket && matches!(self.press.get(), Press::Carry(_)) {
                self.desktop.replace(Some(Rc::new(desktop)));
                self.animate();
            }
        }
        Ok(())
    }

    /// Where the window is seen now.
    fn seen_at(&self) -> POINT {
        if let Some(change) = &*self.change.borrow() {
            return POINT { x: change.window.left, y: change.window.top };
        }
        let (at, (x, y)) = (self.at.get(), self.slide.get());
        POINT { x: at.x + x.at.round() as i32, y: at.y + y.at.round() as i32 }
    }

    /// One frame on the way into the cells; whether there is more to come.
    fn slide(&self, seconds: f32) -> bool {
        let Some(desktop) = self.desktop.borrow().clone().filter(|_| self.press.get() == Press::None) else { return false };
        let (mut x, mut y) = self.slide.get();
        let is_over = |spring: &Spring| spring.at.abs() < 0.5 && spring.speed.abs() < 10.0;
        if seconds <= 1.0 {
            x.step(0.0, std::f32::consts::TAU / 0.4, 0.85, seconds);
            y.step(0.0, std::f32::consts::TAU / 0.4, 0.85, seconds);
        }
        let rests = seconds > 1.0 || is_over(&x) && is_over(&y);
        self.slide.set(if rests { Default::default() } else { (x, y) });
        let (at, plan) = (self.seen_at(), self.shown().plan.clone());
        _ = self.glaze(piece(&desktop, RECT { left: at.x, top: at.y, right: at.x + plan.width, bottom: at.y + plan.height }, live::corner()));
        if rests {
            self.desktop.take();
            self.start(|me| async move { Ok(me.look_behind().await) });
        }
        !rests
    }

    /// While the widget is carried: the desktop at its present place under the glass. Until the picture of the desktop is there,
    /// the former one moves along.
    fn follow(&self) {
        if !matches!(self.press.get(), Press::Carry(_)) {
            return;
        }
        let desktop = self.desktop.borrow().clone();
        if let Some(desktop) = desktop {
            _ = self.glaze(piece(&desktop, self.area(), live::corner()));
        } else if self.frames.borrow().is_none() {
            let at = self.at.get();
            unsafe { _ = SetWindowPos(self.window, None, at.x, at.y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) };
        }
    }

    fn released(&self, point: POINT) {
        let press = self.press.get();
        if let Press::Entry(..) = press {
            self.press.set(Press::None);
        }
        unsafe { _ = ReleaseCapture() }; // ends a carry, see `let_go`
        self.let_go(); // if the mouse had been taken from us before
        if let Press::Entry(entry, _) = press {
            self.animate();
            if self.hit(point) == Some(entry) {
                self.launch(entry);
            }
        }
    }

    /// The mouse is no longer ours. A widget that was carried goes to its place there.
    fn let_go(&self) {
        let press = self.press.replace(Press::None);
        if press == Press::None || self.closing.get() {
            return;
        }
        if let Press::Carry(_) = press {
            let from = self.at.get();
            self.settle(from);
            let (to, is_pictured) = (self.at.get(), self.desktop.borrow().is_some());
            if is_pictured {
                let way = |from: i32, to: i32| Spring { at: (from - to) as f32, speed: 0.0 };
                self.slide.set((way(from.x, to.x), way(from.y, to.y))); // when it is there it looks behind itself once more
            }
            let (folder, (x, y)) = (self.folder.clone(), self.units());
            self.position.set(Some((x, y)));
            let saved = ui::work(move || folder::set_position(&folder, x, y));
            self.start(move |me| async move {
                if !is_pictured {
                    me.look_behind().await;
                }
                saved.await
            });
        }
        self.animate();
    }

    /// False if the key means nothing here.
    fn key(&self, key: VIRTUAL_KEY) -> bool {
        let (shown, now) = (self.shown(), self.focus.get());
        let (count, columns) = (shown.contents.entries.len(), shown.plan.columns);
        let back = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
        let to = match key {
            VK_ESCAPE if !self.widget => { // a widget gets the keys when its menu closes
                self.collapse();
                return true;
            }
            VK_RETURN | VK_SPACE => {
                now.map(|entry| self.launch(entry));
                return true;
            }
            VK_TAB | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN if count == 0 => return true,
            VK_TAB => step(now, key, back, count, columns),
            VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN => step(now, key, false, count, columns),
            _ => return false,
        };
        self.focus.set(Some(to));
        let (cell, area) = (shown.plan.cells[to], shown.plan.shown);
        let (above, below) = (cell.y - self.scrolled.get() - area.y, cell.y + cell.h - self.scrolled.get() - area.y - area.h);
        self.scroll_by(if above < 0.0 { above } else { below.max(0.0) });
        self.animate();
        access::focused(self.window, to);
        true
    }

    fn scroll_by(&self, by: f32) {
        let scrolled = (self.scrolled.get() + by).round().clamp(0.0, self.shown().plan.most_scrolled());
        if self.scrolled.replace(scrolled) != scrolled {
            self.animate();
        }
    }

    /// Where a menu that was asked for with a key opens: at the picture of the item, or in the middle.
    fn menu_place(&self, entry: Option<usize>) -> POINT {
        let shown = self.shown();
        let area = match entry.and_then(|i| shown.plan.cells.get(i)) {
            Some(cell) => shown.plan.icon.offset(cell.x, cell.y - self.scrolled.get()),
            None => shown.plan.glass,
        };
        let ((x, y), at) = (area.center(), self.at.get());
        POINT { x: at.x + x as i32, y: at.y + y as i32 }
    }
}

/// The entry that a key leads to; none has the focus at first.
fn step(now: Option<usize>, key: VIRTUAL_KEY, back: bool, count: usize, columns: usize) -> usize {
    let last = count - 1;
    let Some(now) = now else { return if back { last } else { 0 } };
    match key {
        VK_TAB if back => (now + last) % count,
        VK_TAB => (now + 1) % count,
        VK_LEFT if now % columns > 0 => now - 1,
        VK_RIGHT if now % columns < columns - 1 => (now + 1).min(last),
        VK_UP if now >= columns => now - columns,
        VK_DOWN if now / columns < last / columns => (now + columns).min(last), // the last row may be shorter
        _ => now,
    }
}

/// Of a window on the screen.
fn area_of(plan: &Plan, at: POINT) -> RECT {
    RECT { left: at.x, top: at.y, right: at.x + plan.width, bottom: at.y + plan.height }
}

fn union(a: RECT, b: RECT) -> RECT {
    RECT { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) }
}

/// The part of a picture of the desktop, which begins at `corner` of the screen; black outside of it.
pub(crate) fn piece(desktop: &Picture, area: RECT, corner: POINT) -> Picture {
    let mut piece = Picture::new((area.right - area.left) as usize, (area.bottom - area.top) as usize);
    let (left, top) = (area.left - corner.x, area.top - corner.y);
    let from = left.clamp(0, desktop.width as i32);
    let length = ((left + piece.width as i32).clamp(from, desktop.width as i32) - from) as usize * 4;
    let stride = piece.width * 4;
    for (y, row) in piece.pixels.chunks_exact_mut(stride).enumerate() {
        let y = top + y as i32;
        if length > 0 && (0..desktop.height as i32).contains(&y) {
            let start = (y as usize * desktop.width + from as usize) * 4;
            row[(from - left) as usize * 4..][..length].copy_from_slice(&desktop.pixels[start..][..length]);
        }
        row.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    }
    piece
}

// ---- what is done with items and folders

impl Panel {
    /// Opens an entry, as a click does.
    fn launch(&self, entry: usize) {
        let shown = self.shown();
        let (Some(item), Some(cell), Some(panels)) = (shown.contents.entries.get(entry), shown.plan.cells.get(entry), self.panels.upgrade()) else { return };
        if self.closing.get() {
            return;
        }
        if self.widget {
            let twice = Duration::from_millis(unsafe { GetDoubleClickTime() } as u64);
            if self.launched.borrow().as_ref().is_some_and(|(path, when)| *path == item.path && when.elapsed() < twice) {
                return; // a double click is one launch
            }
            self.launched.replace(Some((item.path.clone(), Instant::now())));
        } else {
            self.collapse();
        }
        if !item.ours {
            panels.launcher.start(item.path.clone(), on_screen(shown.plan.icon.offset(cell.x, cell.y - self.scrolled.get()), self.at.get()));
        }
        let path = item.path.clone();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let opened = ui::work(move || widget::open_item(&path));
        ui::spawn(async move {
            if let Err(error) = opened.await {
                ui::tell(&error.message(), &name, MB_OK | MB_ICONERROR);
            }
            Ok(())
        });
    }

    /// An opened folder does not close until [`Panel::free`].
    fn hold(&self) {
        self.busy.set(self.busy.get() + 1);
    }

    /// Closes the opened folder if another window has come to the front meanwhile.
    fn free(&self) {
        self.busy.set(self.busy.get() - 1);
        if self.busy.get() > 0 || self.closing.get() {
            return;
        }
        if self.widget {
            self.inside.set(false); // whoever had the mouse may have swallowed its leaving; the next move tells
            self.animate(); // to its rest
        } else if !live::is_in_front(self.window) {
            self.collapse();
        }
    }

    fn accept_drops(&self) {
        if self.widget && !self.gone.get() {
            // One without drops is better than none.
            let me = self.me.get().cloned().unwrap_or_default();
            let tell = move |guests| _ = me.upgrade().map(|panel| panel.guests(guests));
            _ = widget::told_target(&self.folder, tell).and_then(|target| unsafe { RegisterDragDrop(self.window, &target) });
        }
    }

    fn away(&self) -> Vec<usize> {
        let (away, shown) = (self.away.borrow(), self.shown());
        away.iter().filter_map(|path| shown.contents.entries.iter().position(|entry| entry.path == *path)).collect()
    }

    /// Lets the item fly with the mouse, if it can. Then it is no longer to be seen here.
    fn lift(&self, entry: usize, from: POINT) {
        let (shown, Some(panels)) = (self.shown(), self.panels.upgrade()) else { return };
        let (Some(item), Some(cell)) = (shown.contents.entries.get(entry), shown.plan.cells.get(entry)) else { return };
        if !panels.combiner.can_fly() {
            return;
        }
        let at = self.at.get();
        let area = on_screen(shown.plan.icon.offset(cell.x, cell.y - self.scrolled.get()), at);
        // As the desktop will draw it, or it would be seen to change when it has landed there.
        let Some(picture) = picture_of(&panels.place, &item.path, area.right - area.left).or(item.picture.clone()) else { return };
        panels.desk.carry(Icon { path: item.path.clone(), area, picture }, POINT { x: at.x + from.x, y: at.y + from.y }, Combiner::listener());
        self.away.replace(vec![item.path.clone()]);
        self.animate();
    }

    /// Shows an item again that was dragged out: it has come back, at once or by another drag, or it is no longer among the others and may
    /// come back one day.
    async fn until_it_is_back(self: Rc<Self>, path: PathBuf) -> Result<()> {
        // It takes a moment to go.
        for _ in 0..12 {
            ui::sleep(50).await;
            if !path.exists() {
                if self.widget {
                    self.update(false).await; // sooner than the next child has done its work
                }
                break;
            }
        }
        while !self.gone.get() && !path.exists() && self.shown().contents.entries.iter().any(|entry| entry.path == path) {
            ui::sleep(50).await;
        }
        if self.away.borrow().contains(&path) && self.own.borrow().as_ref() != Some(&path) {
            self.away.borrow_mut().retain(|other| *other != path);
            if self.widget {
                self.look_behind().await; // at rest it has no picture to draw with
            }
            self.animate();
        }
        Ok(())
    }

    /// Drags an entry out, until it is dropped. `from` is where in the window it was seized.
    fn drag(&self, entry: usize, from: POINT) {
        let Some(path) = self.shown().contents.entries.get(entry).map(|e| e.path.clone()) else { return };
        self.hover(None);
        self.hold();
        self.dragging.set(true);
        if self.widget {
            // Letting go over the widget must not "move" the item to where it already is.
            unsafe { _ = RevokeDragDrop(self.window) };
        } else {
            self.start(Self::watch_drag);
        }
        self.lift(entry, from);
        self.own.replace(Some(path.clone()));
        self.start(Self::follow_own);
        let done = widget::drag_out(self.window, &path);
        self.dragging.set(false);
        self.own.take();
        let is_cancelled = drag_button_is_down(); // by a key, or it would be up
        let hole = self.hole.get().filter(|_| !is_cancelled);
        if !self.closing.get() && (hole.is_some() || is_cancelled) {
            self.start(move |me| me.put_down(path, hole));
        } else {
            self.arrange();
            self.start(move |me| me.until_it_is_back(path));
        }
        self.accept_drops();
        if self.carried_out.get() {
            self.destroy();
        }
        self.free();
        if let Err(error) = done {
            ui::report(&error);
        }
    }

    /// Gets the opened folder out of the way once the item has left it, so that the drop reaches the desktop.
    async fn watch_drag(self: Rc<Self>) -> Result<()> {
        while self.dragging.get() && !self.closing.get() {
            let (mut cursor, glass) = (POINT::default(), self.shown().plan.glass_at(self.at.get()));
            unsafe { GetCursorPos(&mut cursor)? };
            if !(glass.left..glass.right).contains(&cursor.x) || !(glass.top..glass.bottom).contains(&cursor.y) {
                unsafe {
                    // An opacity of 0 alone may not let the mouse through.
                    let style = GetWindowLongPtrW(self.window, GWL_EXSTYLE);
                    SetWindowLongPtrW(self.window, GWL_EXSTYLE, style | WS_EX_TRANSPARENT.0 as isize);
                }
                self.carried_out.set(true);
                if ui::animations_are_on() { self.collapse() } else { self.animate() } // back into its icon, as on iOS
                break;
            }
            ui::sleep(30).await;
        }
        Ok(())
    }

    async fn menu(self: Rc<Self>, at: POINT, entry: Option<usize>) -> Result<()> {
        let Some(panels) = self.panels.upgrade() else { return Ok(()) };
        if self.closing.get() || self.busy.get() > 0 {
            return Ok(());
        }
        let shown = self.shown();
        let entry = entry.and_then(|i| shown.contents.entries.get(i)).cloned();
        let on_desktop = self.folder.parent().is_some_and(|p| same(p, &panels.place.desktop));
        let now = rows(self.widget, on_desktop, self.named.get(), entry.as_ref());
        let (me, chosen) = (Rc::downgrade(&self), entry.clone());
        let toggle = move |_| {
            let Some(panel) = me.upgrade() else { return vec![] };
            panel.toggle_name();
            rows(panel.widget, on_desktop, panel.named.get(), chosen.as_ref())
        };
        self.hold();
        let choice = menu::show(panels.gfx.clone(), self.window, at, now, toggle).await;
        let done = match choice {
            Err(error) => Err(error),
            _ if self.closing.get() => Ok(()),
            Ok(Some(PIN)) if self.widget => panels.alone(self.clone().unpin()).await,
            Ok(Some(PIN)) => panels.clone().alone(self.clone().pin()).await,
            Ok(Some(EXPLORE)) => {
                let folder = self.folder.clone();
                ui::work(move || widget::explore(&folder)).await
            }
            Ok(Some(DELETE)) => match entry {
                Some(entry) => self.remove(entry.path).await,
                None => Ok(()),
            },
            Ok(_) => Ok(()),
        };
        self.free();
        done
    }

    /// Shows or hides the name. The opened folder at once, a widget when it is written down. Clicks that come faster than that are not lost.
    fn toggle_name(&self) {
        let on = !self.named.get();
        self.named.set(on);
        if !self.widget {
            let mut contents = (*self.shown().contents).clone();
            contents.title = on.then(|| contents.name());
            _ = self.refit(contents);
        }
        if self.naming.replace(true) {
            return;
        }
        self.start(|me| async move {
            let done = loop {
                let (folder, on) = (me.folder.clone(), me.named.get());
                let done = ui::work(move || folder::set_shows_name(&folder, on)).await;
                if done.is_err() || me.named.get() == on {
                    break done;
                }
            };
            me.naming.set(false);
            if me.widget {
                me.update(true).await;
            }
            done
        });
    }

    async fn remove(self: &Rc<Self>, path: PathBuf) -> Result<()> {
        let owner = self.window.0 as isize;
        // Explorer has shown its own error, if there was one; what counts is what is there afterwards.
        _ = ui::work(move || widget::delete(HWND(owner as _), &path)).await;
        if self.closing.get() {
            return Ok(());
        }
        if self.widget {
            self.update(false).await;
            return Ok(());
        }
        let mut contents = (*self.shown().contents).clone();
        let paths: Vec<_> = contents.entries.iter().map(|e| e.path.clone()).collect();
        let mut there = ui::work(move || paths.iter().map(|p| p.symlink_metadata().is_ok()).collect::<Vec<_>>()).await.into_iter();
        contents.entries.retain(|_| there.next().unwrap_or(true));
        if self.closing.get() || contents.entries.len() == self.shown().contents.entries.len() {
            return Ok(());
        }
        contents.title = self.named.get().then(|| contents.name()); // it may have been switched meanwhile
        self.refit(contents)
    }

    /// The opened folder becomes a widget in its place. Its icon is hidden only once the widget is there.
    async fn pin(self: Rc<Self>) -> Result<()> {
        let Some(panels) = self.panels.upgrade() else { return Ok(()) };
        if panels.is_suspended() {
            return Ok(());
        }
        let (folder, (x, y)) = (self.folder.clone(), self.units());
        ui::work(move || folder::set_position(&folder, x, y)).await?;
        if panels.widget_of(&self.folder).is_none() && !panels.make_widget(self.folder.clone()).await? {
            return Ok(());
        }
        let folder = self.folder.clone();
        ui::work(move || folder::set_widget(&folder, true)).await?;
        self.destroy();
        Ok(())
    }

    /// The widget becomes an ordinary icon again.
    async fn unpin(self: Rc<Self>) -> Result<()> {
        let folder = self.folder.clone();
        ui::work(move || folder::set_widget(&folder, false)).await?;
        // Explorer decides where the icon comes back, so the widget simply shrinks into its own middle.
        let ((x, y), size) = (self.shown().plan.glass.center(), 48.0 * self.scale);
        self.icon.set(Rect::new(x - size / 2.0, y - size / 2.0, size, size));
        self.collapse();
        Ok(())
    }
}

const PIN: usize = 0;
const EXPLORE: usize = 2;
const DELETE: usize = 3;

/// The menu of a panel, opened on an entry or beside them.
fn rows(widget: bool, on_desktop: bool, named: bool, entry: Option<&Entry>) -> Vec<Row> {
    let row = |text: &str| Row { text: text.into(), checked: false, enabled: true, danger: false, stays: false };
    let mut rows = vec![
        Row { checked: widget, enabled: on_desktop, ..row("Widget on the desktop") },
        Row { checked: named, stays: true, ..row("Show name") },
        row("Open in Explorer"),
    ];
    if let Some(entry) = entry {
        let what = if is_shortcut(&entry.path) { "Delete shortcut" } else { "Delete" };
        rows.push(Row { danger: true, ..row(&format!("{what} “{}”", entry.name)) });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::ui::{Ui, quit, sleep, spawn};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};

    struct Test {
        panels: Rc<Panels>,
        folder: TestFolder,
    }

    impl Test {
        /// An iOS folder on the desktop of the test.
        fn folder(&self, name: &str, items: &[&str]) -> PathBuf {
            let folder = self.panels.place.desktop.join(name);
            std::fs::create_dir(&folder).unwrap();
            let ini: Vec<u8> = "\u{FEFF}[.ShellClassInfo]\r\nDirectoryClass=IosFolder\r\nIconResource=.icon-1.ico,0\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
            std::fs::write(folder.join("desktop.ini"), ini).unwrap();
            crate::shell::change_attributes(&folder.join("desktop.ini"), windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN, Default::default()).unwrap();
            items.iter().for_each(|item| std::fs::write(folder.join(item), "x").unwrap());
            folder
        }

        fn opened(&self) -> Option<Rc<Panel>> {
            self.panels.opened.borrow().upgrade().filter(|p| !p.gone.get())
        }

        fn widget(&self, folder: &Path) -> Rc<Panel> {
            self.panels.widget_of(folder).expect("there is a widget")
        }
    }

    /// Windows are made here but never shown, see [`live`].
    fn run<T: Future<Output = Result<()>> + 'static>(task: impl FnOnce(Test) -> T) {
        let ui = Ui::start().unwrap();
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        let gfx = Rc::new(Gfx::new().unwrap());
        let desk = Desk::new(place.clone());
        let combiner = Combiner::new(place.clone(), gfx.clone(), desk.clone());
        let panels = Panels::new(place.clone(), gfx.clone(), desk, Launcher::new(place, gfx), combiner);
        let task = task(Test { panels, folder });
        spawn(async {
            task.await.unwrap();
            quit();
            Ok(())
        });
        ui.run();
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..300 {
            if done() {
                return;
            }
            sleep(10).await;
        }
        panic!("{what}");
    }

    /// Opens the menu with the right button at a point of the panel and chooses a row with the keys.
    async fn choose(panel: &Panel, mut at: POINT, row: usize) {
        unsafe { _ = ClientToScreen(panel.window, &mut at) };
        send(panel, WM_CONTEXTMENU, 0, at);
        let mut menu = HWND::default();
        until("there is a menu", || {
            menu = unsafe { FindWindowExW(None, None, windows::core::w!("WindIos"), windows::core::w!("Wind-Ios")) }.unwrap_or_default();
            exists(menu) && unsafe { GetWindow(menu, GW_OWNER) }.is_ok_and(|owner| owner == panel.window)
        })
        .await;
        let key = |key: VIRTUAL_KEY| unsafe { SendMessageW(menu, WM_KEYDOWN, Some(WPARAM(key.0 as usize)), None) };
        (0..=row).for_each(|_| _ = key(VK_DOWN));
        key(VK_RETURN);
        until("the menu has done its work", || panel.busy.get() == 0).await;
    }

    fn send(panel: &Panel, kind: u32, w: usize, point: POINT) {
        unsafe { SendMessageW(panel.window, kind, Some(WPARAM(w)), Some(LPARAM((point.y << 16 | point.x & 0xFFFF) as isize))) };
    }

    fn exists(window: HWND) -> bool {
        unsafe { IsWindow(Some(window)) }.as_bool()
    }

    const HERE: POINT = POINT { x: 600, y: 500 };
    /// Behind the last item of any widget.
    const END: POINT = POINT { x: 5000, y: 5000 };

    /// Checks 33 and 34.
    #[test]
    fn only_an_item_can_be_deleted() {
        let entry = |path: &str| Entry { path: path.into(), name: folder::name_of(Path::new(path)), picture: None, ours: false };
        for widget in [true, false] {
            let beside = rows(widget, true, true, None);
            assert_eq!(beside.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(), ["Widget on the desktop", "Show name", "Open in Explorer"]);
            assert!(beside[PIN].checked == widget && beside[1].checked && beside[1].stays && !beside.iter().any(|r| r.danger));
            for (path, text) in [(r"C:\a\one.LNK", "Delete shortcut “one”"), (r"C:\a\b.url", "Delete shortcut “b”"), (r"C:\a\c.txt", "Delete “c.txt”")] {
                let on = rows(widget, true, false, Some(&entry(path)));
                assert!(on.len() == 4 && on[DELETE].text == text && on[DELETE].danger && !on[1].checked);
            }
        }
        assert!(!rows(false, false, true, None)[PIN].enabled); // in another folder
    }

    #[test]
    fn keys_lead_through_all_items() {
        let go = |now, key| step(now, key, false, 8, 3); // the last row has two
        assert_eq!([go(None, VK_TAB), go(Some(7), VK_TAB), go(Some(2), VK_RIGHT), go(Some(3), VK_LEFT), go(Some(1), VK_UP)], [0, 0, 2, 3, 1]);
        assert_eq!([go(Some(1), VK_DOWN), go(Some(5), VK_DOWN), go(Some(7), VK_DOWN), go(Some(7), VK_RIGHT), go(Some(4), VK_UP)], [4, 7, 7, 7, 1]);
        assert_eq!([step(Some(0), VK_TAB, true, 8, 3), step(None, VK_TAB, true, 8, 3), step(Some(0), VK_DOWN, false, 1, 3)], [7, 7, 0]);
    }

    #[test]
    fn a_piece_of_the_desktop_may_reach_over_its_edge() {
        let mut desktop = Picture::new(30, 20);
        desktop.pixels.chunks_exact_mut(4).enumerate().for_each(|(i, p)| p[..2].copy_from_slice(&[(i % 30) as u8, (i / 30) as u8]));
        let corner = POINT { x: -10, y: 0 };
        for (left, top) in [(-5, 3), (-15, -4), (15, 15), (40, 0), (-60, 0), (0, 50)] {
            let part = piece(&desktop, RECT { left, top, right: left + 12, bottom: top + 9 }, corner);
            assert_eq!((part.width, part.height), (12, 9));
            for (i, pixel) in part.pixels.chunks_exact(4).enumerate() {
                let (x, y) = (left + 10 + i as i32 % 12, top + i as i32 / 12);
                let inside = (0..30).contains(&x) && (0..20).contains(&y);
                assert_eq!(pixel, if inside { [x as u8, y as u8, 0, 255] } else { [0, 0, 0, 255] });
            }
        }
    }

    #[test]
    fn a_folder_opens_and_closes_again() {
        run(|t| async move {
            let folder = t.folder("Games", &["a.txt", "b.lnk"]);
            t.panels.clone().open(folder.clone(), HERE, false).await?;
            let first = t.opened().unwrap();
            assert_eq!((first.shown().contents.entries.len(), first.accessible().unwrap().parts()[1].name.as_str()), (2, "b"));
            until("the spring comes to rest", || first.spring.get().at == 1.0 && !first.moving.get()).await;
            assert!(first.visible.get() && first.frames.borrow().is_some());

            // Hovering, pressing, keys.
            let cell = first.shown().plan.cells[1];
            let point = POINT { x: cell.x as i32 + 30, y: cell.y as i32 + 30 };
            send(&first, WM_MOUSEMOVE, 0, point);
            send(&first, WM_LBUTTONDOWN, 0, point);
            assert!(first.hovered.get() == Some(1) && first.press.get() == Press::Entry(1, point));
            send(&first, WM_LBUTTONUP, 0, POINT { x: 30, y: 30 }); // let go elsewhere: nothing opens
            send(&first, WM_MOUSELEAVE, 0, POINT::default());
            assert!(first.press.get() == Press::None && !first.closing.get());
            until("the field fades", || first.touches.borrow().is_empty() && !first.moving.get()).await;
            send(&first, WM_KEYDOWN, VK_RIGHT.0 as usize, POINT::default());
            assert_eq!(first.accessible().unwrap().focus(), Some(0));

            // Another one closes it; the last one asked for wins.
            let other = t.folder("Other", &[]);
            spawn(t.panels.clone().open(folder.clone(), HERE, false));
            until("the first is asked for", || t.panels.asked.get() == 2).await;
            t.panels.clone().open(other.clone(), HERE, false).await?;
            sleep(100).await;
            assert!(!exists(first.window) && first.frames.borrow().is_none());
            let second = t.opened().unwrap();
            assert!(second.folder == other && second.accessible().unwrap().parts()[0].role == Role::Text);

            // Something is open that belongs to it, then not any more.
            second.hold();
            send(&second, WM_ACTIVATE, WA_INACTIVE as usize, POINT::default());
            assert!(!second.closing.get());
            second.free();
            send(&second, WM_ACTIVATE, WA_INACTIVE as usize, POINT::default());
            send(&second, WM_KEYDOWN, VK_ESCAPE.0 as usize, POINT::default());
            until("it goes back into the icon", || !exists(second.window)).await;

            t.panels.clone().open(t.folder.join("no such folder"), HERE, false).await?; // no error, no window
            assert!(t.opened().is_none());
            Ok(())
        });
    }

    #[test]
    fn widgets_follow_their_folders() {
        run(|t| async move {
            let (a, b) = (t.folder("A", &["1.txt"]), t.folder("B", &[]));
            folder::set_widget(&a, true)?;
            folder::set_widget(&b, true)?;
            folder::set_position(&a, 100.0, 120.0)?;
            // Asked twice at the same time: still one for each.
            spawn(t.panels.clone().sync_widgets());
            t.panels.clone().sync_widgets().await?;
            until("both are there", || t.panels.widgets().len() == 2 && !t.panels.working.get()).await;
            let (first, second) = (t.widget(&a), t.widget(&b));
            until("they are at rest", || first.visible.get() && first.frames.borrow().is_none() && !first.moving.get()).await;
            assert!((first.at.get().x, first.at.get().y) == (100, 120) && t.panels.later.is_running());
            assert!(second.shown().plan.glass_at(second.at.get()).left > 100);

            // The same signature: nothing is loaded. Another item: it is.
            let before = first.shown();
            t.panels.clone().sync_widgets().await?;
            assert!(Rc::ptr_eq(&before, &first.shown()));
            std::fs::write(a.join("2.txt"), "x").unwrap();
            folder::set_widget(&b, false)?;
            t.panels.clone().sync_widgets().await?;
            assert!(first.shown().contents.entries.len() == 2 && !exists(second.window) && t.panels.widgets().len() == 1);

            // The desktop cannot be read for a moment: that does not mean that there are no folders.
            let (desktop, away) = (t.panels.place.desktop.clone(), t.folder.join("away"));
            std::fs::rename(&desktop, &away)?;
            assert!(t.panels.clone().sync_widgets().await.is_err() && exists(first.window));
            std::fs::rename(&away, &desktop)?;

            // The mouse brings the pictures back, and takes them along.
            send(&first, WM_MOUSEMOVE, 0, POINT { x: 60, y: 90 });
            until("there is a picture", || first.frames.borrow().is_some()).await;
            send(&first, WM_MOUSELEAVE, 0, POINT::default());
            until("it is at rest", || first.frames.borrow().is_none()).await;

            // While icons are switched or Explorer goes there are none, whoever asks.
            t.panels.suspend();
            assert!(!exists(first.window) && t.panels.widgets.borrow().is_empty());
            t.panels.clone().sync_widgets().await?;
            t.panels.clone().refresh_widgets().await?;
            assert!(t.panels.widgets().is_empty());
            t.panels.resume();
            spawn(t.panels.clone().sync_widgets());
            sleep(1).await;
            t.panels.suspend(); // in the middle of it
            sleep(200).await;
            assert!(t.panels.widgets().is_empty() && !t.panels.working.get());
            t.panels.resume();
            t.panels.clone().sync_widgets().await?;
            assert!(t.widget(&a).visible.get());
            t.panels.close_all();
            assert!(t.panels.widgets().is_empty());
            Ok(())
        });
    }

    #[test]
    fn a_widget_makes_room_for_what_is_held_over_it() {
        run(|t| async move {
            let a = t.folder("A", &["1.txt", "2.txt", "3.txt", "5.txt", "6.txt"]);
            folder::set_widget(&a, true)?;
            folder::set_position(&a, 100.0, 120.0)?;
            t.panels.clone().sync_widgets().await?;
            let widget = t.widget(&a);
            until("it lies there", || !widget.moving.get()).await;
            let height = || {
                let mut area = RECT::default();
                unsafe { _ = GetWindowRect(widget.window, &mut area) };
                area.bottom - area.top
            };
            let is_there = |t: f32| widget.change.borrow().as_ref().is_some_and(|change| change.spring.at == t);
            let small = height();
            widget.guests(Guests::Over(1, END)); // there is room
            sleep(250).await;
            assert!(widget.change.borrow().is_none());
            widget.guests(Guests::Gone);

            std::fs::write(a.join("7.txt"), "x").unwrap();
            t.panels.clone().sync_widgets().await?;
            until("the new one has come", || widget.change.borrow().is_none() && widget.shown().contents.entries.len() == 6).await;
            assert_eq!(height(), small);
            widget.guests(Guests::Over(1, END));
            until("it has grown", || is_there(1.0) && !widget.moving.get()).await;
            assert!(height() == small + 96 && widget.shown().contents.entries.len() == 6 && widget.frames.borrow().is_some());
            send(&widget, WM_LBUTTONDOWN, 0, POINT { x: 40, y: 40 });
            assert!(widget.press.get() == Press::None);
            widget.guests(Guests::Gone);
            until("it is as before", || widget.change.borrow().is_none()).await;
            sleep(50).await;
            assert_eq!(height(), small);

            // Only passing by, then let go: the size stays and the others move aside.
            widget.guests(Guests::Over(1, END));
            widget.guests(Guests::Gone);
            sleep(250).await;
            assert!(widget.change.borrow().is_none());
            widget.guests(Guests::Over(1, END));
            until("it has grown again", || is_there(1.0)).await;
            widget.guests(Guests::Dropped);
            sleep(150).await;
            assert!(is_there(1.0));
            std::fs::write(a.join("4.txt"), "x").unwrap();
            until("it is taken in", || widget.shown().contents.entries.len() == 7).await;
            assert_eq!(height(), small + 96);
            until("it is at rest", || widget.change.borrow().is_none()).await;
            sleep(50).await;
            assert!(height() == small + 96 && widget.guests.get() == 0 && widget.at.get() == POINT { x: 100, y: 120 });

            // Shorter again without it.
            std::fs::remove_file(a.join("4.txt")).unwrap();
            t.panels.clone().sync_widgets().await?;
            assert!(widget.change.borrow().is_some() && height() == small + 96);
            until("it is short", || widget.change.borrow().is_none()).await;
            sleep(50).await;
            assert_eq!(height(), small);
            t.panels.close_all();
            Ok(())
        });
    }

    /// It lies where it was let go, not where its name would come.
    #[test]
    fn things_stay_where_they_are_put() {
        run(|t| async move {
            let a = t.folder("A", &["b.txt", "c.txt", "d.txt"]);
            folder::set_widget(&a, true)?;
            folder::set_position(&a, 100.0, 120.0)?;
            t.panels.clone().sync_widgets().await?;
            let widget = t.widget(&a);
            until("it lies there", || !widget.moving.get()).await;
            let names = |p: &Panel| p.shown().contents.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>().join(" ");
            let on = |p: &Panel, n: usize| { let (c, at) = (p.shown().plan.cells[n], p.at.get()); POINT { x: at.x + c.x as i32 + 40, y: at.y + c.y as i32 + 30 } };
            let goal = |p: &Panel, n: usize| p.change.borrow().as_ref().map(|change| change.to.cells[n]);

            // The others make room where the mouse is, and follow it.
            widget.guests(Guests::Over(1, on(&widget, 1)));
            until("there is a hole", || widget.hole.get() == Some(1) && widget.change.borrow().is_some()).await;
            assert!(goal(&widget, 0) == Some(widget.shown().plan.cells[0]) && goal(&widget, 1) == Some(widget.shown().plan.cells[2]));
            widget.guests(Guests::At(on(&widget, 0)));
            assert!(widget.hole.get() == Some(0) && goal(&widget, 0) == Some(widget.shown().plan.cells[1]));
            widget.guests(Guests::Dropped);
            std::fs::write(a.join("z.txt"), "x").unwrap();
            until("it is taken in", || names(&widget) == "z.txt b.txt c.txt d.txt" && widget.change.borrow().is_none()).await;
            assert!(widget.away().is_empty() && widget.guests.get() == 0);
            std::fs::write(a.join("a.txt"), "x").unwrap(); // from elsewhere: to the end
            t.panels.clone().sync_widgets().await?;
            until("it has come to the end", || names(&widget) == "z.txt b.txt c.txt d.txt a.txt").await; // another look may have been under way

            // One of its own, in the widget and in the opened folder.
            t.panels.clone().open(a.clone(), HERE, false).await?;
            let opened = t.opened().unwrap();
            for (panel, from, to, after) in [(&widget, 4, 1, "z.txt a.txt b.txt c.txt d.txt"), (&opened, 0, 4, "a.txt b.txt c.txt d.txt z.txt")] {
                until("it is at rest", || panel.change.borrow().is_none() && !panel.moving.get()).await;
                send(panel, WM_MOUSEMOVE, 0, POINT { x: 60, y: 90 });
                if panel.widget {
                    t.panels.clone().sync_widgets().await?;
                } else {
                    panel.refit(contents::load(&t.panels.place, &t.panels.gfx, &a, false, None, panel.scale)?)?;
                }
                let item = panel.shown().contents.entries[from].path.clone();
                panel.away.replace(vec![item.clone()]);
                panel.own.replace(Some(item.clone()));
                panel.mouse.set(on(panel, to));
                panel.arrange();
                until("there is a hole", || panel.hole.get() == Some(to) && panel.change.borrow().is_some()).await;
                assert!(goal(panel, from) == Some(panel.shown().plan.cells[to]) && goal(panel, to) != Some(panel.shown().plan.cells[to]));
                panel.own.take();
                panel.me.get().and_then(Weak::upgrade).unwrap().put_down(item, Some(to)).await?;
                until("it lies there", || panel.change.borrow().is_none()).await;
                assert_eq!((names(panel).as_str(), panel.away(), panel.hole.get()), (after, vec![], None));
            }
            t.panels.close_all();
            Ok(())
        });
    }

    #[test]
    fn what_was_dragged_out_is_seen_when_it_comes_back() {
        run(|t| async move {
            let a = t.folder("A", &["1.txt", "2.txt"]);
            folder::set_widget(&a, true)?;
            t.panels.clone().sync_widgets().await?;
            let (widget, inside, outside) = (t.widget(&a), a.join("1.txt"), t.folder.join("1.txt"));
            for is_noticed in [true, false] {
                widget.away.replace(vec![inside.clone()]);
                std::fs::rename(&inside, &outside)?;
                widget.start(|me| me.until_it_is_back(a.join("1.txt")));
                sleep(150).await;
                assert!(widget.away() == [0] || widget.shown().contents.entries.len() == 1); // not to be seen
                if is_noticed {
                    t.panels.clone().sync_widgets().await?;
                    until("it is forgotten", || widget.away.borrow().is_empty()).await;
                }
                std::fs::rename(&outside, &inside)?;
                until("it is to be seen", || widget.away.borrow().is_empty()).await;
                t.panels.clone().sync_widgets().await?;
                assert!(widget.away().is_empty() && widget.shown().contents.entries.len() == 2);
            }
            t.panels.close_all();
            Ok(())
        });
    }

    #[test]
    fn a_widget_is_carried_and_remembers_its_place() {
        run(|t| async move {
            let a = t.folder("A", &["1.txt"]);
            folder::set_widget(&a, true)?;
            folder::set_position(&a, 100.0, 120.0)?;
            t.panels.clone().sync_widgets().await?;
            let widget = t.widget(&a);
            until("it lies there", || !widget.moving.get()).await;
            let free = POINT { x: 40, y: 40 };
            let start = widget.at.get();
            send(&widget, WM_LBUTTONDOWN, 0, free);
            assert_eq!(widget.press.get(), Press::Carry(free));
            for by in [10, 60] {
                send(&widget, WM_MOUSEMOVE, 1, POINT { x: free.x + by, y: free.y + by });
                sleep(60).await;
            }
            // The second point counts from the window, which had followed the first.
            assert_eq!(widget.at.get(), POINT { x: start.x + 70, y: start.y + 70 });
            assert!(widget.desktop.borrow().is_some() && widget.frames.borrow().is_some());
            widget.update(true).await; // must not pull it back
            assert_eq!(widget.at.get(), POINT { x: start.x + 70, y: start.y + 70 });
            send(&widget, WM_LBUTTONUP, 0, free);
            // Seen where it was let go, and from there without a jump into its place.
            assert!(widget.press.get() == Press::None);
            until("it has slid into its place", || widget.desktop.borrow().is_none() && widget.seen_at() == widget.at.get()).await;
            until("the place is written down", || folder::position(&a) == Some((170.0, 190.0))).await;
            widget.update(true).await;
            assert_eq!(widget.at.get(), POINT { x: 170, y: 190 });

            // Taken away in the middle of the way.
            send(&widget, WM_LBUTTONDOWN, 0, free);
            unsafe { DestroyWindow(widget.window)? };
            sleep(100).await;
            assert!(t.panels.widgets().is_empty() && widget.frames.borrow().is_none() && widget.desktop.borrow().is_none());
            Ok(())
        });
    }

    /// Both ways of the first entry of the menu, while others sync.
    #[test]
    fn a_folder_becomes_a_widget_and_an_icon_again() {
        run(|t| async move {
            let a = t.folder("A", &["1.txt"]);
            t.panels.clone().open(a.clone(), HERE, false).await?;
            let opened = t.opened().unwrap();
            spawn(t.panels.clone().sync_widgets());
            t.panels.clone().alone(opened.clone().pin()).await?;
            assert!(!exists(opened.window) && folder::is_widget(&a) && t.panels.widgets().len() == 1);
            let widget = t.widget(&a);
            assert!(widget.at.get() == opened.at.get() && widget.visible.get());

            send(&widget, WM_MOUSEMOVE, 0, POINT { x: 60, y: 90 });
            until("there is a picture", || widget.frames.borrow().is_some()).await;
            spawn(t.panels.clone().sync_widgets());
            send(&widget, WM_KEYDOWN, VK_ESCAPE.0 as usize, POINT::default());
            assert!(!widget.closing.get()); // only an opened folder closes by that
            t.panels.clone().alone(widget.clone().unpin()).await?;
            assert!(!folder::is_widget(&a) && t.panels.widget_of(&a).is_none());
            until("it shrinks", || !exists(widget.window)).await;
            assert!(t.panels.widgets().is_empty());

            t.panels.suspend();
            t.panels.clone().open(a.clone(), HERE, false).await?;
            t.panels.clone().alone(t.opened().unwrap().pin()).await?;
            assert!(t.panels.widgets().is_empty() && !folder::is_widget(&a) && t.opened().is_some());
            Ok(())
        });
    }

    /// Checks 35 and 36: in a widget and in an opened folder.
    #[test]
    fn a_deleted_item_leaves_the_panel() {
        run(|t| async move {
            let a = t.folder("A", &["one.lnk", "two.lnk", "three.lnk"]);
            folder::set_widget(&a, true)?;
            t.panels.clone().sync_widgets().await?;
            let widget = t.widget(&a);
            until("it lies there", || !widget.moving.get()).await;
            let item = |p: &Panel, i: usize| { let c = p.shown().plan.cells[i]; POINT { x: c.x as i32 + 40, y: c.y as i32 + 30 } };
            choose(&widget, item(&widget, 0), DELETE).await;
            let names = |p: &Panel| p.shown().contents.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
            assert!(!a.join("one.lnk").exists() && names(&widget) == ["three", "two"]);

            t.panels.clone().open(a.clone(), HERE, false).await?;
            let opened = t.opened().unwrap();
            let size = (opened.shown().plan.width, opened.shown().plan.height);
            until("it is open", || !opened.moving.get()).await;
            choose(&opened, item(&opened, 1), DELETE).await;
            assert!(!a.join("two.lnk").exists() && names(&opened) == ["three"] && a.join("three.lnk").exists());
            opened.remove(a.join("two.lnk")).await?; // it is gone already
            assert!(names(&opened) == ["three"] && (opened.shown().plan.width, opened.shown().plan.height) == size);

            // Two quick clicks on the name: the last one counts.
            opened.toggle_name();
            opened.toggle_name();
            assert!(opened.shown().contents.title.is_some());
            opened.toggle_name();
            assert!(opened.shown().contents.title.is_none() && (opened.shown().plan.width, opened.shown().plan.height) == size);
            until("it is written down", || !opened.naming.get()).await;
            assert!(!folder::shows_name(&t.panels.place, &a));
            widget.toggle_name();
            until("the widget shows what the folder says", || !widget.naming.get() && widget.shown().contents.title.is_some() == widget.named.get()).await;
            Ok(())
        });
    }

    #[test]
    fn a_hundred_panels_leave_nothing_behind() {
        run(|t| async move {
            let (a, b) = (t.folder("A", &["1.txt", "2.txt"]), t.folder("B", &["1.txt"]));
            folder::set_widget(&b, true)?;
            let objects = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
            let mut before = 0;
            for round in 0..50 {
                t.panels.clone().open(a.clone(), HERE, false).await?;
                t.panels.clone().sync_widgets().await?;
                let (opened, widget) = (t.opened().unwrap(), t.widget(&b));
                if round % 2 == 0 {
                    unsafe { DestroyWindow(opened.window)? }; // by somebody else, while it opens
                    unsafe { DestroyWindow(widget.window)? };
                }
                t.panels.close_all();
                t.panels.resume();
                assert!(!exists(opened.window) && !exists(widget.window));
                let left = (Rc::downgrade(&opened), Rc::downgrade(&widget));
                drop((opened, widget));
                until("both are freed", || left.0.upgrade().is_none() && left.1.upgrade().is_none()).await;
                if round == 5 {
                    before = objects();
                }
            }
            assert!(objects() <= before + 5, "{before} -> {}", objects());
            Ok(())
        });
    }
}
