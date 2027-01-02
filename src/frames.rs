//! The picture of a panel, one frame at a time (SPEC 15.5 to 15.7). No window here.
//!
//! The buffers of one panel take 2 to 5 MB. A widget at rest needs none of them: drop them and make them again when it is touched.

use std::f32::consts::PI;
use std::rc::Rc;

use windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED;
use windows::Win32::Graphics::DirectWrite::IDWriteTextLayout;
use windows::core::{Interface, Result};

use crate::contents::{Contents, Entry, Plan, RADIUS, empty_width};
use crate::gfx::{Canvas, Dib, Gfx, Picture, Rect, Sprite, TextStyle, argb, measure};
use crate::glass::{self, Pane};
use crate::grid::Grid;

/// What an empty folder says.
pub fn empty_words(widget: bool) -> &'static str {
    if widget { "This folder is empty. Drag shortcuts or files here." } else { "This folder is empty. Drag shortcuts onto its icon on the desktop." }
}

fn title_text(gfx: &Gfx, name: &str, width: f32, scale: f32) -> Result<IDWriteTextLayout> {
    gfx.text(name, TextStyle { size: 17.0 * scale, weight: 600, centered: true, wrap: false }, width, 40.0 * scale)
}

fn empty_text(gfx: &Gfx, widget: bool, width: f32, scale: f32) -> Result<IDWriteTextLayout> {
    gfx.text(empty_words(widget), TextStyle { size: 13.0 * scale, weight: 400, centered: true, wrap: true }, width, 200.0 * scale)
}

/// The [`Plan`] with the texts measured.
pub fn plan(gfx: &Gfx, contents: &Contents, grid: Option<Grid>, scale: f32) -> Result<Plan> {
    let width = empty_width(contents.entries.len(), grid, scale);
    let title = measure(&title_text(gfx, &contents.name(), width, scale)?)?.1;
    let empty = measure(&empty_text(gfx, contents.widget, width, scale)?)?.1;
    Ok(Plan::new(contents, grid, title, empty, scale))
}

/// An icon under the mouse: a light field fades in behind it, and it gives way when it is pressed.
#[derive(Clone, Copy, Debug)]
pub struct Touch {
    pub entry: usize,
    /// 0..1.
    field: f32,
    size: f32,
    /// Growing back after a press: from which size, and for how many seconds already.
    back: (f32, f32),
}

impl Touch {
    pub fn new(entry: usize) -> Self {
        Self { entry, field: 0.0, size: 1.0, back: (1.0, 0.0) }
    }

    /// True while it still moves.
    pub fn step(&mut self, hovered: bool, pressed: bool, seconds: f32) -> bool {
        self.field = (self.field + if hovered { seconds / 0.12 } else { -seconds / 0.25 }).clamp(0.0, 1.0);
        if pressed {
            self.size = (self.size - seconds).max(0.9); // a tenth in a tenth of a second
            self.back = (self.size, 0.0);
        } else if self.size != 1.0 {
            self.back.1 += seconds;
            let t = (self.back.1 / 0.3).min(1.0);
            self.size = if t < 1.0 { self.back.0 + (1.0 - self.back.0) * swing(t) } else { 1.0 };
        }
        self.field != hovered as u8 as f32 || self.size != if pressed { 0.9 } else { 1.0 }
    }

    /// Whether nothing is seen of it any more.
    pub fn is_over(&self) -> bool {
        self.field == 0.0 && self.size == 1.0
    }
}

/// WPF's BackEase with an amplitude of 0.6, easing out: goes a little beyond 1 and comes back.
fn swing(t: f32) -> f32 {
    let t = 1.0 - t;
    1.0 - (t * t * t - 0.6 * t * (PI * t).sin())
}

/// What changes from frame to frame.
#[derive(Clone, Debug, Default)]
pub struct View {
    /// 0 for the desktop icon and 1 for the open panel; the spring goes a little beyond.
    pub progress: f32,
    /// Where the motion starts, in window coordinates.
    pub icon: Rect,
    pub scrolled: f32,
    pub touches: Vec<Touch>,
    /// Chosen with the keyboard.
    pub focus: Option<usize>,
    /// Being dragged out, or on their way here: their cells are empty.
    pub away: Vec<usize>,
    /// From the [`Former`] size (0) to the plan (1). Nothing without a former one.
    pub change: f32,
}

/// What a panel looked like before it got another size, in the same window as the new plan.
#[derive(Clone)]
pub struct Former {
    pub glass: Rect,
    pub shown: Rect,
    pub title: Rect,
    /// Whether it had its name on it.
    pub titled: bool,
    /// Where each entry was. None for what is new.
    pub cells: Vec<Option<Rect>>,
}

impl Former {
    /// Where everything is seen between it and a plan.
    pub fn toward(&self, plan: &Plan, t: f32) -> Former {
        let cells = self.cells.iter().zip(&plan.cells).map(|(from, to)| Some(from.map_or(*to, |from| from.between(*to, t))));
        Former { glass: self.glass.between(plan.glass, t), shown: self.shown.between(plan.shown, t), title: self.title.between(plan.title, t), titled: true, cells: cells.collect() }
    }
}

pub struct PanelFrames {
    gfx: Rc<Gfx>,
    contents: Rc<Contents>,
    plan: Rc<Plan>,
    scale: f32,
    // Drawn once and then only moved and scaled as pictures; each cell when it is first seen.
    texts: Option<Sprite>,
    cells: Vec<Option<Sprite>>,
    canvas: Canvas,
    dib: Dib,
    behind: Picture,
    glass: Picture,
    painted: Option<Rect>, // where the pane was when its glass was painted
    bright: bool,
    former: Option<Former>,
}

impl PanelFrames {
    /// `behind` is the screen under the window and has its size.
    pub fn new(gfx: Rc<Gfx>, contents: Rc<Contents>, plan: Rc<Plan>, behind: Picture, scale: f32) -> Result<PanelFrames> {
        let (width, height) = (plan.width as usize, plan.height as usize);
        assert!((behind.width, behind.height) == (width, height));
        let cells = contents.entries.iter().map(|_| None).collect();
        let (canvas, dib) = (gfx.canvas(width, height)?, Dib::new(width, height)?);
        let bright = is_bright(&behind);
        Ok(PanelFrames { gfx, contents, plan, scale, texts: None, cells, canvas, dib, glass: behind.clone(), behind, painted: None, bright, former: None })
    }

    /// Goes from one look to another in the same window, see [`View::change`]. The cells of the plan are those of the entries.
    pub fn change(&mut self, former: Former, plan: Rc<Plan>) {
        assert!((plan.width, plan.height) == (self.plan.width, self.plan.height));
        if plan.title != self.plan.title || plan.shown.y != self.plan.shown.y {
            self.texts = None;
        }
        (self.former, self.plan) = (Some(former), plan);
    }

    /// Whether these are the pictures of that.
    pub fn are_of(&self, contents: &Rc<Contents>, plan: &Rc<Plan>) -> bool {
        Rc::ptr_eq(&self.contents, contents) && Rc::ptr_eq(&self.plan, plan)
    }

    /// Another picture under the window, which has moved.
    pub fn set_behind(&mut self, behind: Picture) {
        assert!((behind.width, behind.height) == (self.glass.width, self.glass.height));
        let bright = is_bright(&behind);
        if bright != self.bright {
            self.bright = bright;
            self.texts = None;
            self.cells.iter_mut().for_each(|c| *c = None);
        }
        self.behind = behind;
        self.painted = None;
    }

    /// For the frames of other contents in the same window.
    pub fn into_behind(self) -> Picture {
        self.behind
    }

    /// The picture for the layered window, without [`opacity`].
    pub fn frame(&mut self, view: &View) -> Result<&mut Dib> {
        let now = self.former.as_ref().map(|former| former.toward(&self.plan, view.change));
        let (whole, shown) = now.as_ref().map_or((self.plan.glass, self.plan.shown), |now| (now.glass, now.shown));
        let (s, progress) = (self.scale, view.progress.max(0.0));
        let rect = if progress == 1.0 { whole } else { view.icon.between(whole, progress) };
        if self.painted != Some(rect) {
            let start = view.icon.w * 0.27;
            let radius = start + (RADIUS * s - start) * progress;
            Pane { rect, radius, tint: tint(self.contents.density, self.bright), scale: s }.paint(&self.behind, &mut self.glass);
            self.painted = Some(rect);
        }

        let seen: Vec<_> = (0..self.cells.len())
            .map(|i| (i, now.as_ref().and_then(|now| now.cells[i]).unwrap_or(self.plan.cells[i]).offset(0.0, -view.scrolled)))
            .filter(|(_, cell)| cell.y < shown.y + shown.h && cell.y + cell.h > shown.y)
            .collect();
        for (i, _) in &seen {
            if self.cells[*i].is_none() {
                let picture = cell_picture(&self.gfx, &self.contents.entries[*i], &self.plan, s, self.bright)?;
                self.cells[*i] = Some(self.canvas.sprite(picture)?);
            }
        }
        if self.texts.is_none() {
            self.texts = Some(self.canvas.sprite(texts_picture(&self.gfx, &self.contents, &self.plan, s, self.bright)?)?);
        }

        // The items travel with the glass: same centre, same relative size.
        let zoom = rect.w / whole.w;
        let ((x, y), (from_x, from_y)) = (rect.center(), whole.center());
        let moved = |r: Rect| Rect::new(x + (r.x - from_x) * zoom, y + (r.y - from_y) * zoom, r.w * zoom, r.h * zoom);
        let opacity = ((progress - 0.03) / 0.4).clamp(0.0, 1.0);
        let margin = margin(s);
        // The name goes along, or appears if it was hidden; so does what is new.
        let grown = |is_there: bool| if is_there { 1.0 } else { view.change.clamp(0.0, 1.0) };
        let (texts_by, texts_seen) = now.as_ref().zip(self.former.as_ref()).map_or(((0.0, 0.0), 1.0), |(now, former)| {
            let (at, to) = (now.title.center(), self.plan.title.center());
            ((at.0 - to.0, at.1 - to.1), grown(former.titled))
        });
        let is_old = |i: usize| self.former.as_ref().is_none_or(|former| former.cells[i].is_some());
        self.canvas.draw(|c| {
            c.place(&self.glass)?;
            if let Some(texts) = &self.texts {
                c.image(texts, moved(Rect::new(texts_by.0, texts_by.1, self.plan.width as f32, self.texts_height())), opacity * texts_seen)?;
            }
            clipped(c, moved(shown), || {
                for (i, cell) in seen.iter().filter(|(i, _)| !view.away.contains(i)) {
                    let seen = grown(is_old(*i));
                    let mut touch = view.touches.iter().find(|t| t.entry == *i).copied().unwrap_or(Touch::new(*i));
                    touch.size *= 0.5 + 0.5 * seen;
                    let pressed = |r: Rect| {
                        let (px, py) = (cell.x + cell.w * 0.5, cell.y + cell.h * 0.4);
                        Rect::new(px + (r.x - px) * touch.size, py + (r.y - py) * touch.size, r.w * touch.size, r.h * touch.size)
                    };
                    let focused = view.focus == Some(*i);
                    let (field, radius) = (if focused { 1.0 } else { touch.field }, 16.0 * s * zoom * touch.size);
                    if field > 0.0 {
                        c.fill(&self.gfx.rounded(moved(pressed(*cell)), radius)?.cast()?, &c.solid(argb(0x38 as f32 * field * opacity, 0xFFFFFF))?);
                    }
                    if focused {
                        let line = self.gfx.rounded(moved(pressed(cell.inflate(-2.0 * s))), radius - 2.0 * s)?;
                        c.stroke(&line.cast()?, &c.solid(argb(0xC0 as f32 * opacity, if self.bright { 0 } else { 0xFFFFFF }))?, 1.5 * s);
                    }
                    if let Some(sprite) = &self.cells[*i] {
                        c.image(sprite, moved(pressed(cell.inflate(margin))), opacity * seen)?;
                    }
                }
                Ok(())
            })
        })?;
        self.canvas.copy_to(&mut self.dib)?;
        Ok(&mut self.dib)
    }

    fn texts_height(&self) -> f32 {
        texts_height(&self.contents, &self.plan)
    }
}

/// Of the whole window: it melts out of the icon and back into it.
pub fn opacity(progress: f32) -> f32 {
    (progress / 0.12).clamp(0.0, 1.0)
}

/// The glass is nearly clear, so the text follows the picture behind it rather than the Windows theme.
fn is_bright(behind: &Picture) -> bool {
    glass::brightness(&behind.pixels) > 0.6
}

/// From almost nothing to almost solid.
pub(crate) fn tint(density: f64, bright: bool) -> u32 {
    let veil = (8.0 + 190.0 * density * density) as u8 as f32;
    if bright { argb((veil * 1.25).min(255.0), 0xFFFFFF) } else { argb(veil, 0) }
}

/// Around the picture of a cell, for the halo of its label.
fn margin(scale: f32) -> f32 {
    (5.0 * scale).ceil()
}

fn clipped(c: &Canvas, area: Rect, paint: impl FnOnce() -> Result<()>) -> Result<()> {
    let area = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F { left: area.x, top: area.y, right: area.x + area.w, bottom: area.y + area.h };
    unsafe {
        c.target.PushAxisAlignedClip(&area, D2D1_ANTIALIAS_MODE_ALIASED);
        let painted = paint();
        c.target.PopAxisAlignedClip();
        painted
    }
}

/// Texts with a halo of the opposite colour.
pub(crate) fn with_halo(gfx: &Gfx, width: usize, height: usize, scale: f32, bright: bool, paint: impl FnOnce(&Canvas, u32) -> Result<()>) -> Result<Picture> {
    let (ink, halo) = if bright { (0xFF000000, 0xFFFFFF) } else { (0xFFFFFFFF, 0) };
    let canvas = gfx.canvas(width, height)?;
    canvas.draw(|c| paint(c, ink))?;
    let texts = canvas.picture()?;
    let shadow = texts.shadow(halo, 5.0 / 3.0 * scale, 0.9);
    canvas.draw(|c| {
        c.place(&shadow)?;
        c.place(&texts)
    })?;
    canvas.picture()
}

/// Down to the first row, or to the end if there is none.
fn texts_height(contents: &Contents, plan: &Plan) -> f32 {
    if contents.entries.is_empty() { plan.height as f32 } else { plan.shown.y }
}

/// The name, and what an empty folder says.
fn texts_picture(gfx: &Gfx, contents: &Contents, plan: &Plan, s: f32, bright: bool) -> Result<Picture> {
    with_halo(gfx, plan.width as usize, texts_height(contents, plan) as usize, s, bright, |c, ink| {
        if let Some(title) = &contents.title {
            c.text(&title_text(gfx, title, plan.title.w, s)?, plan.title.x, plan.title.y, ink)?;
        }
        if contents.entries.is_empty() {
            c.text(&empty_text(gfx, contents.widget, plan.empty.w, s)?, plan.empty.x, plan.empty.y, ink)?;
        }
        Ok(())
    })
}

/// One icon with its label, and the margin around.
fn cell_picture(gfx: &Gfx, entry: &Entry, plan: &Plan, s: f32, bright: bool) -> Result<Picture> {
    let (cell, m) = (plan.cells[0], margin(s));
    let (width, height) = ((cell.w + 2.0 * m) as usize, (cell.h + 2.0 * m) as usize);
    let label = match plan.label {
        Some(l) => Some(with_halo(gfx, width, height, s, bright, |c, ink| {
            let text = gfx.text(&entry.name, TextStyle { size: 12.0 * s, weight: 400, centered: true, wrap: true }, l.w, l.h)?;
            c.text(&text, m + l.x, m + l.y, ink)
        })?),
        None => None,
    };
    let canvas = gfx.canvas(width, height)?;
    canvas.draw(|c| {
        if let Some(label) = &label {
            c.place(label)?;
        }
        if let Some(picture) = &entry.picture {
            let to = fit(picture, plan.icon.offset(m, m));
            // It stands still, so averaging is sharper than the halvings of a sprite.
            let (w, h) = (to.w as usize, to.h as usize);
            let small = if w < picture.width && h < picture.height { picture.shrunk(w, h) } else { picture.clone() };
            c.image(&c.sprite(small)?, to, 1.0)?;
        }
        Ok(())
    })?;
    canvas.picture()
}

/// The picture as large as possible in the middle of an area, on whole pixels. Thumbnails are rarely square.
fn fit(picture: &Picture, area: Rect) -> Rect {
    let (width, height) = (picture.width as f32, picture.height as f32);
    let by = (area.w / width).min(area.h / height);
    let (w, h) = ((width * by).round().max(1.0), (height * by).round().max(1.0));
    Rect::new(area.x + ((area.w - w) / 2.0).round(), area.y + ((area.h - h) / 2.0).round(), w, h)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::contents::made_up;
    use crate::shell::Com;
    use std::path::PathBuf;
    use windows::Win32::Foundation::{POINT, SIZE};

    /// A gradient from dark blue to `light`, with a few lines that show how the glass bends them.
    pub fn scene(width: usize, height: usize, light: u8) -> Picture {
        let mut picture = Picture::new(width, height);
        for (i, pixel) in picture.pixels.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % width, i / width);
            let t = (x + y) as f32 / (width + height) as f32;
            let line = (x + 2 * y) % 90 < 3;
            let mix = |a: f32| if line { 235 } else { (a + (light as f32 - a) * t) as u8 };
            pixel.copy_from_slice(&[mix(120.0f32.max(light as f32 - 40.0)), mix(light as f32 * 0.6), mix(light as f32 * 0.4), 255]);
        }
        picture
    }

    /// Kept as a file only if WIND_IOS_PICTURES names a folder.
    pub fn keep(gfx: &Gfx, name: &str, picture: &Picture) {
        if let Ok(folder) = std::env::var("WIND_IOS_PICTURES") {
            std::fs::write(PathBuf::from(folder).join(format!("p4-{name}.png")), gfx.png(picture).unwrap()).unwrap();
        }
    }

    fn picture(dib: &mut Dib) -> Picture {
        Picture { width: dib.width, height: dib.height, pixels: dib.pixels().to_vec() }
    }

    fn filled(count: usize, title: Option<&str>, large: bool) -> Contents {
        let mut contents = made_up(count, title.is_some(), large);
        contents.folder = title.unwrap_or("Folder").into();
        contents.title = title.map(Into::into);
        for (i, entry) in contents.entries.iter_mut().enumerate() {
            let pixel = [40 + 20 * (i % 9) as u8, 90, 240 - 20 * (i % 9) as u8, 255];
            entry.picture = Some(Picture { width: 72, height: 72, pixels: pixel.repeat(72 * 72) });
        }
        contents
    }

    fn frames(gfx: &Rc<Gfx>, contents: Contents, grid: Option<Grid>, light: u8, scale: f32) -> PanelFrames {
        let plan = plan(gfx, &contents, grid, scale).unwrap();
        let behind = scene(plan.width as usize, plan.height as usize, light);
        PanelFrames::new(gfx.clone(), Rc::new(contents), Rc::new(plan), behind, scale).unwrap()
    }

    /// Between two sizes it begins as the former and ends as the new one, to the pixel.
    #[test]
    fn a_change_of_size_leaves_no_jump() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let grid = Some(Grid { size: 72, step: POINT { x: 100, y: 100 }, screen: SIZE { cx: 2560, cy: 1440 } });
        let view = |change| View { progress: 1.0, change, ..View::default() };
        for (small, large) in [(6, 7), (9, 10)] {
            let (less, more) = (filled(small, Some("Games"), true), filled(large, Some("Games"), true));
            let (from, to) = (plan(&gfx, &less, grid, 1.0).unwrap(), plan(&gfx, &more, grid, 1.0).unwrap());
            let behind = scene(to.width as usize, to.height as usize, 90);
            let former = Former { glass: from.glass, shown: from.shown, title: from.title, titled: true, cells: (0..large).map(|i| from.cells.get(i).copied()).collect() };
            let still = |contents: Contents, plan: Plan| {
                let plan = Plan { width: to.width, height: to.height, ..plan };
                picture(PanelFrames::new(gfx.clone(), Rc::new(contents), Rc::new(plan), behind.clone(), 1.0).unwrap().frame(&view(1.0)).unwrap())
            };
            let (first, last) = (still(less, from.clone()), still(more.clone(), to.clone()));
            let mut frames = PanelFrames::new(gfx.clone(), Rc::new(more), Rc::new(to.clone()), behind.clone(), 1.0).unwrap();
            frames.change(former, Rc::new(to.clone()));
            let mut at = |change| picture(frames.frame(&view(change)).unwrap());
            let apart = |a: &Picture, b: &Picture| a.pixels.iter().zip(&b.pixels).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            keep(&gfx, &format!("change-{large}"), &at(0.5));
            let ends = (apart(&at(0.0), &first), apart(&at(1.0), &last));
            assert!(ends.0 <= 2 && ends.1 <= 2 && apart(&first, &last) > 50, "{large}: {ends:?}");
        }
    }

    /// To be looked at; what is checked is only that everything can be drawn, and that it differs where it should.
    #[test]
    fn every_kind_of_panel_can_be_drawn() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let grid = Some(Grid { size: 72, step: POINT { x: 100, y: 100 }, screen: SIZE { cx: 2560, cy: 1440 } });
        let open = View { progress: 1.0, ..View::default() };
        let draw = |name: &str, contents: Contents, grid, light, scale, view: &View| {
            let mut frames = frames(&gfx, contents, grid, light, scale);
            let drawn = picture(frames.frame(view).unwrap());
            keep(&gfx, name, &drawn);
            drawn
        };
        let empty = |widget| Contents { widget, ..filled(0, Some("New folder"), false) };
        assert!(draw("empty", empty(false), None, 90, 1.0, &open) != draw("empty-widget", empty(true), None, 90, 1.0, &open));
        let dark = draw("dark", filled(9, Some("Games"), false), None, 90, 1.0, &open);
        let bright = draw("bright", filled(9, Some("Games"), false), None, 250, 1.0, &open);
        assert!(dark != bright);
        draw("grid", filled(9, None, true), grid, 90, 1.0, &open);
        draw("grid-title", filled(4, Some("A very long name of a folder that does not fit"), true), grid, 90, 1.0, &open);
        draw("large", filled(9, None, true), None, 90, 1.5, &open);
        draw("scaled", filled(10, Some("Games and programs"), false), None, 90, 1.5, &open);

        let many = || filled(30, Some("Games"), false);
        let mut hovered = Touch::new(7);
        let mut pressed = Touch::new(8);
        assert!(hovered.step(true, false, 0.05) && pressed.step(true, true, 0.05));
        assert!(!hovered.step(true, false, 1.0) && !pressed.step(true, true, 1.0));
        let touched = View { scrolled: 60.0, touches: vec![hovered, pressed], focus: Some(12), ..open.clone() };
        let first = draw("scrolled", many(), None, 90, 1.0, &touched);
        assert!(first != draw("many", many(), None, 90, 1.0, &open));

        let icon = Rect::new(30.0, 40.0, 44.0, 44.0);
        for (name, progress) in [("opening-1", 0.1), ("opening-2", 0.4), ("opening-3", 0.8), ("opening-4", 1.04)] {
            draw(name, filled(9, Some("Games"), false), None, 90, 1.0, &View { progress, icon, ..View::default() });
        }
    }

    #[test]
    fn a_picture_that_goes_with_another_place_changes_the_ink() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let mut frames = frames(&gfx, filled(9, Some("Games"), false), None, 90, 1.0);
        let open = View { progress: 1.0, ..View::default() };
        let dark = picture(frames.frame(&open).unwrap());
        assert!(picture(frames.frame(&open).unwrap()) == dark); // nothing piles up
        frames.set_behind(scene(344, 397, 250));
        assert!(frames.bright && frames.cells.iter().all(|c| c.is_none()));
        assert!(picture(frames.frame(&open).unwrap()) != dark);
        frames.set_behind(scene(344, 397, 90));
        assert!(picture(frames.frame(&open).unwrap()) == dark);
        // Before it opens nothing of the items is seen, and a spring below 0 does no harm.
        let icon = Rect::new(100.0, 100.0, 44.0, 44.0);
        for progress in [0.0, -0.05] {
            assert!(frames.frame(&View { progress, icon, ..View::default() }).is_ok());
        }
        assert_eq!([opacity(-1.0), opacity(0.06), opacity(1.03)], [0.0, 0.5, 1.0]);
        assert_eq!([tint(0.5, false), tint(0.5, true), tint(1.0, true)], [0x37000000, 0x44FFFFFF, 0xF7FFFFFF]);
    }

    #[test]
    #[ignore = "measures"]
    fn how_long_a_frame_takes() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        for scale in [1.0, 1.5] {
            let start = std::time::Instant::now();
            let mut frames = frames(&gfx, filled(9, Some("Games"), false), None, 90, scale);
            let icon = Rect::new(150.0, 180.0, 44.0, 44.0);
            frames.frame(&View { progress: 0.01, icon, ..View::default() }).unwrap();
            println!("{scale}: the first frame {:?}", start.elapsed());
            for (what, still) in [("opening", false), ("at rest", true)] {
                let start = std::time::Instant::now();
                (0..60).for_each(|i| _ = frames.frame(&View { progress: if still { 1.0 } else { i as f32 / 59.0 }, icon, ..View::default() }).unwrap());
                println!("{scale}: {what} {:?} a frame", start.elapsed() / 60);
            }
        }
    }

    #[test]
    fn a_press_swings_back() {
        let mut touch = Touch::new(0);
        (0..12).for_each(|_| _ = touch.step(true, true, 1.0 / 60.0));
        assert_eq!((touch.size, touch.field), (0.9, 1.0));
        let mut most = 0f32;
        let mut frames = 0;
        while touch.step(false, false, 1.0 / 60.0) {
            most = most.max(touch.size);
            frames += 1;
        }
        assert!(touch.is_over() && most > 1.001 && most < 1.02 && (17..=20).contains(&frames), "{most} {frames}");
        assert!(swing(0.0).abs() < 1e-6 && swing(1.0) == 1.0);
    }

    #[test]
    fn pictures_that_are_not_square_keep_their_shape() {
        let area = Rect::new(10.0, 10.0, 48.0, 48.0);
        assert_eq!(fit(&Picture::new(96, 48), area), Rect::new(10.0, 22.0, 48.0, 24.0));
        assert_eq!(fit(&Picture::new(16, 16), area), area);
        assert_eq!(fit(&Picture::new(48, 1), area), Rect::new(10.0, 34.0, 48.0, 1.0));
    }
}
