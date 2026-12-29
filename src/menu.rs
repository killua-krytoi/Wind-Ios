//! The dark rounded menu of a panel (SPEC 15.8).
//!
//! A layered popup window of ours, as a menu of Windows can neither look like this nor stay open after a click.
//! Keyboard: arrows, Enter, Space, Esc; its rows are [`crate::access::Role::MenuItem`]s for screen readers.
//!
//! It is activated, so that it gets the keys, and closes when it loses that. Activating it deactivates the panel, whose handler has to
//! know the menu and stay open (SPEC 15.5). A widget is never active, so `SetForegroundWindow` goes to the menu itself.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, Result};

use crate::access::{self, Accessible, Part, Role};
use crate::contents::on_screen;
use crate::gfx::{Gfx, Picture, Rect, TextStyle, argb, measure};
use crate::ui::{self, Answer, Handler, Look, Message, Reply};
use crate::widget::live;

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub text: String,
    pub checked: bool,
    pub enabled: bool,
    /// Deleting is red.
    pub danger: bool,
    /// The menu stays open and shows the new check mark.
    pub stays: bool,
}

/// Shows the menu and gives the number of the row, once. Rows that stay call `toggle` instead, which gives the rows as they are then.
/// None if it was closed without a choice: a click elsewhere, Esc, `owner` gone.
pub async fn show(gfx: Rc<Gfx>, owner: HWND, at: POINT, rows: Vec<Row>, toggle: impl Fn(usize) -> Vec<Row> + 'static) -> Result<Option<usize>> {
    let (_, reply) = open(gfx, owner, at, rows, toggle)?;
    Ok(reply.await)
}

fn open(gfx: Rc<Gfx>, owner: HWND, at: POINT, rows: Vec<Row>, toggle: impl Fn(usize) -> Vec<Row> + 'static) -> Result<(HWND, Reply<usize>)> {
    let scale = ui::scale();
    let plan = Plan::new(&gfx, &rows, scale)?;
    let at = corner(at, (plan.width, plan.height), live::work_area(RECT { left: at.x, top: at.y, right: at.x + 1, bottom: at.y + 1 }));
    let area = RECT { left: at.x, top: at.y, right: at.x + plan.width, bottom: at.y + plan.height };
    let look = Look { title: "Wind-Ios", style: WS_POPUP, extended: WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, owner: Some(owner), area };
    let (answer, reply) = ui::channel();
    let menu = ui::window(&look, |window| {
        let answer = Cell::new(Some(answer));
        Ok(Menu { window, gfx, scale, at, plan, rows: RefCell::new(rows), lit: Cell::new(None), toggle: Box::new(toggle), answer, closing: Cell::new(false) })
    })?;
    if let Err(error) = menu.draw() {
        menu.close();
        return Err(error);
    }
    live::show(menu.window, true);
    // Clicks on a widget would not take the activation away, so all clicks on our windows come here first; those outside close the menu.
    unsafe { SetCapture(menu.window) };
    Ok((menu.window, reply))
}

struct Menu {
    window: HWND,
    gfx: Rc<Gfx>,
    scale: f32,
    at: POINT,
    plan: Plan,
    rows: RefCell<Vec<Row>>,
    /// Under the mouse, or chosen with the arrows.
    lit: Cell<Option<usize>>,
    toggle: Box<dyn Fn(usize) -> Vec<Row>>,
    answer: Cell<Option<Answer<usize>>>,
    closing: Cell<bool>,
}

impl Handler for Menu {
    fn message(&self, message: &Message) -> Option<isize> {
        match message.kind {
            WM_MOUSEMOVE => self.light(self.row_at(message.point())),
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN if !self.is_inside(message.point()) => self.close(),
            WM_LBUTTONUP => _ = self.row_at(message.point()).map(|row| self.choose(row)),
            WM_KEYDOWN => match VIRTUAL_KEY(message.w.0 as u16) {
                VK_DOWN => self.light(self.next(true)),
                VK_UP => self.light(self.next(false)),
                VK_RETURN | VK_SPACE => _ = self.lit.get().map(|row| self.choose(row)),
                VK_ESCAPE => self.close(),
                _ => return None,
            },
            WM_ACTIVATE if message.w.0 & 0xFFFF == WA_INACTIVE as usize => self.close(),
            WM_CONTEXTMENU => {} // not that of the owner
            _ => return None,
        }
        Some(0)
    }

    fn accessible(&self) -> Option<&dyn Accessible> {
        Some(self)
    }
}

impl Accessible for Menu {
    fn name(&self) -> String {
        "Wind-Ios".into()
    }

    fn parts(&self) -> Vec<Part> {
        let part = |(row, area): (&Row, &Rect)| Part { role: Role::MenuItem, name: row.text.clone(), value: String::new(), checked: row.checked, enabled: row.enabled, area: on_screen(*area, self.at) };
        self.rows.borrow().iter().zip(&self.plan.rows).map(part).collect()
    }

    fn focus(&self) -> Option<usize> {
        self.lit.get()
    }

    fn act(&self, part: usize) {
        self.choose(part);
    }
}

impl Menu {
    fn is_inside(&self, point: POINT) -> bool {
        (0..self.plan.width).contains(&point.x) && (0..self.plan.height).contains(&point.y)
    }

    /// Only one that can be chosen.
    fn row_at(&self, point: POINT) -> Option<usize> {
        let (x, y) = (point.x as f32, point.y as f32);
        let row = self.plan.rows.iter().position(|r| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y))?;
        self.is_enabled(row).then_some(row)
    }

    fn is_enabled(&self, row: usize) -> bool {
        self.rows.borrow().get(row).is_some_and(|r| r.enabled)
    }

    /// The next row that can be chosen, round and round.
    fn next(&self, down: bool) -> Option<usize> {
        let count = self.plan.rows.len();
        let start = self.lit.get().unwrap_or(if down { count - 1 } else { 0 });
        (1..=count).map(|i| if down { start + i } else { start + count * 2 - i } % count).find(|row| self.is_enabled(*row))
    }

    fn light(&self, row: Option<usize>) {
        if self.lit.replace(row) != row {
            _ = self.draw();
            if let Some(row) = row {
                access::focused(self.window, row);
            }
        }
    }

    fn choose(&self, row: usize) {
        if !self.is_enabled(row) || self.closing.get() {
            return;
        }
        if self.rows.borrow()[row].stays {
            let rows = (self.toggle)(row);
            if rows.len() == self.plan.rows.len() {
                self.rows.replace(rows);
            }
            _ = self.draw();
            access::changed(self.window, row, Role::MenuItem);
            return;
        }
        let answer = self.answer.take();
        self.close();
        answer.map(|answer| answer.send(row)); // when the menu is gone, so that the panel knows who is in front
    }

    fn close(&self) {
        if !self.closing.replace(true) {
            unsafe { _ = DestroyWindow(self.window) }; // the answer goes with the handler
        }
    }

    fn draw(&self) -> Result<()> {
        let picture = picture(&self.gfx, &self.rows.borrow(), self.lit.get(), &self.plan, self.scale)?;
        let mut dib = crate::gfx::Dib::new(picture.width, picture.height)?;
        dib.pixels().copy_from_slice(&picture.pixels);
        dib.show(self.window, self.at.x, self.at.y, 1.0)
    }
}

/// With its corner at the cursor; at the edges of the working area it opens to the other side.
fn corner(at: POINT, (width, height): (i32, i32), work: RECT) -> POINT {
    let place = |at: i32, size: i32, from: i32, to: i32| (if at + size > to { at - size } else { at }).min(to - size).max(from);
    POINT { x: place(at.x, width, work.left, work.right), y: place(at.y, height, work.top, work.bottom) }
}

struct Plan {
    width: i32,
    height: i32,
    rows: Vec<Rect>,
}

const STYLE: TextStyle = TextStyle { size: 13.0, weight: 400, centered: false, wrap: false };

impl Plan {
    fn new(gfx: &Gfx, rows: &[Row], s: f32) -> Result<Self> {
        let sizes = rows.iter().map(|row| measure(&text(gfx, &row.text, s)?)).collect::<Result<Vec<_>>>()?;
        let widest = sizes.iter().fold(0f32, |most, size| most.max(size.0));
        let edge = 6.0 * s; // border and padding
        let width = ((8.0 + 22.0 + 18.0) * s + widest).ceil();
        let mut y = edge.round();
        let mut place = |height: f32| {
            let row = Rect::new(edge.round(), y, width, (14.0 * s + height).round());
            y += row.h;
            row
        };
        let rows: Vec<_> = sizes.iter().map(|size| place(size.1)).collect();
        Ok(Self { width: (width + 2.0 * edge.round()) as i32, height: (y + edge.round()) as i32, rows })
    }
}

/// Long names of files end in "…".
fn text(gfx: &Gfx, text: &str, s: f32) -> Result<windows::Win32::Graphics::DirectWrite::IDWriteTextLayout> {
    gfx.text(text, TextStyle { size: STYLE.size * s, ..STYLE }, 260.0 * s, 40.0 * s)
}

fn picture(gfx: &Gfx, rows: &[Row], lit: Option<usize>, plan: &Plan, s: f32) -> Result<Picture> {
    let canvas = gfx.canvas(plan.width as usize, plan.height as usize)?;
    let whole = Rect::new(0.0, 0.0, plan.width as f32, plan.height as f32);
    canvas.draw(|c| {
        c.fill(&gfx.rounded(whole.inflate(-s), 13.0 * s)?.cast()?, &c.solid(0xF2242428)?);
        c.stroke(&gfx.rounded(whole.inflate(-s / 2.0), 13.5 * s)?.cast()?, &c.solid(0x40FFFFFF)?, s);
        for (i, (row, area)) in rows.iter().zip(&plan.rows).enumerate() {
            if lit == Some(i) {
                c.fill(&gfx.rounded(*area, 9.0 * s)?.cast()?, &c.solid(0x30FFFFFF)?);
            }
            let ink = argb(if row.enabled { 255.0 } else { 102.0 }, if row.danger { 0xFF6961 } else { 0xFFFFFF });
            let (x, y) = (area.x + 8.0 * s, area.y + 7.0 * s);
            if row.checked {
                c.text(&text(gfx, "✓", s)?, x, y, ink)?;
            }
            c.text(&text(gfx, &row.text, s)?, x + 22.0 * s, y, ink)?;
        }
        Ok(())
    })?;
    canvas.picture()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::tests::keep;
    use crate::shell::Com;
    use crate::ui::{Ui, quit, sleep, spawn, window};
    use windows::Win32::Foundation::{LPARAM, WPARAM};

    fn rows() -> Vec<Row> {
        let row = |text: &str| Row { text: text.into(), checked: false, enabled: true, danger: false, stays: false };
        vec![
            Row { checked: true, ..row("Widget on the desktop") },
            Row { stays: true, ..row("Show name") },
            Row { enabled: false, ..row("Open in Explorer") },
            Row { danger: true, ..row("Delete shortcut “Notepad”") },
        ]
    }

    #[test]
    fn it_can_be_drawn() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        for (name, scale) in [("menu", 1.0), ("menu-scaled", 1.5)] {
            let mut rows = rows();
            if scale > 1.0 {
                rows[3].text = "Delete “A very long name of a file that does not fit in here at all.txt”".into();
            }
            let plan = Plan::new(&gfx, &rows, scale).unwrap();
            assert!(scale > 1.0 || (plan.width - 214).abs() <= 2 && (plan.height - 137).abs() <= 1, "{} x {}", plan.width, plan.height); // as measured in WPF
            assert!(plan.width as f32 <= 321.0 * scale);
            keep(&gfx, name, &picture(&gfx, &rows, Some(1), &plan, scale).unwrap());
        }
    }

    #[test]
    fn it_opens_where_there_is_room() {
        let work = RECT { left: 0, top: 0, right: 1000, bottom: 800 };
        let at = |x, y| { let p = corner(POINT { x, y }, (200, 100), work); (p.x, p.y) };
        assert_eq!([at(10, 10), at(900, 10), at(10, 750), at(999, 799), at(-50, 10)], [(10, 10), (700, 10), (10, 650), (799, 699), (0, 10)]);
    }

    struct Owner;
    impl Handler for Owner {
        fn message(&self, _: &Message) -> Option<isize> {
            None
        }
    }

    #[test]
    fn mouse_and_keys_choose_once() {
        let ui = Ui::start().unwrap();
        spawn(async {
            let gfx = Rc::new(Gfx::new()?);
            let mut owner = HWND::default();
            window(&Look { style: WS_POPUP, ..Default::default() }, |w| { owner = w; Ok(Owner) })?;
            let toggled = Rc::new(RefCell::new(vec![]));
            let show = || {
                let (note, state) = (toggled.clone(), RefCell::new(rows()));
                open(gfx.clone(), owner, POINT { x: 50, y: 50 }, rows(), move |row| {
                    note.borrow_mut().push(row);
                    state.borrow_mut()[row].checked ^= true;
                    state.borrow().clone()
                })
            };
            let send = |window: HWND, kind: u32, w: usize, (x, y): (i32, i32)| unsafe { SendMessageW(window, kind, Some(WPARAM(w)), Some(LPARAM((y << 16 | x & 0xFFFF) as isize))) };
            let key = |window: HWND, key: VIRTUAL_KEY| send(window, WM_KEYDOWN, key.0 as usize, (0, 0));
            let row = |i: i32| (40, 6 + 31 * i + 15);
            let exists = |window: HWND| unsafe { IsWindow(Some(window)) }.as_bool();

            let (menu, reply) = show()?;
            send(menu, WM_MOUSEMOVE, 0, row(3));
            send(menu, WM_LBUTTONUP, 0, row(2)); // disabled
            send(menu, WM_LBUTTONUP, 0, row(1)); // stays
            send(menu, WM_LBUTTONUP, 0, row(1));
            assert!(exists(menu) && *toggled.borrow() == [1, 1]);
            send(menu, WM_LBUTTONUP, 0, row(3));
            assert!(!exists(menu) && reply.await == Some(3));

            // The arrows pass over what cannot be chosen, and come round.
            let (menu, reply) = show()?;
            for wanted in [0, 1, 3, 0] {
                key(menu, VK_DOWN);
                assert_eq!(ui::handler(menu.0 as isize).unwrap().accessible().unwrap().focus(), Some(wanted));
            }
            key(menu, VK_UP);
            key(menu, VK_RETURN);
            assert!(!exists(menu) && reply.await == Some(3));

            for close in [0, 1, 2, 3] {
                let (menu, reply) = show()?;
                match close {
                    0 => _ = key(menu, VK_ESCAPE),
                    1 => _ = send(menu, WM_LBUTTONDOWN, 0, (-20, 5)),
                    2 => _ = send(menu, WM_ACTIVATE, WA_INACTIVE as usize, (0, 0)),
                    _ => unsafe { DestroyWindow(owner)? }, // takes the menu along
                }
                assert!(!exists(menu) && reply.await.is_none(), "{close}");
            }
            sleep(1).await;
            quit();
            Ok(())
        });
        ui.run();
    }
}
