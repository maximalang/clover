//! Windows shares one authored icon family across the EXE, shortcuts, HWND and
//! the notification area. Retain at most the nine authored HICONs on the UI
//! thread; a desktop repaint never reloads any resource or creates a file.
use std::{cell::RefCell, collections::BTreeMap};

use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi as dpi, Shell as sh, WindowsAndMessaging as wm},
};

struct Icon(wm::HICON);
impl Drop for Icon {
    fn drop(&mut self) {
        unsafe {
            let _ = wm::DestroyIcon(self.0);
        }
    }
}
thread_local! { static ICONS:RefCell<BTreeMap<u16,Icon>>=const{RefCell::new(BTreeMap::new())}; }

// Prefer the exact authored frame. For an intermediate scale (e.g. 175%),
// give the shell the next larger one rather than enlarging a smaller bitmap.
fn frame(data: &[u8], want: u16) -> Option<(u16, &[u8])> {
    let count = u16::from_le_bytes(data.get(4..6)?.try_into().ok()?) as usize;
    let (entries, _) = data.get(6..6 + count * 16)?.as_chunks::<16>();
    entries
        .iter()
        .filter_map(|e| {
            let n = if e[0] == 0 { 256 } else { u16::from(e[0]) };
            let off = u32::from_le_bytes(e[12..16].try_into().ok()?) as usize;
            let len = u32::from_le_bytes(e[8..12].try_into().ok()?) as usize;
            Some((n, data.get(off..off.checked_add(len)?)?))
        })
        .min_by_key(|(n, _)| (*n < want, n.abs_diff(want)))
}
pub(super) fn get(d: u32, big: bool) -> Option<wm::HICON> {
    let d = if d == 0 { 96 } else { d };
    let px = unsafe {
        dpi::GetSystemMetricsForDpi(if big { wm::SM_CXICON } else { wm::SM_CXSMICON }, d)
    }
    .clamp(1, 256) as u16;
    let (n, bytes) = frame(super::ICON_ICO, px)?;
    ICONS.with(|cache| {
        let mut c = cache.borrow_mut();
        if let Some(ic) = c.get(&n) {
            return Some(ic.0);
        }
        let sz = i32::from(n);
        // Group resource #1 is also what Explorer and a shortcut with icon
        // index zero use. The identical embedded ICO is a branded fallback.
        let module = unsafe { GetModuleHandleW(None) }.ok();
        let ic = module
            .and_then(|m| {
                unsafe {
                    wm::LoadImageW(
                        Some(m.into()),
                        windows::core::PCWSTR(std::ptr::without_provenance(1)),
                        wm::IMAGE_ICON,
                        sz,
                        sz,
                        wm::LR_DEFAULTCOLOR,
                    )
                }
                .ok()
            })
            .map(|h| wm::HICON(h.0))
            .or_else(|| {
                unsafe {
                    wm::CreateIconFromResourceEx(
                        bytes,
                        true,
                        0x0003_0000,
                        sz,
                        sz,
                        wm::LR_DEFAULTCOLOR,
                    )
                }
                .ok()
            })?;
        c.insert(n, Icon(ic));
        Some(ic)
    })
}
pub(super) fn window(hwnd: HWND, d: u32) {
    for (kind, big) in [(wm::ICON_SMALL, false), (wm::ICON_BIG, true)] {
        if let Some(icon) = get(d, big) {
            unsafe {
                wm::SendMessageW(
                    hwnd,
                    wm::WM_SETICON,
                    Some(WPARAM(kind as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
        }
    }
}
pub(super) fn window_dpi(hwnd: HWND) -> u32 {
    unsafe { dpi::GetDpiForWindow(hwnd) }
}
pub(super) fn tray_dpi(hwnd: HWND) -> u32 {
    let id = sh::NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<sh::NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    if let Ok(r) = unsafe { sh::Shell_NotifyIconGetRect(&id) }
        && r.right > r.left
        && r.bottom > r.top
    {
        let pt = POINT {
            x: r.left + (r.right - r.left) / 2,
            y: r.top + (r.bottom - r.top) / 2,
        };
        let d = window_dpi(unsafe { wm::WindowFromPoint(pt) });
        if d != 0 {
            return d;
        }
    }
    unsafe { dpi::GetDpiForSystem() }
}
#[cfg(test)]
mod tests {
    use super::*;
    // Route a DPI change through the same subclass the two application renderers
    // use, without showing a window, changing a real monitor, or starting the API.
    #[test]
    fn native_window_refreshes_both_icons_when_dpi_changes() {
        use windows::{Win32::Foundation::RECT, core::w};

        struct Hidden(HWND);
        impl Drop for Hidden {
            fn drop(&mut self) {
                unsafe {
                    let _ = wm::DestroyWindow(self.0);
                }
            }
        }

        let hwnd = unsafe {
            wm::CreateWindowExW(
                wm::WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Clover DPI test"),
                wm::WS_POPUP,
                0,
                0,
                32,
                32,
                None,
                None,
                None,
                None,
            )
        }
        .map(Hidden)
        .expect("hidden test HWND");
        assert!(
            unsafe { sh::SetWindowSubclass(hwnd.0, Some(crate::borderless_proc), 1, 0) }.as_bool()
        );
        let mut rect = RECT::default();
        unsafe { wm::GetWindowRect(hwnd.0, &mut rect) }.unwrap();
        for d in [96u32, 144, 192, 96] {
            unsafe {
                wm::SendMessageW(
                    hwnd.0,
                    wm::WM_DPICHANGED,
                    Some(WPARAM(((d << 16) | d) as usize)),
                    Some(LPARAM(std::ptr::addr_of!(rect) as isize)),
                );
            }
            for (kind, big) in [(wm::ICON_SMALL, false), (wm::ICON_BIG, true)] {
                let current = unsafe {
                    wm::SendMessageW(hwnd.0, wm::WM_GETICON, Some(WPARAM(kind as usize)), None)
                };
                assert_eq!(
                    current.0,
                    get(d, big).expect("authored icon").0 as isize,
                    "application HWND icon at {d} DPI"
                );
            }
        }
    }

    #[test]
    fn embedded_frames_cover_common_windows_scales() {
        for (want, source) in [
            (16, 16),
            (20, 20),
            (24, 24),
            (28, 32),
            (32, 32),
            (36, 40),
            (40, 40),
            (48, 48),
            (64, 64),
            (96, 128),
            (128, 128),
            (256, 256),
        ] {
            let (n, data) = frame(crate::ICON_ICO, want).unwrap();
            assert_eq!(n, source);
            assert!(!data.is_empty());
        }
    }
}
