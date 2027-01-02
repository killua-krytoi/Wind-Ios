//! What a panel does with files and with the desktop: opening, dragging out, taking drops, deleting (SPEC 8.13, 15.7),
//! the tooltip, and everything that reaches the screen of the user, for which the tests have something made up.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, LPARAM, POINT, POINTL, RECT, WIN32_ERROR, WPARAM};
use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
use windows::Win32::System::Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, Ref, Result, implement, w};

use crate::shell::wide;
use crate::store::same;

/// The folder's own drop target, which moves, asks and undoes as Explorer does (SPEC 8.13). UI thread: it has to be made and registered
/// where the window lives. `RevokeDragDrop` on WM_DESTROY; on WM_NCDESTROY it is too late, and OLE would keep the target for good.
pub fn drop_target(folder: &Path) -> Result<IDropTarget> {
    unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&wide(folder), None)?.BindToHandler(None, &BHID_SFUIObject) }
}

/// What something held does with a widget.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Guests {
    /// So many things that are not in its folder yet are held over it, at this point of the screen.
    Over(usize, POINT),
    /// They have moved on.
    At(POINT),
    Gone,
    /// Let go here. The files may still be on their way.
    Dropped,
}

/// Leaves everything to the target of the folder, and tells of it. Not agile: COM brings every call to the UI thread.
#[implement(IDropTarget, Agile = false)]
struct Told {
    target: IDropTarget,
    folder: PathBuf,
    tell: Box<dyn Fn(Guests)>,
}

// SAFETY: it is made on the UI thread, called there, and let go there by RevokeDragDrop.
unsafe impl Send for Told {}
unsafe impl Sync for Told {}

/// [`drop_target`] for a widget.
pub fn told_target(folder: &Path, tell: impl Fn(Guests) + 'static) -> Result<IDropTarget> {
    Ok(Told { target: drop_target(folder)?, folder: folder.into(), tell: Box::new(tell) }.into())
}

/// How many files would come into the folder. None if they are in it already, or are no files.
fn guests(data: &IDataObject, folder: &Path) -> Result<usize> {
    unsafe {
        let items: IShellItemArray = SHCreateShellItemArrayFromDataObject(data)?;
        let first = items.GetItemAt(0)?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = first.to_string().unwrap_or_default();
        CoTaskMemFree(Some(first.0 as _));
        // All that is dragged at once comes from one place.
        let is_inside = Path::new(&path).parent().is_some_and(|parent| same(parent, folder));
        Ok(if is_inside { 0 } else { items.GetCount()? as usize })
    }
}

impl IDropTarget_Impl for Told_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // SAFETY: OLE gives a place for the answer.
        unsafe { self.target.DragEnter(data.as_ref(), keys, *at, effect)? };
        let is_taken = unsafe { *effect } != DROPEFFECT_NONE;
        let count = data.as_ref().filter(|_| is_taken).and_then(|data| guests(data, &self.folder).ok());
        (self.tell)(Guests::Over(count.unwrap_or(0), POINT { x: at.x, y: at.y }));
        Ok(())
    }

    fn DragOver(&self, keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        (self.tell)(Guests::At(POINT { x: at.x, y: at.y }));
        unsafe { self.target.DragOver(keys, *at, effect) }
    }

    fn DragLeave(&self) -> Result<()> {
        (self.tell)(Guests::Gone);
        unsafe { self.target.DragLeave() }
    }

    fn Drop(&self, data: Ref<IDataObject>, keys: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        (self.tell)(Guests::Dropped);
        unsafe { self.target.Drop(data.as_ref(), keys, *at, effect) }
    }
}

/// Drags an item out, the way Explorer does. Returns when it was dropped; messages go on meanwhile. UI thread.
pub fn drag_out(window: HWND, item: &Path) -> Result<()> {
    unsafe {
        let data: IDataObject = SHCreateItemFromParsingName::<_, _, IShellItem>(&wide(item), None)?.BindToHandler(None, &BHID_DataObject)?;
        SHDoDragDrop(Some(window), &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK).map(drop)
    }
}

/// Opens an item as a double click does (SPEC 15.7). Only with `ui::work`: it waits as long as an administrator prompt is open.
/// "No" at that prompt is no error.
pub fn open_item(item: &Path) -> Result<()> {
    let (file, folder) = (wide(item), wide(item.parent().unwrap_or(item)));
    let mut open = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // Errors are shown by us; this thread ends right afterwards, so nothing may be left for later.
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: PCWSTR(folder.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    match unsafe { ShellExecuteExW(&mut open) } {
        Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => Ok(()),
        done => done,
    }
}

/// Shows a folder in Explorer. Not by opening it: that would open our panel.
pub fn explore(folder: &Path) -> Result<()> {
    let windows = std::env::var_os("windir").unwrap_or(r"C:\Windows".into());
    let quoted = format!("\"{}\"", folder.display()); // always: Explorer takes a comma for the end of the name
    std::process::Command::new(Path::new(&windows).join("explorer.exe")).raw_arg(quoted).spawn()?;
    Ok(())
}

/// Into the recycle bin (SPEC 8.13). Windows may ask or show its own error, above `owner`, the window of the panel: only with `ui::work`
/// (a HWND goes to another thread as a number).
pub fn delete(owner: HWND, item: &Path) -> Result<()> {
    // The tests delete for good: the bin belongs to the user.
    remove(owner, item, if cfg!(test) { FOF_NOERRORUI } else { FOF_ALLOWUNDO | FOF_WANTNUKEWARNING })
}

fn remove(owner: HWND, item: &Path, flags: FILEOPERATION_FLAGS) -> Result<()> {
    operate(owner, FO_DELETE, &[item], None, flags | FOF_SILENT | FOF_NOCONFIRMATION)
}

/// Moves files into a folder. Windows asks for an administrator if it needs one and shows its own errors: only with `ui::work`.
/// Two of one name both stay, or if `asks` the user decides.
pub fn move_into(owner: HWND, items: &[&Path], folder: &Path, asks: bool) -> Result<()> {
    let names = if asks { FILEOPERATION_FLAGS(0) } else { FOF_RENAMEONCOLLISION | FOF_NOCONFIRMATION };
    operate(owner, FO_MOVE, items, Some(folder), names | if cfg!(test) { FOF_NOERRORUI | FOF_SILENT | FOF_NOCONFIRMATION } else { FOF_ALLOWUNDO })
}

fn operate(owner: HWND, what: u32, items: &[&Path], to: Option<&Path>, flags: FILEOPERATION_FLAGS) -> Result<()> {
    // Lists of names, each with a zero behind it, and one more at the end.
    let list = |items: &[&Path]| items.iter().flat_map(|item| [&wide(item)[..], &[0]].concat()).chain([0]).collect::<Vec<u16>>();
    let (from, to) = (list(items), list(to.as_slice()));
    let mut operation = SHFILEOPSTRUCTW {
        hwnd: owner, wFunc: what, pFrom: PCWSTR(from.as_ptr()), pTo: PCWSTR(to.as_ptr()), fFlags: flags.0 as u16, ..Default::default()
    };
    match unsafe { SHFileOperationW(&mut operation) } {
        0 => Ok(()),
        code => Err(WIN32_ERROR(code as u32).into()),
    }
}

/// The name of the icon under the mouse. It belongs to the window of the panel and goes with it.
pub struct Tip {
    tip: HWND,
    window: HWND,
}

impl Tip {
    pub fn new(window: HWND) -> Result<Self> {
        let classes = INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_BAR_CLASSES };
        let style = WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX); // a widget is never active
        let tip = unsafe {
            _ = InitCommonControlsEx(&classes);
            CreateWindowExW(WS_EX_TOPMOST, w!("tooltips_class32"), None, style, CW_USEDEFAULT, CW_USEDEFAULT, CW_USEDEFAULT, CW_USEDEFAULT, Some(window), None, None, None)?
        };
        let this = Self { tip, window };
        this.send(TTM_ADDTOOLW, RECT::default(), "");
        Ok(this)
    }

    /// `area` in the window; None hides it.
    pub fn show(&self, text: Option<(&str, RECT)>) {
        if let Some((text, area)) = text {
            self.send(TTM_NEWTOOLRECTW, area, text);
            self.send(TTM_UPDATETIPTEXTW, area, text);
        }
        unsafe {
            SendMessageW(self.tip, TTM_POP, None, None); // the next one waits its time
            SendMessageW(self.tip, TTM_ACTIVATE, Some(WPARAM(text.is_some() as usize)), None);
        }
    }

    fn send(&self, message: u32, rect: RECT, text: &str) {
        let mut text = wide(text).to_vec();
        text.push(0);
        let tool = TTTOOLINFOW {
            // Without the last field, which only the newer library knows.
            cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
            uFlags: TTF_SUBCLASS, // it watches the mouse messages of the window by itself
            hwnd: self.window,
            rect,
            lpszText: PWSTR(text.as_mut_ptr()),
            ..Default::default()
        };
        unsafe { SendMessageW(self.tip, message, None, Some(LPARAM(&tool as *const _ as isize))) };
    }
}

/// What reaches the screen and the desktop of the user. The tests show nothing, ask nobody and belong to nobody.
pub(crate) mod live {
    use std::path::PathBuf;

    use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop};
    use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{BOOL, Result};

    use crate::explorer;
    use crate::gfx::{Dib, Picture};
    use crate::shell::{self, Desktop};

    /// `active`: takes the keys, and closes when somebody else gets them. Otherwise under all other windows.
    pub fn show(window: HWND, active: bool) {
        if cfg!(test) {
            return;
        }
        unsafe {
            if active {
                _ = ShowWindow(window, SW_SHOW);
                _ = SetForegroundWindow(window);
            } else {
                _ = SetWindowPos(window, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            }
        }
    }

    pub fn is_in_front(window: HWND) -> bool {
        cfg!(test) || window == unsafe { GetForegroundWindow() }
    }

    /// Asks for WM_MOUSELEAVE, once.
    pub fn watch_leaving(window: HWND) {
        if !cfg!(test) {
            let mut track = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: window, dwHoverTime: 0 };
            unsafe { _ = TrackMouseEvent(&mut track) };
        }
    }

    /// Where the desktop has the icon of a folder, if the user is on the desktop at all.
    pub async fn icon(folder: PathBuf) -> Option<RECT> {
        if cfg!(test) || !explorer::desktop_is_in_front() {
            return None;
        }
        explorer::ask_within(300, move || Desktop::open()?.icon(&folder)).await.ok()
    }

    /// Whether any of it can be seen: not behind other windows as a whole, nor behind the lock screen or a question of Windows.
    pub fn is_seen(window: HWND, area: RECT) -> bool {
        if cfg!(test) {
            return true;
        }
        match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
            Ok(desktop) => unsafe { _ = CloseDesktop(desktop) },
            Err(_) => return false, // it is not ours to read
        }
        // A window that lets only the space between these points free has not been met yet.
        let at = |part: i32, from: i32, to: i32| from + (to - from) * part / 8;
        (0..9).any(|i| window == unsafe { WindowFromPoint(POINT { x: at(1 + 3 * (i % 3), area.left, area.right), y: at(1 + 3 * (i / 3), area.top, area.bottom) }) })
    }

    pub async fn is_ready() -> bool {
        cfg!(test) || explorer::is_ready().await
    }

    /// Owned by the desktop, a widget stays visible when "Show desktop" clears the other windows away.
    pub fn owner() -> Result<Option<HWND>> {
        if cfg!(test) { Ok(None) } else { shell::desktop_window().map(Some) }
    }

    /// The screen as it is now, before a window of ours is there.
    pub fn screen(at: POINT, width: i32, height: i32) -> Result<Picture> {
        if cfg!(test) {
            return Ok(Picture::new(width as usize, height as usize));
        }
        let mut dib = Dib::new(width as usize, height as usize)?;
        dib.capture(at.x, at.y, width, height)?;
        Ok(Picture { width: dib.width, height: dib.height, pixels: dib.pixels().to_vec() })
    }

    /// Wallpaper and icons in an area of the screen, or all of them, beginning at [`corner`].
    pub async fn desktop(area: Option<RECT>) -> Result<Picture> {
        if cfg!(test) {
            crate::ui::sleep(5).await;
            let area = area.unwrap_or(RECT { left: 0, top: 0, right: 2000, bottom: 1200 });
            return Ok(Picture::new((area.right - area.left) as usize, (area.bottom - area.top) as usize));
        }
        let area = area.map(inside);
        explorer::ask(move || shell::capture(area)).await
    }

    /// The same while something is held: until it is let go the thread for questions does nothing but watch it. Without a limit of time.
    pub async fn desktop_during_a_drag(area: RECT) -> Result<Picture> {
        if cfg!(test) {
            return desktop(Some(area)).await;
        }
        let area = inside(area);
        crate::ui::work(move || shell::capture(Some(area))).await
    }

    /// From the screen to the desktop window.
    fn inside(area: RECT) -> RECT {
        let corner = corner();
        RECT { left: area.left - corner.x, top: area.top - corner.y, right: area.right - corner.x, bottom: area.bottom - corner.y }
    }

    /// Of the virtual screen, which the desktop window covers.
    pub fn corner() -> POINT {
        unsafe { POINT { x: GetSystemMetrics(SM_XVIRTUALSCREEN), y: GetSystemMetrics(SM_YVIRTUALSCREEN) } }
    }

    /// The working area of the monitor nearest to an area of the screen.
    pub fn work_area(near: RECT) -> RECT {
        monitor(unsafe { MonitorFromRect(&near, MONITOR_DEFAULTTONEAREST) }).unwrap_or(near)
    }

    /// That of the primary monitor.
    pub fn primary_work_area() -> RECT {
        monitor(unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) }).unwrap_or_default()
    }

    pub fn work_areas() -> Vec<RECT> {
        unsafe extern "system" fn add(found: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
            // SAFETY: the list below, which outlives the call.
            unsafe { (*(list.0 as *mut Vec<RECT>)).extend(monitor(found)) };
            true.into()
        }
        let mut areas = vec![];
        unsafe { _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut areas as *mut Vec<RECT> as isize)) };
        areas
    }

    fn monitor(monitor: HMONITOR) -> Option<RECT> {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool().then_some(info.rcWork)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::Com;

    /// Only what does not exist is opened and only made-up files are deleted, not into the bin.
    #[test]
    fn files_are_deleted_and_errors_told() {
        let _com = Com::start().unwrap();
        let folder = TestFolder::new();
        let file = folder.join("Notepad and moré.lnk");
        std::fs::write(&file, "x").unwrap();
        delete(HWND::default(), &file).unwrap();
        assert!(!file.exists() && delete(HWND::default(), &file).is_err());
        assert!(open_item(&folder.join("no such thing.txt")).is_err());
        assert!(drop_target(&folder).is_ok() && drop_target(&folder.join("none")).is_err());
    }

    #[test]
    fn a_widget_hears_how_many_would_come() {
        let _com = Com::start().unwrap();
        let (folder, other) = (TestFolder::new(), TestFolder::new());
        for file in [folder.join("a.txt"), other.join("b.txt")] {
            std::fs::write(&file, "x").unwrap();
            let data: IDataObject = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&wide(&file), None).unwrap().BindToHandler(None, &BHID_DataObject).unwrap() };
            let heard = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
            let tell = { let heard = heard.clone(); move |guests| heard.borrow_mut().push(guests) };
            let target = told_target(&folder, tell).unwrap();
            let mut effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
            unsafe {
                target.DragEnter(&data, MODIFIERKEYS_FLAGS(1), POINTL::default(), &mut effect).unwrap();
                target.DragLeave().unwrap();
            }
            assert_eq!(*heard.borrow(), [Guests::Over(!file.starts_with(&*folder) as usize, POINT::default()), Guests::Gone]);
        }
    }

    /// On a window that is never shown, so neither is the tip.
    #[test]
    fn the_tip_knows_the_name() {
        let window = unsafe { CreateWindowExW(WS_EX_TOOLWINDOW, w!("Static"), None, WS_POPUP, 0, 0, 100, 100, None, None, None, None).unwrap() };
        let tip = Tip::new(window).unwrap();
        for name in ["Notepad", "A name with & and moré"] {
            tip.show(Some((name, RECT { left: 0, top: 0, right: 50, bottom: 50 })));
            let mut found = [0u16; 80];
            let tool = TTTOOLINFOW { cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32, hwnd: window, lpszText: PWSTR(found.as_mut_ptr()), ..Default::default() };
            unsafe { SendMessageW(tip.tip, TTM_GETTEXTW, Some(WPARAM(found.len())), Some(LPARAM(&tool as *const _ as isize))) };
            let end = found.iter().position(|c| *c == 0).unwrap();
            assert_eq!(String::from_utf16_lossy(&found[..end]), name);
        }
        tip.show(None);
        unsafe {
            assert_eq!(SendMessageW(tip.tip, TTM_GETTOOLCOUNT, None, None).0, 1);
            DestroyWindow(window).unwrap();
            assert!(!IsWindow(Some(tip.tip)).as_bool()); // it goes along
        }
    }

    /// Check 37. Leaves two files in the bin of the user, so whoever runs it takes them out again.
    #[test]
    #[ignore = "uses the recycle bin"]
    fn deleted_items_lie_in_the_bin() {
        let _com = Com::start().unwrap();
        let folder = TestFolder::new();
        for name in ["one.lnk", "two.lnk"] {
            let file = folder.join(name);
            std::fs::write(&file, "x").unwrap();
            remove(HWND::default(), &file, FOF_ALLOWUNDO | FOF_WANTNUKEWARNING).unwrap();
            assert!(!file.exists());
        }
        let bin = crate::shell::wide(folder.to_path_buf());
        let mut inside = SHQUERYRBINFO { cbSize: size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
        unsafe { SHQueryRecycleBinW(&bin, &mut inside).unwrap() };
        assert!(inside.i64NumItems >= 2);
    }
}
