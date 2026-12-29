//! Changing the live desktop (SPEC 8.3 to 8.6).
//! As everything of [`Desktop`]: on the thread of [`crate::explorer`] or in a child process.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{E_ACCESSDENIED, HWND, POINT, RECT};
use windows::Win32::UI::Controls::{LVM_GETEDITCONTROL, LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETICONSPACING, LVS_EX_HIDELABELS, SetWindowTheme};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::WM_KILLFOCUS;
use windows::core::{Result, w};

use crate::shell::{Desktop, Pidl, tell};

/// A desktop item somebody points at.
#[derive(Clone, Debug)]
pub struct Pointed {
    /// Its number in the view.
    pub index: i32,
    pub path: PathBuf,
    /// Its picture, in screen pixels.
    pub icon: RECT,
}

/// Tests run on the desktop of somebody who is using it: there everything that changes it fails.
fn may_change() -> Result<()> {
    if cfg!(test) { Err(E_ACCESSDENIED.into()) } else { Ok(()) }
}

impl Desktop {
    /// `SetDesktopIcons`: size, names, grid, in the order that Explorer needs. Names go by the style of the list,
    /// never by FWF_HIDEFILENAMES, which has to be cleared (SPEC 8.3).
    pub fn set_icons(&self, size: i32, labels: bool, step: POINT, snap: bool) -> Result<()> {
        may_change()?;
        let (mut mode, mut old) = Default::default();
        unsafe {
            self.folder.GetViewModeAndIconSize(&mut mode, &mut old)?;
            self.folder.SetCurrentFolderFlags((FWF_HIDEFILENAMES.0 | FWF_SNAPTOGRID.0) as u32, if snap { FWF_SNAPTOGRID.0 as u32 } else { 0 })?;
            // Also resets the grid to what Explorer finds right for the size. The size may come from a damaged file; these are the limits of Windows.
            self.folder.SetViewModeAndIconSize(mode, size.clamp(16, 256))?;
        }
        dress(self.list()?, labels, step)
    }

    /// All in one call, still chosen afterwards. For what is being dragged.
    pub fn move_chosen(&self, items: &[(Pidl, POINT)]) -> Result<()> {
        // Without "select" they would no longer be chosen.
        self.position(items, SVSI_SELECT.0 | SVSI_POSITIONITEM.0)
    }

    /// One at a time: an item deleted since then fails alone. An error if there is no desktop any more: then nothing has moved,
    /// and whoever holds the only copy of these places must keep it.
    pub fn move_items(&self, items: &[(Pidl, POINT)]) -> Result<()> {
        for item in items {
            _ = self.position(std::slice::from_ref(item), SVSI_POSITIONITEM.0);
        }
        if items.is_empty() { Ok(()) } else { self.count().map(drop) }
    }

    fn position(&self, items: &[(Pidl, POINT)], flags: i32) -> Result<()> {
        may_change()?;
        if items.is_empty() {
            return Ok(());
        }
        let (ids, places): (Vec<*const ITEMIDLIST>, Vec<_>) = items.iter().map(|(id, at)| (id.as_ptr(), *at)).unzip();
        unsafe { self.folder.SelectAndPositionItems(ids.len() as u32, ids.as_ptr(), Some(places.as_ptr()), flags as u32) }
    }

    /// Whether all of them lie where they should.
    pub(crate) fn are_at(&self, items: &[(Pidl, POINT)]) -> bool {
        items.iter().all(|(id, at)| unsafe { self.folder.GetItemPosition(id.as_ptr()) }.is_ok_and(|now| now == *at))
    }

    /// `PlaceOnDesktop`: false while Explorer does not show the item yet, true if it is at that place already.
    /// Otherwise it is moved there, and the answer is whether that has worked.
    pub fn put(&self, path: &Path, icon: RECT) -> Result<bool> {
        may_change()?;
        let Ok(now) = self.icon(path) else { return Ok(false) };
        let there = |now: RECT| (now.left, now.top) == (icon.left, icon.top);
        if there(now) {
            return Ok(true);
        }
        let id = Pidl::of(path)?.child()?;
        let at = unsafe { self.folder.GetItemPosition(id.as_ptr())? };
        // By the same way on the screen as in the view.
        self.move_items(&[(id, POINT { x: at.x + icon.left - now.left, y: at.y + icon.top - now.top })])?;
        Ok(self.icon(path).is_ok_and(there))
    }

    /// Nothing is chosen any more.
    pub fn choose_nothing(&self) -> Result<()> {
        may_change()?;
        unsafe { self.view.SelectItem(std::ptr::null(), SVSI_DESELECTOTHERS.0 as u32) }
    }

    /// Lets the user type a name for a new item; false while Explorer does not show it yet.
    pub fn begin_rename(&self, path: &Path) -> Result<bool> {
        may_change()?;
        if self.icon(path).is_err() {
            return Ok(false); // SelectItem reports success even for an item that is not there
        }
        let flags = SVSI_EDIT.0 | SVSI_DESELECTOTHERS.0 | SVSI_ENSUREVISIBLE.0 | SVSI_FOCUSED.0;
        unsafe { self.view.SelectItem(Pidl::of(path)?.child()?.as_ptr(), flags as u32)? };
        Ok(true)
    }

    /// The item with this number, or the focused one. None if it has no path.
    pub fn pointed(&self, index: Option<i32>) -> Result<Option<Pointed>> {
        let index = match index {
            Some(index) => index,
            None => unsafe { self.folder.GetFocusedItem()? },
        };
        if index < 0 {
            return Ok(None);
        }
        let id = self.item(index)?;
        let path = PathBuf::from(id.path()?);
        // The recycle bin and the like have an id in place of a path.
        if !path.is_absolute() {
            return Ok(None);
        }
        Ok(Some(Pointed { index, icon: self.picture(&id)?, path }))
    }

}

// ---- what can be done with messages, as soon as there is a list (see `shell::list_window`)

/// The theme without the blue box under the cursor. There is no way back until Explorer starts again.
pub fn hide_highlight(list: HWND) -> Result<()> {
    may_change()?;
    // The box is part of the Windows theme, so the list gets one that does not exist.
    unsafe { SetWindowTheme(list, w!("WindIos"), w!("WindIos"))? };
    hide_tint(list)
}

/// Lets the list believe that it has no focus, unless a name is being typed: then chosen icons are not tinted blue.
/// It still gets every key.
pub fn hide_tint(list: HWND) -> Result<()> {
    may_change()?;
    if tell(list, LVM_GETEDITCONTROL, 0, 0)? == 0 {
        tell(list, WM_KILLFOCUS, 0, 0)?;
    }
    Ok(())
}

/// Hides the names and sets the grid. The icons of a new Explorer have the right size already.
pub fn dress(list: HWND, labels: bool, step: POINT) -> Result<()> {
    may_change()?;
    tell(list, LVM_SETEXTENDEDLISTVIEWSTYLE, LVS_EX_HIDELABELS as usize, if labels { 0 } else { LVS_EX_HIDELABELS as isize })?;
    tell(list, LVM_SETICONSPACING, 0, (step.y << 16 | step.x & 0xFFFF) as isize)?;
    Ok(())
}
