//! Direct2D drawing into a per-pixel-alpha layered window.

use std::collections::HashMap;

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, PrivateExtractIconsW, UpdateLayeredWindow, HICON, ULW_ALPHA};

#[derive(Clone, Copy, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }
}

#[derive(Clone, Copy)]
pub struct Color(pub u32, pub f32);

impl Color {
    fn d2d(&self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: ((self.0 >> 16) & 255) as f32 / 255.0,
            g: ((self.0 >> 8) & 255) as f32 / 255.0,
            b: (self.0 & 255) as f32 / 255.0,
            a: self.1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Align {
    Left,
    Center,
    Right,
}

pub struct Gfx {
    factory: ID2D1Factory,
    dock_format: IDWriteTextFormat,
    dwrite: IDWriteFactory,
    /// Figtree, loaded from inside the exe without installing it.
    fonts: Option<IDWriteFontCollection1>,
    family: PCWSTR,
    wic: IWICImagingFactory,
    pub target: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    formats: HashMap<(bool, u32, bool, Align), IDWriteTextFormat>,
    /// Program icons by path; `None` remembers one that could not be read.
    icons: HashMap<String, Option<Art>>,
    dc: HDC,
    bits: *const u8,
    bitmap: HBITMAP,
    pub width: i32,
    pub height: i32,
    pub scale: f32,
    /// Multiplies every colour's alpha, for fading content in and out.
    pub fade: f32,
}

pub struct Art {
    bitmap: ID2D1Bitmap,
    /// A representative vivid colour from the image.
    pub accent: Option<u32>,
}

impl Gfx {
    pub fn new(logical_w: f32, logical_h: f32, scale: f32) -> Result<Gfx> {
        unsafe {
            let width = (logical_w * scale).ceil() as i32;
            let height = (logical_h * scale).ceil() as i32;
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let fonts = load_figtree(&dwrite).ok();
            let family = if fonts.is_some() { w!("Figtree") } else { w!("Segoe UI Variable Text") };
            let collection: Option<IDWriteFontCollection> = fonts.as_ref().and_then(|f| f.cast().ok());
            let dock_format = dwrite.CreateTextFormat(family, collection.as_ref(), DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 12.9, w!("en-us"))?;
            dock_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            dock_format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let dc = CreateCompatibleDC(None);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            SelectObject(dc, bitmap);
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let target = factory.CreateDCRenderTarget(&props)?;
            target.BindDC(dc, &RECT { left: 0, top: 0, right: width, bottom: height })?;
            // ClearType needs an opaque surface; greyscale blends correctly.
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = target.CreateSolidColorBrush(&Color(0, 1.0).d2d(), None)?;
            Ok(Gfx { bits: bits as *const u8, factory, dock_format, dwrite, fonts, family, wic, target, brush, formats: HashMap::new(), icons: HashMap::new(), dc, bitmap, width, height, scale, fade: 1.0 })
        }
    }

    pub fn begin(&mut self) {
        unsafe {
            self.fade = 1.0;
            self.target.BeginDraw();
            self.target.SetTransform(&Matrix3x2 { M11: self.scale, M12: 0.0, M21: 0.0, M22: self.scale, M31: 0.0, M32: 0.0 });
            self.target.Clear(Some(&Color(0, 0.0).d2d()));
        }
    }

    pub fn present(&mut self, hwnd: HWND, x: i32, y: i32) {
        unsafe {
            let _ = self.target.EndDraw(None, None);
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&POINT { x, y }),
                Some(&SIZE { cx: self.width, cy: self.height }),
                self.dc,
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    fn paint(&self, color: Color) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&Color(color.0, color.1 * self.fade).d2d()) };
        &self.brush
    }

    pub fn fill(&self, r: Rect, radius: f32, color: Color) {
        let radius = radius.min(r.w / 2.0).min(r.h / 2.0).max(0.0);
        unsafe {
            self.target.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius },
                self.paint(color),
            )
        }
    }

    pub fn circle(&self, x: f32, y: f32, radius: f32, color: Color) {
        unsafe {
            self.target.FillEllipse(
                &D2D1_ELLIPSE { point: D2D_POINT_2F { x, y }, radiusX: radius, radiusY: radius },
                self.paint(color),
            )
        }
    }

    pub fn ring(&self, x: f32, y: f32, radius: f32, width: f32, color: Color) {
        unsafe {
            self.target.DrawEllipse(
                &D2D1_ELLIPSE { point: D2D_POINT_2F { x, y }, radiusX: radius, radiusY: radius },
                self.paint(color),
                width,
                None,
            )
        }
    }

    /// Draws a program's icon clipped to a circle. False when there is none.
    pub fn app_icon(&mut self, exe: &str, r: Rect) -> bool {
        if exe.is_empty() {
            return false;
        }
        if !self.icons.contains_key(exe) {
            let icon = self.load_icon(exe).ok();
            self.icons.insert(exe.to_string(), icon);
        }
        let Some(Some(icon)) = self.icons.get(exe) else { return false };
        self.art(icon, r, r.w / 2.0);
        true
    }

    fn load_icon(&self, exe: &str) -> Result<Art> {
        unsafe {
            let mut path = [0u16; 260];
            for (slot, c) in path.iter_mut().zip(exe.encode_utf16().take(259)) {
                *slot = c;
            }
            let mut icon = [HICON::default()];
            PrivateExtractIconsW(&path, 0, 64, 64, Some(&mut icon), None, 0);
            if icon[0].is_invalid() {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
            }
            let source = self.wic.CreateBitmapFromHICON(icon[0]);
            let _ = DestroyIcon(icon[0]);
            let converter = self.wic.CreateFormatConverter()?;
            converter.Initialize(&source?, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
            Ok(Art { bitmap: self.target.CreateBitmapFromWicBitmap(&converter, None)?, accent: None })
        }
    }

    /// Hitodama's dock outline: inward curves where it meets the screen edge
    /// and rounded bottom corners, filled as one path so there are no seams.
    pub fn notch(&self, r: Rect, flare: f32, radius: f32, color: Color) {
        if let Some(shape) = self.notch_shape(r, flare, radius) {
            unsafe { self.target.FillGeometry(&shape, self.paint(color), None) };
        }
    }

    /// The same outline filled top to bottom with `(position, colour)` stops.
    pub fn notch_gradient(&self, r: Rect, flare: f32, radius: f32, stops: &[(f32, u32)], alpha: f32) {
        let Some(shape) = self.notch_shape(r, flare, radius) else { return };
        let stops: Vec<D2D1_GRADIENT_STOP> = stops
            .iter()
            .map(|(at, c)| D2D1_GRADIENT_STOP { position: *at, color: Color(*c, alpha).d2d() })
            .collect();
        unsafe {
            let Ok(list) = self.target.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) else { return };
            let line = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: D2D_POINT_2F { x: r.x, y: r.y },
                endPoint: D2D_POINT_2F { x: r.x, y: r.y + r.h },
            };
            if let Ok(brush) = self.target.CreateLinearGradientBrush(&line, None, &list) {
                self.target.FillGeometry(&shape, &brush, None);
            }
        }
    }

    pub fn triangle(&self, a: (f32, f32), b: (f32, f32), c: (f32, f32), color: Color) {
        let p = |v: (f32, f32)| D2D_POINT_2F { x: v.0, y: v.1 };
        unsafe {
            let Ok(shape) = self.factory.CreatePathGeometry() else { return };
            let Ok(sink) = shape.Open() else { return };
            sink.BeginFigure(p(a), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(p(b));
            sink.AddLine(p(c));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_ok() {
                self.target.FillGeometry(&shape, self.paint(color), None);
            }
        }
    }

    /// A round-capped line through the points.
    pub fn stroke(&self, points: &[(f32, f32)], width: f32, color: Color) {
        let brush = self.paint(color);
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            unsafe {
                self.target.DrawLine(D2D_POINT_2F { x: a.0, y: a.1 }, D2D_POINT_2F { x: b.0, y: b.1 }, brush, width, None);
            }
        }
        // Discs at the two ends round them off without darkening the joints.
        for end in [points.first(), points.last()].into_iter().flatten() {
            self.circle(end.0, end.1, width / 2.0, color);
        }
    }

    fn notch_shape(&self, r: Rect, flare: f32, radius: f32) -> Option<ID2D1PathGeometry> {
        let radius = radius.min(r.h / 2.0).min(r.w / 2.0).max(0.0);
        let flare = flare.min(r.h - radius).max(0.0);
        // Circle-to-bezier constant.
        const K: f32 = 0.5523;
        let p = |x: f32, y: f32| D2D_POINT_2F { x, y };
        let (l, t, rt, b) = (r.x, r.y, r.x + r.w, r.y + r.h);
        unsafe {
            let shape = self.factory.CreatePathGeometry().ok()?;
            let sink = shape.Open().ok()?;
            let curve = |a: D2D_POINT_2F, c: D2D_POINT_2F, d: D2D_POINT_2F| {
                sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: a, point2: c, point3: d });
            };
            sink.BeginFigure(p(l - flare - 4.0, t), D2D1_FIGURE_BEGIN_FILLED);
            curve(p(l - flare * (1.0 - K), t), p(l, t + flare * (1.0 - K)), p(l, t + flare));
            sink.AddLine(p(l, b - radius));
            curve(p(l, b - radius * (1.0 - K)), p(l + radius * (1.0 - K), b), p(l + radius, b));
            sink.AddLine(p(rt - radius, b));
            curve(p(rt - radius * (1.0 - K), b), p(rt, b - radius * (1.0 - K)), p(rt, b - radius));
            sink.AddLine(p(rt, t + flare));
            curve(p(rt, t + flare * (1.0 - K)), p(rt + flare * (1.0 - K), t), p(rt + flare + 4.0, t));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close().ok()?;
            Some(shape)
        }
    }

    /// Scales about a point and shifts down, for views sliding past each other.
    pub fn set_view(&self, cx: f32, cy: f32, scale: f32, dy: f32) {
        let s = self.scale;
        unsafe {
            self.target.SetTransform(&Matrix3x2 {
                M11: s * scale,
                M12: 0.0,
                M21: 0.0,
                M22: s * scale,
                M31: s * cx * (1.0 - scale),
                M32: s * (cy * (1.0 - scale) + dy),
            })
        }
    }

    pub fn dock_time(&self, text: &str, r: Rect, color: Color) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            self.target.DrawText(
                &wide,
                &self.dock_format,
                &r.d2d(),
                self.paint(color),
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    pub fn clip(&self, r: Rect) {
        unsafe { self.target.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) }
    }

    pub fn unclip(&self) {
        unsafe { self.target.PopAxisAlignedClip() }
    }

    fn format(&mut self, icon: bool, size: f32, bold: bool, align: Align) -> Option<IDWriteTextFormat> {
        let key = (icon, (size * 10.0) as u32, bold, align);
        if let Some(f) = self.formats.get(&key) {
            return Some(f.clone());
        }
        unsafe {
            let family: PCWSTR = if icon { w!("Segoe Fluent Icons") } else { self.family };
            let collection: Option<IDWriteFontCollection> = if icon { None } else { self.fonts.as_ref().and_then(|f| f.cast().ok()) };
            let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
            let f = self
                .dwrite
                .CreateTextFormat(family, collection.as_ref(), weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))
                .ok()?;
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let _ = f.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            if let Ok(sign) = self.dwrite.CreateEllipsisTrimmingSign(&f) {
                let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                let _ = f.SetTrimming(&trim, &sign);
            }
            self.formats.insert(key, f.clone());
            Some(f)
        }
    }

    fn draw(&mut self, text: &str, r: Rect, size: f32, bold: bool, icon: bool, align: Align, color: Color) {
        let Some(format) = self.format(icon, size, bold, align) else { return };
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            self.target.DrawText(
                &wide,
                &format,
                &r.d2d(),
                self.paint(color),
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    pub fn text(&mut self, s: &str, r: Rect, size: f32, bold: bool, align: Align, color: Color) {
        self.draw(s, r, size, bold, false, align, color);
    }

    pub fn icon(&mut self, glyph: &str, r: Rect, size: f32, color: Color) {
        self.draw(glyph, r, size, false, true, Align::Center, color);
    }

    pub fn load_art(&self, bytes: &[u8]) -> Result<Art> {
        unsafe {
            let stream = self.wic.CreateStream()?;
            stream.InitializeFromMemory(bytes)?;
            let decoder = self.wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
            let frame = decoder.GetFrame(0)?;
            // Centre-crop to a square, then shrink to the largest size we draw.
            let (mut w, mut h) = (0u32, 0u32);
            frame.GetSize(&mut w, &mut h)?;
            let side = w.min(h).max(1);
            let clipper = self.wic.CreateBitmapClipper()?;
            clipper.Initialize(&frame, &WICRect { X: ((w - side) / 2) as i32, Y: ((h - side) / 2) as i32, Width: side as i32, Height: side as i32 })?;
            let size = (96.0 * self.scale) as u32;
            let scaler = self.wic.CreateBitmapScaler()?;
            scaler.Initialize(&clipper, size, size, WICBitmapInterpolationModeFant)?;
            let converter = self.wic.CreateFormatConverter()?;
            converter.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
            let mut pixels = vec![0u8; (size * size * 4) as usize];
            converter.CopyPixels(std::ptr::null(), size * 4, &mut pixels)?;
            let bitmap = self.target.CreateBitmapFromWicBitmap(&converter, None)?;
            Ok(Art { bitmap, accent: vivid(&pixels) })
        }
    }

    pub fn art(&self, art: &Art, r: Rect, radius: f32) {
        unsafe {
            let Ok(brush) = self.target.CreateBitmapBrush(&art.bitmap, None, None) else { return };
            let size = art.bitmap.GetSize();
            brush.SetTransform(&Matrix3x2 { M11: r.w / size.width, M12: 0.0, M21: 0.0, M22: r.h / size.height, M31: r.x, M32: r.y });
            brush.SetOpacity(self.fade);
            self.target.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius }, &brush);
        }
    }

    /// Writes the last frame, composited over grey, as a BMP (for --snapshot).
    pub fn save_bmp(&self, path: &std::path::Path) -> std::io::Result<()> {
        unsafe {
            let _ = self.target.EndDraw(None, None);
            let _ = GdiFlush();
        }
        let len = (self.width * self.height * 4) as usize;
        let pixels = unsafe { std::slice::from_raw_parts(self.bits, len) };
        let mut out = Vec::with_capacity(54 + len);
        out.extend_from_slice(b"BM");
        for v in [54 + len as u32, 0, 54, 40, self.width as u32, (-self.height) as u32, 0x0020_0001, 0, len as u32, 0, 0, 0, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for p in pixels.chunks_exact(4) {
            let under = 255 - p[3] as u32;
            for (c, back) in p[..3].iter().zip([200u32, 170, 150]) {
                out.push((*c as u32 + back * under / 255).min(255) as u8);
            }
            out.push(255);
        }
        std::fs::write(path, out)
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap);
        }
    }
}

/// DirectWrite only reads fonts from files, so the embedded copy is written
/// next to the settings and added to a collection private to this app.
fn load_figtree(dwrite: &IDWriteFactory) -> Result<IDWriteFontCollection1> {
    const BYTES: &[u8] = include_bytes!("../assets/Figtree.ttf");
    let path = crate::config::path().with_file_name("Figtree.ttf");
    if std::fs::metadata(&path).map_or(true, |m| m.len() != BYTES.len() as u64) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, BYTES);
    }
    let wide: Vec<u16> = path.to_string_lossy().encode_utf16().chain(Some(0)).collect();
    unsafe {
        let factory: IDWriteFactory5 = dwrite.cast()?;
        let builder = factory.CreateFontSetBuilder()?;
        builder.AddFontFile(&dwrite.CreateFontFileReference(PCWSTR(wide.as_ptr()), None)?)?;
        let set = builder.CreateFontSet()?;
        factory.CreateFontCollectionFromFontSet(&set)
    }
}

fn vivid(bgra: &[u8]) -> Option<u32> {
    let (mut r, mut g, mut b, mut total) = (0f32, 0f32, 0f32, 0f32);
    for p in bgra.chunks_exact(4) {
        let (pb, pg, pr) = (p[0] as f32, p[1] as f32, p[2] as f32);
        let max = pr.max(pg).max(pb);
        let min = pr.min(pg).min(pb);
        let weight = ((max - min) / 255.0).powi(2) * (max / 255.0);
        r += pr * weight;
        g += pg * weight;
        b += pb * weight;
        total += weight;
    }
    if total < 4.0 {
        return None;
    }
    let (r, g, b) = (r / total, g / total, b / total);
    // Brighten dark picks so they stay readable on a black island.
    let lift = (210.0 / r.max(g).max(b).max(1.0)).max(1.0);
    let c = |v: f32| (v * lift).min(255.0) as u32;
    Some((c(r) << 16) | (c(g) << 8) | c(b))
}
