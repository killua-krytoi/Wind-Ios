//! The UI thread: message loop, windows, tasks that wait without blocking, timers, the frame clock.
//!
//! The rule all of this serves (SPEC 6.7): **the UI thread never waits for Explorer, a disk or another process.**
//! Our widgets belong to Explorer's desktop window; if this thread hangs, the desktop of the user hangs with it.
//! Whatever may take longer than a frame goes to [`work`] or [`crate::explorer::ask`] and is awaited in a task ([`spawn`]).
//!
//! Anything that lets messages through (`.await`, `SendMessage`, `SetWindowPos`, `DestroyWindow`, a menu, a message box, COM)
//! can re-enter every handler on this thread: hold no `RefCell` borrow across it.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, HDC, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, Error, HSTRING, PCWSTR, Result, w};

use crate::access::{self, Accessible};
use crate::shell::Com;

// ---- the thread

type Job = Box<dyn FnOnce() + Send>;

/// Gives a UI thread something to do, from any thread.
#[derive(Clone)]
pub struct Remote {
    window: isize,
    jobs: Arc<Mutex<VecDeque<Job>>>,
}

impl Remote {
    /// Runs on the UI thread, in order, also during menus and dragging. Never waits.
    pub fn post(&self, job: impl FnOnce() + Send + 'static) {
        self.jobs.lock().unwrap().push_back(Box::new(job));
        unsafe { _ = PostMessageW(Some(HWND(self.window as _)), WM_JOBS, WPARAM(0), LPARAM(0)) }; // fails when the thread is ending
    }
}

const WM_JOBS: u32 = WM_APP;

thread_local! {
    static REMOTE: OnceCell<Remote> = const { OnceCell::new() };
    static WINDOWS: RefCell<HashMap<isize, Rc<dyn Handler>>> = RefCell::default();
    static TASKS: RefCell<HashMap<u64, Task>> = RefCell::default();
    static TIMERS: RefCell<HashMap<usize, Alarm>> = RefCell::default();
    static CLOCK: RefCell<Clock> = RefCell::default();
    static NEXT: Cell<u64> = const { Cell::new(1) };
}

/// This thread as the UI thread. One for each thread, made before anything else of this module.
pub struct Ui {
    window: HWND,
    _com: Com, // last: COM ends after all windows
}

impl Ui {
    pub fn start() -> Result<Self> {
        let com = Com::start()?;
        // Not one for broadcasts: message-only windows do not hear them.
        let window = unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), class()?, None, WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None)? };
        REMOTE.with(|r| _ = r.set(Remote { window: window.0 as isize, jobs: Arc::default() }));
        Ok(Self { window, _com: com })
    }

    /// Until [`quit`].
    pub fn run(&self) {
        while next_message() {}
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        // Taken out first: dropping them may run code that looks for the others.
        let tasks = TASKS.take();
        drop(tasks);
        for window in WINDOWS.with_borrow(|w| w.keys().copied().collect::<Vec<_>>()) {
            unsafe { _ = DestroyWindow(HWND(window as _)) };
        }
        let (timers, clock) = (TIMERS.take(), CLOCK.take());
        drop((timers, clock));
        unsafe { _ = DestroyWindow(self.window) };
    }
}

/// Handles one message; false at the end of the program.
fn next_message() -> bool {
    let mut message = MSG::default();
    unsafe {
        let more = GetMessageW(&mut message, None, 0, 0).0 > 0;
        if more {
            _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        more
    }
}

/// Ends [`Ui::run`].
pub fn quit() {
    unsafe { PostQuitMessage(0) }
}

/// The way back to this UI thread, for other threads.
pub fn remote() -> Remote {
    REMOTE.with(|r| r.get().expect("Ui::start comes first").clone())
}

fn number() -> u64 {
    NEXT.replace(NEXT.get() + 1)
}

// ---- tasks

struct Task {
    /// Taken out while it runs.
    future: Option<Pin<Box<dyn Future<Output = ()>>>>,
    /// Woken while it was running, in a menu's message loop for example.
    again: bool,
}

struct Wake(u64, Remote);

impl std::task::Wake for Wake {
    fn wake(self: Arc<Self>) {
        let id = self.0;
        self.1.post(move || poll(id));
    }
}

/// Runs a task on this thread, beginning a moment later. An error reaches the user through [`report`].
/// A task that waits for long should hold a `Weak` to what it belongs to.
pub fn spawn(task: impl Future<Output = Result<()>> + 'static) {
    let id = number();
    let future = Box::pin(async move {
        if let Err(error) = task.await {
            report(&error);
        }
    });
    TASKS.with_borrow_mut(|t| t.insert(id, Task { future: Some(future), again: false }));
    remote().post(move || poll(id));
}

fn poll(id: u64) {
    let taken = TASKS.with_borrow_mut(|tasks| {
        let task = tasks.get_mut(&id)?;
        task.again |= task.future.is_none();
        task.future.take()
    });
    let Some(mut future) = taken else { return };
    let waker = Waker::from(Arc::new(Wake(id, remote())));
    loop {
        if future.as_mut().poll(&mut Context::from_waker(&waker)).is_ready() {
            let task = TASKS.with_borrow_mut(|t| t.remove(&id));
            drop((future, task)); // outside the borrow
            return;
        }
        let once_more = TASKS.with_borrow_mut(|tasks| {
            let task = tasks.get_mut(&id)?; // none: the thread is ending
            if std::mem::take(&mut task.again) {
                return Some(future);
            }
            task.future = Some(future);
            None
        });
        match once_more {
            Some(f) => future = f,
            None => return,
        }
    }
}

struct Slot<T> {
    value: Option<T>,
    waker: Option<Waker>,
    closed: bool,
}

/// The end of a [`channel`] that answers, once, from any thread.
pub struct Answer<T>(Arc<Mutex<Slot<T>>>);

/// The end that waits. Gives None if the [`Answer`] was dropped without a word.
pub struct Reply<T>(Arc<Mutex<Slot<T>>>);

pub fn channel<T>() -> (Answer<T>, Reply<T>) {
    let slot = Arc::new(Mutex::new(Slot { value: None, waker: None, closed: false }));
    (Answer(slot.clone()), Reply(slot))
}

impl<T> Answer<T> {
    pub fn send(self, value: T) {
        self.0.lock().unwrap().value = Some(value);
    }

    /// Whether anybody still waits.
    pub fn is_wanted(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }
}

impl<T> Drop for Answer<T> {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap();
        slot.closed = true;
        let waker = slot.waker.take();
        drop(slot);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Future for Reply<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, context: &mut Context) -> Poll<Option<T>> {
        let mut slot = self.0.lock().unwrap();
        if slot.closed {
            return Poll::Ready(slot.value.take());
        }
        slot.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

/// Threads that have done their work and wait for more, by their ids. Windows loses a handle for every new thread that asks for icons,
/// so they are used again and again.
static IDLE: Mutex<Vec<(u32, Arc<Mutex<Option<Job>>>)>> = Mutex::new(vec![]);
const MOST_IDLE: usize = 2;

/// Does something slow on another thread, with COM for the shell. It begins at once, even if nobody awaits it.
pub fn work<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> impl Future<Output = T> {
    let (answer, reply) = channel();
    let job: Job = Box::new(move || answer.send(job()));
    let idle = IDLE.lock().unwrap().pop();
    match idle {
        Some((thread, next)) => {
            *next.lock().unwrap() = Some(job);
            unsafe { _ = PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0)) };
        }
        None => _ = std::thread::spawn(move || work_on(job)),
    }
    async { reply.await.expect("a worker has panicked") }
}

fn work_on(mut job: Job) {
    let _com = Com::start(); // without it the calls of the job fail, and say so
    let next = Arc::new(Mutex::new(None));
    let mut message = MSG::default();
    unsafe { _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) }; // from now on messages can be sent to this thread
    loop {
        job();
        {
            let mut idle = IDLE.lock().unwrap();
            if idle.len() >= MOST_IDLE {
                return;
            }
            idle.push((unsafe { GetCurrentThreadId() }, next.clone()));
        }
        job = loop {
            let given = next.lock().unwrap().take();
            if let Some(job) = given {
                break job;
            }
            // Not just waiting: COM needs its messages handled.
            if unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                unsafe { DispatchMessageW(&message) };
            }
        };
    }
}

pub async fn sleep(milliseconds: u32) {
    let (answer, reply) = channel();
    let answer = Cell::new(Some(answer));
    let timer = Timer::new(move || drop(answer.take()));
    timer.start(milliseconds);
    let _: Option<()> = reply.await;
}

/// None if the task was not done in time. It is dropped then; what it had running elsewhere goes on.
pub async fn within<T>(milliseconds: u32, task: impl Future<Output = T>) -> Option<T> {
    let (mut task, mut end) = (pin!(task), pin!(sleep(milliseconds)));
    poll_fn(|context| match task.as_mut().poll(context) {
        Poll::Ready(value) => Poll::Ready(Some(value)),
        Poll::Pending => end.as_mut().poll(context).map(|_| None),
    })
    .await
}

/// Waits for a task here and now, while messages go on. Only for the end of a session, when returning means the end.
pub fn finish(milliseconds: u32, task: impl Future<Output = ()> + 'static) {
    let done = Rc::new(Cell::new(false));
    let mark = done.clone();
    spawn(async move {
        within(milliseconds, task).await;
        mark.set(true);
        Ok(())
    });
    while !done.get() {
        if !next_message() {
            return quit(); // it was meant for the outer loop
        }
    }
}

// ---- timers

struct Alarm {
    run: Rc<dyn Fn()>,
    set: bool,
}

/// Rings once after it was started; starting it again begins anew. Stops when dropped.
pub struct Timer(usize);

impl Timer {
    pub fn new(run: impl Fn() + 'static) -> Self {
        let id = number() as usize;
        TIMERS.with_borrow_mut(|t| t.insert(id, Alarm { run: Rc::new(run), set: false }));
        Self(id)
    }

    pub fn start(&self, milliseconds: u32) {
        TIMERS.with_borrow_mut(|t| _ = t.get_mut(&self.0).map(|a| a.set = true));
        unsafe { SetTimer(Some(HWND(remote().window as _)), self.0, milliseconds, None) };
    }

    pub fn stop(&self) {
        TIMERS.with_borrow_mut(|t| _ = t.get_mut(&self.0).map(|a| a.set = false));
        kill_timer(self.0);
    }

    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        TIMERS.with_borrow(|t| t.get(&self.0).is_some_and(|a| a.set))
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let alarm = TIMERS.with_borrow_mut(|t| t.remove(&self.0));
        drop(alarm); // outside the borrow: it may own another timer
        kill_timer(self.0);
    }
}

fn kill_timer(id: usize) {
    REMOTE.with(|r| _ = r.get().map(|r| unsafe { KillTimer(Some(HWND(r.window as _)), id) }));
}

fn ring(id: usize) {
    kill_timer(id);
    let run = TIMERS.with_borrow_mut(|t| t.get_mut(&id).and_then(|a| std::mem::take(&mut a.set).then(|| a.run.clone())));
    if let Some(run) = run {
        run();
    }
}

// ---- the frame clock

#[derive(Default)]
struct Clock {
    animations: Vec<Animation>,
    /// Tells the thread that a frame is done, and whether there will be another.
    done: Option<mpsc::Sender<bool>>,
}

struct Animation {
    tick: Box<dyn FnMut(f32) -> bool>,
    last: Option<Instant>,
}

/// Calls `tick` once for every frame of the screen until it returns false. It gets the seconds since the last frame:
/// 0 at first, at most 1/30, so a late frame slows a motion down for a moment instead of making it jump (SPEC 15.5).
///
/// A thread waits for the frames. It exists only while something moves, and does not ask for the next frame before
/// the last one is painted, so input always has its turn and failures cannot pile up.
pub fn every_frame(tick: impl FnMut(f32) -> bool + 'static) {
    let start = CLOCK.with_borrow_mut(|clock| {
        clock.animations.push(Animation { tick: Box::new(tick), last: None });
        clock.done.is_none().then(|| {
            let (tell, done) = mpsc::channel();
            clock.done = Some(tell);
            done
        })
    });
    let Some(done) = start else { return };
    let remote = remote();
    std::thread::spawn(move || {
        let mut last = Instant::now();
        loop {
            // It fails or returns at once while nothing is shown: behind the administrator prompt, with the screen off.
            if unsafe { DwmFlush() }.is_err() || last.elapsed() < Duration::from_millis(2) {
                std::thread::sleep(Duration::from_millis(8));
            }
            last = Instant::now();
            remote.post(frame);
            if !done.recv().unwrap_or(false) {
                return;
            }
        }
    });
}

fn frame() {
    let mut animations = CLOCK.with_borrow_mut(|c| std::mem::take(&mut c.animations));
    let now = Instant::now();
    animations.retain_mut(|a| {
        let passed = a.last.map_or(0.0, |last| (now - last).as_secs_f32().min(1.0 / 30.0));
        a.last = Some(now);
        (a.tick)(passed)
    });
    CLOCK.with_borrow_mut(|clock| {
        animations.append(&mut clock.animations); // begun during this frame
        clock.animations = animations;
        let more = !clock.animations.is_empty();
        if let Some(done) = &clock.done {
            _ = done.send(more);
        }
        if !more {
            clock.done = None;
        }
    });
}

/// A value drawn to a target by a spring (SPEC 16.4). It keeps its speed when the target changes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Spring {
    pub at: f32,
    pub speed: f32,
}

impl Spring {
    /// `frequency` in radians a second; `damping` 1 comes to rest without swinging over.
    pub fn step(&mut self, target: f32, frequency: f32, damping: f32, seconds: f32) {
        for _ in 0..8 {
            self.speed += (frequency * frequency * (target - self.at) - 2.0 * damping * frequency * self.speed) * seconds / 8.0;
            self.at += self.speed * seconds / 8.0;
        }
    }
}

/// Whether Windows itself animates its windows; if not, nothing of ours moves either.
pub fn animations_are_on() -> bool {
    let mut on = BOOL(1);
    unsafe { _ = SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut _ as _), Default::default()) };
    on.as_bool()
}

/// Pixels per 1/96 inch, the same for every monitor (SPEC 1).
pub fn scale() -> f32 {
    unsafe { GetDpiForSystem() as f32 / 96.0 }
}

// ---- windows

pub struct Message {
    pub window: HWND,
    pub kind: u32,
    pub w: WPARAM,
    pub l: LPARAM,
}

impl Message {
    /// The point a mouse message carries: in the window, or on the screen for WM_MOUSEWHEEL, WM_CONTEXTMENU and WM_NC....
    pub fn point(&self) -> POINT {
        POINT { x: self.l.0 as i16 as i32, y: (self.l.0 >> 16) as i16 as i32 }
    }
}

/// What a window does. It takes `&self`, as one message can arrive while another is being handled.
pub trait Handler {
    /// None leaves the message to Windows. WM_PAINT never comes here.
    ///
    /// WM_NCDESTROY is the last one, and it can come uninvited: widgets belong to a window of Explorer. As a rule they outlive it
    /// and are closed by us (SPEC 8.9), but nothing may depend on that.
    fn message(&self, message: &Message) -> Option<isize>;

    /// Only for ordinary windows. Layered ones show their picture with [`crate::gfx::Dib::show`] and paint nothing here.
    /// Whatever happens in here, the area counts as painted afterwards: failing must not call for another try (SPEC 18.1).
    fn paint(&self, _dc: HDC, _area: RECT) {}

    /// For screen readers. WM_GETOBJECT is answered from it.
    fn accessible(&self) -> Option<&dyn Accessible> {
        None
    }
}

/// The handler of a window of this thread.
pub(crate) fn handler(window: isize) -> Option<Rc<dyn Handler>> {
    WINDOWS.try_with(|windows| windows.borrow().get(&window).cloned()).ok().flatten()
}

/// How a window begins. It is never shown by [`window`].
#[derive(Default)]
pub struct Look<'a> {
    pub title: &'a str,
    pub style: WINDOW_STYLE,
    pub extended: WINDOW_EX_STYLE,
    pub owner: Option<HWND>,
    /// In screen pixels.
    pub area: RECT,
}

/// Makes a window. It owns its handler, and lets go of it when it is destroyed, by us or by others.
/// So keep a `Weak`, or an `Rc` that you drop on WM_NCDESTROY, and close a window with `DestroyWindow`.
/// `make` gets the window before its first message is handled.
pub fn window<H: Handler + 'static>(look: &Look, make: impl FnOnce(HWND) -> Result<H>) -> Result<Rc<H>> {
    let RECT { left, top, right, bottom } = look.area;
    let window = unsafe { CreateWindowExW(look.extended, class()?, &HSTRING::from(look.title), look.style, left, top, right - left, bottom - top, look.owner, None, None, None)? };
    match make(window) {
        Ok(handler) => {
            let handler = Rc::new(handler);
            WINDOWS.with_borrow_mut(|w| w.insert(window.0 as isize, handler.clone()));
            // Destroyed while `make` let messages through: its WM_NCDESTROY is past, and nobody else would let go of the handler.
            if !unsafe { IsWindow(Some(window)) }.as_bool() {
                let gone = WINDOWS.with_borrow_mut(|w| w.remove(&(window.0 as isize)));
                drop(gone); // outside the borrow
                return Err(ERROR_INVALID_WINDOW_HANDLE.into());
            }
            Ok(handler)
        }
        Err(error) => {
            unsafe { _ = DestroyWindow(window) };
            Err(error)
        }
    }
}

/// The one window class, with the icon of the program.
fn class() -> Result<PCWSTR> {
    static CLASS: OnceLock<std::result::Result<(), Error>> = OnceLock::new();
    const NAME: PCWSTR = w!("WindIos");
    let made = CLASS.get_or_init(|| unsafe {
        let program = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(procedure),
            hInstance: program,
            hIcon: LoadIconW(Some(program), PCWSTR(1 as _)).unwrap_or_default(), // there is none in the tests
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: NAME,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 { Err(Error::from_thread()) } else { Ok(()) }
    });
    made.clone().map(|_| NAME)
}

unsafe extern "system" fn procedure(window: HWND, kind: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Messages still come while the thread ends and its tables are gone.
    if REMOTE.try_with(|r| r.get().is_some_and(|r| r.window == window.0 as isize)).unwrap_or(false) {
        match kind {
            WM_JOBS => {
                // Only as many as there are now, or a task that wakes itself would shut out everything else.
                let jobs = remote().jobs;
                let count = jobs.lock().unwrap().len();
                for _ in 0..count {
                    let job = jobs.lock().unwrap().pop_front();
                    job.map(|job| job());
                }
                return LRESULT(0);
            }
            WM_TIMER => {
                ring(w.0);
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // Not borrowed during the call: a handler may make or destroy windows.
    if let Some(handler) = handler(window.0 as isize) {
        if kind == WM_PAINT {
            let mut paint = PAINTSTRUCT::default();
            unsafe {
                let dc = BeginPaint(window, &mut paint);
                handler.paint(dc, paint.rcPaint);
                _ = EndPaint(window, &paint);
            }
            return LRESULT(0);
        }
        let answer = match kind {
            WM_GETOBJECT if handler.accessible().is_some() => access::answer(window, w, l),
            _ => handler.message(&Message { window, kind, w, l }),
        };
        if kind == WM_NCDESTROY {
            let gone = WINDOWS.with_borrow_mut(|windows| windows.remove(&(window.0 as isize)));
            drop(gone); // outside the borrow
        }
        if let Some(answer) = answer {
            return LRESULT(answer);
        }
    }
    unsafe { DefWindowProcW(window, kind, w, l) }
}

// ---- telling the user

/// Shows an error, title `Wind-Ios`. While one is shown others are dropped: whatever fails again has nothing new to say (SPEC 2).
pub fn report(error: &Error) {
    thread_local!(static BUSY: Cell<bool> = const { Cell::new(false) });
    if !BUSY.replace(true) {
        tell(&error.message(), "Wind-Ios", MB_OK | MB_ICONERROR);
        BUSY.set(false);
    }
}

/// A message box; true for OK. Messages go on meanwhile. The tests only print it.
pub fn tell(text: &str, title: &str, kind: MESSAGEBOX_STYLE) -> bool {
    if cfg!(test) {
        eprintln!("{title}: {text}");
        return true;
    }
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title), kind | MB_SETFOREGROUND) == IDOK }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Runs a task to its end on a UI thread of its own.
    pub fn run(task: impl Future<Output = Result<()>> + 'static) {
        let ui = Ui::start().unwrap();
        let ended = Rc::new(Cell::new(false));
        let mark = ended.clone();
        spawn(async move {
            task.await.unwrap();
            mark.set(true);
            quit();
            Ok(())
        });
        ui.run();
        assert!(ended.get());
    }

    #[test]
    fn tasks_wait_without_blocking() {
        run(async {
            let order = Rc::new(RefCell::new(vec![]));
            let (first, second) = (order.clone(), order.clone());
            spawn(async move { sleep(60).await; first.borrow_mut().push("slept"); Ok(()) });
            spawn(async move { second.borrow_mut().push(work(|| { std::thread::sleep(Duration::from_millis(10)); "worked" }).await); Ok(()) });
            order.borrow_mut().push("begun");
            sleep(150).await;
            assert_eq!(*order.borrow(), ["begun", "worked", "slept"]);
            assert_eq!(within(20, work(|| std::thread::sleep(Duration::from_millis(200)))).await, None);
            assert_eq!(within(5000, work(|| 7)).await, Some(7));
            // One after the other they share threads; at the same time each has its own.
            let mut threads = std::collections::HashSet::new();
            for _ in 0..20 {
                threads.insert(work(|| std::thread::current().id()).await);
            }
            assert!(threads.len() <= MOST_IDLE, "{} threads", threads.len());
            let (one, two) = (work(|| (std::thread::sleep(Duration::from_millis(30)), std::thread::current().id()).1), work(|| (std::thread::sleep(Duration::from_millis(30)), std::thread::current().id()).1));
            assert_ne!(one.await, two.await);
            let (answer, reply) = channel::<i32>();
            drop(answer);
            assert_eq!(reply.await, None);
            Ok(())
        });
    }

    /// Like a menu that a task opens: its messages are handled inside the task.
    #[test]
    fn a_task_woken_while_it_runs_is_not_forgotten() {
        run(async {
            let mut worker = Box::pin(work(|| ()));
            poll_fn(|context| {
                _ = worker.as_mut().poll(context).is_ready();
                Poll::Ready(())
            })
            .await;
            finish(100, sleep(50)); // the worker is done and has rung meanwhile
            sleep(10).await;
            Ok(())
        });
    }

    #[test]
    fn a_timer_rings_once_and_begins_anew() {
        run(async {
            let rung = Rc::new(Cell::new(0));
            let count = rung.clone();
            let timer = Timer::new(move || count.set(count.get() + 1));
            timer.start(60);
            sleep(30).await;
            timer.start(60);
            sleep(45).await;
            assert_eq!((rung.get(), timer.is_running()), (0, true));
            sleep(150).await;
            assert_eq!((rung.get(), timer.is_running()), (1, false));
            timer.start(20);
            timer.stop();
            sleep(60).await;
            assert_eq!(rung.get(), 1);
            Ok(())
        });
    }

    #[test]
    fn the_frame_clock_stops_when_nothing_moves() {
        run(async {
            let steps = Rc::new(RefCell::new(vec![]));
            let note = steps.clone();
            every_frame(move |seconds| {
                note.borrow_mut().push(seconds);
                note.borrow().len() < 5
            });
            for _ in 0..100 {
                sleep(20).await;
                if CLOCK.with_borrow(|c| c.done.is_none()) {
                    break;
                }
            }
            let steps = steps.borrow();
            assert!(steps.len() == 5 && steps[0] == 0.0 && steps[1..].iter().all(|s| *s > 0.0 && *s < 0.034), "{steps:?}");
            assert!(CLOCK.with_borrow(|c| c.animations.is_empty() && c.done.is_none()));
            Ok(())
        });
    }

    #[test]
    fn a_window_lets_go_of_its_handler_however_it_ends() {
        struct Test(Rc<Cell<u32>>);
        impl Handler for Test {
            fn message(&self, message: &Message) -> Option<isize> {
                if message.kind == WM_USER {
                    unsafe { DestroyWindow(message.window).unwrap() }; // from within
                }
                self.0.set(message.kind);
                None
            }
        }
        run(async {
            let last = Rc::new(Cell::new(0));
            let mut made = HWND::default();
            let handler = window(&Look { style: WS_POPUP, ..Default::default() }, |window| {
                made = window;
                Ok(Test(last.clone()))
            })?;
            let weak = Rc::downgrade(&handler);
            drop(handler);
            assert!(weak.upgrade().is_some());
            unsafe { SendMessageW(made, WM_USER, None, None) };
            assert!(weak.upgrade().is_none() && !unsafe { IsWindow(Some(made)) }.as_bool());
            assert_eq!(last.get(), WM_USER);
            assert!(window(&Look::default(), |_| -> Result<Test> { Err(E_FAIL.into()) }).is_err());

            let count = Rc::new(Cell::new(0));
            let gone = window(&Look { style: WS_POPUP, ..Default::default() }, |window| {
                unsafe { DestroyWindow(window)? }; // by somebody else, while it is being made
                Ok(Test(count.clone()))
            });
            assert!(gone.is_err() && Rc::strong_count(&count) == 1);
            Ok(())
        });
    }

    #[test]
    fn a_spring_comes_to_rest() {
        let mut spring = Spring::default();
        let mut most = 0f32;
        for _ in 0..180 {
            spring.step(1.0, std::f32::consts::TAU / 0.42, 0.78, 1.0 / 60.0);
            most = most.max(spring.at);
        }
        assert!((spring.at - 1.0).abs() < 0.0005 && spring.speed.abs() < 0.01 && most > 1.005 && most < 1.05, "{spring:?} {most}");
    }
}
