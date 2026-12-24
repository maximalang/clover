//! Single-window software presentation. Top-down premultiplied BGRA, one DIB,
//! no OpenGL device, paint thread, hover timer or second HWND. The caller owns
//! window size/position, region and hit testing. Do not mix this per-pixel mode
//! with SetLayeredWindowAttributes (use alpha in the pixels themselves).
use std::{
    mem::size_of,
    ptr::{self, NonNull},
};

use windows::Win32::{
    Foundation::{HWND, POINT, RECT, SIZE},
    Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC,
        HGDIOBJ, SelectObject,
    },
    UI::WindowsAndMessaging::{
        CS_CLASSDC, CS_OWNDC, GCL_STYLE, GWL_EXSTYLE, GetClassLongPtrW, GetWindowLongPtrW,
        GetWindowRect, IsWindow, SetWindowLongPtrW, ULW_ALPHA, ULW_EX_NORESIZE,
        UPDATE_LAYERED_WINDOW_FLAGS, UPDATELAYEREDWINDOWINFO, UpdateLayeredWindowIndirect,
        WS_EX_LAYERED,
    },
};

struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: NonNull<u32>,
    width: u32,
    height: u32,
}

impl Dib {
    fn new(width: u32, height: u32) -> Result<Self, String> {
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // row zero is the TOP of the client
            biPlanes: 1,
            biBitCount: 32, // a row is always a whole number of DWORDs
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO {
            bmiHeader: header,
            ..Default::default()
        };
        // One UI-thread-owned memory DC. We never draw into it with GDI; the
        // layered-window call consumes the already-written DIB synchronously.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err("CreateCompatibleDC failed".into());
            }
            let mut raw = ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut raw, None, 0)
            {
                Ok(bitmap) => bitmap,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(format!("CreateDIBSection: {e}"));
                }
            };
            let Some(pixels) = NonNull::new(raw.cast::<u32>()) else {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
                return Err("CreateDIBSection returned no pixel storage".into());
            };
            let previous = SelectObject(dc, HGDIOBJ(bitmap.0));
            if previous.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
                return Err("SelectObject(bitmap) failed".into());
            }
            Ok(Self {
                dc,
                bitmap,
                previous,
                pixels,
                width,
                height,
            })
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.previous);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

pub(super) struct Surface {
    hwnd: HWND,
    dib: Option<Dib>,
    // Only read retained pixels after a full successful, initialized first copy.
    published: bool,
}

// winit rebuilds the *entire* extended-style word on some lifecycle
// operations. Read the one-bit invariant on a real paint, not on a timer.
// Recreating the layer invalidates all previously published pixels.
fn ensure_layered(hwnd: HWND) -> Result<bool, String> {
    unsafe {
        let old = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bit = WS_EX_LAYERED.0 as isize;
        if old & bit != 0 {
            return Ok(false);
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, old | bit);
        if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & bit == 0 {
            return Err("Could not enable per-pixel alpha on the Clover window".into());
        }
        Ok(true)
    }
}

impl Surface {
    pub(super) fn new(hwnd: HWND) -> Result<Self, String> {
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err("Missing Clover HWND".into());
            }
            if GetClassLongPtrW(hwnd, GCL_STYLE) as u32 & (CS_OWNDC.0 | CS_CLASSDC.0) != 0 {
                return Err("This window class is incompatible with layered presentation".into());
            }
            ensure_layered(hwnd)?;
        }
        // Keep the style for the life of this HWND, including a renderer
        // rebuild. Never write styles in Drop (possibly after WM_NCDESTROY).
        Ok(Self {
            hwnd,
            dib: None,
            published: false,
        })
    }

    /// True for a published frame. A clean frame is free of compositor calls.
    /// A zero-sized/stale physical viewport is skipped (winit will resize).
    pub(super) fn present(
        &mut self,
        width: u32,
        height: u32,
        source: &[u32],
        all: bool,
    ) -> Result<bool, String> {
        if width == 0 || height == 0 {
            return Ok(false);
        }
        if width > i32::MAX as u32
            || height > i32::MAX as u32
            || (width as usize).checked_mul(height as usize) != Some(source.len())
            || source.len() > isize::MAX as usize / size_of::<u32>()
        {
            return Err("Invalid physical DIB dimensions or BGRA buffer length".into());
        }
        if ensure_layered(self.hwnd)? {
            self.published = false;
        }
        let replacing = self
            .dib
            .as_ref()
            .is_none_or(|d| (d.width, d.height) != (width, height));
        if replacing {
            // Window is borderless, so physical HWND size is identical to
            // client size. Never let a tardy paint resize or move the window.
            let mut r = RECT::default();
            unsafe { GetWindowRect(self.hwnd, &mut r) }
                .map_err(|e| format!("GetWindowRect: {e}"))?;
            if (r.right - r.left, r.bottom - r.top) != (width as i32, height as i32) {
                return Ok(false);
            }
            let next = Dib::new(width, height)?;
            self.dib = Some(next);
            self.published = false;
        }
        let dib = self.dib.as_mut().expect("initialized above");
        #[cfg(test)]
        let prof = std::env::var_os("CLOVER_QA_PROFILE").is_some();
        #[cfg(test)]
        let pt0 = std::time::Instant::now();
        let dirty = if self.published && !all {
            // SAFETY: previous full copy initialized every pixel; dimensions
            // are checked. DC is only used as a synchronous read-only source.
            let dst = unsafe { std::slice::from_raw_parts_mut(dib.pixels.as_ptr(), source.len()) };
            let Some(dirty) = copy_changed(width as usize, source, dst) else {
                return Ok(false);
            };
            Some(dirty)
        } else {
            // First frame, a failed update, or a whole-window change (zoom
            // tween): one bulk copy beats scanning every pixel for spans.
            unsafe { ptr::copy_nonoverlapping(source.as_ptr(), dib.pixels.as_ptr(), source.len()) };
            None // first frame or a failed update: complete repaint
        };
        #[cfg(test)]
        let t_copy = pt0.elapsed().as_secs_f64() * 1000.;
        let size = SIZE {
            cx: width as i32,
            cy: height as i32,
        };
        let origin = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            psize: &size,
            hdcSrc: dib.dc,
            pptSrc: &origin,
            pblend: &blend, // pptDst null: never changes HWND origin
            dwFlags: UPDATE_LAYERED_WINDOW_FLAGS(ULW_ALPHA.0 | ULW_EX_NORESIZE.0),
            prcDirty: dirty.as_ref().map_or(ptr::null(), |r| r),
            ..Default::default()
        };
        // The size flag prevents accidental resize if Windows changed DPI or
        // placement after layout. Rect coordinates are physical/source-local.
        let result = unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info) }.ok();
        #[cfg(test)]
        if prof {
            let total = pt0.elapsed().as_secs_f64() * 1000.;
            eprintln!(
                "present {}x{} copy={:.2}ms uplw={:.2}ms",
                width,
                height,
                t_copy,
                total - t_copy
            );
        }
        self.published = result.is_ok();
        match result {
            Ok(()) => Ok(true),
            Err(error) => {
                let mut r = RECT::default();
                if unsafe { GetWindowRect(self.hwnd, &mut r) }.is_ok()
                    && (r.right - r.left, r.bottom - r.top) != (width as i32, height as i32)
                {
                    return Ok(false);
                }
                Err(format!("UpdateLayeredWindowIndirect: {error}"))
            }
        }
    }

    /// Present only the changed pixel rectangles of an already published frame.
    /// `Ok(true)` means every rectangle was uploaded; `Ok(false)` asks the caller
    /// for a full `present` (layer was recreated, DIB missing or call failed).
    pub(super) fn present_rects(
        &mut self,
        width: u32,
        height: u32,
        source: &[u32],
        rects: &[[usize; 4]],
    ) -> Result<bool, String> {
        if width == 0 || height == 0 {
            return Ok(false);
        }
        if width > i32::MAX as u32
            || height > i32::MAX as u32
            || (width as usize).checked_mul(height as usize) != Some(source.len())
            || source.len() > isize::MAX as usize / size_of::<u32>()
        {
            return Err("Invalid physical DIB dimensions or BGRA buffer length".into());
        }
        if ensure_layered(self.hwnd)? {
            self.published = false;
        }
        match self.dib.as_ref() {
            Some(d) if (d.width, d.height) == (width, height) && self.published => {}
            _ => return Ok(false),
        }
        let mut r = RECT::default();
        unsafe { GetWindowRect(self.hwnd, &mut r) }.map_err(|e| format!("GetWindowRect: {e}"))?;
        if (r.right - r.left, r.bottom - r.top) != (width as i32, height as i32) {
            return Ok(false);
        }
        let dib = self.dib.as_mut().expect("checked above");
        let (w, h) = (width as usize, height as usize);
        let size = SIZE {
            cx: width as i32,
            cy: height as i32,
        };
        let origin = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let dst = unsafe { std::slice::from_raw_parts_mut(dib.pixels.as_ptr(), source.len()) };
        for rect in rects {
            let l = rect[0].min(w);
            let t = rect[1].min(h);
            let rr = rect[2].min(w);
            let b = rect[3].min(h);
            if l >= rr || t >= b {
                continue;
            }
            for y in t..b {
                dst[y * w + l..y * w + rr].copy_from_slice(&source[y * w + l..y * w + rr]);
            }
            let dirty = RECT {
                left: l as i32,
                top: t as i32,
                right: rr as i32,
                bottom: b as i32,
            };
            let info = UPDATELAYEREDWINDOWINFO {
                cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                psize: &size,
                hdcSrc: dib.dc,
                pptSrc: &origin,
                pblend: &blend,
                dwFlags: UPDATE_LAYERED_WINDOW_FLAGS(ULW_ALPHA.0 | ULW_EX_NORESIZE.0),
                prcDirty: &dirty,
                ..Default::default()
            };
            if unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info) }
                .ok()
                .is_err()
            {
                // Let the caller's full present surface the real error.
                self.published = false;
                return Ok(false);
            }
        }
        Ok(true)
    }
}

// Compare one row at a time; copy just its changed span, taking a conservative
// union for the compositor. Identical frames allocate nothing and touch no GDI.
fn copy_changed(width: usize, source: &[u32], retained: &mut [u32]) -> Option<RECT> {
    let mut dirty: Option<RECT> = None;
    for (y, (src, dst)) in source
        .chunks_exact(width)
        .zip(retained.chunks_exact_mut(width))
        .enumerate()
    {
        if src == dst {
            continue;
        }
        let left = src
            .iter()
            .zip(dst.iter())
            .position(|(a, b)| a != b)
            .unwrap();
        let right = src
            .iter()
            .zip(dst.iter())
            .rposition(|(a, b)| a != b)
            .unwrap()
            + 1;
        dst[left..right].copy_from_slice(&src[left..right]);
        let (left, right, y) = (left as i32, right as i32, y as i32);
        if let Some(bounds) = dirty.as_mut() {
            bounds.left = bounds.left.min(left);
            bounds.right = bounds.right.max(right);
            bounds.bottom = y + 1;
        } else {
            dirty = Some(RECT {
                left,
                top: y,
                right,
                bottom: y + 1,
            })
        }
    }
    dirty
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_frame_needs_no_present() {
        let src = [0x80ab_3400; 12];
        let mut same = src;
        assert!(copy_changed(4, &src, &mut same).is_none());
    }
    #[test]
    fn changed_bounds_are_half_open_in_pixel_coordinates() {
        let mut old = [0u32; 20];
        old[5] = u32::MAX;
        let mut src = old;
        src[5] = 0;
        src[7] = 19;
        src[18] = 33;
        let d = copy_changed(5, &src, &mut old).unwrap();
        assert_eq!((d.left, d.top, d.right, d.bottom), (0, 1, 4, 4));
        assert_eq!(src, old);
        assert!(copy_changed(5, &src, &mut old).is_none());
    }
}
