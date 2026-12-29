//! What screen readers see of windows we draw ourselves (SPEC 15.2, 17).
//!
//! MSAA rather than UI Automation: one small object for each window, whose parts are only numbers; Windows passes it on to
//! programs that ask through UI Automation. The crate accesskit_windows would bring a second copy of the windows crate along.

use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Controls::{STATE_SYSTEM_FOCUSABLE, STATE_SYSTEM_UNAVAILABLE};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BSTR, Error, GUID, Interface, HRESULT, PCWSTR, Result, implement};

use crate::ui;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Role {
    Text = ROLE_SYSTEM_STATICTEXT as isize,
    Button = ROLE_SYSTEM_PUSHBUTTON as isize,
    /// On or off, see [`Part::checked`].
    Switch = ROLE_SYSTEM_CHECKBUTTON as isize,
    /// One of several.
    Choice = ROLE_SYSTEM_RADIOBUTTON as isize,
    Slider = ROLE_SYSTEM_SLIDER as isize,
    /// An icon in a panel.
    Icon = ROLE_SYSTEM_LISTITEM as isize,
    MenuItem = ROLE_SYSTEM_MENUITEM as isize,
}

/// One control or text of a window.
#[derive(Clone, Debug)]
pub struct Part {
    pub role: Role,
    pub name: String,
    /// Of a slider.
    pub value: String,
    pub checked: bool,
    pub enabled: bool,
    /// In screen pixels.
    pub area: RECT,
}

/// A window made of parts; [`crate::ui::Handler::accessible`] tells Windows about it. These are called on the UI thread, at any time: hold no borrow when messages can come.
pub trait Accessible {
    /// Of the whole window.
    fn name(&self) -> String;
    /// In the order of the Tab key. A part keeps its number as long as the window shows the same.
    fn parts(&self) -> Vec<Part>;
    fn focus(&self) -> Option<usize>;
    /// Like a click.
    fn act(&self, part: usize);
    /// Moves a slider.
    fn set(&self, _part: usize, _value: &str) {}
}

/// The answer to WM_GETOBJECT; None if somebody asks for something else.
pub(crate) fn answer(window: HWND, w: WPARAM, l: LPARAM) -> Option<isize> {
    if l.0 as i32 != OBJID_CLIENT.0 {
        return None;
    }
    let object: IAccessible = Window(window.0 as isize).into();
    Some(unsafe { LresultFromObject(&IAccessible::IID, w, &object) }.0)
}

/// Says that the focus has moved to a part, or that its value or state has changed.
pub fn focused(window: HWND, part: usize) {
    unsafe { NotifyWinEvent(EVENT_OBJECT_FOCUS, window, OBJID_CLIENT.0, part as i32 + 1) }
}

pub fn changed(window: HWND, part: usize, role: Role) {
    let event = if role == Role::Slider { EVENT_OBJECT_VALUECHANGE } else { EVENT_OBJECT_STATECHANGE };
    unsafe { NotifyWinEvent(event, window, OBJID_CLIENT.0, part as i32 + 1) }
}

/// Knows only the number of the window, so it may outlive it. Not agile: COM brings every call to the UI thread.
#[implement(IAccessible, Agile = false)]
struct Window(isize);

const NOT_THERE: HRESULT = DISP_E_MEMBERNOTFOUND;

/// Fails if the window is gone.
fn with<T>(window: isize, ask: impl FnOnce(&dyn Accessible) -> T) -> Result<T> {
    let handler = ui::handler(window);
    handler.as_ref().and_then(|h| h.accessible()).map(ask).ok_or(CO_E_OBJNOTCONNECTED.into())
}

impl Window {
    fn ask<T>(&self, ask: impl FnOnce(&dyn Accessible) -> T) -> Result<T> {
        with(self.0, ask)
    }

    /// None for the window itself, which has the number 0; parts begin at 1.
    fn part(&self, child: &VARIANT) -> Result<Option<(usize, Part)>> {
        match i32::try_from(child)? {
            0 => Ok(None),
            number => {
                let index = usize::try_from(number - 1).map_err(|_| Error::from(E_INVALIDARG))?;
                let part = self.ask(|w| w.parts())?.into_iter().nth(index).ok_or(Error::from(E_INVALIDARG))?;
                Ok(Some((index, part)))
            }
        }
    }
}

impl IAccessible_Impl for Window_Impl {
    fn accParent(&self) -> Result<IDispatch> {
        let mut parent = std::ptr::null_mut();
        unsafe {
            AccessibleObjectFromWindow(HWND(self.0 as _), OBJID_WINDOW.0 as u32, &IDispatch::IID, &mut parent)?;
            Ok(IDispatch::from_raw(parent))
        }
    }

    fn accChildCount(&self) -> Result<i32> {
        Ok(self.ask(|w| w.parts())?.len() as i32)
    }

    fn get_accChild(&self, _child: &VARIANT) -> Result<IDispatch> {
        Err(Error::from_hresult(S_FALSE)) // parts are no objects of their own
    }

    fn get_accName(&self, child: &VARIANT) -> Result<BSTR> {
        Ok(match self.part(child)? {
            Some((_, part)) => part.name,
            None => self.ask(|w| w.name())?,
        }
        .into())
    }

    fn get_accValue(&self, child: &VARIANT) -> Result<BSTR> {
        match self.part(child)? {
            Some((_, part)) if part.role == Role::Slider => Ok(part.value.into()),
            _ => Err(NOT_THERE.into()),
        }
    }

    fn get_accDescription(&self, _child: &VARIANT) -> Result<BSTR> {
        Err(NOT_THERE.into())
    }

    fn get_accRole(&self, child: &VARIANT) -> Result<VARIANT> {
        Ok(self.part(child)?.map_or(ROLE_SYSTEM_PANE as i32, |(_, part)| part.role as i32).into())
    }

    fn get_accState(&self, child: &VARIANT) -> Result<VARIANT> {
        let Some((index, part)) = self.part(child)? else { return Ok(0.into()) };
        let mut state = 0;
        if part.role != Role::Text {
            state |= if part.enabled { STATE_SYSTEM_FOCUSABLE.0 } else { STATE_SYSTEM_UNAVAILABLE.0 };
        }
        if part.checked {
            state |= STATE_SYSTEM_CHECKED;
        }
        if self.ask(|w| w.focus())? == Some(index) {
            state |= STATE_SYSTEM_FOCUSED;
        }
        Ok((state as i32).into())
    }

    fn get_accHelp(&self, _child: &VARIANT) -> Result<BSTR> {
        Err(NOT_THERE.into())
    }

    fn get_accHelpTopic(&self, _file: *mut BSTR, _child: &VARIANT) -> Result<i32> {
        Err(NOT_THERE.into())
    }

    fn get_accKeyboardShortcut(&self, _child: &VARIANT) -> Result<BSTR> {
        Err(NOT_THERE.into())
    }

    fn accFocus(&self) -> Result<VARIANT> {
        Ok(self.ask(|w| w.focus())?.map_or(VARIANT::default(), |index| (index as i32 + 1).into()))
    }

    fn accSelection(&self) -> Result<VARIANT> {
        Err(NOT_THERE.into())
    }

    fn get_accDefaultAction(&self, child: &VARIANT) -> Result<BSTR> {
        match self.part(child)? {
            Some((_, part)) if !matches!(part.role, Role::Text | Role::Slider) => Ok("Press".into()),
            _ => Err(NOT_THERE.into()),
        }
    }

    fn accSelect(&self, _flags: i32, _child: &VARIANT) -> Result<()> {
        Err(NOT_THERE.into())
    }

    fn accLocation(&self, left: *mut i32, top: *mut i32, width: *mut i32, height: *mut i32, child: &VARIANT) -> Result<()> {
        let mut area = RECT::default();
        match self.part(child)? {
            Some((_, part)) => area = part.area,
            None => unsafe { GetWindowRect(HWND(self.0 as _), &mut area)? },
        }
        // SAFETY: COM has checked the pointers for callers from other processes; Windows itself passes good ones.
        unsafe {
            left.write(area.left);
            top.write(area.top);
            width.write(area.right - area.left);
            height.write(area.bottom - area.top);
        }
        Ok(())
    }

    fn accNavigate(&self, direction: i32, from: &VARIANT) -> Result<VARIANT> {
        let count = self.accChildCount()?;
        let from = i32::try_from(from)?;
        let to = match direction as u32 {
            NAVDIR_FIRSTCHILD if from == 0 => 1,
            NAVDIR_LASTCHILD if from == 0 => count,
            NAVDIR_NEXT if from > 0 => from + 1,
            NAVDIR_PREVIOUS if from > 0 => from - 1,
            _ => 0,
        };
        Ok(if (1..=count).contains(&to) { to.into() } else { VARIANT::default() })
    }

    fn accHitTest(&self, x: i32, y: i32) -> Result<VARIANT> {
        let hit = |p: &Part| (p.area.left..p.area.right).contains(&x) && (p.area.top..p.area.bottom).contains(&y);
        Ok(self.ask(|w| w.parts())?.iter().rposition(hit).map_or(0, |index| index as i32 + 1).into())
    }

    fn accDoDefaultAction(&self, child: &VARIANT) -> Result<()> {
        let Some((index, part)) = self.part(child)? else { return Err(NOT_THERE.into()) };
        if part.enabled {
            // Not here and now: it may open a menu, and the screen reader waits for this call.
            let window = self.0;
            ui::spawn(async move {
                _ = with(window, |w| w.act(index)); // it may be gone by now
                Ok(())
            });
        }
        Ok(())
    }

    fn put_accName(&self, _child: &VARIANT, _name: &BSTR) -> Result<()> {
        Err(NOT_THERE.into())
    }

    fn put_accValue(&self, child: &VARIANT, value: &BSTR) -> Result<()> {
        match self.part(child)? {
            Some((index, part)) if part.role == Role::Slider && part.enabled => {
                self.ask(|w| w.set(index, &String::from_utf16_lossy(value)))
            }
            _ => Err(NOT_THERE.into()),
        }
    }
}

/// Nobody calls these through scripts.
impl IDispatch_Impl for Window_Impl {
    fn GetTypeInfoCount(&self) -> Result<u32> {
        Ok(0)
    }
    fn GetTypeInfo(&self, _: u32, _: u32) -> Result<ITypeInfo> {
        Err(E_NOTIMPL.into())
    }
    fn GetIDsOfNames(&self, _: *const GUID, _: *const PCWSTR, _: u32, _: u32, _: *mut i32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Invoke(&self, _: i32, _: *const GUID, _: u32, _: DISPATCH_FLAGS, _: *const DISPPARAMS, _: *mut VARIANT, _: *mut EXCEPINFO, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Handler, Look, Message, Ui, quit, sleep, spawn, window};
    use std::cell::RefCell;

    struct Page(RefCell<Vec<Part>>);

    impl Handler for Page {
        fn message(&self, _: &Message) -> Option<isize> {
            None
        }
        fn accessible(&self) -> Option<&dyn Accessible> {
            Some(self)
        }
    }

    impl Accessible for Page {
        fn name(&self) -> String {
            "Window".into()
        }
        fn parts(&self) -> Vec<Part> {
            self.0.borrow().clone()
        }
        fn focus(&self) -> Option<usize> {
            Some(1)
        }
        fn act(&self, part: usize) {
            self.0.borrow_mut()[part].checked ^= true;
        }
        fn set(&self, part: usize, value: &str) {
            self.0.borrow_mut()[part].value = value.into();
        }
    }

    /// Asked the way a screen reader does, on a window that is never shown.
    #[test]
    fn a_screen_reader_sees_and_moves_the_parts() {
        let ui = Ui::start().unwrap();
        spawn(async {
            let part = |role, name: &str, left| Part { role, name: name.into(), value: "0.5".into(), checked: false, enabled: true, area: RECT { left, top: 0, right: left + 10, bottom: 10 } };
            let mut place = HWND::default();
            let page = window(&Look { style: WS_POPUP, ..Default::default() }, |window| {
                place = window;
                Ok(Page(RefCell::new(vec![part(Role::Switch, "Switch", 0), part(Role::Slider, "Colour", 10)])))
            })?;
            let seen: IAccessible = unsafe {
                let mut found = std::ptr::null_mut();
                AccessibleObjectFromWindow(place, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut found)?;
                IAccessible::from_raw(found)
            };
            let number = |v: VARIANT| i32::try_from(&v).unwrap();
            unsafe {
                assert_eq!((seen.accChildCount()?, seen.get_accName(&0.into())?), (2, "Window".into()));
                assert_eq!(seen.get_accName(&1.into())?, "Switch");
                assert_eq!(number(seen.get_accRole(&2.into())?), ROLE_SYSTEM_SLIDER as i32);
                assert_eq!(seen.get_accValue(&2.into())?, "0.5");
                assert_eq!((number(seen.accFocus()?), number(seen.accHitTest(15, 5)?), number(seen.accHitTest(50, 5)?)), (2, 2, 0));
                assert_eq!(number(seen.accNavigate(NAVDIR_NEXT as i32, &1.into())?), 2);
                assert!(seen.get_accName(&3.into()).is_err() && seen.get_accValue(&1.into()).is_err());
                seen.put_accValue(&2.into(), &"0.7".into())?;
                seen.accDoDefaultAction(&1.into())?;
                sleep(20).await;
                assert_eq!(number(seen.get_accState(&1.into())?) as u32 & STATE_SYSTEM_CHECKED, STATE_SYSTEM_CHECKED);
                assert_eq!(page.0.borrow()[1].value, "0.7");
                DestroyWindow(place)?;
                assert!(seen.get_accName(&0.into()).is_err()); // it outlives the window
            }
            quit();
            Ok(())
        });
        ui.run();
    }
}
