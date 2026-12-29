//! Icons that are held or on their way to a place (SPEC 27). Each has a small window of its own, so whatever is behind it goes on moving.
//! UI thread.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::gfx::{Canvas, Dib, Gfx, Picture, Rect, Sprite};
use crate::ui::{self, Handler, Message, Spring};
use crate::veil::{Hidden, Veil, cloak};

/// An icon as it is to be seen on the screen.
#[derive(Clone)]
pub struct Icon {
    pub path: PathBuf,
    pub area: RECT,
    pub picture: Picture,
}

pub fn rect(area: RECT) -> Rect {
    Rect::new(area.left as f32, area.top as f32, (area.right - area.left) as f32, (area.bottom - area.top) as f32)
}

/// The mouse carries more than that as Explorer does it: every icon is a window.
pub const MOST: usize = 16;

/// How much larger an icon is while it is held.
const RAISED: f32 = 1.12;

/// Our windows are cloaked in the moment the icons of the desktop are to be seen again (`Veil::together`). Until then they have to live.
pub struct HandingOver {
    veil: Arc<Veil>,
    from: u64,
    seconds: f32,
    frames: u32,
}

impl HandingOver {
    /// Once what was hidden may be seen.
    pub fn new(veil: Arc<Veil>) -> Self {
        Self { from: veil.now(), veil, seconds: 0.0, frames: 0 }
    }

    /// One frame. True when ours can go.
    pub fn step(&mut self, seconds: f32) -> bool {
        self.seconds += seconds;
        if self.veil.is_told(self.from) || self.seconds > 0.5 {
            self.frames += 1;
        }
        self.frames > 1
    }
}

/// What becomes of an icon.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Goal {
    /// It hangs on the mouse, this far from it.
    Mouse(f32, f32),
    /// The middle and the width compared to its own.
    Place(f32, f32, f32),
    /// It goes to nothing, at this point or where it is.
    Nowhere(Option<(f32, f32)>),
}

impl Goal {
    pub fn place(to: Rect, own: f32) -> Self {
        let (x, y) = to.center();
        Self::Place(x, y, to.w / own)
    }
}

/// Where one icon is.
#[derive(Clone, Copy, Debug)]
struct Motion {
    goal: Goal,
    /// Its middle.
    x: Spring,
    y: Spring,
    /// What is left of the way to the mouse: the picture comes a moment after the drag has begun.
    lag: (Spring, Spring),
    size: Spring,
    opacity: f32,
    /// Seconds before it sets off: several do not land all at once.
    wait: f32,
}

/// What all icons of a drag have in common.
#[derive(Clone, Copy, Debug, Default)]
struct Around {
    mouse: (f32, f32),
    /// Somebody else shows the held icons: Explorer or another program.
    is_elsewhere: bool,
    /// Over something that will take them in.
    is_welcome: bool,
}

impl Motion {
    fn new(at: Rect, mouse: (f32, f32), grabbed: (f32, f32)) -> Self {
        let (x, y) = at.center();
        let still = |at| Spring { at, speed: 0.0 };
        let hangs = (x - grabbed.0, y - grabbed.1);
        let lag = (still(x - mouse.0 - hangs.0), still(y - mouse.1 - hangs.1));
        Self { goal: Goal::Mouse(hangs.0, hangs.1), x: still(x), y: still(y), lag, size: still(1.0), opacity: 1.0, wait: 0.0 }
    }

    /// One frame. True when it has arrived.
    fn step(&mut self, around: Around, seconds: f32) -> bool {
        const TURN: f32 = std::f32::consts::TAU;
        if self.wait > 0.0 {
            self.wait -= seconds;
            return false;
        }
        let toward = |opacity: f32, to: f32, time: f32| if opacity < to { (opacity + seconds / time).min(to) } else { (opacity - seconds / time).max(to) };
        match self.goal {
            Goal::Mouse(dx, dy) => {
                self.lag.0.step(0.0, TURN / 0.22, 1.0, seconds);
                self.lag.1.step(0.0, TURN / 0.22, 1.0, seconds);
                let to = (around.mouse.0 + dx + self.lag.0.at, around.mouse.1 + dy + self.lag.1.at);
                if seconds > 0.0 {
                    // Smoothed, as the mouse is heard of in steps. It lands with this speed.
                    let speed = |now: f32, to: f32, was: f32| was + ((to - now) / seconds - was) * (seconds / 0.04).min(1.0);
                    (self.x.speed, self.y.speed) = (speed(self.x.at, to.0, self.x.speed), speed(self.y.at, to.1, self.y.speed));
                }
                (self.x.at, self.y.at) = to;
                self.size.step(if around.is_welcome { 0.9 } else { RAISED }, TURN / 0.34, 0.72, seconds);
                self.opacity = toward(self.opacity, if around.is_elsewhere { 0.0 } else { 1.0 }, 0.1);
                false
            }
            Goal::Place(x, y, size) => {
                self.x.step(x, TURN / 0.4, 0.86, seconds);
                self.y.step(y, TURN / 0.4, 0.86, seconds);
                self.size.step(size, TURN / 0.4, 0.86, seconds);
                self.opacity = toward(self.opacity, 1.0, 0.1);
                let rests = |spring: &Spring, to: f32, near: f32| (spring.at - to).abs() < near && spring.speed.abs() < near * 20.0;
                let has_arrived = rests(&self.x, x, 0.4) && rests(&self.y, y, 0.4) && rests(&self.size, size, 0.004);
                if has_arrived {
                    (self.x, self.y, self.size) = (Spring { at: x, speed: 0.0 }, Spring { at: y, speed: 0.0 }, Spring { at: size, speed: 0.0 });
                }
                has_arrived
            }
            Goal::Nowhere(at) => {
                if let Some((x, y)) = at {
                    self.x.step(x, TURN / 0.3, 1.0, seconds);
                    self.y.step(y, TURN / 0.3, 1.0, seconds);
                }
                self.size.step(0.2, TURN / 0.4, 1.0, seconds);
                self.opacity = toward(self.opacity, 0.0, 0.25);
                self.opacity == 0.0
            }
        }
    }

    /// Everything at once, for those who want no animations.
    fn jump(&mut self) {
        match self.goal {
            Goal::Place(x, y, size) => (self.x.at, self.y.at, self.size.at, self.opacity) = (x, y, size, 1.0),
            Goal::Nowhere(_) => self.opacity = 0.0,
            Goal::Mouse(..) => {}
        }
    }
}

struct Window(HWND);

impl Handler for Window {
    fn message(&self, _message: &Message) -> Option<isize> {
        None
    }
}

/// A picture in a window that only shows it. It goes when this is dropped.
struct Flyer {
    path: PathBuf,
    home: Rect,
    motion: Motion,
    window: HWND,
    canvas: Canvas,
    dib: Dib,
    picture: Picture,
    sprite: Sprite,
    /// What is in the window: size of the picture, and its place between the pixels.
    drawn: Option<(f32, f32, f32)>,
    is_shown: bool,
}

impl Drop for Flyer {
    fn drop(&mut self) {
        unsafe { _ = DestroyWindow(self.window) };
    }
}

impl Flyer {
    fn new(gfx: &Gfx, icon: Icon, motion: Motion) -> Result<Self> {
        let home = rect(icon.area);
        let side = (home.w.max(home.h) * RAISED * 1.12) as usize + 3; // the spring goes a little beyond
        let (canvas, dib) = (gfx.canvas(side, side)?, Dib::new(side, side)?);
        let sprite = canvas.sprite(icon.picture.clone())?;
        // The mouse does not notice it, and it is above everything, as the picture that Windows draws at the mouse.
        let extended = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let window = ui::window(&ui::Look { style: WS_POPUP, extended, area: icon.area, ..Default::default() }, |window| Ok(Window(window)))?.0;
        cloak(window, true); // until the icon of the desktop goes
        Ok(Self { path: icon.path, home, motion, window, canvas, dib, picture: icon.picture, sprite, drawn: None, is_shown: false })
    }

    fn draw(&mut self) -> Result<()> {
        let half = self.canvas.width as f32 / 2.0;
        let (x, y) = (self.motion.x.at - half, self.motion.y.at - half);
        let (left, top) = (x.floor(), y.floor());
        let (width, height) = (self.home.w * self.motion.size.at.max(0.01), self.home.h * self.motion.size.at.max(0.01));
        // Whole pixels at its own size, as the desktop draws it.
        let look = (width, x - left, y - top);
        if self.drawn != Some(look) {
            let to = Rect::new(half + look.1 - width / 2.0, half + look.2 - height / 2.0, width, height);
            self.canvas.draw(|canvas| canvas.image(&self.sprite, to, 1.0))?;
            self.canvas.copy_to(&mut self.dib)?;
            self.drawn = Some(look);
        }
        self.dib.show(self.window, left as i32, top as i32, self.motion.opacity)?;
        if !self.is_shown && !cfg!(test) {
            self.is_shown = true;
            unsafe { _ = ShowWindow(self.window, SW_SHOWNOACTIVATE) };
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Flying,
    /// All are at their places, and the desktop shows itself again under them.
    Landed,
}

/// Icons that began their way together.
pub struct Flight {
    flyers: RefCell<Vec<Flyer>>,
    around: Cell<Around>,
    state: Cell<State>,
    /// They stay where they have arrived until [`Flight::finish`].
    waits: Cell<bool>,
    has_arrived: Cell<bool>,
    are_given: Cell<bool>,
    veil: Arc<Veil>,
    leaving: RefCell<Option<HandingOver>>,
    /// What they stand for on the desktop is not to be seen as long as they are.
    hidden: RefCell<Vec<Hidden>>,
}

fn mouse() -> (f32, f32) {
    let mut at = POINT::default();
    unsafe { _ = GetCursorPos(&mut at) };
    (at.x as f32, at.y as f32)
}

impl Flight {
    /// Takes icons up with the mouse, which has seized them at `grabbed`. `hidden` hides what they are pictures of.
    pub fn take_up(gfx: &Gfx, icons: Vec<Icon>, grabbed: POINT, hidden: Hidden, veil: Arc<Veil>) -> Result<Rc<Self>> {
        let (mouse, grabbed) = (mouse(), (grabbed.x as f32, grabbed.y as f32));
        let flyers = icons.into_iter().map(|icon| {
            let motion = Motion::new(rect(icon.area), mouse, grabbed);
            Flyer::new(gfx, icon, motion)
        });
        let flight = Rc::new(Self {
            flyers: RefCell::new(flyers.collect::<Result<_>>()?), around: Cell::new(Around { mouse, ..Default::default() }), state: Cell::new(State::Flying),
            waits: Cell::default(), has_arrived: Cell::default(), are_given: Cell::default(), veil, leaving: RefCell::default(), hidden: RefCell::new(vec![hidden]),
        });
        let flying = flight.clone();
        let mut frames = 0;
        ui::every_frame(move |seconds| {
            frames += 1;
            if frames == 2 {
                flying.veil.together(flying.windows()); // they have their pictures by now
                flying.veil.tell_soon();
            }
            flying.step(seconds)
        });
        Ok(flight)
    }

    fn step(&self, seconds: f32) -> bool {
        let mut around = self.around.get();
        around.mouse = mouse();
        self.around.set(around);
        if self.state.get() == State::Landed {
            return self.leave(seconds);
        }
        let is_still = !ui::animations_are_on();
        let mut has_arrived = true;
        if self.are_given.get() {
            return true; // somebody else shows them
        }
        for flyer in self.flyers.borrow_mut().iter_mut() {
            has_arrived &= flyer.motion.step(around, seconds);
            if is_still {
                flyer.motion.jump();
            }
            _ = flyer.draw(); // one that fails is left out
        }
        self.has_arrived.set(has_arrived);
        if has_arrived && !self.waits.get() && self.state.get() == State::Flying {
            self.finish();
        }
        true
    }

    fn leave(&self, seconds: f32) -> bool {
        if !self.leaving.borrow_mut().as_mut().is_none_or(|leaving| leaving.step(seconds)) {
            return true;
        }
        self.flyers.take();
        false
    }

    fn windows(&self) -> Vec<HWND> {
        self.flyers.borrow().iter().map(|flyer| flyer.window).collect()
    }

    fn aim(&self, goal: impl Fn(&Flyer) -> Option<Goal>) {
        for (n, flyer) in self.flyers.borrow_mut().iter_mut().enumerate() {
            if let Some(goal) = goal(flyer) {
                flyer.motion.goal = goal;
                flyer.motion.wait = (n as f32 * 0.018).min(0.15);
            }
        }
        self.has_arrived.set(false);
    }

    pub fn is_held(&self) -> bool {
        self.state.get() == State::Flying && self.flyers.borrow().iter().any(|flyer| matches!(flyer.motion.goal, Goal::Mouse(..)))
    }

    pub fn has_arrived(&self) -> bool {
        self.has_arrived.get()
    }

    /// Whether the desktop has them again and our windows are gone.
    pub fn is_over(&self) -> bool {
        self.state.get() == State::Landed && self.flyers.borrow().is_empty()
    }

    /// Not for ever.
    pub async fn until_it_has_arrived(&self) {
        for _ in 0..60 {
            if self.has_arrived() || self.state.get() == State::Landed {
                return;
            }
            ui::sleep(16).await;
        }
    }

    pub fn is_elsewhere(&self) -> bool {
        self.around.get().is_elsewhere
    }

    /// Whether somebody else draws them at the mouse, and whether they would be taken in where they are.
    pub fn surround(&self, is_elsewhere: bool, is_welcome: bool) {
        self.around.set(Around { is_elsewhere, is_welcome, ..self.around.get() });
    }

    /// To places on the screen, by path; those without one go home. `hidden` hides what is there already.
    /// If they `wait` they stay there until [`Flight::may_go`].
    pub fn land(&self, places: &[(PathBuf, RECT)], hidden: Hidden, wait: bool) {
        self.waits.set(wait);
        self.hidden.borrow_mut().push(hidden);
        self.aim(|flyer| {
            let place = places.iter().find(|place| place.0 == flyer.path).map_or(flyer.home, |place| rect(place.1));
            Some(Goal::place(place, flyer.home.w))
        });
    }

    /// Into something that takes them in; there they wait for [`Flight::finish`] or [`Flight::go_home`]. Those without a slot go to the middle.
    pub fn go_into(&self, slot: impl Fn(&Path) -> Option<Rect>, middle: (f32, f32)) {
        self.waits.set(true);
        self.aim(|flyer| Some(slot(&flyer.path).map_or(Goal::Nowhere(Some(middle)), |slot| Goal::place(slot, flyer.home.w))));
    }

    /// To places in a panel, the first icon to the first; there they wait for [`Flight::vanish`].
    pub fn go_to(&self, places: &[RECT]) {
        if self.state.get() == State::Landed || places.is_empty() {
            return;
        }
        self.are_given.set(false);
        self.waits.set(true);
        let last = places.len() - 1;
        for (n, flyer) in self.flyers.borrow_mut().iter_mut().enumerate() {
            flyer.motion.goal = Goal::place(rect(places[n.min(last)]), flyer.home.w);
        }
        self.has_arrived.set(false);
    }

    pub fn paths(&self) -> Vec<PathBuf> {
        self.flyers.borrow().iter().map(|flyer| flyer.path.clone()).collect()
    }

    /// Whoever calls this has just drawn the same icons.
    pub fn vanish(&self) {
        self.windows().into_iter().for_each(|window| cloak(window, true));
        self.finish();
    }

    /// The desktop has them now.
    pub fn may_go(&self) {
        self.waits.set(false);
    }

    /// Whoever has taken them in draws them from now on: gives their pictures and where they are on the screen. Their own windows would lie
    /// over the same icons in the finished folder, and glass on glass is seen. Nothing while they are on their way, or the second time.
    pub fn give(&self) -> Vec<(Picture, Rect)> {
        if !self.has_arrived.get() || !self.waits.get() || self.are_given.replace(true) {
            return vec![];
        }
        self.flyers.borrow_mut().iter_mut().filter(|flyer| flyer.motion.opacity > 0.0).map(|flyer| {
            let motion = &mut flyer.motion;
            let (w, h) = (flyer.home.w * motion.size.at, flyer.home.h * motion.size.at);
            let area = Rect::new(motion.x.at - w / 2.0, motion.y.at - h / 2.0, w, h);
            motion.opacity = 0.0;
            _ = flyer.dib.show(flyer.window, area.x as i32, area.y as i32, 0.0);
            (flyer.picture.clone(), area)
        }).collect()
    }

    pub fn go_home(&self) {
        self.are_given.set(false);
        self.waits.set(false);
        self.aim(|flyer| Some(Goal::place(flyer.home, flyer.home.w)));
    }

    /// Into a widget, which sees to the files by itself. Those that are still there after two seconds were not wanted.
    pub fn sink(self: &Rc<Self>) {
        self.waits.set(true);
        self.aim(|_| Some(Goal::Nowhere(None)));
        let flight = self.clone();
        ui::spawn(async move {
            for _ in 0..20 {
                ui::sleep(100).await;
                if flight.flyers.borrow().iter().all(|flyer| !flyer.path.exists()) {
                    break;
                }
            }
            flight.finish();
            Ok(())
        });
    }

    /// The desktop shows its icons again, and ours go.
    pub fn finish(&self) {
        if self.state.get() == State::Flying {
            self.state.set(State::Landed);
            self.veil.hand_over(self.hidden.take(), self.windows());
            self.leaving.replace(Some(HandingOver::new(self.veil.clone())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: Rect = Rect::new(100.0, 100.0, 72.0, 72.0);

    fn mouse_at(x: f32, y: f32) -> Around {
        Around { mouse: (x, y), ..Default::default() }
    }

    fn play(motion: &mut Motion, around: Around, seconds: f32) -> f32 {
        let mut passed = 0.0;
        while passed < seconds {
            passed += 1.0 / 180.0;
            if motion.step(around, 1.0 / 180.0) {
                return passed;
            }
        }
        seconds
    }

    #[test]
    fn a_held_icon_catches_up_and_then_stays_on_the_mouse() {
        // Seized at its upper left, and the mouse has gone 30 px since.
        let mut motion = Motion::new(HOME, (150.0, 110.0), (120.0, 110.0));
        let mut before = motion.x.at;
        assert_eq!(before, 136.0);
        for _ in 0..90 {
            motion.step(mouse_at(150.0, 110.0), 1.0 / 180.0);
            assert!(motion.x.at >= before && motion.x.at - before < 3.0, "a jump of {}", motion.x.at - before);
            before = motion.x.at;
        }
        assert!((motion.x.at - 166.0).abs() < 0.1 && (motion.size.at - RAISED).abs() < 0.01);
        motion.step(mouse_at(400.0, 300.0), 1.0 / 180.0);
        assert!((motion.x.at - 416.0).abs() < 0.1 && (motion.y.at - 326.0).abs() < 0.1); // no delay any more
    }

    #[test]
    fn it_lands_softly_and_exactly() {
        for rate in [60.0, 179.0] {
            let mut motion = Motion::new(HOME, (136.0, 136.0), (136.0, 136.0));
            for i in 0..30 {
                motion.step(mouse_at(136.0 + i as f32 * 8.0, 136.0), 1.0 / rate);
            }
            motion.goal = Goal::place(Rect::new(414.0, 107.0, 72.0, 72.0), 72.0);
            let (mut seconds, mut speed) = (0.0, motion.x.speed);
            let mut furthest = 0f32;
            while !motion.step(Around::default(), 1.0 / rate) {
                seconds += 1.0 / rate;
                // No kick: the speed changes little from frame to frame.
                assert!((motion.x.speed - speed).abs() < 160.0 * 180.0 / rate, "{speed} {}", motion.x.speed);
                speed = motion.x.speed;
                furthest = furthest.max(motion.x.at);
                assert!(seconds < 1.0);
            }
            assert_eq!((motion.x.at, motion.y.at, motion.size.at), (450.0, 143.0, 1.0));
            assert!((0.25..0.75).contains(&seconds) && furthest < 480.0, "{seconds} {furthest}");
        }
    }

    /// Windows that are never shown, with everything else that a frame needs.
    #[test]
    #[ignore = "measures"]
    fn how_long_flying_takes() {
        let _com = crate::shell::Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        for count in [1, MOST] {
            let begun = std::time::Instant::now();
            let icon = |_| Icon { path: PathBuf::new(), area: RECT { left: 100, top: 100, right: 172, bottom: 172 }, picture: Picture::new(72, 72) };
            let mut flyers: Vec<_> = (0..count).map(|n| Flyer::new(&gfx, icon(n), Motion::new(HOME, (136.0, 136.0), (136.0, 136.0))).unwrap()).collect();
            println!("frame: {count} icons made in {:?}", begun.elapsed());
            for goal in [Goal::Mouse(0.0, 0.0), Goal::Place(700.0, 500.0, 1.0)] {
                let begun = std::time::Instant::now();
                for frame in 0..60 {
                    for flyer in &mut flyers {
                        flyer.motion.goal = goal;
                        flyer.motion.step(mouse_at(136.0 + frame as f32 * 5.0, 136.0), 1.0 / 180.0);
                        flyer.draw().unwrap();
                    }
                }
                println!("frame: {count} icons, {goal:?}: {:?}", begun.elapsed() / 60);
            }
        }
    }

    #[test]
    fn it_fades_where_others_show_it() {
        let mut motion = Motion::new(HOME, (136.0, 136.0), (136.0, 136.0));
        play(&mut motion, Around { is_elsewhere: true, ..mouse_at(136.0, 136.0) }, 0.2);
        assert_eq!(motion.opacity, 0.0);
        play(&mut motion, mouse_at(136.0, 136.0), 0.2);
        assert_eq!(motion.opacity, 1.0);
        motion.goal = Goal::Nowhere(None);
        assert!(play(&mut motion, Around::default(), 1.0) < 0.3 && motion.opacity == 0.0);
    }

    #[test]
    fn several_do_not_land_at_once() {
        let mut motion = Motion::new(HOME, (136.0, 136.0), (136.0, 136.0));
        (motion.goal, motion.wait) = (Goal::Place(500.0, 136.0, 1.0), 0.05);
        play(&mut motion, Around::default(), 0.04);
        assert_eq!(motion.x.at, 136.0);
        assert!(play(&mut motion, Around::default(), 2.0) < 1.0 && motion.x.at == 500.0);
    }
}
