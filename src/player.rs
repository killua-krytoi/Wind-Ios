//! The widget that shows what is playing (SPEC 30): its window, its place on the desktop and what the mouse does with it.
//!
//! [`crate::media`] tells what is playing, [`Scene`] draws it. It lives as the widgets of folders do, see [`crate::panel::Panels`].

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetDC, GetDeviceCaps, ReleaseDC, ScreenToClient, VREFRESH};
use windows::Win32::System::Power::{HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification, UnregisterPowerSettingNotification};
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::access::{Accessible, Part as Seen, Role};
use crate::contents::{Plan, keep_inside, on_screen, snap};
use crate::desk::Known;
use crate::gfx::{Dib, Picture};
use crate::grid::Grid;
use crate::media::{Ask, Media, Timeline, Track};
use crate::menu::{self, Row};
use crate::panel::{Panels, piece};
use crate::place::Place;
use crate::scene::{self, COLUMNS, NOTHING, Pace, Part, Scene};
use crate::shell::{read_ini, write_ini};
use crate::style::Style;
use crate::ui::{self, Handler, Look, Message, Spring, Timer};
use crate::widget::live;

// ---- settings.ini

pub fn is_on(place: &Place) -> bool {
    read_ini(&place.settings(), "Player", "On") == "1"
}

/// Off keeps the place for the next time.
pub fn set_on(place: &Place, on: bool) -> Result<()> {
    write_ini(&place.settings(), "Player", "On", on.then_some("1"))
}

/// In units of 1/96 inch, like that of a folder.
fn position(place: &Place) -> Option<(f64, f64)> {
    let read = |key| read_ini(&place.settings(), "Player", key).trim().parse().ok().filter(|n: &f64| n.is_finite() && n.abs() < 1e5);
    Some((read("X")?, read("Y")?))
}

fn set_position(place: &Place, (x, y): (f64, f64)) -> Result<()> {
    write_ini(&place.settings(), "Player", "X", Some(&x.to_string()))?;
    write_ini(&place.settings(), "Player", "Y", Some(&y.to_string()))
}

/// Whether its glass takes on the colours of the cover.
pub fn is_colored(place: &Place) -> bool {
    read_ini(&place.settings(), "Player", "Colors") != "0"
}

/// On removes the key.
pub fn set_colored(place: &Place, on: bool) -> Result<()> {
    write_ini(&place.settings(), "Player", "Colors", (!on).then_some("0"))
}

fn columns(place: &Place) -> usize {
    read_ini(&place.settings(), "Player", "Columns").trim().parse().ok().filter(|columns| COLUMNS.contains(columns)).unwrap_or(4)
}

fn set_columns(place: &Place, columns: usize) -> Result<()> {
    write_ini(&place.settings(), "Player", "Columns", Some(&columns.to_string()))
}

// ---- there is one at most

thread_local!(static SHOWN: RefCell<Weak<Player>> = const { RefCell::new(Weak::new()) });

/// None if it is on its way out.
pub fn shown() -> Option<Rc<Player>> {
    SHOWN.with_borrow(Weak::upgrade).filter(|player| !player.closing.get())
}

/// Makes the screen show what the settings say. False if the desktop is not ready to have it. Only while syncing the other widgets.
pub async fn sync(panels: &Rc<Panels>) -> Result<bool> {
    let place = panels.place.clone();
    let (on, look, position, columns) = ui::work(move || (is_on(&place), (Style::load(&place).density, is_colored(&place)), position(&place), columns(&place))).await;
    let grid = panels.desk.known().map(|known| known.grid);
    if let Some(player) = shown() {
        if !on {
            player.leave();
            return Ok(true);
        }
        if player.grid == grid && player.scale == ui::scale() {
            player.look.set(look);
            let changed = player.with_scene(|scene| scene.set_look(look.0, look.1));
            player.animate();
            return changed.unwrap_or(Ok(())).map(|_| true);
        }
        player.destroy(); // its size is another one now
    }
    if !on || panels.is_suspended() {
        return Ok(true);
    }
    if !live::is_ready().await || panels.is_suspended() {
        return Ok(false);
    }
    let player = Player::new(panels, grid, columns, position)?;
    SHOWN.set(Rc::downgrade(&player));
    player.look.set(look);
    player.settle(player.saved_place());
    player.listen();
    // The first answer is there in a moment. Without it the widget would say for that long that nothing plays.
    ui::within(700, async { while !player.has_heard.get() && !player.gone.get() { ui::sleep(15).await } }).await;
    let area = player.area();
    let Ok(behind) = live::desktop(Some(area)).await else {
        player.destroy(); // tried again later
        return Ok(false);
    };
    if player.closing.get() || panels.is_suspended() {
        return Ok(true);
    }
    let made = Scene::new(panels.gfx.clone(), player.plan().glass, look.0, look.1, player.told(), behind, player.scale);
    match made {
        Ok(scene) => player.scene.replace(Some(scene)),
        Err(error) => {
            player.destroy();
            return Err(error);
        }
    };
    player.animate();
    if player.area() != area {
        player.look_behind().await;
    }
    Ok(true)
}

/// From the thread of [`Media`], for one window.
fn hear(window: isize, track: Option<Track>) {
    if let Some(player) = shown().filter(|player| player.window.0 as isize == window) {
        player.heard.replace(track);
        player.has_heard.set(true);
        let previous = player.went_back.get().is_some_and(|when| when.elapsed() < Duration::from_secs(3));
        player.take_over(previous);
    }
}

// ---- the window

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Press {
    #[default]
    None,
    On(Part),
    /// It follows the mouse: the point of the window that stays under the cursor.
    Carry(POINT),
}

/// What the user has just asked the player for. It is shown at once, whatever the player says until it has done it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Wish {
    playing: bool,
    /// Where it is then.
    timeline: Option<Timeline>,
    title: u64,
    until: Instant,
}

const PATIENCE: Duration = Duration::from_millis(1500);

pub struct Player {
    panels: Weak<Panels>,
    me: OnceCell<Weak<Player>>,
    window: HWND,
    scale: f32,
    grid: Option<Grid>,
    plan: RefCell<Rc<Plan>>,
    /// With room for the widest one: its picture is that large, and as much of it is shown as needed.
    room: (i32, i32),
    /// Of the glass, which follows the mouse or goes to that of the plan.
    width: Cell<Spring>,
    /// The density of the glass, and whether it has the colours of the cover.
    look: Cell<(f64, bool)>,
    /// The size changes, and icons may have to make room: meanwhile it stays where it is.
    arranging: Cell<bool>,
    /// The corner of the window. Its picture follows with the next frame.
    at: Cell<POINT>,
    /// How far from there it still is: let go, it slides into its cells.
    slide: Cell<(Spring, Spring)>,
    position: Cell<Option<(f64, f64)>>,
    /// Taken out while it draws.
    scene: RefCell<Option<Scene>>,

    media: RefCell<Option<Media>>,
    heard: RefCell<Option<Track>>,
    has_heard: Cell<bool>,
    wish: Cell<Option<Wish>>,
    /// When the user asked for the song before: that one comes from the left.
    went_back: Cell<Option<Instant>>,
    /// The wish has had its time.
    forget: Timer,

    press: Cell<Press>,
    /// The edge is so far to the right of the mouse that holds it.
    seized: Cell<f32>,
    inside: Cell<bool>,
    busy: Cell<bool>,
    /// All of the desktop, while the widget is carried over it.
    desktop: RefCell<Option<Rc<Picture>>>,
    looks: Cell<u32>,

    moving: Cell<bool>,
    visible: Cell<bool>,
    closing: Cell<bool>,
    gone: Cell<bool>,
    /// How much of it is there: it fades in and out.
    life: Cell<f32>,
    /// Seconds since the last picture, and since somebody has looked whether it can be seen.
    passed: Cell<f32>,
    unseen: Cell<f32>,
    frames: Cell<u32>,
    /// So many frames of the screen make one of ours while nothing but the music moves.
    every: u32,
    /// It cannot be seen, so nothing is drawn, whatever the player tells. `wake` looks again.
    asleep: Cell<bool>,
    wake: Timer,
    screen_is_off: Cell<bool>,
    power: Cell<Option<HPOWERNOTIFY>>,
}

impl Handler for Player {
    fn message(&self, message: &Message) -> Option<isize> {
        match message.kind {
            WM_WINDOWPOSCHANGING => {
                // SAFETY: Windows passes a WINDOWPOS that we may change. Under all other windows, whoever wants what.
                unsafe { (*(message.l.0 as *mut WINDOWPOS)).hwndInsertAfter = HWND_BOTTOM };
                return None;
            }
            WM_CLOSE => {}
            WM_MOUSEMOVE => self.moved(message.point()),
            WM_MOUSELEAVE => {
                self.inside.set(false);
                self.hover(None);
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => self.pressed(message.point()),
            WM_LBUTTONUP => self.released(message.point()),
            WM_CAPTURECHANGED if message.l.0 != self.window.0 as isize => self.let_go(),
            WM_SETCURSOR => {
                let mut mouse = POINT::default();
                unsafe { _ = GetCursorPos(&mut mouse).and_then(|_| ScreenToClient(self.window, &mut mouse).ok()) };
                if self.press.get() != Press::On(Part::Edge) && self.hit(mouse) != Some(Part::Edge) {
                    return None;
                }
                unsafe { SetCursor(LoadCursorW(None, IDC_SIZEWE).ok()) };
                return Some(1);
            }
            WM_CONTEXTMENU => {
                let at = message.point();
                self.start(move |player| player.menu(at));
            }
            WM_POWERBROADCAST if message.w.0 as u32 == PBT_POWERSETTINGCHANGE => {
                // SAFETY: that is what this message carries, and the only setting asked for is one number.
                let setting = unsafe { &*(message.l.0 as *const POWERBROADCAST_SETTING) };
                if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE {
                    self.screen_is_off.set(setting.Data[0] == 0);
                    self.look_whether_seen();
                }
                return Some(1);
            }
            WM_NCDESTROY => {
                self.gone.set(true);
                self.closing.set(true);
                self.press.set(Press::None);
                self.wake.stop();
                self.forget.stop();
                if let Some(power) = self.power.take() {
                    unsafe { _ = UnregisterPowerSettingNotification(power) };
                }
                if let Some(panels) = self.panels.upgrade() {
                    panels.desk.cover(self.window, vec![]);
                }
                let left = (self.media.take(), self.scene.take(), self.desktop.take());
                drop(left);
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

const PARTS: [(Part, &str); 4] = [(Part::Previous, "Previous"), (Part::Play, "Play"), (Part::Next, "Next"), (Part::Line, "Position")];

impl Accessible for Player {
    fn name(&self) -> String {
        "Now Playing".into()
    }

    fn parts(&self) -> Vec<Seen> {
        let (track, at) = (self.told(), self.at.get());
        let scene = self.scene.borrow();
        let Some(scene) = &*scene else { return vec![] };
        let words = track.as_ref().map_or([NOTHING.into(), String::new()], |track| [track.title.clone(), track.artist.clone()]);
        let words = words.into_iter().zip(scene.words_area()).map(|(name, area)| Seen { role: Role::Text, name, value: String::new(), checked: false, enabled: true, area: on_screen(area, at) });
        let playing = track.as_ref().is_some_and(|track| track.playing);
        let value = track.as_ref().and_then(|track| track.timeline).map(|line| format!("{} of {}", scene::clock(line.now(playing)), scene::clock(line.length)));
        let parts = PARTS.map(|(part, name)| {
            let (role, value) = if part == Part::Line { (Role::Slider, value.clone().unwrap_or_default()) } else { (Role::Button, String::new()) };
            let name = if part == Part::Play && playing { "Pause" } else { name };
            Seen { role, name: name.into(), value, checked: false, enabled: scene.allows(part), area: on_screen(scene.area(part), at) }
        });
        words.chain(parts).collect()
    }

    fn focus(&self) -> Option<usize> {
        None // a widget is never active
    }

    fn act(&self, part: usize) {
        if let Some((part, _)) = part.checked_sub(2).and_then(|part| PARTS.get(part)) {
            self.use_part(*part);
        }
    }
}

impl Player {
    /// Not shown yet: that comes with the first picture.
    fn new(panels: &Rc<Panels>, grid: Option<Grid>, columns: usize, position: Option<(f64, f64)>) -> Result<Rc<Self>> {
        let scale = ui::scale();
        let (plan, widest) = (scene::plan(grid, columns, scale), scene::plan(grid, *COLUMNS.end(), scale));
        let area = RECT { left: 0, top: 0, right: plan.width, bottom: plan.height };
        let look = Look { title: "Now Playing", style: WS_POPUP, extended: WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, owner: live::owner()?, area };
        let player = ui::window(&look, |window| {
            let of_window = move |run: fn(&Rc<Player>)| move || _ = shown().filter(|player| player.window == window).map(|player| run(&player));
            Ok(Self {
                panels: Rc::downgrade(panels), me: OnceCell::new(), window, scale, grid, room: (widest.width, widest.height), width: Cell::new(Spring { at: plan.glass.w, speed: 0.0 }), arranging: Cell::default(), look: Cell::default(), plan: RefCell::new(Rc::new(plan)), at: Cell::default(), slide: Cell::default(), position: Cell::new(position), scene: RefCell::default(),
                media: RefCell::default(), heard: RefCell::default(), has_heard: Cell::default(), wish: Cell::default(), went_back: Cell::default(), forget: Timer::new(of_window(|player| player.take_over(false))),
                press: Cell::default(), seized: Cell::default(), inside: Cell::default(), busy: Cell::default(), desktop: RefCell::default(), looks: Cell::default(),
                moving: Cell::default(), visible: Cell::default(), closing: Cell::default(), gone: Cell::default(), life: Cell::default(), passed: Cell::default(), unseen: Cell::default(), frames: Cell::default(),
                every: frames_for_one(), asleep: Cell::default(), wake: Timer::new(of_window(|player| player.look_whether_seen())), screen_is_off: Cell::default(), power: Cell::default(),
            })
        })?;
        _ = player.me.set(Rc::downgrade(&player));
        if !cfg!(test) {
            player.power.set(unsafe { RegisterPowerSettingNotification(HANDLE(player.window.0), &GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE) }.ok());
        }
        Ok(player)
    }

    /// The tests say themselves what is playing.
    fn listen(&self) {
        if cfg!(test) {
            return self.has_heard.set(true);
        }
        let (remote, window) = (ui::remote(), self.window.0 as isize);
        self.media.replace(Some(Media::start(move |track| remote.post(move || hear(window, track)))));
    }

    fn start<T: Future<Output = Result<()>> + 'static>(&self, task: impl FnOnce(Rc<Self>) -> T) {
        if let Some(me) = self.me.get().and_then(Weak::upgrade) {
            ui::spawn(task(me));
        }
    }

    /// Nothing while it is being drawn: whoever changes something comes before or after that.
    fn with_scene<T>(&self, run: impl FnOnce(&mut Scene) -> T) -> Option<T> {
        self.scene.borrow_mut().as_mut().map(run)
    }

    pub fn destroy(&self) {
        self.closing.set(true);
        if !self.gone.get() {
            unsafe { _ = DestroyWindow(self.window) };
        }
    }

    /// Fades away.
    fn leave(&self) {
        if self.closing.replace(true) {
            return;
        }
        if let Some(panels) = self.panels.upgrade() {
            panels.desk.cover(self.window, vec![]);
        }
        self.asleep.set(false);
        if ui::animations_are_on() && self.visible.get() { self.animate() } else { self.destroy() }
    }

    fn plan(&self) -> Rc<Plan> {
        self.plan.borrow().clone()
    }

    // ---- what is playing

    /// What the player says, or what the user has just asked it for.
    fn told(&self) -> Option<Track> {
        let mut track = self.heard.borrow().clone()?;
        match self.wish.get() {
            Some(wish) if wish.until > Instant::now() && wish.title == number_of(&track) => {
                track.playing = wish.playing;
                track.timeline = wish.timeline.filter(|_| track.timeline.is_some());
            }
            Some(_) => self.wish.set(None),
            None => {}
        }
        Some(track)
    }

    fn take_over(&self, previous: bool) {
        let track = self.told();
        _ = self.with_scene(|scene| scene.set_track(track, previous)); // a cover that cannot be drawn leaves the former one
        self.animate();
    }

    fn wish(&self, playing: bool, place: Option<f64>) {
        let Some(track) = self.told() else { return };
        let timeline = track.timeline.map(|line| Timeline { place: place.unwrap_or(line.now(track.playing)), at: Instant::now(), ..line });
        self.wish.set(Some(Wish { playing, timeline, title: number_of(&track), until: Instant::now() + PATIENCE }));
        self.forget.start(PATIENCE.as_millis() as u32 + 20);
        self.take_over(false);
    }

    fn ask(&self, ask: Ask) {
        if let Some(media) = &*self.media.borrow() {
            media.ask(ask);
        }
    }

    /// As a click does.
    fn use_part(&self, part: Part) {
        if !self.with_scene(|scene| scene.allows(part)).unwrap_or(false) {
            return;
        }
        match part {
            Part::Play => {
                let playing = !self.told().is_some_and(|track| track.playing);
                self.ask(Ask::Play(playing));
                self.wish(playing, None);
            }
            Part::Next | Part::Previous => {
                self.ask(if part == Part::Next { Ask::Next } else { Ask::Previous });
                self.went_back.set((part == Part::Previous).then(Instant::now));
                self.with_scene(|scene| scene.skip(part));
            }
            Part::Line | Part::Edge => {}
        }
        self.animate();
    }

    // ---- pictures

    fn animate(&self) {
        if self.gone.get() || self.asleep.get() || self.scene.borrow().is_none() || self.moving.replace(true) {
            return;
        }
        self.passed.set(0.0);
        self.unseen.set(f32::MAX); // looks at once
        let me = self.me.get().cloned().unwrap_or_default();
        ui::every_frame(move |seconds| me.upgrade().is_some_and(|player| {
            let more = player.step(seconds);
            player.moving.set(more);
            more
        }));
    }

    /// One frame of the screen; false when nothing moves or can be seen any more.
    fn step(&self, seconds: f32) -> bool {
        if self.gone.get() {
            return false;
        }
        let taken = self.scene.take();
        let Some(mut scene) = taken else { return false };
        let passed = self.passed.get() + seconds;
        self.passed.set(passed);
        self.frames.set(self.frames.get().wrapping_add(1));
        // Looking ahead by nothing tells what is about to move.
        let is_calm = self.press.get() == Press::None && self.desktop.borrow().is_none() && self.life.get() == 1.0 && !self.closing.get();
        if is_calm && self.frames.get() % self.every != 0 && scene.step(0.0) < Pace::Fast {
            self.scene.replace(Some(scene));
            return true;
        }
        self.passed.set(0.0);
        self.unseen.set(self.unseen.get() + passed);
        let still = !ui::animations_are_on();

        let stretches = self.stretch(&mut scene, if still { 1000.0 } else { passed });
        let mut pace = scene.step(if still { 1000.0 } else { passed });
        let life = (self.life.get() + if self.closing.get() { -passed / 0.2 } else { passed / 0.3 }).clamp(0.0, 1.0);
        self.life.set(if still { !self.closing.get() as u8 as f32 } else { life });
        if self.carry(&mut scene, if still { 1000.0 } else { passed }) || stretches || (if self.closing.get() { life > 0.0 } else { life < 1.0 }) {
            pace = Pace::Fast;
        }
        let at = self.seen_at();
        let opacity = crate::card::ease(self.life.get());
        let drawn = scene.draw().map(|dib| dib as *const Dib);
        // SAFETY: the picture belongs to the scene, which is only asked for its width meanwhile.
        _ = drawn.and_then(|dib| unsafe { &*dib }.show_part(self.window, at.x, at.y, scene.width(), opacity)); // one that fails is left out
        if self.gone.get() {
            return false;
        }
        self.scene.replace(Some(scene));
        if !self.visible.replace(true) {
            live::show(self.window, false);
        }
        if self.closing.get() && self.life.get() == 0.0 {
            self.destroy();
            return false;
        }
        if still && pace == Pace::Steady {
            self.wake.start(1000); // only the time goes on
            return false;
        }
        if pace == Pace::Steady && self.unseen.get() > 0.5 {
            self.unseen.set(0.0);
            if !self.is_seen() {
                self.asleep.set(true);
                self.wake.start(700);
                return false;
            }
        }
        pace > Pace::Rest
    }

    fn is_seen(&self) -> bool {
        !self.screen_is_off.get() && live::is_seen(self.window, self.plan().glass_at(self.at.get()))
    }

    /// While it sleeps, or while Windows wants no animations.
    fn look_whether_seen(&self) {
        if self.is_seen() {
            self.asleep.set(false);
            self.animate();
        } else if !self.screen_is_off.get() {
            self.wake.start(700); // otherwise the screen says when it is on again
        }
    }

    // ---- places

    /// What the picture is taken of that lies behind it.
    fn area(&self) -> RECT {
        self.area_at(self.at.get())
    }

    fn area_at(&self, at: POINT) -> RECT {
        RECT { left: at.x, top: at.y, right: at.x + self.room.0, bottom: at.y + self.room.1 }
    }

    /// Into cells without icons, or where it is on the screen. The window follows with the next picture.
    fn settle(&self, at: POINT) {
        let Some(panels) = self.panels.upgrade() else { return };
        if self.gone.get() || self.closing.get() {
            return;
        }
        let plan = self.plan();
        let (at, cells) = self.cells(&panels, &plan, at, false).unwrap_or_else(|| (keep_inside(&plan, at, live::work_area(plan.glass_at(at)), self.scale), vec![]));
        panels.desk.cover(self.window, cells);
        self.at.set(at);
    }

    /// The nearest cells that are free; None without a grid, or without room. `pushes`: icons there make room.
    fn cells(&self, panels: &Panels, plan: &Plan, at: POINT, pushes: bool) -> Option<(POINT, Vec<POINT>)> {
        let known = panels.desk.known().filter(|known| Some(known.grid) == self.grid)?;
        let known = if pushes { Arc::new(Known { icons: vec![], ..(*known).clone() }) } else { known };
        snap(plan, at, &known, &panels.desk.covered(self.window), live::corner(), &live::work_areas())
    }

    /// As wide as so many columns, from what it is now. Icons under it move aside, and at the edge of the screen it does so itself.
    async fn resize(self: Rc<Self>, columns: usize) -> Result<()> {
        let Some(panels) = self.panels.upgrade() else { return Ok(()) };
        if columns == self.plan().columns || self.closing.get() {
            return Ok(self.animate());
        }
        if self.desktop.borrow().is_none()
            && let Ok(desktop) = live::desktop(None).await
        {
            self.desktop.replace(Some(Rc::new(desktop)));
        }
        if self.closing.get() || self.press.get() != Press::None {
            return Ok(()); // it is being carried by now
        }
        let (plan, now) = (scene::plan(self.grid, columns, self.scale), self.at.get());
        // From where the user has left it, so that it finds back there.
        let from = self.position.get().map_or(now, |_| self.saved_place());
        let (at, cells) = if self.grid.is_some() {
            let Some(place) = self.cells(&panels, &plan, from, true) else { return Ok(self.animate()) }; // no room among the other widgets
            place
        } else {
            (keep_inside(&plan, from, live::work_area(plan.glass_at(from)), self.scale), vec![])
        };
        self.plan.replace(Rc::new(plan));
        self.at.set(at);
        let (x, y) = self.slide.get();
        self.slide.set((Spring { at: x.at + (now.x - at.x) as f32, ..x }, Spring { at: y.at + (now.y - at.y) as f32, ..y }));
        panels.desk.cover(self.window, cells);
        self.arranging.set(true);
        self.animate();
        let place = panels.place.clone();
        let saved = ui::work(move || set_columns(&place, columns));
        if self.grid.is_some() {
            panels.combiner.clone().make_room().await;
        }
        self.arranging.set(false);
        self.look_behind().await; // without them
        saved.await
    }

    /// The glass on its way to its width; whether there is more to come.
    fn stretch(&self, scene: &mut Scene, seconds: f32) -> bool {
        if self.press.get() == Press::On(Part::Edge) {
            scene.set_width(self.width.get().at);
            return false; // the next move of the mouse
        }
        let (mut width, target) = (self.width.get(), self.plan().glass.w);
        width.step(target, std::f32::consts::TAU / 0.42, 0.84, seconds.min(0.1));
        let rests = seconds > 1.0 || (width.at - target).abs() < 0.4 && width.speed.abs() < 8.0;
        if rests {
            width = Spring { at: target, speed: 0.0 };
        }
        self.width.set(width);
        scene.set_width(width.at);
        if rests {
            _ = scene.settle();
        }
        !rests
    }

    /// Where the user has left it, or the middle of the screen.
    fn saved_place(&self) -> POINT {
        if let Some((x, y)) = self.position.get() {
            let px = |units: f64| (units * self.scale as f64).round() as i32;
            return POINT { x: px(x), y: px(y) };
        }
        let (work, plan) = (live::primary_work_area(), self.plan());
        POINT { x: (work.left + work.right - plan.width) / 2, y: (work.top + work.bottom - plan.height) / 2 }
    }

    /// The screen, the wallpaper or the icons have changed.
    pub async fn refresh(self: &Rc<Self>) {
        if self.is_calm() {
            self.asleep.set(false); // it may come to lie elsewhere
            self.settle(self.saved_place());
            self.look_behind().await;
        }
    }

    fn is_calm(&self) -> bool {
        !self.closing.get() && !self.arranging.get() && !matches!(self.press.get(), Press::Carry(_) | Press::On(Part::Edge)) && self.desktop.borrow().is_none()
    }

    /// A new picture of the desktop under it. What comes too late is dropped, and without an answer the old one stays.
    async fn look_behind(self: &Rc<Self>) {
        self.looks.set(self.looks.get().wrapping_add(1));
        let (ticket, area) = (self.looks.get(), self.area());
        let Ok(behind) = live::desktop(Some(area)).await else { return };
        if self.looks.get() == ticket && self.is_calm() && self.area() == area {
            self.with_scene(|scene| scene.set_behind(behind));
            self.animate();
        }
    }

    /// Where the window is seen now.
    fn seen_at(&self) -> POINT {
        let (at, (x, y)) = (self.at.get(), self.slide.get());
        POINT { x: at.x + x.at.round() as i32, y: at.y + y.at.round() as i32 }
    }

    /// While it is carried, and on its way into the cells: the desktop at its present place under the glass. Whether there is more to come.
    fn carry(&self, scene: &mut Scene, seconds: f32) -> bool {
        let Some(desktop) = self.desktop.borrow().clone() else { return false };
        let is_held = matches!(self.press.get(), Press::Carry(_) | Press::On(Part::Edge));
        let mut rests = false;
        if !is_held {
            let (mut x, mut y) = self.slide.get();
            let is_over = |spring: &Spring| spring.at.abs() < 0.5 && spring.speed.abs() < 10.0;
            if seconds <= 1.0 {
                x.step(0.0, std::f32::consts::TAU / 0.4, 0.85, seconds);
                y.step(0.0, std::f32::consts::TAU / 0.4, 0.85, seconds);
            }
            rests = seconds > 1.0 || is_over(&x) && is_over(&y) && self.width.get().at == self.plan().glass.w;
            self.slide.set(if rests { Default::default() } else { (x, y) });
        }
        let at = self.seen_at();
        scene.set_behind(piece(&desktop, self.area_at(at), live::corner()));
        if rests {
            self.desktop.take();
            self.start(|me| async move { Ok(me.look_behind().await) });
        }
        !is_held && !rests
    }

    // ---- the mouse

    fn hit(&self, point: POINT) -> Option<Part> {
        self.with_scene(|scene| scene.hit(point.x as f32, point.y as f32)).flatten()
    }

    fn hover(&self, part: Option<Part>) {
        if self.with_scene(|scene| std::mem::replace(&mut scene.hovered, part) != part) == Some(true) {
            self.animate();
        }
    }

    fn moved(&self, point: POINT) {
        self.asleep.set(false); // the mouse has found it
        if !self.inside.replace(true) {
            live::watch_leaving(self.window);
            if self.is_calm() {
                self.start(|me| async move { Ok(me.look_behind().await) }); // icons may have moved under it
            }
        }
        match self.press.get() {
            Press::Carry(held) => {
                let mut cursor = point;
                unsafe { _ = ClientToScreen(self.window, &mut cursor) };
                let at = POINT { x: cursor.x - held.x, y: cursor.y - held.y };
                if self.at.replace(at) != at {
                    self.animate();
                }
            }
            Press::On(Part::Line) => {
                self.with_scene(|scene| scene.sought = Some(scene.along(point.x as f32)));
                self.animate();
            }
            Press::On(Part::Edge) => {
                let glass = |columns: usize| scene::plan(self.grid, columns, self.scale).glass;
                let (least, most) = (glass(*COLUMNS.start()), glass(*COLUMNS.end()));
                self.width.set(Spring { at: (point.x as f32 + self.seized.get() - least.x).clamp(least.w, most.w), speed: 0.0 });
                self.animate();
            }
            _ => self.hover(self.hit(point)),
        }
    }

    /// The columns whose width is nearest to that of now.
    fn nearest(&self) -> usize {
        let off = |columns: &usize| (scene::plan(self.grid, *columns, self.scale).glass.w - self.width.get().at).abs();
        COLUMNS.min_by(|a, b| off(a).total_cmp(&off(b))).unwrap_or(4)
    }

    fn pressed(&self, point: POINT) {
        if self.closing.get() || self.scene.borrow().is_none() {
            return;
        }
        match self.hit(point) {
            Some(part) => {
                self.press.set(Press::On(part));
                if part == Part::Edge {
                    self.seized.set(self.plan().glass.x + self.width.get().at - point.x as f32);
                    self.start(Self::fetch_desktop);
                }
                self.with_scene(|scene| {
                    (scene.hovered, scene.held) = (Some(part), Some(part));
                    scene.sought = (part == Part::Line).then(|| scene.along(point.x as f32));
                });
            }
            None => {
                self.slide.take();
                self.desktop.take();
                self.press.set(Press::Carry(point));
                self.start(Self::fetch_desktop);
            }
        }
        self.animate();
        unsafe { SetCapture(self.window) };
    }

    /// One picture of the whole desktop for all places it is carried over.
    async fn fetch_desktop(self: Rc<Self>) -> Result<()> {
        self.looks.set(self.looks.get().wrapping_add(1));
        let ticket = self.looks.get();
        if let Ok(desktop) = live::desktop(None).await
            && self.looks.get() == ticket
            && matches!(self.press.get(), Press::Carry(_) | Press::On(Part::Edge))
        {
            self.desktop.replace(Some(Rc::new(desktop)));
            self.animate();
        }
        Ok(())
    }

    fn released(&self, point: POINT) {
        if let Press::On(part) = self.press.get() {
            let sought = self.with_scene(|scene| scene.sought).flatten();
            let length = self.told().and_then(|track| Some((track.playing, track.timeline?.length)));
            if let (Part::Line, Some(sought), Some((playing, length))) = (part, sought, length) {
                let place = sought as f64 * length;
                self.ask(Ask::Seek(place));
                self.wish(playing, Some(place));
            } else if self.hit(point) == Some(part) {
                self.use_part(part);
            }
        }
        unsafe { _ = ReleaseCapture() }; // ends everything, see `let_go`
        self.let_go(); // if the mouse had been taken from us before
        self.hover(self.hit(point));
    }

    /// The mouse is no longer ours. Carried, it goes to its place there.
    fn let_go(&self) {
        let press = self.press.replace(Press::None);
        if press == Press::None || self.closing.get() {
            return;
        }
        self.with_scene(|scene| (scene.held, scene.sought) = (None, None));
        if press == Press::On(Part::Edge) {
            let columns = self.nearest();
            self.start(move |me| me.resize(columns));
        }
        if let Press::Carry(_) = press {
            let from = self.at.get();
            self.settle(from);
            let (to, is_pictured) = (self.at.get(), self.desktop.borrow().is_some());
            if is_pictured {
                let way = |from: i32, to: i32| Spring { at: (from - to) as f32, speed: 0.0 };
                self.slide.set((way(from.x, to.x), way(from.y, to.y)));
            }
            let position = (to.x as f64 / self.scale as f64, to.y as f64 / self.scale as f64);
            self.position.set(Some(position));
            let place = self.panels.upgrade().map(|panels| panels.place.clone());
            let saved = place.map(|place: Arc<Place>| ui::work(move || set_position(&place, position)));
            self.start(move |me| async move {
                if !is_pictured {
                    me.look_behind().await;
                }
                match saved { Some(saved) => saved.await, None => Ok(()) }
            });
        }
        self.animate();
    }

    /// First the sizes, in the order of [`COLUMNS`].
    fn rows(&self) -> Vec<Row> {
        let row = |text: &str| Row { text: text.into(), checked: false, enabled: true, danger: false, stays: false };
        let now = self.plan().columns;
        let mut rows: Vec<_> = COLUMNS.zip(["Small", "Medium", "Large"]).map(|(columns, name)| Row { checked: columns == now, ..row(name) }).collect();
        rows.push(Row { checked: self.look.get().1, stays: true, ..row("Cover colors") });
        rows.push(Row { danger: true, ..row("Remove widget") });
        rows
    }

    fn toggle_colors(&self) {
        let (density, colored) = self.look.get();
        self.look.set((density, !colored));
        _ = self.with_scene(|scene| scene.set_look(density, !colored));
        self.animate();
        let place = self.panels.upgrade().map(|panels| panels.place.clone());
        self.start(move |me| async move {
            // What counts is how it is by then: two quick clicks must not end the wrong way round.
            let colored = me.look.get().1;
            match place { Some(place) => ui::work(move || set_colored(&place, colored)).await, None => Ok(()) }
        });
    }

    async fn menu(self: Rc<Self>, at: POINT) -> Result<()> {
        let Some(panels) = self.panels.upgrade() else { return Ok(()) };
        if self.closing.get() || self.busy.replace(true) {
            return Ok(());
        }
        let me = Rc::downgrade(&self);
        let toggle = move |_| me.upgrade().map_or(vec![], |player| {
            player.toggle_colors();
            player.rows()
        });
        let choice = menu::show(panels.gfx.clone(), self.window, at, self.rows(), toggle).await;
        self.busy.set(false);
        self.inside.set(false); // the menu may have swallowed the leaving of the mouse; the next move tells
        self.hover(None);
        match choice?.map(|row| (row, COLUMNS.clone().nth(row))) {
            Some((_, Some(columns))) => self.resize(columns).await,
            Some(_) => {
                let place = panels.place.clone();
                ui::work(move || set_on(&place, false)).await?;
                self.leave();
                Ok(())
            }
            None => Ok(()),
        }
    }
}

/// Which song a wish was for.
fn number_of(track: &Track) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut number = DefaultHasher::new();
    (&track.title, &track.artist).hash(&mut number);
    number.finish()
}

/// A whole number, or the running title would stutter: every third one at 179 Hz.
fn frames_for_one() -> u32 {
    let rate = unsafe {
        let screen = GetDC(None);
        let rate = GetDeviceCaps(Some(screen), VREFRESH);
        ReleaseDC(None, screen);
        rate
    };
    ((rate as f32 / 60.0).round() as u32).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combine::Combiner;
    use crate::desk::Desk;
    use crate::gfx::Gfx;
    use crate::launch::Launcher;
    use crate::place::TestFolder;
    use crate::scene::tests::track;
    use crate::ui::{Ui, quit, sleep, spawn};
    use windows::Win32::Foundation::{LPARAM, WPARAM};

    /// Windows are made here but never shown, see [`live`], and nobody asks what is really playing.
    fn run<T: Future<Output = Result<()>> + 'static>(task: impl FnOnce(Rc<Panels>) -> T) {
        let ui = Ui::start().unwrap();
        let folder = TestFolder::new();
        let place = Arc::new(folder.place());
        let gfx = Rc::new(Gfx::new().unwrap());
        let desk = Desk::new(place.clone());
        let combiner = Combiner::new(place.clone(), gfx.clone(), desk.clone());
        let task = task(Panels::new(place.clone(), gfx.clone(), desk, Launcher::new(place, gfx), combiner));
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

    fn send(player: &Player, kind: u32, point: POINT) {
        unsafe { SendMessageW(player.window, kind, Some(WPARAM(1)), Some(LPARAM((point.y << 16 | point.x & 0xFFFF) as isize))) };
    }

    fn middle(player: &Player, part: Part) -> POINT {
        let (x, y) = player.with_scene(|scene| scene.area(part)).unwrap().center();
        POINT { x: x as i32, y: y as i32 }
    }

    #[test]
    fn it_comes_and_goes_with_its_switch() {
        run(|panels| async move {
            panels.clone().sync_widgets().await?;
            assert!(shown().is_none());
            set_on(&panels.place, true)?;
            panels.clone().sync_widgets().await?;
            let player = shown().expect("it is there");
            until("it has faded in and rests", || !player.moving.get() && player.life.get() == 1.0).await;
            panels.clone().sync_widgets().await?;
            assert!(Rc::ptr_eq(&player, &shown().unwrap())); // not a second one
            // Explorer goes and comes back.
            panels.suspend();
            assert!(shown().is_none() && player.gone.get());
            panels.clone().sync_widgets().await?;
            assert!(shown().is_none());
            panels.resume();
            panels.clone().sync_widgets().await?;
            let player = shown().expect("it has come back");
            until("it is drawn", || player.visible.get()).await;
            set_on(&panels.place, false)?;
            panels.clone().sync_widgets().await?;
            assert!(shown().is_none());
            until("it has faded away", || player.gone.get()).await;
            assert!(player.scene.borrow().is_none());
            Ok(())
        });
    }

    #[test]
    fn it_is_carried_and_remembers_its_place() {
        run(|panels| async move {
            set_on(&panels.place, true)?;
            set_position(&panels.place, (100.0, 120.0))?;
            panels.clone().sync_widgets().await?;
            let player = shown().unwrap();
            until("it rests", || !player.moving.get()).await;
            let (start, free) = (player.at.get(), POINT { x: 60, y: 60 });
            send(&player, WM_LBUTTONDOWN, free);
            assert_eq!(player.press.get(), Press::Carry(free));
            for by in [10, 60] {
                send(&player, WM_MOUSEMOVE, POINT { x: free.x + by, y: free.y + by });
                sleep(60).await;
            }
            assert_eq!(player.at.get(), POINT { x: start.x + 70, y: start.y + 70 });
            player.refresh().await; // must not pull it back
            assert_eq!(player.at.get(), POINT { x: start.x + 70, y: start.y + 70 });
            send(&player, WM_LBUTTONUP, free);
            until("it has slid into its place", || player.desktop.borrow().is_none() && player.seen_at() == player.at.get()).await;
            let at = player.at.get();
            until("the place is written down", || position(&panels.place) == Some((at.x as f64 / player.scale as f64, at.y as f64 / player.scale as f64))).await;
            // Taken away in the middle of the way.
            send(&player, WM_LBUTTONDOWN, free);
            unsafe { DestroyWindow(player.window)? };
            sleep(50).await;
            assert!(shown().is_none() && player.scene.borrow().is_none() && player.desktop.borrow().is_none());
            Ok(())
        });
    }

    #[test]
    fn its_edge_makes_it_wider() {
        run(|panels| async move {
            set_on(&panels.place, true)?;
            set_position(&panels.place, (100.0, 120.0))?;
            panels.clone().sync_widgets().await?;
            let player = shown().unwrap();
            until("it rests", || !player.moving.get()).await;
            let (at, middle_of_edge) = (player.at.get(), middle(&player, Part::Edge));
            let wide = |columns| scene::plan(None, columns, player.scale);
            let shown_width = || player.with_scene(|scene| scene.width()).unwrap();
            assert_eq!((player.plan().columns, shown_width()), (4, wide(4).width));
            let drag = |by: i32| {
                let edge = middle(&player, Part::Edge);
                send(&player, WM_LBUTTONDOWN, edge);
                assert_eq!(player.press.get(), Press::On(Part::Edge));
                send(&player, WM_MOUSEMOVE, POINT { x: edge.x + by, y: edge.y });
            };
            let release = || send(&player, WM_LBUTTONUP, middle_of_edge);
            drag(30);
            assert_eq!(player.width.get().at, wide(4).glass.w + 30.0); // it follows the mouse
            release();
            until("too little: it goes back", || !player.moving.get() && player.desktop.borrow().is_none()).await;
            assert_eq!((player.plan().columns, shown_width(), player.at.get()), (4, wide(4).width, at));
            for (by, columns) in [(4000, 5), (-4000, 3), (70, 4)] {
                drag(by);
                sleep(40).await;
                release();
                until("it has its new size", || player.plan().columns == columns && !player.moving.get() && player.desktop.borrow().is_none() && !player.arranging.get()).await;
                assert_eq!((shown_width(), player.at.get()), (wide(columns).width, at));
                until("it is written down", || super::columns(&panels.place) == columns).await;
            }
            // The colours of the cover: from the menu, and from the settings.
            assert!(player.rows()[3].checked);
            (0..3).for_each(|_| player.toggle_colors());
            until("they are off", || !is_colored(&panels.place)).await;
            sleep(100).await;
            assert!(!is_colored(&panels.place) && !player.rows()[3].checked);
            set_colored(&panels.place, true)?;
            panels.clone().sync_widgets().await?;
            assert!(player.rows()[3].checked && Rc::ptr_eq(&player, &shown().unwrap()));
            panels.close_all();
            Ok(())
        });
    }

    #[test]
    fn what_the_user_asks_for_is_seen_at_once() {
        run(|panels| async move {
            set_on(&panels.place, true)?;
            panels.clone().sync_widgets().await?;
            let player = shown().unwrap();
            let number = player.window.0 as isize;
            hear(number + 1, Some(track("From a window that is gone")));
            assert!(player.told().is_none());
            // Without a player nothing can be pressed: it is carried by that.
            send(&player, WM_LBUTTONDOWN, middle(&player, Part::Play));
            assert!(matches!(player.press.get(), Press::Carry(_)));
            send(&player, WM_LBUTTONUP, middle(&player, Part::Play));

            hear(number, Some(track("Paper Boats")));
            let playing = || player.with_scene(|scene| scene.track().unwrap().playing).unwrap();
            let click = |part| { let at = middle(&player, part); send(&player, WM_LBUTTONDOWN, at); send(&player, WM_LBUTTONUP, at) };
            assert!(playing());
            click(Part::Play);
            assert!(!playing());
            hear(number, Some(track("Paper Boats"))); // it has not heard yet
            assert!(!playing());
            // On the line it goes where it is let go, and not back meanwhile.
            let line = player.with_scene(|scene| scene.area(Part::Line)).unwrap();
            send(&player, WM_LBUTTONDOWN, middle(&player, Part::Line));
            send(&player, WM_MOUSEMOVE, POINT { x: (line.x + line.w) as i32 + 300, y: 5 });
            assert_eq!(player.with_scene(|scene| scene.sought), Some(Some(1.0)));
            send(&player, WM_LBUTTONUP, POINT { x: (line.x + line.w) as i32 + 300, y: 5 });
            hear(number, Some(track("Paper Boats")));
            let place = || player.told().unwrap().timeline.unwrap().place;
            assert_eq!(place(), 220.0);
            // Another song has nothing to do with it.
            hear(number, Some(track("Snow")));
            assert!(playing() && place() == 72.0);
            // One that does not obey is believed in the end.
            click(Part::Play);
            assert!(!playing());
            sleep(PATIENCE.as_millis() as u32 + 200).await;
            assert!(playing());
            let names: Vec<_> = player.parts().into_iter().map(|part| part.name).collect();
            assert_eq!(names, ["Snow", "The Made Up Band", "Previous", "Pause", "Next", "Position"]);
            player.act(3);
            assert!(!playing());
            hear(number, None);
            until("it rests, as nothing plays", || !player.moving.get()).await;
            panels.close_all();
            assert!(player.gone.get());
            Ok(())
        });
    }
}
