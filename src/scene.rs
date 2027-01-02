//! The picture of the Now Playing widget, one frame at a time, and everything that moves in it (SPEC 30.2). No window here.
//!
//! It is drawn for hours on end, so whatever is costly is drawn once, when a track or the ground changes: each frame only moves pictures.

use std::rc::Rc;
use std::sync::Arc;

use windows::Win32::Graphics::Direct2D::{Common::*, D2D1_CAP_STYLE_ROUND, D2D1_LINE_JOIN_ROUND, D2D1_STROKE_STYLE_PROPERTIES};
use windows::Win32::Graphics::DirectWrite::IDWriteTextLayout;
use windows::core::{Interface, Result};
use windows_numerics::Vector2;

use crate::card::ease;
use crate::contents::{GAP, Plan, RADIUS, SPACE};
use crate::frames::{tint, with_halo};
use crate::gfx::{Canvas, Dib, Gfx, Picture, Rect, Sprite, TextStyle, argb, measure};
use crate::glass::{self, Pane};
use crate::grid::Grid;
use crate::media::{Cover, Track};
use crate::ui::Spring;

/// What it says without a player.
pub const NOTHING: &str = "Not Playing";

/// How many columns of icons it covers: as many as a folder may have.
pub const COLUMNS: std::ops::RangeInclusive<usize> = 3..=5;

/// Two rows of the grid, in units of 1/96 inch.
const HEIGHT: f32 = 194.0;
/// Three columns, where the cover lies above the line and the buttons, and as wide as it takes to have it beside them.
const NARROW: f32 = 294.0;
const WIDE: f32 = 390.0;

/// Where the widget is in its window: whole cells of the grid, and as wide as a folder with so many columns (SPEC 15.3).
pub fn plan(grid: Option<Grid>, columns: usize, scale: f32) -> Plan {
    let px = |units: f32| (units * scale).round();
    let (space, gap) = (px(SPACE), px(SPACE) - px(SPACE - GAP));
    let (w, h) = grid.map_or((columns as f32 * px(88.0) + 2.0 * (px(40.0) - space), px(HEIGHT)), |g| {
        // At least nine tenths of the height it is drawn for.
        let (step, row) = (g.step.x.max(16) as f32, g.step.y.max(16) as f32);
        (columns as f32 * step - 2.0 * gap, (0.9 * HEIGHT * scale / row).ceil() * row - 2.0 * gap)
    });
    let glass = Rect::new(space, space, w, h);
    Plan {
        width: (w + 2.0 * space) as i32, height: (h + 2.0 * space) as i32, glass, shown: if grid.is_some() { glass.inflate(gap) } else { glass },
        title: Rect::default(), empty: Rect::default(), cells: vec![], icon: Rect::default(), label: None, columns,
    }
}

/// What can be used.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Previous,
    Play,
    Next,
    Line,
    /// The right edge of the glass, which makes it wider or narrower.
    Edge,
}

const BUTTONS: [Part; 3] = [Part::Previous, Part::Play, Part::Next];

/// Where everything lies in the window.
struct Places {
    /// A unit in pixels: that of the screen, or a little more or less to fit into the cells.
    u: f32,
    cover: Rect,
    title: Rect,
    artist: Rect,
    bars: Rect,
    line: Rect,
    times: Rect,
    buttons: [(f32, f32); 3],
}

fn unit(glass: Rect) -> f32 {
    (glass.w / NARROW).min(glass.h / HEIGHT)
}

impl Places {
    /// For any width, as it changes softly. `still`: on whole pixels.
    fn new(g: Rect, u: f32, still: bool) -> Self {
        let fit = |v: f32| if still { v.round() } else { v };
        let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let step = |v: f32| ease(v.clamp(0.0, 1.0));
        let wide = step((g.w / u - NARROW - 4.0) / (WIDE - NARROW - 4.0));
        let top = g.y + fit((g.h - HEIGHT * u) / 2.0);
        let y = |units: f32| fit(top + units * u);
        let side = fit(mix(64.0, 162.0, wide) * u);
        let cover = Rect::new(g.x + fit(16.0 * u), top + fit(16.0 * u), side, side);
        let (right, below) = (fit(g.x + g.w - 18.0 * u), (cover.y + side - top) / u);
        // What the cover reaches down to gets out of its way.
        let beside = fit(cover.x + side + mix(13.0, 17.0, wide) * u);
        let row = |units: f32| { let left = fit(mix(g.x + 18.0 * u, beside, step((units - 6.0 - below) / -8.0))); (left, right - left) };
        let ((line, line_w), (keys, keys_w)) = (row(mix(100.0, 92.0, wide)), row(131.0));
        Self {
            u,
            cover,
            title: Rect::new(beside, y(mix(24.0, 21.0, wide)), right - beside - 30.0 * u, fit(24.0 * u)),
            artist: Rect::new(beside, y(mix(48.0, 45.0, wide)), right - beside, fit(20.0 * u)),
            bars: Rect::new(right - 20.0 * u, y(mix(24.0, 21.0, wide)) + 4.0 * u, 20.0 * u, 16.0 * u),
            line: Rect::new(line, y(mix(98.0, 92.0, wide)), line_w, fit(5.0 * u)),
            times: Rect::new(line, y(mix(109.0, 103.0, wide)), line_w, fit(16.0 * u)),
            buttons: [0.17, 0.5, 0.83].map(|x| (fit(keys + keys_w * x), y(151.0))),
        }
    }
}

// ---- colours

/// What a cover does to the glass and the bars.
#[derive(Clone, Debug, PartialEq)]
struct Colors {
    /// Its colours in four by four fields, B, G, R in 0..1.
    wash: [[f32; 3]; 16],
    /// The liveliest one.
    accent: [f32; 3],
}

fn light(c: [f32; 3]) -> f32 {
    0.114 * c[0] + 0.587 * c[1] + 0.299 * c[2]
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn packed(c: [f32; 3]) -> u32 {
    c.iter().rev().fold(0, |all, part| all << 8 | (part.clamp(0.0, 1.0) * 255.0 + 0.5) as u32)
}

impl Colors {
    fn of(cover: &Picture) -> Self {
        let read = |p: &[u8]| -> [f32; 3] { std::array::from_fn(|i| p[i] as f32 / 255.0) };
        let small = cover.shrunk(32.min(cover.width), 32.min(cover.height));
        // Colours of one kind together, the full and bright ones counting most.
        let mut kinds = [([0.0f32; 3], 0.0f32); 12];
        for c in small.pixels.chunks_exact(4).map(read) {
            let (most, least) = (c[0].max(c[1]).max(c[2]), c[0].min(c[1]).min(c[2]));
            let full = most - least;
            if full < 0.12 {
                continue;
            }
            let [b, g, r] = c;
            let hue = if most == r { (g - b) / full } else if most == g { 2.0 + (b - r) / full } else { 4.0 + (r - g) / full }.rem_euclid(6.0);
            let kind = &mut kinds[(hue * 2.0) as usize % 12];
            let weight = full * full;
            *kind = (std::array::from_fn(|i| kind.0[i] + c[i] * weight), kind.1 + weight);
        }
        let (sum, weight) = kinds.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap_or_default();
        let accent = if weight < 1.0 { [1.0; 3] } else { sum.map(|part| part / weight) };

        let fields = cover.shrunk(4.min(cover.width), 4.min(cover.height));
        let mut wash = [[0.5; 3]; 16];
        for (field, c) in wash.iter_mut().zip(fields.pixels.chunks_exact(4).map(read)) {
            // Averages are dull; and neither black nor white would look like glass.
            let lively = mix([light(c); 3], c, 1.5);
            let l = light(lively).max(0.01);
            *field = if l > 0.6 { lively.map(|part| part * 0.6 / l) } else { mix(lively, accent, ((0.22 - l) * 1.6).max(0.0)) }.map(|part| part.clamp(0.0, 1.0));
        }
        Self { wash, accent }
    }

    /// Lays them over a picture, `much` of them (0..1), without edges between the fields.
    fn lay(&self, picture: &mut Picture, rect: Rect, much: f32) {
        let cell = |v: f32| {
            let v = (v * 4.0 - 0.5).clamp(0.0, 3.0);
            let i = (v as usize).min(2);
            (i, ease(v - i as f32))
        };
        let across: Vec<_> = (0..picture.width).map(|x| cell((x as f32 - rect.x) / rect.w)).collect();
        for (y, row) in picture.pixels.chunks_exact_mut(across.len() * 4).enumerate() {
            let (above, t) = cell((y as f32 - rect.y) / rect.h);
            let line: [[f32; 3]; 4] = std::array::from_fn(|x| mix(self.wash[above * 4 + x], self.wash[above * 4 + 4 + x], t).map(|part| part * 255.0 * much + 0.5));
            for (pixel, (x, t)) in row.chunks_exact_mut(4).zip(&across) {
                let (a, b) = (&line[*x], &line[*x + 1]);
                for c in 0..3 {
                    pixel[c] = (pixel[c] as f32 * (1.0 - much) + a[c] + (b[c] - a[c]) * t) as i32 as u8;
                }
            }
        }
    }

    /// The accent, so that it can be seen on the glass.
    fn seen(&self, bright: bool) -> u32 {
        let l = light(self.accent);
        packed(if bright { mix(self.accent, [0.0; 3], ((l - 0.35) / l.max(0.01)).max(0.0)) } else { mix(self.accent, [1.0; 3], ((0.72 - l) / (1.0 - l).max(0.01)).max(0.0)) })
    }
}

// ---- pictures that are drawn once

/// One line of text, which runs if it is too long.
struct Line {
    /// With a margin for its halo.
    picture: Picture,
    sprite: Sprite,
    margin: f32,
    width: f32,
    /// Since it is there, in seconds.
    time: f32,
}

/// Before it runs, and between two rounds.
const WAIT: f32 = 2.5;

impl Line {
    fn new(gfx: &Gfx, canvas: &Canvas, text: &str, style: TextStyle, u: f32, bright: bool, opacity: f32) -> Result<Self> {
        // Whoever plays may call it anything.
        let text: String = text.chars().take(200).map(|c| if c.is_control() { ' ' } else { c }).collect();
        let layout = gfx.text(text.trim(), style, 1e5, 100.0 * u)?;
        let (width, height) = measure(&layout)?;
        let margin = (5.0 * u).ceil();
        let (wide, high) = ((width.min(8000.0) + 2.0 * margin).ceil() as usize, (height + 2.0 * margin).ceil() as usize);
        let mut picture = with_halo(gfx, wide, high, u, bright, |c, ink| c.text(&layout, margin, margin, ink))?;
        picture.pixels.iter_mut().for_each(|part| *part = (*part as f32 * opacity) as u8);
        Ok(Self { sprite: canvas.sprite(picture.clone())?, picture, margin, width: width.min(8000.0), time: 0.0 })
    }

    fn is_long(&self, room: f32) -> bool {
        self.width > room + 1.0
    }

    /// How far it has run, and when it has come round.
    fn run(&self, u: f32) -> (f32, f32) {
        const SLOW: f32 = 0.8; // to get going, and to stop
        let (way, speed) = (self.width + 48.0 * u, 32.0 * u);
        let end = way / speed + SLOW;
        let t = self.time - WAIT;
        let x = if t <= 0.0 {
            0.0
        } else if t < SLOW {
            speed * t * t / (2.0 * SLOW)
        } else if t < end - SLOW {
            speed * (t - SLOW / 2.0)
        } else {
            way - speed * (end - t).max(0.0).powi(2) / (2.0 * SLOW)
        };
        (x, WAIT + end)
    }

    /// False if it stands still. One that was running goes on to its beginning, even if nothing plays any more.
    fn step(&mut self, seconds: f32, room: f32, u: f32, playing: bool) -> bool {
        if !self.is_long(room) || !playing && self.time <= WAIT {
            return false;
        }
        self.time += seconds;
        if self.time >= self.run(u).1 {
            self.time = 0.0;
        }
        playing || self.time > WAIT
    }

    fn draw(&self, c: &Canvas, place: Rect, u: f32, opacity: f32) -> Result<()> {
        let at = Rect::new(place.x - self.margin, place.y - self.margin, self.picture.width as f32, self.picture.height as f32);
        if !self.is_long(place.w) {
            return c.image(&self.sprite, at, opacity);
        }
        // Cut out of the picture, with ends that fade.
        let mut cut = Picture::new((place.w + 2.0 * self.margin) as usize, self.picture.height);
        let (x, way, fade) = (self.run(u).0, self.width + 48.0 * u, 16.0 * u);
        let (wide, room) = (self.picture.width, cut.width as f32);
        let left = (x / fade).min(1.0).min((way - x) / fade).max(0.0);
        let columns: Vec<_> = (0..cut.width).map(|i| {
            let seen = ((room - self.margin - i as f32) / fade).clamp(0.0, 1.0).min(1.0 - left * (1.0 - ((i as f32 - self.margin) / fade).clamp(0.0, 1.0)));
            // This round or the next one: they never overlap.
            let from = if i as f32 + x < way - self.margin { i as f32 + x } else { i as f32 + x - way };
            (from.floor() as i32, from - from.floor(), seen)
        }).collect();
        for (row, from) in cut.pixels.chunks_exact_mut(room as usize * 4).zip(self.picture.pixels.chunks_exact(wide * 4)) {
            for (pixel, (at, part, seen)) in row.chunks_exact_mut(4).zip(&columns) {
                let read = |i: i32| usize::try_from(i).ok().filter(|i| *i < wide).map_or([0; 4], |i| [from[i * 4], from[i * 4 + 1], from[i * 4 + 2], from[i * 4 + 3]]);
                let (a, b) = (read(*at), read(at + 1));
                for i in 0..4 {
                    pixel[i] = ((a[i] as f32 * (1.0 - part) + b[i] as f32 * part) * seen) as u8;
                }
            }
        }
        let area = Rect::new(at.x, at.y, room, at.h);
        c.image(&c.sprite(cut)?, area, opacity)
    }
}

struct Words {
    title: Line,
    artist: Line,
}

/// Around a cover, for its shadow. All of it goes by the size of the cover, so that it can be drawn in another one while it grows.
const AROUND: f32 = 0.11;

/// Rounded, with its shadow. None is a note on grey.
fn cover_picture(gfx: &Gfx, cover: Option<&Cover>, side: f32) -> Result<Picture> {
    let (m, u) = ((side * AROUND).ceil(), side / 162.0);
    let size = (side + 2.0 * m) as usize;
    let canvas = gfx.canvas(size, size)?;
    let place = Rect::new(m, m, side, side);
    let shape = gfx.rounded(place, 20.0 * u)?.cast()?;
    canvas.draw(|c| Ok(c.fill(&shape, &c.solid(0xFF000000)?)))?;
    let shadow = canvas.picture()?.shadow(0, 5.0 * u, 0.38);
    canvas.draw(|c| {
        c.image(&c.sprite(shadow)?, Rect::new(0.0, 3.0 * u, size as f32, size as f32), 1.0)?;
        match cover {
            Some(Cover(cover)) => {
                let fine = if cover.width > side as usize { cover.shrunk(side as usize, side as usize) } else { cover.clone() };
                c.fill(&shape, &c.pattern(&fine, place)?);
            }
            None => {
                c.fill(&shape, &c.gradient(place, (0.0, 1.0), &[(0.0, 0xFF8E8E93), (1.0, 0xFF55555A)])?);
                let (white, v) = (c.solid(0xD8FFFFFF)?, u);
                let area = |x: f32, y: f32, w: f32, h: f32| Rect::new(m + x * v, m + y * v, w * v, h * v);
                // Two heads, two stems and the beam, in one shape: where they overlap nothing is lighter.
                let parts = [(area(47.0, 94.0, 25.0, 20.0), 10.0), (area(90.0, 86.0, 25.0, 20.0), 10.0), (area(66.0, 50.0, 6.0, 55.0), 2.0), (area(109.0, 43.0, 6.0, 54.0), 2.0)];
                let mut shapes = parts.iter().map(|(r, radius)| gfx.rounded(*r, radius * v)?.cast()).collect::<Result<Vec<_>>>()?;
                shapes.push(polygon(gfx, &[(66.0, 51.0), (115.0, 42.0), (115.0, 58.0), (66.0, 67.0)].map(|(x, y)| (m + x * v, m + y * v)))?);
                let shapes: Vec<_> = shapes.into_iter().map(Some).collect();
                c.fill(&unsafe { gfx.d2d.CreateGeometryGroup(D2D1_FILL_MODE_WINDING, &shapes)? }.cast()?, &white);
            }
        }
        Ok(c.stroke(&gfx.rounded(place.inflate(-0.5), 20.0 * u - 0.5)?.cast()?, &c.solid(0x24FFFFFF)?, 1.0))
    })?;
    canvas.picture()
}

fn polygon(gfx: &Gfx, points: &[(f32, f32)]) -> Result<windows::Win32::Graphics::Direct2D::ID2D1Geometry> {
    let points: Vec<_> = points.iter().map(|(x, y)| Vector2 { x: *x, y: *y }).collect();
    unsafe {
        let shape = gfx.d2d.CreatePathGeometry()?;
        let sink = shape.Open()?;
        sink.SetFillMode(D2D1_FILL_MODE_WINDING);
        sink.BeginFigure(points[0], D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLines(&points[1..]);
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
        shape.cast()
    }
}

/// The signs on the buttons, square and with a little room around.
struct Signs {
    play: Sprite,
    pause: Sprite,
    /// One of the two arrows of a button, to the left and to the right.
    arrows: [Sprite; 2],
}

/// Of the square they are drawn in.
const PLAY: f32 = 34.0;
const ARROW: f32 = 22.0;

impl Signs {
    fn new(gfx: &Gfx, canvas: &Canvas, u: f32, ink: u32) -> Result<Self> {
        let round = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, lineJoin: D2D1_LINE_JOIN_ROUND, ..Default::default() };
        let round = unsafe { gfx.d2d.CreateStrokeStyle(&round, None)? };
        let sign = |side: f32, paint: &dyn Fn(&Canvas) -> Result<()>| -> Result<Sprite> {
            let small = gfx.canvas((side * u).ceil() as usize, (side * u).ceil() as usize)?;
            small.draw(paint)?;
            canvas.sprite(small.picture()?)
        };
        // Drawn a little smaller, then around with a thick line: that rounds the corners.
        let arrow = |c: &Canvas, side: f32, wide: f32, high: f32, line: f32| -> Result<()> {
            let (x, y, w, h) = (side / 2.0 * u, side / 2.0 * u, (wide / 2.0 - line.abs() / 2.0) * u * line.signum(), (high / 2.0 - line.abs() / 2.0) * u);
            let shape = polygon(gfx, &[(x - w, y - h), (x + w, y), (x - w, y + h)])?;
            let brush = c.solid(ink)?;
            c.fill(&shape, &brush);
            unsafe { c.target.DrawGeometry(&shape, &brush, line.abs() * u, &round) };
            Ok(())
        };
        Ok(Self {
            play: sign(PLAY, &|c| arrow(c, PLAY, 25.0, 28.0, 4.0))?,
            pause: sign(PLAY, &|c| {
                for x in [6.0, 19.0] {
                    c.fill(&gfx.rounded(Rect::new(x * u, 4.0 * u, 9.0 * u, 26.0 * u), 2.6 * u)?.cast()?, &c.solid(ink)?);
                }
                Ok(())
            })?,
            arrows: [sign(ARROW, &|c| arrow(c, ARROW, 17.0, 18.0, -2.8))?, sign(ARROW, &|c| arrow(c, ARROW, 17.0, 18.0, 2.8))?],
        })
    }
}

/// `1:05`, or `1:02:05`.
pub fn clock(seconds: f64) -> String {
    let all = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (all / 3600, all / 60 % 60, all % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

// ---- the scene

/// How soon the next frame is needed.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub enum Pace {
    /// Nothing moves.
    Rest,
    /// Only what always moves while something plays: about 60 frames a second will do.
    Steady,
    Fast,
}

/// Something new comes in while the former goes out.
struct Turn<T> {
    now: T,
    former: Option<T>,
    /// From 0 to 1, and a little beyond.
    spring: Spring,
}

impl<T> Turn<T> {
    fn new(now: T) -> Self {
        Self { now, former: None, spring: Spring { at: 1.0, speed: 0.0 } }
    }

    fn turn(&mut self, new: T) {
        self.former = Some(std::mem::replace(&mut self.now, new));
        self.spring = Spring::default();
    }

    /// Whether it moves.
    fn step(&mut self, seconds: f32) -> bool {
        if self.former.is_none() && self.spring.at == 1.0 {
            return false;
        }
        self.spring.step(1.0, std::f32::consts::TAU / 0.5, 0.82, seconds);
        if (self.spring.at - 1.0).abs() < 0.002 && self.spring.speed.abs() < 0.02 || seconds > 1.0 {
            (self.former, self.spring) = (None, Spring { at: 1.0, speed: 0.0 });
        }
        true
    }
}

pub struct Scene {
    gfx: Rc<Gfx>,
    glass: Rect,
    places: Places,
    scale: f32,
    density: f64,
    canvas: Canvas,
    dib: Dib,

    track: Option<Track>,
    colors: Option<Colors>,
    /// Whether the glass and the bars take them on.
    colored: bool,
    /// The screen under the window, which has room for the widest one; only the part on the left is shown.
    behind: Picture,
    /// Something has changed that the glass is painted from.
    stale: bool,
    /// The width is another one than what is drawn once was drawn for.
    loose: bool,
    bright: bool,
    /// The glass as it is, and while it takes another colour what it was and will be, with 0..1 between.
    ground: Sprite,
    melting: Option<(Picture, Picture, f32)>,
    settled: Picture,
    cover: Turn<Sprite>,
    words: Turn<Words>,
    signs: Signs,
    times: [Option<(String, IDWriteTextLayout)>; 2],
    /// Where new things come from: 1 from the right, -1 from the left.
    way: f32,

    /// 1 while it plays.
    playing: Spring,
    /// The same without swinging over, for the sign and the bars.
    turned: f32,
    energy: f32,
    beat: f32,
    /// The place that is shown, 0..1, and whether there is one.
    place: f32,
    timed: f32,
    accent: [f32; 3],
    pressed: [f32; 3],
    fields: [f32; 3],
    skips: [f32; 3],
    thick: f32,
    grip: f32,

    /// Under the mouse; and held down by it.
    pub hovered: Option<Part>,
    pub held: Option<Part>,
    /// While the line is dragged: the place under the mouse, 0..1.
    pub sought: Option<f32>,
}

/// A value on its way to another one. Whether it was not there yet: then a frame is needed, also if no time has passed so far.
fn approach(value: &mut f32, target: f32, step: f32) -> bool {
    let is_on_its_way = *value != target;
    *value += (target - *value).clamp(-step, step);
    is_on_its_way
}

impl Scene {
    /// `behind` is the screen under the window, with room for the widest plan.
    pub fn new(gfx: Rc<Gfx>, glass: Rect, density: f64, colored: bool, track: Option<Track>, behind: Picture, scale: f32) -> Result<Self> {
        let (width, height) = (behind.width, behind.height);
        let places = Places::new(glass, unit(glass), true);
        let canvas = gfx.canvas(width, height)?;
        let colors = track.as_ref().and_then(|track| track.cover.as_ref()).map(|cover| Colors::of(&cover.0));
        let (settled, bright) = paint_glass(&behind, glass, scale, density, colors.as_ref().filter(|_| colored));
        let cover = canvas.sprite(cover_picture(&gfx, track.as_ref().and_then(|track| track.cover.as_deref()), places.cover.w)?)?;
        let words = words(&gfx, &canvas, track.as_ref(), places.u, bright)?;
        let playing = track.as_ref().is_some_and(|track| track.playing) as u8 as f32;
        let mut scene = Self {
            signs: Signs::new(&gfx, &canvas, places.u, ink(bright))?, ground: canvas.sprite(settled.clone())?, dib: Dib::new(width, height)?,
            gfx, glass, stale: false, loose: false, places, scale, density, canvas, track, colors, colored, behind, bright, settled, melting: None, cover: Turn::new(cover), words: Turn::new(words),
            times: [None, None], way: 1.0, playing: Spring { at: playing, speed: 0.0 }, turned: playing, energy: playing, beat: 0.0, place: 0.0, timed: 0.0, accent: [1.0; 3],
            pressed: [0.0; 3], fields: [0.0; 3], skips: [1.0; 3], thick: 0.0, grip: 0.0, hovered: None, held: None, sought: None,
        };
        (scene.place, scene.timed) = scene.told_place().map_or((0.0, 0.0), |place| (place, 1.0));
        scene.accent = scene.wanted_accent();
        Ok(scene)
    }

    pub fn track(&self) -> Option<&Track> {
        self.track.as_ref()
    }

    /// `previous`: the user goes back.
    pub fn set_track(&mut self, track: Option<Track>, previous: bool) -> Result<()> {
        let former = std::mem::replace(&mut self.track, track);
        let (now, former) = (self.track.as_ref(), former.as_ref());
        let way = if previous { -1.0 } else { 1.0 };
        let read = |track: Option<&Track>| track.map(|track| (track.title.clone(), track.artist.clone()));
        if read(now) != read(former) {
            self.way = way;
            self.words.turn(words(&self.gfx, &self.canvas, now, self.places.u, self.bright)?);
        }
        let cover = |track: Option<&Track>| track.and_then(|track| track.cover.clone());
        let (new, old): (Option<Arc<Cover>>, _) = (cover(now), cover(former));
        if new != old {
            self.way = way;
            let picture = cover_picture(&self.gfx, new.as_deref(), self.places.cover.w)?;
            self.cover.turn(self.canvas.sprite(picture)?);
            self.colors = new.map(|cover| Colors::of(&cover.0));
            self.melt()?;
        }
        Ok(())
    }

    /// Another picture under the window, which has moved, or on which something has.
    pub fn set_behind(&mut self, behind: Picture) {
        assert!((behind.width, behind.height) == (self.behind.width, self.behind.height));
        self.stale |= behind != self.behind;
        self.behind = behind;
    }

    /// Of the glass, in pixels. What is on it gives way at once, drawn as it is until [`Scene::settle`].
    pub fn set_width(&mut self, width: f32) {
        if self.glass.w != width {
            self.glass.w = width;
            self.places = Places::new(self.glass, self.places.u, false);
            (self.stale, self.loose) = (true, true);
        }
    }

    /// The width stays as it is now: everything is drawn once more in its true size.
    pub fn settle(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.loose) {
            return Ok(());
        }
        let u = unit(self.glass);
        let is_same = u == self.places.u;
        self.places = Places::new(self.glass, u, true);
        let cover = self.track.as_ref().and_then(|track| track.cover.clone());
        self.cover.now = self.canvas.sprite(cover_picture(&self.gfx, cover.as_deref(), self.places.cover.w)?)?;
        if !is_same {
            self.times = [None, None];
            self.draw_words()?;
        }
        Ok(())
    }

    /// Of the window that shows it.
    pub fn width(&self) -> i32 {
        self.settled.width as i32
    }

    fn paint(&mut self) -> Result<()> {
        self.melting = None;
        let (glass, bright) = self.new_glass();
        self.ground = self.canvas.sprite(glass.clone())?;
        self.settled = glass;
        self.set_bright(bright)
    }

    /// How dense the glass is, and whether it has the colours of the cover.
    pub fn set_look(&mut self, density: f64, colored: bool) -> Result<()> {
        if std::mem::replace(&mut self.density, density) != density || std::mem::replace(&mut self.colored, colored) != colored { self.melt() } else { Ok(()) }
    }

    fn new_glass(&self) -> (Picture, bool) {
        paint_glass(&self.behind, self.glass, self.scale, self.density, self.colors.as_ref().filter(|_| self.colored))
    }

    /// From the glass as it is seen now to one with the present colours.
    fn melt(&mut self) -> Result<()> {
        if self.stale {
            return Ok(()); // it is painted anew anyway
        }
        let now = self.melting.take().map_or_else(|| self.settled.clone(), |(from, to, t)| between(&from, &to, t));
        let (glass, bright) = self.new_glass();
        self.melting = Some((now, glass, 0.0));
        self.set_bright(bright)
    }

    fn set_bright(&mut self, bright: bool) -> Result<()> {
        if self.bright != bright {
            self.bright = bright;
            self.draw_words()?;
        }
        Ok(())
    }

    fn draw_words(&mut self) -> Result<()> {
        let time = (self.words.now.title.time, self.words.now.artist.time);
        self.words.now = words(&self.gfx, &self.canvas, self.track.as_ref(), self.places.u, self.bright)?;
        (self.words.now.title.time, self.words.now.artist.time) = time;
        self.signs = Signs::new(&self.gfx, &self.canvas, self.places.u, ink(self.bright))?;
        Ok(())
    }

    fn wanted_accent(&self) -> [f32; 3] {
        let color = self.colors.as_ref().filter(|_| self.colored).map_or(ink(self.bright), |colors| colors.seen(self.bright));
        [0, 8, 16].map(|shift| (color >> shift & 255) as f32 / 255.0)
    }

    /// 0..1; None if there is nothing to show.
    fn told_place(&self) -> Option<f32> {
        let track = self.track.as_ref()?;
        let line = track.timeline?;
        Some((line.now(track.playing) / line.length) as f32)
    }

    /// The button at a point of the window, or the line, with a little around them. Only what the player allows.
    pub fn hit(&self, x: f32, y: f32) -> Option<Part> {
        let (u, line) = (self.places.u, self.places.line);
        let button = BUTTONS.into_iter().zip(self.places.buttons).find(|(_, (cx, cy))| (x - cx).abs() < 24.0 * u && (y - cy).abs() < 22.0 * u);
        let on_line = || (line.x - 4.0 * u..line.x + line.w + 4.0 * u).contains(&x) && (y - line.center().1).abs() < 10.0 * u;
        let edge = self.glass.x + self.glass.w;
        let on_edge = || (edge - 9.0 * u..edge + 4.0 * u).contains(&x) && (self.glass.y..self.glass.y + self.glass.h).contains(&y);
        let part = button.map(|(part, _)| part).or_else(|| on_line().then_some(Part::Line)).filter(|part| self.allows(*part));
        part.or_else(|| on_edge().then_some(Part::Edge))
    }

    pub fn allows(&self, part: Part) -> bool {
        part == Part::Edge || self.track.as_ref().is_some_and(|track| match part {
            Part::Edge => true,
            Part::Previous => track.can.previous,
            Part::Play => track.can.play,
            Part::Next => track.can.next,
            Part::Line => track.can.seek && track.timeline.is_some(),
        })
    }

    /// For screen readers, in the window.
    pub fn area(&self, part: Part) -> Rect {
        let u = self.places.u;
        match part {
            Part::Line => self.places.line.inflate(6.0 * u),
            Part::Edge => Rect::new(self.glass.x + self.glass.w - 9.0 * u, self.glass.y, 9.0 * u, self.glass.h),
            button => {
                let (x, y) = self.places.buttons[button as usize];
                Rect::new(x - 22.0 * u, y - 22.0 * u, 44.0 * u, 44.0 * u)
            }
        }
    }

    pub fn words_area(&self) -> [Rect; 2] {
        [self.places.title, self.places.artist]
    }

    /// The place on the line, 0..1.
    pub fn along(&self, x: f32) -> f32 {
        ((x - self.places.line.x) / self.places.line.w).clamp(0.0, 1.0)
    }

    /// The arrows of a button move on.
    pub fn skip(&mut self, part: Part) {
        if let Part::Previous | Part::Next = part {
            self.skips[part as usize] = 0.0;
        }
    }

    /// Lets everything move on. Over a second it all arrives at once.
    pub fn step(&mut self, seconds: f32) -> Pace {
        let playing = self.track.as_ref().is_some_and(|track| track.playing);
        let target = playing as u8 as f32;
        let mut fast = false;

        if self.playing.at != target || self.playing.speed != 0.0 {
            self.playing.step(target, std::f32::consts::TAU / 0.55, 0.62, seconds.min(0.1));
            if seconds > 1.0 || (self.playing.at - target).abs() < 0.002 && self.playing.speed.abs() < 0.02 {
                self.playing = Spring { at: target, speed: 0.0 };
            }
            fast = true;
        }
        fast |= approach(&mut self.turned, target, seconds / 0.22);
        fast |= approach(&mut self.energy, target, seconds / 0.45);
        fast |= self.cover.step(seconds) | self.words.step(seconds);
        if let Some((_, _, t)) = &mut self.melting {
            fast |= *t < 1.0;
            *t += seconds / 0.7;
        }
        let accent = self.wanted_accent();
        (0..3).for_each(|i| fast |= approach(&mut self.accent[i], accent[i], seconds / 0.6));

        for (i, part) in BUTTONS.into_iter().enumerate() {
            let is_held = self.held == Some(part);
            let is_lit = self.allows(part) && (is_held || self.hovered == Some(part) && self.held.is_none());
            fast |= approach(&mut self.fields[i], is_lit as u8 as f32, seconds / if is_lit { 0.12 } else { 0.25 });
            fast |= approach(&mut self.pressed[i], (is_held && self.hovered == Some(part)) as u8 as f32, seconds / if is_held { 0.08 } else { 0.22 });
            fast |= approach(&mut self.skips[i], 1.0, seconds / 0.42);
        }
        let is_thick = self.sought.is_some() || self.hovered == Some(Part::Line) && self.held.is_none();
        fast |= approach(&mut self.thick, is_thick as u8 as f32, seconds / 0.16);

        let is_gripped = self.held == Some(Part::Edge) || self.hovered == Some(Part::Edge) && self.held.is_none();
        fast |= approach(&mut self.grip, is_gripped as u8 as f32, seconds / 0.16);

        let place = self.told_place();
        fast |= approach(&mut self.timed, place.is_some() as u8 as f32, seconds / 0.3);
        let wanted = self.sought.or(place).unwrap_or(0.0);
        let left = wanted - self.place;
        self.place = if seconds > 1.0 || left.abs() * self.places.line.w < 0.02 || self.sought.is_some() { wanted } else { self.place + left * (1.0 - (-seconds * 14.0).exp()) };
        fast |= left.abs() * self.places.line.w > 1.0;

        self.beat += seconds.min(1.0) * self.energy;
        let u = self.places.u;
        let Words { title, artist } = &mut self.words.now;
        let runs = title.step(seconds.min(0.1), self.places.title.w, u, playing) | artist.step(seconds.min(0.1), self.places.artist.w, u, playing);
        if fast || self.stale { Pace::Fast } else if playing || runs { Pace::Steady } else { Pace::Rest }
    }

    /// The picture for the layered window.
    pub fn draw(&mut self) -> Result<&mut Dib> {
        if std::mem::take(&mut self.stale) {
            self.paint()?;
        }
        if let Some((_, to, _)) = self.melting.take_if(|melting| melting.2 >= 1.0) {
            self.ground = self.canvas.sprite(to.clone())?;
            self.settled = to;
        }
        let melted = self.melting.as_ref().map(|(from, to, t)| between(from, to, ease(*t)));
        let ink = ink(self.bright) & 0xFFFFFF;
        let length = self.track.as_ref().and_then(|track| track.timeline).map(|line| line.length);
        if let Some(length) = length {
            for (i, seconds) in [self.place as f64 * length, length].into_iter().enumerate() {
                let text = clock(seconds);
                if self.times[i].as_ref().is_none_or(|(former, _)| *former != text) {
                    let style = TextStyle { size: 11.0 * self.places.u, weight: 500, centered: false, wrap: false };
                    self.times[i] = Some((text.clone(), self.gfx.text(&text, style, 100.0 * self.places.u, 20.0 * self.places.u)?));
                }
            }
        }
        let (p, u, gfx) = (&self.places, self.places.u, &self.gfx);
        self.canvas.draw(|c| {
            match &melted {
                Some(glass) => c.place(glass)?,
                None => c.image(&self.ground, Rect::new(0.0, 0.0, self.settled.width as f32, self.settled.height as f32), 1.0)?,
            }

            // The cover: smaller while it pauses, and the new one comes in as the former goes.
            let turn = self.cover.spring.at;
            let whole = p.cover.inflate((p.cover.w * AROUND).ceil());
            let calm = 0.87 + 0.13 * self.playing.at;
            let sized = |by: f32, shift: f32| whole.inflate(whole.w / 2.0 * (by - 1.0)).offset(shift, 0.0);
            if let Some(former) = &self.cover.former {
                c.image(former, sized(calm * (1.0 - 0.22 * turn), -self.way * 26.0 * u * turn), (1.0 - turn * 1.6).clamp(0.0, 1.0))?;
            }
            c.image(&self.cover.now, sized(calm * (0.78 + 0.22 * turn), self.way * 26.0 * u * (1.0 - turn)), ((turn - 0.1) * 1.8).clamp(0.0, 1.0))?;

            // The words, the lower line a little later.
            let t = self.words.spring.at;
            let late = (t * 1.3 - 0.3).max(0.0);
            for (words, is_new) in self.words.former.iter().map(|words| (words, false)).chain([(&self.words.now, true)]) {
                for (line, place, t) in [(&words.title, p.title, t), (&words.artist, p.artist, late)] {
                    let (shift, seen) = if is_new { (1.0 - t, (t - 0.25) / 0.75) } else { (-t, 1.0 - t * 2.0) };
                    let seen = seen.clamp(0.0, 1.0);
                    if seen > 0.0 {
                        line.draw(c, place.offset(self.way * 18.0 * u * shift, 0.0), u, seen)?;
                    }
                }
            }

            // The bars, which are dots while it pauses.
            let accent = c.solid(0xFF << 24 | packed(self.accent))?;
            let there = ease(self.energy);
            let dot = 3.4 * u;
            for i in 0..4 {
                let h = dot + (p.bars.h - dot) * there * bar(i, self.beat);
                let x = p.bars.x + i as f32 * (p.bars.w - dot) / 3.0;
                c.fill(&gfx.rounded(Rect::new(x, p.bars.center().1 - h / 2.0, dot, h), dot / 2.0)?.cast()?, &accent);
            }

            // The line, with an edge of one pixel that moves by parts of it.
            let line = p.line.inflate(2.0 * u * self.thick);
            let line = Rect::new(p.line.x, line.y, p.line.w, line.h);
            let (at, soft) = (self.place * self.timed, 0.5 / line.w);
            let (full, rest) = (argb(225.0, ink), argb(70.0, ink));
            let start = if at <= soft { rest } else { full };
            let fill = c.gradient(line, (1.0, 0.0), &[(0.0, start), ((at - soft).max(0.0), start), ((at + soft).min(1.0), rest), (1.0, rest)])?;
            c.fill(&gfx.rounded(line, line.h / 2.0)?.cast()?, &fill);
            if self.timed > 0.0 {
                for (i, time) in self.times.iter().enumerate() {
                    if let Some((_, text)) = time {
                        let x = if i == 0 { p.times.x } else { p.times.x + p.times.w - measure(text)?.0 };
                        c.text(text, x, p.times.y + 2.0 * u * self.thick, argb(180.0 * self.timed, ink))?;
                    }
                }
            }

            if self.grip > 0.0 {
                let place = Rect::new(self.glass.x + self.glass.w - 9.0 * u, self.glass.center().1 - 18.0 * u, 4.0 * u, 36.0 * u);
                c.fill(&gfx.rounded(place, 2.0 * u)?.cast()?, &c.solid(argb(200.0 * self.grip, ink))?);
            }
            for (i, part) in BUTTONS.into_iter().enumerate() {
                let (x, y) = p.buttons[i];
                let by = 1.0 - 0.14 * ease(self.pressed[i]);
                let seen = if self.allows(part) { 1.0 } else { 0.35 };
                if self.fields[i] > 0.0 {
                    let r = 21.0 * u * (0.8 + 0.2 * self.fields[i]) * by;
                    c.fill(&gfx.rounded(Rect::new(x - r, y - r, 2.0 * r, 2.0 * r), r)?.cast()?, &c.solid(argb(38.0 * self.fields[i], ink))?);
                }
                let square = |x: f32, side: f32| Rect::new(x - side * u / 2.0, y - side * u / 2.0, side * u, side * u);
                if part == Part::Play {
                    // One sign shrinks away while the other grows.
                    let t = ease(self.turned);
                    for (sign, t) in [(&self.signs.play, 1.0 - t), (&self.signs.pause, t)] {
                        if t > 0.0 {
                            c.image(sign, square(x, PLAY * by * (0.4 + 0.6 * t)), seen * t)?;
                        }
                    }
                    continue;
                }
                // Three arrows, of which two are seen: one appears behind, one goes on, one disappears in front.
                let (t, way) = (1.0 - (1.0 - self.skips[i]).powi(3), if part == Part::Next { 1.0 } else { -1.0 });
                let sign = &self.signs.arrows[(way > 0.0) as usize];
                let step = 8.0 * u * by * way;
                for (from, to, size) in [(-1.6, -1.0, t), (-1.0, 1.0, 1.0), (1.0, 1.6, 1.0 - t)] {
                    if size > 0.0 {
                        c.image(sign, square(x + step * (from + (to - from) * t), ARROW * by * size), seen * size)?;
                    }
                }
            }
            Ok(())
        })?;
        self.canvas.copy_to(&mut self.dib)?;
        Ok(&mut self.dib)
    }
}

/// How high a bar is, 0..1: waves that never come together the same way.
fn bar(number: usize, beat: f32) -> f32 {
    const WAVES: [(f32, f32, f32); 4] = [(5.1, 9.7, 0.0), (6.7, 11.9, 1.9), (5.9, 13.1, 4.1), (7.3, 10.3, 2.7)];
    let (a, b, shift) = WAVES[number];
    let wave = 0.55 + 0.30 * (beat * a + shift).sin() + 0.22 * (beat * b + 2.0 * shift).sin();
    wave.clamp(0.12, 1.0)
}

fn ink(bright: bool) -> u32 {
    if bright { 0xFF000000 } else { 0xFFFFFFFF }
}

fn words(gfx: &Gfx, canvas: &Canvas, track: Option<&Track>, u: f32, bright: bool) -> Result<Words> {
    let line = |text: &str, size: f32, weight, opacity| Line::new(gfx, canvas, text, TextStyle { size: size * u, weight, centered: false, wrap: false }, u, bright, opacity);
    Ok(Words { title: line(track.map_or(NOTHING, |track| &track.title), 17.0, 600, 1.0)?, artist: line(track.map_or("", |track| &track.artist), 14.0, 400, 0.78)? })
}

/// The glass with the colours of the cover in it, and whether it is so bright that the text has to be dark.
///
/// Only as much as the glass and its shadow need.
fn paint_glass(behind: &Picture, rect: Rect, scale: f32, density: f64, colors: Option<&Colors>) -> (Picture, bool) {
    let width = ((rect.w + 2.0 * rect.x).ceil() as usize).min(behind.width);
    let mut ground = Picture { width, height: behind.height, pixels: behind.pixels.chunks_exact(behind.width * 4).flat_map(|row| &row[..width * 4]).copied().collect() };
    let behind = (width, behind.height);
    if let Some(colors) = colors {
        colors.lay(&mut ground, rect, 0.5 + 0.35 * density as f32);
    }
    let bright = glass::brightness(&ground.pixels) > 0.6;
    let mut glass = Picture::new(behind.0, behind.1);
    // The colours do part of what the tint does elsewhere.
    let tint = tint(if colors.is_some() { density * 0.6 } else { density }, bright);
    Pane { rect, radius: RADIUS * scale, tint, scale }.paint(&ground, &mut glass);
    (glass, bright)
}

/// From one picture (0) to another (1). Laying one over the other would make the shadow darker on the way.
fn between(from: &Picture, to: &Picture, t: f32) -> Picture {
    let part = (t.clamp(0.0, 1.0) * 256.0) as u16;
    let pixels = from.pixels.iter().zip(&to.pixels).map(|(a, b)| ((*a as u16 * (256 - part) + *b as u16 * part) >> 8) as u8).collect();
    Picture { pixels, ..*from }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::frames::tests::{keep, scene as ground};
    use crate::media::{Can, Timeline};
    use crate::shell::Com;
    use std::time::Instant;
    use windows::Win32::Foundation::{POINT, SIZE};

    /// A picture nobody has ever pressed on a record.
    pub fn cover(from: [u8; 3], to: [u8; 3]) -> Arc<Cover> {
        let side = 300;
        let mut picture = Picture::new(side, side);
        for (i, pixel) in picture.pixels.chunks_exact_mut(4).enumerate() {
            let (x, y) = ((i % side) as f32 / side as f32, (i / side) as f32 / side as f32);
            let sun = ((x - 0.62).powi(2) + (y - 0.4).powi(2)).sqrt() < 0.2;
            let hill = y > 0.68 + 0.1 * (x * 7.0).sin();
            let t = if sun { 1.0 } else if hill { 0.0 } else { 0.25 + 0.5 * y };
            (0..3).for_each(|c| pixel[c] = (from[c] as f32 + (to[c] as f32 - from[c] as f32) * t) as u8);
            pixel[3] = 255;
        }
        Arc::new(Cover(picture))
    }

    pub fn track(title: &str) -> Track {
        let timeline = Timeline { length: 220.0, place: 72.0, at: Instant::now(), rate: 1.0 };
        Track { title: title.into(), artist: "The Made Up Band".into(), cover: Some(cover([140, 40, 60], [90, 180, 255])), playing: true, timeline: Some(timeline), can: Can { play: true, next: true, previous: true, seek: true } }
    }

    const GRID: Grid = Grid { size: 72, step: POINT { x: 100, y: 100 }, screen: SIZE { cx: 2560, cy: 1440 } };

    fn make(gfx: &Rc<Gfx>, track: Option<Track>, light: u8, grid: Option<Grid>, scale: f32) -> Scene {
        sized(gfx, track, light, grid, 4, scale)
    }

    fn sized(gfx: &Rc<Gfx>, track: Option<Track>, light: u8, grid: Option<Grid>, columns: usize, scale: f32) -> Scene {
        let widest = plan(grid, *COLUMNS.end(), scale);
        Scene::new(gfx.clone(), plan(grid, columns, scale).glass, 0.5, true, track, ground(widest.width as usize, widest.height as usize, light), scale).unwrap()
    }

    /// The part that is shown.
    fn seen(scene: &mut Scene) -> Picture {
        let dib = scene.draw().unwrap();
        let (wide, height, pixels) = (dib.width, dib.height, dib.pixels().to_vec());
        let width = scene.width() as usize;
        Picture { width, height, pixels: pixels.chunks_exact(wide * 4).flat_map(|row| &row[..width * 4]).copied().collect() }
    }

    /// From one width to another it ends as a new one would begin, to the pixel, and nothing lies over the cover on the way.
    #[test]
    fn it_becomes_wider_and_narrower() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let still = || Track { playing: false, ..track("Paper Boats") };
        let glass = |columns| plan(Some(GRID), columns, 1.0).glass;
        for columns in COLUMNS {
            let mut scene = sized(&gfx, Some(still()), 90, Some(GRID), columns, 1.0);
            scene.step(1.0);
            keep(&gfx, &format!("player-columns-{columns}"), &seen(&mut scene));
        }
        for (from, to) in [(3, 5), (5, 3), (4, 3)] {
            let mut scene = sized(&gfx, Some(still()), 90, Some(GRID), from, 1.0);
            for i in 0..=10 {
                scene.set_width(glass(from).between(glass(to), i as f32 / 10.0).w);
                scene.step(0.01);
                keep(&gfx, &format!("player-from-{from}-to-{to}-{i:02}"), &seen(&mut scene));
                let (p, apart) = (&scene.places, |r: Rect, c: Rect| r.x >= c.x + c.w || r.y >= c.y + c.h);
                assert!([p.line, p.times, p.title, p.artist].into_iter().all(|r| apart(r, p.cover)) && p.buttons.iter().all(|b| apart(Rect::new(b.0 - 16.0, b.1 - 14.0, 1.0, 1.0), p.cover)), "{from} {to} {i}");
            }
            scene.settle().unwrap();
            scene.step(1.0);
            let mut fresh = sized(&gfx, Some(still()), 90, Some(GRID), to, 1.0);
            fresh.step(1.0);
            assert!(seen(&mut scene) == seen(&mut fresh), "{from} {to}");
        }
    }

    /// To be looked at; what is checked is only that everything can be drawn, and that it differs where it should.
    #[test]
    fn every_state_can_be_drawn() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let paused = Track { playing: false, ..track("Paper Boats") };
        let long = track("A song with a name that is much too long for the room it has");
        let odd = Track { cover: None, timeline: None, artist: String::new(), can: Can { play: true, ..Can::default() }, ..track("Radio") };
        let pale = Track { cover: Some(cover([250, 245, 240], [255, 255, 255])), ..track("Snow") };
        let night = Track { cover: Some(cover([12, 8, 8], [60, 20, 40])), ..track("Night") };
        let mut all = vec![];
        for (name, track, light, grid, scale) in [
            ("dark", Some(track("Paper Boats")), 90, Some(GRID), 1.0), ("bright", Some(track("Paper Boats")), 250, Some(GRID), 1.0), ("paused", Some(paused), 90, Some(GRID), 1.0), ("long", Some(long), 90, Some(GRID), 1.0),
            ("odd", Some(odd), 90, Some(GRID), 1.0), ("nothing", None, 90, Some(GRID), 1.0), ("nothing-bright", None, 250, Some(GRID), 1.0), ("pale", Some(pale.clone()), 90, Some(GRID), 1.0), ("pale-bright", Some(pale), 250, Some(GRID), 1.0),
            ("night", Some(night), 90, Some(GRID), 1.0), ("free", Some(track("Paper Boats")), 90, None, 1.5), ("wide-cells", Some(track("Paper Boats")), 90, Some(Grid { size: 96, step: POINT { x: 134, y: 134 }, ..GRID }), 1.0),
        ] {
            let mut scene = make(&gfx, track, light, grid, scale);
            scene.step(0.4);
            let picture = seen(&mut scene);
            keep(&gfx, &format!("player-{name}"), &picture);
            assert!(!all.contains(&picture), "{name}");
            all.push(picture);
        }
    }

    #[test]
    fn it_comes_to_rest_only_when_nothing_plays() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let mut scene = make(&gfx, Some(track("A song with a name that is much too long for the room it has")), 90, Some(GRID), 1.0);
        let run = |scene: &mut Scene, seconds: f32| { let mut pace = Pace::Fast; (0..(seconds * 100.0) as usize).for_each(|_| pace = scene.step(0.01)); pace };
        assert_eq!(run(&mut scene, 4.0), Pace::Steady);
        // In the middle of its way the title goes on to its beginning, though the song pauses.
        assert!(scene.words.now.title.run(scene.places.u).0 > 0.0);
        scene.set_track(Some(Track { playing: false, ..scene.track().unwrap().clone() }), false).unwrap();
        assert_eq!(run(&mut scene, 3.0), Pace::Steady);
        assert_eq!((run(&mut scene, 40.0), scene.words.now.title.run(scene.places.u).0), (Pace::Rest, 0.0));
        let still = seen(&mut scene);
        assert!(scene.step(1.0) == Pace::Rest && seen(&mut scene) == still);

        // Another song: everything moves, and what is left is what a new widget would show.
        let other = Track { playing: false, cover: Some(cover([40, 140, 30], [200, 255, 120])), ..track("Other") };
        scene.set_track(Some(other.clone()), false).unwrap();
        assert_eq!(scene.step(0.01), Pace::Fast);
        for i in 0..8 {
            keep(&gfx, &format!("player-turn-{i}"), &seen(&mut scene));
            run(&mut scene, 0.06);
        }
        run(&mut scene, 3.0);
        let mut fresh = make(&gfx, Some(other), 90, Some(GRID), 1.0);
        fresh.step(1.0);
        let apart = seen(&mut scene).pixels.iter().zip(&seen(&mut fresh).pixels).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        assert!(apart <= 2, "{apart}");
        scene.set_track(None, false).unwrap();
        assert_eq!(run(&mut scene, 3.0), Pace::Rest);
        assert!(scene.hit(scene.places.buttons[1].0, scene.places.buttons[1].1).is_none());
    }

    /// Without the colours of the cover it is the glass of the folders, whatever plays; and they come back.
    #[test]
    fn the_glass_can_do_without_the_cover() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let mut scene = make(&gfx, Some(Track { playing: false, ..track("Paper Boats") }), 90, Some(GRID), 1.0);
        scene.step(1.0);
        let colored = seen(&mut scene);
        scene.set_look(0.5, false).unwrap();
        assert_eq!(scene.step(0.01), Pace::Fast); // softly
        (0..200).for_each(|_| _ = scene.step(0.01));
        keep(&gfx, "player-plain", &seen(&mut scene));
        assert!(scene.settled == make(&gfx, None, 90, Some(GRID), 1.0).settled && scene.accent == [1.0; 3]);
        scene.set_look(0.5, true).unwrap();
        (0..200).for_each(|_| _ = scene.step(0.01));
        assert!(seen(&mut scene) == colored);
    }

    #[test]
    fn buttons_and_line_are_found() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        let mut scene = make(&gfx, Some(track("Paper Boats")), 90, Some(GRID), 1.0);
        for part in [Part::Previous, Part::Play, Part::Next, Part::Line] {
            let (x, y) = scene.area(part).center();
            assert_eq!(scene.hit(x, y), Some(part));
        }
        let cover = scene.places.cover.center();
        assert_eq!(scene.hit(cover.0, cover.1), None);
        assert_eq!([scene.along(-5.0), scene.along(scene.places.line.center().0), scene.along(1e4)], [0.0, 0.5, 1.0]);
        // What the user holds moves at once, and the rest slides after it.
        scene.sought = Some(0.9);
        scene.step(0.01);
        assert_eq!(scene.place, 0.9);
        scene.sought = None;
        scene.step(0.01);
        assert!(scene.place < 0.9 && scene.place > 0.4);
        assert_eq!([clock(65.9), clock(0.0), clock(3725.0), clock(-3.0)], ["1:05", "0:00", "1:02:05", "0:00"]);
    }

    /// Whole cells, so that it lines up with the icons; and as wide as a folder.
    #[test]
    fn it_covers_whole_cells() {
        for (step, scale, rows) in [(100, 1.0, 2), (134, 1.0, 2), (67, 1.0, 3), (100, 1.5, 3)] {
            for columns in COLUMNS {
                let grid = Some(Grid { step: POINT { x: step, y: step }, ..GRID });
                let p = plan(grid, columns, scale);
                assert_eq!((p.shown.w / step as f32, p.shown.h / step as f32), (columns as f32, rows as f32), "{step} {scale}");
                assert_eq!(((p.glass.w / step as f32).ceil(), (p.glass.h / step as f32).ceil()), (columns as f32, rows as f32));
                for grid in [grid, None] {
                    let folder = Plan::new(&crate::contents::made_up([0, 0, 0, 9, 16, 25][columns], false, true), grid, 22.0, 34.0, scale);
                    assert_eq!((folder.columns, folder.glass.w), (columns, plan(grid, columns, scale).glass.w));
                }
            }
        }
    }

    #[test]
    #[ignore = "measures"]
    fn how_long_a_frame_of_the_player_takes() {
        let _com = Com::start().unwrap();
        let gfx = Rc::new(Gfx::new().unwrap());
        for scale in [1.0, 1.5] {
            let start = Instant::now();
            let mut scene = make(&gfx, Some(track("A song with a name that is much too long for the room it has")), 90, None, scale);
            println!("{scale}: made in {:?}", start.elapsed());
            let mut measure = |what: &str| {
                let start = Instant::now();
                for _ in 0..120 { scene.step(0.004); scene.draw().unwrap(); }
                println!("{scale}: {what} {:?} a frame", start.elapsed() / 120);
                let start = Instant::now();
                scene.set_track(Some(Track { cover: Some(cover([40, 140, 30], [200, 255, 120])), ..track("Other") }), false).unwrap();
                start.elapsed()
            };
            let turned = measure("steady");
            println!("{scale}: another track takes {turned:?}");
            measure("turning");
            let (from, start) = (scene.glass.w, Instant::now());
            for i in 0..60 { scene.set_width(from + i as f32); scene.step(0.004); scene.draw().unwrap(); }
            println!("{scale}: growing {:?} a frame", start.elapsed() / 60);
        }
    }
}
