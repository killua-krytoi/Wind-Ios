//! The settings window (SPEC 17).
//!
//! An ordinary window: it paints in `Handler::paint`, from a canvas through a [`crate::gfx::Dib`] and `BitBlt`, only what is seen.
//! A failed painting stays failed until something happens. Its buffers go when it is closed or minimised.
//!
//! [`Data`] is everything that is shown and needs no window; [`Page`] is the window: messages, and what follows from a [`Change`].

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, Interface, Result};

use crate::access::{self, Accessible, Part};
use crate::app::{App, Outcome};
use crate::backdrop::Backdrop;
use crate::controls::{Change, Colors, Control, DARK, Form, Kind, LIGHT};
use crate::gfx::{Canvas, Dib, Gfx, Picture, Rect};
use crate::place::Place;
use crate::style::{Look, Style};
use crate::tile::Drawing;
use crate::ui::{self, Handler, Message};
use crate::{folder, glass, install, launch, player, system, tiles};

// ---- what is shown, as plain data

/// What is in force, read when the window is opened or activated, on a worker thread.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub icons: bool,
    pub large_icons: bool,
    pub animation: bool,
    /// The widget that shows what is playing.
    pub player: bool,
    /// Its glass has the colours of the cover.
    pub player_colors: bool,
    pub autostart: bool,
    pub style: Style,
    pub shared_is_outdated: bool,
    pub folders: Vec<Folder>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub path: PathBuf,
    pub widget: bool,
    pub shows_name: bool,
}

/// What the user has set but not applied, and what is being done.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub style: Style,
    pub work: Option<Work>,
    /// Of the last work, until the next change (table in SPEC 17). None for [`crate::app::Outcome::Busy`]: the switch only springs back.
    pub result: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Work {
    Apply,
    Icons,
    LargeIcons,
    Sharpen,
}

impl State {
    /// All but `shared_is_outdated`, which takes longer. For a worker thread, as everything here reads files.
    fn read(place: &Place, root: HKEY) -> Self {
        let folder = |path: PathBuf| Folder { widget: folder::is_widget(&path), shows_name: folder::shows_name(place, &path), path };
        Self {
            icons: place.icons_are_on(),
            large_icons: place.large_icons_are_on(),
            animation: launch::is_enabled(place),
            player: player::is_on(place),
            player_colors: player::is_colored(place),
            autostart: install::autostart(root),
            style: Style::load(place),
            shared_is_outdated: false,
            folders: folder::on_desktop(place).into_iter().map(folder).collect(),
        }
    }

    async fn read_all(place: Arc<Place>) -> Self {
        ui::work(move || Self { shared_is_outdated: tiles::shared_is_outdated(&place), ..Self::read(&place, HKEY_CURRENT_USER) }).await
    }
}

// The numbers of the controls. Texts have none.
const STAGE: u32 = 1;
const ICONS: u32 = 2;
const BRIGHT: u32 = 3;
const COLORED: u32 = 4;
const HUE: u32 = 5;
const STRENGTH: u32 = 6;
const DENSITY: u32 = 7;
const LARGE_ICONS: u32 = 8;
const ANIMATION: u32 = 9;
const NEW_FOLDER: u32 = 10;
const AUTOSTART: u32 = 11;
const UNINSTALL: u32 = 12;
const APPLY: u32 = 13;
const PLAYER: u32 = 14;
const PLAYER_COLORS: u32 = 15;
const SHARPEN: u32 = 16;
/// And the next three.
const LOOK: u32 = 20;
/// Two for each folder: whether it is a widget, and whether it shows its name.
const FOLDERS: u32 = 100;

const LOOKS: [(Look, &str); 4] = [(Look::Light, "Default"), (Look::Dark, "Dark"), (Look::Clear, "Liquid Glass"), (Look::Tinted, "Tinted")];

fn control(id: u32, text: &str, kind: Kind) -> Control {
    Control { id, kind, text: text.into(), enabled: true, card: None, rule: false, beside: false, margin: (0.0, 0.0, 0.0, 0.0) }
}

fn text(text: &str, size: f32, faint: bool) -> Control {
    control(0, text, Kind::Text { size, weight: 400, faint, wrap: true })
}

fn head(name: &str) -> Control {
    Control { margin: (16.0, 22.0, 16.0, 7.0), ..text(name, 13.0, true) }
}

fn note(words: &str) -> Control {
    Control { margin: (16.0, 7.0, 16.0, 0.0), ..text(words, 12.0, true) }
}

fn switch(id: u32, text: &str, on: bool) -> Control {
    control(id, text, Kind::Switch { on, height: 44.0 })
}

/// All controls for a state, in their order. Pure, so that the rules of "Behaviour" can be tested without a window.
pub fn controls(state: &State, draft: &Draft) -> Vec<Control> {
    let (style, idle) = (&draft.style, draft.work.is_none());
    let (clear, tinted) = (style.look == Look::Clear, style.look == Look::Tinted);
    // While something is being switched its switch shows where it is going.
    let icons = state.icons != (draft.work == Some(Work::Icons));
    let large_icons = state.large_icons != (draft.work == Some(Work::LargeIcons));
    let zero_to_one = |value| Kind::Slider { value, most: 1.0, small: 0.02, large: 0.1, rainbow: false };
    let link = |id, text, danger| control(id, text, Kind::Button { accent: false, danger });

    let mut all = vec![
        Control { margin: (4.0, 0.0, 0.0, 12.0), ..control(0, "Settings", Kind::Text { size: 30.0, weight: 700, faint: false, wrap: true }) },
        control(STAGE, "", Kind::Space { height: 132.0 }),
        head("ICONS"),
    ];
    let mut card = vec![Control { enabled: idle, ..switch(ICONS, "iOS icons", icons) }];
    for (id, (look, name)) in (LOOK..).zip(LOOKS) {
        card.push(Control { rule: look == Look::Light, margin: (0.0, 8.0, 0.0, 8.0), ..control(id, name, Kind::Segment { group: 1, chosen: style.look == look }) });
    }
    if clear || tinted {
        card.push(Control { rule: true, ..switch(BRIGHT, "Light variant", style.bright) });
    }
    if clear {
        card.push(Control { rule: true, ..switch(COLORED, "Keep logo colors", style.colored) });
    }
    if tinted {
        let hue = Kind::Slider { value: style.hue, most: 360.0, small: 2.0, large: 15.0, rainbow: true };
        card.push(Control { rule: true, margin: (0.0, 10.0, 0.0, 0.0), ..text("Color", 14.0, false) });
        card.push(control(HUE, "Color", hue));
        card.push(Control { margin: (0.0, 6.0, 0.0, 0.0), ..text("Saturation", 14.0, false) });
        card.push(Control { margin: (0.0, 0.0, 0.0, 6.0), ..control(STRENGTH, "Saturation", zero_to_one(style.strength)) });
    }
    all.extend(card.into_iter().map(|c| Control { card: Some(1), ..c }));
    all.push(note("Windows asks for administrator rights for shortcuts of all users. The former icons are kept and come back when you turn this off."));

    all.push(head("LIQUID GLASS"));
    all.push(Control { card: Some(2), margin: (0.0, 8.0, 0.0, 0.0), ..control(DENSITY, "Glass density", zero_to_one(style.density)) });
    all.push(Control { card: Some(2), margin: (0.0, 0.0, 0.0, 8.0), ..text("Clear", 12.0, true) });
    all.push(Control { card: Some(2), margin: (0.0, 0.0, 0.0, 8.0), beside: true, ..text("Solid", 12.0, true) });
    all.push(note("Changes open folders, widgets, folder icons and Liquid Glass icons."));

    all.push(head("DESKTOP"));
    all.push(Control { card: Some(3), enabled: idle, ..switch(LARGE_ICONS, "Large icons without names", large_icons) });
    all.push(Control { card: Some(3), rule: true, ..switch(ANIMATION, "Animation when apps open", state.animation) });

    all.push(Control { card: Some(3), rule: true, ..switch(PLAYER, "Now Playing widget", state.player) });
    if state.player {
        all.push(Control { card: Some(3), rule: true, ..switch(PLAYER_COLORS, "Cover colors on the widget", state.player_colors) });
    }
    all.push(Control { card: Some(3), rule: true, enabled: idle, ..link(SHARPEN, "Fix blurry icons", false) });
    all.push(note("If all icons look blurry, Explorer is stuck with small pictures. This restarts it; open folder windows may close."));
    all.push(note("Now Playing shows the song from Spotify, a browser or any other player, with its cover and buttons. Drag it anywhere on the desktop."));

    all.push(head("FOLDERS"));
    for (id, folder) in (FOLDERS..).step_by(2).zip(&state.folders) {
        let name = folder.path.file_name().unwrap_or_default().to_string_lossy();
        let name = control(0, &name, Kind::Text { size: 14.0, weight: 600, faint: false, wrap: false });
        let row = |id, text, on| Control { card: Some(4), ..control(id, text, Kind::Switch { on, height: 38.0 }) };
        all.push(Control { card: Some(4), rule: id > FOLDERS, margin: (0.0, 12.0, 0.0, 0.0), ..name });
        all.push(row(id, "Widget on the desktop", folder.widget));
        all.push(Control { margin: (0.0, 0.0, 0.0, 6.0), ..row(id + 1, "Show name", folder.shows_name) });
    }
    all.push(Control { card: Some(4), rule: !state.folders.is_empty(), ..link(NEW_FOLDER, "New iOS folder", false) });

    all.push(head("APP"));
    all.push(Control { card: Some(5), ..switch(AUTOSTART, "Start with Windows", state.autostart) });
    all.push(Control { card: Some(5), rule: true, ..link(UNINSTALL, "Uninstall…", true) });
    all.push(note("Without this, widgets, large icons and new tiles do not come back after a restart until the program is running."));
    all
}

/// The text in the bottom bar, and whether `Apply` is enabled.
pub fn status(state: &State, draft: &Draft) -> (String, bool) {
    let changed = draft.style.of_tiles() != state.style.of_tiles() || draft.style.of_glass() != state.style.of_glass();
    let late = !changed && state.shared_is_outdated;
    let text = match (draft.work, &draft.result) {
        (Some(Work::Apply), _) => "Redrawing icons…",
        (Some(Work::Icons), _) => "Redrawing icons, Explorer will restart…",
        (Some(Work::LargeIcons), _) => "",
        (Some(Work::Sharpen), _) => "Explorer is restarting…",
        (None, Some(result)) => result,
        _ if changed && state.icons => "The look has been changed but not applied yet.",
        _ if changed => "The icons change once you turn on “iOS icons”.",
        _ if late => "Shared shortcuts and the marks on icons still have their former look. “Apply” updates them and needs administrator rights.",
        _ => "",
    };
    (text.into(), (changed || late) && draft.work.is_none())
}

/// What to say afterwards.
fn result(work: Work, outcome: Outcome) -> Option<String> {
    let text = match (outcome, work) {
        (Outcome::Busy, _) => return None,
        (Outcome::Refused, Work::Apply) => "Done, but shared shortcuts are as before: the rights were not granted.",
        (Outcome::Refused, _) => "Nothing has changed: administrator rights were not granted.",
        (Outcome::Done, _) => "Done.",
    };
    Some(text.into())
}

// ---- the contents of the window

/// A point that hits nothing.
const NOWHERE: (f32, f32) = (-1e6, -1e6);

struct Data {
    state: State,
    draft: Draft,
    colors: Colors,
    scale: f32,
    /// The scrolling column, and the bar at the bottom.
    forms: [Form; 2],
    /// Of the client area.
    size: (f32, f32),
    /// Heights with their margins.
    column: f32,
    bar: f32,
    scrolled: f32,
    /// While the scroll bar is dragged: from its top to the mouse.
    grip: Option<f32>,
    /// The ground in the preview, and the icons on it: as they are, and as tiles in the look being edited.
    behind: Picture,
    samples: Vec<Drawing>,
    tiles: Vec<Picture>,
}

impl Data {
    fn new(state: State, colors: Colors, scale: f32) -> Self {
        let draft = Draft { style: state.style.clone(), work: None, result: None };
        // The bar has the colour of a card all over.
        let forms = [Form::new(colors), Form::new(Colors { page: colors.card, ..colors })];
        Self {
            state, draft, colors, scale, forms, size: (0.0, 0.0), column: 0.0, bar: 0.0, scrolled: 0.0, grip: None,
            behind: ground(), samples: vec![], tiles: vec![],
        }
    }

    fn px(&self, length: f32) -> f32 {
        (length * self.scale).round()
    }

    /// Takes over what is in force now.
    fn read(&mut self, state: State) {
        let paths = |state: &State| state.folders.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        if paths(&state) != paths(&self.state) && self.focus() >= Some(FOLDERS) {
            // The numbers now stand for other folders: a click begun here must not end on a neighbour.
            self.forms[0].leave();
            self.forms[0].mouse_up(NOWHERE.0, NOWHERE.1);
        }
        self.state = state;
    }

    /// Brings the forms up to date, after any change of what is to be seen or of the size.
    fn show(&mut self, gfx: &Gfx) -> Result<()> {
        let (words, ready) = status(&self.state, &self.draft);
        self.forms[0].fill(controls(&self.state, &self.draft));
        self.forms[1].fill(vec![
            Control { margin: (0.0, 0.0, 16.0, 0.0), ..text(&words, 13.0, true) },
            Control { beside: true, enabled: ready, ..control(APPLY, "Apply", Kind::Button { accent: true, danger: false }) },
        ]);
        let room = (self.size.0 - self.px(40.0)).max(1.0);
        self.column = self.forms[0].arrange(gfx, room.min(self.px(620.0)), self.scale)? + self.px(14.0) + self.px(24.0);
        self.bar = self.forms[1].arrange(gfx, room, self.scale)? + 2.0 * self.px(12.0);
        self.scroll_to(self.scrolled);
        Ok(())
    }

    /// The height of what can be seen of the column.
    fn view(&self) -> f32 {
        (self.size.1 - self.bar).max(1.0)
    }

    fn scroll_to(&mut self, top: f32) {
        self.scrolled = top.min(self.column - self.view()).max(0.0).round();
    }

    /// Where a form begins in the window.
    fn corner(&self, form: usize) -> (f32, f32) {
        if form == 1 {
            return (self.px(20.0), self.view() + self.px(12.0));
        }
        let width = (self.size.0 - self.px(40.0)).min(self.px(620.0));
        (((self.size.0 - width) / 2.0).round(), self.px(14.0) - self.scrolled)
    }

    /// The scroll bar; none if everything can be seen.
    fn thumb(&self) -> Option<Rect> {
        let view = self.view();
        let length = (view * view / self.column).max(self.px(32.0)).min(view);
        let top = self.scrolled / (self.column - view) * (view - length);
        (self.column > view).then(|| Rect::new(self.size.0 - self.px(9.0), top, self.px(6.0), length))
    }

    /// Draws the samples in the look being edited, over an even ground as bright as that of the preview.
    fn draw_tiles(&mut self, gfx: &Gfx) {
        let behind = Some(Backdrop::even(glass::brightness(&self.behind.pixels)));
        let size = (72.0 * self.scale) as usize;
        self.tiles = self.samples.iter().filter_map(|s| s.tile(gfx, size, &self.draft.style, behind).ok()).collect();
    }

    // ---- painting

    fn paint(&self, gfx: &Gfx, canvas: &Canvas) -> Result<()> {
        let fill = |area: Rect, radius: f32, color: u32| -> Result<()> {
            canvas.fill(&gfx.rounded(area, radius)?.cast()?, &canvas.solid(color)?);
            Ok(())
        };
        fill(Rect::new(0.0, 0.0, self.size.0, self.size.1), 0.0, self.colors.page)?;
        let corner = self.corner(0);
        self.forms[0].paint(gfx, canvas, corner)?;
        if let Some(stage) = self.forms[0].place(STAGE) {
            self.paint_stage(gfx, canvas, stage.offset(corner.0, corner.1))?;
        }
        if let Some(thumb) = self.thumb() {
            let strength = if self.grip.is_some() { 0xC0 } else { 0x70 };
            fill(thumb.inflate(-1.0), thumb.w / 2.0, strength << 24 | self.colors.faint & 0xFFFFFF)?;
        }
        fill(Rect::new(0.0, self.view(), self.size.0, self.bar), 0.0, self.colors.card)?;
        self.forms[1].paint(gfx, canvas, self.corner(1))
    }

    fn paint_stage(&self, gfx: &Gfx, canvas: &Canvas, stage: Rect) -> Result<()> {
        // Fills the stage; what is too much is cut off on both sides.
        let (wide, high) = (self.behind.width as f32, self.behind.height as f32);
        let by = (stage.w / wide).max(stage.h / high);
        let (x, y) = stage.center();
        let ground = canvas.pattern(&self.behind, Rect::new(x - wide * by / 2.0, y - high * by / 2.0, wide * by, high * by))?;
        canvas.fill(&gfx.rounded(stage, 22.0 * self.scale)?.cast()?, &ground);
        let (step, (x, y)) = (self.px(90.0), stage.center());
        let left = x - step * self.tiles.len() as f32 / 2.0;
        for (i, tile) in self.tiles.iter().enumerate() {
            let (wide, high) = (tile.width as f32, tile.height as f32);
            let place = Rect::new((left + step * i as f32 + (step - wide) / 2.0).round(), (y - high / 2.0).round(), wide, high);
            canvas.image(&canvas.sprite(tile.clone())?, place, 1.0)?;
        }
        Ok(())
    }

    // ---- input, in points of the window

    /// Gives each form a point as it sees it. While a button is held both get it, as a slider may be dragged beyond its form.
    fn each(&mut self, (x, y): (f32, f32), held: bool, mut tell: impl FnMut(&mut Form, f32, f32) -> Option<Change>) -> Option<Change> {
        let over = (y >= self.view()) as usize;
        let mut change = None;
        for i in 0..2 {
            let (left, top) = self.corner(i);
            let (x, y) = if i == over || held { (x - left, y - top) } else { NOWHERE };
            change = change.or(tell(&mut self.forms[i], x, y));
        }
        change
    }

    fn mouse_down(&mut self, x: f32, y: f32) -> Option<Change> {
        if let Some(thumb) = self.thumb().filter(|t| x >= t.x - self.px(4.0) && y < self.view()) {
            // Beside it, the bar jumps there with its middle.
            self.grip = Some(if (thumb.y..thumb.y + thumb.h).contains(&y) { y - thumb.y } else { thumb.h / 2.0 });
            return self.mouse_move(x, y, true);
        }
        let change = self.each((x, y), false, Form::mouse_down);
        let over = (y >= self.view()) as usize;
        if self.forms[over].looks()[2].is_some() {
            self.forms[1 - over].leave(); // a disabled control, too: it would have the focus back later
        }
        change
    }

    fn mouse_move(&mut self, x: f32, y: f32, down: bool) -> Option<Change> {
        self.grip = self.grip.filter(|_| down);
        if let (Some(grip), Some(thumb)) = (self.grip, self.thumb()) {
            let room = (self.view() - thumb.h).max(1.0);
            self.scroll_to((y - grip) / room * (self.column - self.view()));
            return None;
        }
        self.each((x, y), down, |form, x, y| form.mouse_move(x, y, down))
    }

    fn mouse_up(&mut self, x: f32, y: f32) -> Option<Change> {
        self.grip = None;
        self.each((x, y), false, Form::mouse_up)
    }

    fn key(&mut self, key: VIRTUAL_KEY, shift: bool) -> Option<Change> {
        if key == VK_TAB {
            // From one form to the other at the ends, and round.
            let first = if self.forms[1].focus().is_some() || (shift && self.forms[0].focus().is_none()) { 1 } else { 0 };
            for form in [first, 1 - first, first] {
                if self.forms[form].tab(shift) {
                    self.forms[1 - form].leave(); // a disabled control, too: it would have the focus back later
                    break;
                }
            }
            self.reveal();
            return None;
        }
        if let Some(form) = self.forms.iter_mut().find(|f| f.focus().is_some()) {
            let (used, change) = form.key(key, shift);
            if used {
                self.reveal();
                return change;
            }
        }
        // What no control wants scrolls.
        let page = self.view();
        let by = match key {
            VK_UP => self.px(-16.0),
            VK_DOWN => self.px(16.0),
            VK_PRIOR => -page,
            VK_NEXT => page,
            VK_HOME => -self.column,
            VK_END => self.column,
            _ => return None,
        };
        self.scroll_to(self.scrolled + by);
        None
    }

    /// Scrolls the control with the focus into view.
    fn reveal(&mut self) {
        let Some((_, area)) = self.forms[0].focus() else { return };
        let around = area.offset(0.0, self.px(14.0)).inflate(self.px(12.0)); // now counted from the top of what scrolls
        if around.y < self.scrolled {
            self.scroll_to(around.y);
        } else if around.y + around.h > self.scrolled + self.view() {
            self.scroll_to(around.y + around.h - self.view());
        }
    }

    /// Changes whenever input has changed how the window looks, apart from a [`Change`].
    fn looks(&self) -> ([[Option<u32>; 3]; 2], f32, bool) {
        ([self.forms[0].looks(), self.forms[1].looks()], self.scrolled, self.grip.is_some())
    }

    fn step(&mut self, seconds: f32) -> bool {
        self.forms.iter_mut().fold(false, |moves, form| form.step(seconds) | moves)
    }

    // ---- screen readers: the parts of the column, then those of the bar

    fn parts(&self, x: f32, y: f32) -> Vec<Part> {
        let of = |i: usize| self.forms[i].parts((x + self.corner(i).0, y + self.corner(i).1));
        [of(0), of(1)].concat()
    }

    fn part_of(&self, id: u32) -> Option<usize> {
        self.forms[0].part_of(id).or_else(|| Some(self.forms[0].parts(NOWHERE).len() + self.forms[1].part_of(id)?))
    }

    /// The form a part belongs to, and its number there.
    fn owner(&mut self, part: usize) -> (&mut Form, usize) {
        let first = self.forms[0].parts(NOWHERE).len();
        if part < first { (&mut self.forms[0], part) } else { (&mut self.forms[1], part - first) }
    }

    fn focus(&self) -> Option<u32> {
        self.forms.iter().find_map(|f| f.focus()).map(|f| f.0)
    }
}

// ---- the window

type Job = Box<dyn FnOnce(&Place) -> Result<()> + Send>;

struct Page {
    window: HWND,
    /// Not there in the tests.
    app: Weak<App>,
    place: Arc<Place>,
    gfx: Rc<Gfx>,
    me: OnceCell<Weak<Page>>,
    data: RefCell<Data>,
    /// Kept from one painting to the next.
    buffers: RefCell<Option<(Canvas, Dib)>>,
    /// The frame clock is running for a switch.
    gliding: Cell<bool>,
    /// What has been switched and not written yet, in this order; true if it concerns a folder.
    jobs: RefCell<VecDeque<(bool, Job)>>,
    writing: Cell<bool>,
    /// Counts what makes a [`State`] that is still being read worthless.
    round: Cell<u32>,
}

thread_local!(static OPEN: RefCell<Weak<Page>> = const { RefCell::new(Weak::new()) });

/// Opens the window, or brings the one there is to the front.
pub fn open(app: &Rc<App>) -> Result<()> {
    // One that is closed may still be writing a setting.
    let there = || OPEN.with_borrow(Weak::upgrade).filter(|page| unsafe { IsWindow(Some(page.window)) }.as_bool());
    if let Some(page) = there() {
        page.to_front();
        return Ok(());
    }
    let app = app.clone();
    ui::spawn(async move {
        let place = app.place.clone();
        let state = ui::work(move || State::read(&place, HKEY_CURRENT_USER)).await;
        if let Some(page) = there() {
            page.to_front(); // asked for twice
            return Ok(());
        }
        let light = system::registry_number(HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "AppsUseLightTheme")?;
        let page = make(Rc::downgrade(&app), app.place.clone(), app.gfx.clone(), state, light != Some(0))?;
        OPEN.set(Rc::downgrade(&page));
        page.to_front();
        page.refresh(); // now with the question that takes longer
        page.load_preview();
        Ok(())
    });
    Ok(())
}

/// The window, not shown yet.
fn make(app: Weak<App>, place: Arc<Place>, gfx: Rc<Gfx>, state: State, light: bool) -> Result<Rc<Page>> {
    let scale = ui::scale();
    let look = ui::Look { title: "Wind-Ios", style: WS_OVERLAPPEDWINDOW, area: middle(560.0 * scale, 780.0 * scale), ..Default::default() };
    let page = ui::window(&look, |window| {
        let dark = BOOL::from(!light);
        // The title bar; an older Windows keeps it light.
        unsafe { _ = DwmSetWindowAttribute(window, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, size_of::<BOOL>() as u32) };
        Ok(Page {
            window, app, place, gfx, me: OnceCell::new(), data: RefCell::new(Data::new(state, if light { LIGHT } else { DARK }, scale)), buffers: RefCell::default(),
            gliding: Cell::default(), jobs: RefCell::default(), writing: Cell::default(), round: Cell::default(),
        })
    })?;
    _ = page.me.set(Rc::downgrade(&page));
    page.resized();
    Ok(page)
}

/// A place in the middle of the screen the mouse is on, no larger than that.
fn middle(width: f32, height: f32) -> RECT {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe {
        let mut mouse = POINT::default();
        _ = GetCursorPos(&mut mouse);
        _ = GetMonitorInfoW(MonitorFromPoint(mouse, MONITOR_DEFAULTTOPRIMARY), &mut info);
    }
    let RECT { left, top, right, bottom } = info.rcWork;
    let (width, height) = ((width as i32).min(right - left), (height as i32).min(bottom - top));
    let (left, top) = (left + (right - left - width) / 2, top + (bottom - top - height) / 2);
    RECT { left, top, right: left + width, bottom: top + height }
}

/// What the preview shows its icons on: soft light from the upper left on slate, not the wallpaper of the user.
fn ground() -> Picture {
    let (width, height) = (560, 140);
    let pixel = |i: usize| {
        let (x, y) = ((i % width) as f32 / width as f32, (i / width) as f32 / height as f32);
        let light = (1.0 - (x * 0.8 + y * 0.5)).max(0.0);
        [(96.0, 100.0), (80.0, 90.0), (68.0, 82.0)].map(|(dark, more)| (dark + more * light) as u8)
    };
    Picture { width, height, pixels: (0..width * height).flat_map(|i| { let [b, g, r] = pixel(i); [b, g, r, 255] }).collect() }
}

impl Page {
    fn to_front(&self) {
        unsafe {
            _ = ShowWindow(self.window, if IsIconic(self.window).as_bool() { SW_RESTORE } else { SW_SHOW });
            _ = SetForegroundWindow(self.window);
        }
    }

    fn redraw(&self) {
        unsafe { _ = InvalidateRect(Some(self.window), None, false) };
    }

    /// Brings everything on the screen up to date with the data, and lets switches glide.
    fn show(self: &Rc<Self>) {
        _ = self.data.borrow_mut().show(&self.gfx); // text that cannot be laid out now may be at the next event
        self.redraw();
        if !ui::animations_are_on() {
            self.data.borrow_mut().step(1.0);
        }
        if self.data.borrow_mut().step(0.0) && !self.gliding.replace(true) {
            let me = Rc::downgrade(self);
            ui::every_frame(move |seconds| {
                let Some(page) = me.upgrade() else { return false };
                let more = page.data.borrow_mut().step(seconds);
                page.gliding.set(more);
                page.redraw();
                unsafe { _ = UpdateWindow(page.window) }; // painted before the clock asks for the next frame
                more
            });
        }
    }

    /// Also after having been minimised, when there is nothing to show and nothing to keep.
    fn resized(self: &Rc<Self>) {
        self.buffers.take();
        let mut area = RECT::default();
        unsafe { _ = GetClientRect(self.window, &mut area) };
        if area.right > 0 && area.bottom > 0 {
            self.data.borrow_mut().size = (area.right as f32, area.bottom as f32);
            self.show();
        }
    }

    // ---- input

    /// Everything the user does goes through here.
    fn input(self: &Rc<Self>, act: impl FnOnce(&mut Data) -> Option<Change>) {
        let (before, change, after) = {
            let mut data = self.data.borrow_mut();
            let (focus, looks) = (data.focus(), data.looks());
            let change = act(&mut data);
            ((focus, looks), change, (data.focus(), data.looks()))
        };
        if let Some(change) = change {
            self.changed(change);
        } else if before.1 != after.1 {
            self.redraw();
        }
        if after.0 != before.0 {
            self.announce_focus();
        }
        if let Some(Change::Switched(id, _) | Change::Chosen(id) | Change::Moved(id, _)) = change {
            let part = { let data = self.data.borrow(); data.part_of(id).and_then(|i| Some((i, data.parts(0.0, 0.0).get(i)?.role))) };
            if let Some((part, role)) = part {
                access::changed(self.window, part, role);
            }
        }
    }

    fn announce_focus(&self) {
        let part = { let data = self.data.borrow(); data.focus().and_then(|id| data.part_of(id)) };
        if let Some(part) = part {
            access::focused(self.window, part);
        }
    }

    /// What follows from a control that was used.
    fn changed(self: &Rc<Self>, change: Change) {
        self.data.borrow_mut().draft.result = None;
        match change {
            Change::Switched(ICONS, _) => self.work(Work::Icons),
            Change::Switched(LARGE_ICONS, _) => self.work(Work::LargeIcons),
            Change::Pressed(APPLY) => self.work(Work::Apply),
            Change::Pressed(SHARPEN) => self.work(Work::Sharpen),
            Change::Switched(ANIMATION, on) => {
                self.data.borrow_mut().state.animation = on;
                self.later(false, move |place| launch::set_enabled(place, on));
            }
            Change::Switched(PLAYER, on) => {
                self.data.borrow_mut().state.player = on;
                self.later(true, move |place| player::set_on(place, on));
            }
            Change::Switched(PLAYER_COLORS, on) => {
                self.data.borrow_mut().state.player_colors = on;
                self.later(true, move |place| player::set_colored(place, on));
            }
            Change::Switched(AUTOSTART, on) => {
                self.data.borrow_mut().state.autostart = on;
                self.later(false, move |place| install::set_autostart(HKEY_CURRENT_USER, place, on));
            }
            Change::Switched(id @ FOLDERS.., on) => self.folder_switched(id - FOLDERS, on),
            Change::Pressed(NEW_FOLDER) => {
                if let Some(app) = self.app.upgrade() {
                    unsafe { _ = ShowWindow(self.window, SW_MINIMIZE) }; // the name is typed on the desktop
                    ui::spawn(app.create_folder(None));
                }
            }
            Change::Pressed(UNINSTALL) => {
                let place = self.place.clone();
                ui::spawn(ui::work(move || install::start_uninstall(&place)));
            }
            _ => {
                let mut data = self.data.borrow_mut();
                edit(&mut data.draft.style, change);
                data.draw_tiles(&self.gfx);
            }
        }
        self.show();
    }

    fn folder_switched(self: &Rc<Self>, number: u32, on: bool) {
        let mut data = self.data.borrow_mut();
        let Some(folder) = data.state.folders.get_mut(number as usize / 2) else { return };
        let path = folder.path.clone();
        if number % 2 == 0 {
            folder.widget = on;
            drop(data);
            self.later(true, move |_| folder::set_widget(&path, on));
        } else {
            folder.shows_name = on;
            drop(data);
            self.later(true, move |_| folder::set_shows_name(&path, on));
        }
    }

    // ---- what takes time

    fn is_working(&self) -> bool {
        self.data.borrow().draft.work.is_some()
    }

    /// Reads what is in force; something may have been switched from the menu of the desktop. An unapplied look stays as chosen.
    fn refresh(self: &Rc<Self>) {
        if self.is_working() || self.writing.get() {
            return; // both read everything when they are done
        }
        self.round.update(|r| r + 1);
        let (me, round, place) = (Rc::downgrade(self), self.round.get(), self.place.clone());
        ui::spawn(async move {
            let state = State::read_all(place).await;
            if let Some(page) = me.upgrade() && page.round.get() == round {
                page.data.borrow_mut().read(state);
                page.show();
            }
            Ok(())
        });
    }

    /// Writes a setting that acts at once, one after the other: a switch flicked there and back must not end up the wrong way round.
    fn later(self: &Rc<Self>, of_folder: bool, job: impl FnOnce(&Place) -> Result<()> + Send + 'static) {
        self.round.update(|r| r + 1);
        self.jobs.borrow_mut().push_back((of_folder, Box::new(job)));
        if self.writing.replace(true) {
            return;
        }
        let page = self.clone(); // whatever was switched is written, even if the window is closed meanwhile
        ui::spawn(async move {
            let (mut done, mut folders) = (Ok(()), false);
            loop {
                let next = page.jobs.borrow_mut().pop_front();
                let Some((of_folder, job)) = next else { break };
                folders |= of_folder;
                let place = page.place.clone();
                done = done.and(ui::work(move || job(&place)).await);
            }
            page.writing.set(false);
            page.refresh(); // what could not be written springs back
            if folders && let Some(app) = page.app.upgrade() {
                done = done.and(app.panels.clone().sync_widgets().await);
            }
            done
        });
    }

    /// One of the slow switches, with the window locked.
    fn work(self: &Rc<Self>, work: Work) {
        let Some(app) = self.app.upgrade() else { return };
        if self.is_working() {
            return; // the switch springs back
        }
        self.round.update(|r| r + 1);
        let style = {
            let draft = &mut self.data.borrow_mut().draft;
            draft.work = Some(work);
            draft.style.clone()
        };
        let (me, place) = (Rc::downgrade(self), self.place.clone());
        ui::spawn(async move {
            let done = match work {
                Work::Apply => app.apply(style).await,
                Work::Icons => app.switch_icons().await,
                Work::LargeIcons => app.switch_large_icons().await,
                Work::Sharpen => app.sharpen().await,
            };
            let state = State::read_all(place).await;
            if let Some(page) = me.upgrade() {
                page.ended(work, done.as_ref().ok().copied(), state); // also after an error, or the window would stay locked
            }
            done.map(drop)
        });
    }

    fn ended(self: &Rc<Self>, work: Work, outcome: Option<Outcome>, state: State) {
        {
            let mut data = self.data.borrow_mut();
            data.read(state);
            data.draft.work = None;
            data.draft.result = outcome.and_then(|o| result(work, o));
        }
        self.show();
    }

    fn load_preview(self: &Rc<Self>) {
        let (me, place) = (Rc::downgrade(self), self.place.clone());
        ui::spawn(async move {
            let samples = ui::work(move || Gfx::new().map(|gfx| tiles::samples(&place, &gfx))).await?;
            if let Some(page) = me.upgrade() {
                let mut data = page.data.borrow_mut();
                data.samples = samples.into_iter().filter_map(Drawing::new).collect();
                data.draw_tiles(&page.gfx);
                page.redraw();
            }
            Ok(())
        });
    }
}

/// Takes a change over into the look being edited, rounded as it is saved.
fn edit(style: &mut Style, change: Change) {
    let hundredths = |v: f64| (v * 100.0).round_ties_even() / 100.0;
    match change {
        Change::Chosen(id) => style.look = LOOKS[(id - LOOK) as usize].0,
        Change::Switched(BRIGHT, on) => style.bright = on,
        Change::Switched(COLORED, on) => style.colored = on,
        Change::Moved(HUE, to) => style.hue = to.round_ties_even(),
        Change::Moved(STRENGTH, to) => style.strength = hundredths(to),
        Change::Moved(DENSITY, to) => style.density = hundredths(to),
        _ => {}
    }
}

impl Handler for Page {
    fn message(&self, message: &Message) -> Option<isize> {
        let me = self.me.get()?.upgrade()?; // none while the window is being made
        let Message { window, kind, w, l } = *message;
        let point = |p: POINT| (p.x as f32, p.y as f32);
        match kind {
            WM_SIZE => me.resized(),
            WM_GETMINMAXINFO => {
                let least = (480.0 * ui::scale()) as i32;
                // SAFETY: that is what this message carries.
                unsafe { (*(l.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: least, y: least } };
                return Some(0);
            }
            WM_ERASEBKGND => return Some(1), // every pixel is painted anyway
            WM_ACTIVATE if w.0 as u32 & 0xFFFF != WA_INACTIVE => me.refresh(),
            WM_SETFOCUS | WM_KILLFOCUS => {
                me.data.borrow_mut().forms.iter_mut().for_each(|f| f.active = kind == WM_SETFOCUS);
                me.redraw();
                if kind == WM_SETFOCUS {
                    me.announce_focus();
                }
            }
            WM_CLOSE if me.is_working() => return Some(0), // the work reports back to this window
            WM_KEYDOWN => {
                let key = VIRTUAL_KEY(w.0 as u16);
                let held = l.0 >> 30 & 1 == 1;
                if !(held && matches!(key, VK_SPACE | VK_RETURN)) {
                    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
                    me.input(|data| data.key(key, shift));
                }
                return Some(0);
            }
            // The second click of two quick ones comes as a double click.
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                unsafe { SetCapture(window) };
                let (x, y) = point(message.point());
                me.input(|data| data.mouse_down(x, y));
                return Some(0);
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: window, dwHoverTime: 0 };
                unsafe { _ = TrackMouseEvent(&mut track) };
                let (x, y) = point(message.point());
                me.input(|data| data.mouse_move(x, y, w.0 & 1 == 1)); // MK_LBUTTON
                return Some(0);
            }
            WM_LBUTTONUP => {
                let (x, y) = point(message.point());
                me.input(|data| data.mouse_up(x, y));
                unsafe { _ = ReleaseCapture() };
                return Some(0);
            }
            // Something else took the mouse away: nothing was clicked. After an ordinary click nothing is held any more.
            WM_CAPTURECHANGED => me.input(|data| data.mouse_up(NOWHERE.0, NOWHERE.1)),
            WM_MOUSELEAVE if unsafe { GetCapture() } != window => me.input(|data| data.mouse_move(NOWHERE.0, NOWHERE.1, false)),
            WM_MOUSEWHEEL => {
                let notches = (w.0 >> 16) as i16 as f32 / WHEEL_DELTA as f32;
                let mut at = message.point();
                unsafe { _ = ScreenToClient(window, &mut at) };
                let (x, y) = point(at);
                me.input(|data| {
                    data.scroll_to(data.scrolled - notches * 48.0 * data.scale);
                    data.mouse_move(x, y, w.0 & 1 == 1) // something else is under the mouse now
                });
                return Some(0);
            }
            _ => {}
        }
        None
    }

    fn paint(&self, dc: HDC, area: RECT) {
        let data = self.data.borrow();
        let mut buffers = self.buffers.borrow_mut();
        let painted = (|| {
            let (width, height) = (data.size.0 as usize, data.size.1 as usize);
            if width == 0 || height == 0 {
                return Ok(());
            }
            if buffers.is_none() {
                *buffers = Some((self.gfx.canvas(width, height)?, Dib::new(width, height)?));
            }
            let Some((canvas, dib)) = &mut *buffers else { return Ok(()) };
            canvas.draw(|canvas| data.paint(&self.gfx, canvas))?;
            canvas.copy_to(dib)?;
            unsafe { BitBlt(dc, area.left, area.top, area.right - area.left, area.bottom - area.top, Some(dib.dc), area.left, area.top, SRCCOPY) }
        })();
        if painted.is_err() {
            *buffers = None; // the next event begins with new ones
        }
    }

    fn accessible(&self) -> Option<&dyn Accessible> {
        Some(self)
    }
}

impl Accessible for Page {
    fn name(&self) -> String {
        "Settings".into()
    }

    fn parts(&self) -> Vec<Part> {
        let mut corner = POINT::default();
        unsafe { _ = ClientToScreen(self.window, &mut corner) };
        self.data.borrow().parts(corner.x as f32, corner.y as f32)
    }

    fn focus(&self) -> Option<usize> {
        let data = self.data.borrow();
        data.focus().and_then(|id| data.part_of(id))
    }

    fn act(&self, part: usize) {
        if let Some(me) = self.me.get().and_then(Weak::upgrade) {
            me.input(|data| { let (form, part) = data.owner(part); form.act(part) });
        }
    }

    fn set(&self, part: usize, value: &str) {
        if let Some(me) = self.me.get().and_then(Weak::upgrade) {
            me.input(|data| { let (form, part) = data.owner(part); form.set(part, value) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Role;
    use crate::place::TestFolder;
    use crate::shell;
    use crate::system::TestRegistry;
    use windows::Win32::Foundation::{LPARAM, WPARAM};

    fn state() -> State {
        let folder = |name: &str, widget, shows_name| Folder { path: PathBuf::from(r"C:\Desktop").join(name), widget, shows_name };
        State {
            icons: true, large_icons: false, animation: true, player: false, player_colors: true, autostart: true, style: Style::default(), shared_is_outdated: false,
            folders: vec![folder("Work", true, false), folder("Games and other things with a very long name that cannot possibly fit into one line of this window", false, true)],
        }
    }

    fn draft(style: Style) -> Draft {
        Draft { style, work: None, result: None }
    }

    fn looking(look: Look) -> Style {
        Style { look, bright: true, ..Style::default() }
    }

    fn find(controls: &[Control], id: u32) -> Option<&Control> {
        controls.iter().find(|c| c.id == id)
    }

    fn is_on(controls: &[Control], id: u32) -> bool {
        matches!(find(controls, id).unwrap().kind, Kind::Switch { on: true, .. })
    }

    #[test]
    fn each_look_has_its_rows() {
        for (number, (look, rows)) in [(Look::Light, &[][..]), (Look::Dark, &[]), (Look::Clear, &[BRIGHT, COLORED]), (Look::Tinted, &[BRIGHT, HUE, STRENGTH])].into_iter().enumerate() {
            let all = controls(&state(), &draft(looking(look)));
            let there: Vec<u32> = [BRIGHT, COLORED, HUE, STRENGTH].into_iter().filter(|id| find(&all, *id).is_some()).collect();
            assert_eq!(there, rows);
            let chosen: Vec<u32> = all.iter().filter(|c| matches!(c.kind, Kind::Segment { chosen: true, .. })).map(|c| c.id).collect();
            assert_eq!(chosen, [LOOK + number as u32]);
            assert!(find(&all, DENSITY).is_some());
        }
    }

    #[test]
    fn switches_show_what_is_in_force() {
        let mut state = state();
        let all = controls(&state, &draft(Style::default()));
        assert_eq!([ICONS, LARGE_ICONS, ANIMATION, AUTOSTART].map(|id| is_on(&all, id)), [true, false, true, true]);
        assert_eq!([0, 1, 2, 3].map(|n| is_on(&all, FOLDERS + n)), [true, false, false, true]);
        assert!(all.iter().all(|c| c.enabled));
        assert!(!is_on(&all, PLAYER) && find(&all, PLAYER_COLORS).is_none()); // nothing to colour
        assert!(is_on(&controls(&State { player: true, ..state.clone() }, &draft(Style::default())), PLAYER_COLORS));
        // Every number is there once, or focus and motion would go astray.
        let mut numbers: Vec<u32> = all.iter().map(|c| c.id).filter(|id| *id != 0).collect();
        numbers.sort();
        assert!(numbers.windows(2).all(|n| n[0] < n[1]));
        state.folders.clear();
        let all = controls(&state, &draft(Style::default()));
        assert!(find(&all, FOLDERS).is_none() && !find(&all, NEW_FOLDER).unwrap().rule);
    }

    #[test]
    fn while_something_is_switched_its_switch_shows_where_it_goes() {
        for (work, icons, large_icons) in [(Work::Apply, true, false), (Work::Icons, false, false), (Work::LargeIcons, true, true), (Work::Sharpen, true, false)] {
            let all = controls(&state(), &Draft { work: Some(work), ..draft(Style::default()) });
            assert_eq!((is_on(&all, ICONS), is_on(&all, LARGE_ICONS)), (icons, large_icons));
            let locked: Vec<u32> = all.iter().filter(|c| !c.enabled).map(|c| c.id).collect();
            assert_eq!(locked, [ICONS, LARGE_ICONS, SHARPEN]);
        }
    }

    #[test]
    fn what_the_bottom_bar_says() {
        let (on, off) = (state(), State { icons: false, ..state() });
        let late = State { shared_is_outdated: true, ..state() };
        let (same, other) = (draft(Style::default()), draft(looking(Look::Clear)));
        let denser = draft(Style { density: 0.6, ..Style::default() }); // no tile changes, but the glass
        let unseen = draft(Style { bright: true, hue: 3.0, ..Style::default() }); // Dark has neither
        let waiting = "The look has been changed but not applied yet.";
        let outdated = "Shared shortcuts and the marks on icons still have their former look. “Apply” updates them and needs administrator rights.";
        for (state, draft, text, ready) in [
            (&on, &same, "", false), (&on, &unseen, "", false), (&off, &same, "", false),
            (&on, &other, waiting, true), (&on, &denser, waiting, true),
            (&off, &other, "The icons change once you turn on “iOS icons”.", true),
            (&late, &same, outdated, true), (&late, &other, waiting, true),
        ] {
            assert_eq!(status(state, draft), (text.to_owned(), ready));
        }
        for (work, text) in [(Work::Apply, "Redrawing icons…"), (Work::Icons, "Redrawing icons, Explorer will restart…"), (Work::LargeIcons, ""), (Work::Sharpen, "Explorer is restarting…")] {
            assert_eq!(status(&late, &Draft { work: Some(work), ..other.clone() }), (text.to_owned(), false));
        }
        // The result stays, and what is still to be done can be done.
        assert_eq!(status(&late, &Draft { result: Some("Done.".into()), ..same }), ("Done.".to_owned(), true));

        let refused = "Nothing has changed: administrator rights were not granted.";
        for (work, outcome, text) in [
            (Work::Apply, Outcome::Done, Some("Done.")), (Work::Icons, Outcome::Done, Some("Done.")), (Work::LargeIcons, Outcome::Done, Some("Done.")),
            (Work::Apply, Outcome::Refused, Some("Done, but shared shortcuts are as before: the rights were not granted.")), (Work::Icons, Outcome::Refused, Some(refused)),
            (Work::Apply, Outcome::Busy, None), (Work::Icons, Outcome::Busy, None), (Work::LargeIcons, Outcome::Busy, None),
        ] {
            assert_eq!(result(work, outcome).as_deref(), text);
        }
    }

    #[test]
    fn a_look_is_rounded_as_it_is_saved() {
        let mut style = Style::default();
        for change in [Change::Chosen(LOOK + 3), Change::Switched(BRIGHT, true), Change::Switched(COLORED, true), Change::Moved(HUE, 211.7), Change::Moved(STRENGTH, 0.7249), Change::Moved(DENSITY, 0.1 + 0.2)] {
            edit(&mut style, change);
        }
        assert_eq!(style, Style { look: Look::Tinted, bright: true, colored: true, hue: 212.0, strength: 0.72, density: 0.3 });
    }

    /// Something to see without a window.
    fn data(gfx: &Gfx, colors: Colors, look: Look, size: (f32, f32), scale: f32) -> Data {
        let mut data = Data::new(state(), colors, scale);
        data.draft.style = looking(look);
        data.size = (size.0 * scale, size.1 * scale);
        data.show(gfx).unwrap();
        data
    }

    #[test]
    fn everything_has_a_name_and_tab_reaches_all_of_it() {
        let ui = ui::Ui::start().unwrap();
        let gfx = Gfx::new().unwrap();
        for look in LOOKS.map(|l| l.0) {
            let mut data = data(&gfx, LIGHT, look, (560.0, 780.0), 1.0);
            let parts = data.parts(0.0, 0.0);
            assert!(parts.iter().all(|p| !p.name.trim().is_empty() && p.area.right > p.area.left && p.area.bottom > p.area.top));
            let live: Vec<usize> = (0..parts.len()).filter(|i| parts[*i].role != Role::Text && parts[*i].enabled).collect();
            let focused = |data: &Data| data.part_of(data.focus().unwrap()).unwrap();
            for back in [false, true] {
                data.forms.iter_mut().for_each(Form::leave);
                let mut seen: Vec<usize> = live.iter().map(|_| { data.key(VK_TAB, back); focused(&data) }).collect();
                let last = *seen.last().unwrap();
                if back { seen.reverse() }
                assert_eq!(seen, live);
                data.key(VK_TAB, back);
                assert_ne!(focused(&data), last); // round, not stuck
            }
            // Wherever the focus goes, it can be seen.
            for _ in &live {
                data.key(VK_TAB, false);
                if let Some((_, area)) = data.forms[0].focus() {
                    let top = area.y + data.corner(0).1;
                    assert!(top >= 0.0 && top + area.h <= data.view(), "{top}");
                }
            }
        }
        drop(ui);
    }

    /// `Apply` keeps the focus while it is disabled during its own work, but not once something else has it.
    #[test]
    fn only_one_control_has_the_focus() {
        let ui = ui::Ui::start().unwrap();
        let gfx = Gfx::new().unwrap();
        for with_mouse in [true, false] {
            let mut data = data(&gfx, LIGHT, Look::Light, (560.0, 1500.0), 1.0);
            let click = |data: &mut Data, id| {
                let form = (id == APPLY) as usize;
                let ((left, top), (x, y)) = (data.corner(form), data.forms[form].place(id).unwrap().center());
                data.mouse_down(left + x, top + y);
                data.mouse_up(left + x, top + y)
            };
            assert_eq!(click(&mut data, APPLY), Some(Change::Pressed(APPLY)));
            data.draft.work = Some(Work::Apply);
            data.show(&gfx).unwrap();
            data.draft.work = None;
            data.state.style = data.draft.style.clone();
            data.show(&gfx).unwrap();
            assert_eq!(data.focus(), None);
            if with_mouse { _ = click(&mut data, LARGE_ICONS) } else { _ = data.key(VK_TAB, false) }
            let focus = data.focus();
            assert!(focus.is_some());
            data.draft.style.look = Look::Clear;
            data.show(&gfx).unwrap();
            assert!(data.focus() == focus && data.forms[1].focus().is_none());
            click(&mut data, ANIMATION);
            assert!(data.focus() == Some(ANIMATION) && data.forms[1].focus().is_none());
        }
        drop(ui);
    }

    #[test]
    fn a_folder_that_is_gone_takes_the_focus_along() {
        let ui = ui::Ui::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let mut data = data(&gfx, LIGHT, Look::Dark, (560.0, 1500.0), 1.0);
        let mut fewer = state();
        fewer.folders.remove(0);
        for (id, kept) in [(FOLDERS, None), (NEW_FOLDER, Some(NEW_FOLDER))] {
            data.read(state());
            data.show(&gfx).unwrap();
            let ((left, top), (x, y)) = (data.corner(0), data.forms[0].place(id).unwrap().center());
            data.mouse_down(left + x, top + y);
            data.read(state());
            assert_eq!(data.focus(), Some(id)); // nothing has changed
            data.read(fewer.clone());
            data.show(&gfx).unwrap();
            assert_eq!(data.focus(), kept);
            if kept.is_none() {
                assert_eq!(data.mouse_up(left + x, top + y), None);
            }
        }
        drop(ui);
    }

    #[test]
    fn scrolling_ends_at_both_ends() {
        let ui = ui::Ui::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let mut data = data(&gfx, LIGHT, Look::Tinted, (560.0, 780.0), 1.0);
        let most = data.column - data.view();
        assert!(most > 100.0);
        for (key, at) in [(VK_UP, 0.0), (VK_DOWN, 16.0), (VK_END, most), (VK_NEXT, most), (VK_HOME, 0.0)] {
            data.key(key, false);
            assert_eq!(data.scrolled, at);
        }
        // With the mouse at the scroll bar, dragged far beyond its end.
        let thumb = data.thumb().unwrap();
        data.mouse_down(thumb.x, thumb.y + 5.0);
        assert_eq!(data.scrolled, 0.0);
        data.mouse_move(0.0, 5000.0, true);
        assert_eq!((data.scrolled, data.thumb().map(|t| (t.y + t.h).round())), (most, Some(data.view())));
        data.mouse_up(0.0, 5000.0);
        data.mouse_move(0.0, 0.0, false);
        assert_eq!(data.scrolled, most);
        // What lies hidden behind the bar cannot be clicked there.
        data.key(VK_HOME, false);
        for y in (data.view() as i32 + 1..780).step_by(3) {
            data.mouse_down(100.0, y as f32);
            assert!(data.forms[0].focus().is_none());
            data.mouse_up(NOWHERE.0, NOWHERE.1);
        }
        data.size.1 = 3000.0;
        data.show(&gfx).unwrap();
        assert!(data.scrolled == 0.0 && data.thumb().is_none());
        drop(ui);
    }

    /// A window that is never shown, and has no program behind it.
    fn page(folder: &TestFolder) -> Rc<Page> {
        make(Weak::new(), Arc::new(folder.place()), Rc::new(Gfx::new().unwrap()), state(), true).unwrap()
    }

    /// Runs a test on a UI thread of its own.
    fn run(test: impl Future<Output = Result<()>> + 'static) {
        let ui = ui::Ui::start().unwrap();
        let ended = Rc::new(Cell::new(false));
        let mark = ended.clone();
        ui::spawn(async move {
            test.await.unwrap();
            mark.set(true);
            ui::quit();
            Ok(())
        });
        ui.run();
        assert!(ended.get());
    }

    #[test]
    fn a_window_leaves_nothing_behind() {
        use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};
        run(async {
            let folder = TestFolder::new();
            let place = Arc::new(folder.place());
            let gfx = Rc::new(Gfx::new()?);
            let objects = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
            let mut screen = Dib::new(600, 800)?;
            let mut once = || -> Result<()> {
                let page = make(Weak::new(), place.clone(), gfx.clone(), state(), true)?;
                // A window that is not shown is never asked to paint.
                page.paint(screen.dc, RECT { left: 0, top: 0, right: 600, bottom: 800 });
                assert!(page.buffers.borrow().is_some());
                assert_eq!(screen.pixels()[..3], [0xF7, 0xF2, 0xF2]);
                let (window, weak) = (page.window, Rc::downgrade(&page));
                drop(page);
                unsafe { DestroyWindow(window)? };
                assert!(weak.upgrade().is_none());
                Ok(())
            };
            once()?;
            let before = objects();
            for _ in 0..100 {
                once()?;
            }
            assert!(objects() < before + 10, "{before} {}", objects());
            Ok(())
        });
    }

    #[test]
    fn the_window_stays_open_during_work() {
        run(async {
            let folder = TestFolder::new();
            let page = page(&folder);
            let is_there = || unsafe { IsWindow(Some(page.window)) }.as_bool();
            let ask = |kind, w: usize, l: isize| unsafe { SendMessageW(page.window, kind, Some(WPARAM(w)), Some(LPARAM(l))) };
            page.data.borrow_mut().draft.work = Some(Work::Icons);
            page.show();
            ask(WM_CLOSE, 0, 0);
            assert!(is_there());
            // What the look will be can be changed meanwhile; the result stays until the next change.
            let glass = Accessible::parts(&*page).iter().position(|p| p.name == "Liquid Glass" && p.role == Role::Choice).unwrap();
            page.act(glass);
            page.ended(Work::Icons, Some(Outcome::Refused), state());
            let said = |page: &Page| { let data = page.data.borrow(); status(&data.state, &data.draft) };
            assert_eq!(said(&page), ("Nothing has changed: administrator rights were not granted.".to_owned(), true));
            page.act(glass - 1);
            assert_eq!(said(&page), (String::new(), false)); // Dark, as it is in force
            ask(WM_CLOSE, 0, 0);
            assert!(!is_there());
            Ok(())
        });
    }

    #[test]
    fn a_window_hears_mouse_and_keys() {
        run(async {
            let folder = TestFolder::new();
            let page = page(&folder);
            let ask = |kind, w: usize, l: isize| unsafe { SendMessageW(page.window, kind, Some(WPARAM(w)), Some(LPARAM(l))) };
            let part = |name: &str| { let parts = page.data.borrow().parts(0.0, 0.0); parts.into_iter().rfind(|p| p.name == name).unwrap() };
            let at = |p: &Part| ((p.area.top + p.area.bottom) as isize / 2) << 16 | (p.area.left + p.area.right) as isize / 2;
            let click = |down, name| { let l = at(&part(name)); ask(down, 1, l); ask(WM_LBUTTONUP, 0, l) };

            click(WM_LBUTTONDOWN, "Tinted");
            assert_eq!(page.data.borrow().draft.style.look, Look::Tinted);
            assert_eq!((page.focus().unwrap(), part("Color").value.as_str()), (page.data.borrow().part_of(LOOK + 3).unwrap(), "210"));
            // A quick second click counts, too.
            for (down, bright) in [(WM_LBUTTONDOWN, true), (WM_LBUTTONDBLCLK, false)] {
                click(down, "Light variant");
                assert_eq!(page.data.borrow().draft.style.bright, bright);
            }
            // Space held down switches once.
            ask(WM_KEYDOWN, VK_SPACE.0 as usize, 1);
            ask(WM_KEYDOWN, VK_SPACE.0 as usize, 1 << 30 | 2);
            assert!(page.data.borrow().draft.style.bright);
            ask(WM_KEYDOWN, VK_TAB.0 as usize, 1);
            ask(WM_KEYDOWN, VK_HOME.0 as usize, 1);
            assert_eq!(page.data.borrow().draft.style.hue, 0.0);
            // Losing the mouse drops what was begun.
            ask(WM_LBUTTONDOWN, 1, at(&part("Dark")));
            ask(WM_CAPTURECHANGED, 0, 0);
            ask(WM_LBUTTONUP, 0, at(&part("Dark")));
            assert_eq!(page.data.borrow().draft.style.look, Look::Tinted);
            Ok(())
        });
    }

    /// What is switched there and back quickly ends up as it was left. Reads nothing back: that would ask the real registry.
    #[test]
    fn settings_are_written_in_order() {
        run(async {
            let folder = TestFolder::new();
            let page = page(&folder);
            page.data.borrow_mut().draft.work = Some(Work::Apply); // keeps it from reading
            let turn = |on: bool| page.changed(Change::Switched(ANIMATION, on));
            for on in [false, true, false, true, false] {
                turn(on);
            }
            assert!(!page.data.borrow().state.animation && page.writing.get());
            while page.writing.get() {
                ui::sleep(10).await;
            }
            assert!(!launch::is_enabled(&page.place) && page.jobs.borrow().is_empty());
            turn(true);
            while page.writing.get() {
                ui::sleep(10).await;
            }
            assert!(launch::is_enabled(&page.place));
            Ok(())
        });
    }

    #[test]
    fn a_state_is_read() {
        let _com = shell::Com::start().unwrap();
        let (test, registry) = (TestFolder::new(), TestRegistry::new());
        let place = test.place();
        let path = place.desktop.join("Folder");
        std::fs::create_dir(&path).unwrap();
        std::fs::create_dir(place.desktop.join("Foreign")).unwrap();
        std::fs::write(path.join("desktop.ini"), "[.ShellClassInfo]\r\nDirectoryClass=IosFolder\r\n[IosFolder]\r\nWidget=1\r\nShowName=0\r\n").unwrap();
        launch::set_enabled(&place, false).unwrap();
        std::fs::write(place.former_layout(), "48 75 100").unwrap();
        let expected = State {
            icons: false, large_icons: true, animation: false, player: false, player_colors: true, autostart: false, style: Style::default(), shared_is_outdated: false,
            folders: vec![Folder { path, widget: true, shows_name: false }],
        };
        assert_eq!(State::read(&place, *registry.root), expected);
    }

    /// Writes what the window looks like to the folder wi-settings in the folder for temporary files.
    #[test]
    #[ignore = "to be looked at"]
    fn pictures() {
        let ui = ui::Ui::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let folder = std::env::temp_dir().join("wi-settings");
        std::fs::create_dir_all(&folder).unwrap();
        let save = |name: &str, data: &Data| {
            let canvas = gfx.canvas(data.size.0 as usize, data.size.1 as usize).unwrap();
            canvas.draw(|c| data.paint(&gfx, c)).unwrap();
            std::fs::write(folder.join(name), gfx.png(&canvas.picture().unwrap()).unwrap()).unwrap();
        };
        for (name, colors, look, size, scale, focus) in [
            ("light-tinted.png", LIGHT, Look::Tinted, (544.0, 1500.0), 1.0, None), ("dark-clear.png", DARK, Look::Clear, (544.0, 1500.0), 1.0, None),
            ("light-15.png", LIGHT, Look::Tinted, (544.0, 1500.0), 1.5, None), ("dark-15.png", DARK, Look::Clear, (544.0, 741.0), 1.5, Some(LOOK + 2)), ("window.png", DARK, Look::Tinted, (544.0, 741.0), 1.0, None),
            ("ring-switch.png", LIGHT, Look::Tinted, (544.0, 1500.0), 1.0, Some(ICONS)), ("ring-segment.png", LIGHT, Look::Tinted, (544.0, 1500.0), 1.0, Some(LOOK + 2)),
            ("ring-slider.png", LIGHT, Look::Tinted, (544.0, 1500.0), 1.0, Some(HUE)), ("ring-button.png", LIGHT, Look::Tinted, (544.0, 1500.0), 1.0, Some(APPLY)),
        ] {
            let mut data = data(&gfx, colors, look, size, scale);
            data.draft.result = Some("A status".into());
            if name == "dark-clear.png" {
                data.draft.work = Some(Work::LargeIcons);
            }
            if name == "window.png" {
                // Discs instead of programs.
                let disc = |n: usize| shell::Image { width: 256, height: 256, pixels: (0..65536usize).flat_map(|i| {
                    let (x, y) = (i as i32 % 256 - 128, i as i32 / 256 - 128);
                    [60 + 40 * n as u8, 200 - 30 * n as u8, 90, if x * x + y * y < 128 * 128 { 255 } else { 0 }]
                }).collect() };
                data.samples = (0..5).filter_map(|n| Drawing::new(disc(n))).collect();
                data.draw_tiles(&gfx);
            }
            data.show(&gfx).unwrap();
            while focus.is_some() && data.focus() != focus {
                data.key(VK_TAB, false);
            }
            save(name, &data);
        }
        drop(ui);
    }
}
