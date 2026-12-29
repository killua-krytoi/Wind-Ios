//! What is on an icon: its shape, its colours, the sign without its ground, and how alike two icons are (SPEC 10.1 to 10.3, 12).
//! Works on straight pixels, as the shell gives them.

use windows::Win32::Graphics::Imaging::{GUID_WICPixelFormat32bppPBGRA, WICBitmapInterpolationModeLinear};
use windows::core::Result;

use crate::gfx::{Gfx, Picture};
use crate::shell::Image;

/// Blue, green, red.
pub type Color = [u8; 3];

/// Left, top, width, height in pixels.
pub type Area = (usize, usize, usize, usize);

/// The analysis of SPEC 10.2. It is the same for every style, and the slow part: keep it while one icon is drawn in several sizes.
#[derive(Clone, Debug)]
pub struct Shape {
    /// What counts.
    pub bounds: Area,
    /// The colour of the rim.
    pub edge: Color,
    pub even_rim: bool,
    /// How much of the square around it the icon fills.
    pub cover: f32,
    /// The share of what does not have the colour of the rim: the sign on its ground.
    pub differs: f32,
    /// Luminances, 0..255.
    pub sign_brightness: f32,
    pub brightness: f32,
    pub low: f32,
    pub high: f32,
}

impl Shape {
    /// None if there is nothing to see: then no tile is made.
    pub fn of(picture: &Image) -> Option<Self> {
        let bounds = content(picture)?;
        let side = bounds.2.max(bounds.3);
        let rim = rim(picture, bounds, (side / 32).max(1));
        let edge = [0, 1, 2].map(|c| {
            let mut values: Vec<u8> = rim.iter().map(|color| color[c]).collect();
            *values.select_nth_unstable(rim.len() / 2).1
        });
        let colors: Vec<Color> = solid(picture, bounds).map(|(x, y)| color(picture, x, y)).collect();
        let sign: Vec<f32> = colors.iter().filter(|c| distance(**c, edge) > 40.0).map(|c| luminance(*c)).collect();
        let even_rim = mean(rim.iter().map(|c| distance(*c, edge))) < 22.0;
        let cover = colors.len() as f32 / (side * side) as f32;
        let differs = sign.len() as f32 / colors.len() as f32;
        let is_sign = even_rim && differs > 0.05 && differs < 0.6;
        let bounds = if cover > 0.9 && !is_sign { without_mount(picture, bounds) } else { bounds };

        let mut tones: Vec<f32> = solid(picture, bounds).map(|(x, y)| luminance(color(picture, x, y))).collect();
        tones.sort_unstable_by(f32::total_cmp);
        Some(Self {
            bounds,
            edge,
            even_rim,
            cover,
            differs,
            sign_brightness: if sign.is_empty() { 255.0 } else { mean(sign.into_iter()) },
            brightness: mean(tones.iter().copied()),
            low: tones[tones.len() / 20],
            high: tones[tones.len() - 1 - tones.len() / 20],
        })
    }

    /// `GroundOf`: the colour of an icon that fills its square.
    pub fn ground(&self) -> Option<Color> {
        (self.cover > 0.98).then_some(self.edge)
    }
}

pub fn luminance([b, g, r]: Color) -> f32 {
    0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32
}

fn distance(a: Color, b: Color) -> f32 {
    (0..3).map(|c| a[c].abs_diff(b[c]) as f32).sum::<f32>() / 3.0
}

fn mean(values: impl ExactSizeIterator<Item = f32>) -> f32 {
    let count = values.len() as f64;
    (values.map(f64::from).sum::<f64>() / count) as f32
}

fn color(picture: &Image, x: usize, y: usize) -> Color {
    let i = (y * picture.width + x) * 4;
    [picture.pixels[i], picture.pixels[i + 1], picture.pixels[i + 2]]
}

fn alpha(picture: &Image, x: usize, y: usize) -> u8 {
    picture.pixels[(y * picture.width + x) * 4 + 3]
}

fn within((left, top, width, height): Area) -> impl Iterator<Item = (usize, usize)> {
    (top..top + height).flat_map(move |y| (left..left + width).map(move |x| (x, y)))
}

fn solid(picture: &Image, area: Area) -> impl Iterator<Item = (usize, usize)> {
    within(area).filter(|&(x, y)| alpha(picture, x, y) > 128)
}

/// The box around everything that is not transparent; None if there is nothing solid in it.
fn content(picture: &Image) -> Option<Area> {
    let (mut left, mut top, mut right, mut bottom) = (usize::MAX, usize::MAX, 0, 0);
    for (x, y) in within((0, 0, picture.width, picture.height)).filter(|&(x, y)| alpha(picture, x, y) > 24) {
        (left, top, right, bottom) = (left.min(x), top.min(y), right.max(x + 1), bottom.max(y + 1));
    }
    let area = (left, top, right.checked_sub(left)?, bottom.checked_sub(top)?);
    solid(picture, area).next().map(|_| area)
}

/// The colours along the outline.
fn rim(picture: &Image, area: Area, depth: usize) -> Vec<Color> {
    let empty = |x: Option<usize>, y: Option<usize>| match (x, y) {
        (Some(x), Some(y)) if x < picture.width && y < picture.height => alpha(picture, x, y) <= 128,
        _ => true, // beyond the picture
    };
    let outer = |&(x, y): &(usize, usize)| {
        let (left, above) = (x.checked_sub(depth), y.checked_sub(depth));
        empty(left, Some(y)) || empty(Some(x + depth), Some(y)) || empty(Some(x), above) || empty(Some(x), Some(y + depth))
    };
    let mut rim: Vec<Color> = solid(picture, area).filter(outer).map(|(x, y)| color(picture, x, y)).collect();
    if rim.is_empty() {
        rim.push(color(picture, area.0, area.1));
    }
    rim
}

/// Many game icons are a picture in a white or metal frame, often behind the head of the hero, so one side that shows it is enough.
fn without_mount(picture: &Image, area: Area) -> Area {
    let (left, top, width, height) = area;
    let side = width.min(height);
    let along = side / 4..side * 3 / 4;
    let is_pale = |c: Color| luminance(c) > 150.0 && c.iter().max().unwrap() - c.iter().min().unwrap() < 45;
    let mut deepest = 0;
    for edge in 0..4 {
        let at = |depth: usize, i: usize| match edge {
            0 => (left + depth, top + i),
            1 => (left + width - 1 - depth, top + i),
            2 => (left + i, top + depth),
            _ => (left + i, top + height - 1 - depth),
        };
        let (mut run, mut end) = (0, 0);
        for depth in 0..side * 16 / 100 {
            let pale = along.clone().map(|i| at(depth, i)).filter(|&(x, y)| is_pale(color(picture, x, y))).count();
            if pale * 4 >= along.len() * 3 {
                run += 1;
                end = depth + 1;
            }
        }
        if run >= (side * 4 / 100).max(2) {
            deepest = deepest.max(end);
        }
    }
    if deepest == 0 {
        return area;
    }
    deepest += (side / 40).max(1); // and the shaded inner edge of the frame
    (left + deepest, top + deepest, width - 2 * deepest, height - 2 * deepest)
}

/// A piece of a picture.
pub fn cropped(picture: &Image, (left, top, width, height): Area) -> Image {
    let rows = picture.pixels.chunks_exact(picture.width * 4).skip(top).take(height);
    Image { width, height, pixels: rows.flat_map(|row| &row[left * 4..][..width * 4]).copied().collect() }
}

/// How [`ink`] turns light and shade into transparency.
#[derive(Clone, Copy, Default)]
pub struct Ink {
    /// Whatever has this colour disappears.
    pub ground: Option<Color>,
    pub photo: bool,
    /// None keeps the colours.
    pub color: Option<Color>,
    pub keep_dark: bool,
}

/// The icon in one colour, cropped to its bounds (SPEC 10.3).
pub fn ink(picture: &Image, shape: &Shape, how: Ink) -> Picture {
    let flat = shape.high - shape.low < 40.0; // a sign in a single tone stays solid
    let brightness = if how.ground.is_some() { shape.sign_brightness } else { shape.brightness };
    // A dark sign keeping its colours would drown in the glass.
    let whiten = !how.keep_dark && !how.photo && brightness < 70.0;
    let paint = how.color.or(whiten.then_some([255; 3]));
    let mut result = cropped(picture, shape.bounds);
    for pixel in result.pixels.chunks_exact_mut(4) {
        let color = [pixel[0], pixel[1], pixel[2]];
        let tone = if flat { 1.0 } else { ((luminance(color) - shape.low) / (shape.high - shape.low)).clamp(0.0, 1.0) };
        let strength = match how.ground {
            Some(ground) => ((distance(color, ground) - 12.0) / 60.0).clamp(0.0, 1.0),
            None if how.photo => 0.08 + 0.9 * tone,
            None => 0.45 + 0.55 * tone,
        };
        pixel[..3].copy_from_slice(&paint.unwrap_or(color));
        pixel[3] = (pixel[3] as f32 * strength) as u8;
    }
    result.premultiplied()
}

/// The share of visible pixels outside the middle (SPEC 10.1): below 0.05 it is a small icon in an empty frame.
pub fn outside_middle(picture: &Image) -> f32 {
    let start = picture.width * 7 / 32;
    let middle = start..picture.width - start; // the same downwards
    let all = within((0, 0, picture.width, picture.height));
    let outside = all.filter(|&(x, y)| !(middle.contains(&x) && middle.contains(&y)) && alpha(picture, x, y) > 40).count();
    outside as f32 / (picture.width * picture.height) as f32
}

/// 0 for the same picture, whatever its size, margins and ground; 255 for black and white (SPEC 12).
pub fn difference(gfx: &Gfx, a: &Image, b: &Image) -> Result<f32> {
    let trimmed = |p: &Image| thumbnail(gfx, &content(p).map_or_else(|| p.clone(), |area| cropped(p, area)));
    let least = apart(&trimmed(a)?, &trimmed(b)?, [128; 3]);
    // One may stand on a coloured square and the other on nothing.
    match Shape::of(a).and_then(|shape| shape.ground()) {
        Some(ground) => Ok(least.min(apart(&thumbnail(gfx, a)?, &thumbnail(gfx, b)?, ground))),
        None => Ok(least),
    }
}

/// Stretched to a small square, premultiplied. The filter skips pixels, as the one did that the limits of SPEC 12 were measured with:
/// with a smoother one other icons come too close (regedit and notepad 56 instead of 61, and 58 is the limit).
fn thumbnail(gfx: &Gfx, picture: &Image) -> Result<Vec<u8>> {
    const SIZE: u32 = 24;
    let (width, height) = (picture.width as u32, picture.height as u32);
    let mut pixels = vec![0; (SIZE * SIZE * 4) as usize];
    unsafe {
        let whole = gfx.wic.CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat32bppPBGRA, width * 4, &picture.premultiplied().pixels)?;
        let scaler = gfx.wic.CreateBitmapScaler()?;
        scaler.Initialize(&whole, SIZE, SIZE, WICBitmapInterpolationModeLinear)?;
        scaler.CopyPixels(std::ptr::null(), SIZE * 4, &mut pixels)?;
    }
    Ok(pixels)
}

/// The mean difference of two thumbnails on a plain ground.
fn apart(a: &[u8], b: &[u8], ground: Color) -> f32 {
    let on_ground = |p: &[u8], c: usize| p[c] as f32 + ground[c] as f32 * (255 - p[3]) as f32 / 255.0;
    let pixels = a.chunks_exact(4).zip(b.chunks_exact(4));
    pixels.map(|(a, b)| (0..3).map(|c| (on_ground(a, c) - on_ground(b, c)).abs()).sum::<f32>()).sum::<f32>() / (a.len() / 4 * 3) as f32
}

/// A made-up square picture: a colour as 0xAARRGGBB for every pixel.
#[cfg(test)]
pub(crate) fn painted(size: usize, color: impl Fn(usize, usize) -> u32) -> Image {
    Image { width: size, height: size, pixels: within((0, 0, size, size)).flat_map(|(x, y)| color(x, y).to_le_bytes()).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Com;
    use crate::tile::source_of;

    /// A square of `inside` in the middle of `outside`, 100 pixels wide.
    fn square(from: usize, outside: u32, inside: u32) -> Image {
        painted(100, |x, y| if (from..100 - from).contains(&x) && (from..100 - from).contains(&y) { inside } else { outside })
    }

    /// Of many colours.
    fn photo(x: usize, y: usize) -> u32 {
        0xFF000000 | (x as u32 * 2) << 16 | (y as u32) << 8 | (x * y % 100) as u32
    }

    #[test]
    fn nothing_to_see() {
        assert!(Shape::of(&painted(16, |_, _| 0x00FFFFFF)).is_none());
        assert!(Shape::of(&painted(16, |_, _| 0x80FFFFFF)).is_none()); // seen, but nowhere solid
        assert!(Shape::of(&painted(1, |_, _| 0x81FFFFFF)).is_some());
    }

    #[test]
    fn a_sign_on_a_plain_ground() {
        let shape = Shape::of(&square(30, 0xFF2060C0, 0xFFFFFFFF)).unwrap();
        assert_eq!((shape.bounds, shape.edge, shape.even_rim), ((0, 0, 100, 100), [0xC0, 0x60, 0x20], true));
        assert_eq!((shape.cover, shape.differs, shape.sign_brightness.round()), (1.0, 0.16, 255.0));
        assert_eq!((shape.low, shape.high), (luminance([0xC0, 0x60, 0x20]), luminance([255; 3])));
        assert_eq!(shape.ground(), Some([0xC0, 0x60, 0x20]));
    }

    #[test]
    fn a_free_standing_sign() {
        // Half transparent pixels belong to the bounds, but are not solid.
        let picture = painted(100, |x, y| match (x, y) {
            (20..40, 30..90) => 0xFF102030,
            (40..60, 30..60) => 0xFFE0E0E0,
            (60..64, 30..60) => 0x40FFFFFF,
            _ => 0x18FFFFFF, // too faint
        });
        let shape = Shape::of(&picture).unwrap();
        assert_eq!((shape.bounds, shape.edge, shape.even_rim, shape.ground()), ((20, 30, 44, 60), [0x30, 0x20, 0x10], false, None));
        assert!((shape.cover - 0.5).abs() < 1e-6 && (shape.differs - 1.0 / 3.0).abs() < 1e-6);
        assert!((shape.sign_brightness - 224.0).abs() < 0.01 && (shape.brightness - (224.0 + 2.0 * luminance([0x30, 0x20, 0x10])) / 3.0).abs() < 0.01);
    }

    #[test]
    fn frames_are_cut_off() {
        let bounds = |frame: &dyn Fn(usize, usize) -> bool, pale: u32| Shape::of(&painted(100, |x, y| if frame(x, y) { pale } else { photo(x, y) })).unwrap().bounds;
        const METAL: u32 = 0xFFC8D0D8;
        let around = |width: usize| move |x: usize, y: usize| x.min(y).min(99 - x).min(99 - y) < width;
        assert_eq!(bounds(&around(8), METAL), (10, 10, 80, 80));
        assert_eq!(bounds(&around(4), METAL), (6, 6, 88, 88));
        for unchanged in [bounds(&around(3), METAL), bounds(&around(8), 0xFFFFA000), bounds(&|_, _| false, 0)] {
            assert_eq!(unchanged, (0, 0, 100, 100)); // too thin, too colourful, none
        }
        // One side is enough, whichever it is, also with something in front of a quarter of it, and behind a dark outline.
        for side in 0..4 {
            let depth = move |x: usize, y: usize| [x, 99 - x, y, 99 - y][side];
            assert_eq!(bounds(&move |x, y| depth(x, y) < 8, METAL), (10, 10, 80, 80));
        }
        assert_eq!(bounds(&|x, y| x < 8 && y > 36, METAL), (10, 10, 80, 80));
        assert_eq!(bounds(&|x, y| x < 8 && y > 37, METAL), (0, 0, 100, 100));
        assert_eq!(bounds(&|x, _| (2..8).contains(&x), METAL), (10, 10, 80, 80));
        // A sign on a pale ground is no picture in a frame.
        assert_eq!(Shape::of(&square(20, 0xFFFFFFFF, 0xFF2060C0)).unwrap().bounds, (0, 0, 100, 100));
    }

    #[test]
    fn light_and_shade_turn_into_transparency() {
        let picture = painted(4, |x, _| [0xFF000000, 0xFF808080, 0xFFFFFFFF, 0x80FFFFFF][x]);
        let shape = Shape { low: 0.0, high: 255.0, ..Shape::of(&picture).unwrap() };
        let row = |shape: &Shape, how: Ink| -> Vec<[u8; 4]> { ink(&picture, shape, how).pixels.chunks_exact(4).take(4).map(|p| p.try_into().unwrap()).collect() };
        let alpha = |shape: &Shape, how: Ink| row(shape, how).iter().map(|p| p[3]).collect::<Vec<_>>();
        let white = Ink { color: Some([255; 3]), ..Ink::default() };
        assert_eq!(alpha(&shape, white), [114, 185, 255, 128]);
        assert_eq!(alpha(&shape, Ink { photo: true, ..white }), [20, 135, 249, 125]);
        assert_eq!(alpha(&shape, Ink { ground: Some([0x80; 3]), ..white }), [255, 0, 255, 128]);
        assert_eq!(alpha(&Shape { low: 216.0, ..shape.clone() }, white), [255, 255, 255, 128]); // flat

        // Without an ink the colours stay, unless they are dark.
        let own = |shape: &Shape, how: Ink| row(shape, how)[1][0] < row(shape, how)[1][3];
        let (dark, bright) = (Shape { brightness: 69.0, sign_brightness: 255.0, ..shape.clone() }, Shape { brightness: 71.0, sign_brightness: 0.0, ..shape });
        let plain = Ink::default();
        assert!(!own(&dark, plain) && own(&bright, plain));
        assert!(own(&dark, Ink { photo: true, ..plain }) && own(&dark, Ink { keep_dark: true, ..plain }));
        // With a ground it is the sign that counts.
        let ground = Ink { ground: Some([0; 3]), ..plain };
        assert!(own(&dark, ground) && !own(&bright, ground));

        let cut = ink(&picture, &Shape { bounds: (1, 2, 3, 1), ..dark }, white);
        assert_eq!((cut.width, cut.height, cut.pixels[7]), (3, 1, 255));
    }

    #[test]
    fn small_icons_in_a_frame_are_noticed() {
        // The middle is 56..200 of 256, as the shell pads a picture of 48 pixels.
        let little = |from: usize| painted(256, move |x, y| if (from..256 - from).contains(&x.min(y)) && x.max(y) < 256 - from { 0xFFFFFFFF } else { 0x20FFFFFF });
        assert_eq!(outside_middle(&little(56)), 0.0);
        assert!(outside_middle(&little(50)) > 0.05 && outside_middle(&little(54)) < 0.05);
        assert_eq!(outside_middle(&painted(32, |_, _| 0xFFFFFFFF)), 1.0 - (18.0 * 18.0) / 1024.0);
    }

    /// Checks 22 to 24, and the numbers of SPEC 21.
    #[test]
    fn the_same_icon_is_recognised() {
        use windows::Win32::Graphics::Imaging::{GUID_WICPixelFormat32bppBGRA, WICBitmapInterpolationModeFant};
        use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let (paint, other) = (source_of(r"C:\Windows\regedit.exe".as_ref()).unwrap(), source_of(r"C:\Windows\notepad.exe".as_ref()).unwrap());
        // Scaled to 19 % as the test of the C# version did.
        let mut small = painted(49, |_, _| 0);
        unsafe {
            let whole = gfx.wic.CreateBitmapFromMemory(256, 256, &GUID_WICPixelFormat32bppBGRA, 1024, &paint.pixels).unwrap();
            let scaler = gfx.wic.CreateBitmapScaler().unwrap();
            scaler.Initialize(&whole, 49, 49, WICBitmapInterpolationModeFant).unwrap();
            scaler.CopyPixels(std::ptr::null(), 49 * 4, &mut small.pixels).unwrap();
        }
        let between = |a, b| difference(&gfx, a, b).unwrap();
        assert!((between(&small, &paint) - 10.46).abs() < 0.5);
        assert!((between(&paint, &other) - 60.93).abs() < 0.5);
        assert_eq!(between(&paint, &paint), 0.0);

        let objects = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        let before = objects();
        (0..150).for_each(|_| assert!(between(&small, &paint) < 12.0));
        assert!(objects() < before + 50);
    }

    #[test]
    fn size_margins_and_ground_make_no_difference() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let between = |a: &Image, b: &Image| difference(&gfx, a, b).unwrap();
        let full = |color: u32| painted(64, move |_, _| color);
        assert!((between(&full(0xFF000000), &full(0xFFFFFFFF)) - 255.0).abs() < 0.01);
        assert_eq!(between(&full(0), &full(0)), 0.0); // nothing on either
        let cross = |ground: u32, size: usize| painted(size, move |x, y| if x * 3 / size == 1 || y * 3 / size == 1 { 0xFFFFFFFF } else { ground });
        assert!(between(&cross(0, 24), &cross(0, 240)) < 1.0);
        let margin = painted(100, |x, y| if (10..90).contains(&x) && (10..90).contains(&y) { (x / 20 * 60 << 8 | 0xFF000000) as u32 } else { 0 });
        assert!(between(&margin, &painted(80, |x, _| ((x + 10) / 20 * 60 << 8 | 0xFF000000) as u32)) < 6.0);
        // On a coloured square and on nothing: only one way round, as the first gives the ground.
        assert!(between(&cross(0xFF2060C0, 96), &cross(0, 96)) < 1.0 && between(&cross(0, 96), &cross(0xFF2060C0, 96)) > 20.0);
    }
}
