//! The resident program: what it hears, and what follows from it (SPEC 6, 8.7, 8.9).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_TIMEOUT, POINT};
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, w};

use crate::bulk::{self, Ready, Task};
use crate::combine::Combiner;
use crate::desk::{Desk, drag_button_is_down, mouse_is_down};
use crate::gfx::Gfx;
use crate::launch::Launcher;
use crate::panel::Panels;
use crate::place::Place;
use crate::shell::{self, Desktop};
use crate::store::same;
use crate::style::{Look, Style};
use crate::system::{self, Event, Instance, Watcher};
use crate::ui::{self, Handler, Message, Timer};
use crate::{bags, commands, desktop, explorer, folder, install, restart, settings, tiles};

/// How switching or applying went.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    Done,
    /// The user did not give administrator rights. Switching changed nothing; applying left what all users share as it was.
    Refused,
    /// Another switch was still at work; nothing happened.
    Busy,
}

/// Everything that lives as long as the program. Whoever needs something gets it from here; nothing is global.
pub struct App {
    pub place: Arc<Place>,
    pub gfx: Rc<Gfx>,
    pub desk: Rc<Desk>,
    pub launcher: Rc<Launcher>,
    pub panels: Rc<Panels>,
    combiner: Rc<Combiner>,
    /// iOS icons or large icons are being switched or a style applied: a second switch meanwhile is refused, refreshing waits.
    switching: Cell<bool>,
    /// The widgets are away because icons are being switched, see [`App::without_widgets`].
    away: Cell<bool>,
    /// We are restarting Explorer. The former one may answer for a while yet and must not be taken for the new one.
    restarting: Cell<bool>,
    /// A new desktop has been announced and not been seen to yet.
    announced: Cell<bool>,
    /// How many there have been.
    announcements: Cell<u32>,
    /// The list of the desktop that was seen to last.
    seen: Cell<isize>,
    /// [`App::desktop_replaced`] is at work; the timer rings again later instead of starting a second one.
    replacing: Cell<bool>,
    /// What has changed on the desktop since the last look, see [`App::desktop_changed`].
    pending: RefCell<Pending>,
    /// How many more looks there may be for now, see [`App::look_at_changes`].
    looks: Cell<u32>,
    /// What happens on the list of the present desktop. It has a thread of its own in each Explorer.
    heard: RefCell<Option<system::Listener>>,
    timers: OnceCell<Timers>,
}

thread_local! {
    /// For what other threads post: an `Rc` cannot go through them.
    static APP: RefCell<Weak<App>> = const { RefCell::new(Weak::new()) };
}

/// So many looks at changes at once, and then only a few a minute: another program may keep creating files on the desktop, or some mistake
/// of ours make a look cause the next one, and each starts a process that may draw all icons.
const MOST_LOOKS: u32 = 30;
const LOOKS_A_MINUTE: u32 = 5;

/// On the UI thread; nothing once the program is ending.
fn with_app(run: impl FnOnce(&Rc<App>)) {
    let app = APP.with_borrow(Weak::upgrade);
    if let Some(app) = app {
        run(&app);
    }
}

/// Names right on the desktop, or everything: there were too many to tell, or this is the start.
#[derive(Default)]
struct Pending {
    all: bool,
    names: BTreeSet<String>,
}

/// Each rings once and is started again when needed: nothing but `minute` runs while nothing happens.
struct Timers {
    /// See [`App::each_minute`].
    minute: Timer,
    /// 400 ms after the last change on the desktop.
    changed: Timer,
    /// 6 s after the last reason to look at the wallpaper.
    adapt: Timer,
    /// 1.5 s after the last event that concerns widgets, see [`App::refresh`].
    refresh: Timer,
}

/// Hidden and top level, title `IosFolders`: message-only windows do not hear broadcasts (SPEC 8.9). Also hears the end of the session.
struct Listener {
    app: Weak<App>,
    /// `TaskbarCreated`, whose number Windows gives out.
    taskbar_created: u32,
}

impl Handler for Listener {
    fn message(&self, message: &Message) -> Option<isize> {
        let app = self.app.upgrade()?;
        match message.kind {
            // Explorer still answers. The program goes on, as somebody else may still say no.
            WM_QUERYENDSESSION => {
                let desk = app.desk.clone();
                ui::finish(REMEMBERING, async move { _ = desk.remember().await });
                return Some(1);
            }
            WM_ENDSESSION if message.w.0 != 0 => {
                app.leave();
                return Some(0);
            }
            // Explorer says so a second after its desktop is there, and after a restart of our own that has been seen to by then.
            kind if kind == self.taskbar_created => if !app.knows_desktop() { app.expect_new_desktop() },
            WM_DISPLAYCHANGE => app.screen_changed(),
            WM_SETTINGCHANGE => app.refresh_soon(),
            _ => return None,
        }
        app.adapt_soon();
        None
    }
}

/// How long the layout may take at the end: whoever installs waits for us, and Windows only about five seconds.
const REMEMBERING: u32 = 2000;

/// How long `quit` may take besides restarting Explorer.
const LEAVING: Duration = Duration::from_secs(10);

/// Ends the process if it does not end by itself, on a thread of its own: the one with the windows may hang together with Explorer.
/// The program could not be replaced then, and would hold up the desktop until the user ends it. Not while Explorer is closed by us.
fn end_in_any_case(after: Duration) {
    std::thread::spawn(move || {
        let mut waited = Duration::ZERO;
        while waited < after {
            let pause = Duration::from_millis(100);
            std::thread::sleep(pause);
            waited = if restart::is_at_work() { Duration::ZERO } else { waited + pause };
        }
        unsafe { _ = TerminateProcess(GetCurrentProcess(), 0) }; // nothing that would wait for the other threads
    });
}

/// A message of SPEC 3.6.
#[derive(Clone, Debug, PartialEq)]
enum Command {
    Quit,
    New,
    Large,
    Icons,
    Settings,
    Open { folder: PathBuf, cursor: POINT, menu: bool },
}

impl Command {
    /// It may come from any program of the user. None for unknown commands; those of the C# version for itself (`recover`,
    /// `restart-desktop`) are among them.
    fn parse(message: &[String]) -> Option<Self> {
        let words: Vec<&str> = message.iter().map(String::as_str).collect();
        Some(match words[..] {
            ["quit", ..] => Self::Quit,
            ["new", ..] => Self::New,
            ["large", ..] => Self::Large,
            ["icons", ..] => Self::Icons,
            ["app", ..] => Self::Settings,
            [open @ ("open" | "settings"), folder, x, y] if Path::new(folder).is_absolute() => {
                Self::Open { folder: folder.into(), cursor: POINT { x: x.parse().ok()?, y: y.parse().ok()? }, menu: open == "settings" }
            }
            _ => return None,
        })
    }
}

/// Set back whatever happens.
struct Switching<'a>(&'a Cell<bool>);

impl Drop for Switching<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl App {
    fn new(place: Place) -> Result<Rc<Self>> {
        let (place, gfx) = (Arc::new(place), Rc::new(Gfx::new()?));
        let (desk, launcher) = (Desk::new(place.clone()), Launcher::new(place.clone(), gfx.clone()));
        let combiner = Combiner::new(place.clone(), gfx.clone(), desk.clone());
        let panels = Panels::new(place.clone(), gfx.clone(), desk.clone(), launcher.clone(), combiner.clone());
        let no = || Cell::new(false);
        Ok(Rc::new(Self {
            place, gfx, desk, launcher, panels, combiner, switching: no(), away: no(), restarting: no(), announced: no(), announcements: Cell::new(0), seen: Cell::new(0), replacing: no(),
            pending: RefCell::default(), looks: Cell::new(MOST_LOOKS), heard: RefCell::default(), timers: OnceCell::new(),
        }))
    }

    /// The life of the resident, from SPEC 6.1 to `quit`. `message` is what this process was started with.
    pub fn run(_instance: Instance, message: Vec<String>) -> Result<()> {
        let ui = ui::Ui::start()?;
        let app = Self::new(Place::real()?)?;
        APP.set(Rc::downgrade(&app));
        let remote = ui::remote();
        std::thread::spawn(move || {
            loop {
                match system::receive(commands::NAME) {
                    Ok(message) => {
                        if Command::parse(&message) == Some(Command::Quit) {
                            end_in_any_case(LEAVING);
                        }
                        remote.post(move || with_app(|app| app.handle(&message)));
                    }
                    // If somebody else holds the name, this would go round without end.
                    Err(_) => std::thread::sleep(Duration::from_secs(1)),
                }
            }
        });
        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        ui::window(&ui::Look { title: "IosFolders", style: WS_POPUP, ..Default::default() }, |_| Ok(Listener { app: Rc::downgrade(&app), taskbar_created }))?;
        app.set_timers();

        // The one before may have ended while icons were in the air.
        let veil = app.desk.veil();
        drop(ui::work(move || veil.lift()));
        // The desktop we find is like a new one: it may still be starting, too. Until it has been seen to nothing is remembered.
        app.expect_new_desktop();
        ui::spawn(quietly(app.clone().refresh()));

        let remote = ui::remote();
        let watcher = Watcher::new(&app.place.desktop, move |names| remote.post(move || with_app(|app| app.desktop_changed(&names))));
        // Installers put their shortcuts there. The names mean nothing on the other desktop, but that one of them is new says enough.
        let remote = ui::remote();
        let _shared_watcher = Watcher::new(&app.place.public_desktop, move |names| remote.post(move || with_app(|app| app.desktop_changed(&names))));
        app.desktop_changed(&[]);
        app.handle(&message);
        ui::spawn(quietly(app.clone().finish_turning_off()));
        if let Err(error) = &watcher {
            ui::report(error); // everything else works without it
        }
        ui.run();
        Ok(())
    }

    fn set_timers(self: &Rc<Self>) {
        let timer = |run: fn(&Rc<Self>)| {
            let app = Rc::downgrade(self);
            Timer::new(move || _ = app.upgrade().map(|app| run(&app)))
        };
        let app = Rc::downgrade(self);
        let minutes = Cell::new(0);
        let minute = Timer::new(move || {
            minutes.set(minutes.get() + 1);
            _ = app.upgrade().map(|app| app.each_minute(minutes.get()));
        });
        minute.start(60_000);
        _ = self.timers.set(Timers {
            minute,
            changed: timer(|app| ui::spawn(unless_late(app.clone().look_at_changes()))),
            adapt: timer(|app| ui::spawn(unless_late(app.clone().adapt()))),
            refresh: timer(|app| ui::spawn(quietly(app.clone().refresh()))),
        });
    }

    /// Remembers the layout, or sees to the desktop once more if that has failed. Rings again in a minute.
    fn each_minute(self: &Rc<Self>, minutes: u32) {
        if let Some(timers) = self.timers.get() {
            timers.minute.start(60_000);
        }
        self.looks.set((self.looks.get() + LOOKS_A_MINUTE).min(MOST_LOOKS));
        // Suspended: icons are being switched, or `desktop_replaced` has given up, even if the desk has settled since.
        if self.desk.is_unsettled() || self.panels.is_suspended() { self.refresh_soon() } else { ui::spawn(quietly(self.clone().remember())) }
        if self.heard.borrow().is_none() {
            _ = self.follow_desktop();
            let app = self.clone();
            ui::spawn(quietly(async move { app.hide_highlight().await }));
        }
        if minutes % 5 == 0 {
            self.adapt_soon(); // a slide show or a moving wallpaper announces nothing
        }
    }

    async fn remember(self: Rc<Self>) -> Result<()> {
        let had_grid = self.desk.known().is_some();
        self.desk.clone().remember().await?;
        // On a screen never seen before the grid comes with the first layout that is written down. Until then the widgets stood freely.
        if !had_grid && self.desk.known().is_some() { self.panels.clone().sync_widgets().await } else { Ok(()) }
    }

    /// Does what a message says, if it is a proper one.
    pub fn handle(self: &Rc<Self>, message: &[String]) {
        let app = self.clone();
        match Command::parse(message) {
            Some(Command::Quit) => ui::spawn(async move {
                _ = ui::within(REMEMBERING, app.desk.clone().remember()).await;
                while app.restarting.get() {
                    ui::sleep(50).await; // Explorer is closed, and nobody else would start it again
                }
                app.leave();
                Ok(())
            }),
            Some(Command::New) => ui::spawn(app.create_folder(message.get(2..4).and_then(|at| Some(POINT { x: at[0].parse().ok()?, y: at[1].parse().ok()? })))),
            Some(Command::Large) => ui::spawn(async move { app.switch_large_icons().await.map(drop) }),
            Some(Command::Icons) => ui::spawn(async move { app.switch_icons().await.map(drop) }),
            Some(Command::Settings) => ui::spawn(async move { settings::open(&app) }),
            Some(Command::Open { folder, cursor, menu }) => ui::spawn(async move {
                let asked = folder.clone();
                if ui::work(move || asked.is_dir()).await { app.panels.clone().open(folder, cursor, menu).await } else { Ok(()) }
            }),
            None => {}
        }
    }

    /// The end of the program. Whatever a child is at ends with it; the next start goes on with that.
    fn leave(&self) {
        if self.combiner.is_at_work() {
            self.desk.veil().lift();
        }
        self.panels.close_all();
        ui::quit();
    }

    /// None if somebody else is at it.
    fn begin_switching(&self) -> Option<Switching<'_>> {
        (!self.switching.replace(true)).then(|| Switching(&self.switching))
    }

    /// Whether [`App::switch_icons`], [`App::switch_large_icons`] or [`App::apply`] is at work.
    pub fn is_switching(&self) -> bool {
        self.switching.get()
    }

    /// SPEC 6.5.
    pub async fn switch_icons(self: Rc<Self>) -> Result<Outcome> {
        let Some(_switching) = self.begin_switching() else { return Ok(Outcome::Busy) };
        let on = !self.place.icons_are_on();
        let work = async {
            let ready = if on { Some(Ready::start().await?) } else { None };
            if !bulk::as_administrator(&self.place, on).await? {
                return Ok(Outcome::Refused);
            }
            let done = match ready {
                Some(ready) => self.desk.clone().while_files_change(ready.go()).await,
                None => self.in_child(Task::Off).await,
            };
            self.label_menu()?;
            done?;
            self.restart_desktop().await?;
            Ok(Outcome::Done)
        };
        let done = self.without_widgets(work).await?;
        if done == Outcome::Done {
            self.update_folders(vec![]).await?;
        }
        Ok(done)
    }

    /// Explorer sometimes draws all icons from small pictures, and nothing but a new one with an empty cache gets it out of that (SPEC 32).
    pub async fn sharpen(self: Rc<Self>) -> Result<Outcome> {
        let Some(_switching) = self.begin_switching() else { return Ok(Outcome::Busy) };
        self.without_widgets(async { self.restart_desktop().await.map(|_| Outcome::Done) }).await
    }

    /// `ApplyStyle` of SPEC 6.5.
    pub async fn apply(self: Rc<Self>, style: Style) -> Result<Outcome> {
        let Some(_switching) = self.begin_switching() else { return Ok(Outcome::Busy) };
        let tiles = self.place.icons_are_on() && style.of_tiles() != Style::load(&self.place).of_tiles();
        style.save(&self.place)?;
        if tiles {
            self.in_child(Task::Refresh(vec![])).await?; // the icons of our folders, too
        }
        let mut done = Outcome::Done;
        if self.clone().shared_is_outdated().await {
            let work = async {
                let place = self.place.clone();
                let overlays = ui::work(move || !tiles::overlays_are_hidden(&place)).await;
                if !bulk::as_administrator(&self.place, true).await? {
                    return Ok(Outcome::Refused);
                }
                unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) }; // the redrawn shared ones, too
                if overlays {
                    self.restart_desktop().await?;
                }
                Ok(Outcome::Done)
            };
            done = self.without_widgets(work).await?;
        }
        if tiles { self.show_widgets().await } else { self.update_folders(vec![]).await? }
        Ok(done)
    }

    /// `FinishTurningOff` (SPEC 6.5), the last step of the start. Its errors are not shown: the next start tries again.
    pub(crate) async fn finish_turning_off(self: Rc<Self>) -> Result<()> {
        if self.place.icons_are_on() || !self.place.icons().exists() {
            return Ok(());
        }
        let Some(_switching) = self.begin_switching() else { return Ok(()) };
        let any = self.in_child(Task::Off).await?;
        self.label_menu()?; // the program may have ended before it came to that
        if any {
            self.restart_desktop().await?;
            self.update_folders(vec![]).await?;
        }
        Ok(())
    }

    /// Large icons, from the menu or the settings. Refused while another switch is at work: a second click would turn them off
    /// while they are still being turned on.
    pub async fn switch_large_icons(self: Rc<Self>) -> Result<Outcome> {
        let Some(_switching) = self.begin_switching() else { return Ok(Outcome::Busy) };
        if !self.no_new_desktop().await {
            return Err(ERROR_TIMEOUT.into());
        }
        let done = if self.place.large_icons_are_on() { self.desk.clone().turn_off().await } else { self.desk.clone().turn_on().await };
        self.label_menu()?;
        self.show_widgets().await;
        done.map(|_| Outcome::Done)
    }

    /// The check marks, also after a failure: they may be on by then all the same.
    fn label_menu(&self) -> Result<()> {
        if cfg!(test) { Ok(()) } else { install::label_menu(HKEY_CURRENT_USER, &self.place) }
    }

    /// A folder that is deleted or in use has no widget for now; the next change tries again (SPEC 6.3).
    async fn show_widgets(&self) {
        _ = self.panels.clone().sync_widgets().await;
    }

    /// Every child process goes through here: it may replace files on the desktop (SPEC 24.4).
    async fn in_child(&self, task: Task) -> Result<bool> {
        self.desk.clone().while_files_change(task.run()).await
    }

    /// Something that ends with all icons changed. Where they lie is remembered before it begins, as Explorer chooses places of its own
    /// for replaced files, and there are no widgets meanwhile (SPEC 24.3, 24.4). They come back however it ends: here, or with
    /// the new desktop if one is on its way.
    async fn without_widgets(&self, work: impl Future<Output = Result<Outcome>>) -> Result<Outcome> {
        self.desk.no_child().await; // as long as one is at work nothing is remembered, and icons moved since would go back
        _ = self.desk.clone().remember().await; // a desktop that cannot be read keeps what was remembered last
        self.away.set(true);
        self.panels.suspend();
        let done = work.await;
        self.away.set(false);
        if !self.announced.get() && !self.replacing.get() {
            self.panels.resume();
            self.show_widgets().await;
        }
        done
    }

    /// `new` (SPEC 6.6). With large icons in the free cell nearest to where the menu was opened, as Windows does it with its own.
    pub async fn create_folder(self: Rc<Self>, near: Option<POINT>) -> Result<()> {
        let created = match near {
            Some(near) => self.combiner.clone().create(near).await?,
            None => None,
        };
        let place = self.place.clone();
        let path = match created {
            Some(path) => path,
            None => ui::work(move || folder::create(&place, &Gfx::new()?)).await?,
        };
        for _ in 0..40 {
            let asked = path.clone();
            // Explorer notices the new folder a moment later, and may be busy until then. If it never does, or hangs, the folder keeps its name.
            match explorer::ask(move || Desktop::open()?.begin_rename(&asked)).await {
                Ok(true) => break,
                Err(error) if error.code() == ERROR_TIMEOUT.to_hresult() => break,
                _ => {}
            }
            ui::sleep(50).await;
        }
        Ok(())
    }

    /// Restarts Explorer. The widgets go first: windows of ours that belong to a dying Explorer are what the C# version came to grief
    /// with (SPEC 18.1). They come back in [`App::desktop_replaced`], like after a restart by somebody else.
    ///
    /// Does not remember the layout: files may just have been replaced, and Explorer has put them anywhere. Whoever begins has done so.
    pub(crate) async fn restart_desktop(&self) -> Result<()> {
        // Large icons have their file. Without waiting: the last Explorer may not be ready for questions for another ten seconds.
        if !self.place.large_icons_are_on() && self.no_new_desktop().await {
            _ = self.desk.clone().keep().await; // a desktop that cannot be read is about to be replaced anyway
        }
        // From here on nobody makes a widget: the old Explorer may answer for a while yet, and must not get one.
        self.restarting.set(true);
        self.panels.suspend();
        self.desk.unsettle();
        let (place, places) = (self.place.clone(), self.desk.places());
        // If the places cannot be set, the icons are put back as soon as the new Explorer can be asked.
        let between = move || _ = places().map(|layout| bags::set_places(&layout, &place.public_desktop));
        let done = ui::work(move || restart::restart_explorer(true, between)).await;
        self.restarting.set(false);
        self.expect_new_desktop(); // `TaskbarCreated` has usually done it already, but not if something went wrong
        done
    }

    /// Waits until a new desktop has been seen to: before that its icons lie where Explorer has put them, and would be taken for
    /// the layout of the user. False if that takes more than a minute: another shell may be running.
    async fn no_new_desktop(&self) -> bool {
        for _ in 0..600 {
            if !self.announced.get() && !self.replacing.get() {
                return true;
            }
            ui::sleep(100).await;
        }
        false
    }

    fn knows_desktop(&self) -> bool {
        !self.restarting.get() && shell::list_window().is_ok_and(|list| list.0 as isize == self.seen.get())
    }

    /// On `TaskbarCreated`. Widgets outlive the desktop window that owned them; they are closed here and made anew for the new one.
    fn expect_new_desktop(&self) {
        self.announced.set(true);
        self.announcements.set(self.announcements.get().wrapping_add(1));
        self.panels.suspend();
        self.desk.unsettle();
        self.refresh_after(50); // the user is waiting for the icons and widgets
    }

    /// On WM_DISPLAYCHANGE. The desk stays unsettled even if the screen soon has its former size again: a game that has ended leaves
    /// the icons pushed together (SPEC 8.9).
    fn screen_changed(&self) {
        self.desk.unsettle();
        self.refresh_soon();
    }

    /// Also on WM_SETTINGCHANGE. After each of the three messages the [`Listener`] calls [`App::adapt_soon`], too.
    /// The pause lets the wallpaper finish fading.
    fn refresh_soon(&self) {
        self.refresh_after(1500);
    }

    fn refresh_after(&self, milliseconds: u32) {
        if let Some(timers) = self.timers.get() {
            timers.refresh.start(milliseconds);
        }
    }

    /// What the refresh timer does, in a task.
    async fn refresh(self: Rc<Self>) -> Result<()> {
        if self.replacing.get() || self.restarting.get() {
            self.refresh_after(if self.announced.get() { 100 } else { 1500 });
            return Ok(());
        }
        if self.announced.get() {
            self.replacing.set(true);
            let done = self.clone().desktop_replaced().await;
            self.replacing.set(false);
            return done;
        }
        if self.panels.is_suspended() && !self.away.get() {
            // `desktop_replaced` has given up. The desktop may have come after all, only more slowly.
            if explorer::is_ready().await {
                self.expect_new_desktop();
            }
            return Ok(());
        }
        if self.desk.is_unsettled() {
            _ = self.desk.clone().restore().await; // whatever becomes of the icons, the widgets need their places
        }
        if self.panels.is_suspended() {
            return Ok(()); // icons are being switched; whoever does that brings the widgets back
        }
        self.panels.clone().refresh_widgets().await
    }

    /// A new Explorer is there, whoever started it. It shows its icons within a second, but only after about ten it can be asked anything.
    /// So first comes what is to be seen, by messages; the rest is looked after later, and changes nothing if all went well.
    async fn desktop_replaced(self: Rc<Self>) -> Result<()> {
        let mine = self.announcements.get();
        let is_over = || self.restarting.get() || self.announcements.get() != mine; // then `refresh` does all of this again
        for _ in 0..100 {
            // Not for ever: it may be another shell, or a later Windows with other windows.
            if shell::list_window().is_ok() {
                break;
            }
            ui::sleep(30).await;
        }
        self.seen.set(shell::list_window().map_or(0, |list| list.0 as isize));
        let dressed = self.desk.clone().dress().await.unwrap_or(false);
        _ = self.follow_desktop(); // if it fails, the minute timer tries again
        if dressed {
            explorer::icons_are_there(self.desk.expected()).await;
            if !is_over() && !self.away.get() {
                self.panels.resume();
                self.show_widgets().await;
            }
        }
        let hidden = self.hide_highlight().await.is_ok();
        let mut tries = 0;
        while !explorer::is_ready().await {
            if is_over() {
                return Ok(());
            }
            tries += 1;
            if tries > 600 {
                self.announced.set(false);
                return Ok(()); // perhaps another shell runs. The minute timer goes on asking, as the desk stays unsettled
            }
            if tries == 15 {
                _ = self.panels.clone().refresh_widgets().await; // the wallpaper may not have been there yet when the glass took its picture
            }
            ui::sleep(100).await;
        }
        if is_over() {
            return Ok(());
        }
        self.announced.set(false);
        if !hidden {
            _ = self.hide_highlight().await;
        }
        explorer::icons_are_there(self.desk.expected()).await;
        let placed = self.desk.clone().put_back().await; // if it fails, the minute timer sees to it
        if self.away.get() || self.restarting.get() || self.announced.get() {
            return placed; // icons are being switched meanwhile, or this desktop is about to go or gone already
        }
        self.panels.resume();
        self.show_widgets().await; // whatever has become of the icons
        self.refresh_soon();
        placed
    }

    /// Listens to the list of the present desktop (SPEC 8.7).
    fn follow_desktop(self: &Rc<Self>) -> Result<()> {
        let former = self.heard.take();
        drop(former); // the thread it listened to may be gone
        let list = shell::list_window()?;
        let app = Rc::downgrade(self);
        let kinds = [EVENT_OBJECT_FOCUS, EVENT_SYSTEM_CAPTURESTART, EVENT_SYSTEM_CAPTUREEND, EVENT_OBJECT_INVOKED];
        let listener = system::Listener::new(&kinds, Some(list), move |event| _ = app.upgrade().map(|app| app.heard_from_desktop(event)))?;
        let former = self.heard.replace(Some(listener));
        drop(former); // outside the borrow
        Ok(())
    }

    /// Hides the blue highlight of the present desktop while iOS icons are on (SPEC 8.6). Windows waits until Explorer has seen to it, and one
    /// that has just started and draws dozens of new icons takes ten seconds. So it is given up soon, for the sake of the questions behind it.
    async fn hide_highlight(&self) -> Result<()> {
        if !self.place.icons_are_on() {
            return Ok(());
        }
        explorer::ask_briefly(1500, || desktop::hide_highlight(shell::list_window()?)).await
    }

    fn heard_from_desktop(self: &Rc<Self>, event: &Event) {
        if !shell::is_desktop_list(event.window) {
            return; // the thread has other windows, too
        }
        match event.kind {
            // A chosen icon is tinted blue as long as the list believes it has the focus.
            EVENT_OBJECT_FOCUS if self.place.icons_are_on() => ui::spawn(quietly(ui::work(|| desktop::hide_tint(shell::list_window()?)))), // the thread for questions may be watching a drag
            EVENT_SYSTEM_CAPTURESTART => self.desk.pressed(),
            EVENT_SYSTEM_CAPTUREEND => {
                self.adapt_soon(); // icons may have been moved
                // With the button still down a drag has begun, which is no time for questions.
                if drag_button_is_down() {
                    self.desk.released(|| self.combiner.can_fly(), Combiner::listener());
                } else if !mouse_is_down() {
                    self.launcher.released();
                }
            }
            EVENT_OBJECT_INVOKED if event.child > 0 => self.launcher.invoked(event.child - 1),
            _ => {}
        }
    }

    /// From the watcher, relative to the desktop; none at all stands for everything. Only the first part of a name counts, and names of more
    /// than two parts are left out. Starts the timer `changed` (SPEC 6.3).
    fn desktop_changed(&self, names: &[String]) {
        let near: Vec<_> = names.iter().filter(|name| name.split('\\').count() <= 2).filter_map(|name| name.split('\\').next()).collect();
        if near.is_empty() && !names.is_empty() {
            return;
        }
        {
            let mut pending = self.pending.borrow_mut();
            pending.all |= names.is_empty();
            pending.names.extend(near.into_iter().map(str::to_owned));
            if pending.names.len() > 1000 {
                *pending = Pending { all: true, ..Pending::default() }; // a look may be far off yet
            }
        }
        if let Some(timers) = self.timers.get() {
            timers.changed.start(400);
        }
    }

    /// What the timer `changed` does, in a task: starts itself again while [`App::is_switching`], otherwise takes everything out of
    /// `pending` and calls [`App::update_folders`].
    ///
    /// Never while a child is at work: they wait for each other, up to three minutes if one hangs, and there would soon be hundreds.
    async fn look_at_changes(self: Rc<Self>) -> Result<()> {
        if self.is_switching() || self.desk.a_child_is_at_work() || self.looks.get() == 0 {
            if let Some(timers) = self.timers.get() {
                timers.changed.start(400);
            }
            return Ok(());
        }
        self.looks.set(self.looks.get() - 1);
        let Pending { all, names } = self.pending.take();
        let named: Vec<_> = if all { vec![] } else { names.iter().map(|name| self.place.desktop.join(name)).collect() };
        let mut dissolving = vec![];
        if all || !named.is_empty() {
            let app = Rc::downgrade(&self);
            // An opened folder keeps what is in it until it is closed.
            let is_busy = move |folder: &Path| app.upgrade().is_some_and(|app| app.desk.is_watching() || app.is_switching() || app.panels.is_open(folder));
            dissolving = self.combiner.clone().dissolve_leftovers(named, is_busy).await;
        }
        match (all, names.is_empty()) {
            (true, _) => self.update_folders(vec![]).await,
            (false, true) => Ok(()), // none named would stand for all
            (false, false) => {
                let left: Vec<_> = names.iter().map(|name| self.place.desktop.join(name)).filter(|path| !dissolving.iter().any(|other| same(other, path))).collect();
                if left.is_empty() { Ok(()) } else { self.update_folders(left).await }
            }
        }
    }

    /// Icons of our folders, all of them if none is named, and the widgets. The widgets come whatever has become of the icons.
    ///
    /// `folders` may name files, or things that are gone: the child passes over them.
    pub(crate) async fn update_folders(&self, folders: Vec<PathBuf>) -> Result<()> {
        // Without tiles only our own folders have anything to draw.
        let place = self.place.clone();
        let named = folders.clone();
        let needed = self.place.icons_are_on()
            || ui::work(move || if named.is_empty() { !folder::on_desktop(&place).is_empty() } else { named.iter().any(|f| folder::is_ours(f)) }).await;
        let drawn = if needed { self.in_child(Task::Refresh(folders)).await.map(drop) } else { Ok(()) };
        self.show_widgets().await;
        drawn
    }

    /// `AdaptSoon` (SPEC 6.4).
    pub fn adapt_soon(&self) {
        if self.place.icons_are_on()
            && Style::load(&self.place).look == Look::Clear
            && let Some(timers) = self.timers.get()
        {
            timers.adapt.start(6000);
        }
    }

    /// Lets glass icons follow the wallpaper, once nobody has touched the desktop for a while.
    async fn adapt(self: Rc<Self>) -> Result<()> {
        if mouse_is_down() || self.desk.a_child_is_at_work() {
            self.adapt_soon();
            return Ok(());
        }
        if self.is_switching() || !self.desk.is_settled() { Ok(()) } else { self.update_folders(vec![]).await }
    }

    /// `SharedIsOutdated`, asked on a worker thread.
    pub async fn shared_is_outdated(self: Rc<Self>) -> bool {
        let place = self.place.clone();
        ui::work(move || tiles::shared_is_outdated(&place)).await
    }
}

/// For work that is tried again anyway, or that is no use telling: Explorer is restarting, or another shell runs.
async fn quietly(work: impl Future<Output = Result<()>>) -> Result<()> {
    _ = work.await;
    Ok(())
}

/// For work in the background: a child that was given up because Explorer hangs is no news, as it is tried again (SPEC 2).
async fn unless_late(work: impl Future<Output = Result<()>>) -> Result<()> {
    work.await.or_else(|error| if error.code() == ERROR_TIMEOUT.to_hresult() { Ok(()) } else { Err(error) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HWND;
    use crate::place::TestFolder;

    fn words(message: &[&str]) -> Vec<String> {
        message.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn only_proper_messages_are_commands() {
        let parse = |message: &[&str]| Command::parse(&words(message));
        let open = |menu| Some(Command::Open { folder: r"C:\Folder 2".into(), cursor: POINT { x: -5, y: 70 }, menu });
        assert_eq!(parse(&["open", r"C:\Folder 2", "-5", "70"]), open(false));
        assert_eq!(parse(&["settings", r"C:\Folder 2", "-5", "70"]), open(true));
        for (word, command) in [("quit", Command::Quit), ("new", Command::New), ("large", Command::Large), ("icons", Command::Icons), ("app", Command::Settings)] {
            assert_eq!(parse(&[word]), Some(command.clone())); // `quit` comes alone when installing
            assert_eq!(parse(&[word, "", "1", "2"]), Some(command));
        }
        for wrong in [
            &[][..], &[""], &["watch", "", "1", "2"], &["Quit"], &["recover", "", "1", "2"], &["restart-desktop"], &["open"], &["open", r"C:\x"], &["open", r"C:\x", "1"],
            &["open", r"C:\x", "1", "2", "3"], &["open", r"C:\x", "one", "2"], &["open", r"C:\x", "", ""], &["open", r"C:\x", "1", "99999999999"], &["settings", r"C:\x", "1.5", "2"],
            &["open", "", "1", "2"], &["open", "x", "1", "2"], &["open", r"..\x", "1", "2"],
        ] {
            assert_eq!(parse(wrong), None, "{wrong:?}");
        }
    }

    #[test]
    fn a_folder_that_is_gone_is_not_opened() {
        let ui = ui::Ui::start().unwrap();
        let folder = TestFolder::new();
        let app = App::new(folder.place()).unwrap();
        let gone = folder.join("gone");
        std::fs::write(folder.join("file"), "").unwrap();
        ui::spawn(async move {
            for path in [gone, app.place.desktop.join(r"..\file")] {
                app.handle(&words(&["open", &path.to_string_lossy(), "1", "2"]));
            }
            app.handle(&words(&["open", "x"]));
            app.handle(&[]);
            ui::sleep(200).await;
            assert!(app.panels.opened.borrow().upgrade().is_none());
            ui::quit();
            Ok(())
        });
        ui.run();
    }

    /// Icons are off and there are no folders of ours, so no child is needed.
    #[test]
    fn changes_are_gathered_until_there_is_time() {
        let ui = ui::Ui::start().unwrap();
        let folder = TestFolder::new();
        let app = App::new(folder.place()).unwrap();
        app.set_timers();
        ui::spawn(async move {
            let pending = || (app.pending.borrow().all, app.pending.borrow().names.iter().cloned().collect::<Vec<_>>());
            let waits = || app.timers.get().unwrap().changed.is_running();
            app.desktop_changed(&words(&[r"a\b\c", r"a\b\c\d"]));
            assert!(pending() == (false, vec![]) && !waits());
            app.desktop_changed(&words(&["b.lnk", r"a\c", "a", r"d\e\f"]));
            assert!(pending() == (false, words(&["a", "b.lnk"])) && waits());

            let switching = app.begin_switching();
            ui::sleep(600).await;
            assert!(pending().1.len() == 2 && waits()); // looks again later
            drop(switching);
            ui::sleep(900).await;
            assert!(pending() == (false, vec![]) && !waits());

            // Nor as long as a child is at work, or if there were too many looks before.
            app.desktop_changed(&words(&["a"]));
            app.desk.clone().while_files_change(ui::sleep(600)).await;
            assert!(pending().1.len() == 1 && waits());
            app.looks.set(0);
            ui::sleep(600).await;
            assert!(pending().1.len() == 1 && waits());
            app.each_minute(1);
            ui::sleep(600).await;
            assert!(pending() == (false, vec![]) && !waits() && app.looks.get() == LOOKS_A_MINUTE - 1);

            app.desktop_changed(&(0..2000).map(|i| i.to_string()).collect::<Vec<_>>());
            assert_eq!(pending(), (true, vec![]));
            ui::sleep(600).await;

            app.desktop_changed(&[]); // too many to tell
            assert!(pending() == (true, vec![]) && waits());
            ui::sleep(900).await;
            assert!(pending() == (false, vec![]) && !waits());

            // Glass follows the wallpaper only if there is any.
            let adapts = || { app.adapt_soon(); app.timers.get().unwrap().adapt.is_running() };
            assert!(!adapts());
            std::fs::create_dir(app.place.icons())?;
            std::fs::write(app.place.icons().join("on"), "")?;
            assert!(!adapts());
            Style { look: Look::Clear, ..Style::default() }.save(&app.place)?;
            assert!(adapts());
            ui::quit();
            Ok(())
        });
        ui.run();
    }

    /// The messages are sent only to our own window, made as in [`App::run`].
    #[test]
    fn the_listener_hears_what_concerns_the_desktop() {
        let ui = ui::Ui::start().unwrap();
        let folder = TestFolder::new();
        let app = App::new(folder.place()).unwrap();
        app.set_timers();
        let mut window = HWND::default();
        const CREATED: u32 = WM_USER + 1;
        ui::window(&ui::Look { title: "wi-test", style: WS_POPUP, ..Default::default() }, |made| {
            window = made;
            Ok(Listener { app: Rc::downgrade(&app), taskbar_created: CREATED })
        })
        .unwrap();
        ui::spawn(async move {
            let send = |kind, w| unsafe { SendMessageW(window, kind, Some(windows::Win32::Foundation::WPARAM(w)), None).0 };
            let refresh = &app.timers.get().unwrap().refresh;
            send(WM_SETTINGCHANGE, 0);
            assert!(refresh.is_running() && !app.desk.is_unsettled());
            refresh.stop();
            send(WM_DISPLAYCHANGE, 0);
            assert!(refresh.is_running() && app.desk.is_unsettled() && !app.panels.is_suspended());
            refresh.stop();
            send(CREATED, 0);
            assert!(refresh.is_running() && app.announced.get() && app.panels.is_suspended());
            refresh.stop();
            assert_eq!(send(WM_QUERYENDSESSION, 0), 1);
            assert_eq!(send(WM_ENDSESSION, 0), 0); // somebody else has said no
            ui::quit();
            Ok(())
        });
        ui.run();
    }

    #[test]
    fn quit_ends_the_program_in_time() {
        for end in ["quit", "the end of the session"] {
            let ui = ui::Ui::start().unwrap();
            let folder = TestFolder::new();
            let app = App::new(folder.place()).unwrap();
            let start = std::time::Instant::now();
            if end == "quit" {
                app.handle(&words(&["quit"]));
            } else {
                let listener = Listener { app: Rc::downgrade(&app), taskbar_created: WM_USER };
                let message = Message { window: HWND::default(), kind: WM_ENDSESSION, w: windows::Win32::Foundation::WPARAM(1), l: Default::default() };
                assert_eq!(listener.message(&message), Some(0));
            }
            ui.run();
            assert!(start.elapsed() < Duration::from_millis(REMEMBERING as u64 + 500), "{end}");
        }
    }

    /// Otherwise the user would be left without a taskbar.
    #[test]
    fn quit_waits_until_explorer_is_back() {
        let ui = ui::Ui::start().unwrap();
        let folder = TestFolder::new();
        let app = App::new(folder.place()).unwrap();
        app.restarting.set(true);
        app.handle(&words(&["quit"]));
        let (start, restarted) = (std::time::Instant::now(), app.clone());
        ui::spawn(async move {
            ui::sleep(400).await;
            restarted.restarting.set(false);
            Ok(())
        });
        ui.run();
        assert!(start.elapsed() >= Duration::from_millis(390) && !app.restarting.get());
    }

    /// Not a test: what the next one starts.
    #[test]
    #[ignore = "a part of the next one"]
    fn hanging() {
        if std::env::var_os("WIND_IOS_TEST_HANG").is_some() {
            end_in_any_case(Duration::from_millis(300));
            std::thread::sleep(Duration::from_secs(50));
        }
    }

    #[test]
    fn a_program_that_hangs_ends_all_the_same() {
        let start = std::time::Instant::now();
        let hanging = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::tests::hanging", "--ignored"])
            .env("WIND_IOS_TEST_HANG", "1")
            .stdout(std::process::Stdio::null())
            .status();
        assert!(hanging.unwrap().success() && start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_child_that_was_given_up_is_no_news() {
        let ui = ui::Ui::start().unwrap();
        ui::spawn(async {
            let failed = |code: windows::core::HRESULT| async move { Err(code.into()) };
            assert!(unless_late(failed(ERROR_TIMEOUT.to_hresult())).await.is_ok());
            assert!(unless_late(failed(windows::Win32::Foundation::E_ACCESSDENIED)).await.is_err());
            ui::quit();
            Ok(())
        });
        ui.run();
    }

    /// Nothing here asks Explorer: that would only happen once a new desktop is announced and nobody is restarting it.
    #[test]
    fn widgets_stay_away_as_long_as_they_must_and_come_back_in_any_case() {
        let ui = ui::Ui::start().unwrap();
        let folder = TestFolder::new();
        let app = App::new(folder.place()).unwrap();
        ui::spawn(async move {
            let (away, refreshed) = (|| app.panels.is_suspended(), || app.clone().refresh());

            // A change of a setting in the middle must not bring them back.
            for end in [Ok(Outcome::Refused), Err(windows::Win32::Foundation::E_FAIL.into())] {
                let done = app.without_widgets(async { refreshed().await?; assert!(away()); end.clone() }).await;
                assert!(done == end && !away());
            }

            // Nor does it begin while a child is at work: where the icons lie could not be remembered.
            let done = Rc::new(Cell::new(false));
            let mark = done.clone();
            let child = app.desk.clone().while_files_change(async move { ui::sleep(200).await; mark.set(true) });
            ui::spawn(async move { child.await; Ok(()) });
            ui::sleep(20).await;
            app.without_widgets(async { assert!(done.get()); Ok(Outcome::Done) }).await?;

            // After a change of the screen, which may be back to its former size, the icons are put back.
            app.screen_changed();
            refreshed().await?;
            assert!(!app.desk.is_unsettled());

            // The former Explorer still answers while it is being restarted.
            app.restarting.set(true);
            app.expect_new_desktop();
            refreshed().await?;
            assert!(away() && app.announced.get());
            app.restarting.set(false);

            // Nor does anything take what the new one shows by itself for the layout of the user.
            let switch = app.clone();
            ui::spawn(async move { _ = switch.switch_large_icons().await; Ok(()) });
            ui::sleep(300).await;
            assert!(app.is_switching());
            app.announced.set(false);
            ui::sleep(300).await;
            assert!(!app.is_switching());
            app.announced.set(true);

            // The new desktop brings them back, not the switch.
            app.without_widgets(async { Ok(Outcome::Done) }).await?;
            assert!(away());
            assert!(app.begin_switching().is_some_and(|_one| app.begin_switching().is_none()) && !app.is_switching());
            ui::quit();
            Ok(())
        });
        ui.run();
    }
}
