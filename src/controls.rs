//! Switches, segments, sliders and buttons of the settings window, with keyboard and screen reader (SPEC 17).
//!
//! Knows nothing about what they are for, so it can be tested without a window: input goes in, a [`Change`] comes out.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::DirectWrite::IDWriteTextLayout;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::core::{Interface, Result};
use windows_numerics::Matrix3x2;

use crate::access::{Part, Role};
use crate::gfx::{Canvas, Gfx, Picture, Rect, TextStyle, argb, measure};

/// By `AppsUseLightTheme`; 0xAARRGGBB.
#[derive(Clone, Copy, Debug)]
pub struct Colors {
    pub page: u32,
    pub card: u32,
    pub text: u32,
    pub faint: u32,
    pub rule: u32,
    pub off: u32,
    pub chosen: u32,
}

pub const ACCENT: u32 = 0xFF0A84FF;
pub const GREEN: u32 = 0xFF34C759;
pub const RED: u32 = 0xFFFF453A;
const WHITE: u32 = 0xFFFFFFFF;

pub const LIGHT: Colors = Colors { page: 0xFFF2F2F7, card: 0xFFFFFFFF, text: 0xFF000000, faint: 0xFF6C6C70, rule: 0x1E000000, off: 0xFFE3E3E8, chosen: 0xFFD9D9E0 };
pub const DARK: Colors = Colors { page: 0xFF000000, card: 0xFF1C1C1E, text: 0xFFFFFFFF, faint: 0xFF98989F, rule: 0x22FFFFFF, off: 0xFF39393D, chosen: 0xFF48484C };

const RAINBOW: [(f32, u32); 7] = [(0.0, 0xFFFF3B30), (0.167, 0xFFFFD60A), (0.333, 0xFF34C759), (0.5, 0xFF32D7E0), (0.667, 0xFF0A5CFF), (0.833, 0xFFE040FB), (1.0, 0xFFFF3B30)];

// Lengths in units of 1/96 inch.
/// The frame around everything that can have the focus. Its space is always kept.
const RING: f32 = 2.0;
/// Of the track of a switch and of its knob; the knob of a slider is as wide.
const TRACK: (f32, f32) = (50.0, 28.0);
const KNOB: f32 = 24.0;
/// How far the knob of a switch moves.
const WAY: f32 = 22.0;
/// Between the words of an accent button and its frame.
const PADDING: f32 = 22.0;

/// Seconds a switch takes for its knob and its colour.
const GLIDE: (f32, f32) = (0.22, 0.2);

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// Without `wrap` it ends in "…" if there is no room.
    Text { size: f32, weight: i32, faint: bool, wrap: bool },
    /// `height` is that of the row.
    Switch { on: bool, height: f32 },
    /// One segment; those with the same `group` lie side by side.
    Segment { group: u32, chosen: bool },
    Slider { value: f64, most: f64, small: f64, large: f64, rainbow: bool },
    Button { accent: bool, danger: bool },
    /// Room for something the window paints itself, see [`Form::place`].
    Space { height: f32 },
}

/// One control. Its place is worked out by [`Form::arrange`].
#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    /// The same one keeps its number when the form is filled anew: focus and motion go by it. Text needs none.
    pub id: u32,
    pub kind: Kind,
    /// Seen on it, and its name for screen readers. A slider only has the name.
    pub text: String,
    pub enabled: bool,
    /// A card: neighbours with the same number share one. None lies on the page.
    pub card: Option<u32>,
    /// A line above it, over the whole card.
    pub rule: bool,
    /// At the right end of the line of the control before it, which leaves it the room it needs.
    pub beside: bool,
    /// Left, top, right, bottom, in units of 1/96 inch.
    pub margin: (f32, f32, f32, f32),
}

impl Control {
    /// Whether it can be clicked and have the focus.
    fn is_live(&self) -> bool {
        self.enabled && !matches!(self.kind, Kind::Text { .. } | Kind::Space { .. })
    }

    fn is_part(&self) -> bool {
        !matches!(self.kind, Kind::Space { .. }) && !self.text.is_empty()
    }

    fn group(&self) -> Option<u32> {
        if let Kind::Segment { group, .. } = self.kind { Some(group) } else { None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    Switched(u32, bool),
    Chosen(u32),
    Moved(u32, f64),
    Pressed(u32),
}

/// Where a control is, in pixels from the corner of the column, and its words.
struct Row {
    area: Rect,
    text: Option<IDWriteTextLayout>,
    /// Width and height of the words.
    size: (f32, f32),
}

/// A switch on its way to where it should be.
struct Glide {
    id: u32,
    /// Of the knob and of the colour, 0 is off and 1 is on.
    from: (f32, f32),
    seconds: f32,
}

/// What the mouse button went down on.
struct Held {
    id: u32,
    /// From the middle of a slider's knob to the mouse.
    grip: f32,
}

/// A column of controls: where they are, which has the focus, what moves.
pub struct Form {
    colors: Colors,
    controls: Vec<Control>,
    /// One for each control; none between [`Form::fill`] and [`Form::arrange`].
    rows: Vec<Row>,
    cards: Vec<Rect>,
    rules: Vec<Rect>,
    scale: f32,
    /// Below the knob of a switch and that of a slider.
    shadows: Option<[Picture; 2]>,
    glides: Vec<Glide>,
    focus: Option<u32>,
    hover: Option<u32>,
    held: Option<Held>,
    /// Whether the window has the keyboard. If not, no frame shows the focus.
    pub active: bool,
}

fn contains(area: Rect, x: f32, y: f32) -> bool {
    (area.x..area.x + area.w).contains(&x) && (area.y..area.y + area.h).contains(&y)
}

impl Form {
    pub fn new(colors: Colors) -> Self {
        Self {
            colors, controls: vec![], rows: vec![], cards: vec![], rules: vec![], scale: 0.0, shadows: None, glides: vec![],
            focus: None, hover: None, held: None, active: true,
        }
    }

    /// Shows other controls, or the same in another state. A switch that has changed glides there. [`Form::arrange`] has to follow.
    pub fn fill(&mut self, controls: Vec<Control>) {
        for control in &controls {
            let Kind::Switch { on, .. } = control.kind else { continue };
            if let Some(Kind::Switch { on: was, .. }) = self.controls.iter().find(|c| c.id == control.id).map(|c| &c.kind) && *was != on {
                self.glide(control.id, *was);
            }
        }
        self.focus = self.focus.filter(|id| controls.iter().any(|c| c.id == *id));
        self.held = self.held.take().filter(|h| controls.iter().any(|c| c.id == h.id && c.is_live()));
        self.controls = controls;
        self.rows.clear();
    }

    // ---- where everything is

    fn px(&self, length: f32) -> f32 {
        (length * self.scale).round()
    }

    /// Gives the height of the column for a width, in pixels.
    pub fn arrange(&mut self, gfx: &Gfx, width: f32, scale: f32) -> Result<f32> {
        if self.scale != scale || self.shadows.is_none() {
            self.scale = scale;
            self.shadows = Some([shadow(gfx, scale, false)?, shadow(gfx, scale, true)?]);
        }
        let (mut rows, mut cards, mut rules): (Vec<Row>, _, _) = (vec![], vec![], vec![]);
        // Where the next line begins, the present one, and the card.
        let (mut y, mut top, mut card_top) = (0.0f32, 0.0, 0.0);
        for (i, control) in self.controls.iter().enumerate() {
            let begins = i == 0 || self.controls[i - 1].card != control.card;
            if control.card.is_some() && begins {
                card_top = y;
                y += self.px(4.0);
            }
            let edge = if control.card.is_some() { self.px(16.0) } else { 0.0 };
            if control.rule {
                let line = self.px(1.0).max(1.0);
                rules.push(Rect::new(edge, y, width - 2.0 * edge, line));
                y += line;
            }
            let margin = control.margin;
            let (left, right) = (edge + self.px(margin.0), width - edge - self.px(margin.2));

            // Which of how many segments.
            let mine = |c: &&Control| c.group().is_some() && c.group() == control.group();
            let before = self.controls[..i].iter().rev().take_while(mine).count();
            let count = (before + self.controls[i..].iter().take_while(mine).count()).max(1);
            let cut = |n: usize| (left + (right - left) * n as f32 / count as f32).round();
            let (left, mut right) = (cut(before), cut(before + 1));

            if let Some(next) = self.controls.get(i + 1).filter(|n| n.beside) {
                right -= self.row(gfx, next, f32::INFINITY)?.area.w + self.px(next.margin.0);
            }
            let mut row = self.row(gfx, control, (right - left).max(1.0))?;
            row.area.x = if control.beside { right - row.area.w } else { left };
            if !control.beside && before == 0 {
                top = y + self.px(margin.1);
            }
            row.area.y = top;
            if control.beside && let Some(other) = rows.last_mut() {
                // Both in the middle of the line.
                let height = row.area.h.max(other.area.h);
                other.area.y = top + ((height - other.area.h) / 2.0).round_ties_even();
                row.area.y = top + ((height - row.area.h) / 2.0).round_ties_even();
                y = y.max(top + height);
            }
            y = y.max(top + row.area.h + self.px(margin.3));
            rows.push(row);
            if control.card.is_some() && self.controls.get(i + 1).is_none_or(|n| n.card != control.card) {
                y += self.px(4.0);
                cards.push(Rect::new(0.0, card_top, width, y - card_top));
            }
        }
        (self.rows, self.cards, self.rules) = (rows, cards, rules);
        Ok(y)
    }

    /// The words of a control and its size, if it may be so wide. Without a limit it is only as wide as it has to be.
    fn row(&self, gfx: &Gfx, control: &Control, width: f32) -> Result<Row> {
        let plain = TextStyle { size: 14.0, weight: 400, centered: false, wrap: false };
        // The style of the words, what else is beside them, and what is above and below.
        let (style, beside, around) = match control.kind {
            Kind::Text { size, weight, wrap, .. } => (Some(TextStyle { size, weight, wrap, ..plain }), 0.0, 0.0),
            Kind::Switch { .. } => (Some(plain), TRACK.0 + 2.0 * (RING + 1.0) + 12.0, 0.0),
            Kind::Segment { .. } => (Some(plain), 2.0 * (RING + 4.0), 2.0 * (RING + 6.0)),
            Kind::Button { accent: true, .. } => (Some(TextStyle { weight: 600, ..plain }), 2.0 * (RING + PADDING), 2.0 * (RING + 9.0)),
            Kind::Button { .. } => (Some(plain), 2.0 * RING, 2.0 * (RING + 10.0)),
            Kind::Slider { .. } | Kind::Space { .. } => (None, 0.0, 0.0),
        };
        const ENDLESS: f32 = 1e5;
        let (beside, around) = (self.px(beside), self.px(around));
        let (mut text, mut size) = (None, (0.0, 0.0));
        if let Some(style) = style {
            let room = (width.min(ENDLESS) - beside).max(1.0);
            let layout = gfx.text(&control.text, TextStyle { size: style.size * self.scale, ..style }, room, ENDLESS)?;
            let (wide, high) = measure(&layout)?;
            (text, size) = (Some(layout), (wide.round(), high.round()));
        }
        let height = match control.kind {
            Kind::Switch { height, .. } | Kind::Space { height } => self.px(height).max(size.1),
            Kind::Slider { .. } => self.px(34.0),
            _ => size.1 + around,
        };
        let narrow = control.beside || width.is_infinite();
        Ok(Row { area: Rect::new(0.0, 0.0, if narrow { size.0 + beside } else { width }, height), text, size })
    }

    /// Where a control is.
    pub fn place(&self, id: u32) -> Option<Rect> {
        Some(self.rows.get(self.index(id)?)?.area)
    }

    fn index(&self, id: u32) -> Option<usize> {
        self.controls.iter().position(|c| c.id == id)
    }

    /// The middle of the knob of a slider, from its left edge.
    fn knob(&self, area: Rect, value: f64, most: f64) -> f32 {
        let half = KNOB / 2.0 * self.scale;
        half + (area.w - 2.0 * half) * (value / most) as f32
    }

    // ---- painting

    /// `at` is where the column begins on the canvas.
    pub fn paint(&self, gfx: &Gfx, canvas: &Canvas, at: (f32, f32)) -> Result<()> {
        unsafe { canvas.target.SetTransform(&Matrix3x2::translation(at.0, at.1)) };
        let painted = self.paint_all(gfx, canvas);
        unsafe { canvas.target.SetTransform(&Matrix3x2::identity()) };
        painted
    }

    fn paint_all(&self, gfx: &Gfx, canvas: &Canvas) -> Result<()> {
        let fill = |area: Rect, radius: f32, color: u32| -> Result<()> {
            canvas.fill(&gfx.rounded(area, radius * self.scale)?.cast()?, &canvas.solid(color)?);
            Ok(())
        };
        for card in &self.cards {
            fill(*card, 18.0, self.colors.card)?;
        }
        for rule in &self.rules {
            fill(*rule, 0.0, self.colors.rule)?;
        }
        let Some(shadows) = &self.shadows else { return Ok(()) };
        let shadows = [canvas.sprite(shadows[0].clone())?, canvas.sprite(shadows[1].clone())?];
        let knob = |x: f32, y: f32, of_slider: bool| -> Result<()> {
            let shadow = self.shadows.as_ref().map_or(0.0, |s| s[of_slider as usize].width as f32);
            let shift = self.scale * std::f32::consts::FRAC_1_SQRT_2 - shadow / 2.0; // 1 away, down to the right
            canvas.image(&shadows[of_slider as usize], Rect::new(x + shift, y + shift, shadow, shadow), 1.0)?;
            paint_knob(gfx, canvas, x, y, self.scale, of_slider)
        };

        for (control, row) in self.controls.iter().zip(&self.rows) {
            let area = row.area;
            let ring = self.px(RING);
            let has_focus = self.active && control.enabled && self.focus == Some(control.id);
            let frame = |area: Rect, radius: f32| -> Result<()> {
                if has_focus {
                    canvas.stroke(&gfx.rounded(area.inflate(-ring / 2.0), radius * self.scale)?.cast()?, &canvas.solid(ACCENT)?, ring);
                }
                Ok(())
            };
            let words = |x: f32, color: u32| match &row.text {
                Some(text) => canvas.text(text, x, area.y + ((area.h - row.size.1) / 2.0).round_ties_even(), color),
                None => Ok(()),
            };
            let centered = area.x + ((area.w - row.size.0) / 2.0).round_ties_even();
            let mut opacity = 1.0;
            match control.kind {
                Kind::Space { .. } => {}
                Kind::Text { faint, .. } => words(area.x, if faint { self.colors.faint } else { self.colors.text })?,
                Kind::Switch { on, .. } => {
                    words(area.x, self.colors.text)?;
                    let inset = ring + self.px(1.0);
                    let (wide, high) = (self.px(TRACK.0) + 2.0 * inset, self.px(TRACK.1) + 2.0 * inset);
                    let around = Rect::new(area.x + area.w - wide, area.y + ((area.h - high) / 2.0).round_ties_even(), wide, high);
                    let track = around.inflate(-inset);
                    let (way, green) = self.shown(control.id, on);
                    fill(track, 14.0, self.colors.off)?;
                    fill(track, 14.0, argb(255.0 * green, GREEN & 0xFFFFFF))?;
                    knob(track.x + (2.0 + KNOB / 2.0 + WAY * way) * self.scale, track.center().1, false)?;
                    frame(around, 17.0)?;
                    if !control.enabled {
                        opacity = 0.4;
                    }
                }
                Kind::Segment { chosen, .. } => {
                    let hovered = self.hover == Some(control.id);
                    if chosen || hovered {
                        fill(area.inflate(-ring), 9.0, if chosen { self.colors.chosen } else { self.colors.rule })?;
                    }
                    words(centered, self.colors.text)?;
                    frame(area, 10.0)?;
                }
                Kind::Slider { value, most, rainbow, .. } => {
                    let high = self.px(8.0);
                    let track = Rect::new(area.x, area.y + ((area.h - high) / 2.0).round_ties_even(), area.w, high);
                    let color = if rainbow { canvas.gradient(track, (1.0, 0.0), &RAINBOW)? } else { canvas.solid(self.colors.off)? };
                    canvas.fill(&gfx.rounded(track, 4.0 * self.scale)?.cast()?, &color);
                    knob(area.x + self.knob(area, value, most), area.center().1, true)?;
                    frame(area, 17.0)?;
                }
                Kind::Button { accent, danger } => {
                    if accent {
                        fill(area.inflate(-ring), 13.0, ACCENT)?;
                        words(centered, WHITE)?;
                    } else {
                        words(area.x + ring, if danger { RED } else { ACCENT })?;
                    }
                    frame(area, 14.0)?;
                    let hovered = self.hover == Some(control.id);
                    opacity = match self.held.as_ref().is_some_and(|h| h.id == control.id) {
                        _ if !control.enabled => 0.35,
                        true if hovered => 0.55,
                        _ if hovered => 0.8,
                        _ => 1.0,
                    };
                }
            }
            if opacity < 1.0 {
                // Covering it with its even ground looks the same as making all of it transparent, and is cheaper.
                let ground = if control.card.is_some() { self.colors.card } else { self.colors.page };
                fill(area, 0.0, argb(255.0 * (1.0 - opacity), ground & 0xFFFFFF))?;
            }
        }
        Ok(())
    }

    // ---- motion

    /// Where knob and colour of a switch are now.
    fn shown(&self, id: u32, on: bool) -> (f32, f32) {
        let to = on as u8 as f32;
        let Some(glide) = self.glides.iter().find(|g| g.id == id) else { return (to, to) };
        let left = 1.0 - (glide.seconds / GLIDE.0).min(1.0);
        let (way, green) = (1.0 - left * left * left, (glide.seconds / GLIDE.1).min(1.0));
        (glide.from.0 + (to - glide.from.0) * way, glide.from.1 + (to - glide.from.1) * green)
    }

    /// Sets a switch in motion from where it is now.
    fn glide(&mut self, id: u32, was: bool) {
        let from = self.shown(id, was);
        self.glides.retain(|g| g.id != id);
        self.glides.push(Glide { id, from, seconds: 0.0 });
    }

    /// A step of whatever moves; false when all is at rest.
    pub fn step(&mut self, seconds: f32) -> bool {
        self.glides.retain_mut(|g| {
            g.seconds += seconds;
            g.seconds < GLIDE.0
        });
        !self.glides.is_empty()
    }

    // ---- input

    /// The control at a point that can be clicked.
    fn at(&self, x: f32, y: f32) -> Option<usize> {
        self.controls.iter().zip(&self.rows).position(|(c, row)| c.is_live() && contains(row.area, x, y))
    }

    /// Points count from the top of the column. A click on the track of a slider jumps there.
    pub fn mouse_down(&mut self, x: f32, y: f32) -> Option<Change> {
        let index = self.at(x, y)?;
        let id = self.controls[index].id;
        (self.focus, self.hover) = (Some(id), Some(id));
        self.held = Some(Held { id, grip: 0.0 });
        let Kind::Slider { value, most, .. } = self.controls[index].kind else { return None };
        let area = self.rows[index].area;
        let grip = x - area.x - self.knob(area, value, most);
        if grip.abs() <= KNOB / 2.0 * self.scale {
            self.held = Some(Held { id, grip });
            return None;
        }
        self.slide(index, x)
    }

    pub fn mouse_move(&mut self, x: f32, y: f32, down: bool) -> Option<Change> {
        if !down {
            self.held = None; // let go where nobody saw it
        }
        let held = self.held.as_ref().map(|h| h.id);
        self.hover = self.at(x, y).map(|i| self.controls[i].id).filter(|id| held.is_none_or(|h| h == *id));
        let index = self.index(held?)?;
        matches!(self.controls[index].kind, Kind::Slider { .. }).then(|| self.slide(index, x))?
    }

    /// A point outside gives up what was begun.
    pub fn mouse_up(&mut self, x: f32, y: f32) -> Option<Change> {
        let held = self.held.take()?;
        let index = self.at(x, y).filter(|i| self.controls[*i].id == held.id)?;
        self.press(index)
    }

    /// Moves the knob of a slider under the mouse.
    fn slide(&mut self, index: usize, x: f32) -> Option<Change> {
        let area = self.rows.get(index)?.area;
        let Kind::Slider { most, .. } = self.controls[index].kind else { return None };
        let grip = self.held.as_ref().map_or(0.0, |h| h.grip);
        let half = KNOB / 2.0 * self.scale;
        self.move_to(index, ((x - grip - area.x - half) / (area.w - 2.0 * half).max(1.0)) as f64 * most)
    }

    fn move_to(&mut self, index: usize, to: f64) -> Option<Change> {
        let Control { id, kind: Kind::Slider { value, most, .. }, .. } = &mut self.controls[index] else { return None };
        let to = to.clamp(0.0, *most);
        if to.is_nan() || to == *value {
            return None;
        }
        *value = to;
        Some(Change::Moved(*id, to))
    }

    /// What a click does; nothing on a slider.
    fn press(&mut self, index: usize) -> Option<Change> {
        let id = self.controls[index].id;
        match &mut self.controls[index].kind {
            Kind::Switch { on, .. } => {
                let was = *on;
                *on = !was;
                self.glide(id, was);
                Some(Change::Switched(id, !was))
            }
            Kind::Segment { chosen: true, .. } => None,
            Kind::Segment { group, .. } => {
                let mine = *group;
                for control in &mut self.controls {
                    if let Kind::Segment { group, chosen } = &mut control.kind && *group == mine {
                        *chosen = control.id == id;
                    }
                }
                Some(Change::Chosen(id))
            }
            Kind::Button { .. } => Some(Change::Pressed(id)),
            Kind::Slider { .. } | Kind::Text { .. } | Kind::Space { .. } => None,
        }
    }

    /// Tab and Shift+Tab, Space, Enter, arrows, PageUp, PageDown, Home, End. True if the key was used.
    pub fn key(&mut self, key: VIRTUAL_KEY, shift: bool) -> (bool, Option<Change>) {
        if key == VK_TAB {
            return (self.tab(shift) || self.tab(shift), None); // past the end it begins anew
        }
        let Some(index) = self.focus.and_then(|id| self.index(id)).filter(|i| self.controls[*i].is_live()) else { return (false, None) };
        match self.controls[index].kind {
            Kind::Slider { value, most, small, large, .. } => {
                let to = match key {
                    VK_LEFT | VK_DOWN => value - small,
                    VK_RIGHT | VK_UP => value + small,
                    VK_NEXT => value - large,
                    VK_PRIOR => value + large,
                    VK_HOME => 0.0,
                    VK_END => most,
                    _ => return (false, None),
                };
                (true, self.move_to(index, to))
            }
            Kind::Button { .. } if key == VK_RETURN => (true, self.press(index)),
            _ if key == VK_SPACE => (true, self.press(index)),
            _ => (false, None),
        }
    }

    /// Moves the focus on by one, from nowhere to the first or last. False past the end: then nothing has it.
    pub fn tab(&mut self, back: bool) -> bool {
        let live = |c: &&Control| c.is_live();
        let now = self.focus.and_then(|id| self.index(id));
        let next = if back {
            self.controls[..now.unwrap_or(self.controls.len())].iter().rfind(live)
        } else {
            self.controls[now.map_or(0, |i| i + 1)..].iter().find(live)
        };
        self.focus = next.map(|c| c.id);
        self.focus.is_some()
    }

    /// The focus has gone to another form.
    pub fn leave(&mut self) {
        self.focus = None;
    }

    /// The control with the focus and where it is, to scroll it into view.
    pub fn focus(&self) -> Option<(u32, Rect)> {
        let index = self.index(self.focus?)?;
        self.controls[index].is_live().then_some((self.controls[index].id, self.rows.get(index)?.area))
    }

    /// Changes whenever input has changed how the form looks, apart from a [`Change`].
    pub fn looks(&self) -> [Option<u32>; 3] {
        [self.focus, self.hover, self.held.as_ref().map(|h| h.id)]
    }

    // ---- screen readers

    /// For [`crate::access`]. `corner` is where the column begins on the screen.
    pub fn parts(&self, corner: (f32, f32)) -> Vec<Part> {
        let parts = self.controls.iter().zip(&self.rows).filter(|(c, _)| c.is_part());
        parts.map(|(control, row)| {
            let (role, checked, value) = match control.kind {
                Kind::Switch { on, .. } => (Role::Switch, on, String::new()),
                Kind::Segment { chosen, .. } => (Role::Choice, chosen, String::new()),
                Kind::Slider { value, .. } => (Role::Slider, false, ((value * 100.0).round() / 100.0).to_string()),
                Kind::Button { .. } => (Role::Button, false, String::new()),
                Kind::Text { .. } | Kind::Space { .. } => (Role::Text, false, String::new()),
            };
            let Rect { x, y, w, h } = row.area.offset(corner.0, corner.1);
            let area = RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 };
            Part { role, name: control.text.clone(), value, checked, enabled: control.enabled, area }
        })
        .collect()
    }

    /// The number a control has among the parts.
    pub fn part_of(&self, id: u32) -> Option<usize> {
        self.controls.iter().filter(|c| c.is_part()).position(|c| c.id == id)
    }

    fn live_part(&self, part: usize) -> Option<usize> {
        self.controls.iter().enumerate().filter(|(_, c)| c.is_part()).nth(part).filter(|(_, c)| c.is_live()).map(|(i, _)| i)
    }

    /// What a screen reader does to a part.
    pub fn act(&mut self, part: usize) -> Option<Change> {
        self.press(self.live_part(part)?)
    }

    pub fn set(&mut self, part: usize, value: &str) -> Option<Change> {
        self.move_to(self.live_part(part)?, value.trim().replace(',', ".").parse().ok()?)
    }
}

/// The white knob with its middle at a point. That of a slider has a thin edge, as it also lies on white.
fn paint_knob(gfx: &Gfx, canvas: &Canvas, x: f32, y: f32, scale: f32, of_slider: bool) -> Result<()> {
    let edge = if of_slider { (1.0 * scale).round().max(1.0) } else { 0.0 };
    let disc = |half: f32| gfx.rounded(Rect::new(x, y, 0.0, 0.0).inflate(half), half)?.cast();
    let half = KNOB / 2.0 * scale;
    canvas.fill(&disc(half - edge)?, &canvas.solid(WHITE)?);
    if of_slider {
        canvas.stroke(&disc(half - edge / 2.0)?, &canvas.solid(0x20000000)?, edge);
    }
    Ok(())
}

fn shadow(gfx: &Gfx, scale: f32, of_slider: bool) -> Result<Picture> {
    // WPF's BlurRadius 5 and 6 are three sigma.
    let (sigma, opacity) = if of_slider { (2.0 * scale, 0.3) } else { (5.0 / 3.0 * scale, 0.25) };
    let size = ((KNOB * scale + 6.0 * sigma) / 2.0).ceil() as usize * 2 + 2;
    let canvas = gfx.canvas(size, size)?;
    let middle = size as f32 / 2.0;
    canvas.draw(|c| paint_knob(gfx, c, middle, middle, scale, of_slider))?;
    Ok(canvas.picture()?.shadow(0, sigma, opacity))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Com;

    fn control(id: u32, kind: Kind) -> Control {
        Control { id, kind, text: format!("№ {id}"), enabled: true, card: Some(1), rule: false, beside: false, margin: (0.0, 0.0, 0.0, 0.0) }
    }

    const ON: Kind = Kind::Switch { on: true, height: 44.0 };
    const OFF: Kind = Kind::Switch { on: false, height: 44.0 };
    const SLIDER: Kind = Kind::Slider { value: 50.0, most: 100.0, small: 2.0, large: 15.0, rainbow: false };
    const BUTTON: Kind = Kind::Button { accent: false, danger: false };

    /// Text 1, switch 2, segments 3 and 4, slider 5, a disabled switch 6, button 7.
    fn controls() -> Vec<Control> {
        vec![
            control(1, Kind::Text { size: 13.0, weight: 400, faint: true, wrap: true }), control(2, OFF),
            control(3, Kind::Segment { group: 1, chosen: true }), control(4, Kind::Segment { group: 1, chosen: false }),
            control(5, SLIDER), Control { enabled: false, ..control(6, ON) }, control(7, BUTTON),
        ]
    }

    struct Test {
        form: Form,
        gfx: Gfx,
        _com: Com,
    }

    fn form(controls: Vec<Control>) -> Test {
        let com = Com::start().unwrap();
        let mut test = Test { form: Form::new(LIGHT), gfx: Gfx::new().unwrap(), _com: com };
        test.fill(controls);
        test
    }

    impl Test {
        fn fill(&mut self, controls: Vec<Control>) {
            self.form.fill(controls);
            self.form.arrange(&self.gfx, 332.0, 1.0).unwrap();
        }
        fn click(&mut self, id: u32) -> Option<Change> {
            let (x, y) = self.form.place(id).unwrap().center();
            assert_eq!(self.form.mouse_down(x, y), None);
            self.form.mouse_up(x, y)
        }
        fn press(&mut self, key: VIRTUAL_KEY) -> Option<Change> {
            self.form.key(key, false).1
        }
    }

    #[test]
    fn everything_lies_where_it_should() {
        let mut test = form(vec![]);
        for scale in [1.0, 1.5] {
            let mut all = controls();
            all.push(Control { rule: true, margin: (0.0, 8.0, 0.0, 8.0), ..control(8, SLIDER) });
            all.push(Control { card: None, ..control(9, Kind::Space { height: 100.0 }) });
            all.push(Control { card: None, margin: (0.0, 0.0, 16.0, 0.0), ..control(10, Kind::Text { size: 13.0, weight: 400, faint: true, wrap: true }) });
            all.push(Control { card: None, beside: true, ..control(11, Kind::Button { accent: true, danger: false }) });
            all[9].text = "word ".repeat(60);
            test.form.fill(all);
            let height = test.form.arrange(&test.gfx, 332.0 * scale, scale).unwrap();
            let place = |id| test.form.place(id).unwrap();
            let px = |v: f32| (v * scale).round();
            assert_eq!((place(2).x, place(2).w, place(2).h), (px(16.0), px(300.0), px(44.0)));
            assert_eq!((place(3).y, place(3).w, place(4).x), (place(4).y, px(150.0), px(166.0)));
            assert_eq!(place(5).y, place(4).y + place(4).h);
            assert_eq!(test.form.rules, [Rect::new(px(16.0), place(7).y + place(7).h, px(300.0), px(1.0))]);
            assert_eq!(place(8).y, place(7).y + place(7).h + px(1.0) + px(8.0));
            assert_eq!(test.form.cards, [Rect::new(0.0, 0.0, px(332.0), place(8).y + place(8).h + px(8.0) + px(4.0))]);
            assert_eq!((place(9).w, place(9).h), (px(332.0), px(100.0)));
            // The words wrap, the button lies in the middle of them at the right end.
            let (words, button) = (place(10), place(11));
            assert!(words.h > button.h && (words.center().1 - button.center().1).abs() <= 1.0);
            assert!(button.x + button.w == px(332.0) && words.x + words.w <= button.x - px(15.0));
            assert_eq!(height, words.y + words.h);
        }
    }

    #[test]
    fn tab_goes_through_everything_and_comes_round() {
        let mut test = form(controls());
        let mut seen = vec![];
        for _ in 0..6 {
            assert_eq!(test.form.key(VK_TAB, false), (true, None));
            seen.push(test.form.focus().unwrap().0);
        }
        assert_eq!(seen, [2, 3, 4, 5, 7, 2]);
        test.form.key(VK_TAB, true);
        assert_eq!(test.form.focus().unwrap().0, 7);
        test.form.leave();
        assert!(test.form.tab(true) && test.form.focus().unwrap().0 == 7 && !test.form.tab(false) && test.form.focus().is_none());
        assert_eq!(form(vec![controls().remove(0)]).form.key(VK_TAB, false), (false, None));
    }

    #[test]
    fn space_and_enter() {
        let mut test = form(controls());
        assert_eq!(test.form.key(VK_SPACE, false), (false, None)); // nothing has the focus
        test.press(VK_TAB);
        assert_eq!(test.form.key(VK_RETURN, false), (false, None));
        assert_eq!((test.press(VK_SPACE), test.press(VK_SPACE)), (Some(Change::Switched(2, true)), Some(Change::Switched(2, false))));
        test.press(VK_TAB);
        assert_eq!(test.press(VK_SPACE), None); // chosen already
        test.press(VK_TAB);
        assert_eq!(test.press(VK_SPACE), Some(Change::Chosen(4)));
        assert_eq!(test.form.parts((0.0, 0.0)).iter().map(|p| p.checked).collect::<Vec<_>>(), [false, false, false, true, false, true, false]);
        test.press(VK_TAB);
        assert_eq!((test.form.key(VK_SPACE, false), test.form.key(VK_RETURN, false)), ((false, None), (false, None))); // a slider
        test.press(VK_TAB);
        assert_eq!((test.press(VK_SPACE), test.press(VK_RETURN)), (Some(Change::Pressed(7)), Some(Change::Pressed(7))));
    }

    #[test]
    fn keys_move_a_slider_up_to_its_ends() {
        let mut test = form(vec![control(5, SLIDER)]);
        test.press(VK_TAB);
        let moved = |v| Some(Change::Moved(5, v));
        for (key, value) in [(VK_LEFT, 48.0), (VK_DOWN, 46.0), (VK_RIGHT, 48.0), (VK_UP, 50.0), (VK_PRIOR, 65.0), (VK_NEXT, 50.0), (VK_END, 100.0)] {
            assert_eq!(test.press(key), moved(value));
        }
        for key in [VK_RIGHT, VK_UP, VK_PRIOR, VK_END] {
            assert_eq!(test.form.key(key, false), (true, None));
        }
        assert_eq!((test.press(VK_NEXT), test.press(VK_PRIOR), test.press(VK_HOME)), (moved(85.0), moved(100.0), moved(0.0)));
        for key in [VK_LEFT, VK_DOWN, VK_NEXT, VK_HOME] {
            assert_eq!(test.form.key(key, false), (true, None));
        }
        assert_eq!((test.press(VK_RIGHT), test.press(VK_NEXT)), (moved(2.0), moved(0.0)));
        assert_eq!(test.form.key(VK_A, false), (false, None));
    }

    #[test]
    fn the_mouse_moves_a_slider() {
        let mut test = form(vec![control(5, SLIDER)]);
        let Rect { x, w, .. } = test.form.place(5).unwrap(); // the knob moves from x + 12 to x + w - 12
        let (y, at) = (20.0, |v: f32| x + 12.0 + (w - 24.0) * v);
        assert_eq!(test.form.mouse_down(at(0.25), y), Some(Change::Moved(5, 25.0)));
        assert_eq!(test.form.mouse_move(at(0.75), -300.0, true), Some(Change::Moved(5, 75.0)));
        assert_eq!(test.form.mouse_move(5000.0, y, true), Some(Change::Moved(5, 100.0)));
        assert_eq!(test.form.mouse_move(6000.0, y, true), None);
        assert_eq!(test.form.mouse_up(6000.0, y), None);
        assert_eq!(test.form.mouse_move(at(0.5), y, false), None);
        // Taken off its middle the knob does not jump.
        assert_eq!(test.form.mouse_down(at(1.0) - 9.0, y), None);
        assert_eq!(test.form.mouse_move(at(0.5) - 9.0, y, true), Some(Change::Moved(5, 50.0)));
        // Filling anew, as every move of it does, does not end the drag; letting go out of sight does.
        test.fill(vec![control(5, SLIDER)]);
        assert_eq!(test.form.mouse_move(at(0.25) - 9.0, y, true), Some(Change::Moved(5, 25.0)));
        assert_eq!(test.form.mouse_move(at(0.5), y, false), None);
        assert_eq!(test.form.mouse_move(at(0.6), y, true), None);
    }

    #[test]
    fn clicks_count_when_the_button_is_let_go() {
        let mut test = form(controls());
        assert_eq!(test.click(2), Some(Change::Switched(2, true)));
        assert_eq!(test.form.focus().unwrap().0, 2);
        assert_eq!((test.click(4), test.click(4), test.click(7)), (Some(Change::Chosen(4)), None, Some(Change::Pressed(7))));
        let (x, y) = test.form.place(7).unwrap().center();
        test.form.mouse_down(x, y);
        assert_eq!(test.form.mouse_move(-1.0, -1.0, true), None);
        assert_eq!((test.form.mouse_up(-1.0, -1.0), test.form.mouse_up(x, y)), (None, None));
    }

    #[test]
    fn a_disabled_control_takes_nothing() {
        let mut test = form(controls());
        assert_eq!(test.click(6), None);
        assert!(test.form.focus().is_none() && test.form.act(5).is_none() && test.form.looks() == [None; 3]);
        // One that is disabled while it has the focus gets it back later.
        test.click(2);
        let mut locked = controls();
        locked[1].enabled = false;
        test.fill(locked);
        assert_eq!((test.form.focus(), test.form.key(VK_SPACE, false)), (None, (false, None)));
        test.fill(controls());
        assert_eq!(test.form.focus().unwrap().0, 2);
        // One that is gone does not.
        test.fill(vec![control(9, BUTTON)]);
        test.fill(controls());
        assert!(test.form.focus().is_none());
    }

    #[test]
    fn a_refused_switch_springs_back() {
        let mut test = form(controls());
        assert!(!test.form.step(0.0));
        test.click(2);
        assert!(test.form.step(0.1));
        let (knob, green) = test.form.shown(2, true);
        assert!((knob - 0.838).abs() < 0.001 && (green - 0.5).abs() < 0.001);
        test.fill(controls()); // it is still off
        assert_eq!(test.form.shown(2, false), (knob, green)); // from where it was
        assert!(test.form.step(0.2) && !test.form.step(0.1));
        assert_eq!(test.form.shown(2, false), (0.0, 0.0));
        // What appears for the first time, or stays as it is, does not move.
        test.fill(vec![control(8, ON)]);
        test.fill(vec![control(8, ON)]);
        assert!(!test.form.step(0.0));
    }

    #[test]
    fn screen_readers_see_names_and_states() {
        let mut all = controls();
        all.insert(0, control(9, Kind::Space { height: 100.0 }));
        all.push(Control { text: String::new(), ..all[1].clone() }); // an empty text is not there
        let mut test = form(all);
        let parts = test.form.parts((1000.0, 500.0));
        let seen: Vec<_> = parts.iter().map(|p| (p.role, p.checked, p.enabled, p.value.as_str())).collect();
        assert_eq!(seen, [
            (Role::Text, false, true, ""), (Role::Switch, false, true, ""), (Role::Choice, true, true, ""), (Role::Choice, false, true, ""),
            (Role::Slider, false, true, "50"), (Role::Switch, true, false, ""), (Role::Button, false, true, ""),
        ]);
        let place = test.form.place(2).unwrap();
        assert_eq!((parts[1].area.left, parts[1].area.top, parts[1].name.as_str()), (1000 + place.x as i32, 500 + place.y as i32, "№ 2"));
        assert_eq!((test.form.part_of(5), test.form.part_of(9)), (Some(4), None));
        assert_eq!((test.form.act(1), test.form.act(0), test.form.act(4), test.form.act(99)), (Some(Change::Switched(2, true)), None, None, None));
        assert_eq!((test.form.set(4, " 12,5 "), test.form.set(4, "900")), (Some(Change::Moved(5, 12.5)), Some(Change::Moved(5, 100.0))));
        assert_eq!((test.form.set(4, "NaN"), test.form.set(4, "many"), test.form.set(1, "1")), (None, None, None));
    }
}
