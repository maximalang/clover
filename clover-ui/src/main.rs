#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! clover — окно без рамки и фона: символьные лепестки, подложка ровно под символами.
mod brand_icons;
mod contours;
#[allow(dead_code)] // generated artwork includes unused reference metrics
mod data;
mod login;
mod native_host;
mod native_raster;
mod native_surface;
mod renderer;
#[cfg_attr(
    not(all(feature = "portable", target_arch = "x86_64")),
    allow(dead_code)
)]
mod update_control;
mod window_drag;
mod zoom_grip;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Vec2};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use update_control::UpdateStatus;
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        ClientToScreen, CombineRgn, CreatePolygonRgn, CreateRectRgn, DeleteObject, GetWindowRgn,
        OffsetRgn, RGN_OR, SetWindowRgn, WINDING,
    },
    UI::WindowsAndMessaging::{
        GCLP_HBRBACKGROUND, GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, GetWindowRect,
        HWND_NOTOPMOST, HWND_TOPMOST, IsWindowVisible, PostMessageW, SW_HIDE, SW_SHOW,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOREDRAW, SWP_NOSENDCHANGING, SWP_NOSIZE,
        SWP_NOZORDER, SetClassLongPtrW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, WM_CLOSE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_HSCROLL, WS_OVERLAPPEDWINDOW,
        WS_POPUP, WS_VSCROLL,
    },
};
use winit::platform::windows::WindowExtWindows as _;

const ICON_ICO: &[u8] = include_bytes!("../assets/icon.ico");
const WM_TRAY_CB: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

/// Стабильный сохранённый индекс «нет», не менять при добавлении режимов.
const ANIM_NONE: u8 = 4;
const ANIM_NAMES: [&str; 6] = ["волна", "пульс", "искры", "дождь", "нет", "отклик"];
const CONTOUR_NAMES: [&str; 9] = [
    "символы",
    "точки",
    "линии",
    "блоки",
    "кресты",
    "звёзды",
    "нить",
    "бисер",
    "огранка",
];
const GAP_MIN: f32 = 0.85;
const GAP_MAX: f32 = 1.20;
const ALPHA_MIN: f32 = 0.35;
const ALPHA_MAX: f32 = 0.95;
const SCALE_MIN: f32 = 0.22;
const SCALE_MAX: f32 = 2.6;

/// Основное окно и контекст egui для обработчика трея (живёт в скрытом окне).
static TRAY_LINK: std::sync::Mutex<(isize, Option<egui::Context>)> =
    std::sync::Mutex::new((0, None));
/// Трей показал окно: нужна серия кадров, чтобы после показа не осталось белого кадра.
static SHOW_PING: AtomicBool = AtomicBool::new(false);
/// HICON трея: после перезапуска explorer иконку надо добавить заново.
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);

/// Сообщение "TaskbarCreated", которое Windows рассылает при создании/перезапуске панели задач.
fn taskbar_created_msg() -> u32 {
    use std::sync::OnceLock;
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe {
        windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(windows::core::w!(
            "TaskbarCreated"
        ))
    })
}

// Shell_NotifyIcon copies the image; retain our shared HICON for HWND/Explorer.
fn tray_notify(hwnd: HWND, add: bool) -> bool {
    use windows::Win32::UI::{Shell as sh, WindowsAndMessaging as wm};
    let Some(icon) = brand_icons::get(brand_icons::tray_dpi(hwnd), false)
        .or_else(|| unsafe { wm::LoadIconW(None, wm::IDI_APPLICATION) }.ok())
    else {
        return false;
    };
    if !add && TRAY_ICON.load(Ordering::Relaxed) == icon.0 as isize {
        return true;
    }
    let mut nid = sh::NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<sh::NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: sh::NIF_ICON | sh::NIF_MESSAGE | sh::NIF_TIP,
        uCallbackMessage: WM_TRAY_CB,
        hIcon: icon,
        ..Default::default()
    };
    let tip: Vec<u16> = "clover".encode_utf16().collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    let ok = unsafe { sh::Shell_NotifyIconW(if add { sh::NIM_ADD } else { sh::NIM_MODIFY }, &nid) }
        .as_bool();
    if ok {
        TRAY_ICON.store(icon.0 as isize, Ordering::Relaxed);
    }
    ok
}

fn tray_log(m: &str) {
    if let Some(dir) = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .map(|p| p.join("clover"))
    {
        let _ = std::fs::create_dir_all(&dir);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("tray.log"))
        {
            let _ = writeln!(f, "{m}");
        }
    }
}

// winit keeps WS_CAPTION on undecorated top-level windows and may restore it on show.
// A native caption repainted on focus changes leaves clipped strips under transparent petals.
fn tray_styles(style: u32, ex: u32) -> (u32, u32) {
    (
        (style & !(WS_OVERLAPPEDWINDOW.0 | WS_HSCROLL.0 | WS_VSCROLL.0)) | WS_POPUP.0,
        (ex | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0,
    )
}

// The entire shaped window is client area. Never let the default non-client
// painter write into the transparent surface, even while winit restores styles.
/// Only static hit rectangles cross into this window's native procedure. No
/// hook, timer, other window or global mouse state; keep the existing HRGN.
#[derive(Default)]
struct CaptionMap {
    enabled: bool,
    ppp: f32,
    controls: Vec<Rect>,
}
impl CaptionMap {
    fn is_caption(&self, x: f32, y: f32) -> bool {
        self.enabled
            && self.ppp > 0.
            && !self
                .controls
                .iter()
                .any(|r| r.contains(Pos2::new(x / self.ppp, y / self.ppp)))
    }
}
thread_local! {static CAPTION:std::cell::RefCell<CaptionMap>=std::cell::RefCell::new(CaptionMap::default());
static MOVING:std::cell::Cell<bool>=const {std::cell::Cell::new(false)};}
unsafe extern "system" fn borderless_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _data: usize,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::{
        Foundation::LRESULT,
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass},
            WindowsAndMessaging::{WM_NCACTIVATE, WM_NCDESTROY, WM_NCPAINT},
        },
    };
    match msg {
        windows::Win32::UI::WindowsAndMessaging::WM_DPICHANGED => {
            brand_icons::window(hwnd, (wp.0 & 0xffff) as u32);
        }
        windows::Win32::UI::WindowsAndMessaging::WM_NCHITTEST => {
            let px = (lp.0 as u16 as i16) as i32;
            let py = ((lp.0 >> 16) as u16 as i16) as i32;
            let mut r = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok()
                && CAPTION.with(|z| {
                    z.borrow()
                        .is_caption((px - r.left) as f32, (py - r.top) as f32)
                })
            {
                return LRESULT(windows::Win32::UI::WindowsAndMessaging::HTCAPTION as isize);
            }
        }
        windows::Win32::UI::WindowsAndMessaging::WM_ENTERSIZEMOVE => {
            MOVING.with(|v| v.set(true));
        }
        windows::Win32::UI::WindowsAndMessaging::WM_EXITSIZEMOVE => {
            MOVING.with(|v| v.set(false));
            if let Some(c) = TRAY_LINK.lock().unwrap().1.clone() {
                c.request_repaint();
            }
        }
        windows::Win32::UI::WindowsAndMessaging::WM_NCLBUTTONDBLCLK
            if wp.0 == windows::Win32::UI::WindowsAndMessaging::HTCAPTION as usize =>
        {
            return LRESULT(0);
        }
        windows::Win32::UI::WindowsAndMessaging::WM_NCRBUTTONUP
            if wp.0 == windows::Win32::UI::WindowsAndMessaging::HTCAPTION as usize =>
        {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return LRESULT(0);
        }
        WM_NCPAINT => return LRESULT(0),
        WM_NCACTIVATE => return unsafe { DefSubclassProc(hwnd, msg, wp, LPARAM(-1)) },
        WM_NCDESTROY => unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(borderless_proc), id);
        },
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn sync_tray_window(h: HWND) {
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let (target, target_ex) = tray_styles(style, ex);
        if (style, ex) == (target, target_ex) {
            return;
        }
        if style != target {
            SetWindowLongPtrW(h, GWL_STYLE, target as isize);
        }
        if ex != target_ex {
            SetWindowLongPtrW(h, GWL_EXSTYLE, target_ex as isize);
        }
        let _ = SetWindowPos(
            h,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

// Pin one integer center pixel: rounding every half step in the same direction drifts.
fn zoom_origin(start: i32, size: i32, next: i32) -> i32 {
    start + size / 2 - next / 2
}

fn tray_main() -> isize {
    TRAY_LINK.lock().unwrap().0
}

fn tray_show_main() {
    let main = tray_main();
    if main == 0 {
        return;
    }
    let h = HWND(main as *mut core::ffi::c_void);
    unsafe {
        let ok = ShowWindow(h, SW_SHOW);
        let _ = SetWindowPos(
            h,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let _ = SetForegroundWindow(h);
        tray_log(&format!(
            "show prev_visible={} now={}",
            ok.as_bool(),
            IsWindowVisible(h).as_bool()
        ));
    }
    SHOW_PING.store(true, Ordering::Relaxed);
    let ctx = TRAY_LINK.lock().unwrap().1.clone();
    if let Some(c) = ctx {
        c.request_repaint();
    }
}

fn tray_hide_main() {
    let main = tray_main();
    if main != 0 {
        unsafe {
            let _ = ShowWindow(HWND(main as *mut core::ffi::c_void), SW_HIDE);
        }
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::{Win32::UI::WindowsAndMessaging as wm, core::w};
    // SAFETY: HWND and message parameters come from this window's Win32 callback.
    unsafe {
        match msg {
            WM_TRAY_CB => {
                let ev = (lp.0 & 0xFFFF) as u32;
                if ev == wm::WM_LBUTTONUP || ev == wm::WM_RBUTTONUP {
                    tray_log(&format!("callback ev={ev:#x} main={}", tray_main()));
                }
                if ev == wm::WM_LBUTTONUP {
                    tray_show_main();
                } else if ev == wm::WM_RBUTTONUP {
                    let mut pt = POINT::default();
                    let _ = wm::GetCursorPos(&mut pt);
                    let menu = wm::CreatePopupMenu().unwrap_or_default();
                    let _ = wm::AppendMenuW(menu, wm::MF_STRING, 1, w!("Показать clover"));
                    let _ = wm::AppendMenuW(menu, wm::MF_STRING, 2, w!("Скрыть в трей"));
                    let _ = wm::AppendMenuW(menu, wm::MF_STRING, 3, w!("Выход"));
                    let _ = SetForegroundWindow(hwnd);
                    let _ = wm::TrackPopupMenu(
                        menu,
                        wm::TPM_RIGHTBUTTON | wm::TPM_BOTTOMALIGN | wm::TPM_RIGHTALIGN,
                        pt.x,
                        pt.y,
                        Some(0),
                        hwnd,
                        None,
                    );
                    let _ = wm::PostMessageW(Some(hwnd), wm::WM_NULL, WPARAM(0), LPARAM(0));
                    let _ = wm::DestroyMenu(menu);
                }
                windows::Win32::Foundation::LRESULT(0)
            }
            m if m == taskbar_created_msg() => {
                if tray_notify(hwnd, true) {
                    let _ = tray_notify(hwnd, false);
                }
                windows::Win32::Foundation::LRESULT(0)
            }
            wm::WM_SETTINGCHANGE | wm::WM_DISPLAYCHANGE | wm::WM_DPICHANGED => {
                let _ = tray_notify(hwnd, false);
                windows::Win32::Foundation::LRESULT(0)
            }
            wm::WM_COMMAND => {
                match (wp.0 & 0xFFFF) as u32 {
                    1 => tray_show_main(),
                    2 => tray_hide_main(),
                    3 => {
                        let main = tray_main();
                        if main != 0 {
                            let _ = PostMessageW(
                                Some(HWND(main as *mut core::ffi::c_void)),
                                WM_CLOSE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    _ => {}
                }
                windows::Win32::Foundation::LRESULT(0)
            }
            _ => wm::DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

struct Tray {
    hwnd: HWND,
}

impl Tray {
    fn new(ctx: &egui::Context, main: HWND) -> Option<Self> {
        use windows::{
            Win32::{System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging as wm},
            core::w,
        };
        let hinst = unsafe { GetModuleHandleW(None) }.ok()?;
        let hinstance = windows::Win32::Foundation::HINSTANCE(hinst.0);
        let class = w!("clover_tray_wnd");
        let wc = wm::WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: hinstance,
            lpszClassName: class,
            ..Default::default()
        };
        unsafe {
            let _ = wm::RegisterClassW(&wc);
        }
        let hwnd = unsafe {
            wm::CreateWindowExW(
                wm::WINDOW_EX_STYLE(0),
                class,
                w!("clover tray"),
                wm::WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .ok()?;
        let ok = tray_notify(hwnd, true);
        if ok {
            let _ = tray_notify(hwnd, false);
        } // Now the shell has a tray location.
        if !ok {
            unsafe {
                let _ = wm::DestroyWindow(hwnd);
            }
            return None;
        }
        {
            let mut g = TRAY_LINK.lock().unwrap();
            g.0 = main.0 as isize;
            g.1 = Some(ctx.clone());
        }
        Some(Self { hwnd })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        use windows::Win32::UI::{Shell as sh, WindowsAndMessaging as wm};
        let nid = sh::NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<sh::NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        unsafe {
            let _ = sh::Shell_NotifyIconW(sh::NIM_DELETE, &nid);
            TRAY_ICON.store(0, Ordering::Relaxed);
            let _ = wm::DestroyWindow(self.hwnd);
        }
    }
}

/// Порт и пароль-ключ живого движка из clover.toml рядом с окном (или выше по дереву).
fn read_clover_toml() -> Option<(u16, String)> {
    let mut cands: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(v) = std::env::var("CLOVER_TOML") {
        cands.push(v.into());
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut d = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..4 {
            if let Some(dir) = d {
                cands.push(dir.join("clover.toml"));
                d = dir.parent().map(|p| p.to_path_buf());
            } else {
                break;
            }
        }
    }
    if let Ok(c) = std::env::current_dir() {
        cands.push(c.join("clover.toml"));
    }
    for p in cands {
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        if let Some(api) = parse_desktop_api(&text) {
            return Some(api);
        }
    }
    None
}

/// Read only the desktop endpoint's top-level fields, never table-local names.
fn parse_desktop_api(text: &str) -> Option<(u16, String)> {
    #[derive(Deserialize)]
    struct ApiFields {
        port: Option<u16>,
        password: Option<String>,
    }

    let fields: ApiFields = toml::from_str(text).ok()?;
    // Do not mistake unrelated ancestor tables for desktop API configuration.
    if fields.port.is_none() && fields.password.is_none() {
        return None;
    }
    Some((
        fields.port.unwrap_or_else(clover::config::default_port),
        fields.password.unwrap_or_default(),
    ))
}

const ICON128: &[u8] = include_bytes!("../assets/icon128.rgba");
const CARD_FONT: f32 = 13.0;
const CARD_LH: f32 = 18.0;
const CARD_CH: f32 = 26.0;
/// Сколько аккаунтов показывается в панели до строки с точками.
const ACC_PAGE: usize = 5;
const CARD_ROWS: usize = 9;
const MARGIN: f32 = 16.0;
/// Сдвиги лепестков из раскладки data.rs: все четыре просвета между соседними
/// лепестками равны (70 px), и каждый лепесток равноудалён от центра клевера (66 px).
const DELTAS: [Vec2; 4] = [
    Vec2::new(-59.7, 16.3), // claude
    Vec2::new(7.3, 62.9),   // gpt
    Vec2::new(46.8, -25.3), // gemini
    Vec2::new(3.9, -56.1),  // grok
];
/// Середина перекрестия между лепестками (для центральных кнопок).
const AXIS: Vec2 = Vec2::new(439.5, 445.5);

/// Сдвиги лепестков с учётом выбранного расстояния между ними (gap = 1.0 — базовое).
fn petal_deltas(gap: f32) -> [Vec2; 4] {
    let mut d = DELTAS;
    if (gap - 1.0).abs() > 1e-4 {
        for (i, p) in data::PETALS.iter().enumerate() {
            let px = p.cx / 100.0 * data::STAGE + DELTAS[i].x;
            let py = p.cy / 100.0 * data::STAGE + DELTAS[i].y;
            d[i] = DELTAS[i] + Vec2::new((px - AXIS.x) * (gap - 1.0), (py - AXIS.y) * (gap - 1.0));
        }
    }
    d
}

fn c(rgb: [u8; 3], a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], (a.clamp(0.0, 1.0) * 255.0) as u8)
}

const DIM: Color32 = Color32::from_rgb(0x4e, 0x58, 0x68);
const DIM2: Color32 = Color32::from_rgb(0x8a, 0x95, 0xa8);
const FAINT: Color32 = Color32::from_rgb(0x39, 0x42, 0x4f);
const GREEN: Color32 = Color32::from_rgb(0x3d, 0xdc, 0x88);
const AMBER: Color32 = Color32::from_rgb(0xe0, 0xb2, 0x5f);
const RED: Color32 = Color32::from_rgb(0xe0, 0x79, 0x5f);

fn mon(sz: f32) -> FontId {
    FontId::monospace(sz)
}

fn spaced(s: &str) -> String {
    s.chars()
        .flat_map(|ch| [ch, ' '])
        .collect::<String>()
        .trim_end()
        .to_string()
}

static ALPHA_F: AtomicU32 = AtomicU32::new(0x3F4CCCCD); // 0.80 — базовая прозрачность фона

fn bg(a: f32) -> Color32 {
    let base = f32::from_bits(ALPHA_F.load(Ordering::Relaxed));
    let v = a * base / 0.80;
    Color32::from_rgba_unmultiplied(8, 10, 15, (v.clamp(0.0, 1.0) * 255.0) as u8)
}

// системный VPN: ищем поднятый туннельный адаптер (wintun/wireguard/openvpn/tap/...)
/// Что показывать в списке аккаунтов: имя, а без имени — почта или прочерк.
fn acc_title(a: &Acc, max: usize) -> String {
    let raw = if a.name.is_empty() || a.name == "unnamed" {
        a.email.as_deref().filter(|e| !e.is_empty()).unwrap_or("—")
    } else {
        a.name.as_str()
    };
    raw.chars().take(max).collect()
}

fn sys_vpn() -> Option<String> {
    use windows::Win32::NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    };
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut sz: u32 = 16 * 1024;
        let mut buf: Vec<u64> = Vec::new();
        let mut complete = false;
        for _ in 0..3 {
            buf.resize((sz as usize).div_ceil(8), 0);
            let r = GetAdaptersAddresses(
                0,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut sz,
            );
            if r == 0 {
                complete = true;
                break;
            }
            if sz as usize <= buf.len() * 8 {
                return None;
            }
        }
        if !complete {
            return None;
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = &*p;
            let friendly = a.FriendlyName.to_string().unwrap_or_default();
            let desc = a.Description.to_string().unwrap_or_default().to_lowercase();
            let tunnel = a.IfType == 131
                || [
                    "vpn",
                    "tunnel",
                    "wintun",
                    "wireguard",
                    "openvpn",
                    "tap-",
                    "warp",
                    "tailscale",
                    "outline",
                ]
                .iter()
                .any(|k| desc.contains(k));
            if tunnel && a.OperStatus == IfOperStatusUp && !friendly.is_empty() {
                return Some(friendly);
            }
            p = a.Next as *const _;
        }
    }
    None
}

// ── сохраняемое состояние окна ──────────────────────────────────────
#[derive(Serialize, Deserialize, Default, Clone)]
struct Persist {
    x: Option<f32>,
    y: Option<f32>,
    scale: Option<f32>,
    alpha: Option<f32>,
    gap: Option<f32>,
    anim: Option<u8>,
    contour: Option<u8>,
    api: Option<String>,
    #[serde(default)]
    servers: Vec<String>,
}

fn state_path() -> std::path::PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    std::path::Path::new(&base)
        .join("clover")
        .join("window.json")
}

fn load_state() -> Persist {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(path: &std::path::Path, state: &Persist) -> std::io::Result<()> {
    use std::{fs, io::Write as _};
    let data = serde_json::to_vec_pretty(state)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = fs::File::create_new(&tmp)?;
    let write = file.write_all(&data).and_then(|()| file.sync_all());
    drop(file);
    let result = write.and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

// A server edit is an explicit save. It cannot depend on the next geometry
// tick (or on having an outer_rect at all). Commit before changing selection.
fn save_server(
    path: &std::path::Path,
    last: &mut Persist,
    servers: &mut Vec<String>,
    server: String,
) -> std::io::Result<usize> {
    let mut next = last.clone();
    next.servers.clone_from(servers);
    let index = remember_server(&mut next.servers, server);
    save_state(path, &next)?;
    servers.clone_from(&next.servers);
    *last = next;
    Ok(index)
}

// ── геометрия ───────────────────────────────────────────────────────
fn stage_bbox(d: &[Vec2; 4]) -> (f32, f32, f32, f32) {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for (i, p) in data::PETALS.iter().enumerate() {
        let (a, b, c, e) = data::petal_bbox(p);
        x0 = x0.min(a + d[i].x);
        y0 = y0.min(b + d[i].y);
        x1 = x1.max(c + d[i].x);
        y1 = y1.max(e + d[i].y);
    }
    (x0, y0, x1, y1)
}

fn stage_size(d: &[Vec2; 4]) -> Vec2 {
    let (x0, y0, x1, y1) = stage_bbox(d);
    Vec2::new(x1 - x0 + 2.0 * MARGIN, y1 - y0 + 2.0 * MARGIN)
}

/// Координаты сцены → координаты окна.
#[derive(Clone, Copy)]
struct Xf {
    bx: f32,
    by: f32,
    k: f32,
    d: [Vec2; 4],
}

impl Xf {
    fn p(&self, i: usize, x: f32, y: f32) -> Pos2 {
        Pos2::new(
            (MARGIN + x + self.d[i].x - self.bx) * self.k,
            (MARGIN + y + self.d[i].y - self.by) * self.k,
        )
    }

    fn center(&self) -> Pos2 {
        Pos2::new(
            (MARGIN + AXIS.x - self.bx) * self.k,
            (MARGIN + AXIS.y - self.by) * self.k,
        )
    }

    fn s(&self, v: f32) -> f32 {
        v * self.k
    }
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    Main,
    Net,
}

/// Строка-уведомление в карточке или панели: ошибка (янтарь) или итог (зелёный).
#[derive(Clone)]
struct Notice {
    text: String,
    good: bool,
}

fn warn(text: impl Into<String>) -> Option<Notice> {
    Some(Notice {
        text: text.into(),
        good: false,
    })
}

fn done(text: impl Into<String>) -> Option<Notice> {
    Some(Notice {
        text: text.into(),
        good: true,
    })
}

#[derive(Clone)]
struct Acc {
    name: String,
    /// «настроен», «пауза», «нет маршрута», «нужен вход» — what the row says
    /// when this account cannot take a turn right now.
    status: &'static str,
    /// The address the site reported; `None` until a probe learns one.
    email: Option<String>,
    /// The plan the site reported (`Plus`, `Pro`, `Max 20x`, `Free`); `None`
    /// when no probe could tell.
    subscription: Option<String>,
    checked: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum EditKind {
    AccRename,
    Server,
    Api,
    ApiKey,
}

struct Edit {
    i: usize,
    kind: EditKind,
    buf: String,
}

/// Only accept a single public endpoint. A bare address must specify a port.
fn server_address(raw: &str) -> Result<String, &'static str> {
    let raw = raw.trim();
    if raw.contains(['@', '?', '#']) {
        return Err("Без логина и пароля");
    }
    let explicit = raw.contains("://");
    let host = raw.split_once("://").map_or(raw, |(_, h)| h);
    let host = host.strip_suffix('/').unwrap_or(host);
    if raw.len() > 320
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || host.is_empty()
        || host.ends_with(':')
        || host.contains(['/', '\\'])
        || (!explicit
            && !host
                .rsplit_once(':')
                .is_some_and(|(_, p)| p.parse::<u16>().is_ok_and(|n| n != 0)))
    {
        return Err("Нужны адрес и порт");
    }
    let url = if explicit {
        raw.to_owned()
    } else {
        format!("http://{host}")
    };
    clover::api::desktop::public_proxy(&url).ok_or("Проверьте адрес и порт")
}

fn remember_server(servers: &mut Vec<String>, server: String) -> usize {
    servers
        .iter()
        .position(|v| v == &server)
        .unwrap_or_else(|| {
            servers.push(server);
            servers.len() - 1
        })
}

impl Edit {
    fn input(&mut self, event: &egui::Event) {
        match event {
            egui::Event::Text(s) | egui::Event::Paste(s) => {
                if self.kind == EditKind::Server {
                    if matches!(event, egui::Event::Paste(_)) {
                        // Never accept a truncated paste or append to a stale address.
                        self.buf = if s.len() > 1024 {
                            "?".into()
                        } else {
                            s.trim().into()
                        };
                    } else if self.buf.len() <= 320 {
                        self.buf.push_str(s);
                    }
                    return;
                }
                let lim: usize = if self.kind == EditKind::AccRename {
                    18
                } else {
                    128
                };
                let remaining = lim.saturating_sub(self.buf.chars().count());
                self.buf
                    .extend(s.chars().filter(|ch| !ch.is_control()).take(remaining));
            }
            egui::Event::Key {
                key: egui::Key::Backspace,
                pressed: true,
                ..
            } => {
                self.buf.pop();
            }
            _ => {}
        }
    }
    fn display_server(&self) -> String {
        let input = self.buf.trim();
        let authority = input.split_once("://").map_or(input, |(_, host)| host);
        if input.contains(['@', '?', '#', '%', '\\', '\n', '\r'])
            || authority.trim_end_matches('/').contains('/')
        {
            return "••••".to_owned();
        }
        let count = self.buf.chars().count();
        if count > 25 {
            format!("…{}", self.buf.chars().skip(count - 24).collect::<String>())
        } else {
            self.buf.clone()
        }
    }
}

struct Site {
    on: bool,
    ms: f32,
    tok: String,
    share: u32,
    rps: f64,
    hist: [u8; 9],
    observations: Option<u64>,
    busy_until: Option<f64>,
    activity: contours::Activity,
    view: View,
    accs: Vec<Acc>,
    acc: usize,
    /// Страница списка аккаунтов в панели (по четыре строки).
    acc_page: usize,
    /// Сеть и kill-switch — свои у каждого лепестка.
    net_sys: bool,
    vpn_srv: usize,
    vpn_on: bool,
    route: Option<String>,
    kill: bool,
    ready: bool,
    cooldown: Option<String>,
    notice: Option<Notice>,
}

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Toggle(usize),
    Ping(usize),
    Share(usize),
    View(usize, View),
    AccPanel(usize),
    AccPick(usize, usize),
    AccPage(usize, i32),
    AccNew(usize),
    AccRelogin(usize),
    AccCheck(usize),
    AccAskDelete(usize),
    AccDelYes,
    AccDelNo,
    LoginCancel,
    ServerSel(usize, usize),
    NetToggle(usize),
    FirstLoginViaProxy(usize),
    KillSwitch(usize),
    Alpha,
    Gap,
    Anim,
    EditStart(usize, EditKind),
    EditOk,
    EditCancel,
    CopyApi,
    CopyKey,
    Refresh,
    Cfg,
    TopMost,
    ResetZoom,
    Contour,
}

struct Clover {
    sites: Vec<Site>,
    hits: Vec<(Rect, Act)>,
    fills: Vec<Fill>,
    hwnd: Option<HWND>,
    scale: f32,
    cfg_open: bool,
    topmost: bool,
    _tray: Option<Tray>,
    last: Persist,
    saved_at: f64,
    window_drag: window_drag::WindowDrag,
    scale_target: f32,
    zoom: contours::ZoomTween,
    canvas_scale: f32,
    canvas_ack: Option<[i32; 2]>,
    sys_vpn: Option<String>,
    sys_t: f64,
    last_net_probe: Option<f64>,
    servers: Vec<String>,
    edit: Option<Edit>,
    del_confirm: Option<(usize, usize)>,
    /// Открытая панель аккаунтов: индекс лепестка.
    acc_open: Option<usize>,
    action_seq: u64,
    shown: bool,
    alpha: f32,
    gap: f32,
    anim: u8,
    contour: u8,
    api: String,
    api_key: String,
    slider_drag: Option<u8>,
    zoom_grip: Option<zoom_grip::ZoomGrip>,
    slider_used: bool,
    pending_until: f64,
    slider_rects: Vec<(Rect, u8)>,
    line_map: Vec<std::collections::HashMap<(u16, u16), char>>,
    rims: Vec<contours::Rim>,
    limits: Vec<Vec<[f32; 2]>>,
    heat: Vec<f32>,
    copied: Option<(u8, f64)>,
    filled_region: Option<RegionKey>,
    fitted: bool,
    /// сколько кадров подряд дорисовать после старта/показа (гасит белый первый кадр)
    warm: u8,
    was_visible: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct RegionKey {
    width2: u32,
    gap: u32,
    pad2: [u32; 2],
    ppp: u32,
    panel: Option<[i32; 4]>,
}

fn client_origin(hwnd: HWND) -> Option<Pos2> {
    let mut origin = POINT::default();
    unsafe { ClientToScreen(hwnd, &mut origin) }
        .as_bool()
        .then(|| Pos2::new(origin.x as f32, origin.y as f32))
}

fn tw(p: &egui::Painter, text: &str, font: &FontId) -> f32 {
    p.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
}

/// Символ линии контура по шагам к соседним клеткам пути (шаги нормализуются по знаку).
fn line_glyph(a: (i32, i32), b: (i32, i32)) -> char {
    let sg = |v: i32| v.signum();
    let a = (sg(a.0), sg(a.1));
    let b = (sg(b.0), sg(b.1));
    if a == b || (a.0 == -b.0 && a.1 == -b.1) {
        return match (a.0, a.1) {
            (0, _) => '│',
            (_, 0) => '─',
            (x, y) if x == y => '\\',
            _ => '/',
        };
    }
    let mut dirs = [false; 4]; // вправо, влево, вниз, вверх
    for (x, y) in [a, b] {
        if x > 0 {
            dirs[0] = true;
        }
        if x < 0 {
            dirs[1] = true;
        }
        if y > 0 {
            dirs[2] = true;
        }
        if y < 0 {
            dirs[3] = true;
        }
    }
    match dirs {
        [true, false, true, false] => '┌',
        [false, true, true, false] => '┐',
        [true, false, false, true] => '└',
        [false, true, false, true] => '┘',
        _ => {
            if a.0 == 0 || a.1 == 0 || b.0 == 0 || b.1 == 0 {
                '+'
            } else if a.0 * a.1 > 0 || b.0 * b.1 > 0 {
                '\\'
            } else {
                '/'
            }
        }
    }
}

/// Карта «клетка пути → символ линии» для каждого лепестка.
fn build_line_maps() -> Vec<std::collections::HashMap<(u16, u16), char>> {
    data::PETALS
        .iter()
        .map(|meta| {
            let n = meta.path.len();
            let mut m = std::collections::HashMap::new();
            for j in 0..n {
                let cur = meta.path[j];
                let prev = meta.path[(j + n - 1) % n];
                let next = meta.path[(j + 1) % n];
                let d1 = (prev.0 as i32 - cur.0 as i32, prev.1 as i32 - cur.1 as i32);
                let d2 = (next.0 as i32 - cur.0 as i32, next.1 as i32 - cur.1 as i32);
                m.insert((cur.1, cur.0), line_glyph(d1, d2));
            }
            m
        })
        .collect()
}

/// Точка внутри полигона (best-каст).
fn point_in_poly(p: Pos2, poly: &[Pos2]) -> bool {
    let mut inside = false;
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        if (a.y > p.y) != (b.y > p.y) && p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x {
            inside = !inside;
        }
    }
    inside
}

/// Заливка внутри контура лепестка: полигон по клеткам пути, 2× суперсэмплинг.
struct Fill {
    hit: Vec<[f32; 2]>,
    tex: egui::TextureHandle,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

/// Полигон лепестка по клеткам пути: вершины — центры клеток, сдвинутые наружу
/// вдоль нормали на `expand` px (ровная параллельная кривая без ступенек).
fn petal_poly(meta: &data::Petal, expand: f32) -> Vec<[f32; 2]> {
    let cell = data::STAGE / data::COLS as f32;
    let lh = data::STAGE / data::ROWS as f32;
    let n = meta.path.len();
    let base: Vec<[f32; 2]> = meta
        .path
        .iter()
        .map(|&(c, r)| [(c as f32 + 0.5) * cell, (r as f32 + 0.5) * lh])
        .collect();
    let (mut mx, mut my) = (0.0f32, 0.0f32);
    for p in &base {
        mx += p[0];
        my += p[1];
    }
    mx /= n as f32;
    my /= n as f32;
    (0..n)
        .map(|i| {
            let p = base[i];
            let a = base[(i + n - 1) % n];
            let b = base[(i + 1) % n];
            let (tx, ty) = (b[0] - a[0], b[1] - a[1]);
            let l = (tx * tx + ty * ty).sqrt().max(1e-3);
            let (mut nx, mut ny) = (ty / l, -tx / l);
            if nx * (p[0] - mx) + ny * (p[1] - my) < 0.0 {
                nx = -nx;
                ny = -ny;
            }
            [p[0] + nx * expand, p[1] + ny * expand]
        })
        .collect()
}

fn petal_centroid(meta: &data::Petal) -> [f32; 2] {
    let polygon = petal_poly(meta, 0.0);
    let mut cross_sum = 0.0;
    let mut x_sum = 0.0;
    let mut y_sum = 0.0;
    for (index, current) in polygon.iter().enumerate() {
        let next = polygon[(index + 1) % polygon.len()];
        let cross = current[0] * next[1] - next[0] * current[1];
        cross_sum += cross;
        x_sum += (current[0] + next[0]) * cross;
        y_sum += (current[1] + next[1]) * cross;
    }
    if cross_sum.abs() <= f32::EPSILON {
        let count = polygon.len() as f32;
        return polygon.iter().fold([0.0, 0.0], |sum, point| {
            [sum[0] + point[0] / count, sum[1] + point[1] / count]
        });
    }
    [x_sum / (3.0 * cross_sum), y_sum / (3.0 * cross_sum)]
}

fn petal_panel_center(xf: &Xf, i: usize) -> Pos2 {
    let [mut x, mut y] = petal_centroid(&data::PETALS[i]);
    // The asymmetric Grok lobe's centroid needs a small inset from its right
    // and lower edges to keep the account card wholly inside the petal.
    if i == 3 {
        x -= 16.0;
        y -= 4.0;
    }
    xf.p(i, x, y)
}

// Paint only: the native region, masks, provider controls and hit areas never move.
#[allow(clippy::too_many_arguments)]
fn paint_rim(
    p: &egui::Painter,
    xf: &Xf,
    i: usize,
    rim: &contours::Rim,
    style: u8,
    anim: u8,
    color: [u8; 3],
    on: bool,
    t: f64,
    phase: Option<f32>,
    gain: f32,
) {
    let pts = rim.points(style);
    let rgb = if on { color } else { [112, 118, 128] };
    let base_alpha = if on { 0.71 } else { 0.43 };
    // Same contour and width at rest, joined in one egui path rather than
    // hundreds of individually tessellated line caps. Animated widths stay precise.
    let still =
        !on || gain <= 0. || anim == ANIM_NONE || (anim == contours::RESPONSE && phase.is_none());
    if style == contours::THREAD && still {
        p.add(egui::Shape::closed_line(
            pts.iter().map(|&[x, y]| xf.p(i, x, y)).collect(),
            egui::Stroke::new(xf.s(2.).max(0.85), c(rgb, base_alpha)),
        ));
        return;
    }
    for (j, &[x, y]) in pts.iter().enumerate() {
        let at = xf.p(i, x, y);
        let h = if on && gain > 0. {
            gain * contours::light(anim, j as f32 / pts.len() as f32, y, t, i, phase)
        } else {
            0.
        };
        let col = c(contours::lit_rgb(rgb, h), base_alpha + 0.40 * h);
        let next = pts[(j + 1) % pts.len()];
        match style {
            contours::PEARLS => {
                // Even physical spacing, independent of font and glyph width.
                p.circle_filled(at, xf.s(1.75 + 1.75 * h).max(0.82), col);
            }
            contours::FACETS => {
                p.line_segment(
                    [at, xf.p(i, next[0], next[1])],
                    egui::Stroke::new(xf.s(1.35 + 1.15 * h).max(0.70), col),
                );
                let d = xf.s(2.4 + 1.9 * h).max(1.0);
                p.add(egui::Shape::convex_polygon(
                    vec![
                        at + Vec2::new(0., -d),
                        at + Vec2::new(d, 0.),
                        at + Vec2::new(0., d),
                        at + Vec2::new(-d, 0.),
                    ],
                    col,
                    egui::Stroke::NONE,
                ));
            }
            _ => {
                p.line_segment(
                    [at, xf.p(i, next[0], next[1])],
                    egui::Stroke::new(xf.s(2.0 + 2.4 * h).max(0.85), col),
                );
            }
        }
    }
}

fn settings_step(act: Act, primary: bool, secondary: bool, inside_settings: bool) -> Option<i8> {
    match (primary, secondary) {
        (true, false) => Some(-1),
        (false, true)
            if inside_settings
                && matches!(
                    act,
                    Act::Anim
                        | Act::Contour
                        | Act::Alpha
                        | Act::Gap
                        | Act::ResetZoom
                        | Act::TopMost
                ) =>
        {
            Some(1)
        }
        _ => None,
    }
}
fn cycle_id(current: u8, step: i8, count: usize) -> u8 {
    (current as i16 + step as i16).rem_euclid(count as i16) as u8
}
fn dismiss_on_release(
    panel: Option<Rect>,
    point: Option<Pos2>,
    clicked: bool,
    slider_used: bool,
    press_inside_panel: bool,
) -> bool {
    clicked
        && !slider_used
        && !press_inside_panel
        && panel.zip(point).is_some_and(|(r, p)| !r.contains(p))
}

fn anim_period_ms(anim: u8) -> Option<u64> {
    match anim {
        0 | 3 => Some(66),              // волна, дождь
        1 | 2 => Some(83),              // пульс, искры
        contours::RESPONSE => Some(33), // отклик — только пока идёт вспышка
        _ => None,
    }
}

fn repaint_delay(
    interpolating: bool,
    animating: Option<u64>,
    waiting: bool,
) -> std::time::Duration {
    std::time::Duration::from_millis(if interpolating {
        16
    } else if let Some(ms) = animating {
        ms
    } else if waiting {
        100
    } else {
        2050
    })
}

fn make_fill(
    ctx: &egui::Context,
    meta: &data::Petal,
    poly: &[[f32; 2]],
    hit: Vec<[f32; 2]>,
) -> Fill {
    let n = poly.len();
    let (mut mx, mut my) = (0.0f32, 0.0f32);
    for p in poly {
        mx += p[0];
        my += p[1];
    }
    mx /= n as f32;
    my /= n as f32;
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in poly {
        x0 = x0.min(p[0]);
        y0 = y0.min(p[1]);
        x1 = x1.max(p[0]);
        y1 = y1.max(p[1]);
    }
    x0 -= 3.0;
    y0 -= 3.0;
    x1 += 3.0;
    y1 += 3.0;
    let (w, h) = ((x1 - x0).ceil() as usize, (y1 - y0).ceil() as usize);
    let mut cov = vec![0f32; w * h];
    for sy in 0..(h * 2) {
        let y = y0 + (sy as f32 + 0.5) * 0.5;
        let mut xs: Vec<f32> = Vec::new();
        for i in 0..n {
            let a = poly[i];
            let b = poly[(i + 1) % n];
            if (a[1] <= y) != (b[1] <= y) {
                xs.push(a[0] + (y - a[1]) / (b[1] - a[1]) * (b[0] - a[0]));
            }
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for pair in xs.chunks(2) {
            if pair.len() < 2 {
                break;
            }
            let xa = pair[0].max(x0);
            let xb = pair[1].min(x1);
            if xb <= xa {
                continue;
            }
            let ia = (xa - x0).floor().max(0.0) as usize;
            let ib = (((xb - x0).ceil() as usize) + 1).min(w);
            for i in ia..ib {
                let l = (x0 + i as f32).max(xa);
                let r = (x0 + i as f32 + 1.0).min(xb);
                if r > l {
                    cov[sy / 2 * w + i] += (r - l) * 0.5;
                }
            }
        }
    }
    let dmax = poly
        .iter()
        .map(|p| ((p[0] - mx).powi(2) + (p[1] - my).powi(2)).sqrt())
        .fold(1.0f32, f32::max);
    let mut px = Vec::with_capacity(w * h * 4);
    for ty in 0..h {
        let y = y0 + ty as f32 + 0.5;
        for tx in 0..w {
            let x = x0 + tx as f32 + 0.5;
            let a = cov[ty * w + tx].min(1.0);
            let d = (((x - mx).powi(2) + (y - my).powi(2)).sqrt() / dmax).min(1.0);
            let k = (0.95 + 0.05 * (1.0 - d)) * a;
            px.extend_from_slice(&[255, 255, 255, (k.clamp(0.0, 1.0) * 255.0) as u8]);
        }
    }
    let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &px);
    let tex = ctx.load_texture(
        format!("fill-{}", meta.name),
        img,
        egui::TextureOptions::LINEAR,
    );
    Fill {
        hit,
        tex,
        x0,
        y0,
        x1,
        y1,
    }
}

impl Clover {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let hwnd = cc.window_handle().ok().and_then(|h| match h.as_raw() {
            RawWindowHandle::Win32(w) => Some(HWND(w.hwnd.get() as *mut core::ffi::c_void)),
            _ => None,
        });
        if let Some(win) = cc.winit_window() {
            win.set_undecorated_shadow(false);
        }
        Self::for_window(&cc.egui_ctx, hwnd)
    }
    fn for_window(ctx: &egui::Context, hwnd: Option<HWND>) -> Self {
        // A single updater wakes whichever desktop renderer created this context.
        // Tests never start a network-backed release check.
        #[cfg(all(feature = "portable", target_arch = "x86_64"))]
        if !cfg!(test) {
            spawn_update_check(ctx.clone());
        }
        #[cfg(not(all(feature = "portable", target_arch = "x86_64")))]
        update_guard().unavailable();
        if let Some(h) = hwnd {
            unsafe {
                SetClassLongPtrW(h, GCLP_HBRBACKGROUND, 0);
                let _ =
                    windows::Win32::UI::Shell::SetWindowSubclass(h, Some(borderless_proc), 1, 0);
            }
            brand_icons::window(h, brand_icons::window_dpi(h));
            sync_tray_window(h);
        }
        // Свой трей: Shell_NotifyIconW на скрытом окне. Левая кнопка открывает
        // окно, правая — меню; за такую развязку tray_icon не умеет.
        let tray = hwnd.and_then(|h| Tray::new(ctx, h));

        let st = load_state();
        let sc = st.scale.unwrap_or(1.0).clamp(SCALE_MIN, SCALE_MAX);
        let mut alpha = st.alpha.unwrap_or(0.80).clamp(0.4, 0.95);
        let mut gap = st.gap.unwrap_or(1.0).clamp(GAP_MIN, GAP_MAX);
        let mut anim = st.anim.unwrap_or(0);
        let mut contour = st.contour.unwrap_or(0);
        let mut api = st
            .api
            .clone()
            .unwrap_or_else(|| "https://api.clover.local/v1".to_string());
        let mut api_key = String::new();
        if let Some((port, pw)) = read_clover_toml() {
            api = format!("http://127.0.0.1:{port}/v1");
            api_key = pw;
        }
        // отладочный запуск вида: CLOVER_UI="cfg=1,gap=1.08,alpha=0.55,anim=1,hub=2"
        let mut cfg_open0 = false;
        if let Ok(e) = std::env::var("CLOVER_UI") {
            for kv in e.split(',') {
                if let Some((k, v)) = kv.split_once('=') {
                    match k.trim() {
                        "cfg" => cfg_open0 = v.trim() == "1",
                        "gap" => gap = v.trim().parse().unwrap_or(gap),
                        "alpha" => alpha = v.trim().parse().unwrap_or(alpha),
                        "anim" => anim = v.trim().parse().unwrap_or(anim),
                        "contour" => contour = v.trim().parse().unwrap_or(contour),
                        _ => {}
                    }
                }
            }
        }
        if usize::from(anim) >= ANIM_NAMES.len() {
            anim = ANIM_NONE;
        }
        if usize::from(contour) >= CONTOUR_NAMES.len() {
            contour = 0;
        }
        let limits: Vec<_> = data::PETALS.iter().map(|p| petal_poly(p, 5.)).collect();
        let rims: Vec<_> = data::PETALS
            .iter()
            .map(|p| contours::Rim::new(petal_poly(p, 0.)))
            .collect();
        let fills = data::PETALS
            .iter()
            .enumerate()
            .map(|(i, p)| {
                make_fill(
                    ctx,
                    p,
                    &contours::backdrop(&rims[i], &limits[i], contour),
                    contours::hit_envelope(&rims[i], &limits[i], contour),
                )
            })
            .collect();
        let sites = data::PETALS
            .iter()
            .map(|_| {
                let accs = Vec::new();
                Site {
                    on: false,
                    ms: 0.,
                    tok: "—".into(),
                    share: 0,
                    rps: 0.,
                    hist: [0; 9],
                    observations: None,
                    busy_until: None,
                    activity: contours::Activity::default(),
                    view: View::Main,
                    accs,
                    acc: 0,
                    acc_page: 0,
                    net_sys: true,
                    vpn_srv: 0,
                    vpn_on: false,
                    route: None,
                    kill: false,
                    ready: false,
                    cooldown: None,
                    notice: None,
                }
            })
            .collect();
        Self {
            sites,
            hits: Vec::new(),
            fills,
            hwnd,
            scale: sc,
            scale_target: sc,
            zoom: contours::ZoomTween::new(sc),
            canvas_scale: contours::capacity(sc, SCALE_MAX),
            canvas_ack: None,
            sys_vpn: None,
            sys_t: -10.0,
            last_net_probe: None,
            servers: st
                .servers
                .iter()
                .filter_map(|s| clover::api::desktop::public_proxy(s))
                .collect(),
            edit: None,
            del_confirm: None,
            acc_open: None,
            action_seq: 0,
            shown: false,
            alpha,
            gap,
            anim,
            contour,
            api,
            api_key,
            slider_drag: None,
            zoom_grip: None,
            slider_used: false,
            pending_until: 0.,
            slider_rects: Vec::new(),
            line_map: build_line_maps(),
            heat: vec![0.; data::ROWS * data::COLS],
            rims,
            limits,
            copied: None,
            cfg_open: cfg_open0,
            topmost: true,
            _tray: tray,
            last: st,
            saved_at: 0.0,
            window_drag: window_drag::WindowDrag::default(),
            filled_region: None,
            fitted: false,
            warm: 2,
            was_visible: false,
        }
    }

    /// Символ контура с учётом выбранного стиля.
    fn contour_glyph(&self, i: usize, r: usize, k: usize, ch: char) -> char {
        match self.contour {
            0 => ch,
            1 => '·',
            2 => self
                .line_map
                .get(i)
                .and_then(|m| m.get(&(r as u16, k as u16)).copied())
                .unwrap_or(ch),
            3 => '█',
            4 => '+',
            5 => '*',
            _ => ch,
        }
    }

    fn finish_edit(&mut self, ed: Edit) {
        let v = ed.buf.trim().to_string();
        if v.is_empty() && ed.kind != EditKind::Server {
            return;
        }
        match ed.kind {
            EditKind::AccRename => {
                if let Some(a) = self.sites[ed.i].accs.get(self.sites[ed.i].acc) {
                    self.send(
                        ed.i,
                        Command::Rename(provider_name(ed.i).into(), a.name.clone(), v),
                    );
                }
            }
            EditKind::Server => {
                let Ok(server) = server_address(&v) else {
                    self.edit = Some(ed);
                    return;
                };
                let Ok(k) = save_server(&state_path(), &mut self.last, &mut self.servers, server)
                else {
                    self.sites[ed.i].notice = warn("Ошибка записи");
                    self.edit = Some(ed);
                    return;
                };
                let site = &mut self.sites[ed.i];
                if !site.vpn_on {
                    site.vpn_srv = k;
                    site.net_sys = false;
                }
                site.notice = done("сохранено");
            }
            EditKind::Api => self.api = v,
            EditKind::ApiKey => self.api_key = v,
        }
    }

    fn send(&mut self, i: usize, cmd: Command) {
        if !clover::api::desktop::submit(cmd) {
            self.sites[i].notice = warn("сервер недоступен");
        } else {
            self.sites[i].notice = None;
            self.sys_t = -10.;
        }
    }

    fn refresh(&mut self, v: &serde_json::Value, t: f64) {
        // Итог последней команды — один раз на её номер: «проверено: 2»,
        // «не сохранено» и прочие ответы движка вместо вечной плашки.
        if let Some(action) = v.get("action") {
            let seq = action["seq"].as_u64().unwrap_or(0);
            if seq != self.action_seq {
                self.action_seq = seq;
                let message = action["msg"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !message.is_empty()
                    && let Some(leaf) = action["leaf"].as_str()
                    && let Some(i) = (0..self.sites.len()).find(|i| provider_name(*i) == leaf)
                {
                    self.sites[i].notice = Some(Notice {
                        text: message,
                        good: action["ok"] == true,
                    });
                }
            }
        }
        for (i, s) in self.sites.iter_mut().enumerate() {
            let key = provider_name(i);
            let leaf = &v["leaves"][key];
            s.on = leaf["enabled"] == true;
            s.kill = leaf["kill"] == true;
            s.ready = leaf["ready"] == true;
            s.cooldown = leaf["retry_after"].as_u64().and_then(cooldown_label);
            s.route = v["routes"][key].as_str().map(str::to_owned);
            s.vpn_on = s.route.is_some();
            if let Some(route) = &s.route {
                s.net_sys = false;
                if route != "mixed" && route != "configured" {
                    s.vpn_srv = remember_server(&mut self.servers, route.clone());
                }
            }
            let stats = &v["stats"][key];
            s.observations = stats["requests"].as_u64();
            s.activity.observe(s.observations, t);
            s.ms = stats["latency_ms"].as_f64().unwrap_or_default() as f32;
            s.rps = stats["rps"].as_f64().unwrap_or_default();
            s.share = stats["share"].as_u64().unwrap_or_default().min(100) as u32;
            s.tok = stats["tok_s"]
                .as_u64()
                .filter(|n| *n > 0)
                .map(|t| t.to_string())
                .unwrap_or_else(|| "—".into());
            if let Ok(hist) = serde_json::from_value(stats["hist"].clone()) {
                s.hist = hist;
            }
            // Do not change the selected identity underneath a pending confirmation.
            if self.del_confirm.is_some_and(|(idx, _)| idx == i)
                || self.edit.as_ref().is_some_and(|e| e.i == i)
            {
                continue;
            }
            let rows = v["accounts"][key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(account_row)
                .collect();
            update_accounts(s, rows, self.acc_open == Some(i));
        }
    }

    fn hide(&self) {
        if let Some(h) = self.hwnd {
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
        }
    }

    /// Controls are hit-tested after painting. Anchor their tween at this input
    /// frame, not at the following paint (which adds a full frame of dead time).
    fn aim_zoom(&mut self, ctx: &egui::Context, now: f64, target: f32) {
        if self.scale_target != target {
            self.scale_target = target;
            let _ = self.zoom.sample(now, self.scale, target);
            ctx.request_repaint();
        }
    }

    /// Масштаб, при котором окно целиком влезает в экран (с запасом под панель задач).
    fn fit(&self, ctx: &egui::Context) -> f32 {
        ctx.input(|i| i.viewport().monitor_size)
            .map(|m| {
                let base = stage_size(&petal_deltas(self.gap));
                ((m.x - 24.0) / base.x).min((m.y - 60.0) / base.y).min(1.0)
            })
            .unwrap_or(1.0)
    }

    /// Масштаб окна с сохранением центра на экране (SetWindowPos — работает и для
    /// окна без рамки, которому winit не даёт менять размер через ViewportCommand).
    fn resize_canvas(&mut self, ctx: &egui::Context, new: f32) {
        let new = new.clamp(SCALE_MIN, SCALE_MAX);
        let now = stage_size(&petal_deltas(self.gap)) * new;
        self.canvas_scale = new;
        let Some(h) = self.hwnd else { return };
        let ppp = ctx.pixels_per_point();
        // центр — из живого окна (GetWindowRect): egui outer_rect приходит на кадр позже,
        // и при зуме окно уползало в сторону
        let mut r = RECT::default();
        if unsafe { GetWindowRect(h, &mut r) }.is_err() {
            return;
        }
        let w = (now.x * ppp).round() as i32;
        let hgt = (now.y * ppp).round() as i32;
        let x = zoom_origin(r.left, r.right - r.left, w);
        let y = zoom_origin(r.top, r.bottom - r.top, hgt);
        let dx = r.left - x;
        let dy = r.top - y;
        if r.right - r.left == w && r.bottom - r.top == hgt {
            return;
        }
        unsafe {
            // Moving a shaped top-level window moves its old client-coordinate mask too.
            // Translate the previous *visible* mask in the SAME native operation rather
            // than letting DWM present it 1-3 frames at a new screen position.
            let previous = CreateRectRgn(0, 0, 0, 0);
            let have = !previous.is_invalid() && GetWindowRgn(h, previous).0 > 0;
            if have {
                let _ = OffsetRgn(previous, dx, dy);
            }
            let resized = SetWindowPos(
                h,
                None,
                x,
                y,
                w,
                hgt,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_NOREDRAW,
            )
            .is_ok();
            if resized {
                self.canvas_ack = Some([w, hgt]);
                self.filled_region = None;
                ctx.request_repaint();
            }
            if !(resized && have && SetWindowRgn(h, Some(previous), false) != 0)
                && !previous.is_invalid()
            {
                let _ = DeleteObject(previous.into());
            }
        }
    }

    /// Рабочая зона окна: объединение залитых лепестков и переданных прямоугольников
    /// (центральные кнопки, панель настроек). Остальное окно пропускает клики сквозь себя.
    fn apply_region(&self, ctx: &egui::Context, xf: &Xf, rects: &[Rect], redraw: bool) {
        let Some(h) = self.hwnd else { return };
        let ppp = ctx.pixels_per_point();
        unsafe {
            let total = CreateRectRgn(0, 0, 0, 0);
            for (i, outline) in self.fills.iter().map(|f| &f.hit).enumerate() {
                let pts: Vec<POINT> = outline // рабочая область строго по фону лепестка
                    .iter()
                    .map(|p| {
                        let q = xf.p(i, p[0], p[1]);
                        POINT {
                            x: (q.x * ppp).round() as i32,
                            y: (q.y * ppp).round() as i32,
                        }
                    })
                    .collect();
                let r = CreatePolygonRgn(&pts, WINDING);
                let _ = CombineRgn(Some(total), Some(total), Some(r), RGN_OR);
                let _ = DeleteObject(r.into());
            }
            for r in rects {
                let rr = CreateRectRgn(
                    (r.left() * ppp).floor() as i32,
                    (r.top() * ppp).floor() as i32,
                    (r.right() * ppp).ceil() as i32,
                    (r.bottom() * ppp).ceil() as i32,
                );
                let _ = CombineRgn(Some(total), Some(total), Some(rr), RGN_OR);
                let _ = DeleteObject(rr.into());
            }
            let _ = SetWindowRgn(h, Some(total), redraw);
        }
    }

    fn persist(&mut self, ctx: &egui::Context, t: f64) {
        if t - self.saved_at < 0.7 {
            return;
        }
        if let Some(r) = ctx.input(|i| i.viewport().outer_rect) {
            let reserve = (r.size() - stage_size(&petal_deltas(self.gap)) * self.scale) * 0.5;
            let visual_origin = r.min + reserve;
            let p = Persist {
                x: Some(visual_origin.x),
                y: Some(visual_origin.y),
                scale: Some(self.scale),
                alpha: Some(self.alpha),
                gap: Some(self.gap),
                anim: Some(self.anim),
                contour: Some(self.contour),
                api: Some(self.api.clone()),
                servers: self.servers.clone(),
            };
            let changed = self
                .last
                .x
                .map(|x| (x - visual_origin.x).abs() > 1.5)
                .unwrap_or(true)
                || self
                    .last
                    .y
                    .map(|y| (y - visual_origin.y).abs() > 1.5)
                    .unwrap_or(true)
                || self
                    .last
                    .scale
                    .map(|s| (s - self.scale).abs() > 0.001)
                    .unwrap_or(true)
                || self.last.alpha != p.alpha
                || self.last.gap != p.gap
                || self.last.anim != p.anim
                || self.last.contour != p.contour
                || self.last.api != p.api
                || self.last.servers != p.servers;
            if changed {
                if save_state(&state_path(), &p).is_ok() {
                    self.last = p;
                }
                self.saved_at = t;
            }
        }
    }
}

struct NetView<'a> {
    servers: &'a [String],
    sys_name: Option<&'a str>,
}

fn concise_decimal(x: f64, places: usize) -> String {
    if !x.is_finite() || x < 0. {
        return "—".into();
    }
    let mut s = format!("{x:.places$}");
    if places > 0 {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s.replace('.', ",")
}
fn latency_value(ms: f32) -> (String, &'static str) {
    if !ms.is_finite() || ms <= 0. {
        ("—".into(), "")
    } else if ms < 1000. {
        (format!("{ms:.0}"), "мс")
    } else {
        (concise_decimal(ms as f64 / 1000., 1), "с")
    }
}
fn history_tail(hist: &[u8; 9], n: Option<u64>) -> &[u8] {
    let valid = n.unwrap_or(0).min(9) as usize;
    &hist[9 - valid..]
}

const INK: [u8; 3] = [0xe6, 0xec, 0xf6];

/// Ядро клевера: небольшой диск с парой тонких значков — настройки сверху, обновление снизу.
/// Значки нарисованы линиями в тон штриховке лепестков, без шрифтовых глифов.
struct Hub {
    cc: Pos2,
    r: f32,
    k: f32,
    cfg_on: bool,
    cfg_hot: bool,
    upd_hot: bool,
    ref_col: Color32,
    checking: bool,
}

impl Hub {
    fn s(&self, v: f32) -> f32 {
        v * self.k
    }

    /// Ширина линии значка: та же тонкость, что у штриховки лепестков.
    fn stroke(&self) -> f32 {
        self.s(1.4).max(0.9)
    }

    fn paint(&self, p: &egui::Painter) {
        let cc = self.cc;
        let r = self.r;
        let rc = self.ref_col;
        let rc3 = [rc.r(), rc.g(), rc.b()];
        // Диск без обводки: заливка ровно как у лепестков.
        p.add(egui::Shape::Ellipse(egui::epaint::EllipseShape::filled(
            cc,
            Vec2::splat(r),
            bg(0.80),
        )));
        // Лёгкая подсветка половины диска под курсором — видно, куда нажимаешь.
        let rl = r * 0.93;
        let half = |up: bool| -> Vec<Pos2> {
            (0..=16)
                .map(|i| {
                    let f = i as f32 / 16.0;
                    let a = if up {
                        std::f32::consts::PI + std::f32::consts::PI * f
                    } else {
                        std::f32::consts::PI * f
                    };
                    cc + Vec2::new(a.cos(), a.sin()) * rl
                })
                .collect()
        };
        if self.cfg_on || self.cfg_hot {
            let a = if self.cfg_on { 0.09 } else { 0.055 };
            p.add(egui::Shape::convex_polygon(
                half(true),
                c(INK, a),
                egui::Stroke::NONE,
            ));
        } else if self.upd_hot {
            p.add(egui::Shape::convex_polygon(
                half(false),
                c(rc3, 0.10),
                egui::Stroke::NONE,
            ));
        }
        let dy = r * 0.44;
        let ink = if self.cfg_on || self.cfg_hot {
            c(INK, 1.0)
        } else {
            DIM2
        };
        self.gear(p, Pos2::new(cc.x, cc.y - dy), r * 0.25, ink);
        let icol = if self.upd_hot || self.checking {
            c(INK, 1.0)
        } else {
            rc
        };
        self.arrow(p, Pos2::new(cc.x, cc.y + dy), r * 0.20, icol);
    }

    /// Настройки — круглая шестерёнка: обод и восемь зубьев вокруг.
    fn gear(&self, p: &egui::Painter, at: Pos2, ro: f32, col: Color32) {
        let w = self.stroke() * 0.9;
        let st = egui::Stroke::new(w, col);
        let rim = ro * 0.62;
        p.circle_stroke(at, rim, st);
        for k in 0..8 {
            let a = k as f32 * std::f32::consts::TAU / 8.0;
            let dir = Vec2::new(a.cos(), a.sin());
            p.line_segment([at + dir * rim, at + dir * ro], st);
        }
    }

    /// Круговая стрелка: дуга с наконечником.
    fn arrow(&self, p: &egui::Painter, at: Pos2, rad: f32, col: Color32) {
        let w = self.stroke();
        let arc_r = rad * 0.78;
        let a0 = -1.05f32;
        let a1 = a0 + 4.55;
        let steps = 22usize;
        let pts: Vec<Pos2> = (0..=steps)
            .map(|i| {
                let a = a0 + (a1 - a0) * i as f32 / steps as f32;
                at + Vec2::new(a.cos(), a.sin()) * arc_r
            })
            .collect();
        p.circle_filled(at + Vec2::new(a0.cos(), a0.sin()) * arc_r, w * 0.5, col);
        p.add(egui::Shape::line(pts, egui::Stroke::new(w, col)));
        let end = at + Vec2::new(a1.cos(), a1.sin()) * arc_r;
        let tang = Vec2::new(-a1.sin(), a1.cos());
        let nrm = Vec2::new(a1.cos(), a1.sin());
        let tip = end + tang * (arc_r * 0.80);
        let base = end - tang * (arc_r * 0.12);
        let wing = arc_r * 0.48;
        p.add(egui::Shape::convex_polygon(
            vec![tip, base + nrm * wing, base - nrm * wing],
            col,
            egui::Stroke::NONE,
        ));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Borrow the existing paint and hit-test buffers; avoid allocation or mutable application state in rendering"
)]
fn draw_card(
    p: &egui::Painter,
    xf: &Xf,
    i: usize,
    meta: &data::Petal,
    s: &Site,
    cw: f32,
    net: &NetView,
    edit: Option<&Edit>,
    hits: &mut Vec<(Rect, Act)>,
) {
    let cell = xf.s(cw);
    let lh = xf.s(CARD_LH);
    let w = CARD_CH * cell;
    let origin = xf.p(
        i,
        meta.cx / 100.0 * data::STAGE - CARD_CH * cw / 2.0,
        meta.cy / 100.0 * data::STAGE - CARD_ROWS as f32 * CARD_LH / 2.0,
    );
    let left = origin.x;
    let top = origin.y;
    let mid = left + w / 2.0;
    let right = left + w;
    let y = |r: usize| top + r as f32 * lh;
    let fs = xf.s(CARD_FONT);
    let f_name = mon(xf.s(14.0));
    let f_hdr = mon(xf.s(11.0));
    let f_big = mon(xf.s(15.5));
    let f_sm = mon(xf.s(10.5));
    let f_lbl = mon(fs);

    let on = s.on;
    let vpn_on = if s.net_sys {
        net.sys_name.is_some()
    } else {
        s.vpn_on
    };
    let a_text = if on { 1.0 } else { 0.38 };
    let acc = c(meta.color, if on { 1.0 } else { 0.35 });
    let ink = c([0xe6, 0xec, 0xf6], a_text);
    let dim = c([0x4e, 0x58, 0x68], a_text);
    let dim2 = c([0x8a, 0x95, 0xa8], a_text);
    let faint = c([0x33, 0x3d, 0x4b], a_text);

    // подложка строки — только по ширине её содержимого
    let strip = |r: usize, x0: f32, x1: f32| {
        let rect = Rect::from_min_max(
            Pos2::new(x0 - 2.0, y(r) - 0.5),
            Pos2::new(x1 + 2.0, y(r) + lh - 2.0),
        );
        p.rect_filled(rect, 3.0, bg(0.86));
    };

    // кнопка [ слово ]: скобки приглушённые, слово цветом; align: 0 — лево, 1 — центр, 2 — право
    let btn = |hits: &mut Vec<(Rect, Act)>,
               x: f32,
               row: usize,
               label: &str,
               col: Color32,
               align: i8,
               act: Act| {
        let mut job = egui::text::LayoutJob::default();
        for (text, color) in [("[ ", FAINT), (label, col), (" ]", FAINT)] {
            job.append(
                text,
                0.,
                egui::TextFormat {
                    font_id: f_lbl.clone(),
                    color,
                    ..Default::default()
                },
            );
        }
        let galley = p.layout_job(job);
        let wt = galley.size().x;
        let x0 = match align {
            0 => x,
            1 => x - wt * 0.5,
            _ => x - wt,
        };
        p.galley(Pos2::new(x0, y(row) + xf.s(1.)), galley, Color32::WHITE);
        hits.push((
            Rect::from_min_size(Pos2::new(x0 - 2.0, y(row)), Vec2::new(wt + 4.0, lh)),
            act,
        ));
    };

    // строка «метка слева — точечный лидер — значение справа»
    let line = |r: usize, label: &str, val: &str, col: Color32| {
        strip(r, left, right);
        p.text(
            Pos2::new(left, y(r) + xf.s(1.0)),
            Align2::LEFT_TOP,
            label,
            f_lbl.clone(),
            dim,
        );
        p.text(
            Pos2::new(right, y(r) + xf.s(2.5)),
            Align2::RIGHT_TOP,
            val,
            f_sm.clone(),
            col,
        );
        let lx0 = left + tw(p, label, &f_lbl) + xf.s(6.0);
        let lx1 = right - tw(p, val, &f_sm) - xf.s(6.0);
        let dw = tw(p, "·", &f_lbl).max(1.0);
        let n = ((lx1 - lx0) / dw) as usize;
        if lx1 > lx0 && n > 0 {
            p.text(
                Pos2::new(lx0, y(r) + xf.s(1.0)),
                Align2::LEFT_TOP,
                "·".repeat(n),
                f_lbl.clone(),
                faint,
            );
        }
    };

    // r0: имя слева, справа — статус или название раздела
    let nm = spaced(meta.name);
    strip(0, left, right);
    p.text(
        Pos2::new(left, y(0) - xf.s(0.5)),
        Align2::LEFT_TOP,
        &nm,
        f_name,
        acc,
    );
    let (hdr, hcol) = match s.view {
        View::Main if !on => ("○ выкл", DIM),
        View::Main if s.ready => ("● доступен", GREEN),
        View::Main => s
            .cooldown
            .as_deref()
            .map_or(("○ нет доступа", DIM), |label| (label, AMBER)),
        View::Net => ("Прокси", dim2),
    };
    let notice_hdr = s.notice.as_ref().map(|n| clip(&n.text, 14));
    let (hdr, hcol) = match (&notice_hdr, &s.notice) {
        (Some(text), Some(n)) => (text.as_str(), if n.good { GREEN } else { AMBER }),
        _ => (hdr, hcol),
    };
    p.text(
        Pos2::new(right, y(0) + xf.s(1.5)),
        Align2::RIGHT_TOP,
        hdr,
        f_hdr.clone(),
        hcol,
    );

    // r1: на главном виде — строка «акк … · впн …», в остальных разделах пунктир
    if s.view == View::Main {
        let an: String = s
            .accs
            .get(s.acc)
            .map(|a| a.name.chars().take(10).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "—".into());
        let vpn_t = if s.net_sys {
            net.sys_name
                .map(|x| x.chars().take(11).collect::<String>())
                .unwrap_or_else(|| "—".to_string())
        } else if s.vpn_on {
            s.route
                .as_deref()
                .unwrap_or("—")
                .split("://")
                .last()
                .unwrap_or("—")
                .chars()
                .take(11)
                .collect()
        } else {
            "выкл".to_string()
        };
        let t1 = format!("акк {}", an);
        let t2 = format!(" · впн {}", vpn_t);
        let w1 = tw(p, &t1, &f_hdr);
        let w2 = tw(p, &t2, &f_hdr);
        let x0 = mid - (w1 + w2) * 0.5;
        p.text(
            Pos2::new(x0, y(1)),
            Align2::LEFT_TOP,
            &t1,
            f_hdr.clone(),
            dim2,
        );
        p.text(
            Pos2::new(x0 + w1, y(1)),
            Align2::LEFT_TOP,
            &t2,
            f_hdr.clone(),
            if vpn_on { ink } else { dim },
        );
    } else {
        let dots = "· ".repeat(CARD_CH as usize / 2);
        p.text(
            Pos2::new(mid, y(1)),
            Align2::CENTER_TOP,
            dots.trim_end(),
            f_hdr.clone(),
            faint,
        );
    }

    match s.view {
        View::Main => {
            // Two aligned columns: responsiveness & output, then actual usage.
            // No fake gauges, dotted leaders or placeholder "pulse" before a measurement.
            let gutter = xf.s(12.);
            let col = (w - gutter) * 0.5;
            let x2 = left + col + gutter;
            let mt = mon(xf.s(11.));
            let caption = c([0x9b, 0xa9, 0xb9], if on { 0.93 } else { 0.65 });
            let value_col = c([0xe6, 0xec, 0xf6], if on { 1. } else { 0.69 });
            let metric = |x: f32, row: f32, label: &str, val: &str, unit: &str| {
                let yy = top + lh * row;
                p.text(
                    Pos2::new(x, yy),
                    Align2::LEFT_TOP,
                    label,
                    mt.clone(),
                    caption,
                );
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    val,
                    0.,
                    egui::TextFormat {
                        font_id: f_big.clone(),
                        color: if val == "—" { dim2 } else { value_col },
                        ..Default::default()
                    },
                );
                if !unit.is_empty() {
                    job.append(
                        &format!(" {unit}"),
                        0.,
                        egui::TextFormat {
                            font_id: f_sm.clone(),
                            color: caption,
                            ..Default::default()
                        },
                    );
                }
                let galley = p.layout_job(job);
                p.galley(Pos2::new(x, yy + xf.s(12.)), galley, Color32::WHITE);
            };
            let (lat, unit) = latency_value(s.ms);
            metric(left, 1.98, "Отклик", &lat, unit);
            let tokens = if s.tok == "-" || s.tok.is_empty() {
                "—"
            } else {
                &s.tok
            };
            metric(
                x2,
                1.98,
                "Выдача ≈",
                tokens,
                if tokens == "—" { "" } else { "ток/с" },
            );
            let rate = if s.observations.is_some() {
                concise_decimal(s.rps, 2)
            } else {
                "—".into()
            };
            metric(left, 4.27, "Запросы/с", &rate, "");
            let share = if s.observations.is_some() {
                s.share.to_string()
            } else {
                "—".into()
            };
            metric(
                x2,
                4.27,
                "Доля · 1 мин",
                &share,
                if share == "—" { "" } else { "%" },
            );
            let share_box =
                Rect::from_min_size(Pos2::new(x2, top + lh * 4.27), Vec2::new(col, lh * 1.65));
            hits.push((share_box, Act::Share(i)));
            // A tiny latency trace belongs with latency, not between navigation buttons.
            let h = history_tail(&s.hist, s.observations);
            if h.len() >= 2 {
                let ey = top + lh * 3.86;
                let dx = (col - xf.s(2.)) / (h.len() - 1) as f32;
                let path = h
                    .iter()
                    .enumerate()
                    .map(|(j, n)| {
                        Pos2::new(
                            left + j as f32 * dx,
                            ey - xf.s(4.) * n.saturating_sub(2).min(7) as f32 / 7.,
                        )
                    })
                    .collect();
                p.add(egui::Shape::line(
                    path,
                    egui::Stroke::new(
                        xf.s(0.85).max(0.55),
                        c(meta.color, if on { 0.49 } else { 0.28 }),
                    ),
                ));
            }

            // r7: [ вкл/выкл ] слева, [ пинг ] справа
            let busy = s.busy_until.is_some();
            btn(
                hits,
                left,
                7,
                if on { "вкл" } else { "выкл" },
                if on { GREEN } else { DIM2 },
                0,
                Act::Toggle(i),
            );
            btn(
                hits,
                right,
                7,
                if busy { "···" } else { "обновить" },
                if busy {
                    AMBER
                } else if on {
                    DIM2
                } else {
                    DIM
                },
                2,
                Act::Ping(i),
            );

            // r8: [ аккаунт ] слева, [ впн ] справа
            let empty = s.accs.is_empty();
            btn(
                hits,
                left,
                8,
                if empty && !login::phase().busy() {
                    "+ Войти"
                } else {
                    "Аккаунты"
                },
                if empty { GREEN } else { DIM2 },
                0,
                if empty && !login::phase().busy() {
                    Act::AccNew(i)
                } else {
                    Act::AccPanel(i)
                },
            );
            btn(
                hits,
                right,
                8,
                "Прокси",
                if vpn_on { GREEN } else { DIM2 },
                2,
                Act::View(i, View::Net),
            );
        }
        View::Net => {
            let text = |row: usize, title: &str, color| {
                p.text(
                    Pos2::new(mid, y(row) + xf.s(1.0)),
                    Align2::CENTER_TOP,
                    title,
                    f_hdr.clone(),
                    color,
                );
            };
            if let Some(ed) = edit.filter(|e| e.i == i && e.kind == EditKind::Server) {
                text(2, "Новый прокси", ink);
                text(3, "Вставьте адрес · Ctrl+V", DIM2);
                strip(4, left, right);
                if ed.buf.is_empty() {
                    text(4, "host:8080", DIM2);
                } else {
                    text(4, &format!("{}_", ed.display_server()), ink);
                }
                match server_address(&ed.buf) {
                    Ok(_) => {
                        text(5, "Адрес корректен", GREEN);
                        btn(hits, left, 8, "Сохранить", GREEN, 0, Act::EditOk);
                    }
                    Err(_) if ed.buf.is_empty() => text(5, "HTTP · HTTPS · SOCKS5", DIM2),
                    Err(reason) => text(5, reason, AMBER),
                }
                text(6, "Без автоподключения", DIM2);
                btn(hits, right, 8, "Отмена", DIM2, 2, Act::EditCancel);
                return;
            }
            let locked = matches!(s.route.as_deref(), Some("mixed" | "configured"));
            let count = net.servers.len();
            let current = s.vpn_srv.min(count.saturating_sub(1));
            if locked {
                text(2, "Индивидуальные настройки", AMBER);
                text(3, "Прокси заданы аккаунтам", DIM2);
            } else {
                if s.net_sys {
                    line(
                        2,
                        "VPN",
                        &clip(net.sys_name.unwrap_or("не обнаружен"), 16),
                        dim2,
                    );
                } else {
                    line(
                        2,
                        "Прокси",
                        if s.vpn_on {
                            "подключён"
                        } else {
                            "отключён"
                        },
                        if s.vpn_on { GREEN } else { DIM2 },
                    );
                }
                if let Some(server) = net.servers.get(current) {
                    let short = if server.chars().count() > 26 && server.is_ascii() {
                        format!("{}…{}", &server[..13], &server[server.len() - 12..])
                    } else {
                        clip(server, 26)
                    };
                    text(3, &short, if s.net_sys { DIM2 } else { ink });
                    if count > 1 && !s.vpn_on {
                        btn(
                            hits,
                            left,
                            4,
                            "<",
                            DIM2,
                            0,
                            Act::ServerSel(i, (current + count - 1) % count),
                        );
                        text(4, &format!("{} / {}", current + 1, count), DIM2);
                        btn(
                            hits,
                            right,
                            4,
                            ">",
                            DIM2,
                            2,
                            Act::ServerSel(i, (current + 1) % count),
                        );
                    }
                    if i != 0 && s.accs.is_empty() {
                        btn(
                            hits,
                            mid,
                            5,
                            "Войти через прокси",
                            GREEN,
                            1,
                            Act::FirstLoginViaProxy(i),
                        );
                    } else {
                        btn(
                            hits,
                            mid,
                            5,
                            if s.vpn_on {
                                "Отключить"
                            } else {
                                "Подключить"
                            },
                            if s.vpn_on { AMBER } else { GREEN },
                            1,
                            Act::NetToggle(i),
                        );
                    }
                } else {
                    text(3, "Список прокси пуст", DIM2);
                }
            }
            btn(
                hits,
                mid,
                6,
                "+ Добавить прокси",
                acc,
                1,
                Act::EditStart(i, EditKind::Server),
            );
            strip(7, left, right);
            p.text(
                Pos2::new(left, y(7)),
                Align2::LEFT_TOP,
                "Kill-switch",
                f_lbl.clone(),
                dim2,
            );
            btn(
                hits,
                right,
                7,
                if s.kill { "вкл" } else { "выкл" },
                if s.kill { GREEN } else { DIM2 },
                2,
                Act::KillSwitch(i),
            );
            btn(hits, right, 8, "Назад", DIM2, 2, Act::View(i, View::Main));
        }
    }
}

/// Панель аккаунтов лепестка. Сверху надпись «аккаунты», затем до пяти строк:
/// имя, та же строка — почта и подписка либо состояние, в конце каждой строки
/// письменное «…». Если аккаунтов больше пяти, шестой строкой — большое «…»,
/// нажатие листает страницы. Под списком — действия выбранного и «+ войти».
/// Возвращает прямоугольник панели и зоны нажатий.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn draw_acc_panel(
    p: &egui::Painter,
    xf: &Xf,
    cc: Pos2,
    cw: f32,
    i: usize,
    s: &Site,
    edit: Option<&Edit>,
    del_confirm: Option<(usize, usize)>,
) -> (Rect, Vec<(Rect, Act)>) {
    let cw12 = xf.s(cw);
    let row_h = xf.s(CARD_LH);
    let pw = cw12 * 27.5;
    let rh = row_h * 0.78;
    let f = mon(xf.s(11.0));
    let f_s = mon(xf.s(9.8));
    let n = s.accs.len();
    let pages = n.div_ceil(ACC_PAGE).max(1);
    let page = s.acc_page.min(pages - 1);
    let start = page * ACC_PAGE;
    let editing = edit.filter(|e| e.i == i && e.kind == EditKind::AccRename);
    let confirm = del_confirm.filter(|(ci, _)| *ci == i).map(|(_, k)| k);
    let phase = login::phase();
    let has_sel = s.accs.get(s.acc).is_some() && !phase.busy();
    // «…» сверху и снизу — как ползунок: есть аккаунты до или после страницы.
    // Места под них и под пять строк держим всегда, чтобы панель не прыгала.
    let paged = pages > 1;
    let top_dots = paged && page > 0;
    let bot_dots = paged && start + ACC_PAGE < n;
    let slots = if paged { ACC_PAGE } else { n.max(1) };
    let waiting = matches!(phase, login::Phase::Waiting(w) if w == i);
    let hint = if waiting {
        login::hint()
    } else {
        s.notice
            .as_ref()
            .map(|n| n.text.clone())
            .unwrap_or_default()
    };
    // Высота: те же блоки, что рисуются ниже, в том же порядке.
    let mut total = rh * 0.30 + rh * 0.95;
    total += if n == 0 { rh * 1.5 } else { rh * slots as f32 };
    if paged {
        total += rh * 0.88 * 2.0;
    }
    if editing.is_some() || confirm.is_some() {
        total += rh * 0.30 + rh * 0.95 * 2.0;
    } else if has_sel {
        // Four clear single-column actions keep the narrow petal panel from
        // overlapping hit targets while the list still shows five accounts.
        total += rh * 0.30 + rh * 0.95 * if i == 0 { 3.0 } else { 4.0 };
    }
    total += rh * 0.30 + rh * 0.95;
    if !hint.is_empty() || waiting {
        total += rh * 0.28 + rh * 0.85;
    }
    total += rh * 0.36;
    let pan = Rect::from_center_size(cc, Vec2::new(pw, total));
    p.rect_filled(pan, xf.s(7.0), bg(0.92));
    let xl = pan.left() + cw12 * 1.4;
    let xr = pan.right() - cw12 * 1.4;
    let ink = Color32::from_rgb(0xe6, 0xec, 0xf6);
    let accent = c(data::PETALS[i].color, 1.0);
    let cws = p
        .layout_no_wrap("M".to_owned(), f_s.clone(), DIM)
        .size()
        .x
        .max(1.0);
    let mut phits: Vec<(Rect, Act)> = Vec::new();
    let mut yy = pan.top() + rh * 0.30;
    p.text(
        Pos2::new(pan.center().x, yy),
        Align2::CENTER_TOP,
        format!("{} · Аккаунты", data::PETALS[i].name),
        f.clone(),
        DIM,
    );
    yy += rh * 0.95;
    let big = mon(xf.s(13.5));
    let dots_row = |phits: &mut Vec<(Rect, Act)>, y: f32, d: i32| {
        p.text(
            Pos2::new(pan.center().x, y - rh * 0.22),
            Align2::CENTER_TOP,
            "…",
            big.clone(),
            DIM2,
        );
        phits.push((
            Rect::from_center_size(
                Pos2::new(pan.center().x, y + rh * 0.44),
                Vec2::new(cw12 * 5.0, rh * 0.8),
            ),
            Act::AccPage(i, d),
        ));
    };
    if top_dots {
        dots_row(&mut phits, yy, -1);
    }
    if paged {
        yy += rh * 0.88;
    }
    let rows_y = yy;
    if n == 0 {
        p.text(
            Pos2::new(pan.center().x, rows_y + rh * 0.35),
            Align2::CENTER_TOP,
            if phase.busy() {
                "Вход в аккаунт"
            } else {
                "Вход через браузер"
            },
            f.clone(),
            DIM,
        );
        yy += rh * 1.5;
    } else {
        for k in 0..ACC_PAGE {
            let idx = start + k;
            let Some(a) = s.accs.get(idx) else {
                break;
            };
            let ry = rows_y + k as f32 * rh;
            let rr = Rect::from_min_max(
                Pos2::new(xl - xf.s(2.0), ry - xf.s(0.5)),
                Pos2::new(xr + xf.s(2.0), ry + rh - xf.s(2.0)),
            );
            let sel = idx == s.acc;
            if sel {
                p.rect_filled(rr, xf.s(3.0), bg(0.86));
            }
            let mut right = xr;
            let (side, scol) = if a.checked {
                (
                    a.subscription.clone().unwrap_or_default(),
                    if sel { DIM2 } else { DIM },
                )
            } else {
                (a.status.to_string(), AMBER)
            };
            if !side.is_empty() {
                let g = p.layout_no_wrap(side, f_s.clone(), scol);
                let w = g.size().x;
                p.galley(Pos2::new(right - w, ry + rh * 0.10), g, scol);
                right -= w + cws;
            }
            // Имя — основным шрифтом, почта — мелким, в ту же строку.
            let title = acc_title(a, 18);
            let gw = p.layout_no_wrap(title.clone(), f.clone(), ink).size().x;
            p.text(
                Pos2::new(xl, ry),
                Align2::LEFT_TOP,
                title,
                f.clone(),
                if sel { ink } else { DIM2 },
            );
            let ex = xl + gw + cws * 1.3;
            if let Some(mail) = a.email.as_deref().filter(|e| !e.is_empty()) {
                let room = ((right - ex) / cws).floor() as usize;
                if room >= 6 {
                    p.text(
                        Pos2::new(ex, ry + rh * 0.10),
                        Align2::LEFT_TOP,
                        clip(mail, room),
                        f_s.clone(),
                        DIM,
                    );
                }
            }
            phits.push((rr, Act::AccPick(i, idx)));
        }
        yy += rh * slots as f32;
    }
    if bot_dots {
        // «…» под списком: нажатие листает дальше.
        dots_row(&mut phits, yy, 1);
    }
    if paged {
        yy += rh * 0.88;
    }
    // Кнопка [ слово ]; align: 0 — лево, 1 — центр, 2 — право.
    let pbtn = |phits: &mut Vec<(Rect, Act)>,
                y: f32,
                x: f32,
                label: &str,
                col: Color32,
                align: i8,
                act: Act| {
        let mut job = egui::text::LayoutJob::default();
        for (text, color) in [("[ ", FAINT), (label, col), (" ]", FAINT)] {
            job.append(
                text,
                0.,
                egui::TextFormat {
                    font_id: f.clone(),
                    color,
                    ..Default::default()
                },
            );
        }
        let galley = p.layout_job(job);
        let wt = galley.size().x;
        let x0 = match align {
            0 => x,
            1 => x - wt * 0.5,
            _ => x - wt,
        };
        p.galley(Pos2::new(x0, y), galley, Color32::WHITE);
        phits.push((
            Rect::from_min_size(
                Pos2::new(x0 - xf.s(1.5), y - xf.s(0.5)),
                Vec2::new(wt + xf.s(3.0), rh * 0.8),
            ),
            act,
        ));
    };
    if editing.is_some() || confirm.is_some() {
        yy += rh * 0.30;
        if let Some(e) = editing {
            p.text(
                Pos2::new(xl, yy),
                Align2::LEFT_TOP,
                format!("имя: {}_", e.buf),
                f.clone(),
                ink,
            );
        } else if let Some(k) = confirm {
            let nm: String = s.accs.get(k).map(|a| acc_title(a, 14)).unwrap_or_default();
            p.text(
                Pos2::new(xl, yy),
                Align2::LEFT_TOP,
                clip(
                    &format!("удалить {nm}?"),
                    ((xr - xl) / cws).floor() as usize,
                ),
                f_s.clone(),
                ink,
            );
        }
        yy += rh * 0.95;
        let (l1, c1, act1, l2, act2) = if editing.is_some() {
            ("ок", GREEN, Act::EditOk, "отмена", Act::EditCancel)
        } else {
            ("да", RED, Act::AccDelYes, "нет", Act::AccDelNo)
        };
        pbtn(&mut phits, yy, xl, l1, c1, 0, act1);
        pbtn(&mut phits, yy, xr, l2, DIM2, 2, act2);
        yy += rh * 0.95;
    } else if has_sel {
        yy += rh * 0.30;
        pbtn(
            &mut phits,
            yy,
            pan.center().x,
            "войти заново",
            DIM2,
            1,
            Act::AccRelogin(i),
        );
        yy += rh * 0.95;
        pbtn(
            &mut phits,
            yy,
            pan.center().x,
            "проверить",
            DIM2,
            1,
            Act::AccCheck(i),
        );
        yy += rh * 0.95;
        if i != 0 {
            pbtn(
                &mut phits,
                yy,
                pan.center().x,
                "переименовать",
                DIM2,
                1,
                Act::EditStart(i, EditKind::AccRename),
            );
            yy += rh * 0.95;
        }
        pbtn(
            &mut phits,
            yy,
            pan.center().x,
            "удалить",
            RED,
            1,
            Act::AccAskDelete(i),
        );
        yy += rh * 0.95;
    }
    yy += rh * 0.30;
    if phase.busy() {
        phits.clear();
        if waiting {
            pbtn(
                &mut phits,
                yy,
                pan.center().x,
                "Отменить вход",
                AMBER,
                1,
                Act::LoginCancel,
            );
        } else {
            let msg = if matches!(phase,login::Phase::Saving(k) if k==i) {
                "Проверяем вход…"
            } else {
                "Уже идёт другой вход"
            };
            p.text(
                Pos2::new(pan.center().x, yy),
                Align2::CENTER_TOP,
                msg,
                f.clone(),
                ink,
            );
        }
    } else if editing.is_none() && confirm.is_none() {
        pbtn(
            &mut phits,
            yy,
            pan.center().x,
            "+ Добавить аккаунт",
            accent,
            1,
            Act::AccNew(i),
        );
    }
    yy += rh * 0.95;
    if !hint.is_empty() || waiting {
        yy += rh * 0.28;
        if !hint.is_empty() {
            let room = 30;
            let good = s.notice.as_ref().is_some_and(|n| n.good);
            p.text(
                Pos2::new(xl, yy),
                Align2::LEFT_TOP,
                clip(&hint, room),
                f_s.clone(),
                if waiting {
                    ink
                } else if good {
                    GREEN
                } else {
                    AMBER
                },
            );
        }
    }
    (pan, phits)
}

impl eframe::App for Clover {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_ui(ui);
    }
}
impl Clover {
    fn draw_ui(&mut self, ui: &mut egui::Ui) {
        let Some(hwnd) = self.hwnd else { return };
        // The native surface is prepared once while hidden; on subsequent hides no
        // rendering, polling, or synthetic wake is required.
        if self.shown && unsafe { !IsWindowVisible(hwnd).as_bool() } {
            self.was_visible = false;
            return; // скрыто в трей — кадры не нужны
        }
        let ctx = ui.ctx().clone();
        // после старта и после показа из трея рисуем несколько кадров подряд:
        // первый кадр после показа окно может отдать белым, пока не придёт раскраска
        let t = ctx.input(|i| i.time);
        let ppp = ctx.pixels_per_point();
        // A press is classified against the geometry actually painted below. On
        // subsequent movement, dismiss before painting and hand this SAME gesture
        // to the native window manager; it must not need a second mouse press.
        let (pressed, press_point, down, dragged, focused, wheel) = ctx.input(|i| {
            (
                i.pointer.button_pressed(egui::PointerButton::Primary),
                i.events
                    .iter()
                    .rev()
                    .find_map(|event| match event {
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            ..
                        } => Some(*pos),
                        _ => None,
                    })
                    .or_else(|| i.pointer.press_origin()),
                i.pointer.primary_down(),
                i.pointer
                    .press_origin()
                    .zip(i.pointer.interact_pos())
                    .is_some_and(|(a, b)| a.distance(b) >= 3.),
                i.focused,
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::MouseWheel { .. })),
            )
        });
        let gesture = self.window_drag.advance(
            pressed,
            down,
            dragged,
            focused
                && !wheel
                && self.scale == self.scale_target
                && self.canvas_ack.is_none()
                && self.slider_drag.is_none(),
        );
        if gesture.start {
            if self.cfg_open || self.acc_open.is_some() {
                self.cfg_open = false;
                self.acc_open = None;
                self.edit = None;
                self.del_confirm = None;
            }
            ctx.request_repaint();
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if !self.cfg_open {
            self.zoom_grip = None;
        }
        // Input belongs to the client origin at delivery, before this frame's centered SetWindowPos.
        // Never reinterpret a cached client position as a fresh mouse move on a paint-only frame.
        let pointer_px = if self.cfg_open {
            ctx.input(|i| {
                i.events.iter().rev().find_map(|e| match e {
                    egui::Event::PointerMoved(p) | egui::Event::PointerButton { pos: p, .. } => {
                        Some(*p)
                    }
                    _ => None,
                })
            })
            .and_then(|p| client_origin(hwnd).map(|origin| origin + p.to_vec2() * ppp))
        } else {
            None
        };
        let reopened = SHOW_PING.swap(false, Ordering::Relaxed);
        if !self.was_visible || reopened {
            self.was_visible = true;
            self.warm = 2;
            // Showing a HUD is not activity: present its complete, selected
            // contour immediately. Actual gestures and new replies still animate.
        }
        if self.warm > 0 {
            self.warm -= 1;
            ctx.request_repaint();
        }
        if let Some(state) = clover::api::desktop::take() {
            self.refresh(&state, t);
            self.pending_until = 0.;
        }
        if let Some((report, message)) = login::take_report() {
            match report {
                login::Phase::Added(i) if i < self.sites.len() => {
                    let text = if message.is_empty() {
                        "аккаунт добавлен".to_string()
                    } else {
                        message
                    };
                    self.sites[i].notice = done(text);
                    if clover::api::desktop::submit(Command::Refresh) {
                        self.pending_until = t + 0.5;
                    }
                    ctx.request_repaint();
                }
                login::Phase::Failed(i) if i < self.sites.len() => {
                    let text = if message.is_empty() {
                        "вход не удался".to_string()
                    } else {
                        message
                    };
                    self.sites[i].notice = warn(text);
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
        if t - self.sys_t > 2.0 {
            self.sys_t = t;
            // Windows adapter discovery is independent of request statistics.
            // Never enumerate adapters on the first presented frame.
            if self.shown && self.last_net_probe.is_none_or(|last| t - last >= 15.0) {
                self.last_net_probe = Some(t);
                self.sys_vpn = sys_vpn();
            }
            if clover::api::desktop::submit(Command::Refresh) {
                self.pending_until = t + 0.3;
            }
        }
        ALPHA_F.store(self.alpha.to_bits(), Ordering::Relaxed);
        let zooming = self.scale_target != self.scale;
        let natively_moving = MOVING.with(|v| v.get());
        let busy_any = !natively_moving && self.sites.iter().any(|s| s.busy_until.is_some());
        // «Отклик» живёт только пока идёт вспышка: без неё кадры не нужны.
        let response_live = self.anim != contours::RESPONSE
            || self.sites.iter().any(|s| s.activity.phase(t).is_some());
        let animating = (!natively_moving
            && self.anim != ANIM_NONE
            && response_live
            && self.sites.iter().any(|s| s.on))
        .then(|| anim_period_ms(self.anim))
        .flatten();
        let checking = matches!(update_status(), UpdateStatus::Checking);
        // Typing and pointer movement already wake egui. An open editor or
        // motionless pressed button must not create a permanent 60-fps loop.
        ctx.request_repaint_after(repaint_delay(
            zooming || busy_any,
            animating,
            t < self.pending_until || checking,
        ));
        // Ждём вход в браузере: отчёт фонового потока должен попасть в окно
        // в пределах секунды, даже когда анимации выключены.
        if login::pending() {
            ctx.request_repaint_after(std::time::Duration::from_millis(700));
        }

        // первый кадр: окно влезает в экран и встаёт по центру
        if !self.fitted
            && let Some(m) = ctx.input(|i| i.viewport().monitor_size)
        {
            self.fitted = true;
            let fit = self.fit(&ctx);
            if self.scale > fit {
                self.scale_target = fit;
                self.resize_canvas(&ctx, contours::capacity(fit, SCALE_MAX));
                self.scale = fit;
                self.zoom = contours::ZoomTween::new(fit);
            }
            if self.last.x.is_none() || self.last.y.is_none() {
                let sz = stage_size(&petal_deltas(self.gap)) * self.canvas_scale;
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(
                    (m.x - sz.x) * 0.5,
                    (m.y - sz.y) * 0.5,
                )));
            }
        }

        // Consume this frame's wheel before sampling the tween. The old order rendered
        // an entire previous-scale frame before even starting a wheel transition.
        let scroll = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| {
                    if let egui::Event::MouseWheel { unit, delta, .. } = e {
                        Some(
                            delta.y
                                * match unit {
                                    egui::MouseWheelUnit::Point => 1.,
                                    egui::MouseWheelUnit::Line => 40.,
                                    egui::MouseWheelUnit::Page => ui.max_rect().height(),
                                },
                        )
                    } else {
                        None
                    }
                })
                .sum::<f32>()
        });
        // колесо — цель масштаба; сам масштаб плавно догоняет её (см. анимацию выше)
        if scroll.abs() > 0.01 {
            self.aim_zoom(
                &ctx,
                t,
                contours::wheel_target(self.scale_target, scroll, SCALE_MIN, SCALE_MAX),
            );
        }

        // плавный зум: масштаб догоняет цель экспоненциально, всегда вокруг центра окна
        // A wheel gesture reserves space once; animate the drawing inside it.
        // On contraction the native window shrinks only after the tween settles.
        let desired = self.zoom.sample(t, self.scale, self.scale_target);
        self.scale = desired;
        let capacity = contours::next_capacity(
            self.canvas_scale,
            self.scale_target,
            self.scale == self.scale_target,
            SCALE_MAX,
        );
        // An anchored popover still needs its original surface during a shrinking gesture.
        if capacity != self.canvas_scale
            && (capacity > self.canvas_scale || self.zoom_grip.is_none())
        {
            self.resize_canvas(&ctx, capacity);
        }
        let zooming = self.scale != self.scale_target;

        // ── ввод логина / адреса узла ────────────────────────
        let mut esc_edit = false;
        if let Some(ed) = self.edit.as_mut() {
            esc_edit = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            let commit = ctx.input(|i| i.key_pressed(egui::Key::Enter));
            ctx.input(|i| {
                for e in &i.events {
                    ed.input(e);
                }
            });
            if esc_edit {
                self.edit = None;
            } else if commit && let Some(ed) = self.edit.take() {
                self.finish_edit(ed);
            }
        }

        // ── закрытие: Esc, правая кнопка ─────────────────────
        let right_click = !gesture.consume && ctx.input(|i| i.pointer.secondary_clicked());
        if (ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !esc_edit)
            || (right_click && !self.cfg_open)
        {
            self.persist(&ctx, t + 10.0);
            self.cfg_open = false;
            self.hide();
            return;
        }

        // ── пинг ─────────────────────────────────────────────
        for i in 0..self.sites.len() {
            if let Some(at) = self.sites[i].busy_until
                && t >= at
            {
                let s = &mut self.sites[i];
                s.busy_until = None;
            }
        }

        let pd = petal_deltas(self.gap);
        let (bx, by, _, _) = stage_bbox(&pd);
        let canvas = ui.max_rect().size();
        let base = stage_size(&pd);
        // Native resize acknowledgement may arrive one frame later. Never
        // draw outside the acknowledged canvas, even when changing DPI.
        let visible = self
            .scale
            .min(canvas.x / base.x)
            .min(canvas.y / base.y)
            .max(0.001);
        let pad = (canvas - base * visible) * 0.5;
        let screen_xf = Xf {
            bx: bx - pad.x / visible,
            by: by - pad.y / visible,
            k: visible,
            d: pd,
        };

        let raster = if zooming { self.scale_target } else { visible };
        let scene_pad = (canvas - base * raster) * 0.5;
        let xf = Xf {
            bx: bx - scene_pad.x / raster,
            by: by - scene_pad.y / raster,
            k: raster,
            d: pd,
        };
        let ratio = visible / raster;
        let scene_to_screen = egui::emath::TSTransform::new(canvas * 0.5 * (1. - ratio), ratio);

        let cell = data::STAGE / data::COLS as f32;
        let lh = data::STAGE / data::ROWS as f32;
        let mut p = ui.painter().clone();
        if zooming {
            p.set_clip_rect(scene_to_screen.inverse() * ui.clip_rect());
        }
        let adv10 = p
            .layout_no_wrap("M".to_owned(), mon(10.0), Color32::WHITE)
            .size()
            .x;
        let cont_sz = xf.s(10.0 * cell * 1.16 / adv10.max(0.001));
        let cw = p
            .layout_no_wrap("M".to_owned(), mon(CARD_FONT), Color32::WHITE)
            .size()
            .x;
        let cont_font = mon(cont_sz);
        // Colored motion must not create one font layout per color per glyph per frame.
        // Reuse the same neutral galley for outlines and their glow, then tint at paint.
        let mut glyphs = std::collections::HashMap::<char, std::sync::Arc<egui::Galley>>::new();
        // This scratch grid used to be allocated anew for every legacy-style frame.
        let mut heat = std::mem::take(&mut self.heat);
        let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));

        // ── лепестки: заливка внутри контура + светящиеся символы контура ──
        for (i, meta) in data::PETALS.iter().enumerate() {
            let s = &self.sites[i];
            let f = &self.fills[i];
            let phase = s.activity.phase(t);
            let gain = if self.anim == contours::RESPONSE {
                if phase.is_some() { 1. } else { 0. }
            } else {
                1.0
            };
            let fill_rect = Rect::from_min_max(xf.p(i, f.x0, f.y0), xf.p(i, f.x1, f.y1));
            p.image(f.tex.id(), fill_rect, uv, bg(0.80));
            if self.contour >= contours::THREAD {
                paint_rim(
                    &p,
                    &xf,
                    i,
                    &self.rims[i],
                    self.contour,
                    self.anim,
                    meta.color,
                    s.on,
                    t,
                    phase,
                    gain,
                );
                continue;
            }
            let n = meta.path.len() as f32;
            if s.on && gain > 0. && self.anim != ANIM_NONE {
                heat.fill(0.0);
                match self.anim {
                    0 => {
                        // волна: яркая голова бежит по контуру
                        let head = (t * 22.0 + i as f64 * 17.0).rem_euclid(n as f64) as f32;
                        let w = n * 0.13;
                        for (j, &(col, row)) in meta.path.iter().enumerate() {
                            let d = (j as f32 - head).abs();
                            let d = d.min(n - d);
                            if d < w {
                                let u = 1.0 - d / w;
                                heat[row as usize * data::COLS + col as usize] =
                                    u * u * (3.0 - 2.0 * u);
                            }
                        }
                    }
                    1 => {
                        // пульс: широкое мягкое пятно медленно обходит контур и ритмично дышит
                        let head = (t * 6.0 + i as f64 * 31.0).rem_euclid(n as f64) as f32;
                        let w = n * 0.24;
                        let beat = 0.62 + 0.38 * (t * 2.3 + i as f64 * 0.9).sin() as f32;
                        for (j, &(col, row)) in meta.path.iter().enumerate() {
                            let d = (j as f32 - head).abs();
                            let d = d.min(n - d);
                            if d < w {
                                let u = 1.0 - d / w;
                                heat[row as usize * data::COLS + col as usize] =
                                    u * u * (3.0 - 2.0 * u) * beat;
                            }
                        }
                    }
                    2 => {
                        // искры: только мерцание отдельных символов (tw ниже)
                    }
                    3 => {
                        // дождь: полоса яркости идёт сверху вниз
                        for &(col, row) in meta.path.iter() {
                            let ph = (t * 0.85 + i as f64 * 0.19 - row as f64 * 0.045)
                                .rem_euclid(1.0) as f32;
                            let d = ph.min(1.0 - ph);
                            let u = 1.0 - (d / 0.16).min(1.0);
                            heat[row as usize * data::COLS + col as usize] =
                                u * u * (3.0 - 2.0 * u);
                        }
                    }
                    contours::RESPONSE => {
                        let phase = s.activity.phase(t);
                        for (j, &(x, y)) in meta.path.iter().enumerate() {
                            heat[y as usize * data::COLS + x as usize] =
                                contours::response_light(phase, j as f32 / n);
                        }
                    }
                    _ => {}
                }
            }
            for (r, line) in meta.rows.split('\n').enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                for (k, ch) in line.chars().enumerate() {
                    if ch == ' ' {
                        continue;
                    }
                    // Мерцание «искр» трогает каждый символ, поэтому это
                    // единственный режим, которому нужна перерисовка всего полотна.
                    let tw = if s.on && gain > 0. && self.anim == 2 {
                        ((t as f32 * 2.1 + k as f32 * 3.7 + r as f32 * 5.3 + i as f32 * 11.0)
                            .sin()
                            .max(0.0))
                        .powf(7.0)
                            * 0.6
                    } else {
                        0.0
                    };
                    let h = if s.on && gain > 0. && self.anim != ANIM_NONE {
                        gain * (heat[r * data::COLS + k] + tw * (1.0 - heat[r * data::COLS + k]))
                            .min(1.0)
                    } else {
                        0.
                    };
                    // Свет квантуется по ступеням: символы, не изменившие
                    // оттенок, дают те же вершины и в дельта-кадр не попадают.
                    let h = (h * 20.0).round() / 20.0;
                    // выключенный лист рисуется серым, без анимации
                    let (base, a, bright) = if s.on {
                        (meta.color, 0.68 + 0.22 * h, 0.92 + 0.30 * h)
                    } else {
                        ([112u8, 118, 128], 0.55, 0.80)
                    };
                    let mut rgb = [0u8; 3];
                    for q in 0..3 {
                        rgb[q] = (base[q] as f32 * bright).min(255.0) as u8;
                    }
                    let rgb = contours::lit_rgb(rgb, h);
                    let gch = self.contour_glyph(i, r, k, ch);
                    let glyph = glyphs.entry(gch).or_insert_with(|| {
                        p.layout_no_wrap(gch.to_string(), cont_font.clone(), Color32::PLACEHOLDER)
                    });
                    let pos = xf.p(i, k as f32 * cell, r as f32 * lh);
                    p.galley(pos, glyph.clone(), c(rgb, a));
                }
            }
        }

        self.heat = heat;
        let mut hits: Vec<(Rect, Act)> = Vec::new();
        let net = NetView {
            servers: &self.servers,
            sys_name: self.sys_vpn.as_deref(),
        };
        for (i, meta) in data::PETALS.iter().enumerate() {
            draw_card(
                &p,
                &xf,
                i,
                meta,
                &self.sites[i],
                cw,
                &net,
                self.edit.as_ref(),
                &mut hits,
            );
        }

        // ── центр клевера: ядро с двумя кнопками ────────────
        let cc = xf.center();
        let status = update_status();
        let ref_col = if status.has_new_version() {
            GREEN
        } else if matches!(status, UpdateStatus::Failed | UpdateStatus::RateLimited) {
            AMBER
        } else if matches!(status, UpdateStatus::Unavailable) {
            DIM
        } else {
            DIM2
        };
        let tip = match status {
            UpdateStatus::Idle => concat!(
                "Clover ",
                env!("CARGO_PKG_VERSION"),
                " · Проверить обновления"
            ),
            UpdateStatus::Unavailable => "Обновление недоступно в этом режиме запуска",
            UpdateStatus::Checking => "Проверяем, есть ли новая версия",
            UpdateStatus::Current => "Установлена актуальная версия",
            UpdateStatus::Available => "Доступно обновление. Скачиваем и проверяем файл",
            UpdateStatus::Installed => {
                "Обновление готово. Новая версия запустится при следующем открытии Clover"
            }
            UpdateStatus::RateLimited => {
                "Сервер обновлений попросил подождать. Повтор станет доступен после паузы"
            }
            UpdateStatus::Failed => "Не удалось обновить Clover. Нажмите, чтобы повторить",
        };
        // Ядро компактное: диск — чуть больше пары значков, без полей и обводки.
        let hub_r = xf.s(20.0);
        let back = Rect::from_center_size(cc, Vec2::splat(hub_r * 2.0));
        // Верхняя половина ядра открывает настройки, нижняя — обновление.
        let cfg_rect = Rect::from_min_max(back.min, Pos2::new(back.max.x, cc.y));
        let update_rect = Rect::from_min_max(Pos2::new(back.min.x, cc.y), back.max);
        let hub = Hub {
            cc,
            r: hub_r,
            k: xf.k,
            cfg_on: self.cfg_open,
            cfg_hot: ui.rect_contains_pointer(scene_to_screen * cfg_rect),
            upd_hot: ui.rect_contains_pointer(scene_to_screen * update_rect),
            ref_col,
            checking: matches!(status, UpdateStatus::Checking),
        };
        hub.paint(&p);
        hits.push((cfg_rect, Act::Cfg));
        ui.interact(
            scene_to_screen * cfg_rect,
            ui.scope_id().with("clover-settings"),
            egui::Sense::hover(),
        )
        .on_hover_text("Настройки Clover");
        ui.interact(
            scene_to_screen * update_rect,
            ui.scope_id().with("clover-release"),
            egui::Sense::hover(),
        )
        .on_hover_text(tip);
        hits.push((update_rect, Act::Refresh));

        // ── настройки ────────────────────────────────────────
        let mut solid = vec![back];
        self.slider_rects.clear();
        let mut settings_panel = None;
        // The modal masks the underlying click targets, but a drag must still
        // originate on a non-control part of the window, not a covered button.
        let base_control_hit = pressed
            && (self.cfg_open || self.acc_open.is_some())
            && press_point.is_some_and(|point| {
                hits.iter()
                    .any(|(rect, _)| (scene_to_screen * *rect).contains(point))
            });
        let display_origin = if self.zoom_grip.is_some() || (self.cfg_open && pointer_px.is_some())
        {
            client_origin(hwnd)
        } else {
            None
        };
        let natural_pose = display_origin.map(|origin| {
            let center = origin + screen_xf.center().to_vec2() * ppp;
            zoom_grip::Pose {
                center_px: [center.x, center.y],
                unit_px: visible * ppp,
            }
        });
        // Keep only the settings on a separate vector layer while the size slider is held.
        // The four petals still animate/resize live; never stretch a captured window image.
        let pinned = self.zoom_grip.zip(natural_pose).and_then(|(g, natural)| {
            let pose = g.pose(t, natural)?;
            let origin = display_origin?;
            let center = (Pos2::new(pose.center_px[0], pose.center_px[1]) - origin) / ppp;
            let ratio = pose.unit_px / g.start.unit_px;
            Some((
                g.start.unit_px / ppp,
                egui::emath::TSTransform::new(center - cc.to_vec2() * ratio, ratio),
                pose,
            ))
        });
        if self.zoom_grip.is_some() && pinned.is_none() {
            self.zoom_grip = None;
            ctx.request_repaint(); // allow the canvas to contract after the popover has returned
        } else if self.zoom_grip.is_some_and(|g| g.settling()) {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        if self.cfg_open {
            let p = if let Some((_, map, _)) = pinned {
                let mut overlay = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    ui.scope_id().with("zoom-grip"),
                ));
                overlay.set_clip_rect(map.inverse() * ui.clip_rect());
                overlay
            } else {
                p.clone()
            };
            let xf = Xf {
                k: pinned.map_or(xf.k, |a| a.0),
                ..xf
            };
            let cw12 = xf.s(cw);
            let row_h = xf.s(CARD_LH);
            let pw = cw12 * 34.0;
            let rh = row_h * 0.95;
            let ph = rh * 11.25;
            let pan = Rect::from_min_size(
                Pos2::new(cc.x - pw / 2.0, cc.y + hub_r + row_h * 0.45),
                Vec2::new(pw, ph),
            );
            solid.push(pan);
            settings_panel = Some(pan);
            p.rect_filled(pan, xf.s(7.0), bg(0.92));
            let f = mon(xf.s(11.0));
            let f_s = mon(xf.s(9.5));
            let xl = pan.left() + cw12 * 1.4;
            let xr = pan.right() - cw12 * 1.4;
            let mut phits: Vec<(Rect, Act)> = Vec::new();
            p.text(
                Pos2::new(pan.center().x, pan.top() + rh * 0.25),
                Align2::CENTER_TOP,
                "settings",
                f.clone(),
                DIM,
            );
            let anim_s = ANIM_NAMES[(self.anim as usize).min(ANIM_NAMES.len() - 1)];
            let tc = ctx.input(|i| i.time);
            if self.copied.map(|c| tc > c.1).unwrap_or(false) {
                self.copied = None;
            }
            let cp = self.copied.map(|c| c.0);
            let editing_cfg = self
                .edit
                .as_ref()
                .filter(|e| matches!(e.kind, EditKind::Api | EditKind::ApiKey));
            let rows: [(&str, String, Color32, Act); 8] = [
                (
                    "always on top",
                    if self.topmost {
                        "[ on ]".into()
                    } else {
                        "[ off ]".into()
                    },
                    if self.topmost { GREEN } else { DIM },
                    Act::TopMost,
                ),
                (
                    "размер окна",
                    format!("{:.2}×", self.scale),
                    DIM2,
                    Act::ResetZoom,
                ),
                (
                    "фон · прозрачность",
                    format!("{}%", (self.alpha * 100.0).round() as i32),
                    DIM2,
                    Act::Alpha,
                ),
                ("расстояние", format!("{:.2}", self.gap), DIM2, Act::Gap),
                ("анимация", anim_s.to_string(), DIM2, Act::Anim),
                (
                    "контур",
                    CONTOUR_NAMES[(self.contour as usize).min(CONTOUR_NAMES.len() - 1)].to_string(),
                    DIM2,
                    Act::Contour,
                ),
                (
                    "api · адрес",
                    if cp == Some(0) {
                        "скопировано".into()
                    } else if self.api.chars().count() > 20 {
                        format!("{}…", self.api.chars().take(19).collect::<String>())
                    } else {
                        self.api.clone()
                    },
                    if cp == Some(0) { GREEN } else { DIM2 },
                    Act::CopyApi,
                ),
                (
                    "api · ключ",
                    if cp == Some(1) {
                        "скопировано".into()
                    } else if self.api_key.is_empty() {
                        "—".into()
                    } else {
                        "••••••••".into()
                    },
                    if cp == Some(1) { GREEN } else { DIM2 },
                    Act::CopyKey,
                ),
            ];
            for (k, (label, val, col, act)) in rows.iter().enumerate() {
                let y = pan.top() + rh * (0.95 + k as f32 * 0.95);
                let rr = Rect::from_min_size(Pos2::new(xl, y), Vec2::new(xr - xl, rh * 0.95));
                let edit_here = editing_cfg.and_then(|ed| match ed.kind {
                    EditKind::Api if k == 6 => Some(("адрес", ed)),
                    EditKind::ApiKey if k == 7 => Some(("ключ", ed)),
                    _ => None,
                });
                if let Some((lbl, ed)) = edit_here {
                    let txt = format!(
                        "{}: {}_",
                        lbl,
                        if ed.kind == EditKind::ApiKey {
                            "••••••••"
                        } else {
                            &ed.buf
                        }
                    );
                    p.text(
                        Pos2::new(xl, y),
                        Align2::LEFT_TOP,
                        txt,
                        f.clone(),
                        Color32::from_rgb(0xe6, 0xec, 0xf6),
                    );
                    continue;
                }
                p.text(Pos2::new(xl, y), Align2::LEFT_TOP, *label, f.clone(), DIM2);
                p.text(Pos2::new(xr, y), Align2::RIGHT_TOP, val, f.clone(), *col);
                if let Some(kind) = match *act {
                    Act::ResetZoom => Some(0u8),
                    Act::Alpha => Some(1),
                    Act::Gap => Some(2),
                    _ => None,
                } {
                    let (lo, hi, cur) = match kind {
                        0 => (SCALE_MIN, SCALE_MAX, self.scale_target),
                        1 => (ALPHA_MIN, ALPHA_MAX, self.alpha),
                        _ => (GAP_MIN, GAP_MAX, self.gap),
                    };
                    let t01 = ((cur - lo) / (hi - lo)).clamp(0.0, 1.0);
                    let by = rr.bottom() - rh * 0.10;
                    let track =
                        Rect::from_min_size(Pos2::new(xl, by), Vec2::new(xr - xl, xf.s(1.0)));
                    p.rect_filled(
                        track,
                        0.0,
                        Color32::from_rgba_unmultiplied(130, 140, 156, 36),
                    );
                    let full = Rect::from_min_size(
                        Pos2::new(xl, by),
                        Vec2::new((xr - xl) * t01, xf.s(1.0)),
                    );
                    p.rect_filled(
                        full,
                        0.0,
                        Color32::from_rgba_unmultiplied(150, 163, 184, 110),
                    );
                    p.circle_filled(
                        Pos2::new(xl + (xr - xl) * t01, by + xf.s(0.5)),
                        xf.s(2.1),
                        DIM2,
                    );
                    self.slider_rects.push((rr, kind));
                }
                phits.push((rr, *act));
            }
            p.text(
                Pos2::new(xl, pan.top() + rh * (0.95 + 8.1 * 0.95)),
                Align2::LEFT_TOP,
                "enter — сохранить · esc — отмена",
                f_s.clone(),
                FAINT,
            );
            let cr = Rect::from_min_size(
                Pos2::new(xl, pan.bottom() - rh * 1.1),
                Vec2::new(xr - xl, rh * 0.95),
            );
            p.text(
                Pos2::new(pan.center().x, cr.top()),
                Align2::CENTER_TOP,
                "[ закрыть ]",
                f.clone(),
                DIM2,
            );
            phits.push((cr, Act::Cfg));
            hits = phits; // Settings owns input; underlying buttons never receive its click.
            if let Some((_, map, _)) = pinned {
                ctx.transform_layer_shapes_after_rounding(p.layer_id(), map);
            }
        }

        // ── панель аккаунтов ─────────────────────────────────
        if let Some(i) = self.acc_open
            && i < self.sites.len()
        {
            let xf = Xf {
                k: pinned.map_or(xf.k, |a| a.0),
                ..xf
            };
            let (pan, phits) = draw_acc_panel(
                &p,
                &xf,
                petal_panel_center(&xf, i),
                cw,
                i,
                &self.sites[i],
                self.edit.as_ref(),
                self.del_confirm,
            );
            solid.push(pan);
            settings_panel = Some(pan);
            hits = phits;
            if let Some((_, map, _)) = pinned {
                ctx.transform_layer_shapes_after_rounding(p.layer_id(), map);
            }
        }

        // рабочая зона окна — только залитые лепестки и кнопки, остальное пропускает клики
        // A single scene transform AFTER rasterization preserves the complete text,
        // edge and button layout; glyphs do not get reshaped at every fractional size.
        // Input and the OS hit mask use that same final geometry.
        if zooming {
            ctx.transform_layer_shapes_after_rounding(p.layer_id(), scene_to_screen);
            solid[0] = scene_to_screen * solid[0]; // central backplate, not the popover
            ctx.request_repaint(); // follow native vsync for this transition only
        }
        if pinned.is_some() || zooming {
            let control_map = pinned.map_or(scene_to_screen, |a| a.1);
            for (r, _) in &mut hits {
                *r = control_map * *r;
            }
            for (r, _) in &mut self.slider_rects {
                *r = control_map * *r;
            }
            for r in &mut solid[1..] {
                *r = control_map * *r;
            }
            settings_panel = settings_panel.map(|r| control_map * r);
        }
        let physical = [
            (canvas.x * ppp).round() as i32,
            (canvas.y * ppp).round() as i32,
        ];
        if self.canvas_ack.is_some_and(|wanted| {
            wanted
                .iter()
                .zip(physical)
                .all(|(a, b)| (*a - b).abs() <= 1)
        }) {
            self.canvas_ack = None;
        }
        let rkey = RegionKey {
            width2: (visible * base.x * ppp * 2.).round() as u32,
            gap: self.gap.to_bits(),
            pad2: [
                (pad.x * ppp * 2.).round() as u32,
                (pad.y * ppp * 2.).round() as u32,
            ],
            ppp: ppp.to_bits(),
            panel: settings_panel.map(|r| {
                [
                    (r.left() * ppp).floor() as i32,
                    (r.top() * ppp).floor() as i32,
                    (r.right() * ppp).ceil() as i32,
                    (r.bottom() * ppp).ceil() as i32,
                ]
            }),
        };
        if self.canvas_ack.is_none() && self.filled_region != Some(rkey) {
            self.filled_region = Some(rkey);
            self.apply_region(&ctx, &screen_xf, &solid, !zooming);
            if !zooming {
                self.warm = self.warm.max(1); // регион изменился — дорисовать, чтобы не осталось белых кусков
                ctx.request_repaint();
            }
        }

        // ── ввод ─────────────────────────────────────────────
        let clicked = !gesture.consume && ctx.input(|i| i.pointer.primary_clicked());
        let pos = ctx.input(|i| i.pointer.interact_pos());

        // слайдеры настроек: тянем по строке (обычный клик по строке по-прежнему работает)
        let hit_slider = press_point.and_then(|p| {
            self.slider_rects
                .iter()
                .find(|(r, _)| r.contains(p))
                .map(|(_, k)| *k)
        });
        if pressed && let Some(kind) = hit_slider {
            self.slider_drag = Some(kind);
            self.slider_used = false;
            if kind == 0
                && let (Some(pose), Some(origin), Some((r, _))) = (
                    pinned.map(|a| a.2).or(natural_pose),
                    display_origin,
                    self.slider_rects.iter().find(|(_, k)| *k == 0),
                )
            {
                self.zoom_grip = Some(zoom_grip::ZoomGrip::new(
                    pose,
                    origin.x + r.left() * ppp,
                    r.width() * ppp,
                ));
            }
        }
        let size_release = self.slider_used
            && self.slider_drag == Some(0)
            && ctx.input(|i| i.pointer.button_released(egui::PointerButton::Primary));
        if (down || size_release)
            && (self.slider_used || dragged)
            && let Some(kind) = self.slider_drag
        {
            let rect = self
                .slider_rects
                .iter()
                .find(|(_, k)| *k == kind)
                .map(|(r, _)| *r);
            if let (Some(r), Some(pos)) = (rect, pos) {
                let t01 = ((pos.x - r.left()) / r.width().max(1.0)).clamp(0.0, 1.0);
                self.slider_used = true;
                match kind {
                    0 => {
                        let fraction = match self.zoom_grip {
                            Some(grip) => pointer_px.map(|p| grip.fraction(p.x)),
                            // Unusual OS coordinate lookup failure: retain the ordinary client ruler
                            // for a genuine event rather than disabling the user's slider.
                            None => ctx
                                .input(|i| {
                                    i.events.iter().any(|e| {
                                        matches!(
                                            e,
                                            egui::Event::PointerMoved(_)
                                                | egui::Event::PointerButton { .. }
                                        )
                                    })
                                })
                                .then_some(t01),
                        };
                        if let Some(value) = fraction {
                            self.aim_zoom(&ctx, t, SCALE_MIN + value * (SCALE_MAX - SCALE_MIN));
                        }
                    }
                    1 => self.alpha = ALPHA_MIN + t01 * (ALPHA_MAX - ALPHA_MIN),
                    _ => {
                        let g = GAP_MIN + t01 * (GAP_MAX - GAP_MIN);
                        if (g - self.gap).abs() > 0.003 {
                            self.gap = g;
                            self.filled_region = None;
                            let sc = self.canvas_scale;
                            self.resize_canvas(&ctx, sc);
                        }
                    }
                }
            }
        }

        // перетаскивание окна вручную
        // Arm only a genuine draggable press. Settings interactions, sliders,
        // wheel/zoom and underlying controls remain ordinary UI gestures.
        if pressed {
            let inside_panel = settings_panel
                .zip(press_point)
                .is_some_and(|(panel, point)| panel.contains(point));
            self.window_drag.arm(
                down && !wheel
                    && window_drag::draggable_press(
                        press_point.is_some(),
                        inside_panel,
                        base_control_hit
                            || press_point
                                .is_some_and(|point| hits.iter().any(|(r, _)| r.contains(point))),
                        self.slider_drag.is_some(),
                        zooming || self.canvas_ack.is_some(),
                    ),
                inside_panel,
            );
            // Press and threshold can be coalesced in one input batch. Paint
            // the next frame immediately, even if the pointer now rests.
            if down && dragged && self.window_drag.is_armed() {
                ctx.request_repaint();
            }
        }

        let dismiss_settings = dismiss_on_release(
            settings_panel,
            pos,
            clicked,
            self.slider_used,
            self.window_drag.press_inside_panel(),
        );
        if dismiss_settings {
            self.cfg_open = false;
            self.acc_open = None;
            self.edit = None;
            self.del_confirm = None;
            ctx.request_repaint();
        }
        if let Some(pos) = pos {
            let over = hits.iter().any(|(r, _)| r.contains(pos));
            ctx.set_cursor_icon(if over {
                egui::CursorIcon::PointingHand
            } else if settings_panel.is_some_and(|panel| panel.contains(pos)) {
                egui::CursorIcon::Default
            } else {
                egui::CursorIcon::Grab
            });
            if (clicked || right_click)
                && !dismiss_settings
                && !self.slider_used
                && let Some((_, act)) = hits.iter().find(|(r, _)| r.contains(pos))
                && let Some(step) = settings_step(
                    *act,
                    clicked,
                    right_click,
                    settings_panel.is_some_and(|p| p.contains(pos)),
                )
            {
                if !matches!(*act, Act::EditOk | Act::EditCancel | Act::EditStart(..)) {
                    self.edit = None;
                }
                if !matches!(*act, Act::AccAskDelete(_) | Act::AccDelYes | Act::AccDelNo) {
                    self.del_confirm = None;
                }
                match *act {
                    Act::Toggle(i) => self.send(
                        i,
                        Command::Enabled(provider_name(i).into(), !self.sites[i].on),
                    ),
                    Act::Ping(i) | Act::Share(i) => self.send(i, Command::Refresh),
                    Act::View(i, v) => {
                        self.sites[i].view = v;
                        self.sites[i].notice = None;
                    }
                    Act::AccPanel(i) => {
                        if i < self.sites.len() {
                            self.acc_open = Some(i);
                            self.cfg_open = false;
                            self.edit = None;
                            self.del_confirm = None;
                            let site = &mut self.sites[i];
                            site.acc_page = site.acc / ACC_PAGE;
                            self.sites[i].notice = None;
                        }
                    }
                    Act::AccPick(i, k) => {
                        if i < self.sites.len() && k < self.sites[i].accs.len() {
                            self.sites[i].acc = k;
                            self.sites[i].notice = None;
                        }
                    }
                    Act::AccPage(i, dir) => {
                        if i < self.sites.len() {
                            let n = self.sites[i].accs.len();
                            let pages = n.div_ceil(ACC_PAGE).max(1);
                            let page = (self.sites[i].acc_page as i32 + dir)
                                .rem_euclid(pages as i32)
                                as usize;
                            self.sites[i].acc_page = page;
                            self.sites[i].acc = (page * ACC_PAGE).min(n.saturating_sub(1));
                        }
                    }
                    Act::AccNew(i) => {
                        if i < self.sites.len() && !login::phase().busy() {
                            self.acc_open = Some(i);
                            self.cfg_open = false;
                            if matches!(
                                self.sites[i].route.as_deref(),
                                Some("mixed" | "configured")
                            ) && i != 0
                            {
                                self.sites[i].notice = warn("Проверьте прокси аккаунтов");
                            } else if self.sites[i].kill && self.sites[i].route.is_none() {
                                self.acc_open = None;
                                self.sites[i].view = View::Net;
                                self.sites[i].notice = warn("Выбери прокси");
                            } else {
                                login::begin(i, login_url(i), provider_name(i), None);
                                self.sites[i].notice = None;
                            }
                        }
                    }
                    Act::AccRelogin(i) => {
                        if i < self.sites.len()
                            && !login::phase().busy()
                            && let Some(a) = self.sites[i].accs.get(self.sites[i].acc)
                        {
                            let (label, replace) = if i == 0 {
                                (None, Some(a.name.clone()))
                            } else {
                                (Some(a.name.clone()), None)
                            };
                            login::relogin(i, login_url(i), provider_name(i), label, replace);
                            self.sites[i].notice = None;
                        }
                    }
                    Act::AccCheck(i) => {
                        if i < self.sites.len() {
                            self.send(i, Command::Check(provider_name(i).into()));
                        }
                    }
                    Act::AccAskDelete(i) => {
                        if i < self.sites.len() && !self.sites[i].accs.is_empty() {
                            self.del_confirm = Some((i, self.sites[i].acc));
                        }
                    }
                    Act::AccDelYes => {
                        if let Some((i, k)) = self.del_confirm.take()
                            && let Some(a) = self.sites[i].accs.get(k)
                        {
                            self.send(i, Command::Delete(provider_name(i).into(), a.name.clone()));
                        }
                    }
                    Act::AccDelNo => self.del_confirm = None,
                    Act::LoginCancel => {
                        login::cancel();
                        ctx.request_repaint();
                    }
                    Act::ServerSel(i, k) => {
                        if i < self.sites.len() && k < self.servers.len() {
                            if self.sites[i].vpn_on {
                                self.sites[i].notice = warn("выключи сервер");
                            } else {
                                self.sites[i].vpn_srv = k;
                                self.sites[i].net_sys = false;
                                self.sites[i].notice = None;
                            }
                        }
                    }

                    Act::FirstLoginViaProxy(i) => {
                        if let Some(site) = self.sites.get_mut(i)
                            && i != 0
                            && site.accs.is_empty()
                            && site.route.is_none()
                            && !login::phase().busy()
                            && let Some(proxy) = self.servers.get(site.vpn_srv)
                        {
                            self.acc_open = Some(i);
                            self.cfg_open = false;
                            site.notice = None;
                            login::begin(i, login_url(i), provider_name(i), Some(proxy.clone()));
                        }
                    }
                    Act::NetToggle(i) => {
                        if i < self.sites.len() {
                            let site = &self.sites[i];
                            if site.vpn_on {
                                self.send(i, Command::Proxy(provider_name(i).into(), None));
                            } else if let Some(s) = self.servers.get(site.vpn_srv) {
                                self.send(
                                    i,
                                    Command::Proxy(provider_name(i).into(), Some(s.clone())),
                                );
                            } else {
                                self.sites[i].notice = warn("добавь сервер");
                            }
                        }
                    }
                    Act::KillSwitch(i) => {
                        if i < self.sites.len() {
                            self.send(
                                i,
                                Command::Kill(provider_name(i).into(), !self.sites[i].kill),
                            );
                        }
                    }
                    Act::Alpha => {
                        self.alpha = (self.alpha + 0.05 * step as f32).clamp(ALPHA_MIN, ALPHA_MAX);
                    }
                    Act::Gap => {
                        self.gap = (self.gap + 0.025 * step as f32).clamp(GAP_MIN, GAP_MAX);
                        self.filled_region = None;
                        self.resize_canvas(&ctx, self.canvas_scale);
                    }
                    Act::Anim => self.anim = cycle_id(self.anim, step, ANIM_NAMES.len()),
                    Act::Contour => {
                        self.contour = cycle_id(self.contour, step, CONTOUR_NAMES.len());
                        self.filled_region = None;
                        self.fills = data::PETALS
                            .iter()
                            .enumerate()
                            .map(|(i, p)| {
                                make_fill(
                                    &ctx,
                                    p,
                                    &contours::backdrop(
                                        &self.rims[i],
                                        &self.limits[i],
                                        self.contour,
                                    ),
                                    contours::hit_envelope(
                                        &self.rims[i],
                                        &self.limits[i],
                                        self.contour,
                                    ),
                                )
                            })
                            .collect();
                        ctx.request_repaint();
                    }
                    Act::EditStart(i, kind) => {
                        let buf = if kind == EditKind::AccRename {
                            self.sites[i]
                                .accs
                                .get(self.sites[i].acc)
                                .map(|a| {
                                    if a.name == "unnamed" {
                                        String::new()
                                    } else {
                                        a.name.clone()
                                    }
                                })
                                .unwrap_or_default()
                        } else if kind == EditKind::Api {
                            self.api.clone()
                        } else if kind == EditKind::ApiKey {
                            self.api_key.clone()
                        } else {
                            String::new()
                        };
                        self.edit = Some(Edit { i, kind, buf });
                    }
                    Act::EditOk => {
                        if let Some(ed) = self.edit.take() {
                            self.finish_edit(ed);
                        }
                    }
                    Act::EditCancel => self.edit = None,
                    Act::CopyApi => {
                        ctx.copy_text(self.api.clone());
                        self.copied = Some((0, t + 1.4));
                        ctx.request_repaint_after(std::time::Duration::from_millis(1500));
                    }
                    Act::CopyKey => {
                        if !self.api_key.is_empty() {
                            ctx.copy_text(self.api_key.clone());
                            self.copied = Some((1, t + 1.4));
                            ctx.request_repaint_after(std::time::Duration::from_millis(1500));
                        }
                    }
                    Act::Cfg => self.cfg_open = !self.cfg_open,
                    Act::Refresh => {
                        request_update();
                        if let Some((port, pw)) = read_clover_toml() {
                            self.api = format!("http://127.0.0.1:{port}/v1");
                            self.api_key = pw;
                        }
                        self.sys_t = -10.0;
                        ctx.request_repaint();
                    }
                    Act::TopMost => {
                        self.topmost = !self.topmost;
                        unsafe {
                            let _ = SetWindowPos(
                                hwnd,
                                Some(if self.topmost {
                                    HWND_TOPMOST
                                } else {
                                    HWND_NOTOPMOST
                                }),
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                    }
                    Act::ResetZoom => {
                        self.aim_zoom(
                            &ctx,
                            t,
                            contours::wheel_target(
                                self.scale_target,
                                40. * step as f32,
                                SCALE_MIN,
                                SCALE_MAX,
                            ),
                        );
                    }
                }
            }
            if clicked
                && settings_panel.is_none()
                && !self.slider_used
                && !hits.iter().any(|(r, _)| r.contains(pos))
            {
                // клик по свободному полю лепестка — этот лепесток возвращается на главный экран;
                // клик по пустому центру — закрыть настройки и вернуть все лепестки на главный экран
                let mut inside_petal = false;
                for (i, outline) in self.fills.iter().map(|f| &f.hit).enumerate() {
                    let poly: Vec<Pos2> =
                        outline.iter().map(|&[x, y]| screen_xf.p(i, x, y)).collect();
                    if point_in_poly(pos, &poly) {
                        self.sites[i].view = View::Main;
                        inside_petal = true;
                        break;
                    }
                }
                if !inside_petal {
                    self.cfg_open = false;
                    self.acc_open = None;
                    for st in self.sites.iter_mut() {
                        st.view = View::Main;
                    }
                }
            }
        }
        if !down {
            if self.slider_drag == Some(0) {
                if self.slider_used {
                    if let Some(g) = self.zoom_grip.as_mut() {
                        g.release(t);
                    }
                } else {
                    self.zoom_grip = None;
                } // a click still steps; it never becomes a drag
                ctx.request_repaint();
            }
            self.slider_drag = None;
            self.slider_used = false;
        }
        CAPTION.with(|z| {
            let mut z = z.borrow_mut();
            z.enabled = !self.cfg_open
                && self.acc_open.is_none()
                && self.edit.is_none()
                && self.del_confirm.is_none()
                && self.sites.iter().all(|s| s.view == View::Main);
            z.ppp = ctx.pixels_per_point();
            z.controls.clear();
            if z.enabled {
                z.controls.extend(hits.iter().map(|(r, _)| *r));
            }
        });
        self.hits = hits;
        if self.scale != self.scale_target {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        } else {
            self.persist(&ctx, t);
        }

        // окно создаётся скрытым и показывается после первого кадра с уже готовой формой
        if !self.shown {
            self.shown = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        if self.warm > 0 {
            sync_tray_window(hwnd);
        }
    }
}

/// Одно приложение: само поднимает движок и само заводит конфиг при первом запуске.
fn ensure_engine() {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let _ = std::env::set_current_dir(dir);
    }
    let cfg = std::path::PathBuf::from("clover.toml");
    if !cfg.exists() {
        let key = random_hex(24);
        let adm = random_hex(20);
        let body = format!(
            "# clover: локальный конфиг, создан автоматически при первом запуске.\n\
             # порт и ключ свои на каждой машине; аккаунты переносятся этим же файлом.\n\
             port = 8484\npassword = \"{key}\"\nadmin_password = \"{adm}\"\n"
        );
        let _ = std::fs::write(&cfg, body);
    }
    // Ключ — свой у каждой машины и каждого пользователя Windows, а не у файла:
    // clover.toml, перенесённый на другой компьютер, ключ с собой не приносит.
    // Ключ живёт в %APPDATA%\clover\api.key (admin.key), заводится здесь при
    // первом запуске и вписывается в конфиг, если файл пришёл с чужой машины.
    let key = local_secret("api.key", 24);
    let adm = local_secret("admin.key", 20);
    sync_config_secrets(&cfg, &key, &adm);
    let port = read_clover_toml().map(|(p, _)| p).unwrap_or(8484);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(300)).is_ok() {
        return;
    }
    std::thread::spawn(|| {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(8)
            .enable_all()
            .build()
        else {
            return;
        };
        let _ = rt.block_on(async { clover::serve().await });
    });
}

/// Ключ, выданный этой машине и этому пользователю Windows: лежит в
/// %APPDATA%\clover\<name>, при первом запуске — случайный.
fn local_secret(name: &str, len: usize) -> String {
    let dir = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("clover");
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join(name);
    if let Ok(s) = std::fs::read_to_string(&f) {
        let s = s.trim().to_string();
        if s.len() >= len {
            return s;
        }
    }
    let s = random_hex(len);
    let _ = std::fs::write(&f, &s);
    s
}

/// Вписывает key/admin_password машины в clover.toml (только ключи верхнего
/// уровня — то, что внутри [[...]] таблиц, не трогаем).
fn sync_config_secrets(path: &std::path::Path, key: &str, adm: &str) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let out = sync_config_secrets_text(&text, key, adm);
    if out != text {
        let _ = std::fs::write(path, out);
    }
}

fn sync_config_secrets_text(text: &str, key: &str, adm: &str) -> String {
    let mut out = String::with_capacity(text.len() + 96);
    let (mut has_pw, mut has_adm) = (false, false);
    let mut in_table = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with('[') && !in_table {
            if !has_pw {
                out.push_str(&format!("password = \"{key}\"\n"));
                has_pw = true;
            }
            if !has_adm {
                out.push_str(&format!("admin_password = \"{adm}\"\n"));
                has_adm = true;
            }
            in_table = true;
        }
        let k = t.split('=').next().map(str::trim).unwrap_or("");
        if !in_table && k == "password" {
            out.push_str(&format!("password = \"{key}\"\n"));
            has_pw = true;
        } else if !in_table && k == "admin_password" {
            out.push_str(&format!("admin_password = \"{adm}\"\n"));
            has_adm = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !has_pw {
        out.push_str(&format!("password = \"{key}\"\n"));
    }
    if !has_adm {
        out.push_str(&format!("admin_password = \"{adm}\"\n"));
    }
    out
}

fn random_hex(n: usize) -> String {
    use windows::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let mut bytes = vec![0u8; n.div_ceil(2)];
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .expect("Windows secure random source");
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        .chars()
        .take(n)
        .collect()
}

use clover::api::desktop::Command;
fn cooldown_label(seconds: u64) -> Option<String> {
    match seconds {
        0 => None,
        1..60 => Some(format!("пауза {seconds} с")),
        60..3600 => Some(format!("пауза {} мин", seconds.div_ceil(60))),
        3600..=86_400 => Some(format!("пауза {} ч", seconds.div_ceil(3600))),
        _ => Some("пауза > суток".into()),
    }
}

/// Long values are cut with an ellipsis so they cannot run into the leader dots.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn update_accounts(site: &mut Site, rows: Vec<Acc>, panel_open: bool) {
    // The engine can deliver the new list before or after the login notice.
    // Find the actual new row, not the last item (the list can be sorted).
    let added = if panel_open && rows.len() == site.accs.len() + 1 {
        rows.iter()
            .position(|a| !site.accs.iter().any(|old| old.name == a.name))
    } else {
        None
    };
    site.acc = added
        .or_else(|| {
            let old = site.accs.get(site.acc)?;
            rows.iter().position(|a| a.name == old.name)
        })
        .or_else(|| rows.iter().position(|a| a.checked))
        .unwrap_or_default();
    site.acc_page = site.acc / ACC_PAGE;
    site.accs = rows;
}

fn account_row(row: &serde_json::Value) -> Option<Acc> {
    let status = row["status"].as_str()?;
    let checked = matches!(status, "free" | "advanced" | "valid" | "configured");
    let title = match status {
        "exhausted" => "пауза",
        "unavailable" => "нет маршрута",
        _ if checked => "настроен",
        _ => "нужен вход",
    };
    let real = |value: &serde_json::Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    Some(Acc {
        name: row["id"].as_str()?.to_owned(),
        status: title,
        email: real(&row["email"]),
        subscription: real(&row["subscription"]),
        checked,
    })
}

fn login_url(i: usize) -> &'static str {
    match i {
        0 => "https://claude.ai/login",
        1 => "https://chatgpt.com/auth/login",
        2 => "https://gemini.google.com/",
        _ => "https://grok.com/",
    }
}

fn provider_name(i: usize) -> &'static str {
    match i {
        0 => "claude",
        1 => "chatgpt",
        2 => "gemini",
        _ => "grok",
    }
}

static UPDATE: std::sync::Mutex<update_control::Control> =
    std::sync::Mutex::new(update_control::Control::new());
static CHECK: std::sync::OnceLock<std::sync::mpsc::SyncSender<()>> = std::sync::OnceLock::new();

fn update_guard() -> std::sync::MutexGuard<'static, update_control::Control> {
    UPDATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn update_status() -> UpdateStatus {
    update_guard().status()
}

fn request_update() {
    let mut ctl = update_guard();
    if ctl.request() && CHECK.get().is_none_or(|tx| tx.try_send(()).is_err()) {
        ctl.unavailable();
    }
}

#[cfg(all(feature = "portable", target_arch = "x86_64"))]
fn request_app_exit() {
    let main = tray_main();
    if main == 0 {
        std::process::exit(0);
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(main as *mut core::ffi::c_void)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

#[cfg(all(feature = "portable", target_arch = "x86_64"))]
fn spawn_update_check(ctx: egui::Context) {
    if cfg!(debug_assertions) {
        update_guard().unavailable();
        return;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    if CHECK.set(tx).is_err() {
        return;
    }
    let auto = !matches!(
        std::env::var("CLOVER_DESKTOP_UPDATES").as_deref(),
        Ok("0" | "false" | "off")
    );
    let started = std::thread::Builder::new()
        .name("clover-updater".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                update_guard().unavailable();
                return;
            };
            if !auto && rx.recv().is_err() {
                return;
            }
            let mut automatic = auto;
            loop {
                let run = if automatic {
                    update_guard().begin_auto()
                } else {
                    true
                };
                if run {
                    let result = rt.block_on(
                        clover::services::update::update_desktop_with_progress(|| {
                            update_guard().available();
                            ctx.request_repaint();
                        }),
                    );
                    let installed = matches!(result, Ok(true));
                    match result {
                        Ok(v) => update_guard().finish(v),
                        Err(err) => {
                            let mut state = update_guard();
                            if let Some(wait) =
                                err.downcast_ref::<clover::services::update::RetryUpdateAfter>()
                            {
                                state.rate_limited(wait.0);
                            } else {
                                state.failed();
                            }
                        }
                    }
                    ctx.request_repaint();
                    if installed {
                        // An installed update restarts the app: start the new
                        // build, then close this window so its loop exits and
                        // the child can take the loopback port.
                        match renderer::restart_after_update() {
                            Ok(()) => request_app_exit(),
                            Err(e) => eprintln!("Clover restart after update failed: {e}"),
                        }
                        break;
                    }
                }
                if auto {
                    let timeout = update_guard().next_check_in();
                    match rx.recv_timeout(timeout) {
                        Ok(()) => automatic = false,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => automatic = true,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else if rx.recv().is_err() {
                    break;
                }
            }
        });
    if started.is_err() {
        update_guard().unavailable();
    }
}

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> eframe::Result<()> {
    // Before spawning workers, let mimalloc promptly return freed arenas.
    unsafe {
        std::env::set_var("MIMALLOC_PURGE_DELAY", "0");
    }
    let app_error = |s: String| eframe::Error::AppCreation(std::io::Error::other(s).into());
    let mode = renderer::Mode::current();
    // The failed renderer may still own the API. Its child must wait before
    // touching any config, opening the port or creating an updater/window.
    renderer::wait_for_previous(mode).map_err(app_error)?;
    ensure_engine();
    let result = renderer::run(
        mode,
        || native_host::run(main_viewport()),
        || run_gl(main_viewport()).map_err(|e| e.to_string()),
    );
    #[cfg(all(feature = "portable", target_arch = "x86_64"))]
    clover::services::update::shutdown();
    match result.map_err(app_error)? {
        renderer::Next::Exit => Ok(()),
        renderer::Next::RetryGlow(cause) => renderer::retry_glow()
            .map_err(|e| app_error(format!("Native startup: {cause}; Glow recovery: {e}"))),
    }
}
fn main_viewport() -> egui::ViewportBuilder {
    let st = load_state();
    let scale = st.scale.unwrap_or(1.0).clamp(SCALE_MIN, SCALE_MAX);
    let base = stage_size(&petal_deltas(st.gap.unwrap_or(1.).clamp(GAP_MIN, GAP_MAX)));
    let cap = contours::capacity(scale, SCALE_MAX);
    let mut vb = egui::ViewportBuilder::default()
        .with_inner_size(base * cap)
        .with_decorations(false)
        .with_transparent(true)
        .with_taskbar(false)
        .with_icon(std::sync::Arc::new(egui::IconData {
            rgba: ICON128.to_vec(),
            width: 128,
            height: 128,
        }))
        .with_visible(false)
        .with_resizable(false)
        .with_always_on_top()
        .with_title("clover")
        .with_app_id("clover");
    if let (Some(x), Some(y)) = (st.x, st.y) {
        vb = vb.with_position(Pos2::new(x, y) - base * ((cap - scale) * 0.5));
    }
    vb
}
fn run_gl(vb: egui::ViewportBuilder) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: vb,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "clover",
        options,
        Box::new(|cc| Ok(Box::new(Clover::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_save_is_immediate_and_failed_writes_do_not_change_the_book() {
        let dir = std::env::temp_dir().join(format!("clover-book-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("window.json");
        let mut last: Persist = serde_json::from_str(r#"{"x":42}"#).unwrap();
        let mut servers = Vec::new();
        for (addr, index) in [
            ("example.org:8080", 0),
            ("socks5://[::1]:9050", 1),
            ("http://EXAMPLE.org:8080/", 0),
        ] {
            let server = server_address(addr).unwrap();
            assert_eq!(
                save_server(&path, &mut last, &mut servers, server).unwrap(),
                index
            );
            let read: Persist = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(read.servers, servers);
            assert_eq!(read.x, Some(42.0));
        }
        let before = std::fs::read(&path).unwrap();
        let denied = path.join("cannot-be-a-directory");
        assert!(
            save_server(
                &denied,
                &mut last,
                &mut servers,
                server_address("host:42").unwrap()
            )
            .is_err()
        );
        assert_eq!(servers.len(), 2);
        assert_eq!(last.servers, servers);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn server_book_paste_round_trip_and_rejection() {
        let mut book = Vec::new();
        let mut input = Edit {
            i: 2,
            kind: EditKind::Server,
            buf: String::new(),
        };
        input.input(&egui::Event::Paste("  example.org:3128\n".into()));
        let addr = server_address(&input.buf).unwrap();
        assert_eq!(remember_server(&mut book, addr), 0);
        assert_eq!(
            remember_server(
                &mut book,
                server_address("http://EXAMPLE.org:3128/").unwrap()
            ),
            0
        );
        assert_eq!(book.len(), 1);
        let state = Persist {
            servers: book.clone(),
            ..Default::default()
        };
        let restored: Persist =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(restored.servers, book);
        assert!(
            serde_json::from_str::<Persist>("{}")
                .unwrap()
                .servers
                .is_empty()
        );
        for bad in [
            "missing-port",
            "no:0",
            ":3128",
            "host:99999",
            "host:42/path",
            "a:5\nb:6",
            "user:pass@host:80",
            "http://foo/?a=1",
            "127.0.0.1:42#bad",
            "http://host:",
        ] {
            assert!(server_address(bad).is_err(), "address should be rejected");
        }
        input.input(&egui::Event::Paste("http://name:password@host:80".into()));
        assert!(!input.display_server().contains("password"));
        input.input(&egui::Event::Paste("https://host:90/private-part".into()));
        assert!(!input.display_server().contains("private-part"));
        assert!(server_address("example.org:8080///").is_err());
        input.input(&egui::Event::Paste("socks5://[::1]:9050".into()));
        assert!(server_address(&input.buf).unwrap().ends_with(":9050"));
    }

    #[test]
    fn server_editor_is_reachable_without_a_mode_switch_and_never_activates_a_route() {
        let ctx = egui::Context::default();
        let pd = petal_deltas(1.0);
        let (bx, by, _, _) = stage_bbox(&pd);
        let xf = Xf {
            bx,
            by,
            k: 1.0,
            d: pd,
        };
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let p = ui.painter();
            let cw = p.layout_no_wrap("M".into(), mon(CARD_FONT), DIM).size().x;
            let mut s = test_site(Vec::new());
            s.view = View::Net;
            let servers = vec![
                "http://a.test:80".to_owned(),
                "http://b.test:80".to_owned(),
                "http://c.test:80".to_owned(),
            ];
            let net = NetView {
                servers: &servers,
                sys_name: None,
            };
            let mut hits = vec![];
            draw_card(p, &xf, 1, &data::PETALS[1], &s, cw, &net, None, &mut hits);
            assert!(
                hits.iter()
                    .any(|(_, a)| *a == Act::EditStart(1, EditKind::Server))
            );
            assert!(hits.iter().any(|(_, a)| *a == Act::ServerSel(1, 2)));
            assert!(hits.iter().any(|(_, a)| *a == Act::ServerSel(1, 1)));
            assert!(hits.iter().any(|(_, a)| *a == Act::FirstLoginViaProxy(1)));
            hits.clear();
            s.kill = true;
            draw_card(p, &xf, 2, &data::PETALS[2], &s, cw, &net, None, &mut hits);
            assert!(hits.iter().any(|(_, a)| *a == Act::FirstLoginViaProxy(2)));
            assert!(!hits.iter().any(|(_, a)| matches!(a, Act::NetToggle(_))));
            hits.clear();
            let edit = Edit {
                i: 1,
                kind: EditKind::Server,
                buf: "example.org:8080".into(),
            };
            draw_card(
                p,
                &xf,
                1,
                &data::PETALS[1],
                &s,
                cw,
                &net,
                Some(&edit),
                &mut hits,
            );
            assert!(hits.iter().any(|(_, a)| *a == Act::EditOk));
            assert!(hits.iter().any(|(_, a)| *a == Act::EditCancel));
            assert!(!hits.iter().any(|(_, a)| matches!(
                a,
                Act::NetToggle(_) | Act::FirstLoginViaProxy(_) | Act::KillSwitch(_)
            )));
            hits.clear();
            s.route = Some("mixed".into());
            s.vpn_on = true;
            draw_card(p, &xf, 1, &data::PETALS[1], &s, cw, &net, None, &mut hits);
            assert!(!hits.iter().any(|(_, a)| matches!(
                a,
                Act::NetToggle(_) | Act::FirstLoginViaProxy(_) | Act::ServerSel(..)
            )));
        })
        .textures_delta
        .clear();
    }

    #[test]
    fn desktop_api_reads_only_root_settings_as_toml() {
        let text = r#"
port = 40101 # local API
password = 'root#fixture' # a literal, not a comment
[[fixture]]
port = 40102
password = "nested-fixture"
"#;
        assert_eq!(
            parse_desktop_api(text),
            Some((40101, "root#fixture".into()))
        );
        assert_eq!(
            parse_desktop_api("port = 40101"),
            Some((40101, String::new()))
        );
        assert_eq!(
            parse_desktop_api("password = 'root-only'"),
            Some((clover::config::default_port(), "root-only".into()))
        );
        assert!(parse_desktop_api("[fixture]\nport = 40102").is_none());
        assert!(parse_desktop_api("port = 65536").is_none());
    }

    #[test]
    fn refresh_button_queues_one_check_and_shows_completion() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        CHECK
            .set(tx)
            .expect("only this test initializes the window updater");
        request_update();
        request_update();
        assert_eq!(update_status(), UpdateStatus::Checking);
        assert!(rx.try_recv().is_ok());
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        update_guard().finish(false);
        assert_eq!(update_status(), UpdateStatus::Current);
        request_update();
        assert!(rx.try_recv().is_ok());
        update_guard().finish(true);
        assert_eq!(update_status(), UpdateStatus::Installed);
        request_update();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn legacy_style_ids_and_new_choices_survive_the_same_settings_json() {
        assert_eq!(
            &ANIM_NAMES[..5],
            &["волна", "пульс", "искры", "дождь", "нет"]
        );
        assert_eq!(
            &CONTOUR_NAMES[..6],
            &["символы", "точки", "линии", "блоки", "кресты", "звёзды"]
        );
        let old: Persist = serde_json::from_str(r#"{"anim":4,"contour":2}"#).unwrap();
        assert_eq!(old.anim, Some(ANIM_NONE));
        assert_eq!(old.contour, Some(2));
        for id in [contours::THREAD, contours::PEARLS, contours::FACETS] {
            let state = Persist {
                anim: Some(contours::RESPONSE),
                contour: Some(id),
                ..Default::default()
            };
            let back: Persist =
                serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
            assert_eq!(back.anim, state.anim);
            assert_eq!(back.contour, state.contour);
        }
    }

    #[test]
    fn both_mouse_buttons_cycle_each_direction_but_do_not_duplicate_actions() {
        for act in [
            Act::Anim,
            Act::Contour,
            Act::ResetZoom,
            Act::Gap,
            Act::Alpha,
            Act::TopMost,
        ] {
            assert_eq!(settings_step(act, true, false, true), Some(-1));
            assert_eq!(settings_step(act, false, true, true), Some(1));
            assert_eq!(settings_step(act, true, true, true), None);
            assert_eq!(settings_step(act, false, true, false), None);
        }
        for act in [
            Act::CopyApi,
            Act::CopyKey,
            Act::Refresh,
            Act::Cfg,
            Act::Ping(0),
        ] {
            assert_eq!(settings_step(act, false, true, true), None);
            assert_eq!(settings_step(act, true, false, true), Some(-1));
        }
        assert_eq!(cycle_id(0, -1, 9), 8);
        assert_eq!(cycle_id(8, 1, 9), 0);
        assert_eq!(cycle_id(2, 1, 6), 3);
    }
    #[test]
    fn native_caption_excludes_controls_and_honors_dpi() {
        let mut z = CaptionMap {
            enabled: true,
            ppp: 2.,
            controls: vec![Rect::from_min_max(Pos2::new(10., 10.), Pos2::new(20., 20.))],
        };
        assert!(!z.is_caption(25., 25.));
        assert!(z.is_caption(57., 22.));
        z.enabled = false;
        assert!(!z.is_caption(57., 22.));
    }
    #[test]
    fn displayed_stats_distinguish_unknown_zero_and_recent_observations() {
        assert_eq!(latency_value(0.), ("—".into(), ""));
        assert_eq!(latency_value(289.), ("289".into(), "мс"));
        assert_eq!(latency_value(1350.), ("1,4".into(), "с"));
        assert_eq!(concise_decimal(0., 2), "0");
        assert_eq!(concise_decimal(0.07, 2), "0,07");
        assert_eq!(concise_decimal(1.5, 2), "1,5");
        let h = [2, 2, 2, 2, 2, 2, 7, 3, 5];
        assert!(history_tail(&h, None).is_empty());
        assert_eq!(history_tail(&h, Some(3)), &[7, 3, 5]);
    }
    #[test]
    fn settings_dismisses_one_outside_click_never_an_inside_or_slider_gesture() {
        let panel = Some(Rect::from_min_max(Pos2::new(20., 20.), Pos2::new(90., 90.)));
        let o = Some(Pos2::new(100., 50.));
        let i = Some(Pos2::new(30., 40.));
        assert!(dismiss_on_release(panel, o, true, false, false));
        assert!(!dismiss_on_release(panel, i, true, false, false));
        assert!(!dismiss_on_release(panel, o, false, false, false));
        assert!(!dismiss_on_release(panel, o, true, true, false));
        assert!(!dismiss_on_release(None, o, true, false, false));
        assert!(!dismiss_on_release(panel, o, true, false, true));
    }
    #[test]
    fn decoration_settles_without_starving_input_or_polling() {
        assert_eq!(anim_period_ms(0), Some(66));
        assert_eq!(anim_period_ms(1), Some(83));
        assert_eq!(anim_period_ms(2), Some(83));
        assert_eq!(anim_period_ms(3), Some(66));
        assert_eq!(anim_period_ms(contours::RESPONSE), Some(33));
        assert_eq!(anim_period_ms(ANIM_NONE), None);
        assert_eq!(
            repaint_delay(false, anim_period_ms(0), false).as_millis(),
            66
        );
    }
    #[test]
    fn repaint_budget_prefers_real_work_not_open_editors() {
        assert_eq!(repaint_delay(false, None, false).as_millis(), 2050);
        assert_eq!(repaint_delay(false, None, true).as_millis(), 100);
        assert_eq!(repaint_delay(false, Some(66), true).as_millis(), 66);
        assert_eq!(repaint_delay(true, Some(66), true).as_millis(), 16);
    }

    #[test]
    fn borderless_after_winit_restores_the_caption() {
        use windows::Win32::UI::WindowsAndMessaging::{
            WS_CAPTION, WS_CLIPSIBLINGS, WS_EX_TOPMOST, WS_SYSMENU, WS_VISIBLE,
        };
        let retained = WS_VISIBLE.0 | WS_CLIPSIBLINGS.0;
        let winit = (
            retained | WS_CAPTION.0 | WS_SYSMENU.0,
            WS_EX_TOPMOST.0 | WS_EX_APPWINDOW.0,
        );
        let expected = (retained | WS_POPUP.0, WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0);
        assert_eq!(tray_styles(winit.0, winit.1), expected);
        assert_eq!(tray_styles(winit.0, expected.1), expected);
        assert_eq!(tray_styles(expected.0, expected.1), expected);
    }

    #[test]
    fn zoom_does_not_accumulate_half_pixel_steps() {
        for origin in [-1200, 0, 307] {
            let (mut pos, mut size) = (origin, 533);
            for next in [534, 535, 542, 587, 861, 1128, 533] {
                pos = zoom_origin(pos, size, next);
                size = next;
                assert_eq!(pos + size / 2, origin + 533 / 2);
            }
        }
    }

    #[test]
    fn cooldown_does_not_report_lost_access_or_round_down() {
        assert!(cooldown_label(0).is_none());
        assert_eq!(cooldown_label(1).as_deref(), Some("пауза 1 с"));
        assert_eq!(cooldown_label(61).as_deref(), Some("пауза 2 мин"));
        assert_eq!(cooldown_label(21600).as_deref(), Some("пауза 6 ч"));
    }
    #[test]
    fn no_fake_account_or_plan() {
        assert!(account_row(&serde_json::json!({})).is_none());
        let a = account_row(&serde_json::json!({"id":"a","status":"exhausted"})).unwrap();
        assert!(!a.checked);
        assert_eq!(a.status, "пауза");
        assert_eq!(a.email, None, "no address was reported, none is invented");
        assert_eq!(a.subscription, None);
        // Nulls and blanks from the engine are the same absence of a signal.
        let blank = account_row(&serde_json::json!({
            "id":"c","status":"valid","email":null,"subscription":"  "
        }))
        .unwrap();
        assert!(blank.checked);
        assert_eq!(blank.email, None);
        assert_eq!(blank.subscription, None);
        // What the site reported is shown as it was reported.
        let real = account_row(&serde_json::json!({
            "id":"b","status":"advanced","email":"a@b.test","subscription":"Plus"
        }))
        .unwrap();
        assert_eq!(real.email.as_deref(), Some("a@b.test"));
        assert_eq!(real.subscription.as_deref(), Some("Plus"));
        assert_eq!(
            clip("verylongaddress@example.test", 22),
            "verylongaddress@examp…"
        );
        assert_eq!(clip("short@x.y", 22), "short@x.y");
    }
    #[test]
    fn generated_keys_use_requested_hex_length() {
        let a = random_hex(24);
        assert_eq!(a.len(), 24);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, random_hex(24));
    }

    #[test]
    fn sync_config_secrets_keeps_generated_keys_at_root_before_tables() {
        for input in [
            "port = 8484\n[[chatgpt_accounts]]\nemail = \"x\"\n",
            "port = 8484\npassword = \"old-key\"\n[[chatgpt_accounts]]\nemail = \"x\"\n",
            "port = 8484\nadmin_password = \"old-admin\"\n[[chatgpt_accounts]]\nemail = \"x\"\n",
        ] {
            let output = sync_config_secrets_text(input, "machine-key", "machine-admin");
            let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
            assert_eq!(parsed["password"].as_str(), Some("machine-key"));
            assert_eq!(parsed["admin_password"].as_str(), Some("machine-admin"));
            assert_eq!(parsed["chatgpt_accounts"][0]["email"].as_str(), Some("x"));
            assert_eq!(parsed["chatgpt_accounts"][0].get("password"), None);
            assert_eq!(parsed["chatgpt_accounts"][0].get("admin_password"), None);
        }
    }

    /// Превью ядра: три состояния в одном ряду — покой, курсор на настройках, новая версия.
    #[test]
    #[ignore = "пишет PPM-превью ядра в CLOVER_QA_HUB_DIR"]
    fn hub_preview() {
        let Ok(dir) = std::env::var("CLOVER_QA_HUB_DIR") else {
            return;
        };
        let (w, h) = (960u32, 300u32);
        // 4× реального масштаба окна владельца (scale 0.507): размеры видны как есть.
        let (r, k) = (20.0f32 * 0.507 * 4.0, 0.507 * 4.0);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(w as f32, h as f32),
            )),
            ..Default::default()
        };
        let out = ctx.run_ui(raw, |ui| {
            let p = ui.painter().clone();
            let states = [(false, DIM2), (true, DIM2), (false, GREEN)];
            for (j, (cfg_hot, col)) in states.into_iter().enumerate() {
                let hub = Hub {
                    cc: Pos2::new(160.0 + 320.0 * j as f32, 150.0),
                    r,
                    k,
                    cfg_on: false,
                    cfg_hot,
                    upd_hot: false,
                    ref_col: col,
                    checking: false,
                };
                hub.paint(&p);
            }
        });
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let mut delta = out.textures_delta;
        let mut raster = crate::native_raster::Raster::default();
        let px = raster
            .render(w, h, out.pixels_per_point, &prims, &mut delta)
            .expect("hub preview");
        let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
        for &p in px {
            let [b, g, r, a] = p.to_le_bytes();
            for (v, bg) in [(r, 20u32), (g, 23), (b, 27)] {
                ppm.push((v as u32 + (255 - u32::from(a)) * bg / 255).min(255) as u8);
            }
        }
        std::fs::write(format!("{dir}/hub.ppm"), ppm).expect("write preview");
    }

    fn test_site(accs: Vec<Acc>) -> Site {
        Site {
            on: true,
            ms: 0.0,
            tok: "—".into(),
            share: 0,
            rps: 0.0,
            hist: [0; 9],
            observations: None,
            busy_until: None,
            activity: contours::Activity::default(),
            view: View::Main,
            accs,
            acc: 0,
            acc_page: 0,
            net_sys: true,
            vpn_srv: 0,
            vpn_on: false,
            route: None,
            kill: false,
            ready: false,
            cooldown: None,
            notice: None,
        }
    }

    fn point_in_polygon(point: Pos2, polygon: &[Pos2]) -> bool {
        let mut inside = false;
        let mut previous = polygon.len() - 1;
        for current in 0..polygon.len() {
            let a = polygon[current];
            let b = polygon[previous];
            let crosses = (a.y > point.y) != (b.y > point.y)
                && point.x < (b.x - a.x) * (point.y - a.y) / (b.y - a.y) + a.x;
            if crosses {
                inside = !inside;
            }
            previous = current;
        }
        inside
    }

    #[test]
    fn account_panel_shows_the_new_row_and_keeps_it_on_refresh() {
        let rows: Vec<_> = (0..=ACC_PAGE)
            .map(|n| Acc {
                name: n.to_string(),
                status: "настроен",
                checked: true,
                email: None,
                subscription: None,
            })
            .collect();
        let mut site = test_site(rows[..ACC_PAGE].to_vec());
        update_accounts(&mut site, rows.clone(), true);
        assert_eq!((site.acc, site.acc_page), (ACC_PAGE, 1));
        update_accounts(&mut site, rows.clone(), true);
        assert_eq!((site.acc, site.acc_page), (ACC_PAGE, 1));
        update_accounts(&mut site, rows[..ACC_PAGE].to_vec(), true);
        assert_eq!((site.acc, site.acc_page), (0, 0));
    }

    #[test]
    fn account_panel_is_centered_in_its_own_petal() {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(509.0, 514.0))),
            ..Default::default()
        };
        let pd = petal_deltas(1.0);
        let (bx, by, _, _) = stage_bbox(&pd);
        let xf = Xf {
            bx,
            by,
            k: 0.507,
            d: pd,
        };
        let frame = Rect::from_min_size(Pos2::ZERO, egui::vec2(509.0, 514.0));
        let mut out = ctx.run_ui(raw, |ui| {
            let p = ui.painter().clone();
            let cw = p
                .layout_no_wrap("M".to_owned(), mon(CARD_FONT), Color32::WHITE)
                .size()
                .x;
            for i in 0..data::PETALS.len() {
                let petal = &data::PETALS[i];
                let mut site = test_site(Vec::new());
                for index in 0..6 {
                    site.accs.push(Acc {
                        name: format!("fixture-{}", index + 1),
                        status: "настроен",
                        email: Some(format!("reader{}@example.invalid", index + 1)),
                        subscription: Some("Plus".into()),
                        checked: true,
                    });
                }
                site.acc = 2;
                site.notice = Some(Notice {
                    text: "проверено: 6".into(),
                    good: true,
                });
                let center = petal_panel_center(&xf, i);
                let (panel, hits) = draw_acc_panel(
                    &p,
                    &xf,
                    center,
                    cw,
                    i,
                    &site,
                    None,
                    None,
                );
                let exposes = |expected| hits.iter().any(|(_, action)| *action == expected);
                for account in 0..ACC_PAGE {
                    assert!(
                        exposes(Act::AccPick(i, account)),
                        "provider {} account row {account} has no switch hit target",
                        petal.name
                    );
                }
                assert!(exposes(Act::AccPage(i, 1)), "{} has no next-page target", petal.name);
                assert!(exposes(Act::AccRelogin(i)), "{} has no sign-in-again action", petal.name);
                assert!(exposes(Act::AccCheck(i)), "{} has no account-check action", petal.name);
                assert!(exposes(Act::AccAskDelete(i)), "{} has no delete action", petal.name);
                assert!(exposes(Act::AccNew(i)), "{} has no add-account action", petal.name);
                assert_eq!(
                    exposes(Act::EditStart(i, EditKind::AccRename)),
                    i != 0,
                    "provider {} rename action does not match the supported UI",
                    petal.name
                );
                for (hit_index, (hit, _)) in hits.iter().enumerate() {
                    assert!(panel.contains_rect(*hit), "provider {} hit {hit_index} leaves panel", petal.name);
                    for (other, (next, _)) in hits.iter().enumerate().skip(hit_index + 1) {
                        assert!(
                            hit.intersect(*next).area() < 1.0,
                            "provider {} action hit targets {hit_index} and {other} overlap",
                            petal.name
                        );
                    }
                }
                let (confirm_panel, confirm_hits) = draw_acc_panel(
                    &p,
                    &xf,
                    center,
                    cw,
                    i,
                    &site,
                    None,
                    Some((i, 2)),
                );
                assert!(confirm_hits.iter().any(|(_, action)| *action == Act::AccDelYes));
                assert!(confirm_hits.iter().any(|(_, action)| *action == Act::AccDelNo));
                assert!(confirm_hits.iter().all(|(hit, _)| confirm_panel.contains_rect(*hit)));
                if i != 0 {
                    let rename = Edit {
                        i,
                        kind: EditKind::AccRename,
                        buf: "fixture".into(),
                    };
                    let (edit_panel, edit_hits) = draw_acc_panel(
                        &p,
                        &xf,
                        center,
                        cw,
                        i,
                        &site,
                        Some(&rename),
                        None,
                    );
                    assert!(edit_hits.iter().any(|(_, action)| *action == Act::EditOk));
                    assert!(edit_hits.iter().any(|(_, action)| *action == Act::EditCancel));
                    assert!(edit_hits.iter().all(|(hit, _)| edit_panel.contains_rect(*hit)));
                }
                assert!(
                    panel.center().distance(center) < 0.01,
                    "provider {} panel {:?} should be centered at its petal {:?}",
                    petal.name,
                    panel.center(),
                    center
                );
                let polygon: Vec<Pos2> = petal_poly(petal, 0.)
                    .iter()
                    .map(|&[x, y]| xf.p(i, x, y))
                    .collect();
                let outside = (0..=16).find_map(|y| {
                    (0..=16).find_map(|x| {
                        let point = Pos2::new(
                            egui::lerp(panel.left()..=panel.right(), x as f32 / 16.0),
                            egui::lerp(panel.top()..=panel.bottom(), y as f32 / 16.0),
                        );
                        (!point_in_polygon(point, &polygon)).then_some(point)
                    })
                });
                let fitting_offset = if outside.is_some() {
                    let mut offsets: Vec<_> = (-40..=40)
                        .step_by(2)
                        .flat_map(|y| {
                            (-40..=40).step_by(2).map(move |x| {
                                egui::vec2(x as f32, y as f32)
                            })
                        })
                        .collect();
                    offsets.sort_by(|a, b| a.length_sq().total_cmp(&b.length_sq()));
                    offsets.into_iter().find(|offset| {
                        let candidate = Rect::from_center_size(panel.center() + *offset, panel.size());
                        (0..=8).all(|y| {
                            (0..=8).all(|x| {
                                point_in_polygon(
                                    Pos2::new(
                                        egui::lerp(candidate.left()..=candidate.right(), x as f32 / 8.0),
                                        egui::lerp(candidate.top()..=candidate.bottom(), y as f32 / 8.0),
                                    ),
                                    &polygon,
                                )
                            })
                        })
                    })
                } else {
                    Some(Vec2::ZERO)
                };
                assert!(
                    outside.is_none(),
                    "provider {} panel {:?} leaves its actual petal at {outside:?}; fitting offset={fitting_offset:?}",
                    petal.name,
                    panel
                );
                let (x0, y0, x1, y1) = data::petal_bbox(petal);
                let petal_bounds = Rect::from_min_max(xf.p(i, x0, y0), xf.p(i, x1, y1));
                assert!(
                    petal_bounds.contains_rect(panel),
                    "provider {} panel {:?} leaves its petal {:?}",
                    petal.name,
                    panel,
                    petal_bounds
                );
                assert!(frame.contains_rect(panel), "{} panel leaves the window: {panel:?}", petal.name);
            }
        });
        out.textures_delta.clear();
        assert!(!out.shapes.is_empty());
    }

    /// Превью панели аккаунтов: список, итог проверки, подтверждение удаления.
    /// Пишет PPM в CLOVER_QA_ACC_DIR.
    #[test]
    #[ignore = "пишет PPM-превью панели аккаунтов в CLOVER_QA_ACC_DIR"]
    fn acc_panel_preview() {
        let Ok(dir) = std::env::var("CLOVER_QA_ACC_DIR") else {
            return;
        };
        let acc = |name: &str,
                   checked: bool,
                   status: &'static str,
                   email: Option<&str>,
                   sub: Option<&str>| Acc {
            name: name.to_string(),
            status,
            email: email.map(str::to_string),
            subscription: sub.map(str::to_string),
            checked,
        };
        let site = |accs: Vec<Acc>, acc: usize, notice: Option<Notice>| Site {
            on: true,
            ms: 390.,
            tok: "—".into(),
            share: 12,
            rps: 0.4,
            hist: [0; 9],
            observations: Some(4),
            busy_until: None,
            activity: contours::Activity::default(),
            view: View::Main,
            accs,
            acc,
            acc_page: 0,
            net_sys: true,
            vpn_srv: 0,
            vpn_on: false,
            route: None,
            kill: false,
            ready: true,
            cooldown: None,
            notice,
        };
        let chatgpt = vec![
            acc(
                "account-01",
                true,
                "настроен",
                Some("reader1@example.invalid"),
                Some("Plus"),
            ),
            acc(
                "account-02",
                false,
                "нужен вход",
                Some("reader2@example.invalid"),
                Some("Free"),
            ),
            acc("account-03", true, "настроен", None, None),
            acc("account-04", true, "настроен", None, Some("Pro")),
            acc("account-05", true, "настроен", None, None),
            acc(
                "account-06",
                true,
                "настроен",
                Some("reader6@example.invalid"),
                Some("Plus"),
            ),
        ];
        let claude = vec![acc(
            "claude-account",
            true,
            "настроен",
            Some("reader3@example.invalid"),
            Some("Free"),
        )];
        type PanelState = (usize, Site, Option<Edit>, Option<(usize, usize)>);
        let states: Vec<PanelState> = vec![
            (1, site(chatgpt.clone(), 0, None), None, None),
            (
                0,
                site(
                    claude,
                    0,
                    Some(Notice {
                        text: "проверено: 1".into(),
                        good: true,
                    }),
                ),
                None,
                None,
            ),
            (1, site(chatgpt.clone(), 1, None), None, Some((1, 1))),
            (
                1,
                Site {
                    acc_page: 1,
                    ..site(chatgpt, 5, None)
                },
                None,
                None,
            ),
        ];
        let k = 0.507 * 2.5;
        let (w, h) = (1520u32, 420u32);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(w as f32, h as f32),
            )),
            ..Default::default()
        };
        let out = ctx.run_ui(raw, |ui| {
            let p = ui.painter().clone();
            // A lighter backdrop so the panel's rounded dark card reads as a card.
            p.rect_filled(ui.max_rect(), 0.0, Color32::from_rgb(0x24, 0x2c, 0x38));
            let cw = p
                .layout_no_wrap("M".to_owned(), mon(CARD_FONT), Color32::WHITE)
                .size()
                .x;
            let xf = Xf {
                bx: 0.,
                by: 0.,
                k,
                d: [Vec2::ZERO; 4],
            };
            for (j, (i, s, edit, confirm)) in states.iter().enumerate() {
                let cc = Pos2::new(200.0 + 380.0 * j as f32, 215.0);
                let (pan, phits) = draw_acc_panel(&p, &xf, cc, cw, *i, s, edit.as_ref(), *confirm);
                for (k, (r, _)) in phits.iter().enumerate() {
                    assert!(
                        pan.contains_rect(*r),
                        "state {j}: hit {k} outside panel: {r:?} pan {pan:?}"
                    );
                    for (k2, (r2, _)) in phits.iter().enumerate().skip(k + 1) {
                        assert!(
                            r.intersect(*r2).area() < 1.0,
                            "state {j}: hits {k} and {k2} overlap: {r:?} vs {r2:?}"
                        );
                    }
                }
            }
        });
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let mut delta = out.textures_delta;
        let mut raster = crate::native_raster::Raster::default();
        let px = raster
            .render(w, h, out.pixels_per_point, &prims, &mut delta)
            .expect("acc panel preview");
        let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
        for &p in px {
            let [b, g, r, a] = p.to_le_bytes();
            for (v, bg) in [(r, 20u32), (g, 23), (b, 27)] {
                ppm.push((v as u32 + (255 - u32::from(a)) * bg / 255).min(255) as u8);
            }
        }
        std::fs::write(format!("{dir}/acc_panel.ppm"), ppm).expect("write preview");
    }

    /// In-context preview of the account panel inside the real petal contours.
    /// All account names and addresses are synthetic; output is a PPM in CLOVER_QA_ACC_DIR.
    #[test]
    #[ignore = "writes synthetic in-situ PPM preview in CLOVER_QA_ACC_DIR"]
    fn acc_panel_in_situ_preview() {
        let Ok(dir) = std::env::var("CLOVER_QA_ACC_DIR") else {
            return;
        };
        let mut site = test_site(Vec::new());
        for index in 0..6 {
            site.accs.push(Acc {
                name: format!("account-{:02}", index + 1),
                status: if index == 1 {
                    "нужен вход"
                } else {
                    "настроен"
                },
                email: Some(format!("reader{}@example.invalid", index + 1)),
                subscription: (index != 1).then(|| "Plus".into()),
                checked: index != 1,
            });
        }
        site.acc = 2;
        site.notice = Some(Notice {
            text: "проверено: 6".into(),
            good: true,
        });
        let pd = petal_deltas(1.0);
        let zoom = 1.5;
        let (bx, by, _, _) = stage_bbox(&pd);
        let size = stage_size(&pd) * zoom;
        let (width, height) = (size.x.ceil() as u32, size.y.ceil() as u32);
        let xf = Xf {
            bx,
            by,
            k: zoom,
            d: pd,
        };
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(width as f32, height as f32),
            )),
            ..Default::default()
        };
        let out = ctx.run_ui(raw, |ui| {
            let p = ui.painter().clone();
            p.rect_filled(ui.max_rect(), 0.0, Color32::from_rgb(0x12, 0x17, 0x20));
            for (i, petal) in data::PETALS.iter().enumerate() {
                let rim = contours::Rim::new(petal_poly(petal, 0.0));
                let points: Vec<_> = rim.fine.iter().map(|&[x, y]| xf.p(i, x, y)).collect();
                p.add(egui::Shape::closed_line(
                    points,
                    egui::Stroke::new(xf.s(1.7), c(petal.color, 0.72)),
                ));
                if i != 1 {
                    p.text(
                        petal_panel_center(&xf, i),
                        Align2::CENTER_CENTER,
                        petal.name,
                        mon(xf.s(13.0)),
                        c(petal.color, 0.72),
                    );
                }
            }
            p.text(
                Pos2::new(18.0, 14.0),
                Align2::LEFT_TOP,
                "synthetic preview · gpt accounts",
                mon(xf.s(13.0)),
                DIM2,
            );
            let cw = p
                .layout_no_wrap("M".to_owned(), mon(CARD_FONT), Color32::WHITE)
                .size()
                .x;
            let (panel, hits) = draw_acc_panel(
                &p,
                &xf,
                petal_panel_center(&xf, 1),
                cw,
                1,
                &site,
                None,
                None,
            );
            for (index, (rect, _)) in hits.iter().enumerate() {
                assert!(panel.contains_rect(*rect), "hit {index} leaves panel");
                for (other, (next, _)) in hits.iter().enumerate().skip(index + 1) {
                    assert!(
                        rect.intersect(*next).area() < 1.0,
                        "hits {index} and {other} overlap"
                    );
                }
            }
        });
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let mut delta = out.textures_delta;
        let mut raster = crate::native_raster::Raster::default();
        let px = raster
            .render(width, height, out.pixels_per_point, &prims, &mut delta)
            .expect("in-situ account preview");
        let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
        for &pixel in px {
            let [b, g, r, a] = pixel.to_le_bytes();
            for (value, backdrop) in [(r, 18u32), (g, 23), (b, 32)] {
                ppm.push((u32::from(value) + (255 - u32::from(a)) * backdrop / 255).min(255) as u8);
            }
        }
        std::fs::write(format!("{dir}/acc_panel_in_situ.ppm"), ppm).expect("write in-situ preview");
    }
}
