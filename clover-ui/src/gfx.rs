//! Software renderer for the layered clover window.
//!
//! One premultiplied 32-bit BGRA buffer per window. No GPU, no egui: shapes are
//! filled with a signed-distance coverage, glyphs come from GDI rasterised once
//! per (character, size) and cached as 8-bit coverage masks, and the finished
//! buffer is handed to `UpdateLayeredWindow`.
//!
//! Everything here works in logical pixels and multiplies by `ppp` on the way
//! in, so the scene code above stays in the same units it always used.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::null_mut;

use windows::Win32::Foundation::{COLORREF, HDC, HFONT, HGDIOBJ, HWND};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DeleteDC, DeleteObject, DIB_RGB_COLORS,
    FF_DONTCARE, FW_NORMAL, GetTextExtentPoint32W, GetTextMetricsW, OUT_TT_PRECIS, RGBQUAD, SELECT_PEN,
    SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT, TextOutW,
};
use windows::core::PCWSTR;

/// Straight (unmultiplied) colour plus coverage alpha.
#[derive(Clone, Copy)]
pub struct Col {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f32,
}

impl Col {
    pub fn rgb(rgb: [u8; 3], a: f32) -> Self {
        Self { r: rgb[0], g: rgb[1], b: rgb[2], a: a.clamp(0.0, 1.0) }
    }
    pub fn solid(rgb: [u8; 3]) -> Self {
        Self::rgb(rgb, 1.0)
    }
}

/// A petal fill: polygon coverage in its own stage-space rectangle.
pub struct FillTex {
    pub w: usize,
    pub h: usize,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub a: Vec<f32>,
}

struct Glyph {
    w: u16,
    h: u16,
    cov: Vec<u8>,
}

pub struct Gfx {
    pub w: usize,
    pub h: usize,
    pub ppp: f32,
    pub px: Vec<u32>,
    dc: HDC,
    fonts: HashMap<u16, HFONT>,
    adv: HashMap<u16, i32>,
    line_h: HashMap<u16, i32>,
    glyphs: HashMap<(char, u16), Glyph>,
}

const PAD: i32 = 2;

impl Gfx {
    pub fn new(w: usize, h: usize, ppp: f32) -> Self {
        let dc = unsafe { CreateCompatibleDC(None) };
        Self {
            w,
            h,
            ppp,
            px: vec![0; w * h],
            dc,
            fonts: HashMap::new(),
            adv: HashMap::new(),
            line_h: HashMap::new(),
            glyphs: HashMap::new(),
        }
    }

    pub fn resize(&mut self, w: usize, h: usize) {
        self.w = w;
        self.h = h;
        self.px = vec![0; w * h];
    }

    pub fn clear(&mut self) {
        self.px.fill(0);
    }

    /// Свободная память кэша масок (масок ~ 1000 по ~400 байт — держим).
    fn font_px(&self, size: f32) -> u16 {
        (size * self.ppp).round().clamp(5.0, 220.0) as u16
    }

    fn ensure_font(&mut self, px: u16) {
        if self.fonts.contains_key(&px) {
            return;
        }
        let face: Vec<u16> = "Hack".encode_utf16().chain(std::iter::once(0)).collect();
        let font = unsafe {
            CreateFontW(
                -i32::from(px),
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                FF_DONTCARE.0 as u32 | DEFAULT_PITCH.0 as u32,
                PCWSTR(face.as_ptr()),
            )
        };
        let old = unsafe { SelectObject(self.dc, HGDIOBJ(font.0)) };
        let wide: Vec<u16> = "M".encode_utf16().collect();
        let mut sz = windows::Win32::Foundation::SIZE::default();
        let _ = unsafe { GetTextExtentPoint32W(self.dc, &wide, &mut sz) };
        let mut tm = TEXTMETRICW::default();
        let _ = unsafe { GetTextMetricsW(self.dc, &mut tm) };
        unsafe {
            SelectObject(self.dc, old);
        }
        self.fonts.insert(px, font);
        self.adv.insert(px, sz.cx.max(1));
        self.line_h.insert(px, tm.tmHeight.max(1));
    }

    pub fn advance(&mut self, size: f32) -> f32 {
        let px = self.font_px(size);
        self.ensure_font(px);
        f32::from(self.adv.get(&px).copied().unwrap_or(1)) / self.ppp
    }

    pub fn text_w(&mut self, s: &str, size: f32) -> f32 {
        self.advance(size) * s.chars().count() as f32
    }

    fn rasterize(&mut self, ch: char, px: u16) -> Glyph {
        self.ensure_font(px);
        let adv = *self.adv.get(&px).unwrap_or(&1);
        let lh = *self.line_h.get(&px).unwrap_or(&1);
        let w = (adv + 2 * PAD) as usize;
        let h = (lh + 2 * PAD).max(1) as usize;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default(); 1],
        };
        let mut bits: *mut c_void = null_mut();
        let hbmp = unsafe { CreateDIBSection(Some(self.dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
            .unwrap_or_default();
        if hbmp.0.is_null() || bits.is_null() {
            return Glyph { w: 0, h: 0, cov: Vec::new() };
        }
        let font = *self.fonts.get(&px).unwrap_or(&HFONT::default());
        unsafe {
            let old_b = SelectObject(self.dc, HGDIOBJ(hbmp.0));
            let old_f = SelectObject(self.dc, HGDIOBJ(font.0));
            SetBkMode(self.dc, TRANSPARENT);
            SetTextColor(self.dc, COLORREF(0x00FF_FFFF));
            let mut buf = [0u16; 2];
            let wide = ch.encode_utf16(&mut buf);
            let _ = TextOutW(self.dc, PAD, PAD, wide);
            SelectObject(self.dc, old_f);
            SelectObject(self.dc, old_b);
        }
        let mut cov = vec![0u8; w * h];
        let raw = unsafe { std::slice::from_raw_parts(bits as *const u32, w * h) };
        for (dst, src) in cov.iter_mut().zip(raw) {
            let r = ((src >> 16) & 255) as u8;
            let g = ((src >> 8) & 255) as u8;
            let b = (src & 255) as u8;
            *dst = r.max(g).max(b);
        }
        unsafe {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
        }
        Glyph { w: w as u16, h: h as u16, cov }
    }

    fn draw_glyph(px: &mut [u32], cw: usize, ch: usize, g: &Glyph, at_x: i32, at_y: i32, col: Col) {
        let gw = i32::from(g.w);
        let gh = i32::from(g.h);
        for gy in 0..gh {
            let y = at_y + gy;
            if y < 0 || y >= ch as i32 {
                continue;
            }
            let row = gy as usize * gw as usize;
            for gx in 0..gw {
                let c = g.cov[row + gx as usize];
                if c == 0 {
                    continue;
                }
                let x = at_x + gx;
                if x < 0 || x >= cw as i32 {
                    continue;
                }
                let a = (col.a * f32::from(c) / 255.0).clamp(0.0, 1.0);
                if a <= 0.0 {
                    continue;
                }
                let pr = (f32::from(col.r) * a).round() as u32;
                let pg = (f32::from(col.g) * a).round() as u32;
                let pb = (f32::from(col.b) * a).round() as u32;
                let pa = (a * 255.0).round() as u32;
                blend(&mut px[y as usize * cw + x as usize], pr, pg, pb, pa);
            }
        }
    }

    /// Текст: `align` 0 — лево, 1 — центр, 2 — право по x; y — верх строки.
    pub fn text(&mut self, x: f32, y: f32, align: u8, s: &str, size: f32, col: Col) {
        let size_px = self.font_px(size);
        self.ensure_font(size_px);
        let adv = *self.adv.get(&size_px).unwrap_or(&1);
        let n = s.chars().count() as i32;
        let total = adv * n;
        let mut pen = (x * self.ppp).round() as i32
            - match align {
                1 => total / 2,
                2 => total,
                _ => 0,
            };
        let yy = (y * self.ppp).round() as i32;
        if col.a <= 0.0 || s.is_empty() {
            return;
        }
        let cw = self.w;
        let ch = self.h;
        for c in s.chars() {
            if !self.glyphs.contains_key(&(c, size_px)) {
                let g = self.rasterize(c, size_px);
                self.glyphs.insert((c, size_px), g);
            }
            if let Some(g) = self.glyphs.get(&(c, size_px)) {
                Self::draw_glyph(&mut self.px, cw, ch, g, pen, yy, col);
            }
            pen += adv;
        }
    }

    /// Залитый прямоугольник со скруглением (радиус в логических px).
    pub fn fill_rrect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32, col: Col) {
        let ppp = self.ppp;
        let (dx0, dy0, dx1, dy1, r) = (x0 * ppp, y0 * ppp, x1 * ppp, y1 * ppp, radius * ppp);
        let (ix0, iy0) = (dx0.floor() as i32, dy0.floor() as i32);
        let (ix1, iy1) = (dx1.ceil() as i32, dy1.ceil() as i32);
        let (cw, ch) = (self.w as i32, self.h as i32);
        for y in iy0.max(0)..iy1.min(ch) {
            let py = y as f32 + 0.5;
            for x in ix0.max(0)..ix1.min(cw) {
                let pxx = x as f32 + 0.5;
                let ddx = if pxx < dx0 + r {
                    dx0 + r - pxx
                } else if pxx > dx1 - r {
                    pxx - (dx1 - r)
                } else {
                    0.0
                };
                let ddy = if py < dy0 + r {
                    dy0 + r - py
                } else if py > dy1 - r {
                    py - (dy1 - r)
                } else {
                    0.0
                };
                let d = if ddx > 0.0 || ddy > 0.0 { (ddx * ddx + ddy * ddy).sqrt() } else { 0.0 };
                let cov = (r - d + 0.5).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = col.a * cov;
                let pr = (f32::from(col.r) * a).round() as u32;
                let pg = (f32::from(col.g) * a).round() as u32;
                let pb = (f32::from(col.b) * a).round() as u32;
                let pa = (a * 255.0).round() as u32;
                blend(&mut self.px[y as usize * self.w + x as usize], pr, pg, pb, pa);
            }
        }
    }

    /// Бильярд-блит маски заливки лепестка в прямоугольник (логические px).
    pub fn blit_fill(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, tex: &FillTex, col: Col) {
        let ppp = self.ppp;
        let (dx0, dy0, dx1, dy1) = (x0 * ppp, y0 * ppp, x1 * ppp, y1 * ppp);
        let dw = (dx1 - dx0).max(0.001);
        let dh = (dy1 - dy0).max(0.001);
        let (ix0, iy0) = (dx0.floor() as i32, dy0.floor() as i32);
        let (ix1, iy1) = (dx1.ceil() as i32, dy1.ceil() as i32);
        let (cw, ch) = (self.w as i32, self.h as i32);
        for y in iy0.max(0)..iy1.min(ch) {
            let v = (y as f32 + 0.5 - dy0) / dh * tex.h as f32 - 0.5;
            for x in ix0.max(0)..ix1.min(cw) {
                let u = (x as f32 + 0.5 - dx0) / dw * tex.w as f32 - 0.5;
                let cov = bilinear(&tex.a, tex.w, tex.h, u, v);
                if cov <= 0.001 {
                    continue;
                }
                let a = col.a * cov.min(1.0);
                let pr = (f32::from(col.r) * a).round() as u32;
                let pg = (f32::from(col.g) * a).round() as u32;
                let pb = (f32::from(col.b) * a).round() as u32;
                let pa = (a * 255.0).round() as u32;
                blend(&mut self.px[y as usize * self.w + x as usize], pr, pg, pb, pa);
            }
        }
    }

    /// Копирует буфер в DIB и обновляет слоёное окно.
    pub fn present(&self, hwnd: HWND, memdc: HDC, bits: *mut c_void) {
        unsafe {
            std::ptr::copy_nonoverlapping(self.px.as_ptr(), bits as *mut u32, self.px.len());
        }
        let size = windows::Win32::Foundation::SIZE { cx: self.w as i32, cy: self.h as i32 };
        let src = windows::Win32::Foundation::POINT { x: 0, y: 0 };
        let dst = windows::Win32::Foundation::POINT { x: 0, y: 0 };
        let blend = windows::Win32::Graphics::Gdi::BLENDFUNCTION {
            BlendOp: windows::Win32::Graphics::Gdi::AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: windows::Win32::Graphics::Gdi::AC_SRC_ALPHA as u8,
        };
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::UpdateLayeredWindow(
                hwnd,
                None,
                Some(&dst),
                Some(&size),
                Some(memdc),
                Some(&src),
                0,
                Some(&blend),
                windows::Win32::UI::WindowsAndMessaging::ULW_ALPHA,
            )
        };
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        for font in self.fonts.values() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
        }
        unsafe {
            let _ = DeleteDC(self.dc);
        }
    }
}

#[inline]
fn blend(dst: &mut u32, pr: u32, pg: u32, pb: u32, pa: u32) {
    let d = *dst;
    let inv = 255 - pa.min(255);
    let dr = (d >> 16) & 255;
    let dg = (d >> 8) & 255;
    let db = d & 255;
    let da = (d >> 24) & 255;
    let nr = (pr + (dr * inv + 127) / 255).min(255);
    let ng = (pg + (dg * inv + 127) / 255).min(255);
    let nb = (pb + (db * inv + 127) / 255).min(255);
    let na = (pa + (da * inv + 127) / 255).min(255);
    *dst = (na << 24) | (nr << 16) | (ng << 8) | nb;
}

fn bilinear(a: &[f32], w: usize, h: usize, u: f32, v: f32) -> f32 {
    if u < -0.5 || v < -0.5 || u > w as f32 - 0.5 || v > h as f32 - 0.5 {
        return 0.0;
    }
    let (x0, y0) = (u.floor().max(0.0) as usize, v.floor().max(0.0) as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let fx = (u - x0 as f32).clamp(0.0, 1.0);
    let fy = (v - y0 as f32).clamp(0.0, 1.0);
    let a00 = a[y0 * w + x0];
    let a10 = a[y0 * w + x1];
    let a01 = a[y1 * w + x0];
    let a11 = a[y1 * w + x1];
    (a00 * (1.0 - fx) + a10 * fx) * (1.0 - fy) + (a01 * (1.0 - fx) + a11 * fx) * fy
}
