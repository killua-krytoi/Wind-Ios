//! Pixels behind the panel and the way thick glass bends them. Worked out on the processor, pixel by pixel.

use crate::gfx::{Dib, Picture, Rect, blur};
use windows::{Win32::Foundation::RECT, core::Result};

/// The screen as behind frosted glass, for large areas: very small and blurred; whoever draws it stretches it again.
pub fn frosted(x: i32, y: i32, width: i32, height: i32) -> Result<Picture> {
    const BY: i32 = 10;
    let mut small = Dib::new((width / BY).max(1) as usize, (height / BY).max(1) as usize)?;
    small.capture(x, y, width, height)?; // Windows shrinks it, so there is never a copy in full size
    let mut picture = Picture { width: small.width, height: small.height, pixels: small.pixels().to_vec() };
    blur(&mut picture.pixels, picture.width, picture.height, 2.45);
    Ok(picture)
}

/// Average brightness, 0..1.
pub fn brightness(pixels: &[u8]) -> f32 {
    let mut sum = [0u64; 3];
    for pixel in pixels.chunks_exact(4) {
        for c in 0..3 {
            sum[c] += pixel[c] as u64;
        }
    }
    (0.114 * sum[0] as f64 + 0.587 * sum[1] as f64 + 0.299 * sum[2] as f64) as f32 / (pixels.len() / 4).max(1) as f32 / 255.0
}

/// Paints an area over with a blend of the pixels around it, in place (SPEC 13.4): a desktop icon that turns into the panel
/// must not show through its glass. The area may lie partly or wholly outside.
pub fn erase(pixels: &mut [u8], width: usize, height: usize, area: RECT) {
    // The blend needs a pixel on every side.
    let cut = |from: i32, to: i32, size: usize| (from.max(1) as usize, to.clamp(1, (size as i32 - 1).max(1)) as usize);
    let ((left, right), (top, bottom)) = (cut(area.left, area.right, width), cut(area.top, area.bottom, height));
    if left >= right || top >= bottom {
        return;
    }
    let at = |x: usize, y: usize| (y * width + x) * 4;
    for y in top..bottom {
        let fy = (y - top + 1) as f32 / (bottom - top + 1) as f32;
        for x in left..right {
            let fx = (x - left + 1) as f32 / (right - left + 1) as f32;
            for c in 0..4 {
                let across = pixels[at(left - 1, y) + c] as f32 * (1.0 - fx) + pixels[at(right, y) + c] as f32 * fx;
                let down = pixels[at(x, top - 1) + c] as f32 * (1.0 - fy) + pixels[at(x, bottom) + c] as f32 * fy;
                pixels[at(x, y) + c] = ((across + down) / 2.0) as u8;
            }
        }
    }
}

/// Draws the piece of glass `pane` over `source` into `target`; pixels outside the pane are left alone.
/// The flat middle stays as it is. In a rim as wide as the corner radius the surface curves down,
/// so each pixel shows a point further inside; red and blue bend differently, which gives the coloured fringe.
pub fn refract(source: &[u8], target: &mut [u8], width: usize, height: usize, pane: Rect, radius: f32) {
    assert!(width > 1 && height > 1 && source.len() == width * height * 4 && target.len() == source.len());
    let (left, right) = (pane.x.max(0.0) as usize, ((pane.x + pane.w).ceil() as usize).min(width));
    let (top, bottom) = (pane.y.max(0.0) as usize, ((pane.y + pane.h).ceil() as usize).min(height));
    let (center_x, center_y) = pane.center();
    if left >= right || top >= bottom {
        return;
    }
    let inside = left * 4..right * 4;
    for (y, line) in target.chunks_exact_mut(width * 4).enumerate().take(bottom).skip(top) {
        line[inside.clone()].copy_from_slice(&source[y * width * 4..][inside.clone()]);
        let cy = y as f32 + 0.5 - center_y;
        let qy = (cy.abs() - (pane.h / 2.0 - radius)).max(0.0);
        for x in left..right {
            let cx = x as f32 + 0.5 - center_x;
            let qx = (cx.abs() - (pane.w / 2.0 - radius)).max(0.0);
            if qx == 0.0 && qy == 0.0 {
                continue; // the flat middle
            }
            let from_corner = (qx * qx + qy * qy).sqrt();
            if from_corner > radius {
                continue; // outside the rounded corner
            }
            let t = from_corner / radius; // 0 where the rim starts, 1 at the edge
            let shift = 2.0 * radius * (1.0 - (1.0 - t * t).sqrt());
            let (nx, ny) = (qx.copysign(cx) / from_corner, qy.copysign(cy) / from_corner);
            for c in 0..3 {
                let bend = shift * (1.0 + 0.1 * (c as f32 - 1.0));
                line[x * 4 + c] = sample(source, width, height, x as f32 - nx * bend, y as f32 - ny * bend, c);
            }
        }
    }
}

fn sample(pixels: &[u8], width: usize, height: usize, x: f32, y: f32, channel: usize) -> u8 {
    let (x, y) = (x.clamp(0.0, width as f32 - 1.001), y.clamp(0.0, height as f32 - 1.001));
    let (left, top) = (x as i32, y as i32); // much faster than usize
    let (fx, fy) = (x - left as f32, y - top as f32);
    let i = (top as usize * width + left as usize) * 4 + channel;
    let (above, below) = (&pixels[i..i + 5], &pixels[i + width * 4..][..5]);
    let along = |row: &[u8]| row[0] as f32 * (1.0 - fx) + row[4] as f32 * fx;
    (along(above) * (1.0 - fy) + along(below) * fy) as i32 as u8
}

/// The glass of a panel. `scale` is device pixels per unit of 1/96 inch.
pub struct Pane {
    pub rect: Rect,
    pub radius: f32,
    pub tint: u32, // 0xAARRGGBB
    pub scale: f32,
}

impl Pane {
    /// One finished frame: shadow, bent and softened backdrop, tint, inner glow and the bright rim, lit from the top left.
    /// `behind` is what lies under the window, `frame` becomes its premultiplied picture. Both are opaque up to the pane's edge.
    pub fn paint(&self, behind: &Picture, frame: &mut Picture) {
        let (width, height, s) = (behind.width, behind.height, self.scale);
        frame.pixels.copy_from_slice(&behind.pixels);
        refract(&behind.pixels, &mut frame.pixels, width, height, self.rect, self.radius);
        blur(&mut frame.pixels, width, height, s);

        // How far a pixel is from the edge says how much of each layer it gets; the tables hold that in steps of an eighth.
        const REACH: f32 = 32.0;
        let table = |f: &dyn Fn(f32) -> f32| -> Vec<f32> { (0..=(2.0 * REACH * s * 8.0) as usize).map(|i| f(i as f32 / 8.0 - REACH * s)).collect() };
        let look = |table: &[f32], d: f32| table[(((d + REACH * s) * 8.0 + 0.5) as i32 as usize).min(table.len() - 1)];
        let cover = |d: f32| (0.5 - d).clamp(0.0, 1.0); // of a pixel by the inside of an edge
        let shadow = table(&|d| 0.35 * 0.5 * (1.0 - normal(d / (8.0 * s))));
        let glow = table(&|d| 0.35 * (normal((d + 6.0 * s) / (2.0 * s)) - normal((d + s) / (2.0 * s))));
        let rim = table(&|d| cover(d) - cover(d + 1.5 * s));
        const GLOW: [(f32, f32); 4] = [(0.0, 0xB0 as f32), (0.3, 0.0), (0.75, 0.0), (1.0, 0x80 as f32)];
        const RIM: [(f32, f32); 4] = [(0.0, 0xF0 as f32), (0.35, 0x40 as f32), (0.65, 0x30 as f32), (1.0, 0xC0 as f32)];

        let tint = [self.tint & 255, self.tint >> 8 & 255, self.tint >> 16 & 255].map(|v| v as f32);
        let veil = (self.tint >> 24) as f32 / 255.0;
        let cast = self.rect.offset(2.83 * s, 2.83 * s); // four units to the lower right
        let inner = 13.0 * s; // nothing but the tint further inside
        let middle = self.rect.inflate(-inner.max(self.radius)); // the same without looking closer
        for (y, row) in frame.pixels.chunks_exact_mut(width * 4).enumerate() {
            let py = y as f32 + 0.5;
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                let px = x as f32 + 0.5;
                if (middle.x..middle.x + middle.w).contains(&px) && (middle.y..middle.y + middle.h).contains(&py) {
                    for c in 0..3 {
                        pixel[c] = (pixel[c] as f32 * (1.0 - veil) + tint[c] * veil + 0.5) as u8;
                    }
                    continue; // opaque already
                }
                let d = distance(self.rect, self.radius, px, py);
                let inside = cover(d);
                let mut light = 0.0;
                if d > -inner && d < 6.0 * s {
                    let t = ((px - self.rect.x) / self.rect.w + (py - self.rect.y) / self.rect.h) / 2.0;
                    let (a, b) = (look(&glow, d) * ramp(&GLOW, t) / 255.0, look(&rim, d) * ramp(&RIM, t) / 255.0);
                    light = a + b - a * b;
                }
                let dark = if inside < 1.0 { look(&shadow, distance(cast, self.radius, px, py)) } else { 0.0 };
                for c in 0..3 {
                    let glass = pixel[c] as f32 * (1.0 - veil) + tint[c] * veil;
                    pixel[c] = (glass * inside * (1.0 - light) + 255.0 * light + 0.5) as i32 as u8;
                }
                let alpha = inside + (1.0 - inside) * dark;
                pixel[3] = (255.0 * (alpha + light - alpha * light) + 0.5) as i32 as u8;
            }
        }
    }
}

/// From a point to the edge of a rounded rectangle; negative inside.
fn distance(r: Rect, radius: f32, x: f32, y: f32) -> f32 {
    let (cx, cy) = r.center();
    let (qx, qy) = ((x - cx).abs() - r.w / 2.0 + radius, (y - cy).abs() - r.h / 2.0 + radius);
    if qx <= 0.0 || qy <= 0.0 { qx.max(qy) - radius } else { (qx * qx + qy * qy).sqrt() - radius }
}

/// The value of a gradient at `t`.
fn ramp(stops: &[(f32, f32); 4], t: f32) -> f32 {
    let next = stops.iter().position(|s| s.0 >= t).unwrap_or(3).max(1);
    let ((from, a), (to, b)) = (stops[next - 1], stops[next]);
    a + (b - a) * ((t - from) / (to - from)).clamp(0.0, 1.0)
}

/// How much of a normal distribution lies below `x`.
fn normal(x: f32) -> f32 {
    let t = 1.0 / (1.0 + 0.2316419 * x.abs());
    let tail = 0.39894228 * (-x * x / 2.0).exp() * t * (0.31938153 + t * (-0.35656378 + t * (1.7814779 + t * (-1.8212559 + t * 1.3302744))));
    if x > 0.0 { 1.0 - tail } else { tail }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every byte of a pixel is its x.
    fn ramp() -> Vec<u8> {
        (0..200 * 120).flat_map(|i| [(i % 200) as u8; 4]).collect()
    }

    /// Checks 38 to 40, and the numbers of SPEC 21.
    #[test]
    fn glass_bends_as_measured() {
        let source = ramp();
        let mut target = source.clone();
        refract(&source, &mut target, 200, 120, Rect::new(8.0, 8.0, 184.0, 104.0), 32.0);
        let row = |c: usize| -> Vec<u8> { (6..43).map(|x| target[(60 * 200 + x) * 4 + c]).collect() };
        assert_eq!(row(0), [6, 7, 55, 49, 45, 42, 40, 38, 36, 35, 34, 33, 32, 32, 31, 31, 31, 31, 31, 31, 31, 31, 31, 32, 32, 33, 33, 34, 34, 35, 36, 37, 38, 39, 40, 41, 42]);
        assert_eq!(row(2), [6, 7, 66, 58, 53, 49, 46, 43, 41, 40, 38, 37, 36, 35, 34, 33, 33, 33, 32, 32, 32, 32, 32, 32, 33, 33, 33, 34, 35, 35, 36, 37, 38, 39, 40, 41, 42]);
        let at = |x: usize| target[(60 * 200 + x) * 4];
        assert!(at(100) == 100 && at(9) > 30 && at(190) < 169 && at(3) == 3);
    }

    /// Checks 41 and 42.
    #[test]
    fn an_icon_is_painted_over() {
        let mut pixels = ramp();
        for y in 40..60 {
            pixels[(y * 200 + 80) * 4..][..80].fill(255);
        }
        erase(&mut pixels, 200, 120, RECT { left: 80, top: 40, right: 100, bottom: 60 });
        assert!(pixels[(50 * 200 + 90) * 4].abs_diff(90) <= 1);
        for (left, top, right, bottom) in [(-30, 90, 30, 150), (300, 300, 400, 400), (-50, -50, -10, -10), (0, 0, 200, 120)] {
            erase(&mut pixels, 200, 120, RECT { left, top, right, bottom });
        }
        erase(&mut [0; 4], 1, 1, RECT { left: 0, top: 0, right: 1, bottom: 1 });
    }
}
