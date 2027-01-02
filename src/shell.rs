//! Explorer and the shell: the desktop view, icons, shortcuts, desktop.ini, a picture of the desktop.
//!
//! Every thread that calls this needs a living [`Com`]. While a call waits for Explorer, COM delivers window messages
//! and accessibility events to this thread, so never hold a `RefCell` borrow across one.

use std::ffi::{OsStr, c_void};
use std::marker::PhantomData;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_OUTOFMEMORY, ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_TIMEOUT, HWND, LPARAM, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, SetFileAttributesW};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::ApplicationInstallationAndServicing::{INSTALLSTATE_LOCAL, MsiGetComponentPathW, MsiGetShortcutTargetW};
use windows::Win32::System::Com::*;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WindowsProgramming::{GetPrivateProfileStringW, WritePrivateProfileStringW};
use windows::Win32::UI::Controls::{LVM_GETEXTENDEDLISTVIEWSTYLE, LVM_GETNEXTITEM, LVNI_SELECTED, LVS_EX_HIDELABELS};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HRESULT, Error, GUID, HSTRING, Interface, Owned, PCWSTR, PWSTR, Result, w};

use crate::gfx::{Dib, Picture};

pub(crate) fn wide(text: impl AsRef<OsStr>) -> HSTRING {
    HSTRING::from(text.as_ref())
}

/// Up to the first zero.
fn text(buffer: &[u16]) -> String {
    String::from_utf16_lossy(buffer.split(|c| *c == 0).next().unwrap_or_default())
}

/// Takes over a string that the shell has allocated.
unsafe fn take(string: PWSTR) -> String {
    unsafe {
        let result = String::from_utf16_lossy(string.as_wide());
        CoTaskMemFree(Some(string.0 as _));
        result
    }
}

/// COM for this thread, with drag and drop. Keep it until everything else from this module is dropped.
pub struct Com(PhantomData<*const ()>);

impl Com {
    pub fn start() -> Result<Self> {
        unsafe { OleInitialize(None)? };
        Ok(Self(PhantomData))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { OleUninitialize() }
    }
}

// ---- shell ids

/// A shell id. One relative to the desktop is complete in itself, because the desktop is the root of the shell.
pub struct Pidl(*mut ITEMIDLIST);

// SAFETY: plain memory that nothing changes once it is made, and any thread may free what CoTaskMemAlloc gave.
unsafe impl Send for Pidl {}
unsafe impl Sync for Pidl {}

impl Clone for Pidl {
    fn clone(&self) -> Self {
        Self::from_bytes(self.bytes()).expect("a copy of a whole id")
    }
}

impl Pidl {
    /// The complete id of a file. Fails if there is none.
    pub fn of(path: impl AsRef<OsStr>) -> Result<Self> {
        Self::own(unsafe { ILCreateFromPathW(&wide(path)) })
    }

    /// Also takes addresses, such as steam://rungameid/1.
    pub fn parse(name: impl AsRef<OsStr>) -> Result<Self> {
        let mut pidl = std::ptr::null_mut();
        unsafe { SHParseDisplayName(&wide(name), None, &mut pidl, 0, None)? };
        Self::own(pidl)
    }

    /// From a layout file. Fails if the bytes are not a whole id, as the file may be damaged.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        // Parts that each begin with their own length in bytes, ended by a length of zero.
        let mut rest = bytes;
        loop {
            match rest {
                [0, 0] => break,
                [a, b, ..] => match u16::from_le_bytes([*a, *b]) as usize {
                    length @ 2.. if length < rest.len() => rest = &rest[length..],
                    _ => return Err(ERROR_INVALID_DATA.into()),
                },
                _ => return Err(ERROR_INVALID_DATA.into()),
            }
        }
        unsafe {
            let copy = CoTaskMemAlloc(bytes.len()) as *mut u8;
            if copy.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            copy.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            Ok(Self(copy as _))
        }
    }

    fn own(pidl: *mut ITEMIDLIST) -> Result<Self> {
        if pidl.is_null() { Err(ERROR_FILE_NOT_FOUND.into()) } else { Ok(Self(pidl)) }
    }

    pub fn as_ptr(&self) -> *const ITEMIDLIST {
        self.0
    }

    /// The part below its folder: what the desktop knows its items by, and what the layout files keep.
    pub fn child(&self) -> Result<Self> {
        Self::own(unsafe { ILClone(ILFindLastID(self.0)) })
    }

    /// As the layout files have it, in base64.
    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.0 as *const u8, ILGetSize(Some(self.0)) as usize) }
    }

    /// The file, or "::{...}" for things like the recycle bin.
    pub fn path(&self) -> Result<String> {
        let mut path = [0; 260];
        if unsafe { SHGetPathFromIDListW(self.0, &mut path) }.as_bool() { Ok(text(&path)) } else { self.name() }
    }

    /// The parsing name: differs from the path for the user's own folder, for example. An address stays an address.
    pub fn name(&self) -> Result<String> {
        unsafe { Ok(take(SHGetNameFromIDList(self.0, SIGDN_DESKTOPABSOLUTEPARSING)?)) }
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as _)) } // the same as ILFree
    }
}

// ---- the desktop

/// The live view behind the desktop icons. It dies with Explorer, so open one when needed and do not keep it.
///
/// Changing the desktop is in `desktop.rs`. In a process with windows of its own use it only through [`crate::explorer`].
pub struct Desktop {
    pub(crate) view: IShellView,
    pub(crate) folder: IFolderView2,
}

/// The desktop as it is or was: for the files of SPEC 3.4 see `layout.rs`.
#[derive(Clone)]
pub struct Layout {
    pub icon_size: i32,
    pub step: POINT,
    /// Whether Explorer aligns icons to its grid.
    pub snaps: bool,
    /// Whether names are shown, see [`Desktop::labels`]. The files do not hold it.
    pub labels: bool,
    pub items: Vec<Item>,
}

#[derive(Clone)]
pub struct Item {
    /// Client coordinates of the desktop view; they may be negative.
    pub at: POINT,
    /// Relative to the desktop.
    pub id: Pidl,
    /// The file, "::{...}" for things like the recycle bin, or empty.
    pub path: String,
}

/// Windows 11 draws the picture this much below the top of its cell (measured at 100 % scale).
pub(crate) const PICTURE_TOP: i32 = 5;

impl Desktop {
    /// Fails while Explorer is starting or another shell runs.
    pub fn open() -> Result<Self> {
        unsafe {
            let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
            let mut window = 0;
            let desktop = windows.FindWindowSW(&VARIANT::from(0), &VARIANT::default(), SWC_DESKTOP, &mut window, SWFO_NEEDDISPATCH)?;
            let browser: IShellBrowser = desktop.cast::<IServiceProvider>()?.QueryService(&SID_STopLevelBrowser)?;
            let view = browser.QueryActiveShellView()?;
            Ok(Self { folder: view.cast()?, view })
        }
    }

    /// SHELLDLL_DefView, whose corner is the origin of all places in a layout.
    pub fn window(&self) -> Result<HWND> {
        unsafe { self.view.GetWindow() }
    }

    /// The list control with the icons.
    pub fn list(&self) -> Result<HWND> {
        unsafe { FindWindowExW(Some(self.window()?), None, w!("SysListView32"), None) }
    }

    /// Whether names are shown under the icons. Asks the list, not the view for FWF_HIDEFILENAMES: Explorer takes that flag away
    /// whenever the menu of the desktop opens, so we never set it (SPEC 8.3).
    pub fn labels(&self) -> Result<bool> {
        Ok(self.tell(LVM_GETEXTENDEDLISTVIEWSTYLE, 0, 0)? as u32 & LVS_EX_HIDELABELS == 0)
    }

    /// Asks or tells the list something. It lives in Explorer, which may hang.
    pub(crate) fn tell(&self, message: u32, w: usize, l: isize) -> Result<usize> {
        tell(self.list()?, message, w, l)
    }

    /// FWF_SNAPTOGRID and so on.
    pub fn flags(&self) -> Result<FOLDERFLAGS> {
        unsafe { Ok(FOLDERFLAGS(self.folder.GetCurrentFolderFlags()? as _)) }
    }

    pub fn icon_size(&self) -> Result<i32> {
        let (mut mode, mut size) = Default::default();
        unsafe { self.folder.GetViewModeAndIconSize(&mut mode, &mut size)? };
        Ok(size)
    }

    /// How many items there are.
    pub fn count(&self) -> Result<i32> {
        unsafe { self.folder.ItemCount(SVGIO_ALLVIEW) }
    }

    pub fn layout(&self) -> Result<Layout> {
        let mut step = POINT::default();
        unsafe {
            self.folder.GetSpacing(&mut step)?;
            let items = (0..self.count()?)
                .map(|i| {
                    let id = self.item(i)?;
                    Ok(Item { at: self.folder.GetItemPosition(id.as_ptr())?, path: id.path().unwrap_or_default(), id })
                })
                .collect::<Result<_>>()?;
            Ok(Layout { icon_size: self.icon_size()?, step, snaps: self.flags()?.contains(FWF_SNAPTOGRID), labels: self.labels()?, items })
        }
    }

    /// By its number, as accessibility events have it (theirs start at 1).
    pub fn item(&self, index: i32) -> Result<Pidl> {
        Pidl::own(unsafe { self.folder.Item(index)? })
    }

    /// The chosen items. Asks the list: `IFolderView2::GetSelectedItem` gives the first one again and again, wherever it is to begin.
    pub fn selected(&self) -> Result<Vec<Pidl>> {
        let (mut found, mut last) = (vec![], -1);
        loop {
            let next = self.tell(LVM_GETNEXTITEM, last as usize, LVNI_SELECTED as isize)? as i32; // after `last`; -1: no more
            if next <= last {
                return Ok(found);
            }
            found.push(self.item(next)?);
            last = next;
        }
    }

    /// What to add to the places in a layout to find the pictures in a [`capture`].
    pub fn origin(&self) -> Result<POINT> {
        origin_of(self.window()?)
    }

    /// Where Explorer draws the picture of a desktop item, in screen pixels. Fails if it is not on the desktop, or on that of all users:
    /// for those only the id from [`Desktop::item`] will do.
    pub fn icon(&self, path: impl AsRef<OsStr>) -> Result<RECT> {
        self.picture(&Pidl::of(path)?.child()?)
    }

    /// The same for one on the desktop of all users.
    pub fn shared_icon(&self, path: &Path) -> Result<RECT> {
        let layout = self.layout()?;
        let item = layout.items.iter().find(|item| item.path.eq_ignore_ascii_case(&path.to_string_lossy())).ok_or(Error::empty())?;
        self.picture(&item.id)
    }

    pub fn picture(&self, id: &Pidl) -> Result<RECT> {
        let at = unsafe { self.folder.GetItemPosition(id.as_ptr())? };
        let (corner, size) = (self.corner()?, self.icon_size()?);
        let (left, top) = (corner.x + at.x, corner.y + at.y + PICTURE_TOP);
        Ok(RECT { left, top, right: left + size, bottom: top + size })
    }

    fn corner(&self) -> Result<POINT> {
        let mut corner = POINT::default();
        unsafe { ClientToScreen(self.window()?, &mut corner).ok()? };
        Ok(corner)
    }
}

/// Progman, which holds the wallpaper and the icons.
pub fn desktop_window() -> Result<HWND> {
    unsafe { FindWindowW(w!("Progman"), None) }
}

/// The list with the desktop icons. Asks only Windows, not Explorer: a new Explorer has its list after a third of a second, but it takes
/// ten seconds until [`Desktop::open`] finds it. Until then messages have to do.
pub fn list_window() -> Result<HWND> {
    let child = |of, class| unsafe { FindWindowExW(Some(of), None, class, None) };
    child(child(desktop_window()?, w!("SHELLDLL_DefView"))?, w!("SysListView32"))
}

/// Asks or tells the list something.
pub(crate) fn tell(list: HWND, message: u32, w: usize, l: isize) -> Result<usize> {
    let mut answer = 0;
    let answered = unsafe { SendMessageTimeoutW(list, message, WPARAM(w), LPARAM(l), SMTO_ABORTIFHUNG, 2000, Some(&mut answer)) };
    if answered.0 == 0 { Err(ERROR_TIMEOUT.into()) } else { Ok(answer) }
}

/// [`Desktop::origin`] for its window, the parent of the list.
pub(crate) fn origin_of(view: HWND) -> Result<POINT> {
    let (mut corner, mut edges) = (POINT::default(), RECT::default());
    unsafe {
        ClientToScreen(view, &mut corner).ok()?;
        GetWindowRect(desktop_window()?, &mut edges)?;
    }
    Ok(POINT { x: corner.x - edges.left, y: corner.y - edges.top + PICTURE_TOP })
}

/// Whether an accessibility event comes from the list with the desktop icons.
pub fn is_desktop_list(window: HWND) -> bool {
    class_of(window) == "SysListView32" && desktop_window().is_ok_and(|desktop| desktop == unsafe { GetAncestor(window, GA_ROOT) })
}

/// The class of a window; empty if it is gone.
pub fn class_of(window: HWND) -> String {
    let mut class = [0; 64];
    unsafe { GetClassNameW(window, &mut class) };
    text(&class)
}

// ---- pictures

/// Rows from the top, 4 bytes a pixel: blue, green, red, alpha. The colours are straight, as the shell and .png files have them;
/// Direct2D wants them multiplied, see [`Image::premultiplied`].
#[derive(Clone, PartialEq)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl Image {
    pub fn premultiplied(&self) -> Picture {
        let mut pixels = self.pixels.clone();
        for pixel in pixels.chunks_exact_mut(4) {
            let alpha = pixel[3] as u32;
            pixel[..3].iter_mut().for_each(|c| *c = ((*c as u32 * alpha + 127) / 255) as u8);
        }
        Picture { width: self.width, height: self.height, pixels }
    }
}

/// The wallpaper and the icons, without the windows in front of them; `area` counts from the corner of the desktop window
/// and may reach over its edges, where the picture is black. Opaque.
///
/// Windows always draws from the top left corner on, so the picture it draws into ends where the area ends. The whole
/// desktop takes 14 MB for a moment at 2560x1440: take it in a child process if possible.
pub fn capture(area: Option<RECT>) -> Result<Picture> {
    let desktop = desktop_window()?;
    let mut edges = RECT::default();
    unsafe { GetWindowRect(desktop, &mut edges)? };
    let (width, height) = ((edges.right - edges.left).max(1), (edges.bottom - edges.top).max(1));
    let area = area.unwrap_or(RECT { left: 0, top: 0, right: width, bottom: height });
    let mut drawn = Dib::new(area.right.clamp(1, width) as usize, area.bottom.clamp(1, height) as usize)?;
    unsafe { PrintWindow(desktop, drawn.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).ok()? };

    let mut picture = Picture::new((area.right - area.left).max(1) as usize, (area.bottom - area.top).max(1) as usize);
    let (across, down) = ((-area.left).max(0) as usize, (-area.top).max(0) as usize); // what lies before the edges
    let (left, top) = (area.left.max(0) as usize, area.top.max(0) as usize);
    let (wide, stride) = (drawn.width, picture.width * 4);
    let length = picture.width.saturating_sub(across).min(wide.saturating_sub(left)) * 4;
    let rows = drawn.pixels().chunks_exact(wide * 4).skip(top);
    if length > 0 {
        for (from, to) in rows.zip(picture.pixels.chunks_exact_mut(stride).skip(down)) {
            to[across * 4..][..length].copy_from_slice(&from[left * 4..][..length]);
        }
    }
    picture.pixels.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    Ok(picture)
}

/// Pieces of what Explorer has drawn on the desktop, without the wallpaper: icons exactly as they are to be seen. In pixels of the screen.
pub fn drawn_icons(areas: &[RECT]) -> Result<Vec<Picture>> {
    let view = unsafe { GetParent(list_window()?)? };
    let mut edges = RECT::default();
    unsafe { GetWindowRect(view, &mut edges)? };
    // Drawn from the corner on, as in `capture`.
    let most = |far: &dyn Fn(&RECT) -> i32, size: i32| areas.iter().map(far).max().unwrap_or(1).clamp(1, size.max(1)) as usize;
    let (width, height) = (most(&|r| r.right - edges.left, edges.right - edges.left), most(&|r| r.bottom - edges.top, edges.bottom - edges.top));
    let mut drawn = Dib::new(width, height)?;
    unsafe { PrintWindow(view, drawn.dc, PRINT_WINDOW_FLAGS(0)).ok()? };
    let pixels = drawn.pixels();
    Ok(areas.iter().map(|area| {
        let mut picture = Picture::new((area.right - area.left).max(1) as usize, (area.bottom - area.top).max(1) as usize);
        let stride = picture.width * 4;
        for (y, row) in picture.pixels.chunks_exact_mut(stride).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                let (x, y) = (area.left - edges.left + x as i32, area.top - edges.top + y as i32);
                if (0..width as i32).contains(&x) && (0..height as i32).contains(&y) {
                    pixel.copy_from_slice(&pixels[(y as usize * width + x as usize) * 4..][..4]);
                }
            }
        }
        picture
    }).collect())
}

/// Icon or thumbnail as Explorer shows it, without the shortcut arrow. Never larger than asked for, but it may be smaller.
/// SIIGBF_THUMBNAILONLY fails for files that only have the icon of their type.
///
/// Above 48 px the shell keeps a copy of every different icon, 256 KB each, until the process ends.
/// So the resident process should leave large pictures of many items to a child process.
pub fn image(path: impl AsRef<OsStr>, size: i32, flags: SIIGBF) -> Result<Image> {
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&wide(path), None)?;
        // While another thread is loading the same picture the shell says that it is not there yet (E_PENDING).
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match factory.GetImage(SIZE { cx: size, cy: size }, flags) {
                Err(error) if error.code() == HRESULT(0x8000000A_u32 as i32) && Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                bitmap => return read(&Owned::new(bitmap?)),
            }
        }
    }
}

fn read(bitmap: &Owned<HBITMAP>) -> Result<Image> {
    unsafe {
        let mut found = BITMAP::default();
        if GetObjectW((**bitmap).into(), size_of::<BITMAP>() as i32, Some(&mut found as *mut _ as _)) == 0 {
            return Err(Error::from_thread());
        }
        let (width, height) = (found.bmWidth, found.bmHeight.abs());
        let mut pixels = vec![0; (width * height * 4) as usize];
        let size = size_of::<BITMAPINFOHEADER>() as u32;
        // A negative height stands for rows from the top.
        let mut header = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size, biWidth: width, biHeight: -height, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        let screen = GetDC(None);
        let rows = GetDIBits(screen, **bitmap, 0, height as u32, Some(pixels.as_mut_ptr() as *mut c_void), &mut header, DIB_RGB_COLORS);
        ReleaseDC(None, screen);
        if rows == 0 { Err(Error::from_thread()) } else { Ok(Image { width: width as usize, height: height as usize, pixels }) }
    }
}

/// The ProgID Windows opens a file with, "txtfilelegacy" for example; empty if there is none.
pub fn type_of(file: &Path) -> String {
    let Some(extension) = file.extension() else { return String::new() };
    let (extension, mut found, mut length) = (wide(Path::new(&format!(".{}", extension.display()))), [0; 260], 260);
    let known = unsafe { AssocQueryStringW(ASSOCF_NONE, ASSOCSTR_PROGID, &extension, None, Some(PWSTR(found.as_mut_ptr())), &mut length) };
    if known.is_ok() { text(&found) } else { String::new() }
}

// ---- shortcuts

/// A .lnk file. Nothing here ever searches for a lost target or asks the user.
pub struct Link(IShellLinkW);

impl Link {
    pub fn new() -> Result<Self> {
        unsafe { Ok(Self(CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?)) }
    }

    pub fn open(path: impl AsRef<OsStr>) -> Result<Self> {
        let link = Self::new()?;
        unsafe { link.0.cast::<IPersistFile>()?.Load(&wide(path), STGM_READ)? };
        Ok(link)
    }

    pub fn save(&self, path: impl AsRef<OsStr>) -> Result<()> {
        unsafe { self.0.cast::<IPersistFile>()?.Save(&wide(path), true) }
    }

    /// "file,index" as written in the shortcut, or empty if it shows the icon of its target.
    pub fn icon(&self) -> Result<String> {
        let (mut file, mut index) = ([0; 1024], 0);
        unsafe { self.0.GetIconLocation(&mut file, &mut index)? };
        let file = text(&file);
        Ok(if file.is_empty() { file } else { format!("{file},{index}") })
    }

    pub fn set_icon(&self, file: impl AsRef<OsStr>, index: i32) -> Result<()> {
        unsafe { self.0.SetIconLocation(&wide(file), index) }
    }

    /// The file or address it opens; empty if it has none.
    pub fn target(&self) -> Result<String> {
        match unsafe { Pidl::own(self.0.GetIDList()?) } {
            Ok(id) => id.name(),
            Err(_) => Ok(String::new()),
        }
    }

    /// A file or an address, such as steam://rungameid/1.
    pub fn set_target(&self, target: impl AsRef<OsStr>) -> Result<()> {
        unsafe { self.0.SetIDList(Pidl::parse(target)?.as_ptr()) }
    }

    pub fn arguments(&self) -> Result<String> {
        let mut arguments = [0; 2048];
        unsafe { self.0.GetArguments(&mut arguments)? };
        Ok(text(&arguments))
    }

    pub fn set_arguments(&self, arguments: &str) -> Result<()> {
        unsafe { self.0.SetArguments(&wide(arguments)) }
    }
}

/// What a .lnk or .url opens: a file or an address; empty if it cannot be told.
pub fn address_of(shortcut: &Path) -> Result<String> {
    if shortcut.extension().is_some_and(|e| e.eq_ignore_ascii_case("url")) {
        return Ok(read_ini(shortcut, "InternetShortcut", "URL"));
    }
    match installed(shortcut) {
        Some(file) => Ok(file),
        None => Link::open(shortcut)?.target(),
    }
}

/// Shortcuts of Windows Installer name a component instead of a file.
fn installed(shortcut: &Path) -> Option<String> {
    let (mut product, mut feature, mut component, mut file) = ([0; 39], [0; 39], [0; 39], [0; 1024]);
    let mut length = file.len() as u32;
    let buffer = |b: &mut [u16]| Some(PWSTR(b.as_mut_ptr()));
    unsafe {
        if MsiGetShortcutTargetW(&wide(shortcut), buffer(&mut product), buffer(&mut feature), buffer(&mut component)) != 0 {
            return None;
        }
        let state = MsiGetComponentPathW(PCWSTR(product.as_ptr()), PCWSTR(component.as_ptr()), buffer(&mut file), Some(&mut length));
        (state == INSTALLSTATE_LOCAL).then(|| text(&file))
    }
}

// ---- ini files and folders

/// Empty if the key is missing.
pub fn read_ini(file: &Path, section: &str, key: &str) -> String {
    let (file, section, key) = (wide(file), wide(section), wide(key));
    let mut value = vec![0; 260];
    loop {
        let length = unsafe { GetPrivateProfileStringW(&section, &key, w!(""), Some(&mut value), &file) } as usize;
        if length < value.len() - 1 || length > 60_000 {
            return text(&value);
        }
        value.resize(value.len() * 4, 0); // it was cut off
    }
}

/// None removes the key. Windows writes a new file in the ANSI code page; one that begins with FF FE stays Unicode.
pub fn write_ini(file: &Path, section: &str, key: &str, value: Option<&str>) -> Result<()> {
    let value = value.map(wide);
    let value = value.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    unsafe { WritePrivateProfileStringW(&wide(section), &wide(key), value, &wide(file)) }
}

/// Writes the icon to desktop.ini through the shell, which also drops its cached copy of that file.
pub fn set_folder_icon(folder: &Path, icon: impl AsRef<OsStr>) -> Result<()> {
    let attributes = std::fs::metadata(folder)?.file_attributes();
    let (name, mut icon) = (wide(folder), wide(icon).to_vec());
    icon.push(0);
    let mut settings = SHFOLDERCUSTOMSETTINGS { dwSize: size_of::<SHFOLDERCUSTOMSETTINGS>() as u32, dwMask: FCSM_ICONFILE, pszIconFile: PWSTR(icon.as_mut_ptr()), ..Default::default() };
    unsafe {
        SHGetSetFolderCustomSettings(&mut settings, &name, FCS_FORCEWRITE)?;
        SetFileAttributesW(&name, FILE_FLAGS_AND_ATTRIBUTES(attributes))?; // the call clears "system", which would reveal the folder of a widget
    }
    notify(SHCNE_UPDATEITEM, folder);
    Ok(())
}

/// Adds and takes away attributes of a file or folder; the others stay.
pub fn change_attributes(path: &Path, add: FILE_FLAGS_AND_ATTRIBUTES, remove: FILE_FLAGS_AND_ATTRIBUTES) -> Result<()> {
    let now = std::fs::metadata(path)?.file_attributes();
    unsafe { SetFileAttributesW(&wide(path), FILE_FLAGS_AND_ATTRIBUTES(now & !remove.0 | add.0)) }
}

/// SHCNE_UPDATEITEM for the folder itself, SHCNE_UPDATEDIR for what is in it.
pub fn notify(event: SHCNE_ID, path: &Path) {
    // Without the second flag Explorer may hear of it only a second later.
    unsafe { SHChangeNotify(event, SHCNF_PATHW | SHCNF_FLUSHNOWAIT, Some(wide(path).as_ptr() as _), None) }
}

/// FOLDERID_Desktop, FOLDERID_LocalAppData and so on.
pub fn known_folder(id: &GUID) -> Result<String> {
    unsafe { Ok(take(SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only in a folder of its own.
    #[test]
    fn shortcuts_and_folders_keep_what_is_written() {
        let _com = Com::start().unwrap();
        let folder = std::env::temp_dir().join(format!("wi-shell-test-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();

        let file = folder.join("link.lnk");
        let link = Link::new().unwrap();
        link.set_target(r"C:\Windows\notepad.exe").unwrap();
        link.set_arguments("/p x").unwrap();
        link.save(&file).unwrap();
        let link = Link::open(&file).unwrap();
        assert_eq!(link.icon().unwrap(), "");
        link.set_icon(r"C:\ícon.ico", 2).unwrap();
        link.save(&file).unwrap();
        let link = Link::open(&file).unwrap();
        assert_eq!((link.icon().unwrap().as_str(), link.arguments().unwrap().as_str()), (r"C:\ícon.ico,2", "/p x"));
        assert_eq!(address_of(&file).unwrap().to_lowercase(), r"c:\windows\notepad.exe");
        let link = Link::new().unwrap();
        link.set_target("steam://rungameid/1").unwrap();
        link.save(&file).unwrap();
        assert_eq!(address_of(&file).unwrap(), "steam://rungameid/1");
        assert!(Link::open(folder.join("none.lnk")).is_err() && Pidl::of(folder.join("none")).is_err());

        let ini = folder.join("desktop.ini");
        std::fs::write(&ini, b"\xff\xfe").unwrap();
        let long = "é".repeat(2000);
        for value in ["\u{a0}", "grüße", &long] {
            write_ini(&ini, "IosFolder", "Key", Some(value)).unwrap();
            assert_eq!(read_ini(&ini, "IosFolder", "Key"), value);
        }
        write_ini(&ini, "IosFolder", "Key", None).unwrap();
        assert_eq!(read_ini(&ini, "IosFolder", "Key"), "");
        const HIDDEN_SYSTEM: u32 = 6;
        let attributes = || std::fs::metadata(&folder).unwrap().file_attributes();
        unsafe { SetFileAttributesW(&wide(&folder), FILE_FLAGS_AND_ATTRIBUTES(HIDDEN_SYSTEM)).unwrap() };
        let before = attributes();
        set_folder_icon(&folder, ".icon-1.ico").unwrap();
        assert_eq!(attributes(), before);
        assert_eq!(read_ini(&ini, ".ShellClassInfo", "IconResource"), ".icon-1.ico,0");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn ids_come_back_from_bytes() {
        let _com = Com::start().unwrap();
        let id = Pidl::of(r"C:\Windows\notepad.exe").unwrap();
        let bytes = id.bytes();
        assert_eq!(Pidl::from_bytes(bytes).unwrap().path().unwrap(), id.path().unwrap());
        assert!(id.child().unwrap().bytes().len() < bytes.len() && bytes.ends_with(id.child().unwrap().bytes()));
        for damaged in [&bytes[..bytes.len() - 1], &bytes[..bytes.len() - 2], &bytes[1..], &[1, 0, 0, 0], &[0], &[]] {
            assert!(Pidl::from_bytes(damaged).is_err());
        }
    }

    /// Only looks at the desktop, and keeps nothing.
    #[test]
    #[ignore = "needs a desktop"]
    fn a_piece_of_the_desktop_is_the_same_as_in_the_whole() {
        let whole = capture(None).unwrap();
        let (w, h) = (whole.width as i32, whole.height as i32);
        for (left, top, right, bottom) in [(100, 200, 300, 250), (-20, -10, 80, 90), (w - 50, h - 60, w + 30, h + 40), (w + 5, 0, w + 25, 20)] {
            let piece = capture(Some(RECT { left, top, right, bottom })).unwrap();
            assert_eq!((piece.width as i32, piece.height as i32), (right - left, bottom - top));
            for (i, pixel) in piece.pixels.chunks_exact(4).enumerate() {
                let (x, y) = (left + i as i32 % (right - left), top + i as i32 / (right - left));
                let inside = (0..w).contains(&x) && (0..h).contains(&y);
                let expected = if inside { &whole.pixels[(y * w + x) as usize * 4..][..3] } else { &[0, 0, 0] };
                assert_eq!(&pixel[..3], expected, "at {x},{y}");
            }
        }
    }

    #[test]
    fn pictures_leave_no_graphics_objects_behind() {
        use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};
        let _com = Com::start().unwrap();
        let objects = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        let draw = || {
            let picture = image(r"C:\Windows\regedit.exe", 48, SIIGBF_RESIZETOFIT).unwrap();
            assert_eq!((picture.width, picture.height, picture.pixels.len()), (48, 48, 48 * 48 * 4));
            let mut dib = Dib::new(48, 48).unwrap();
            dib.pixels().copy_from_slice(&picture.pixels);
        };
        draw();
        let before = objects();
        (0..200).for_each(|_| draw());
        assert!(objects() < before + 20, "{before} -> {}", objects());
    }
}
