//! The card an icon grows into while its program opens, one frame at a time (SPEC 16.5).
//! From the probe: 1 to 2.5 ms a frame on a full screen.

use crate::{
    gfx::{Canvas, Dib, Gfx, Picture, Rect, Sprite, argb},
    glass,
    style::Style,
    tile::{Ground, Layers, dimming},
};
use windows::core::{Interface, Result};

pub struct CardFrames {
    canvas: Canvas,
    dib: Dib,
    ground: Ground,
    sign: Sprite,
    /// The frosted screen under the whole window. Nothing until it arrives; the card is hardly larger than the icon by then.
    behind: Picture,
    /// So that a white sign stands out from a white screen: what the icon begins with, and what the card ends with.
    dimming: (f32, f32),
    /// Over the glass.
    veil: u32,
    icon: Rect,
    scale: f32,
}

/// 0..1, slow at both ends.
pub fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

impl CardFrames {
    /// `icon` is the plate of the icon in the window, `dimming` that of its tile.
    pub fn new(gfx: &Gfx, size: (usize, usize), layers: Layers, style: &Style, dimming: f32, icon: Rect, scale: f32) -> Result<CardFrames> {
        let canvas = gfx.canvas(size.0, size.1)?;
        Ok(CardFrames {
            dib: Dib::new(size.0, size.1)?,
            sign: canvas.sprite(layers.sign)?,
            canvas,
            ground: layers.ground,
            behind: Picture::new(1, 1),
            dimming: (dimming, 0.0),
            veil: argb(26.0 + 120.0 * style.density as f32, if style.dark_glass() { 0x0C0C10 } else { 0xFFFFFF }),
            icon,
            scale,
        })
    }

    /// The frosted screen has arrived.
    pub fn set_behind(&mut self, behind: Picture) {
        self.dimming.1 = dimming(glass::brightness(&behind.pixels));
        self.behind = behind;
    }

    /// `pane` is where the card is now, `target` where it is going: the window of the program, which may still move.
    /// The card fades away, `leaving` from 0 to 1, by the opacity its window is shown with; the sign is quicker.
    pub fn frame(&mut self, gfx: &Gfx, pane: Rect, target: Rect, leaving: f32) -> Result<&mut Dib> {
        let grown = ((pane.w - self.icon.w) / (target.w - self.icon.w).max(1.0)).clamp(0.0, 1.0);
        let radius = (self.icon.w * 0.27 * (1.0 - grown) + (9.0 * grown + 26.0 * (std::f32::consts::PI * grown).sin()) * self.scale).min(pane.h / 2.0);

        let full = self.icon.w / 0.92; // the picture includes the margin around the plate
        let rest = (180.0 * self.scale).min(target.w.min(target.h) * 0.5);
        let size = full + (rest - full) * ease((grown * 1.5).min(1.0));
        let (x, y) = pane.center();
        self.canvas.draw(|c| {
            let shape = gfx.rounded(pane, radius)?.cast()?;
            match self.ground {
                Ground::Colors(top, bottom) => c.fill(&shape, &c.gradient(pane, (0.0, 1.0), &[(0.0, top), (1.0, bottom)])?),
                Ground::Glass => {
                    // Darkened while still small, so that the card is filled only once.
                    let mut ground = self.behind.clone();
                    let (icon, screen) = self.dimming;
                    tint(&mut ground, argb(255.0 * (icon + (screen - icon) * grown), 0x101014));
                    tint(&mut ground, self.veil);
                    let all = Rect::new(0.0, 0.0, c.width as f32, c.height as f32); // the picture stays put while the card grows over it
                    c.fill(&shape, &c.pattern(&ground, all)?);
                    let edge = pane.inflate(-0.6 * self.scale);
                    // Over the pane: as in WPF, the gradient spans the line with its whole width.
                    let rim = c.gradient(pane, (0.7071, 0.7071), &[(0.0, 0xE0FFFFFF), (0.35, 0x40FFFFFF), (0.65, 0x30FFFFFF), (1.0, 0xB0FFFFFF)])?;
                    c.stroke(&gfx.rounded(edge, radius)?.cast()?, &rim, 1.2 * self.scale);
                }
            }
            c.image(&self.sign, Rect::new(x - size / 2.0, y - size / 2.0, size, size), 1.0 - ease((leaving * 2.0).min(1.0)))
        })?;
        self.canvas.copy_to(&mut self.dib)?;
        Ok(&mut self.dib)
    }
}

/// Lays a colour over a picture, premultiplied like all that is drawn.
fn tint(picture: &mut Picture, argb: u32) {
    let alpha = argb >> 24;
    for pixel in picture.pixels.chunks_exact_mut(4) {
        for (c, value) in pixel.iter_mut().enumerate() {
            let part = if c == 3 { 255 } else { argb >> (8 * c) & 255 };
            *value = ((*value as u32 * (255 - alpha) + part * alpha + 127) / 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Com;
    use crate::style::Look;

    const ICON: Rect = Rect::new(60.0, 60.0, 66.0, 66.0);
    const TARGET: Rect = Rect::new(100.0, 80.0, 500.0, 300.0);

    /// A sign of one colour in the middle of 256 pixels, on a ground.
    fn frames(gfx: &Gfx, ground: Ground, look: Look, bright: bool, dimming: f32) -> CardFrames {
        let mut sign = Picture::new(256, 256);
        for (i, pixel) in sign.pixels.chunks_exact_mut(4).enumerate() {
            if (100..156).contains(&(i % 256)) && (100..156).contains(&(i / 256)) {
                pixel.copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        CardFrames::new(gfx, (640, 400), Layers { ground, sign }, &Style { look, bright, ..Style::default() }, dimming, ICON, 1.0).unwrap()
    }

    fn pixel(dib: &mut Dib, x: usize, y: usize) -> [u8; 4] {
        dib.pixels()[(y * 640 + x) * 4..][..4].try_into().unwrap()
    }

    #[test]
    #[ignore = "measures"]
    fn how_long_a_card_takes() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        for (what, ground, look) in [("colours", Ground::Colors(0xFFFFFFFF, 0xFF000000), Look::Light), ("glass", Ground::Glass, Look::Clear)] {
            let whole = Rect::new(0.0, 0.0, 2560.0, 1392.0);
            let layers = Layers { ground, sign: Picture::new(256, 256) };
            let mut card = CardFrames::new(&gfx, (2560, 1392), layers, &Style { look, ..Style::default() }, 0.0, ICON, 1.0).unwrap();
            card.set_behind(Picture::new(256, 139));
            for share in [0.1, 0.3, 0.6, 0.9] {
                let begun = std::time::Instant::now();
                (0..20).for_each(|_| _ = card.frame(&gfx, ICON.between(whole, share), whole, 0.0).unwrap());
                println!("card of {what}, {share} of the way: {:?} a frame", begun.elapsed() / 20);
            }
        }
    }

    #[test]
    fn an_opaque_card_has_the_ground_of_its_tile() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let mut card = frames(&gfx, Ground::Colors(0xFFFFFFFF, 0xFF000000), Look::Light, false, 0.0);
        let dib = card.frame(&gfx, TARGET, TARGET, 0.0).unwrap();
        assert!(pixel(dib, 120, 90)[0] > 240 && pixel(dib, 120, 370)[0] < 15);
        assert_eq!((pixel(dib, 350, 230), pixel(dib, 50, 50), pixel(dib, 101, 81)), ([0, 0, 255, 255], [0; 4], [0; 4])); // sign, outside, corner
        // The sign is gone half way; the ground goes with the window.
        let dib = card.frame(&gfx, TARGET, TARGET, 0.5).unwrap();
        let middle = pixel(dib, 350, 230);
        assert!(middle[0] == middle[2] && middle[3] == 255, "{middle:?}");
    }

    /// The arithmetic of SPEC 16.5 for one pixel.
    #[test]
    fn glass_begins_without_the_screen_and_ends_dimmed() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let near = |found: [u8; 4], expected: [f32; 4]| assert!(found.iter().zip(expected).all(|(f, e)| (*f as f32 - e).abs() < 1.6), "{found:?} {expected:?}");
        let over = |below: [f32; 4], color: [f32; 3], alpha: f32| -> [f32; 4] {
            std::array::from_fn(|c| below[c] * (1.0 - alpha) + if c == 3 { 255.0 } else { color[c] } * alpha)
        };
        for (bright, veil) in [(false, [16.0, 12.0, 12.0]), (true, [255.0; 3])] {
            let mut card = frames(&gfx, Ground::Glass, Look::Clear, bright, 0.4);
            let start = over(over([0.0; 4], [20.0, 16.0, 16.0], 102.0 / 255.0), veil, 86.0 / 255.0);
            near(pixel(card.frame(&gfx, ICON, TARGET, 0.0).unwrap(), 93, 70), start);

            let mut screen = Picture::new(64, 40);
            screen.pixels.fill(255);
            card.set_behind(screen);
            let end = over(over([255.0; 4], [20.0, 16.0, 16.0], 158.0 / 255.0), veil, 86.0 / 255.0);
            near(pixel(card.frame(&gfx, TARGET, TARGET, 0.0).unwrap(), 150, 200), end);
        }
    }
}
