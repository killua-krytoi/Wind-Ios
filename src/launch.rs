//! The icon grows into a card, and the card turns into the window of the program (SPEC 16).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWINDOWATTRIBUTE, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::backdrop::{Backdrop, Backdrops};
use crate::card::{CardFrames, ease};
use crate::desktop::Pointed;
use crate::gfx::{Gfx, Picture, Rect};
use crate::place::Place;
use crate::shell::{Desktop, class_of, read_ini, write_ini};
use crate::style::{Look, Style};
use crate::system::Listener;
use crate::tile::{Drawing, Layers, dimming};
use crate::ui::{self, Handler, Message, Reply, Spring};
use crate::{explorer, folder, glass, tiles};

pub struct Launcher {
    place: Arc<Place>,
    gfx: Rc<Gfx>,
    /// The animation on the screen. Its window owns it; the next one closes it.
    current: RefCell<Weak<Window>>,
    /// Counts the animations begun, and which one was shown last: one whose picture took longer must not replace a later one.
    begun: Cell<u64>,
    shown: Cell<u64>,
    /// The item of the last click, perhaps still being asked for.
    pressed: Cell<Option<Reply<Pointed>>>,
}

/// `[Desktop] OpenAnimation`.
pub fn is_enabled(place: &Place) -> bool {
    read_ini(&place.settings(), "Desktop", "OpenAnimation") != "0"
}

/// On removes the key.
pub fn set_enabled(place: &Place, on: bool) -> Result<()> {
    write_ini(&place.settings(), "Desktop", "OpenAnimation", (!on).then_some("0"))
}

/// How long the desktop may take to name an item. Later than that the program is on the screen already.
const PATIENCE: u32 = 1000;

impl Launcher {
    pub fn new(place: Arc<Place>, gfx: Rc<Gfx>) -> Rc<Self> {
        Rc::new(Self { place, gfx, current: RefCell::default(), begun: Cell::new(0), shown: Cell::new(0), pressed: Cell::new(None) })
    }

    fn is_on(&self) -> bool {
        ui::animations_are_on() && is_enabled(&self.place)
    }

    /// Begins the animation for what is being opened; `icon` is its picture on the screen, in pixels. Loads what it needs on a worker
    /// thread and gives up quietly if there is no picture; only then does the former animation close. Nothing for one of our folders.
    pub fn start(self: &Rc<Self>, path: PathBuf, icon: RECT) {
        if self.is_on()
            && let Ok(seen) = Seen::new()
        {
            self.begin(path, icon, seen);
        }
    }

    /// Nothing that fails here is worth a message: the program opens all the same.
    fn begin(self: &Rc<Self>, path: PathBuf, icon: RECT, seen: Seen) {
        let turn = self.begun.get() + 1;
        self.begun.set(turn);
        let (place, launcher) = (self.place.clone(), Rc::downgrade(self));
        ui::spawn(async move {
            let asked = path.clone();
            if ui::work(move || folder::is_ours(&asked)).await {
                return Ok(()); // it opens as a panel
            }
            let style = Style::load(&place);
            let area = working_area(icon);
            // Both begin at once, so the screen is pictured before there is a card on it.
            let frosted = (style.look == Look::Clear).then(|| ui::work(move || glass::frosted(area.left, area.top, area.right - area.left, area.bottom - area.top)));
            let loaded = ui::work(move || Loaded::new(&place, path, style));
            let (Some(loaded), Some(launcher)) = (loaded.await, launcher.upgrade()) else { return Ok(()) };
            if turn < launcher.shown.get() {
                return Ok(());
            }
            let Ok(window) = launcher.show(loaded, icon, area, seen) else { return Ok(()) };
            launcher.shown.set(turn);
            if let Some(frosted) = frosted
                && let Ok(behind) = frosted.await
                && let Some(window) = window.upgrade()
            {
                window.behind.set(Some(behind));
            }
            Ok(())
        });
    }

    fn show(&self, loaded: Loaded, icon: RECT, area: RECT, seen: Seen) -> Result<Weak<Window>> {
        let on_window = move |r: RECT| Rect::new((r.left - area.left) as f32, (r.top - area.top) as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32);
        let whole = on_window(area);
        let picture = on_window(icon);
        let plate = picture.inflate(-picture.w * 0.04); // a little smaller than the picture
        let guess = Rect::new(whole.w * 0.18, whole.h * 0.15, whole.w * 0.64, whole.h * 0.7);
        let Loaded { path, layers, style, dimming, last } = loaded;
        let mut motion = Motion::new(plate, last.map_or(guess, on_window));
        let size = (whole.w as usize, whole.h as usize);
        let mut frames = CardFrames::new(&self.gfx, size, layers, &style, dimming, plate, ui::scale())?;

        // Clicks go through it and it never takes the focus.
        let extended = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let window = Rc::downgrade(&ui::window(&ui::Look { style: WS_POPUP, extended, area, ..Default::default() }, |handle| Ok(Window { handle, behind: Cell::new(None) }))?);
        let former = self.current.replace(window.clone());
        close(&former);

        let (weak, gfx, place) = (window.clone(), self.gfx.clone(), self.place.clone());
        let mut program = None;
        let mut visible = false;
        ui::every_frame(move |seconds| {
            let Some(window) = weak.upgrade() else { return false }; // closed by the next one, or by whoever else
            if let Some(behind) = window.behind.take() {
                frames.set_behind(behind);
            }
            program = program.or_else(|| seen.program());
            let bounds = program.and_then(bounds_of);
            if motion.step(seconds, program.is_some(), bounds.map(on_window))
                && let Some(bounds) = bounds
            {
                let (place, path) = (place.clone(), path.clone());
                drop(ui::work(move || remember(&place, &path, bounds)));
            }
            let shown = motion.leaving < 1.0
                && frames.frame(&gfx, motion.pane(), motion.target, motion.leaving).and_then(|dib| dib.show(window.handle, area.left, area.top, 1.0 - ease(motion.leaving))).is_ok();
            if !shown {
                close(&weak); // it is over, or cannot be drawn
            } else if !visible && !cfg!(test) {
                unsafe { _ = ShowWindow(window.handle, SW_SHOWNOACTIVATE) };
                visible = true;
            }
            shown
        });
        Ok(window)
    }

    /// The desktop list let go of the mouse and no button is down: asks for the focused item now, as Explorer is too busy
    /// to answer once it opens the program (SPEC 8.7).
    pub fn released(self: &Rc<Self>) {
        if self.is_on() {
            let (answer, reply) = ui::channel();
            self.pressed.set(Some(reply));
            ui::spawn(async move {
                if let Some(item) = pointed(None).await {
                    answer.send(item);
                }
                Ok(())
            });
        }
    }

    /// Explorer opens the desktop item with this number, counted from 0: the events count from 1. If the answer to
    /// [`Launcher::released`] is still on its way, waits for it rather than ask again. Nothing for one of our folders.
    pub fn invoked(self: &Rc<Self>, index: i32) {
        if !self.is_on() {
            return;
        }
        let Ok(seen) = Seen::new() else { return }; // from now on, not only when the item is known
        let (pressed, launcher) = (self.pressed.take(), Rc::downgrade(self));
        ui::spawn(async move {
            let mut item = match pressed {
                Some(reply) => reply.await,
                None => None,
            };
            if item.as_ref().is_none_or(|i| i.index != index) {
                item = pointed(Some(index)).await;
            }
            if let (Some(item), Some(launcher)) = (item, launcher.upgrade()) {
                launcher.begin(item.path, item.icon, seen);
            }
            Ok(())
        });
    }
}

async fn pointed(index: Option<i32>) -> Option<Pointed> {
    explorer::ask_within(PATIENCE, move || Desktop::open()?.pointed(index)).await.ok()?
}

/// The window of the card. Everything else belongs to the frame clock, which lets go of it when the window is gone.
struct Window {
    handle: HWND,
    /// The frosted screen, until the next frame takes it.
    behind: Cell<Option<Picture>>,
}

impl Handler for Window {
    fn message(&self, _message: &Message) -> Option<isize> {
        None
    }
}

fn close(window: &Weak<Window>) {
    if let Some(window) = window.upgrade() {
        unsafe { _ = DestroyWindow(window.handle) };
    }
}

/// What an animation shows, made on a worker thread.
struct Loaded {
    path: PathBuf,
    layers: Layers,
    style: Style,
    /// Of the icon on the desktop.
    dimming: f32,
    /// Where the window of this program was the last time, so the card grows to the right place at once.
    last: Option<RECT>,
}

impl Loaded {
    /// None if there is no picture.
    fn new(place: &Place, path: PathBuf, style: Style) -> Option<Self> {
        let gfx = Gfx::new().ok()?;
        let layers = Drawing::new(tiles::source_for(place, &gfx, &path)?)?.layers(&gfx, &style).ok()?;
        let backdrop = Backdrops::load(place).of(&style, &path.to_string_lossy());
        Some(Self { layers, dimming: dimming(backdrop.map_or(0.0, Backdrop::average)), last: last_place(place, &path), style, path })
    }
}

/// The key of `[Windows]`.
fn key(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().replace('=', "-")
}

fn last_place(place: &Place, path: &Path) -> Option<RECT> {
    let numbers: Vec<i32> = read_ini(&place.settings(), "Windows", &key(path)).split(' ').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    match numbers[..] {
        [x, y, w, h] if w > 0 && h > 0 => Some(RECT { left: x, top: y, right: x.checked_add(w)?, bottom: y.checked_add(h)? }),
        _ => None,
    }
}

fn remember(place: &Place, path: &Path, RECT { left, top, right, bottom }: RECT) -> Result<()> {
    write_ini(&place.settings(), "Windows", &key(path), Some(&format!("{left} {top} {} {}", right - left, bottom - top)))
}

/// The part of the monitor with this icon that windows may use.
fn working_area(icon: RECT) -> RECT {
    let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { _ = GetMonitorInfoW(MonitorFromRect(&icon, MONITOR_DEFAULTTONEAREST), &mut monitor) };
    monitor.rcWork
}

// ---- finding the window of the program

/// All windows that have come to the front or appeared since something was opened, in their order. Listens as long as it lives:
/// there are many such events, and a quick program shows its window while the picture is still being loaded.
struct Seen {
    windows: Rc<RefCell<Vec<HWND>>>,
    _listener: Listener,
}

impl Seen {
    fn new() -> Result<Self> {
        let windows = Rc::<RefCell<Vec<HWND>>>::default();
        let list = windows.clone();
        let listener = Listener::new(&[EVENT_SYSTEM_FOREGROUND, EVENT_OBJECT_SHOW], None, move |event| {
            let mut list = list.borrow_mut();
            if event.object == OBJID_WINDOW.0 && event.child == 0 && !list.contains(&event.window) {
                list.push(event.window);
            }
        })?;
        Ok(Self { windows, _listener: listener })
    }

    /// The first one that counts. Asked again for every frame, as many are still hidden when they are first heard of.
    fn program(&self) -> Option<HWND> {
        let windows = self.windows.borrow().clone();
        windows.into_iter().find(|w| is_app_window(*w))
    }
}

fn is_app_window(window: HWND) -> bool {
    const OTHERS: [&str; 9] = [
        "Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "XamlExplorerHostIslandWindow", "ForegroundStaging", "MultitaskingViewFrame", "#32768",
        "Windows.UI.Core.CoreWindow",
    ];
    let mut process = 0;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        IsWindowVisible(window).as_bool()
            && GetAncestor(window, GA_ROOT) == window
            && WINDOW_EX_STYLE(GetWindowLongW(window, GWL_EXSTYLE) as u32) & WS_EX_TOOLWINDOW == WINDOW_EX_STYLE(0)
            && process != std::process::id()
            && attribute::<u32>(window, DWMWA_CLOAKED).unwrap_or(0) == 0
            && bounds_of(window).is_some()
            && !OTHERS.contains(&class_of(window).as_str())
    }
}

/// The visible edges of a window; None while it is minimised or has no size yet.
fn bounds_of(window: HWND) -> Option<RECT> {
    let bounds: RECT = attribute(window, DWMWA_EXTENDED_FRAME_BOUNDS).filter(|_| !unsafe { IsIconic(window) }.as_bool())?;
    (bounds.right - bounds.left >= 80 && bounds.bottom - bounds.top >= 60).then_some(bounds)
}

fn attribute<T: Default>(window: HWND, which: DWMWINDOWATTRIBUTE) -> Option<T> {
    let mut value = T::default();
    unsafe { DwmGetWindowAttribute(window, which, &mut value as *mut T as _, size_of::<T>() as u32) }.ok().map(|_| value)
}

// ---- motion

/// Where the card is (SPEC 16.4), in the pixels of its window. Each part of it on its own spring.
struct Motion {
    x: Spring,
    y: Spring,
    w: Spring,
    h: Spring,
    target: Rect,
    /// Since the beginning, in seconds.
    age: f32,
    /// How far it has faded away, from 0 to 1.
    leaving: f32,
}

impl Motion {
    fn new(icon: Rect, target: Rect) -> Self {
        let still = |at| Spring { at, speed: 0.0 };
        let (x, y) = icon.center();
        Self { x: still(x), y: still(y), w: still(icon.w), h: still(icon.h), target, age: 0.0, leaving: 0.0 }
    }

    /// One frame. `found`: the program has a window, and these are its edges, if they can be told at the moment.
    /// True once, when the card has arrived there.
    fn step(&mut self, seconds: f32, found: bool, bounds: Option<Rect>) -> bool {
        const PATIENCE: f32 = 2.4; // some programs take longer or have none
        self.age += seconds;
        let mut arrived = false;
        if let Some(bounds) = bounds.filter(|_| self.leaving == 0.0) {
            self.target = bounds;
            let (x, y) = bounds.center();
            let apart = (self.w.at - bounds.w).abs() + (self.h.at - bounds.h).abs() + (self.x.at - x).abs() + (self.y.at - y).abs();
            arrived = self.age > 0.22 && apart < 0.12 * (bounds.w + bounds.h); // the last stretch is covered while the card fades
        }
        if self.leaving > 0.0 || arrived || self.age > PATIENCE {
            self.leaving = self.leaving.max(0.001) + seconds / 0.24;
        }
        let (time, damping) = if found { (0.34, 1.0) } else { (0.46, 0.86) }; // quicker once the window waits
        let (x, y) = self.target.center();
        for (spring, to) in [(&mut self.x, x), (&mut self.y, y), (&mut self.w, self.target.w), (&mut self.h, self.target.h)] {
            spring.step(to, std::f32::consts::TAU / time, damping, seconds);
        }
        arrived
    }

    fn pane(&self) -> Rect {
        Rect::new(self.x.at - self.w.at / 2.0, self.y.at - self.h.at / 2.0, self.w.at.max(1.0), self.h.at.max(1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::tile::Ground;
    use std::time::{Duration, Instant};
    use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};

    const ICON: Rect = Rect::new(60.0, 60.0, 66.0, 66.0);
    const GUESS: Rect = Rect::new(460.0, 210.0, 1640.0, 970.0);

    /// Seconds until it is over, and where the card was then.
    fn play(rate: f32, window: impl Fn(f32) -> Option<Rect>) -> (f32, Motion, u32) {
        let mut motion = Motion::new(ICON, GUESS);
        let mut arrivals = 0;
        while motion.leaving < 1.0 {
            let bounds = window(motion.age);
            arrivals += motion.step(1.0 / rate, bounds.is_some(), bounds) as u32;
            assert!(motion.age < 5.0);
        }
        (motion.age, motion, arrivals)
    }

    fn apart(a: Rect, b: Rect) -> f32 {
        (a.x - b.x).abs() + (a.y - b.y).abs() + (a.w - b.w).abs() + (a.h - b.h).abs()
    }

    #[test]
    fn without_a_window_it_ends_by_itself() {
        for rate in [30.0, 60.0, 179.0] {
            let (seconds, motion, arrivals) = play(rate, |_| None);
            assert!((2.4..=2.64 + 2.0 / rate).contains(&seconds) && arrivals == 0, "{seconds}");
            assert!(apart(motion.pane(), GUESS) < 2.0);
        }
    }

    #[test]
    fn with_a_window_it_lands_on_it() {
        let window = Rect::new(300.0, 100.0, 1100.0, 700.0);
        for (rate, from) in [(60.0, 0.0), (60.0, 0.5), (179.0, 1.7), (30.0, 0.1)] {
            // It is still moving when it appears.
            let there = |age: f32| (age >= from).then(|| window.offset(((from + 0.2 - age).max(0.0)) * 200.0, 0.0));
            let (seconds, motion, arrivals) = play(rate, there);
            assert!(seconds > 0.46 && seconds < from + 1.0 && arrivals == 1, "{seconds}");
            // It may fade away before the window has come to rest, but follows until then.
            assert!(apart(motion.target, window) < 41.0 && apart(motion.pane(), motion.target) < 30.0, "{:?}", motion.pane());
        }
    }

    #[test]
    fn a_minimised_window_leaves_the_target_where_it_was() {
        let mut motion = Motion::new(ICON, GUESS);
        motion.step(0.016, true, Some(ICON.offset(500.0, 0.0)));
        assert!(!motion.step(0.016, true, None) && motion.target == ICON.offset(500.0, 0.0));
        // Once it fades it follows no longer.
        motion.leaving = 0.5;
        assert!(!motion.step(0.016, true, Some(GUESS)) && motion.target == ICON.offset(500.0, 0.0));
    }

    #[test]
    fn the_last_place_is_kept_for_each_program() {
        let folder = TestFolder::new();
        let place = folder.place();
        let path = Path::new(r"C:\x\a=b.c.lnk");
        assert_eq!(last_place(&place, path), None);
        let bounds = RECT { left: -1262, top: 484, right: -127, bottom: 1433 };
        remember(&place, path, bounds).unwrap();
        assert_eq!(read_ini(&place.settings(), "Windows", "a-b.c"), "-1262 484 1135 949");
        assert_eq!(last_place(&place, path), Some(bounds));
        for damaged in ["", "1 2 3", "1 2 0 5", "1 2 3 -4", "1 2 3 x", "1 2 3 4 5", "2147483647 0 5 5"] {
            write_ini(&place.settings(), "Windows", "a-b.c", Some(damaged)).unwrap();
            assert_eq!(last_place(&place, path), None, "{damaged}");
        }

        assert!(is_enabled(&place));
        set_enabled(&place, false).unwrap();
        assert!(!is_enabled(&place));
        set_enabled(&place, true).unwrap();
        assert!(is_enabled(&place) && !std::fs::read_to_string(place.settings()).unwrap().contains("OpenAnimation"));
    }

    #[test]
    fn our_own_windows_do_not_count() {
        struct Nothing;
        impl Handler for Nothing {
            fn message(&self, _message: &Message) -> Option<isize> {
                None
            }
        }
        let _ui = ui::Ui::start().unwrap();
        let mut made = HWND::default();
        ui::window(&ui::Look { style: WS_POPUP, area: RECT { left: 0, top: 0, right: 300, bottom: 200 }, ..Default::default() }, |handle| {
            made = handle;
            Ok(Nothing)
        })
        .unwrap();
        assert!(!is_app_window(made) && !is_app_window(HWND::default()) && bounds_of(HWND::default()).is_none());
        assert!(!is_app_window(crate::shell::desktop_window().unwrap_or_default()));
    }

    #[test]
    fn a_program_has_a_card_in_every_look() {
        let _com = crate::shell::Com::start().unwrap();
        let folder = TestFolder::new();
        let place = folder.place();
        let load = |look, path: &str| Loaded::new(&place, path.into(), Style { look, ..Style::default() });
        for look in [Look::Light, Look::Dark, Look::Clear, Look::Tinted] {
            let loaded = load(look, r"C:\Windows\regedit.exe").unwrap();
            assert_eq!((loaded.layers.ground == Ground::Glass, loaded.layers.sign.width, loaded.last), (look == Look::Clear, 256, None));
            assert!(loaded.layers.sign.pixels.iter().any(|v| *v > 0));
        }
        assert!(load(Look::Clear, r"C:\Windows\no such file.exe").is_none());
    }

    fn loaded() -> Loaded {
        let mut sign = Picture::new(256, 256);
        sign.pixels.fill(200);
        let style = Style { look: Look::Clear, ..Style::default() };
        Loaded { path: "x.lnk".into(), layers: Layers { ground: Ground::Glass, sign }, style, dimming: 0.0, last: None }
    }

    /// The windows are made, but in the tests they are never shown.
    #[test]
    fn one_animation_at_a_time_and_nothing_is_left() {
        let ui = ui::Ui::start().unwrap();
        let folder = TestFolder::new();
        let launcher = Launcher::new(Arc::new(folder.place()), Rc::new(Gfx::new().unwrap()));
        ui::spawn(async move {
            let (icon, area) = (RECT { left: 10, top: 10, right: 58, bottom: 58 }, RECT { left: 0, top: 0, right: 640, bottom: 400 });
            let show = || launcher.show(loaded(), icon, area, Seen::new().unwrap()).unwrap();
            let objects = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
            show();
            ui::sleep(100).await;
            close(&launcher.current.borrow().clone());
            ui::sleep(100).await;
            let before = objects();

            for _ in 0..20 {
                let (first, second) = (show(), show());
                assert!(first.upgrade().is_none() && second.upgrade().is_some());
                second.upgrade().unwrap().behind.set(Some(Picture::new(64, 40)));
                ui::sleep(20).await;
                let handle = second.upgrade().unwrap().handle;
                unsafe { DestroyWindow(handle)? }; // by somebody else
                assert!(second.upgrade().is_none());
            }
            ui::sleep(100).await;
            assert!(objects() <= before, "{before} -> {}", objects());

            // Left alone it ends by itself. Whatever window comes to the front meanwhile may end it earlier.
            let (last, start) = (show(), Instant::now());
            while last.upgrade().is_some() {
                assert!(start.elapsed() < Duration::from_secs(20));
                ui::sleep(50).await;
            }
            assert!(start.elapsed() > Duration::from_millis(400));
            ui::quit();
            Ok(())
        });
        ui.run();
    }
}
