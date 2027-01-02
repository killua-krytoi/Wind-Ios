//! Drawing in memory: Direct2D's software renderer on WIC bitmaps, DirectWrite for text, a DIB section for the window.
//! Everything is measured in device pixels. Colours are 0xAARRGGBB, not premultiplied; pixels are premultiplied BGRA without row padding.
//! COM must be initialised on the thread. A `Gfx` and what it makes stay on their thread; another thread makes its own.

use crate::shell::Image;
use std::{cell::RefCell, mem::ManuallyDrop, path::Path, ptr};
use windows::{
    Win32::{
        Foundation::{COLORREF, GENERIC_READ, HWND, POINT, SIZE},
        Graphics::{
            Direct2D::{Common::*, *},
            DirectWrite::*,
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::*,
            Imaging::*,
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, STREAM_SEEK_END, STREAM_SEEK_SET, StructuredStorage::CreateStreamOnHGlobal},
        UI::{Shell::SHCreateMemStream, WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow}},
    },
    core::*,
};
use windows_numerics::{Matrix3x2, Vector2};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }
    /// Larger by `by` on every side, or smaller if negative.
    pub fn inflate(self, by: f32) -> Self {
        Rect::new(self.x - by, self.y - by, self.w + 2.0 * by, self.h + 2.0 * by)
    }
    pub fn offset(self, x: f32, y: f32) -> Self {
        Rect::new(self.x + x, self.y + y, self.w, self.h)
    }
    pub fn center(self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    /// From this rectangle (0) to another (1), and beyond.
    pub fn between(self, to: Rect, t: f32) -> Self {
        let mix = |a: f32, b: f32| a + (b - a) * t;
        Rect::new(mix(self.x, to.x), mix(self.y, to.y), mix(self.w, to.w), mix(self.h, to.h))
    }
    fn d2d(self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }
    fn rounded(self, radius: f32) -> D2D1_ROUNDED_RECT {
        D2D1_ROUNDED_RECT { rect: self.d2d(), radiusX: radius, radiusY: radius }
    }
}

/// A colour with an alpha of 0..255; fractions are cut off, as in the C# version.
pub fn argb(alpha: f32, rgb: u32) -> u32 {
    (alpha as u8 as u32) << 24 | rgb
}

fn color(argb: u32) -> D2D1_COLOR_F {
    let part = |shift: u32| (argb >> shift & 255) as f32 / 255.0;
    D2D1_COLOR_F { r: part(16), g: part(8), b: part(0), a: part(24) }
}

const PIXELS: D2D1_PIXEL_FORMAT = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
const BITMAP: D2D1_BITMAP_PROPERTIES = D2D1_BITMAP_PROPERTIES { pixelFormat: PIXELS, dpiX: 96.0, dpiY: 96.0 };

/// A picture in memory, tied to no canvas.
#[derive(Clone, PartialEq)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl Picture {
    pub fn new(width: usize, height: usize) -> Self {
        Picture { width, height, pixels: vec![0; width * height * 4] }
    }

    /// A smaller copy: every pixel is the average of the area it covers. Sharper than drawing a sprite small, for pictures that stand still.
    pub fn shrunk(&self, width: usize, height: usize) -> Picture {
        assert!(0 < width && width <= self.width && 0 < height && height <= self.height);
        // Which old pixels go into a new one, and how much of each.
        let parts = |new: usize, from: usize, to: usize| {
            let step = from as f32 / to as f32;
            let (start, end) = (new as f32 * step, ((new + 1) as f32 * step).min(from as f32));
            (start as usize..(end.ceil() as usize).min(from)).map(move |i| (i, (end.min(i as f32 + 1.0) - start.max(i as f32)) / step))
        };
        let mut small = Picture::new(width, height);
        for (y, row) in small.pixels.chunks_exact_mut(width * 4).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                let mut sum = [0.5; 4]; // to round
                for (j, tall) in parts(y, self.height, height) {
                    for (i, wide) in parts(x, self.width, width) {
                        let old = &self.pixels[(j * self.width + i) * 4..][..4];
                        for c in 0..4 {
                            sum[c] += old[c] as f32 * tall * wide;
                        }
                    }
                }
                pixel.copy_from_slice(&sum.map(|v| v as u8));
            }
        }
        small
    }

    /// Half as large, rounded up: every pixel is the average of four, for which the last row and column are repeated if needed (SPEC 10.5).
    fn halved(&self) -> Picture {
        let mut half = Picture::new(self.width.div_ceil(2), self.height.div_ceil(2));
        let width = half.width;
        for (i, pixel) in half.pixels.chunks_exact_mut(4).enumerate() {
            let (left, top) = (i % width * 2, i / width * 2);
            let (right, below) = ((left + 1).min(self.width - 1), (top + 1).min(self.height - 1));
            for c in 0..4 {
                let at = |x, y| self.pixels[(y * self.width + x) * 4 + c] as u32;
                pixel[c] = ((at(left, top) + at(right, top) + at(left, below) + at(right, below) + 2) / 4) as u8;
            }
        }
        half
    }

    /// The soft shadow of what is on the picture, in one colour. The picture needs an empty margin of three sigma.
    pub fn shadow(&self, rgb: u32, sigma: f32, opacity: f32) -> Picture {
        let mut shadow = self.clone();
        blur(&mut shadow.pixels, self.width, self.height, sigma);
        for pixel in shadow.pixels.chunks_exact_mut(4) {
            let alpha = pixel[3] as f32 * opacity / 255.0;
            for (c, value) in pixel.iter_mut().enumerate() {
                let part = if c == 3 { 255 } else { rgb >> (8 * c) & 255 };
                *value = (part as f32 * alpha + 0.5) as u8;
            }
        }
        shadow
    }
}

/// A Gaussian blur. Beyond the edges the outermost pixels go on. WPF's BlurRadius is three sigma.
pub fn blur(pixels: &mut [u8], width: usize, height: usize, sigma: f32) {
    let reach = (3.0 * sigma).ceil() as usize;
    if reach == 0 || pixels.is_empty() {
        return;
    }
    // The weights add up to 256, so a sum always fits into 16 bits.
    let raw: Vec<f32> = (0..=2 * reach).map(|i| (-(i as f32 - reach as f32).powi(2) / (2.0 * sigma * sigma)).exp()).collect();
    let sum: f32 = raw.iter().sum();
    let mut weights: Vec<u16> = raw.iter().map(|w| (w / sum * 256.0).round() as u16).collect();
    weights[reach] = weights[reach] + 256 - weights.iter().sum::<u16>();

    let row = width * 4;
    let mut across = vec![0u8; pixels.len()];
    let mut padded = vec![0u8; row + 8 * reach];
    let mut sums = vec![0u16; row];
    for (line, result) in pixels.chunks_exact(row).zip(across.chunks_exact_mut(row)) {
        for i in 0..reach {
            padded[i * 4..][..4].copy_from_slice(&line[..4]);
            padded[(reach + width + i) * 4..][..4].copy_from_slice(&line[row - 4..]);
        }
        padded[reach * 4..][..row].copy_from_slice(line);
        weigh(&weights, |k| &padded[k * 4..][..row], &mut sums, result);
    }
    for (y, result) in pixels.chunks_exact_mut(row).enumerate() {
        weigh(&weights, |k| &across[(y + k).saturating_sub(reach).min(height - 1) * row..][..row], &mut sums, result);
    }
}

fn weigh<'a>(weights: &[u16], line: impl Fn(usize) -> &'a [u8], sums: &mut [u16], result: &mut [u8]) {
    sums.fill(128);
    for (k, &weight) in weights.iter().enumerate().filter(|(_, w)| **w > 0) {
        for (sum, &value) in sums.iter_mut().zip(line(k)) {
            *sum += value as u16 * weight;
        }
    }
    for (value, sum) in result.iter_mut().zip(sums) {
        *value = (*sum >> 8) as u8;
    }
}

/// The factories. Making one takes a few milliseconds and little memory; the renderer comes with the first canvas.
pub struct Gfx {
    pub d2d: ID2D1Factory,
    pub dwrite: IDWriteFactory,
    pub wic: IWICImagingFactory,
    font: PCWSTR,
}

/// How a piece of text is laid out.
#[derive(Clone, Copy)]
pub struct TextStyle {
    pub size: f32,
    pub weight: i32, // 400 is regular, 600 semibold
    pub centered: bool,
    pub wrap: bool,
}

impl Gfx {
    pub fn new() -> Result<Gfx> {
        unsafe {
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut fonts = None;
            dwrite.GetSystemFontCollection(&mut fonts, false)?;
            let wanted = w!("Segoe UI Variable Text");
            let (mut index, mut exists) = (0, BOOL(0));
            if let Some(fonts) = fonts {
                fonts.FindFamilyName(wanted, &mut index, &mut exists)?;
            }
            Ok(Gfx {
                d2d: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
                dwrite,
                wic: CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?,
                font: if exists.as_bool() { wanted } else { w!("Segoe UI") },
            })
        }
    }

    pub fn canvas(&self, width: usize, height: usize) -> Result<Canvas> {
        // Must be SOFTWARE: any other type may load the graphics driver, which takes 50 MB.
        let properties = D2D1_RENDER_TARGET_PROPERTIES { r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE, pixelFormat: PIXELS, dpiX: 96.0, dpiY: 96.0, ..Default::default() };
        unsafe {
            let bitmap = self.wic.CreateBitmap(width as u32, height as u32, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
            let target = self.d2d.CreateWicBitmapRenderTarget(&bitmap, &properties)?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE); // ClearType needs an opaque ground
            Ok(Canvas { target, bitmap, width, height })
        }
    }

    /// The iOS corner: the curve starts gradually instead of where an arc meets a straight line.
    pub fn squircle(&self, r: Rect) -> Result<ID2D1PathGeometry> {
        let points: Vec<Vector2> = (0..180)
            .map(|i| {
                let (s, c) = (i as f64 * std::f64::consts::PI / 90.0).sin_cos();
                let along = |v: f64| (1.0 + v.signum() * v.abs().powf(0.4)) as f32 / 2.0;
                Vector2 { x: r.x + r.w * along(c), y: r.y + r.h * along(s) }
            })
            .collect();
        unsafe {
            let shape = self.d2d.CreatePathGeometry()?;
            let sink = shape.Open()?;
            sink.BeginFigure(points[0], D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLines(&points[1..]);
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
            Ok(shape)
        }
    }

    pub fn rounded(&self, r: Rect, radius: f32) -> Result<ID2D1RoundedRectangleGeometry> {
        unsafe { self.d2d.CreateRoundedRectangleGeometry(&r.rounded(radius)) }
    }

    /// Text that does not fit into the box ends in "…". Its real size is in `measure`.
    pub fn text(&self, text: &str, style: TextStyle, width: f32, height: f32) -> Result<IDWriteTextLayout> {
        let mut text: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let format = self.dwrite.CreateTextFormat(self.font, None, DWRITE_FONT_WEIGHT(style.weight), DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, style.size, w!(""))?;
            if style.centered {
                format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            }
            if style.wrap {
                let layout = self.dwrite.CreateTextLayout(&text, &format, width, height)?;
                let mut lines = vec![DWRITE_LINE_METRICS::default(); text.len() + 1];
                let mut count = 0;
                layout.GetLineMetrics(Some(&mut lines), &mut count)?;
                lines.truncate(count as usize);
                let mut below = 0.0;
                let fits = |line: &&DWRITE_LINE_METRICS| {
                    below += line.height;
                    below <= height + 0.5
                };
                let fitting = lines.iter().take_while(fits).count().max(1);
                if fitting >= lines.len() {
                    return Ok(layout);
                }
                // DirectWrite would cut the last line after a whole word. With fixed line breaks it fills the line to the end.
                let mut end = 0;
                for line in &lines[..fitting - 1] {
                    end += line.length as usize;
                    if line.newlineLength == 0 {
                        text.insert(end, '\n' as u16);
                        end += 1;
                    }
                }
                text.truncate(text[end..].iter().position(|&c| c == '\n' as u16).map_or(text.len(), |i| end + i));
            }
            let dots = self.dwrite.CreateEllipsisTrimmingSign(&format)?;
            format.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() }, &dots)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            self.dwrite.CreateTextLayout(&text, &format, width, height)
        }
    }

    /// Reads any picture file Windows knows, .ico files included: `choose` gets the width and height of every frame.
    pub fn load(&self, path: &Path, choose: impl FnOnce(&[(u32, u32)]) -> usize) -> Result<Image> {
        let decoder = unsafe { self.wic.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)? };
        self.read(&decoder, |sizes| Ok(choose(sizes)))
    }

    /// The same for a file in memory from a stranger. Not if it is larger than 4096 pixels.
    pub fn decode(&self, file: &[u8]) -> Result<Image> {
        let decoder = unsafe { self.wic.CreateDecoderFromStream(&SHCreateMemStream(Some(file)).ok_or(Error::empty())?, ptr::null(), WICDecodeMetadataCacheOnDemand)? };
        self.read(&decoder, |sizes| if sizes.first().is_some_and(|s| (1..=4096).contains(&s.0) && (1..=4096).contains(&s.1)) { Ok(0) } else { Err(Error::empty()) })
    }

    fn read(&self, decoder: &IWICBitmapDecoder, choose: impl FnOnce(&[(u32, u32)]) -> Result<usize>) -> Result<Image> {
        unsafe {
            let size = |source: &IWICBitmapSource| -> Result<(u32, u32)> {
                let (mut width, mut height) = (0, 0);
                source.GetSize(&mut width, &mut height)?;
                Ok((width, height))
            };
            let sizes = (0..decoder.GetFrameCount()?).map(|i| size(&decoder.GetFrame(i)?.cast()?)).collect::<Result<Vec<_>>>()?;
            let frame = decoder.GetFrame(choose(&sizes)? as u32)?;
            let source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
            let (width, height) = size(&source)?;
            let mut pixels = vec![0; (width * height * 4) as usize];
            source.CopyPixels(ptr::null(), width * 4, &mut pixels)?;
            Ok(Image { width: width as usize, height: height as usize, pixels })
        }
    }

    /// A drawn picture as a PNG file.
    pub fn png(&self, picture: &Picture) -> Result<Vec<u8>> {
        self.encode(&GUID_WICPixelFormat32bppPBGRA, picture.width, picture.height, &picture.pixels)
    }

    /// The same for a picture from the shell, whose colours come back exactly.
    pub fn png_of(&self, image: &Image) -> Result<Vec<u8>> {
        self.encode(&GUID_WICPixelFormat32bppBGRA, image.width, image.height, &image.pixels)
    }

    fn encode(&self, format: &GUID, width: usize, height: usize, pixels: &[u8]) -> Result<Vec<u8>> {
        unsafe {
            let (width, height) = (width as u32, height as u32);
            let bitmap = self.wic.CreateBitmapFromMemory(width, height, format, width * 4, pixels)?;
            let stream = CreateStreamOnHGlobal(Default::default(), true)?;
            let encoder = self.wic.CreateEncoder(&GUID_ContainerFormatPng, ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, ptr::null_mut())?;
            let frame = frame.ok_or_else(Error::empty)?;
            frame.Initialize(None)?;
            frame.SetSize(width, height)?;
            frame.SetPixelFormat(&mut { GUID_WICPixelFormat32bppBGRA })?;
            frame.WriteSource(&bitmap, ptr::null())?;
            frame.Commit()?;
            encoder.Commit()?;

            let mut size = 0;
            stream.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
            stream.Seek(0, STREAM_SEEK_SET, None)?;
            let mut file = vec![0u8; size as usize];
            stream.Read(file.as_mut_ptr() as _, size as u32, None).ok()?;
            Ok(file)
        }
    }
}

/// Width and height of a laid out text.
pub fn measure(text: &IDWriteTextLayout) -> Result<(f32, f32)> {
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { text.GetMetrics(&mut metrics)? };
    Ok((metrics.width, metrics.height))
}

/// A picture on a canvas together with its halvings, so that it stays smooth however small it is drawn.
pub struct Sprite {
    levels: RefCell<Vec<(ID2D1Bitmap, Picture)>>,
}

/// Something to draw on. Brushes and sprites belong to the canvas that made them.
pub struct Canvas {
    pub target: ID2D1RenderTarget,
    bitmap: IWICBitmap,
    pub width: usize,
    pub height: usize,
}

impl Canvas {
    /// Clears the canvas and draws on it.
    pub fn draw(&self, paint: impl FnOnce(&Canvas) -> Result<()>) -> Result<()> {
        unsafe {
            self.target.BeginDraw();
            self.target.SetTransform(&Matrix3x2::identity());
            self.target.Clear(None);
            let painted = paint(self);
            self.target.EndDraw(None, None)?; // even after an error, or the canvas could not be used again
            painted
        }
    }

    pub fn solid(&self, argb: u32) -> Result<ID2D1Brush> {
        unsafe { self.target.CreateSolidColorBrush(&color(argb), None)?.cast() }
    }

    /// A gradient over `area`, from its top left corner to `end`, which is (0, 1) for straight down and (1, 1) for the opposite corner.
    /// WPF's LinearGradientBrush with an angle of 45 ends at (0.707, 0.707).
    pub fn gradient(&self, area: Rect, end: (f32, f32), stops: &[(f32, u32)]) -> Result<ID2D1Brush> {
        let stops: Vec<_> = stops.iter().map(|&(position, argb)| D2D1_GRADIENT_STOP { position, color: color(argb) }).collect();
        unsafe {
            let stops = self.target.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
            let line = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: Vector2::default(), endPoint: Vector2 { x: end.0, y: end.1 } };
            let place = D2D1_BRUSH_PROPERTIES { opacity: 1.0, transform: stretch(area.w, area.h, area) };
            self.target.CreateLinearGradientBrush(&line, Some(&place), &stops)?.cast()
        }
    }

    /// A picture stretched over `area`, to fill any shape with.
    pub fn pattern(&self, picture: &Picture, area: Rect) -> Result<ID2D1Brush> {
        unsafe {
            let place = D2D1_BRUSH_PROPERTIES { opacity: 1.0, transform: stretch(area.w / picture.width as f32, area.h / picture.height as f32, area) };
            let mode = D2D1_BITMAP_BRUSH_PROPERTIES { extendModeX: D2D1_EXTEND_MODE_CLAMP, extendModeY: D2D1_EXTEND_MODE_CLAMP, interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_LINEAR };
            self.target.CreateBitmapBrush(&self.upload(picture)?, Some(&mode), Some(&place))?.cast()
        }
    }

    pub fn fill(&self, shape: &ID2D1Geometry, brush: &ID2D1Brush) {
        unsafe { self.target.FillGeometry(shape, brush, None) }
    }

    pub fn stroke(&self, shape: &ID2D1Geometry, brush: &ID2D1Brush, line: f32) {
        unsafe { self.target.DrawGeometry(shape, brush, line, None) }
    }

    /// Draws only inside `shape`. Costly on large areas: rather `fill` the shape with a `pattern` there.
    pub fn clipped(&self, shape: &ID2D1Geometry, paint: impl FnOnce() -> Result<()>) -> Result<()> {
        const ALL: D2D_RECT_F = D2D_RECT_F { left: f32::MIN, top: f32::MIN, right: f32::MAX, bottom: f32::MAX };
        let mut layer = D2D1_LAYER_PARAMETERS {
            contentBounds: ALL,
            geometricMask: ManuallyDrop::new(Some(shape.clone())),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: 1.0,
            opacityBrush: ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS_NONE,
        };
        unsafe {
            self.target.PushLayer(&layer, None);
            ManuallyDrop::drop(&mut layer.geometricMask);
            let painted = paint();
            self.target.PopLayer();
            painted
        }
    }

    pub fn text(&self, text: &IDWriteTextLayout, x: f32, y: f32, argb: u32) -> Result<()> {
        unsafe { self.target.DrawTextLayout(Vector2 { x, y }, text, &self.solid(argb)?, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT) };
        Ok(())
    }

    fn upload(&self, picture: &Picture) -> Result<ID2D1Bitmap> {
        let size = D2D_SIZE_U { width: picture.width as u32, height: picture.height as u32 };
        unsafe { self.target.CreateBitmap(size, Some(picture.pixels.as_ptr() as _), size.width * 4, &BITMAP) }
    }

    pub fn sprite(&self, picture: Picture) -> Result<Sprite> {
        Ok(Sprite { levels: RefCell::new(vec![(self.upload(&picture)?, picture)]) })
    }

    /// Stretches a sprite over `to`.
    pub fn image(&self, sprite: &Sprite, to: Rect, opacity: f32) -> Result<()> {
        let mut levels = sprite.levels.borrow_mut();
        let mut at = 0;
        // Drawn at less than half its size a picture gets jagged, so it is halved evenly as often as needed.
        while levels[at].1.width.max(levels[at].1.height) as f32 >= 2.0 * to.w.max(to.h).max(1.0) {
            at += 1;
            if at == levels.len() {
                let whole = &levels[at - 1].1;
                let half = whole.halved();
                levels.push((self.upload(&half)?, half));
            }
        }
        unsafe { self.target.DrawBitmap(&levels[at].0, Some(&to.d2d()), opacity, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None) };
        Ok(())
    }

    /// Draws a picture once, pixel for pixel from the top left corner. For what changes with every frame.
    pub fn place(&self, picture: &Picture) -> Result<()> {
        unsafe { self.target.DrawBitmap(&self.upload(picture)?, None, 1.0, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None) };
        Ok(())
    }

    fn read(&self, to: *mut u8) -> Result<()> {
        let all = WICRect { X: 0, Y: 0, Width: self.width as i32, Height: self.height as i32 };
        let (mut size, mut data) = (0, ptr::null_mut());
        unsafe {
            let lock = self.bitmap.Lock(&all, WICBitmapLockRead.0 as u32)?;
            lock.GetDataPointer(&mut size, &mut data)?;
            assert!(lock.GetStride()? as usize == self.width * 4 && size as usize >= self.width * self.height * 4);
            // SAFETY: both callers own width * height * 4 bytes there.
            ptr::copy_nonoverlapping(data, to, self.width * self.height * 4);
        }
        Ok(())
    }

    /// A copy of what was drawn.
    pub fn picture(&self) -> Result<Picture> {
        let mut picture = Picture::new(self.width, self.height);
        self.read(picture.pixels.as_mut_ptr())?;
        Ok(picture)
    }

    /// Copies what was drawn into the picture of a window of the same size.
    pub fn copy_to(&self, dib: &mut Dib) -> Result<()> {
        assert!((self.width, self.height) == (dib.width, dib.height));
        self.read(dib.pixels().as_mut_ptr())
    }
}

fn stretch(x: f32, y: f32, to: Rect) -> Matrix3x2 {
    Matrix3x2 { m11: x, m22: y, m31: to.x, m32: to.y, ..Default::default() }
}

/// A picture that GDI can draw on and a layered window can show. Two GDI objects, given back on drop.
pub struct Dib {
    pub dc: HDC,
    bitmap: HBITMAP,
    stock: HGDIOBJ,
    bits: *mut u8,
    pub width: usize,
    pub height: usize,
}

impl Dib {
    pub fn new(width: usize, height: usize) -> Result<Dib> {
        assert!(width > 0 && height > 0);
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // the first row is on top
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        };
        unsafe {
            let mut bits = ptr::null_mut();
            let bitmap = CreateDIBSection(None, &BITMAPINFO { bmiHeader: header, ..Default::default() }, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                _ = DeleteObject(bitmap.into());
                return Err(Error::from_thread());
            }
            let stock = SelectObject(dc, bitmap.into());
            Ok(Dib { dc, bitmap, stock, bits: bits as *mut u8, width, height })
        }
    }

    pub fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the section is as large as asked for and lives as long as self. The flush ends what GDI still draws.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, self.width * self.height * 4)
        }
    }

    /// Copies a part of the screen, shrunk to the size of this picture. The alpha is 255 afterwards.
    pub fn capture(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<()> {
        unsafe {
            let screen = GetDC(None);
            let same = (width as usize, height as usize) == (self.width, self.height);
            let copied = if same {
                BitBlt(self.dc, 0, 0, width, height, Some(screen), x, y, SRCCOPY)
            } else {
                SetStretchBltMode(self.dc, HALFTONE); // averages
                StretchBlt(self.dc, 0, 0, self.width as i32, self.height as i32, Some(screen), x, y, width, height, SRCCOPY).ok()
            };
            ReleaseDC(None, screen);
            copied?;
        }
        for pixel in self.pixels().chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        Ok(())
    }

    /// Shows the picture as the contents of a layered window, at a place on the screen.
    pub fn show(&self, window: HWND, x: i32, y: i32, opacity: f32) -> Result<()> {
        self.show_part(window, x, y, self.width as i32, opacity)
    }

    /// Only so much of it from the left.
    pub fn show_part(&self, window: HWND, x: i32, y: i32, width: i32, opacity: f32) -> Result<()> {
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: (opacity.clamp(0.0, 1.0) * 255.0) as u8, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        let size = SIZE { cx: width.min(self.width as i32), cy: self.height as i32 };
        unsafe { UpdateLayeredWindow(window, None, Some(&POINT { x, y }), Some(&size), Some(self.dc), Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.stock);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Com;

    #[test]
    fn pictures_come_back_from_png() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let image = Image { width: 5, height: 3, pixels: (0..60).map(|i| i * 4).collect() };
        let file = std::env::temp_dir().join(format!("wi-gfx-test-{}.png", std::process::id()));
        std::fs::write(&file, gfx.png_of(&image).unwrap()).unwrap();
        let back = gfx.load(&file, |sizes| { assert_eq!(sizes, [(5, 3)]); 0 }).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(back == image);
        assert_eq!(image.premultiplied().pixels[4..8], [2, 2, 3, 28]);
    }

    #[test]
    fn halving_repeats_the_last_row_and_column() {
        let mut picture = Picture::new(3, 3);
        for (pixel, value) in picture.pixels.chunks_exact_mut(4).zip([0, 4, 8, 2, 10, 20, 40, 80, 101]) {
            pixel.fill(value);
        }
        let half = picture.halved();
        assert_eq!((half.width, half.height), (2, 2));
        assert_eq!(half.pixels.iter().step_by(4).copied().collect::<Vec<_>>(), [4, 14, 60, 101]);
    }

    #[test]
    fn drawing_leaves_no_graphics_objects_behind() {
        use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let draw = || {
            let canvas = gfx.canvas(64, 64).unwrap();
            canvas.draw(|c| Ok(c.fill(&gfx.squircle(Rect::new(0.0, 0.0, 64.0, 64.0))?.cast()?, &c.solid(0xFF336699)?))).unwrap();
            let mut dib = Dib::new(64, 64).unwrap();
            canvas.copy_to(&mut dib).unwrap();
            assert_eq!(dib.pixels()[(32 * 64 + 32) * 4..][..4], [0x99, 0x66, 0x33, 0xFF]);
        };
        let objects = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        draw();
        let before = objects();
        (0..200).for_each(|_| draw());
        assert!(objects() < before + 20);
    }
}
