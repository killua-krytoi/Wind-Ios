//! Takes single icons off the screen while ours fly over their places: parts are cut out of the window of Explorer's list (SPEC 27).
//! What is behind them goes on moving, as it is a wallpaper and not a picture of one. Any thread.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmFlush, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, HRGN, RGN_DIFF, RGN_OR, SetWindowRgn, UpdateWindow};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, WM_NULL, WM_SETREDRAW};

use crate::{desktop, shell};

#[derive(Default)]
pub struct Veil {
    wanted: Mutex<Wanted>,
    next: AtomicU64,
    /// Chosen icons are not to be tinted blue (SPEC 8.6). What comes back is drawn anew, so that is seen to right before.
    untinted: AtomicBool,
    /// Counts the changes, always with `wanted` locked, and which of them the desktop shows by now.
    changes: AtomicU64,
    told: AtomicU64,
    /// Held while Explorer is told, so that the last one tells what counts last.
    telling: Mutex<()>,
    /// To the thread that tells Explorer when nobody may wait for that.
    soon: Mutex<Option<mpsc::Sender<()>>>,
}

/// Under one lock: whoever tells Explorer in between must not find one half of a change.
#[derive(Default)]
struct Wanted {
    parts: Vec<(u64, Part)>,
    /// Windows of ours that come or go in the same frame of the screen as the icons they stand for, and whether they are to be seen then.
    windows: Vec<(isize, bool)>,
}

/// In pixels of the screen.
#[derive(Clone, Debug, PartialEq)]
enum Part {
    Hidden(Vec<RECT>),
    /// Nothing but these is to be seen: what is new appears anywhere before it is put in its place.
    Only(Vec<RECT>),
    /// These all the same.
    Peek(Vec<RECT>),
}

/// Comes back on the screen when this is dropped, however that happens.
pub struct Hidden {
    veil: Arc<Veil>,
    id: u64,
}

impl Drop for Hidden {
    fn drop(&mut self) {
        self.veil.give_back(std::iter::once(self.id), []);
    }
}

impl Veil {
    /// Nothing happens before [`Veil::tell`] or [`Veil::tell_soon`].
    pub fn hide(self: &Arc<Self>, areas: Vec<RECT>) -> Hidden {
        self.add(Part::Hidden(areas))
    }

    pub fn only(self: &Arc<Self>, areas: Vec<RECT>) -> Hidden {
        self.add(Part::Only(areas))
    }

    /// Lets Explorer draw something that is hidden, so that it loads what it needs for that. For areas nobody notices.
    pub fn peek(self: &Arc<Self>, areas: Vec<RECT>) -> Hidden {
        self.add(Part::Peek(areas))
    }

    pub fn set_untinted(&self, on: bool) {
        self.untinted.store(on, Ordering::Relaxed);
    }

    pub fn is_untinted(&self) -> bool {
        self.untinted.load(Ordering::Relaxed)
    }

    /// For [`Veil::is_told`]: everything up to now.
    pub fn now(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    /// Whether the desktop has been drawn as it was to be at that moment, or later.
    pub fn is_told(&self, then: u64) -> bool {
        self.told.load(Ordering::SeqCst) >= then
    }

    /// Shows windows that are cloaked together with the next change. If both an icon and its picture were to be seen for a moment, glass on
    /// glass would be a flash; if neither, a gap.
    pub fn together(&self, windows: impl IntoIterator<Item = HWND>) {
        let mut wanted = self.wanted.lock().unwrap();
        wanted.windows.extend(windows.into_iter().map(|window| (window.0 as isize, true)));
        self.changes.fetch_add(1, Ordering::SeqCst);
    }

    /// Hides what is there and shows a window that stands for it, soon and in one frame.
    pub fn stand_in(self: &Arc<Self>, area: RECT, window: HWND) -> Hidden {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut wanted = self.wanted.lock().unwrap();
        wanted.parts.push((id, Part::Hidden(vec![area])));
        wanted.windows.push((window.0 as isize, true));
        self.changes.fetch_add(1, Ordering::SeqCst);
        drop(wanted);
        self.tell_soon();
        Hidden { veil: self.clone(), id }
    }

    /// The other way round.
    pub fn hand_over(self: &Arc<Self>, hidden: Vec<Hidden>, windows: impl IntoIterator<Item = HWND>) {
        self.give_back(hidden.iter().map(|hidden| hidden.id), windows);
    }

    /// Nothing if all of that has been given back.
    fn give_back(self: &Arc<Self>, ids: impl Iterator<Item = u64>, windows: impl IntoIterator<Item = HWND>) {
        let ids: Vec<_> = ids.collect();
        let mut wanted = self.wanted.lock().unwrap();
        let before = (wanted.parts.len(), wanted.windows.len());
        wanted.parts.retain(|part| !ids.contains(&part.0));
        wanted.windows.extend(windows.into_iter().map(|window| (window.0 as isize, false)));
        if before != (wanted.parts.len(), wanted.windows.len()) {
            self.changes.fetch_add(1, Ordering::SeqCst);
            drop(wanted);
            self.tell_soon();
        }
    }

    fn add(self: &Arc<Self>, part: Part) -> Hidden {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut wanted = self.wanted.lock().unwrap();
        wanted.parts.push((id, part));
        self.changes.fetch_add(1, Ordering::SeqCst);
        drop(wanted);
        Hidden { veil: self.clone(), id }
    }

    /// Cuts the list as it should be now, or makes it whole. Waits for Explorer, half a millisecond as a rule: not on the UI thread.
    pub fn tell(&self) {
        let _telling = self.telling.lock().unwrap();
        let list = if cfg!(test) { None } else { shell::list_window().ok() };
        // It may be busy with files, and what follows must not take longer than a frame.
        let answers = list.is_some_and(|list| shell::tell(list, WM_NULL, 0, 0).is_ok());
        let (now, windows, parts) = {
            let mut wanted = self.wanted.lock().unwrap();
            (self.now(), std::mem::take(&mut wanted.windows), wanted.parts.iter().map(|part| part.1.clone()).collect::<Vec<_>>())
        };
        if let Some(list) = list {
            if !windows.is_empty() {
                unsafe { _ = DwmFlush() }; // right after a frame, so that all of it comes with the next one
            }
            _ = cut(list, &parts, self.is_untinted());
        }
        // Ours come at once, as there is a hole by now, but go only when the icons are painted. Until then there is nothing: Explorer
        // answers first and paints when it has nothing else to do, 1 to 20 ms later.
        let (come, go): (Vec<_>, Vec<_>) = windows.into_iter().partition(|window| window.1);
        come.iter().for_each(|window| cloak(HWND(window.0 as _), false)); // one that is gone does not matter
        if let Some(list) = list.filter(|_| answers && !go.is_empty()) {
            unsafe { _ = UpdateWindow(list) }; // waits for the painting, also in another process
        }
        go.iter().for_each(|window| cloak(HWND(window.0 as _), true));
        self.told.fetch_max(now, Ordering::SeqCst); // also if there is no desktop: nobody has to wait for it
    }

    pub fn tell_soon(self: &Arc<Self>) {
        let mut soon = self.soon.lock().unwrap();
        if soon.as_ref().is_none_or(|soon| soon.send(()).is_err()) {
            let (send, asked) = mpsc::channel();
            _ = send.send(());
            *soon = Some(send);
            let veil = Arc::downgrade(self);
            std::thread::spawn(move || {
                while asked.recv().is_ok() {
                    while asked.try_recv().is_ok() {}
                    let Some(veil) = veil.upgrade() else { return };
                    // The last time may have seen to this one, too. Telling draws all icons, and right after a hand-over that shows.
                    if !veil.is_told(veil.now()) {
                        veil.tell();
                    }
                }
            });
        }
    }

    /// For the beginning and the end of the program: whatever it was at, all icons are to be seen again.
    pub fn lift(&self) {
        self.wanted.lock().unwrap().parts.clear();
        self.tell();
    }

    /// Whether nothing is to be hidden any more. The desktop may not know yet, see [`Veil::is_told`].
    pub fn is_whole(&self) -> bool {
        self.wanted.lock().unwrap().parts.is_empty()
    }
}

/// A cloaked window is there, but not on the screen. From any thread.
pub fn cloak(window: HWND, on: bool) {
    let on = windows::core::BOOL::from(on);
    unsafe { _ = DwmSetWindowAttribute(window, DWMWA_CLOAK, &on as *const _ as _, size_of_val(&on) as u32) };
}

/// The areas of a list of this size that stay, given as what is added and what is taken away, in this order.
fn steps(parts: &[Part], list: RECT) -> Vec<(bool, RECT)> {
    let inside = |r: &RECT| RECT { left: r.left - list.left, top: r.top - list.top, right: r.right - list.left, bottom: r.bottom - list.top };
    let only: Vec<_> = parts.iter().filter_map(|part| if let Part::Only(areas) = part { Some(areas) } else { None }).collect();
    let mut steps = match only[..] {
        [] => vec![(true, RECT { left: 0, top: 0, right: list.right - list.left, bottom: list.bottom - list.top })],
        _ => only.into_iter().flatten().map(|r| (true, inside(r))).collect(),
    };
    for part in parts {
        if let Part::Hidden(areas) = part {
            steps.extend(areas.iter().map(|r| (false, inside(r))));
        }
    }
    for part in parts {
        if let Part::Peek(areas) = part {
            steps.extend(areas.iter().map(|r| (true, inside(r))));
        }
    }
    steps
}

fn cut(list: HWND, parts: &[Part], untinted: bool) -> windows::core::Result<()> {
    // What comes back is drawn only after a quarter of a second, whatever is done to the region or invalidated. Only switching
    // the drawing of the list off and on brings it at once.
    shell::tell(list, WM_SETREDRAW, 0, 0)?;
    let done = cut_list(list, parts);
    if untinted {
        _ = desktop::hide_tint(list);
    }
    shell::tell(list, WM_SETREDRAW, 1, 0)?;
    done
}

fn cut_list(list: HWND, parts: &[Part]) -> windows::core::Result<()> {
    unsafe {
        if parts.is_empty() {
            SetWindowRgn(list, None, true);
            return Ok(());
        }
        let mut edges = RECT::default();
        GetWindowRect(list, &mut edges)?;
        let region = CreateRectRgn(0, 0, 0, 0);
        for (is_added, r) in steps(parts, edges) {
            let one = CreateRectRgn(r.left, r.top, r.right, r.bottom);
            CombineRgn(Some(region), Some(region), Some(one), if is_added { RGN_OR } else { RGN_DIFF });
            _ = DeleteObject(one.into());
        }
        // From now on it belongs to Windows, unless that has failed.
        if SetWindowRgn(list, Some(region), true) == 0 {
            _ = DeleteObject(HRGN(region.0).into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32) -> RECT {
        RECT { left, top, right: left + 10, bottom: top + 10 }
    }

    #[test]
    fn whatever_was_hidden_comes_back() {
        let veil = Arc::new(Veil::default());
        let one = veil.hide(vec![rect(0, 0)]);
        let two = veil.only(vec![rect(20, 0)]);
        assert!(!veil.is_told(veil.now()));
        veil.tell();
        assert!(veil.is_told(veil.now()));
        drop(one);
        assert!(!veil.is_whole());
        drop(two);
        assert!(veil.is_whole());
    }

    #[test]
    fn an_icon_and_its_window_change_places_at_once() {
        let veil = Arc::new(Veil::default());
        let now = |veil: &Veil| {
            let wanted = veil.wanted.lock().unwrap();
            (wanted.parts.len(), wanted.windows.clone())
        };
        let quiet = veil.telling.lock().unwrap(); // nobody takes them away meanwhile
        let hidden = veil.stand_in(rect(0, 0), HWND(5 as _));
        assert_eq!(now(&veil), (1, vec![(5, true)]));
        veil.hand_over(vec![hidden], [HWND(5 as _)]); // dropping it afterwards is no other change
        assert_eq!((now(&veil), veil.now()), ((0, vec![(5, true), (5, false)]), 2));
        drop(quiet);
        veil.tell();
        assert!(veil.is_told(2) && now(&veil) == (0, vec![]));
    }

    #[test]
    fn hiding_counts_more_than_showing() {
        let list = RECT { left: -100, top: 0, right: 100, bottom: 50 };
        let whole = RECT { left: 0, top: 0, right: 200, bottom: 50 };
        assert_eq!(steps(&[Part::Hidden(vec![rect(0, 5)])], list), [(true, whole), (false, rect(100, 5))]);
        let parts = [Part::Hidden(vec![rect(0, 0)]), Part::Only(vec![rect(0, 0), rect(20, 0)])];
        assert_eq!(steps(&parts, list), [(true, rect(100, 0)), (true, rect(120, 0)), (false, rect(100, 0))]);
        let parts = [Part::Peek(vec![rect(3, 0)]), Part::Hidden(vec![rect(0, 0)])];
        assert_eq!(steps(&parts, list), [(true, whole), (false, rect(100, 0)), (true, rect(103, 0))]);
    }

    /// Hides one icon for moments and looks how soon it is there again. Prints no names.
    #[test]
    #[ignore = "hides an icon of the desktop for a moment"]
    fn how_soon_an_icon_is_back() {
        use crate::shell::{Com, Desktop, desktop_window};
        use std::time::{Duration, Instant};
        use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
        let _com = Com::start().unwrap();
        let desktop = Desktop::open().unwrap();
        let layout = desktop.layout().unwrap();
        let mut near: Vec<_> = layout.items.iter().collect();
        near.sort_by_key(|item| item.at.x + item.at.y);
        let areas = [0, 1].map(|n| desktop.picture(&near[n].id).unwrap()); // the one that is hidden, and a neighbour
        let (width, height) = (areas.iter().map(|a| a.right).max().unwrap() as usize, areas.iter().map(|a| a.bottom).max().unwrap() as usize);
        let mut dib = crate::gfx::Dib::new(width, height).unwrap();
        // How bright each is on the screen; behind them is nothing but the wallpaper in both cases.
        let mut seen = || {
            unsafe { PrintWindow(desktop_window().unwrap(), dib.dc, PRINT_WINDOW_FLAGS(2)).ok().unwrap() };
            let pixels = dib.pixels();
            areas.map(|area| {
                let rows = (area.top.max(0)..area.bottom).flat_map(|y| (area.left..area.right).map(move |x| (y as usize * width + x as usize) * 4));
                rows.map(|i| pixels[i] as u32 + pixels[i + 1] as u32 + pixels[i + 2] as u32).sum::<u32>() / (72 * 72)
            })
        };
        let whole = seen();
        println!("whole: {whole:?}");
        for round in 0..4 {
            cut(shell::list_window().unwrap(), &[Part::Hidden(vec![areas[0]])], false).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            let hidden = seen();
            let begun = Instant::now();
            cut(shell::list_window().unwrap(), &[], false).unwrap();
            print!("{round}: hidden {hidden:?}, told after {:?};", begun.elapsed());
            let (mut last, mut least) = ([0; 2], u32::MAX);
            while begun.elapsed() < Duration::from_millis(400) {
                let now = seen();
                least = least.min(now[1]);
                if now.iter().zip(last).any(|(a, b)| a.abs_diff(b) > 8) {
                    print!(" {now:?} at {:.1} ms,", begun.elapsed().as_secs_f32() * 1000.0);
                    last = now;
                }
            }
            println!(" neighbour at least {least}");
        }
    }

    /// Hands an icon over from a window of ours to the desktop and looks at every frame of the screen meanwhile. Prints no names.
    #[test]
    #[ignore = "hides an icon of the desktop for a moment"]
    fn nothing_blinks_when_an_icon_is_handed_over() {
        use crate::gfx::Dib;
        use crate::shell::{Com, Desktop, desktop_window, drawn_icons};
        use std::time::Duration;
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::*;
        let _com = Com::start().unwrap();
        let desktop = Desktop::open().unwrap();
        let root = desktop_window().unwrap();
        let lies_open = |a: &RECT| [(a.left, a.top), (a.right, a.bottom), ((a.left + a.right) / 2, (a.top + a.bottom) / 2)].iter().all(|p| unsafe { GetAncestor(WindowFromPoint(POINT { x: p.0, y: p.1.max(1) }), GA_ROOT) } == root);
        let areas: Vec<_> = desktop.layout().unwrap().items.iter().map(|item| desktop.picture(&item.id).unwrap()).filter(|a| a.top >= 0).collect();
        let seconds = std::env::var("WIND_IOS_WAIT").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        let until = std::time::Instant::now() + Duration::from_secs(seconds);
        let open = loop {
            let open = areas.iter().copied().find(lies_open);
            if open.is_some() || std::time::Instant::now() > until {
                break open;
            }
            std::thread::sleep(Duration::from_millis(300));
        };
        let Some(area) = open else {
            println!("NOT SEEN: windows lie over all icons");
            return;
        };
        let picture = drawn_icons(&[area]).unwrap().remove(0);
        let mut dib = Dib::new(picture.width, picture.height).unwrap();
        dib.pixels().copy_from_slice(&picture.pixels);
        let mut screen = Dib::new(picture.width, picture.height).unwrap();
        let mut seen = || {
            screen.capture(area.left, area.top, 72, 72).unwrap();
            screen.pixels().chunks_exact(4).map(|p| p[0] as u32 + p[1] as u32 + p[2] as u32).sum::<u32>() as f32 / (72.0 * 72.0)
        };
        let list = shell::list_window().unwrap();
        for way in 0..5 {
            for _ in 0..2 {
                let extended = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
                let window = unsafe { CreateWindowExW(extended, windows::core::w!("Static"), None, WS_POPUP, area.left, area.top, 72, 72, None, None, None, None).unwrap() };
                let before = seen();
                dib.show(window, area.left, area.top, 1.0).unwrap();
                unsafe { _ = ShowWindow(window, SW_SHOWNOACTIVATE) };
                std::thread::sleep(Duration::from_millis(30));
                cut(shell::list_window().unwrap(), &[Part::Hidden(vec![area])], false).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                let ours = seen();
                let cloak = |on: i32| super::cloak(window, on == 1);
                unsafe { DwmFlush().unwrap() };
                let mut frames = vec![];
                match way {
                    0 => { cut(shell::list_window().unwrap(), &[], false).unwrap(); for _ in 0..3 { unsafe { DwmFlush().unwrap() }; frames.push(seen()); } cloak(1); }
                    1 => { cut(shell::list_window().unwrap(), &[], false).unwrap(); cloak(1); }
                    2 => { cut(shell::list_window().unwrap(), &[], false).unwrap(); unsafe { _ = UpdateWindow(list) }; cloak(1); }
                    3 => { cut(shell::list_window().unwrap(), &[], false).unwrap(); unsafe { _ = UpdateWindow(list) }; _ = shell::tell(list, WM_NULL, 0, 0); std::thread::sleep(Duration::from_millis(1)); cloak(1); }
                    _ => { cut(shell::list_window().unwrap(), &[], false).unwrap(); unsafe { DwmFlush().unwrap() }; frames.push(seen()); cloak(1); }
                }
                for _ in 0..12 {
                    unsafe { DwmFlush().unwrap() };
                    frames.push(seen());
                }
                let frames: Vec<_> = frames.iter().map(|f| format!("{f:.0}")).collect();
                println!("way {way}: before {before:.0}, ours {ours:.0}, then {}", frames.join(" "));
                unsafe { DestroyWindow(window).unwrap() };
                std::thread::sleep(Duration::from_millis(150));
            }
        }
    }
}
