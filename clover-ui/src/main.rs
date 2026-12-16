#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! clover — окно без рамки и фона: символьные лепестки, подложка ровно под символами.
mod data;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Vec2};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreatePolygonRgn, CreateRectRgn, DeleteObject, RGN_OR, SetWindowRgn, WINDING,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, PostMessageW, SetClassLongPtrW, SetForegroundWindow, SetWindowPos, ShowWindow,
    GCLP_HBRBACKGROUND, HWND_NOTOPMOST, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW, WM_CLOSE,
    GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, GetWindowLongPtrW, SetWindowLongPtrW, GetWindowRect,
};
use std::os::windows::ffi::OsStrExt;
use winit::platform::windows::WindowExtWindows as _;


const ICON_ICO: &[u8] = include_bytes!("../assets/icon.ico");
const WM_TRAY_CB: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

/// Последний режим анимации контура — «нет».
const ANIM_NONE: u8 = 4;
const ANIM_NAMES: [&str; 5] = ["волна", "пульс", "искры", "дождь", "нет"];
const CONTOUR_NAMES: [&str; 6] = ["символы", "точки", "линии", "блоки", "кресты", "звёзды"];
const GAP_MIN: f32 = 0.85;
const GAP_MAX: f32 = 1.20;
const ALPHA_MIN: f32 = 0.35;
const ALPHA_MAX: f32 = 0.95;
const SCALE_MIN: f32 = 0.22;
const SCALE_MAX: f32 = 2.6;

/// Основное окно и контекст egui для обработчика трея (живёт в скрытом окне).
static TRAY_LINK: std::sync::Mutex<(isize, Option<egui::Context>)> = std::sync::Mutex::new((0, None));
/// Трей показал окно: нужна серия кадров, чтобы после показа не осталось белого кадра.
static SHOW_PING: AtomicBool = AtomicBool::new(false);
/// HICON трея: после перезапуска explorer иконку надо добавить заново.
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);

/// Сообщение "TaskbarCreated", которое Windows рассылает при создании/перезапуске панели задач.
fn taskbar_created_msg() -> u32 {
    use std::sync::OnceLock;
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe {
        windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(windows::core::w!("TaskbarCreated"))
    })
}

/// Перерегистрировать иконку трея (после перезапуска explorer).
fn tray_readd(hwnd: HWND) {
    use windows::Win32::UI::Shell as sh;
    use windows::Win32::UI::WindowsAndMessaging as wm;
    let ic = TRAY_ICON.load(Ordering::Relaxed);
    if ic == 0 {
        return;
    }
    let mut nid = sh::NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<sh::NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: sh::NIF_ICON | sh::NIF_MESSAGE | sh::NIF_TIP,
        uCallbackMessage: WM_TRAY_CB,
        hIcon: wm::HICON(ic as *mut core::ffi::c_void),
        ..Default::default()
    };
    let tip: Vec<u16> = "clover".encode_utf16().collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    let ok = unsafe { sh::Shell_NotifyIconW(sh::NIM_ADD, &nid) }.as_bool();
    tray_log(&format!("tray readd after TaskbarCreated ok={ok}"));
}

fn tray_log(m: &str) {
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).map(|p| p.join("clover")) {
        let _ = std::fs::create_dir_all(&dir);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("tray.log")) {
            let _ = writeln!(f, "{m}");
        }
    }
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
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        let _ = SetForegroundWindow(h);
        tray_log(&format!("show prev_visible={} now={}", ok.as_bool(), IsWindowVisible(h).as_bool()));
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

unsafe extern "system" fn tray_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> windows::Win32::Foundation::LRESULT {
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging as wm;
    match msg {
        WM_TRAY_CB => {
            let ev = (lp.0 & 0xFFFF) as u32;
            tray_log(&format!("callback ev={ev:#x} main={}", tray_main()));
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
            tray_readd(hwnd);
            windows::Win32::Foundation::LRESULT(0)
        }
        wm::WM_COMMAND => {
            match (wp.0 & 0xFFFF) as u32 {
                1 => tray_show_main(),
                2 => tray_hide_main(),
                3 => {
                    let main = tray_main();
                    if main != 0 {
                        let _ = PostMessageW(Some(HWND(main as *mut core::ffi::c_void)), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
                _ => {}
            }
            windows::Win32::Foundation::LRESULT(0)
        }
        _ => wm::DefWindowProcW(hwnd, msg, wp, lp),
    }
}

struct Tray {
    hwnd: HWND,
    icon: windows::Win32::UI::WindowsAndMessaging::HICON,
}

impl Tray {
    fn new(ctx: &egui::Context, main: HWND) -> Option<Self> {
        use windows::core::w;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::Shell as sh;
        use windows::Win32::UI::WindowsAndMessaging as wm;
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
        // иконка: пишем icon.ico в профиль и просим у Windows HICON
        let icon = {
            let mut ic = None;
            if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).map(|p| p.join("clover")) {
                let _ = std::fs::create_dir_all(&dir);
                let path = dir.join("icon.ico");
                if std::fs::write(&path, ICON_ICO).is_ok() {
                    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                    if let Ok(h) = unsafe {
                        wm::LoadImageW(Some(hinstance), windows::core::PCWSTR(wide.as_ptr()), wm::IMAGE_ICON, 64, 64, wm::LR_LOADFROMFILE)
                    } {
                        ic = Some(wm::HICON(h.0));
                    }
                }
            }
            ic.unwrap_or_else(|| unsafe { wm::LoadIconW(None, wm::IDI_APPLICATION).unwrap_or_default() })
        };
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
        let ok = unsafe { sh::Shell_NotifyIconW(sh::NIM_ADD, &nid) }.as_bool();
        if ok {
            TRAY_ICON.store(icon.0 as isize, Ordering::Relaxed);
        }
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
        Some(Self { hwnd, icon })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        use windows::Win32::UI::Shell as sh;
        use windows::Win32::UI::WindowsAndMessaging as wm;
        let nid = sh::NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<sh::NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        unsafe {
            let _ = sh::Shell_NotifyIconW(sh::NIM_DELETE, &nid);
            let _ = wm::DestroyIcon(self.icon);
            let _ = wm::DestroyWindow(self.hwnd);
        }
    }
}

/// Порт и пароль-ключ живого движка из clover.toml рядом с окном (или выше по дереву).
fn read_clover_toml() -> Option<(u16, String)> {
    let q = |v: &str| -> Option<String> {
        let a = v.find('"')?;
        let b = v[a + 1..].find('"')?;
        Some(v[a + 1..a + 1 + b].to_string())
    };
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
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        let (mut port, mut pw) = (None, None);
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "port" => port = v.trim().parse::<u16>().ok(),
                "password" => pw = q(v),
                _ => {}
            }
        }
        if let Some(port) = port {
            return Some((port, pw.unwrap_or_default()));
        }
    }
    None
}

const ICON64: &[u8] = include_bytes!("../assets/icon64.rgba");
const ICON128: &[u8] = include_bytes!("../assets/icon128.rgba");
const CARD_FONT: f32 = 13.0;
const CARD_LH: f32 = 18.0;
const CARD_CH: f32 = 26.0;
const CARD_ROWS: usize = 9;
const DOTS: [&str; 4] = ["·", "∙", "•", "●"];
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
    s.chars().flat_map(|ch| [ch, ' ']).collect::<String>().trim_end().to_string()
}

static ALPHA_F: AtomicU32 = AtomicU32::new(0x3F4CCCCD); // 0.80 — базовая прозрачность фона

fn bg(a: f32) -> Color32 {
    let base = f32::from_bits(ALPHA_F.load(Ordering::Relaxed));
    let v = a * base / 0.80;
    Color32::from_rgba_unmultiplied(8, 10, 15, (v.clamp(0.0, 1.0) * 255.0) as u8)
}

// системный VPN: ищем поднятый туннельный адаптер (wintun/wireguard/openvpn/tap/...)
fn sys_vpn() -> Option<String> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut sz: u32 = 16 * 1024;
        let mut buf: Vec<u8> = Vec::new();
        for _ in 0..3 {
            buf.resize(sz as usize, 0);
            let r = GetAdaptersAddresses(0, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut sz);
            if r == 0 {
                break;
            }
            if sz <= buf.len() as u32 {
                return None;
            }
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = &*p;
            let friendly = a.FriendlyName.to_string().unwrap_or_default();
            let desc = a.Description.to_string().unwrap_or_default().to_lowercase();
            let tunnel = a.IfType == 131
                || ["vpn", "tunnel", "wintun", "wireguard", "openvpn", "tap-", "warp", "tailscale", "outline"]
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
}

fn state_path() -> std::path::PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    std::path::Path::new(&base).join("clover").join("window.json")
}

fn load_state() -> Persist {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(p: &Persist) {
    let path = state_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string_pretty(p) {
        let _ = std::fs::write(path, s);
    }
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
        Pos2::new((MARGIN + AXIS.x - self.bx) * self.k, (MARGIN + AXIS.y - self.by) * self.k)
    }

    fn s(&self, v: f32) -> f32 {
        v * self.k
    }
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    Main,
    Acc,
    Net,
}

#[derive(Clone)]
struct Acc {
    name: String,
    email: String,
    plan: &'static str,
    until: &'static str,
    checked: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum EditKind {
    AccAdd,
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

struct Site {
    on: bool,
    ms: f32,
    tok: &'static str,
    share: u32,
    rps: u32,
    hist: [u8; 9],
    busy_until: Option<f64>,
    view: View,
    accs: Vec<Acc>,
    acc: usize,
    /// Сеть и kill-switch — свои у каждого лепестка.
    net_sys: bool,
    vpn_srv: usize,
    vpn_on: bool,
    kill: bool,
    login: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Toggle(usize),
    Ping(usize),
    Share(usize),
    View(usize, View),
    AccSel(usize, usize),
    AccDel(usize),
    DelYes,
    DelNo,
    AccCheck(usize),
    AccGrab(usize),
    ServerSel(usize, usize),
    NetMode(usize),
    NetToggle(usize),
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
    Close,
    TopMost,
    ResetZoom,
    Contour,
}

struct Clover {
    sites: Vec<Site>,
    hits: Vec<(Rect, Act)>,
    fills: Vec<Fill>,
    hwnd: Option<HWND>,
    rng: u64,
    scale: f32,
    cfg_open: bool,
    topmost: bool,
    _tray: Option<Tray>,
    last: Persist,
    saved_at: f64,
    drag_anchor: Option<Vec2>,
    rebase_drag: bool,
    scale_target: f32,
    prev_t: f64,
    vpn: bool,
    net_sys: bool,
    kill: bool,
    sys_vpn: Option<String>,
    sys_t: f64,
    servers: Vec<String>,
    server: usize,
    edit: Option<Edit>,
    del_confirm: Option<(usize, usize)>,
    shown: bool,
    alpha: f32,
    gap: f32,
    anim: u8,
    contour: u8,
    api: String,
    api_key: String,
    slider_drag: Option<u8>,
    slider_used: bool,
    login_wait: Option<(usize, f64)>,
    slider_rects: Vec<(Rect, u8)>,
    line_map: Vec<std::collections::HashMap<(u16, u16), char>>,
    copied: Option<(u8, f64)>,
    filled_region: Option<(u32, bool, u32)>,
    fitted: bool,
    /// сколько кадров подряд дорисовать после старта/показа (гасит белый первый кадр)
    warm: u8,
    was_visible: bool,
}

fn tw(p: &egui::Painter, text: &str, font: &FontId) -> f32 {
    p.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE).size().x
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
        if x > 0 { dirs[0] = true; }
        if x < 0 { dirs[1] = true; }
        if y > 0 { dirs[2] = true; }
        if y < 0 { dirs[3] = true; }
    }
    match dirs {
        [true, false, true, false] => '┌',
        [false, true, true, false] => '┐',
        [true, false, false, true] => '└',
        [false, true, false, true] => '┘',
        _ => {
            if a.0 == 0 || a.1 == 0 || b.0 == 0 || b.1 == 0 { '+' } else if a.0 * a.1 > 0 || b.0 * b.1 > 0 { '\\' } else { '/' }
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

fn make_fill(ctx: &egui::Context, meta: &data::Petal) -> Fill {
    let n = meta.path.len();
    let poly = petal_poly(meta, 5.0);
    let (mut mx, mut my) = (0.0f32, 0.0f32);
    for p in &poly {
        mx += p[0];
        my += p[1];
    }
    mx /= n as f32;
    my /= n as f32;
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in &poly {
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
    let tex = ctx.load_texture(format!("fill-{}", meta.name), img, egui::TextureOptions::LINEAR);
    Fill { tex, x0, y0, x1, y1 }
}

impl Clover {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut hwnd = None;
        if let Ok(h) = cc.window_handle()
            && let RawWindowHandle::Win32(w) = h.as_raw()
        {
            let h = HWND(w.hwnd.get() as *mut core::ffi::c_void);
            hwnd = Some(h);
            unsafe {
                // без фоновой кисти: Windows не заливает окно белым до первого кадра
                SetClassLongPtrW(h, GCLP_HBRBACKGROUND, 0);
                // окно живёт в трее — кнопки на панели задач быть не должно
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                SetWindowLongPtrW(h, GWL_EXSTYLE, (ex | WS_EX_TOOLWINDOW.0 as isize) & !(WS_EX_APPWINDOW.0 as isize));
            }
            if let Some(win) = cc.winit_window() {
                win.set_undecorated_shadow(false);
                unsafe {
                    let _ = SetWindowPos(
                        h, None, 0, 0, 0, 0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                }
            }
        }

        // Свой трей: Shell_NotifyIconW на скрытом окне. Левая кнопка открывает
        // окно, правая — меню; за такую развязку tray_icon не умеет.
        let tray = hwnd.and_then(|h| Tray::new(&cc.egui_ctx, h));

        let st = load_state();
        let sc = st.scale.unwrap_or(1.0).clamp(0.55, 2.6);
        let mut alpha = st.alpha.unwrap_or(0.80).clamp(0.4, 0.95);
        let mut gap = st.gap.unwrap_or(1.0).clamp(GAP_MIN, GAP_MAX);
        let mut anim = st.anim.unwrap_or(0).min(ANIM_NONE);
        let mut contour = st.contour.unwrap_or(0).min(CONTOUR_NAMES.len() as u8 - 1);
        let mut api = st.api.clone().unwrap_or_else(|| "https://api.clover.local/v1".to_string());
        let mut api_key = String::new();
        if let Some((port, pw)) = read_clover_toml() {
            api = format!("http://127.0.0.1:{port}/v1");
            api_key = pw;
        }
        // отладочный запуск вида: CLOVER_UI="cfg=1,gap=1.08,alpha=0.55,anim=1"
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
        let fills = data::PETALS.iter().map(|p| make_fill(&cc.egui_ctx, p)).collect();
        let sites = data::PETALS
            .iter()
            .map(|p| {
                let a = |name: &str, email: &str, plan: &'static str, until: &'static str| Acc {
                    name: name.to_string(),
                    email: email.to_string(),
                    plan,
                    until,
                    checked: true,
                };
                let accs = match p.name {
                    "gpt" => vec![
                        a("main", "max.main@gmail.com", "plus", "12.01.27"),
                        a("work", "max@studio.ru", "api", "01.03.27"),
                    ],
                    "claude" => vec![
                        a("main", "max.main@gmail.com", "pro", "03.02.27"),
                        a("team", "max@studio.ru", "team", "19.04.27"),
                    ],
                    "gemini" => vec![
                        a("main", "max.main@gmail.com", "ai pro", "21.05.27"),
                        a("home", "max.home@gmail.com", "free", "—"),
                    ],
                    _ => vec![
                        a("main", "max.main@gmail.com", "super", "08.02.27"),
                        a("x", "max@x.com", "free", "—"),
                    ],
                };
                Site {
                    on: true,
                    ms: p.ms,
                    tok: p.tok,
                    share: p.share,
                    rps: p.rps,
                    hist: p.hist,
                    busy_until: None,
                    view: View::Main,
                    accs,
                    acc: 0,
                    net_sys: true,
                    vpn_srv: 0,
                    vpn_on: false,
                    kill: false,
                    login: false,
                }
            })
            .collect();
        Self {
            sites,
            hits: Vec::new(),
            fills,
            hwnd,
            rng: 0x9E37_79B9_7F4A_7C15,
            scale: sc,
            scale_target: sc,
            prev_t: 0.0,
            vpn: false,
            net_sys: true,
            kill: false,
            sys_vpn: None,
            sys_t: -10.0,
            servers: vec![
                "de1.clover.net:443".to_string(),
                "fi2.clover.net:443".to_string(),
                "nl3.clover.net:443".to_string(),
            ],
            server: 0,
            edit: None,
            del_confirm: None,
            shown: false,
            alpha,
            gap,
            anim,
            contour,
            api,
            api_key,
            slider_drag: None,
            slider_used: false,
            login_wait: None,
            slider_rects: Vec::new(),
            line_map: build_line_maps(),
            copied: None,
            cfg_open: cfg_open0,
            topmost: true,
            _tray: tray,
            last: st,
            saved_at: 0.0,
            drag_anchor: None,
            rebase_drag: false,
            filled_region: None,
            fitted: false,
            warm: 8,
            was_visible: false,
        }
    }

    /// Символ контура с учётом выбранного стиля.
    fn contour_glyph(&self, i: usize, r: usize, k: usize, ch: char) -> char {
        match self.contour {
            0 => ch,
            1 => '·',
            2 => self.line_map.get(i).and_then(|m| m.get(&(r as u16, k as u16)).copied()).unwrap_or(ch),
            3 => '█',
            4 => '+',
            5 => '*',
            _ => ch,
        }
    }

    fn finish_edit(&mut self, ed: Edit) {
        let v = ed.buf.trim().to_string();
        if v.is_empty() {
            return;
        }
        match ed.kind {
            EditKind::AccAdd => {
                let name = v.split('@').next().unwrap_or(&v).to_string();
                let s = &mut self.sites[ed.i];
                s.accs.push(Acc { name, email: v, plan: "—", until: "—", checked: false });
                s.acc = s.accs.len() - 1;
            }
            EditKind::AccRename => {
                let s = &mut self.sites[ed.i];
                if let Some(a) = s.accs.get_mut(s.acc) {
                    a.name = v;
                }
            }
            EditKind::Server => {
                self.servers.push(v);
                self.server = self.servers.len() - 1;
                self.net_sys = false;
            }
            EditKind::Api => self.api = v,
            EditKind::ApiKey => self.api_key = v,
        }
    }

    fn rand(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        ((self.rng >> 40) as f32 / 16_777_216.0) - 0.5
    }

    fn hide(&self) {
        if let Some(h) = self.hwnd {
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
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
    fn set_scale(&mut self, ctx: &egui::Context, new: f32) {
        let new = new.clamp(0.55, 2.6);
        let now = stage_size(&petal_deltas(self.gap)) * new;
        self.scale = new;
        let Some(h) = self.hwnd else { return };
        let ppp = ctx.pixels_per_point();
        // центр — из живого окна (GetWindowRect): egui outer_rect приходит на кадр позже,
        // и при зуме окно уползало в сторону
        let mut r = RECT::default();
        if unsafe { GetWindowRect(h, &mut r) }.is_err() {
            return;
        }
        let cxp = (r.left + r.right) as f32 * 0.5;
        let cyp = (r.top + r.bottom) as f32 * 0.5;
        let w = (now.x * ppp).round() as i32;
        let hgt = (now.y * ppp).round() as i32;
        let x = (cxp - w as f32 * 0.5).round() as i32;
        let y = (cyp - hgt as f32 * 0.5).round() as i32;
        unsafe {
            let _ = SetWindowPos(
                h, None, x, y, w, hgt,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING,
            );
        }
    }

    /// Рабочая зона окна: объединение залитых лепестков и переданных прямоугольников
    /// (центральные кнопки, панель настроек). Остальное окно пропускает клики сквозь себя.
    fn apply_region(&self, ctx: &egui::Context, xf: &Xf, rects: &[Rect]) {
        let Some(h) = self.hwnd else { return };
        let ppp = ctx.pixels_per_point();
        unsafe {
            let total = CreateRectRgn(0, 0, 0, 0);
            for (i, meta) in data::PETALS.iter().enumerate() {
                let pts: Vec<POINT> = petal_poly(meta, 5.0) // рабочая область строго по фону лепестка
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
            let _ = SetWindowRgn(h, Some(total), true);
        }
    }

    fn persist(&mut self, ctx: &egui::Context, t: f64) {
        if t - self.saved_at < 0.7 {
            return;
        }
        if let Some(r) = ctx.input(|i| i.viewport().outer_rect) {
            let p = Persist {
                x: Some(r.left()),
                y: Some(r.top()),
                scale: Some(self.scale),
                alpha: Some(self.alpha),
                gap: Some(self.gap),
                anim: Some(self.anim),
                contour: Some(self.contour),
                api: Some(self.api.clone()),
            };
            let changed = self.last.x.map(|x| (x - r.left()).abs() > 1.5).unwrap_or(true)
                || self.last.y.map(|y| (y - r.top()).abs() > 1.5).unwrap_or(true)
                || self.last.scale.map(|s| (s - self.scale).abs() > 0.001).unwrap_or(true)
                || self.last.alpha != p.alpha
                || self.last.gap != p.gap
                || self.last.anim != p.anim
                || self.last.contour != p.contour
                || self.last.api != p.api;
            if changed {
                save_state(&p);
                self.last = p;
                self.saved_at = t;
            }
        }
    }
}

struct NetView<'a> {
    servers: &'a [String],
    sys_name: Option<&'a str>,
}

fn draw_card(
    p: &egui::Painter,
    xf: &Xf,
    i: usize,
    meta: &data::Petal,
    s: &Site,
    cw: f32,
    net: &NetView,
    edit: Option<&Edit>,
    confirm: Option<usize>,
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
    let f_bar = mon(xf.s(11.5));
    let on = s.on;
    let vpn_on = if s.net_sys { net.sys_name.is_some() } else { s.vpn_on };
    let a_text = if on { 1.0 } else { 0.38 };
    let acc = c(meta.color, if on { 1.0 } else { 0.35 });
    let ink = c([0xe6, 0xec, 0xf6], a_text);
    let dim = c([0x4e, 0x58, 0x68], a_text);
    let dim2 = c([0x8a, 0x95, 0xa8], a_text);
    let faint = c([0x33, 0x3d, 0x4b], a_text);

    // подложка строки — только по ширине её содержимого
    let strip = |r: usize, x0: f32, x1: f32| {
        let rect = Rect::from_min_max(Pos2::new(x0 - 2.0, y(r) - 0.5), Pos2::new(x1 + 2.0, y(r) + lh - 2.0));
        p.rect_filled(rect, 3.0, bg(0.86));
    };

    // кнопка [ слово ]: скобки приглушённые, слово цветом; align: 0 — лево, 1 — центр, 2 — право
    let btn = |hits: &mut Vec<(Rect, Act)>, x: f32, row: usize, label: &str, col: Color32, align: i8, act: Act| {
        let txt = format!("[ {} ]", label);
        let wt = tw(p, &txt, &f_lbl);
        let x0 = match align {
            0 => x,
            1 => x - wt * 0.5,
            _ => x - wt,
        };
        let yy = y(row) + xf.s(1.0);
        p.text(Pos2::new(x0, yy), Align2::LEFT_TOP, &txt, f_lbl.clone(), FAINT);
        let wl = tw(p, label, &f_lbl);
        p.text(Pos2::new(x0 + (wt - wl) * 0.5, yy), Align2::LEFT_TOP, label, f_lbl.clone(), col);
        hits.push((Rect::from_min_size(Pos2::new(x0 - 2.0, y(row)), Vec2::new(wt + 4.0, lh)), act));
    };

    // строка «метка слева — точечный лидер — значение справа»
    let line = |r: usize, label: &str, val: &str, col: Color32| {
        strip(r, left, right);
        p.text(Pos2::new(left, y(r) + xf.s(1.0)), Align2::LEFT_TOP, label, f_lbl.clone(), dim);
        p.text(Pos2::new(right, y(r) + xf.s(2.5)), Align2::RIGHT_TOP, val, f_sm.clone(), col);
        let lx0 = left + tw(p, label, &f_lbl) + xf.s(6.0);
        let lx1 = right - tw(p, val, &f_sm) - xf.s(6.0);
        let dw = tw(p, "·", &f_lbl).max(1.0);
        let n = ((lx1 - lx0) / dw) as usize;
        if lx1 > lx0 && n > 0 {
            p.text(Pos2::new(lx0, y(r) + xf.s(1.0)), Align2::LEFT_TOP, "·".repeat(n), f_lbl.clone(), faint);
        }
    };

    // r0: имя слева, справа — статус или название раздела
    let nm = spaced(meta.name);
    strip(0, left, right);
    p.text(Pos2::new(left, y(0) - xf.s(0.5)), Align2::LEFT_TOP, &nm, f_name, acc);
    let (hdr, hcol) = match s.view {
        View::Main => (if on { "● в сети" } else { "○ выкл" }, if on { GREEN } else { DIM }),
        View::Acc => ("аккаунты", dim2),
        View::Net => ("впн · прокси", dim2),
    };
    p.text(Pos2::new(right, y(0) + xf.s(1.5)), Align2::RIGHT_TOP, hdr, f_hdr.clone(), hcol);

    // r1: на главном виде — строка «акк … · впн …», в остальных разделах пунктир
    if s.view == View::Main {
        let an: String = s.accs.get(s.acc).map(|a| a.name.chars().take(10).collect()).unwrap_or_default();
        let vpn_t = if s.net_sys {
            net.sys_name.map(|x| x.chars().take(11).collect::<String>()).unwrap_or_else(|| "—".to_string())
        } else if s.vpn_on {
            net.servers.get(s.vpn_srv).map(|x| x.split(':').next().unwrap_or(x).chars().take(11).collect()).unwrap_or_default()
        } else {
            "выкл".to_string()
        };
        let t1 = format!("акк {}", an);
        let t2 = format!(" · впн {}", vpn_t);
        let w1 = tw(p, &t1, &f_hdr);
        let w2 = tw(p, &t2, &f_hdr);
        let x0 = mid - (w1 + w2) * 0.5;
        p.text(Pos2::new(x0, y(1)), Align2::LEFT_TOP, &t1, f_hdr.clone(), dim2);
        p.text(Pos2::new(x0 + w1, y(1)), Align2::LEFT_TOP, &t2, f_hdr.clone(), if vpn_on { ink } else { dim });
    } else {
        let dots = "· ".repeat(CARD_CH as usize / 2);
        p.text(Pos2::new(mid, y(1)), Align2::CENTER_TOP, dots.trim_end(), f_hdr.clone(), faint);
    }

    match s.view {
        View::Main => {
            // строки метрик: метка слева, точечный лидер, крупное значение + единица справа
            let metric = |r: usize, label: &str, val: &str, unit: &str, col: Color32| {
                strip(r, left, right);
                p.text(Pos2::new(left, y(r) + xf.s(1.0)), Align2::LEFT_TOP, label, f_lbl.clone(), dim);
                let wv = tw(p, val, &f_big);
                let wu = tw(p, unit, &f_sm);
                let vx = right - wu;
                p.text(Pos2::new(vx, y(r) - xf.s(1.5)), Align2::RIGHT_TOP, val, f_big.clone(), col);
                if !unit.is_empty() {
                    p.text(Pos2::new(right, y(r) + xf.s(4.5)), Align2::RIGHT_TOP, unit, f_sm.clone(), dim2);
                }
                let lx0 = left + tw(p, label, &f_lbl) + xf.s(6.0);
                let lx1 = vx - wv - xf.s(6.0);
                let dw = tw(p, "·", &f_lbl).max(1.0);
                let n = ((lx1 - lx0) / dw) as usize;
                if lx1 > lx0 && n > 0 {
                    p.text(Pos2::new(lx0, y(r) + xf.s(1.0)), Align2::LEFT_TOP, "·".repeat(n), f_lbl.clone(), faint);
                }
            };

            let lat_col = if !on { dim2 } else if s.ms < 420.0 { GREEN } else if s.ms < 480.0 { AMBER } else { RED };
            metric(2, "отклик", &format!("{}", s.ms.round() as i32), "мс", lat_col);
            metric(3, "выдача", s.tok, "т/с", ink);
            metric(4, "запросы", &format!("{}", s.rps), "/с", ink);

            // r5: доля — метка, лидер, крупный процент, сегментная шкала у правого края
            strip(5, left, right);
            p.text(Pos2::new(left, y(5) + xf.s(1.0)), Align2::LEFT_TOP, "доля", f_lbl.clone(), dim);
            let n = ((s.share as f32 / 20.0).round() as usize).clamp(1, 5);
            let adv_bar = tw(p, "M", &f_bar).max(1.0);
            let bar_w = adv_bar * 7.0;
            let bx = right - bar_w;
            let bar_y = y(5) + xf.s(2.0);
            p.text(Pos2::new(bx, bar_y), Align2::LEFT_TOP, "[", f_bar.clone(), FAINT);
            p.text(Pos2::new(bx + adv_bar, bar_y), Align2::LEFT_TOP, "●".repeat(n), f_bar.clone(), acc);
            p.text(Pos2::new(bx + adv_bar * (1.0 + n as f32), bar_y), Align2::LEFT_TOP, "·".repeat(5 - n), f_bar.clone(), faint);
            p.text(Pos2::new(bx + adv_bar * 6.0, bar_y), Align2::LEFT_TOP, "]", f_bar, FAINT);
            hits.push((Rect::from_min_size(Pos2::new(bx - xf.s(4.0), y(5)), Vec2::new(bar_w + xf.s(8.0), lh)), Act::Share(i)));
            let pct = format!("{}%", s.share);
            let wpct = tw(p, &pct, &f_big);
            let px = bx - xf.s(6.0);
            p.text(Pos2::new(px, y(5) - xf.s(1.5)), Align2::RIGHT_TOP, &pct, f_big.clone(), ink);
            let lx0 = left + tw(p, "доля", &f_lbl) + xf.s(6.0);
            let lx1 = px - wpct - xf.s(6.0);
            let dw = tw(p, "·", &f_lbl).max(1.0);
            let nn = ((lx1 - lx0) / dw) as usize;
            if lx1 > lx0 && nn > 0 {
                p.text(Pos2::new(lx0, y(5) + xf.s(1.0)), Align2::LEFT_TOP, "·".repeat(nn), f_lbl.clone(), faint);
            }

            // r6: пульс — точка-график по центру
            let step = cell * 1.5;
            let hist_w = (s.hist.len() - 1) as f32 * step + cell;
            let hx0 = mid - hist_w / 2.0;
            strip(6, hx0, hx0 + hist_w);
            for (k, v) in s.hist.iter().enumerate() {
                let idx = ((*v).saturating_sub(2)).min(3) as usize;
                p.text(Pos2::new(hx0 + k as f32 * step, y(6) + xf.s(1.0)), Align2::LEFT_TOP, DOTS[idx], mon(xf.s(12.0)),
                    c(meta.color, [0.3, 0.5, 0.75, 1.0][idx] * a_text));
            }

            // r7: [ вкл/выкл ] слева, [ пинг ] справа
            let busy = s.busy_until.is_some();
            btn(hits, left, 7, if on { "вкл" } else { "выкл" }, if on { GREEN } else { DIM2 }, 0, Act::Toggle(i));
            btn(hits, right, 7, if busy { "···" } else { "пинг" }, if busy { AMBER } else if on { DIM2 } else { DIM }, 2, Act::Ping(i));

            // r8: [ аккаунт ] слева, [ впн ] справа
            btn(hits, left, 8, "аккаунт", DIM2, 0, Act::View(i, View::Acc));
            btn(hits, right, 8, "впн", if vpn_on { GREEN } else { DIM2 }, 2, Act::View(i, View::Net));
        }
        View::Acc => {
            let start = if s.acc >= 3 { s.acc - 2 } else { 0 };
            for k in 0..3 {
                let idx = start + k;
                if idx >= s.accs.len() {
                    break;
                }
                let row = 2 + k;
                strip(row, left, right);
                let sel = idx == s.acc;
                let (rk, rc) = if sel { ("●", acc) } else { ("○", dim2) };
                p.text(Pos2::new(left, y(row) + xf.s(1.0)), Align2::LEFT_TOP, rk, f_lbl.clone(), rc);
                let nm: String = s.accs[idx].name.chars().take(16).collect();
                p.text(Pos2::new(left + cell, y(row) + xf.s(1.0)), Align2::LEFT_TOP, nm, f_lbl.clone(), if sel { ink } else { dim2 });
                p.text(Pos2::new(right, y(row) + xf.s(2.5)), Align2::RIGHT_TOP, s.accs[idx].plan, f_sm.clone(), if sel { dim2 } else { faint });
                hits.push((Rect::from_min_size(Pos2::new(left - 2.0, y(row)), Vec2::new(w + 4.0, lh)), Act::AccSel(i, idx)));
            }
            if let Some(a) = s.accs.get(s.acc) {
                let email: String = a.email.chars().take(20).collect();
                line(5, "почта", &email, ink);
                let sub = if !a.checked {
                    "не проверен".to_string()
                } else if a.until == "—" {
                    format!("{} ок", a.plan)
                } else {
                    format!("{} · {} ок", a.plan, a.until)
                };
                line(6, "подписка", &sub, if a.checked { ink } else { dim2 });
            }
            let editing = edit.filter(|e| e.i == i && matches!(e.kind, EditKind::AccAdd | EditKind::AccRename));
            if let Some(e) = editing {
                strip(7, left, right);
                let txt = match e.kind {
                    EditKind::AccRename => format!("имя: {}_", e.buf),
                    _ => format!("почта: {}_", e.buf),
                };
                p.text(Pos2::new(left, y(7) + xf.s(1.0)), Align2::LEFT_TOP, txt, f_lbl.clone(), ink);
                btn(hits, left, 8, "ок", GREEN, 0, Act::EditOk);
                btn(hits, right, 8, "отмена", DIM2, 2, Act::EditCancel);
            } else if let Some(k) = confirm {
                strip(7, left, right);
                let nm: String = s.accs.get(k).map(|a| a.name.chars().take(10).collect()).unwrap_or_default();
                p.text(Pos2::new(left, y(7) + xf.s(1.0)), Align2::LEFT_TOP, format!("удалить {}?", nm), f_lbl.clone(), ink);
                btn(hits, left, 8, "да", RED, 0, Act::DelYes);
                btn(hits, right, 8, "нет", DIM2, 2, Act::DelNo);
            } else {
                if s.login {
                    btn(hits, left, 7, "забрать аккаунт", GREEN, 0, Act::AccGrab(i));
                } else {
                    btn(hits, left, 7, "+ акк", DIM2, 0, Act::AccGrab(i));
                }
                btn(hits, mid, 7, "имя", DIM2, 1, Act::EditStart(i, EditKind::AccRename));
                btn(hits, right, 7, "×", RED, 2, Act::AccDel(i));
                btn(hits, left, 8, "проверить", DIM2, 0, Act::AccCheck(i));
                btn(hits, right, 8, "назад", DIM2, 2, Act::View(i, View::Main));
            }
        }
        View::Net => {
            // r2: режим — системный впн (только определяется) или свой сервер
            strip(2, left, right);
            p.text(Pos2::new(left, y(2) + xf.s(1.0)), Align2::LEFT_TOP, "режим", f_lbl.clone(), dim);
            btn(hits, right, 2, if s.net_sys { "системный" } else { "сервер" }, ink, 2, Act::NetMode(i));

            // r3: системный — состояние определяется само; свой сервер — подключение вкл/выкл
            if s.net_sys {
                line(3, "системный vpn", net.sys_name.unwrap_or("не найден"), if net.sys_name.is_some() { ink } else { dim2 });
            } else {
                strip(3, left, right);
                p.text(Pos2::new(left, y(3) + xf.s(1.0)), Align2::LEFT_TOP, "подключение", f_lbl.clone(), dim);
                btn(hits, right, 3, if s.vpn_on { "вкл" } else { "выкл" }, if s.vpn_on { GREEN } else { DIM2 }, 2, Act::NetToggle(i));
            }

            // r4: kill-switch
            strip(4, left, right);
            p.text(Pos2::new(left, y(4) + xf.s(1.0)), Align2::LEFT_TOP, "kill-switch", f_lbl.clone(), dim);
            btn(hits, right, 4, if s.kill { "вкл" } else { "выкл" }, if s.kill { GREEN } else { DIM2 }, 2, Act::KillSwitch(i));

            if s.net_sys {
                p.text(Pos2::new(mid, y(6)), Align2::CENTER_TOP, "определяется автоматически", f_sm.clone(), faint);
                btn(hits, right, 8, "назад", DIM2, 2, Act::View(i, View::Main));
            } else {
                let cur: String = net.servers.get(s.vpn_srv).map(|x| x.chars().take(18).collect()).unwrap_or_default();
                line(5, "сервер", &cur, if s.vpn_on { ink } else { dim2 });
                let editing = edit.filter(|e| e.i == i && e.kind == EditKind::Server);
                let nrows = if editing.is_some() { 1 } else { 2 };
                let start = if s.vpn_srv >= 2 { s.vpn_srv - 1 } else { 0 };
                for k in 0..nrows {
                    let idx = start + k;
                    if idx >= net.servers.len() {
                        break;
                    }
                    let row = 6 + k;
                    strip(row, left, right);
                    let sel = idx == s.vpn_srv;
                    let (rk, rc) = if sel { ("●", acc) } else { ("○", dim2) };
                    p.text(Pos2::new(left, y(row) + xf.s(1.0)), Align2::LEFT_TOP, rk, f_lbl.clone(), rc);
                    let nm: String = net.servers[idx].chars().take(20).collect();
                    p.text(Pos2::new(left + cell, y(row) + xf.s(1.0)), Align2::LEFT_TOP, nm, f_lbl.clone(), if sel { ink } else { dim2 });
                    hits.push((Rect::from_min_size(Pos2::new(left - 2.0, y(row)), Vec2::new(w + 4.0, lh)), Act::ServerSel(i, idx)));
                }
                if let Some(e) = editing {
                    strip(7, left, right);
                    let txt = format!("адрес: {}_", e.buf);
                    p.text(Pos2::new(left, y(7) + xf.s(1.0)), Align2::LEFT_TOP, txt, f_lbl.clone(), ink);
                    btn(hits, left, 8, "ок", GREEN, 0, Act::EditOk);
                    btn(hits, right, 8, "отмена", DIM2, 2, Act::EditCancel);
                } else {
                    btn(hits, left, 8, "+ сервер", DIM2, 0, Act::EditStart(i, EditKind::Server));
                    btn(hits, right, 8, "назад", DIM2, 2, Act::View(i, View::Main));
                }
            }
        }
    }
}

impl eframe::App for Clover {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let Some(hwnd) = self.hwnd else { return };
        if unsafe { !IsWindowVisible(hwnd).as_bool() } {
            self.was_visible = false;
            return; // скрыто в трей — кадры не нужны
        }
        let ctx = ui.ctx().clone();
        // после старта и после показа из трея рисуем несколько кадров подряд:
        // первый кадр после показа окно может отдать белым, пока не придёт раскраска
        if !self.was_visible {
            self.was_visible = true;
            self.warm = 8;
        }
        if SHOW_PING.swap(false, Ordering::Relaxed) {
            self.warm = 8;
        }
        if self.warm > 0 {
            self.warm -= 1;
            ctx.request_repaint();
        }
        let t = ctx.input(|i| i.time);
        let dt = (t - self.prev_t).clamp(0.0, 0.1) as f32;
        self.prev_t = t;
        // ждём вход в браузере: раз в ~1.2 с пробуем сами забрать аккаунт
        if let Some((i, at)) = self.login_wait {
            if t - at > 1.2 {
                self.login_wait = Some((i, t));
                let port = read_clover_toml().map(|(p, _)| p).unwrap_or(8484);
                if grab_account_from_browser(i, port).is_ok() {
                    self.login_wait = None;
                    self.sites[i].login = false;
                    self.sites[i].accs.push(Acc { name: "новый".into(), email: "…".into(), plan: "—", until: "—", checked: false });
                }
            }
        }
        if t - self.sys_t > 1.5 {
            self.sys_t = t;
            self.sys_vpn = sys_vpn();
        }
        ALPHA_F.store(self.alpha.to_bits(), Ordering::Relaxed);
        let mut zooming = (self.scale_target - self.scale).abs() > 0.0008;
        let busy_any = self.sites.iter().any(|s| s.busy_until.is_some());
        let animating = self.anim != ANIM_NONE && self.sites.iter().any(|s| s.on);
        // Кадры только когда они что-то меняют: ввод, зум, правка, пинг или включённая
        // анимация. Без анимации окно в простое не перерисовывается вообще — 0% CPU.
        if ctx.input(|i| i.pointer.any_down()) || zooming || self.edit.is_some() || busy_any {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        } else if animating {
            ctx.request_repaint_after(std::time::Duration::from_millis(50)); // 20 fps, мягкая волна
        } else if self.login_wait.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(700)); // ждём вход в браузере
        }

        // первый кадр: окно влезает в экран и встаёт по центру
        if !self.fitted
            && let Some(m) = ctx.input(|i| i.viewport().monitor_size)
        {
            self.fitted = true;
            let fit = self.fit(&ctx);
            if self.scale > fit {
                self.scale_target = fit;
                self.set_scale(&ctx, fit);
            }
            if self.last.x.is_none() || self.last.y.is_none() {
                let sz = stage_size(&petal_deltas(self.gap)) * self.scale;
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(
                    (m.x - sz.x) * 0.5,
                    (m.y - sz.y) * 0.5,
                )));
            }
        }

        // плавный зум: масштаб догоняет цель экспоненциально, всегда вокруг центра окна
        if zooming && dt > 0.0 {
            let k = 1.0 - (-dt * 12.0).exp();
            self.set_scale(&ctx, self.scale + (self.scale_target - self.scale) * k);
            self.rebase_drag = true;
        }
        zooming = (self.scale_target - self.scale).abs() > 0.0008;

        // ── ввод логина / адреса узла ────────────────────────
        let mut esc_edit = false;
        if let Some(ed) = self.edit.as_mut() {
            esc_edit = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            let commit = ctx.input(|i| i.key_pressed(egui::Key::Enter));
            ctx.input(|i| {
                for e in &i.events {
                    match e {
                        egui::Event::Text(s) => {
                            let lim = if matches!(ed.kind, EditKind::Api | EditKind::ApiKey) { 64 } else { 18 };
                            for ch in s.chars() {
                                if !ch.is_control() && ed.buf.chars().count() < lim {
                                    ed.buf.push(ch);
                                }
                            }
                        }
                        egui::Event::Key { key: egui::Key::Backspace, pressed: true, .. } => {
                            ed.buf.pop();
                        }
                        _ => {}
                    }
                }
            });
            if esc_edit {
                self.edit = None;
            } else if commit && let Some(ed) = self.edit.take() {
                self.finish_edit(ed);
            }
        }

        // ── закрытие: Esc, правая кнопка ─────────────────────
        let right_click = ctx.input(|i| i.pointer.secondary_clicked());
        if (ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !esc_edit) || right_click {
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
                let j = self.rand() * 70.0;
                let s = &mut self.sites[i];
                s.ms = (s.ms + j).clamp(180.0, 900.0);
                let last = (2.0 + s.ms / 100.0).min(9.0) as u8;
                s.hist = [s.hist[1], s.hist[2], s.hist[3], s.hist[4], s.hist[5], s.hist[6], s.hist[7], s.hist[8], last];
                s.busy_until = None;
            }
        }

        let pd = petal_deltas(self.gap);
        let (bx, by, _, _) = stage_bbox(&pd);
        let xf = Xf { bx, by, k: self.scale, d: pd };

        let cell = data::STAGE / data::COLS as f32;
        let lh = data::STAGE / data::ROWS as f32;
        let p = ui.painter().clone();
        let adv10 = p.layout_no_wrap("M".to_owned(), mon(10.0), Color32::WHITE).size().x;
        let cont_sz = xf.s(10.0 * cell * 1.16 / adv10.max(0.001));
        let cw = p.layout_no_wrap("M".to_owned(), mon(CARD_FONT), Color32::WHITE).size().x;
        let cont_font = mon(cont_sz);
        let mut heat = vec![0f32; data::COLS * data::ROWS];
        let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));

        // ── лепестки: заливка внутри контура + светящиеся символы контура ──
        for (i, meta) in data::PETALS.iter().enumerate() {
            let s = &self.sites[i];
            let f = &self.fills[i];
            let fill_rect = Rect::from_min_max(xf.p(i, f.x0, f.y0), xf.p(i, f.x1, f.y1));
            p.image(f.tex.id(), fill_rect, uv, bg(0.80));
            let n = meta.path.len() as f32;
            if s.on && self.anim != ANIM_NONE {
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
                                heat[row as usize * data::COLS + col as usize] = u * u * (3.0 - 2.0 * u);
                            }
                        }
                    }
                    1 => {
                        // пульс: мягкая синусоида бежит по контуру
                        for (j, &(col, row)) in meta.path.iter().enumerate() {
                            let ph = std::f64::consts::TAU * (t / 1.4 + i as f64 * 0.13) - j as f64 * 0.05;
                            let u = (0.5 + 0.5 * ph.sin()) as f32;
                            heat[row as usize * data::COLS + col as usize] = u * u * (3.0 - 2.0 * u);
                        }
                    }
                    2 => {
                        // искры: только мерцание отдельных символов (tw ниже)
                    }
                    3 => {
                        // дождь: полоса яркости идёт сверху вниз
                        for &(col, row) in meta.path.iter() {
                            let ph = (t * 0.85 + i as f64 * 0.19 - row as f64 * 0.045).rem_euclid(1.0) as f32;
                            let d = ph.min(1.0 - ph);
                            let u = 1.0 - (d / 0.16).min(1.0);
                            heat[row as usize * data::COLS + col as usize] = u * u * (3.0 - 2.0 * u);
                        }
                    }
                    _ => {}
                }
            }
            let breath = if s.on && self.anim != ANIM_NONE {
                (0.5 - 0.5 * (std::f64::consts::TAU * (t / 5.5 + i as f64 * 0.21)).cos()) as f32
            } else {
                0.0
            };
            for (r, line) in meta.rows.split('\n').enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                for (k, ch) in line.chars().enumerate() {
                    if ch == ' ' {
                        continue;
                    }
                    let tw = if self.anim == 0 || self.anim == 2 {
                        let (spd, pw, amp) = if self.anim == 2 { (2.1f32, 7.0f32, 0.6f32) } else { (1.7, 12.0, 0.35) };
                        ((t as f32 * spd + k as f32 * 3.7 + r as f32 * 5.3 + i as f32 * 11.0).sin().max(0.0)).powf(pw) * amp
                    } else {
                        0.0
                    };
                    let h = (heat[r * data::COLS + k] + tw * (1.0 - heat[r * data::COLS + k])).min(1.0);
                    // выключенный лист рисуется серым, без анимации
                    let (base, a, bright) = if s.on {
                        (meta.color, 0.68 + 0.08 * breath + 0.22 * h, 0.92 + 0.10 * breath + 0.30 * h)
                    } else {
                        ([112u8, 118, 128], 0.55, 0.80)
                    };
                    let mut rgb = [0u8; 3];
                    for q in 0..3 {
                        rgb[q] = (base[q] as f32 * bright).min(255.0) as u8;
                    }
                    let gch = self.contour_glyph(i, r, k, ch);
                    let pos = xf.p(i, k as f32 * cell, r as f32 * lh);
                    if h > 0.10 {
                        // лёгкое свечение вокруг подсвеченных символов (только в цвете листа)
                        let g = xf.s(1.2);
                        let ga = 0.04 + 0.08 * h;
                        for (ox, oy) in [(g, 0.0), (0.0, g)] {
                            p.text(Pos2::new(pos.x + ox, pos.y + oy), Align2::LEFT_TOP, gch.to_string(), cont_font.clone(), c(rgb, ga));
                        }
                    }
                    p.text(pos, Align2::LEFT_TOP, gch.to_string(), cont_font.clone(), c(rgb, a));
                }
            }
        }

        let mut hits: Vec<(Rect, Act)> = Vec::new();
        let net = NetView {
            servers: &self.servers,
            sys_name: self.sys_vpn.as_deref(),
        };
        for (i, meta) in data::PETALS.iter().enumerate() {
            let conf = self.del_confirm.and_then(|(ci, ca)| (ci == i).then_some(ca));
            draw_card(&p, &xf, i, meta, &self.sites[i], cw, &net, self.edit.as_ref(), conf, &mut hits);
        }

        // ── центр клевера: кнопки ────────────────────────────
        let cc = xf.center();
        let cw12 = xf.s(cw);
        let row_h = xf.s(CARD_LH);
        let fs11 = mon(xf.s(11.5));
        let set_txt = "[set]";
        let ref_txt = "[обн]";
        let ws = tw(&p, set_txt, &fs11);
        let wr = tw(&p, ref_txt, &fs11);
        let colw = ws.max(wr);
        let back = Rect::from_center_size(cc, Vec2::new(colw + cw12 * 2.0, row_h * 2.4));
        p.rect_filled(back, xf.s(5.0), bg(0.86));
        let p1 = Pos2::new(cc.x - ws / 2.0, cc.y - row_h * 1.0);
        let p2 = Pos2::new(cc.x - wr / 2.0, cc.y + row_h * 0.12);
        p.text(p1, Align2::LEFT_TOP, set_txt, fs11.clone(), DIM2);
        let ref_col = if HAS_UPDATE.load(Ordering::Relaxed) { GREEN } else { DIM2 };
        p.text(p2, Align2::LEFT_TOP, ref_txt, fs11.clone(), ref_col);
        hits.push((Rect::from_min_size(p1, Vec2::new(ws, row_h)), Act::Cfg));
        hits.push((Rect::from_min_size(p2, Vec2::new(wr, row_h)), Act::Refresh));

        // ── настройки ────────────────────────────────────────
        let mut solid = vec![back];
        self.slider_rects.clear();
        if self.cfg_open {
            let pw = cw12 * 34.0;
            let rh = row_h * 0.95;
            let ph = rh * 12.2;
            let pan = Rect::from_min_size(Pos2::new(cc.x - pw / 2.0, cc.y + row_h * 0.95), Vec2::new(pw, ph));
            solid.push(pan);
            p.rect_filled(pan, xf.s(7.0), bg(0.92));
            let f = mon(xf.s(11.0));
            let f_s = mon(xf.s(9.5));
            let xl = pan.left() + cw12 * 1.4;
            let xr = pan.right() - cw12 * 1.4;
            let mut phits: Vec<(Rect, Act)> = Vec::new();
            p.text(Pos2::new(pan.center().x, pan.top() + rh * 0.25), Align2::CENTER_TOP, "settings", f.clone(), DIM);
            let anim_s = ANIM_NAMES[(self.anim as usize).min(ANIM_NAMES.len() - 1)];
            let tc = ctx.input(|i| i.time);
            if self.copied.map(|c| tc > c.1).unwrap_or(false) {
                self.copied = None;
            }
            let cp = self.copied.map(|c| c.0);
            let editing_cfg = self.edit.as_ref().filter(|e| matches!(e.kind, EditKind::Api | EditKind::ApiKey | EditKind::Server));
            let rows: [(&str, String, Color32, Act); 9] = [
                ("always on top", if self.topmost { "[ on ]".into() } else { "[ off ]".into() }, if self.topmost { GREEN } else { DIM }, Act::TopMost),
                ("размер окна", format!("{:.2}×", self.scale), DIM2, Act::ResetZoom),
                ("фон · прозрачность", format!("{}%", (self.alpha * 100.0).round() as i32), DIM2, Act::Alpha),
                ("расстояние", format!("{:.2}", self.gap), DIM2, Act::Gap),
                ("анимация", anim_s.to_string(), DIM2, Act::Anim),
                ("контур", CONTOUR_NAMES[(self.contour as usize).min(CONTOUR_NAMES.len() - 1)].to_string(), DIM2, Act::Contour),
                ("api · адрес", if cp == Some(0) { "скопировано".into() } else if self.api.chars().count() > 20 { format!("{}…", self.api.chars().take(19).collect::<String>()) } else { self.api.clone() }, if cp == Some(0) { GREEN } else { DIM2 }, Act::CopyApi),
                ("api · ключ", if cp == Some(1) { "скопировано".into() } else if self.api_key.is_empty() { "—".into() } else if self.api_key.chars().count() > 20 { format!("{}…", self.api_key.chars().take(19).collect::<String>()) } else { self.api_key.clone() }, if cp == Some(1) { GREEN } else { DIM2 }, Act::CopyKey),
                ("добавить сервер", "[ + ]".to_string(), DIM2, Act::EditStart(0, EditKind::Server)),
            ];
            for (k, (label, val, col, act)) in rows.iter().enumerate() {
                let y = pan.top() + rh * (0.95 + k as f32 * 0.95);
                let rr = Rect::from_min_size(Pos2::new(xl, y), Vec2::new(xr - xl, rh * 0.95));
                let edit_here = editing_cfg.and_then(|ed| match ed.kind {
                    EditKind::Api if k == 6 => Some(("адрес", ed)),
                    EditKind::ApiKey if k == 7 => Some(("ключ", ed)),
                    EditKind::Server if k == 8 => Some(("сервер", ed)),
                    _ => None,
                });
                if let Some((lbl, ed)) = edit_here {
                    let txt = format!("{}: {}_", lbl, ed.buf);
                    p.text(Pos2::new(xl, y), Align2::LEFT_TOP, txt, f.clone(), Color32::from_rgb(0xe6, 0xec, 0xf6));
                    continue;
                }
                p.text(Pos2::new(xl, y), Align2::LEFT_TOP, *label, f.clone(), DIM2);
                p.text(Pos2::new(xr, y), Align2::RIGHT_TOP, val, f.clone(), *col);
                if let Some(kind) = match *act { Act::ResetZoom => Some(0u8), Act::Alpha => Some(1), Act::Gap => Some(2), _ => None } {
                    let (lo, hi, cur) = match kind {
                        0 => (SCALE_MIN, SCALE_MAX, self.scale_target),
                        1 => (ALPHA_MIN, ALPHA_MAX, self.alpha),
                        _ => (GAP_MIN, GAP_MAX, self.gap),
                    };
                    let t01 = ((cur - lo) / (hi - lo)).clamp(0.0, 1.0);
                    let by = rr.bottom() - rh * 0.10;
                    let track = Rect::from_min_size(Pos2::new(xl, by), Vec2::new(xr - xl, xf.s(1.0)));
                    p.rect_filled(track, 0.0, Color32::from_rgba_unmultiplied(130, 140, 156, 36));
                    let full = Rect::from_min_size(Pos2::new(xl, by), Vec2::new((xr - xl) * t01, xf.s(1.0)));
                    p.rect_filled(full, 0.0, Color32::from_rgba_unmultiplied(150, 163, 184, 110));
                    p.circle_filled(Pos2::new(xl + (xr - xl) * t01, by + xf.s(0.5)), xf.s(2.1), DIM2);
                    self.slider_rects.push((rr, kind));
                }
                phits.push((rr, *act));
            }
            p.text(Pos2::new(xl, pan.top() + rh * (0.95 + 9.1 * 0.95)), Align2::LEFT_TOP, "enter — сохранить · esc — отмена", f_s.clone(), FAINT);
            let cr = Rect::from_min_size(Pos2::new(xl, pan.bottom() - rh * 1.1), Vec2::new(xr - xl, rh * 0.95));
            p.text(Pos2::new(pan.center().x, cr.top()), Align2::CENTER_TOP, "[ закрыть ]", f.clone(), DIM2);
            phits.push((cr, Act::Cfg));
            hits.splice(0..0, phits);
        }

        // рабочая зона окна — только залитые лепестки и кнопки, остальное пропускает клики
        let rkey = (self.scale.to_bits(), self.cfg_open, self.gap.to_bits());
        if self.filled_region != Some(rkey) {
            self.filled_region = Some(rkey);
            self.apply_region(&ctx, &xf, &solid);
            self.warm = self.warm.max(4); // регион изменился — дорисовать, чтобы не осталось белых кусков
            ctx.request_repaint();
        }

        // ── ввод ─────────────────────────────────────────────
        let clicked = ctx.input(|i| i.pointer.primary_clicked());
        let down = ctx.input(|i| i.pointer.primary_down());
        let pos = ctx.input(|i| i.pointer.interact_pos());
        let scroll = ctx.input(|i| i.smooth_scroll_delta.y);
        let outer = ctx.input(|i| i.viewport().outer_rect);

        // слайдеры настроек: тянем по строке (обычный клик по строке по-прежнему работает)
        let hit_slider = pos.and_then(|p| self.slider_rects.iter().find(|(r, _)| r.contains(p)).map(|(_, k)| *k));
        if ctx.input(|i| i.pointer.any_pressed()) && let Some(kind) = hit_slider {
            self.slider_drag = Some(kind);
            self.slider_used = false;
        }
        if down && let Some(kind) = self.slider_drag {
            let rect = self.slider_rects.iter().find(|(_, k)| *k == kind).map(|(r, _)| *r);
            if let (Some(r), Some(pos)) = (rect, pos) {
                let t01 = ((pos.x - r.left()) / r.width().max(1.0)).clamp(0.0, 1.0);
                self.slider_used = true;
                match kind {
                    0 => self.scale_target = SCALE_MIN + t01 * (SCALE_MAX - SCALE_MIN),
                    1 => self.alpha = ALPHA_MIN + t01 * (ALPHA_MAX - ALPHA_MIN),
                    _ => {
                        let g = GAP_MIN + t01 * (GAP_MAX - GAP_MIN);
                        if (g - self.gap).abs() > 0.003 {
                            self.gap = g;
                            self.filled_region = None;
                            let sc = self.scale;
                            self.set_scale(&ctx, sc);
                        }
                    }
                }
            }
        }

        // колесо — цель масштаба; сам масштаб плавно догоняет её (см. анимацию выше)
        if pos.is_some() && scroll.abs() > 0.01 {
            self.scale_target = (self.scale_target * (1.0 + scroll * 0.0022)).clamp(0.55, 2.6);
            self.rebase_drag = true;
        }

        // перетаскивание окна вручную
        if let (Some(pos), Some(outer)) = (pos, outer) {
            let over = hits.iter().any(|(r, _)| r.contains(pos));
            let want_drag = down && !over;
            if want_drag && ui.input(|i| i.pointer.any_pressed()) {
                self.drag_anchor = Some(pos.to_vec2());
            }
            if !down {
                self.drag_anchor = None;
                self.rebase_drag = false;
            }
            if !zooming && let Some(anchor) = self.drag_anchor {
                if self.rebase_drag {
                    // окно только что отмасштабировано вокруг центра — новая привязка
                    self.drag_anchor = Some(pos.to_vec2());
                    self.rebase_drag = false;
                } else {
                    let target = outer.min.to_vec2() + pos.to_vec2() - anchor;
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target.to_pos2()));
                }
            }
        }

        if let Some(pos) = pos {
            let over = hits.iter().any(|(r, _)| r.contains(pos));
            ctx.set_cursor_icon(if over { egui::CursorIcon::PointingHand } else { egui::CursorIcon::Grab });
            if clicked && !self.slider_used && let Some((_, act)) = hits.iter().find(|(r, _)| r.contains(pos)) {
                if !matches!(*act, Act::EditOk | Act::EditCancel | Act::EditStart(..)) {
                    self.edit = None;
                }
                if !matches!(*act, Act::AccDel(_) | Act::DelYes | Act::DelNo) {
                    self.del_confirm = None;
                }
                match *act {
                    Act::Toggle(i) => self.sites[i].on = !self.sites[i].on,
                    Act::Ping(i) => {
                        if self.sites[i].on && self.sites[i].busy_until.is_none() {
                            self.sites[i].busy_until = Some(t + 0.38);
                        }
                    }
                    Act::Share(i) => {
                        let s = &mut self.sites[i];
                        s.share = if s.share >= 100 { 20 } else { (s.share + 20).min(100) };
                    }
                    Act::View(i, v) => self.sites[i].view = v,
                    Act::AccSel(i, k) => {
                        let s = &mut self.sites[i];
                        if k < s.accs.len() {
                            s.acc = k;
                        }
                    }
                    Act::AccDel(i) => {
                        if self.sites[i].accs.len() > 1 {
                            self.del_confirm = Some((i, self.sites[i].acc));
                        }
                    }
                    Act::DelYes => {
                        if let Some((i, k)) = self.del_confirm.take() {
                            let s = &mut self.sites[i];
                            if s.accs.len() > 1 && k < s.accs.len() {
                                s.accs.remove(k);
                                if s.acc >= s.accs.len() {
                                    s.acc = s.accs.len() - 1;
                                }
                            }
                        }
                    }
                    Act::DelNo => self.del_confirm = None,
                    Act::AccCheck(i) => {
                        let s = &mut self.sites[i];
                        if let Some(a) = s.accs.get_mut(s.acc) {
                            a.checked = true;
                            if a.plan == "—" {
                                a.plan = "free";
                            }
                        }
                    }
                    Act::ServerSel(i, k) => {
                        if i < self.sites.len() && k < self.servers.len() {
                            self.sites[i].vpn_srv = k;
                            self.sites[i].net_sys = false;
                        }
                    }
                    Act::NetMode(i) => {
                        if i < self.sites.len() {
                            self.sites[i].net_sys = !self.sites[i].net_sys;
                        }
                    }
                    Act::NetToggle(i) => {
                        if i < self.sites.len() {
                            self.sites[i].vpn_on = !self.sites[i].vpn_on;
                        }
                    }
                    Act::KillSwitch(i) => {
                        if i < self.sites.len() {
                            self.sites[i].kill = !self.sites[i].kill;
                        }
                    }
                    Act::Alpha => {
                        const P: [f32; 4] = [0.55, 0.65, 0.80, 0.95];
                        let cur = P.iter().position(|x| (*x - self.alpha).abs() < 0.01).unwrap_or(2);
                        self.alpha = P[(cur + 1) % P.len()];
                    }
                    Act::Gap => {
                        const G: [f32; 3] = [GAP_MIN, 1.0, GAP_MAX];
                        let cur = G.iter().position(|x| (*x - self.gap).abs() < 0.01).unwrap_or(1);
                        self.gap = G[(cur + 1) % G.len()];
                        self.filled_region = None;
                        let sc = self.scale;
                        self.set_scale(&ctx, sc);
                    }
                    Act::Anim => self.anim = (self.anim + 1) % ANIM_NAMES.len() as u8,
                    Act::Contour => self.contour = (self.contour + 1) % CONTOUR_NAMES.len() as u8,
                    Act::AccGrab(i) => {
                        let port = read_clover_toml().map(|(p, _)| p).unwrap_or(8484);
                        match grab_account_from_browser(i, port) {
                            Ok(()) => {
                                self.sites[i].login = false;
                                self.login_wait = None;
                                self.sites[i].accs.push(Acc { name: "новый".into(), email: "…".into(), plan: "—", until: "—", checked: false });
                            }
                            Err(e) => {
                                if e == "browser" {
                                    open_login_browser(login_url(i));
                                }
                                self.sites[i].login = true;
                                self.login_wait = Some((i, t));
                            }
                        }
                    }
                    Act::EditStart(i, kind) => {
                        let buf = if kind == EditKind::AccRename {
                            self.sites[i].accs.get(self.sites[i].acc).map(|a| a.name.clone()).unwrap_or_default()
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
                        if HAS_UPDATE.load(Ordering::Relaxed) {
                            let _ = std::process::Command::new("cmd").args(["/C", "start", "", "https://github.com/maximalang/clover"]).spawn();
                        }
                        if let Some((port, pw)) = read_clover_toml() {
                            self.api = format!("http://127.0.0.1:{port}/v1");
                            self.api_key = pw;
                        }
                        self.sys_t = 0.0;
                        self.login_wait = None;
                    }
                    Act::Close => {
                        self.persist(&ctx, t + 10.0);
                        self.hide();
                        return;
                    }
                    Act::TopMost => {
                        self.topmost = !self.topmost;
                        unsafe {
                            let _ = SetWindowPos(
                                hwnd,
                                Some(if self.topmost { HWND_TOPMOST } else { HWND_NOTOPMOST }),
                                0, 0, 0, 0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                    }
                    Act::ResetZoom => {
                        let f = self.fit(&ctx);
                        self.scale_target = f;
                    }
                }
            }
            if clicked && !self.slider_used && !hits.iter().any(|(r, _)| r.contains(pos)) {
                // клик по свободному полю лепестка — этот лепесток возвращается на главный экран;
                // клик по пустому центру — закрыть настройки и вернуть все лепестки на главный экран
                let mut inside_petal = false;
                for (i, meta) in data::PETALS.iter().enumerate() {
                    let poly: Vec<Pos2> = petal_poly(meta, 5.0).iter().map(|&[x, y]| xf.p(i, x, y)).collect();
                    if point_in_poly(pos, &poly) {
                        self.sites[i].view = View::Main;
                        inside_petal = true;
                        break;
                    }
                }
                if !inside_petal {
                    self.cfg_open = false;
                    for st in self.sites.iter_mut() {
                        st.view = View::Main;
                    }
                }
            }
        }
        if !down {
            self.slider_drag = None;
            self.slider_used = false;
        }
        self.hits = hits;
        self.persist(&ctx, t);

        // окно создаётся скрытым и показывается после первого кадра с уже готовой формой
        if !self.shown {
            self.shown = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        // окно живёт в трее: кнопки на панели задач нет (winit возвращает APPWINDOW после показа)
        if let Some(h) = self.hwnd {
            unsafe {
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                if (ex & WS_EX_TOOLWINDOW.0 as isize) == 0 || (ex & WS_EX_APPWINDOW.0 as isize) != 0 {
                    SetWindowLongPtrW(h, GWL_EXSTYLE, (ex | WS_EX_TOOLWINDOW.0 as isize) & !(WS_EX_APPWINDOW.0 as isize));
                    let _ = SetWindowPos(
                        h, None, 0, 0, 0, 0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                }
            }
        }
    }
}

/// Одно приложение: само поднимает движок и само заводит конфиг при первом запуске.
fn ensure_engine() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let _ = std::env::set_current_dir(dir);
        }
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
    let port = read_clover_toml().map(|(p, _)| p).unwrap_or(8484);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(300)).is_ok() {
        return;
    }
    std::thread::spawn(|| {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread().enable_all().build() else { return };
        let _ = rt.block_on(clover::serve());
    });
}

fn random_hex(n: usize) -> String {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678)
        ^ ((std::process::id() as u64) << 32)
        | 1;
    let mut s = String::with_capacity(n * 2);
    for _ in 0..n * 2 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.push(char::from_digit((x % 16) as u32, 16).unwrap());
    }
    s
}


// ─── движок из окна: HTTP к 127.0.0.1 и «забрать аккаунт» из браузера через CDP ───

fn toml_str(key: &str) -> Option<String> {
    let text = std::fs::read_to_string("clover.toml").ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                let v = v.trim();
                let v = v.strip_prefix('"').and_then(|x| x.split('"').next()).unwrap_or(v);
                return Some(v.to_string());
            }
        }
    }
    None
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

fn cookie_domains(i: usize) -> &'static [&'static str] {
    match i {
        0 => &["claude.ai"],
        1 => &["chatgpt.com", "openai.com"],
        2 => &["google.com"],
        _ => &["grok.com", "x.ai"],
    }
}

/// Ключевая cookie сессии провайдера — без неё вход не состоялся.
fn session_cookie_present(i: usize, cookies: &[(String, String)]) -> bool {
    match i {
        0 => cookies.iter().any(|(n, _)| n == "sessionKey"),
        1 => cookies.iter().any(|(n, _)| n.contains("next-auth.session-token")),
        2 => cookies.iter().any(|(n, _)| n == "SID" || n == "__Secure-1PSID"),
        _ => cookies.iter().any(|(n, _)| n == "sso"),
    }
}

fn http_call(port: u16, method: &str, path: &str, token: &str, body: Option<&str>) -> Result<String, String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(8)));
    let body = body.unwrap_or("");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
    s.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let txt = String::from_utf8_lossy(&buf).into_owned();
    let (h, rest) = txt.split_once("\r\n\r\n").ok_or_else(|| "no response".to_string())?;
    let status = h.lines().next().unwrap_or("").to_string();
    if status.contains(" 2") { Ok(rest.to_string()) } else { Err(format!("{status}: {rest}")) }
}

const CDP_PORT: u16 = 9333;

fn browser_exe() -> Option<&'static str> {
    for p in [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ] {
        if std::path::Path::new(p).exists() {
            return Some(p);
        }
    }
    None
}

/// Открыть системный браузер на странице входа (отдельный профиль + порт CDP для чтения cookie).
fn open_login_browser(url: &str) -> bool {
    let Some(exe) = browser_exe() else { return false };
    let dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let prof = format!("{dir}\\clover\\browser");
    let _ = std::fs::create_dir_all(&prof);
    std::process::Command::new(exe)
        .arg(format!("--remote-debugging-port={CDP_PORT}"))
        .arg(format!("--user-data-dir={prof}"))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(url)
        .spawn()
        .is_ok()
}

fn cdp_ws_path() -> Option<String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, CDP_PORT)).ok()?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(900)));
    s.write_all(b"GET /json HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").ok()?;
    let mut b = Vec::new();
    let _ = s.read_to_end(&mut b);
    let txt = String::from_utf8_lossy(&b).into_owned();
    let (_, body) = txt.split_once("\r\n\r\n")?;
    let list: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    for t in list.as_array()? {
        if t.get("type").and_then(|v| v.as_str()) == Some("page") {
            if let Some(u) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
                let path = u.split("://").nth(1)?.split_once('/')?.1;
                return Some(format!("/{path}"));
            }
        }
    }
    None
}

/// Отправить один CDP-запрос поверх WebSocket и дождаться ответа с id=1.
fn cdp_call(path: &str, request: &str) -> Option<serde_json::Value> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, CDP_PORT)).ok()?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(1500)));
    let hs = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{CDP_PORT}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    s.write_all(hs.as_bytes()).ok()?;
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut b).ok()? == 0 {
            return None;
        }
        head.push(b[0]);
    }
    if !String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101") {
        return None;
    }
    let payload = request.as_bytes();
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut f = vec![0x81u8];
    if payload.len() < 126 {
        f.push(0x80 | payload.len() as u8);
    } else if payload.len() < 65536 {
        f.push(0x80 | 126);
        f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        f.push(0x80 | 127);
        f.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    f.extend_from_slice(&mask);
    f.extend(payload.iter().enumerate().map(|(i, bb)| bb ^ mask[i % 4]));
    s.write_all(&f).ok()?;
    for _ in 0..40 {
        let mut hdr = [0u8; 2];
        s.read_exact(&mut hdr).ok()?;
        let mut len = (hdr[1] & 0x7f) as u64;
        if len == 126 {
            let mut l = [0u8; 2];
            s.read_exact(&mut l).ok()?;
            len = u16::from_be_bytes(l) as u64;
        } else if len == 127 {
            let mut l = [0u8; 8];
            s.read_exact(&mut l).ok()?;
            len = u64::from_be_bytes(l);
        }
        if len > 8_000_000 {
            return None;
        }
        let mut body = vec![0u8; len as usize];
        s.read_exact(&mut body).ok()?;
        if hdr[0] & 0x0f != 1 {
            continue; // ping/pong/close/binary
        }
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
            if v.get("id").and_then(|x| x.as_u64()) == Some(1) {
                return Some(v);
            }
        }
    }
    None
}

fn browser_cookies() -> Option<Vec<(String, String, String)>> {
    let path = cdp_ws_path()?;
    let v = cdp_call(&path, r#"{"id":1,"method":"Network.getAllCookies"}"#)?;
    let arr = v.get("result")?.get("cookies")?.as_array()?;
    let mut out = Vec::new();
    for c in arr {
        let d = c.get("domain")?.as_str()?.trim_start_matches('.').to_string();
        let n = c.get("name")?.as_str()?.to_string();
        let val = c.get("value")?.as_str()?.to_string();
        out.push((d, n, val));
    }
    Some(out)
}

/// Забрать аккаунт из окна браузера (CDP) и отдать движку: Ok — добавлен.
/// Err("browser") — браузер не открыт/не отвечает, Err("nologin") — входа ещё нет.
fn grab_account_from_browser(i: usize, port: u16) -> Result<(), String> {
    if std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], CDP_PORT)),
        std::time::Duration::from_millis(250),
    )
    .is_err()
    {
        return Err("browser".into());
    }
    let all = browser_cookies().ok_or_else(|| "browser".to_string())?;
    let doms = cookie_domains(i);
    let mut picked: Vec<(String, String)> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    for (d, n, v) in all {
        if doms.iter().any(|x| d.ends_with(x)) && !v.is_empty() {
            parts.push(format!("{n}={v}"));
            picked.push((n, v));
        }
    }
    if !session_cookie_present(i, &picked) {
        return Err("nologin".into());
    }
    let admin = toml_str("admin_password").unwrap_or_default();
    let body = serde_json::json!({"provider": provider_name(i), "cookie": parts.join("; ")}).to_string();
    http_call(port, "POST", "/api/accounts", &admin, Some(&body)).map(|_| ())
}

static HAS_UPDATE: AtomicBool = AtomicBool::new(false);

/// Раз в 6 часов сверяем HEAD сборки с веткой main на GitHub; кнопка обновления горит зелёным при расхождении.
fn spawn_update_check() {
    std::thread::spawn(|| loop {
        let cur = env!("CLOVER_BUILD_SHA");
        if let Ok(o) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "try { (Invoke-RestMethod -Headers @{'User-Agent'='clover'} https://api.github.com/repos/maximalang/clover/commits/main -TimeoutSec 10).sha } catch { '' }"])
            .output()
        {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !s.is_empty() && s.len() >= 7 && !cur.starts_with(&s[..7]) && !cur.is_empty() {
                HAS_UPDATE.store(true, Ordering::Relaxed);
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(6 * 3600));
    });
}

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> eframe::Result<()> {
    ensure_engine();
    spawn_update_check();
    // DX12 + DirectComposition: прозрачность окна и быстрый вывод (Vulkan на Windows даёт ~15 fps)
    unsafe {
        std::env::set_var("WGPU_BACKEND", "dx12");
        std::env::set_var("WGPU_DX12_PRESENTATION_SYSTEM", "Visual");
    }
    let st = load_state();
    let scale = st.scale.unwrap_or(1.0).clamp(0.55, 2.6);
    let mut vb = egui::ViewportBuilder::default()
        .with_inner_size(stage_size(&petal_deltas(1.0)) * scale)
        .with_decorations(false)
        .with_transparent(true)
        .with_taskbar(false)
        .with_icon(std::sync::Arc::new(egui::IconData { rgba: ICON128.to_vec(), width: 128, height: 128 }))
        .with_visible(false)
        .with_resizable(false)
        .with_always_on_top()
        .with_title("clover")
        .with_app_id("clover");
    if let (Some(x), Some(y)) = (st.x, st.y) {
        vb = vb.with_position(Pos2::new(x, y));
    }
    let options = eframe::NativeOptions { viewport: vb, ..Default::default() };
    eframe::run_native("clover", options, Box::new(|cc| Ok(Box::new(Clover::new(cc)))))
}
