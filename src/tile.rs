//! iOS tiles: painted glass, the sign on it, and the folder icon with its nine small pictures (SPEC 10).

use std::path::Path;

use crate::backdrop::Backdrop;
use crate::gfx::{Canvas, Gfx, Picture, Rect, argb};
use crate::ico;
use crate::shell::{self, Image};
use crate::sign::{self, Color, Ink, Shape};
use crate::style::{Look, Style};
use windows::Win32::UI::Shell::SIIGBF_RESIZETOFIT;
use windows::core::{Interface, Result};

/// The picture a tile is drawn from (SPEC 10.1): 256 pixels wide, or 48 if the icon has no large one. None if there is none.
///
/// The shell keeps 256 KB for each icon until the process ends, so in the resident only for single ones.
pub fn source_of(path: &Path) -> Option<Image> {
    let load = |size| shell::image(path, size, SIIGBF_RESIZETOFIT).ok();
    let large = load(256)?;
    // Without a large picture the shell centres a small one in a thin frame; the 48 px one then has more to offer.
    if sign::outside_middle(&large) < 0.05 { load(48).or(Some(large)) } else { Some(large) }
}

/// One icon, ready to be drawn in any style and size.
pub struct Drawing {
    source: Image,
    shape: Shape,
}

/// What a tile consists of, for the opening animation, which moves the sign apart from its ground (SPEC 16.2).
pub struct Layers {
    pub ground: Ground,
    /// The sign alone on 256 pixels, with inset and squircle.
    pub sign: Picture,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ground {
    Glass,
    /// From top to bottom, 0xFFRRGGBB.
    Colors(u32, u32),
}

const LIGHT: Ground = Ground::Colors(0xFFFFFFFF, 0xFFE4E5EA);
const DARK: Ground = Ground::Colors(0xFF3A3A3E, 0xFF1C1C1E);

/// What lies on the ground.
struct Sign {
    picture: Picture,
    /// A dark copy below, which keeps a white sign readable on a white wallpaper.
    shadow: Option<Picture>,
    scale: f32, // of the plate
    photo: bool,
    /// With the corners of a tile of its own.
    framed: bool,
}

impl Drawing {
    /// None if there is nothing to see on the picture.
    pub fn new(source: Image) -> Option<Self> {
        Some(Self { shape: Shape::of(&source)?, source })
    }

    /// The tile, `size` pixels wide (SPEC 10.4, 10.5).
    pub fn tile(&self, gfx: &Gfx, size: usize, style: &Style, backdrop: Option<Backdrop>) -> Result<Picture> {
        let (ground, sign) = self.compose(style);
        tile(gfx, size, ground, &sign, style, backdrop)
    }

    /// The tile as an .ico file in all sizes.
    pub fn icon(&self, gfx: &Gfx, style: &Style, backdrop: Option<Backdrop>) -> Result<Vec<u8>> {
        let (ground, sign) = self.compose(style);
        ico::pack(gfx, &ico::SIZES.iter().map(|&size| tile(gfx, size, ground, &sign, style, backdrop)).collect::<Result<Vec<_>>>()?)
    }

    pub fn layers(&self, gfx: &Gfx, style: &Style) -> Result<Layers> {
        let (ground, sign) = self.compose(style);
        Ok(Layers { ground, sign: draw(gfx, 256, |canvas, plate| sign.paint(gfx, canvas, plate))? })
    }

    /// SPEC 10.4.
    fn compose(&self, style: &Style) -> (Ground, Sign) {
        let shape = &self.shape;
        let one_color = shape.even_rim && shape.differs > 0.05;
        let full = shape.cover > 0.9;
        let disc = !full && shape.cover > 0.72 && one_color;
        let sign_only = (full || disc) && one_color && shape.differs < 0.6; // a sign on a plain ground: only the sign matters
        let photo = full && !sign_only;
        // 1.08 cuts off the bevels and outlines old icons have.
        let scale = if full { 1.08 } else if disc { 1.0 } else { 0.72 };
        let ground = sign_only.then_some(shape.edge);
        let ink = |color| sign::ink(&self.source, shape, Ink { ground, photo, color, keep_dark: false });
        let whole = || sign::cropped(&self.source, shape.bounds).premultiplied();
        let on = |ground, picture| (ground, Sign { picture, shadow: None, scale, photo, framed: false });

        match style.look {
            Look::Light | Look::Dark => {
                let edge = sign::luminance(shape.edge);
                // Pure black would vanish on a dark wallpaper and pure white brings its old shading along, so these grounds become ours.
                if full && sign_only && !(32.0..=235.0).contains(&edge) {
                    let picture = sign::ink(&self.source, shape, Ink { ground, keep_dark: true, ..Ink::default() });
                    return on(if edge < 32.0 { DARK } else { LIGHT }, picture);
                }
                let shade = |by: f32| opaque(shape.edge.map(|v| (v as f32 * by) as u8));
                let ground = if full {
                    Ground::Colors(shade(1.0), shade(1.0))
                } else if disc {
                    Ground::Colors(shade(1.06), shade(0.92)) // the tile continues the disc
                } else if style.look == Look::Dark {
                    if shape.brightness < 75.0 { LIGHT } else { DARK } // a dark sign would drown in a dark tile, and the other way round
                } else {
                    if shape.brightness > 215.0 { DARK } else { LIGHT }
                };
                on(ground, whole())
            }
            Look::Clear if !style.colored || sign_only || !photo && shape.brightness < 70.0 => {
                let picture = ink((!style.colored).then_some([255; 3]));
                (Ground::Glass, Sign { picture, shadow: Some(ink(Some([0; 3]))), scale, photo, framed: false })
            }
            // A photo would cover the glass, so it lies on it as a smaller tile.
            Look::Clear if photo => (Ground::Glass, Sign { picture: whole(), shadow: None, scale: 0.8, photo, framed: true }),
            Look::Clear => on(Ground::Glass, whole()),
            Look::Tinted => {
                let tint = |lightness| hsl(style.hue, style.strength, lightness);
                if style.bright {
                    on(Ground::Colors(tint(0.66), tint(0.5)), ink(Some([255; 3])))
                } else {
                    let [b, g, r, _] = tint(0.7).to_le_bytes();
                    on(Ground::Colors(0xFF2E2E32, 0xFF121214), ink(Some([b, g, r])))
                }
            }
        }
    }
}

fn opaque([b, g, r]: Color) -> u32 {
    u32::from_le_bytes([b, g, r, 255])
}

fn tile(gfx: &Gfx, size: usize, ground: Ground, sign: &Sign, style: &Style, backdrop: Option<Backdrop>) -> Result<Picture> {
    draw(gfx, size, |canvas, plate| {
        match ground {
            Ground::Glass => draw_glass(gfx, canvas, plate, style.density as f32, style.dark_glass(), backdrop)?,
            Ground::Colors(top, bottom) => canvas.fill(&gfx.rounded(plate, 0.0)?.cast()?, &canvas.gradient(plate, (0.0, 1.0), &[(0.0, top), (1.0, bottom)])?),
        }
        sign.paint(gfx, canvas, plate)
    })
}

/// Paints inside the iOS corners of the plate.
fn draw(gfx: &Gfx, size: usize, paint: impl FnOnce(&Canvas, Rect) -> Result<()>) -> Result<Picture> {
    let canvas = gfx.canvas(size, size)?;
    let plate = plate(size);
    canvas.draw(|c| c.clipped(&gfx.squircle(plate)?.cast()?, || paint(c, plate)))?;
    canvas.picture()
}

impl Sign {
    fn paint(&self, gfx: &Gfx, canvas: &Canvas, plate: Rect) -> Result<()> {
        if let Some(shadow) = &self.shadow {
            let (opacity, down, larger) = if self.photo { (0.45, 0.0, 1.0) } else { (0.3, canvas.height as f32 / 48.0, 1.03) };
            canvas.image(&canvas.sprite(shadow.clone())?, fit(shadow, plate.offset(0.0, down), self.scale * larger), opacity)?;
        }
        let picture = || canvas.image(&canvas.sprite(self.picture.clone())?, fit(&self.picture, plate, self.scale), 1.0);
        if self.framed { canvas.clipped(&gfx.squircle(plate.inflate(-plate.w * 0.1))?.cast()?, picture) } else { picture() }
    }
}

/// The icon of a folder in all sizes. `items` are the first nine pictures, 48 or 64 pixels wide; a missing one leaves a hole.
pub fn folder_icon(gfx: &Gfx, items: &[Option<Picture>], style: &Style, backdrop: Option<Backdrop>) -> Result<Vec<u8>> {
    let sizes = ico::SIZES.iter().map(|&size| folder(gfx, size, items, style.density as f32, style.dark_glass(), backdrop));
    ico::pack(gfx, &sizes.collect::<Result<Vec<_>>>()?)
}

/// How much darker glass has to be over a wallpaper of this brightness. Rises gently, without a point where it switches.
pub fn dimming(brightness: f32) -> f32 {
    let t = ((brightness - 0.2) / 0.8).clamp(0.0, 1.0);
    0.62 * t * t * (3.0 - 2.0 * t)
}

/// The part of an icon of this size that is painted.
pub fn plate(size: usize) -> Rect {
    let size = size as f32;
    Rect::new(0.0, 0.0, size, size).inflate(-(size * 0.04).round_ties_even())
}

/// Glass on an icon can only be painted: a clear plate, light from the top left and a rim that catches it.
pub fn draw_glass(gfx: &Gfx, canvas: &Canvas, plate: Rect, density: f32, dark: bool, backdrop: Option<Backdrop>) -> Result<()> {
    let line = (canvas.width as f32 / 64.0).max(1.0);
    let shape = gfx.squircle(plate)?.cast()?;
    if dark {
        canvas.fill(&shape, &canvas.solid(argb(34.0 + 166.0 * density, 0x101014))?);
    }
    let average = backdrop.map_or(0.0, Backdrop::average);
    if let Some(backdrop) = backdrop.filter(|_| average > 0.0) {
        canvas.fill(&shape, &canvas.pattern(&shade(backdrop), plate)?);
    }
    let gloss = if dark { 0.5 } else { 1.0 } * (1.0 - 0.55 * average);
    let solid = if dark { 0.0 } else { density * density };
    let (top, bottom) = ((40.0 + 96.0 * density + 60.0 * solid) * gloss, (12.0 + 48.0 * density + 100.0 * solid) * gloss);
    canvas.fill(&shape, &canvas.gradient(plate, (0.0, 1.0), &[(0.0, argb(top, 0xFFFFFF)), (1.0, argb(bottom, 0xFFFFFF))])?);
    // A dark hairline outside the bright rim shows the glass on white.
    canvas.stroke(&gfx.squircle(plate.inflate(-line / 2.0))?.cast()?, &canvas.solid(0x48000000)?, line);
    let place = plate.inflate(-line * 1.4);
    let rim = canvas.gradient(place.inflate(line / 2.0), (0.7071, 0.7071), &[(0.0, 0xF0FFFFFF), (0.35, 0x50FFFFFF), (0.65, 0x40FFFFFF), (1.0, 0xC0FFFFFF)])?;
    canvas.stroke(&gfx.squircle(place)?.cast()?, &rim, line);
    Ok(())
}

/// The dimming all over a tile, flowing from corner to corner.
fn shade(backdrop: Backdrop) -> Picture {
    const SIZE: usize = 16;
    let mut shade = Picture::new(SIZE, SIZE);
    for (i, pixel) in shade.pixels.chunks_exact_mut(4).enumerate() {
        let at = |v: usize| (v as f32 + 0.5) / SIZE as f32;
        let alpha = dimming(backdrop.at(at(i % SIZE), at(i / SIZE)));
        pixel.copy_from_slice(&[20.0, 16.0, 16.0, 255.0].map(|v: f32| (v * alpha) as u8));
    }
    shade
}

/// `HSL` of SPEC 10.4, as 0xFFRRGGBB.
pub fn hsl(hue: f64, saturation: f64, lightness: f64) -> u32 {
    let channel = |n: f64| {
        let k = (n + hue / 30.0) % 12.0;
        let value = lightness - saturation * lightness.min(1.0 - lightness) * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
        (255.0 * value).round_ties_even() as u32
    };
    0xFF000000 | channel(0.0) << 16 | channel(8.0) << 8 | channel(4.0)
}

/// Where a picture goes that lies in the middle of a plate and takes up `scale` of it.
fn fit(picture: &Picture, plate: Rect, scale: f32) -> Rect {
    let by = plate.w * scale / picture.width.max(picture.height) as f32;
    let (w, h) = (picture.width as f32 * by, picture.height as f32 * by);
    Rect::new(plate.x + (plate.w - w) / 2.0, plate.y + (plate.h - h) / 2.0, w, h)
}

/// Where a picture lies on the icon of a folder: the first nine, in rows of three.
pub fn slot(size: usize, i: usize) -> Rect {
    let plate = plate(size);
    let mini = (plate.w * 0.25).floor();
    let gap = (plate.w * 0.055).round_ties_even().max(1.0);
    let start = ((size as f32 - 3.0 * mini - 2.0 * gap) / 2.0).floor();
    let at = |n: usize| start + n as f32 * (mini + gap);
    Rect::new(at(i % 3), at(i / 3), mini, mini)
}

/// The icon of a folder with up to nine pictures of what is in it.
pub fn folder(gfx: &Gfx, size: usize, items: &[Option<Picture>], density: f32, dark: bool, backdrop: Option<Backdrop>) -> Result<Picture> {
    let canvas = gfx.canvas(size, size)?;
    let plate = plate(size);
    canvas.draw(|c| {
        draw_glass(gfx, c, plate, density, dark, backdrop)?;
        for (i, item) in items.iter().take(9).enumerate() {
            let Some(item) = item else { continue };
            let to = slot(size, i);
            // On purpose not as in C#, which skips pixels here: smoother, but paler on small icons. Filling the square with `pattern(item, square)` gives the old look.
            let small = item.shrunk((to.w as usize).min(item.width), (to.h as usize).min(item.height));
            c.image(&c.sprite(small)?, to, 1.0)?;
        }
        Ok(())
    })?;
    canvas.picture()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Com;
    use crate::sign::painted;

    /// Check 21 and the numbers of SPEC 21.
    #[test]
    fn dimming_rises_gently() {
        let steps: Vec<f32> = (0..=20).map(|i| dimming(i as f32 / 20.0)).collect();
        assert!(steps[0] == 0.0 && steps[20] > 0.5 && steps.windows(2).all(|s| (0.0..0.07).contains(&(s[1] - s[0]))));
        for (i, value) in [(5, 0.0070), (10, 0.1962), (15, 0.4762), (20, 0.62)] {
            assert!((steps[i] - value).abs() < 0.0001);
        }
    }

    #[test]
    fn colours_by_hue() {
        let of = |h, l| hsl(h, 0.7, l) & 0xFFFFFF;
        assert_eq!([of(0.0, 0.5), of(210.0, 0.5), of(210.0, 0.66), of(300.0, 0.7)], [0xD92626, 0x2680D9, 0x6CA8E5, 0xE87DE8]);
    }
    /// 100 pixels wide: a round sign of this radius in the middle.
    fn on(ground: u32, sign: u32, radius: i32) -> Image {
        painted(100, |x, y| if from_middle(x, y) < radius * radius { sign } else { ground })
    }

    fn from_middle(x: usize, y: usize) -> i32 {
        (x as i32 - 50).pow(2) + (y as i32 - 50).pow(2)
    }

    fn photo() -> Image {
        painted(100, |x, y| 0xFF000000 | (x as u32 * 2) << 16 | (y as u32) << 8 | (x * y % 100) as u32)
    }

    fn disc() -> Image {
        painted(100, |x, y| match from_middle(x, y) {
            0..625 => 0xFFFFFFFF,
            625..2500 => 0xFFFF8020,
            _ => 0,
        })
    }

    fn style(look: Look) -> Style {
        Style { look, ..Style::default() }
    }

    fn composed(source: Image, style: &Style) -> (Ground, Sign) {
        Drawing::new(source).unwrap().compose(style)
    }

    /// Blue, green, red, alpha.
    fn pixel(picture: &Picture, x: usize, y: usize) -> [u8; 4] {
        picture.pixels[(y * picture.width + x) * 4..][..4].try_into().unwrap()
    }

    /// Light and Dark of SPEC 10.4.
    #[test]
    fn opaque_grounds() {
        let ground = |source: Image| [Look::Light, Look::Dark].map(|look| composed(source.clone(), &style(look)).0);
        assert_eq!(ground(on(0xFF050505, 0xFFFFFFFF, 30)), [DARK; 2]); // ours instead of black and white
        assert_eq!(ground(on(0xFFFFFFFF, 0xFFC02020, 30)), [LIGHT; 2]);
        assert_eq!(ground(on(0xFF2060C0, 0xFFFFFFFF, 30)), [Ground::Colors(0xFF2060C0, 0xFF2060C0); 2]);
        assert_eq!(ground(disc()), [Ground::Colors(0xFFFF8721, 0xFFEA751D); 2]);
        assert_eq!(ground(on(0, 0xFF101820, 30)), [LIGHT; 2]); // free standing signs
        assert_eq!(ground(on(0, 0xFFF8F8F0, 30)), [DARK; 2]);
        assert_eq!(ground(on(0, 0xFF2060C0, 30)), [LIGHT, DARK]);

        let sign = |source: Image| composed(source, &style(Look::Dark)).1;
        let black = sign(on(0xFF050505, 0xFFFFFFFF, 30));
        assert_eq!((black.scale, pixel(&black.picture, 5, 5)[3], pixel(&black.picture, 50, 50)), (1.08, 0, [255; 4])); // its ground is gone
        let white = sign(on(0xFFFFFFFF, 0xFF101010, 30));
        assert_eq!((pixel(&white.picture, 5, 5)[3], pixel(&white.picture, 50, 50)), (0, [16, 16, 16, 255])); // a dark sign stays dark
        assert_eq!((sign(disc()).scale, sign(on(0, 0xFF2060C0, 30)).scale, sign(photo()).scale), (1.0, 0.72, 1.08));
        let own = sign(on(0, 0xFF2060C0, 30));
        assert_eq!((own.picture.width, pixel(&own.picture, 29, 29), own.shadow.is_none()), (59, [0xC0, 0x60, 0x20, 255], true));
        assert!(Drawing::new(painted(100, |_, _| 0)).is_none());
    }

    #[test]
    fn signs_on_glass() {
        let glass = |source: Image, colored: bool| {
            let (ground, sign) = composed(source, &Style { colored, ..style(Look::Clear) });
            assert_eq!(ground, Ground::Glass);
            sign
        };
        // Everything becomes white, with a dark copy below.
        for source in [on(0xFF2060C0, 0xFFF0F0F0, 30), on(0, 0xFF2060C0, 30), disc(), photo()] {
            let sign = glass(source, false);
            let shadow = sign.shadow.unwrap();
            let (above, below) = (pixel(&sign.picture, sign.picture.width / 2, sign.picture.height / 2), pixel(&shadow, shadow.width / 2, shadow.height / 2));
            assert!(above[0] == above[3] && above[3] > 60 && below == [0, 0, 0, above[3]] && !sign.framed);
        }
        // With their own colours signs lose their plain ground and dark ones are still white.
        let sign = glass(on(0xFF2060C0, 0xFFC02020, 30), true);
        assert_eq!((pixel(&sign.picture, 50, 50), pixel(&sign.picture, 5, 5)[3], sign.shadow.is_some()), ([0x20, 0x20, 0xC0, 255], 0, true));
        let dark = glass(on(0, 0xFF101820, 30), true);
        assert_eq!((pixel(&dark.picture, 29, 29), dark.shadow.is_some()), ([255; 4], true));
        let own = glass(on(0, 0xFF2060C0, 30), true);
        assert_eq!((pixel(&own.picture, 29, 29), own.shadow.is_some(), own.scale), ([0xC0, 0x60, 0x20, 255], false, 0.72));
        // A photo becomes a smaller tile.
        let photo = glass(photo(), true);
        assert!(photo.framed && photo.shadow.is_none() && photo.scale == 0.8 && photo.picture.width == 100);
    }

    #[test]
    fn tinted_signs() {
        let tinted = |bright| composed(on(0, 0xFF101820, 30), &Style { bright, ..style(Look::Tinted) });
        let (ground, sign) = tinted(false);
        assert_eq!((ground, pixel(&sign.picture, 29, 29)), (Ground::Colors(0xFF2E2E32, 0xFF121214), [0xE8, 0xB2, 0x7D, 255]));
        let (ground, sign) = tinted(true);
        assert_eq!((ground, pixel(&sign.picture, 29, 29)), (Ground::Colors(0xFF6CA8E5, 0xFF2680D9), [255; 4]));
        let plain = composed(on(0xFF2060C0, 0xFFF0F0F0, 30), &style(Look::Tinted)).1;
        assert_eq!((pixel(&plain.picture, 5, 5)[3], pixel(&plain.picture, 50, 50)[3]), (0, 255));
    }

    #[test]
    fn tiles_are_painted() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let photo = Drawing::new(photo()).unwrap();
        let blue = Drawing::new(on(0xFF2060C0, 0xFFFFFFFF, 30)).unwrap();
        let tile = blue.tile(&gfx, 100, &style(Look::Dark), None).unwrap();
        assert_eq!((tile.width, tile.height, pixel(&tile, 50, 50), pixel(&tile, 6, 50)), (100, 100, [255; 4], [0xC0, 0x60, 0x20, 255]));
        assert_eq!((pixel(&tile, 5, 5)[3], pixel(&tile, 3, 50)[3]), (0, 0)); // the corner and the margin of 4 %

        // The dark copy of a photo lies right below it, that of a sign a little lower.
        let clear = Style { look: Look::Clear, density: 0.0, ..Style::default() };
        let glass = blue.tile(&gfx, 96, &clear, None).unwrap();
        assert!(pixel(&glass, 48, 77)[0] < pixel(&glass, 48, 20)[0]);

        // A small photo leaves glass around it.
        let framed = photo.tile(&gfx, 100, &Style { colored: true, ..clear.clone() }, None).unwrap();
        assert!(pixel(&framed, 9, 50)[3] < 255 && pixel(&framed, 16, 50)[3] == 255 && pixel(&framed, 16, 16)[3] < 255);

        // Glass over a bright wallpaper is darker, but only there.
        let over = |corners| Drawing::new(on(0, 0xFFFFFFFF, 10)).unwrap().tile(&gfx, 96, &clear, Some(Backdrop(corners))).unwrap();
        let (dark, right) = (over([0; 4]), over([0, 8, 0, 8]));
        assert!(pixel(&right, 80, 48)[3] > pixel(&dark, 80, 48)[3] + 50 && pixel(&right, 15, 48)[3].abs_diff(pixel(&dark, 15, 48)[3]) < 10);
        assert!(over([0; 4]) == Drawing::new(on(0, 0xFFFFFFFF, 10)).unwrap().tile(&gfx, 96, &clear, None).unwrap());

        // The layers together are the tile.
        let layers = blue.layers(&gfx, &style(Look::Dark)).unwrap();
        assert_eq!((layers.ground, layers.sign.width), (Ground::Colors(0xFF2060C0, 0xFF2060C0), 256));
        assert_eq!((pixel(&layers.sign, 128, 128), pixel(&layers.sign, 2, 128)[3]), ([255; 4], 0));
        let layers = photo.layers(&gfx, &clear).unwrap();
        assert!(layers.ground == Ground::Glass && pixel(&layers.sign, 2, 2)[3] == 0 && pixel(&layers.sign, 128, 128)[3] > 0);
    }

    #[test]
    fn icons_have_all_sizes() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let folder = crate::place::TestFolder::new();
        let drawing = Drawing::new(source_of(r"C:\Windows\regedit.exe".as_ref()).unwrap()).unwrap();
        let tile = drawing.icon(&gfx, &style(Look::Clear), Some(Backdrop([2, 4, 6, 8]))).unwrap();
        for icon in [tile, folder_icon(&gfx, &[None, Some(drawing.tile(&gfx, 64, &style(Look::Dark), None).unwrap())], &style(Look::Dark), None).unwrap()] {
            std::fs::write(folder.join("a.ico"), icon).unwrap();
            let load = |size| ico::load(&gfx, &folder.join("a.ico"), size).unwrap();
            assert_eq!(ico::SIZES.map(|size| load(size).width), ico::SIZES);
            assert!(load(48).pixels[(24 * 48 + 24) * 4 + 3] > 0);
        }
        assert!(source_of(&folder.join("none.exe")).is_none());
    }

    #[test]
    fn small_icons_are_asked_for_in_their_own_size() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let folder = crate::place::TestFolder::new();
        // A shortcut whose icon file has nothing larger than 32 pixels.
        let picture = painted(32, |_, _| 0xFF2060C0).premultiplied();
        std::fs::write(folder.join("small.ico"), ico::pack(&gfx, &[picture]).unwrap()).unwrap();
        let (file, link) = (folder.join("a.lnk"), shell::Link::new().unwrap());
        link.set_target(r"C:\Windows\regedit.exe").unwrap();
        link.set_icon(folder.join("small.ico"), 0).unwrap();
        link.save(&file).unwrap();
        assert_eq!(shell::image(&file, 256, SIIGBF_RESIZETOFIT).unwrap().width, 256);
        assert_eq!(source_of(&file).unwrap().width, 48);
    }
}
